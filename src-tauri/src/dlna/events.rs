//! GENA 订阅表与 NOTIFY 客户端：`LastChange` 事件的唯一外呼面。
//!
//! 职责：订阅条目（SID / 回调 / TTL / 事件序号）、回调地址的 SSRF 校验、事件体构造与推送循环。
//! 依赖：`model::{ServiceKind, TransportSnapshot, limits, new_uuid}`（限额与 SID 熵源）、
//!       `renderer::Renderer`（状态变量现值的唯一读点）、
//!       `runtime::Action`（界面状态重播请求的投递面）、
//!       `lan_control::network::{is_private_v4, peer_allowed}`（私网与同段判定的既有唯一口径）、
//!       `state::{lock_unpoisoned, read_unpoisoned, write_unpoisoned}`（中毒处理统一入口）、
//!       `process::{append_log, append_verbose_log}`
//! 提供：`SubTable` / `SubAck` / `SubReject` / `run_event_loop`，以及网卡表注入入口
//!       `validate_callbacks`（本模块 SSRF 判据的单测落点）
//!
//! ✓ 持锁区只做纯内存读写（架构纪律 1）：事件体构造与一切网络 I/O 都发生在锁外的推送任务里。
//! ✓ 本模块不枚举网卡：`GetAdaptersAddresses` 是阻塞调用（架构纪律 6），网卡表由装配层喂进来。

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex, RwLock};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};
use tokio::time::{Duration, Instant};

use crate::dlna::model::{limits, new_uuid, ServiceKind, TransportSnapshot};
use crate::dlna::renderer::{Renderer, STATE_PLAYING, STATE_TRANSITIONING};
use crate::dlna::runtime::Action;
/// XML 文本 / 属性值转义的唯一口径在 `scpd::xml_escape`（判据与依据见那里）。
/// 位置：本模块只引不写，✗ 不得再留第二份转义实现——两份替换表必然只改一份。
use crate::dlna::scpd::xml_escape;
use crate::lan_control::model::LanInterface;
use crate::lan_control::network::{is_private_v4, peer_allowed};
use crate::process::{append_log, append_verbose_log};
use crate::state::{lock_unpoisoned, read_unpoisoned, write_unpoisoned};

// ── 常量 ────────────────────────────────────────────────

/// 事件体外层信封的命名空间（GENA §2.1.2.2 的 `propertyset`）。
const EVENT_NS: &str = "urn:schemas-upnp-org:event-1-0";
/// AVTransport 的 `LastChange` 内层命名空间。
/// ✗ 不得漏掉结尾斜杠：内层属性挂在这个默认命名空间下，少一段控制点就解不出属性名。
const AVT_META_NS: &str = "urn:schemas-upnp-org:metadata-1-0/AVT/";
/// RenderingControl 的 `LastChange` 内层命名空间（`RCS`，与寻址用的服务类型串不是同一个值）。
const RCS_META_NS: &str = "urn:schemas-upnp-org:metadata-1-0/RCS/";
/// XML 声明行（含其后的换行）——事件体的固定开头。
const XML_DECL: &str = "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n";
/// 回调缺省端口。依据：本模块只接受明文 http 回调（判据见 `validate_callbacks`），
///   RFC 9110 把 http URI 的默认端口定为 80。
const CALLBACK_DEFAULT_PORT: u16 = 80;
/// 回调路径的字节上界。依据：手写请求行的长度必须可有界，正常控制点的路径不足 100 字节；
///   越界只可能来自手搓的畸形头，拒掉比截断诚实（截出来的路径本来就不存在）。
const MAX_CALLBACK_PATH_BYTES: usize = 512;
/// 订阅成功到全量首推的间隔（毫秒）。
/// 依据：控制点是在收到 SUBSCRIBE 响应之后才去登记回调端点的，抢在它就绪前推的那条必然丢失；
///   120ms 覆盖「响应回传 + 端点监听就绪」一个往返，再短只是给局域网推噪音。
const FIRST_PUSH_DELAY_MS: u64 = 120;
/// 连续推送失败的撤订上限。依据：真机实测「手机断开后重连」时其回调端口的重启窗口 ≈3s
///   （一次拒绝到恢复监听），节拍 1s ⇒ 5 拍宽限是它的同量级上界；单次失败即撤订会把这段
///   过渡放大成「订阅已死、控制点还在等首推」，App 侧表现为投屏连接失败。
/// ✗ 不得调回 1（首推必然撞在回调端点就绪之前的窗口上，判据见 `Entry::first_push_at`）。
const MAX_NOTIFY_FAILURES: u32 = 5;
/// 单条 NOTIFY 从 connect 到读完状态行的总上限（毫秒）。
/// ⚠ 网络限额的单一口径在 `model::limits`；本模块的改动白名单只有 events.rs，故暂存于此，
///   并入 `limits` 时必须同批删掉这一枚，✗ 不得两处各留一份。
/// 依据：同段对端 RTT 是毫秒级，3s 是「对端已死但 TCP 未 RST」的等待上界；超时即撤订阅，
///   且推送在独立任务里，tick 循环不会被钉住（`limits::EVENT_TICK_MS` 只有 500ms）。
const NOTIFY_TIMEOUT_MS: u64 = 3000;
/// 状态行读取缓冲。依据：HTTP/1.1 状态行不足 40 字节，128 足够容纳带 reason phrase 的首行。
const NOTIFY_HEAD_BYTES: usize = 128;

/// AVTransport 进 `LastChange` 的状态变量清单（顺序 = 事件体内的出现顺序）。
/// ✓ 名字必须与描述文档的 `relatedStateVariable` 逐字同形：取值走 `renderer.state_var`，
///   拼错只会得到 `None`（该属性整条缺席），运行期没有任何报错。
const AVT_VARS: &[&str] = &[
    "TransportState",
    "TransportPlaySpeed",
    "TransportStatus",
    "CurrentPlayMode",
    "CurrentTransportActions",
    "NumberOfTracks",
    "CurrentMediaDuration",
    "CurrentTrackDuration",
    "CurrentTrack",
    "AVTransportURI",
    "AVTransportURIMetaData",
    "CurrentTrackURI",
    "CurrentTrackMetaData",
];
/// RenderingControl 进 `LastChange` 的状态变量清单（每个属性额外带 `channel="Master"`）。
const RCS_VARS: &[&str] = &["Volume", "Mute", "PresetNameList"];
/// 播放中位置事件的载荷对（AVT 1.0「Device Position Notification」：PLAYING/TRANSITIONING
/// 期间设备必须按 ≈1s 间隔在 `LastChange` 里推当前位置，CP 的进度条与歌词按它打点）。
/// ✓ 事件内标签名取规格的事件列名 `RelTime`/`AbsTime`，✗ 不是状态变量名——
///   `RelativeTimePosition`/`AbsoluteTimePosition` 是描述文档里的变量名（`sendEvents="no"`），
///   二者不同形，控制点按事件列名解析。
/// 位置：取值腿复用 `state_var` 的 `RelativeTimePosition`（时钟形态），本表只是事件名壳。
const POSITION_VARS: [(&str, &str); 2] = [
    ("RelTime", "RelativeTimePosition"),
    ("AbsTime", "AbsoluteTimePosition"),
];
/// 位置事件的最小间隔。依据：AVT 规格定值 1000ms；循环节拍（`limits::EVENT_TICK_MS`）比它
///   更密，按条目自留上次推送时刻判定，✗ 不得改成「每拍必推」。
/// ⚠ 到点判定带半拍容差（见 `take_position_jobs`），✗ 不得写成「阈值 = 本常量」。
const POSITION_INTERVAL_MS: u64 = 1000;
/// ConnectionManager 进事件体的属性清单（全静态，只在订阅成功时推一次）。
const CMS_VARS: &[&str] = &[
    "SourceProtocolInfo",
    "SinkProtocolInfo",
    "CurrentConnectionIDs",
];

/// 某服务的事件属性清单。位置：清单只在本文件这三张表里，✗ 调用点不得各写一份属性名。
fn event_vars(svc: ServiceKind) -> &'static [&'static str] {
    match svc {
        ServiceKind::Avt => AVT_VARS,
        ServiceKind::Rc => RCS_VARS,
        ServiceKind::Cm => CMS_VARS,
    }
}

/// 日志里的服务短名。
fn svc_tag(svc: ServiceKind) -> &'static str {
    match svc {
        ServiceKind::Avt => "avt",
        ServiceKind::Rc => "rc",
        ServiceKind::Cm => "cm",
    }
}

/// 日志用的 SID 摘要：剥掉常量前缀后只留前 8 个字符。
/// ✓ 一切出日志的 SID 必须过本函数，✗ 不得把完整票面写进日志——日志文件本地可读、
///   还会随反馈包外发，完整票面就是「谁能续期/撤掉这条订阅」的凭据（订阅侧已按授票 IP
///   比对，摘要只用于人眼定位是哪一条腿）。
/// 依据：8 个十六进制字符 = 32 bit 身份空间，表内最多 `limits::MAX_SUBSCRIPTIONS` = 16 条，
///   生日碰撞概率 C(16,2) ÷ 2³² = 120 ÷ 4.29e9 ≈ 3e-8，定位够用；`uuid:` 前缀是常量、
///   不带信息量，故先剥掉。
/// 位置：本模块出日志的 SID 摘要只此一处（出票与响应头仍用全串）。
fn sid_hint(sid: &str) -> &str {
    let body = strip_prefix_ci(sid, "uuid:").unwrap_or(sid);
    let end = body
        .char_indices()
        .nth(8)
        .map(|(i, _)| i)
        .unwrap_or(body.len());
    &body[..end]
}

// ── 契约类型（底座冻结的对外面） ────────────────────────

/// 订阅受理结果：`SID` 与生效的超时秒数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubAck {
    pub sid: String,
    pub timeout_secs: u64,
}

/// 订阅拒绝原因（由 `httpd` 侧映射成 400 / 412 / 503，映射唯一实现点在 `httpd::subreject_status`）。
/// ✓ `NotFound` 与 `Precondition` 是**两种判定**却同出 412：GENA 把「手里的 SID 已失效」编码为
///   412 而不是 404（蓝本 `renderer.go:100/114` 续订与退订查不到 SID 一律 `StatusPreconditionFailed`），
///   404 在控制点的错误分类里只读作「URL 不存在」、不触发重订；枚举仍分两档是为了日志与
///   「表满 503」这类同函数其它出口保持可区分。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubReject {
    /// 头部缺失或无法解析。
    BadRequest,
    /// 回调地址未过「同段私有」校验。
    Precondition,
    /// `SID` 不在表里（含已过期）——出码同 `Precondition`，判据见本枚举头注释。
    NotFound,
    /// 表已满（`limits::MAX_SUBSCRIPTIONS`）。
    TooMany,
}

// ── 回调地址校验（SSRF 面） ─────────────────────────────

/// 一条已通过校验的回调端点。
/// ✓ 路径必须与地址一起留下：GENA 的 NOTIFY 用 origin-form 请求行（`NOTIFY <path> HTTP/1.1`），
///   控制点的回调 URL 基本都带路径；丢掉路径对端只会回 4xx，紧接着被推送侧误判成
///   「订阅已失效」而拆掉一条正常订阅。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Callback {
    addr: SocketAddr,
    path: String,
}

/// 判据（本功能唯一的 SSRF 面）：`CALLBACK:` 里的每一个 URL 必须**同时**满足
///   ① scheme 为 `http`（✗ https 与其它 scheme 一律拒：只发明文才不需要 TLS 栈与证书判定）；
///   ② host 是**严格的点分十进制 IPv4 字面量**（✗ 域名一律拒——真实控制点全部用 IP 字面量，
///      支持域名就得为它加阻塞 DNS 解析腿与解析缓存，代价与收益不成比例）；
///   ③ 与 `ifaces` 里任一网卡行**严格同段**（按该行真实 `prefix_len` 折掩码比网络号），
///      **或恰等于 `peer`**（对端把回调写成自己的地址永远合法——TCP 握手已经把源地址钉死，
///      这一条不是可伪造的面）；
///   ④ 私网（RFC1918；回环只在 `ifaces` 自身含回环时通过，见 `callback_host_allowed`）；
///   ⑤ 条目数 ≤ `limits::MAX_CALLBACKS`。
/// 违 ①③④⑤ → `Precondition`（httpd 映 412）；头在场却读不出任何 URL → `BadRequest`。
/// 依据：SOAP/HTTP 全程无鉴权 ⇒ 任何同段设备都能让我机向任意 host:port 发 POST，
///   不校验就是把托盘工具变成局域网端口扫描器。②的严格字面量同时堵掉 `1.2` / `3232235521` /
///   前导零一类「同一串两种解释」的 inet_aton 变体（标准库仍接受它们，见 `strict_ipv4`）。
///   ③ 按网卡行的真实前缀长度折掩码比较，✗ 不得用「前三段相同」（= 固定 /24）近似：
///      /25–/32 段（VPN 点对点 /30、/31、容器与 WSL 虚拟网卡、单地址 /32 路由）下 /24 判定
///      **宽于**真同段 ⇒ 链路上并不存在的地址被判成同段并真的发出去 POST（跨路由外跳），
///      是 SSRF 面而不是可用性折损；/8、/16、/23 段下 /24 又**窄于**真同段 ⇒ 多网卡控制点
///      与经另一张网卡回来的回调会被误拒。掩码就在注入面里：网卡表存的是 `LanInterface`
///      （`prefix_len` 取自 `OnLinkPrefixLength`），与来源门同一张表、同一份谓词。
/// 位置：回调合法性只在本函数与 `callback_host_allowed` 判定；同段比较只在
///   `network::peer_allowed`，✗ 调用侧与本模块都不得再补一条判定或另写一份掩码比较。
pub(crate) fn validate_callbacks(
    hdr: &str,
    ifaces: &[LanInterface],
    peer: Ipv4Addr,
) -> Result<Vec<Callback>, SubReject> {
    let mut out: Vec<Callback> = Vec::new();
    // 规范形态是 `<http://a> <http://b>`：按 `>` 切段，逐段剥尖括号与空白。
    for raw in hdr.split('>') {
        let item = raw.trim().trim_start_matches('<').trim();
        if item.is_empty() {
            continue;
        }
        // 非 http 的条目按「回调不合法」拒掉，✗ 不像蓝本那样静默跳过——跳过会让一条
        // 只写了 https 的订阅变成「已受理但永不推送」的静默失效订阅，比拒订更难排查。
        let cb = parse_callback(item, ifaces, peer).ok_or(SubReject::Precondition)?;
        out.push(cb);
        if out.len() > limits::MAX_CALLBACKS {
            return Err(SubReject::Precondition);
        }
    }
    if out.is_empty() {
        return Err(SubReject::BadRequest);
    }
    Ok(out)
}

