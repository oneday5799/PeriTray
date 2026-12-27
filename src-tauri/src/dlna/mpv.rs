//! DLNA 投播的渲染腿：mpv 子进程治理（拉起 / 清尸握手 / 关停）与命名管道 JSON IPC。
//!
//! 依赖：`tokio`（Windows 命名管道 + `io-util` 读写半区 + `sync` + `time`）、`serde_json`（IPC 帧）、
//!   `dlna::model`（`MpvEvent` 与 `limits`）、`process`（日志）
//! 提供：`MpvClient` —— 命令面（load / play / pause / stop / seek / volume / mute）、
//!   属性回灌循环与关停腿
//!
//! ✓ 本模块只产 `model::MpvEvent`：回灌方向是 mpv → renderer，装配与退出腿在 `runtime`。
//! ✗ 不 import `renderer`：反向依赖会让进程治理与状态机互相牵住，两侧也都失去单测的位置。
//! ✓ 拉起的子进程一律挂进 kill-on-close 作业对象（判据见 `spawn_process` 与 `JobHandle`）：
//!   **父亡子随亡**——关停收尾要的是「已建进程一定被收掉」这一事实，而三条退出腿只投递关停、
//!   `std::process::exit` 不等收尾，mpv 又以 `--idle=yes --keep-open=yes` 起线永不自退，
//!   于是「已停服 / 已退出却还在出声」这一整类残留（惰性重拉抢在关停之前、起服中途失败、
//!   退出腿被截断）都由作业对象在**内核层**兜住。
//!   ✗ 不得把这条兜底换成「退出腿里加一次有界 join」——那条只覆盖被 poll 到的那一档，
//!   且给退出加阻塞（判据见 `runtime::stop_current` 的耗时上界链）。
//! 位置：作业对象的建立与挂载只在 `spawn_process`，优雅关停链仍在 `quit`，两者各自成立。

use std::collections::HashMap;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt as _;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt, ReadHalf, WriteHalf};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};
use tokio::sync::{mpsc, oneshot, watch};
// `Notify` 只给测试档的停车点用（判据见 `Park`）：留在顶部清单里就是生产构建的未使用导入。
#[cfg(test)]
use tokio::sync::Notify;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};

use crate::dlna::model::{limits, MpvEvent};
use crate::process::{append_log, append_verbose_log};
use crate::state::lock_unpoisoned;

// ── 客户端：构造与注入口 ────────────────────────────────

/// mpv 子进程与 IPC 管道的持有者。
/// 位置：进程句柄、连接槽与事件出口都在 `Shared`，本类型只是它的 `Arc` 把手——
///   方法面各处先取快照再放锁，✗ 不得把句柄复制到别处。
pub struct MpvClient {
    shared: Arc<Shared>,
}

impl MpvClient {
    // ✓ 构造只做「无副作用的装配」：进程、管道、解析任务一律由 `ensure_running` 按需建立。
    //   依据：装配期 `renderer::Renderer::new(Arc<MpvClient>)` 就持有本句柄，构造里碰外部资源
    //   等于把「开服务」变成隐式副作用。
    // ✗ 易失初值（起线音量、mpv 路径）只能经下面的 `set_*` 由调用侧传入，本模块不读 `Config`。
    //   依据：会话音量落盘会把易失值带进配置，两处读同一份配置就会各写一份口径。
    // ✓ clippy 的 `new_without_default` 豁免只挂在 `new` 上：本类型有意不提供 `Default`；
    //   豁免上提到 `impl` 或模块会让后续新增的裸 `fn new` 静默脱保。
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Self {
            shared: Arc::new(Shared::new()),
        }
    }

    /// 注入会话音量初值（0–100）。位置：起线 `--volume=` 在此取值。
    pub fn set_initial_volume(&self, vol: u8) {
        self.shared.initial_volume.store(vol, Ordering::SeqCst);
    }

    /// 注入 mpv 可执行文件路径（探测结果的口径在 `runtime` 侧）；空串 = 回落 `DEFAULT_EXE`。
    pub fn set_exe_path(&self, path: &str) {
        let trimmed = path.trim();
        *lock_unpoisoned(&self.shared.exe_path) = if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        };
    }

    /// 测试构造：命令面恒回成功的桩体（判据见 `Shared::stub`）。
    /// 位置：状态机 / SOAP / 装配三侧的用例都取这一支，✗ 不得在别的模块再写一份「假渲染腿」
    ///   ——假在别处就等于给同一类时序问题开第二个口径。
    #[cfg(test)]
    pub(crate) fn stubbed() -> Self {
        let client = Self::new();
        client.shared.stub.store(true, Ordering::SeqCst);
        client
    }

    /// 本客户端是否走桩。✗ 生产编译图里不存在本判定（字段 `cfg(test)`）。
    #[cfg(test)]
    fn is_stub(&self) -> bool {
        self.shared.stub.load(Ordering::SeqCst)
    }

    /// 测试读点：关闭位（判据见 `runtime::Inner::abort_all` 的渲染腿收尾）。
    #[cfg(test)]
    pub(crate) fn is_closed_for_tests(&self) -> bool {
        self.shared.closed.load(Ordering::SeqCst)
    }

    /// 测试读点：进程槽是否有主（判据见 `spawn_process` 的两道守卫）。
    #[cfg(test)]
    pub(crate) fn child_pid_for_tests(&self) -> Option<u32> {
        self.child_pid()
    }
}

// ── 节拍 ────────────────────────────────────────────────

/// 起线连接窗口的退避间隔。依据：mpv 建管道实例在进程冷启（含用户脚本加载）之后，
///   200ms 是「不空转、也不误判启动失败」的量级。
const CONNECT_RETRY_MS: u64 = 200;
/// 装填段（清尸握手 + 拉起 + 连接 + 握手 + 八项订阅，含全部重试轮）的总时长上限。
/// 依据：控制点约 10s 超时是硬上界——本上限 8s 加收尾强杀宽限（`KILL_GRACE_MS` = 1s）仍在
///   界内；8s 本身与慢盘上 mpv 冷启（读配置 + 挂脚本）的最坏形态同量级。
/// ✓ 计时起点在清尸握手之前：握手的 1s（`ORPHAN_QUIT_WAIT_MS`）同样吃这份额度，
///   ✗ 不得把 `setup_start` 挪到握手之后——那是给同一条路径上的一项漏记账。
/// 位置：连接窗口只由本常量给一次，`ensure_running_gated` 把它换算成截止时刻注入每一轮。
/// ✗ 单轮不得自持独立窗口：一轮 8s 乘上 `SETUP_ROUNDS` 就是 24s，控制点早已放弃投播。
const SETUP_BUDGET_MS: u64 = 8000;
/// 一轮「连接 + 注册观察」的重试上限。依据：观察注册失败多半是管道名被旧实例占住的
///   瞬时窗口，轮数只兜这一类；总时长仍由 `SETUP_BUDGET_MS` 收口，过线立刻放弃。
const SETUP_ROUNDS: u32 = 3;
/// 清尸握手等孤儿退出的上限。依据：`quit` 是同步命令、mpv 收尾在百毫秒级，1s 已含五倍余量；
///   过线后 ✗ 不得升级成按映像名批量杀（判据见 `reap_orphan`）。
/// ✓ 本项已计入装填段（不计入的后果就是给同一条路径漏了一个上界，判据见 `SETUP_BUDGET_MS`）。
const ORPHAN_QUIT_WAIT_MS: u64 = 1000;
/// 握手中「管道名是否已释放」的轮询间隔。
const ORPHAN_POLL_MS: u64 = 100;
/// 单条命令等回复的上限。依据：mpv 命令面是毫秒级，4s 未回即认定这条连接不健康，
///   置死位交给下条命令惰性重拉——继续等只会把上游 SOAP 一起拖死（控制点约 10s 超时）。
/// ✓ 名字点明「等 mpv 回一帧」，与 `limits::COMMAND_TIMEOUT_MS`（actor 请求腿等回执，另一枚值）
///   分名分义：跨模块同名不同值会被按 `limits::` 前缀检索的人读成同一枚。
/// 位置：本模块的命令超时只在这一处定义，消费点是 `dispatch`。
const IPC_REPLY_TIMEOUT_MS: u64 = 4000;
/// 单帧写入的上限。依据：管道输出缓冲满 = mpv 已经不在读，继续写只会一直挂着。
const WRITE_TIMEOUT_MS: u64 = 2000;
/// 发完 `quit` 后等子进程自行退出的时长。
const QUIT_GRACE_MS: u64 = 1000;
/// `kill` 之后等子进程被回收的时长。
const KILL_GRACE_MS: u64 = 1000;
/// 等退轮询间隔。依据：关停腿不在热路径上，100ms 足够。
const REAP_POLL_MS: u64 = 100;
/// 单次管道读的块大小。依据：属性流的行长远小于此，一次读基本吃掉整行。
const READ_CHUNK: usize = 8 * 1024;
/// 未指定可执行文件时的回落名。依据：`CreateProcess` 无扩展名时补 `.exe` 并按 PATH 搜索，
///   正合「用户已把 mpv 装进 PATH」的常见形态；探测顺序的口径在 `runtime` 侧。
const DEFAULT_EXE: &str = "mpv";
/// 未收到状态机传入音量时的起线初值（满量程）。
const DEFAULT_VOLUME: u8 = 100;
/// `CREATE_NO_WINDOW`：不额外弹一个控制台窗口。
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// `ERROR_FILE_NOT_FOUND`：该名字上没有任何服务端实例 = 没有孤儿，握手的成功判据。
const ERROR_PIPE_ABSENT: i32 = 2;
/// `ERROR_PIPE_BUSY`：实例都在用 = 对端活着，握手必须继续等而不是当「已释放」。
/// 依据：本机实测「向既有同名管道发完 quit 再探测」返回 `os error 231`（所有的管道范例都在
///   使用中）；码点取错就把「对端还在」误判成「探针不可用」，握手会提前收工去拉新进程。
const ERROR_PIPE_BUSY: i32 = 231;

// ✓ 装填段必须给控制点留位置：总额度 + 收尾强杀宽限要小于控制点约 10s 的超时，越界即编不过。
// 依据：10s 是控制点侧的超时口径（真机量级），本模块的两枚值都由它反推——单条命令等回复
//   `IPC_REPLY_TIMEOUT_MS` = 4s、装填段 `SETUP_BUDGET_MS` = 8s；清尸握手已计入装填段
//   （判据见 `ensure_running_gated` 的计时起点），故不等式里不再单列 `ORPHAN_QUIT_WAIT_MS`，
//   漏记那一幕的账由「计时起点」兜，✗ 不得改回「握手后起表」。
// 位置：这条不等式只在编译期查一次，✗ 不得只写进用例（用例跑得完不代表常量没被人改大）。
const _: () = assert!(SETUP_BUDGET_MS + KILL_GRACE_MS < 10_000);

/// `observe_property` 的订阅表：观察 id → 属性名（八项与 `MpvEvent` 的变体同源）。
/// ✓ 增删属性必须同批改 `MpvEvent` 与 `property_event` 的映射，否则新属性会静默丢弃。
/// 依据：`observe_property` 会立刻回推一次现值，等价一次全量同步，故 GET 族动作只读
///   状态机缓存、零 IPC 往返。
const OBSERVED: &[(i64, &str)] = &[
    (1, "pause"),
    (2, "time-pos"),
    (3, "duration"),
    // ✓ EOF 信号只认 `eof-reached`：deps 的 mpv v0.42.0 实测 `eof-reason` 整条属性
    //   `property not found`（订阅永不落值），而 keep-open 播完时 `end-file` 根本不发、
    //   `idle-active` 不回弹，只有 `eof-reached` 变 true 且会推变化帧。
    (4, "eof-reached"),
    (5, "volume"),
    (6, "mute"),
    (7, "media-title"),
    (8, "idle-active"),
];

// ── 帧与共享状态 ────────────────────────────────────────

/// 下发给解析泵的一帧命令；回复经 `reply` 回到调用侧。
struct IpcFrame {
    args: Vec<Value>,
    reply: oneshot::Sender<CommandReply>,
}

/// 一条命令的收发结果：`result` 是命令成没成，`data` 只供日志（握手取播放器版本）。
struct CommandReply {
    result: Result<(), String>,
    data: Option<Value>,
}

/// 当前连接的持有物：命令侧只有投递入口，管道句柄归解析泵独占。
/// ✓ 条目表（`Pending`）不进本结构：它的登记与取数只在解析泵里发生，多留一份句柄就是
///   给「命令侧绕过泵自己翻表」留口子。
struct Link {
    gen: u64,
    frames: mpsc::UnboundedSender<IpcFrame>,
}

