//! 局域网控制的 HTTP 层：来源门、路径白名单、公共响应头、静态资产分发与五个协议端点。
//!
//! 依赖：`assets::ASSETS`（可服务路径的唯一口径）、
//!       `auth::{AuthManager, CSRF_HEADER, SESSION_COOKIE}`、
//!       `dispatch::{ALLOWED_COMMANDS, execute, is_mutation, parse_command, Executor}`、
//!       `events::{EventBus, SubReject, Subscriber}`、
//!       `model::{BootstrapInfo, CommandRequest, CommandResponse, LanInterface, Limits,
//!       REMOTE_PROTOCOL_VERSION}`、`network` 的三个纯判定函数、
//!       `commands::get_locale_pack`、`process::append_verbose_log`、`state::lock_unpoisoned`
//! 提供：`AppState` / `Admission` / `router` / `csp_header` / `response_headers`
//!
//! ✗ 本文件只做「判定 + 分发 + 端点编排」：参数校验与本机副作用全在 `dispatch`
//!   （命令端点只准走 `dispatch::execute` 那一枚入口），监听与启停归运行期层。
//! ✓ 本文件不起 TCP、不调 `network::enumerate`：路由测试用 `tower::ServiceExt::oneshot`
//!   直接打 `router`，真机侧行为由验收脚本兜（见 AGENTS「验收与回归纪律」）。

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::rejection::{BytesRejection, FailedToBufferBody};
use axum::extract::{ConnectInfo, DefaultBodyLimit, Request, State};
use axum::http::HeaderValue;
use axum::http::{header, HeaderMap, HeaderName, Method, StatusCode};
use axum::middleware::Next;
use axum::response::sse::{KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Extension;
use axum::Router;
use serde::{Deserialize, Serialize};
use tokio::sync::{Semaphore, SetOnce};

use crate::commands::get_locale_pack;
use crate::lan_control::assets::{self, ASSETS, LOGIN_PATH, POPUP_PATH};
use crate::lan_control::auth::{AuthManager, CSRF_HEADER, SESSION_COOKIE};
use crate::lan_control::dispatch::{self, Executor};
use crate::lan_control::events::{EventBus, SubReject, SubscriberStream};
use crate::lan_control::model::{
    BootstrapInfo, CommandRequest, CommandResponse, LanError, LanInterface, Limits,
    REMOTE_PROTOCOL_VERSION,
};
use crate::lan_control::network;
use crate::process::append_verbose_log;
use crate::state::lock_unpoisoned;

// ── 路径口径 ────────────────────────────────────────────

/// 引导端点：无会话即可取「协议版本 + 语言 + 是否已认证」。
const BOOTSTRAP_PATH: &str = "/api/v1/bootstrap";
/// 会话端点：换取 / 撤销 Cookie（POST 与 DELETE 同路径）。
const SESSION_PATH: &str = "/api/v1/session";
/// 命令端点：读写两通道共用的唯一入口（分类见 `dispatch::is_mutation`）。
const COMMAND_PATH: &str = "/api/v1/command";
/// 事件流端点：只答 `GET` 的 SSE 长连接（协议 §7 的会话档）。
/// ✓ 秘密不入 query：认证信息只从 `Cookie` 头取，
/// ✗ 不得开 `?token=` 一类的地址栏后门
///   （URL 会进浏览器历史、代理日志与 `Referer`）。
const EVENTS_PATH: &str = "/api/v1/events";
/// 需要会话的页面：popup 是控制面本体，根路径给它同一份内容。
const SESSION_PAGES: &[&str] = &["/", POPUP_PATH];
/// 需要会话、但会话失败要回 401（而非 302）的 API 路径。
/// ✓ 与 `SESSION_PAGES` 同款登记、同一枚会话原语（`AuthManager::session_is_live`），
///   只有**出口形态**不同：页面档要跳转、API 档要状态码。
/// 依据：协议 §7 把「无会话 / 已过期」归给门（401），「缺 CSRF」归给端点（403）；
///   API 档若也回 302，`fetch` 跟随后拿到的是登录页 HTML，前端无从区分「掉线」与「命令失败」。
/// ✓ 事件流与命令通道同批登记在本表：它是第三档 API，复用同一枚原语，
///   ✗ 不得为它另开第三份会话判定（存活期的复核在流里，不在门里，判据见 `gate` 的会话腿）。
const SESSION_APIS: &[&str] = &[COMMAND_PATH, EVENTS_PATH];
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
        || SESSION_APIS.contains(&path)
        || path == LOGIN_PATH
        || path == BOOTSTRAP_PATH
        || path == SESSION_PATH
        || ASSETS.iter().any(|(p, ..)| *p == path)
}

/// 判据：无需会话即可访问 = 登录页 + 引导/会话端点 + 已登记资产里的**非页面**项。
/// ✗ `POPUP_PATH` 不在这一档：未认证访问它必须 302 到登录页，且不得泄漏任何内容。
/// ✗ `COMMAND_PATH` 不在这一档（它由 `SESSION_APIS` 登记）；`SESSION_PATH` 倒是在——
///   POST 它的目的就是换会话，要求先有会话是循环。
/// 依据：登录页要在「无会话」状态下就能加载 ⇒ 它引用的样式与脚本必须公开；页面本身承载
///   控制面结构，不属于这一档。
/// ✓ 登录页的内容随 `assets::ASSETS` 登记 ⇒ `redirect_to_login` 的 302 目标可达，分发走
///   `fallback(serve_asset)` 按表命中即可。✗ 不得为它单开一条 `.route`，也不得在本判之外
///   再加第二处登录页特判（同一档位两处各判一半 = 改一处就漏）。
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

/// 命令通道的额度令牌（协议 §5 的「普通命令在途 ≤ 8」与「写队列 64 项、单 worker 串行」）。
/// ✓ 三枚都是 `Semaphore` 而不是互斥锁：它管的是**并发上界**，跨 `await` 持有令牌正是设计
///   用法，不受「持锁区只做纯内存操作」那条约束（那条针对 `Mutex`）。
/// 依据：`model::Limits` 是纯常量枚举（`pub enum Limits {}`），而额度是随请求涨跌的运行期
///   计数 ⇒ ✗ 不得把 `Semaphore` 塞进 `Limits`（常量位放状态 = 既无处安放又不可克隆）。
/// ✓ 写通道两道额度：`write_queue` 给上界
/// （满即 429，✗ 不排无界队）、`write_lane` 给串行
///   （恒 1 枚，等价于「单 worker 顺序执行」而不必起需要关停序列的后台任务）。
/// 位置：数值唯一来源是 `Limits::{MAX_INFLIGHT_READS, MAX_WRITE_QUEUE}`，本结构只搬运。
/// ✗ 不得为串行另起后台任务或新线程：关停口径归运行期启停层，这里起 = 留孤儿任务。
/// 判据：额度令牌形状唯一在此：新增额度只准加在本结构的 `Semaphore` 枚上、数值从
///   `model::Limits` 搬运（协议 §5 的额度数值不散落第二处）。
/// ⚠ `fresh_slot` 不是第四枚令牌：它不占额度、不参与 429 判定，是「同飞共享」的登记槽；
///   持锁区只做纯内存操作（登记 / 摘除一个 `Arc`），跨 `await` 持有的是 lead 的令牌与
///   `FreshGuard`，✗ 互斥守卫任何时刻不跨 `await` 存活（口径见 `run_admitted` 上方注释）。
pub struct Admission {
    /// 读命令在途额度。
    pub read: Arc<Semaphore>,
    /// 写命令「排队 + 在途」额度。
    pub write_queue: Arc<Semaphore>,
    /// 写命令串行令牌。
    pub write_lane: Arc<Semaphore>,
    /// `get_devices_fresh` 的在途航班槽（合流判据与释放路径全在 `run_fresh` / `FreshGuard`）。
    /// ✓ 非认证状态：与 `auth` 的互斥区零嵌套（取槽锁时认证守卫必已释放），不进锁序图；
    ///   ✗ 不得把任何认证判定搬进这把锁。
    fresh_slot: Arc<Mutex<Option<Arc<FreshFlight>>>>,
}

impl Admission {
    /// 按 `Limits` 建三枚额度与一枚合流槽。
    /// 位置：额度形状的构造点唯一在此，✗ 别处（含运行期启停层）不得再 `Semaphore::new` 一份。
    pub fn new() -> Self {
        Self {
            read: Arc::new(Semaphore::new(Limits::MAX_INFLIGHT_READS)),
            write_queue: Arc::new(Semaphore::new(Limits::MAX_WRITE_QUEUE)),
            write_lane: Arc::new(Semaphore::new(1)),
            fresh_slot: Arc::new(Mutex::new(None)),
        }
    }
}

/// `get_devices_fresh` 的在途航班：一条执行 + 一个终值槽。
/// ✓ 字段只有一枚 `SetOnce`：终值「恰好写一次」正是它的语义（已写再写返回 Err，不覆盖），
///   等待者经 `wait()` 挂到同一次写。
/// 依据：tokio 1.53.1 的 `sync::OnceCell` 没有 `wait()`（set/get/filled 三件），拿不到
///   「等第一次初始化」这一形态；`SetOnce` 的 `wait` 在 set_once.rs:339。
struct FreshFlight {
    done: SetOnce<Result<serde_json::Value, LanError>>,
}

/// 只在读通道走在途合并的那一枚命令。
/// ✓ 合并范围到这一枚为止：新增第二枚必须同批改 `run_fresh` 的入参口径并复核
///   「无参数 ⇒ 结果与调用方无关」那条依据，✗ 不得顺手做成通用合并框架。
const FRESH_COMMAND: &str = "get_devices_fresh";

/// 航班槽的 RAII 回收器：lead 的 future 无论怎么结束——正常返回、错误返回、被外层
///   期限丢弃——都必须「补写终值 + 清槽」。
/// 依据：tokio 的 `timeout` 丢弃 future 时**同步**运行其 `Drop`（futures 取消语义），
///   而被丢弃的 lead 再没有机会执行函数体里的 `set` ⇒ 不靠 Drop 兜底，等待者就悬在
///   一个永不填充的槽上（它们各自的外层期限只兜「悬死」，兜不出可共享的失败值）。
/// ✓ 补写的终值是 429 `busy`（可重试）而非代 lead 编造成功：等待者的期限各自独立，
///   「在途没了」对它们就是 busy 一档的既有语义（§5 的额度满同码）。
/// ✓ 清槽前按指针比对：只清自己那一代，
/// ✗ 误清别机已登记的新槽会把两次执行并成一路。
struct FreshGuard {
    flight: Arc<FreshFlight>,
    slot: Arc<Mutex<Option<Arc<FreshFlight>>>>,
}

impl Drop for FreshGuard {
    fn drop(&mut self) {
        // ✓ 丢弃 `set` 的 `Err` 属**有下游兜底**一档：仍报 `Err` 说明 lead 已写出真结局，
        //   等待者拿到的那一份比本处补写的 `busy` 更准 ⇒ 本步无事可做，清槽照旧。
        let _ = self.flight.done.set(Err(LanError::new("busy")));
        let mut slot = lock_unpoisoned(&self.slot);
        if slot
            .as_ref()
            .is_some_and(|cur| Arc::ptr_eq(cur, &self.flight))
        {
            *slot = None;
        }
    }
}

/// 一份运行中的服务共享的状态。
/// ✓ **认证**互斥锁只有一把（`auth` 外面这层 `Mutex`）：新增**认证相关**字段不得自带锁，
///   也不得把 `auth` 换成别的同步原语——认证判定与失败预算必须落在同一个互斥区里才原子。
/// 依据：`AuthManager::try_login` 要 `&mut self`，而中间件与端点各持一份克隆 ⇒
///   `Arc<Mutex<_>>` 是最小充分形态。
/// ⚠ 本判据只管认证：非认证的单飞登记槽（`Admission::fresh_slot`）在口径内合法，
///   前提写在那里的字段注释——持锁区纯内存、与 `auth` 零嵌套、不跨 `await` 持守卫。
/// ✓ `admission` 的三枚是信号量、不是锁，因此不进锁序图；但它换到令牌后要跑命令
///   （命令里取 `CONFIG` 锁）⇒ ✗ 不得持 `auth` 守卫等令牌，取令牌必须在守卫释放之后，
///   否则「锁 → 令牌 → 锁」在同一条链上成环。
#[derive(Clone)]
pub struct AppState {
    /// 会话与失败预算的唯一持有者。
    pub auth: Arc<Mutex<AuthManager>>,
    /// 本代际的事件总线（SSE 订阅表与序号轴）；`/api/v1/events` 与退出登录共用这一枚。
    /// ✓ 必须与 `generation` 同源构造（`EventBus::new(generation)` 取同一个数）：代际号有两处
    ///   消费者（封套里的 `generation` 供前端判弃、`LanStatus` 供界面比对），两把尺就会
    ///   出现「前端按封套弃掉当前代事件」。
    /// 依据：总线本体是 `Arc<Shared>` 的克隆，随 `AppState` 一起传给中间件与端点 ⇒
    ///   ✗ 不得在端点里现造总线（那会让订阅表按请求重建，一条流都连不上）。
    pub bus: Arc<EventBus>,
    /// 命令执行器。
    /// ✓ 生产构造点注入 `Executor::Live { app }`（运行期启停层），测试构造点注入
    ///   `Executor::recording()` 得到的那一枚，用同批返回的句柄断言「落没落到本机」。
    pub executor: Executor,
    /// 读 / 写两通道的额度令牌。
    pub admission: Arc<Admission>,
    /// 本机绑定的网卡行：`address` 是比对用的 IP，`prefix_len` 决定同网段判定。
    pub bound: LanInterface,
    /// 监听端口。✓ `Host` 与 `Origin` 的端口比对用它，
    /// ✗ 不得从 `bound` 推断。
    pub port: u16,
    /// 服务代际：页面与事件流据此丢弃跨代残留。
    /// ⚠ 本字段只搬运、不消费：跨代判弃在事件载荷里做（`events::EventEnvelope` 的 `generation` 键），
    ///   服务端端点不读它；读点出现前先留位，✗ 不得靠删字段消警告。
    #[allow(dead_code)]
    pub generation: u64,
    /// ✓ 只允许测试构造点置真（放行回环对端与无 `ConnectInfo` 的形态）。
    /// ✗ 生产构造点必须置 false：真机对端不可能是本机回环。
    pub allow_loopback: bool,
}

// ── 路由 ────────────────────────────────────────────────

/// 组装路由：页面与资产分发 + 四个协议端点 + body 限额 + 来源门。
/// ✓ 只挂已实现的分发：
/// ✗ 不得预留尚未接线端点的路由（路由表与端点必须同批出现）。
/// ✓ 路径命中而方法不匹配的一支也要有兜底 handler，否则它绕开公共响应头清单。
/// 依据：`.layer` 后加者在外，故门在最外、限额在内 ⇒ 被来源挡掉的需求不到体，
///   过了门的请求才受 `Limits::MAX_BODY` 约束。
/// 位置：`MAX_BODY` 的生效点在**端点读体**那一瞬（`Bytes` 抽取器按这里的限额包装 body），
///   不读体的分发（页面 / 资产 / bootstrap / DELETE）永远碰不到它；413 的可证伪用例见
///   `overlong_command_body_is_rejected`。
pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(popup_page))
        .route(POPUP_PATH, get(popup_page))
        .route(BOOTSTRAP_PATH, get(bootstrap))
        .route(SESSION_PATH, post(session_login).delete(session_logout))
        .route(COMMAND_PATH, post(command))
        // ✓ 事件流只答 GET：`EventSource` 只能发 GET，而 HEAD 走写通道校验（`is_safe` 只认
        //   GET）⇒ 挂 `get(...)` 连带登记的 HEAD 在门里就要 Origin 与配对头，不会白建订阅。
        .route(EVENTS_PATH, get(events_stream))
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

// ── 协议端点 ────────────────────────────────────────────

