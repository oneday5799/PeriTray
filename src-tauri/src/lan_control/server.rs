//! 局域网控制的 HTTP 路由骨架：来源门、路径白名单、公共响应头与静态资产分发。
//!
//! 依赖：`assets::ASSETS`（可服务路径的唯一口径）、`auth::{AuthManager, SESSION_COOKIE}`、
//!       `model::{LanInterface, Limits}`、`network` 的三个纯判定函数、
//!       `state::lock_unpoisoned`
//! 提供：`AppState` / `router` / `csp_header` / `response_headers`
//!
//! ✗ 本文件只做「判定 + 分发」：命令解析与执行归端点层，监听与启停归运行期层。
//! ✓ 本文件不起 TCP、不调 `network::enumerate`：路由测试用 `tower::ServiceExt::oneshot`
//!   直接打 `router`，真机侧行为由验收脚本兜（见 AGENTS「验收与回归纪律」）。

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Request, State};
use axum::http::HeaderValue;
use axum::http::{header, HeaderName, Method, StatusCode};
use axum::middleware::Next;
use axum::response::Response;
use axum::routing::get;
use axum::Router;

use crate::lan_control::assets::{self, ASSETS, POPUP_PATH};
use crate::lan_control::auth::{AuthManager, SESSION_COOKIE};
use crate::lan_control::model::{LanInterface, Limits};
use crate::lan_control::network;
use crate::state::lock_unpoisoned;

// ── 路径口径 ────────────────────────────────────────────

/// 登录页路径：未认证时的跳转目标。
/// ⚠ 这里只登记**路径**，不登记内容——登录页文件缺席磁盘，登记进 `assets::ASSETS`
///   会让那一侧编译失败（`include_str!` 的路径必须已存在）。
/// ⚠ 因此 302 的目标现在**返回 404**：登录页内容尚未登记，登记后由 `ASSETS` 分发。
///   ✗ 不得为这条中间态改路由，也不得在门里特判登录页。
const LOGIN_PATH: &str = "/login.html";
/// 引导端点：无会话即可取「协议版本 + 语言 + 是否已认证」。
const BOOTSTRAP_PATH: &str = "/api/v1/bootstrap";
/// 会话端点：换取 / 撤销 Cookie（POST 与 DELETE 同路径）。
const SESSION_PATH: &str = "/api/v1/session";
/// 需要会话的页面：popup 是控制面本体，根路径给它同一份内容。
const SESSION_PAGES: &[&str] = &["/", POPUP_PATH];
/// 写请求的同源指纹头：值恒为 `1`。
/// ✓ 与 `auth::CSRF_HEADER` 是两件事：这一枚只证明「请求由能设自定义头的脚本发出」，
///   CSRF 头才是与会话配对的那份秘密。
/// 依据：跨站自动携带的请求（表单 POST / `navigator.sendBeacon`）设不了自定义头，而浏览器
///   跨站发自定义头要先过 CORS 预检，本服务从不发 `Access-Control-Allow-*` ⇒ 预检必败。
const REQUEST_HEADER: &str = "x-peritray-request";
/// `REQUEST_HEADER` 的唯一合法值。
const REQUEST_HEADER_VALUE: &str = "1";
/// 浏览器自带的取用站点分类头（对端来源之外唯一能自动拿到的一档同源证据）。
const SEC_FETCH_SITE_HEADER: &str = "sec-fetch-site";
/// 必须拒绝的那一档取值。
const CROSS_SITE: &str = "cross-site";

/// 判据：骨架认识的路径 = 已登记资产 ∪ 页面 ∪ 公开端点；表外一律 404。
/// 依据：目录穿越（`/../Cargo.toml`）与未登记资产（settings 一族）在这一档就被挡掉 ⇒
///   探测者拿不到「这条路径存在」的信号，登录态不参与判断。
/// 位置：可读路径清单的唯一来源是 `assets::ASSETS`，✗ 不得在门里另列一份。
fn known_path(path: &str) -> bool {
    SESSION_PAGES.contains(&path)
        || path == LOGIN_PATH
        || path == BOOTSTRAP_PATH
        || path == SESSION_PATH
        || ASSETS.iter().any(|(p, ..)| *p == path)
}

/// 判据：无需会话即可访问 = 登录页 + 引导/会话端点 + 已登记资产里的**非页面**项。
/// ✗ `POPUP_PATH` 不在这一档：未认证访问它必须 302 到登录页，且不得泄漏任何内容。
/// 依据：登录页要在「无会话」状态下就能加载 ⇒ 它引用的样式与脚本必须公开；页面本身承载
///   控制面结构，不属于这一档。
fn public_path(path: &str) -> bool {
    if path == LOGIN_PATH || path == BOOTSTRAP_PATH || path == SESSION_PATH {
        return true;
    }
    !SESSION_PAGES.contains(&path) && ASSETS.iter().any(|(p, ..)| *p == path)
}

/// 判据：只有 `GET` 算「不改状态」，其余方法一律走写通道校验。
/// 依据：`get(...)` 登记的路由**也答** HEAD（axum 0.8.9 `routing/method_routing.rs:1386` 的
///   `get_accepts_head`），故 HEAD 真能打到页面与资产；把它归到写通道是 fail-closed 方向 ⇒
///   HEAD 拿不到 `Origin` 即 403。「浏览器省略 Origin 的顶层导航」只可能落在 GET 上，这条界线
///   一划才不会两边打架。
fn is_safe(method: &Method) -> bool {
    *method == Method::GET
}

// ── 状态 ────────────────────────────────────────────────