/// 请求 id → 等待中的回复通道。
/// ✓ id 只能由解析泵分配，且「登记」必须与「写管道」在同一处顺序执行（写在登记之前
///   会让先到的回复找不到主）。
struct Pending {
    next_id: i64,
    map: HashMap<i64, oneshot::Sender<CommandReply>>,
}

impl Pending {
    /// 分配 id 并登记回复通道，顺带回收接收方已离开（调用侧已超时）的条目。
    fn register(&mut self, reply: oneshot::Sender<CommandReply>) -> i64 {
        self.map.retain(|_id, waiter| !waiter.is_closed());
        self.next_id += 1;
        let id = self.next_id;
        self.map.insert(id, reply);
        id
    }

    /// 取出某个 id 的登记；取不到 = 配对失败。
    fn take(&mut self, id: i64) -> Option<oneshot::Sender<CommandReply>> {
        self.map.remove(&id)
    }
}

/// 跨任务共享的客户端状态。
/// ✓ 本模块 `std::sync::Mutex` 的临界区只做纯内存动作（架构纪律 1 → Wiki 13 §1）：
///   取克隆、置原子位、搬 `Option`；✗ 不得在持锁期间 await 或碰进程 / 管道。
/// ✓ 任意时刻最多持有本模块一把锁（锁序白名单里没有本模块的边，嵌套即按缺陷处理）。
/// 位置：进程句柄与连接槽只在这里，别处一律经方法取快照后放锁再操作。
struct Shared {
    /// 串行化「清尸 + 拉起 + 连接 + 注册观察」，避免并发首命令重复拉起进程。
    /// ⚠ 本字段是 `tokio` 异步锁，跨 await 持锁：`state::lock_unpoisoned` 只治 `std` 锁，
    ///   异步锁无中毒语义（拿不到锁只会等待），故这里的 `.lock().await` 不受那条口径管。
    connect_lock: tokio::sync::Mutex<()>,
    /// 管道名。生产恒为 `limits::PIPE_NAME`；测试注入唯一名，同进程多测互不抢。
    pipe_name: Mutex<String>,
    exe_path: Mutex<Option<String>>,
    sink: Mutex<Option<mpsc::UnboundedSender<MpvEvent>>>,
    link: Mutex<Option<Link>>,
    child: Mutex<Option<Child>>,
    /// 连接世代：每次成功装填 +1，`run_ipc_loop` 据此判断「我盯的那条管道是否已断」。
    gen: AtomicU64,
    /// 已断连接的世代水位（单调不回退）。
    broken_gen: watch::Sender<u64>,
    /// 进程或管道已亡 / 命令超时 → 下条命令惰性重拉。
    dead: AtomicBool,
    /// `quit` 之后不再重拉（退出腿的幂等位）。
    closed: AtomicBool,
    /// 起线 `--volume=` 的初值，由状态机侧的缓存现值经 `set_initial_volume` 注入。
    initial_volume: AtomicU8,
    /// 随父终止用的作业对象句柄（判据见模块头与 `spawn_process`）。
    /// ✓ 唯一持有者是本字段：✗ 不得把句柄再存一份到别处——「最后一个句柄关闭」是内核收掉
    ///   作业内全部进程的触发点，多一份持有者就把「父亡子随亡」推迟成「某处忘了放才亡」。
    /// 依据：本客户端随代际析构 ⇒ 关闭发生在「上一代已经没人管」那一刻，正是残留该收口的时刻。
    /// 位置：建立与挂载只在 `spawn_process`（`None` = 建立失败，已记日志，优雅关停链照旧兜底）。
    job: Mutex<Option<JobHandle>>,
    /// 测试桩位：置位后命令面恒回成功且**不就绪等待**，✗ 不拉进程也不碰管道。
    /// 依据：状态机侧的用例要证的是「指令下发之后如何落值」，真客户端在这里必然先吃一次
    ///   「进程起不来」的失败（本机上没有 mpv），断言就变成了测进程治理；桩体让 await 恒
    ///   立即可续，兜底腿的时序才由 `yield_now` 决定而不是由外部进程决定。
    /// 位置：字段本身 `cfg(test)` ⇒ 桩体进不了生产编译图；判定只经 `MpvClient::is_stub`。
    #[cfg(test)]
    stub: AtomicBool,
    /// 并发用例的停车点（判据与用法见 `Park`）。
    #[cfg(test)]
    park: Park,
}

/// 并发用例把 `quit` 钉在「拆连接槽之前」的停车点。
/// ✓ 只在测试编译图里存在（字段 `cfg(test)`），✗ 生产路径不得由它派生任何分支。
/// 判据：测「关停收尾与装填临界区互斥」必须能把一方停在临界区内——否则交错由调度决定，
///   用例只在偶尔复现，等于没有防线。
/// 依据：`Notify` 的许可语义让「先发后等」也不丢事件，用例不必再自己轮询到位。
/// 位置：停车点只长在 `quit`；其它用例不装载 ⇒ `armed` 恒 false，整段是空操作。
#[cfg(test)]
#[derive(Default)]
struct Park {
    armed: AtomicBool,
    arrived: Notify,
    release: Notify,
}

/// kill-on-close 作业对象的句柄包装：析构即 `CloseHandle` ⇒ 内核收掉作业里的全部进程。
/// ✓ 不提供 `Clone`、✗ 不得把句柄另存一份到别处：`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` 的
///   触发条件是「作业对象的最后一个句柄关闭」，多一份持有者就把随父终止推迟到那份也放掉为止。
/// 位置：唯一持有者是 `Shared::job`。
struct JobHandle(HANDLE);

// SAFETY: 包装里只是内核对象引用（`HANDLE` 本质是整数别名），从不被解引用；作业对象的建立、
//   查询与关闭都走 kernel32 的线程安全入口，且它只经 `Mutex<Option<JobHandle>>` 跨线程搬运。
unsafe impl Send for JobHandle {}

impl Drop for JobHandle {
    fn drop(&mut self) {
        // 关闭失败只可能是「句柄已无效」，与目标状态一致（无状态后果），✗ 无需上抛。
        unsafe { CloseHandle(self.0) };
    }
}

