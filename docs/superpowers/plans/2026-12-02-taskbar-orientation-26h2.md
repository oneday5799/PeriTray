# 任务栏朝向适配（Win11 26H2）Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 让 PeriTray 任务栏内嵌小部件在 Win11 26H2 的底/顶/左/右四种任务栏位置上正确挂载、定位、绘制与交互。

**Architecture:** 新增纯函数「朝向模型」（`taskbar_orientation`）判定横/竖与四边；定位链（槽位/贴靠/钳制/拖拽/命中/UIA 空隙扫描）统一改为「主轴 / 交叉轴」计算，横排路径保持逐像素等价；竖排绘制（设备面板与音乐面板）与竖排文字作为独立渲染路径新增，横排渲染函数不改；运行期用 WinEventHook 即时感知 + 2s 矩形签名轮询兜底触发重排。

**Tech Stack:** Rust（windows-sys / windows-rs）、Win32 GDI 分层窗口（UpdateLayeredWindow）、UI Automation、Tauri commands、原生 JS 设置页。

**Spec:** `docs/superpowers/specs/2026-12-02-taskbar-orientation-26h2-design.md`

## Global Constraints

- 平台：Windows only；**仅主屏 `Shell_TrayWnd`**；副屏任务栏与自动隐藏**不做**（记录为已知限制）。
- **横排行为零变化**：既有 Rust 单测断言逐条不改、`tools/local` 注入脚本判据不变（允许仅同步函数签名/锚点）。
- **符号名不得改名**：`LAST_X` / `DESIRED_W` / `SLOT_X` / `SLOT_W` / `CLAMP_REL_X` 所在函数 `clamp_rel_x` / `align_in_slot` / `auto_gap` / `resolve_rel_x` / `widget_y_offset` 等是 `tools/comment-invariants.txt` 的登记锚点，改名即闸门转红。↳ 只改**文档语义**与**局部变量名**。
- 修改既有函数时**保留原文档注释块**（登记表按锚点统计 `✓`/`✗`，计数只增不减）；只替换实现体。
- 注释：中文；`// ── 分区 ──`；符号白名单仅 `✓` `✗` `⚠` `↔`；`⚠` 用裸字符（U+26A0）；同行不得多符号/连用。
- 提交：`<type>(<scope>): <中文一句话>`；**一个提交一个主题**；type 不含 `build`；未推送的提交允许 `--amend` 补同一主题；body 只写结论 + `→ Wiki NN §x.y` 指针，≤60 行 / ≤3000 字符。
  ⚠ 本计划执行时的 `git commit` 步骤**仍需按用户当次授权**执行（仓库规则：不擅自提交）。
- 每批完成 = 回归段（四道闸门 + 既有测试）+ 验收段（本批可证伪验证），缺一不可。验证必须标注 `命令` / `注入` / `评审`。
- 闸门命令（全部在仓库根或 `src-tauri/` 下）：
  - `node tools/check.mjs`
  - `node tools/check-comment-invariants.mjs`
  - `cd src-tauri && cargo fmt --check`
  - `node tools/check-rust-warnings.mjs`
  - `node tools/check-clippy.mjs --optional`
  - 单测：`cd src-tauri && cargo test`
- 真机验收环境：用户的 Win11 26H2 真机（可切换任务栏四向）。Win10 / 非 26H2 机器只能跑单测与闸门。

---

### Task 0: 26H2 顶部任务栏基线验证（手动，无代码）

**Files:** 无（验证记录写入本任务勾注）

**Interfaces:**
- Consumes: 当前 `main` 构建
- Produces: 「顶部任务栏现状是否已可用」的结论，决定 Task 3 是否需要补丁

- [ ] **Step 1: 构建并运行**

```bash
npm run tauri dev
```

- [ ] **Step 2: 在 26H2 真机切到「顶部」任务栏**

设置 > 个性化 > 任务栏 > 任务栏行为 > 任务栏位置 > 顶部。

- [ ] **Step 3: 逐项记录（评审）**

记录下列各项是否正常，写进本任务下方或临时笔记：

1. 小部件是否挂载并出现在顶部任务栏内；
2. `fixed_center` / `auto_left` / `auto_right` / `drag` 四档位置是否正确；
3. hover 底衬、tooltip 是否出现在任务栏**下方**（屏幕内侧）；
4. 滚轮调音量是否命中；
5. 音乐 ↔ 设备切换是否正常。

预期：顶部为横排，定位相对父窗客户区、tooltip 已有上下分支 ⇒ 大概率已可用。
若某项失败，在 Task 3 的「顶部补丁」步骤中按失败点修；若全部正常，把本任务标为**回归项**。

- [ ] **Step 4: 记录结论**

在本任务勾选项下写一行：`顶部基线：全部正常 / 失败项=<列表>`。这行结论进 Task 3 的 commit body 或 Wiki 15 新章节。

---

### Task 1: 朝向模型纯函数模块

**Files:**
- Create: `src-tauri/src/taskbar_orientation.rs`
- Modify: `src-tauri/src/main.rs:4-42`（`mod` 列表加一行）
- Test: 同文件 `#[cfg(test)] mod tests`

**Interfaces:**
- Consumes: 无
- Produces:
  - `pub enum Orientation { Horizontal, Vertical }`
  - `pub enum TaskbarEdge { Bottom, Top, Left, Right }`
  - `pub fn orientation_of(left: i32, top: i32, w: i32, h: i32) -> Orientation`
  - `pub fn edge_of(left: i32, top: i32, w: i32, h: i32, screen_w: i32, screen_h: i32) -> TaskbarEdge`
  - `pub fn main_len(o: Orientation, w: i32, h: i32) -> i32`
  - `pub fn cross_len(o: Orientation, w: i32, h: i32) -> i32`
  - `pub fn main_origin(o: Orientation, left: i32, top: i32) -> i32`
  - `pub fn point_main(o: Orientation, x: i32, y: i32) -> i32`
  - `pub fn client_pos(o: Orientation, main_off: i32, cross_off: i32) -> (i32, i32)`
  - `pub fn cross_offset(o: Orientation, cross_len: i32, thickness: i32) -> i32`
  - `pub fn main_span(o: Orientation, left: i32, top: i32, right: i32, bottom: i32) -> (i32, i32)`

- [ ] **Step 1: 写失败测试**

`src-tauri/src/taskbar_orientation.rs` 末尾：

```rust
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
        assert_eq!(cross_offset(Orientation::Horizontal, 60, 50), 5);
        assert_eq!(cross_offset(Orientation::Vertical, 48, 50), 0);
    }

    #[test]
    fn main_span_uses_the_main_edges() {
        assert_eq!(main_span(Orientation::Horizontal, 10, 20, 40, 80), (10, 40));
        assert_eq!(main_span(Orientation::Vertical, 10, 20, 40, 80), (20, 80));
    }
}
```

- [ ] **Step 2: 运行测试确认失败**

```bash
cd src-tauri && cargo test orientation_uses_the_long_axis
```

Expected: 编译失败 `cannot find function orientation_of`。

- [ ] **Step 3: 写最小实现**

文件头与实现：

```rust
//! 任务栏朝向模型：把「横/竖 + 四边」从任务栏矩形里解出来。
//!
//! 加载序 N/N · 提供：`orientation_of()` / `edge_of()` / 主轴换算
//! 依赖：无（纯函数，可单测）
//!
//! ✓ 判据（唯一实现点）：`h > w` ⇒ 竖排；否则横排（正方形按横排）。
//!   四边用任务栏中心与屏幕中心比较 —— ✗ 不得用 `tb_top > 魔数` 判边，
//!   本机实测 `tb_top = 1380`，阈值略小就会判成「在上边」。
//! ✓ 主轴/交叉轴：横排 main=宽、cross=高；竖排 main=高、cross=宽。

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

/// 交叉轴上把 `thickness` 居中；任务栏比内容还窄时钳 0。
pub fn cross_offset(o: Orientation, cross_len: i32, thickness: i32) -> i32 {
    ((cross_len - thickness) / 2).max(0)
}

/// 矩形在主轴上的 `(起点, 终点)`（屏幕坐标）。
pub fn main_span(o: Orientation, left: i32, top: i32, right: i32, bottom: i32) -> (i32, i32) {
    match o {
        Orientation::Horizontal => (left, right),
        Orientation::Vertical => (top, bottom),
    }
}
```

- [ ] **Step 4: 注册模块**

`src-tauri/src/main.rs` 的 `mod` 列表中（`mod taskbar_music;` 附近）加：

```rust
mod taskbar_orientation;
```

- [ ] **Step 5: 运行测试确认通过**

```bash
cd src-tauri && cargo test taskbar_orientation
```

Expected: 7 passed。

- [ ] **Step 6: 回归段**

```bash
node tools/check.mjs
node tools/check-comment-invariants.mjs
cd src-tauri && cargo fmt --check && cargo test
```

Expected: 全绿（既有测试不受影响）。

- [ ] **Step 7: 提交（需用户授权）**

```bash
git add src-tauri/src/taskbar_orientation.rs src-tauri/src/main.rs
git commit -m "feat(taskbar): 新增任务栏朝向模型与主轴换算"
```

body 示例（结论 + 指针）：

```text
朝上/下/左/右由任务栏矩形与屏幕中心判定，横竖由长短轴判定，均收敛到纯函数单一实现点。

验证：cargo test taskbar_orientation（7 项）；四道闸门全绿。
→ Wiki 15 §朝向模型
```

---

### Task 2: UIA 空隙扫描主轴化

**Files:**
- Modify: `src-tauri/src/taskbar_layout.rs:315-407`（`auto_slot` / 两个扫描器）
- Modify: `src-tauri/src/taskbar_widget.rs:4925-4979`（`auto_gap` 调用方）
- Test: `src-tauri/src/taskbar_layout.rs` 既有 `mod tests`

**Interfaces:**
- Consumes: `taskbar_orientation::{Orientation, main_len}`
- Produces:
  - `pub fn find_free_interval_1d(start: i32, end: i32, occupied: &[(i32, i32)], want_w: i32, margin: i32) -> Option<(i32, i32)>`
  - `pub fn find_free_interval_from_right_1d(start: i32, end: i32, occupied: &[(i32, i32)], want_w: i32, margin: i32) -> Option<(i32, i32)>`
  - `pub fn project_main_spans(orient: Orientation, occupied: &[Rect]) -> Vec<(i32, i32)>`
  - `pub fn auto_slot_on_axis(orient: Orientation, bar_main_start: i32, bar_main_len: i32, want_w: i32, margin: i32, prefer_right: bool) -> Option<(i32, i32)>`
  - `auto_slot` 保留旧签名（登记锚点），内部转为 1D 版本
  - `auto_gap(orient: Orientation, bar_main_start: i32, bar_main_len: i32) -> Option<(i32, i32)>`

- [ ] **Step 1: 写失败测试**

在 `taskbar_layout.rs` 的 `mod tests` 内追加：

```rust
#[test]
fn vertical_projection_scans_the_y_axis() {
    // 左侧任务栏：48 宽 × 1440 高，顶部有 0..200 的图标占位
    let occupied = [Rect { left: 0, top: 0, right: 48, bottom: 200 }];
    let spans: Vec<(i32, i32)> = occupied.iter().map(|r| (r.top, r.bottom)).collect();
    let got = find_free_interval_1d(0, 1440, &spans, 300, 10);
    // 空隙起点 = 200 + margin
    assert_eq!(got, Some((210, 300)));
}

#[test]
fn vertical_right_preference_takes_the_bottom_gap() {
    let occupied = [Rect { left: 0, top: 0, right: 48, bottom: 200 }];
    let spans: Vec<(i32, i32)> = occupied.iter().map(|r| (r.top, r.bottom)).collect();
    let got = find_free_interval_from_right_1d(0, 1440, &spans, 300, 10);
    assert_eq!(got, Some((1130, 300)));
}

#[test]
fn projection_uses_main_axis_edges() {
    use crate::taskbar_orientation::Orientation;
    let occupied = [Rect { left: 0, top: 0, right: 48, bottom: 200 }];
    assert_eq!(
        project_main_spans(Orientation::Horizontal, &occupied),
        vec![(0, 48)]
    );
    assert_eq!(
        project_main_spans(Orientation::Vertical, &occupied),
        vec![(0, 200)]
    );
}
```

- [ ] **Step 2: 运行测试确认失败**

```bash
cd src-tauri && cargo test vertical_projection_scans_the_y_axis
```

Expected: 编译失败 `find_free_interval_1d` 不存在。

- [ ] **Step 3: 实现 1D 扫描器并让旧函数委托**

