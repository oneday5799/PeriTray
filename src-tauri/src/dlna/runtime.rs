//! 投播服务的生命周期层：mpv 定位、代际换代、三支网络腿的启停、环境自愈复核。
//!
//! 依赖：`config::{with_config, with_config_mut}`（意图与 UDN 落盘）、
//!       `process::{append_log, append_verbose_log, is_exiting}`、`state::lock_unpoisoned`、
//!       `lan_control::network`（网卡枚举复用同一把尺子）、
//!       `dlna::{model, mpv, renderer, ssdp, httpd, events}`、`tauri`、`tokio`
//! 提供：`AppSink` / `Supervisor` / `STATUS_EVENT` / `INSTALL_EVENT` / `stopped_status` /
//!       `ProbeResult` / `probe_mpv`
//!
//! ✓ 本文件是 DLNA 模块唯一「起线、停线、提交意图、生成 UDN」的地方：`ssdp` 只发通告、
//!   `httpd` 只提供路由、`events` 只推订阅、`renderer`/`mpv` 只处理一次投播，
//!   跨代际的动作全从这里出发。
//! ✓ 锁区内只做纯内存搬运与句柄取件：绑定、枚举、进程探测、await 一律在锁外（纪律 1）。
//! ✓ 两条变更路径分开，✗ 不得合成一条：环境自愈（拔线 / 换网）走 alive 周期的
//!   网卡 diff + 本层的复核腿，TCP 不重绑、代际不变；用户改配置走整条「停旧起新」，
//!   代际 ++、BOOTID 随之跳、先 byebye 后 alive。
//! ✗ 回调 URL / 命令行原文一律不落日志：本层日志只写端口、代际、错误码与事由。

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tauri::async_runtime::JoinHandle;
use tauri::{AppHandle, Emitter};
use tokio::sync::{mpsc, oneshot, watch};

use crate::config;
use crate::dlna::events::{run_event_loop, SubTable};
use crate::dlna::httpd;
use crate::dlna::model::{
    device_udn, limits, make_error, new_uuid, DlnaError, DlnaOptions, DlnaPhase, DlnaStatus,
    MpvEvent,
};
use crate::dlna::mpv::MpvClient;
use crate::dlna::renderer::Renderer;
use crate::dlna::ssdp::{self, SsdpContext};
use crate::lan_control::model::LanInterface;
use crate::lan_control::network;
use crate::process::{append_log, append_verbose_log, is_exiting, writable_root};
use crate::state::lock_unpoisoned;

/// 设置页订阅的状态事件名（载荷 = 整份 `DlnaStatus`）。
/// ✗ 不得进 `lan_control::events::FORWARDED_EVENTS`：本事件是给本机界面的，
///   远端页面要状态走 SOAP 查询；把投播状态转推给局域网订阅者等于给无关端点加载荷。
/// 依据：局域网侧同名判据见 `lan_control::runtime::STATUS_EVENT`；「不在转发白名单」这条不变量
///   由本文件末的单测钉住（白名单是 `pub` 常量，可直接比对）。
/// 位置：事件名只在此处出现，广播的唯一投递点在 `Inner::publish`。
pub const STATUS_EVENT: &str = "dlna-status-changed";

/// 快速安装的进度事件名（载荷 = `mpv_install::InstallProgress`，形状见该文件）。
/// ✗ 不得进 `lan_control::events::FORWARDED_EVENTS`：安装进度是这台机器上一次性动作的回执，
///   局域网订阅者既没有安装入口也不该看到下载百分比。
/// 依据：与 `STATUS_EVENT` 同一构造纪律——事件名只在此处出现，广播的唯一投递点在
///   `mpv_install::Stage::report`；「不在转发白名单」这条不变量由本文件末的单测钉住。
/// 位置：与 `STATUS_EVENT` 并排登记，✗ 不得在安装腿里另写字面量。
pub const INSTALL_EVENT: &str = "dlna-mpv-install";

/// 配置广播的事件名。
/// 依据：全仓这一事件在各命令里都是**字面量**（`commands.rs` 十余处 `app.emit("config-changed", …)`），
///   `lan_control::events::CONFIG_EVENT` 是 LAN 模块的 `pub(crate)` 常量，跨模块借用等于把
///   DLNA 的广播腿挂在 LAN 的私有口径上 ⇒ 本层同样就地写字面量，✗ 不得为此放宽 LAN 的常量。
const CONFIG_EVENT: &str = "config-changed";

// ── 副作用出口 ──────────────────────────────────────────

/// 界面广播与意图落盘的出口。
/// ✓ 生产臂收 `AppHandle`、测试臂只记录：✗ 不得在单测里构造真 `AppHandle`（本仓未启用
///   `tauri` 的 `test` feature，为测试启用它等于改生产编译图）。
/// 依据：与 `lan_control::runtime::AppSink` 同形——要断言的是「副作用落在哪、按什么次序落」。
/// 位置：本枚举是 DLNA 层唯一的 `emit` / 配置写入点；`dlna_uuid` 的读写点在 `device_uuid`
///   （与五字段的写入集不相交，✗ 不得合并成一次写）。
#[derive(Clone)]
pub enum AppSink {
    /// 生产臂的构造点在 `dlna::install`（唯一持有 `AppHandle` 的地方）。
    Live(AppHandle),
    /// 测试臂：`events` 按序记副作用，`payloads` 记每次状态广播的序列化载荷，
    /// `bodies` 记每次 `emit` 的（事件名, 载荷）流水。
    #[cfg(test)]
    Recording {
        events: Arc<Mutex<Vec<String>>>,
        payloads: Arc<Mutex<Vec<String>>>,
        bodies: Arc<Mutex<Vec<(String, String)>>>,
    },
}

#[cfg(test)]
impl AppSink {
    /// 测试构造点：返回（出口, 副作用记录）成对，断言直接读后者。
    /// ✓ `payloads` 与 `events` 同源共生：只记事件名就看不见载荷形状，而「载荷 = 整份状态」
    ///   这条判据必须能被断言（对照臂见 `AppSink::Recording`）。
    pub fn recording() -> (Self, Arc<Mutex<Vec<String>>>) {
        let events: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        (
            Self::Recording {
                events: Arc::clone(&events),
                payloads: Arc::new(Mutex::new(Vec::new())),
                bodies: Arc::new(Mutex::new(Vec::new())),
            },
            events,
        )
    }

    /// 测试读点：最近一次状态广播的 JSON 载荷（无广播 ⇒ `None`）。
    fn last_payload(&self) -> Option<String> {
        match self {
            AppSink::Recording { payloads, .. } => lock_unpoisoned(payloads).last().cloned(),
            AppSink::Live(_) => None,
        }
    }

    /// 测试读点：某个事件名的全部载荷流水（按发出次序）。
    /// 判据：要断「事件里写了什么」的用例读本表，✗ 不得把 `events` 的记录改成
    ///   `emit:{name}:{载荷}` 形态——既有次序断言按事件名逐字比对。
    /// 依据：`payloads` 只装状态广播，安装进度一类事件的载荷若挤进同一支数组，
    ///   `last_payload` 就会读到别的事件的载荷。
    /// 位置：`AppSink::emit` 测试臂的配套读点，序列化口径与 `emit` 内层同一次。
    pub fn emit_bodies(&self, name: &str) -> Vec<String> {
        match self {
            AppSink::Recording { bodies, .. } => lock_unpoisoned(bodies)
                .iter()
                .filter(|(event, _)| event == name)
                .map(|(_, body)| body.clone())
                .collect(),
            AppSink::Live(_) => Vec::new(),
        }
    }
}

impl AppSink {
    /// 判据：广播只在锁外、且退出开始后一律不再投（纪律 15）。
    /// 依据：`emit` 在调用线程上同步跑监听器（纪律 5），本层调用线程是常驻运行时的任务线程；
    ///   退出途中再投一次会把主线程泵叫回来处理已经没人接的事件。
    /// ✓ 失败静默的归类是「无状态后果」：广播丢了，界面靠下一次 `status()` 读值自愈。
    /// 位置：crate 内可见只为让安装腿复用同一出口（判据见 `Supervisor::sink`），
    ///   ✗ 不得在别处直接 `app.emit` 绕开 `is_exiting` 这一道闸。
    pub(crate) fn emit(&self, name: &str, payload: &impl serde::Serialize) {
        match self {
            AppSink::Live(app) => {
                if is_exiting() {
                    return;
                }
                let _ = app.emit(name, payload);
            }
            #[cfg(test)]
            AppSink::Recording { events, bodies, .. } => {
                lock_unpoisoned(events).push(format!("emit:{name}"));
                // 测试臂序列化失败只记一行标记（标记不含中文：本文件裸中文预算为 0，
                //   ✗ 不得为它入表）：载荷形状断言拿到非法 JSON 自然转红，
                //   ✗ 不得在这里 panic——序列化不是被测对象。
                let body = serde_json::to_string(payload)
                    .unwrap_or_else(|err| format!("«serialize-failed: {err}»"));
                lock_unpoisoned(bodies).push((name.to_string(), body));
            }
        }
    }

    /// 判据：状态广播的载荷 = 整份 `DlnaStatus`（✗ 不得只挑几项发，界面按字段渲染）。
    /// 位置：`STATUS_EVENT` 的唯一投递点。
    fn emit_status(&self, status: &DlnaStatus) {
        match self {
            AppSink::Live(_) => self.emit(STATUS_EVENT, status),
            #[cfg(test)]
            AppSink::Recording { payloads, .. } => {
                self.emit(STATUS_EVENT, status);
                // 序列化失败在测试里等价于「载荷形状不可断言」，直接 panic 比静默更清楚。
                let body = match serde_json::to_string(status) {
                    Ok(body) => body,
                    Err(err) => panic!("状态载荷必须可序列化: {err}"),
                };
                lock_unpoisoned(payloads).push(body);
            }
        }
    }

    /// 判据：意图落盘 + `config-changed` 广播固定成对，且只在**动作完成之后**调用
    ///   （次序判据见 `Inner::advance` 与 `Inner::start` 的落账段）。
    /// ✓ 只写五字段，✗ 不得顺手写 `dlna_uuid`：UDN 的唯一写入口在 `AppSink::device_uuid`，
    ///   带上它就把「生成后永不再变」变成「每次改配置都可能重写」。
    /// ✓ 写锁与读锁不得嵌套：`with_config_mut` 内部已做归一化，同一枚不可重入的 std 锁再取
    ///   一次即自死锁，故快照在写锁返回之后另取一趟。
    fn commit_intent(&self, opts: &DlnaOptions) {
        match self {
            AppSink::Live(_) => {
                config::with_config_mut(|c| {
                    c.dlna_enabled = opts.enabled;
                    c.dlna_port = opts.port;
                    c.dlna_interface = opts.interface_id.clone();
                    c.dlna_name = opts.name.clone();
                    c.dlna_mpv_path = opts.mpv_path.clone();
                });
                let snapshot = config::with_config(|c| c.clone());
                self.emit(CONFIG_EVENT, &snapshot);
            }
            #[cfg(test)]
            AppSink::Recording { events, .. } => {
                // ✓ 记录臂复刻生产的**两枚**副作用与次序（落盘 → `config-changed`）：
                //   只记落盘就等于把「先落盘再广播」这条次序判据从用例里摘掉。
                lock_unpoisoned(events).push(if opts.enabled {
                    "commit:enabled".to_string()
                } else {
                    "commit:disabled".to_string()
                });
                lock_unpoisoned(events).push(format!("emit:{CONFIG_EVENT}"));
            }
        }
    }

    /// 判据：四个选项字段在**起监听腿之前**落盘（与 `commit_intent` 的差别只有意图位）。
    /// 依据：`httpd::serve` 的身份是起线时从配置读一次的（`friendly_name(&cfg.dlna_name)`，
    ///   本模块不做热更新），把全部写入都推到「全部成功之后」会让改名要两次操作才生效——
    ///   第二次不是「再改一次」而是「重启进程」。选项先落盘不违反纪律 4：被门住的只有
    ///   `dlna_enabled`（失败后界面显示未开启，盘上也是未开启）；端口/名称/路径是用户已经
    ///   填下的值，起线失败把它们留在盘上正是「下次开机再试」需要的形态。
    /// ✓ 与 `commit_intent` 一样 ✗ 不得碰 `dlna_uuid`。
    fn persist_options(&self, opts: &DlnaOptions) {
        match self {
            AppSink::Live(_) => {
                config::with_config_mut(|c| {
                    c.dlna_port = opts.port;
                    c.dlna_interface = opts.interface_id.clone();
                    c.dlna_name = opts.name.clone();
                    c.dlna_mpv_path = opts.mpv_path.clone();
                });
                let snapshot = config::with_config(|c| c.clone());
                self.emit(CONFIG_EVENT, &snapshot);
            }
            #[cfg(test)]
            AppSink::Recording { events, .. } => {
                lock_unpoisoned(events).push("commit:options".to_string());
                lock_unpoisoned(events).push(format!("emit:{CONFIG_EVENT}"));
            }
        }
    }

    /// 判据：`dlna_uuid` 的唯一读写点——空即生成并落盘，非空原样返回（✗ 永不改写）。
    /// 依据：UDN 是设备身份（`device_udn` 的原料），换一次等于换一台设备，控制点列表会堆
    ///   幽灵条目；判据本身在 `uuid_needs_generation`（纯函数才单测得了：测试臂不碰配置锁，
    ///   `CONFIG` 未初始化时取锁即 panic）。
    /// ✓ 只在起线腿生成，✗ 不得挪进 `normalize_config`：归一化在每次读盘
    ///   失败兜底时都会跑到，会把「没开投播的用户也生成一枚身份」变成默认行为。
    /// ⚠ 落盘是异步排队的（`with_config_mut` 内部记账），本函数看不见写盘失败；UDN 在内存里
    ///   已经稳定（同代只生成一次），跨重启不变由真机验收兜。
    fn device_uuid(&self) -> String {
        match self {
            AppSink::Live(_) => {
                let current = config::with_config(|c| c.dlna_uuid.clone());
                if !uuid_needs_generation(&current) {
                    return current;
                }
                let next = new_uuid();
                let want = next.clone();
                config::with_config_mut(|c| c.dlna_uuid = want);
                append_log("[dlna] 首次起线已生成设备标识");
                next
            }
            // 测试臂：固定身份（判据见 `AppSink::Recording` 的存在理由——单测不碰全局配置）。
            #[cfg(test)]
            AppSink::Recording { .. } => TEST_UUID.to_string(),
        }
    }
}

/// 测试臂用的固定设备身份（判据见 `AppSink::device_uuid` 的测试支）。
/// 依据：`uuid:` + 36 字符形态与生产一致，`SsdpContext.udn` 与 `Identity.udn` 都能原样比较。
#[cfg(test)]
const TEST_UUID: &str = "11111111-2222-3333-4444-555555555555";

/// 判据：新生成的唯一条件是「盘上为空 / 只剩空白」。
/// 依据：`guard_dlna_fields` 已经拦住页面旧快照覆空，这里再拦一次的是「读盘早于首启生成」
///   与手工编辑 TOML 删值两种入口；非空即原样返回，✗ 不得做 trim 后重写（那会把
///   「生成后永不再变」变成「每次起线都可能变」）。
fn uuid_needs_generation(current: &str) -> bool {
    current.trim().is_empty()
}

// ── 动作与内部状态 ──────────────────────────────────────

