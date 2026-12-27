//! 进程级基础工具集（模块名沿用历史）：日志子系统（append_log/clean_old_logs）、
//! 本地时间戳 chrono_str（GetLocalTime 直取系统本地时间）、exe 路径、
//! Win32 互操作（to_wide/shell_open）与各类系统面板/文件打开器。
//! 为全仓约三分之二模块提供公共依赖，新增跨模块基础工具优先落于此处。
//!
//! **日志写入是异步的**：`append_log` / `append_verbose_log` 只把行推入
//! 有界队列（`try_send`，永不阻塞），落盘由独立线程 `peritray-log` 按批完成。
//! 故进程退出前须调用 [`flush_log`] 等待队列排空，否则会丢掉最后几行。

use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;

/// 获取 exe 所在目录
pub fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// 应用**可写**数据根目录：日志、配置、`data/` 三者的共同父目录。
///
/// - **MSIX**：包安装目录（`C:\Program Files\WindowsApps\<PFN>`）是**只读**的
///   （本机实测 `CreateDirectory` 报 `Access to the path ... is denied`；官方文档原文：
///   *"Write inside the package — Not allowed. The package is read-only."*），
///   故改用包容器的 `LocalState`，即 `%LOCALAPPDATA%\Packages\<PFN>\LocalState`。
/// - **其他（NSIS，Tauri 默认 per-user 装在 `%LOCALAPPDATA%`）**：沿用 [`exe_dir`]，
///   路径**一字不变** ⇒ 老用户零迁移、零回归。
///
/// ⚠ **为什么 MSIX 下不能用 `%LOCALAPPDATA%\<标识>`**（看起来更"常规"的那个选择）：
/// MSIX 对 `AppData` 的写入是**虚拟化重定向**的。本机在包身份下实测（`Invoke-CommandInDesktopPackage`）：
/// 写 `%LOCALAPPDATA%\PeriTray_probe` 之后，**该虚拟路径本身并不存在**，
/// 内容落在 `…\Packages\<PFN>\LocalCache\Local\PeriTray_probe`。而 `explorer.exe`
/// **不是打包进程**，它按字面路径去找 ⇒ 目录不存在 ⇒ 「查看日志」依旧打不开。
/// 故必须落到**真实物理路径**（`LocalState` 实测为直写、不参与重定向）。
///
/// ⚠ 本函数位于**日志落盘路径**上（`log_path()` → `logs_dir()`），因此
/// **严禁在此记日志**——那会在写线程里自我喂食。
pub fn writable_root() -> PathBuf {
    #[cfg(target_os = "windows")]
    if let Some(root) = msix_container_local_state() {
        return root;
    }
    exe_dir()
}

/// MSIX 包容器的 `LocalState` 绝对路径；非包上下文（或取不到 PFN / `%LOCALAPPDATA%`）
/// 返回 `None`。
///
/// 本机实测（Win11 26100，）：**包身份下 `LOCALAPPDATA` 环境变量未被重写**，
/// 仍是 `C:\Users\<用户>\AppData\Local`，故 `%LOCALAPPDATA%\Packages\<PFN>\LocalState`
/// 正是 `ApplicationData.Current.LocalFolder` 的真实路径（该目录实测存在且可写）。
#[cfg(target_os = "windows")]
fn msix_container_local_state() -> Option<PathBuf> {
    let pfn = crate::windows::package_family_name()?;
    let local_appdata = std::env::var_os("LOCALAPPDATA")?;
    Some(msix_local_state_from(
        std::path::Path::new(&local_appdata),
        pfn,
    ))
}

/// 由 `%LOCALAPPDATA%` 与包家族名拼出容器 `LocalState` 路径。
///
/// 抽成纯函数只为**可测**：路径策略（`Packages\<PFN>\LocalState`）是这次修复的
/// 全部要害，但 `msix_container_local_state()` 本身依赖真实包上下文、单测无法覆盖。
fn msix_local_state_from(local_appdata: &std::path::Path, pfn: &str) -> PathBuf {
    local_appdata.join("Packages").join(pfn).join("LocalState")
}

/// 获取日志目录（`<可写根>/logs`）
pub fn logs_dir() -> PathBuf {
    writable_root().join("logs")
}

/// 获取数据目录（`<可写根>/data`）
pub fn data_dir() -> PathBuf {
    writable_root().join("data")
}

/// 获取日志文件路径（写入 logs/ 子目录；once 为 debug_once_{pid}.log，其余按天 debug_YYYYMMDD.log）
fn log_path() -> std::path::PathBuf {
    let dir = logs_dir();
    if crate::config::log_once() {
        dir.join(format!("debug_once_{}.log", std::process::id()))
    } else {
        dir.join(format!("debug_{}.log", local_date_str()))
    }
}

/// 追加日志到文件（标准级：生命周期摘要与各模块常规行）
pub fn append_log(msg: &str) {
    if !crate::config::standard_log_enabled() {
        return;
    }
    write_log(msg);
}

/// 追加诊断日志到文件（详细级：逐路径/轮次/缓存决策等现场细节）
pub fn append_verbose_log(msg: &str) {
    if !crate::config::verbose_log_enabled() {
        return;
    }
    write_log(msg);
}

/// 标准级日志宏：前置开关判断惰性求值，日志关闭时 format! 不执行、零堆分配
#[macro_export]
macro_rules! standard_log {
    ($($arg:tt)*) => {{
        if $crate::config::standard_log_enabled() {
            $crate::process::append_log(&format!($($arg)*));
        }
    }};
}

/// 详细级日志宏：前置开关判断惰性求值，详细日志关闭时 format! 不执行、零堆分配
#[macro_export]
macro_rules! verbose_log {
    ($($arg:tt)*) => {{
        if $crate::config::verbose_log_enabled() {
            $crate::process::append_verbose_log(&format!($($arg)*));
        }
    }};
}

/// 落盘失败计数：首次失败告警，后续静默（防止高频日志重复刷屏）
static LOG_WRITE_FAILS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

// ═══════════════════════════════════════════════════════════════
// 日志写入：独立写线程 + 有界队列
//
// 旧实现是「全进程共用一把 `Mutex<Option<(PathBuf, File)>>` + 无缓冲 write_all」：
// 调用方在锁内完成 `log_path()`（读配置锁）→ 建目录 → 打开文件 → `write_all`
// 落盘。`logcost` 探针实测 `write=0ms`、耗时全在 `lock=`，即瓶颈是**锁排队**，
// 而本机杀软实时扫描下单行落盘约 21ms ⇒ 高频日志会串行化成整进程瓶颈，
// 且这条路径就在**主线程**的命令处理上（`update_config`、`toggle_device_hidden` …）。
//
// 新结构把「生产」与「落盘」彻底分离：
//   · 业务线程只做 `try_send`（入队）——**永不阻塞**，队列满则丢弃并计数；
//   · 专用写线程独占文件句柄，按批落盘（文件句柄缓存不再需要任何锁）；
//   · 跨天 / `log_once` 切换由写线程按批重新求值 `log_path()` 处理。
// 这样既摘掉了业务路径上的文件锁，也顺带把「每次写日志都读一次配置锁」消掉。
// ═══════════════════════════════════════════════════════════════

/// 日志队列容量（行）。满则丢弃——**绝不阻塞调用方**，这是本设计的全部意义。
const LOG_QUEUE_CAP: usize = 4096;

/// 单批最多落盘行数：摊薄系统调用开销，同时避免批量过大导致日志延迟可见。
const LOG_BATCH_MAX: usize = 256;

/// 已成功入队 / 已落盘的行数。二者相等即「队列已排空」，`flush_log` 据此等待。
static LOG_QUEUED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static LOG_WRITTEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 因队列已满被丢弃的行数
static LOG_DROPPED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

static LOG_TX: std::sync::OnceLock<std::sync::mpsc::SyncSender<String>> =
    std::sync::OnceLock::new();

