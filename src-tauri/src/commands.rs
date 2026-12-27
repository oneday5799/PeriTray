use crate::config::{self, Config};
use crate::device;
use crate::process;
use crate::standard_log;
use crate::verbose_log;
use crate::wmi_query::query_devices;
use std::sync::OnceLock;
use tauri::{Emitter, Manager};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, ShortcutState};

#[tauri::command]
pub fn set_shortcut_recording(recording: bool) {
    crate::state::SHORTCUT_RECORDING.store(recording, std::sync::atomic::Ordering::Relaxed);
    standard_log!("[hotkey] shortcut recording = {}", recording);
}

/// 在 tokio blocking 线程中执行阻塞操作
///
/// ── 命令的线程模型（勿破坏）────────────────────────────────────────
/// `#[tauri::command]`（**不带** `(async)`）的**同步**命令，其函数体在**主线程**上
/// 执行——前端 `invoke` 进来后由 IPC 处理路径直接调用。因此命令体内任何
/// 阻塞调用都会**直接冻结 UI**：COM（`IPolicyConfig`、WMI）、`ShellExecuteW`、
/// 文件 I/O、`sync_all()` 均属此列。
///
/// 故凡命令体含上述调用者，一律写成 `#[tauri::command(async)] pub async fn …`
/// 并把阻塞部分交给本函数（`spawn_blocking`），使其落在 tokio 阻塞线程池上。
///
/// **注意两处副作用**（已在各命令处注明）：
/// ① 异步命令的后续语句（含 `app.emit`）运行在**异步运行时线程**而非主线程。
///    事件监听回调是在 `emit` 的**调用线程**上同步执行的（见
///    `tauri-2.11.5/src/event/listener.rs:204`），故监听器内的菜单/托盘 API
///    会变成「子线程 → `run_on_main_thread + recv` → 主线程」的跨线程等待。
///    这在无锁前提下是安全的，且 `toggle_device_tray` 等命令早已是这个形态；
/// ② 同一命令的两次并发 `invoke` 不再保证按调用顺序完成（各自占一个阻塞线程）。
///    对「设置类」命令这是可接受的（前端有乐观 UI 与刷新兜底），但**不要**
///    把需要严格定序的读改写序列拆进异步命令。
async fn run_blocking<F, T>(f: F) -> Result<T, String>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| e.to_string())
}

/// 切换 Vec 中某个元素的存在/不存在
fn toggle_vec_item(vec: &mut Vec<String>, item: &str) {
    if let Some(pos) = vec.iter().position(|v| v == item) {
        vec.remove(pos);
    } else {
        vec.push(item.to_string());
    }
}

#[tauri::command(async)]
pub async fn get_devices() -> Result<Vec<device::Device>, String> {
    let devices = run_blocking(|| query_devices(false)).await??;
    Ok(devices)
}

/// 设备信息页手动刷新入口：强制现查 2.4G 接收器电量（绕过 TTL 缓存），
/// 其余流程与 get_devices 一致；鼠标休眠时现查耗时可达数秒
#[tauri::command(async)]
pub async fn get_devices_fresh() -> Result<Vec<device::Device>, String> {
    let devices = run_blocking(|| query_devices(true)).await??;
    Ok(devices)
}

/// 返回设备缓存（tray watcher 每轮更新），供设置页等场景避免重复 WMI 查询。
/// 缓存为空时返回空 vec，调用方应 fallback 到 get_devices。
#[tauri::command]
pub fn get_cached_devices() -> Vec<device::Device> {
    crate::state::devices_cache_snapshot().0
}

/// 任务栏设备侧的取数决策：**优先用缓存，缓存为空则现查一次**。
///
/// 为什么单独抽出来、并把 IO 做成参数：命令体是 `async` + `spawn_blocking`，单测里
/// 不便驱动；而「空 ⇒ 必须回落 / 非空 ⇒ 不得重跑 WMI」正是本命令最要紧的一条判据
/// （漏了会**静默**丢掉全部电量），必须能被单测直接钉住。
fn devices_for_taskbar_with<F>(
    cached: Vec<device::Device>,
    age_ms: Option<u64>,
    max_age_ms: Option<u64>,
    query: F,
) -> Result<Vec<device::Device>, String>
where
    F: FnOnce() -> Result<Vec<device::Device>, String>,
{
    // 三条判据，任一不成立即现查：
    //  ① 缓存为空（`age_ms` 为 `None` 恰好覆盖「空」与「从未写过」两种）
    //  ② `max_age_ms == None` ⇒ 调用方要求**强制**现查（设置页等用户触发路径）
    //  ③ 缓存年龄超过上限 ⇒ 陈旧
    let hit = match (max_age_ms, age_ms) {
        (Some(max), Some(age)) => !cached.is_empty() && age <= max,
        _ => false,
    };
    if hit {
        Ok(cached)
    } else {
        query()
    }
}

/// 从全局缓存取任务栏设备侧数据，缓存为空时**自愈现查**。
///
/// 缓存为空有**确定**成因、不是偶发：`tray::start_device_watcher` 的后台循环里有
/// `if !has_tray && !has_battery_notify { continue; }`，而 `Config::default()` 中
/// `tray_devices` 为空、`low_battery_notify` 为 `false` ⇒ **默认配置下缓存恒空**。
/// 故「缓存为空就回落」**不能留给调用方**：前端漏写这一句既不报错也不告警，
/// 只会让任务栏的电量整片变空（且「有电量无音频端点」的鼠标/键盘/手柄整条不出现）。
fn devices_for_taskbar() -> Result<Vec<device::Device>, String> {
    // ✗ 用户触发的路径（设置页、选择器）**强制现查**：那是「用户刚点了刷新」，
    //   拿一份可能已经 10 秒前的数据去回话是错的。
    devices_for_taskbar_within(None)
}

/// 取任务栏设备侧数据。`max_age_ms`：
/// `None` = 强制现查；`Some(ms)` = 缓存年龄不超过 `ms` 就直接用（**不跑 WMI**）。
pub(crate) fn devices_for_taskbar_within(
    max_age_ms: Option<u64>,
) -> Result<Vec<device::Device>, String> {
    let (cached, age) = crate::state::devices_cache_snapshot();
    let out = devices_for_taskbar_with(cached, age, max_age_ms, || query_devices(false));
    if let Ok(devices) = &out {
        // ✓ **谁现查谁写回** —— 这条写回是共享缓存唯一的加热入口。
        //   ✗ 只靠 `tray::refresh_devices_cache` 不够：默认配置下它的整个循环体被
        //   `if !has_tray && !has_battery_notify { continue; }` 跳过 ⇒ **共享缓存**恒空
        //   ⇒「缓存优先」不生效，每轮都白付一次 517~684ms 的 `query_devices`。
        //
        // ✗ **别把这句读成「电量每次都现查」—— 那是个已证伪的说法。**
        //   `query_devices()` 是四步，**电量值早就在复用后台缓存**：
        //   ① `Win32_PnPEntity` 设备清单（**无缓存**，贵的就是这一步）
        //     ② 蓝牙设备+电量（**有缓存**：`bluetooth::BT_BATTERY` + 单飞守卫）
        //     ③ `Win32_Battery`（**无缓存**）
        //     ④ 2.4G 接收器电量（**有缓存**：`wireless_24g::CACHE`）
        //   ⇒ 死的不是电量，是**设备清单**。详见 Wiki 15 §10.11。
        //   ⚠ 无条件写（含「强制现查」路径）：`store_devices_cache` 每次都会盖时间戳，
        //   这正是 TTL 判据要的量（「距上次问过 WMI 多久」）。
        if max_age_ms.is_none() {
            standard_log!(
                "[cmd] devices_for_taskbar: 强制现查并回写缓存（{} 台）",
                devices.len()
            );
        }
        crate::state::store_devices_cache(devices.clone());
    }
    out
}

/// 把转发会话音量绑进任务栏条目（`sessions = None` = 枚举失败）。
///
/// ✗ **降级语义**：会话枚举失败只意味着手机条目这一轮没有音量，
///   不得当作整条取数失败——那会把电量与其它端点一起丢掉（比旧数据更糟）。
/// 绑定规则全部在 `device_identity::bind_relay_sessions`（唯一实现点），此处只接
/// 降级与链路闸门取数（Sink 状态机 LinkReady = 捕获端点激活，纯内存读）。
fn bind_relay_volume_with(
    grouped: &mut [crate::device_identity::PhysicalDevice],
    sessions: Option<Vec<crate::audio::AudioSession>>,
) {
    let Some(sessions) = sessions else {
        standard_log!("[cmd] 转发会话枚举失败，本轮手机条目无音量（降级，不影响其它数据）");
        return;
    };
    let link_up = crate::a2dp_sink::get_status().state == crate::a2dp_sink::A2dpState::LinkReady;
    crate::device_identity::bind_relay_sessions(grouped, &sessions, link_up);
}

/// 任务栏信息窗的数据源：把「电量」与「音量」按**物理设备身份**聚合到同一台设备上。
///
/// 设备列表优先取 tray watcher 维护的缓存（避免每轮重跑 WMI）；**缓存为空时本命令
/// 自己回落现查一次**（见 `devices_for_taskbar`），不依赖调用方记得回落。
/// 音频端点必须现查 —— 音量是实时值；钉住的手机条目在场时还要现查一次
/// **A2DP SNK 转发会话**（其音量显示与滚轮的数据源，见 `bind_relay_sessions`）。
/// 身份键优先级见 `device_identity`：ContainerId → PnP 实例路径 → 名称。
#[tauri::command(async)]
pub async fn get_taskbar_devices() -> Result<Vec<crate::device_identity::PhysicalDevice>, String> {
    let devices = run_blocking(devices_for_taskbar).await??;
    let audio = run_blocking(crate::audio::enumerate_output_devices)
        .await?
        .map_err(|e| e.to_string())?;
    let pinned = config::with_config(|c| c.pinned_taskbar_devices.clone());
    let mut grouped = crate::device_identity::group_taskbar_devices(&devices, &audio, &pinned);
    // 「修改信息」的用户覆盖（连接方式 / 设备类型图标）优先于自动探测；
    // ✗ 同步路径 taskbar_devices_snapshot_within 里有逐句对应的同款调用，勿只改这里
    config::with_config(|c| {
        crate::device_identity::apply_user_overrides(&mut grouped, &c.device_types, &c.conn_kinds)
    });
    // 钉住的手机条目在场才枚举转发会话（守卫免得白付一次会话枚举）；
    // `enumerate_audio_sessions` 的 device_id 参数当前仅进日志（内部枚举全部输出设备），
    // 传空串即可。
    if grouped
        .iter()
        .any(|d| d.pinned && d.audio_kind == crate::device_identity::AudioKind::Phone)
    {
        let sessions = run_blocking(|| crate::audio::enumerate_audio_sessions(""))
            .await
            .ok()
            .and_then(|r| r.ok());
        bind_relay_volume_with(&mut grouped, sessions);
    }
    Ok(grouped)
}

/// **同步**版的任务栏设备取数，供任务栏 widget 的后台线程调用。
///
/// ✗ 与 `get_taskbar_devices` 的**唯一区别**是「同步 + 不用 tokio」：
///   widget 的取数发生在 `spawn_blocking` 线程里，本就**不在 async 上下文**，
///   无法 `.await`;而 `run_blocking` 是为「在 async 命令里跑阻塞活」设计的
///   （内部用 `tokio::task::spawn_blocking` + 再入运行时）。绕过它直接调同步版本
///   既避免多一层线程切换，也避免「在阻塞线程里再进 tokio」的隐患。
///
/// ✓ **语义必须与 `get_taskbar_devices` 完全一致**（同一套过滤 + pin 补建 + 聚合），
///   否则 widget 与弹窗会显示不同的设备集合 —— 这正是「判据分叉」类缺陷。
///   因此这里**逐句照抄**其数据路径，只把 `run_blocking` 去掉。
///
/// ⚠ 返回 `Option`：任一环节失败（WMI / 音频枚举）都返回 `None`，让调用方
///   **保留旧快照** —— 一次取数失败不该把任务栏内容清空（那比显示旧数据更糟）。
/// 任务栏设备快照（`max_age_ms` 语义见下）。
///
/// `max_age_ms`：`None` = 强制现查；`Some(ms)` = 设备列表这一半可复用 TTL 内的缓存。
/// ⚠ **只作用于设备列表这一半**：音量走 `enumerate_output_devices`，
///   那一条**本来就是实时的**（实测 13~15ms），不受此参数影响。
pub(crate) fn taskbar_devices_snapshot_within(
    max_age_ms: Option<u64>,
) -> Option<Vec<crate::device_identity::PhysicalDevice>> {
    let devices = devices_for_taskbar_within(max_age_ms).ok()?;
    let audio = crate::audio::enumerate_output_devices().ok()?;
    let pinned = config::with_config(|c| c.pinned_taskbar_devices.clone());
    let mut grouped = crate::device_identity::group_taskbar_devices(&devices, &audio, &pinned);
    // 与 `get_taskbar_devices` 同款用户覆盖（两条取数路径不许分叉）
    config::with_config(|c| {
        crate::device_identity::apply_user_overrides(&mut grouped, &c.device_types, &c.conn_kinds)
    });
    // 与 `get_taskbar_devices` 同一句守卫 + 同一份绑定（两条取数路径不许分叉）
    if grouped
        .iter()
        .any(|d| d.pinned && d.audio_kind == crate::device_identity::AudioKind::Phone)
    {
        let sessions = crate::audio::enumerate_audio_sessions("").ok();
        bind_relay_volume_with(&mut grouped, sessions);
    }
    Some(grouped)
}

/// 任务栏信息窗「选择设备」列表的数据源：两页**可显示设备的并集**。
///
/// ── 与 `get_taskbar_devices` 的三点区别（**刻意不同，勿合并**）────────────────
///   1. **不过滤数据**：凡两页出现即保留，即使既无电量也无音量。选择器的职责是
///      「让用户选择固定哪台」，用数据可用性筛掉条目会让用户根本无法为「此刻读不到
///      数据的设备」做设置；
///   2. **不做 pin 补建**：`get_taskbar_devices` 会给「pinned 但本次没枚举到」的设备
///      造占位条目（那是它的显示语义）；选择器若也这么做，就会出现「两页都没有、
///      用户也无从取消」的幽灵条目，且**超出并集口径**（Spec §0.4 三）；
///   3. **音频取两侧**：并集 = 设备页 ∪ **输出端点** ∪ **输入端点**。输入端点只在
///      音量页的会话右键菜单里可见，但选择器要覆盖它们（验收判据 2）。
///      ✗ 音频侧**没有**设备侧那条过滤链（`audio.rs` 只按 `DEVICE_STATE_ACTIVE` +
///      方向取数）⇒ 取两页并集天然绕过设备侧全部过滤，这是**设计如此**，别去改
///      `query_devices_with` 试图「对齐」两页（会把设备页一起污染）。
///
/// 设备侧仍走 `devices_for_taskbar`（缓存优先 + 空则自愈现查），与显示侧同源，
/// 避免两处对「缓存该不该回落」各持一套规则。
#[tauri::command(async)]
pub async fn get_selectable_devices(
) -> Result<Vec<crate::device_identity::SelectableDevice>, String> {
    let devices = run_blocking(devices_for_taskbar).await??;
    // 输出与输入各自枚举：`enumerate_*` 内部直读 MMDevice，开销在 13–15ms 量级
    // （实测），远小于设备侧 WMI 的 600ms+，无需缓存。
    let outputs = run_blocking(crate::audio::enumerate_output_devices)
        .await?
        .map_err(|e| e.to_string())?;
    let inputs = run_blocking(crate::audio::enumerate_input_devices)
        .await?
        .map_err(|e| e.to_string())?;
    let (pinned, config_snapshot) =
        config::with_config(|c| (c.pinned_taskbar_devices.clone(), c.clone()));
    let merged = crate::device_identity::merge_by_identity(&devices, &outputs, &inputs);
    Ok(crate::device_identity::build_selectable_devices(
        &merged,
        &pinned,
        &config_snapshot,
    ))
}

#[tauri::command]
pub fn open_settings(app: tauri::AppHandle) {
    crate::windows::open_settings(&app);
}

#[tauri::command]
pub fn get_config() -> Config {
    config::with_config(|c| c.clone())
}

/// `get_locale_pack` 的返回载荷：语言码 + 该语言包解析后的 JSON。
#[derive(serde::Serialize)]
pub struct LocalePack {
    pub locale: String,
    pub strings: serde_json::Value,
}

/// 前端取当前语言包：语言码 + 包内容（前端据此判漂移）。
///
/// ✓ 同步命令允许：`raw_pack` 是编译期内嵌的静态串，本命令只做一次 `parsed_pack` 取表
///   （每语言至多一次 `from_str`），纯内存读（口径见本文件头部的命令线程模型注释）。
#[tauri::command]
pub fn get_locale_pack() -> LocalePack {
    let locale = crate::i18n::current();
    LocalePack {
        locale: locale.as_str().to_string(),
        strings: parsed_pack(locale).clone(),
    }
}

/// 整包解析缓存：每枚语言至多一次 `from_str`，槽位按语言分持。
/// ✓ 缓存键必须是 `Locale` 本身、不是调用次序：切语言后取到的必须是新语言的包
///   （`pack_cache_is_per_locale_not_call_ordered` 钉这一点）。
/// 依据：包原文是 `include_str!` 静态串、运行期不变 ⇒ OnceLock 一次填充恒等于原文；
///   解析点留在命令侧的口径见 `i18n::raw_pack` 头注释，✗ `lan_control` 侧不得另存第二份。
/// ⚠ 坏包形态与 `i18n::load` 同口径：先落一条日志再缓存 Null——现状本就是每次重解析
///   每次 Null，缓存把重复日志收敛成一条，失败面没有扩大。
fn parsed_pack(locale: crate::i18n::Locale) -> &'static serde_json::Value {
    static ZH: OnceLock<serde_json::Value> = OnceLock::new();
    static EN: OnceLock<serde_json::Value> = OnceLock::new();
    match locale {
        crate::i18n::Locale::ZhCn => ZH.get_or_init(|| parse_whole_pack(locale)),
        crate::i18n::Locale::EnUs => EN.get_or_init(|| parse_whole_pack(locale)),
    }
}

fn parse_whole_pack(locale: crate::i18n::Locale) -> serde_json::Value {
    match serde_json::from_str(crate::i18n::raw_pack(locale)) {
        Ok(v) => v,
        // ✗ 解析失败不得静默退 Null：包是编译期内嵌的，走到这里只剩「发布件损坏」
        //   一条路径，先落一条日志再退，否则前端整屏 key 而日志无痕。
        Err(e) => {
            standard_log!("[i18n] get_locale_pack 包解析失败，退回 Null：{}", e);
            serde_json::Value::Null
        }
    }
}

/// 当前任务栏所在边（`bottom` / `top` / `left` / `right`），供设置页把「靠左/靠右」
/// 文案改成「靠上/靠下」。
///
/// ✓ 同步命令允许：只做 `FindWindowW` + `GetWindowRect` + `GetSystemMetrics`，
///   无文件 I/O、无 COM、无等待（口径见 `taskbar_widget::current_edge`）。
/// ⚠ 查不到任务栏时由 `edge_of_rect` 的**显式分支**回落 `bottom`（零矩形会被判成
///   `top`，故不能借道零矩形）⇒ 文案保持「靠左/靠右」。
#[tauri::command]
pub fn get_taskbar_orientation() -> String {
    crate::taskbar_widget::current_edge_name().to_string()
}

/// 启动期配置解析失败的原因（含备份路径）；`None` = 本次启动读取正常。
/// 前端在页面加载后调用一次并提示用户——「设置突然全部恢复默认」必须被解释，
/// 否则会被当成静默丢数据。
#[tauri::command]
pub fn get_config_load_error() -> Option<String> {
    config::get_load_error()
}

/// 注册失败的设备快捷键。空 = 当前没有失败项。
///
/// 前端在页面加载时**主动拉取**：失败事件在启动同步时发出，那一刻页面还没加载、
/// 监听器尚未注册，事件必然落空。而「开机时快捷键被别的程序抢走」正是最常见也
/// 最隐蔽的失效场景，必须靠这条拉取通道覆盖。
#[tauri::command]
pub fn get_shortcut_register_failed() -> Vec<String> {
    crate::shortcut::get_register_failed()
}

/// 应用版本号（来自 tauri.conf.json 的真实包版本，供关于页动态显示，消除静态文案漂移）
#[tauri::command]
pub fn get_app_version(app: tauri::AppHandle) -> String {
    app.package_info().version.to_string()
}

