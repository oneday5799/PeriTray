//! 局域网控制的会话认证：内存访问码、Cookie 会话、CSRF 与失败预算。
//!
//! 依赖：`model::{LanError, Limits}`（错误码与限额的唯一来源）、`code_store::Stored`
//!   （访问码模式口径的磁盘形态，判据见该模块文件头）、`base64`、`getrandom`
//! 提供：`Clock` / `MonotonicClock` / `AuthManager` / `Session` / `AuthLimits` /
//!       `SESSION_COOKIE` / `CSRF_HEADER` / `constant_time_eq`
//!
//! ✗ 会话 token 与 CSRF 只许活在内存：永不落盘、不进任何级别的日志、不进事件 payload、
//!   不进 `Debug`/`Display` 实现。
//! ✗ 访问码同样不进日志、不进事件载荷；唯一例外是**用户自定义的那一枚**按
//!   `data/lan_code.txt` 落盘（用户要求跨重启记住它）。
//! 依据：会话与 CSRF 落盘对本服务毫无价值（换代即换认证器，旧 Cookie 在新代上不存在），
//!   却凭空多出一条与本服务生命周期无关的读取路径；`Debug` 一旦存在，`{x:?}` 形态的调试
//!   输出就能把秘密顺手带进日志——所以本文件的 `AuthManager` / `Session` 刻意不 derive `Debug`。
//! 位置：秘密的内存侧唯一持有者在本文件，`model::LanError` 只带码与已本地化文案；
//!   落盘那一档的唯一读写点在 `lan_control::code_store`。
//!
//! ✓ 死代码豁免逐条挂（口径同 `model` 文件头）：只挂**该项在生产编译图里确实没有消费点**的
//!   条目，✗ 不得改成整文件豁免。
//!   位置：加/留豁免的判据 = 摘掉它跑一次 `cargo check`——不转警告就说明已被消费，豁免要摘。

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use crate::lan_control::code_store::{is_valid_code, Stored};
use crate::lan_control::model::{LanError, Limits};

// ── 对外常量 ────────────────────────────────────────────

/// 会话 Cookie 名。
/// ✓ 端点层与前端只能引用这里。
/// ✗ 不得各写字面量（改名会留下第二份口径）。
pub const SESSION_COOKIE: &str = "peritray_lan_session";

/// 写请求的 CSRF 头名（HTTP 头名大小写不敏感，此处存小写形态供按名取值）。
pub const CSRF_HEADER: &str = "x-peritray-csrf";

/// 访问码随机段长度 = 12 字节。
/// 依据：URL-safe Base64 无填充下 12 字节恰好编码成 ⌈12×4/3⌉ = 16 字符（规格 §5 的「16 字符」
///   即由此来）；96 bit 熵配全局 30 次/60s ≈ 0.5 次/秒的尝试上限，穷举半键空间需
///   2^95 / 0.5 / 3.15e7 ≈ 2.5e21 年，量级上不可能在会话期限内完成。
const ACCESS_CODE_BYTES: usize = 12;

/// 会话 token 与 CSRF 各自的随机段长度 = 32 字节（编码后 43 字符）。
/// 依据：规格 §5「会话与 CSRF 各 32 个随机字节」；256 bit 是「同一次抽取切两段」的整数字节线。
const SECRET_BYTES: usize = 32;

// ── 时钟 ────────────────────────────────────────────────

/// 期限与窗口判定的时钟抽象。✓ 生产走 `MonotonicClock`、测试走注入的假时钟，
/// ✗ 不得用 `std::thread::sleep` 让测试通过（慢、抖动、且测不出「拨表」这一类缺陷）。
pub trait Clock: Send + Sync {
    fn now_ms(&self) -> u64;
}

/// 生产时钟：以首次调用为原点的进程内单调毫秒。
/// ✗ 不用 `SystemTime`：改系统时间能让 8 小时期限提前到期或无限延长，失败预算的窗口起点
///   同样会被拨表绕过（`Instant` 不受改表影响，是平台事实）。
pub struct MonotonicClock;

impl Clock for MonotonicClock {
    fn now_ms(&self) -> u64 {
        static ORIGIN: OnceLock<Instant> = OnceLock::new();
        let origin = *ORIGIN.get_or_init(Instant::now);
        // u64 毫秒的上界约合 5.8e11 年（u64::MAX / 1000 / 3.15e7），进程寿命内不可能溢出；
        // `unwrap_or(u64::MAX)` 把理论上的换算失败饱和成「时钟极大」⇒ 效果是全部会话按过期
        // 处理（fail-closed 方向），而不是 panic。
        u64::try_from(origin.elapsed().as_millis()).unwrap_or(u64::MAX)
    }
}

// ── 限额 ────────────────────────────────────────────────

/// 认证侧限额的取值快照。
/// ✓ 它只是 `model::Limits` 的一次搬运。
/// ✗ 不得在这里新增限额（新增只能进 `model::Limits`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AuthLimits {
    pub session_ttl_ms: u64,
    pub max_sessions: usize,
    pub per_ip_attempts: u32,
    pub per_ip_window_ms: u64,
    pub global_attempts: u32,
    pub global_window_ms: u64,
    pub max_tracked_peers: usize,
}

impl AuthLimits {
    /// 生产默认值 = 规格 §5 的那张表。
    /// ✓ 逐字段引用 `model::Limits` 常量。
    /// ✗ 不得在此重抄数值（两处同一数字必然改一半）。
    /// 位置：本函数是「限额常量 → 认证参数」的唯一搬运点。
    pub fn production() -> Self {
        Self {
            session_ttl_ms: Limits::SESSION_TTL_MS,
            max_sessions: Limits::MAX_SESSIONS,
            per_ip_attempts: Limits::PER_IP_ATTEMPTS,
            per_ip_window_ms: Limits::WINDOW_MS,
            global_attempts: Limits::GLOBAL_ATTEMPTS,
            // 规格 §5 的两档窗口同为 60 秒 ⇒ 同一个常量；真要分开得先在 `Limits` 加一枚。
            global_window_ms: Limits::WINDOW_MS,
            max_tracked_peers: Limits::MAX_TRACKED_PEERS,
        }
    }

    /// 测试用取值：TTL 从生产的 8 小时缩到 60 秒、会话数 3、全局档 20 次、账本 3 项，
    /// 配合假时钟快进。
    /// ⚠ 它与生产档共享的是窗口两档（60_000 = `Limits::WINDOW_MS`）与 per_ip_attempts
    ///   （直接引用生产常量），期限/会话数/账本档位是刻意改小的。
    /// ✗ 不得拿它当生产默认值用。
    #[cfg(test)]
    pub fn test_default() -> Self {
        Self {
            session_ttl_ms: 60_000,
            max_sessions: 3,
            per_ip_attempts: Limits::PER_IP_ATTEMPTS,
            per_ip_window_ms: 60_000,
            global_attempts: 20,
            global_window_ms: 60_000,
            max_tracked_peers: 3,
        }
    }
}

// ── 会话与预算的内部形态 ────────────────────────────────

/// 一次成功登录的结果（端点层据此设 Cookie 与回 csrf_token）。
/// ✗ 不 derive `Debug`：本结构同时装着 token 与 csrf，`{:?}` 就是双秘密外泄通道。
/// ✓ 绝对期限只在创建时算一次。
/// ✗ 任何后续校验不得改写 `expires_at_ms`（不滑动）。
#[derive(Clone)]
pub struct Session {
    pub token: String,
    pub csrf: String,
    /// 登录来源 IP 的文本形态，随会话一并带出（`verify` 从 `Slot::peer` 复原）。
    /// ⚠ 本字段只搬运、不消费：来源口径由会话表的 `Slot::peer` 承担（归组与淘汰都读那里）；
    ///   读点出现前先留位，✗ 不得靠删字段消警告。
    #[allow(dead_code)]
    pub peer: String,
    /// ⚠ 本字段只搬运、不消费：过期判定读会话表的同名条目，不回读这里（`verify` / `session_is_live`）；
    ///   读点出现前先留位，✗ 不得靠删字段消警告。
    #[allow(dead_code)]
    pub expires_at_ms: u64,
}