/// 取日志队列发送端，首次调用时惰性启动写线程。
fn log_sender() -> &'static std::sync::mpsc::SyncSender<String> {
    LOG_TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel::<String>(LOG_QUEUE_CAP);
        // 线程名便于在调试器 / 任务管理器里辨认
        if std::thread::Builder::new()
            .name("peritray-log".to_string())
            .spawn(move || writer_loop(rx))
            .is_err()
        {
            // 线程创建失败（资源耗尽等极端情况）：`rx` 随闭包结束被丢弃，
            // 后续 `try_send` 一律返回 `Disconnected`，`enqueue` 会自动退回同步写。
            eprintln!("[process] 日志写线程创建失败，退回同步写入");
        }
        tx
    })
}

/// 记录一次丢弃；返回是否为「首次丢弃」（用于只告警一次）。
/// 抽成接收计数器的纯函数以便单测（不改全局状态）。
fn note_drop(counter: &std::sync::atomic::AtomicU64) -> bool {
    counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0
}

/// 入队一行日志。**本函数永不阻塞**：这是核心契约。
fn enqueue(line: String) {
    use std::sync::mpsc::TrySendError;
    match log_sender().try_send(line) {
        Ok(()) => {
            LOG_QUEUED.fetch_add(1, std::sync::atomic::Ordering::Release);
        }
        Err(TrySendError::Full(_dropped)) => {
            // 队列满 = 落盘速度跟不上日志产生速度。丢弃是刻意选择：
            // 宁可少几行日志，也不能让业务线程（含主线程）在这里排队。
            if note_drop(&LOG_DROPPED) {
                eprintln!(
                    "[process] 日志队列已满（容量 {} 行），开始丢弃日志；不影响应用运行",
                    LOG_QUEUE_CAP
                );
            }
        }
        Err(TrySendError::Disconnected(line)) => {
            // 写线程不可用（创建失败或已异常退出）：退回同步写。
            // 这条路径正常永不触发，性能不重要，正确性优先。
            write_line_sync(&line);
        }
    }
}

/// 同步落盘一行（降级路径，仅当写线程不可用时使用）
fn write_line_sync(line: &str) {
    use std::io::Write;
    let path = log_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        Ok(mut f) => {
            let _ = f.write_all(line.as_bytes());
        }
        Err(_) => {
            if !LOG_WRITE_FAILS.swap(true, std::sync::atomic::Ordering::SeqCst) {
                eprintln!("[process] 日志写入失败，日志可能丢失: {:?}", path);
            }
        }
    }
}

/// 写线程主体：阻塞取首行 → 尽可能多取（至多 `LOG_BATCH_MAX`）→ 批量落盘。
/// 发送端是静态量、进程存续期内不会析构，故 `recv()` 只在写线程异常时才返回 `Err`。
fn writer_loop(rx: std::sync::mpsc::Receiver<String>) {
    let mut sink = LogSink::default();
    let mut batch: Vec<String> = Vec::with_capacity(LOG_BATCH_MAX);
    while let Ok(first) = rx.recv() {
        batch.clear();
        batch.push(first);
        while batch.len() < LOG_BATCH_MAX {
            match rx.try_recv() {
                Ok(m) => batch.push(m),
                Err(_) => break,
            }
        }
        // 按批重新求值路径：跨天轮转与 `log_once` 切换在此自然生效
        sink.write_batch(&log_path(), &batch);
        LOG_WRITTEN.fetch_add(batch.len() as u64, std::sync::atomic::Ordering::Release);
    }
}

/// 把队列中的日志尽快落盘，最长等待 2 秒。
///
/// 用途：进程退出前调用，避免丢掉最后几行（关停路径恰恰是排查时最想看的部分）。
/// **不得在持有配置锁时调用**：写线程每批都要经 `log_path()` 读配置锁，
/// 持锁等待会把「等队列排空」变成「等自己」（本函数有 2s 上限，会退化为超时而非死锁）。
pub fn flush_log() {
    use std::sync::atomic::Ordering;
    let queued = LOG_QUEUED.load(Ordering::Acquire);
    if LOG_WRITTEN.load(Ordering::Acquire) >= queued {
        return;
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(2000);
    while LOG_WRITTEN.load(Ordering::Acquire) < queued && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// 日志文件句柄缓存。**由写线程独占持有**，故不再需要任何锁。
#[derive(Default)]
struct LogSink {
    cached: Option<(std::path::PathBuf, std::fs::File)>,
}

impl LogSink {
    /// 把一批行追加到 `path`；路径与缓存不一致时（跨天 / `log_once` 切换）重建句柄。
    fn write_batch(&mut self, path: &std::path::Path, lines: &[String]) {
        use std::io::Write;
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Some((ref cached_path, _)) = self.cached {
            if cached_path.as_path() != path {
                self.cached = None;
            }
        }
        if self.cached.is_none() {
            match std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
            {
                Ok(f) => self.cached = Some((path.to_path_buf(), f)),
                Err(_) => {
                    if !LOG_WRITE_FAILS.swap(true, std::sync::atomic::Ordering::SeqCst) {
                        eprintln!("[process] 日志写入失败，日志可能丢失: {:?}", path);
                    }
                    return;
                }
            }
        }
        if let Some((_, ref mut file)) = self.cached {
            for line in lines {
                let _ = file.write_all(line.as_bytes());
            }
        }
    }
}

/// 组装一行日志（时间戳前缀 + 换行）并入队
fn write_log(msg: &str) {
    enqueue(format!("[{}]{}\n", chrono_str(), msg));
}

/// 判断 `name` 是否是**本应用产出的**日志文件名。
///
/// 只认三种形态，其余一律不碰：
/// - `debug_YYYYMMDD.log`：当前按天命名；
/// - `debug_once_{pid}.log`：保留时长 = 「仅一次」时的命名（`{pid}` 为**纯数字**）；
/// - `debug.log`：历史版本（迁移到 `logs/` 子目录前的根目录命名）。
///
/// **为什么不能再用 `starts_with("debug") && ends_with(".log")`**：
/// 那条前缀规则会把用户自己放进 `logs/` 的无关文件（`debug_user.log`、
/// `debug_2024_notes.log`……）一并当成「旧格式」删掉。删除是不可逆操作，
/// 匹配必须「只删自己写的」，容错方向要偏向**不删**。
fn is_managed_log_name(name: &str) -> bool {
    if name == "debug.log" {
        return true;
    }
    // debug_once_{pid}.log：pid 必须是纯数字，避免 debug_once_backup.log 之类被误判
    if let Some(rest) = name
        .strip_prefix("debug_once_")
        .and_then(|r| r.strip_suffix(".log"))
    {
        return !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit());
    }
    // debug_YYYYMMDD.log：复用日期解析，天然要求严格的 8 位数字
    parse_log_date(name).is_some()
}

/// 判定 `name` 对应的日志文件是否应当删除。
///
/// `today_days` 为「今天」的自 1970-01-01 起的天数，由调用方算好传入 ⇒
/// 本函数**不读时钟**，单测可自由构造「今天」而无需等到特定日期。
fn should_delete_log(name: &str, retention: crate::config::LogRetention, today_days: i64) -> bool {
    use crate::config::LogRetention;

    if !is_managed_log_name(name) {
        return false;
    }
    // 「仅一次」模式下，非本次运行的日志都该清掉。不误删活动日志靠两道防线：
    // 本进程的按文件名排除（调用方传 `current_name`），其他实例的靠活动性探测
    // （见 `is_file_in_use`）。缺了后者，第二实例启动就会删掉主实例正在写的日志。
    if retention == LogRetention::Once {
        return true;
    }
    let Some((fy, fm, fd)) = parse_log_date(name) else {
        // 非日期命名（`debug.log` / `debug_once_{pid}.log`）属历史格式，直接清掉
        return true;
    };
    today_days - days_from_civil(fy as i64, fm as i64, fd as i64) >= retention_days(retention)
}

/// 判断日志文件是否正被**任意进程**持有（活动性探测）。
///
/// **为什么需要它**：`Once` 保留策略下 `should_delete_log` 一律返回 true，而
/// 「跳过活动日志」只比对**本进程**的文件名（`log_path()` 按 pid 命名）是不够的：
/// 否则第二个实例启动时——用户双击图标的最高频路径——会把**主实例正在写**
/// 的 `debug_once_{主pid}.log` 删掉；主实例的写线程仍缓存着该句柄（`LogSink`），
/// 后续日志全部写进「已从目录删除」的文件 ⇒ 磁盘有数据但目录里看不见。
/// `clean_old_logs()` 早于单实例插件注册（`main.rs`），故单实例机制帮不上忙。
///
/// **探测原理**：Rust 的 `File` 在 Windows 上默认以
/// `FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE` 打开，故用
/// `share_mode(0)`（不共享）打开同一路径时，只要已有持有者就必然失败并返回
/// `ERROR_SHARING_VIOLATION (32)`。本机实测：本进程持有与跨进程持有均返回 raw=32，
/// 而同为默认共享模式打开则成功 ⇒ 失败确实源于共享位，而非权限或路径问题。
///
/// **容错方向**：只有 `NotFound` 判为「未占用」，其余错误（权限不足、杀软锁、
/// 路径异常）一律判为**被占用**。删除不可逆：误判成「被占用」只是少清一个文件
/// （下次启动会重试），误判成「未占用」则丢日志。
///
/// 注：本模块整体依赖 Win32（顶部 `OsStrExt` 等），无跨平台分支的必要。
fn is_file_in_use(path: &std::path::Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    match std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(path)
    {
        Ok(_) => false,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(_) => true,
    }
}

/// 一次目录清理的计数结果（供单测断言，也让调用方可汇总）
#[derive(Debug, Default, PartialEq, Eq)]
struct CleanOutcome {
    /// 已删除的文件数
    deleted: usize,
    /// 因正被某个进程持有而跳过的文件数
    in_use: usize,
}

/// 清理 `dir` 下按保留策略应删除的日志文件。
///
/// 与 `clean_old_logs` 拆开是为了**可测**：后者固定作用于 `logs_dir()`
/// （= 可写根目录下的 `logs/`），单测无法在不污染真实日志目录的前提下验证
/// 「删除判据 + 活动性探测」这条接线是否真的接通。
fn clean_log_dir(
    dir: &std::path::Path,
    retention: crate::config::LogRetention,
    current_name: Option<&std::ffi::OsStr>,
    today_days: i64,
) -> CleanOutcome {
    let mut out = CleanOutcome::default();
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return out,
    };

    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();

        // 第一道防线：跳过本进程正在写入的日志（按文件名，零系统调用）。
        // 探测法也能挡住它，但这一条更廉价，且不依赖「句柄已建立」这一前提。
        if current_name == Some(name.as_os_str()) {
            continue;
        }
        if !should_delete_log(&name_str, retention, today_days) {
            continue;
        }
        // 第二道防线：**其他实例**正在写的日志。按文件名排除覆盖不到它们，
        // 这是 `Once` 模式下唯一的防线（也正是本函数被拆出来的原因）。
        if is_file_in_use(&entry.path()) {
            out.in_use += 1;
            crate::verbose_log!("[process] 跳过被占用的日志: {}", name_str);
            continue;
        }

        match std::fs::remove_file(entry.path()) {
            Ok(()) => {
                out.deleted += 1;
                // 删除是不可逆的：留下一条可追溯的记录，否则「日志莫名少了」无法定位
                crate::standard_log!("[process] 清理旧日志: {}", name_str);
            }
            Err(e) => {
                // 单个文件删除失败（被占用 / 只读）不应影响其余文件的清理
                crate::verbose_log!("[process] 清理旧日志失败: {} ({})", name_str, e);
            }
        }
    }
    out
}

