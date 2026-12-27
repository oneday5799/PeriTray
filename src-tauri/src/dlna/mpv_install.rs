//! DLNA 快速安装 mpv：钉版常量与参数组装（纯函数层）+ 下载→解压→验货→收编→回写流水线。
//!
//! 依赖：`std::path`、`windows-sys`（`Win32_System_Registry`，只读 HKCU Internet Settings）、
//!   `dlna::{desired_from_config, runtime::{probe_mpv, read_version, AppSink, Supervisor,
//!   ProbeResult, INSTALL_EVENT}, model::{make_error, DlnaError, DlnaOptions}}`、
//!   `process::{append_log, append_verbose_log, writable_root}`、`state::lock_unpoisoned`、`tokio`
//! 提供：`PINNED_URL` / `PINNED_BYTES` / `INSTALL_TIMEOUT_SECS` 三枚常量，
//!   `build_curl_args` / `build_tar_args` / `parse_system_proxy` / `read_registry_proxy` /
//!   `classify_curl_failure` / `find_mpv_exe` 六个纯函数，
//!   `InstallProgress`（进度事件载荷）与 `install`（流水线唯一入口）
//!
//! ✓ 信任链 = 用户显式触发 + HTTPS + 官方仓 + 钉版钉字节 + 版本验货，✗ 无哈希校验。
//!   依据：GitHub release 资产不发布官方 sha256，自引 GPG 或哈希链违背「零新增 crate」，
//!   边界如实写在此处而不是藏进发布注记。
//!   位置：纯层只产参数与判据（✗ 不碰进程与文件系统写入）；进程编排、文件写入与回写全在
//!   下面的流水线段，两段的分工只在此处声明一次。

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::dlna::desired_from_config;
use crate::dlna::model::{make_error, DlnaError, DlnaOptions};
use crate::dlna::runtime::{
    probe_mpv, read_version, AppSink, ProbeResult, Supervisor, INSTALL_EVENT,
};
use crate::process::{append_log, append_verbose_log, writable_root};
use crate::state::lock_unpoisoned;

// ── 钉版常量 ────────────────────────────────────────────

/// 判据：安装包只有这一枚 URL。
/// ✗ 不得改用 GitHub 的 latest 接口解析。
/// ✗ 不得接受用户自定义源。
/// 依据：latest 把「装到哪个版本」交给外部时序，同一次点击在两天后会落到不同的二进制上，
///   字节数判据随之失真；追新动作 = 人工核对上游发布后改这两行常量随发版走。
/// 位置：URL 与长度成对，✗ 不得只改一枚（版本与字节数错配会让每一趟都判失败）——
///   成对性由 `pinned_url_and_bytes_move_as_a_pair` 钉住。
pub const PINNED_URL: &str =
    "https://github.com/mpv-player/mpv/releases/download/v0.42.0/mpv-v0.42.0-x86_64-pc-windows-msvc.zip";

/// 判据：下载收尾按本值对齐字节数，不符 ⇒ 清档全量重下一趟，再不符即判失败。
/// 依据：28,696,222 = 本机对该官方资产 HEAD 实测的 `Content-Length`（65.7MB 的
///   mingw32-full 包被否——要小包）。
/// 位置：与 `PINNED_URL` 同批更新；闸门消费点在 `Stage::download`。
pub const PINNED_BYTES: u64 = 28_696_222;

/// 判据：curl 的 `--max-time` 与后续进程等待同源取本值，✗ 不得在 argv 或超时判断里另写数字。
/// 依据：GitHub 直连实测「21s 慢速」与「超时」并存，900s 覆盖 27MB 在最慢档下的落盘时间，
///   同时给续传留够窗口（单趟上限越短，一次正常下载越容易被切碎成多趟重试）。
/// 位置：argv 侧在 `build_curl_args`，等待侧在 `run_tool` 的截止线。
pub const INSTALL_TIMEOUT_SECS: u64 = 900;

// ── argv 组装 ───────────────────────────────────────────

/// 判据：curl argv 的唯一组装点，返回序即契约（前两位 `-L --fail`，末位恒为钉版 URL）。
/// 依据：`-C -` 续传是硬要求——断流后删档重下 27MB 是纯浪费；`--fail` 让 4xx/5xx 以非零码
///   退出，否则 curl 把错误页当正文写进 `.part` 并返回 0（长度判据会把它当成「下完了」）；
///   `-L` 是 GitHub 资产跳转对象存储的必需位，`--proto-redir https` 把这同一跳锁回 TLS——
///   收尾只对齐 `PINNED_BYTES` 的**字节数**而非摘要，允许重定向降级到明文就等于把
///   「路径上谁能决定落盘内容」交回给中间人（GitHub 资产链全程 https，锁死不会误伤续传）。
/// 位置：调用侧只拼程序名 `curl.exe` 与本返回值（`Stage::curl_once`）；程序名到绝对路径的
///   解析只在 `tool_program`（判据见那里）。
/// ✓ 路径经 `to_string_lossy` 失真（临时目录含非 UTF-8 字节）时，本趟必然下不到钉定字节数
///   ⇒ 落 `install-net` 让用户重试；✗ 不得为它另开 `OsString` 的第二条 argv 口径。
pub(crate) fn build_curl_args(part: &Path, proxy: Option<&str>) -> Vec<String> {
    let mut args = vec![
        "-L".to_string(),
        "--fail".to_string(),
        "--proto-redir".to_string(),
        "https".to_string(),
        "-C".to_string(),
        "-".to_string(),
        "--retry".to_string(),
        "3".to_string(),
        "--max-time".to_string(),
        INSTALL_TIMEOUT_SECS.to_string(),
    ];
    if let Some(proxy) = proxy {
        // ✓ 前缀在此拼死 `http://`：协议筛选只在 `parse_system_proxy` 做过一次，
        //   argv 这侧不再判协议（两处各判必然改一半）。
        args.push("-x".to_string());
        args.push(format!("http://{proxy}"));
    }
    args.push("-o".to_string());
    args.push(part.to_string_lossy().into_owned());
    args.push(PINNED_URL.to_string());
    args
}

/// 判据：tar argv 的唯一组装点；用 `-xf` 让 bsdtar 按内容自识别容器，✗ 不写死 `-xzf`。
/// 依据：Win10 1803+ 自带的 `tar.exe` 是 bsdtar，按 magic 探测格式，官方包换容器时命令不必改；
///   深度上界与包内布局的假设见 `find_mpv_exe`，✗ 不靠 `--strip-components` 抹平层级。
/// 位置：调用侧只拼程序名 `tar.exe` 与本返回值（`Stage::tar_once`），程序名到绝对路径的解析
///   只在 `tool_program`；解压目录的建与清在 `Stage::extract`。
/// ✓ 与 `build_curl_args` 同一条 `to_string_lossy` 失真判据（失真 ⇒ 本趟解不出东西，
///   落 `install-unzip` 可重试），✗ 不得在桩位侧另拼一份 argv。
pub(crate) fn build_tar_args(zip: &Path, out_dir: &Path) -> Vec<String> {
    vec![
        "-xf".to_string(),
        zip.to_string_lossy().into_owned(),
        "-C".to_string(),
        out_dir.to_string_lossy().into_owned(),
    ]
}

// ── 工具定位 ────────────────────────────────────────────

/// 判据：`curl.exe` / `tar.exe` 一律按 `<系统根>\System32\<名>` 的绝对路径起，根目录只按
///   `SystemRoot` → `WINDIR` 的顺序取（空串等同缺失），两者都取不到 ⇒ `None`，调用侧按
///   「缺工具」档收尾；✗ 不得退回裸程序名让 `CreateProcess` 去搜。
/// 依据：裸名的搜索序是**应用目录**在先、`PATH` 在后——安装目录里落一支同名 `curl.exe`
///   就能静默劫持整趟下载与解压，用户 PATH 上的 git/MSYS 版本也会更早命中（同名的第三方
///   curl 行为与超时位不同，故障不可复现）。系统根目录不可写死 `C:\Windows`：系统盘不是恒为 C。
///   `curl.exe` 与 `tar.exe` 自 Win10 1803 起随系统装进 System32，那里取不到就是环境异常，
///   报错优于借 PATH 赌一把。本判据按 **x64 进程口径**成立：32 位构建会被 WOW64 文件重定向
///   引到 `SysWOW64`（那里没有这两枚工具，落缺工具档）——现发行物只出 x64，若未来出 32 位
///   档，这条不是缺陷是口径。
/// 位置：本函数是纯拼装（可直打），读环境变量的腿只在 `tool_program_from_env`，起进程只在
///   `Stage::run_tool`——✗ 两条腿各自 `Command::new("curl.exe")` 会让本判据失效。
fn tool_program(
    system_root: Option<&OsStr>,
    windir: Option<&OsStr>,
    program: &str,
) -> Option<PathBuf> {
    let root = [system_root, windir]
        .into_iter()
        .flatten()
        .find(|v| !v.is_empty())?;
    let mut path = PathBuf::from(root);
    path.push("System32");
    path.push(program);
    Some(path)
}

/// 从进程环境取系统根目录后交给 `tool_program`（判据与依据都在那里）。
fn tool_program_from_env(program: &str) -> Option<PathBuf> {
    tool_program(
        std::env::var_os("SystemRoot").as_deref(),
        std::env::var_os("WINDIR").as_deref(),
        program,
    )
}

// ── 系统代理 ────────────────────────────────────────────

