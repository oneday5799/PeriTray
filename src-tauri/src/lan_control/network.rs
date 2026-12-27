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
//! ✓ 死代码豁免逐条挂（口径同 `model` 文件头）：只挂**该项在生产编译图里确实没有消费点**的条目。
//! 位置：加/留豁免的判据 = 摘掉它跑一次 `cargo check`——不转警告就说明已被消费，豁免要摘。

use std::ffi::CStr;
use std::net::{IpAddr, Ipv4Addr};

use windows_sys::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_SUCCESS, NO_ERROR};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    GetAdaptersAddresses, GetIfEntry2, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
    GAA_FLAG_SKIP_MULTICAST, GET_ADAPTERS_ADDRESSES_FLAGS, IF_TYPE_ETHERNET_CSMACD,
    IF_TYPE_IEEE80211, IP_ADAPTER_ADDRESSES_LH, IP_ADAPTER_UNICAST_ADDRESS_LH, MIB_IF_ROW2,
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

/// `MIB_IF_ROW2.InterfaceAndOperStatusFlags` 里 `ConnectorPresent` 的位序（从 0 数起）= 2。
/// 依据：`netioapi.h` 把该成员声明成一个匿名结构内的八枚 `BOOLEAN : 1` 位域，按声明序占
///   bit0..bit7 —— HardwareInterface / FilterInterface / **ConnectorPresent** /
///   NotAuthenticated / NotMediaConnected / Paused / LowPower / EndPointInterface；
///   `BOOLEAN` 位域组的存储单位是 1 字节，故 `windows-sys` 的绑定就是 `MIB_IF_ROW2_0 { _bitfield: u8 }`。
///   本机实测该字节：WLAN(ifIndex 17)=`0b0000_0101`、vEthernet (Default Switch)(23)=`0b0000_0000`、
///   断线的物理以太网(13)=`0b0001_0101`，bit2 与 `Get-NetAdapter` 报的 ConnectorPresent 逐张一致。
/// ✗ 改本常量必须重读那份声明顺序：位序错一格就把「FilterInterface」当成实体判据，
///   真机上虚拟交换机往往正是过滤型适配器，判据会**反着**生效。
const CONNECTOR_PRESENT_BIT: u8 = 2;

// ── 私网判定 ────────────────────────────────────────────

/// 判据：私网 = RFC1918 三段（10/8、172.16/12、192.168/16），其余地址段一律不算。
/// 依据：169.254/16 是 APIPA 自动私有地址（无路由，仅本地链路可达）、127/8 是回环、
///   0/8 是「本机」占位、100.64/10 是运营商级 NAT 保留段——四者都不是「同网段设备经浏览器
///   控制本机」所依赖的可路由私有段；段边界即 172.16~172.31（12 位前缀 ⇒ 低 4 位可选，
///   16 + 15 = 31）。
/// 位置：本函数是私网判定的唯一实现点，`enumerate` 过滤与 `pick_default_interface` 都从它取数。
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

