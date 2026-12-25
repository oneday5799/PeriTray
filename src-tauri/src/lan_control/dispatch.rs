//! 局域网控制的远程命令分发：白名单、参数校验、读写分类与执行器抽象。
//!
//! 依赖：`model::{LanError, Limits, project_remote_config}`、`config::{DEVICE_TYPES,
//!       CONN_KINDS, MAX_DISPLAY_NAME_CHARS, clamp_display_name, matches_pinned_taskbar}`、
//!       `dedup::core_name`、`device_identity::DeviceKey`、
//!       `state::devices_cache_snapshot`、`commands::*` 既有实现与
//!       `TRAY_DEVICE_LIMIT` / `PINNED_TASKBAR_LIMIT`
//! 提供：`RemoteCommand` / `Direction` / `parse_command` / `is_mutation` /
//!       `ALLOWED_COMMANDS` / `Executor` / `execute`
//! ⚠ `ALLOWED_COMMANDS` 的形态是定长数组 `[&str; 38]`（不是 `&[&str]`）：定长让「清单条目数」
//!   在编译期可见，接 `contains` / 迭代器时按 `&ALLOWED_COMMANDS[..]` 取切片视图。
//!
//! ✗ 本文件不落业务逻辑，也不定义或转发第二份错误码表：码表与文案口径的唯一实现点
//!   在 `model`（`ERROR_CODES` / `error_key`），系统调用实现留在 `commands` 层。
//! ✓ 白名单制：不在册命令一律 `command-blocked`；整份覆盖类（`update_config`）、
//!   LAN 管理命令与快捷键全族 ✗ 不得进白名单——前者能抹掉本机专用字段，后两者要求
//!   主机键盘与主线程事件循环，远程化的风险换不来收益。
//!
//! ✓ 死代码豁免逐条挂（口径同 `model` 文件头）：只挂**生产编译图里确实没有消费点**的条目
//!   ——`READ_COMMANDS`（端点只引 `is_mutation` 与 `ALLOWED_COMMANDS`，读清单只作对账数据）、
//!   `Executor::Recording` 臂与 `recording()`（生产臂 `Live` 的构造点在 `runtime.rs`）。
//!   位置：加/留豁免的判据 = 摘掉它跑一次 `cargo check`——不转警告就说明已被消费，豁免要摘。

use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::Value;
use std::sync::{Arc, Mutex};
#[cfg(test)]
use tokio::sync::Semaphore;

use crate::commands::{PINNED_TASKBAR_LIMIT, TRAY_DEVICE_LIMIT};
use crate::config::{clamp_display_name, CONN_KINDS, DEVICE_TYPES, MAX_DISPLAY_NAME_CHARS};
use crate::dedup::core_name;
use crate::device_identity::DeviceKey;
use crate::lan_control::model::{project_remote_config, LanError, Limits};
use crate::process::append_verbose_log;
use crate::state::lock_unpoisoned;

// ── 白名单与读写分类 ────────────────────────────────────

/// 读命令清单（15 条）：对账数据，生产无消费点（`#[allow(dead_code)]` 就是它的形态）——
///   命令名的唯一口径只有 `ALLOWED_COMMANDS` 一处。
#[allow(dead_code)]
const READ_COMMANDS: [&str; 15] = [
    "get_devices",
    "get_devices_fresh",
    "get_audio_devices",
    "get_audio_sessions",
    "get_input_devices",
    "get_session_device",
    "get_sessions_device_names",
    "get_spatial_sound",
    "a2dp_get_status",
    "a2dp_get_devices",
    "get_pinned_taskbar_list",
    "get_locale_pack",
    "get_config",
    "get_music_state",
    "get_music_cover",
];

/// 写命令清单（23 条）的唯一口径；`check_bt_connection` 按规格归蓝牙族、按语义是
/// 只读核验，执行分类由 `is_mutation` 排除（见其依据）。
const WRITE_COMMANDS: [&str; 23] = [
    "connect_bluetooth_device",
    "disconnect_bluetooth_device",
    "check_bt_connection",
    "a2dp_connect_from_device",
    "a2dp_disconnect",
    "set_device_info",
    "change_device_group",
    "toggle_device_hidden",
    "toggle_audio_device_hidden",
    "toggle_device_tray",
    "toggle_taskbar_device_pin",
    "set_device_volume",
    "toggle_device_mute",
    "set_device_mute",
    "set_session_volume",
    "set_session_mute",
    "set_session_device",
    "set_default_device",
    "set_spatial_sound",
    "music_previous",
    "music_play_pause",
    "music_next",
    "music_switch_session",
];

/// 远程可执行的全部命令名（读 ∪ 写 = 38 条）。
/// ✓ 与上面两表的并集必须逐项一致（测试 `whitelist_equals_read_plus_write_lists` 钉住），
///   ✗ 不得再抄第三份（手抄两份必然漂移）。
/// 位置：bootstrap 的 `capabilities` 直接引这里，✗ 前端不得另存一份命令清单。
pub const ALLOWED_COMMANDS: [&str; 38] = [
    "get_devices",
    "get_devices_fresh",
    "get_audio_devices",
    "get_audio_sessions",
    "get_input_devices",
    "get_session_device",
    "get_sessions_device_names",
    "get_spatial_sound",
    "a2dp_get_status",
    "a2dp_get_devices",
    "get_pinned_taskbar_list",
    "get_locale_pack",
    "get_config",
    "get_music_state",
    "get_music_cover",
    "connect_bluetooth_device",
    "disconnect_bluetooth_device",
    "check_bt_connection",
    "a2dp_connect_from_device",
    "a2dp_disconnect",
    "set_device_info",
    "change_device_group",
    "toggle_device_hidden",
    "toggle_audio_device_hidden",
    "toggle_device_tray",
    "toggle_taskbar_device_pin",
    "set_device_volume",
    "toggle_device_mute",
    "set_device_mute",
    "set_session_volume",
    "set_session_mute",
    "set_session_device",
    "set_default_device",
    "set_spatial_sound",
    "music_previous",
    "music_play_pause",
    "music_next",
    "music_switch_session",
];

/// `change_device_group.group` 的取值表：前端 `window.CATEGORIES` 各行的 `key`。
/// 依据：`device_groups` 存的就是这套 PascalCase 标识；写进表外的值前端渲染不出标签
///   （分组卡与标题都按 `key` 查词条）。跨语言漂移由测试
///   `group_categories_stay_in_sync_with_popup_table` 逐字对账 `common.js` 钉住。
const GROUP_CATEGORIES: [&str; 5] = ["Audio", "Usb", "Battery", "Monitor", "Other"];

/// 写/读分类的唯一函数：HTTP 端点据此决定走串行写通道还是并发读通道。
/// 判据：`WRITE_COMMANDS` 去掉 `check_bt_connection`。
/// 依据：一次蓝牙链路查询若进串行写队列，能阻塞全部音量/静音操作数十到数百毫秒，
///   而它不改变任何状态（测试 `read_commands_stay_out_of_the_mutation_queue`）。
/// 位置：读写分类只在此判定，✗ 调用点不得自带清单。
pub fn is_mutation(name: &str) -> bool {
    name != "check_bt_connection" && WRITE_COMMANDS.contains(&name)
}

// ── 已校验的参数类型 ────────────────────────────────────

/// 会话方向：值域只有这两个（规格 §8 表：✗ 空串与其他别名一律 `bad-argument`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    Input,
    Output,
}

impl Direction {
    /// 交给音频层的参数串口径（与前端既有 `invoke` 传的 `"input"/"output"` 同一份）。
    pub fn as_str(self) -> &'static str {
        match self {
            Direction::Input => "input",
            Direction::Output => "output",
        }
    }
}

/// ✓ 变体只携带已校验的强类型参数（trim、上限、枚举域、音量夹逼、GUID 形状
///   都已在 `parse_command` 完成）。
/// ✗ 变体里不得出现 `serde_json::Value` 原样参数——「已校验」不能指望执行器复查。
#[derive(Debug)]
pub enum RemoteCommand {
    GetDevices,
    GetDevicesFresh,
    GetAudioDevices,
    GetAudioSessions {
        device_id: String,
    },
    GetInputDevices,
    GetSessionDevice {
        pid: u32,
        direction: Direction,
    },
    GetSessionsDeviceNames {
        pids: Vec<u32>,
    },
    GetSpatialSound {
        device_id: String,
    },
    A2dpGetStatus,
    A2dpGetDevices,
    GetPinnedTaskbarList,
    GetLocalePack,
    GetConfig,
    ConnectBluetoothDevice {
        device_id: String,
        is_ble: bool,
    },
    DisconnectBluetoothDevice {
        device_id: String,
    },
    CheckBtConnection {
        device_id: String,
    },
    A2dpConnectFromDevice {
        device_id: String,
        device_name: String,
    },
    A2dpDisconnect,
    SetDeviceInfo {
        original: String,
        device_key: String,
        new_name: String,
        device_type: String,
        conn_kind: String,
    },
    ChangeDeviceGroup {
        name: String,
        group: String,
    },
    ToggleDeviceHidden {
        name: String,
    },
    ToggleAudioDeviceHidden {
        name: String,
    },
    ToggleDeviceTray {
        name: String,
    },
    ToggleTaskbarDevicePin {
        name: String,
        device_id: Option<String>,
    },
    SetDeviceVolume {
        device_id: String,
        volume: f32,
    },
    ToggleDeviceMute {
        device_id: String,
    },
    SetDeviceMute {
        device_id: String,
        muted: bool,
    },
    SetSessionVolume {
        session_id: String,
        device_id: String,
        volume: f32,
    },
    SetSessionMute {
        session_id: String,
        device_id: String,
        muted: bool,
    },
    SetSessionDevice {
        pid: u32,
        direction: Direction,
        device_id: String,
    },
    SetDefaultDevice {
        device_id: String,
    },
    SetSpatialSound {
        device_id: String,
        format_guid: Option<String>,
    },
    GetMusicState,
    GetMusicCover {
        hash: u64,
    },
    MusicPrevious,
    MusicPlayPause,
    MusicNext,
    /// 底栏左右滑动切换会话：`next` 为真向后、为假向前（单会话回环到自己）。
    MusicSwitchSession {
        next: bool,
    },
}

// ── 参数承接与校验 ──────────────────────────────────────

