//! DLNA 投播接收（DMR）的对外契约：选项、相位、状态快照、错误码表与限额常量。
//!
//! 依赖：`serde`（前端载荷）、`i18n`（错误文案）、`getrandom`（首启 UDN 熵源）
//! 提供：`DlnaOptions` / `DlnaPhase` / `DlnaError` / `DlnaStatus` / `ServiceKind` /
//!       `TransportSnapshot` / `MpvEvent` / `ERROR_CODES` / `error_key` / `limits` /
//!       端口三常量 / `friendly_name` / `device_udn` / `make_error` / `new_uuid`
//!
//! ✗ 本文件只做纯数据与纯判定：跨线程动作、网络收发、进程创建与文件 I/O 一律不得落在这里
//!   （本模块的消费点在 tokio 任务与主线程命令两处，任何一次阻塞都会踩架构纪律 1/6）。

use serde::{Deserialize, Serialize};

// ── 端口 ────────────────────────────────────────────────

/// 首版默认端口。⚠ 与局域网控制的 `17890` 相邻但不同值：两条腿要能在同机同时起，
///   撞车的代价是后开的一条永远 `Failed`；改值须同步 README/Wiki 的端口说法。
pub const DEFAULT_DLNA_PORT: u16 = 17891;
/// 用户可配端口下界。依据：1024 以下是系统保留段（绑定需管理员），越界值由
///   `config::normalize_config` 兜回 `DEFAULT_DLNA_PORT`。
pub const MIN_DLNA_PORT: u16 = 1024;
/// 用户可配端口上界 = `u16` 能取到的最大值，无更高可选。
pub const MAX_DLNA_PORT: u16 = 65535;

// ── 契约类型 ────────────────────────────────────────────

/// 设置页与命令层之间唯一的「用户意图」载荷。
/// ✓ 字段集与 `Config` 的 `dlna_*` 一一对应，✗ 不得夹带运行期派生值（地址 / 代际），
///   那些走 `DlnaStatus`——两份混在一起会让「改一个字段」变成整包覆盖。
///   依据：`deny_unknown_fields` 与局域网控制同型，前端多送字段即拒，防把旧版页面的
///   字段名拼错后静默按默认值落盘。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DlnaOptions {
    pub enabled: bool,
    pub port: u16,
    pub interface_id: String,
    pub name: String,
    pub mpv_path: String,
}

/// 服务相位。✓ 五档与 `LanPhase` 同名同序，序列化形态必须一致（snake_case）——
///   设置页的相位色点映射按字符串取值，两套写法就得维护两份映射。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DlnaPhase {
    Stopped,
    Starting,
    Running,
    Stopping,
    Failed,
}

/// 错误 = 机器可读码 + 已本地化文本。
/// ✓ `message` 一律由 `i18n::t("error.dlna.<code>")` 现取。
/// ✗ 原始系统错误不得上屏（会泄露路径与用户名）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DlnaError {
    pub code: String,
    pub message: String,
}

/// 三张服务侧的寻址档位：描述文档 / SCPD / 路由都按它分派。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceKind {
    /// AVTransport（播放队列的唯一写者）。
    Avt,
    /// RenderingControl（音量 / 静音）。
    Rc,
    /// ConnectionManager（静态应答，满足 DLNA 发现条件）。
    Cm,
}

/// 投播状态的内存快照——`DlnaStatus` 的载荷，也是 LastChange 事件的取值来源。
/// ✓ 音量与静音是**会话值**（mpv 侧），✗ 不是系统主音量；两者解耦的判据见设置页文案。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransportSnapshot {
    /// UPnP `TransportState` 原词（大写），✗ 不得本地化。
    pub state: String,
    pub title: Option<String>,
    /// 来源控制点的 IP:port（状态行展示用）。
    pub source: Option<String>,
    /// 相对播放位置（秒）。
    pub rel_time: u64,
    pub duration: u64,
    pub volume: u8,
    pub mute: bool,
}