/// 判据：只接受 http 型代理值——分号多协议形态取 `http=` 段，无 `=` 的裸 `host:port` 整值
///   接受，只有 socks 一档 ⇒ `None`（走直连）。
/// 依据：`ProxyServer` 有两种真实形态（`1.2.3.4:8888` 与
///   `http=1.2.3.4:8888;https=1.2.3.4:8888;socks=1.2.3.4:8888`）；curl 把 `-x` 的裸值按 HTTP
///   代理处理，把 socks 端点当 http 代理交上去会让整趟下载 100% 失败 ⇒ 宁走直连。
/// 位置：协议筛选只做这一处，`build_curl_args` 不再判。
pub(crate) fn parse_system_proxy(raw: Option<&str>) -> Option<String> {
    let raw = raw.map(str::trim).filter(|s| !s.is_empty())?;
    if !raw.contains('=') {
        return Some(raw.to_string());
    }
    raw.split(';').find_map(|seg| {
        let (scheme, value) = seg.trim().split_once('=')?;
        // ✓ 整段等值比较而不是前缀匹配：`https=` 也以 `http` 开头，前缀判定会把 TLS
        //   代理端点当成 http 代理交出去。
        scheme
            .eq_ignore_ascii_case("http")
            .then_some(value.trim())
            .filter(|v| !v.is_empty())
            .map(str::to_string)
    })
}

/// 判据：`ProxyEnable` 非 1 时**不看** `ProxyServer`——用户关掉代理却留着旧值是常态。
/// ✓ 只读不写；任何一步失败一律 `None`，静默走直连，✗ 不得为此报错或改配置。
/// 依据：代理只是让 GitHub 直连更容易成功的加速手段，读不到注册表不是一种「用户可处理的失败」。
/// 位置：注册表侧的唯一读点；值到代理串的口径在 `parse_system_proxy`；流水线取用点在
///   `Stage::proxy`（测试档从 `InstallHooks::proxy` 直接喂出口值）。
pub(crate) fn read_registry_proxy() -> Option<String> {
    let raw = read_proxy_server_value()?;
    parse_system_proxy(Some(&raw))
}

/// `ProxyServer` 的读缓冲上界（UTF-16 码元数）。
/// 判据：超长即视为「无可用代理」返回 `None`，✗ 不得把截断的前半段当值用。
/// 依据：真实最长形态是 `http=…;https=…;socks=…` 三段，远小于 512；缓冲不够时
///   `RegQueryValueExW` 返回 `ERROR_MORE_DATA`，本函数据此自然落 `None`。
const PROXY_VALUE_MAX_U16S: usize = 512;

/// 读 `HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings` 的 `ProxyServer`
/// 原始值（未过协议筛选）。
/// 判据：`RegOpenKeyExW` 成功后，到 `RegCloseKey` 之间 ✗ 不得出现提前 `return`——
///   句柄泄漏在这条路上没有任何补偿手段（本函数跑在安装的后台腿上，一次装不回来就漏一次）。
/// 判据：值类型只收 `REG_SZ`，✗ 不得放行 `REG_EXPAND_SZ`。
/// 依据：系统写入方（IE / 设置面板）落的就是 `REG_SZ`；`REG_EXPAND_SZ` 意味着值里可能带
///   `%VAR%`，本函数不做环境变量展开，未展开的串交给 curl `-x` 会让整趟下载必然失败——
///   宁可按「无可用代理」走直连。
/// 位置：读法姿势照 `windows.rs::system_dark_mode`（同一套 `KEY_READ` + `RegQueryValueExW`）。
#[cfg(target_os = "windows")]
fn read_proxy_server_value() -> Option<String> {
    use windows_sys::core::w;
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY_CURRENT_USER, KEY_READ, REG_DWORD,
        REG_SZ,
    };

    unsafe {
        let mut hkey = std::ptr::null_mut();
        let status = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings"),
            0,
            KEY_READ,
            &mut hkey,
        );
        if status != 0 {
            return None;
        }
        let mut enable: u32 = 0;
        let mut enable_size = std::mem::size_of::<u32>() as u32;
        let mut enable_kind: u32 = REG_DWORD;
        let enable_status = RegQueryValueExW(
            hkey,
            w!("ProxyEnable"),
            std::ptr::null_mut(),
            &mut enable_kind,
            &mut enable as *mut u32 as *mut u8,
            &mut enable_size,
        );
        let mut buf = [0u16; PROXY_VALUE_MAX_U16S];
        let mut value_size = (buf.len() * std::mem::size_of::<u16>()) as u32;
        let mut value_kind: u32 = REG_SZ;
        let value_status = RegQueryValueExW(
            hkey,
            w!("ProxyServer"),
            std::ptr::null_mut(),
            &mut value_kind,
            buf.as_mut_ptr() as *mut u8,
            &mut value_size,
        );
        RegCloseKey(hkey);
        if enable_status != 0
            || value_status != 0
            || enable_kind != REG_DWORD
            || enable != 1
            || value_kind != REG_SZ
        {
            return None;
        }
        // 长度含结尾 NUL，去掉后再交给解析（`trim` 只处理空白，NUL 不是空白）。
        let len = (value_size as usize / std::mem::size_of::<u16>()).min(buf.len());
        String::from_utf16(&buf[..len])
            .ok()
            .map(|s| s.trim_end_matches('\0').to_string())
    }
}

#[cfg(not(target_os = "windows"))]
fn read_proxy_server_value() -> Option<String> {
    None
}

// ── 失败分档与包内搜索 ──────────────────────────────────

/// 判据：「系统缺 curl/tar」只按 CreateProcess 失败判，其余（非零码、无码）一律归下载失败。
/// 依据：Windows 没有 Unix 的 127「命令未找到」一档——可执行文件不存在时 CreateProcess 直接
///   失败、进程从未取得退出码，按退出码猜会把缺工具误判成网络故障（用户会去查代理）。
/// 位置：错误码字面量与语言包键的同源对账在 `model.rs::ERROR_CODES`；本函数的消费点只有
///   `Stage::curl_once`（解压腿的同款分档见 `classify_tar_failure`，✗ 不得合成一张带参数的表）。
pub(crate) fn classify_curl_failure(
    create_process_failed: bool,
    exit_code: Option<i32>,
) -> &'static str {
    if create_process_failed {
        return "install-no-tool";
    }
    // ⚠ 退出码的具体值不参与分档：curl 的 6（DNS）/ 7（连接）/ 22（HTTP）/ 28（超时）在界面上
    //   只有一句「下载失败」；留这个入参是让调用点显式承认「取到码也没有第四档」，
    //   ✗ 不得为消警告把它删掉（签名与流水线的取值点成对）。
    let _ = exit_code;
    "install-net"
}

/// 判据：与 `classify_curl_failure` 共用「缺工具只按 CreateProcess 失败判」这一条判据，
///   差别只在第二档落 `install-unzip`——下载失败与解压失败在界面上是两句话。
/// 依据：Windows 无 127 一档（同 `classify_curl_failure` 的依据），tar 的非零退出码
///   （读不了容器 / 目标盘写满 / 路径过长）在用户侧都是同一句「解压失败」。
/// 位置：本函数的消费点只有 `Stage::tar_once`。
pub(crate) fn classify_tar_failure(
    create_process_failed: bool,
    exit_code: Option<i32>,
) -> &'static str {
    if create_process_failed {
        return "install-no-tool";
    }
    let _ = exit_code;
    "install-unzip"
}

/// 包内搜索的深度上界（解压根记 0）。
/// 依据：官方 msvc 包解出是 `mpv-v0.42.0-x86_64-pc-windows-msvc/` 单层包裹形态，
///   再留两层挡住「包裹目录里还分层」的布局变化；超过两层的树不该是包内布局。
const MPV_EXE_MAX_DEPTH: usize = 2;

/// 判据：在解压目录内**由浅到深**找 `mpv.exe`（同层文件先判完再下钻），文件名比较大小写
///   不敏感，深度上界见 `MPV_EXE_MAX_DEPTH`，✗ 不跟随符号链接目录。
/// 依据：✗ 不得赌 zip 顶层有没有包裹目录——钉版资产当前是单层包裹，收编动作对两种布局都得成立；
///   不跟随符号链接是让包内一个指回解压根的链接无法把搜索变成环。
/// 位置：深度上界只在 `MPV_EXE_MAX_DEPTH` 一处，✗ 不得在调用侧再数一层；消费点在
///   `Stage::extract`（收编取的是它命中文件的**整个父目录**，✗ 不得只挪 exe）。
pub(crate) fn find_mpv_exe(dir: &Path) -> Option<PathBuf> {
    /// 判据：文件名按 ASCII 大小写不敏感等值比较，✗ 不得用 `starts_with` 一类前缀匹配
    ///   （`mpv.exe.bak` 会顶掉真身）。
    fn is_mpv_exe(path: &Path) -> bool {
        path.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("mpv.exe"))
    }

    /// 判据：`depth` 是**当前目录**相对根的层数；只有 `depth < MPV_EXE_MAX_DEPTH` 的目录才下钻。
    /// 依据：`entry.file_type()` 不跟随链接，符号链接的 `is_file()` 与 `is_dir()` 都是 false
    ///   ⇒ 天然落在两个分支之外被跳过。
    fn scan(dir: &Path, depth: usize) -> Option<PathBuf> {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return None;
        };
        let mut subdirs = Vec::new();
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if file_type.is_file() {
                if is_mpv_exe(&path) {
                    return Some(path);
                }
            } else if file_type.is_dir() && depth < MPV_EXE_MAX_DEPTH {
                subdirs.push(path);
            }
        }
        for sub in &subdirs {
            if let Some(hit) = scan(sub, depth + 1) {
                return Some(hit);
            }
        }
        None
    }

    scan(dir, 0)
}

// ── 流水线：单飞与节拍 ──────────────────────────────────

/// 单飞忙位：同一时刻只许一趟安装在动 `deps/`。
/// 依据：两趟并发会同写 `.mpv-download.part` 并争抢 `deps/mpv` 的改名权，收编结果取决于
///   谁最后落地——界面回「已安装」而目录里装的是另一趟的产物。
/// 位置：抢占只长在 `claim`，释放只长在 `Slot::drop`，✗ 调用侧不得手写 `store(false)`。
static BUSY: AtomicBool = AtomicBool::new(false);

