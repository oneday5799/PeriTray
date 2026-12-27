//! 局域网控制的对外契约：选项、状态、错误码表、端口与限额常量。
//!
//! 依赖：`config::Config`（本机意图）、`serde`（HTTP 载荷）、`i18n`（错误文案）
//! 提供：`LanControlOptions` / `LanPhase` / `LanError` / `LanStatus` / `LanInterface` /
//!       `error_key` / `ERROR_CODES` / `Limits` / 端口三常量 / `REMOTE_PROTOCOL_VERSION` /
//!       `RemoteConfig` / `project_remote_config` / HTTP 四型（`BootstrapInfo` /
//!       `CommandRequest` / `CommandResponse`，错误体即 `LanError`）
//!
//! ✗ 本文件只做纯数据与纯判定：跨线程动作、网络收发、系统调用一律不得落在这里。

// ✓ 死代码豁免只能逐条挂在条目上（本文件只剩 `impl Limits` 里两条口径常量）。
// ✗ 不得整块或整文件豁免：盖在 `impl` / 类型上的 `allow(dead_code)` 会把今后新增的死条目与
//   错名条目一并静音，而「运行期逐条回收」没有任何机械闸门兜（登记表只保证注释还在）。
// 依据：跨进程消费者（浏览器侧 JS 把 JSON 按名取值）编译期看不到 ⇒ 这类项确实要留豁免；
//   逐条挂让每条都在 diff 里可见、可单独回收。
use serde::{Deserialize, Serialize};

/// 首版默认端口。⚠ 与 `tauri.conf.json` 无关，仅本服务使用；改值须同步 Wiki 与 README 的端口说法。
pub const DEFAULT_LAN_PORT: u16 = 17890;
/// 用户可配端口下界。依据：1024 以下是系统保留段（绑定需管理员），越界值由
/// `config::normalize_config` 兜回 `DEFAULT_LAN_PORT`。
pub const MIN_LAN_PORT: u16 = 1024;
/// 用户可配端口上界 = `u16` 能取到的最大值，无更高可选。
pub const MAX_LAN_PORT: u16 = 65535;
/// HTTP 协议版本：前端 `bootstrap` 比对，不匹配即拒绝继续（防新旧页面混用）。
pub const REMOTE_PROTOCOL_VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LanControlOptions {
    pub enabled: bool,
    pub port: u16,
    pub interface_id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LanPhase {
    Stopped,
    Starting,
    Running,
    Stopping,
    Failed,
}

/// 错误 = 机器可读码 + 已本地化文本。
/// ✓ `message` 一律由 `i18n::t("error.lan.<code>")` 现取。
/// ✗ 原始系统错误不得上屏（会泄露路径）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LanError {
    pub code: String,
    pub message: String,
}

impl LanError {
    /// ✓ `code` 与 `message` 必须同源：未知码连同 `code` 一起归一到 `unsupported`。
    /// ✗ 不得把调用方原样传入的串发往远端——本结构要序列化给浏览器，远端会拿到
    ///   一个界面无文案可对、却配着 `unsupported` 文案的码。
    /// 位置：成员关系判定在 `canonical_code`，此处不写第二份。
    pub fn new(code: &str) -> Self {
        let code = canonical_code(code);
        Self {
            code: code.to_string(),
            message: crate::i18n::t(error_key(code)),
        }
    }
}

/// 远程侧可见的**全部**错误码（唯一码表，`error_key` 的分支清单与本表同源）。
/// ✓ 增删码只改这一处；`error_key` 的字面量清单必须与本表**同项同序**，
///   对账由 `every_lan_error_key_exists_in_both_packs` 的同源 + distinct 断言钉住。
pub const ERROR_CODES: &[&str] = &[
    "unauthorized",
    "forbidden",
    "command-blocked",
    "bad-argument",
    "save-failed",
    "target-gone",
    "not-found",
    "port-in-use",
    "interface-gone",
    "interface-enum-failed",
    "listener-ended",
    "actor-gone",
    "rate-limited",
    "busy",
    "queue-full",
    "timeout",
    "shutting-down",
    "unsupported",
];

/// 任意入参码 → 契约码：不在 `ERROR_CODES` 里的归一到 `unsupported`。
/// ✗ 调用点不得各写一份成员判断（两处清单必然改一半）。
/// 位置：本函数是 `ERROR_CODES` 成员关系的唯一判定点。
fn canonical_code(code: &str) -> &'static str {
    ERROR_CODES
        .iter()
        .copied()
        .find(|known| *known == code)
        .unwrap_or("unsupported")
}