/// 解析单个回调 URL 并完成 scheme / 字面量 / 网段 / 私网四道判定；任一不过回 `None`。
fn parse_callback(item: &str, ifaces: &[LanInterface], peer: Ipv4Addr) -> Option<Callback> {
    let rest = strip_prefix_ci(item, "http://")?;
    // ✗ 空白与控制字符一律拒：这条串会进手写请求行，CR/LF 就是头注入面；
    //   方括号（IPv6 字面量）与 `@`（userinfo）随后都过不了 `strict_ipv4`。
    if rest.is_empty()
        || rest
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b < 0x20 || b == 0x7f)
    {
        return None;
    }
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    if path.len() > MAX_CALLBACK_PATH_BYTES {
        return None;
    }
    let (host, port_str) = match authority.rsplit_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (authority, None),
    };
    let ip = strict_ipv4(host)?;
    let port = match port_str {
        Some(s) => canonical_port(s)?,
        None => CALLBACK_DEFAULT_PORT,
    };
    if !callback_host_allowed(ip, ifaces, peer) {
        return None;
    }
    Some(Callback {
        addr: SocketAddr::new(IpAddr::V4(ip), port),
        path: path.to_string(),
    })
}

/// 大小写不敏感地剥前缀（scheme 与 `Second-` 都允许任意大小写形态）。
/// ✓ 前缀比较走字节、返回值走 `get`：非 ASCII 开头的串在字节长度处直接切片会 panic。
fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.as_bytes().get(..prefix.len())?;
    if !head.eq_ignore_ascii_case(prefix.as_bytes()) {
        return None;
    }
    s.get(prefix.len()..)
}

/// 判据：端口只接受规范十进制形态——非空、全 ASCII 数字、多位时不得以 0 开头、值 ∈ 1..=65535。
/// 依据：标准库的整数解析接受显式 `+`（平台事实），`0` 端口也连不上；非规范写法只可能来自
///   手搓请求，放行就会让「同一端口的两种写法」走两条判定路径。
fn canonical_port(s: &str) -> Option<u16> {
    if s.is_empty() || (s.len() > 1 && s.starts_with('0')) || !s.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    s.parse::<u16>().ok().filter(|p| *p > 0)
}

/// 判据：严格点分十进制 IPv4——恰好四段、每段 1..=3 位纯数字、无前导零、每段 ≤255。
/// 依据：标准库 `Ipv4Addr::from_str` 还接受 `1` / `1.2` / `1.2.3` 的 inet_aton 缩写与 32 位
///   整数形态，那些写法在别的解析器里是**另一个**地址；回调面只留一种可解释形态。
fn strict_ipv4(s: &str) -> Option<Ipv4Addr> {
    let parts: Vec<&str> = s.split('.').collect();
    if parts.len() != 4 {
        return None;
    }
    let mut octets = [0u8; 4];
    for (i, part) in parts.iter().enumerate() {
        if part.is_empty()
            || part.len() > 3
            || !part.bytes().all(|b| b.is_ascii_digit())
            || (part.len() > 1 && part.starts_with('0'))
        {
            return None;
        }
        octets[i] = part.parse().ok()?;
    }
    Some(Ipv4Addr::from(octets))
}

/// 判据：回调主机必须「私网 ∧（与本机某张网卡严格同段 ∨ 恰等于发起订阅的对端地址）」，私网半边不可缺。
/// 依据：只判私网会放行 10/8 整段里任意一个地址（跨路由外跳）；只判同段又会把同段出现的公网地址
///   当可信。对端那一半是 TCP 握手已证实的源地址（✗ 不是请求头里能随口写的值），而控制点把回调
///   写成自身地址是最常见形态——宽掩码（/8、/16）的家网下只有这条腿能放行它。
/// ✓ 同段比较逐网卡走 `network::peer_allowed`：掩码口径、`prefix_len` 越界（= 0 或 > 32）的
///   运行期 fail-closed、IPv6 一律拒，三条都在那一个实现点；本函数 ✗ 不得另写一份掩码比较，
///   也不得以 `debug_assert` 代替越界拒绝（release 构建下移位越界没有语义）。
/// ✓ 回环只有当网卡表里就有覆盖它的网卡行时才通过——生产网卡表不含 127/8，故「本机给自己发
///   POST」这条路在真机上天然关死，只在单测注入时敞开。`allow_loopback` 恒传 `false`：
///   ✗ 生产侧来源门不得对回环对端放行，否则这条腿会跟着敞开。
fn callback_host_allowed(ip: Ipv4Addr, ifaces: &[LanInterface], peer: Ipv4Addr) -> bool {
    (is_private_v4(&ip) || ip.is_loopback())
        && (ip == peer
            || ifaces
                .iter()
                .any(|nic| peer_allowed(IpAddr::V4(ip), nic, false)))
}

/// 解析 `TIMEOUT: Second-N` 头并封顶。
/// ✓ 缺头 / `infinite` / 非法形态 / `Second-0` / 越上限一律落到 `SUBSCRIPTION_MAX_TTL_SECS`：
///   蓝本对畸形 TIMEOUT 按「取默认」处理而不是拒订——拒订会让只把 TIMEOUT 写歪的控制点整个订不上；
///   0 秒订阅在语义上没有意义。溢出串按默认，✗ 不得 panic 或回绕。
fn parse_timeout(hdr: Option<&str>) -> u64 {
    let max = limits::SUBSCRIPTION_MAX_TTL_SECS;
    let raw = match hdr {
        Some(v) => v.trim(),
        None => return max,
    };
    if raw.is_empty() || raw.eq_ignore_ascii_case("infinite") {
        return max;
    }
    let digits = match strip_prefix_ci(raw, "second-") {
        Some(d) => d.trim(),
        None => return max,
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return max;
    }
    digits
        .parse::<u64>()
        .ok()
        .filter(|n| *n > 0)
        .map(|n| n.min(max))
        .unwrap_or(max)
}

// ── 订阅表 ──────────────────────────────────────────────

/// 一条订阅的内部条目。
struct Entry {
    svc: ServiceKind,
    callbacks: Vec<Callback>,
    /// 授票时看到的对端地址（`ConnectInfo` 的 IP）。
    /// ✓ 续订与退订必须比对它：SID 是随机 UUID，但局域网里任何一台机器都能猜到有人挂着订阅
    ///   并**从报文头抄走** SID（GENA 的 RENEW/UNSUBSCRIBE 把 SID 明文放在请求头）。
    ///   不绑源就等于把「撤掉别人的订阅 / 顶着别人的订阅续期」开放给同段任意主机。
    /// 依据：本表不存在「换源继续用同一条 SID」的合法腿——控制点换网卡后旧条目只会因外呼
    ///   连续失败被撤（`MAX_NOTIFY_FAILURES`），随后由它自己重新 SUBSCRIBE 拿新票；绑源不打断
    ///   任何正常路径。
    /// 位置：写入点只在 `handle_subscribe`，比对点在 `handle_renew` / `handle_unsubscribe`。
    subscriber: Ipv4Addr,
    /// 绝对过期时刻（单调虚拟时钟，测试可拨表）。
    expires: Instant,
    /// 订阅时授予的 TTL 秒数：`handle_renew` 的冻结签名不带 TIMEOUT 形参，复位只能按它。
    ttl_secs: u64,
    /// 已推出去的事件序号（GENA `SEQ`，首条为 0）。
    seq: u64,
    /// 已同步到的渲染器状态水位（`renderer.seq()` 的单调计数）。
    /// ✓ 差量推送判「水位是否落后」，✗ 判「上一轮 tick 与本轮 tick 是否不同」——后者在
    ///   在途那条未收尾时恰好又有一次变化，会把那次变化永久吞掉。
    synced: u64,
    /// 全量首推的到点时刻，**推成功才清**（失败保留，下拍再取——判据见 `Job::first`）；
    /// 无外呼目标的条目到点即清。
    /// ✓ 该标记同时是差量推送的闸门：回调端点是在 SUBSCRIBE 响应之后才起来的，抢在它就绪前
    ///   推的任何一条（含差量）都会丢。
    first_push_at: Option<Instant>,
    /// 在途标记：上一条 NOTIFY 未收尾时不再取第二条（同一 SID 的 `SEQ` 必须严格递增）。
    in_flight: bool,
    /// 连续推送失败计数：成功收尾清零，到 `MAX_NOTIFY_FAILURES` 才撤订。
    notify_fails: u32,
    /// 上一条位置事件的发出时刻（`POSITION_INTERVAL_MS` 的判定基准；成功与失败都算发出过，
    /// 失败重推交给差量腿，✗ 不得让位置腿自己空转重试）。
    last_position_push: Option<Instant>,
    /// 上一次**实际发出并成功**的状态变量值快照（首推前为 `None` = 无基线必须发全量）。
    /// ✓ 差量事件只发与快照不同的变量（UPnP LastChange 语义）：全量重发会把未变的
    ///   `Volume` 也带进事件，控制点按「音量变了」弹通知（真机切歌双弹窗实锤）。
    last_sent: Option<Vec<(&'static str, String)>>,
}

/// 一次待推送载荷：表侧算好、循环侧执行（持锁区不做 I/O，架构纪律 1）。
pub(crate) struct Job {
    sid: String,
    svc: ServiceKind,
    callbacks: Vec<Callback>,
    seq: u64,
    /// 本次载荷对应到的渲染器状态水位，收尾时写回条目。
    sync_to: u64,
    /// 本条是否首推（成功前标记保留）：首推失败要回拨标记等下拍重试——若只等水位差，
    ///   「订阅后状态一直不变」的静默期里首推丢了就永远不再来，控制点会停在等首推。
    first: bool,
    /// 本条是否纯位置事件：载荷只带 `RelTime`/`AbsTime`，对齐水位不动（位置不占状态差）。
    position: bool,
}

/// GENA 订阅表：`SID` → 条目，外加一份供回调校验用的本机网卡表（带真实前缀长度）。
pub struct SubTable {
    subs: Mutex<HashMap<String, Entry>>,
    ifaces: RwLock<Vec<LanInterface>>,
}

impl SubTable {
    /// 建空表（网卡表为空时除「对端地址即回调地址」外一律被拒，fail-closed）。
    pub fn new() -> std::sync::Arc<Self> {
        Self::with_interfaces(Vec::new())
    }

    /// 用给定网卡表建表（单测注入点；生产装配走 `new` + `set_interfaces`）。
    pub(crate) fn with_interfaces(ifaces: Vec<LanInterface>) -> Arc<Self> {
        Arc::new(Self {
            subs: Mutex::new(HashMap::new()),
            ifaces: RwLock::new(ifaces),
        })
    }

    /// 覆盖网卡表（换网卡 / 拔线自愈后由装配层调用）。
    /// ✓ 起 `run_event_loop` 之前必须先灌表，装配序 = `new` → `set_interfaces` → 起环：
    ///   漏灌的后果是订阅除「回调等于对端自身」外全落 412，且界面看不出原因。
    /// 依据：`network::enumerate()` 是阻塞调用（架构纪律 6），本模块不自取网卡表，只能由装配层喂；
    ///   空表时 `callback_host_allowed` 只剩对端腿（fail-closed 是有意的默认，✗ 不得改成放行）。
    /// 位置：本函数是网卡表进入订阅侧的唯一入口（`with_interfaces` 只在测试构造时用）。
    /// ✓ 整表覆盖、✗ 增量合并：留着旧网段的条目就是继续把已经撤掉的网段当可信回调面。
    pub(crate) fn set_interfaces(&self, ifaces: Vec<LanInterface>) {
        *write_unpoisoned(&self.ifaces) = ifaces;
    }

    /// 当前条目数（含尚未懒清理的过期项）。
    /// 判据：读点全在测试侧（订阅上界与退订核对），因此做成仅测试可见——
    ///   `#[cfg(test)]` 是结构约束，比留一条 `#[allow(dead_code)]` 更难被绕过
    ///   （同形态判据见 `lan_control/runtime.rs` 的关停顺序门）。
    /// 位置：生产侧若真需要订阅数，先在本模块加消费点再摘掉这道门，
    ///   ✗ 不得反向放宽可见性来喂一条日志。
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        lock_unpoisoned(&self.subs).len()
    }

    /// 受理一次 `SUBSCRIBE`（`None` 超时 = 无限，实现侧截到上限）。
    /// ✓ `callback_hdr` 的 `Option` 表达的是**头在场性**（`httpd` 侧 `callback_hdr` 的唯一消费者）：
    ///   `None` = 不带 `CALLBACK` 头 → `Precondition`，`Some(空串)` = 带了但读不出值 → `BadRequest`。
    /// 依据：蓝本 `renderer.go:103-107` 对空 `CALLBACK` 一律 412——没有回调地址就没有外呼目标，
    ///   受理它等于占掉一个 `MAX_SUBSCRIPTIONS` 名额却永不推事件，控制点还以为订阅成立。
    ///   两档的语义差也要求 httpd ✗ 不得用「有值才 `Some`」的取法把在场性折掉。
    /// 判定顺序 = 回调校验 → 容量：校验是纯内存的，先算完再进临界区，好让「容量」这条判定
    ///   和 `insert` 落在**同一把锁的同一个守卫里**（判据见守卫内注释）。
    pub async fn handle_subscribe(
        &self,
        svc: ServiceKind,
        callback_hdr: Option<&str>,
        timeout_hdr: Option<&str>,
        peer: Ipv4Addr,
    ) -> Result<SubAck, SubReject> {
        let callbacks = match callback_hdr {
            // ✓ 缺 `CALLBACK` 头一律拒绝受理（蓝本 `renderer.go:104-106`），✗ 不得退化成
            //   「受理但不外呼」的占位条目——那会挤掉一个真控制点的名额。
            None => return Err(SubReject::Precondition),
            Some(hdr) => {
                if hdr.trim().is_empty() {
                    // 头在场但值为空 = 头本身坏了（✗ 不等同「不带该头」，那档见上面的 `None` 支）。
                    return Err(SubReject::BadRequest);
                }
                let ifaces = read_unpoisoned(&self.ifaces).clone();
                validate_callbacks(hdr, &ifaces, peer)?
            }
        };
        let ttl_secs = parse_timeout(timeout_hdr);
        let now = Instant::now();
        let sid = format!("uuid:{}", new_uuid());
        // ✓ 出日志只用摘要，票面本身只进订阅表与响应头（判据见 `sid_hint`）。
        let hint = sid_hint(&sid);
        {
            // ✓ 容量判定与插入必须共用同一个守卫：`len()` 与 `insert()` 分开取放锁时，两条并发
            //   `SUBSCRIBE` 能在检查与插入之间同时读到「未满」，`limits::MAX_SUBSCRIPTIONS` 就不是
            //   外呼扇出的硬上界（越界幅度 = 竞态窗口内的并发请求数，对接近满的表反复打可持续越界）。
            // 依据：本函数由 httpd 的 tokio worker 并发驱动；守卫内只做纯内存操作（架构纪律 1），
            //   回调校验这类可能耗时的判定已全部留在锁外。
            let mut guard = lock_unpoisoned(&self.subs);
            if guard.len() >= limits::MAX_SUBSCRIPTIONS {
                return Err(SubReject::TooMany);
            }
            guard.insert(
                sid.clone(),
                Entry {
                    svc,
                    callbacks,
                    subscriber: peer,
                    expires: now + Duration::from_secs(ttl_secs),
                    ttl_secs,
                    seq: 0,
                    // 新条目的水位从 0 起：首推本来就要推一份全量现值，无需对齐到当前计数。
                    synced: 0,
                    // 条目一律留首推标记：到点只清标记，没有外呼目标时不产生载荷（判据见 `take_jobs`）。
                    first_push_at: Some(now + Duration::from_millis(FIRST_PUSH_DELAY_MS)),
                    in_flight: false,
                    notify_fails: 0,
                    last_position_push: None,
                    last_sent: None,
                },
            );
        }
        append_log(&format!("[dlna] 订阅 {} 服务 -> {hint}", svc_tag(svc)));
        Ok(SubAck {
            sid,
            timeout_secs: ttl_secs,
        })
    }

