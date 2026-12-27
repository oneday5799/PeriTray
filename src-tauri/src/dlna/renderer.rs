//! AVT/RC 动作面与投播状态机：`LastChange` 与设置页状态卡取值的唯一写点。
//!
//! 依赖：`model`（契约与限额）/ `mpv`（渲染腿）/ `scpd`（CM 的 sink 档清单口径）/
//!   `process`（日志）/ `regex`（DIDL 抠标题）
//! 提供：`Renderer`（底座冻结的方法面）/ `Reject`（拒因 → UPnP 故障码的唯一出码点）
//!
//! ✓ 本模块是投播播放状态的唯一写者：动作分发、事件推送、界面载荷一律只读
//!   `state_var` / `snapshot` / `seq`，
//! ✗ 不得在别处再存一份传输状态副本（两处必改一半）。
//! ✗ 持锁区只做纯内存操作（架构纪律 1）：mpv 的每一次 await 与每一条日志都在锁外发起，
//!   结果回灌进第二次锁。
//! ✓ 每一次 await 之后与本轮装载绑定的写（故障位 / 卸载 / 窗口收口）必须带本轮代际号过
//!   `Renderer::writeback` 门。
//! ✓ 代际已变一律弃弹并留一条详细级日志——「等 IPC 期间已被顶掉」的迟到回灌不得改状态机。

use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use crate::dlna::model::{limits, MpvEvent, ServiceKind, TransportSnapshot};
use crate::dlna::mpv::MpvClient;
use crate::dlna::scpd;

// ── 传输状态与状态变量取值 ──────────────────────────────

/// `TransportState` 五档原词。✓ 必须是大写原词，✗ 不得本地化（控制点按字符串比对档位）。
pub(crate) const STATE_PLAYING: &str = "PLAYING";
const STATE_PAUSED: &str = "PAUSED_PLAYBACK";
const STATE_STOPPED: &str = "STOPPED";
pub(crate) const STATE_TRANSITIONING: &str = "TRANSITIONING";
const STATE_NO_MEDIA: &str = "NO_MEDIA_PRESENT";

/// `TransportStatus` 两档。✗ 失败档不得写成 `ERROR`：服务模板的 `allowedValueList`
///   只有 `OK` / `ERROR_OCCURRED`，越界取值会让控制点把整个状态变量判废。
///   依据：UPnP AVTransport:1 服务模板的 TransportStatus 定义。
const STATUS_OK: &str = "OK";
const STATUS_ERROR: &str = "ERROR_OCCURRED";

/// 外来标题的长度上限（字符）。依据：请求体上限 `limits::MAX_BODY` = 64KB ⇒ 标题最长可近
///   64KB，而 120 字符已是「曲名 — 艺术家」的现实上界，超出只会同时撑大设置页状态行与
///   每一条 `LastChange` 事件体。
/// 位置：截断只在本模块的 `clamp_title` 里做，✗ 调用点不得各截一次。
const MAX_TITLE_CHARS: usize = 120;

/// `Volume` 的取值上界（含）。
/// 依据：DLNA DMR 的 `Volume` 状态变量声明是 0–100 步长 1，模板侧 `MaxVolume` 答同一个数，
///   mpv `volume` 属性的默认上限也是 100——三层同源，越界值没有任何一层能如实表达。
/// 位置：越界判定只在 `set_volume`；`state_var` 的 `MaxVolume` 支读它；RC 模板
///   `allowedValueRange` 的 `<maximum>` 由 `volume_and_mute_stay_on_the_session_leg` 的
///   对账臂钉住，✗ 不得各写一份 100。
const MAX_VOLUME: u8 = 100;

// ── 故障出码 ────────────────────────────────────────────

/// 一次动作被拒的原因。
/// ✓ 调用点只许携带本枚举，✗ 不得再写裸码数字——码值与 `faultString` 的配对只有一处。
/// ⚠ 下面三条标了豁免的变体在 crate 内没有构造点：入参形态码由 `soap` 侧现出（那里才看得见
///   原始参数表），本枚举留的是状态机侧的同义档，两层码值的对账单测见
///   `soap::code_values_across_the_two_layers_stay_on_the_ledger`。
/// ✗ 豁免只许挂在单条变体上，不得盖到枚举或 `impl`（整块豁免会放行今后新增的死条目）。
#[derive(Clone, Copy)]
pub enum Reject {
    /// `InstanceID` 非 0：本实现只有一个传输实例。
    #[allow(dead_code)]
    BadInstance,
    /// RC 的 `Channel` 不是 `"Master"`。
    BadChannel,
    /// `SetVolume` 的取值越出 0–100（`u8` 装得下但本接收端不接受）。
    BadVolume,
    /// 投播 URI 越出接受面（非 http/https 方案，或主机指向本机）。
    BadUri,
    /// 当前状态下没有该动作的迁移路径（无媒体 / 已处故障态）。
    NoTransition,
    /// `Seek` 的单位不是 `REL_TIME`。
    #[allow(dead_code)]
    BadSeekMode,
    /// `Seek` 的目标值解析不出秒。
    #[allow(dead_code)]
    BadSeekTarget,
    /// 渲染腿不可用（进程未起 / 管道命令失败）。
    TransportGone,
}

impl Reject {
    /// 拒因 → UPnP 故障码 + `faultString`：**唯一出码点**。
    /// ✓ 码值照 UPnP 标准错误表（401/402/501 是服务层通用码，7xx 是 AVT/RCS 服务码：
    ///   701 状态不允许该迁移、708 参数与当前状态/通道冲突、711 定位模式不支持、
    ///   712 定位目标非法、501 动作失败）。
    ///   依据：UPnP AVTransport:1 与 RenderingControl:1 服务模板的 error 表。
    /// ✓ 7xx 各族在真机上的宽容度不同（部分控制点见 708 就放弃重试），出码后由真机抓包
    ///   复核并**只改本函数**；✗ 不得在分发侧另立一张码表。
    pub fn fault(self) -> (u16, &'static str) {
        match self {
            Reject::BadInstance => (708, "Invalid InstanceID"),
            Reject::BadChannel => (708, "Invalid Channel"),
            // ✓ 音量越界取 402：它与 `soap` 层的入参形态码同义（值装得下类型但越出取值域），
            //   两腿同码由 `soap` 测试区的两腿对照用例钉住。
            Reject::BadVolume => (402, "Invalid Args"),
            // ✓ URI 越面取 AVTransport:1 模板的 707「Invalid CurrentURI」：它是该动作错误表里
            //   唯一对应「这个源本身不可用」的一档，✗ 不得借 402/501 凑数——控制点按码分支，
            //   402 会被读成「参数写坏了」而继续重试同一条 URI。
            //   判据与依据在 `uri_allowed`；描述串由 `soap::code_desc` 同码派生（上线只用那份）。
            Reject::BadUri => (707, "Invalid CurrentURI"),
            Reject::NoTransition => (701, "Transition not available"),
            Reject::BadSeekMode => (711, "Seek mode not supported"),
            Reject::BadSeekTarget => (712, "Illegal seek target"),
            Reject::TransportGone => (501, "Action failed"),
        }
    }

    /// 故障码（动作分发只需要码，`faultString` 由分发侧按 `fault()` 取）。
    pub fn code(self) -> u16 {
        self.fault().0
    }
}

// ── 小工具 ──────────────────────────────────────────────

/// 中毒锁的统一入口：✓ 一律取内值继续——本状态机只有纯内存值，panic 后的脏值最坏是
///   报错一格进度，不值得让投播腿整体停摆；✗ 同一模块内不得再出现第二种 unwrap 语义
///   （架构纪律 8）。位置：解析入口只有 `lock_machine`，`Renderer::machine` 与兜底腿都走它。
fn lock_machine(machine: &Mutex<Machine>) -> MutexGuard<'_, Machine> {
    machine.lock().unwrap_or_else(|e| e.into_inner())
}

/// 唯一 seq 出口：脏位为真才 ++。✓ 无变化必须不 ++，否则事件推送侧每 tick 都发一份
///   内容相同的 `LastChange`（500ms 节拍下的局域网噪音）。
/// 位置：`Renderer::commit` 与兜底腿共用本函数，✗ 别处不得直接 `fetch_add`。
fn commit_seq(seq: &AtomicU64, machine: &mut Machine) {
    if std::mem::take(&mut machine.dirty) {
        seq.fetch_add(1, Ordering::AcqRel);
    }
}

/// 写回并回报「值是否真的变了」：脏位只在真改时置，`seq` 才有 diff 意义。
fn replace<T: PartialEq>(slot: &mut T, value: T) -> bool {
    if *slot == value {
        return false;
    }
    *slot = value;
    true
}

/// 秒 → `HH:MM:SS`（UPnP 时长形态）。
/// ✓ 只做无符号整秒换算，✗ 不做「超过 99 小时」一类的额外档位。
fn clock_text(total_secs: u64) -> String {
    let (h, m, s) = (total_secs / 3600, (total_secs % 3600) / 60, total_secs % 60);
    format!("{h:02}:{m:02}:{s:02}")
}

/// 标题截断。✓ 按**字符**截，✗ 按字节截会在 CJK 标题的多字节边界上 panic。
fn clamp_title(text: &str) -> String {
    if text.chars().count() <= MAX_TITLE_CHARS {
        return text.to_string();
    }
    text.chars().take(MAX_TITLE_CHARS).collect()
}

/// `dc:title` 抠取（大小写不敏感、允许带属性）。
/// ✓ 只做**抠取**，✗ 不整体解析 DIDL：控制点给的元数据格式五花八门，一次全树解析就得为
///   每一种畸形写法回错码，而标题只是显示字段。
/// 位置：正则常量与兜底链的唯一实现点在本模块，事件侧与界面侧都读 `Machine::title`。
fn title_regex() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        // ✓ 带出编译失败的原因（裸 `expect` 只留一句话）；与 `panic!` 同一行才算非 UI 文案，
        //   ✗ 不得把中文串挪到上一行的独立表达式里。
        regex::Regex::new(r"(?is)<dc:title[^>]*>(.*?)</dc:title>")
            .unwrap_or_else(|err| panic!("静态正则必须可编译: {err}"))
    })
}

/// XML 实体解码。✓ `&amp;` 必须**最后**换——先换它会把 `&amp;lt;` 二次解成 `<`。
/// ✓ 十进制/十六进制数字字符引用（`&#23665;` / `&#x5c71;`）走通用腿：网易云一类控制点把
///   非 ASCII 标题整段发成数字引用，只按具名实体表解会把字面 `&#23665;` 一路带上屏；
///   具体码位 ✗ 不得单列成表（`&#39;`/`&#34;` 一类由通用腿吸收，单列就是第二口径）。
/// 依据：非法码位（代理区 / 越界）经 `char::from_u32` 判败后**整段保留原文**，
///   ✗ 不得 panic 也不得丢字符——引用只是显示字段的一部分，坏引用不该毁掉整个标题。
fn decode_entities(text: &str) -> String {
    let out = text
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'");
    decode_numeric_refs(&out).replace("&amp;", "&")
}

/// 数字字符引用腿的匹配面：`&#DDD;`（≤7 位）与 `&#xHH;`（≤6 位）；超位数的串按原文保留
///   （不是合法码位引用，多半是歌曲编号一类的巧合文本）。
fn numeric_refs_regex() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(r"&#x([0-9a-fA-F]{1,6});|&#(0|[1-9]\d{0,6});")
            .unwrap_or_else(|err| panic!("静态正则必须可编译: {err}"))
    })
}