`taskbar_layout.rs` 中新增（放在 `find_free_interval` 前）：

```rust
/// 一维空隙扫描（与朝向无关的**唯一算法**）。
///
/// ✓ 判据与旧 `find_free_interval` 逐条相同：占用区间两侧各扩 `margin`、
///   取最左的、放得下完整 `want_w` 的那个；放不下就不避让。
/// ✗ 不缩进窄空隙（53px 窄槽截断内容曾被用户否决）。
pub fn find_free_interval_1d(
    start: i32,
    end: i32,
    occupied: &[(i32, i32)],
    want_w: i32,
    margin: i32,
) -> Option<(i32, i32)> {
    let start = start + margin;
    let end = end - margin;
    if end <= start || want_w <= 0 {
        return None;
    }
    let mut intervals: Vec<(i32, i32)> = occupied
        .iter()
        .map(|(a, b)| ((a - margin).max(start), (b + margin).min(end)))
        .filter(|(a, b)| b > a)
        .collect();
    intervals.sort_unstable();
    let mut cursor = start;
    for (a, b) in intervals {
        if a > cursor && a - cursor >= want_w {
            return Some((cursor, a - cursor));
        }
        cursor = cursor.max(b);
    }
    if end - cursor >= want_w {
        return Some((cursor, end - cursor));
    }
    None
}

/// 一维镜像扫描：取最右的空隙。**镜像轴必须是区间中线**（`start + end`），
/// ✗ 不得以 0 为轴（副屏任务栏整体为负，会映到框外）。
pub fn find_free_interval_from_right_1d(
    start: i32,
    end: i32,
    occupied: &[(i32, i32)],
    want_w: i32,
    margin: i32,
) -> Option<(i32, i32)> {
    let axis = start + end;
    let mirrored: Vec<(i32, i32)> = occupied
        .iter()
        .map(|(a, b)| (axis - b, axis - a))
        .collect();
    let (g0, gw) = find_free_interval_1d(start, end, &mirrored, want_w, margin)?;
    Some((axis - g0 - gw, gw))
}
```

把旧 `find_free_interval` 的函数体替换为委托（**保持函数名与文档锚点**）：

```rust
pub fn find_free_interval(
    bar_left: i32,
    bar_w: i32,
    occupied: &[Rect],
    want_w: i32,
    margin: i32,
) -> Option<(i32, i32)> {
    let spans: Vec<(i32, i32)> = occupied.iter().map(|r| (r.left, r.right)).collect();
    find_free_interval_1d(bar_left, bar_left + bar_w, &spans, want_w, margin)
}
```

`find_free_interval_from_right` 同样改为：

```rust
pub fn find_free_interval_from_right(
    bar_left: i32,
    bar_w: i32,
    occupied: &[Rect],
    want_w: i32,
    margin: i32,
) -> Option<(i32, i32)> {
    let spans: Vec<(i32, i32)> = occupied.iter().map(|r| (r.left, r.right)).collect();
    find_free_interval_from_right_1d(bar_left, bar_left + bar_w, &spans, want_w, margin)
}
```

新增按朝向取数（探针缓存仍是完整 `Rect`，投影发生在这里）：

```rust
/// 把占用矩形投影到主轴区间（纯函数，可单测）。
pub fn project_main_spans(
    orient: crate::taskbar_orientation::Orientation,
    occupied: &[Rect],
) -> Vec<(i32, i32)> {
    use crate::taskbar_orientation::Orientation;
    occupied
        .iter()
        .map(|r| match orient {
            Orientation::Horizontal => (r.left, r.right),
            Orientation::Vertical => (r.top, r.bottom),
        })
        .collect()
}

/// 按朝向投影占用块后求空隙。**只读缓存**，主线程可调。
pub fn auto_slot_on_axis(
    orient: crate::taskbar_orientation::Orientation,
    bar_main_start: i32,
    bar_main_len: i32,
    want_w: i32,
    margin: i32,
    prefer_right: bool,
) -> Option<(i32, i32)> {
    let guard = crate::state::lock_unpoisoned(&CACHE);
    let p = guard.as_ref()?;
    if !p.reliable || p.stamp.elapsed() > Duration::from_millis(TTL_MS) {
        return None;
    }
    let spans = project_main_spans(orient, &p.rects);
    let start = bar_main_start;
    let end = bar_main_start + bar_main_len;
    if prefer_right {
        find_free_interval_from_right_1d(start, end, &spans, want_w, margin)
    } else {
        find_free_interval_1d(start, end, &spans, want_w, margin)
    }
}
```

旧 `auto_slot` 保留并委托（它仍是登记锚点，且被旧测试引用）：

```rust
pub fn auto_slot(
    bar_left: i32,
    bar_w: i32,
    want_w: i32,
    margin: i32,
    prefer_right: bool,
) -> Option<(i32, i32)> {
    auto_slot_on_axis(
        crate::taskbar_orientation::Orientation::Horizontal,
        bar_left,
        bar_w,
        want_w,
        margin,
        prefer_right,
    )
}
```

- [ ] **Step 4: 运行测试确认通过**

```bash
cd src-tauri && cargo test free_interval && cargo test vertical_
```

Expected: 全绿（含既有 `free_interval_*` 用例）。

- [ ] **Step 5: 写 `auto_gap` 的失败测试（widget 侧）**

在 `taskbar_widget.rs` 的 `mod tests` 内追加：

```rust
#[test]
fn auto_gap_passes_main_axis_metrics_to_the_probe() {
    // auto_gap 读配置；测试必须先就绪配置，否则 with_config 会 panic
    crate::config::ensure_config_ready();
    // 只验证参数映射：探针未启动时必然返回 None，但日志分支不得 panic
    assert!(auto_gap(crate::taskbar_orientation::Orientation::Vertical, 0, 1440).is_none());
}
```

Expected: 编译失败（`auto_gap` 仍是旧签名）。

- [ ] **Step 6: 修改 `auto_gap` 签名与调用**

`taskbar_widget.rs:4925`：

```rust
#[cfg(target_os = "windows")]
fn auto_gap(
    orient: crate::taskbar_orientation::Orientation,
    bar_main_start: i32,
    bar_main_len: i32,
) -> Option<(i32, i32)> {
    let (wanted, prefer_right) = crate::config::with_config(|c| {
        (
            matches!(c.taskbar_position.as_str(), "auto_left" | "auto_right"),
            c.taskbar_position == "auto_right",
        )
    });
    if !wanted {
        SLOT_IS_GAP.store(false, Ordering::Release);
        return None;
    }
    let want = DESIRED_W.load(Ordering::Acquire);
    let margin = auto_gap_margin_px(&Metrics::current_content());
    let got = if want > 0 {
        crate::taskbar_layout::auto_slot_on_axis(
            orient,
            bar_main_start,
            bar_main_len,
            want,
            margin,
            prefer_right,
        )
    } else {
        None
    };
    // 日志分支保持原文案，仅把「任务栏宽」改为「任务栏主轴长」
    // （正文与原文逐字一致，只替换变量名；锚点文档不删）
    let before = SLOT_IS_GAP.load(Ordering::Acquire);
    let now = got.is_some();
    SLOT_IS_GAP.store(now, Ordering::Release);
    let first = !LOGGED_DECISION.swap(true, Ordering::AcqRel);
    if first || before != now {
        let side = if prefer_right { "靠右" } else { "靠左" };
        match got {
            Some((x, w)) => append_log(&format!(
                "[widget] 自动避让({side}): 命中空隙 x={x} w={w} 期望宽={want} 主轴长={bar_main_len}"
            )),
            None => append_log(&format!(
                "[widget] 自动避让({side}): 退回整条任务栏（期望宽={want} 主轴长={bar_main_len}）\
                 —— 原因={}",
                if want <= 0 {
                    "期望宽度未知（本帧才画出来）"
                } else if !crate::taskbar_layout::probe_started() {
                    "探针线程未启动"
                } else {
                    "探针无数据/不可信，或空隙放不下"
                }
            )),
        }
    }
    got
}
```

- [ ] **Step 7: 运行失败测试并确认转绿**

```bash
cd src-tauri && cargo test auto_gap
```

Expected: PASS。

- [ ] **Step 8: 暂不改 `find_widget_slot`**

`find_widget_slot` 仍在 Task 3 统一改，此任务只保证扫描层与 `auto_gap` 新签名可用；Task 3 会更新其调用。为保证本任务可编译，先在 `find_widget_slot` 里临时按横排调用：

```rust
if let Some(gap) = auto_gap(
    crate::taskbar_orientation::Orientation::Horizontal,
    left,
    w,
) {
    return Some(gap);
}
```

- [ ] **Step 9: 回归段 + 提交（需用户授权）**

```bash
node tools/check.mjs && node tools/check-comment-invariants.mjs
cd src-tauri && cargo fmt --check && cargo test
git add src-tauri/src/taskbar_layout.rs src-tauri/src/taskbar_widget.rs
git commit -m "refactor(taskbar): UIA 空隙扫描支持主轴投影"
```

---

### Task 3: 定位链主轴化（槽位 / 贴靠 / 钳制 / 拖拽 / 交叉轴）

**Files:**
- Modify: `src-tauri/src/taskbar_widget.rs`
  - `find_widget_slot` :4858
  - `widget_y_offset` :4784（保留函数名，改语义）
  - `draw_items_render` :5984-6038、:6216/:6274
  - `draw_music_render` :1321-1358、:1695
  - `drag_begin` :5734、`drag_move` :5760、`drag_finish` :5803、`window_parent_x` :5715
  - `draw_blank` :6285
  - `spawn_widget` :3626-3644（初始尺寸）
  - `advance_switch_target` :461-492（竖排跳过滑动动画）
- Test: 同文件 `mod tests`

**Interfaces:**
- Consumes: Task 1 全部轴函数；Task 2 的 `auto_gap` 新签名
- Produces:
  - `fn current_orientation() -> Orientation`
  - `fn current_edge() -> TaskbarEdge`
  - `fn widget_y_offset()` 语义改为「交叉轴居中偏移」
  - 拖拽原子量 `DRAG_ORIGIN_CURSOR_X` / `DRAG_ORIGIN_WIN_X` 语义改为主轴分量（**名字不变**）

- [ ] **Step 1: 写失败测试（纯函数）**

在 `taskbar_widget.rs` 的 `mod tests` 内追加：

```rust
#[test]
fn widget_offset_centers_on_the_cross_axis() {
    // 横排：任务栏高 60、底衬 50 ⇒ 偏移 5（与旧行为逐字相同）
    assert_eq!(
        crate::taskbar_orientation::cross_offset(
            crate::taskbar_orientation::Orientation::Horizontal,
            60,
            50
        ),
        5
    );
    // 竖排：任务栏宽 48、底衬 50 ⇒ 0，不得为负
    assert_eq!(
        crate::taskbar_orientation::cross_offset(
            crate::taskbar_orientation::Orientation::Vertical,
            48,
            50
        ),
        0
    );
}

#[test]
fn vertical_drag_target_maps_main_to_y() {
    use crate::taskbar_orientation::{client_pos, Orientation};
    assert_eq!(client_pos(Orientation::Vertical, 300, 2), (2, 300));
}
```

- [ ] **Step 2: 运行确认失败或未实现**

```bash
cd src-tauri && cargo test widget_offset_centers_on_the_cross_axis
```

Expected: 编译失败（`cross_offset` 尚未被使用也能编译，故此处若已通过，把本步记为「回归项」并继续）。

- [ ] **Step 3: 加朝向入口**

在 `taskbar_rect()` 之后（:4773 附近）加：

```rust
/// 当前任务栏朝向。取不到任务栏矩形时按横排回落。
#[cfg(target_os = "windows")]
fn current_orientation() -> crate::taskbar_orientation::Orientation {
    match taskbar_rect() {
        Some((l, t, w, h)) => crate::taskbar_orientation::orientation_of(l, t, w, h),
        None => crate::taskbar_orientation::Orientation::Horizontal,
    }
}

/// 当前任务栏所在边。取不到矩形时按底部回落（旧行为）。
#[cfg(target_os = "windows")]
pub(crate) fn current_edge() -> crate::taskbar_orientation::TaskbarEdge {
    let (sw, sh) = screen_size();
    match taskbar_rect() {
        Some((l, t, w, h)) => crate::taskbar_orientation::edge_of(l, t, w, h, sw, sh),
        None => crate::taskbar_orientation::TaskbarEdge::Bottom,
    }
}
```

- [ ] **Step 4: 改 `widget_y_offset`（保留函数名）**

