//! 局域网服务的生命周期层：绑定选定网卡、代际换代、优雅关停、周期复核。
//!
//! 依赖：`config::{with_config, with_config_mut}`（意图落盘）、`process::{append_log,
//!       append_verbose_log, is_exiting}`、`state::lock_unpoisoned`、
//!       `lan_control::{auth, code_store, dispatch, events, model, network, server}`、`tauri`、`tokio`
//! 提供：`AppSink` / `Supervisor` / `spawn_loop`
//!
//! ✓ 本文件是 LAN 模块唯一「起 TCP、结束服务、提交意图」的地方：`server` 只组装路由、
//!   `events` 只搬内存队列，网络与磁盘动作都从这里出发（装配层只做投递）。
//! ✓ 锁区内只做纯内存搬运：绑定、枚举、await 一律在锁外（AGENTS 纪律 1）。
//! ✗ 访问码 / 会话 token / CSRF 一律不落日志：本文件的日志只写端口、代际、错误码与事由。

use std::net::{IpAddr, SocketAddr};
#[cfg(test)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tauri::async_runtime::JoinHandle;
use tauri::{AppHandle, Emitter};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot, Notify};

use crate::config;
use crate::lan_control::auth::{AuthLimits, AuthManager, MonotonicClock};
use crate::lan_control::code_store::{self, Stored};
use crate::lan_control::dispatch::Executor;
use crate::lan_control::events::{EventBus, EventBusSlot, CONFIG_EVENT};
use crate::lan_control::model::{
    LanControlOptions, LanError, LanInterface, LanPhase, LanStatus, Limits,
};
use crate::lan_control::network;
use crate::lan_control::server::{self, Admission, AppState};
use crate::process::{append_log, append_verbose_log, is_exiting};
use crate::state::lock_unpoisoned;

/// 本机设置页订阅的状态事件名。
/// 依据：协议 §9 的转发清单**不含**本事件——它是给本机界面的，不给远端页面（远端要状态
///   就走 `bootstrap`）；载荷是整份 `LanStatus`，无秘密字段。
/// 位置：事件名只在此处出现（`config-changed` 同样取自 `events::CONFIG_EVENT`，✗ 不得再抄字面量）。
pub const STATUS_EVENT: &str = "lan-control-status-changed";

// ── 副作用出口 ──────────────────────────────────────────

/// 界面广播与意图落盘的出口。
/// ✓ 生产臂收 `AppHandle`、测试臂只记录：
/// ✗ 不得在单测里构造真 `AppHandle`——本仓没有
///   AppHandle 的测试缝（`tauri` 的 `test` feature 未启用），为测试启用它等于改生产编译图。
/// 依据：与 `dispatch::Executor::{Live, Recording}` 同形——要断言的是「副作用落在哪、按什么
///   次序落」，而不是「有没有真界面」。
/// 位置：本枚举是 LAN 层唯一的 `emit` / 配置写入点，✗ 启停两侧不得各自调 `app.emit`。
#[derive(Clone)]
pub enum AppSink {
    /// 生产臂的构造点在 `lan_control::install`（唯一持有 `AppHandle` 的地方）。
    Live(AppHandle),
    /// 测试臂：`events` 记广播与落盘意图，`exec` 是转交给命令执行器的另一份记录。
    #[cfg(test)]
    Recording {
        events: Arc<Mutex<Vec<String>>>,
        exec: Arc<Mutex<Vec<String>>>,
    },
}

#[cfg(test)]
impl AppSink {
    /// 测试构造点：返回（出口, 广播记录）成对，断言直接读后者（口径同 `Executor::recording`）。
    pub fn recording() -> (Self, Arc<Mutex<Vec<String>>>) {
        let events: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        (
            Self::Recording {
                events: Arc::clone(&events),
                exec: Arc::new(Mutex::new(Vec::new())),
            },
            events,
        )
    }
}

impl AppSink {
    /// 判据：广播只在锁外、且退出开始后一律不再投（AGENTS 纪律 15）。
    /// 依据：`emit` 在调用线程上同步跑监听器（纪律 5），本层的调用线程是常驻运行时的任务线程；
    ///   退出途中再投一次会把主线程泵叫回来处理已经没人接的事件。
    /// ✓ 失败静默的归类是「无状态后果」：广播丢了，界面靠下一次 `status()` 读值自愈。
    fn emit(&self, name: &str, payload: &impl serde::Serialize) {
        match self {
            AppSink::Live(app) => {
                if is_exiting() {
                    return;
                }
                let _ = app.emit(name, payload);
            }
            #[cfg(test)]
            AppSink::Recording { events, .. } => {
                lock_unpoisoned(events).push(format!("emit:{name}"));
            }
        }
    }

    /// 判据：状态广播的载荷 = 整份 `LanStatus`（界面按字段渲染）。
    /// 位置：`STATUS_EVENT` 的唯一投递点。
    fn emit_status(&self, status: &LanStatus) {
        self.emit(STATUS_EVENT, status);
    }

    /// 判据：意图落盘 + `config-changed` 广播固定成对，且只在**动作完成之后**调用
    ///   （顺序判据见 `Inner::start` 与 `Inner::apply_now`）。
    /// ✓ 写锁与读锁不得嵌套：`with_config_mut` 内部已做归一化与落盘投递，同一枚不可重入的
    ///   std 锁再取一次即自死锁，所以快照在写锁返回之后另取一趟。
    /// 位置：`lan_control_enabled` / `lan_control_port` / `lan_control_interface` 三字段在
    ///   LAN 模块的唯一写入点。
    fn commit_intent(&self, opts: &LanControlOptions) {
        match self {
            AppSink::Live(app) => {
                config::with_config_mut(|c| {
                    c.lan_control_enabled = opts.enabled;
                    c.lan_control_port = opts.port;
                    c.lan_control_interface = opts.interface_id.clone();
                });
                let snapshot = config::with_config(|c| c.clone());
                self.emit(CONFIG_EVENT, &snapshot);
                // ✓ 运行中现开局域网控制时，在写锁释放之后拉起音乐后台线程（幂等，不碰任务栏 UI）。
                // 依据：开机时若任务栏音乐与局域网控制都关着，`main.rs` 不会启动 SMTC 线程，
                //   后续在设置页现开局域网控制也不会经过 `apply_from_config` ⇒ 漏拉起等于手机页
                //   底部音乐条永久显示空态。✗ 不得挪进 `with_config_mut` 闭包内（内部再读配置锁即自死锁）。
                #[cfg(target_os = "windows")]
                if opts.enabled {
                    crate::taskbar_widget::ensure_music_worker(app);
                }
            }
            #[cfg(test)]
            AppSink::Recording { events, .. } => {
                // ✓ 记录臂要复刻生产这一对的**两枚**副作用与次序（落盘 → `config-changed`）：
                //   只记落盘就等于把「先落盘再广播」这条次序判据从用例里摘掉，用例看不见广播腿。
                lock_unpoisoned(events).push(if opts.enabled {
                    "commit:enabled".to_string()
                } else {
                    "commit:disabled".to_string()
                });
                lock_unpoisoned(events).push(format!("emit:{CONFIG_EVENT}"));
            }
        }
    }

    /// 判据：`AppState` 的执行器只能由本出口派生——同一个出口对象决定「落到本机」还是
    ///   「只记录」，✗ 不得在装配点各造一枚执行器（那会让测试注入的出口管不住命令腿）。
    fn executor(&self) -> Executor {
        match self {
            AppSink::Live(app) => Executor::Live { app: app.clone() },
            #[cfg(test)]
            AppSink::Recording { exec, .. } => Executor::Recording(Arc::clone(exec)),
        }
    }
}

// ── 动作与内部状态 ──────────────────────────────────────

/// 一次启停请求的投递形态。
/// ✓ 每个请求各带一枚回执通道：串行消费者推进完才回话，
/// ✗ 不得新增「不等回执」的臂——
///   那样绑定失败就没人知道，界面会停在 `Starting`。
/// 依据：`Shutdown` 与 `Apply { enabled: false }` 是两个语义（前者是进程终局、不改写意图位，
///   后者是用户的关闭动作、要落 `enabled=false`），故必须由变体区分（AGENTS 纪律 11）。
/// 位置：两臂的构造点都在本文件（`request` 与 `post_shutdown`），✗ 不得从模块外构造动作。
enum Action {
    Apply {
        opts: LanControlOptions,
        reply: oneshot::Sender<LanStatus>,
    },
    Shutdown {
        reply: oneshot::Sender<LanStatus>,
    },
}

/// 当前服务代际的可观察状态 + 收尾把手。
/// ✓ 本结构的锁区只做字段搬运与「把句柄取走」，await 一律发生在锁外（纪律 1）。
/// ✗ 不得把 `JoinHandle` 留在锁里 await：持锁跨 await 会让 `status()` 在关停的整段窗口里卡住。
struct Runtime {
    /// 已提交的意图（与配置落盘的值同源，见 `AppSink::commit_intent`）。
    desired: LanControlOptions,
    phase: LanPhase,
    error: Option<LanError>,
    /// 界面可见地址，口径 = `ip:port`（不带 scheme）。
    address: Option<String>,
    generation: u64,
    /// 本代际的总线；停服即取走，`None` ⇒ `client_count` 恒 0。
    bus: Option<Arc<EventBus>>,
    /// 本代际的认证器；界面命令读它取访问码，关停序列读它记撤销数。
    auth: Option<Arc<Mutex<AuthManager>>>,
    bound: Option<LanInterface>,
    stop: Option<Arc<Notify>>,
    serve: Option<JoinHandle<()>>,
    /// ✓ 消费任务自身的句柄必须留存
    /// （✗ 不得即弃）：actor 终止时 tick 腿与回执同灭，
    ///   「状态位谎报运行中」只剩读路径看得见。
    /// 位置：判定口径在 `Runtime::actor_needs_flagging`，落账在 `Inner::peek` 的改判支。
    /// ⚠ 生产里本句柄只有 actor panic 才会完成：`run` 的两条正常收尾腿（`Shutdown` 臂 / 通道
    ///   断开）之后相位都已在终态，而通道断开还要等 `mod.rs` 的进程级
    ///   `static SUPERVISOR`（`OnceLock`）析构 ⇒ 改判支是异常兜底，✗ 不得当成常规收尾路径接活。
    actor: Option<JoinHandle<()>>,
}

impl Runtime {
    /// 判据：初值取自 `LanStatus::stopped`，✗ 不得手抄一遍字段初值（两处必改一半）。
    fn initial(desired: LanControlOptions) -> Self {
        let LanStatus {
            desired,
            phase,
            generation,
            address,
            error,
            ..
        } = LanStatus::stopped(desired);
        Self {
            desired,
            phase,
            generation,
            address,
            error,
            bus: None,
            auth: None,
            bound: None,
            stop: None,
            serve: None,
            actor: None,
        }
    }

    /// 判据：界面可见的六项都从本函数出，✗ 不得在两处各拼一份 `LanStatus`。
    /// ⚠ `client_count` 留空由调用方在锁外补（订阅表锁不得与本结构的锁嵌套）。
    fn snapshot(&self) -> LanStatus {
        LanStatus {
            desired: self.desired.clone(),
            phase: self.phase,
            generation: self.generation,
            address: self.address.clone(),
            error: self.error.clone(),
            client_count: 0,
        }
    }

    /// 判据：读路径改判只在「消费任务句柄已完成」**且**「相位仍自述非终态」时成立。
    /// 依据：正常收尾（`Shutdown` 臂 / 通道断开）之后句柄同样完成，那时相位已在
    ///   `Stopped` / `Failed` ⇒ 不看相位就是把「已停」谎报成「异常失败」；
    ///   不看相位还会自调成环——`peek` 改判走 `fail` → `publish`，而 `publish` 尾部又调
    ///   `peek`，只有相位能挡住第二圈；
    ///   `is_finished` 不阻塞、不取本仓其它锁，锁内判它仍是纯内存（纪律 1）。
    /// 位置：「actor 已终止」的判定只在此处；改判支见 `Inner::peek`，落账点见 `Inner::fail`。
    fn actor_needs_flagging(&self) -> bool {
        !matches!(self.phase, LanPhase::Stopped | LanPhase::Failed)
            && self
                .actor
                .as_ref()
                .is_some_and(|handle| handle.inner().is_finished())
    }
}

/// 一次关停要取走的把手（取件与等待分离的产物，判据见 `Inner::stop_current`）。
struct Taken {
    notify: Option<Arc<Notify>>,
    serve: Option<JoinHandle<()>>,
    auth: Option<Arc<Mutex<AuthManager>>>,
    bus: Option<Arc<EventBus>>,
}

// ── Supervisor ──────────────────────────────────────────

/// 生命周期 actor：`Mutex<Runtime>` 供即时读，`mpsc` 单消费者供串行写。
/// ✓ 全部启停推进只发生在消费任务里：绑定 / 关停 / 复核三条腿共用同一个「当前在跑的那一代」
///   视图，两处各写一份就会让晚到的启动结果把已停的服务复活。
/// 依据：`Limits::ACTOR_QUEUE` 是队列上界，请求侧另有 `Limits::COMMAND_TIMEOUT_MS` 兜底，
///   所以排队不会静默丢动作。
/// ✗ 不得用 `Mutex<Option<Action>>` 之类的「单槽 + 现查」替代通道：那会把并发请求折成
///   后写覆盖前写，前一个调用者的回执永远等不到。
/// 位置：本结构是 LAN 服务的所有者（`app.manage` 进去的那一枚）。
pub struct Supervisor {
    inner: Arc<Inner>,
    tx: mpsc::Sender<Action>,
}

/// 落账前窗口的「到站 / 放行」闸门（只在测试编译图里存在）。
/// ✓ 一枚闸门只服务一次起服：`parked` 单向置真、不回落到 false。要在同一枚上二次起服，
///   第二轮的等待腿会在消费任务还没走到停放点时就读到上一轮的到站位（假到站），
///   窗口根本没演成 ⇒ 要演第二次窗口就再装一枚（换枚即重置到站位与放行许可）。
/// 位置：装闸门在 `Inner::park_before_publish`，停放点在 `Inner::start` 的注入支，
///   等待与放行在 `Harness::{wait_parked, release_parked}`。
#[cfg(test)]
struct ParkGate {
    /// 消费任务已到停放点（写方只有停放点一处，读方是用例的等待腿）
    parked: AtomicBool,
    /// 用例的放行信号：`notify_one` 存许可 ⇒ 「先放行后等待」也不会把通知整个丢掉
    release: Notify,
}

/// actor 的共享本体（消费任务与各 `Supervisor` 克隆共持）。
struct Inner {
    sink: AppSink,
    slot: Arc<EventBusSlot>,
    runtime: Mutex<Runtime>,
    /// ✓ 测试缝的两半同出一枚字段：置真即「绑这一枚回环地址」**并且**「放行回环对端」。
    /// 依据：`AppState::allow_loopback` 生产必须为 false，而生产绑定永远取 `network` 选出的
    ///   私网地址——两半合成一枚字段后，「只开一半」的构造点在类型上就不存在。
    /// ✗ 不得拆成 `bind_override` + `allow_loopback` 两个可调项：半个开关等于给生产开了
    ///   回环入口（判据见 `network::peer_allowed`）。
    #[cfg(test)]
    loopback: Option<IpAddr>,
    /// ✓ 只为准钉「关闭排队期间的晚到启动结果」而存在（判据见
    ///   `late_start_result_cannot_resurrect_a_stopped_generation`）。
    #[cfg(test)]
    start_delay: Option<Duration>,
    /// ✓ 注入档 = 磁盘形态本身（`Stored` 的两档）或「说不清」，外层 `None` = 不注入、走真读盘腿；
    ///   `Some(Some(stored))` = 注入一枚确定的磁盘形态，`Some(None)` = 注入「对账读盘说不清」这一档
    ///   （模拟非 `NotFound` 的 IO 失败 / `JoinError`，判据见 `reconcile_stored_code`）。
    /// 依据：起服务时「记住的码有没有交给认证器」「无码档有没有摘掉门禁」「读不出来会不会误降档」
    ///   只能在这里注入才能被用例看见（判据见 `stored_code`）；档位口径是 `Stored` 外加一枚「说不清」，
    ///   注入别的形状就是开第二个对外口径。
    /// ✓ 装进锁里而不是取常量：用例要在起服落账之前改写它，才演得出「命令层已落盘、随后的内存
    ///   腿够不到认证器」这一时序（判据见
    ///   `access_code_change_during_startup_lands_on_new_generation`）。
    #[cfg(test)]
    stored_code: Mutex<Option<Option<Stored>>>,
    /// ✓ 只为准钉「第一趟读盘之后、认证器句柄落账之前」这段窗口：装一枚闸门即让消费任务停在
    ///   落账前（停放点见 `Inner::start` 的注入支），用例等到「到站」才动手、动完再放行。
    /// ✗ 不得与 `start_delay` 合并成一枚：两枚各钉一次缺陷，共用会让
    ///   `late_start_result_cannot_resurrect_a_stopped_generation` 的停放点漂移。
    /// ✗ 不得退回「置一段时长、用例睡满再断言」：固定睡眠在满载机器上判的是注入没生效，
    ///   而不是产品行为（到站实测轮数见 `PARK_WAIT_MS`）。
    /// 位置：等待与放行的唯一入口在 `Harness::{wait_parked, release_parked}`，
    ///   一枚闸门只服务一次起服（见 `ParkGate`）。
    #[cfg(test)]
    publish_park: Mutex<Option<Arc<ParkGate>>>,
    /// ✓ 注入档 = 复核腿要比对的整张网卡表；外层 `None` = 不注入、走真枚举腿。
    /// 依据：`network::enumerate` 的返回值取决于跑测试的机器有几块网卡，按真表断言就成了
    ///   环境依赖（取向同 `recheck_stops_the_service_when_the_bound_row_disappears` 喂现成表）；
    ///   而 tick 的行为用例要走的正是「取数 → 判定」这条整腿，✗ 不得让用例只直调
    ///   `judge_recheck`——那对「tick 漏接复核腿」完全失明。
    #[cfg(test)]
    recheck_rows: Mutex<Option<Vec<LanInterface>>>,
}

