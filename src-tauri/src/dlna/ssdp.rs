//! SSDP 发现腿：`M-SEARCH` 应答、alive 周期通告（含网卡 diff）与 byebye 退出通告。
//!
//! 依赖：`lan_control::network`（网卡枚举 / 同网段判定 / 默认档排序的唯一来源）、
//!       `dlna::model::limits`（通告周期唯一来源）、`windows-sys` 的 WinSock 套接字选项、
//!       `getrandom`（MX 抖动的随机源）、`process::append_log`
//! 提供：`SsdpContext` / `SsdpBindError` / `open_socket` / `run_ssdp` / `byebye`
//!
//! ✓ 对外只有三个函数入口：装配层用 `open_socket` 拿套接字、`run_ssdp` 起循环、关停前调
//!   `byebye`，外加它们共用的入参 `SsdpContext` 与失败码 `SsdpBindError`；其余构造与解析
//!   一律私有。
//!   依据：应答与通告共享同一套头部与 USN 集合，露出中间函数就留出「第二份头部口径」的空间。
//! ✗ 本文件不得再写一份网卡枚举或私网判定（唯一实现点在 `lan_control/network.rs`）。
//! ✓ 枚举只能经 `spawn_blocking` 调用（架构纪律 6：它是无超时的阻塞 Win32 调用）。

use std::io;
use std::mem::size_of;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::windows::io::{AsRawSocket, FromRawSocket};
use std::sync::Arc;
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::sync::watch;
use tokio::task::JoinSet;
use windows_sys::Win32::Networking::WinSock::{
    bind, closesocket, setsockopt, socket, WSAGetLastError, WSAStartup, AF_INET, INVALID_SOCKET,
    IN_ADDR, IN_ADDR_0, IN_ADDR_0_0, IPPROTO_IP, IPPROTO_UDP, IP_ADD_MEMBERSHIP,
    IP_DROP_MEMBERSHIP, IP_MREQ, IP_MULTICAST_IF, SOCKADDR, SOCKADDR_IN, SOCKET, SOCKET_ERROR,
    SOCK_DGRAM, SOL_SOCKET, SO_REUSEADDR, WSADATA,
};

use crate::dlna::model::limits;
use crate::lan_control::model::LanInterface;
use crate::lan_control::network;
use crate::process::{append_log, append_verbose_log};

// ── 常量 ────────────────────────────────────────────────

/// SSDP 端口（IANA 固定值，不可配）。⚠ 与投播的 HTTP 端口无关：那枚走 TCP、由配置给出。
const SSDP_PORT: u16 = 1900;
/// SSDP 组播组（RFC 6941 固定值）。
const SSDP_GROUP: Ipv4Addr = Ipv4Addr::new(239, 255, 255, 250);
/// 通告有效期（秒）。依据：DLNA 指南对 DMR 的建议值 1800；它与
///   `limits::ALIVE_INTERVAL_SECS` 之间有「重发周期 ≤ 有效期一半」的规范约束，
///   对账判据见 `announce_period_stays_under_half_max_age`。
/// ⚠ 与 `limits::SUBSCRIPTION_MAX_TTL_SECS` 数值相同而语义不同（那是 GENA 订阅的 TTL），
///   ✗ 不得合并成一枚常量——调一侧不该静默改掉另一侧。
const ANNOUNCE_MAX_AGE_SECS: u64 = 1800;
/// 起线连发轮数。依据：单轮 NOTIFY 会被交换机 / AP 的组播过滤吃掉，三轮才够让设备
///   在几秒内出现在手机列表里。
const ALIVE_BURST_ROUNDS: usize = 3;
/// 起线连发的间隔。依据：1s 既躲开同段其它通告的碰撞，又远短于控制点首次搜索的等待窗口。
const ALIVE_BURST_GAP: Duration = Duration::from_secs(1);
/// MX 延迟上界（秒）。依据：RFC 6941 §3.2 建议 MX 取 1~5（硬上限 120），本机按 5 截——
///   控制点的搜索等待普遍就在 3~5s，等更久等于把应答送给超时。
const MX_CAP_SECS: u64 = 5;
/// 单帧读取上限。依据：一条 M-SEARCH 只有请求行加五枚头（HOST/MAN/ST/MX/AGENT），量级在
///   百字节；2048 = 一枚以太网 MTU（1500）留出的余量，UDP 按数据报读取，超限部分被截断也
///   动不到帧前部的头部。
const READ_BUF_BYTES: usize = 2048;
/// 延迟应答的并发上限。依据：与同段可投播设备数量同档（对齐 `limits::MAX_SUBSCRIPTIONS`）。
///   过线的新请求改为**立即应答**而不是丢弃。
const MAX_MSEARCH_TASKS: usize = 16;
/// 读腿连续出错时的退避。依据：错误若持续，无退避的重试会把一个核打满；50ms 既让停服信号
///   及时生效，也够让底层状态变化。
const READ_ERROR_BACKOFF: Duration = Duration::from_millis(50);

/// 设备与服务类型 URN。✓ 必须与描述文档 / SCPD 里的 `deviceType`、`serviceType` 同一套串：
///   控制点拿应答里的 ST 去对齐描述文档中的类型，不一致就是「列表里有设备、点开没服务」。
const DEV_DMR: &str = "urn:schemas-upnp-org:device:MediaRenderer:1";
const SVC_AVT: &str = "urn:schemas-upnp-org:service:AVTransport:1";
const SVC_RCS: &str = "urn:schemas-upnp-org:service:RenderingControl:1";
const SVC_CMS: &str = "urn:schemas-upnp-org:service:ConnectionManager:1";
const ST_ROOTDEVICE: &str = "upnp:rootdevice";
/// 全量搜索的目标串（按大小写不敏感匹配）。
const ST_ALL: &str = "ssdp:all";
/// 描述文档路径。✓ 必须与 HTTP 腿的 `GET /description.xml` 路由一致：LOCATION 指错路径时
///   设备出现在列表里却打不开（取描述 404）。
const DESC_PATH: &str = "/description.xml";
/// `SERVER:` 头的产品标识。⚠ 只进协议头，✗ 不是界面文案（故不进语言包）；Windows 11 与
///   Windows 10 报的主版本号同为 10.0（`ver` 可复核），写死不会随系统版本失真。
/// 位置：全仓 `Server` 类产品标识的**唯一**口径——SSDP 通告与 GENA 受理响应（`httpd::sub_response`）
///   都引它，✗ 不得在 HTTP 侧再拼一份同形串（两处各写必然漂移成「同一设备两种署名」）。
pub(crate) const SERVER_TAG: &str = concat!(
    "Windows NT/10.0 UPnP/1.0 PeriTray/",
    env!("CARGO_PKG_VERSION")
);

/// 判据：alive 的重发周期唯一取数点——`run_ssdp` 的 ticker 与「周期 ≤ 有效期一半」的对账
///   判据都从它取数。
/// 依据：取值本身来自 `model::limits::ALIVE_INTERVAL_SECS`（通告周期常量的单点在契约侧），
///   本函数只负责换算成 `Duration`。写成函数而不是再一枚 `const`：对账判据要拿它跟
///   `ANNOUNCE_MAX_AGE_SECS` 比大小，两个裸常量的比较在 clippy 眼里是「恒真断言」
///   （`assertions_on_constants`）——这条判据的价值恰恰是钉住两枚常量的相对关系。
fn announce_period() -> Duration {
    Duration::from_secs(limits::ALIVE_INTERVAL_SECS)
}

// ── 对外契约 ────────────────────────────────────────────

