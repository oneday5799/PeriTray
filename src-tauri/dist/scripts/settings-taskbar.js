/* settings-taskbar.js — 设置页·任务栏 tab：设备信息组件 + 音乐控制组件（两个独立开关）
 * 加载序 7/9 · 提供：initTaskbarTab()
 * 依赖：common.js / settings.js(config/bindToggle/initComboBox/createExpandableCard/saveConfig)
 *
 * ✓ 本页控件全部接线真实数据：
 *    · 「显示设备信息组件」开关 → `config.taskbar_widget_enabled`（默认关）
 *    · 「显示音乐控制组件」开关 → `config.taskbar_music_enabled`（默认关，**独立**）
 *    · 「常驻显示未连接的设备」开关 → `config.taskbar_show_disconnected`（默认关）
 *    · 已添加设备清单 + 「移除」 → `get_pinned_taskbar_list` / `toggle_pinned_taskbar_device`
 *    · 「任务栏窗口位置」下拉     → `config.taskbar_position`
 *      （auto_left / auto_right / fixed_left / fixed_center / fixed_right / drag）
 *    · 「任务栏内容缩放大小」下拉 → `config.taskbar_content_scale`（default/smaller）
 *
 * ✓ 两个组件开关**互相独立**：关掉「显示设备信息组件」**不会**
 *    关掉「显示音乐控制组件」，反之亦然。两个都开时，任务栏组件最右侧出现
 *    「切换」按钮（由后端 `taskbar_widget` 处理，本页不参与）。
 *
 * ✗ 本页**不提供设备添加入口**：添加在**弹出窗口**的设备卡片右键菜单
 *    「钉到任务栏」，与托盘的「添加到托盘」同一范式。本页只保留
 *    「查看已添加 + 移除」，且清单**必须含已断开设备**。
 *
 * ✗ 落盘**不是可选的**：后端 `config::taskbar_panel_for()` 直接读本页写的字段
 *    决定组件显示哪一块（判据见 `config::taskbar_panel_candidates`：
 *    候选 = 开关开 ∧ 有内容，只有两个候选都有时「记住的选择」才生效），窗口挂载
 *    全由 `config-changed` 驱动 ⇒ 这里不落盘就等于**控件是死的**。 */