impl Supervisor {
    /// 建 actor 并挂上消费任务（生产装配入口）。
    /// ✓ 返回 `Arc<Self>`：消费任务与界面命令各持一份克隆。
    /// 依据：`desired` 由调用方从配置快照给出（`LanControlOptions::from_config`），本层不读
    ///   `CONFIG`——✗ 不得在构造路径里取配置锁（锁序判据见 `state.rs`）。
    pub fn new(sink: AppSink, slot: Arc<EventBusSlot>, desired: LanControlOptions) -> Arc<Self> {
        // `build` 的三枚注入参数只在测试编译图里存在，故两支按各自的签名调用同一函数。
        #[cfg(test)]
        {
            Self::build(sink, slot, desired, None, None, None)
        }
        #[cfg(not(test))]
        {
            Self::build(sink, slot, desired)
        }
    }

    /// 测试构造点：一次给出「绑回环 + 放行回环」这一对（判据见 `Inner::loopback`）。
    #[cfg(test)]
    pub fn for_tests(
        sink: AppSink,
        slot: Arc<EventBusSlot>,
        desired: LanControlOptions,
        loopback: IpAddr,
        start_delay: Option<Duration>,
    ) -> Arc<Self> {
        Self::build(sink, slot, desired, Some(loopback), start_delay, None)
    }

    /// 测试构造点：在回环注入之上再注入「记住的访问码」两档（判据见 `Inner::stored_code`）。
    #[cfg(test)]
    pub fn for_tests_with_code(
        sink: AppSink,
        slot: Arc<EventBusSlot>,
        desired: LanControlOptions,
        loopback: IpAddr,
        start_delay: Option<Duration>,
        stored_code: Option<Stored>,
    ) -> Arc<Self> {
        Self::build(
            sink,
            slot,
            desired,
            Some(loopback),
            start_delay,
            stored_code,
        )
    }

    /// 判据：构造点共用本函数，✗ 不得各写一份初始化（漏挂消费任务就是漏挂周期复核）。
    fn build(
        sink: AppSink,
        slot: Arc<EventBusSlot>,
        desired: LanControlOptions,
        #[cfg(test)] loopback: Option<IpAddr>,
        #[cfg(test)] start_delay: Option<Duration>,
        #[cfg(test)] stored_code: Option<Stored>,
    ) -> Arc<Self> {
        let (tx, rx) = mpsc::channel(Limits::ACTOR_QUEUE);
        let inner = Arc::new(Inner {
            sink,
            slot,
            runtime: Mutex::new(Runtime::initial(desired)),
            #[cfg(test)]
            loopback,
            #[cfg(test)]
            start_delay,
            #[cfg(test)]
            stored_code: Mutex::new(stored_code.map(Some)),
            #[cfg(test)]
            publish_park: Mutex::new(None),
            #[cfg(test)]
            recheck_rows: Mutex::new(None),
        });
        // ✓ 消费任务只持 `Arc<Inner>`，不持 `Sender`：最后一个 `Supervisor` 析构即通道关闭，
        //   任务随之收尾（判据见 `run` 的 `None` 臂）。
        let actor = spawn_loop(run(inner.clone(), rx));
        lock_unpoisoned(&inner.runtime).actor = Some(actor);
        Arc::new(Supervisor { inner, tx })
    }

    /// 判据：把意图交给消费任务并等回执——本函数自己不动网络，两次 `apply` 无论怎么并发，
    ///   推进次序都是入队次序。
    /// ✓ 失败启动也是 `Ok`：失败信息在 `LanStatus.{phase, error}` 里，界面按 phase 分流；
    ///   `Err` 只留给「请求本身没被处理」这一档（通道已关 / 超时）。
    /// 位置：`LanControlOptions` 进入本层的唯一入口。
    pub async fn apply(&self, opts: LanControlOptions) -> Result<LanStatus, LanError> {
        self.request(|reply| Action::Apply { opts, reply }).await
    }

    /// 判据：关停走同一条通道、排到最后，✗ 不得在调用线程上直接 `bus.shutdown()`——
    ///   那会绕过还在排队的启动动作（晚到的启动结果就会复活已停的服务）。
    /// ✓ 本函数只等**本层**的收尾（≤2 秒优雅 + abort），不等界面广播；调用方在退出路径上
    ///   要的是「端口已经放开」这个事实。
    /// 位置：需要「端口已经放开」这一事实的调用方等本函数；只投递不等待的退出腿走
    ///   非阻塞投递（同一队列，两种收尾强度）。
    /// ⚠ 生产编译图里本函数暂无调用点：退出腿取的是投递不等待那一档，等结果的调用点出现前
    ///   先留位，✗ 不得靠删方法消警告。
    #[allow(dead_code)]
    pub async fn shutdown(&self) -> LanStatus {
        match self.request(|reply| Action::Shutdown { reply }).await {
            // 通道已关（消费任务已收尾）或超时：直接回报当前状态——关停路径上的调用方没有
            // 处理错误的能力，且此刻的状态就是真值。
            Ok(status) => status,
            Err(_) => self.status(),
        }
    }

    /// 判据：即时读，✗ 不等消费任务——设置页每次刷新都要能拿到状态，绑定排队时也要回话。
    /// ✓ 锁内只克隆字段（`peek` 的改判支另取一趟写，判据见该处），`EventBus` 的订阅表锁在出锁之后才摸（纪律 1 + 锁序，见 `state.rs`）。
    /// 依据：`client_count` 取 SSE 占用名额数而不是会话数——一格订阅确实占着 §5 的名额，
    ///   而一条会话可以暂时没有流（口径见 `events::EventBus::subscriber_count`）。
    pub fn status(&self) -> LanStatus {
        self.inner.peek()
    }

    /// 判据：访问码的读取与重置必须经本层的这两枚方法，✗ 不得把 `Runtime::auth` 的句柄
    ///   放宽成对外 API（`Supervisor::auth` 那枚测试面不是生产出口）。
    /// ✓ 锁序同 `Inner::peek`：`LAN_RUNTIME` 临界区里只克隆句柄，出临界区才摸 `LAN_AUTH`
    ///   （成对持有即新边，判据见 `state.rs` 第二节「`LAN_RUNTIME` → 其余 LAN 锁 = 不存在」）。
    /// ✓ 两档口径：① 未起服务（拿不到认证器句柄）与 ② 已起服务但内存无码（无码档，或随机源
    ///   不可用的兜底腿）一律回 `None`，③ 有码回 `Some`。未装配没有 `Supervisor`，那一档由命令层自持。
    /// 依据：①② 对用户的动作一致（无码可上屏 ⇒ 空串 = 不需要访问码，判据见 `code_store` 文件头），
    ///   ✗ 不得为区分两档再引一枚枚举（第三档没有独立处置），也不得把档位另开一枚对外读数。
    /// ⚠ 下游交接：命令层把 `None` 投成空串（`get_lan_control_access_code`），设置页读到
    ///   空串必须按「无访问码」渲染，✗ 不得渲染成「码是空的」。
    /// 位置：`AuthManager::access_code` 在生产编译图的唯一消费点。
    pub fn access_code(&self) -> Option<String> {
        let auth = self.inner.auth_handle()?;
        let code = lock_unpoisoned(&auth).access_code();
        (!code.is_empty()).then_some(code)
    }

    /// 判据：换码 = 装码 + 撤销全部会话 + 摘掉本代际订阅行，三步在同一动作内完成；
    ///   前两步的唯一实现点是 `AuthManager::set_access_code`，✗ 不得在本层再写一枚 `revoke_all`——
    ///   同一判据两处各写必改一半。
    /// 依据：换码的动机是踢掉已连着的设备；只换码不撤会话，旧 Cookie 在 TTL 内仍可控制本机；
    ///   撤了会话却不摘订阅行，空闲长连接要等到下一次心跳（`SSE_KEEPALIVE_MS`）才发现会话已死，
    ///   这段时间里状态里的 `client_count` 与「已换码」的读值互相矛盾。
    /// ✓ 入参是 `String` 而非 `Option<String>`：`None` 档 = 「内存自己发一枚不落盘的码」，会绕过
    ///   「文件先落、内存后改」的顺序（判据见 `commands.rs::reset_lan_control_access_code`）；
    ///   发码与落盘都在命令层完成，本层只负责把已经落盘的码装进认证器。
    /// ✓ 拿不到认证器句柄（未起服 / 已停服 / **起服进行中**）时本函数无事可做且**不算失败**：
    ///   文件此刻就是生效态，下次起服务由 `read_stored_code` 装配（同 `set_open` 的未起服档取向）。
    /// 依据：进行中那一档的句柄要等 `Inner::start` 落账那一趟锁才对外可见，窗口里的写盘由落账后的
    ///   `Inner::reconcile_stored_code` 补装——✗ 本腿不得自旋等句柄出现（同步命令腿里等 = 纪律 6
    ///   禁的阻塞，且起服失败时它会一直等下去）。
    /// ✓ 锁序仍走「取一枚、出临界区、再取下一枚」：摸 `LAN_AUTH` 的守卫随赋值语句释放，
    ///   `close_all` 里取 `LAN_EVENT_TABLE` 时不再持有前两把锁（`state.rs` 白名单第二节）。
    /// 位置：装码动作本身在 `Inner::install_stored`（与起服对账腿同一实现点），
    ///   `rotate_access_code` 是本函数的测试薄壳。
    pub fn set_access_code(&self, next: String) {
        let Some(auth) = self.inner.auth_handle() else {
            return;
        };
        self.inner.install_stored(&auth, Stored::Custom(next));
    }

    /// 判据：切入无码档 = 转交 `AuthManager::set_open`，本层只摸认证器，不碰会话与订阅行。
    /// ✓ 不摘订阅行：无码档是把门禁**放宽**，没有「秘密已变更」需要撤销；反方向（装回口令）走
    ///   `set_access_code`，那一腿必撤会话——两档不对称是刻意的，判据在 `AuthManager::set_open` 头上。
    /// ✓ 拿不到认证器句柄（未起服务 / 已停服 / **起服进行中**）时本函数无事可做且**不算失败**：
    ///   文件此刻就是生效态，下次起服务由 `read_stored_code` 把这档装配进认证器，窗口内的写盘
    ///   则由落账后的 `Inner::reconcile_stored_code` 补装（取向同 `set_access_code`）。
    /// 位置：本层唯一切无码档的出口；装配本身在 `Inner::install_stored`，
    ///   对外读数仍一律现算自文件（判据见 `code_store` 文件头）。
    pub fn set_open(&self) {
        if let Some(auth) = self.inner.auth_handle() {
            self.inner.install_stored(&auth, Stored::Open);
        }
    }

    /// 判据：测试薄壳 = 现取一枚码再交 `set_access_code`，与本层的写腿同形。
    /// ✓ 发码前先确认句柄在：生产侧命令层是「先判运行态、再发码、再落盘」（判据见
    ///   `commands.rs::reset_lan_control_access_code`），薄壳跳过这一步就会在停服态凭空发一枚
    ///   不落盘的码，与它要模拟的那条腿不同形。
    /// ✓ 只给测试用：生产侧的码必须由命令层显式发码、落盘成功后才交进来，本方法没有能调它的
    ///   生产点；`#[cfg(test)]` 把这条顺序变成编译期约束，✗ 不用 `#[allow(dead_code)]`
    ///   留一条无人调用的生产腿。
    #[cfg(test)]
    pub fn rotate_access_code(&self) -> Option<String> {
        self.inner.auth_handle()?;
        let fresh = crate::lan_control::auth::new_access_code()?;
        self.set_access_code(fresh.clone());
        Some(fresh)
    }

    /// 判据：开机恢复 = 投一次 `apply` 并**不等回执**——装配腿跑在主线程的 `setup` 里，
    ///   绑定要先枚举网卡（无超时的 Win32 调用），等它就是纪律 6 禁的那类同步重活。
    /// ✓ 结果只落一行标准级日志，
    /// ✗ 不得在这里补一次状态广播：`apply` 的成功与失败两支
    ///   各自已经广播过（唯一出口 `Inner::publish`），再发一次就是同一事实两条流。
    /// 位置：本层第三条任务投递腿（前两条是消费任务与监听任务，同一接缝 `spawn_loop`）。
    pub fn post_restore(self: &Arc<Self>, opts: LanControlOptions) {
        let sup = Arc::clone(self);
        spawn_loop(async move {
            match sup.apply(opts).await {
                Ok(st) => append_log(&format!(
                    "[lan] 开机恢复: {:?} 代际 {}",
                    st.phase, st.generation
                )),
                // 请求本身没被处理（通道已关 / 超时）：界面读 `status()` 自愈，✗ 不重试
                Err(err) => append_log(&format!("[lan] 开机恢复未完成: {}", err.code)),
            }
        });
    }

    /// 判据：退出腿的投递用 `try_send`——✗ 不得 `send().await`（退出路径不阻塞），
    ///   也✗ 不得另起一枚任务去 await `shutdown`：进程可能在任务被排上之前就退出，
    ///   而消费任务此刻正等在 `select!` 上，通道里的动作在下一次轮询必然执行。
    /// ✓ 投递失败只记一行：满 = 前面还压着动作（退出会连它们一起丢），关 = 消费任务已收尾
    ///   （服务已停），两档都不需要重试，也没有能上报的上游。
    /// 位置：`run` 的 `Shutdown` 臂 + `reply` 落空的处置见该处注释（回执丢弃属无状态后果）。
    pub fn post_shutdown(&self) {
        let (reply, _gone) = oneshot::channel();
        if let Err(err) = self.tx.try_send(Action::Shutdown { reply }) {
            append_log(&format!(
                "[lan] 退出关停投递未完成: {}",
                // 依据：`tokio::sync::mpsc::error::TrySendError` 只提供 `into_inner`
                //   （tokio-1.53.1 `src/sync/mpsc/error.rs:38-46`），没有 `is_closed` 一类谓词
                //   ⇒ 两档只能按变体判，✗ 不得用「非满即关」的 else 兜（新增变体会被静默归错档）。
                match err {
                    mpsc::error::TrySendError::Closed(_) => "通道已关",
                    mpsc::error::TrySendError::Full(_) => "队列已满",
                }
            ));
        }
    }

    /// 测试可见面：本代际的认证器句柄（关停前先取走，之后状态位已清空）。
    /// ⚠ 只有测试读它：生产侧的访问码走 `Supervisor::{access_code, rotate_access_code}`，
    ///   ✗ 不得把它当对外 API 用。
    #[cfg(test)]
    pub fn auth(&self) -> Option<Arc<Mutex<AuthManager>>> {
        self.inner.auth_handle()
    }