/// 广播给设置页的整份状态（事件名与投递腿见 `runtime`）。
/// ✓ `desired` 是「用户是否要求开启」的意图位而不是 `DlnaOptions` 整包：界面只需要
///   知道开关与实相是否一致，配置项由界面自己从 `get_config` 取。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DlnaStatus {
    pub desired: bool,
    pub phase: DlnaPhase,
    /// 服务代际：只在成功起线时自增一次（自增点唯一，见 `runtime`），事件与页面据此
    ///   丢弃跨代残留。
    pub generation: u64,
    pub address: Option<String>,
    pub error: Option<DlnaError>,
    pub transport: Option<TransportSnapshot>,
}

/// mpv JSON IPC 回灌给状态机的事件（`mpv` → `renderer` 的唯一通道）。
/// ✓ 变体只描述「属性变成了什么」，✗ 不得携带请求 id 之外的命令语义——配对逻辑在
///   `mpv` 侧完成，回灌到这里已经是既成事实。
///   依据：`observe_property` 的 8 个属性 + 命令错误档，正好是本表的全部条目。
#[derive(Clone, Debug, PartialEq)]
pub enum MpvEvent {
    Pause(bool),
    TimePos(Option<f64>),
    Duration(Option<f64>),
    /// 片尾标记：`"end-of-file"`（`eof-reached` 变真）/ `"error"`（失败 end-file）/ `None`。
    Eof(Option<String>),
    Volume(u8),
    Mute(bool),
    MediaTitle(Option<String>),
    Idle(bool),
    /// 命令层错误：只带 `request_id`，错误文本留在校验侧日志，✗ 不上屏。
    CommandError {
        id: i64,
    },
}

// ── 限额 ────────────────────────────────────────────────