/// 装配层交给发现腿的一次性上下文。
/// ✓ 起线后不修改：换设备名 / 换代际 = 重建整份并重启循环。依据：控制点按 BOOTID 区分
///   「同一台设备的不同次上线」，运行期就地改值会让旧代通告被当成新代、缓存清不掉。
pub struct SsdpContext {
    /// 完整 UDN（`model::device_udn` 的产物，含 `uuid:` 前缀）。
    pub udn: String,
    /// 投播 HTTP 端口（进 LOCATION）。
    pub port: u16,
    /// 服务代际，写进 `BOOTID.UPNP.ORG`。
    pub bootid: u64,
    /// 配置里的网卡 id（空串 = 自动档），生效判据见 `active_rows`。
    pub interface_id: String,
    /// 起线时的网卡枚举结果：既是 diff 的初值，也是运行期枚举失败时的兜底集合。
    pub interfaces: Vec<LanInterface>,
}

/// 起线失败的原因。✓ 每一档都必须映射到 `model::ERROR_CODES` 里的既有码
///   （对账单测见 `bind_errors_map_to_contract_codes`）。
pub enum SsdpBindError {
    /// 枚举结果里没有可用网卡（含指定档回落之后仍为空）。
    NoInterface,
    /// 一张网卡都没能加进组播组。
    NoMulticast,
    /// 建套接字 / 设选项 / 绑定失败（1900 被别的程序占走是最常见形态）。
    Io(io::Error),
}

impl SsdpBindError {
    /// 判据：错误码在此映射，界面文案仍只由 `model::make_error` 现取。
    /// 位置：装配层只调本函数取码，✗ 不得在调用点再写一份 match。
    pub fn code(&self) -> &'static str {
        match self {
            SsdpBindError::NoInterface => "no-interface",
            // 加组全失败 = 手上有网卡但一块都用不了，与「网卡已不可用」同档。
            SsdpBindError::NoMulticast => "interface-gone",
            SsdpBindError::Io(_) => "udp-busy",
        }
    }

    /// 判据：底层错误文本也只在此现取，✗ 不得在调用点 match 变体内设（与 `code` 同一个口径）。
    /// 依据：`Io` 档的 `io::Error` 原文是「1900 被别的程序占走 / 权限拒绝 / 没有到组播的路由」
    ///   在日志里唯一的分界，不读它等于把它删掉；两档单元变体没有更细的底层文本可读——
    ///   语义已被 `code()` 分完，回空串让调用点省略括注。
    /// 位置：读点在 `runtime` 的发现腿失败日志。
    pub fn detail(&self) -> String {
        match self {
            SsdpBindError::Io(err) => err.to_string(),
            _ => String::new(),
        }
    }
}

impl From<io::Error> for SsdpBindError {
    fn from(err: io::Error) -> Self {
        SsdpBindError::Io(err)
    }
}

/// NOTIFY 的两种语义。✓ 用类型区分而不是布尔量：两条出口的头部集合本就不同（alive 带
///   CACHE-CONTROL 与 LOCATION，byebye 不带），一个 `true` 参数看不出这件事。
#[derive(Clone, Copy)]
enum Announce {
    Alive,
    Byebye,
}

// ── 网卡集合 ────────────────────────────────────────────

/// 判据：指定档必须**命中枚举结果**才生效；`interface_id` 非空却没命中 ⇒ 回落自动档
///   （全部候选网卡）并留一条标准级日志。
/// 依据：配置里存的是 `AdapterName`（GUID 串），换驱动或重装系统就会变。当「必须存在」会让
///   服务在用户没碰过设置的情况下直接起不来；当「可有可无」会让用户明确指定的网卡被静默
///   忽略——命中即用、不命中回落并留痕，是两侧代价都最小的档。上游归一化对该字段只做 trim
///   （`config::normalize_config` 的 `dlna_interface` 分支），命中判定只能放在拿得到枚举
///   结果的一侧。
/// 位置：`interface_id` 是否生效的唯一判定点（起线、周期 diff 与 byebye 共用）；
///   装配层的「一块可用网卡都没有 ⇒ 不起线」判定也取它（`runtime::Inner::start`），
///   ✗ 不得在调用侧另写一份命中过滤——两套口径会让「界面说在线、组里搜不到」重新出现。
pub(crate) fn active_rows(rows: &[LanInterface], interface_id: &str) -> Vec<LanInterface> {
    if interface_id.is_empty() {
        return rows.to_vec();
    }
    let picked: Vec<LanInterface> = rows
        .iter()
        .filter(|row| row.id == interface_id)
        .cloned()
        .collect();
    if picked.is_empty() {
        append_log(&format!(
            "[dlna] 配置的网卡 {interface_id} 不在枚举结果里，按自动档处理"
        ));
        return rows.to_vec();
    }
    picked
}

/// 判据：网卡行的「身份」= `id` + `address`，只有这两枚变化才需要动组播成员关系。
/// 依据：`IP_ADD_MEMBERSHIP` 的键是（组地址, 接口地址）；前缀与跃点变了不影响成员资格。
fn same_row(a: &LanInterface, b: &LanInterface) -> bool {
    a.id == b.id && a.address == b.address
}

/// 判据：LOCATION 的 URL 拼法唯一在此（应答与逐网卡通告共用）。
fn location_url(address: &str, port: u16) -> String {
    format!("http://{address}:{port}{DESC_PATH}")
}

/// 判据：LOCATION 必须落在**与来源地址同网段**的那张网卡上；一张都不命中才退回默认档网卡；
///   连默认档都挑不出（无候选网卡）就不应答。
/// 依据：多网卡机器（有线 192.168.1.x + 无线 10.0.0.x）按默认路由那张应答，手机拿到的是
///   路由不到的地址——设备出现在列表里却「连不上」。同网段判定复用 `network::peer_allowed`
///   （按前缀折网络号），✗ 不得在此比「前三段相同」（/23、/16 段下必错）。
/// 位置：应答侧的取址口径只在此处；通告侧按「本行网卡」取值，见 `broadcast`。
fn location_for(rows: &[LanInterface], peer: IpAddr, port: u16) -> Option<String> {
    let matched = rows
        .iter()
        .find(|row| network::peer_allowed(peer, row, false))
        .cloned();
    let row = matched.or_else(|| network::pick_default_interface(rows))?;
    Some(location_url(&row.address, port))
}

// ── 头部解析 ────────────────────────────────────────────

/// 一条 M-SEARCH 的解析结果。
struct Search {
    /// 原始 ST 值（匹配按大小写不敏感，✗ 不得先把值归一小写——URN 本身大小写敏感）。
    st: String,
    /// `MX:` 秒数；缺席或非数字一律 `None`（= 不延迟），过大的值由 `mx_delay` 截上界。
    mx: Option<u64>,
}

/// 一条搜索目标（NT/ST + 对应 USN）。
struct Target {
    st: String,
    usn: String,
}

/// 判据：六条目标 = rootdevice + UDN 本身 + 设备类型 + 三服务类型；USN 一律
///   `<UDN>::<ST>`，**只有 UDN 自己那条不带 `::` 后缀**。
/// 依据：UPnP Device Architecture 对 USN 的定义式。漏 rootdevice ⇒ 只搜根设备的控制点
///   看不到本机；漏服务类型 ⇒ 按服务直搜的控制点搜不到。
/// 位置：ST/USN 集合的唯一构造点（应答与通告共用）。
fn targets(udn: &str) -> Vec<Target> {
    let mut rows = vec![
        Target {
            st: ST_ROOTDEVICE.to_string(),
            usn: format!("{udn}::{ST_ROOTDEVICE}"),
        },
        Target {
            st: udn.to_string(),
            usn: udn.to_string(),
        },
    ];
    for st in [DEV_DMR, SVC_AVT, SVC_RCS, SVC_CMS] {
        rows.push(Target {
            st: st.to_string(),
            usn: format!("{udn}::{st}"),
        });
    }
    rows
}

