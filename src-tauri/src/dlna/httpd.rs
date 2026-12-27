//! 投播侧 HTTP 服务的唯一对外入口：路由组装、同网段来源门、每 IP 令牌桶、优雅关停。
//!
//! 依赖：`scpd`（描述模板与路径表）/ `soap::dispatch`+`fault_xml`（动作面）/
//!   `events::SubTable`（GENA）/ `renderer::Renderer`（状态机）/ `lan_control::network`
//!   （网卡枚举与同段判定，✗ 不再写第二份枚举）/ `config::with_config`（起线时取身份快照）
//! 提供：`serve`
//!
//! ✓ 本模块只做「搬 bytes 与出状态码」：SOAP 语义在 `soap`、订阅语义在 `events`、
//!   状态机在 `renderer`。✗ 不得在这里判动作、拼响应 XML、或改订阅表内部结构。
//! ✓ 持锁区一律纯内存（网卡表读写、令牌桶扣减），守卫不跨 `await`（架构纪律 1）。
//! ✓ 跨网卡枚举这类系统调用重活只在 `spawn_blocking` 里跑（架构纪律 6）。

use crate::config::with_config;
use crate::dlna::events::{SubAck, SubReject, SubTable};
use crate::dlna::model::{device_udn, friendly_name, limits, make_error, DlnaError, ServiceKind};
use crate::dlna::renderer::Renderer;
use crate::dlna::scpd::{render_description, DESCRIPTION_PATH, SERVICE_PATHS};
use crate::dlna::soap;
use crate::dlna::ssdp::SERVER_TAG;
use crate::lan_control::model::LanInterface;
use crate::lan_control::network;
use crate::process::{append_log, append_verbose_log};
use crate::state::lock_unpoisoned;
use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, DefaultBodyLimit, FromRequest, Request, State};
use axum::http::request::Parts;
use axum::http::{header, Extensions, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Router;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

// ── 窗口常量 ────────────────────────────────────────────

/// 令牌桶的补桶窗口。⚠ 这里的 `1` 不是可调预算，而是 `TOKEN_BUCKET_RATE` 的量纲
///   （「请求数/**秒**」）⇒ 窗口跟着单位走，调速率不需要调窗口。
const REFILL_WINDOW: Duration = Duration::from_secs(1);

/// 网卡表的刷新周期 = 存活通告周期：SSDP 腿按同一节拍 diff 网卡，两条腿共用一个数字，
///   调环境自愈速度只需改 `limits::ALIVE_INTERVAL_SECS` 一处。
/// 位置：取值点唯一（`limits`），本行只做语义绑定，✗ 不得再写裸秒数。
const NET_REFRESH: Duration = Duration::from_secs(limits::ALIVE_INTERVAL_SECS);

// ── 路由表 ──────────────────────────────────────────────

/// 一次路径解析的结果：命中哪类端点 + 哪个服务。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Endpoint {
    Description,
    Scpd(ServiceKind),
    Control(ServiceKind),
    Event(ServiceKind),
    Unknown,
}

/// 路径 → 端点。
/// ✓ 只从 `scpd::SERVICE_PATHS` 派生：描述文档里写给控制点的 URL 与本路由表同源，
///   「模板里有、路由没挂」这类漂移在结构上不可能出现。
/// 位置：路径到端点的唯一映射点，✗ 端点里不得再比一遍路径字面量。
fn endpoint_of(path: &str) -> Endpoint {
    if path == DESCRIPTION_PATH {
        return Endpoint::Description;
    }
    for svc in SERVICE_PATHS.iter() {
        if path == svc.scpd_url {
            return Endpoint::Scpd(svc.kind);
        }
        if path == svc.control_url {
            return Endpoint::Control(svc.kind);
        }
        if path == svc.event_url {
            return Endpoint::Event(svc.kind);
        }
    }
    Endpoint::Unknown
}

/// 端点 → SCPD 常量（同一张表的第二次查，键换成服务档位）。
fn scpd_body(kind: ServiceKind) -> Option<&'static str> {
    SERVICE_PATHS
        .iter()
        .find(|svc| svc.kind == kind)
        .map(|svc| svc.scpd_xml)
}

// ── 同网段门 ────────────────────────────────────────────

/// 本机网卡快照（来源门的比对材料）。
struct Nets {
    /// 只放「私网 + 有前缀」的 IPv4 行——`network::enumerate` 已按此筛过。
    rows: Vec<LanInterface>,
    /// 上次成功枚举的时刻（单调时钟）。
    listed_at: Instant,
    /// 在途枚举的登记时刻：单飞标志**与时钟成对**（判据见 `nets_stale`）。
    started_at: Option<Instant>,
}

impl Nets {
    fn new(rows: Vec<LanInterface>) -> Self {
        Nets {
            rows,
            listed_at: Instant::now(),
            started_at: None,
        }
    }
}

/// 判据：对端与**任一**本机网卡同网段才放行；网卡表为空时按「必须 RFC1918 私网」兜底。
/// ✓ 逐行走 `network::peer_allowed`（掩码比较），✗ 不得比「前三段字符串相同」——
///   /23 与 /16 这类前缀下第三段本就允许不同（判据在 `peer_allowed` 里）。
/// 依据：空表兜底放过的是「别家私网」，而枚举失败时全拦的代价是整台设备对所有人不可用；
///   TCP 已绑 `0.0.0.0`，跨段连得通是前提，挡在应用层只会把故障变成静默。
/// 位置：来源判定只在此函数，✗ 端点里不得再判一遍。
fn source_allowed(peer: IpAddr, rows: &[LanInterface], allow_loopback: bool) -> bool {
    if allow_loopback && is_loopback(peer) {
        return true;
    }
    if rows.is_empty() {
        let IpAddr::V4(v4) = peer else {
            return false;
        };
        return network::is_private_v4(&v4);
    }
    rows.iter()
        .any(|row| network::peer_allowed(peer, row, allow_loopback))
}

/// 回环判定。
/// 依据：`peer_allowed` 自带 `allow_loopback` 腿，但网卡表为空时走的是本模块那条
///   `is_private_v4` 兜底支——回环不属 RFC1918，两腿都放行才测得到「无网卡表 + 测试注入」。
fn is_loopback(peer: IpAddr) -> bool {
    match peer {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => v6.is_loopback(),
    }
}

/// 网卡表是否到期该刷 / 在途是否已失联（纯判定，可在持锁区调用）。
/// 依据：`started_at` 超过 `NET_REFRESH` 仍未落地 ⇒ 认定那次枚举不会回来了，允许重开
///   （全局标志必须有与 profile 无关的单调时钟兜底——架构纪律 9/12）。
fn nets_stale(nets: &Nets, now: Instant) -> bool {
    if let Some(started) = nets.started_at {
        if now.duration_since(started) < NET_REFRESH {
            return false;
        }
    }
    now.duration_since(nets.listed_at) >= NET_REFRESH
}

/// 到期时后台刷一次网卡表。
/// ✓ 单飞：锁内摘判定并登记新时刻（纯内存），`spawn_blocking` 与 `await` 全在锁外，
///   收尾写回时把 `started_at` 归位（标志与清除在同一支任务里成对）。
/// ⚠ 两条腿同时判定「该刷了」最多并发一单：第二单被 `started_at` 挡回，
///   即便漏挡也是「取值同源、后写覆盖前写」⇒ 无害。
/// ✓ 枚举失败保留旧表：空表会把来源门退化成「只认私网」，旧数据比退化更准。
/// 位置：本表由 `serve` 起线灌一次、此后只此函数到期刷；runtime 与 ssdp 的枚举腿
///   各自取表、✗ 不共写 `Nets`。投播侧枚举一律阻塞调用，✗ 不得绕开 `spawn_blocking`
///   在异步上下文直调。
fn refresh_nets(cell: &Arc<Mutex<Nets>>) {
    let claimed = {
        let mut guard = lock_unpoisoned(cell);
        let now = Instant::now();
        if nets_stale(&guard, now) {
            guard.started_at = Some(now);
            true
        } else {
            false
        }
    };
    if !claimed {
        return;
    }
    let sink = Arc::clone(cell);
    tokio::spawn(async move {
        let listed = tokio::task::spawn_blocking(network::enumerate).await;
        // ⚠ 失败腿不进锁、不写表 ⇒ 保留旧数据；日志必须紧贴本行的判定（判据见函数头）。
        let rows = match listed {
            Ok(Ok(rows)) => Some(rows),
            Ok(Err(err)) => {
                append_verbose_log(&format!("[dlna] 网卡表刷新跳过，枚举失败: {}", err.code));
                None
            }
            Err(_) => {
                append_verbose_log("[dlna] 网卡表刷新跳过，枚举任务被取消");
                None
            }
        };
        let mut guard = lock_unpoisoned(&sink);
        if let Some(rows) = rows {
            guard.rows = rows;
            guard.listed_at = Instant::now();
        }
        guard.started_at = None;
    });
}

// ── 每 IP 令牌桶 ────────────────────────────────────────

/// 一个来源在**当前窗口**里的剩余额度（`window` 是窗口起点，命中不刷新它）。
struct Bucket {
    left: u32,
    window: Instant,
}

/// 每来源 IP 的令牌桶表。
/// ✓ 只按 IPv4 记账；✗ 不得按 `SocketAddr` 记账——对端每换一个临时端口就重置一次额度，
///   等于没有额度。
struct RateGate {
    map: Mutex<HashMap<Ipv4Addr, Bucket>>,
}

impl RateGate {
    fn new() -> Self {
        RateGate {
            map: Mutex::new(HashMap::new()),
        }
    }

    /// 判据：取走一枚令牌，额度用尽回 `false`。
    /// ✓ 整窗过期即删条目：删掉与「补满」等价（新条目天生满桶），而删掉让表的大小只随
    ///   「一秒内真正来过的地址数」增长——留着条目才是无界内存的入口。
    /// 依据：`window` 不随命中刷新，否则持续打满的来源永远跨不过窗口边界，
    ///   速率限制会退化成「一次 120 件的总量限制」。
    fn take(&self, peer: Ipv4Addr, now: Instant) -> bool {
        let mut map = lock_unpoisoned(&self.map);
        map.retain(|_, bucket| now.duration_since(bucket.window) < REFILL_WINDOW);
        let bucket = map.entry(peer).or_insert(Bucket {
            left: limits::TOKEN_BUCKET_RATE,
            window: now,
        });
        if bucket.left == 0 {
            return false;
        }
        bucket.left -= 1;
        true
    }
}

