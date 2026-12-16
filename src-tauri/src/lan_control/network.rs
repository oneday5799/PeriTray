//! 局域网控制的网卡枚举与访问策略：本机候选网卡、来源受限判定、默认网卡选择。
//!
//! 依赖：`model::{LanError, LanInterface}`（错误码表与网卡行契约的唯一来源）、
//!       `windows-sys` 的 IpHelper / Ndis / WinSock 三组绑定、`process::append_log`
//! 提供：`enumerate` / `is_private_v4` / `peer_allowed` / `host_allowed` / `origin_allowed` /
//!       `pick_default_interface`
//!
//! ✗ 本文件只做「取数 + 纯判定」：监听、握手、会话、响应一律归端点层与启停层。
//! ✓ `enumerate` 是阻塞 Win32 调用，只经 `spawn_blocking` 在子线程跑。
//! ✗ 不得在主线程与 `with_config*` 锁内调用它。
//! 依据：`GetAdaptersAddresses` 没有超时参数，要等 iphlpapi 把整张适配器表写完才返回；
//!   本模块自己不持任何锁，判定类四个入口都是入参的纯函数。
//!
//! ✓ 死代码豁免逐条挂（口径同 `model` 文件头）：只挂本文件内暂无消费点的 pub 项。
//! 位置：回收条件 = 端点层与启停层接线后逐条摘除豁免。

use std::ffi::CStr;
use std::net::{IpAddr, Ipv4Addr};

use windows_sys::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_SUCCESS};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    GetAdaptersAddresses, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST,
    GET_ADAPTERS_ADDRESSES_FLAGS, IF_TYPE_ETHERNET_CSMACD, IF_TYPE_IEEE80211,
    IP_ADAPTER_ADDRESSES_LH, IP_ADAPTER_UNICAST_ADDRESS_LH,
};
use windows_sys::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows_sys::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN, SOCKET_ADDRESS};

use crate::lan_control::model::{LanError, LanInterface};
use crate::process::append_log;

// ── 常量 ────────────────────────────────────────────────

/// Host / Origin 缺省端口。✓ 头里没有显式端口时按它参与比较。
/// ✗ 不得理解成「缺端口就放行」——`Host: 192.168.1.10` 在 17890 端口上必须判不等。
/// 依据：本服务只有 http（无 TLS），RFC 9110 §4.2 把 http URI 的默认端口定为 80；缺省即放行
///   会留下「只改 Host、不改端口」的 DNS 重绑定通路，那正是本模块要堵的那一类。
const HTTP_DEFAULT_PORT: u16 = 80;

/// 枚举缓冲区的初始字节数 = 15000。
/// 依据：`GetAdaptersAddresses` 官方建议的首次上界；本机实测（WLAN + vEthernet 虚拟交换机
///   两张候选，另有多张被过滤掉的适配器）15000 字节首趟即返回 `ERROR_SUCCESS`，一趟到位。
const INITIAL_BUF_BYTES: usize = 15_000;

/// 缓冲区增长重试上限 = 4 趟。
/// 依据：每趟按 `max(所需, 2×当前)` 严格翻倍，四趟的字节上界 = 15000×8 = 120000；本机
///   缓冲区不足时系统回写的所需长度是 16383 字节（页对齐的粗估，与适配器张数不成比例），
///   涨一趟即 30000 足够——再多趟仍不满就是枚举本身出了问题，按失败处理。
///   有界重试同时挡住「系统每趟报回同样的所需长度」把循环钉死这一形态。
const ENUM_BUF_TRIES: u32 = 4;

/// `GetAdaptersAddresses` 的取数开关：只跳本模块不读的三条链（anycast / multicast / DNS 服务器）。
/// ✗ 不得把 `GAA_FLAG_SKIP_FRIENDLY_NAME` 或进去：`LanInterface.name` 取的就是节点的
///   `FriendlyName`，带上它每一行显示名都会变成空串（界面上就是「无名网卡」）。
/// 依据：`LanInterface` 要显示名，而这三条链的产物本模块一处都不读，跳过即不分配、不填充。
/// 位置：枚举 flags 只在此处拼装。
const GAA_FLAGS: GET_ADAPTERS_ADDRESSES_FLAGS =
    GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;

// ── 私网判定 ────────────────────────────────────────────

/// 判据：私网 = RFC1918 三段（10/8、172.16/12、192.168/16），其余地址段一律不算。
/// 依据：169.254/16 是 APIPA 自动私有地址（无路由，仅本地链路可达）、127/8 是回环、
///   0/8 是「本机」占位、100.64/10 是运营商级 NAT 保留段——四者都不是「同网段设备经浏览器
///   控制本机」所依赖的可路由私有段；段边界即 172.16~172.31（12 位前缀 ⇒ 低 4 位可选，
///   16 + 15 = 31）。
/// 位置：本函数是私网判定的唯一实现点，`enumerate` 过滤与 `pick_default_interface` 都从它取数。
#[allow(dead_code)]
pub fn is_private_v4(ip: &Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 10 || (o[0] == 172 && (16..=31).contains(&o[1])) || (o[0] == 192 && o[1] == 168)
}