/// 会话表内部条目：`seq` 是插入序号，用于「同期限」时的确定性淘汰。
/// 依据：`HashMap` 迭代顺序不确定，只按 `expires_at_ms` 取最小会让同毫秒登录的淘汰对象
///   随哈希种子变化 ⇒ 既不可复现（测不出来），也可能挤掉本不该挤掉的活跃会话。
struct Slot {
    csrf: String,
    peer: String,
    expires_at_ms: u64,
    seq: u64,
}

/// 一档失败预算：`count` = 本窗已计的失败次数，`start_ms` = 本窗第一跳的时刻。
/// ⚠ 窗口锚在「本窗第一跳」而非滑动最近：滑动窗要保存每次尝试的时刻，单来源基数无上界。
///   代价是固定窗的经典余量——贴着上窗末端 5 次 + 下窗开头 5 次 ⇒ 不足 60 秒内可做 10 次尝试；
///   首版按规格 §5 的「60 秒内最多 5 次」接受该口径（96 bit 熵下这一档余量不影响不可穷举性）。
#[derive(Clone, Copy)]
struct Budget {
    count: u32,
    start_ms: u64,
}

impl Budget {
    /// 本窗是否已过期（过期后计数视为 0，起点跟着下一跳走）。
    /// 依据：`saturating_sub` 兜住假时钟被往回拨的情形——减法回绕会让「未来」的尝试
    ///   被算成远过窗，锁定直接失效。
    fn expired(&self, now: u64, window_ms: u64) -> bool {
        now.saturating_sub(self.start_ms) >= window_ms
    }

    /// 这次尝试是否放行（**只读**：不放行时不做任何写入，见 `AuthManager::try_login` 判据）。
    fn allows(&self, now: u64, max: u32, window_ms: u64) -> bool {
        if self.expired(now, window_ms) {
            return true;
        }
        self.count < max
    }

    /// 记一次失败：过窗则整窗复位，否则计数 +1。
    fn record(&mut self, now: u64, window_ms: u64) {
        if self.expired(now, window_ms) {
            self.count = 1;
            self.start_ms = now;
        } else {
            self.count = self.count.saturating_add(1);
        }
    }
}

// ── 随机源 ──────────────────────────────────────────────

/// 取 `bytes` 个 OS 随机字节。`None` = 随机源不可用。
/// ✓ 失败只能向上表达。
/// ✗ 不得回退到任何可预测值（`Instant` 派生、计数器、`Default`）：访问码被猜到 = 接管本机，
///   会话 token 被猜到 = 冒用会话。
fn random_bytes(bytes: usize) -> Option<Vec<u8>> {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).ok()?;
    Some(buf)
}

/// OS 随机字节 → URL-safe Base64（无填充）。
fn random_url_safe(bytes: usize) -> Option<String> {
    use base64::Engine;
    let raw = random_bytes(bytes)?;
    Some(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw))
}

/// 随机访问码的唯一发码出口（`AuthManager::from_stored` 的回落腿与命令层的换码腿都用它）。
/// ✓ 全仓只许经本函数取随机码。
/// ✗ 不得在调用点再写一份 `random_url_safe(ACCESS_CODE_BYTES)`（两处各写必然改一半长度档）。
/// 位置：段长 `ACCESS_CODE_BYTES` 的口径只在本文件出现，`code_store::is_valid_code` 的上界
///   与它同源（依据见该函数）。
pub(crate) fn new_access_code() -> Option<String> {
    random_url_safe(ACCESS_CODE_BYTES)
}

/// 一次抽取切出会话 token 与 CSRF（规格 §5 的「各 32 字节同源」= 同一趟随机源）。
fn mint_pair() -> Option<(String, String)> {
    use base64::Engine;
    let raw = random_bytes(SECRET_BYTES * 2)?;
    let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    Some((
        engine.encode(&raw[..SECRET_BYTES]),
        engine.encode(&raw[SECRET_BYTES..]),
    ))
}

/// 常量时间比较：先比长度，再逐字节 OR 累加。
/// ✓ 逐字节段不得提前返回——短路会把「第几字节开始不同」泄露成响应时间差。
/// 依据：访问码只有 16 字符（96 bit，低熵到「比较耗时」这一信号有意义），会话 token 是
///   256 bit 随机（按 HashMap 取键，时序榨不出可用信号，见 `verify` 依据）。
/// 位置：本函数是全仓唯一口令比较实现，认证与 CSRF 两条腿都走它。
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

// ── 认证管理器 ──────────────────────────────────────────

/// 访问码 + 会话表 + 失败预算，全部只在内存。
/// ✗ 不 derive `Debug`（`access_code` 字段是口令本体）。
/// ✗ 不得把本类型或其字段序列化。
pub struct AuthManager {
    opts: AuthLimits,
    clock: Arc<dyn Clock>,
    /// `None` = 本代没有可展示的码：随机源不可用（fail-closed，见 `try_login`）或无码档。
    access_code: Option<String>,
    /// 无码档执行态：真 = 任何输入都放行。✓ 只能由 `from_stored` / `set_open` /
    ///   `set_access_code` 改，✗ 不得有第二个写手，也不得成为档位的对外读数来源
    ///   （对外一律现算自 `data/lan_code.txt`，判据见 `code_store` 文件头）。
    open: bool,
    /// token → 会话条目。
    sessions: HashMap<String, Slot>,
    /// 会话插入序号源（淘汰的次级键，见 `Slot::seq`）。
    seq: u64,
    /// 来源 → 失败预算；基数上界 = `max_tracked_peers`。
    peers: HashMap<String, Budget>,
    /// 跨来源的全局失败预算（单计数器 + 窗口起点）。
    global: Budget,
}

impl AuthManager {
    /// 由磁盘形态装配认证器：`Stored` 的三档 = 认证器的三种门禁（模式口径见 `code_store` 文件头）。
    /// ✓ 三档装配完成即可登录或明确无门禁：不留「服务在跑却谁都进不来」的窗口，也不留
    ///   「说不需要码却还拦一道」的窗口。
    /// ✓ 收到**非空但非法**的码按「无码」处理（忽略它、回落随机码）。
    /// 依据：`code_store::load_at` 已挡一道，这里是第二道防线——将来新增的构造点绕过那层兜底时，
    ///   装进认证器的会是一枚谁都配不上的码（服务在跑却无人能登录）。
    ///   回落随机不会放大风险：随机码本来就是未记住时的生效档。
    /// ✓ 无码档不预取随机码：那枚码在这一档永远用不上，装了只会被 `access_code` 捞上屏，
    ///   界面就出现「说不需要访问码、却给着一枚码」的自相矛盾。
    /// 位置：内存侧「用哪一枚码 / 要不要码」的唯一决策点；生产建认证器只经本函数
    ///   （判据见 `new`）。
    pub fn from_stored(opts: AuthLimits, clock: Arc<dyn Clock>, stored: Stored) -> Self {
        let code = stored.code().filter(|c| is_valid_code(c));
        let open = matches!(stored, Stored::Open);
        let access_code = if open {
            None
        } else {
            code.map(str::to_string).or_else(new_access_code)
        };
        Self {
            open,
            access_code,
            opts,
            clock,
            sessions: HashMap::new(),
            seq: 0,
            peers: HashMap::new(),
            global: Budget {
                count: 0,
                start_ms: 0,
            },
        }
    }

    /// 随机档的薄壳，等价于 `from_stored(opts, clock, Stored::Random)`。
    /// ✓ 只给测试用：生产侧建认证器必须走 `from_stored` 并交出读盘结果。
    /// 依据：`data/lan_code.txt` 里那枚码只有在 `runtime::start` 那一趟读得到，生产若还能
    ///   用「不带码」的构造点起服务，「记住自定义码」就会在这条路上静默失效——把它做成
    ///   仅测试可见的构造点是结构约束，比注释提醒可靠。
    #[cfg(test)]
    pub fn new(opts: AuthLimits, clock: Arc<dyn Clock>) -> Self {
        Self::from_stored(opts, clock, Stored::Random)
    }

    #[allow(dead_code)]
    pub fn limits(&self) -> AuthLimits {
        self.opts
    }

