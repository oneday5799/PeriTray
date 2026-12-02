//! 任务栏朝向模型：把「横/竖 + 四边」从任务栏矩形里解出来。
//!
//! 加载序 N/N · 提供：`orientation_of()` / `edge_of()` / 主轴换算 / 竖排文字切分
//! 依赖：无（纯函数，可单测）
//!
//! ✓ 判据（唯一实现点）：`h > w` ⇒ 竖排；否则横排（正方形按横排）。
//!   四边用任务栏中心与屏幕中心比较 —— ✗ 不得用 `tb_top > 魔数` 判边，
//!   本机实测 `tb_top = 1380`，阈值略小就会判成「在上边」。
//! ✓ 主轴/交叉轴：横排 main=宽、cross=高；竖排 main=高、cross=宽。

// ✗ 不得为消警告把这些函数删掉或内联回调用点 —— 那会让口径重新分散。

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Orientation {
    Horizontal,
    Vertical,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskbarEdge {
    Bottom,
    Top,
    Left,
    Right,
}

pub fn orientation_of(_left: i32, _top: i32, w: i32, h: i32) -> Orientation {
    if h > w {
        Orientation::Vertical
    } else {
        Orientation::Horizontal
    }
}

pub fn edge_of(left: i32, top: i32, w: i32, h: i32, screen_w: i32, screen_h: i32) -> TaskbarEdge {
    match orientation_of(left, top, w, h) {
        Orientation::Horizontal => {
            if top + h / 2 >= screen_h / 2 {
                TaskbarEdge::Bottom
            } else {
                TaskbarEdge::Top
            }
        }
        Orientation::Vertical => {
            if left + w / 2 >= screen_w / 2 {
                TaskbarEdge::Right
            } else {
                TaskbarEdge::Left
            }
        }
    }
}

/// 任务栏矩形 → 所在边；**取不到矩形时显式回落底部**。
///
/// ✓ 取不到矩形必须走显式分支：把它当成 `(0, 0, 0, 0)` 交给 [`edge_of`] 时
///   `h = 0` 按横排、`0 + 0 / 2 = 0 < screen_h / 2` ⇒ 结果是**顶部**
///   （本机 2560x1440 实测）⇒ 边会被误判为顶部。
/// ✗ 调用点不得各自 `unwrap_or((0, 0, 0, 0))` —— 那个零矩形正是判成顶部的来源。
pub fn edge_of_rect(rect: Option<(i32, i32, i32, i32)>, screen: (i32, i32)) -> TaskbarEdge {
    match rect {
        Some((left, top, w, h)) => edge_of(left, top, w, h, screen.0, screen.1),
        None => TaskbarEdge::Bottom,
    }
}

/// 两次任务栏矩形之间**朝向是否翻转**（纯函数，可单测）。
///
/// ✓ 判据：两侧都有矩形时比 [`orientation_of`]；**恰有一侧缺失即判翻转**
///   —— 缺失意味着此刻找不到任务栏，缓存里的矩形来自另一个现场，同样不能按新主轴投影。
/// ✗ 不得放宽成「矩形变了就算翻转」：自动隐藏的任务栏每次滑动都会改矩形，
///   那会让占用区探针按 2s 节拍重复全量采样。
pub fn orientation_flipped(
    prev: Option<(i32, i32, i32, i32)>,
    cur: Option<(i32, i32, i32, i32)>,
) -> bool {
    match (prev, cur) {
        (Some(p), Some(c)) => {
            orientation_of(p.0, p.1, p.2, p.3) != orientation_of(c.0, c.1, c.2, c.3)
        }
        (None, None) => false,
        _ => true,
    }
}

/// 四边的**文案键**（`bottom` / `top` / `left` / `right`），供设置页把「靠左/靠右」
/// 改成「靠上/靠下」。
///
/// ✓ 前端按 `left` / `right` 判「竖排」⇒ 四个字面量必须与
///   `settings-taskbar.js` 的 `applyOrientationLabels` 逐字一致。
pub fn edge_name(edge: TaskbarEdge) -> &'static str {
    match edge {
        TaskbarEdge::Bottom => "bottom",
        TaskbarEdge::Top => "top",
        TaskbarEdge::Left => "left",
        TaskbarEdge::Right => "right",
    }
}

pub fn main_len(o: Orientation, w: i32, h: i32) -> i32 {
    match o {
        Orientation::Horizontal => w,
        Orientation::Vertical => h,
    }
}

pub fn cross_len(o: Orientation, w: i32, h: i32) -> i32 {
    match o {
        Orientation::Horizontal => h,
        Orientation::Vertical => w,
    }
}

pub fn main_origin(o: Orientation, left: i32, top: i32) -> i32 {
    match o {
        Orientation::Horizontal => left,
        Orientation::Vertical => top,
    }
}

