//! 任务栏「音乐控制组件」的数据层（SMTC / `Windows::Media::Control`）。
//!
//! ## 职责边界
//!
//! 本模块**只管取数与控制**，不碰绘制；绘制在 `taskbar_widget::draw_music` 那边，
//! 本模块通过 [`snapshot`] 把「一个音乐面板的静态快照」交出去。
//!
//! ## 为什么全部放后台线程
//!
//! ✗ SMTC 的取数**全是阻塞等待**：`RequestAsync()` / `TryGetMediaPropertiesAsync()`
//!   返回的 `IAsyncOperation` 必须 `.join()`（内部 = `Waiter` +
//!   `WaitForSingleObject(INFINITE)` + `get_results`）。
//!   主线程同时持有 Tauri 事件循环与任务栏 widget 窗口 ⇒ 在其上 `join()`
//!   就是**界面冻结**，且违反 AGENTS.md「主线程不得阻塞等自己」。
//! ⇒ 单后台线程 + **MTA**（`CoInitializeEx(COINIT_MULTITHREADED)`）：
//!   WinRT 异步在线程池回调，MTA 线程不需要自己的消息泵就能等到完成。
//!
//! ✗ **回调只单向投递**。SMTC 事件（`Revents`）在**任意线程**触发，一律
//!   `post_message` 给 widget 窗口线程，**绝不**反过去等它处理完。
//!   （用 `Dispatcher.Invoke` 同步等 UI 线程，那是本仓明令禁用的反模式。）
//!
//! ## 会话增删的订阅维护
//!
//! `SessionsChanged` 到来时 diff `GetSessions()`：
//! · 新增会话 → 给它挂 3 个事件回调（媒体属性 / 播放信息 / 时间线）
//! · 消失会话 → 退订并 **drop 闭包**
//! ✗ 守卫持有 `Session` 强引用 ⇒ 不 drop 就等于**会话永不释放**（泄漏）。
//!   这一层第三方库会替调用方做，直连 WinRT 时**得自己做**。
//!
//! 会话层那三枚事件（`MediaPropertiesChanged` / `PlaybackInfoChanged` /
//! `TimelinePropertiesChanged`）由 `Subscription` 记账、manager 层那两枚由 `ManagerSubscription`
//! 记账，都随 worker 线程退出析构退订——不退订 = 回调比线程活得久，一条事件就能复活线程。
//!
//! ## SMTC API 的几个坑（全部由探针实测确认，勿凭直觉改）
//!
//! 1. 方法名是 **PascalCase**（`RequestAsync` / `GetSessions` / `TryPlayAsync`），
//!    不是 snake_case。
//! 2. `IAsyncOperation::join()` 是**固有方法**（`windows-future` 的 `Async` trait
//!    默认方法），**不需要** `use ...::Async`（那个 trait 是私有的，import 会编译失败）。
//! 3. `Thumbnail()` 返回 `Result<IRandomAccessStreamReference>`，**不是 Option**。
//! 4. **不能把流 `cast` 成 `DataReader`**（DataReader 是独立对象、不是流的接口）
//!    ⇒ 直接 `E_NOINTERFACE(0x80004002)`。正解 `DataReader::CreateDataReader(stream)`。
//! 5. `DataReaderLoadOperation::join()` 返回**已读字节数 `u32`**，不是操作对象。
//! 6. `IVectorView` 的入口是 `Size()` / `GetAt(u32)`（同样 PascalCase）。
//! 7. `windows` crate **不 re-export** `windows_future` / `windows_collections`，
//!    `Cargo.toml` 里必须显式声明这两个依赖。

#![cfg(target_os = "windows")]

use crate::state::lock_unpoisoned;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession, GlobalSystemMediaTransportControlsSessionManager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus,
};
use windows::Win32::System::Com::CoInitializeEx;
use windows::Win32::System::Com::COINIT_MULTITHREADED;

/// 单个媒体会话的展示信息（**不含封面字节**，封面单独走 LRU）。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SessionInfo {
    /// 会话 id（= 源应用的 AUMID），用作**稳定身份**。
    pub id: String,
    pub title: String,
    pub artist: String,
    pub playing: bool,
    pub can_prev: bool,
    pub can_play_pause: bool,
    pub can_next: bool,
}

/// 音乐面板的完整快照（绘制层唯一输入）。
#[derive(Debug, Clone, Default)]
pub struct MusicSnapshot {
    pub sessions: Vec<SessionInfo>,
    /// 当前选中的会话下标。`sessions` 为空时恒为 0。
    pub current: usize,
    /// 封面缓存键（封面字节的 FNV-1a hash）。0 = 无封面。
    pub cover_hash: u64,
    pub cover_size: u32,
    /// **用户显式选中的会话 id**（`None` = 跟随系统）。
    ///
    /// ✗ **为什么必须记 id 而不是记下标**（修「切不过面板」）：
    ///   `select_session` 改的是 `current` 下标，而下一次 `refresh_snapshot` 会用
    ///   **系统**的 `GetCurrentSession()` **重算** `current`
    ///   ⇒ 用户的选���下一轮就被抹掉。
    ///   后果不是「选中错会话」，而是**「切换」按钮永远走不到切面板那一步**：
    ///   `advance_switch_target` 的第①步判「还有下一个会话」在 `current` 恒为 0 时
    ///   **永远成立** ⇒ 从设备面板**永远切不到音乐面板**（真机实测连点 13 次，
    ///   面板纹丝不动、且**没有任何日志**）。
    ///
    ///   记 **id**（而非下标）是因为会话列表会因应用启停而**重排**，
    ///   下标随时可能指向另一个应用。
    ///   ⚠ 该会话消失时（应用退出）清空 ⇒ 回落跟随系统，这是期望行为。
    pub pinned_session_id: Option<String>,
    /// **当前会话所属应用的会话音量**（分数 `0.0..1.0`；`None` =
    ///   没有会话、或该应用在默认输出设备上匹配不到音频会话）。
    ///
    /// ⚠ **它来自音频会话侧、不是 SMTC 侧**：SMTC 不含音量（方法面里
    ///   没有任何音量接口），音量只能经 `IAudioSessionManager` 读
    ///   `ISimpleAudioVolume` ⇒ 必须先按 Wiki 15 §9.5 的 AUMID↔exe 名口径把
    ///   会话匹配上才读得到。
    /// ✗ **存快照而不是现读**：tooltip 与绘制都在绘制线程上，而枚举会话 /
    ///   读音量是 COM 阻塞调用 ⇒ 现读会把阻塞带进绘制路径。
    /// 由音乐后台线程按轮询刷新（≤1.5s），滚轮改完由 worker 立即乐观更新。
    pub session_volume: Option<f32>,
    /// **当前会话所属应用的 pid**（`None` = 没有会话，或该应用在默认
    ///   输出设备上匹配不到音频会话）。
    ///
    /// ✓ 与 `session_volume` **同一次匹配的结果**（不额外枚举、不额外
    ///   开销）⇒ 两者必然指向同一个进程，不会各指各的。
    /// 用途：点封面要激活对应应用的窗口，而窗口只能按 pid 找
    ///   （`EnumWindows` + `GetWindowThreadProcessId`）。
    pub session_pid: Option<u32>,
}

impl MusicSnapshot {
    pub fn current_session(&self) -> Option<&SessionInfo> {
        self.sessions.get(self.current)
    }
    /// 是否有任何媒体会话（决定「音乐面板可不可用」）。
    pub fn available(&self) -> bool {
        !self.sessions.is_empty()
    }
}

/// 封面缓存：hash → 已解码缩放到 `COVER_PX` 的 RGBA。
///
/// ✓ 容量小是有意的：任务栏只显示一枚小封面，解一张 400×400 JPEG 要几毫秒，
///   没必要留一堆。淘汰用最简单的「插队式」——满了就丢掉最早插入的那个。
static COVER_CACHE: OnceLock<Mutex<CoverCache>> = OnceLock::new();

/// 封面在缓存里的**画布边长**（不是显示边长！显示边长是 `taskbar_widget` 的
/// `m.icon`，随 DPI/缩放档位变）。
///
/// ✗ **缓存画布不得小于任何目标尺寸**：32px 的画布在「跟随系统缩放」下要被
///   **放大**到 `m.icon`（125% ⇒ 40），而放大造不出细节——双三次/双线性只能把
///   每个源像素摊成渐变块，照片类内容尤其明显（大片柔和色带，实测「封面非常模糊」）。
///   ⇒ 与图标的修法一致：**缓存画布必须大于任何目标尺寸**，让运行时永远走**缩小**
///   （面积平均 = 超采样渲染，锐利）。
///   128 覆盖到 200% 缩放（`m.icon` 64）仍有 2:1 余量。
///   代价：单张 128×128×4 = 64KB，缓存 4 张共 256KB —— 可接受。
///
/// ✓ 提到 **256** 是因为「两次重采样」本身也是损失来源。实测（400×400 源 → 40px，
///   对照「单步 lanczos3」）：
///   ```text
///   128→40 lanczos3  MAD 1.80   400→40 单步 cubic MAD 0.65
///   ```
///   400→128 是 3.1:1、128→40 又是 3.2:1，**两遍滤波各糊一次**；
///   缓存留 256 只剩一次温和的 1.56:1 预处理，接近单步效果。
///   代价：单张 256×256×4 = 256KB，缓存 4 张共 1MB —— 可接受。
pub const COVER_PX: u32 = 256;
const COVER_CACHE_CAP: usize = 4;

/// 已解码的封面：预乘 alpha 的 RGBA8（画布 `COVER_PX × COVER_PX`）。
pub struct CoverImage {
    pub px: u32,
    /// 预乘后的 RGBA，逐像素 4 字节。
    pub data: Vec<u8>,
}

struct CoverCache {
    entries: Vec<(u64, CoverImage)>,
}

impl CoverCache {
    fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }
    fn get(&self, hash: u64) -> Option<&CoverImage> {
        self.entries
            .iter()
            .find(|(h, _)| *h == hash)
            .map(|(_, v)| v)
    }
    fn put(&mut self, hash: u64, img: CoverImage) {
        if self.entries.iter().any(|(h, _)| *h == hash) {
            return;
        }
        if self.entries.len() >= COVER_CACHE_CAP {
            self.entries.remove(0);
        }
        self.entries.push((hash, img));
    }
}

fn cover_cache() -> &'static Mutex<CoverCache> {
    COVER_CACHE.get_or_init(|| Mutex::new(CoverCache::new()))
}

/// 读当前会话的封面（已解码、已缩放、已预乘）。
pub fn cover(hash: u64) -> Option<CoverImage> {
    if hash == 0 {
        return None;
    }
    lock_unpoisoned(cover_cache())
        .get(hash)
        .map(|i| CoverImage {
            px: i.px,
            data: i.data.clone(),
        })
}

// ═══════════════════════════════════════════════════════════════════
// 快照 + 唤醒通道
// ═══════════════════════════════════════════════════════════════════

static SNAPSHOT: Mutex<MusicSnapshot> = Mutex::new(MusicSnapshot {
    sessions: Vec::new(),
    current: 0,
    cover_hash: 0,
    cover_size: 0,
    pinned_session_id: None,
    session_volume: None,
    session_pid: None,
});

/// 在跑的后台线程**代际号**（`0` = 没人在跑，非 `0` = 该代线程还活着）。
///
/// ✓ 判据：「有没有起」与「是哪一代」必须落在**同一枚原子量**里。
/// 依据：分两枚存就要「先读代际、再写开关」，旧线程退出与新线程认领能挤进同一个窗口
///   ⇒ 活着的线程被误判成没起、再起一条 ⇒ 两个线程同时写 `SNAPSHOT` 与重复订阅。
///   单字段让一次 `compare_exchange` 同时完成「判代 + 认领」，窗口不存在。
static WORKER_GEN: AtomicU64 = AtomicU64::new(0);
/// 代际号发号器（只增，与 `WORKER_GEN` 无需原子配对：号只用来辨认「退出的是不是自己」）。
static WORKER_SEQ: AtomicU64 = AtomicU64::new(0);

/// 后台线程当前**是否在跑**（只读观察口，供按需启动的验收脚本与判据使用）。
///
/// ✓ 为什么需要这个观察口：按需启动的判据是「该起的时候起了、没有的时候确实没起」，
/// 而「没起」这件事**从外部看不出来**——快照为空既可能是「没起」，也可能是
/// 「起了但机器上一个会话都没有」。⚠ 所以验收必须能直接问这一句。
/// ✓ 线程退出时由 [`spawn_worker`] 的出口腿复位，故它读的是「此刻有没有人」——
///   一次性布尔会让线程自灭后恒真 ⇒ 按需启动永不再触发（自愈腿缺失的根因）。
pub fn worker_started() -> bool {
    WORKER_GEN.load(Ordering::Acquire) != 0
}
/// 会话集合的版本号：每读到一次新的会话集合就 +1（去重判据之一）。
static SESSION_EPOCH: AtomicUsize = AtomicUsize::new(0);
/// 读当前快照（绘制层入口）。
pub fn snapshot() -> MusicSnapshot {
    lock_unpoisoned(&SNAPSHOT).clone()
}