```rust
/// widget 在任务栏厚度方向的**居中偏移**（父窗客户区坐标，物理像素）。
///
/// ✓ 横排 = 旧「垂直居中」；竖排 = 在任务栏宽度内居中厚度。
/// ⚠ 任务栏比 widget 还薄时钳 0，不产生负偏移。
#[cfg(target_os = "windows")]
fn widget_y_offset() -> i32 {
    let thickness = Metrics::current().h;
    match taskbar_rect() {
        Some((_, _, w, h)) => {
            let o = crate::taskbar_orientation::orientation_of(0, 0, w, h);
            crate::taskbar_orientation::cross_offset(
                o,
                crate::taskbar_orientation::cross_len(o, w, h),
                thickness,
            )
        }
        None => 0,
    }
}
```

- [ ] **Step 5: 改 `find_widget_slot`**

```rust
#[cfg(target_os = "windows")]
fn find_widget_slot() -> Option<(i32, i32)> {
    let (left, top, w, h) = taskbar_rect()?;
    let o = crate::taskbar_orientation::orientation_of(left, top, w, h);
    let main_start = crate::taskbar_orientation::main_origin(o, left, top);
    let main_len = crate::taskbar_orientation::main_len(o, w, h);
    if main_len <= 0 {
        return None;
    }
    if let Some(gap) = auto_gap(o, main_start, main_len) {
        return Some(gap);
    }
    Some((main_start, main_len))
}
```

⚠ `SLOT_X` / `SLOT_W` 保留名字，但从此存**主轴**屏幕坐标与主轴长；文档注释同步改口径。

- [ ] **Step 6: 改两个绘制函数的定位块**

⚠ 两个函数都**保留原文档注释与函数体里既有的 `✓`/`✗` 注释行**（登记表计数），只替换下面列出的表达式与局部变量。

`draw_items_render`（约 :5984-6016）替换为：

```rust
let (position, custom_x) =
    crate::config::with_config(|c| (c.taskbar_position.clone(), c.taskbar_custom_x));
let locked = position_locked(&position);
let (tb_left, tb_top, tb_w, tb_h) = match taskbar_rect() {
    Some(v) => v,
    None => (0, 0, i32::MAX, i32::MAX),
};
let orient = crate::taskbar_orientation::orientation_of(tb_left, tb_top, tb_w, tb_h);
let tb_main_start = crate::taskbar_orientation::main_origin(orient, tb_left, tb_top);
let tb_main_len = crate::taskbar_orientation::main_len(orient, tb_w, tb_h);
let slot_rel_x = SLOT_X.load(Ordering::Acquire) - tb_main_start;
let slot_w = SLOT_W.load(Ordering::Acquire);
DESIRED_W.store(desired_w, Ordering::Release);
let total_w = fit_width(desired_w, slot_w, tb_main_len, &m);
let edge_margin = m.dip(EDGE_MARGIN_DIP);
let position = effective_position(&position, SLOT_IS_GAP.load(Ordering::Acquire));
let aligned = align_in_slot(slot_rel_x, slot_w, total_w, position, edge_margin);
let rel_x = resolve_rel_x(
    locked,
    aligned,
    custom_x,
    LAST_X.load(Ordering::Acquire),
    total_w,
    tb_main_len,
);
LAST_X.store(rel_x, Ordering::Release);
// ⚠ 竖排渲染在 Task 7 接入；此前竖排一律画 blank（避免横条位图溢出窄条）
if orient == crate::taskbar_orientation::Orientation::Vertical {
    return Painted::Committed(draw_blank(hwnd, m.pad_x * 2));
}
```

`draw_music_render`（约 :1321-1346）做同样替换（`m` → `m_art` 的 `edge_margin` 保持原样），并在同样的竖排分支返回 `Painted::Committed(draw_blank(hwnd, m_art.pad_x * 2))`（Task 8 换成真绘制）。

- [ ] **Step 7: 改 commit 与 `draw_bare` 空帧**

两个绘制函数末尾的 `ffi::commit(hwnd, &dib, rel_x, widget_y_offset())` 改为：

```rust
let cross_off = widget_y_offset();
let (win_x, win_y) = crate::taskbar_orientation::client_pos(orient, rel_x, cross_off);
let ok = unsafe { ffi::commit(hwnd as _, &dib, win_x, win_y) };
```

`draw_switch_transition` 的 commit 同样加 `client_pos`（竖排该路径不会走到，见 Step 9）。

`draw_blank`（:6285）改为朝向感知（**保留其上方原文档注释块**）：

```rust
fn draw_blank(hwnd: *mut core::ffi::c_void, main_len: i32) -> bool {
    let main_len = main_len.max(1);
    let m = Metrics::current();
    let orient = current_orientation();
    let (w, h) = match orient {
        crate::taskbar_orientation::Orientation::Horizontal => (main_len, m.h),
        crate::taskbar_orientation::Orientation::Vertical => (m.h, main_len),
    };
    let Some(dib) = (unsafe { ffi::create_dib(w, h) }) else {
        return false;
    };
    unsafe {
        let px = std::slice::from_raw_parts_mut(dib.bits, (w * h) as usize);
        px.fill(0);
    }
    publish_item_rects(&[]);
    crate::taskbar_tooltip::sync(hwnd as _, &[]);
    let (x, y) = crate::taskbar_orientation::client_pos(orient, 0, widget_y_offset());
    let ok = unsafe { ffi::commit(hwnd as _, &dib, x, y) };
    unsafe { ffi::free_dib(&dib) };
    crate::taskbar_tooltip::dev_force_show(hwnd as _);
    ok
}
```

- [ ] **Step 8: 拖拽主轴化**

`window_parent_x` 改为：

```rust
/// 读窗口当前的父窗客户区**主轴坐标**（物理像素）。
#[cfg(target_os = "windows")]
fn window_parent_x(hwnd: *mut core::ffi::c_void) -> Option<i32> {
    let (screen_left, screen_top, _, _) = window_screen_rect(hwnd)?;
    let parent = unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetParent(hwnd) };
    if parent.is_null() {
        return None;
    }
    let mut pt = windows_sys::Win32::Foundation::POINT {
        x: screen_left,
        y: screen_top,
    };
    if unsafe { windows_sys::Win32::Graphics::Gdi::ScreenToClient(parent, &mut pt) } == 0 {
        return None;
    }
    Some(crate::taskbar_orientation::point_main(
        current_orientation(),
        pt.x,
        pt.y,
    ))
}
```

`drag_begin`：`DRAG_ORIGIN_CURSOR_X.store(point_main(orient, pt.x, pt.y), ...)`。

`drag_move`：

```rust
fn drag_move(hwnd: *mut core::ffi::c_void) {
    if !DRAG_ACTIVE.load(Ordering::Acquire) {
        return;
    }
    let mut pt = windows_sys::Win32::Foundation::POINT { x: 0, y: 0 };
    if unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut pt) } == 0 {
        return;
    }
    let orient = current_orientation();
    let Some((_, _, win_w, win_h)) = window_screen_rect(hwnd) else {
        return;
    };
    let Some((tb_left, tb_top, tb_w, tb_h)) = taskbar_rect() else {
        return;
    };
    let tb_main_len = crate::taskbar_orientation::main_len(orient, tb_w, tb_h);
    let win_main = crate::taskbar_orientation::main_len(orient, win_w, win_h);
    let dx = crate::taskbar_orientation::point_main(orient, pt.x, pt.y)
        - DRAG_ORIGIN_CURSOR_X.load(Ordering::Acquire);
    let wanted = DRAG_ORIGIN_WIN_X.load(Ordering::Acquire) + dx;
    let rel_main = clamp_rel_x(wanted, win_main, tb_main_len);
    let (win_x, win_y) =
        crate::taskbar_orientation::client_pos(orient, rel_main, widget_y_offset());
    unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::SetWindowPos(
            hwnd,
            std::ptr::null_mut(),
            win_x,
            win_y,
            0,
            0,
            windows_sys::Win32::UI::WindowsAndMessaging::SWP_NOSIZE
                | windows_sys::Win32::UI::WindowsAndMessaging::SWP_NOZORDER
                | windows_sys::Win32::UI::WindowsAndMessaging::SWP_NOACTIVATE,
        );
    }
    LAST_X.store(rel_main, Ordering::Release);
}
```

`drag_finish` 同理：用 `win_main` / `tb_main_len` 调 `clamp_rel_x`，`taskbar_custom_x` 写主轴偏移。

- [ ] **Step 9: 竖排跳过面板滑动动画**

`advance_switch_target` 的 ② 分支（:485）改为：

```rust
let anim_ok = current_orientation()
    != crate::taskbar_orientation::Orientation::Vertical
    && begin_switch_anim(hwnd, from, other);
if !anim_ok {
    FORCE_REPAINT.store(true, Ordering::Release);
    refresh_async();
}
```

并在 `begin_switch_anim` 文档加一句：竖排不做横向滑动（调用方已挡），竖排渲染路径只接受 `publish = true`。

- [ ] **Step 10: 初建窗口尺寸按朝向**

`spawn_widget` 第 4 步后（:3627 之后）加：

```rust
// 竖排占位尺寸：厚度在 x、主轴在 y；首帧 commit 会给出真实尺寸
if current_orientation() == crate::taskbar_orientation::Orientation::Vertical {
    let m = Metrics::current();
    unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::SetWindowPos(
            hwnd,
            std::ptr::null_mut(),
            0,
            0,
            m.h,
            1,
            windows_sys::Win32::UI::WindowsAndMessaging::SWP_NOMOVE
                | windows_sys::Win32::UI::WindowsAndMessaging::SWP_NOZORDER
                | windows_sys::Win32::UI::WindowsAndMessaging::SWP_NOACTIVATE,
        );
    }
}
```

- [ ] **Step 11: 跑测试与闸门**

```bash
cd src-tauri && cargo fmt && cargo test
node tools/check.mjs && node tools/check-comment-invariants.mjs
```

Expected: 全绿。横排定位日志（verbose）在真机上与改动前逐值一致（评审：同机同档对比日志）。

- [ ] **Step 12: 真机回归（命令 + 评审）**

在 **26H2 底部 + 顶部**位置，逐一验证 `fixed_left/center/right`、`auto_left/right`、`drag`、滚轮、tooltip；与 Task 0 记录逐项对比。

- [ ] **Step 13: 提交（需用户授权）**

```bash
git add src-tauri/src/taskbar_widget.rs
git commit -m "refactor(taskbar): 定位与拖拽改为主轴/交叉轴计算"
```

body：说明横排等价（`widget_y_offset` 横排仍得 5px）、竖排语义、顶部基线结论。

---

### Task 4: 命中 / 锚点 / 悬停主轴化

**Files:**
- Modify: `src-tauri/src/taskbar_widget.rs`
  - `hovered_item_index` :7016
  - `item_rect_on_screen` :2034
  - `item_anchor_screen` :2056（委托不变）
- Test: 同文件 `mod tests`

**Interfaces:**
- Consumes: Task 1 `current_orientation` / `point_main` / `main_span`
- Produces:
  - `pub fn item_rect_on_screen(index: usize) -> Option<(i32, i32)>` 返回**主轴** `(屏幕起点, 主轴长)`
  - `fn screen_main_anchor(o, win: (i32, i32, i32, i32), r: &(i32, i32, i32, i32)) -> (i32, i32)`（纯函数，可测）

- [ ] **Step 1: 写失败测试**

```rust
#[test]
fn screen_anchor_switches_axis_for_vertical() {
    use crate::taskbar_orientation::{screen_main_anchor, Orientation};
    let win = (100, 200, 50, 600);
    let r = (0, 40, 50, 140);
    assert_eq!(screen_main_anchor(Orientation::Horizontal, win, &r), (100, 50));
    assert_eq!(screen_main_anchor(Orientation::Vertical, win, &r), (240, 100));
}
```

⚠ 该函数放 `taskbar_orientation.rs`（纯函数），签名：

```rust
pub fn screen_main_anchor(
    o: Orientation,
    win: (i32, i32, i32, i32),
    r: &(i32, i32, i32, i32),
) -> (i32, i32)
```

用元组而非 `RECT`，避免模块依赖 windows-sys（测试更纯）。调用点把 `RECT` 展开成 `(r.left, r.top, r.right, r.bottom)`。

- [ ] **Step 2: 实现 `screen_main_anchor`（taskbar_orientation.rs）**

```rust
/// 客户区矩形在屏幕上的主轴 `(起点, 长度)`。
pub fn screen_main_anchor(
    o: Orientation,
    win: (i32, i32, i32, i32),
    r: &(i32, i32, i32, i32),
) -> (i32, i32) {
    let (wx, wy, _, _) = win;
    match o {
        Orientation::Horizontal => (wx + r.0, r.2 - r.0),
        Orientation::Vertical => (wy + r.1, r.3 - r.1),
    }
}
```