pub fn point_main(o: Orientation, x: i32, y: i32) -> i32 {
    match o {
        Orientation::Horizontal => x,
        Orientation::Vertical => y,
    }
}

/// 把 (主轴偏移, 交叉轴偏移) 组装成父窗客户区坐标。
pub fn client_pos(o: Orientation, main_off: i32, cross_off: i32) -> (i32, i32) {
    match o {
        Orientation::Horizontal => (main_off, cross_off),
        Orientation::Vertical => (cross_off, main_off),
    }
}

/// 交叉轴居中：`cross_len` 是交叉轴**可用长度**（任务栏厚度），`size` 是内容在
/// 交叉轴上的**尺寸**；任务栏比内容还窄时钳 0。
pub fn cross_offset(cross_len: i32, size: i32) -> i32 {
    ((cross_len - size) / 2).max(0)
}

/// 矩形在主轴上的 `(起点, 终点)`（屏幕坐标）。
pub fn main_span(o: Orientation, left: i32, top: i32, right: i32, bottom: i32) -> (i32, i32) {
    match o {
        Orientation::Horizontal => (left, right),
        Orientation::Vertical => (top, bottom),
    }
}

/// 客户区矩形在屏幕上投影成的主轴 `(起点, 主轴长)`。
///
/// 换轴口径：横排取 `x` 与宽、竖排取 `y` 与高。
/// ✓ 换轴的唯一实现点是 [`main_span`] + [`main_origin`]（与 `main_len` 同源），
///   调用点只做「加窗口原点」这一步。
/// ✗ 调用点不得自行 `wx + r.left` 拼锚点：竖排锚点落在 `y` 上，
///   写死横排会让提示锚到屏幕边缘。
///
/// 参数用元组而非 `RECT`：本模块保持不依赖 windows-sys，纯函数可直接单测。
pub fn screen_main_anchor(
    o: Orientation,
    win: (i32, i32, i32, i32),
    r: &(i32, i32, i32, i32),
) -> (i32, i32) {
    let (wx, wy, _, _) = win;
    let (start, end) = main_span(o, r.0, r.1, r.2, r.3);
    (main_origin(o, wx, wy) + start, end - start)
}

/// 竖排文本的一段：汉字/非 ASCII **逐字**竖排，连续 ASCII **整段侧躺**。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextSeg {
    Cjk(String),
    Ascii(String),
}

/// 竖排切分：连续 ASCII 合成一段（侧躺），其余每个字符单独一段（逐字竖排）。
///
/// ✓ 连续 ASCII 必须合段：逐字侧躺会把每个字母各转一次，阅读时逐字低头。
pub fn split_vertical_text(s: &str) -> Vec<TextSeg> {
    let mut out = Vec::new();
    let mut run = String::new();
    for c in s.chars() {
        if c.is_ascii() && !c.is_control() {
            run.push(c);
        } else {
            if !run.is_empty() {
                out.push(TextSeg::Ascii(std::mem::take(&mut run)));
            }
            out.push(TextSeg::Cjk(c.to_string()));
        }
    }
    if !run.is_empty() {
        out.push(TextSeg::Ascii(run));
    }
    out
}

/// 把切分段拼回一个字符串（截断后绘制用；与切分互为逆过程）。
pub fn segs_text(segs: &[TextSeg]) -> String {
    let mut s = String::new();
    for seg in segs {
        match seg {
            TextSeg::Cjk(c) => s.push_str(c),
            TextSeg::Ascii(run) => s.push_str(run),
        }
    }
    s
}

/// 汉字/非 ASCII 的纵向步进 = 字号向上取整到 6/5（约 1.2–1.25 倍）。
///
/// 依据：`(px + 4) / 5` 即 `ceil(px / 5)`（12px ⇒ +3 = 15、16px ⇒ +4 = 20）
///   —— 字形高度已占满字号，再补 20% 才不粘连。
pub fn vertical_char_step(font_px: i32) -> i32 {
    font_px + (font_px + 4) / 5
}