/// 请求后台线程重取一次（SMTC 事件、会话切换后调用）。
pub fn request_refresh() {
    send_cmd(Cmd::Refresh);
}

/// 刷新快照里的**会话音量**（tooltip 第三行显示它）。
///
/// ✗ **只在后台线程调**：内部要枚举音频会话 + 读音量（COM 阻塞），
///   而 `SNAPSHOT` 是绘制线程每帧都要读的锁 ⇒ 绝不能在持锁状态下做。
/// ✗ **只在有会话时才做**：没有会话就没有「当前应用的音量」，白花一次
///   枚举（每次要把全部会话的音量/静音都读一遍）。
/// ⚠ 会话音量变化**不触发任何 SMTC 事件** ⇒ 它只能靠这里的轮询
///   （跟随 worker 的 ≤1.5s 节奏）发现；滚轮造成的变更走
///   `set_session_volume_hint` 立即生效，不等轮询。
pub fn refresh_session_volume() {
    let (aumid, has) = {
        let s = lock_unpoisoned(&SNAPSHOT);
        let a = s
            .sessions
            .get(s.current)
            .map(|x| x.id.clone())
            .unwrap_or_default();
        (a, !s.sessions.is_empty())
    };
    if !has {
        // ✗ 无会话时必须显式写 None，不能保留上一轮的值：面板已切走却
        //   还显示旧音量，比不显示更坏（用户会以为那是当前应用的音量）。
        let mut s = lock_unpoisoned(&SNAPSHOT);
        if s.session_volume.is_some() {
            s.session_volume = None;
            s.session_pid = None;
        }
        return;
    }
    // ✓ **一次匹配同时带回 pid 与音量**：pid 给「点封面激活窗口」用，
    //   两者本就是同一个会话，重跑一次匹配等于多枚举一遍全部会话。
    let found = crate::audio::media_session_of(&aumid);
    let vol = found.as_ref().map(|s| s.volume);
    let pid = found.as_ref().map(|s| s.pid);
    let mut s = lock_unpoisoned(&SNAPSHOT);
    // ⚠ 只有**值真的变了**才记日志：这是每 1.5s 一次的轮询，
    //   逐次打日志会把日志刷爆。
    let vol_changed = match (s.session_volume, vol) {
        (Some(a), Some(b)) => (a - b).abs() >= f32::EPSILON,
        (None, None) => false,
        _ => true,
    };
    if !vol_changed && s.session_pid == pid {
        return;
    }
    if vol_changed {
        crate::process::append_log(&format!(
            "[music] 会话音量刷新: aumid={aumid} {:?} -> {:?}",
            s.session_volume, vol
        ));
    }
    s.session_volume = vol;
    s.session_pid = pid;
}

/// 滚轮改完会话音量后**立即**把新值落到快照（乐观更新）。
///
/// ✓ 与设备侧「乐观更新快照 + 立刻 `post_refresh`」是同一招：等下一轮
///   轮询（≤1.5s）会让 tooltip 里的数字在用户滚完时**还是旧值**，
///   看起来就是「滚了但没反应」。
pub fn set_session_volume_hint(volume: f32) {
    let mut s = lock_unpoisoned(&SNAPSHOT);
    s.session_volume = Some(volume);
}

// ═══════════════════════════════════════════════════════════════════
// 后台线程
// ═══════════════════════════════════════════════════════════════════

/// `AppHandle` 句柄：后台线程要靠它把「该重估挂载了」投递回主线程。
static APP: OnceLock<tauri::AppHandle> = OnceLock::new();

/// 取 `AppHandle`（未启动时为 `None`）。
pub fn app() -> Option<tauri::AppHandle> {
    APP.get().cloned()
}

/// 计算循环切换后的会话下标（`next = true` 往后、`false` 往前）。
/// ✓ 只有**零会话**才没有可切目标（返回 `None`）；单会话回环到自己 ——
///   手机页底栏是左右滑动手势，✗ 不得因「只有一个会话」把手势判成无效操作。
fn advance_session_index(current: usize, len: usize, next: bool) -> Option<usize> {
    if len == 0 {
        None
    } else if next {
        Some((current + 1) % len)
    } else {
        Some((current + len - 1) % len)
    }
}

/// 在锁内原子循环切换到相邻媒体会话（供远程控制滑动切换使用，
/// 避免前端传旧下标撞竞态）。
/// ✓ 清空 `cover_hash` 与 `select_session` 同一口径：切换后立刻清旧封面，避免画面闪现旧图。
pub fn cycle_session(next: bool) {
    let changed = {
        let mut s = lock_unpoisoned(&SNAPSHOT);
        match advance_session_index(s.current, s.sessions.len(), next) {
            Some(target) => {
                s.current = target;
                s.pinned_session_id = Some(s.sessions[target].id.clone());
                s.cover_hash = 0;
                s.cover_size = 0;
                true
            }
            None => false,
        }
    };
    if changed {
        request_refresh();
    }
}

/// 把缓存里的预乘 alpha RGBA8 封面合成到中性深灰底上并编为 JPEG q80 base64 串。
/// ✓ 判据：必须在锁外调用（只读 `&CoverImage` 副本），编码不碰 `COVER_CACHE` 锁。
/// ✗ 不得直接丢掉 alpha 通道喂 JPEG——预乘图里半透明像素 RGB 已按 alpha 缩暗，直接丢 alpha
///   会产生黑边；按 Porter-Duff source-over 合成中性底（`c_pre + bg * (255 - a) / 255`）后
///   全不透明像素零失真、透明区自然落底色。
pub fn encode_cover_jpeg_base64(cover: &CoverImage) -> Option<String> {
    let px = cover.px;
    let expected = (px as usize).checked_mul(px as usize)?.checked_mul(4)?;
    if px == 0 || cover.data.len() != expected {
        return None;
    }
    const BG: u32 = 32;
    let mut rgb = Vec::with_capacity((px as usize) * (px as usize) * 3);
    let (pixels, _) = cover.data.as_chunks::<4>();
    for chunk in pixels {
        let a = chunk[3] as u32;
        if a == 255 {
            rgb.push(chunk[0]);
            rgb.push(chunk[1]);
            rgb.push(chunk[2]);
        } else {
            let inv = 255 - a;
            let bg_term = (BG * inv) / 255;
            rgb.push((chunk[0] as u32 + bg_term).min(255) as u8);
            rgb.push((chunk[1] as u32 + bg_term).min(255) as u8);
            rgb.push((chunk[2] as u32 + bg_term).min(255) as u8);
        }
    }
    let mut buf = Vec::with_capacity(12 * 1024);
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 80);
    encoder
        .encode(&rgb, px, px, image::ExtendedColorType::Rgb8)
        .ok()?;
    use base64::Engine;
    Some(base64::engine::general_purpose::STANDARD.encode(buf))
}

/// 切到第 `idx` 个会话（用户点「切换」时调用；只改内存选中态，**不改配置**）。
pub fn select_session(idx: usize) {
    let mut s = lock_unpoisoned(&SNAPSHOT);
    if idx < s.sessions.len() {
        s.current = idx;
        // ✓ 记 **id**：下标会随会话列表重排而失效，id 不会
        //   （会话 id = 源应用 AUMID，见 `SessionInfo::id`）
        s.pinned_session_id = Some(s.sessions[idx].id.clone());
        // ✗ **换会话必须同时清封面**。
        //   `cover_hash` 是**由 worker 异步解码后回填**的，而 `current` 是这里
        //   **同步**改的 ⇒ 不清就会出现一段「`current` 已是新会话、`cover_hash`
        //   还是旧会话」的**内部不自洽**快照 ⇒ 面板先画出**旧封面**，
        //   等 worker 回来再重画 ⇒ 闪一下（真机实测）。
        //   清成 0 ⇒ 期间**不画封面**（`cover(0)` 返回 `None`），
        //   是「空缺」而不是「错误」——观感上明显更好，且绝不该改成
        //   「在新会话的封面到位前先沿用旧封面」。
        s.cover_hash = 0;
        s.cover_size = 0;
    }
    drop(s);
    request_refresh();
}

/// 启动后台线程（幂等）。在**主线程**调用，但立刻返回——不在其上等任何东西。
pub fn start(app: tauri::AppHandle) {
    let _ = APP.set(app);
    // ✓ 只有真起了新线程才记日志：`spawn_worker` 返回假含「已有一代在跑」这条幂等腿，
    //   每次都记会把按需启动的日志刷成噪音。
    if spawn_worker(music_worker_loop) {
        crate::process::append_log("[music] SMTC 后台线程已启动");
    }
}

/// 起后台线程的内核：**单飞认领代际 → 换装命令通道 → 起线程 → 出口统一复位**。
///
/// ✓ 线程体由参数给出：生产传 [`music_worker_loop`]，用例传「立刻返回的一次性桩」——
///   自愈腿的正确性与 SMTC 取数无关，把两段焊死就没有任何用例能钉住它。
/// 位置：`WORKER_GEN` 的置位与复位只在本函数（含建线程失败腿），✗ 不得在别处写它。
/// 返回 `true` = 本次真起了新线程；`false` = 已有一代在跑，或系统拒绝建线程。
fn spawn_worker(body: impl FnOnce(Receiver<Cmd>) + Send + 'static) -> bool {
    let gen = WORKER_SEQ.fetch_add(1, Ordering::AcqRel) + 1;
    // ✓ 单飞 = CAS(0 → gen)：「没人跑我才认领」，失败即已有一代在跑，直接返回（幂等）。
    if WORKER_GEN
        .compare_exchange(0, gen, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return false;
    }
    let (tx, rx) = channel::<Cmd>();
    // ✓ 命令通道**兼作唤醒源**（`recv_timeout` 本身就是「有活干或超时」的唯一信号），
    //   故不再单开一条唤醒通道 —— 多一条通道就多一处「发了但没人收」的失联可能。
    // ✓ 每一代都要换装新通道：旧 `Sender` 的接收端随旧线程一起析构，留着它 ⇒ 重起的线程
    //   收不到任何命令，自愈只恢复兜底轮询的显示、恢复不了播放控制键。
    *lock_unpoisoned(&CMD_TX) = Some(tx);
    let spawned = std::thread::Builder::new()
        .name("pm-music-smtc".to_string())
        .spawn(move || {
            body(rx);
            // ✓ 线程体的**所有**自然返回都落到这里复位（`Err` 早退与 `break` 后清场都是
            //   return）；本仓 release 是 `panic = "abort"` ⇒ 不存在展开路径，
            //   ✗ 不得为 panic 补 `catch_unwind`。
            //   CAS(gen → 0) 只在「槽里仍是自己」时清 ⇒ 旧代迟到的复位不会把新代判成没起；
            //   忽略返回值属无状态后果：失败只可能是槽已换人，那本就不该由本代清。
            let _ = WORKER_GEN.compare_exchange(gen, 0, Ordering::AcqRel, Ordering::Acquire);
            crate::process::append_log("[music] SMTC 后台线程已退出（代际复位，可被重新拉起）");
        });
    match spawned {
        Ok(_) => true,
        Err(e) => {
            // ✓ 失败腿同样必须复位代际：槽已被 CAS(0 → gen) 占住，不复位 = 本代永久占槽，
            //   `request_refresh` 与 `send_cmd` 的复活腿静默跳过（建线程失败是平台事实，
            //   低资源下会发生，且一次就哑到进程结束）。
            let _ = WORKER_GEN.compare_exchange(gen, 0, Ordering::AcqRel, Ordering::Acquire);
            crate::process::append_log(&format!("[music] SMTC 后台线程启动失败: {e}"));
            false
        }
    }
}