    /// 受理一次 `RENEW`：复位 TTL 并回同一 `SID`。
    /// ✓ 复位用订阅时授予的 `ttl_secs`——签名里没有 TIMEOUT 形参，这里偷换成上限会让
    ///   「请求 30s 的控制点」在第一次续订后变成 1800s。
    /// ✓ 必须比对 `peer` 与授票来源：不符即按「票不在表里」拒（判据见 `Entry::subscriber`）。
    ///   来源不符与票不存在 ✗ 不得分档出码——差异响应等于给同段主机一条「这张票是真的」的
    ///   判据，可以二分法试出有效 SID。
    /// 位置：比对点只在本函数与 `handle_unsubscribe`，出码仍归 `httpd::subreject_status`。
    pub async fn handle_renew(&self, sid: &str, peer: Ipv4Addr) -> Result<SubAck, SubReject> {
        let now = Instant::now();
        let granted = {
            let mut guard = lock_unpoisoned(&self.subs);
            match guard.get_mut(sid) {
                Some(entry) if entry.subscriber == peer => {
                    entry.expires = now + Duration::from_secs(entry.ttl_secs);
                    Some(entry.ttl_secs)
                }
                Some(_) | None => None,
            }
        };
        // 日志落在守卫之外（持锁区只纯内存，架构纪律 1）。
        let Some(granted) = granted else {
            append_verbose_log(&format!(
                "[dlna] 续订被拒（票不在表内或来源不符）: {}",
                sid_hint(sid)
            ));
            return Err(SubReject::NotFound);
        };
        Ok(SubAck {
            sid: sid.to_string(),
            timeout_secs: granted,
        })
    }

    /// 受理一次 `UNSUBSCRIBE`：移出条目，此后不再向该 `SID` 外呼。
    /// ✓ 比对 `peer` 与授票来源，不符按「票不在表里」拒，且条目必须**原样留着**——
    ///   ✗ 不得因为一次冒名退订就把真控制点的订阅拆掉（那等于把「知道票面」变成拒绝服务）。
    pub fn handle_unsubscribe(&self, sid: &str, peer: Ipv4Addr) -> Result<(), SubReject> {
        let mut guard = lock_unpoisoned(&self.subs);
        if !guard.get(sid).is_some_and(|entry| entry.subscriber == peer) {
            return Err(SubReject::NotFound);
        }
        guard.remove(sid);
        Ok(())
    }

    /// 取本轮该推的载荷：顺手清掉过期条目，把到点的全量首推排在差量之前，
    /// 并为取走的条目打上在途标记。
    ///
    /// 判据：`first_push_at` 仍在场（未到点）时**一条都不取**——含差量；首推标记清掉后才进差量
    ///   判定，且差量只看「`renderer_seq` 落后于条目水位」；ConnectionManager 永不进差量推送
    ///   （属性全静态，裁定是「订阅成功推一次」）；无外呼目标的条目只清标记、不外呼。
    /// 位置：过期、在途、水位三道的判定只在本函数，推送侧 ✗ 不得再判一次。
    /// ✓ 持锁区只做纯内存读写（架构纪律 1）：过期条目先在锁内收进 `Vec`，日志等守卫出作用域再落。
    ///   依据：日志入口会写文件——首调 `log_sender()` 还要 spawn 写线程、通道断开时退到同步写，
    ///   把它压进 `subs` 的临界区就是给 httpd 三条 `handle_*` 的争用加一次磁盘往返。
    pub(crate) fn take_jobs(&self, now: Instant, renderer_seq: u64) -> Vec<Job> {
        let mut jobs: Vec<Job> = Vec::new();
        let mut swept: Vec<String> = Vec::new();
        {
            let mut guard = lock_unpoisoned(&self.subs);
            guard.retain(|sid, entry| {
                if entry.expires <= now {
                    swept.push(sid.clone());
                    return false;
                }
                if entry.in_flight {
                    return true;
                }
                let first_due = match entry.first_push_at {
                    Some(due) if due <= now => {
                        // ✓ 有外呼目标时到点**不清**标记——成功由 `finish_job` 清、失败保留
                        //   等下拍重取；无目标的条目到点即清（结构兜底支不产载荷）。
                        if entry.callbacks.is_empty() {
                            entry.first_push_at = None;
                        }
                        true
                    }
                    _ => false,
                };
                if !first_due {
                    if entry.first_push_at.is_some() {
                        // 首推还没到点，差量同样压着：水位差不会丢（标记清掉后仍比得出落后）。
                        return true;
                    }
                    if entry.svc == ServiceKind::Cm || renderer_seq <= entry.synced {
                        return true;
                    }
                }
                if entry.callbacks.is_empty() {
                    // ✓ 空回调条目不得产出载荷——这是「不外呼」的结构兜底。
                    // 依据：`handle_subscribe` 已把缺 `CALLBACK` 头判成 412，条目侧唯一构造点
                    //   产出的 `callbacks` 恒非空 ⇒ 本支在生产路径不可达；留着的代价是一次
                    //   `Vec::is_empty`，收益是将来出现第二个建表入口时不会把空目标塞进 `Job`
                    //   （外呼腿拿到空 callbacks 会静默「推送成功」，水位被对齐 ⇒ 事件永久丢）。
                    // 位置：标记已在上面清掉；用例侧从表内直插空条目钉本支（见 `first_push_fires_once_after_the_delay`）。
                    return true;
                }
                entry.in_flight = true;
                jobs.push(Job {
                    sid: sid.clone(),
                    svc: entry.svc,
                    callbacks: entry.callbacks.clone(),
                    seq: entry.seq,
                    sync_to: renderer_seq,
                    first: entry.first_push_at.is_some(),
                    position: false,
                });
                true
            });
        }
        for sid in swept {
            append_verbose_log(&format!("[dlna] 订阅过期，移除 {}", sid_hint(&sid)));
        }
        jobs
    }

    /// 取到点的位置事件（仅在播放推进态由循环调用，档位判定见 `run_event_loop`）。
    /// 判据：位置腿只给「已完成首推、不在途、未过期」的 AVT 条目产出载荷；
    ///   `sync_to` 回填条目现水位——位置事件 ✗ 不得对齐状态差（否则状态变化会被静默吞掉）。
    /// 依据：CP 的进度条与歌词按 AVT 规格的 Device Position Notification 打点
    ///   （间隔见 `POSITION_INTERVAL_MS`），状态静默的播放期没有差量可推，不接这条腿
    ///   控制点只能退回自身轮询节奏。
    pub(crate) fn take_position_jobs(&self, now: Instant) -> Vec<Job> {
        let mut jobs: Vec<Job> = Vec::new();
        let mut guard = lock_unpoisoned(&self.subs);
        for (sid, entry) in guard.iter_mut() {
            if entry.svc != ServiceKind::Avt
                || entry.in_flight
                || entry.first_push_at.is_some()
                || entry.expires <= now
            {
                continue;
            }
            if let Some(at) = entry.last_position_push {
                // ✓ 到点判定带半拍容差（`POSITION_INTERVAL_MS − EVENT_TICK_MS/2`）：
                //   不带容差时 deadline 落在两个 tick 之间就整拍顺延，实测节拍呈
                //   1.0/1.5s 交替——`RelTime` 是整秒截断，1.5s 帧必然跳秒（用户观感
                //   「进度/歌词 2s 一跳」的直接来源）。容差后实际间隔恒在 0.75–1.0s。
                if now.duration_since(at)
                    < Duration::from_millis(POSITION_INTERVAL_MS - limits::EVENT_TICK_MS / 2)
                {
                    continue;
                }
            }
            entry.in_flight = true;
            entry.last_position_push = Some(now);
            jobs.push(Job {
                sid: sid.clone(),
                svc: ServiceKind::Avt,
                callbacks: entry.callbacks.clone(),
                seq: entry.seq,
                sync_to: entry.synced,
                first: false,
                position: true,
            });
        }
        jobs
    }