/// 建一枚带 kill-on-close 位的作业对象；任一步失败给 `None`（调用侧只降级，不影响拉起）。
/// ✓ 限制度必须在返回句柄之前落位：一枚不带 kill 位的作业对象比没有作业更糟——
///   「已挂作业」看起来成立，实际不会随父收掉进程。
/// 依据：`SetInformationJobObject` 用的是 `JobObjectExtendedLimitInformation` 的
///   `BasicLimitInformation.LimitFlags`，`windows-sys` 里同一位叫
///   `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`（0x2000，与文档名 `KILL_ON_JOB` 同值异名）。
/// 位置：作业对象的建立只在这一处，缓存与挂载在 `MpvClient::spawn_process`。
fn create_kill_on_close_job() -> Option<JobHandle> {
    let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if handle.is_null() {
        append_log(&format!(
            "[dlna/mpv] CreateJobObjectW failed: {}",
            std::io::Error::last_os_error()
        ));
        return None;
    }
    let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    let applied = unsafe {
        SetInformationJobObject(
            handle,
            JobObjectExtendedLimitInformation,
            &info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION as *const core::ffi::c_void,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    if applied == 0 {
        append_log(&format!(
            "[dlna/mpv] SetInformationJobObject failed: {}",
            std::io::Error::last_os_error()
        ));
        // 这一枚是本函数自建的、尚未交给任何人的句柄，出错路径必须自己关掉（否则每次装填漏一枚）。
        unsafe { CloseHandle(handle) };
        return None;
    }
    Some(JobHandle(handle))
}

impl Shared {
    fn new() -> Self {
        let (broken_gen, _rx) = watch::channel(0u64);
        Self {
            connect_lock: tokio::sync::Mutex::new(()),
            pipe_name: Mutex::new(limits::PIPE_NAME.to_string()),
            exe_path: Mutex::new(None),
            sink: Mutex::new(None),
            link: Mutex::new(None),
            child: Mutex::new(None),
            gen: AtomicU64::new(0),
            broken_gen,
            dead: AtomicBool::new(true),
            closed: AtomicBool::new(false),
            initial_volume: AtomicU8::new(DEFAULT_VOLUME),
            job: Mutex::new(None),
            #[cfg(test)]
            stub: AtomicBool::new(false),
            #[cfg(test)]
            park: Park::default(),
        }
    }
}

// ── 方法面与内部 ────────────────────────────────────────

impl MpvClient {
    /// 确保 mpv 进程在跑且管道可收发（含起线的清尸握手与 200ms 退避重试）。
    /// ✓ 连接串行化只在**本包装层**：`connect_lock` 覆盖「握手 + 拉起 + 建连 + 装填」整段，
    ///   并发调用者因此共享同一条管道；内层 `ensure_running_gated` 不自锁，
    ///   ✗ 不得被别处直接调用（绕过闸门等于两个调用者各拉一个 mpv 进程）。
    /// ✓ 关停腿 `quit` 走的是**同一把**锁：否则「`quit` 清空进程槽」与「判槽位为空即拉起」
    ///   之间没有互斥，quit 之后仍会留下一台没人持有句柄的 mpv（判据见 `quit`）。
    pub async fn ensure_running(&self) -> Result<(), String> {
        #[cfg(test)]
        if self.is_stub() {
            return Ok(());
        }
        let connect_gate = self.shared.connect_lock.lock().await;
        let result = self.ensure_running_gated().await;
        drop(connect_gate);
        result
    }

    async fn ensure_running_gated(&self) -> Result<(), String> {
        if self.shared.closed.load(Ordering::SeqCst) {
            return Err("mpv client is closed".to_string());
        }
        // 进程死亡双线索之一（`try_wait`）：先回收已退出的子进程再决定是否重建。
        // 双线索之二（管道 EOF）由解析泵置 `dead` 并清连接槽。
        if self.process_exited() {
            self.drop_link("mpv process exited");
        }
        if self.shared.dead.load(Ordering::SeqCst) {
            self.drop_link("mpv ipc marked unhealthy");
        }
        if self.link_gen().is_some() {
            return Ok(());
        }
        // 进程还在、连接没了 = 上一轮连接窗口没等到管道，直接续连；否则先清尸再拉起。
        // ✓ 装填总预算从这一刻（清尸握手之前）起算，判据见 `SETUP_BUDGET_MS`：握手那一秒
        //   同样吃这份额度，下面的每一轮只花剩余额度。
        let setup_start = Instant::now();
        let setup_deadline = setup_start + Duration::from_millis(SETUP_BUDGET_MS);
        if self.child_pid().is_none() {
            self.reap_orphan().await;
            self.spawn_process()?;
        }
        let mut last = String::from("mpv ipc setup never ran");
        for round in 1..=SETUP_ROUNDS {
            match self.connect_and_install(setup_deadline).await {
                Ok(()) => return Ok(()),
                Err(err) => {
                    last = err;
                    append_verbose_log(&format!(
                        "[dlna/mpv] ipc setup round {round}/{SETUP_ROUNDS} failed: {last}"
                    ));
                    // ✓ 额度用尽立刻收手：续一轮就是再吃一次握手（≤2s 写 + 1s 等退）+ 连接窗口。
                    if Instant::now() >= setup_deadline {
                        break;
                    }
                    // 进程若在两轮之间退出，重拉一次（含再握手），下一轮继续。
                    if self.child_pid().is_none() || self.process_exited() {
                        self.reap_orphan().await;
                        if let Err(err) = self.spawn_process() {
                            last = err;
                            break;
                        }
                    }
                }
            }
        }
        // 连接始终建不起来：这个进程已经不受我们控制，留下它就是一台关不掉的出声机器，
        // 所以只杀**自己拉起来的那个 pid**（判据同 `reap_orphan`），并把失败上抛。
        // ✓ 上抛的失败必须带「实际花掉的毫秒数」：控制点在 10s 处已经放弃这条 SOAP，
        //   装填段究竟吃到没吃到预算只有靠这条日志核对（依据见 `SETUP_BUDGET_MS`）。
        append_verbose_log(&format!(
            "[dlna/mpv] ipc setup gave up after {}ms of the {SETUP_BUDGET_MS}ms budget",
            setup_start.elapsed().as_millis()
        ));
        self.abort_spawned("ipc never became reachable").await;
        Err(last)
    }

    /// 以 `replace` 语义装载 URL（空 URI 的「清空」语义在 `renderer` 侧处理）。
    pub async fn load_url(&self, url: &str) -> Result<(), String> {
        self.request(vec![
            Value::from("loadfile"),
            Value::from(url),
            Value::from("replace"),
        ])
        .await
    }

    /// 继续播放。
    pub async fn play(&self) -> Result<(), String> {
        self.set_property("pause", Value::Bool(false)).await
    }

    /// 暂停。
    pub async fn pause(&self) -> Result<(), String> {
        self.set_property("pause", Value::Bool(true)).await
    }

    /// 停止并释放当前曲目。
    /// ✓ 老版本 mpv 无 `stop` 命令时的退路（改发 `loadfile ""`）只在本函数内加。
    /// ✗ `renderer` / `soap` 侧不得各补一个「版本不够就换路子」的分支。
    /// 依据：命令缺席时 mpv 回 `{"error":"…"}` 而不是断连（见 `decode_line` 的回复分支），
    ///   可选修法只有换命令；真机报「按了没反应」才启用退路，本层不判版本。
    /// 位置：`stop` 命令只在这一处发出。
    pub async fn stop(&self) -> Result<(), String> {
        self.request(vec![Value::from("stop")]).await
    }

    /// 相对时间定位（秒）。
    pub async fn seek_seconds(&self, sec: u64) -> Result<(), String> {
        self.request(vec![
            Value::from("seek"),
            Value::from(sec as f64),
            Value::from("absolute"),
        ])
        .await
    }

    /// 会话音量（0–100）。✗ 不碰系统主音量。
    pub async fn set_volume(&self, vol: u8) -> Result<(), String> {
        // 记住这份音量：惰性重拉后的新进程按它起线，否则断线自愈会把用户调好的音量弹回满量程。
        let result = self.set_property("volume", Value::from(vol as u64)).await;
        if result.is_ok() {
            self.set_initial_volume(vol);
        }
        result
    }

    /// 会话静音。✗ 不碰系统主音量。
    pub async fn set_mute(&self, mute: bool) -> Result<(), String> {
        self.set_property("mute", Value::Bool(mute)).await
    }

    /// 优雅退出（`quit` 命令 + 超时兜底 + 日志轨迹）。
    /// ✓ 关停轨迹必须落标准级日志：真机验收「无孤儿出声」靠它核对。
    /// ✓ 整段收尾必须坐在 `connect_lock` 里（判据见 `ensure_running`）：置关闭位、拆连接槽、
    ///   等退与强杀是一个整体——不持锁时并发的 `ensure_running` 能在「槽位已被清空」之后
    ///   才走到拉起那一步，关停止损的那一拍正好错过这个新进程。
    ///   代价 = 最坏多等一轮装填（`SETUP_BUDGET_MS` 量级），此刻服务已在关停，可接受。
    /// ⚠ 自锁核查：本函数用的 `dispatch` / `drop_link` / `wait_child_exit` / `kill_child`
    ///   都不取 `connect_lock`（`dispatch` 明示「✗ 不负责拉起」），故持锁不与自身重入相抵。
    pub async fn quit(&self) {
        let connect_gate = self.shared.connect_lock.lock().await;
        self.shared.closed.store(true, Ordering::SeqCst);
        #[cfg(test)]
        if self.is_stub() {
            return;
        }
        let pid = self.child_pid();
        if self.link_gen().is_some() {
            // quit 的往返结果一律不影响后面的等退与强杀兜底，故只记不抛。
            // ⚠ mpv 退出前通常不回这帧，「closed before reply」是正常形态，不是失败。
            match tokio::time::timeout(
                Duration::from_millis(WRITE_TIMEOUT_MS),
                self.dispatch(vec![Value::from("quit")]),
            )
            .await
            {
                Ok(Ok(reply)) => {
                    append_verbose_log(&format!("[dlna/mpv] quit round-trip: {:?}", reply.result))
                }
                Ok(Err(err)) => {
                    append_verbose_log(&format!("[dlna/mpv] quit not delivered: {err}"))
                }
                Err(_elapsed) => append_log("[dlna/mpv] quit timed out, falling back to kill"),
            }
        }
        // ✓ 并发用例的停车点（判据见 `Park`）：生产编译图里整段不存在。
        #[cfg(test)]
        if self.shared.park.armed.load(Ordering::SeqCst) {
            self.shared.park.arrived.notify_one();
            self.shared.park.release.notified().await;
        }
        self.drop_link("client quit");
        if !self.wait_child_exit(QUIT_GRACE_MS).await {
            if let Some(pid) = pid {
                self.kill_child();
                append_log(&format!(
                    "[dlna/mpv] mpv pid {pid} ignored quit within {QUIT_GRACE_MS}ms, killed by pid"
                ));
            }
            self.wait_child_exit(KILL_GRACE_MS).await;
        }
        append_log(&match pid {
            Some(pid) => format!("[dlna/mpv] renderer leg stopped (pid {pid})"),
            None => "[dlna/mpv] renderer leg stopped (no process)".to_string(),
        });
        // ✓ 显式放锁在收尾之后：早放会让 `ensure_running` 与本函数的日志轨迹交错。
        drop(connect_gate);
    }

    /// 常驻读循环：登记事件出口并盯住当前这一代管道，返回即代表该管道已断。
    /// ✓ 装配顺序必须**先**调本方法登记 `sink` 再下发命令（测试同款顺序）：未登记时属性
    ///   事件按「快照会被下一次变化覆盖」丢弃，起播首帧的曲名 / 进度就可能一直缺席。
    /// ✓ 管道句柄归 `ensure_running` 拉起的解析泵独占，本方法 ✗ 不重复读管道——
    ///   两处读同一条管道会让回复随机丢失（谁抢到算谁）；也 ✗ 不在此拉起进程：
    ///   拉起权只在命令侧，否则多订阅一路就多拉一个 mpv。
    pub async fn run_ipc_loop(&self, sink: mpsc::UnboundedSender<MpvEvent>) {
        *lock_unpoisoned(&self.shared.sink) = Some(sink);
        #[cfg(test)]
        if self.is_stub() {
            return;
        }
        let mut watcher = self.shared.broken_gen.subscribe();
        loop {
            let Some(gen) = self.link_gen() else {
                if self.shared.closed.load(Ordering::SeqCst) {
                    append_verbose_log("[dlna/mpv] ipc loop ended before any pipe");
                    return;
                }
                tokio::time::sleep(Duration::from_millis(CONNECT_RETRY_MS)).await;
                continue;
            };
            // 发送端随客户端一起活着，`Err` 只在整份状态被析构时出现——那时也没有管道可等了。
            if watcher.wait_for(|seen| *seen >= gen).await.is_err() {
                append_verbose_log("[dlna/mpv] ipc loop watcher released");
                return;
            }
            append_verbose_log(&format!(
                "[dlna/mpv] ipc loop for gen {gen} returned: pipe broken"
            ));
            return;
        }
    }

    // ── 命令面内部 ──────────────────────────────────────

    /// 设一个 mpv 属性（暂停 / 音量 / 静音族）。
    async fn set_property(&self, name: &str, value: Value) -> Result<(), String> {
        self.request(vec![Value::from("set_property"), Value::from(name), value])
            .await
    }

    /// 确保在跑后下发一帧命令。
    async fn request(&self, args: Vec<Value>) -> Result<(), String> {
        #[cfg(test)]
        if self.is_stub() {
            return Ok(());
        }
        self.ensure_running().await?;
        self.dispatch(args).await?.result
    }

    /// 把一帧命令投给当前连接的解析泵并等回执（✗ 不负责拉起，供起线握手内部复用）。
    async fn dispatch(&self, args: Vec<Value>) -> Result<CommandReply, String> {
        let Some(tx) = self.link_sender() else {
            self.shared.dead.store(true, Ordering::SeqCst);
            return Err("mpv ipc is not connected".to_string());
        };
        let (reply, waiter) = oneshot::channel();
        if tx.send(IpcFrame { args, reply }).is_err() {
            self.shared.dead.store(true, Ordering::SeqCst);
            return Err("mpv ipc pump has stopped".to_string());
        }
        match tokio::time::timeout(Duration::from_millis(IPC_REPLY_TIMEOUT_MS), waiter).await {
            Ok(Ok(reply)) => Ok(reply),
            // 泵在回复前退出：连接已亡。
            Ok(Err(_dropped)) => {
                self.shared.dead.store(true, Ordering::SeqCst);
                Err("mpv ipc closed before reply".to_string())
            }
            Err(_elapsed) => {
                self.shared.dead.store(true, Ordering::SeqCst);
                Err(format!(
                    "mpv command timed out after {IPC_REPLY_TIMEOUT_MS}ms"
                ))
            }
        }
    }

    /// 当前连接的投递入口；无连接给 `None`（取完即放锁，✗ 不在持锁区 await）。
    fn link_sender(&self) -> Option<mpsc::UnboundedSender<IpcFrame>> {
        lock_unpoisoned(&self.shared.link)
            .as_ref()
            .map(|link| link.frames.clone())
    }

    fn link_gen(&self) -> Option<u64> {
        lock_unpoisoned(&self.shared.link).as_ref().map(|l| l.gen)
    }

    /// 拆掉当前连接：放下槽位即让泵收到通道关闭而自己收尾（不动进程）。
    fn drop_link(&self, reason: &str) {
        let taken = {
            let mut link = lock_unpoisoned(&self.shared.link);
            let taken = link.take();
            if taken.is_some() {
                self.shared.dead.store(true, Ordering::SeqCst);
            }
            taken
        };
        if let Some(link) = taken {
            append_verbose_log(&format!(
                "[dlna/mpv] dropping ipc link gen {}: {reason}",
                link.gen
            ));
        }
    }

    // ── 进程治理 ────────────────────────────────────────

    fn child_pid(&self) -> Option<u32> {
        lock_unpoisoned(&self.shared.child)
            .as_ref()
            .map(|child| child.id())
    }

    /// 非阻塞回收：子进程已退就清槽位并记一条。
    /// ✓ 只用 `try_wait`，✗ 不得 `wait()` 阻塞 tokio 工作线程（架构纪律 14 → Wiki 08 §4）。
    /// ⚠ 持锁区内碰进程对象的调用共三处：本函数的 `try_wait`（`GetExitCodeProcess`）、
    ///   `kill_child` 的 `kill`（`TerminateProcess`）、`child_pid` 的 `id`（`GetProcessId`）——
    ///   三者都不等待、微秒级返回，句柄已在手故也不碰名字。把 `Child` 摘出锁再操作会给并发
    ///   `ensure_running` 留下「槽位为空 = 没有进程」的窗口 ⇒ 多拉一个 mpv。
    ///   这是纪律 1「持锁区只做纯内存操作」在本模块的有意例外，✗ 不得再增加第四处。
    fn process_exited(&self) -> bool {
        // ✓ 持锁区只做 `try_wait` / 格式化 / 清槽（纯内存），日志留到块外记：`append_log` 在
        //   写线程不可用时会退回同步落盘（架构纪律 1）。
        let outcome: Result<Option<ExitStatus>, std::io::Error> = {
            let mut slot = lock_unpoisoned(&self.shared.child);
            let Some(child) = slot.as_mut() else {
                return false;
            };
            match child.try_wait() {
                Ok(Some(status)) => {
                    *slot = None;
                    Ok(Some(status))
                }
                // 仍在跑。
                Ok(None) => Ok(None),
                Err(err) => Err(err),
            }
        };
        match outcome {
            Ok(Some(status)) => {
                append_log(&format!("[dlna/mpv] mpv exited: {status}"));
                true
            }
            // 取不到状态时不擅自动作：误判「已退」会多拉一个进程，交给管道 EOF 那条线索兜。
            Ok(None) => false,
            Err(err) => {
                append_verbose_log(&format!("[dlna/mpv] try_wait failed: {err}"));
                false
            }
        }
    }

    /// 拼 mpv 的启动参数。
    /// ✓ 不屏蔽用户配置（**不加** `--no-config`）：用户在 mpv 侧配的音效 / 滤镜链路对投播同样
    ///   生效；命令行参数优先级高于配置文件，故 `--no-video` / `--force-window=no` 这类硬约束
    ///   不受用户配置影响。代价 = 投播行为随用户的 mpv 环境漂移，排障按「对照复现」口径，
    ///   ✗ 不得为了排障方便在这里偷偷加回 `--no-config`。
    /// 位置：起线参数只有这一处，✗ 不得在别处再拼一份 mpv 命令行。
    fn spawn_args(pipe: &str, volume: u8) -> Vec<String> {
        vec![
            "--no-video".to_string(),
            "--force-window=no".to_string(),
            "--idle=yes".to_string(),
            "--keep-open=yes".to_string(),
            "--really-quiet".to_string(),
            format!("--input-ipc-server={pipe}"),
            format!("--volume={volume}"),
        ]
    }

    /// 拉起子进程（`CREATE_NO_WINDOW`，句柄留存供 `try_wait` 与关停 `kill`）。
    /// ✓ pid 守卫之后必须复看 `closed`：本函数是「拉起」的唯一入口，「已关不拉新进程」要钉成
    ///   入口不变式，✗ 不得只靠调用侧在函数开头读一次标志位（其后还有 await 点，判据见 `quit`）。
    /// ✓ 作业对象先建后挂，且挂载在子进程入 `child` 槽之前完成、在锁外做（纪律 1）——
    ///   「先入槽再挂作业」会给并发读槽的一方留下不受内核兜底的窗口。
    /// 判据：随父终止这层兜底 ✗ 不得省成「反正 `quit` 会杀」——`quit` 要求有人调用，
    ///   而三处退出腿只投递关停不待收尾，起服中途失败与关停竞态都能留下一台无主进程
    ///   （判据全文见模块头）。
    /// 位置：`AssignProcessToJobObject` 在本仓只在这一条链上发生。
    fn spawn_process(&self) -> Result<(), String> {
        if self.child_pid().is_some() {
            return Ok(());
        }
        if self.shared.closed.load(Ordering::SeqCst) {
            return Err("mpv client is closed".to_string());
        }
        let job = self.job_handle();
        let exe = lock_unpoisoned(&self.shared.exe_path)
            .clone()
            .unwrap_or_else(|| DEFAULT_EXE.to_string());
        let pipe = self.pipe_name();
        let volume = self.shared.initial_volume.load(Ordering::SeqCst);
        let args = Self::spawn_args(&pipe, volume);
        let mut command = Command::new(&exe);
        command
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW);
        match command.spawn() {
            Ok(child) => {
                match job {
                    Some(handle) => self.assign_to_job(handle, &child),
                    // 作业对象建不起来 = 只剩优雅关停链这一层兜底，必须落标准级日志可查。
                    None => append_log("[dlna/mpv] no kill-on-close job available for mpv"),
                }
                append_log(&format!(
                    "[dlna/mpv] spawned mpv pid {} with volume {volume}",
                    child.id()
                ));
                *lock_unpoisoned(&self.shared.child) = Some(child);
                Ok(())
            }
            // 界面侧由 `runtime` 落 `Failed(mpv-not-found)`，这里只给开发者上下文。
            Err(err) => Err(format!("failed to spawn mpv from {exe}: {err}")),
        }
    }

    /// 取（并按需建一次）本客户端的作业对象句柄。
    /// ✓ 一个客户端只建一枚：作业是本客户端全部进程的合称，多建一枚就多一个「上一代句柄
    ///   还没放掉」的口径，随父终止的时点就不再确定。
    /// 依据：调用点在 `connect_lock` 内（判据见 `ensure_running`），故「查空 → 建 → 存」
    ///   不需要 CAS；✗ 若在锁外新增调用点，必须改成先建再比对的两步。
    /// 位置：缓存只长在 `Shared::job`。
    fn job_handle(&self) -> Option<HANDLE> {
        // ✓ 取快照即放锁再碰内核（纪律 1：`CreateJobObjectW` 不是纯内存动作）。
        let cached = lock_unpoisoned(&self.shared.job).as_ref().map(|job| job.0);
        if cached.is_some() {
            return cached;
        }
        let created = create_kill_on_close_job();
        let handle = created.as_ref().map(|job| job.0);
        *lock_unpoisoned(&self.shared.job) = created;
        handle
    }

    /// 把刚拉起的子进程挂进作业对象（判据见 `spawn_process`）。
    /// ✓ 挂载失败只记日志、✗ 不得因此判整次拉起失败：进程已受本模块持有，`quit` 与
    ///   `abort_spawned` 两条腿照旧收口，失效的只是内核层那层兜底。
    fn assign_to_job(&self, job: HANDLE, child: &Child) {
        let attached = unsafe { AssignProcessToJobObject(job, child.as_raw_handle() as HANDLE) };
        if attached == 0 {
            append_log(&format!(
                "[dlna/mpv] AssignProcessToJobObject failed for pid {}: {}",
                child.id(),
                std::io::Error::last_os_error()
            ));
        } else {
            append_verbose_log(&format!(
                "[dlna/mpv] mpv pid {pid} put in the kill-on-close job",
                pid = child.id()
            ));
        }
    }

    /// 轮询等子进程退出；`true` = 已退出（含「本来就没有进程」）。
    async fn wait_child_exit(&self, budget_ms: u64) -> bool {
        let deadline = Instant::now() + Duration::from_millis(budget_ms);
        loop {
            if self.child_pid().is_none() || self.process_exited() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(REAP_POLL_MS)).await;
        }
    }

    /// 强杀**自己拉起来的那个 pid**。
    /// 位置：持锁区内杀进程只在这一处（同 `try_wait` 的例外口径见 `process_exited`）。
    fn kill_child(&self) {
        let mut slot = lock_unpoisoned(&self.shared.child);
        if let Some(child) = slot.as_mut() {
            // 失败只可能是「进程已经退了」，与目标状态一致，故不再上抛。
            let _ = child.kill();
        }
    }

    /// 建不起连接时的兜底：清掉自己刚拉起的进程，不留「无管道可控」的出声机器。
    async fn abort_spawned(&self, reason: &str) {
        if let Some(pid) = self.child_pid() {
            append_log(&format!("[dlna/mpv] killing mpv pid {pid}: {reason}"));
            self.kill_child();
            self.wait_child_exit(KILL_GRACE_MS).await;
        }
    }

    /// 起线清尸握手：先试连既有同名管道，连上 = 上一代崩溃残留的孤儿，发 `quit` 等它退。
    /// ✓ 等不到也 **不得**按映像名批量杀进程（`taskkill` 的 `/IM mpv.exe` 形态）——那会误杀
    ///   用户自己开着的 mpv 播放进程。过线只记详细级日志并继续拉新进程：新进程抢不到管道名时
    ///   连接窗口自然失败上抛，由 `runtime` 落 `Failed`，✗ 不得在这里静默吞掉。
    /// 依据：固定管道名（`limits::PIPE_NAME`，不带代际号）是握手能连到旧孤儿的前提；
    ///   `quit` 是同步命令、mpv 收尾百毫秒级，1s 上限已含五倍余量。
    /// 位置：清尸只在这一处，✗ 命令侧不得各自补一份「先杀后拉」。
    /// ⚠ 归因残留（过线后仍活着的孤儿）：紧接着的 `connect_with_retry` 分辨不出「连上的是我们
    ///   刚拉的那个 mpv 还是活着的孤儿」——孤儿顶住名字时新 mpv 建服务端实例会失败但进程照活，
    ///   于是 `loadfile` 一类命令被发给一个我们不持句柄的进程，`quit` 腿只杀得到自己拉的那个
    ///   pid，可能留下一台关不掉的出声机器。
    ///   接受理由：命中要同时满足「孤儿在 1000ms 握手上限内不退」与「mpv 建管道失败却不退出」，
    ///     两条都缺真机数据；✗ 不得为此把管道名改成带代际号（固定名是本函数能连到旧实例的前提）。
    ///   真机核对项：日志出现「stale ipc listener found」却没等到名字释放时，比对该刻出声进程
    ///     的 pid 与「spawned mpv pid」是否同一个。
    async fn reap_orphan(&self) {
        let name = self.pipe_name();
        // 连不上 = 该名字上没有服务端实例 = 没有孤儿；这是正常起点，不是失败。
        let Ok(mut client) = ClientOptions::new().read(true).write(true).open(&name) else {
            return;
        };
        append_log("[dlna/mpv] stale ipc listener found, asking it to quit");
        // 写失败或写超时都只说明对方已经不在读；成败交给「管道名是否已释放」的轮询判定，
        // 故这一帧的结果不上抛——本函数的语义是「尽力清尸」，不是「必须清掉」。
        // ✓ 帧经 `frame_line_no_id` 拼（握手的 quit 不带 `request_id`，判据见该函数）。
        let payload = frame_line_no_id(&[Value::from("quit")]);
        let _ = tokio::time::timeout(
            Duration::from_millis(WRITE_TIMEOUT_MS),
            client.write_all(payload.as_bytes()),
        )
        .await;
        drop(client);
        let deadline = Instant::now() + Duration::from_millis(ORPHAN_QUIT_WAIT_MS);
        loop {
            match ClientOptions::new().read(true).write(true).open(&name) {
                // 探得到 = 对端还在读；这次连接只为取名而开，立刻放掉以免占住实例。
                Ok(probe) => drop(probe),
                Err(err) if err.raw_os_error() == Some(ERROR_PIPE_ABSENT) => {
                    append_log("[dlna/mpv] stale mpv quit before spawn");
                    return;
                }
                Err(err) if err.raw_os_error() != Some(ERROR_PIPE_BUSY) => {
                    append_verbose_log(&format!("[dlna/mpv] orphan probe unusable: {err}"));
                    return;
                }
                Err(_) => {}
            }
            if Instant::now() >= deadline {
                append_verbose_log(&format!(
                    "[dlna/mpv] stale mpv ignored quit within {ORPHAN_QUIT_WAIT_MS}ms; \
                     refusing to kill mpv by image name, continuing with a new process"
                ));
                return;
            }
            tokio::time::sleep(Duration::from_millis(ORPHAN_POLL_MS)).await;
        }
    }

    fn pipe_name(&self) -> String {
        lock_unpoisoned(&self.shared.pipe_name).clone()
    }

    // ── 连接与解析泵 ────────────────────────────────────

    /// 一轮「连接 + 装填 + 注册观察」；失败即拆干净这一条连接再返回错误。
    /// ✓ 连接窗口只认调用侧注入的截止时刻（`ensure_running_gated` 的总预算）。
    /// ✗ 本函数不得自算一份独立窗口（乘法的后果见 `SETUP_BUDGET_MS`）。
    async fn connect_and_install(&self, setup_deadline: Instant) -> Result<(), String> {
        let client = self.connect_with_retry(setup_deadline).await?;
        let gen = self.shared.gen.fetch_add(1, Ordering::SeqCst) + 1;
        let pending = Arc::new(Mutex::new(Pending {
            next_id: 0,
            map: HashMap::new(),
        }));
        let (frames, pump_rx) = mpsc::unbounded_channel();
        *lock_unpoisoned(&self.shared.link) = Some(Link { gen, frames });
        self.shared.dead.store(false, Ordering::SeqCst);
        tokio::spawn(run_pump(self.shared.clone(), gen, pending, pump_rx, client));
        if let Err(err) = self.setup_observers().await {
            self.drop_link("observer setup failed");
            return Err(err);
        }
        append_log(&format!("[dlna/mpv] ipc ready (gen {gen})"));
        Ok(())
    }

    /// 连接窗口：200ms 退避直到调用侧给的截止时刻（总预算判据见 `SETUP_BUDGET_MS`）。
    /// ✓ 必须带退避重试，✗ 不得「拉起后连一次就判失败」——管道实例在冷启之后才出现。
    async fn connect_with_retry(&self, deadline: Instant) -> Result<NamedPipeClient, String> {
        let name = self.pipe_name();
        // 报给调用侧的窗口值 = 进函数时距截止还剩多久。
        // ✗ 不得写成固定数字：重试轮的真实额度（总额 − 已花）要在错误文案里查得到。
        let window_ms = deadline
            .saturating_duration_since(Instant::now())
            .as_millis();
        loop {
            match ClientOptions::new().read(true).write(true).open(&name) {
                Ok(client) => return Ok(client),
                // 过线时把**最后一次**失败原因带出去：那才是用户看到的诊断。
                Err(err) => {
                    if Instant::now() >= deadline {
                        return Err(format!(
                            "mpv ipc pipe unreachable within {window_ms}ms: {err}"
                        ));
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(CONNECT_RETRY_MS)).await;
        }
    }

    /// 握手（确认双向可用）+ 八项属性订阅。
    async fn setup_observers(&self) -> Result<(), String> {
        match self.handshake_version().await {
            Ok(text) => append_verbose_log(&format!("[dlna/mpv] player reports {text}")),
            Err(err) => return Err(format!("mpv ipc handshake failed: {err}")),
        }
        for (id, name) in OBSERVED {
            // 单项订阅失败只记日志：少一路状态不值得把整条连接重来一遍。
            if let Err(err) = self
                .dispatch(vec![
                    Value::from("observe_property"),
                    Value::from(*id),
                    Value::from(*name),
                ])
                .await
            {
                append_verbose_log(&format!("[dlna/mpv] observe {name} failed: {err}"));
            }
        }
        Ok(())
    }

    async fn handshake_version(&self) -> Result<String, String> {
        let reply = self
            .dispatch(vec![
                Value::from("get_property"),
                Value::from("mpv-version"),
            ])
            .await?;
        reply.result?;
        Ok(reply
            .data
            .as_ref()
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string())
    }
}

// ── 纯函数：帧编解码与派发 ──────────────────────────────

/// 帧的公共壳：`{"command":[…]`（不含 `request_id`、不含闭合大括号与换行）。
/// 位置：字段顺序与序列化只在这里，`frame_line` 与 `frame_line_no_id` 都从它续写。
fn frame_shell(args: &[Value]) -> String {
    let mut out = String::with_capacity(64);
    out.push_str("{\"command\":[");
    for (i, arg) in args.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&arg.to_string());
    }
    out.push(']');
    out
}