/// 一次推进请求的投递形态。
/// ✓ `Apply` 与 `Shutdown` 各带一枚回执通道（串行消费者推进完才回话），
///   ✗ 不得新增「不等回执」的用户动作——绑定失败就没人知道，界面会停在 `Starting`。
/// 依据：`Restore` 不设回执是有意的差别（它的投递腿跑在主线程 `setup` 里，纪律 6 禁止在那里等
///   网络，结果只由状态广播与日志承载）；`Recheck` 由 tick 自发投递，同样无外部等待者。
/// 位置：四臂的构造点都在本文件（`request` / `post_restore` / `post_shutdown` / `run` 的 ticker 支）。
pub(crate) enum Action {
    /// 开机恢复：按盘上意图起线，✗ 不重写意图位（判据见 `Inner::advance`）。
    Restore {
        opts: DlnaOptions,
    },
    Apply {
        opts: DlnaOptions,
        reply: oneshot::Sender<DlnaStatus>,
    },
    Recheck,
    /// 事件环观测到投播身份变化后请 actor 重播一次整份状态。
    /// ✓ 本变体只走 `Inner::status_tx` 那条独立通道，✗ 不得经主通道投递（判据见 `run`）；
    ///   ✓ 发射者只有 actor：事件环腿不得自己 `emit`，否则同一事实两条流、且破坏单发射者纪律。
    /// 依据：`DlnaStatus.transport` 的快照重建点在 `peek`，广播的唯一出口在 `publish`
    ///   （判据见 `AppSink::emit_status`）——重播只能回到 actor 这一侧。
    RefreshStatus,
    Shutdown {
        reply: oneshot::Sender<DlnaStatus>,
    },
}

/// 当前服务代际的可观察状态 + 收尾把手。
/// ✓ 锁区只做字段搬运与「把句柄取走」，await 一律发生在锁外（纪律 1）。
/// ✗ 不得把 `JoinHandle` 留在锁里 await：持锁跨 await 会让 `status()` 在关停整段窗口里卡住。
struct Runtime {
    /// 已提交的意图（与配置落盘的值同源，见 `AppSink::commit_intent`）。
    desired: DlnaOptions,
    phase: DlnaPhase,
    error: Option<DlnaError>,
    /// 界面可见地址，口径 = 自动档取默认档挑中网卡的 `ip:port`、指定档取指定网卡
    ///   （与 `LOCATION` 默认回退同源，不带 scheme；判据见 `first_address`）。
    address: Option<String>,
    generation: u64,
    /// 本代际的状态机；`DlnaStatus.transport` 与事件环共读这一枚。
    renderer: Option<Arc<Renderer>>,
    /// 本代际的订阅表：复核腿灌表的目标，与事件环共持。
    subs: Option<Arc<SubTable>>,
    /// 本代际的渲染腿（关停要 `quit`，✗ 不得靠进程析构收尸）。
    mpv: Option<Arc<MpvClient>>,
    /// 停线信号发送端（网络腿共读一路）。
    stop: Option<watch::Sender<bool>>,
    /// 发现腿的套接字与上下文：`byebye` 要在**关套接字之前**发，二者必须同代留存。
    udp: Option<Arc<tokio::net::UdpSocket>>,
    ssdp_ctx: Option<Arc<SsdpContext>>,
    /// 监听腿单独留存：它的失败带错误码，对账腿要把码取回来（判据见 `Inner::reconcile_serve`）。
    serve: Option<JoinHandle<Option<DlnaError>>>,
    /// 其余任务腿（发现环 / 事件环 / IPC 读回灌 / 事件泵）：只在关停时统一收口，
    ///   ✗ 不参与对账——它们自灭不等于设备不可投播（口径见 `Inner::reconcile_serve`）。
    legs: Vec<JoinHandle<()>>,
    /// 起线时的生效网卡行（`ssdp::active_rows` 的产物）：非空 ⇔ 本代还在跑。
    bound_rows: Vec<LanInterface>,
    /// 真正起过监听腿的次数：✓ 它是「环境自愈不重绑 TCP」的读数（判据见 `Supervisor::tcp_starts`）。
    tcp_starts: u64,
    /// ✓ 消费任务自身的句柄必须留存（✗ 不得即弃）：actor 终止时 tick 腿与回执同灭，
    ///   「状态谎报运行中」只剩读路径看得见。判定口径在 `Runtime::actor_needs_flagging`。
    actor: Option<JoinHandle<()>>,
}

impl Runtime {
    /// 判据：初值取自 `stopped_status`，✗ 不得手抄一遍字段初值（两处必改一半）。
    fn initial(desired: DlnaOptions) -> Self {
        let DlnaStatus {
            phase,
            generation,
            address,
            error,
            ..
        } = stopped_status(desired.enabled);
        Self {
            desired,
            phase,
            generation,
            address,
            error,
            renderer: None,
            subs: None,
            mpv: None,
            stop: None,
            udp: None,
            ssdp_ctx: None,
            serve: None,
            legs: Vec::new(),
            bound_rows: Vec::new(),
            tcp_starts: 0,
            actor: None,
        }
    }

    /// 判据：界面可见的六项都从本函数出，✗ 不得在两处各拼一份 `DlnaStatus`。
    /// ⚠ `transport` 留空由调用方在锁外补（状态机锁不得与本结构的锁嵌套）。
    fn snapshot(&self) -> DlnaStatus {
        DlnaStatus {
            desired: self.desired.enabled,
            phase: self.phase,
            generation: self.generation,
            address: self.address.clone(),
            error: self.error.clone(),
            transport: None,
        }
    }

    /// 判据：读路径改判只在「消费任务句柄已完成」**且**「相位仍自述非终态」时成立。
    /// 依据：正常收尾之后句柄同样完成，那时相位已在 `Stopped`/`Failed` ⇒ 不看相位就是把「已停」
    ///   谎报成「异常失败」；不看相位还会自调成环——`peek` 改判走 `fail` → `publish`，而
    ///   `publish` 尾部又调 `peek`，只有相位挡得住第二圈；`is_finished` 不阻塞、不取本仓其它锁
    ///   ⇒ 锁内判它仍是纯内存（纪律 1）。
    /// 位置：「actor 已终止」的判定只在此处；改判支见 `Inner::peek`，落账点见 `Inner::fail`。
    fn actor_needs_flagging(&self) -> bool {
        !matches!(self.phase, DlnaPhase::Stopped | DlnaPhase::Failed)
            && self
                .actor
                .as_ref()
                .is_some_and(|handle| handle.inner().is_finished())
    }

    /// 判据：本代是否「还在跑」由绑定行判定，✗ 不看 `phase`。
    /// 依据：`bound_rows` 与监听把手在 `start` 的同一批落账、在 `stop_current` 的同一趟取件里
    ///   成对清空 ⇒ 它与「这一代还在跑」等价；而 `phase` 在 `Starting` 期间就已非 `Stopped`。
    fn is_live(&self) -> bool {
        !self.bound_rows.is_empty()
    }
}

// ── mpv 定位与探测 ──────────────────────────────────────

/// `probe_dlna_mpv` 的返回值。
/// ✓ 三字段恒给出（探不到 ⇒ `found=false` + 两个空串），✗ 不得用错误对象表达「没找到」——
///   那不是命令失败，而是界面要渲染的一种正常状态。
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct ProbeResult {
    pub found: bool,
    pub path: String,
    pub version: String,
}

/// 定位 mpv：`hint` 非空 ⇒ 只用该路径；空 ⇒ 按 `PATH → WinGet → Program Files → scoop →
/// 自装 deps` 扫（顺序即优先级，档位组装在 `auto_roots`）。
/// ✓ 只做 `is_file` 判定，✗ 不得在这里 spawn 进程——起线跑在 actor 里，一次进程创建的耗时
///   不可控（起线跑在 actor 里，判据见 `Inner::start`）。
/// 依据：`%LOCALAPPDATA%` / `%USERPROFILE%` 取不到时该档整体跳过（候选表里少一项），
///   ✗ 不得退化成扫整盘。
fn locate_exe(hint: &str) -> Option<String> {
    let hint = hint.trim();
    if !hint.is_empty() {
        // ✓ 指定档失效不退回自动探测：用户指过就是明确意图，退自动档会让「我明明指了 X」
        //   变成无从排障的静默行为。路径原文不落日志，只落长度。
        let hit = Path::new(hint).is_file();
        if !hit {
            append_log(&format!(
                "[dlna] 指定的 mpv 不可用（路径长度 {}）",
                hint.len()
            ));
        }
        return hit.then(|| hint.to_string());
    }
    let mut path_dirs: Vec<PathBuf> = Vec::new();
    if let Some(path) = std::env::var_os("PATH") {
        path_dirs.extend(std::env::split_paths(&path).filter(|p| !p.as_os_str().is_empty()));
    }
    auto_roots(path_dirs)
        .into_iter()
        .find_map(|(root, depth)| find_mpv_under(&root, depth))
}

/// 判据：自动探测的候选根**顺序即优先级**，快速安装的自装档 `writable_root()/deps/mpv`
///   恒在末位，✗ 不得排到 `PATH` 之前。
/// 依据：自装档是本仓私有目录，用户此后自己装到 `PATH` 上的系统 mpv 更新也更完整，
///   抢在前面等于把用户的选择盖掉；反过来把它整个不加，配置丢失后自装的包就再也找不到。
/// ✓ 每个候选根自带遍历深度：「根即放置处」的档（PATH、`Program Files\mpv`、scoop\shims、
///   自装 deps/mpv）只直查一层——真机实测把 5 层 BFS 套在含 `C:\Windows\System32` 的整条
///   PATH 上是一次半盘遍历，「检测」按钮按下去 30s+ 不回；只有 WinGet 的包名目录不可预知，
///   才需要有限深度（形态 `Packages\<包名>\Tools\mpv\mpv.exe`）。
/// 位置：候选根的顺序与深度档只在本函数排一次，`locate_exe` 只做「取 env → 交给本函数 →
///   逐档扫」，✗ 不得在调用侧再插一档或另定深度。
fn auto_roots(path_dirs: Vec<PathBuf>) -> Vec<(PathBuf, u32)> {
    let mut roots: Vec<(PathBuf, u32)> = path_dirs.into_iter().map(|dir| (dir, 0)).collect();
    #[cfg(target_os = "windows")]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            roots.push((
                PathBuf::from(local).join(r"Microsoft\WinGet\Packages"),
                PROBE_WALK_DEPTH,
            ));
        }
        if let Some(programs) = std::env::var_os("ProgramFiles") {
            roots.push((PathBuf::from(programs).join("mpv"), 0));
        }
        if let Some(user) = std::env::var_os("USERPROFILE") {
            roots.push((PathBuf::from(user).join(r"scoop\shims"), 0));
        }
    }
    roots.push((writable_root().join("deps").join("mpv"), 0));
    roots
}

/// 在一个根里找 `mpv.exe`：根直指文件时先判它，目录则按**给定深度**逐层扫。
/// 依据：深度由调用侧按候选根形态给出（判据见 `auto_roots`）；`path.is_dir()` 换成
///   `entry.file_type()`——read_dir 自带类型，逐条目再 stat 会把遍历成本翻倍且在慢盘上放大。
/// 位置：深度递减只在 BFS 循环里走，✗ 调用侧不得再写一份裸数字。
fn find_mpv_under(root: &Path, depth: u32) -> Option<String> {
    let direct = if root.is_file() {
        root.to_path_buf()
    } else {
        root.join("mpv.exe")
    };
    if direct.is_file() {
        return Some(direct.to_string_lossy().into_owned());
    }
    if depth == 0 || !root.is_dir() {
        return None;
    }
    let mut depth = depth;
    let mut frontier = vec![root.to_path_buf()];
    while depth > 0 {
        let mut next = Vec::new();
        for dir in frontier {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(file_type) = entry.file_type() else {
                    continue;
                };
                if file_type.is_dir() {
                    next.push(path);
                } else if path
                    .file_name()
                    .is_some_and(|name| name.eq_ignore_ascii_case("mpv.exe"))
                {
                    return Some(path.to_string_lossy().into_owned());
                }
            }
        }
        if next.is_empty() {
            return None;
        }
        frontier = next;
        depth -= 1;
    }
    None
}

/// 各探测档的遍历深度上界（层）。
/// 依据：WinGet 落地形态形如 `Packages\<包名>\Tools\mpv\mpv.exe`、scoop 是 `shims\mpv.exe`
///   ——都在 4 层以内；再往深处扫只是把一次「点一下探测」变成整盘遍历。
#[cfg(target_os = "windows")]
const PROBE_WALK_DEPTH: u32 = 5;
#[cfg(not(target_os = "windows"))]
const PROBE_WALK_DEPTH: u32 = 2;

/// 读 `mpv --version` 首行的版本号（`mpv 0.39.0` 取第二段）。
/// ✓ 阻塞腿（进程创建）只能由 `spawn_blocking` 调它，✗ 不得在 async 上下文里直接跑（纪律 14）；
///   外层另有 `limits::MPV_PROBE_TIMEOUT_MS` 一档超时兜住「进程挂住不回」。
/// 位置：crate 内可见是给快速安装的验货腿复用同一身份指纹（`mpv_install`），
///   ✗ 不得为安装另写一份「跑 --version 取首行」。
pub(crate) fn read_version(path: &str) -> Option<String> {
    use std::process::Command;
    let mut command = Command::new(path);
    command
        .arg("--version")
        .stdout(std::process::Stdio::piped());
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt as _;
        // 依据：与 `mpv::spawn_child` 同一面旗（`mpv.rs:121`），否则一次探测弹一个控制台窗口。
        command.creation_flags(0x0800_0000);
    }
    let out = command.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut it = text.lines().next()?.split_whitespace();
    let head = it.next().unwrap_or_default();
    // ✓ 只认「mpv …」开头的行：有的壳会把 banner 排在前面，取错行就是把别的程序的版本号
    //   当成 mpv 的显示给用户。
    if !head.eq_ignore_ascii_case("mpv") {
        return None;
    }
    it.next().map(str::to_string)
}

/// 判据：命令层的探测出口 = 定位 + 一次版本读取；起线路径只调 `locate_exe`，✗ 不读版本。
/// 依据：`--version` 是进程创建，按纪律 6 只能出现在 async 命令的 `spawn_blocking` 里
///   （调用点见 `commands::probe_dlna_mpv`）。
/// 位置：`ProbeResult` 的唯一构造点。
pub fn probe_mpv(path: &str) -> ProbeResult {
    let Some(found_path) = locate_exe(path) else {
        return ProbeResult {
            found: false,
            path: String::new(),
            version: String::new(),
        };
    };
    ProbeResult {
        // ✓ 找得到可执行就是 `found`，版本号读不出来不翻这一位：界面要分「没装」与
        //   「装了但版本未知」两档，把后者判成「没装」会引导用户重装一个已经在那儿的程序。
        found: true,
        version: read_version(&found_path).unwrap_or_default(),
        path: found_path,
    }
}

// ── Supervisor ──────────────────────────────────────────

/// 生命周期 actor：`Mutex<Runtime>` 供即时读，`mpsc` 单消费者供串行写。
/// ✓ 全部启停推进只发生在消费任务里：起线、停线、复核三条腿共用同一个「当前在跑的那一代」
///   视图，两处各写一份就会让晚到的启动结果把已停的服务复活。
/// 依据：`limits::ACTOR_QUEUE` 是队列上界，请求侧另有 `limits::COMMAND_TIMEOUT_MS` 兜底
///   ⇒ 排队不会静默丢动作。
/// 位置：本结构是投播服务的所有者（`app.manage` 进去的那一枚）。
pub struct Supervisor {
    inner: Arc<Inner>,
    tx: mpsc::Sender<Action>,
}

