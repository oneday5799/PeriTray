# 任务栏朝向适配（Win11 26H2 任务栏位置）设计文档

- 日期：2026-12-02
- 状态：已与用户确认（三节设计逐节认可）
- 范围：仅主屏 `Shell_TrayWnd`；副屏任务栏、自动隐藏不在本期

## 1. 背景与目标

Win11 26H2 允许把任务栏移到屏幕 **底部 / 顶部 / 左侧 / 右侧**
（设置 > 个性化 > 任务栏 > 任务栏行为 > 任务栏位置）。PeriTray 的任务栏内嵌
媒体小部件（`taskbar_widget.rs`）整套定位、测宽、命中、UIA 空隙扫描均按
「底部横向任务栏」编写，需适配四种位置。

参考项目 `D:\Code\PeriTray.ck\AF-Media-Bar-main`（C#/WPF）的「任务栏朝向」实现：
- 朝向判据：任务栏矩形 `height > width ⇒ 竖排`；左右用任务栏中心与显示器中心比较。
- 竖排：主轴/横轴交换，内容竖向堆叠，原生竖排文字，tooltip/完整面板向屏幕内侧弹出。
- 变化检测：`SetWinEventHook(EVENT_OBJECT_LOCATIONCHANGE)` + 轮询兜底。
- 无 26H2 特殊分支；其竖排支持是通用实现。

## 2. 已确认决策

| 决策点 | 结论 |
|---|---|
| 竖排内容形态 | 竖向堆叠重排：封面在上、文字竖排、控件竖排堆叠 |
| 自动档语义 | 主轴泛化：`auto_left`/`auto_right` = 主轴起始边/结束边（竖排=上/下），四档全位置支持，配置值不变 |
| 竖排文字 | 原生竖排：CJK 逐字堆叠，ASCII 连串侧躺 |
| 验证环境 | 有 26H2 真机，可四向实测 |
| 变化检测 | WinEventHook 即时检测 + 2s 矩形签名轮询兜底 |
| 改造路线 | 方案一：定位链主轴抽象 + 竖排绘制独立（横排渲染路径零改动） |
| 范围 | 仅主屏 `Shell_TrayWnd`；副屏、自动隐藏不做 |

## 3. 架构设计

### 3.1 朝向模型（唯一实现点）

新增纯函数（建议落在 `taskbar_widget.rs` 或新 `taskbar_orientation.rs`）：

```
Orientation { Horizontal, Vertical }
TaskbarEdge  { Bottom, Top, Left, Right }

orientation_of(rect) -> Orientation      // h > w ⇒ Vertical
edge_of(rect, screen) -> TaskbarEdge     // 横排比 y 中心，竖排比 x 中心
```

- 主轴（main）：横排=宽，竖排=高；交叉轴（cross）：横排=高，竖排=宽。
- 窗口厚度恒为 `Metrics::h`（交叉轴），与横排底衬同厚。
- 主轴长 = 内容主轴长 + 两侧留白（`pad_x`）。

### 3.2 定位链主轴抽象（横排行为零变化）

| 现函数（行号） | 改造 | 说明 |
|---|---|---|
| `widget_y_offset` :4784 | `cross_offset()` | 交叉轴居中；竖排在任务栏宽度内居中厚度，贴 0 下限 |
| `clamp_rel_x` :4800 | `clamp_main()` | 上界 `tb_main - widget_main`，逻辑不变 |
| `resolve_rel_x` :4817 | `resolve_main_off()` | 四条优先级（locked / custom / last / aligned）原样保留 |
| `align_in_slot` :5095 | 主轴版 | `fixed_left/auto_left⇒0`、`*_right⇒max-margin`、center 不变 |
| `fit_width` :5018 / `estimate_widget_width` :5185 | 主轴版 | 横排=宽、竖排=高；测量与绘制同源 |
| `commit` 调用点 :6216/:6274/:6303/:1695 | `(main_off, cross_off)` | 横排 `(x=main,y=cross)`；竖排 `(x=cross,y=main)` |
| `create_popup` 初始尺寸 :2931 | 交换厚度轴 | 竖排初始 `(0,0,h,1)` |
| 拖拽 :5734–5819、`window_parent_x` :5710 | 主轴拖拽 | 光标取主轴分量；落盘仍写 `taskbar_custom_x` |
| `hovered_item_index` :7016 | 主轴命中 | 光标主轴分量 vs 矩形主轴区间；`want_hover` 整矩形判据不动 |
| `item_rect_on_screen` :2034 | 返回 `(main_pos, main_len)` | tooltip 锚点主轴化 |
| `taskbar_layout.rs` `probe_once`/`find_free_interval`/`from_right`/`auto_slot` :315–705 | UIA 矩形取主轴区间 | 镜像轴 `2*bar_main+bar_main_len`，同一套扫描镜像；竖排按 y 排序 |
| `tip_rect_for` :275 | 四边正确 | 左→提示在右、右→在左、上→下、下→上；锚点用主轴分量 |