// ── 状态 ────────────────────────────────────────────────

/// 起线时取一次的设备身份。
/// ✓ 快照而非现读：`serve` 的签名不携带配置，配置变更走「停旧起新」整条腿，
///   ✗ 不得在本模块为「改个设备名」开第二条热更新路径。
/// 依据：`dlna_uuid` 由装配腿保证非空（首启生成只有一条腿，见 `model::new_uuid`）；
///   本模块 ✗ 不生成、✗ 不落盘。
struct Identity {
    name: String,
    udn: String,
}

/// 路由与门共用的请求上下文。
#[derive(Clone)]
struct HttpState {
    renderer: Arc<Renderer>,
    subs: Arc<SubTable>,
    identity: Arc<Identity>,
    nets: Arc<Mutex<Nets>>,
    rate: Arc<RateGate>,
    /// 在途请求的并发闸（许可数 = `limits::MAX_CONCURRENT_CONNS`）。
    /// ✓ 必须是 `Arc`：`HttpState` 按请求克隆，克隆出去的状态要共享同一把闸，
    ///   每份克隆各持一枚信号量就等于没有上界。
    conns: Arc<Semaphore>,
    port: u16,
    /// ✓ 只允许测试构造点置真（放行回环对端与无 `ConnectInfo` 的注入形态），
    ///   ✗ 生产构造点必须置 false：真机对端不可能是本机回环。
    allow_loopback: bool,
}

// ── 组装 ────────────────────────────────────────────────

/// 组装路由：端点表 + body 限额 + 来源门。
/// ✓ 层序固定：`.layer` 后加者在外 ⇒ 门在最外、限额在内——被来源挡掉的请求读不到体，
///   过了门的请求才受 `limits::MAX_BODY` 约束。
/// ✓ 只有 `fallback` 一枚挂载点：路径全部由 `endpoint_of` 现算，✗ 不得另挂一份字面量
///   路由表（两处路径清单必然改一半，而改一半的表现是控制点 404，只有真机能看见）。
fn router(state: HttpState) -> Router {
    Router::new()
        .fallback(route)
        .layer(DefaultBodyLimit::max(limits::MAX_BODY))
        .layer(axum::middleware::from_fn_with_state(state.clone(), gate))
        .with_state(state)
}

/// 来源门：同网段判定 → 每 IP 额度 → 并发许可 → 到期刷表，四档都在读体之前。
/// ✓ 对端只从 `ConnectInfo` 取；取不到时**只有**测试注入档按回环继续。
/// 依据：`oneshot` 不自动带 `ConnectInfo`，「取不到就放行」会让全部路由测试绕过来源门，
///   同段判据等于没测（同形判据见局域网侧 `peer_of`）。
/// 位置：403 与 429 只在本函数出码；503 另有 `subreject_status` 的表满档（两条来源，
///   ✗ 不得合并——一条限的是连接数、一条限的是订阅数）。
async fn gate(
    State(state): State<HttpState>,
    req: Request,
    next: axum::middleware::Next,
) -> Response {
    let Some(peer) = peer_of(&state, req.extensions()) else {
        append_verbose_log(&format!(
            "[dlna] 无对端地址的连接被拒（测试注入档 {}）",
            state.allow_loopback
        ));
        return bare(StatusCode::FORBIDDEN);
    };
    let now = Instant::now();
    let (allowed, due) = {
        let guard = lock_unpoisoned(&state.nets);
        (
            source_allowed(peer, &guard.rows, state.allow_loopback),
            nets_stale(&guard, now),
        )
    };
    if !allowed {
        append_verbose_log(&format!("[dlna] 非本机网段的来源被拒: {peer}"));
        return bare(StatusCode::FORBIDDEN);
    }
    if let IpAddr::V4(v4) = peer {
        if !state.rate.take(v4, now) {
            append_verbose_log(&format!("[dlna] 来源 {v4} 超过每秒额度"));
            return bare(StatusCode::TOO_MANY_REQUESTS);
        }
    }
    // ✓ 并发许可在**读体之前**取，取不到当场回 503：许可要覆盖整条请求腿（含读体与派发），
    //   挪进 handler 就等于让超限的请求先把体读完再拒。
    // 依据：`try_acquire` 不排队——排队会把上界从「同时在途数」退化成「排队深度」，socket
    //   一个都没少占；503 与订阅表满同码，控制点对「稍后再试」已有退避分支。
    let Ok(permit) = state.conns.clone().try_acquire_owned() else {
        append_verbose_log("[dlna] 在途请求达到并发上界，拒 503");
        return bare(StatusCode::SERVICE_UNAVAILABLE);
    };
    // ✓ 刷新挂在请求路径的**外侧**：只登记后台任务，不 await——在请求里同步枚举
    //   等于把系统调用重活放到服务侧关键路径（纪律 6）。
    if due {
        refresh_nets(&state.nets);
    }
    let resp = next.run(req).await;
    // 归还许可：显式 `drop` 而不是把绑定改成下划线形参（RAII 守卫不得以 `_` 开头，架构纪律 3）。
    drop(permit);
    resp
}

/// 取对端地址；`allow_loopback`（测试注入档）同时兜住「没有 `ConnectInfo`」的形态。
fn peer_of(state: &HttpState, extensions: &Extensions) -> Option<IpAddr> {
    extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0.ip())
        .or_else(|| {
            state
                .allow_loopback
                .then_some(IpAddr::V4(Ipv4Addr::LOCALHOST))
        })
}

// ── 端点 ────────────────────────────────────────────────

/// 唯一的分派点：路径 → 端点，方法 → 405。
/// ✓ 方法不匹配回 405 而不是 404：部分控制点用「这个 URL 在不在」推断设备实现了什么，
///   404 会被读成「这台设备没有该服务」，整台机器从列表里消失。
/// 依据：GENA 里没有 `RENEW` 方法（续订 = 带 `SID` 的 `SUBSCRIBE`），设计上点名要接，
///   故两形态并进同一支续订逻辑（判据见 `event_call`）。
async fn route(State(state): State<HttpState>, req: Request) -> Response {
    let method = req.method().clone();
    let is_get = method == Method::GET;
    let is_post = method == Method::POST;
    let (parts, body) = req.into_parts();
    match endpoint_of(parts.uri.path()) {
        Endpoint::Description if is_get => description_call(&state, &parts.headers).await,
        Endpoint::Scpd(kind) if is_get => match scpd_body(kind) {
            Some(xml) => xml_response(StatusCode::OK, xml.to_string()),
            None => bare(StatusCode::NOT_FOUND),
        },
        Endpoint::Control(kind) if is_post => soap_call(kind, &state, parts, body).await,
        Endpoint::Event(kind) => {
            event_call(kind, &state, &method, &parts.headers, parts.extensions).await
        }
        Endpoint::Unknown => bare(StatusCode::NOT_FOUND),
        _ => bare(StatusCode::METHOD_NOT_ALLOWED),
    }
}

/// 描述文档：`URLBase` 优先取对端实际用的 `Host`，取不到才回落本机网卡表首行。
/// 依据：`Host` 是控制点自己拼进 LOCATION 的那个地址，多网卡下它比任何固定行都对；
///   ✗ 不得用 `ConnectInfo` 的**本地**地址（axum 只给对端地址）。
async fn description_call(state: &HttpState, headers: &HeaderMap) -> Response {
    let ip = host_addr(headers).unwrap_or_else(|| {
        lock_unpoisoned(&state.nets)
            .rows
            .first()
            .and_then(|row| row.address.parse::<Ipv4Addr>().ok())
            .unwrap_or(Ipv4Addr::LOCALHOST)
    });
    xml_response(
        StatusCode::OK,
        render_description(
            &state.identity.name,
            &state.identity.udn,
            &ip.to_string(),
            state.port,
        ),
    )
}

/// 判据：`Host` 头只接受「点分 IPv4[:端口]」，其余形态（主机名、IPv6 字面量、前导零地址）
///   一律 `None` 走网卡表兜底。
/// 依据：本服务只绑 IPv4，`URLBase` 里的地址必须能被同一网段的对端直接回连；按地址解析
///   而不是按字符串截取，可以让畸形 `Host` 变体全部走拒绝腿（局域网侧 `split_authority`
///   同款口径，那份是私有实现，此处只服务投播描述文档）。
fn host_addr(headers: &HeaderMap) -> Option<Ipv4Addr> {
    let raw = headers.get(header::HOST)?.to_str().ok()?;
    let head = match raw.split_once(':') {
        Some((host, _)) => host,
        None => raw,
    };
    head.parse::<Ipv4Addr>().ok()
}