/// 判据：请求行与头名一律**大小写不敏感**，冒号后的空白吃掉（各家控制点 `ST:x` 与 `ST: x`
///   都在发，也有整帧只用 LF 换行的）。
/// ✓ 只认 `M-SEARCH`；`NOTIFY`（别家设备的通告）与解不出请求行的帧给 `None`。
/// ✓ `MAN` 缺席不拒，存在时必须含 `ssdp:discover`；`ST` 为空的帧不答。
/// 依据：SSDP 头沿用 HTTP 文法，头名大小写不敏感（RFC 9110 §8.1）；`MAN` 的值是带引号的
///   `"ssdp:discover"` 形态，按包含判定两种写法都命中，而部分国产 App 会整条省略该头。
/// 位置：本文件的 M-SEARCH 唯一解析点（帧构造侧不反向解析）。
fn parse_search(frame: &[u8]) -> Option<Search> {
    let text = String::from_utf8_lossy(frame);
    // 只取头部区：SSDP 请求没有实体，首个空行之后的字节不参与判定。
    let (head, _) = text.split_once("\r\n\r\n").unwrap_or((text.as_ref(), ""));
    let mut lines = head.lines();
    let request_line = lines.next()?.trim();
    if !request_line
        .split_whitespace()
        .next()
        .is_some_and(|method| method.eq_ignore_ascii_case("m-search"))
    {
        return None;
    }
    let mut st = String::new();
    let mut mx = None;
    for line in lines {
        let line = line.trim();
        if line.is_empty() {
            break;
        }
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        if name.eq_ignore_ascii_case("st") {
            st = value.to_string();
        } else if name.eq_ignore_ascii_case("mx") {
            mx = value.parse::<u64>().ok();
        } else if name.eq_ignore_ascii_case("man")
            && !value.to_ascii_lowercase().contains("ssdp:discover")
        {
            return None;
        }
    }
    if st.is_empty() {
        return None;
    }
    Some(Search { st, mx })
}

/// 判据：`ST` ∈ 六目标集才应答，`ssdp:all` 应答全部六条，其余（含别的设备的类型串）零条。
/// 位置：目标集成员判定只在此处。
fn matched_targets<'a>(req: &Search, rows: &'a [Target]) -> Vec<&'a Target> {
    if req.st.eq_ignore_ascii_case(ST_ALL) {
        return rows.iter().collect();
    }
    rows.iter()
        .filter(|row| row.st.eq_ignore_ascii_case(&req.st))
        .collect()
}

/// 判据：MX 在场 ⇒ 延迟落在 `(0, min(MX, 5)]` 秒内（严格为正且不得越过 MX）；MX 缺席或为
///   0 ⇒ 立即应答。
/// 依据：随机延迟是 SSDP 对「多设备同时应答打成风暴」的对策；区间取左开而不取 0，是为了让
///   「延迟真在生效」这件事可被单测钉住（`0..MX` 与 `1..=MX` 同为规范允许的抖动）。
/// 位置：MX → 延迟的换算只在此处（`draw` 由调用侧给随机数，保持本函数纯）。
fn mx_delay(mx: Option<u64>, draw: u32) -> Option<Duration> {
    let cap = mx.unwrap_or(0).min(MX_CAP_SECS);
    if cap == 0 {
        return None;
    }
    let span_ms = u32::try_from(cap.saturating_mul(1000)).unwrap_or(u32::MAX);
    Some(Duration::from_millis(u64::from(draw % span_ms.max(1)) + 1))
}

/// 判据：随机数只服务 MX 抖动，取不到时按 0 处理（⇒ 延迟落到窗口下界），✗ 不得因此丢掉应答。
/// 依据：Windows 随机源走 `ProcessPrng`，调用即返回、无失败路径（同 `model::new_uuid`）；
///   属「有下游兜底」的失败——控制点本来就按 MX 重试。
/// 位置：本文件的取熵点只在此处。
fn random_draw() -> u32 {
    let mut bytes = [0u8; 4];
    match getrandom::fill(&mut bytes) {
        Ok(()) => u32::from_le_bytes(bytes),
        Err(_) => 0,
    }
}

// ── 帧构造 ──────────────────────────────────────────────

/// 判据：一条 M-SEARCH 的 200 OK 必须带 `CACHE-CONTROL` / `EXT` / `LOCATION` / `SERVER` /
///   `ST` / `USN` / `BOOTID.UPNP.ORG`，并以空行收尾。
/// 依据：`ST` 与 `USN` 是控制点为一条设备记录去重的键，`BOOTID` 是它判断「同设备重新上线」
///   的凭据；少收尾空行 = 头没结束，整帧被丢。
fn search_response(location: &str, target: &Target, bootid: u64) -> String {
    format!(
        "HTTP/1.1 200 OK\r\n\
         CACHE-CONTROL: max-age={ANNOUNCE_MAX_AGE_SECS}\r\n\
         EXT:\r\n\
         LOCATION: {location}\r\n\
         SERVER: {SERVER_TAG}\r\n\
         ST: {}\r\n\
         USN: {}\r\n\
         BOOTID.UPNP.ORG: {bootid}\r\n\
         Content-Length: 0\r\n\r\n",
        target.st, target.usn
    )
}

/// 判据：alive 带 `CACHE-CONTROL` 与 `LOCATION`，byebye 两者都不带。
/// 依据：规范里 byebye 只由 `HOST` / `NT` / `NTS` / `USN` 定位记录，多塞 LOCATION 会让部分
///   控制点把它当成一条新的 alive。
fn notify_frame(target: &Target, location: Option<&str>, bootid: u64, kind: Announce) -> String {
    let alive = matches!(kind, Announce::Alive);
    let nts = if alive { "ssdp:alive" } else { "ssdp:byebye" };
    let prefix = match (alive, location) {
        (true, Some(url)) => {
            format!("CACHE-CONTROL: max-age={ANNOUNCE_MAX_AGE_SECS}\r\nLOCATION: {url}\r\n",)
        }
        _ => String::new(),
    };
    format!(
        "NOTIFY * HTTP/1.1\r\n\
         HOST: {SSDP_GROUP}:{SSDP_PORT}\r\n\
         {prefix}\
         SERVER: {SERVER_TAG}\r\n\
         NT: {}\r\n\
         NTS: {nts}\r\n\
         USN: {}\r\n\
         BOOTID.UPNP.ORG: {bootid}\r\n\
         Content-Length: 0\r\n\r\n",
        target.st, target.usn
    )
}

/// 判据：一轮通告 = 六条目标各一帧；`location` 只在 alive 侧给（见 `notify_frame`）。
fn announce_frames(ctx: &SsdpContext, location: Option<&str>, kind: Announce) -> Vec<String> {
    targets(&ctx.udn)
        .into_iter()
        .map(|target| notify_frame(&target, location, ctx.bootid, kind))
        .collect()
}

// ── 套接字选项 ──────────────────────────────────────────

/// 判据：std 侧的套接字句柄是 `u64`、WinSock 侧是 `SOCKET`（= 指针宽 `usize`），跨边界只能经
///   本函数换算；✗ 不得在调用点散写 `as`（散落的转换看不出「这里在换 ABI」）。
/// 依据：句柄由系统发出、值从不超过指针宽度，窄化方向不丢位；x86_64 上两者同为 64 位。
fn handle(raw: u64) -> SOCKET {
    raw as SOCKET
}

/// 判据：把 POD 结构按字节交给 `setsockopt`。
/// 依据：`IP_MREQ` / `IN_ADDR` / `u32` 都是 `repr(C)` + Copy 的纯数据，而 WinSock 的 `optval`
///   参数本来就是字节指针（`PCSTR`）。
fn bytes_of<T>(val: &T) -> &[u8] {
    // SAFETY: 入参是 `repr(C)` 纯数据，读取自身 `size_of` 长度的字节不涉及填充语义。
    unsafe { std::slice::from_raw_parts(val as *const T as *const u8, size_of::<T>()) }
}

/// 判据：把 IPv4 写成 `IN_ADDR` 的四个八位组，✗ 不得改填 `S_addr`——`S_addr` 是网络序
///   `u32`，本机小端下按主机序用会把地址整个反转（192.168.1.10 变 10.1.168.192）。
fn in_addr(ip: Ipv4Addr) -> IN_ADDR {
    let o = ip.octets();
    IN_ADDR {
        S_un: IN_ADDR_0 {
            S_un_b: IN_ADDR_0_0 {
                s_b1: o[0],
                s_b2: o[1],
                s_b3: o[2],
                s_b4: o[3],
            },
        },
    }
}