// ── 对端来源判定 ────────────────────────────────────────

/// 判据：对端与 `bound` 同网段才放行——按 `bound.address + prefix_len` 折掩码比网络号。
/// ✗ 不得比「前三段字符串相同」：/23 与 /16 这类前缀下第三段本就允许不同。
/// ✓ `prefix_len` 越界（= 0 或 > 32）一律拒绝且不 panic：它是 `u8`，`32 - prefix_len`
///   在 > 32 时移位越界（debug 构建直接 panic）、在 = 0 时退化成「整段网络都算同网段」。
/// ✓ IPv6 对端一律拒绝，含 `allow_loopback = true` 的注入路径。
/// 依据：本服务只绑 IPv4，v6 连接不可能落在 `bound` 的 v4 网段里；掩码比较是 IPv4 子网
///   判定的定义式，`prefix_len ∈ 1..=32` 时移位量 ∈ 0..=31 恒合法。
/// 位置：`allow_loopback` 只服务测试注入（真机对端不会是回环），生产路径恒传 false。
#[allow(dead_code)]
pub fn peer_allowed(peer: IpAddr, bound: &LanInterface, allow_loopback: bool) -> bool {
    let IpAddr::V4(peer_v4) = peer else {
        return false;
    };
    if allow_loopback && peer_v4.is_loopback() {
        return true;
    }
    let Ok(bound_v4) = bound.address.parse::<Ipv4Addr>() else {
        return false;
    };
    let prefix = u32::from(bound.prefix_len);
    if prefix == 0 || prefix > 32 {
        return false;
    }
    let mask = u32::MAX << (32 - prefix);
    u32::from(peer_v4) & mask == u32::from(bound_v4) & mask
}

// ── Host 与 Origin 判定 ─────────────────────────────────

/// 判据：把 `host[:port]` 拆成 (host, port)，缺端口按 `default_port` 计；解析不了返回 None。
/// ✗ 带 `@`（userinfo）、`/ ? #`（路径 / 查询 / 片段）、`[` `]`（IPv6 字面量）、`\`、空白、
///   多枚 `:` 的形态一律返回 None ⇒ 调用侧 fail-closed 拒绝。
/// ✓ 端口只接受规范十进制形态（多位时不得以 0 开头）。
/// 依据：本服务只绑 IPv4，合法 Host 只有「点分十进制[:端口]」一种形态；浏览器与本机
///   http 客户端发出的端口恒是规范形态，而 `u16::from_str` 接受前导零（"017890" = 17890），
///   不显式判就会让「同一端口的两种写法」进入比较口径——非规范形态只可能来自手搓请求。
///   先在这里拒掉畸形串，同一畸形串就不会在 Host 与 Origin 两条腿里各被解释一遍。
/// 位置：本模块拆分 `host[:port]` 的唯一实现点。
fn split_authority(raw: &str, default_port: u16) -> Option<(&str, u16)> {
    if raw.is_empty()
        || raw.contains('@')
        || raw.contains('/')
        || raw.contains('?')
        || raw.contains('#')
        || raw.contains('[')
        || raw.contains(']')
        || raw.contains('\\')
        || raw.chars().any(char::is_whitespace)
    {
        return None;
    }
    match raw.split_once(':') {
        None => Some((raw, default_port)),
        Some((host, port)) => {
            if host.is_empty() || port.is_empty() || port.contains(':') {
                return None;
            }
            if port.len() > 1 && port.starts_with('0') {
                return None;
            }
            Some((host, port.parse().ok()?))
        }
    }
}

/// 判据：主机部分必须能解析成 IPv4 且与 `bound_ip` **按地址相等**，端口必须等于 `port`。
/// 依据：按地址比而不是按字符串比，让前导零、空白、方括号一类变形全部走拒绝腿；
///   `bound_ip` 自己解析不了（配置被手改成非法值）⇒ 直接拒，不放行任何请求。
fn same_v4_authority(raw: &str, bound_ip: &str, port: u16, default_port: u16) -> bool {
    let Some((host, head_port)) = split_authority(raw, default_port) else {
        return false;
    };
    let Ok(peer) = host.parse::<Ipv4Addr>() else {
        return false;
    };
    let Ok(bound) = bound_ip.parse::<Ipv4Addr>() else {
        return false;
    };
    peer == bound && head_port == port
}

/// 判据：Host 头只接受「绑定 IP」与「绑定 IP:绑定端口」两种形态，缺显式端口按 80 参与比较。
/// ✗ 不得放行别名（`localhost` / 机器名 / 前导零形态）：别名一旦按名字解析，同机浏览器就能
///   绕过「服务绑在非回环网卡」这条边界。
/// 位置：缺省端口口径见 `HTTP_DEFAULT_PORT`，拆分口径见 `split_authority`。
#[allow(dead_code)]
pub fn host_allowed(host: &str, bound_ip: &str, port: u16) -> bool {
    same_v4_authority(host, bound_ip, port, HTTP_DEFAULT_PORT)
}