约束：
- 横排单测**断言逐条不改**必须全绿。
- 注入脚本（`tools/local/inject-widget-*.py`）允许仅同步函数签名/锚点，判据不变。
- 脚本锚定的符号名（`align_in_slot` / `want_hover` / `resolve_rel_x` 等）保持不变；
  仅内部参数化，避免脚本大面积失效。
- 内部全局量可按主轴语义重命名（如 `LAST_X` → `LAST_MAIN_OFF`），不涉及外部契约。

### 3.3 竖排渲染

窗口：高条，交叉轴宽 = `Metrics::h`，主轴高 = 内容主轴长 + 两侧留白。

设备面板（竖排堆叠）：
- 每项 = 图标居中居上 → 电量徽章 → 音量徽章 → 项间距，全部主轴方向堆叠。
- 徽章内文字保持横排，宽度受厚度约束（`100%` 在 Default / Smaller 两档内容缩放
  下均放得下）。
- 主轴超出任务栏可用长度时按既有「钳制不越界」逻辑截断，不发明新行为。

音乐面板（竖排堆叠）：
- 封面（方形，固定默认档 `art_fixed`）→ 竖排歌名 → 竖排歌手 → 播放三键 →
  切换键。
- 播放三键横排放不进厚度（24px×3 > 50px）⇒ 竖向堆叠。
- 档位纪律不变：封面/双排文字恒 `art_fixed`；三键/间距/留白跟随内容缩放设置。

竖排文字原语（新增）：
- 按「CJK 段 / ASCII 段」切分。
- CJK 逐字上下堆叠，字宽=字号、字距取现行行距常量。
- ASCII 连串用 `lfEscapement` 侧躺整串绘制（自上而下读）。
- **测量与绘制共用同一套切分与字符宽度表**，延续「绘制与测宽同源」纪律。
- 超长截断（省略号按主轴方向落在末端）。
- 仍遵守仓库纪律：GDI 文本入口必须做空串闸。

Tooltip：
- 竖排位于屏幕内侧：左任务栏→气泡在任务栏右侧，右任务栏→左侧。
- 锚点取主轴分量（竖排为屏幕 y 与高度）。
- 气泡内文字保持横排，现有 `tip_rect_for` 的粗略竖排分支替换为四边正确实现。
- 出屏钳制逻辑保留（屏幕尺寸仍取主屏）。

设置页：
- 档位文案在竖排时显示「靠上 / 靠下」。
- 由后端提供轻量只读命令返回当前朝向（与既有状态查询同源实现）；无后端时
  设置页回退到「靠左 / 靠右」文案。

### 3.4 运行时变化检测

- 独立线程装 `SetWinEventHook(EVENT_OBJECT_LOCATIONCHANGE,
  EVENT_OBJECT_LOCATIONCHANGE, NULL, cb, 0, 0, WINEVENT_OUTOFCONTEXT)`，
  线程带消息泵（`GetMessage` 循环），退出时 `UnhookWinEvent`。
- 回调：`GetClassNameW` 过滤 `Shell_TrayWnd`；比较矩形签名 `(l,t,w,h)`；
  变化即向主线程投递重排请求；同签名去抖，避免事件风暴。