/// 判据：`setsockopt` 返回 `SOCKET_ERROR` 一律按失败上抛，✗ 不得 `let _ =` 吞掉——网卡没进
///   组播组就等于那块网卡上的手机搜不到本机，静默会让「服务在跑但没人能发现」无从解释。
/// 位置：本文件 WinSock 选项调用的唯一出口（原始码只进日志，✗ 不上屏）。
unsafe fn set_option(sock: SOCKET, level: i32, opt: i32, val: &[u8]) -> io::Result<()> {
    if setsockopt(sock, level, opt, val.as_ptr(), val.len() as i32) == SOCKET_ERROR {
        return Err(io::Error::from_raw_os_error(WSAGetLastError()));
    }
    Ok(())
}

/// 判据：加入 / 退出组播组都按「组地址 + 本机网卡 IPv4」成对给出。
/// ✗ 不得用 `INADDR_ANY` 让系统挑接口——多网卡时它会挑默认路由那张，其余网卡的组播收不到。
unsafe fn membership(sock: SOCKET, ip: Ipv4Addr, add: bool) -> io::Result<()> {
    let mreq = IP_MREQ {
        imr_multiaddr: in_addr(SSDP_GROUP),
        imr_interface: in_addr(ip),
    };
    let opt = if add {
        IP_ADD_MEMBERSHIP
    } else {
        IP_DROP_MEMBERSHIP
    };
    set_option(sock, IPPROTO_IP, opt, bytes_of(&mreq))
}

/// 判据：每条组播发送前先指定出口网卡。
/// 依据：不指定时系统按路由表选一张，多网卡机器上通告会从「手机够不到的那张」出去。
unsafe fn set_egress(sock: SOCKET, ip: Ipv4Addr) -> io::Result<()> {
    // `IP_MULTICAST_IF` 收的是 `in_addr` 本体（四个八位组），不是 `IP_MREQ`。
    let addr = in_addr(ip);
    set_option(sock, IPPROTO_IP, IP_MULTICAST_IF, bytes_of(&addr))
}

/// 判据：Windows 上 `SO_REUSEADDR` **必须先于 `bind`**——端口是否放行在 `bind` 那一刻判定，
///   先绑后设等于白设（同机的系统 SSDP 服务常驻 1900，没有它就永远起不来）。
/// ✓ 因此不能用 `UdpSocket::bind`（它把「建套接字」与 `bind` 焊死），必须
///   `socket()` → `setsockopt` → `bind` → 交给 std 接管句柄。
/// ✓ 裸 WinSock 调用前先 `WSAStartup`：std 的惰性初始化只覆盖**它自己创建**的套接字，
///   直接调 `socket()` 不在其列（漏了它返回 `WSANOTINITIALISED`）。
///   ✗ 不做 `WSACleanup`：托盘进程活到退出，Winsock 引用计数随进程由系统回收。
/// 位置：本文件唯一创建套接字的地方；失败路径必须自己 `closesocket`（那时句柄还没人接管）。
unsafe fn bind_ssdp_socket() -> io::Result<std::net::UdpSocket> {
    let mut data: WSADATA = std::mem::zeroed();
    let rc = WSAStartup(0x0202, &mut data);
    if rc != 0 {
        return Err(io::Error::from_raw_os_error(rc));
    }
    let sock = socket(AF_INET as i32, SOCK_DGRAM, IPPROTO_UDP);
    if sock == INVALID_SOCKET {
        return Err(io::Error::from_raw_os_error(WSAGetLastError()));
    }
    let on: u32 = 1;
    let bound = set_option(sock, SOL_SOCKET, SO_REUSEADDR, bytes_of(&on)).and_then(|()| {
        let addr = SOCKADDR_IN {
            sin_family: AF_INET,
            sin_port: SSDP_PORT.to_be(),
            sin_addr: in_addr(Ipv4Addr::UNSPECIFIED),
            sin_zero: [0; 8],
        };
        let rc = bind(
            sock,
            &addr as *const SOCKADDR_IN as *const SOCKADDR,
            size_of::<SOCKADDR_IN>() as i32,
        );
        if rc == SOCKET_ERROR {
            Err(io::Error::from_raw_os_error(WSAGetLastError()))
        } else {
            Ok(())
        }
    });
    if let Err(err) = bound {
        // 忽略 `closesocket` 的返回值：能走到这里说明句柄刚被自己创建，失败只可能来自
        // 已经失效的句柄，而上抛之后无人可报 ⇒ 属「不可上报」档。
        closesocket(sock);
        return Err(err);
    }
    // SAFETY: 绑定已成功且该句柄无人持有，std 接管后由它 `closesocket`。
    // `usize → u64` 是加宽，不丢位（与 `handle` 的窄化方向相反）。
    Ok(unsafe { std::net::UdpSocket::from_raw_socket(sock as u64) })
}

/// 判据：建套接字 + 逐网卡加组，**全部加组失败才算起线失败**。
/// 依据：组播成员关系按网卡算，只在一张上加组，另一张网卡上的控制点发的 M-SEARCH 就到不了
///   本机；反过来单张失败不该拖垮整条腿（其余网卡照样能被发现）。
/// ✓ 交给 tokio 前必须 `set_nonblocking(true)`（`from_std` 的硬前置）。
/// 位置：`run_ssdp` 与 `byebye` 用的套接字只由本函数产出。
pub fn open_socket(ctx: &SsdpContext) -> Result<Arc<UdpSocket>, SsdpBindError> {
    let rows = active_rows(&ctx.interfaces, &ctx.interface_id);
    if rows.is_empty() {
        return Err(SsdpBindError::NoInterface);
    }
    // SAFETY: `bind_ssdp_socket` 内部先做 `WSAStartup` 再碰句柄，调用序由它自己保证。
    let std_sock = unsafe { bind_ssdp_socket() }?;
    let raw = handle(std_sock.as_raw_socket());
    let mut joined = 0usize;
    for row in &rows {
        match row.address.parse::<Ipv4Addr>() {
            Ok(ip) => {
                // SAFETY: `raw` 是上面刚绑好的套接字句柄，本函数返回前一直有效。
                match unsafe { membership(raw, ip, true) } {
                    Ok(()) => joined += 1,
                    Err(err) => {
                        append_log(&format!("[dlna] 网卡 {} 加入组播失败: {err}", row.address))
                    }
                }
            }
            Err(err) => append_log(&format!("[dlna] 网卡地址非法: {}: {err}", row.address)),
        }
    }
    if joined == 0 {
        // 失败路径不留半套状态：`std_sock` 在此 drop，句柄随之关闭。
        return Err(SsdpBindError::NoMulticast);
    }
    std_sock.set_nonblocking(true)?;
    Ok(Arc::new(UdpSocket::from_std(std_sock)?))
}

// ── 停服信号 ────────────────────────────────────────────

/// 判据：停服的两种形态都要认——标志被置真，以及发送端被 drop。
/// 依据：装配层丢掉发送端等于「不再有人管这条腿」，继续通告就是让控制点抱着一台已经不接收
///   配置的设备。
fn stop_requested(stop: &watch::Receiver<bool>) -> bool {
    *stop.borrow()
}

/// 判据：等到停服为止（值置真或通道关闭）。
/// ✓ 必须先读当前值再等变化：`changed` 只报**之后**的变化，装配层可能在任务被调度到之前
///   就已经发过 `true`，漏判会让这条腿永远收不到停服信号。
async fn wait_stop(stop: &mut watch::Receiver<bool>) {
    while !stop_requested(stop) {
        if stop.changed().await.is_err() {
            return;
        }
    }
}