fn music_worker_loop(rx: Receiver<Cmd>) {
    // ✗ MTA：WinRT 异步在线程池完成，MTA 线程无需消息泵即可 join。
    //    失败（RPC_E_CHANGED_MODE）不致命——已有 apartment 也能用，只是不能改。
    let co = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    if co.is_err() {
        crate::process::append_verbose_log(&format!(
            "[music] CoInitializeEx(MTA) 返回 {co:?}（继续，可能已有 apartment）"
        ));
    }

    let mgr = match request_manager() {
        Ok(m) => m,
        Err(e) => {
            crate::process::append_log(&format!("[music] 取 SMTC 会话管理器失败: {e}"));
            return; // 线程退出：本轮音乐面板不可用（代际已复位，下次按需启动会重起），设备面板不受影响
        }
    };

    // ✓ **manager 层的两个事件都必须订**（只订一个 ⇒ 换 app 播放时
    //   要等下一次媒体属性变化才反应过来，慢一拍）：
    //   · `SessionsChanged`      → 有会话出现/消失（决定「音乐面板可不可用」）
    //   · `CurrentSessionChanged`→ 播放焦点转移（决定「当前是哪个会话」）
    // ✓ 交回的退订守卫必须**具名绑定**：写成 `let _ = subscribe_manager(&mgr)` 会让它在本行
    //   当场析构 ⇒ 退订早于任何事件，订了等于没订。
    //   依据：显式标注类型让「订阅腿不再交回令牌」在编译期就红——退订随线程退出发生，
    //   没有运行期可观察面，只能靠结构约束（AGENTS「RAII 守卫靠结构约束而非纪律」）。
    let manager_events: ManagerSubscription = subscribe_manager(&mgr);

    // 会话集合变化 ⇒ 需要重新订阅
    let mut watched: Vec<(String, Subscription)> = Vec::new();

    // ✗ 循环退出条件只能是「通道断开」，**绝不是「收到了一条消息」**。
    //   ✗ 不得用 `pending = rx.recv_timeout(..).is_err()`：超时(is_err=true)会继续、
    //   **收到消息(is_err=false)反而退出** ⇒
    //   线程在**第一条消息**上死掉。而 `request_refresh()` 会被**每个 SMTC 事件**调用
    //   ⇒ 实测启动约 90 秒后后台线程就没了：
    //   订阅被 drop、快照被清空（会话数=0）⇒ 面板按回落链退成设备组件。
    //   ✓ 这类「跑一会儿就消失」的 bug，日志里**看不出异常**（线程正常返回），
    //   唯一线索是快照被清空 —— 这类 bug **日志里看不出异常**。
    loop {
        // 先把积压的命令**全部**执行掉（它们比取数更即时）
        while let Ok(cmd) = rx.try_recv() {
            run_cmd(&mgr, cmd);
        }
        // 阻塞等待下一条：收到就处理、**继续循环**；超时则退化成 1.5s 一次的兜底取数；
        // **只有通道断开（所有 Sender 都drop 了）才退出**。
        match rx.recv_timeout(Duration::from_millis(1500)) {
            Ok(cmd) => run_cmd(&mgr, cmd),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                crate::process::append_log("[music] 命令通道断开，后台线程退出");
                break;
            }
        }
        // 重取会话集合并 diff
        match list_sessions(&mgr) {
            Ok(list) => {
                let ids: Vec<String> = list.iter().map(|(_, i)| i.id.clone()).collect();
                let changed = {
                    let cur: Vec<&String> = watched.iter().map(|(id, _)| id).collect();
                    cur != ids.iter().collect::<Vec<&String>>()
                };
                if changed {
                    // ✗ `retain` 给的是 `&T` 拿不走所有权 ⇒ 先 `std::mem::take` 把要摘的会话
                    //   **移出来**，`drop(gone)` 即完成退订（口径只在 `Subscription` 的 `Drop`）。
                    let gone: Vec<Subscription> = std::mem::take(&mut watched)
                        .into_iter()
                        .filter(|(id, _)| !ids.contains(id))
                        .map(|(_, sub)| sub)
                        .collect();
                    watched.retain(|(id, _)| ids.contains(id));
                    drop(gone);
                    // 订阅新增的
                    for (session, info) in &list {
                        if watched.iter().any(|(id, _)| id == &info.id) {
                            continue;
                        }
                        if let Some(sub) = subscribe(session) {
                            watched.push((info.id.clone(), sub));
                        }
                    }
                    SESSION_EPOCH.fetch_add(1, Ordering::AcqRel);
                }
            }
            Err(e) => crate::process::append_verbose_log(&format!("[music] GetSessions 失败: {e}")),
        }
        refresh_snapshot(&mgr);
        refresh_session_volume();
    }
    // ✓ 退出顺序：先断 manager 与会话两层事件源，再清快照。
    //   依据：守卫还挂着时一次 SMTC 事件就能 `request_refresh()` → `send_cmd` 复活线程，
    //   「清空」与「回填」打架；两层守卫的 `Drop` 仍是兜底，漏写这两行只是顺序退化，
    //   不会漏退订。
    drop(manager_events);
    drop(watched);
    // 线程退出前把快照清空：否则音乐面板会永远停在最后一帧的旧数�
    {
        let mut s = lock_unpoisoned(&SNAPSHOT);
        s.sessions.clear();
        s.cover_hash = 0;
        s.session_volume = None;
        s.session_pid = None;
    }
    notify_widget();
}

/// 取会话管理器（**阻塞等待**，只能在后台线程调）。
fn request_manager() -> windows::core::Result<GlobalSystemMediaTransportControlsSessionManager> {
    let op = GlobalSystemMediaTransportControlsSessionManager::RequestAsync()?;
    op.join()
}

/// 列出全部会话的基础信息（不含封面 —— 封面只在选中那个会话上取）。
fn list_sessions(
    mgr: &GlobalSystemMediaTransportControlsSessionManager,
) -> windows::core::Result<Vec<(GlobalSystemMediaTransportControlsSession, SessionInfo)>> {
    let view = mgr.GetSessions()?;
    let n = view.Size().unwrap_or(0);
    let mut out = Vec::new();
    for i in 0..n {
        let Ok(session) = view.GetAt(i) else { continue };
        if let Some(info) = read_session_info(&session) {
            out.push((session, info));
        }
    }
    Ok(out)
}

fn read_session_info(s: &GlobalSystemMediaTransportControlsSession) -> Option<SessionInfo> {
    let id = s.SourceAppUserModelId().ok()?.to_string();
    // ⚠ 逐会话 id 走 verbose：SMTC 只给 AUMID，**不给 PID**，而音量要落到
    //   音频会话（唯一带 PID 的一侧）⇒ 两边的匹配依据全在这串文本的形态上，
    //   换播放器 / 换商店版包形态就可能变，排障必须看得到原值。
    crate::process::append_verbose_log(&format!("[music] SMTC 会话: id={}", id));
    let (playing, can_prev, can_play_pause, can_next) = match s.GetPlaybackInfo() {
        Ok(info) => {
            let playing = matches!(
                info.PlaybackStatus(),
                Ok(GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing)
            );
            let (p, n) = match info.Controls() {
                Ok(c) => (
                    c.IsPreviousEnabled().unwrap_or(false),
                    c.IsNextEnabled().unwrap_or(false),
                ),
                Err(_) => (false, false),
            };
            let (play, pause) = match info.Controls() {
                Ok(c) => (
                    c.IsPlayEnabled().unwrap_or(false),
                    c.IsPauseEnabled().unwrap_or(false),
                ),
                Err(_) => (false, false),
            };
            (playing, p, play || pause, n)
        }
        Err(_) => (false, false, false, false),
    };
    Some(SessionInfo {
        id,
        title: String::new(),
        artist: String::new(),
        playing,
        can_prev,
        can_play_pause,
        can_next,
    })
}

// ═══════════════════════════════════════════════════════════════════
// 会话订阅
// ═══════════════════════════════════════════════════════════════════

/// 一个会话上三枚事件订阅的**退订守卫**：持有会话句柄与三枚令牌，析构即退订。
///
/// ✓ 三枚令牌各自 `Option`，`Drop` 腿只对 `Some` 动手。
/// ✗ 不得用 `.ok()?` 一类写法把已订成功的那枚连人一起扔掉——「失败路径不得留下成功状态」
///    在这里的具体形状就是「后一枚订阅失败时前面已订的仍须可退」。
/// 依据：WinRT 事件在退订之前一直挂着 ⇒ 不退订 = worker 线程死后回调仍能 `request_refresh()`
///    → `send_cmd` 复活线程；会话层与 manager 层走的是同一条唤醒腿。
/// 位置：令牌只由 [`subscribe`] 记账、只在本结构的 `Drop` 消费，✗ 不得在别处另写退订腿。
struct Subscription {
    media_props: Option<i64>,
    playback_info: Option<i64>,
    timeline: Option<i64>,
    /// 事件挂在它上面，退订必须经它 ⇒ 必须持一份强引用（RCW 的 clone 只是一次 AddRef）。
    session: GlobalSystemMediaTransportControlsSession,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        // ✓ 三枚腿各自取自己那枚令牌：一枚退订失败不带走其余两枚（共用一条守卫即违反本条）。
        // ✓ 退订失败只落详细级：这里是线程出口与会话消失腿，既无处通知用户也不影响后续
        //   ⇒ 属「不可上报」一类，落标准级会把每次正常退出都刷成噪音。
        if let Some(token) = self.media_props {
            if let Err(e) = self.session.RemoveMediaPropertiesChanged(token) {
                crate::process::append_verbose_log(&format!(
                    "[music] 退订 MediaPropertiesChanged 失败: {e}"
                ));
            }
        }
        if let Some(token) = self.playback_info {
            if let Err(e) = self.session.RemovePlaybackInfoChanged(token) {
                crate::process::append_verbose_log(&format!(
                    "[music] 退订 PlaybackInfoChanged 失败: {e}"
                ));
            }
        }
        if let Some(token) = self.timeline {
            if let Err(e) = self.session.RemoveTimelinePropertiesChanged(token) {
                crate::process::append_verbose_log(&format!(
                    "[music] 退订 TimelinePropertiesChanged 失败: {e}"
                ));
            }
        }
    }
}

/// 订阅一个会话的三枚事件，**边订边记账**后交回守卫：先立一枚全 `None` 的守卫，
/// 逐枚把令牌写进它，任一枚失败就地交回 `None`——已订的那几枚随守卫析构退掉。
///
/// 依据：会话集合每变一轮就要重订一遍，半途失败若丢令牌 = 每轮漏几枚没人退的常驻回调；
///   与 [`subscribe_manager`] 「两枚各自独立、一枚失败不带走另一枚」同一条口径。
/// 位置：退订口径在 [`Subscription`] 的 `Drop`，本函数只负责记账。
fn subscribe(session: &GlobalSystemMediaTransportControlsSession) -> Option<Subscription> {
    use windows::Foundation::TypedEventHandler;
    use windows::Media::Control::{
        MediaPropertiesChangedEventArgs, PlaybackInfoChangedEventArgs,
        TimelinePropertiesChangedEventArgs,
    };
    type Handler<A> = TypedEventHandler<GlobalSystemMediaTransportControlsSession, A>;

    // ✓ **闭包不捕获 `session`**：`TypedEventHandler` 的回调签名本身就带
    //   `sender: Option<&Session>` ⇒ 不需要 clone 进去。
    //   这不是风格问题：闭包若捕获 `Session` 就是一条**强引用**，
    //   而 WinRT 事件是**长生命**的（退订前一直挂着）⇒ 会话对象永远不释放 = 泄漏。
    //   会话由 `Subscription.session` 字段持有，退订随守卫析构发生。
    let fire = |tag: &str| {
        SESSION_EPOCH.fetch_add(1, Ordering::AcqRel);
        if crate::config::verbose_log_enabled() {
            crate::process::append_verbose_log(&format!("[music] 事件 {tag}"));
        }
        request_refresh();
    };

    let mut guard = Subscription {
        media_props: None,
        playback_info: None,
        timeline: None,
        session: session.clone(),
    };

    let mp_handler = Handler::<MediaPropertiesChangedEventArgs>::new(move |_, _| {
        fire("media_props");
        // ⚠ `TypedEventHandler` 的闭包返回 `Result<()>`，不是 `()`
        Ok(())
    });
    guard.media_props = match session.MediaPropertiesChanged(&mp_handler) {
        Ok(token) => Some(token),
        Err(e) => {
            crate::process::append_verbose_log(&format!(
                "[music] 订阅 MediaPropertiesChanged 失败: {e}"
            ));
            return None;
        }
    };

    // ⚠ **平台没有独立的 `PlaybackStateChanged` 事件**（实测：该 crate 的 session
    //   只有 Timeline/PlaybackInfo/MediaProperties 三个）⇒ 播放状态变化由
    //   `PlaybackInfoChanged` 一并覆盖。**别照抄第三方库那份四事件列表**
    //   （它有独立事件，本仓直连 WinRT 没有）。
    let pi_handler = Handler::<PlaybackInfoChangedEventArgs>::new(move |_, _| {
        fire("playback_info");
        Ok(())
    });
    guard.playback_info = match session.PlaybackInfoChanged(&pi_handler) {
        Ok(token) => Some(token),
        Err(e) => {
            crate::process::append_verbose_log(&format!(
                "[music] 订阅 PlaybackInfoChanged 失败: {e}"
            ));
            return None;
        }
    };

    let tl_handler = Handler::<TimelinePropertiesChangedEventArgs>::new(move |_, _| {
        fire("timeline");
        Ok(())
    });
    guard.timeline = match session.TimelinePropertiesChanged(&tl_handler) {
        Ok(token) => Some(token),
        Err(e) => {
            crate::process::append_verbose_log(&format!(
                "[music] 订阅 TimelinePropertiesChanged 失败: {e}"
            ));
            return None;
        }
    };

    Some(guard)
}

// ═══════════════════════════════════════════════════════════════════
// 快照刷新
// ═══════════════════════════════════════════════════════════════════