/// 清理旧日志文件（根据保留时长设置）
pub fn clean_old_logs() {
    let retention = crate::config::with_config(|c| c.log_retention);

    // 根目录遗留：旧版本把日志写在 exe 根目录，这里无条件清除，避免根目录杂乱。
    // `log_path()` 恒指向 `logs/`，故根目录不可能存在活动日志，无需探测。
    remove_legacy_root_logs();

    let current_name = log_path().file_name().map(|n| n.to_owned());
    let (y, m, d) = local_date();
    let today_days = days_from_civil(y as i64, m as i64, d as i64);

    clean_log_dir(&logs_dir(), retention, current_name.as_deref(), today_days);
}

/// 清除可写根目录下旧版本遗留的 debug*.log（迁移至 logs/ 前的历史文件）
///
/// 与 `clean_old_logs` 用同一套 `is_managed_log_name` 判定：根目录那种
/// 「`debug` 开头 + `.log` 结尾」的宽匹配同样会误删用户的文件。
fn remove_legacy_root_logs() {
    if let Ok(entries) = std::fs::read_dir(writable_root()) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if is_managed_log_name(&name_str)
                && entry.file_type().map(|t| t.is_file()).unwrap_or(false)
            {
                // 失败记 verbose 级，与 `clean_old_logs` 对同类操作的处理保持一致。
                // 清理失败不算状态不一致（下次启动会重试），但完全静默会让
                // 「根目录日志删不掉」无从归因。
                if let Err(e) = std::fs::remove_file(entry.path()) {
                    verbose_log!("[process] 清理根目录旧日志失败 {}: {}", name_str, e);
                }
            }
        }
    }
}

/// 保留时长 → 天数（Once 不在此路径，其值仅占位）
fn retention_days(r: crate::config::LogRetention) -> i64 {
    match r {
        crate::config::LogRetention::OneDay => 1,
        crate::config::LogRetention::ThreeDays => 3,
        crate::config::LogRetention::OneWeek => 7,
        crate::config::LogRetention::OneMonth => 30,
        crate::config::LogRetention::Once => 0,
    }
}

/// 从 `debug_YYYYMMDD.log` 解析日期；不是「debug_ + 8 位数字 + .log」则返回 None。
/// once 文件为 `debug_once_{pid}.log`（前缀天然区分），无需日历合法性校验。
fn parse_log_date(name: &str) -> Option<(i32, i32, i32)> {
    let rest = name.strip_prefix("debug_")?.strip_suffix(".log")?;
    if rest.len() != 8 || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let y = rest[0..4].parse::<i32>().ok()?;
    let m = rest[4..6].parse::<i32>().ok()?;
    let d = rest[6..8].parse::<i32>().ok()?;
    Some((y, m, d))
}

/// 本地日期（年、月、日）。Windows 直取 GetLocalTime；非 Windows 由 epoch 天数反解。
fn local_date() -> (i32, i32, i32) {
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::Foundation::SYSTEMTIME;
        use windows_sys::Win32::System::SystemInformation::GetLocalTime;
        let mut st: SYSTEMTIME = unsafe { std::mem::zeroed() };
        unsafe { GetLocalTime(&mut st) };
        (st.wYear as i32, st.wMonth as i32, st.wDay as i32)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let Ok(dur) =
            std::time::SystemTime::now().duration_since(std::time::SystemTime::UNIX_EPOCH)
        else {
            return (1970, 1, 1);
        };
        let days: i64 = (dur.as_secs() / 86400) as i64 + 719_468;
        let era = days.div_euclid(146_097);
        let doe = days - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
        let mut y = yoe + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        if m <= 2 {
            y += 1;
        }
        (y as i32, m as i32, d as i32)
    }
}

/// 本地日期字符串 YYYYMMDD（用于按天轮转的日志文件名）
fn local_date_str() -> String {
    let (y, m, d) = local_date();
    format!("{:04}{:02}{:02}", y, m, d)
}

/// civil 日期 → 自 1970-01-01 的天数（Hinnant 算法；仅用于求差，偏移常量不影响正确性）
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

