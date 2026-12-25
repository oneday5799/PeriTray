//! 局域网控制的事件桥：本机 Tauri 事件 → 每会话一条订阅队列（SSE 端点消费它）。
//!
//! 依赖：`auth::AuthManager`（长连接存活期的会话复核原语）、`model::{Limits, RemoteConfig}`、
//!       `state::lock_unpoisoned`、`process::is_exiting`、`tauri::{AppHandle, Listener}`
//! 提供：`FORWARDED_EVENTS` / `EventEnvelope` / `EventBus` / `Subscriber` / `SubscriberStream` /
//!       `EventBusSlot` / `install_listeners`
//!
//! ✗ 本文件不碰 HTTP、不碰网络、不起任务：它只把「一条本机事件」变成「若干条有界内存队列里的
//!   封套」。路由与响应形态在 `server`，启停与换代在运行期层。
//! ✓ 每一次投递都是有界的：入队只用 `try_send`（满即置 resync），
//! ✗ 不得改成会等待的
//!   `send().await`——回调跑在 `emit` 的调用线程上（多数是本机主线程），等通道等于让主线程
//!   等一个远端读者。

// ✓ 死代码豁免只能逐条挂在条目上（口径见 `model` 文件头）。
//   位置：加/留豁免的判据 = 摘掉它跑一次 `cargo check`——不转警告就说明已被消费，豁免要摘。

use std::collections::HashMap;
use std::convert::Infallible;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use axum::response::sse::Event as SseEvent;
use serde::Serialize;
use tauri::{AppHandle, Event as HostEvent, Listener};
use tokio::sync::mpsc;

use crate::lan_control::auth::AuthManager;
use crate::lan_control::model::{Limits, RemoteConfig};
use crate::process::is_exiting;
use crate::state::lock_unpoisoned;

// ── 转发清单 ────────────────────────────────────────────

/// 判据：转发给远端的**全部**事件名（协议 §9 的唯一清单）；表外事件一律不出本机。
/// 依据：这八枚是全仓 `app.emit` 里「远端页面确实订阅、且载荷只含可外显状态」的并集
///   （`grep -rn 'app.emit(' src-tauri/src` 的事件名逐个对过）。
/// ✗ `switch-tab` 不转发：每个客户端的导航各自独立，推过去等于让主机替远端切页。
/// ✗ `shortcut-recorded` 不转发：快捷键是主机键盘的属性，远端页面根本不构造录制器。
/// ✗ `update-available` 一类状态事件不转发：载荷含本机路径与更新入口信息。
/// ✗ `material-changed` 不转发：载荷是主机窗口的材质档位，远端页面既没有 DWM 背景板可切，
///   「默认材质」那一档在浏览器里也没有对应观感——和 `switch-tab` 同属「主机自己的窗口属性」。
/// 位置：清单只在此处；`install_listeners` 与用例都从本表取，✗ 不得各写一份事件名。
pub const FORWARDED_EVENTS: &[&str] = &[
    "24g-battery-updated",
    "bt-battery-updated",
    "devices-changed",
    "audio-devices-changed",
    "volume-changed",
    "a2dp-changed",
    "config-changed",
    "locale-changed",
];

/// 需要投影的那一枚事件名：载荷是整份 `Config` 的序列化结果，✗ 不得原样转发。
/// ✓ 它必须同时是 `FORWARDED_EVENTS` 的成员（该不变量由
///   `forwarded_list_is_the_protocol_set` 钉住）。
/// 位置：字面量只在此处；运行期层提交意图时也从本常量取，✗ 不得再抄一份字符串。
pub(crate) const CONFIG_EVENT: &str = "config-changed";

/// 控制事件名：新连接的首帧，带本流所属代际与入队时的序号基线。
/// 依据：协议 §9「新连接先订阅队列，再发 hello/resync」——订阅（建通道）在前、首帧在后，
///   两者之间发生的事件会排在 hello 之后，客户端按 hello 的序号基线判缺口即可。
const HELLO_EVENT: &str = "hello";

/// 事件名：命令客户端做一次完整的状态刷新（防抖由前端负责）；带外控制帧与唤醒封套两档共用它，
///   形状只有这一份口径。
/// ✓ 它不带新数据，`payload` 恒为 `null`；序号取当前分配点，
/// ✗ 不得回绕成 0
///   （前端按「序号不回退」判缺口的逻辑要能对全部帧成立）。
const RESYNC_EVENT: &str = "resync";

// ── 事件封套 ────────────────────────────────────────────

/// 判据：一条下发事件的载荷 = `{generation, sequence, name, payload}`（协议 §9 的四键形状）。
/// ✓ 字段序与 §9 逐字一致：serde 按声明序出键，前端与验收脚本都按这四个键名取值。
/// ✓ `sequence` 由总线在**入队之前**分配：被溢出丢掉的那些号照样被消耗掉，缺口才是
///   「要重拉」的唯一可见信号（✗ 不得改成投递时才编号，那会把丢过的痕迹一并抹掉）。
/// 位置：`name` 保持既有事件名，前端适配为现有 handler 的 `{payload}`（§9），✗ 本层不改名。
#[derive(Clone, Debug, Serialize)]
pub struct EventEnvelope {
    pub generation: u64,
    pub sequence: u64,
    pub name: &'static str,
    pub payload: serde_json::Value,
}

// ── 订阅表 ──────────────────────────────────────────────

/// 一路订阅的运行期状态。
/// ✓ `closed` 与 `resync` 是原子量而不是 `Mutex<bool>` 里的字段：`publish` 持订阅表锁写它们、
///   流侧不持锁读它们，改成加锁读会让流的 poll 依赖总线锁（clippy `mutex_atomic` 同向）。
/// 依据：`rx` 裹在 `Mutex<Option<..>>` 里，是为了让「按 `&self` 取件的订阅者」与「按值持有
///   接收端的流」共用同一个槽，而不会同时存在两个读者。
struct Slot {
    /// 接收端；被 `into_stream` 取走后为 `None`。
    rx: Mutex<Option<mpsc::Receiver<EventEnvelope>>>,
    /// 被同会话的新连接顶掉 / 会话撤销 / 总线关停——三种「本流该结束」的合一信号。
    closed: AtomicBool,
    /// 「需要客户端重拉」的带外标志：队列满时通道里塞不进去，只能走这一路；丢弃腿与唤醒帧并行
    ///   （两档各自服务「正在排水」与「正挂在 poll 上」，判据见 `discard_event`）。
    resync: AtomicBool,
}

/// 订阅被拒的原因档。
/// ✓ 两档必须由变体区分（AGENTS 架构纪律 11「两条出口语义不同时必须由类型区分」）：
///   端点据此分别回 503 / 429，✗ 不得折成一枚 `Err(())` 让调用侧猜。
/// 依据：协议 §7 的状态归属把「关停或队列不可用」定在 503、「限额」定在 429；两者对客户端
///   的动作不同——关停要等**新代际**（退避重连才有意义），满额只要少开一条连接。
/// 位置：分支判定只在 `EventBus::subscribe`，✗ 端点不得回查总线内部状态再判一次。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubReject {
    /// 本代际总线已关停（`shutdown` 之后不再接受任何订阅）。
    Closed,
    /// 总额度 `Limits::MAX_SSE_TOTAL` 已满，且本会话没有可顶掉的旧行。
    Full,
}

/// 订阅表的一行：发送端 + 该订阅者的状态。
/// ✓ `tx` 的唯一持有者就是这张表：`publish` 靠它入队，行被摘掉即 `tx` 析构，
///   流侧的 `poll_recv` 随之结束（不必另发关闭信号）。
struct Subscription {
    tx: mpsc::Sender<EventEnvelope>,
    slot: Arc<Slot>,
}

/// 总线的可变部分；放进 `Arc` 才能既被总线、又被订阅者与流共享同一张表。
/// 依据：流析构时要回到这张表里摘掉自己那一行 ⇒ 表不能只挂在 `EventBus` 的 `&self` 上。
struct Shared {
    /// 全局序号分配器：全体订阅者共用一条序号轴。
    /// 依据：八枚转发事件对每个订阅者都是同一份广播，共用一轴才能让「A 溢出」与
    ///   「A 看到缺口」是同一件事；各订阅者各自一轴时，被丢的号对它自己也不可见。
    seq: AtomicU64,
    /// 总线是否已关停（置位后不再入队）。
    closed: AtomicBool,
    /// 会话 token → 订阅行：每会话至多一行（§5「每会话 1 条，重复连接替换旧连接」）。
    /// ✗ token 是秘密：这张表的键不得进日志、事件载荷或任何错误文案。
    table: Mutex<HashMap<String, Subscription>>,
}

// ── 事件总线 ────────────────────────────────────────────

/// 一个服务代际的事件总线。
/// ✓ `generation` 建总线时定死（一次启停一个代际）：跨代事件由前端按这一枚判弃，
///   ✗ 不得在发布时现取「当前代际」——那会把新代际的号贴到旧代际的流上。
/// 依据：协议 §9「重连后收到先前代际事件必须丢弃」；换代由 `EventBusSlot` 负责，
///   本字段负责让每条封套带上可判的代际号。
#[derive(Clone)]
pub struct EventBus {
    generation: u64,
    shared: Arc<Shared>,
}

impl EventBus {
    /// 建一枚空总线（订阅表为空、序号从 0 起）。
    pub fn new(generation: u64) -> Self {
        Self {
            generation,
            shared: Arc::new(Shared {
                seq: AtomicU64::new(0),
                closed: AtomicBool::new(false),
                table: Mutex::new(HashMap::new()),
            }),
        }
    }