/// 开发门控：把**艺人名强制清空**（`PM_DEV_EMPTY_ARTIST=1`）。
///
/// **为什么需要它**：空 artist 是**访问违例闪退**的触发条件，而它的复现**不可控**
///   —— 得恰好有个播放器不上报 artist。
///   ✗ **它不是闪退的兜底**：闪退已由机械判据
///   `measure_text_on_empty_slice_returns_zero_and_never_touches_gdi` 覆盖
///   （拆掉空串闸 → 测试进程 `0xc0000005`，CI 随时能跑）。
///   ⇒ 本门控只补**判据覆盖不到的那一格**：空 artist 下面板的**实际观感**
///   （宽度算窄、文本是否被裁切）—— 那只能看像素。
///
/// 与 `PM_DEV_TOOLTIP_SHOW` 同款理由（见其注释：「本机无法注入鼠标，
///   自然 hover 无法自动验收」）：**把不可注入的条件变成可判定的条件**。
///
/// ⚠ 只清**艺人**、不动标题 —— 标题本就有「未在播放」兜底，
///   两处都清会把变量混在一起。
fn dev_empty_artist_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("PM_DEV_EMPTY_ARTIST").is_ok();
        if on {
            crate::standard_log!(
                "[music] ⚠ 开发门控 PM_DEV_EMPTY_ARTIST 已开启：艺人名将被强制清空"
            );
        }
        on
    })
}

/// 门控的**纯**部分：抽出成函数才能单测（环境变量本身不好测，效果好测）。
fn apply_dev_artist_gate(artist: String, on: bool) -> String {
    if on {
        String::new()
    } else {
        artist
    }
}

/// ✓ 「当前该显示哪个会话」的**唯一判据**（纯函数，可单测）。
///
/// 返回 `(下标, 钉子是否命中)`。
///
/// 判据顺序**不可调换**：
/// ① 用户钉住的 id 仍存在 ⇒ 用它（**用户的显式选择必须赢过系统的自动判定**）
/// ② 否则系统的 `GetCurrentSession` 对应的会话
/// ③ 否则 0
///
/// ✗ 反序的后果（真机实测）：`select_session` 改的下标每轮都被
///   冲回系统当前 ⇒ 「切换」按钮第①步「还有下一个会话」**恒成立**
///   ⇒ 从设备面板**永远切不到音乐面板**，且**零日志**。
fn resolve_current_index(
    pinned: Option<&str>,
    sessions: &[SessionInfo],
    system_id: Option<&str>,
) -> (usize, bool) {
    if let Some(pid) = pinned {
        if let Some(pos) = sessions.iter().position(|s| s.id == pid) {
            return (pos, true);
        }
        // 钉住的会话已消失 ⇒ 落回系统当前（`false` = 钉子失效，调用方据此清空）
    }
    if let Some(sid) = system_id {
        if let Some(pos) = sessions.iter().position(|s| s.id == sid) {
            return (pos, false);
        }
    }
    (0, false)
}

fn refresh_snapshot(mgr: &GlobalSystemMediaTransportControlsSessionManager) {
    let Ok(list) = list_sessions(mgr) else { return };
    let mut sessions: Vec<SessionInfo> = list.iter().map(|(_, i)| i.clone()).collect();

    // ✓ 当前会话：**用户钉住的优先**，否则用系统的 `GetCurrentSession`，再否则第一个。
    //   ⚠ 顺序不能反：反了就是「每轮刷新都把用户的选择抹回系统当前」，
    //   而「切换」按钮的第①步（还有下一个会话）因此永远成立
    //   ⇒ **永远切不到另一个面板**（见 `pinned_session_id` 的注释）。
    let pinned = lock_unpoisoned(&SNAPSHOT).pinned_session_id.clone();
    let system_id = mgr
        .GetCurrentSession()
        .ok()
        .and_then(|cur| cur.SourceAppUserModelId().ok().map(|h| h.to_string()));
    let (current, pinned_hit) =
        resolve_current_index(pinned.as_deref(), &sessions, system_id.as_deref());
    // ✗ 钉子失效（应用退出）必须**在这里**清掉，不能放进下面的「内容有变化才写」里：
    //   否则快照恰好没变化时钉子会**永久留着**，之后每轮都白跑一次「钉子查找」。
    if pinned.is_some() && !pinned_hit {
        let mut g = lock_unpoisoned(&SNAPSHOT);
        g.pinned_session_id = None;
    }

    // ✓ 标题/艺人/封面只对**当前会话**取（每次都取所有会话的封面纯属浪费）
    let mut cover_hash = 0u64;
    let mut cover_size = 0u32;
    if let Some((session, info)) = list.get(current) {
        if let Ok(props) = session
            .TryGetMediaPropertiesAsync()
            .and_then(|op| op.join())
        {
            if let Ok(t) = props.Title() {
                sessions[current].title = t.to_string();
            }
            if let Ok(a) = props.Artist() {
                sessions[current].artist = a.to_string();
            }
            sessions[current].artist = apply_dev_artist_gate(
                std::mem::take(&mut sessions[current].artist),
                dev_empty_artist_enabled(),
            );
            if let Ok(Some(bytes)) = read_thumbnail(&props) {
                cover_hash = fnv1a(&bytes);
                cover_size = COVER_PX;
                if cover(cover_hash).is_none() {
                    if let Some(img) = decode_cover(&bytes) {
                        lock_unpoisoned(cover_cache()).put(cover_hash, img);
                    }
                }
            }
        }
        let _ = info;
    }

    // ✓ 去重：内容与下标都没变就不发通知（SMTC 事件会**重复**触发，
    //   不去重会让封面被反复重解码（实测每帧一次）。
    {
        let mut snap = lock_unpoisoned(&SNAPSHOT);
        let same =
            snap.sessions == sessions && snap.current == current && snap.cover_hash == cover_hash;
        if same {
            return;
        }
        snap.sessions = sessions;
        snap.current = current;
        snap.cover_hash = cover_hash;
        snap.cover_size = cover_size;
    }
    notify_widget();
}

/// 单向通知 widget 重绘 / 重估挂载。
pub fn notify_widget() {
    crate::taskbar_widget::on_music_changed();
}

// ═══════════════════════════════════════════════════════════════════
// 封面读取与解码
// ═══════════════════════════════════════════════════════════════════