/// 一份运行中的服务共享的状态。
/// ✓ 锁只有一把（`auth` 外面这层 `Mutex`）：新增字段不得自带第二把锁，也不得把 `auth`
///   换成别的同步原语——认证判定与失败预算必须落在同一个互斥区里才原子。
/// 依据：`AuthManager::try_login` 要 `&mut self`，而中间件与端点各持一份克隆 ⇒
///   `Arc<Mutex<_>>` 是最小充分形态。
#[derive(Clone)]
pub struct AppState {
    /// 会话与失败预算的唯一持有者。
    pub auth: Arc<Mutex<AuthManager>>,
    /// 本机绑定的网卡行：`address` 是比对用的 IP，`prefix_len` 决定同网段判定。
    pub bound: LanInterface,
    /// 监听端口。✓ `Host` 与 `Origin` 的端口比对用它，✗ 不得从 `bound` 推断。
    pub port: u16,
    /// 服务代际：页面与事件流据此丢弃跨代残留。
    /// ⚠ 本字段只搬运、不消费：消费点在运行期启停层。
    #[allow(dead_code)]
    pub generation: u64,
    /// ✓ 只允许测试构造点置真（放行回环对端与无 `ConnectInfo` 的形态）。
    /// ✗ 生产构造点必须置 false：真机对端不可能是本机回环。
    pub allow_loopback: bool,
}

// ── 路由 ────────────────────────────────────────────────

/// 组装路由：页面与资产分发 + body 限额 + 来源门。
/// ✓ 只挂已实现的分发：✗ 不得预留尚未接线端点的路由（路由表与端点必须同批出现）。
/// ✓ 路径命中而方法不匹配的一支也要有兜底 handler，否则它绕开公共响应头清单。
/// 依据：`.layer` 后加者在外，故门在最外、限额在内 ⇒ 被来源挡掉的需求不到体，
///   过了门的请求才受 `Limits::MAX_BODY` 约束。
/// ⚠ 限额只在端点**读体**时才生效：本骨架无人读体 ⇒ 413 那一档今天拿不出可证伪用例，
///   那条判据随读体的端点同批补。
/// ⚠ 本函数尚无消费点：装配在运行期启停层，那里才起 TCP 并挂 `ConnectInfo`。
#[allow(dead_code)]
pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(popup_page))
        .route(POPUP_PATH, get(popup_page))
        .fallback(serve_asset)
        // ✓ 这一支的兜底必须挂在路由登记**之后**：`method_not_allowed_fallback` 只替换调用前
        //   已登记的 MethodRouter（axum 0.8.9 `routing/mod.rs:374` → `routing/path_router.rs:116`
        //   逐个遍历已插入的 routes），不挂时的默认值是裸 405
        //   （`routing/method_routing.rs:752`）⇒ 三个公共头整段缺席。
        // ⚠ `Allow` 头不必自己补：`routing/route.rs:178` 只在响应尚无该头时插入，取值是该路径
        //   登记过的方法集（`get()` 连带登记 HEAD ⇒ `GET,HEAD`）。
        .method_not_allowed_fallback(method_not_allowed)
        .layer(DefaultBodyLimit::max(Limits::MAX_BODY))
        .layer(axum::middleware::from_fn_with_state(state.clone(), gate))
        .with_state(state)
}

/// popup 页面：LAN 标记由服务端注入，磁盘副本保持无标记。
async fn popup_page() -> Response {
    build(
        StatusCode::OK,
        Some(assets::mime_of(POPUP_PATH)),
        Body::from(assets::render_popup_html()),
    )
}

/// 资产分发：命中 `ASSETS` 才回内容。
/// ✗ 不得按路径拼磁盘文件（口径见 `assets` 文件头）。
/// ✓ 只认 `GET`：其余方法即便过了门也拿不到内容。
async fn serve_asset(req: Request<Body>) -> Response {
    if !is_safe(req.method()) {
        return deny(StatusCode::METHOD_NOT_ALLOWED);
    }
    let path = req.uri().path();
    match ASSETS.iter().find(|(p, ..)| *p == path) {
        Some((_, mime, body)) => build(StatusCode::OK, Some(mime), Body::from(*body)),
        None => deny(StatusCode::NOT_FOUND),
    }
}

/// 方法不匹配（路径命中、方法未登记）的唯一响应形态：405 + 空体 + 公共头。
/// ✓ 只从 `deny` 出头：本服务没有第二条出响应的位置（判据见 `build`）。
/// 依据：不挂这枚兜底时走的是 axum 自带的裸 405，CSP / `nosniff` / `no-referrer` 全部缺席。
async fn method_not_allowed() -> Response {
    deny(StatusCode::METHOD_NOT_ALLOWED)
}

// ── 来源门 ──────────────────────────────────────────────