pub fn chrono_str() -> String {
    // 直接使用系统本地时间，避免手动 UTC 偏移计算的边界问题
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::Foundation::SYSTEMTIME;
        use windows_sys::Win32::System::SystemInformation::GetLocalTime;
        let mut st: SYSTEMTIME = unsafe { std::mem::zeroed() };
        unsafe { GetLocalTime(&mut st) };
        format!(
            "{:04}.{:02}.{:02} {:02}:{:02}:{:02}.{:03}",
            st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond, st.wMilliseconds
        )
    }
    #[cfg(not(target_os = "windows"))]
    {
        use std::time::SystemTime;
        let Ok(dur) = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH) else {
            return "????.??.?? ??:??:??".into();
        };
        let secs = dur.as_secs();
        let h = (secs / 3600) % 24;
        let min = (secs / 60) % 60;
        let s = secs % 60;
        let days = secs / 86400 + 719468;
        let era = days / 146097;
        let doe = days - era * 146097;
        let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
        let y = yoe + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let mon = if mp < 10 { mp + 3 } else { mp - 9 };
        let y = if mon <= 2 { y + 1 } else { y };
        format!("{:04}.{:02}.{:02} {:02}:{:02}:{:02}", y, mon, d, h, min, s)
    }
}

/// 将字符串转换为 Windows 宽字符串 (null-terminated UTF-16)
pub fn to_wide(s: &str) -> Vec<u16> {
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// 动态加载 DLL 并返回模块句柄（封装 kernel32 LoadLibraryA；name 须以 `\0` 结尾）
pub unsafe fn load_library(name: &[u8]) -> *mut core::ffi::c_void {
    LoadLibraryA(name.as_ptr())
}

/// 按名取 DLL 导出函数地址（封装 kernel32 GetProcAddress；name 须以 `\0` 结尾）
pub unsafe fn get_proc_address(
    module: *mut core::ffi::c_void,
    name: &[u8],
) -> *mut core::ffi::c_void {
    GetProcAddress(module, name.as_ptr())
}

#[link(name = "kernel32")]
extern "system" {
    fn LoadLibraryA(name: *const u8) -> *mut core::ffi::c_void;
    fn GetProcAddress(module: *mut core::ffi::c_void, name: *const u8) -> *mut core::ffi::c_void;
}

/// 通过 ShellExecuteW 打开文件/URL/命令。
/// **全仓「打开外部目标」的唯一实现**——原 `open_with_system` 走
/// `cmd /c start`，会经 cmd.exe 二次解析命令行（Rust 1.77+ 虽已针对
/// `cmd`/`bat` 打了 BatBadBut 补丁，但这层隐式依赖不应保留），已统一到此处。
///
/// 失败判据来自 ShellExecuteW 的返回值：**> 32 为成功，≤ 32 为错误码**
/// （见 ShellExecute 文档的返回值表），因此本函数能报出「协议未注册」
/// 「文件不存在」这类真实失败，而非仅捕获进程创建失败。
pub fn shell_open(file: &str, params: Option<&str>) -> Result<(), String> {
    let wide_file = to_wide(file);
    let wide_params = params.map(to_wide);
    let wide_verb = to_wide("open");
    let ret = unsafe {
        windows_sys::Win32::UI::Shell::ShellExecuteW(
            std::ptr::null_mut(),
            wide_verb.as_ptr(),
            wide_file.as_ptr(),
            wide_params
                .as_ref()
                .map_or(std::ptr::null(), |v| v.as_ptr()),
            std::ptr::null(),
            windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL,
        )
    };
    let code = ret as isize;
    if code <= 32 {
        standard_log!("[process] shell_open failed: {} (code {})", file, code);
        return Err(format!("打开失败（错误码 {}）", code));
    }
    Ok(())
}

/// 打开传统声音控制面板 (mmsys.cpl)
pub fn open_sound_panel(panel: &str) {
    let _ = shell_open(
        "rundll32.exe",
        Some(&format!("shell32.dll,Control_RunDLL mmsys.cpl,,{}", panel)),
    );
}

/// 打开现代 Windows 设置页面 (ms-settings:)
pub fn open_settings_page(page: &str) {
    let _ = shell_open(&format!("ms-settings:{}", page), None);
}

// ── 退出竞态闸 ──────────────────────────────────────────────

/// 退出已启动标志。置位后进程必然在秒级内终止。
///
/// ✗ 置位后，**后台线程不得再向主线程事件泵投递**（`emit` / `run_on_main_thread`）：
///   一切自发投递的调用点都必须先查 [`is_exiting`] 早退。
/// ✓ 依据：tao 收到系统关机的 `WM_ENDSESSION` 时只把事件循环标为 `Destroyed`、
///   **不置退出码**（tao-0.35.3 event_loop.rs），主线程泵继续跑到系统杀进程为止；
///   期间任何代理事件 / `WM_PAINT` 都会推进 tao 状态机，命中
///   `(Destroyed, _) => panic!("cannot move state from Destroyed")`（runner.rs:371）。
///   现场取证与定性 → Wiki 07 §15。
/// ✓ 因此除闸门外还有第二道防线 [`install_session_watch_window`]：收到 ENDSESSION
///   主动 flush + 退出，让泵尽快停转——闸门只挡我方投递，挡不住 tao 在 Destroyed 后
///   消化残留消息。
/// ⚠ 终态标志、**无**自愈兜底（不适用「全局标志需超时自愈」那条纪律）：
///   三个置位点（ENDSESSION / ExitRequested / watchdog 自愈）之后进程都必然退出，
///   不存在「置位后长期运行」态；若加自愈反而会在退出过程中重新放行投递。
static EXITING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 标记退出已启动（判据见 [`EXITING`]）。任意线程可调。
pub fn set_exiting() {
    EXITING.store(true, std::sync::atomic::Ordering::Release);
}

/// 退出是否已启动。后台投递点据此早退（判据见 [`EXITING`]）。
pub fn is_exiting() -> bool {
    EXITING.load(std::sync::atomic::Ordering::Acquire)
}

/// 关机/注销哨兵窗口：主线程（setup）建一次，消息由 tao 的主线程泵分发。
///
/// ✗ 必须是**顶层**窗口——`WM_ENDSESSION` 广播只送顶层窗口（HWND_MESSAGE 收不到）。
/// ✗ 收到 `WM_ENDSESSION`(wParam=TRUE) 必须 flush + 退出（判据见 [`EXITING`]）：
///   flush 放子线程（各自忙等 ≤2s，队列空则立即返回），wnd_proc 本身立即返回 0，
///   不阻塞系统向其余窗口继续广播。
#[cfg(target_os = "windows")]
pub fn install_session_watch_window() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{CreateWindowExW, RegisterClassW, WNDCLASSW};
    static INSTALLED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    if INSTALLED.set(()).is_err() {
        return;
    }
    let class_w = to_wide("PeriTraySessionWatch");
    let wc = WNDCLASSW {
        style: 0,
        lpfnWndProc: Some(session_watch_wnd_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: std::ptr::null_mut(),
        hIcon: std::ptr::null_mut(),
        hCursor: std::ptr::null_mut(),
        hbrBackground: std::ptr::null_mut(),
        lpszMenuName: std::ptr::null(),
        lpszClassName: class_w.as_ptr(),
    };
    // 重复注册同名类会失败（ERROR_CLASS_ALREADY_EXISTS）；建窗走类名，故不消费返回值
    // （同 taskbar_widget::register_class 的口径）。
    unsafe { RegisterClassW(&wc) };
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_w.as_ptr(),
            std::ptr::null(),
            0, // WS_OVERLAPPED：从不显示，只为接收 ENDSESSION 广播
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null(),
        )
    };
    if hwnd.is_null() {
        append_log("[main] 关机哨兵窗口创建失败——仅损失关机期的 panic 防线，不影响功能");
    }
}