    /// 判据：投递 + 等回执的唯一实现点（三条动作腿共用同一档超时与失败归一）。
    /// ⚠ 超时档取 `busy` 而不是 `timeout`：`timeout` 在协议 §7 说的是**命令**在期限内没跑完
    ///   （归 504），启停请求排在别人后面是「正忙」；`shutting-down` 则用于通道已关——
    ///   两档对调用方的动作不同（重试 vs 别重试）。
    /// 位置：`Limits::COMMAND_TIMEOUT_MS` 在启停腿的唯一消费点。
    async fn request(
        &self,
        make: impl FnOnce(oneshot::Sender<LanStatus>) -> Action,
    ) -> Result<LanStatus, LanError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        let action = make(reply_tx);
        if self.tx.send(action).await.is_err() {
            return Err(LanError::new("shutting-down"));
        }
        match tokio::time::timeout(Duration::from_millis(Limits::COMMAND_TIMEOUT_MS), reply_rx)
            .await
        {
            Ok(Ok(status)) => Ok(status),
            // 消费任务在回执前被丢弃：状态未知，按「正在收尾」定性，✗ 不得回一份假装成功的状态
            Ok(Err(_)) => Err(LanError::new("shutting-down")),
            Err(_) => Err(LanError::new("busy")),
        }
    }
}

// ── 消费任务 ────────────────────────────────────────────

/// actor 主循环：动作腿 + tick 腿（对账 → 网卡复核）。
/// ✓ 两条腿在同一个任务里 `select!`，
/// ✗ 不得为复核另起一个任务（那会有第二份「当前代际」视图）。
/// 位置：本函数是 tick 的唯一驱动点，两腿及其次序在 `Inner::tick_once`。
async fn run(inner: Arc<Inner>, mut rx: mpsc::Receiver<Action>) {
    let mut ticker = tokio::time::interval(Duration::from_millis(Limits::INTERFACE_RECHECK_MS));
    // ✓ 漏跳按 Delay 顺延：一次枚举被 `spawn_blocking` 拖慢时，
    // ✗ 不得让后续 tick 补偿式连发
    //   （连发的枚举只会挤占阻塞池，判定结果与下一次无差别）。
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // `interval` 的首跳立即完成，那会儿还没有可复核的服务 ⇒ 跳过它，白跑一次 Win32 枚举没有意义。
    ticker.tick().await;
    // ✓ 终态只播一次：`Shutdown` 臂里的 `shutdown_now` 已经播过 Stopped，循环尾再走一遍
    //   就是同一事实两条流（状态广播的唯一投递点是 `Inner::publish`，两条腿共用）。
    let mut shutdown_done = false;
    loop {
        tokio::select! {
            action = rx.recv() => match action {
                Some(Action::Apply { opts, reply }) => {
                    let status = inner.apply_now(opts).await;
                    let _ = reply.send(status);
                }
                Some(Action::Shutdown { reply }) => {
                    let status = inner.shutdown_now().await;
                    // ✓ 回执失败只说明调用方已经不在了（无状态后果）；本任务紧接着收尾，
                    //   还在排队的后续动作随通道一起丢弃——那时服务已经停了，没有可谎报的状态。
                    let _ = reply.send(status);
                    shutdown_done = true;
                    break;
                }
                // 所有 `Supervisor` 克隆析构 = actor 不再被任何人持有
                None => break,
            },
            _ = ticker.tick() => {
                inner.tick_once().await;
            }
        }
    }
    // 收尾：通道断开时也可能还有服务在跑（`Supervisor` 被丢弃而端口还开着）⇒ 走同一套关停，
    // ✗ 不得留一条没人管的监听 socket。
    if !shutdown_done {
        inner.shutdown_now().await;
    }
}

impl Inner {
    /// 判据：一次推进的分支只有「关」与「起」两条，且都先停掉在跑的那一代。
    /// ✓ 关闭臂要落 `enabled=false` 的意图位：用户关掉的开关重启后不该自己弹回来。
    /// 位置：`LanPhase::Stopped` 与意图位的配对只在此处。
    async fn apply_now(&self, opts: LanControlOptions) -> LanStatus {
        if !opts.enabled {
            self.stop_current("用户关闭").await;
            self.sink.commit_intent(&opts);
            return self.publish(|rt| {
                rt.desired = opts;
                rt.phase = LanPhase::Stopped;
                rt.error = None;
            });
        }
        self.start(opts).await
    }