/// 设置当前窗口的系统标题栏主题（仅影响系统窗口标题栏，不影响页面内容）
#[tauri::command]
pub fn set_window_theme(window: tauri::Window, theme: String) {
    let t = match theme.as_str() {
        "dark" => Some(tauri::Theme::Dark),
        "light" => Some(tauri::Theme::Light),
        _ => None,
    };
    let _ = window.set_theme(t);
}

/// 覆盖式更新配置——设置页 `saveConfig()` 的**唯一**入口。
///
/// `base` = 前端**上次从后端收到的配置快照**。后端据此算出「用户真正改了哪些字段」
/// 并只套用这些字段（见 `config::merge_config`），从而不会把弹窗侧并发的
/// 改名 / 隐藏 / 分组等改动整份抹掉。
///
/// `base` 为 `None` 时退回整体覆盖并打**告警**日志——该分支只为兼容，
/// 正常前端一定会带上 `base`；日志里出现这条告警即说明有调用点漏传。
#[tauri::command]
pub fn update_config(app: tauri::AppHandle, base: Option<Config>, mut new_config: Config) {
    let cycle_was_enabled = config::with_config(|c| c.enable_device_shortcut_cycle);
    if cycle_was_enabled && !new_config.enable_device_shortcut_cycle {
        // 关闭共享开关：清除被多个设备共用的快捷键
        clear_shared_device_shortcuts(&mut new_config);
        // 返回值（注册失败的键）已由 sync_device_shortcuts 自行上报（记录 + 广播）
        let _ = crate::shortcut::sync_device_shortcuts(&app);
    }
    // 保留时长是否变化，必须比较**套用前后**的真值：套用是「按差异合并」，
    // 前端没改 log_retention 时它压根不会被写，拿 patch 的值比较会误判。
    let retention_before = config::with_config(|c| c.log_retention);
    let lang_before = config::with_config(|c| c.language.clone());
    let applied = config::with_config_mut(|c| match base.as_ref() {
        Some(base) => {
            // 局域网三字段的唯一写入口是 `set_lan_control_options`，先把 patch 回填成
            // 后端真值再算差异 ⇒ 页面快照里的 LAN 值永不进落盘集（判据见 `guard_lan_fields`）。
            guard_lan_fields(&mut new_config, c);
            // 投播六字段同口径回填（判据见 `guard_dlna_fields`）。
            guard_dlna_fields(&mut new_config, c);
            Some(config::merge_config(c, base, &new_config))
        }
        None => {
            // 整体覆盖分支同样回填：兼容腿也不得把服务关掉或留活。
            guard_lan_fields(&mut new_config, c);
            guard_dlna_fields(&mut new_config, c);
            *c = new_config.clone();
            None
        }
    });
    match applied {
        Some(n) => standard_log!("[config] update_config: 套用 {} 个字段变更", n),
        None => standard_log!(
            "[config] update_config 未带 base 快照，已退回整体覆盖（可能丢失并发改动）"
        ),
    }
    let retention_changed = config::with_config(|c| c.log_retention) != retention_before;
    // 传递完整 config 快照，前端无需再调用 get_config
    let config_snapshot = config::with_config(|c| c.clone());
    // 语言换了就在本命令内把生效链走完（无需重启）：置后端当前语言 → 就地改托盘菜单
    // 文案与 tooltip → 让任务栏重绘 → 广播 locale-changed 让两个页面重渲染。
    // ✓ `i18n::set` 必须排在下面 `config-changed` 广播**之前**：该广播的托盘监听会在
    //   子线程整棵重建菜单，语言置晚了那一轮拿到的还是旧文案。
    // ✓ 本命令是同步命令，这里只做纯内存赋值与 `set_text`
    // ✗ 不得现查设备（WMI 单轮实测 517~684ms，见 `state.rs::DEVICES_CACHE`；架构纪律 6）。
    if config_snapshot.language != lang_before {
        // ✗ 回落不得直调无缓存的 `resolve_system`：带 `OnceLock` 的同源入口是
        //   `i18n::system_default()`（口径唯一落点在该函数 doc，AGENTS 界面文案纪律）。
        let next = crate::i18n::Locale::parse(&config_snapshot.language)
            .unwrap_or_else(crate::i18n::system_default);
        crate::i18n::set(next);
        // 已开的设置窗体题名跟着换（新建窗走 windows.rs 的同一枚键）：`set_title` 只影响
        // 题名呈现，失败无状态后果 ⇒ 静默；窗体不存在（未开设置页）直接跳过。
        if let Some(win) = app.get_webview_window("settings") {
            let _ = win.set_title(&crate::i18n::t("settings.title"));
        }
        // popup 窗体同口径（新建点的键见 popup.rs builder 注释）：`set_title` 失败同为
        // 无状态后果 ⇒ 静默；窗体未开直接跳过。
        if let Some(win) = app.get_webview_window("popup") {
            let _ = win.set_title(&crate::i18n::t("popup.title"));
        }
        crate::tray::rebuild_menu_texts(&app);
        crate::tray::update_tooltip();
        // 任务栏必须显式通知：换语言只改绘制期现取的文案，数据/槽位/FORCE 三判据全假，
        // 裸 `refresh_async` 会被判「无需重绘」。统一入口见 `notify_render_params_changed`。
        crate::taskbar_widget::notify_render_params_changed();
        let _ = app.emit("locale-changed", next.as_str());
    }
    let _ = app.emit("config-changed", config_snapshot);
    if retention_changed {
        process::clean_old_logs();
    }
}

/// 把 Config 的局域网三字段回填成后端当前真值（`update_config` 两条分支共用）。
/// ✓ 三字段的唯一写入口是 `set_lan_control_options`，且落盘只在 actor 成功绑/成功关门后
///   经 `AppSink::commit_intent` 发生（唯一写入点在 `lan_control::runtime`，本函数只回填
///   ✗ 不开第二处写入口）。
/// 依据：不回填则设置页每次保存都把「页面加载时」的三字段写回——加载后服务从别处
///   （远端页面或开机恢复）被开启，这次保存会静默把它关掉；反向同理。
fn guard_lan_fields(merged: &mut Config, current: &Config) {
    merged.lan_control_enabled = current.lan_control_enabled;
    merged.lan_control_port = current.lan_control_port;
    merged.lan_control_interface = current.lan_control_interface.clone();
}

/// 把 Config 的投播六字段回填成后端当前真值（`update_config` 两条分支共用）。
/// ✓ 六字段的唯一写入口是 `set_dlna_options`，且落盘只在 actor 成功起线 / 成功停服后
///   经 `AppSink::commit_intent`、`AppSink::persist_options` 发生（唯一写入点在
///   `dlna::runtime`，本函数只回填 ✗ 不开第二处写入口）。
/// 依据：不回填则设置页每次保存都把「页面加载时」的六字段写回——加载后服务从别处被开启
///   会静默关掉；而 `dlna_uuid` 被旧快照覆盖一次等于换了一台设备的 UDN，每台控制点的
///   设备列表里多留一条幽灵条目（该字段 ✗ 不参与任何写入口，只回填）。
fn guard_dlna_fields(merged: &mut Config, current: &Config) {
    merged.dlna_enabled = current.dlna_enabled;
    merged.dlna_port = current.dlna_port;
    merged.dlna_interface = current.dlna_interface.clone();
    merged.dlna_name = current.dlna_name.clone();
    merged.dlna_mpv_path = current.dlna_mpv_path.clone();
    merged.dlna_uuid = current.dlna_uuid.clone();
}

/// 清除被多个设备共用的快捷键（保留各设备的名称，仅清空 shortcut）
fn clear_shared_device_shortcuts(c: &mut Config) {
    use std::collections::HashMap;
    let mut key_count: HashMap<String, usize> = HashMap::new();
    for d in c.device_shortcuts.values() {
        if let Some(ref k) = d.shortcut {
            *key_count.entry(k.clone()).or_insert(0) += 1;
        }
    }
    let mut cleared = false;
    for d in c.device_shortcuts.values_mut() {
        if let Some(ref k) = d.shortcut {
            if key_count.get(k).copied().unwrap_or(0) > 1 {
                d.shortcut = None;
                cleared = true;
            }
        }
    }
    if cleared {
        process::append_log("[config] shared device shortcuts cleared (cycle toggle disabled)");
    }
}

#[tauri::command]
pub fn toggle_device_hidden(app: tauri::AppHandle, name: String) {
    standard_log!("[cmd] toggle_device_hidden: {}", name);
    config::with_config_mut(|c| toggle_vec_item(&mut c.hidden_devices, &name));
    let config_snapshot = config::with_config(|c| c.clone());
    let _ = app.emit("config-changed", config_snapshot);
}

#[tauri::command]
pub fn toggle_audio_device_hidden(app: tauri::AppHandle, name: String) {
    standard_log!("[cmd] toggle_audio_device_hidden: {}", name);
    config::with_config_mut(|c| toggle_vec_item(&mut c.hidden_audio_devices, &name));
    let config_snapshot = config::with_config(|c| c.clone());
    let _ = app.emit("config-changed", config_snapshot);
    let _ = app.emit("audio-devices-changed", ());
}

#[tauri::command(async)]
pub async fn open_bt_settings() -> Result<(), String> {
    run_blocking(|| process::shell_open("ms-settings:bluetooth", None)).await?
}

/// 打开 Windows 防火墙设置页（DLNA/局域网控制的放行引导入口）。
/// ✓ 主路径 `windowsdefender://firewall`（安全中心 App，本机实测可直达）：
///   `ms-settings:` 公开页列表没有防火墙页，无效 URI 只会回落设置主页（真机实测）；
///   `firewall.cpl`（含 Control_RunDLL 形态）在本机实测无窗——新版构建上它是静默空转的旧壳。
/// ✓ `.cpl` 仍留作回退：第三方 App 接管安全中心或旧构建上协议失败时兜一层。
/// ✓ 两条出口都走本命令直调 `shell_open`，✗ 不得并进 `open_url` 白名单（那条协议面
///   是给前端自由传 URL 的，安全边界不同）。
#[tauri::command(async)]
pub async fn open_firewall_settings() -> Result<(), String> {
    run_blocking(
        || match process::shell_open("windowsdefender://firewall", None) {
            Ok(()) => Ok(()),
            Err(first) => process::shell_open(
                "rundll32.exe",
                Some("shell32.dll,Control_RunDLL firewall.cpl"),
            )
            .map_err(|_| first),
        },
    )
    .await?
}

/// `open_url` 允许的目标协议白名单。
/// 覆盖前端全部实际调用面：GitHub / Release 页（https）、空间音效回退（ms-settings:）。
const OPEN_URL_ALLOWED: &[&str] = &["https://", "http://", "ms-windows-store://", "ms-settings:"];

/// 判定一个 URL 是否允许交给系统打开（纯函数，便于单测覆盖拒绝分支）。
fn is_allowed_open_url(url: &str) -> bool {
    OPEN_URL_ALLOWED.iter().any(|p| url.starts_with(p))
}

/// 打开外部链接。
/// **必须白名单**：`ShellExecuteW` 会执行任意已注册协议，不加限制时前端一旦被注入
/// （XSS / 恶意扩展）即可借 `open_url` 用 `file:`、自定义协议等做本地落地，
/// 而本命令是前端唯一能触达「系统执行」的入口。
///
/// 白名单判定是纯字符串比较，留在主线程完成（校验失败无需付线程切换成本）；
/// 只有 `ShellExecuteW` 本体交给阻塞线程。
#[tauri::command(async)]
pub async fn open_url(url: String) -> Result<(), String> {
    if !is_allowed_open_url(&url) {
        standard_log!("[cmd] open_url 拒绝非白名单协议: {}", url);
        return Err(crate::i18n::tf(
            "error.command.url-blocked",
            &[("detail", &url)],
        ));
    }
    run_blocking(move || process::shell_open(&url, None)).await?
}

/// 「修改信息」命令：一次提交设备命名 + 设备类型 + 连接方式三项覆盖。
///
/// - 命名走**归并写入 / 归并删除**（逻辑在 `config::apply_device_rename`，
///   抽成纯函数是为了能被单测钉住 —— 它的失效方式是**静默**的）；
/// - 类型/连接走**身份键单键写**（`apply_device_type` / `apply_conn_kind`，
///   空值 = 清除该键恢复自动探测）。
/// ✓ 三个键的稳定性来源不同：命名表是**名字形态**（随显示名漂移，所以要归并），
///   覆盖两表是**身份键**（跨改名稳定，无需归并）。
/// ✓ 改名会漂的是 `device_names` 的键，覆盖两表不受影响 —— 同一提交里
///   先改名后写覆盖，键口径互不干扰。
#[tauri::command]
pub fn set_device_info(
    app: tauri::AppHandle,
    original: String,
    device_key: String,
    new_name: String,
    device_type: String,
    conn_kind: String,
) {
    standard_log!(
        "[cmd] set_device_info: key='{}' name='{}'->'{}' type='{}' conn='{}'",
        device_key,
        original,
        new_name,
        device_type,
        conn_kind
    );
    config::with_config_mut(|c| {
        // ✓ 三枚返回值只表示「覆盖表这次有没有变」，丢弃它属 AGENTS 三类语义里的「不可上报」。
        // ✗ 不得归成「无状态后果」：覆盖没生效**是**有状态后果（弹窗重读后显示未覆盖的样子），
        //   只是命令层没有可返回的错误，丢弃 bool 并不是造成它的原因。
        // 依据：真正的丢失发生在更早的早退——`config::apply_kind_entry` 开头
        //   `key.is_empty() || !is_known_kind(..)` 即返回（拿不到身份键的设备无处可写），
        //   该分支返回的是 `table.remove(key).is_some()`——报的是「清没清掉脏值」，
        //   与「覆盖生没生效」不是同一件事，所以调用点拿到什么都不改变可观察行为；落盘侧
        //   `with_config_mut` 在**配置锁内**就调 `finalize_before_persist` 生成快照
        //   （`toml::to_string_pretty(..).ok()`），出锁后才 `enqueue_persist`，
        //   两条路都不读那三枚 bool（入队还只在序列化成功时发生）。
        // 位置：bool 的唯一消费者是 `config.rs` 里钉幂等性的那几个单测；
        //   身份键缺口在 `wmi_query.rs` 电池行的 `device_key: None`（另案修）。
        config::apply_device_rename(c, &original, &new_name);
        config::apply_device_type(c, &device_key, &device_type);
        config::apply_conn_kind(c, &device_key, &conn_kind);
    });
    let config_snapshot = config::with_config(|c| c.clone());
    // audio-devices-changed：类型/连接覆盖改变任务栏 widget 的图标与连接标注，
    // widget 拉快照要靠这个事件驱动（config-changed 只喂前端派生量）
    let _ = app.emit("config-changed", config_snapshot);
    let _ = app.emit("audio-devices-changed", ());
}

#[tauri::command]
pub fn change_device_group(app: tauri::AppHandle, name: String, group: String) {
    standard_log!("[cmd] change_device_group: {} -> {}", name, group);
    config::with_config_mut(|c| {
        if group.is_empty() {
            c.device_groups.remove(&name);
        } else {
            c.device_groups.insert(name, group);
        }
    });
    let config_snapshot = config::with_config(|c| c.clone());
    let _ = app.emit("config-changed", config_snapshot);
}

#[tauri::command]
pub fn toggle_group_hidden(app: tauri::AppHandle, group: String) {
    standard_log!("[cmd] toggle_group_hidden: {}", group);
    config::with_config_mut(|c| toggle_vec_item(&mut c.hidden_groups, &group));
    let config_snapshot = config::with_config(|c| c.clone());
    let _ = app.emit("config-changed", config_snapshot);
}