- 退出闸：回调与投递前查 `process::is_exiting()`，遵守「退出开始后不得投递」纪律。
- 主线程重排：一次性 `FORCE_REPAINT`（仓库纪律：改渲染参数必须显式置位）
  → 重新 fit / clamp / 定位 → 重发布 tooltip 锚点。
- 2s 维护循环增加矩形签名比较，覆盖钩子安装失败、Explorer 重建后钩子失效、
  事件丢失；句柄变化继续走既有重建路径。

### 3.5 配置

- `taskbar_position` 六档值不变，无需二次迁移。
- `auto_left` / `auto_right` 语义泛化为「主轴起始 / 结束边」。
- `taskbar_custom_x` 语义改为「主轴偏移」（竖排拖拽写 y 偏移），使用处钳制
  到当前主轴长；键名不变。
- 设置页文案按 3.3 处理。

## 4. 分期与验收

每批 = 回归段（四道闸门）+ 验收段（本批可证伪验证），缺一不可。

### P1 顶部任务栏先验
- 假设：顶部为横排，定位相对父窗客户区、tooltip 已有上下分支 ⇒ 现状可能已可用。
- 验收：26H2 真机把任务栏切到顶部，实测 fixed_center / auto_* / drag / hover /
  tooltip / 滚轮。若已正常则本项为回归项；若失败，按失败点补丁。

### P2 竖排几何
- 内容：朝向模型、主轴抽象、UIA 扫描、拖拽、命中、tooltip 四边。
- 验收：26H2 左侧任务栏实测交互（滚轮目标、hover 底衬、提示方向、拖拽落点）；
  右侧任务栏复测镜像。

### P3 竖排绘制
- 内容：设备面板堆叠、音乐面板堆叠、竖排文字、截断、离屏钳制。
- 验收：左右位置 × 两档内容缩放 × 100%/125% DPI 实测；真机截图/注入断言。

### P4 健壮性
- 内容：运行中切换四位置（WinEventHook 即时重排）、Explorer 重启、钩子失效
  回退轮询、multi-monitor 仅主屏限制的可观察行为（副屏任务栏不显示小部件或
  保持原样，以实际行为记录）。
- 验收：真机切位置、重启 Explorer、杀钩子线程模拟失效。

### 机械验收（每批）
- 四道闸门全绿。
- 新增纯函数单测：朝向判定、轴映射（main/cross 双向）、竖排测宽与绘制切分
  一致性、`tip_rect_for` 四边。
- 既有横排单测断言不改、全绿；注入脚本判据不变。
- 每条验证标注 `命令` / `注入` / `评审`；仅前两类可声称机械验证。

### 文档同步
- Wiki 15 增竖排章节；13 若新增纪律则登记；05 若新增朝向查询命令则补；
  设置页新文案归属 04。

## 5. 风险与边界

- 定位链是全仓最敏感区：以「横排断言零改动」为硬门槛，逐函数证明无回归。
- `taskbar_widget.rs` 体量大：竖排绘制以新函数追加，不重排横排绘制路径。
- UIA 竖排排序与镜像轴需真机验证（Explorer 版本差异）。
- 主屏限定：`screen_size` 仍取主屏，副屏任务栏不承诺。
- 自动隐藏不处理：任务栏隐藏态下小部件的行为记录为已知限制。
- 内容主轴长超出任务栏时截断，与横排「窗口不越界」语义对齐。

## 6. 附录：当前横向假设承重点（调研结论）

1. 窗口厚度 = `Metrics::h`，位置 = `widget_y_offset` + `commit` 的 y。
2. 定位三件套只算 x（`align_in_slot` / `resolve_rel_x` / `clamp_rel_x` / `fit_width`）。
3. 拖拽只算 dx、钳制用 `tb_w`。
4. 空隙探测一维 x（`find_free_interval` / `from_right` / `auto_slot` / `probe_once`）。
5. 布局「x 累加、y 居中」（`item_rects` / 徽章 / 三键 / 音乐面板 / `center_y`）。
6. 命中只比 x（`hovered_item_index`）、锚点只返回 `(x,width)`。
7. tooltip 竖排仅粗略兜底（`taskbar_tooltip.rs:278`）。
8. 无任务栏位置/尺寸变化监听；`screen_size` 只取主屏。