/// 判据：等待 `gap`，期间收到停服信号 ⇒ 返回 `true`，调用方立刻收尾。
async fn wait_gap(gap: Duration, stop: &mut watch::Receiver<bool>) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(gap) => false,
        _ = wait_stop(stop) => true,
    }
}

// ── 收发循环 ────────────────────────────────────────────

/// 判据：读一条数据报并交出帧的所有权（长度已截到实收字节）。
/// ✓ 缓冲区必须在函数内拥有：`select!` 的分支体会与在飞的 future 同时存活，
///   把 `&mut buf` 借进 future 再在分支里读它就过不了借用检查。
async fn recv_frame(sock: &UdpSocket) -> io::Result<(Vec<u8>, SocketAddr)> {
    let mut buf = vec![0u8; READ_BUF_BYTES];
    let (len, peer) = sock.recv_from(&mut buf).await?;
    buf.truncate(len);
    Ok((buf, peer))
}

/// 判据：一条 M-SEARCH → 若干条单播应答帧；无匹配目标或挑不出网卡时给空表。
/// ✓ 单播送来的 M-SEARCH 照答（部分控制点先组播、再对已见过的地址单播追问）。
///   依据：应答只发回来源地址、不碰组播，答了也不会造成风暴。
fn search_frames(
    req: &Search,
    ctx: &SsdpContext,
    rows: &[LanInterface],
    peer: IpAddr,
) -> Vec<String> {
    let usn_rows = targets(&ctx.udn);
    let matched = matched_targets(req, &usn_rows);
    if matched.is_empty() {
        return Vec::new();
    }
    let Some(location) = location_for(rows, peer, ctx.port) else {
        append_verbose_log(&format!(
            "[dlna] 来源 {peer} 无同网段网卡也无默认档，不应答"
        ));
        return Vec::new();
    };
    matched
        .into_iter()
        .map(|target| search_response(&location, target, ctx.bootid))
        .collect()
}

/// 判据：收到一帧后的处理——非 M-SEARCH 直接丢；要答就登记进 `tasks`，延迟在任务内等。
/// ✓ 延迟应答必须放在任务里：读腿一旦被几秒的延迟钉住，期间的其它搜索请求全被丢掉，
///   「错峰」就变成了「本机只对第一个控制点可见」。
/// ✓ 并发已满时取消随机延迟立即应答，✗ 不得丢弃请求（丢了 = 该控制点这一轮搜不到本机）。
///   依据：`JoinSet::len` 含已完成未回收的项，是**上界**近似，故先回收一轮再判。
fn queue_search(
    tasks: &mut JoinSet<()>,
    sock: &Arc<UdpSocket>,
    ctx: &Arc<SsdpContext>,
    rows: &[LanInterface],
    frame: &[u8],
    peer: SocketAddr,
) {
    while tasks.try_join_next().is_some() {}
    let Some(req) = parse_search(frame) else {
        return;
    };
    let frames = search_frames(&req, ctx, rows, peer.ip());
    if frames.is_empty() {
        return;
    }
    let delay = if tasks.len() < MAX_MSEARCH_TASKS {
        mx_delay(req.mx, random_draw())
    } else {
        append_verbose_log("[dlna] 延迟应答排队已满，改为立即应答");
        None
    };
    let sock = Arc::clone(sock);
    tasks.spawn(async move {
        if let Some(gap) = delay {
            tokio::time::sleep(gap).await;
        }
        for frame in &frames {
            // 忽略理由：单条应答发不出去（对端已撤 / 缓冲满）不影响其余帧，而控制点按 MX
            //   窗口会重发搜索 ⇒ 属「有下游兜底」。
            if let Err(err) = sock.send_to(frame.as_bytes(), peer).await {
                append_verbose_log(&format!("[dlna] 应答 {peer} 失败: {err}"));
            }
        }
    });
}

/// 判据：一轮通告逐网卡发送——先指定出口网卡，再按**该网卡自己的地址**构造 LOCATION，
///   最后 sendto 组播组。
/// 依据：LOCATION 与出口网卡必须同段，否则该段的控制点按通告里的地址取描述文档必然路由不到。
/// ✓ 发送与设选项失败只记详细级日志：网卡正在消失时必然失败，而周期 tick 的 diff 就是
///   下游兜底；上抛会让一张坏网卡把整条腿打成停摆。
/// 位置：组播发送的唯一出口（alive 与 byebye 共用）。
async fn broadcast(sock: &UdpSocket, ctx: &SsdpContext, rows: &[LanInterface], kind: Announce) {
    let dst = SocketAddr::from((SSDP_GROUP, SSDP_PORT));
    let raw = handle(sock.as_raw_socket());
    for row in rows {
        let Ok(ip) = row.address.parse::<Ipv4Addr>() else {
            continue;
        };
        let location = match kind {
            Announce::Alive => Some(location_url(&row.address, ctx.port)),
            Announce::Byebye => None,
        };
        let frames = announce_frames(ctx, location.as_deref(), kind);
        // SAFETY: `raw` 由调用方持有的已绑定套接字，本函数不关闭它。
        if let Err(err) = unsafe { set_egress(raw, ip) } {
            append_verbose_log(&format!("[dlna] 指定组播出口失败({}): {err}", row.address));
            continue;
        }
        for frame in &frames {
            if let Err(err) = sock.send_to(frame.as_bytes(), dst).await {
                append_verbose_log(&format!("[dlna] 通告发送失败({}): {err}", row.address));
            }
        }
    }
}

/// 判据：tick 内重新枚举并做网卡 diff——新出现的加组、消失的退组，返回之后的集合。
/// ✓ 枚举失败（Win32 抖动 / 阻塞任务被打断）⇒ 保持上一次集合并照常通告，✗ 不得把「一次
///   取不到数」做成「拆掉组播」：那会让本来能用的网卡也搜不到本机。
/// ✓ 枚举成功但候选为空 ⇒ 同样保持上一次集合；「该不该停服」是装配层的判定，本模块无权
///   改相位（状态机只有一个写者）。
/// 位置：运行期网卡集合的变更点只在本函数。
async fn refresh_interfaces(
    sock: &UdpSocket,
    ctx: &SsdpContext,
    prev: &[LanInterface],
) -> Vec<LanInterface> {
    let rows = match tokio::task::spawn_blocking(network::enumerate).await {
        Ok(Ok(list)) => active_rows(&list, &ctx.interface_id),
        Ok(Err(err)) => {
            append_log(&format!("[dlna] 周期重查网卡失败: {}", err.code));
            prev.to_vec()
        }
        Err(err) => {
            append_log(&format!("[dlna] 周期重查任务未跑成: {err}"));
            prev.to_vec()
        }
    };
    if rows.is_empty() {
        return prev.to_vec();
    }
    let raw = handle(sock.as_raw_socket());
    for gone in prev
        .iter()
        .filter(|row| !rows.iter().any(|r| same_row(r, row)))
    {
        if let Ok(ip) = gone.address.parse::<Ipv4Addr>() {
            // 忽略理由：退组失败最坏的后果是继续收一张已消失网卡上的组播包，而网卡消失时
            //   系统自己会清掉成员关系 ⇒ 无用户可见后果。
            if let Err(err) = unsafe { membership(raw, ip, false) } {
                append_verbose_log(&format!("[dlna] 退出组播失败({}): {err}", gone.address));
            }
        }
    }
    for fresh in rows
        .iter()
        .filter(|row| !prev.iter().any(|r| same_row(r, row)))
    {
        if let Ok(ip) = fresh.address.parse::<Ipv4Addr>() {
            if let Err(err) = unsafe { membership(raw, ip, true) } {
                append_log(&format!(
                    "[dlna] 新网卡 {} 加入组播失败: {err}",
                    fresh.address
                ));
            }
        }
    }
    rows
}