/// 判据：Origin 必须是 `http://` + 绑定 IP + 绑定端口；scheme 只认精确小写 `http`。
/// ✗ `null`、`https`、带路径 / 查询 / 片段、跨端口一律拒绝。
/// ✓ Origin 头缺失由调用侧按方法分流：GET 放行、写请求拒绝。
/// ✗ 不得在本函数里造 `Option` 语义（入参是 `&str`，缺省与空串在这里无法区分）。
/// 依据：浏览器序列化 Origin 时 scheme 恒小写（平台事实），大写形态只可能来自手搓请求；
///   规范里 Origin 不含路径，带路径的串同样按伪造串拒。
#[allow(dead_code)]
pub fn origin_allowed(origin: &str, bound_ip: &str, port: u16) -> bool {
    let Some(rest) = origin.strip_prefix("http://") else {
        return false;
    };
    same_v4_authority(rest, bound_ip, port, HTTP_DEFAULT_PORT)
}

// ── 默认网卡选择 ────────────────────────────────────────

/// 判据：默认网卡 = 私网 ∧ 前缀可用（1..=32）∧ 指标最小者；指标并列按 `id` 字典序取首个。
/// 依据：`Ipv4Metric` 是系统路由表算好的跃点数，越小越优先，与界面「本机走哪张网卡出网」
///   同源；字典序兜并列是为了**可复现**——枚举顺序由系统决定，同一台机器两次调用可能不同序。
/// 位置：默认档判定只在此处，✗ 界面侧不得再写一套排序。
#[allow(dead_code)]
pub fn pick_default_interface(list: &[LanInterface]) -> Option<LanInterface> {
    list.iter()
        .filter(|row| {
            let usable_prefix = (1..=32).contains(&row.prefix_len);
            usable_prefix
                && row
                    .address
                    .parse::<Ipv4Addr>()
                    .is_ok_and(|ip| is_private_v4(&ip))
        })
        .min_by(|a, b| a.metric.cmp(&b.metric).then_with(|| a.id.cmp(&b.id)))
        .cloned()
}

// ── 网卡枚举 ────────────────────────────────────────────

/// 判据：指针按结构体解引用前必须同时满足「整块落在缓冲区内」与「满足该结构对齐」。
/// 依据：缓冲区块首按 `u64` 分配（8 对齐），但节点偏移由系统写入；对齐不成立时
///   `&*(p as *const T)` 本身就是未定义行为——编译器有权假设引用是对其的。
/// 位置：本模块所有边界检查的唯一口径。
fn span_ok<T>(ptr: usize, base: usize, end: usize) -> bool {
    ptr >= base
        && ptr.is_multiple_of(std::mem::align_of::<T>())
        && ptr
            .checked_add(std::mem::size_of::<T>())
            .is_some_and(|stop| stop <= end)
}

/// 判据：UTF-16 串指针 → owned String，扫描止步于 NUL **或**缓冲区末（先到者）。
/// ✗ 不得改写成 `windows_sys::core::from_wide`：0.61.2 的 `core` 模块不导出它（实测该目录
///   只有 `mod.rs` 与 `literals.rs`），按 windows-core 的印象写会直接编译失败。
/// 依据：缺终止符的畸形数据会让无界扫描读出块外，那是未定义行为而不是「返回空串」；
///   `from_utf16_lossy` 把孤立代理对替换成 U+FFFD，✗ 不用 `from_utf16` 的 Err 分支——
///   网卡名里有半个代理对不该让整张网卡从候选表里消失。
/// 位置：本模块宽字符字段（`FriendlyName` / `Description`）的唯一转换点，写法与本仓
///   `app_icon.rs` 的注册表取名、`audio_policy.rs` 的端点别名同源。
fn wide_to_string(ptr: *const u16, base: usize, end: usize) -> String {
    if !span_ok::<u16>(ptr as usize, base, end) {
        return String::new();
    }
    let mut len = 0usize;
    while span_ok::<u16>(ptr as usize + len * 2, base, end) && unsafe { *ptr.add(len) } != 0 {
        len += 1;
    }
    unsafe { String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len)) }
}

/// 判据：ANSI（`PSTR`）串指针 → owned String，同样受缓冲区末约束。
/// 依据：`CStr::from_ptr` 自己不做边界检查，必须先确认缓冲区里确实有一个终止 NUL 才调它；
///   找不到终止符 ⇒ 返回空串，由 `id` 非空判据把这一行丢掉（fail-closed 方向）。
/// 位置：`AdapterName` 的唯一转换点。
fn ansi_to_string(ptr: *const u8, base: usize, end: usize) -> String {
    if !span_ok::<u8>(ptr as usize, base, end) {
        return String::new();
    }
    let mut len = 0usize;
    while span_ok::<u8>(ptr as usize + len, base, end) && unsafe { *ptr.add(len) } != 0 {
        len += 1;
    }
    if span_ok::<u8>(ptr as usize + len, base, end) {
        unsafe { CStr::from_ptr(ptr as *const std::ffi::c_char) }
            .to_string_lossy()
            .into_owned()
    } else {
        String::new()
    }
}