    /// 差量判定（发送前置）：返回本次应发的事件变量子集；`None` = 无差异（本轮不发事件，
    /// 调用侧 `skip_job` 收尾）。
    /// ✓ 基线只记「实际发出且成功」的全量现值（`finish_job` 的 snapshot 形参）：
    ///   全量重发未变变量会让控制点按变化处理——真机切歌时 RCS 的 `Volume=100` 被重发，
    ///   App 连续弹「音量为100」通知即此害。
    /// 判据：条目序号已换（撤订重建）同样回 `None`——旧载荷 ✗ 不得发给新订阅。
    pub(crate) fn diff_props(
        &self,
        job: &Job,
        current: &[(&'static str, String)],
    ) -> Option<Vec<(&'static str, String)>> {
        let guard = lock_unpoisoned(&self.subs);
        let entry = guard.get(&job.sid)?;
        if entry.seq != job.seq {
            return None;
        }
        match &entry.last_sent {
            // 首推无基线：全量即差量。
            None => Some(current.to_vec()),
            Some(base) => {
                let changed = current
                    .iter()
                    .filter(|(name, val)| {
                        base.iter()
                            .find(|(bname, _)| bname == name)
                            .is_none_or(|(_, bval)| bval != val)
                    })
                    .map(|(name, val)| (*name, val.clone()))
                    .collect::<Vec<_>>();
                (!changed.is_empty()).then_some(changed)
            }
        }
    }
    /// 一轮推送正常收尾：序号前移、水位对齐、解除在途标记、清零失败计数、清首推标记；
    /// `snapshot = Some(全量现值)` 时同步更新差量基线（仅状态事件；位置事件传 `None`）。
    /// ✓ 只在表里仍是本次序号时前移——期间条目被撤再建（新条目 seq 归 0）时不得替别人加计数、
    ///   也不得替新条目对齐水位；✗ 不得按「发了几个回调」递增，同一轮多回调只算一个事件
    ///   （GENA 的 `SEQ` 是订阅维度）。
    /// ✓ 水位只单调前移（`max`）：载荷是在 `renderer_seq` 那一刻取走的，正文却在稍后才现读，
    ///   现读值可能更新——对齐到取值那一刻只会多推一次，✗ 不会漏推。
    pub(crate) fn finish_job(&self, job: &Job, snapshot: Option<&[(&'static str, String)]>) {
        let mut guard = lock_unpoisoned(&self.subs);
        if let Some(entry) = guard.get_mut(&job.sid) {
            if entry.seq == job.seq {
                entry.seq += 1;
                entry.synced = entry.synced.max(job.sync_to);
                if job.first {
                    entry.first_push_at = None;
                }
                if let Some(values) = snapshot {
                    entry.last_sent = Some(values.to_vec());
                }
            }
            entry.in_flight = false;
            entry.notify_fails = 0;
        }
    }

    /// 无差量轮次的收尾：只对齐水位、解除在途、清零失败计数；✗ 不占 `SEQ`、不动基线
    ///   （本轮没有任何事件发出，GENA 序号只数实际事件）。
    pub(crate) fn skip_job(&self, job: &Job) {
        let mut guard = lock_unpoisoned(&self.subs);
        if let Some(entry) = guard.get_mut(&job.sid) {
            if entry.seq == job.seq {
                entry.synced = entry.synced.max(job.sync_to);
                if job.first {
                    entry.first_push_at = None;
                }
            }
            entry.in_flight = false;
            entry.notify_fails = 0;
        }
    }

    /// 一轮推送失败的收尾：解除在途标记并累计连续失败；到上限才撤订。
    /// 依据：手机 App 重连时回调端口有秒级重启窗口（真机实测 ≈3s 后恢复监听），单次失败即撤订
    ///   会把窗口放大成「控制点拿着已死 SID 等事件」——在途标记必须解开，否则水位落后也不会
    ///   再被 `take_jobs` 取到（同一 SID 的 SEQ 递增约束只限「同时在途」，不限重试）。
    /// ✓ 撤订与计数都必须先过「仍是本次条目且本次序号」守卫：撤订重来的新条目从 0 计。
    /// 位置：失败计数的唯一增减对在 `dispatch_job` 两条出口上，✗ 调用侧不得再判失败次数。
    pub(crate) fn fail_job(&self, job: &Job) -> bool {
        let mut guard = lock_unpoisoned(&self.subs);
        let Some(entry) = guard.get_mut(&job.sid) else {
            return false;
        };
        // 序号不匹配 = 条目已被撤并重建成新订阅：本次失败的在途标记随旧条目一起没了，
        // ✗ 不得替新条目解在途或计失败（那是把上一世的账记到这一世）。
        if entry.seq != job.seq {
            return false;
        }
        entry.in_flight = false;
        entry.notify_fails += 1;
        if entry.notify_fails >= MAX_NOTIFY_FAILURES {
            guard.remove(&job.sid);
            return true;
        }
        false
    }
}

// ── 事件体构造 ──────────────────────────────────────────

/// 读某一服务的全部事件属性现值。
/// ✓ 唯一读点是 `renderer.state_var`：状态变量的口径归状态机（与描述文档的
///   `relatedStateVariable` 同源），本模块 ✗ 不得按界面快照另算一份——那是同一值的第二处真源。
/// ✓ 取不到值的属性**整条省略**（不猜默认值），空集合仍产出合法信封。
/// ✗ 状态事件不得混入位置对：进度走 `take_position_jobs` 专轨——混进来会把每拍漂移
///   带进差量基线，状态事件被退化成每秒全量（音量弹窗风暴的同形祸根）。
fn event_props(svc: ServiceKind, renderer: &Renderer) -> Vec<(&'static str, String)> {
    event_vars(svc)
        .iter()
        .filter_map(|name| renderer.state_var(svc, name).map(|val| (*name, val)))
        .collect()
}

/// 位置事件的载荷对：事件名 `RelTime`/`AbsTime`，取值走状态变量的时钟形态（同源单点）。
fn position_props(renderer: &Renderer) -> Vec<(&'static str, String)> {
    POSITION_VARS
        .iter()
        .filter_map(|(tag, var)| {
            renderer
                .state_var(ServiceKind::Avt, var)
                .map(|val| (*tag, val))
        })
        .collect()
}

/// 构造事件体（GENA propertyset）。
/// 判据：AVT / RCS 的属性必须包一层 `LastChange`（内层再包 `Event` + `InstanceID val="0"`），
///   RCS 的每个属性还带 `channel="Master"`；CM 直接平铺属性，空值出成 `<X></X>`。
/// 依据：UPnP AV 服务把状态变化定义在 `LastChange` 单一属性里，控制点按内层命名空间解析；
///   `channel` 是本机唯一支持的 Master 通道档位（✗ 写别的值会让控制点按另一通道渲染）。
/// 位置：事件体的唯一构造点；属性顺序取自 `event_vars`（固定顺序才让字节级断言成立）。
fn build_event_body(svc: ServiceKind, props: &[(&str, String)]) -> String {
    let mut out = String::from(XML_DECL);
    out.push_str(&format!("<e:propertyset xmlns:e=\"{EVENT_NS}\">"));
    if svc == ServiceKind::Cm {
        for (name, val) in props {
            out.push_str(&format!(
                "<e:property><{name}>{val}</{name}></e:property>",
                val = xml_escape(val)
            ));
        }
    } else {
        let ns = if svc == ServiceKind::Rc {
            RCS_META_NS
        } else {
            AVT_META_NS
        };
        let mut inner = format!("<Event xmlns=\"{ns}\"><InstanceID val=\"0\">");
        for (name, val) in props {
            inner.push_str(&if svc == ServiceKind::Rc {
                format!(
                    "<{name} channel=\"Master\" val=\"{val}\"/>",
                    val = xml_escape(val)
                )
            } else {
                format!("<{name} val=\"{val}\"/>", val = xml_escape(val))
            });
        }
        inner.push_str("</InstanceID></Event>");
        // 双重转义：内层整段是 `LastChange` 的文本节点。
        out.push_str(&format!(
            "<e:property><LastChange>{inner}</LastChange></e:property>",
            inner = xml_escape(&inner)
        ));
    }
    out.push_str("</e:propertyset>");
    out
}

// ── NOTIFY 客户端 ───────────────────────────────────────

/// 拼一帧 GENA NOTIFY 请求（手写最小 HTTP/1.1）。
/// ✓ 请求行用 origin-form 路径（`NOTIFY /eventGena HTTP/1.1`）：星号形式只在 SSDP 组播里合法，
///   对端 http 服务器对 `NOTIFY *` 普遍回 4xx，会被推送侧误判成「订阅失效」而拆掉正常订阅。
/// ✓ 头名全大写（GENA §2.1.2.2 示例形态；对端解析本就要求大小写不敏感）。
/// ✓ `CONTENT-LENGTH` 取 UTF-8 字节数，✗ 不是字符数（曲目名常是 CJK）。
fn notify_frame(cb: &Callback, sid: &str, seq: u64, body: &str) -> String {
    format!(
        "NOTIFY {path} HTTP/1.1\r\n\
         HOST: {host}\r\n\
         CONTENT-LENGTH: {len}\r\n\
         CONTENT-TYPE: text/xml; charset=\"utf-8\"\r\n\
         NT: upnp:event\r\n\
         NTS: upnp:propchange\r\n\
         SID: {sid}\r\n\
         SEQ: {seq}\r\n\
         CONNECTION: close\r\n\r\n{body}",
        path = cb.path,
        host = cb.addr,
        len = body.len(),
    )
}

/// 向一个回调端点推送一帧事件；失败回 `Err(原因短语)`，调用侧据此撤订阅。
/// 判据：连接失败 / 写失败 / 超时 / 明确读到非 2xx = 失败；
///   对端收完就关、一个状态行都没发 = **不判**失败。
/// 依据：GENA §2.1.5 要求订阅者回 200，但把「没回响应」也判失败会让静默实现的订阅
///   永远收不到事件（对方只在主动重订时才察觉）；真死的端点在连接阶段就报错，照样被拆。
/// ✓ 带系统错误码 / 状态码的明细在**检出点**就地进详细日志，返回值只留一句短语给汇总日志：
///   原因串全程只走日志面，✗ 不得回流到任何用户可见文案（那是要进语言包的界面串）。
async fn send_notify(cb: &Callback, sid: &str, seq: u64, body: &str) -> Result<(), &'static str> {
    let frame = notify_frame(cb, sid, seq, body);
    let addr = cb.addr;
    let work = async move {
        let mut stream = match TcpStream::connect(addr).await {
            Ok(s) => s,
            Err(e) => {
                append_verbose_log(&format!("[dlna] 回调 {addr} 连接失败: {e}"));
                return Err("连接失败");
            }
        };
        if let Err(e) = stream.write_all(frame.as_bytes()).await {
            append_verbose_log(&format!("[dlna] 向 {addr} 写入失败: {e}"));
            return Err("写入失败");
        }
        // 只要状态行：读一段就够判 2xx，响应正文与本模块无关。
        let mut buf = [0u8; NOTIFY_HEAD_BYTES];
        let n = stream.read(&mut buf).await.unwrap_or(0);
        Ok::<String, &'static str>(String::from_utf8_lossy(&buf[..n]).to_string())
    };
    let head = match tokio::time::timeout(Duration::from_millis(NOTIFY_TIMEOUT_MS), work).await {
        Err(_) => {
            append_verbose_log(&format!("[dlna] 回调 {addr} 等响应超时"));
            return Err("响应超时");
        }
        Ok(r) => r?,
    };
    if head.is_empty() {
        append_verbose_log(&format!("[dlna] 回调 {addr} 未回状态行，按已送达处理"));
        return Ok(());
    }
    // 状态行 = `HTTP/1.1 <三位码> <reason>`；读不出码（非 HTTP 响应）按失败处理。
    let code = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    if !(200..300).contains(&code) {
        append_verbose_log(&format!("[dlna] 回调 {addr} 回状态码 {code}"));
        return Err("非 2xx 响应");
    }
    Ok(())
}

/// 把一个载荷交给独立任务推送：单次失败只计一次账（水位不动、下拍重推），
/// 连续到 `MAX_NOTIFY_FAILURES` 才撤订。
/// ✓ 推送不得占用 tick 循环：超时上界（`NOTIFY_TIMEOUT_MS`）大于节拍
///   （`limits::EVENT_TICK_MS`），同步等就会漏拍；在途标记由 `take_jobs` / `finish_job` /
///   `fail_job` 成对负责。
fn dispatch_job(table: Arc<SubTable>, job: Job, renderer: Arc<Renderer>) {
    tokio::spawn(async move {
        // 位置腿与状态腿分轨：位置载荷只有 `RelTime`/`AbsTime`，✗ 不动差量基线。
        // 基线快照用取现值时的全量集合（与差量同一次读），成功发出后交给 `finish_job`。
        let mut snapshot: Option<Vec<(&'static str, String)>> = None;
        let props = if job.position {
            position_props(&renderer)
        } else {
            let current = event_props(job.svc, &renderer);
            match table.diff_props(&job, &current) {
                Some(changed) => {
                    snapshot = Some(current);
                    changed
                }
                None => {
                    table.skip_job(&job);
                    return;
                }
            }
        };
        let body = build_event_body(job.svc, &props);
        for cb in &job.callbacks {
            if let Err(reason) = send_notify(cb, &job.sid, job.seq, &body).await {
                if table.fail_job(&job) {
                    append_log(&format!(
                        "[dlna] 连续 {MAX_NOTIFY_FAILURES} 次推送失败（{} -> {reason}），撤销订阅 {}",
                        svc_tag(job.svc),
                        sid_hint(&job.sid),
                    ));
                }
                return;
            }
        }
        table.finish_job(&job, snapshot.as_deref());
    });
}

// ── 事件循环 ────────────────────────────────────────────

/// 投播身份的**指纹**类型：只装「界面要跟着变」的身份字段。
/// 判据：✗ 不得含 `rel_time`——播放位置每拍都在漂，算进指纹等于把设置页变成
///   `EVENT_TICK_MS` 周期的广播源（每次广播都要整份 `DlnaStatus` 序列化 + 前端整卡重渲染）。
/// 依据：设置页这张卡片的呈现只读 `title` / `source` / `phase`（见 `settings-dlna.js` 的
///   投播内容行），进度位置由控制点侧的 `GetPositionInfo` 与 `LastChange` 负责，界面不靠广播走秒。
///   `duration` 进指纹是因为换曲时它与 `title` 同批落，漏掉会让「时长已知」这一事实晚一拍上屏。
/// 位置：字段集只在本类型一处；投递条件见 `run_event_loop`，重播实现见 `runtime::Inner::refresh_status`。
type TransportIdentity = (String, Option<String>, Option<String>, u64);

/// 从快照取身份指纹（字段口径的判据见 `TransportIdentity`）。
fn transport_identity(snap: &TransportSnapshot) -> TransportIdentity {
    (
        snap.state.clone(),
        snap.title.clone(),
        snap.source.clone(),
        snap.duration,
    )
}

/// 事件推送循环：状态水位差分 + tick 对齐 + 过期条目懒清理 + 投播身份变化的重播请求；
/// `stop` 置位即收尾。
///
/// 判据：每拍把 `renderer.seq()` 现值交给 `take_jobs` 比条目水位，✗ 循环侧不得自留一份
///   「上一拍读数」做比较——在途那条未收尾时恰好又变一次，按拍比较会把这次变化永久吞掉。
/// ⚠ 与上面的水位判据形同而理不同：身份指纹**必须**自留上一拍读数——GENA 那一条比的是
///   「某个订阅有没有收到过这一份状态」（水位是全局计数，不会漏），本条比的是
///   「界面事实变没变」（事实是值，不存上一次的值得不出「变了」）。
/// ✓ 指纹变化时只向 actor 投一枚 `Action::RefreshStatus`，✗ 本模块不得自己 `emit` 状态事件——
///   设置页状态广播的唯一发射者是 actor（判据见 `runtime::AppSink::emit_status` 与
///   `Inner::refresh_status`）；这里 emit 会把同一事实变成两条流、并把载荷拼在错误的线程上。
/// 依据：节拍 = `limits::EVENT_TICK_MS`，与进度条按秒推进的读数口径对齐。
///   `status_tx` 容量 1：队列已有一条待处理请求时 `try_send` 报 Full 直接丢弃，actor 消费那一条
///   时读的是**当时**的快照 ⇒ 合流不丢事实，只把广播推迟一个 tick。
/// ✓ 每拍只读一次 `seq()`（在 `take_jobs` 之前），✗ 分两处读会让「决定推不推」和
///   「写回的水位」不是同一个值。
/// 位置：GENA 外呼的唯一循环；装配层 ✗ 不得再起第二条推送腿。
pub async fn run_event_loop(
    table: std::sync::Arc<SubTable>,
    renderer: std::sync::Arc<Renderer>,
    mut stop: watch::Receiver<bool>,
    status_tx: mpsc::Sender<Action>,
) {
    let mut tick = tokio::time::interval(Duration::from_millis(limits::EVENT_TICK_MS));
    // ✓ 进环先取基线、✗ 首拍不得投递：`start` 的成功落账那一趟已经播过当前快照，
    //   基线若留空，首拍必把同一事实重播一遍（容量 1 通道挡不住，因为它真的发了）。
    let mut last_identity = Some(transport_identity(&renderer.snapshot()));
    loop {
        tokio::select! {
            _ = tick.tick() => {
                let now = Instant::now();
                let seq = renderer.seq();
                for job in table.take_jobs(now, seq) {
                    dispatch_job(Arc::clone(&table), job, Arc::clone(&renderer));
                }
                let snap = renderer.snapshot();
                // ✓ 播放推进态补位置事件：状态静默的播放期没有差量可推，CP 的进度与歌词
                //   按这条腿打点（档位与间隔判据见 `take_position_jobs`）。
                if snap.state == STATE_PLAYING || snap.state == STATE_TRANSITIONING {
                    for job in table.take_position_jobs(now) {
                        dispatch_job(Arc::clone(&table), job, Arc::clone(&renderer));
                    }
                }
                let identity = transport_identity(&snap);
                if last_identity.as_ref() != Some(&identity) {
                    last_identity = Some(identity);
                    let _ = status_tx.try_send(Action::RefreshStatus);
                }
            }
            // 发送端被丢弃（装配层已拆除）同样按「该收尾」处理：没有关停信号时继续外呼是错的。
            _ = stop.changed() => {
                if *stop.borrow_and_update() {
                    return;
                }
            }
        }
    }
}

// ── 测试 ────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dlna::model::MpvEvent;
    use crate::dlna::mpv::MpvClient;

    /// 测试构造的网卡行：只有 `address` 与 `prefix_len` 参与同段判定，其余字段是占位。
    fn nic(address: &str, prefix_len: u8) -> LanInterface {
        LanInterface {
            id: "test-nic".to_string(),
            name: "test-nic".to_string(),
            address: address.to_string(),
            prefix_len,
            metric: 25,
            physical: true,
        }
    }

    /// 注入「本机在 192.168.1.5/24」这块最普通的网卡表。
    fn lan_ifaces() -> Vec<LanInterface> {
        vec![nic("192.168.1.5", 24)]
    }

    /// 注入只有回环的网卡表（假 TCP 端点的用例）：生产网卡表恒不含回环，见判据注释。
    fn loopback_ifaces() -> Vec<LanInterface> {
        vec![nic("127.0.0.1", 8)]
    }

    fn v4(s: &str) -> Ipv4Addr {
        s.parse().unwrap()
    }

    /// 测试灌表腿用的合法回调：主机部分取**对端自身**地址，因此不依赖网卡表（空表也过）。
    /// 依据：缺 `CALLBACK` 头自 `handle_subscribe` 起就是 412（蓝本 `renderer.go:103-107`），
    ///   ✗ 不得再拿「不带该头」当占位手段。
    fn peer_cb(peer: Ipv4Addr) -> String {
        format!("<http://{peer}:9/ev>")
    }

    // ── 回调校验（SSRF 面） ──

    /// 判据：同段私网的 `<http://ip:port/path>` 放行；端口缺省补 80、路径原样留下、
    ///   `<http://a> <http://b>` 的多地址形态全部解析。
    /// 可证伪：把网段判定删掉 ⇒ 下面的拒订用例转红；把路径丢掉 ⇒ `path` 断言转红。
    #[test]
    fn validate_callbacks_accepts_same_subnet_private_urls() {
        let ifaces = lan_ifaces();
        let peer = v4("192.168.1.20");
        let one =
            validate_callbacks("<http://192.168.1.40:49152/eventGena>", &ifaces, peer).unwrap();
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].addr, "192.168.1.40:49152".parse().unwrap());
        assert_eq!(one[0].path, "/eventGena", "origin-form 路径必须随地址留下");

        let no_port = validate_callbacks("<http://192.168.1.40>", &ifaces, peer).unwrap();
        assert_eq!(no_port[0].addr.port(), CALLBACK_DEFAULT_PORT);
        assert_eq!(no_port[0].path, "/");

        let no_scheme_case = validate_callbacks("<HTTP://192.168.1.40/x>", &ifaces, peer).unwrap();
        assert_eq!(no_scheme_case[0].path, "/x", "scheme 大小写不敏感");

        let many = validate_callbacks(
            "<http://192.168.1.40/a> <http://192.168.1.41/b>",
            &ifaces,
            peer,
        )
        .unwrap();
        assert_eq!(many.len(), 2, "多回调必须全部收下");
    }

    /// 判据（「删掉校验即红」显式一条）：下面每一形都是**外跳面**，一律 412 档拒绝——
    ///   公网址 / 跨段私网 / https / 域名 / 裸 host / 其它 scheme / 超 `MAX_CALLBACKS` 个地址 /
    ///   inet_aton 缩写 / 整数形态 / 前导零 / userinfo / IPv6 字面量 / 端口 0 与非规范 /
    ///   路径含空白或 CR / 回环（网卡表无回环时）/ `0/8` 占位 / 组播 / CGNAT `100.64/10` /
    ///   十六进制串形态。
    /// 可证伪：把 `validate_callbacks` 直接返回放行（等价于删掉校验）⇒ 本条每一枚断言转红；
    ///   只删 scheme 判定 ⇒ https 转红；只删网段判定 ⇒ 8.8.8.8 与 10.0.2.9 转红；
    ///   把私网半边换成「v4 恒真」⇒ `0.0.0.0` / 组播 / CGNAT / APIPA 四枚一起转红
    ///   （这四枚是 `is_private_v4` 排除面的唯一夹具守卫）。
    #[test]
    fn validate_callbacks_rejects_every_outbound_probe_shape() {
        let ifaces = lan_ifaces();
        // 对端取一个与全部夹具都不同段的地址：任何一条若被「等于对端」放行即是判定链漏了。
        let peer = v4("192.168.9.9");
        let four = "<http://192.168.1.1/a> <http://192.168.1.2/b> <http://192.168.1.3/c> \
                    <http://192.168.1.4/d>"
            .to_string();
        let cases: &[(&str, &str)] = &[
            ("公网地址", "http://8.8.8.8/"),
            ("跨段私网", "http://10.0.2.9/"),
            ("跨段公网", "http://172.16.5.4/"),
            ("APIPA 段", "http://169.254.1.1/"),
            ("本机占位段", "http://0.0.0.0/"),
            ("组播地址", "http://239.255.255.250/"),
            ("运营商级 NAT 段", "http://100.64.0.1/"),
            ("十六进制形态", "http://0xC0A80128/"),
            ("https 回调", "https://192.168.1.40/"),
            ("域名回调", "http://attacker.example/"),
            ("裸 host 无 scheme", "192.168.1.40:8080"),
            ("其它 scheme", "file:///etc/passwd"),
            ("inet_aton 缩写", "http://192.168.1/"),
            ("32 位整数形态", "http://3232235521/"),
            ("前导零", "http://032.168.1.40/"),
            ("带 userinfo", "http://u@192.168.1.40/"),
            ("IPv6 字面量", "http://[::1]/"),
            ("端口为 0", "http://192.168.1.40:0/"),
            ("端口非规范", "http://192.168.1.40:080/"),
            ("端口越界", "http://192.168.1.40:99999/"),
            ("带显式加号的端口", "http://192.168.1.40:+80/"),
            ("路径含空格", "http://192.168.1.40/a b"),
            ("路径含 CR", "http://192.168.1.40/a\r\nX: 1"),
            ("回环（网卡表无回环）", "http://127.0.0.1:8080/"),
        ];
        for (label, hdr) in cases {
            assert_eq!(
                validate_callbacks(hdr, &ifaces, peer),
                Err(SubReject::Precondition),
                "{label} 必须拒订: {hdr}"
            );
        }
        assert_eq!(
            validate_callbacks(&four, &ifaces, peer).map(|v| v.len()),
            Ok(limits::MAX_CALLBACKS),
            "上界本身必须放行（判据不要写成上界外一格）"
        );
        assert_eq!(
            validate_callbacks(&format!("{four} <http://192.168.1.5/e>"), &ifaces, peer),
            Err(SubReject::Precondition),
            "回调数超过 MAX_CALLBACKS 必须拒订"
        );
    }

    /// 判据：头在场却读不出任何 URL（空串 / 只剩尖括号）= 语法非法 → `BadRequest`，
    ///   与「回调不合法」分档（前者是请求写坏了，后者是被安全门挡下）。
    /// 可证伪：把空集合分支改成 `Ok(Vec::new())` ⇒ 三条断言同时转红。
    #[test]
    fn validate_callbacks_reports_bad_request_for_unreadable_header() {
        let ifaces = lan_ifaces();
        for hdr in ["", "   ", "<>", "< >"] {
            assert_eq!(
                validate_callbacks(hdr, &ifaces, v4("192.168.1.20")),
                Err(SubReject::BadRequest),
                "读不出 URL 的头 `{hdr:?}` 必须按语法非法处理"
            );
        }
    }

    /// 判据：网卡表含回环时回环回调放行（假端点用例依赖这条），且回环**不能**借私网判定
    ///   绕过网卡表；「等于对端」这条腿只在私网判定之内生效——公网对端不能拿自己的地址当出口，
    ///   网卡段之外的第三方地址只有等于对端时才放行。
    /// 可证伪：删掉 `is_loopback` 分支 ⇒ 第一条转红；把回环当万能放行 ⇒ 第二条转红；
    ///   把「等于对端」写成无条件放行 ⇒ 第四、五条转红。
    #[test]
    fn validate_callbacks_follows_the_injected_interface_table() {
        let ok = validate_callbacks(
            "http://127.0.0.1:8080/ev",
            &loopback_ifaces(),
            v4("192.168.1.20"),
        )
        .unwrap();
        assert_eq!(ok[0].addr.ip(), IpAddr::V4(v4("127.0.0.1")));
        assert_eq!(
            validate_callbacks(
                "http://127.0.0.1:8080/ev",
                &lan_ifaces(),
                v4("192.168.1.20")
            ),
            Err(SubReject::Precondition),
            "网卡表里没有回环时，回环回调必须拒"
        );
        assert_eq!(
            validate_callbacks(
                "http://10.1.200.7:80/",
                &[nic("10.1.2.5", 24)],
                v4("10.1.9.9")
            ),
            Err(SubReject::Precondition),
            "网卡行按 /24 注入时，第三段不同的同段地址必须拒"
        );
        assert_eq!(
            validate_callbacks("http://203.0.113.9:9/", &[], v4("203.0.113.9")),
            Err(SubReject::Precondition),
            "等于公网对端也不许外跳到公网"
        );
        let own = validate_callbacks(
            "http://10.1.200.7:49152/evt",
            &[nic("10.1.2.5", 24)],
            v4("10.1.200.7"),
        )
        .unwrap();
        assert_eq!(
            own[0].addr,
            "10.1.200.7:49152".parse().unwrap(),
            "第三方地址不同段时，控制点订阅自身地址仍必须能成"
        );
    }

    /// 判据：同段判定用网卡行的**真实前缀长度**折掩码，✗ 不得比「前三段相同」——
    ///   /25 网卡（链路上只有 .0–.127）必须拒掉第三段相同但不同段的 `.200`，收 `.100`；
    ///   /23 网卡必须收第三段与本行不同的同段地址。
    /// 依据：`network::peer_allowed` 的判据原文就是冲「比前三段」来的；固定 /24 在 /25–/32
    ///   段**宽于**真同段（SSRF 外跳），在 /23 一类宽段**窄于**真同段（误拒）。
    /// 可证伪：把掩码换成常量 24 ⇒ 第一条 `.200` 由拒转变放、第二条 `/23` 断言转红；
    ///   把 `prefix_len` 越界改成不判 ⇒ 末条转红（退化前缀会把整段算作同网段）。
    #[test]
    fn validate_callbacks_uses_the_real_prefix_not_an_octet_guess() {
        let narrow = [nic("192.168.1.5", 25)];
        assert_eq!(
            validate_callbacks("http://192.168.1.200:9/ev", &narrow, v4("192.168.9.9")),
            Err(SubReject::Precondition),
            "/25 链路里没有 .200，按 /24 近似会把它当成同段并真的外呼"
        );
        assert!(
            validate_callbacks("http://192.168.1.100:9/ev", &narrow, v4("192.168.9.9")).is_ok(),
            "/25 段内的 .100 必须放行"
        );
        let wide = [nic("192.168.8.20", 23)];
        assert!(
            validate_callbacks("http://192.168.9.99:9/ev", &wide, v4("10.0.0.1")).is_ok(),
            "/23 段里第三段与网卡行不同，仍属同段必须放行"
        );
        // 退化前缀（0 = 整段地址空间）与越界前缀必须运行期 fail-closed，✗ 不得只在 debug 断言。
        assert_eq!(
            validate_callbacks(
                "http://8.8.8.8:9/ev",
                &[nic("192.168.1.5", 0)],
                v4("192.168.9.9")
            ),
            Err(SubReject::Precondition),
            "公网地址任何时候都不该过私网半边"
        );
        assert_eq!(
            validate_callbacks(
                "http://192.168.9.9:9/ev",
                &[nic("10.1.2.5", 0)],
                v4("172.16.5.4")
            ),
            Err(SubReject::Precondition),
            "前缀长度 0 不得被折成「全表都算同网段」"
        );
    }

    /// 判据：与网卡行不同段的第三方地址必须拒；控制点把回调写成**自己**的地址永远能成
    ///   （对端腿不依赖网卡表，多网卡 / 经另一张网卡回来的控制点靠这条留住）。
    /// 可证伪：去掉对端腿 ⇒ 第一条转红；把「等于对端」当无条件放行 ⇒ 第二条转红。
    #[tokio::test(start_paused = true)]
    async fn subscribe_accepts_the_peer_own_address_beyond_the_prefix_rule() {
        let table = SubTable::with_interfaces(vec![nic("10.1.2.5", 24)]);
        let peer = v4("10.1.200.7");
        let own = table
            .handle_subscribe(
                ServiceKind::Avt,
                Some("<http://10.1.200.7:49152/evt>"),
                None,
                peer,
            )
            .await;
        assert!(own.is_ok(), "回调等于对端自身必须放行: {own:?}");
        assert_eq!(
            table
                .handle_subscribe(
                    ServiceKind::Avt,
                    Some("<http://10.9.9.9:1/evt>"),
                    None,
                    peer
                )
                .await,
            Err(SubReject::Precondition),
            "第三方地址仍必须同段"
        );
    }

    // ── 订阅表 ──

    /// 判据：SID 形态 = `uuid:` + 36 字符 v4 且每次订阅新生成；`TIMEOUT` 授予值封顶
    ///   `SUBSCRIPTION_MAX_TTL_SECS`，缺省 / `infinite` / 非法 / `Second-0` / 溢出串落默认，
    ///   合法值原样授予。
    /// 可证伪：去掉封顶 ⇒ `Second-99999` 转红；把缺省改成 0 ⇒ 其余档转红。
    #[tokio::test(start_paused = true)]
    async fn subscribe_grants_uuid_sid_and_capped_timeout() {
        let table = SubTable::new();
        let peer = v4("192.168.1.20");
        let cases = [
            (Some("Second-300"), 300u64),
            (Some("second-60"), 60),
            (Some("Second-99999"), limits::SUBSCRIPTION_MAX_TTL_SECS),
            (
                Some("Second-99999999999999999999"),
                limits::SUBSCRIPTION_MAX_TTL_SECS,
            ),
            (Some("infinite"), limits::SUBSCRIPTION_MAX_TTL_SECS),
            (Some("Second-abc"), limits::SUBSCRIPTION_MAX_TTL_SECS),
            (Some("Second-0"), limits::SUBSCRIPTION_MAX_TTL_SECS),
            (Some("+80"), limits::SUBSCRIPTION_MAX_TTL_SECS),
            (None, limits::SUBSCRIPTION_MAX_TTL_SECS),
        ];
        let mut sids: Vec<String> = Vec::new();
        let cb = peer_cb(peer);
        for (hdr, want) in cases {
            let ack = table
                .handle_subscribe(ServiceKind::Avt, Some(&cb), hdr, peer)
                .await
                .unwrap();
            assert_eq!(ack.timeout_secs, want, "TIMEOUT {hdr:?} 的授予值");
            assert!(ack.sid.starts_with("uuid:"), "SID 形态 {}", ack.sid);
            assert_eq!(ack.sid.chars().count(), 5 + 36, "SID 形态 {}", ack.sid);
            sids.push(ack.sid);
        }
        sids.dedup();
        assert_eq!(sids.len(), cases.len(), "SID 必须每次新生成");
    }

    /// 判据：条目数到 `MAX_SUBSCRIPTIONS` 后新订阅回 `TooMany`（httpd 映 503）。
    /// 可证伪：把容量判定删掉 ⇒ 越界那条转红。
    /// ⚠ 本条只钉「顺序填满」这一档；并发越界由下条 `max_subscriptions_hold_under_concurrent_subscribe`
    ///   守，两条不可合并（顺序用例对 check-then-insert 竞态天然失明）。
    #[tokio::test(start_paused = true)]
    async fn subscribe_stops_at_max_subscriptions() {
        let table = SubTable::new();
        let peer = v4("192.168.1.20");
        let cb = peer_cb(peer);
        for i in 0..limits::MAX_SUBSCRIPTIONS {
            assert!(
                table
                    .handle_subscribe(ServiceKind::Avt, Some(&cb), None, peer)
                    .await
                    .is_ok(),
                "第 {i} 条订阅应被受理"
            );
        }
        assert_eq!(table.len(), limits::MAX_SUBSCRIPTIONS);
        assert_eq!(
            table
                .handle_subscribe(ServiceKind::Avt, Some(&cb), None, peer)
                .await,
            Err(SubReject::TooMany),
            "满表后必须回 TooMany（503），控制点据此退避"
        );
    }

    /// 判据：`MAX_SUBSCRIPTIONS` 是**并发下**也成立的硬上界——容量判定与 `insert` 共用同一把锁的
    ///   同一个守卫，越界的那部分只能拿到 `TooMany`，条目数永不越线。
    /// 依据：`limits::MAX_SUBSCRIPTIONS` 的用途就是外呼扇出上界；本函数内部没有 `await` 点，`tokio::join!`
    ///   在同一任务里仍是顺序跑完，只有 `spawn` 到多线程 runtime 才真的并发进入临界区窗口。
    /// 可证伪：把容量判定挪回锁外（`self.len()` 单独取放锁）⇒ 竞态窗口重现，检查与插入之间的
    ///   并发请求会一起越过上限；`Barrier` 对齐起跑 + 20 轮 × 8 路把偶发压成必现。
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn max_subscriptions_hold_under_concurrent_subscribe() {
        let table = SubTable::new();
        let peer = v4("192.168.1.20");
        let cb = peer_cb(peer);
        const RACE: usize = 8;
        for round in 0..20 {
            // 预填到上限前一格：这一格的余量就是竞态窗口能吃下的越界幅度。
            let mut sids: Vec<String> = Vec::new();
            for _ in 0..limits::MAX_SUBSCRIPTIONS - 1 {
                sids.push(
                    table
                        .handle_subscribe(ServiceKind::Avt, Some(&cb), None, peer)
                        .await
                        .unwrap()
                        .sid,
                );
            }
            let gate = Arc::new(tokio::sync::Barrier::new(RACE));
            let mut handles = Vec::with_capacity(RACE);
            for _ in 0..RACE {
                let table = Arc::clone(&table);
                let gate = Arc::clone(&gate);
                let cb = cb.clone();
                handles.push(tokio::spawn(async move {
                    gate.wait().await;
                    table
                        .handle_subscribe(ServiceKind::Avt, Some(&cb), None, peer)
                        .await
                }));
            }
            let mut granted = 0usize;
            for handle in handles {
                match handle.await.unwrap() {
                    Ok(ack) => {
                        granted += 1;
                        sids.push(ack.sid);
                    }
                    Err(SubReject::TooMany) => {}
                    Err(other) => panic!("满表边界只允许 TooMany，实得 {other:?}"),
                }
            }
            assert!(
                granted >= 1,
                "表里还有一格余量时必须至少受理一条: 第 {round} 轮 {granted}"
            );
            assert!(
                table.len() <= limits::MAX_SUBSCRIPTIONS,
                "第 {round} 轮后条目数 {} 越过上限 {}（容量判定与插入不再同一守卫）",
                table.len(),
                limits::MAX_SUBSCRIPTIONS
            );
            for sid in &sids {
                assert_eq!(table.handle_unsubscribe(sid, peer), Ok(()));
            }
            assert_eq!(table.len(), 0, "轮间必须清空，否则下一轮测不到边界");
        }
    }

    /// 判据：过期条目在下一次取数时被懒清理且不再产出载荷；清理后 `RENEW` 落到 `NotFound`。
    /// 可证伪：把过期分支去掉 ⇒ 条目数与载荷数两条断言都转红（虚拟时钟拨到 TTL 之后）。
    #[tokio::test(start_paused = true)]
    async fn expired_subscriptions_are_swept_by_take_jobs() {
        let table = SubTable::with_interfaces(loopback_ifaces());
        let ack = table
            .handle_subscribe(
                ServiceKind::Avt,
                Some("<http://127.0.0.1:9/ev>"),
                Some("Second-10"),
                v4("127.0.0.1"),
            )
            .await
            .unwrap();
        let now = Instant::now();
        assert_eq!(
            table.take_jobs(now + Duration::from_secs(11), 0).len(),
            0,
            "过期条目不得再产出载荷"
        );
        assert_eq!(table.len(), 0, "过期条目必须被懒清理");
        assert_eq!(
            table.handle_renew(&ack.sid, v4("127.0.0.1")).await,
            Err(SubReject::NotFound),
            "过期后 RENEW 找不到条目"
        );
    }

    /// 判据：全量首推只在 `FIRST_PUSH_DELAY_MS` 到点后产出，且只产出一次（首推与差量互不重叠）；
    ///   没有外呼目标的条目到点后只清标记、绝不产出载荷。
    /// 可证伪：首推延迟写成 0 或写成更大值 ⇒ 延迟区间断言转红；未到点就产出 ⇒ 「未到点」那条转红；
    ///   到点后不清标记 ⇒ 「只发一次」转红；把「无外呼目标」当可推 ⇒ 产出条数转红。
    #[tokio::test(start_paused = true)]
    async fn first_push_fires_once_after_the_delay() {
        let table = SubTable::with_interfaces(loopback_ifaces());
        let peer = v4("127.0.0.1");
        let before = Instant::now();
        let sid = table
            .handle_subscribe(
                ServiceKind::Avt,
                Some("<http://127.0.0.1:9/ev>"),
                None,
                peer,
            )
            .await
            .unwrap()
            .sid;
        // 到点时刻直接读表里的标记，✗ 不按 `before + 常量` 推算：暂停时钟下每个 await 都可能
        //   让虚拟时钟跳一格，推算值会把「恰好在到点前一格」这条边界判据变成碰运气。
        let due = lock_unpoisoned(&table.subs)
            .get(&sid)
            .and_then(|entry| entry.first_push_at)
            .expect("带回调的订阅必须留首推标记");
        // ✓ 空回调条目**从表内直插**：缺 `CALLBACK` 头的订阅已被 `handle_subscribe` 判成 412，
        //   生产建不出这种条目，本条钉的是 `take_jobs` 的结构兜底支（判据见那里）。
        // 依据：与 `sid` 共用同一个到点时刻，才能同时覆盖「首推到点」与「差量到点」两条走到
        //   该支的路径；✗ 不得改回用无回调订阅造这条。
        let blank = "uuid:blank-target-entry".to_string();
        lock_unpoisoned(&table.subs).insert(
            blank.clone(),
            Entry {
                svc: ServiceKind::Rc,
                callbacks: Vec::new(),
                subscriber: peer,
                expires: due + Duration::from_secs(600),
                ttl_secs: 600,
                seq: 0,
                synced: 0,
                first_push_at: Some(due),
                in_flight: false,
                notify_fails: 0,
                last_position_push: None,
                last_sent: None,
            },
        );
        assert!(
            due >= before + Duration::from_millis(FIRST_PUSH_DELAY_MS)
                && due <= before + Duration::from_millis(FIRST_PUSH_DELAY_MS + 5),
            "首推必须推迟 {FIRST_PUSH_DELAY_MS}ms（暂停时钟的 await 步进 ≤5ms），实测 {:?}",
            due - before
        );
        // 状态水位已经在动（7 > 条目初值 0）：未到点时差量同样必须压住。
        assert!(
            table
                .take_jobs(due - Duration::from_millis(1), 7)
                .is_empty(),
            "首推未到点前差量也不许抢跑（回调端点还没起来）"
        );
        let jobs = table.take_jobs(due, 7);
        assert_eq!(jobs.len(), 1, "到点只产出带回调的那条");
        assert_eq!(jobs[0].sid, sid);
        assert_eq!(jobs[0].seq, 0, "GENA 首条 SEQ 从 0 起");
        assert_eq!(jobs[0].sync_to, 7, "载荷必须带走本次要对齐的水位");
        table.finish_job(&jobs[0], None);
        assert!(
            table.take_jobs(due + Duration::from_secs(60), 7).is_empty(),
            "首推只发一次且水位已对齐；{blank} 没有外呼目标，永远不外呼"
        );
        assert_eq!(table.len(), 2, "首推标记清掉不等于订阅失效");
    }

    /// 判据：位置腿按 `POSITION_INTERVAL_MS` 间隔产出、只带 `RelTime`/`AbsTime` 事件名；
    ///   首推未完成不取、在途不抢、收尾不动状态水位（随后的状态差量仍要排上）。
    /// 可证伪：把首推闸门删掉 ⇒ 第一条转红；间隔判定写成总通过 ⇒ 第二条转红；
    ///   收尾误对齐水位 ⇒ 末段差量断言转红。
    #[tokio::test(start_paused = true)]
    async fn position_ticks_gate_on_first_push_interval_and_watermark() {
        let table = SubTable::with_interfaces(loopback_ifaces());
        let renderer = Renderer::new(Arc::new(MpvClient::stubbed()));
        let sid = table
            .handle_subscribe(
                ServiceKind::Avt,
                Some(&peer_cb(v4("127.0.0.1"))),
                None,
                v4("127.0.0.1"),
            )
            .await
            .unwrap()
            .sid;
        let t0 = Instant::now();
        // 首推标记在场：位置腿一条都不取。
        assert!(table
            .take_position_jobs(t0 + Duration::from_secs(5))
            .is_empty());
        // 完成首推：取 job → 走成功收尾。
        let first = table.take_jobs(t0 + Duration::from_millis(200), renderer.seq());
        assert_eq!(first.len(), 1);
        table.finish_job(&first[0], None);
        // 位置载荷：事件名与状态变量名不同形（规格事件列名）。
        let due = table.take_position_jobs(t0 + Duration::from_secs(1));
        assert_eq!(due.len(), 1);
        table.finish_job(&due[0], None);
        let body = build_event_body(ServiceKind::Avt, &position_props(&renderer));
        assert!(
            body.contains("&lt;RelTime val=") && body.contains("&lt;AbsTime val="),
            "{body}"
        );
        assert!(
            !body.contains("TransportState") && !body.contains("Volume"),
            "位置载荷不得夹带状态面"
        );
        // 间隔未满一拍（先收尾排除在途掩盖）：400ms 在容差带之下，不取。
        assert!(table
            .take_position_jobs(t0 + Duration::from_millis(1400))
            .is_empty());
        // 容差带生效：800ms（= 1000 − 半拍 250 之上）必须取到，✗ 不得等满整 1000ms
        //（tick 相位下等满会呈 1.0/1.5s 交替，RelTime 成对跳秒）。
        let tol = table.take_position_jobs(t0 + Duration::from_millis(1800));
        assert_eq!(tol.len(), 1, "半拍容差未生效");
        table.finish_job(&tol[0], None);
        // 收尾不动水位：制造状态变化，差量腿必须照常排上。
        renderer
            .set_uri("http://192.168.1.9:8000/b.mp3", "")
            .await
            .unwrap();
        let diff = table.take_jobs(t0 + Duration::from_secs(3), renderer.seq());
        assert_eq!(
            diff.iter().filter(|j| j.sid == sid).count(),
            1,
            "位置事件 ✗ 不得吞状态差量"
        );
        assert!(
            !diff[0].position && !diff[0].first,
            "这一条必须是差量而非首推/位置"
        );
    }

    /// 判据：`RENEW` 把过期时刻按**订阅时授予的**秒数从续订那一刻复位（不是上限、不是原到期时刻），
    ///   未知 SID 回 `NotFound`。
    /// 可证伪：复位时长写成上限 ⇒ `t0+51s` 那条转红；根本不复位 ⇒ `t0+31s` 那条转红
    ///   （不续订时它在 `t0+30s` 就该被扫掉）；写成 `ttl_secs` 之外的常量 ⇒ 授予值断言转红。
    #[tokio::test(start_paused = true)]
    async fn renew_resets_the_granted_ttl() {
        let table = SubTable::new();
        let peer = v4("192.168.1.20");
        let cb = peer_cb(peer);
        let ack = table
            .handle_subscribe(ServiceKind::Rc, Some(&cb), Some("Second-30"), peer)
            .await
            .unwrap();
        let t0 = Instant::now();
        assert_eq!(
            table
                .handle_renew(&ack.sid, peer)
                .await
                .unwrap()
                .timeout_secs,
            30,
            "RENEW 的授予值必须仍是订阅时的 30 秒，✗ 不得报上限"
        );
        // 拨表到 20s 再续一次：过期时刻应变成 t0+50s。
        tokio::time::advance(Duration::from_secs(20)).await;
        assert_eq!(
            table
                .handle_renew(&ack.sid, peer)
                .await
                .unwrap()
                .timeout_secs,
            30,
            "续订不改变授予时长，只把过期点前移"
        );
        table.take_jobs(t0 + Duration::from_secs(31), 0);
        assert_eq!(table.len(), 1, "已续期，31s 时不应被扫掉");
        table.take_jobs(t0 + Duration::from_secs(49), 0);
        assert_eq!(table.len(), 1, "49s 时仍在授予的 TTL 内");
        table.take_jobs(t0 + Duration::from_secs(51), 0);
        assert_eq!(table.len(), 0, "续期只多一段授予时长，不是永久挂账");
        assert_eq!(
            table.handle_renew("uuid:none", peer).await,
            Err(SubReject::NotFound),
            "未知 SID 必须 NotFound"
        );
    }

    /// 判据：票面只认出票时的来源——换主机的 `RENEW` / `UNSUBSCRIBE` 一律 `NotFound`，
    ///   且**条目必须留在表里**（拒的那条腿不许顺手摘走真持有者的订阅）；同来源两条腿照旧成立。
    /// 依据：`SID` 会进日志与界面回显，局域网内可读；不绑来源等于任何能连到本机的宿主都能
    ///   续别人的订阅或提前掐掉它，症状是控制点侧「事件偶尔不再推」而设备侧看不出异常。
    /// 可证伪：把两条腿的 `entry.subscriber == peer` 判据删掉 ⇒ 前两条落 `Ok` 转红；
    ///   把退订的「不符即拒」改成「不符也 remove」⇒ 第三条（真来源仍能退订）转红。
    #[tokio::test(start_paused = true)]
    async fn renew_and_unsubscribe_bind_the_sid_to_its_subscriber() {
        let table = SubTable::new();
        let owner = v4("192.168.1.20");
        let ack = table
            .handle_subscribe(ServiceKind::Rc, Some(&peer_cb(owner)), None, owner)
            .await
            .unwrap();
        let thief = v4("192.168.1.21");
        assert_eq!(
            table.handle_renew(&ack.sid, thief).await,
            Err(SubReject::NotFound),
            "换主机的续订必须按「票不在表内」同档拒掉"
        );
        assert_eq!(
            table.handle_unsubscribe(&ack.sid, thief),
            Err(SubReject::NotFound),
            "换主机的退订不得生效"
        );
        assert_eq!(table.len(), 1, "被拒的退订不许把真条目摘走");
        assert_eq!(
            table.handle_unsubscribe(&ack.sid, owner),
            Ok(()),
            "真来源的退订必须照常生效"
        );
        assert_eq!(table.len(), 0);
    }

    /// 判据：日志摘要 `sid_hint` 恒定不超过 8 个字符、剥掉 `uuid:` 常量前缀（大小写不敏感）、
    ///   短于 8 字符与非法 UTF-8 边界都不许 panic；出票用的全串不受影响。
    /// 可证伪：把截断改成按字节切片 ⇒ 多字节那条转红或 panic；去掉前缀剥离 ⇒ 首条转红。
    #[test]
    fn sid_hint_truncates_without_splitting_a_character() {
        assert_eq!(sid_hint("uuid:12345678-9abc-4def"), "12345678");
        assert_eq!(sid_hint("UUID:abcdef0123"), "abcdef01");
        assert_eq!(sid_hint("短票"), "短票", "不足 8 字符时原样返回");
        assert_eq!(sid_hint("Uuid:1234567890"), "12345678");
        assert_eq!(sid_hint("ééééééééé"), "éééééééé");
        assert!(sid_hint(&format!("uuid:{}", "x".repeat(40))).len() <= 8);
    }

    /// 判据：差量推送只在渲染器水位前进的那一拍产出；CM 永不进差量；在途条目不被重复取走，
    ///   收尾后序号严格 +1 且水位写回；退订之后彻底静默，未知 SID 回 `NotFound`。
    /// 可证伪：去掉 `in_flight` 闸门 ⇒ 「不重复取」转红；去掉 CM 排除 ⇒ 差量条数转红；
    ///   `finish_job` 不递增 ⇒ 序号断言转红；收尾不写回水位 ⇒ 「同一水位不重推」转红；
    ///   改成一拍一拍的布尔比较（不比水位）⇒ 「在途期间前进的水位要补推」那条转红。
    #[tokio::test(start_paused = true)]
    async fn diff_pushes_gate_on_seq_change_and_service_kind() {
        let table = SubTable::with_interfaces(loopback_ifaces());
        let peer = v4("127.0.0.1");
        let avt = table
            .handle_subscribe(ServiceKind::Avt, Some("<http://127.0.0.1:9/a>"), None, peer)
            .await
            .unwrap()
            .sid;
        let cm = table
            .handle_subscribe(ServiceKind::Cm, Some("<http://127.0.0.1:9/c>"), None, peer)
            .await
            .unwrap()
            .sid;
        let now = Instant::now();
        let due = now + Duration::from_millis(FIRST_PUSH_DELAY_MS + 1);
        // 条目建时水位从 0 起，取 3 表示「订阅之前已经变过三次」。
        let jobs = table.take_jobs(due, 3);
        assert_eq!(jobs.len(), 2, "两条订阅的首推都要产出");
        assert!(
            jobs.iter().any(|j| j.svc == ServiceKind::Cm),
            "CM 首推必须发一次"
        );
        for job in &jobs {
            table.finish_job(job, None);
        }
        assert!(
            table.take_jobs(due + Duration::from_secs(1), 3).is_empty(),
            "水位没动不得推差量"
        );
        let changed = table.take_jobs(due + Duration::from_millis(1500), 5);
        assert_eq!(changed.len(), 1, "状态变化时只有 avt 推，cm 永不主动推");
        assert_eq!(changed[0].svc, ServiceKind::Avt);
        assert_eq!(changed[0].seq, 1, "首推送 SEQ 0，之后从 1 起");
        assert_eq!(changed[0].sync_to, 5, "载荷带走本次要同步到的水位");
        // 在途期间水位又前进了一格：这一拍取不到，但收尾后必须补上，✗ 不得当成已同步。
        assert!(
            table
                .take_jobs(due + Duration::from_millis(2000), 9)
                .is_empty(),
            "上一条未收尾时不重复取，否则同一 SEQ 会撞车"
        );
        table.finish_job(&changed[0], None);
        let next = table.take_jobs(due + Duration::from_millis(2500), 9);
        assert_eq!(next.len(), 1, "在途期间前进的水位不得被吞掉");
        assert_eq!(next[0].seq, 2, "收尾后序号必须严格递增");
        table.finish_job(&next[0], None);
        assert!(
            table
                .take_jobs(due + Duration::from_millis(2600), 9)
                .is_empty(),
            "已对齐到 9，同一水位不得重推"
        );

        assert_eq!(table.handle_unsubscribe(&avt, peer), Ok(()));
        assert_eq!(
            table.handle_unsubscribe(&avt, peer),
            Err(SubReject::NotFound),
            "重复退订必须 NotFound"
        );
        let after = table.take_jobs(due + Duration::from_millis(3000), 12);
        assert!(
            after.iter().all(|j| j.sid != avt),
            "退订后不再向该 SID 外呼"
        );
        assert_eq!(table.len(), 1, "只剩 cm 一条订阅");
        assert_eq!(
            table.handle_renew(&cm, peer).await.unwrap().timeout_secs,
            limits::SUBSCRIPTION_MAX_TTL_SECS
        );
    }

    /// 判据：换网卡后旧网段的**新**回调立即失效（整表覆盖，✗ 增量合并），被拒的订阅不留条目；
    ///   已受理的条目不主动拆——靠外呼失败自愈，网卡抖动时不把控制点的订阅一锅清掉。
    /// 可证伪：把 `set_interfaces` 写成追加 ⇒ 第二条断言转红；写成「换网卡即清表」⇒ 条数断言转红。
    #[tokio::test(start_paused = true)]
    async fn set_interfaces_replaces_the_table() {
        let table = SubTable::with_interfaces(lan_ifaces());
        let peer = v4("10.0.0.7");
        assert!(table
            .handle_subscribe(
                ServiceKind::Avt,
                Some("<http://192.168.1.40:9/ev>"),
                None,
                peer
            )
            .await
            .is_ok());
        table.set_interfaces(vec![nic("10.0.0.5", 24)]);
        assert_eq!(
            table
                .handle_subscribe(
                    ServiceKind::Avt,
                    Some("<http://192.168.1.40:9/ev>"),
                    None,
                    peer
                )
                .await,
            Err(SubReject::Precondition),
            "旧网段的回调必须随换网卡一起失效"
        );
        assert_eq!(
            table.len(),
            1,
            "被拒的订阅不得留下条目，已受理的那条不得被顺手拆掉"
        );
    }

    /// 判据：网卡表为空（装配层还没喂网卡）时 fail-closed——第三方回调一律被拒，只有
    ///   「回调等于对端自身」这一条不依赖网卡表；不带 `CALLBACK` 头同样被拒，空表不是放行档。
    /// 可证伪：把空表当「不校验」⇒ 第一条转红；把缺头档改回受理 ⇒ 末条转红。
    #[tokio::test(start_paused = true)]
    async fn empty_interface_table_fails_closed() {
        let table = SubTable::new();
        assert_eq!(
            table
                .handle_subscribe(
                    ServiceKind::Avt,
                    Some("<http://192.168.1.40:9/ev>"),
                    None,
                    v4("192.168.1.20")
                )
                .await,
            Err(SubReject::Precondition),
            "网卡表为空时第三方回调不得受理"
        );
        assert_eq!(table.len(), 0, "被拒的订阅不得留下条目");
        let own = table
            .handle_subscribe(
                ServiceKind::Avt,
                Some("<http://192.168.1.20:9/ev>"),
                None,
                v4("192.168.1.20"),
            )
            .await;
        assert!(own.is_ok(), "对端自身地址不依赖网卡表: {own:?}");
        assert_eq!(
            table
                .handle_subscribe(ServiceKind::Avt, None, None, v4("192.168.1.20"))
                .await,
            Err(SubReject::Precondition),
            "缺 CALLBACK 头在空表下同样是拒绝，✗ 不得占位"
        );
    }

    // ── 事件体 ──

    /// 判据：事件体逐字对齐蓝本帧——AVT / RCS 走 `LastChange` 双重转义、RCS 带
    ///   `channel="Master"`、CM 平铺属性且空值出成 `<X></X>`；声明行后恰一个 `\n`，其余无换行。
    /// 可证伪：内层命名空间少写尾斜杠、丢掉 `channel`、少一层转义 ⇒ 三条快照各自转红。
    #[test]
    fn event_body_snapshots_match_the_blueprint_frames() {
        let avt = build_event_body(
            ServiceKind::Avt,
            &[
                ("TransportState", "PLAYING".to_string()),
                (
                    "CurrentTrackMetaData",
                    "<dc:title>A & B</dc:title>".to_string(),
                ),
            ],
        );
        assert_eq!(
            avt,
            concat!(
                "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n",
                "<e:propertyset xmlns:e=\"urn:schemas-upnp-org:event-1-0\">",
                "<e:property><LastChange>",
                "&lt;Event xmlns=&quot;urn:schemas-upnp-org:metadata-1-0/AVT/&quot;&gt;",
                "&lt;InstanceID val=&quot;0&quot;&gt;",
                "&lt;TransportState val=&quot;PLAYING&quot;/&gt;",
                "&lt;CurrentTrackMetaData val=&quot;&amp;lt;dc:title&amp;gt;A &amp;amp; B&amp;lt;/dc:title&amp;gt;&quot;/&gt;",
                "&lt;/InstanceID&gt;&lt;/Event&gt;",
                "</LastChange></e:property></e:propertyset>"
            )
        );

        let rc = build_event_body(
            ServiceKind::Rc,
            &[("Volume", "42".to_string()), ("Mute", "0".to_string())],
        );
        assert_eq!(
            rc,
            concat!(
                "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n",
                "<e:propertyset xmlns:e=\"urn:schemas-upnp-org:event-1-0\">",
                "<e:property><LastChange>",
                "&lt;Event xmlns=&quot;urn:schemas-upnp-org:metadata-1-0/RCS/&quot;&gt;",
                "&lt;InstanceID val=&quot;0&quot;&gt;",
                "&lt;Volume channel=&quot;Master&quot; val=&quot;42&quot;/&gt;",
                "&lt;Mute channel=&quot;Master&quot; val=&quot;0&quot;/&gt;",
                "&lt;/InstanceID&gt;&lt;/Event&gt;",
                "</LastChange></e:property></e:propertyset>"
            )
        );

        let cm = build_event_body(
            ServiceKind::Cm,
            &[
                ("SourceProtocolInfo", String::new()),
                ("CurrentConnectionIDs", "0".to_string()),
            ],
        );
        assert_eq!(
            cm,
            concat!(
                "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n",
                "<e:propertyset xmlns:e=\"urn:schemas-upnp-org:event-1-0\">",
                "<e:property><SourceProtocolInfo></SourceProtocolInfo></e:property>",
                "<e:property><CurrentConnectionIDs>0</CurrentConnectionIDs></e:property>",
                "</e:propertyset>"
            )
        );
        // 状态机未接线（属性全缺席）也必须是合法信封，✗ 不得 panic 或产出空串。
        assert_eq!(
            build_event_body(ServiceKind::Avt, &[]),
            format!(
                "{XML_DECL}<e:propertyset xmlns:e=\"{EVENT_NS}\"><e:property><LastChange>\
                 &lt;Event xmlns=&quot;{AVT_META_NS}&quot;&gt;&lt;InstanceID val=&quot;0&quot;\
                 &gt;&lt;/InstanceID&gt;&lt;/Event&gt;</LastChange></e:property></e:propertyset>"
            )
        );
    }

    /// 判据：`CONTENT-LENGTH` 是 UTF-8 字节数；请求行是 origin-form 路径；GENA 头一套齐全。
    /// 可证伪：改成 `body.chars().count()` ⇒ 长度断言转红；把路径写成 `*` ⇒ 首行断言转红。
    #[test]
    fn notify_frame_carries_gena_headers_and_byte_length() {
        let cb = Callback {
            addr: "192.168.1.40:8080".parse().unwrap(),
            path: "/ev".to_string(),
        };
        let body = "<e>播</e>";
        let frame = notify_frame(&cb, "uuid:x", 3, body);
        assert!(frame.starts_with("NOTIFY /ev HTTP/1.1\r\n"), "{frame}");
        assert!(frame.contains(&format!("CONTENT-LENGTH: {}\r\n", body.len())));
        assert!(frame.contains("HOST: 192.168.1.40:8080\r\n"));
        assert!(frame.contains("NT: upnp:event\r\n"));
        assert!(frame.contains("NTS: upnp:propchange\r\n"));
        assert!(frame.contains("SID: uuid:x\r\n"));
        assert!(frame.contains("SEQ: 3\r\n"));
        assert!(frame.contains("CONTENT-TYPE: text/xml; charset=\"utf-8\"\r\n"));
        assert!(frame.ends_with(&format!("\r\n\r\n{body}")));
    }

    // ── 推送与循环（假 TCP 端点） ──

    /// 假回调端点：接受一条连接、按 `CONTENT-LENGTH` 读完整帧、按需回响应。
    struct FakeEndpoint {
        listener: tokio::net::TcpListener,
        port: u16,
    }

    impl FakeEndpoint {
        async fn bind() -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            Self { listener, port }
        }

        /// 在指定端口重新监听（钉「失败→恢复」两态切换；端口来自刚 drop 的探针句柄）。
        async fn on_port(port: u16) -> Self {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
                .await
                .unwrap();
            Self { listener, port }
        }

        fn callback(&self, path: &str) -> Callback {
            Callback {
                addr: format!("127.0.0.1:{}", self.port).parse().unwrap(),
                path: path.to_string(),
            }
        }

        /// 收一帧；`reply` 为空串时不回任何字节直接关连接。
        /// ✓ 按 `CONTENT-LENGTH` 把正文读满：只读一段会让「正文是否发全」变成运气判断。
        async fn recv_one(&self, reply: &str) -> String {
            let (mut sock, _) = self.listener.accept().await.unwrap();
            let mut got = String::new();
            let mut buf = [0u8; 1024];
            loop {
                let n = sock.read(&mut buf).await.unwrap();
                if n == 0 {
                    break;
                }
                got.push_str(&String::from_utf8_lossy(&buf[..n]));
                let head_end = match got.find("\r\n\r\n") {
                    Some(i) => i,
                    None => continue,
                };
                let len: usize = got[..head_end]
                    .lines()
                    .find(|l| l.to_ascii_uppercase().starts_with("CONTENT-LENGTH:"))
                    .and_then(|l| l.split_once(':').map(|(_, v)| v.trim()))
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                if got.len() >= head_end + 4 + len {
                    break;
                }
            }
            if !reply.is_empty() {
                let _ = sock.write_all(reply.as_bytes()).await;
            }
            got
        }
    }