/// SSDP 腿主循环：起线 3 连发 alive → 应答 M-SEARCH → 每 `ALIVE_INTERVAL_SECS` 做网卡
///   diff 并重发 alive。
/// ✓ 退出只由 `stop` 决定，且本函数**不发 byebye**：停服 / 停开关 / 退出与「改名重宣」都要
///   自己排 byebye 与 alive 的先后，塞进循环里就没法调顺序。
/// ✓ 起线时的组播成员关系由 `open_socket` 建好，diff 的初值与它同一套取数口径（同一个
///   `active_rows`）；⚠ 起线时单张网卡加组失败不在本循环里重试——那张网卡换过 IP 或整条腿
///   重启才会再加组，标准级日志留下的是这件事的唯一线索。
pub async fn run_ssdp(
    sock: Arc<UdpSocket>,
    ctx: Arc<SsdpContext>,
    mut stop: watch::Receiver<bool>,
) {
    let mut rows = active_rows(&ctx.interfaces, &ctx.interface_id);
    let mut tasks: JoinSet<()> = JoinSet::new();

    for round in 0..ALIVE_BURST_ROUNDS {
        if stop_requested(&stop) {
            return;
        }
        broadcast(&sock, &ctx, &rows, Announce::Alive).await;
        if round + 1 < ALIVE_BURST_ROUNDS && wait_gap(ALIVE_BURST_GAP, &mut stop).await {
            return;
        }
    }

    let period = announce_period();
    let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    // ✓ 漏跳按 Delay 顺延（口径同局域网腿的重查计时器）：一次枚举被拖慢时不该补发一串通告。
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            biased;
            _ = wait_stop(&mut stop) => break,
            _ = ticker.tick() => {
                let next = refresh_interfaces(&sock, &ctx, &rows).await;
                rows = next;
                broadcast(&sock, &ctx, &rows, Announce::Alive).await;
            }
            got = recv_frame(&sock) => match got {
                Ok((frame, peer)) => queue_search(&mut tasks, &sock, &ctx, &rows, &frame, peer),
                Err(err) => {
                    append_log(&format!("[dlna] 组播接收失败: {err}"));
                    tokio::time::sleep(READ_ERROR_BACKOFF).await;
                }
            }
        }
    }
    // ✓ 收尾只回收延迟任务、不再发任何东西：`shutdown` 会取消尚未发出的应答，而「停服之后
    //   还冒出一条应答」会让控制点把已经下线的设备重新放回列表。
    tasks.shutdown().await;
}

/// 判据：停服 / 停开关 / 退出前对**当前**网卡集合发一轮 byebye（六条 USN 各一条）。
/// ✓ 能重新枚举就按最新集合发（睡眠期间可能换过网卡），取不到或为空时回落到起线集合；
///   ✗ 不得因为枚举失败就不发——控制点端要抱满 `max-age`（1800s）才把设备从列表里抹掉。
/// 依据：`send_to` 只保证数据进系统发送缓冲，故调用方的关停次序必须 byebye 在前、
///   关套接字在最后（中间几步就是包离开的窗口）。
/// 位置：退出腿的通告出口；帧构造与 alive 同源（见 `notify_frame`）。
pub async fn byebye(sock: &UdpSocket, ctx: &SsdpContext) {
    let fallback = || active_rows(&ctx.interfaces, &ctx.interface_id);
    let rows = match tokio::task::spawn_blocking(network::enumerate).await {
        Ok(Ok(list)) => {
            let rows = active_rows(&list, &ctx.interface_id);
            if rows.is_empty() {
                fallback()
            } else {
                rows
            }
        }
        // 两条失败腿同档：枚举没跑成时，比起线集合是唯一还发得出通告的网卡清单。
        Ok(Err(err)) => {
            append_log(&format!("[dlna] byebye 前重查网卡失败: {}", err.code));
            fallback()
        }
        Err(err) => {
            append_log(&format!("[dlna] byebye 前重查任务未跑成: {err}"));
            fallback()
        }
    };
    broadcast(sock, ctx, &rows, Announce::Byebye).await;
}