fn decode_numeric_refs(text: &str) -> String {
    numeric_refs_regex()
        .replace_all(text, |cap: &regex::Captures| {
            let code = match cap.get(1) {
                Some(hex) => u32::from_str_radix(hex.as_str(), 16).ok(),
                None => cap.get(2).and_then(|dec| dec.as_str().parse::<u32>().ok()),
            };
            match code.and_then(char::from_u32) {
                Some(ch) => ch.to_string(),
                None => cap
                    .get(0)
                    .map_or_else(String::new, |m| m.as_str().to_string()),
            }
        })
        .into_owned()
}

/// CDATA 包裹壳剥离（`<![CDATA[…]]>` → 内容）：酷狗一类控制点把歌名整段包进 CDATA，
///   实体解构碰不到包裹区，不剥就会把 `<![CDATA[…]]>` 字面印上显示面。
/// 判据：CDATA 内容按定义是**字面量**，剥壳后 ✗ 不再走实体解码；未命中包裹壳的回 `None`，
///   调用方回落实体腿。
fn unwrap_cdata(raw: &str) -> Option<&str> {
    raw.trim()
        .strip_prefix("<![CDATA[")?
        .strip_suffix("]]>")
        .map(str::trim)
}

/// 从 DIDL 串里抠出 `dc:title`（先按原样试，再按**双层转义**的形态试）。
/// 依据：`CurrentURIMetaData` 在 SOAP 里已被解过一层，仍有控制点把整段 DIDL 再转义一次，
///   只按一种形态抠就会白落到 URI 文件名；两种形态里 CDATA 壳都按原文出现，剥壳腿共用。
fn didl_title(meta: &str) -> Option<String> {
    for candidate in [meta.to_string(), decode_entities(meta)] {
        if let Some(hit) = title_regex().captures(&candidate).and_then(|cap| {
            let raw = cap.get(1)?.as_str();
            let title = match unwrap_cdata(raw) {
                Some(inner) => inner.trim().to_string(),
                None => decode_entities(raw).trim().to_string(),
            };
            (!title.is_empty()).then_some(title)
        }) {
            return Some(clamp_title(&hit));
        }
    }
    None
}

// ── 状态机 ──────────────────────────────────────────────

/// 状态机的全部可变面。
/// ✓ 只在 `lock_machine` 返回的守卫下读写，字段一律是纯内存值（架构纪律 1）；
///   任何一次写值都必须把 `dirty` 置上，否则事件推送侧看不见这次变更。
struct Machine {
    // ── 装载面（控制点给的既成事实）──
    /// 当前 `AVTransportURI`；空串 = 没有媒体（唯一判据，`loaded` 与它同义）。
    uri: String,
    /// 原样保存的 DIDL：`CurrentURIMetaData` / `CurrentTrackMetaData` 与状态行同源。
    meta: String,
    /// `loadfile` 已下发、尚未拿到起播证据的窗口位。
    transitioning: bool,
    /// 只收到 `SetAVTransportURI`、还没等到 `Play`（autoPlay 兜底腿的判据）。
    pending_play: bool,
    /// 本轮装载是否已由兜底腿代按过播放：幂等位，同一装载只代播一次。
    auto_played: bool,
    /// 装载代际：新装载 / 停止 / 清空都 ++，兜底腿唤醒后代际不符即弃。
    generation: u64,
    // ── 播放面（mpv 属性回灌是唯一口径）──
    idle: bool,
    paused: bool,
    /// 片尾标记：`Some("end-of-file")` / `Some("error")` / `None`（不在片尾）。
    eof: Option<String>,
    rel_time: u64,
    duration: u64,
    mpv_title: Option<String>,
    /// 故障位：置位期间 `TransportStatus` 报错误档，只有新的装载或停止能清。
    error: bool,
    // ── 会话音量（✗ 不是系统主音量）──
    volume: u8,
    mute: bool,
    // ── 界面 ──
    /// 来源控制点的 `ip:port`，由 HTTP 侧写入（本模块的冻结方法面不带对端地址）。
    source: Option<String>,
    dirty: bool,
}

impl Machine {
    fn new() -> Self {
        Self {
            uri: String::new(),
            meta: String::new(),
            transitioning: false,
            pending_play: false,
            auto_played: false,
            generation: 0,
            idle: true,
            paused: false,
            eof: None,
            rel_time: 0,
            duration: 0,
            mpv_title: None,
            error: false,
            volume: 100,
            mute: false,
            source: None,
            dirty: false,
        }
    }

    fn loaded(&self) -> bool {
        !self.uri.is_empty()
    }

    /// 状态映射的**唯一实现点**，判定顺序即语义优先级，✗ 不得在调用点各排一次。
    /// ✓ `TRANSITIONING` 必须排在最前：装载窗口内 mpv 的旧属性还挂在机器上，
    ///   按后面的档位判会把「换歌中」报成上一曲的状态。
    fn transport_state(&self) -> &'static str {
        if self.transitioning {
            return STATE_TRANSITIONING;
        }
        if self.eof.is_some() {
            // 播完（`--keep-open` 仍占着媒体）与起播失败都落 STOPPED，两者靠状态行
            // 报不出差别，差别在 `TransportStatus`。
            return STATE_STOPPED;
        }
        if self.idle && self.rel_time == 0 {
            // 已装载但未播（等 Play 的首帧、以及 Stop 之后）报 STOPPED 而不是
            // NO_MEDIA_PRESENT：在控制点看来媒体还挂着，回 NO_MEDIA_PRESENT 会让
            // 它的播放键直接失效。
            // ✓ `rel_time == 0` 是本支的成立条件之一：位置在推进本身就是「已起播」的
            //   现读证据——连续换曲时 `idle-active` 值不变即无事件，装载预置的 true
            //   可能滞留（蓝本对 idle 档同样要求位置为 0，判据见其 `transportStateFrom`）。
            return if self.loaded() {
                STATE_STOPPED
            } else {
                STATE_NO_MEDIA
            };
        }
        if self.paused {
            return STATE_PAUSED;
        }
        STATE_PLAYING
    }

    fn transport_status(&self) -> &'static str {
        if self.error {
            STATUS_ERROR
        } else {
            STATUS_OK
        }
    }

    /// 当前状态下可用的后续动作（`CurrentTransportActions`）。
    /// ✓ 只列本机真的接受的动作，✗ 列了不做=控制点点了没反应，比不列更难排查。
    ///   故障态连 Play 都不列——那一条腿会被 `play` 按故障位拒掉。
    fn actions(&self) -> &'static str {
        match self.transport_state() {
            STATE_PLAYING if self.error => "Stop,Seek",
            STATE_PLAYING => "Pause,Stop,Seek",
            STATE_PAUSED => "Play,Stop,Seek",
            STATE_STOPPED if self.error => "Stop",
            STATE_STOPPED | STATE_NO_MEDIA => "Play,Stop",
            _ => "Play,Pause,Stop,Seek",
        }
    }

    /// 标题回落链：DIDL `dc:title` → mpv `media-title` → URI 文件名 → 主机名。
    /// ✓ 空 URI 一律 `None`（没有曲目可显示，✗ 不得留上一曲的标题）；
    ///   ✓ 第二档只在控制点没给标题时插进来——投播 URL 常是纯数字路径的流地址，
    ///   直接落到文件名/主机名会让状态行毫无信息量。
    /// 位置：状态行与 `CurrentTrackMetaData` 同源于本结构，✗ 别处不得再拼一条链。
    fn title(&self) -> Option<String> {
        if !self.loaded() {
            return None;
        }
        if let Some(title) = didl_title(&self.meta) {
            return Some(title);
        }
        if let Some(title) = self
            .mpv_title
            .as_deref()
            .map(str::trim)
            .filter(|title| !title.is_empty())
        {
            return Some(clamp_title(title));
        }
        Some(uri_label(&self.uri))
    }

    /// 回灌一条 mpv 属性事件。✓ 只改内存值；返回值 = 本轮是否真改了值（脏位由它置）。
    /// ✓ 带「mpv 已接手当前装载」证据的事件一律结束 `TRANSITIONING`；音量/静音不算
    ///   （它们可以在装载前后到，与是否起播无关）。
    fn apply(&mut self, ev: &MpvEvent) -> bool {
        let mut changed = false;
        match ev {
            MpvEvent::Pause(v) => changed |= replace(&mut self.paused, *v),
            MpvEvent::Idle(v) => changed |= replace(&mut self.idle, *v),
            // ✓ 播放位置不置脏：Position 不在状态事件变量表里，每拍漂移若算进 seq 差，
            //   等于把每个订阅变成 tick 频率的全量 `LastChange` 广播源（控制点会把重复的
            //   RCS Volume 事件当成音量在变）。位置的消费面全部现读——GetPositionInfo、
            //   SOAP 出参兜底、播放中的位置事件（`events::take_position_jobs`），
            //   都不经过状态水位。
            MpvEvent::TimePos(t) => {
                replace(&mut self.rel_time, t.unwrap_or(0.0).max(0.0) as u64);
            }
            MpvEvent::Duration(d) => {
                changed |= replace(&mut self.duration, d.unwrap_or(0.0).max(0.0) as u64)
            }
            MpvEvent::Eof(reason) => {
                changed |= replace(&mut self.eof, reason.clone());
                if reason.as_deref() == Some("error") {
                    // 起播失败的进度必须是 0：留着一个假位置会让控制点显示「播放中但不动」。
                    changed |= replace(&mut self.rel_time, 0);
                    changed |= replace(&mut self.error, true);
                }
            }
            MpvEvent::Volume(v) => changed |= replace(&mut self.volume, *v),
            MpvEvent::Mute(v) => changed |= replace(&mut self.mute, *v),
            MpvEvent::MediaTitle(t) => changed |= replace(&mut self.mpv_title, t.clone()),
            MpvEvent::CommandError { .. } => changed |= replace(&mut self.error, true),
        }
        // 命令错误同样是「渲染腿已经回应」的证据，窗口不留到超时。
        if !matches!(ev, MpvEvent::Volume(_) | MpvEvent::Mute(_)) {
            changed |= replace(&mut self.transitioning, false);
        }
        if changed {
            self.dirty = true;
        }
        changed
    }

    /// 卸载当前曲目但不抹掉装载事实（`Stop` 与「空 URI 清空」的差别只在后者清 `uri`）。
    fn unload(&mut self) {
        self.transitioning = false;
        self.pending_play = false;
        self.auto_played = false;
        self.idle = true;
        self.paused = false;
        self.eof = None;
        self.rel_time = 0;
        self.duration = 0;
        self.mpv_title = None;
        self.error = false;
        self.generation += 1;
        self.dirty = true;
    }
}

/// 状态机持有者：内存机器 + 事件序号 + 渲染腿。
pub struct Renderer {
    machine: Arc<Mutex<Machine>>,
    seq: Arc<AtomicU64>,
    mpv: Arc<MpvClient>,
}

impl Renderer {
    /// 建状态机（初值 = 无媒体 + 满音量）。
    pub fn new(mpv: Arc<MpvClient>) -> Arc<Self> {
        Arc::new(Self {
            machine: Arc::new(Mutex::new(Machine::new())),
            seq: Arc::new(AtomicU64::new(0)),
            mpv,
        })
    }

    /// ✓ 唯一写入口：锁 → 改 → `commit`（脏则 ++seq）→ 放锁。
    /// ✗ 回调内不得 await / 落盘 / 调渲染腿（架构纪律 1）——渲染腿的调用一律走「先在本
    ///   函数里算出计划、锁外发命令、再回灌结果」的三段式。
    fn edit<R>(&self, f: impl FnOnce(&mut Machine) -> (R, bool)) -> R {
        let mut machine = self.machine();
        let (out, changed) = f(&mut machine);
        if changed {
            machine.dirty = true;
        }
        self.commit(&mut machine);
        out
    }