    /// 判据：NOTIFY 真落到回调端点，请求行的路径与端口来自回调 URL，头部齐全，正文整段发完；
    ///   对端回 200 时判成功。
    /// 可证伪：删掉 SEQ 行 ⇒ 头部断言转红；把请求行写成 `NOTIFY *` ⇒ 首行断言转红。
    #[tokio::test]
    async fn send_notify_delivers_a_full_gena_frame() {
        let ep = FakeEndpoint::bind().await;
        let cb = ep.callback("/notification/Renderer");
        let body = "<e:propertyset/>";
        let (frame, result) = tokio::join!(
            ep.recv_one("HTTP/1.1 200 OK\r\nCONTENT-LENGTH: 0\r\n\r\n"),
            send_notify(&cb, "uuid:abc", 7, body)
        );
        assert_eq!(result, Ok(()));
        assert!(
            frame.starts_with("NOTIFY /notification/Renderer HTTP/1.1\r\n"),
            "{frame}"
        );
        assert!(frame.contains("SID: uuid:abc\r\n"));
        assert!(frame.contains("SEQ: 7\r\n"));
        assert!(frame.ends_with(body), "正文必须整段发完");
    }

    /// 判据：明确回非 2xx = 失败（调用侧据此撤订阅）；对端收完就关、不回状态行 = **不判**失败。
    /// 可证伪：把 2xx 区间判定去掉 ⇒ 第一条转红；把「无状态行」也判失败 ⇒ 第二条转红。
    #[tokio::test]
    async fn send_notify_classifies_response_shapes() {
        let ep = FakeEndpoint::bind().await;
        let cb = ep.callback("/");
        let (_, result) = tokio::join!(
            ep.recv_one("HTTP/1.1 500 Internal Server Error\r\n\r\n"),
            send_notify(&cb, "uuid:x", 0, "b")
        );
        assert!(result.is_err(), "非 2xx 必须判失败: {result:?}");

        let silent = FakeEndpoint::bind().await;
        let silent_cb = silent.callback("/");
        let (_, result2) = tokio::join!(
            silent.recv_one(""),
            send_notify(&silent_cb, "uuid:x", 0, "b")
        );
        assert_eq!(result2, Ok(()), "对端未回状态行按已送达处理");
    }