    /// 判据：启动序列的次序 = 先算目标 → 绑定 → 成功之后才换代、装槽、起服务、落盘、广播、
    ///   盘上对账（对账只在广播之后，判据见 `Inner::reconcile_stored_code`）。
    /// ✗ 绑定失败不得提交意图位、不得装新总线、不得给出地址（AGENTS「失败路径不得留下成功
    ///   状态」+ 协议 §6）；✗ 不得自动换端口重绑，
    ///   ✗ 不得把服务迁到其他网卡——两者都是用户
    ///   没要求过的动作，且都会让访问码在一次无人知晓的重启里换掉。
    /// ✓ 重新配置 = 先停旧代再起新代（代际号自增），页面与旧流按代际判弃。
    async fn start(&self, opts: LanControlOptions) -> LanStatus {
        self.stop_current("重新配置").await;
        self.publish(|rt| {
            rt.phase = LanPhase::Starting;
            rt.error = None;
        });
        let (bound, addr) = match self.bind_target(&opts).await {
            Ok(pair) => pair,
            Err(err) => return self.fail(err),
        };
        #[cfg(test)]
        if let Some(delay) = self.start_delay {
            tokio::time::sleep(delay).await;
        }
        let listener = match TcpListener::bind(addr).await {
            Ok(listener) => listener,
            Err(err) => return self.fail(bind_failure(&err)),
        };
        let generation = self.next_generation();
        // ✓ 总线与代际号同一枚数（`AppState::bus` 的同源判据），认证器同批新建：
        //   换代即换认证器，旧 Cookie 与旧 CSRF 在新代上不存在（不跨代复用会话）。
        let bus = Arc::new(EventBus::new(generation));
        let stored = self.read_stored_code().await;
        let auth = Arc::new(Mutex::new(AuthManager::from_stored(
            AuthLimits::production(),
            Arc::new(MonotonicClock),
            stored.clone(),
        )));
        // ✓ 新总线先入槽再建 `AppState`：监听只装一次、按当前槽路由，入槽在前的那一趟
        //   `commit_intent` 触发的 `config-changed` 才会投进本代际而不是落空。
        self.slot.install(bus.clone());
        let state = AppState {
            auth: Arc::clone(&auth),
            bus: Arc::clone(&bus),
            executor: self.sink.executor(),
            admission: Arc::new(Admission::new()),
            bound: bound.clone(),
            port: opts.port,
            generation,
            allow_loopback: self.loopback_open(),
        };
        let stop = Arc::new(Notify::new());
        let notify = Arc::clone(&stop);
        let serve = spawn_loop(async move {
            // ⚠ `with_graceful_shutdown` 只保证停止接受**新**连接，不保证已建立的长连接
            //   （SSE）自己结束 ⇒ 外层必须还有 abort 这一道（判据见 `stop_current` 第 ⑤ 步）。
            let outcome = axum::serve(
                listener,
                server::router(state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(async move {
                // ✓ 用 `notify_one` 存的许可而不是 `notify_waiters`：服务任务可能还没跑到这一行，
                //   只叫醒在场等待者会把那次关停通知整个丢掉。
                notify.notified().await;
            })
            .await;
            // ✓ 监听任务的非正常结束要留标准级日志：它是「端口没了却没人报」的唯一线索。
            if let Err(err) = outcome {
                append_log(&format!("[lan] 监听任务结束: {err}"));
            }
        });
        // ✓ 落账前的「到站 → 放行」握手（只在测试编译图里存在）：判据见 `Inner::publish_park`。
        //   闸门句柄先取后放再 await——`if let` 的临时量会活到块尾（AGENTS 纪律 13），在
        //   `if let` 头里解引用锁守卫就是让守卫悬在 await 上：用例的放行腿取不到锁，
        //   整块 future 也不再 `Send`。
        // ✓ 到站位必须写在 await 之前：等待腿读的就是这一位，先 await 后写即两边互等。
        #[cfg(test)]
        {
            let gate = lock_unpoisoned(&self.publish_park).clone();
            if let Some(gate) = gate {
                gate.parked.store(true, Ordering::SeqCst);
                gate.release.notified().await;
            }
        }
        // 成功落账：地址、代际、总线与认证器句柄、意图位——同一趟锁内写完，✗ 不得分两趟
        // （分两趟会让中间窗口里的 `status()` 读到「Running 却没有地址」）。
        self.sink.commit_intent(&opts);
        let status = self.publish(|rt| {
            rt.desired = opts.clone();
            rt.phase = LanPhase::Running;
            rt.error = None;
            rt.address = Some(addr.to_string());
            rt.generation = generation;
            rt.bound = Some(bound);
            rt.bus = Some(bus);
            rt.auth = Some(auth);
            rt.stop = Some(stop);
            rt.serve = Some(serve);
        });
        // ✓ 认证器句柄到上一行才对外可见，落账前那段窗口里命令层的内存腿够不到它 ⇒ 立刻补一次
        //   盘上对账（判据见 `Inner::reconcile_stored_code`）。
        self.reconcile_stored_code(stored).await;
        status
    }

    /// 判据：关停固定五步，次序不可重排——
    ///   ① 锁内置 `Stopping` 并取走全部把手（一次取件，✗ 不得边等边摸锁）；
    ///   ② `slot.clear()`：摘槽之后到达的本机事件投不到任何总线（挡板）；
    ///   ③ `auth.revoke_all()`：会话先死，✗ 不得留一条已认证却无人管的流；
    ///   ④ `bus.shutdown()`：订阅表整排摘掉 ⇒ 名额当场归零（不等心跳）；
    ///   ⑤ 优雅结束监听 ≤ `Limits::GRACEFUL_SHUTDOWN_MS`，未完成则 abort 并 await 落地。
    /// 依据：② 在 ④ 之前是裁定口径（先摘槽再关流），③ 在 ④ 之前是 §5「优雅停止先关闭认证
    ///   与 SSE」的原文次序；⑤ 的 abort 是必需的第二道（axum 不保证长连接自己结束）。
    /// ✗ 本函数不改 `desired`、不落盘：停服的理由有四种（用户关闭 / 重新配置 / 接口消失 /
    ///   进程退出），意图位只由调用方按语义写。
    /// 位置：`revoke_all` 与 `EventBus::shutdown` 在生产侧的唯一消费点。
    async fn stop_current(&self, reason: &'static str) {
        let taken = {
            let mut rt = lock_unpoisoned(&self.runtime);
            if rt.serve.is_none() && rt.bus.is_none() && rt.stop.is_none() {
                return;
            }
            rt.phase = LanPhase::Stopping;
            // ✓ 地址与网卡行同批清空：关停返回前任何一次 `status()` 都不该再给出可访问地址
            //   （`fail` 一支同一口径）。
            rt.address = None;
            rt.bound = None;
            Taken {
                notify: rt.stop.take(),
                serve: rt.serve.take(),
                auth: rt.auth.take(),
                bus: rt.bus.take(),
            }
        };
        if let Some(notify) = taken.notify {
            notify.notify_one();
        }
        // ✓ 摘槽在关流之前（判据见本函数第 ②③ 步）
        self.slot.clear();
        let revoked = taken.auth.as_ref().map_or(0, |auth| {
            let mut manager = lock_unpoisoned(auth);
            let count = manager.alive_count();
            manager.revoke_all();
            count
        });
        // ✓ 撤销数进标准级日志：它是「谁的连接被这次关停影响了」的唯一事后线索，
        //   ✗ 不得带 token 或访问码（文件头判据）。
        append_log(&format!("[lan] 关停（{reason}）：撤销 {revoked} 个会话"));
        if let Some(bus) = taken.bus {
            bus.shutdown();
        }
        if let Some(mut serve) = taken.serve {
            let graceful = Duration::from_millis(Limits::GRACEFUL_SHUTDOWN_MS);
            if tokio::time::timeout(graceful, &mut serve).await.is_err() {
                serve.abort();
                // ✓ abort 后必须再 await 一次让它真正落地：不落地就等于端口在「已声明关闭」
                //   之后还被旧任务占着，下一次同端口绑定会撞自己。
                // ✓ 忽略 `JoinError` 安全（无状态后果）：能到这里只有「已被取消」一种结局。
                let _ = serve.await;
                append_verbose_log(&format!(
                    "[lan] 优雅关停超 {}ms ⇒ abort 监听任务",
                    Limits::GRACEFUL_SHUTDOWN_MS
                ));
            }
        }
    }

    /// 判据：进程终局——只停服务，✗ 不改写 `desired`、不落盘。
    /// 依据：退出不是用户「关掉局域网控制」的动作；落 `enabled=false` 会让下次开机不再恢复，
    ///   用户上次明确开启的意图就这么被一次重启吃掉了。
    /// 位置：`RunEvent::ExitRequested` 投递的正是这一支。
    async fn shutdown_now(&self) -> LanStatus {
        self.stop_current("进程退出").await;
        self.publish(|rt| {
            rt.phase = LanPhase::Stopped;
            rt.error = None;
        })
    }

    /// 判据：失败落账 = 写 `phase` 与 `error` 并清空地址，✗ 不动 `desired`、不动网卡行与
    ///   总线/监听把手、不动配置、不消耗代际号（启动失败路径上这些压根还没创建，取件写法见
    ///   `stop_current`）。
    /// 依据：清空地址让「任何一次 `status()` 在失败落账后都不再给出可访问地址」在本函数内部
    ///   成立而不是靠调用次序；既有调用点此刻地址本就已清，行为零变化。
    /// 位置：`LanPhase::Failed` 在本层的唯一落账点，启动失败腿、tick 的两条对账腿
    ///   （`reconcile_serve` / `judge_recheck`）与 `peek` 的 actor 对账支共用。
    fn fail(&self, err: LanError) -> LanStatus {
        append_log(&format!("[lan] 落失败态: {}", err.code));
        self.publish(|rt| {
            rt.phase = LanPhase::Failed;
            rt.error = Some(err);
            rt.address = None;
        })
    }

    /// ✓ 判据：一次 tick 只有两条腿，且对账排在枚举之前——监听任务都没了，再花一次无超时的
    ///   Win32 枚举去判网卡毫无收益（各腿自己的判据见 `reconcile_serve` 与 `recheck`）。
    /// 位置：`run` 的 ticker 分支是唯一调用点，两腿及其次序也只在此处定一次。
    async fn tick_once(&self) {
        self.reconcile_serve().await;
        self.recheck().await;
    }

    /// 判据：对账腿——监听任务已经结束而状态里还留着绑定行 ⇒ 走同一套关停并落 `failed`。
    /// 依据：`JoinHandle::is_finished` 只读任务自身的完成标志，不阻塞、不取本仓任何锁
    ///   ⇒ 在 `LAN_RUNTIME` 锁内判它仍是纯内存操作（纪律 1），锁序表不新增边（见 `state.rs`）。
    ///   判据用「有绑定行」而不是 `phase` 字段：`bound` 与监听把手在 `start` 的同一批落账、
    ///   在 `stop_current` 的同一趟取件里成对清空，故它等价于「这一代还在跑」。
    /// ✗ 不得顺手重启服务：那是用户没要求过的动作（口径同 `Inner::start` 的「不自动换端口重绑」）。
    /// ✗ 不得改写用户的开启意图：监听任务自灭不是「用户关掉了服务」，下次开机仍按原意图恢复。
    /// 位置：tick 腿的对账只在此处，唯一调用点是 `Inner::tick_once`。
    async fn reconcile_serve(&self) {
        let dead = {
            let rt = lock_unpoisoned(&self.runtime);
            rt.bound.is_some()
                && rt
                    .serve
                    .as_ref()
                    .is_some_and(|handle| handle.inner().is_finished())
        };
        if !dead {
            return;
        }
        self.stop_current("监听任务结束").await;
        self.fail(LanError::new("listener-ended"));
    }

    /// 测试注入面：把 `Runtime::serve` 换成一枚已经跑完的空任务，并取消原监听任务。
    /// 依据：取消原任务只是让哨兵不把端口占住，端口事实不由这支钉——不取消 ⇒ 用例尾部
    ///   那条断言恒红，取消 ⇒ 恒绿，两档都判不到对账腿（口径见尾断言旁的说明）。
    /// ⚠ 只在测试编译图里存在：生产侧这一格由 axum 的 serve future 自己返回来填。
    #[cfg(test)]
    async fn inject_finished_serve(&self) {
        let taken = lock_unpoisoned(&self.runtime).serve.take();
        if let Some(handle) = taken {
            handle.abort();
            // ✓ 忽略 `JoinError` 安全（无状态后果）：abort 之后只有「已取消」一种结局，
            //   await 只为等 socket 随任务析构真正释放。
            let _ = handle.await;
        }
        let finished = spawn_loop(async {});
        // ✗ 不得 await 这枚哨兵句柄：完成后再被 `stop_current` 的收尾腿 poll 一次即 panic
        //   （tokio 的 `JoinHandle` 禁止「完成后重复 poll」，
        //   tokio-1.53.1/src/runtime/task/core.rs:427）。
        // 依据：current_thread 运行时上 `yield_now` 一次就把已排队的空任务轮到跑完。
        let mut spins = 0;
        while !finished.inner().is_finished() && spins < 8 {
            tokio::task::yield_now().await;
            spins += 1;
        }
        assert!(finished.inner().is_finished(), "哨兵任务未落地 ⇒ 注入无效");
        lock_unpoisoned(&self.runtime).serve = Some(finished);
    }

    /// 测试注入面：把消费任务弄死（abort 后等句柄落地），其余字段一律不动。
    /// 依据：模拟 actor panic 的终态——监听任务、端口与状态位都停在「没人再推进」的现场；
    ///   `JoinHandle::abort` 取 `&self`，句柄留在原位供谓词读到 `is_finished()`。
    /// ⚠ current_thread 运行时上被取消的任务要再轮到一次才算完成，等待必须在锁外。
    #[cfg(test)]
    async fn inject_dead_actor(&self) {
        {
            let rt = lock_unpoisoned(&self.runtime);
            rt.actor
                .as_ref()
                .expect("装配后的消费任务句柄必须在场")
                .abort();
        }
        let mut spins = 0;
        while spins < 8 {
            let done = lock_unpoisoned(&self.runtime)
                .actor
                .as_ref()
                .is_some_and(|handle| handle.inner().is_finished());
            if done {
                return;
            }
            tokio::task::yield_now().await;
            spins += 1;
        }
        panic!("消费任务未被弄死 ⇒ 注入无效");
    }

    /// 测试注入面：改写「磁盘形态」注入档（判据见 `Inner::stored_code`）。
    #[cfg(test)]
    fn inject_disk_form(&self, stored: Stored) {
        *lock_unpoisoned(&self.stored_code) = Some(Some(stored));
    }

    /// 测试注入面：把「对账读盘」置为说不清档（模拟非 `NotFound` 的 IO 失败 / `JoinError`，
    ///   判据见 `Inner::stored_code` 的 `Some(None)` 与 `reconcile_stored_code` 的跳过支）。
    #[cfg(test)]
    fn inject_disk_unreadable(&self) {
        *lock_unpoisoned(&self.stored_code) = Some(None);
    }

    /// 测试注入面：改写「复核用网卡表」注入档（判据见 `Inner::recheck_rows`）。
    #[cfg(test)]
    fn inject_recheck_rows(&self, rows: Vec<LanInterface>) {
        *lock_unpoisoned(&self.recheck_rows) = Some(rows);
    }

    /// 测试注入面：装一枚新闸门，让消费任务停在落账之前（判据见 `Inner::publish_park`）。
    /// ✓ 每次调用都换一枚全新的闸门：换枚即重置到站位与放行许可——`parked` 单向置真，
    ///   复用上一轮那枚会让第二次起服的等待腿读到假到站（判据见 `ParkGate`）。
    /// ✓ 装完必须走配对腿（`Harness::{wait_parked, release_parked}`）：只装不放行 ⇒ 消费任务
    ///   挂在 `notified()` 上、用例挂在回执 await 上，而挂死比红更难定位。
    /// 位置：落账前闸门的唯一装填点，三支 park 用例都从这里起步。
    #[cfg(test)]
    fn park_before_publish(&self) {
        *lock_unpoisoned(&self.publish_park) = Some(Arc::new(ParkGate {
            parked: AtomicBool::new(false),
            release: Notify::new(),
        }));
    }

    /// 判据：一次完整复核 = 先在锁内看有没有在跑的服务（纯内存），有才去取表（运行时外的
    ///   阻塞调用），再把绑定行与表一起交 `judge_recheck` 判。
    /// 依据：停服状态下每 5 秒跑一次 `GetAdaptersAddresses` 是纯开销（一天 1.7 万次阻塞调用），
    ///   而且改不了任何判定——没有绑定行就没有「失效」可言。
    /// ⚠ 枚举失败不判失效：一次瞬时的 `GetAdaptersAddresses` 失败不该踢掉正在用的服务，
    ///   真正的接口消失会在下一轮以「地址不在表里」出现。
    /// 位置：本函数只取数，复核规则在 `judge_recheck`（用例直接喂表，不依赖机器有几块网卡）；
    ///   服务自灭的对账是另一条腿，见 `reconcile_serve`；两腿由 `tick_once` 串成一次推进；
    ///   注入档在场时整条取数腿被替掉（判据见 `Inner::recheck_rows`），生产编译图无此分支。
    async fn recheck(&self) {
        let Some(bound) = self.running_bound() else {
            return;
        };
        #[cfg(test)]
        {
            let injected = lock_unpoisoned(&self.recheck_rows).clone();
            if let Some(rows) = injected {
                self.judge_recheck(&bound, &rows).await;
                return;
            }
        }
        let rows = match tokio::task::spawn_blocking(network::enumerate).await {
            Ok(Ok(rows)) => rows,
            _ => {
                append_verbose_log("[lan] 复核期枚举网卡失败，本轮跳过判定");
                return;
            }
        };
        self.judge_recheck(&bound, &rows).await;
    }

    /// 判据：绑定地址不在**同一条**网卡上即走关停并置 `failed("interface-gone")`；
    ///   ✗ 不得迁移到其他接口，
    ///   ✗ 不得「顺手重绑一个新代际」——两者都是用户没要求的动作；
    ///   ✗ 不得改写用户的开启意图：接口消失不是「用户关掉了服务」，下次开机仍按原意图恢复。
    /// 位置：复核的判定只在此处，`Inner::tick_once` 的复核腿与用例都经它；失败落账本身在 `Inner::fail`。
    async fn judge_recheck(&self, bound: &LanInterface, rows: &[LanInterface]) {
        if still_bound(rows, bound) {
            return;
        }
        self.stop_current("接口消失").await;
        self.fail(LanError::new("interface-gone"));
    }

    /// 判据：只在锁内克隆一行，✗ 不得把 `network::enumerate` 挪进来（纪律 1 + 纪律 6）。
    fn running_bound(&self) -> Option<LanInterface> {
        lock_unpoisoned(&self.runtime).bound.clone()
    }

    /// 判据：目标网卡行 + 绑定地址的唯一选取点——配置指定 `id` 命中即用，空串走默认档；
    ///   枚举在 `spawn_blocking` 里跑（`GetAdaptersAddresses` 阻塞且无超时，直接调会占住
    ///   worker 线程）。
    /// ✗ 复核腿只调 `still_bound` 比对，不得在这里另写一份选路。
    /// ⚠ 测试注入形态不枚举：注入的那一行就是目标行（判据见 `Inner::loopback`）。
    /// ⚠ 地址串解析失败按 `interface-gone` 归：`enumerate` 出非 IP 的串说明表本身不可信
    ///   （该字段来自 `inet_ntop`），继续绑定等于拿着一个不存在的地址起服务。
    async fn bind_target(
        &self,
        opts: &LanControlOptions,
    ) -> Result<(LanInterface, SocketAddr), LanError> {
        #[cfg(test)]
        if let Some(addr) = self.loopback {
            let row = LanInterface {
                id: "loopback".to_string(),
                name: "loopback".to_string(),
                address: addr.to_string(),
                prefix_len: 8,
                metric: 0,
                physical: true,
            };
            return Ok((row, SocketAddr::new(addr, opts.port)));
        }
        let rows = match tokio::task::spawn_blocking(network::enumerate).await {
            Ok(Ok(rows)) => rows,
            // 两档失败同一码：`enumerate` 内部已把 Win32 错误归到 `interface-enum-failed`，
            // 阻塞线程 panic 只是「拿不到表」的另一条路径（原始码只进它的日志腿）。
            Ok(Err(_)) | Err(_) => return Err(LanError::new("interface-enum-failed")),
        };
        let bound = if opts.interface_id.is_empty() {
            network::pick_default_interface(&rows)
        } else {
            rows.into_iter().find(|row| row.id == opts.interface_id)
        };
        let Some(bound) = bound else {
            return Err(LanError::new("interface-gone"));
        };
        let ip = bound
            .address
            .parse::<IpAddr>()
            .map_err(|_| LanError::new("interface-gone"))?;
        Ok((bound, SocketAddr::new(ip, opts.port)))
    }

    /// 判据：装配腿的读数——走 `read_stored_code_checked` 这一枚共用读盘腿，再把「说不清」塌进
    ///   无码档，取向是「服务起得来」（对账腿另按「已装好的门不被凭空卸掉」处置，判据见
    ///   `reconcile_stored_code`）。
    /// ✓ 说不清档（`JoinError` 或非 `NotFound` 的 IO 失败）在此折成 `Stored::Open` + 一行**不带取值**
    ///   的说明，与 `code_store::load_at` 对外两档同一口径——两档对外读数里没有第三种「说不清」，
    ///   ✗ 不得在装配腿另引一档把服务停在门外。
    /// 位置：磁盘腿的实现在 `read_stored_code_checked`，本函数只是它的 fail-open 薄壳。
    async fn read_stored_code(&self) -> Stored {
        match self.read_stored_code_checked().await {
            Some(stored) => stored,
            None => {
                append_verbose_log("[lan] 记住的访问码未能读出，本次起服务按不需要访问码处理");
                Stored::Open
            }
        }
    }

    /// 判据：两趟读盘共用的磁盘腿——装配（`read_stored_code`）与对账（`reconcile_stored_code`）
    ///   都走它，交回 `code_store::load_at_checked` 的 `Option<Stored>`，两趟都包在 `spawn_blocking`
    ///   里。
    /// 依据：同一启动序列的网卡枚举走同一接缝（见 `bind_target`）——`start` 跑在异步运行时的任务上，
    ///   同步文件 IO 会占住 worker 线程（AGENTS 纪律 6 / 14）；量级虽是一次 `read_to_string` 但仍是
    ///   磁盘腿，✗ 不得就地直调。
    /// ✓ 阻塞任务本身失败（`JoinError`：取消 / panic）折成 `None`，与 `load_at_checked` 对「非
    ///   `NotFound` 的读盘错误」归为同一档（都是说不清）；「说不清」要不要当成「无码」由各调用腿
    ///   自定，✗ 本函数不替它们定夺（装配 fail-open 成无码、对账整腿跳过）。
    /// 位置：本文件唯一读 `data/lan_code.txt` 的地方；写侧全在 `commands.rs` 的本机管理面。
    async fn read_stored_code_checked(&self) -> Option<Stored> {
        #[cfg(test)]
        {
            let injected = lock_unpoisoned(&self.stored_code).clone();
            if let Some(slot) = injected {
                return slot;
            }
        }
        // 阻塞任务失败（`JoinError`：取消 / panic）折成 `None`（说不清）——正是 `Option::default()`，
        //   与 `load_at_checked` 对非 `NotFound` 的读盘错误同一档。
        tokio::task::spawn_blocking(|| code_store::load_at_checked(&code_store::path()))
            .await
            .unwrap_or_default()
    }

    /// 判据：认证器句柄克隆的唯一实现点（`LAN_RUNTIME` 锁内只克隆 `Arc`，摸 `LAN_AUTH` 一律在
    ///   出锁之后）。
    /// 位置：本机命令腿（`Supervisor::{access_code, set_access_code, set_open}`）、测试面
    ///   `Supervisor::auth` 与落账后的对账腿都从这里取，✗ 不得有第二处直接读 `rt.auth`。
    fn auth_handle(&self) -> Option<Arc<Mutex<AuthManager>>> {
        lock_unpoisoned(&self.runtime).auth.clone()
    }

    /// 判据：把一档磁盘形态装进**指定**认证器的唯一实现点——本机命令腿与落账后的对账腿共用。
    /// ✓ 要码档必摘本代际订阅行、无码档不摘（不对称的判据在 `AuthManager::set_open` 头上），
    ///   ✗ 本层不得再写第二份 `revoke_all`。
    /// 依据：入参合法性只有既有两处口径（命令层入参闸、`load_at` 的读盘折档），✗ 不在本函数补
    ///   第三份校验（口径同 `AuthManager::set_access_code` 头）。
    /// 位置：`Supervisor::{set_access_code, set_open}` 与 `Inner::reconcile_stored_code` 的出口。
    fn install_stored(&self, auth: &Arc<Mutex<AuthManager>>, stored: Stored) {
        match stored {
            Stored::Open => lock_unpoisoned(auth).set_open(),
            Stored::Custom(code) => {
                lock_unpoisoned(auth).set_access_code(code);
                self.slot.close_all();
            }
        }
    }

    /// 判据：落账后把刚起的这一代对齐到盘上形态——第一趟读盘与落账之间命令层改过档就必须补装，
    ///   两趟读盘同档时**整腿跳过**。
    /// 依据：命令腿靠 `auth_handle` 摸认证器，而句柄要到 `start` 落账那一趟锁内才对外可见
    ///   ⇒ 窗口里 `Supervisor::{set_access_code, set_open}` 都按「未起服」档静默返回，命令层却
    ///   已经落盘并回 `Ok`；命令层是「文件先落、内存后改」（判据见
    ///   `commands.rs::set_lan_control_access_code`）⇒ 窗口里的写盘一定早于落账、晚于第一趟读盘，
    ///   再读一次盘必然看得见它。
    /// ✓ 比的是「装配时那份磁盘形态」而不是内存现值：本层不为对账另开一条从内存反推档位的读数
    ///   （对外读数只算自文件那枚串，见 `code_store` 文件头）；两档的可观测差别就是「有没有一枚
    ///   输得出来的码」，故比 `Stored::code` 即比档位，✗ 不得再引入第二枚状态位。
    /// ✓ 跳过档不可省：不判等就等于每一次正常起服都走一遍「换码」腿，白摘一遍本代际订阅行
    ///   （纪律 4 的反面：没有事实变化时不得留下后果）。
    /// ✗ 第二趟读盘「说不清」时不得降档：把「盘上读不出来」当成「盘上已改成无码」会把刚落账这一代
    ///   已经装好的口令凭空卸掉，而设置页读文件仍显示「需要访问码」——界面与服务端各说一套（AGENTS
    ///   「失败后状态与用户操作不一致不得静默」+ 纪律 4）；此档整腿跳过、保持装配档位并留一行动作日志。
    /// 位置：唯一调用点是 `Inner::start` 的成功落账之后；失败与关停路径没有代际可对齐。
    async fn reconcile_stored_code(&self, installed: Stored) {
        let Some(disk) = self.read_stored_code_checked().await else {
            append_log("[lan] 记住的访问码未能读出，本次起服务保持已装配档位");
            return;
        };
        if disk.code() == installed.code() {
            return;
        }
        // 刚落账 ⇒ 句柄必在；取不到就是本代已被别的路径摘走（停服 / 换代），无代际可补。
        let Some(auth) = self.auth_handle() else {
            return;
        };
        self.install_stored(&auth, disk);
    }

    /// 判据：代际号只在**成功起线**时自增一次，且 `LanStatus.generation` 与封套里的
    ///   `generation` 取同一个数（同源判据见 `AppState::bus`）。
    /// 位置：自增只在此处，✗ 失败支与关停支不得各自再加（加了就出现「界面比事件多一代」）。
    fn next_generation(&self) -> u64 {
        let mut rt = lock_unpoisoned(&self.runtime);
        rt.generation += 1;
        rt.generation
    }

    /// 判据：`AppState::allow_loopback` 只能由注入字段派生，✗ 不得有第二个取值来源。
    /// 位置：生产编译图里本函数恒假，这正是「测试缝不外泄」的机械形态。
    fn loopback_open(&self) -> bool {
        #[cfg(test)]
        {
            self.loopback.is_some()
        }
        #[cfg(not(test))]
        {
            false
        }
    }

    /// 判据：状态落账 + 状态广播的唯一出口；锁内改字段、锁外广播（纪律 1）。
    /// ✓ 先改后播：监听器与界面读的是当前状态，反过来的话广播出去的 `LanStatus` 与锁里的
    ///   真值会差一拍（并发 `status()` 还会看到旧值配新事件）。
    fn publish<F>(&self, f: F) -> LanStatus
    where
        F: FnOnce(&mut Runtime),
    {
        {
            let mut rt = lock_unpoisoned(&self.runtime);
            f(&mut rt);
        }
        let status = self.peek();
        self.sink.emit_status(&status);
        status
    }

    /// 判据：只读快照——锁内取件、锁外数订阅（两把锁不嵌套，判据见 `Supervisor::status`）。
    /// ✓ actor 对账支：谓词成立时先经 `fail` 落 `actor-gone` 再返回——tick 对账腿由 actor
    ///   自己驱动，actor 没了它就不跑，谎报只剩读路径能收口。
    /// 位置：改判条件在 `Runtime::actor_needs_flagging`，此处只做「出锁再落账」的编排。
    /// ⚠ 改判只动状态位：actor 已死 ⇒ 监听把手与总线无人收尾，端口要等进程退出释放
    ///   （读路径不做网络收尾，纪律 6）。
    fn peek(&self) -> LanStatus {
        let actor_gone = lock_unpoisoned(&self.runtime).actor_needs_flagging();
        // 依据：守卫出块才调 `fail`——std Mutex 不可重入，`fail` 内还要取同一把锁。
        if actor_gone {
            return self.fail(LanError::new("actor-gone"));
        }
        let (status, bus) = {
            let rt = lock_unpoisoned(&self.runtime);
            (rt.snapshot(), rt.bus.clone())
        };
        let mut status = status;
        // ✓ 克隆出的 `Arc<EventBus>` 是本代际那一枚：总线本体不会被槽的替换释放（计数兜住），
        //   出锁后再数也只会少不会多（订阅只增不减的那一档由名额上限界住）。
        status.client_count = bus.as_ref().map_or(0, |bus| bus.subscriber_count());
        status
    }
}

/// 判据：绑定失败的定性只有两档——`AddrInUse` 是端口占用，其余一律按「绑定地址已不在本机」归。
/// 依据：刚枚举到的地址绑不上，最常见成因是那块网卡在两次调用之间被拔掉 / 禁用（Win32 报
///   `WSA_E_*` 一类的地址不可用）；而占用有明确的 `ErrorKind` 可分。
/// ✗ 原始系统错误不得进 `LanError`（会带上端口与系统细节），只在本函数落一行日志。
/// 位置：`port-in-use` / `interface-gone` 的分支判定只在此处。
fn bind_failure(err: &std::io::Error) -> LanError {
    LanError::new(if err.kind() == std::io::ErrorKind::AddrInUse {
        "port-in-use"
    } else {
        "interface-gone"
    })
}

/// 判据：绑定地址要还在**同一条**网卡上才算活着——`id` 与 `address` 两键命中同一行。
/// 依据：只比 `address` 会让「同一块地址换到别的网卡」被判成健康，而服务仍绑在旧网卡上，
///   事实就是迁了接口——与「✗ 不迁移到其他接口」同一条判据（`Inner::recheck`）。
/// ⚠ `prefix_len` 不参与比对：改掩码不改绑定地址，远端准入的口径在 `network::peer_allowed`。
/// ✓ 放宽方向要写尽：`name` / `metric` / `prefix_len` / `physical` 四键单独变化都判「仍在」
///   ⇒ 不关停（`physical` 只是默认档选路的原料，同样碰不到已建立的监听 socket）。
/// 依据：正在跑的这一代用的是绑定时的快照行（`AppState::bound`），复核腿即便判失效也只是
///   停服、不会重绑出新的掩码（判据见 `judge_recheck` 的「✗ 不得顺手重绑一个新代际」）
///   ⇒ 停机把可达性直接归零，而掩码要刷新只能等用户发起的换代；`metric` 只在默认档选路时
///   消费（`network::pick_default_interface`），`name` 只作界面显示，两者都碰不到已建立的
///   监听 socket。
fn still_bound(rows: &[LanInterface], bound: &LanInterface) -> bool {
    rows.iter()
        .any(|row| row.id == bound.id && row.address == bound.address)
}

// ── 运行时接缝 ──────────────────────────────────────────

/// 判据：本函数是 LAN 模块**从运行时外**投任务的唯一入口，✗ 其他调用点不得各自选运行时。
/// ⚠ 生产挂在 Tauri 常驻运行时（进程存活期间不销毁，且与 `commands` 的 `spawn_blocking` 同一池）；
///   测试挂在当前 `#[tokio::test]` 的运行时上——跨运行时 await `JoinHandle` 会死等。
/// ✓ 返回句柄（与 `tauri::async_runtime::spawn` 同型）：调用方要能 abort，
///   ✗ 不得另写一枚丢弃句柄的版本，那会让优雅关停只剩「等它自己结束」一条路。
/// ✓ 句柄类型只许一枚（`tauri::async_runtime::JoinHandle`）：装它的 `Runtime.serve` 是生产结构，
///   按 cfg 换型等于让用例跑在另一份关停代码上（测试腿的 `tokio::spawn` 结果包进同一枚举）。
/// 位置：消费任务与监听任务两处投递都走这里。
fn spawn_loop<F>(f: F) -> JoinHandle<F::Output>
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    #[cfg(test)]
    {
        JoinHandle::Tokio(tokio::spawn(f))
    }
    #[cfg(not(test))]
    {
        tauri::async_runtime::spawn(f)
    }
}

// ── 测试 ────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, TcpStream};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const LOOPBACK: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