/// 参数结构体的统一形态：`deny_unknown_fields` + camelCase 字段名。
/// ✓ 参数承接只走 `args_typed` 这一个入口。
/// ✗ 不得手写 `get("volume").as_f64()` 逐字段取值——手取能拿到类型错，
///   却对未知字段完全失明（防线只剩一半）。
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyArgs {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct MusicCoverArgs {
    hash: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct MusicSwitchArgs {
    direction: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct DeviceIdArgs {
    device_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct GetSessionDeviceArgs {
    pid: u32,
    direction: Direction,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct SetSessionDeviceArgs {
    pid: u32,
    direction: Direction,
    device_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct PidsArgs {
    pids: Vec<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct SpatialSetArgs {
    device_id: String,
    /// ✓ 字段必须**在场**：「关闭」用显式 `null` 表达，缺失属参数不完整。
    /// 依据：缺字段与 `null` 同义时，远端漏发一次就是把用户的空间音效**关掉**而不是报错，
    ///   两件事代价不对等（值域判定交给 `check_guid`）。
    format_guid: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct BtConnectArgs {
    device_id: String,
    is_ble: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct A2dpConnectArgs {
    device_id: String,
    device_name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct SetDeviceInfoArgs {
    original: String,
    device_key: String,
    new_name: String,
    device_type: String,
    conn_kind: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ChangeGroupArgs {
    name: String,
    group: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct NameArgs {
    name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct TaskbarPinArgs {
    name: String,
    device_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct DeviceVolumeArgs {
    device_id: String,
    volume: f64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct DeviceMuteArgs {
    device_id: String,
    muted: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct SessionVolumeArgs {
    session_id: String,
    device_id: String,
    volume: f64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct SessionMuteArgs {
    session_id: String,
    device_id: String,
    muted: bool,
}

fn bad_argument() -> LanError {
    LanError::new("bad-argument")
}

/// ✓ 自由文本参数一律不得含控制字符（trim 后仍残留的那些）。
/// 依据：`char::is_control()` = Unicode 类别 Cc，即 U+0000–U+001F 与 U+007F–U+009F
///   共 65 个码位，`\r` / `\n` / `\t` 都在其中；这些串随后原样进
///   `standard_log!("[cmd] …: {}", …)`（如 `commands.rs` 的 `toggle_device_tray` 臂），
///   带换行的入参能在日志里伪造一整行 `[模块]` 前缀，破坏「前缀可解析」的日志纪律。
/// 位置：控制字符判定只有本函数一份，四个自由文本族（id / 显示名 / 别名 / 可选文本）
///   共用；枚举域族与 GUID 形状族的取值域本身已封闭，不另判。✗ 调用点不再各写一套。
fn has_control(s: &str) -> bool {
    s.chars().any(|c| c.is_control())
}

/// 参数载荷 → 强类型结构体的唯一承接点：任何失败（非对象、缺字段、类型不符、
/// 未知字段）都归 `bad-argument`，✗ 不得把 serde 原文带进响应。
fn args_typed<A: DeserializeOwned>(args: &Value) -> Result<A, LanError> {
    serde_json::from_value(args.clone()).map_err(|_| bad_argument())
}

/// id 族（设备端点 / 会话 / 身份键）判据：trim → 上限 `Limits::MAX_ID_BYTES` 字节；
/// 空值是否合法按规格 §8 空值表**逐个参数**指定，✗ 不得一刀切。
fn check_id(raw: &str, allow_empty: bool) -> Result<String, LanError> {
    let s = raw.trim();
    if s.is_empty() {
        return if allow_empty {
            Ok(String::new())
        } else {
            Err(bad_argument())
        };
    }
    if s.len() > Limits::MAX_ID_BYTES {
        return Err(bad_argument());
    }
    if has_control(s) {
        return Err(bad_argument());
    }
    Ok(s.to_string())
}

/// 显示名族（`name` / `original`）判据：trim → 空白拒绝 → 上限 `Limits::MAX_NAME_CHARS`
/// 字符 → `clamp_display_name` 归一。
/// 依据：显示侧产出的键已过同一 clamp（`device_identity::resolved_display_name`），
///   远程传入不过同一函数，>32 字符的名字就会配出一个永不命中的键。
fn check_name(raw: &str) -> Result<String, LanError> {
    let s = raw.trim();
    if s.is_empty() {
        return Err(bad_argument());
    }
    if s.chars().count() > Limits::MAX_NAME_CHARS {
        return Err(bad_argument());
    }
    if has_control(s) {
        return Err(bad_argument());
    }
    Ok(clamp_display_name(s))
}

/// 别名族（`newName`）判据：空 = 清除别名恢复物理名；非空上限
/// `config::MAX_DISPLAY_NAME_CHARS`（32 字符），✗ 不得写 256。
/// 依据：>32 字符直接**拒**、不调 `clamp_display_name` 归一——与显示侧截断等价，
///   但远端拿到的是明确错误而不是「你以为存了 40 字、实际存了 32 字」的静默截断。
/// 位置：截断归一在 `check_name`（键形态必须与显示侧逐字一致），本族只判上限。
fn check_alias(raw: &str) -> Result<String, LanError> {
    let s = raw.trim();
    if s.chars().count() > MAX_DISPLAY_NAME_CHARS {
        return Err(bad_argument());
    }
    if has_control(s) {
        return Err(bad_argument());
    }
    Ok(s.to_string())
}

/// 可选文本族（`a2dp_connect_from_device.deviceName`）：可空（前端传
/// `dev.name || ""`），上限 `Limits::MAX_NAME_CHARS` 字符。
/// 依据：该值只做展示与回退匹配、不进配置键 ⇒ ✗ 不过 `clamp_display_name`。
fn check_optional_text(raw: &str) -> Result<String, LanError> {
    let s = raw.trim();
    if s.chars().count() > Limits::MAX_NAME_CHARS {
        return Err(bad_argument());
    }
    if has_control(s) {
        return Err(bad_argument());
    }
    Ok(s.to_string())
}

/// 枚举覆盖族（`deviceType` / `connKind`）：空 = 清除覆盖恢复自动探测
/// （`config::apply_kind_entry` 判空删键的既有语义）；非空必须 ∈ 对应枚举表。
fn check_kind<'a>(raw: &'a str, table: &[&str]) -> Result<&'a str, LanError> {
    let s = raw.trim();
    if s.is_empty() || table.contains(&s) {
        Ok(s)
    } else {
        Err(bad_argument())
    }
}

/// 分组族（`change_device_group.group`）：空 = 移出分组；非空必须 ∈ `GROUP_CATEGORIES`。
fn check_group(raw: &str) -> Result<String, LanError> {
    let s = raw.trim();
    if s.is_empty() {
        return Ok(String::new());
    }
    if GROUP_CATEGORIES.contains(&s) {
        return Ok(s.to_string());
    }
    Err(bad_argument())
}

/// 音量族：量纲 0..=1 的有限数（前端滑块除过 100，后端同量纲）。
/// ✗ 越界与非有限一律拒绝，不得「让后端自己兜」（那是第二套判据）。
fn check_volume(v: f64) -> Result<f32, LanError> {
    if v.is_finite() && (0.0..=1.0).contains(&v) {
        Ok(v as f32)
    } else {
        Err(bad_argument())
    }
}

/// `formatGuid` 形状判据：8-4-4-4-12 十六进制，可带花括号。
/// 依据：值只应来自本机枚举出的空间音效格式 id；该串直通 WinRT 激活参数，
///   ✗ 任意字符串不得进入系统调用。
/// 位置：「关闭」= 显式 `null`，判点在 `SpatialSetArgs::format_guid` 的字段层；
///   ✗ 空串不得被当成「关闭」（它没有该语义，落本函数即拒）。
fn check_guid(raw: &str) -> Result<String, LanError> {
    let s = raw.trim();
    let core = s
        .strip_prefix('{')
        .and_then(|c| c.strip_suffix('}'))
        .unwrap_or(s);
    let groups = [8usize, 4, 4, 4, 12];
    let mut rest = core;
    for (i, w) in groups.iter().enumerate() {
        let Some((head, tail)) = rest.split_at_checked(*w) else {
            return Err(bad_argument());
        };
        if !head.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(bad_argument());
        }
        rest = if i + 1 < groups.len() {
            match tail.strip_prefix('-') {
                Some(t) => t,
                None => return Err(bad_argument()),
            }
        } else {
            tail
        };
    }
    if !rest.is_empty() {
        return Err(bad_argument());
    }
    Ok(s.to_string())
}

/// 命令名 + 原始参数 → 强类型 `RemoteCommand` 的唯一解析入口。
/// ✓ 未登记名 → `command-blocked`；参数不合规格 → `bad-argument`；
///   ✗ 任何命令都不得带着未过本函数的参数到达执行器（唯一调用点是 `execute`）。
/// 位置：参数上限与空值语义的判据在上面的校验函数族，✗ 执行器与 HTTP 端点不再复查。
pub fn parse_command(name: &str, args: &Value) -> Result<RemoteCommand, LanError> {
    match name {
        "get_devices" => {
            args_typed::<EmptyArgs>(args)?;
            Ok(RemoteCommand::GetDevices)
        }
        "get_devices_fresh" => {
            args_typed::<EmptyArgs>(args)?;
            Ok(RemoteCommand::GetDevicesFresh)
        }
        "get_audio_devices" => {
            args_typed::<EmptyArgs>(args)?;
            Ok(RemoteCommand::GetAudioDevices)
        }
        "get_audio_sessions" => {
            let a = args_typed::<DeviceIdArgs>(args)?;
            Ok(RemoteCommand::GetAudioSessions {
                device_id: check_id(&a.device_id, false)?,
            })
        }
        "get_input_devices" => {
            args_typed::<EmptyArgs>(args)?;
            Ok(RemoteCommand::GetInputDevices)
        }
        "get_session_device" => {
            let a = args_typed::<GetSessionDeviceArgs>(args)?;
            Ok(RemoteCommand::GetSessionDevice {
                pid: a.pid,
                direction: a.direction,
            })
        }
        "get_sessions_device_names" => {
            let a = args_typed::<PidsArgs>(args)?;
            if a.pids.len() > Limits::MAX_PIDS {
                return Err(bad_argument());
            }
            Ok(RemoteCommand::GetSessionsDeviceNames { pids: a.pids })
        }
        "get_spatial_sound" => {
            let a = args_typed::<DeviceIdArgs>(args)?;
            Ok(RemoteCommand::GetSpatialSound {
                device_id: check_id(&a.device_id, false)?,
            })
        }
        "a2dp_get_status" => {
            args_typed::<EmptyArgs>(args)?;
            Ok(RemoteCommand::A2dpGetStatus)
        }
        "a2dp_get_devices" => {
            args_typed::<EmptyArgs>(args)?;
            Ok(RemoteCommand::A2dpGetDevices)
        }
        "get_pinned_taskbar_list" => {
            args_typed::<EmptyArgs>(args)?;
            Ok(RemoteCommand::GetPinnedTaskbarList)
        }
        "get_locale_pack" => {
            args_typed::<EmptyArgs>(args)?;
            Ok(RemoteCommand::GetLocalePack)
        }
        "get_config" => {
            args_typed::<EmptyArgs>(args)?;
            Ok(RemoteCommand::GetConfig)
        }
        "connect_bluetooth_device" => {
            let a = args_typed::<BtConnectArgs>(args)?;
            Ok(RemoteCommand::ConnectBluetoothDevice {
                device_id: check_id(&a.device_id, false)?,
                is_ble: a.is_ble,
            })
        }
        "disconnect_bluetooth_device" => {
            let a = args_typed::<DeviceIdArgs>(args)?;
            Ok(RemoteCommand::DisconnectBluetoothDevice {
                device_id: check_id(&a.device_id, false)?,
            })
        }
        "check_bt_connection" => {
            let a = args_typed::<DeviceIdArgs>(args)?;
            Ok(RemoteCommand::CheckBtConnection {
                device_id: check_id(&a.device_id, false)?,
            })
        }
        "a2dp_connect_from_device" => {
            let a = args_typed::<A2dpConnectArgs>(args)?;
            Ok(RemoteCommand::A2dpConnectFromDevice {
                device_id: check_id(&a.device_id, false)?,
                device_name: check_optional_text(&a.device_name)?,
            })
        }
        "a2dp_disconnect" => {
            args_typed::<EmptyArgs>(args)?;
            Ok(RemoteCommand::A2dpDisconnect)
        }
        "set_device_info" => {
            let a = args_typed::<SetDeviceInfoArgs>(args)?;
            Ok(RemoteCommand::SetDeviceInfo {
                original: check_name(&a.original)?,
                device_key: check_id(&a.device_key, true)?,
                new_name: check_alias(&a.new_name)?,
                device_type: check_kind(&a.device_type, &DEVICE_TYPES)?.to_string(),
                conn_kind: check_kind(&a.conn_kind, &CONN_KINDS)?.to_string(),
            })
        }
        "change_device_group" => {
            let a = args_typed::<ChangeGroupArgs>(args)?;
            Ok(RemoteCommand::ChangeDeviceGroup {
                name: check_name(&a.name)?,
                group: check_group(&a.group)?,
            })
        }
        "toggle_device_hidden" => {
            let a = args_typed::<NameArgs>(args)?;
            Ok(RemoteCommand::ToggleDeviceHidden {
                name: check_name(&a.name)?,
            })
        }
        "toggle_audio_device_hidden" => {
            let a = args_typed::<NameArgs>(args)?;
            Ok(RemoteCommand::ToggleAudioDeviceHidden {
                name: check_name(&a.name)?,
            })
        }
        "toggle_device_tray" => {
            let a = args_typed::<NameArgs>(args)?;
            Ok(RemoteCommand::ToggleDeviceTray {
                name: check_name(&a.name)?,
            })
        }
        "toggle_taskbar_device_pin" => {
            let a = args_typed::<TaskbarPinArgs>(args)?;
            Ok(RemoteCommand::ToggleTaskbarDevicePin {
                name: check_name(&a.name)?,
                // 空串与缺省同一含义（`commands.rs` 的 `normalized_opt` 把 `Some("")`
                // 归一成 `None` = 按 name 定位）⇒ 远程 ✗ 不得在此分叉成「拒绝空串」。
                device_id: match a.device_id.as_deref().map(str::trim) {
                    Some(s) if !s.is_empty() => Some(check_id(s, false)?),
                    _ => None,
                },
            })
        }
        "set_device_volume" => {
            let a = args_typed::<DeviceVolumeArgs>(args)?;
            Ok(RemoteCommand::SetDeviceVolume {
                device_id: check_id(&a.device_id, false)?,
                volume: check_volume(a.volume)?,
            })
        }
        "toggle_device_mute" => {
            let a = args_typed::<DeviceIdArgs>(args)?;
            Ok(RemoteCommand::ToggleDeviceMute {
                device_id: check_id(&a.device_id, false)?,
            })
        }
        "set_device_mute" => {
            let a = args_typed::<DeviceMuteArgs>(args)?;
            Ok(RemoteCommand::SetDeviceMute {
                device_id: check_id(&a.device_id, false)?,
                muted: a.muted,
            })
        }
        "set_session_volume" => {
            let a = args_typed::<SessionVolumeArgs>(args)?;
            Ok(RemoteCommand::SetSessionVolume {
                session_id: check_id(&a.session_id, false)?,
                device_id: check_id(&a.device_id, false)?,
                volume: check_volume(a.volume)?,
            })
        }
        "set_session_mute" => {
            let a = args_typed::<SessionMuteArgs>(args)?;
            Ok(RemoteCommand::SetSessionMute {
                session_id: check_id(&a.session_id, false)?,
                device_id: check_id(&a.device_id, false)?,
                muted: a.muted,
            })
        }
        "set_session_device" => {
            let a = args_typed::<SetSessionDeviceArgs>(args)?;
            Ok(RemoteCommand::SetSessionDevice {
                pid: a.pid,
                direction: a.direction,
                // 空 = 跟随系统默认（规格 §8 空值表），✗ 不得按空白拒绝。
                device_id: check_id(&a.device_id, true)?,
            })
        }
        "set_default_device" => {
            let a = args_typed::<DeviceIdArgs>(args)?;
            Ok(RemoteCommand::SetDefaultDevice {
                device_id: check_id(&a.device_id, false)?,
            })
        }
        "set_spatial_sound" => {
            let a = args_typed::<SpatialSetArgs>(args)?;
            let format_guid = match &a.format_guid {
                Value::Null => None,
                Value::String(s) => Some(check_guid(s)?),
                _ => return Err(bad_argument()),
            };
            Ok(RemoteCommand::SetSpatialSound {
                device_id: check_id(&a.device_id, false)?,
                format_guid,
            })
        }
        "get_music_state" => {
            let _: EmptyArgs = args_typed(args)?;
            Ok(RemoteCommand::GetMusicState)
        }
        "get_music_cover" => {
            let a = args_typed::<MusicCoverArgs>(args)?;
            Ok(RemoteCommand::GetMusicCover {
                hash: parse_cover_hash(&a.hash)?,
            })
        }
        "music_previous" => {
            let _: EmptyArgs = args_typed(args)?;
            Ok(RemoteCommand::MusicPrevious)
        }
        "music_play_pause" => {
            let _: EmptyArgs = args_typed(args)?;
            Ok(RemoteCommand::MusicPlayPause)
        }
        "music_next" => {
            let _: EmptyArgs = args_typed(args)?;
            Ok(RemoteCommand::MusicNext)
        }
        "music_switch_session" => {
            let a = args_typed::<MusicSwitchArgs>(args)?;
            Ok(RemoteCommand::MusicSwitchSession {
                next: match a.direction.as_str() {
                    "next" => true,
                    "prev" => false,
                    _ => return Err(bad_argument()),
                },
            })
        }
        _ => Err(LanError::new("command-blocked")),
    }
}

/// 封面哈希必须为 16 位十六进制且非零（0 保留作「无封面」哨兵）。
fn parse_cover_hash(raw: &str) -> Result<u64, LanError> {
    if raw.len() != 16 || !raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(bad_argument());
    }
    let v = u64::from_str_radix(raw, 16).map_err(|_| bad_argument())?;
    if v == 0 {
        return Err(bad_argument());
    }
    Ok(v)
}

// ── 执行器 ──────────────────────────────────────────────

/// 执行器用 enum 而不是 trait + dyn：实现只有两种且都要 `Send`，
/// `async fn` 进 trait 要引 `async-trait` 或手写 `Pin<Box<dyn Future>>`，两者都不值得。
/// ✓ `Clone` 是 `AppState` 需要的形态（路由的每个 handler 各持一份状态克隆）：`Live` 里的
///   `AppHandle` 与 `Recording` 里的 `Arc` 本身就是廉价克隆句柄，✗ 不得改成按 `&Executor`
///   传引用再把整份 `AppState` 塞进 `Arc` 之外另建一层。
#[derive(Clone)]
pub enum Executor {
    /// 生产路径：按变体调用 crate 既有实现（线程口径见 `run_live`）。
    Live { app: tauri::AppHandle },
    /// 测试路径：只记录变体名并回 `Null`，✗ 不触碰任何本机状态。
    #[allow(dead_code)]
    Recording(Arc<Mutex<Vec<String>>>),
    /// 测试路径（仅门控执行器）：先记录变体名，再等闸门的令牌——令牌耗尽即停在执行中段，
    /// 闸门 `close()` 则把停在闸口的调用折成 `shutting-down` 失败。
    /// ✓ 只为准钉「在途合并共享的那一瞬」而存在（`close()` 让停在闸口的等待者拿到可共享的
    ///   终值，而不是永远悬着）；`Recording` 臂一次 poll 就跑完，共享窗口不存在，
    ///   用它做合并类断言会退化成「删掉合并也照样绿」的假可证伪。
    /// ✗ 生产构造点不得使用本变体，测试之外的编译图里它根本不存在。
    #[cfg(test)]
    Gated {
        calls: Arc<Mutex<Vec<String>>>,
        gate: Arc<Semaphore>,
    },
}

impl Executor {
    /// 测试构造点：返回（记录执行器, 调用记录句柄）成对，断言直接读后者。
    /// ⚠ 生产编译图里没有调用点（生产臂由 `runtime.rs` 构造），豁免只盖这一条。
    #[allow(dead_code)]
    pub fn recording() -> (Self, Arc<Mutex<Vec<String>>>) {
        let calls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        (Self::Recording(Arc::clone(&calls)), calls)
    }

    /// 测试构造点：返回（门控执行器, 调用记录句柄, 闸门）三元组。闸门初始 0 枚令牌 ⇒
    /// 第一条调用记录名字后停在闸口；`add_permits(n)` 放行 n 条，`close()` 让停在闸口的
    /// 全部等待者拿到 `Closed` ⇒ 折成 `shutting-down` 失败（失败同样是要被共享出去的结局）。
    #[cfg(test)]
    pub fn gated() -> (Self, Arc<Mutex<Vec<String>>>, Arc<Semaphore>) {
        let calls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let gate = Arc::new(Semaphore::new(0));
        (
            Self::Gated {
                calls: Arc::clone(&calls),
                gate: Arc::clone(&gate),
            },
            calls,
            gate,
        )
    }

    /// ✓ `run` 必须是 `async fn`：`Live` 分支触达的底层实现走 COM / WinRT / WMI /
    ///   设备枚举（平均数十到数百毫秒、最差秒级），同步 `fn` 在 HTTP handler 里直呼
    ///   会把 tokio worker 按死在 COM 上，同一 worker 上其它连接与命令一起停摆。
    ///   阻塞部分的下放已落在 `commands::*` 层的 `spawn_blocking`
    ///   （口径同 `commands.rs` 的 `run_blocking`），本层直接 `await`；
    ///   不下放的纯内存分支逐条写明理由（见 `run_live` 各臂注释）。
    /// ✓ 两臂登记名字一律走 `state::lock_unpoisoned`（中毒语义的唯一入口，AGENTS 纪律 8）：
    ///   同一函数里混两种中毒语义就是「哪条腿会 panic」全看变体命中哪一支。
    /// 依据：`Recording` 臂带的是 `#[allow(dead_code)]` 而非 `#[cfg(test)]`，它随二进制发布；
    ///   测试里 `unwrap` 的中毒 panic 是有用信号，同一条链在生产上就是 handler 半路崩。
    pub async fn run(&self, cmd: RemoteCommand) -> Result<Value, LanError> {
        match self {
            Self::Recording(calls) => {
                lock_unpoisoned(calls).push(cmd_name(&cmd).to_string());
                Ok(Value::Null)
            }
            #[cfg(test)]
            Self::Gated { calls, gate } => {
                lock_unpoisoned(calls).push(cmd_name(&cmd).to_string());
                let _lane = gate
                    .clone()
                    .acquire_owned()
                    .await
                    .map_err(|_| LanError::new("shutting-down"))?;
                Ok(Value::Null)
            }
            Self::Live { app } => run_live(app, cmd).await,
        }
    }
}

/// 变体 → 命令名（记录执行器登记的串与白名单字面量逐字相同）。
/// ✓ match 穷尽在编译期强制：加变体漏改名 = 编译错误；加白名单名漏样例 =
///   `every_allowed_command_has_a_parser_and_sample_arguments` 转红。
fn cmd_name(cmd: &RemoteCommand) -> &'static str {
    match cmd {
        RemoteCommand::GetDevices => "get_devices",
        RemoteCommand::GetDevicesFresh => "get_devices_fresh",
        RemoteCommand::GetAudioDevices => "get_audio_devices",
        RemoteCommand::GetAudioSessions { .. } => "get_audio_sessions",
        RemoteCommand::GetInputDevices => "get_input_devices",
        RemoteCommand::GetSessionDevice { .. } => "get_session_device",
        RemoteCommand::GetSessionsDeviceNames { .. } => "get_sessions_device_names",
        RemoteCommand::GetSpatialSound { .. } => "get_spatial_sound",
        RemoteCommand::A2dpGetStatus => "a2dp_get_status",
        RemoteCommand::A2dpGetDevices => "a2dp_get_devices",
        RemoteCommand::GetPinnedTaskbarList => "get_pinned_taskbar_list",
        RemoteCommand::GetLocalePack => "get_locale_pack",
        RemoteCommand::GetConfig => "get_config",
        RemoteCommand::ConnectBluetoothDevice { .. } => "connect_bluetooth_device",
        RemoteCommand::DisconnectBluetoothDevice { .. } => "disconnect_bluetooth_device",
        RemoteCommand::CheckBtConnection { .. } => "check_bt_connection",
        RemoteCommand::A2dpConnectFromDevice { .. } => "a2dp_connect_from_device",
        RemoteCommand::A2dpDisconnect => "a2dp_disconnect",
        RemoteCommand::SetDeviceInfo { .. } => "set_device_info",
        RemoteCommand::ChangeDeviceGroup { .. } => "change_device_group",
        RemoteCommand::ToggleDeviceHidden { .. } => "toggle_device_hidden",
        RemoteCommand::ToggleAudioDeviceHidden { .. } => "toggle_audio_device_hidden",
        RemoteCommand::ToggleDeviceTray { .. } => "toggle_device_tray",
        RemoteCommand::ToggleTaskbarDevicePin { .. } => "toggle_taskbar_device_pin",
        RemoteCommand::SetDeviceVolume { .. } => "set_device_volume",
        RemoteCommand::ToggleDeviceMute { .. } => "toggle_device_mute",
        RemoteCommand::SetDeviceMute { .. } => "set_device_mute",
        RemoteCommand::SetSessionVolume { .. } => "set_session_volume",
        RemoteCommand::SetSessionMute { .. } => "set_session_mute",
        RemoteCommand::SetSessionDevice { .. } => "set_session_device",
        RemoteCommand::SetDefaultDevice { .. } => "set_default_device",
        RemoteCommand::SetSpatialSound { .. } => "set_spatial_sound",
        RemoteCommand::GetMusicState => "get_music_state",
        RemoteCommand::GetMusicCover { .. } => "get_music_cover",
        RemoteCommand::MusicPrevious => "music_previous",
        RemoteCommand::MusicPlayPause => "music_play_pause",
        RemoteCommand::MusicNext => "music_next",
        RemoteCommand::MusicSwitchSession { .. } => "music_switch_session",
    }
}

/// 后端执行期失败：原始串只进 `[lan]` 详细日志，远端拿到的一律契约码。
/// 判据：✗ 原始系统错误（含路径 / HRESULT 且未翻译）不得上屏，
/// ✗ 也不得整条落盘——落盘的只有钳过长度的头一段（判据见 `clip_detail`）。
/// 依据：`commands::*` 的失败串**只有 `String`** 一种形态，本层无从按原因细分；
///   能在内存里判出来的拒绝（托盘名额已满、钉位表已满、隐藏表已达上界、覆盖表已达
///   上界、目标不在快照与配置里、覆盖键不在册）已由 `precheck_targets` 先发专码——
///   其中钉位与覆盖键两腿只在内存侧**可排除**的那一档生效（缓存恒空的机器上仍落到
///   本函数），剩下的失败形态（拔出、进程退出、预检与写入之间的竞态）统称
///   「目标已不在」让远端刷新。
/// 位置：契约码的取值域只在 `model::ERROR_CODES`，✗ 本函数不得再造码名；
///   落盘的原文只经 `clip_detail` 一道钳位，✗ 不得把 `detail` 直接交给 `format!`。
fn backend_error(detail: impl Into<String>) -> LanError {
    append_verbose_log(&format!("[lan] 执行失败: {}", clip_detail(&detail.into())));
    LanError::new("target-gone")
}

/// 详细档一行的原文上界（字符数），数值依据见 `clip_detail` 头。
const DETAIL_LOG_CHARS: usize = 640;

/// 判据：按**字符**截断到 `DETAIL_LOG_CHARS`，尾部补一枚省略号且省略号计入上界；
///   ✗ 不得按字节切（把 CJK 劈成非法序列），✗ 不得原样返回长串。
/// 依据：一条失败串能带进来的最大原料是一枚身份键（`Limits::MAX_ID_BYTES` = 512 字节）
///   或一枚设备名（`Limits::MAX_NAME_CHARS` = 256 字符 ≈ 768 字节的 CJK 上界），系统消息
///   本身在数百字节内；640 字符已覆盖「最大原料 + 一条消息」，再长只可能是同一段原因被
///   反复嵌套拼接——截掉的部分对定位没有增量，却把设备名 / GUID / 路径片段成倍留在盘上。
/// 位置：本模块落日志的后端原文只过这一道钳位。
fn clip_detail(detail: &str) -> String {
    match detail.char_indices().nth(DETAIL_LOG_CHARS - 1) {
        Some((cut, _)) => {
            let mut out = String::with_capacity(cut + '…'.len_utf8());
            out.push_str(&detail[..cut]);
            out.push('…');
            out
        }
        None => detail.to_string(),
    }
}

/// 成功载荷 → JSON：序列化失败视为契约不符 ⇒ `unsupported` 并落日志，
/// ✗ 不得退 `Null` 冒充成功（失败路径不得留下成功状态）。
fn ok<T: serde::Serialize>(v: T) -> Result<Value, LanError> {
    serde_json::to_value(v).map_err(|e| {
        append_verbose_log(&format!("[lan] 应答序列化失败: {e}"));
        LanError::new("unsupported")
    })
}

// ── 执行期预检（只读内存） ──────────────────────────────

/// 预检要的内存数据：一次配置读锁 + 一次设备缓存读锁的产出。
/// ✓ 只装进程内已有的名字集合。
/// ✗ 不得为预检枚举硬件（COM / WinRT / WMI / 文件）。
struct PrecheckInput {
    /// 设备缓存快照的芯名；空 = 快照不可用（存在性判据整体放行，见 `target_known`）。
    snapshot_cores: Vec<String>,
    /// 设备缓存快照的身份键，连同它所属设备的芯名 `(core, key)`（缺键 / 空键的设备
    /// 不入集合）；空 = 快照不可用，判据同 `snapshot_cores`。
    /// 依据：芯名那一半是「这枚键属于哪台设备」的唯一内存侧口径，
    ///   `pin_capacity` 要靠它区分「同一台设备的另一枚在册键」。
    snapshot_keys: Vec<(String, String)>,
    /// 已加入托盘图标的设备名（按名精确匹配，与后端同一形态）。
    tray_devices: Vec<String>,
    /// 命名表既有键（在册判定与容量档共用）。
    name_keys: Vec<String>,
    /// 分组表既有键（在册判定与容量档共用）。
    group_keys: Vec<String>,
    /// `device_types` 覆盖表既有键（在册判据与容量档共用；容量档**按表各自**计数，
    /// ✗ 不用两表并集——并集长度 ≥ 任一单表只说明上界不外溢，按表判更严且免推导）。
    type_keys: Vec<String>,
    /// `conn_kinds` 覆盖表既有键（口径同 `type_keys`）。
    conn_kind_keys: Vec<String>,
    /// 任务栏钉位表原样克隆（长度 = 名额，匹配判据复用 `config::matches_pinned_taskbar`）。
    pinned_taskbar: Vec<crate::config::PinnedDevice>,
    /// 物理设备隐藏表既有成员。
    hidden_devices: Vec<String>,
    /// 音频端点隐藏表既有成员（值域只在 COM 枚举侧，预检只判它的长度）。
    hidden_audio_devices: Vec<String>,
}

/// 取预检输入。
/// ✓ 两把锁**顺序取、绝不嵌套**：`CONFIG → DEVICES_CACHE` 是 `state.rs` 锁序表里
///   明列的禁止反向边，嵌套即凑齐 AB/BA 死锁条件。
fn read_precheck_input() -> PrecheckInput {
    let (
        tray_devices,
        name_keys,
        group_keys,
        type_keys,
        conn_kind_keys,
        pinned_taskbar,
        hidden_devices,
        hidden_audio_devices,
    ) = crate::config::with_config(|c| {
        (
            c.tray_devices.clone(),
            c.device_names.keys().cloned().collect::<Vec<String>>(),
            c.device_groups.keys().cloned().collect::<Vec<String>>(),
            c.device_types.keys().cloned().collect::<Vec<String>>(),
            c.conn_kinds.keys().cloned().collect::<Vec<String>>(),
            c.pinned_taskbar_devices.clone(),
            c.hidden_devices.clone(),
            c.hidden_audio_devices.clone(),
        )
    });
    let (devices, _) = crate::state::devices_cache_snapshot();
    PrecheckInput {
        snapshot_cores: devices.iter().map(|d| core_name(&d.name)).collect(),
        snapshot_keys: devices
            .iter()
            .filter_map(|d| {
                let key = d.device_key.as_deref().map(str::trim)?;
                if key.is_empty() {
                    return None;
                }
                Some((core_name(&d.name), key.to_string()))
            })
            .collect(),
        tray_devices,
        name_keys,
        group_keys,
        type_keys,
        conn_kind_keys,
        pinned_taskbar,
        hidden_devices,
        hidden_audio_devices,
    }
}

/// 容量档判据：托盘在册表已满且本次是「新增」⇒ `busy`。
/// 依据：后端 `try_toggle_tray_device` 的拒绝串是带具体数字的**已翻译**文案，
///   压成 `target-gone` 会把「已达上限」说成「设备已不在」，并抹掉该码在 HTTP 侧
///   应有的 429 归属；本判据与后端的判据逐项同形（在册 && 未满才可新增）。
/// ✓ 本判据只选错误码：真写入仍在后端那一次配置写锁内原子判上限，
///   预检与写入之间的竞态最多让一次拒绝延后到后端，✗ 不会击穿上限。
fn tray_capacity(tray: &[String], name: &str) -> Result<(), LanError> {
    if !tray.iter().any(|v| v == name) && tray.len() >= TRAY_DEVICE_LIMIT {
        return Err(LanError::new("busy"));
    }
    Ok(())
}

/// 隐藏族容量档判据：目标**不在列表**（本次是新增）且列表已达
/// `Limits::MAX_HIDDEN_ENTRIES` ⇒ `busy`；目标在册（本次是移出）一律放行。
/// 依据：这一族的值域只由 COM / 设备枚举产出，内存侧无从判存在性 ⇒ 改以长度
///   上界兜底，否则认证后的远端能往隐藏表无界 push 幽灵串、配置只增不减；
///   移出路径若也判上界，用户远端关掉的隐藏项就再也退不掉（取值推导见
///   `model::Limits::MAX_HIDDEN_ENTRIES`）。「在册」按全串相等，与后端
///   `commands::toggle_vec_item` 的增删口径一致。
/// 位置：限额数值只在 `Limits`，本判据只在 `precheck_targets` 的隐藏族臂消费。
fn hidden_capacity(list: &[String], name: &str) -> Result<(), LanError> {
    if !list.iter().any(|v| v == name) && list.len() >= Limits::MAX_HIDDEN_ENTRIES {
        return Err(LanError::new("busy"));
    }
    Ok(())
}

/// 覆盖族（`device_names` / `device_types` / `conn_kinds` / `device_groups`）容量档
/// 判据：键**不在该表**（本次写入给该表新增成员）且该表已达
/// `Limits::MAX_OVERRIDE_ENTRIES` ⇒ `busy`；键已在表内（覆盖既有值）一律放行。
/// 依据：存在性档（`target_known` / `kind_key_known`）在空快照下整体放行是对的
///   （默认配置缓存恒空，硬判会把远程改名 / 改类型打死），但正因如此「无界增写
///   幽灵键」这条影响在默认配置机器上仍成立——四张表的后端写入点
///   （`config::apply_device_rename` / `apply_kind_entry` / `commands::change_device_group`
///   的 `insert`）都不做长度清理 ⇒ 判据强度不该依赖缓存新鲜度，长度上界是冷热两种
///   状态下都生效的那一档（与 `hidden_capacity` 同一手段、同一语义）。
/// ✓ 计数按表各自取：键集与长度同源于 `read_precheck_input` 的**同一次** `with_config`。
/// ✗ 不得用并集长度冒充单表长度——并集只保证上界不外溢，按表判才与「每张表都有
///   上限」的陈述严格等价，且免去「并集口径为何不放松保护」的二次论证。
/// ✓ 满位只拒新增：清除语义（空键 / 空值 ⇒ 后端走 `remove`）与移出分组（`group`
///   空串 = 后端 `remove`）由调用点的空值守卫腿放行。
/// ✗ 满位不得把清除与移出一起锁死（`hidden_capacity` 同款判据）。
/// ⚠ 后端对这四张表没有第二道按表上限，本判据是**唯一**执行点：预检与写入非原子，
///   最坏单次越界 = 只剩一格时一次改名归并插 2 枚键（入口键 + 短名键）⇒ 表长至多
///   上限 + 1，仍是常数、不随远端写入增长。
/// 位置：限额数值只在 `Limits::MAX_OVERRIDE_ENTRIES`（推导见其依据段），本判据只在
///   `precheck_targets` 的 `set_device_info` / `change_device_group` 两臂消费。
/// ✗ 调用点不得再抄这枚数值，也不得把「已在表内的覆盖」一并判掉。
fn override_capacity(keys: &[String], key: &str) -> Result<(), LanError> {
    if !keys.iter().any(|v| v == key) && keys.len() >= Limits::MAX_OVERRIDE_ENTRIES {
        return Err(LanError::new("busy"));
    }
    Ok(())
}

/// 任务栏钉位容量档判据（**保守兜底，不是完备判定**）：钉位表已满且内存侧能排除
/// 「本次是移出」⇒ `busy`，排除不了的一档交给后端判定。
/// ✗ 不得把「内存侧排除不了」当成新增——猜错方向时满位再也退不掉。
/// 依据：后端 `toggle_taskbar_device_pin` 走新增还是移出，取决于**强制现查**的硬件
///   枚举算出的身份键（`commands::devices_for_taskbar()` 传 `max_age_ms = None`），
///   内存侧没有这枚键 ⇒ 只能按名称兜底键 `n:<core_name(name)>` 反推，误判方向是把
///   移出当成新增（满位时再也退不掉），故下面的排除腿缺一不可。
/// ✓ 只在 `device_id` 缺省时判：`Some` 那支的键由音频端点 id 经 COM 枚举换算，
///   内存侧永不相等 ⇒ 必误杀移出。
/// ✓ 快照身份键集不可用（空）时不判，口径同 `target_known` / `kind_key_known`。
/// ✓ 在册判定复用后端与显示侧共享的 `config::matches_pinned_taskbar`。
/// ✗ 本层不得另立第二套钉位匹配规则（两侧分叉是 `commands.rs` 钉位分区点名的坑）。
/// 依据（已知误杀面，本判据未消除它）：`PinnedDevice.alias` 自 `normalize_config` 起
///   恒为空（旧别名折进 `device_names`），命中只剩 `key` / `fallback` 两级 ⇒ 用别名
///   显示、且身份键在快照里不可见的设备，移出仍会判成新增。
/// ✗ 不得宣称本判据消除了「满位说成设备已不在」的整类问题，它只覆盖能排除的那一档。
/// 位置：名额数值只在 `commands::PINNED_TASKBAR_LIMIT`，本判据只在
///   `precheck_targets` 的钉位臂消费。
fn pin_capacity(name: &str, has_endpoint_id: bool, input: &PrecheckInput) -> Result<(), LanError> {
    if has_endpoint_id || input.snapshot_keys.is_empty() {
        return Ok(());
    }
    if input.pinned_taskbar.len() < PINNED_TASKBAR_LIMIT {
        return Ok(());
    }
    let core = core_name(name);
    let name_key = DeviceKey::Name(core.clone()).encode();
    if crate::config::matches_pinned_taskbar(&input.pinned_taskbar, &name_key, Some(&name_key)) {
        return Ok(());
    }
    // 同一台设备另有命中钉位表的身份键（换过容器 ⇒ 两枚键形态）⇒ 名称键漏判不代表新增。
    let other_key_registered = input.snapshot_keys.iter().any(|(snapshot_core, key)| {
        snapshot_core == &core
            && crate::config::matches_pinned_taskbar(&input.pinned_taskbar, key, None)
    });
    if other_key_registered {
        return Ok(());
    }
    Err(LanError::new("busy"))
}

/// 存在性档判据：目标芯名必须命中设备快照或**该命令自己的**配置键集合。
/// 依据：空快照是默认配置的**确定**成因（未选托盘设备且未开低电量通知时，
///   后台循环不刷新缓存），此时「查不到」与「不存在」不可区分 ⇒ 放行；
///   ✗ 不得把空快照当拒绝（否则远程改名/隐藏在默认配置下全被误杀）。
/// 位置：芯名口径与写入侧同源（`config::apply_device_rename` 也用 `dedup::core_name`），
///   ✗ 不得另立一套归一。
fn target_known(target: &str, input: &PrecheckInput, keys: &[String]) -> Result<(), LanError> {
    if input.snapshot_cores.is_empty() {
        return Ok(());
    }
    let core = core_name(target);
    let hit = input.snapshot_cores.iter().any(|k| k == &core)
        || keys.iter().any(|k| core_name(k) == core);
    if hit {
        Ok(())
    } else {
        Err(LanError::new("target-gone"))
    }
}

/// 枚举覆盖族（`set_device_info.deviceKey`）的在册判据：非空键必须命中「设备快照的
/// 身份键 ∪ 两张覆盖表的既有键」，两处都不命中 ⇒ `target-gone`。
/// 依据：`config::apply_kind_entry` 在「键非空 ∧ 值合法」时 `insert`，这两张表的后端
///   写入不做长度与在场性清理（唯一删键路径是同一枚键自己写入空值 / 非法值），
///   `Limits::MAX_ID_BYTES`（512 字节）只限单条长度不限条数 ⇒ 不在册的键每条都是
///   净增；快照可用时在册判定即止住新增，快照恒空的机器由 `override_capacity`
///   的容量档兜底（两档互补，判据各自独立成立）。并集里的表键那一半防误杀——
///   覆盖表的键对应的设备随时可能已拔掉（不在快照），「改一台离线设备的类型」是
///   既有语义。
/// ✗ 空串与缺字段都是「清除覆盖」语义 ⇒ 一律放行，不得判成不在册。
/// ✓ 快照身份键集为空时整体放行（口径同 `target_known`：默认配置下共享缓存恒空，
///   `tray.rs` 的 watcher 在无托盘设备且未开低电量通知时 `continue`，此时「查不到」
///   与「不存在」在内存里不可区分）。
/// 位置：两个键集合只在 `read_precheck_input` 拼装。
/// ✗ 调用点不得各取一表再自行并一遍。
fn kind_key_known(key: &str, input: &PrecheckInput) -> Result<(), LanError> {
    if key.is_empty() || input.snapshot_keys.is_empty() {
        return Ok(());
    }
    let hit = input
        .snapshot_keys
        .iter()
        .map(|(_core, key)| key)
        .chain(input.type_keys.iter())
        .chain(input.conn_kind_keys.iter())
        .any(|k| k == key);
    if hit {
        Ok(())
    } else {
        Err(LanError::new("target-gone"))
    }
}

/// 执行期预检的唯一入口：容量档与存在性档都只在这里判。
/// ✓ 预检必须在 dispatch。
/// ✗ 不得下沉到 HTTP 端点层——命令语义的唯一实现点就是本文件，端点层再写一套就是
///   第二个写命令校验口径；且「按名字写配置」一族后端**只会成功**，无人预检时
///   认证后的远端能无限写入永不命中的幽灵键（配置只增不减）。
/// 依据：判定只读内存（配置表 + 设备缓存），不新增网络 / COM 调用，也不新增锁。
/// 位置：唯一调用点在 `run_live` 开头；各臂 ✗ 不再重复判。
/// ⚠ 输入用惰性闭包提供：读命令与不判的臂不必付两次锁读。
fn precheck_targets(
    cmd: &RemoteCommand,
    read: impl FnOnce() -> PrecheckInput,
) -> Result<(), LanError> {
    match cmd {
        RemoteCommand::ToggleDeviceTray { name } => {
            let input = read();
            tray_capacity(&input.tray_devices, name)
        }
        RemoteCommand::SetDeviceInfo {
            original,
            device_key,
            new_name,
            device_type,
            conn_kind,
        } => {
            let input = read();
            target_known(original, &input, &input.name_keys)?;
            kind_key_known(device_key, &input)?;
            // 覆盖族容量档（判据见 `override_capacity`）。别名空、或等于原名 =
            // 恢复默认（`apply_device_rename` 删净同芯名各形态键）⇒ 不占新增，不判。
            if !new_name.is_empty() && new_name != original {
                // 归并写入的键集 = {入口键, 短名键}（同 `apply_device_rename`）⇒
                // 两枚都要在场才算「本次不新增」，任一缺席即按新增计。
                override_capacity(&input.name_keys, original)?;
                override_capacity(&input.name_keys, &core_name(original))?;
            }
            // 空身份键后端只做 `remove("")`（两张覆盖表都不增长）⇒ 不判；
            // 空枚举值 = 清除覆盖（后端判空删键）⇒ 对应表不判。
            if !device_key.is_empty() {
                if !device_type.is_empty() {
                    override_capacity(&input.type_keys, device_key)?;
                }
                if !conn_kind.is_empty() {
                    override_capacity(&input.conn_kind_keys, device_key)?;
                }
            }
            Ok(())
        }
        RemoteCommand::ChangeDeviceGroup { name, group } => {
            let input = read();
            target_known(name, &input, &input.group_keys)?;
            // `group` 空串 = 移出分组（后端 `remove`）⇒ 永不判容量档；非空且键不在
            // 表内才是新增（判据见 `override_capacity`）。
            if !group.is_empty() {
                override_capacity(&input.group_keys, name)?;
            }
            Ok(())
        }
        RemoteCommand::ToggleDeviceHidden { name } => {
            let input = read();
            target_known(name, &input, &input.hidden_devices)?;
            hidden_capacity(&input.hidden_devices, name)
        }
        RemoteCommand::ToggleAudioDeviceHidden { name } => {
            let input = read();
            hidden_capacity(&input.hidden_audio_devices, name)
        }
        RemoteCommand::ToggleTaskbarDevicePin { name, device_id } => {
            let input = read();
            pin_capacity(name, device_id.is_some(), &input)
        }
        // ⚠ `toggle_audio_device_hidden` 只判容量档、不判存在档：目标是音频端点名，
        //   该值域只由 COM 枚举产出，内存侧（设备缓存是物理设备）无从判定——强行
        //   预检会把「新隐藏一台」全判成幽灵键 ⇒ 改为长度上界兜底（判据见
        //   `hidden_capacity`）。
        // ⚠ `toggle_taskbar_device_pin` 只判容量档、不判存在档：该支「本次是新增还是
        //   移出」取决于后端强制现查的硬件枚举，内存侧的排除腿只能覆盖一部分（见
        //   `pin_capacity`）；排除不了的一档仍由后端拒绝，压码口径见 `backend_error`。
        // ✗ 不得拿名称兜底键去判该支的存在档——名称键漏判不代表设备不存在。
        _ => Ok(()),
    }
}

/// `Live` 分支表：只做「按变体调用既有实现」，✗ 不得在这里重新实现任何业务逻辑
/// （与本机命令分叉 = 两套判据）。
/// ⚠ 线程口径：本函数跑在 tokio 工作线程，与既有 `#[tauri::command(async)]` 命令同类
///   线程——`toggle_device_tray` 本就在此类线程上调托盘刷新并 `emit` ⇒ 复用这些底层
///   函数不新增「子线程无超时等主线程」的边。
async fn run_live(app: &tauri::AppHandle, cmd: RemoteCommand) -> Result<Value, LanError> {
    use crate::commands as host;
    use RemoteCommand::*;
    // 执行期预检（容量 / 存在性）：判据与「为什么不在端点层」见 `precheck_targets`。
    precheck_targets(&cmd, read_precheck_input)?;
    match cmd {
        // 以下异步臂的阻塞段已在 commands 层 `spawn_blocking` 下放（WMI / COM / WinRT
        // / 端点枚举 / 同步等 STA 回话），本层直接 await，✗ 不得再套一层。
        GetDevices => ok(host::get_devices().await.map_err(backend_error)?),
        GetDevicesFresh => ok(host::get_devices_fresh().await.map_err(backend_error)?),
        GetAudioDevices => ok(host::get_audio_devices().await.map_err(backend_error)?),
        GetAudioSessions { device_id } => ok(host::get_audio_sessions(device_id)
            .await
            .map_err(backend_error)?),
        GetInputDevices => ok(host::get_input_devices().await.map_err(backend_error)?),
        GetSessionDevice { pid, direction } => ok(host::get_session_device(
            pid,
            direction.as_str().to_string(),
        )
        .await
        .map_err(backend_error)?),
        GetSessionsDeviceNames { pids } => ok(host::get_sessions_device_names(pids)
            .await
            .map_err(backend_error)?),
        GetSpatialSound { device_id } => ok(host::get_spatial_sound(device_id)
            .await
            .map_err(backend_error)?),
        // 纯内存不下放：状态读 SNAPSHOT 全局表（`commands.rs` A2DP 分区注释），无系统调用。
        A2dpGetStatus => ok(host::a2dp_get_status()),
        A2dpGetDevices => ok(host::a2dp_get_devices().await.map_err(backend_error)?),
        GetPinnedTaskbarList => ok(host::get_pinned_taskbar_list()
            .await
            .map_err(backend_error)?),
        // 纯内存不下放：包是编译期内嵌静态串，只做一次解析（同 `get_locale_pack` 的
        // 同步命令口径）。
        GetLocalePack => ok(host::get_locale_pack()),
        // 纯内存不下放：正向投影只克隆字段；CONFIG 锁在 `with_config` 内取，持锁区
        // 只做纯内存操作（架构纪律 1）。本调用点不在任何 `listen` 回调里。
        // ✗ 不得调 `host::get_config`：那是本机整份载荷，远程只允许 `RemoteConfig` 投影。
        GetConfig => ok(crate::config::with_config(project_remote_config)),
        ConnectBluetoothDevice { device_id, is_ble } => {
            ok(host::connect_bluetooth_device(device_id, is_ble)
                .await
                .map_err(backend_error)?)
        }
        DisconnectBluetoothDevice { device_id } => ok(host::disconnect_bluetooth_device(device_id)
            .await
            .map_err(backend_error)?),
        CheckBtConnection { device_id } => ok(host::check_bt_connection(device_id)
            .await
            .map_err(backend_error)?),
        A2dpConnectFromDevice {
            device_id,
            device_name,
        } => ok(host::a2dp_connect_from_device(device_id, device_name)
            .await
            .map_err(backend_error)?),
        // 纯内存不下放：只向控制器通道投递请求（`commands.rs` A2DP 分区注释），无等待。
        A2dpDisconnect => ok(host::a2dp_disconnect().map_err(backend_error)?),
        // 以下同步臂与本机 popup 调用同形态：配置锁 + `emit` + 日志追加，无 COM / WMI /
        // 成段文件 IO；`emit` 回调仍在调用线程执行（架构纪律 5），下游监听器自带
        // 「查退出标志 + 非阻塞入队」约束。
        SetDeviceInfo {
            original,
            device_key,
            new_name,
            device_type,
            conn_kind,
        } => {
            host::set_device_info(
                app.clone(),
                original,
                device_key,
                new_name,
                device_type,
                conn_kind,
            );
            Ok(Value::Null)
        }
        ChangeDeviceGroup { name, group } => {
            host::change_device_group(app.clone(), name, group);
            Ok(Value::Null)
        }
        ToggleDeviceHidden { name } => {
            host::toggle_device_hidden(app.clone(), name);
            Ok(Value::Null)
        }
        ToggleAudioDeviceHidden { name } => {
            host::toggle_audio_device_hidden(app.clone(), name);
            Ok(Value::Null)
        }
        ToggleDeviceTray { name } => ok(host::toggle_device_tray(app.clone(), name)
            .await
            .map_err(backend_error)?),
        ToggleTaskbarDevicePin { name, device_id } => {
            ok(
                host::toggle_taskbar_device_pin(app.clone(), name, device_id)
                    .await
                    .map_err(backend_error)?,
            )
        }
        SetDeviceVolume { device_id, volume } => ok(host::set_device_volume(device_id, volume)
            .await
            .map_err(backend_error)?),
        ToggleDeviceMute { device_id } => ok(host::toggle_device_mute(device_id)
            .await
            .map_err(backend_error)?),
        SetDeviceMute { device_id, muted } => ok(host::set_device_mute(device_id, muted)
            .await
            .map_err(backend_error)?),
        SetSessionVolume {
            session_id,
            device_id,
            volume,
        } => ok(host::set_session_volume(session_id, device_id, volume)
            .await
            .map_err(backend_error)?),
        SetSessionMute {
            session_id,
            device_id,
            muted,
        } => ok(host::set_session_mute(session_id, device_id, muted)
            .await
            .map_err(backend_error)?),
        // `device_id` 空串合法（跟随系统默认），commands 层直传既有分支处理。
        SetSessionDevice {
            pid,
            direction,
            device_id,
        } => ok(
            host::set_session_device(pid, direction.as_str().to_string(), device_id)
                .await
                .map_err(backend_error)?,
        ),
        SetDefaultDevice { device_id } => ok(host::set_default_device(app.clone(), device_id)
            .await
            .map_err(backend_error)?),
        SetSpatialSound {
            device_id,
            format_guid,
        } => ok(host::set_spatial_sound(device_id, format_guid)
            .await
            .map_err(backend_error)?),
        // 纯内存不下放：读 SMTC 快照副本投影，零 COM / 磁盘调用。
        GetMusicState => ok(host::get_music_state()),
        // 编码在 commands 层经 `run_blocking` 下放，仅回与当前快照匹配的封面。
        GetMusicCover { hash } => ok(host::get_music_cover(hash).await.map_err(backend_error)?),
        // 纯入队 fire-and-forget：不阻塞 tokio 工作线程，worker 执行后自行刷新快照。
        MusicPrevious => {
            host::music_previous();
            ok(())
        }
        MusicPlayPause => {
            host::music_play_pause();
            ok(())
        }
        MusicNext => {
            host::music_next();
            ok(())
        }
        MusicSwitchSession { next } => {
            host::music_switch_session(next);
            ok(())
        }
    }
}

/// 校验 + 执行的**唯一**入口（先 parse 再 run）。
/// ✓ HTTP 端点只准调本函数：`parse_command` 与 `Executor::run` 拆开只为可测；
///   绕开解析直呼 `run` = 未校验命令进入本机副作用。
/// 位置：唯一生产消费点是 `server` 的命令端点（额度准入之内）。
pub async fn execute(exec: &Executor, name: &str, args: &Value) -> Result<Value, LanError> {
    exec.run(parse_command(name, args)?).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 每条白名单命令的最小合法参数（测试样例的唯一来源）。
    fn sample(name: &str) -> serde_json::Value {
        match name {
            "get_devices"
            | "get_devices_fresh"
            | "get_audio_devices"
            | "get_input_devices"
            | "a2dp_get_status"
            | "a2dp_get_devices"
            | "get_pinned_taskbar_list"
            | "get_locale_pack"
            | "get_config"
            | "a2dp_disconnect"
            | "get_music_state"
            | "music_previous"
            | "music_play_pause"
            | "music_next" => {
                serde_json::json!({})
            }
            "get_music_cover" => serde_json::json!({"hash": "0123456789abcdef"}),
            "music_switch_session" => serde_json::json!({"direction": "next"}),
            "get_audio_sessions" => serde_json::json!({"deviceId": "d1"}),
            "get_session_device" => serde_json::json!({"pid": 7, "direction": "output"}),
            "get_sessions_device_names" => serde_json::json!({"pids": [7, 8]}),
            "get_spatial_sound" => serde_json::json!({"deviceId": "d1"}),
            "connect_bluetooth_device" => serde_json::json!({"deviceId": "d1", "isBle": false}),
            "disconnect_bluetooth_device" => serde_json::json!({"deviceId": "d1"}),
            "check_bt_connection" => serde_json::json!({"deviceId": "d1"}),
            "a2dp_connect_from_device" => {
                serde_json::json!({"deviceId": "d1", "deviceName": "耳机"})
            }
            "set_device_info" => serde_json::json!({
                "original": "设备", "deviceKey": "k1", "newName": "别名",
                "deviceType": "headphones", "connKind": "bluetooth"
            }),
            "change_device_group" => serde_json::json!({"name": "设备", "group": "Audio"}),
            "toggle_device_hidden" => serde_json::json!({"name": "设备"}),
            "toggle_audio_device_hidden" => serde_json::json!({"name": "设备"}),
            "toggle_device_tray" => serde_json::json!({"name": "设备"}),
            "toggle_taskbar_device_pin" => serde_json::json!({"name": "设备"}),
            "set_device_volume" => serde_json::json!({"deviceId": "d1", "volume": 0.5}),
            "toggle_device_mute" => serde_json::json!({"deviceId": "d1"}),
            "set_device_mute" => serde_json::json!({"deviceId": "d1", "muted": true}),
            "set_session_volume" => {
                serde_json::json!({"sessionId": "s1", "deviceId": "d1", "volume": 0.5})
            }
            "set_session_mute" => {
                serde_json::json!({"sessionId": "s1", "deviceId": "d1", "muted": true})
            }
            "set_session_device" => {
                serde_json::json!({"pid": 7, "direction": "input", "deviceId": "d1"})
            }
            "set_default_device" => serde_json::json!({"deviceId": "d1"}),
            "set_spatial_sound" => serde_json::json!({
                "deviceId": "d1", "formatGuid": "2fd3b0a6-9e97-4d0a-9046-2a8fbb89dc62"
            }),
            _ => serde_json::Value::Null,
        }
    }

    /// 判据：命令名不在白名单时**必须一次都不落到执行器**（走 execute 这个唯一入口，
    /// 只测 parse_command 抓不住「路由绕过分发直接执行」的接线错误）。
    /// 可证伪：删掉 `parse_command` 的 `_ => Err` 分支 ⇒ 记录条数从 0 变 1，转红。
    #[tokio::test]
    async fn blocked_command_never_reaches_executor() {
        for name in [
            "update_config",
            "open_url",
            "open_log_dir",
            "set_shortcut_recording",
            "set_device_shortcut",
            "remove_device_shortcut",
            "set_hotkey_config",
            "get_lan_control_access_code",
            "get_lan_control_status",
            "get_lan_control_interfaces",
            "set_lan_control_options",
            "set_lan_control_access_code",
            "reset_lan_control_access_code",
            "open_24g_device_file",
            "frontend_log",
            "set_window_theme",
        ] {
            let (exec, calls) = Executor::recording();
            let err = execute(&exec, name, &serde_json::json!({}))
                .await
                .expect_err("必须被拒");
            assert_eq!(err.code, "command-blocked", "{} 的拒绝理由不对", name);
            assert!(calls.lock().unwrap().is_empty(), "{} 却已调用执行器", name);
        }
    }

    /// 判据：空串在 popup 的既有调用里**有语义**，一律拒空会把真实路径判成 400。
    /// 逐条对应 popup-audio.js:964→1002（"" = 跟随系统默认）、common.js:952-968（"" = 恢复默认）、
    /// popup-devices.js:745（"" = 移出分组）、popup-devices.js:375（deviceName 允许空）。
    #[test]
    fn empty_values_with_defined_meaning_are_accepted() {
        assert!(parse_command(
            "set_session_device",
            &serde_json::json!({"pid":1,"direction":"output","deviceId":""})
        )
        .is_ok());
        assert!(parse_command(
            "set_device_info",
            &serde_json::json!({"original":"原始名","deviceKey":"","newName":"","deviceType":"","connKind":""})
        )
        .is_ok());
        assert!(parse_command(
            "change_device_group",
            &serde_json::json!({"name":"A","group":""})
        )
        .is_ok());
        assert!(parse_command(
            "a2dp_connect_from_device",
            &serde_json::json!({"deviceId":"xx","deviceName":""})
        )
        .is_ok());
        assert!(parse_command(
            "set_spatial_sound",
            &serde_json::json!({"deviceId":"xx","formatGuid":null})
        )
        .is_ok());
    }

    /// 判据：上限取现仓真值——别名 32 字符（`config::MAX_DISPLAY_NAME_CHARS`），
    /// ✗ 不是 256；设备 id 才允许到 `Limits::MAX_ID_BYTES`（512 字节）。
    /// ✓ 开头一行字面对账钉住界值本身：其余格都从常量取界（改界时它们跟着挪、照样绿），
    ///   只有这一行把「生产侧改界」变成必红。
    /// 依据：AGENTS 验收纪律禁「判据自己重算」——用例里另写一遍公式（或字面界值）对
    ///   「常量被改」以外的情形全盲，界值与判定分两档断才各自可复核。
    /// 可证伪：把 `MAX_ID_BYTES` 改成 513 ⇒ 首行字面对账转红；删 `check_id` 的 512 字节臂 /
    ///   删 `check_group` 的枚举域臂 ⇒ 对应判定格转红。
    #[test]
    fn limits_use_the_repository_values() {
        assert_eq!(
            (
                Limits::MAX_ID_BYTES,
                Limits::MAX_NAME_CHARS,
                MAX_DISPLAY_NAME_CHARS
            ),
            (512, 256, 32),
            "界值变了要同批改协议文档与手机端，不得只改常量"
        );
        let ok = "名".repeat(MAX_DISPLAY_NAME_CHARS);
        assert!(parse_command(
            "set_device_info",
            &serde_json::json!({"original":"o","deviceKey":"k","newName":ok,"deviceType":"","connKind":""})
        )
        .is_ok());
        let over = "名".repeat(MAX_DISPLAY_NAME_CHARS + 1);
        assert_eq!(
            parse_command(
                "set_device_info",
                &serde_json::json!({"original":"o","deviceKey":"k","newName":over,"deviceType":"","connKind":""})
            )
            .err()
            .map(|e| e.code),
            Some("bad-argument".to_string())
        );
        assert!(
            parse_command(
                "set_device_info",
                &serde_json::json!({"original":"o","deviceKey":"k","newName":"","deviceType":"headphone","connKind":"wired"})
            )
            .is_err(),
            "deviceType 必须 ∈ config::DEVICE_TYPES"
        );
        // id 族上限：正好到线要收、越线一字节要拒。
        assert!(parse_command(
            "set_default_device",
            &serde_json::json!({"deviceId": "x".repeat(Limits::MAX_ID_BYTES)})
        )
        .is_ok());
        assert_eq!(
            parse_command(
                "set_default_device",
                &serde_json::json!({"deviceId": "x".repeat(Limits::MAX_ID_BYTES + 1)})
            )
            .err()
            .map(|e| e.code),
            Some("bad-argument".to_string()),
            "设备 id 越线必须拒"
        );
        // 显示名族的上限是 256 **字符**（别名另有 32 字符上限，见上面）：到线收、越线拒。
        assert!(parse_command(
            "toggle_device_hidden",
            &serde_json::json!({"name": "名".repeat(Limits::MAX_NAME_CHARS)})
        )
        .is_ok());
        assert_eq!(
            parse_command(
                "toggle_device_hidden",
                &serde_json::json!({"name": "名".repeat(Limits::MAX_NAME_CHARS + 1)})
            )
            .err()
            .map(|e| e.code),
            Some("bad-argument".to_string()),
            "显示名越线必须拒"
        );
        // 分组族的枚举域：表外的值写了前端渲染不出标签。
        assert_eq!(
            parse_command(
                "change_device_group",
                &serde_json::json!({"name": "设备", "group": "Nope"})
            )
            .err()
            .map(|e| e.code),
            Some("bad-argument".to_string()),
            "group 必须 ∈ GROUP_CATEGORIES"
        );
    }

    /// 判据：未知字段与越界音量都要拒（防「参数靠后端自己兜」的两套判据）。
    #[test]
    fn arguments_are_validated_before_dispatch() {
        assert_eq!(
            parse_command(
                "set_default_device",
                &serde_json::json!({"deviceId": "x", "extra": 1})
            )
            .err()
            .map(|e| e.code),
            Some("bad-argument".to_string())
        );
        for volume in [
            serde_json::json!(-0.1),
            serde_json::json!(1.1),
            serde_json::json!("0.5"),
            serde_json::json!(null),
            serde_json::json!(f64::NAN),
        ] {
            let args = serde_json::json!({"deviceId": "x", "volume": volume});
            assert_eq!(
                parse_command("set_device_volume", &args)
                    .err()
                    .map(|e| e.code),
                Some("bad-argument".to_string()),
                "音量必须为 0..=1 的有限数: {}",
                volume
            );
        }
        assert!(parse_command(
            "set_device_volume",
            &serde_json::json!({"deviceId": "x", "volume": 0.35})
        )
        .is_ok());
    }

    /// 判据：`direction` 只能 input/output；批量 pids 最多 64；空 deviceId 拒绝。
    /// 可证伪：删 `check_guid` 的整段形状校验（改成直接回原串）⇒ GUID 两条断言转红；
    /// 删 `check_name` 的空白臂 ⇒ 空白名断言转红。
    #[test]
    fn enums_and_limits_are_enforced() {
        assert!(parse_command(
            "set_session_device",
            &serde_json::json!({"pid": 1, "direction": "render", "deviceId": "x"})
        )
        .is_err());
        let mut pids = Vec::new();
        for i in 0..65 {
            pids.push(serde_json::json!(i));
        }
        assert!(parse_command(
            "get_sessions_device_names",
            &serde_json::json!({"pids": pids})
        )
        .is_err());
        assert!(parse_command(
            "set_device_volume",
            &serde_json::json!({"deviceId": "  ", "volume": 0.5})
        )
        .is_err());
        // 纯空白同样算空白：trim 后为空即拒，✗ 不得写出一条空白显示名键。
        assert_eq!(
            parse_command("toggle_device_hidden", &serde_json::json!({"name": "   "}))
                .err()
                .map(|e| e.code),
            Some("bad-argument".to_string()),
            "纯空白 name 必须拒"
        );
        // GUID 形状：该串直通 WinRT 激活参数，非 8-4-4-4-12 一律不得进入系统调用。
        for bad in [
            "not-a-guid",
            "2fd3b0a6-9e97-4d0a-9046-2a8fbb89dc6",
            "2fd3b0a6-9e97-4d0a-9046-2a8fbb89dc6z",
            "2fd3b0a69e974d0a90462a8fbb89dc62",
            "",
        ] {
            assert_eq!(
                parse_command(
                    "set_spatial_sound",
                    &serde_json::json!({"deviceId": "d1", "formatGuid": bad})
                )
                .err()
                .map(|e| e.code),
                Some("bad-argument".to_string()),
                "非法 GUID 形状必须拒: {bad}"
            );
        }
        assert!(parse_command(
            "set_spatial_sound",
            &serde_json::json!({"deviceId": "d1", "formatGuid": "{2FD3B0A6-9E97-4D0A-9046-2A8FBB89DC62}"})
        )
        .is_ok());
    }

    /// 判据：写/读分类只有 `is_mutation` 一个来源（`check_bt_connection` 属**只读**，
    /// 不得进串行写队列——否则一次链路查询能阻塞全部音量操作）。
    #[test]
    fn read_commands_stay_out_of_the_mutation_queue() {
        assert!(!is_mutation("check_bt_connection"));
        assert!(!is_mutation("get_devices"));
        assert!(!is_mutation("get_music_state"));
        assert!(!is_mutation("get_music_cover"));
        assert!(is_mutation("set_device_volume"));
        assert!(is_mutation("toggle_device_tray"));
        assert!(is_mutation("music_play_pause"));
        assert!(is_mutation("music_switch_session"));
    }

    #[test]
    fn music_cover_hash_must_be_nonzero_16_hex_digits() {
        for bad in [
            "",
            "0000000000000000",
            "1234",
            "0123456789abcdef0",
            "0123456789abcdeg",
            "0x0123456789abcd",
        ] {
            assert_eq!(
                parse_command("get_music_cover", &serde_json::json!({"hash": bad}))
                    .err()
                    .map(|e| e.code),
                Some("bad-argument".to_string()),
                "非法封面哈希必须拒: {bad}"
            );
        }
        assert!(matches!(
            parse_command(
                "get_music_cover",
                &serde_json::json!({"hash": "fedcba9876543210"})
            ),
            Ok(RemoteCommand::GetMusicCover {
                hash: 0xfedc_ba98_7654_3210
            })
        ));
    }

    /// 判据：滑动切换只认 `next` / `prev` 两档方向，其它值（含空串、大小写变体、非串、缺字段）
    /// 一律 `bad-argument`——手势语义只有一处口径，✗ 不得让后端替前端兜「按不了算哪个方向」。
    /// 可证伪：把 `"prev"` 分支删掉 ⇒ 向前那条转红；把兜底改成 `_ => true` ⇒ 非法值那批转红。
    #[test]
    fn music_switch_direction_accepts_only_next_and_prev() {
        assert!(matches!(
            parse_command(
                "music_switch_session",
                &serde_json::json!({"direction": "next"})
            ),
            Ok(RemoteCommand::MusicSwitchSession { next: true })
        ));
        assert!(matches!(
            parse_command(
                "music_switch_session",
                &serde_json::json!({"direction": "prev"})
            ),
            Ok(RemoteCommand::MusicSwitchSession { next: false })
        ));
        for bad in [
            serde_json::json!({"direction": ""}),
            serde_json::json!({"direction": "NEXT"}),
            serde_json::json!({"direction": "left"}),
            serde_json::json!({"direction": 1}),
            serde_json::json!({}),
            serde_json::json!({"direction": "next", "step": 1}),
        ] {
            assert_eq!(
                parse_command("music_switch_session", &bad)
                    .err()
                    .map(|e| e.code),
                Some("bad-argument".to_string()),
                "非法切换方向必须拒: {bad}"
            );
        }
    }

    /// 判据：白名单集合与「清单里每个名字都能解析」成对——手抄两份必然漂移。
    /// 可证伪：往 `ALLOWED_COMMANDS` 加一个名字而不给 `sample()` 分支 ⇒ 该用例转红
    /// （样例落成 `Null`，非对象参数解析必失败）。
    #[test]
    fn every_allowed_command_has_a_parser_and_sample_arguments() {
        for name in ALLOWED_COMMANDS {
            assert!(
                parse_command(name, &sample(name)).is_ok(),
                "{} 样例解析失败",
                name
            );
        }
    }

    /// 判据：`ALLOWED_COMMANDS` 必须恰为读写两表的并集（38 条、无重复）——
    /// 三份手抄清单里任何一份漂移都在这里转红。
    /// 可证伪：往白名单挪进 `update_config` ⇒ 并集等值断言转红。
    #[test]
    fn whitelist_equals_read_plus_write_lists() {
        let mut union: Vec<&str> = READ_COMMANDS
            .iter()
            .chain(WRITE_COMMANDS.iter())
            .copied()
            .collect();
        union.sort_unstable();
        let mut deduped: Vec<&str> = union.clone();
        deduped.dedup();
        assert_eq!(deduped.len(), union.len(), "读写两表存在重名命令");
        let mut allowed: Vec<&str> = ALLOWED_COMMANDS.to_vec();
        allowed.sort_unstable();
        assert_eq!(allowed, union, "白名单必须等于读写两表的并集");
    }

    /// 判据：白名单名 → 变体 → 命令名必须逐字往返相等——钉住「解析 match、
    /// `RemoteCommand` 变体集、`cmd_name` 表、白名单清单」四者同源。
    /// 可证伪：`cmd_name` 里把某臂改成 `toggle_device_tray1`（与白名单漂移）⇒ 转红。
    #[test]
    fn whitelist_roundtrips_through_variants() {
        for name in ALLOWED_COMMANDS {
            let cmd = parse_command(name, &sample(name)).expect("白名单样例必须可解析");
            assert_eq!(cmd_name(&cmd), name, "变体名与白名单字面量漂移");
        }
    }

    /// 判据：`GROUP_CATEGORIES` 必须与前端 `window.CATEGORIES` 的 `key` 逐字同步——
    /// 手抄跨语言两份清单必然漂移，写进前端不认识的分组 = 设备卡分组标签渲染成空。
    /// 可证伪：往 common.js 的表里加一行 key 而不同步 Rust 常量 ⇒ 本用例转红。
    #[test]
    fn group_categories_stay_in_sync_with_popup_table() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("dist")
            .join("scripts")
            .join("common.js");
        let src = std::fs::read_to_string(&path).expect("common.js 必须随仓库可读");
        let marker = "window.CATEGORIES = [";
        let start = src.find(marker).expect("CATEGORIES 定义必须存在");
        let block = &src[start
            ..src[start..]
                .find("];")
                .map(|e| start + e)
                .expect("CATEGORIES 定义必须闭合")];
        let mut keys: Vec<&str> = Vec::new();
        let mut rest = block;
        while let Some(pos) = rest.find("key: \"") {
            rest = &rest[pos + "key: \"".len()..];
            let end = rest.find('"').expect("key 字面量必须闭合");
            keys.push(&rest[..end]);
            rest = &rest[end..];
        }
        assert_eq!(keys, GROUP_CATEGORIES.to_vec(), "前后端分组键清单已漂移");
    }

    /// 判据：两枚**执行期**契约码必须逐字钉住——写错字母不会有任何东西转红
    /// （`LanError::new` 对未知码静默归一到 `unsupported`，见 `model::canonical_code`）。
    /// 可证伪：把 `backend_error` 的码改成 `"busy"` ⇒ 第一条转红；
    /// 把 `ok` 的失败码改成 `"target-gone"` ⇒ 第二条转红。
    #[test]
    fn execution_time_codes_are_pinned() {
        assert_eq!(
            backend_error("拔掉的端点").code,
            "target-gone",
            "执行期失败必须是 target-gone"
        );
        // 键不是字符串的映射表：`serde_json::to_value` 造不出合法 JSON，必失败。
        // ⚠ NaN 不算——`to_value` 把 NaN/INF 静默转成 `null`，用它当夹具测不到这条臂。
        let mut bad = std::collections::HashMap::new();
        bad.insert(vec![1u8], 1u8);
        let err = ok(bad).expect_err("非字符串键的映射必须序列化失败");
        assert_eq!(err.code, "unsupported", "序列化失败必须归 unsupported");
    }

    /// 判据：含路径的长错误串落详细档前必须被钳到上界——上界之外的原文要消失，头部线索要留下。
    /// 依据：哨兵刻意放在上界之后，只有「真的钳过」才会让它不见。
    /// 可证伪：把 `clip_detail` 换成 `detail.to_string()`（不钳）⇒ 长度与哨兵两条同批红；
    ///   去掉省略号 ⇒ 「必须留可见标记」红。
    #[test]
    fn long_backend_details_are_clipped_before_the_log() {
        let raw = format!(
            "C:\\Users\\dev\\AppData\\Roaming\\PeriTray\\{}越界哨兵",
            "藏".repeat(DETAIL_LOG_CHARS)
        );
        let clipped = clip_detail(&raw);
        assert!(
            clipped.chars().count() <= DETAIL_LOG_CHARS,
            "落盘一行的宽度必须由上界界定，不得随原文膨胀"
        );
        assert!(clipped.ends_with('…'), "截断必须留下可见标记");
        assert!(!clipped.contains("越界哨兵"), "上界之外的原文不得落盘");
        assert!(
            clipped.contains("C:\\Users\\"),
            "头部线索要留住，否则详细档失去定位价值"
        );
        assert_eq!(
            clip_detail("短到不必动"),
            "短到不必动",
            "上界之内的原文不得被改动"
        );
    }

    /// 判据：钳位必须真的接在执行期失败那条腿上——只在 `clip_detail` 里截而调用点绕开它，
    ///   等于没有钳位。
    /// 可证伪：把 `backend_error` 里的 `clip_detail(&detail.into())` 换成裸 `detail.into()` ⇒ 转红。
    #[test]
    fn backend_error_detail_passes_the_clip() {
        let src = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src/lan_control/dispatch.rs"
        ))
        .expect("dispatch.rs 必须随仓库可读");
        let head = "fn backend_error(detail: impl Into<String>) -> LanError {";
        let start = src.find(head).expect("backend_error 定义必须存在");
        let body = &src[start..start + src[start..].find("\n}").expect("函数体必须闭合")];
        assert!(
            body.contains("clip_detail("),
            "执行期失败的原文必须过唯一那道钳位"
        );
    }

    /// 构造预检输入夹具：在册槽位核心名与托盘名单按用例给，其余键集合留空。
    /// ✗ 用例判据里不得重算生产口径（需要更多键集合时自行填字段）。
    fn fixture(snapshot: &[&str], tray: &[&str]) -> PrecheckInput {
        PrecheckInput {
            snapshot_cores: snapshot.iter().map(|s| s.to_string()).collect(),
            snapshot_keys: Vec::new(),
            tray_devices: tray.iter().map(|s| s.to_string()).collect(),
            name_keys: Vec::new(),
            group_keys: Vec::new(),
            type_keys: Vec::new(),
            conn_kind_keys: Vec::new(),
            hidden_devices: Vec::new(),
            hidden_audio_devices: Vec::new(),
            pinned_taskbar: Vec::new(),
        }
    }

    /// 判据：托盘名额已满时本次若是「新增」⇒ `busy`；已满但目标在册（本次是移出）
    /// 与未满的新增都放行。
    /// ✗ 满位不得压成 `target-gone`——那会把「已达上限」说成「设备已不在」。
    /// 可证伪：删 `tray_capacity` 的 `busy` 分支 ⇒ 第一条断言转红。
    #[test]
    fn full_tray_capacity_maps_to_busy() {
        let seeded: Vec<&str> = (0..TRAY_DEVICE_LIMIT).map(|_| "在册").collect();
        let busy = precheck_targets(
            &RemoteCommand::ToggleDeviceTray {
                name: "第 N+1 台".to_string(),
            },
            || fixture(&[], &seeded),
        )
        .expect_err("名额已满的新增必须拒");
        assert_eq!(busy.code, "busy", "达上限要说成忙，不能说成设备已不在");
        assert!(
            precheck_targets(
                &RemoteCommand::ToggleDeviceTray {
                    name: "在册".to_string()
                },
                || fixture(&[], &seeded)
            )
            .is_ok(),
            "已满时的**移出**语义不得被容量档误伤"
        );
        assert!(
            precheck_targets(
                &RemoteCommand::ToggleDeviceTray {
                    name: "第 N 台".to_string()
                },
                || fixture(&[], &["在册"])
            )
            .is_ok(),
            "未满时的新增放行"
        );
    }

    /// 判据：隐藏表已满时「新增」拒为 `busy`，上界内新增放行；**移出既有成员
    /// 在已满时仍必须成功**（否则远端关掉的隐藏项再也退不掉）。
    /// 可证伪：删 `hidden_capacity` 的上界分支 ⇒ 满位断言转红；
    /// 把「目标在册」也一并拒掉 ⇒ 移出断言转红。
    #[test]
    fn hidden_lists_are_capped_on_new_entries() {
        let seeded: Vec<String> = (0..Limits::MAX_HIDDEN_ENTRIES)
            .map(|i| format!("在册{i}"))
            .collect();
        let one_short = seeded[..Limits::MAX_HIDDEN_ENTRIES - 1].to_vec();
        let full = |hidden: &[String], hidden_audio: &[String]| PrecheckInput {
            snapshot_cores: Vec::new(),
            snapshot_keys: Vec::new(),
            tray_devices: Vec::new(),
            name_keys: Vec::new(),
            group_keys: Vec::new(),
            type_keys: Vec::new(),
            conn_kind_keys: Vec::new(),
            hidden_devices: hidden.to_vec(),
            hidden_audio_devices: hidden_audio.to_vec(),
            pinned_taskbar: Vec::new(),
        };
        assert!(
            precheck_targets(
                &RemoteCommand::ToggleAudioDeviceHidden {
                    name: "新端点".to_string()
                },
                || full(&[], &one_short)
            )
            .is_ok(),
            "上界内还有一格时新增必须放行"
        );
        // 空快照下物理隐藏的存在档 fail-open，由容量档兜住无界新增。
        for ghost in [
            RemoteCommand::ToggleAudioDeviceHidden {
                name: "幽灵端点".to_string(),
            },
            RemoteCommand::ToggleDeviceHidden {
                name: "幽灵设备".to_string(),
            },
        ] {
            let err = precheck_targets(&ghost, || full(&seeded, &seeded))
                .expect_err("达上界的新增必须拒");
            assert_eq!(err.code, "busy", "达上界要说成忙，✗ 不得说成设备已不在");
        }
        for removal in [
            RemoteCommand::ToggleAudioDeviceHidden {
                name: "在册0".to_string(),
            },
            RemoteCommand::ToggleDeviceHidden {
                name: "在册0".to_string(),
            },
        ] {
            assert!(
                precheck_targets(&removal, || full(&seeded, &seeded)).is_ok(),
                "已满时移出在册项不得被上界拦住"
            );
        }
    }

    /// 判据：钉位表满时，**只有内存侧能排除「本次是移出」**才拒 `busy`；
    /// 排除不了的（带端点 id / 快照键不可用 / 名称键在册 / 同芯名另有键在册）一律
    /// 放行给后端。
    /// ✗ 不得拿名称兜底键去判该支的存在档——保守兜底只覆盖能排除的那一档。
    /// 可证伪：删 `pin_capacity` 的 `busy` 分支 ⇒ 第一条断言转红；
    /// 把四条排除腿任意一条改成「一律拒」⇒ 对应断言转红。
    #[test]
    fn full_taskbar_pins_reject_only_provable_new_entries() {
        let name = "幽灵设备";
        let name_key = DeviceKey::Name(core_name(name)).encode();
        let pins = |keys: &[&str]| {
            (0..PINNED_TASKBAR_LIMIT)
                .map(|i| crate::config::PinnedDevice {
                    key: keys.get(i).copied().unwrap_or("c-无关键").to_string(),
                    fallback: None,
                    alias: None,
                })
                .collect::<Vec<_>>()
        };
        let case = |pinned: &[&str], keys: &[(&str, &str)]| {
            let mut input = fixture(&[], &[]);
            input.pinned_taskbar = pins(pinned);
            input.snapshot_keys = keys
                .iter()
                .map(|(c, k)| (c.to_string(), k.to_string()))
                .collect();
            input
        };
        let pin_cmd = |device_id: Option<String>| RemoteCommand::ToggleTaskbarDevicePin {
            name: name.to_string(),
            device_id,
        };
        let code = |input: PrecheckInput, device_id: Option<String>| {
            precheck_targets(&pin_cmd(device_id), || input)
                .err()
                .map(|e| e.code)
        };
        assert_eq!(
            code(case(&[], &[("别的设备", "c-别的")]), None),
            Some("busy".to_string()),
            "满位且内存侧能排除移出时，要说成忙，✗ 不得说成设备已不在"
        );
        assert_eq!(
            code(case(&[&name_key], &[("别的设备", "c-别的")]), None),
            None,
            "名称兜底键已在钉位表 = 本次是移出，满位照样放行"
        );
        assert_eq!(
            code(case(&["c-容器键"], &[("幽灵设备", "c-容器键")]), None),
            None,
            "同一台设备的另一枚身份键在册 ⇒ 名称键漏判不代表新增"
        );
        assert_eq!(
            code(case(&[], &[]), None),
            None,
            "快照身份键不可用时不判，口径同 target_known"
        );
        assert_eq!(
            code(case(&[], &[("别的设备", "c-别的")]), Some("端点id".into())),
            None,
            "带端点 id 那支的键要经 COM 枚举换算，内存侧无从排除移出"
        );
        assert_eq!(
            code(
                {
                    let mut short = case(&[], &[("别的设备", "c-别的")]);
                    short.pinned_taskbar.pop();
                    short
                },
                None
            ),
            None,
            "未满一格时新增放行"
        );
    }

    /// 判据：写配置的四支「按名字」命令里，凡内存侧**能判定**的三支，幽灵目标必须在
    /// 落到后端之前被拒（`target-gone`），真实目标照常成功；空快照无从判定 ⇒ 放行。
    /// 可证伪：删 `precheck_targets` 里对应臂（或让 `target_known` 直接回 Ok）
    /// ⇒ 幽灵断言整批转红；把空快照也判成拒 ⇒ 放行断言转红。
    #[test]
    fn ghost_targets_are_rejected_before_the_write() {
        let snapshot = ["在场设备"];
        let ghost = RemoteCommand::SetDeviceInfo {
            original: "幽灵设备".to_string(),
            device_key: "k".to_string(),
            new_name: String::new(),
            device_type: String::new(),
            conn_kind: String::new(),
        };
        assert_eq!(
            precheck_targets(&ghost, || fixture(&snapshot, &[]))
                .err()
                .map(|e| e.code),
            Some("target-gone".to_string()),
            "幽灵 original 必须被拒"
        );
        assert!(
            precheck_targets(&ghost, || fixture(&[], &[])).is_ok(),
            "空快照不得判成「不存在」"
        );
        let real = RemoteCommand::SetDeviceInfo {
            original: "在场设备".to_string(),
            device_key: "k".to_string(),
            new_name: String::new(),
            device_type: String::new(),
            conn_kind: String::new(),
        };
        assert!(
            precheck_targets(&real, || fixture(&snapshot, &[])).is_ok(),
            "真实目标必须照常放行（清除覆盖语义不受预检影响）"
        );
        // 长形态入口：芯名与快照一致即命中（`apply_device_rename` 的归并口径）。
        let long_form = RemoteCommand::ChangeDeviceGroup {
            name: "扬声器 (在场设备)".to_string(),
            group: String::new(),
        };
        assert!(
            precheck_targets(&long_form, || fixture(&snapshot, &[])).is_ok(),
            "带括号原串要按芯名命中快照"
        );
        for ghost in [
            RemoteCommand::ChangeDeviceGroup {
                name: "幽灵设备".to_string(),
                group: "Audio".to_string(),
            },
            RemoteCommand::ToggleDeviceHidden {
                name: "幽灵设备".to_string(),
            },
        ] {
            assert_eq!(
                precheck_targets(&ghost, || fixture(&snapshot, &[]))
                    .err()
                    .map(|e| e.code),
                Some("target-gone".to_string()),
                "幽灵目标必须被拒"
            );
        }
        // 既有配置键也算「存在」：设备已不在快照但表里还有它的键 ⇒ 可清理。
        let mut with_key = fixture(&snapshot, &[]);
        with_key.hidden_devices.push("已拔出设备".to_string());
        assert!(
            precheck_targets(
                &RemoteCommand::ToggleDeviceHidden {
                    name: "已拔出设备".to_string()
                },
                || with_key
            )
            .is_ok(),
            "命中既有配置键即视为存在"
        );
        // 音频隐藏未达上界时只过容量档、不判存在档；任务栏钉选两档都不判——
        // 合法新增必须到得了后端，判据见 `precheck_targets` 的注释。
        for passthrough in [
            RemoteCommand::ToggleAudioDeviceHidden {
                name: "幽灵端点".to_string(),
            },
            RemoteCommand::ToggleTaskbarDevicePin {
                name: "幽灵设备".to_string(),
                device_id: None,
            },
        ] {
            assert!(
                precheck_targets(&passthrough, || fixture(&snapshot, &[])).is_ok(),
                "该支的判定域不在内存里，预检不得插手"
            );
        }
    }

    /// 判据：`set_device_info.deviceKey` 非空时必须在册（设备快照的身份键 ∪ 两张覆盖表
    /// 的既有键），不在册 ⇒ `target-gone`；空串（清除覆盖）与身份键集为空的快照一律放行。
    /// 依据：幽灵键是**净增**——`config::apply_kind_entry` 在「键非空 ∧ 值合法」时 insert，
    ///   这两张表既无长度上界、也无按设备在场性的清理（唯一删键路径是同一枚键自己写入
    ///   空值 / 非法值），`Limits::MAX_ID_BYTES`（512 字节）只限单条长度不限条数。
    /// 可证伪：让 `kind_key_known` 恒回 `Ok` ⇒ 只有幽灵键断言转红；把空串一并判掉 ⇒
    ///   只有清除腿断言转红；删掉空快照放行 ⇒ 只有冷启动断言转红；
    ///   去掉覆盖表键那一半 ⇒ 只有离线设备断言转红。
    #[test]
    fn unregistered_device_key_cannot_grow_the_kind_tables() {
        let keyed = || {
            let mut input = fixture(&["在场设备"], &[]);
            input
                .snapshot_keys
                .push(("在场设备".to_string(), "k-in-snapshot".to_string()));
            input.type_keys.push("k-in-tables".to_string());
            input
        };
        let cmd = |key: &str| RemoteCommand::SetDeviceInfo {
            original: "在场设备".to_string(),
            device_key: key.to_string(),
            new_name: String::new(),
            device_type: "headphones".to_string(),
            conn_kind: String::new(),
        };
        assert!(
            precheck_targets(&cmd("k-in-snapshot"), keyed).is_ok(),
            "在册（命中快照身份键）必须放行"
        );
        assert!(
            precheck_targets(&cmd("k-in-tables"), keyed).is_ok(),
            "设备已拔掉但覆盖表里还有它的键 ⇒ 改离线设备的类型是既有语义，不得误杀"
        );
        assert_eq!(
            precheck_targets(&cmd("k-ghost"), keyed)
                .err()
                .map(|e| e.code),
            Some("target-gone".to_string()),
            "幽灵 deviceKey 必须落到后端之前被拒"
        );
        assert!(
            precheck_targets(&cmd(""), keyed).is_ok(),
            "空 deviceKey = 清除覆盖，不得被在册判据误伤"
        );
        assert!(
            precheck_targets(&cmd("k-ghost"), || fixture(&["在场设备"], &[])).is_ok(),
            "快照没有身份键（默认配置下缓存恒空）时无从判定 ⇒ 放行，口径同 target_known"
        );
    }

    /// 判据：四张覆盖表（命名 / 类型 / 连接 / 分组）满位时**新增键**拒 `busy`；满位时
    ///   覆盖既有键、清除（空别名 / 空身份键 / 空枚举值）与移出分组仍必须成功，
    ///   未达上界的新增放行。
    /// 依据：夹具的快照字段全空 = 默认配置机器，两档存在性判据都 fail-open
    ///   ⇒ 容量档是对该类机器无界增长唯一生效的一腿（判据见 `override_capacity`）。
    /// 可证伪（每条放行腿各注入一次，各红**恰好一条**断言）：
    ///   让 `override_capacity` 恒回 `Ok`（= 整段容量档判定失效）⇒ 只有「满位新增拒」断言红；
    ///   删「键已在表内」腿（helper 只判长度）⇒ 只有「满位覆盖」断言红；
    ///   删「空别名 = 清除」守卫（别名腿无条件判）⇒ 只有「满位清除」断言红；
    ///   把 `group` 非空判定改成一律判 ⇒ 只有「满位移出分组」断言红；
    ///   把上界判定提前一格（只剩一格也拒）⇒ 只有「未满新增放行」断言红。
    #[test]
    fn override_tables_are_capped_only_on_new_keys() {
        let seeded: Vec<String> = (0..Limits::MAX_OVERRIDE_ENTRIES)
            .map(|i| format!("在册{i}"))
            .collect();
        // 快照字段全空 = 默认配置机器：存在性两档整体放行，只剩容量档生效。
        let full = || PrecheckInput {
            snapshot_cores: Vec::new(),
            snapshot_keys: Vec::new(),
            tray_devices: Vec::new(),
            name_keys: seeded.clone(),
            group_keys: seeded.clone(),
            type_keys: seeded.clone(),
            conn_kind_keys: seeded.clone(),
            hidden_devices: Vec::new(),
            hidden_audio_devices: Vec::new(),
            pinned_taskbar: Vec::new(),
        };
        let one_short = || {
            let mut input = full();
            input.name_keys.pop();
            input.group_keys.pop();
            input.type_keys.pop();
            input.conn_kind_keys.pop();
            input
        };
        let info = |original: &str, key: &str, alias: &str, kind: &str, conn: &str| {
            RemoteCommand::SetDeviceInfo {
                original: original.to_string(),
                device_key: key.to_string(),
                new_name: alias.to_string(),
                device_type: kind.to_string(),
                conn_kind: conn.to_string(),
            }
        };
        // 满位 + 新增：命名 / 类型 / 连接 / 分组各一条（枚举值取合法域内，与写入
        // 侧同形态；分组值取 GROUP_CATEGORIES）。
        for ghost in [
            info("幽灵设备", "在册0", "别名", "", ""),
            info("在册0", "k-幽灵", "", "headphones", ""),
            info("在册0", "k-幽灵", "", "", "bluetooth"),
            RemoteCommand::ChangeDeviceGroup {
                name: "幽灵设备".to_string(),
                group: "Audio".to_string(),
            },
        ] {
            let err = precheck_targets(&ghost, full).expect_err("满位的新增键必须拒");
            assert_eq!(err.code, "busy", "达上界要说成忙，✗ 不得说成设备已不在");
        }
        // 腿①：已满但键都在表内 ⇒ 本次是覆盖不是新增，必须放行。
        for overwrite in [
            info("在册0", "在册1", "新别名", "speaker", "wired"),
            RemoteCommand::ChangeDeviceGroup {
                name: "在册2".to_string(),
                group: "Audio".to_string(),
            },
        ] {
            assert!(
                precheck_targets(&overwrite, full).is_ok(),
                "已满时覆盖既有键不得被上界误杀"
            );
        }
        // 腿②：满位时清除语义（空别名 / 空身份键 / 空枚举值）仍放行——否则满位
        // 把退表锁死，远端再也清不掉任何一条覆盖。
        for clear in [
            info("幽灵设备", "在册0", "", "", ""),
            info("幽灵设备", "", "", "speaker", "wired"),
            info("幽灵设备", "k-幽灵", "", "", ""),
        ] {
            assert!(
                precheck_targets(&clear, full).is_ok(),
                "满位时清除语义不得被一并锁死"
            );
        }
        // 腿③：满位时移出分组（`group` 空串 = 后端 remove）必须放行。
        assert!(
            precheck_targets(
                &RemoteCommand::ChangeDeviceGroup {
                    name: "幽灵设备".to_string(),
                    group: String::new(),
                },
                full
            )
            .is_ok(),
            "满位时移出分组不得被上界拦住"
        );
        // 腿④：四张表都还剩一格时，新键放行（上界只拦「越界的那一次」）。
        for fresh in [
            info("幽灵设备", "k-幽灵", "别名", "headphones", "bluetooth"),
            RemoteCommand::ChangeDeviceGroup {
                name: "幽灵设备".to_string(),
                group: "Audio".to_string(),
            },
        ] {
            assert!(
                precheck_targets(&fresh, one_short).is_ok(),
                "覆盖表未满时新键必须放行"
            );
        }
    }

    /// 判据：`formatGuid` 是**必填**字段——「关闭」用显式 `null`，缺失属参数不完整。
    /// 可证伪：把 `SpatialSetArgs::format_guid` 改回 `Option<String>` ⇒ 第一条转红。
    #[test]
    fn missing_format_guid_is_rejected() {
        assert_eq!(
            parse_command("set_spatial_sound", &serde_json::json!({"deviceId": "d1"}))
                .err()
                .map(|e| e.code),
            Some("bad-argument".to_string()),
            "缺 formatGuid 不得被当成「关闭」"
        );
        assert_eq!(
            parse_command(
                "set_spatial_sound",
                &serde_json::json!({"deviceId": "d1", "formatGuid": 7})
            )
            .err()
            .map(|e| e.code),
            Some("bad-argument".to_string()),
            "非串非 null 的 formatGuid 必须拒"
        );
        let cmd = parse_command(
            "set_spatial_sound",
            &serde_json::json!({"deviceId": "d1", "formatGuid": null}),
        )
        .expect("显式 null = 关闭，必须收");
        match cmd {
            RemoteCommand::SetSpatialSound { format_guid, .. } => {
                assert!(format_guid.is_none(), "显式 null 才映射成关闭")
            }
            other => panic!("变体不符: {other:?}"),
        }
    }

    /// 判据：`toggle_taskbar_device_pin.deviceId` 的空串与缺省同一含义（本机侧
    /// `commands.rs` 的 `normalized_opt` 把 `Some("")` 归一成 `None` = 按 name 定位）。
    /// 可证伪：把空串分支改回 `check_id(v, false)`（拒空）⇒ 第一条转红。
    #[test]
    fn empty_pin_device_id_matches_the_local_convention() {
        for args in [
            serde_json::json!({"name": "设备"}),
            serde_json::json!({"name": "设备", "deviceId": ""}),
            serde_json::json!({"name": "设备", "deviceId": "   "}),
        ] {
            let cmd = parse_command("toggle_taskbar_device_pin", &args)
                .unwrap_or_else(|_| panic!("{args} 应与本机口径同样放行"));
            match cmd {
                RemoteCommand::ToggleTaskbarDevicePin { device_id, .. } => {
                    assert!(device_id.is_none(), "{args} 应归一成 None")
                }
                other => panic!("变体不符: {other:?}"),
            }
        }
        let cmd = parse_command(
            "toggle_taskbar_device_pin",
            &serde_json::json!({"name": "设备", "deviceId": "d1"}),
        )
        .expect("非空端点 id 必须收下");
        match cmd {
            RemoteCommand::ToggleTaskbarDevicePin { device_id, .. } => {
                assert_eq!(device_id.as_deref(), Some("d1"))
            }
            other => panic!("变体不符: {other:?}"),
        }
    }

    /// 判据：控制字符一律不进参数——这些串会原样进 `[cmd]` 日志，带换行即可伪造
    /// 一整行 `[模块]` 前缀（本仓日志纪律要求前缀可解析）。
    /// 可证伪：删 `has_control` 的判定（恒回 false）⇒ 四条断言全部转红。
    #[test]
    fn control_characters_are_rejected() {
        let cases = [
            (
                "set_default_device",
                serde_json::json!({"deviceId": "d1\n[lan] 伪造行"}),
            ),
            (
                "toggle_device_hidden",
                serde_json::json!({"name": "设\t备"}),
            ),
            (
                "set_device_info",
                serde_json::json!({"original": "o", "deviceKey": "k", "newName": "别\r名",
                                   "deviceType": "", "connKind": ""}),
            ),
            (
                "a2dp_connect_from_device",
                serde_json::json!({"deviceId": "d1", "deviceName": "耳机\u{1}"}),
            ),
        ];
        for (name, args) in cases {
            assert_eq!(
                parse_command(name, &args).err().map(|e| e.code),
                Some("bad-argument".to_string()),
                "{name} 的控制字符入参必须拒: {args}"
            );
        }
    }

    // ── 白名单 ↔ 发布前端的命令名对账 ────────────────────

    /// 局域网发送位的函数名，前向对账只认这三枚。
    /// 判据：新增一枚把命令名交给 `postCommand` 的包装函数 ⇒ 必须同批登记到这里。
    /// 依据：`postCommand` 是唯一 HTTP 出口（`lan-transport.js`），`window.lanInvoke` 是它的
    ///   就绪包装、`sendMusicCommand` 是音乐底栏按钮的再包装；三枚之外的调用位最终都要落到
    ///   `postCommand` 才发得出去 ⇒ 再往名单里加第四枚就是重复判定面。
    /// ✗ 不得把 `invoke("…")` 的字面量收进来：那是本机 Tauri 命令面（`common.js` 的双通道包装），
    ///   与白名单是两套名单，混进来必假红。
    const LAN_SENDERS: [&str; 3] = ["postCommand", "lanInvoke", "sendMusicCommand"];

    /// 判据：剥掉 HTML 注释 `<!-- … -->`（读到首个闭标记为止，内部换行保留）。
    /// 依据：`strip_comments` 认的是 JS/CSS 的两套注释语法，`<!--` 在其中不是注释起点 ⇒
    ///   两支页面的注释腿必须另补，否则「命令名只剩在页面注释里」会以「语料命中」冒充「前端在发」。
    ///   保留换行是因为把两行粘成一行会造出源码里不存在的形态。
    /// 位置：HTML 注释腿只在这一处；JS/CSS 的剥法一律取 `lan_control::events::strip_comments`，
    ///   ✗ 不得在这里重写那两腿。
    fn strip_html_comments(src: &str) -> String {
        let mut out = String::with_capacity(src.len());
        let mut rest = src;
        while let Some(at) = rest.find("<!--") {
            out.push_str(&rest[..at]);
            let tail = &rest[at + "<!--".len()..];
            match tail.find("-->") {
                Some(end) => rest = &tail[end + "-->".len()..],
                None => {
                    rest = tail;
                    break;
                }
            }
        }
        out.push_str(rest);
        out
    }

    /// 判据：从调用位 `(` 之后的文本切出**第一个实参**——扫到顶层逗号或配对的闭括号为止。
    /// 依据：判定面是「命令名这一枚实参是不是字面量」，把第二个实参（载荷对象）里的字符串也算
    ///   进来会立刻假红；不跟踪引号则 `f("a,b")` 会被切在串中间，不跟踪嵌套则 `f(g(x), "y")`
    ///   会在内层闭括号处提前收口。
    /// ⚠ 按字节扫：UTF-8 续字节都 ≥ 0x80，不可能等于下面任一 ASCII 分隔符，故切点必落在字符边界。
    fn first_argument(src: &str) -> &str {
        let mut depth = 0usize;
        let mut in_str = false;
        let mut escaped = false;
        let mut end = src.len();
        for (i, &b) in src.as_bytes().iter().enumerate() {
            let c = b as char;
            if in_str {
                if escaped {
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == '"' {
                    in_str = false;
                }
                continue;
            }
            match c {
                '"' => in_str = true,
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' => {
                    if depth == 0 {
                        end = i;
                        break;
                    }
                    depth -= 1;
                }
                ',' if depth == 0 => {
                    end = i;
                    break;
                }
                _ => {}
            }
        }
        &src[..end]
    }

    /// 判据：取一段文本里所有双引号字符串的**内容**（本仓 JS 统一双引号）。
    /// 依据：转义 `\"` 不得提前收尾，否则一枚串会被切成两个假名字；遇到未闭合的串就停止后扫，
    ///   ✗ 不得把残余文本当成一枚字面量。
    fn quoted_literals(src: &str) -> Vec<&str> {
        let bytes = src.as_bytes();
        let mut out: Vec<&str> = Vec::new();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] != b'"' {
                i += 1;
                continue;
            }
            let start = i + 1;
            let mut j = start;
            let mut escaped = false;
            while j < bytes.len() {
                let c = bytes[j] as char;
                if escaped {
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == '"' {
                    break;
                }
                j += 1;
            }
            if j >= bytes.len() {
                break;
            }
            out.push(&src[start..j]);
            i = j + 1;
        }
        out
    }

    /// 判据：局域网命令名对账的语料 = 路由表 `ASSETS` 每一行的正文位剥注释后的拼接，
    ///   ✗ 不得在本文件另列一份 `.js` 路径清单当口径。
    /// 依据：`ASSETS` 是「手机页读得到的路径」的唯一口径（`server` 的白名单判定与分发都从它派生），
    ///   14 行正文就是随二进制发出去的那批字节 ⇒ 新增一门已登记的前端文件自动进语料；
    ///   表外的 `dist` 文件（`settings.html` 与其脚本）走 webview 而非 HTTP，收进来会把
    ///   本机命令面与局域网命令面混成一套。路由表与内嵌声明是否成对由
    ///   `assets.rs::shipped_asset_rows_match_embedded_declarations` 钉，本函数只负责取正文。
    /// ⚠ 两支页面今天对 38 枚白名单名的命中数是 0（命中全在 5 个脚本里），把页面收进语料是
    ///   为「将来把命令名写进内联 `<script>`」留口径，不是今天有依赖它的成员。
    fn shipped_lan_corpus() -> String {
        let mut out = String::new();
        for (path, _, body) in crate::lan_control::assets::ASSETS {
            let code = crate::lan_control::events::strip_comments(body);
            if path.ends_with(".html") {
                out.push_str(&strip_html_comments(&code));
            } else {
                out.push_str(&code);
            }
            out.push('\n');
        }
        out
    }

    /// 判据：`ALLOWED_COMMANDS` 的每一枚名字都必须在发布语料里以 `"名字"` 字面量至少出现一次。
    /// 依据：白名单与前端之间今天没有任何机械联系——任何一侧改名或打错一个字母，全套用例仍绿，
    ///   真机表现是「按钮点了没反应」（服务端按未授权命令拒掉）或「手机页整片动作静默失效」。
    ///   实测基线上 38/38 命中、且「只在注释里出现」为空集 ⇒ 这条反向往案是事实而不是巧合。
    ///   语料为空 / 剥过头 / 口径失效三种退化都会让 38 条逐个转红，故本条无需另设非空守卫；
    ///   白名单本身的条数由 `whitelist_equals_read_plus_write_lists` 钉成 38。
    /// ✓ 位置：新增一门要发布的前端文件必须同批改 `assets.rs` 的内嵌声明与路由表（两侧成对由
    ///   那一侧的数量钉兜底），✗ 不得在本用例里补文件名或补命令名。
    /// 可证伪：把 `popup-audio.js` 里唯一一处 `"set_device_volume"` 的末位改一个字母 ⇒ 本用例
    ///   点名那一条 allowed 名转红，其余 37 条不受影响。
    #[test]
    fn every_allowed_command_is_named_in_the_shipped_frontend() {
        let corpus = shipped_lan_corpus();
        for name in ALLOWED_COMMANDS {
            let needle = format!("\"{name}\"");
            assert!(
                corpus.contains(&needle),
                "白名单命令 {name} 在随二进制发布的前端正文里找不到字面量：一侧改了名，另一侧没有信号"
            );
        }
    }

    /// 判据：`LAN_SENDERS` 三枚发送位的**字面量实参**必须都在 `ALLOWED_COMMANDS` 里。
    /// 依据：判定面按「调用位实参是字面量」收——今天共 6 处 / 6 枚，全部落在 `popup-music.js`；
    ///   变量腿（`lanInvoke(cmd, args)` 一类转发）不在判定面内，追它等于在 Rust 里重做一遍
    ///   JS 的数据流，且会把 `common.js` 的双通道包装也算成局域网调用位。
    /// ✓ 每枚函数名都必须仍出现在语料里，且总命中数必须 > 0：两样都是防「扫描失效」冒充「干净」
    ///   （前端改名后循环一轮不跑，本条对「发了什么」就完全不设防）。
    /// 可证伪：在音乐底栏 `prevBtn` 的点击回调旁加一行 `sendMusicCommand("music_bogus")` ⇒
    ///   本用例点名该串转红。
    #[test]
    fn shipped_literal_call_sites_name_allowed_commands_only() {
        let corpus = shipped_lan_corpus();
        let mut sites = 0usize;
        for sender in LAN_SENDERS {
            assert!(
                corpus.contains(sender),
                "发送位函数名 {sender} 在前端正文里已找不到 ⇒ 口径随改名失效，不得当成干净放行"
            );
            let head = format!("{sender}(");
            let mut rest = corpus.as_str();
            while let Some(at) = rest.find(&head) {
                let tail = &rest[at + head.len()..];
                for name in quoted_literals(first_argument(tail)) {
                    assert!(
                        ALLOWED_COMMANDS.contains(&name),
                        "前端在 {sender} 调用位送出的字面量 {name} 不在白名单里：服务端会按未授权命令拒掉"
                    );
                    sites += 1;
                }
                rest = tail;
            }
        }
        assert!(
            sites > 0,
            "三枚发送位一处字面量实参都没扫到 ⇒ 扫描失效，不得当成干净放行"
        );
    }

    // ── 本机 invoke 名 ↔ generate_handler 注册表对账 ──────

    /// 判据：把 `src-tauri/dist` 递归摊平成 `(相对路径, 剥注释正文)`，只收 `.js` / `.html`。
    /// 依据：`tauri.conf.json` 的 `frontendDist = "dist"` ⇒ 这个目录就是随二进制内嵌的前端全集；
    ///   上一主题的 `ASSETS` 语料只有 14 个文件，桌面设置页的 `settings.html` 与八支
    ///   `settings*.js` 都不在它里面，拿它当本机命令面的口径会整批漏掉（两侧去重名数恰好都叫
    ///   「61」，是不同事实，✗ 不得混用）。相对路径用 `/` 拼接，免得判定与报错文案跟着平台分隔符走。
    /// ✓ 目录必须递归枚举后排序，✗ 不得改成手写文件名清单——新增一支脚本要自动进语料。
    /// ✓ 摊平结果必须盖住 `ASSETS` 的每一行、且含 `settings.html`：两条都是防「口径被悄悄收窄」，
    ///   少了它们，把这份语料替换成上一主题那 14 个文件时本模块仍全绿。
    /// ⚠ 样式文件不在收集范围内（CSS 里没有 `invoke(` 调用位），上面的覆盖守卫按同一后缀跳过它们，
    ///   ✗ 不得把守卫写成「路由表全表都在摊平结果里」——那会因 3 个样式行恒红。
    /// 可证伪：把摊平根从 `dist` 收窄成 `dist/scripts` ⇒ 本模块两支用例同时红在覆盖守卫（点名 `/popup.html`）。
    fn dist_frontend_sources() -> Vec<(String, String)> {
        fn walk(dir: &std::path::Path, root: &std::path::Path, out: &mut Vec<(String, String)>) {
            let entries = std::fs::read_dir(dir)
                .unwrap_or_else(|e| panic!("前端目录读不出来 {}: {e}", dir.display()));
            for entry in entries {
                let path = entry
                    .unwrap_or_else(|e| panic!("前端目录条目读不出来 {}: {e}", dir.display()))
                    .path();
                if path.is_dir() {
                    walk(&path, root, out);
                    continue;
                }
                let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
                if ext != "js" && ext != "html" {
                    continue;
                }
                let raw = std::fs::read_to_string(&path)
                    .unwrap_or_else(|e| panic!("前端文件读不出来 {}: {e}", path.display()));
                let code = crate::lan_control::events::strip_comments(&raw);
                let code = if ext == "html" {
                    strip_html_comments(&code)
                } else {
                    code
                };
                let rel = path
                    .strip_prefix(root)
                    .unwrap_or(&path)
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().to_string())
                    .collect::<Vec<String>>()
                    .join("/");
                out.push((rel, code));
            }
        }
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("dist");
        let mut out: Vec<(String, String)> = Vec::new();
        walk(&root, &root, &mut out);
        out.sort_by(|a, b| a.0.cmp(&b.0));
        assert!(
            !out.is_empty(),
            "dist 摊平结果为空 ⇒ 目录口径失效，不得当成干净放行"
        );
        for (path, ..) in crate::lan_control::assets::ASSETS {
            if !path.ends_with(".js") && !path.ends_with(".html") {
                continue;
            }
            let rel = path.trim_start_matches('/');
            assert!(
                out.iter().any(|(f, _)| f == rel),
                "路由表里的 {path} 不在 dist 摊平结果里 ⇒ 语料覆盖面比发布面窄"
            );
        }
        assert!(
            out.iter().any(|(f, _)| f == "settings.html"),
            "语料里没有 settings.html ⇒ 被收窄成了局域网那份，本机命令面整批脱保"
        );
        out
    }

    /// 判据：从一段前端正文取出所有 `invoke(` 调用位的首实参字面量。
    /// 依据：`invoke` 前一枚字符不得是标识符字符（防同名后缀误命中），但**允许** `.`——
    ///   `core.invoke(…)` 与裸 `invoke(…)` 是同一命令面（`common.js` 的包装最终转它）；
    ///   `lanInvoke` 的 `I` 大写 ⇒ 大小写敏感天然把局域网名单挡在本口径之外，两套名单不会串。
    /// ✓ 只认字面量实参：`invoke(args)` 那类节流/重发包装的变量腿不在判定面内。
    fn invoke_literal_names(code: &str) -> Vec<&str> {
        let bytes = code.as_bytes();
        let mut out: Vec<&str> = Vec::new();
        let mut at = 0usize;
        while let Some(pos) = code[at..].find("invoke(") {
            let start = at + pos;
            at = start + "invoke(".len();
            if start > 0 {
                let p = bytes[start - 1];
                if p.is_ascii_alphanumeric() || p == b'_' || p == b'$' {
                    continue;
                }
            }
            out.extend(quoted_literals(first_argument(&code[at..])));
        }
        out
    }

    /// 判据：本机命令注册表 = `main.rs` 里 `tauri::generate_handler![…]` 列表中的 `commands::名`，
    ///   且该标记在全文必须恰好出现一次。
    /// 依据：`include_str!` 读源码文本再扫 ⇒ 新增注册自动纳入覆盖，与 `model.rs` 扫错误码同一手法；
    ///   出现两枚（例如测试模块里也写一份）时按「首个」切片会让对账面静默换边 ⇒ 计数即红。
    ///   宏体里的说明行是 `//` 注释，必须先过 `strip_comments`，否则注释中的命令名会被当成注册项。
    /// 位置：注册入口只有 `.invoke_handler(...)` 这一处，✗ 不得再扫别处的 `commands::` 引用来凑名单。
    /// 可证伪：在 `main.rs` 靠前的位置多放一枚该标记的字符串字面量 ⇒ 本模块两支用例同时红在计数断言。
    fn registered_handler_names() -> Vec<String> {
        const MARKER: &str = "tauri::generate_handler![";
        let src = crate::lan_control::events::strip_comments(include_str!("../main.rs"));
        assert_eq!(
            src.matches(MARKER).count(),
            1,
            "main.rs 里的注册标记不是恰好一枚，按首个切体会让对账面换边"
        );
        let at = src.find(MARKER).expect("main.rs 必须注册命令处理器");
        let tail = &src[at + MARKER.len()..];
        let end = tail.find("])").expect("注册列表必须闭合");
        let mut names: Vec<String> = Vec::new();
        let mut rest = &tail[..end];
        while let Some(pos) = rest.find("::") {
            rest = &rest[pos + 2..];
            let stop = rest
                .find(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'))
                .unwrap_or(rest.len());
            if stop > 0 {
                names.push(rest[..stop].to_string());
            }
            rest = &rest[stop..];
        }
        assert!(
            !names.is_empty(),
            "注册表里一枚命令名都没扫到 ⇒ 扫描口径失效，不得当成干净放行"
        );
        names
    }

    /// 判据：前端每一处 `invoke("…")` 的字面量命令名都必须已在 `generate_handler` 注册。
    /// 依据：本机侧改名或漏注册同样没有机械信号——未注册的名字在运行时才报
    ///   `Command X not found`，界面表现为「点了没反应」，与局域网那一类缺陷同源只是另一枚。
    ///   实测基线：dist 摊平 20 个前端文件（17 支 js + 3 支 html）、116 处字面量调用位 /
    ///   去重 62 枚，注册表 64 条，违例集合为空 ⇒ 这条锁今天钉得住。首实参口径比
    ///   「`invoke(` 紧跟双引号」多一枚 `get_devices_fresh`（它只出现在
    ///   `invoke(fresh24g ? "a" : "b")` 的三元实参里）。
    /// ✓ 命中数必须 > 0，防「dist 路径算错导致语料为空」冒充干净。
    /// 可证伪：把 `popup-devices.js` 的 `invoke("get_config")` 改一个字母 ⇒ 本用例点名该串转红；
    ///   新建一支只含未注册名的深层脚本（`scripts/b9deep/b9-deep.js`）⇒ 同样点名该新文件，
    ///   这证明收集面是运行时递归摊平，✗ 换成手写文件清单会让新脚本静默脱保。
    #[test]
    fn every_shipped_invoke_name_is_registered_in_the_handler_list() {
        let registered = registered_handler_names();
        let mut sites = 0usize;
        for (file, code) in dist_frontend_sources() {
            for name in invoke_literal_names(&code) {
                sites += 1;
                assert!(
                    registered.iter().any(|r| r.as_str() == name),
                    "{file} 里 invoke 送出的 {name} 没在 main.rs 的 generate_handler 里注册"
                );
            }
        }
        assert!(
            sites > 0,
            "整个 dist 一处 invoke 字面量都没扫到 ⇒ 扫描失效，不得当成干净放行"
        );
    }

    /// 判据：注册表里与局域网控制有关的命令，每一枚都必须至少被前端 `invoke` 一次。
    /// 依据：筛法取子串 `lan_control`——注册表 64 条里命中的恰是本机管理面那 6 枚
    ///   （状态 / 网卡枚举 / 三字段唯一写入口 / 访问码读改重置），命名口径写在 `main.rs`
    ///   的注册注释里。这些设置项若被改名，设置页那块卡片会静默空白，没有任何运行时报错。
    /// ✗ 不得把判定面放宽到全部 64 条「JS 必须用到」：实测有 2 枚注册项（`get_taskbar_devices` /
    ///   `get_selectable_devices`）本就不经 `invoke` 字面量调用，硬要求必假红。
    /// ✓ 筛出的集合必须非空，否则本条退化成一轮不跑的空循环。
    /// 可证伪：给 `commands.rs` 加一枚 `get_lan_control_*` 命令并同批注册进 `main.rs`（不动 JS）
    ///   ⇒ 本用例点名那枚转红。注册名改一个字母这条路走不通：宏要的是同名 `#[tauri::command]`，
    ///   改名会 E0433 编不过，「注册了但前端没发」这格只能靠多塞一枚注册项来验。
    #[test]
    fn registered_lan_control_commands_are_invoked_by_the_frontend() {
        let registered = registered_handler_names();
        let lan: Vec<&str> = registered
            .iter()
            .map(|n| n.as_str())
            .filter(|n| n.contains("lan_control"))
            .collect();
        assert!(
            !lan.is_empty(),
            "注册表里一枚 lan_control 命令都没筛到 ⇒ 命名口径已变，本条空转不得当成干净放行"
        );
        let mut sent: Vec<&str> = Vec::new();
        let sources = dist_frontend_sources();
        for (_file, code) in &sources {
            sent.extend(invoke_literal_names(code));
        }
        for name in &lan {
            assert!(
                sent.contains(name),
                "注册的本机局域网命令 {name} 在前端没有任何 invoke 调用位：一侧改了名，设置页静默失效"
            );
        }
    }
}