    /// 当前访问码。✓ 只由本机命令调用（设置页展示/复制）。
    /// ⚠ 空串 = 「本代没有可展示的码」的两档同形：随机源不可用、无码档。调用方必须按空串走
    ///   失败/无码分支，✗ 不得把空串当合法码上屏（前一档任何输入都配不上它，界面却会显示成
    ///   「码是空的」；后一档根本没有码可展示）。
    /// 位置：档位与空串的区分口径在 `commands.rs::get_lan_control_access_code`（读档位现算自文件），
    ///   ✗ 不得在此再造一枚布尔返回值。
    pub fn access_code(&self) -> String {
        self.access_code.clone().unwrap_or_default()
    }

    /// 本代是否要求访问码：登录页引导载荷 `code_required` 的唯一来源。
    /// ✓ 读内存而不读盘：真正判定登录的是内存里的 `open` 位（见 `try_login`），引导载荷必须与
    ///   **同一份**执行态一致——答「磁盘此刻写着什么」会让页面按无码渲染、提交却被要码（或反之）。
    /// 依据：文件 → 内存只在起服务与本机写命令两条腿上同步，端点层自己读盘既是纪律 6 禁的磁盘腿、
    ///   又给档位开出第二个口径（判据见 `code_store` 文件头）。
    /// 位置：本字段的唯一读取端；✗ 不得为它加 setter 之外的第二个写手（判据见 `open` 字段）。
    pub fn code_required(&self) -> bool {
        !self.open
    }

    /// 切入无码档：摘掉门禁并清空内存码，**不撤销会话**。
    /// ✓ 清空码而不是留着：那枚码在这档不再有对应关系，留着就会经 `access_code` 上屏，
    ///   与「不需要访问码」的档位读数互相打脸（取向同 `from_stored` 的无码档不预取码）。
    /// ✓ 不撤会话：无码档是把门禁**放宽**，没有「秘密已变更」需要撤销；反方向（从无码档装回一枚
    ///   码）走 `set_access_code`，那一腿必撤会话。
    /// 依据：撤会话会让正在推流的远端页面掉线，而用户此刻的动作是「别问我要码」，不是「踢人」。
    /// 位置：本档位的唯一内存侧写手之一（另两枚 = `from_stored` 与 `set_access_code`）。
    pub fn set_open(&mut self) {
        self.open = true;
        self.access_code = None;
    }

    /// 装入指定访问码（`None` = 现取随机）并**撤销全部会话**，同时退出无码档。
    /// ✓ 换码与撤会话必须在同一个动作里做完：只换码不撤会话，旧 token 仍能继续控制本机，
    ///   「换访问码」这个用户意图就成了假承诺（用户换码的原因恰恰是怀疑码已泄露）。
    /// ✓ 从无码档回到要码档同样落在本函数：那一档的旧会话是「没有口令」时拿到的，口令一装上去，
    ///   不撤销就等于把新门禁绕过去（判据同「换码必撤会话」）。
    /// ✓ 失败预算**不随之清零**：换的是口令，与「谁在爆破」无关，清账等于给攻击者
    ///   一条借用户之手重置锁定的通道。
    /// ✓ `None` 档取不到随机码时，既有码、无码档标记与既有会话一律不动并回 `None`（依据同
    ///   `access_code` 的空串信号：先赋值后判失败会留下「码变空 + 全员被踢」，
    ///   重启前无人能再登录）。
    /// 位置：「换码必撤会话」的唯一实现点；`Some` 档不判合法性——校验只有两处口径
    ///   （命令层入参、`from_stored` 的读盘兜底），✗ 不得在本函数抄第三份。
    pub fn set_access_code(&mut self, next: Option<String>) -> Option<String> {
        let code = match next {
            Some(code) => code,
            None => new_access_code()?,
        };
        self.open = false;
        self.access_code = Some(code.clone());
        self.revoke_all();
        Some(code)
    }

    /// 换发随机访问码 = `set_access_code(None)` 的薄壳（契约不变：失败回空串 `String`）。
    /// ✓ 只给测试用：生产侧换码一律走 `Supervisor::set_access_code`，随机档由命令层显式
    ///   `auth::new_access_code()` 拿到码、落盘成功后再交 `Some`（顺序判据在
    ///   `commands.rs::reset_lan_control_access_code` 头上）。
    /// 依据：命令层改造后本方法只剩测试引用，`#[cfg(test)]` 让「生产不得忽略落盘直接换码」
    ///   由编译期挡住，而不是靠 dead-code lint 的事后提醒。
    #[cfg(test)]
    pub fn rotate_access_code(&mut self) -> String {
        self.set_access_code(None).unwrap_or_default()
    }

    /// 口令校验 + 建会话。
    /// ✓ 判定顺序固定为「账本容量 → 失败预算 → 口令比较」：锁定期内**正确**的访问码也不得
    ///   放行，否则预算退化成「窗口一复位就免检送一次口令比对」。
    /// ✓ 被预算或账本容量挡下的尝试不计入任何计数器。
    /// 依据：挡下的尝试根本没做口令比对，计进去只会让已被锁定的来源继续吃掉全局额度，
    ///   把别的来源一起锁死（放大成跨来源拒绝服务）。
    /// ✓ 成功登录同样**不洗白**已记录的失败次数（见 `Budget::record` 的窗口复位口径）。
    /// 依据：能成功说明口令已知，但已知口令的人可以在锁定前反复「成功」把预算抹平，
    ///   让 5 次/60s 上限只对「猜错的人」生效——合法用户误触的解锁走窗口自然过期，代价 ≤ 60 秒。
    /// ✓ 本函数会在调用方的持锁区执行，随机段须在取锁前预取。
    /// 依据：纪律 1（持锁区只能做纯内存操作）按结构约束豁免与否，不按耗时。
    /// ✓ 无码档只摘掉「口令比较」这一环：账本容量、失败预算、会话上限与建会话链一律照跑，
    ///   ✗ 不得为无码档新开一条早退链（新开一条就等于给放宽门禁顺带放宽与会话有关的三道约束）。
    /// 位置：本判据只在 dispatch / 端点接线处消费，调用点不重复。
    pub fn try_login(&mut self, peer: &str, code: &str) -> Result<Session, LanError> {
        let now = self.clock.now_ms();
        self.reap_expired(now);
        if !self.peers.contains_key(peer) && self.peers.len() >= self.opts.max_tracked_peers {
            self.prune_peers(now);
            // 清完过期项仍满 ⇒ 拒绝**新来源**（✗ 不是清活跃预算：清空等于给攻击者
            // 「刷一批新 IP 就能重置锁定」的通道）。
            if self.peers.len() >= self.opts.max_tracked_peers {
                return Err(LanError::new("rate-limited"));
            }
        }
        let blocked_by_peer = match self.peers.get(peer) {
            Some(b) => !b.allows(now, self.opts.per_ip_attempts, self.opts.per_ip_window_ms),
            None => false,
        };
        let blocked_globally =
            !self
                .global
                .allows(now, self.opts.global_attempts, self.opts.global_window_ms);
        if blocked_by_peer || blocked_globally {
            return Err(LanError::new("rate-limited"));
        }
        let passed = if self.open {
            // 无码档：任何输入（含空串）都放行，随机源是否可用与登录无关。
            // ✓ 仍排在预算与账本容量之后：那两档管的是「同一来源反复尝试」与「名额耗尽」，
            //   与口令无关，放宽门禁不放宽它们（判据见 `open` 字段）。
            // ✓ 建会话链一律共用下面的 `mint_pair` 与容量档，✗ 不得在无码档另写一份插会话逻辑。
            true
        } else {
            match self.access_code.as_deref() {
                // 随机源不可用：既不建会话也不计失败（这不是口令错误，计进去会把用户锁在门外）。
                // ✓ 刻意落 `busy`（状态码映射后是 429「暂时不可用、可重试」）：
                // ✗ 不得落 401——
                //   那一档的契约语义是「访问码不对」，前端据此烧进失败预算并清本地凭证，
                //   把服务端随机源故障报成用户错。`mint_pair` 失败支同一归属。
                None => return Err(LanError::new("busy")),
                Some(want) => constant_time_eq(code.as_bytes(), want.as_bytes()),
            }
        };
        if !passed {
            self.record_failure(peer, now);
            return Err(LanError::new("unauthorized"));
        }
        let Some((token, csrf)) = mint_pair() else {
            return Err(LanError::new("busy"));
        };
        // ✓ `max_sessions` 为 0 时没有建会话额度，必须按 `busy` 拒绝：空表上淘汰无对象，
        //   ✗ 不拦就会插出越过上限的第一条会话。
        // 依据：字段全 pub，接线层可从配置构造出 0 档；生产常量 `Limits::MAX_SESSIONS = 16`
        //   不可达此分支。
        if self.opts.max_sessions == 0 {
            return Err(LanError::new("busy"));
        }
        if self.sessions.len() >= self.opts.max_sessions {
            self.evict_coldest();
        }
        self.seq = self.seq.wrapping_add(1);
        let expires_at_ms = now.saturating_add(self.opts.session_ttl_ms);
        self.sessions.insert(
            token.clone(),
            Slot {
                csrf: csrf.clone(),
                peer: peer.to_string(),
                expires_at_ms,
                seq: self.seq,
            },
        );
        Ok(Session {
            token,
            csrf,
            peer: peer.to_string(),
            expires_at_ms,
        })
    }