    /// 测试脚手架：注入回环的 actor + 代际槽位 + 出口记录。
    /// ✓ 槽位由用例自己持有：关停后 `slot.with` 落空，断言要在关停**之前**把总线句柄取走
    ///   （这正是「先摘槽、再关流」的可判形态）。
    struct Harness {
        sup: Arc<Supervisor>,
        slot: Arc<EventBusSlot>,
        calls: Arc<Mutex<Vec<String>>>,
    }

    fn harness(start_delay: Option<Duration>) -> Harness {
        let (sink, calls) = AppSink::recording();
        let slot = Arc::new(EventBusSlot::new());
        let sup = Supervisor::for_tests(
            sink,
            Arc::clone(&slot),
            disable_opts(),
            LOOPBACK,
            start_delay,
        );
        Harness { sup, slot, calls }
    }

    /// 测试脚手架（带「访问码磁盘形态」注入档，判据见 `Inner::stored_code`）。
    fn harness_with_code(start_delay: Option<Duration>, stored_code: Option<Stored>) -> Harness {
        let (sink, calls) = AppSink::recording();
        let slot = Arc::new(EventBusSlot::new());
        let sup = Supervisor::for_tests_with_code(
            sink,
            Arc::clone(&slot),
            disable_opts(),
            LOOPBACK,
            start_delay,
            stored_code,
        );
        Harness { sup, slot, calls }
    }

    /// ✓ 落账前窗口的等待预算与轮询间隔：等待必须有界，预算用尽即 panic，
    ///   ✗ 不得改成无界循环（闸门没装 / 停放支被摘 ⇒ 用例要红，不能挂住整个测试进程）。
    /// 依据：满载实测到站（24 个 `yes` 占 12 逻辑核、`cargo test` 12 线程并行，在等待腿加
    ///   轮数与耗时打印后复跑过滤器）——最少 2 轮 / 6ms、最多 3 轮 / 41ms ⇒ 2000ms 是观测
    ///   上界的 49×，正常到站撞不到它，只有注入失效才走到 panic；5ms 的间隔已让最快到站落在
    ///   第 2 轮，再密只多烧轮数、不缩短到站。
    /// 位置：`PARK_WAIT_MS` 与 `PARK_POLL_MS` 只在 `Harness::{wait_parked, wait_starting}` 消费。
    const PARK_WAIT_MS: u64 = 2_000;
    const PARK_POLL_MS: u64 = 5;

    impl Harness {
        /// 判据：等到「消费任务已进站」**且**「界面已读到 Starting」两个条件同时成立才交还总线。
        /// 依据：只看槽位对「窗口已错过、代际已落账」失明（落账后槽位照样是满的），只看相位对
        ///   「总线还没装」失明——两档各挡住一半假绿，缺一档就分不清「窗口演成了」与「注入没生效」。
        /// ✓ 超时 panic 必须区分成因（没装闸门 / 未进站 / 相位不对 / 总线没入槽），
        ///   ✗ 不得合并成一句「等待失败」。
        /// 位置：落账前窗口的唯一等待面，三支 park 用例共用；预算见 `PARK_WAIT_MS`。
        async fn wait_parked(&self) -> Arc<EventBus> {
            let gate = lock_unpoisoned(&self.sup.inner.publish_park)
                .clone()
                .expect("用例没装落账前闸门 ⇒ park_before_publish 没调，注入无效");
            let began = tokio::time::Instant::now();
            let mut polls = 0u32;
            let (parked, phase) = loop {
                polls += 1;
                let parked = gate.parked.load(Ordering::SeqCst);
                let phase = self.sup.status().phase;
                if parked && phase == LanPhase::Starting {
                    break (parked, phase);
                }
                if began.elapsed() >= Duration::from_millis(PARK_WAIT_MS) {
                    break (parked, phase);
                }
                tokio::time::sleep(Duration::from_millis(PARK_POLL_MS)).await;
            };
            if !parked {
                panic!("落账前窗口 {polls} 轮内消费任务未进站 ⇒ 注入无效（停放点没走到）");
            }
            if phase != LanPhase::Starting {
                panic!("消费任务已进站但相位是 {phase:?} 而不是 Starting ⇒ 注入无效");
            }
            let mut grabbed = None;
            self.slot
                .with(|installed| grabbed = Some(installed.clone()));
            grabbed.expect("到站时总线必须已入槽 ⇒ 注入无效")
        }

        /// 判据：放行 = 给闸门发一次许可，且必须在窗口内的改动做完之后才调。
        /// 依据：`Notify::notify_one` 存许可 ⇒ 先放行后等待也不会丢通知，次序本身没有机械防线，
        ///   靠的就是「改动 → 放行 → 等回执」这一条读法；调乱了窗口里改的盘就追不上落账。
        /// 位置：与 `wait_parked` 成对，三支 park 用例共用。
        fn release_parked(&self) {
            let gate = lock_unpoisoned(&self.sup.inner.publish_park)
                .clone()
                .expect("放行前闸门必须在场 ⇒ wait_parked 没走过，注入无效");
            gate.release.notify_one();
        }

        /// 判据：等到界面读到 Starting——`start_delay` 那支用例的进站判据，
        ///   ✗ 不得用固定睡眠赌它（满载机器上睡完 20ms 消费任务可能连命令都没领到）。
        /// 依据：预算与 `wait_parked` 同一口径（见 `PARK_WAIT_MS`）。
        /// 位置：唯一调用点是 `late_start_result_cannot_resurrect_a_stopped_generation`。
        async fn wait_starting(&self) {
            let began = tokio::time::Instant::now();
            let mut polls = 0u32;
            let mut phase = self.sup.status().phase;
            while phase != LanPhase::Starting
                && began.elapsed() < Duration::from_millis(PARK_WAIT_MS)
            {
                polls += 1;
                tokio::time::sleep(Duration::from_millis(PARK_POLL_MS)).await;
                phase = self.sup.status().phase;
            }
            assert_eq!(
                phase,
                LanPhase::Starting,
                "延迟期内界面要读到 Starting，而不是上一代的 Running（{polls} 轮后仍未等到）"
            );
        }
    }

    fn enable_opts(port: u16) -> LanControlOptions {
        LanControlOptions {
            enabled: true,
            port,
            interface_id: String::new(),
        }
    }

    fn disable_opts() -> LanControlOptions {
        LanControlOptions {
            enabled: false,
            port: crate::lan_control::model::DEFAULT_LAN_PORT,
            interface_id: String::new(),
        }
    }

    /// 临时占一个端口后立刻释放。
    /// ⚠ 拿号与真正绑定之间有窗口，端口可能被别的进程抢走——本仓用例在同一进程内立刻复用，
    ///   竞争面只剩系统自身的其它服务。
    fn free_port() -> u16 {
        let holder = std::net::TcpListener::bind((LOOPBACK, 0)).expect("取空闲端口必须能绑定");
        let port = holder.local_addr().expect("空闲端口必须可读").port();
        drop(holder);
        port
    }

    /// 出口记录的快照（锁内克隆，用例断言按**次序**比而不是按「在场」比）。
    fn calls(h: &Harness) -> Vec<String> {
        lock_unpoisoned(&h.calls).clone()
    }

    /// 最小 HTTP/1.1 客户端：本批要的是「真走一遍 socket」。
    /// ✗ 不引客户端依赖（`Cargo.toml` 的生产/dev features 都不动）。
    /// ✓ 必须走运行时的异步腿：本用例是 `current_thread` 运行时，服务任务与用例共用一个线程，
    ///   同步 `read_to_string` 会把服务任务饿死（表现为用例挂死而不是断言失败）。
    /// 依据：`tower::oneshot` 路线拿不到 `ConnectInfo`，而 `peer_allowed` 与失败预算都从它取值
    ///   （`server` 侧夹具为此专门注入 extension，这里由真连接给出同一枚事实）。
    /// ✓ 一律带 `Connection: close`：服务端响应后关闭连接，读到底即响应完整，用例不会挂在流上。
    async fn http(
        addr: SocketAddr,
        method: &str,
        path: &str,
        extra: &[String],
        body: &str,
    ) -> String {
        let mut stream = tokio::net::TcpStream::connect(addr)
            .await
            .expect("运行中的服务必须可连");
        let head = format!(
            "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n{}\r\nContent-Length: {}\r\n\r\n{body}",
            extra.join("\r\n"),
            body.len()
        );
        stream
            .write_all(head.as_bytes())
            .await
            .expect("请求必须写得进去");
        let mut raw = String::new();
        stream
            .read_to_string(&mut raw)
            .await
            .expect("响应必须读得完");
        raw
    }

    /// 状态行的状态码。
    /// 依据：HTTP/1.1 状态行是「HTTP-Version SP Status-Code SP Reason-Phrase」三段
    ///   （RFC 9112 §6.1），⇒ 取第二段而不是第三段（第三段是措辞可变的 `OK`）。
    fn status_code(raw: &str) -> u16 {
        let line = raw.split("\r\n").next().unwrap_or_default();
        line.split_whitespace()
            .nth(1)
            .and_then(|code| code.parse().ok())
            .unwrap_or(0)
    }

    fn body_of(raw: &str) -> serde_json::Value {
        let body = raw.split_once("\r\n\r\n").map_or("", |(_, b)| b);
        serde_json::from_str(body).unwrap_or(serde_json::Value::Null)
    }

    /// 大小写不敏感取响应头。
    fn header_of(raw: &str, name: &str) -> String {
        let prefix = format!("{}:", name.to_ascii_lowercase());
        raw.lines()
            .take_while(|line| !line.is_empty())
            .find(|line| line.to_ascii_lowercase().starts_with(&prefix))
            .map(|line| line[prefix.len()..].trim().to_string())
            .unwrap_or_default()
    }

    /// 写请求的四条同源指纹头（口径见 `server::write_ok`）。
    fn write_headers(addr: SocketAddr) -> Vec<String> {
        vec![
            format!("Origin: http://{addr}"),
            "Content-Type: application/json".to_string(),
            "X-PeriTray-Request: 1".to_string(),
            "Sec-Fetch-Site: same-origin".to_string(),
        ]
    }

    /// 判据：`apply(enabled=true)` 成功后端口确实可连；再 `apply(enabled=false)` 后端口必须释放。
    /// 可证伪：只把 phase 改成 Running 而不真绑定 ⇒ 第一条 `connect` 转红；关闭臂不落意图位
    ///   或不发布终态 ⇒ 对应断言转红。
    /// ⚠ 「把手取走但不收尾监听任务」在本用例**不**转红（注入实测）：`apply(disable).await` 与
    ///   末次 `connect` 之间有让出点，被分离的监听任务仍会被轮询到结束并释放 socket ⇒
    ///   这一收尾判据由 `recheck_stops_the_service_when_the_bound_row_disappears` 钉住。
    /// ✓ 顺带钉住出口次序：Starting 广播 → 落盘意图 → `config-changed` → Running 广播
    ///   （顺序判据见 `Inner::start`）。
    #[tokio::test(flavor = "current_thread")]
    async fn apply_starts_and_stops_a_real_listener() {
        let h = harness(None);
        let st = h.sup.apply(enable_opts(free_port())).await.unwrap();
        assert_eq!(st.phase, LanPhase::Running);
        assert_eq!(st.error, None, "成功的启动不得留错误位");
        let addr = st.address.clone().expect("Running 必须给出地址");
        assert!(
            !addr.contains("://"),
            "address 口径是 ip:port（不带 scheme），实得 {addr}"
        );
        assert!(
            TcpStream::connect(addr.as_str()).is_ok(),
            "声明 Running 却连不上：{addr}"
        );
        assert_eq!(
            calls(&h),
            vec![
                format!("emit:{STATUS_EVENT}"),
                "commit:enabled".to_string(),
                format!("emit:{CONFIG_EVENT}"),
                format!("emit:{STATUS_EVENT}"),
            ],
            "落盘与广播的次序即启动序列的判据，改动次序必须先改判据"
        );
        let st2 = h
            .sup
            .apply(LanControlOptions {
                enabled: false,
                ..st.desired.clone()
            })
            .await
            .unwrap();
        assert_eq!(st2.phase, LanPhase::Stopped);
        assert_eq!(st2.address, None);
        assert!(!st2.desired.enabled, "用户的关闭动作要落进意图位");
        assert!(
            TcpStream::connect(addr.as_str()).is_err(),
            "关闭后端口必须释放：{addr}"
        );
        // 代际号停在中途不回卷也不无故递增：界面按它判弃，复位会让旧流认成新代
        assert_eq!(
            st2.generation, st.generation,
            "停服只清状态，不得改动代际号"
        );
    }