    /// 判据：连不上（端口无人监听）即失败，且原因串指明失败环节。
    /// 可证伪：把 connect 错误吞成 `Ok(())` ⇒ 转红。
    #[tokio::test]
    async fn send_notify_fails_fast_on_unreachable_callback() {
        let dead = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = dead.local_addr().unwrap().port();
        drop(dead);
        let cb = Callback {
            addr: format!("127.0.0.1:{port}").parse().unwrap(),
            path: "/".to_string(),
        };
        let err = send_notify(&cb, "uuid:x", 0, "b").await.unwrap_err();
        assert!(err.contains("连接"), "错误串应指明失败环节: {err}");
    }

    /// 判据：单次推送失败 ✗ 不撤订（水位不动、下拍重推）；连续到上限才撤，撤后 `RENEW` 落
    ///   `NotFound`；中途一次成功必须清零失败账。
    /// 可证伪：把 `fail_job` 改回「失败即 drop」⇒ 中途条目数断言转红；失败后不解除在途 ⇒
    ///   后续轮 `take_jobs` 取不到 job、轮首断言转红；成功臂不清 `notify_fails` ⇒ 末段
    ///   第五次前就凑不满、撤订断言转红。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn push_failures_tolerate_until_the_cap() {
        let dead = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = dead.local_addr().unwrap().port();
        drop(dead);
        let table = SubTable::with_interfaces(loopback_ifaces());
        let sid = table
            .handle_subscribe(
                ServiceKind::Avt,
                Some(&format!("<http://127.0.0.1:{port}/ev>")),
                None,
                v4("127.0.0.1"),
            )
            .await
            .unwrap()
            .sid;
        let renderer = Renderer::new(Arc::new(MpvClient::stubbed()));