/// 哨兵窗口的过程：只认 `WM_ENDSESSION`(TRUE)，其余全交默认过程。
#[cfg(target_os = "windows")]
unsafe extern "system" fn session_watch_wnd_proc(
    hwnd: windows_sys::Win32::Foundation::HWND,
    msg: u32,
    wp: usize,
    lp: isize,
) -> isize {
    use windows_sys::Win32::UI::WindowsAndMessaging::{DefWindowProcW, WM_ENDSESSION};
    if msg == WM_ENDSESSION && wp != 0 {
        // 先关门再落盘：闸门立刻挡住后续自发投递，flush 保住退出路径的最后几行
        set_exiting();
        append_log("[main] 系统关机/注销：收到 ENDSESSION，进程即将退出");
        // ✓ 局域网关停必须投在闸门之后、flush 线程之前（判据与「为什么不是仪式」见
        //   `lan_control::request_shutdown`）：flush 窗口内 tokio 运行时仍活着，actor 还
        //   能把这枚动作 poll 掉；投在 `exit(0)` 之后就是空投。本函数只有 `hwnd`，
        //   故走与 `audio_notify` / `a2dp_sink` 同族的无参入口。
        crate::lan_control::request_shutdown();
        // 投播关停紧随局域网：同一条判据（`dlna::request_shutdown`），本函数只有 `hwnd`，
        // 故同样走无参入口。
        crate::dlna::request_shutdown();
        std::thread::spawn(|| {
            flush_log();
            crate::config::flush_persist();
            std::process::exit(0);
        });
        return 0;
    }
    DefWindowProcW(hwnd, msg, wp, lp)
}

// ── 原生崩溃自取证 ──────────────────────────────────────────

/// 原生崩溃取证目录的安装期快照。安装时机在 setup（主线程、早期），
/// 故此处只缓存 [`logs_dir`] 的结果，过滤器内不再派生任何路径。
#[cfg(target_os = "windows")]
static CRASH_LOG_DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// 原生层未处理异常的崩溃过滤器：安装点在 main.rs setup。
///
/// ✗ 过滤器内**只许**直接系统调用与直写文件：不许走日志队列（写线程可能已死）、
///   不许碰任何锁（崩溃线程可能正持着 audio/config/taskbar 的锁，等锁 = 取证
///   线程自己挂死，最后什么都不剩）。
/// ✓ 依据：本仓 release 为 `panic = "abort"`，Rust panic 走 `__fastfail` **绕过**
///   SEH 过滤器（panic 已由既有钩子写 panic_*.txt）；能到达这里的只有原生
///   硬异常（AV / 非法指令等）——正是用户侧「无 panic 文件的闪退」缺的那块证据。
/// ✓ 落盘顺序：先 txt（异常码 / 出错模块 / IP / 线程，最小必成），再 minidump
///   （尽力而为——堆若已损坏转储会失败，txt 仍在）。文件命名按 pid：一个进程
///   至多触发一次（返回后进程即终止），不会互相覆盖；`is_managed_log_name`
///   不含此命名 ⇒ 保留策略不清扫，与 panic_*.txt 同口径。
/// ✓ 返回 `EXCEPTION_CONTINUE_SEARCH`(0)：取证后交还系统默认流程（WER 照常），
///   对 WebView2 / 杀软回调等其它组件零干扰。
#[cfg(target_os = "windows")]
pub fn install_native_crash_capture() {
    static INSTALLED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    if INSTALLED.set(()).is_err() {
        return;
    }
    let _ = CRASH_LOG_DIR.set(logs_dir());
    use windows_sys::Win32::System::Diagnostics::Debug::SetUnhandledExceptionFilter;
    unsafe { SetUnhandledExceptionFilter(Some(native_crash_filter)) };
}

/// SEH 过滤器本体（判据见 [`install_native_crash_capture`]）。
#[cfg(target_os = "windows")]
unsafe extern "system" fn native_crash_filter(
    info: *const windows_sys::Win32::System::Diagnostics::Debug::EXCEPTION_POINTERS,
) -> i32 {
    use std::io::Write as _;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::Diagnostics::Debug::{
        MiniDumpNormal, MiniDumpWriteDump, MINIDUMP_EXCEPTION_INFORMATION,
    };

    let Some(dir) = CRASH_LOG_DIR.get() else {
        return 0;
    };
    // 目录可能被用户手动删掉（logs/ 由日志子系统按需重建，过滤器等不到那一刻）；
    // 已存在时 create_dir_all 是零开销的 Ok，失败则两个落盘都会失败——best effort
    let _ = std::fs::create_dir_all(dir);
    let pid = std::process::id();
    let tid = unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() };
    let code = if info.is_null() || unsafe { (*info).ExceptionRecord }.is_null() {
        0
    } else {
        unsafe { (*(*info).ExceptionRecord).ExceptionCode }
    };
    let ip = crash_ip(info);
    let module = ip.and_then(module_for_address);

    // 1) txt：最小必成
    let mut text = format!(
        "[{}] 原生崩溃（未处理异常）\n进程={} 线程={}\n异常码=0x{:08X}\n",
        chrono_str(),
        pid,
        tid,
        code as u32
    );
    // ✗ 匹配必须穷尽且不含 panic 路径——过滤器里任何 panic（=fastfail）都丢证据
    match (ip, module.as_ref()) {
        (Some(addr), Some((name, base, off))) => text.push_str(&format!(
            "IP=0x{addr:016X} 模块={name}\n基址=0x{base:016X} 偏移=0x{off:X}\n"
        )),
        (Some(addr), None) => text.push_str(&format!(
            "IP=0x{addr:016X} 模块=未知（不在已加载模块范围内）\n"
        )),
        (None, _) => text.push_str("IP=未知（上下文缺失或架构未适配）\n"),
    }
    if let Ok(mut f) = std::fs::File::create(dir.join(format!("native_crash_{pid}.txt"))) {
        let _ = f.write_all(text.as_bytes());
        let _ = f.sync_all();
    }

    // 2) minidump：尽力而为。句柄经 std File 取得，避免直接用 CreateFileW 绑定
    if !info.is_null() {
        if let Ok(f) = std::fs::File::create(dir.join(format!("native_crash_{pid}.dmp"))) {
            let param = MINIDUMP_EXCEPTION_INFORMATION {
                ThreadId: tid,
                // 过滤器签名收 *const，转储结构要 *mut——同一份 OS 数据，仅去 const
                ExceptionPointers: info.cast_mut(),
                ClientPointers: 0, // FALSE：异常记录就在本进程内存
            };
            unsafe {
                MiniDumpWriteDump(
                    windows_sys::Win32::System::Threading::GetCurrentProcess(),
                    pid,
                    f.as_raw_handle(),
                    MiniDumpNormal,
                    &param,
                    std::ptr::null(),
                    std::ptr::null(),
                );
            }
        }
    }
    0 // EXCEPTION_CONTINUE_SEARCH
}

/// 崩溃指令指针：按架构从 CONTEXT 取（x86_64=Rip，aarch64=Pc）。
#[cfg(target_os = "windows")]
fn crash_ip(
    info: *const windows_sys::Win32::System::Diagnostics::Debug::EXCEPTION_POINTERS,
) -> Option<usize> {
    let ctx = unsafe { (*info).ContextRecord };
    if ctx.is_null() {
        return None;
    }
    #[cfg(target_arch = "x86_64")]
    {
        Some(unsafe { (*ctx).Rip } as usize)
    }
    #[cfg(target_arch = "aarch64")]
    {
        Some(unsafe { (*ctx).Pc } as usize)
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        None
    }
}

