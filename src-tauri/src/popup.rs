use tauri::Emitter;
use tauri::Manager;

use crate::state::{POPUP_POS, TRAY_POS};
use crate::taskbar_orientation::{edge_of_rect, TaskbarEdge};
use crate::webview;
use crate::window_material;
use crate::windows;
use crate::{standard_log, verbose_log};

/// 弹窗宽度 clamp 下限（窄屏下避免退化为不可用宽度）
const POPUP_MIN_W: f64 = 300.0;
/// 弹窗动态 clamp 下限（极低分屏下避免退化为不可用高度）
const POPUP_MIN_H: f64 = 200.0;
/// 弹窗距工作区边缘的留白（逻辑像素＝物理 26×缩放因子，随缩放等比）
const POPUP_EDGE_MARGIN: f64 = 26.0;
/// 弹窗贴任务栏一侧与任务栏内缘的固定间隙（13px 逻辑＝物理 13×缩放因子，随缩放等比）
const POPUP_TASKBAR_GAP: f64 = 13.0;
/// 滑动起点再往屏幕外多退的距离（逻辑像素）。
const POPUP_SLIDE_OFFSCREEN: f64 = 10.0;

/// cubic-bezier(0.62, 0, 0.32, 1) easing — same as win11React
fn cubic_bezier(t: f64) -> f64 {
    let p1x = 0.62;
    let p2x = 0.32;
    // 以牛顿迭代法求解贝塞尔方程 x(t) = progress
    let mut t_param = t;
    for _ in 0..8 {
        let x = 3.0 * p1x * t_param * (1.0 - t_param).powi(2)
            + 3.0 * p2x * t_param.powi(2) * (1.0 - t_param)
            + t_param.powi(3);
        let dx = 3.0 * p1x * (1.0 - t_param).powi(2)
            + 6.0 * (p2x - p1x) * t_param * (1.0 - t_param)
            + 3.0 * (1.0 - p2x) * t_param.powi(2);
        t_param -= (x - t) / dx;
        t_param = t_param.clamp(0.0, 1.0);
    }
    3.0 * t_param.powi(2) * (1.0 - t_param) + t_param.powi(3)
}

/// 弹窗位置计算结果
struct Placement {
    target_x: f64,
    target_y: f64,
    /// 滑动起点（屏幕坐标，位于任务栏所在边之外）
    start_x: f64,
    start_y: f64,
    popup_w: f64,
    popup_h: f64,
}

/// 任务栏所在边：取主任务栏矩形与主屏尺寸判边，取不到矩形时回落底部
/// （口径与 tooltip 一致，见 [`crate::taskbar_orientation::edge_of_rect`]）。
fn taskbar_edge() -> TaskbarEdge {
    #[cfg(target_os = "windows")]
    {
        edge_of_rect(
            crate::taskbar_widget::taskbar_rect_tuple(),
            crate::taskbar_widget::screen_size(),
        )
    }
    #[cfg(not(target_os = "windows"))]
    {
        TaskbarEdge::Bottom
    }
}

/// 计算弹窗位置参数
fn compute_position(app: &tauri::AppHandle) -> Placement {
    // 托盘所在屏工作区（fallback 主屏）：见 windows::resolve_work_area
    let info = windows::resolve_work_area(app);
    let (pref_w, pref_h) = preferred_popup_size();
    let tray = TRAY_POS
        .get()
        .map(|m| *crate::state::lock_unpoisoned(m))
        .unwrap_or((
            info.work_x + info.work_w / 2.0,
            info.work_y + info.work_h / 2.0,
        ));
    placement_from(
        (info.work_x, info.work_y, info.work_w, info.work_h),
        taskbar_edge(),
        tray,
        pref_w,
        pref_h,
    )
}