/// 网络与进程侧全部限额的唯一来源。
/// ✗ 路由 / 订阅 / 事件 / 子进程代码里不得再写裸数字（两处同一数字必然改一半）。
/// 位置：新增限额只能加在本模块。
pub mod limits {
    /// SOAP / 订阅请求体上限。依据：UPnP 建议 1024KB、DLNA 收紧到 64KB，
    ///   而 axum 默认 2MB 对无鉴权的局域网服务过宽。
    pub const MAX_BODY: usize = 64 * 1024;
    /// 优雅关停等 HTTP 监听收尾的上限，超时即 abort。依据：与局域网控制同档。
    pub const GRACEFUL_SHUTDOWN_MS: u64 = 2000;
    /// alive 通告周期。依据 = `CACHE-CONTROL: max-age=1800` 的一半（规范要求 ≤ 有效期一半），
    ///   它同时是「睡眠恢复 / 拔线」的自愈上界——控制点最多 600s 后重新看到本机。
    pub const ALIVE_INTERVAL_SECS: u64 = 600;
    /// 订阅 TTL 上限：控制点请求更长的值一律截到此数。依据：DLNA 建议 1800s。
    pub const SUBSCRIPTION_MAX_TTL_SECS: u64 = 1800;
    /// 订阅条目上限。依据：同段可投播的手机数量级；过线回 503，控制点会退避重订。
    pub const MAX_SUBSCRIPTIONS: usize = 16;
    /// 事件循环 tick。依据：进度条按秒推进，500ms 足够让 `LastChange` 与界面读数同步，
    ///   再小只是给局域网加轮询噪音。
    pub const EVENT_TICK_MS: u64 = 500;
    /// `SetAVTransportURI` 后迟迟等不到 `Play` 时的自动起播兜底。
    /// 依据：部分国产音乐 App 只发 SetURI 不发 Play；取值需大于「控制点发出 Play」的
    ///   正常时延，2.5s 是三参考实现同量级的经验值。
    pub const AUTOPLAY_FALLBACK_MS: u64 = 2500;
    /// 单条订阅接受的 `CALLBACK:` URL 数上限。依据：规范允许多地址，4 个已覆盖
    ///   「同一控制点双栈/双网卡」的现实形态，再多只是扩大外呼面。
    pub const MAX_CALLBACKS: usize = 4;
    /// 每来源 IP 的令牌桶速率（请求/秒）。依据：状态轮询型控制点的正常量级是每秒个位数，
    ///   120 是两位数的余量，挡住的是 SOAP 轮询风暴而不是真设备。
    pub const TOKEN_BUCKET_RATE: u32 = 120;
    /// mpv JSON IPC 管道名。✓ 必须固定（不带代际号）：起线时的「清尸握手」靠同名连到
    ///   上一代崩溃残留的孤儿进程并 `quit` 它；带代际号 = 新实例永远够不到旧孤儿。
    /// 位置：唯一使用点在 `mpv`（连接与拉起参数都从这里取名）。
    pub const PIPE_NAME: &str = "\\\\.\\pipe\\peritray-dlna";
    /// actor 队列深度。✓ 队列上界只在本常量定义，投递侧一律引它（两处各写一份必然改一半）。
    /// 依据：与局域网控制同档——一次「停旧起新」的最坏耗时是
    ///   优雅关停上限 2s，队列只需挡住「用户连点 + 三退出腿各投一次」这一量级；
    ///   更深只是把已经没人等的请求排得更久，`try_send` 满即失败才是正确信号。
    pub const ACTOR_QUEUE: usize = 8;
    /// 命令等 actor 回执的上限。依据 = `GRACEFUL_SHUTDOWN_MS` + 一轮进程创建 + 一次
    ///   网卡枚举的总和取整：超时即命令层报错，✗ 不得让设置页无限转圈。
    pub const COMMAND_TIMEOUT_MS: u64 = 20_000;
    /// 环境自愈复核周期。依据：`ALIVE_INTERVAL_SECS` 是「对外重新宣告」的节奏，
    ///   本数是「对内发现接口没了」的节奏；后者要快得多才能让拔线后的界面不长时间谎报在线，
    ///   5s 的开销只是一次网卡枚举（`spawn_blocking`，不碰主线程）。
    pub const RECHECK_MS: u64 = 5000;
    /// byebye 出包窗口：发完 byebye 到关掉 UDP 之间的等待。依据 = 局域网控制侧同形经验，
    ///   组播包的到达抖动在百毫秒级；窗口太短 = 控制点收不到告别，设备在列表里挂成僵尸直到
    ///   `CACHE-CONTROL` 到期（1800s）。
    pub const BYEBAKE_DRAIN_MS: u64 = 200;
    /// `Seek` 目标可接受的秒数上界（30 天）。
    /// 依据：`parse_rel_time` 是 `total * 60 + 段值` 的累计式且对**段数**无上限，一串 `:`
    ///   能把累计推到 6e33 量级，而 f64 → u64 的 `as` 转换在越界时**饱和**成 `u64::MAX`
    ///   而不是失败——没有这道界，「跳到一个不存在的时刻」会被静默播成「跳到 5840 亿年」。
    ///   30 天远大于任何音频/视频内容，正常报文永远够不到。
    /// 位置：上界只在本常量定义，判定腿在 `soap::parse_rel_time`。
    pub const MAX_TIME_SECS: f64 = 86_400.0 * 30.0;
    /// 单条控制请求读体的上限时长（毫秒）。
    /// 依据：正常 SOAP 体是 KB 级、局域网内一次写就完；本数只为「先声明 `Content-Length`
    ///   再逐字节滴体」这类半开连接设界——没有它，一枚 stalled body 会永久占着
    ///   `MAX_CONCURRENT_CONNS` 的一格许可与一个 socket。10s 已覆盖最慢档代理下的整体传输。
    /// 位置：超时只裹在 SOAP 读体那一处（`httpd::soap_call`），出码 408。
    pub const BODY_READ_MS: u64 = 10_000;
    /// 同时在途的 HTTP 请求上界（许可制，超线即 503）。
    /// 依据：合法控制点数量级 = 同段可投播设备数（`MAX_SUBSCRIPTIONS` = 16），每台的并发
    ///   请求以个位数计；64 给足一个数量级余量。⚠ 本闸按**在途请求**计数，不是连接数：
    ///   从未发出请求行的半开连接不进 `gate`，回过响应后静默的 keep-alive 也不占许可——
    ///   它联手上 `BODY_READ_MS` 拦的是「发出请求头 + 滴体」这一档，空闲 fd 面由响应统一
    ///   `Connection: close` 治理（见 `httpd::close_conn`）。
    /// 位置：闸只在 `httpd::gate`，许可数只在本常量定义。
    pub const MAX_CONCURRENT_CONNS: usize = 64;
}