- [ ] **Step 3: 改 `item_rect_on_screen`**

```rust
pub fn item_rect_on_screen(index: usize) -> Option<(i32, i32)> {
    let rects = crate::state::lock_unpoisoned(&LAST_ITEM_RECTS);
    let r = *rects.get(index)?;
    let (wx, wy, w, h) = window_screen_rect(WIDGET_HWND.load(Ordering::SeqCst) as _)?;
    let o = current_orientation();
    // ✗ 拒绝占位矩形：判**主轴**长度（横排看宽、竖排看高），
    //   竖排占位是 (m.h, 1)，只看宽会把占位当有效尺寸。
    if crate::taskbar_orientation::main_len(o, w, h) <= 1 {
        return None;
    }
    Some(crate::taskbar_orientation::screen_main_anchor(
        o,
        (wx, wy, w, h),
        &(r.left, r.top, r.right, r.bottom),
    ))
}
```

- [ ] **Step 4: 改 `hovered_item_index`**

```rust
fn hovered_item_index(cursor: Option<(i32, i32)>, win_rect: Option<(i32, i32, i32, i32)>) -> isize {
    let (Some((cx, cy)), Some((wx, wy, _, _))) = (cursor, win_rect) else {
        return -1;
    };
    let o = current_orientation();
    let c = crate::taskbar_orientation::point_main(o, cx, cy);
    let rects = crate::state::lock_unpoisoned(&LAST_ITEM_RECTS);
    for (i, r) in rects.iter().enumerate() {
        let (a, b) = match o {
            crate::taskbar_orientation::Orientation::Horizontal => (wx + r.left, wx + r.right),
            crate::taskbar_orientation::Orientation::Vertical => (wy + r.top, wy + r.bottom),
        };
        if c >= a && c < b {
            return i as isize;
        }
    }
    -1
}
```

- [ ] **Step 5: 测试与闸门**

```bash
cd src-tauri && cargo fmt && cargo test screen_anchor
node tools/check.mjs && node tools/check-comment-invariants.mjs
```

- [ ] **Step 6: 真机验证（注入/命令）**

底部/顶部：hover 索引与 tooltip 归属不变（回归项）。此步竖排尚未出图，竖排 hover 放 Task 7 验收。

- [ ] **Step 7: 提交（需用户授权）**

```bash
git add src-tauri/src/taskbar_widget.rs src-tauri/src/taskbar_orientation.rs
git commit -m "refactor(taskbar): 命中与提示锚点改为主轴坐标"
```

---

### Task 5: 竖排布局几何纯函数

**Files:**
- Modify: `src-tauri/src/taskbar_widget.rs`（`badge_geometry` 之后加竖排几何；`item_rects` 之后加竖排版本）
- Test: 同文件 `mod tests`

**Interfaces:**
- Consumes: `Metrics`、`item_row_texts`
- Produces:
  - `fn vertical_badge_dys(m: &Metrics) -> (i32, i32)`（上/下徽章相对图标顶的偏移）
  - `fn vertical_item_len(m: &Metrics) -> i32`
  - `fn item_rects_vertical(per_item: &[i32], m: &Metrics, thickness: i32) -> Vec<RECT>`
  - `struct VerticalMusicGeometry { total_main: i32, cover: RECT, buttons: [RECT; 3], switch_btn: Option<RECT>, item: RECT }`
  - `fn vertical_music_geometry(...) -> VerticalMusicGeometry`

- [ ] **Step 1: 写失败测试**

```rust
#[test]
fn vertical_item_rects_stack_along_the_main_axis() {
    let m = Metrics::for_dpi(96);
    let per = vec![vertical_item_len(&m), vertical_item_len(&m)];
    let rects = item_rects_vertical(&per, &m, m.h);
    assert_eq!(rects[0].left, 0);
    assert_eq!(rects[0].right, m.h);
    assert_eq!(rects[0].top, m.pad_x);
    assert_eq!(rects[0].bottom, m.pad_x + per[0]);
    assert_eq!(rects[1].top, m.pad_x + per[0] + m.item_gap);
}

#[test]
fn vertical_music_geometry_stacks_everything() {
    let g = vertical_music_geometry(50, 6, 40, 10, 120, 2, 40, 10, 40, 10, true);
    assert_eq!(g.cover.left, 5);
    assert_eq!(g.cover.top, 6);
    assert_eq!(g.item.left, 0);
    assert_eq!(g.item.right, 50);
    assert_eq!(g.buttons[1].top, g.buttons[0].bottom + 10);
    assert!(g.switch_btn.is_some());
    assert!(g.total_main > g.buttons[2].bottom);
}
```

- [ ] **Step 2: 实现几何**

```rust
/// 竖排徽章的纵向偏移（相对条目顶）：图标 → 间隙 → 电量 → 间隙 → 音量。
#[cfg(target_os = "windows")]
fn vertical_badge_dys(m: &Metrics) -> (i32, i32) {
    let BadgeGeometry { h, .. } = badge_geometry(m);
    let gap = m.dip(BADGE_STACK_GAP_DIP);
    let top = m.icon + m.icon_text_gap;
    (top, top + h + gap)
}

/// 竖排单个设备条目的主轴长度。
#[cfg(target_os = "windows")]
fn vertical_item_len(m: &Metrics) -> i32 {
    let BadgeGeometry { h, .. } = badge_geometry(m);
    m.icon + m.icon_text_gap + h * 2 + m.dip(BADGE_STACK_GAP_DIP)
}

/// 竖排逐项矩形：主轴 = top/bottom，交叉轴 = left/right（整条厚度）。
#[cfg(target_os = "windows")]
fn item_rects_vertical(
    per_item: &[i32],
    m: &Metrics,
    thickness: i32,
) -> Vec<windows_sys::Win32::Foundation::RECT> {
    let mut out = Vec::with_capacity(per_item.len());
    let mut cursor = m.pad_x;
    for &len in per_item {
        out.push(windows_sys::Win32::Foundation::RECT {
            left: 0,
            top: cursor,
            right: thickness,
            bottom: cursor + len,
        });
        cursor += len + m.item_gap;
    }
    out
}
```

音乐面板几何：

```rust
#[cfg(target_os = "windows")]
#[derive(Clone, Copy)]
struct VerticalMusicGeometry {
    total_main: i32,
    cover: windows_sys::Win32::Foundation::RECT,
    buttons: [windows_sys::Win32::Foundation::RECT; 3],
    switch_btn: Option<windows_sys::Win32::Foundation::RECT>,
    item: windows_sys::Win32::Foundation::RECT,
}

/// 竖排音乐面板几何：封面 → 歌名 → 歌手 → 三键 → 切换键，全部主轴堆叠。
/// 参数顺序：thickness, pad, cover, cover_gap, text_len, row_gap, btn, gap,
///           switch_px, switch_gap, show_switch
#[cfg(target_os = "windows")]
#[allow(clippy::too_many_arguments)]
fn vertical_music_geometry(
    thickness: i32,
    pad: i32,
    cover: i32,
    cover_gap: i32,
    text_len: i32,
    row_gap: i32,
    btn: i32,
    gap: i32,
    switch_px: i32,
    switch_gap: i32,
    show_switch: bool,
) -> VerticalMusicGeometry {
    let cross = |size: i32| ((thickness - size) / 2).max(0);
    let mut cursor = pad;
    let cover_rect = windows_sys::Win32::Foundation::RECT {
        left: cross(cover),
        top: cursor,
        right: cross(cover) + cover,
        bottom: cursor + cover,
    };
    cursor += cover + cover_gap;
    cursor += text_len + row_gap;
    let mut buttons = [windows_sys::Win32::Foundation::RECT { left: 0, top: 0, right: 0, bottom: 0 }; 3];
    let bx = cross(btn);
    for slot in buttons.iter_mut() {
        *slot = windows_sys::Win32::Foundation::RECT {
            left: bx,
            top: cursor,
            right: bx + btn,
            bottom: cursor + btn,
        };
        cursor += btn + gap;
    }
    let switch_btn = if show_switch {
        let sx = cross(switch_px);
        let r = windows_sys::Win32::Foundation::RECT {
            left: sx,
            top: cursor,
            right: sx + switch_px,
            bottom: cursor + switch_px,
        };
        cursor += switch_px + switch_gap;
        Some(r)
    } else {
        None
    };
    let total_main = cursor + pad - gap;
    VerticalMusicGeometry {
        total_main,
        cover: cover_rect,
        buttons,
        switch_btn,
        item: windows_sys::Win32::Foundation::RECT {
            left: 0,
            top: pad,
            right: thickness,
            bottom: total_main - pad,
        },
    }
}
```

- [ ] **Step 3: 测试转绿**

```bash
cd src-tauri && cargo test vertical_item_rects && cargo test vertical_music_geometry
```

- [ ] **Step 4: 闸门 + 提交（需用户授权）**

```bash
node tools/check.mjs && node tools/check-comment-invariants.mjs
cd src-tauri && cargo fmt --check && cargo test
git add src-tauri/src/taskbar_widget.rs
git commit -m "feat(taskbar): 新增竖排设备与音乐面板布局几何"
```

---

### Task 6: 竖排文字原语（切分 / 测量 / 截断 / 侧躺渲染）

**Files:**
- Modify: `src-tauri/src/taskbar_orientation.rs`（纯切分与截断）
- Modify: `src-tauri/src/taskbar_widget.rs`（GDI 测量/绘制 + `ffi::create_font_rotated`）
- Test: `taskbar_orientation.rs` 与 `taskbar_widget.rs` 的测试模块

**Interfaces:**
- Consumes: `Metrics`、`ffi::{measure_text, render_text_mask, create_font}`
- Produces:
  - `pub enum TextSeg { Cjk(String), Ascii(String) }`
  - `pub fn split_vertical_text(s: &str) -> Vec<TextSeg>`
  - `pub fn vertical_char_step(font_px: i32) -> i32`
  - `pub fn segs_text(segs: &[TextSeg]) -> String`
  - `pub fn truncate_vertical_segs(segs: &[TextSeg], max_len: i32, cjk_measure: impl Fn(&str) -> i32, step: i32, ascii_measure: impl Fn(&str) -> i32) -> (Vec<TextSeg>, bool)`
  - `unsafe fn create_font_rotated(px_height: i32, escapement_tenths: i32) -> HFONT`
  - `fn draw_vertical_text(px, stride, total_main, x_cross, y_main, text, memdc, font, font_rot, color, alpha)`

- [ ] **Step 1: 写失败测试（纯函数）**

`taskbar_orientation.rs`：

```rust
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
    // 12 + round(12/5) = 12 + 3 = 15
    assert_eq!(vertical_char_step(12), 15);
}

#[test]
fn truncation_stops_before_overflow_and_marks_ellipsis() {
    // CJK 每字 10px、ASCII 每字符 6px，上限 25 ⇒ 只能放 "AB" + 1 个汉字? 
    // 这里用 "AB中" 验证：AB=12、中=10 ⇒ 共 22 ≤ 25
    let segs = split_vertical_text("AB中D");
    let (out, ell) = truncate_vertical_segs(
        &segs,
        25,
        |s| s.chars().count() as i32 * 10,
        10,
        |s| s.chars().count() as i32 * 6,
    );
    assert!(ell);
    assert_eq!(out, vec![TextSeg::Ascii("AB".to_string()), TextSeg::Cjk("中".to_string())]);
}
```

- [ ] **Step 2: 实现切分与截断（taskbar_orientation.rs）**

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextSeg {
    Cjk(String),
    Ascii(String),
}

/// 竖排切分：连续 ASCII 合成一段（侧躺），其余每个字符单独一段（逐字竖排）。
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

/// 汉字/非 ASCII 的纵向步进 = 字号 × 1.2（四舍五入）。
pub fn vertical_char_step(font_px: i32) -> i32 {
    font_px + (font_px + 4) / 5
}