    /// 唯一 seq 出口（实现见 `commit_seq`，兜底腿与写入口共用同一个判据）。
    fn commit(&self, machine: &mut Machine) {
        commit_seq(&self.seq, machine);
    }

    fn machine(&self) -> MutexGuard<'_, Machine> {
        lock_machine(&self.machine)
    }

    /// `SetAVTransportURI`：装载并挂 autoPlay 兜底定时器；错误值 = UPnP 故障码。
    /// ✓ 空 URI 是「清空」而不是错误（stop + `NO_MEDIA_PRESENT`）；播放中再收同一动作 =
    ///   `loadfile replace` 顶掉当前曲目（无并发控制点仲裁，后到的赢）。
    /// ✓ 非空 URI 必须在改状态**之前**过 `uri_allowed`（判据与依据都在那里）：拒在 `edit`
    ///   之后会留下一台「TRANSITIONING + 永远装不上的 URI」，且下一次 `Play` 会把它推给渲染腿。
    pub async fn set_uri(&self, uri: &str, meta: &str) -> Result<(), u16> {
        let uri = uri.trim();
        let meta = meta.trim();
        if !uri.is_empty() && !uri_allowed(uri) {
            crate::standard_log!("[dlna] 投播 URI 越出接受面，拒 707: {}", uri_label(uri));
            return Err(Reject::BadUri.code());
        }
        // ① 锁内先落「装载中」：控制点紧接着读 `GetTransportInfo` 时必须看到 TRANSITIONING，
        //    而不是上一曲的 PLAYING。
        let (plan, generation) = self.edit(|m| {
            if uri.is_empty() {
                // 本来就是空媒体：连渲染腿都不必碰——对没有媒体的 mpv 发 stop 只会多一次
                // 假失败，并把故障位错置在什么都没发生的机器上。
                if !m.loaded() && !m.transitioning && m.source.is_none() && !m.error {
                    return ((Plan::Nothing, m.generation), false);
                }
                m.unload();
                m.uri.clear();
                m.meta.clear();
                m.source = None;
                ((Plan::Clear, m.generation), true)
            } else {
                m.generation += 1;
                m.uri = uri.to_string();
                m.meta = meta.to_string();
                m.mpv_title = None;
                m.transitioning = true;
                m.pending_play = true;
                m.auto_played = false;
                m.idle = true;
                // ✓ 暂停位不由装载动作推定，只由 `pause` 属性回灌决定：装载瞬间没有任何
                //   「已暂停」证据，预置 true 会把「装完自己起播」的常见路径报成 PAUSED。
                m.paused = false;
                m.eof = None;
                m.rel_time = 0;
                m.duration = 0;
                // ✓ 新的装载是唯一的故障复位点：故障位留着会让下一次 Play 一起被拒。
                m.error = false;
                ((Plan::Load, m.generation), true)
            }
        });

        // ② 锁外发渲染腿命令
        match plan {
            Plan::Nothing => Ok(()),
            Plan::Clear => {
                if let Err(err) = self.mpv.stop().await {
                    // 清空是控制点已经生效的意图，不回错；但 ✗ 不得静默——置故障位让
                    // 状态变量与设置页都能看出「没停干净」。
                    crate::standard_log!("[dlna] 清空装载时 stop 失败: {err}");
                    self.mark_broken(generation);
                }
                Ok(())
            }
            Plan::Load => {
                // ② 的两段命令必须顺序发（✗ `and_then` 闭包里不能 await）：起播进程没起来
                //    时不该把 loadfile 打给一个不存在的管道。
                let loaded = async {
                    self.mpv.ensure_running().await?;
                    self.mpv.load_url(uri).await
                }
                .await;
                match loaded {
                    Ok(()) => {
                        let title = self.machine().title().unwrap_or_default();
                        crate::standard_log!("[dlna] 装载投播: {title}");
                        self.arm_fallback(generation);
                        Ok(())
                    }
                    Err(err) => {
                        crate::standard_log!("[dlna] 装载失败: {err}");
                        // 失败路径不得留下成功状态：窗口立刻收掉（档位落 STOPPED），
                        //   故障位走统一入口，✗ 不得在此直写 `error = true`。
                        self.writeback(generation, "load-failure-window", |m| {
                            let mut changed = replace(&mut m.transitioning, false);
                            changed |= replace(&mut m.pending_play, false);
                            changed
                        });
                        self.mark_broken(generation);
                        Err(Reject::TransportGone.code())
                    }
                }
            }
        }
    }

    /// `Play`。
    /// ✓ 需要重推 URI 的那条腿与 `set_uri` 同源过 `uri_allowed`，✗ 不得因为「装载时查过」
    ///   就在这里直接把表上的 URI 交给渲染腿。
    pub async fn play(&self) -> Result<(), u16> {
        // ✓ 不 bump 代际：兜底窗口要在「Play 已下发但 mpv 没回音」时照样收口，
        //   否则 TRANSITIONING 会一直挂着。
        let generation = self.machine().generation;
        let plan = self.edit(|m| {
            if !m.loaded() || m.error {
                return (Err(Reject::NoTransition), false);
            }
            m.pending_play = false;
            // 已卸载或已片尾：光发播放指令不够，必须重新装载。
            if m.idle || m.eof.is_some() {
                let uri = m.uri.clone();
                // ✓ 重推腿与装载腿同源过 `uri_allowed`：表里的 `uri` 是历史值，规则收紧后
                //   旧值未必合今规（判据与依据在 `uri_allowed`）。锁内只做纯内存判定
                //   （架构纪律 1），拒因以枚举带出、出码在锁外。
                //   ⚠ `pending_play` 已在判定之前清掉——越面历史值不得被 autoPlay 兜底腿
                //   代播；✗ 不得把该清零挪到判定之后。
                if !uri_allowed(&uri) {
                    return (Err(Reject::BadUri), false);
                }
                return (Ok(Some(uri)), false);
            }
            (Ok(None), false)
        });
        match plan {
            Err(reject) => Err(reject.code()),
            Ok(reload) => {
                // 已卸载或已片尾要「重新装载 + 播放」，顺序不可颠倒（✗ 闭包内不能 await）。
                let issued = async {
                    if let Some(uri) = reload {
                        self.mpv.ensure_running().await?;
                        self.mpv.load_url(&uri).await?;
                    }
                    self.mpv.play().await
                }
                .await;
                if let Err(err) = issued {
                    crate::standard_log!("[dlna] 播放失败: {err}");
                    self.mark_broken(generation);
                    return Err(Reject::TransportGone.code());
                }
                Ok(())
            }
        }
    }

    /// `Pause`。
    pub async fn pause(&self) -> Result<(), u16> {
        let generation = self.machine().generation;
        let plan = self.edit(|m| {
            if !m.loaded() {
                return (Err(Reject::NoTransition), false);
            }
            // 控制点已经在驱动播放，兜底腿不再代按。
            m.pending_play = false;
            (Ok(()), false)
        });
        match plan {
            Err(reject) => Err(reject.code()),
            Ok(()) => {
                if let Err(err) = self.mpv.pause().await {
                    crate::standard_log!("[dlna] 暂停失败: {err}");
                    self.mark_broken(generation);
                    return Err(Reject::TransportGone.code());
                }
                Ok(())
            }
        }
    }

    /// `Stop`。
    pub async fn stop(&self) -> Result<(), u16> {
        // ✓ 锁内先只撤「窗口 + 代际」：兜底腿若在 await 期间醒来会看到新代际而弃弹，
        //   播放面字段必须等渲染腿回成功后再落——先落就是「命令失败却已经报 STOPPED」。
        let (loaded, generation) = self.edit(|m| {
            let armed = m.loaded() || m.transitioning || m.pending_play;
            if armed {
                m.pending_play = false;
                m.transitioning = false;
                m.generation += 1;
            }
            ((m.loaded(), m.generation), armed)
        });
        if !loaded {
            return Ok(());
        }
        if let Err(err) = self.mpv.stop().await {
            crate::standard_log!("[dlna] 停止失败: {err}");
            self.mark_broken(generation);
            return Err(Reject::TransportGone.code());
        }
        // 媒体卸载是动作定义的一部分（不依赖属性回灌）：档位由 `transport_state` 从
        // `idle` + 已装载现值推出来 → 报 STOPPED 而不是 NO_MEDIA_PRESENT。
        self.writeback(generation, "stop-unload", |m| {
            m.unload();
            true
        });
        Ok(())
    }

    /// `Seek` 的 `REL_TIME` 档（其余单位由调用侧先拒）。
    pub async fn seek_rel(&self, sec: u64) -> Result<(), u16> {
        let generation = self.machine().generation;
        let plan = self.edit(|m| {
            if !m.loaded() || m.error {
                return (Err(Reject::NoTransition), false);
            }
            (Ok(()), false)
        });
        match plan {
            Err(reject) => Err(reject.code()),
            Ok(()) => {
                if let Err(err) = self.mpv.seek_seconds(sec).await {
                    crate::standard_log!("[dlna] 定位失败: {err}");
                    self.mark_broken(generation);
                    return Err(Reject::TransportGone.code());
                }
                Ok(())
            }
        }
    }

    /// `SetVolume`：`channel` 只接受 `"Master"`，其余回 708 族错误码。
    /// ✓ 取值上界在本函数开头判（`soap::parse_volume` 只判「能不能解成整数」，越界归状态机）；
    ///   越界回 402 且**状态与渲染腿都不动**。✓ 值界先于通道界判，✗ 不得调换次序——
    ///   调换后越界值配错通道会先撞 708，把「取值越域」的信号掩成「参数名不对」。
    /// 依据：`MAX_VOLUME` 的三层同源见该常量；mpv 对越界值的实际行为是按 `--volume-max`
    ///   静默截断，「回 200 但落到 100」会让控制点的音量条与真机读数分叉。
    pub async fn set_volume(&self, vol: u8, channel: &str) -> Result<(), u16> {
        if vol > MAX_VOLUME {
            return Err(Reject::BadVolume.code());
        }
        if !master_channel(channel) {
            return Err(Reject::BadChannel.code());
        }
        let generation = self.machine().generation;
        // ✓ 0–100 整数直送 mpv `volume`，✗ 不得换算成系统主音量或 dB 曲线。
        if let Err(err) = self.mpv.set_volume(vol).await {
            crate::standard_log!("[dlna] 设置音量失败: {err}");
            self.mark_broken(generation);
            return Err(Reject::TransportGone.code());
        }
        self.edit(|m| ((), replace(&mut m.volume, vol)));
        Ok(())
    }

    /// `SetMute`：通道口径同上。
    pub async fn set_mute(&self, mute: bool, channel: &str) -> Result<(), u16> {
        if !master_channel(channel) {
            return Err(Reject::BadChannel.code());
        }
        let generation = self.machine().generation;
        if let Err(err) = self.mpv.set_mute(mute).await {
            crate::standard_log!("[dlna] 设置静音失败: {err}");
            self.mark_broken(generation);
            return Err(Reject::TransportGone.code());
        }
        self.edit(|m| ((), replace(&mut m.mute, mute)));
        Ok(())
    }

    /// 反射分发的 `Get*` 兜底读点：按 SCPD 的 `relatedStateVariable` 取现值。
    /// ✓ 键名一律用服务模板里的状态变量原名（大小写敏感），未命中的键回 `None`，
    ///   由分发侧按「未声明动作」回错码；✗ 不得在此拼 XML（那是分发侧的事）。
    /// ⚠ 两套拼写都要答：模板里传输状态/状态位存在 `TransportState` 与
    ///   `CurrentTransportState` 两种写法（各家 SCPD 不一致），别名支与主支回同一个现值，
    ///   ✗ 不是两份口径。
    pub fn state_var(&self, svc: ServiceKind, name: &str) -> Option<String> {
        let m = self.machine();
        match svc {
            ServiceKind::Avt => match name {
                "CurrentTransportState" | "TransportState" => Some(m.transport_state().to_string()),
                "CurrentTransportStatus" | "TransportStatus" => {
                    Some(m.transport_status().to_string())
                }
                "CurrentTransportActions" => Some(m.actions().to_string()),
                "AVTransportURI" | "CurrentAVTransportURI" | "CurrentURI" => Some(m.uri.clone()),
                "AVTransportURIMetaData" | "CurrentURIMetaData" => Some(m.meta.clone()),
                // 队列不支持 → 下一曲永远是空
                "NextAVTransportURI" | "NextAVTransportURIMetaData" => Some(String::new()),
                "CurrentTrackURI" => Some(if m.loaded() {
                    m.uri.clone()
                } else {
                    String::new()
                }),
                "CurrentTrackMetaData" => Some(if m.loaded() {
                    m.meta.clone()
                } else {
                    String::new()
                }),
                // 秒：界面与事件推送的内部读法（`RelativeTimePosition` 一族才是 UPnP 形态）
                "CurrentPosition" => Some(m.rel_time.to_string()),
                "RelativeTimePosition" | "AbsoluteTimePosition" => Some(clock_text(m.rel_time)),
                // ✓ 计数器位置恒回 i4 上界 `2147483647`（不支持计数器寻址的哨兵），
                //   ✗ 不得回 `0` 或 `-1`——0 会被控制点当成「第 0 帧」并据此外推整条进度。
                // 依据：本接收端只有时间轴定位（`Seek` 只认 `REL_TIME`，见 `soap::avt_action`），
                //   帧计数无从给出；AVTransport:1 把 i4 上界定为「不支持」的规范取值，蓝本同值。
                "RelativeCounterPosition" | "AbsoluteCounterPosition" => Some(i32::MAX.to_string()),
                "CurrentTrackDuration" | "CurrentMediaDuration" => Some(clock_text(m.duration)),
                "NumberOfTracks" | "CurrentTrack" => {
                    Some(if m.loaded() { "1" } else { "0" }.into())
                }
                "CurrentPlayMode" => Some("NORMAL".to_string()),
                "TransportPlaySpeed" => Some("1".to_string()),
                "PlaybackStorageMedium" => {
                    Some(if m.loaded() { "NETWORK" } else { "None" }.to_string())
                }
                // ✓ `PossiblePlaybackStorageMedia` 是设备能力清单（`GetDeviceCapabilities` 出参），
                //   与上面的**现值**档不同源：能力不随装载态变化，恒列本机能接的两类介质。
                // 依据：本接收端只收网络流、可播本地文件路径，无光驱/磁带一类介质。
                "PossiblePlaybackStorageMedia" => Some("NETWORK,HDD".to_string()),
                // 录制族整族不做：现值与能力清单同源，✗ 不得给能力档回空串（空串在控制点侧
                // 读作「无声明限制」，与「不支持」是两回事）。
                "RecordStorageMedium"
                | "RecordMediumWriteStatus"
                | "CurrentRecordQualityMode"
                | "PossibleRecordStorageMedia"
                | "PossibleRecordQualityModes" => Some("NOT_IMPLEMENTED".to_string()),
                _ => None,
            },
            ServiceKind::Rc => match name {
                "Volume" | "CurrentVolume" => Some(m.volume.to_string()),
                // 布尔量按 UPnP 形态回 `0` / `1`
                "Mute" | "CurrentMute" => Some((if m.mute { "1" } else { "0" }).to_string()),
                "PresetNameList" => Some("FactoryDefaults".to_string()),
                "MinVolume" => Some("0".to_string()),
                "MaxVolume" => Some(MAX_VOLUME.to_string()),
                _ => None,
            },
            // CM 的属性：`CurrentConnectionIDs` / `SourceProtocolInfo` 是本机口径的静态值，
            //   sink 档清单的唯一口径在 `scpd::CM_SINK_PROTOCOL_INFO`。
            // ✓ 本分支只转读该常量，
            // ✗ 不得在此再存一份 sink 清单（模板 + 状态机 + 分发侧三处必改一半）。
            ServiceKind::Cm => match name {
                "CurrentConnectionIDs" => Some("0".to_string()),
                "SourceProtocolInfo" => Some(String::new()),
                "SinkProtocolInfo" => Some(scpd::CM_SINK_PROTOCOL_INFO.to_string()),
                _ => None,
            },
        }
    }

    /// 界面快照（`DlnaStatus.transport` 的载荷）。
    pub fn snapshot(&self) -> TransportSnapshot {
        let m = self.machine();
        TransportSnapshot {
            state: m.transport_state().to_string(),
            title: m.title(),
            source: m.source.clone(),
            rel_time: m.rel_time,
            duration: m.duration,
            volume: m.volume,
            mute: m.mute,
        }
    }

    /// 记录来源控制点（`ip:port`）。
    /// ✓ 由 HTTP 侧在同一次 `SetAVTransportURI` 里先写后装载：冻结的方法面不带对端地址，
    ///   没有本写点界面就只能永远显示「来源未知」。空 URI 的清空腿会把它一起清掉。
    /// 位置：`ip:port` 的取址只在 `httpd::soap_call`，写入的唯一调用点只在
    ///   `soap::avt_action` 的 `SetAVTransportURI` 支（判据在那两处）。
    pub fn set_source(&self, peer: Option<String>) {
        self.edit(|m| ((), replace(&mut m.source, peer)));
    }

    /// 回灌 mpv 属性事件（持锁区纪律见 `AGENTS.md` 架构纪律 1）。
    pub fn on_mpv_event(&self, ev: MpvEvent) {
        self.edit(|m| ((), m.apply(&ev)));
    }

    /// 任意状态变更即自增；事件循环靠它 diff 决定是否推 `LastChange`。
    pub fn seq(&self) -> u64 {
        self.seq.load(Ordering::Acquire)
    }

    /// await 之后写状态机的**唯一门**：✓ 只有代际仍等于本轮才落写，不一致一律弃弹并留
    ///   一条详细级日志。
    /// 依据：装载腿的 `ensure_running` 在渲染进程冷起时是百毫秒级窗口，连发两条 `SetURI` 就会
    ///   让旧命令的回灌落在新曲上；故障位只由新的装载复位（见 `set_uri`），旧命令置位会把
    ///   已经成功的新一曲报成 `TransportStatus=ERROR_OCCURRED` 并连带拒掉 Play。
    /// ✓ 门只管「与本轮装载绑定」的写（故障位 / 卸载 / 窗口收口）；音量与静音是会话级现值，
    ///   与哪一轮装载无关，不受本门约束。
    /// 位置：代际判定只在本函数里，
    /// ✗ 调用点不得各自再写一次 `m.generation == gen`，
    /// ✗ 也不得把这道门挪到 await 之前或锁内（门在 await 前判等于没判，且违反架构纪律 1）。
    ///   兜底腿只持 `Arc` 拿不到 `&self`，故在 `arm_fallback` 内按同一条判定直写。
    fn writeback(
        &self,
        generation: u64,
        site: &'static str,
        apply: impl FnOnce(&mut Machine) -> bool,
    ) {
        let current = self.edit(|m| {
            if m.generation != generation {
                return (false, false);
            }
            let changed = apply(m);
            (true, changed)
        });
        if !current {
            crate::verbose_log!("[dlna] stale writeback dropped: {site}");
        }
    }

    /// 渲染腿失败后的统一处置：✓ 必须过代际门，迟到的失败回灌 ✗ 不得置故障位。
    /// ✓ 置位与回错码成对——✗ 不得只回错码不置位，否则控制点读到的是 `TransportStatus=OK`
    ///   的假正常；复位只由新的装载做，见 `set_uri`。
    /// ✓ 失败原因由调用点与 `standard_log!` **同一行**落，✗ 不得把中文串当参数传进本函数
    ///   ——「非界面文案」的判定按行生效，跨行就把它算成界面残留。
    fn mark_broken(&self, generation: u64) {
        self.writeback(generation, "ipc-failure", |m| replace(&mut m.error, true));
    }

    /// TRANSITIONING 回退与 autoPlay 兜底的**同一条腿**（同一计时器、同一代际守卫）。
    /// ✓ 只读 `limits::AUTOPLAY_FALLBACK_MS`，✗ 不得在此写死秒数（窗口与事件节拍要同源）。
    fn arm_fallback(&self, generation: u64) {
        let machine = Arc::clone(&self.machine);
        let seq = Arc::clone(&self.seq);
        let mpv = Arc::clone(&self.mpv);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(limits::AUTOPLAY_FALLBACK_MS)).await;
            // 锁内只做判定与记账（纯内存）
            let fire = {
                let mut m = lock_machine(&machine);
                if m.generation != generation {
                    // 旧定时器：本轮装载已被新装载/停止顶掉，✗ 不得再动状态
                    return;
                }
                // 到点仍无起播事件 → 按装载语义报 STOPPED：收掉窗口即可，档位由
                // `transport_state` 从 idle + 已装载的现值推出来。
                let mut changed = replace(&mut m.transitioning, false);
                let autoplay = m.pending_play && !m.auto_played && !m.error;
                if autoplay {
                    m.auto_played = true;
                    m.pending_play = false;
                    changed = true;
                }
                m.dirty |= changed;
                commit_seq(&seq, &mut m);
                drop(m);
                autoplay
            };
            if !fire {
                return;
            }
            crate::standard_log!("[dlna] 未收到 Play，兜底自动起播");
            if let Err(err) = mpv.play().await {
                let mut m = lock_machine(&machine);
                // 兜底腿只有 `Arc` 拿不到 `&self`，故直写；判据与 `mark_broken` 同一条。
                if m.generation == generation {
                    m.dirty |= replace(&mut m.error, true);
                    commit_seq(&seq, &mut m);
                }
                drop(m);
                crate::standard_log!("[dlna] 兜底自动起播失败: {err}");
            }
        });
    }
}