/// 一个适配器节点的 owned 快照。
/// ✓ 除 `next` 与 `unicast` 两枚链指针外全是 owned / Copy：节点整体在 `unsafe` 块里拷成
///   栈副本，出块后只读副本与栈上字符串，不再解引用原指针。
struct AdapterHead {
    next: *const IP_ADAPTER_ADDRESSES_LH,
    unicast: *const IP_ADAPTER_UNICAST_ADDRESS_LH,
    up: bool,
    link_kind: bool,
    metric: u32,
    id: String,
    friendly: String,
    description: String,
}

/// 判据：单播链上第一个「私网 ∧ 前缀 ∈ 1..=32」的 IPv4；非 v4 族与非私网地址继续往下找。
/// 依据：`OnLinkPrefixLength` 是 `u8`，> 32 时下游 `32 - prefix_len` 会移位越界、= 0 时
///   掩码退化，两者都不是能展示给用户的有效行；本函数是 `LanInterface` 各字段的唯一生产构造点，
///   所以「行可用」的判定必须在这里一次做完，✗ 不得留给调用侧兜。
fn first_private_v4(
    mut cur: *const IP_ADAPTER_UNICAST_ADDRESS_LH,
    base: usize,
    end: usize,
) -> Option<(Ipv4Addr, u8)> {
    while span_ok::<IP_ADAPTER_UNICAST_ADDRESS_LH>(cur as usize, base, end) {
        let node = unsafe { *cur };
        if let Some(ip) = v4_of(&node.Address, base, end) {
            let usable_prefix = (1..=32).contains(&node.OnLinkPrefixLength);
            if usable_prefix && is_private_v4(&ip) {
                return Some((ip, node.OnLinkPrefixLength));
            }
        }
        cur = node.Next as *const IP_ADAPTER_UNICAST_ADDRESS_LH;
    }
    None
}

/// 判据：只有 `sa_family == AF_INET` 且 `iSockaddrLength` 够放整块 `SOCKADDR_IN` 时才按 v4 取址。
/// 依据：四个八位组从 `S_un_b` 逐字节取，✗ 不读 `S_addr` 再换算——`S_addr` 是网络序 `u32`，
///   本机小端下「当成主机序用」会把地址反转（192.168.1.10 变 10.1.168.192），是一类静默缺陷。
fn v4_of(sa: &SOCKET_ADDRESS, base: usize, end: usize) -> Option<Ipv4Addr> {
    let ptr = sa.lpSockaddr as usize;
    if !span_ok::<SOCKADDR_IN>(ptr, base, end)
        || sa.iSockaddrLength < std::mem::size_of::<SOCKADDR_IN>() as i32
    {
        return None;
    }
    let sin = unsafe { &*(ptr as *const SOCKADDR_IN) };
    if sin.sin_family != AF_INET {
        return None;
    }
    let b = unsafe { sin.sin_addr.S_un.S_un_b };
    Some(Ipv4Addr::new(b.s_b1, b.s_b2, b.s_b3, b.s_b4))
}

/// 判据：遍历 `Next` 链时每个节点都必须整体落在缓冲区内，越界即停止收行。
/// ✓ `id` 取 `AdapterName`（GUID 串）且必须非空，空 id 的行直接丢掉。
/// ✗ 不得拿显示名当 `id` 持久化：改适配器名或换驱动就换了一串，配置里选的网卡会静默失效。
/// 依据：链由系统写在同一块缓冲区内，`Next` 一旦被改写成野值，无界遍历是未定义行为而不是
///   「少几行网卡」；GUID 串是系统跨重启稳定的适配器标识，显示名不是。
/// 位置：缓冲区 → `LanInterface` 行的唯一取数点（显示名口径见 `name_of`）。
fn rows_in_buffer(buf: &[u64]) -> Vec<LanInterface> {
    let base = buf.as_ptr() as usize;
    let end = base + std::mem::size_of_val(buf);
    let mut rows: Vec<LanInterface> = Vec::new();
    let mut cur = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
    while span_ok::<IP_ADAPTER_ADDRESSES_LH>(cur as usize, base, end) {
        let node = unsafe { *cur };
        let head = AdapterHead {
            next: node.Next as *const IP_ADAPTER_ADDRESSES_LH,
            unicast: node.FirstUnicastAddress as *const IP_ADAPTER_UNICAST_ADDRESS_LH,
            up: node.OperStatus == IfOperStatusUp,
            link_kind: node.IfType == IF_TYPE_ETHERNET_CSMACD || node.IfType == IF_TYPE_IEEE80211,
            metric: node.Ipv4Metric,
            id: ansi_to_string(node.AdapterName as *const u8, base, end),
            friendly: wide_to_string(node.FriendlyName, base, end),
            description: wide_to_string(node.Description, base, end),
        };
        if !head.id.is_empty() && head.up && head.link_kind {
            if let Some((ip, prefix_len)) = first_private_v4(head.unicast, base, end) {
                rows.push(LanInterface {
                    id: head.id.clone(),
                    name: name_of(head.friendly, head.description, head.id),
                    address: ip.to_string(),
                    prefix_len,
                    metric: head.metric,
                });
            }
        }
        cur = head.next;
    }
    rows
}