/// 按主轴长度上限截断；返回 `(能放下的段, 是否截断)`。
/// ✗ 不硬切半个字形：以「段」为单位截断，截断时由调用方补 `…`。
pub fn truncate_vertical_segs(
    segs: &[TextSeg],
    max_len: i32,
    cjk_measure: impl Fn(&str) -> i32,
    step: i32,
    ascii_measure: impl Fn(&str) -> i32,
) -> (Vec<TextSeg>, bool) {
    let _ = step;
    let mut used = 0;
    let mut out = Vec::new();
    for seg in segs {
        let need = match seg {
            TextSeg::Cjk(s) => cjk_measure(s),
            TextSeg::Ascii(s) => ascii_measure(s),
        };
        if used + need > max_len {
            return (out, true);
        }
        used += need;
        out.push(seg.clone());
    }
    (out, false)
}
```

- [ ] **Step 3: 实现旋转字体与测量/绘制（taskbar_widget.rs ffi）**

在 `create_font` 后加：

```rust
/// 侧躺字体：`escapement` / `orientation` 为 1/10 度（900 = 顺时针 90°）。
///
/// ⚠ 方向必须在真机核对：自上而下读、字形左缘朝上即正确；若镜像则改 2700。
pub unsafe fn create_font_rotated(px_height: i32, escapement_tenths: i32) -> HFONT {
    let face: &[u16] = widget_face();
    CreateFontW(
        -px_height,
        0,
        escapement_tenths,
        escapement_tenths,
        400,
        0,
        0,
        0,
        0x01,
        0,
        0,
        0,
        0,
        face.as_ptr(),
    )
}
```

在 widget 内加绘制（放在 `blit_text_mask` 之后）：

```rust
/// 把竖排文本画进主缓冲：CJK 逐字、ASCII 侧躺整段。
/// ✗ 空串闸：空段直接跳过，不把空切片交给 GDI。
#[cfg(target_os = "windows")]
#[allow(clippy::too_many_arguments)]
fn draw_vertical_text(
    px: &mut [u32],
    stride: i32,
    total_main: i32,
    x_cross: i32,
    y_main: i32,
    text: &str,
    memdc: windows_sys::Win32::Graphics::Gdi::HDC,
    font: ffi::HFONT,
    font_rot: ffi::HFONT,
    color: (u8, u8, u8),
    alpha_scale: f32,
) {
    let m = Metrics::art_fixed();
    let step = crate::taskbar_orientation::vertical_char_step(m.font);
    let mut y = y_main;
    for seg in crate::taskbar_orientation::split_vertical_text(text) {
        if y - y_main >= total_main {
            break;
        }
        match seg {
            crate::taskbar_orientation::TextSeg::Cjk(ch) => {
                let wide: Vec<u16> = ch.encode_utf16().collect();
                if let Some(mask) = unsafe { ffi::render_text_mask(step, step, font, &wide, false) } {
                    blit_text_mask(px, stride, &mask, x_cross, y, color, alpha_scale);
                }
                y += step;
            }
            crate::taskbar_orientation::TextSeg::Ascii(run) => {
                let wide: Vec<u16> = run.encode_utf16().collect();
                let run_len = unsafe { ffi::measure_text(memdc, font, &wide) };
                if run_len <= 0 {
                    continue;
                }
                if let Some(mask) =
                    unsafe { ffi::render_text_mask(m.font, run_len, font_rot, &wide, false) }
                {
                    blit_text_mask(px, stride, &mask, x_cross, y, color, alpha_scale);
                }
                y += run_len;
            }
        }
    }
}
```

- [ ] **Step 4: 空串闸测试**

```rust
#[test]
fn vertical_text_skips_empty_segments_without_gdi() {
    assert!(crate::taskbar_orientation::split_vertical_text("").is_empty());
}
```

- [ ] **Step 5: 编译、测试、闸门**

```bash
cd src-tauri && cargo fmt && cargo test split_groups && cargo test truncation_stops
node tools/check.mjs && node tools/check-comment-invariants.mjs
```

- [ ] **Step 6: 真机核对侧躺方向（评审）**

临时在竖排绘制接入后（Task 7）检查：ASCII 数字/英文应自上而下读、字形左缘朝上。若上下颠倒，把 `create_font_rotated` 调用处 900 改 2700。

- [ ] **Step 7: 提交（需用户授权）**

```bash
git add src-tauri/src/taskbar_orientation.rs src-tauri/src/taskbar_widget.rs
git commit -m "feat(taskbar): 新增竖排文字切分与侧躺渲染原语"
```

---

### Task 7: 竖排设备面板绘制接入

**Files:**
- Modify: `src-tauri/src/taskbar_widget.rs`
  - `draw_items_render` 顶部加竖排分派
  - 新增 `draw_items_vertical` 与 `place_widget_vertical`
- Test: 同文件 `mod tests`（几何已由 Task 5 覆盖；此任务补「分派判据」纯函数测试）

**Interfaces:**
- Consumes: Task 1/2/3/4/5/6 全部
- Produces:
  - `fn place_widget_vertical(desired_main: i32, edge_margin: i32, m: &Metrics) -> Option<(i32, i32, i32)>`（`rel_main, cross_off, total_main`）
  - `fn draw_items_vertical(hwnd, items: &[WidgetItem]) -> bool`
  - `draw_items_render` 在 `orient == Vertical` 时直接委托

- [ ] **Step 1: 写失败测试（分派纯函数）**

```rust
#[test]
fn vertical_dispatch_is_chosen_only_for_vertical() {
    use crate::taskbar_orientation::{orientation_of, Orientation};
    assert_eq!(orientation_of(0, 0, 48, 1440), Orientation::Vertical);
    assert_eq!(orientation_of(0, 1380, 2560, 60), Orientation::Horizontal);
}
```

（纯函数已存在，此步作为回归项；真正的新判据是竖排渲染后的 hit 矩形，放到 Step 8 真机。）

- [ ] **Step 2: 在 `draw_items_render` 顶部把 Task 3 的竖排 blank 分支替换为分派**

```rust
let m = Metrics::current_content();
if current_orientation() == crate::taskbar_orientation::Orientation::Vertical {
    // 竖排只走 publish=true（面板切换动画已在 Task 3 挡住竖排）
    return Painted::Committed(draw_items_vertical(hwnd, items));
}
```

- [ ] **Step 3: 实现 `place_widget_vertical`**

```rust
/// 竖排定位：与横排同一套纯函数，只是主轴换成 y。
#[cfg(target_os = "windows")]
fn place_widget_vertical(
    desired_main: i32,
    edge_margin: i32,
    m: &Metrics,
) -> Option<(i32, i32, i32)> {
    if !SLOT_VALID.load(Ordering::Acquire) {
        return None;
    }
    let (position, custom_x) =
        crate::config::with_config(|c| (c.taskbar_position.clone(), c.taskbar_custom_x));
    let locked = position_locked(&position);
    let (tb_left, tb_top, tb_w, tb_h) = taskbar_rect()?;
    let o = crate::taskbar_orientation::orientation_of(tb_left, tb_top, tb_w, tb_h);
    let tb_main_start = crate::taskbar_orientation::main_origin(o, tb_left, tb_top);
    let tb_main_len = crate::taskbar_orientation::main_len(o, tb_w, tb_h);
    let slot_rel = SLOT_X.load(Ordering::Acquire) - tb_main_start;
    let slot_len = SLOT_W.load(Ordering::Acquire);
    DESIRED_W.store(desired_main, Ordering::Release);
    let total_main = fit_width(desired_main, slot_len, tb_main_len, m);
    let position = effective_position(&position, SLOT_IS_GAP.load(Ordering::Acquire));
    let aligned = align_in_slot(slot_rel, slot_len, total_main, position, edge_margin);
    let rel_main = resolve_rel_x(
        locked,
        aligned,
        custom_x,
        LAST_X.load(Ordering::Acquire),
        total_main,
        tb_main_len,
    );
    LAST_X.store(rel_main, Ordering::Release);
    let cross_off = crate::taskbar_orientation::cross_offset(
        o,
        crate::taskbar_orientation::cross_len(o, tb_w, tb_h),
        m.h,
    );
    Some((rel_main, cross_off, total_main))
}
```

- [ ] **Step 4: 实现 `draw_items_vertical`**

```rust
/// 竖排设备面板：每个条目 = 图标 → 电量徽章 → 音量徽章，自上而下堆叠。
/// 发布与横排完全同一份数据（LAST_ITEM_RECTS / 设备切换键 / tooltip）。
#[cfg(target_os = "windows")]
fn draw_items_vertical(hwnd: *mut core::ffi::c_void, items: &[WidgetItem]) -> bool {
    let dark = crate::windows::system_dark_mode();
    let m = Metrics::current_content();
    if items.is_empty() {
        return draw_blank(hwnd, m.pad_x * 2);
    }
    let thickness = m.h;

    // ── 测量（与横排同一入口）──────────────────────────────────
    let (font, memdc) = unsafe {
        let f = ffi::create_font(m.dip(BADGE_FONT_DIP), false);
        if f.is_null() {
            return draw_blank(hwnd, m.pad_x * 2);
        }
        let screen = windows_sys::Win32::Graphics::Gdi::GetDC(std::ptr::null_mut());
        let dc = windows_sys::Win32::Graphics::Gdi::CreateCompatibleDC(screen);
        windows_sys::Win32::Graphics::Gdi::ReleaseDC(std::ptr::null_mut(), screen);
        (f, dc)
    };
    if memdc.is_null() {
        unsafe { ffi::destroy_font(font) };
        return draw_blank(hwnd, m.pad_x * 2);
    }
    let fine_adjust = crate::config::with_config(|c| c.volume_fine_adjust);
    let row_texts: Vec<(Vec<u16>, Vec<u16>)> = items
        .iter()
        .map(|it| {
            let (top, bottom) = item_row_texts(it, fine_adjust);
            (top.encode_utf16().collect(), bottom.encode_utf16().collect())
        })
        .collect();
    let measure = |t: &[u16]| -> (i32, bool) {
        let natural = unsafe { ffi::measure_text(memdc, font, t) };
        let clamped = natural.min(m.item_max_w);
        (clamped, natural > clamped)
    };
    let top_w: Vec<(i32, bool)> = row_texts.iter().map(|(t, _)| measure(t)).collect();
    let bottom_w: Vec<(i32, bool)> = row_texts.iter().map(|(_, b)| measure(b)).collect();
    unsafe { windows_sys::Win32::Graphics::Gdi::DeleteDC(memdc) };

    let badge_pad_x = m.dip(BADGE_PAD_X_DIP);
    let badge_w = top_w
        .iter()
        .chain(bottom_w.iter())
        .map(|(w, _)| *w)
        .max()
        .unwrap_or(0)
        + badge_pad_x * 2;
    let BadgeGeometry {
        h: badge_h,
        ..
    } = badge_geometry(&m);
    let badge_r = badge_radius(badge_h);
    let badge_stroke_px = badge_stroke(m.dip(BADGE_FONT_DIP));
    let (badge_dy_top, badge_dy_bottom) = vertical_badge_dys(&m);

    let per_item: Vec<i32> = (0..items.len()).map(|_| vertical_item_len(&m)).collect();
    let rects = item_rects_vertical(&per_item, &m, thickness);

    let show_switch = switch_visible(crate::config::TaskbarPanel::Devices);
    let switch_px = m.icon;
    let switch_rect = show_switch.then(|| {
        let last = rects[rects.len() - 1];
        let top = last.bottom + m.item_gap;
        windows_sys::Win32::Foundation::RECT {
            left: (thickness - switch_px) / 2,
            top,
            right: (thickness - switch_px) / 2 + switch_px,
            bottom: top + switch_px,
        }
    });
    let switch_extra = if show_switch { m.item_gap + switch_px } else { 0 };
    let content_main: i32 = per_item.iter().sum::<i32>()
        + m.item_gap * (items.len() as i32 - 1)
        + switch_extra;
    let desired_main = content_main + m.pad_x * 2;
    let Some((rel_main, cross_off, total_main)) =
        place_widget_vertical(desired_main, m.dip(EDGE_MARGIN_DIP), &m)
    else {
        unsafe {
            ffi::hide(hwnd as _);
            ffi::destroy_font(font);
        }
        return true;
    };
    unsafe { ffi::show(hwnd as _) };

    let Some(dib) = (unsafe { ffi::create_dib(thickness, total_main) }) else {
        unsafe { ffi::destroy_font(font) };
        return false;
    };
    unsafe {
        let px = std::slice::from_raw_parts_mut(dib.bits, (thickness * total_main) as usize);
        px.fill(0);
        let (cr, cg, cb): (u8, u8, u8) = if dark { (255, 255, 255) } else { (0, 0, 0) };
        if HOVERED.load(Ordering::Acquire) {
            let alpha = hover_backdrop_alpha_for(crate::windows::system_uses_light_theme());
            fill_hover_backdrop(px, thickness, total_main, alpha, m.radius);
        }
        for (i, it) in items.iter().enumerate() {
            let item_top = rects[i].top;
            let alpha_scale: f32 = if should_dim_item(it) { 0.45 } else { 1.0 };
            // ① 图标（交叉轴居中）
            let icon_x = (thickness - m.icon) / 2;
            if let Some(scaled) = icons::get(it.icon, dark).and_then(|rgba| {
                icons::scale_to(icons::slot_of(it.icon, dark), rgba, m.icon as u32)
            }) {
                let (ipx, iw, ih) = scaled;
                for yy in 0..(ih as i32).min(total_main - item_top) {
                    for xx in 0..(iw as i32).min(thickness - icon_x) {
                        let si = ((yy * iw as i32 + xx) * 4) as usize;
                        let a = (ipx[si + 3] as f32 * alpha_scale).round().clamp(0.0, 255.0) as u32;
                        if a == 0 {
                            continue;
                        }
                        let di = ((item_top + yy) * thickness + icon_x + xx) as usize;
                        if di < px.len() {
                            px[di] = blend_over(
                                px[di],
                                a,
                                ipx[si] as u32 * a / 255,
                                ipx[si + 1] as u32 * a / 255,
                                ipx[si + 2] as u32 * a / 255,
                            );
                        }
                    }
                }
            }
            // ②③ 两枚徽章（交叉轴居中）
            let badge_x = (thickness - badge_w) / 2;
            let rows = [
                (badge_dy_top, &top_w[i], &row_texts[i].0),
                (badge_dy_bottom, &bottom_w[i], &row_texts[i].1),
            ];
            for (dy, (bw, ell), text) in rows {
                let bw = *bw;
                if bw <= 0 {
                    continue;
                }
                let by = item_top + dy;
                stroke_rounded_rect(
                    px, thickness, badge_x, by, badge_w, badge_h, badge_r, badge_stroke_px,
                    (cr, cg, cb), alpha_scale,
                );
                if let Some(mask) = ffi::render_text_mask(bw, badge_h, font, text, *ell) {
                    let ty = match mask_ink_rows(&mask) {
                        Some((ink_top, ink_bottom)) => badge_text_y(by, badge_h, ink_top, ink_bottom),
                        None => by,
                    };
                    blit_text_mask(
                        px,
                        thickness,
                        &mask,
                        badge_x + (badge_w - bw) / 2,
                        ty,
                        (cr, cg, cb),
                        alpha_scale,
                    );
                }
            }
        }
        // 切换键
        if let Some(sb) = switch_rect {
            if let Some(scaled) = music_icons::get(music_icons::Icon::Switch, dark).and_then(|r| {
                music_icons::scale_to_slot(music_icons::Icon::Switch, dark, r, switch_px as u32)
            }) {
                let (ipx, iw, ih) = scaled;
                let press = if pressed_id() == PRESS_DEV_SWITCH { 0.55f32 } else { 1.0f32 };
                let hovered = HOVERED.load(Ordering::Acquire);
                for yy in 0..(ih as i32).min(total_main - sb.top) {
                    for xx in 0..(iw as i32).min(thickness - sb.left) {
                        let si = ((yy * iw as i32 + xx) * 4) as usize;
                        let a = (ipx[si + 3] as f32 * press * switch_icon_alpha(hovered)).round()
                            as u32;
                        if a == 0 {
                            continue;
                        }
                        let di = ((sb.top + yy) * thickness + sb.left + xx) as usize;
                        if di < px.len() {
                            px[di] = blend_over(
                                px[di],
                                a,
                                ipx[si] as u32 * a / 255,
                                ipx[si + 1] as u32 * a / 255,
                                ipx[si + 2] as u32 * a / 255,
                            );
                        }
                    }
                }
            }
        }
    }
    unsafe { ffi::destroy_font(font) };
    let (win_x, win_y) = crate::taskbar_orientation::client_pos(
        crate::taskbar_orientation::Orientation::Vertical,
        rel_main,
        cross_off,
    );
    let ok = unsafe { ffi::commit(hwnd as _, &dib, win_x, win_y) };
    unsafe { ffi::free_dib(&dib) };
    if ok {
        publish_item_rects(&rects);
        publish_dev_switch(switch_rect);
        let entries: Vec<crate::taskbar_tooltip::TipEntry> = items
            .iter()
            .zip(rects.iter())
            .map(|(it, r)| crate::taskbar_tooltip::TipEntry {
                text: tooltip_item_text(it, fine_adjust),
                rect: *r,
            })
            .collect();
        crate::taskbar_tooltip::sync(hwnd as _, &entries);
        crate::taskbar_tooltip::dev_force_show(hwnd as _);
    }
    ok
}
```

- [ ] **Step 5: 编译与测试**

```bash
cd src-tauri && cargo fmt && cargo test
```

Expected: 编译通过；既有测试全绿。

- [ ] **Step 6: 真机竖排验收（命令 + 评审）**

26H2 切左侧任务栏：

1. 小部件出现在任务栏上、竖向堆叠；
2. hover 底衬覆盖整块、tooltip 出现在**任务栏右侧**（屏幕内侧）；
3. 滚轮在第 0/1 台设备上命中正确；
4. 切换键可点、设备面板 ↔ 音乐面板可切（瞬时）；
5. 切右侧任务栏复测镜像。

- [ ] **Step 7: 提交（需用户授权）**

```bash
git add src-tauri/src/taskbar_widget.rs
git commit -m "feat(taskbar): 竖排设备面板绘制与交互接入"
```

---

### Task 8: 竖排音乐面板绘制接入

**Files:**
- Modify: `src-tauri/src/taskbar_widget.rs`
  - `draw_music_render` 顶部加竖排分派
  - 新增 `draw_music_vertical`
- Test: 真机 + 既有 `music_*` 测试回归

**Interfaces:**
- Consumes: Task 5 `vertical_music_geometry`、Task 6 竖排文字、Task 7 `place_widget_vertical`
- Produces:
  - `fn draw_music_vertical(hwnd) -> bool`
  - 发布竖排 `MusicLayout`（`item/buttons/switch_btn/cover`）与 `LAST_ITEM_RECTS`

- [ ] **Step 1: 分派**

把 `draw_music_render` 顶部 Task 3 的竖排 blank 分支替换为（`let m = ...` 之后）：

```rust
if current_orientation() == crate::taskbar_orientation::Orientation::Vertical {
    return Painted::Committed(draw_music_vertical(hwnd));
}
```

- [ ] **Step 2: 实现 `draw_music_vertical`**

```rust
/// 竖排音乐面板：封面 → 竖排歌名 → 竖排歌手 → 三键 → 切换键。
/// 封面/双排文字恒 `art_fixed`；三键/间距/留白跟随内容缩放（与横排同纪律）。
#[cfg(target_os = "windows")]
fn draw_music_vertical(hwnd: *mut core::ffi::c_void) -> bool {
    let dark = crate::windows::system_dark_mode();
    let m = Metrics::current_content();
    let m_art = Metrics::art_fixed();
    let snap = crate::taskbar_music::snapshot();
    let hovered = HOVERED.load(Ordering::Acquire);
    let cur = snap.current_session().cloned().unwrap_or_default();
    let thickness = m.h;

    let (font, font_rot, memdc) = unsafe {
        let f = ffi::create_font(m_art.font, false);
        let fr = ffi::create_font_rotated(m_art.font, 900);
        if f.is_null() || fr.is_null() {
            if !f.is_null() { ffi::destroy_font(f); }
            if !fr.is_null() { ffi::destroy_font(fr); }
            return draw_blank(hwnd, m_art.pad_x * 2);
        }
        let screen = windows_sys::Win32::Graphics::Gdi::GetDC(std::ptr::null_mut());
        let dc = windows_sys::Win32::Graphics::Gdi::CreateCompatibleDC(screen);
        windows_sys::Win32::Graphics::Gdi::ReleaseDC(std::ptr::null_mut(), screen);
        (f, fr, dc)
    };
    if memdc.is_null() {
        unsafe {
            ffi::destroy_font(font);
            ffi::destroy_font(font_rot);
        }
        return draw_blank(hwnd, m_art.pad_x * 2);
    }

    let title = if cur.title.is_empty() { "未在播放".to_string() } else { cur.title.clone() };
    // ✓ 截断与绘制同源：先按上限截断，再画**截断后**的串，被截断时末尾补「…」。
    let step = crate::taskbar_orientation::vertical_char_step(m_art.font);
    let text_cap = m_art.dip(320).max(m.h * 2);
    let plan = |s: &str| -> (String, i32) {
        let segs = crate::taskbar_orientation::split_vertical_text(s);
        let (kept, ell) = crate::taskbar_orientation::truncate_vertical_segs(
            &segs,
            text_cap,
            |c| c.chars().count() as i32 * step,
            step,
            |run| unsafe {
                ffi::measure_text(memdc, font, &run.encode_utf16().collect::<Vec<u16>>())
            },
        );
        let mut text = crate::taskbar_orientation::segs_text(&kept);
        let mut len: i32 = kept
            .iter()
            .map(|seg| match seg {
                crate::taskbar_orientation::TextSeg::Cjk(_) => step,
                crate::taskbar_orientation::TextSeg::Ascii(run) => unsafe {
                    ffi::measure_text(memdc, font, &run.encode_utf16().collect::<Vec<u16>>())
                },
            })
            .sum();
        if ell {
            text.push('…');
            len += step;
        }
        (text, len)
    };
    let (title_text, t_len) = plan(&title);
    let (artist_text, a_len) = plan(&cur.artist);

    let gap = m_art.icon_text_gap;
    let cover_gap = m_art.dip(MUSIC_COVER_GAP_DIP);
    let btn = m.icon;
    let switch_px = m.icon;
    let show_switch = switch_visible(crate::config::TaskbarPanel::Music);
    // ✓ 文字区 = 歌名 + 行距 + 歌手（几何只留**一块**，避免各自取 max 预留不足）
    let text_len = t_len + m_art.dip(2) + a_len;
    let g = vertical_music_geometry(
        thickness,
        m_art.pad_x,
        m_art.icon,
        cover_gap,
        text_len,
        0,
        btn,
        gap,
        switch_px,
        gap,
        show_switch,
    );
    let Some((rel_main, cross_off, total_main)) =
        place_widget_vertical(g.total_main, m_art.dip(EDGE_MARGIN_DIP), &m_art)
    else {
        unsafe {
            ffi::hide(hwnd as _);
            ffi::destroy_font(font);
            ffi::destroy_font(font_rot);
        }
        return true;
    };
    unsafe { ffi::show(hwnd as _) };

    // ⚠ fit_width 可能把 total_main 截短：绘制时所有像素循环都以 total_main 为界，
    //    发布矩形也限定在 total_main - pad 以内（见下面的 item.bottom 修正）。
    let g = VerticalMusicGeometry {
        item: windows_sys::Win32::Foundation::RECT {
            bottom: (g.item.bottom).min(total_main - m_art.pad_x),
            ..g.item
        },
        ..g
    };
    let Some(dib) = (unsafe { ffi::create_dib(thickness, total_main) }) else {
        unsafe {
            ffi::destroy_font(font);
            ffi::destroy_font(font_rot);
        }
        return false;
    };
    unsafe {
        let px = std::slice::from_raw_parts_mut(dib.bits, (thickness * total_main) as usize);
        px.fill(0);
        if hovered {
            let alpha = hover_backdrop_alpha_for(crate::windows::system_uses_light_theme());
            fill_hover_backdrop(px, thickness, total_main, alpha, m.radius);
        }
        let (cr, cg, cb): (u8, u8, u8) = if dark { (255, 255, 255) } else { (0, 0, 0) };

        // 封面
        if let Some(cov) = crate::taskbar_music::cover(snap.cover_hash) {
            if let Some((cpx, cw, chh)) = resample::scale_cached_premul(
                resample::NS_COVER | (snap.cover_hash as u32),
                m_art.icon as u32,
                &(cov.data.clone(), cov.px, cov.px),
            ) {
                let cover_press = if pressed_id() == PRESS_MUSIC_COVER { 0.55f32 } else { 1.0f32 };
                let cr_radius = cover_radius(cw as i32, &m);
                for yy in 0..(chh as i32).min(total_main - g.cover.top) {
                    for xx in 0..(cw as i32).min(thickness - g.cover.left) {
                        let covr = rounded_rect_coverage(xx, yy, cw as i32, chh as i32, cr_radius);
                        if covr == 0 {
                            continue;
                        }
                        let si = ((yy * cw as i32 + xx) * 4) as usize;
                        let a = (cpx[si + 3] as f32 * cover_press).round() as u32 * covr / 255;
                        if a == 0 {
                            continue;
                        }
                        let di = ((g.cover.top + yy) * thickness + g.cover.left + xx) as usize;
                        if di < px.len() {
                            px[di] = blend_over(
                                px[di],
                                a,
                                cpx[si] as u32 * a / 255,
                                cpx[si + 1] as u32 * a / 255,
                                cpx[si + 2] as u32 * a / 255,
                            );
                        }
                    }
                }
            }
        }

        // 竖排文字：歌名 / 歌手
        let x_text = (thickness - m_art.font) / 2;
        let mut y_text = g.cover.bottom + cover_gap;
        draw_vertical_text(
            px, thickness, total_main, x_text, y_text, &title_text, memdc,
            font, font_rot, (cr, cg, cb), 1.0,
        );
        y_text += t_len + m_art.dip(2);
        draw_vertical_text(
            px, thickness, total_main, x_text, y_text, &artist_text, memdc,
            font, font_rot, (cr, cg, cb), 0.5,
        );
        unsafe { windows_sys::Win32::Graphics::Gdi::DeleteDC(memdc) };

        // 三键（hover 才显示，与横排一致）
        if hovered {
            let slots = [
                music_icons::Icon::Prev,
                if cur.playing { music_icons::Icon::Pause } else { music_icons::Icon::Play },
                music_icons::Icon::Next,
            ];
            for (i, slot) in g.buttons.iter().enumerate() {
                if slot.right <= slot.left {
                    continue;
                }
                let enabled = match i {
                    0 => cur.can_prev,
                    1 => cur.can_play_pause,
                    _ => cur.can_next,
                };
                let scale = if enabled { 1.0f32 } else { 0.5f32 }
                    * if pressed_id() == music_btn_id(i) { 0.55f32 } else { 1.0f32 };
                if let Some(scaled) = music_icons::get(slots[i], dark)
                    .and_then(|r| music_icons::scale_to_slot(slots[i], dark, r, btn as u32))
                {
                    let (ipx, iw, ih) = scaled;
                    for yy in 0..(ih as i32).min(total_main - slot.top) {
                        for xx in 0..(iw as i32).min(thickness - slot.left) {
                            let si = ((yy * iw as i32 + xx) * 4) as usize;
                            let a = (ipx[si + 3] as f32 * scale).round().clamp(0.0, 255.0) as u32;
                            if a == 0 {
                                continue;
                            }
                            let di = ((slot.top + yy) * thickness + slot.left + xx) as usize;
                            if di < px.len() {
                                px[di] = blend_over(
                                    px[di],
                                    a,
                                    ipx[si] as u32 * a / 255,
                                    ipx[si + 1] as u32 * a / 255,
                                    ipx[si + 2] as u32 * a / 255,
                                );
                            }
                        }
                    }
                }
            }
        }

        // 切换键
        if let Some(sb) = g.switch_btn {
            if let Some(scaled) = music_icons::get(music_icons::Icon::Switch, dark)
                .and_then(|r| music_icons::scale_to_slot(music_icons::Icon::Switch, dark, r, switch_px as u32))
            {
                let (ipx, iw, ih) = scaled;
                let press = if pressed_id() == PRESS_MUSIC_SWITCH { 0.55f32 } else { 1.0f32 };
                for yy in 0..(ih as i32).min(total_main - sb.top) {
                    for xx in 0..(iw as i32).min(thickness - sb.left) {
                        let si = ((yy * iw as i32 + xx) * 4) as usize;
                        let a = (ipx[si + 3] as f32 * press * switch_icon_alpha(hovered)).round() as u32;
                        if a == 0 {
                            continue;
                        }
                        let di = ((sb.top + yy) * thickness + sb.left + xx) as usize;
                        if di < px.len() {
                            px[di] = blend_over(
                                px[di],
                                a,
                                ipx[si] as u32 * a / 255,
                                ipx[si + 1] as u32 * a / 255,
                                ipx[si + 2] as u32 * a / 255,
                            );
                        }
                    }
                }
            }
        }
    }
    unsafe {
        ffi::destroy_font(font);
        ffi::destroy_font(font_rot);
    }
    let (win_x, win_y) = crate::taskbar_orientation::client_pos(
        crate::taskbar_orientation::Orientation::Vertical,
        rel_main,
        cross_off,
    );
    let ok = unsafe { ffi::commit(hwnd as _, &dib, win_x, win_y) };
    unsafe { ffi::free_dib(&dib) };

    // 发布命中与 tooltip（与横排同源）
    publish_music_layout(MusicLayout {
        item: g.item,
        buttons: g.buttons,
        switch_btn: g.switch_btn,
        cover: g.cover,
        hovered,
    });
    let mut rects = vec![g.item];
    if let Some(sb) = g.switch_btn {
        rects.push(sb);
    }
    publish_item_rects(&rects);
    let vol_line = match snap.session_volume {
        Some(v) => format!(
            "音量 {}",
            format_volume_value(v, crate::config::with_config(|c| c.volume_fine_adjust))
        ),
        None => "音量 —".to_string(),
    };
    let tip_text = if cur.title.is_empty() {
        format!("未在播放\n\n{vol_line}")
    } else {
        format!("{}\n{}\n{vol_line}", cur.title, cur.artist)
    };
    let mut entries = vec![crate::taskbar_tooltip::TipEntry { text: tip_text, rect: g.item }];
    if let Some(sb) = g.switch_btn {
        entries.push(crate::taskbar_tooltip::TipEntry { text: "切换".to_string(), rect: sb });
    }
    crate::taskbar_tooltip::sync(hwnd as _, &entries);
    crate::taskbar_tooltip::dev_force_show(hwnd as _);
    ok
}
```

- [ ] **Step 3: 编译与既有测试**

```bash
cd src-tauri && cargo fmt && cargo test music_
```

- [ ] **Step 4: 真机验收（命令 + 评审）**

左侧任务栏：封面在上、歌名/歌手竖排、hover 出现三键（竖向）、切换键可点；tooltip 在屏幕内侧；右侧任务栏镜像。

- [ ] **Step 5: 提交（需用户授权）**

```bash
git add src-tauri/src/taskbar_widget.rs
git commit -m "feat(taskbar): 竖排音乐面板绘制与交互接入"
```

---

### Task 9: Tooltip 四边 + 设置页朝向文案 + 只读命令

**Files:**
- Modify: `src-tauri/src/taskbar_tooltip.rs:275-312`（`tip_rect_for`）
- Modify: `src-tauri/src/taskbar_widget.rs`（`current_edge_name`）
- Modify: `src-tauri/src/commands.rs`（新命令）
- Modify: `src-tauri/src/main.rs:878`（注册）
- Modify: `src-tauri/dist/scripts/settings-taskbar.js:196-209`
- Test: `taskbar_tooltip.rs` 测试模块 + 前端真机

**Interfaces:**
- Consumes: `taskbar_widget::current_edge()`、`item_rect_on_screen`（主轴）
- Produces:
  - `pub fn current_edge_name() -> &'static str`
  - `#[tauri::command] pub fn get_taskbar_orientation() -> String`
  - JS `applyTaskbarOrientationLabels()`