// ── 错误码 ──────────────────────────────────────────────

/// 投播侧可见的**全部**错误码（唯一码表，`error_key` 的分支清单与本表同源）。
/// ✓ 增删码只改这一处，且必须同批补双语言包键（对账单测见
///   `every_dlna_error_key_exists_in_both_packs`）。
pub const ERROR_CODES: &[&str] = &[
    "mpv-not-found",
    "tcp-busy",
    "udp-busy",
    "interface-gone",
    "no-interface",
    "start-failed",
    // 快速安装六枚：码名与 `mpv_install` 的失败档字面量逐字同源（双向对账臂见
    //   `install_codes_are_covered_by_the_table`）。
    "install-no-tool",
    "install-net",
    "install-unzip",
    "install-no-exe",
    "install-verify",
    "install-busy",
];

/// 错误码 → 语言包键。
/// ✓ 必须逐条写**字面量**：`check-i18n.mjs` 判据 5 只认 `t("…")` 相邻的字面量，
///   `t(error_key(…))` 的调用点对它隐形 ⇒ 兜底靠本文件的单测与双包键集对账。
/// 位置：本函数是错误码到键的唯一映射点，`error.dlna.*` 全部键在此出现一次。
pub fn error_key(code: &str) -> &'static str {
    match code {
        "mpv-not-found" => "error.dlna.mpv-not-found",
        "tcp-busy" => "error.dlna.tcp-busy",
        "udp-busy" => "error.dlna.udp-busy",
        "interface-gone" => "error.dlna.interface-gone",
        "no-interface" => "error.dlna.no-interface",
        "install-no-tool" => "error.dlna.install-no-tool",
        "install-net" => "error.dlna.install-net",
        "install-unzip" => "error.dlna.install-unzip",
        "install-no-exe" => "error.dlna.install-no-exe",
        "install-verify" => "error.dlna.install-verify",
        "install-busy" => "error.dlna.install-busy",
        // ✓ 兜底档：未知码归一到 `start-failed`，✗ 不得把调用方原样传入的串当码发出去
        //   （界面拿到无文案可对的裸键名）。
        _ => "error.dlna.start-failed",
    }
}

/// 任意入参码 → 契约码：不在 `ERROR_CODES` 里的归一到 `start-failed`。
/// ✗ 调用点不得各写一份成员判断（两处清单必然改一半）。
/// 位置：本函数是 `ERROR_CODES` 成员关系的唯一判定点。
fn canonical_code(code: &str) -> &'static str {
    ERROR_CODES
        .iter()
        .copied()
        .find(|known| *known == code)
        .unwrap_or("start-failed")
}

/// 构造一条已本地化的错误。
/// ✓ `code` 与 `message` 必须同源：未知码连同 `code` 一起归一（判据见 `canonical_code`）。
pub fn make_error(code: &str) -> DlnaError {
    let code = canonical_code(code);
    DlnaError {
        code: code.to_string(),
        message: crate::i18n::t(error_key(code)),
    }
}

// ── 纯判定 ──────────────────────────────────────────────