/// 拼一帧下发给 mpv 的 JSON 行（`request_id` 由解析泵分配）。
/// 位置：带 id 的帧只在这里成文，✗ 命令面不得另拼一份序列化。
fn frame_line(args: &[Value], id: i64) -> String {
    let mut out = frame_shell(args);
    out.push_str(",\"request_id\":");
    out.push_str(&id.to_string());
    out.push_str("}\n");
    out
}

/// 不带 `request_id` 的帧：清尸握手那一腿没有解析泵，也就没有 id 可分配。
/// ✓ 日后给帧加字段（如 `async`）时两条腿同时生效——它们共用 `frame_shell`，
///   所以握手只需在这里补，✗ 不得在 `reap_orphan` 里手拼字面量。
/// 位置：无 id 帧的唯一拼装点。
fn frame_line_no_id(args: &[Value]) -> String {
    let mut out = frame_shell(args);
    out.push_str("}\n");
    out
}

/// 一行 mpv 回帧的分类结果。
#[derive(Debug)]
enum Incoming {
    Property(MpvEvent),
    Reply {
        id: i64,
        error: Option<String>,
        data: Option<Value>,
    },
    Ignore,
}

/// 解析一行 mpv JSON。
/// ✓ 只认 `event` / `name` / `data` / `request_id` / `error` 五个字段：seek、file-loaded 一类
///   事件对状态机没有信息量，多认一个字段就多一处会随版本漂移的面。
/// ✓ `start-file` → `Idle(false)`：连续换曲时 `idle-active` 属性值全程不变（上一首 keep-open
///   占着文件，false→false 无变化即不推属性事件），装载腿预置的 `idle=true` 便永远没人拨回；
///   `start-file` 是每次换文件必推的事件，补这条「播放器已接手」的证据。
/// ✓ `end-file` 只接「失败」形态（`file-error` 为真或 `reason=error`）→ `Eof("error")`；
///   keep-open 正常播完不发 end-file（实测 v0.42.0），播完信号走 `eof-reached`。
fn decode_line(raw: &str) -> Incoming {
    let Ok(value) = serde_json::from_str::<Value>(raw) else {
        return Incoming::Ignore;
    };
    if let Some(event) = value.get("event").and_then(Value::as_str) {
        if event == "start-file" {
            return Incoming::Property(MpvEvent::Idle(false));
        }
        if event == "end-file" {
            let failed = value.get("file-error").and_then(Value::as_bool) == Some(true)
                || value.get("reason").and_then(Value::as_str) == Some("error");
            return if failed {
                Incoming::Property(MpvEvent::Eof(Some("error".to_string())))
            } else {
                Incoming::Ignore
            };
        }
        if event != "property-change" {
            return Incoming::Ignore;
        }
        let Some(name) = value.get("name").and_then(Value::as_str) else {
            return Incoming::Ignore;
        };
        return match property_event(name, value.get("data")) {
            Some(ev) => Incoming::Property(ev),
            None => Incoming::Ignore,
        };
    }
    let Some(id) = value.get("request_id").and_then(Value::as_i64) else {
        return Incoming::Ignore;
    };
    // mpv 对成功回复写 `"error":"success"`；字段缺席（只带 data 的形态）按成功处理。
    let error = match value.get("error").and_then(Value::as_str) {
        None | Some("success") => None,
        Some(other) => Some(other.to_string()),
    };
    Incoming::Reply {
        id,
        error,
        data: value.get("data").cloned(),
    }
}