/// `POST /api/v1/session` 的载荷（协议 §7 的 `JSON {code}`）。
/// ✓ 禁止未知字段：拼错键名要 400，
/// ✗ 不得静默按「码缺席」去试登录——一次拼写错误就烧进
///   §5「每来源 IP 60 秒 5 次」的预算，用户看到的是「什么都没做就被锁住」。
/// 位置：访问码的比较、失败记账与会话铸造全在 `auth::AuthManager::try_login`，本层只搬运。
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LoginRequest {
    code: String,
}

/// 判据：bootstrap 与「登录成功」共用同一枚载荷构造——§7 把 CSRF 的发放点定在这两处，
///   写两份必然出现「一处给了命令清单、另一处漏了」。
/// ✓ 未认证（`csrf` 为 `None`）只缺后两项：`csrf_token` 与 `capabilities` 的**缺席**就是
///   「未认证」的信号，✗ 不得回空串 / 空数组占位（前端会把「字段在但没值」读成已认证）。
/// ✓ `code_required` 由调用方从**本代认证器**取，✗ 本层不得读 `data/lan_code.txt` 现算——
///   登录判定用的就是内存那份，读盘会让页面说「不需要码」而提交被拦（或反之），且给档位开出
///   第二个口径（判据见 `AuthManager::code_required`）。
/// 依据：`strings` 未认证也给——§7 明文允许整包文案（界面词、非机密）；登录页此刻没有
///   已认证通道，另立一份登录专用翻译就是第二个源。
/// 位置：语言码与文案唯一来源 `commands::get_locale_pack`，命令清单唯一来源
///   `dispatch::ALLOWED_COMMANDS`，✗ 本函数不得内联抄一份命令名。
fn bootstrap_payload(csrf: Option<String>, code_required: bool) -> BootstrapInfo {
    let pack = get_locale_pack();
    BootstrapInfo {
        protocol_version: REMOTE_PROTOCOL_VERSION,
        authenticated: csrf.is_some(),
        code_required,
        locale: pack.locale,
        strings: pack.strings,
        capabilities: csrf.as_ref().map(|_| dispatch::ALLOWED_COMMANDS.to_vec()),
        csrf_token: csrf,
    }
}

/// `GET /api/v1/bootstrap`：引导载荷，无会话即可取。
/// ✓ 会话状态只影响**载荷内容**、不影响**能不能取**：本路径在 `public_path` 一档，门不做
///   会话判定；✗ 未认证不得回 401——登录页正是在未认证态调它拿协议版本与文案。
/// 依据：CSRF 走 `auth::AuthManager::csrf_for`——页面重载后浏览器只带 Cookie，而 `verify`
///   的入参就要 CSRF，走 `verify` 是循环。
async fn bootstrap(State(state): State<AppState>, headers: HeaderMap) -> Response {
    // ✓ 守卫是语句内临时量：`and_then` 返回即释放，
    // ✗ 不得提到外层绑定（那会跨住整段响应构造）。
    let csrf = cookie_value(&headers, SESSION_COOKIE)
        .and_then(|token| lock_unpoisoned(&state.auth).csrf_for(&token));
    // ✓ 门禁档位另取一次同一把锁：守卫仍是语句内临时量（判据见上一行），✗ 不得把两件事并进
    //   一个外层绑定跨住 `json_build`。
    let code_required = lock_unpoisoned(&state.auth).code_required();
    json_build(StatusCode::OK, &bootstrap_payload(csrf, code_required))
}

/// `POST /api/v1/session`：访问码换会话，成功同时给 Cookie 与 CSRF。
/// ✓ 判定次序「预算 → 访问码 → 会话名额」不得在本层重排或代做，唯一实现点在
///   `auth::AuthManager::try_login`；本端点只做载荷解析、peer 键搬运与响应装配。
/// ✓ 失败只回状态码：命令通道的 `{request_id, ok, error}` 契约体是给配对用的，这里没有 id
///   可配，§7 的归属表按状态码即可分流（401 码不对 / 429 被限流）。
/// 依据：失败预算键取 `ConnectInfo` 的 IP 字符串（§5「每来源 IP」）。门已保证生产路径拿得到
///   peer，取不到只可能是测试注入形态（`allow_loopback`）⇒ 空串键 = 这类请求共用一份预算，
///   方向是 fail-closed；✗ 不得改成「取不到就不计失败」（那等于给无 peer 的构造点开豁免）。
async fn session_login(
    State(state): State<AppState>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let raw = match body {
        Ok(raw) => raw,
        Err(rejection) => {
            let (reason, status) = body_rejection(&rejection);
            append_verbose_log(&format!("[lan] 会话登录读体失败: {reason}"));
            return deny(status);
        }
    };
    let Ok(LoginRequest { code }) = serde_json::from_slice::<LoginRequest>(&raw) else {
        // ✓ 载荷不合法不进 `try_login`：那会把「客户端写错了字段名」记成一次爆破尝试。
        return deny(StatusCode::BAD_REQUEST);
    };
    let outcome = lock_unpoisoned(&state.auth).try_login(
        &peer.map_or(String::new(), |Extension(ConnectInfo(addr))| {
            addr.ip().to_string()
        }),
        &code,
    );
    // ✓ 成功腿的 `code_required` 取在 `try_login` 之后：无码档的放行必然与之一致，
    //   ✗ 不得在这里按「送进来的码是否为空」反推档位——那是让载荷去猜判定，两处会漂移。
    let code_required = lock_unpoisoned(&state.auth).code_required();
    // 守卫随上面这条语句结束释放；✗ 不得持 `auth` 守卫构造响应（跨 await 持锁的同一判据）。
    match outcome {
        Ok(session) => {
            let mut resp = json_build(
                StatusCode::OK,
                &bootstrap_payload(Some(session.csrf.clone()), code_required),
            );
            insert_session_cookie(&mut resp, &session.token, Limits::SESSION_TTL_MS / 1000);
            resp
        }
        Err(error) => {
            append_verbose_log(&format!("[lan] 会话换取失败: {}", error.code));
            deny(lan_status(&error))
        }
    }
}

/// `DELETE /api/v1/session`：撤销本会话并清 Cookie。
/// ✓ 三档出口各用一个原语，
/// ✗ 不得在端点里内联比对秘密串：`session_is_live` 判「有没有会话」
///   （401 那一档），`verify` 判「CSRF 配不配对」（403 那一档），两枚都在认证层。
/// 依据：§7 把本路径标为「会话+CSRF」，而它在门里属公开档（`public_path`）⇒ 会话存在性在
///   这条链上**只在此处**判，不与门的会话腿重复（对照 `gate` 的 `SESSION_APIS` 分岔）。
/// ✓ §7 的「关闭该会话的 SSE」随本端点落地：撤销会话后必须调 `events::EventBus::close_session`，
///   ✗ 不得只撤会话留一条孤儿流（认证层已不认识这枚 token，流却还在往外吐本机状态）。
async fn session_logout(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let token = cookie_value(&headers, SESSION_COOKIE).unwrap_or_default();
    let (paired, live) = {
        let auth = lock_unpoisoned(&state.auth);
        (
            auth.verify(&token, header_of(&headers, CSRF_HEADER), true)
                .is_some(),
            auth.session_is_live(&token),
        )
    };
    if !live {
        return deny(StatusCode::UNAUTHORIZED);
    }
    if !paired {
        // ✓ 403 刻意走裸 `deny`、不带 `{request_id, ok, error}` 契约体：状态值与
        //   `lan_status(forbidden)` 相同，而本端点没有 request_id 可配（§7 的配对体只在
        //   命令通道出现），前端按状态码即可分流。
        return deny(StatusCode::FORBIDDEN);
    }
    // ✓ 先撤销、后发删除 Cookie：反过来的中间态是一条谁也带不回来的活会话（白占 §5 的 16 个名额）。
    lock_unpoisoned(&state.auth).revoke(&token);
    // ✓ 撤销会话必须同批关掉它的事件流（§7 的退出语义）：只撤会话不断流，老连接要在剩余
    //   期限内继续收本机事件——它带着一枚认证层已不再认识的 token，却还能读到设备清单。
    // 依据：本调用摘掉订阅行 ⇒ 行里的发送端析构，挂在 `poll_recv` 上的流被唤醒后按
    //   `closed` / 通道结束两档之一收尾（不必等 15 秒心跳把挂起的 poll 叫醒）。
    // 位置：关流的唯一入口是 `events::EventBus::close_session`，✗ 本端点不得自己摸订阅表。
    state.bus.close_session(&token);
    let mut resp = deny(StatusCode::NO_CONTENT);
    insert_session_cookie(&mut resp, "", 0);
    resp
}

/// `POST /api/v1/command`：读写两通道共用的唯一入口。
/// ✓ 判定次序固定：读体（413/400）→ 载荷反序列化（400）→ `request_id` 形状（400）→ CSRF
///   成对（403）→ `dispatch::parse_command`（400/403）→ 通道额度（429/503）→ 执行器。
///   形状校验排在 CSRF 之前是为了让**每一个**能回带 id 的分支都只回带已校验的串（判据见
///   `CommandResponse::request_id`）；CSRF 与白名单都在**碰到本机状态之前**，✗ 不得把额度或
///   执行提到它们前面（那等于让只有 Cookie 的跨站脚本咬住串行令牌）。
/// 依据：读体用 `Bytes` 抽取器而非 `Json<T>`——后者把超限与语法错误折进同一枚
///   `JsonRejection`，§7 的 413 档就分不出来（判据见 `body_rejection`）。抽取器在 handler 体
///   之前运行，所以「读体先于一切」是层序决定的事实，不是本函数的可调次序。
/// ✓ 命令只准走 `dispatch::execute`（唯一入口判据见那枚函数）。
/// ✓ §5 的「命令期限 30 秒」套在「等额度 + 执行」整段上，到点回 504 `timeout`：
///   ✗ 不得只盖执行腿——请求在队列里躺满期限后再去动本机，回给页面的「已完成」就是谎言
///   （§7「提示状态待刷新」同口径）。
/// 依据：被 `timeout` 丢弃的 future 连同三枚额度令牌一起释放（信号量的语义就是「持有者消失
///   即归还」），一次超时不会把额度永久吃掉；断言见 `queued_write_hits_the_command_deadline`。
/// 位置：`timeout` → 504 的归属仍在 `lan_status`，本函数只造那一枚错误码。
async fn command(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let raw = match body {
        Ok(raw) => raw,
        Err(rejection) => {
            let (reason, status) = body_rejection(&rejection);
            return body_failed(status, reason);
        }
    };
    let Ok(parsed) = serde_json::from_slice::<CommandRequest>(&raw) else {
        return body_failed(StatusCode::BAD_REQUEST, "命令载荷不是约定的三键对象");
    };
    // ✓ 形状不合法就不回带原串：`request_id` 是未校验的远端字节，§7 只要它做响应配对。
    if !request_id_ok(&parsed.request_id) {
        return command_failed(String::new(), "bad-argument");
    }
    let id = parsed.request_id;
    let paired = cookie_value(&headers, SESSION_COOKIE)
        .and_then(|token| {
            let csrf = header_of(&headers, CSRF_HEADER);
            lock_unpoisoned(&state.auth).verify(&token, csrf, true)
        })
        .is_some();
    if !paired {
        return command_failed(id, "forbidden");
    }
    if let Err(error) = dispatch::parse_command(&parsed.command, &parsed.args) {
        append_verbose_log(&format!(
            "[lan] 命令被拒: {} 码 {}",
            allowed_name(&parsed.command),
            error.code
        ));
        return command_error(id, error);
    }
    let mutation = dispatch::is_mutation(&parsed.command);
    append_verbose_log(&format!(
        "[lan] 命令受理: {}",
        allowed_name(&parsed.command)
    ));
    match tokio::time::timeout(
        Duration::from_millis(Limits::COMMAND_TIMEOUT_MS),
        run_admitted(&state, mutation, &parsed.command, &parsed.args),
    )
    .await
    {
        Ok(Ok(data)) => json_build(StatusCode::OK, &CommandResponse::succeeded(id, data)),
        Ok(Err(error)) => command_error(id, error),
        Err(_) => command_error(id, LanError::new("timeout")),
    }
}

/// 判据：一条命令只有在拿到对应通道的额度之后才准落到执行器（§5 两档限额的唯一落点）。
/// ✓ 读通道 `try_acquire_owned`、不给排队：`MAX_INFLIGHT_READS` 是「在途」上界，排队等于把它
///   变成「8 + 无界等待」，而读命令本就可重试 ⇒ 满了立刻 429 `busy`。
/// ✓ 写通道两道、顺序固定：先占 `MAX_WRITE_QUEUE` 名额（满即 429 `queue-full`，§5「队列 64 项
///   …满时 429」），再等 `write_lane` 的串行令牌；颠倒会让排不上队的请求先咬住串行令牌。
/// ✓ 写通道定序的承诺边界：「同时最多一条写在跑」+「按登记到 `write_lane` 的次序放行」；
///   ✗ 不承诺按 HTTP 到达序——两枚写请求在取令牌前各自要过读体 / 反序列化，耗时不同即
///   可能换序；本层不为此再养一个「全局序号登记」的排队形状。
/// 依据：`tokio::sync::Semaphore` 是公平信号量，令牌按请求次序发放
///   （tokio-1.53.1/src/sync/semaphore.rs:20「permits are given out in the order they
///   were requested」）；串行令牌恒 1 枚，等待队列上界即 `Limits::MAX_WRITE_QUEUE` = 64，
///   满员立刻 429 而非无界静默排队。
/// ✓ 跨客户端 / 跨浏览器的写序不由本层负责：协议 §9 的前端节流（同一目标一个在途值 +
///   一个最后待发送值）与本条「后端串行」共同兜住「旧音量不得在新值之后落库」；
///   运行期起线后若改由执行层 actor 串行，本处随批迁移。
/// 依据：跨 `await` 持有的是额度令牌而非互斥守卫，不触 AGENTS「持锁区只做纯内存操作」那条对
///   `Mutex` 的约束（口径见 `Admission` 头注释）；令牌绑定的变量名带下划线前缀是「只持有、
///   不读值」的写法，✗ 不得简写成裸 `_`（那会在同一条语句里立刻归还，额度形同不存在）。
/// ✓ 三枚令牌都由上面的绑定量在函数返回时自动归还，
/// ✗ 不得手写归还；今后若给命令加执行期限，
///   被 `timeout` 丢弃的这条 future 同样自动归还（信号量的语义就是「持有者消失即释放」）。
/// 位置：`shutting-down` 一支今天不可达——`acquire_owned` 只在信号量被 `close()` 后失败，
///   本文件从不 close；留着是为了关停语义有处可落，✗ 不得改成 `expect`（panic 会断整条连接）。
async fn run_admitted(
    state: &AppState,
    mutation: bool,
    name: &str,
    args: &serde_json::Value,
) -> Result<serde_json::Value, LanError> {
    if !mutation {
        let _read = state
            .admission
            .read
            .clone()
            .try_acquire_owned()
            .map_err(|_| LanError::new("busy"))?;
        if name == FRESH_COMMAND {
            // 单枚命令走同飞合流，额度令牌照拿（判据与槽释放路径见 `run_fresh`）。
            return run_fresh(state, args).await;
        }
        return dispatch::execute(&state.executor, name, args).await;
    }
    let _queued = state
        .admission
        .write_queue
        .clone()
        .try_acquire_owned()
        .map_err(|_| LanError::new("queue-full"))?;
    let _lane = state
        .admission
        .write_lane
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| LanError::new("shutting-down"))?;
    dispatch::execute(&state.executor, name, args).await
}