    /// 判据：按会话订阅一条流——同一 token 的旧订阅被**顶掉**（旧流必须收到结束信号），
    ///   ✗ 不得并存两条（那会让一个会话吃掉两格总额度）。
    /// ✓ 新会话超总额度即拒（`Err(SubReject::Full)`，端点折成 429），
    /// ✗ 不得挤掉别人的连接：会话数上界
    ///   归认证层管，本层不越权替它决定谁该断线。
    /// ✓ 已关停的总线回 `Err(SubReject::Closed)`（端点折成 503），与满额不同档（判据见 `SubReject`）。
    /// 依据：协议 §5「每会话 1 条，总计最多 16；重复连接替换本会话旧连接」。本函数真正判的
    ///   限额只有总额度一枚，数值取自 `Limits::MAX_SSE_TOTAL`；「每会话 1 条」由「表按 token
    ///   一行 + 插入即顶替」的结构保证，✗ 不得另写一支数 `Limits::MAX_SSE_PER_SESSION` 的分支
    ///   ——那枚常量是口径声明，在本层没有判据地位（无消费点）。
    /// 位置：返回的 `Subscriber` 已占住接收端，`into_stream` 之前事件照样入队——
    ///   「先订阅队列再发 hello」的次序由此保证（见 `HELLO_EVENT` 依据）。
    pub fn subscribe(&self, session_token: &str) -> Result<Subscriber, SubReject> {
        if self.shared.closed.load(Ordering::Acquire) {
            return Err(SubReject::Closed);
        }
        let (tx, rx) = mpsc::channel(Limits::EVENT_QUEUE);
        let slot = Arc::new(Slot {
            rx: Mutex::new(Some(rx)),
            closed: AtomicBool::new(false),
            resync: AtomicBool::new(false),
        });
        let mut table = lock_unpoisoned(&self.shared.table);
        // ✓ 先判额度再改表：满则原地返回，旧行原样保留（失败路径不留半新半旧的状态）。
        if !table.contains_key(session_token) && table.len() >= Limits::MAX_SSE_TOTAL {
            return Err(SubReject::Full);
        }
        let baseline = self.shared.seq.load(Ordering::Acquire);
        let replaced = table.insert(
            session_token.to_string(),
            Subscription {
                tx,
                slot: slot.clone(),
            },
        );
        drop(table);
        if let Some(replaced) = replaced {
            // 旧行离开表 ⇒ 它的 `tx` 随本块析构；`closed` 让旧流下一轮 poll 立即结束，
            // ✗ 不得只靠「队列空了」隐式收尾（队列里有货时旧流会一直发到发完）。
            // 位置：收尾必须整段落在 `drop(table)` 之后——发送端在锁区外析构的判据见
            //   `close_all_sessions`，顶替腿与它同一条边，✗ 不得在表锁里 `Sender::drop`。
            replaced.slot.closed.store(true, Ordering::Release);
        }
        Ok(Subscriber {
            bus: self.clone(),
            slot,
            token: session_token.to_string(),
            generation: self.generation,
            baseline,
        })
    }

    /// 判据：广播一条事件——**非阻塞**，满则置该订阅者的 resync 并让它看见序号缺口。
    /// ✓ 持订阅表锁的区间只做「克隆载荷 + `try_send` + 置标志」三件纯内存动作，
    ///   ✗ 不得在里面写日志、发网络或等 future（AGENTS 纪律 1）。
    /// ✓ 序号先于任何订阅者分配：一条事件对全体是同一个号，被丢掉的号照样消耗 ⇒
    ///   缺口对每个人都可见（判据见 `EventEnvelope::sequence`）。
    /// 位置：调用线程 = `app.emit` 的调用线程（纪律 5），因此本函数不得 await。
    pub fn publish(&self, name: &'static str, payload: serde_json::Value) {
        if self.shared.closed.load(Ordering::Acquire) {
            return;
        }
        let sequence = self.shared.seq.fetch_add(1, Ordering::AcqRel) + 1;
        let table = lock_unpoisoned(&self.shared.table);
        for sub in table.values() {
            if sub.slot.closed.load(Ordering::Acquire) {
                continue;
            }
            let envelope = EventEnvelope {
                generation: self.generation,
                sequence,
                name,
                payload: payload.clone(),
            };
            // `Full`（队列满）与 `Closed`（接收端已随流析构）落同一档：置 resync 而非静默丢。
            if sub.tx.try_send(envelope).is_err() {
                sub.slot.resync.store(true, Ordering::Release);
            }
        }
    }

    /// 判据：`config-changed` 的唯一投影入口——payload 是**整份 `Config`** 的序列化结果
    ///   （`commands.rs` 的 emit 就是这个形状），必须经 `RemoteConfig` 的正向字段清单过滤。
    /// ✓ 用 `from_value::<RemoteConfig>` 反灌，复用 `model` 那份字段清单：
    /// ✗ 不得在消费点
    ///   再抄一份字段名，✗ 更不得回查 `config::with_config` 取真值——回调跑在 `emit` 的调用
    ///   线程上，而 `CONFIG` 是不可重入的 std Mutex，同线程再取即自死锁（AGENTS 纪律 5/7）。
    /// 依据：`RemoteConfig` **不带** `deny_unknown_fields`——整份 `Config` 的键远多于清单，
    ///   未知键必须忽略，加了反序列化必然失败。
    /// 位置：投不出去（载荷形状不符）走 `discard_event` 留洞，✗ 不得退化成原样转发。
    pub fn publish_config_filtered(&self, payload: serde_json::Value) {
        let remote = match serde_json::from_value::<RemoteConfig>(payload) {
            Ok(remote) => remote,
            Err(_) => {
                self.discard_event();
                return;
            }
        };
        match serde_json::to_value(remote) {
            Ok(filtered) => self.publish(CONFIG_EVENT, filtered),
            // 清单里没有不可表示的值（无 `f64` ⇒ 无 NaN），走到这里属编码错误；
            // 仍然只丢不外发，✗ 不得把未过滤的原始载荷补发出去。
            Err(_) => self.discard_event(),
        }
    }

    /// 判据：一条事件「投不出去」时**必须留下序号空洞并向全体请求重同步**，✗ 不得静默跳过。
    /// 依据：协议 §9 把「序号跳跃」列为客户端触发完整刷新的第一档；只消耗号而不投递，缺口就在，
    ///   前端按 §9 自行重拉，本层无需知道是谁掉的。
    /// ✓ 置位之外还必须投一帧唤醒读者：`resync` 是带外标志，不是唤醒源——空闲流正 `Pending` 在
    ///   `rx.poll_recv` 上，只置位就得等下一条真事件或一个心跳（`Limits::SSE_KEEPALIVE_MS`）才
    ///   有人去读它，那段时间远端对着的是已经作废的快照。
    /// 依据：投的是既有 resync 帧形态（与 `SubscriberStream::control_frame` 同形：四键 +
    ///   `payload` 恒 `null` + 序号取当前分配点），✗ 不得为唤醒再引入第二枚原语（`Notify` 与
    ///   通道并存 = 两处各写一半）。置位与投递两条腿都在 ⇒ 已挂在 poll 上的流被叫醒、正在排水的
    ///   流靠标志各取一路；同一次丢弃最多出两帧，前端的合帧窗口（`lan-transport.js` 的
    ///   `RESYNC_MS`）折成一次重拉。
    /// 位置：本方法是「丢弃」的唯一落点（投影失败、载荷不可解析都归这里），
    ///   ✗ 调用点不得自己 `fetch_add` 一遍。
    pub fn discard_event(&self) {
        if self.shared.closed.load(Ordering::Acquire) {
            return;
        }
        self.shared.seq.fetch_add(1, Ordering::AcqRel);
        let table = lock_unpoisoned(&self.shared.table);
        for sub in table.values() {
            sub.slot.resync.store(true, Ordering::Release);
            // 队满 ⇒ 该流正在排水，排水时要么看见队列里的这一帧、要么在下一轮 poll 读到刚置的
            //   标志（`Slot::resync` 的判据），两档都不改变「客户端会重拉」这个结果 ⇒ 无状态后果。
            let _ = sub.tx.try_send(EventEnvelope {
                generation: self.generation,
                sequence: self.shared.seq.load(Ordering::Acquire),
                name: RESYNC_EVENT,
                payload: serde_json::Value::Null,
            });
        }
    }

    /// 判据：撤销某会话的连接（退出登录 / 会话撤销）——摘表 + 置 `closed`，流在下一次 poll 结束。
    /// ✓ 只摘该会话那一行，
    /// ✗ 不得顺手清别人的（§7 的退出语义是「撤销本会话」）。
    /// 位置：会话存在性的判定仍在认证层，本函数只关流，不撤销会话。
    pub fn close_session(&self, session_token: &str) {
        // 位置：守卫是本语句的临时量，取出即出临界区；落点的判据只在 `close_all_sessions`。
        let sub = lock_unpoisoned(&self.shared.table).remove(session_token);
        if let Some(sub) = sub {
            sub.slot.closed.store(true, Ordering::Release);
        }
    }

    /// 判据：总线整体关停（服务停止 / 换代前先关旧门）——置位后不再入队，在飞的流在
    ///   下一次 poll 因 `closed` 结束。
    /// ✓ 先置总线 `closed`、再摘各行：反过来的话，一个已摘行但尚未置 `closed` 的订阅者
    ///   会被并发的 `publish` 重新看见（协议 §5「优雅停止先关闭认证与 SSE」的次序）。
    /// 位置：`SubscriberStream::drop` 之后仍会尝试摘自己那一行，表已空 ⇒ 按指针比对落空。
    /// ✓ 判据：置位之后直接复用 `close_all_sessions` 摘行，drain 循环不在这里写第二份。
    pub fn shutdown(&self) {
        self.shared.closed.store(true, Ordering::Release);
        self.close_all_sessions();
    }

    /// 判据：整排摘行而**不关总线**——重置访问码要的是「在连的流立刻断、服务还继续接新订阅」，
    ///   ✗ 不得复用 `shutdown`：那会置位总线级 `closed`，此后 `subscribe` 恒回
    ///   `SubReject::Closed`、`publish` 直接返回 ⇒ 服务名义上还在跑，事件通道却永久哑了。
    /// 依据：`closed` 只落在各行自己的 `Slot` 上，与 `subscribe` 顶掉旧行、`close_session`
    ///   摘单行是同一枚收尾原语（旧流下一轮 poll 见 `Ready(None)`，✗ 不靠「队列空了」隐式收尾）。
    /// 位置：本方法是「换码但服务照跑」这一档的整排摘行原语，生产侧唯一入口是
    ///   `Supervisor::set_access_code` 的成功腿，`shutdown` 置位后也复用本方法——摘行的循环
    ///   **只在这一处**，「发送端在锁区之外析构」这条判据也只写在这里：`subscribe` 顶替、
    ///   `close_session` 撤单行、`detach` 流析构三条腿共用它，✗ 不得在任一腿里复述；
    ///   三具函数体的先后形态由 `row_teardown_happens_after_the_table_lock_is_released` 钉住。
    pub fn close_all_sessions(&self) {
        let drained: HashMap<String, Subscription> = {
            let mut table = lock_unpoisoned(&self.shared.table);
            std::mem::take(&mut *table)
        };
        // 发送端在本锁区**之外**析构：`Sender` 落进 `Drop` 要摸通道自己的内部锁，把它收进
        // 订阅表锁里没有收益（表越大、锁越久）。该嵌套本身是登记过的边，见 `state.rs` 白名单
        // 第 4 条；`publish` 的 `try_send` 走同一枚边。
        for (_, sub) in drained {
            sub.slot.closed.store(true, Ordering::Release);
        }
    }