#[tauri::command(async)]
pub async fn disconnect_bluetooth_device(device_id: String) -> Result<String, String> {
    standard_log!("[cmd] disconnect_bluetooth_device: {}", device_id);
    run_blocking(move || crate::bluetooth::bt_action(&device_id, "disconnect", false))
        .await?
        .map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub async fn connect_bluetooth_device(device_id: String, is_ble: bool) -> Result<String, String> {
    standard_log!("[cmd] connect_bluetooth_device: {}", device_id);
    run_blocking(move || crate::bluetooth::bt_action(&device_id, "connect", is_ble))
        .await?
        .map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub async fn check_bt_connection(device_id: String) -> Result<Option<bool>, String> {
    run_blocking(move || crate::bluetooth::check_device_connection(&device_id)).await
}

// ── A2DP 音频接收（蓝牙音频 Sink）───────────────────────────────────────
// 状态读取走 SNAPSHOT（纯内存），连接/断开只投递控制器通道，均可同步命令直呼；
// 设备枚举有 COM 成本（FindAllAsync 阻塞数百毫秒），走 run_blocking。

#[tauri::command]
pub fn a2dp_get_status() -> crate::a2dp_sink::A2dpStatus {
    crate::a2dp_sink::get_status()
}

#[tauri::command(async)]
pub async fn a2dp_get_devices() -> Result<Vec<crate::a2dp_sink::A2dpDevice>, String> {
    run_blocking(crate::a2dp_sink::enumerate_devices).await?
}

#[tauri::command]
pub fn a2dp_connect(device_id: String, device_name: Option<String>) -> Result<(), String> {
    crate::a2dp_sink::request_connect(&device_id, device_name.as_deref())
}

/// popup「通过本机播放」入口：入参是 popup 设备卡的 WinRT 设备 id，
/// 后端按 MAC 折算匹配可接收列表后发起连接（含一次设备枚举，禁入主线程）。
#[tauri::command(async)]
pub async fn a2dp_connect_from_device(
    device_id: String,
    device_name: String,
) -> Result<(), String> {
    standard_log!("[cmd] a2dp_connect_from_device");
    run_blocking(move || crate::a2dp_sink::connect_from_popup_device(&device_id, &device_name))
        .await?
}

#[tauri::command]
pub fn a2dp_disconnect() -> Result<(), String> {
    crate::a2dp_sink::request_disconnect()
}

/// 前端行为埋点：写入运行日志（受日志级别门控，标准级可见）
#[tauri::command]
pub fn frontend_log(tag: String, msg: String) {
    standard_log!("[{tag}] {msg}");
}

/// 用系统默认程序打开 2.4G 设备数据文件（`create_dir_all` + `write` + `ShellExecuteW`）。
/// 首启路径还会新建 data 目录与占位文件，全是磁盘 I/O，故整体移出主线程。
#[tauri::command(async)]
pub async fn open_24g_device_file() -> Result<(), String> {
    run_blocking(|| {
        let path = crate::device_data::user_data_path();
        if !path.exists() {
            // 内置 2.4G 库已废除，全新安装环境可能没有 data 目录
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
            }
            std::fs::write(&path, "{}").map_err(|e| e.to_string())?;
        }
        process::shell_open(&path.to_string_lossy(), None)
    })
    .await?
}

/// 「添加到托盘」的设备数上限。`lan_control::dispatch` 的执行期预检复用同一枚取值。
pub(crate) const TRAY_DEVICE_LIMIT: usize = 4;

/// 切换「托盘设备」列表中的某个设备：存在则移除，不存在则加入（受上限保护）。
///
/// ── 为什么必须是「只接 `&mut Config` 的单函数」──────────────────
/// ✗ **不得**拆成「先 `with_config` 读一次（查重 + 数上限）→ 再 `with_config_mut`
/// 写一次」：那是**两次独立加锁**，中间还夹着一次 `run_blocking` 线程切换，于是：
///
/// ```text
/// 线程 A: 读 count=3（未达上限）...................... 写 → 4 个
/// 线程 B:          读 count=3（未达上限）→ 写 → 5 个   ← 上限被击穿
/// ```
///
/// 用户快速连点两次「添加到托盘」（两个并发 `invoke`）即可命中，
/// 结果是 `tray_devices.len() > TRAY_DEVICE_LIMIT`，托盘菜单出现 5 个设备。
///
/// 抽成本函数后，调用方只剩
/// `with_config_mut(|c| try_toggle_tray_device(c, &name))` ——
/// **读与写物理上处于同一次加锁内**，「检查与写入分离」在类型层面不再可能发生。
/// 这也是决策 2「不补 `tauri` test feature、改抽纯函数」的落点：
/// 单测直接构造 `Config::default()` 调用它，**不需要 `AppHandle`**。
fn try_toggle_tray_device(c: &mut Config, name: &str) -> Result<(), String> {
    let already_added = c.tray_devices.iter().any(|v| v == name);
    if !already_added && c.tray_devices.len() >= TRAY_DEVICE_LIMIT {
        return Err(crate::i18n::tf(
            "error.command.tray-limit",
            &[("limit", &TRAY_DEVICE_LIMIT.to_string())],
        ));
    }
    toggle_vec_item(&mut c.tray_devices, name);
    Ok(())
}

#[tauri::command(async)]
pub async fn toggle_device_tray(app: tauri::AppHandle, name: String) -> Result<(), String> {
    let log_name = name.clone();
    // 上限拒绝与写入在同一次 `with_config_mut` 内完成，并发连点不会击穿上限。
    let outcome =
        run_blocking(move || config::with_config_mut(|c| try_toggle_tray_device(c, &name))).await?;

    if let Err(msg) = outcome {
        standard_log!(
            "[cmd] toggle_device_tray: {} 达上限({})拒绝",
            log_name,
            TRAY_DEVICE_LIMIT
        );
        return Err(msg);
    }

    standard_log!("[cmd] toggle_device_tray: {}", log_name);
    crate::tray::refresh_tray_tooltip(&app);
    let config_snapshot = config::with_config(|c| c.clone());
    let _ = app.emit("config-changed", config_snapshot);
    let _ = app.emit("tray-devices-changed", ());
    Ok(())
}

// ── 任务栏信息窗：固定显示（pin）的写入路径 ──────────────

/// 任务栏信息窗最多固定几台设备。
///
/// 与 `TRAY_DEVICE_LIMIT` 分开、不复用：两者约束的是**两个不同的界面**
/// （托盘菜单 vs 任务栏窄条），上限没有共同含义，共用一个常量会让改动其一
/// 时意外改动另一个。
///
/// 为什么必须有上限：`device_identity::group_taskbar_devices` 末尾会对每条固定项
/// **反向补建**一个占位条目（设备不在场也要占位显示），故固定项数量**直接**等于
/// 界面行数；没有上限的话，一份被改坏的 `config.toml` 就能让窗口长出几十行。
/// `lan_control::dispatch` 的执行期预检复用同一枚取值。
pub(crate) const PINNED_TASKBAR_LIMIT: usize = 8;

/// 把前端传来的可空字符串归一化：去空白后为空 ⇒ `None`。
///
/// 不能直接把 `Some("")` 存进配置：`pinned_device_matches` 的兜底比较是**逐字相等**，
/// 空串与任何真实键都不等 ⇒ 存下一个「看着有值、实则永不命中」的字段，
/// 排查时极具误导性（配置里明明写着 fallback，却怎么也匹配不上）。
fn normalized_opt(s: Option<&str>) -> Option<String> {
    s.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// 切换「任务栏信息窗固定显示」的某台物理设备：已固定则取消，未固定则固定。
///
/// ── 为什么匹配必须复用 `config::pinned_device_matches` ────────────────────
/// 显示侧（`device_identity::group_taskbar_devices`）判定「这台已固定」用的正是
/// 同一个函数。若本命令改用「只比 `key`」之类的**另一套**规则，两者立刻分叉：
/// 显示说「已固定」、本命令却认为「没固定过」⇒ 用户点「取消固定」实际走的是
/// **新增**分支，界面纹丝不动，且每点一次多一条，很快撞上限。故两侧共用一份判据
/// 不是巧合，判据见 `pinned_toggle_is_the_inverse_of_the_display_predicate`。
///
/// ── 取消时删除**全部**命中项，而不是第一条 ────────────────────────────────
/// `fallback` 是**名称级**兜底键，同型号设备会撞键；且容器变化后新旧两条键可能
/// 并存。一台设备被多条固定项同时命中时，只删第一条 ⇒ 删完仍被下一条命中 ⇒
/// 界面**依旧显示已固定** ⇒ 用户再点一次，此时 `key` 已不在表里，于是走了
/// 「新增」分支 ⇒ **卡在「怎么点都取消不掉」**。删全部才能保证
/// 「点一次 = 状态翻转一次」。
///
/// ⚠ 由此带来的已知语义（**兜底键的固有代价，不是缺陷**）：两台同名设备共享
/// `fallback` 时，固定其中一台会让另一台**也显示为已固定**（显示侧本就是如此），
/// 取消时也一并取消。本函数不做单方面特判——那只会让显示与切换再次分叉。
/// 判据见 `pinned_toggle_flips_shared_fallback_entry`。
///
/// 与 `try_toggle_tray_device` 同款：**上限检查与写入在同一次 `with_config_mut` 内**，
/// 并发连点不会击穿上限；抽成只接 `&mut Config` 的单函数以便直接单测。
fn try_toggle_pinned_taskbar_device(
    c: &mut Config,
    key: &str,
    fallback: Option<&str>,
    alias: Option<&str>,
) -> Result<(), String> {
    // 空键会变成「永不命中的幽灵条目」：显示侧匹配不上任何设备，前端却会为它渲染
    // 一行永久置灰的占位，用户既看不出它是什么、也只能原样再切一次才删得掉。
    if key.trim().is_empty() {
        return Err(crate::i18n::t("error.command.pin-no-key"));
    }

    // 先按**显示侧同一判据**删净命中项；删到了就说明本次语义是「取消固定」。
    let before = c.pinned_taskbar_devices.len();
    c.pinned_taskbar_devices
        .retain(|p| !config::pinned_device_matches(p, key, fallback));
    if c.pinned_taskbar_devices.len() < before {
        return Ok(());
    }

    // 走到这里 ⇒ 本次是「新增」。已达上限时**不得写入**（否则上限形同虚设）。
    if c.pinned_taskbar_devices.len() >= PINNED_TASKBAR_LIMIT {
        return Err(crate::i18n::tf(
            "error.command.taskbar-limit",
            &[("limit", &PINNED_TASKBAR_LIMIT.to_string())],
        ));
    }
    c.pinned_taskbar_devices.push(config::PinnedDevice {
        key: key.to_string(),
        fallback: normalized_opt(fallback),
        alias: normalized_opt(alias),
    });
    Ok(())
}

/// 前端入口：切换任务栏信息窗的固定显示。
///
/// `fallback` / `alias` 由前端从 `PhysicalDevice` 取（见其文档），可省略。
#[tauri::command(async)]
pub async fn toggle_pinned_taskbar_device(
    app: tauri::AppHandle,
    key: String,
    fallback: Option<String>,
    alias: Option<String>,
) -> Result<(), String> {
    let log_key = key.clone();
    let outcome = run_blocking(move || {
        config::with_config_mut(|c| {
            try_toggle_pinned_taskbar_device(c, &key, fallback.as_deref(), alias.as_deref())
        })
    })
    .await?;

    if let Err(msg) = outcome {
        standard_log!(
            "[cmd] toggle_pinned_taskbar_device: {} 拒绝: {}",
            log_key,
            msg
        );
        return Err(msg);
    }

    standard_log!("[cmd] toggle_pinned_taskbar_device: {}", log_key);
    let config_snapshot = config::with_config(|c| c.clone());
    // 忽略 emit 失败：属「无状态后果」的 UI 呈现类——没刷新到的界面会在下一次
    // 事件或重新加载时自纠，配置本身已经写好了。
    let _ = app.emit("config-changed", config_snapshot);
    Ok(())
}

/// 设置页「任务栏组件」折叠区的**已钉设备清单**。
///
/// ✓ 与 `get_selectable_devices` 的分工（**刻意不同，勿合并**）：
/// · 那个是「**可勾选**的候选」（两页并集、**不做** pin 补建）⇒ 给「选择器」用；
/// · 本命令是「**已经钉上**的清单」⇒ 给设置页展开区 + 「移除」按钮用。
///   必须**含已断开设备**：用户钉了 5 台、此刻只插着 2 台，那 3 台也要列出来
///   （否则「移除」按钮够不着它们，用户永远清不掉）。
///
/// ⇒ 数据源直接取 `group_taskbar_devices`：它本就含「pinned 但本次没枚举到」的
///   **反向补建占位条目**（`connected == false`），正是「已断开」的表达。
#[derive(serde::Serialize)]
pub struct PinnedTaskbarEntry {
    /// 身份键（原样回传给移除接口）
    pub key: String,
    /// 最终显示名（`alias` > 全局重命名 > 短名），**后端算好**
    pub name: String,
    /// ✓ 是否**在线/已连接**。`false` ⇒ 设置页应置灰呈现「已断开」而非隐藏
    pub connected: bool,
    /// 固定的**兜底键**（`n:<core_name(显示名)>`），「移除」时**必须原样回传**。
    ///
    /// ⚠ 为什么清单要带它：`group_taskbar_devices` 产出的 `PhysicalDevice` 不含
    ///   `fallback` 字段（它内部算完只留 `key`）。而「移除」走
    ///   `toggle_pinned_taskbar_device`，那边**按 `key` + `fallback` 两层删净命中项** ——
    ///   只传 `key` 时，「容器变化后新旧两条键并存」的场景会删不干净，
    ///   表现为「点了移除它还在」。
    /// ⇒ 这里按**显示侧同一公式**现算（`DeviceKey::Name(core_name(name)).encode()`），
    ///   不让前端参与（`core_name` 在 JS 侧无法等价复现）。
    pub fallback: String,
    /// ✓ 属于该物理设备的**音频端点 id** 列表。
    ///
    /// ⚠ 为什么必须有它：音量控制页的卡片身份是 `AudioDevice.id`，而它的
    ///   `name` 是**音频端点名**（`耳机 (小爱音箱-9205)`），与本结构的 `name`
    ///   （`小爱音箱-9205`）**不是同一个字符串** ⇒ 音量页若按名字判「钉了没」，
    ///   菜单文案**永远不会**翻成「移出任务栏」（真机现象）。
    ///   ⇒ 把端点 id 交给前端，两页各按**自己的原生标识**判，判据本身仍全在后端。
    #[serde(default)]
    pub audio_ids: Vec<String>,
}

/// 组装设置页「任务栏组件」清单里的**一行**（纯函数，便于单测钉住）。
///
/// ✓ `name` 走 `resolved_display_name` ⇒ 与**任务栏窗口 tooltip 逐字一致**
///   （`pin.alias` > `device_names` > `pick_display_name` 短名）。
///   ✗ **不得**直接返回 `d.name`（`pick_display_name` 的原始输出）：用户改过名后
///   设置页仍显示旧名，与任务栏窗口不一致。
/// ✗ 身份判据（`audio_ids` / `fallback`）一律用**原始** `d.name` / `d.key`：
///   别名是显示层概念，绝不能参与匹配。
fn pinned_taskbar_entry(
    d: &crate::device_identity::PhysicalDevice,
    audio: &[crate::audio::AudioDevice],
    pinned: &[config::PinnedDevice],
    config_snapshot: &config::Config,
) -> PinnedTaskbarEntry {
    PinnedTaskbarEntry {
        // ✓ 两级匹配（与显示侧同款判据）：先按**身份键**，再按 `core_name` 兜底
        //   —— 虚拟端点/驱动异常时身份键可能退化，名字仍能对上同一台物理设备。
        audio_ids: audio
            .iter()
            .filter(|a| {
                crate::device_identity::audio_endpoint_key(a).encode() == d.key
                    || crate::dedup::core_name(&a.name) == crate::dedup::core_name(&d.name)
            })
            .map(|a| a.id.clone())
            .collect(),
        fallback: crate::device_identity::DeviceKey::Name(crate::dedup::core_name(&d.name))
            .encode(),
        key: d.key.clone(),
        name: crate::device_identity::resolved_display_name(
            &d.name,
            &d.key,
            pinned,
            config_snapshot,
        ),
        connected: d.connected,
    }
}

#[tauri::command(async)]
pub async fn get_pinned_taskbar_list() -> Result<Vec<PinnedTaskbarEntry>, String> {
    let devices = run_blocking(devices_for_taskbar).await??;
    let audio = run_blocking(crate::audio::enumerate_output_devices)
        .await?
        .map_err(|e| e.to_string())?;
    // ✓ 取一份**整份**配置快照：本命令的 `name` 字段要与**任务栏 tooltip 逐字一致**
    //   ⇒ 必须走同一个 `resolved_display_name`（`pin.alias` > `device_names` > 短名）。
    // ✗ **「显示名由 `group_taskbar_devices` 内部解析」这个说法是错的**——
    //   它返回的是 `pick_display_name` 的**原始输出**，
    //   任务栏 widget 是**自己再套一层** `resolved_display_name`（见 `taskbar_widget.rs`
    //   的 `resolve_widget_labels`）。本命令直接用 `d.name` ⇒ 设置页「任务栏」列表
    //   在用户改过名后仍显示**旧名**，与任务栏窗口不一致。
    let config_snapshot = config::with_config(|c| c.clone());
    let pinned = config_snapshot.pinned_taskbar_devices.clone();
    let grouped = crate::device_identity::group_taskbar_devices(&devices, &audio, &pinned);
    let out: Vec<PinnedTaskbarEntry> = grouped
        .into_iter()
        .filter(|d| d.pinned)
        .map(|d| pinned_taskbar_entry(&d, &audio, &pinned, &config_snapshot))
        .collect();
    Ok(out)
}

/// 设备页「钉到任务栏」的按名身份解析：**聚合结果优先，原始设备列表回落**。
///
/// 判据：聚合结果（`group_taskbar_devices`）里找不到时，必须退回**原始设备列表**
/// 按名找 `device_key`，而不是直接报错——手机这类设备（BLE 电量读不出、无输出端点、
/// 尚未钉住）过不了聚合的保留规则（`battery.is_some() || audio_device_id.is_some()`），
/// 在聚合结果里**整条不存在**，但它就在原始列表里；不回落 ⇒ 钉住必然报「未找到设备」。
/// ⚠ 聚合结果仍要排在前：其余设备（键鼠、音箱）走既有路径，别因回落改变行为。
fn resolve_pin_key_by_name(
    grouped: &[crate::device_identity::PhysicalDevice],
    devices: &[crate::device::Device],
    name: &str,
) -> Option<String> {
    grouped
        .iter()
        .find(|d| d.name == name)
        .map(|d| d.key.clone())
        .or_else(|| {
            devices
                .iter()
                .find(|d| d.name == name)
                .and_then(|d| d.device_key.clone())
        })
}

/// 弹出窗口设备卡片右键菜单：**按设备名**钉到/移出任务栏。
///
/// ✓ 为什么**必须由后端解析 `key`/`fallback`**（不能沿用设置页那条命令让前端传参）：
///   设置页的选择器拿的是 `SelectableDevice`，**后端已把 `key` 与 `fallback` 算好**；
///   而弹出窗口的卡片是 `crate::device::Device`，**没有 fallback 字段**，而
///   `fallback = DeviceKey::Name(core_name(&name)).encode()` 在 JS 侧**无法复现**
///   （`simplifyDeviceName` 取第一个 `(`、`core_name` 取 `" ("`，且后者会剥 17 种
///   协议后缀；见 `SelectableDevice::fallback` 文档的 ✗）。
///   ⇒ 让前端传 `name`、后端解析，是唯一不产生「判据分叉」的接法
///   ——与托盘的 `toggle_device_tray`（按 name 切 `Vec<String>`）同一套路。
///
/// 语义与 `try_toggle_pinned_taskbar_device` **完全一致**（复用它，不重写），
/// 故上限、fallback 撞键、「点一次翻转一次」等语义自动保持同一份。
#[tauri::command(async)]
pub async fn toggle_taskbar_device_pin(
    app: tauri::AppHandle,
    name: String,
    // ✓ 音量页传入**音频端点 id**（`AudioDevice.id`）；设备页不传（`None`）。
    //
    // ⚠ 为什么音量页**不能**只靠 `name`：那儿的卡片是 `AudioDevice`，它的 `name`
    //   是**音频端点名**（可能带「扬声器/耳机」前缀），与 `PhysicalDevice.name`
    //   （`pick_display_name` 的输出）**不是同一个字符串** ⇒ 按名字反查会「未找到设备」。
    //   端点 id 稳定，且能经 `audio_endpoint_key` 换算成**与设备页同一套**身份键。
    device_id: Option<String>,
) -> Result<bool, String> {
    let log_name = name.clone();
    // ✗ 解析身份要**取快照后在锁外**做：`group_taskbar_devices` 走设备枚举，
    //   持着配置锁去跑它会长时间占锁（且枚举本身还可能回调配置）。
    let resolved = run_blocking(move || {
        let devices = devices_for_taskbar()?;
        let audio = crate::audio::enumerate_output_devices().map_err(|e| e.to_string())?;
        let pinned = config::with_config(|c| c.pinned_taskbar_devices.clone());
        let grouped = crate::device_identity::group_taskbar_devices(&devices, &audio, &pinned);
        // ✓ 两条定位路径，**共用 `audio_endpoint_key` 这一份公式**：
        // · 音量页（有 `device_id`）⇒ 按端点换算身份键，**完全不依赖名字**；
        // · 设备页（无 `device_id`）⇒ 按显示名反查 `PhysicalDevice`。
        // ⚠ 两条路都必须落到**同一个** `key` 口径，否则同一台设备在两页会
        //   被当成两台、钉了这边丢了那边。
        let hit = match device_id.as_deref() {
            Some(id) => crate::audio::enumerate_output_devices()
                .map_err(|e| e.to_string())?
                .iter()
                .find(|a| a.id == id)
                .map(crate::device_identity::audio_endpoint_key)
                .map(|k| k.encode()),
            None => resolve_pin_key_by_name(&grouped, &devices, &name),
        };
        let fallback =
            crate::device_identity::DeviceKey::Name(crate::dedup::core_name(&name)).encode();
        Ok::<_, String>((hit, fallback))
    })
    .await?;

    let (key_opt, fallback) = resolved?;
    let Some(key) = key_opt else {
        // ⚠ 找不到 = 这台设备此刻不在枚举结果里（刚拔掉/刚断开）。
        // ✗ **不静默成功**：否则前端会把菜单项翻成「已钉」而实际没钉。
        return Err(crate::i18n::tf(
            "error.command.device-not-found",
            &[("name", &log_name)],
        ));
    };

    let key_for_log = key.clone();
    let fb = fallback.clone(); // ✗ 闭包要 `move`，而后面读状态还要用 `fallback` ⇒ 先留一份
    let outcome = run_blocking(move || {
        config::with_config_mut(|c| try_toggle_pinned_taskbar_device(c, &key, Some(&fb), None))
    })
    .await?;

    if let Err(msg) = outcome {
        standard_log!(
            "[cmd] toggle_taskbar_device_pin: {} 拒绝: {}",
            log_name,
            msg
        );
        return Err(msg);
    }
    // ✓ 回传**切换后**的状态，让前端用它更新菜单文案，不必再查一次。
    let now_pinned = config::with_config(|c| {
        config::matches_pinned_taskbar(&c.pinned_taskbar_devices, &key_for_log, Some(&fallback))
    });
    standard_log!(
        "[cmd] toggle_taskbar_device_pin: {} key={} now_pinned={}",
        log_name,
        key_for_log,
        now_pinned
    );
    let config_snapshot = config::with_config(|c| c.clone());
    // 忽略 emit 失败：属「无状态后果」的 UI 呈现类
    let _ = app.emit("config-changed", config_snapshot);
    Ok(now_pinned)
}

// ── 音频命令 ─────────────────────────────────────────────

#[tauri::command(async)]
pub async fn get_audio_devices() -> Result<Vec<crate::audio::AudioDevice>, String> {
    run_blocking(crate::audio::enumerate_output_devices)
        .await?
        .map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub async fn set_device_volume(device_id: String, volume: f32) -> Result<(), String> {
    run_blocking(move || crate::audio::set_device_volume(&device_id, volume))
        .await?
        .map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub async fn toggle_device_mute(device_id: String) -> Result<(), String> {
    run_blocking(move || crate::audio::toggle_device_mute(&device_id))
        .await?
        .map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub async fn set_device_mute(device_id: String, muted: bool) -> Result<(), String> {
    run_blocking(move || crate::audio::set_device_mute(&device_id, muted))
        .await?
        .map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub async fn get_audio_sessions(
    device_id: String,
) -> Result<Vec<crate::audio::AudioSession>, String> {
    standard_log!("[cmd] get_audio_sessions: device_id={}", device_id);
    run_blocking(move || {
        // 同步等待 STA 线程完成会话回调注册，确保后续枚举能获取实时音量变化
        crate::audio_notify::request_session_sync_blocking();
        crate::audio::enumerate_audio_sessions(&device_id)
    })
    .await?
    .map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub async fn set_session_volume(
    session_id: String,
    device_id: String,
    volume: f32,
) -> Result<(), String> {
    run_blocking(move || crate::audio::set_session_volume(&session_id, &device_id, volume))
        .await?
        .map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub async fn set_session_mute(
    session_id: String,
    device_id: String,
    muted: bool,
) -> Result<(), String> {
    run_blocking(move || crate::audio::set_session_mute(&session_id, &device_id, muted))
        .await?
        .map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub async fn get_input_devices() -> Result<Vec<crate::audio::AudioDevice>, String> {
    run_blocking(crate::audio::enumerate_input_devices)
        .await?
        .map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub async fn set_session_device(
    pid: u32,
    direction: String,
    device_id: String,
) -> Result<(), String> {
    run_blocking(move || crate::audio::set_session_device(pid, &direction, &device_id))
        .await?
        .map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub async fn get_session_device(pid: u32, direction: String) -> Result<Option<String>, String> {
    run_blocking(move || crate::audio::get_session_device(pid, &direction))
        .await?
        .map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub async fn get_sessions_device_names(
    pids: Vec<u32>,
) -> Result<std::collections::HashMap<u32, crate::audio::SessionDeviceNames>, String> {
    run_blocking(move || crate::audio::resolve_session_device_names(&pids)).await
}

/// 切换系统默认输出设备。
///
/// 必须走**异步命令**：`crate::audio::set_default_device` 走 `IPolicyConfig`
/// COM 接口，实测耗时数十至数百毫秒（还要等音频服务响应），放主线程同步执行
/// ⇒ 每次点击设备名都会冻结 UI 同等时长。
/// `emit` 放在 `.await` 之后，与既有的 `toggle_device_tray` 形态一致。
#[tauri::command(async)]
pub async fn set_default_device(app: tauri::AppHandle, device_id: String) -> Result<(), String> {
    standard_log!("[cmd] set_default_device: {}", device_id);
    run_blocking(move || crate::audio::set_default_device(&device_id))
        .await?
        .map_err(|e| e.to_string())?;
    let _ = app.emit("audio-devices-changed", ());
    Ok(())
}

#[tauri::command(async)]
pub async fn get_spatial_sound(
    device_id: String,
) -> Result<crate::audio_spatial::SpatialSoundState, String> {
    run_blocking(move || crate::audio_spatial::get_spatial_sound(&device_id)).await?
}

#[tauri::command(async)]
pub async fn set_spatial_sound(
    device_id: String,
    format_guid: Option<String>,
) -> Result<(), String> {
    run_blocking(move || {
        crate::audio_spatial::set_spatial_sound(&device_id, format_guid.as_deref())
    })
    .await?
}

/// 打开日志目录（`create_dir_all` + `ShellExecuteW`），磁盘 I/O 移出主线程。
#[tauri::command(async)]
pub async fn open_log_dir() -> Result<(), String> {
    run_blocking(|| {
        let dir = crate::process::logs_dir();
        // 目录建不出来时，随后的 `shell_open` 只会返回一个语焉不详的
        // `ShellExecuteW` 错误码（`≤ 32` 即失败），无法归因。这里先把真正的原因报出去
        // （该失败会让「目录状态与用户点击不一致」，不得静默）。
        std::fs::create_dir_all(&dir).map_err(|e| {
            crate::i18n::tf(
                "error.command.log-dir",
                &[
                    ("dir", &dir.display().to_string()),
                    ("detail", &e.to_string()),
                ],
            )
        })?;
        process::shell_open(&dir.to_string_lossy(), None)
    })
    .await?
}

#[tauri::command(async)]
pub async fn check_for_update(
    app: tauri::AppHandle,
    include_prerelease: bool,
) -> Result<crate::update::UpdateStatus, String> {
    let current_version = app.package_info().version.to_string();
    let _ = crate::update::check_and_store("", current_version, include_prerelease).await;
    crate::update::get_last_status().ok_or_else(|| crate::i18n::t("error.command.no-status"))
}

#[tauri::command]
pub fn get_update_status() -> Option<crate::update::UpdateStatus> {
    crate::update::get_last_status()
}

fn parse_shortcut(s: &str) -> Result<tauri_plugin_global_shortcut::Shortcut, String> {
    tauri_plugin_global_shortcut::Shortcut::try_from(s).map_err(|e| e.to_string())
}

/// 为一个动作注册快捷键（含事件分发闭包）。**只碰注册表，不写配置**，
/// 便于提交阶段在注册失败时把旧键原样恢复回去。
fn register_shortcut(
    app: &tauri::AppHandle,
    action: &str,
    sc: tauri_plugin_global_shortcut::Shortcut,
    key: &str,
) -> Result<(), String> {
    let action_clone = action.to_string();
    let key_clone = key.to_string();
    app.global_shortcut()
        .on_shortcut(sc, move |_app, _shortcut, event| {
            if event.state != ShortcutState::Pressed {
                return;
            }
            crate::shortcut::dispatch_shortcut_action(_app, &action_clone, &key_clone);
        })
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn set_hotkey_config(
    app: tauri::AppHandle,
    action: String,
    key: Option<String>,
) -> Result<(), String> {
    let prev_key = config::with_config(|c| match action.as_str() {
        "devices" => c.shortcut_devices.clone(),
        "volume" => c.shortcut_volume.clone(),
        "volume_up" => c.shortcut_volume_up.clone(),
        "volume_down" => c.shortcut_volume_down.clone(),
        "volume_mute" => c.shortcut_volume_mute.clone(),
        _ => None,
    });
    let prev_sc = prev_key.as_deref().and_then(|pk| parse_shortcut(pk).ok());

    // ① 校验阶段：**不做任何副作用**。
    // ✗ 校验**必须**先于注销：反序会让「新键解析失败」这条分支留下：
    // 注册表里旧键已没了、配置里旧键还在 —— 前端显示「已设置 XX」但按键无反应，
    // 且不广播 config-changed，用户完全无从察觉。
    let new_sc = match key.as_deref() {
        Some(k) => {
            let sc = parse_shortcut(k)?; // 解析失败：状态零变化
                                         // 同键重设必须放行：此刻旧键尚未注销（校验先于副作用），它必然处于已注册状态，
                                         // 若按「已占用」拒绝，用户重新选中同一个键就会失败。
            let same_as_prev = prev_sc.as_ref() == Some(&sc);
            if !same_as_prev && app.global_shortcut().is_registered(sc) {
                // ✗ 本函数与 `set_device_shortcut` 的「已被占用 / 已被其他程序占用」两条
                // 串不得迁入语言包：前端 `describeShortcutError` 按中文子串路由提示语
                // （`includes("已被占用")` / `includes("被其他程序占用")`），换成英文
                // 会让占用被误报成「暂不支持该快捷键」。改这些串前先改前端的分类口径。
                return Err("快捷键已被占用".to_string()); // 被占用：状态零变化
            }
            Some(sc)
        }
        None => None,
    };

    // ② 提交阶段：注销旧 → 注册新 → 落配置（顺序不变，只是整体挪到校验之后）
    if let Some(prev) = prev_sc {
        let _ = app.global_shortcut().unregister(prev);
        standard_log!(
            "[hotkey] unregistered old key {} for {}",
            prev_key.as_deref().unwrap_or(""),
            action
        );
    }
    if let Some(sc) = new_sc {
        let new_key_str = key.as_deref().unwrap_or_default();
        if let Err(e) = register_shortcut(&app, &action, sc, new_key_str) {
            // 注册失败：把旧键恢复回去，否则会重现本条要修的那种不一致
            //（注册表空着、配置里留着旧键）
            if let (Some(prev), Some(prev_key_str)) = (prev_sc, prev_key.as_deref()) {
                let _ = register_shortcut(&app, &action, prev, prev_key_str);
            }
            return Err(e);
        }
        // 成功后才记日志：注册尝试之前打印的话，失败时日志与事实相反
        standard_log!("[hotkey] registered {} {}", new_key_str, action);
    }
    set_config_key(&action, key);
    let config_snapshot = config::with_config(|c| c.clone());
    let _ = app.emit("config-changed", config_snapshot);
    Ok(())
}

fn set_config_key(action: &str, key: Option<String>) {
    config::with_config_mut(|c| match action {
        "devices" => c.shortcut_devices = key,
        "volume" => c.shortcut_volume = key,
        "volume_up" => c.shortcut_volume_up = key,
        "volume_down" => c.shortcut_volume_down = key,
        "volume_mute" => c.shortcut_volume_mute = key,
        _ => {}
    });
}

#[tauri::command]
pub fn set_device_shortcut(
    app: tauri::AppHandle,
    device_id: String,
    name: String,
    key: Option<String>,
) -> Result<(), String> {
    if let Some(ref new_key_str) = key {
        let sc = parse_shortcut(new_key_str)?;
        // 若键已被注册且不是另一设备快捷键（不在当前设备快捷键集合中）→ 与非设备功能冲突
        if app.global_shortcut().is_registered(sc) {
            let share_enabled = crate::config::with_config(|c| c.enable_device_shortcut_cycle);
            let (used_by_any_device, used_by_other_device) = crate::config::with_config(|c| {
                let any = c
                    .device_shortcuts
                    .values()
                    .any(|d| d.shortcut.as_deref() == Some(new_key_str));
                let other = c
                    .device_shortcuts
                    .iter()
                    .any(|(id, d)| id != &device_id && d.shortcut.as_deref() == Some(new_key_str));
                (any, other)
            });
            // 关闭共享：被其他设备或非设备功能占用都拒绝（本设备自身占用允许）
            // 开启共享：仅拒绝非设备功能占用
            let conflict = if share_enabled {
                !used_by_any_device
            } else {
                used_by_other_device || !used_by_any_device
            };
            if conflict {
                return Err("快捷键已被占用".to_string());
            }
        }
    }
    standard_log!(
        "[hotkey] set_device_shortcut: {} key={}",
        name,
        key.as_deref().unwrap_or("None")
    );
    // 记下改动前的状态，供注册失败时回滚（与 set_hotkey_config 的处置一致）
    let previous = config::with_config(|c| c.device_shortcuts.get(&device_id).cloned());
    let requested = key.clone();
    set_device_shortcut_key(&device_id, &name, key);

    let failed = crate::shortcut::sync_device_shortcuts(&app);
    // 上面那段 `is_registered` 校验只能发现**本进程内部**的冲突；被**其他程序**占用的键
    // 只有真正调 `RegisterHotKey` 时才会失败。此时必须回滚配置：
    // 否则界面显示「已设置 XX」、按键却毫无反应，用户完全无从察觉。
    if let Some(k) = requested.as_deref() {
        if failed.iter().any(|f| f == k) {
            config::with_config_mut(|c| rollback_device_shortcut(c, &device_id, previous));
            // 回滚后**必须再同步一次**：上面那次同步已经把旧键注销了
            //（desired 里换成了新键），不重同步的话用户会「改键失败」
            // 且**连原来能用的键也一起丢**。
            let _ = crate::shortcut::sync_device_shortcuts(&app);
            let config_snapshot = config::with_config(|c| c.clone());
            let _ = app.emit("config-changed", config_snapshot);
            return Err("快捷键已被其他程序占用".to_string());
        }
    }

    let config_snapshot = config::with_config(|c| c.clone());
    let _ = app.emit("config-changed", config_snapshot);
    Ok(())
}

/// 把某个设备的快捷键恢复到 `set_device_shortcut` 改动前的状态。
///
/// `previous == None` 表示改动前配置里**没有**这个设备（新建设备的首次设键），
/// 此时回滚要把整条记录删掉，而不是留一条 `shortcut: None` 的空壳——
/// 空壳会让该设备出现在「已配置快捷键」列表里。
fn rollback_device_shortcut(
    c: &mut Config,
    device_id: &str,
    previous: Option<crate::config::DeviceShortcut>,
) {
    match previous {
        Some(prev) => {
            c.device_shortcuts.insert(device_id.to_string(), prev);
        }
        None => {
            c.device_shortcuts.remove(device_id);
        }
    }
}

fn set_device_shortcut_key(device_id: &str, name: &str, key: Option<String>) {
    config::with_config_mut(|c| {
        if let Some(k) = key {
            c.device_shortcuts.insert(
                device_id.to_string(),
                crate::config::DeviceShortcut {
                    name: name.to_string(),
                    shortcut: Some(k),
                },
            );
        } else if let Some(entry) = c.device_shortcuts.get_mut(device_id) {
            entry.shortcut = None;
            entry.name = name.to_string();
        }
    });
}

#[tauri::command]
pub fn remove_device_shortcut(app: tauri::AppHandle, device_id: String) {
    standard_log!("[hotkey] remove_device_shortcut: {}", device_id);
    config::with_config_mut(|c| {
        c.device_shortcuts.remove(&device_id);
    });
    // 返回值（注册失败的键）已由 sync_device_shortcuts 自行上报（记录 + 广播）
    let _ = crate::shortcut::sync_device_shortcuts(&app);
    let config_snapshot = config::with_config(|c| c.clone());
    let _ = app.emit("config-changed", config_snapshot);
}

// ═══════════════════════════════════════════════════════════════
// 窗口材质
// ═══════════════════════════════════════════════════════════════

/// 设置窗口材质并应用到所有窗口
#[tauri::command]
pub fn set_window_material(app: tauri::AppHandle, material: String) -> Result<bool, String> {
    crate::window_material::set_window_material(&app, material)
}

/// 检查系统是否支持指定材质
#[tauri::command]
pub fn check_material_support(material: String) -> Result<bool, String> {
    Ok(crate::window_material::check_material_support(&material))
}

// ── 远程音乐控制 ──────────────────────────────────────────

/// 局域网手机端底部音乐条的最小投影快照。
/// ✓ 只外发展示与判定所需的六键，✗ 不外发 `MusicSnapshot` 原结构（内含 `session_pid`、AUMID
///   与裸 u64），也不外发 `session_index`——界面既不显示序号，回弹判定也只关心「有没有得切」。
/// 依据：JS `Number` 只有 53 位精度，64 位 FNV-1a 哈希必须编码为 16 位小写十六进制串（无封面为空串），
///   否则前端回传 `get_music_cover` 时低位丢失、永远匹配不到缓存。
#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
pub struct RemoteMusicState {
    pub available: bool,
    pub title: String,
    pub artist: String,
    pub playing: bool,
    pub session_count: usize,
    pub cover_hash: String,
}

impl RemoteMusicState {
    fn empty() -> Self {
        Self {
            available: false,
            title: String::new(),
            artist: String::new(),
            playing: false,
            session_count: 0,
            cover_hash: String::new(),
        }
    }
}

#[cfg(target_os = "windows")]
fn project_remote_music_state(snap: &crate::taskbar_music::MusicSnapshot) -> RemoteMusicState {
    let Some(cur) = snap.current_session() else {
        return RemoteMusicState::empty();
    };
    let cover_hash = if snap.cover_hash == 0 {
        String::new()
    } else {
        format!("{:016x}", snap.cover_hash)
    };
    RemoteMusicState {
        available: true,
        title: cur.title.clone(),
        artist: cur.artist.clone(),
        playing: cur.playing,
        session_count: snap.sessions.len(),
        cover_hash,
    }
}

/// 读当前媒体会话投影（纯内存读缓存快照，零 COM 阻塞）。
pub fn get_music_state() -> RemoteMusicState {
    #[cfg(target_os = "windows")]
    {
        let snap = crate::taskbar_music::snapshot();
        project_remote_music_state(&snap)
    }
    #[cfg(not(target_os = "windows"))]
    {
        RemoteMusicState::empty()
    }
}

/// 取当前播放曲目的 JPEG base64 封面；仅当 `hash` 仍等于快照当前封面键时才出图。
/// ✓ 判据：只回「当前快照正在显示的封面」，✗ 不得按任意 `hash` 从 LRU 缓存出图
///   （防枚举历史封面或跨会话串图）。
/// ✓ 判据：JPEG 编码经 `run_blocking` 在锁外完成，不阻塞 tokio 工作线程也不持缓存锁。
pub async fn get_music_cover(hash: u64) -> Result<Option<String>, String> {
    #[cfg(target_os = "windows")]
    {
        let current_hash = crate::taskbar_music::snapshot().cover_hash;
        if hash == 0 || current_hash != hash {
            return Ok(None);
        }
        let Some(cover) = crate::taskbar_music::cover(hash) else {
            return Ok(None);
        };
        let encoded =
            run_blocking(move || crate::taskbar_music::encode_cover_jpeg_base64(&cover)).await?;
        Ok(encoded)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = hash;
        Ok(None)
    }
}

/// 远程媒体控制（全部 fire-and-forget 入队，零阻塞；worker 执行后自动刷新快照）。
pub fn music_previous() {
    #[cfg(target_os = "windows")]
    crate::taskbar_music::cmd_previous();
}

pub fn music_play_pause() {
    #[cfg(target_os = "windows")]
    crate::taskbar_music::cmd_play_pause();
}

pub fn music_next() {
    #[cfg(target_os = "windows")]
    crate::taskbar_music::cmd_next();
}

/// 滑动切换媒体会话（`next = true` 往后、`false` 往前；单会话回环到自己）。
pub fn music_switch_session(next: bool) {
    #[cfg(target_os = "windows")]
    crate::taskbar_music::cycle_session(next);
}

// ── 局域网控制（本机管理面）─────────────────────────────

use crate::lan_control::auth;
use crate::lan_control::code_store;
use crate::lan_control::model::{
    LanControlOptions, LanError, LanInterface, LanPhase, LanStatus, MAX_LAN_PORT, MIN_LAN_PORT,
};
use crate::lan_control::network;
use crate::lan_control::runtime::Supervisor;

/// 服务状态读取：设置页状态卡首屏与事件（`lan-control-status-changed`）兜底刷新共用。
/// ✓ 默认纯内存读 ⇒ 允许同步命令（口径同 `get_config`）：`Supervisor::status` 锁内只克隆
///   内存字段，不碰 Win32 / 磁盘 / await，不属纪律 6 的主线程重活；唯一例外是 `Inner::peek`
///   的 actor 对账支——它补写一次状态并播一次广播，仍不触 Win32 / await / 磁盘
///   （日志腿 `append_log` 是内存入队，不同步落盘）；
///   ✗ 不得据此推成「LAN 命令一律同步」——下面两条含阻塞腿的都必须是 async。
/// ✓ 未装配（`lan_control::install` 未跑）时返回 `LanStatus::stopped(desired)`，
///   ✗ 不得报错——装配失败态设置页也要渲染「未开启」；`desired` 现读配置快照，
///   与装配腿同源（`config::with_config(LanControlOptions::from_config)`）。
#[tauri::command]
pub fn get_lan_control_status(app: tauri::AppHandle) -> LanStatus {
    if let Some(sup) = app.try_state::<std::sync::Arc<Supervisor>>() {
        return sup.status();
    }
    let desired = config::with_config(LanControlOptions::from_config);
    LanStatus::stopped(desired)
}

/// 候选网卡清单：设置页「指定网卡」下拉的数据源。
/// ✓ `GetAdaptersAddresses` 没有超时参数 ⇒ 枚举腿必须离主线程（纪律 6），
///   形态是 `#[tauri::command(async)]` + `run_blocking`。
/// ✓ 命令透传 `LanError`（前端按 `error.lan.*` 键取文案），
/// ✗ 不得为迁就
///   `run_blocking` 的 `String` 错误型把签名降级成 `Result<_, String>`。
/// 依据：`run_blocking` 的 Err 臂是 `JoinError`（阻塞任务被取消 / panic），枚举并未
///   跑完 ⇒ 归 `interface-enum-failed`（与 `network::enumerate` 自身的失败档同码）。
#[tauri::command(async)]
pub async fn get_lan_control_interfaces() -> Result<Vec<LanInterface>, LanError> {
    match run_blocking(network::enumerate).await {
        // ✓ 出口排序走 `display_order`：首行 = 自动档会挑的那张卡，前端停止态的预测地址取首行。
        Ok(res) => res.map(|rows| network::display_order(&rows)),
        Err(_) => Err(LanError::new("interface-enum-failed")),
    }
}

/// 局域网三字段的唯一写入口：校验后把意图交给 actor 队列，返回值是落定后的整份状态。
/// ✓ 端口落在 `MIN_LAN_PORT..=MAX_LAN_PORT` 之外 ⇒ 拒绝（`bad-argument`），
/// ✗ 不得归一——
///   归一会把用户的输入错误静默变成 17890；持久化脏值走 `config::normalize_config`
///   兜回 `DEFAULT_LAN_PORT`，两套口径对两类面（本机请求 = 有用户在等反馈，脏持久化 =
///   无人可反馈），✗ 不得合成一处。
/// ✓ 命令层不写 `CONFIG`：落盘唯一发生在 actor 成功腿的 `AppSink::commit_intent`，
///   命令层再写一份就是第二处写入口 ⇒「绑定失败但配置已改」的分裂态。
/// ✗ 不得在本函数再包一层 `tokio::time::timeout`：`Supervisor::apply` 的 `request`
///   腿已含通道 + oneshot + `Limits::COMMAND_TIMEOUT_MS` 一档超时（第二份超时口径必改一半）。
/// 依据：未装配时没有 actor 承接意图，返回失败而非假装成功（纪律 4：失败路径不得
///   留成功态）；装配腿对关闭态也建 actor，本臂只覆盖装配未跑完的窗口。
#[tauri::command(async)]
pub async fn set_lan_control_options(
    app: tauri::AppHandle,
    options: LanControlOptions,
) -> Result<LanStatus, LanError> {
    if !(MIN_LAN_PORT..=MAX_LAN_PORT).contains(&options.port) {
        return Err(LanError::new("bad-argument"));
    }
    let Some(sup) = app.try_state::<std::sync::Arc<Supervisor>>() else {
        return Err(LanError::new("unsupported"));
    };
    sup.apply(options).await
}

/// 访问码读取：设置页展示 / 复制 / 填写框的数据源，**同时是档位的唯一对外读数**。
/// ✓ 两档顺序：运行中的生效码 ⇒ 原样返回（纯内存，无磁盘腿）；拿不到（未起服务 / 未装配 /
///   无码档 / 随机源不可用的兜底腿）⇒ `run_blocking` 读一次 `data/lan_code.txt` 里记住的码；
///   两腿都空 ⇒ `Ok(String::new())`。
/// ✓ 空串 = 不需要访问码、非空 = 要码（口径见 `code_store` 文件头）。✗ 不得另开一枚档位命令
///   把同一件事说第二遍，也不得为此新增错误码——档位在两腿下都是这枚串。
/// ✓ 本命令必须是 async 命令：无码那一档含一次磁盘读（纪律 6），✗ 不得退回同步命令——
///   原来的「纯内存读 ⇒ 允许同步」在记住码之后不再成立。
/// 依据：用户可以在服务关闭时先把自定义码设好，停止态界面也要能把那枚码填进框里，
///   否则「记住」只剩一半（每次重启都要重输）。
/// ✓ 读命令不得报错：磁盘读失败与「没记住过」同一档回空串（设置页按空串渲染「无访问码」），
///   ✗ 不得为它新增错误码；失败腿只记一行**不带取值**的说明。
/// ✗ 码值不得进日志 / 事件载荷 / 错误对象（判据全文见 `lan_control::code_store` 文件头）。
#[tauri::command(async)]
pub async fn get_lan_control_access_code(app: tauri::AppHandle) -> Result<String, LanError> {
    if let Some(sup) = app.try_state::<std::sync::Arc<Supervisor>>() {
        if let Some(code) = sup.access_code() {
            return Ok(code);
        }
    }
    Ok(read_stored_code()
        .await
        .code()
        .unwrap_or_default()
        .to_string())
}

/// 判据：本机侧读「记住的访问码」的唯一腿——磁盘 IO 一律走 `run_blocking`（纪律 6）。
/// ✓ 阻塞任务本身失败（`JoinError`：取消 / panic）⇒ `Stored::Open` + 一行不带取值的说明，
///   与 `code_store::load_at` 对「读不到」的折档同一口径（✗ 不得在此另引一档）。
/// ✓ 本腿交出磁盘形态本身，投影由调用方做（`.code()`），✗ 不得在此提前折成 `Option<String>`。
/// 位置：`get_lan_control_access_code` 的磁盘腿；启停腿的同形态读在
///   `runtime.rs::read_stored_code`（两侧都是「一次读盘 ⇒ 一次折成无码档」，
///   ✗ 不得合成一处共用调用线程模型）。
async fn read_stored_code() -> code_store::Stored {
    let file = code_store::path();
    match run_blocking(move || code_store::load_at(&file)).await {
        Ok(stored) => stored,
        Err(_) => {
            verbose_log!("[cmd] 局域网访问码读盘任务未完成，按不需要访问码处理");
            code_store::Stored::Open
        }
    }
}

/// 设定 / 清除「记住的访问码」：本机管理面唯一写 `data/lan_code.txt` 的命令。
/// ✓ 顺序判据：**文件先落、内存后改**（本函数是唯一实现点）。
/// 依据：反向顺序在写盘失败时留下「内存已换、重启回旧码」的分裂态；先落盘则任一步失败都停在
///   「文件与即将生效的码一致」——未运行时磁盘态就是下次启动的生效态，无残留秘密。
/// ⚠ 残余窗口（已知、未收口）：两腿之间**没有串行化**，并发写码时各自的「落盘 → 装配」可交错，
///   内存那腿可能装配成先发出的旧值。成立条件是**两条写码命令并发**——`set_lan_control_access_code`
///   与 `reset_lan_control_access_code` 交叉同样成立，不必连点同一个按钮；而这两支都是
///   **本机专属**（`dispatch.rs` 的白名单外用例把两者都列在 LAN 拒绝侧，手机页打不到）。
///   与 `reconcile_stored_code` 那条对账腿无关（单条写命令落在对账窗口里不会装回旧值：
///   对账只在 `disk != installed` 时才落，而文件先落 ⇒ 对账读到的新盘值正是刚装的那枚，
///   最坏是重复装同档）。
///   唯一收口 = 把落盘与装配并进同一趟临界区（或给写码命令上单飞锁）。
///   位置：本段是残余窗口的唯一记录点，`reset_lan_control_access_code` 与 `runtime.rs`
///   的对账腿都只指到这里，✗ 不得各自再抄一份。
/// ✗ 不得为消掉这一窗口新增第二条状态位或第二个写手：档位已由文件承载，
///   再叠一枚标志只是多一处可能与盘上不一致的地方。
/// ✓ 空串（trim 后）= 不需要访问码档：写入**空文件** → 成功再摘内存门禁；非空 = 记住模式。
///   两档口径下「留空」与「文件缺席」同形（`load_at` 把两者都读成无码档），
///   ✗ 不得为清空另开一条删文件的腿——那是第三种档位，界面无从表达。
/// ✓ 非空但未过 `code_store::is_valid_code` ⇒ `bad-argument`，✗ 不得归一 / 不得截断
///   （口径同 `set_lan_control_options` 的端口档：本机请求有用户在等反馈）。
/// ✓ 落盘失败 ⇒ `save-failed` 且内存一律不动（纪律 4：写命令失败腿不得回 `Ok`）。
/// ✓ 未起服务时两档都仍回 `Ok`：磁盘态即生效态，这正是「记住」的语义；
///   ✗ 不得投成 `busy`——那会让用户以为没存上而重输一遍。
///   ⚠ 与 `reset_lan_control_access_code` 的未起服档相反：重置的用户意图是「立刻换掉正在生效的
///   码」，服务没在跑就没有可换的东西，那一档保持既有 `busy` 契约。
/// ✓ 无码腿不判内存切换的结果：拿不到认证器句柄（未起服 / 未装配）时文件已经是空档，
///   下次起服务必然装配成无码档——用户要的「别再问我要码」已经成立，界面无需据此改口。
/// ✗ 码值不进日志 / 不进错误对象，成功腿只记「已记住 / 已改为不需要访问码」。
#[tauri::command(async)]
pub async fn set_lan_control_access_code(
    app: tauri::AppHandle,
    code: String,
) -> Result<String, LanError> {
    let want = code.trim().to_string();
    if want.is_empty() {
        let file = code_store::path();
        let saved = run_blocking(move || code_store::save_at(&file, "")).await;
        if !matches!(saved, Ok(Ok(()))) {
            standard_log!("[cmd] 局域网访问码未能改为不需要访问码");
            return Err(LanError::new("save-failed"));
        }
        if let Some(sup) = app.try_state::<std::sync::Arc<Supervisor>>() {
            sup.set_open();
        }
        standard_log!("[cmd] 局域网访问码已改为不需要访问码");
        return Ok(String::new());
    }
    if !code_store::is_valid_code(&want) {
        return Err(LanError::new("bad-argument"));
    }
    let file = code_store::path();
    let to_save = want.clone();
    let saved = run_blocking(move || code_store::save_at(&file, &to_save)).await;
    if !matches!(saved, Ok(Ok(()))) {
        standard_log!("[cmd] 局域网访问码未能保存");
        return Err(LanError::new("save-failed"));
    }
    if let Some(sup) = app.try_state::<std::sync::Arc<Supervisor>>() {
        sup.set_access_code(want.clone());
    }
    standard_log!("[cmd] 局域网访问码已记住");
    Ok(want)
}

/// 访问码重置（设置页那枚「随机」）：现发一枚随机码 → 落盘记住 → 装进正在运行的认证器并撤销全部会话。
/// ✓ 顺序 = 判装配 → 判运行态 → 发码 → 落盘 → 交内存（后三步的「文件先落、内存后改」判据写在
///   `set_lan_control_access_code`，✗ 本处不抄第二份）。
/// ✓ 未装配 ⇒ `Err(unsupported)`、未起服务 ⇒ `Err(busy)`，且两档都在碰磁盘之前判完——
///   失败腿一个字节都不写（纪律 4：失败路径不得留下成功状态）。两档的既有错误码契约不变
///   （验收脚本 `tools/local/verify-lan-routes.mjs` 的 R8–R10 依赖它）。
/// 依据：「重置」只有一档语义 = 换一枚**记住**的码。✗ 不得写成「文件已存在才原位覆写」——无码档
///   点一次重置就会得到「内存里有码、盘上没码」的分裂态，界面按盘上的空串说「不需要访问码」，
///   重启后门却又自动松开。
/// ✓ 随机源发不出码 ⇒ `Err(busy)` 且磁盘与内存都不动：既有码与既有会话都还在生效，
///   ✗ 不得把「发不出新码」报成重置已完成。
/// ⚠ 判完运行态到装码之间服务被关掉：文件已是新码 ⇒ 下次起服生效，与界面读数一致，
///   本命令仍回 `Ok`（磁盘态就是档位，那一趟没有失败可报）。
/// ✗ 访问码 / CSRF / 会话 token 一律不进错误对象、日志与事件载荷（成功腿只回传给调用方）。
#[tauri::command(async)]
pub async fn reset_lan_control_access_code(app: tauri::AppHandle) -> Result<String, LanError> {
    let Some(sup) = app.try_state::<std::sync::Arc<Supervisor>>() else {
        return Err(LanError::new("unsupported"));
    };
    if sup.status().phase != LanPhase::Running {
        return Err(LanError::new("busy"));
    }
    let Some(fresh) = auth::new_access_code() else {
        return Err(LanError::new("busy"));
    };
    let file = code_store::path();
    let to_write = fresh.clone();
    let saved = run_blocking(move || code_store::save_at(&file, &to_write)).await;
    if !matches!(saved, Ok(Ok(()))) {
        standard_log!("[cmd] 局域网访问码重置未能写入新码");
        return Err(LanError::new("save-failed"));
    }
    sup.set_access_code(fresh.clone());
    standard_log!("[cmd] 局域网访问码已重置");
    Ok(fresh)
}

// ── 投播接收（本机管理面）──────────────────────────────

use crate::dlna::model::{make_error, DlnaError, DlnaOptions, DlnaStatus};
use crate::dlna::mpv_install;
use crate::dlna::runtime::{self as dlna_runtime, ProbeResult, Supervisor as DlnaSupervisor};

/// 投播状态读取：设置页状态卡首屏与 `dlna-status-changed` 事件的兜底刷新共用。
/// ✓ 纯内存读 ⇒ 允许同步命令（口径同 `get_lan_control_status`）：`Supervisor::status` 锁内
///   只克隆状态字段，不碰 Win32 / 磁盘 / await，不属纪律 6 的主线程重活；
///   ✗ 不得据此推成「投播命令一律同步」——下面的探测腿含进程创建。
/// ✓ 未装配（`dlna::install` 未跑）时返回 `stopped_status(desired)`，✗ 不得报错、更
///   ✗ 不得 panic——装配失败态设置页也要渲染「未开启」；`desired` 与装配腿同源
///   （`crate::dlna::desired_from_config`）。
/// 位置：前端调用点无实参（`dist/scripts/settings-dlna.js` 的 `invoke("get_dlna_status")`），
///   `app` 由宏注入，不属前端可见参数。
#[tauri::command]
pub fn get_dlna_status(app: tauri::AppHandle) -> DlnaStatus {
    if let Some(sup) = app.try_state::<std::sync::Arc<DlnaSupervisor>>() {
        return sup.status();
    }
    let desired = crate::dlna::desired_from_config();
    dlna_runtime::stopped_status(desired.enabled)
}

/// 投播五字段的唯一写入口：把意图交给 actor 队列，返回值是落定后的整份状态。
/// ✓ 命令层不写 `CONFIG`、也不碰网络：落盘唯一发生在 actor 的落账腿
///   （`AppSink::persist_options` / `AppSink::commit_intent`），命令层再写一份就是第二处
///   写入口 ⇒「绑定失败但配置已改」的分裂态（纪律 4）。
/// ✓ 形参名 `opts` 是 wire 契约：tauri 按**形参名**取 invoke 载荷的键，改名即让前端
///   整包反序列化失败（对账单测见 `dlna_admin_section_keeps_the_dist_wire_names`）。
/// ✗ 不得在本函数再包一层 `tokio::time::timeout`：`Supervisor::apply` 的 `request` 腿已含
///   通道 + oneshot + `limits::COMMAND_TIMEOUT_MS` 一档超时（第二份超时口径必改一半）。
/// 依据：失败启动也回 `Ok(status)`（失败信息在 `phase` / `error` 里，界面按 phase 分流），
///   `Err` 只留给「请求本身没被处理」那一档；未装配时没有 actor 承接意图，回失败而不是
///   假装成功。
#[tauri::command(async)]
pub async fn set_dlna_options(
    app: tauri::AppHandle,
    opts: DlnaOptions,
) -> Result<DlnaStatus, DlnaError> {
    let Some(sup) = app.try_state::<std::sync::Arc<DlnaSupervisor>>() else {
        return Err(make_error("start-failed"));
    };
    sup.apply(opts).await
}

/// mpv 探测：设置页「自动检测」按钮的数据源，返回定位结果与版本号（三字段恒给出）。
/// ✓ 必须是 async 命令并把探测交给 `spawn_blocking`：探测含文件枚举与 `mpv --version` 的
///   进程创建（架构纪律 6），同步命令会在主线程上等它。
/// ✓ 命令层 ✗ 摸网络、✗ 不写配置：探到的路径只回给界面显示，是否采用由用户点「保存」经
///   `set_dlna_options` 落定（前端判据「探到不回填」）。
/// 依据：`run_blocking` 的 Err 臂是 `JoinError`（阻塞任务被取消 / panic），探测未跑完 ⇒
///   落「没探到」那一档，✗ 不得为它报错——那不是命令失败，而是界面要渲染的一种正常状态。
/// 位置：`runtime::probe_mpv` 的唯一跨层调用点。
#[tauri::command(async)]
pub async fn probe_dlna_mpv(path: String) -> ProbeResult {
    match run_blocking(move || dlna_runtime::probe_mpv(&path)).await {
        Ok(res) => res,
        Err(_) => ProbeResult {
            found: false,
            path: String::new(),
            version: String::new(),
        },
    }
}

/// mpv 快速安装：下载 → 解压 → 验货 → 收编 → 回写整腿，成功回安装后的探测结果，
///   失败回六枚 `install-*` 之一的本地化错误（码表见 `dlna::model::ERROR_CODES`）。
/// ✓ 必须是 async 命令：整腿含进程创建与文件 I/O（架构纪律 6），同步命令会在主线程上等它。
/// ✓ 未装配 supervisor（`dlna::install` 未跑）时回 `make_error("start-failed")`，取 supervisor
///   的口径逐字同 `set_dlna_options` 的 `try_state::<Arc<DlnaSupervisor>>` 先例。
/// 依据：装配失败时没有 actor 承接配置回写，回 `Ok` 就是「界面说装好了而盘上仍是旧路径」
///   的分裂态；`start-failed` 已在码表在册，为「没装配」再造一枚码只会多一处要同步的清单。
/// ✗ 不得在本函数再套 `run_blocking`：流水线内部已把探测腿与安装腿逐段送进 `spawn_blocking`，
///   两层包装只会把 panic / 取消的归属拆到两处。
/// ✗ 不得在本函数构造 `AppSink::Live` 广播进度：进度出口是 `Supervisor` 自持的 sink，
///   开第二条 emit 通道必然与它时序不一致（`install` 只收 `&Supervisor` 就是这个理由）。
/// 位置：本命令是 `dlna::mpv_install::install` 的唯一生产消费点。
#[tauri::command(async)]
pub async fn install_dlna_mpv(app: tauri::AppHandle) -> Result<ProbeResult, DlnaError> {
    let Some(sup) = app.try_state::<std::sync::Arc<DlnaSupervisor>>() else {
        return Err(make_error("start-failed"));
    };
    mpv_install::install(&sup).await
}

#[cfg(test)]
mod tests {
    use super::{
        devices_for_taskbar_with, get_locale_pack, guard_dlna_fields, guard_lan_fields,
        is_allowed_open_url, parsed_pack, pinned_taskbar_entry, resolve_pin_key_by_name,
        rollback_device_shortcut, try_toggle_pinned_taskbar_device, try_toggle_tray_device,
        PINNED_TASKBAR_LIMIT, TRAY_DEVICE_LIMIT,
    };
    use crate::config::{matches_pinned_taskbar, Config, DeviceShortcut, PinnedDevice};
    use crate::dlna::model::DEFAULT_DLNA_PORT;
    use crate::i18n::{self, Locale};
    use crate::lan_control::model::DEFAULT_LAN_PORT;

    /// 判据：整包解析缓存按语言分持、不按调用次序——两语言槽必须各是各的（共槽 = 切语言后
    ///   仍取旧语言的包），且 `get_locale_pack` 跟随 `current()`（测试期无人改 `CURRENT`，
    ///   编译期默认 en-US）。
    /// 依据：本仓测试纪律禁止为测试改写 `CURRENT` 全局（`i18n::t_in` 头判据：并行用例会
    ///   互翻语言），故「切换即时生效」拆成两个机械点合盖：「槽位按 `Locale` 分持」+
    ///   「选择器每次现读」；`set` 本身是 `AtomicU8::store`，归 `i18n` 结构评审兜。
    /// 可证伪：把 `parsed_pack` 两槽合成一枚（后取的语言返回先填的缓存）⇒ `assert_ne!`
    ///   转红；把 `get_locale_pack` 的语言参数写死 zh-CN ⇒ 「locale 字面 = en-US」与
    ///   「strings = 英文包」两条同批转红。⚠ 方向性只到此为止：写死 `EnUs` 与编译期默认值
    ///   同形，这两条测不到；那一向靠「选择器每次现读」的行结构（`current()` 就在函数第一
    ///   行）与「测试期禁翻 `CURRENT`」的纪律兜，✗ 不得声称「写死任一语言即红」。
    #[test]
    fn pack_cache_is_per_locale_not_call_ordered() {
        let zh = parsed_pack(Locale::ZhCn);
        let en = parsed_pack(Locale::EnUs);
        // 身份键选 `app.name`：两包该键取值不同（双包对账表核实）。
        assert!(zh.get("app.name").is_some() && en.get("app.name").is_some());
        assert_ne!(
            zh.get("app.name"),
            en.get("app.name"),
            "两枚语言槽共用了同一份解析结果"
        );
        let raw_zh: serde_json::Value =
            serde_json::from_str(i18n::raw_pack(Locale::ZhCn)).expect("内嵌包必须是合法 JSON");
        assert_eq!(zh, &raw_zh, "缓存内容必须等于包原文");
        let got = get_locale_pack();
        assert_eq!(
            got.locale, "en-US",
            "选择器必须跟随 current()（编译期默认 en-US）"
        );
        assert_eq!(&got.strings, en);
    }

    /// 可证伪：聚合的保留规则滤掉了手机（无电量、无输出端点、未钉住），
    /// 回落到原始设备列表必须能解析出身份键。删掉 `resolve_pin_key_by_name`
    /// 里的 `or_else` 分支，本测试立刻转红（这正是报障的「未找到设备」路径）。
    #[test]
    fn pin_name_resolution_falls_back_to_the_raw_device_list() {
        let grouped: Vec<crate::device_identity::PhysicalDevice> = vec![];
        let phone = crate::device::Device {
            name: "一天的Xiaomi 17".to_string(),
            dt: crate::device::DevType::Other,
            status: "OK".to_string(),
            battery: None,
            device_id: None,
            device_key: Some("c:phone-container".to_string()),
            is_bluetooth: true,
            is_wireless_24g: false,
            wireless_24g_kind: None,
            is_connected: true,
            is_ble: false,
            is_phone: false,
        };
        assert_eq!(
            resolve_pin_key_by_name(&grouped, &[phone], "一天的Xiaomi 17").as_deref(),
            Some("c:phone-container")
        );
    }

    /// 聚合结果仍排在回落之前：已能从聚合解析出的设备不得改走原始列表
    /// （回归项——既有设备的行为零变化）。
    #[test]
    fn pin_name_resolution_prefers_the_grouped_key() {
        let grouped = vec![crate::device_identity::PhysicalDevice {
            key: "c:grouped".to_string(),
            name: "Orochi V2".to_string(),
            battery: Some(80),
            audio_device_id: None,
            volume: None,
            is_muted: None,
            is_default: None,
            audio_endpoint_name: None,
            audio_kind: crate::device_identity::AudioKind::Pointer,
            categories: vec![],
            node_count: 1,
            connected: true,
            conn: crate::device_identity::ConnKind::Unknown,
            pinned: false,
        }];
        let raw = crate::device::Device {
            name: "Orochi V2".to_string(),
            dt: crate::device::DevType::Usb,
            status: "OK".to_string(),
            battery: Some(80),
            device_id: None,
            device_key: Some("c:raw".to_string()),
            is_bluetooth: false,
            is_wireless_24g: true,
            wireless_24g_kind: Some(crate::device::Wireless24gKind::Mouse),
            is_connected: true,
            is_ble: false,
            is_phone: false,
        };
        assert_eq!(
            resolve_pin_key_by_name(&grouped, &[raw], "Orochi V2").as_deref(),
            Some("c:grouped")
        );
    }

    /// 两边都找不到 ⇒ `None`（命令层据此报「未找到设备」，不许静默成功）。
    #[test]
    fn pin_name_resolution_is_none_when_the_device_is_absent_everywhere() {
        let grouped: Vec<crate::device_identity::PhysicalDevice> = vec![];
        let raw = crate::device::Device {
            name: "Orochi V2".to_string(),
            dt: crate::device::DevType::Usb,
            status: "OK".to_string(),
            battery: None,
            device_id: None,
            device_key: None,
            is_bluetooth: false,
            is_wireless_24g: false,
            wireless_24g_kind: None,
            is_connected: false,
            is_ble: false,
            is_phone: false,
        };
        assert_eq!(
            resolve_pin_key_by_name(&grouped, std::slice::from_ref(&raw), "不存在的设备"),
            None
        );
        assert_eq!(
            resolve_pin_key_by_name(&grouped, std::slice::from_ref(&raw), "Orochi V2"),
            None,
            "原始行没有 device_key ⇒ 同样解析不出"
        );
    }

    /// ✓ 设置页「任务栏组件」清单的 `name` 必须与**任务栏窗口 tooltip 逐字一致**
    /// ⇒ 走同一个 `resolved_display_name`。
    ///
    /// ✗ 可证伪：把 `pinned_taskbar_entry` 里的 `resolved_display_name(...)` 退回
    ///   `d.name.clone()`，本测试立刻转红（用户在设置页看到旧名、任务栏是新名）。
    #[test]
    fn pinned_taskbar_entry_uses_the_resolved_display_name() {
        let d = crate::device_identity::PhysicalDevice {
            key: "c:abc".to_string(),
            name: "小爱音箱-9205".to_string(),
            battery: Some(50),
            audio_device_id: None,
            volume: None,
            is_muted: None,
            is_default: None,
            audio_endpoint_name: None,
            audio_kind: crate::device_identity::AudioKind::Pointer,
            categories: vec![],
            node_count: 1,
            connected: true,
            conn: crate::device_identity::ConnKind::Unknown,
            pinned: true,
        };
        let mut cfg = Config::default();
        cfg.device_names
            .insert("小爱音箱-9205".to_string(), "我的音箱".to_string());
        let no_pins: Vec<PinnedDevice> = vec![];

        let e = pinned_taskbar_entry(&d, &[], &no_pins, &cfg);
        assert_eq!(e.name, "我的音箱", "全局改名必须生效（设置页不能显示旧名）");
        // ⚠ 身份判据不受别名影响：`fallback` 仍按**原始名**的短名算
        assert_eq!(e.fallback, "n:小爱音箱-9205");
        assert_eq!(e.key, "c:abc");
    }

    /// 固定项自带 `alias` 优先级**高于**全局改名（与任务栏 tooltip 同序）。
    #[test]
    fn pinned_taskbar_entry_prefers_pinned_alias() {
        let d = crate::device_identity::PhysicalDevice {
            key: "c:abc".to_string(),
            name: "小爱音箱-9205".to_string(),
            battery: None,
            audio_device_id: None,
            volume: None,
            is_muted: None,
            is_default: None,
            audio_endpoint_name: None,
            audio_kind: crate::device_identity::AudioKind::Pointer,
            categories: vec![],
            node_count: 1,
            connected: true,
            conn: crate::device_identity::ConnKind::Unknown,
            pinned: true,
        };
        let mut cfg = Config::default();
        cfg.device_names
            .insert("小爱音箱-9205".to_string(), "全局名".to_string());
        let pins = vec![PinnedDevice {
            key: "c:abc".to_string(),
            fallback: Some("n:小爱音箱-9205".to_string()),
            alias: Some("固定项别名".to_string()),
        }];

        assert_eq!(
            pinned_taskbar_entry(&d, &[], &pins, &cfg).name,
            "固定项别名"
        );
    }

    /// 可证伪单测：`open_url` 只放行白名单协议。
    ///
    /// 修复前 `open_url` 直接把任意字符串交给 `ShellExecuteW`，没有这层判据；
    /// 本测试锁定「前端唯一触达系统执行的入口不得被用作本地落地原语」这一性质。
    #[test]
    fn open_url_rejects_non_whitelisted_schemes() {
        for ok in [
            "https://github.com/oneday5799/PeriTray",
            "http://127.0.0.1:8080/x",
            "ms-settings:sound-defaultoutputproperties",
            "ms-windows-store://pdp/?productid=X",
        ] {
            assert!(is_allowed_open_url(ok), "白名单协议应放行: {ok}");
        }

        for bad in [
            "file:///C:/Windows/System32/calc.exe",
            "javascript:alert(1)",
            "data:text/html,<script>alert(1)</script>",
            "vbscript:msgbox(1)",
            "ftp://example.com/x",
            r"C:/Windows/System32/calc.exe",
            r"\\server\share\payload.exe",
            "shell:startup",
            "",
        ] {
            assert!(!is_allowed_open_url(bad), "非白名单协议必须拒绝: {bad}");
        }
    }

    // ── 注册失败后的回滚 ──────────────────────────────

    fn entry(name: &str, shortcut: Option<&str>) -> DeviceShortcut {
        DeviceShortcut {
            name: name.to_string(),
            shortcut: shortcut.map(|s| s.to_string()),
        }
    }

    /// 改动前**已有**该设备 ⇒ 回滚必须还原成旧值（含旧 name），而不是删掉或留新值。
    ///
    /// 这正是「用户把一个能用的键改成被其他程序占用的键」时走的分支：
    /// 不回滚的话配置里留着不可用的新键，界面显示已设置、按键却无反应。
    #[test]
    fn rollback_restores_previous_shortcut() {
        let mut c = Config::default();
        c.device_shortcuts
            .insert("dev-1".to_string(), entry("新名字", Some("Ctrl+Alt+KeyJ")));

        rollback_device_shortcut(
            &mut c,
            "dev-1",
            Some(entry("旧名字", Some("Ctrl+Alt+KeyK"))),
        );

        let got = c.device_shortcuts.get("dev-1").expect("设备记录必须还在");
        assert_eq!(
            got.shortcut.as_deref(),
            Some("Ctrl+Alt+KeyK"),
            "必须还原旧键"
        );
        assert_eq!(
            got.name, "旧名字",
            "name 也要一起还原（改动是整条记录级的）"
        );
    }

    /// 改动前**没有**该设备 ⇒ 回滚必须把整条记录删掉，不能留 `shortcut: None` 的空壳
    /// （空壳会让设备出现在「已配置快捷键」列表里，用户会以为它配置过）。
    #[test]
    fn rollback_removes_newly_created_entry() {
        let mut c = Config::default();
        c.device_shortcuts.insert(
            "dev-2".to_string(),
            entry("探针设备", Some("Ctrl+Alt+KeyJ")),
        );

        rollback_device_shortcut(&mut c, "dev-2", None);

        assert!(
            !c.device_shortcuts.contains_key("dev-2"),
            "新建的设备在回滚后必须整条消失，而不是留下空壳"
        );
    }

    /// 可证伪单测：`try_toggle_tray_device` 的**上限拒绝**必须
    /// ① 返回 `Err`，且 ② **不写入**（列表长度不变）。
    ///
    /// 修复前「检查」与「写入」在两次独立加锁里（中间还夹一次 `run_blocking`
    /// 线程切换），并发连点可击穿上限；抽成「只接 `&mut Config` 的单函数」后，
    /// 两条语义被同一个函数体锁死，本用例才有确定的判据可断言。
    ///
    /// 断言 `len` 而不只是返回值是关键：只断言 `Err` 的话，
    /// 「先写进去再报错」这种半吊子实现也会通过。
    #[test]
    fn tray_device_limit_rejects_without_writing() {
        let mut c = Config {
            tray_devices: (0..TRAY_DEVICE_LIMIT)
                .map(|i| format!("已满-{i}"))
                .collect(),
            ..Default::default()
        };

        let err = try_toggle_tray_device(&mut c, "第 N+1 个");

        assert!(err.is_err(), "已达上限时必须拒绝");
        assert_eq!(
            c.tray_devices.len(),
            TRAY_DEVICE_LIMIT,
            "被拒绝的请求不得写进列表，否则上限保护形同虚设"
        );
        assert!(
            !c.tray_devices.iter().any(|v| v == "第 N+1 个"),
            "被拒绝的设备名不得出现在列表中"
        );
    }

    /// 上限判据的**另一侧**：差一个到上限时仍应放行并写入。
    ///
    /// 与上一用例成对——只测「拒绝」的话，一个「永远拒绝」的实现也能通过。
    #[test]
    fn tray_device_limit_allows_when_one_below() {
        let mut c = Config {
            tray_devices: (0..TRAY_DEVICE_LIMIT - 1)
                .map(|i| format!("未满-{i}"))
                .collect(),
            ..Default::default()
        };

        let res = try_toggle_tray_device(&mut c, "最后一个名额");

        assert!(res.is_ok(), "未达上限时必须放行: {res:?}");
        assert_eq!(
            c.tray_devices.len(),
            TRAY_DEVICE_LIMIT,
            "放行后应恰好达到上限"
        );
        assert!(c.tray_devices.iter().any(|v| v == "最后一个名额"));
    }

    /// 已在列表中 ⇒ 移除，且**移除不受上限约束**。
    ///
    /// 「已达上限时移除已有项」是必须放行的路径——否则用户会卡在满员状态：
    /// 想加新的加不进，想先删一个又因「已达上限」被拒。
    #[test]
    fn tray_device_toggle_removes_existing_even_at_limit() {
        let mut c = Config {
            tray_devices: (0..TRAY_DEVICE_LIMIT)
                .map(|i| format!("已满-{i}"))
                .collect(),
            ..Default::default()
        };

        let res = try_toggle_tray_device(&mut c, "已满-0");

        assert!(res.is_ok(), "移除已有项不得被上限拦截: {res:?}");
        assert_eq!(
            c.tray_devices.len(),
            TRAY_DEVICE_LIMIT - 1,
            "移除后应少一个"
        );
        assert!(!c.tray_devices.iter().any(|v| v == "已满-0"));
    }

    // ── pin（任务栏固定显示）的写入路径 ──────────────────────
    //
    // 这一组的重点不是「能加能删」，而是**切换侧与显示侧必须同源**：
    // 两侧判据一旦分叉，「取消固定」会静默变成「又插一条」（界面纹丝不动），
    // 这是本组用例存在的唯一理由。

    fn pin(key: &str, fallback: Option<&str>) -> PinnedDevice {
        PinnedDevice {
            key: key.to_string(),
            fallback: fallback.map(|s| s.to_string()),
            alias: None,
        }
    }

    /// 基本往返：未固定 ⇒ 加入一条（三个字段逐字落盘）；再切一次 ⇒ 移除。
    ///
    /// 断言整条 `PinnedDevice` 而不只是长度：只断言长度的话，
    /// 「`fallback` / `alias` 被丢掉」这种实现照样通过 —— 而那正是**换机/重装驱动后
    /// pin 静默失联**的成因。
    #[test]
    fn pinned_toggle_adds_then_removes() {
        let mut c = Config::default();

        try_toggle_pinned_taskbar_device(&mut c, "c:aaa", Some("n:我的耳机"), Some("耳机"))
            .expect("首次切换应加入");

        assert_eq!(
            c.pinned_taskbar_devices,
            vec![PinnedDevice {
                key: "c:aaa".to_string(),
                fallback: Some("n:我的耳机".to_string()),
                alias: Some("耳机".to_string()),
            }],
            "三个字段都必须原样落盘，丢一个都会让兜底匹配或占位名失效"
        );

        try_toggle_pinned_taskbar_device(&mut c, "c:aaa", Some("n:我的耳机"), Some("耳机"))
            .expect("再次切换应移除");

        assert!(
            c.pinned_taskbar_devices.is_empty(),
            "第二次切换必须把条目删掉，实际: {:?}",
            c.pinned_taskbar_devices
        );
    }

    /// ✓ 核心判据：**切换是显示的逆运算**。
    ///
    /// 对每种初始状态断言 `matches_pinned_taskbar` 在切换前后**必须翻转**。
    /// 这条不成立时的表现极具欺骗性：界面显示「已固定」，用户点「取消固定」，
    /// 由于判据分叉走成了新增分支 ⇒ 界面**毫无变化**（且每点一次多一条，很快撞上限）。
    ///
    /// 可证伪：把 `try_toggle_pinned_taskbar_device` 的匹配换成「只比 `key`」⇒
    /// 第 3、5 条（仅靠 `fallback` 命中）立刻转红；把 `retain` 换成
    /// 「只删第一条」⇒ 第 4 条转红。
    #[test]
    fn pinned_toggle_is_the_inverse_of_the_display_predicate() {
        let cases: Vec<(Vec<PinnedDevice>, &str, Option<&str>)> = vec![
            // ① 空表、完全不命中 ⇒ 加入
            (vec![], "c:aaa", Some("n:耳机")),
            // ② 精确身份命中（同容器）⇒ 取消
            (vec![pin("c:aaa", Some("n:耳机"))], "c:aaa", Some("n:耳机")),
            // ③ **仅靠 fallback 命中**（容器换过，表里是旧容器键）⇒ 取消
            (vec![pin("c:old", Some("n:耳机"))], "c:new", Some("n:耳机")),
            // ④ 两条都命中（新旧键并存）⇒ 必须一次删净
            (
                vec![pin("c:old", Some("n:耳机")), pin("c:new", Some("n:耳机"))],
                "c:new",
                Some("n:耳机"),
            ),
            // ⑤ 表里有别的设备的固定项 ⇒ 不命中，走新增
            (vec![pin("c:aaa", None)], "c:bbb", Some("n:耳机")),
        ];

        for (list, key, fallback) in cases {
            let mut c = Config {
                pinned_taskbar_devices: list,
                ..Default::default()
            };
            let before = matches_pinned_taskbar(&c.pinned_taskbar_devices, key, fallback);

            try_toggle_pinned_taskbar_device(&mut c, key, fallback, None)
                .unwrap_or_else(|e| panic!("切换不应失败: key={key} err={e}"));

            let after = matches_pinned_taskbar(&c.pinned_taskbar_devices, key, fallback);
            assert_ne!(
                before, after,
                "切换后「是否已固定」必须翻转: key={key} fallback={fallback:?} \
                 before={before} after={after} list={:?}",
                c.pinned_taskbar_devices
            );
        }
    }

    /// ✓ 取消固定必须删掉**全部**命中项。
    ///
    /// 只删第一条的话，删完仍被下一条命中 ⇒ 界面**依旧显示已固定** ⇒ 用户再点一次，
    /// 此时 `key` 已不在表里，于是走了「新增」分支 ⇒ 条目数不减反增，
    /// **卡在「怎么点都取消不掉」**。这正是「检查与写入分离」在匹配层的翻版。
    #[test]
    fn pinned_toggle_removes_every_matching_entry() {
        let mut c = Config {
            pinned_taskbar_devices: vec![
                pin("c:old", Some("n:我的耳机")), // 容器换过，旧键仍留在表里
                pin("c:new", Some("n:我的耳机")),
            ],
            ..Default::default()
        };

        try_toggle_pinned_taskbar_device(&mut c, "c:new", Some("n:我的耳机"), None)
            .expect("取消固定不应失败");

        assert!(
            c.pinned_taskbar_devices.is_empty(),
            "必须一次删净，否则用户点一次状态不翻转、再点一次反而多一条。实际: {:?}",
            c.pinned_taskbar_devices
        );
    }

    /// ⚠ **已知语义**（兜底键的固有代价，不是缺陷）：两台**同名**设备共享 `fallback`
    /// 时，固定其中一台会让另一台**也显示为已固定**（显示侧本就是如此），取消时也一并
    /// 取消。本用例把它钉死，避免以后有人以为这是 bug 而在**切换侧单方面**改判据 ——
    /// 那样只会让显示与切换分叉（见上一个用例的失败模式）。
    ///
    /// 真要消掉这个语义，得从**存储层**动手（例如容器键稳定的设备不再存名称兜底），
    /// 而不是在切换侧特判。
    #[test]
    fn pinned_toggle_flips_shared_fallback_entry() {
        let mut c = Config::default();
        try_toggle_pinned_taskbar_device(&mut c, "c:headset-a", Some("n:WH-1000XM4"), None)
            .expect("固定 A 应成功");

        // B 与 A 同名 ⇒ 显示侧认为 B 也已固定（本用例的前提）
        assert!(
            matches_pinned_taskbar(
                &c.pinned_taskbar_devices,
                "c:headset-b",
                Some("n:WH-1000XM4")
            ),
            "前提：同名设备的兜底键应当命中"
        );

        try_toggle_pinned_taskbar_device(&mut c, "c:headset-b", Some("n:WH-1000XM4"), None)
            .expect("对 B 切换应走取消分支");

        assert!(
            c.pinned_taskbar_devices.is_empty(),
            "不得为 B 再插一条（那会让表里出现两条同名项），实际: {:?}",
            c.pinned_taskbar_devices
        );
    }

    /// 上限拒绝必须 ① 返回 `Err` 且 ② **不写入**。
    ///
    /// 断言长度而不只是返回值是关键：只断言 `Err` 的话，「先写进去再报错」
    /// 这种半吊子实现也会通过（与 `tray_device_limit_rejects_without_writing` 同款理由）。
    #[test]
    fn pinned_limit_rejects_without_writing() {
        let mut c = Config {
            pinned_taskbar_devices: (0..PINNED_TASKBAR_LIMIT)
                .map(|i| pin(&format!("c:full-{i}"), None))
                .collect(),
            ..Default::default()
        };

        let err = try_toggle_pinned_taskbar_device(&mut c, "c:第N+1个", None, None);

        assert!(err.is_err(), "已达上限时必须拒绝");
        assert_eq!(
            c.pinned_taskbar_devices.len(),
            PINNED_TASKBAR_LIMIT,
            "被拒绝的请求不得写进列表，否则上限保护形同虚设"
        );
    }

    /// 上限判据的另一侧：差一个到上限时仍应放行并写入。
    ///
    /// 与上一用例成对 —— 只测「拒绝」的话，一个「永远拒绝」的实现也能通过。
    #[test]
    fn pinned_limit_allows_when_one_below() {
        let mut c = Config {
            pinned_taskbar_devices: (0..PINNED_TASKBAR_LIMIT - 1)
                .map(|i| pin(&format!("c:below-{i}"), None))
                .collect(),
            ..Default::default()
        };

        let res = try_toggle_pinned_taskbar_device(&mut c, "c:最后一个名额", None, None);

        assert!(res.is_ok(), "未达上限时必须放行: {res:?}");
        assert_eq!(c.pinned_taskbar_devices.len(), PINNED_TASKBAR_LIMIT);
    }

    /// 已达上限时**取消**已有项必须放行。
    ///
    /// 否则用户会卡在满员状态：想加新的加不进，想先删一个又因「已达上限」被拒。
    #[test]
    fn pinned_removal_is_not_blocked_by_limit() {
        let mut c = Config {
            pinned_taskbar_devices: (0..PINNED_TASKBAR_LIMIT)
                .map(|i| pin(&format!("c:full-{i}"), None))
                .collect(),
            ..Default::default()
        };

        let res = try_toggle_pinned_taskbar_device(&mut c, "c:full-0", None, None);

        assert!(res.is_ok(), "移除已有项不得被上限拦截: {res:?}");
        assert_eq!(c.pinned_taskbar_devices.len(), PINNED_TASKBAR_LIMIT - 1);
    }

    /// 空白字段归一化 + 空键拒绝。
    ///
    /// 三件事：① `""` / 纯空格不得被存成 `Some("")`（那是「看着有值、实则永不命中」
    /// 的字段，排查时极具误导性）；② `alias` 前后空白要剪掉；③ **空键直接拒绝** ——
    /// 空键会变成一条永远匹配不上任何设备的幽灵固定项，前端却会为它渲染一行
    /// 永久置灰的占位，用户既看不出它是什么、也只能原样再切一次才删得掉。
    #[test]
    fn pinned_toggle_normalizes_blank_fields_and_rejects_blank_key() {
        let mut c = Config::default();

        try_toggle_pinned_taskbar_device(&mut c, "c:aaa", Some("   "), Some("  耳机  "))
            .expect("空兜底不算错误，应被归一化为 None");

        assert_eq!(
            c.pinned_taskbar_devices,
            vec![PinnedDevice {
                key: "c:aaa".to_string(),
                fallback: None,
                alias: Some("耳机".to_string()),
            }],
            "空兜底必须存成 None；别名必须剪掉前后空白"
        );

        let mut c = Config::default();
        let err = try_toggle_pinned_taskbar_device(&mut c, "  ", Some("n:x"), None);
        assert!(err.is_err(), "空键必须被拒绝");
        assert!(
            c.pinned_taskbar_devices.is_empty(),
            "被拒绝的空键不得写进列表，否则会留下永不命中的幽灵条目"
        );
    }

    // ── 任务栏设备侧取数：缓存为空必须自愈（默认配置下缓存恒空）──────

    fn dev(name: &str) -> crate::device::Device {
        crate::device::Device {
            name: name.to_string(),
            dt: crate::device::DevType::Other,
            status: "OK".to_string(),
            battery: Some(50),
            device_id: None,
            device_key: None,
            is_bluetooth: false,
            is_wireless_24g: false,
            wireless_24g_kind: None,
            is_connected: true,
            is_ble: false,
            is_phone: false,
        }
    }

    /// 判据：**缓存为空时必须现查一次**。
    ///
    /// 为什么这条最要紧：`Config::default()` 里 `tray_devices` 为空、
    /// `low_battery_notify` 为 `false`，而 `tray::start_device_watcher` 在这两者皆假时
    /// **整轮 `continue`** ⇒ 设备缓存**恒空**。此时若不现查，任务栏会**静默**丢掉全部
    /// 电量（所有 `battery` 为 `None`，「有电量无音频端点」的鼠标/键盘/手柄整条不出现）。
    ///
    /// 可证伪：把 `devices_for_taskbar_with` 的判据改成 `false`（永不回落）⇒ 本用例转红。
    #[test]
    fn empty_device_cache_falls_back_to_live_query() {
        let mut queried = false;
        let out = devices_for_taskbar_with(Vec::new(), None, Some(10_000), || {
            queried = true;
            Ok(vec![dev("现查到的设备")])
        })
        .expect("回落路径不得失败");
        assert!(
            queried,
            "缓存为空时必须现查一次，否则任务栏会静默丢掉全部电量"
        );
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].name, "现查到的设备");
    }

    /// 反控：**缓存非空时不得重跑 WMI** —— 否则每轮都白付一次全量设备查询。
    ///
    /// 可证伪：把判据改成「永远回落」⇒ 本用例转红。
    #[test]
    fn non_empty_device_cache_does_not_requery() {
        let mut queried = false;
        let out = devices_for_taskbar_with(
            vec![dev("缓存里的设备")],
            Some(500),
            Some(10_000),
            || {
                queried = true;
                Ok(Vec::new())
            },
        )
        .expect("缓存命中路径不得失败");
        assert!(!queried, "缓存非空时不得重跑 WMI");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].name, "缓存里的设备");
    }

    /// ✓ **TTL 判据的核心**：同一个非空缓存，按年龄决定走缓存还是现查。
    ///
    /// 可证伪：把判据里 `age <= max` 改成恒真或恒假 ⇒ 必然有一侧转红。
    #[test]
    fn ttl_decides_between_cache_and_live_query() {
        // ① 够新 ⇒ 命中缓存
        let mut queried = false;
        let out = devices_for_taskbar_with(vec![dev("缓存")], Some(9_999), Some(10_000), || {
            queried = true;
            Ok(Vec::new())
        })
        .expect("命中路径不得失败");
        assert!(!queried, "年龄 9999ms 在 10s 上限内 ⇒ 不得现查");
        assert_eq!(out[0].name, "缓存");

        // ② 刚好等于上限 ⇒ 仍算命中（`<=` 而不是 `<`，边界必须钉住）
        let mut queried = false;
        devices_for_taskbar_with(vec![dev("缓存")], Some(10_000), Some(10_000), || {
            queried = true;
            Ok(Vec::new())
        })
        .expect("边界路径不得失败");
        assert!(!queried, "年龄恰好等于上限应算命中（判据是 `<=`）");

        // ③ 超出一毫秒 ⇒ 必须现查
        let mut queried = false;
        let out = devices_for_taskbar_with(vec![dev("缓存")], Some(10_001), Some(10_000), || {
            queried = true;
            Ok(vec![dev("现查")])
        })
        .expect("过期路径不得失败");
        assert!(queried, "年龄超过上限 ⇒ 必须现查（否则电量永远不更新）");
        assert_eq!(out[0].name, "现查");
    }

    /// ✓ **`force` 必须压过 TTL**：`max_age_ms = None` 时**无论缓存多新**都现查。
    ///
    /// 这条是「设备列表变化 / 蓝牙电量推送 / 30s 心跳」三条路径的正确性前提：
    /// 它们携带的是**新信息**，读一份 1 秒前的缓存就等于丢掉这次推送。
    #[test]
    fn forced_refresh_ignores_a_perfectly_fresh_cache() {
        let mut queried = false;
        let out = devices_for_taskbar_with(vec![dev("缓存")], Some(0), None, || {
            queried = true;
            Ok(vec![dev("现查")])
        })
        .expect("强制路径不得失败");
        assert!(queried, "max_age=None ⇒ 必须现查（否则新信息被缓存吃掉）");
        assert_eq!(out[0].name, "现查");
    }

    /// ✗ **「有时刻但内容为空」不算命中**。
    ///
    /// 这是刻意的：设备可能被用户全部取消固定，此时「查过、确实一台都没有」与
    /// 「还没查过」必须分开。若把空内容也算命中，TTL 会让后者永远成立
    /// ⇒ 表现为「刚装好的设备一直不出现，且没有任何报错」。
    #[test]
    fn empty_content_is_never_a_cache_hit_even_with_a_timestamp() {
        let mut queried = false;
        devices_for_taskbar_with(Vec::new(), Some(0), Some(10_000), || {
            queried = true;
            Ok(vec![dev("现查")])
        })
        .expect("空内容路径不得失败");
        assert!(queried, "空内容必须现查（哪怕带时刻）");
    }

    /// 反控：现查失败必须**原样上报 Err**，不得静默降级成空列表。
    ///
    /// 降级成空列表会把「WMI 不可信」伪装成「任务栏里什么都没有」，
    /// 与本次要修的「静默丢数据」是同一类故障，只是换了个位置。
    #[test]
    fn live_query_failure_is_propagated_not_swallowed() {
        let err = devices_for_taskbar_with(Vec::new(), None, Some(10_000), || {
            Err("WMI 不可信".to_string())
        })
        .expect_err("现查失败必须返回 Err");
        assert_eq!(err, "WMI 不可信");
    }

    /// 判据：整份覆盖路径（base=None）与差异合并路径都要把 LAN 三字段回填成后端真值，
    ///   否则设置页任何一次保存都会把服务关掉（或反过来「以为关了其实还开着」）。
    /// 可证伪：删掉 `guard_lan_fields` 的任一字段回填 ⇒ 对应断言转红；
    ///   回填顺手覆盖非 LAN 字段 ⇒ `auto_start` 断言转红。
    #[test]
    fn update_config_preserves_lan_fields_from_the_backend() {
        let current = Config {
            lan_control_enabled: true,
            lan_control_port: 18000,
            lan_control_interface: "eth-1".into(),
            ..Config::default()
        };
        // 前端送来的整包：LAN 三字段还是页面加载时的旧值（真实场景：加载后从别处开了服务）
        let mut merged = Config {
            lan_control_enabled: false,
            lan_control_port: DEFAULT_LAN_PORT,
            ..Config::default()
        };
        guard_lan_fields(&mut merged, &current);
        assert!(merged.lan_control_enabled);
        assert_eq!(merged.lan_control_port, 18000);
        assert_eq!(merged.lan_control_interface, "eth-1");
        // 另钉一条：非 LAN 字段不受影响（回填不能顺手覆盖用户刚改的开关）
        let mut patch = Config {
            auto_start: true,
            ..Config::default()
        };
        guard_lan_fields(&mut patch, &current);
        assert!(patch.auto_start);
    }

    /// 判据：「局域网控制（本机管理面）」段内（分区线到 `#[cfg(test)]`）不得出现任何配置
    ///   写入口——三字段落盘的唯一实现点是 actor 成功腿的 `AppSink::commit_intent`
    ///   （`lan_control::runtime`），段内任何一处再写一份就是第二处写入口 ⇒
    ///   「绑定失败但配置已改」的分裂态；切片按**整段**而不是单函数，写入口挪到段内
    ///   另四条命令或被调 helper 同样转红。
    /// 依据：命令需要真 `AppHandle`，本仓没有 `tauri::test` 缝 ⇒ 只能钉调用点文本
    ///   （同手法见 `lan_control/events.rs` 的 `listener_callback_body_stays_bounded`）；
    ///   切片起终点按文本定位 = 分区线与其后首个 `#[cfg(test)]`，任一找不到当场 panic 说明原因。
    /// ✗ 不得用行号常量——插一行就静默失焦。
    /// ✗ 不得按用户可见文案定位——文案改词即静默失焦。
    /// ⚠ `save_config` 全仓当前不存在，禁令是「防将来出现」的前瞻项，
    /// ✗ 不是对现存符号的断言。
    /// 可证伪（注入实测）：在段内另一条命令 `get_lan_control_status` 体开头插 `Config`
    ///   字段赋值 `probe.lan_control_port = 0;` 或 `probe.lan_control_interface =
    ///   String::new();` ⇒ 两档分别单独转红（禁令按词命中，切片覆盖全段）。
    #[test]
    fn lan_admin_section_has_no_command_layer_config_write() {
        let src = include_str!("commands.rs");
        let seg_start = src
            .find("// ── 局域网控制（本机管理面）")
            .expect("找不到本机管理面分区线：形状断言的切片起点失效");
        let seg_end = seg_start
            + src[seg_start..]
                .find("#[cfg(test)]")
                .expect("分区之后找不到 #[cfg(test)]：形状断言的切片终点失效");
        let body = &src[seg_start..seg_end];
        for banned in [
            "with_config_mut",
            "save_config",
            "lan_control_enabled =",
            "lan_control_port =",
            "lan_control_interface =",
        ] {
            assert!(
                !body.contains(banned),
                "段内出现禁令串 {banned}：配置落盘只许走 actor 成功腿的 commit_intent"
            );
        }
    }

    /// 判据：整份覆盖路径（base=None）与差异合并路径都要 ✓ 把投播六字段回填成后端真值，
    ///   否则设置页任何一次保存都会把投播服务关掉（或反过来「以为关了其实还开着」）。
    /// 依据：`dlna_uuid` 也在回填之列——✗ 它被页面旧快照覆盖一次等于换了一台设备的 UDN，
    ///   每台控制点的设备列表里多留一条幽灵条目；两域互不越界是各自唯一写入口的前提。
    /// 可证伪：删掉 `guard_dlna_fields` 的任一字段回填 ⇒ 对应断言转红；
    ///   回填越界写 LAN 或 `auto_start` ⇒ 后段三条断言转红；
    ///   反向删掉 `guard_lan_fields` 的 LAN 回填 ⇒ 末段那条转红。
    #[test]
    fn update_config_preserves_dlna_fields_from_the_backend() {
        let current = Config {
            dlna_enabled: true,
            dlna_port: 18100,
            dlna_interface: "eth-2".into(),
            dlna_name: "客厅音箱".into(),
            dlna_mpv_path: "D:\\mpv\\mpv.exe".into(),
            dlna_uuid: "uuid-held".into(),
            lan_control_enabled: true,
            lan_control_port: 18000,
            ..Config::default()
        };
        // 前端送来的整包：投播六字段还是页面加载时的旧值（真实场景：加载后从别处开了服务）
        let mut merged = Config {
            dlna_enabled: false,
            dlna_port: DEFAULT_DLNA_PORT,
            dlna_interface: String::new(),
            dlna_name: "PeriTray".into(),
            dlna_uuid: String::new(),
            ..Config::default()
        };
        guard_dlna_fields(&mut merged, &current);
        assert!(merged.dlna_enabled);
        assert_eq!(merged.dlna_port, 18100);
        assert_eq!(merged.dlna_interface, "eth-2");
        assert_eq!(merged.dlna_name, "客厅音箱");
        assert_eq!(merged.dlna_mpv_path, "D:\\mpv\\mpv.exe");
        assert_eq!(
            merged.dlna_uuid, "uuid-held",
            "UDN 被旧快照覆盖 = 换了一台设备"
        );
        // 两域互不越界：投播回填不得顺手写 LAN 字段与非域开关。
        let mut patch = Config {
            auto_start: true,
            lan_control_enabled: false,
            lan_control_port: DEFAULT_LAN_PORT,
            ..Config::default()
        };
        guard_dlna_fields(&mut patch, &current);
        assert!(patch.auto_start);
        assert!(!patch.lan_control_enabled, "投播回填越界写了 LAN 意图位");
        assert_eq!(patch.lan_control_port, DEFAULT_LAN_PORT);
        // 反向：保存 LAN 域时投播六字段保持前端送来的值（不被 LAN 回填改写）。
        let mut lan_patch = Config {
            dlna_enabled: false,
            dlna_uuid: "uuid-from-page".into(),
            lan_control_enabled: false,
            ..Config::default()
        };
        guard_lan_fields(&mut lan_patch, &current);
        assert!(lan_patch.lan_control_enabled, "LAN 回填未生效");
        assert!(!lan_patch.dlna_enabled);
        assert_eq!(lan_patch.dlna_uuid, "uuid-from-page");
    }

    /// 判据：「投播接收（本机管理面）」段内（分区线到 `#[cfg(test)]`）不得出现任何配置
    ///   写入口——六字段落盘的唯一实现点是 actor 的落账腿（`dlna::runtime::AppSink` 的
    ///   `commit_intent` / `persist_options`），段内任何一处再写一份就是第二处写入口 ⇒
    ///   「绑定失败但配置已改」的分裂态；切片按**整段**而不是单函数，写入口挪到段内
    ///   另三条命令或被调 helper 同样转红。
    /// 依据：命令需要真 `AppHandle`，本仓没有 `tauri::test` 缝 ⇒ 只能钉调用点文本
    ///   （同形态先例见本模块 `lan_admin_section_has_no_command_layer_config_write`）；
    ///   切片起终点按文本定位 = 分区线与其后首个 `#[cfg(test)]`，任一找不到当场 panic 说明原因。
    /// ✗ 不得用行号常量——插一行就静默失焦。
    /// ✗ 不得按用户可见文案定位——文案改词即静默失焦。
    /// ⚠ `save_config` 全仓当前不存在，禁令是「防将来出现」的前瞻项，
    /// ✗ 不是对现存符号的断言。
    /// 可证伪（注入实测）：在段内 `get_dlna_status` 体开头插
    ///   `crate::config::with_config_mut(|c| c.dlna_port = 0);` ⇒ 本用例转红，
    ///   首条命中的禁令串是 `with_config_mut`（禁令表按序取首个命中，一条写句同时踩两条）。
    #[test]
    fn dlna_admin_section_has_no_command_layer_config_write() {
        let src = include_str!("commands.rs");
        let seg_start = src
            .find("// ── 投播接收（本机管理面）")
            .expect("找不到本机管理面分区线：形状断言的切片起点失效");
        let seg_end = seg_start
            + src[seg_start..]
                .find("#[cfg(test)]")
                .expect("分区之后找不到 #[cfg(test)]：形状断言的切片终点失效");
        let body = &src[seg_start..seg_end];
        for banned in [
            "with_config_mut",
            "save_config",
            "dlna_enabled =",
            "dlna_port =",
            "dlna_interface =",
            "dlna_name =",
            "dlna_mpv_path =",
            "dlna_uuid =",
        ] {
            assert!(
                !body.contains(banned),
                "段内出现禁令串 {banned}：配置落盘只许走 actor 的 commit_intent / persist_options"
            );
        }
    }

    /// 判据：设置页与本机 LAN 命令之间的字段名必须逐字同形（snake_case）；远程页面那套
    ///   驼峰（`dispatch.rs` 的参数体）与本面口径相反，✗ 不得互推、也不得据本面改远程面。
    /// 依据：`LanControlOptions` 带 `deny_unknown_fields`，`LanControlOptions` / `LanStatus`
    ///   两个结构都无 `rename_all`（`lan_control::model`）⇒ JS 写成驼峰时命令整体反序列化
    ///   失败、状态字段读成 `undefined`，运行时既不报错也不进闸门（JS 字面量无人比对），
    ///   本用例是这一接缝唯一的机械防线。
    /// ✓ 两个方向都要测：`from_value` 是命令真正走的腿，只测 `to_value` 方向对参数体失明。
    /// 可证伪：给 `LanControlOptions` 加 `#[serde(rename_all = "camelCase")]` ⇒ ①② 同时转红；
    ///   把 `settings-lan.js` 里的 `interface_id` 写成 `interfaceId` ⇒ ④ 转红。
    #[test]
    fn settings_side_options_wire_keeps_snake_case() {
        use crate::lan_control::model::{LanControlOptions, LanStatus};

        // ① snake_case 三字段必须解析成功且逐字段落位
        let ok: LanControlOptions = serde_json::from_value(serde_json::json!({
            "enabled": true,
            "port": 5777,
            "interface_id": "eth-1",
        }))
        .expect("`interface_id` 是本机命令真正接受的字段名");
        assert!(ok.enabled);
        assert_eq!(ok.port, 5777);
        assert_eq!(ok.interface_id, "eth-1");

        // ② 拒绝档：驼峰写法必须失败，✗ 不得为迁就前端把 `deny_unknown_fields` 摘掉
        let camel = serde_json::from_value::<LanControlOptions>(serde_json::json!({
            "enabled": true,
            "port": 5777,
            "interfaceId": "eth-1",
        }));
        assert!(
            camel.is_err(),
            "驼峰键必须被拒：静默忽略会让界面把已选网卡显示成「自动选择」"
        );

        // ③ 回程状态的键名同样保持 snake_case（设置页按名取值）
        let value = serde_json::to_value(LanStatus::stopped(LanControlOptions {
            enabled: true,
            port: 5777,
            interface_id: "eth-1".to_string(),
        }))
        .expect("LanStatus 必须可序列化");
        let map = value.as_object().expect("状态载荷必须是对象");
        assert!(
            map.contains_key("client_count") && !map.contains_key("clientCount"),
            "在线数应读 `client_count`"
        );
        assert_eq!(
            map.get("phase").and_then(|v| v.as_str()),
            Some("stopped"),
            "phase 取小写串，✗ 既不是变体名 `Running` 也不是序号"
        );
        assert_eq!(
            map.get("desired")
                .and_then(|d| d.get("interface_id"))
                .and_then(|v| v.as_str()),
            Some("eth-1"),
            "嵌套的 `desired` 内部字段名不因层级而变"
        );

        // ④ 钉调用点文本：JS 侧的字段名只能从这里对账，浏览器外没有第二个观察者
        let js = include_str!("../dist/scripts/settings-lan.js");
        for banned in ["interfaceId", "clientCount", "prefixLen"] {
            assert!(
                !js.contains(banned),
                "settings-lan.js 出现驼峰字段 {banned}：本机管理面是 snake_case 口径"
            );
        }
        for required in ["interface_id", "client_count", "set_lan_control_options"] {
            assert!(
                js.contains(required),
                "settings-lan.js 未出现应有字段 {required}：对账锚点已失效"
            );
        }
    }

    /// 判据：设置页与投播命令之间的**形参名与字段名**必须逐字同形（snake_case + `opts`），
    ///   两侧任一改动都要同批命中本表。
    /// 依据：`DlnaOptions` 带 `deny_unknown_fields` 且无字段默认值，tauri 又按**Rust 形参名**
    ///   取 invoke 载荷的顶层键 ⇒ JS 写成驼峰、或把形参改成 `options`，命令都会整体反序列化
    ///   失败，而失败只表现为「设置页点了没反应」——浏览器外没有第二个观察者，本用例是这一
    ///   接缝唯一的机械防线（形态同 `settings_side_options_wire_keeps_snake_case`）。
    /// 可证伪：把 `set_dlna_options` 的形参 `opts` 改名 ⇒ ④ 转红；给 `DlnaOptions` 加
    ///   `rename_all = "camelCase"` ⇒ ① 转红；把 `ProbeResult` 字段改名 ⇒ ③ 转红。
    #[test]
    fn dlna_admin_section_keeps_the_dist_wire_names() {
        use crate::dlna::model::{DlnaOptions, DlnaPhase, DlnaStatus};

        // ① 入参：五字段 snake_case 必须解析成功且逐字段落位
        let ok: DlnaOptions = serde_json::from_value(serde_json::json!({
            "enabled": true,
            "port": 17891,
            "interface_id": "eth-1",
            "name": "客厅",
            "mpv_path": "C:\\mpv\\mpv.exe",
        }))
        .expect("`interface_id` / `mpv_path` 是本机命令真正接受的字段名");
        assert_eq!(ok.interface_id, "eth-1");
        assert_eq!(ok.mpv_path, "C:\\mpv\\mpv.exe");

        // ② 拒绝档：驼峰写法必须失败，✗ 不得为迁就前端放宽 `deny_unknown_fields`
        let camel = serde_json::from_value::<DlnaOptions>(serde_json::json!({
            "enabled": true,
            "port": 17891,
            "interfaceId": "eth-1",
            "name": "客厅",
            "mpvPath": "mpv.exe",
        }));
        assert!(
            camel.is_err(),
            "驼峰键必须被拒：静默忽略会让界面把已选网卡显示成「自动」"
        );

        // ③ 回程：状态与探测结果的键名（设置页按名取值，`phase` 取小写串）
        let status = serde_json::to_value(DlnaStatus {
            desired: true,
            phase: DlnaPhase::Stopped,
            generation: 3,
            address: None,
            error: None,
            transport: None,
        })
        .expect("DlnaStatus 必须可序列化");
        let map = status.as_object().expect("状态载荷必须是对象");
        assert_eq!(
            map.get("phase").and_then(|v| v.as_str()),
            Some("stopped"),
            "phase 取小写串，✗ 既不是变体名也不是序号"
        );
        for key in ["desired", "generation", "address", "error", "transport"] {
            assert!(map.contains_key(key), "状态载荷缺字段 {key}");
        }
        let probe = serde_json::to_value(crate::dlna::runtime::ProbeResult {
            found: true,
            path: "C:\\mpv\\mpv.exe".to_string(),
            version: "v0.39".to_string(),
        })
        .expect("ProbeResult 必须可序列化");
        assert_eq!(
            probe.as_object().map(|m| m.len()),
            Some(3),
            "探测结果三字段恒给出：{probe}"
        );

        // ④ 钉调用点文本：JS 侧的形参名与字段名只能从这里对账
        let js = include_str!("../dist/scripts/settings-dlna.js");
        for banned in [
            "interfaceId",
            "mpvPath",
            "invoke(\"set_dlna_options\", { options }",
        ] {
            assert!(
                !js.contains(banned),
                "settings-dlna.js 出现禁令串 {banned}：本机管理面是 snake_case + `opts` 口径"
            );
        }
        for required in [
            "invoke(\"set_dlna_options\", { opts })",
            "invoke(\"probe_dlna_mpv\", { path:",
            "invoke(\"get_dlna_status\")",
            "interface_id",
            "mpv_path",
        ] {
            assert!(
                js.contains(required),
                "settings-dlna.js 未出现应有调用 {required}"
            );
        }
    }

    /// 判据：`set_lan_control_access_code` 的判定表 = 命令层 `bad-argument` 档的期望表，
    ///   长度档 5/6/16/17 与字符档（空格 / `+` / `=` / 非 ASCII）逐格钉死。
    /// 依据：口径本体的数字推导在唯一实现点 `code_store::is_valid_code`，本表不复述推导，
    ///   只钉「命令层引用的就是这一份」——设置页的本地粗筛与此表必须同进同退，
    ///   两侧任一处放宽长度上界都会让另一侧静默拒绝。
    /// 可证伪（注入实测）：把 `is_valid_code` 的上界 16 改成 15 ⇒ 16 字符格转红；
    ///   把字符集放宽成「非空白即可」⇒ 空格 / `+` / `=` 三格转红。
    #[test]
    fn lan_access_code_boundary_table() {
        use crate::lan_control::code_store::is_valid_code;
        let five = "abcde";
        let sixteen = "a-_9".repeat(4);
        let seventeen = format!("{}x", sixteen);
        for code in ["abcdef", "123456", "Ab3_-9", sixteen.as_str()] {
            assert!(is_valid_code(code), "合法码被拒：长度与字符集档位应接受");
        }
        for code in [
            "",
            five,
            seventeen.as_str(),
            "abc def",
            "Ab3+9x",
            "Ab3=9x",
            "访问码abcdef",
        ] {
            assert!(!is_valid_code(code), "越界长度或非法字符应落 bad-argument");
        }
    }

    /// 判据：访问码两条写命令体内一律 **文件先落、内存后改**，记住档的校验先于碰盘，
    ///   重置档的运行态判定先于碰盘；全文件 ✗ 不得再出现删盘的腿。
    ///   ① 记住档：`bad-argument` < `save_at(&file, &to_save)` < `sup.set_access_code(`；
    ///   ② 无码档：`save_at(&file, "")` < `sup.set_open()`；
    ///   ③ 重置档：`LanPhase::Running` < `auth::new_access_code` < `save_at(&file, &to_write)`
    ///     < `sup.set_access_code(`；
    ///   ④ 两支写命令都走 `save_at`，✗ 不得出现 `code_store::delete_at` /
    ///     `update_if_present_at`——两档口径下「撤掉记住」= 写空串，原位覆写会造出
    ///     「内存有码、盘上没码」的分裂态。
    ///   ⑤ 每档「落盘 needle → 交内存 needle」的片段内必须有 ≥1 枚失败出口（三档合计 ≥2）。
    ///     依据：顺序断言只比两处 needle 的先后，把 `if !matches!(saved, Ok(Ok(())))` 整段守卫
    ///     删光后先后关系依然成立 ⇒ 只有顺序锁的批次对「盘没落成也照改内存」完全失明；
    ///     计数按**片段**而不是按函数体总数——记住档之前还有 `bad-argument` 那枚早退，
    ///     按整体数会让「删掉落盘守卫」被无关早退补平。
    /// 依据：命令需要真 `AppHandle` 而本仓没有 `tauri::test` 缝 ⇒ 只能钉调用点文本
    ///   （同手法见本文件 `lan_admin_section_has_no_command_layer_config_write`）；
    ///   判据全文在各函数头注释（唯一实现点），本用例是把那些判据接进机械防线。
    /// ✗ 不得用行号常量——插一行就静默失焦，故按符号名定位再比先后。
    /// 可证伪（注入实测）：把任一腿的落盘挪到内存动作之后 ⇒ 对应那一格转红；把运行态判定
    ///   挪到落盘之后 ⇒ ③ 的第一格转红；给无码腿写回 `delete_at` ⇒ ④ 转红；删掉任一档失败支
    ///   的 `return Err` ⇒ ⑤ 以该档计数为 0 转红（三档一起删也红，消息逐档报计数）。
    #[test]
    fn access_code_commands_land_file_before_memory() {
        let src = include_str!("commands.rs");
        let at = |body: &str, needle: &str| -> usize {
            body.find(needle)
                .unwrap_or_else(|| panic!("命令体内找不到 {needle}：接线已挪走，顺序断言失去意义"))
        };
        // ✓ 按「函数头 → 首个顶格右花括号」切一支函数体：按下一支函数名切会把后一支的文档注释
        //   一起卷进来（那些注释里会出现被断言的符号名，判定就不是在测这一支了）。
        let one = |head: &str| -> &str {
            let start = at(src, head);
            let end = start
                + src[start..]
                    .find("\n}")
                    .unwrap_or_else(|| panic!("{head} 找不到函数结尾：形状断言失焦"));
            &src[start..end]
        };
        let set = one("pub async fn set_lan_control_access_code(");
        let reset = one("pub async fn reset_lan_control_access_code(");
        let open_write = at(set, "code_store::save_at(&file, \"\")");
        let set_open = at(set, "sup.set_open()");
        let invalid = at(set, "bad-argument");
        let custom_save = at(set, "code_store::save_at(&file, &to_save)");
        let apply_set = at(set, "sup.set_access_code(");
        assert!(
            open_write < set_open,
            "无码档必须先写出空文件，再摘内存门禁"
        );
        assert!(
            invalid < custom_save && custom_save < apply_set,
            "记住档必须先校验、再落盘、最后交内存"
        );
        let running = at(reset, "LanPhase::Running");
        let mint = at(reset, "auth::new_access_code");
        let reset_save = at(reset, "code_store::save_at(&file, &to_write)");
        let apply_reset = at(reset, "sup.set_access_code(");
        assert!(
            running < mint && mint < reset_save && reset_save < apply_reset,
            "重置档必须先判运行态、再发码、落盘成功才交内存（失败路径不留成功状态）"
        );
        // ⑤ 顺序成立不等于失败路径存在：数「落盘 needle → 交内存 needle」片段里的上抛形态，
        //   `return Err` 与 `?;` 两种写法同一档语义。
        let exits = |body: &str, from: usize, to: usize| -> usize {
            let span = &body[from..to];
            span.matches("return Err").count() + span.matches("?;").count()
        };
        let open_leg = exits(set, open_write, set_open);
        let remember_leg = exits(set, custom_save, apply_set);
        let reset_leg = exits(reset, reset_save, apply_reset);
        assert!(
            open_leg >= 1 && remember_leg >= 1 && reset_leg >= 1,
            "落盘与交内存之间缺失败出口（无码档 {open_leg} / 记住档 {remember_leg} / 重置档 {reset_leg}，每档须 ≥1）：\
             守卫被删光时磁盘失败也照样改内存，而先后关系仍然成立"
        );
        // ✓ 禁令按「本机管理面整段」命中而不是按单支函数体：写腿挪到段内另一处同样转红
        //   （切片手法同 `lan_admin_section_has_no_command_layer_config_write`）。
        let seg_start = at(src, "// ── 局域网控制（本机管理面）");
        let section = &src[seg_start
            ..seg_start
                + src[seg_start..]
                    .find("#[cfg(test)]")
                    .expect("分区之后找不到 #[cfg(test)]：形状断言的切片终点失效")];
        assert!(
            !section.contains("code_store::delete_at") && !section.contains("update_if_present_at"),
            "两档口径下没有第三种磁盘形态：撤掉记住只许写空串，✗ 不得删文件 / 原位覆写"
        );
    }

    /// 判据：`RemoteMusicState` 的外发键集合必须恰为六键，✗ 不得带 `MusicSnapshot` 的任何原字段
    ///   （`session_pid` / 会话 id 即 AUMID / 裸 u64 哈希 / 会话下标一类），且 64 位封面哈希的
    ///   外发形态必须是 16 位小写十六进制**串**，无封面 = 空串。
    /// 依据：JS `Number` 只有 53 位精度，数值形会把高位截掉，前端回传 `get_music_cover` 时
    ///   永远匹配不到缓存；FNV-1a 满值域里 >2^53 是常态而非边角，故取一枚真实满宽度值
    ///   `0xFFFF_FFFF_FFFF_FFF1` 而不是随手的小数。
    /// 位置：键清单在 `RemoteMusicState` 定义处，十六进制形态在 `project_remote_music_state`
    ///   的 `{:016x}` 一处——两侧此前只有函数头散文，本用例是这两处唯一的机械防线
    ///   （同手法先例见 `lan_control::model` 的 `remote_config_exposes_only_popup_needed_fields`）。
    /// 可证伪（注入实测）：给 `RemoteMusicState` 多带一枚字段 ⇒ 键集合等值转红；把 `{:016x}`
    ///   写成 `{:x}` ⇒ 补零那格转红；把 `cover_hash` 改成数值字段 ⇒ 取不到字符串转红。
    #[cfg(target_os = "windows")]
    #[test]
    fn remote_music_state_wire_is_six_keys_with_hex_string_cover() {
        use crate::taskbar_music::{MusicSnapshot, SessionInfo};
        let snap_with = |cover_hash: u64| MusicSnapshot {
            sessions: vec![
                SessionInfo {
                    id: "aumid-a".into(),
                    title: "甲".into(),
                    artist: "歌手甲".into(),
                    ..Default::default()
                },
                SessionInfo {
                    id: "aumid-b".into(),
                    title: "乙".into(),
                    artist: "歌手乙".into(),
                    playing: true,
                    ..Default::default()
                },
            ],
            current: 1,
            cover_hash,
            cover_size: 4096,
            session_pid: Some(4321),
            ..Default::default()
        };
        let cover_of = |hash: u64| {
            serde_json::to_value(super::project_remote_music_state(&snap_with(hash)))
                .expect("投影必须可序列化")["cover_hash"]
                .as_str()
                .expect("cover_hash 必须是字符串：数值形经 JS Number 丢高位")
                .to_string()
        };
        let json = serde_json::to_value(super::project_remote_music_state(&snap_with(
            0xFFFF_FFFF_FFFF_FFF1,
        )))
        .expect("投影必须可序列化");
        let map = json.as_object().expect("投影是对象");
        // ✓ 集合等值而不是裸基数：「删一个 + 加一个」的基数不变，只有整表比对挡得住。
        let mut keys: Vec<&str> = map.keys().map(String::as_str).collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "artist",
                "available",
                "cover_hash",
                "playing",
                "session_count",
                "title"
            ],
            "外发键集合必须恰为 RemoteMusicState 的六键清单"
        );
        // ⚠ 上面的等值已覆盖本名单；这一环单独钉「泄漏代价最高的几枚」，等值断言若被放宽成
        //   「包含」判形，禁含名单仍单独挡住外泄。
        for forbidden in [
            "session_pid",
            "id",
            "aumid",
            "sessions",
            "current",
            "cover_size",
            "session_volume",
            "pinned_session_id",
            "session_index",
            "can_next",
            "can_prev",
            "can_play_pause",
        ] {
            assert!(
                !map.contains_key(forbidden),
                "本机字段不得出现在远程投影: {forbidden}"
            );
        }
        // ✓ 字段值必须真从入参搬过来：投影取的是 `current_session()`，写成 `sessions[0]` 在此转红
        assert_eq!(json["title"], "乙");
        assert_eq!(json["artist"], "歌手乙");
        assert_eq!(json["playing"], true);
        assert_eq!(json["available"], true);
        assert_eq!(json["session_count"], 2);
        // 满宽度值：16 位小写十六进制，低位一位不少
        assert_eq!(cover_of(0xFFFF_FFFF_FFFF_FFF1), "fffffffffffffff1");
        assert_eq!(cover_of(0x1f), "000000000000001f");
        assert_eq!(cover_of(0), "");
    }

    /// 判据：「局域网控制（本机管理面）」段内 ✗ 不得出现裸 `std::fs::`；出现
    ///   `code_store::save_at` / `code_store::load_at` / `network::enumerate` 的调用点必须紧贴
    ///   `run_blocking(` 前缀；含上述任一腿、或含段内磁盘读腿 `read_stored_code(` 的**命令**，
    ///   属性必须是 `#[tauri::command(async)]`。
    /// 依据：架构纪律 6（同步命令不得做 COM / Shell / 文件 IO）在本段此前只有函数头散文
    ///   （`get_lan_control_status` 与 `get_lan_control_access_code` 各一条），下一支 LAN 命令
    ///   被写成同步属性 + 直接摸盘时闸门全绿。封装名 `read_stored_code(` 只进「必须 async」
    ///   那一档：它是本段对 `code_store::load_at` 的调用面，只钉裸调用会漏掉「命令里 await
    ///   一枚磁盘 helper」的变形，而它自身已经是 `run_blocking` 的调用者。
    ///   ⚠ 段内 `get_lan_control_status` 是**刻意的同步**命令（只从锁里搬 `LanStatus`，无 IO），
    ///   故判据挂在「含阻塞腿」上，✗ 不能写成「段内每支都必须 async」。
    /// 位置：切片与切块手法沿用本文件 `lan_admin_section_has_no_command_layer_config_write`
    ///   （分区线 → 首个 `#[cfg(test)]`；函数体 = 函数头 → 首个顶格 `}`）；属性只认顶格整行，
    ///   散文里引用的那串字样不算命令声明。
    /// 可证伪（注入实测）：三处注入合并一趟跑，末条断言逐条列出违规——把
    ///   `get_lan_control_access_code` 的属性改成顶格 `#[tauri::command]` ⇒ 红；把重置档的
    ///   `run_blocking(move || code_store::save_at(..))` 拆成裸调用 ⇒ 红；段内塞一句
    ///   `std::fs::read_to_string` ⇒ 红。
    #[test]
    fn lan_admin_blocking_legs_stay_wrapped_and_async() {
        let src = include_str!("commands.rs");
        let seg_start = src
            .find("// ── 局域网控制（本机管理面）")
            .expect("找不到本机管理面分区线：形状断言的切片起点失效");
        let seg_end = seg_start
            + src[seg_start..]
                .find("#[cfg(test)]")
                .expect("分区之后找不到 #[cfg(test)]：形状断言的切片终点失效");
        let seg = &src[seg_start..seg_end];
        let name_of = |head_text: &str| -> String {
            let after = head_text.find("fn ").map(|p| p + 3).unwrap_or(0);
            head_text[after..]
                .split(['(', '<', ' ', '\n'])
                .next()
                .unwrap_or("?")
                .to_string()
        };
        // ✓ 违规逐条收集、末尾一次断言：三档注入在同一趟里各自可见，✗ 不得首条即 panic
        let mut bad: Vec<String> = Vec::new();
        if seg.contains("std::fs::") {
            bad.push("段内出现裸 std::fs::：磁盘读写只许经 code_store 收 &Path 的面".to_string());
        }
        let mut heads: Vec<usize> = Vec::new();
        for marker in ["\npub async fn ", "\npub fn ", "\nasync fn ", "\nfn "] {
            let mut base = 0usize;
            while let Some(p) = seg[base..].find(marker) {
                heads.push(base + p + 1);
                base = base + p + marker.len();
            }
        }
        heads.sort_unstable();
        assert!(
            !heads.is_empty(),
            "段内一支函数都没扫到：函数头标记清单或分区线已失效"
        );
        let io_calls = [
            "code_store::save_at",
            "code_store::load_at",
            "network::enumerate",
        ];
        let blocking_leg = "read_stored_code(";
        let wrappers = ["run_blocking(move || ", "run_blocking("];
        let mut paired = 0usize;
        for h in &heads {
            let tail = &seg[*h..];
            let close = tail
                .find("\n}")
                .unwrap_or_else(|| panic!("函数 {} 找不到顶格收尾：形状断言失焦", name_of(tail)));
            let body = &tail[..close];
            let prelude_start = seg[..*h].rfind("\n}").map(|p| p + 2).unwrap_or(0);
            let last_line = seg[prelude_start..*h]
                .trim_end()
                .lines()
                .last()
                .unwrap_or("")
                .trim();
            let attr = if last_line.starts_with("#[tauri::command") {
                last_line
            } else {
                ""
            };
            if !attr.is_empty() {
                paired += 1;
            }
            for call in io_calls.iter() {
                let mut base = 0usize;
                while let Some(p) = body[base..].find(call) {
                    let at = base + p;
                    if !wrappers.iter().any(|w| body[..at].ends_with(w)) {
                        bad.push(format!(
                            "函数 {} 里的 {call} 未裹在 run_blocking( 内",
                            name_of(body)
                        ));
                    }
                    base = at + call.len();
                }
            }
            let has_blocking_leg =
                body.contains(blocking_leg) || io_calls.iter().any(|c| body.contains(c));
            if !attr.is_empty() && !attr.contains("(async)") && has_blocking_leg {
                bad.push(format!(
                    "含阻塞腿的命令 {} 的属性必须是 #[tauri::command(async)]",
                    name_of(body)
                ));
            }
        }
        // ✓ 自钉扫描面：配对到的命令数必须等于段内顶格属性行数——函数头改了形态（如
        //   `pub(crate) fn`）会让上面整循环静默漏扫，那时本条先红。
        let attr_lines = seg
            .lines()
            .filter(|l| l.trim_start().starts_with("#[tauri::command"))
            .count();
        assert_eq!(
            paired, attr_lines,
            "扫到的命令数与段内属性行数不等：函数头标记清单漏了一种形态，断言已失焦"
        );
        assert!(bad.is_empty(), "本机管理面存在同步阻塞腿: {bad:?}");
    }
}