/// 装载腿的三条分支（锁内决定、锁外执行，避免在持锁区 await）。
enum Plan {
    /// 装载新曲目并挂兜底窗口。
    Load,
    /// 清空当前曲目（要落 stop）。
    Clear,
    /// 已经是空媒体，什么都不必做。
    Nothing,
}

/// RC 的通道判定：只认 `Master`（大小写不敏感）。
/// 依据：各家控制点对通道名的写法不统一（`Master` / `master` / `0`），而本实现只有一个
///   混音通道，按大小写严格比会把可用的动作拒成 708。
fn master_channel(channel: &str) -> bool {
    channel.trim().eq_ignore_ascii_case("master")
}

/// 投播 URI 的接受面：只许 `http` / `https` 方案，且主机不得指向本机自己。
/// ✓ 每一条交给渲染腿的 URI 都必须先过本函数——装载腿与 `Play` 的重推腿是**两个**消费点，
///   ✗ 不得只在 `SetAVTransportURI` 入表处挡一次（历史值在规则收紧后照样会被重推）。
/// 依据：mpv 的输入面远大于「局域网里另一台机器的媒体」——`file:` / `smb:` / `ftp:` 一类
///   方案让控制点读本机磁盘，指向回环的 http 则把本机其它监听端口（mpv 的 IPC 口、局域网
///   控制面、任意本机服务）变成投播内容，标题与时长还会把读到的东西转述回界面。
///   Windows 上 `127.0.0.0/8` 与整个 `0.0.0.0/8` 段的连接语义都是本机，两段同档拦掉；
///   `127.1`、`0177.0.0.1` 一类数字形态按能否唯一解析成点分 IPv4 判定，解不出即拒。
///   混排字母的十六进制（`0x7f…`）与百分号编码主机名按 DNS 名处理——Windows 的
///   `getaddrinfo` 不把它们解析成数字地址，回环面不可达。正常投播就是局域网 http(s)
///   URL，收紧对真实控制点零代价。
/// ⚠ 主机按字面判，不做 DNS 解析：hosts 里指向 127.0.0.1 的别名挡不住。本函数拦的是
///   明显越界面的形态，✗ 不得为它引一台解析器（同步解析还顺带触架构纪律 6）。
/// 位置：出码点唯一在 `Reject::BadUri`（707 = AVTransport 模板的 Invalid CurrentURI 档）；
///   判定只在此函数，两条消费腿各自调用，✗ 不得再抄第二份规则。
fn uri_allowed(uri: &str) -> bool {
    let Some((scheme, rest)) = uri.split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return false;
    }
    // authority 段 = `rest` 里第一个 `/ ? #` 之前；`@` 之后才是主机（userinfo 可带冒号）。
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    if let Some(inner) = host_port.strip_prefix('[') {
        // IPv6 字面量：`]` 内必须整段解析得动，`]` 后只能是端口或结束。
        let Some((addr, after)) = inner.split_once(']') else {
            return false;
        };
        if !after.is_empty() && !after.starts_with(':') {
            return false;
        }
        return match addr.parse::<Ipv6Addr>() {
            // `to_ipv4` 取内嵌 32 位（`[::ffff:127.0.0.1]` 与 `[::7f00:1]` 两类形态），
            // 它们同样落回本机；0/8 段按同一口径拒。
            Ok(ip) => {
                !ip.is_loopback()
                    && !ip.is_unspecified()
                    && !ip
                        .to_ipv4()
                        .is_some_and(|v4| v4.is_loopback() || v4.octets()[0] == 0)
            }
            Err(_) => false,
        };
    }
    let host = host_port.split(':').next().unwrap_or("");
    if host.is_empty() {
        return false;
    }
    // `localhost.` （带尾点）与 `localhost` 同义。
    if host
        .strip_suffix('.')
        .unwrap_or(host)
        .eq_ignore_ascii_case("localhost")
    {
        return false;
    }
    if host.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        // 纯数字点分形态只有唯一合法解析，解不出来就是缩写回环。
        return match host.parse::<Ipv4Addr>() {
            // 0/8 全段在 Windows 上等同本机（`is_unspecified` 只等值 0.0.0.0，挡不住 0.1.2.3）。
            Ok(ip) => !ip.is_loopback() && ip.octets()[0] != 0,
            Err(_) => false,
        };
    }
    true
}