/// 属性名 + data → 契约事件。
/// ✓ 媒体卸载时 mpv 把 time-pos / duration / media-title 推成 `null`、`eof-reached` 推成
///   `false`，必须映射成 `None`；留着上一支曲的数值会让状态机一直报 PLAYING。
/// ✓ `volume` 取四舍五入再收进 0–100：mpv 回 double，截断会让 99.6 长期显示成 99；
///   用户配置可以把音量顶到 100 以上，而 UPnP 的 Volume 值域是 0–100。
/// 位置：`MpvEvent` 各变体的映射只在这里。
fn property_event(name: &str, data: Option<&Value>) -> Option<MpvEvent> {
    match name {
        "pause" => data.and_then(Value::as_bool).map(MpvEvent::Pause),
        "time-pos" => Some(MpvEvent::TimePos(data.and_then(as_seconds))),
        "duration" => Some(MpvEvent::Duration(data.and_then(as_seconds))),
        "eof-reached" => Some(MpvEvent::Eof(
            data.and_then(Value::as_bool)
                .filter(|reached| *reached)
                .map(|_| "end-of-file".to_string()),
        )),
        "volume" => data
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite())
            .map(|v| MpvEvent::Volume(clamp_volume(v))),
        "mute" => data.and_then(Value::as_bool).map(MpvEvent::Mute),
        "media-title" => Some(MpvEvent::MediaTitle(
            data.and_then(Value::as_str).map(str::to_string),
        )),
        "idle-active" => data.and_then(Value::as_bool).map(MpvEvent::Idle),
        _ => None,
    }
}

fn as_seconds(value: &Value) -> Option<f64> {
    value.as_f64().filter(|v| v.is_finite())
}

fn clamp_volume(raw: f64) -> u8 {
    raw.round().clamp(0.0, 100.0) as u8
}

/// 把一帧回帧派发给「等待中的命令」与「事件出口」。
/// ✓ 配不上对的回复（`request_id` 没有登记）只准记日志，错误回复另发一条 `CommandError`
///   让状态机知道「有命令失败了」；✗ 不得把它塞给任何仍在等待的命令——错配唤醒等于
///   把 A 命令的失败记到 B 头上。
/// 位置：配对逻辑只在这一处。
fn apply_incoming(
    pending: &Mutex<Pending>,
    sink: &Mutex<Option<mpsc::UnboundedSender<MpvEvent>>>,
    incoming: Incoming,
) {
    match incoming {
        Incoming::Property(ev) => emit(sink, ev),
        Incoming::Reply { id, error, data } => {
            let waiter = lock_unpoisoned(pending).take(id);
            let result = match &error {
                None => Ok(()),
                Some(text) => Err(format!("mpv: {text}")),
            };
            match waiter {
                // 接收方已超时离开时 send 失败属预期路径：命令侧自己判了失败并置了死位。
                Some(reply) => {
                    let _ = reply.send(CommandReply { result, data });
                }
                None => append_verbose_log(&format!(
                    "[dlna/mpv] reply for unregistered request_id {id}"
                )),
            }
            if error.is_some() {
                emit(sink, MpvEvent::CommandError { id });
            }
        }
        Incoming::Ignore => {}
    }
}

fn emit(sink: &Mutex<Option<mpsc::UnboundedSender<MpvEvent>>>, ev: MpvEvent) {
    // 出口未登记时丢事件的判据见 `run_ipc_loop`（装配顺序必须先登记 sink）。
    // ✓ 先在语句块里拿走 `Sender` 的副本再判空：`if let` 的守卫活到整块结束，
    //   让锁熬过 `send` 等于把「持锁区做通道写」这条口子开在这里。
    let tx = lock_unpoisoned(sink).clone();
    if let Some(tx) = tx {
        let _ = tx.send(ev);
    }
}

// ── 解析泵 ──────────────────────────────────────────────

/// 一条连接的读 / 写循环：独占管道，写命令、按 `request_id` 配对回复、把属性变化推给出口。
/// ✓ 读写必须真正并行：Windows 管道上的同步句柄同一时刻只允许一次挂起的 I/O，读挂着时
///   写会被内核排队——表现就是「命令永远发不出去、回复永远等不到」。tokio 的命名管道句柄
///   是重叠 I/O（IOCP），拆成读写两半即可并行。
/// ✓ 读侧只能「读进自有缓冲再切行」，✗ 不得换成 `read_line` / `BufReader`：`select!` 取消
///   那一次读时字节已经进了它的内部缓冲，下一次就从半行开始，帧从此全废。
async fn run_pump(
    shared: Arc<Shared>,
    gen: u64,
    pending: Arc<Mutex<Pending>>,
    mut frames: mpsc::UnboundedReceiver<IpcFrame>,
    client: NamedPipeClient,
) {
    let (mut rd, mut wr): (ReadHalf<NamedPipeClient>, WriteHalf<NamedPipeClient>) =
        tokio::io::split(client);
    let mut chunk = vec![0u8; READ_CHUNK];
    let mut line: Vec<u8> = Vec::new();
    let reason = loop {
        tokio::select! {
            frame = frames.recv() => {
                let Some(frame) = frame else {
                    break "link dropped";
                };
                let id = lock_unpoisoned(&pending).register(frame.reply);
                let payload = frame_line(&frame.args, id);
                let written = tokio::time::timeout(
                    Duration::from_millis(WRITE_TIMEOUT_MS),
                    write_all_line(&mut wr, payload.as_bytes()),
                )
                .await;
                match written {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => {
                        answer(&pending, id, Err(format!("mpv ipc write failed: {err}")));
                        break "write failed";
                    }
                    Err(_elapsed) => {
                        // 写不进去 = mpv 不在读，这条连接已经不健康。
                        answer(&pending, id, Err("mpv ipc write timed out".to_string()));
                        break "write timed out";
                    }
                }
            }
            read = rd.read(&mut chunk) => {
                match read {
                    Ok(0) => break "eof",
                    Ok(n) => {
                        line.extend_from_slice(&chunk[..n]);
                        // 行上限沿用投播侧统一的 64 KiB：越线说明对端不是 mpv 或帧已坏。
                        if line.len() > limits::MAX_BODY {
                            break "oversized ipc line";
                        }
                        while let Some(pos) = line.iter().position(|b| *b == b'\n') {
                            let raw: Vec<u8> = line.drain(..=pos).collect();
                            // 整行已随 `drain` 取走，非 UTF-8 只丢这一行，帧边界不受影响。
                            let Ok(text) = std::str::from_utf8(&raw) else {
                                continue;
                            };
                            apply_incoming(&pending, &shared.sink, decode_line(text.trim_end()));
                        }
                    }
                    Err(_) => break "read error",
                }
            }
        }
    };
    finish_pump(&shared, gen, &pending, reason);
}

async fn write_all_line(
    wr: &mut WriteHalf<NamedPipeClient>,
    payload: &[u8],
) -> std::io::Result<()> {
    wr.write_all(payload).await?;
    wr.flush().await
}

/// 直接答复某个 id 的等待者（写失败路径）。
fn answer(pending: &Mutex<Pending>, id: i64, result: Result<(), String>) {
    let waiter = lock_unpoisoned(pending).take(id);
    if let Some(reply) = waiter {
        // 接收方已离开时无事可做（命令侧已自行判失败）。
        let _ = reply.send(CommandReply { result, data: None });
    }
}

/// 解析泵收尾：清槽位置死位、把所有等待者按断线答复、放行 `run_ipc_loop`。
fn finish_pump(shared: &Arc<Shared>, gen: u64, pending: &Arc<Mutex<Pending>>, reason: &str) {
    let mine = {
        let mut link = lock_unpoisoned(&shared.link);
        let mine = link.as_ref().map(|l| l.gen) == Some(gen);
        if mine {
            *link = None;
            shared.dead.store(true, Ordering::SeqCst);
        }
        mine
    };
    let stranded: Vec<(i64, oneshot::Sender<CommandReply>)> = {
        let mut p = lock_unpoisoned(pending);
        p.map.drain().collect()
    };
    for (_id, reply) in stranded {
        // 断线是既成事实，命令侧只需知道自己没被执行；接收方已离开时无事可做。
        let _ = reply.send(CommandReply {
            result: Err(format!("mpv ipc closed: {reason}")),
            data: None,
        });
    }
    // 世代水位单调：旧泵的收尾不得把水位拉回，否则会误放行盯着新连接的那一轮等待。
    shared.broken_gen.send_modify(|seen| {
        if gen > *seen {
            *seen = gen
        }
    });
    if mine {
        append_verbose_log(&format!(
            "[dlna/mpv] ipc pump for gen {gen} stopped: {reason}"
        ));
    }
}