/// 投播设备名的渲染口径：配置为空（或只剩空白）时回落产品名。
/// 依据：` friendlyName ` 是控制点设备列表里的标签，空串 = 列表里出现一条无名条目，
///   用户无法判断那是不是本机。
/// 位置：`Config.dlna_name` 只在归一化时 trim，兜底只在此处，✗ 模板里不得再写一份。
pub fn friendly_name(cfg: &str) -> String {
    let trimmed = cfg.trim();
    if trimmed.is_empty() {
        "PeriTray".to_string()
    } else {
        trimmed.to_string()
    }
}

/// UDN = `uuid:` + 裸 UUID 串。
/// ✓ 持久化的是**不带前缀**的裸串（见 `Config.dlna_uuid`），前缀只在渲染时拼，
///   两处各拼一次会让「比较两台设备的 UDN」出现带/不带前缀两种形态。
pub fn device_udn(uuid: &str) -> String {
    format!("uuid:{uuid}")
}

/// 生成首启用的 36 字符小写 UUID（v4 形态）。
/// ✓ UDN 首启生成后恒定：控制点按 UDN 缓存设备，换 UDN 就在对方设备列表里堆一条
///   永不失效的幽灵条目，且旧条目上的订阅与播放队列全部指向错误的机器。
///   依据：UPnP Device Architecture 把 UDN 定义为设备的持久唯一标识。
/// ✓ 落盘只能「空则写一次」，✗ 不得有第二条改写路径（调用点在 `runtime` 的装配腿）。
/// ✗ 随机源取不到时不得回退到时间/计数器派生值——那等于把跨机唯一性换成可预测性；
///   此处只能失败。依据：Windows 侧走 `ProcessPrng`（调用即返回、无后台喂熵线程），
///   不存在失败路径（见 `Cargo.toml` 的 `getrandom` 声明注释）。
pub fn new_uuid() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("Windows 的 ProcessPrng 无失败路径，取不到熵即系统级故障");
    // v4：版本号占第 7 字节高 4 位，变体占第 9 字节高 2 位（RFC 4122 布局）。
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let mut out = String::with_capacity(36);
    for (i, byte) in bytes.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            out.push('-');
        }
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