/// 弹窗落点与滑动起点（逻辑坐标）。
///
/// ✓ 落点贴在任务栏**内侧**、离任务栏 `POPUP_TASKBAR_GAP`；滑动起点沿垂直于
///   任务栏的方向退到**任务栏同侧屏幕外**，动画即「从任务栏位置向对面弹出」。
/// ✗ 面板方向始终竖向：四边只改落点与滑动轴，不改宽高与内容布局。
fn placement_from(
    work: (f64, f64, f64, f64),
    edge: TaskbarEdge,
    tray: (f64, f64),
    pref_w: f64,
    pref_h: f64,
) -> Placement {
    let (work_x, work_y, work_w, work_h) = work;

    // 宽高按工作区动态 clamp：窄/低分屏不越界，四周留 POPUP_EDGE_MARGIN
    let max_w = (work_w - POPUP_EDGE_MARGIN * 2.0).max(POPUP_MIN_W);
    let popup_w = pref_w.min(max_w).max(POPUP_MIN_W);
    let max_h = (work_h - POPUP_EDGE_MARGIN * 2.0).max(POPUP_MIN_H);
    let popup_h = pref_h.min(max_h).max(POPUP_MIN_H);

    let off = POPUP_SLIDE_OFFSCREEN;
    let gap = POPUP_TASKBAR_GAP;
    match edge {
        TaskbarEdge::Bottom => {
            let target_y = work_y + work_h - popup_h - gap;
            let target_x = centered_in_axis(tray.0, popup_w, work_x, work_w);
            Placement {
                target_x,
                target_y,
                start_x: target_x,
                start_y: work_y + work_h + off,
                popup_w,
                popup_h,
            }
        }
        TaskbarEdge::Top => {
            let target_y = work_y + gap;
            let target_x = centered_in_axis(tray.0, popup_w, work_x, work_w);
            Placement {
                target_x,
                target_y,
                start_x: target_x,
                start_y: work_y - popup_h - off,
                popup_w,
                popup_h,
            }
        }
        TaskbarEdge::Left => {
            let target_x = work_x + gap;
            let target_y = centered_in_axis(tray.1, popup_h, work_y, work_h);
            Placement {
                target_x,
                target_y,
                start_x: work_x - popup_w - off,
                start_y: target_y,
                popup_w,
                popup_h,
            }
        }
        TaskbarEdge::Right => {
            let target_x = work_x + work_w - popup_w - gap;
            let target_y = centered_in_axis(tray.1, popup_h, work_y, work_h);
            Placement {
                target_x,
                target_y,
                start_x: work_x + work_w + off,
                start_y: target_y,
                popup_w,
                popup_h,
            }
        }
    }
}

/// 交叉轴上以 `anchor` 居中，并钳制到 `[origin + 留白, origin + len - size - 留白]`。
fn centered_in_axis(anchor: f64, size: f64, origin: f64, len: f64) -> f64 {
    let min = origin + POPUP_EDGE_MARGIN;
    let max = (origin + len - size - POPUP_EDGE_MARGIN).max(min);
    (anchor - size / 2.0).clamp(min, max)
}

pub fn toggle(app: &tauri::AppHandle, tab: &str) {
    if crate::state::animation_blocks() {
        return;
    }

    standard_log!("[popup] toggle tab={}", tab);
    let p = compute_position(app);

    if let Some(window) = app.get_webview_window("popup") {
        let visible = window.is_visible().unwrap_or(false);
        if visible {
            close(&window, &p);
        } else {
            let _ = app.emit("switch-tab", tab);
            show(&window, &p);
        }
    } else {
        create(app, p.target_x, p.target_y, p.popup_w, p.popup_h, tab);
    }
}

pub fn open_popup(app: &tauri::AppHandle, tab: &str) {
    if crate::state::animation_blocks() {
        return;
    }

    let p = compute_position(app);

    if let Some(window) = app.get_webview_window("popup") {
        let _ = app.emit("switch-tab", tab);
        if !window.is_visible().unwrap_or(false) {
            show(&window, &p);
        }
    } else {
        create(app, p.target_x, p.target_y, p.popup_w, p.popup_h, tab);
    }
}

/// 在后台线程执行一段滑动动画，动画期间持有 `ANIMATING` 单飞守卫。
///
/// **`guard` 是必需参数**，这不是风格偏好：漏传即编译错误，从类型层面堵死
/// 「置位了却没人复位」这条复发路径——靠手工 `store(false)` 复位时
/// 漏一处，弹窗就永久打不开也关不掉。
///
/// 闭包体内显式 `let _guard = guard;` 是**必须**的：`move` 闭包只有在体内
/// 引用过该变量时才会真正捕获它，否则守卫会在调用方返回时立刻 Drop，
/// 单飞语义直接退化为无保护（见 `AGENTS.md`「RAII 守卫的绑定命名」）。
fn spawn_animation(
    guard: crate::state::SingleFlightGuard<'static>,
    f: impl FnOnce() + Send + 'static,
) {
    std::thread::spawn(move || {
        let _guard = guard;
        f();
    });
}