/// GENA 事件入口：`SUBSCRIBE`（带 `SID` 即续订）/ `RENEW` / `UNSUBSCRIBE`。
/// ✓ 方法白名单之外一律 405：`GET` 一类在 GENA 里没有订阅语义，当成订阅处理会让对端
///   以为订阅成立并开始等事件。
/// ✓ `TIMEOUT` / `SID` 的值解析与合法性判定全在 `events` 侧，本处只搬运（判据见
///   `SubTable::handle_*`）；拒绝原因 → 状态码的映射只在 `subreject_status`。
/// ✓ 续订与退订两条腿必须把 `peer` 一并交给 `events` 侧比对（判据见 `events::Entry::subscriber`）：
///   本处是唯一拿得到对端地址的地方，漏传一次就是 SID 绑源整条防线失效。
/// ⚠ `CALLBACK` 是唯一的例外：本处只搬**头在场性**（带没带该头，见 `callback_hdr`），
///   值本身怎么判仍在 `events` 侧——把在场性也交给下游就等于把 400 与 412 两档合成一档。
async fn event_call(
    kind: ServiceKind,
    state: &HttpState,
    method: &Method,
    headers: &HeaderMap,
    extensions: Extensions,
) -> Response {
    let verb = method.as_str();
    if verb != "SUBSCRIBE" && verb != "UNSUBSCRIBE" && verb != "RENEW" {
        return bare(StatusCode::METHOD_NOT_ALLOWED);
    }
    let peer = peer_of(state, &extensions).and_then(|addr| match addr {
        IpAddr::V4(v4) => Some(v4),
        IpAddr::V6(_) => None,
    });
    // ⚠ 来源门已保证 v4，这里只是「拿不到就不外推」的兜底档：给不了对端地址就没法做
    //   回调同段校验，按拒绝出码而不是放行。
    let Some(peer) = peer else {
        return bare(StatusCode::FORBIDDEN);
    };
    let sid = header_of(headers, "SID");
    if verb == "UNSUBSCRIBE" {
        return match state.subs.handle_unsubscribe(&sid, peer) {
            Ok(()) => bare(StatusCode::OK),
            Err(reject) => bare(subreject_status(reject)),
        };
    }
    if verb == "RENEW" || !sid.is_empty() {
        return match state.subs.handle_renew(&sid, peer).await {
            Ok(ack) => sub_response(&ack),
            Err(reject) => bare(subreject_status(reject)),
        };
    }
    let callback = callback_hdr(headers);
    let timeout = header_opt(headers, "TIMEOUT");
    match state
        .subs
        .handle_subscribe(kind, callback, timeout.as_deref(), peer)
        .await
    {
        Ok(ack) => sub_response(&ack),
        Err(reject) => bare(subreject_status(reject)),
    }
}

/// 判据：`SubReject` → HTTP 状态码的**唯一**映射点（纯函数，可单测直打）；
///   ✓ 未知 / 已过期的 `SID` 出 **412**，✗ 不得出 404。
/// 依据：GENA 把「手里的 SID 已失效」编码为 412 Precondition Failed，订阅者栈据此把本地订阅
///   标记失效并走重新 SUBSCRIBE；404 在控制点的错误分类里只是「URL 不存在」，**不触发重订**。
///   过期条目由 `take_jobs` 主动扫掉，故「TTL 到点后控制点来 RENEW」是每次掉线重连都会走的
///   常规路径——回 404 的后果是控制点继续以为订阅有效、不再发 SUBSCRIBE，设备侧从此静默无事件。
///   Go 蓝本同档全部 412（`renderer.go:100` 续订查不到、`renderer.go:114` 退订查不到），
///   其 `event.go` 的 `Renew/Unsubscribe` 只回 bool、状态码全在 handler 侧且没有 404 出口。
///   余下分档按 GENA 1.0：头部非法 400 / 回调不可接受 **与** 不带 `CALLBACK` 头的订阅 412
///   （同一枚 `Precondition`，两条来源，路由级各留一条用例，✗ 不得合并成一条）/
///   服务端资源不足 503（表满那一档取 503 是要对照蓝本钉死的一条）。
/// 位置：拒绝原因出码只在此函数；`NotFound` 与 `Precondition` 同码不同档（语义差留在枚举侧，
///   供日志与将来分档），✗ 端点里不得各自再映一次。
fn subreject_status(reject: SubReject) -> StatusCode {
    match reject {
        SubReject::BadRequest => StatusCode::BAD_REQUEST,
        SubReject::Precondition => StatusCode::PRECONDITION_FAILED,
        // ✓ 与 `Precondition` 同码，判据见本函数头注释（蓝本 `renderer.go:100/114`）。
        SubReject::NotFound => StatusCode::PRECONDITION_FAILED,
        SubReject::TooMany => StatusCode::SERVICE_UNAVAILABLE,
    }
}

/// SOAP 控制入口：读体 → `soap::dispatch` → 成功回响应体、故障回 Fault 信封。
/// ✓ 非 UTF-8 体回 400 且不带 Fault 信封：连信封语法都没有，出码点就没有动作名可写
///   （Go 蓝本 `renderer.go` 的 `controlHandler` 同款：不可解析 → `http.Error` 400）。
/// ✓ 故障走 **HTTP 500 + Fault 体**：UPnP 设备架构把动作失败定义为 500 带 Fault 信封，
///   Go 蓝本逐字照此（先 `WriteHeader(500)` 再写 `soapFault`）；Macast **没有 Fault 出口**，
///   动作失败仍回 200 成功形态封套（其 `protocol.py` 全目录检索 Fault / UPnPError / errorCode
///   零命中）——这恰是取 500 的更强依据：200 档下只按状态码分流的对端根本读不到错误码。
///   取 500 的依据是「只按状态码分流的对端不会把故障读成成功」，两蓝本的不一致记进任务报告。
/// 位置：`fault_xml` 的唯一调用点在此。
async fn soap_call(kind: ServiceKind, state: &HttpState, parts: Parts, body: Body) -> Response {
    // ✓ 来源标签取 `ConnectInfo` 的 **`ip:port` 全形态**（界面要分清同 IP 的多个控制点），
    //   取不到就是 `None`：来源门（`peer_of`）已放行测试注入档，那档没有 `ConnectInfo`，
    //   ✗ 不得在这里补一个假地址让「来源未知」看起来像有来源。
    let source = parts
        .extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0.to_string());
    // ✓ 读体必须裹时长上界（`limits::BODY_READ_MS`）：控制点先声明 `Content-Length` 再逐字节
    //   滴体时 `Bytes::from_request` 会一直等，而这条腿正占着一格并发许可与一枚 socket；
    //   到点直接 408 断连，✗ 不得无限期等下去（字节数上界另有 `DefaultBodyLimit`，两档不重叠）。
    let read = Bytes::from_request(Request::from_parts(parts, body), state);
    let timeout = tokio::time::timeout(Duration::from_millis(limits::BODY_READ_MS), read);
    let bytes = match timeout.await {
        Ok(Ok(bytes)) => bytes,
        // ✓ 保留拒绝形态自带的状态码（超限 413 / 读失败 400）：折成一档会把
        //   `limits::MAX_BODY` 生效的唯一可见证据抹掉。
        Ok(Err(rejection)) => return close_conn(rejection.into_response()),
        Err(_) => return bare(StatusCode::REQUEST_TIMEOUT),
    };
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return bare(StatusCode::BAD_REQUEST);
    };
    match soap::dispatch(kind, text, &state.renderer, source.as_deref()).await {
        Ok(payload) => xml_response(StatusCode::OK, payload),
        Err(fault) => {
            // ✓ 故障分支留一条详细级日志：`SoapFault` 不带动作名（底座契约），没有这一行
            //   真机排查就只剩「控制点说没反应」，而 500 本身不指向任何服务。
            append_verbose_log(&format!("[dlna] 动作失败: {kind:?} 码 {}", fault.code));
            xml_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                soap::fault_xml(fault.code, &fault.description),
            )
        }
    }
}

// ── 响应构造 ────────────────────────────────────────────

/// 判据：本模块构造的**每一条**响应都必须带 `Connection: close`，出口只有 `close_conn`
///   一枚（三枚构造器与 axum 拒绝体早退腿都过它）；✗ 不得只在成功腿补头、把拒码早退分支漏掉。
///   ⚠ 「本模块构造」是含界口径：hyper 在协议解析层自造的 400/431 不经这里，头管不到。
/// 依据：投播侧的 SOAP / GENA 是短连接语义——控制点每次动作一条连接，留着 keep-alive 只是让
///   空闲 socket 挂在监听上：每个静默的控制点占一枚 fd 与一个连接任务，直到 TCP 自己超时，
///   而本进程没有空闲计时器预算。回 `close` 后由对端断开，fd 与连接任务即回收。
///   ⚠ `MAX_CONCURRENT_CONNS` 许可按在途请求计、空闲连接不占，fd 回收靠的是这道头而非许可。
///   合法控制点无感（本就不会复用连接；两家蓝本同样逐响应关连接）。
/// 位置：头值只在 `close_conn` 写一次，✗ 构造器里不得各拼一份字面量。
fn close_conn(mut resp: Response) -> Response {
    resp.headers_mut()
        .insert(header::CONNECTION, HeaderValue::from_static("close"));
    resp
}