/// 在已加载模块表中定位地址：返回 (模块文件全路径, 基址, 偏移)。
///
/// ✗ 只按 EnumProcessModules + GetModuleInformation 的「基址 ≤ addr < 基址+镜像尺寸」
///   区间判定，不猜；返回 None 表示地址不在任何已加载模块内。
#[cfg(target_os = "windows")]
fn module_for_address(addr: usize) -> Option<(String, usize, usize)> {
    use windows_sys::Win32::Foundation::HMODULE;
    use windows_sys::Win32::System::ProcessStatus::{
        K32EnumProcessModules, K32GetModuleFileNameExW, K32GetModuleInformation, MODULEINFO,
    };
    let proc = unsafe { windows_sys::Win32::System::Threading::GetCurrentProcess() };
    let mut modules = [std::ptr::null_mut() as HMODULE; 1024];
    let mut needed = 0u32;
    let ok = unsafe {
        K32EnumProcessModules(
            proc,
            modules.as_mut_ptr(),
            std::mem::size_of_val(&modules) as u32,
            &mut needed,
        )
    };
    if ok == 0 {
        return None;
    }
    let count = (needed as usize / std::mem::size_of::<HMODULE>()).min(modules.len());
    for h in &modules[..count] {
        let mut mi = MODULEINFO {
            lpBaseOfDll: std::ptr::null_mut(),
            SizeOfImage: 0,
            EntryPoint: std::ptr::null_mut(),
        };
        if unsafe {
            K32GetModuleInformation(proc, *h, &mut mi, std::mem::size_of::<MODULEINFO>() as u32)
        } == 0
        {
            continue;
        }
        let base = mi.lpBaseOfDll as usize;
        if addr < base || addr >= base + mi.SizeOfImage as usize {
            continue;
        }
        let mut name = [0u16; 1024];
        unsafe { K32GetModuleFileNameExW(proc, *h, name.as_mut_ptr(), name.len() as u32) };
        // 返回值不消费：改用 NUL 扫描截断，对「含/不含终止符」两种返回语义都成立
        let len = name.iter().position(|&c| c == 0).unwrap_or(name.len());
        let file = String::from_utf16_lossy(&name[..len]);
        return Some((file, base, addr - base));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// 退出竞态闸原语：默认关、置位后闩住（后台投递点判据的唯一来源）。
    #[test]
    fn exiting_flag_defaults_false_and_latches_true() {
        assert!(!is_exiting());
        set_exiting();
        assert!(is_exiting());
    }

    /// 每个用例独立的临时路径（沿用仓库既有写法：temp_dir + tag + pid）
    fn tmp_path(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("peritray_logsink_{}_{}", tag, std::process::id()))
    }

    fn lines(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| format!("{}\n", s)).collect()
    }

    /// MSIX 落点策略：`%LOCALAPPDATA%\Packages\<PFN>\LocalState`。
    ///
    /// 这条拼法是本次修复的**全部要害**。`LocalState` 是包容器里的**真实物理路径**，
    /// 只有它同时满足「打包进程写得进」与「`explorer.exe`（**非**打包进程）打得开」。
    /// 本机已在包身份下实测：写 `%LOCALAPPDATA%\<任意名>` 会被重定向到
    /// `…\LocalCache\Local\<任意名>`，**那个虚拟路径本身并不存在** ⇒
    /// 若改用 `%LOCALAPPDATA%\<标识>`，「查看日志」依旧打不开。
    #[test]
    fn msix_local_state_path_follows_container_layout() {
        let got = msix_local_state_from(
            std::path::Path::new(r"C:\Users\u\AppData\Local"),
            "Vendor.App_abc123",
        );
        assert_eq!(
            got,
            std::path::PathBuf::from(
                r"C:\Users\u\AppData\Local\Packages\Vendor.App_abc123\LocalState"
            ),
            "必须落在 Packages\\<PFN>\\LocalState（真实物理路径）"
        );
        assert!(
            !got.to_string_lossy().contains("LocalCache"),
            "不得落在 LocalCache 下：那是虚拟化重定向的落点，explorer 打不开"
        );
    }

    /// 三个持久化目录必须**同源**——都挂在 `writable_root()` 之下。
    ///
    /// 本次缺陷的形态正是「三处各自以 `exe_dir()` 为根」：只改一处就会留下
    /// 另外两处继续往只读的包目录里写（静默失败）。
    #[test]
    fn writable_root_is_the_parent_of_persisted_dirs() {
        let root = writable_root();
        assert_eq!(logs_dir(), root.join("logs"));
        assert_eq!(data_dir(), root.join("data"));
        // 诊断用途：MSIX 端到端验收时，用 `Invoke-CommandInDesktopPackage` 在**包身份下**
        // 运行本测试二进制（`--nocapture`）即可读出包内的真实取值
        // （应为 `…\Packages\<PFN>\LocalState`），无需为验收改任何代码。
        eprintln!("[process] writable_root = {}", root.display());
        eprintln!("[process] logs_dir     = {}", logs_dir().display());
        eprintln!("[process] data_dir     = {}", data_dir().display());
    }

    /// 非 MSIX 环境下 `writable_root()` 必须与 `exe_dir()` 同值 ⇒ 老用户零迁移。
    ///
    /// `cargo test` 的进程不在 MSIX 包上下文中，故本用例覆盖的正是 NSIS 那一支；
    /// 若有人在包身份下跑它，下面的断言会**立刻失败**并说明前提不成立，
    /// 而不是给出一条看似通过、实则无意义的结论。
    #[test]
    fn writable_root_equals_exe_dir_outside_package() {
        assert!(
            !crate::windows::is_msix_context(),
            "本用例只在非包上下文下有意义（在 MSIX 包身份下运行时请过滤掉它）"
        );
        assert_eq!(
            writable_root(),
            exe_dir(),
            "非 MSIX 下可写根必须仍是 exe 目录"
        );
    }

    /// 丢弃计数只在**首次**丢弃时返回 true ⇒ 告警只打一次，
    /// 不会在日志风暴中把 stderr 刷爆。
    #[test]
    fn note_drop_only_reports_first_drop() {
        let counter = AtomicU64::new(0);
        assert!(note_drop(&counter), "第一次丢弃应返回 true（需要告警）");
        assert!(!note_drop(&counter), "第二次起不应再返回 true");
        assert!(!note_drop(&counter));
        assert_eq!(counter.load(Ordering::Relaxed), 3, "计数须如实累计");
    }

    #[test]
    fn managed_log_name_accepts_only_own_formats() {
        // 三种本应用产出的形态
        assert!(is_managed_log_name("debug_20260918.log"), "按天命名");
        assert!(is_managed_log_name("debug_once_12345.log"), "仅一次模式");
        assert!(is_managed_log_name("debug.log"), "历史根目录命名");

        // 用户自己放进 logs/ 的文件 —— 判据核心：这类文件任何策略下都不得删除
        assert!(
            !is_managed_log_name("debug_user.log"),
            "不应动用户的 debug_* 文件"
        );
        assert!(
            !is_managed_log_name("debug_2024_notes.log"),
            "非 8 位日期不算本应用格式"
        );
        assert!(
            !is_managed_log_name("debug_once_backup.log"),
            "pid 必须是纯数字"
        );
        assert!(!is_managed_log_name("debug_once_.log"), "空 pid 不算");
        assert!(
            !is_managed_log_name("debug_20260918.txt"),
            "扩展名必须是 .log"
        );
        assert!(
            !is_managed_log_name("mydebug_20260918.log"),
            "前缀必须完全匹配"
        );
        assert!(!is_managed_log_name("debug_2026091.log"), "7 位日期不算");
        assert!(!is_managed_log_name("debug_202609181.log"), "9 位日期不算");
    }

    #[test]
    fn should_delete_log_respects_retention_boundary() {
        use crate::config::LogRetention;
        // 以「今天 = 第 N 天」构造，避免依赖真实日期
        let today = days_from_civil(2026, 9, 18);

        // 三天保留：9/15（差 3 天，恰好到界）删；9/16（差 2 天）留
        assert!(should_delete_log(
            "debug_20260915.log",
            LogRetention::ThreeDays,
            today
        ));
        assert!(
            !should_delete_log("debug_20260916.log", LogRetention::ThreeDays, today),
            "差 2 天 < 3 天，必须保留"
        );
        // 边界另一侧：差 4 天同样删
        assert!(should_delete_log(
            "debug_20260914.log",
            LogRetention::ThreeDays,
            today
        ));

        // 一天保留
        assert!(should_delete_log(
            "debug_20260917.log",
            LogRetention::OneDay,
            today
        ));
        assert!(!should_delete_log(
            "debug_20260918.log",
            LogRetention::OneDay,
            today
        ));

        // 「仅一次」：任何本应用日志都删（活动文件由调用方按文件名排除）
        assert!(should_delete_log(
            "debug_20260918.log",
            LogRetention::Once,
            today
        ));
        assert!(should_delete_log(
            "debug_once_999.log",
            LogRetention::Once,
            today
        ));

        // 非本应用文件：**任何保留策略下都不删**
        for r in [
            LogRetention::Once,
            LogRetention::OneDay,
            LogRetention::ThreeDays,
            LogRetention::OneWeek,
            LogRetention::OneMonth,
        ] {
            assert!(
                !should_delete_log("debug_user.log", r, today),
                "用户的文件在任何保留策略下都不该被删（策略 {:?}）",
                r
            );
        }
    }

    #[test]
    fn should_delete_log_removes_legacy_non_dated_names() {
        use crate::config::LogRetention;
        let today = days_from_civil(2026, 9, 18);
        // 历史格式无日期可比 ⇒ 直接视为过期
        assert!(should_delete_log(
            "debug.log",
            LogRetention::OneMonth,
            today
        ));
        assert!(should_delete_log(
            "debug_once_777.log",
            LogRetention::OneMonth,
            today
        ));
    }

    #[test]
    fn should_delete_log_tolerates_future_dates() {
        use crate::config::LogRetention;
        // 未来日期（时钟回拨/篡改）差值 ≤ 0，不该被判过期而删掉
        let today = days_from_civil(2026, 9, 18);
        assert!(!should_delete_log(
            "debug_20261231.log",
            LogRetention::OneDay,
            today
        ));
    }

    /// 跨批次追加：同一路径多次 `write_batch` 不得截断已有内容
    /// （若误用 `create(true)` 而漏掉 `append(true)`，本用例会红）。
    #[test]
    fn write_batch_appends_across_calls() {
        let path = tmp_path("append").with_extension("log");
        std::fs::remove_file(&path).ok();
        let mut sink = LogSink::default();
        sink.write_batch(&path, &lines(&["first", "second"]));
        sink.write_batch(&path, &lines(&["third"]));
        let content = std::fs::read_to_string(&path).expect("日志文件应存在");
        assert_eq!(content, "first\nsecond\nthird\n");
        std::fs::remove_file(&path).ok();
    }

    /// 路径变化（跨天轮转 / `log_once` 切换）时必须换文件写：
    /// 旧文件保持原样，新行全部落到新文件。
    /// 这条钉的是句柄缓存的轮转逻辑——漏掉轮转会把新日志写进旧文件。
    #[test]
    fn write_batch_switches_file_when_path_changes() {
        let a = tmp_path("switch_a").with_extension("log");
        let b = tmp_path("switch_b").with_extension("log");
        std::fs::remove_file(&a).ok();
        std::fs::remove_file(&b).ok();
        let mut sink = LogSink::default();
        sink.write_batch(&a, &lines(&["into_a"]));
        sink.write_batch(&b, &lines(&["into_b"]));
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "into_a\n");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "into_b\n");
        std::fs::remove_file(&a).ok();
        std::fs::remove_file(&b).ok();
    }

    /// **进程重启后必须追加到当天已有日志，不得截断**。
    /// 新 `LogSink`（等价于新进程）打开已存在的文件时须保留原有内容——
    /// 若把 `append(true)` 漏成 `truncate(true)`，用户重启一次就丢掉当天全部历史，
    /// 而这正是排查「启动期问题」时最需要的那段日志。
    #[test]
    fn fresh_sink_appends_to_existing_file() {
        let path = tmp_path("restart").with_extension("log");
        std::fs::remove_file(&path).ok();
        LogSink::default().write_batch(&path, &lines(&["from_previous_run"]));
        LogSink::default().write_batch(&path, &lines(&["from_this_run"]));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "from_previous_run\nfrom_this_run\n"
        );
        std::fs::remove_file(&path).ok();
    }

    /// 父目录不存在时须自动创建（首启、日志目录被清理后都会走到）
    #[test]
    fn write_batch_creates_missing_parent_dir() {
        let dir = tmp_path("mkdir");
        std::fs::remove_dir_all(&dir).ok();
        let path = dir.join("nested").join("debug.log");
        let mut sink = LogSink::default();
        sink.write_batch(&path, &lines(&["hello"]));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "hello\n");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 打不开目标（此处指向一个已存在的目录）时：不得 panic，也不得写坏进程状态。
    #[test]
    fn write_batch_failure_does_not_panic() {
        let dir = tmp_path("open_fail");
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        let mut sink = LogSink::default();
        // 目标是目录 ⇒ OpenOptions 必然失败
        sink.write_batch(&dir, &lines(&["should not land"]));
        // 再写一次，确认失败后 sink 处于可继续使用的状态
        sink.write_batch(&dir, &lines(&["still no panic"]));
        assert!(dir.is_dir(), "失败路径不应破坏目标");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 端到端冒烟：入队 → 写线程落盘 → `flush_log()` 返回后内容必须在文件里。
    ///
    /// 走 `enqueue` 而非 `append_log`，是为了绕开日志级别开关
    /// （`LOG_LEVEL` 是 `config.rs` 的私有静态量，单测里没有初始化配置的入口），
    /// 直接验证这条链路本身。
    ///
    /// 本用例的判别力在于「写线程确实启动、确实把队列落到 `log_path()`、
    /// `flush_log` 确实能等到排空」——它抓不住「flush 提前返回」这类竞态
    /// （那种情况下断言可能碰巧成立），那属于契约而非断言能覆盖的范围。
    #[test]
    fn enqueued_lines_reach_disk_after_flush() {
        let path = log_path();
        let before = std::fs::read_to_string(&path).unwrap_or_default();
        let marker = format!("peritray_b5_probe_{}", std::process::id());
        enqueue(format!("{}\n", marker));
        flush_log();
        let after = std::fs::read_to_string(&path).unwrap_or_default();
        assert!(
            after.len() > before.len(),
            "flush 返回后日志文件应已增长（写线程未落盘？）"
        );
        assert!(after.contains(&marker), "标记行必须已落盘: {}", marker);
    }

    // ═══════════════════════════════════════════════════════════════
    // 活动性探测（`is_file_in_use` / `clean_log_dir`）
    //
    // 修的是这条真实缺陷：`retention = once` 时，第二个实例启动会删掉
    // 主实例正在写的 `debug_once_{主pid}.log`（主实例的写线程仍缓存着句柄，
    // 后续日志写进「已从目录删除」的文件 ⇒ 磁盘有数据但目录里看不见）。
    // 触发路径是用户双击图标这一最高频操作。
    // ═══════════════════════════════════════════════════════════════

    /// 探测的前提：默认共享模式下打开的 `File` 会让 `share_mode(0)` 打开失败。
    /// 本机实测该失败为 raw=32（`ERROR_SHARING_VIOLATION`），且 `kind()` 是
    /// `Uncategorized` 而非 `PermissionDenied` ⇒ 判据不能只看 `kind()`。
    #[test]
    fn is_file_in_use_detects_held_file() {
        let path = tmp_path("inuse").with_extension("log");
        std::fs::remove_file(&path).ok();
        std::fs::write(&path, b"x\n").unwrap();

        // 无人持有 ⇒ 未占用
        assert!(!is_file_in_use(&path), "无人持有的文件不该判为占用");

        // 持有中（默认共享模式）⇒ 占用
        let mut holder = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .unwrap();
        holder.write_all(b"holding\n").unwrap();
        assert!(is_file_in_use(&path), "被持有的文件必须判为占用");

        // 释放 ⇒ 恢复为未占用（证明探测反映的是实时状态，不是一次性结果）
        drop(holder);
        assert!(!is_file_in_use(&path), "句柄释放后不该再判为占用");

        std::fs::remove_file(&path).ok();
    }

    /// 文件不存在时判为「未占用」：否则首次启动（日志目录为空）会把
    /// 「不存在」当成占用，虽不致命但会让计数与日志误导排查方向。
    #[test]
    fn is_file_in_use_false_for_missing_file() {
        let path = tmp_path("inuse_missing").with_extension("log");
        std::fs::remove_file(&path).ok();
        assert!(!is_file_in_use(&path), "不存在的文件应判为未占用");
    }

    /// **核心回归**：被另一个写入者持有的过期日志不得被删除，同时其余过期日志
    /// 必须照常删掉（后者是正控——否则「没删」可能只是清理压根没跑）。
    #[test]
    fn clean_log_dir_skips_file_held_by_another_writer() {
        use crate::config::LogRetention;
        let dir = tmp_path("clean_held");
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        let today = days_from_civil(2026, 9, 18);

        // 两个都该被删的文件：一个被持有（模拟另一实例的活动日志），一个无人持有
        let held = dir.join("debug_once_4242.log");
        let idle = dir.join("debug_once_4243.log");
        // 用户的文件：任何策略下都不该被碰（在新代码路径上的回归）
        let user = dir.join("debug_user.log");

        let mut holder = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&held)
            .unwrap();
        holder.write_all(b"still writing\n").unwrap();
        std::fs::write(&idle, b"stale\n").unwrap();
        std::fs::write(&user, b"mine\n").unwrap();

        // current_name = None 即「站在第二实例的视角看主实例的日志」
        let out = clean_log_dir(&dir, LogRetention::Once, None, today);

        // 先断言「文件是否还在」：注入验证失败时，报错信息才能直接指向缺陷本身，
        // 而不是停在「计数不对」这种间接信号上。
        assert!(
            held.exists(),
            "✗ 被另一写入者持有的日志不得被删除（修复前此处会红）"
        );
        assert!(
            !idle.exists(),
            "无人持有的过期日志应被删除（证明清理确实在跑）"
        );
        assert!(user.exists(), "用户的 debug_user.log 任何情况下都不该被删");
        assert_eq!(out.in_use, 1, "被持有的文件必须计入跳过计数");
        assert_eq!(out.deleted, 1, "无人持有的过期文件必须被删掉（正控）");

        drop(holder);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 按天命名下同样受益：主实例跨过午夜后仍在写昨天的文件，而第二实例的
    /// `current_name` 已是今天 ⇒ 文件名排除失效，只有探测能挡住。
    #[test]
    fn clean_log_dir_skips_held_previous_day_log() {
        use crate::config::LogRetention;
        let dir = tmp_path("clean_prevday");
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        let today = days_from_civil(2026, 9, 18);

        let held = dir.join("debug_20260917.log");
        let mut holder = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&held)
            .unwrap();
        holder.write_all(b"crossed midnight\n").unwrap();

        let out = clean_log_dir(
            &dir,
            LogRetention::OneDay,
            Some(std::ffi::OsStr::new("debug_20260918.log")),
            today,
        );

        assert!(held.exists(), "✗ 被持有的跨天日志不得被删除");
        assert_eq!(out.in_use, 1, "昨天的活动日志应被探测挡住");
        assert_eq!(out.deleted, 0, "不该删掉任何被持有的文件");

        drop(holder);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 第一道防线：本进程的日志即使尚未建立句柄（写线程惰性启动）也不得删。
    /// 该文件此刻**无人持有** ⇒ 只有文件名判据能保住它，故本用例专测该判据。
    #[test]
    fn clean_log_dir_skips_current_file_by_name() {
        use crate::config::LogRetention;
        let dir = tmp_path("clean_current");
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        let today = days_from_civil(2026, 9, 18);

        let current = dir.join("debug_once_7777.log");
        std::fs::write(&current, b"mine\n").unwrap();
        assert!(!is_file_in_use(&current), "前提：该文件此刻未被持有");

        let out = clean_log_dir(
            &dir,
            LogRetention::Once,
            Some(std::ffi::OsStr::new("debug_once_7777.log")),
            today,
        );

        assert_eq!(out.deleted, 0, "当前日志不得被删");
        assert!(out.in_use == 0, "它没被占用，不该计入 in_use");
        assert!(current.exists(), "✗ 按文件名排除失效时此处会红");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// 模块定位的自检（函数地址必落在本测试进程的已加载模块内）：
    /// 回填的「基址+偏移」必须还原原地址，模块名必须是本测试可执行文件；
    /// 乱地址必须判 None。
    ///
    /// ✗ 这是过滤器取证质量的下限——若此处拿不到本 exe，用户机器上同样
    ///   拿不到任何出错模块。
    #[cfg(target_os = "windows")]
    #[test]
    fn module_for_address_finds_own_exe_and_rejects_junk() {
        let addr = module_for_address as fn(usize) -> Option<(String, usize, usize)> as usize;
        let Some((name, base, off)) = module_for_address(addr) else {
            panic!("函数地址 {addr:#x} 未命中任何已加载模块");
        };
        assert_eq!(base + off, addr, "基址+偏移必须还原原地址");
        assert!(
            name.to_lowercase().ends_with(".exe"),
            "定位到的模块应为本测试可执行文件，实际：{name}"
        );
        assert!(
            module_for_address(0x1000).is_none(),
            "低位乱地址不得命中任何模块"
        );
    }

    /// 活体验证专用目录（固定名，验收脚本先清空再跑）。
    #[cfg(target_os = "windows")]
    fn crash_capture_e2e_dir() -> std::path::PathBuf {
        std::env::temp_dir().join("peritray_crash_capture_e2e")
    }

    /// 活体验证正例（`cargo test native_capture_writes -- --ignored --nocapture`）：
    /// 装上过滤器后触发**真实**原生 AV，进程随之终止，但必须先落盘取证文件。
    ///
    /// ✗ 必须独立进程运行（与其它 ignored 测试合跑会因 CRASH_LOG_DIR 已被占用而
    ///   跳过）——过滤器是进程级的，无法按测试隔离。
    /// 依据：null 写入 = 0xC0000005，IP 落在本测试 exe 内 ⇒ 模块定位应命中本 exe。
    /// 配套验收脚本：`node tools/local/verify-native-crash-capture.mjs`（负例在此
    /// 脚本中先跑：未装过滤器的进程触发同款 AV 不得产生任何文件）。
    #[cfg(target_os = "windows")]
    #[test]
    #[ignore = "故意触发原生 AV：进程会随之崩溃（活体验证专用）"]
    fn native_capture_writes_evidence_on_real_av() {
        let dir = crash_capture_e2e_dir();
        if CRASH_LOG_DIR.set(dir).is_err() {
            eprintln!("[skip] CRASH_LOG_DIR 已被占用（与其他测试合跑）——请独立进程运行");
            return;
        }
        install_native_crash_capture();
        eprintln!("[crash] 即将触发原生 AV（null 写入），本行之后进程应死并落盘取证");
        unsafe { std::ptr::null_mut::<u8>().write_volatile(42) };
        eprintln!("[crash] 不可达：AV 之后不应有代码执行到此处");
    }

    /// 活体验证负例（`cargo test native_av_without -- --ignored --nocapture`）：
    /// **不装**过滤器的进程触发同款 AV，必须不产生任何取证文件——
    /// 证明正例的文件确实来自本过滤器，而非 WER 或其他机制。
    #[cfg(target_os = "windows")]
    #[test]
    #[ignore = "故意触发原生 AV：进程会随之崩溃（活体验证负例）"]
    fn native_av_without_capture_writes_nothing() {
        if CRASH_LOG_DIR.get().is_some() {
            eprintln!("[skip] CRASH_LOG_DIR 已被占用（与其他测试合跑）——请独立进程运行");
            return;
        }
        eprintln!("[crash] 未装过滤器，即将触发原生 AV（null 写入）");
        unsafe { std::ptr::null_mut::<u8>().write_volatile(42) };
        eprintln!("[crash] 不可达：AV 之后不应有代码执行到此处");
    }
}