/// 每个请求进路由前的统一门。
/// ✓ 判定次序不可重排：来源（对端 → Host）先于路径，路径先于登录态——未授权的对端
///   连「这条路径存在」都探不到。
/// 依据：`peer_allowed` / `host_allowed` / `origin_allowed` 都是纯函数（`network` 文件头），
///   无 IO、无锁。
async fn gate(State(state): State<AppState>, req: Request<Body>, next: Next) -> Response {
    let path = req.uri().path().to_string();
    let method = req.method().clone();

    let Some(peer) = peer_of(&state, &req) else {
        return deny(StatusCode::FORBIDDEN);
    };
    if !network::peer_allowed(peer, &state.bound, state.allow_loopback) {
        return deny(StatusCode::FORBIDDEN);
    }
    if !network::host_allowed(
        header_of(&req, header::HOST.as_str()),
        &state.bound.address,
        state.port,
    ) {
        return deny(StatusCode::FORBIDDEN);
    }
    if !known_path(&path) {
        return deny(StatusCode::NOT_FOUND);
    }
    // ✓ `Origin` 头**在场**就必须精确同源，方法安全与否都一样；缺席才按方法分流（写侧在 `write_ok`）。
    // 依据：协议 §7「有 Origin 则必须精确匹配」是无条件的，唯一豁免是「GET 允许浏览器省略
    //   Origin」——省略 ≠ 带错。拆分与比对口径仍在 `network::origin_allowed`，此处只多加一腿判定。
    // ✗ 在场与否不得用 `header_of` 判定：它把非 ASCII 取值折成空串，会让「在场但非法」与
    //   「缺席」混同，那一档就从 fail-closed 掉进安全方法的豁免里。
    if req.headers().get(header::ORIGIN).is_some()
        && !network::origin_allowed(
            header_of(&req, header::ORIGIN.as_str()),
            &state.bound.address,
            state.port,
        )
    {
        return deny(StatusCode::FORBIDDEN);
    }
    if !is_safe(&method) && !write_ok(&req, &state, &method) {
        return deny(StatusCode::FORBIDDEN);
    }
    if public_path(&path) {
        return next.run(req).await;
    }
    // ✓ 门里的会话判定只管「带不了自定义头的那两档」（页面、事件流），两档共用同一枚
    //   `auth::AuthManager::session_is_live`：写请求的 CSRF 成对比对落在 `/api/v1/command`
    //   与 `DELETE /api/v1/session` 两个端点里，判定原语仍是 `auth::AuthManager::verify`。
    // 依据：门里若先判缺 CSRF 就一律 403，无 Cookie 的写请求拿不到协议 §7 的「401 无会话/过期」
    //   ——写通道上那一档永不可达；会话归属也要按载荷里的会话 id 判（同一会话可能 A 机拿码、
    //   B 机控制），那是端点才知道的信息。
    // ✗ 门里不得代做写通道准入，也不得为写请求内联比对 CSRF——那会把 401 那一档吃掉。
    // ⚠ 非公开路径仍分两档出口：页面档会话失败 ⇒ 302（顶层导航要的是跳转），API 档 ⇒ 401
    //   （协议 §7 把「无会话 / 已过期」归门给，端点只判 CSRF 成对 ⇒ 403）。今天只落了页面档
    //   ——命令与事件流两条路径都尚无路由，接线时在本条会话腿上按路径形态分岔。
    // ✗ 分岔不得复用 `public_path` 这一判：它的判据句是「无需会话即可访问」，套到 API 档即谎报。
    if !cookie_session_ok(&state, &req) {
        return redirect_to_login();
    }
    next.run(req).await
}

/// 判据：对端地址只从 `ConnectInfo` 取；取不到时**只有**测试注入形态按回环继续。
/// ✗ 不得「取不到就放行」：那会让忘记 `into_make_service_with_connect_info` 的构造点把
///   「同网段」这一整套边界静默关掉。
/// 位置：`allow_loopback` 只由测试置真的判据在 `AppState` 同名字段上。
fn peer_of(state: &AppState, req: &Request<Body>) -> Option<IpAddr> {
    req.extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0.ip())
        .or_else(|| {
            state
                .allow_loopback
                .then_some(IpAddr::V4(Ipv4Addr::LOCALHOST))
        })
}

/// 判据：写请求的四条同源指纹——`Origin` 精确、`Content-Type` 是 application/json、
///   `X-PeriTray-Request: 1`、`Sec-Fetch-Site` 不是 cross-site，缺一即 403。
/// ✓ `Origin` 缺席也按拒绝：写请求没有「浏览器省略 Origin」的合法形态。
/// ⚠ 在场那一档由 `gate` 对所有方法先判（含非 ASCII 取值），本函数只管**缺席** ⇒ 两腿各占
///   一种形态，删任一都会放过一类请求（带错 Origin 的安全方法、缺 Origin 的写请求）。
/// ✓ `DELETE` 不判 `Content-Type`：协议里退出登录就是无体 DELETE，要求它带 JSON 类型
///   只会逼调用方塞一个假类型头。
/// 位置：Origin 的拆分与比对口径全在 `network::origin_allowed`，✗ 此处不再拆一遍 scheme /
///   端口 / 缺省端口（两处各写一份必然改一半）。
fn write_ok(req: &Request<Body>, state: &AppState, method: &Method) -> bool {
    if !network::origin_allowed(
        header_of(req, header::ORIGIN.as_str()),
        &state.bound.address,
        state.port,
    ) {
        return false;
    }
    let json_body = *method == Method::DELETE
        || header_of(req, header::CONTENT_TYPE.as_str()).starts_with("application/json");
    json_body
        && header_of(req, REQUEST_HEADER) == REQUEST_HEADER_VALUE
        && header_of(req, SEC_FETCH_SITE_HEADER) != CROSS_SITE
}

/// 判据：只有 Cookie 的会话档——从 `Cookie` 取 token，一次锁内调用 `session_is_live` 判活。
/// ✓ 不读 CSRF 头：顶层导航与 `EventSource` 都设不了自定义头，加这一判那两档永远不可达。
/// ✓ 两档消费（会话页面、事件流）共用同一枚原语，都从本函数过。
/// ⚠ 今天只有页面档真的调到这里：事件流与写通道端点都还没有路由，上面那枚原语的分工随接线生效。
/// ✗ 不得为事件流再开第三档会话判定。
/// 位置：存在性与期限的判定原语在 `auth::AuthManager::session_is_live`（成对判定在
///   `auth::AuthManager::verify`，落点是写通道端点），门里只**选原语**。
/// ✗ 门里不得自建会话表、手解期限字段或内联比对秘密。
fn cookie_session_ok(state: &AppState, req: &Request<Body>) -> bool {
    let Some(token) = cookie_value(req, SESSION_COOKIE) else {
        return false;
    };
    // ✓ 持锁区只做纯内存判定，且守卫是语句内临时量：返回即释放，✗ 不得把守卫
    //   提到外层绑定后再 `next.run`（那会让锁跨越请求处理全程）。
    lock_unpoisoned(&state.auth).session_is_live(&token)
}

// ── 响应构造 ────────────────────────────────────────────