    /// 判据：端口被占 ⇒ `failed` 且**保留上次持久化意图的呈现口径**（错误码 port-in-use），
    ///   不自动换端口、不谎报 running、不落开启意图。
    /// 可证伪：删掉 `bind_failure` 的 `AddrInUse` 分支 ⇒ 错误码转红；把失败支改成 `Running`
    ///   或让失败支调 `commit_intent` ⇒ 对应断言转红；失败支顺手 `next_generation` ⇒ 代际断言转红。
    #[tokio::test(flavor = "current_thread")]
    async fn port_conflict_reports_failure_without_reallocating() {
        let holder = std::net::TcpListener::bind((LOOPBACK, 0)).expect("占用端口的绑定必须成功");
        let port = holder.local_addr().expect("占用端口可读").port();
        let h = harness(None);
        let st = h.sup.apply(enable_opts(port)).await.unwrap();
        assert_eq!(st.phase, LanPhase::Failed, "占用即失败，✗ 不得谎报 running");
        assert_eq!(
            st.error.as_ref().map(|e| e.code.clone()),
            Some("port-in-use".to_string()),
            "占用档必须是 port-in-use，实得 {:?}",
            st.error
        );
        assert_eq!(st.address, None, "失败时不得给出可访问地址");
        assert_eq!(st.generation, 0, "失败的启动不得消耗代际号");
        assert!(!st.desired.enabled, "绑定失败不得把开启意图记成已提交");
        assert!(
            !calls(&h).iter().any(|c| c == "commit:enabled"),
            "失败路径不得落盘 enabled=true，实得 {:?}",
            calls(&h)
        );
        // 占用者还活着 ⇒ 我们没碰它的 socket
        assert!(
            TcpStream::connect(("127.0.0.1", port)).is_ok(),
            "占用者必须仍持有该端口"
        );
        drop(holder);
    }

    /// 判据：关闭请求排队期间的「晚到的启动结果」**不得复活服务**。
    /// 可证伪：把绑定挪到消费任务之外并发推进 ⇒ 末态变成 Running，末态的 phase 断言转红；
    ///   把 `stop_current` 的取件改成只清状态不结束监听任务 ⇒ 端口断言转红。
    /// ⚠ 「关闭支按此刻有没有绑定行短路」单注进来是等价变异（实测不转红）：消费任务串行 ⇒
    ///   关闭动作取到锁时绑定行与监听把手必在同一批写入/清空（`start` 的落账、`stop_current`
    ///   的取件），短路条件与 `stop_current` 自带的空把手早退同真值。
    #[tokio::test(flavor = "current_thread")]
    async fn late_start_result_cannot_resurrect_a_stopped_generation() {
        let port = free_port();
        let h = harness(Some(Duration::from_millis(300)));
        let start = Arc::clone(&h.sup);
        let pending = tokio::spawn(async move { start.apply(enable_opts(port)).await.unwrap() });
        // 等界面读到 Starting = 消费任务已把启动取走、正停在注入的延迟里
        // （判据与预算见 `Harness::wait_starting`）
        h.wait_starting().await;
        let off = h.sup.apply(disable_opts()).await.unwrap();
        let on = pending.await.expect("启动任务必须返回");
        assert_eq!(
            on.phase,
            LanPhase::Running,
            "被延迟的那次启动自己看到的是成功"
        );
        assert_eq!(off.phase, LanPhase::Stopped);
        let st = h.sup.status();
        assert_eq!(
            st.phase,
            LanPhase::Stopped,
            "旧代际的启动结果不能复活服务，实得 {:?}",
            st.phase
        );
        assert!(!st.desired.enabled);
        assert_eq!(st.address, None);
        assert!(
            TcpStream::connect(("127.0.0.1", port)).is_err(),
            "排队后的关闭必须真正释放端口"
        );
    }

    /// 判据：会话在关停时被撤销 ⇒ 关停后 `verify` 全部失败、事件名额当场归零、端口不可连，
    ///   且槽位已摘（后续本机事件投不进旧代际）。
    /// 可证伪：删掉 `revoke_all` ⇒ `verify` 仍返回会话；删掉 `bus.shutdown()` ⇒ 订阅数不为 0；
    ///   删掉 `slot.clear()` ⇒ 摘槽断言转红。
    /// ⚠ 「把手柄取走但不收尾监听」在本用例不转红（`shutdown().await` 与 `connect` 之间有让出点），
    ///   该收尾判据的敏感用例见 `recheck_stops_the_service_when_the_bound_row_disappears`。
    /// ⚠ 「事件流结束」在本用例里按**名额计数**判而不是读流：`bus.shutdown()` 同步摘表，
    ///   这是可在关停返回的同一时刻判定的形态（不等 15 秒心跳）。
    #[tokio::test(flavor = "current_thread")]
    async fn shutdown_revokes_sessions_and_closes_streams() {
        // ✓ 注入记住码而不是让起服务去摸真实磁盘：本用例要走一次真登录，得有一枚可比对的口令，
        //   而本机 `data/lan_code.txt` 的实际形态随使用历史漂移（两档口径见 `code_store` 文件头，
        //   无码档起服 ⇒ 读腿回空串，本用例就没有码可登）。
        let h = harness_with_code(None, Some(Stored::Custom("Ab3_-9".to_string())));
        let st = h.sup.apply(enable_opts(free_port())).await.unwrap();
        let addr: SocketAddr = st
            .address
            .clone()
            .expect("Running 必须给出地址")
            .parse()
            .expect("address 口径必须可解析");
        let auth = h.sup.auth().expect("运行中的服务必须有认证器");
        let code = lock_unpoisoned(&auth).access_code();
        assert!(code == "Ab3_-9", "注入的记住码必须就是起服后的生效码");
        // ① 真走一次 HTTP 登录：证明「起了服务 + 真接受了连接」，而不只是端口能握上
        let resp = http(
            addr,
            "POST",
            "/api/v1/session",
            &write_headers(addr),
            &format!("{{\"code\":\"{code}\"}}"),
        )
        .await;
        assert_eq!(
            status_code(&resp),
            200,
            "正确访问码必须换到会话，实得 {resp}"
        );
        let csrf = body_of(&resp)["csrf_token"]
            .as_str()
            .expect("会话响应必须带 csrf_token")
            .to_string();
        let cookie = header_of(&resp, "set-cookie");
        let token = cookie
            .split(';')
            .next()
            .unwrap_or_default()
            .split_once('=')
            .map(|(_, v)| v.to_string())
            .expect("响应必须带会话 Cookie");
        // ② 订阅一格事件流名额（与端点同一入口），并在关停前取走总线句柄
        let bus = {
            let mut grabbed = None;
            h.slot.with(|installed| grabbed = Some(installed.clone()));
            grabbed.expect("成功启动必须把本代际总线装进槽位")
        };
        bus.subscribe(&token).expect("首格订阅必须拿到名额");
        assert_eq!(bus.subscriber_count(), 1);
        assert_eq!(h.sup.status().client_count, 1, "名额要能在状态里看见");
        // ③ 关停
        let after = h.sup.shutdown().await;
        assert_eq!(after.phase, LanPhase::Stopped);
        assert_eq!(after.address, None);
        assert_eq!(after.client_count, 0, "关停后状态里的名额必须归零");
        // ✓ `Session` 刻意不 derive `Debug`/`PartialEq`（token 与 csrf 不进 `{:?}`），
        //   所以这一判走 `is_none()` 而不是 `assert_eq!`——✗ 不得为断言给会话加派生。
        assert!(
            lock_unpoisoned(&auth).verify(&token, &csrf, true).is_none(),
            "关停必须撤销会话，✗ 不得留一条已认证却无人管的流"
        );
        assert_eq!(lock_unpoisoned(&auth).alive_count(), 0);
        // ✓ 名额在关停返回的那一刻已经是 0（不等心跳、不等流析构）
        assert_eq!(bus.subscriber_count(), 0, "订阅表必须在关停返回前整排摘掉");
        let mut installed = false;
        h.slot.with(|_| installed = true);
        assert!(
            !installed,
            "关停必须先摘槽：摘槽后到达的本机事件才投不进旧代际"
        );
        assert!(
            TcpStream::connect(addr).is_err(),
            "关停后端口必须释放：{addr}"
        );
        assert!(
            h.sup.status().desired.enabled,
            "进程退出的关停不得改写用户的开启意图（下次开机仍要按它恢复）"
        );
    }

    /// 判据：`apply(disable)` 走的是优雅关停腿（`stop_current` 第 ⑤ 步在 `GRACEFUL_SHUTDOWN_MS`
    ///   之内自己结束），✗ 不是「等满超时再 `abort`」的兜底腿——通知有没有送达换算成整趟耗时
    ///   判，✗ 不去读日志、也不给生产腿加计时钩子。
    /// ✓ 耗时上界之外还要钉**窗口内该落账的可观察事实**：会话已撤销（第 ③ 步）、名额归零
    ///   （第 ④ 步）、端口真的释放（第 ⑤ 步）、终态 `Stopped` 且地址与错误位已清、意图位落
    ///   `false`——只判 `is_ok()` 时「根本没走关停、直接快速失败」与「等满超时再 `abort`」两种
    ///   形态都能蒙过去（AGENTS：判据要能在未修复的码上失败）。
    /// 可证伪（两支注入实测）：摘掉 `stop_current` 里的 `notify.notify_one()` ⇒ 优雅腿收不到
    ///   通知 ⇒ 只能等满上界再 abort ⇒ 耗时那一档转红；把 `apply_now` 的关闭支改成跳过
    ///   `stop_current` 直接 publish ⇒ 整趟 0.01s 就返回（旧的 `is_ok()` 判据照样绿），
    ///   首红落在地址那一档，名额 / 会话 / 端口三档随后同样转红。
    /// 依据：兜底那一档的下界就是常量 `GRACEFUL_SHUTDOWN_MS` = 2000ms，阈值取其一半 ⇒ 慢侧
    ///   必然 ≥2 倍于阈值、快侧实测 0.2ms 量级远低于阈值，两侧之间不存在负载误判的中间带。
    /// ✗ 不得用 `sleep` 赌它「大概跑完了」——通知腿的耗时判据会被固定睡眠直接抹平。
    /// ✗ 也不得开 `start_delay`：那是给晚到启动结果准备的注入，会让本用例量到的不再是
    ///   「通知腿」这件事。
    #[tokio::test(flavor = "current_thread")]
    async fn disable_completes_inside_the_graceful_window() {
        // ✓ 注入记住码：本用例要先造出一格会话，而真实磁盘形态随使用历史漂移（两档口径见
        //   `code_store` 文件头），无码档下没有可比对的口令可登。
        let h = harness_with_code(None, Some(Stored::Custom("Ab3_-9".to_string())));
        let st = h.sup.apply(enable_opts(free_port())).await.unwrap();
        let addr = st.address.clone().expect("Running 必须给出地址");
        let auth = h.sup.auth().expect("运行中的服务必须有认证器");
        // ✓ 关停前先造出「可被关掉的东西」：会话一格 + 名额一格，并当场钉住非零——否则末态的
        //   `0` 可以是「从来没订上」，那三档断言就是恒真。
        let session = lock_unpoisoned(&auth)
            .try_login("127.0.0.1:54321", "Ab3_-9")
            .expect("注入的记住码必须登得上会话");
        let bus = {
            let mut grabbed = None;
            h.slot.with(|installed| grabbed = Some(installed.clone()));
            grabbed.expect("成功启动必须把本代际总线装进槽位")
        };
        bus.subscribe(&session.token).expect("首格订阅必须拿到名额");
        assert_eq!(h.sup.status().client_count, 1, "关停前的名额要在状态里可见");
        assert_eq!(
            lock_unpoisoned(&auth).alive_count(),
            1,
            "关停前的会话要在场"
        );
        let graceful = Duration::from_millis(Limits::GRACEFUL_SHUTDOWN_MS);
        let probe = graceful / 2;
        let began = std::time::Instant::now();
        // 断言的是「整趟在阈值内返回」，即 `!elapsed()`：假时钟会让 axum 那条真实 IO 腿
        // 永不结束，故只挂一层真实计时器包住整趟，不做自动推进。
        let outcome = tokio::time::timeout(probe, h.sup.apply(disable_opts())).await;
        let elapsed = began.elapsed();
        let off = match outcome {
            Ok(res) => res.expect("关闭命令必须回执"),
            Err(_) => panic!("关闭整趟耗时 {elapsed:?}，已越过 {probe:?} ⇒ 优雅腿未被叫醒"),
        };
        assert_eq!(
            off.phase,
            LanPhase::Stopped,
            "用户关闭的终态是 Stopped，不是失败档"
        );
        assert_eq!(off.error, None, "用户关闭不是失败，✗ 不得留错误位");
        assert_eq!(off.address, None, "关停返回前任何一次读数都不得再给出地址");
        assert!(
            !off.desired.enabled,
            "用户的关闭动作要落意图位，✗ 不得只停内存腿"
        );
        assert_eq!(
            off.client_count, 0,
            "名额要在关停返回的那一刻已是 0（不等心跳），整趟耗时 {elapsed:?}"
        );
        assert_eq!(bus.subscriber_count(), 0, "订阅表必须整排摘掉");
        // ✓ `Session` 刻意不 derive `Debug`/`PartialEq`（token 不进 `{:?}`），故走 `is_none()`
        assert!(
            lock_unpoisoned(&auth)
                .verify(&session.token, &session.csrf, true)
                .is_none(),
            "会话必须随优雅关停撤销，✗ 不得留一条已认证却无人管的流"
        );
        assert_eq!(
            lock_unpoisoned(&auth).alive_count(),
            0,
            "撤销要落到会话表计数"
        );
        assert!(
            TcpStream::connect(addr.as_str()).is_err(),
            "端口在阈值内真的释放才算走了优雅腿，{addr} 仍可连 ⇒ 快速失败冒充了关停"
        );
    }

    /// 判据：复核发现绑定行不在表里 ⇒ 停服务 + `failed("interface-gone")`，端口与槽位一起收掉，
    ///   ✗ 不把地址换成别的网卡、
    ///   ✗ 不改写用户的开启意图、
    ///   ✗ 不消耗代际号。
    /// 可证伪：删掉失效支的 `stop_current` ⇒ 端口与摘槽断言转红；把 `Failed` 写成 `Stopped`
    ///   或不落 `interface-gone` ⇒ phase / error 两断言转红；失效支顺手 `desired.enabled=false`
    ///   ⇒ 意图断言转红；把监听把手取走不收尾 ⇒ 只有本案的端口断言转红（判定与断言之间没有
    ///   让出点，被分离的监听任务不会被轮询到结束）。
    /// ⚠ 超时档的 `abort` 支不在本案覆盖内：回环上的监听在 `GRACEFUL_SHUTDOWN_MS` 内自己结束，
    ///   用例造不出「不肯结束」的监听任务 ⇒ 长连接拖住优雅关停的真实时序留真机核对。
    /// ⚠ 喂给判定的是现成的表而不是真枚举结果：真实表取决于跑测试的机器有几块网卡，
    ///   按它断言就成了环境依赖（取数腿的判据在 `Inner::recheck`）。
    #[tokio::test(flavor = "current_thread")]
    async fn recheck_stops_the_service_when_the_bound_row_disappears() {
        let port = free_port();
        let h = harness(None);
        let st = h.sup.apply(enable_opts(port)).await.unwrap();
        let addr = st.address.clone().expect("Running 必须给出地址");
        let bound = h.sup.inner.running_bound().expect("Running 必须有绑定行");
        h.sup
            .inner
            .judge_recheck(&bound, &[row("wifi-1", "192.168.1.42")])
            .await;
        let after = h.sup.status();
        assert_eq!(
            after.phase,
            LanPhase::Failed,
            "接口消失要报失败而不是静默停服"
        );
        assert_eq!(
            after.error.as_ref().map(|e| e.code.clone()),
            Some("interface-gone".to_string()),
            "实得 {:?}",
            after.error
        );
        assert_eq!(
            after.address, None,
            "失效后不得给出任何地址，✗ 更不得换一块网卡继续"
        );
        assert_eq!(after.generation, st.generation, "关停腿不得消耗代际号");
        assert!(
            after.desired.enabled,
            "接口消失不是用户的关闭动作，意图位必须留着"
        );
        assert!(
            TcpStream::connect(addr.as_str()).is_err(),
            "复核关停必须释放端口：{addr}"
        );
        let mut installed = false;
        h.slot.with(|_| installed = true);
        assert!(!installed, "复核关停同样要先摘槽");
    }