/// 判据：把 `host[:port]` 拆成 (host, port)，缺端口按 `HTTP_DEFAULT_PORT` 计；解析不了返回 None。
/// ✗ 带 `@`（userinfo）、`/ ? #`（路径 / 查询 / 片段）、`[` `]`（IPv6 字面量）、`\`、空白、
///   多枚 `:` 的形态一律返回 None ⇒ 调用侧 fail-closed 拒绝。
/// ✓ 端口只接受规范十进制形态：每一位都得是 ASCII 数字，且多位时不得以 0 开头。
/// 依据：本服务只绑 IPv4，合法 Host 只有「点分十进制[:端口]」一种形态；浏览器与本机
///   http 客户端发出的端口恒是规范形态，而 `u16::from_str` 接受前导零（"017890" = 17890），
///   不显式判就会让「同一端口的两种写法」进入比较口径——非规范形态只可能来自手搓请求。
///   `is_ascii_digit` 这条腿不可省：标准库 `FromStr` 对无符号整数接受显式 `+`（平台事实），
///   只挡前导零时 `"+80".parse::<u16>()` = `Ok(80)`；它同时挡住 `-` 与全角数字。
///   先在这里拒掉畸形串，同一畸形串就不会在 Host 与 Origin 两条腿里各被解释一遍。
/// 位置：本模块拆分 `host[:port]` 的唯一实现点。
fn split_authority(raw: &str) -> Option<(&str, u16)> {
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
        None => Some((raw, HTTP_DEFAULT_PORT)),
        Some((host, port)) => {
            if host.is_empty() || port.is_empty() || port.contains(':') {
                return None;
            }
            if !port.bytes().all(|b| b.is_ascii_digit()) {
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
///   缺省端口只此一个口径（`HTTP_DEFAULT_PORT`），✗ Host 与 Origin 不得各定一套。
fn same_v4_authority(raw: &str, bound_ip: &str, port: u16) -> bool {
    let Some((host, head_port)) = split_authority(raw) else {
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
pub fn host_allowed(host: &str, bound_ip: &str, port: u16) -> bool {
    same_v4_authority(host, bound_ip, port)
}

/// 判据：Origin 必须是 `http://` + 绑定 IP + 绑定端口；scheme 只认精确小写 `http`。
/// ✗ `null`、`https`、带路径 / 查询 / 片段、跨端口一律拒绝。
/// ✓ Origin 头缺失由调用侧按方法分流：GET 放行、写请求拒绝。
/// ✗ 不得在本函数里造 `Option` 语义（入参是 `&str`，缺省与空串在这里无法区分）。
/// ✓ 缺省端口与 Host 侧同一个口径（见 `same_v4_authority`），scheme 剥掉后整段交给它。
/// 依据：浏览器序列化 Origin 时 scheme 恒小写（平台事实），大写形态只可能来自手搓请求；
///   规范里 Origin 不含路径，带路径的串同样按伪造串拒。
pub fn origin_allowed(origin: &str, bound_ip: &str, port: u16) -> bool {
    let Some(rest) = origin.strip_prefix("http://") else {
        return false;
    };
    same_v4_authority(rest, bound_ip, port)
}

// ── 默认网卡选择 ────────────────────────────────────────

/// 判据：默认网卡 = 私网 ∧ 前缀可用（1..=32）∧ **实体网卡优先**，同档内取指标最小者；
///   指标并列按 `id` 字典序取首个。
/// ✓ 虚拟网卡是**降档**，✗ 不是排除：本机只剩虚拟卡拿到私网 IPv4 时仍要挑得出一张，
///   排除会把「能起服务」直接打成 `interface-gone`，而用户并没有关掉功能的任何操作。
/// ✓ 这里的「私网 ∧ 前缀」与 `first_private_v4` 的同名判据**不是重复口径**：本函数吃的是从配置
///   读回的行（文件可被手改、也可能是旧版本写的），故它是针对手改配置的纵深防御第二道闸；
///   删掉任何一道都会让一类输入直接放行。
/// 依据：`Ipv4Metric` 是系统路由表算好的跃点数，越小越优先，与界面「本机走哪张网卡出网」
///   同源；但跃点只在「同一张路由表里谁先转发」这条口径上正确，手机能不能够到本机是另一回事——
///   本机实测 vEthernet (Default Switch) 指标 15、WLAN 指标 30，只按跃点排会让默认档绑上
///   172.21.240.1 这种手机侧不可达的地址。字典序兜并列是为了**可复现**——枚举顺序由系统决定，
///   同一台机器两次调用可能不同序。
/// 位置：默认档判定只在此处，✗ 界面侧不得再写一套排序；实体 / 虚拟的原料口径见
///   `connector_present`；谓词与档位键落在 `auto_candidate` / `rank_key`，`display_order` 与之同源。
pub fn pick_default_interface(list: &[LanInterface]) -> Option<LanInterface> {
    list.iter()
        .filter(|row| auto_candidate(row))
        .min_by(|a, b| rank_key(a).cmp(&rank_key(b)))
        .cloned()
}

/// 判据：自动档候选 ⇔ 前缀可用（1..=32）∧ 私网 IPv4，唯一实现点在本函数——
///   `pick_default_interface` 的过滤与 `display_order` 的分段必须共用它，✗ 不得各写一份谓词。
fn auto_candidate(row: &LanInterface) -> bool {
    (1..=32).contains(&row.prefix_len)
        && row
            .address
            .parse::<Ipv4Addr>()
            .is_ok_and(|ip| is_private_v4(&ip))
}

/// 判据：排序键 = 实体优先（实体=0、虚拟=1）→ 指标升序 → `id` 字典序，唯一实现点在本函数；
///   降档不改变同档内次序。
fn rank_key(row: &LanInterface) -> (u8, u32, &str) {
    (u8::from(!row.physical), row.metric, row.id.as_str())
}

/// 判据：枚举出口的展示序 = 「自动档候选按 `rank_key` 升序」接「其余行保持系统序」——
///   首行恒等于 `pick_default_interface` 的结果，前端「停止态预测地址 = 列表首行」只靠这条
///   同源性质成立，✗ 不得在前端再写一套排序或过滤（判据同 `pick_default_interface` 位置段）。
/// 依据：不可选行（公网 / 前缀失效）仍要留在下拉里供手选与排查，✗ 不得整体丢弃。
/// 位置：唯一消费点 = `commands.rs::get_lan_control_interfaces`。
pub fn display_order(list: &[LanInterface]) -> Vec<LanInterface> {
    let mut picked: Vec<LanInterface> =
        list.iter().filter(|r| auto_candidate(r)).cloned().collect();
    picked.sort_by(|a, b| rank_key(a).cmp(&rank_key(b)));
    let rest = list.iter().filter(|r| !auto_candidate(r)).cloned();
    picked.extend(rest);
    picked
}

// ── 网卡枚举 ────────────────────────────────────────────

/// 判据：指针按结构体解引用前必须同时满足「整块落在缓冲区内」与「满足该结构对齐」。
/// 依据：缓冲区块首按 `u64` 分配（8 对齐），但节点偏移由系统写入；对齐不成立时
///   `&*(p as *const T)` 本身就是未定义行为——编译器有权假设引用是对其的。
/// 位置：链表取数的四腿口径**只写在这一处**，调用点不得各写一遍——
///   ① 本函数：整块落进 `[base, end)` 且对齐；
///   ② `self_len_ok`：节点自报 `Length` 够放绑定布局；
///   ③ `end` 取「系统写过的区域」而非整个分配区（构造见 `enumerate` 的成功腿）；
///   ④ 链一律按 `Next` 前进，✗ 不得按 `Length` 步进、
///   ✗ 不得因单节点不合格提前终止整趟扫描。
fn span_ok<T>(ptr: usize, base: usize, end: usize) -> bool {
    ptr >= base
        && ptr.is_multiple_of(std::mem::align_of::<T>())
        && ptr
            .checked_add(std::mem::size_of::<T>())
            .is_some_and(|stop| stop <= end)
}

/// 判据：取节点字段前先核「节点自报 `Length` ≥ 绑定布局 `size_of::<T>()`」，不足即 fail-closed
///   丢掉这一行 / 这一个地址（四腿口径见 `span_ok` 的位置句）。
/// 依据：`GetAdaptersAddresses` 靠 `Length` 成员告知本节点实际写了多少字节，而该结构的字段集随
///   OS 版本增长（Win10 1703 之前无 `Ipv4IfIndex` / `Ipv6IfIndex` / `Luid` / `IsDnsEnabled`，
///   单播节点的 `OnLinkPrefixLength` 同样在尾部）；绑定布局 > 系统写入长度时，`span_ok` 只挡住
///   「块外」，本节点的尾部字段会读到**下一节点的字节**——把下一节点的指针当 `AdapterName` 用，
///   大概率丢行，少数巧合落块内则让 `id` 张冠李戴并写进配置。本机（Windows 11 26300）实测
///   适配器节点 `Length = 448`、单播节点 `Length = 64`，与 `size_of` 逐等 ⇒ 本腿在真机恒成立，
///   只在旧 OS 上起作用。
///   不按 `Length` 收窄该节点的可用范围：本模块要读的三枚字段（`FriendlyName` / `AdapterName` /
///   `OnLinkPrefixLength`）都在布局尾部，收窄需要一张字段偏移表，那是猜；丢整行可复核。
fn self_len_ok<T>(len: u32) -> bool {
    len >= std::mem::size_of::<T>() as u32
}

/// 判据：UTF-16 串指针 → owned String，扫描止步于 NUL **或**缓冲区末（先到者）。
/// ✓ 缺终止符按「截断到块末」接受：显示名不承重，半截名字好过整张网卡消失（与 `ansi_to_string`
///   的不对称是有意的，✗ 不要改齐）。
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

/// 一个适配器节点的栈上快照：`unsafe { *cur }` 的产物，字段全是 Copy（两枚链指针、三枚块内串
///   指针、自报长度与三条便宜判据的原料，另加 `if_index` 作实体判据的查询键），是本文件
///   「unsafe 读取」与「owned 构造」的分界。
/// ✓ 出块后只在 `rows_in_buffer` 内解引用这份快照，且每次解引用都过 `span_ok`。
/// ✓ 三枚名字**只在便宜判据全过之后**才转成 owned：真机上多数适配器被 `up` / `link_kind` 丢掉，
///   先取名等于给每张被丢的网卡白付两次宽串扫描 + 一次 ANSI 扫描 + 三枚堆分配。
/// 位置：唯一消费点是 `rows_in_buffer`。
struct AdapterHead {
    next: *const IP_ADAPTER_ADDRESSES_LH,
    unicast: *const IP_ADAPTER_UNICAST_ADDRESS_LH,
    node_len: u32,
    up: bool,
    link_kind: bool,
    metric: u32,
    if_index: u32,
    id_ptr: *const u8,
    friendly_ptr: *const u16,
    description_ptr: *const u16,
}

/// 判据：单播链上第一个「自报长度合格 ∧ 私网 ∧ 前缀 ∈ 1..=32」的 IPv4；非 v4 族与非私网地址
///   继续往下找。
/// 依据：`OnLinkPrefixLength` 是 `u8`，> 32 时下游 `32 - prefix_len` 会移位越界、= 0 时
///   掩码退化，两者都不是能展示给用户的有效行；本函数是 `LanInterface` 各字段的唯一生产构造点，
///   所以「行可用」的判定必须在这里一次做完，✗ 不得留给调用侧兜。
/// 位置：`self_len_ok` 的单播链腿只在此处核；「私网 ∧ 前缀」两道闸的第二道（针对手改配置的
///   纵深防御）在 `pick_default_interface`。
fn first_private_v4(
    mut cur: *const IP_ADAPTER_UNICAST_ADDRESS_LH,
    base: usize,
    end: usize,
) -> Option<(Ipv4Addr, u8)> {
    while span_ok::<IP_ADAPTER_UNICAST_ADDRESS_LH>(cur as usize, base, end) {
        let node = unsafe { *cur };
        // 链指针先落地：不合格的节点只丢这一个地址，✗ 不得让它终止整趟扫描。
        cur = node.Next as *const IP_ADAPTER_UNICAST_ADDRESS_LH;
        if !self_len_ok::<IP_ADAPTER_UNICAST_ADDRESS_LH>(unsafe { node.Anonymous.Anonymous.Length })
        {
            continue;
        }
        let Some(ip) = v4_of(&node.Address, base, end) else {
            continue;
        };
        let usable_prefix = (1..=32).contains(&node.OnLinkPrefixLength);
        if usable_prefix && is_private_v4(&ip) {
            return Some((ip, node.OnLinkPrefixLength));
        }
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

/// 判据：一次 `GetIfEntry2` 读一枚 ifIndex 的 `ConnectorPresent`；**调用失败一律返回 `true`**。
/// ✓ 失败按「不降级」落，✗ 不得按「读不到就是虚拟」落：默认档的降档只许由「确认是虚拟」触发。
///   一次 iphlpapi 抖动若把实体卡打成虚拟，服务就交给一张手机够不到的地址；反向的失败
///   （虚拟卡读不到 ⇒ 与实体同档）最坏只是退回原有的跃点排序，不新增错绑形态。
/// 依据：该位表达「这块卡有没有实体连接器」，**不表达**「线插没插」——本机那张已断线的物理
///   以太网读到的是 True，故无线网卡与拔了线的实体卡都不会被误判成虚拟（逐张读数见
///   `CONNECTOR_PRESENT_BIT`）；位序口径同样落在那枚常量上，此处不重复。
/// 位置：默认档「实体 / 虚拟」原料的唯一读取点。✗ 不得改用网卡别名匹配——别名是本地化的
///   （中文系统上虚拟交换机是「vEthernet (Default Switch)」、无线卡是「无线局域网适配器 WLAN」），
///   换显示语言即失效，且用户可自行改名。
fn connector_present(if_index: u32) -> bool {
    // 结构体四十余枚字段，✗ 不得逐枚写全量字面量：函数式更新只点名要种的键，其余归零。
    let mut row = MIB_IF_ROW2 {
        InterfaceIndex: if_index,
        ..Default::default()
    };
    let rc = unsafe { GetIfEntry2(&mut row) };
    if rc != NO_ERROR {
        // 原始码只进日志，✗ 不得上屏也不得进 `LanError`（口径同 `enum_failed`）。
        append_log(&format!(
            "[lan] 实体网卡判据取数失败: GetIfEntry2 返回 WIN32_ERROR={rc}，按不降级处理"
        ));
        return true;
    }
    (row.InterfaceAndOperStatusFlags._bitfield >> CONNECTOR_PRESENT_BIT) & 1 == 1
}

/// 判据：遍历 `Next` 链时每个节点都必须整体落在缓冲区内，越界即停止收行。
/// ✓ `id` 取 `AdapterName`（GUID 串）且必须非空，空 id 的行直接丢掉。
/// ✗ 不得拿显示名当 `id` 持久化：改适配器名或换驱动就换了一串，配置里选的网卡会静默失效。
/// 依据：链由系统写在同一块缓冲区内，`Next` 一旦被改写成野值，无界遍历是未定义行为而不是
///   「少几行网卡」；GUID 串是系统跨重启稳定的适配器标识，显示名不是。
/// 位置：缓冲区 → `LanInterface` 行的唯一取数点（显示名口径见 `name_of`；四腿边界口径见
///   `span_ok` 的位置句）。
/// ✓ 实体判据只给**收下的行**付一次 `GetIfEntry2`：被 `up` / `link_kind` / 单播链丢掉的行不付，
///   所以调用次数上界就是候选网卡数（本机实测 2 枚），✗ 不得把它提到过滤之前遍历全表。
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
            node_len: unsafe { node.Anonymous1.Anonymous.Length },
            up: node.OperStatus == IfOperStatusUp,
            link_kind: node.IfType == IF_TYPE_ETHERNET_CSMACD || node.IfType == IF_TYPE_IEEE80211,
            metric: node.Ipv4Metric,
            if_index: unsafe { node.Anonymous1.Anonymous.IfIndex },
            id_ptr: node.AdapterName as *const u8,
            friendly_ptr: node.FriendlyName,
            description_ptr: node.Description,
        };
        // 链指针先落地：被丢的行只丢自己，✗ 不得让它终止整趟扫描。
        cur = head.next;
        if !head.up || !head.link_kind || !self_len_ok::<IP_ADAPTER_ADDRESSES_LH>(head.node_len) {
            continue;
        }
        let id = ansi_to_string(head.id_ptr, base, end);
        if id.is_empty() {
            continue;
        }
        let Some((ip, prefix_len)) = first_private_v4(head.unicast, base, end) else {
            continue;
        };
        let friendly = wide_to_string(head.friendly_ptr, base, end);
        let description = wide_to_string(head.description_ptr, base, end);
        rows.push(LanInterface {
            name: name_of(&friendly, &description, &id),
            id,
            address: ip.to_string(),
            prefix_len,
            metric: head.metric,
            physical: connector_present(head.if_index),
        });
    }
    rows
}

/// ✓ 显示名回落链 FriendlyName → Description → id，「行的 `name` 非空」由此保证。
/// 依据：MSDN 对 `IP_ADAPTER_ADDRESSES_LH.FriendlyName` 写明「调用方权限不足时该字段是空串」
///   （以受限令牌 / 模拟令牌运行时就会出现），留 `id` 兜底好过让界面出现无名网卡。
///   入参取借用：回落只选一个返回，✗ 不得为它 clone 承重的 `id`。
/// 位置：本模块显示名口径的唯一实现点。
fn name_of(friendly: &str, description: &str, id: &str) -> String {
    if !friendly.is_empty() {
        friendly.to_string()
    } else if !description.is_empty() {
        description.to_string()
    } else {
        id.to_string()
    }
}

/// 枚举带私网 IPv4 的候选网卡（阻塞 Win32 调用，线程判据见文件头）。
/// ✓ 过滤条件全部在此：节点自报长度合格 ∧ `OperStatus == IfOperStatusUp` ∧
///   `IfType ∈ {IF_TYPE_ETHERNET_CSMACD, IF_TYPE_IEEE80211}` ∧ 单播链上有「自报长度合格 +
///   私网 + 前缀可用」的 IPv4 ∧ `id` 非空。
/// ✓ 只有 `ERROR_SUCCESS` 趟的**回写长度**那一段进解析（口径见成功腿的注释）。
/// ✗ 不得把 `IfType` 当成「物理网卡」的证据：以太网类型同样命中虚拟网卡与移动热点适配器
///   （Hyper-V / WinNAT / 热点适配器在真机上就会出现在表里），所以界面允许用户手选网卡，
///   默认档只是给一个可用起点。
/// ✓ 行的 `physical` 由 `connector_present` 逐行填，排序怎么用它是 `pick_default_interface` 的事。
/// ✓ 两趟取长：首趟 `ERROR_BUFFER_OVERFLOW` 时按回写的所需长度重配缓冲区，只有
///   `ERROR_SUCCESS` 才继续解析；其余错误码（含重试用尽）一律记日志后归
///   `interface-enum-failed`。
/// 位置：`LanInterface` 行的唯一生产构造点。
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
            // ✓ 交给解析的是「系统写过的区域」而不是整个分配区：`size_of_val(&buf)` 只说明
            //   地址有效，回写的 `size` 才说明内容有效。取小是为了挡住回写值异常大时反把栅栏
            //   推到块外；按字向下取整（≤ 7 字节的尾巴不进窗口）方向上是 fail-closed。
            let bytes = std::mem::size_of_val(buf.as_slice());
            let words_used = (size as usize).min(bytes) / std::mem::size_of::<u64>();
            return Ok(rows_in_buffer(&buf[..words_used]));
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
    use std::mem::size_of;
    use windows_sys::Win32::Networking::WinSock::{IN_ADDR, IN_ADDR_0, IN_ADDR_0_0, SOCKADDR};

    use crate::lan_control::model::ERROR_CODES;

    /// 判据：合成夹具的槽位容量 = 5 枚适配器 / 10 枚单播（每枚配 1 枚 `SOCKADDR_IN`）/
    ///   512 字节名字区。
    /// 依据：用例最多的一次是 5 枚适配器、7 枚单播、约 160 字节名字；超用由 `syn_build` 的断言
    ///   拦下，✗ 不得让槽位静默重叠（重叠会让「丢行」断言假绿）。
    const SYN_ADAPTER_SLOTS: usize = 5;
    const SYN_UNICAST_SLOTS: usize = 10;
    const SYN_NAME_BYTES: usize = 512;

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

    /// 判据：虚拟卡样本必须由 `row()` 派生，✗ 不得另写一份构造体——两档只在 `physical` 上不同，
    ///   两份字面量各改一半就会让「降档」用例其实什么都没比。
    fn virtual_row(id: &str, address: &str, prefix_len: u8, metric: u32) -> LanInterface {
        LanInterface {
            physical: false,
            ..row(id, address, prefix_len, metric)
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

    /// 判据：`split_authority` 对 userinfo / 路径 / 查询 / 片段 / 方括号 / 反斜杠 / 空白 / 多枚 `:`
    ///   一律给 None，规范形态给出 (host, 缺省 80 或显式端口)。
    /// 依据：这些串喂给 `host_allowed` 后还会被「主机部分解析不成 IPv4」那条腿二次拒掉 ⇒ 端到端用例
    ///   删掉任何一条拒绝腿都不转红；本条把每条腿单独钉在**拆分这一步**，删腿即红。
    /// 可证伪：删 `?` / `#` / `\` / `@` / `/` / `[` 任一腿 ⇒ 对应那条转红（返回 Some 而非 None）；
    ///   删端口 ASCII 数字腿 ⇒ `:+17890` 那条转红；删前导零腿 ⇒ `:017890` 那条转红。
    #[test]
    fn split_authority_rejects_every_malformed_shape() {
        assert_eq!(split_authority("192.168.1.10"), Some(("192.168.1.10", 80)));
        assert_eq!(
            split_authority("192.168.1.10:17890"),
            Some(("192.168.1.10", 17890))
        );
        for bad in [
            "",
            "192.168.1.10?x=1",
            "192.168.1.10?x=1:17890",
            "192.168.1.10#frag",
            "192.168.1.10#frag:17890",
            "192.168.1.10\\share",
            "192.168.1.10\\:17890",
            "user@192.168.1.10:17890",
            "192.168.1.10/path:17890",
            "[::1]:17890",
            "192.168.1.10[p:17890",
            "[192.168.1.10]:17890",
            "192.168.1.10]",
            "192.168.1.10: 17890",
            " 192.168.1.10:17890",
            "192.168.1.10:17890:80",
            "192.168.1.10:+17890",
            "192.168.1.10:-17890",
            "192.168.1.10:017890",
        ] {
            assert_eq!(split_authority(bad), None, "{bad} 必须拆不出 authority");
        }
    }

    /// 判据：Host 只接受「绑定 IP[:绑定端口]」；缺显式端口按 80 参与比较，不是直接放行。
    /// 依据：见 `HTTP_DEFAULT_PORT`；`localhost:17890` 一类别名按名字解析会绕过
    ///   「绑定非回环」这条边界，故一律拒。
    /// 可证伪：把缺端口腿改成「缺省即放行」 ⇒ 「缺端口按 80 判」那条转红；去掉 ASCII 数字腿 ⇒
    ///   `:+17890` 那条转红；删掉端口比较 ⇒ `192.168.1.10:17891` 那条转红；删掉前导零腿 ⇒
    ///   `192.168.1.10:017890` 那条转红（`"017890".parse::<u16>()` = `Ok(17890)`，与本机绑定端口
    ///   恰好相等，故主机腿二次兜不住它）。
    ///   ⚠ 本条 `bad` 列表里的 `?` / `#` / `\` 形态即使删掉对应拒绝腿也仍被拒（主机部分
    ///   解析不成 IPv4 那条腿二次兜住），它们的逐腿可红路径在 `split_authority_rejects_every_malformed_shape`。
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
        // 带符号的端口恰好等于绑定端口：只挡前导零时 `"+17890".parse::<u16>()` = `Ok(17890)`，
        // 本条就是那条 ASCII 数字腿的可红路径（`:9` 里其它 `:+80` 一类形态端口对不上，
        // 删腿也不会红，只算端到端回归钉）。
        assert!(
            !host_allowed("192.168.1.10:+17890", "192.168.1.10", 17890),
            "带加号的端口不是规范十进制形态"
        );
        for bad in [
            "192.168.001.010",
            "192.168.1.10:",
            ":17890",
            "192.168.1.10:17890:2",
            "192.168.1.10:abc",
            "192.168.1.10:017890",
            "192.168.1.10:+80",
            "192.168.1.10:-80",
            "192.168.1.10:１７８９０",
            "192.168.1.10:99999",
            "user@192.168.1.10:17890",
            "192.168.1.10/path",
            "192.168.1.10?x=1",
            "192.168.1.10#frag",
            "192.168.1.10\\alt",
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
    ///   放行」 ⇒ `!origin_allowed("http://192.168.1.10", .., 17890)` 那条转红；去掉 ASCII 数字腿
    ///   ⇒ `:+17890` 那条转红（端口正等于绑定端口，故本条是那条腿的端到端红路径）。
    ///   ⚠ `#` / `\` 两条与 Host 侧同理：删腿仍被端口 / 主机解析腿兜住，逐腿可红路径见
    ///   `split_authority_rejects_every_malformed_shape`。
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
            "http://192.168.1.10:17890#frag",
            "http://192.168.1.10\\:17890",
            "http://192.168.1.10:+17890",
            "http://192.168.1.10:-17890",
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

    /// 判据：**档位腿**——虚拟网卡跃点更小也必须落败，默认档给实体网卡。
    /// 依据：本机真实形态就是这样（vEthernet (Default Switch) 指标 15 抢在 WLAN 指标 30 之前），
    ///   故样本把虚拟卡的跃点写成全场最小、且放在输入末位——「只按跃点排」与「按输入顺序返回」
    ///   两种实现都拿不到期望值；第二组再核一次实体卡不在首位时同样靠档位取胜。
    /// 可证伪：删掉 `min_by` 里的 `tier` 键 ⇒ 两组实测分别返回 `"hyper"` / `"hot"`，本条转红。
    #[test]
    fn default_interface_demotes_virtual_adapters() {
        let list = vec![
            row("wlan", "192.168.6.142", 24, 30),
            row("eth", "192.168.7.5", 24, 40),
            virtual_row("hyper", "172.21.240.1", 24, 15),
        ];
        assert_eq!(
            pick_default_interface(&list).unwrap().id,
            "wlan",
            "档位腿：跃点更小的虚拟卡必须落败"
        );
        let shuffled = vec![
            virtual_row("hot", "192.168.50.1", 24, 5),
            row("eth", "192.168.7.5", 24, 40),
        ];
        assert_eq!(
            pick_default_interface(&shuffled).unwrap().id,
            "eth",
            "档位腿：实体卡在末位也一样胜出"
        );
    }

    /// 判据：**展示序同源腿**——`display_order` 首行恒等于 `pick_default_interface` 的结果，
    ///   非候选行（公网 / 前缀失效）沉到尾部并两两保持系统序。
    /// 依据：前端把「停止态预测地址」取成该出口的首行，两条判定不同源就会显示一张
    ///   服务实际不会绑的网卡；候选内部次序 = 档位→跃点→id，与默认档完全一致。
    /// 可证伪：`display_order` 改成透传 ⇒ 首行成 `"hyper"`；丢弃非候选 ⇒ 全长断言转红。
    #[test]
    fn display_order_leads_with_the_auto_pick() {
        let list = vec![
            virtual_row("hyper", "172.21.240.1", 24, 15),
            row("wlan", "192.168.6.142", 24, 30),
            row("pub", "8.8.8.8", 24, 10),
            row("bad", "192.168.9.9", 0, 5),
            row("eth", "10.0.0.9", 24, 40),
        ];
        let ordered = display_order(&list);
        let ids: Vec<&str> = ordered.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, vec!["wlan", "eth", "hyper", "pub", "bad"]);
        assert_eq!(pick_default_interface(&list).unwrap().id, ordered[0].id);
    }

    /// 判据：整表都是虚拟卡时仍要挑得出一张——降档 ≠ 排除。
    /// 依据：「只有虚拟网卡拿到私网 IPv4」的机器确实存在（无无线、有线未插，只剩 Hyper-V /
    ///   热点适配器），改成排除会让这类机器的服务在用户没关功能的情况下直接 `interface-gone`。
    ///   两枚虚拟卡指标相同，顺带核「同档内并列仍按 `id` 字典序」没被档位键吃掉。
    /// 可证伪：把 `filter` 前面加一条 `row.physical &&`（降档写成排除）⇒ 本条拿到 None 转红。
    #[test]
    fn default_interface_still_picks_when_all_rows_are_virtual() {
        let list = vec![
            virtual_row("b", "172.21.240.1", 24, 15),
            virtual_row("a", "192.168.50.1", 24, 15),
        ];
        let picked = pick_default_interface(&list).expect("只剩虚拟卡也必须给出默认网卡");
        assert_eq!(picked.id, "a", "同档内仍是跃点优先、并列按 id 字典序");
    }

    /// 判据：`GetIfEntry2` 取不到 ⇒ 落「不降级」那一档（返回 `true`），✗ 不得落「当它是虚拟卡」。
    /// 依据：`u32::MAX` 不可能是本机接口号，取数必然失败——这是失败路径的可控注入点，
    ///   不需要制造 iphlpapi 抖动；判据口径见 `connector_present` 的失败腿。
    /// 可证伪：把失败分支改成 `return false` ⇒ 本条转红。
    #[test]
    fn connector_present_falls_back_to_not_demoted() {
        assert!(connector_present(u32::MAX), "读不到实体判据 ⇒ 按不降级落");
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

    /// 判据：夹具的段落起点——适配器槽区 / 单播区 / sockaddr 区 / 名字区 / 末槽（tail）与总字节数。
    /// 依据：槽位偏移全由 `size_of` 现算，✗ 不得写死 448 / 64——那是本机 SDK 绑定的布局，
    ///   换绑定就静默重叠；各区起点都是 8 的倍数 ⇒ 天然满足对齐腿。
    /// 位置：`tail` 槽专门给「形状完整、但落在写过的区域之外」的栅栏用例（✗ 不得拿名字区当节点槽，
    ///   重叠会让栅栏断言假绿）。
    fn syn_layout() -> (usize, usize, usize, usize, usize) {
        let uni = SYN_ADAPTER_SLOTS * size_of::<IP_ADAPTER_ADDRESSES_LH>();
        let sin = uni + SYN_UNICAST_SLOTS * size_of::<IP_ADAPTER_UNICAST_ADDRESS_LH>();
        let name = sin + SYN_UNICAST_SLOTS * size_of::<SOCKADDR_IN>();
        let tail = name + SYN_NAME_BYTES;
        (
            uni,
            sin,
            name,
            tail,
            tail + size_of::<IP_ADAPTER_ADDRESSES_LH>(),
        )
    }

    /// 单播节点入参：`len` = 自报 `Length`、`sock_len` = `iSockaddrLength`、`family` = `sin_family`。
    #[derive(Clone, Copy)]
    struct SynUni {
        ip: [u8; 4],
        prefix: u8,
        family: u16,
        len: u32,
        sock_len: i32,
    }

    /// 判据：一条**完全合格**的私网单播入参（足额自报长度 / `AF_INET` / 够放整块 `SOCKADDR_IN`）。
    /// 位置：造坏形态一律用结构更新语法改单个字段，✗ 不得再写一份全参数构造。
    fn syn_private(ip: [u8; 4], prefix: u8) -> SynUni {
        SynUni {
            ip,
            prefix,
            family: AF_INET,
            len: size_of::<IP_ADAPTER_UNICAST_ADDRESS_LH>() as u32,
            sock_len: size_of::<SOCKADDR_IN>() as i32,
        }
    }

    /// 适配器节点入参。`next` 为 `None` 时自动链到下一枚节点的槽位（末枚 null），`Some(偏移)`
    ///   用于造「链指向块外」；`at` 为 `Some(偏移)` 时把这枚节点放到指定槽位（tail 槽），`None`
    ///   按出现顺序占槽。
    struct SynAdapter<'a> {
        id: &'a str,
        friendly: &'a str,
        description: &'a str,
        up: bool,
        if_type: u32,
        metric: u32,
        len: u32,
        next: Option<usize>,
        at: Option<usize>,
        friendly_odd: bool,
        unicasts: &'a [SynUni],
    }

    /// 判据：一条**完全合格**的适配器入参（Up ∧ WiFi 类型 ∧ 足额自报长度 ∧ id 非空 ∧ 指标 25）。
    fn syn_row<'a>(id: &'a str, friendly: &'a str, unicasts: &'a [SynUni]) -> SynAdapter<'a> {
        SynAdapter {
            id,
            friendly,
            description: "",
            up: true,
            if_type: IF_TYPE_IEEE80211,
            metric: 25,
            len: size_of::<IP_ADAPTER_ADDRESSES_LH>() as u32,
            next: None,
            at: None,
            friendly_odd: false,
            unicasts,
        }
    }

    /// 判据：块内写字节的唯一入口——落位越出 `total` 即 panic，✗ 不得让夹具悄悄写出块外（那会把
    ///   「栅栏」断言变成随机行为，而堆块越界写在测试里同样是未定义行为，不是「只是测不准」。
    /// 位置：所有夹具写入的边界口径只在此处判一遍；✗ 调用点不得各自再算一遍块长。
    unsafe fn syn_put_bytes(base: usize, total: usize, at: usize, src: &[u8]) {
        assert!(at + src.len() <= total, "夹具写点越出缓冲区");
        std::ptr::copy_nonoverlapping(src.as_ptr(), (base + at) as *mut u8, src.len());
    }

    /// 判据：把 plain 结构当字节搬进块内（等价于系统写节点的形状）。
    /// 依据：`IP_ADAPTER_*` 与 `SOCKADDR_IN` 都是 `repr(C)` + Copy + 无 Drop 的纯数据，按字节搬
    ///   不涉及填充语义；地址全来自同一块 `Vec<u64>`（块首 8 对齐）。
    unsafe fn syn_put<T>(base: usize, total: usize, at: usize, value: &T) {
        let bytes = size_of::<T>();
        syn_put_bytes(
            base,
            total,
            at,
            std::slice::from_raw_parts(value as *const T as *const u8, bytes),
        );
    }

    /// 判据：写一枚 UTF-16 串并返回它的字节偏移；空串**照样占一位终止符**。
    /// 依据：非 null 的空串才是系统「字段存在但为空」的真实形态（受限令牌下的 `FriendlyName`
    ///   就是这个形状），null 指针测的是另一条腿；`odd = true` 将落位改到奇地址，用来造
    ///   「对齐腿不合格」的坏指针（真机上系统写的名字恒 2 对齐，这条腿没有自然坏样本）。
    ///   默认落位按 2 补齐 ⇒ 名字串总能过对齐腿。
    /// ✓ 本函数的前置 assert 管的是**终止符占位**（`+2`）不出块——`syn_put_bytes` 的边界只看实际
    ///   写入的字节，看不见没人写的终止符槽，两条判据不重叠。
    unsafe fn syn_put_wide(
        base: usize,
        cursor: &mut usize,
        total: usize,
        text: &str,
        odd: bool,
    ) -> usize {
        let units: Vec<u16> = text.encode_utf16().collect();
        let at = cursor.div_ceil(2) * 2 + usize::from(odd);
        assert!(at + units.len() * 2 + 2 <= total, "名字区容量不足");
        for (k, unit) in units.iter().enumerate() {
            syn_put_bytes(base, total, at + k * 2, &unit.to_le_bytes());
        }
        *cursor = at + units.len() * 2 + 2;
        at
    }

    /// 判据：按 `GetAdaptersAddresses` 交付的形状合成一块缓冲区——节点、`Next` 链、块内 ANSI /
    ///   UTF-16 串、`SOCKET_ADDRESS` → `SOCKADDR_IN` 全在同一段字节里。
    /// 依据：解析层的四条腿（块内 + 对齐、自报长度、窗口 = 写过的区域、链按 `Next`）只能靠
    ///   「故意把某条造坏」分别转红，真机上这四条都没有坏样本可造。
    /// 位置：合成缓冲区的唯一构造点；✗ 生产侧不得为可测性改 `rows_in_buffer` 的签名。
    fn syn_build(adapters: &[SynAdapter]) -> Vec<u64> {
        let (uni_at, sin_at, name_at, _tail, total) = syn_layout();
        let adapter_bytes = size_of::<IP_ADAPTER_ADDRESSES_LH>();
        let uni_used = adapters.iter().map(|a| a.unicasts.len()).sum::<usize>();
        assert!(
            adapters.len() <= SYN_ADAPTER_SLOTS && uni_used <= SYN_UNICAST_SLOTS,
            "槽位不足：夹具重叠会让丢行断言假绿"
        );
        // 每枚节点的落位：`at` 指定优先（tail 槽），否则按出现顺序占槽。落位必须整块在总长内
        //   且互不重叠——重叠等于把「栅栏」断言变成随机行为。
        let slots: Vec<usize> = adapters
            .iter()
            .enumerate()
            .map(|(i, a)| a.at.unwrap_or(i * adapter_bytes))
            .collect();
        for (i, at) in slots.iter().enumerate() {
            assert!(at + adapter_bytes <= total, "节点落位越出缓冲区");
            for prev in slots.iter().take(i) {
                assert!(
                    *at + adapter_bytes <= *prev || *prev + adapter_bytes <= *at,
                    "节点落位重叠"
                );
            }
        }
        let mut words = vec![0u64; total.div_ceil(size_of::<u64>())];
        let base = words.as_mut_ptr() as usize;
        let (mut uni, mut sin, mut name) = (uni_at, sin_at, name_at);
        for (i, a) in adapters.iter().enumerate() {
            let id_at = name;
            unsafe { syn_put_bytes(base, total, id_at, a.id.as_bytes()) };
            name = id_at + a.id.len() + 1;
            let friendly_at =
                unsafe { syn_put_wide(base, &mut name, total, a.friendly, a.friendly_odd) };
            let description_at =
                unsafe { syn_put_wide(base, &mut name, total, a.description, false) };
            let head = uni;
            for (k, u) in a.unicasts.iter().enumerate() {
                let sa = SOCKADDR_IN {
                    sin_family: u.family,
                    sin_port: 0,
                    sin_addr: IN_ADDR {
                        S_un: IN_ADDR_0 {
                            S_un_b: IN_ADDR_0_0 {
                                s_b1: u.ip[0],
                                s_b2: u.ip[1],
                                s_b3: u.ip[2],
                                s_b4: u.ip[3],
                            },
                        },
                    },
                    sin_zero: [0; 8],
                };
                let sa_at = sin;
                unsafe { syn_put(base, total, sa_at, &sa) };
                sin = sa_at + size_of::<SOCKADDR_IN>();
                let mut un = IP_ADAPTER_UNICAST_ADDRESS_LH::default();
                un.Anonymous.Anonymous.Length = u.len;
                un.Address = SOCKET_ADDRESS {
                    lpSockaddr: (base + sa_at) as *mut SOCKADDR,
                    iSockaddrLength: u.sock_len,
                };
                un.OnLinkPrefixLength = u.prefix;
                un.Next = if k + 1 < a.unicasts.len() {
                    (base + uni + size_of::<IP_ADAPTER_UNICAST_ADDRESS_LH>())
                        as *mut IP_ADAPTER_UNICAST_ADDRESS_LH
                } else {
                    std::ptr::null_mut()
                };
                unsafe { syn_put(base, total, uni, &un) };
                uni += size_of::<IP_ADAPTER_UNICAST_ADDRESS_LH>();
            }
            let mut node = IP_ADAPTER_ADDRESSES_LH::default();
            node.Anonymous1.Anonymous.Length = a.len;
            node.Next = match a.next {
                Some(off) => (base + off) as *mut IP_ADAPTER_ADDRESSES_LH,
                None if i + 1 < adapters.len() => {
                    (base + slots[i + 1]) as *mut IP_ADAPTER_ADDRESSES_LH
                }
                None => std::ptr::null_mut(),
            };
            node.AdapterName = (base + id_at) as *mut u8;
            node.FirstUnicastAddress = (base + head) as *mut IP_ADAPTER_UNICAST_ADDRESS_LH;
            node.FriendlyName = (base + friendly_at) as *mut u16;
            node.Description = (base + description_at) as *mut u16;
            node.IfType = a.if_type;
            // `IfOperStatusUp == 1`；false 一档取 0（`IfOperStatusUnknown`），只要求「不等于 Up」。
            node.OperStatus = a.up as i32;
            node.Ipv4Metric = a.metric;
            unsafe { syn_put(base, total, slots[i], &node) };
        }
        words
    }

    fn syn_ids(rows: &[LanInterface]) -> Vec<&str> {
        rows.iter().map(|r| r.id.as_str()).collect()
    }

    /// 判据：行级四条过滤（链路状态 / `IfType` / `id` 非空 / 地址私网）在 CI 里逐条可红。
    /// 可证伪：删 `rows_in_buffer` 的 `!head.up || !head.link_kind` ⇒ 第 2、3 张进入结果；
    ///   删 `id.is_empty()` 腿 ⇒ 第 4 张进入结果；删 `first_private_v4` 的私网腿 ⇒ 第 5 张进入
    ///   结果。四种注入都只让 `ids` 那条断言转红，且各多出一行（不是同一条红掩盖另一条）。
    #[test]
    fn synthetic_buffer_applies_row_filters() {
        let good = [syn_private([192, 168, 1, 20], 24)];
        let public = [syn_private([8, 8, 8, 8], 24)];
        let down = SynAdapter {
            up: false,
            ..syn_row("{down}", "断开", &good)
        };
        let loopback = SynAdapter {
            if_type: 24, // IF_TYPE_SOFTWARE_LOOPBACK：不在以太网 / WiFi 白名单里
            ..syn_row("{loop}", "环回", &good)
        };
        let no_id = SynAdapter {
            id: "",
            ..syn_row("", "无名", &good)
        };
        let outside = SynAdapter {
            unicasts: &public,
            ..syn_row("{pub}", "公网", &good)
        };
        let buf = syn_build(&[
            syn_row("{keep}", "WLAN", &good),
            down,
            loopback,
            no_id,
            outside,
        ]);
        let rows = rows_in_buffer(&buf);
        assert_eq!(syn_ids(&rows), ["{keep}"], "四条过滤之外的行一律不进结果");
        assert_eq!(rows[0].name, "WLAN");
        assert_eq!(rows[0].address, "192.168.1.20");
        assert_eq!(rows[0].prefix_len, 24);
        assert_eq!(rows[0].metric, 25);
    }

    /// 判据：显示名回落与「坏单播只丢自己」——`name_of` 三条腿 + 前缀越界 / 非 v4 族 /
    ///   `iSockaddrLength` 不足三腿各钉一次。
    /// 可证伪：把回落顺序换成 Description 优先 ⇒ 第 1 行 `name` 转红；把末腿换成空串 ⇒ 第 2 行
    ///   `name` 转红；删 `usable_prefix` 腿 ⇒ 第 3 行拿到前缀 0；删 `sin_family` 腿或
    ///   `iSockaddrLength` 腿 ⇒ 多出一行（`ids` 断言转红）。
    #[test]
    fn synthetic_buffer_falls_back_names_and_skips_bad_addresses() {
        let by_desc = [syn_private([192, 168, 1, 21], 24)];
        let by_id = [syn_private([10, 9, 9, 9], 8)];
        let bad_prefix = [
            syn_private([192, 168, 1, 40], 0),
            syn_private([192, 168, 1, 41], 33),
            syn_private([192, 168, 1, 30], 24),
        ];
        let v6 = [SynUni {
            ip: [192, 168, 1, 99],
            prefix: 24,
            family: 23, // AF_INET6：族不对，四段字节再像 v4 也不能取
            len: size_of::<IP_ADAPTER_UNICAST_ADDRESS_LH>() as u32,
            sock_len: size_of::<SOCKADDR_IN>() as i32,
        }];
        let short_sock = [SynUni {
            ip: [192, 168, 1, 98],
            prefix: 24,
            family: AF_INET,
            len: size_of::<IP_ADAPTER_UNICAST_ADDRESS_LH>() as u32,
            sock_len: 8,
        }];
        let buf = syn_build(&[
            SynAdapter {
                description: "Realtek PCIe GbE Family Controller",
                ..syn_row("{desc}", "", &by_desc)
            },
            syn_row("{id}", "", &by_id),
            SynAdapter {
                metric: 30,
                ..syn_row("{prefix}", "", &bad_prefix)
            },
            syn_row("{v6}", "", &v6),
            syn_row("{short}", "", &short_sock),
        ]);
        let rows = rows_in_buffer(&buf);
        assert_eq!(syn_ids(&rows), ["{desc}", "{id}", "{prefix}"]);
        assert_eq!(
            rows[0].name, "Realtek PCIe GbE Family Controller",
            "FriendlyName 空 ⇒ 走 Description"
        );
        assert_eq!(rows[1].name, "{id}", "两枚显示名都空 ⇒ 走 id");
        assert_eq!(
            (rows[2].address.as_str(), rows[2].prefix_len),
            ("192.168.1.30", 24),
            "前缀 0 与 33 的单播被跳过，链继续找到第三枚"
        );
    }

    /// 判据：栅栏四条——节点自报长度不足只丢本行 / 本地址且链照走、`Next` 越出窗口即停止收行、
    ///   窗口之外的完整节点不收、空窗口不收。
    /// 可证伪（三条均已注入实测，各只让本用例转红）：删 `rows_in_buffer` 的
    ///   `self_len_ok::<IP_ADAPTER_ADDRESSES_LH>` 腿 ⇒ 第 1 段多收 `{a}`；删 `first_private_v4`
    ///   的单播长度腿 ⇒ 第 2 段拿到那枚短节点自带的地址；把窗口放回整个分配区 ⇒ 第 4 段多收 `{w2}`。
    #[test]
    fn synthetic_buffer_fences_on_length_and_window() {
        let good = [syn_private([192, 168, 1, 20], 24)];
        let adapter_bytes = size_of::<IP_ADAPTER_ADDRESSES_LH>();
        let short_node = SynAdapter {
            len: (adapter_bytes - 8) as u32,
            ..syn_row("{a}", "短节点", &good)
        };
        let buf = syn_build(&[short_node, syn_row("{b}", "下一行", &good)]);
        assert_eq!(
            syn_ids(&rows_in_buffer(&buf)),
            ["{b}"],
            "自报长度不足的节点丢掉，但链仍按 Next 走到下一行"
        );

        let short_uni = [
            SynUni {
                len: (size_of::<IP_ADAPTER_UNICAST_ADDRESS_LH>() - 8) as u32,
                ..syn_private([192, 168, 1, 50], 24)
            },
            syn_private([192, 168, 1, 51], 24),
        ];
        let buf = syn_build(&[syn_row("{u}", "单播短节点", &short_uni)]);
        let rows = rows_in_buffer(&buf);
        assert_eq!(
            rows.iter().map(|r| r.address.as_str()).collect::<Vec<_>>(),
            ["192.168.1.51"],
            "自报长度不足的单播只丢这一个地址，链继续"
        );

        let (_, _, _, _, total) = syn_layout();
        let wild = SynAdapter {
            next: Some(total + 4096),
            ..syn_row("{wild}", "链指块外", &good)
        };
        let buf = syn_build(&[wild]);
        assert_eq!(
            syn_ids(&rows_in_buffer(&buf)),
            ["{wild}"],
            "Next 越出窗口 ⇒ 停止收行而不是读脏数据"
        );

        // tail 槽里放第二枚**形状完整**的节点（它的名字串与单播都在窗口内），只把窗口砍掉尾部
        //   一枚节点槽 ⇒ 收不到它：区分「块内」与「系统写过的区域」两把栅栏。
        let (uni_at, _, _, tail_at, _) = syn_layout();
        assert!(uni_at <= tail_at, "tail 槽必须在各区之后");
        let two = syn_build(&[
            SynAdapter {
                next: Some(tail_at),
                ..syn_row("{w1}", "甲", &good)
            },
            SynAdapter {
                at: Some(tail_at),
                ..syn_row("{w2}", "乙", &good)
            },
        ]);
        assert_eq!(
            syn_ids(&rows_in_buffer(&two)),
            ["{w1}", "{w2}"],
            "整块都在窗口内 ⇒ 两行都收"
        );
        let written = two.len() - adapter_bytes / size_of::<u64>();
        assert_eq!(
            syn_ids(&rows_in_buffer(&two[..written])),
            ["{w1}"],
            "窗口砍掉 tail 槽 ⇒ 形状完整的第二枚也不收（栅栏 = 写过的区域，不是分配区）"
        );
        assert!(rows_in_buffer(&[]).is_empty(), "空窗口不收行");
    }

    /// 判据：`name_of` 的三条腿各钉一次，回落顺序 FriendlyName → Description → id。
    /// 可证伪：把前两腿对调 ⇒ 第 1 条转红；把末腿换成 `String::new()` ⇒ 第 3 条转红。
    #[test]
    fn name_fallback_is_friendly_then_description_then_id() {
        assert_eq!(name_of("WLAN", "Realtek", "guid"), "WLAN");
        assert_eq!(name_of("", "Realtek", "guid"), "Realtek");
        assert_eq!(name_of("", "", "guid"), "guid");
    }

    /// 判据：奇地址的名字指针按「对齐腿不合格」当成取不到（返回空串），行本身仍进结果并由回落链
    ///   给出名字——✗ 不得直接解引用不对齐的指针。
    /// 可证伪（已注入实测）：删 `span_ok` 的 `is_multiple_of(align_of::<T>())` 一腿 ⇒ 本用例不再
    ///   是「断言红」而是**进程直接终止**——运行时按 `Misaligned_pointer_dereference` 断言
    ///   （debug 构建的裸指针解引用检查），比断言更硬。这正说明该腿承重：✗ 不得为了让用例好读而放宽。
    #[test]
    fn synthetic_buffer_rejects_misaligned_name_pointer() {
        let good = [syn_private([192, 168, 1, 20], 24)];
        let odd = SynAdapter {
            description: "描述名",
            friendly_odd: true,
            ..syn_row("{odd}", "WLAN", &good)
        };
        let buf = syn_build(&[odd]);
        let rows = rows_in_buffer(&buf);
        assert_eq!(syn_ids(&rows), ["{odd}"], "名字指针不对齐不丢整行");
        assert_eq!(
            rows[0].name, "描述名",
            "奇地址 FriendlyName 按空串处理 ⇒ 走 Description"
        );
    }

    /// 判据：`AdapterName` 在窗口内没有终止 NUL ⇒ 整行丢掉（fail-closed），✗ 不得把无终止串的字节
    ///   当 id 用——那要一路读到块外才找得到 NUL，是未定义行为而不是「名字长一点」。
    /// 依据：名字区被填满到窗口末就没有终止符；宽串侧同形态按截断接受（显示名不承重，见
    ///   `wide_to_string`），两处的不对称是有意的。
    /// 可证伪（已注入实测）：删 `ansi_to_string` 的「找不到 NUL ⇒ 空串」腿 ⇒ 断言转红。
    #[test]
    fn ansi_name_without_terminator_drops_the_row() {
        let good = [syn_private([192, 168, 1, 20], 24)];
        let mut filled = syn_build(&[syn_row("{x}", "名字", &good)]);
        let (uni, sin, name, _tail, total) = syn_layout();
        assert!(uni < sin && sin < name, "夹具分区顺序被打乱");
        let base = filled.as_mut_ptr() as usize;
        unsafe {
            for off in name..total {
                syn_put_bytes(base, total, off, b"A");
            }
        }
        assert!(
            rows_in_buffer(&filled).is_empty(),
            "无终止符的 id ⇒ 整行丢掉，✗ 不得越窗取名字"
        );
    }

    /// 判据：枚举在真机能跑通且返回项自洽（✗ 不断言具体网卡名与条数——那是本机口径，换机器即假红）。
    /// 依据：`enumerate` 是 `LanInterface` 的唯一生产构造点，所以「只上报私网候选、前缀合法、
    ///   id 与显示名非空」必须由本条在真机上核一次。
    /// 可证伪：删掉 `first_private_v4` 的私网过滤 ⇒ 本机存在非私网 v4 地址即转红；删掉 `name_of`
    ///   回落 ⇒ 本机存在无名适配器时转红。⚠ 这两类坏数据在真机上**造不出来**，它们的确切证明是
    ///   `synthetic_buffer_applies_row_filters`（私网 / 前缀两段）、
    ///   `synthetic_buffer_falls_back_names_and_skips_bad_addresses`（显示名三级回落与坏地址），
    ///   自报长度与窗口两条腿在 `synthetic_buffer_fences_on_length_and_window`；本条只兜
    ///   「真机跑通 + 自洽」与新栅栏不在真实交付形状上误杀行。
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