function initTaskbarTab() {
  initTaskbarWidgetCard();
  initTaskbarMusicCard();
  initTaskbarShowDisconnectedCard();
  initTaskbarPositionCard();
  initTaskbarContentScale();
}
// ── 任务栏组件：总开关 + 已添加设备清单 ────────────────────────────
//
// ✓ 开关落 `config.taskbar_widget_enabled`（**默认关**）。
// ✗ **关闭不得清空设备列表**（关闭只隐藏组件，设备原样保留）；
//    后端 `should_show()` 也据此判为「开关 ∧ 列表非空」，两侧口径必须一致。
// ✓ 展开区列出**已添加**的设备（含已断开，置灰呈现）+ 每行「移除」按钮；
//    设备本身由弹出窗口右键菜单「钉到任务栏」添加，本页不再提供选择器。
function initTaskbarWidgetCard() {
  const card = document.getElementById("taskbar-widget-card");
  const toggle = document.getElementById("toggle-taskbar-widget");
  const items = document.getElementById("taskbar-widget-items");
  const arrow = document.getElementById("arrow-taskbar-widget");
  const list = document.getElementById("taskbar-widget-devices");
  const empty = document.getElementById("taskbar-widget-empty");
  if (!card || !toggle || !items || !list) return;

  const expandable = createExpandableCard(items, arrow);

  // ✓ 开关 → `config.taskbar_widget_enabled`。
  // ⚠ 判据写 `=== true` 而不是 `!!get()`：`!!undefined` 会把「老配置缺键」翻成 true，
  //    与「默认关闭」相悖（后端读入时已把老配置迁移成显式 true）。
  bindToggle("toggle-taskbar-widget", {
    get: () => config.taskbar_widget_enabled === true,
    set: (v) => { config.taskbar_widget_enabled = !!v; },
  });

  // 开关联动展开（与「固定位置」卡同款；用固定高度，理由见那边注释）
  toggle.addEventListener("change", () => {
    expandable.set(toggle.checked, "999px");
  });
  // ✓ 初始展开态**跟随开关**：开关开 ⇒ 展开（用户要看设备清单）；关 ⇒ 收起。
  expandable.setInstant(toggle.checked, "999px");
  expandable.bindHeaderClick(card, {
    extraGuards: [".toggle", "input"],
    expandHeight: "999px",
  });

  async function refreshList() {
    let rows = [];
    try {
      // ✓ 后端**已含已断开设备**（`group_taskbar_devices` 的反向补建占位条目），
      //    故前端不需要（也不该）自己按 `connected` 过滤。
      rows = (await invoke("get_pinned_taskbar_list")) || [];
    } catch (err) {
      window.showToast(tf("settings.taskbar.widget.load-failed", { detail: err }));
      return;
    }
    list.textContent = "";
    // ✓ 空态给一行说明，而不是留白 —— 否则用户会以为卡片坏了。
    if (empty) {
      empty.style.display = rows.length ? "none" : "";
      const txt = document.getElementById("taskbar-widget-empty-text");
      if (txt) {
        txt.textContent = rows.length
          ? ""
          : t("settings.taskbar.widget.empty");
      }
    }
    for (const r of rows) {
      const row = document.createElement("div");
      row.className = "card-item";

      const name = document.createElement("div");
      name.className = "card-item-name";
      name.textContent = r.name;
      // ✓ 已断开**置灰而非隐藏**：用户需要看见「这台我还钉着，只是没连」，
      //    否则会以为添加失败、反复去添加。
      if (!r.connected) {
        name.classList.add("dimmed");
        name.title = t("settings.taskbar.widget.not-connected");
      }

      const controls = document.createElement("div");
      controls.className = "card-item-controls";
      const remove = document.createElement("button");
      remove.className = "add-device-btn";
      remove.textContent = t("common.remove");
      remove.addEventListener("click", async () => {
        remove.disabled = true;
        try {
          // ✗ 复用 `toggle_pinned_taskbar_device`（语义 = 已钉则取消）：它按
          //    `key` + `fallback` **删净**全部命中项，两层判据与显示侧完全一致。
          //    ⚠ `alias: null` —— 别名不由本页设置（沿用旧选择器的口径）。
          await invoke("toggle_pinned_taskbar_device", {
            key: r.key,
            fallback: r.fallback ?? null,
            alias: null,
          });
          await refreshList();
        } catch (err) {
          window.showToast(String(err));
        } finally {
          remove.disabled = false;
        }
      });
      controls.appendChild(remove);

      row.appendChild(name);
      row.appendChild(controls);
      list.appendChild(row);
    }
  }

  // ✓ 首次进入 tab 就拉清单（设备枚举 600ms+，不能放页面加载时）。
  //    再次进入时刷新：设备可能被弹出窗口「钉/移出」，或热插拔。
  refreshList();

  // ✗ 切到本页时刷新。旧写法是 `if (view.classList.contains("active")) refreshList()`，
  //   **那是死代码**：`[data-tab="taskbar"]` 命中的是**导航项**，而 `.active` 是
  //   **面板**（`.tab-content active`）才有的 class，导航项用的是 `.is-selected`
  //   ⇒ 条件恒假 ⇒ 清单自初始化之后再没刷新过（在别处改名 / 钉移出都看不到）。
  const nav = document.querySelector('.win-nav-item[data-tab="taskbar"]');
  if (nav) {
    nav.addEventListener("click", () => {
      refreshList();
    });
  }

  // ✓ 对外暴露给设置页的 `config-changed` 处理器：改名发生在**别的窗口**时，
  //   用户正停在任务栏 tab 上、也不会切 tab ⇒ 没有别的刷新时机。
  window.refreshTaskbarWidgetCardList = refreshList;
}


/** 「显示音乐控制组件」单开关卡。 */
function initTaskbarMusicCard() {
  const card = document.getElementById("taskbar-music-card");
  const toggle = document.getElementById("toggle-taskbar-music");
  if (!card || !toggle) return;

  // ⚠ 判据写 `=== true` 而不是 `!!get()`：`!!undefined`（老配置缺键）会得到 false，
  //    而 false 恰是本项默认值 —— 结果对，但**读法有歧义**（分不清「显式关」与「没这个键」）。
  //    与上面那个开关的 `!== false` 写法**不同是有意的**：那边默认 true、本项默认 false，
  //    两边都得按「字段缺键时的默认值」选方向，别互相照抄。
  // ⚠ 落盘是**必须的**：后端 `config::taskbar_panel_for` 直接读本字段，
  //    不落盘 = 开关点了没反应。
  bindToggle("toggle-taskbar-music", {
    get: () => config.taskbar_music_enabled === true,
    set: (v) => { config.taskbar_music_enabled = !!v; },
  });

  // ✗ **刻意不加展开区**：音乐组件没有「已添加清单」这类内容。
}

/** 「常驻显示未连接的设备」单开关卡（默认关）。
 *
 * ✓ 判据写 `=== true`（与「显示音乐控制组件」同向）：本项默认也是关，
 *    但 `!!undefined` 的歧义读法照抄不得——两边各按「字段缺键时的默认值」选方向。
 * ⚠ 落盘是**必须的**：后端 `fetch_into_snapshot` 直接读本字段决定「未连接设备要不要
 *    入选」，不落盘 = 开关点了没反应。生效链 = `config-changed` → `apply_from_config`
 *    → 强制刷新重取数（无需重启）。
 */
function initTaskbarShowDisconnectedCard() {
  const card = document.getElementById("taskbar-show-disconnected-card");
  const toggle = document.getElementById("toggle-taskbar-show-disconnected");
  if (!card || !toggle) return;

  bindToggle("toggle-taskbar-show-disconnected", {
    get: () => config.taskbar_show_disconnected === true,
    set: (v) => { config.taskbar_show_disconnected = !!v; },
  });
}