/// 判据：协议响应只有三枚出口（`xml_response` / `sub_response` / `bare`）。
///   ✗ 不得在端点里各拼 `Response::new`——`Content-Type` 是 SOAP 对端解析的前提，
///   漏一次的表现为「控制点收到 200 却什么都不显示」。
/// 依据：UPnP 规定 SOAP 响应是 `text/xml`；两家蓝本同款带 `charset="utf-8"` 引号形态。
fn xml_response(status: StatusCode, body: String) -> Response {
    close_conn(
        Response::builder()
            .status(status)
            .header(
                header::CONTENT_TYPE,
                HeaderValue::from_static(r#"text/xml; charset="utf-8""#),
            )
            .body(Body::from(body))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
    )
}

/// 订阅受理响应：`SID` + 生效 `TIMEOUT` + 产品署名 `Server`，空体。
/// 依据：GENA 要求回**服务端实际生效**的超时（被 `SUBSCRIPTION_MAX_TTL_SECS` 截断后的值），
///   ✗ 不得把请求头原样回显——对端会按自己请求的时长维护一条早已过期的订阅。
/// ✓ `Server:` 取 `ssdp::SERVER_TAG` 那一枚产品标识常量：SSDP 通告与 GENA 受理响应必须
///   署同一个名，控制点按 `Server` 做设备归类与兼容性分流时才会把两条腿认成同一台设备
///   （UPnP 架构 §4.3.16 的 `SERVER` 头；Macast 的订阅响应同样带该头）。
/// 位置：受理响应的构造点只在此处；署名串的唯一口径在 `ssdp::SERVER_TAG`。
fn sub_response(ack: &SubAck) -> Response {
    close_conn(
        Response::builder()
            .status(StatusCode::OK)
            .header("SID", ack.sid.as_str())
            .header("TIMEOUT", format!("Second-{}", ack.timeout_secs))
            .header("Server", SERVER_TAG)
            .header(header::CONTENT_LENGTH, "0")
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
    )
}

/// 无体出口：拒绝码与 `UNSUBSCRIBE` 的 200 收尾共用同一实现点。
/// 依据：显式 `Content-Length: 0` 是「本响应确定没有体」的口径，缺了它部分对端会等体超时。
fn bare(status: StatusCode) -> Response {
    close_conn(
        Response::builder()
            .status(status)
            .header(header::CONTENT_LENGTH, "0")
            .body(Body::empty())
            .unwrap_or_else(|_| status.into_response()),
    )
}

/// 读一个头（缺失或非 ASCII 折成空串）。
fn header_of(headers: &HeaderMap, name: &str) -> String {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .trim()
        .to_string()
}

/// 读一个头的「有值 / 无值」语义（`None` = 头缺席或值全空白）。
/// ✓ 只用于「空值另有含义」的头，✗ 不得拿来取 `CALLBACK`——`CALLBACK` 要的是**头在场性**
///   （见 `callback_hdr`），把「在场但值为空」折进 `None` 就等于抹掉 `events` 侧的 400 档。
/// 依据：空 `TIMEOUT` 不是无限（GENA 里它按缺省处理），而空 `CALLBACK` 是坏头，两档不同形。
fn header_opt(headers: &HeaderMap, name: &str) -> Option<String> {
    let value = header_of(headers, name);
    (!value.is_empty()).then_some(value)
}

/// 取 `CALLBACK` 的**头在场性**：`None` = 不带该头，`Some(值)` = 带了该头（值可为空串）。
/// ✗ 不得在此判合法性，也不得把空值折成 `None`——两档的出码不同（缺头 412 / 空值 400），
///   口径全在 `events::handle_subscribe`。
/// 依据：蓝本 `renderer.go:103-107` 对空 `CALLBACK` 一律 412；本仓把「头在但读不出值」再分一档
///   400，前提就是 httpd 这条腿能把在场性传下去。非 ASCII 头按「在场且值为空」处理（读不出
///   就是坏头，落 400 而不是落「缺头」）。
/// 位置：`CALLBACK` 的在场性判定只在此处，`events` 侧只认收到的 `Option` 形态。
fn callback_hdr(headers: &HeaderMap) -> Option<&str> {
    let raw = headers.get("CALLBACK")?;
    Some(raw.to_str().unwrap_or_default().trim())
}

// ── 生命周期 ────────────────────────────────────────────

/// 绑定 `0.0.0.0:port` 并服务到 `stop` 置位；绑定失败回 `DlnaError`。
/// ✓ 绑 `0.0.0.0` 而**不是**选定网卡地址（与局域网控制的单网卡绑定是有意差异）：
///   控制点可能从任意一块同段网卡进来，网卡变更因此不需要重绑 TCP。
/// ✗ 绑定失败不得自动换端口重试：换端口 = 换 `LOCATION`，那是用户没要求的动作。
/// ✓ 关停次序：先 `with_graceful_shutdown` 收尾，超过 `GRACEFUL_SHUTDOWN_MS` 仍未结束
///   就从外侧放弃这一支 future（放弃即拆掉在途连接）。只等优雅收尾会让关停腿无限挂住——
///   它不保证已建立的长连接自己结束（局域网侧同形判据），而这条腿挂在退出路径上。
pub async fn serve(
    port: u16,
    renderer: Arc<Renderer>,
    subs: Arc<SubTable>,
    mut stop: tokio::sync::watch::Receiver<bool>,
) -> Result<(), DlnaError> {
    let listener = match tokio::net::TcpListener::bind(("0.0.0.0", port)).await {
        Ok(listener) => listener,
        Err(err) => {
            append_log(&format!("[dlna] 投播端口 {port} 绑定失败: {err}"));
            return Err(make_error("tcp-busy"));
        }
    };
    // ✓ 身份与网卡表都在起线时取一次：配置变更走整条「停旧起新」腿，本模块不热更新。
    let (name, uuid) = with_config(|cfg| (cfg.dlna_name.clone(), cfg.dlna_uuid.clone()));
    let identity = Arc::new(Identity {
        name: friendly_name(&name),
        udn: device_udn(&uuid),
    });
    let enumerated = tokio::task::spawn_blocking(network::enumerate)
        .await
        .ok()
        .and_then(|rows| rows.ok())
        .unwrap_or_default();
    if enumerated.is_empty() {
        // ✓ 空表不拦下起线：来源门退化成「只认私网」，比设备整台不可用好（判据见
        //   `source_allowed`），失败原因留在详细级日志。
        append_verbose_log(&format!(
            "[dlna] 起线时未枚举到可用网卡，来源门按私网兜底: {port}"
        ));
    }
    let state = HttpState {
        renderer,
        subs,
        identity,
        nets: Arc::new(Mutex::new(Nets::new(enumerated))),
        rate: Arc::new(RateGate::new()),
        conns: Arc::new(Semaphore::new(limits::MAX_CONCURRENT_CONNS)),
        port,
        allow_loopback: false,
    };
    // ✓ 两支各拿一个 `watch` 接收端克隆：同一信号两路观察（一路收尾、一路计时强拆），
    //   共用一个接收端会在第一支 future 里被移动掉，第二支就读不到值。
    let mut watchdog = stop.clone();
    let served = axum::serve(
        listener,
        router(state).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move { wait_stop(&mut stop).await });
    tokio::select! {
        biased;
        outcome = served => {
            if let Err(err) = outcome {
                // ✓ 监听任务非正常结束要留标准级日志：它是「端口没了却没人报」的唯一线索。
                append_log(&format!("[dlna] 监听任务结束: {err}"));
                return Err(make_error("start-failed"));
            }
            Ok(())
        }
        _ = async {
            wait_stop(&mut watchdog).await;
            tokio::time::sleep(Duration::from_millis(limits::GRACEFUL_SHUTDOWN_MS)).await;
        } => {
            append_log(&format!(
                "[dlna] 优雅关停超过 {}ms 未完成，按强拆收尾",
                limits::GRACEFUL_SHUTDOWN_MS
            ));
            Ok(())
        }
    }
}

/// 等停线信号：`watch` 置位或发送端掉线（装配腿整个没了）都算到点。
/// 依据：发送端被丢弃后 `changed()` 返回 `Err` 且立即就绪，若只等 `true` 值这一支
///   future 会永久挂住，关停窗口就此失效。
async fn wait_stop(stop: &mut tokio::sync::watch::Receiver<bool>) {
    while !*stop.borrow_and_update() {
        if stop.changed().await.is_err() {
            break;
        }
    }
}

// ── 测试 ────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::{
        endpoint_of, host_addr, nets_stale, scpd_body, source_allowed, subreject_status, Endpoint,
        HttpState, Identity, Nets, RateGate, Semaphore, ServiceKind, REFILL_WINDOW, SERVER_TAG,
    };
    use crate::dlna::events::{SubReject, SubTable};
    use crate::dlna::model::limits;
    use crate::dlna::mpv::MpvClient;
    use crate::dlna::renderer::Renderer;
    use crate::dlna::scpd::SERVICE_PATHS;
    use crate::lan_control::model::LanInterface;
    use axum::body::Body;
    use axum::extract::{ConnectInfo, Request};
    use axum::http::{header, HeaderMap, StatusCode};
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    use tower::ServiceExt;

    /// 判据：路径 → 端点必须与描述文档同源（`SERVICE_PATHS`）逐条命中，未知路径落
    ///   `Unknown`（→ 404）；SCPD 常量按服务档位可取回。
    /// 可证伪：把 `SERVICE_PATHS` 里任一条 URL 改掉而不同改本函数 ⇒ 前三个断言转红。
    #[test]
    fn endpoint_table_covers_every_declared_url() {
        assert_eq!(endpoint_of("/description.xml"), Endpoint::Description);
        for svc in SERVICE_PATHS.iter() {
            assert_eq!(endpoint_of(svc.scpd_url), Endpoint::Scpd(svc.kind));
            assert_eq!(endpoint_of(svc.control_url), Endpoint::Control(svc.kind));
            assert_eq!(endpoint_of(svc.event_url), Endpoint::Event(svc.kind));
            assert_eq!(scpd_body(svc.kind), Some(svc.scpd_xml));
        }
        assert_eq!(
            endpoint_of("/rootDesc.xml"),
            Endpoint::Unknown,
            "蓝本的旧路径不该命中"
        );
        assert_eq!(endpoint_of("/"), Endpoint::Unknown);
    }

    /// 判据：`SubReject` 四档出码 = 400 / 412 / 412 / 503——未知 `SID` 与「回调不可接受」同档，
    ///   ✗ 都不得出 404（404 不触发控制点重订，判据见 `subreject_status` 头注释）。
    /// 可证伪：`subreject_status` 里任一支换码 ⇒ 对应断言转红；把 `NotFound` 改回 404 ⇒ 第三条转红。
    #[test]
    fn subreject_maps_to_the_frozen_status_codes() {
        assert_eq!(
            subreject_status(SubReject::BadRequest),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            subreject_status(SubReject::Precondition),
            StatusCode::PRECONDITION_FAILED
        );
        assert_eq!(
            subreject_status(SubReject::NotFound),
            StatusCode::PRECONDITION_FAILED,
            "蓝本 renderer.go:100/114 未知 SID 一律 412，✗ 不是 404"
        );
        assert_eq!(
            subreject_status(SubReject::TooMany),
            StatusCode::SERVICE_UNAVAILABLE,
            "表满必须是 503，不是 507 也不是 500"
        );
    }

    /// 判据：同段与回环（测试注入档）放行，跨段与公网挡下；空网卡表退化成「只认私网」。
    /// 可证伪：把掩码判定换成「前三段相同」⇒ /24 之外的对端会被误放（见下条 /23 断言）；
    ///   把空表分支改成恒真 ⇒ 公网那条转红。
    #[test]
    fn source_gate_follows_subnet_membership() {
        let rows = vec![LanInterface {
            id: "eth0".into(),
            name: "eth0".into(),
            address: "192.168.6.20".into(),
            prefix_len: 23,
            metric: 25,
            physical: true,
        }];
        let same = IpAddr::from([192, 168, 7, 99]);
        let other = IpAddr::from([192, 168, 8, 99]);
        let public = IpAddr::from([8, 8, 8, 8]);
        let loopback = IpAddr::from([127, 0, 0, 1]);
        assert!(
            source_allowed(same, &rows, false),
            "/23 下第三段不同仍算同段"
        );
        assert!(!source_allowed(other, &rows, false), "跨段必须挡");
        assert!(!source_allowed(public, &rows, false), "公网必须挡");
        assert!(!source_allowed(loopback, &rows, false), "生产档不放行回环");
        assert!(source_allowed(loopback, &rows, true), "测试注入档放行回环");
        assert!(source_allowed(same, &[], false), "空表兜底放行私网");
        assert!(!source_allowed(public, &[], false), "空表兜底仍挡公网");
    }

    /// 判据：一秒窗口内最多 `TOKEN_BUCKET_RATE` 次；跨过一个窗口立刻恢复满额；
    ///   额度按 IP 独立。
    /// 可证伪：把 `window` 改成每命中都刷新（打满的来源永不复位）⇒ 恢复那条转红；
    ///   把记账键换成地址+端口 ⇒ 独立那条转红。
    #[test]
    fn token_bucket_is_per_ip_and_refills_on_window_edge() {
        let gate = RateGate::new();
        let now = Instant::now();
        let a = IpAddr::from([192, 168, 7, 9]).to_string().parse().unwrap();
        let b = IpAddr::from([192, 168, 7, 10]).to_string().parse().unwrap();
        for _ in 0..limits::TOKEN_BUCKET_RATE {
            assert!(gate.take(a, now), "额度内的请求必须放行");
        }
        assert!(!gate.take(a, now), "同窗超额必须挡");
        assert!(gate.take(b, now), "额度按来源 IP 独立记账");
        assert!(
            gate.take(a, now + REFILL_WINDOW),
            "跨过补桶窗口必须恢复额度"
        );
    }

    /// 判据：`Host` 头只认「点分 IPv4[:端口]」，主机名 / IPv6 / 空值一律 `None`。
    /// 可证伪：把端口剥离删掉 ⇒ 第一条转红；把解析换成字符串截断 ⇒ 后两条转红。
    #[test]
    fn host_header_only_yields_a_bare_ipv4() {
        let parse = |raw: &str| {
            let mut map = HeaderMap::new();
            map.insert(header::HOST, raw.parse().unwrap());
            host_addr(&map)
        };
        assert_eq!(
            parse("192.168.7.20:17891"),
            Some(Ipv4Addr::new(192, 168, 7, 20))
        );
        assert_eq!(parse("192.168.7.20"), Some(Ipv4Addr::new(192, 168, 7, 20)));
        assert_eq!(parse("[fe80::1]:17891"), None, "IPv6 字面量不进 URLBase");
        assert_eq!(parse("peritray.local"), None, "主机名不做解析");
        assert_eq!(parse(":17891"), None, "空主机名必须回 None");
    }

    /// 判据：网卡表到期才刷、在途不重开、在途失联超过周期后允许重开（单调时钟兜底）。
    /// 可证伪：删掉 `started_at` 的超时腿 ⇒ 最后一条转红（标志会永远悬着）。
    #[test]
    fn net_table_refresh_is_single_flight_with_a_clock_backstop() {
        let mut nets = Nets::new(Vec::new());
        let now = Instant::now();
        assert!(!nets_stale(&nets, now), "刚枚举完不该立刻再刷");
        assert!(nets_stale(
            &nets,
            now + Duration::from_secs(limits::ALIVE_INTERVAL_SECS)
        ));
        nets.started_at = Some(now);
        assert!(
            !nets_stale(&nets, now + Duration::from_secs(1)),
            "在途不重开"
        );
        assert!(
            nets_stale(
                &nets,
                now + Duration::from_secs(limits::ALIVE_INTERVAL_SECS + 1)
            ),
            "失联超过周期必须允许重开"
        );
    }

    /// 测试构造的路由：注入一条 /24 网卡行 + 回环放行档 + 假身份（含 XML 敏感字符）。
    /// ✓ 订阅侧的网卡表与来源门喂同一张表：真 `SubTable` 的回调同段判定读的是它，留空表会让
    ///   带回调的 `SUBSCRIBE` 全落 412（fail-closed 是生产语义，✗ 不得靠桩绕开）。
    fn test_state() -> HttpState {
        HttpState {
            renderer: Renderer::new(Arc::new(MpvClient::stubbed())),
            subs: SubTable::with_interfaces(vec![LanInterface {
                id: "eth0".into(),
                name: "eth0".into(),
                address: "192.168.7.20".into(),
                prefix_len: 24,
                metric: 25,
                physical: true,
            }]),
            identity: Arc::new(Identity {
                name: "客厅 & <音箱>".to_string(),
                udn: "uuid:11111111-2222-4333-8444-555555555555".to_string(),
            }),
            nets: Arc::new(Mutex::new(Nets::new(vec![LanInterface {
                id: "eth0".into(),
                name: "eth0".into(),
                address: "192.168.7.20".into(),
                prefix_len: 24,
                metric: 25,
                physical: true,
            }]))),
            rate: Arc::new(RateGate::new()),
            conns: Arc::new(Semaphore::new(limits::MAX_CONCURRENT_CONNS)),
            port: 17891,
            allow_loopback: true,
        }
    }

    fn req(uri: &str, method: &str, peer: &str, body: Body) -> Request {
        let mut builder = Request::builder()
            .uri(uri)
            .method(method)
            .header(header::HOST, "192.168.7.20:17891");
        if !peer.is_empty() {
            builder = builder.extension(ConnectInfo(
                format!("{peer}:52000").parse::<SocketAddr>().unwrap(),
            ));
        }
        builder.body(body).unwrap()
    }

    async fn send(state: HttpState, r: Request) -> Reply {
        let resp = super::router(state).oneshot(r).await.unwrap();
        Reply {
            status: resp.status(),
            headers: resp.headers().clone(),
            body: axum::body::to_bytes(resp.into_body(), limits::MAX_BODY * 2)
                .await
                .map(|b| String::from_utf8_lossy(&b).to_string())
                .unwrap_or_default(),
        }
    }

    struct Reply {
        status: StatusCode,
        headers: HeaderMap,
        body: String,
    }

    const ENVELOPE: &str = r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:GetTransportInfo xmlns:u="urn:schemas-upnp-org:service:AVTransport:1"><InstanceID>0</InstanceID></u:GetTransportInfo></s:Body></s:Envelope>"#;

    const SET_URI_ENVELOPE: &str = r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:SetAVTransportURI xmlns:u="urn:schemas-upnp-org:service:AVTransport:1"><InstanceID>0</InstanceID><CurrentURI>http://192.168.7.9:10000/a.mp3</CurrentURI></u:SetAVTransportURI></s:Body></s:Envelope>"#;

    /// 判据：`SetAVTransportURI` 经路由成功后，界面快照的来源 = 对端的 **`ip:port`**
    ///   （`DlnaStatus.transport.source` 的唯一数据源就是这个快照）。
    /// 依据：对端地址只在 `ConnectInfo` 里，SOAP 层自己读不到；穿线漏掉的表现是「投播一切正常、
    ///   界面恒显示来源未知」，控制点侧看不出异常 ⇒ 只有路由级用例能同时覆盖「取址 → 传参 → 入表」。
    /// 可证伪：把 `soap_call` 的 `source` 恒传 `None` ⇒ 末条转红；换成只取 `ip()` ⇒ 端口部分转红。
    #[tokio::test]
    async fn control_request_stamps_the_calling_peer() {
        let state = test_state();
        let renderer = Arc::clone(&state.renderer);
        let out = send(
            state,
            req(
                "/service/avt/action",
                "POST",
                "192.168.7.9",
                Body::from(SET_URI_ENVELOPE),
            ),
        )
        .await;
        assert_eq!(out.status, StatusCode::OK, "装载本身失败: {}", out.body);
        assert_eq!(
            renderer.snapshot().source.as_deref(),
            Some("192.168.7.9:52000"),
            "来源要带端口——同一台控制点的多条连接得能分开"
        );
    }

    /// 判据：跨网段与公网来源的 POST 一律 403；同段来源打到 dispatch（桩默认回 200 空体）。
    /// 可证伪：把 `source_allowed` 的判定取反 ⇒ 三条断言一起转红；把 `allow_loopback`
    ///   改成生产档恒真 ⇒ 公网那条转红。
    #[tokio::test]
    async fn cross_subnet_requests_are_refused() {
        let out = send(
            test_state(),
            req(
                "/service/avt/action",
                "POST",
                "203.0.113.9",
                Body::from(ENVELOPE),
            ),
        )
        .await;
        assert_eq!(out.status, StatusCode::FORBIDDEN, "公网来源必须挡在门外");
        assert_eq!(out.body, "", "挡下的请求不得被读到体");
        assert_eq!(
            send(
                test_state(),
                req(
                    "/service/avt/action",
                    "POST",
                    "192.168.8.9",
                    Body::from(ENVELOPE)
                )
            )
            .await
            .status,
            StatusCode::FORBIDDEN,
            "同机他段必须挡"
        );
        assert_eq!(
            send(
                test_state(),
                req(
                    "/service/avt/action",
                    "POST",
                    "192.168.7.9",
                    Body::from(ENVELOPE)
                )
            )
            .await
            .status,
            StatusCode::OK,
            "同段来源必须打到 dispatch"
        );
    }

    /// 判据：描述文档端点把配置名以**转义后**的形态送到线上，`URLBase` 由 `Host` 现算，
    ///   UDN 只出现一次。
    /// 可证伪：去掉 `render_description` 的转义 ⇒ 「原始尖括号不得出现」转红；
    ///   `description_call` 改成固定填回环地址 ⇒ `URLBase` 断言转红。
    #[tokio::test]
    async fn description_serves_escaped_name_and_live_host() {
        let out = send(
            test_state(),
            req("/description.xml", "GET", "127.0.0.1", Body::empty()),
        )
        .await;
        assert_eq!(out.status, StatusCode::OK);
        assert!(
            out.body.contains("客厅 &amp; &lt;音箱&gt;"),
            "名字必须成实体: {}",
            out.body
        );
        assert!(
            !out.body.contains("<音箱>"),
            "原始标签留在输出里 = 描述被名字破坏"
        );
        assert!(out
            .body
            .contains("<URLBase>http://192.168.7.20:17891/</URLBase>"));
        assert!(out
            .body
            .contains("uuid:11111111-2222-4333-8444-555555555555"));
        assert_eq!(out.body.matches("uuid:").count(), 1);
    }

    /// 判据：三份 SCPD 都按声明路径可取且以 `text/xml` 送出；未知路径 404；
    ///   描述文档上的非 GET 方法 405。
    /// 可证伪：删掉 `route` 的 `Scpd` 支 ⇒ 三条 200 断言转红；把 `Unknown` 折成 200 ⇒ 404 转红。
    #[tokio::test]
    async fn router_answers_every_declared_url() {
        for svc in SERVICE_PATHS.iter() {
            let out = send(
                test_state(),
                req(svc.scpd_url, "GET", "127.0.0.1", Body::empty()),
            )
            .await;
            assert_eq!(out.status, StatusCode::OK);
            let ctype = out
                .headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default();
            assert!(
                ctype.contains("text/xml"),
                "SCPD 必须以 text/xml 送出: {ctype}"
            );
            assert!(out.body.starts_with("<?xml"), "SCPD 必须带 XML 声明");
        }
        assert_eq!(
            send(
                test_state(),
                req("/nope.xml", "GET", "127.0.0.1", Body::empty())
            )
            .await
            .status,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            send(
                test_state(),
                req("/description.xml", "POST", "127.0.0.1", Body::empty())
            )
            .await
            .status,
            StatusCode::METHOD_NOT_ALLOWED
        );
    }

    /// 判据：`SUBSCRIBE` 成功回真订阅表生成的 `SID`（`uuid:` 形态）+ **服务端生效**的 `TIMEOUT`
    ///   （不是回显请求头）——回调与注入的网卡表同段，走的是真链路而不是桩。
    /// 可证伪：把 `sub_response` 的 TIMEOUT 换成请求头原值（生效值 1800 ≠ 请求里的 999999）⇒ 转红；
    ///   删掉 `SID` 头同样转红；把网卡表灌回空表 ⇒ 状态码落 412，本条首断言转红。
    #[tokio::test]
    async fn subscribe_returns_sid_and_effective_timeout() {
        let mut r = req("/event/avt", "SUBSCRIBE", "127.0.0.1", Body::empty());
        r.headers_mut().insert(
            "CALLBACK",
            "<http://192.168.7.31:49152/event>".parse().unwrap(),
        );
        r.headers_mut()
            .insert("TIMEOUT", "Second-999999".parse().unwrap());
        let out = send(test_state(), r).await;
        assert_eq!(out.status, StatusCode::OK, "同段回调必须被真表受理");
        let sid = out
            .headers
            .get("SID")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        assert!(
            sid.starts_with("uuid:") && sid.len() > 5,
            "受理订阅必须回真表生成的 SID: {sid:?}"
        );
        assert_eq!(
            out.headers.get("TIMEOUT").and_then(|v| v.to_str().ok()),
            Some(format!("Second-{}", limits::SUBSCRIPTION_MAX_TTL_SECS).as_str()),
            "必须回服务端生效的超时，不是请求头原值"
        );
    }

    /// 判据：带 `SID` 的 `SUBSCRIBE`、`RENEW`、`UNSUBSCRIBE` 三条腿各自命中自己的分支，
    ///   且作用在**同一条真订阅**上（先 SUBSCRIBE 拿真 SID；退订后再退一次落 412 = 条目真被摘走）。
    /// 可证伪：把「带 SID 即续订」那一支删掉 ⇒ 续订被当新订阅，回的是另一条 SID，第二条断言转红；
    ///   把 `UNSUBSCRIBE` 并进续订支 ⇒ 退订响应带 SID 且条目没被摘，末两条转红；
    ///   `subreject_status` 把未知 SID 出成 404/200 ⇒ 最后一条转红。
    #[tokio::test]
    async fn renew_and_unsubscribe_reach_their_own_branches() {
        let state = test_state();
        let mut sub = req("/event/rc", "SUBSCRIBE", "127.0.0.1", Body::empty());
        sub.headers_mut().insert(
            "CALLBACK",
            "<http://192.168.7.31:49152/evt>".parse().unwrap(),
        );
        let out = send(state.clone(), sub).await;
        assert_eq!(out.status, StatusCode::OK, "真表同段回调必须受理");
        let sid = out
            .headers
            .get("SID")
            .and_then(|v| v.to_str().ok())
            .expect("SUBSCRIBE 必须回 SID")
            .to_string();
        assert!(sid.starts_with("uuid:"), "SID 形态 {sid}");

        let mut renew = req("/event/rc", "SUBSCRIBE", "127.0.0.1", Body::empty());
        renew.headers_mut().insert("SID", sid.parse().unwrap());
        let out = send(state.clone(), renew).await;
        assert_eq!(out.status, StatusCode::OK);
        assert_eq!(
            out.headers.get("SID").and_then(|v| v.to_str().ok()),
            Some(sid.as_str()),
            "带 SID 的 SUBSCRIBE 走续订，✗ 不得另起一条新订阅"
        );

        let mut ping = req("/event/rc", "RENEW", "127.0.0.1", Body::empty());
        ping.headers_mut().insert("SID", sid.parse().unwrap());
        assert_eq!(
            send(state.clone(), ping).await.status,
            StatusCode::OK,
            "表里存在的 SID 续订必须 200"
        );

        let mut bye = req("/event/rc", "UNSUBSCRIBE", "127.0.0.1", Body::empty());
        bye.headers_mut().insert("SID", sid.parse().unwrap());
        let out = send(state.clone(), bye).await;
        assert_eq!(out.status, StatusCode::OK);
        assert!(!out.headers.contains_key("SID"), "退订响应不带 SID");

        let mut again = req("/event/rc", "UNSUBSCRIBE", "127.0.0.1", Body::empty());
        again.headers_mut().insert("SID", sid.parse().unwrap());
        assert_eq!(
            send(state, again).await.status,
            StatusCode::PRECONDITION_FAILED,
            "退订后同 SID 再退必须 412（触发控制点重订），✗ 不是 404 也不是 200"
        );
    }

    /// 判据：SID 认来源——同一张票只有出票那台主机能续订 / 退订，别主机一律 412，
    ///   且原持有者的条目**不被误摘**（随后仍能续订与退订成功）。
    /// 依据：SID 是 `uuid` 随机票面，猜到极难，但 GENA 请求与订阅响应都明文携带它，
    ///   同段抓包即可读到；不绑来源时任何能路由到本机的宿主都能续别人的订阅，或提前把
    ///   别人的订阅摘掉，表现为「控制点界面上设备时隐时现、事件只发给另一台」。
    /// 可证伪：把 `handle_renew` / `handle_unsubscribe` 的 `entry.subscriber == peer` 比对删掉
    ///   （只按 SID 查表）⇒ 冒名那两条落 200 转红；比对写成「不等就顺手 remove」⇒ 第三条转红。
    #[tokio::test]
    async fn a_sid_only_answers_to_the_host_that_subscribed() {
        let state = test_state();
        let mut sub = req("/event/avt", "SUBSCRIBE", "192.168.7.31", Body::empty());
        sub.headers_mut().insert(
            "CALLBACK",
            "<http://192.168.7.31:49152/event>".parse().unwrap(),
        );
        let sid = send(state.clone(), sub)
            .await
            .headers
            .get("SID")
            .and_then(|v| v.to_str().ok())
            .expect("SUBSCRIBE 必须回 SID")
            .to_string();

        let mut thief_renew = req("/event/avt", "RENEW", "192.168.7.99", Body::empty());
        thief_renew
            .headers_mut()
            .insert("SID", sid.parse().unwrap());
        let out = send(state.clone(), thief_renew).await;
        assert_eq!(
            out.status,
            StatusCode::PRECONDITION_FAILED,
            "别主机拿别人的 SID 续订必须 412"
        );

        let mut thief_bye = req("/event/avt", "UNSUBSCRIBE", "192.168.7.99", Body::empty());
        thief_bye.headers_mut().insert("SID", sid.parse().unwrap());
        assert_eq!(
            send(state.clone(), thief_bye).await.status,
            StatusCode::PRECONDITION_FAILED,
            "别主机拿别人的 SID 退订必须 412"
        );

        let mut owner_renew = req("/event/avt", "SUBSCRIBE", "192.168.7.31", Body::empty());
        owner_renew
            .headers_mut()
            .insert("SID", sid.parse().unwrap());
        assert_eq!(
            send(state.clone(), owner_renew).await.status,
            StatusCode::OK,
            "冒名退订不得把真条目摘掉"
        );

        let mut owner_bye = req("/event/avt", "UNSUBSCRIBE", "192.168.7.31", Body::empty());
        owner_bye.headers_mut().insert("SID", sid.parse().unwrap());
        assert_eq!(send(state, owner_bye).await.status, StatusCode::OK);
    }

    /// 判据：订阅之外的方法（GET / PUT）在事件路径上回 405，不被当订阅处理。
    /// 可证伪：去掉 `event_call` 的方法白名单 ⇒ 本条转红。
    #[tokio::test]
    async fn event_path_rejects_unsupported_methods() {
        assert_eq!(
            send(
                test_state(),
                req("/event/rc", "GET", "127.0.0.1", Body::empty())
            )
            .await
            .status,
            StatusCode::METHOD_NOT_ALLOWED
        );
        assert_eq!(
            send(
                test_state(),
                req("/event/cm", "PUT", "127.0.0.1", Body::empty())
            )
            .await
            .status,
            StatusCode::METHOD_NOT_ALLOWED
        );
    }

    /// 判据：请求体超过 `limits::MAX_BODY` 回 413——这是限额真的挂上的唯一可见证据。
    /// 可证伪：把 `DefaultBodyLimit::max(limits::MAX_BODY)` 换成 `::disable()` ⇒ 本条转红
    ///   （桩的 dispatch 会收到整包并回 200）。
    #[tokio::test]
    async fn oversized_soap_body_is_capped() {
        let big = vec![b'x'; limits::MAX_BODY + 1024];
        let out = send(
            test_state(),
            req(
                "/service/avt/action",
                "POST",
                "192.168.7.9",
                Body::from(big),
            ),
        )
        .await;
        assert_eq!(out.status, StatusCode::PAYLOAD_TOO_LARGE);
    }

    /// 判据：读体只给 `limits::BODY_READ_MS` 的时长上界，永远吐不出完整体的连接必落 **408**，
    ///   ✗ 不得把这条腿无限期吊着。
    /// 依据：`DefaultBodyLimit` 限的是字节数、不限时长——半开连接 / 逐字节滴体的对端让
    ///   `Bytes::from_request` 一直 `Pending`，而这段时间它正占着一格并发许可与一枚 socket，
    ///   64 格填满后整机对局域网彻底拒答（本模块没有空闲连接计时器预算）。
    ///   用例体是一条永不就绪的流（`tokio_stream::pending`），靠 `start_paused` 的虚拟时钟
    ///   让运行时空闲时自动跳到超时点，不占真实 10s。
    /// 可证伪：把 `soap_call` 的 `tokio::time::timeout` 拆成直接 `.await` ⇒ 本条永挂不返回；
    ///   把超时腿的出码从 408 换成 400 / 500 ⇒ 状态断言转红。
    #[tokio::test(start_paused = true)]
    async fn stalled_soap_body_times_out_with_408() {
        let stalled = Body::from_stream(tokio_stream::pending::<
            Result<axum::body::Bytes, std::io::Error>,
        >());
        let out = send(
            test_state(),
            req("/service/avt/action", "POST", "192.168.7.9", stalled),
        )
        .await;
        assert_eq!(
            out.status,
            StatusCode::REQUEST_TIMEOUT,
            "读体到点必须 408，不是让请求挂死"
        );
        assert_eq!(
            out.headers
                .get(header::CONNECTION)
                .and_then(|v| v.to_str().ok()),
            Some("close"),
            "超时腿也要断连，否则许可与 socket 仍被占着"
        );
    }

    /// 判据：在途请求达到 `limits::MAX_CONCURRENT_CONNS` 时新请求当场 **503**，许可归还后
    ///   立刻恢复；✓ 闸只在 `gate` 一处、额度只取那枚常量。
    /// 依据：上界拦的是「同时在途数」，`try_acquire` 不排队——换成排队等待会把上界退化成
    ///   队列深度，socket 一个都没少占，且首个慢请求能拖住全部后续请求的响应时间。
    /// 可证伪：把 `gate` 的 `try_acquire_owned` 换成 `.await` 版 `acquire_owned` ⇒ 首条断言挂死；
    ///   把 `HttpState::conns` 的许可数换成远大于上界的定值 ⇒ 首条转红；把许可泄漏出请求腿
    ///   （如 `std::mem::forget(permit)`）⇒ 末条 `available_permits()` 分账转红。
    ///   ⚠ 删掉显式 `drop(permit)` 本用例**不会**红——RAII 在 `gate` 返回时同样释放，
    ///   显式 drop 的动机是纪律 3（守卫不以 `_` 开头且归还点显式），行为面由分账断言兜。
    #[tokio::test]
    async fn requests_over_the_concurrency_cap_answer_503() {
        let state = test_state();
        let mut held = Vec::new();
        for i in 0..limits::MAX_CONCURRENT_CONNS {
            held.push(
                state
                    .conns
                    .clone()
                    .try_acquire_owned()
                    .unwrap_or_else(|_| panic!("上界内第 {i} 格许可必须拿到")),
            );
        }
        let out = send(
            state.clone(),
            req("/description.xml", "GET", "192.168.7.9", Body::empty()),
        )
        .await;
        assert_eq!(
            out.status,
            StatusCode::SERVICE_UNAVAILABLE,
            "在途数达上界时新请求必须当场拒，✗ 不得排队"
        );
        assert_eq!(
            out.headers
                .get(header::CONNECTION)
                .and_then(|v| v.to_str().ok()),
            Some("close")
        );
        drop(held);
        assert_eq!(
            send(
                state.clone(),
                req("/description.xml", "GET", "192.168.7.9", Body::empty())
            )
            .await
            .status,
            StatusCode::OK,
            "许可归还后必须立刻放行——限的是在途数而非累计数"
        );
        assert_eq!(
            state.conns.available_permits(),
            limits::MAX_CONCURRENT_CONNS,
            "真实请求腿走完必须把许可清零归还（手工占的 64 格已随 drop(held) 放开）"
        );
    }

    /// 判据：本模块**每条**线上响应都带 `Connection: close`，按出口逐腿核对：成功 200
    ///   （`xml_response`）、挡源 403 与方法 405（`bare`）、超限 413（axum 拒绝体早退腿）、
    ///   订阅受理 200（`sub_response`）——四腿覆盖四枚出口，一处漏写就有一条转红。
    /// 依据：投播侧是短连接语义，回 `close` 让对端断开、并发许可立刻归还；只补成功腿会让
    ///   拒码早退分支继续留着空闲 socket 占额度。
    /// 可证伪：删掉 `bare` 外层的 `close_conn` ⇒ 403 / 405 两条转红；删 `xml_response` 的 ⇒
    ///   200 那条转红；删 `soap_call` 拒绝腿的 ⇒ 413 那条转红；删 `sub_response` 的 ⇒ 末条转红。
    #[tokio::test]
    async fn every_response_leg_closes_the_connection() {
        let ok = send(
            test_state(),
            req(
                "/service/avt/action",
                "POST",
                "192.168.7.9",
                Body::from(ENVELOPE),
            ),
        )
        .await;
        assert_eq!(ok.status, StatusCode::OK, "对照腿：请求本身得成立");
        fn closed(reply: &Reply) -> Option<&str> {
            reply
                .headers
                .get(header::CONNECTION)
                .and_then(|v| v.to_str().ok())
        }
        assert_eq!(closed(&ok), Some("close"), "200 成功腿");

        let blocked = send(
            test_state(),
            req(
                "/service/avt/action",
                "POST",
                "203.0.113.9",
                Body::from(ENVELOPE),
            ),
        )
        .await;
        assert_eq!(blocked.status, StatusCode::FORBIDDEN);
        assert_eq!(closed(&blocked), Some("close"), "来源门拒码腿");

        let wrong_method = send(
            test_state(),
            req("/service/avt/action", "GET", "192.168.7.9", Body::empty()),
        )
        .await;
        assert_eq!(wrong_method.status, StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(closed(&wrong_method), Some("close"), "方法不匹配腿");

        let too_big = send(
            test_state(),
            req(
                "/service/avt/action",
                "POST",
                "192.168.7.9",
                Body::from(vec![b'x'; limits::MAX_BODY + 1024]),
            ),
        )
        .await;
        assert_eq!(too_big.status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(closed(&too_big), Some("close"), "axum 拒绝体早退腿");

        let mut sub = req("/event/avt", "SUBSCRIBE", "192.168.7.31", Body::empty());
        sub.headers_mut().insert(
            "CALLBACK",
            "<http://192.168.7.31:49152/event>".parse().unwrap(),
        );
        let ack = send(test_state(), sub).await;
        assert_eq!(ack.status, StatusCode::OK, "对照腿：订阅得成立");
        assert_eq!(closed(&ack), Some("close"), "订阅受理腿");
    }

    /// 判据：没有 `ConnectInfo` 且未开测试注入档 ⇒ 403（✗ 不得「取不到就放行」）。
    /// 可证伪：把 `peer_of` 的 `None` 腿折成放行 ⇒ 本条转红。
    #[tokio::test]
    async fn missing_peer_address_fails_closed() {
        let mut state = test_state();
        state.allow_loopback = false;
        assert_eq!(
            send(state, req("/description.xml", "GET", "", Body::empty()))
                .await
                .status,
            StatusCode::FORBIDDEN
        );
    }

    /// 判据：公网 / 域名 / https 三类回调在路由层各自落 412——本处只搬运不判定，
    ///   ✗ 不得在这里补第二条回调谓词（合法性唯一口径在 `events::validate_callbacks`）。
    /// 可证伪：`subreject_status` 把 `Precondition` 换码 ⇒ 三条断言一起转红；
    ///   `event_call` 给「读不出」加放行兜底 ⇒ 本条转红。
    #[tokio::test]
    async fn callbacks_outside_the_private_gate_are_refused_with_412() {
        for cb in [
            "<http://203.0.113.9:49152/event>",
            "<http://printer.local:49152/event>",
            "<https://192.168.7.31:49152/event>",
        ] {
            let mut r = req("/event/avt", "SUBSCRIBE", "127.0.0.1", Body::empty());
            r.headers_mut().insert("CALLBACK", cb.parse().unwrap());
            assert_eq!(
                send(test_state(), r).await.status,
                StatusCode::PRECONDITION_FAILED,
                "回调 {cb} 必须落 412"
            );
        }
    }

    /// 判据：`CALLBACK` 在场却读不出任何 URL（`<>` / `< >`）→ **400**，与「头缺席 = 412」
    ///   是两档；档位的判定在 `handle_subscribe` 与 `validate_callbacks` 的 `out.is_empty` 腿。
    /// 可证伪：把 `SubReject::BadRequest` 的出码改成 412 ⇒ 本条转红。
    #[tokio::test]
    async fn callback_header_without_any_url_is_a_bad_request() {
        for cb in ["<>", "< >", "<> <>"] {
            let mut r = req("/event/cm", "SUBSCRIBE", "127.0.0.1", Body::empty());
            r.headers_mut().insert("CALLBACK", cb.parse().unwrap());
            assert_eq!(
                send(test_state(), r).await.status,
                StatusCode::BAD_REQUEST,
                "在场但读不出必须 400: {cb:?}"
            );
        }
    }

    /// 判据：`CALLBACK` 在场却**值为空 / 只剩空白** → **400**，走的是 `handle_subscribe` 的
    ///   「空值」腿（`validate_callbacks` 之前），与上一条 `<>` 档和下一条「头缺席 = 412」是三档。
    /// 可证伪：把 `callback_hdr` 换成「有值才 `Some`」的取法（把在场性折掉）⇒ 本条落 412 转红；
    ///   只放行空值腿不转红——`""`/`"   "` 会落 `validate_callbacks` 尾部空集腿仍是 400
    ///   （「在场读不出」同档，见上一条 `<>` 用例）；连空集腿一起放行才落 200 转红。
    #[tokio::test]
    async fn empty_callback_header_value_is_a_bad_request() {
        for cb in ["", "   "] {
            let mut r = req("/event/rc", "SUBSCRIBE", "127.0.0.1", Body::empty());
            r.headers_mut().insert("CALLBACK", cb.parse().unwrap());
            assert_eq!(
                send(test_state(), r).await.status,
                StatusCode::BAD_REQUEST,
                "在场但值为空必须 400: {cb:?}"
            );
        }
    }

    /// 判据：**不带** `CALLBACK` 的 `SUBSCRIBE` 一律 **412** 拒绝（照蓝本 `renderer.go:103-107`），
    ///   ✗ 不得受理成「有 SID 但不外呼」的占位条目——GENA 探测不应拿到 SID，而空回调条目会占掉
    ///   一个 `MAX_SUBSCRIPTIONS` 名额且永不外呼，把真控制点挤在门外。
    /// 可证伪：把 `handle_subscribe` 的 `None` 支改回 `Vec::new()` 受理 ⇒ 首条与后两条断言一起转红。
    #[tokio::test]
    async fn subscribe_without_callback_is_rejected_with_412() {
        let state = test_state();
        let out = send(
            state.clone(),
            req("/event/rc", "SUBSCRIBE", "127.0.0.1", Body::empty()),
        )
        .await;
        assert_eq!(
            out.status,
            StatusCode::PRECONDITION_FAILED,
            "无回调头 = 412"
        );
        assert!(
            !out.headers.contains_key("SID"),
            "412 拒绝不得回 SID: {:?}",
            out.headers
        );
        assert_eq!(state.subs.len(), 0, "被拒的订阅不得占表里的名额");
    }

    /// 判据：表里没有的 `SID` 在 `RENEW` / 带 SID 的 `SUBSCRIBE` / `UNSUBSCRIBE` 三条腿都出 412
    ///   三腿终码同档，✗ 不得出 404（404 不触发控制点重订）、✗ 不得顺手新建条目。
    /// 可证伪：把「带 SID 即续订」那一支删掉 ⇒ 第二条落 200 且末条 `len` 断言转红；
    ///   `subreject_status` 把 `NotFound` 出成 404 ⇒ 三条一起转红。
    #[tokio::test]
    async fn unknown_sid_is_refused_on_all_three_renew_legs() {
        let unknown = "uuid:00000000-0000-4000-8000-000000000000";
        let state = test_state();
        let mut renew = req("/event/cm", "RENEW", "127.0.0.1", Body::empty());
        renew.headers_mut().insert("SID", unknown.parse().unwrap());
        assert_eq!(
            send(state.clone(), renew).await.status,
            StatusCode::PRECONDITION_FAILED,
            "RENEW 未知 SID"
        );

        let mut sub = req("/event/cm", "SUBSCRIBE", "127.0.0.1", Body::empty());
        sub.headers_mut().insert("SID", unknown.parse().unwrap());
        sub.headers_mut()
            .insert("CALLBACK", "<http://192.168.7.31:49152/e>".parse().unwrap());
        assert_eq!(
            send(state.clone(), sub).await.status,
            StatusCode::PRECONDITION_FAILED,
            "带未知 SID 的 SUBSCRIBE 走续订支，✗ 不得另起一条新订阅"
        );

        let mut bye = req("/event/cm", "UNSUBSCRIBE", "127.0.0.1", Body::empty());
        bye.headers_mut().insert("SID", unknown.parse().unwrap());
        assert_eq!(
            send(state.clone(), bye).await.status,
            StatusCode::PRECONDITION_FAILED,
            "UNSUBSCRIBE 未知 SID"
        );
        assert_eq!(state.subs.len(), 0, "三条拒绝腿都不许占位");
    }

    /// 判据：表满时新订阅出 **503**（不是 500 / 507），且被拒的那条不得占位——
    ///   `MAX_SUBSCRIPTIONS` 是外呼扇出的硬上界，越过它就不再是上界。
    /// 依据：填到 `limits::MAX_SUBSCRIPTIONS` 条才触发；填充走 `handle_subscribe` 真链路，
    ///   回调必须落在 `test_state` 注入的 192.168.7.0/24 段内（同段门见 `set_interfaces_moves_the_callback_gate`），
    ///   ✗ 不得为省循环去改上界常量、✗ 也不得拿「不带回调」当灌表手段（那是 412 档，填不进表）。
    /// 可证伪：把容量判定从 `>=` 换成 `>` ⇒ 最后一条 503 断言转红（会受理第 17 条）。
    #[tokio::test]
    async fn subscribe_returns_503_when_the_table_is_full() {
        let state = test_state();
        let peer = Ipv4Addr::new(192, 168, 7, 31);
        let fill = "<http://192.168.7.31:49152/event>";
        for i in 0..limits::MAX_SUBSCRIPTIONS {
            state
                .subs
                .handle_subscribe(ServiceKind::Avt, Some(fill), None, peer)
                .await
                .unwrap_or_else(|err| panic!("第 {i} 条填充订阅被拒: {err:?}"));
        }
        assert_eq!(state.subs.len(), limits::MAX_SUBSCRIPTIONS, "填充必须到位");
        let mut r = req("/event/avt", "SUBSCRIBE", "127.0.0.1", Body::empty());
        r.headers_mut().insert(
            "CALLBACK",
            "<http://192.168.7.31:49152/event>".parse().unwrap(),
        );
        assert_eq!(
            send(state.clone(), r).await.status,
            StatusCode::SERVICE_UNAVAILABLE,
            "表满必须 503"
        );
        assert_eq!(
            state.subs.len(),
            limits::MAX_SUBSCRIPTIONS,
            "被拒的订阅不得挤掉或新增条目"
        );
    }

    /// 判据：`SUBSCRIBE` 的 200 响应必须带 `Server:`，且值逐字等于 `ssdp::SERVER_TAG`
    ///   （与 SSDP 报文同一个产品签名，✗ 两处各写一份必然改一半）；续订腿共用 `sub_response`，
    ///   故同样带上——这条钉的是「出口只有一个」。
    /// 可证伪：删掉 `sub_response` 的 Server 头 ⇒ 两条断言一起转红；换成自造串 ⇒ 值断言转红。
    #[tokio::test]
    async fn subscribe_ack_carries_the_server_signature() {
        let state = test_state();
        let mut sub = req("/event/avt", "SUBSCRIBE", "127.0.0.1", Body::empty());
        sub.headers_mut().insert(
            "CALLBACK",
            "<http://192.168.7.31:49152/event>".parse().unwrap(),
        );
        let out = send(state.clone(), sub).await;
        assert_eq!(out.status, StatusCode::OK);
        assert_eq!(
            out.headers.get("Server").and_then(|v| v.to_str().ok()),
            Some(SERVER_TAG),
            "受理响应必须带与 SSDP 同源的 Server 签名"
        );
        let sid = out
            .headers
            .get("SID")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let mut renew = req("/event/avt", "RENEW", "127.0.0.1", Body::empty());
        renew.headers_mut().insert("SID", sid.parse().unwrap());
        let out = send(state, renew).await;
        assert_eq!(out.status, StatusCode::OK);
        assert_eq!(
            out.headers.get("Server").and_then(|v| v.to_str().ok()),
            Some(SERVER_TAG),
            "续订腿与首订腿同一个出口"
        );
    }

    /// 判据：回调同段判定读的是**活的**网卡表——`set_interfaces` 换表后旧段回调落 412、
    ///   新段回调受理，测试灌表因此走真链路而不是只靠构造期注入。
    /// 依据：`SubTable::set_interfaces` 是整表替换（判据见 events 侧同名测试），本条钉的是
    ///   httpd 这条腿每次请求都读到现值。
    /// 可证伪：把换表写成只在建表时生效（或给 `HttpState` 缓存一份 `ifaces`）⇒ 后两条转红。
    #[tokio::test]
    async fn set_interfaces_moves_the_callback_gate() {
        let state = test_state();
        let mut old = req("/event/rc", "SUBSCRIBE", "127.0.0.1", Body::empty());
        old.headers_mut()
            .insert("CALLBACK", "<http://192.168.7.31:49152/e>".parse().unwrap());
        assert_eq!(
            send(state.clone(), old).await.status,
            StatusCode::OK,
            "注入段内的回调先受理"
        );

        state.subs.set_interfaces(vec![LanInterface {
            id: "eth1".into(),
            name: "eth1".into(),
            address: "10.30.40.5".into(),
            prefix_len: 24,
            metric: 30,
            physical: true,
        }]);

        let mut stale = req("/event/rc", "SUBSCRIBE", "127.0.0.1", Body::empty());
        stale
            .headers_mut()
            .insert("CALLBACK", "<http://192.168.7.31:49152/e>".parse().unwrap());
        assert_eq!(
            send(state.clone(), stale).await.status,
            StatusCode::PRECONDITION_FAILED,
            "换表后旧段回调不再同段"
        );

        let mut fresh = req("/event/rc", "SUBSCRIBE", "127.0.0.1", Body::empty());
        fresh
            .headers_mut()
            .insert("CALLBACK", "<http://10.30.40.60:49152/e>".parse().unwrap());
        assert_eq!(
            send(state, fresh).await.status,
            StatusCode::OK,
            "新段回调必须受理"
        );
    }
}