    /// 判据：监听任务自灭（把手已完成而绑定行还在）⇒ tick 的对账腿落 `failed("listener-ended")`、
    ///   清空地址、摘槽、名额归零，✗ 不得停留在 Running、
    ///   ✗ 不得改写用户的开启意图。
    /// 可证伪：把 `Inner::reconcile_serve` 的判定改成恒早退 ⇒ 相位与错误码两条断言转红；
    ///   tick 分支漏接这枚对账由末尾的**调用点文本**断言兜住——上界
    ///   `Limits::INTERFACE_RECHECK_MS` = 5 秒，用例预算内等不到真 tick，只调函数证不了生产跑得到它。
    /// ⚠ 开头那次「健康态」对账钉的是反向：句柄未完成时对账腿必须什么都不改。
    #[tokio::test(flavor = "current_thread")]
    async fn tick_reconciles_a_self_terminated_serve_task() {
        let port = free_port();
        let h = harness(None);
        let st = h.sup.apply(enable_opts(port)).await.unwrap();
        let addr = st.address.clone().expect("Running 必须给出地址");
        let actor = Arc::clone(&h.sup.inner);
        actor.reconcile_serve().await;
        let alive = h.sup.status();
        assert_eq!(
            alive.phase,
            LanPhase::Running,
            "监听任务还活着时对账腿不得改状态"
        );
        assert_eq!(alive.address.as_deref(), Some(addr.as_str()));
        // 注入「监听任务已经没了、状态位没人改」这一终态
        actor.inject_finished_serve().await;
        actor.reconcile_serve().await;
        let after = h.sup.status();
        assert_eq!(
            after.phase,
            LanPhase::Failed,
            "监听任务自灭后必须掉回失败态，实得 {:?}",
            after.phase
        );
        assert_eq!(
            after.error.as_ref().map(|e| e.code.clone()),
            Some("listener-ended".to_string()),
            "自灭档必须是 listener-ended，实得 {:?}",
            after.error
        );
        assert_eq!(after.address, None, "失败态不得再给出可访问地址");
        assert_eq!(after.generation, st.generation, "对账腿不得消耗代际号");
        assert!(
            after.desired.enabled,
            "监听任务自灭不是用户的关闭动作，意图位必须留着"
        );
        assert_eq!(after.client_count, 0, "对账关停必须让名额归零");
        let mut installed = false;
        h.slot.with(|_| installed = true);
        assert!(!installed, "对账关停同样要先摘槽");
        // ⚠ 本句钉的是注入器的卫生（哨兵没占着端口、真任务确实落地），不是对账腿的覆盖：
        //   `inject_finished_serve` 在 `reconcile_serve()` 之前就把真监听任务摘走并 abort
        //   落地，socket 早于对账腿释放。
        // ✗ 不得据此判「对账腿释放了端口」——端口事实只在
        //   `recheck_stops_the_bound_row_disappears` 那支钉（那里的句柄一直留在 `rt.serve` 里）。
        assert!(
            TcpStream::connect(addr.as_str()).is_err(),
            "对账后端口必须释放：{addr}"
        );
        // ✓ 调用点文本钉：`Inner::tick_once` 里必须真挂着这枚对账腿（漏接时上面的绿只是用例
        //   自己调的功劳）；整趟推进挂在 `run` 的 ticker 分支上由
        //   `tick_rechecks_the_bound_row_after_reconciling` 末尾钉。
        // 依据：检索串按两段拼出，✗ 不得写成整串字面量——字面量本身就躺在这一行里，
        //   `include_str!` 会把自己算作命中（注入实测：删掉 tick 里的调用仍然绿）。
        let wired = concat!("self.reconcile_serve", "().await;");
        assert!(
            include_str!("runtime.rs").contains(wired),
            "tick 腿漏接对账 ⇒ 生产里这条判定永不运行"
        );
    }

    /// 判据：一次 tick 的两腿都要在场，且**对账排在枚举之前**——`reconcile_serve` 有
    ///   `tick_reconciles_a_self_terminated_serve_task` 钉，本用例钉另一腿：网卡表里查不到
    ///   绑定行就要停服并落 `failed("interface-gone")`。
    /// 可证伪（注入实测）：删掉 `Inner::tick_once` 的复核腿 ⇒ 第 ② 段的相位断言以「实得
    ///   Running」转红；把两腿调换次序 ⇒ 第 ③ 段的错误码断言以 `interface-gone` 转红（对账腿
    ///   先清掉绑定行才轮得到枚举，反过来就是枚举抢在前）；摘掉 `run` 对 `tick_once` 的调用 ⇒
    ///   末尾的调用点文本钉转红。
    /// ✓ 表由 `inject_recheck_rows` 给出，✗ 不得让用例去调真 `network::enumerate`：真表取决于
    ///   跑测试的机器有几块网卡（判据见 `Inner::recheck_rows`）。
    /// ⚠ 第 ① 段是反向格：注入的表**含**绑定行时整趟 tick 必须什么都不改，否则第 ② 段的红
    ///   可以是「注入器恒判失效」。
    #[tokio::test(flavor = "current_thread")]
    async fn tick_rechecks_the_bound_row_after_reconciling() {
        let port = free_port();
        let h = harness(None);
        let st = h.sup.apply(enable_opts(port)).await.unwrap();
        let addr = st.address.clone().expect("Running 必须给出地址");
        let bound = h.sup.inner.running_bound().expect("Running 必须有绑定行");
        let actor = Arc::clone(&h.sup.inner);
        // ① 绑定行还在表里 ⇒ 整趟 tick 不得动服务
        actor.inject_recheck_rows(vec![bound.clone()]);
        actor.tick_once().await;
        let alive = h.sup.status();
        assert_eq!(
            alive.phase,
            LanPhase::Running,
            "网卡还在时 tick 不得停服，实得 {:?}",
            alive.phase
        );
        assert_eq!(alive.address.as_deref(), Some(addr.as_str()));
        assert_eq!(alive.error, None, "健康态不得落错误位");
        // ② 绑定行不在表里 ⇒ 复核腿走关停并落 interface-gone
        actor.inject_recheck_rows(vec![row("wifi-1", "192.168.1.42")]);
        actor.tick_once().await;
        let after = h.sup.status();
        assert_eq!(
            after.phase,
            LanPhase::Failed,
            "tick 漏接复核腿 ⇒ 网卡消失无人自愈，实得 {:?}",
            after.phase
        );
        assert_eq!(
            after.error.as_ref().map(|e| e.code.clone()),
            Some("interface-gone".to_string()),
            "实得 {:?}",
            after.error
        );
        assert_eq!(after.address, None, "失败态不得再给出可访问地址");
        assert_eq!(after.generation, st.generation, "tick 复核不得消耗代际号");
        assert!(
            after.desired.enabled,
            "接口消失不是用户的关闭动作，意图位必须留着"
        );
        assert_eq!(after.client_count, 0, "tick 复核关停必须让名额归零");
        assert!(
            TcpStream::connect(addr.as_str()).is_err(),
            "tick 复核关停必须释放端口：{addr}"
        );
        // ③ 次序格：监听任务已灭 + 表里也没有绑定行 ⇒ 只能落对账腿那一档
        let h2 = harness(None);
        let on = h2.sup.apply(enable_opts(free_port())).await.unwrap();
        assert_eq!(on.phase, LanPhase::Running);
        let both = Arc::clone(&h2.sup.inner);
        both.inject_recheck_rows(vec![row("wifi-1", "192.168.1.42")]);
        both.inject_finished_serve().await;
        both.tick_once().await;
        let ordered = h2.sup.status();
        assert_eq!(ordered.phase, LanPhase::Failed);
        assert_eq!(
            ordered.error.as_ref().map(|e| e.code.clone()),
            Some("listener-ended".to_string()),
            "对账腿要排在枚举之前，抢序就换成了 interface-gone，实得 {:?}",
            ordered.error
        );
        // ✓ 调用点文本钉：`run` 的 ticker 分支必须真挂上这一趟推进（上面的绿只证明函数被
        //   直调时对得，不证明生产跑得到它；检索串按两段拼出，判据见
        //   `tick_reconciles_a_self_terminated_serve_task` 末尾）。
        let wired = concat!("inner.tick_once", "().await;");
        assert!(
            include_str!("runtime.rs").contains(wired),
            "tick 分支漏接整趟推进 ⇒ 两条腿在生产里永不运行"
        );
    }

    /// 判据：消费任务被弄死（模拟 actor panic）后 `status()` 不再交 `Running`——读路径改判支
    ///   落 `failed("actor-gone")`、清空地址、保留意图位，且重复读值幂等；正常 `shutdown()`
    ///   之后 `phase` 必须仍是 `Stopped`，✗ 不得被改判成 `actor-gone`。
    /// 可证伪（两支注入实测）：摘掉 `Inner::peek` 的改判支 ⇒ 首条断言以「实得 Running」转红；
    ///   删掉谓词的相位支 ⇒ 进程以 `STATUS_STACK_OVERFLOW`（0xc00000fd）中止——自调成环，
    ///   比断言失败更硬，见 `Runtime::actor_needs_flagging` 的依据行。
    /// ⚠ actor 已死 ⇒ 监听 socket 无人收尾，端口留在原地：本用例断言的是状态位诚实，
    ///   ✗ 不读端口——读路径不做网络收尾是纪律 1 与纪律 6 的既有口径。
    #[tokio::test(flavor = "current_thread")]
    async fn status_stops_lying_after_actor_death() {
        let h = harness(None);
        let st = h.sup.apply(enable_opts(free_port())).await.unwrap();
        assert_eq!(st.phase, LanPhase::Running);
        assert!(
            st.address.is_some(),
            "Running 必须给出地址，否则中段断言可以是「从来没报过」"
        );
        h.sup.inner.inject_dead_actor().await;
        let after = h.sup.status();
        assert_eq!(
            after.phase,
            LanPhase::Failed,
            "actor 终止后状态位不得再交 Running，实得 {:?}",
            after.phase
        );
        assert_eq!(
            after.error.as_ref().map(|e| e.code.clone()),
            Some("actor-gone".to_string()),
            "actor 终止档必须是 actor-gone，实得 {:?}",
            after.error
        );
        assert_eq!(after.address, None, "失败态不得再给出可访问地址");
        assert!(
            after.desired.enabled,
            "actor 异常终止不是用户的关闭动作，意图位必须留着"
        );
        let again = h.sup.status();
        assert_eq!(again.phase, LanPhase::Failed, "重复读值必须幂等");
        assert_eq!(again.error, after.error, "重复读值不得改写错误位");
        // 正常收尾保护：干净停机后句柄同样「已完成」，谓词按相位挡住改判
        let h2 = harness(None);
        let on = h2.sup.apply(enable_opts(free_port())).await.unwrap();
        assert_eq!(on.phase, LanPhase::Running);
        let stopped = h2.sup.shutdown().await;
        assert_eq!(stopped.phase, LanPhase::Stopped);
        let st2 = h2.sup.status();
        assert_eq!(
            st2.phase,
            LanPhase::Stopped,
            "正常停机不得被 actor 改判支说成异常失败"
        );
        assert_eq!(st2.error, None, "正常停机不得留错误位");
    }

    /// 判据：`bind_failure` 的两档定性——占用与其余错误必须分开。
    /// 可证伪：删掉 `AddrInUse` 分支 ⇒ 第一条转红；把兜底档改成 `port-in-use` ⇒ 第二条转红。
    #[test]
    fn bind_failure_splits_port_conflict_from_address_failure() {
        let in_use = std::io::Error::new(std::io::ErrorKind::AddrInUse, "busy");
        assert_eq!(bind_failure(&in_use).code, "port-in-use");
        for kind in [
            std::io::ErrorKind::Other,
            std::io::ErrorKind::PermissionDenied,
            std::io::ErrorKind::InvalidInput,
        ] {
            let err = bind_failure(&std::io::Error::new(kind, "x"));
            assert_eq!(err.code, "interface-gone", "{kind:?} 不得归到占用档");
        }
    }

    /// 判据：复核比对要求 `id` 与 `address` **同时**命中同一行——地址换到别的网卡即判失效。
    /// ✓ 放宽方向同样要钉住：`name` / `metric` / `prefix_len` / `physical` 任一枚（乃至同时）
    ///   漂移仍判「仍在」是**有意的放宽**，✗ 不得为了「多比一列更保险」把它改严——四枚的
    ///   漂移理由见 `still_bound` 头（改严就是把一次路由度量抖动换算成一次停服）。
    /// 可证伪：把 `still_bound` 的 `row.id == bound.id` 删掉 ⇒ 第二条转红（迁接口的形态被
    ///   判成健康）；把 `row.address` 比较删掉 ⇒ 第三条转红；给 `still_bound` 再补任一列的
    ///   比对 ⇒ 该列那一格转红（一次补四列则五枚放宽格全转红）。
    #[test]
    fn recheck_compares_the_same_adapter_not_just_the_address() {
        let bound = row("eth-0", "192.168.1.10");
        assert!(
            still_bound(&[row("wifi-1", "192.168.1.42"), bound.clone()], &bound),
            "地址仍在选定网卡上即健康"
        );
        assert!(
            !still_bound(&[row("wifi-1", "192.168.1.10")], &bound),
            "同一地址配到别的网卡上必须判失效，✗ 不得算成健康"
        );
        assert!(
            !still_bound(&[row("eth-0", "192.168.1.42")], &bound),
            "同一网卡换了地址必须判失效"
        );
        assert!(!still_bound(&[], &bound), "网卡表为空必须判失效");
        // ✓ 放宽方向逐枚单改：只喂「整行一起改」的一格会让「只比了其中某一列」的改严漏网
        let renamed = LanInterface {
            name: "WLAN 2".to_string(),
            ..bound.clone()
        };
        assert!(
            still_bound(&[renamed], &bound),
            "界面名漂移只影响显示，✗ 不得停掉在用服务"
        );
        let remetric = LanInterface {
            metric: bound.metric + 100,
            ..bound.clone()
        };
        assert!(
            still_bound(&[remetric], &bound),
            "路由度量抖动只参与默认档选路，碰不到已建立的监听"
        );
        let remarked = LanInterface {
            prefix_len: 16,
            ..bound.clone()
        };
        assert!(
            still_bound(&[remarked], &bound),
            "改掩码不改绑定地址，准入口径在 `network::peer_allowed`"
        );
        let devirtualized = LanInterface {
            physical: false,
            ..bound.clone()
        };
        assert!(
            still_bound(&[devirtualized], &bound),
            "`physical` 只是默认档选路的原料，不是存续条件"
        );
        // 四枚同时漂移仍判「仍在」：逐枚单改之外的整行形态
        let all_drifted = LanInterface {
            name: "WLAN 2".to_string(),
            metric: bound.metric + 100,
            prefix_len: 16,
            physical: false,
            ..bound.clone()
        };
        assert!(
            still_bound(&[all_drifted], &bound),
            "四枚放宽列一起漂移仍必须在用，只有 id/address 才判失效"
        );
    }