- [ ] **Step 1: 写失败测试（tooltip 几何纯函数化）**

把 `tip_rect_for` 的几何抽成纯函数：

```rust
pub fn tip_rect_geometry(
    edge: crate::taskbar_orientation::TaskbarEdge,
    tb: (i32, i32, i32, i32),
    anchor: (i32, i32),
    bubble: (i32, i32),
    gap: i32,
) -> RECT
```

测试：

```rust
#[test]
fn tip_goes_to_the_screen_side_for_vertical_taskbars() {
    use crate::taskbar_orientation::TaskbarEdge;
    let tb = (0, 0, 48, 1440);
    let g = tip_rect_geometry(TaskbarEdge::Left, tb, (400, 100), (200, 60), 8);
    assert_eq!(g.left, 48 + 8);
    assert_eq!(g.top, 400 + (100 - 60) / 2);
    let g = tip_rect_geometry(TaskbarEdge::Right, (2512, 0, 48, 1440), (400, 100), (200, 60), 8);
    assert_eq!(g.right, 2512 - 8);
}
```

- [ ] **Step 2: 实现纯函数并改写 `tip_rect_for`**

```rust
/// 提示气泡的落位（**唯一实现点**）：
/// 横排上/下 ⇒ 任务栏外侧的屏幕上/下；竖排左/右 ⇒ 屏幕内侧的右/左。
pub fn tip_rect_geometry(
    edge: crate::taskbar_orientation::TaskbarEdge,
    tb: (i32, i32, i32, i32),
    anchor: (i32, i32),
    bubble: (i32, i32),
    gap: i32,
) -> RECT {
    use crate::taskbar_orientation::TaskbarEdge;
    let (tb_left, tb_top, tb_w, tb_h) = tb;
    let (anchor_main, anchor_len) = anchor;
    let (bw, bh) = bubble;
    let (left, top) = match edge {
        TaskbarEdge::Bottom => (
            anchor_main + (anchor_len - bw) / 2,
            tb_top - gap - bh,
        ),
        TaskbarEdge::Top => (
            anchor_main + (anchor_len - bw) / 2,
            tb_top + tb_h + gap,
        ),
        TaskbarEdge::Left => (tb_left + tb_w + gap, anchor_main + (anchor_len - bh) / 2),
        TaskbarEdge::Right => (tb_left - gap - bw, anchor_main + (anchor_len - bh) / 2),
    };
    RECT { left, top, right: left + bw, bottom: top + bh }
}
```