/// actor 的共享本体（消费任务与各 `Supervisor` 克隆共持）。
struct Inner {
    sink: AppSink,
    runtime: Mutex<Runtime>,
    /// 事件环 → actor 的「请重播一次状态」投递口（独立通道，容量 1 天然合流）。
    /// ✓ 本通道与 tick 通道同款做法：任务自持一枚**独立**通道的 `Sender`，
    ///   ✗ 不得改用主通道 `Sender` 的克隆（判据见 `run` 的通道独立性段）。
    /// 位置：接收端只长在 `run` 的 `select!` 里，发送端只长在 `run_event_loop`。
    status_tx: mpsc::Sender<Action>,
    /// ✓ 测试注入档：网卡表（整表替换，含「注入空表」这一档）。
    /// 依据：`network::enumerate` 的结果取决于跑测试的机器有几块网卡，按真表断言就成了环境依赖；
    ///   而起线与复核都要走「取数 → 判定」整条腿，✗ 不得让用例只直调判定函数。
    /// ✓ 注入档同时喂起线与复核两腿：只喂复核会让用例的成功起线仍依赖真机网卡。
    #[cfg(test)]
    rows: Mutex<Option<Vec<LanInterface>>>,
    /// ✓ 跳过 UDP 套接字与发现环（✗ 单测不真绑 1900）。
    #[cfg(test)]
    udp_stub: bool,
    /// ✓ 监听腿走桩体（判据见 `Inner::spawn_serve` 的桩腿注释）。
    #[cfg(test)]
    serve_stub: bool,
    /// ✓ 渲染腿用桩体客户端（判据见 `mpv` 的桩位字段注释）。
    #[cfg(test)]
    stub_mpv: bool,
    /// ✓ 发现腿在真正 bind 之前直接返回失败（判据见 `Inner::start_discovery` 的桩位）：
    ///   钉住「起线中途失败也要拆渲染腿」，✗ 不得用真占 1900 端口的方式造失败——那会依赖环境。
    #[cfg(test)]
    discovery_fail: bool,
    /// 本代际构造出来的渲染腿客户端（判据见 `Inner::build_client` 的记账句）：
    /// 起线失败路径不落 `Runtime`，用例只能从这枚字段看到它。
    #[cfg(test)]
    last_client: Mutex<Option<Arc<MpvClient>>>,
    /// tick 周期毫秒：生产恒 `limits::RECHECK_MS`，测试给短档才钉得住「ticker 自发 Recheck」。
    #[cfg(test)]
    recheck_ms: u64,
    /// 关停动作的落地次序记录（判据见 `Inner::stop_current` 的八步）。
    #[cfg(test)]
    steps: Mutex<Vec<&'static str>>,
}

/// 测试构造参数（生产编译图里不存在）。
#[cfg(test)]
#[derive(Clone)]
pub struct TestFixture {
    /// true ⇒ 跳过 UDP 套接字与发现环。
    pub udp_stub: bool,
    /// true ⇒ 监听腿用桩体（同端口占住再随停线信号收尾），✗ 单测不起真 `httpd::serve`。
    pub serve_stub: bool,
    /// true ⇒ 渲染腿用 `MpvClient::stubbed()`。
    pub stub_mpv: bool,
    /// true ⇒ 发现腿不 bind 直接失败（判据见 `Inner::start_discovery` 的桩位）。
    pub discovery_fail: bool,
    /// 注入网卡表：`Some` ⇒ 起线与复核都用它，`None` ⇒ 走真枚举。
    pub rows: Option<Vec<LanInterface>>,
    /// tick 周期毫秒。
    pub recheck_ms: u64,
}

#[cfg(test)]
impl Default for TestFixture {
    fn default() -> Self {
        Self {
            udp_stub: true,
            serve_stub: true,
            stub_mpv: true,
            discovery_fail: false,
            rows: None,
            recheck_ms: 40,
        }
    }
}

impl Supervisor {
    /// 建 actor 并挂上消费任务（生产装配入口）。
    /// ✓ 返回 `Arc<Self>`：消费任务与界面命令各持一份克隆。
    /// 依据：`desired` 由调用方从配置快照给出（`DlnaOptions` 的构造点见命令层），
    ///   构造路径里不取配置锁之外的东西。
    pub fn new(sink: AppSink, desired: DlnaOptions) -> Arc<Self> {
        #[cfg(test)]
        {
            Self::build(sink, desired, TestFixture::default())
        }
        #[cfg(not(test))]
        {
            Self::build(sink, desired)
        }
    }

    /// 测试构造点：一次给出注入档（判据见 `TestFixture`）。
    #[cfg(test)]
    pub fn for_tests(sink: AppSink, desired: DlnaOptions, fix: TestFixture) -> Arc<Self> {
        Self::build(sink, desired, fix)
    }

    /// 判据：构造点共用本函数，✗ 不得各写一份初始化（漏挂消费任务就是漏挂周期复核）。
    fn build(sink: AppSink, desired: DlnaOptions, #[cfg(test)] fix: TestFixture) -> Arc<Self> {
        let (tx, rx) = mpsc::channel(limits::ACTOR_QUEUE);
        // 容量 1：一轮重播还没跑完就又有一次身份变化时只压一条，丢弃只是把广播推迟一个 tick。
        let (status_tx, status_rx) = mpsc::channel::<Action>(1);
        let inner = Arc::new(Inner {
            sink,
            runtime: Mutex::new(Runtime::initial(desired)),
            status_tx,
            #[cfg(test)]
            rows: Mutex::new(fix.rows),
            #[cfg(test)]
            udp_stub: fix.udp_stub,
            #[cfg(test)]
            serve_stub: fix.serve_stub,
            #[cfg(test)]
            stub_mpv: fix.stub_mpv,
            #[cfg(test)]
            discovery_fail: fix.discovery_fail,
            #[cfg(test)]
            last_client: Mutex::new(None),
            #[cfg(test)]
            recheck_ms: fix.recheck_ms,
            #[cfg(test)]
            steps: Mutex::new(Vec::new()),
        });
        // ✓ 消费任务只持 `Arc<Inner>`，不持主通道的 `Sender`：最后一个 `Supervisor` 析构即通道
        //   关闭，任务随之收尾（判据见 `run` 的 `None` 支）。
        let actor = spawn_loop(run(inner.clone(), rx, status_rx));
        lock_unpoisoned(&inner.runtime).actor = Some(actor);
        Arc::new(Supervisor { inner, tx })
    }

    /// 判据：把意图交给消费任务并等回执——本函数自己不动网络，两次 `apply` 无论怎么并发，
    ///   推进次序都是入队次序。
    /// ✓ 失败启动也是 `Ok`：失败信息在 `DlnaStatus.{phase, error}` 里，界面按 phase 分流；
    ///   `Err` 只留给「请求本身没被处理」这一档（通道已关 / 超时）。
    /// 位置：`DlnaOptions` 进入本层的唯一入口。
    pub async fn apply(&self, opts: DlnaOptions) -> Result<DlnaStatus, DlnaError> {
        self.request(|reply| Action::Apply { opts, reply }).await
    }

    /// 判据：进程终局——只停服务，✗ 不改写 `desired`、不落盘。
    /// 依据：退出不是用户「关掉投播」的动作；落 `enabled=false` 会让下次开机不再恢复。
    /// ⚠ 生产编译图里本方法暂无等待者：三处退出腿取的是投递不等待那一档（`post_shutdown`），
    ///   ✗ 不得靠删方法消警告——「要端口已经放开这一事实」的调用方出现时它就是用点。
    #[allow(dead_code)]
    pub async fn shutdown(&self) -> DlnaStatus {
        match self.request(|reply| Action::Shutdown { reply }).await {
            // 通道已关或超时：此刻的状态就是真值，退出路径上的调用方没有处理错误的能力。
            Ok(status) => status,
            Err(_) => self.status(),
        }
    }

    /// 判据：即时读，✗ 不等消费任务——设置页每次刷新都要能拿到状态，绑定排队时也要回话。
    pub fn status(&self) -> DlnaStatus {
        self.inner.peek()
    }

    /// 判据：需要广播的后台腿一律取 actor 自持的那枚 sink，✗ 不得另造 `AppSink::Live(app)`
    ///   第二出口——两处出口会各漏一半纪律（`is_exiting` 闸只在 `emit` 内层长着一份），
    ///   且单测注入的 Recording 臂看不见第二条腿的事件。
    /// 依据：`Inner::sink` 由装配腿一次性写入（`Supervisor::new` 收 `AppHandle`），
    ///   两臂都是 `Arc` 克隆，取用不复制状态。
    /// 位置：`Inner::sink` 的跨结构读点只有本函数。
    pub(crate) fn sink(&self) -> AppSink {
        self.inner.sink.clone()
    }

    /// 判据：开机恢复 = `try_send(Restore)`，✗ 不得 `send().await`——装配腿跑在主线程的
    ///   `setup` 里，而这一支要枚举网卡、探测文件、绑端口（纪律 6 + 纪律 15）。
    /// ✓ 结果不回投调用方、也不在这里补广播：成功与失败两支都经 `Inner::publish` 播过。
    /// ⚠ 队列满时这一投递被丢（只落一行日志）：装配在 `setup` 里跑一次，此刻队列必然是空的；
    ///   真丢说明有第二处投递腿，那正是要在日志里看见的事。
    pub fn post_restore(&self, opts: DlnaOptions) {
        if let Err(err) = self.tx.try_send(Action::Restore { opts }) {
            // 依据：`tokio::sync::mpsc::error::TrySendError` 只提供 `into_inner`
            //   （tokio-1.53.1 `src/sync/mpsc/error.rs:38-46`），没有 `is_closed` 一类谓词
            //   ⇒ 两档只能按变体判，✗ 不得用「非满即关」的 else 兜（新增变体会被静默归错档）。
            match err {
                mpsc::error::TrySendError::Closed(_) => {
                    append_log("[dlna] 开机恢复投递未完成: 通道已关")
                }
                mpsc::error::TrySendError::Full(_) => {
                    append_log("[dlna] 开机恢复投递未完成: 队列已满")
                }
            }
        }
    }

    /// 判据：退出腿的投递用 `try_send`——✗ 不得 `send().await`（退出路径不阻塞），
    ///   也✗ 不得另起一枚任务去 await `shutdown`：进程可能在任务被排上之前就退出，
    ///   而消费任务此刻正等在 `select!` 上，通道里的动作在下一次轮询必然执行。
    /// ✓ 投递失败只记一行：满 = 前面还压着动作（退出会连它们一起丢），关 = 消费任务已收尾
    ///   （服务已停），两档都不需要重试，也没有能上报的上游。
    pub fn post_shutdown(&self) {
        let (reply, _gone) = oneshot::channel();
        if let Err(err) = self.tx.try_send(Action::Shutdown { reply }) {
            match err {
                mpsc::error::TrySendError::Closed(_) => {
                    append_log("[dlna] 退出关停投递未完成: 通道已关")
                }
                mpsc::error::TrySendError::Full(_) => {
                    append_log("[dlna] 退出关停投递未完成: 队列已满")
                }
            }
        }
    }

    /// 测试读点：监听腿真正启动的次数——「环境自愈不重绑 TCP」的读数。
    /// 依据：起线一次 ⇒ +1；复核腿与注入网卡变化都不碰它 ⇒ 「TCP 不重绑」可在数值上断言，
    ///   不必去摸内核端口表。
    #[cfg(test)]
    pub fn tcp_starts(&self) -> u64 {
        lock_unpoisoned(&self.inner.runtime).tcp_starts
    }

    /// 测试读点：本代际的订阅表句柄（判据见 `Inner::recheck` 的灌表红线）。
    #[cfg(test)]
    pub fn subs(&self) -> Option<Arc<SubTable>> {
        lock_unpoisoned(&self.inner.runtime).subs.clone()
    }

    /// 测试读点：本代际的状态机句柄（投播身份变化 → 状态重播的用例入口）。
    #[cfg(test)]
    pub fn renderer(&self) -> Option<Arc<Renderer>> {
        lock_unpoisoned(&self.inner.runtime).renderer.clone()
    }

    /// 测试读点：关停动作的落地次序。
    #[cfg(test)]
    pub fn steps(&self) -> Vec<&'static str> {
        lock_unpoisoned(&self.inner.steps).clone()
    }

    /// 测试读点：本代际构造过的渲染腿客户端（起线失败路径不落 `Runtime`，只能从这里读回，
    ///   判据见 `Inner::build_client` 的记账句）。
    #[cfg(test)]
    pub fn last_client(&self) -> Option<Arc<MpvClient>> {
        lock_unpoisoned(&self.inner.last_client).clone()
    }

    /// 测试投递腿：直接投一次 `Recheck`（与 ticker 自发投递同一支处理代码）。
    #[cfg(test)]
    pub fn post_recheck(&self) {
        let _ = self.tx.try_send(Action::Recheck);
    }

    /// 测试注入面：改写网卡表（模拟拔线 / 换网）。
    /// ✓ 整表替换，✗ 不得追加：判据与 `SubTable::set_interfaces` 同源。
    #[cfg(test)]
    pub fn inject_rows(&self, rows: Vec<LanInterface>) {
        *lock_unpoisoned(&self.inner.rows) = Some(rows);
    }

    /// 判据：投递 + 等回执的唯一实现点（动作腿共用同一档超时与失败归一）。
    /// 位置：`limits::COMMAND_TIMEOUT_MS` 在请求腿的唯一消费点。
    async fn request(
        &self,
        make: impl FnOnce(oneshot::Sender<DlnaStatus>) -> Action,
    ) -> Result<DlnaStatus, DlnaError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        let action = make(reply_tx);
        if self.tx.send(action).await.is_err() {
            return Err(make_error("start-failed"));
        }
        match tokio::time::timeout(Duration::from_millis(limits::COMMAND_TIMEOUT_MS), reply_rx)
            .await
        {
            Ok(Ok(status)) => Ok(status),
            // 消费任务在回执前被丢弃，或超时未推进：状态未知，✗ 不得回一份假装成功的状态（纪律 4）。
            Ok(Err(_)) | Err(_) => Err(make_error("start-failed")),
        }
    }
}

// ── 消费任务 ────────────────────────────────────────────