    /// 判据：访问码两条委托腿在 `Supervisor` 层只做句柄克隆、出锁后才摸 `LAN_AUTH`——
    ///   轮换回的新码必须与从 `sup.auth()`（起服代际的认证器）读到的码**同一枚**。
    /// ✗ 不得只断言「返回非空」了事——那对「委托对象取错」（摸了另一枚 `AuthManager`）
    ///   完全失明，必须与 `sup.auth()` 的读值配对才钉住委托目标。
    /// ✓ 两档口径同 `Supervisor::access_code` 文档：未起服 ⇒ 两腿都 `None`（① 无句柄与
    ///   ② 有句柄无码合并档）；起服后读腿轮换前回记住的码、轮换后回新码。
    /// 可证伪（注入实测）：把 `Inner::auth_handle` 体改成恒回 `None` ⇒ 本条起服档转红。
    #[tokio::test(flavor = "current_thread")]
    async fn access_code_legs_delegate_to_the_live_auth() {
        let h = harness_with_code(None, Some(Stored::Custom("Ab3_-9".to_string())));
        // ✓ 本用例一律 `assert!` + 静态文案：`assert_eq` / `assert_ne` 失败会把两侧值打进
        //   panic 输出，而 `Option<String>` 的两侧里就可能有访问码明文 ⇒ 码不得进测试日志
        //   （`auth.rs` / `server.rs` 同口径）。
        assert!(
            h.sup.access_code().is_none(),
            "未起服（拿不到认证器句柄）⇒ 读腿必须回 None"
        );
        assert!(
            h.sup.rotate_access_code().is_none(),
            "未起服 ⇒ 重置腿同样回 None，不得凭空发码"
        );
        let st = h.sup.apply(enable_opts(free_port())).await.unwrap();
        assert_eq!(st.phase, LanPhase::Running);
        assert!(
            h.sup.access_code().as_deref() == Some("Ab3_-9"),
            "起服后读腿必须回注入的那枚记住码"
        );
        let fresh = h
            .sup
            .rotate_access_code()
            .expect("起服且随机源可用 ⇒ 重置必须发得出码");
        assert!(!fresh.is_empty(), "Some 档不得是空串");
        assert!(fresh != "Ab3_-9", "重置必须换发不同的码");
        let auth = h.sup.auth().expect("运行中的服务必须有认证器");
        assert!(
            lock_unpoisoned(&auth).access_code() == fresh,
            "轮换回的码必须与起服代际认证器里的同一枚（委托对象取错即本条转红）"
        );
        assert!(
            h.sup.access_code().as_deref() == Some(fresh.as_str()),
            "轮换后读腿必须返回新码"
        );
    }

    /// 判据：起服务时把磁盘形态交给认证器——注入 `Stored::Custom(c)` ⇒ 生效码就是 `c`；
    ///   注入无码档 ⇒ 读码腿回 `None`（无码档没有「生效码」这件事，命令层据此不把任何码上屏）。
    /// ✓ 断言用 `assert!` 而非 `assert_eq`：后者的失败输出会带上码值（口径见
    ///   `access_code_legs_delegate_to_the_live_auth`）。
    /// 可证伪：把 `AuthManager::from_stored` 的第三参数写死 `Stored::Open` ⇒ 第一条转红
    ///   （记住的码失效）；写死 `Stored::Custom` 一类的有码形态 ⇒ 第二条转红
    ///   （无码档冒出一枚码上屏）。
    #[tokio::test(flavor = "current_thread")]
    async fn stored_code_is_applied_when_starting() {
        let h = harness_with_code(None, Some(Stored::Custom("Ab3_-9".to_string())));
        let st = h.sup.apply(enable_opts(free_port())).await.unwrap();
        assert_eq!(st.phase, LanPhase::Running);
        assert!(
            h.sup.access_code().as_deref() == Some("Ab3_-9"),
            "记住的码必须是起服后的生效码"
        );
        let o = harness_with_code(None, Some(Stored::Open));
        let st2 = o.sup.apply(enable_opts(free_port())).await.unwrap();
        assert_eq!(st2.phase, LanPhase::Running);
        assert!(
            o.sup.access_code().is_none(),
            "无码档不得有任何码经读码腿流向上屏"
        );
    }

    /// 判据：起服全程（第一趟读盘之后、句柄落账之前）改访问码 ⇒ 刚落账的这一代必须装着新码起线，
    ///   并按「换码」的同一档处置摘掉本代际订阅行。
    /// ✓ 用例必须先证明「命令腿确实落空」（窗口里读码腿回 `None`）——少了这一档就分不清
    ///   「对账腿补上了」与「命令腿本来就命中了在跑的代际」，判据对被测机制失明。
    /// 可证伪（注入实测）：摘掉 `Inner::start` 落账后的 `reconcile_stored_code` 一腿 ⇒
    ///   「新码已在认证器」与「订阅行已摘」两档转红（认证器还是旧码、旧流还活着）；
    ///   把 `Inner::start` 的停放支整块摘掉（闸门永不进站）⇒ 等待腿在预算内转红而不是挂死
    ///   （判据见 `Harness::wait_parked`）。
    #[tokio::test(flavor = "current_thread")]
    async fn access_code_change_during_startup_lands_on_new_generation() {
        let port = free_port();
        let h = harness_with_code(None, Some(Stored::Custom("old-123456".to_string())));
        h.sup.inner.park_before_publish();
        let start = Arc::clone(&h.sup);
        let pending = tokio::spawn(async move { start.apply(enable_opts(port)).await.unwrap() });
        // 到站 = 「消费任务停在落账前」+「界面已读到 Starting」+「总线已入槽」三档同时成立
        let bus = h.wait_parked().await;
        let first = bus.subscribe("dev-a").expect("落账前订阅必须拿到名额");
        assert!(
            h.sup.access_code().is_none(),
            "落账前句柄不可见 ⇒ 读码腿必须回 None（不在场就是没演出缺陷）"
        );
        // 命令层的真实次序：文件先落（改写注入的磁盘形态），内存腿随后——此刻必然落空
        h.sup
            .inner
            .inject_disk_form(Stored::Custom("new-654321".to_string()));
        h.sup.set_access_code("new-654321".to_string());
        h.release_parked();
        let st = pending.await.expect("启动任务必须返回");
        assert_eq!(st.phase, LanPhase::Running);
        assert!(
            h.sup.access_code().as_deref() == Some("new-654321"),
            "落账后的对账腿必须把窗口里改的码补装进新代际"
        );
        assert_eq!(
            bus.subscriber_count(),
            0,
            "补装即换码 ⇒ 本代际订阅行要一起摘掉"
        );
        assert!(first.is_closed(), "旧流必须立即结束，✗ 不得等心跳");
    }

    /// 判据：起服全程切无码档 ⇒ 刚落账的这一代必须松开门禁，且**不摘**订阅行
    ///   （两档不对称的判据在 `AuthManager::set_open` 头上）。
    /// ✓ 无码档的 `access_code()` 与「有码却拿不到句柄」同形（都是 `None`）⇒ 断言必须读认证器的
    ///   `code_required`，✗ 不得只读码腿了事。
    /// 可证伪（注入实测）：摘掉落账后的 `reconcile_stored_code` 一腿 ⇒ `code_required` 那条转红
    ///   （新代际还在要旧码）。
    #[tokio::test(flavor = "current_thread")]
    async fn open_mode_change_during_startup_lands_on_new_generation() {
        let port = free_port();
        let h = harness_with_code(None, Some(Stored::Custom("old-123456".to_string())));
        h.sup.inner.park_before_publish();
        let start = Arc::clone(&h.sup);
        let pending = tokio::spawn(async move { start.apply(enable_opts(port)).await.unwrap() });
        let bus = h.wait_parked().await;
        let first = bus.subscribe("dev-a").expect("落账前订阅必须拿到名额");
        assert!(
            h.sup.access_code().is_none(),
            "落账前句柄不可见 ⇒ 读码腿必须回 None（不在场就是没演出缺陷）"
        );
        h.sup.inner.inject_disk_form(Stored::Open);
        h.sup.set_open();
        h.release_parked();
        let st = pending.await.expect("启动任务必须返回");
        assert_eq!(st.phase, LanPhase::Running);
        let auth = h.sup.auth().expect("运行中的服务必须有认证器");
        assert!(
            !lock_unpoisoned(&auth).code_required(),
            "落账后的对账腿必须把无码档补装进新代际"
        );
        assert!(
            lock_unpoisoned(&auth).access_code().is_empty(),
            "无码档不得留一枚还能上屏的码"
        );
        assert_eq!(
            bus.subscriber_count(),
            1,
            "放宽门禁不是换码 ⇒ ✗ 不得把在跑的订阅行一并摘掉"
        );
        assert!(!first.is_closed(), "无码档补装后旧流必须还活着");
    }

    /// 判据：起服窗口内没改过档 ⇒ 对账腿整腿跳过，正在推流的订阅行不得被白摘一遍。
    /// 依据：跳过判据比的是两趟读盘的磁盘形态（判据见 `Inner::reconcile_stored_code`），本用例
    ///   在窗口里订上一格、期间不动盘 ⇒ 名额与旧流就是「对账腿没动手」的可观察事实。
    /// 可证伪（注入实测）：删掉 `reconcile_stored_code` 的同档早退 ⇒ 名额与旧流两条断言转红。
    #[tokio::test(flavor = "current_thread")]
    async fn startup_without_code_change_keeps_live_subscribers() {
        let port = free_port();
        let h = harness_with_code(None, Some(Stored::Custom("old-123456".to_string())));
        h.sup.inner.park_before_publish();
        let start = Arc::clone(&h.sup);
        let pending = tokio::spawn(async move { start.apply(enable_opts(port)).await.unwrap() });
        let bus = h.wait_parked().await;
        let first = bus.subscribe("dev-a").expect("落账前订阅必须拿到名额");
        // 窗口内不动盘 ⇒ 直接放行：本用例要判的是「两趟读盘同档 ⇒ 对账腿整腿跳过」
        h.release_parked();
        let st = pending.await.expect("启动任务必须返回");
        assert_eq!(st.phase, LanPhase::Running);
        assert!(
            h.sup.access_code().as_deref() == Some("old-123456"),
            "盘上没改档 ⇒ 装配时装进去的码照旧生效"
        );
        assert_eq!(bus.subscriber_count(), 1, "没有发生的换码不得摘掉订阅行");
        assert!(!first.is_closed(), "旧流必须继续存活到下一次真正的收尾");
    }

    /// 判据：起服窗口里第二趟读盘「说不清」（模拟非 `NotFound` 的 IO 失败）⇒ 对账腿整腿跳过，
    ///   刚落账这一代保持装配那一趟装进去的要码档，✗ 不得把「读不出来」折成无码档把门卸掉。
    /// 可证伪（注入实测）：把 `reconcile_stored_code` 的 None 早退支摘掉、让 `unwrap_or(Stored::Open)`
    ///   顶上 ⇒ `code_required` 与「码还在」两条断言转红（认证器被降成无码、已装好的口令凭空卸掉）。
    #[tokio::test(flavor = "current_thread")]
    async fn unreadable_reconcile_read_keeps_installed_access_mode() {
        let port = free_port();
        let h = harness_with_code(None, Some(Stored::Custom("real-123456".to_string())));
        h.sup.inner.park_before_publish();
        let start = Arc::clone(&h.sup);
        let pending = tokio::spawn(async move { start.apply(enable_opts(port)).await.unwrap() });
        h.wait_parked().await;
        assert!(
            h.sup.access_code().is_none(),
            "落账前句柄不可见 ⇒ 读码腿必须回 None（不在场就是没演出缺陷）"
        );
        // 模拟瞬态 IO 错误：对账那一趟读盘「说不清」（装配那一趟已读到真码并装进认证器）
        h.sup.inner.inject_disk_unreadable();
        h.release_parked();
        let st = pending.await.expect("启动任务必须返回");
        assert_eq!(st.phase, LanPhase::Running);
        let auth = h.sup.auth().expect("运行中的服务必须有认证器");
        assert!(
            lock_unpoisoned(&auth).code_required(),
            "对账读盘说不清时不得降档 ⇒ 本代仍要访问码"
        );
        assert!(
            h.sup.access_code().as_deref() == Some("real-123456"),
            "读不出来时装配那趟装好的码必须原样还在"
        );
    }

    /// 判据：`Supervisor::set_access_code` 要当场摘掉本代际订阅行，且未起服时**无事可做也不报错**
    ///   （装不进认证器，磁盘态即生效态——判据在该函数头上）。
    /// 可证伪：删掉成功腿的 `slot.close_all()` ⇒ 计数那条转红；
    ///   给未起服腿补一次「另建一枚认证器」⇒ 最后一条转红（停服后冒出一枚码）。
    #[tokio::test(flavor = "current_thread")]
    async fn set_access_code_detaches_subscribers_and_respects_stopped_state() {
        let h = harness_with_code(None, Some(Stored::Custom("Ab3_-9".to_string())));
        let st = h.sup.apply(enable_opts(free_port())).await.unwrap();
        assert_eq!(st.phase, LanPhase::Running);
        let bus = {
            let mut grabbed = None;
            h.slot.with(|installed| grabbed = Some(installed.clone()));
            grabbed.expect("成功启动必须把本代际总线装进槽位")
        };
        let first = bus.subscribe("dev-a").expect("首格订阅必须拿到名额");
        assert_eq!(h.sup.status().client_count, 1);
        h.sup.set_access_code("other-12".to_string());
        assert!(
            h.sup.access_code().as_deref() == Some("other-12"),
            "写腿装的码必须立即可从读腿读到"
        );
        assert_eq!(bus.subscriber_count(), 0, "换码返回的同一刻订阅表必须已空");
        assert!(first.is_closed(), "旧流必须立即结束，✗ 不得等心跳");
        // 关掉服务再摸一次：`stop_current` 已把认证器句柄摘走（判据见其 `rt.auth.take()`）。
        let off = h.sup.apply(disable_opts()).await.unwrap();
        assert_eq!(off.phase, LanPhase::Stopped);
        h.sup.set_access_code("late-000".to_string());
        assert!(
            h.sup.access_code().is_none(),
            "未起服 ⇒ 无认证器句柄，装码不得凭空造出一枚可上屏的码"
        );
    }

    /// 判据：重置访问码必须**当场**摘掉本代际的订阅行——名额计数与旧流的收尾在函数返回的
    ///   同一时刻就要成立，✗ 不得等下一次心跳；同时服务必须还活着（新订阅能接入、事件照投），
    ///   ✗ 不得复用 `shutdown` 把总线置成已关（那会让重置退化成停服）。
    /// 可证伪（注入实测）：删掉成功腿的 `slot.close_all()` ⇒ 计数与旧流两档转红；把
    ///   `close_all_sessions` 换成 `shutdown` ⇒ 「重置后仍能订阅」一档转红。
    #[tokio::test(flavor = "current_thread")]
    async fn rotate_access_code_detaches_subscribers_at_once() {
        let h = harness(None);
        let st = h.sup.apply(enable_opts(free_port())).await.unwrap();
        assert_eq!(st.phase, LanPhase::Running);
        let bus = {
            let mut grabbed = None;
            h.slot.with(|installed| grabbed = Some(installed.clone()));
            grabbed.expect("成功启动必须把本代际总线装进槽位")
        };
        let first = bus.subscribe("dev-a").expect("首格订阅必须拿到名额");
        let second = bus.subscribe("dev-b").expect("次格订阅必须拿到名额");
        assert_eq!(bus.subscriber_count(), 2);
        // ✓ 重置前的名额读值先钉住：否则「重置后为 0」可以是「从来没订上」
        assert_eq!(h.sup.status().client_count, 2, "重置前两格都要在状态里可见");
        let fresh = h
            .sup
            .rotate_access_code()
            .expect("起服且随机源可用 ⇒ 重置必须发得出码");
        assert!(!fresh.is_empty(), "Some 档不得是空串");
        assert_eq!(bus.subscriber_count(), 0, "重置返回的同一刻订阅表必须已空");
        assert_eq!(
            h.sup.status().client_count,
            0,
            "名额必须当场归还，✗ 不得等心跳"
        );
        assert!(
            first.is_closed() && second.is_closed(),
            "两格旧流都要立即结束，✗ 不得只摘表不收尾"
        );
        // 总线级判据：服务没被这次重置关掉，新会话照样订得上、事件照样投
        let third = bus
            .subscribe("dev-c")
            .expect("重置只断旧连接，新订阅必须仍能接入");
        bus.publish(CONFIG_EVENT, serde_json::Value::Null);
        assert!(
            third.try_next().is_some(),
            "总线级 closed 若被误置，publish 会静默返回"
        );
    }

    fn row(id: &str, address: &str) -> LanInterface {
        LanInterface {
            id: id.to_string(),
            name: id.to_string(),
            address: address.to_string(),
            prefix_len: 24,
            metric: 25,
            physical: true,
        }
    }
}