/// 判据：`get_devices_fresh` 的在途合流唯一实现点——同时只一条执行在跑，后进者挂到
///   同一航班**共享同一个结局**（成功与失败都共享，✗ 首枚失败后各等待者再各打一次链路）。
/// 依据：该命令无参数（`dispatch::parse_command` 对它只收 `EmptyArgs`）⇒ 结果与调用方
///   无关，共享无损；合流落在**通道层**而 ✗ 不在执行层加缓存：`dispatch::execute` 的
///   「每调用一次起一次真实任务」唯一入口判据因此原样成立。
/// ✓ 是在途槽、不是缓存：执行一结束（成功 / 失败 / 被外层期限丢弃）`FreshGuard::drop`
///   即释放槽，下一个请求必然重新跑真链路。
/// ✓ 等待者同样占一格读额度：这正是「在途 ≤ 8」在额度层的体现，合流只省链路上的重复
///   枚举，✗ 不得为等待者跳过额度另开门。
/// 位置：登记与摘除只在 `Admission::fresh_slot`；持锁区只搬运 `Arc`（纯内存），
///   ✗ 不得持槽锁跨 `await`，也不得与 `auth` 守卫嵌套（取槽时认证判定已返回）。
async fn run_fresh(
    state: &AppState,
    args: &serde_json::Value,
) -> Result<serde_json::Value, LanError> {
    let (flight, is_lead) = {
        let mut slot = lock_unpoisoned(&state.admission.fresh_slot);
        match slot.as_ref() {
            Some(cur) => (cur.clone(), false),
            None => {
                let fresh = Arc::new(FreshFlight {
                    done: SetOnce::new(),
                });
                *slot = Some(fresh.clone());
                (fresh, true)
            }
        }
    };
    if !is_lead {
        return flight.done.wait().await.clone();
    }
    // lead 从登记成功的一瞬起由守卫兜底：`timeout` 丢弃本 future 时 Drop 同步执行，
    // 槽与终值都不会停在「半路死掉」的状态。
    let _guard = FreshGuard {
        flight: flight.clone(),
        slot: state.admission.fresh_slot.clone(),
    };
    let outcome = dispatch::execute(&state.executor, FRESH_COMMAND, args).await;
    // ✓ 丢弃 `set` 的 `Err` 属**无状态后果**一档：`Err` 只在「终值已写定」时出现，而写定的
    //   那一份就是全体等待者已经拿到的结局 ⇒ 回滚与上报都无对象（能写终值的只有 lead 和它的守卫）。
    let _ = flight.done.set(outcome.clone());
    outcome
}

/// `GET /api/v1/events`：事件流（协议 §7 的会话档，只带 Cookie）。
/// ✓ 认证只在门里判一次（`cookie_session_ok` → `session_is_live`）：
/// ✗ 本端点不得再补一档
///   401 出状态码（判据见 `gate` 的会话腿），✗ 也不得改用 `verify`——`EventSource` 设不了
///   自定义头，那一判在这条链上恒假（原语选择见 `auth::AuthManager::session_is_live` 的头注释）。
/// ✓ 「不只握手」那一档落在流的每一轮 poll（`events::SubscriberStream::poll_next` 每轮先复核
///   会话）：撤销与到期都在那里断流，✗ 不得把长连接的存活判定推回门里（门只在这条请求上跑一次）。
/// 依据：§9 明文「会话期限必须在长连接存活期间复核，不能只在握手校验」；订阅成功即占
///   §5 的一格名额，直到流析构（`events::SubscriberStream::drop` 摘行）才归还。
/// ✓ 订阅被拒按 `SubReject` 两档分流：满额走 `deny(429)`、已关停走 `deny(503)`，与 §7 的
///   「429 限额 / 503 关停或队列不可用」逐档对齐；✗ 不得挤掉别的会话的连接腾名额
///   （会话归属归认证层裁决，本层只管额度），✗ 也不得回查总线内部状态区分两档（原因由类型带上）。
/// 位置：Cookie 缺席这一支今天不可达（门先挡），仍按 fail-closed 取空串——空 token 订阅到的
///   流在第一轮 poll 因 `session_is_live("")` 为假即结束；✗ 不得改成 `expect`（panic 会把
///   整条连接崩掉，且那条链上没有可上报的调用方）。
async fn events_stream(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let token = cookie_value(&headers, SESSION_COOKIE).unwrap_or_default();
    let subscriber = match state.bus.subscribe(&token) {
        Ok(subscriber) => subscriber,
        Err(SubReject::Full) => return deny(StatusCode::TOO_MANY_REQUESTS),
        Err(SubReject::Closed) => return deny(StatusCode::SERVICE_UNAVAILABLE),
    };
    sse_build(subscriber.into_stream(state.auth.clone()))
}