        // 一轮「取 job → 派发 → 等在途解除」。
        async fn round(table: &Arc<SubTable>, renderer: &Arc<Renderer>) {
            let seq = renderer.seq();
            let jobs = table.take_jobs(Instant::now() + Duration::from_millis(200), seq);
            assert_eq!(jobs.len(), 1, "水位落后必须取到重推 job");
            let sid = jobs[0].sid.clone();
            for job in jobs {
                dispatch_job(Arc::clone(table), job, Arc::clone(renderer));
            }
            for _ in 0..400 {
                let idle = lock_unpoisoned(&table.subs)
                    .get(&sid)
                    .is_some_and(|e| !e.in_flight);
                if idle {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }

        // 首推失败一轮：条目保留、在途已解、失败账 +1、首推标记保留。
        round(&table, &renderer).await;
        {
            let guard = lock_unpoisoned(&table.subs);
            let e = guard.get(&sid).expect("单次失败后条目必须保留");
            assert!(!e.in_flight, "失败腿 ✗ 不得留挂在途");
            assert_eq!(e.notify_fails, 1);
            assert_eq!(e.synced, 0, "失败轮 ✗ 不得对齐水位");
            assert!(
                e.first_push_at.is_some(),
                "首推失败标记必须保留（静默期也要能重试）"
            );
        }
        // 第 2 轮：状态一动不动，首推重试腿仍要产出 job（round 内的取数断言即钉此）。
        round(&table, &renderer).await;
        // 第 3~4 轮失败：仍宽限。
        for k in 3..=4 {
            renderer.on_mpv_event(MpvEvent::Pause(k % 2 == 0));
            round(&table, &renderer).await;
            assert_eq!(
                lock_unpoisoned(&table.subs).get(&sid).unwrap().notify_fails,
                k
            );
        }
        // 中途成功：同端口恢复监听 → 一轮 200 → 失败账清零、水位对齐、SEQ 前移。
        let alive = FakeEndpoint::on_port(port).await;
        let (frame, ()) = tokio::join!(
            alive.recv_one("HTTP/1.1 200 OK\r\nCONTENT-LENGTH: 0\r\n\r\n"),
            {
                let t = Arc::clone(&table);
                let r = Arc::clone(&renderer);
                async move {
                    r.on_mpv_event(MpvEvent::Pause(false));
                    let jobs = t.take_jobs(Instant::now() + Duration::from_millis(200), r.seq());
                    for job in jobs {
                        dispatch_job(Arc::clone(&t), job, Arc::clone(&r));
                    }
                }
            }
        );
        drop(frame);
        for _ in 0..400 {
            let ok = lock_unpoisoned(&table.subs)
                .get(&sid)
                .is_some_and(|e| !e.in_flight && e.notify_fails == 0 && e.seq == 1);
            if ok {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            lock_unpoisoned(&table.subs)
                .get(&sid)
                .map(|e| e.notify_fails),
            Some(0),
            "成功后必须清零失败账"
        );
        // 成功清零后连打 5 轮失败 ⇒ 恰在第五次上限撤订。
        // 每轮必须有「相对基线」的真差异（差量判定后同值往返会被跳过）——用时长递增驱动。
        drop(alive);
        for k in 0..MAX_NOTIFY_FAILURES {
            renderer.on_mpv_event(MpvEvent::Duration(Some(60.0 + k as f64)));
            round(&table, &renderer).await;
        }
        assert_eq!(table.len(), 0, "连续到上限应撤订");
        assert_eq!(
            table.handle_renew(&sid, v4("127.0.0.1")).await,
            Err(SubReject::NotFound)
        );
    }

    /// 判据：循环真按节拍把首推送到回调端点（头部带本条订阅的 SID 与 SEQ 0），
    ///   `stop` 置位后立刻收尾，收尾本身不撤订阅。
    /// 可证伪：把 `dispatch_job` 从循环里摘掉 ⇒ 收不到帧；把 `stop` 分支摘掉 ⇒ 收尾超时转红；
    ///   把首推载荷换成固定串 ⇒ 现值那条断言转红。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn event_loop_pushes_first_event_and_stops_on_flag() {
        let ep = FakeEndpoint::bind().await;
        let table = SubTable::with_interfaces(loopback_ifaces());
        let hdr = format!("<http://127.0.0.1:{}/ev>", ep.port);
        let sid = table
            .handle_subscribe(ServiceKind::Avt, Some(&hdr), None, v4("127.0.0.1"))
            .await
            .unwrap()
            .sid;
        let renderer = Renderer::new(Arc::new(MpvClient::stubbed()));
        // 现值证据：先装载一条曲目，首推帧里必须带**同一个** URI —— 写死模板占位的实现不会红。
        renderer
            .set_uri("http://192.168.1.9:8000/a.mp3", "<dc:title>A</dc:title>")
            .await
            .expect("桩体接装载");
        let (tx, rx) = watch::channel(false);
        // 重播请求腿：本用例只验 GENA 推送与收尾，接收端挂在循环尾之前不消费即可。
        let (status_tx, _status_rx) = mpsc::channel::<Action>(1);
        let handle = tokio::spawn({
            let table = Arc::clone(&table);
            let renderer = Arc::clone(&renderer);
            async move { run_event_loop(table, renderer, rx, status_tx).await }
        });
        let frame = tokio::time::timeout(
            Duration::from_secs(5),
            ep.recv_one("HTTP/1.1 200 OK\r\n\r\n"),
        )
        .await
        .expect("节拍内应收到首推 NOTIFY");
        assert!(frame.contains(&format!("SID: {sid}\r\n")), "{frame}");
        assert!(frame.contains("SEQ: 0\r\n"));
        assert!(
            frame.contains("AVTransportURI val=&quot;http://192.168.1.9:8000/a.mp3&quot;"),
            "首推帧必须带状态机现值: {frame}"
        );

        tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("stop 置位后循环必须收尾")
            .unwrap();
        assert_eq!(table.len(), 1, "收尾不撤订阅（拆表由关停腿负责）");
    }

    /// 判据：状态事件只带「相对上次成功发出」的变化项；无差异轮次**一个包都不发**、
    ///   不占 `SEQ`（真机切歌弹「音量为100」通知的根修：全量重发把未变的 Volume 也带进事件）。
    /// 可证伪：把 `diff_props` 退化成全量直通 ⇒ 「未变项不得夹带」与 RCS 静默两条同时转红。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn state_events_carry_only_changed_vars() {
        let avt_ep = FakeEndpoint::bind().await;
        let rc_ep = FakeEndpoint::bind().await;
        let table = SubTable::with_interfaces(loopback_ifaces());
        let renderer = Renderer::new(Arc::new(MpvClient::stubbed()));
        let avt_sid = table
            .handle_subscribe(
                ServiceKind::Avt,
                Some(&format!("<http://127.0.0.1:{}/ev>", avt_ep.port)),
                None,
                v4("127.0.0.1"),
            )
            .await
            .unwrap()
            .sid;
        let rc_sid = table
            .handle_subscribe(
                ServiceKind::Rc,
                Some(&format!("<http://127.0.0.1:{}/ev>", rc_ep.port)),
                None,
                v4("127.0.0.1"),
            )
            .await
            .unwrap()
            .sid;
        // 首推：两服务各发全量，基线入账。
        let jobs = table.take_jobs(
            Instant::now() + Duration::from_millis(FIRST_PUSH_DELAY_MS + 50),
            renderer.seq(),
        );
        assert_eq!(jobs.len(), 2);
        for job in jobs {
            dispatch_job(Arc::clone(&table), job, Arc::clone(&renderer));
        }
        let first_avt = tokio::time::timeout(
            Duration::from_secs(5),
            avt_ep.recv_one("HTTP/1.1 200 OK\r\n\r\n"),
        )
        .await
        .expect("avt 首推");
        let first_rc = tokio::time::timeout(
            Duration::from_secs(5),
            rc_ep.recv_one("HTTP/1.1 200 OK\r\n\r\n"),
        )
        .await
        .expect("rc 首推");
        assert!(first_avt.contains("AVTransportURI") && first_rc.contains("Volume"));
        // 换曲：AVT 面有差异（URI/档位），RCS 面零差异。
        renderer
            .set_uri("http://192.168.1.9:8000/b.mp3", "")
            .await
            .unwrap();
        let jobs = table.take_jobs(
            Instant::now() + Duration::from_millis(FIRST_PUSH_DELAY_MS + 50),
            renderer.seq(),
        );
        for job in jobs {
            dispatch_job(Arc::clone(&table), job, Arc::clone(&renderer));
        }
        let second_avt = tokio::time::timeout(
            Duration::from_secs(5),
            avt_ep.recv_one("HTTP/1.1 200 OK\r\n\r\n"),
        )
        .await
        .expect("换曲应有 avt 差量");
        assert!(
            second_avt.contains("AVTransportURI"),
            "变化项必须在事件里: {second_avt}"
        );
        assert!(
            !second_avt.contains("CurrentPlayMode"),
            "未变项 ✗ 不得夹带: {second_avt}"
        );
        // RCS 必须彻底安静（音量弹窗根修）。
        let quiet = tokio::time::timeout(
            Duration::from_millis(1500),
            rc_ep.recv_one("HTTP/1.1 200 OK\r\n\r\n"),
        )
        .await;
        assert!(quiet.is_err(), "RCS 无差异 ✗ 不得发包: {:?}", quiet.ok());
        let guard = lock_unpoisoned(&table.subs);
        assert_eq!(
            guard.get(&rc_sid).map(|e| e.seq),
            Some(1),
            "skip 轮 ✗ 不得占 SEQ（首推已占 0→1）"
        );
        assert_eq!(
            guard.get(&avt_sid).map(|e| e.seq),
            Some(2),
            "avt 差量事件必须占新 SEQ"
        );
    }