/// 下载趟数上界（一趟续传 + 一趟清档全量重下）。
/// 依据：两趟字节数都不符即判失败——再多趟只是把慢速网络下的等待成倍抬高。
const DOWNLOAD_ROUNDS: usize = 2;

/// 进度采样节拍（毫秒）。
/// 依据：钉定 28,696,222 字节在最慢实测档下 500ms 的增量足够让百分比每秒动两次，
///   再密只是把 `fs::metadata` 的调用次数往上抬。
const SAMPLE_MS: u64 = 500;

/// 等待外部工具时的轮询间隔（毫秒）：进程收尾的感知延迟上界就是这个数。
const TOOL_POLL_MS: u64 = 50;

/// 工具自身封顶之外再留的宽限秒数（截止线的求和口径见 `tool_deadline_secs`）。
/// 判据：等待截止线到点必须主动 `kill` 后回收，✗ 不得 `wait()` 到底。
/// 依据：挂住的进程不让忙位释放，用户只能重启程序才能再点一次（架构纪律 9 要单调超时自愈）；
///   `--max-time` 只管得住 curl 自己，tar 没有任何上限，故截止线是解压腿唯一的封顶。
/// 位置：宽限数值只在此处一枚，✗ 不得在 curl 与 tar 两条腿各写一个截止线。
const TOOL_GRACE_SECS: u64 = 30;

/// 判据：等待外部工具的截止线秒数 = 工具自身上限 + 宽限，是全仓唯一求和点（两条腿共用）。
/// 依据：tar 腿无 `--max-time`，本截止线是它唯一封顶 ⇒ 必须严格 > `INSTALL_TIMEOUT_SECS`，否则
///   解压跑满封顶前就退会把没解完的包放行；守它的用例见 `tool_deadline_secs_leaves_grace_beyond_cap`。
/// 位置：消费点只在 `run_tool` 的 `deadline`，✗ 不得在两条腿各写一个截止线。
fn tool_deadline_secs() -> u64 {
    INSTALL_TIMEOUT_SECS + TOOL_GRACE_SECS
}

/// 判据：下载百分比 = `min(已落字节 × 100 / 钉定字节, 99)`，纯算术、无副作用。
/// 依据：上限取 99 是给「下完」留一档——真正落 `PINNED_BYTES` 由 `Stage::download` 的等值闸门单独
///   判，进度条不到 100 免生「满了却没进解压」的误解；`saturating_mul` 防超大读数把乘法溢出成 0。
///   守它的用例见 `sample_pct_saturates_below_hundred`。
/// 位置：pct 公式只在此一处，`Stage::pct` 只做「取字节数 → 交本函数」。
fn sample_pct(bytes: u64) -> u8 {
    (bytes.saturating_mul(100) / PINNED_BYTES).min(99) as u8
}

/// 进度事件的三档 phase 字面量（`pct` 只有 `downloading` 档给出，余两档为 `None`）。
/// 位置：前端订阅口径按这三个名字取值，✗ 不得在 `report` 调用点写裸串。
const PHASE_DOWNLOADING: &str = "downloading";
const PHASE_EXTRACTING: &str = "extracting";
const PHASE_VERIFYING: &str = "verifying";

/// 安装进度的事件载荷（事件名 = `runtime::INSTALL_EVENT`）。
#[derive(Clone, Debug, serde::Serialize)]
pub(crate) struct InstallProgress {
    pub phase: &'static str,
    pub pct: Option<u8>,
}

/// 桩位别名：一趟外部工具的替身——入参是它这一趟该动的路径（curl 收 `.part`、tar 收解压目录），
/// 出口与 `run_tool` 同形：`(CreateProcess 失败, 退出码)`，分档仍归 `classify_*_failure`。
type ToolStub = Box<dyn Fn(&Path) -> Result<(), (bool, Option<i32>)> + Send + Sync>;

/// 外部动作注入档：三枚桩位 + 两枚读数桩，生产侧恒为 `None`（走真进程与真注册表）。
/// ✓ 字段不挂 `#[cfg(test)]`：两种编译档跑的是同一条读取路径，桩位在生产里只是永远为空，
///   ✗ 不得为测试另开一条「真读」口径（两处各改一半是这类缝最常见的下场）。
/// 依据：curl / tar / 版本读取都要起进程，字节数与注册表代理是环境态——不注入就没法把
///   「字节数两趟不符」「回滚」这类臂钉成可证伪的单测。
/// 位置：桩的取用点全在 `Stage` 的各步骤里，写入点只在单测。
#[derive(Default)]
pub(crate) struct InstallHooks {
    /// 一趟 curl：入参是 `.part` 路径，出口 `(CreateProcess 失败, 退出码)`。
    curl: Mutex<Option<ToolStub>>,
    /// 一趟 tar：入参是解压目录，桩内自己铺包内布局。
    tar: Mutex<Option<ToolStub>>,
    /// 逐趟喂字节数闸门与采样的序列（耗尽取末值）。
    part_len: Mutex<Option<Vec<u64>>>,
    /// 系统代理的出口值三档（`None` 桩位 = 真读注册表 / `Some(None)` = 无代理 / `Some(Some)` = 有）。
    proxy: Mutex<Option<Option<String>>>,
    /// `read_version` 的读数桩（两档：读到版本 / 读不出来）。
    version: Mutex<Option<Option<String>>>,
}

/// 一趟安装的落点与意图（构造一次，全程只读）。
#[derive(Clone)]
struct Plan {
    /// 当前配置里的用户意图（端口 / 网卡 / 名称三档原样回写）。
    intent: DlnaOptions,
    /// 工作根 = `writable_root()/deps`：临时件与成品都在它下面。
    deps: PathBuf,
}

impl Plan {
    /// 判据：生产档的意图只从 `desired_from_config` 取（Config→`DlnaOptions` 的唯一映射点）。
    fn live() -> Plan {
        Plan {
            intent: desired_from_config(),
            deps: writable_root().join("deps"),
        }
    }

    fn part(&self) -> PathBuf {
        self.deps.join(".mpv-download.part")
    }

    fn extract_dir(&self) -> PathBuf {
        self.deps.join(".mpv-extract")
    }

    fn target(&self) -> PathBuf {
        self.deps.join("mpv")
    }

    fn backup(&self) -> PathBuf {
        self.deps.join(".mpv-old")
    }
}

/// 收编成品（路径 + 验货那一次读到的版本号）。
struct Staged {
    path: PathBuf,
    version: String,
}

/// 步骤执行体：一次一趟，全程跑在 blocking 腿上。
#[derive(Clone)]
struct Stage {
    sink: AppSink,
    plan: Arc<Plan>,
    hooks: Arc<InstallHooks>,
}

impl Stage {
    /// 判据：进度事件的唯一投递点——事件名与载荷形状都在此处绑定，✗ 不得有第二处 `emit`。
    fn report(&self, phase: &'static str, pct: Option<u8>) {
        self.sink
            .emit(INSTALL_EVENT, &InstallProgress { phase, pct });
    }

    /// 读一次落盘字节数（文件不在 ⇒ 0，续传起点就是「零字节」而不是「不知道」）。
    fn file_bytes(path: &Path) -> u64 {
        std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
    }

    /// 判据：桩位有值时采样与闸门共用同一枚序列，✗ 不得在两处各读一次磁盘造出两个数。
    fn sample_bytes(&self) -> u64 {
        let guard = lock_unpoisoned(&self.hooks.part_len);
        if let Some(first) = guard.as_ref().and_then(|v| v.first()) {
            return *first;
        }
        drop(guard);
        Self::file_bytes(&self.plan.part())
    }

    /// 本趟收尾的字节数：桩序列按趟消费（不足时重复末值）。
    fn gate_bytes(&self) -> u64 {
        let mut guard = lock_unpoisoned(&self.hooks.part_len);
        if let Some(seq) = guard.as_mut() {
            if seq.len() > 1 {
                return seq.remove(0);
            }
            if let Some(last) = seq.first() {
                return *last;
            }
        }
        drop(guard);
        Self::file_bytes(&self.plan.part())
    }

    fn pct(&self) -> u8 {
        sample_pct(self.sample_bytes())
    }

    /// 判据：代理只在每趟 curl 组装 argv 时读一次，读不到即静默直连（判据见
    ///   `read_registry_proxy`）。
    fn proxy(&self) -> Option<String> {
        let guard = lock_unpoisoned(&self.hooks.proxy);
        if let Some(value) = guard.as_ref() {
            return value.clone();
        }
        drop(guard);
        read_registry_proxy()
    }