/// 判据：`request_id` = 1..=64 个 ASCII 字母数字 / `_` / `-`（§7 原文）。
/// 依据：它要原样回带进响应正文并可能落日志 ⇒ 放开控制字符等于让远端在 JSON 里塞任意串、
///   在日志里伪造 `[模块]` 前缀（`append_verbose_log` 的行格式约定）。
/// ✗ 不得用 `str::is_alphanumeric`：那是 Unicode 语义（`é`、`一` 都算字母），与 §7 的 ASCII
///   约束不同形；长度按字节判即可，纯 ASCII 下字节数 = 字符数。
fn request_id_ok(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= Limits::MAX_REQUEST_ID
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// 判据：**错误码 → HTTP 状态码**的唯一映射点（协议 §7 的错误归属表）。
/// ✓ 逐码列出、不用启发式归类；新增契约码必须同批在本表加一行并在
///   `lan_status_maps_every_contract_code` 的期望表加一行，漏一处即红（该条按 `ERROR_CODES`
///   全表逐码断言，兜底支接不住有期望的码）。
/// 依据：`unsupported` 落 500 而不是 400——它表示「本服务契约不符」（如成功载荷序列化失败），
///   是服务端错，不是调用方错；`port-in-use` / `interface-*` / `listener-ended` / `actor-gone`
///   落 503——服务级前提不满足，请求本身没错（今天这五枚只由运行期启停层产生，走
///   `LanStatus` 上屏而不经本映射，列全是为了让本表对码表穷尽）。
/// ⚠ §5 归属表里的 409「代际或能力不满足」在本服务**没有服务端落点**，故本表不列它：
///   代际不符由**客户端**判弃（§9「重连后收到先前代际事件必须丢弃」）——`CommandRequest` 只有
///   `request_id` / `command` / `args` 三键，请求侧没有任何可与之比对的代际字段；
///   能力不符只有 `command-blocked` 一枚（命令名不在清单 = `parse_command` 的兜底臂），落 403。
///   ⚠ `unsupported` 不属能力档：它是「未知码归一 + 成功载荷序列化失败」那一枚（`model.rs` 的
///   `canonical_code`、`dispatch.rs` 的 `ok`（成功载荷支），走本表 `_` 档即 500。
///   ✗ 不得为凑齐归属表造一条永不触发的 409 分支。
fn lan_status(err: &LanError) -> StatusCode {
    match err.code.as_str() {
        "unauthorized" => StatusCode::UNAUTHORIZED,
        "bad-argument" => StatusCode::BAD_REQUEST,
        "forbidden" | "command-blocked" | "target-gone" => StatusCode::FORBIDDEN,
        "not-found" => StatusCode::NOT_FOUND,
        // ✓ `save-failed` 落 500：本机写口令文件失败是服务端错，与调用方请求内容无关
        //   （远端页面根本够不到那条命令，本行只为「码表穷尽」而存在，判据见函数头）。
        "save-failed" => StatusCode::INTERNAL_SERVER_ERROR,
        "rate-limited" | "busy" | "queue-full" => StatusCode::TOO_MANY_REQUESTS,
        "timeout" => StatusCode::GATEWAY_TIMEOUT,
        "shutting-down"
        | "port-in-use"
        | "interface-gone"
        | "interface-enum-failed"
        | "listener-ended"
        | "actor-gone" => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// 判据：读体失败只在这一处定性——超限 413、其余（体读不上来）400，并给出可落日志的中文事由。
/// 依据：`Bytes` 抽取器按 `router` 里 `DefaultBodyLimit::max(Limits::MAX_BODY)` 包装的请求体
///   取数，超限落到 `FailedToBufferBody::LengthLimitError`（axum-core 0.5.6
///   `extract/rejection.rs:11` 的两变体，另变体 `UnknownBodyError` 覆盖传输层断体）。
/// ✗ 两档的原始信息都不得上屏：拒绝串里可能带内部长度与传输细节，§7 要求原始错误只进日志。
fn body_rejection(rejection: &BytesRejection) -> (&'static str, StatusCode) {
    match rejection {
        BytesRejection::FailedToBufferBody(inner) => match inner {
            FailedToBufferBody::LengthLimitError(_) => {
                ("body 超过 Limits::MAX_BODY", StatusCode::PAYLOAD_TOO_LARGE)
            }
            FailedToBufferBody::UnknownBodyError(_) => ("body 读取失败", StatusCode::BAD_REQUEST),
            // `composite_rejection!` 给两枚拒绝枚举都加了 `#[non_exhaustive]`（axum-core
            // 0.5.6 `macros.rs` 的宏体）⇒ 上游可增变体，兜底按「读不上来」这一档处理。
            _ => ("body 读取失败", StatusCode::BAD_REQUEST),
        },
        // 今天 `BytesRejection` 只有缓冲失败一枚，兜底同上。
        _ => ("body 读取失败", StatusCode::BAD_REQUEST),
    }
}

/// 判据：命令通道里「连载荷都没解析出来」的失败响应——状态码由 `body_rejection` 直给，
///   `request_id` 一律空串（未校验的远端字节不得进响应正文）。
/// ⚠ 413 在 §5 有额度、在 §7 有状态码，却没有对应的契约错误码 ⇒ 错误体给 `bad-argument`
///   （同属「参数/协议」档）。✗ 不得为此往 `ERROR_CODES` 加码：那张表是界面文案的对账单，
///   加一枚就得动双语言包，而这一档前端只看状态码。
fn body_failed(status: StatusCode, reason: &str) -> Response {
    append_verbose_log(&format!("[lan] 命令读体失败: {reason}"));
    json_build(
        status,
        &CommandResponse::failed(String::new(), LanError::new("bad-argument")),
    )
}

/// 判据：命令通道的失败响应形态唯一（`{request_id, ok:false, error}` + 由码派生的状态码）。
/// 位置：状态码只准从 `lan_status` 来，✗ 调用点不得自带状态（那是第二处映射）。
fn command_failed(request_id: String, code: &str) -> Response {
    command_error(request_id, LanError::new(code))
}

fn command_error(request_id: String, error: LanError) -> Response {
    let status = lan_status(&error);
    json_build(status, &CommandResponse::failed(request_id, error))
}

/// 判据：进日志的命令名只准是 `ALLOWED_COMMANDS` 里的常量。
/// 依据：命令名来自远端且此刻**可能尚未过白名单**（被拒的那一支正是要日志的），原串可含
///   换行 ⇒ 直接落日志等于让攻击者伪造 `[模块]` 前缀、把一行拆成两行。
/// ✓ 表外一律折成 `?`：
/// ✗ 不得「截断后落日志」（截断串仍可能被拼进别的判定）。
fn allowed_name(raw: &str) -> &'static str {
    dispatch::ALLOWED_COMMANDS
        .iter()
        .copied()
        .find(|known| *known == raw)
        .unwrap_or("?")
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
        header_of(req.headers(), header::HOST.as_str()),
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
            header_of(req.headers(), header::ORIGIN.as_str()),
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
    // ✓ 非公开路径按形态分两档出口：页面档会话失败 ⇒ 302（顶层导航要的是跳转），
    //   `SESSION_APIS` 档 ⇒ 401（协议 §7 把「无会话 / 已过期」归门给，端点只判 CSRF 成对 ⇒ 403）。
    //   两档共用上面那一判，分岔只发生在出口形态上。
    // ✗ 分岔不得复用 `public_path` 这一判：它的判据句是「无需会话即可访问」，套到 API 档即谎报。
    // ✗ 本档判过会话的路径（页面 + `SESSION_APIS`）端点不得再补一次 `session_is_live` 复核：
    //   写通道要的秘密配对走 `verify`（它的存在性腿不另出状态码）。`DELETE /api/v1/session`
    //   在门里属公开档，它的存在性与配对两判都落在那一端——同一条链仍只判一遍（判据见那里）。
    //   ⚠ 事件流是这条判据的**唯一例外形态**，且例外不落在端点上：一条连接要活过多次门判定，
    //   §9 要求「期限在长连接存活期间复核」，那一复核在 `events::SubscriberStream::poll_next`
    //   每一轮里做（✗ 不得把「每轮复核」理解成端点里再加一次判定后另出状态码——握手那一判
    //   仍然只此一次，两条链各管各的时间尺度）。
    if !cookie_session_ok(&state, &req) {
        return if SESSION_APIS.contains(&path.as_str()) {
            deny(StatusCode::UNAUTHORIZED)
        } else {
            redirect_to_login()
        };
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
        header_of(req.headers(), header::ORIGIN.as_str()),
        &state.bound.address,
        state.port,
    ) {
        return false;
    }
    let json_body = *method == Method::DELETE
        || header_of(req.headers(), header::CONTENT_TYPE.as_str()).starts_with("application/json");
    json_body
        && header_of(req.headers(), REQUEST_HEADER) == REQUEST_HEADER_VALUE
        && header_of(req.headers(), SEC_FETCH_SITE_HEADER) != CROSS_SITE
}

/// 判据：只有 Cookie 的会话档——从 `Cookie` 取 token，一次锁内调用 `session_is_live` 判活。
/// ✓ 不读 CSRF 头：顶层导航与 `EventSource` 都设不了自定义头，加这一判那两档永远不可达。
/// ✓ 三类消费（会话页面、`SESSION_APIS` 的命令通道与事件流）共用同一枚原语，都从本函数过。
/// 依据：§7 把事件流定为「会话档 + 只带 Cookie」，与顶层导航同一形态；`EventSource` 设不了
///   自定义头 ⇒ 写通道那枚 `verify` 在这条链上恒假，✗ 不得拿它当事件流的握手判定。
/// ⚠ 本函数只管**握手**那一判；事件流存活期的复核在 `events::SubscriberStream::poll_next`
///   每一轮里做（判据见 `gate` 会话腿的例外条目），✗ 不得据此省掉每轮复核，也不得把
///   复核挪回门里（门在这条请求上只跑一次）。
/// ✗ 不得为事件流再开第三档会话判定。
/// 位置：存在性与期限的判定原语在 `auth::AuthManager::session_is_live`（成对判定在
///   `auth::AuthManager::verify`，落点是写通道端点），门里只**选原语**。
/// ✗ 门里不得自建会话表、手解期限字段或内联比对秘密。
fn cookie_session_ok(state: &AppState, req: &Request<Body>) -> bool {
    let Some(token) = cookie_value(req.headers(), SESSION_COOKIE) else {
        return false;
    };
    // ✓ 持锁区只做纯内存判定，且守卫是语句内临时量：返回即释放，
    // ✗ 不得把守卫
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
/// ⚠ 无人直接调用它：整条链是 `build` / `sse_build` → `apply_common_headers` →
///   `response_headers` → 本函数；留 `pub` 是给未接线端点复用同一口径，今天拿不到它也不会
///   漏挂头（公共头只在 `apply_common_headers` 一处挂上）。
pub fn csp_header() -> String {
    "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'"
        .to_string()
}

/// 公共响应头清单：CSP + `nosniff` + `no-referrer`。
/// ✓ 三个缺一不可，且必须挂在**每一个**响应上（403 / 404 / 302 / 事件流也不例外）——错误响应
///   同样是浏览器会渲染的内容，漏 CSP 就等于给被拒请求开一份无约束渲染。
/// 位置：CSP 串的唯一生成点是 `csp_header`，此处不重抄一遍。
/// ⚠ 无人直接调用它：唯一入口是 `apply_common_headers`（`build` 与 `sse_build` 两枚出口共用），
///   留 `pub` 是给未接线端点自查头清单形状，取值仍以本函数为唯一口径。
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

/// 判据：本服务的每一个响应都必须经**公共头出口**出头——普通响应走 `build`，事件流走
///   `sse_build`，两枚共用 `apply_common_headers`。
/// ✗ 不得出现「裸 `Response::new`」或「上游 `IntoResponse` 直接返回」的第三条出口路径——
///   那会绕开公共头清单。
fn build(status: StatusCode, content_type: Option<&'static str>, body: Body) -> Response {
    let mut resp = Response::new(body);
    *resp.status_mut() = status;
    if let Some(mime) = content_type {
        resp.headers_mut()
            .insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    }
    apply_common_headers(&mut resp);
    resp
}

/// 判据：公共头清单的挂载动作只在这一处——`build` 与 `sse_build` 都从它过。
/// 位置：清单取值口径在 `response_headers`；✗ 任何出口不得自己 insert 那三枚头（两处各写
///   一份必然改一半，而 CSP 接错的是「被拒请求也照样渲染」这一整档）。
fn apply_common_headers(resp: &mut Response) {
    for (name, value) in response_headers() {
        // ✓ 头名与取值全是本仓常量（ASCII、无换行）⇒ 换算不可能失败；真失败要 panic 而不是
        //   静默漏挂，漏挂 CSP 比崩更糟。
        let value = HeaderValue::from_str(&value).expect("公共响应头必须是 ASCII 常量");
        // `from_static` 对含大写的名字直接 panic —— 正是「宁可崩也不静默漏挂」的方向。
        let name = HeaderName::from_static(name);
        resp.headers_mut().insert(name, value);
    }
}

/// 判据：事件流响应的唯一构造点（长连接专用出口，仍挂公共头清单）。
/// ✓ 不重抄 `content-type` 与 `cache-control`：`Sse` 的 `IntoResponse` 自带
///   `text/event-stream` + `no-cache`（axum-0.8.9 `src/response/sse.rs:97-98`）。
/// ✓ `X-Accel-Buffering: no` 必须挂：反代（nginx 一族）默认缓冲响应，事件会被攒着整批下发，
///   §5 的实时性承诺直接失效；该头不在反代后面时被忽略，挂了无害。
/// ✓ 心跳间隔从 `Limits::SSE_KEEPALIVE_MS` 取：`KeepAlive::default()` 的 15 秒是上游写死的
///   另一枚数字（同文件 527），限额数值的唯一来源必须是 `model::Limits`（AGENTS 限额纪律）。
/// 位置：✗ 不得把这条出口并进 `build`——`Sse` 的 body 是它自己的封装类型，套 `build` 的签名
///   要先把事件流手工编成字节，等于把 SSE 的分帧口径抄第二份。
fn sse_build(stream: SubscriberStream) -> Response {
    let keep_alive = KeepAlive::default().interval(Duration::from_millis(Limits::SSE_KEEPALIVE_MS));
    let mut resp = Sse::new(stream).keep_alive(keep_alive).into_response();
    apply_common_headers(&mut resp);
    resp.headers_mut().insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    resp
}

/// 被拒响应的唯一形态：状态码 + 空体 + 公共头。
/// ✓ 不带任何正文：
/// ✗ 不得把「为什么被拒」写进体里——来源与路径信息正是探测者要的。
fn deny(status: StatusCode) -> Response {
    build(status, None, Body::empty())
}

/// JSON 响应的唯一构造点：仍从 `build` 出头（公共头清单唯一，判据见那里）。
/// ✓ 序列化失败回 500 + 空体并落日志，
/// ✗ 不得回「200 但体是空的」——前端会把解析异常当成
///   合法空载荷（AGENTS「失败路径不得留下成功状态」）。
/// 依据：本文件的载荷全是本仓结构体，序列化不出去只有「值本身不可表示」一类（`f64::NAN`
///   进 map）⇒ 属编码错误，不是运行时输入问题，所以这一支不需要错误码。
/// ⚠ 命令通道的业务失败不走这一支：它带 `{ok:false,error}` 契约体，见 `command_error`。
fn json_build<T: Serialize>(status: StatusCode, payload: &T) -> Response {
    match serde_json::to_vec(payload) {
        Ok(bytes) => build(status, Some("application/json"), Body::from(bytes)),
        Err(e) => {
            append_verbose_log(&format!("[lan] 应答序列化失败: {e}"));
            deny(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

/// 判据：`Set-Cookie` 的属性串只在这一处拼——登录给活值，退出给「空值 + `Max-Age=0`」的删除值。
/// ✓ 只发 `Max-Age`、不发 `Expires`：后者按墙上时钟算，改系统时间就能提前或延后会话，而认证层
///   的期限判定走单调时钟（口径见 `auth::AuthManager::session_is_live`）——同一份期限不该有两把尺。
/// ✓ 浏览器删除 Cookie 的形态是「同名 + 空值 + `Max-Age=0`」（RFC 6265 §4.1.2.2 的过期判定）：
///   只清值不给 `Max-Age` 不会让浏览器删掉已存的那枚。
/// ✗ 不设 `Domain`（不设即只绑当前 host，写 `Domain=` 反而铺到子域）、
/// ✗ 不设 `Secure`
///   （§7：HTTP 明文下浏览器直接丢弃 = 看着安全其实没存）、✗ 不用 `__Host-` 前缀（它要求 HTTPS）。
fn insert_session_cookie(resp: &mut Response, token: &str, max_age_secs: u64) {
    let value = format!(
        "{SESSION_COOKIE}={token}; HttpOnly; SameSite=Strict; Path=/; Max-Age={max_age_secs}"
    );
    // ✓ 取值 = 本文件常量 + `auth` 用 URL_SAFE_NO_PAD 铸的 token（字母数字与 `-` `_`），
    //   `from_str` 只拒控制字符与非 ASCII ⇒ 不可能失败；真失败要 panic 而不是静默发出
    //   「状态成功却没有 Cookie」的响应（与 `build` 同一口径）。
    let header = HeaderValue::from_str(&value).expect("会话 Cookie 必须是 ASCII");
    resp.headers_mut().insert(header::SET_COOKIE, header);
}

/// 未登录访问页面 → 302 到登录页。
/// 依据：顶层导航只有 GET 会走到这里，302 与 303/307 对 GET 的处理一致；取 302 与协议
///   §7 那张表的说法对齐（✗ 不得改成 307：那要求客户端保留方法与请求体）。
/// 位置：目标路径口径 = `assets::LOGIN_PATH`。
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
/// 位置：入参取 `&HeaderMap` 而不是 `&Request`——门拿到的是整条请求，端点抽取器拿到的就是
///   头表，两边共用这一枚才不会出现「只解一侧」的两份取径。
fn header_of<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
}

/// 判据：从 `Cookie` 头按 `name=value` 逐片段取值，只在**首个**等号处切分。
/// ✗ 不得在调用点再手解一遍 `Cookie` 头——门与端点都复用本函数，两处各写一份必然改一半；
///   为两枚键引 `cookie` crate 也不划算（多一枚依赖多一处审计面）。
/// 依据：Cookie 值本身可含 `=`（Base64 填充形态），按最后一个等号切会把值截断；
///   同名多枚只可能来自手搓请求（浏览器不会给同一 host/path 发重名 Cookie），此处取首枚。
fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    let raw = headers.get(header::COOKIE)?.to_str().ok()?.to_string();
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
    use crate::lan_control::model::ERROR_CODES;
    use axum::body::to_bytes;
    // 逐帧读事件流必须**消费** Body：`Body::into_data_stream` 返回 `BodyDataStream`，
    // 它 impl `futures_core::Stream`（axum-core-0.5.6 `src/body.rs:76`、`:145`）。
    // ✓ 取件走 `tokio_stream::StreamExt`（`Cargo.toml` 的 `tokio-stream` 依赖行——直接依赖；
    //   它再导出同一个
    //   `futures_core::Stream`，tokio-stream-0.1.19 `src/lib.rs:117`，并对 `St: Stream`
    //   做了 blanket impl，同文件 `stream_ext.rs:1213`），✗ 不得为测试新增依赖。
    // ⚠ `axum::body::HttpBody` 是 `http_body::Body` 的再导出（axum-0.8.9 `src/body/mod.rs:4`），
    //   该 trait 只有 `poll_frame`，**没有** `data()`（http-body-1.1.0 `src/lib.rs:38`）——
    //   `data()` 属 `http_body_util::BodyExt`，✗ 不得引用。
    use axum::body::BodyDataStream;
    use std::sync::{Arc, Mutex};
    use tokio::task::yield_now;
    use tokio_stream::StreamExt;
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
    /// ✓ 端点层的测试复用这两个夹具，
    /// ✗ 不得在别处再写一份同源定义。
    /// ✓ 默认执行器是记录档（空 Vec）：任何用例都不准真的落到本机，要断调用记录请用
    ///   `state_with_recorder` 换掉那一枚。
    async fn test_state() -> AppState {
        AppState {
            auth: Arc::new(Mutex::new(AuthManager::new(
                AuthLimits::test_default(),
                Arc::new(MonotonicClock),
            ))),
            // ✓ 与下面的 `generation` 取同一个数（判据见 `AppState::bus`）：夹具若错开两枚，
            //   「前端按封套代际判弃」这条链在用例里就与生产不同形。
            bus: Arc::new(EventBus::new(1)),
            executor: Executor::Recording(Arc::new(Mutex::new(Vec::new()))),
            admission: Arc::new(Admission::new()),
            bound: LanInterface {
                id: "test".into(),
                name: "test".into(),
                address: "192.168.1.10".into(),
                prefix_len: 24,
                metric: 25,
                physical: true,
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
    /// 依据：探针取 `/login.html`——它是页面档、由 `fallback(serve_asset)` 按 `ASSETS` 分发，
    ///   于是同一判顺带钉住「登录页已登记且 302 目标可达」（未登记时这里拿到 404）。
    /// 可证伪：删掉 `ASSETS` 里 `LOGIN_PATH` 那一行 ⇒ 本条红在状态码断言上。
    #[tokio::test]
    async fn responses_carry_csp() {
        let app = router(test_state().await);
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/login.html")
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
        // 四条齐全 ⇒ 过门进 `session_login`；载荷 `{}` 缺 `code` 字段 ⇒ 400（不是 401：
        // 端点压根没拿到访问码，不进失败预算，判据见 `session_login`）。
        assert_eq!(full.status(), StatusCode::BAD_REQUEST);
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
        // 放行 ≠ 登录成功：四条指纹齐全 ⇒ 进端点，`{}` 缺 `code` 落 400（405 是路由缺席的形态）。
        assert_eq!(same.status(), StatusCode::BAD_REQUEST);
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
        // 过门进 `session_logout`：没带 Cookie ⇒ 无会话可撤，落 §7 的 401（免 `Content-Type`
        // 那一判生效的证据是「不是 403」）。
        assert_eq!(
            app.clone().oneshot(r).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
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
        let headers = padded.headers();
        assert_eq!(cookie_value(headers, "tok").as_deref(), Some("1=2"));
        let duplicated = cookie_req("tok=first; tok=second");
        let headers = duplicated.headers();
        assert_eq!(cookie_value(headers, "tok").as_deref(), Some("first"));
        let absent = cookie_req("other=1");
        assert_eq!(cookie_value(absent.headers(), "tok"), None);
    }

    // ── 协议端点 ────────────────────────────────────────

    /// GET 一条路径（完整路由 + 门；对端固定同网段，与 `req` 同一份定义）。
    async fn get(path: &str) -> Response {
        router(test_state().await)
            .oneshot(req(path, "GET", "192.168.1.42", Body::empty()))
            .await
            .unwrap()
    }

    /// 补齐写请求的四条同源指纹。
    /// ✓ 端点用例一律走这里：差一条就落回门里（403），测不到端点本身。
    fn sign_write(r: &mut Request<Body>) {
        let h = r.headers_mut();
        h.insert(header::ORIGIN, "http://192.168.1.10:17890".parse().unwrap());
        h.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
        h.insert(REQUEST_HEADER, REQUEST_HEADER_VALUE.parse().unwrap());
        h.insert(SEC_FETCH_SITE_HEADER, "same-origin".parse().unwrap());
    }

    /// `test_state` + 当前访问码：端点用例的入口夹具。
    async fn state_with_code() -> (AppState, String) {
        let state = test_state().await;
        let code = lock_unpoisoned(&state.auth).access_code();
        (state, code)
    }

    /// `test_state` 的执行器换成记录档，连同可断言的调用清单一起返回（`_` 位是访问码）。
    async fn state_with_recorder() -> (AppState, String, Arc<Mutex<Vec<String>>>) {
        let (executor, calls) = Executor::recording();
        let mut state = test_state().await;
        state.executor = executor;
        let code = lock_unpoisoned(&state.auth).access_code();
        (state, code, calls)
    }

    async fn post_session(state: &AppState, code: &str) -> Response {
        let payload = serde_json::json!({ "code": code }).to_string();
        let mut r = req(SESSION_PATH, "POST", "192.168.1.42", Body::from(payload));
        sign_write(&mut r);
        router(state.clone()).oneshot(r).await.unwrap()
    }

    /// 取一份引导载荷的 JSON（与 `get` 的分工：这一枚收 `state`，用例得以先切档位再问引导）。
    async fn bootstrap_of(state: &AppState) -> serde_json::Value {
        let resp = router(state.clone())
            .oneshot(req(BOOTSTRAP_PATH, "GET", "192.168.1.42", Body::empty()))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "引导载荷无会话也可取");
        serde_json::from_str(&body_of(resp).await).unwrap()
    }

    /// 走 HTTP 换回可直接塞进 `Cookie` 头的那一段（`名字=值`，属性部分不回发）。
    /// ✓ 与 `session_cookie` 的分工：这一枚经端点与 `Set-Cookie` 属性表，测的是「服务端发出的
    ///   Cookie 浏览器存得下」；`session_cookie` 绕过 HTTP 从认证层直取，只喂门与页面的用例。
    async fn login_cookie(state: &AppState, code: &str) -> String {
        let resp = post_session(state, code).await;
        assert_eq!(resp.status(), StatusCode::OK, "取 Cookie 的登录必须成功");
        let raw = resp.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .to_string();
        raw.split(';')
            .next()
            .expect("Set-Cookie 至少有一段")
            .to_string()
    }

    /// 从 Cookie 取该会话的 CSRF——走 bootstrap 端点（协议给页面的唯一取径）。
    /// ✗ 不得绕过 HTTP 直接从认证层拿：绕过即跳过「带活 Cookie 的页面重载」这一唯一让
    ///   `auth::csrf_for` 上场的生产路径（出口口径见那枚函数的注释）。
    async fn csrf_of(state: &AppState, cookie: &str) -> String {
        let mut r = req(BOOTSTRAP_PATH, "GET", "192.168.1.42", Body::empty());
        r.headers_mut()
            .insert(header::COOKIE, cookie.parse().unwrap());
        let resp = router(state.clone()).oneshot(r).await.unwrap();
        let v: serde_json::Value = serde_json::from_str(&body_of(resp).await).unwrap();
        v["csrf_token"]
            .as_str()
            .expect("已认证的 bootstrap 必须带 csrf_token")
            .to_string()
    }

    /// 命令端点的唯一打点：Cookie / CSRF 各自可缺（§7 的三档要分开构造），载荷按字符串给
    /// （非法 JSON、超长体都要能造）。
    async fn post_command_raw(
        state: &AppState,
        cookie: Option<&str>,
        csrf: Option<&str>,
        payload: String,
    ) -> Response {
        let mut r = req(COMMAND_PATH, "POST", "192.168.1.42", Body::from(payload));
        sign_write(&mut r);
        if let Some(cookie) = cookie {
            r.headers_mut()
                .insert(header::COOKIE, cookie.parse().unwrap());
        }
        if let Some(csrf) = csrf {
            r.headers_mut().insert(CSRF_HEADER, csrf.parse().unwrap());
        }
        router(state.clone()).oneshot(r).await.unwrap()
    }

    async fn post_command(
        state: &AppState,
        cookie: Option<&str>,
        csrf: Option<&str>,
        body: &serde_json::Value,
    ) -> Response {
        post_command_raw(state, cookie, csrf, body.to_string()).await
    }

    /// 先登录再发命令（Cookie 与 CSRF 都补齐）。
    async fn post_command_as(state: &AppState, code: &str, payload: &str) -> Response {
        let cookie = login_cookie(state, code).await;
        let csrf = csrf_of(state, &cookie).await;
        post_command_raw(state, Some(&cookie), Some(&csrf), payload.to_string()).await
    }

    /// 同上但直接返回响应体（状态非 200 先红在断言里，不会把「拿不到 JSON」混进来）。
    async fn post_command_body_as(
        state: &AppState,
        code: &str,
        payload: &str,
    ) -> serde_json::Value {
        let resp = post_command_as(state, code, payload).await;
        assert_eq!(resp.status(), StatusCode::OK);
        serde_json::from_str(&body_of(resp).await).expect("命令响应必须是 JSON")
    }

    /// 凭证齐全的命令请求（`tokio::spawn` 要把请求连同路由搬进 `'static` 任务，
    /// 而 `post_command_raw` 按引用收 state ⇒ 搬不进任务，故另立一枚构造器）。
    fn command_request(cookie: &str, csrf: &str, payload: &str) -> Request<Body> {
        let mut r = req(
            COMMAND_PATH,
            "POST",
            "192.168.1.42",
            Body::from(payload.to_string()),
        );
        sign_write(&mut r);
        r.headers_mut()
            .insert(header::COOKIE, cookie.parse().unwrap());
        r.headers_mut().insert(CSRF_HEADER, csrf.parse().unwrap());
        r
    }

    /// 读命令载荷（`get_config` 属读通道、无参数）。
    fn read_payload(id: &str) -> String {
        format!(r#"{{"request_id":"{id}","command":"get_config","args":{{}}}}"#)
    }

    /// 写命令载荷（`set_default_device` 属写通道，参数只需一个非空设备键）。
    fn write_payload(id: &str) -> String {
        format!(
            r#"{{"request_id":"{id}","command":"set_default_device","args":{{"deviceId":"x"}}}}"#
        )
    }

    /// `test_state` 的执行器换门控档，返回（状态, 访问码, 调用记录句柄, 闸门）四元组。
    /// 位置：闸门初始 0 枚令牌——lead 记录名字后停在闸口，`add_permits` 放行、`close` 折败。
    async fn state_with_gated() -> (AppState, String, Arc<Mutex<Vec<String>>>, Arc<Semaphore>) {
        let (executor, calls, gate) = Executor::gated();
        let mut state = test_state().await;
        state.executor = executor;
        let code = lock_unpoisoned(&state.auth).access_code();
        (state, code, calls, gate)
    }

    /// 命中合流的读命令载荷（`get_devices_fresh` 属读通道、无参数）。
    fn fresh_payload(id: &str) -> String {
        format!(r#"{{"request_id":"{id}","command":"get_devices_fresh","args":{{}}}}"#)
    }

    /// 自旋让出，直到「k 格读额度被占 + 槽已登记 + 执行记录 ≥ 1 条」或重试预算用尽。
    /// 依据：从换到读令牌到挂进闸口/终值槽之间没有任何可挂起的 `await`（oneshot 的体
    ///   读取一次 poll 即就绪）⇒ 观测成立时全部请求必已停在闸口或终值槽上，✗ 不能只凭
    ///   「spawn 过」断定它们进窗了；未进窗时不等待，由调用点断言先红（红在「没跑到」，
    ///   不会把「等到了」混进后面的共享断言里）。
    async fn wait_fresh_window(state: &AppState, calls: &Mutex<Vec<String>>, inflight: usize) {
        for _ in 0..64 {
            if state.admission.read.available_permits() == Limits::MAX_INFLIGHT_READS - inflight
                && lock_unpoisoned(&state.admission.fresh_slot).is_some()
                && !calls.lock().unwrap().is_empty()
            {
                return;
            }
            yield_now().await;
        }
    }

    /// 判据：未登录的 bootstrap 只给语言与「未认证」，✗ 不给设备/配置/会话数/访问码，也不给
    ///   CSRF 与命令清单（§7 把后两枚定为「已认证额外返回」）。
    /// 可证伪：`authenticated` 写成恒 `true` ⇒ 第一条断言转红；`csrf_token` 未认证也回空串占位
    ///   ⇒ 缺席循环转红；`capabilities` 写成无条件给 ⇒ 同循环转红；`code_required` 写死 `false`
    ///   ⇒ 档位那条转红（登录页摘掉输入框，需要码的机器变成谁都进不来）。
    #[tokio::test]
    async fn bootstrap_leaks_nothing_before_login() {
        let resp = get(BOOTSTRAP_PATH).await;
        let v: serde_json::Value = serde_json::from_str(&body_of(resp).await).unwrap();
        assert_eq!(v["authenticated"], false);
        assert_eq!(v["protocol_version"], REMOTE_PROTOCOL_VERSION);
        assert!(v["locale"].is_string());
        // ✓ 档位字段恒在且默认档为「要码」：登录页的 fail-closed 默认与它同源，
        //   ✗ 不得把它做成 `skip_serializing_if`（缺席 = 让远端页面自己猜档位）。
        assert_eq!(v["code_required"], true, "有码档必须明说要码");
        for forbidden in [
            "csrf_token",
            "capabilities",
            "devices",
            "config",
            "access_code",
            "client_count",
        ] {
            assert!(v.get(forbidden).is_none(), "未认证时不得出现 {}", forbidden);
        }
    }

    /// 判据：无码档在 HTTP 面成立——引导载荷说 `code_required = false`，且**空码**提交换得到会话；
    ///   同一条空码提交在要码档仍是 401（放宽只发生在无码档，✗ 不得把「空串」本身当通行证）。
    /// 可证伪：删掉 `try_login` 的 `self.open` 分支 ⇒ 第二条转红（说不需要码却被要码）；把
    ///   `session_login` 改成「码为空直接放行」⇒ 第四条转红（要码档被空串绕过，门禁形同虚设）。
    /// 依据：登录页的提交体在无码档就是空串（判据见 `lan-login.js` 的 `syncAccessMode`），
    ///   本条钉的是「页面按引导渲染」与「服务端按同一份执行态判定」两端对齐。
    #[tokio::test]
    async fn open_mode_answers_bootstrap_and_admits_the_empty_code() {
        let state = test_state().await;
        lock_unpoisoned(&state.auth).set_open();
        assert_eq!(bootstrap_of(&state).await["code_required"], false);
        let admitted = post_session(&state, "").await;
        assert_eq!(
            admitted.status(),
            StatusCode::OK,
            "无码档的空串必须换到会话"
        );
        assert_eq!(
            bootstrap_of(&state).await["code_required"],
            false,
            "成功腿也要回同一档位"
        );
        let pinned = test_state().await;
        assert_eq!(
            post_session(&pinned, "").await.status(),
            StatusCode::UNAUTHORIZED,
            "要码档下空串仍按口令不符处理"
        );
    }

    /// 判据：错码 401 且不设 Cookie；对码 200 且 Cookie 属性齐全（HttpOnly + SameSite=Strict +
    ///   Path=/，无 Domain、无 Secure——HTTP 下 Secure 会让浏览器直接丢弃，反而变成
    ///   「看起来安全其实没存」）。
    /// 可证伪：`insert_session_cookie` 里补一个 `Secure` ⇒ 最后一行转红；改成不写 `HttpOnly`
    ///   ⇒ 属性循环转红；把 `session_login` 的失败支改成也回 Cookie ⇒ 第二条断言转红。
    /// ⚠ 「不设 Cookie」那一判数的是 `get_all(..)` 的**全部**枚数（`GetAll` 既无 `is_empty`
    ///   也无 `len`，只能 `.iter().count()`）：`get(..)` 只取首枚，多条 `Set-Cookie` 时判的
    ///   **不是同一件事**——本条要钉的是「一枚都不许有」。
    #[tokio::test]
    async fn session_login_sets_a_lan_only_cookie() {
        let (state, code) = state_with_code().await;
        let bad = post_session(&state, "0000000000000000").await;
        assert_eq!(bad.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            bad.headers().get_all(header::SET_COOKIE).iter().count(),
            0,
            "被拒的登录一枚 Set-Cookie 都不许发"
        );
        let good = post_session(&state, &code).await;
        assert_eq!(good.status(), StatusCode::OK);
        let cookie = good.headers()[header::SET_COOKIE].to_str().unwrap();
        for must in [SESSION_COOKIE, "HttpOnly", "SameSite=Strict", "Path=/"] {
            assert!(
                cookie.contains(must),
                "Cookie 属性缺失 {}: {}",
                must,
                cookie
            );
        }
        assert!(
            !cookie.contains("Secure"),
            "HTTP 明文下设 Secure 会让 Cookie 被丢弃"
        );
    }

    /// 判据：无 Cookie 的命令 401；有 Cookie 但缺 CSRF 头 403；两者齐全 200。
    /// 依据：§7 把「无会话 / 已过期」归门（401，走 `SESSION_APIS` 那一档），「缺 CSRF」归端点
    ///   （403）——两档必须分开，混成一档前端就分不清掉线与命令被拒。
    /// 可证伪：把门里 API 档的出口从 401 改成 302 ⇒ 第一条转红；把 `SESSION_APIS` 留空 ⇒
    ///   第一条落 302 转红；把 `command` 的 CSRF 判定删掉 ⇒ 第二条转红（会走到执行器回 200）。
    #[tokio::test]
    async fn command_requires_cookie_and_csrf() {
        let (state, code) = state_with_code().await;
        let body = serde_json::json!({"request_id": "r1", "command": "get_config", "args": {}});
        assert_eq!(
            post_command(&state, None, None, &body).await.status(),
            StatusCode::UNAUTHORIZED
        );
        let cookie = login_cookie(&state, &code).await;
        assert_eq!(
            post_command(&state, Some(&cookie), None, &body)
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
        let csrf = csrf_of(&state, &cookie).await;
        let ok = post_command(&state, Some(&cookie), Some(&csrf), &body).await;
        assert_eq!(ok.status(), StatusCode::OK);
    }

    /// 判据：被拒命令**一次都不落到执行器**（端到端版，钉的是路由到 dispatch 的接线）。
    /// 可证伪：删掉 `parse_command` 的 `_ => Err` 分支 ⇒ 记录条数从 0 变 1，本条转红（与
    ///   `dispatch` 侧同名判据互补：那一条测分发，这一条测「HTTP 有没有绕开分发」）。
    #[tokio::test]
    async fn blocked_command_makes_no_host_side_effect() {
        let (state, code, calls) = state_with_recorder().await;
        let resp = post_command_as(
            &state,
            &code,
            r#"{"request_id":"r1","command":"update_config","args":{}}"#,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert!(calls.lock().unwrap().is_empty());
    }

    /// 判据：`request_id` 原样回带；非法 id（空/超 64/含符号）400 且不执行。
    /// 可证伪：把 `request_id_ok` 的长度上界删掉 ⇒ 超长那条转红；把字符集放宽到
    ///   `is_alphanumeric()`（Unicode 语义）⇒ `a<b` 那条仍红但 `é` 形态漏判；把「不合法也回带」
    ///   写进失败支 ⇒ 第二条断言（响应体没有 request_id 键）转红。
    #[tokio::test]
    async fn request_id_is_echoed_and_validated() {
        let (state, code, calls) = state_with_recorder().await;
        let cookie = login_cookie(&state, &code).await;
        let csrf = csrf_of(&state, &cookie).await;
        let resp = post_command_raw(
            &state,
            Some(&cookie),
            Some(&csrf),
            r#"{"request_id":"a<b","command":"get_config","args":{}}"#.to_string(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert!(calls.lock().unwrap().is_empty());
        let leaked = body_of(resp).await;
        assert!(!leaked.contains("a<b"), "未通过形状校验的远端串不得回带");
        // 空串 / 超 64 / 含空格与非 ASCII：三档都 400（会话数上限 3，故复用同一份凭证）。
        for id in ["", &"x".repeat(Limits::MAX_REQUEST_ID + 1), "a b", "é"] {
            let payload = format!(r#"{{"request_id":"{id}","command":"get_config","args":{{}}}}"#);
            let resp = post_command_raw(&state, Some(&cookie), Some(&csrf), payload).await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "非法 id 必须 400");
        }
        assert!(calls.lock().unwrap().is_empty(), "非法 id 一支都不准执行");
        let body = post_command_body_as(
            &state,
            &code,
            r#"{"request_id":"ok-7","command":"get_config","args":{}}"#,
        )
        .await;
        assert_eq!(body["request_id"], "ok-7");
        assert_eq!(body["ok"], true);
    }

    /// 组装一条 `DELETE /api/v1/session`：门要求 Origin + 指纹头两枚（`DELETE` 免
    /// `Content-Type`，判据见 `write_ok`），Cookie 与 CSRF 各自可缺——§7 给本端点定的
    /// 三档出口（401 / 403 / 204）要分开构造。
    fn delete_session(cookie: &str, csrf: Option<&str>) -> Request<Body> {
        let mut r = req(SESSION_PATH, "DELETE", "192.168.1.42", Body::empty());
        {
            let h = r.headers_mut();
            h.insert(header::ORIGIN, "http://192.168.1.10:17890".parse().unwrap());
            h.insert(REQUEST_HEADER, REQUEST_HEADER_VALUE.parse().unwrap());
            h.insert(header::COOKIE, cookie.parse().unwrap());
            if let Some(csrf) = csrf {
                h.insert(CSRF_HEADER, csrf.parse().unwrap());
            }
        }
        r
    }

    /// 判据：退出登录撤销会话（后续命令 401）并清 Cookie；缺配对头不得撤销。
    /// 依据：§7 给本端点定「会话+CSRF」双判 —— 401（无会话/过期）、403（缺配对）、
    ///   204（双判通过）三档出口各要独立断言，少一档对应那一判就无机械防线；
    ///   「会话未被撤销」用随后一条**配对齐全**的命令仍 200 来判——没有这一腿，
    ///   403 支与「撤销后拒绝」塌成同一档，红了也分不清撤销与否。
    /// 可证伪（三档各钉一判，注入实测）：删 `if !paired { deny(FORBIDDEN) }` ⇒ 缺头档**首条即红**
    ///   （落 204；断言 panic 中止后其后的「200 未撤销」断言不再执行，「连带」只是机制推演）；
    ///   删 `if !live { deny(UNAUTHORIZED) }`
    ///   ⇒ 陌生 token 档转红（401 变 403，两判次序在此显式钉住）；删 `revoke` ⇒ 末条
    ///   断言转红（退出后命令仍 200）；删除值写成非零 `Max-Age` ⇒ Cookie 断言转红。
    #[tokio::test]
    async fn logout_revokes_the_session() {
        let (state, code) = state_with_code().await;
        let cookie = login_cookie(&state, &code).await;
        let csrf = csrf_of(&state, &cookie).await;
        let body = serde_json::json!({"request_id":"r1","command":"get_config","args":{}});
        assert_eq!(
            post_command(&state, Some(&cookie), Some(&csrf), &body)
                .await
                .status(),
            StatusCode::OK,
            "登录后命令必须先能跑通，否则后面的 401 是假绿"
        );

        // 活 Cookie、缺 CSRF 头 ⇒ 403，且会话必须原样保留。
        let unsigned = router(state.clone())
            .oneshot(delete_session(&cookie, None))
            .await
            .unwrap();
        assert_eq!(unsigned.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            post_command(&state, Some(&cookie), Some(&csrf), &body)
                .await
                .status(),
            StatusCode::OK,
            "被 403 挡下的退出不得撤销会话"
        );
        // CSRF 值不配对与缺席同档（`verify` 的比对腿在这里显式生效）。
        let mismatched = router(state.clone())
            .oneshot(delete_session(&cookie, Some("not-this-session-csrf")))
            .await
            .unwrap();
        assert_eq!(mismatched.status(), StatusCode::FORBIDDEN);
        // 判序钉死：`live` 在 `paired` 之前——陌生 token 即便带着真 CSRF 也落 401，✗ 不得 403。
        let bogus = format!("{SESSION_COOKIE}=not-a-minted-token");
        let unknown = router(state.clone())
            .oneshot(delete_session(&bogus, Some(&csrf)))
            .await
            .unwrap();
        assert_eq!(unknown.status(), StatusCode::UNAUTHORIZED);

        // 双判齐全 ⇒ 204 + 删除 Cookie。
        let out = router(state.clone())
            .oneshot(delete_session(&cookie, Some(&csrf)))
            .await
            .unwrap();
        assert_eq!(out.status(), StatusCode::NO_CONTENT);
        let cleared = out.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .to_string();
        assert!(
            cleared.contains(&format!("{SESSION_COOKIE}=;")) && cleared.contains("Max-Age=0"),
            "退出必须回空值 + Max-Age=0: {cleared}"
        );

        let after = post_command(&state, Some(&cookie), Some(&csrf), &body).await;
        assert_eq!(after.status(), StatusCode::UNAUTHORIZED);
    }

    /// 判据：重置访问码必须与撤销全部会话同一动作完成——轮换后旧 Cookie 打命令端点 401、
    ///   旧码登录不进、新码可重新登录并恢复 200，三档缺一即「撤销」这一维无机械防线。
    /// 依据：重置的动机 = 踢掉已连着的设备；只换码不撤会话，旧 Cookie 在 TTL 内仍能控制
    ///   本机，重置退化成只影响新登录的弱操作。成对语义的唯一实现点在
    ///   `AuthManager::set_access_code`（`runtime.rs::Supervisor::set_access_code`
    ///   只出锁克隆句柄，✗ 不得再补一份撤销）。
    /// ✓ 断言一律用自定义消息。
    /// ✗ 不得把真码插进 panic 文本或快照字符串（失败输出也是日志面）。
    /// 可证伪（注入实测）：删 `AuthManager::set_access_code` 里的 `revoke_all()` 调用
    ///   ⇒ 本用例旧 Cookie 那一档转红（200 而非 401）。
    #[tokio::test]
    async fn reset_access_code_revokes_live_sessions() {
        let (state, old_code) = state_with_code().await;
        let cookie = login_cookie(&state, &old_code).await;
        let csrf = csrf_of(&state, &cookie).await;
        let body = serde_json::json!({"request_id":"r1","command":"get_config","args":{}});
        assert_eq!(
            post_command(&state, Some(&cookie), Some(&csrf), &body)
                .await
                .status(),
            StatusCode::OK,
            "登录后命令必须先跑通，否则后面的 401 是假绿"
        );
        let new_code = lock_unpoisoned(&state.auth).rotate_access_code();
        assert!(!new_code.is_empty(), "测试进程的随机源必须发得出新码");
        // ✓ 用带自定义消息的 `assert!` 而非 `assert_ne!`：后者失败时会把两侧值打进 panic
        //   输出，真码就随测试日志外流（上面一条判据的落点就在这里）。
        assert!(new_code != old_code, "轮换必须换发不同的码");
        // 旧 Cookie 立即失效：会话随换码一起撤销。
        assert_eq!(
            post_command(&state, Some(&cookie), Some(&csrf), &body)
                .await
                .status(),
            StatusCode::UNAUTHORIZED,
            "重置后旧 Cookie 不得再跑命令"
        );
        // 旧码不再能登录（口令腿已被新码替换）。
        assert_eq!(
            post_session(&state, &old_code).await.status(),
            StatusCode::UNAUTHORIZED,
            "重置后旧码不得再换到新会话"
        );
        // 新码重新登录并跑通命令——重置对合法设备是「重登一次」，不是永久拒门外。
        let fresh_cookie = login_cookie(&state, &new_code).await;
        let fresh_csrf = csrf_of(&state, &fresh_cookie).await;
        assert_eq!(
            post_command(&state, Some(&fresh_cookie), Some(&fresh_csrf), &body)
                .await
                .status(),
            StatusCode::OK,
            "新码登录后命令必须恢复 200"
        );
    }

    /// 判据：带活 Cookie 的 bootstrap 额外给 `csrf_token` 与 `capabilities`，`authenticated` 为真。
    /// 依据：§7 的 bootstrap 行「已认证额外返回 csrf_token 与 capabilities」——这两枚缺席时
    ///   页面发不出任何写请求（拿不到 CSRF 头值），接错只在真机上表现为「按钮全 403」。
    /// 可证伪：把 `bootstrap` 里的 `csrf_for` 换成恒 `None` ⇒ 第一条转红（实测连带 8 条，
    ///   `csrf_of` 夹具取的正是这一枚）；把 `capabilities` 写成空表 ⇒ 第三条转红；写成无条件给
    ///   ⇒ `bootstrap_leaks_nothing_before_login` 转红。
    #[tokio::test]
    async fn bootstrap_hands_the_csrf_to_a_returning_session() {
        let (state, code) = state_with_code().await;
        let cookie = login_cookie(&state, &code).await;
        let mut r = req(BOOTSTRAP_PATH, "GET", "192.168.1.42", Body::empty());
        r.headers_mut()
            .insert(header::COOKIE, cookie.parse().unwrap());
        let resp = router(state).oneshot(r).await.unwrap();
        let v: serde_json::Value = serde_json::from_str(&body_of(resp).await).unwrap();
        assert_eq!(v["authenticated"], true);
        assert!(!v["csrf_token"].as_str().unwrap().is_empty());
        let caps = v["capabilities"].as_array().expect("已认证必须带命令清单");
        assert_eq!(caps.len(), dispatch::ALLOWED_COMMANDS.len());
        // 清单取自白名单常量本身（不是端点里另抄的一份），首项接错即红。
        assert_eq!(caps[0].as_str(), Some(dispatch::ALLOWED_COMMANDS[0]));
    }

    /// 判据：登录载荷形状不合法一律 400 + 不设 Cookie，且**不烧**每来源的失败预算。
    /// 依据：§5 的「每来源 IP 60 秒 5 次」是给爆破的，不是给拼错字段名的客户端的；形状判定
    ///   在 `LoginRequest` 的 `deny_unknown_fields` 上，不进 `try_login`。
    /// 可证伪：去掉 `deny_unknown_fields` ⇒ 第一条转红（多余键被忽略后落 401）；把反序列化失败
    ///   也转交 `try_login` ⇒ 第六条畸形载荷之后那条正常登录转红（429 而非 200）。
    #[tokio::test]
    async fn malformed_login_bodies_are_not_billed_as_failures() {
        let (state, code) = state_with_code().await;
        let shapes = [
            format!(r#"{{"code":"{code}","admin":true}}"#),
            r#"{"passcode":"x"}"#.to_string(),
            r#"not json"#.to_string(),
            r#"{"code":123}"#.to_string(),
            r#"[]"#.to_string(),
            r#"null"#.to_string(),
        ];
        for payload in shapes {
            let mut r = req(
                SESSION_PATH,
                "POST",
                "192.168.1.42",
                Body::from(payload.clone()),
            );
            sign_write(&mut r);
            let resp = router(state.clone()).oneshot(r).await.unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::BAD_REQUEST,
                "{payload} 的归属不对"
            );
            assert_eq!(
                resp.headers().get_all(header::SET_COOKIE).iter().count(),
                0,
                "形状不合法的载荷一律不发 Cookie"
            );
        }
        assert_eq!(
            post_session(&state, &code).await.status(),
            StatusCode::OK,
            "六条畸形载荷一条都不准记进失败预算（预算上限是 5 次）"
        );
    }

    /// 判据：超过 `Limits::MAX_BODY` 的体落 413，且一次都不落到执行器。
    /// 依据：限额在 `router` 的 `DefaultBodyLimit` 上登记，生效点在**端点读体那一瞬**
    ///   （`Bytes` 抽取器按它包装 body），不读体的分发永远碰不到它——判据见 `body_rejection`。
    /// 可证伪：把 `DefaultBodyLimit::max(Limits::MAX_BODY)` 换成 `::disable()` ⇒ 本条转红
    ///   （体被读尽后落到 CSRF 那一档，回的是 403）；把读体失败与反序列化失败合并成同一档
    ///   （都回 400）⇒ 状态码断言转红。
    #[tokio::test]
    async fn overlong_command_body_is_rejected() {
        let (state, code, calls) = state_with_recorder().await;
        let cookie = login_cookie(&state, &code).await;
        let pad = "x".repeat(Limits::MAX_BODY);
        let payload =
            format!(r#"{{"request_id":"r1","command":"get_config","args":{{"pad":"{pad}"}}}}"#);
        assert!(payload.len() > Limits::MAX_BODY, "用例本身要真的超限");
        let resp = post_command_raw(&state, Some(&cookie), None, payload).await;
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert!(calls.lock().unwrap().is_empty(), "超限的体不得进执行器");
    }

    /// 判据：读通道在途额度满 ⇒ 429 `busy` 且一次都不落到执行器；额度归还后同一条命令恢复 200。
    /// 依据：§5「普通命令在途 ≤ 8」落在 `run_admitted` 的读支——`try_acquire_owned` 不给排队
    ///   （读命令可重试，排队等于把上界变成「8 + 无界等待」）。
    /// 可证伪：删掉读支的 `try_acquire_owned`（直呼 `dispatch::execute`）⇒ 第一条转红（200）；
    ///   把该支的错误码换成 `unauthorized` ⇒ 第二条转红（401 ≠ 429）。
    #[tokio::test]
    async fn read_channel_overload_answers_429() {
        let (state, code, calls) = state_with_recorder().await;
        let cookie = login_cookie(&state, &code).await;
        let csrf = csrf_of(&state, &cookie).await;
        let mut held = Vec::new();
        for _ in 0..Limits::MAX_INFLIGHT_READS {
            held.push(
                state
                    .admission
                    .read
                    .clone()
                    .acquire_owned()
                    .await
                    .expect("读额度必须拿得到（测试侧持有）"),
            );
        }
        let resp = post_command_raw(&state, Some(&cookie), Some(&csrf), read_payload("r1")).await;
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        let v: serde_json::Value = serde_json::from_str(&body_of(resp).await).unwrap();
        assert_eq!(v["error"]["code"], "busy");
        assert!(
            calls.lock().unwrap().is_empty(),
            "被限额挡下的命令不得落到执行器"
        );
        drop(held);
        let resp = post_command_raw(&state, Some(&cookie), Some(&csrf), read_payload("r2")).await;
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "额度归还后同一条命令必须能跑"
        );
        assert_eq!(*calls.lock().unwrap(), vec!["get_config".to_string()]);
    }

    /// 判据：写通道两道额度各管一档——串行令牌被占时命令**不动**（但仍占一个排队名额），
    ///   排队名额占满时立刻 429 `queue-full`；令牌归还后排队那条按序跑完。
    /// 依据：§5「写命令队列 64 项，单 worker 顺序执行；满时 429」。串行由恒 1 枚的
    ///   `write_lane` 表达，等价于单 worker 而不起需要关停序列的后台任务（判据见 `Admission`）。
    /// 可证伪：删掉 `write_lane` 的获取 ⇒ 第三条转红（令牌被占时命令照样执行）；删掉
    ///   `write_queue` 的获取 ⇒ 第四条转红（排不上队的请求变成一直等，测试挂在那里）。
    #[tokio::test]
    async fn write_channel_serializes_and_caps_the_queue() {
        let (state, code, calls) = state_with_recorder().await;
        let cookie = login_cookie(&state, &code).await;
        let csrf = csrf_of(&state, &cookie).await;
        let lane = state
            .admission
            .write_lane
            .clone()
            .acquire_owned()
            .await
            .expect("串行令牌必须拿得到（测试侧持有）");
        let app = router(state.clone());
        let queued = {
            let cookie = cookie.clone();
            let csrf = csrf.clone();
            tokio::spawn(async move {
                app.oneshot(command_request(&cookie, &csrf, &write_payload("w1")))
                    .await
                    .unwrap()
            })
        };
        for _ in 0..64 {
            if state.admission.write_queue.available_permits() == Limits::MAX_WRITE_QUEUE - 1 {
                break;
            }
            yield_now().await;
        }
        assert_eq!(
            state.admission.write_queue.available_permits(),
            Limits::MAX_WRITE_QUEUE - 1,
            "写命令没占到排队名额（用例根本没跑到等串行令牌那一步）"
        );
        assert!(calls.lock().unwrap().is_empty(), "串行令牌被占时不得执行");

        let mut remaining = Vec::new();
        while let Ok(permit) = state.admission.write_queue.clone().try_acquire_owned() {
            remaining.push(permit);
        }
        assert_eq!(remaining.len(), Limits::MAX_WRITE_QUEUE - 1);
        let resp = post_command_raw(&state, Some(&cookie), Some(&csrf), write_payload("w2")).await;
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        let v: serde_json::Value = serde_json::from_str(&body_of(resp).await).unwrap();
        assert_eq!(v["error"]["code"], "queue-full");

        drop(remaining);
        drop(lane);
        let resp = queued.await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            *calls.lock().unwrap(),
            vec!["set_default_device".to_string()],
            "令牌释放后排队那条必须恰好执行一次"
        );
    }

    /// 判据：命令在「等额度 + 执行」整段上挂 §5 的 30 秒期限，超时回 504 `timeout`。
    /// 依据：`start_paused` 让虚拟时钟可快进，「慢」由测试侧占住串行令牌造出来 ⇒
    ///   ✗ 不必给执行器加睡眠分支（为测试改 `dispatch::Executor` 会污染生产形态）。
    /// ✗ 期限不得只套在执行腿：请求在队列里躺满期限后再去动本机，回给页面的「已完成」就是
    ///   谎言（§7 的「状态待刷新」同口径）。
    /// 可证伪：删掉 `command` 里的 `tokio::time::timeout` 包裹 ⇒ 「等不到响应」那一步先红；
    ///   把包裹挪到只盖 `dispatch::execute` ⇒ 同样红（执行腿根本没开始，状态落不成 504）。
    #[tokio::test(start_paused = true)]
    async fn queued_write_hits_the_command_deadline() {
        let (state, code, calls) = state_with_recorder().await;
        let cookie = login_cookie(&state, &code).await;
        let csrf = csrf_of(&state, &cookie).await;
        let lane = state
            .admission
            .write_lane
            .clone()
            .acquire_owned()
            .await
            .expect("串行令牌必须拿得到（测试侧持有）");
        let app = router(state.clone());
        let handle = {
            let cookie = cookie.clone();
            let csrf = csrf.clone();
            tokio::spawn(async move {
                app.oneshot(command_request(&cookie, &csrf, &write_payload("w1")))
                    .await
                    .unwrap()
            })
        };
        for _ in 0..64 {
            if state.admission.write_queue.available_permits() == Limits::MAX_WRITE_QUEUE - 1 {
                break;
            }
            yield_now().await;
        }
        // ✓ 快进前必须确认请求已经挂在令牌上：定时器是在第一次 poll 时才登记的，
        //   没跑到那一步就 `advance`，期限根本不触发，本条会退化成「等不到响应」的假红。
        assert_eq!(
            state.admission.write_queue.available_permits(),
            Limits::MAX_WRITE_QUEUE - 1,
            "写命令还没占到排队名额（用例没跑到等串行令牌那一步）"
        );
        tokio::time::advance(Duration::from_millis(Limits::COMMAND_TIMEOUT_MS + 1)).await;
        let resp = tokio::time::timeout(Duration::from_secs(30), handle)
            .await
            .expect("期限到点必须给出响应，✗ 不得让请求悬着")
            .unwrap();
        assert_eq!(resp.status(), StatusCode::GATEWAY_TIMEOUT);
        let v: serde_json::Value = serde_json::from_str(&body_of(resp).await).unwrap();
        assert_eq!(v["error"]["code"], "timeout");
        assert_eq!(v["request_id"], "w1");
        assert!(
            calls.lock().unwrap().is_empty(),
            "超时支不得留下已执行的记录"
        );
        // 令牌随被丢弃的 future 归还：额度不得被一次超时的请求永久吃掉。
        assert_eq!(
            state.admission.write_queue.available_permits(),
            Limits::MAX_WRITE_QUEUE
        );
        drop(lane);
    }

    /// 判据：合流窗口内四条 `get_devices_fresh` 只起**一条**执行，四条响应全部 200 且
    ///   共享同一结果；执行结束槽即释放，下一条请求重新落到执行器（在途槽 ≠ 缓存）。
    /// 依据：`run_fresh` 的首询登记 lead、后询挂终值槽；闸门的令牌在 lead 执行体归还后
    ///   回到闸门 ⇒ 窗口外的请求走新航班。
    /// 可证伪：删掉读支的 `run_fresh` 分岔 ⇒ 第二条断言转红（执行 4 条）且末条转红；
    ///   把 `FreshGuard` 的清槽改成「不清（缓存形态）」⇒ 末条转红（窗口后不再执行）。
    #[tokio::test]
    async fn one_inflight_fresh_run_is_shared_by_the_window() {
        let (state, code, calls, gate) = state_with_gated().await;
        let cookie = login_cookie(&state, &code).await;
        let csrf = csrf_of(&state, &cookie).await;
        let app = router(state.clone());
        let mut handles = Vec::new();
        for i in 0..4 {
            let (app, cookie, csrf) = (app.clone(), cookie.clone(), csrf.clone());
            handles.push(tokio::spawn(async move {
                app.oneshot(command_request(
                    &cookie,
                    &csrf,
                    &fresh_payload(&format!("f{i}")),
                ))
                .await
                .unwrap()
            }));
        }
        wait_fresh_window(&state, &calls, 4).await;
        assert!(
            lock_unpoisoned(&state.admission.fresh_slot).is_some(),
            "四条请求必须都挂进同一个航班（槽未登记 = 没进窗）"
        );
        assert_eq!(
            calls.lock().unwrap().len(),
            1,
            "四条在途请求必须只起一条真实执行"
        );
        gate.add_permits(1);
        for handle in handles {
            let resp = tokio::time::timeout(Duration::from_secs(30), handle)
                .await
                .expect("lead 放行后等待者不得悬着")
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
        }
        assert_eq!(
            *calls.lock().unwrap(),
            vec!["get_devices_fresh".to_string()],
            "四条响应共享同一次执行，✗ 不得各打一次链路"
        );
        assert!(
            lock_unpoisoned(&state.admission.fresh_slot).is_none(),
            "执行结束槽必须释放"
        );
        let resp =
            post_command_raw(&state, Some(&cookie), Some(&csrf), fresh_payload("after")).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            calls.lock().unwrap().len(),
            2,
            "合流窗口结束后下一条必须重新执行（证明不是在途缓存）"
        );
    }

    /// 判据：lead 执行**失败**时失败结果同样被共享——等待者拿同一条 503 `shutting-down`，
    ///   ✗ 不得在首枚失败后各自再打一次链路（那正是本条要根除的形态）。
    /// 依据：闸门 `close()` 把停在闸口的 lead 折成失败，失败值经 `SetOnce` 分发给挂槽者。
    /// 可证伪（注入形态具名）：摘掉**登记腿**——后到者不再合流、各自走执行通道 ⇒ 三条响应
    ///   仍是 503（各撞闭闸），但「执行记录 = 1 条」转红（1 变 3）。⚠ 只摘**等待腿**（后到者
    ///   当场回 busy，不再共享 lead 的终值）不会让计数转红，那一档由状态码断言与
    ///   `abandoned_lead_hands_waiters_shared_busy` 兜。计数断言才是本条的承重判据，
    ///   ✗ 不得只留状态码断言冒充可证伪。
    #[tokio::test]
    async fn a_failed_fresh_run_is_shared_not_retried() {
        let (state, code, calls, gate) = state_with_gated().await;
        let cookie = login_cookie(&state, &code).await;
        let csrf = csrf_of(&state, &cookie).await;
        let app = router(state.clone());
        let mut handles = Vec::new();
        for i in 0..3 {
            let (app, cookie, csrf) = (app.clone(), cookie.clone(), csrf.clone());
            handles.push(tokio::spawn(async move {
                app.oneshot(command_request(
                    &cookie,
                    &csrf,
                    &fresh_payload(&format!("g{i}")),
                ))
                .await
                .unwrap()
            }));
        }
        wait_fresh_window(&state, &calls, 3).await;
        assert!(lock_unpoisoned(&state.admission.fresh_slot).is_some());
        gate.close();
        for handle in handles {
            let resp = tokio::time::timeout(Duration::from_secs(30), handle)
                .await
                .expect("lead 失败后等待者必须拿到共享终值")
                .unwrap();
            assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
            let v: serde_json::Value = serde_json::from_str(&body_of(resp).await).unwrap();
            assert_eq!(v["error"]["code"], "shutting-down");
        }
        assert_eq!(
            calls.lock().unwrap().len(),
            1,
            "失败同样只打一次链路，等待者✗不得各自重试"
        );
        assert!(lock_unpoisoned(&state.admission.fresh_slot).is_none());
    }

    /// 判据：lead 被 30 秒期限丢弃后，合流槽必须已释放且读额度回齐——一次超时
    ///   ✗ 不得永久毒化那一枚槽（毒槽 = 后续所有请求挂死，比不做合流更糟）。
    /// 依据：tokio 丢弃被 `timeout` 到点的 future 时同步运行 `FreshGuard::drop`；
    ///   `start_paused` 让期限可快进（口径同 `queued_write_hits_the_command_deadline`）。
    /// 可证伪：摘掉 `FreshGuard`（lead 只靠函数体末尾手动清槽）⇒ 「槽已释放」与
    ///   「下一条重新执行」双双转红（丢弃支不会再跑函数体）。
    #[tokio::test(start_paused = true)]
    async fn lead_timeout_releases_the_fresh_slot() {
        let (state, code, calls, gate) = state_with_gated().await;
        let cookie = login_cookie(&state, &code).await;
        let csrf = csrf_of(&state, &cookie).await;
        let app = router(state.clone());
        let handle = {
            let (app, cookie, csrf) = (app.clone(), cookie.clone(), csrf.clone());
            tokio::spawn(async move {
                app.oneshot(command_request(&cookie, &csrf, &fresh_payload("t1")))
                    .await
                    .unwrap()
            })
        };
        wait_fresh_window(&state, &calls, 1).await;
        assert!(
            lock_unpoisoned(&state.admission.fresh_slot).is_some(),
            "lead 必须已登记航班"
        );
        tokio::time::advance(Duration::from_millis(Limits::COMMAND_TIMEOUT_MS + 1)).await;
        let resp = tokio::time::timeout(Duration::from_secs(30), handle)
            .await
            .expect("期限到点必须给出响应")
            .unwrap();
        assert_eq!(resp.status(), StatusCode::GATEWAY_TIMEOUT);
        let v: serde_json::Value = serde_json::from_str(&body_of(resp).await).unwrap();
        assert_eq!(v["error"]["code"], "timeout");
        assert!(
            lock_unpoisoned(&state.admission.fresh_slot).is_none(),
            "被期限丢弃的 lead 必须经 Drop 释放槽"
        );
        assert_eq!(
            state.admission.read.available_permits(),
            Limits::MAX_INFLIGHT_READS
        );
        gate.add_permits(1);
        let resp = post_command_raw(&state, Some(&cookie), Some(&csrf), fresh_payload("t2")).await;
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "一次超时不得毒化后续的合流槽"
        );
        assert_eq!(calls.lock().unwrap().len(), 2);
    }

    /// 判据：lead 的 future 被**撤销**（连接层丢弃/关停）时，等待者共享到 429 `busy`
    ///   （可重试档），✗ 不得各自再打链路，也不得悬到各自期限。
    /// 依据：`JoinHandle::abort` 让 lead  future 在下次调度被 Drop ⇒ `FreshGuard::drop`
    ///   补写终值并清槽；等待者的 `wait()` 就此被唤醒。
    /// 可证伪：把 `FreshGuard::drop` 的补写删掉 ⇒ 两条等待断言先在 30 秒兜底线转红；
    ///   删掉合流 ⇒ 「执行记录 = 1 条」转红（撤销 lead 后两条各自成 lead 打闸口）。
    #[tokio::test]
    async fn abandoned_lead_hands_waiters_shared_busy() {
        let (state, code, calls, _gate) = state_with_gated().await;
        let cookie = login_cookie(&state, &code).await;
        let csrf = csrf_of(&state, &cookie).await;
        let app = router(state.clone());
        let mut handles = Vec::new();
        for i in 0..3 {
            let (app, cookie, csrf) = (app.clone(), cookie.clone(), csrf.clone());
            handles.push(tokio::spawn(async move {
                app.oneshot(command_request(
                    &cookie,
                    &csrf,
                    &fresh_payload(&format!("c{i}")),
                ))
                .await
                .unwrap()
            }));
        }
        wait_fresh_window(&state, &calls, 3).await;
        assert_eq!(calls.lock().unwrap().len(), 1, "同窗只允许一条执行在跑");
        let lead = handles.remove(0);
        lead.abort();
        let err = lead.await.expect_err("被撤销的 lead 必须以取消收尾");
        assert!(err.is_cancelled(), "撤销完成后守卫的 Drop 已运行");
        assert!(lock_unpoisoned(&state.admission.fresh_slot).is_none());
        for handle in handles {
            let resp = tokio::time::timeout(Duration::from_secs(30), handle)
                .await
                .expect("lead 被撤销后等待者必须拿到共享终值")
                .unwrap();
            assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
            let v: serde_json::Value = serde_json::from_str(&body_of(resp).await).unwrap();
            assert_eq!(v["error"]["code"], "busy");
        }
        assert_eq!(
            calls.lock().unwrap().len(),
            1,
            "等待者不得因 lead 被撤销而各自重打链路"
        );
    }

    /// 判据：`ERROR_CODES` 的每一枚都有明确的状态码归属，且期望表与码表**同项同序同长度**。
    /// 依据：§7 的归属表是「码 → 状态」的唯一口径；新增码若漏登记，它会落进 `lan_status` 的
    ///   兜底支（500）而这里没有期望行 ⇒ 长度与顺序断言先红，✗ 不会出现「悄悄全绿」。
    /// 可证伪：把 `lan_status` 的 `"not-found"` 一行并进兜底 ⇒ 该码转红；把期望表里
    ///   `queue-full` 写成 403 ⇒ 该码转红。
    #[test]
    fn lan_status_maps_every_contract_code() {
        let expected = [
            ("unauthorized", StatusCode::UNAUTHORIZED),
            ("forbidden", StatusCode::FORBIDDEN),
            ("command-blocked", StatusCode::FORBIDDEN),
            ("bad-argument", StatusCode::BAD_REQUEST),
            ("save-failed", StatusCode::INTERNAL_SERVER_ERROR),
            ("target-gone", StatusCode::FORBIDDEN),
            ("not-found", StatusCode::NOT_FOUND),
            ("port-in-use", StatusCode::SERVICE_UNAVAILABLE),
            ("interface-gone", StatusCode::SERVICE_UNAVAILABLE),
            ("interface-enum-failed", StatusCode::SERVICE_UNAVAILABLE),
            ("listener-ended", StatusCode::SERVICE_UNAVAILABLE),
            ("actor-gone", StatusCode::SERVICE_UNAVAILABLE),
            ("rate-limited", StatusCode::TOO_MANY_REQUESTS),
            ("busy", StatusCode::TOO_MANY_REQUESTS),
            ("queue-full", StatusCode::TOO_MANY_REQUESTS),
            ("timeout", StatusCode::GATEWAY_TIMEOUT),
            ("shutting-down", StatusCode::SERVICE_UNAVAILABLE),
            ("unsupported", StatusCode::INTERNAL_SERVER_ERROR),
        ];
        assert_eq!(
            expected.len(),
            ERROR_CODES.len(),
            "错误码表与状态归属表必须同长度（新增码要同批加行）"
        );
        for ((code, status), known) in expected.into_iter().zip(ERROR_CODES.iter().copied()) {
            assert_eq!(code, known, "两表同项同序判据：期望 {code} 实际 {known}");
            assert_eq!(
                lan_status(&LanError::new(code)),
                status,
                "码 {code} 的归属不对"
            );
        }
    }

    // ── 事件流端点 ──────────────────────────────────────

    /// 打事件流端点。
    /// 依据：`EventSource` 只能带 Cookie、设不了自定义头（这正是它区别于命令通道的认证形态，
    ///   §7），夹具按同一形态构造，✗ 不得顺手加指纹头——加了就测不到「只靠 Cookie」这一档。
    /// ✓ 对端取 `192.168.1.42`：夹具的绑定网卡是 `192.168.1.10/24`，来源门先于会话腿，
    ///   网段外的对端一律 403，事件流的会话档与额度两判就全都不可达。
    fn events_req(cookie: Option<&str>, uri: &str) -> Request<Body> {
        let mut r = req(uri, "GET", "192.168.1.42", Body::empty());
        if let Some(cookie) = cookie {
            r.headers_mut()
                .insert(header::COOKIE, cookie.parse().unwrap());
        }
        r
    }

    /// 把响应体换成**可逐帧取**的数据流（一个响应只换一次，之后反复从这条流取帧）。
    /// 依据：`into_data_stream(self)` 按值消费 Body（axum-core-0.5.6 `src/body.rs:76`），
    ///   ✗ 不得在取帧函数内部就地换体——第二次换到的是空体，之后的帧一律读不到。
    fn frame_stream(resp: &mut Response) -> BodyDataStream {
        std::mem::replace(resp.body_mut(), Body::empty()).into_data_stream()
    }

    /// 逐帧读事件流（带首轮兜底时限）。
    /// ✓ 长连接必须逐帧取：`body_of` 走 `to_bytes` 读尽整条流，对无限体就是永久等待。
    /// ✓ 时限只把「挂住」变成可报告的失败——本模块的每一帧都在首轮 poll 给出结论，
    ///   ✗ 不得拿它代替时序判定（要等才出现的结果 = 接线有缺陷，不是等得不够久）。
    /// 位置：数据流的来历与 trait 选择见测试头 import 注释。
    async fn frame_of(stream: &mut BodyDataStream) -> Option<String> {
        match tokio::time::timeout(Duration::from_millis(200), stream.next()).await {
            Ok(Some(Ok(bytes))) => {
                Some(String::from_utf8(bytes.to_vec()).expect("SSE 帧必须是 UTF-8"))
            }
            Ok(Some(Err(err))) => panic!("事件流帧必须可读: {err}"),
            Ok(None) => None,
            Err(_) => panic!("帧必须在首轮 poll 给出结论"),
        }
    }

    /// 剥 `data: ` 前缀取帧内 JSON。
    /// 依据：axum 的 `Event` 字段私有、没有 getter（axum-0.8.9 `sse.rs:449`），序列化产物只有
    ///   `event:` / `data:` 行形态；本模块每帧都是一条 `data:`（载荷里的换行已被
    ///   `serde_json` 转义），故剥前缀比正则稳。
    fn sse_json(frame: &str) -> serde_json::Value {
        let raw = frame
            .strip_prefix("data: ")
            .expect("业务帧必须以 `data: ` 起头");
        serde_json::from_str(raw.trim()).expect("帧内必须是合法 JSON")
    }

    /// 判据：事件流走门里的**会话腿**——无 Cookie 落 401，且被挡下的请求不得占走一格名额。
    /// 依据：§7 给 `/api/v1/events` 定「会话」档，与命令通道同表同判（`SESSION_APIS`）；
    ///   `MAX_SSE_TOTAL` 是全服务器共用的稀缺额度，挡在门外却已订阅 = 白占，攒够 16 条就
    ///   把后来者全关在门外。
    /// ✗ 秘密不入 URL：把合法 token 挪进 query 也不算凭证（判据见 `EVENTS_PATH`）。
    /// 可证伪（注入实测）：摘掉 `SESSION_APIS` 里的 `EVENTS_PATH` ⇒ 第一条转红（路径不再
    ///   登记，落 404，且名额断言连带转红）；把门改成本用例「缺 Cookie 也放行」⇒ 状态码变
    ///   200、名额断言转红（空 token 白占一格）。
    #[tokio::test]
    async fn events_endpoint_requires_session() {
        let (state, code) = state_with_code().await;
        let app = router(state.clone());
        let resp = app
            .clone()
            .oneshot(events_req(None, EVENTS_PATH))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "无会话必须 401");
        assert_eq!(
            state.bus.subscriber_count(),
            0,
            "被挡下的请求不得占走 SSE 名额"
        );
        // 同一枚 token 换到 query 上：门只认 Cookie。
        let token = session_cookie(&state)
            .split_once('=')
            .expect("夹具必须是 `名字=token` 形态")
            .1
            .to_string();
        let bypass = app
            .clone()
            .oneshot(events_req(
                None,
                &format!("{EVENTS_PATH}?{SESSION_COOKIE}={token}"),
            ))
            .await
            .unwrap();
        assert_eq!(
            bypass.status(),
            StatusCode::UNAUTHORIZED,
            "token 进 query 不算会话凭证"
        );
        assert_eq!(state.bus.subscriber_count(), 0, "后门档同样不得留行");
        // 正面档：同一枚路径配活会话必须放行并真的订阅上（缺这一腿则「恒 401」也能全绿）。
        let cookie = login_cookie(&state, &code).await;
        let ok = app
            .oneshot(events_req(Some(&cookie), EVENTS_PATH))
            .await
            .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);
        assert_eq!(state.bus.subscriber_count(), 1, "放行的一档必须真订阅上");
    }

    /// 判据：事件流的**来源腿**单独成立——网段外的对端带着合法 Cookie 仍然 403，且被挡下的
    ///   请求不得占走一格名额；同一枚 Cookie 换到网段内必须放行并真的订阅上。
    /// 依据：Cookie 合法把会话腿整条排除掉，403 就只能来自 `network::peer_allowed` 那一判；
    ///   ✗ 不带 Cookie 时来源档与会话档叠在同一支上（门先按来源出 403、否则才落 401），
    ///   这一维的判据就钉不住。对端取 `10.0.0.5`：夹具绑 `192.168.1.10/24`，它与
    ///   `off_subnet_peer_is_rejected` 同源同判，确定落在网段外。
    ///   名额那一判同 `events_endpoint_requires_session`——`Limits::MAX_SSE_TOTAL` 是全服务器
    ///   共用的稀缺额度，挡在门外却已订阅等于白占。
    /// 可证伪（注入实测）：在门里为 `EVENTS_PATH` 开旁路 ⇒ 本条转红（实测状态 403 → 200，
    ///   来源腿不再挡；此时订阅已建立，名额那一判随之不成立）。
    #[tokio::test]
    async fn off_subnet_peer_cannot_open_the_event_stream() {
        let (state, code) = state_with_code().await;
        let cookie = login_cookie(&state, &code).await;
        let mut off_subnet = req(EVENTS_PATH, "GET", "10.0.0.5", Body::empty());
        off_subnet
            .headers_mut()
            .insert(header::COOKIE, cookie.parse().unwrap());
        let resp = router(state.clone()).oneshot(off_subnet).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "网段外必须挡在来源腿");
        assert_eq!(
            state.bus.subscriber_count(),
            0,
            "被来源挡下的请求不得留订阅行"
        );
        // 正向钉：缺这一腿则「事件流恒 403」也能全绿。
        let passed = router(state.clone())
            .oneshot(events_req(Some(&cookie), EVENTS_PATH))
            .await
            .unwrap();
        assert_eq!(passed.status(), StatusCode::OK, "同网段同样必须放行");
        assert_eq!(state.bus.subscriber_count(), 1, "放行的一档必须真订阅上");
    }

    /// 判据：事件流响应带齐 SSE 契约头与三个公共头，一枚都不能少。
    /// 依据：`cache-control: no-cache` 与 `content-type: text/event-stream` 由 `Sse::into_response`
    ///   给出（axum-0.8.9 `sse.rs:97-98`），`x-accel-buffering: no` 是本仓自己补的（反代缓冲会把
    ///   长连接攒成一批）；三枚公共头是 `sse_build` 走公共头出口的证据——不走出口时这里先红。
    /// 可证伪：把 `sse_build` 里的 `apply_common_headers` 删掉 ⇒ 后三条断言转红；
    ///   删掉 `x-accel-buffering` 那一行 ⇒ 第三条转红。
    #[tokio::test]
    async fn events_stream_response_carries_the_stream_headers() {
        let (state, code) = state_with_code().await;
        let cookie = login_cookie(&state, &code).await;
        let resp = router(state)
            .oneshot(events_req(Some(&cookie), EVENTS_PATH))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let headers = resp.headers();
        assert_eq!(headers[header::CONTENT_TYPE], "text/event-stream");
        assert_eq!(headers[header::CACHE_CONTROL], "no-cache");
        assert_eq!(headers["x-accel-buffering"], "no");
        assert!(headers.contains_key(header::CONTENT_SECURITY_POLICY));
        assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        assert_eq!(headers[header::REFERRER_POLICY], "no-referrer");
    }

    /// 判据：帧序为 hello → 数据帧，封套是 §9 的四键同序形状，且帧内不得出现会话 token。
    /// 依据：hello 由流自己合成（不占序号，`sequence` 取订阅时的基线），事件号从 1 起；
    ///   「代际」封套字段与 `AppState::generation` 同源，客户端靠它判断是否换了服务周期。
    /// 可证伪（注入实测）：把流的帧序改成「先 `rx.poll_recv` 再补 hello」⇒ 首帧断言转红；
    ///   把 `EventEnvelope` 的字段声明序打乱 ⇒ 线格式键序断言转红；给封套多挂一枚键 ⇒ 键集
    ///   断言转红；把 token 塞进载荷 ⇒ 末条转红。
    #[tokio::test]
    async fn events_stream_delivers_hello_then_bus_events() {
        let (state, code) = state_with_code().await;
        let cookie = login_cookie(&state, &code).await;
        let token = cookie
            .split_once('=')
            .expect("夹具必须是 `名字=token` 形态")
            .1
            .to_string();
        let mut resp = router(state.clone())
            .oneshot(events_req(Some(&cookie), EVENTS_PATH))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let mut frames = frame_stream(&mut resp);
        let hello = sse_json(&frame_of(&mut frames).await.expect("首帧必须到"));
        assert_eq!(hello["name"], "hello");
        assert_eq!(hello["generation"], 1, "封套代际必须取总线代际");
        assert_eq!(hello["sequence"], 0, "hello 不占序号");
        assert!(hello["payload"].is_null(), "hello 是控制帧，不带载荷");
        state.bus.publish(
            "volume-changed",
            serde_json::json!({"id": "Default", "percent": 40}),
        );
        let frame = frame_of(&mut frames).await.expect("总线事件必须成帧");
        let data = sse_json(&frame);
        let mut keys: Vec<&str> = data
            .as_object()
            .expect("封套必须是对象")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            ["generation", "name", "payload", "sequence"],
            "封套的键集必须恰是 §9 的四枚，不多一枚（多一枚 = 少一道过滤）"
        );
        // ✓ 键序只能从**帧原文**上判：`serde_json::Value` 的对象是按键名排序的映射，
        //   解析一次就把声明序洗掉了（实测解析后为 generation/name/payload/sequence）。
        let positions: Vec<usize> = ["generation", "sequence", "name", "payload"]
            .iter()
            .map(|key| {
                frame
                    .find(&format!("\"{key}\""))
                    .expect("§9 的键必须出现在帧里")
            })
            .collect();
        let mut ascending = positions.clone();
        ascending.sort_unstable();
        assert_eq!(
            positions, ascending,
            "线格式里的键序必须与 §9 的声明序逐字一致"
        );
        assert_eq!(data["name"], "volume-changed");
        assert_eq!(data["sequence"], 1, "第一条事件号从 1 起");
        assert_eq!(data["payload"]["percent"], 40);
        assert!(!frame.contains(&token), "帧内不得出现会话 token");
    }

    /// 判据：退出登录必须**当场**关掉已建立的事件流并归还名额（§7「撤销本会话、关闭 SSE」）。
    /// 依据：`session_logout` 在 `revoke` 之后调 `bus.close_session`——只靠「下一轮 poll 复核
    ///   会话」也能收尾，但那一轮要等 15 秒心跳唤醒，且订阅行会一直占着额度。
    /// 可证伪：删掉 `session_logout` 里的 `close_session` ⇒ 名额断言转红（流结束那一腿仍绿，
    ///   两条分工不同：一条管「当场归还额度」，一条管「客户端看得见连接结束」）。
    #[tokio::test]
    async fn logout_closes_the_live_event_stream() {
        let (state, code) = state_with_code().await;
        let cookie = login_cookie(&state, &code).await;
        let mut resp = router(state.clone())
            .oneshot(events_req(Some(&cookie), EVENTS_PATH))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let mut frames = frame_stream(&mut resp);
        assert_eq!(
            sse_json(&frame_of(&mut frames).await.expect("首帧必须到"))["name"],
            "hello"
        );
        assert_eq!(state.bus.subscriber_count(), 1, "订阅必须已建立");
        let csrf = csrf_of(&state, &cookie).await;
        let out = router(state.clone())
            .oneshot(delete_session(&cookie, Some(&csrf)))
            .await
            .unwrap();
        assert_eq!(out.status(), StatusCode::NO_CONTENT);
        assert_eq!(state.bus.subscriber_count(), 0, "退出必须当场归还 SSE 名额");
        assert!(frame_of(&mut frames).await.is_none(), "已建立的流必须结束");
    }

    /// 判据：同一会话的第二条连接顶掉第一条（§5「每会话 1 条」），总额度不被自己吃掉。
    /// 依据：`EventBus::subscribe` 的替换腿；若端点每来一条就新增一行，第二档会占走两格。
    /// 可证伪：把 `subscribe` 改成「同 token 再来一律 `Err`」⇒ 第二档状态码转红（429）；
    ///   改成「直接插行不摘旧行」⇒ 名额断言转红。
    #[tokio::test]
    async fn second_connection_from_one_session_ends_the_first() {
        let (state, code) = state_with_code().await;
        let cookie = login_cookie(&state, &code).await;
        let mut first = router(state.clone())
            .oneshot(events_req(Some(&cookie), EVENTS_PATH))
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        let mut second = router(state.clone())
            .oneshot(events_req(Some(&cookie), EVENTS_PATH))
            .await
            .unwrap();
        assert_eq!(second.status(), StatusCode::OK);
        assert_eq!(state.bus.subscriber_count(), 1, "同一会话不得占两格总额度");
        // 旧流的结束走替换腿：旧行 `closed` 置位后首轮 poll 即 `Ready(None)`。
        let mut first_frames = frame_stream(&mut first);
        let mut second_frames = frame_stream(&mut second);
        assert!(frame_of(&mut first_frames).await.is_none(), "旧流必须结束");
        assert_eq!(
            sse_json(&frame_of(&mut second_frames).await.expect("新流首帧必须到"))["name"],
            "hello"
        );
    }

    /// 判据：总额度满时新会话拿 429 + 空体，且满额不影响本会话重连（§5 两档限额的归属）。
    /// 依据：`Limits::MAX_SSE_TOTAL` = 16；429 走 `deny`，与命令通道的 `queue-full` 同一出口，
    ///   所以公共头齐全是这一档的硬要求（浏览器会渲染它）。
    /// 可证伪（注入实测）：删 `subscribe` 的额度判定 ⇒ 429 断言转红（多出第 17 条连接）；
    ///   把判定改成「不分 token，满即拒」⇒ 本会话重连那一档转红（落 429）。
    #[tokio::test]
    async fn events_stream_respects_the_total_cap() {
        let (state, code) = state_with_code().await;
        let cookie = login_cookie(&state, &code).await;
        let mut first = router(state.clone())
            .oneshot(events_req(Some(&cookie), EVENTS_PATH))
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        // 其余名额用别的会话 token 占满（`subscribe` 的键是 token，值任意即可占位）。
        for i in 0..(Limits::MAX_SSE_TOTAL - 1) {
            state
                .bus
                .subscribe(&format!("filler-session-{i}"))
                .expect("夹具必须占得住名额");
        }
        assert_eq!(state.bus.subscriber_count(), Limits::MAX_SSE_TOTAL);
        let other = login_cookie(&state, &code).await;
        let rejected = router(state.clone())
            .oneshot(events_req(Some(&other), EVENTS_PATH))
            .await
            .unwrap();
        assert_eq!(
            rejected.status(),
            StatusCode::TOO_MANY_REQUESTS,
            "满额下的新会话必须被拒"
        );
        assert_eq!(
            state.bus.subscriber_count(),
            Limits::MAX_SSE_TOTAL,
            "被拒的一档不得留行"
        );
        // 重连是「换掉自己那一格」，不占新额度 ⇒ 满额下仍放行。
        let again = router(state.clone())
            .oneshot(events_req(Some(&cookie), EVENTS_PATH))
            .await
            .unwrap();
        assert_eq!(again.status(), StatusCode::OK, "本会话重连不得被额度挡掉");
        assert_eq!(state.bus.subscriber_count(), Limits::MAX_SSE_TOTAL);
        let mut first_frames = frame_stream(&mut first);
        assert!(
            frame_of(&mut first_frames).await.is_none(),
            "重连后旧流不得继续占线"
        );
    }

    /// 判据：总线已关停时新订阅落 **503**（§7「503 关停或队列不可用」档），与满额的 429 不同档。
    /// 依据：关停是本代际的服务级前提不满足（客户端要等新代际），满额只是限额（退避即可再试）
    ///   ——两档动作不同，折成一档就是让客户端按错误的原因重试。
    /// 可证伪：把 `SubReject::Closed` 一支的状态码改回 `TOO_MANY_REQUESTS` ⇒ 本条转红；
    ///   把 `subscribe` 的关停支折成 `Full` ⇒ 本条同样转红（类型层就分不出两档）。
    /// ⚠ 本条只钉「关停后的新订阅被拒」，在途长连接的收尾归 `runtime` 的关停链用例。
    #[tokio::test]
    async fn events_stream_answers_service_unavailable_when_bus_closed() {
        let (state, code) = state_with_code().await;
        let cookie = login_cookie(&state, &code).await;
        let live = router(state.clone())
            .oneshot(events_req(Some(&cookie), EVENTS_PATH))
            .await
            .unwrap();
        assert_eq!(live.status(), StatusCode::OK, "关停前必须订阅得上");
        assert_eq!(state.bus.subscriber_count(), 1, "夹具必须真占了一格");
        state.bus.shutdown();
        assert_eq!(
            state.bus.subscriber_count(),
            0,
            "关停必须当场把名额还回去（不等心跳）"
        );
        let resp = router(state.clone())
            .oneshot(events_req(Some(&cookie), EVENTS_PATH))
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "已关停的总线不得回 429（那是在告诉客户端「少开一条连接」）"
        );
        assert_eq!(
            state.bus.subscriber_count(),
            0,
            "被拒的一档不得在已关停的表里留行"
        );
        assert!(resp.headers().contains_key(header::CONTENT_SECURITY_POLICY));
    }
}