/// ✓ 显示名回落链 FriendlyName → Description → id，「行的 `name` 非空」由此保证。
/// 依据：MSDN 对 `IP_ADAPTER_ADDRESSES_LH.FriendlyName` 写明「调用方权限不足时该字段是空串」
///   （以受限令牌 / 模拟令牌运行时就会出现），留 `id` 兜底好过让界面出现无名网卡。
/// 位置：本模块显示名口径的唯一实现点。
fn name_of(friendly: String, description: String, id: String) -> String {
    if !friendly.is_empty() {
        friendly
    } else if !description.is_empty() {
        description
    } else {
        id
    }
}

/// 枚举带私网 IPv4 的候选网卡（阻塞 Win32 调用，线程判据见文件头）。
/// ✓ 过滤条件全部在此：`OperStatus == IfOperStatusUp` ∧
///   `IfType ∈ {IF_TYPE_ETHERNET_CSMACD, IF_TYPE_IEEE80211}` ∧ 单播链上有「私网 + 前缀可用」
///   的 IPv4 ∧ `id` 非空。
/// ✗ 不得把 `IfType` 当成「物理网卡」的证据：以太网类型同样命中虚拟网卡与移动热点适配器
///   （Hyper-V / WinNAT / 热点适配器在真机上就会出现在表里），所以界面允许用户手选网卡，
///   默认档只是给一个可用起点。
/// ✓ 两趟取长：首趟 `ERROR_BUFFER_OVERFLOW` 时按回写的所需长度重配缓冲区，只有
///   `ERROR_SUCCESS` 才继续解析；其余错误码（含重试用尽）一律记日志后归
///   `interface-enum-failed`。
/// 位置：`LanInterface` 行的唯一生产构造点。
#[allow(dead_code)]
pub fn enumerate() -> Result<Vec<LanInterface>, LanError> {
    // `Vec<u64>` 而非 `Vec<u8>`：`vec![0u8; n]` 的堆块对齐按 u8 取（标准不保证 8 对齐），
    // 而适配器节点含 8 字节对齐成员；u64 元素让块首必然 8 对齐，零初始化也一并给出。
    let mut words = INITIAL_BUF_BYTES.div_ceil(std::mem::size_of::<u64>());
    // 初值取 `ERROR_BUFFER_OVERFLOW`：循环只有「重试用尽」这一条路走到循环外且没被
    // `break` 截断，那时最后一次返回本来就是它；写成 `ERROR_SUCCESS` 会让
    // `ENUM_BUF_TRIES = 0` 这类改动变成「返回空表的成功」。
    let mut last_rc = ERROR_BUFFER_OVERFLOW;
    for _ in 0..ENUM_BUF_TRIES {
        let mut buf: Vec<u64> = vec![0u64; words];
        let mut size = (words * std::mem::size_of::<u64>()) as u32;
        last_rc = unsafe {
            GetAdaptersAddresses(
                AF_INET as u32,
                GAA_FLAGS,
                std::ptr::null(),
                buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH,
                &mut size,
            )
        };
        if last_rc == ERROR_SUCCESS {
            return Ok(rows_in_buffer(&buf));
        }
        if last_rc != ERROR_BUFFER_OVERFLOW {
            break;
        }
        // 第二趟的所需长度由系统写回 `size`；再取 `2×当前` 保证严格增长。
        let need = (size as usize).div_ceil(std::mem::size_of::<u64>()).max(1);
        words = need.max(words.saturating_mul(2));
    }
    Err(enum_failed(last_rc))
}

/// 判据：枚举失败的唯一出口——原始 `WIN32_ERROR` 只进日志，✗ 不得进 `LanError` 上屏。
/// 位置：`interface-enum-failed` 的构造点只在此处（对账见
///   `network_error_codes_are_in_the_contract_table`）。
fn enum_failed(rc: u32) -> LanError {
    append_log(&format!(
        "[lan] 网卡枚举失败: GetAdaptersAddresses 返回 WIN32_ERROR={rc}"
    ));
    LanError::new("interface-enum-failed")
}