    /// 判据：外部工具的创建与等待只在此一处（curl 与 tar 共用），截止线到点 `kill` 后回收，
    ///   ✗ 不得留孤儿进程占着忙位。
    /// 依据：本函数跑在 `spawn_blocking` 的线程上，`thread::sleep` 不触架构纪律 14（禁的是
    ///   异步上下文）；`creation_flags(0x0800_0000)` 与 `read_version` 同旗，✗ 不得弹控制台窗口。
    /// 位置：截止线取 `tool_deadline_secs`，采样节拍取 `SAMPLE_MS`；程序名 → 绝对路径的解析
    ///   只在 `tool_program`（判据见那里），取不到即按缺工具出口回 `(true, None)`。
    /// 出口 `(CreateProcess 失败, 退出码)`：分档交给 `classify_curl_failure` /
    ///   `classify_tar_failure`，✗ 不得在此处挑错误码。
    /// ⚠ 三档覆盖形态：缺工具支（CreateProcess 失败 ⇒ `(true, None)`）由真起一支不存在的进程守住
    ///   （`run_tool_reports_missing_tool_by_create_failure`）；截止线求和与 pct 公式各由纯函数单测
    ///   守住；到点 `kill` 与 500ms 节拍的运行时动作要真挂满 930s 才触发，单测造它不划算，留真机清单。
    fn run_tool(&self, program: &str, args: &[String], sample: bool) -> (bool, Option<i32>) {
        let Some(path) = tool_program_from_env(program) else {
            append_log(&format!(
                "[dlna] 快速安装：SystemRoot 与 WINDIR 都取不到，无法定位 {program}"
            ));
            return (true, None);
        };
        let mut command = std::process::Command::new(&path);
        command
            .args(args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt as _;
            command.creation_flags(0x0800_0000);
        }
        let Ok(mut child) = command.spawn() else {
            append_log(&format!("[dlna] 快速安装：无法启动 {}", path.display()));
            return (true, None);
        };
        let deadline = Instant::now() + Duration::from_secs(tool_deadline_secs());
        let mut next_sample = Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return (false, status.code()),
                Ok(None) => {}
                // 依据：`try_wait` 的 Err 是「读不到状态」而非「进程还在跑」，按最保守的一档
                //   收尾（kill 失败只可能是进程已经退出 ⇒ 无状态后果，无处可报）。
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return (false, None);
                }
            }
            let now = Instant::now();
            if now >= deadline {
                append_log(&format!("[dlna] 快速安装：{program} 超时未收尾，已终止"));
                let _ = child.kill();
                let _ = child.wait();
                return (false, None);
            }
            if sample && now >= next_sample {
                self.report(PHASE_DOWNLOADING, Some(self.pct()));
                next_sample += Duration::from_millis(SAMPLE_MS);
            }
            std::thread::sleep(Duration::from_millis(TOOL_POLL_MS));
        }
    }

    /// 一趟 curl：桩位优先（单测），否则真跑 `curl.exe`。
    /// 判据：非零退出、超时、被杀一律同归下载失败，缺工具只按 CreateProcess 失败判
    ///   （分档唯一口径见 `classify_curl_failure`）。
    fn curl_once(&self) -> Result<(), &'static str> {
        let part = self.plan.part();
        let guard = lock_unpoisoned(&self.hooks.curl);
        if let Some(stub) = guard.as_ref() {
            // ⚠ 桩在持锁期间被调用：桩内 ✗ 不得再取 `InstallHooks` 的其它桩位
            //   （同线程重入 `Mutex` 会死锁），需要副作用时用外部 `Arc<AtomicUsize>` 计数。
            return stub(&part).map_err(|(missing, code)| classify_curl_failure(missing, code));
        }
        drop(guard);
        let args = build_curl_args(&part, self.proxy().as_deref());
        append_verbose_log(&format!(
            "[dlna] 快速安装：curl 起线，argv {} 段",
            args.len()
        ));
        let (missing, code) = self.run_tool("curl.exe", &args, true);
        if missing || code != Some(0) {
            return Err(classify_curl_failure(missing, code));
        }
        Ok(())
    }

    /// 删残档；删不掉只落一行日志——本趟已判定字节数不符，下一趟按现状续起仍由字节数闸门兜住。
    fn delete_part(&self) {
        let part = self.plan.part();
        let Err(err) = std::fs::remove_file(&part) else {
            return;
        };
        if part.exists() {
            append_log(&format!(
                "[dlna] 快速安装：残档未能删除，下一趟按现状续传: {err}"
            ));
        }
    }

    /// 判据：续传优先——curl 失败（含缺工具之外的网络档）时 ✗ 不删 `.part`，让下一趟接力；
    ///   只有「下完了但字节数不符」才清档全量重下（错误页写进残档会让续传从错偏移起跳）。
    /// 依据：断流重下 27MB 是纯浪费；两趟都不符即判失败，界面上是一句「下载失败」加可重试。
    /// 位置：趟数上界只在 `DOWNLOAD_ROUNDS`，✗ 不得在调用侧另加一趟。
    fn download(&self) -> Result<(), &'static str> {
        let mut tier = "install-net";
        for round in 0..DOWNLOAD_ROUNDS {
            self.report(PHASE_DOWNLOADING, Some(self.pct()));
            if let Err(err) = self.curl_once() {
                if err == "install-no-tool" {
                    return Err(err);
                }
                tier = err;
                continue;
            }
            let bytes = self.gate_bytes();
            if bytes == PINNED_BYTES {
                return Ok(());
            }
            append_log(&format!(
                "[dlna] 快速安装：第 {} 趟落盘 {bytes} 字节与钉定值不符，清档重下",
                round + 1
            ));
            self.delete_part();
            tier = "install-net";
        }
        Err(tier)
    }

    /// 一趟 tar：桩位优先，否则真跑 `tar.exe`；分档见 `classify_tar_failure`。
    fn tar_once(&self, out_dir: &Path) -> Result<(), &'static str> {
        let guard = lock_unpoisoned(&self.hooks.tar);
        if let Some(stub) = guard.as_ref() {
            return stub(out_dir).map_err(|(missing, code)| classify_tar_failure(missing, code));
        }
        drop(guard);
        let args = build_tar_args(&self.plan.part(), out_dir);
        let (missing, code) = self.run_tool("tar.exe", &args, false);
        if missing || code != Some(0) {
            return Err(classify_tar_failure(missing, code));
        }
        Ok(())
    }

    /// 判据：解压前 ✗ 不得留下上一趟的 `.mpv-extract` 残留——`find_mpv_exe` 会命中旧包里的
    ///   文件，把「这一趟没下完」伪装成「这一趟装好了」。
    /// 位置：清残留只在此处，收编侧不再清理解压目录（由 `cleanup` 负责）。
    fn extract(&self) -> Result<PathBuf, &'static str> {
        self.report(PHASE_EXTRACTING, None);
        let out = self.plan.extract_dir();
        if out.exists() {
            std::fs::remove_dir_all(&out).map_err(|_| "install-unzip")?;
        }
        std::fs::create_dir_all(&out).map_err(|_| "install-unzip")?;
        self.tar_once(&out)?;
        find_mpv_exe(&out).ok_or("install-no-exe")
    }

    /// 判据：版本读数优先取桩，生产走 `read_version`（同一条进程创建口径）。
    fn version_of(&self, exe: &Path) -> Option<String> {
        let guard = lock_unpoisoned(&self.hooks.version);
        if let Some(value) = guard.as_ref() {
            return value.clone();
        }
        drop(guard);
        read_version(&exe.to_string_lossy())
    }

    /// 收编：把 `mpv.exe` 所在**整个目录**改名进 `deps/mpv`，旧目录经 `.mpv-old` 备份并回滚。
    /// 判据：✗ 不得只挪 exe（同级 `libmpv-2.dll` 会被落下）；改名失败必须先复位旧目录再报错，
    ///   ✗ 不得留下「成品位置空着」的中间态（架构纪律 4）。
    /// 依据：同卷 `rename` 是目录项改名，字节不动 ⇒ 验货读到的版本对搬完的成品同样成立；
    ///   占用（旧进程 / 杀软句柄）在 Windows 上表现为 `AccessDenied`，归 `install-busy`。
    /// 位置：备份目录名只长在 `Plan::backup`。
    fn adopt(&self, exe: &Path) -> Result<PathBuf, &'static str> {
        let src = exe.parent().ok_or("install-no-exe")?;
        let name = exe.file_name().ok_or("install-no-exe")?.to_os_string();
        let target = self.plan.target();
        let backup = self.plan.backup();
        // 上一次的备份若还在 = 上一趟在删备份之前断了，先清掉才谈得上这一趟的改名。
        if backup.exists() {
            std::fs::remove_dir_all(&backup).map_err(|_| "install-busy")?;
        }
        let had_old = target.exists();
        if had_old && std::fs::rename(&target, &backup).is_err() {
            return Err("install-busy");
        }
        if std::fs::rename(src, &target).is_err() {
            // 回滚臂：旧目录必须回到成品位置，回滚本身再失败也只补一行日志——此刻用户看到的
            // 「没装上」就是真值，✗ 不得因为回滚失败改成报成功。
            if had_old && std::fs::rename(&backup, &target).is_err() {
                append_log("[dlna] 快速安装：收编失败且旧目录未能复位，请重启后再试");
            }
            return Err("install-busy");
        }
        if had_old {
            // 旧目录已经让位，删不掉只是留一份占位残档：下一趟收编的第一步会清它。
            if let Err(err) = std::fs::remove_dir_all(&backup) {
                append_log(&format!(
                    "[dlna] 快速安装：旧目录未能清理（下一趟会重试）: {err}"
                ));
            }
        }
        let staged = target.join(name);
        append_verbose_log(&format!(
            "[dlna] 快速安装：已收编到 {}",
            staged.to_string_lossy()
        ));
        Ok(staged)
    }

    /// 收尾清理临时件：失败只落日志（残档对下一趟是续传起点或解压前置清理对象，无状态后果）。
    fn cleanup(&self) {
        let part = self.plan.part();
        if part.exists() {
            let _ = std::fs::remove_file(&part);
        }
        let extract = self.plan.extract_dir();
        if extract.exists() {
            let _ = std::fs::remove_dir_all(&extract);
        }
    }

    /// 判据：步骤链固定为「建根 → 下载闸门 → 解压搜索 → 验货 → 收编 → 清临时件」，
    ///   ✗ 不得把验货挪到收编之后（把没验过的目录搬进成品位置）。
    /// 位置：本函数是整趟同步步骤的唯一编排点，异步侧只见 `run`。
    fn execute(&self) -> Result<Staged, &'static str> {
        std::fs::create_dir_all(&self.plan.deps).map_err(|err| {
            append_log(&format!("[dlna] 快速安装：工作根建不出来: {err}"));
            "install-busy"
        })?;
        self.download()?;
        let exe = self.extract()?;
        self.report(PHASE_VERIFYING, None);
        let version = self.version_of(&exe).ok_or("install-verify")?;
        let staged = self.adopt(&exe)?;
        self.cleanup();
        Ok(Staged {
            path: staged,
            version,
        })
    }
}