`tip_rect_for` 改为：

```rust
pub fn tip_rect_for(index: usize, bubble_w: i32, bubble_h: i32) -> Option<RECT> {
    let tb = crate::taskbar_widget::taskbar_rect_tuple()?;
    let gap = tip_px(TIP_TASKBAR_GAP_DIP);
    let anchor = crate::taskbar_widget::item_rect_on_screen(index)?;
    let edge = crate::taskbar_widget::current_edge();
    let mut r = tip_rect_geometry(edge, tb, anchor, (bubble_w, bubble_h), gap);
    clamp_to_screen(&mut r);
    Some(r)
}
```

- [ ] **Step 3: 实现后端命令**

`taskbar_widget.rs`：

```rust
/// 当前任务栏所在边（供设置页文案）：`bottom` / `top` / `left` / `right`。
#[cfg(target_os = "windows")]
pub fn current_edge_name() -> &'static str {
    match current_edge() {
        crate::taskbar_orientation::TaskbarEdge::Bottom => "bottom",
        crate::taskbar_orientation::TaskbarEdge::Top => "top",
        crate::taskbar_orientation::TaskbarEdge::Left => "left",
        crate::taskbar_orientation::TaskbarEdge::Right => "right",
    }
}

/// 非 Windows 目标没有任务栏，恒定回落底部（本仓 CI 只构建 Windows，此处只为编译通过）。
#[cfg(not(target_os = "windows"))]
pub fn current_edge_name() -> &'static str {
    "bottom"
}
```

`commands.rs`：

```rust
#[tauri::command]
pub fn get_taskbar_orientation() -> String {
    crate::taskbar_widget::current_edge_name().to_string()
}
```

`main.rs` 的 `generate_handler!` 中（`commands::get_config` 附近）加：

```rust
commands::get_taskbar_orientation,
```

- [ ] **Step 4: 前端文案适配**

`settings-taskbar.js` `initTaskbarPositionCard` 内：

```js
async function applyOrientationLabels() {
  let edge = "bottom";
  try {
    edge = await invoke("get_taskbar_orientation");
  } catch (_err) {
    // 查询失败保持「靠左/靠右」文案（旧行为）
  }
  const vertical = edge === "left" || edge === "right";
  const map = {
    auto_left: vertical ? "自动靠上" : "自动靠左",
    auto_right: vertical ? "自动靠下" : "自动靠右",
    fixed_left: vertical ? "靠上" : "靠左",
    fixed_center: "居中",
    fixed_right: vertical ? "靠下" : "靠右",
    drag: "手动拖拽",
  };
  const box = document.getElementById("combo-taskbar-position");
  if (!box) return;
  for (const btn of box.querySelectorAll(".win-combo-item")) {
    const v = btn.dataset.value;
    const span = btn.querySelector(".win-combo-item-content");
    if (v && span && map[v]) span.textContent = map[v];
  }
  const current = config.taskbar_position || "auto_right";
  const shown = box.querySelector(".win-combo-btn .win-combo-content");
  if (shown && map[current]) shown.textContent = map[current];
}
applyOrientationLabels();
window.addEventListener("focus", applyOrientationLabels);
```

- [ ] **Step 5: 测试与闸门**

```bash
cd src-tauri && cargo fmt && cargo test tip_
node tools/check.mjs && node tools/check-comment-invariants.mjs
```