/// 远端页面的 CSP。
/// ✓ 以 `tauri.conf.json:16` 为基准，但必须去掉 `connect-src` 尾部的 `ipc:` 与
///   `http://ipc.localhost` 两枚来源——那是 webview 的 IPC 通道，HTTP 页面没有它，
///   留着等于给远端页面白列一个不可达源。
/// ✓ `img-src 'self' data:` 的 `data:` 要保留：会话图标走 base64 data URL
///   （`dist/scripts/popup-audio.js:821`），去掉后远端页面一律画不出图标。
/// ✗ 不得写成「与 tauri.conf 逐字对齐」：两边只差上面那两枚，抄成一样反而把 IPC 源放给远端。
/// 位置：本机 webview 的口径在 `tauri.conf.json`，本函数是远端口径的唯一实现点。
/// ⚠ 无人直接调用它：整条链是 `build` → `response_headers` → 本函数；留 `pub` 是给未接线端点
///   复用同一口径，今天拿不到它也不会漏挂头（`build` 是出口唯一位置）。
#[allow(dead_code)]
pub fn csp_header() -> String {
    "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'"
        .to_string()
}

/// 公共响应头清单：CSP + `nosniff` + `no-referrer`。
/// ✓ 三个缺一不可，且必须挂在**每一个**响应上（403 / 404 / 302 也不例外）——错误响应同样是
///   浏览器会渲染的内容，漏 CSP 就等于给被拒请求开一份无约束渲染。
/// 位置：CSP 串的唯一生成点是 `csp_header`，此处不重抄一遍。
/// ⚠ 无人直接调用它：唯一入口是 `build`（每一个响应都从那里出头），留 `pub` 是给未接线端点
///   自查头清单形状，取值仍以本函数为唯一口径。
#[allow(dead_code)]
pub fn response_headers() -> Vec<(&'static str, String)> {
    vec![
        (header::CONTENT_SECURITY_POLICY.as_str(), csp_header()),
        (
            header::X_CONTENT_TYPE_OPTIONS.as_str(),
            "nosniff".to_string(),
        ),
        (header::REFERRER_POLICY.as_str(), "no-referrer".to_string()),
    ]
}

/// 判据：本服务的每一个响应都必须经这里出头。
/// ✗ 不得出现「裸 `Response::new`」的第二条出口路径——那会绕开公共头清单。
fn build(status: StatusCode, content_type: Option<&'static str>, body: Body) -> Response {
    let mut resp = Response::new(body);
    *resp.status_mut() = status;
    if let Some(mime) = content_type {
        resp.headers_mut()
            .insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    }
    for (name, value) in response_headers() {
        // ✓ 头名与取值全是本仓常量（ASCII、无换行）⇒ 换算不可能失败；真失败要 panic 而不是
        //   静默漏挂，漏挂 CSP 比崩更糟。
        let value = HeaderValue::from_str(&value).expect("公共响应头必须是 ASCII 常量");
        // `from_static` 对含大写的名字直接 panic —— 正是「宁可崩也不静默漏挂」的方向。
        let name = HeaderName::from_static(name);
        resp.headers_mut().insert(name, value);
    }
    resp
}

/// 被拒响应的唯一形态：状态码 + 空体 + 公共头。
/// ✓ 不带任何正文：✗ 不得把「为什么被拒」写进体里——来源与路径信息正是探测者要的。
fn deny(status: StatusCode) -> Response {
    build(status, None, Body::empty())
}

/// 未登录访问页面 → 302 到登录页。
/// 依据：顶层导航只有 GET 会走到这里，302 与 303/307 对 GET 的处理一致；取 302 与协议
///   §7 那张表的说法对齐（✗ 不得改成 307：那要求客户端保留方法与请求体）。
fn redirect_to_login() -> Response {
    let mut resp = deny(StatusCode::FOUND);
    resp.headers_mut()
        .insert(header::LOCATION, HeaderValue::from_static(LOGIN_PATH));
    resp
}

// ── 取头工具 ────────────────────────────────────────────

/// 判据：取不到的头一律按**空串**返回，由调用侧判定 fail-closed。
/// ✗ 不得在调用点把「头不存在」与「头的值」混成同一个放行方向；非 ASCII 头值（`to_str`
///   失败）与缺席落到同一个拒绝方向即可。
fn header_of<'a>(req: &'a Request<Body>, name: &str) -> &'a str {
    req.headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
}

/// 判据：从 `Cookie` 头按 `name=value` 逐片段取值，只在**首个**等号处切分。
/// ✗ 不得在调用点再手解一遍 `Cookie` 头——门与端点都复用本函数，两处各写一份必然改一半；
///   为两枚键引 `cookie` crate 也不划算（多一枚依赖多一处审计面）。
/// 依据：Cookie 值本身可含 `=`（Base64 填充形态），按最后一个等号切会把值截断；
///   同名多枚只可能来自手搓请求（浏览器不会给同一 host/path 发重名 Cookie），此处取首枚。
fn cookie_value(req: &Request<Body>, name: &str) -> Option<String> {
    let raw = req
        .headers()
        .get(header::COOKIE)?
        .to_str()
        .ok()?
        .to_string();
    raw.split(';').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        (key.trim() == name).then(|| value.to_string())
    })
}