/// 忙位守卫：任何 `?` 早退都必然把位还回去。
/// 位置：释放只长在 `Drop`，✗ 调用侧不得手写 `store(false)`。
struct Slot<'a>(&'a AtomicBool);

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// 判据：抢占 = 一次 `compare_exchange`，抢到才给守卫；抢不到即「已有一次安装在跑」。
fn claim(flag: &AtomicBool) -> Option<Slot<'_>> {
    let got = flag
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok();
    got.then(|| Slot(flag))
}

/// 判据：回写给 `Supervisor::apply` 的意图只有两枚字段可变——`mpv_path` 落新成品、
///   `enabled` 恒为 `false`（安装不是开启），其余三字段原样取自当前意图。
/// 依据：走 `apply` 就复用 `commit_intent` 的落盘与 `config-changed` 广播，✗ 不得在安装腿
///   直接写配置（那是第二处写口，五字段必然改一半）。
/// 位置：`DlnaOptions` 的字段级复制只在此处（`..intent.clone()` 保证新增字段不会漏带）。
fn writeback_opts(intent: &DlnaOptions, exe: &Path) -> DlnaOptions {
    DlnaOptions {
        enabled: false,
        mpv_path: exe.to_string_lossy().into_owned(),
        ..intent.clone()
    }
}

/// 判据：一趟安装的骨架——幂等前置 → 单飞抢占 → 同步步骤链 → 回写，四段顺序不可调换
///   （✗ 不得在探测之前就抢忙位：命中幂等档时另一趟也该能立刻开始）。
/// 依据：两趟并发同过「探测未命中」时 `claim` 仍只放一个进安装腿、另一趟落 `install-busy`——
///   忙位只护文件动作，把只读的探测提到抢占前不削弱单飞；`probe_mpv` 的指定档失效不回退自动
///   档，故配置里已有可用路径时直接回显现探测值。进程创建与文件 I/O 全部进 `spawn_blocking`（纪律 6）。
/// 失败档取内部错误码字面量：六枚 `install-*` 必须与语言包键同批进 `model.rs::ERROR_CODES`，
///   ✗ 不得让码表长期缺项（缺项会被 `canonical_code` 归一成 `start-failed`，界面只剩兜底文案）。
/// 位置：`install` 的实体，忙位与钩子都从这里注入（单测传本地忙位与桩档）。
async fn run(
    supervisor: &Supervisor,
    plan: &Plan,
    hooks: &Arc<InstallHooks>,
    busy: &AtomicBool,
) -> Result<ProbeResult, &'static str> {
    // 幂等前置在抢占之前：探测只读（is_file + 版本读取），命中即回显，不占单飞位、不碰文件。
    let hint = plan.intent.mpv_path.clone();
    // 探测腿的 JoinError 按「没探到」继续安装链（探测炸 ≠ 装不上），✗ 不得据此判成占用而挡住安装。
    let probe = tokio::task::spawn_blocking(move || probe_mpv(&hint))
        .await
        .unwrap_or_else(|_| ProbeResult {
            found: false,
            path: String::new(),
            version: String::new(),
        });
    if probe.found {
        return Ok(probe);
    }
    let slot = claim(busy).ok_or("install-busy")?;
    let stage = Stage {
        sink: supervisor.sink(),
        plan: Arc::new(plan.clone()),
        hooks: Arc::clone(hooks),
    };
    // 主体腿的 JoinError = 本仓 blocking 腿自身 panic / 被取消，非目录占用；取既有 `start-failed` 档，
    //   ✗ 不得沿用 `install-busy`（design §4 该码义是「占用 / 已有一次安装在跑」，与实现不符）。
    let staged = tokio::task::spawn_blocking(move || stage.execute())
        .await
        .map_err(|_| "start-failed")??;
    let opts = writeback_opts(&plan.intent, &staged.path);
    // 判据：回写不成则整趟不算成功——✗ 不得在配置没接上时回 `Ok`（纪律 4「失败路径不留成功态」、
    //   AGENTS「写配置类失败不得静默」）。
    // 依据：`apply` 的唯一失败档是 `start-failed`（通道关 / 超时，见 `request`），✗ 不新造码；回写
    //   没成 ⇒ 盘上仍是旧失效路径而指定档不回退自动探测，再点重试会重下一趟，代价罕见且可接受。
    if let Err(err) = supervisor.apply(opts).await {
        append_log(&format!(
            "[dlna] 快速安装：已装好但配置回写未完成: {}",
            err.code
        ));
        return Err("start-failed");
    }
    drop(slot);
    Ok(ProbeResult {
        found: true,
        path: staged.path.to_string_lossy().into_owned(),
        version: staged.version,
    })
}