    /// 校验「Cookie 里的 token + 头里的 CSRF」。
    /// ✓ token 按 `HashMap` 取键（256 bit 随机，时序榨不出信号），CSRF 必须走
    ///   `constant_time_eq`——它是浏览器侧另存的一份副本，比对失败即「跨站请求没带对东西」。
    /// ✓ `now_required = true` 时按当前时钟复核绝对期限：SSE 长连接存活期间每次都要判，
    ///   只在握手判一次会让期限对已建立的连接形同虚设。
    /// ⚠ `now_required = false` 只跳过期复核，存在性与 CSRF 照判；认证判定路径
    ///   ✗ 不得传 false（首版无合法消费点，接线时若确无需要连同该参数一并回收）。
    /// 位置：写通道端点的 CSRF 成对判定唯一落点在 `server`（命令与退出登录两支），
    ///   门里那一档只用 `session_is_live`。
    pub fn verify(&self, token: &str, csrf: &str, now_required: bool) -> Option<Session> {
        let slot = self.sessions.get(token)?;
        if !constant_time_eq(csrf.as_bytes(), slot.csrf.as_bytes()) {
            return None;
        }
        if now_required && self.clock.now_ms() >= slot.expires_at_ms {
            return None;
        }
        Some(Session {
            token: token.to_string(),
            csrf: slot.csrf.clone(),
            peer: slot.peer.clone(),
            expires_at_ms: slot.expires_at_ms,
        })
    }

    /// 判据：只回答「这个 token 现在还是一个活会话」——存在性 + 按当前时钟复核绝对期限。
    /// ✓ 不比对 CSRF：它服务的正是「带不了自定义头的那两档」（顶层导航、`EventSource`）。
    /// ✗ 不得返回 `Session`：返回 bool 是为了让这两档拿不到 CSRF 秘密——返回 `Session` 就等于
    ///   把秘密递到只做了存在性判定的调用点手上。
    /// ✓ 期限每次调用都按当前时钟复核（口径同 `verify` 的 `now_required = true` 那一支）。
    /// 依据：Cookie 是 `HttpOnly + SameSite=Strict`（规格 §7），跨站请求根本不带它 ⇒
    ///   这两档的跨站伪造面由 SameSite 挡，CSRF 头那一档留给写通道。
    /// ⚠ 同站 ≠ 同源：SameSite 的站点键是 scheme + host、**不含端口**，故本机其他端口上的页面
    ///   属同站、Cookie 会随行 —— 跨端口那一档由 `network` 的 Origin / Host 精确匹配兜住。
    /// ✗ 不得把 SameSite 当同源隔离用（它连端口都不参与判定）。
    /// ✗ 调用点不得自建会话表、手解期限字段或内联比对——存在性与期限两条腿都只在原语里判。
    /// 位置：会话存在性与期限的唯一判定仍在本文件，调用点只**选原语**。
    pub fn session_is_live(&self, token: &str) -> bool {
        let Some(slot) = self.sessions.get(token) else {
            return false;
        };
        self.clock.now_ms() < slot.expires_at_ms
    }

    /// 判据：给「已认证但只带着 Cookie 回来的浏览器」取回它会话的 CSRF——只在会话活着时给，
    ///   存在性与期限两条腿**一律走 `session_is_live`**（到期那一瞬即 `None`）。
    /// 依据：协议 §7 把 CSRF 的发放点定在 bootstrap 与 session 成功响应两处；页面重载后只带
    ///   Cookie，而 `verify` 的入参就要 CSRF ⇒ 走 `verify` 是循环。
    ///   ✗ 不得在这里另写一遍期限比较（会话期限就变成两把尺），
    ///   ✗ 也不得并进 `session_is_live`：
    ///   那枚返回 bool 的原语正是「token-only 那一档拿不到秘密」的防线（判据见它自己的注释）。
    /// 位置：CSRF 的出口只有本函数与 `try_login` 两处，✗ 端点不得自己摸会话表。
    pub fn csrf_for(&self, token: &str) -> Option<String> {
        if !self.session_is_live(token) {
            return None;
        }
        self.sessions.get(token).map(|slot| slot.csrf.clone())
    }

    /// 撤销单个会话（退出登录 / 关闭该会话的 SSE）。
    /// ✓ 只删会话，不动失败预算：撤销是正常收尾动作，与「谁在爆破」无关。
    pub fn revoke(&mut self, token: &str) {
        self.sessions.remove(token);
    }

    /// 撤销全部会话（关服务 / 关停序列 / 换访问码）。
    pub fn revoke_all(&mut self) {
        self.sessions.clear();
    }

    /// 此刻仍有效的会话数 = 界面上的「已连接设备数」。
    /// ✓ 必须按当前时钟过滤：过期条目要等下一次登录或回收动作才从表里掉，直接数表长会把
    ///   已死的会话算成在线设备（界面上的设备数因此永不回落）。
    pub fn alive_count(&self) -> usize {
        let now = self.clock.now_ms();
        self.sessions
            .values()
            .filter(|s| now < s.expires_at_ms)
            .count()
    }

    // ── 内部动作 ────────────────────────────────────────────

    /// 记一次失败：来源档与全局档同时进账。
    fn record_failure(&mut self, peer: &str, now: u64) {
        let entry = self.peers.entry(peer.to_string()).or_insert(Budget {
            count: 0,
            start_ms: now,
        });
        entry.record(now, self.opts.per_ip_window_ms);
        self.global.record(now, self.opts.global_window_ms);
    }

    /// 回收已过期会话。
    /// ⚠ 它是**内部卫生**而非对外判定：`verify` 与 `alive_count` 各自按当前时钟过滤，
    ///   漏掉本调用不会让已死会话被当成有效（该面由 `sessions_expire_on_monotonic_clock` 钉）。
    ///   留着的意义是表里不挂死条目 ⇒ 上限档位始终用在「还能用的人」身上。
    fn reap_expired(&mut self, now: u64) {
        self.sessions.retain(|_, slot| now < slot.expires_at_ms);
    }

    /// 回收过期来源档（只掉过窗的，活跃预算一条不动）。
    fn prune_peers(&mut self, now: u64) {
        let window = self.opts.per_ip_window_ms;
        self.peers.retain(|_, budget| !budget.expired(now, window));
    }