// ── 测试 ────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, address: &str, prefix_len: u8, metric: u32) -> LanInterface {
        LanInterface {
            id: id.to_string(),
            name: id.to_string(),
            address: address.to_string(),
            prefix_len,
            metric,
            physical: true,
        }
    }

    fn sample_ctx() -> SsdpContext {
        SsdpContext {
            udn: "uuid:aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee".to_string(),
            port: 17891,
            bootid: 7,
            interface_id: String::new(),
            interfaces: Vec::new(),
        }
    }

    /// 判据：请求行与头名大小写乱写、`ST:` 后无空格、整帧只用 LF 换行都必须照常解析出
    ///   ST 与 MX；`MAN` 缺席不拒。
    /// 可证伪：把 `eq_ignore_ascii_case` 换成 `==` ⇒ 前两组转红；去掉值的 `trim()` ⇒ 带空格
    ///   的 `ST: ssdp:all` 转红；把切行写死成只认 `\r\n` ⇒ LF 帧那组转红。
    #[test]
    fn search_headers_are_case_insensitive() {
        let req = parse_search(
            b"M-SEARCH * HTTP/1.1\r\n\
               hoSt: 239.255.255.250:1900\r\n\
               MAN: \"ssdp:discover\"\r\n\
               st: ssdp:all\r\n\
               MX: 2\r\n\
               \r\n",
        )
        .expect("大小写乱写的头必须解析成功");
        assert_eq!(req.st, "ssdp:all");
        assert_eq!(req.mx, Some(2));

        let tight =
            parse_search(b"m-SEARCH * http/1.1\r\nMAN: \"ssdp:discover\"\r\nST:ssdp:all\r\n\r\n")
                .expect("小写请求行与冒号后无空格的头都要认");
        assert_eq!(tight.st, "ssdp:all");
        assert_eq!(tight.mx, None, "MX 缺席就是不延迟");

        let lf = parse_search(b"M-SEARCH * HTTP/1.1\nST: upnp:rootdevice\n\n")
            .expect("只用 LF 换行的帧也要认");
        assert_eq!(lf.st, "upnp:rootdevice");

        let no_man =
            parse_search(b"M-SEARCH * HTTP/1.1\r\nST: ssdp:all\r\n\r\n").expect("MAN 缺席不拒");
        assert_eq!(no_man.st, "ssdp:all");
    }

    /// 判据：`NOTIFY`（别家设备的通告）、缺 ST、`MAN` 不是 discover、解不出请求行与含非法
    ///   字节的帧一律不应答且不 panic。
    /// 可证伪：删掉请求行的方法判定 ⇒ 第一条转红；把「ST 为空即拒」那条腿放开 ⇒ 第二条转红；
    ///   删掉 MAN 的 discover 腿 ⇒ 第三条转红；末条钉「非法字节不 panic」——把它换成
    ///   `str::from_utf8()?` 的写法在本机是同样的 None，但真实风险是 panic 打挂整条读腿。
    #[test]
    fn non_search_frames_are_dropped() {
        assert!(parse_search(
            b"NOTIFY * HTTP/1.1\r\nNT: upnp:rootdevice\r\nNTS: ssdp:alive\r\n\r\n"
        )
        .is_none());
        assert!(
            parse_search(b"M-SEARCH * HTTP/1.1\r\nMAN: \"ssdp:discover\"\r\n\r\n").is_none(),
            "没有 ST 就无从决定答哪条目标"
        );
        assert!(parse_search(
            b"M-SEARCH * HTTP/1.1\r\nMAN: \"ssdp:bogus\"\r\nST: ssdp:all\r\n\r\n"
        )
        .is_none());
        assert!(parse_search(b"garbage bytes without a request line").is_none());
        assert!(
            parse_search(&[0xff, 0xfe, 0x00, b'M']).is_none(),
            "非法 UTF-8 不得 panic"
        );
    }

    /// 判据：目标集恰好六条且顺序固定；USN 一律 `<UDN>::<ST>`，只有 UDN 自己那条不带后缀；
    ///   `ssdp:all`（乱写大小写）命中六条，单条 ST 命中一条，别人的目标串零条。
    /// 可证伪：删掉任一服务类型 ⇒ 第一组与 `ssdp:all` 那条转红；漏掉 `::` ⇒ USN 形态转红；
    ///   删掉 `matched_targets` 的 `ssdp:all` 腿 ⇒ 第三条转红。
    #[test]
    fn target_set_is_six_usns() {
        let rows = targets("uuid:abc");
        assert_eq!(rows.len(), 6);
        let sts: Vec<&str> = rows.iter().map(|t| t.st.as_str()).collect();
        assert_eq!(
            sts,
            [
                ST_ROOTDEVICE,
                "uuid:abc",
                DEV_DMR,
                SVC_AVT,
                SVC_RCS,
                SVC_CMS
            ]
        );
        assert_eq!(rows[0].usn, "uuid:abc::upnp:rootdevice");
        assert_eq!(rows[1].usn, "uuid:abc", "UDN 自身的 USN 不带 :: 后缀");
        assert_eq!(rows[2].usn, format!("uuid:abc::{DEV_DMR}"));

        let all = Search {
            st: "SSDP:ALL".to_string(),
            mx: None,
        };
        assert_eq!(matched_targets(&all, &rows).len(), 6);
        let one = Search {
            st: SVC_AVT.to_string(),
            mx: None,
        };
        assert_eq!(matched_targets(&one, &rows).len(), 1);
        let other = Search {
            st: "urn:schemas-upnp-org:device:Light:1".to_string(),
            mx: None,
        };
        assert!(
            matched_targets(&other, &rows).is_empty(),
            "别人的设备类型不应答"
        );
    }

    /// 判据：LOCATION 必须换到**与来源同网段**的那张网卡；一张都不命中才按默认档兜；
    ///   没有候选网卡时不应答。
    /// 可证伪：把 `location_for` 写成恒取 `rows[0]` ⇒ 「10.0.0.5」那条转红（样本刻意把命中行
    ///   放在末位）；把同网段判定换成「前三段相同」⇒ `/16` 那条转红；删掉默认档兜底腿 ⇒
    ///   「8.8.8.8」那条转红。
    #[test]
    fn location_follows_the_peer_subnet() {
        let rows = vec![
            row("eth", "192.168.1.10", 24, 25),
            row("wlan", "10.0.0.9", 16, 30),
        ];
        let from_wlan: IpAddr = "10.0.0.5".parse().unwrap();
        let got = location_for(&rows, from_wlan, 17891).expect("有候选网卡就得给得出 LOCATION");
        assert!(got.contains("10.0.0.9"), "异网段来源必须换网卡: {got}");
        assert_eq!(got, format!("http://10.0.0.9:17891{DESC_PATH}"));

        let from_eth: IpAddr = "192.168.1.77".parse().unwrap();
        assert!(location_for(&rows, from_eth, 17891)
            .expect("ok")
            .contains("192.168.1.10"));

        let wide = vec![
            row("eth16", "172.20.5.5", 16, 25),
            row("wlan", "10.0.0.9", 24, 30),
        ];
        let off_third_octet: IpAddr = "172.20.99.1".parse().unwrap();
        assert!(
            location_for(&wide, off_third_octet, 17891)
                .expect("ok")
                .contains("172.20.5.5"),
            "/16 段下第三段不同也算同网段"
        );

        let stranger: IpAddr = "8.8.8.8".parse().unwrap();
        let fallback = location_for(&rows, stranger, 17891).expect("ok");
        assert!(
            fallback.contains("192.168.1.10"),
            "谁都不命中时按默认档（实体优先、跃点最小）兜: {fallback}"
        );
        assert!(location_for(&[], stranger, 17891).is_none());
    }

    /// 判据：MX 在场 ⇒ 延迟 ∈ (0, MX]；MX 超上界 ⇒ 截到 5s；MX 缺席或为 0 ⇒ 无延迟；
    ///   同一 MX 的多次抽样不全相同（随机源真在生效）。
    /// 可证伪：删掉 `+ 1` ⇒ 下界断言转红（拿到 0ms）；删掉 `.min(MX_CAP_SECS)` ⇒ 上界那条转红；
    ///   把 `draw` 换成常量 ⇒ distinct 断言转红。
    #[test]
    fn mx_delay_stays_inside_the_window() {
        for mx in 1..=3u64 {
            let mut seen = std::collections::HashSet::new();
            for i in 0..64u32 {
                let draw = i.wrapping_mul(2_654_435_761);
                let gap = mx_delay(Some(mx), draw).expect("MX 在场必须有延迟");
                assert!(
                    gap > Duration::ZERO && gap <= Duration::from_secs(mx),
                    "MX {mx} 的延迟越界: {gap:?}"
                );
                seen.insert(gap);
            }
            assert!(seen.len() > 1, "MX {mx} 的延迟没有随机性");
        }
        let capped = mx_delay(Some(1800), 4_999).expect("ok");
        assert!(
            capped <= Duration::from_secs(MX_CAP_SECS),
            "上界未截: {capped:?}"
        );
        assert_eq!(mx_delay(Some(0), 12_345), None, "MX 0 就是立即应答");
        assert_eq!(mx_delay(None, 12_345), None, "没有 MX 就不延迟");
    }

    /// 判据：延迟真的落在应答路径上——虚拟时钟里从收到帧到任务收尾的耗时 ∈ (0, min(MX, 5)]。
    /// 可证伪：删掉任务里的 `sleep(gap)` ⇒ `elapsed > ZERO` 转红；删掉 MX 上界截断 ⇒
    ///   MX 9 那组的 `elapsed <= cap` 转红。
    #[tokio::test(start_paused = true)]
    async fn mx_delay_is_applied_before_the_reply() {
        for mx in [1u64, 3, 9] {
            let peer = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind peer");
            let answer = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind answer");
            answer.set_nonblocking(true).expect("set_nonblocking");
            let sock = Arc::new(UdpSocket::from_std(answer).expect("from_std"));
            let ctx = Arc::new(sample_ctx());
            let rows = vec![row("loop", "127.0.0.1", 8, 20)];
            let mut tasks = JoinSet::new();
            let frame = format!(
                "M-SEARCH * HTTP/1.1\r\nMAN: \"ssdp:discover\"\r\n\
                 ST: upnp:rootdevice\r\nMX: {mx}\r\n\r\n"
            );
            let start = tokio::time::Instant::now();
            queue_search(
                &mut tasks,
                &sock,
                &ctx,
                &rows,
                frame.as_bytes(),
                peer.local_addr().expect("peer addr"),
            );
            tasks
                .join_next()
                .await
                .expect("登记了一条应答")
                .expect("任务没 panic");
            let elapsed = start.elapsed();
            let cap = Duration::from_secs(mx.min(MX_CAP_SECS));
            assert!(
                elapsed > Duration::ZERO && elapsed <= cap,
                "MX {mx} 的实际延迟 {elapsed:?} 不在 (0, {cap:?}] 内"
            );
        }
    }

    /// 判据：单播送来的 M-SEARCH 必须真的把应答发回来源地址，且头里 ST/USN/LOCATION/BOOTID
    ///   齐活、LOCATION 用的是与来源同段那张网卡（样本刻意把它放在末位）。
    /// 可证伪：删掉 `BOOTID` 行 ⇒ 对应断言转红；把应答改成发往组播组 ⇒ 收不到帧而超时转红；
    ///   `location_for` 选错网卡 ⇒ LOCATION 断言转红；把目标集匹配写死成 `ssdp:all` ⇒
    ///   末条「只答命中的那一条」转红。
    #[tokio::test(start_paused = true)]
    async fn unicast_search_is_answered_to_the_source() {
        let peer = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind peer");
        peer.set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set_read_timeout");
        let answer = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind answer");
        answer.set_nonblocking(true).expect("set_nonblocking");
        let sock = Arc::new(UdpSocket::from_std(answer).expect("from_std"));
        let ctx = Arc::new(sample_ctx());
        let rows = vec![
            row("other", "10.9.9.9", 24, 40),
            row("loop", "127.0.0.1", 8, 50),
        ];
        let mut tasks = JoinSet::new();
        let frame = b"M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\n\
                      MAN: \"ssdp:discover\"\r\n\
                      ST: urn:schemas-upnp-org:service:AVTransport:1\r\n\r\n";
        queue_search(
            &mut tasks,
            &sock,
            &ctx,
            &rows,
            frame,
            peer.local_addr().expect("peer addr"),
        );
        tasks
            .join_next()
            .await
            .expect("登记了一条应答")
            .expect("任务没 panic");

        let mut buf = [0u8; 2048];
        let (len, from) = peer.recv_from(&mut buf).expect("应答必须回到来源地址");
        assert_eq!(
            from,
            sock.local_addr().expect("应答套接字地址"),
            "帧必须由本机那个应答套接字单播发出（组播组地址不可能作为源）"
        );
        let text = String::from_utf8_lossy(&buf[..len]).to_string();
        assert!(text.starts_with("HTTP/1.1 200 OK\r\n"), "{text}");
        assert!(text.contains(&format!("ST: {SVC_AVT}\r\n")), "{text}");
        assert!(
            text.contains(&format!("USN: {}::{SVC_AVT}\r\n", ctx.udn)),
            "{text}"
        );
        assert!(
            text.contains(&format!(
                "LOCATION: http://127.0.0.1:{}{DESC_PATH}\r\n",
                ctx.port
            )),
            "来源同段命中末位的 loop 行: {text}"
        );
        assert!(text.contains(&format!("BOOTID.UPNP.ORG: {}\r\n", ctx.bootid)));
        assert!(text.ends_with("Content-Length: 0\r\n\r\n"));
        assert!(!text.contains(SVC_RCS), "只答命中的那一条目标: {text}");
    }

    /// 判据：alive 的六帧各带 `CACHE-CONTROL: max-age=1800`、本机该网卡的 LOCATION、
    ///   `NTS: ssdp:alive`、`BOOTID.UPNP.ORG`、组播 HOST 与收尾空行；byebye 不带
    ///   CACHE-CONTROL 与 LOCATION 且 `NTS: ssdp:byebye`。
    /// 可证伪：把 alive 分支的条件写反 ⇒ 两组断言同时转红；删掉 BOOTID ⇒ 第五条转红；
    ///   删掉收尾空行 ⇒ 末条转红。
    #[test]
    fn announce_frames_split_alive_and_byebye() {
        let ctx = sample_ctx();
        let url = "http://10.0.0.9:17891/description.xml";
        let alive = announce_frames(&ctx, Some(url), Announce::Alive);
        assert_eq!(alive.len(), 6);
        for frame in &alive {
            assert!(frame.starts_with("NOTIFY * HTTP/1.1\r\n"));
            assert!(frame.contains(&format!("HOST: {SSDP_GROUP}:{SSDP_PORT}\r\n")));
            assert!(frame.contains(&format!(
                "CACHE-CONTROL: max-age={ANNOUNCE_MAX_AGE_SECS}\r\n"
            )));
            assert!(frame.contains(&format!("LOCATION: {url}\r\n")));
            assert!(frame.contains("NTS: ssdp:alive\r\n"));
            assert!(frame.contains(&format!("BOOTID.UPNP.ORG: {}\r\n", ctx.bootid)));
            assert!(frame.ends_with("Content-Length: 0\r\n\r\n"));
        }
        let uuid_rows = alive.iter().filter(|f| f.contains("NT: uuid:")).count();
        assert_eq!(uuid_rows, 1, "UDN 目标只该有一条");

        let gone = announce_frames(&ctx, None, Announce::Byebye);
        assert_eq!(gone.len(), 6);
        for frame in &gone {
            assert!(frame.contains("NTS: ssdp:byebye\r\n"));
            assert!(!frame.contains("CACHE-CONTROL"), "{frame}");
            assert!(!frame.contains("LOCATION"), "{frame}");
        }
        assert!(gone.iter().zip(alive.iter()).all(|(g, a)| g != a));
    }

    /// 判据：`interface_id` 命中枚举结果 ⇒ 只用那一张；非空但没命中 ⇒ 回落全部候选；
    ///   空串 ⇒ 全部候选；枚举为空 ⇒ 空集合（起线侧据此报 `no-interface`）。
    /// 可证伪：把「没命中就回落」写成「没命中就返回空」⇒ 第三条转红（服务直接起不来）；
    ///   把命中腿写成放行全部 ⇒ 第二条转红。
    #[test]
    fn configured_interface_falls_back_when_not_enumerated() {
        let rows = vec![
            row("guid-a", "192.168.1.10", 24, 25),
            row("guid-b", "10.0.0.9", 24, 30),
        ];
        assert_eq!(
            active_rows(&rows, "").len(),
            2,
            "自动档必须覆盖全部候选网卡"
        );
        let hit = active_rows(&rows, "guid-b");
        assert_eq!(hit.len(), 1);
        assert_eq!(hit[0].address, "10.0.0.9");
        assert_eq!(
            active_rows(&rows, "guid-gone").len(),
            2,
            "配置里的网卡换了必须回落自动档，而不是让服务起不来"
        );
        assert!(active_rows(&[], "guid-a").is_empty());
    }

    /// 判据：alive 周期不得超过通告有效期的一半（规范：重发间隔 ≤ `max-age` / 2）。
    /// 可证伪：周期取自 `announce_period()`（唯一取数点），任一侧被改成「周期大于有效期一半」
    ///   即转红。
    #[test]
    fn announce_period_stays_under_half_max_age() {
        let period = announce_period();
        let budget = Duration::from_secs(ANNOUNCE_MAX_AGE_SECS / 2);
        assert!(
            period <= budget,
            "重发周期 {period:?} 越过 max-age 的一半 {budget:?}"
        );
    }

    /// 判据：网卡 diff 的键是 `id` + `address`——前缀 / 跃点变化不动组播成员关系，
    ///   换 IP 或换网卡才算变化。
    /// 可证伪：把 `same_row` 写成只比 `id` ⇒ 第二条转红（换 IP 不再触发重加组）；
    ///   比进 `prefix_len` ⇒ 第三条转红。
    #[test]
    fn row_identity_keys_on_id_and_address() {
        let a = row("guid-a", "192.168.1.10", 24, 25);
        assert!(same_row(&a, &a));
        assert!(
            !same_row(&a, &row("guid-a", "192.168.1.11", 24, 25)),
            "换 IP 必须算变化：旧成员关系挂在已经不属于本机的地址上"
        );
        assert!(
            same_row(&a, &row("guid-a", "192.168.1.10", 16, 99)),
            "前缀与跃点变化不影响成员资格"
        );
        assert!(!same_row(&a, &row("guid-b", "192.168.1.10", 24, 25)));
    }

    /// 判据：三档起线失败都必须命中契约码表（未知码会被 `model::canonical_code` 静默归一，
    ///   写错字母没有编译错，只能逐档核对）。
    /// 可证伪：把 `code()` 任一分支的字面量改一个字母 ⇒ 两条断言双双转红。
    #[test]
    fn bind_errors_map_to_contract_codes() {
        use crate::dlna::model::{make_error, ERROR_CODES};
        let codes = [
            SsdpBindError::NoInterface.code(),
            SsdpBindError::NoMulticast.code(),
            SsdpBindError::Io(io::Error::from_raw_os_error(10_048)).code(),
        ];
        for code in codes {
            assert!(
                ERROR_CODES.contains(&code),
                "错误码 {code} 不在 model::ERROR_CODES 里"
            );
            assert_eq!(make_error(code).code, code, "{code} 被归一了");
        }
        let distinct: std::collections::HashSet<&str> = codes.iter().copied().collect();
        assert_eq!(distinct.len(), 3, "三档失败必须给得出三个不同的码");
    }
}