// ✓ 六档的**存储值**表（顺序 = 下拉顺序），必须与 `config.rs::VALID_TASKBAR_POSITIONS`
//    与 settings.html 的 `data-value` 三处同集；本表只给**键名来源**，
//    ✗ 不存显示名（显示名的唯一入口 = common.js 的 `enumLabel`）。
//    位置：同集与形态判据的机械防线 = tools/local/verify-enum-i18n.mjs E9 / E10。
const POS_MODE_VALUES = [
  "auto_left",
  "auto_right",
  "fixed_left",
  "fixed_center",
  "fixed_right",
  "drag",
];

/** 「任务栏窗口位置」下拉卡（六档：自动两档 / 固定三档 / 手动拖拽）。 */
function initTaskbarPositionCard() {
  // 初始值取 config（覆盖 HTML 里写死的「自动靠右」文案），变更即落盘。
  // 范式与 `settings-general.js` 的 `combo-theme-mode` 等一致。
  // ✓ 六档语义（判据 → config.rs 的 `taskbar_position` 字段注释）：
  //   fixed_* 的可用区 = **整条任务栏**；auto_* = **避让已有按钮**落进真实空隙
  //   （靠左取最左、靠右取最右），取不到可信占用区就退回整条任务栏（等效居中）；
  //   drag = 用户拖着摆（落点在后端 `taskbar_custom_x`，本页不管）。
  // ⚠ 缺键回落 "auto_right"：后端默认档也是它，两侧口径一致（旧配置文件无此键）。
  initComboBox("combo-taskbar-position", config.taskbar_position || "auto_right", async (val) => {
    config.taskbar_position = val;
    await saveConfig();
  });

  // ✓ 六档的**文案**随任务栏朝向切换：竖排 / 顶部任务栏下「靠左/靠右」描述的是错的方向。
  //    ✗ 只改显示文案，**不动** `data-value` —— 档位值必须与后端逐字一致（见 HTML 注释）。
  // ⚠ 查询失败或未注入时保持「靠左/靠右」（旧行为）；后端取不到任务栏时按显式分支回落 `bottom`。
  async function applyOrientationLabels() {
    let edge = "bottom";
    try {
      edge = (await invoke("get_taskbar_orientation")) || "bottom";
    } catch (_err) {
      // 查询失败保持「靠左/靠右」文案（旧行为）
    }
    const vertical = edge === "left" || edge === "right";
    // ✓ 六档显示名只从 `enumLabel` 现取：轴由 `vertical` 选（纵排词条只在贴左/右边时用），
    //    键名 = `enum.pos-mode-<h|v>.<存储值>`，六档 × 两轴 = 12 枚词条。
    // ✗ 本文件不得再出现「存储值 → 中文」表：那是枚举显示名的第二份来源。
    const map = Object.fromEntries(
      POS_MODE_VALUES.map((v) => [v, enumLabel(vertical ? "pos-mode-v" : "pos-mode-h", v)]),
    );
    const box = document.getElementById("combo-taskbar-position");
    if (!box) return;
    for (const item of box.querySelectorAll(".win-combo-item")) {
      const span = item.querySelector(".win-combo-item-content");
      if (span && map[item.dataset.value]) span.textContent = map[item.dataset.value];
    }
    // ✓ 收起态的文案在 `.win-combo-btn > .win-combo-content` 上，由 `bindComboBox`
    //    在选中时从对应项的 `.win-combo-item-content` 拷贝 ⇒ 上面改完必须同步重写它。
    const shown = box.querySelector(".win-combo-btn .win-combo-content");
    const current = config.taskbar_position || "auto_right";
    if (shown && map[current]) shown.textContent = map[current];
  }
  applyOrientationLabels();
  // ✓ 设置窗再次聚焦时重查：用户可能刚在系统「个性化」里换了任务栏位置，
  //    而页面不会因此重载 —— `focus` 是唯一不需要轮询的时机。
  window.addEventListener("focus", applyOrientationLabels);
}

// 「任务栏内容缩放大小」下拉 → `config.taskbar_content_scale`（default / smaller）。
//
// ✗ **作用域**：只改**内容**（图标边长 / 信息文字字号 /
//    随内容缩放的间距与项宽上限），**底衬恒按系统 DPI**（窗口高度、圆角不受本项影响）。
//    落地在 `taskbar_widget::Metrics`：内容走 `content_dpi`，底衬走 `dpi`，两者分开换算。
function initTaskbarContentScale() {
  // ✓ 初始值取 config（覆盖 HTML 里写死的「默认」文案）；变更即落盘。
  //    ⚠ 落盘后由后端 `config-changed` → `apply_from_config` → `FORCE_REPAINT` +
  //       `refresh_async` 重算宽度并重绘 ⇒ **本项不需要重启即生效**（不是「下次启动才变」）。
  //    ⚠ 缺键时回落 "default"：后端默认档也是它，两侧口径一致（旧配置文件无此键）。
  initComboBox(
    "combo-taskbar-content-scale",
    config.taskbar_content_scale || "default",
    async (val) => {
      config.taskbar_content_scale = val;
      await saveConfig();
    },
  );
}