    /// 淘汰「最早到期」的一档会话腾出额度；平手按插入序号取更早的那个。
    /// 依据：绝对期限不滑动 ⇒ 最早到期的就是最没必要留的，且该序在假时钟下确定可复现。
    fn evict_coldest(&mut self) {
        let coldest = self
            .sessions
            .iter()
            .min_by_key(|(_, slot)| (slot.expires_at_ms, slot.seq))
            .map(|(token, _)| token.clone());
        if let Some(token) = coldest {
            self.sessions.remove(&token);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lan_control::model::ERROR_CODES;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// 假时钟：测试里靠改它来判期限与窗口，✗ 不靠睡眠。
    struct FakeClock(AtomicU64);

    impl Clock for FakeClock {
        fn now_ms(&self) -> u64 {
            self.0.load(Ordering::Relaxed)
        }
    }

    fn auth_at(now: Arc<FakeClock>) -> AuthManager {
        AuthManager::new(AuthLimits::test_default(), now)
    }

    fn auth_with(now: Arc<FakeClock>, limits: AuthLimits) -> AuthManager {
        AuthManager::new(limits, now)
    }

    fn clock_at(ms: u64) -> Arc<FakeClock> {
        Arc::new(FakeClock(AtomicU64::new(ms)))
    }

    /// 判据：错码不建会话、达到 5 次后同 IP 第 6 次被限流，60s 后窗口复位。
    #[test]
    fn failed_logins_are_rate_limited_per_source() {
        let now = clock_at(0);
        let mut a = auth_at(now.clone());
        let code = a.access_code();
        for _ in 0..5 {
            assert_eq!(
                a.try_login("192.168.1.50", "0000000000000000")
                    .err()
                    .unwrap()
                    .code,
                "unauthorized"
            );
        }
        assert_eq!(a.sessions.len(), 0, "错码一律不得建会话");
        assert_eq!(
            a.try_login("192.168.1.50", &code).err().unwrap().code,
            "rate-limited",
            "锁定期内正确访问码也不放行"
        );
        assert_eq!(
            a.try_login("192.168.1.51", &code).ok().map(|_| ()),
            Some(()),
            "另一 IP 不受影响"
        );
        now.0.store(61_000, Ordering::Relaxed);
        assert!(a.try_login("192.168.1.50", &code).is_ok());
    }

    /// 判据：会话到期后 `verify` 必须失败（**长连接存活期间也要复核**，不能只在握手校验）。
    #[test]
    fn sessions_expire_on_monotonic_clock() {
        let now = clock_at(1_000);
        let mut a = auth_at(now.clone());
        let code = a.access_code();
        let s = a.try_login("192.168.1.50", &code).unwrap();
        assert!(a.verify(&s.token, &s.csrf, true).is_some());
        now.0
            .store(1_000 + a.limits().session_ttl_ms + 1, Ordering::Relaxed);
        assert!(a.verify(&s.token, &s.csrf, true).is_none());
        assert_eq!(a.alive_count(), 0, "过期会话要计入已连接设备数的回落");
    }

    /// 判据：CSRF 不匹配 ⇒ 拒绝；`revoke_all`（改访问码/关服务）后旧 token 全部失效。
    #[test]
    fn csrf_and_revocation_are_enforced() {
        let now = clock_at(0);
        let mut a = auth_at(now.clone());
        let code = a.access_code();
        let s = a.try_login("192.168.1.50", &code).unwrap();
        assert!(a.verify(&s.token, "wrong", true).is_none());
        a.revoke(&s.token);
        assert!(a.verify(&s.token, &s.csrf, true).is_none());
        let s2 = a.try_login("192.168.1.60", &code).unwrap();
        let _ = a.rotate_access_code();
        assert!(
            a.verify(&s2.token, &s2.csrf, true).is_none(),
            "重置访问码必须撤销全部既有会话"
        );
    }

    /// 判据：`from_stored` 拿到合法存储码 ⇒ 原样装上；拿到非法码或随机档 ⇒ 回落 16 字符随机码，
    ///   两档都必须「装配完成即有码可用」；无码档既不要码也不装码。
    /// ✓ 断言一律 `assert!` + 静态文案：`assert_eq` 失败会把两侧打进 panic 输出，
    ///   两侧里就可能有访问码 ⇒ 码不得进测试日志（口径同 `runtime.rs` 的访问码用例）。
    /// 可证伪：摘掉 `from_stored` 的合法性过滤 ⇒ 非法码那一档转红（装上一枚谁都配不上的码）；
    ///   把回落腿写成 `None` ⇒ 后两档转红；无码档改成「照样 mint 一枚码」⇒ 最后两条转红。
    #[test]
    fn from_stored_maps_the_three_disk_shapes_to_three_gates() {
        let now = clock_at(0);
        let limits = AuthLimits::test_default();
        let stored = AuthManager::from_stored(limits, now.clone(), Stored::Custom("Ab3_-9".into()));
        assert!(stored.access_code() == "Ab3_-9", "记住的码必须原样生效");
        assert!(stored.code_required(), "自定义档要码");
        let dirty = AuthManager::from_stored(limits, now.clone(), Stored::Custom("ab cdef".into()));
        assert!(
            dirty.access_code() != "ab cdef",
            "非法码必须被忽略，不得装进认证器"
        );
        assert!(
            dirty.access_code().len() == 16,
            "忽略非法码后仍要有可用的随机码，不留无码窗口"
        );
        assert!(
            AuthManager::from_stored(limits, now.clone(), Stored::Random)
                .access_code()
                .len()
                == 16,
            "随机档 = 立刻发一枚 16 字符码"
        );
        let open = AuthManager::from_stored(limits, now, Stored::Open);
        assert!(!open.code_required(), "无码档不要码");
        assert!(
            open.access_code().is_empty(),
            "无码档不得留一枚用不上的码等着上屏"
        );
    }

    /// 判据：无码档放行**任何**输入（错码 / 空串都建会话），随机源缺席也照放——那一档没有可比对的
    ///   口令；同源的 `Custom` 档仍逐字比对，空串按口令不符拒绝。
    /// 可证伪：删掉 `try_login` 的 `self.open` 分支 ⇒ 前两档转红（说不需要码却被要码）；把无码档的
    ///   放行改成「码非空才放行」⇒ 空串那档转红（登录页无码档的提交体正是空串）。
    #[test]
    fn open_mode_admits_any_input() {
        let mut a = AuthManager::from_stored(AuthLimits::test_default(), clock_at(0), Stored::Open);
        assert!(a.try_login("192.0.2.1:1", "完全不对的码").is_ok());
        assert!(
            a.try_login("192.0.2.2:2", "").is_ok(),
            "无码档空串必须能登录"
        );
        assert!(a.alive_count() == 2, "放行即建会话，不得只回 Ok");
        let mut pinned = AuthManager::from_stored(
            AuthLimits::test_default(),
            clock_at(0),
            Stored::Custom("Ab3_-9".into()),
        );
        assert!(
            pinned.try_login("192.0.2.3:3", "").is_err(),
            "自定义档的空串仍按口令不符拒绝"
        );
    }

    /// 判据：`set_open` 摘门禁但**不撤会话**；`set_access_code` 装回口令时既撤会话又退回要码档。
    /// 可证伪：给 `set_open` 补一句 `revoke_all()` ⇒ 「放宽门禁不撤销既有授权」那条转红；
    ///   摘掉 `set_access_code` 里的 `self.open = false` ⇒ `code_required` 那条转红
    ///   （装好码却仍对任何人放行）。
    #[test]
    fn entering_open_keeps_sessions_and_installing_a_code_closes_the_gate() {
        let mut a = AuthManager::from_stored(
            AuthLimits::test_default(),
            clock_at(0),
            Stored::Custom("Ab3_-9".into()),
        );
        let s = a.try_login("192.0.2.4:4", "Ab3_-9").unwrap();
        a.set_open();
        assert!(!a.code_required(), "切档后引导载荷要立刻改口");
        assert!(
            a.verify(&s.token, &s.csrf, true).is_some(),
            "放宽门禁不撤销既有授权"
        );
        let back = a.set_access_code(Some("zzzzzz".into()));
        assert!(back.as_deref() == Some("zzzzzz"));
        assert!(a.code_required(), "装回口令必须退回要码档");
        assert!(
            a.verify(&s.token, &s.csrf, true).is_none(),
            "从无码档装回口令必须撤会话，否则新门禁被旧 token 绕过"
        );
    }

    /// 判据：`set_access_code(Some)` 装入指定码并撤销全部既有会话；`None` 档现取随机，
    ///   返回值就是生效码。
    /// 可证伪：删掉本函数里的 `revoke_all()` ⇒ 既有会话那条转红（旧 token 换码后仍能控制本机）。
    #[test]
    fn set_access_code_installs_the_code_and_revokes_sessions() {
        let now = clock_at(0);
        let mut a = auth_at(now);
        let old = a.access_code();
        let s = a.try_login("192.0.2.9:1", &old).unwrap();
        let got = a.set_access_code(Some("custom-1".to_string()));
        assert!(
            got.as_deref() == Some("custom-1"),
            "返回值必须是本次生效的码"
        );
        assert!(a.access_code() == "custom-1", "指定码必须立即生效");
        assert!(
            a.verify(&s.token, &s.csrf, true).is_none(),
            "换码必须撤销既有会话"
        );
        assert!(
            a.try_login("192.0.2.9:1", "custom-1").is_ok(),
            "新码必须立即可登录"
        );
        let random = a.set_access_code(None).expect("随机档必须发得出码");
        assert!(random.len() == 16, "随机档仍是 16 字符");
        assert!(a.access_code() == random, "返回的码就是生效的那一枚");
    }

    /// 判据：访问码是 16 字符 URL-safe 且相邻实例不同（随机源真的在动）。
    #[test]
    fn access_code_shape_and_randomness() {
        let now = clock_at(0);
        let a1 = auth_at(now.clone()).access_code();
        let a2 = auth_at(now).access_code();
        assert_eq!(a1.len(), 16);
        assert!(
            a1.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
            "字符集越界"
        );
        assert_ne!(a1, a2);
    }

    /// 判据：会话 token / CSRF 是 43 字符 URL-safe 且互不相同（同一次抽取切两段也要切开）。
    /// 可证伪：把 `mint_pair` 的两段改成同一段 ⇒ 第二条断言转红；改成各抽 16 字节 ⇒ 长度断言转红。
    #[test]
    fn session_secrets_are_256_bit_url_safe() {
        let now = clock_at(0);
        let mut a = auth_at(now.clone());
        let code = a.access_code();
        let s = a.try_login("192.168.1.50", &code).unwrap();
        let urlsafe = |v: &str| {
            v.len() == 43
                && v.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        };
        assert!(urlsafe(&s.token), "token 必须是 43 字符 URL-safe");
        assert!(urlsafe(&s.csrf), "csrf 必须是 43 字符 URL-safe");
        assert_ne!(s.token, s.csrf);
        assert_ne!(s.token, code);
    }

    /// 判据：`production()` 的七项必须逐字来自 `model::Limits`（单一口径，✗ 不得抄第二份），
    ///   且 `Limits` 本身仍是规格 §5 的那张表。
    /// 可证伪：把 `production()` 里任一字段换成裸数字 ⇒ 第一条断言转红；
    ///   改动 `Limits` 常量而不同步规格 ⇒ 第二条断言转红。
    #[test]
    fn production_limits_come_from_the_single_source() {
        let p = AuthLimits::production();
        assert_eq!(
            p,
            AuthLimits {
                session_ttl_ms: Limits::SESSION_TTL_MS,
                max_sessions: Limits::MAX_SESSIONS,
                per_ip_attempts: Limits::PER_IP_ATTEMPTS,
                per_ip_window_ms: Limits::WINDOW_MS,
                global_attempts: Limits::GLOBAL_ATTEMPTS,
                global_window_ms: Limits::WINDOW_MS,
                max_tracked_peers: Limits::MAX_TRACKED_PEERS,
            },
            "production() 必须搬运 model::Limits，不得出现第二份数值"
        );
        // 规格 §5 的固定参数表（8 小时 / 16 会话 / 5 次与 30 次每 60 秒 / 256 项来源账本）。
        assert_eq!(Limits::SESSION_TTL_MS, 8 * 3600 * 1000);
        assert_eq!(Limits::MAX_SESSIONS, 16);
        assert_eq!(Limits::PER_IP_ATTEMPTS, 5);
        assert_eq!(Limits::GLOBAL_ATTEMPTS, 30);
        assert_eq!(Limits::WINDOW_MS, 60_000);
        assert_eq!(Limits::MAX_TRACKED_PEERS, 256);
    }

    /// 判据：`constant_time_eq` 必须先比长度（长度不等即不等），且差异出现在**任一**位置都判否。
    /// 可证伪：删掉长度闸 ⇒ `b"ab"` vs `b"abc"` 被 zip 截断判等，第 3/4 条断言转红；
    ///   循环体漏掉某一位（如只比首字节）⇒ 中位/末位差异断言转红。
    /// ⚠ 「不短路」是时序性质，机械断言测不出（同一台机器上时间差在噪声之下），
    ///   由函数体的 `diff |=` 累加形态 + 评审兜——✗ 不得把本用例当成时序正确的证明。
    #[test]
    fn constant_time_eq_covers_length_and_every_position() {
        assert!(constant_time_eq(b"abcdefgh", b"abcdefgh"));
        assert!(constant_time_eq(b"", b""));
        assert!(!constant_time_eq(b"ab", b"abc"), "长度闸被删");
        assert!(!constant_time_eq(b"abc", b"ab"));
        assert!(
            !constant_time_eq(b"abcdefgh", b"xbcdefgh"),
            "首位差异必须判否"
        );
        assert!(
            !constant_time_eq(b"abcdefgh", b"abcdefgx"),
            "末位差异必须判否"
        );
        assert!(
            !constant_time_eq(b"abcdefgh", b"abcdxfgh"),
            "中位差异必须判否"
        );
    }

    /// 判据：会话数不得越过 `max_sessions`，且被挤掉的必须是**最早到期**的那一档。
    /// 可证伪：删掉淘汰调用 ⇒ `alive_count` 越线、第 1 条断言转红；淘汰改成取最新 ⇒
    ///   「s1 被挤出」断言转红；删掉 `max_sessions == 0` 守卫 ⇒ 末尾「0 档必须按无额度拒绝」转红。
    /// ⚠ 本用例**不**证明 `reap_expired` 承重：TTL 恒定且单调时钟不回退 ⇒ 过期项恒等于
    ///   「最早到期」的一档，回收与淘汰落在同一条会话上，删掉回收对外判定不变。
    ///   回收的作用是表内不长期挂死条目（见 `reap_expired` 依据）。
    #[test]
    fn session_cap_evicts_the_earliest_expiring() {
        let now = clock_at(0);
        let limits = AuthLimits {
            max_sessions: 2,
            ..AuthLimits::test_default()
        };
        let mut a = auth_with(now.clone(), limits);
        let code = a.access_code();
        let s1 = a.try_login("10.0.0.1", &code).unwrap();
        now.0.store(1_000, Ordering::Relaxed);
        let s2 = a.try_login("10.0.0.2", &code).unwrap();
        now.0.store(2_000, Ordering::Relaxed);
        let s3 = a.try_login("10.0.0.3", &code).unwrap();
        assert_eq!(a.alive_count(), 2, "总数不得越过上限");
        assert!(
            a.verify(&s1.token, &s1.csrf, true).is_none(),
            "最早到期的那档要被挤出"
        );
        assert!(a.verify(&s2.token, &s2.csrf, true).is_some());
        assert!(a.verify(&s3.token, &s3.csrf, true).is_some());

        // s1 已被挤出、s2 此刻到期 ⇒ 新登录回收 s2 后放行，s3（到期更晚）必须留着。
        now.0
            .store(1_000 + limits.session_ttl_ms + 1, Ordering::Relaxed);
        assert_eq!(a.alive_count(), 1, "此刻只有 s3 还在期内");
        let s4 = a.try_login("10.0.0.4", &code).unwrap();
        assert_eq!(a.sessions.len(), 2, "表长始终不得越过 max_sessions");
        assert!(a.verify(&s3.token, &s3.csrf, true).is_some());
        assert!(a.verify(&s4.token, &s4.csrf, true).is_some());

        // 退化档守卫：max_sessions 为 0（字段全 pub，接线层可从配置构造）时
        // 正确码也必须被拒，✗ 不得插出越过上限的第一条会话。
        let zero = AuthLimits {
            max_sessions: 0,
            ..limits
        };
        let mut a0 = auth_with(now.clone(), zero);
        let code0 = a0.access_code();
        assert_eq!(
            a0.try_login("10.0.0.9", &code0).err().unwrap().code,
            "busy",
            "0 档必须按无额度拒绝"
        );
        assert_eq!(a0.sessions.len(), 0, "0 档不得建会话");
    }

    /// 判据：绝对期限不滑动 —— 成功 `verify` 不得延长 `expires_at_ms`。
    /// 可证伪：把 `verify` 改成「校验通过就顺延 ttl」⇒ 第二条断言转红。
    #[test]
    fn session_expiry_never_slides() {
        let now = clock_at(5_000);
        let mut a = auth_at(now.clone());
        let code = a.access_code();
        let s = a.try_login("10.0.0.1", &code).unwrap();
        assert_eq!(s.expires_at_ms, 5_000 + a.limits().session_ttl_ms);
        now.0.store(50_000, Ordering::Relaxed);
        let again = a
            .verify(&s.token, &s.csrf, true)
            .expect("期限内必须仍可校验");
        assert_eq!(
            again.expires_at_ms, s.expires_at_ms,
            "期限只能在创建时算一次"
        );
        now.0.store(s.expires_at_ms, Ordering::Relaxed);
        assert!(
            a.verify(&s.token, &s.csrf, true).is_none(),
            "到达整点即失效（>= 而非 >）"
        );
    }

    /// 判据：`now_required = false` 只跳过期复核，存在性与 CSRF 照判（认证判定路径必须传 true）。
    /// 可证伪：把 false 分支写成「无条件放行」⇒ 后两条断言转红。
    #[test]
    fn now_required_only_toggles_the_expiry_recheck() {
        let now = clock_at(0);
        let mut a = auth_at(now.clone());
        let code = a.access_code();
        let s = a.try_login("10.0.0.1", &code).unwrap();
        now.0
            .store(a.limits().session_ttl_ms + 1, Ordering::Relaxed);
        assert!(a.verify(&s.token, &s.csrf, false).is_some());
        assert!(a.verify(&s.token, "wrong", false).is_none(), "CSRF 照判");
        assert!(
            a.verify("no-such-token", &s.csrf, false).is_none(),
            "不存在/已撤销的 token 照拒"
        );
        a.revoke(&s.token);
        assert!(a.verify(&s.token, &s.csrf, false).is_none());
    }

    /// 判据：`session_is_live` 只判存在性与绝对期限——边界与 `verify` 同向（到期那一瞬即假）。
    /// 可证伪：删掉期限比较 ⇒ 本条在「跨到期的那一瞬即判假」处红；把存在性判定改成恒真 ⇒
    ///   本条在「CSRF 不是会话键」处红。
    #[test]
    fn session_is_live_pins_presence_and_absolute_expiry() {
        let now = clock_at(1_000);
        let mut a = auth_at(now.clone());
        let code = a.access_code();
        let s = a.try_login("192.168.1.50", &code).unwrap();
        let ttl = a.limits().session_ttl_ms;
        assert!(a.session_is_live(&s.token), "未到期必须判真");
        assert!(
            !a.session_is_live(&s.csrf),
            "CSRF 不是会话键，拿它当 token 问必须判假"
        );
        assert!(!a.session_is_live(""), "空 token 必须判假");
        now.0.store(1_000 + ttl - 1, Ordering::Relaxed);
        assert!(a.session_is_live(&s.token), "到期前一毫秒仍判真");
        now.0.store(1_000 + ttl, Ordering::Relaxed);
        assert!(!a.session_is_live(&s.token), "跨到期的那一瞬即判假");
        a.revoke(&s.token);
        assert!(!a.session_is_live(&s.token), "撤销后的 token 判假");
    }

    /// 判据：`csrf_for` 只在「会话还活着」时交回 CSRF，且交回的就是 `try_login` 给的那一枚。
    /// 依据：它是 bootstrap 档取回 CSRF 的唯一出口——把过期也放行等于给已死会话续期，
    ///   返回别的字符串等于前端拿不到配对值（写请求全数 403）。
    /// 可证伪：删掉 `session_is_live` 里的期限比较 ⇒ 第三条断言（跨到期的那一瞬）转红；把返回值
    ///   换成一枚固定串 ⇒ 第一条断言转红；把存在性那一腿（`session_is_live` 的 `sessions.get`）
    ///   改成命中失败也回值 ⇒ 第二条断言（拿 CSRF 串当 token 问）与第四条（撤销后）转红。
    #[test]
    fn csrf_for_answers_only_for_a_live_session() {
        let now = clock_at(1_000);
        let mut a = auth_at(now.clone());
        let code = a.access_code();
        let s = a.try_login("192.168.1.50", &code).unwrap();
        let ttl = a.limits().session_ttl_ms;
        assert_eq!(a.csrf_for(&s.token).as_deref(), Some(s.csrf.as_str()));
        assert_eq!(a.csrf_for(&s.csrf), None, "CSRF 不是会话键");
        now.0.store(1_000 + ttl, Ordering::Relaxed);
        assert_eq!(a.csrf_for(&s.token), None, "跨到期的那一瞬即无 CSRF 可给");
        now.0.store(1_000, Ordering::Relaxed);
        a.revoke(&s.token);
        assert_eq!(a.csrf_for(&s.token), None, "撤销后不得再交回秘密");
    }

    /// 判据：全局预算管住「多来源轮流试」——每来源都没到线，累计到线照样限流；
    ///   且**被限流挡下的尝试不再消耗预算**（否则被锁的来源能把别的来源一起锁死）。
    /// 可证伪：给限流分支补一次 `record_failure` ⇒ 第三条断言（p2 必须仍报 unauthorized）转红。
    #[test]
    fn global_budget_caps_cross_source_bursts() {
        let now = clock_at(0);
        let limits = AuthLimits {
            per_ip_attempts: 1,
            global_attempts: 2,
            max_tracked_peers: 10,
            ..AuthLimits::test_default()
        };
        let mut a = auth_with(now.clone(), limits);
        let code = a.access_code();
        assert_eq!(
            a.try_login("10.0.0.1", "x").err().unwrap().code,
            "unauthorized"
        );
        // p1 已进入锁定，反复撞它 5 次都不该记账。
        for _ in 0..5 {
            assert_eq!(
                a.try_login("10.0.0.1", &code).err().unwrap().code,
                "rate-limited"
            );
        }
        assert_eq!(
            a.try_login("10.0.0.2", "x").err().unwrap().code,
            "unauthorized",
            "被限流的尝试若继续记账，全局预算此刻已耗尽，这条会变成 rate-limited"
        );
        // 此刻全局 = 2 已达线：连没试过的来源带正确码也不放行。
        assert_eq!(
            a.try_login("10.0.0.3", &code).err().unwrap().code,
            "rate-limited"
        );
        assert_eq!(a.sessions.len(), 0, "限流期间一律不建会话");
        now.0.store(limits.global_window_ms + 1, Ordering::Relaxed);
        assert!(a.try_login("10.0.0.3", &code).is_ok(), "全局窗口复位后放行");
    }

    /// 判据：来源账本有基数上界；满位时先清过期项，仍满则**拒绝新来源**，
    ///   且已锁定来源的预算一条都不动。
    /// 可证伪：把「拒绝新来源」改成「清整表」⇒ 第 4 条断言（已锁定来源仍 rate-limited）转红；
    ///   删掉容量闸 ⇒ 第 2 条断言转红。
    #[test]
    fn peer_ledger_cap_refuses_new_sources_without_resetting_locks() {
        let now = clock_at(0);
        let limits = AuthLimits {
            per_ip_attempts: 1,
            global_attempts: 20,
            max_tracked_peers: 3,
            ..AuthLimits::test_default()
        };
        let mut a = auth_with(now.clone(), limits);
        let code = a.access_code();
        for p in ["10.0.0.1", "10.0.0.2", "10.0.0.3"] {
            assert_eq!(a.try_login(p, "x").err().unwrap().code, "unauthorized");
        }
        assert_eq!(a.peers.len(), limits.max_tracked_peers, "账本应正好满");
        // 新来源被拒：不是被「清表」腾出位置，也不是被放行。
        assert_eq!(
            a.try_login("10.0.0.4", &code).err().unwrap().code,
            "rate-limited"
        );
        assert_eq!(
            a.peers.len(),
            limits.max_tracked_peers,
            "被拒的新来源不得入账"
        );
        assert_eq!(a.sessions.len(), 0, "被拒的新来源不得建会话");
        // 已在册且已锁定的来源仍是锁定态（活跃预算没被清）。
        assert_eq!(
            a.try_login("10.0.0.1", &code).err().unwrap().code,
            "rate-limited"
        );
        now.0.store(limits.per_ip_window_ms + 1, Ordering::Relaxed);
        assert!(
            a.try_login("10.0.0.4", &code).is_ok(),
            "过期项回收后新来源放行"
        );
        assert!(
            a.peers.len() <= limits.max_tracked_peers,
            "账本基数永不越界"
        );
    }

    /// 判据：撤销动作（单条 / 全表 / 换码）只影响会话，✗ 不得洗白失败预算与窗口。
    /// 可证伪：在 `revoke_all` 里清 `peers`/`global` ⇒ 撤销后两条计数断言转红；
    ///   在 `set_access_code` 里清 ⇒ 换码后两条计数断言转红（其余用例不受影响）。
    #[test]
    fn revocation_does_not_reset_failure_budgets() {
        let now = clock_at(0);
        let mut a = auth_at(now.clone());
        let code = a.access_code();
        for _ in 0..5 {
            assert!(a.try_login("10.0.0.1", "x").is_err());
        }
        let s = a.try_login("10.0.0.2", &code).unwrap();
        a.revoke(&s.token);
        a.revoke_all();
        assert_eq!(
            a.try_login("10.0.0.1", &code).err().unwrap().code,
            "rate-limited"
        );
        assert_eq!(a.peers.values().map(|b| b.count).sum::<u32>(), 5);
        assert_eq!(a.global.count, 5, "撤销会话不得动全局计数");
        // 换码腿：撤销面覆盖 rotate_access_code，防「换码顺带清账」。
        let fresh = a.rotate_access_code();
        assert_eq!(
            a.try_login("10.0.0.1", &fresh).err().unwrap().code,
            "rate-limited",
            "换码不得洗白已锁定的来源档"
        );
        assert_eq!(
            a.peers.values().map(|b| b.count).sum::<u32>(),
            5,
            "换码不得清来源账本"
        );
        assert_eq!(a.global.count, 5, "换码不得动全局计数");
    }

    /// 判据：换发访问码后旧码一律失效、新码可登录，且新码与旧码不同。
    /// 可证伪：漏掉换码 ⇒ 本条转红；`set_access_code` 里漏掉 `revoke_all` 本条测不到
    ///   （换码前未建会话），该档的机械钉是 `server.rs::reset_access_code_revokes_live_sessions`
    ///   的换码后旧 Cookie 打命令端点 401 一档。
    #[test]
    fn rotated_code_replaces_the_old_one() {
        let now = clock_at(0);
        let mut a = auth_at(now.clone());
        let old = a.access_code();
        let fresh = a.rotate_access_code();
        assert_ne!(fresh, old);
        // 断言文案不得带码值：assert_eq 失败时会把新访问码打进 panic 输出，
        // 与本文件「秘密不进输出」的取向相悖，故用 assert! + 静态文案。
        assert!(
            fresh == a.access_code(),
            "换码后 `access_code()` 必须返回新码"
        );
        assert_eq!(
            a.try_login("10.0.0.1", &old).err().unwrap().code,
            "unauthorized"
        );
        assert!(a.try_login("10.0.0.1", &fresh).is_ok());
    }

    /// 判据：本文件**每一处** `LanError::new` 的字符串字面量都必须命中契约码表——
    ///   `LanError::new` 对未知码静默归一到 `unsupported`（`model::canonical_code`），
    ///   写错字母不会有编译错，只能靠扫描钉。
    /// 依据：判定面对象是 include_str! 读回的**本文件源码**，新增调用点自动纳入覆盖；
    ///   条数 > 0 的断言防「扫描失效」冒充「干净」。
    /// 位置：auth 侧错误码 ↔ `model::ERROR_CODES` 的对账只有本条。
    /// 可证伪：把 `try_login` 里任一字面量（如 `"busy"`）写错一个字母 ⇒ 仅本条用例转红。
    #[test]
    fn auth_error_codes_are_in_the_contract_table() {
        const NEEDLE: &str = "LanError::new(\"";
        let src = include_str!("auth.rs");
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

    /// 判据：生产时钟必须单调不回拨且原点是进程内起点——「✗ 不用挂钟」是本模块存在的理由，
    ///   本条把这条纪律从注释升级成断言。
    /// 依据：挂钟（`SystemTime::now()`）的 Unix epoch 毫秒读数在 1.7e12 量级，
    ///   一小时的阈值即可区分两种原点；进程启动到测试执行远小于 1 小时。
    /// 位置：饱和分支 `unwrap_or(u64::MAX)` 需约 5.8e11 年进程寿命才可达，✗ 不为它写假测试，
    ///   其 fail-closed 语义见 `MonotonicClock::now_ms` 体内注释。
    /// 可证伪：把实现换成 `SystemTime::now()` 基准 ⇒ 第二条断言转红且仅本条用例红。
    #[test]
    fn monotonic_clock_is_process_local_and_monotonic() {
        let clock = MonotonicClock;
        let t1 = clock.now_ms();
        let t2 = clock.now_ms();
        assert!(t1 <= t2, "单调时钟连取两次不得回拨");
        assert!(
            t2 < 60 * 60 * 1000,
            "原点必须是进程内起点：挂钟读数以 1.7e12 毫秒计，远超该上界"
        );
    }

    /// 判据：预算窗口复位口径与 `verify` 的到期判定同为 `>=`——elapsed 恰等于窗口即失效，
    ///   差一毫秒不得提前复位；来源档与全局档各钉一对。
    /// 依据：`Budget::expired` 的 `>=`（vs `>`）是锁定 60s 与 59.999s 的差，两侧必须都有断言；
    ///   既有用例全部用 `窗口+1` 或 `61_000` 跳界，对本位差异失明。
    /// 可证伪：把 `expired` 的 `>=` 改成 `>` ⇒ 仅本用例第一条「整点已复位」断言转红
    ///   （用例在首个失败断言处中止，后续断言与其他用例都不受影响）。
    #[test]
    fn budget_windows_lift_on_the_exact_boundary() {
        // 来源档一对：全局档留足余量（30 > 5 次失败），不让它搅局。
        let now = clock_at(0);
        let per_ip = AuthLimits {
            global_attempts: 30,
            ..AuthLimits::test_default()
        };
        let mut a = auth_with(now.clone(), per_ip);
        let code = a.access_code();
        for _ in 0..per_ip.per_ip_attempts {
            assert_eq!(
                a.try_login("10.0.0.1", "x").err().unwrap().code,
                "unauthorized"
            );
        }
        now.0.store(per_ip.per_ip_window_ms - 1, Ordering::Relaxed);
        assert_eq!(
            a.try_login("10.0.0.1", &code).err().unwrap().code,
            "rate-limited",
            "差一毫秒不得提前复位"
        );
        now.0.store(per_ip.per_ip_window_ms, Ordering::Relaxed);
        assert!(
            a.try_login("10.0.0.1", &code).is_ok(),
            "elapsed 恰等于窗口必须已复位放行"
        );

        // 全局档一对：四来源各错一次（单来源 1 次 < 20 不锁来源档）。
        let gnow = clock_at(0);
        let global = AuthLimits {
            per_ip_attempts: 20,
            global_attempts: 4,
            max_tracked_peers: 10,
            ..AuthLimits::test_default()
        };
        let mut b = auth_with(gnow.clone(), global);
        let gcode = b.access_code();
        for p in ["10.0.0.1", "10.0.0.2", "10.0.0.3", "10.0.0.4"] {
            assert_eq!(
                b.try_login(p, "x").err().unwrap().code,
                "unauthorized",
                "每次失败都必须计进全局档"
            );
        }
        gnow.0.store(global.global_window_ms - 1, Ordering::Relaxed);
        assert_eq!(
            b.try_login("10.0.0.5", &gcode).err().unwrap().code,
            "rate-limited",
            "差一毫秒不得提前复位"
        );
        gnow.0.store(global.global_window_ms, Ordering::Relaxed);
        assert!(
            b.try_login("10.0.0.5", &gcode).is_ok(),
            "elapsed 恰等于窗口必须已复位放行"
        );
    }
}