/// URI 的显示名：先取路径最后一段（去掉查询串），再退到主机名。
fn uri_label(uri: &str) -> String {
    let rest = uri.split_once("://").map_or(uri, |(_, tail)| tail);
    let host = rest.split('/').next().unwrap_or("");
    let path = rest.split_once('/').map_or("", |(_, tail)| tail);
    let file = path.rsplit(['/', '\\']).next().unwrap_or("");
    let file = file.split(['?', '#']).next().unwrap_or("");
    if !file.is_empty() {
        clamp_title(file)
    } else {
        clamp_title(host.split(':').next().unwrap_or(host))
    }
}

// ── 测试 ────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dlna::model::MpvEvent;

    fn renderer() -> Arc<Renderer> {
        // 渲染腿取桩体（判据见 `mpv::MpvClient::stubbed`）：本模块测的是状态机，不是进程治理。
        Renderer::new(Arc::new(MpvClient::stubbed()))
    }

    fn state(r: &Renderer) -> String {
        r.state_var(ServiceKind::Avt, "CurrentTransportState")
            .unwrap()
    }

    fn status(r: &Renderer) -> String {
        r.state_var(ServiceKind::Avt, "CurrentTransportStatus")
            .unwrap()
    }

    /// 虚拟时钟推进后让兜底腿跑到终：`advance` 只让定时器**可运行**，被唤醒的任务要等
    ///   主任务让出才能被调度；腿里还有一个 `await`，故让出三轮而非一轮。
    async fn settle() {
        for _ in 0..3 {
            tokio::task::yield_now().await;
        }
    }

    /// 装载 + 让兜底腿先挂上定时器。✓ 推进时钟前必须调用：桩体的 `set_uri` 全程是可就绪的
    ///   `await`，主任务不让出就不会轮到 `spawn` 出的腿，`sleep` 会被注册到推进**之后**，
    ///   到点时刻整体后移——测试表现为「窗口到点却仍未收口」。
    async fn load(r: &Renderer, uri: &str) {
        r.set_uri(uri, "").await.unwrap();
        settle().await;
    }

    /// 判据：状态映射六档逐字——`loadfile` 下发瞬间 = TRANSITIONING；起播事件后按
    ///   pause/eof/idle 落 PAUSED_PLAYBACK / STOPPED / PLAYING；已装载未播 = STOPPED；
    ///   无媒体 = NO_MEDIA_PRESENT。
    /// 可证伪：把 `transport_state` 任一分支改写或调换顺序（例如把 idle 档排到 eof 之前）
    ///   ⇒ 对应那一条断言转红。
    #[tokio::test(start_paused = true)]
    async fn transport_state_maps_every_branch() {
        let r = renderer();
        assert_eq!(state(&r), STATE_NO_MEDIA, "初值必须是无媒体");

        r.set_uri("http://192.168.1.9:8000/a.mp3", "")
            .await
            .unwrap();
        assert_eq!(
            state(&r),
            STATE_TRANSITIONING,
            "装载瞬间必须报 TRANSITIONING"
        );

        // 起播证据：媒体挂上且未暂停 → PLAYING
        r.on_mpv_event(MpvEvent::Idle(false));
        r.on_mpv_event(MpvEvent::Pause(false));
        assert_eq!(state(&r), STATE_PLAYING);

        r.on_mpv_event(MpvEvent::Pause(true));
        assert_eq!(state(&r), STATE_PAUSED);

        r.on_mpv_event(MpvEvent::Eof(Some("end-of-file".into())));
        assert_eq!(
            state(&r),
            STATE_STOPPED,
            "播完必须落 STOPPED（keep-open 仍占媒体）"
        );

        // 已装载未播：新装载后不给任何回灌 → 窗口收口后仍是 STOPPED，而不是 NO_MEDIA_PRESENT
        r.set_uri("http://192.168.1.9:8000/b.mp3", "")
            .await
            .unwrap();
        r.on_mpv_event(MpvEvent::Eof(None));
        assert_eq!(state(&r), STATE_STOPPED, "已装载未播必须报 STOPPED");

        r.set_uri("   ", "").await.unwrap();
        assert_eq!(state(&r), STATE_NO_MEDIA, "空 URI = 清空");
    }

    /// 判据：`SetURI` 后 `limits::AUTOPLAY_FALLBACK_MS` 内没等到 `Play` → 该腿代按播放，
    ///   并把窗口收口成装载语义（STOPPED）；到点之前 ✗ 不得提前动状态。
    /// 可证伪：删掉兜底腿的 `mpv.play()` 或把 `pending_play` 判定反掉 ⇒ `auto_played`
    ///   断言转红；把窗口收口删掉 ⇒ 到点后的 TRANSITIONING 断言转红。
    #[tokio::test(start_paused = true)]
    async fn autoplay_fires_only_after_the_window() {
        let r = renderer();
        load(&r, "http://192.168.1.9:8000/a.mp3").await;

        tokio::time::advance(Duration::from_millis(limits::AUTOPLAY_FALLBACK_MS - 500)).await;
        settle().await;
        let fired = r.edit(|m| (m.auto_played, false));
        assert_eq!(
            state(&r),
            STATE_TRANSITIONING,
            "窗口未到点必须仍是 TRANSITIONING"
        );
        assert!(!fired, "窗口未到点 ✗ 不得代按播放");

        tokio::time::advance(Duration::from_millis(500)).await;
        settle().await;
        assert_eq!(
            state(&r),
            STATE_STOPPED,
            "无起播事件时必须按装载语义报 STOPPED"
        );
        assert!(
            r.edit(|m| (m.auto_played, false)),
            "未收到 Play 的装载必须由兜底腿代按播放"
        );
        assert_eq!(status(&r), STATUS_OK, "代按成功不是故障");
    }

    /// 判据：`Play` 到位即撤销 autoPlay 意图（✗ 兜底腿不得再代按一次），但窗口照样收口。
    /// 可证伪：把 `play` 里的 `pending_play = false` 删掉 ⇒ `auto_played` 断言转红。
    #[tokio::test(start_paused = true)]
    async fn play_cancels_the_autoplay_intent_only() {
        let r = renderer();
        load(&r, "http://192.168.1.9:8000/a.mp3").await;
        r.play().await.unwrap();
        assert_eq!(
            state(&r),
            STATE_TRANSITIONING,
            "Play 不算起播事件，窗口继续开着"
        );

        tokio::time::advance(Duration::from_millis(limits::AUTOPLAY_FALLBACK_MS)).await;
        settle().await;
        assert_eq!(state(&r), STATE_STOPPED);
        assert!(
            !r.edit(|m| (m.auto_played, false)),
            "控制点已经发过 Play，兜底腿 ✗ 不得代按"
        );
    }

    /// 判据：兜底腿受代际守卫保护——被新装载顶掉的旧定时器到点后必须什么都不做，尤其
    ///   ✗ 不得替新一轮装载收窗口或代按播放；`Stop` 同样撤销这一轮，同一装载只代按一次。
    /// 可证伪：删掉守卫的代际早退 ⇒ 「旧定时器 ✗ 不得替新装载收窗口」与「旧定时器 ✗ 不得替
    ///   新装载代按播放」两条转红（旧腿会在 2.5s 处把新装载的 TRANSITIONING 直接收掉并代按）；
    ///   删掉装载侧的 `generation += 1` ⇒ 这两条与「兜底腿 ✗ 不得改代际」一起转红；
    ///   删掉 `stop` 首段或 `unload` 里的 `generation += 1` ⇒ 末段的代际断言转红。
    /// ⚠ 末段「Stop 后定时器沉默」那三条**不是**代际守卫对 Stop 路径的独立证据：`stop` 已把
    ///   `pending_play` 与 `transitioning` 归位，旧腿即使不弃弹也改不动任何值，删掉守卫它照样
    ///   绿 —— Stop 的撤销由下面的代际断言钉，迟到回灌的门禁另有专门用例。
    #[tokio::test(start_paused = true)]
    async fn stale_timers_never_touch_the_machine() {
        let win = limits::AUTOPLAY_FALLBACK_MS;
        let r = renderer();
        load(&r, "http://192.168.1.9:8000/a.mp3").await;
        let guard = r.machine().generation;
        // 窗口未到点就换歌：旧定时器还挂着，新装载把代际推上去
        tokio::time::advance(Duration::from_millis(1000)).await;
        load(&r, "http://192.168.1.9:8000/b.mp3").await;
        assert_eq!(r.machine().generation, guard + 1, "换歌必须把代际推上去");

        // 越过旧窗口的到点时刻、没越过新窗口的：旧腿到点必须弃弹
        tokio::time::advance(Duration::from_millis(win - 400)).await;
        settle().await;
        assert_eq!(
            state(&r),
            STATE_TRANSITIONING,
            "旧定时器 ✗ 不得替新装载收窗口"
        );
        assert!(
            !r.edit(|m| (m.auto_played, false)),
            "旧定时器 ✗ 不得替新装载代按播放"
        );

        // 新窗口到点：收口 + 代按一次
        tokio::time::advance(Duration::from_millis(1000)).await;
        settle().await;
        assert_eq!(state(&r), STATE_STOPPED, "新装载自己的窗口到点必须收口");
        assert!(
            r.edit(|m| (m.auto_played, false)),
            "没等到 Play 的装载由新窗口那条代按"
        );
        assert_eq!(r.machine().generation, guard + 1, "兜底腿 ✗ 不得改代际");
        assert_eq!(r.snapshot().title.as_deref(), Some("b.mp3"));

        // 再等两轮：已收口的装载不得重复触发（重复 ++seq 会让事件侧推空变更）
        let seq_after = r.seq();
        tokio::time::advance(Duration::from_millis(win * 2)).await;
        settle().await;
        assert_eq!(
            r.seq(),
            seq_after,
            "重复触发会白 ++seq，事件侧就每五秒推一份空变更"
        );

        // Stop 撤销：装载后立即停止，被撤销的那条腿到点必须沉默
        load(&r, "http://192.168.1.9:8000/c.mp3").await;
        let gen_loaded = r.machine().generation;
        r.stop().await.unwrap();
        assert_eq!(
            r.machine().generation,
            gen_loaded + 2,
            "停止撤一轮 +1、卸载再 +1"
        );
        let seq_stopped = r.seq();
        tokio::time::advance(Duration::from_millis(win + 500)).await;
        settle().await;
        assert_eq!(
            r.seq(),
            seq_stopped,
            "被 Stop 撤销的腿到点后 ✗ 不得再改状态"
        );
        assert_eq!(
            state(&r),
            STATE_STOPPED,
            "Stop 保留装载事实，档位仍是已装载未播"
        );
        assert_eq!(r.snapshot().title.as_deref(), Some("c.mp3"));
        assert!(
            !r.edit(|m| (m.auto_played, false)),
            "Stop 之后 ✗ 不得被兜底腿重新播起来"
        );
    }

    /// 判据：await 之后的迟到回灌受代际门保护——代际已变（这一轮被新的装载顶掉）时
    ///   ✗ 不得改状态机（故障位 / 窗口 / seq 一律不动），代际未变时照常落写。
    /// ✓ 注入形态是直接把旧一轮的代际号喂进门：渲染腿桩体恒回成功且不挂起，端到端的交错
    ///   窗口要等真实 await 才可达，✗ 不得因「现在撞不上」就不测这道门。
    /// 可证伪：删掉 `writeback` 的代际早退 ⇒ 旧代那三条断言转红（旧回灌会置故障位、替新装载
    ///   收窗并 ++seq）；把判定反成「只放旧代」⇒ 本测与 `stop` 相关的两条用例一起转红。
    #[tokio::test(start_paused = true)]
    async fn stale_generation_blocks_the_writeback() {
        let r = renderer();
        r.set_uri("http://192.168.1.9:8000/a.mp3", "")
            .await
            .unwrap();
        let stale = r.machine().generation;
        r.set_uri("http://192.168.1.9:8000/b.mp3", "")
            .await
            .unwrap();
        assert_eq!(r.machine().generation, stale + 1, "换歌必须把代际推上去");
        let seq_load = r.seq();

        r.mark_broken(stale);
        assert_eq!(status(&r), STATUS_OK, "旧代回灌 ✗ 不得把新曲报成故障");
        assert_eq!(r.seq(), seq_load, "弃弹 ✗ 不得推进 seq");
        r.writeback(stale, "stale-window", |m| {
            replace(&mut m.transitioning, false)
        });
        assert_eq!(
            state(&r),
            STATE_TRANSITIONING,
            "旧代回灌 ✗ 不得替新装载收窗"
        );
        assert_eq!(r.seq(), seq_load, "弃弹 ✗ 不得推进 seq");

        // 当代回灌：同一条门必须放行，否则失败位永远置不上
        let current = r.machine().generation;
        r.writeback(current, "current-window", |m| {
            replace(&mut m.transitioning, false)
        });
        assert_eq!(state(&r), STATE_STOPPED, "当代回灌必须收掉窗口");
        r.mark_broken(current);
        assert_eq!(status(&r), STATUS_ERROR, "当代的失败回灌必须置上故障位");
    }

    /// 判据：起播失败的唯一通道是 `TransportStatus=ERROR_OCCURRED`（正常播完仍是 OK），
    ///   且失败期间 Play 被拒、进度报 0；只有新的装载能复位故障位。
    /// 可证伪：把 `Eof("error")` 分支的故障位置位删掉 ⇒ 第二条断言转红；
    ///   删掉 `play` 的故障位判定 ⇒ 第三条转红。
    #[tokio::test(start_paused = true)]
    async fn load_failure_reports_error_and_blocks_play() {
        let r = renderer();
        r.set_uri("http://192.168.1.9:8000/dead.mp3", "")
            .await
            .unwrap();
        assert_eq!(status(&r), STATUS_OK, "还没回灌之前不得凭空报故障");

        r.on_mpv_event(MpvEvent::Idle(false));
        r.on_mpv_event(MpvEvent::TimePos(Some(42.0)));
        r.on_mpv_event(MpvEvent::Eof(Some("error".into())));
        assert_eq!(status(&r), STATUS_ERROR, "end-file 失败必须进状态变量");
        assert_eq!(state(&r), STATE_STOPPED);
        assert_eq!(
            r.state_var(ServiceKind::Avt, "CurrentPosition").as_deref(),
            Some("0"),
            "失败态的进度必须归零"
        );
        assert_eq!(
            r.play().await.err(),
            Some(Reject::NoTransition.code()),
            "故障期间 Play 必须被拒（重播只能走新的 SetURI）"
        );

        r.set_uri("http://192.168.1.9:8000/alive.mp3", "")
            .await
            .unwrap();
        assert_eq!(status(&r), STATUS_OK, "新的装载必须复位故障位");
        r.on_mpv_event(MpvEvent::CommandError { id: 7 });
        assert_eq!(
            status(&r),
            STATUS_ERROR,
            "管道回命令错误同样进故障档，且进度不回滚成假值"
        );
    }

    /// 判据：标题回落链——DIDL `dc:title`（含双层转义）→ mpv `media-title` → URI 文件名 →
    ///   主机名；状态行与 `CurrentTrackMetaData` 同源于一次装载。
    /// 可证伪：删掉链上任一档（例如把 `didl_title` 的转义重试删掉）⇒ 对应断言转红。
    #[tokio::test(start_paused = true)]
    async fn title_falls_back_through_the_chain() {
        let r = renderer();
        // ① DIDL 原样
        r.set_uri(
            "http://192.168.1.9:8000/x.mp3",
            r#"<DIDL-Lite><dc:title>  夜曲 &amp; 安可 </dc:title></DIDL-Lite>"#,
        )
        .await
        .unwrap();
        assert_eq!(r.snapshot().title.as_deref(), Some("夜曲 & 安可"));
        assert_eq!(
            r.state_var(ServiceKind::Avt, "CurrentTrackMetaData")
                .as_deref(),
            Some(r#"<DIDL-Lite><dc:title>  夜曲 &amp; 安可 </dc:title></DIDL-Lite>"#),
            "元数据状态变量必须原样回给控制点，✗ 不得回截断后的显示名"
        );
        // ①b 双层转义的 DIDL
        r.set_uri(
            "http://192.168.1.9:8000/x.mp3",
            "&lt;dc:title&gt;彩虹&lt;/dc:title&gt;",
        )
        .await
        .unwrap();
        assert_eq!(r.snapshot().title.as_deref(), Some("彩虹"));
        // ①c 数字字符引用（网易云形态）：十进制与十六进制都要解，坏码位整段保留
        r.set_uri(
            "http://192.168.1.9:8000/x.mp3",
            "<DIDL-Lite><dc:title>&#23665;&#19982;&#26376;</dc:title></DIDL-Lite>",
        )
        .await
        .unwrap();
        assert_eq!(r.snapshot().title.as_deref(), Some("山与月"));
        r.set_uri(
            "http://192.168.1.9:8000/x.mp3",
            "<DIDL-Lite><dc:title>&#x5c71;&amp;#23665;&#xD800;</dc:title></DIDL-Lite>",
        )
        .await
        .unwrap();
        // 十六进制解成「山」；`&amp;#23665;` 只解一层落字面（防双解）；代理区码位保留原引用
        assert_eq!(r.snapshot().title.as_deref(), Some("山&#23665;&#xD800;"));
        // ①d CDATA 包裹壳（酷狗形态）：单层与双层转义都要剥，内容按字面不再解实体
        r.set_uri(
            "http://192.168.1.9:8000/x.mp3",
            "<DIDL-Lite><dc:title><![CDATA[薄荷绿乐队-独一]]></dc:title></DIDL-Lite>",
        )
        .await
        .unwrap();
        assert_eq!(r.snapshot().title.as_deref(), Some("薄荷绿乐队-独一"));
        r.set_uri(
            "http://192.168.1.9:8000/x.mp3",
            "&lt;dc:title&gt;&lt;![CDATA[白 &amp;amp; 黑]]&gt;&lt;/dc:title&gt;",
        )
        .await
        .unwrap();
        // 双层转义解一层后露出 CDATA 壳；壳内 `&amp;` 是字面量，✗ 不得再解成 `&`
        assert_eq!(r.snapshot().title.as_deref(), Some("白 &amp; 黑"));
        // ② mpv 的媒体标题（控制点没给 DIDL 时）
        r.set_uri("http://192.168.1.9:8000/stream/12345", "")
            .await
            .unwrap();
        r.on_mpv_event(MpvEvent::MediaTitle(Some(" 来自文件内标签".into())));
        assert_eq!(
            r.snapshot().title.as_deref(),
            Some("来自文件内标签"),
            "URL 尾巴是纯数字时，mpv 读到的标签比文件名有用"
        );
        // ③ URI 文件名
        r.set_uri("http://192.168.1.9:8000/mus/偏爱.mp3?sig=1", "")
            .await
            .unwrap();
        assert_eq!(r.snapshot().title.as_deref(), Some("偏爱.mp3"));
        // ④ 主机名
        r.set_uri("http://192.168.1.9:8000", "").await.unwrap();
        assert_eq!(r.snapshot().title.as_deref(), Some("192.168.1.9"));
    }

    /// 判据：音量/静音只接受 `Master` 通道（其余 708）与 0–100 的音量取值（越界 402），
    ///   且只在渲染腿回成功后落值；mpv 的属性回灌是最终口径。
    /// 可证伪：把通道判定删掉 ⇒ 两条 708 与「被拒的调用 ✗ 不得改值」转红；把音量/静音的回灌
    ///   分支删掉 ⇒ 中段两条转红；把 `set_volume` 的取值界判定删掉 ⇒ `MAX_VOLUME + 1`
    ///   那两条转红（桩渲染腿对 101 照单收下并回成功）。
    /// ⚠ 本用例 ✗ 证不了「落值必须排在 await 之后」：渲染腿桩体恒回成功，失败腿在此不可达，
    ///   把落值挪到 await 前后取到的值完全一样；失败回灌的门禁由代际门那条用例钉。
    #[tokio::test(start_paused = true)]
    async fn volume_and_mute_stay_on_the_session_leg() {
        let r = renderer();
        assert_eq!(r.snapshot().volume, 100, "初值 = 满音量");
        r.set_volume(40, "Master").await.unwrap();
        assert_eq!(r.snapshot().volume, 40);
        assert_eq!(
            r.state_var(ServiceKind::Rc, "Volume").as_deref(),
            Some("40")
        );
        r.set_mute(true, "master").await.unwrap();
        assert_eq!(
            r.state_var(ServiceKind::Rc, "Mute").as_deref(),
            Some("1"),
            "布尔量按 UPnP 形态回 0/1"
        );
        assert_eq!(
            r.set_volume(9, "Speaker").await.err(),
            Some(Reject::BadChannel.code()),
            "非 Master 通道必须拒 708"
        );
        assert_eq!(r.snapshot().volume, 40, "被拒的调用 ✗ 不得改值");
        assert_eq!(
            r.set_mute(false, "").await.err(),
            Some(Reject::BadChannel.code())
        );
        // 回灌覆盖乐观值（会话音量是 mpv 侧的值，✗ 不是系统主音量）
        r.on_mpv_event(MpvEvent::Volume(55));
        r.on_mpv_event(MpvEvent::Mute(false));
        assert_eq!(r.snapshot().volume, 55);
        assert!(!r.snapshot().mute);
        // 取值界：越界拒 402 且状态不动；0 与上界本身照常放行（界含两端）。
        assert_eq!(
            r.set_volume(MAX_VOLUME + 1, "Master").await.err(),
            Some(Reject::BadVolume.code()),
            "越出取值域必须拒，✗ 不得静默截到上界"
        );
        assert_eq!(r.snapshot().volume, 55, "被拒的取值 ✗ 不得改值");
        r.set_volume(MAX_VOLUME, "Master").await.unwrap();
        assert_eq!(r.snapshot().volume, 100);
        r.set_volume(0, "Master").await.unwrap();
        assert_eq!(r.snapshot().volume, 0, "0 在界内");
        // 次序锁：值界先于通道界——双越界时以取值档 402 为主，✗ 不得被 708 掩掉信号。
        assert_eq!(
            r.set_volume(MAX_VOLUME + 1, "Speaker").await.err(),
            Some(Reject::BadVolume.code()),
            "值界与通道界同违时必须先撞值界"
        );
        // 对账臂：RC 模板声明的 Volume 量程上界与本常量同源——改界不改模板，
        // 控制点会按描述文档把滑块拖进拒收区（模板侧是裸字面量，无编译期约束）。
        assert!(
            scpd::RC_SCPD_XML.contains(&format!("<maximum>{MAX_VOLUME}</maximum>")),
            "模板量程与 MAX_VOLUME 脱钩：声明 0–100 与实际拒收口径必须一起改"
        );
    }

    /// 判据：`Stop` 之后媒体仍算「已装载」（报 STOPPED 而不是 NO_MEDIA_PRESENT），进度归零；
    ///   空 URI 才是清空。
    /// 可证伪：把 `unload` 里的 `idle = true` 删掉 ⇒ STOPPED 断言转红；把 `uri.clear()` 挪进
    ///   `unload` ⇒ 末条 NO_MEDIA_PRESENT 与倒数第二条 STOPPED 有一边转红。
    #[tokio::test(start_paused = true)]
    async fn stop_keeps_the_media_loaded() {
        let r = renderer();
        r.set_uri("http://192.168.1.9:8000/a.mp3", "")
            .await
            .unwrap();
        r.on_mpv_event(MpvEvent::Idle(false));
        r.on_mpv_event(MpvEvent::TimePos(Some(120.0)));
        r.on_mpv_event(MpvEvent::Duration(Some(240.0)));
        assert_eq!(state(&r), STATE_PLAYING);
        assert_eq!(
            r.state_var(ServiceKind::Avt, "RelativeTimePosition")
                .as_deref(),
            Some("00:02:00")
        );
        assert_eq!(
            r.state_var(ServiceKind::Avt, "CurrentTrackDuration")
                .as_deref(),
            Some("00:04:00")
        );

        r.stop().await.unwrap();
        assert_eq!(state(&r), STATE_STOPPED);
        assert_eq!(
            r.state_var(ServiceKind::Avt, "CurrentPosition").as_deref(),
            Some("0")
        );
        assert_eq!(
            r.snapshot().title.as_deref(),
            Some("a.mp3"),
            "停止后标题仍留在机器里"
        );
        // 停止后 Play 走「重新装载」那条腿，不是拒绝
        r.play().await.unwrap();
        assert_eq!(
            r.state_var(ServiceKind::Avt, "CurrentTransportActions")
                .as_deref(),
            Some("Play,Stop")
        );

        let r2 = renderer();
        r2.set_uri("http://192.168.1.9:8000/a.mp3", "")
            .await
            .unwrap();
        r2.set_uri("", "").await.unwrap();
        assert_eq!(state(&r2), STATE_NO_MEDIA, "空 URI = 清空");
        assert_eq!(
            r2.state_var(ServiceKind::Avt, "AVTransportURI").as_deref(),
            Some("")
        );
        assert_eq!(r2.snapshot().title, None);
    }

    /// 判据：无媒体时 Play/Pause/Seek 一律拒（701 族），拒了不留故障位——那是参数错，
    ///   不是渲染腿坏了。
    /// 可证伪：把 `!m.loaded()` 早退删掉 ⇒ 三条 `err()` 断言转红。
    #[tokio::test(start_paused = true)]
    async fn actions_without_media_are_rejected() {
        let r = renderer();
        assert_eq!(r.play().await.err(), Some(Reject::NoTransition.code()));
        assert_eq!(r.pause().await.err(), Some(Reject::NoTransition.code()));
        assert_eq!(
            r.seek_rel(30).await.err(),
            Some(Reject::NoTransition.code())
        );
        assert_eq!(status(&r), STATUS_OK, "拒参数不是渲染腿故障");
        assert_eq!(
            r.state_var(ServiceKind::Avt, "NumberOfTracks").as_deref(),
            Some("0")
        );
        // 装载之后同三条动作全部放行
        r.set_uri("http://192.168.1.9:8000/a.mp3", "")
            .await
            .unwrap();
        r.seek_rel(30).await.unwrap();
        r.pause().await.unwrap();
        r.play().await.unwrap();
        assert_eq!(
            r.state_var(ServiceKind::Avt, "NumberOfTracks").as_deref(),
            Some("1")
        );
    }

    /// 判据：拒因出码只有一处，且码值与 `faultString` 成对固定——分发侧拿到的就是这张表。
    /// 可证伪：把 `fault` 里任一分支的码值或文案改掉 ⇒ 对应断言转红（真机抓包复核后要改也
    ///   只能改这一处，改完本测试必然转红提醒对账）。
    #[test]
    fn reject_codes_come_from_one_table() {
        let table = [
            (Reject::BadInstance, 708, "Invalid InstanceID"),
            (Reject::BadChannel, 708, "Invalid Channel"),
            (Reject::BadVolume, 402, "Invalid Args"),
            (Reject::BadUri, 707, "Invalid CurrentURI"),
            (Reject::NoTransition, 701, "Transition not available"),
            (Reject::BadSeekMode, 711, "Seek mode not supported"),
            (Reject::BadSeekTarget, 712, "Illegal seek target"),
            (Reject::TransportGone, 501, "Action failed"),
        ];
        for (reject, code, text) in table {
            assert_eq!(reject.fault(), (code, text));
            assert_eq!(reject.code(), code, "故障码必须与故障串同源");
        }
    }

    /// 判据：URI 接受面 = http/https 方案 **且** 主机不是本机——`file:` 一类方案、
    ///   `127.0.0.0/8`（含 `127.1` / `0177.0.0.1` 缩写）、`localhost`（含尾点形态）、
    ///   `[::1]`、Windows 下等同回环的 **0/8 全段**（`0.0.0.0`、`0.1.2.3`）与 `[::]`、
    ///   IPv4 映射与 IPv4 兼容形态（`[::ffff:127.0.0.1]`、`[::7f00:1]`）全部拒；
    ///   方案名与主机名的大小写混排不改变判定；局域网地址与主机名的 http(s) 放行。
    /// 可证伪：把方案判定放宽成「含 `://` 即放行」⇒ 前四条转红；把回环比对换成「首段是否
    ///   等于 127」⇒ `[::1]` 与 `0177.0.0.1` 两条转红；把数字形态的解析失败改成放行 ⇒
    ///   缩写回环那条转红；把 `eq_ignore_ascii_case` 换成大小写敏感比较 ⇒ 大写方案两条
    ///   转红；把 0/8 段拒收退化成 `is_unspecified` 等值 ⇒ `0.1.2.3` 那条转红。
    #[test]
    fn uri_gate_covers_every_loopback_shape() {
        for bad in [
            "file:///C:/x",
            "ftp://192.168.7.9/a.mp3",
            "smb://nas/share/a.mp3",
            "res:///C:/Users/me/Music/a.mp3",
            "192.168.7.9:8000/a.mp3",
            "http://127.0.0.1:9999/a.mp3",
            "http://127.1/",
            "http://0177.0.0.1/a.mp3",
            "http://0.0.0.0:8080/a.mp3",
            "http://0.1.2.3/a.mp3",
            "http://localhost:8000/a.mp3",
            "http://LocalHost./a.mp3",
            "HTTP://127.0.0.1/x",
            "HtTp://Localhost./a.mp3",
            "http://[::1]/a.mp3",
            "http://[0:0:0:0:0:0:1]:9999/",
            "http://[::]/a.mp3",
            "http://[::ffff:127.0.0.1]/a.mp3",
            "http://[::7f00:1]/a.mp3",
            "http://",
            "http:///a.mp3",
            "http://[::1",
        ] {
            assert!(!uri_allowed(bad), "越面 URI 必须拒: {bad}");
        }
        for ok in [
            "http://192.168.7.9:10000/a.mp3",
            "https://example.com/a.mp3",
            "HTTPS://192.168.7.9/a.mp3",
            "https://10.0.0.5/x.flac",
            "http://nas.local:8080/stream/1",
            "http://user:pw@192.168.7.9/a.mp3",
            "http://192.168.7.9/a.mp3?sig=1#t=2",
        ] {
            assert!(uri_allowed(ok), "局域网 http(s) 源不得被误拒: {ok}");
        }
    }

    /// 判据：越面 URI 在**两条消费腿**都出 707 且状态零变化——`SetAVTransportURI` 腿不装、
    ///   不推 `seq`、不把 URI 写进状态变量；`Play` 的重推腿对表里的历史值同样拒（历史值
    ///   不合今规时 ✗ 不得直接交给渲染腿）。
    /// 可证伪：删掉 `set_uri` 里的校验 ⇒ 首组断言转红（桩会把 `file:` 当正常装载）；
    ///   删掉 `play` 重推支的校验 ⇒ 末条转红（桩回 `Ok`）。
    #[tokio::test(start_paused = true)]
    async fn out_of_scope_uris_are_refused_on_both_consumption_legs() {
        let r = renderer();
        let base = r.seq();
        for bad in [
            "file:///C:/x",
            "http://127.0.0.1:9999/a.mp3",
            "http://[::1]/",
            "http://localhost:8000/a.mp3",
        ] {
            assert_eq!(
                r.set_uri(bad, "").await,
                Err(Reject::BadUri.code()),
                "{bad} 必须按 Invalid CurrentURI 拒掉"
            );
        }
        assert_eq!(state(&r), STATE_NO_MEDIA, "被拒的装载不得改传输态");
        assert_eq!(r.seq(), base, "被拒的动作没有可推的变更");
        assert_eq!(
            r.state_var(ServiceKind::Avt, "AVTransportURI").as_deref(),
            Some(""),
            "越面 URI 不得入表"
        );

        // 放行腿对照：同一段代码路径对合法 URI 必须照常受理。
        r.set_uri("https://192.168.7.9/a.mp3", "")
            .await
            .expect("https 局域网源必须放行");
        assert_eq!(state(&r), STATE_TRANSITIONING);

        // 历史值档：直接把表里的 URI 换成越面值并置成「待重推」，Play 腿必须自己拦住。
        {
            let mut m = r.machine();
            m.uri = "file:///C:/Windows/x.mp3".to_string();
            m.idle = true;
        }
        assert_eq!(
            r.play().await,
            Err(Reject::BadUri.code()),
            "重推腿与装载腿同源受拒"
        );
    }

    /// 判据：`seq` 只在真变更时 ++（事件推送侧靠这个 diff 决定要不要发 `LastChange`）。
    /// 可证伪：把 `commit` 改成无条件 ++、或让重复回灌不判等 ⇒ 中段断言转红。
    #[tokio::test(start_paused = true)]
    async fn seq_advances_only_on_real_change() {
        let r = renderer();
        let base = r.seq();
        r.set_uri("http://192.168.1.9:8000/a.mp3", "")
            .await
            .unwrap();
        assert!(r.seq() > base, "装载必须推进 seq");

        let before = r.seq();
        r.on_mpv_event(MpvEvent::Pause(true));
        assert!(r.seq() > before, "档位变化要推进 seq");
        let before = r.seq();
        r.on_mpv_event(MpvEvent::Pause(true));
        assert_eq!(r.seq(), before, "同值回灌 ✗ 不得推进 seq");
        r.snapshot();
        r.state_var(ServiceKind::Avt, "CurrentTransportState");
        assert_eq!(r.seq(), before, "只读面 ✗ 不得推进 seq");
    }

    /// 判据：播放位置的逐拍漂移 ✗ 不得推进 `seq`——控制点把全量 `LastChange` 的重复推送
    ///   读成「状态又在变」（实测：RCS Volume 每秒一条 ⇒ 连续弹音量通知）；
    ///   位置仍须落账，它是 `GetPositionInfo` 的现读来源。
    /// 可证伪：把 `apply` 的 TimePos 腿恢复成 `changed |=` ⇒ 第一条断言转红；
    ///   整腿删除 ⇒ 第二条断言转红。
    #[tokio::test(start_paused = true)]
    async fn position_ticks_do_not_bump_the_event_seq() {
        let r = renderer();
        r.set_uri("http://192.168.1.9:8000/a.mp3", "")
            .await
            .unwrap();
        r.on_mpv_event(MpvEvent::Idle(false));
        let base = r.seq();
        for t in [1.0, 2.0, 3.0] {
            r.on_mpv_event(MpvEvent::TimePos(Some(t)));
        }
        assert_eq!(r.seq(), base, "位置漂移 ✗ 不得变成事件广播");
        assert_eq!(
            r.state_var(ServiceKind::Avt, "CurrentPosition").as_deref(),
            Some("3"),
            "位置值必须仍在落账"
        );
    }

    /// 判据：装载预置的 `idle=true` ✗ 不得压住起播证据——连续换曲时 `idle-active` 现值
    ///   不变就没有回灌事件（keep-open 占文件实测如此），位置推进本身即「已起播」。
    /// 可证伪：把 idle 支的 `rel_time == 0` 条件删掉 ⇒ 第二条断言转红。
    #[tokio::test(start_paused = true)]
    async fn stale_idle_yields_to_advancing_position() {
        let r = renderer();
        r.set_uri("http://192.168.1.9:8000/a.mp3", "")
            .await
            .unwrap();
        r.on_mpv_event(MpvEvent::Idle(true));
        r.on_mpv_event(MpvEvent::TimePos(Some(7.0)));
        assert_eq!(
            state(&r),
            STATE_PLAYING,
            "位置在推进 ⇒ 陈旧 idle 不得压住 PLAYING"
        );
        r.on_mpv_event(MpvEvent::TimePos(Some(0.0)));
        assert_eq!(
            state(&r),
            STATE_STOPPED,
            "位置回到 0 且 idle 在场时仍报 STOPPED"
        );
    }

    /// 判据：状态变量键名口径——两套传输状态拼写都必须命中同一现值，未声明的键回 `None`
    ///   （由分发侧按「未声明」出码）。
    /// ✓ CM 的 `SinkProtocolInfo` 必须逐字等于 `scpd::CM_SINK_PROTOCOL_INFO`（本模块只转读），
    ///   ✗ 不得在测试里另抄一份协议串清单当夹具（那是第四份副本）。
    /// 可证伪：删掉 CM 的转读支 ⇒ 那条转红；把未知键改成回落空串 ⇒ `None` 断言转红。
    /// ⚠ 换成同文本的自造清单不会红——本测钉的是**来源**（转读那一个常量），清单取值由
    ///   `scpd` 侧的字面量用例钉。
    #[tokio::test(start_paused = true)]
    async fn state_var_key_names_stay_single_sourced() {
        let r = renderer();
        r.set_uri("http://192.168.1.9:8000/a.mp3", "<dc:title>A</dc:title>")
            .await
            .unwrap();
        assert_eq!(state(&r), STATE_TRANSITIONING);
        assert_eq!(
            r.state_var(ServiceKind::Avt, "TransportState").as_deref(),
            Some(STATE_TRANSITIONING),
            "别名支必须与主支同值"
        );
        assert_eq!(
            r.state_var(ServiceKind::Avt, "CurrentAVTransportURI")
                .as_deref(),
            r.state_var(ServiceKind::Avt, "AVTransportURI").as_deref()
        );
        assert_eq!(
            r.state_var(ServiceKind::Avt, "CurrentURIMetaData")
                .as_deref(),
            Some("<dc:title>A</dc:title>")
        );
        let sink_cm = r.state_var(ServiceKind::Cm, "SinkProtocolInfo");
        let sink_ref = Some(scpd::CM_SINK_PROTOCOL_INFO);
        assert_eq!(
            sink_cm.as_deref(),
            sink_ref,
            "CM 的 sink 档必须逐字等于模板侧常量"
        );
        let sink_avt = r.state_var(ServiceKind::Avt, "SinkProtocolInfo");
        assert_eq!(sink_avt, None, "AVT 模板未声明该量，跨服务 ✗ 不得命中");
        assert_eq!(
            r.state_var(ServiceKind::Rc, "VolumeDB"),
            None,
            "未声明的键回 None"
        );
        // 键名归属只对账模板文本本身（✗ 不在测试里重抄一份清单）。
        assert!(scpd::CM_SCPD_XML.contains(">SinkProtocolInfo<"));
        assert!(!scpd::AVT_SCPD_XML.contains("SinkProtocolInfo"));
        assert_eq!(
            r.state_var(ServiceKind::Cm, "CurrentConnectionIDs")
                .as_deref(),
            Some("0")
        );
        assert_eq!(
            r.state_var(ServiceKind::Rc, "MaxVolume").as_deref(),
            Some("100")
        );
    }

    /// 判据：兜底窗口与事件节拍的常量同源——窗口长度只取 `limits::AUTOPLAY_FALLBACK_MS`，
    ///   提前 500ms 不动、到点才动。
    /// 可证伪：把实现里的 sleep 时长写成 `2000` ⇒ 第一条断言转红；写成 `3000` 或干脆删掉
    ///   收口腿 ⇒ 第二条转红（两个方向都会红，故 ✗ 不会因「约数巧合」蒙过）。
    #[tokio::test(start_paused = true)]
    async fn fallback_window_reads_the_shared_constant() {
        let r = renderer();
        load(&r, "http://192.168.1.9:8000/a.mp3").await;
        tokio::time::advance(Duration::from_millis(2000)).await;
        settle().await;
        assert_eq!(
            state(&r),
            STATE_TRANSITIONING,
            "窗口是 2500ms 常量，✗ 不是约数 2s"
        );
        assert!(
            !r.edit(|m| (m.auto_played, false)),
            "2000ms 处 ✗ 不得代按播放"
        );
        tokio::time::advance(Duration::from_millis(500)).await;
        settle().await;
        assert_eq!(state(&r), STATE_STOPPED);
        assert!(r.edit(|m| (m.auto_played, false)));
    }

    /// 判据：`snapshot` 是界面与 `LastChange` 的同源载荷（含音量/静音），且来源列由 HTTP 侧
    ///   写入、清空腿一起清掉。
    /// 可证伪：把 `snapshot` 少带一个字段、或让空 URI 的清空腿漏 `source` ⇒ 转红。
    #[tokio::test(start_paused = true)]
    async fn snapshot_carries_the_whole_surface() {
        let r = renderer();
        r.set_source(Some("192.168.1.23:51234".to_string()));
        r.set_uri("http://192.168.1.9:8000/a.mp3", "")
            .await
            .unwrap();
        r.on_mpv_event(MpvEvent::Idle(false));
        r.on_mpv_event(MpvEvent::Pause(false));
        r.on_mpv_event(MpvEvent::TimePos(Some(9.9)));
        r.on_mpv_event(MpvEvent::Duration(Some(180.0)));
        let snap = r.snapshot();
        assert_eq!(snap.state, STATE_PLAYING);
        assert_eq!(snap.title.as_deref(), Some("a.mp3"));
        assert_eq!(snap.source.as_deref(), Some("192.168.1.23:51234"));
        assert_eq!(
            (snap.rel_time, snap.duration),
            (9, 180),
            "进度按无符号整秒给出"
        );
        assert_eq!(snap.volume, 100);
        assert!(!snap.mute);
        r.set_uri("", "").await.unwrap();
        let cleared = r.snapshot();
        assert_eq!(cleared.source, None, "清空必须连来源一起清");
        assert_eq!(cleared.rel_time, 0);
        assert_eq!(cleared.title, None);
    }

    /// 判据：时长与标题的边界换算不得越界 panic——超 99 小时的时长照进小时位，
    ///   超长标题按**字符**截断（CJK 标题按字节截会 panic 在多字节边界）。
    /// 可证伪：把 `clock_text` 的整除换成取模、或把截断换成 `&text[..N]` 字节切片 ⇒ 转红。
    #[test]
    fn clock_and_title_edges_stay_in_range() {
        assert_eq!(clock_text(0), "00:00:00");
        assert_eq!(clock_text(3661), "01:01:01");
        assert_eq!(clock_text(360_000), "100:00:00");
        let long = "中".repeat(MAX_TITLE_CHARS + 40);
        let clamped = clamp_title(&long);
        assert_eq!(clamped.chars().count(), MAX_TITLE_CHARS);
        assert_eq!(
            uri_label("file:///D:/music/%E5%81%8F%E7%88%B1.mp3"),
            "%E5%81%8F%E7%88%B1.mp3"
        );
        assert_eq!(uri_label("http://10.0.0.5:1900/"), "10.0.0.5");
        assert_eq!(uri_label("http://10.0.0.5:1900"), "10.0.0.5");
    }
}