fn close(window: &tauri::WebviewWindow, p: &Placement) {
    // 守卫在函数顶部取得：取不到说明已有动画在跑（且未超时），本次放弃
    let Some(guard) = crate::state::try_begin_animation() else {
        return;
    };
    // 回滑全程保持低于任务栏（防御性重沉：若窗口曾被抬回波段顶则归位）
    if let Ok(hwnd) = window.hwnd() {
        windows::place_below_taskbar(hwnd.0 as isize);
    }
    let (cx, cy) = POPUP_POS
        .get()
        .map(|m| *crate::state::lock_unpoisoned(m))
        .unwrap_or((p.target_x, p.target_y));
    let (sx, sy) = (p.start_x, p.start_y);
    let win = window.clone();
    spawn_animation(guard, move || {
        animate_close(&win, (cx, cy), (sx, sy));
    });
}

pub fn close_popup(app: &tauri::AppHandle) {
    if crate::state::animation_blocks() {
        return;
    }
    let p = compute_position(app);
    if let Some(window) = app.get_webview_window("popup") {
        if window.is_visible().unwrap_or(false) {
            close(&window, &p);
        }
    }
}

fn show(window: &tauri::WebviewWindow, p: &Placement) {
    // 守卫在函数顶部取得（取不到说明已有动画在跑且未超时，放弃本次显示）
    let Some(guard) = crate::state::try_begin_animation() else {
        return;
    };

    // popup 打开前 Resume WebView2 渲染进程（可能因关闭后 Suspend 或系统唤醒处于挂起状态）
    let wv: &tauri::Webview = window.as_ref();
    webview::resume_webview(wv);
    // 打开即恢复常规内存档位（隐藏期间 LOW 收缩的缓存按需回填）
    webview::set_memory_usage_target(wv, false);

    // 按当前工作区动态尺寸调整窗口（换显示器/换分辨率/改档位后尺寸可能变化）
    let _ = window.set_size(tauri::LogicalSize::new(p.popup_w, p.popup_h));

    // 先移到屏幕外，再置顶，最后显示：滑动全程位于其他窗口之上，
    // 避免非置顶状态下被前台窗口遮挡（表现为动画"丢失"或部分不可见）
    let _ = window.set_position(tauri::Position::Logical(tauri::LogicalPosition {
        x: p.start_x,
        y: p.start_y,
    }));
    let _ = window.set_always_on_top(true);
    let _ = window.show();
    // 沉到 topmost 波段内任务栏正下方：动画期间高于普通窗口、不遮挡任务栏
    if let Ok(hwnd) = window.hwnd() {
        windows::place_below_taskbar(hwnd.0 as isize);
        // 复用路径必须重申材质，不得只依赖 create 时的一次应用：settings 重开
        // 路径同款先例（windows.rs open_settings_inner）。✗ popup 不做
        // strip_sysmenu_style：Win11 fork 在创建期保留 topmost 无框窗 caption 位
        // （SystemBackdrop 依赖，Wiki 07 §17.6），strip 会翻转样式位诱发 DWM
        // 绘制系统三键（真机实测）；Win10 fork 本就不产位，strip 纯空转。
        let material = crate::config::with_config(|c| c.window_material.clone());
        standard_log!("[material] reopen popup, material={}", material);
        window_material::apply_window_material(hwnd.0 as isize, &material);
    }
    windows::spawn_frameless_healer(window.clone(), windows::FramelessProfile::Popup);
    let (target, start) = ((p.target_x, p.target_y), (p.start_x, p.start_y));
    let win = window.clone();
    spawn_animation(guard, move || {
        animate_open(&win, target, start);
    });
}