    /// 判据：当前占用的 SSE 名额数（运行期用它填 `LanStatus::client_count`）。
    pub fn subscriber_count(&self) -> usize {
        lock_unpoisoned(&self.shared.table).len()
    }

    /// 判据：流析构时只摘**自己那一行**——按 `Arc` 指针比对。
    /// 依据：同会话重连会先把旧行换成新行，旧流的 `Drop` 若无条件按 token 删除，就会把刚
    ///   接上的新连接踢掉（表现为「刷新一次页面后事件再也不来」）。
    /// 位置：与 `server` 的在途航班清槽同一手法（指针比对，✗ 不按 token 盲删）。
    fn detach(&self, session_token: &str, slot: &Arc<Slot>) {
        let mine = {
            let mut table = lock_unpoisoned(&self.shared.table);
            if table
                .get(session_token)
                .is_some_and(|cur| Arc::ptr_eq(&cur.slot, slot))
            {
                table.remove(session_token)
            } else {
                None
            }
        };
        // 位置：命中判定与摘行收在同一内层块，守卫随块末出临界区；落点的判据只在
        //   `close_all_sessions`。
        drop(mine);
    }
}

// ── 订阅者 ──────────────────────────────────────────────

/// 一次订阅的句柄：生产路径只用 `into_stream()`，其余三枚方法是**测试可见面**（`#[cfg(test)]`）。
/// ✓ 它不持有发送端：只有订阅表持有 `tx`，所以「行被摘掉」就是「这条流再也收不到东西」的
///   充分条件，✗ 不得在这里再存一枚 `Sender`（那会让顶掉与撤销都不起作用）。
pub struct Subscriber {
    bus: EventBus,
    slot: Arc<Slot>,
    token: String,
    generation: u64,
    baseline: u64,
}

impl Subscriber {
    /// 判据：本订阅是否已被顶掉 / 撤销 / 关停。
    #[cfg(test)]
    pub fn is_closed(&self) -> bool {
        self.slot.closed.load(Ordering::Acquire)
    }

    /// 判据：取走「需要重同步」标志（读一次清一次，对应「一条 resync 帧只发一次」）。
    #[cfg(test)]
    pub fn take_resync_flag(&self) -> bool {
        self.slot.resync.swap(false, Ordering::AcqRel)
    }

    /// 判据：非阻塞取一条封套（测试与溢出判定用）；已结束或空队列都回 `None`。
    /// ✗ 不得在生产路径调用：它与 `into_stream` 抢同一个接收端。
    #[cfg(test)]
    pub fn try_next(&self) -> Option<EventEnvelope> {
        if self.slot.closed.load(Ordering::Acquire) {
            return None;
        }
        let mut guard = lock_unpoisoned(&self.slot.rx);
        let rx = guard.as_mut()?;
        rx.try_recv().ok()
    }

    /// 判据：转成 SSE 用的流；`auth` 是会话复核的入口——协议 §9「会话期限必须在长连接存活期间
    ///   复核，不能只在握手校验」，而该判定的唯一原语是 `auth::AuthManager::session_is_live`。
    /// ✗ 流里不得另算一遍到期时间（两把尺），
    /// ✗ 也不得只信握手那次判定。
    /// 位置：本函数把接收端从 `Slot` 取走，此后按接收端的入口一律落空（判据见 `try_next`）。
    pub fn into_stream(self, auth: Arc<Mutex<AuthManager>>) -> SubscriberStream {
        let taken = lock_unpoisoned(&self.slot.rx).take();
        // ✓ 取不到只可能是「同一订阅被转换两次」，而本函数按值消费 `Subscriber` ⇒ 类型上
        //   不可能；落空时给一个已关闭的通道，本流按「无数据」正常结束，✗ 不 panic。
        // 依据：发布档是 `Cargo.toml` 的 `[profile.release] panic = "abort"` ⇒ panic 不展开，
        //   tower 那层「单请求 panic 只断这一条连接」的兜底在发布构建里根本不存在，现场是
        //   整个进程当场终止（任务栏组件、托盘、局域网服务一起没），比空流严重一整个进程。
        let (idle_tx, idle_rx) = mpsc::channel::<EventEnvelope>(1);
        drop(idle_tx);
        SubscriberStream {
            bus: self.bus,
            slot: self.slot,
            rx: taken.unwrap_or(idle_rx),
            auth,
            token: self.token,
            hello: Some(EventEnvelope {
                generation: self.generation,
                sequence: self.baseline,
                name: HELLO_EVENT,
                payload: serde_json::Value::Null,
            }),
        }
    }
}

// ── 订阅者流 ────────────────────────────────────────────

/// 手写的流实现：`Sse` 要的正是 `Stream<Item = Result<Event, E>>`。
/// ✓ 不引 `futures-util` 作直接依赖：`tokio_stream::Stream` 是 `futures_core::Stream` 的再导出
///   （tokio-stream-0.1.19 `src/lib.rs:117`，不在任何 feature 门内），
///   而 `Cargo.toml` 的 `tokio-stream` 依赖行已声明它。
/// ✓ 帧序固定为 hello → resync（若标志已置）→ 数据帧：溢出时通道是满的，resync 只能走
///   带外标志那一路，先出控制帧才谈得上「让客户端知道要重拉」。
/// ✓ 全局口径：靠「每轮 poll 复核会话 + 心跳唤醒」收尾的只有**不碰订阅表**的那几条腿
///   （`AuthManager::revoke` 单条撤销与到期）；显式摘行的入口今天有三处——`session_logout`
///   走 `close_session`、重置访问码走 `close_all_sessions`、关停走 `shutdown`，三处的判据各自
///   写在实现点，✗ 不得在本类型上复述。
/// 依据：空闲长连接靠复核收尾时最迟在一个心跳期内归还名额，数值只取
///   `Limits::SSE_KEEPALIVE_MS`（✗ 不得在此写第二份秒数）。
/// 位置：`Sse` 的组装与响应头在 `server::events_stream`，本类型只产帧。
pub struct SubscriberStream {
    bus: EventBus,
    slot: Arc<Slot>,
    rx: mpsc::Receiver<EventEnvelope>,
    auth: Arc<Mutex<AuthManager>>,
    /// 本流所属会话的 token：只用于向认证层问「还活着吗」，✗ 不得进日志与载荷。
    token: String,
    /// 待发的 hello（取走即 `None`）。
    hello: Option<EventEnvelope>,
}

impl SubscriberStream {
    /// 判据：会话是否仍然活着——存在性与绝对期限两腿全走认证层的同一枚原语。
    /// ✓ 持锁区只做一次查表（纯内存），守卫是本语句的临时量，
    /// ✗ 不得提到外层跨住后续动作。
    /// 依据：`auth::AuthManager::session_is_live` 正是为「只带 Cookie、带不了 CSRF 头」的
    ///   `EventSource` 通道定的那枚判定原语（`verify` 在这一档恒假，✗ 不得用它）。
    fn session_live(&self) -> bool {
        lock_unpoisoned(&self.auth).session_is_live(&self.token)
    }

    /// 判据：控制帧（hello / resync）的唯一构造点。
    /// 依据：载荷只有整型、常量事件名与 `null`，`serde_json` 对这类值不可能失败（无 `f64`
    ///   ⇒ 无 NaN 一档）⇒ 这里的 `expect` 不是吞错，而是把「不可能的编码错误」按 panic 处理，
    ///   与 `server::build` 对公共头的同一口径。
    fn control_frame(generation: u64, sequence: u64, name: &'static str) -> SseEvent {
        let envelope = EventEnvelope {
            generation,
            sequence,
            name,
            payload: serde_json::Value::Null,
        };
        SseEvent::default().data(serde_json::to_string(&envelope).expect("控制帧必须可序列化"))
    }

    /// 判据：数据帧编码——超过 `Limits::MAX_EVENT_BYTES` 的一律不发（协议 §5「每条事件最大
    ///   256 KiB」），由调用侧置 resync；✗ 不得截断后发送（截断的 JSON 前端解析失败，
    ///   比「知道要重拉」更糟）。
    /// 依据：`Event::data` 只在「同一 Event 已写过 data」时 panic（axum-0.8.9
    ///   `src/response/sse.rs:231-233`），本模块每帧新建 Event ⇒ 只写一次；换行不会踩 panic——
    ///   它被拆成多条 `data:` 行（同文件 178-187），而 `serde_json` 把字符串里的控制字符
    ///   一律转义 ⇒ 载荷本身不带裸换行，一帧仍是一条 `data:`。
    fn encode(&self, envelope: &EventEnvelope) -> Option<SseEvent> {
        let body = serde_json::to_string(envelope).ok()?;
        if body.len() > Limits::MAX_EVENT_BYTES {
            return None;
        }
        Some(SseEvent::default().data(body))
    }
}