/// actor 主循环：四条动作腿 + tick 腿（自发投 `Recheck`）+ 事件环的重播请求腿。
/// ✓ 两腿在同一个任务里 `select!`，✗ 不得为复核另起一个任务（那会有第二份「当前代际」视图）。
/// ✓ tick 腿与重播腿各走**独立通道**，✗ 不得复用主通道的 `Sender` 克隆：`Receiver::recv()`
///   只在**所有** `Sender` 析构后才回 `None`，任务自持一枚就让「最后一个 `Supervisor` 被丢弃」
///   这一档永不可达，循环尾的收尾关停连同「✗ 不得留一条没人管的监听 socket」一起变成死代码。
/// 依据：同一轮 `select!` 里 `rx` 已被 `recv` 借用，投递口只长在 `Sender` 上（`Receiver` 没有
///   `try_send`）——独立通道同时满足「要一个投递口」和「不持主通道 Sender」。
///   ⚠ 重播腿的 `Sender` 长在 `Inner` 上（`Inner::status_tx`）而非本函数局部：`start` 才是
///   `run_event_loop` 的调用点，通道不过一道手就灌不进去；`Inner` 与 actor 同生命周期，
///   该支在 `Sender` 全析构后按「无重播请求」被禁用，不影响主通道的收尾判定。
/// 位置：生产侧 `Action::Recheck` 只由本函数的 ticker 腿投递，用例侧另经 `post_recheck` 走主通道，
///   两路同归 `tick_once`；`Action::RefreshStatus` 的投递点只有 `run_event_loop` 一处，
///   两条通道的同一变体同归 `refresh_status`（出口唯一，不从通道分叉）。
async fn run(
    inner: Arc<Inner>,
    mut rx: mpsc::Receiver<Action>,
    mut status_rx: mpsc::Receiver<Action>,
) {
    let mut ticker = tokio::time::interval(inner.recheck_period());
    // ✓ 漏跳按 Delay 顺延：一次枚举被 `spawn_blocking` 拖慢时，✗ 不得让后续 tick 补偿式连发
    //   （连发的枚举只会挤占阻塞池，判定结果与下一次无差别）。
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // `interval` 的首跳立即完成，那会儿还没有可复核的服务 ⇒ 跳过它。
    ticker.tick().await;
    // 容量 1：一轮复核还没跑完就又到期时只压一条，丢弃只是把自愈推迟一个周期（≤ `RECHECK_MS`）。
    let (tick_tx, mut tick_rx) = mpsc::channel::<Action>(1);
    // ✓ 终态只播一次：`Shutdown` 支里的 `shutdown_now` 已播过 Stopped，循环尾再走一遍
    //   就是同一事实两条流。
    let mut shutdown_done = false;
    loop {
        tokio::select! {
            action = rx.recv() => match action {
                Some(Action::Restore { opts }) => {
                    let status = inner.advance(opts, false).await;
                    append_log(&format!(
                        "[dlna] 开机恢复: {:?} 代际 {}",
                        status.phase, status.generation
                    ));
                }
                Some(Action::Apply { opts, reply }) => {
                    let status = inner.advance(opts, true).await;
                    let _ = reply.send(status);
                }
                Some(Action::Recheck) => {
                    inner.tick_once().await;
                }
                // ✓ 主通道这一支与重播腿同一处理函数：广播出口只有一个，投递源多一条不会分叉。
                //   生产侧无人走这一支（投递点唯一见 `run_event_loop`），留它是为了让「同一个
                //   动作从哪条通道进来都同一个效果」由类型系统兜住，✗ 不得在这里另写一份逻辑。
                Some(Action::RefreshStatus) => {
                    inner.refresh_status();
                }
                Some(Action::Shutdown { reply }) => {
                    let status = inner.shutdown_now().await;
                    let _ = reply.send(status);
                    shutdown_done = true;
                    break;
                }
                // 所有 `Supervisor` 克隆析构 = actor 不再被任何人持有
                None => break,
            },
            // ✓ 复核走队列而不是在 tick 支里直接推进：`try_send` 让复核与用户动作在下一轮
            //   `select!` 一起排队，直接推进会把这一轮 `rx` 上的动作压到 `tick_once` 之后。
            //   投递端 `tick_tx` 由本函数持有 ⇒ 这条 `recv()` 永不返回 `None`（模式不匹配时
            //   该支被禁用，✗ 不会让循环空转）。
            Some(Action::Recheck) = tick_rx.recv() => {
                inner.tick_once().await;
            }
            // ✓ 重播只走既有 `publish` 出口，本腿不改任何字段（快照由 `peek` 现场重建）。
            Some(Action::RefreshStatus) = status_rx.recv() => {
                inner.refresh_status();
            }
            _ = ticker.tick() => {
                let _ = tick_tx.try_send(Action::Recheck);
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
    /// 判据：一次推进只有「关」与「起」两条分支，且都先停掉在跑的那一代；
    ///   `write_intent` 是**开机恢复与用户动作的唯一差别**。
    /// ✓ 恢复臂不重写意图位：盘上已经是这个值，再写一遍只是多开一处写入口、多一个失败点。
    /// 位置：`DlnaPhase::Stopped` 与意图位的配对只在此处。
    async fn advance(&self, opts: DlnaOptions, write_intent: bool) -> DlnaStatus {
        if !opts.enabled {
            self.stop_current("user-off").await;
            if write_intent {
                self.sink.commit_intent(&opts);
            }
            return self.publish(|rt| {
                rt.desired = opts;
                rt.phase = DlnaPhase::Stopped;
                rt.error = None;
            });
        }
        self.start(opts, write_intent).await
    }

    /// 判据：启动序列的次序 = 停旧代 → 置 `Starting` → 定位 mpv（fail-fast）→ 取网卡表 →
    ///   生成 UDN → 预探 TCP 端口 → 落选项 → 起监听/状态机/事件环 → 开 UDP 1900/组播并起
    ///   发现环 → **全部成功之后**才提交意图位、换代、落账、广播。
    /// ✗ 任一腿失败都不得提交意图位、不得给出地址、不得消耗代际号（纪律 4），
    ///   且已起的腿必须全拆（`Inner::abort_all`）；
    ///   ✗ 不得自动换端口重绑，✗ 不得把服务迁到其他网卡——两者都是用户没要求过的动作。
    async fn start(&self, opts: DlnaOptions, write_intent: bool) -> DlnaStatus {
        self.stop_current("reconfig").await;
        self.publish(|rt| {
            rt.phase = DlnaPhase::Starting;
            rt.error = None;
        });
        // ① 渲染腿定位：找不到 mpv 就整台设备不上线（广播一个放不出声音的 DMR 比不出现更坏）。
        let exe = match self.locate(&opts).await {
            Ok(path) => path,
            Err(err) => return self.fail(err),
        };
        // ② 网卡表（阻塞 Win32 调用，只能在锁外等）。
        let rows = match self.interface_rows().await {
            Ok(rows) => rows,
            Err(err) => return self.fail(err),
        };
        let active = ssdp::active_rows(&rows, &opts.interface_id);
        if active.is_empty() {
            return self.fail(make_error("no-interface"));
        }
        // ③ UDN 必须先落：`httpd::serve` 与 `SsdpContext` 都在起线时读它，
        //   晚一步生成就是「设备身份每次重启都换」。
        let uuid = self.sink.device_uuid();
        // ④ 端口预探：`serve` 自己绑 `0.0.0.0`，起线时拿不到即时答复；预探一次「绑上即放」
        //   让占用在这一趟就变成 `tcp-busy`（残余竞态由 `reconcile_serve` 兜）。
        if let Err(err) = probe_port(opts.port) {
            return self.fail(err);
        }
        let generation = self.next_generation();
        let ctx = Arc::new(SsdpContext {
            udn: device_udn(&uuid),
            port: opts.port,
            bootid: generation,
            interface_id: opts.interface_id.clone(),
            interfaces: active.clone(),
        });
        let client = self.build_client(&exe);
        let renderer = Renderer::new(Arc::clone(&client));
        let subs = SubTable::new();
        // ✓ 红线：起事件环之前必须灌表——空表时回调只剩「对端地址即回调地址」一条腿，
        //   同段控制点除自己之外全落 412，而界面看不出原因。
        subs.set_interfaces(active.clone());
        // ⑤ 选项先落盘再起腿：`serve` 的设备名是起线时读配置一次的（判据见 `AppSink::persist_options`），
        //   ✗ 不得把这次写入并进成功落账那一趟——那会让改名需要两次操作才生效。
        //   恢复腿跳过：盘上已经是这个值，重写只是多一个失败点（判据见 `Inner::advance`）。
        if write_intent {
            self.sink.persist_options(&opts);
        }
        let (stop_tx, stop_rx) = watch::channel(false);
        // ⑥ 状态机两条腿 + 事件环（三条都在 serve 之前建：监听一开就可能立刻有控制点投播）。
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<MpvEvent>();
        let ipc_client = Arc::clone(&client);
        let ipc = spawn_loop(async move {
            ipc_client.run_ipc_loop(ev_tx).await;
        });
        let pump_renderer = Arc::clone(&renderer);
        let pump = spawn_loop(async move {
            // ✓ 单消费者泵把回灌事件串到状态机上：状态机写入口是同步的（纪律 1），
            //   在 IPC 读腿里直接调会把锁带进子进程 IO 的 await 里。
            while let Some(ev) = ev_rx.recv().await {
                pump_renderer.on_mpv_event(ev);
            }
        });
        let events = spawn_loop(run_event_loop(
            Arc::clone(&subs),
            Arc::clone(&renderer),
            stop_rx.clone(),
            self.status_tx.clone(),
        ));
        let mut legs: Vec<JoinHandle<()>> = vec![ipc, pump, events];
        // ⑦ 监听腿（错误码要能取回来，故单独一枚句柄，不进 `legs`）。
        let mut serve = Some(self.spawn_serve(opts.port, &renderer, &subs, &stop_rx));
        // ⑧ 立即判一次「起来就没活」：`is_finished` 不阻塞、不 await 未完成任务（纪律 1）。
        if serve
            .as_ref()
            .is_some_and(|handle| handle.inner().is_finished())
        {
            let handle = serve.take().unwrap_or_else(|| panic!("刚判过在场"));
            let code = match handle.await {
                Ok(Some(err)) => err,
                Ok(None) | Err(_) => make_error("start-failed"),
            };
            self.abort_all(&stop_tx, None, legs, Some(client)).await;
            return self.fail(code);
        }
        // ⑨ 发现腿：开 UDP 1900 + 加组（失败码由 `SsdpBindError::code` 定，✗ 不在调用点另判）。
        let udp = match self.start_discovery(&ctx, &stop_rx, &mut legs).await {
            Ok(sock) => sock,
            Err(err) => {
                self.abort_all(&stop_tx, serve, legs, Some(client)).await;
                return self.fail(err);
            }
        };
        if write_intent {
            self.sink.commit_intent(&opts);
        }
        // 成功落账：地址、代际、把手、意图位——同一趟锁内写完，✗ 不得分两趟
        // （分两趟会让中间窗口里的 `status()` 读到「Running 却没有地址」）。
        let address = first_address(&active, opts.port);
        self.publish(|rt| {
            rt.desired = opts;
            rt.phase = DlnaPhase::Running;
            rt.error = None;
            rt.address = address;
            rt.generation = generation;
            rt.renderer = Some(renderer);
            rt.subs = Some(subs);
            rt.mpv = Some(client);
            rt.stop = Some(stop_tx);
            rt.udp = udp;
            rt.ssdp_ctx = Some(ctx);
            rt.serve = serve;
            rt.legs = legs;
            rt.bound_rows = active;
            rt.tcp_starts += 1;
        })
    }

    /// 判据：起线只做定位，✗ 不 spawn 进程（进程创建那一档的唯一入口是 `probe_mpv`）；桩体档连定位一起跳过。
    /// ✓ 遍历腿必须进 `spawn_blocking`：`locate_exe` 是 `read_dir` 逐层扫（候选根含 `PATH` /
    ///   WinGet / `Program Files` / scoop），与同函数下一步的网卡枚举同族（架构纪律 6），
    ///   ✗ 不得直接跑在 actor 的 async 任务里——`read_version` 头注释给的就是这一族动作的口径。
    /// 位置：定位腿从 `Inner::start` 的 ① 进来，只此一处。
    async fn locate(&self, opts: &DlnaOptions) -> Result<String, DlnaError> {
        #[cfg(test)]
        if self.stub_mpv {
            return Ok("stub-mpv".to_string());
        }
        let hint = opts.mpv_path.clone();
        // ✓ 阻塞腿自身没跑成（闭包 panic / 运行时拆池）与「翻遍候选根也没有」同档报错：
        //   两者对用户都是「定位不到 mpv」，✗ 不得让它冒成一个能落意图位的成功。
        let found: Option<String> = tokio::task::spawn_blocking(move || locate_exe(&hint))
            .await
            .unwrap_or_default();
        found.ok_or_else(|| make_error("mpv-not-found"))
    }

    /// 判据：网卡表取数只在锁外，注入档在场时整条枚举腿被替掉（判据见 `Inner::rows`）。
    async fn interface_rows(&self) -> Result<Vec<LanInterface>, DlnaError> {
        #[cfg(test)]
        {
            let injected = lock_unpoisoned(&self.rows).clone();
            if let Some(rows) = injected {
                return Ok(rows);
            }
        }
        match tokio::task::spawn_blocking(network::enumerate).await {
            Ok(Ok(rows)) => Ok(rows),
            // 两档失败同一码：`enumerate` 的原始 LAN 码不得跨模块塞进 `DlnaError`
            //   （两套码表，界面无从对文案），「拿不到网卡表」在投播侧就按「没有可用网卡」报。
            Ok(Err(_)) | Err(_) => {
                append_verbose_log("[dlna] 枚举网卡失败");
                Err(make_error("no-interface"))
            }
        }
    }

    /// 判据：监听腿的唯一构造点——真腿与桩腿二选一，起线序的其余部分与两腿的**可观测面**
    ///   （同端口被本代占住、收到停线信号即收尾、绑定失败带回错误码）完全一致。
    /// ✗ 单测不起真 `httpd::serve`：它起线时读全局 `CONFIG` 取身份快照，而测试进程从不初始化
    ///   那枚 `OnceLock`——读它即 panic `Config not initialized`；为测试去初始化全局配置更不可接受
    ///   （任何一次 `with_config_mut` 都会把开发机的真实 `config.toml` 覆盖成默认值）。
    /// 位置：真 HTTP 行为由 `httpd` 自己的路由级用例覆盖；本桩只服务装配层的生命周期判据
    ///   （`tcp_starts` 计数、`shutdown_follows_the_fixed_order` 的端口释放、`reconcile_serve` 对账）。
    fn spawn_serve(
        &self,
        port: u16,
        renderer: &Arc<Renderer>,
        subs: &Arc<SubTable>,
        stop: &watch::Receiver<bool>,
    ) -> JoinHandle<Option<DlnaError>> {
        #[cfg(test)]
        if self.serve_stub {
            let mut stop = stop.clone();
            return spawn_loop(async move {
                let held = match TcpListener::bind(("0.0.0.0", port)) {
                    Ok(listener) => listener,
                    Err(err) => {
                        append_log(&format!("[dlna] 监听腿桩绑定失败: {}", err.kind()));
                        return Some(make_error(port_bind_code(&err)));
                    }
                };
                // 停线信号到达（或发送端随代际析构）即收尾，套接字跟着释放——
                // 「关停返回后端口真的放开」这条断言靠的就是这一步。
                let _ = stop.changed().await;
                drop(held);
                None
            });
        }
        let renderer = Arc::clone(renderer);
        let subs = Arc::clone(subs);
        let stop = stop.clone();
        spawn_loop(async move {
            let outcome = httpd::serve(port, renderer, subs, stop).await;
            if let Err(err) = outcome.as_ref() {
                append_log(&format!("[dlna] 监听腿结束: {}", err.code));
            }
            outcome.err()
        })
    }

    /// 判据：发现腿的唯一构造点——桩档整体跳过 UDP（✗ 单测不真绑 1900，
    ///   真绑会把「同机另一个进程也在监听」的偶发失败混进装配层用例）。
    /// 位置：`ssdp::open_socket` 与 `ssdp::run_ssdp` 在本仓只有这一处调用；套接字句柄交给
    ///   `Runtime.udp` 持有，循环腿进 `legs` 由关停统一收尾。
    async fn start_discovery(
        &self,
        ctx: &Arc<SsdpContext>,
        stop_rx: &watch::Receiver<bool>,
        legs: &mut Vec<JoinHandle<()>>,
    ) -> Result<Option<Arc<tokio::net::UdpSocket>>, DlnaError> {
        // ✓ 失败桩排在 `udp_stub` 之前：注入档要钉的是「发现腿返回失败」这一件事本身，
        //   与套接字开不开无关；错误码取自 `SsdpBindError::code` 的 `Io` 档，
        //   ✗ 不得现编一枚码表外的码。
        #[cfg(test)]
        if self.discovery_fail {
            return Err(make_error("udp-busy"));
        }
        #[cfg(test)]
        if self.udp_stub {
            // ✓ 桩档照样交出一枚套接字把手：关停序的「byebye → 出包窗 → 关 UDP」三步要有
            //   可挂的对象，否则那两步在注入档里整体被跳过、次序判据就只剩纸面（判据见
            //   `Inner::stop_current` 的 ⑤⑥⑨ 与 `shutdown_follows_the_fixed_order`）。
            // 依据：绑 **回环** ⇒ 向组播地址发包必失败并被 `broadcast` 吞掉，单测既不占 1900
            //   也 ✗ 不往局域网发包；`run_ssdp` 腿照常不起（判据见本函数生产支的 push）。
            return Ok(tokio::net::UdpSocket::bind(("127.0.0.1", 0))
                .await
                .map(Arc::new)
                .ok());
        }
        let sock = match ssdp::open_socket(ctx) {
            Ok(sock) => sock,
            Err(err) => {
                let code = err.code();
                let detail = err.detail();
                // ✓ 括注只在有底层文本时给：`code()` 已分完的两档 detail 是空串，空括注是噪声。
                append_log(&format!(
                    "[dlna] 发现腿开套接字失败: {code}{}",
                    if detail.is_empty() {
                        String::new()
                    } else {
                        format!("（{detail}）")
                    }
                ));
                return Err(make_error(code));
            }
        };
        legs.push(spawn_loop(ssdp::run_ssdp(
            Arc::clone(&sock),
            Arc::clone(ctx),
            stop_rx.clone(),
        )));
        Ok(Some(sock))
    }

    /// 判据：起线中途失败的统一拆线腿——与 `stop_current` 同一套「先发停线信号再 abort 再 await」
    ///   的次序（网络面 → 任务腿 → 渲染腿），且**已构造的渲染腿客户端必须一起 `quit`**：
    ///   监听腿开在发现腿之前（⑦ 起 serve、⑨ 才开 UDP，判据见 `Inner::start` 的 ⑥ 注释），
    ///   此间一帧 SOAP 就能让 mpv 起来，
    ///   而失败路径不写 `Runtime`，`stop_current` 再也不会碰到这一代——不 `quit` 就是把它丢给
    ///   「下一代首次投播才清尸」那条腿，命中前提是用户再次开启服务并再次投播。
    /// 位置：本函数是失败路径的唯一拆线点（此时 `Runtime` 里还没有本代把手，复用不了
    ///   `stop_current`；✗ 不得就地各写一份「abort 两条腿」，半拆就是端口还在而状态已经 `Failed`）。
    /// ✓ `quit` 排在两条 abort 之后：此刻命令面已经不在了，`quit` 不会被在途请求重新驱动。
    async fn abort_all(
        &self,
        stop_tx: &watch::Sender<bool>,
        serve: Option<JoinHandle<Option<DlnaError>>>,
        legs: Vec<JoinHandle<()>>,
        client: Option<Arc<MpvClient>>,
    ) {
        stop_tx.send_replace(true);
        if let Some(handle) = serve {
            handle.abort();
            // ✓ abort 后必须 await 让它落地：不落地端口就在「已声明失败」之后还被旧任务占着。
            let _ = handle.await;
        }
        for handle in legs {
            handle.abort();
            let _ = handle.await;
        }
        if let Some(client) = client {
            client.quit().await;
        }
    }

    /// 判据：关停序九步、次序不可重排，其中八步落 `steps`（① 是锁内簿记不落表，
    ///   序列表口径以落表的八枚标签为准；两条红线见下面 ⑤ 与 ⑥）——
    ///   ① 锁内置 `Stopping` 并一次取走全部把手（✗ 不得边等边摸锁）；② 停线信号发给三支网络腿；
    ///   ③ **先让任务腿落地**（`run_ssdp` 内不发 byebye，先收口才不会 byebye 之后又冒 alive）；
    ///   ④ 优雅结束监听 ≤ `GRACEFUL_SHUTDOWN_MS` 否则 abort+await；⑤ byebye；⑥ 留出包窗口；
    ///   ⑦ `mpv.quit()`；⑧ 拆事件环与状态机腿并把订阅表随本代析构（= revoke）；
    ///   ⑨ 最后 drop UDP 套接字。
    /// 依据：**④ 紧跟 ③ 是唯一还能驱动 mpv 的入口必须先摘**——监听腿手里的 SOAP 处理器直连
    ///   本代的 `renderer` 与 `mpv` 把手（`spawn_serve` 把两者都交了出去），渲染腿 `quit` 之后
    ///   来一帧播控就能把它重新拉起，而本函数不会再发第二次 `quit`；事件环腿在 ③ 已经 abort
    ///   并 await 落地，⑧ 的 revoke 只是把订阅表随本代析构，两者都不会再排新外呼。
    ///   ⑤ 在 ⑨ 之前是「byebye 真发得出去」的前提（套接字还开着）；⑥ 是红线——
    ///   `send_to` 返回只表示进发送缓冲，立刻关套接字会把离开组包留在没出栈的缓冲里，
    ///   控制点侧的缓存要等到 max-age 才清。
    /// ✗ 本函数不改 `desired`、不落盘：停服的理由有四种（`user-off` / `reconfig` /
    ///   `iface-gone` / `process-exit`，另有 `serve-ended` 走同一支），意图位只由调用方按语义写。
    /// ✓ 理由串只做日志标签（与 `step` 的标签同形）：分支判定看状态位，不看它。
    /// ⚠ 在途 NOTIFY 的外呼任务是 `events` 侧 detached 的（订阅侧没有「整表撤销 + 等在途」入口），
    ///   本层能收口的是「不再排新任务」；残留上界 = 单条外呼的超时，需真机核对。
    async fn stop_current(&self, reason: &'static str) {
        let taken = {
            let mut rt = lock_unpoisoned(&self.runtime);
            if !rt.is_live() {
                return;
            }
            rt.phase = DlnaPhase::Stopping;
            // ✓ 地址与网卡行同批清空：关停返回前任何一次 `status()` 都不该再给出可访问地址
            //   （`fail` 一支同一口径）。
            rt.address = None;
            rt.bound_rows = Vec::new();
            (
                rt.stop.take(),
                rt.udp.take(),
                rt.ssdp_ctx.take(),
                rt.mpv.take(),
                rt.subs.take(),
                rt.serve.take(),
                std::mem::take(&mut rt.legs),
                // ✓ 状态机把手一起取走：`peek` 的 `transport` 补齐支读的就是它，留下就等于
                //   「已停服但界面还在报播放态」——停服的判据是「不再有可访问的服务」，
                //   播放态是服务的属性，✗ 不得跨代际存活。
                rt.renderer.take(),
            )
        };
        append_log(&format!("[dlna] 关停（{reason}）"));
        // ② 停线信号
        if let Some(stop_tx) = taken.0.as_ref() {
            stop_tx.send_replace(true);
        }
        self.step("stop-signal");
        // ③ 任务腿收口（含发现环）
        for handle in taken.6.iter() {
            handle.abort();
        }
        for handle in taken.6 {
            let _ = handle.await;
        }
        self.step("legs-land");
        // ④ 监听腿：网络面是唯一还能驱动渲染腿的入口，必须先摘（判据见函数头）
        if let Some(mut serve) = taken.5 {
            self.step("serve");
            let graceful = Duration::from_millis(limits::GRACEFUL_SHUTDOWN_MS);
            if tokio::time::timeout(graceful, &mut serve).await.is_err() {
                serve.abort();
                // ✓ abort 后必须再 await 一次让它真正落地：不落地就等于端口在「已声明关闭」
                //   之后还被旧任务占着，下一次同端口绑定会撞自己。
                // ✓ 忽略 `JoinError` 安全（无状态后果）：能到这里只有「已被取消」一种结局。
                let _ = serve.await;
                append_verbose_log(&format!(
                    "[dlna] 优雅关停超 {}ms ⇒ abort 监听腿",
                    limits::GRACEFUL_SHUTDOWN_MS
                ));
            }
        }
        // ⑤ byebye + ⑥ 出包窗口（套接字仍在场才有意义；注入档没有套接字 ⇒ 整段跳过）
        if let (Some(sock), Some(ctx)) = (taken.1.as_ref(), taken.2.as_ref()) {
            self.step("byebye");
            ssdp::byebye(sock, ctx).await;
            self.step("drain");
            tokio::time::sleep(Duration::from_millis(limits::BYEBAKE_DRAIN_MS)).await;
        }
        // ⑦ 渲染腿：此刻已没有能到达它的命令面，`quit` 是本代最后一条 mpv 命令
        if let Some(client) = taken.3.as_ref() {
            self.step("mpv-quit");
            client.quit().await;
        }
        // ⑧ 订阅表与状态机随本代句柄析构
        self.step("revoke");
        drop(taken.4);
        drop(taken.7);
        // ⑨ 最后关 UDP（在 byebye 出包窗口之后）
        self.step("udp-close");
        drop(taken.1);
    }

    /// 判据：进程终局——只停服务，✗ 不改写 `desired`、不落盘。
    /// 位置：`post_shutdown` 与 `run` 的通道断开收尾都走这一支。
    async fn shutdown_now(&self) -> DlnaStatus {
        self.stop_current("process-exit").await;
        self.publish(|rt| {
            rt.phase = DlnaPhase::Stopped;
            rt.error = None;
        })
    }

    /// 判据：失败落账 = 写 `phase` 与 `error` 并清空地址，✗ 不动 `desired`、不动网卡行与把手、
    ///   不落盘、不消耗代际号。
    /// 位置：`DlnaPhase::Failed` 在本层的唯一落账点（启动失败腿、tick 的两条对账腿、
    ///   `peek` 的 actor 对账支共用）。
    fn fail(&self, err: DlnaError) -> DlnaStatus {
        append_log(&format!("[dlna] 落失败态: {}", err.code));
        self.publish(|rt| {
            rt.phase = DlnaPhase::Failed;
            rt.error = Some(err);
            rt.address = None;
        })
    }

    /// 判据：一次 tick 只有两条腿，且对账排在枚举之前——监听腿都没了，再花一次无超时的
    ///   Win32 枚举去判网卡毫无收益。
    /// 位置：`run` 的 ticker 支经 `Recheck` 到达本函数，两腿及其次序只在此处定一次。
    async fn tick_once(&self) {
        self.reconcile_serve().await;
        self.recheck().await;
    }

    /// 判据：投播身份变化的重播腿 = 一次不改字段的 `publish`。
    /// 依据：`DlnaStatus.transport` 的快照在 `peek` 里现取（`renderer::snapshot`），
    ///   所以「广播新值」不需要写手，只需要有人再走一趟唯一出口；✗ 不得在本腿自己 `emit`
    ///   （那会让同一事实出现第二个发射者，且界面拿到的是事件环线程拼的载荷）。
    /// 位置：状态广播的出口只有 `publish`；触发条件与指纹口径在 `events::run_event_loop`。
    fn refresh_status(&self) {
        self.publish(|_| ());
    }

    /// 判据：对账腿——监听任务已经结束而状态里还留着网卡行 ⇒ 走同一套关停并把它的错误码落账。
    /// 依据：端口预探与真正绑定之间有天然竞态（别的进程在这一窗抢走端口），这条腿是那一次失败的
    ///   兜底出口；`JoinHandle::is_finished` 只读完成标志、不阻塞、不取本仓其它锁
    ///   ⇒ 锁内判它仍是纯内存（纪律 1）。
    /// ✗ 不得顺手重启服务，✗ 不得改写用户的开启意图：监听腿自灭不是「用户关掉了投播」。
    /// 位置：本函数与 `recheck` 是 tick 的两条腿，由 `tick_once` 串联。
    async fn reconcile_serve(&self) {
        let serve = {
            let mut rt = lock_unpoisoned(&self.runtime);
            if !(rt.is_live()
                && rt
                    .serve
                    .as_ref()
                    .is_some_and(|handle| handle.inner().is_finished()))
            {
                return;
            }
            rt.serve.take()
        };
        let code = match serve {
            // ✓ 取件之后才 await：句柄已从锁里拿走，等待期间没有任何锁在场（纪律 1）。
            Some(handle) => match handle.await {
                Ok(Some(err)) => err,
                Ok(None) | Err(_) => make_error("start-failed"),
            },
            None => make_error("start-failed"),
        };
        self.stop_current("serve-ended").await;
        self.fail(code);
    }

    /// 判据：环境自愈腿 = 取网卡表 → 按生效网卡过滤后灌进订阅侧 → 判「生效网卡行是否还在」；
    ///   ✓ 灌表与失效判定必须共用**同一份过滤后的集合**，✗ 不得灌未过滤的全量行——
    ///   起线灌的是过滤集，本腿灌全量等于用户固定网卡后第一个 tick 就把同段门放宽到所有网卡。
    ///   ✗ 不重绑 TCP、✗ 换代际、✗ 发 byebye、✗ 改意图位。
    /// 依据：TCP 绑的是 `0.0.0.0`，换网不改变可达的监听面；`LOCATION` 换行与组播
    ///   加/离组由 `run_ssdp` 自己的周期 diff 负责——本腿只做两件它独占的事：把网卡表交给
    ///   订阅校验（红线：表不刷新，换网后同段的新订正全落 412），以及在「一块网卡都不剩」
    ///   时把设备摘掉。固定网卡后 SSDP 只在该网卡应答 ⇒ 控制点必在该网段，异段回调本就该拒。
    /// ⚠ 枚举失败不判失效：一次瞬时的 `GetAdaptersAddresses` 失败不该踢掉正在用的服务。
    /// 位置：过滤谓词与失效判据同在 `ssdp::active_rows`（起线腿取的是同一个函数），
    ///   灌表在 `SubTable::set_interfaces`。
    async fn recheck(&self) {
        let (subs, interface_id, live) = {
            let rt = lock_unpoisoned(&self.runtime);
            (
                rt.subs.clone(),
                rt.desired.interface_id.clone(),
                rt.is_live(),
            )
        };
        if !live {
            return;
        }
        let Some(subs) = subs else {
            return;
        };
        let Ok(rows) = self.interface_rows().await else {
            append_verbose_log("[dlna] 复核期枚举网卡失败，本轮跳过判定");
            return;
        };
        // ✓ 先灌表再判失效：判定可能直接停线，那之后的灌表没人消费。
        let active = ssdp::active_rows(&rows, &interface_id);
        subs.set_interfaces(active.clone());
        if !active.is_empty() {
            return;
        }
        self.stop_current("iface-gone").await;
        self.fail(make_error("interface-gone"));
    }

    /// 判据：代际号只在此处**算**，写回只在成功落账那一趟（`start` 的 `publish`）。
    /// 依据：失败路径不消耗代际号，否则一次端口占用就把用户的设备号推高一格，
    ///   而 `BOOTID` 与控制点缓存的对应关系是白丢的。
    fn next_generation(&self) -> u64 {
        lock_unpoisoned(&self.runtime).generation + 1
    }

    /// 判据：状态落账 + 状态广播的唯一出口；锁内改字段、锁外广播（纪律 1）。
    /// ✓ 先改后播：监听器与界面读的是当前状态，反过来的话广播出去的载荷与锁里的真值差一拍
    ///   （并发 `status()` 还会看到旧值配新事件）。
    fn publish<F>(&self, f: F) -> DlnaStatus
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

    /// 判据：只读快照——锁内取件、锁外读状态机（两把锁不嵌套）。
    /// ✓ actor 对账支：谓词成立时先经 `fail` 落账再返回——tick 由 actor 自己驱动，
    ///   actor 没了它就不跑，谎报只剩读路径能收口。
    /// ⚠ 改判只动状态位：actor 已死 ⇒ 把手无人收尾，端口要等进程退出释放（读路径不做网络收尾，
    ///   纪律 6）。码取 `start-failed`：本层码表里没有「内部任务死了」这一档，
    ///   ✗ 不得为它新增码（界面对这两档的动作相同）。
    fn peek(&self) -> DlnaStatus {
        let actor_gone = lock_unpoisoned(&self.runtime).actor_needs_flagging();
        if actor_gone {
            // 依据：守卫出块才调 `fail`——std Mutex 不可重入，`fail` 内还要取同一把锁。
            return self.fail(make_error("start-failed"));
        }
        let (status, renderer) = {
            let rt = lock_unpoisoned(&self.runtime);
            (rt.snapshot(), rt.renderer.clone())
        };
        let mut status = status;
        status.transport = renderer
            .as_ref()
            .map(|renderer: &Arc<Renderer>| renderer.snapshot());
        status
    }

    /// 测试记录点：关停次序落账；生产档整体为空操作（✗ 不得为记账在生产里留 vec）。
    #[cfg(test)]
    fn step(&self, name: &'static str) {
        lock_unpoisoned(&self.steps).push(name);
    }

    #[cfg(not(test))]
    #[inline]
    fn step(&self, _name: &'static str) {}

    #[cfg(test)]
    fn recheck_period(&self) -> Duration {
        // ✓ 测试档必须短于生产档：等 `limits::RECHECK_MS` 的 ticker 用例只在自我欺骗。
        debug_assert!(self.recheck_ms < limits::RECHECK_MS);
        Duration::from_millis(self.recheck_ms)
    }

    #[cfg(not(test))]
    fn recheck_period(&self) -> Duration {
        Duration::from_millis(limits::RECHECK_MS)
    }

    /// 判据：本代际的渲染腿客户端只在此构造（`set_exe_path` 的口径来自 `locate`）。
    /// ✓ 测试档顺手把成品记进 `last_client`：起线失败路径不落 `Runtime`，
    ///   拆线是否真的作用在这一代客户端上，用例只能从这枚记账句读回（判据见 `Inner::abort_all`）。
    #[cfg(test)]
    fn build_client(&self, exe: &str) -> Arc<MpvClient> {
        let client = if self.stub_mpv {
            Arc::new(MpvClient::stubbed())
        } else {
            self.new_client(exe)
        };
        *lock_unpoisoned(&self.last_client) = Some(Arc::clone(&client));
        client
    }

    #[cfg(not(test))]
    fn build_client(&self, exe: &str) -> Arc<MpvClient> {
        self.new_client(exe)
    }

    fn new_client(&self, exe: &str) -> Arc<MpvClient> {
        let client = MpvClient::new();
        client.set_exe_path(exe);
        Arc::new(client)
    }
}

// ── 接缝小工具 ──────────────────────────────────────────

/// 未装配 / 未起线时的状态口径（`desired` 由调用方从配置快照给）。
/// 位置：`Runtime::initial` 与命令层的未装配档共用，✗ 不得两处各写一份初值。
pub fn stopped_status(desired: bool) -> DlnaStatus {
    DlnaStatus {
        desired,
        phase: DlnaPhase::Stopped,
        generation: 0,
        address: None,
        error: None,
        transport: None,
    }
}

/// 端口预探：绑上就放，只为拿一个「现在能不能绑」的即时答复。
/// ✗ 不得据此断定后续 `serve` 一定绑得上（竞态窗口由 `reconcile_serve` 兜底）。
fn probe_port(port: u16) -> Result<(), DlnaError> {
    match TcpListener::bind(("0.0.0.0", port)) {
        Ok(_) => Ok(()),
        Err(err) => {
            append_log(&format!("[dlna] 投播端口 {port} 预探失败: {}", err.kind()));
            Err(make_error(port_bind_code(&err)))
        }
    }
}

/// 判据：绑定失败的定性只有两档——`AddrInUse` 是端口占用，其余归「起线失败」。
/// 依据：本层绑的是 `0.0.0.0`（不是某块网卡的地址），LAN 侧「地址已不在本机」那一档在这里
///   不成立；剩余失败（权限 / 栈不可用）都不是用户能按文案处置的形态。
/// ✗ 原始系统错误不得进 `DlnaError`（会带上端口与系统细节），只在上层落一行日志。
/// 位置：`tcp-busy` / `start-failed` 的分支判定只在此处。
fn port_bind_code(err: &std::io::Error) -> &'static str {
    if err.kind() == std::io::ErrorKind::AddrInUse {
        "tcp-busy"
    } else {
        "start-failed"
    }
}

/// 判据：界面地址取「生效网卡首行 + 端口」，与 `LOCATION` 同源（同一份 `active_rows` 的顺序）。
/// 依据：TCP 绑 `0.0.0.0`，界面上要给用户的是**他真能填进播放器的那串**，即控制点看到的
///   `LOCATION` 主机部分；`0.0.0.0` 上屏对用户没有意义。
/// 判据：界面可见地址 = 「自动档挑中的网卡 ip:port」——取 `pick_default_interface`，与
///   `ssdp::location_for` 的默认档回退、局域网自动选卡同源（实体优先→跃点→id），
///   ✗ 不得取系统枚举序首行：本机虚拟卡（跃点更小）就排在枚举序前面，按序取首行会把
///   手机侧不可达的地址显示成设备地址。
/// 依据：指定档的 `rows` 只含指定网卡那一枚命中行，pick 滤不中（手选公网 / 失效前缀）时
///   退回该行本身，✗ 不得把指定档改判回自动卡（口径同 `locate_exe` 的「指定 ≠ 自动」）。
fn first_address(rows: &[LanInterface], port: u16) -> Option<String> {
    let head = network::pick_default_interface(rows).or_else(|| rows.first().cloned())?;
    Some(format!("{}:{}", head.address, port))
}

/// 判据：本函数是 DLNA 模块**从运行时外**投任务的唯一入口，✗ 其他调用点不得各自选运行时。
/// ⚠ 生产挂在 Tauri 常驻运行时（进程存活期间不销毁）；测试挂在当前 `#[tokio::test]` 的运行时上
///   ——跨运行时 await `JoinHandle` 会死等。
/// ✓ 句柄类型只许一枚（`tauri::async_runtime::JoinHandle`）：装它的 `Runtime` 字段是生产结构，
///   按 cfg 换型等于让用例跑在另一份关停代码上（测试腿的 `tokio::spawn` 结果包进同一枚举）。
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
    use crate::dlna::events::SubReject;
    use crate::dlna::model::{self, ServiceKind};
    use std::net::Ipv4Addr;
    use std::time::Instant;

    fn row(address: &str, prefix_len: u8) -> LanInterface {
        LanInterface {
            id: format!("nic-{address}"),
            name: format!("nic-{address}"),
            address: address.to_string(),
            prefix_len,
            metric: 25,
            physical: true,
        }
    }

    fn opts(port: u16) -> DlnaOptions {
        DlnaOptions {
            enabled: true,
            port,
            interface_id: String::new(),
            name: "PeriTray".to_string(),
            mpv_path: String::new(),
        }
    }

    fn free_port() -> u16 {
        TcpListener::bind(("127.0.0.1", 0))
            .expect("空端口必须可绑")
            .local_addr()
            .expect("本地地址必须可读")
            .port()
    }

    /// 测试脚手架：注入桩体的 actor + 副作用记录。
    struct Harness {
        sup: Arc<Supervisor>,
        events: Arc<Mutex<Vec<String>>>,
    }

    fn harness(rows: Vec<LanInterface>) -> Harness {
        let (sink, events) = AppSink::recording();
        let fix = TestFixture {
            rows: Some(rows),
            ..TestFixture::default()
        };
        let sup = Supervisor::for_tests(sink, opts(0), fix);
        Harness { sup, events }
    }

    fn calls(h: &Harness) -> Vec<String> {
        lock_unpoisoned(&h.events).clone()
    }

    /// 状态广播的条数（口径 = `emit:dlna-status-changed`，事件名单一来源见 `STATUS_EVENT`）。
    fn status_broadcasts(h: &Harness) -> usize {
        let want = format!("emit:{STATUS_EVENT}");
        calls(h).iter().filter(|name| **name == want).count()
    }

    fn code(status: &DlnaStatus) -> Option<&str> {
        status.error.as_ref().map(|e| e.code.as_str())
    }

    /// 轮询到谓词成立（Recheck / Restore 两支没有回执，只能等消费任务推进）。
    async fn until<F: FnMut() -> bool>(mut pred: F) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if pred() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        false
    }

    /// 判据：状态广播的载荷形状 = 整份 `DlnaStatus`（六键齐、`transport` 七键齐），
    ///   且副作用次序固定为「选项落盘 → 意图落盘 → `config-changed` → 状态广播」。
    /// 可证伪：把 `emit_status` 的载荷换成只发 `phase` ⇒ 键集断言转红；
    ///   删掉 `commit_intent` 的广播 ⇒ 次序断言转红；删掉 `persist_options` ⇒ 首条 `expect` 转红。
    #[tokio::test]
    async fn recording_sink_broadcasts_whole_status() {
        let port = free_port();
        let h = harness(vec![row("10.66.1.5", 24)]);
        let status = h.sup.apply(opts(port)).await.expect("必须拿到回执");
        assert_eq!(status.phase, DlnaPhase::Running, "实际 {:?}", status);
        let body = AppSink::last_payload(&h.sup.inner.sink).expect("起线成功必有状态广播");
        let json: serde_json::Value = serde_json::from_str(&body).expect("载荷必须是 JSON");
        for key in [
            "desired",
            "phase",
            "generation",
            "address",
            "error",
            "transport",
        ] {
            assert!(json.get(key).is_some(), "状态载荷缺键 {key}: {body}");
        }
        let transport = json.get("transport").unwrap();
        for key in [
            "state", "title", "source", "rel_time", "duration", "volume", "mute",
        ] {
            assert!(transport.get(key).is_some(), "transport 缺键 {key}: {body}");
        }
        let events = calls(&h);
        let options_at = events
            .iter()
            .position(|e| e == "commit:options")
            .expect("起腿前必须先把选项落盘");
        let commit = events
            .iter()
            .position(|e| e == "commit:enabled")
            .expect("成功起线必须落意图");
        // 广播取**末次**而非首次：选项那一趟写入同样广播 `config-changed`，
        //   本判据钉的是「意图落盘 → 它的广播 → 状态广播」这段尾序。
        let config_at = events
            .iter()
            .rposition(|e| *e == format!("emit:{CONFIG_EVENT}"))
            .expect("落盘后必须广播 config-changed");
        let status_at = events
            .iter()
            .rposition(|e| *e == format!("emit:{STATUS_EVENT}"))
            .expect("状态广播必须在场");
        assert!(
            options_at < commit && commit < config_at && config_at < status_at,
            "副作用次序应为 选项 → 意图 → config → status，实际 {events:?}"
        );
        h.sup.post_shutdown();
    }

    /// 判据：端口被占 ⇒ `Failed(tcp-busy)`、无地址、**意图位未落盘**、代际号不消耗、监听腿零起。
    /// 可证伪：把预探失败那支写成继续起线 ⇒ 相位转红；在失败腿里调 `commit_intent` 或写回
    ///   代际号 ⇒ `commit:*` / 代际断言转红（纪律 4）。
    #[tokio::test]
    async fn port_conflict_fails_without_committing_intent() {
        let taken = TcpListener::bind(("0.0.0.0", free_port())).expect("占位端口必须可绑");
        let port = taken.local_addr().expect("占位地址必须可读").port();
        let h = harness(vec![row("10.66.1.5", 24)]);
        let status = h.sup.apply(opts(port)).await.expect("必须拿到回执");
        assert_eq!(status.phase, DlnaPhase::Failed);
        assert_eq!(code(&status), Some("tcp-busy"));
        assert!(status.address.is_none(), "失败态不得给出可访问地址");
        assert_eq!(status.generation, 0, "失败启动不消耗代际号");
        assert!(
            !calls(&h).iter().any(|e| e.starts_with("commit:")),
            "失败路径不得落意图: {:?}",
            calls(&h)
        );
        assert_eq!(h.sup.tcp_starts(), 0, "监听腿一次都不该起");
        drop(taken);
        h.sup.post_shutdown();
    }

    /// 判据：网卡表里没有可用行 ⇒ `Failed(no-interface)`，同样不落意图、不起监听。
    /// 可证伪：删掉 `active.is_empty()` 那一段 ⇒ 空表也会起线，本用例转红。
    #[tokio::test]
    async fn empty_interface_table_stops_the_start() {
        let h = harness(Vec::new());
        let status = h.sup.apply(opts(free_port())).await.expect("必须拿到回执");
        assert_eq!(status.phase, DlnaPhase::Failed);
        assert_eq!(code(&status), Some("no-interface"));
        assert_eq!(h.sup.tcp_starts(), 0);
        assert!(h.sup.steps().is_empty(), "失败路径不该走到关停记账");
        h.sup.post_shutdown();
    }

    /// 判据：指定的 mpv 路径失效 ⇒ 整台设备不上线（`mpv-not-found`，零监听腿）。
    /// 可证伪：把定位挪到监听腿之后再判 ⇒ `tcp_starts` 断言转红；
    ///   把「指定档失效退回自动探测」写进去 ⇒ 本用例在装了 mpv 的机器上转红。
    #[tokio::test]
    async fn missing_mpv_blocks_the_whole_start() {
        let (sink, events) = AppSink::recording();
        let fix = TestFixture {
            stub_mpv: false,
            rows: Some(vec![row("10.66.1.5", 24)]),
            ..TestFixture::default()
        };
        let sup = Supervisor::for_tests(sink, opts(0), fix);
        let mut o = opts(free_port());
        o.mpv_path = "Z:\\definitely-not-here\\mpv.exe".to_string();
        let status = sup.apply(o).await.expect("必须拿到回执");
        assert_eq!(status.phase, DlnaPhase::Failed);
        assert_eq!(code(&status), Some("mpv-not-found"));
        assert_eq!(sup.tcp_starts(), 0);
        assert!(
            !lock_unpoisoned(&events)
                .iter()
                .any(|e| e.starts_with("commit:")),
            "定位失败不得落意图"
        );
        sup.post_shutdown();
    }

    /// 判据：发现腿失败也必须拆掉本代已构造的渲染腿客户端——失败路径不写 `Runtime`，
    ///   `stop_current` 再也不会碰到这一代，不 `quit` 就是把它丢给「下一代首次投播才清尸」。
    /// 可证伪：把 `Inner::abort_all` 的 `quit` 那一步摘掉（或不传客户端）⇒ 关闭位那条转红。
    /// 依据：`last_client` 记的就是本代构造的那一枚客户端（判据见 `Inner::build_client`），
    ///   而关闭位只有 `quit` 会置；进程槽为空只说明本用例没真起进程，✗ 不得把它当主判据。
    #[tokio::test]
    async fn discovery_failure_still_stops_the_renderer_leg() {
        let (sink, _events) = AppSink::recording();
        let fix = TestFixture {
            rows: Some(vec![row("10.66.1.5", 24)]),
            discovery_fail: true,
            ..TestFixture::default()
        };
        let sup = Supervisor::for_tests(sink, opts(0), fix);
        let status = sup.apply(opts(free_port())).await.expect("必须拿到回执");
        assert_eq!(status.phase, DlnaPhase::Failed);
        assert_eq!(code(&status), Some("udp-busy"));
        let client = sup.last_client().expect("起线必须构造过本代渲染腿客户端");
        assert!(
            client.is_closed_for_tests(),
            "起线中途失败后渲染腿必须已进入关闭态"
        );
        assert_eq!(client.child_pid_for_tests(), None, "失败路径不得留下进程槽");
        assert_eq!(sup.tcp_starts(), 0, "失败不得消耗监听计数");
        sup.post_shutdown();
    }

    /// 判据：用户改配置 = 停旧起新（代际 ++、监听腿重起一次）。
    /// 可证伪：把「重新配置」支改成「原地不换代」⇒ 代际与 `tcp_starts` 两条断同红。
    #[tokio::test]
    async fn user_reapply_rotates_the_generation() {
        let port = free_port();
        let h = harness(vec![row("10.66.1.5", 24)]);
        let first = h.sup.apply(opts(port)).await.expect("必须拿到回执");
        assert_eq!(first.generation, 1);
        assert_eq!(h.sup.tcp_starts(), 1);
        let second = h.sup.apply(opts(port)).await.expect("必须拿到回执");
        assert_eq!(second.generation, 2, "用户改配置必须换代");
        assert_eq!(h.sup.tcp_starts(), 2, "换代必须重起监听腿");
        assert_eq!(second.phase, DlnaPhase::Running);
        assert!(second.address.is_some());
        h.sup.post_shutdown();
    }

    /// 判据：环境自愈腿（换网卡）不重绑 TCP、不换代际、不停服（两条路径分开的判据见模块头）。
    /// 可证伪：在 `recheck` 里顺手重起本代 ⇒ `tcp_starts` / `generation` 同红；删掉灌表腿 ⇒
    ///   「旧段回调被拒」这条翻转等不到（超时转红）。⚠ 只断言相位与代际不变在投递瞬间就成立，
    ///   对「自愈腿根本没跑」完全失明 ⇒ 本用例的承重断言是翻转，其余三档只是排除副作用。
    #[tokio::test]
    async fn recheck_never_rebinds_tcp() {
        let port = free_port();
        let h = harness(vec![row("10.66.1.5", 24)]);
        let first = h.sup.apply(opts(port)).await.expect("必须拿到回执");
        assert_eq!(h.sup.tcp_starts(), 1);
        let subs = h.sup.subs().expect("起线成功后订阅表必须在场");
        let peer: Ipv4Addr = "10.66.1.9".parse().expect("测试地址必须是 IPv4");
        let old_cb = Some("<http://10.66.1.30:9/ev>");
        // 旧段回调先要能被受理，否则后面的「被拒」证明不了换表。
        assert!(subs
            .handle_subscribe(ServiceKind::Avt, old_cb, None, peer)
            .await
            .is_ok());
        h.sup.inject_rows(vec![row("10.77.2.9", 24)]);
        h.sup.post_recheck();
        let mut flipped = false;
        for _ in 0..100 {
            if matches!(
                subs.handle_subscribe(ServiceKind::Avt, old_cb, None, peer)
                    .await,
                Err(SubReject::Precondition)
            ) {
                flipped = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(flipped, "自愈腿未刷新订阅表（旧段回调仍被受理）");
        let after = h.sup.status();
        assert_eq!(after.phase, DlnaPhase::Running, "自愈不停服: {after:?}");
        assert_eq!(after.generation, first.generation, "自愈不换代际");
        assert_eq!(h.sup.tcp_starts(), 1, "自愈不重绑 TCP");
        assert_eq!(
            after
                .address
                .as_deref()
                .map(|a| a.starts_with("10.66.1.5:")),
            Some(true),
            "自愈后仍报起线时的网卡地址"
        );
        h.sup.post_shutdown();
    }

    /// 判据：一块可用网卡都不剩 ⇒ 停线并落 `interface-gone`，✗ 用户的开启意图保持不变。
    /// 可证伪：删掉 `recheck` 的失效判定 ⇒ 相位仍 Running；把意图一起清掉 ⇒ `desired` 转红。
    #[tokio::test]
    async fn recheck_stops_when_no_interface_is_left() {
        let port = free_port();
        let h = harness(vec![row("10.66.1.5", 24)]);
        h.sup.apply(opts(port)).await.expect("必须拿到回执");
        h.sup.inject_rows(Vec::new());
        h.sup.post_recheck();
        let stopped = until(|| h.sup.status().phase == DlnaPhase::Failed).await;
        assert!(stopped, "网卡全失效后仍在 Running: {:?}", h.sup.status());
        let after = h.sup.status();
        assert_eq!(code(&after), Some("interface-gone"));
        assert!(after.address.is_none(), "停服后不得再报地址");
        assert!(after.desired, "接口消失不等于用户关掉了投播");
        h.sup.post_shutdown();
    }

    /// 判据：复核必须把**生效网卡表**灌进订阅侧（红线）——换网后旧网段的新回调立刻失效、
    ///   新网段的回调被受理。
    /// 可证伪：删掉 `recheck` 里的 `set_interfaces` ⇒ 第二段轮询超时转红（旧表还在，新段仍被拒）；
    ///   删掉 `start` 里的灌表 ⇒ 第一段转红（表空 ⇒ 只剩「对端即回调」一条腿）。
    /// 位置：固定网卡口径下的收口断言在 `recheck_keeps_the_pinned_interface_scope`。
    #[tokio::test]
    async fn recheck_refills_the_subscription_table() {
        let port = free_port();
        let h = harness(vec![row("10.66.1.5", 24)]);
        h.sup.apply(opts(port)).await.expect("必须拿到回执");
        let subs = h.sup.subs().expect("起线成功后订阅表必须在场");
        let peer: Ipv4Addr = "10.66.1.9".parse().expect("测试地址必须是 IPv4");
        let new_cb = Some("<http://10.99.9.9:9/ev>");
        // 起线灌的是 10.66.1.0/24 ⇒ 另一网段的回调必须被拒（表在场才判得出这件事）。
        assert!(matches!(
            subs.handle_subscribe(ServiceKind::Avt, new_cb, None, peer)
                .await,
            Err(SubReject::Precondition)
        ));
        // 复核换到 10.99.9.0/24 ⇒ 同一个回调必须被受理。轮询而不是睡固定时长：自愈腿跑在
        //   actor 里，读到的成功必须是「表已换」这一事实（判据见 `Inner::recheck`）。
        h.sup.inject_rows(vec![row("10.99.9.1", 24)]);
        h.sup.post_recheck();
        let mut refreshed = false;
        for _ in 0..100 {
            if subs
                .handle_subscribe(ServiceKind::Avt, new_cb, None, peer)
                .await
                .is_ok()
            {
                refreshed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(refreshed, "复核未把新网卡表灌进订阅侧");
        h.sup.post_shutdown();
    }

    /// 判据：用户固定网卡后，复核腿灌给订阅侧的必须是**过滤后的生效集**，✗ 不得是枚举全量行——
    ///   否则起线灌的是过滤集、第一个 tick 之后门就放宽到所有网卡，异段控制点照样订得上。
    /// 依据：SSDP 只在固定网卡应答 ⇒ 控制点必在该网段；两腿共用 `ssdp::active_rows` 是本判据的
    ///   结构保证。本用例先把表换成「固定网卡那一行改了地址」，用新段回调被受理证明本腿跑过，
    ///   再核异段回调仍被拒——没有前者，后者的「仍被拒」对「自愈腿没跑」完全失明。
    /// 可证伪：把 `recheck` 的灌表换成 `subs.set_interfaces(rows.clone())` ⇒ 末条断言转红。
    #[tokio::test]
    async fn recheck_keeps_the_pinned_interface_scope() {
        let port = free_port();
        let pinned = |address: &str| LanInterface {
            id: "nic-pin".to_string(),
            name: "nic-pin".to_string(),
            address: address.to_string(),
            prefix_len: 24,
            metric: 25,
            physical: true,
        };
        let other = row("10.66.1.5", 24);
        let mut o = opts(port);
        o.interface_id = "nic-pin".to_string();
        let h = harness(vec![other.clone(), pinned("10.88.8.1")]);
        h.sup.apply(o).await.expect("必须拿到回执");
        let subs = h.sup.subs().expect("起线成功后订阅表必须在场");
        let peer: Ipv4Addr = "10.66.1.9".parse().expect("测试地址必须是 IPv4");
        let other_cb = Some("<http://10.66.1.40:9/ev>");
        let moved_cb = Some("<http://10.99.9.40:9/ev>");
        // 起线灌的是过滤集 ⇒ 非固定网段的回调必须被拒（表在场才判得出这件事）。
        assert!(matches!(
            subs.handle_subscribe(ServiceKind::Avt, other_cb, None, peer)
                .await,
            Err(SubReject::Precondition)
        ));
        // 复核把固定网卡那一行改到 10.99.9.0/24，异段那一行仍在表上。
        h.sup.inject_rows(vec![other.clone(), pinned("10.99.9.1")]);
        h.sup.post_recheck();
        let mut landed = false;
        for _ in 0..100 {
            if subs
                .handle_subscribe(ServiceKind::Avt, moved_cb, None, peer)
                .await
                .is_ok()
            {
                landed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(landed, "复核未把生效网卡表灌进订阅侧");
        assert!(
            matches!(
                subs.handle_subscribe(ServiceKind::Avt, other_cb, None, peer)
                    .await,
                Err(SubReject::Precondition)
            ),
            "复核把固定网卡之外的网段灌进了订阅侧 ⇒ 两腿口径分裂"
        );
        h.sup.post_shutdown();
    }

    /// 判据：关停八步的落地次序固定**且八步全覆盖**，端口在关停返回后真的放开。
    ///   ✗ 序列表之外的新关停步骤出现时必须转红——只 `contains` 过滤会让它被静默吞掉，
    ///   「八步不可重排」就退化成「列出来的那几步不可重排」。
    /// 可证伪：把 `serve` 挪回 `mpv-quit` 之后 ⇒ 序列断言转红（网络面在渲染腿之后才拆，
    ///   「已 quit 仍被 SOAP 重新驱动」的窗口就回来了）；把 `stop-signal` 挪到 `serve` 之后 ⇒
    ///   同样转红（graceful 预算的起跑点变了）；把 `udp-close` 挪到 `byebye` 之前，或删掉出包窗
    ///   那一步 ⇒ 序列断言转红；新加一枚未登记的 `self.step("x")` ⇒ 「序列表之外」那条转红。
    #[tokio::test]
    async fn shutdown_follows_the_fixed_order() {
        let port = free_port();
        let h = harness(vec![row("10.66.1.5", 24)]);
        h.sup.apply(opts(port)).await.expect("必须拿到回执");
        let status = h.sup.shutdown().await;
        assert_eq!(status.phase, DlnaPhase::Stopped);
        assert!(status.desired, "退出不改写用户意图");
        let steps = h.sup.steps();
        let order = [
            "stop-signal",
            "legs-land",
            "serve",
            "byebye",
            "drain",
            "mpv-quit",
            "revoke",
            "udp-close",
        ];
        let stray: Vec<&str> = steps
            .iter()
            .copied()
            .filter(|s| !order.contains(s))
            .collect();
        assert!(stray.is_empty(), "出现序列表之外的关停步骤: {stray:?}");
        let hits: Vec<&str> = steps
            .iter()
            .copied()
            .filter(|s| order.contains(s))
            .collect();
        assert_eq!(hits.len(), order.len(), "八步未全部落地: {steps:?}");
        assert_eq!(hits, order.to_vec(), "关停次序被改动: {steps:?}");
        assert!(
            TcpListener::bind(("0.0.0.0", port)).is_ok(),
            "关停后端口仍被占住 ⇒ 监听腿没收尾"
        );
    }

    /// 判据：`Shutdown` 与 `Apply{enabled:false}` 是两种语义（纪律 11）——
    ///   前者不改意图位、后者落 `enabled=false`。
    /// 可证伪：把 `shutdown_now` 改成走 `advance(disabled)` ⇒ `desired` 断言转红；
    ///   删掉关闭臂的 `commit_intent` ⇒ 副作用序列断言转红。
    #[tokio::test]
    async fn disable_and_shutdown_differ_on_intent() {
        let port = free_port();
        let h = harness(vec![row("10.66.1.5", 24)]);
        h.sup.apply(opts(port)).await.expect("必须拿到回执");
        let mut off = opts(port);
        off.enabled = false;
        let stopped = h.sup.apply(off).await.expect("必须拿到回执");
        assert_eq!(stopped.phase, DlnaPhase::Stopped);
        assert!(!stopped.desired, "用户关闭必须落意图位");
        assert!(calls(&h).contains(&"commit:disabled".to_string()));
        h.sup.apply(opts(port)).await.expect("必须拿到回执");
        let before = calls(&h).len();
        let done = h.sup.shutdown().await;
        assert_eq!(done.phase, DlnaPhase::Stopped);
        assert!(done.desired, "进程退出不得改写意图位");
        assert!(
            !calls(&h)[before..].iter().any(|e| e.starts_with("commit:")),
            "退出腿不得落盘"
        );
    }

    /// 判据：开机恢复不重写意图位（与用户动作的唯一差别），但状态照播。
    /// 可证伪：把 `Restore` 支改成 `advance(opts, true)` ⇒ 「不得落 commit」断言转红；
    ///   删掉 `post_restore` 的投递 ⇒ 相位断言转红。
    #[tokio::test]
    async fn restore_starts_without_rewriting_intent() {
        let port = free_port();
        let h = harness(vec![row("10.66.1.5", 24)]);
        h.sup.post_restore(opts(port));
        let up = until(|| h.sup.status().phase == DlnaPhase::Running).await;
        assert!(up, "恢复腿没起线: {:?}", h.sup.status());
        let status = h.sup.status();
        assert!(status.desired);
        let events = calls(&h);
        assert!(
            !events.iter().any(|e| e.starts_with("commit:")),
            "恢复腿不得开第二个写入口: {events:?}"
        );
        assert!(events.iter().any(|e| *e == format!("emit:{STATUS_EVENT}")));
        h.sup.post_shutdown();
    }

    /// 判据：ticker 与复核腿真的接上了——注入空表后**不投任何消息**，仅靠 ticker 自发的
    ///   `Recheck` 也要把服务摘掉。
    /// 可证伪：删掉 ticker 支的 `try_send(Recheck)`，或把注入周期改成小时级 ⇒ 本用例超时转红。
    #[tokio::test]
    async fn ticker_drives_the_recheck_leg() {
        let port = free_port();
        let h = harness(vec![row("10.66.1.5", 24)]);
        h.sup.apply(opts(port)).await.expect("必须拿到回执");
        h.sup.inject_rows(Vec::new());
        let up = until(|| h.sup.status().phase == DlnaPhase::Failed).await;
        assert!(up, "ticker 未驱动复核腿");
        h.sup.post_shutdown();
    }

    /// 判据：状态机读数随本代际进入快照（`transport` 由锁外补齐，未起线与停服后为空）。
    /// 可证伪：删掉 `peek` 的补齐支 ⇒ 第二条断言转红（界面拿不到播放态）。
    #[tokio::test]
    async fn transport_snapshot_rides_the_status() {
        let h = harness(vec![row("10.66.1.5", 24)]);
        assert!(h.sup.status().transport.is_none(), "未起线没有状态机");
        h.sup.apply(opts(free_port())).await.expect("必须拿到回执");
        let status = h.sup.status();
        let transport = status.transport.expect("起线后必须带 transport 快照");
        assert!(!transport.state.is_empty(), "状态位取状态机现值");
        h.sup.shutdown().await;
        assert!(
            h.sup.status().transport.is_none(),
            "停服后状态机随代际一起析构"
        );
    }

    /// 判据：投播身份变化必须在**一个事件 tick 内**变成一次状态广播。
    ///   `DlnaStatus` 整份 emit 的口径要求界面卡片不陈旧，而 `publish` 的调用点全在相位/开关腿上，
    ///   换曲与暂停翻转一条都不经过 ⇒ 页面只能等下一次无关广播才更新。
    /// 依据：触发链 = 事件环观测身份指纹 → 投 `Action::RefreshStatus` → actor 走既有 `publish`
    ///   （唯一发射者不破，判据见 `Inner::refresh_status` 与 `events::run_event_loop`）；
    ///   逐秒漂移的位置不在此列（指纹口径见 `events::TransportIdentity`）。
    /// 可证伪：删掉 `run_event_loop` 里的指纹比对与投递 ⇒ 两条断言同红（期间无人再 publish，
    ///   末条读到的仍是起线那份载荷）；把 `refresh_status` 改成空函数 ⇒ 同红。
    #[tokio::test]
    async fn transport_identity_change_rebroadcasts_status() {
        let port = free_port();
        let h = harness(vec![row("10.66.1.5", 24)]);
        h.sup.apply(opts(port)).await.expect("必须拿到回执");
        let before = status_broadcasts(&h);
        let renderer = h.sup.renderer().expect("起线成功后状态机必须在场");
        // 来源控制点属于身份字段：换一台手机投播，卡片的「来源」行必须跟着翻。
        renderer.set_source(Some("10.66.1.9:41234".to_string()));
        // 上界是 `limits::EVENT_TICK_MS`，`until` 的 5s 预算留足一次调度抖动。
        let grew = until(|| status_broadcasts(&h) > before).await;
        assert!(grew, "投播身份变化后没有新的状态广播");
        let body = AppSink::last_payload(&h.sup.inner.sink).expect("必须有状态广播");
        assert!(
            body.contains("10.66.1.9:41234"),
            "重播的载荷没带上变化后的现值: {body}"
        );
        h.sup.post_shutdown();
    }

    /// 判据：`dlna-status-changed` 与 `dlna-mpv-install` 永不进局域网远端转发白名单
    ///   （两条文件头判据）。
    /// 可证伪：把任一事件名加进 `FORWARDED_EVENTS` ⇒ 对应断言转红。
    #[test]
    fn local_only_events_are_not_forwarded_to_remote_pages() {
        assert!(!crate::lan_control::events::FORWARDED_EVENTS.contains(&STATUS_EVENT));
        assert!(!crate::lan_control::events::FORWARDED_EVENTS.contains(&INSTALL_EVENT));
    }

    /// 判据：自动探测候选根里自装档 `writable_root()/deps/mpv` 恒在**末位**，且两档同时有
    ///   `mpv.exe` 时命中的是 `PATH` 那一档——快速安装不得盖掉用户后装的系统 mpv。
    /// 可证伪：把 `auto_roots` 里那枚 `push` 挪到函数首行 ⇒ 首条与第三条断言同时转红；
    ///   整枚删掉 ⇒ 首条断言转红（自装档不再被找到）。
    /// ⚠ 候选根不读真实 `PATH`：用例把「PATH 档」当入参喂进来，✗ 不用 `env::set_var`
    ///   （进程级环境变量改全会串到并行用例）。
    #[test]
    fn auto_roots_keeps_self_installed_last_behind_path() {
        let base = std::env::temp_dir().join("pmv-auto-roots");
        let _ = std::fs::remove_dir_all(&base);
        let on_path = base.join("path-root");
        std::fs::create_dir_all(&on_path).expect("候选根必须可建");
        let hit = on_path.join("mpv.exe");
        std::fs::write(&hit, b"x").expect("假 mpv.exe 必须可写");
        let roots = auto_roots(vec![on_path.clone()]);
        assert_eq!(
            roots.first().map(|r| &r.0),
            Some(&on_path),
            "PATH 档必须整体在前"
        );
        assert_eq!(
            roots.last().map(|r| &r.0).cloned(),
            Some(writable_root().join("deps").join("mpv")),
            "自装档必须落在候选根末位"
        );
        assert!(
            roots
                .iter()
                .take_while(|r| r.0 != on_path)
                .all(|r| r.1 == 0),
            "PATH 档必须逐一直查（✗ 不得套深度做子目录遍历）"
        );
        assert_eq!(
            roots
                .into_iter()
                .find_map(|(root, depth)| find_mpv_under(&root, depth))
                .as_deref(),
            Some(hit.to_string_lossy().as_ref()),
            "两档同时命中时 PATH 优先"
        );
        std::fs::remove_dir_all(&base).expect("临时根必须可清");
    }

    /// 判据：PATH 档「根即放置处」——`mpv.exe` 只在根直查，落在其子目录里的**不算命中**；
    ///   WinGet 形态的包名子目录（带深度）才允许向下找。
    /// 依据：真机把 5 层 BFS 套在整条 PATH（含 `System32`）上 = 半盘遍历，「检测」按钮 30s+ 不回。
    /// 可证伪：给 PATH 档也传 `PROBE_WALK_DEPTH` ⇒ 第一条断言转红（子目录被搜到）。
    #[test]
    fn path_roots_are_checked_direct_only() {
        let base = std::env::temp_dir().join("pmv-path-direct");
        let _ = std::fs::remove_dir_all(&base);
        // PATH 根的子目录里放一个 mpv.exe：直查档不得命中。
        let path_root = base.join("path-root");
        let nested = path_root.join("deep").join("mpv.exe");
        std::fs::create_dir_all(nested.parent().unwrap()).unwrap();
        std::fs::write(&nested, b"x").unwrap();
        assert_eq!(
            find_mpv_under(&path_root, 0),
            None,
            "PATH 档 ✗ 不得向子目录遍历"
        );
        // 同一结构给足深度才找得到（证明「直查」而非「没扫到」）。
        assert_eq!(
            find_mpv_under(&path_root, 3).as_deref(),
            Some(nested.to_string_lossy().as_ref()),
            "带深度档必须能在子目录命中"
        );
        std::fs::remove_dir_all(&base).expect("临时根必须可清");
    }

    /// 判据：端口预探的失败定性分两档（占用 vs 其它），且两档都落在既有码表里。
    /// 可证伪：把 `port_bind_code` 写成恒回 `tcp-busy` ⇒ 第二条断言转红。
    #[test]
    fn port_bind_code_splits_conflict_from_other_failures() {
        let busy = std::io::Error::from(std::io::ErrorKind::AddrInUse);
        assert_eq!(port_bind_code(&busy), "tcp-busy");
        let other = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert_eq!(port_bind_code(&other), "start-failed");
        for code in [port_bind_code(&busy), port_bind_code(&other)] {
            assert!(model::ERROR_CODES.contains(&code), "码表外取值: {code}");
        }
    }

    /// 判据：`ProbeResult` 的三档形状——没找到 ⇒ 全空；找到但版本行不是 mpv ⇒
    ///   `found=true` + 空版本（界面分「没装」与「版本未知」两档文案）。
    /// 可证伪：把「版本读不出」折成 `found=false` ⇒ 第二条断言转红。
    #[test]
    fn probe_result_keeps_found_apart_from_version() {
        let miss = probe_mpv("Z:\\definitely-not-here\\mpv.exe");
        assert!(!miss.found);
        assert!(miss.path.is_empty() && miss.version.is_empty());
        // 用测试自身当「存在但不是 mpv」的可执行档：`--version` 首行不是「mpv …」⇒ 版本空。
        let self_path = std::env::current_exe().expect("测试自身路径必须可读");
        let hit = probe_mpv(self_path.to_string_lossy().as_ref());
        assert!(hit.found, "存在的可执行必须报 found");
        assert!(!hit.path.is_empty());
        assert!(
            hit.version.is_empty(),
            "非 mpv 的版本行不得被当成版本号: {hit:?}"
        );
    }

    /// 判据：界面地址口径 = 「自动档挑中的网卡 : 端口」（与 `LOCATION` 默认回退同源，不是 `0.0.0.0`）。
    /// 依据：两行同段同跃点，id 字典序决胜取 `10.66.1.5`。
    /// 可证伪：把 `first_address` 改成取 `0.0.0.0` ⇒ 断言转红；删掉 id 决胜 ⇒ 结果不可复现。
    #[tokio::test]
    async fn address_is_the_auto_pick_row() {
        let port = free_port();
        let h = harness(vec![row("10.66.1.5", 24), row("10.66.1.6", 24)]);
        let status = h.sup.apply(opts(port)).await.expect("必须拿到回执");
        assert_eq!(
            status.address.as_deref(),
            Some(format!("10.66.1.5:{port}").as_str())
        );
        h.sup.post_shutdown();
    }

    /// 判据：枚举首行是虚拟网卡时，界面地址必须落到实体卡——降档与局域网选卡经
    ///   `pick_default_interface` 同源，✗ 界面不得显示手机侧够不到的虚拟卡地址。
    /// 依据：本机真表形态（虚拟卡跃点低于实体卡且排系统序前面）；样本两行跃点相同，
    ///   id 字典序本会偏袒虚拟行，只有档位键能翻盘 ⇒ 同时钉住「档位先于 id」。
    /// 可证伪：`first_address` 退回取 `rows.first()` ⇒ 断言转红（首行是虚拟卡）。
    #[tokio::test]
    async fn address_demotes_virtual_head_row() {
        let port = free_port();
        let virt = LanInterface {
            physical: false,
            ..row("172.26.224.1", 24)
        };
        let h = harness(vec![virt, row("192.168.6.142", 24)]);
        let status = h.sup.apply(opts(port)).await.expect("必须拿到回执");
        assert_eq!(
            status.address.as_deref(),
            Some(format!("192.168.6.142:{port}").as_str()),
            "实体卡必须压过跃点并列的虚拟首行"
        );
        h.sup.post_shutdown();
    }

    /// 判据：设备身份的生成门只对「空 / 只剩空白」开——非空一律原样用。
    /// 可证伪：把判据反向成 `!current.trim().is_empty()` ⇒ 前两条转红；改成恒真 ⇒ 第三条转红
    ///   （恒真会让每次起线换一枚 UDN，控制点列表堆一屏幽灵设备）。
    #[test]
    fn uuid_gate_only_fires_on_blank_values() {
        assert!(uuid_needs_generation(""));
        assert!(uuid_needs_generation(" \t "), "只剩空白按空处理");
        assert!(!uuid_needs_generation(TEST_UUID));
    }

    /// 判据：读路径的 actor 对账——消费任务没了而相位仍自述非终态 ⇒ 改判 `Failed`。
    /// ✓ 句柄留在结构里只 abort：对账读的是 `actor` 字段本身，`take` 掉它等于把判据的输入
    ///   从用例里搬走（判据就变成了「字段为空」而不是「任务已死」）。
    /// 可证伪：删掉 `peek` 的改判支 ⇒ actor 死后仍恒报 Running。
    #[tokio::test]
    async fn status_stops_lying_after_actor_death() {
        let port = free_port();
        let h = harness(vec![row("10.66.1.5", 24)]);
        h.sup.apply(opts(port)).await.expect("必须拿到回执");
        {
            let rt = lock_unpoisoned(&h.sup.inner.runtime);
            rt.actor
                .as_ref()
                .expect("装配后消费任务句柄必须在场")
                .abort();
        }
        let flagged = until(|| h.sup.status().phase == DlnaPhase::Failed).await;
        assert!(flagged, "actor 死了还在报 Running: {:?}", h.sup.status());
        assert_eq!(code(&h.sup.status()), Some("start-failed"));
    }

    /// 判据：最后一个 `Supervisor` 被丢弃（**不投** `Shutdown`）⇒ 消费任务必须自己走完同一套关停：
    ///   关停步骤落到 `udp-close`、相位进 `Stopped`、监听端口真的放开。
    /// 依据：这是 `run` 的通道断开支与循环尾**唯一**的到达路径——其余用例都投 `Shutdown` 或 abort
    ///   actor，两支都不经过 `None => break`；断言读的是 `steps` 尾档与端口，✗ 不是自算返回值。
    /// 可证伪：把 tick 腿改回主通道的 `Sender` 克隆（任务自持一枚 ⇒ `recv()` 永不 `None`），
    ///   或在断开支只 `break` 不走收尾 ⇒ `udp-close` 与端口两条断言同时转红。
    #[tokio::test]
    async fn dropping_the_last_supervisor_finishes_the_actor() {
        let port = free_port();
        let h = harness(vec![row("10.66.1.5", 24)]);
        h.sup.apply(opts(port)).await.expect("必须拿到回执");
        // 只留本体句柄：`Supervisor` 是主通道 `Sender` 的唯一持有者，丢弃它才判得出「没人持有了」。
        let inner = Arc::clone(&h.sup.inner);
        drop(h.sup);
        let closed = until(|| lock_unpoisoned(&inner.steps).contains(&"udp-close")).await;
        let steps = lock_unpoisoned(&inner.steps).clone();
        assert!(
            closed,
            "最后一个 Supervisor 析构后消费任务未收尾: {steps:?}"
        );
        assert_eq!(
            lock_unpoisoned(&inner.runtime).phase,
            DlnaPhase::Stopped,
            "收尾腿必须落 Stopped"
        );
        assert!(
            TcpListener::bind(("0.0.0.0", port)).is_ok(),
            "收尾后端口仍被占住 ⇒ 监听腿没跟着收尾: {steps:?}"
        );
    }

    /// 判据：`TestFixture::udp_stub` 为真时**发现环不起**（✗ 单测不真绑 1900），
    ///   但套接字把手与上下文照常在位——前者供关停序的 byebye 腿有可挂对象，
    ///   后者是换代口径（判据见 `Inner::start_discovery` 的桩支）。
    /// 可证伪：把注入档的判断删掉 ⇒ 第四条腿进 `legs`，计数断言转红（且没网 / 1900 被占的
    ///   机器上开套接字会直接把起线判成失败）。
    #[tokio::test]
    async fn discovery_leg_is_skipped_under_stub() {
        let h = harness(vec![row("10.66.1.5", 24)]);
        h.sup.apply(opts(free_port())).await.expect("必须拿到回执");
        let live = lock_unpoisoned(&h.sup.inner.runtime);
        assert_eq!(live.legs.len(), 3, "注入档只该起 IPC / 回灌 / 事件三条腿");
        assert!(live.ssdp_ctx.is_some(), "上下文仍要留存（换代口径）");
        drop(live);
        h.sup.post_shutdown();
    }
}