fn create(
    app: &tauri::AppHandle,
    target_x: f64,
    target_y: f64,
    popup_w: f64,
    popup_h: f64,
    tab: &str,
) {
    let url = if tab == "volume" {
        "popup.html#volume".to_string()
    } else {
        "popup.html".to_string()
    };

    // 恒透明创建：透明能力在窗口诞生时固化，「默认」材质的不透明观感由 CSS 承担
    #[cfg(target_os = "windows")]
    let builder = {
        let mut b =
            tauri::WebviewWindowBuilder::new(app, "popup", tauri::WebviewUrl::App(url.into()))
                .additional_browser_args(&crate::windows::browser_args())
                // 标题带根治依赖 tao 本地 patch（判据见 windows.rs settings
                // builder 注释）；popup 无任务栏项，但题名并非无消费点：
                // ✗ 题名必须随语言包可换——`tools/local` 的本机验收脚本按 `popup.title`
                //   的取值找弹窗句柄（消费点清单以脚本自身的判据注释为准，✗ 不在这里点名
                //   文件名：脚本随提交增删，清单必然漂移），题名不随包或脚本写死具体语言
                //   都会在切英文界面后拿到 0 句柄
                // ✗ 题名不得再写死中文：`popup.title` 一枚键有四处分发
                //   （本 builder / 非 Windows 分支 / popup.html 的 `<title>` /
                //   语言切换的 `set_title`），留两份中文必然只刷到其中一处
                .title(crate::i18n::t("popup.title"))
                .inner_size(popup_w, popup_h)
                .decorations(false)
                .shadow(false)
                .resizable(false)
                .skip_taskbar(true)
                .always_on_top(true)
                .position(target_x, target_y);
        b = b
            .transparent(true)
            .background_color(tauri::utils::config::Color(0, 0, 0, 0));
        b
    };

    #[cfg(not(target_os = "windows"))]
    let builder =
        tauri::WebviewWindowBuilder::new(app, "popup", tauri::WebviewUrl::App(url.into()))
            .title(crate::i18n::t("popup.title"))
            .inner_size(popup_w, popup_h)
            .decorations(false)
            .resizable(false)
            .skip_taskbar(true)
            .always_on_top(true)
            .position(target_x, target_y);

    match builder.build() {
        Ok(win) => {
            #[cfg(target_os = "windows")]
            if let Ok(hwnd) = win.hwnd() {
                windows::set_rounded_corners(hwnd.0 as isize);
                // 应用窗口材质（DWM 层；webview 表面恒透明，COM 一次性设定与材质无关）
                let material = crate::config::with_config(|c| c.window_material.clone());
                window_material::apply_window_material(hwnd.0 as isize, &material);
                let wv: &tauri::Webview = win.as_ref();
                webview::ensure_webview_bg_transparent(wv);
            }
            // 首启即按 show() 语义重设尺寸/位置：窗口先按创建屏 SF 诞生再被移到目标屏，
            // 混合 DPI 下 builder 的 inner_size 用了创建屏 SF，移动后物理尺寸失真；
            // 此时窗口已就位于目标屏，按逻辑重设即可用目标屏 SF 正确换算。
            let _ = win.set_size(tauri::LogicalSize::new(popup_w, popup_h));
            let _ = win.set_position(tauri::Position::Logical(tauri::LogicalPosition {
                x: target_x,
                y: target_y,
            }));
            let _ = win.show();
            let _ = win.set_focus();
            // 首启无滑动动画，但层级不变式一致：低于任务栏、高于普通窗口
            if let Ok(hwnd) = win.hwnd() {
                windows::place_below_taskbar(hwnd.0 as isize);
            }
            if let Some(pos) = POPUP_POS.get() {
                *crate::state::lock_unpoisoned(pos) = (target_x, target_y);
            }
            // WM_DPICHANGED 异步：延迟按目标屏 SF 补一次尺寸，杜绝首启残留创建屏尺寸
            let rewin = win.clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(200));
                verbose_log!(
                    "[popup] create size reapply, popup_w={}, popup_h={}",
                    popup_w,
                    popup_h
                );
                let _ = rewin.set_size(tauri::LogicalSize::new(popup_w, popup_h));
            });
            windows::spawn_frameless_healer(win, windows::FramelessProfile::Popup);
        }
        Err(e) => {
            standard_log!("[popup] create window failed: {}", e);
        }
    }
}

/// 通用滑动动画：`from` → `to` 两轴同时插值（四边只有一轴在动，另一轴按原值保持）
fn animate_slide(
    window: &tauri::WebviewWindow,
    from: (f64, f64),
    to: (f64, f64),
    duration_ms: u64,
    frames: u64,
) {
    let step_ms = duration_ms / frames;
    for i in 0..=frames {
        let t = cubic_bezier(i as f64 / frames as f64);
        let x = from.0 + (to.0 - from.0) * t;
        let y = from.1 + (to.1 - from.1) * t;
        if let Err(e) =
            window.set_position(tauri::Position::Logical(tauri::LogicalPosition { x, y }))
        {
            standard_log!("[popup] set_position FAILED frame={}: {}", i, e);
        }
        std::thread::sleep(std::time::Duration::from_millis(step_ms));
    }
}

/// 弹窗尺寸档位 → 首选逻辑宽高（未知档位回退默认 360×520）
fn popup_size_dims(size: &str) -> (f64, f64) {
    match size {
        "small" => (300.0, 440.0),
        "large" => (420.0, 600.0),
        _ => (360.0, 520.0),
    }
}