// ── 测试 ────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::{
        device_udn, error_key, friendly_name, make_error, new_uuid, DlnaPhase, ERROR_CODES,
    };

    /// 判据：空配置名回落 `"PeriTray"`，非空原样给出（含首尾空白的串必须被 trim 掉）。
    /// 可证伪：把 `is_empty()` 换成 `len() < 0` 一类恒假式，或删掉 trim ⇒ 第一条断言转红。
    #[test]
    fn friendly_name_falls_back_only_when_blank() {
        assert_eq!(friendly_name(""), "PeriTray");
        assert_eq!(friendly_name("   "), "PeriTray", "只剩空白必须按空处理");
        assert_eq!(friendly_name(" 客厅音箱 "), "客厅音箱");
        assert_eq!(friendly_name("PeriTray-DLNA"), "PeriTray-DLNA");
    }

    /// 判据：UDN 必须是 `uuid:` + 裸串，且只拼一次前缀。
    /// 可证伪：把格式串写成 `"uuid:{}"` 之外少冒号/多空格 ⇒ 转红。
    #[test]
    fn device_udn_prefixes_once() {
        assert_eq!(device_udn("abc"), "uuid:abc");
        assert_eq!(device_udn(""), "uuid:");
        assert_eq!(
            device_udn("11111111-2222-4333-8444-555555555555")
                .matches("uuid:")
                .count(),
            1,
            "前缀不得重复"
        );
    }

    /// 判据：`ERROR_CODES` 每枚码的键必须**与码名同源**、**互不相同**，且在**两枚**
    ///   语言包里存在且非空；反向也必须成立——包里每一枚 `error.dlna.*` 都要能被码表命中
    ///   （键集与码集双向一致，防「加了键没加码」或「改了码名旧键僵尸在包里」）。
    /// 可证伪：删掉 `error_key` 任意一条分支、把某枚码字面量写错一个字母，或只改一侧
    ///   语言包 ⇒ 对应断言转红。
    #[test]
    fn every_dlna_error_key_exists_in_both_packs() {
        let keys: Vec<&'static str> = ERROR_CODES.iter().map(|code| error_key(code)).collect();
        for (code, key) in ERROR_CODES.iter().zip(&keys) {
            assert_eq!(
                key,
                &format!("error.dlna.{code}"),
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
        let mut pack_keys: Vec<String> = Vec::new();
        for locale in [crate::i18n::Locale::ZhCn, crate::i18n::Locale::EnUs] {
            let pack: serde_json::Value =
                serde_json::from_str(crate::i18n::raw_pack(locale)).expect("内嵌包必须可解析");
            let obj = pack.as_object().expect("语言包顶层必须是对象");
            for key in &keys {
                let hit = obj.get(*key).and_then(|v| v.as_str()).unwrap_or("");
                assert!(
                    !hit.trim().is_empty(),
                    "{} 在 {:?} 包缺席或为空",
                    key,
                    locale
                );
            }
            // 反向：包里的 `error.dlna.` 键集必须等于码表键集。
            let mut family: Vec<String> = obj
                .keys()
                .filter(|k| k.starts_with("error.dlna."))
                .cloned()
                .collect();
            family.sort();
            if pack_keys.is_empty() {
                pack_keys = family.clone();
            } else {
                assert_eq!(pack_keys, family, "双包的 error.dlna. 键集不一致");
            }
            let mut expect = keys.clone();
            expect.sort();
            let expect: std::collections::HashSet<String> =
                expect.into_iter().map(String::from).collect();
            let got: std::collections::HashSet<String> = family.into_iter().collect();
            assert_eq!(
                got, expect,
                "{:?} 包的 error.dlna. 键集与码表不双向一致",
                locale
            );
        }
    }

    /// 判据：快速安装的六枚失败码必须逐枚在码表里、键与码名同源，并与 `mpv_install.rs` 的
    ///   失败档字面量**双向对账**；✗ 不得让码表对 `mpv_install` 的返回档缺项——缺项会被
    ///   `canonical_code` 归一成 `start-failed`，界面只剩一句「启动失败」的兜底文案，
    ///   用户看不出是下载、解压还是占用。
    /// 依据：`include_str!("mpv_install.rs")` 把生产源码读进测试并按 `#[cfg(test)]` 截断
    ///   （测试模块字面量不算生产档），再按「整串等值」扫描——从 `"install-` 起点切到下
    ///   一个引号，整串形如 `install-` + 小写字母/连字符才算一枚码，含空格或中文的散文串
    ///   （如 `"install-busy 是兜底档"`）不计入，防假红；实测该文件 30 处整串字面量收敛为
    ///   六枚（`grep -o '"install-[a-z-]*"' | sort -u` 复核），枚数 12 = 投播启动 6 +
    ///   快速安装 6。⚠ 扫描不辨代码与注释：注释里若以双引号写出整串档名也会计入命中，
    ///   生产侧删档而注释留串时反向臂仍绿——注释引用档名用反引号形态即可避开。
    /// 可证伪：从 `ERROR_CODES` 删任一 `install-*` 码 ⇒ 在册断言转红；把 `error_key` 的对应
    ///   分支改成别的键 ⇒ 同源断言转红；`mpv_install.rs` 任一失败档改成码表外的码形串
    ///   （如 `install-checksum`）⇒ 正向断言转红，改成非码形或删到生产段零引用 ⇒ 反向断言
    ///   转红。
    /// 位置：本用例是「码表 ↔ `mpv_install` 失败档字面量」的唯一对账点；测试内的六枚清单是
    ///   第二处清单（生产侧唯一清单仍是 `ERROR_CODES` 与 `error_key`）。双包键集对账在上一条
    ///   用例，本条不读语言包。
    #[test]
    fn install_codes_are_covered_by_the_table() {
        const INSTALL_CODES: [&str; 6] = [
            "install-no-tool",
            "install-net",
            "install-unzip",
            "install-no-exe",
            "install-verify",
            "install-busy",
        ];
        for code in INSTALL_CODES {
            assert!(
                ERROR_CODES.contains(&code),
                "码表缺快速安装码 {code}：必须与 mpv_install.rs 的失败档字面量同批入库"
            );
            assert_eq!(
                error_key(code),
                format!("error.dlna.{code}"),
                "码 {code} 的 error_key 分支缺席或与码名不同源"
            );
        }
        assert_eq!(
            ERROR_CODES.len(),
            INSTALL_CODES.len() + 6,
            "码表枚数须 = 投播启动六枚 + 快速安装六枚，增删枚数必须显式改这条"
        );
        // 双向对账臂：扫描生产源码里的整串 install-* 字面量，而不是只信测试内的硬编码清单。
        // 扫描面截断在行首的 `#[cfg(test)]` 模块边界之前（注释里的引文形态不算边界）——
        // 测试模块自己的字面量不算生产档。
        const SRC: &str = include_str!("mpv_install.rs");
        let src = SRC.split("\n#[cfg(test)]").next().unwrap_or(SRC);
        const PROBE: &str = "\"install-";
        let mut hits: Vec<&str> = Vec::new();
        let mut rest = src;
        while let Some(at) = rest.find(PROBE) {
            let body = &rest[at + 1..];
            let Some(end) = body.find('"') else { break };
            let lit = &body[..end];
            if let Some(tail) = lit.strip_prefix("install-") {
                // 整串等值判据：`install-` 之后只剩小写字母与连字符才是一枚码。
                if !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_lowercase() || b == b'-') {
                    hits.push(lit);
                }
            }
            rest = &body[end..];
        }
        for hit in &hits {
            assert!(
                ERROR_CODES.contains(hit),
                "mpv_install.rs 出现码表外的失败档 {hit}：新增档名必须同批改 ERROR_CODES 与 error_key"
            );
        }
        for code in INSTALL_CODES {
            assert!(
                hits.contains(&code),
                "mpv_install.rs 里找不到整串失败档字面量 {code}：码表在册而生产侧无档（档名漂了）"
            );
        }
    }

    /// 判据：`make_error` 对已知码保持原码、对未知码连 `code` 一起归一到 `start-failed`，
    ///   且 `message` 与 `code` 同源（不是键名回落、不是空串）。
    /// 可证伪：把 `new` 里的 `canonical_code(code)` 换成裸 `code` ⇒ 第一条断言转红。
    #[test]
    fn make_error_normalizes_unknown_code() {
        let unknown = make_error("no-such-code");
        assert_eq!(unknown.code, "start-failed", "未知码不得原样带进界面载荷");
        let known = make_error("tcp-busy");
        assert_eq!(known.code, "tcp-busy", "已知码必须保持原码");
        assert_ne!(known.message, unknown.message, "code 与 message 必须同源");
        assert_ne!(
            known.message, "error.dlna.tcp-busy",
            "文案必须命中语言包，不能回落成裸键名"
        );
    }

    /// 判据：相位序列化 = snake_case 单词，与 `LanPhase` 的形态逐字同型。
    /// 可证伪：删掉 `#[serde(rename_all = "snake_case")]` ⇒ 五档全部转红。
    #[test]
    fn phase_serializes_snake_case() {
        let cases = [
            (DlnaPhase::Stopped, "stopped"),
            (DlnaPhase::Starting, "starting"),
            (DlnaPhase::Running, "running"),
            (DlnaPhase::Stopping, "stopping"),
            (DlnaPhase::Failed, "failed"),
        ];
        for (phase, want) in cases {
            assert_eq!(
                serde_json::to_string(&phase).unwrap(),
                format!("\"{want}\"")
            );
        }
    }

    /// 判据：设置页的相位文案键由前端 `remotePhaseTextKey(phase, 前缀)` **拼**出来
    ///   （`<前缀>.<相位>`），这种形态对 `check-i18n.mjs` 判据 5 的字面量正则不可见
    ///   ⇒ 本用例与 `lan_control::model` 的同形用例是这十枚键唯一的机械防线：
    ///   ✓ 五枚后缀 × `settings.dlna.status` 的每一枚都必须在**双语言包**里存在且非空；
    ///   ✓ 上线的相位名集合、枚举源码里的档位清单、本用例的后缀表三者必须等集。
    /// 依据：前端把未知档位一律落到 `stopped` 兜底文案，越面相位既不报错也不缺键，只是显示成
    ///   「已停止」——没有机械防线就得真机才看得见。后缀表在此硬编码是**有意为之**：它就是
    ///   `dist/scripts/settings.js` 那张表的副本，**四处同步**（settings.js 的后缀清单 /
    ///   双语言包的键 / 本用例的后缀表 / 相位枚举本身）；✗ 不得改成从前端文件现读——那会让
    ///   「前端少一列」变成静默放行而不是失败。
    /// 可证伪：删掉任一 `settings.dlna.status.*` 键 ⇒ 首组断言转红；给 `DlnaPhase` 加一档
    ///   而不动本用例与语言包 ⇒ 枚数断言与等集断言双双转红；把某档改名 ⇒ 两条等集转红。
    /// 位置：`settings.lan.status` 一族由 `lan_control::model::tests::lan_phase_keys_reconcile_with_both_packs`
    ///   同形对账，✗ 不得合并成一条——两套相位的键各自承重。
    #[test]
    fn dlna_phase_keys_reconcile_with_both_packs() {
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
                let key = format!("settings.dlna.status.{suffix}");
                let hit = obj.get(&key).and_then(|v| v.as_str()).unwrap_or("");
                assert!(!hit.trim().is_empty(), "{key} 在 {name} 包缺席或为空");
            }
        }
        let phases = [
            DlnaPhase::Stopped,
            DlnaPhase::Starting,
            DlnaPhase::Running,
            DlnaPhase::Stopping,
            DlnaPhase::Failed,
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
        // 反「扫描失效」冒充「干净」：枚数与清单都从生产源码里数，硬编码清单漏改当场转红。
        // 边界切不出必须 panic——静默回落整份文件等于让「测试区混进档位」漏检，与 lan 侧同款。
        const SRC: &str = include_str!("model.rs");
        let production = SRC
            .split_once("\n#[cfg(test)]")
            .expect("`model.rs` 必须切得出 `#[cfg(test)]` 边界，切不出即扫描失效")
            .0;
        let body = production
            .split("pub enum DlnaPhase {")
            .nth(1)
            .expect("相位枚举必须还叫 `pub enum DlnaPhase {`")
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

    /// 判据：`new_uuid` 必须是 36 字符小写 v4 形态（8-4-4-4-12，版本位 4、变体位 8/9/a/b），
    ///   且两次调用的结果不同（熵源真在发号）。
    /// 可证伪：删掉两段位掩码 ⇒ 版本/变体断言转红；把随机源换成常量 ⇒ 末条转红。
    #[test]
    fn new_uuid_is_lowercase_v4_and_unique() {
        let a = new_uuid();
        let b = new_uuid();
        assert_eq!(a.len(), 36, "UDN 长度必须是 36：{a}");
        assert_eq!(a.chars().filter(|c| *c == '-').count(), 4);
        for group in a.split('-') {
            assert!(
                group
                    .chars()
                    .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
                "分段 {group} 含非小写十六进制字符"
            );
        }
        let bytes = &a.as_bytes();
        assert_eq!(bytes[14], b'4', "版本位必须是 4");
        assert!(b"89ab".contains(&bytes[19]), "变体位必须落在 10xx");
        assert_ne!(a, b, "两次生成不得相同");
    }
}