/// 错误码 → 语言包键。
/// ✓ 必须逐条写**字面量**：`check-i18n.mjs` 判据 5 只认 `t("…")` 相邻的字面量，
///   `t(error_key(…))` 调用点对它隐形 ⇒ 键名不再能逐键与双语言包对账，写错码
///   的形态是回落链把裸键名渲染到界面上（对账单测见
///   `every_lan_error_key_exists_in_both_packs`）。
/// 位置：本函数是错误码到键的唯一映射点，`error.lan.*` 全部键在此出现一次。
pub fn error_key(code: &str) -> &'static str {
    match canonical_code(code) {
        "unauthorized" => "error.lan.unauthorized",
        "forbidden" => "error.lan.forbidden",
        "command-blocked" => "error.lan.command-blocked",
        "bad-argument" => "error.lan.bad-argument",
        // ✓ 判据：`save-failed` 的文案必须落在「未保存、原样可用」口径——它是本机写口令文件
        //   失败那一档（`commands.rs::set_lan_control_access_code` / 重置腿），内存态与盘上
        //   都没变，✗ 不得写成「操作失败」让用户以为服务出了问题。
        "save-failed" => "error.lan.save-failed",
        "target-gone" => "error.lan.target-gone",
        "not-found" => "error.lan.not-found",
        "port-in-use" => "error.lan.port-in-use",
        "interface-gone" => "error.lan.interface-gone",
        "interface-enum-failed" => "error.lan.interface-enum-failed",
        "listener-ended" => "error.lan.listener-ended",
        // ✓ 判据：`actor-gone` 档的文案必须落在「需重启应用」口径——消费任务已死后通道恒不可投递，
        //   此后任何一次 `set_lan_control_options` 只得 `shutting-down`，✗ 不得承诺界面可自助恢复
        //   （`listener-ended` 一档 actor 仍在，重新开启确实有效，两档不可共用一套措辞）。
        "actor-gone" => "error.lan.actor-gone",
        "rate-limited" => "error.lan.rate-limited",
        "busy" => "error.lan.busy",
        "queue-full" => "error.lan.queue-full",
        "timeout" => "error.lan.timeout",
        "shutting-down" => "error.lan.shutting-down",
        _ => "error.lan.unsupported",
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct LanStatus {
    pub desired: LanControlOptions,
    pub phase: LanPhase,
    /// 服务代际：只在**成功起线**时自增一次（自增点唯一，见 `runtime.rs::next_generation`），
    ///   事件与页面据此丢弃跨代残留。
    pub generation: u64,
    pub address: Option<String>,
    pub error: Option<LanError>,
    pub client_count: usize,
}

impl LanStatus {
    /// 未启动时的初值：`desired` 直接取当前配置，phase = Stopped。
    pub fn stopped(desired: LanControlOptions) -> Self {
        Self {
            desired,
            phase: LanPhase::Stopped,
            generation: 0,
            address: None,
            error: None,
            client_count: 0,
        }
    }
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct LanInterface {
    /// `IP_ADAPTER_ADDRESSES_LH.AdapterName`（持久化用的稳定 id）。
    pub id: String,
    /// 界面显示的网卡友好名。
    pub name: String,
    pub address: String,
    pub prefix_len: u8,
    pub metric: u32,
    /// 实体网卡标志：原料是 `MIB_IF_ROW2.InterfaceAndOperStatusFlags.ConnectorPresent`，
    ///   取数判据见 `network.rs::connector_present`，排序判据见 `network.rs::pick_default_interface`。
    /// ✗ 不得进对外 JSON：界面与手机端都不消费「实体 / 虚拟」，写进载荷就是给协议加字段
    ///   （要同步两端与协议文档，而这个字段在两端都无人读）。
    /// 依据：`#[serde(skip)]` 后两条出口（`get_lan_control_interfaces` 的返回值、bootstrap 的
    ///   `bound` 对象）的键集与本字段加入前逐字一致。
    #[serde(skip)]
    pub physical: bool,
}

/// 网络侧全部限额的唯一来源：新增限额只能加在这里。
/// ✗ 路由 / 队列 / 认证代码里不得再写裸数字。
/// 依据：两处同一数字必然改一半，实际生效值就会与文档与界面说法不一致。
pub enum Limits {}

impl Limits {
    pub const SESSION_TTL_MS: u64 = 8 * 3600 * 1000;
    pub const MAX_SESSIONS: usize = 16;
    /// 口径声明：「每会话 1 条」由订阅表的结构保证，判据见 `events::EventBus::subscribe`。
    /// ⚠ 本常量在 crate 内没有判据地位，只作协议 §5 数值的唯一出处。
    /// ✗ 不得为消警告删掉它，也不得为它另开一支计数分支。
    #[allow(dead_code)]
    pub const MAX_SSE_PER_SESSION: usize = 1;
    pub const MAX_SSE_TOTAL: usize = 16;
    pub const PER_IP_ATTEMPTS: u32 = 5;
    pub const WINDOW_MS: u64 = 60_000;
    pub const GLOBAL_ATTEMPTS: u32 = 30;
    pub const MAX_TRACKED_PEERS: usize = 256;
    pub const EVENT_QUEUE: usize = 128;
    pub const SSE_KEEPALIVE_MS: u64 = 15_000;
    pub const MAX_EVENT_BYTES: usize = 256 * 1024;
    pub const MAX_BODY: usize = 16 * 1024;
    pub const MAX_INFLIGHT_READS: usize = 8;
    pub const MAX_WRITE_QUEUE: usize = 64;
    pub const COMMAND_TIMEOUT_MS: u64 = 30_000;
    pub const GRACEFUL_SHUTDOWN_MS: u64 = 2_000;
    pub const INTERFACE_RECHECK_MS: u64 = 5_000;
    /// 启停动作通道的容量。
    /// 依据：消费者是唯一一条串行腿，深度只需盖住「设置页连点 + 开机恢复 + 退出关停」三类，
    ///   取 8 = 每类留两次余量；另有 `COMMAND_TIMEOUT_MS` 兜底。
    /// ⚠ 满时的行为只随投递腿分档：`request` 走 `send().await`（满即等），`post_shutdown`
    ///   走 `try_send`（满即丢）——后者的判据在 `runtime::Supervisor::post_shutdown` 与
    ///   `mod.rs` 的 `request_shutdown`，此处不抄第二份。
    /// 位置：唯一消费点是 `runtime::Supervisor` 的通道构造。
    pub const ACTOR_QUEUE: usize = 8;
    /// 口径声明：主线程派发等待的上限，取自协议 §6 的同一数值。
    /// ⚠ 派发腿走 `spawn` 不等回执，本层没有消费点。
    /// ✗ 不得为消警告删掉它；接上消费点时判据落在实际等待处，不留第二份数字。
    #[allow(dead_code)]
    pub const MAIN_THREAD_DISPATCH_TIMEOUT_MS: u64 = 2_000;
    pub const MAX_ID_BYTES: usize = 512;
    pub const MAX_NAME_CHARS: usize = 256;
    pub const MAX_PIDS: usize = 64;
    pub const MAX_REQUEST_ID: usize = 64;
    /// 「隐藏本机」一族每张隐藏表的成员数上限：远端新增到顶即拒，移出永不判上限。
    /// 覆盖范围 = 已接远程写入口的两支（`hidden_devices` / `hidden_audio_devices`）；
    /// `hidden_groups` 当前没有远程写入口，本上限管不到它。
    /// 依据：USB 协议单控制器设备地址域 1..=127（平台事实），本机 UI 能产生的隐藏
    ///   条目 ≤ 已枚举设备/端点数，多控制器与蓝牙的历史累计也远在该量级之下；取
    ///   127 之上最小的 2 的幂 = 128，相对仓内既有限额（托盘 4 / 钉选 8）留 ≥16 倍
    ///   余量。最坏单表增量 = 128 条 × 32 字符 × 3 字节（CJK 形态）≈ 12KB，有界、
    ///   不再随远端写入无界增长——入库的是 `check_name` 末尾 `clamp_display_name`
    ///   截过的串（`config::MAX_DISPLAY_NAME_CHARS` = 32），不是 `MAX_NAME_CHARS`
    ///   （256 只是入口拒收线，过线即拒、不落库）。
    /// 位置：执行判据的唯一实现点在 `dispatch::hidden_capacity`。
    /// ✗ 调用点不得再抄这枚数值。
    pub const MAX_HIDDEN_ENTRIES: usize = 128;
    /// 四张远端可写的覆盖表（`device_names` / `device_types` / `conn_kinds` /
    /// `device_groups`）**每张各自**的成员数上限：本次写入给该表新增键且该表已达
    /// 上限 ⇒ 拒 `busy`；覆盖既有键、清除语义与移出分组一律不判。
    /// 覆盖范围 = 上述四张表；`hidden_*` 三张表与本上限无关（已接远程写入口的两支走
    /// `MAX_HIDDEN_ENTRIES` 口径，`hidden_groups` 当前没有远程写入口）。
    /// 依据：存在性档在设备缓存为空时整体放行（默认配置恒空，`dispatch::target_known`），
    ///   长度上界是不依赖缓存新鲜度的唯一一档。取值推导：远端合理的新增键只来自
    ///   **当下可枚举**的设备——写入目标要么在场设备（本机 UI 的键全部来自枚举卡片），
    ///   要么是表内既有键（清理走覆盖 / 清除腿，不占上界）；在场设备并发上界取
    ///   USB 协议单控制器设备地址域 1..=127（平台事实，与 `MAX_HIDDEN_ENTRIES` 同源），
    ///   取其上最小 2 的幂 = 128，相对仓内既有限额（托盘 4 / 钉选 8）留 ≥16 倍余量。
    ///   最坏内存（按入口拒收线上界，不按常态取数）：单表 ≤ 128 条 ×（键
    ///   `MAX_ID_BYTES` 512B + 值 32 字符 × 3 字节 CJK = 96B）≈ 76KB，四表合计
    ///   ≈ 304KB——容器键的常态形态「`c:` 前缀 2 字符 + GUID 36 字符（8-4-4-4-12
    ///   含 4 枚短横线，`device_identity::format_guid_bytes` 小写无花括号）」= 38B，
    ///   实例键 `i:<路径>` 更长，512 只是入口拒收线，按它计是保守上界。
    /// ⚠ 本机路径不受影响：该上界只存在于 `dispatch` 预检，本机 UI 写入不经它 ⇒
    ///   不必迁就「装过几十台设备的老机器」；表长已过 128 的机器上，远端失去的只是
    ///   「给不在表的键首次写入」一档（在场设备的新键同样在内），表内键的覆盖与
    ///   清理完全不受影响。
    /// 位置：执行判据的唯一实现点在 `dispatch::override_capacity`。
    /// ✗ 调用点不得再抄这枚数值。
    pub const MAX_OVERRIDE_ENTRIES: usize = 128;
}

impl LanControlOptions {
    /// 从本机配置取意图（唯一构造点，避免各处手抄字段）。
    pub fn from_config(c: &crate::config::Config) -> Self {
        Self {
            enabled: c.lan_control_enabled,
            port: c.lan_control_port,
            interface_id: c.lan_control_interface.clone(),
        }
    }
}

/// popup 运行所需的配置子集。
/// ✓ **正向清单**：只序列化这里声明的字段，字段集合 = popup 脚本实测消费的并集。
/// ✗ 不得改成「整份 Config 序列化后删几个键」的负向投影：负向投影在新增本机字段时会
///   默认放行它（最常见的泄露形态）。
/// 位置：本结构体 + `project_remote_config` 是唯一实现点。
/// ✓ `config-changed` 的远程分支必须用 `from_value::<RemoteConfig>(payload)` 反序列化，
///   复用**同一份字段清单**。
/// ✗ 不得在消费点另写第二份字段清单。
/// ✓ 反序列化**不带** `deny_unknown_fields`：`config-changed` 的载荷是整份 `Config`，
///   键数远多于本清单（本机字段 60+ 对清单 16），加严格门则每一次投影都失败。
/// 依据：正向清单的语义就是「未声明的键不进载荷」，未知键忽略与本机新增字段默认不外泄
///   是同一件事的两面（见上条 `✗` 负向投影）。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RemoteConfig {
    pub hidden_devices: Vec<String>,
    pub hidden_groups: Vec<String>,
    pub hidden_audio_devices: Vec<String>,
    pub device_names: std::collections::HashMap<String, String>,
    pub device_types: std::collections::HashMap<String, String>,
    pub conn_kinds: std::collections::HashMap<String, String>,
    pub device_groups: std::collections::HashMap<String, String>,
    pub use_system_bt: bool,
    pub tray_devices: Vec<String>,
    pub taskbar_widget_enabled: bool,
    pub mute_lock: bool,
    pub volume_fine_adjust: bool,
    pub force_mute_devices: Vec<String>,
    pub enable_spatial_sound: bool,
    pub simplify_device_names: bool,
    pub theme_mode: String,
}

/// 本机配置 → 远端可见配置：按 [`RemoteConfig`] 的字段清单逐字段克隆，其余字段一律不进载荷。
/// ✓ 纯函数：投影数据只来自入参 `&Config`。
/// ✗ 不得在本函数内取 `CONFIG` 锁：调用方可能在持锁区内（`config-changed` 的远程分支），
///   该 std Mutex 不可重入，同线程再取即自死锁。
pub fn project_remote_config(c: &crate::config::Config) -> RemoteConfig {
    RemoteConfig {
        hidden_devices: c.hidden_devices.clone(),
        hidden_groups: c.hidden_groups.clone(),
        hidden_audio_devices: c.hidden_audio_devices.clone(),
        device_names: c.device_names.clone(),
        device_types: c.device_types.clone(),
        conn_kinds: c.conn_kinds.clone(),
        device_groups: c.device_groups.clone(),
        use_system_bt: c.use_system_bt,
        tray_devices: c.tray_devices.clone(),
        taskbar_widget_enabled: c.taskbar_widget_enabled,
        mute_lock: c.mute_lock,
        volume_fine_adjust: c.volume_fine_adjust,
        force_mute_devices: c.force_mute_devices.clone(),
        enable_spatial_sound: c.enable_spatial_sound,
        simplify_device_names: c.simplify_device_names,
        theme_mode: c.theme_mode.clone(),
    }
}

/// `GET /api/v1/bootstrap` 的载荷（协议 §7）。
/// ✓ 未认证只缺后两项：`csrf_token` 与 `capabilities` **缺席**就是「未认证」的信号，
///   ✗ 不得回空串 / 空数组占位——那会让前端把「字段在但没值」读成「已认证却拿不到 CSRF」，
///   而 §7 的归属是「已认证额外返回这两项」。
/// 依据：`strings` 未认证也给——§7 明文允许整包文案（内容是界面词、非机密）；登录页此刻没有
///   已认证通道，另立一份登录专用翻译就是第二个源。
/// 位置：文案与语言码的唯一来源是 `commands::get_locale_pack`，✗ 本结构不得自己内嵌一份包。
#[derive(Serialize)]
pub struct BootstrapInfo {
    /// 协议版本：前端不匹配即拒绝继续（防新旧页面混用）。
    pub protocol_version: u32,
    /// 本次请求带来的 Cookie 是否对应一个活会话。
    pub authenticated: bool,
    /// 本机是否要求访问码：登录页据此决定给不给输入框（无码档 = `false`，标题换成「直接连接」）。
    /// ✓ 恒有值，✗ 不得挂 `skip_serializing_if`——缺席就等于让前端按默认档猜，而登录页的
    ///   fail-closed 默认是「要码」，误判的代价是用户对着一个用不上的输入框干等。
    /// 依据：取值来自本代认证器的执行态（`AuthManager::code_required`），不是磁盘——页面要问的是
    ///   「正在跑的这一代会不会拦我」，与登录判定同一份内存才不会出现「说不用码、提交却被拦」。
    pub code_required: bool,
    /// 当前语言码（与 `locale_codes()` 同一口径）。
    pub locale: String,
    /// 当前语言的整包文案。
    pub strings: serde_json::Value,
    /// 已认证才有：写请求要带的 CSRF 头值（页面只在内存持有）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub csrf_token: Option<String>,
    /// 已认证才有：远程白名单命令名，取自 `dispatch::ALLOWED_COMMANDS`。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<Vec<&'static str>>,
}

/// `POST /api/v1/command` 的请求载荷（协议 §7 的命令载荷）。
/// ✓ 顶层三键固定、禁止未知字段：拼错键名要 400，
/// ✗ 不得静默忽略（静默 = 客户端以为发了）。
/// 依据：`args` 保持原始 `Value` 交给 `dispatch::parse_command` 校验——参数级判据（含
///   `deny_unknown_fields` 与空值语义表）全在 dispatch，端点再拆一遍就是第二个校验点。
/// 位置：`request_id` 的形状判定在 `server::request_id_ok`，此处只管能不能反序列化出来。
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandRequest {
    pub request_id: String,
    pub command: String,
    /// 缺省按空对象：§8 的参数结构体把「缺参数」判成 `bad-argument`，端点不代判。
    #[serde(default = "empty_args")]
    pub args: serde_json::Value,
}

/// `CommandRequest.args` 缺省值。
/// 依据：`dispatch::args_typed` 对 `Null` 一律判 `bad-argument`（空对象才是「无参数」的形态），
///   写 `Null` 会让合法省略变成一条假的用户错误。
fn empty_args() -> serde_json::Value {
    serde_json::Value::Object(serde_json::Map::new())
}

/// 命令应答：成功 `{request_id, ok:true, data}`，失败 `{request_id, ok:false, error}`（协议 §7）。
/// ✓ 错误体直接复用 `LanError`——它的序列化形态就是 §7 那个 `{code, message}`，
///   ✗ 不得再定义一份同形结构（两个源必然改一半：码表在一处、字段在另一处）。
/// ✓ `ok` 恒在、`data` 与 `error` 互斥且缺席不是 null：失败时
/// ✗ 不得带 `data` 冒充部分成功。
#[derive(Serialize)]
pub struct CommandResponse {
    /// 原样回带；形状不合法或体根本没解析出来时回空串（未校验的远端字节不得写进响应正文）。
    pub request_id: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<LanError>,
}

impl CommandResponse {
    /// 成功支：`data` 可以是执行器给的 `Null`（那是「无返回值」的命令的合法载荷），
    /// ✗ 不得把 `Null` 折成「字段缺席」——前端就靠这一档区分「执行了但没数据」与「没执行」。
    pub fn succeeded(request_id: String, data: serde_json::Value) -> Self {
        Self {
            request_id,
            ok: true,
            data: Some(data),
            error: None,
        }
    }

    /// 失败支：状态码由 `server::lan_status` 从 `error.code` 派生，此处不带状态。
    pub fn failed(request_id: String, error: LanError) -> Self {
        Self {
            request_id,
            ok: false,
            data: None,
            error: Some(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{error_key, project_remote_config, ERROR_CODES};
    use crate::config::Config;

    /// 判据：`ERROR_CODES` 每枚码的键必须**与码名同源**、**互不相同**，且在**两枚**
    ///   语言包里存在且非空。
    /// 可证伪：删掉 `error_key` 任意一条 `=> "error.lan.xxx"` 分支，或把某枚码字面量
    ///   写错一个字母 ⇒ 同源断言与 distinct 断言转红（兜底分支返回的 `unsupported`
    ///   键在两枚包里都存在，只靠「键存在」这一半封不住分支清单）。
    #[test]
    fn every_lan_error_key_exists_in_both_packs() {
        let keys: Vec<&'static str> = ERROR_CODES.iter().map(|code| error_key(code)).collect();
        for (code, key) in ERROR_CODES.iter().zip(&keys) {
            assert_eq!(
                key,
                &format!("error.lan.{code}"),
                "码 {code} 的键与码名不同源"
            );
        }
        let unique: std::collections::HashSet<&'static str> = keys.iter().copied().collect();
        assert_eq!(
            unique.len(),
            ERROR_CODES.len(),
            "error_key 的分支被删或写重：返回值只剩 {} 种，码表有 {} 枚",
            unique.len(),
            ERROR_CODES.len()
        );
        for locale in [crate::i18n::Locale::ZhCn, crate::i18n::Locale::EnUs] {
            let pack: serde_json::Value =
                serde_json::from_str(crate::i18n::raw_pack(locale)).expect("内嵌包必须可解析");
            for key in &keys {
                let hit = pack.get(*key).and_then(|v| v.as_str()).unwrap_or("");
                assert!(
                    !hit.trim().is_empty(),
                    "{} 在 {:?} 包缺席或为空",
                    key,
                    locale
                );
            }
        }
    }

    /// 判据：远端状态卡的相位文案键由前端 `remotePhaseTextKey(phase, "settings.lan.status")`
    ///   **拼**出来，这种形态对 `check-i18n.mjs` 判据 5 的字面量正则不可见 ⇒ 本用例（与
    ///   `dlna::model` 的同形用例）是这十枚拼接键唯一的机械防线：
    ///   ✓ 五枚后缀 × 本前缀在**双语言包**里都必须存在且非空；
    ///   ✓ `LanPhase` 的序列化名集合必须等于那张后缀表，且生产源码里枚举体内的档位标识符
    ///     必须与本用例列出的清单等集（新增一档不补语言包、不改本表 ⇒ 转红）。
    /// 依据：`settings.js` 对未知档位一律兜到 `stopped`，所以「加了档位没加键」不会表现为
    ///   缺文案，而是**永远显示成已停止**——只有对账能看见。
    /// 可证伪：删掉 `settings.lan.status.running` 一枚键 ⇒ 首组断言转红；给 `LanPhase` 加一档
    ///   `Draining` 而不同改本用例与双包 ⇒ 枚数与等集两条一起转红；把某档改名 ⇒ 等集转红。
    /// 位置：后缀表在 `dlna::model::tests::dlna_phase_keys_reconcile_with_both_packs` 有同形
    ///   一份，两族键各自承重（前端是同一个函数、两个前缀），✗ 不得合并成一条用例。
    #[test]
    fn lan_phase_keys_reconcile_with_both_packs() {
        const SUFFIXES: [&str; 5] = ["starting", "running", "stopping", "failed", "stopped"];
        const PACKS: [(&str, &str); 2] = [
            ("zh-CN", include_str!("../../locales/zh-CN.json")),
            ("en-US", include_str!("../../locales/en-US.json")),
        ];
        let table: std::collections::HashSet<String> =
            SUFFIXES.iter().map(|s| s.to_string()).collect();
        for (name, raw) in PACKS {
            let pack: serde_json::Value = serde_json::from_str(raw)
                .unwrap_or_else(|err| panic!("{name} 包必须可解析: {err}"));
            let obj = pack.as_object().expect("语言包顶层必须是对象");
            for suffix in SUFFIXES {
                let key = format!("settings.lan.status.{suffix}");
                let hit = obj.get(&key).and_then(|v| v.as_str()).unwrap_or("");
                assert!(!hit.trim().is_empty(), "{key} 在 {name} 包缺席或为空");
            }
        }
        let phases = [
            super::LanPhase::Stopped,
            super::LanPhase::Starting,
            super::LanPhase::Running,
            super::LanPhase::Stopping,
            super::LanPhase::Failed,
        ];
        let on_wire: std::collections::HashSet<String> = phases
            .iter()
            .map(|phase| {
                serde_json::to_value(phase)
                    .expect("相位必须可序列化")
                    .as_str()
                    .expect("相位序列化成字符串")
                    .to_string()
            })
            .collect();
        assert_eq!(on_wire, table, "上线的相位名必须与前端后缀表等集");
        // 反「扫描失效」冒充「干净」：清单从生产源码里数（切点复用 `production_part`）。
        let production = production_part("model.rs", include_str!("model.rs"));
        let body = production
            .split("pub enum LanPhase {")
            .nth(1)
            .expect("相位枚举必须还叫 `pub enum LanPhase {`")
            .split('}')
            .next()
            .unwrap();
        let declared: Vec<String> = body
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with("///"))
            .map(|line| line.trim_end_matches(',').to_string())
            .collect();
        assert_eq!(
            declared.len(),
            phases.len(),
            "枚举档数与本用例清单不符：增删档位必须同批改本用例与双语言包"
        );
        for name in &declared {
            // ✓ 等集判据成立的前提是「单个 PascalCase 词」——snake_case 才等于小写形。
            assert!(
                name.starts_with(|c: char| c.is_ascii_uppercase())
                    && !name.chars().skip(1).any(|c| c.is_uppercase()),
                "档位名 {name:?} 不是单词形态，本用例的小写等集判据对它失真"
            );
        }
        let lowered: std::collections::HashSet<String> =
            declared.iter().map(|s| s.to_lowercase()).collect();
        assert_eq!(lowered, table, "枚举档位名与后缀表不同源（改名须同步 settings.js 取键链、双包、两枚对账用例与枚举本身）");
    }

    /// 判据：未知码进 `LanError::new` 必须连 `code` 一起归一到 `unsupported`，
    ///   `code` 与 `message` 同源于 `ERROR_CODES`。
    /// 可证伪：把 `new` 里的 `canonical_code(code)` 换回裸 `code` ⇒ 第一条断言转红。
    #[test]
    fn lan_error_new_normalizes_unknown_code() {
        let unknown = super::LanError::new("no-such-code");
        assert_eq!(
            unknown.code, "unsupported",
            "未知码不得原样带进远端可见载荷"
        );
        let known = super::LanError::new("busy");
        assert_eq!(known.code, "busy", "已知码必须保持原码");
        assert_ne!(known.message, unknown.message, "code 与 message 必须同源");
    }

    /// 取一支源码的**生产部分**（到测试模块声明为止），行尾归一化后返回。
    /// 依据：切点锚在 `#[cfg(test)]` 紧跟 `mod tests {` 的两行组合上——文件里另有挂在字段与
    ///   impl 上的 `#[cfg(test)]`，只切第一条会把生产代码切短；仓内源文件是 CRLF，先归一化
    ///   再匹配，✗ 不得让编辑器换成 LF 写入就把切点弄没。
    /// ⚠ 测试段排除在扫描面外是刻意的：那一段合法地写「不存在的码」（归一化用例的判据对象）。
    /// ✓ 找不到切点必须 panic，✗ 不得回退成「整份文件都扫」——静默回退等于把扫描面的缩小藏起来。
    fn production_part(file: &str, src: &str) -> String {
        let norm = src.replace("\r\n", "\n");
        let at = norm
            .find("#[cfg(test)]\nmod tests {")
            .unwrap_or_else(|| panic!("{file} 里找不到测试模块边界：切点已失效"));
        norm[..at].to_string()
    }

    /// 判据：**每一支** LAN 生产文件的源码里，每一处 `LanError::new("<字面量>")` 的码名都必须
    ///   命中 `ERROR_CODES`——未知码被 `canonical_code` 静默归一到 `unsupported`，写错字母既不报
    ///   编译错也不报运行错，只能靠扫描钉。
    /// 依据：判定面是 `include_str!` 读回的源码文本 ⇒ 新增调用点自动纳入覆盖；扫描面按文件名逐支
    ///   列全，含 `src/commands.rs`（它在 `lan_control/` 目录之外，`include_str!` 要往上走一层，
    ///   漏掉它的代价是命令层那一整批字面量脱保）。
    /// ✓ 扫描面必须是**定长数组**（长度写在类型里、与条目数成对），✗ 不得退回切片字面量——
    ///   切片形态下少列一支文件不报错，只有定长声明能让「删一行」在编译期就红。
    /// ✓ 每支都必须切出测试模块边界（`production_part` 找不到切点即 panic），且总命中数必须
    ///   大于 0——这两条都是防「扫描失效」冒充「干净」。
    /// 位置：本格只钉「字面量 ∈ 名单」；成员判定的唯一口径在 `canonical_code`，✗ 不得在此抄第二份
    ///   码名清单，也 ✗ 不得改成断言清单长度（长度对「码名写错」完全失明）。
    /// 可证伪：把 `runtime.rs` 的 `"actor-gone"` 写错一个字母 ⇒ 只有 `runtime.rs` 那一格转红；
    ///   把 `../commands.rs` 那一行从扫描面删掉 ⇒ 编译期就红（`E0308`：声明 8 个元素、实得 7 个）。
    #[test]
    fn every_production_error_code_literal_is_in_the_contract_table() {
        const NEEDLE: &str = "LanError::new(";
        const SOURCES: [(&str, &str); 8] = [
            ("auth.rs", include_str!("auth.rs")),
            ("commands.rs", include_str!("../commands.rs")),
            ("dispatch.rs", include_str!("dispatch.rs")),
            ("events.rs", include_str!("events.rs")),
            ("model.rs", include_str!("model.rs")),
            ("network.rs", include_str!("network.rs")),
            ("runtime.rs", include_str!("runtime.rs")),
            ("server.rs", include_str!("server.rs")),
        ];
        let mut total = 0usize;
        for (file, src) in SOURCES {
            let prod = production_part(file, src);
            let mut rest: &str = prod.as_str();
            while let Some(head) = rest.find(NEEDLE) {
                let tail = &rest[head + NEEDLE.len()..];
                let arg = tail.trim_start();
                // 非字面量入参（`LanError::new(code)` 一类）不在本格的判定面里，跳过继续扫。
                if !arg.starts_with('"') {
                    rest = tail;
                    continue;
                }
                let body = &arg[1..];
                let Some(quote) = body.find('"') else {
                    panic!("{file} 里有未闭合的 {NEEDLE} 字面量");
                };
                let code = &body[..quote];
                assert!(
                    ERROR_CODES.contains(&code),
                    "{file} 的错误码字面量 {code} 不在 model::ERROR_CODES 里"
                );
                total += 1;
                rest = body;
            }
        }
        assert!(
            total > 0,
            "八支生产文件一处 LanError::new 字面量都没扫到 ⇒ 扫描失效，不得当成干净放行"
        );
    }

    /// 判据：投影是**正向字段清单**——键集合必须恰为 16 项、字段值必须真从入参搬过来，
    ///   新增本机字段默认不外泄。
    /// 可证伪：多带 / 漏带字段 ⇒ 集合等值断言转红；同型字段接错源 ⇒ 真值断言转红；
    ///   把 `shutdown_volume_devices` 一类的本机字段误加进 `RemoteConfig` ⇒ 禁含断言转红。
    #[test]
    fn remote_config_exposes_only_popup_needed_fields() {
        let mut cfg = Config::default();
        cfg.device_names.insert("K1".into(), "别名".into());
        cfg.shutdown_volume_devices.insert("危险键".into(), 0.5);
        let json = serde_json::to_value(project_remote_config(&cfg)).expect("投影必须可序列化");
        assert_eq!(
            json["device_names"]["K1"], "别名",
            "字段值必须真从入参搬过来：接错源或写成 Default 都会在这里转红"
        );
        let keys: Vec<&str> = json
            .as_object()
            .expect("投影是对象")
            .keys()
            .map(String::as_str)
            .collect();
        // 集合等值而非裸基数：「删一个 + 加一个」的漂移基数不变，只有整表比对挡得住。
        let mut got = keys.clone();
        got.sort();
        assert_eq!(
            got,
            [
                "conn_kinds",
                "device_groups",
                "device_names",
                "device_types",
                "enable_spatial_sound",
                "force_mute_devices",
                "hidden_audio_devices",
                "hidden_devices",
                "hidden_groups",
                "mute_lock",
                "simplify_device_names",
                "taskbar_widget_enabled",
                "theme_mode",
                "tray_devices",
                "use_system_bt",
                "volume_fine_adjust",
            ],
            "投影键集合必须恰为 RemoteConfig 的 16 项清单"
        );
        // 只列「popup 不读、且外泄有代价」的：本机管理、日志、关机音量、过滤正则、材质、
        // 快捷键、更新与硬件加速、以及 `language`/`default_popup_tab`（前端另有 get_locale_pack，
        // 初始 tab 由 Rust 侧 popup.rs 决定，网页用不到）。
        for forbidden in [
            "lan_control_enabled",
            "lan_control_port",
            "lan_control_interface",
            "log_level",
            "log_retention",
            "shutdown_volume_devices",
            "shutdown_volume_enabled",
            "a2dp_last_device",
            "filter_regex",
            "filter_enabled",
            "dedup_devices",
            "show_unnamed_bt",
            "wireless_only",
            "hardware_acceleration",
            "window_material",
            "popup_size",
            "language",
            "default_popup_tab",
            "device_shortcuts",
            "enable_device_shortcut_cycle",
            "shortcut_switch_notify",
            "pinned_taskbar_devices",
            "check_updates",
            "include_prerelease",
        ] {
            assert!(
                !keys.contains(&forbidden),
                "本机字段不得出现在远程投影: {}",
                forbidden
            );
        }
    }
}