/// 从配置读取弹窗当前档位并映射为首选尺寸
fn preferred_popup_size() -> (f64, f64) {
    let size = crate::config::with_config(|c| c.popup_size.clone());
    popup_size_dims(&size)
}

fn animate_open(window: &tauri::WebviewWindow, target: (f64, f64), start: (f64, f64)) {
    animate_slide(window, start, target, 250, 20);
    if let Some(pos) = POPUP_POS.get() {
        *crate::state::lock_unpoisoned(pos) = target;
    }
    let _ = window.set_focus();
    // set_focus 的激活可能把窗口抬回波段顶，重新沉降到任务栏之下（静止态恒低于任务栏）
    if let Ok(hwnd) = window.hwnd() {
        windows::place_below_taskbar(hwnd.0 as isize);
    }
}

fn animate_close(window: &tauri::WebviewWindow, current: (f64, f64), offscreen: (f64, f64)) {
    animate_slide(window, current, offscreen, 200, 16);
    let _ = window.hide();
    // popup 关闭后 Suspend WebView2 渲染进程：
    // - 释放 CPU/内存（渲染进程休眠）
    // - 系统睡眠时已处于 Suspended 状态，不阻塞事件循环（仅针对**休眠唤醒**这一类）
    //   ⚠ 范围限定：这**不是**「运行期窗口冻结」的解释——实测根因是
    //   **锁序死锁**，与挂起态无关；遇到「窗口完全无响应」请先查锁序
    //   （登记表见 `state.rs` 模块文档）。
    let wv: &tauri::Webview = window.as_ref();
    webview::suspend_webview(wv);
}

#[cfg(test)]
mod tests {
    use super::*;

    const WORK: (f64, f64, f64, f64) = (0.0, 0.0, 1920.0, 1080.0);

    #[test]
    fn bottom_taskbar_slides_up_from_below() {
        let p = placement_from(WORK, TaskbarEdge::Bottom, (1700.0, 1050.0), 360.0, 520.0);
        assert_eq!((p.target_x, p.target_y), (1520.0, 547.0));
        assert_eq!((p.start_x, p.start_y), (1520.0, 1090.0));
    }

    #[test]
    fn top_taskbar_slides_down_from_above() {
        let p = placement_from(WORK, TaskbarEdge::Top, (1700.0, 30.0), 360.0, 520.0);
        assert_eq!((p.target_x, p.target_y), (1520.0, 13.0));
        assert_eq!((p.start_x, p.start_y), (1520.0, -530.0));
    }

    #[test]
    fn left_taskbar_slides_right_and_centers_on_tray() {
        let p = placement_from(WORK, TaskbarEdge::Left, (20.0, 900.0), 360.0, 520.0);
        assert_eq!((p.target_x, p.target_y), (13.0, 534.0));
        assert_eq!((p.start_x, p.start_y), (-370.0, 534.0));
    }

    #[test]
    fn right_taskbar_slides_left_and_centers_on_tray() {
        let p = placement_from(WORK, TaskbarEdge::Right, (1900.0, 900.0), 360.0, 520.0);
        assert_eq!((p.target_x, p.target_y), (1547.0, 534.0));
        assert_eq!((p.start_x, p.start_y), (1930.0, 534.0));
    }

    #[test]
    fn panel_stays_portrait_on_every_edge() {
        for edge in [
            TaskbarEdge::Bottom,
            TaskbarEdge::Top,
            TaskbarEdge::Left,
            TaskbarEdge::Right,
        ] {
            let p = placement_from(WORK, edge, (960.0, 540.0), 360.0, 520.0);
            assert_eq!((p.popup_w, p.popup_h), (360.0, 520.0), "边 {:?}", edge);
            assert!(p.target_x >= 0.0, "边 {:?}", edge);
            assert!(p.target_x + p.popup_w <= WORK.2, "边 {:?}", edge);
            assert!(p.target_y >= 0.0, "边 {:?}", edge);
            assert!(p.target_y + p.popup_h <= WORK.3, "边 {:?}", edge);
        }
    }

    #[test]
    fn tray_near_corner_is_clamped_into_work_area() {
        let bottom = placement_from(WORK, TaskbarEdge::Bottom, (10.0, 1050.0), 360.0, 520.0);
        assert_eq!(bottom.target_x, POPUP_EDGE_MARGIN);
        let left = placement_from(WORK, TaskbarEdge::Left, (20.0, 10.0), 360.0, 520.0);
        assert_eq!(left.target_y, POPUP_EDGE_MARGIN);
    }
}