/// 按主轴长度上限截断；返回 `(能放下的段, 是否截断, 已用主轴长度)`。
///
/// ✗ 不硬切半个字形：以「段」为单位截断，截断时由调用方补 `…`。
/// ⚠ 第三项 = 截断判定用的**同一份累加**（各段测量宽之和，不含补出来的 `…`）：
///   调用方据此算总长，✗ 不得再遍历一遍段落重新测量（第二份测量口径）。
pub fn truncate_vertical_segs(
    segs: &[TextSeg],
    max_len: i32,
    cjk_measure: impl Fn(&str) -> i32,
    ascii_measure: impl Fn(&str) -> i32,
) -> (Vec<TextSeg>, bool, i32) {
    let mut used = 0;
    let mut out = Vec::new();
    for seg in segs {
        let need = match seg {
            TextSeg::Cjk(s) => cjk_measure(s),
            TextSeg::Ascii(s) => ascii_measure(s),
        };
        if used + need > max_len {
            return (out, true, used);
        }
        used += need;
        out.push(seg.clone());
    }
    (out, false, used)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orientation_uses_the_long_axis() {
        // 本机底部任务栏实测 2560x60
        assert_eq!(orientation_of(0, 1380, 2560, 60), Orientation::Horizontal);
        // 26H2 左侧任务栏典型 48x1440
        assert_eq!(orientation_of(0, 0, 48, 1440), Orientation::Vertical);
        // 正方形按横排处理（防御分支，不得产生 Vertical 抖动）
        assert_eq!(orientation_of(0, 0, 60, 60), Orientation::Horizontal);
    }

    #[test]
    fn edge_compares_against_screen_center() {
        let (sw, sh) = (2560, 1440);
        assert_eq!(edge_of(0, 1380, 2560, 60, sw, sh), TaskbarEdge::Bottom);
        assert_eq!(edge_of(0, 0, 2560, 60, sw, sh), TaskbarEdge::Top);
        assert_eq!(edge_of(0, 0, 48, 1440, sw, sh), TaskbarEdge::Left);
        assert_eq!(edge_of(2512, 0, 48, 1440, sw, sh), TaskbarEdge::Right);
    }

    /// ✓ 取不到任务栏矩形必须回落**底部**，且不得借道零矩形。
    ///
    /// 可证伪：把 `edge_of_rect` 的 `None` 分支改成 `TaskbarEdge::Top`
    /// （或改回 `unwrap_or((0, 0, 0, 0))` 借道 `edge_of`）⇒ 第二条断言转红。
    #[test]
    fn missing_taskbar_rect_falls_back_to_bottom() {
        let (sw, sh) = (2560, 1440);
        // 零矩形在 `edge_of` 里判成**顶部**（`h = 0` ⇒ 横排；`0 + 0 / 2 < sh / 2`）
        assert_eq!(edge_of(0, 0, 0, 0, sw, sh), TaskbarEdge::Top);
        assert_eq!(edge_of_rect(None, (sw, sh)), TaskbarEdge::Bottom);
        // 有矩形时口径与 `edge_of` 完全一致
        assert_eq!(
            edge_of_rect(Some((0, 1380, 2560, 60)), (sw, sh)),
            TaskbarEdge::Bottom
        );
        assert_eq!(
            edge_of_rect(Some((0, 0, 48, 1440)), (sw, sh)),
            TaskbarEdge::Left
        );
    }

    /// 朝向翻转的判定面。
    ///
    /// 可证伪：**注入实测**一项 —— 把 `orientation_flipped` 改恒 `false` ⇒ 四条
    /// 期望为 `true` 的断言全红；**评审**一项 —— 改成 `prev != cur`（按矩形比）
    /// 未注入，走读判定会让「同轴换边」与「同轴改尺寸」两条转红，`None,None` 那条仍绿。
    #[test]
    fn orientation_flipped_only_watches_the_axis() {
        // 本机底部任务栏 2560x60 ↔ 26H2 左侧任务栏 48x1440
        let bottom = Some((0, 1380, 2560, 60));
        let left = Some((0, 0, 48, 1440));
        assert!(orientation_flipped(bottom, left), "横排→竖排必须判翻转");
        assert!(orientation_flipped(left, bottom), "竖排→横排必须判翻转");
        // 同轴换边（底 → 顶）与同轴改尺寸都不算翻转：缓存矩形按宽投影仍成立
        assert!(!orientation_flipped(bottom, Some((0, 0, 2560, 60))));
        assert!(!orientation_flipped(bottom, Some((0, 1340, 2560, 100))));
        // 恰有一侧缺失：缓存来自另一个现场，一律作废；两侧都缺失则无事可作废
        assert!(orientation_flipped(None, bottom));
        assert!(orientation_flipped(bottom, None));
        assert!(!orientation_flipped(None, None));
    }

    /// 设置页文案键的四个字面量。
    ///
    /// 可证伪：任一分支改成别的串（如 `bottom` → `down`）⇒ 对应断言转红，
    /// 而前端 `applyOrientationLabels` 只会静默保持旧文案。
    #[test]
    fn edge_name_covers_all_four_literals() {
        assert_eq!(edge_name(TaskbarEdge::Bottom), "bottom");
        assert_eq!(edge_name(TaskbarEdge::Top), "top");
        assert_eq!(edge_name(TaskbarEdge::Left), "left");
        assert_eq!(edge_name(TaskbarEdge::Right), "right");
    }

    #[test]
    fn main_and_cross_axes_swap_for_vertical() {
        assert_eq!(main_len(Orientation::Horizontal, 2560, 60), 2560);
        assert_eq!(cross_len(Orientation::Horizontal, 2560, 60), 60);
        assert_eq!(main_len(Orientation::Vertical, 2560, 60), 60);
        assert_eq!(cross_len(Orientation::Vertical, 2560, 60), 2560);
    }

    #[test]
    fn point_main_projects_the_right_coordinate() {
        assert_eq!(point_main(Orientation::Horizontal, 111, 222), 111);
        assert_eq!(point_main(Orientation::Vertical, 111, 222), 222);
    }

    #[test]
    fn client_pos_maps_main_to_x_or_y() {
        assert_eq!(client_pos(Orientation::Horizontal, 700, 5), (700, 5));
        assert_eq!(client_pos(Orientation::Vertical, 700, 5), (5, 700));
    }

    #[test]
    fn cross_offset_centers_and_never_goes_negative() {
        assert_eq!(cross_offset(60, 50), 5);
        assert_eq!(cross_offset(48, 50), 0);
    }

    #[test]
    fn main_span_uses_the_main_edges() {
        assert_eq!(main_span(Orientation::Horizontal, 10, 20, 40, 80), (10, 40));
        assert_eq!(main_span(Orientation::Vertical, 10, 20, 40, 80), (20, 80));
    }

    #[test]
    fn screen_anchor_switches_axis_for_vertical() {
        let win = (100, 200, 50, 600);
        let r = (0, 40, 50, 140);
        assert_eq!(
            screen_main_anchor(Orientation::Horizontal, win, &r),
            (100, 50)
        );
        assert_eq!(
            screen_main_anchor(Orientation::Vertical, win, &r),
            (240, 100)
        );
    }

    #[test]
    fn split_groups_ascii_runs_and_cjk_chars() {
        let segs = split_vertical_text("AB中C");
        assert_eq!(
            segs,
            vec![
                TextSeg::Ascii("AB".to_string()),
                TextSeg::Cjk("中".to_string()),
                TextSeg::Ascii("C".to_string()),
            ]
        );
    }

    #[test]
    fn char_step_has_leading() {
        // 12 + ceil(12/5) = 12 + 3 = 15
        assert_eq!(vertical_char_step(12), 15);
    }

    #[test]
    fn truncation_stops_before_overflow_and_marks_ellipsis() {
        // CJK 每字 10px、ASCII 每字符 6px，上限 25 ⇒ AB=12、AB中=22 都放得下，
        // 再加 "D"（6px）超限 ⇒ 截断
        let segs = split_vertical_text("AB中D");
        let (out, ell, used) = truncate_vertical_segs(
            &segs,
            25,
            |s| s.chars().count() as i32 * 10,
            |s| s.chars().count() as i32 * 6,
        );
        assert!(ell);
        assert_eq!(used, 22, "已用长度 = AB(12) + 中(10)，不含被切掉的 D");
        assert_eq!(
            out,
            vec![
                TextSeg::Ascii("AB".to_string()),
                TextSeg::Cjk("中".to_string())
            ]
        );
    }

    #[test]
    fn truncation_keeps_a_segment_that_exactly_fills_the_limit() {
        // AB=12、中=10 ⇒ 恰好 22 = 上限 ⇒ 不算截断（判据是 `>` 不是 `>=`）
        let segs = split_vertical_text("AB中");
        let (out, ell, used) = truncate_vertical_segs(
            &segs,
            22,
            |s| s.chars().count() as i32 * 10,
            |s| s.chars().count() as i32 * 6,
        );
        assert!(!ell, "恰好填满上限不得标记截断");
        assert_eq!(used, 22, "恰好填满 ⇒ 已用长度 = 上限");
        assert_eq!(out, segs);
    }

    #[test]
    fn truncation_with_zero_limit_drops_everything_and_marks_ellipsis() {
        // 上限 0 ⇒ 一个字都放不下 ⇒ 必须标记截断（调用方据此补 `…`），
        // 而不是悄悄返回空段让人以为「文本本来就是空的」
        let segs = split_vertical_text("AB中");
        let (out, ell, used) = truncate_vertical_segs(
            &segs,
            0,
            |s| s.chars().count() as i32 * 10,
            |s| s.chars().count() as i32 * 6,
        );
        assert!(out.is_empty());
        assert_eq!(used, 0, "一段都没放下 ⇒ 已用长度为 0");
        assert!(ell, "max_len = 0 ⇒ 必须标记截断");
    }

    #[test]
    fn segs_text_round_trips_the_split() {
        let src = "AB中C";
        assert_eq!(segs_text(&split_vertical_text(src)), src);
    }
}