impl tokio_stream::Stream for SubscriberStream {
    type Item = Result<SseEvent, Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        loop {
            // ✓ 每一轮 poll 都先复核会话：到期与撤销都在这一档结束长连接（判据见 `session_live`）。
            if self.slot.closed.load(Ordering::Acquire) || !self.session_live() {
                self.slot.closed.store(true, Ordering::Release);
                return Poll::Ready(None);
            }
            if let Some(hello) = self.hello.take() {
                let frame = Self::control_frame(hello.generation, hello.sequence, HELLO_EVENT);
                return Poll::Ready(Some(Ok(frame)));
            }
            if self.slot.resync.swap(false, Ordering::AcqRel) {
                let frame = Self::control_frame(
                    self.bus.generation,
                    self.bus.shared.seq.load(Ordering::Acquire),
                    RESYNC_EVENT,
                );
                return Poll::Ready(Some(Ok(frame)));
            }
            match self.rx.poll_recv(cx) {
                Poll::Ready(Some(envelope)) => match self.encode(&envelope) {
                    Some(event) => return Poll::Ready(Some(Ok(event))),
                    // 事件过大：置标志后回到循环顶部，本轮就把重同步帧发出去。
                    None => self.slot.resync.store(true, Ordering::Release),
                },
                // 发送端随订阅行一起析构（顶掉 / 撤销 / 关停），到这里就是「本流结束」。
                Poll::Ready(None) => return Poll::Ready(None),
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

impl Drop for SubscriberStream {
    /// 判据：连接关闭必须摘掉订阅行（HTTP 层断开不会另行通知总线）。
    /// 位置：只摘自己那一行的判据见 `EventBus::detach`。
    fn drop(&mut self) {
        self.bus.detach(&self.token, &self.slot);
    }
}

// ── 代际槽位 ────────────────────────────────────────────

/// 监听回调要用的「当前总线」槽位。
/// 判据：监听只装一次、事件按「当前 bus」路由——✗ 把 `Arc<EventBus>` 固定进监听闭包会让
///   换端口/换网卡之后新建的 bus 永远收不到事件（表现为 SSE 从此不再更新）。
/// 依据：协议 §9「事件监听只安装一次，回调按当前代际把事件投给现在的 bus」。
pub struct EventBusSlot {
    current: Mutex<Option<Arc<EventBus>>>,
}

impl EventBusSlot {
    /// 建空槽：未起服务时监听已在，但投不到任何 bus 上（`with` 落空即弃）。
    pub fn new() -> Self {
        Self {
            current: Mutex::new(None),
        }
    }

    /// 判据：新代际进入时整枚替换旧 bus。
    /// ✓ 旧 bus 的关停由运行期层负责，顺序是**先停旧代再起新代**（`runtime::Inner::start`），
    ///   ✗ 不得在槽位里顺手 `shutdown`：这里没有「哪个是旧的」的语义，跨代动作属于启停层。
    pub fn install(&self, bus: Arc<EventBus>) {
        *lock_unpoisoned(&self.current) = Some(bus);
    }

    /// 判据：关停时先摘槽、再关流——摘槽之后到达的事件投不到任何 bus（`with` 落空即弃），
    ///   这正是「服务已停却还在往队列里塞事件」的挡板。
    pub fn clear(&self) {
        *lock_unpoisoned(&self.current) = None;
    }

    /// 判据：运行期层要「摘掉当前代际的订阅行」时必须经本槽位取总线，✗ 不得在调用方另存
    ///   一枚 `Arc<EventBus>` 绕开代际归属（口径同 `install` / `clear`）。
    /// 位置：`EventBus::close_all_sessions` 的生产侧包装；未起服务时 `with` 落空即无动作。
    pub fn close_all(self: &Arc<Self>) {
        self.with(|bus| bus.close_all_sessions());
    }

    /// 判据：在锁外跑 `f`。
    /// ✓ 克隆出的 `Arc<EventBus>` 是局部量、槽锁在调用 `f` 之前已释放：`f` 里要取订阅表锁，
    ///   两把锁嵌套等于凭空多出一条边（AGENTS 纪律 2）。
    /// 依据：`Arc` 克隆只是计数 +1，取到句柄后 bus 本体不会被槽的替换释放掉。
    pub fn with<F: FnOnce(&Arc<EventBus>)>(self: &Arc<Self>, f: F) {
        let bus = lock_unpoisoned(&self.current).clone();
        if let Some(bus) = bus {
            f(&bus);
        }
    }
}

impl Default for EventBusSlot {
    fn default() -> Self {
        Self::new()
    }
}

// ── 监听安装 ────────────────────────────────────────────

/// 判据：把协议 §9 的转发清单挂成本机监听；**只装一次**，与服务代际无关。
/// ✓ 用 `listen` 而不是 `once`：转发是长期职责，一次性监听在第一条事件后就失效。
/// ✓ 回调体只有「退出检查 + 一次有界投递」两件事：无枚举、无网络、无 await、无 sleep
///   （AGENTS 纪律 15 + 协议 §2「监听回调只做退出检查和有界非阻塞投递」）。
/// 依据：`app.emit` 在调用线程上同步跑监听器（纪律 5），而多数 emit 点在本机主线程上。
/// ✓ 不保留返回的 `EventId`（不撤销监听，它与进程同寿命）：换代靠 `EventBusSlot`，
///   ✗ 不得靠「重挂一次监听」——那会在同一条事件上留下两个投递者。
/// 位置：`config-changed` 的投影分流在回调里按事件名选入口（`publish_config_filtered`），
///   字段清单本身仍只有一份（`model::RemoteConfig`）。
/// 位置：唯一调用点在 `lan_control::install`（装配腿），起停的代际推进不再碰它。
pub fn install_listeners(app: &AppHandle, slot: Arc<EventBusSlot>) {
    for &name in FORWARDED_EVENTS {
        let slot = slot.clone();
        app.listen(name.to_string(), move |event: HostEvent| {
            if is_exiting() {
                return;
            }
            // ✓ 载荷在本线程解析成 `Value`（纯内存）：封套的 `payload` 口径是 JSON 值，
            //   ✗ 不得把裸字符串塞进去（前端按对象取值）；解析不出来按「投不出去」留洞。
            let parsed = serde_json::from_str::<serde_json::Value>(event.payload());
            slot.with(|bus| match parsed {
                Ok(payload) if name == CONFIG_EVENT => bus.publish_config_filtered(payload),
                Ok(payload) => bus.publish(name, payload),
                Err(_) => bus.discard_event(),
            });
        });
    }
}

// ── 测试 ────────────────────────────────────────────────

/// 判据：跨模块的文本断言用例要剥注释，只许从这里取口径（`model.rs` 的 `production_part`
///   把切点锚在 `#[cfg(test)]` 紧跟 `mod tests {` 这两行上，故 ✗ 不得给测试模块加可见性，
///   改用这一行门面转发）。
/// 位置：实现仍在下面的测试模块里 `strip_comments`，本行只是跨模块入口。
#[cfg(test)]
pub(crate) use tests::strip_comments;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lan_control::auth::{AuthLimits, AuthManager, Clock};
    use std::sync::atomic::AtomicUsize;
    use std::task::{Wake, Waker};
    // 生产侧刻意全限定写 `impl tokio_stream::Stream`（不把同名 trait 带进模块作用域），
    // 用例要调 `poll_next` 则必须把它 import 进来。
    use tokio_stream::Stream;

    /// 可控时钟：会话到期那一档必须能人为越线（真实时钟要等 60 秒，✗ 不得用 sleep 赌时序）。
    struct TickClock(AtomicU64);

    impl TickClock {
        fn at(ms: u64) -> Arc<Self> {
            Arc::new(Self(AtomicU64::new(ms)))
        }

        fn advance_to(&self, ms: u64) {
            self.0.store(ms, Ordering::Release);
        }
    }

    impl Clock for TickClock {
        fn now_ms(&self) -> u64 {
            self.0.load(Ordering::Acquire)
        }
    }

    /// 一份带活会话的认证器 + 该会话的 token（订阅表按它索引，与端点取到的 Cookie 同源）。
    /// ✗ token 是秘密：不得进断言消息与日志。
    fn live_session(now: &Arc<TickClock>) -> (Arc<Mutex<AuthManager>>, String) {
        let mut auth = AuthManager::new(AuthLimits::test_default(), now.clone());
        let code = auth.access_code();
        let session = auth
            .try_login("192.0.2.7:54321", &code)
            .expect("测试内用当前访问码登录必须成功");
        (Arc::new(Mutex::new(auth)), session.token)
    }

    /// 手工推进一轮 `poll_next`（空转 waker 档）。
    /// ✓ 不引 `futures-util` 的 `StreamExt::next` / `futures` 的 `poll!`：本模块的判定只覆盖
    ///   「有货立刻 Ready」与「无货 Pending」两档，空转 waker 足以判这两档。
    /// 依据：`poll_recv` 在队列非空时不经唤醒即返回 Ready
    ///   （tokio-1.53.1 `src/sync/mpsc/bounded.rs:650`），`Waker::noop` 是 std 常量构造。
    /// 位置：唤醒计数那一档走 `poll_with`，✗ 不得拿本函数判唤醒（noop 的 wake 是空操作）。
    fn poll_frame(stream: Pin<&mut SubscriberStream>) -> Poll<Option<SseEvent>> {
        poll_with(stream, Waker::noop())
    }

    /// 用**调用方给的 waker** 推进一轮 `poll_next`——判「谁被叫回来」时必须把 waker 换成
    ///   能记账的那一枚（`Waker::noop` 收到唤醒信号什么也不做，会把判据吃掉）。
    fn poll_with(stream: Pin<&mut SubscriberStream>, waker: &Waker) -> Poll<Option<SseEvent>> {
        let mut cx = Context::from_waker(waker);
        match stream.poll_next(&mut cx) {
            Poll::Ready(Some(Ok(event))) => Poll::Ready(Some(event)),
            // `Infallible` 无值可构 ⇒ 这一档写出来只为让「流不会失败」是编译期事实。
            Poll::Ready(Some(Err(e))) => match e {},
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }

    /// 记账 waker：每被唤醒一次计数加一。
    /// 依据：`std::task::Wake`（Rust 1.51 起稳定）把 `Arc<Self>` 直接变成 `Waker`，
    ///   ✗ 不为此引 `futures` 的 `AtomicWaker` / `waker_fn` 一类第三方。
    #[derive(Default)]
    struct WakeCount(AtomicUsize);

    impl Wake for WakeCount {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// 判据取值：`sse::Event` 的字段全私有且无 getter（axum-0.8.9 `src/response/sse.rs:171`
    ///   只 derive 了 `Debug`）⇒ 按「帧里带哪枚事件名」判定。
    /// 依据：hello / resync / 业务事件三档的载荷各自唯一含其事件名，且测试载荷刻意不含
    ///   `hello` / `resync` 两词 ⇒ 子串判定不会串档。
    fn frame_carries(event: &SseEvent, name: &str) -> bool {
        format!("{:?}", event).contains(name)
    }

    /// 判据：转发白名单 = 协议 §9 的八枚，集合与顺序都定死；`config-changed` 必须在清单内
    ///   （投影分支挂在这枚事件上）。
    /// 可证伪：从清单里删任一枚、加 `switch-tab` / `shortcut-recorded` / `update-available` /
    ///   `material-changed` 或改成重复项 ⇒ 转红。
    #[test]
    fn forwarded_list_is_the_protocol_set() {
        let expected: &[&str] = &[
            "24g-battery-updated",
            "bt-battery-updated",
            "devices-changed",
            "audio-devices-changed",
            "volume-changed",
            "a2dp-changed",
            "config-changed",
            "locale-changed",
        ];
        assert_eq!(FORWARDED_EVENTS, expected, "白名单必须与 §9 同项同序");
        for denied in [
            "switch-tab",
            "shortcut-recorded",
            "update-available",
            "material-changed",
        ] {
            assert!(
                !FORWARDED_EVENTS.contains(&denied),
                "{denied} 属「最容易被顺手加进来」的一类，必须不转发"
            );
        }
        assert!(
            FORWARDED_EVENTS.contains(&CONFIG_EVENT),
            "投影入口只服务清单内的这一枚事件"
        );
        let mut uniq = FORWARDED_EVENTS.to_vec();
        uniq.sort();
        uniq.dedup();
        assert_eq!(uniq.len(), FORWARDED_EVENTS.len(), "清单不得有重复项");
    }

    /// 判据：订阅者按**会话**唯一；同一会话第二次连接顶掉第一条（旧流必须收到结束信号，
    /// 不能留下双份连接吃掉 16 个额度）。
    #[test]
    fn one_stream_per_session_with_replacement() {
        let bus = EventBus::new(7);
        let a1 = bus.subscribe("t1").unwrap();
        let a2 = bus.subscribe("t1").unwrap();
        assert!(a1.is_closed(), "旧订阅应被关闭");
        let n = bus.subscriber_count();
        assert_eq!(n, 1, "同一会话只占一个 SSE 名额");
        let _ = a2;
    }

    /// 判据：从 `include_str!` 的源码文本里抠出一具函数体——按签名定位，收口取首个 4 空格缩进的
    ///   `}`；抠不到必须点名是哪一具函数。
    /// 依据：`impl` 块内的语句都收在 8 空格以上，4 空格 `}` 只可能是本函数的收口。
    /// 位置：文本断言的取体口径只在这一处，✗ 不得在每条断言里各写一遍定位与切片。
    fn text_fn_body<'s>(src: &'s str, signature: &str, func: &str) -> &'s str {
        let start = src
            .find(signature)
            .unwrap_or_else(|| panic!("{func} 的定义必须存在"));
        let end = src[start..]
            .find("\n    }")
            .unwrap_or_else(|| panic!("{func} 的函数体必须闭合"));
        &src[start..start + end]
    }

    /// 判据：从订阅表摘下来的那一行（连同它的 `Sender`）必须在表锁守卫出临界区**之后**才落——
    ///   三条腿逐具体检：`subscribe` 顶替、`close_session` 撤单行、`detach` 流析构，
    ///   ✗ 不得只钉其中一腿（口径是三条共用的，只盖一条等于其余两条脱保）。
    /// 依据：`Sender::drop` 要摸通道自己的内部锁，把它收进表锁里只是白加一段持锁时长；该嵌套
    ///   本身登记在 `state.rs` 白名单第 4 条，取向与 `close_all_sessions`（判据唯一落点）同一条边。
    /// ✓ 每条腿的偏移都按**语句形态**取（带缩进或带分号的整句）。
    /// ✗ 不得按裸符号首次命中——函数体的注释里就写着 `drop(table)`，按符号名匹配会命中注释、
    ///   把先后关系判反。
    /// 位置：文本断言而非运行期断言——锁序没有可观察面，等价重构只能钉写法（同 `dispatch.rs`
    ///   的 `backend_error_detail_passes_the_clip` 一档）；取源与同文件其余文本断言同一手法
    ///   （编译期 `include_str!`），✗ 不得改回运行期读盘——同一份源码两种取法，改提取口径时
    ///   必然只改一半。
    /// 可证伪：把任一腿退回「守卫在手时析构」的形态（`if let Some(..) = lock…remove(..)` 头位、
    ///   或 `drop(mine)` 收回块内）⇒ 该腿的 `expect` 或先后 `assert` 红，且消息点名是哪一具函数。
    #[test]
    fn row_teardown_happens_after_the_table_lock_is_released() {
        let src = include_str!("events.rs");

        // 腿 1：顶替——显式 `drop(table);` 必须先于旧行的落动作。
        let body = text_fn_body(
            src,
            "pub fn subscribe(&self, session_token: &str)",
            "subscribe",
        );
        let handed = body
            .find("let replaced = table.insert(")
            .expect("subscribe 顶替腿必须先把旧行取出表");
        let released = body
            .find("        drop(table);")
            .expect("subscribe 的表锁必须有显式释放点");
        let closed = body
            .find("            replaced.slot.closed.store")
            .expect("subscribe 顶替腿必须置旧行的 closed");
        assert!(
            handed < released && released < closed,
            "subscribe：旧行只能在锁区之外落——取出 → drop(table) → 置 closed"
        );

        // 腿 2：撤单行——守卫只能是那条 `let` 语句的临时量，故以语句末分号为释放点。
        let body = text_fn_body(
            src,
            "pub fn close_session(&self, session_token: &str)",
            "close_session",
        );
        let released = body
            .find("lock_unpoisoned(&self.shared.table).remove(session_token);")
            .expect("close_session 的摘行必须是语句级临时量，✗ 不得写进 if let 头位");
        let closed = body
            .find("sub.slot.closed.store")
            .expect("close_session 必须置被摘行的 closed");
        assert!(
            released < closed,
            "close_session：置 closed 必须晚于守卫所在语句的语句末"
        );

        // 腿 3：流析构——守卫绑在内层块里，摘下来的行在块末之外落。
        let body = text_fn_body(
            src,
            "fn detach(&self, session_token: &str, slot: &Arc<Slot>)",
            "detach",
        );
        let acquired = body
            .find("let mut table = lock_unpoisoned(")
            .expect("detach 的守卫必须绑在内层块里");
        let released = body
            .find("        };")
            .expect("detach 的内层块必须收口，守卫随块末出临界区");
        let dropped = body
            .find("drop(mine);")
            .expect("detach 必须在块外落那一行，✗ 不得让摘下来的行随守卫析构");
        assert!(
            acquired < released && released < dropped,
            "detach：摘下来的行只能在守卫出块之后析构"
        );
    }

    /// 判据：总额度满时**新会话被拒**、同会话重连仍被接受；拒掉的订阅不得在表里留半行。
    /// 依据：§5 的「每会话 1 条」与「总计 16 条」是两档，前者靠顶掉、后者靠拒；
    ///   ✗ 不得靠挤掉别人的连接腾名额（会话存在性归认证层，本层无裁决权）。
    /// 可证伪：把 `subscribe` 的额度判定删掉或移到 `insert` 之后 ⇒ 前两断言即红。
    #[test]
    fn total_cap_rejects_new_subscription() {
        let bus = EventBus::new(1);
        for i in 0..Limits::MAX_SSE_TOTAL {
            let kept = bus.subscribe(&format!("t{i}")).expect("额度内必须接受");
            assert!(!kept.is_closed());
        }
        assert_eq!(bus.subscriber_count(), Limits::MAX_SSE_TOTAL);
        let again = bus
            .subscribe("t0")
            .expect("满额时的同会话重连必须被接受（顶掉自己那一行）");
        assert_eq!(bus.subscriber_count(), Limits::MAX_SSE_TOTAL);
        assert!(bus.subscribe("latecomer").is_err(), "超总额度必须拒");
        assert_eq!(
            bus.subscriber_count(),
            Limits::MAX_SSE_TOTAL,
            "被拒的订阅不得在表里留行"
        );
        let _ = again;
    }

    /// 判据：满额与关停两档拒绝**必须由变体区分**（架构纪律 11），✗ 不得折成同一档。
    /// 可证伪：把关停支的 `SubReject::Closed` 改成 `Full` ⇒ 第二条转红；把满额支改成
    ///   `Closed` ⇒ 第一条转红（两条各钉一档，任一折档都只可能同时满足一条）。
    #[test]
    fn subscribe_rejects_are_typed() {
        let bus = EventBus::new(7);
        for i in 0..Limits::MAX_SSE_TOTAL {
            let kept = bus.subscribe(&format!("t{i}")).expect("额度内必须接受");
            assert!(!kept.is_closed());
        }
        assert_eq!(
            bus.subscribe("latecomer").err(),
            Some(SubReject::Full),
            "超总额度必须是 Full 一档"
        );
        let closed = EventBus::new(8);
        closed.shutdown();
        assert_eq!(
            closed.subscribe("t0").err(),
            Some(SubReject::Closed),
            "已关停的总线必须是 Closed 一档，不得与满额同形"
        );
    }

    /// 判据：队列溢出置 `resync_needed`，✗ 不得静默丢事件（前端只能靠序列号缺口触发重拉，
    /// 而缺口必须在溢出时**仍然**可见——丢掉序列号就等于「看不出丢了」）。
    #[test]
    fn overflow_marks_resync_and_keeps_sequence_monotonic() {
        let bus = EventBus::new(1);
        let sub = bus.subscribe("t").unwrap();
        for i in 0..(Limits::EVENT_QUEUE + 10) {
            bus.publish("volume-changed", serde_json::json!({"i": i}));
        }
        assert!(sub.take_resync_flag(), "溢出后必须请求重同步");
        let mut last = 0;
        while let Some(ev) = sub.try_next() {
            assert!(ev.sequence > last);
            last = ev.sequence;
        }
        assert!(last >= Limits::EVENT_QUEUE as u64, "序列号不得回绕或复用");
    }

    /// 判据：`discard_event` 是「投不出去」的唯一落点——必须既消耗序号（留洞）又向全体请求
    ///   重同步，且重同步标志一次只出一帧。
    /// 依据：丢弃之后队里排的是「业务事件 → 唤醒帧 → 业务事件」三枚，空洞按**业务事件之间**算
    ///   （唤醒帧占掉的就是被丢弃那一条的号，`RESYNC_EVENT` 的「序号取当前分配点」）。
    /// 可证伪：把 `discard_event` 的 `fetch_add` 删掉 ⇒ 空洞断言红（号没被消耗，前后只差 1）；
    ///   删掉置标志那一步 ⇒ `take_resync_flag` 两条红；删掉投唤醒帧那一步 ⇒ 「中间那枚必须是
    ///   重同步帧」红。
    #[test]
    fn discard_event_leaves_a_sequence_hole_and_asks_resync() {
        let bus = EventBus::new(1);
        let sub = bus.subscribe("t").unwrap();
        bus.publish("devices-changed", serde_json::json!({"slot": 1}));
        bus.discard_event();
        bus.publish("devices-changed", serde_json::json!({"slot": 2}));
        let first = sub.try_next().expect("第一条必须入队");
        let resync = sub.try_next().expect("丢弃必须投一枚唤醒帧");
        assert_eq!(resync.name, RESYNC_EVENT, "丢弃投出的必须是重同步帧");
        assert!(resync.payload.is_null(), "重同步帧不带新数据");
        let last = sub.try_next().expect("第三条必须入队");
        assert_eq!(
            last.sequence - first.sequence,
            2,
            "被丢掉的那一条必须留下可见的序号空洞"
        );
        assert!(sub.take_resync_flag(), "丢弃必须请求客户端重拉");
        assert!(!sub.take_resync_flag(), "重同步标志读一次清一次");
    }

    /// 判据：`discard_event` 必须**叫醒**挂在空队列上的流，而不是只留一枚标志——空闲流正
    ///   `Pending` 在 `poll_recv` 上，`resync` 标志不是唤醒源，只置位就要等下一条真事件或
    ///   `Limits::SSE_KEEPALIVE_MS` 那个心跳（15 秒）才有人去读它，那段时间远端对着的是一份
    ///   已经作废的快照。
    /// 依据：判据取「丢弃 → 唤醒计数非零 → 同一轮 poll 出帧」这条链，不是「下一轮手工 poll
    ///   看得见标志」——后者用 `Waker::noop` 在未修复的码上照样绿（标志一直在，只是没人被叫
    ///   起来读），故唤醒信号必须由 `Wake` 记账 waker 接住。
    /// 位置：唤醒源只许是 `discard_event` 里那枚 `try_send`（既有帧形态），✗ 不得为这条判据
    ///   再引入第二枚原语（`Notify` / condvar 一类）。
    /// 可证伪：撤掉 `try_send` 只留置标志 ⇒ 唤醒计数为 0 转红；把 `poll_next` 重同步分支投出的
    ///   事件名换掉 ⇒ 最后一条断言转红（该分支投的是带外控制帧，队列里那枚的名字由
    ///   `discard_event_leaves_a_sequence_hole_and_asks_resync` 钉）。
    #[test]
    fn discard_wakes_an_idle_stream() {
        let clock = TickClock::at(1_000);
        let (auth, token) = live_session(&clock);
        let bus = EventBus::new(1);
        let sub = bus.subscribe(&token).unwrap();
        let mut stream = Box::pin(sub.into_stream(auth));
        let wakes = Arc::new(WakeCount::default());
        let waker = Waker::from(wakes.clone());
        let hello = poll_with(stream.as_mut(), &waker);
        assert!(
            matches!(hello, Poll::Ready(Some(ref f)) if frame_carries(f, HELLO_EVENT)),
            "首帧应是 hello"
        );
        assert!(
            poll_with(stream.as_mut(), &waker).is_pending(),
            "无事件的空闲流必须挂起——这正是本缺陷的前提"
        );
        assert_eq!(
            wakes.0.load(Ordering::Acquire),
            0,
            "挂起阶段不该有唤醒，否则后面的计数不能归因于丢弃"
        );
        bus.discard_event();
        assert_ne!(
            wakes.0.load(Ordering::Acquire),
            0,
            "丢弃必须当场叫醒空闲流，✗ 不得让它等到下一条真事件或一个心跳"
        );
        let second = poll_with(stream.as_mut(), &waker);
        assert!(
            matches!(second, Poll::Ready(Some(ref f)) if frame_carries(f, RESYNC_EVENT)),
            "叫醒之后出来的必须是「请重拉」那一帧"
        );
    }

    /// 判据：`config-changed` 的转发必须过**正向字段清单**——这里刻意灌入「整份 Config 当 payload」
    /// 的来路（真实 emit 就是这个形状），断言出去的事件只剩 RemoteConfig 的键。
    /// 可证伪：把 `from_value::<RemoteConfig>` 换成原样转发 ⇒ 第二条断言立刻转红。
    #[test]
    fn published_config_is_filtered_by_the_allowlist() {
        let bus = EventBus::new(1);
        let sub = bus.subscribe("t").unwrap();
        let mut cfg = crate::config::Config {
            lan_control_enabled: true,
            ..Default::default()
        };
        cfg.shutdown_volume_devices.insert("k".into(), 0.2);
        bus.publish_config_filtered(serde_json::to_value(&cfg).unwrap());
        let ev = sub.try_next().expect("应有事件");
        let obj = ev.payload.as_object().unwrap();
        assert!(!obj.contains_key("lan_control_enabled"));
        assert!(!obj.contains_key("shutdown_volume_devices"));
        assert!(!obj.contains_key("log_level"));
        assert!(obj.contains_key("mute_lock"));
        assert!(obj.contains_key("theme_mode"));
    }

    /// 判据：投影失败（清单字段形状不符）一律「不发 + 留洞」，✗ 不得退化成原样转发。
    /// 依据：`RemoteConfig` 忽略未知键但不忽略类型不符的已声明键 ⇒ 灌一个坏 `theme_mode`
    ///   就能把反序列化逼到 `Err` 支（真实来路是配置结构变更后的旧载荷）。
    /// 可证伪：把 `publish_config_filtered` 的 `Err` 支改成 `publish(CONFIG_EVENT, payload)`
    ///   ⇒ 「队里只有重同步帧」那两条红（原始载荷的键会照样外泄）。
    #[test]
    fn unprojectable_config_payload_is_not_forwarded() {
        let bus = EventBus::new(1);
        let sub = bus.subscribe("t").unwrap();
        bus.publish_config_filtered(serde_json::json!({"theme_mode": 5, "mute_lock": "yes"}));
        let only = sub
            .try_next()
            .expect("丢弃必须投一枚唤醒帧（判据见 `discard_wakes_an_idle_stream`）");
        assert_eq!(only.name, RESYNC_EVENT, "投影失败只许发出重同步帧");
        assert!(
            only.payload.is_null() && sub.try_next().is_none(),
            "未过滤载荷一个键都不许外泄，唤醒帧之外不得再有事件"
        );
        assert!(
            sub.take_resync_flag(),
            "投影失败按「投不出去」处理：必须请求重拉"
        );
        assert_eq!(bus.subscriber_count(), 1, "失败路径不得摘掉订阅行");
    }

    /// 判据：撤销只关该会话（§7 的退出语义），留下的会话照常收事件且名额即刻归还。
    /// 可证伪：`close_session` 改成 `shutdown` ⇒ 「不得牵连其它会话」红；只置标志不摘行
    ///   ⇒ 名额断言红。
    #[test]
    fn close_session_only_closes_that_session() {
        let bus = EventBus::new(1);
        let keep = bus.subscribe("keep").unwrap();
        let gone = bus.subscribe("gone").unwrap();
        bus.close_session("gone");
        assert!(gone.is_closed(), "被撤销的订阅必须收到结束信号");
        assert!(!keep.is_closed(), "撤销不得牵连其它会话");
        assert_eq!(bus.subscriber_count(), 1, "撤销必须腾出名额");
        bus.publish("locale-changed", serde_json::json!({"lang": "zh"}));
        assert!(keep.try_next().is_some(), "留下的会话照常收事件");
        assert!(gone.try_next().is_none(), "已撤销的订阅不再取件");
    }

    /// 判据：`shutdown` 后 publish 不投递、订阅流结束；跨代事件在 `EventEnvelope` 层可被前端判弃。
    #[test]
    fn shutdown_stops_delivery() {
        let bus = EventBus::new(3);
        let sub = bus.subscribe("t").unwrap();
        bus.shutdown();
        bus.publish("devices-changed", serde_json::json!(null));
        assert!(sub.try_next().is_none());
        assert!(sub.is_closed(), "关停必须让每条在飞的流在下一次 poll 结束");
        assert_eq!(bus.subscriber_count(), 0, "关停必须清空名额");
        assert!(
            bus.subscribe("late").is_err(),
            "关停后的总线不得再接受新订阅（代际已死）"
        );
    }

    /// 判据：每条封套带上建总线时定死的代际号——前端据此丢弃跨代事件（§9）。
    /// 可证伪：把 `generation` 改成发布时现取某个全局值 ⇒ 两条断言同批红。
    #[test]
    fn envelopes_carry_the_bus_generation() {
        let bus = EventBus::new(42);
        let sub = bus.subscribe("t").unwrap();
        bus.publish("devices-changed", serde_json::json!([]));
        let ev = sub.try_next().expect("应有事件");
        assert_eq!(ev.generation, 42);
        let other = EventBus::new(43);
        let other_sub = other.subscribe("t").unwrap();
        other.publish("devices-changed", serde_json::json!([]));
        assert_eq!(other_sub.try_next().expect("应有事件").generation, 43);
    }

    /// 判据：新连接**先订阅队列、再发 hello**（§9 的次序）——转换前入队的事件仍能在 hello
    ///   之后取到，hello 携带的是订阅那一刻的序号基线。
    /// 可证伪：把 hello 改成由 `publish` 侧投递（进通道）⇒ 「首帧是 hello」红
    ///   （通道里数据帧排在更前）。
    #[test]
    fn hello_frame_precedes_queued_data() {
        let clock = TickClock::at(1_000);
        let (auth, token) = live_session(&clock);
        let bus = EventBus::new(9);
        let sub = bus.subscribe(&token).unwrap();
        bus.publish("volume-changed", serde_json::json!({"target": 1}));
        let mut stream = Box::pin(sub.into_stream(auth));
        let Poll::Ready(Some(first)) = poll_frame(stream.as_mut()) else {
            panic!("首帧必须是 hello");
        };
        assert!(frame_carries(&first, HELLO_EVENT));
        assert!(
            !frame_carries(&first, "volume-changed"),
            "订阅与 hello 之间发生的事件必须排在 hello 之后"
        );
        let Poll::Ready(Some(second)) = poll_frame(stream.as_mut()) else {
            panic!("次帧应是排队中的数据");
        };
        assert!(frame_carries(&second, "volume-changed"));
        assert!(poll_frame(stream.as_mut()).is_pending(), "队列排空后应挂起");
    }

    /// 判据：撤销会话后本流必须结束——红点只可能来自「每轮 poll 复核会话」这条腿
    ///   （撤销只动认证层的会话表，完全不碰总线）。
    /// 可证伪：删掉 `poll_next` 里的 `!self.session_live()` 一档 ⇒ 流会一直挂在 Pending 上，
    ///   `Ready(None)` 断言红；把复核挪到握手（只判一次）⇒ 同一档红。
    #[test]
    fn stream_ends_when_session_revoked() {
        let clock = TickClock::at(1_000);
        let (auth, token) = live_session(&clock);
        let bus = EventBus::new(1);
        let sub = bus.subscribe(&token).unwrap();
        let mut stream = Box::pin(sub.into_stream(auth.clone()));
        assert!(
            matches!(poll_frame(stream.as_mut()), Poll::Ready(Some(_))),
            "首帧应是 hello"
        );
        assert!(
            poll_frame(stream.as_mut()).is_pending(),
            "会话还活着时不得提前结束"
        );
        lock_unpoisoned(&auth).revoke(&token);
        assert!(
            matches!(poll_frame(stream.as_mut()), Poll::Ready(None)),
            "撤销后下一轮 poll 必须结束本流"
        );
        drop(stream);
        assert_eq!(bus.subscriber_count(), 0, "流结束必须归还名额");
    }

    /// 判据：期限越线同样必须断流（§9「会话期限必须在长连接存活期间复核，不能只在握手校验」）。
    /// 依据：`AuthLimits::test_default()` 的 TTL = 60 秒，假时钟一步越线。
    /// 可证伪：`session_live` 改成只在建流时判一次（缓存成字段）⇒ 本断言红。
    #[test]
    fn stream_ends_when_session_expires() {
        let clock = TickClock::at(1_000);
        let (auth, token) = live_session(&clock);
        let bus = EventBus::new(1);
        let sub = bus.subscribe(&token).unwrap();
        let mut stream = Box::pin(sub.into_stream(auth));
        assert!(matches!(poll_frame(stream.as_mut()), Poll::Ready(Some(_))));
        assert!(poll_frame(stream.as_mut()).is_pending());
        let ttl = AuthLimits::test_default().session_ttl_ms;
        clock.advance_to(1_000 + ttl);
        assert!(
            matches!(poll_frame(stream.as_mut()), Poll::Ready(None)),
            "到期会话的流必须结束"
        );
    }

    /// 判据：超过 §5 每条上限的事件**不发出去**，换成一条 resync 帧；✗ 不得截断发送。
    /// 依据：截断的 JSON 前端解析失败，比「知道要重拉」更糟。
    /// 可证伪：把 `encode` 的超限分支改成 `Some(...)`（照发）⇒ 「次帧必须是 resync」红。
    #[test]
    fn oversize_event_turns_into_resync_frame() {
        let clock = TickClock::at(1_000);
        let (auth, token) = live_session(&clock);
        let bus = EventBus::new(1);
        let sub = bus.subscribe(&token).unwrap();
        let blob = "x".repeat(Limits::MAX_EVENT_BYTES);
        bus.publish("devices-changed", serde_json::json!({"blob": blob}));
        let mut stream = Box::pin(sub.into_stream(auth));
        let Poll::Ready(Some(first)) = poll_frame(stream.as_mut()) else {
            panic!("首帧应是 hello");
        };
        assert!(frame_carries(&first, HELLO_EVENT));
        let Poll::Ready(Some(second)) = poll_frame(stream.as_mut()) else {
            panic!("超限事件必须换成一条重同步帧");
        };
        assert!(frame_carries(&second, RESYNC_EVENT));
        assert!(
            !frame_carries(&second, "blob"),
            "超限载荷的一个字节都不得下发"
        );
        assert!(
            poll_frame(stream.as_mut()).is_pending(),
            "重同步帧一次只出一帧，不得重复刷屏"
        );
    }

    /// 判据：流析构只摘自己那一行——同会话重连后，旧流析构✗ 不得把刚接上的新行删掉。
    /// 可证伪：把 `detach` 的指针比对删掉（无条件按 token 删）⇒ 「名额应为 1」红，
    ///   且新流再也收不到事件。
    #[test]
    fn drop_stream_frees_slot_without_evicting_replacement() {
        let clock = TickClock::at(1_000);
        let (auth, token) = live_session(&clock);
        let bus = EventBus::new(1);
        let first = bus.subscribe(&token).unwrap().into_stream(auth.clone());
        let second = bus.subscribe(&token).unwrap();
        drop(first);
        assert_eq!(bus.subscriber_count(), 1, "旧流析构不得摘掉顶替上来的新行");
        bus.publish("locale-changed", serde_json::json!({"lang": "en"}));
        assert!(second.try_next().is_some(), "新流必须照常收事件");
        // 无人顶替时，析构就是摘行（名额归还）。
        let alone = bus.subscribe(&token).unwrap().into_stream(auth);
        drop(alone);
        assert_eq!(bus.subscriber_count(), 0, "没有替身时析构必须摘行");
    }

    /// 判据：监听按「当前 bus」路由（§9）——换代后事件只落到新 bus，摘槽后一律弃投。
    /// 可证伪：把 `EventBusSlot::install` 改成只在空槽时写入 ⇒ 换代那条红；
    ///   `clear` 不落空 ⇒ 末条红。
    #[test]
    fn event_bus_slot_routes_only_to_the_current_bus() {
        let slot = Arc::new(EventBusSlot::new());
        // 空槽时 `with` 必须静默落空（服务未起 ⇒ 事件无处可投，✗ 不得 panic）。
        slot.with(|bus| bus.publish("locale-changed", serde_json::json!({"lang": "zh"})));
        let old = Arc::new(EventBus::new(1));
        slot.install(old.clone());
        let old_sub = old.subscribe("t").unwrap();
        slot.with(|bus| bus.publish("locale-changed", serde_json::json!({"lang": "zh"})));
        assert!(
            old_sub.try_next().is_some(),
            "装进去的 bus 必须收到路由来的事件"
        );
        let fresh = Arc::new(EventBus::new(2));
        let fresh_sub = fresh.subscribe("t").unwrap();
        slot.install(fresh.clone());
        slot.with(|bus| bus.publish("locale-changed", serde_json::json!({"lang": "en"})));
        assert!(fresh_sub.try_next().is_some(), "换代后事件要落到新 bus");
        assert!(old_sub.try_next().is_none(), "旧 bus 不得再被写入");
        slot.clear();
        slot.with(|bus| bus.publish("locale-changed", serde_json::json!({"lang": "fr"})));
        assert!(fresh_sub.try_next().is_none(), "摘槽之后不得再有任何投递");
    }

    /// 剥掉注释（`//` 行注释与 `/* */` 块注释），给调用点钉死断言一个「只剩代码本体」的判定面。
    /// 依据：双引号串内的斜杠不算注释起点（串结束才回到判定态），仓内同款剥法见
    ///   `taskbar_widget.rs` 的 `strip_line_comments`，本函数只多一条块注释腿。
    ///   块注释按「首个 `*/`」整段丢弃、内部的换行保留——把两行粘成一行会造出源码里不存在的形态。
    /// ⚠ 只做文本级剥离、不解析语法树，也不处理嵌套块注释——被切的回调体里两样都没有。
    /// 位置：带块注释腿的剥法只在这一处；`pub(crate)` 是给跨模块的文本断言用例复用的，
    ///   ✗ 不得在别的测试模块再写一份。
    pub(crate) fn strip_comments(src: &str) -> String {
        let chars: Vec<char> = src.chars().collect();
        let mut out = String::with_capacity(src.len());
        let mut i = 0;
        while i < chars.len() {
            let c = chars[i];
            if c == '"' {
                out.push(c);
                i += 1;
                let mut escaped = false;
                while i < chars.len() {
                    let d = chars[i];
                    out.push(d);
                    i += 1;
                    if escaped {
                        escaped = false;
                    } else if d == '\\' {
                        escaped = true;
                    } else if d == '"' {
                        break;
                    }
                }
                continue;
            }
            if c == '/' && chars.get(i + 1) == Some(&'/') {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
                continue;
            }
            if c == '/' && chars.get(i + 1) == Some(&'*') {
                i += 2;
                while i < chars.len() {
                    if chars[i] == '*' && chars.get(i + 1) == Some(&'/') {
                        i += 2;
                        break;
                    }
                    if chars[i] == '\n' {
                        out.push('\n');
                    }
                    i += 1;
                }
                continue;
            }
            out.push(c);
            i += 1;
        }
        out
    }

    /// 判据：**调用点钉死**——监听回调体只做「查退出标志 + 载荷解析 + 按事件名选投递入口」。
    /// ✗ 不得回查 `CONFIG`：回调跑在 `emit` 的调用线程上，那枚锁不可重入 ⇒ 同线程自死锁。
    /// ✗ 不得 await / sleep / 起任务 / 用一次性监听。
    /// ✗ 不得落日志：日志入口会写文件，而 emit 的调用线程多数是本机主线程（纪律 6）。
    /// ✗ 配置事件不得绕过投影入口。
    /// 依据：`install_listeners` 需要真 `AppHandle`，本机无法在单测里构造 ⇒ 只能钉调用点文本
    ///   （仓内同手法见 `window_material.rs` 的 SWCA 调用点用例）；切片刻意从函数签名起、到该函数
    ///   自己的闭括号止——函数文档注释（提到 `config::with_config` 等词）与日后插在它与测试模块
    ///   之间的其它函数都不参与判定。
    /// ✓ 判定面前必须剥注释：必做串与禁词都是 `contains`，注释里的字面量与代码里的同形——
    ///   不剥就是把「写了这句话」当成「做了这件事」，两半都会自欺（必做串能被注释凑齐，
    ///   禁词也会被注释误伤）。
    /// 可证伪（注入实测）：在回调里加一句 `crate::config::with_config(...)`（原注入点）或
    ///   `crate::process::append_log(...)`（日志档）⇒ 本条转红；把 `if is_exiting()` 那行
    ///   注释掉、只在注释里留这串字面 ⇒ 剥注释前本条误绿、剥后转红；往回调体塞一段含禁词的
    ///   块注释 ⇒ 剥注释前本条误红、剥后不红。
    #[test]
    fn listener_callback_body_stays_bounded() {
        let src = include_str!("events.rs");
        let fn_start = src
            .find("pub fn install_listeners")
            .expect("监听安装入口必须还在");
        // ✓ 终点是本函数自己的收尾 `}`（顶层项的闭括号独占行首）：以「测试模块边界」收口会把
        //   日后插在两者之间的函数一并卷进判定。
        let fn_end = src[fn_start..]
            .find("\n}")
            .map(|i| fn_start + i + 2)
            .expect("监听安装入口必须有闭合括号");
        let body = strip_comments(&src[fn_start..fn_end]);
        assert!(body.contains("if is_exiting()"), "回调必须先查退出标志");
        assert!(
            body.contains("app.listen("),
            "转发是长期职责，必须用 `app.listen`"
        );
        assert!(
            body.contains("bus.publish_config_filtered(payload)"),
            "配置事件必须走投影入口"
        );
        for banned in [
            "with_config",
            "crate::config::",
            ".await",
            "sleep(",
            "spawn",
            "listen_once",
            "emit(",
            "append_log",
            "append_verbose_log",
            "standard_log",
            "verbose_log",
        ] {
            assert!(
                !body.contains(banned),
                "回调体出现 {banned}：它会在 emit 线程上做重活或回查 CONFIG"
            );
        }
    }

    /// 判据：传输层与后端协议形状逐字对账——封套四键、两枚控制帧名、命令体键、协议版本常量、
    ///   状态条三枚宿主节点 id，任一侧改名都必须在这里转红（键名对账此前只靠人工 grep，
    ///   没有机械防线）。
    /// 依据：前端形态取自 `lan-transport.js`（封套按 `env.` 前缀取用、命令体按
    ///   `json.data` / `json.ok` / `error.message` 取用、版本常量 `const EXPECTED_PROTOCOL = N`）
    ///   与 `popup-lan.js` / `popup.html`（getElementById 取的三枚 id 必须是 HTML 里的 id 属性）。
    ///   封套与命令体的键集合必须来自 `serde_json::to_value` 的**序列化结果**，✗ 不得改成
    ///   手写键清单——手写清单对「Rust 字段改名」完全失明，这条用例就没有存在理由了。
    /// 可证伪：给 `EventEnvelope::sequence` 加 `#[serde(rename = "seq")]` ⇒ 第一组红；
    ///   前端 `env.sequence` 写成 `env.seq` ⇒ 第一组红；`EXPECTED_PROTOCOL` 改成别的值 ⇒
    ///   第四组红；popup.html 的宿主 id 改名 ⇒ 第五组红；只改注释 ⇒ 全绿。
    #[test]
    fn transport_layer_matches_the_backend_protocol_shape() {
        use crate::lan_control::assets::{LAN_TRANSPORT_JS, POPUP_HTML, POPUP_LAN_JS};
        use crate::lan_control::model::{CommandResponse, LanError, REMOTE_PROTOCOL_VERSION};
        use std::collections::BTreeSet;

        // 组 1：封套四键——序列化结果为准，前端取用形态逐字核对。
        let envelope = serde_json::to_value(EventEnvelope {
            generation: 7,
            sequence: 42,
            name: HELLO_EVENT,
            payload: serde_json::Value::Null,
        })
        .expect("封套必须可序列化");
        let keys: BTreeSet<&str> = envelope
            .as_object()
            .expect("封套序列化结果必须是对象")
            .keys()
            .map(String::as_str)
            .collect();
        let expected: BTreeSet<&str> = ["generation", "name", "payload", "sequence"]
            .into_iter()
            .collect();
        assert_eq!(keys, expected, "封套键集合已与协议 §9 的四键形状漂移");
        for shape in ["env.name", "env.payload", "env.sequence", "env.generation"] {
            assert!(
                LAN_TRANSPORT_JS.contains(shape),
                "前端取封套键的形态缺 {shape}（见 onFrame）"
            );
        }

        // 组 2：两枚控制帧名——常量插值出带引号的字面量，✗ 不得写死 "hello"。
        for frame in [format!("\"{HELLO_EVENT}\""), format!("\"{RESYNC_EVENT}\"")] {
            assert!(
                LAN_TRANSPORT_JS.contains(&frame),
                "前端控制帧字面量缺 {frame}（见文件顶部两枚常量）"
            );
        }

        // 组 3：命令体键——`skip_serializing_if` 的「缺席不是 null」档必须落在键集合上。
        let ok_body = serde_json::to_value(CommandResponse::succeeded(
            "r1".into(),
            serde_json::Value::Null,
        ))
        .expect("成功应答必须可序列化");
        let ok_keys: BTreeSet<&str> = ok_body
            .as_object()
            .expect("成功应答序列化结果必须是对象")
            .keys()
            .map(String::as_str)
            .collect();
        let allowed: BTreeSet<&str> = ["request_id", "ok", "data"].into_iter().collect();
        assert!(
            ok_keys.is_subset(&allowed) && ok_keys.contains("data"),
            "成功应答键集合 {ok_keys:?}：必须含 data 且不得越出 request_id/ok/data 三键"
        );
        let fail_body = serde_json::to_value(CommandResponse::failed(
            "r1".into(),
            LanError::new("target-gone"),
        ))
        .expect("失败应答必须可序列化");
        let fail_keys: BTreeSet<&str> = fail_body
            .as_object()
            .expect("失败应答序列化结果必须是对象")
            .keys()
            .map(String::as_str)
            .collect();
        assert!(
            fail_keys.contains("error") && !fail_keys.contains("data"),
            "失败应答键集合 {fail_keys:?}：必须含 error 且 data 必须缺席"
        );
        for shape in ["json.data", "json.ok", "error.message"] {
            assert!(
                LAN_TRANSPORT_JS.contains(shape),
                "前端取命令体的形态缺 {shape}（见 postCommand）"
            );
        }

        // 组 4：协议版本双份常量——整行字面量对账，销掉「两份常量无机械防线」。
        assert!(
            LAN_TRANSPORT_JS.contains(&format!(
                "const EXPECTED_PROTOCOL = {REMOTE_PROTOCOL_VERSION};"
            )),
            "前端 EXPECTED_PROTOCOL 未随 model::REMOTE_PROTOCOL_VERSION 同步"
        );

        // 组 5（轻量）：局域网宿主节点（状态条 + 底部音乐控制条）——HTML 与脚本的「HTML ↔ JS」接缝。
        for id in ["lan-status-bar", "lan-status-text", "lan-reconnect"] {
            assert!(
                POPUP_LAN_JS.contains(&format!("getElementById(\"{id}\")")),
                "LAN 宿主脚本不再按 {id} 取宿主节点（见 popup-lan.js 宿主节点段）"
            );
            assert!(
                POPUP_HTML.contains(&format!("id=\"{id}\"")),
                "popup.html 的宿主节点 id {id} 已改名：状态条会静默失效"
            );
        }
        assert!(
            !POPUP_HTML.contains("lan-logout"),
            "顶部远程会话退出入口已撤下，popup.html 不得残留 lan-logout"
        );
        for id in [
            "lan-music-bar",
            "lan-music-cover-img",
            "lan-music-cover-placeholder",
            "lan-music-title",
            "lan-music-artist",
            "lan-music-prev",
            "lan-music-play",
            "lan-music-next",
        ] {
            assert!(
                crate::lan_control::assets::POPUP_MUSIC_JS
                    .contains(&format!("getElementById(\"{id}\")")),
                "LAN 音乐脚本不再按 {id} 取宿主节点（见 popup-music.js 宿主节点段）"
            );
            assert!(
                POPUP_HTML.contains(&format!("id=\"{id}\"")),
                "popup.html 的音乐宿主节点 id {id} 已改名：底部音乐条会静默失效"
            );
        }
        // ✓ 判据：会话切换已改为底栏滑动手势，✗ 不得再长出切换按钮或序号节点
        //   （窄屏 360–412 DIP 下三枚 44px 靶已占满操作区，加第四枚会挤成两行）。
        for gone in ["lan-music-switch", "lan-music-counter"] {
            assert!(
                !POPUP_HTML.contains(&format!("id=\"{gone}\"")),
                "popup.html 又出现了已撤下的音乐切换节点 {gone}"
            );
        }
    }

    /// 判据：`FORWARDED_EVENTS` 的每一枚事件名，都必须在**随局域网下发**的脚本里以带引号的
    ///   字面量出现，或显式列进本用例的「主机侧专用、页面不监听」名单——新增一枚不监听的事件
    ///   必须写进名单，✗ 不得靠注释交代。
    /// 依据：页面侧没有 `FORWARDED_EVENTS` 的枚举副本，监听名是各脚本各写的字符串字面量
    ///   （`common.js` 只做 `lan.lanOn(name, handler)` 的透传）⇒ 改名是两侧彼此独立的字面量，
    ///   Rust 全绿而手机静默收不到。扫描面取 `ASSETS` 表内 `.js` 那些行的正文：那张表就是
    ///   「手机拿得到的脚本」的唯一口径，`settings*.js` 一类未登记的桌面页产物天然落在面外，
    ///   ✗ 不得手工再列一份脚本清单（桌面脚本的存在性给手机页兜底 = 假绿）。
    /// ✓ 判据落在「字面量出现」而不是「集合相等」：脚本里出现清单外的名字是合法的（别的页面
    ///   自己的监听、主机自用事件），只有「转发的名字没人听」才是缺陷。
    /// 可证伪：把 `FORWARDED_EVENTS` 里任一枚（如 `"devices-changed"`）改一个字母 ⇒ 仅本条转红
    ///   （`forwarded_list_is_the_protocol_set` 的同项同序那条会同时红，注入实测按用例名单独跑）。
    #[test]
    fn forwarded_event_names_appear_as_literals_in_the_delivered_scripts() {
        /// 主机侧专用、页面不监听的事件名：唯一口径在此，新增不监听的事件必须写进来。
        const HOST_ONLY_EVENTS: &[&str] = &[];
        let scripts: Vec<(&str, &str)> = crate::lan_control::assets::ASSETS
            .iter()
            .filter(|(path, ..)| path.ends_with(".js"))
            .map(|(path, _, body)| (*path, *body))
            .collect();
        assert!(
            !scripts.is_empty(),
            "一支 LAN 下发的脚本都没扫到 ⇒ 循环空转，本条恒绿"
        );
        assert!(
            !FORWARDED_EVENTS.is_empty(),
            "转发清单为空 ⇒ 循环空转，本条恒绿"
        );
        for name in FORWARDED_EVENTS {
            if HOST_ONLY_EVENTS.contains(name) {
                continue;
            }
            let quoted = format!("\"{name}\"");
            let hit = scripts.iter().find(|(_, body)| body.contains(&quoted));
            assert!(
                hit.is_some(),
                "事件 {name} 在局域网下发的任何脚本里都没有字面量：要么页面不再监听它，\
                 要么它该进本用例的 HOST_ONLY_EVENTS 名单"
            );
        }
    }
}