- [ ] **Step 6: 真机验收（评审）**

四向切换后：tooltip 落在屏幕内侧；设置页打开/聚焦时下拉文案随朝向变为「靠上/靠下」；切回底部恢复「靠左/靠右」。

- [ ] **Step 7: 提交（需用户授权）**

```bash
git add src-tauri/src/taskbar_tooltip.rs src-tauri/src/taskbar_widget.rs \
        src-tauri/src/commands.rs src-tauri/src/main.rs src-tauri/dist/scripts/settings-taskbar.js
git commit -m "feat(taskbar): 提示四边落位与设置页朝向文案"
```

---

### Task 10: WinEventHook 即时检测 + 2s 签名轮询兜底

**Files:**
- Modify: `src-tauri/src/taskbar_widget.rs`
  - 新增 `start_orientation_watch()`、`taskbar_signature_changed()`
  - `wnd_proc` 加 `WM_APP_TASKBAR_MOVED`
  - `start_refresh_loop` 里调用 watch + tick 内比签名
- Test: 同文件 `mod tests`（纯签名比较）

**Interfaces:**
- Consumes: `process::is_exiting`、`FORCE_REPAINT`、`mark_slot_stale`、`refresh_async`
- Produces:
  - `const WM_APP_TASKBAR_MOVED: u32 = 0x8000 + 5;`
  - `fn taskbar_signature_changed(prev: Option<(i32,i32,i32,i32)>, cur: Option<(i32,i32,i32,i32)>) -> bool`
  - `fn start_orientation_watch()`

- [ ] **Step 1: 写失败测试**

```rust
#[test]
fn signature_change_ignores_identical_and_detects_size_change() {
    let a = Some((0, 1380, 2560, 60));
    assert!(!taskbar_signature_changed(a, a));
    assert!(taskbar_signature_changed(a, Some((0, 1380, 2560, 61))));
    assert!(taskbar_signature_changed(None, a));
}
```

- [ ] **Step 2: 实现签名比较与钩子**

```rust
const WM_APP_TASKBAR_MOVED: u32 = 0x8000 + 5;

/// 任务栏矩形签名是否变化。纯函数，可单测。
#[cfg(target_os = "windows")]
fn taskbar_signature_changed(
    prev: Option<(i32, i32, i32, i32)>,
    cur: Option<(i32, i32, i32, i32)>,
) -> bool {
    prev != cur
}

/// 任务栏位置/尺寸变化的即时监听（Out-of-context WinEvent 钩子）。
/// ✓ 独立线程带消息泵：WINEVENT_OUTOFCONTEXT 的回调投递到装钩子线程的队列。
/// ✓ 回调只做类名过滤 + 矩形比较 + 投递，✗ 不碰窗口、不 emit。
/// ✗ 2s 签名轮询仍是兜底：钩子装失败 / Explorer 重启后失效时靠它。
#[cfg(target_os = "windows")]
fn start_orientation_watch() {
    use std::sync::OnceLock;
    static STARTED: OnceLock<()> = OnceLock::new();
    if STARTED.set(()).is_err() {
        return;
    }
    std::thread::spawn(|| unsafe {
        fn cb(
            _hook: *mut core::ffi::c_void,
            _event: u32,
            hwnd: windows_sys::Win32::Foundation::HWND,
            id_object: i32,
            _id_child: i32,
            _id_thread: u32,
            _time: u32,
        ) {
            use windows_sys::Win32::UI::Accessibility::OBJID_WINDOW;
            if crate::process::is_exiting() {
                return;
            }
            if id_object != OBJID_WINDOW || hwnd.is_null() {
                return;
            }
            let mut buf = [0u16; 64];
            let n = windows_sys::Win32::UI::WindowsAndMessaging::GetClassNameW(
                hwnd,
                buf.as_mut_ptr(),
                buf.len() as i32,
            );
            if n <= 0 {
                return;
            }
            if String::from_utf16_lossy(&buf[..n as usize]) != "Shell_TrayWnd" {
                return;
            }
            let mut rc = windows_sys::Win32::Foundation::RECT { left: 0, top: 0, right: 0, bottom: 0 };
            if windows_sys::Win32::UI::WindowsAndMessaging::GetWindowRect(hwnd, &mut rc) == 0 {
                return;
            }
            let cur = Some((rc.left, rc.top, rc.right - rc.left, rc.bottom - rc.top));
            let changed = {
                let mut slot = crate::state::lock_unpoisoned(&LAST_TASKBAR_SIG);
                if taskbar_signature_changed(*slot, cur) {
                    *slot = cur;
                    true
                } else {
                    false
                }
            };
            if changed {
                let widget = WIDGET_HWND.load(Ordering::SeqCst) as *mut core::ffi::c_void;
                if !widget.is_null() {
                    windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW(
                        widget as _,
                        WM_APP_TASKBAR_MOVED,
                        0,
                        0,
                    );
                }
            }
        }

        let hook = windows_sys::Win32::UI::Accessibility::SetWinEventHook(
            windows_sys::Win32::UI::Accessibility::EVENT_OBJECT_LOCATIONCHANGE,
            windows_sys::Win32::UI::Accessibility::EVENT_OBJECT_LOCATIONCHANGE,
            std::ptr::null_mut(),
            Some(cb),
            0,
            0,
            windows_sys::Win32::UI::Accessibility::WINEVENT_OUTOFCONTEXT,
        );
        if hook.is_null() {
            append_log("[widget] 朝向钩子安装失败，退回 2s 矩形签名轮询");
            return;
        }
        let mut msg: windows_sys::Win32::UI::WindowsAndMessaging::MSG = std::mem::zeroed();
        while windows_sys::Win32::UI::WindowsAndMessaging::GetMessageW(
            &mut msg,
            std::ptr::null_mut(),
            0,
            0,
        ) > 0
        {
            windows_sys::Win32::UI::WindowsAndMessaging::TranslateMessage(&msg);
            windows_sys::Win32::UI::WindowsAndMessaging::DispatchMessageW(&msg);
            if crate::process::is_exiting() {
                break;
            }
        }
        windows_sys::Win32::UI::Accessibility::UnhookWinEvent(hook);
    });
}

/// 最近一次已知的任务栏矩形签名（钩子与 2s 轮询共用）。
static LAST_TASKBAR_SIG: std::sync::Mutex<Option<(i32, i32, i32, i32)>> =
    std::sync::Mutex::new(None);
```

⚠ `SetWinEventHook` 的 `cb` 类型在 windows-sys 里是 `WINEVENTPROC`；`Some(cb)` 需与签名完全一致（参数类型 `HWND`/`i32`/`u32`）。若编译报类型不符，按错误提示把 `cb` 的参数类型改成 windows-sys 的 `HWND` / `LONG` / `DWORD` 定义。

- [ ] **Step 3: 消息处理**

`wnd_proc` 的 `WM_APP_REFRESH` 分支旁加：

```rust
WM_APP_TASKBAR_MOVED => {
    // ✓ 朝向/尺寸变了 ⇒ 一次性强制重绘 + 槽位重算（位置参数变了必须显式置位）
    FORCE_REPAINT.store(true, Ordering::Release);
    mark_slot_stale();
    0
}
```

- [ ] **Step 4: 2s 轮询兜底**

在 `start_refresh_loop` 的循环内（`let plan = plan_tick(...)` 之前）加：

```rust
let sig = taskbar_rect();
let changed_sig = {
    let mut slot = crate::state::lock_unpoisoned(&LAST_TASKBAR_SIG);
    let changed = taskbar_signature_changed(*slot, sig);
    if changed {
        *slot = sig;
    }
    changed
};
if changed_sig {
    FORCE_REPAINT.store(true, Ordering::Release);
    mark_slot_stale();
    if widget_alive() {
        refresh_async();
    }
}
```

并在线程启动处调用 `start_orientation_watch();`（与 `start_hover_watcher()` 并列）。

- [ ] **Step 5: 测试与闸门**

```bash
cd src-tauri && cargo fmt && cargo test signature_change
node tools/check.mjs && node tools/check-comment-invariants.mjs
```

- [ ] **Step 6: 真机验收（注入/命令）**

26H2 运行中切换四向位置：小部件应在 1s 内重排到正确位置与形状；任务栏尺寸变化（改缩放）同样触发。日志出现一次「朝向钩子安装失败」以外的正常路径；杀掉/重启 Explorer 后 2s 轮询兜底恢复。

- [ ] **Step 7: 提交（需用户授权）**

```bash
git add src-tauri/src/taskbar_widget.rs
git commit -m "feat(taskbar): 任务栏位置变化即时重排与轮询兜底"
```

---

### Task 11: 端到端验收矩阵 + 闸门 + Wiki 同步

**Files:**
- Modify（外部仓库）: `../PeriTray.wiki/15-任务栏内嵌与自绘.md`、`13-架构决策与纪律.md`、`05-命令与事件参考.md`、`04-前端架构.md`
- 无源码改动（除验收中发现的问题按对应任务修）

**Interfaces:**
- Consumes: Task 0–10 全部
- Produces: 可复核的验收记录与 Wiki 更新

- [ ] **Step 1: 四道闸门**

```bash
node tools/check.mjs
node tools/check-comment-invariants.mjs
cd src-tauri && cargo fmt --check
cd .. && node tools/check-rust-warnings.mjs
node tools/check-clippy.mjs --optional
cd src-tauri && cargo test
```

Expected: 全绿；`cargo test` 中既有 `align_in_slot_*` / `item_rects_*` / `tip_*` 断言**未改**且通过。

- [ ] **Step 2: 26H2 真机验收矩阵（评审）**

逐格记录「通过 / 失败（现象）」：

| 位置 \ 项 | fixed_center | auto_left | auto_right | drag | hover 底衬 | tooltip | 滚轮 | 面板切换 |
|---|---|---|---|---|---|---|---|---|
| 底部 | | | | | | | | |
| 顶部 | | | | | | | | |
| 左侧 | | | | | | | | |
| 右侧 | | | | | | | | |

附加项：
- 运行中从底部切左侧 / 左侧切右侧（WinEventHook 即时性）；
- Explorer 重启后自愈；
- 内容缩放 `default` / `smaller` 两档 × 125% DPI；
- 音乐面板与设备面板在竖排下各截一张图。

- [ ] **Step 3: 未实测项声明**

把 Win10、副屏任务栏、自动隐藏、150% 以上 DPI 标为「未实测（本计划范围外或环境缺失）」，写进 Wiki 新章节的风险段。

- [ ] **Step 4: Wiki 同步（评审）**

- `15-任务栏内嵌与自绘`：新增「任务栏朝向（26H2 四向）」章节：朝向判定、主轴/交叉轴、竖排布局与文字、鼠标侧躺方向、检测与兜底、已知限制。
- `13-架构决策与纪律`：新增纪律「任务栏几何一律走主轴/交叉轴，不得再写 x-only」。
- `05-命令与事件参考`：登记 `get_taskbar_orientation`。
- `04-前端架构`：设置页朝向文案说明。
- 新增页面不存在，无需四处同步。

- [ ] **Step 5: 提交（需用户授权；Wiki 独立仓库）**

```bash
# 主仓：如验收中无代码修正，本任务不产生主仓提交
# Wiki 仓：
cd ../PeriTray.wiki && git add . && git commit -m "docs: 任务栏朝向与 26H2 四向适配" && git push origin master
```

---

## Self-Review

- **Spec coverage**：朝向模型（T1）、主轴抽象（T2/T3/T4）、UIA 扫描（T2）、拖拽（T3）、竖排设备/音乐渲染（T7/T8）、竖排文字（T6）、tooltip 四边（T9）、设置页文案与命令（T9）、WinEventHook + 轮询（T10）、配置语义不变（T3 文档）、仅主屏限制（Global）、P1 顶部先验（T0）、验收矩阵（T11）、Wiki 同步（T11）。
- **无占位符**：每个代码步骤均给出可落地实现；大函数（竖排渲染）给出完整坐标与像素循环。
- **类型一致性**：`main_len` / `cross_len` / `main_origin` / `point_main` / `client_pos` / `cross_offset` / `main_span` / `screen_main_anchor` 在 T1/T4 定义后全程同名使用；`vertical_item_len` / `item_rects_vertical` / `vertical_music_geometry` 在 T5 定义、T7/T8 使用。
- **锚点保护**：`LAST_X` / `DESIRED_W` / `clamp_rel_x` / `align_in_slot` / `auto_gap` / `find_free_interval*` 函数名全部保留，只在内部改语义；`tools/comment-invariants.txt` 不删行。