// ── 测试 ────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lan_control::model::ERROR_CODES;

    fn row(id: &str, address: &str, prefix_len: u8, metric: u32) -> LanInterface {
        LanInterface {
            id: id.to_string(),
            name: id.to_string(),
            address: address.to_string(),
            prefix_len,
            metric,
        }
    }

    /// 判据：对端放行按「绑定行地址 + 前缀」折出的网络号比较，与十进制分段无关。
    /// 依据：10.0.1.5/23 的掩码是 255.255.254.0 ⇒ 网络号 10.0.0.0，故 10.0.0.9 同段、
    ///   10.0.2.9 不同段；按「前三段相同」判会把 10.0.0.9 误拒（第三段 1 ≠ 0）。
    /// 可证伪：把比较换成 `octets()[..3]` 逐段相等 ⇒ `/23` 那条正向断言先转红（`/16` 同形态）。
    #[test]
    fn peer_policy_uses_prefix_not_octet_guessing() {
        let bound = row("eth", "192.168.1.10", 24, 25);
        assert!(peer_allowed("192.168.1.50".parse().unwrap(), &bound, false));
        assert!(!peer_allowed("10.0.0.5".parse().unwrap(), &bound, false));
        assert!(
            !peer_allowed("127.0.0.1".parse().unwrap(), &bound, false),
            "生产路径不放行回环"
        );
        assert!(
            peer_allowed("127.0.0.1".parse().unwrap(), &bound, true),
            "仅测试注入开关放行回环"
        );

        let wide = row("eth23", "10.0.1.5", 23, 30);
        assert!(
            peer_allowed("10.0.0.9".parse().unwrap(), &wide, false),
            "/23 下第三段允许不同"
        );
        assert!(!peer_allowed("10.0.2.9".parse().unwrap(), &wide, false));
        let sixteen = row("eth16", "172.20.5.5", 16, 30);
        assert!(
            peer_allowed("172.20.99.1".parse().unwrap(), &sixteen, false),
            "/16 下第二三段都允许不同"
        );
        assert!(!peer_allowed(
            "172.21.5.5".parse().unwrap(),
            &sixteen,
            false
        ));
    }

    /// 判据：`prefix_len` 越界（0 / 33 / 255）与 IPv6 对端一律拒绝，且不 panic。
    /// 依据：`prefix_len` 是 `u8`，> 32 时 `32 - prefix_len` 的移位量越界（debug 构建 panic），
    ///   = 0 时掩码退化成「全网段同网段」；真机 `OnLinkPrefixLength` 不会给出这些值
    ///   （`enumerate` 侧已限定 1..=32），本条钉的是**防御性输入**下的 fail-closed 方向。
    /// 可证伪：删掉整条越界分支 ⇒ 循环里 `0` 那一档先因移位量 32 越界 panic 转红；只放开
    ///   `> 32` 腿 ⇒ `33` 那一档因 `32 - 33` 下溢 panic 转红；删掉 IPv6 早退腿 ⇒ 后两条转红。
    #[test]
    fn peer_policy_fails_closed_on_degenerate_prefix() {
        for prefix in [0u8, 33, 255] {
            let bound = row("eth", "192.168.1.10", prefix, 25);
            assert!(
                !peer_allowed("192.168.1.50".parse().unwrap(), &bound, false),
                "前缀 {prefix} 越界必须拒绝"
            );
        }
        let bound = row("eth", "192.168.1.10", 24, 25);
        assert!(!peer_allowed("fe80::1".parse().unwrap(), &bound, false));
        assert!(
            !peer_allowed("::1".parse().unwrap(), &bound, true),
            "注入开关也造不出 v6 放行：服务只绑 IPv4"
        );
        let broken = row("eth", "not-an-ip", 24, 25);
        assert!(!peer_allowed(
            "192.168.1.50".parse().unwrap(),
            &broken,
            true
        ));
    }

    /// 判据：Host 只接受「绑定 IP[:绑定端口]」；缺显式端口按 80 参与比较，不是直接放行。
    /// 依据：见 `HTTP_DEFAULT_PORT`；`localhost:17890` 一类别名按名字解析会绕过
    ///   「绑定非回环」这条边界，故一律拒。
    /// 可证伪：把缺端口腿改成「缺省即放行」 ⇒ 「缺端口按 80 判」那条转红；去掉端口前导零判据
    ///   ⇒ `192.168.1.10:017890` 那条转红；删掉端口比较 ⇒ `192.168.1.10:17891` 那条转红。
    #[test]
    fn host_header_must_match_the_bound_address() {
        assert!(host_allowed("192.168.1.10:17890", "192.168.1.10", 17890));
        assert!(host_allowed("192.168.1.10", "192.168.1.10", 80));
        assert!(!host_allowed("localhost:17890", "192.168.1.10", 17890));
        assert!(!host_allowed("192.168.1.10:17891", "192.168.1.10", 17890));
        assert!(!host_allowed("", "192.168.1.10", 17890));
        assert!(
            !host_allowed("192.168.1.10", "192.168.1.10", 17890),
            "缺端口按 80 判，不等于绑定端口就拒"
        );
        assert!(
            host_allowed("192.168.1.10:80", "192.168.1.10", 80),
            "显式 80 与绑定 80 相等"
        );
        for bad in [
            "192.168.001.010",
            "192.168.1.10:",
            ":17890",
            "192.168.1.10:17890:2",
            "192.168.1.10:abc",
            "192.168.1.10:017890",
            "192.168.1.10:99999",
            "user@192.168.1.10:17890",
            "192.168.1.10/path",
            "[::1]:17890",
            "::1",
            " 192.168.1.10",
        ] {
            assert!(!host_allowed(bad, "192.168.1.10", 17890), "{bad} 必须拒");
        }
        assert!(
            !host_allowed("192.168.1.10", "", 80),
            "绑定地址非法时不放行"
        );
    }

    /// 判据：Origin 精确相等——scheme 恰为 `http`、主机为绑定 IP、端口为绑定端口（缺省按 80）。
    /// 依据：Origin 由浏览器给出，规范形态就是 `scheme://host[:port]`，无路径无尾斜杠；
    ///   `null`（不透明源）与跨端口一律拒。头缺失不由本函数判定（见 `origin_allowed` 判据）。
    /// 可证伪：把 scheme 前缀改成大小写不敏感 ⇒ `HTTP://` 那条转红；把缺省端口腿改成「缺端口即
    ///   放行」 ⇒ `!origin_allowed("http://192.168.1.10", .., 17890)` 那条转红；去掉端口前导零
    ///   判据 ⇒ `:017890` 那条转红。
    #[test]
    fn origin_is_exact_match() {
        assert!(origin_allowed(
            "http://192.168.1.10:17890",
            "192.168.1.10",
            17890
        ));
        assert!(!origin_allowed(
            "http://192.168.1.10:17891",
            "192.168.1.10",
            17890
        ));
        assert!(!origin_allowed("null", "192.168.1.10", 17890));
        assert!(!origin_allowed(
            "https://192.168.1.10:17890",
            "192.168.1.10",
            17890
        ));
        assert!(origin_allowed("http://192.168.1.10", "192.168.1.10", 80));
        assert!(!origin_allowed(
            "http://192.168.1.10",
            "192.168.1.10",
            17890
        ));
        for bad in [
            "",
            "HTTP://192.168.1.10:17890",
            "http://192.168.1.10:17890/",
            "http://192.168.1.10:17890/x",
            "http://192.168.1.10:17890?q=1",
            "http://evil.example",
            "http://localhost:17890",
            "http://192.168.1.10:017890",
            "http:/192.168.1.10:17890",
        ] {
            assert!(!origin_allowed(bad, "192.168.1.10", 17890), "{bad} 必须拒");
        }
        assert!(!origin_allowed("http://192.168.1.10:80", "", 80));
    }

    /// 判据：**指标腿**——私网候选里 `metric` 最小者胜出。
    /// 依据：输入顺序刻意与期望顺序错开（最小指标放在末位），故「按输入顺序返回第一项」
    ///   的实现拿不到正确答案；链路上 169.254 那张的指标更小（5），它被排除由
    ///   `is_private_v4` 兜（排除腿见 `default_interface_excludes_unusable_rows`）。
    /// 可证伪：把 `min_by` 的键换成枚举顺序 ⇒ 实测返回 `"a"`；去掉私网过滤 ⇒ 实测返回
    ///   `"link"`（link-local 那张指标最小）。两种注入第一条断言都转红。
    #[test]
    fn default_interface_ranks_by_metric() {
        let list = vec![
            row("a", "192.168.1.10", 24, 30),
            row("b", "172.16.5.5", 16, 25),
            row("c", "192.168.2.10", 24, 45),
            row("d", "10.0.0.9", 24, 20),
            row("link", "169.254.1.1", 16, 5),
        ];
        let picked = pick_default_interface(&list).expect("有私网候选就必须给出默认网卡");
        assert_eq!(picked.id, "d", "指标腿：metric 最小者胜出");
        assert_eq!(picked.prefix_len, 24);
    }

    /// 判据：**并列腿**——指标完全相同时按 `id` 字典序，结果必须可复现。
    /// 依据：三条指标同为 20，胜负只能由 `id` 决定；输入顺序刻意把胜者 `"a"` 放末位，
    ///   防「按输入顺序返回」蒙对（`row()` 的 `name` 与 `id` 同值，故不是按名字排序蒙对）。
    /// 可证伪：删掉 `then_with(id)` 分支 ⇒ 并列时 `min_by` 保留先遇者，实测返回 `"c"`，本条转红。
    #[test]
    fn default_interface_breaks_metric_ties_by_id() {
        let list = vec![
            row("c", "192.168.3.10", 24, 20),
            row("b", "192.168.2.10", 24, 20),
            row("a", "192.168.1.10", 24, 20),
        ];
        assert_eq!(pick_default_interface(&list).unwrap().id, "a");
    }

    /// 判据：非私网、前缀不可用（0 或 > 32）、地址非法的行都进不了默认档。
    /// 依据：这三类行既无法作为出网口，也会让下游掩码计算越界；整表不可用时返回 None
    ///   而不是硬挑一张。
    /// 可证伪：删掉 `usable_prefix` 过滤 ⇒ 前缀 33 / 0 那两条被判可用，第一条断言转红；
    ///   删掉私网过滤 ⇒ 空表那条返回 Some，第二条断言转红。
    #[test]
    fn default_interface_excludes_unusable_rows() {
        let unusable = vec![
            row("p33", "192.168.1.10", 33, 5),
            row("p0", "192.168.1.11", 0, 6),
            row("ll", "169.254.1.1", 24, 7),
            row("loop", "127.0.0.1", 8, 8),
            row("pub", "8.8.8.8", 24, 9),
            row("bad", "not-an-ip", 24, 10),
        ];
        assert_eq!(
            pick_default_interface(&unusable),
            None,
            "全不可用 ⇒ 无默认档"
        );
        assert_eq!(pick_default_interface(&[]), None, "空表 ⇒ 无默认档");
        let mut mixed = unusable;
        mixed.push(row("ok", "192.168.9.9", 24, 50));
        assert_eq!(pick_default_interface(&mixed).unwrap().id, "ok");
    }

    /// 判据：私网三段边界精确——172 段只含 16..=31，链路本地 / 回环 / 全零 / CGNAT 全排除。
    /// 依据：`is_private_v4` 是私网判定的唯一实现点，边界错一格（172.15 / 172.32）就会
    ///   把不该上报的网卡放进候选表。
    /// 可证伪：把上界写成 `(0..=31)` ⇒ 172.15 那条转红；写成 `16..=32` ⇒ 172.32 那条转红。
    #[test]
    fn private_ranges_exclude_link_local_loopback_and_zero() {
        for addr in [
            "10.0.0.0",
            "10.255.255.255",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.0.1",
        ] {
            assert!(is_private_v4(&addr.parse().unwrap()), "{addr} 是私网");
        }
        for addr in [
            "172.15.255.255",
            "172.32.0.1",
            "192.169.0.1",
            "169.254.1.1",
            "127.0.0.1",
            "0.0.0.0",
            "100.64.0.1",
            "8.8.8.8",
            "255.255.255.255",
        ] {
            assert!(!is_private_v4(&addr.parse().unwrap()), "{addr} 不是私网");
        }
    }

    /// 判据：枚举在真机能跑通且返回项自洽（✗ 不断言具体网卡名与条数——那是本机口径，换机器即假红）。
    /// 依据：`enumerate` 是 `LanInterface` 的唯一生产构造点，所以「只上报私网候选、前缀合法、
    ///   id 与显示名非空」必须由本条在真机上核一次。
    /// 可证伪：删掉 `first_private_v4` 的私网过滤 ⇒ 本机若存在非私网 v4 的地址即转红；
    ///   删掉 `name_of` 回落 ⇒ 存在无名适配器时转红。⚠ 本机没有相应适配器时这两次注入
    ///   不会被本条抓到，故它们的确切证明是上面的纯函数用例，本条只兜「真机跑通 + 自洽」。
    #[test]
    fn enumerate_returns_self_consistent_rows() {
        let rows = enumerate().unwrap_or_default();
        for r in rows {
            let ip: Ipv4Addr = r.address.parse().expect("地址必须是合法 IPv4");
            assert!(is_private_v4(&ip), "只上报私网候选: {ip}");
            assert!(
                (1..=32).contains(&r.prefix_len),
                "前缀越界: {}",
                r.prefix_len
            );
            assert!(!r.id.is_empty() && !r.name.is_empty());
        }
    }

    /// 判据：本文件每一处 `LanError::new` 的字面量都必须命中契约码表——未知码会被
    ///   `model::canonical_code` 静默归一到 `unsupported`，写错字母没有编译错，只能靠扫描钉。
    /// 依据：判定面对象是 `include_str!` 读回的**本文件源码**，新增调用点自动纳入覆盖；
    ///   条数 > 0 的断言防「扫描失效」冒充「干净」。
    /// 位置：network 侧错误码 ↔ `model::ERROR_CODES` 的对账只有本条。
    /// 可证伪：把 `enum_failed` 里的字面量改成 `"interface-enum-faild"` ⇒ 仅本条用例转红。
    #[test]
    fn network_error_codes_are_in_the_contract_table() {
        const NEEDLE: &str = "LanError::new(\"";
        let src = include_str!("network.rs");
        let mut found = 0usize;
        let mut rest: &str = src;
        while let Some(head) = rest.find(NEEDLE) {
            let tail = &rest[head + NEEDLE.len()..];
            let Some(quote) = tail.find('"') else { break };
            let code = &tail[..quote];
            assert!(
                ERROR_CODES.contains(&code),
                "错误码 {code} 不在 model::ERROR_CODES 里"
            );
            assert_eq!(LanError::new(code).code, code);
            found += 1;
            rest = tail;
        }
        assert!(
            found > 0,
            "未扫到任何调用点字面量：扫描失效，不得当成干净放行"
        );
    }
}