// ── 测试 ────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lan_control::auth::{AuthLimits, AuthManager, MonotonicClock};
    use axum::body::to_bytes;
    use std::sync::{Arc, Mutex};
    use tower::ServiceExt;

    /// 读全响应体。`usize::MAX` 是**测试侧**的读取上限，与本服务的 `Limits::MAX_BODY`
    /// 无关（内嵌的 popup 依赖合起来远大于那一档）。
    async fn body_of(resp: Response) -> String {
        let bytes = to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("响应体必须可读尽");
        String::from_utf8(bytes.to_vec()).expect("响应必须是 UTF-8")
    }

    /// 构造绑 192.168.1.10:17890 的 AppState（`allow_loopback = true`，仅测试构造点可置）。
    /// ✓ 端点层的测试复用这两个夹具，✗ 不得在别处再写一份同源定义。
    async fn test_state() -> AppState {
        AppState {
            auth: Arc::new(Mutex::new(AuthManager::new(
                AuthLimits::test_default(),
                Arc::new(MonotonicClock),
            ))),
            bound: LanInterface {
                id: "test".into(),
                name: "test".into(),
                address: "192.168.1.10".into(),
                prefix_len: 24,
                metric: 25,
            },
            port: 17890,
            generation: 1,
            allow_loopback: true,
        }
    }

    /// ✓ `oneshot` 不会自动带 `ConnectInfo<SocketAddr>`，而 `peer_allowed` 与失败预算键都从它取值
    ///   ⇒ ✗ 不插 extension 的路由测试只覆盖到「无 peer」这条非生产形态，等于没测同子网判据。
    fn req(uri: &str, method: &str, peer: &str, body: Body) -> Request<Body> {
        let mut r = Request::builder()
            .uri(uri)
            .method(method)
            .header("Host", "192.168.1.10:17890")
            .body(body)
            .unwrap();
        r.extensions_mut().insert(ConnectInfo(
            format!("{peer}:52000")
                .parse::<std::net::SocketAddr>()
                .unwrap(),
        ));
        r
    }

    /// 已登录会话的 Cookie 头值（`名字=token` 形态）。
    /// ✓ 只由认证层直接换取——骨架还没挂登录端点，绕开 HTTP 拿会话是测试侧唯一的构造路径。
    /// ✗ 返回值不得进断言文案（token 是秘密）。
    fn session_cookie(state: &AppState) -> String {
        let mut auth = lock_unpoisoned(&state.auth);
        let code = auth.access_code();
        let session = auth
            .try_login("192.168.1.10", &code)
            .expect("正确的访问码必须换到会话");
        format!(
            "{SESSION_COOKIE}={session_token}",
            session_token = session.token
        )
    }

    /// 判据：未登录访问控制页要 302 到登录页，且**不得**泄漏任何控制资产内容。
    #[tokio::test]
    async fn unauthenticated_page_redirects_to_login() {
        let app = router(test_state().await);
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/popup.html")
                    .header("Host", "192.168.1.10:17890")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FOUND);
        assert_eq!(resp.headers()["location"], "/login.html");
        assert!(body_of(resp).await.is_empty(), "跳转响应不得带正文");
    }

    /// 判据：白名单外的路径一律 404 —— settings 资产与目录穿越都进不来。
    #[tokio::test]
    async fn assets_outside_the_whitelist_are_not_served() {
        let app = router(test_state().await);
        for uri in [
            "/settings.html",
            "/scripts/settings.js",
            "/styles/settings.css",
            "/../Cargo.toml",
            "/scripts/",
            "/nonexistent.js",
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header("Host", "192.168.1.10:17890")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{uri} 不应可访问");
        }
    }

    /// 判据：`ASSETS` 的每一行都要按**自己的路径**取回内容，命中别行即红。
    /// 依据：popup 的脚本有固定引用序（`common` → `popup-audio` → `popup-devices` → `popup`），
    ///   路径接错行后状态码仍是 200、页面照样加载，只在真机上表现为「按钮全哑」——
    ///   `check.mjs` 只查磁盘与 HTML 引用一致，看不见运行期的错位。
    /// ⚠ 本条只判「请求路径 → 命中哪一行」这一维：正文与 MIME 的期望值取自同一张表，
    ///   表自身接错常量在这里必然自证，那一档的独立判据在
    ///   `assets::embedded_bodies_match_the_files_on_disk`。
    /// 可证伪：把 `serve_asset` 的查表谓词换成「恒取 `popup.css` 那一行」⇒ 除 popup.css
    ///   外全部转红（注入实测）。
    /// ⚠ 本条不含 `/popup.html`：它走页面路由（内容要注入 LAN 标记），表里那一行的正文
    ///   在运行期不被分发，只作白名单登记，其分发判据见
    ///   `live_cookie_unlocks_the_popup_page`。
    #[tokio::test]
    async fn every_asset_row_serves_its_own_body() {
        let app = router(test_state().await);
        for (path, mime, body) in assets::ASSETS {
            if *path == POPUP_PATH {
                continue;
            }
            let resp = app
                .clone()
                .oneshot(req(path, "GET", "192.168.1.42", Body::empty()))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{path} 必须可取回");
            assert_eq!(
                resp.headers()[header::CONTENT_TYPE],
                *mime,
                "{path} 的 MIME 错位"
            );
            assert_eq!(body_of(resp).await, *body, "{path} 的正文错位");
        }
    }

    /// 判据：LAN 标记由服务端注入，磁盘上的 popup.html 保持无标记（同一份文件两种运行时）。
    #[tokio::test]
    async fn served_popup_carries_the_lan_runtime_marker() {
        assert!(
            !assets::POPUP_HTML.contains("data-runtime"),
            "磁盘副本不得带 LAN 标记"
        );
        let html = assets::render_popup_html();
        assert!(
            html.contains("<body data-runtime=\"lan\">"),
            "LAN 响应必须带运行时标记，前端据此选传输"
        );
    }

    /// 判据：页面与资产响应都带 CSP，且 `connect-src 'self'` —— 页面不得再向别的主机发请求。
    /// ⚠ 探针用 `/styles/popup.css`（公开资产，恒 200），不用 `/login.html`：登录页只登记了
    ///   路径、文件还不存在，用它拿到的 404 会把「响应头齐全」这条判据悄悄验成假。
    #[tokio::test]
    async fn responses_carry_csp() {
        let app = router(test_state().await);
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/styles/popup.css")
                    .header("Host", "192.168.1.10:17890")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let csp = resp.headers()[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap();
        assert!(
            csp.contains("script-src 'self'")
                && csp.contains("connect-src 'self'")
                && !csp.contains("unsafe-inline"),
            "{csp}"
        );
        // 远端口径与 webview 口径的**唯一**差异就是这两枚 IPC 来源：抄平了就红在这一行。
        assert!(
            !csp.contains("ipc:") && !csp.contains("ipc.localhost"),
            "{csp}"
        );
        assert!(csp.contains("img-src 'self' data:"), "{csp}");
        assert_eq!(resp.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        assert_eq!(resp.headers()[header::REFERRER_POLICY], "no-referrer");
    }

    /// 判据：Host 不匹配即 403（DNS rebinding 与别名访问都被挡），公开资产也不放过。
    #[tokio::test]
    async fn wrong_host_is_rejected() {
        let app = router(test_state().await);
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/styles/popup.css")
                    .header("Host", "evil.example")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    /// 判据：Host 缺显式端口按 80 参与比较 ⇒ 绑定端口 17890 上必须 403（门里 ✗ 不得做
    ///   「没带端口就放行」的宽松兜底）。
    /// 可证伪：把门里的 `state.port` 换成写死的 80，或改成只比 IP 段 ⇒ 本条转红。
    #[tokio::test]
    async fn host_without_the_explicit_port_is_not_a_pass() {
        let app = router(test_state().await);
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/styles/popup.css")
                    .header("Host", "192.168.1.10")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    /// 判据：非同网段对端 403，同网段对端 200 —— 公开资产也不放过来源维度。
    /// 可证伪：删掉门里的 `peer_allowed` 判定 ⇒ 第一条断言转红。
    #[tokio::test]
    async fn off_subnet_peer_is_rejected() {
        let app = router(test_state().await);
        let resp = app
            .clone()
            .oneshot(req("/styles/popup.css", "GET", "10.0.0.5", Body::empty()))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let same = app
            .oneshot(req(
                "/styles/popup.css",
                "GET",
                "192.168.1.42",
                Body::empty(),
            ))
            .await
            .unwrap();
        assert_eq!(same.status(), StatusCode::OK);
    }

    /// 判据：拿不到 `ConnectInfo` 时，只有测试注入形态（`allow_loopback`）才继续。
    /// 可证伪：把 `peer_of` 末尾的宽松回落改成「取不到就按 `state.bound.address` 顶上」⇒
    ///   第一条断言转红（绑定网卡必然同网段，等于把子网边界整条关掉）。
    /// ⚠ 把同一处改成「取不到就算回环」**不会**红：`network::peer_allowed` 在
    ///   `allow_loopback = false` 时同样拒回环，两道防线在这一维重叠，本条只保证它们
    ///   不会同时失效（回环那一维的独立判据在 `network` 的私网段用例里）。
    #[tokio::test]
    async fn missing_peer_info_is_not_a_free_pass() {
        let state = test_state().await;
        let mut strict = state.clone();
        strict.allow_loopback = false;
        let resp = router(strict)
            .oneshot(
                Request::builder()
                    .uri("/styles/popup.css")
                    .header("Host", "192.168.1.10:17890")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let tolerant = router(state)
            .oneshot(
                Request::builder()
                    .uri("/styles/popup.css")
                    .header("Host", "192.168.1.10:17890")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(tolerant.status(), StatusCode::OK);
    }

    /// 组装一条写请求：`with_origin` 决定是否带 `Origin`，`ctype` 是 `Content-Type`，
    /// `fetch` 非空时带上该值的 `Sec-Fetch-Site`。
    /// ✓ 「四条只差一条」的形态必须能参数化构造，否则缺一条头会把它要隔离的那条判据
    ///   和其余三条一起挡掉 —— 红了也不知道是哪一判挡的。
    fn write_req(with_origin: bool, ctype: &str, fetch: Option<&str>) -> Request<Body> {
        let mut r = req(SESSION_PATH, "POST", "192.168.1.42", Body::from("{}"));
        {
            let h = r.headers_mut();
            if with_origin {
                h.insert(header::ORIGIN, "http://192.168.1.10:17890".parse().unwrap());
            }
            h.insert(header::CONTENT_TYPE, ctype.parse().unwrap());
            h.insert(REQUEST_HEADER, REQUEST_HEADER_VALUE.parse().unwrap());
            if let Some(v) = fetch {
                h.insert(SEC_FETCH_SITE_HEADER, v.parse().unwrap());
            }
        }
        r
    }

    /// 组装一条只带 `Cookie` 头的请求（`cookie_value` 是门与端点共用的唯一取径）。
    fn cookie_req(raw: &str) -> Request<Body> {
        Request::builder()
            .uri("/")
            .header(header::COOKIE, raw)
            .body(Body::empty())
            .unwrap()
    }

    /// 判据：写请求缺 `Origin` 即 403，四条齐全才进得了路由。
    /// 可证伪：删掉 `write_ok` 的 Origin 判定 ⇒ 第一条转红（那一条其余三条都给齐了，
    ///   只有 Origin 那一判挡得住）；把 `application/json` 判成不容 `; charset=` 的精确
    ///   等值 ⇒ 第二条转红。
    #[tokio::test]
    async fn write_requires_origin_and_json_type() {
        let app = router(test_state().await);
        let no_origin = app
            .clone()
            .oneshot(write_req(false, "application/json", None))
            .await
            .unwrap();
        assert_eq!(no_origin.status(), StatusCode::FORBIDDEN);

        let full = app
            .clone()
            .oneshot(write_req(true, "application/json; charset=utf-8", None))
            .await
            .unwrap();
        // 过了门但该端点还没有路由 ⇒ 落到资产分发，被「只认 GET」那一闸挡下。
        assert_eq!(full.status(), StatusCode::METHOD_NOT_ALLOWED);
    }

    /// 判据：`GET` 带**不匹配的** `Origin` 一律 403；同源带上或干脆省略都照原路径走到底。
    /// 依据：协议 §7「有 Origin 则必须精确匹配」无条件，唯一豁免是「浏览器省略 Origin」——
    ///   省略 ≠ 带错。`http://192.168.1.10:1` 是「同 IP 跨端口」形态，`évil` 是非 ASCII 取值。
    /// 可证伪：删掉 `gate` 里「`Origin` 在场 ⇒ 必须同源」那一腿 ⇒ 前三条断言转红（公开资产的
    ///   GET 一路 200）；把在场判定换成 `header_of`（非 ASCII 折成空串）⇒ 第三条单独转红。
    #[tokio::test]
    async fn get_with_a_foreign_origin_is_rejected() {
        let app = router(test_state().await);
        for origin in [
            "http://evil.example",
            "http://192.168.1.10:1",
            "http://évil.example",
        ] {
            let mut r = req("/styles/popup.css", "GET", "192.168.1.42", Body::empty());
            r.headers_mut()
                .insert(header::ORIGIN, origin.parse().unwrap());
            let resp = app.clone().oneshot(r).await.unwrap();
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{origin} 不应放行");
        }
        let mut allowed = req("/styles/popup.css", "GET", "192.168.1.42", Body::empty());
        allowed
            .headers_mut()
            .insert(header::ORIGIN, "http://192.168.1.10:17890".parse().unwrap());
        let same_origin = app.clone().oneshot(allowed).await.unwrap();
        assert_eq!(same_origin.status(), StatusCode::OK, "精确同源不得被挡");
        // 新腿不得误伤「浏览器省略 Origin」那一档豁免：顶层导航仍走到会话腿。
        let omitted = app
            .oneshot(req(POPUP_PATH, "GET", "192.168.1.42", Body::empty()))
            .await
            .unwrap();
        assert_eq!(omitted.status(), StatusCode::FOUND);
    }

    /// 判据：写请求带 `Sec-Fetch-Site: cross-site` 一律 403，其余四条齐全也一样；
    ///   `same-origin` 形态不受影响。
    /// 可证伪：删掉 `write_ok` 末尾那一判 ⇒ 第一条转红；把它写成「该头非空即拒」⇒
    ///   第二条转红。
    #[tokio::test]
    async fn cross_site_fetch_is_rejected() {
        let app = router(test_state().await);
        let cross = app
            .clone()
            .oneshot(write_req(true, "application/json", Some(CROSS_SITE)))
            .await
            .unwrap();
        assert_eq!(cross.status(), StatusCode::FORBIDDEN);
        let same = app
            .oneshot(write_req(true, "application/json", Some("same-origin")))
            .await
            .unwrap();
        assert_eq!(same.status(), StatusCode::METHOD_NOT_ALLOWED);
    }

    /// 判据：`DELETE` 免 `Content-Type` —— 协议里退出登录就是无体 DELETE，四条指纹只剩三条。
    /// 可证伪：删掉 `write_ok` 里 `*method == Method::DELETE` 那一支 ⇒ 本条转红（落 403）；
    ///   把这一支改成「写方法一律免类型」⇒ 第二条断言转红（POST 无类型也能过门）。
    #[tokio::test]
    async fn delete_without_the_content_type_passes_the_gate() {
        let app = router(test_state().await);
        let mut r = req(SESSION_PATH, "DELETE", "192.168.1.42", Body::empty());
        {
            let h = r.headers_mut();
            h.insert(header::ORIGIN, "http://192.168.1.10:17890".parse().unwrap());
            h.insert(REQUEST_HEADER, REQUEST_HEADER_VALUE.parse().unwrap());
        }
        // 过门但该端点还没有路由 ⇒ 落资产分发，被「只认 GET」那一闸挡下（不是 403）。
        assert_eq!(
            app.clone().oneshot(r).await.unwrap().status(),
            StatusCode::METHOD_NOT_ALLOWED
        );

        let mut post = req(SESSION_PATH, "POST", "192.168.1.42", Body::from("{}"));
        {
            let h = post.headers_mut();
            h.insert(header::ORIGIN, "http://192.168.1.10:17890".parse().unwrap());
            h.insert(REQUEST_HEADER, REQUEST_HEADER_VALUE.parse().unwrap());
        }
        assert_eq!(
            app.oneshot(post).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
    }

    /// 判据：活会话的 Cookie **单独**就能拿到 popup，且拿到的是**注入标记后**的内容。
    /// 依据：顶层导航与 `EventSource` 设不了自定义头 ⇒ 这一档只看 Cookie，CSRF 那一档留给写通道。
    /// 可证伪：给 `cookie_session_ok` 补回 CSRF 成对比对 ⇒ 本条与
    ///   `the_root_page_needs_nothing_but_the_cookie` 同时转红（注入实测）；把 `popup_page`
    ///   改成直接回 `assets::POPUP_HTML` ⇒ 本条最后一行转红。
    /// ⚠ 把 `session_is_live` 的期限比较删掉，server 侧全部用例照样全绿（夹具走
    ///   `MonotonicClock`，跑不到期限；注入实测）——期限腿只由
    ///   `auth::session_is_live_pins_presence_and_absolute_expiry` 的假时钟断言钉住。
    #[tokio::test]
    async fn live_cookie_unlocks_the_popup_page() {
        let state = test_state().await;
        let cookie = session_cookie(&state);
        let mut r = req(POPUP_PATH, "GET", "192.168.1.42", Body::empty());
        r.headers_mut()
            .insert(header::COOKIE, cookie.parse().unwrap());
        let resp = router(state).oneshot(r).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()[header::CONTENT_TYPE],
            "text/html; charset=utf-8"
        );
        let html = body_of(resp).await;
        assert!(html.contains("<body data-runtime=\"lan\">"), "LAN 标记缺席");
    }

    /// 判据：页面两条路径共用同一枚会话原语——门里 ✗ 不得为其中一条另开第二份会话判定。
    /// ✓ 两档语义由认证层的两个具名原语给出：`AuthManager::verify` 判 token 与 CSRF 成对，
    ///   `AuthManager::session_is_live` 判存在性与期限。
    /// ✓ 门只做「选原语」这一件事。
    /// ✗ 门里不得内联比对秘密、也不得自己判期限——判定腿只长在上面那两枚原语上。
    /// 可证伪：给 `cookie_session_ok` 换回 `verify` 成对判定 ⇒ 本条与上一条同时转红；把
    ///   `known_path` 的 `SESSION_PAGES` 收缩到只含 `POPUP_PATH` ⇒ 本条单独转红（`/` 落 404）。
    #[tokio::test]
    async fn the_root_page_needs_nothing_but_the_cookie() {
        let state = test_state().await;
        let cookie = session_cookie(&state);
        let mut r = req("/", "GET", "192.168.1.42", Body::empty());
        r.headers_mut()
            .insert(header::COOKIE, cookie.parse().unwrap());
        let resp = router(state).oneshot(r).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    /// 判据：Cookie 里的 token 认证层不认识 ⇒ 仍 302，且不泄漏任何正文。
    /// 可证伪：门里的会话档整体跳过 ⇒ 本条与 `unauthenticated_page_redirects_to_login` 同时
    ///   转红；取到 token 后把判定写成恒真 ⇒ 本条单独转红（两条注入均实测）。
    /// ⚠ 「会话已过期」那一支在 server 夹具里跑不到（`MonotonicClock` 到不了 TTL），由
    ///   `auth::session_is_live_pins_presence_and_absolute_expiry` 的假时钟断言钉。
    #[tokio::test]
    async fn unknown_cookie_token_still_redirects() {
        let app = router(test_state().await);
        let mut r = req(POPUP_PATH, "GET", "192.168.1.42", Body::empty());
        let bogus = format!("{SESSION_COOKIE}=not-a-minted-token");
        r.headers_mut()
            .insert(header::COOKIE, bogus.parse().unwrap());
        let resp = app.oneshot(r).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FOUND);
        assert_eq!(resp.headers()["location"], LOGIN_PATH);
        assert!(body_of(resp).await.is_empty(), "被挡的页面不得带正文");
    }

    /// 判据：被拒响应同样带齐三个公共头（错误页也是浏览器会渲染的内容）。
    /// 可证伪：让 `deny` 直接 `Response::new(Body::empty())` 而不走 `build` ⇒ 转红。
    /// ⚠ 本条只挡「路径未命中」那一支（门里 404 / `.fallback` 支）；「路径命中而方法不匹配」
    ///   走的是 MethodRouter 的兜底，由 `method_mismatch_responses_still_carry_the_common_headers`
    ///   单独钉 —— 两支来源不同，合成一条就有一支没人看。
    #[tokio::test]
    async fn rejected_responses_still_carry_the_common_headers() {
        let app = router(test_state().await);
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/nonexistent.js")
                    .header("Host", "192.168.1.10:17890")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let headers = resp.headers();
        assert!(headers.contains_key(header::CONTENT_SECURITY_POLICY));
        assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        assert_eq!(headers[header::REFERRER_POLICY], "no-referrer");
    }

    /// 判据：路径命中而方法不匹配的 405 也带齐三个公共头（这一支不经资产分发）。
    /// 依据：`/popup.html` 登记了路由，`POST` 没有 ⇒ 落 MethodRouter 的兜底；不挂
    ///   `.method_not_allowed_fallback` 时那一支是 axum 自带的裸 405（见 `router` 的那段依据）。
    /// 可证伪：删掉 `router` 里的 `.method_not_allowed_fallback(...)` ⇒ 三条头断言全转红，
    ///   状态码仍是 405（所以必须点头，不能只判状态）；`rejected_responses_...` 那条仍绿。
    #[tokio::test]
    async fn method_mismatch_responses_still_carry_the_common_headers() {
        let state = test_state().await;
        let cookie = session_cookie(&state);
        let mut r = req(POPUP_PATH, "POST", "192.168.1.42", Body::from("{}"));
        {
            let h = r.headers_mut();
            h.insert(header::ORIGIN, "http://192.168.1.10:17890".parse().unwrap());
            h.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
            h.insert(REQUEST_HEADER, REQUEST_HEADER_VALUE.parse().unwrap());
            h.insert(header::COOKIE, cookie.parse().unwrap());
        }
        let resp = router(state).oneshot(r).await.unwrap();
        assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);
        let headers = resp.headers();
        assert!(headers.contains_key(header::CONTENT_SECURITY_POLICY));
        assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        assert_eq!(headers[header::REFERRER_POLICY], "no-referrer");
        // `Allow` 由 axum 在响应尚无该头时补（`routing/route.rs:178`），取值 = 该路径登记过的
        // 方法集；本兜底 handler 不自己写 `Allow`，写了就会把 axum 那一枚顶掉。
        assert_eq!(headers[header::ALLOW], "GET,HEAD");
    }

    /// 判据：`Cookie` 只在**首个**等号处切分、同名多枚取**首枚**，键不命中即 `None`。
    /// 依据：会话 token 是 Base64，值里可带 `=` 填充；按末个等号切会把值截断（`tok=1=2` 的
    ///   值是 `1=2`）。同名只可能来自手搓请求——浏览器不给同一 host/path 发重名 Cookie。
    /// 可证伪：把 `split_once('=')` 换成 `rsplit_once` ⇒ 第一条转红（键变成 `tok=1`，取不到值）；
    ///   把 `find_map` 换成收集后取末枚 ⇒ 第二条转红。
    #[test]
    fn cookie_value_splits_at_the_first_equals_sign() {
        let padded = cookie_req("tok=1=2");
        assert_eq!(cookie_value(&padded, "tok").as_deref(), Some("1=2"));
        let duplicated = cookie_req("tok=first; tok=second");
        assert_eq!(cookie_value(&duplicated, "tok").as_deref(), Some("first"));
        let absent = cookie_req("other=1");
        assert_eq!(cookie_value(&absent, "tok"), None);
    }
}