/// 读封面的原始字节。
///
/// ✗ 四个坑见模块文档：不能 cast 成 DataReader、要 `CreateDataReader`、
///    `LoadAsync().join()` 返回 u32、`Thumbnail()` 不是 Option。
fn read_thumbnail(
    props: &windows::Media::Control::GlobalSystemMediaTransportControlsSessionMediaProperties,
) -> windows::core::Result<Option<Vec<u8>>> {
    use windows::core::Interface;
    use windows::Storage::Streams::{DataReader, IInputStream};

    let thumb = props.Thumbnail()?;
    let stream = thumb.OpenReadAsync()?.join()?;
    let size = stream.Size().unwrap_or(0);
    if size == 0 {
        return Ok(None);
    }
    let input: IInputStream = stream.cast()?;
    let reader = DataReader::CreateDataReader(&input)?;
    let loaded = reader.LoadAsync(size as u32)?.join()?;
    let mut buf = vec![0u8; loaded as usize];
    reader.ReadBytes(&mut buf)?;
    Ok(Some(buf))
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// 解码 + 缩放到 `COVER_PX` + **预乘 alpha**。
///
/// ✓ 缩放滤波显式指定（放大双线性 / 缩小最近邻），理由与设备图标完全同源：
///   本仓纪律「放大双线性 / 缩小最近邻，且**必须**在预乘空间插值」——
///   直接在直通 alpha 上插值会让透明像素的 RGB 混进边缘 ⇒ 黑晕。
fn decode_cover(bytes: &[u8]) -> Option<CoverImage> {
    let img = image::load_from_memory(bytes).ok()?.to_rgba8();
    let side = COVER_PX;
    let (w, h) = (img.width(), img.height());
    // ✗ **不得**写成 `w.min(h).min(COVER_PX * 4)`：那个 `.min(128)` 看似「限制
    //   处理量」，实则**把图裁成了中心 128×128**（400×400 封面的正中 32%）
    //   ⇒ 屏幕上表现为「封面只显示了一部分」。
    //   ✓ 正确做法：**取整张图的正方形部分**再缩放。`MAX_DECODE_PX` 只用来
    //   防止超大图吃掉内存，命中它时**先缩后裁**而不是**先裁后缩**。
    const MAX_DECODE_PX: u32 = 512;
    // 详细级记**源图分辨率**：封面糊有两个完全不同的成因（源图小 / 重采样差），
    // 不量出来就没法区分——而两者的修法互不相干。
    if crate::config::verbose_log_enabled() {
        crate::process::append_log(&format!(
            "[music] 封面源图 {w}x{h} → 缓存 {COVER_PX}x{COVER_PX}"
        ));
    }
    let (img, w, h) = if w.max(h) > MAX_DECODE_PX {
        // 超大图：先整体缩到上限内（**保持完整画面**），再取正方形
        let k = MAX_DECODE_PX as f32 / w.max(h) as f32;
        let nw = ((w as f32 * k).round() as u32).max(1);
        let nh = ((h as f32 * k).round() as u32).max(1);
        let small = image::imageops::resize(&img, nw, nh, image::imageops::FilterType::Triangle);
        (small, nw, nh)
    } else {
        (img, w, h)
    };
    let side_px = w.min(h);
    let src_x = (w - side_px) / 2;
    let src_y = (h - side_px) / 2;

    // 先做「正方形裁剪 + 预乘」，再缩放
    let crop = image::imageops::crop_imm(&img, src_x, src_y, side_px, side_px).to_image();
    let mut pre = image::RgbaImage::new(side_px, side_px);
    for y in 0..side_px {
        for x in 0..side_px {
            let p = crop.get_pixel(x, y).0;
            let a = p[3] as u32;
            pre.put_pixel(
                x,
                y,
                image::Rgba([
                    ((p[0] as u32 * a) / 255) as u8,
                    ((p[1] as u32 * a) / 255) as u8,
                    ((p[2] as u32 * a) / 255) as u8,
                    p[3],
                ]),
            );
        }
    }
    // ✗ 缩小**不用 Nearest**：照片类内容缩小时按点抽样会把细密纹理抽成噪点。
    //   两侧都用 Triangle（= 面积平均的近似），只有放大才另说。
    let filter = image::imageops::FilterType::Triangle;
    let small = image::imageops::resize(&pre, side, side, filter);
    Some(CoverImage {
        px: side,
        data: small.into_raw(),
    })
}

// ═══════════════════════════════════════════════════════════════════
// 控制命令（由 UI 线程调用 ⇒ 立刻投递给后台线程，绝不在调用方阻塞）
// ═══════════════════════════════════════════════════════════════════

#[cfg(test)]
mod tests {

    /// 开发门控 `PM_DEV_EMPTY_ARTIST` 的**纯**判据。
    ///
    /// 为什么要单测它：门控本身「有没有生效」很好测（「值变空」），
    ///   但**它会不会误伤**（关着时必须原样透传）才是容易写错的地方。
    #[test]
    fn dev_artist_gate_blanks_only_when_enabled() {
        assert_eq!(apply_dev_artist_gate("Aimer".into(), true), "");
        assert_eq!(
            apply_dev_artist_gate("Aimer".into(), false),
            "Aimer",
            "门控关着时必须原样透传（误伤会让所有会话都没艺人名）"
        );
        // 本来就是空串时，两种情况都应为空（幂等）
        assert_eq!(apply_dev_artist_gate(String::new(), false), "");
        assert_eq!(apply_dev_artist_gate(String::new(), true), "");
    }

    /// ✓ **用户的显式选择必须赢过系统的自动判定**。
    ///
    /// 可证伪：把 `resolve_current_index` 的判据顺序反过来（本用例立刻转红，
    /// 且症状是「切换按钮永远切不到另一个面板」——**零日志**的那种）。
    #[test]
    fn pinned_session_wins_over_system_current() {
        let sessions = vec![
            SessionInfo {
                id: "App.A".into(),
                title: "A".into(),
                artist: String::new(),
                playing: true,
                can_prev: false,
                can_play_pause: true,
                can_next: false,
            },
            SessionInfo {
                id: "App.B".into(),
                title: "B".into(),
                artist: String::new(),
                playing: false,
                can_prev: false,
                can_play_pause: true,
                can_next: false,
            },
        ];
        // 用户钉住 B，系统说当前是 A ⇒ 必须显示 B
        let (idx, hit) = resolve_current_index(Some("App.B"), &sessions, Some("App.A"));
        assert_eq!(idx, 1, "钉住的下标必须胜出（否则用户的选择每轮被抹掉）");
        assert!(hit, "钉子命中");

        // 没钉子 ⇒ 跟系统
        let (idx, hit) = resolve_current_index(None, &sessions, Some("App.A"));
        assert_eq!(idx, 0);
        assert!(!hit, "未钉住时不应报告命中（否则会误清钉子）");

        // 钉子指向已消失的会话 ⇒ 落回系统，且**报告未命中**以便清钉子
        let (idx, hit) = resolve_current_index(Some("App.GONE"), &sessions, Some("App.A"));
        assert_eq!(idx, 0, "钉子失效必须落回系统当前");
        assert!(!hit, "失效的钉子必须报告未命中（调用方据此清空）");

        // 都没有 ⇒ 0
        assert_eq!(resolve_current_index(None, &sessions, None), (0, false));
    }

    /// 会话列表**重排**时下标会漂移 ⇒ 记 id 才安全。
    /// 判据：同 id 在不同下标上都必须解析到**正确的那一个**。
    #[test]
    fn resolution_follows_the_id_not_the_index() {
        let mk = |id: &str| SessionInfo {
            id: id.into(),
            title: id.into(),
            artist: String::new(),
            playing: false,
            can_prev: false,
            can_play_pause: true,
            can_next: false,
        };
        let before = vec![mk("App.A"), mk("App.B")];
        let after = vec![mk("App.B"), mk("App.C"), mk("App.A")]; // B/C 插入，A 挪到末尾
        assert_eq!(resolve_current_index(Some("App.A"), &before, None).0, 0);
        assert_eq!(
            resolve_current_index(Some("App.A"), &after, None).0,
            2,
            "列表重排后仍须按 id 找到同一个会话（记下标就会指错应用）"
        );
    }
    use super::*;

    /// ✓ **后台线程不能在「收到消息」时退出**。
    ///
    /// 根因：循环退出条件写成 `pending = rx.recv_timeout(..).is_err()`
    /// ⇒ 超时(is_err=true)继续、**收到消息(is_err=false)反而退出**。
    /// 而 `request_refresh()` 会被**每个 SMTC 事件**调用 ⇒ 线程在第一条事件上死掉
    /// （实测约 90 秒后），订阅被 drop、快照被清空 ⇒ 面板按回落链退成设备组件。
    ///
    /// ⚠ 这个 bug 特别贵的地方在于**日志里看不出异常**（线程正常返回、无 panic）。
    ///
    /// ✓ 轮询预算必须**严格小于** worker 的 1.5s 兜底间隔。
    ///
    /// 依据：`await_playback_flip` 阻塞的是**唯一**的音乐 worker 线程。若预算
    ///   ≥ 兜底间隔，一次「应用拒不翻转」的切换会把兜底轮询**顶掉一整轮**，
    ///   图标反而比改前更慢。⇒ 预算必须留出余量，让兜底照常跑。
    /// ✓ 调**生产函数**取预算，不重抄公式。
    #[test]
    fn playpause_poll_budget_must_stay_below_the_fallback_interval() {
        let budget = playpause_poll_budget();
        let fallback = Duration::from_millis(1500);
        assert!(
            budget < fallback,
            "轮询预算 {budget:?} 必须 < 兜底间隔 {fallback:?}，否则兜底会被顶掉"
        );
        // ✓ 预算也不能太小：实测翻转发生在 ~40ms，窗口要罩得住它并留余量，
        //   否则偶发慢一次就退回「等 1.5s 兜底」。
        assert!(
            budget >= Duration::from_millis(300),
            "预算 {budget:?} 至少要罩住实测 ~40ms 的翻转变异 + 余量"
        );
    }

    /// 判据：向通道发一条消息，接收端**必须继续等**（只有 `Disconnected` 才退出）。
    /// ✗ 用 `recv`（而非 `try_recv` 轮询）：后者会让第二次等待直接返回 `Disconnected`。
    #[test]
    fn worker_loop_survives_incoming_message() {
        let (tx, rx) = std::sync::mpsc::channel::<Cmd>();
        // 模拟后台循环的等待逻辑
        // 只走**前 2 轮**：第 3 轮会阻塞在 `recv_timeout` 上，而 sender 仍活着
        // ⇒ 那里拿不到消息，断言不到任何东西（实测白等 150ms）。
        for _ in 0..2 {
            while let Ok(cmd) = rx.try_recv() {
                let _ = cmd;
            }
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(cmd) => {
                    let _ = cmd;
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        // 发 3 条，每条都应该被处理
        for _ in 0..3 {
            tx.send(Cmd::Refresh).unwrap();
        }
        // 关键：sender 还在（未 drop）⇒ 不该收到 Disconnected
        let mut processed = 0usize;
        for _ in 0..3 {
            while let Ok(cmd) = rx.try_recv() {
                let _ = cmd;
                processed += 1;
            }
            if processed >= 3 {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(processed, 3, "三条消息都应被处理（循环不能提前退出）");
        drop(tx);
        assert!(
            rx.recv_timeout(Duration::from_millis(50)).is_err(),
            "sender 全 drop 后才该收到 Disconnected"
        );
    }

    /// 有界轮询等条件成立（桩线程的退出与代际复位是**异步**的，断言前必须等落定）。
    /// 依据：10ms 步进 × 预算毫秒 = 最多 `budget_ms/10` 次；超时返回 `false`，
    ///   由调用处的断言自己转红，✗ 不得静默放行。
    fn wait_until<F: Fn() -> bool>(budget_ms: u64, f: F) -> bool {
        for _ in 0..(budget_ms / 10).max(1) {
            if f() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }

    /// ✓ 动 `WORKER_GEN` / `CMD_TX` 的用例必须**整段串行**（含用例内部的 `send_cmd`）。
    /// 依据：单飞槽与通道槽是进程级全局，`cargo test` 默认多线程跑用例 ⇒ 并发的另一条
    ///   用例会把「此刻没有 worker 在跑」这个前提踩成「别人正占着槽」，
    ///   于是「必须认领成功」与「必须拒绝再起」两侧都能随机翻面。
    /// 位置：本模块内凡碰这两枚全局的用例，第一行就取该守卫并持有到用例结束。
    fn worker_guard() -> std::sync::MutexGuard<'static, ()> {
        static SERIAL: Mutex<()> = Mutex::new(());
        lock_unpoisoned(&SERIAL)
    }

    /// ✓ **后台线程自灭后必须能被重新拉起，且命令通道跟着换代**。
    ///
    /// 根因：单飞标志是一次性布尔，线程在「取 SMTC 会话管理器失败」那条腿上直接 return，
    ///   标志却留为真 ⇒ `taskbar_widget::ensure_music_worker` 读到的 `worker_started()`
    ///   永远成立 ⇒ 再起腿永不触发，任务栏音乐组件与手机底栏**永久空**，只能重启应用。
    /// 可证伪：删掉 `spawn_worker` 出口那句 CAS 复位 ⇒ 第②段转红；
    ///   把 `CMD_TX` 换回只在首次写入的 `OnceLock` ⇒ 第③段转红。
    /// ✓ 桩线程体只走「单飞 / 复位 / 换装」三段，✗ 不得改成真调 `music_worker_loop`
    ///   （那会 `CoInitializeEx` 并无超时等 WinRT）。
    #[test]
    fn dead_worker_releases_single_flight_and_rearms_channel() {
        let _guard = worker_guard();
        // ① 第一代：桩线程取一条命令就返回
        let first = std::sync::Arc::new(Mutex::new(Vec::<Cmd>::new()));
        let sink = first.clone();
        assert!(
            spawn_worker(move |rx| {
                if let Ok(cmd) = rx.recv_timeout(Duration::from_millis(2000)) {
                    lock_unpoisoned(&sink).push(cmd);
                }
            }),
            "没有线程在跑时必须认领成功"
        );
        assert!(worker_started(), "线程活着时必须报「已起」");
        assert!(
            !spawn_worker(|_| {}),
            "已有一代在跑时必须拒绝再起（单飞幂等）"
        );
        send_cmd(Cmd::Refresh);
        // ② 桩线程退出 ⇒ 出口复位腿把代际清 0（旧码在这里恒真）
        assert!(
            wait_until(2000, || !worker_started()),
            "线程退出后必须报「没起」，否则再起腿永远走不到"
        );
        assert_eq!(
            lock_unpoisoned(&first).clone(),
            vec![Cmd::Refresh],
            "命令必须落进第一代通道"
        );
        // ③ 重新拉起：通道若不随代际换装，这里就永远收不到命令
        let second = std::sync::Arc::new(Mutex::new(Vec::<Cmd>::new()));
        let sink2 = second.clone();
        assert!(
            spawn_worker(move |rx| {
                if let Ok(cmd) = rx.recv_timeout(Duration::from_millis(2000)) {
                    lock_unpoisoned(&sink2).push(cmd);
                }
            }),
            "复位后必须能被重新拉起"
        );
        send_cmd(Cmd::Next);
        assert!(
            wait_until(2000, || !lock_unpoisoned(&second).is_empty()),
            "重起的线程必须收到命令——命令通道不随代际换装时这里收不到"
        );
        assert_eq!(
            lock_unpoisoned(&second).clone(),
            vec![Cmd::Next],
            "第二代线程只能收到换装后通道里的命令"
        );
        // 收尾：等第二代桩线程退出并复位，✗ 不得把全局状态留给其他用例
        assert!(
            wait_until(2000, || !worker_started()),
            "桩线程退出后代际必须回到 0"
        );
    }

    /// ✓ **`send_cmd` 遇到断开的通道必须当场复活线程并把那条命令投进去**。
    ///
    /// 根因：旧实现 `send` 失败只落一行日志就返回，而按键本身等不到任何兜底——事件驱动的三条
    ///   腿不由按键触发，定时腿最长要等一个 30s 节拍（口径见
    ///   `taskbar_widget::TickPlan::revive_music`）；`cmd_play_pause()` 返回 `()`、
    ///   LAN 命令层回 `Ok` ⇒ 用户按了键、界面以为切了，实际什么都没发生。
    /// 可证伪：删掉 `send_cmd_reviving` 的复活腿（退回旧实现）⇒ ①② 两段同批转红；
    ///   把 `CMD_TX` 换回只在首次写入的 `OnceLock` ⇒ ② 转红。
    /// ✓ 桩线程体必须**持续收直到显式叫停**（真 worker 是循环）：一次性的桩会在补投落地前
    ///   就复位代际，①「由假变真」就退化成看调度的断言。
    #[test]
    fn send_cmd_revives_a_dead_channel_and_redelivers() {
        let _guard = worker_guard();
        // 前置：起一枚立刻返回的桩线程并等它退出 ⇒ 造出「worker 自灭」的真实现场
        //   （代际已复位、`CMD_TX` 里留着接收端已析构的旧 `Sender`）。
        //   ✗ 不得手改这两枚全局造状态——手改会把「出口复位腿是否真的跑过」一起抹掉。
        assert!(spawn_worker(|_rx| {}), "前置桩线程必须能认领代际");
        assert!(
            wait_until(2000, || !worker_started()),
            "前置桩线程必须已退出，否则本条测的是幂等腿而不是复活腿"
        );
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let got = std::sync::Arc::new(Mutex::new(Vec::<Cmd>::new()));
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        // ✓ 投递要放到另一条线程上、并等它**有界**完成：哪天有人把复活调用挪进 `CMD_TX`
        //   锁内，`spawn_worker` 会在这把非重入锁上自锁 ⇒ 本断言 2s 后转红，
        //   ✗ 而不是让整个测试进程挂死（挂死会拖着一旁所有用例一起超时，看不出谁的锅）。
        let stopping = stop.clone();
        let received = got.clone();
        let finished = done.clone();
        std::thread::spawn(move || {
            send_cmd_reviving(Cmd::PlayPause, move |rx| {
                while !stopping.load(Ordering::Acquire) {
                    if let Ok(cmd) = rx.recv_timeout(Duration::from_millis(20)) {
                        lock_unpoisoned(&received).push(cmd);
                    }
                }
            });
            finished.store(true, Ordering::Release);
        });
        assert!(
            wait_until(2000, || done.load(Ordering::Acquire)),
            "send_cmd 不能在自己的锁上自锁（复活调用点必须在锁外）"
        );
        // ① 复活腿：代际必须由 0 变非 0（旧码在这里恒 0，只留下一行日志）
        assert!(
            worker_started(),
            "通道断开后必须当场复活后台线程，只记日志等于静默吞掉按键"
        );
        // ② 补投腿：命令必须落进**换装后的新通道**，而不是被丢进旧 Sender
        assert!(
            wait_until(2000, || !lock_unpoisoned(&got).is_empty()),
            "复活后必须重新取一次通道补投，否则用户那一次按键仍然丢失"
        );
        assert_eq!(
            lock_unpoisoned(&got).clone(),
            vec![Cmd::PlayPause],
            "复活那一趟只许补投一次"
        );
        // ③ 幂等腿：复活成功后紧接着再投，不得再起第二条线程（`WORKER_GEN` 只能被认领一次）
        send_cmd_reviving(Cmd::Next, |_| {});
        assert!(
            wait_until(2000, || lock_unpoisoned(&got).len() == 2),
            "第二条命令必须继续落进同一代通道"
        );
        assert_eq!(
            lock_unpoisoned(&got).clone(),
            vec![Cmd::PlayPause, Cmd::Next]
        );
        // 收尾：叫停桩线程并等代际归零，✗ 不得把全局状态留给其他用例
        stop.store(true, Ordering::Release);
        assert!(
            wait_until(2000, || !worker_started()),
            "桩线程退出后代际必须回到 0（否则下一条用例的起点就不成立）"
        );
    }

    /// ✓ **通道从没装过（`CMD_TX` 为 `None`）时也必须复活并投出去**——旧实现对这一支整段跳过，
    /// 连日志都不打（`if let Some(tx)` 把 `None` 直接吞了）。
    /// 依据：这一支是真机可达路径，「worker 还没起就有命令进来」在按需启动的口径下必然出现。
    /// 可证伪：把复活腿塞回 `if let Some(tx) = tx { … }` 块内 ⇒ 本条转红（线程起不来）。
    #[test]
    fn send_cmd_revives_from_an_unset_channel() {
        let _guard = worker_guard();
        // 前置：把通道退回进程初态「从未装过」。✗ 这是**用例侧**的复位，生产写手仍只有
        //   [`spawn_worker`]（判据在 `CMD_TX` 头上），故整段留在 `#[cfg(test)]` 模块里。
        *lock_unpoisoned(&CMD_TX) = None;
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let got = std::sync::Arc::new(Mutex::new(Vec::<Cmd>::new()));
        let stopping = stop.clone();
        let received = got.clone();
        send_cmd_reviving(Cmd::PlayPause, move |rx| {
            while !stopping.load(Ordering::Acquire) {
                if let Ok(cmd) = rx.recv_timeout(Duration::from_millis(20)) {
                    lock_unpoisoned(&received).push(cmd);
                }
            }
        });
        assert!(worker_started(), "`CMD_TX` 为空同样要复活后台线程");
        assert!(
            wait_until(2000, || !lock_unpoisoned(&got).is_empty()),
            "空通道复活后必须补投，否则第一次按键仍然被吞"
        );
        assert_eq!(lock_unpoisoned(&got).clone(), vec![Cmd::PlayPause]);
        stop.store(true, Ordering::Release);
        assert!(
            wait_until(2000, || !worker_started()),
            "桩线程退出后代际必须回到 0"
        );
    }

    /// ✓ **封面缓存画布必须大于任何目标尺寸**。
    ///
    /// 根因与设备图标当初同源：`COVER_PX` 曾是 **32**，而绘制时目标边长是
    /// `taskbar_widget` 的 `m.icon`（随 DPI 与缩放档位变，125% ⇒ 40）。
    /// 32 → 40 是**放大** ⇒ 照片类内容被摊成柔和色带。
    ///
    /// 判据一（尺寸）：`COVER_PX` 至少要能覆盖 200% 缩放的 `m.icon`（64px）。
    /// 可证伪：把 `COVER_PX` 改回 32 ⇒ 转红。
    #[test]
    fn cover_cache_outlives_every_display_size() {
        // 200% 系统缩放 ⇒ m.icon = 32 × 200/96 ≈ 67，取 64 作上界
        let max_display = 64u32;
        assert!(
            COVER_PX >= max_display * 2,
            "COVER_PX={COVER_PX} 太小：目标最大 {max_display}px 时只剩 {:.1}x 余量，             缩放会退化成**放大**（= 糊）",
            COVER_PX as f32 / max_display as f32
        );
    }

    /// ✓ **封面必须取整张图，不是中心裁剪**。
    ///
    /// 根因：解码时写了 `w.min(h).min(COVER_PX * 4)`，那个 `.min(128)` 本意是
    /// 「限制处理量」，实际把 400×400 的封面**裁成了中心 128×128**（正中 32%）。
    ///
    /// 判据构造：中心 40×40 纯红、其余纯蓝的 400×400 图
    /// → 若仍裁剪，32×32 输出**几乎全红**
    /// → 若取整张，输出**以蓝为主**（红只占 (40/400)² ≈ 1%）。
    #[test]
    fn cover_decodes_whole_image_not_center_crop() {
        const N: u32 = 400;
        let mut img = image::RgbaImage::new(N, N);
        for y in 0..N {
            for x in 0..N {
                let center = (180..220).contains(&x) && (180..220).contains(&y);
                img.put_pixel(
                    x,
                    y,
                    if center {
                        image::Rgba([255, 0, 0, 255])
                    } else {
                        image::Rgba([0, 0, 255, 255])
                    },
                );
            }
        }
        let mut cur = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut cur, image::ImageFormat::Png)
            .expect("encode");
        let bytes = cur.into_inner();

        let Some(out) = decode_cover(&bytes) else {
            panic!("构造的 PNG 应当能解码");
        };
        let side = COVER_PX as usize;
        let mut red = 0usize;
        for i in 0..(side * side) {
            let px = &out.data[i * 4..i * 4 + 4];
            if px[0] > 150 && px[2] < 100 {
                red += 1;
            }
        }
        let total = side * side;
        assert!(
            red < total / 20,
            "红色占 {:.1}% ⇒ 仍在做**中心裁剪**（不是整张图）",
            red as f64 * 100.0 / total as f64
        );
    }

    /// 判据：滑动切换在**单会话**上也要回环成立（手势不得因「只有一个会话」变成死操作）；
    /// 只有零会话才无可切目标；前后两向都按 `len` 取模闭合。
    /// 可证伪：把 `len == 0` 改回 `len <= 1` ⇒ 单会话那两行转红。
    #[test]
    fn advance_session_index_wraps_both_ways_and_keeps_singleton() {
        assert_eq!(super::advance_session_index(0, 0, true), None);
        assert_eq!(super::advance_session_index(0, 0, false), None);
        // 单会话：两向都回环到自己
        assert_eq!(super::advance_session_index(0, 1, true), Some(0));
        assert_eq!(super::advance_session_index(0, 1, false), Some(0));
        // 双会话：前后两向互逆
        assert_eq!(super::advance_session_index(0, 2, true), Some(1));
        assert_eq!(super::advance_session_index(0, 2, false), Some(1));
        assert_eq!(super::advance_session_index(1, 2, true), Some(0));
        // 三会话：跨过首尾
        assert_eq!(super::advance_session_index(2, 3, true), Some(0));
        assert_eq!(super::advance_session_index(0, 3, false), Some(2));
    }

    #[test]
    fn encode_cover_jpeg_base64_composites_premultiplied_rgba() {
        use base64::Engine;
        // 合法缓冲：2×2，全不透明红 + 全透明（应当落中性底而非纯黑）
        let cover = CoverImage {
            px: 2,
            data: vec![
                200, 40, 40, 255, // 全不透明红
                0, 0, 0, 0, // 全透明（预乘必为 0）
                0, 0, 0, 0, 200, 40, 40, 255,
            ],
        };
        let b64 = super::encode_cover_jpeg_base64(&cover).expect("合法封面必须编出 base64");
        let raw = base64::engine::general_purpose::STANDARD
            .decode(&b64)
            .expect("输出必须是合法标准 base64");
        assert!(raw.starts_with(&[0xFF, 0xD8]), "编码结果必须是 JPEG 头");
        let decoded = image::load_from_memory(&raw)
            .expect("JPEG 必须可反解")
            .to_rgb8();
        let bg_px = decoded.get_pixel(1, 0).0;
        assert!(
            bg_px[0] > 10 && bg_px[1] > 10 && bg_px[2] > 10,
            "全透明像素必须合成中性底而非发黑: {bg_px:?}"
        );
        // 异常缓冲长度与 0 边长必须拒绝
        assert!(super::encode_cover_jpeg_base64(&CoverImage {
            px: 0,
            data: vec![]
        })
        .is_none());
        assert!(super::encode_cover_jpeg_base64(&CoverImage {
            px: 2,
            data: vec![0; 12]
        })
        .is_none());
    }

    /// 判据：订退配对的两条用例**只能**用本函数扫描，✗ 不得各自再写一份，也✗ 不得按接收者变量名
    ///   （`session.` / `mgr.`）筛——变量一改名（`let s = x.clone()`、换持有者字段）一枚真订阅就
    ///   被扫成不存在，防线静默失效。
    /// 依据：WinRT 投影里增退订都以 `…Changed(` 结尾且方法名就是事件名 ⇒ 名字本身即判据；紧邻 `(`
    ///   保证命中的是调用点（`SessionsChangedEventArgs` 一类类型名后面不跟 `(`，天然不命中）。
    ///   本文件实测调用点：会话层 3+3、manager 层 2+2，判定面内无其他 `Changed(` 形态。
    /// 位置：两条配对用例的唯一扫描点；记录的位置是**事件名起始偏移**，供「退订腿独立性」与
    ///   「订阅腿窗口」两判定按出现序切窗口。
    /// 可证伪：`renamed.TimelinePropertiesChanged(&h)` 多订一枚且从不退 ⇒ 按名字核数的用例必须红
    ///   （改按接收者扫的旧版对这条实测绿）。
    /// 判定面扫出的一对调用点（元素 = 「事件名 + 名字在剥注释文本里的起始字节偏移」，偏移供切窗口用）。
    /// ✓ 用结构体而不是元组返回：两类调用点在两条用例里按同名顺序解构，写成 `(Vec<_>, Vec<_>)`
    ///   在 clippy 眼里就是「复杂类型」，调用点也得靠 `.0` / `.1` 记哪个是订哪个是退。
    struct Calls<'a> {
        subs: Vec<(&'a str, usize)>,
        rems: Vec<(&'a str, usize)>,
    }

    fn changed_calls(stripped: &str) -> Calls<'_> {
        let mut subs: Vec<(&str, usize)> = Vec::new();
        let mut rems: Vec<(&str, usize)> = Vec::new();
        let mut from = 0usize;
        while let Some(rel) = stripped[from..].find("Changed(") {
            let open = from + rel;
            let mut start = open;
            while start > 0 {
                match stripped[..start].chars().next_back() {
                    Some(c) if c.is_alphanumeric() || c == '_' => start -= c.len_utf8(),
                    _ => break,
                }
            }
            let name = &stripped[start..open + "Changed".len()];
            from = open + 1;
            if let Some(event) = name.strip_prefix("Remove") {
                rems.push((event, start));
            } else {
                subs.push((name, start));
            }
        }
        Calls { subs, rems }
    }

    /// 判据：同名事件的订退**次数**也要相等。✗ 只按名字配对不够——「同一事件订两枚只退一枚」
    ///   在名字集合上完全对称，而它正是换名之外剩下的那条泄漏形态。
    /// 位置：两条配对用例的唯一核数点（名字配对与逐名核数两手都要过，同时骗过两条需要两处同改）。
    fn assert_same_subscribe_count(
        tag: &str,
        subscribed: &[(&str, usize)],
        removals: &[(&str, usize)],
    ) {
        let mut events: Vec<&str> = subscribed
            .iter()
            .map(|(name, _)| *name)
            .chain(removals.iter().map(|(name, _)| *name))
            .collect();
        events.sort_unstable();
        events.dedup();
        for event in events {
            let sub = subscribed.iter().filter(|(name, _)| *name == event).count();
            let rem = removals.iter().filter(|(name, _)| *name == event).count();
            assert_eq!(
                sub, rem,
                "{tag}：事件 {event} 订了 {sub} 次只退 {rem} 次：多出来的令牌无处可退"
            );
        }
    }

    /// 判据：manager 层**每一枚**事件订阅都必须有同名的 `Remove*` 退订腿，缺哪一枚就点名哪一枚。
    /// 依据：WinRT 退订要真机 COM，单测构造不出管理器 ⇒ 只能钉调用点文本（同文件的会话级
    ///   `every_session_event_subscription_has_a_matching_remove` 与之并列）；不退订的后果是
    ///   回调与线程死活无关地常驻，一次媒体事件就能唤醒并复活 worker。
    /// ✓ 判定面必须先剥注释：不剥等于把「写了这行注释」当成「做了这件事」——摘掉调用、留一句
    ///   提到它的注释照样绿。
    /// ✓ 配对按**事件名**判：缺哪一枚就要点名哪一枚。
    /// ✗ 不得**只**写成整体命中数相等（总数相等会同时放过换名与同名多订）——先按事件名配对，再逐名核次数。
    /// ✓ 每一枚退订调用前都必须有**它自己的** `if let Some` 取令牌守卫（相邻两枚之间也算）：
    ///   两枚共用一条守卫 = 一枚订阅失败就把另一枚的退订一起带走（AGENTS「失败路径不得留下
    ///   成功状态」在本处的形状）。
    /// 位置：切片从守卫结构的声明起、到文件尾止，测试模块整体落在它之前 ⇒ 本用例自己的字面量
    ///   进不了判定面（切片里出现 `#[test]` 说明锚点已落进测试模块，直接判红）。
    /// 剥注释的唯一实现点是 `lan_control::events::strip_comments`（跨模块门面，实现在其测试
    ///   模块里），✗ 不得在此另写一份。
    /// 可证伪：删掉 `RemoveSessionsChanged` 那一行 ⇒ 红并点名 `SessionsChanged`；把那一行注释掉
    ///   ⇒ 同一条仍红；把两枚退订合成一条共用守卫 ⇒ 红并点名第一枚（守卫不是 `if let Some`）；
    ///   给 `subscribe_manager` 补一枚没有退订腿的新事件 ⇒ 红并点名该枚；在改名后的接收者上多订
    ///   一枚且从不退（`mgrx.CurrentSessionChanged`）⇒ 仍红（扫描不认接收者，逐名核数兜住多订）。
    #[test]
    fn every_manager_event_subscription_has_a_matching_remove() {
        // ✓ 锚点串必须拆成两段拼出来：写成一条字面量会让首次命中落在本用例这一行上 ⇒ 切片起点
        //   退进测试模块（下面的 `#[test]` 守卫正是为此而设，注入实测即红）。
        const ANCHOR: &str = concat!("struct Manager", "Subscription");
        const OWN_GUARD: &str = "if let Some(";
        let src = include_str!("taskbar_music.rs");
        let at = src
            .find(ANCHOR)
            .expect("manager 退订守卫已不在文件尾段 ⇒ 切片锚点失效");
        let stripped = crate::lan_control::events::strip_comments(&src[at..]);
        assert!(
            !stripped.contains("#[test]"),
            "manager 订阅的判定面里卷进了测试代码 ⇒ 锚点已落到测试模块之内"
        );

        let Calls { subs, rems } = changed_calls(&stripped);
        let removed: Vec<&str> = rems.iter().map(|(event, _)| *event).collect();
        assert!(
            !subs.is_empty(),
            "一枚 manager 事件订阅都没扫到 ⇒ 扫描失效，不得当成干净放行"
        );
        for (event, _) in &subs {
            assert!(
                removed.contains(event),
                "manager 事件 {event} 只订不退：线程死后它的回调仍能唤醒并复活 worker"
            );
        }
        for event in &removed {
            assert!(
                subs.iter().any(|(name, _)| name == event),
                "退订腿 {event} 找不到对应订阅 ⇒ 守卫字段与订阅腿已不同源"
            );
        }
        assert_same_subscribe_count("manager", &subs, &rems);
        // 上一枚退订之后、本枚退订之前必须再出现一次取令牌守卫，否则这两枚共用同一条守卫
        let mut window_start = 0usize;
        for (event, call_at) in &rems {
            assert!(
                stripped[window_start..*call_at].contains(OWN_GUARD),
                "退订腿 {event} 没有自己的取令牌守卫：一枚订阅失败会连带另一枚不退"
            );
            window_start = *call_at;
        }
    }

    /// 判据：会话级**每一枚**事件订阅都必须有同名的 `Remove*` 退订腿，缺哪一枚就点名哪一枚。
    /// 依据：会话回调与 manager 层走同一条唤醒腿（`fire` → `request_refresh` → `send_cmd`
    ///   复活线程）；单测构造不出 SMTC 会话 ⇒ 只能钉调用点文本（同文件的 manager 用例同一手法）。
    /// ✓ 判定面必须先剥注释：不剥等于把「写了这行注释」当成「做了这件事」——摘掉调用、留一句
    ///   提到它的注释照样绿。
    /// ✓ 配对按**事件名**判：缺哪一枚就要点名哪一枚。
    /// ✗ 不得**只**写成整体命中数相等（总数相等会同时放过换名与同名多订）——先按事件名配对，再逐名核次数。
    /// ✓ 每一枚退订调用前都必须有**它自己的** `if let Some` 取令牌守卫（相邻两枚之间也算）：
    ///   三枚共用一条守卫 = 一枚订阅失败就把其余两枚的退订一起带走。
    /// ✓ 每一枚订阅腿都必须「边订边记账」：腿内要有显式失败出口，✗ 不得退回 `.ok()?` 半途返回
    ///   ——那是「失败路径留下成功状态」在会话层的第二种形状（守卫从未构造，已订的无处可退）。
    /// 位置：切片从守卫结构的声明起、到下一段的第一个函数为止，测试模块整体落在它之后 ⇒
    ///   本用例自己的字面量进不了判定面（切片里出现 `#[test]` 说明锚点已落进测试模块，直接判红）。
    /// 剥注释的唯一实现点是 `lan_control::events::strip_comments`（跨模块门面），✗ 不得在此另写一份。
    /// 可证伪：注释掉 `RemovePlaybackInfoChanged` 那一整块 ⇒ 红并点名 `PlaybackInfoChanged`；
    ///   三枚退订合成一条共用守卫 ⇒ 红并点名第一枚；第 2 枚订阅腿退回 `.ok()?` ⇒ 红并点名它；
    ///   给 `subscribe` 补一枚没有退订腿的事件 ⇒ 红并点名该枚；同一枚事件换接收者名多订一次且从不退
    ///   （`renamed.TimelinePropertiesChanged`）⇒ 仍红（扫描不认接收者，逐名核数兜住多订）。
    #[test]
    fn every_session_event_subscription_has_a_matching_remove() {
        // ✓ 两枚锚点串都必须拆成两段拼出来：写成一条字面量会让首次命中落在本用例这两行上
        //   ⇒ 切片起点或终点退进测试模块（下面的 `#[test]` 守卫正是为此而设，注入实测即红）。
        const ANCHOR: &str = concat!("struct ", "Subscription {");
        const ANCHOR_END: &str = concat!("fn dev_empty_", "artist_enabled");
        const OWN_GUARD: &str = "if let Some(";
        const FAILURE_EXIT: &str = "return None";
        const DISCARD: &str = ".ok()?";
        let src = include_str!("taskbar_music.rs");
        let at = src
            .find(ANCHOR)
            .expect("会话退订守卫已不在订阅段之前 ⇒ 切片起点锚点失效");
        let end = src
            .find(ANCHOR_END)
            .expect("会话订阅段之后的锚点已失效 ⇒ 切片终点无从确定");
        assert!(
            end > at,
            "会话订阅的两枚锚点已换序 ⇒ 判定面是空集，不得当成干净放行"
        );
        let stripped = crate::lan_control::events::strip_comments(&src[at..end]);
        assert!(
            !stripped.contains("#[test]"),
            "会话订阅的判定面里卷进了测试代码 ⇒ 锚点已落到测试模块之内"
        );

        let Calls { subs, rems } = changed_calls(&stripped);
        let removed: Vec<&str> = rems.iter().map(|(event, _)| *event).collect();
        assert!(
            !subs.is_empty(),
            "一枚会话事件订阅都没扫到 ⇒ 扫描失效，不得当成干净放行"
        );
        for (event, _) in &subs {
            assert!(
                removed.contains(event),
                "会话事件 {event} 只订不退：线程死后它的回调仍能唤醒并复活 worker"
            );
        }
        for event in &removed {
            assert!(
                subs.iter().any(|(name, _)| name == event),
                "退订腿 {event} 找不到对应订阅 ⇒ 守卫字段与订阅腿已不同源"
            );
        }
        assert_same_subscribe_count("会话", &subs, &rems);
        // 上一枚退订之后、本枚退订之前必须再出现一次取令牌守卫，否则这几枚共用同一条守卫
        let mut window_start = 0usize;
        for (event, call_at) in &rems {
            assert!(
                stripped[window_start..*call_at].contains(OWN_GUARD),
                "退订腿 {event} 没有自己的取令牌守卫：一枚订阅失败会连带其余几枚不退"
            );
            window_start = *call_at;
        }
        // 每一枚订阅腿的窗口 = 本枚调用点到下一枚调用点（最后一枚到判定面末尾）
        for (idx, (event, call_at)) in subs.iter().enumerate() {
            let next = match subs.get(idx + 1) {
                Some((_, at)) => *at,
                None => stripped.len(),
            };
            let leg = &stripped[*call_at..next];
            assert!(
                leg.contains(FAILURE_EXIT),
                "订阅腿 {event} 没有显式失败出口：半途失败时守卫已订的那几枚无处交回"
            );
            assert!(
                !leg.contains(DISCARD),
                "订阅腿 {event} 用 .ok()? 半途返回：已订成功的令牌连人一起丢掉，永不退订"
            );
        }
    }

    /// 判据：`spawn_worker` 的**两条出口腿**都必须复位 `WORKER_GEN`（线程体自然退出腿、
    ///   `Builder::spawn` 失败腿），且**成功腿一条都不许有**——复位写进 `Ok` 臂等于线程还活着就把槽放开。
    /// 依据：认领用的是 CAS(0 → gen)，槽一旦被占住而无人复位，`is_worker_alive` 就永远答「有」，
    ///   `request_refresh` 与 `send_cmd` 的复活腿从此静默跳过 ⇒ 音乐面板与控制键哑到进程结束。
    ///   建线程会失败是平台事实（低资源时 `io_error`），不是可以假设不发生的情形。
    /// ✓ 判定面按位置切三段各自核次数（线程体段 = 1、`Ok` 臂 = 0、`Err` 臂 = 1），✗ 不得只数
    ///   整段命中总数——总数 2 对「复位从 `Err` 臂挪进 `Ok` 臂」这一类换位置完全失明。
    /// 位置：`WORKER_GEN` 的写入口径在 `spawn_worker` 头注（置位与复位只在本函数），本用例只兜
    ///   「失败腿别被漏掉」这一条；线程体那条腿由 `dead_worker_releases_single_flight_and_rearms_channel`
    ///   等行为用例兜（注入实测：摘掉它三条用例齐红）。
    /// 可证伪：注释掉失败腿的 `compare_exchange(gen, 0, …)` ⇒ 红并点名失败腿；把它整条挪进成功臂
    ///   （总数仍是 2）⇒ 红并点名成功臂；注释掉线程体那条 ⇒ 红并点名线程体段。
    #[test]
    fn both_spawn_legs_release_the_single_flight_flag() {
        // ✓ 锚点串拆两段拼出：写成一条字面量会命中本用例这两行 ⇒ 切片落进测试模块（`#[test]` 守卫兜）。
        const ANCHOR: &str = concat!("fn spawn_", "worker");
        const ANCHOR_END: &str = concat!("fn music_worker_", "loop");
        const RELEASE: &str = "compare_exchange(gen, 0";
        let src = include_str!("taskbar_music.rs");
        let at = src
            .find(ANCHOR)
            .expect("单飞认领函数已改名或挪走 ⇒ 复位腿判定面失效");
        let end = src
            .find(ANCHOR_END)
            .expect("spawn_worker 之后的锚点已失效 ⇒ 判定面终点无从确定");
        assert!(
            end > at,
            "spawn_worker 的两枚锚点已换序 ⇒ 判定面是空集，不得当成干净放行"
        );
        let stripped = crate::lan_control::events::strip_comments(&src[at..end]);
        assert!(
            !stripped.contains("#[test]"),
            "复位腿的判定面里卷进了测试代码 ⇒ 锚点已落到测试模块之内"
        );

        let match_at = stripped
            .find("match spawned {")
            .expect("spawn_worker 里已没有 `match spawned {` ⇒ 三腿分辨的位置口径失效");
        let err_at = stripped[match_at..]
            .find("Err(")
            .map(|rel| match_at + rel)
            .expect("`match spawned` 之后没有 `Err(` 臂 ⇒ 失败腿已不存在");
        let body_leg = &stripped[..match_at];
        let ok_leg = &stripped[match_at..err_at];
        let err_leg = &stripped[err_at..];
        let in_body = body_leg.matches(RELEASE).count();
        let in_ok = ok_leg.matches(RELEASE).count();
        let in_err = err_leg.matches(RELEASE).count();
        assert_eq!(
            in_body, 1,
            "线程体出口腿的代际复位不是恰好一处（实测 {in_body} 处）⇒ 复位口径已散，不得只钉「有就行」"
        );
        assert_eq!(
            in_ok, 0,
            "成功臂里出现了代际复位（实测 {in_ok} 处）：线程还活着槽就空了，下一次复活会起第二条 worker"
        );
        assert_eq!(
            in_err, 1,
            "建线程失败腿没有复位代际：单飞槽永久占住，音乐自愈与播放控制键哑到进程结束"
        );
        assert!(
            err_leg.contains("false"),
            "失败腿不再返回 false ⇒ 本用例的位置口径需同步更新"
        );
    }
}

// ═══════════════════════════════════════════════════════════════════
// 控制命令
// ═══════════════════════════════════════════════════════════════════

/// 控制命令（作用于「快照里的当前会话」）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cmd {
    Prev,
    PlayPause,
    Next,
    /// 纯唤醒：不执行任何 SMTC 调用，只让 worker 立刻重取一次快照。
    ///
    /// ✓ 单列一个变体而不是「发个空命令」：`send_cmd` 的语义是**执行**，
    ///   拿它当唤醒会在 worker 里走进 `TryXxxAsync` —— 那是真的会去按播放键。
    Refresh,
}

/// 命令通道：`UI 线程 → 后台线程`。✗ **只入队不阻塞**（UI 线程绝不能等 SMTC）。
///
/// ✓ 必须是**可换装**的槽而不是 `OnceLock`：worker 自灭后重起的是另一条通道，
///   旧 `Sender` 的接收端已随旧线程析构 ⇒ 发进去只会被丢弃，自愈只剩显示、
///   控制键（播放 / 上下曲）全哑。生产写入点只有 [`spawn_worker`] 一处。
static CMD_TX: Mutex<Option<Sender<Cmd>>> = Mutex::new(None);

/// 投递一条控制命令（**fire-and-forget**，UI 线程零等待）。
///
/// ✓ 通道不可用时必须**当场复活后台线程并补投一次**（`send` 失败与 `CMD_TX` 为空**两支都要**）：
/// ✓ 复活只许经 [`spawn_worker`]，本函数不得自己装通道、不得自己复位代际。
/// 依据：`Sender::send` 失败 ⇔ 接收端已随 worker 线程析构；三条事件驱动腿（进程启动 /
///   `apply_from_config` 挂载决策 / 起服）都不会被这次按键触发，唯一会补起的定时腿最长要等
///   一个 30s 节拍（口径见 `taskbar_widget::TickPlan::revive_music`）⇒ 只记日志等于「用户按了
///   播放键、界面以为切了、实际什么都没发生」，
///   正面撞 AGENTS「失败后状态与用户操作不一致的一律不得静默」。
/// 位置：`WORKER_GEN` 与 `CMD_TX` 的写手只有 [`spawn_worker`]，本函数只是它的又一个调用点。
pub fn send_cmd(cmd: Cmd) {
    send_cmd_reviving(cmd, music_worker_loop)
}

/// [`send_cmd`] 的实现体，**复活线程体可注入**（沿用 [`spawn_worker`] 的取向：生产传真身、
/// 用例传桩）。
/// 依据：真 `music_worker_loop` 一进门就 `CoInitializeEx` 并无超时等 WinRT，单测调它 = 挂死。
fn send_cmd_reviving(cmd: Cmd, revive: impl FnOnce(Receiver<Cmd>) + Send + 'static) {
    // ✓ 锁内只取 `Sender` 的克隆（纯内存），`send` 在锁外——持锁发送等于把通道内部锁
    //   叠在 `CMD_TX` 上，而这条边不在锁序白名单里。
    // ✓ 守卫是语句级临时量，本行结束即放锁 ⇒ 下面的复活调用点天然在锁外
    //   （`spawn_worker` 自己要拿 `CMD_TX` 换装，持锁调用即自死锁）。
    let tx = lock_unpoisoned(&CMD_TX).as_ref().cloned();
    if let Some(tx) = tx {
        if tx.send(cmd).is_ok() {
            return;
        }
    }
    // ── 没投出去：要么从没起过线程（`None`），要么接收端已随线程析构 ──────────
    // ✗ 重试只做一次：不轮询、不退避等待、不引入第二条唤醒原语——本函数会在 UI 线程与
    //   异步上下文上被调用，任何等待都可能把「worker 卡死」放大成「整个界面假死」。
    crate::process::append_log("[music] 命令通道不可用 ⇒ 复活后台线程后补投一次");
    spawn_worker(revive);
    // ⚠ 单飞 CAS 失败到 `*CMD_TX = Some(tx)` 之间有数条指令的窗口：并发复活者已认领代际
    //   却还没换装通道，这里读到的仍是旧 `Sender` ⇒ 补投照样失败。
    //   ✗ 不加自旋、不做二次重试（为一个数指令宽的窗口轮询不值，代价是丢一次按键），
    //   只落标准级日志说明实况，真机排查据此能区分「线程没起」与「抢在窗口里撞上」。
    // ✓ 补投腿同样只许取**语句级**守卫：edition 2021 里 `match` 扫面式的守卫临时量活到整条
    //   `match` 结束，把 `lock_unpoisoned(&CMD_TX)` 写进扫面位就等于把 `send` 与两行日志全搬进
    //   `CMD_TX` 临界区。
    //   依据：`send` 取通道内部队列锁、日志降级腿（`process.rs` 的 `write_line_sync`）做文件 IO，
    //   两条边都不在锁序白名单里（AGENTS 纪律 1 / 2）；本函数可在主线程上被调。
    //   位置：与上面第一腿同一判据，两处各取各的守卫（合并成一枚会让 `spawn_worker` 自锁）。
    let retry = lock_unpoisoned(&CMD_TX).as_ref().cloned();
    match retry {
        Some(tx) if tx.send(cmd).is_ok() => {}
        Some(_) => crate::process::append_log("[music] 补投仍失败（本代刚被别处抢先复活）"),
        None => crate::process::append_log("[music] 补投仍失败（复活后通道仍未装上）"),
    }
}

pub fn cmd_previous() {
    send_cmd(Cmd::Prev);
}
pub fn cmd_play_pause() {
    send_cmd(Cmd::PlayPause);
}

pub fn cmd_next() {
    send_cmd(Cmd::Next);
}

/// 在后台线程上执行一条命令。
///
/// ✗ `TryXxxAsync()` 也要 `join()`（同 `RequestAsync`）⇒ 只能在这条后台线程上跑。
fn run_cmd(mgr: &GlobalSystemMediaTransportControlsSessionManager, cmd: Cmd) {
    if cmd == Cmd::Refresh {
        return; // 纯唤醒：worker 循环接着就会重取快照
    }
    let Ok(view) = mgr.GetSessions() else { return };
    let n = view.Size().unwrap_or(0);
    let cur = lock_unpoisoned(&SNAPSHOT).current as u32;
    if n == 0 || cur >= n {
        return;
    }
    let Ok(session) = view.GetAt(cur) else { return };
    // ✓ 记下命令发出前的播放状态：播放/暂停用它与翻转后的值比对（见 await_playback_flip）
    let pre_playing = lock_unpoisoned(&SNAPSHOT)
        .current_session()
        .map(|c| c.playing);
    let (label, res) = match cmd {
        // 纯唤醒：直接返回，不碰 SMTC 控制接口
        Cmd::Refresh => return,
        Cmd::Prev => ("上一首", session.TrySkipPreviousAsync()),
        Cmd::PlayPause => ("播放/暂停", session.TryTogglePlayPauseAsync()),
        Cmd::Next => ("下一首", session.TrySkipNextAsync()),
    };
    match res {
        Ok(op) => match op.join() {
            Ok(ok) => {
                if crate::config::verbose_log_enabled() {
                    crate::process::append_verbose_log(&format!("[music] {label} -> {ok}"));
                }
                // ✓ 只在系统**受理**了切换时才等翻转；被拒（Ok(false)）不阻塞 worker
                if cmd == Cmd::PlayPause && ok {
                    await_playback_flip(mgr, pre_playing);
                }
            }
            Err(e) => crate::process::append_log(&format!("[music] {label} 失败: {e}")),
        },
        Err(e) => crate::process::append_log(&format!("[music] {label} 调用失败: {e}")),
    }
}

/// ✓ 播放/暂停后**等状态真的翻转**再返回（poll-for-effect）。
///
/// ✗ 为什么必须等：SMTC 的 `TryTogglePlayPauseAsync()` 是「**投递即返回**」——
///   本机实测 `join()` 在 **0.4ms** 就完成，而应用真正把 `PlaybackStatus` 翻过来
///   要到 **~40ms**。若不等，worker 循环紧接着的那次 `refresh_snapshot`（+10ms）
///   读到的还是**旧值**，图标就得等 **1.5s 兜底轮询**才变，用户可见的切换延迟根因即此
///   。⇒ 延迟不是我们的管线慢（整条管线 12ms），是**取数时机早于翻转**。
///
/// ✗ **不能指望 `PlaybackInfoChanged` 事件兜住**：实测这次翻转**不再触发**该事件
///   （它只对命令投递触发过一次，且那时状态还没变）⇒ 事件路径在此场景不可靠，
///   只能主动轮询确认。⚠ 这是**本机**实测结论，别当通用规律。
///
/// ✓ 做法：每 `PLAYPAUSE_POLL_MS` 读一次**当前会话**的 `PlaybackStatus`（单字段，
///   实测 ~0.5ms），与命令发出前的值不同即返回。✓ 上限 `PLAYPAUSE_POLL_MAX` 次
///   —— 应用拒不翻转（如被系统拒绝）也不许把 worker 阻死，超时后交还
///   1.5s 兜底轮询。**预算必须 < 1.5s**（见 `playpause_poll_budget` 的判据）。
///
/// ⚠ `thread::sleep` 在这条**真后台线程**上合法（AGENTS「异步上下文禁止 sleep」
///   指的是 async 上下文；此处不是）。
#[cfg(target_os = "windows")]
fn await_playback_flip(mgr: &GlobalSystemMediaTransportControlsSessionManager, pre: Option<bool>) {
    use windows::Media::Control::GlobalSystemMediaTransportControlsSessionPlaybackStatus;
    let deadline = std::time::Instant::now() + playpause_poll_budget();
    while std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(PLAYPAUSE_POLL_MS));
        let now = mgr.GetSessions().ok().and_then(|view| {
            let cur = lock_unpoisoned(&SNAPSHOT).current as u32;
            view.GetAt(cur).ok().and_then(|ss| {
                ss.GetPlaybackInfo().ok().and_then(|info| {
                    info.PlaybackStatus().ok().map(|st| {
                        matches!(
                            st,
                            GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing
                        )
                    })
                })
            })
        });
        if now.is_some() && now != pre {
            return;
        }
    }
}

/// 轮询预算上限：\wait_playback_flip\ 的实际等待窗口（生产用，测试钉它）。
#[cfg(target_os = "windows")]
fn playpause_poll_budget() -> Duration {
    Duration::from_millis(PLAYPAUSE_POLL_MS * PLAYPAUSE_POLL_MAX as u64)
}

const PLAYPAUSE_POLL_MS: u64 = 30;
const PLAYPAUSE_POLL_MAX: u32 = 16;

/// manager 层两枚事件订阅的**退订守卫**：持有管理器句柄与两枚令牌，随线程退出析构即退订。
///
/// ✓ 两枚令牌各自存 `Option`，退订腿只对 `Some` 动手。
/// ✗ 不得用 `.ok()?` 一类写法把已订成功的那枚连人一起扔掉——「失败路径不得留下成功状态」
///    在这里的具体形状就是「第二枚失败时第一枚仍须可退」。
/// 依据：WinRT 事件在退订之前一直挂着 ⇒ 不退订 = worker 线程死后回调仍能 `request_refresh()`
///    → `send_cmd` → 复活线程，两个开关都关掉后无需任何用户动作就能把 SMTC 线程拉回来，
///    且每复活一代再叠两枚注册。`Subscription` 头注的「不退订 = 泄漏」在 manager 层同样成立。
/// 位置：令牌只由 [`subscribe_manager`] 记账、只在本结构的 `drop` 消费，✗ 不得在别处另写退订腿。
struct ManagerSubscription {
    /// 事件挂在它上面，退订必须经它 ⇒ 必须持一份强引用（RCW 的 clone 只是一次 AddRef）。
    mgr: GlobalSystemMediaTransportControlsSessionManager,
    sessions: Option<i64>,
    current: Option<i64>,
}

impl Drop for ManagerSubscription {
    fn drop(&mut self) {
        // ✓ 两枚腿各自独立取自己那枚令牌：一枚订阅失败时另一枚照样要退（共用一条守卫即违反本条）。
        // ✓ 退订失败只落详细级：这里是线程出口，既无处通知用户也不影响后续（回调与管理器随
        //   进程释放）⇒ 属「不可上报」一类，落标准级会把每次正常退出都刷成噪音。
        if let Some(token) = self.sessions {
            if let Err(e) = self.mgr.RemoveSessionsChanged(token) {
                crate::process::append_verbose_log(&format!(
                    "[music] 退订 SessionsChanged 失败: {e}"
                ));
            }
        }
        if let Some(token) = self.current {
            if let Err(e) = self.mgr.RemoveCurrentSessionChanged(token) {
                crate::process::append_verbose_log(&format!(
                    "[music] 退订 CurrentSessionChanged 失败: {e}"
                ));
            }
        }
    }
}

/// 订阅 manager 层的两个事件（**只做一次**，与具体会话无关），并交回随线程退出退订的守卫。
///
/// ✗ 闭包不能捕获 `mgr` 的引用（要 `'static`）⇒ 这里不捕获任何东西，
///    只发唤醒信号；真正的重取在 worker 循环里做。
/// ✓ 两枚结果各自 `match` 记账、整体交回守卫——令牌的去留只由 [`ManagerSubscription`] 一处定口径。
fn subscribe_manager(
    mgr: &GlobalSystemMediaTransportControlsSessionManager,
) -> ManagerSubscription {
    use windows::Foundation::TypedEventHandler;
    use windows::Media::Control::{CurrentSessionChangedEventArgs, SessionsChangedEventArgs};

    let sessions = match mgr.SessionsChanged(&TypedEventHandler::<
        GlobalSystemMediaTransportControlsSessionManager,
        SessionsChangedEventArgs,
    >::new(|_, _| {
        SESSION_EPOCH.fetch_add(1, Ordering::AcqRel);
        request_refresh();
        Ok(())
    })) {
        Ok(token) => {
            crate::process::append_verbose_log("[music] 已订阅 SessionsChanged");
            Some(token)
        }
        Err(e) => {
            crate::process::append_log(&format!("[music] 订阅 SessionsChanged 失败: {e}"));
            None
        }
    };

    let current = match mgr.CurrentSessionChanged(&TypedEventHandler::<
        GlobalSystemMediaTransportControlsSessionManager,
        CurrentSessionChangedEventArgs,
    >::new(|_, _| {
        SESSION_EPOCH.fetch_add(1, Ordering::AcqRel);
        request_refresh();
        Ok(())
    })) {
        Ok(token) => {
            crate::process::append_verbose_log("[music] 已订阅 CurrentSessionChanged");
            Some(token)
        }
        Err(e) => {
            crate::process::append_log(&format!("[music] 订阅 CurrentSessionChanged 失败: {e}"));
            None
        }
    };

    ManagerSubscription {
        mgr: mgr.clone(),
        sessions,
        current,
    }
}