    /// 取模板文本里全部 `relatedStateVariable` 值（只看「在不在」，重复无所谓）。
    fn declared_state_vars(xml: &str) -> Vec<&str> {
        const HEAD: &str = "<relatedStateVariable>";
        const TAIL: &str = "</relatedStateVariable>";
        xml.split(HEAD)
            .skip(1)
            .filter_map(|rest| rest.split_once(TAIL).map(|(v, _)| v))
            .collect()
    }

    /// 判据：投播身份指纹必须**不含播放位置**——位置每拍都在漂，进指纹等于把设置页变成
    ///   `EVENT_TICK_MS` 周期的广播源（每拍整份 `DlnaStatus` 序列化 + 前端整卡重渲染）；
    ///   而换曲 / 暂停翻转必须进指纹，否则设置页停在旧曲目。
    /// 依据：设置页这张卡片只渲染 `title` / `source` / `phase`，走秒的位置不靠广播（判据见
    ///   `TransportIdentity`）；指纹字段集的唯一口径就在那个类型，本用例钉住它的三档：
    ///   位置漂移不算、换曲要算、播放态翻转要算。
    /// 可证伪：把 `rel_time` 塞进 `transport_identity` 的元组 ⇒ 首条断言转红；
    ///   把 `duration` 或 `state` 从元组里摘掉 ⇒ 对应那条转红。
    #[test]
    fn transport_identity_ignores_the_ticking_position() {
        let base = TransportSnapshot {
            state: "PLAYING".to_string(),
            title: Some("夜曲".to_string()),
            source: Some("10.0.0.7:41234".to_string()),
            rel_time: 12,
            duration: 250,
            volume: 40,
            mute: false,
        };
        let ticking = TransportSnapshot {
            rel_time: base.rel_time + 1,
            ..base.clone()
        };
        assert_eq!(
            transport_identity(&base),
            transport_identity(&ticking),
            "播放位置漂移不该改身份指纹"
        );
        let next_track = TransportSnapshot {
            title: Some("晴天".to_string()),
            duration: 264,
            ..base.clone()
        };
        assert_ne!(
            transport_identity(&base),
            transport_identity(&next_track),
            "换曲的身份字段变化必须改指纹"
        );
        let paused = TransportSnapshot {
            state: "PAUSED_PLAYBACK".to_string(),
            ..base.clone()
        };
        assert_ne!(
            transport_identity(&base),
            transport_identity(&paused),
            "暂停与播放的翻转必须改指纹"
        );
    }

    /// 判据：`LastChange` 推送键表的每个键，既要能在**同服务模板**的 `relatedStateVariable`
    ///   里找到同名声明，又要状态机按同名读得出值（`state_var` 回 `Some`）——
    ///   `event_props` 对读不出的键是**静默丢弃**，键名写错的表现是「事件里少一个属性」
    ///   而不是报错，只能靠这条机械对账兜住。
    /// 依据：键名唯一来源是 `AVT_VARS` / `RCS_VARS` / `CMS_VARS`（经 `event_vars` 取），
    ///   取值唯一读点是 `renderer::state_var`；✗ 本测试不得重抄一份键名清单（那是第四份副本）。
    /// 可证伪：把任一表里的键名改一个字 ⇒ 模板侧断言转红；删掉 `state_var` 的对应分支 ⇒ 现值侧转红。
    #[test]
    fn event_keys_are_declared_in_the_service_templates() {
        let renderer = Renderer::new(Arc::new(MpvClient::stubbed()));
        for svc in [ServiceKind::Avt, ServiceKind::Rc, ServiceKind::Cm] {
            let xml = match svc {
                ServiceKind::Avt => crate::dlna::scpd::AVT_SCPD_XML,
                ServiceKind::Rc => crate::dlna::scpd::RC_SCPD_XML,
                ServiceKind::Cm => crate::dlna::scpd::CM_SCPD_XML,
            };
            let declared = declared_state_vars(xml);
            // ⚠ 反空转门：解析取不到声明时后面两条都会「全票通过」，先钉住集合本身非空。
            assert!(
                declared.len() >= 3,
                "模板 {svc:?} 没解析出 relatedStateVariable ⇒ 本条在空转"
            );
            let keys = event_vars(svc);
            assert!(!keys.is_empty(), "{svc:?} 的属性清单为空");
            for key in keys {
                assert!(
                    declared.contains(key),
                    "{key} 不在 {svc:?} 模板的 relatedStateVariable 里"
                );
                assert!(
                    renderer.state_var(svc, key).is_some(),
                    "{key} 状态机读不出，事件体会静默少这个属性"
                );
            }
        }
    }
}