/// 快速安装入口：一趟完整流水线，进度经 `Supervisor` 自持的 sink 广播。
/// ✓ 六枚 `install-*` 失败码全部经 `make_error` 出界（本地化口径与其余命令同源）。
/// 依据：命令层只需 `install(&supervisor)`——sink 从 actor 取，✗ 不得再传 `AppHandle`
///   造第二条广播出口。
/// 位置：本函数是 `deps/` 与配置回写的唯一发起点；生产消费点只有 `commands::install_dlna_mpv`。
pub(crate) async fn install(supervisor: &Supervisor) -> Result<ProbeResult, DlnaError> {
    let plan = Plan::live();
    let hooks = Arc::new(InstallHooks::default());
    run(supervisor, &plan, &hooks, &BUSY)
        .await
        .inspect_err(|code| append_log(&format!("[dlna] 快速安装未成: {code}")))
        .map_err(make_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dlna::runtime::TestFixture;
    use std::sync::atomic::AtomicUsize;
    /// 判据：无代理档的 argv 必须同时带上钉版 URL、续传位、重试位、超时位、重定向协议锁与
    ///   落盘目标 `-o <part>`（`-o` 之后到 URL 之前不多不少一段）。
    /// 可证伪：摘掉 `-C -`、`--retry 3`，把 `--max-time` 换成写死的别的数字，删掉 `-o`
    ///   与其后的路径，或去掉 `--proto-redir https` ⇒ 本用例转红（漏 `-o` 时 curl 把 27MB
    ///   吐到 stdout，续传判据整体失效）。
    #[test]
    fn curl_args_carry_pin_resume_and_timeout() {
        let args = build_curl_args(Path::new(r"C:\t\a.part"), None);
        assert_eq!(args[0..2], ["-L", "--fail"]);
        assert!(args.windows(2).any(|w| w == ["-C", "-"]));
        assert!(args.windows(2).any(|w| w == ["--retry", "3"]));
        assert!(args.windows(2).any(|w| w == ["--max-time", "900"]));
        assert_eq!(
            args.iter().filter(|a| *a == "--proto-redir").count(),
            1,
            "重定向协议锁必须恰好一枚"
        );
        let redir = args.iter().position(|a| a == "--proto-redir").unwrap();
        assert_eq!(args[redir + 1], "https", "只许重定向落在 https");
        assert_eq!(args.last().unwrap(), PINNED_URL);
        assert!(!args.iter().any(|a| a == "-x"));
        let o = args.iter().position(|a| a == "-o").expect("-o slot");
        assert_eq!(args[o + 1], r"C:\t\a.part");
        assert_eq!(o + 2, args.len() - 1, "落盘目标之后只剩 URL");
    }

    /// 判据：tar argv 恒为 `-xf <包> -C <解压目录>` 四段成对，✗ 不得写死 `-xzf`。
    /// 可证伪：把 `-xf` 改成 `-xzf`（第二条转红）、丢掉 `-C` 或其后的目录（第一条转红）。
    #[test]
    fn tar_args_pair_content_probe_with_out_dir() {
        let args = build_tar_args(Path::new(r"C:\t\a.zip"), Path::new(r"C:\t\x"));
        assert_eq!(args, ["-xf", r"C:\t\a.zip", "-C", r"C:\t\x"]);
        assert!(!args.iter().any(|a| a.starts_with("-xz")));
    }
    /// 判据：有代理时注入的是 `-x http://<值>` 这一对，且它是 argv 里唯一的 `-x`；
    ///   代理腿插在协议锁之后，✗ 不得顶掉或复制 `--proto-redir https`。
    /// 可证伪：把前缀写成 `socks5://`、把值直接当 `-x` 的参数（漏前缀）、或让代理分支改写
    ///   协议锁位 ⇒ 本用例转红。
    #[test]
    fn curl_args_inject_http_proxy() {
        let args = build_curl_args(Path::new("x.part"), Some("127.0.0.1:7890"));
        let i = args.iter().position(|a| a == "-x").unwrap();
        assert_eq!(args[i + 1], "http://127.0.0.1:7890");
        assert_eq!(
            args.iter().filter(|a| *a == "-x").count(),
            1,
            "`-x` 只许出现一次（`--proto-redir` 的取值不得被误当成代理位）"
        );
        let redir = args.iter().position(|a| a == "--proto-redir").unwrap();
        assert_eq!(args[redir + 1], "https");
        assert!(redir < i, "协议锁在代理位之前，两对互不覆盖");
    }
    /// 判据：多协议形态只取 `http=` 段；裸 `host:port` 整值接受；只有 socks / 空串 / 无值 ⇒
    ///   `None`（走直连）。
    /// 可证伪：把 `eq_ignore_ascii_case` 改成前缀比较 ⇒ `https=` 在前的第二条断言转红
    ///   （首条输入里没有 `https=`，前缀比较同样落到 http 段，它守不住这条判据）；
    ///   把 socks-only 改成回落第一段 ⇒ 第四条转红。
    #[test]
    fn proxy_value_multi_protocol_takes_http_only() {
        assert_eq!(
            parse_system_proxy(Some("socks5=1.1.1.1:9;http=2.2.2.2:8")).as_deref(),
            Some("2.2.2.2:8")
        );
        assert_eq!(
            parse_system_proxy(Some("https=1.1.1.1:9;http=2.2.2.2:8")).as_deref(),
            Some("2.2.2.2:8")
        );
        assert_eq!(
            parse_system_proxy(Some("3.3.3.3:8080")).as_deref(),
            Some("3.3.3.3:8080")
        );
        assert_eq!(parse_system_proxy(Some("socks5=1.1.1.1:9")), None);
        assert_eq!(parse_system_proxy(Some("")), None);
        assert_eq!(parse_system_proxy(None), None);
    }
    /// 判据：两条腿的「缺工具」都只由 CreateProcess 失败决定，且它**优先于**退出码；
    ///   第二档各归各的（下载 ⇒ `install-net`、解压 ⇒ `install-unzip`）。
    /// 可证伪：把分档顺序改成先看退出码（`(true, Some(22))` 这条转红——缺工具会被误判成
    ///   网络故障，用户跑去查代理）；按 `exit_code == Some(127)` 判缺工具同样转红
    ///   （Windows 无这一档）；把两档合成一张表 ⇒ 末两条转红。
    #[test]
    fn failure_tiers_split_no_tool_from_net() {
        assert_eq!(classify_curl_failure(true, None), "install-no-tool");
        assert_eq!(classify_curl_failure(true, Some(22)), "install-no-tool");
        assert_eq!(classify_curl_failure(false, Some(22)), "install-net");
        assert_eq!(classify_curl_failure(false, None), "install-net");
        assert_eq!(classify_tar_failure(true, Some(1)), "install-no-tool");
        assert_eq!(classify_tar_failure(false, Some(1)), "install-unzip");
    }
    /// 判据：深度 0 / 1 / 2 三档布局都能命中，空树与深度 3 都判不中。
    /// 可证伪：把上界改成 1（第三档转红）或改成 3（末条转红）；只查根目录（第一档之外的转红）。
    /// ⚠ tempdir 手搓，✗ 不引 `tempfile` crate；各臂用 `t*` 子目录名隔离，末尾整体删除。
    #[test]
    fn zip_layout_search_three_depths_and_miss() {
        let mk = |rel: &[&str]| -> PathBuf {
            let dir = std::env::temp_dir()
                .join("pmv-zip-probe")
                .join(rel.join("/"));
            std::fs::create_dir_all(&dir).unwrap();
            dir.join("mpv.exe")
        };
        let hit0 = mk(&["t0"]); // 根下一层直放
        std::fs::write(&hit0, b"x").unwrap();
        let hit1 = mk(&["t1", "mpv-v0.42.0"]); // 单层包裹
        std::fs::write(&hit1, b"x").unwrap();
        let hit2 = mk(&["t2", "a", "b"]); // 两层包裹（深度上界）
        std::fs::write(&hit2, b"x").unwrap();
        mk(&["t3"]); // 空树：无 mpv.exe
        let base = std::env::temp_dir().join("pmv-zip-probe");
        assert_eq!(
            find_mpv_exe(&base.join("t0")).as_deref(),
            Some(hit0.as_path())
        );
        assert_eq!(
            find_mpv_exe(&base.join("t1")).as_deref(),
            Some(hit1.as_path())
        );
        assert_eq!(
            find_mpv_exe(&base.join("t2")).as_deref(),
            Some(hit2.as_path())
        );
        assert_eq!(find_mpv_exe(&base.join("t3")), None);
        let deep = mk(&["t4", "a", "b", "c"]); // 深度 3 ⇒ 界外
        std::fs::write(&deep, b"x").unwrap();
        assert_eq!(find_mpv_exe(&base.join("t4")), None);
        std::fs::remove_dir_all(&base).unwrap();
    }
    /// 判据：文件名按 ASCII 大小写不敏感**等值**命中（`MPV.EXE` 算命中），`mpv.exe.bak`
    ///   一类前缀相似名 ✗ 不得顶掉真身。
    /// 可证伪：把 `eq_ignore_ascii_case` 改成 `==` ⇒ 大写档转红；改成 `starts_with` ⇒
    ///   「只有 .bak」那一档转红（它证明 `.bak` 不是靠 read_dir 顺序侥幸落空的）。
    #[test]
    fn exe_name_match_is_case_insensitive_and_exact() {
        let base = sandbox("exe-name");
        std::fs::write(base.join("mpv.exe.bak"), b"x").unwrap();
        std::fs::write(base.join("MPV.EXE"), b"x").unwrap();
        assert_eq!(
            find_mpv_exe(&base).as_deref(),
            Some(base.join("MPV.EXE").as_path())
        );
        let only_bak = base.join("only-bak");
        std::fs::create_dir_all(&only_bak).unwrap();
        std::fs::write(only_bak.join("mpv.exe.bak"), b"x").unwrap();
        std::fs::write(only_bak.join("readme.txt"), b"x").unwrap();
        assert_eq!(find_mpv_exe(&only_bak), None);
        std::fs::remove_dir_all(&base).unwrap();
    }
    /// 判据：钉版三件事成对——URL 的版本段、由它拼出的资产名、该资产实测字节数。
    /// 可证伪：只把 URL 里的版本号改掉 ⇒ 资产名那条转红；只改 `PINNED_BYTES` ⇒ 末条转红
    ///   （错配只会让每一趟都判「字节数不符」，界面上没有一句真话）。
    #[test]
    fn pinned_url_and_bytes_move_as_a_pair() {
        let tag = PINNED_URL
            .split("/releases/download/")
            .nth(1)
            .and_then(|rest| rest.split('/').next())
            .expect("url tag segment");
        assert_eq!(tag, "v0.42.0");
        assert!(PINNED_URL.ends_with(&format!("mpv-{tag}-x86_64-pc-windows-msvc.zip")));
        assert_eq!(PINNED_BYTES, 28_696_222);
    }
    /// 判据：桩喂 `Some(Some(值))` ⇒ 该值进 argv 的 `-x`；桩喂 `Some(None)`（代理关闭 / 读不到）
    ///   ⇒ argv 里 ✗ 不得出现 `-x`；桩位为空才落真读注册表。
    /// 可证伪：把 `Stage::proxy` 改成无视桩恒走 `read_registry_proxy` ⇒ 首档转红；
    ///   把 `Some(None)` 当成「有代理但值为空」拼出 `http://` ⇒ 第二档转红。
    /// ⚠ 注册表读侧的三档分支（ProxyEnable 非 1 / 超长值 / 非 REG_SZ）留真机档核对，
    ///   本缝保证的是「流水线只经 `Stage::proxy` 取代理」这一条。
    #[test]
    fn proxy_hook_drives_curl_argv_both_ways() {
        let deps = sandbox("proxy-hook");
        for (fed, want) in [(Some("1.2.3.4:8888".to_string()), true), (None, false)] {
            let hooks = InstallHooks {
                proxy: Mutex::new(Some(fed)),
                ..Default::default()
            };
            let stage = stage_of(plan_at(deps.join("arm"), ""), hooks);
            let args = build_curl_args(&stage.plan.part(), stage.proxy().as_deref());
            assert_eq!(args.iter().any(|a| a == "-x"), want, "实际 {args:?}");
        }
        std::fs::remove_dir_all(&deps).unwrap();
    }
    /// 判据：字节数闸门两趟都不符 ⇒ `install-net`；超长同样不算下完；第一趟不符、第二趟对上
    ///   ⇒ 进解压且只解一趟。
    /// 可证伪：把趟数上界改成 1（短档只跑一趟 ⇒ 计数转红）；把闸门判据从「等值」改成「≥」
    ///   （超长档第一趟 `≥` 即放行 ⇒ 趟数由 2 变 1 且 `download` 转 `Ok` ⇒ 两条断言同时转红）。
    #[test]
    fn size_gate_redownloads_once_then_fails() {
        let deps = sandbox("size-gate");
        let rounds = Arc::new(AtomicUsize::new(0));
        let hooks = InstallHooks {
            curl: Mutex::new(Some(counted_tool(Arc::clone(&rounds)))),
            part_len: Mutex::new(Some(vec![PINNED_BYTES - 1, PINNED_BYTES - 1])),
            ..Default::default()
        };
        let stage = stage_of(plan_at(deps.join("a"), ""), hooks);
        assert_eq!(stage.download(), Err("install-net"));
        assert_eq!(rounds.load(Ordering::SeqCst), 2, "两趟都不符才判失败");

        // 超长一档 `[P+1, P+1]`：等值闸门判它不符 ⇒ 清档重下、两趟后仍 `install-net`。
        // 若闸门改成 `≥`，第一趟 `P+1 ≥ P` 即放行 ⇒ 只跑一趟并转 `Ok`，两条断言同时转红。
        let over = Arc::new(AtomicUsize::new(0));
        let hooks = InstallHooks {
            curl: Mutex::new(Some(counted_tool(Arc::clone(&over)))),
            part_len: Mutex::new(Some(vec![PINNED_BYTES + 1, PINNED_BYTES + 1])),
            ..Default::default()
        };
        let stage = stage_of(plan_at(deps.join("c"), ""), hooks);
        assert_eq!(stage.download(), Err("install-net"), "超长不算下完");
        assert_eq!(over.load(Ordering::SeqCst), 2, "超长档也跑满两趟才判失败");

        let curl_calls = Arc::new(AtomicUsize::new(0));
        let tar_calls = Arc::new(AtomicUsize::new(0));
        let hooks = InstallHooks {
            curl: Mutex::new(Some(counted_tool(Arc::clone(&curl_calls)))),
            tar: Mutex::new(Some(planting_tar(Arc::clone(&tar_calls)))),
            part_len: Mutex::new(Some(vec![PINNED_BYTES - 1, PINNED_BYTES])),
            version: Mutex::new(Some(Some("0.42.0".to_string()))),
            ..Default::default()
        };
        let stage = stage_of(plan_at(deps.join("b"), ""), hooks);
        let staged = stage.execute().expect("第二趟对上即走完整链");
        assert_eq!(curl_calls.load(Ordering::SeqCst), 2, "第一趟清档重下");
        assert_eq!(tar_calls.load(Ordering::SeqCst), 1, "闸门放行后才解压");
        assert_eq!(staged.path, stage.plan.target().join("mpv.exe"));
        assert!(!stage.plan.extract_dir().exists(), "成品落地后清临时件");
        std::fs::remove_dir_all(&deps).unwrap();
    }
    /// 判据：验货失败 ⇒ ✗ 不得收编（成品位置必须还是空的）；忙位在任何失败档都必须归还。
    /// 可证伪：把 `execute` 的验货挪到收编之后 ⇒ 「成品位置为空」这条转红；
    ///   把忙位改成手动 `store(false)` 漏在早退支 ⇒ 末条转红。
    #[tokio::test]
    async fn verify_failure_stops_before_adoption() {
        let deps = sandbox("verify-stop");
        let absent = deps.join("nowhere").join("mpv.exe");
        let (sink, events) = AppSink::recording();
        let mut desired = intent_with(&absent.to_string_lossy());
        desired.enabled = false;
        let sup = Supervisor::for_tests(sink, desired, TestFixture::default());
        let plan = plan_at(deps.clone(), &absent.to_string_lossy());
        let busy = AtomicBool::new(false);
        let hooks = Arc::new(InstallHooks {
            curl: Mutex::new(Some(counted_tool(Arc::new(AtomicUsize::new(0))))),
            tar: Mutex::new(Some(planting_tar(Arc::new(AtomicUsize::new(0))))),
            part_len: Mutex::new(Some(vec![PINNED_BYTES])),
            version: Mutex::new(Some(None)),
            ..Default::default()
        });
        assert_eq!(
            run(&sup, &plan, &hooks, &busy).await.unwrap_err(),
            "install-verify"
        );
        assert!(!deps.join("mpv").exists(), "验货未过不得收编");
        assert!(claim(&busy).is_some(), "失败路径必须归还忙位");
        let ev = lock_unpoisoned(&events);
        assert!(
            ev.iter().any(|e| e == "emit:dlna-mpv-install"),
            "失败档也要有进度可看"
        );
        assert!(
            !ev.iter().any(|e| e == "commit:disabled"),
            "失败档不得回写配置"
        );
        std::fs::remove_dir_all(&deps).unwrap();
    }
    /// 判据：忙位已占 ⇒ 立刻 `install-busy`。
    /// ✗ 抢占失败这一趟不得碰任何文件，也不得发进度事件。
    /// 可证伪：把 `claim` 换成「无条件置位」（`store(true)` 后照跑）⇒ 首条断言与「空目录」转红。
    #[tokio::test]
    async fn busy_flag_rejects_second_run() {
        let deps = sandbox("busy");
        let absent = deps.join("nowhere").join("mpv.exe");
        let (sink, events) = AppSink::recording();
        let mut desired = intent_with(&absent.to_string_lossy());
        desired.enabled = false;
        let sup = Supervisor::for_tests(sink, desired, TestFixture::default());
        let plan = plan_at(deps.clone(), &absent.to_string_lossy());
        let busy = AtomicBool::new(true);
        let hooks = Arc::new(InstallHooks::default());
        assert_eq!(
            run(&sup, &plan, &hooks, &busy).await.unwrap_err(),
            "install-busy"
        );
        assert!(
            std::fs::read_dir(&deps).unwrap().next().is_none(),
            "抢占失败不得动文件"
        );
        assert!(lock_unpoisoned(&events).is_empty(), "抢占失败不得发事件");
        std::fs::remove_dir_all(&deps).unwrap();
    }
    /// 判据：配置里已有可用路径 ⇒ 原样回显现探测值，幂等前置跑在抢占之前。
    /// ✗ 不得重装。
    /// ✗ 不得碰任何文件。
    /// ✗ 不得回写配置。
    /// ✗ 不得占住单飞忙位。
    /// 可证伪：把幂等前置挪回 BUSY 抢占之后 ⇒ 本例 `busy` 预置 `true`，重排后 `run` 落
    ///   `install-busy`、`.expect` 转红；found 腿若误抢忙位 ⇒ 「忙位仍占着」转红；删掉幂等短路
    ///   ⇒ 工具计数与「空目录」「无事件」三条转红。
    #[tokio::test]
    async fn idempotent_hit_skips_all_file_ops() {
        let deps = sandbox("idempotent");
        let hint = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let (sink, events) = AppSink::recording();
        let mut desired = intent_with(&hint);
        desired.enabled = false;
        let sup = Supervisor::for_tests(sink, desired, TestFixture::default());
        let curl_calls = Arc::new(AtomicUsize::new(0));
        let tar_calls = Arc::new(AtomicUsize::new(0));
        let hooks = Arc::new(InstallHooks {
            curl: Mutex::new(Some(counted_tool(Arc::clone(&curl_calls)))),
            tar: Mutex::new(Some(planting_tar(Arc::clone(&tar_calls)))),
            ..Default::default()
        });
        let plan = plan_at(deps.clone(), &hint);
        // 忙位预占：只有「幂等前置在抢占之前」才能不碰忙位即回 `Ok`。
        let busy = AtomicBool::new(true);
        let probe = run(&sup, &plan, &hooks, &busy)
            .await
            .expect("幂等档回 Ok，不受忙位预占影响");
        assert!(probe.found);
        assert_eq!(probe.path, hint);
        assert!(
            busy.load(Ordering::SeqCst),
            "命中幂等不得动忙位（抢占排在探测之后）"
        );
        assert_eq!(curl_calls.load(Ordering::SeqCst), 0);
        assert_eq!(tar_calls.load(Ordering::SeqCst), 0);
        assert!(
            std::fs::read_dir(&deps).unwrap().next().is_none(),
            "命中幂等不得建临时件"
        );
        let ev = lock_unpoisoned(&events);
        assert!(
            !ev.iter()
                .any(|e| e.starts_with("emit:dlna-mpv-install") || e == "commit:disabled"),
            "实际 {ev:?}"
        );
        std::fs::remove_dir_all(&deps).unwrap();
    }
    /// 判据：一趟成功的进度事件恒为「downloading → extracting → verifying」三档，且**全部**
    ///   落在配置回写之前；回写自身仍是「先落盘后广播」的既有次序。
    /// 可证伪：把 verifying 挪到 `adopt` 之后 ⇒ 次序断言转红；把 `pct` 在解压档也带上 ⇒
    ///   载荷形状断言转红。
    #[tokio::test]
    async fn progress_events_ordered_downloading_then_extracting_then_verifying() {
        let deps = sandbox("progress");
        let absent = deps.join("nowhere").join("mpv.exe");
        let (sink, events) = AppSink::recording();
        let mut desired = intent_with(&absent.to_string_lossy());
        desired.enabled = false;
        let sup = Supervisor::for_tests(sink, desired, TestFixture::default());
        let hooks = Arc::new(InstallHooks {
            curl: Mutex::new(Some(counted_tool(Arc::new(AtomicUsize::new(0))))),
            tar: Mutex::new(Some(planting_tar(Arc::new(AtomicUsize::new(0))))),
            part_len: Mutex::new(Some(vec![PINNED_BYTES])),
            version: Mutex::new(Some(Some("0.42.0".to_string()))),
            ..Default::default()
        });
        let plan = plan_at(deps.clone(), &absent.to_string_lossy());
        let probe = run(&sup, &plan, &hooks, &AtomicBool::new(false))
            .await
            .expect("流水线走通");
        assert_eq!(probe.version, "0.42.0");
        assert_eq!(
            probe.path,
            deps.join("mpv").join("mpv.exe").to_string_lossy()
        );
        let ev = lock_unpoisoned(&events);
        let at: Vec<usize> = ev
            .iter()
            .enumerate()
            .filter(|(_, e)| *e == "emit:dlna-mpv-install")
            .map(|(i, _)| i)
            .collect();
        assert_eq!(at.len(), 3, "实际 {ev:?}");
        let tail = &ev[at[2] + 1..];
        let commit = tail
            .iter()
            .position(|e| e == "commit:disabled")
            .expect("commit slot");
        assert!(
            !tail[..commit].iter().any(|e| e == "emit:dlna-mpv-install"),
            "回写之前进度已收齐"
        );
        assert_eq!(tail[commit + 1], "emit:config-changed", "先落盘再广播");
        drop(ev);
        let bodies = sup.sink().emit_bodies(INSTALL_EVENT);
        assert_eq!(bodies.len(), 3);
        assert!(bodies[0].contains(r#""phase":"downloading""#));
        assert!(bodies[0].contains(r#""pct""#));
        assert!(bodies[1].contains(r#""phase":"extracting""#));
        assert!(bodies[1].contains(r#""pct":null"#));
        assert!(bodies[2].contains(r#""phase":"verifying""#));
        assert!(bodies[2].contains(r#""pct":null"#));
        std::fs::remove_dir_all(&deps).unwrap();
    }
    /// 判据：回写意图五字段全钉——`mpv_path` 落新成品、`enabled` 恒假，`port` / `interface_id` /
    ///   `name` 三枚原样带走；✗ 不得只钉住 `enabled` 一位。
    /// ✗ 不得让路径位对着入参自比。
    /// 可证伪：`enabled` 沿用意图值（安装顺带开启服务）⇒ 首条转红；第二参喂旧意图路径或空串
    ///   ⇒ `mpv_path` 那条转红；三枚 pass-through 字段被改动 ⇒ 对应字面断言转红。
    #[test]
    fn writeback_opts_forces_off_and_keeps_other_fields() {
        let intent = intent_with(r"C:\old\mpv.exe");
        let out = writeback_opts(&intent, Path::new(r"C:\new\mpv.exe"));
        assert!(!out.enabled, "安装不等于开启");
        assert_eq!(out.mpv_path, r"C:\new\mpv.exe", "落新成品而非旧路径");
        assert_eq!(out.port, 17891, "端口原样带走");
        assert_eq!(out.interface_id, "eth-test", "网卡原样带走");
        assert_eq!(out.name, "living-room", "名称原样带走");
    }
    /// 判据：缺工具只由 CreateProcess 失败判——直接 `run_tool` 一支不存在的 exe 名，出口即
    ///   `(true, None)`（进程从未取得退出码）；映射 `install-no-tool` 由 `classify_*` 那一层钉。
    /// 依据：这是 design §2.2「工具不存在只按 CreateProcess 失败判」在真实进程位的唯一落点——
    ///   纯函数测的是映射、测不到 `spawn` 支；不存在的 exe 名系统即刻报 NotFound，无网络无文件
    ///   依赖、跨机可跑。
    /// 可证伪：把 `spawn` 失败支的 `(true, None)` 写成 `(false, None)` ⇒ 首条转红（缺工具会被
    ///   误判成网络故障）。
    #[test]
    fn run_tool_reports_missing_tool_by_create_failure() {
        let deps = sandbox("run-tool-missing");
        let stage = stage_of(plan_at(deps.clone(), ""), InstallHooks::default());
        assert_eq!(
            stage.run_tool("pmv-not-a-real-tool.exe", &[], false),
            (true, None)
        );
        assert_eq!(classify_curl_failure(true, None), "install-no-tool");
        std::fs::remove_dir_all(&deps).unwrap();
    }

    /// 判据：系统工具一律拼成 `<系统根>\System32\<名>`（绝对路径，✗ 任何形态都不得返回裸名）；
    ///   根目录按 `SystemRoot` → `WINDIR` 顺序取，空串等同缺失，两者都拿不出可用值 ⇒ `None`
    ///   （调用侧据此落缺工具档）。
    /// 可证伪：把拼装改成 `Some(PathBuf::from(program))` ⇒ 首条转红；把空串滤除去掉 ⇒ 第四条
    ///   转红（空 SystemRoot 会被当可用根，拼出以 `\` 开头的畸形路径）；把回落序数组里的
    ///   `windir` 摘掉 ⇒ 第三条转红；把末两条改成 `unwrap()` 兜底 ⇒ 兜底本身转红。
    #[test]
    fn tool_program_pins_the_absolute_system_copy() {
        let root = OsStr::new(r"C:\Windows");
        let curl = PathBuf::from(r"C:\Windows\System32\curl.exe");
        assert_eq!(
            tool_program(Some(root), None, "curl.exe"),
            Some(curl.clone())
        );
        assert_eq!(
            tool_program(Some(root), None, "tar.exe"),
            Some(PathBuf::from(r"C:\Windows\System32\tar.exe"))
        );
        assert_eq!(
            tool_program(None, Some(OsStr::new(r"D:\Win")), "tar.exe"),
            Some(PathBuf::from(r"D:\Win\System32\tar.exe")),
            "SystemRoot 缺失时按 WINDIR 回落，✗ 不得写死盘符"
        );
        assert_eq!(
            tool_program(Some(OsStr::new("")), Some(root), "curl.exe"),
            Some(curl),
            "空串 SystemRoot 等同缺失，必须继续往下找 WINDIR，✗ 不得当可用根拼出畸形路径"
        );
        assert_eq!(
            tool_program(Some(OsStr::new("")), Some(OsStr::new("")), "curl.exe"),
            None
        );
        assert_eq!(tool_program(None, None, "curl.exe"), None);
    }

    /// 判据：`run_tool` 只起 System32 下那份，✗ 不得把裸名交给 `CreateProcess` 去搜
    ///   （搜索序是应用目录 → 当前目录 → PATH，System32 排在很后）。
    /// 依据：`node.exe` 在 PATH 上（Node 是本仓 dev 与 CI 硬依赖）却必然不在 System32，
    ///   是现成的「裸名能起、绝对路径起不动」对照件。⚠ 对照件缺席时本用例早退而不是判红——
    ///   早退把「本机没装 Node」与「绝对路径约束被破坏」两种信号分开，✗ 不得合并成一条断言。
    /// 可证伪：把 `Command::new(&path)` 换回 `Command::new(program)` ⇒ 末条转红（会拿到
    ///   `(false, Some(0))`，说明安装腿真的可以被 PATH 上的同名件劫持）。
    #[test]
    fn run_tool_refuses_to_search_the_path() {
        let deps = sandbox("run-tool-system32");
        let stage = stage_of(plan_at(deps.clone(), ""), InstallHooks::default());
        let bare_launches = std::process::Command::new("node.exe")
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map(|mut child| {
                let _ = child.wait();
            })
            .is_ok();
        if !bare_launches {
            std::fs::remove_dir_all(&deps).unwrap();
            return;
        }
        let args = vec!["--version".to_string()];
        assert_eq!(
            stage.run_tool("node.exe", &args, false),
            (true, None),
            "只存在于 PATH 的同名件不许被当成系统工具起起来"
        );
        std::fs::remove_dir_all(&deps).unwrap();
    }
    /// 判据：等待外部工具的截止线求和恒 = 工具自身上限 + 宽限，且严格 > 上限。
    /// 依据：tar 腿没有 `--max-time`，截止线是它唯一封顶——求和被写坏（漏加宽限或换成裸上限）
    ///   会让解压没有封顶，本例两条断言同时钉住；到点真 `kill` 的运行时动作要挂满 930s 才触发，
    ///   留真机清单，本函数只守「求和口径与上界」。
    /// 可证伪：把 `tool_deadline_secs` 改成只取 `INSTALL_TIMEOUT_SECS` ⇒ 第二条 `>` 转红；
    ///   改成别的常数 ⇒ 第一条等值转红。
    #[test]
    fn tool_deadline_secs_leaves_grace_beyond_cap() {
        assert_eq!(tool_deadline_secs(), INSTALL_TIMEOUT_SECS + TOOL_GRACE_SECS);
        assert!(
            tool_deadline_secs() > INSTALL_TIMEOUT_SECS,
            "给无上限的 tar 腿留封顶"
        );
    }
    /// 判据：pct = `min(已落字节 × 100 / 钉定字节, 99)`，纯算术钉死四档边界。
    /// 依据：上界取 99 是给「下完」留档（真正落 `PINNED_BYTES` 由等值闸门单独判），
    ///   `saturating_mul` 防超大读数溢出——末两条正是这两点的靶子。
    /// 可证伪：去掉 `.min(99)` ⇒ 满量 / 超量档转红（会算出 ≥100）；`saturating_mul` 换成裸乘法
    ///   ⇒ 超量档 debug panic、release 回绕 ⇒ 转红。
    #[test]
    fn sample_pct_saturates_below_hundred() {
        assert_eq!(sample_pct(0), 0);
        assert_eq!(sample_pct(PINNED_BYTES / 2), 50);
        assert_eq!(sample_pct(PINNED_BYTES), 99);
        assert_eq!(sample_pct(PINNED_BYTES * 3), 99);
    }
    /// 判据：收编改名失败必须把旧目录复位后再报错——✗ 不得留下「成品位置空着」的中间态。
    /// 可证伪：删掉回滚那一次 `rename` ⇒ 「旧目录回到成品位置」转红。
    /// ⚠ 造失败用「源目录不存在」：跨平台都落 Err，无需真去锁一个在跑的进程句柄。
    #[test]
    fn rollback_restores_old_dir_on_move_failure() {
        let deps = sandbox("rollback");
        std::fs::create_dir_all(deps.join("mpv")).unwrap();
        std::fs::write(deps.join("mpv").join("keep.txt"), b"old").unwrap();
        let stage = stage_of(plan_at(deps.clone(), ""), InstallHooks::default());
        let missing = stage.plan.extract_dir().join("pkg").join("mpv.exe");
        assert_eq!(stage.adopt(&missing), Err("install-busy"));
        assert!(
            deps.join("mpv").join("keep.txt").exists(),
            "旧目录必须回到成品位置"
        );
        assert!(!deps.join(".mpv-old").exists(), "备份位不得留残档");
        std::fs::remove_dir_all(&deps).unwrap();
    }

    // ── 用例侧夹具 ──────────────────────────────────────

    /// 判据：每支流水线用例各占一个 temp 子目录，开头清残留、结尾整体删——
    ///   ✗ 不得共用同一个 `deps`（并行的用例会在同一个目录上互相改名）。
    fn sandbox(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join("pmv-install").join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn intent_with(mpv_path: &str) -> DlnaOptions {
        DlnaOptions {
            enabled: true,
            port: 17891,
            interface_id: "eth-test".to_string(),
            name: "living-room".to_string(),
            mpv_path: mpv_path.to_string(),
        }
    }

    fn plan_at(deps: PathBuf, mpv_path: &str) -> Plan {
        Plan {
            intent: intent_with(mpv_path),
            deps,
        }
    }

    fn counted_tool(counter: Arc<AtomicUsize>) -> ToolStub {
        Box::new(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    }

    /// tar 桩：在解压目录铺一层包裹目录（当前官方资产的真实形态）。
    fn planting_tar(counter: Arc<AtomicUsize>) -> ToolStub {
        Box::new(move |out| {
            counter.fetch_add(1, Ordering::SeqCst);
            let pkg = out.join("mpv-v0.42.0-x86_64-pc-windows-msvc");
            std::fs::create_dir_all(&pkg).unwrap();
            std::fs::write(pkg.join("mpv.exe"), b"fake-mpv").unwrap();
            Ok(())
        })
    }

    fn stage_of(plan: Plan, hooks: InstallHooks) -> Stage {
        let (sink, _events) = AppSink::recording();
        Stage {
            sink,
            plan: Arc::new(plan),
            hooks: Arc::new(hooks),
        }
    }
}