// ── 测试 ────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use tokio::net::windows::named_pipe::{NamedPipeServer, PipeMode, ServerOptions};
    // ✓ 只给作业断言用的两枚查询入口留在测试支：生产侧不查作业，进顶部清单就是未使用导入。
    use windows_sys::Win32::System::JobObjects::{IsProcessInJob, QueryInformationJobObject};

    static SEQ: AtomicUsize = AtomicUsize::new(0);

    /// 每测唯一管道名：同进程并发跑也不互抢（生产路径恒用 `limits::PIPE_NAME`）。
    fn unique_pipe(tag: &str) -> String {
        let n = SEQ.fetch_add(1, Ordering::SeqCst);
        format!(
            r"\\.\pipe\peritray-dlna-it-{}-{tag}-{n}",
            std::process::id()
        )
    }

    /// 假 mpv：读一条请求帧，按脚本回若干行。
    type Script = Arc<dyn Fn(&Value) -> Vec<String> + Send + Sync>;

    /// 测试注入口：只在本模块的测试里改管道名，生产侧恒为 `limits::PIPE_NAME`。
    fn set_pipe_for_test(client: &MpvClient, name: &str) {
        *lock_unpoisoned(&client.shared.pipe_name) = name.to_string();
    }

    fn attach_sink(client: &MpvClient) -> mpsc::UnboundedReceiver<MpvEvent> {
        let (tx, rx) = mpsc::unbounded_channel();
        *lock_unpoisoned(&client.shared.sink) = Some(tx);
        rx
    }

    fn create_mock(tag: &str) -> (String, NamedPipeServer) {
        let name = unique_pipe(tag);
        let server = ServerOptions::new()
            .pipe_mode(PipeMode::Byte)
            .first_pipe_instance(true)
            .max_instances(4)
            .create(&name)
            .expect("mock mpv pipe must be creatable");
        (name, server)
    }

    fn reply_line(request: &Value, error: &str, data: Value) -> String {
        let id = request
            .get("request_id")
            .and_then(Value::as_i64)
            .unwrap_or_default();
        format!("{{\"error\":\"{error}\",\"request_id\":{id},\"data\":{data}}}\n")
    }

    fn event_line(name: &str, data: &str) -> String {
        let mut line = format!(r#"{{"event":"property-change","name":"{name}","data":{data}}}"#);
        line.push('\n');
        line
    }

    fn command_of(request: &Value) -> Vec<Value> {
        request
            .get("command")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    }

    fn auto_ok() -> Script {
        Arc::new(|request| vec![reply_line(request, "success", Value::Null)])
    }

    /// 跑假 mpv 服务端：把收到的请求原样带出，`stop` 置位或管道断即收工。
    async fn serve_mock(
        server: NamedPipeServer,
        script: Script,
        stop: Arc<AtomicBool>,
    ) -> Vec<Value> {
        let mut got: Vec<Value> = Vec::new();
        if server.connect().await.is_err() {
            // 连接没建立就出错：一条请求都没收到，返回空序列让用例断言自然转红。
            return got;
        }
        let (mut rd, mut wr): (ReadHalf<NamedPipeServer>, WriteHalf<NamedPipeServer>) =
            tokio::io::split(server);
        let mut chunk = vec![0u8; 4096];
        let mut line: Vec<u8> = Vec::new();
        loop {
            let n = match rd.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            line.extend_from_slice(&chunk[..n]);
            while let Some(pos) = line.iter().position(|b| *b == b'\n') {
                let raw: Vec<u8> = line.drain(..=pos).collect();
                let Ok(request) = serde_json::from_slice::<Value>(&raw) else {
                    continue;
                };
                for out in script(&request) {
                    // 写不回去 = 客户端已经走了，请求序列已经记全，无需上报。
                    let _ = wr.write_all(out.as_bytes()).await;
                }
                got.push(request);
                if stop.load(Ordering::SeqCst) {
                    return got;
                }
            }
        }
        got
    }

    /// 假 mpv 的「装死」服务端：接住握手的 quit 之后仍不释放管道名，永不按 quit 退场。
    /// ✓ 每次 `connect()` 前先把就绪位抬高、拿到连接后立刻降回：名字在而无人听时 `open()` 给的是
    ///   `ERROR_PIPE_BUSY`，`reap_orphan` 会当「没有孤儿」直接早退，用例就测不到超时段。
    /// 位置：只服务 `reap_orphan` 的超时腿；实例句柄在本任务里活着 = 名字一直注册着。
    async fn hold_the_name(mut server: NamedPipeServer, ready: Arc<AtomicUsize>) {
        let mut buf = [0u8; 256];
        loop {
            ready.fetch_add(1, Ordering::SeqCst);
            if server.connect().await.is_err() {
                return;
            }
            ready.fetch_sub(1, Ordering::SeqCst);
            // 读一眼把对端写的帧吃掉就放掉客户端：句柄不丢 ⇒ `open()` 永远拿不到
            // `ERROR_PIPE_ABSENT`，握手的轮询只能走到截止。
            let _ = tokio::time::timeout(Duration::from_millis(50), server.read(&mut buf)).await;
        }
    }

    /// 测试侧的装填入口：给满总预算，用例只验协议内容，超时额度另测。
    async fn install(client: &MpvClient) {
        client
            .connect_and_install(Instant::now() + Duration::from_millis(SETUP_BUDGET_MS))
            .await
            .expect("attach");
    }

    /// 收集 `want` 条事件（超时兜住「实现根本没推」而不是让用例挂死）。
    async fn collect(rx: &mut mpsc::UnboundedReceiver<MpvEvent>, want: usize) -> Vec<MpvEvent> {
        let mut out = Vec::new();
        while out.len() < want {
            match tokio::time::timeout(Duration::from_millis(3000), rx.recv()).await {
                Ok(Some(ev)) => out.push(ev),
                _ => break,
            }
        }
        out
    }

    // ── 纯函数判据 ──────────────────────────────────────

    /// 判据：起线参数逐字是那五条硬约束 + 管道名 + 音量，且不含屏蔽用户配置的那一项。
    /// 可证伪：改任一字符串、补 `--no-video` 之外的别名、或加回屏蔽配置项 ⇒ 转红。
    #[test]
    fn spawn_args_are_the_ruling_verbatim_and_do_not_mask_user_config() {
        let args = MpvClient::spawn_args(r"\\.\pipe\x", 42);
        assert_eq!(
            args,
            vec![
                "--no-video".to_string(),
                "--force-window=no".to_string(),
                "--idle=yes".to_string(),
                "--keep-open=yes".to_string(),
                "--really-quiet".to_string(),
                r"--input-ipc-server=\\.\pipe\x".to_string(),
                "--volume=42".to_string(),
            ]
        );
        assert!(
            !args.iter().any(|a| a.starts_with("--no-config")),
            "屏蔽用户配置与设计裁定相反：{args:?}"
        );
        // 管道名是字面值拼出来的，✗ 不得再逃一层转义。
        assert_eq!(
            args[5],
            format!("--input-ipc-server={}", r"\\.\pipe\x"),
            "管道名必须原样进参数"
        );
    }

    /// 判据：八项属性各自映射到对应变体，`null` 落 `None`，音量四舍五入并收进 0–100；
    ///   `eof-reached` 的 true/false 分别落 `Eof(Some("end-of-file"))` / `Eof(None)`。
    /// 可证伪：把 `eof-reached` 写成 `eof-reason`、删掉 null 分支、或去掉音量钳位 ⇒ 转红。
    #[test]
    fn property_event_maps_all_eight_and_clamps() {
        let cases = [
            (r#"{"name":"pause","data":true}"#, MpvEvent::Pause(true)),
            (
                r#"{"name":"time-pos","data":12.5}"#,
                MpvEvent::TimePos(Some(12.5)),
            ),
            (
                r#"{"name":"duration","data":180.0}"#,
                MpvEvent::Duration(Some(180.0)),
            ),
            (
                r#"{"name":"eof-reached","data":true}"#,
                MpvEvent::Eof(Some("end-of-file".to_string())),
            ),
            (
                r#"{"name":"eof-reached","data":false}"#,
                MpvEvent::Eof(None),
            ),
            (r#"{"name":"volume","data":118.7}"#, MpvEvent::Volume(100)),
            (r#"{"name":"volume","data":59.6}"#, MpvEvent::Volume(60)),
            (r#"{"name":"mute","data":false}"#, MpvEvent::Mute(false)),
            (
                r#"{"name":"media-title","data":"夜曲"}"#,
                MpvEvent::MediaTitle(Some("夜曲".to_string())),
            ),
            (
                r#"{"name":"idle-active","data":true}"#,
                MpvEvent::Idle(true),
            ),
        ];
        for (raw, want) in cases {
            let value: Value = serde_json::from_str(raw).unwrap();
            let got = property_event(value["name"].as_str().unwrap(), value.get("data"));
            assert_eq!(got, Some(want.clone()), "入参 {raw}");
        }
        // 媒体卸载：数值与文本类属性被推成 null，必须给 `None`（留残值 = 一直报 PLAYING）。
        for name in ["time-pos", "duration", "media-title", "eof-reached"] {
            assert_eq!(
                property_event(name, Some(&Value::Null)),
                match name {
                    "time-pos" => Some(MpvEvent::TimePos(None)),
                    "duration" => Some(MpvEvent::Duration(None)),
                    "media-title" => Some(MpvEvent::MediaTitle(None)),
                    _ => Some(MpvEvent::Eof(None)),
                },
                "{name} 的 null 必须映射成 None"
            );
        }
        assert_eq!(property_event("fullscreen", Some(&Value::Bool(true))), None);
    }

    /// 判据：分类只认 property-change、失败形态的 end-file 与带 request_id 的回复；
    ///   其余（含坏帧）一律 Ignore。
    /// 可证伪：把 `"error":"success"` 当错误、放行非失败 end-file、或拦掉失败 end-file ⇒ 转红。
    #[test]
    fn decode_line_classifies_property_reply_and_junk() {
        assert!(matches!(
            decode_line(r#"{"event":"property-change","name":"pause","data":false}"#),
            Incoming::Property(MpvEvent::Pause(false))
        ));
        match decode_line(r#"{"error":"success","request_id":7,"data":null}"#) {
            Incoming::Reply { id, error, .. } => {
                assert_eq!(id, 7);
                assert!(error.is_none(), "success 不得当失败上报");
            }
            other => panic!("必须按回复处理，实际 {other:?}"),
        }
        match decode_line(r#"{"error":"internal error","request_id":9}"#) {
            Incoming::Reply { id, error, .. } => {
                assert_eq!(id, 9);
                assert_eq!(error.as_deref(), Some("internal error"));
            }
            other => panic!("必须按回复处理，实际 {other:?}"),
        }
        assert!(matches!(
            decode_line(r#"{"event":"file-loaded"}"#),
            Incoming::Ignore
        ));
        assert!(matches!(
            decode_line(r#"{"event":"start-file","playlist_entry_id":2}"#),
            Incoming::Property(MpvEvent::Idle(false))
        ));
        assert!(matches!(
            decode_line(r#"{"event":"end-file","reason":"stop","playlist_entry_id":1}"#),
            Incoming::Ignore
        ));
        assert!(matches!(
            decode_line(
                r#"{"event":"end-file","reason":"error","file-error":true,"playlist_entry_id":1}"#
            ),
            Incoming::Property(MpvEvent::Eof(Some(ref r))) if r == "error"
        ));
        assert!(matches!(decode_line("not json at all"), Incoming::Ignore));
    }

    /// 判据：握手帧与命令帧共用同一个壳，只差 `request_id`——给帧加字段必须两条腿同时生效。
    /// 可证伪：把新字段只加进 `frame_line` 的壳外部分 ⇒ 键集比对转红；把 `reap_orphan` 改回
    ///   手拼字面量 ⇒ 最后一条比对转红。
    #[test]
    fn handshake_and_command_frames_share_one_shell() {
        let args = [Value::from("stop")];
        let with_id: Value =
            serde_json::from_str(frame_line(&args, 7).trim_end()).expect("命令帧须是合法 JSON");
        let no_id: Value =
            serde_json::from_str(frame_line_no_id(&args).trim_end()).expect("握手帧须是合法 JSON");
        let shell: Vec<&str> = no_id
            .as_object()
            .expect("帧须是对象")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(shell, vec!["command"], "无 id 的帧只能有命令壳这一个字段");
        let mut both: Vec<&str> = with_id
            .as_object()
            .expect("帧须是对象")
            .keys()
            .map(String::as_str)
            .filter(|key| *key != "request_id")
            .collect();
        both.sort_unstable();
        assert_eq!(both, shell, "两条腿的帧字段必须只差 request_id");
        // ✓ 握手腿必须经无 id 的拼装点：手拼字面量会让日后加的字段只落到命令腿。
        // 位置：只截 `reap_orphan` 的函数体——测试区自己会调这个函数，整文件扫描等于把断言数进去。
        // ✓ 取源码前先归一行尾：本仓 `core.autocrlf = true` 且无 `.gitattributes`，工作区检出是
        //   CRLF，按 `\n    }\n` 找结尾会在 LF 目录绿、CRLF 目录必红（归一口径同
        //   `lan_control::model::production_part`）。
        let src = include_str!("mpv.rs").replace("\r\n", "\n");
        let at = src.find("async fn reap_orphan").expect("清尸函数要在");
        let end = src[at..].find("\n    }\n").expect("清尸函数要有结尾");
        let needle = ["frame_line", "_no_id("].concat();
        assert!(
            src[at..at + end].contains(needle.as_str()),
            "握手帧必须经唯一拼装点，不许手拼"
        );
    }

    /// 判据：request_id 错配时不得唤醒任何在等的命令，只记日志；错误回复另推一条
    ///   `CommandError`；配对成功才把结果交回命令侧。
    /// 可证伪：把 `take` 换成「取任意一个等待者」⇒ 第二条断言转红；删掉 CommandError
    ///   ⇒ 第三条转红。
    #[test]
    fn mismatched_request_id_never_wakes_a_waiter() {
        let pending = Mutex::new(Pending {
            next_id: 0,
            map: HashMap::new(),
        });
        let (sink_tx, mut sink_rx) = mpsc::unbounded_channel();
        let sink = Mutex::new(Some(sink_tx));

        let (reply, mut waiter) = oneshot::channel();
        let real_id = lock_unpoisoned(&pending).register(reply);
        assert_eq!(real_id, 1, "id 由泵单调分配");

        apply_incoming(
            &pending,
            &sink,
            Incoming::Reply {
                id: 999,
                error: Some("nope".to_string()),
                data: None,
            },
        );
        assert_eq!(
            lock_unpoisoned(&pending).map.len(),
            1,
            "错配不得摘走在等的命令"
        );
        assert!(waiter.try_recv().is_err(), "错配不得唤醒等待者");
        assert_eq!(
            sink_rx.try_recv(),
            Ok(MpvEvent::CommandError { id: 999 }),
            "错配的错误回复仍要让它可见"
        );

        apply_incoming(
            &pending,
            &sink,
            Incoming::Reply {
                id: real_id,
                error: None,
                data: Some(Value::from("ok")),
            },
        );
        // 回复在 `apply_incoming` 里同步送达，故此处直接取（非阻塞）。
        let got = waiter.try_recv().expect("配对的回复必须交回命令侧");
        assert!(got.result.is_ok());
        assert!(lock_unpoisoned(&pending).map.is_empty(), "回复即销账");
        assert_eq!(sink_rx.try_recv(), Err(mpsc::error::TryRecvError::Empty));
    }

    /// 判据：渲染腿只能有一处外部命令（拉起 mpv），强杀一律走自持句柄的 `kill`。
    /// 可证伪：把 `kill_child` 换成按映像名批量杀（多一处 `Command::new` + 映像名参数）⇒ 转红。
    ///   依据：批量杀会误杀用户自己开着的 mpv 播放进程（判据全文见 `reap_orphan`）。
    /// ⚠ 被数的命令名在此拆串构造：直写会把**这条断言自己**数进去，恒红。
    #[test]
    fn process_control_never_adds_a_second_command_line() {
        let src = include_str!("mpv.rs");
        let needle = ["Command", "::new("].concat();
        assert_eq!(
            src.matches(needle.as_str()).count(),
            1,
            "渲染腿只能有一处外部命令（拉起 mpv 的 spawn）"
        );
        assert!(src.contains("child.kill()"), "强杀必须走自持的进程句柄");
    }

    // ── 命名管道集成（假 mpv 服务端）────────────────────

    /// 判据：命令面下发的帧逐字是那几条（loadfile replace / set_property / seek absolute）。
    #[tokio::test]
    async fn command_faces_emit_the_frozen_payloads() {
        let (name, server) = create_mock("payloads");
        let got = tokio::spawn(serve_mock(
            server,
            auto_ok(),
            Arc::new(AtomicBool::new(false)),
        ));
        let client = MpvClient::new();
        set_pipe_for_test(&client, &name);
        let mut sink = attach_sink(&client);
        install(&client).await;

        client.load_url("http://host/a.mp3").await.unwrap();
        client.play().await.unwrap();
        client.pause().await.unwrap();
        client.seek_seconds(45).await.unwrap();
        client.set_volume(30).await.unwrap();
        client.set_mute(true).await.unwrap();
        client.stop().await.unwrap();
        // 拆连接让假 mpv 收到 EOF，从而把请求序列带出来。
        client.drop_link("test end");
        let requests = tokio::time::timeout(Duration::from_millis(3000), got)
            .await
            .expect("mock must finish")
            .expect("mock task");

        let names: Vec<String> = OBSERVED.iter().map(|(_, n)| (*n).to_string()).collect();
        let seen: Vec<String> = requests
            .iter()
            .map(|r| {
                command_of(r)
                    .first()
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string()
            })
            .collect();
        // 起线先握手、再订阅八项属性（属性名单源见 `OBSERVED`）。
        let mut head = vec!["get_property".to_string()];
        head.resize(head.len() + OBSERVED.len(), "observe_property".to_string());
        assert_eq!(
            seen[..head.len()],
            head,
            "起线必须是握手 + 八项订阅，实际 {seen:?}"
        );
        let observed_names: Vec<String> = requests[1..=OBSERVED.len()]
            .iter()
            .map(|r| {
                command_of(r)
                    .get(2)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string()
            })
            .collect();
        assert_eq!(observed_names, names, "订阅的八个属性必须逐字");
        let commands: Vec<Vec<Value>> = requests[1 + OBSERVED.len()..]
            .iter()
            .map(command_of)
            .collect();
        assert_eq!(
            commands,
            vec![
                vec![
                    Value::from("loadfile"),
                    Value::from("http://host/a.mp3"),
                    Value::from("replace")
                ],
                vec![
                    Value::from("set_property"),
                    Value::from("pause"),
                    Value::Bool(false)
                ],
                vec![
                    Value::from("set_property"),
                    Value::from("pause"),
                    Value::Bool(true)
                ],
                vec![
                    Value::from("seek"),
                    Value::from(45.0),
                    Value::from("absolute")
                ],
                vec![
                    Value::from("set_property"),
                    Value::from("volume"),
                    Value::from(30)
                ],
                vec![
                    Value::from("set_property"),
                    Value::from("mute"),
                    Value::Bool(true)
                ],
                vec![Value::from("stop")],
            ],
            "命令帧逐字冻结"
        );
        assert_eq!(
            client.shared.initial_volume.load(Ordering::SeqCst),
            30,
            "成功设过的音量要留作重拉初值"
        );
        assert_eq!(sink.try_recv(), Err(mpsc::error::TryRecvError::Empty));
    }

    /// 判据：管道回 error JSON ⇒ 命令返回 `Err`，且 `CommandError` 进事件出口；
    ///   失败的设置不得改写重拉初值。
    #[tokio::test]
    async fn error_reply_from_pipe_surfaces_as_err_and_command_event() {
        let (name, server) = create_mock("error");
        let script: Script = Arc::new(|request| {
            let args = command_of(request);
            let volume = args.len() == 3 && args[0] == "set_property" && args[1] == "volume";
            let error = if volume { "internal error" } else { "success" };
            vec![reply_line(request, error, Value::Null)]
        });
        let _server_task =
            tokio::spawn(serve_mock(server, script, Arc::new(AtomicBool::new(false))));
        let client = MpvClient::new();
        set_pipe_for_test(&client, &name);
        let mut sink = attach_sink(&client);
        install(&client).await;

        let err = client
            .set_volume(80)
            .await
            .expect_err("回 error 的命令必须上抛");
        assert_eq!(err, "mpv: internal error", "错误文本要带上播放器口径");
        assert_eq!(
            collect(&mut sink, 1).await,
            vec![MpvEvent::CommandError { id: 10 }],
            "命令失败必须让状态机看见"
        );
        assert_eq!(
            client.shared.initial_volume.load(Ordering::SeqCst),
            100,
            "失败的音量不得改成重拉初值"
        );
    }

    /// 判据：服务端推的属性流原样进 `sink`（含 null 与越界音量的归一）。
    #[tokio::test]
    async fn property_stream_reaches_the_sink() {
        let (name, server) = create_mock("props");
        let pushed = Arc::new(AtomicBool::new(false));
        let pushed_in = pushed.clone();
        let script: Script = Arc::new(move |request| {
            let mut out = vec![reply_line(request, "success", Value::Null)];
            if !pushed_in.load(Ordering::SeqCst) {
                pushed_in.store(true, Ordering::SeqCst);
                out.push(event_line("pause", "true"));
                out.push(event_line("time-pos", "7.25"));
                out.push(event_line("media-title", "null"));
                out.push(event_line("volume", "142.4"));
                out.push(event_line("nope", "1"));
            }
            out
        });
        let _server_task =
            tokio::spawn(serve_mock(server, script, Arc::new(AtomicBool::new(false))));
        let client = MpvClient::new();
        set_pipe_for_test(&client, &name);
        let mut sink = attach_sink(&client);
        install(&client).await;

        assert_eq!(
            collect(&mut sink, 4).await,
            vec![
                MpvEvent::Pause(true),
                MpvEvent::TimePos(Some(7.25)),
                MpvEvent::MediaTitle(None),
                MpvEvent::Volume(100),
            ],
            "未订阅的属性名不得凭空造事件"
        );
    }

    /// 判据：管道断（假 mpv 收工）⇒ `run_ipc_loop` 返回、死位置起、连接槽清空——
    ///   这就是「下条命令惰性重拉」的状态前提（双线索之二，另一条 `try_wait` 需真进程）。
    #[tokio::test]
    async fn run_ipc_loop_returns_when_the_pipe_breaks() {
        let (name, server) = create_mock("broken");
        let stop = Arc::new(AtomicBool::new(false));
        let server_task = tokio::spawn(serve_mock(server, auto_ok(), stop.clone()));
        let client = Arc::new(MpvClient::new());
        set_pipe_for_test(&client, &name);
        let _sink = attach_sink(&client);
        install(&client).await;
        assert!(!client.shared.dead.load(Ordering::SeqCst));

        let watcher = {
            let watched = client.clone();
            let (tx, _rx) = mpsc::unbounded_channel();
            tokio::spawn(async move { watched.run_ipc_loop(tx).await })
        };
        // 由用例决定断线时机：置停手标志后再发一帧，假 mpv 处理完即收工 ⇒ 客户端收到 EOF。
        stop.store(true, Ordering::SeqCst);
        client.pause().await.expect("last command");
        tokio::time::timeout(Duration::from_millis(3000), watcher)
            .await
            .expect("run_ipc_loop must return")
            .expect("watcher task");
        assert!(
            client.shared.dead.load(Ordering::SeqCst),
            "断线必须置死位让下条命令重拉"
        );
        assert!(client.link_gen().is_none(), "断线必须清空连接槽");
        let requests = tokio::time::timeout(Duration::from_millis(3000), server_task)
            .await
            .expect("mock must finish")
            .expect("mock task");
        let last = command_of(requests.last().unwrap());
        assert_eq!(
            last,
            vec![
                Value::from("set_property"),
                Value::from("pause"),
                Value::Bool(true)
            ],
            "断线前最后一帧必须是本用例下发的命令，实际 {last:?}"
        );
    }

    /// 判据：清尸握手向既有同名管道发且只发 `{"command":["quit"]}`；等不到也只记日志，
    ///   ✗ 不得拉起进程、✗ 不得按映像名杀（由批量杀的字面判据 + 本用例共同兜住）。
    #[tokio::test]
    async fn reap_orphan_shakes_hands_with_the_existing_pipe() {
        let (name, server) = create_mock("orphan");
        let got = tokio::spawn(serve_mock(
            server,
            auto_ok(),
            Arc::new(AtomicBool::new(false)),
        ));
        let client = MpvClient::new();
        set_pipe_for_test(&client, &name);

        client.reap_orphan().await;

        let requests = tokio::time::timeout(Duration::from_millis(3000), got)
            .await
            .expect("mock must finish")
            .expect("mock task");
        assert_eq!(
            requests.iter().map(command_of).collect::<Vec<_>>(),
            vec![vec![Value::from("quit")]],
            "握手只能发 quit，且只发一次"
        );
        // ✓ 握手那条腿没有解析泵，帧里就不该出现泵分配的 id。
        for request in &requests {
            assert!(
                request.get("request_id").is_none(),
                "握手帧不带 request_id，实际 {request}"
            );
        }
        assert_eq!(client.child_pid(), None, "握手阶段不得拉起新进程");
        assert_eq!(client.link_gen(), None, "握手是临时连接，不得装填成会话");
    }

    /// 判据：孤儿活过握手时，`reap_orphan` 到 `ORPHAN_QUIT_WAIT_MS` 就按时返回（只记日志）。
    /// ✗ 既不得无限等，也不得提前把「名字还在」当成已释放。
    /// 可证伪：删掉超时段 ⇒ 循环永不退出 ⇒ 外层 5s 超时转红；把服务端改成会退场 ⇒
    ///   走 `ERROR_PIPE_ABSENT` 的早退分支 ⇒ 「至少等到大半预算」那条断言转红。
    /// ⚠ 本用例吃真时钟约 1s：预算判定用 `std::time::Instant`，虚拟时钟只推 `sleep` 不推它。
    /// ✗ 不得给这条改成 `start_paused`，那样循环永远出不来。
    #[tokio::test]
    async fn reap_orphan_gives_up_when_the_orphan_ignores_quit() {
        let (name, server) = create_mock("orphan-stall");
        let ready = Arc::new(AtomicUsize::new(0));
        let _hold = tokio::spawn(hold_the_name(server, ready.clone()));
        let client = MpvClient::new();
        set_pipe_for_test(&client, &name);
        // 等服务端真的有人在听：否则第一次 `open()` 拿到 `ERROR_PIPE_BUSY` 就当「没有孤儿」。
        let settled = tokio::time::timeout(Duration::from_millis(3000), async {
            while ready.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        assert!(settled.is_ok(), "装死服务端没能在 3s 内就位");

        let started = Instant::now();
        tokio::time::timeout(Duration::from_millis(5000), client.reap_orphan())
            .await
            .expect("握手必须有上限，不许一直等一个装死的孤儿");
        let spent = started.elapsed();
        assert!(
            spent >= Duration::from_millis(ORPHAN_QUIT_WAIT_MS / 2),
            "必须真等到接近握手上限而不是提前收工，实花 {spent:?}"
        );
        assert!(
            spent < Duration::from_millis(3000),
            "过线要立刻返回，实花 {spent:?}"
        );
        assert_eq!(client.child_pid(), None, "超时腿同样不得拉起新进程");
        assert_eq!(client.link_gen(), None, "超时腿不得装填连接");
    }

    /// 判据：连接窗口只认调用侧注入的截止时刻，额度用尽立刻上抛（总预算口径见 `SETUP_BUDGET_MS`）。
    /// 可证伪：删掉 `connect_with_retry` 的截止判定 ⇒ 重试永不停歇 ⇒ 外层 3s 超时转红；
    ///   把窗口改回自算常量 ⇒ 「报真实额度」那条断言转红。
    #[tokio::test]
    async fn setup_window_honours_the_injected_deadline() {
        let client = MpvClient::new();
        set_pipe_for_test(&client, &unique_pipe("deadline"));
        let started = Instant::now();
        let outcome = tokio::time::timeout(
            Duration::from_millis(3000),
            client.connect_and_install(Instant::now()),
        )
        .await
        .expect("过线的额度必须立刻给出结果，不许无限重试");
        let spent = started.elapsed();
        let err = outcome.expect_err("这个名字上没有服务端实例，装填只能失败");
        assert!(
            spent < Duration::from_millis(1500),
            "装填耗时由注入的额度决定，实花 {spent:?}"
        );
        assert!(
            err.contains("unreachable within 0ms"),
            "错误文案要报真实剩余额度，实际 {err}"
        );
        assert_eq!(client.link_gen(), None, "失败的装填不得留下连接槽");
    }

    /// 判据：`quit` 之后客户端进入关闭态，`ensure_running` 只回 Err，不再拉进程也不重连。
    #[tokio::test]
    async fn quit_makes_the_client_refuse_restart() {
        let client = MpvClient::new();
        // 没有进程、没有连接：quit 仍必须走完全程（幂等 + 落日志），不得 panic。
        client.quit().await;
        client.quit().await;
        let err = client
            .ensure_running()
            .await
            .expect_err("已关停的客户端不得再拉起进程");
        assert_eq!(err, "mpv client is closed");
        assert_eq!(client.child_pid(), None);
        assert!(
            client.load_url("http://host/a.mp3").await.is_err(),
            "关停后的命令必须立刻失败"
        );
    }

    /// 判据：关停收尾的整段与装填的整段互斥——`quit` 还停在临界区里时，重拉腿一步都不许走。
    /// 可证伪：拆掉 `quit` 开头的 `connect_lock` ⇒ 「不得推进」那条转红（无锁时重拉腿能在
    ///   停车窗口里跑完并当场返回）；拆掉 `spawn_process` 的关闭位复看 ⇒ 终态两条转红。
    /// 依据：单线程调度 + 显式停车点，交错不靠运气（判据见 `Park`）；关停任务先起跑、
    ///   关闭位先落，故无锁分支必然「立即返回」，与本机是否装了 mpv 无关。
    #[tokio::test]
    async fn quit_and_ensure_running_share_one_connect_gate() {
        let client = Arc::new(MpvClient::new());
        set_pipe_for_test(&client, &unique_pipe("gate"));
        client.shared.park.armed.store(true, Ordering::SeqCst);
        let quitting = {
            let client = Arc::clone(&client);
            tokio::spawn(async move { client.quit().await })
        };
        // 停车点到位 = 关闭位已落、连接槽与进程槽都还在原主手里。
        client.shared.park.arrived.notified().await;
        let rerun = {
            let client = Arc::clone(&client);
            tokio::spawn(async move { client.ensure_running().await })
        };
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !rerun.is_finished(),
            "关停未收尾时重拉腿不得推进：两条腿必须共用 `connect_lock`"
        );
        client.shared.park.release.notify_one();
        quitting.await.expect("关停腿任务要在");
        let err = rerun
            .await
            .expect("重拉腿任务要在")
            .expect_err("已关停的客户端不得再装填");
        assert_eq!(err, "mpv client is closed");
        assert_eq!(client.child_pid(), None, "收尾之后不得留下进程槽");
    }

    /// 判据：「已关停就不许再拉新进程」要钉在拉起入口自己身上，✗ 不得只靠调用侧进门读一次。
    /// 可证伪：删掉 `spawn_process` 里 pid 守卫之后的那次 `closed` 复看 ⇒ 转红（无守卫时会
    ///   真去 `CreateProcess`，回的是「spawn 失败」另一条文本，且路径上多起一个进程）。
    /// 依据：可执行文件用一条必然不存在的路径，使「没有守卫」的分支只能以另一条错误收身，
    ///   断言落在错误文本上而不是落在「本机能跑」上。
    /// 位置：进门复看在 `ensure_running_gated`，拉起前复看在 `spawn_process`，两道各管一段。
    #[test]
    fn spawn_process_refuses_after_the_client_is_closed() {
        let client = MpvClient::new();
        set_pipe_for_test(&client, &unique_pipe("closed-guard"));
        client.set_exe_path("Z:\\peritray-no-such-mpv.exe");
        // 进程槽为空 + 关闭位已置：正是「守卫之后、拉起之前」那一眼要看清的状态。
        assert_eq!(client.child_pid(), None, "本用例的前提是槽位为空");
        client.shared.closed.store(true, Ordering::SeqCst);
        let err = client
            .spawn_process()
            .expect_err("已关停的客户端不得再拉起进程");
        assert_eq!(err, "mpv client is closed");
        assert_eq!(client.child_pid(), None, "拒绝拉起时不得留下进程槽");
    }

    /// 判据：装填段的计时起点必须在清尸握手之前——握手那一秒吃的是同一份额度。
    /// 可证伪：把 `setup_start` 挪到 `reap_orphan()` 之后 ⇒ 第一条断言转红；把编译期不等式
    ///   改成只留 `SETUP_BUDGET_MS`（或整条删掉）⇒ 第二条转红。
    /// 依据：漏记任何一段，`SETUP_BUDGET_MS` 就不再等于「控制点为这一条命令等待的总时长」，
    ///   10s 上界失去意义；不等式留在编译期是因为用例跑得完不代表常量没被人改大。
    /// 位置：只截 `ensure_running_gated` 的函数体，口径同 `handshake_and_command_frames_share_one_shell`。
    #[test]
    fn the_orphan_handshake_sits_inside_the_setup_budget() {
        let src = include_str!("mpv.rs").replace("\r\n", "\n");
        let at = src
            .find("async fn ensure_running_gated")
            .expect("装填函数要在");
        let end = src[at..].find("\n    }\n").expect("装填函数要有结尾");
        let body = &src[at..at + end];
        let start = body.find("let setup_start").expect("计时起点要在");
        let reap = body.find("reap_orphan()").expect("清尸握手要在");
        assert!(start < reap, "计时必须从清尸握手之前起表");
        assert!(
            src.contains("const _: () = assert!(SETUP_BUDGET_MS + KILL_GRACE_MS < 10_000);"),
            "装填额度加收尾宽限必须由编译期把关"
        );
    }

    /// 判据：作业对象必须自带 kill-on-close 限制度——「挂得上作业」不等于「会随父终止」。
    /// 可证伪：删掉 `create_kill_on_close_job` 里的 `SetInformationJobObject`，或把
    ///   `LimitFlags` 置 0 ⇒ 第二条断言转红（第一条仍绿，这条正是本用例存在的理由）。
    /// 依据：`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` = 0x2000；查询回来的位必须与设定的位同值。
    /// 位置：限制度的落位只在 `create_kill_on_close_job`，本用例查的就是它。
    #[test]
    fn the_job_object_carries_the_kill_on_close_bit() {
        let job = create_kill_on_close_job().expect("作业对象在当前平台必须建得起来");
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        let queried = unsafe {
            QueryInformationJobObject(
                job.0,
                JobObjectExtendedLimitInformation,
                &mut info as *mut JOBOBJECT_EXTENDED_LIMIT_INFORMATION as *mut core::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                std::ptr::null_mut(),
            )
        };
        assert_ne!(queried, 0, "回读作业限制不得失败");
        assert_eq!(
            info.BasicLimitInformation.LimitFlags & JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            "作业对象必须带 kill-on-close 位"
        );
        // ✓ 挂载必须长在拉起成功支里：本模块建得起作业却无人挂载，等于随父终止从未生效。
        // 位置：只截 `spawn_process` 的函数体（口径同上一条用例）。
        let src = include_str!("mpv.rs").replace("\r\n", "\n");
        let at = src.find("fn spawn_process").expect("拉起函数要在");
        let end = src[at..].find("\n    }\n").expect("拉起函数要有结尾");
        assert!(
            src[at..at + end].contains("self.assign_to_job("),
            "子进程入槽前必须挂进作业对象"
        );
    }

    /// 判据：真拉起来的子进程必须落在**本模块这枚**作业里，且作业最后一个句柄放掉后由内核收进程。
    /// 可证伪：删掉 `spawn_process` 成功支的 `assign_to_job` ⇒ 「必须挂进本模块的作业」转红；
    ///   把限制度换成不带 kill 位的作业 ⇒ 「内核收掉进程」转红。
    /// 依据：查询时传本模块的作业句柄而非 `NULL`——传 `NULL` 只答「在不在某个作业里」，
    ///   宿主进程本身被包进作业对象时（CI 常这样）子进程继承宿主作业，断言会假绿。
    ///   假 mpv 用一枚永不自退的批处理（`ping` 空转）替代真播放器，不依赖本机装了 mpv。
    /// ⚠ 真机档：碰真进程与临时目录；宿主已在作业对象里且不允许脱离时，兄弟作业的挂载会被
    ///   内核拒绝（生产侧此时只降级记日志，判据见 `assign_to_job`），故不进默认跑批。
    #[test]
    #[ignore = "真机探针：cargo test a_spawned_child -- --ignored --nocapture；依赖宿主是否已被作业对象包住"]
    fn a_spawned_child_lives_and_dies_inside_the_job() {
        let bat = std::env::temp_dir().join(format!(
            "peritray-fake-mpv-{}-{}.bat",
            std::process::id(),
            SEQ.load(Ordering::SeqCst)
        ));
        std::fs::write(&bat, "@ping -n 120 127.0.0.1 >nul\r\n").expect("假 mpv 批处理要写得出去");
        let client = MpvClient::new();
        set_pipe_for_test(&client, &unique_pipe("job"));
        client.set_exe_path(&bat.to_string_lossy());
        client.spawn_process().expect("假 mpv 必须拉得起来");
        let mut child = lock_unpoisoned(&client.shared.child)
            .take()
            .expect("拉起后进程槽要有主");
        let job = lock_unpoisoned(&client.shared.job)
            .as_ref()
            .map(|held| held.0)
            .expect("拉起时应当建好作业对象");
        let mut in_job: i32 = 0;
        let queried = unsafe { IsProcessInJob(child.as_raw_handle() as HANDLE, job, &mut in_job) };
        assert_ne!(queried, 0, "查询进程是否入作业不得失败");
        assert_eq!(in_job, 1, "拉起的子进程必须挂进本模块的作业对象");
        // 作业句柄的最后一个持有者随 `Shared` 析构放掉 ⇒ 内核 kill-on-close 生效。
        drop(client);
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut reaped = false;
        loop {
            if child.try_wait().ok().flatten().is_some() {
                reaped = true;
                break;
            }
            if Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(REAP_POLL_MS));
        }
        // 以下两条忽略结果：进程已退时 `kill` 必失败、批处理可能已被同名用例清掉，
        // 两者都与目标状态一致（无状态后果），✗ 无需上抛。
        let _ = child.kill();
        let _ = std::fs::remove_file(&bat);
        assert!(reaped, "作业最后一个句柄放掉后内核必须收掉作业里的进程");
    }
}
