/* settings.js — 设置页·入口框架：init 装配/导航与 tab 切换/ComboBox 装配薄壳/更新检测横切流程/
 *            NumberBox 焦点装配/材质浮层背景/config-changed 与 locale-changed 与 settings-tab 监听/自绘标题栏装配
 * 加载序 11/11（最后执行，调用各分区脚本提供的 init 系列与刷新函数）
 * 提供：saveConfig/createCheckableMenu/bindToggle/createToggle/createExpandableCard/
 *       initComboBox/runUpdateCheck/copyToClipboard/showUpdateErrorFlyout/renderUpdateInfobar/
 *       updateFlyoutBackdrop 等框架级共享函数，以及远程播控两张卡的共享口径
 *       remoteEventPayload/remotePhaseTextKey/remotePhaseClass/makeFailureToaster
 * 依赖：common.js 全局 API + 各分区脚本(settings-lan/settings-dlna/general/shortcut/devices/
 *       audio/taskbar/about) */
let config = null;
// 「基线副本」= 本页**上次从后端收到的整份快照**。
// saveConfig() 会把它随请求一起发回，后端据此算出用户真正改了哪些字段，
// 只套用这些字段 —— 否则整份覆盖会抹掉弹窗侧并发的改名/隐藏等改动。
// ⚠ 必须是独立深拷贝：各分区脚本都直接在 config 上就地改字段，
// 若与 config 指向同一对象，差异永远是空集，修复即失效。
let configBase = null;

/**
 * 深比较两个配置值（字段级）。
 * ⚠ **不能用引用相等**：本页各分区脚本大量**就地改嵌套对象**
 * （如 `config.device_names[id] = name`、`config.device_groups[id] = g`），
 * 引用不变但内容已变；而 `configBase` 是独立深拷贝，两边引用必然不同。
 * 数组与对象一律按「内容相等」判定，**元素顺序敏感**（本仓数组字段都是小集合，
 * 顺序由用户操作决定，顺序变化即视为一次真实改动）。
 */
function isSameConfigValue(a, b) {
  if (a === b) return true;
  if (a === null || b === null) return false;
  if (typeof a !== "object" || typeof b !== "object") return false;
  if (Array.isArray(a) !== Array.isArray(b)) return false;
  const ka = Object.keys(a);
  const kb = Object.keys(b);
  if (ka.length !== kb.length) return false;
  for (const k of ka) {
    if (!Object.prototype.hasOwnProperty.call(b, k)) return false;
    if (!isSameConfigValue(a[k], b[k])) return false;
  }
  return true;
}

/**
 * 算出「本页尚未落盘的本地改动」——`configBase` → `config` 的**稀疏补丁**
 * （只含值发生变化的顶层字段）。无改动时返回 `null`。
 */
function localPendingPatch() {
  if (!config || !configBase) return null;
  const keys = new Set([...Object.keys(configBase), ...Object.keys(config)]);
  const patch = {};
  let changed = 0;
  for (const key of keys) {
    if (!isSameConfigValue(configBase[key], config[key])) {
      patch[key] = structuredClone(config[key]);
      changed++;
    }
  }
  return changed === 0 ? null : patch;
}

/**
 * 把「本页尚未落盘的改动」重放到一份新快照上。
 *
 * 逐字段**三态判定**（`B` = 旧基线 `configBase`、`L` = 本页当前值 `config`、
 * `S` = 新快照）：
 * - `L === B`：该字段本页没改过 → 直接用 `S`（外部改动正常生效）。
 * - `S === L`：快照里已经是本地值 → 无事可做。
 * - `S === B`：**快照没动这个字段** ⇒ 外部改动与本地改动互不相干，
 *   **保留 `L`**。这是本条要修的核心场景——用户刚点了一下、还没落盘，
 *   外部快照到达，这一下不能被吞掉。
 * - 三者互不相同（真三方冲突）：**采纳 `S`** 并 `console.warn` 点名。
 *   为什么不是「本页优先」：后端是唯一权威，且这种形态最常见的成因是
 *   **后端对我们刚保存的值做了归一化**（`normalize_config`）——
 *   若本页硬保留原值，UI 会永远显示未归一化的旧值且每次保存都被改回去。
 *   取舍：**宁可让外部覆盖，也不与后端对峙**；冲突有 warn 日志可追。
 */
function mergeLocalEdits(snapshot) {
  const pending = localPendingPatch();
  if (!pending) return snapshot;
  const out = structuredClone(snapshot);
  const conflicted = [];
  for (const key of Object.keys(pending)) {
    if (isSameConfigValue(snapshot[key], pending[key])) continue;
    if (isSameConfigValue(snapshot[key], configBase[key])) out[key] = pending[key];
    else conflicted.push(key);
  }
  if (conflicted.length) {
    console.warn(
      "[settings] 本地未落盘改动与后端快照冲突，已采纳后端：" + conflicted.join(", ")
    );
  }
  return out;
}

/**
 * 接受一份来自后端的整份配置快照：同时刷新工作副本与基线副本。
 * **只有来自后端的快照**才走这里；本地派生的浅拷贝（如 `{ ...config }`）不走，
 * 否则会把用户的未落盘改动误当成基线，差异被清零。
 *
 * `keepLocalEdits`**默认为 `true`**——即「外部/后端快照到达时，
 * 保留本页尚未落盘的改动」。这样设计是为了让**忘记传参**也不会造成静默丢改动
 * （安全的那一侧做默认值）；确实需要「无条件整份采纳」时，必须**显式**
 * 传 `false` 并写明理由。
 *
 * ⚠ 本函数有**多处调用点**，改动语义时务必一并核对（`grep -rn "acceptConfig"`）：
 *   `settings.js`（首份快照 = 唯一的 `false`、`config-changed` 处理器）
 *   `settings-audio.js:10/60`、`settings-devices.js:14/118`、
 *   `settings-shortcut.js:131/166`
 *   ——后 6 处都是「改完后端某个字段后重新拉取整份配置」，
 *   **它们同样会吞掉用户在别处（如刚改的日志级别）的未落盘改动**，
 *   所以必须保留本地改动（这也是「只修 `config-changed` 一处」不够用的原因：
 *   该处理器自己就会经 `loadDevicesAsync()` 走到这里）。
 */
function acceptConfig(snapshot, { keepLocalEdits = true } = {}) {
  if (!snapshot) return;
  config = keepLocalEdits ? mergeLocalEdits(snapshot) : snapshot;
  configBase = structuredClone(snapshot);
}
let activeSettingsMenu = null;
// 导航就绪门：get_config 往返期间各标签页内容尚未初始化，
// 此期间的点击/托盘事件先记录、init 完成后统一补执行（防首次切换播在空白面板上）
let settingsNavReady = false;
let pendingNavTab = null;
registerContextMenu({ get menu() { return activeSettingsMenu; }, set menu(v) { activeSettingsMenu = v; } });

// [data-tip] 提示：定位与 DOM 复用 common.js 的边界避让实现
document.addEventListener("pointerenter", (e) => {
  const el = e.target.closest?.("[data-tip]");
  if (el) showSessionTip(el, el.dataset.tip);
}, true);
document.addEventListener("pointerleave", (e) => {
  const el = e.target.closest?.("[data-tip]");
  if (el) hideSessionTip();
}, true);

async function saveConfig() {
  try {
    // base + newConfig 一起送：后端只套用两者之间的差异
    await invoke("update_config", { base: configBase, newConfig: config });
  } catch (e) {
    console.error("Failed to save config:", e);
  }
}

// ── 复选型多选菜单（低电量设备 / 强制静音设备共用的右键菜单壳） ─────────
// 仅负责 DOM 骨架（context-menu + leading 勾选图标 + 定位 + activeSettingsMenu 登记），
// 数据源/过滤/config 字段/空态文案由调用点注入；onToggle 负责更新 config 并同步 checked。
function createCheckableMenu({ anchor, items, checked, onToggle, emptyText }) {
  if (activeSettingsMenu) {
    hideAllContextMenus();
    return;
  }

  const menu = document.createElement("div");
  menu.className = "context-menu";
  menu.style.maxHeight = "360px";
  menu.style.overflowY = "auto";

  for (const { key, label } of items) {
    const item = document.createElement("div");
    item.className = "context-menu-item";
    item.style.display = "flex";
    item.style.alignItems = "center";

    const leading = document.createElement("span");
    leading.className = "context-menu-leading";
    if (checked.has(key)) {
      leading.appendChild(createCheckIcon());
    }
    item.appendChild(leading);

    const labelEl = document.createElement("span");
    labelEl.textContent = label;
    item.appendChild(labelEl);

    item.addEventListener("click", async (ev) => {
      ev.stopPropagation();
      await onToggle(key);
      leading.innerHTML = "";
      if (checked.has(key)) {
        leading.appendChild(createCheckIcon());
      }
    });

    menu.appendChild(item);
  }

  if (menu.childElementCount === 0) {
    const empty = document.createElement("div");
    empty.className = "context-menu-item";
    empty.textContent = emptyText;
    menu.appendChild(empty);
  }

  document.body.appendChild(menu);
  const rect = anchor.getBoundingClientRect();
  clampMenuPosition(menu, rect.right - menu.offsetWidth, rect.bottom + 4);
  activeSettingsMenu = menu;
}

function bindToggle(id, { get, set, onChange }) {
  const el = document.getElementById(id);
  if (!el) return;
  el.checked = !!get();
  el.addEventListener("change", async () => {
    set(el.checked);
    await saveConfig();
    if (onChange) await onChange(el.checked);
  });
}

function createToggle(checked, onChange, extraClass) {
  const toggle = document.createElement("label");
  toggle.className = "toggle" + (extraClass ? " " + extraClass : "");
  const input = document.createElement("input");
  input.type = "checkbox";
  input.checked = !!checked;
  const slider = document.createElement("span");
  slider.className = "slider";
  toggle.appendChild(input);
  toggle.appendChild(slider);
  if (onChange) input.addEventListener("change", () => onChange(input));
  return { toggle, input };
}

// ── 折叠卡骨架（设置页各折叠卡共享的展开/收起机制） ─────────
// 展开 = .show 类 + arrow 旋转 + inline max-height；CSS 基础态为收起（.card-items{max-height:0}）。
// expandHeight 取值："content"=按内容实测（scrollHeight，适合内容动态的卡）；
//                    "999px" 等固定值=高度上限（适合内容受控的卡），与既有行为一一对应。
function createExpandableCard(items, arrow) {
  function apply(expanded, expandHeight) {
    items.classList.toggle("show", expanded);
    if (arrow) arrow.classList.toggle("expanded", expanded);
    items.style.maxHeight = expanded
      ? (expandHeight === "content" ? items.scrollHeight + "px" : expandHeight)
      : "0px";
  }

  return {
    // 常规切换：带 max-height 过渡动画
    set(expanded, expandHeight = "999px") { apply(expanded, expandHeight); },

    // 初始化恢复：展开分支抑制过渡（避免页面加载时播放收展动画）；收起分支与常规等价
    setInstant(expanded, expandHeight = "999px") {
      if (!expanded) { apply(false); return; }
      items.style.transition = "none";
      apply(true, expandHeight);
      requestAnimationFrame(() => { items.style.transition = ""; });
    },

    // 绑定"点击卡片头部切换"。extraGuards：额外点击排除选择器（如 .toggle/button/a/input）。
    // onChanged(newExpanded)：切换后的附加动作（状态记忆、联动刷新等）。
    bindHeaderClick(card, { extraGuards = [], expandHeight = "999px", onChanged } = {}) {
      card.addEventListener("click", (e) => {
        if (e.target.closest(".card-items")) return;
        for (const sel of extraGuards) {
          if (e.target.closest(sel)) return;
        }
        const expanded = !items.classList.contains("show");
        apply(expanded, expandHeight);
        if (onChanged) onChanged(expanded);
      });
    },
  };
}

// ComboBox 行为核心已上移 common.js（bindComboBox/createComboBox）——弹窗「修改信息」
// 对话框与设置页共用同一份开合/定位/动画实现，✗ 两页不许各写一份。
// 本页只剩按 id 装配的薄壳（静态标记在 settings.html）。
/// 判据：本函数必须把 `bindComboBox` 的句柄回给调用方；不需要句柄的调用方忽略返回值即可。
/// 依据：要「由模型反向同步选中项」的调用方（两张卡的网卡下拉）拿不到句柄就只能自己切
///   `.selected` 类——那是把闭包私有的 `currentValue` 抄成第二份，下一次开合浮层就被旧值顶回去。
/// 位置：句柄消费点有两处 = settings-lan.js::lanLoadInterfaces 与 settings-dlna.js::dlnaLoadInterfaces，
///   同步动作分别见同文件::lanRenderAddress 与 ::dlnaRenderAddress。
function initComboBox(comboId, selectedValue, onChange) {
  const combo = document.getElementById(comboId);
  if (!combo) return null;
  return window.bindComboBox(combo, selectedValue, onChange);
}

// ── 远程播控两张卡的共享口径（事件解包 / 相位档位 / 失败 toast 去重）──────
// ✓ 本节是「本机状态卡」两张卡（settings-lan.js 的局域网控制、settings-dlna.js 的 DLNA 投播）
//   四条逻辑腿的唯一实现点：状态事件载荷解包、相位 → 文案键、相位 → CSS 类、failed toast 去重位。
// 依据：两卡是同构呈现——`LanStatus` 与 `DlnaStatus` 的 `phase` 是同样的五档 snake_case 枚举，
//   状态节点共用 settings.css 的 `.lan-status-text` / `.lan-phase-*` 一族（样式表里没有任何
//   `.dlna-` 类）。分两份写时新增一档相位必然只改一侧（表现是一卡变色、另一卡落回灰）。
// ⚠ 两支卡片脚本在本页**先于** settings.js 执行（加载序 3/11、4/11，宿主 11/11），所以引用本节
//   符号只许写在函数体里、由各卡 `init*Tab()` 的装配序列驱动；模块顶层求值会 `ReferenceError`，
//   而 check.mjs 的加载序审计拦不住它（AGENTS「防护边界」）。
// 位置：消费点只有两卡的渲染腿与事件订阅腿——settings-lan.js::applyLanStatus / initLanTab，
//   settings-dlna.js::dlnaApplyStatus / dlnaInitTab；✗ 不得在两卡脚本里再抄一份档位表。

/// 判据：Tauri 状态事件的载荷解包只在本函数做一次——✗ 两卡 handler 不得各写一份 `"payload" in e`。
/// 依据：`common.js::onTauriEvent` 把 handler 原样交给 `ev.listen`，本机腿收到的是 `{ event, id, payload }`
///   包装；命令返回值那条腿没有包装 ⇒ 无 `payload` 字段时原样回落。
function remoteEventPayload(e) {
  if (e && typeof e === "object" && "payload" in e) return e.payload;
  return e;
}

/// 判据：phase → 文案键的五档链只在本函数落，两卡按自己的键前缀取词；
///   ✗ 调用点不得各写一份 phase → 文案的映射。
/// 依据：未知档位（含状态未到的 `undefined`）一律落 `stopped` 档，与 `remotePhaseClass` 的兜底档
///   同向——✗ 不得回空串，那会把「已停止」读成「这一行没渲染」。
/// ⚠ 键是拼接形态，`check-i18n.mjs` 判据 5 够不到它（该判据的引用提取只匹配 `t("字面量")`，
///   即脚本里的 `REF_BARE` 常量）⇒ 前端侧无防线，但 Rust 侧有机械对账：改本函数取键链、
///   双包键或 `DlnaPhase`/`LanPhase` 档位，必须同批改 `dlna/model.rs::dlna_phase_keys_reconcile_with_both_packs`
///   与 `lan_control/model.rs::lan_phase_keys_reconcile_with_both_packs`（本表是两用例后缀表的唯一前端口径）。
function remotePhaseTextKey(phase, prefix) {
  if (phase === "starting") return prefix + ".starting";
  if (phase === "running") return prefix + ".running";
  if (phase === "stopping") return prefix + ".stopping";
  if (phase === "failed") return prefix + ".failed";
  return prefix + ".stopped";
}

/// 判据：状态节点的 class 串只在本函数拼——✗ 两卡不得各写一份 `"lan-status-text lan-phase-"` 字面量。
/// 依据：`lan-phase-` 前缀在 settings.css 与 JS 两侧必须逐字相同，抄第二份就是「改一侧静默无色」。
function remotePhaseClass(phase) {
  return "lan-status-text lan-phase-" + (phase || "stopped");
}

/// 判据：failed 错误码的一次性 toast 去重位只由本工厂给出，每卡持一个闭包位；
///   ✗ 调用点不得再判一次「码变没变」（两份位必然各自漂移成漏报或刷屏）。
/// 依据：failed 期间状态事件会反复推同一载荷（开关回灌 / 手动刷新），同码只报一次；
///   位随「码变或离 failed」复位（离 failed 时取到的 `code` 是空串），新一轮失败要再报。
/// 位置：载荷取法（`s.phase` / `s.error.code` / `s.error.message`）也在这里，两卡同形；
///   工厂只能在函数体内调用（本节头注释的加载序判据）。
function makeFailureToaster() {
  let notified = "";
  return (s) => {
    const failed = s.phase === "failed" && s.error;
    const message = failed ? String(s.error.message || "").trim() : "";
    const code = failed ? String(s.error.code || "") : "";
    if (code === notified) return;
    notified = code;
    if (message !== "") showToast(message, null, true);
  };
}

function initNavigation() {
  let currentTabIndex = 0;
  const INDICATOR_SIZE = 16;
  const EASE_OUT = "cubic-bezier(0.1, 0.9, 0.2, 1)";

  function getIndicatorY(item) {
    const itemRect = item.getBoundingClientRect();
    const panelRect = document.querySelector(".win-nav-left-panel").getBoundingClientRect();
    return itemRect.top - panelRect.top + (itemRect.height / 2) - (INDICATOR_SIZE / 2);
  }

  function setIndicatorStyle(indicatorEl, y, h) {
    indicatorEl.style.transform = `translateY(${y}px)`;
    indicatorEl.style.height = (h || INDICATOR_SIZE) + "px";
    indicatorEl.style.transition = "none";
  }

  function animateIndicator(oldY, newY) {
    const indicatorEl = document.getElementById("nav-indicator");
    if (!indicatorEl) return;
    indicatorEl.getAnimations().forEach(a => a.cancel());
    const distance = Math.abs(newY - oldY);
    const edge = Math.min(oldY, newY);
    const keyframes = [
      { transform: `translateY(${oldY}px)`, height: INDICATOR_SIZE + "px", offset: 0, easing: "cubic-bezier(0.9, 0.1, 1, 0.2)" },
      { transform: `translateY(${edge}px)`, height: (distance + INDICATOR_SIZE) + "px", offset: 0.333, easing: EASE_OUT },
      { transform: `translateY(${newY}px)`, height: INDICATOR_SIZE + "px", offset: 1 }
    ];
    const anim = indicatorEl.animate(keyframes, { duration: 200, fill: "forwards" });
    anim.onfinish = () => {
      // 回写最终位并立即释放动画：fill:"forwards" 的已完成动画仍会覆盖后续
      // inline 样式（折叠侧栏时 repositionIndicator 重算的 transform 会被旧动画值压住）
      indicatorEl.style.transform = `translateY(${newY}px)`;
      indicatorEl.style.height = INDICATOR_SIZE + "px";
      anim.cancel();
    };
  }

  // 标签切换（NavigationView 左侧模式）
  const navItems = document.querySelectorAll(".win-nav-item");
  const pageHeader = document.getElementById("page-header");
  navItems.forEach((tab, index) => {
    tab.addEventListener("click", () => {
      if (!settingsNavReady) { pendingNavTab = tab; return; }
      if (currentTabIndex === index) return;
      const oldIndex = currentTabIndex;

      navItems.forEach(item => {
        item.classList.remove("is-selected");
        item.setAttribute("aria-selected", "false");
        item.setAttribute("tabindex", "-1");
      });
      tab.classList.add("is-selected");
      tab.setAttribute("aria-selected", "true");
      tab.setAttribute("tabindex", "0");

      // 指示条位移，带拉伸动画
      const indicatorEl = document.getElementById("nav-indicator");
      if (indicatorEl) {
        const oldTransform = indicatorEl.style.transform;
        const oldY = oldTransform ? parseFloat(oldTransform.match(/translateY\(([-\d.]+)px\)/)?.[1] || 0) : 0;
        const newY = getIndicatorY(tab);
        animateIndicator(oldY, newY);
      }

      // 滑动过渡 —— 方向恒定：旧内容上移离开，新内容自底部滑入
      const oldContent = document.getElementById("tab-" + navItems[oldIndex].dataset.tab);
      const newContent = document.getElementById("tab-" + tab.dataset.tab);

      document.querySelectorAll(".tab-content").forEach(c => {
        c.classList.remove("slide-enter-down", "slide-leave-up", "slide-active");
      });

      if (oldContent) oldContent.classList.add("slide-leave-up");
      newContent.classList.add("slide-active", "slide-enter-down");

      setTimeout(() => {
        if (oldContent) oldContent.classList.remove("active", "slide-leave-up", "slide-active");
      }, 170);

      if (pageHeader) pageHeader.textContent = tab.querySelector(".label").textContent;
      currentTabIndex = index;
    });
  });

  // 布局稳定后再初始化指示条位置
  function initIndicator() {
    const selected = document.querySelector(".win-nav-item.is-selected");
    if (!selected) return;
    const indicatorEl = document.getElementById("nav-indicator");
    if (!indicatorEl) return;
    const y = getIndicatorY(selected);
    if (y >= 0 && y < 500) {
      setIndicatorStyle(indicatorEl, y);
    } else {
      requestAnimationFrame(() => initIndicator());
    }
  }
  requestAnimationFrame(() => requestAnimationFrame(initIndicator));

  // 侧栏折叠/窗口缩放时重算指示条 Y（header 高度变化会使导航项垂直位移）
  function repositionIndicator() {
    const selected = document.querySelector(".win-nav-item.is-selected");
    const indicatorEl = document.getElementById("nav-indicator");
    if (!selected || !indicatorEl) return;
    // 取消进行中的指示条动画（Web Animations 会覆盖直接写 style.transform）
    indicatorEl.getAnimations().forEach(a => a.cancel());
    const y = getIndicatorY(selected);
    if (y >= 0 && y < 500) {
      setIndicatorStyle(indicatorEl, y);
    }
  }
  let repositionRaf = 0;
  function scheduleReposition() {
    cancelAnimationFrame(repositionRaf);
    repositionRaf = requestAnimationFrame(repositionIndicator);
  }
  window.addEventListener("resize", scheduleReposition);
  window.matchMedia("(max-width: 820px)").addEventListener("change", scheduleReposition);
}

async function runUpdateCheck(btnId) {
  const btn = document.getElementById(btnId);
  if (!btn) return;
  const originalText = btn.textContent;
  btn.textContent = t("settings.update.checking");
  btn.disabled = true;
  const timeoutId = setTimeout(() => {
    btn.textContent = originalText;
    btn.disabled = false;
  }, 30000);

  try {
    const status = await invoke("check_for_update", {
      includePrerelease: config.include_prerelease || false
    });
    clearTimeout(timeoutId);
    renderUpdateInfobar(status);
    if (status.status === "update") {
      showToast(
        tf("settings.update.found", {
          latest: status.latestVersion,
          current: status.currentVersion
        }),
        () => invoke("open_url", { url: status.releaseUrl })
      );
    } else if (status.status === "storeUpdate") {
      showToast(
        t("settings.update.store-found"),
        () => invoke("open_url", { url: status.releaseUrl })
      );
    } else if (status.status === "latest") {
      showToast(t("settings.update.latest"));
    } else if (status.status === "error") {
      const err = status.error || "";
      showToast(describeUpdateError(
        classifyUpdateError(err),
        tf("settings.update.err-generic", { detail: err })
      ));
    }
  } catch (e) {
    clearTimeout(timeoutId);
    const err = String(e);
    renderUpdateInfobar({
      status: "error",
      currentVersion: "",
      latestVersion: "",
      releaseUrl: "",
      error: err
    });
    showToast(describeUpdateError(
      classifyUpdateError(err),
      tf("settings.update.err-generic", { detail: err })
    ));
  } finally {
    btn.textContent = originalText;
    btn.disabled = false;
  }
}

function selectTab(tab) {
  const nav = document.querySelector(`.win-nav-item[data-tab="${tab}"]`);
  if (nav) nav.click();
}

const UPDATE_ICONS = {
  success: '<svg width="16" height="16" viewBox="0 0 16 16" fill="currentColor" aria-hidden="true"><path d="M8 1.5a6.5 6.5 0 1 0 0 13 6.5 6.5 0 0 0 0-13zm3.53 4.03l-4.28 4.28-1.78-1.77a.75.75 0 1 0-1.06 1.06l2.31 2.31c.29.3.77.3 1.06 0l4.81-4.81a.75.75 0 1 0-1.06-1.06z"/></svg>',
  warning: '<svg width="16" height="16" viewBox="0 0 16 16" fill="currentColor" aria-hidden="true"><path d="M8 1.5L.75 14.5h14.5L8 1.5zm0 3.26l5.04 8.74H2.96L8 4.76zM8.75 7.5v3a.75.75 0 1 1-1.5 0v-3a.75.75 0 1 1 1.5 0zM8 12.5a.75.75 0 1 0 0-1.5.75.75 0 0 0 0 1.5z"/></svg>',
  error: '<svg width="16" height="16" viewBox="0 0 16 16" fill="currentColor" aria-hidden="true"><path d="M8 1.5a6.5 6.5 0 1 0 0 13 6.5 6.5 0 0 0 0-13zm0 12A5.5 5.5 0 1 1 8 2.5a5.5 5.5 0 0 1 0 11zm2.03-8.53L8 6.94 5.97 4.97 4.97 5.97 6.94 8l-1.97 2.03 1 1L8 9.06l2.03 1.97 1-1L9.06 8l1.97-2.03-1-1z"/></svg>'
};

const RELEASES_URL = "https://github.com/oneday5799/PeriTray/releases";

function hideUpdateErrorFlyout() {
  const flyout = document.getElementById("about-update-flyout");
  if (flyout) flyout.hidden = true;
  if (window.__updateFlyoutDismiss) {
    document.removeEventListener("pointerdown", window.__updateFlyoutDismiss);
    window.__updateFlyoutDismiss = null;
  }
}

function copyToClipboard(text) {
  if (navigator.clipboard && navigator.clipboard.writeText) {
    return navigator.clipboard.writeText(text);
  }
  return new Promise((resolve, reject) => {
    try {
      const ta = document.createElement("textarea");
      ta.value = text;
      ta.style.position = "fixed";
      ta.style.opacity = "0";
      document.body.appendChild(ta);
      ta.focus();
      ta.select();
      const ok = document.execCommand("copy");
      document.body.removeChild(ta);
      ok ? resolve() : reject(new Error("copy failed"));
    } catch (e) {
      reject(e);
    }
  });
}

// ── 更新检测错误文案（三处取词的收敛点）──────────────────────────────
// ✓ 分类标记一律从语言包现取：后端 `status.error` 由 `update.rs` 经 `i18n::t("error.update.*")`
//   按**当前语言**渲染，只有读同一份包才比对得上——写死中文标记在英文界面下会让下面七个
//   档位整体失效（后端此时给的是英文句子，`includes("超时")` 一类永远为假）。
// ✓ 依据：包值按第一个 `{` 截断即得后端句子的固定前缀（占位符两边同源）；包未就绪时 `t()`
//   返回键名 ⇒ 前缀匹配不上，退回调用方的兜底句而不是误分类。
// ✓ 档位顺序不可调：`error.update.rate-limited` 的模板自带 "(403)"，`forbidden` 必须排在它之后，
//   否则限流会被报成「请求被拒绝」；`store-service` 同理必须排在 `store-query` 之前。
// 位置：本表与下面两个函数是全文件唯一的错误分类/取词点，成功分支 toast、异常分支 toast、
//   浮层摘要行三处都走它（✗ 不得在调用点再补一份 `includes` 判断）。
const UPDATE_ERROR_RULES = [
  { kind: "timeout", marker: () => t("error.update.timeout"), ascii: ["timeout"] },
  { kind: "rate-limited", marker: () => t("error.update.rate-limited"), ascii: ["rate_limited"] },
  { kind: "forbidden", marker: () => "", ascii: ["403"] },
  { kind: "not-found", marker: () => "", ascii: ["404"] },
  { kind: "parse", marker: () => t("error.update.parse"), ascii: [] },
  { kind: "store-service", marker: () => t("error.update.store-init"), ascii: [] },
  { kind: "store-query", marker: () => t("error.update.store-query"), ascii: ["Store"] }
];

/** 错误文本 → 分类档位；认不出返回 ""（兜底形态由调用方决定）。 */
function classifyUpdateError(err) {
  for (const rule of UPDATE_ERROR_RULES) {
    const stem = rule.marker().split("{")[0];
    if (stem && err.includes(stem)) return rule.kind;
    if (rule.ascii.some((token) => err.includes(token))) return rule.kind;
  }
  return "";
}

/** 档位 → 用户可见的一句说明；无档位时原样返回 `fallback`（浮层传 "" 表示不显示摘要行）。 */
function describeUpdateError(kind, fallback) {
  switch (kind) {
    case "timeout": return t("settings.update.err-timeout");
    case "rate-limited": return t("settings.update.err-rate-limited");
    case "forbidden": return t("settings.update.err-forbidden");
    case "not-found": return t("settings.update.err-not-found");
    case "parse": return t("settings.update.err-parse");
    case "store-service": return t("settings.update.err-store-service");
    case "store-query": return t("settings.update.err-store-query");
    default: return fallback;
  }
}

function extractErrorCode(err) {
  const m = String(err).match(/\((\d{2,5})\)\s*$/);
  return m ? m[1] : "";
}

function showUpdateErrorFlyout(errorText, anchorBtn) {
  const flyout = document.getElementById("about-update-flyout");
  const summaryEl = document.getElementById("about-update-error-summary");
  const textEl = document.getElementById("about-update-error-text");
  if (!flyout || !textEl) return;
  const detail = errorText || t("settings.update.err-unknown");
  const code = extractErrorCode(detail);
  const message = code ? detail.replace(/\(\d{2,5}\)\s*$/, "").trim() : detail;
  if (summaryEl) {
    const summary = describeUpdateError(classifyUpdateError(detail), "");
    summaryEl.textContent = summary;
    summaryEl.hidden = !summary;
  }
  textEl.textContent = code ? tf("settings.update.err-code", { message: message, code: code }) : message;
  flyout.hidden = false;
  const rect = anchorBtn.getBoundingClientRect();
  let left = rect.right - flyout.offsetWidth;
  let top = rect.bottom + 8;
  if (left < 8) left = 8;
  if (top + flyout.offsetHeight > window.innerHeight - 8) {
    top = Math.max(8, rect.top - flyout.offsetHeight - 8);
  }
  flyout.style.left = left + "px";
  flyout.style.top = top + "px";

  const copyBtn = document.getElementById("about-update-error-copy");
  copyBtn.onclick = async () => {
    try {
      await copyToClipboard(detail);
      showToast(t("settings.update.copied"));
    } catch (e) {
      showToast(t("settings.update.copy-failed"));
    }
    hideUpdateErrorFlyout();
  };

  const dismiss = (e) => {
    if (!flyout.contains(e.target) && e.target !== anchorBtn && !anchorBtn.contains(e.target)) {
      hideUpdateErrorFlyout();
    }
  };
  window.__updateFlyoutDismiss = dismiss;
  document.addEventListener("pointerdown", dismiss);
}

function renderUpdateInfobar(status) {
  const bar = document.getElementById("about-update-infobar");
  if (!bar) return;
  if (!status || !status.status) {
    bar.hidden = true;
    return;
  }
  bar.hidden = false;
  bar.classList.remove("win-infobar-success", "win-infobar-warning", "win-infobar-error");

  const icon = document.getElementById("about-update-icon");
  const content = document.getElementById("about-update-content");
  const action = document.getElementById("about-update-action");
  if (!icon || !content || !action) return;
  action.hidden = false;

  const isStore = status.releaseUrl && status.releaseUrl.startsWith("ms-windows-store://");

  if (status.status === "latest") {
    bar.classList.add("win-infobar-success");
    icon.innerHTML = UPDATE_ICONS.success;
    if (isStore) {
      content.textContent = tf("settings.update.infobar-latest-store", { version: status.currentVersion });
      action.hidden = true;
    } else {
      content.textContent = tf("settings.update.infobar-latest", { version: status.currentVersion });
      action.textContent = t("settings.update.changelog");
      action.onclick = () => invoke("open_url", { url: RELEASES_URL });
    }
  } else if (status.status === "update") {
    bar.classList.add("win-infobar-warning");
    icon.innerHTML = UPDATE_ICONS.warning;
    content.textContent = tf("settings.update.infobar-update", {
      latest: status.latestVersion,
      current: status.currentVersion
    });
    action.textContent = t("settings.update.download");
    action.onclick = () => invoke("open_url", { url: status.releaseUrl || RELEASES_URL });
  } else if (status.status === "storeUpdate") {
    bar.classList.add("win-infobar-warning");
    icon.innerHTML = UPDATE_ICONS.warning;
    content.textContent = t("settings.update.infobar-store-update");
    action.textContent = t("settings.update.go-update");
    action.onclick = () => invoke("open_url", { url: status.releaseUrl });
  } else {
    bar.classList.add("win-infobar-error");
    icon.innerHTML = UPDATE_ICONS.error;
    content.textContent = t("settings.update.infobar-error");
    action.textContent = t("settings.update.view-details");
    action.onclick = () => showUpdateErrorFlyout(status.error, action);
  }
}

// ═══════════════════════════════════════════════════════════════
// 标题栏装配（双形态：Win11 原生 / Win10 无框自绘，判据见 settings.html 顶部注释）
// ═══════════════════════════════════════════════════════════════

/// 标题栏双形态（后端判据见 windows.rs native_titlebar_mode）：Win11 原生
/// 标题栏——系统三键/系统缩放/系统 min/max/restore 动画接管，创建时经 URL
/// 参数 ?ntb=1 同步形态，此处同步读 location.search 在首帧前整块移除自绘
/// 标题栏与缩放热区（body 的 :has 布局随元素移除自动回退；不走异步
/// command——会晚于首帧造成闪烁）；Win10 无框自绘——三键走核心窗口命令
/// （min/max/restore 为瞬时切换，动画不补——caption 位会引出 DWM 系统 band
/// 且摘不掉，判据见 windows.rs FramelessProfile）；拖拽由 header 的
/// data-tauri-drag-region 承担（Tauri 内部脚本，需 ACL allow-start-dragging）；
/// 边缘缩放由 .settings-resize-edge 热区经 startResizeDragging 发起
/// （THICKFRAME 全摘后 tauri 的样式位缩放失效，判据见 windows.rs
/// FramelessProfile），最大化态图标经 resize 事件同步。✗ 关闭必须走
/// close()——后端 CloseRequested 流程是 hide 先行 + 延迟销毁
/// （Wiki 06 §4.1 假死判据），不得改成 destroy 直拆。
function initTitleBar() {
  if (new URLSearchParams(location.search).has("ntb")) {
    document.querySelector(".settings-title-bar")?.remove();
    document.querySelectorAll(".settings-resize-edge").forEach((el) => el.remove());
    return;
  }
  const bar = document.querySelector(".settings-title-bar");
  if (!bar) return;
  const tauriWin = window.__TAURI__ && window.__TAURI__.window
    ? window.__TAURI__.window.getCurrentWindow()
    : null;
  const callWin = (method) => {
    if (tauriWin && typeof tauriWin[method] === "function") {
      tauriWin[method]().catch(() => {});
    }
  };
  document.getElementById("btn-titlebar-min")?.addEventListener("click", () => callWin("minimize"));
  document.getElementById("btn-titlebar-max")?.addEventListener("click", () => callWin("toggleMaximize"));
  document.getElementById("btn-titlebar-close")?.addEventListener("click", () => callWin("close"));
  // 无框缩放热区：THICKFRAME 全摘后边缘缩放经 startResizeDragging 发起
  // （方向为变体名直传，data-dir ∈ Rust ResizeDirection 变体名，plain
  // Deserialize；✗ 最大化态跳过，防破坏最大化形态）。右缘热区盖住滚动条
  // 最外 5px，为可缩放性的既定取舍。
  document.querySelectorAll(".settings-resize-edge").forEach((el) => {
    el.addEventListener("mousedown", (e) => {
      if (e.button !== 0 || !tauriWin) return;
      if (typeof tauriWin.startResizeDragging !== "function") return;
      e.preventDefault();
      tauriWin.isMaximized().then((maximized) => {
        if (!maximized) {
          tauriWin.startResizeDragging(el.dataset.dir).catch(() => {});
        }
      }).catch(() => {});
    });
  });
  // 最大化态还原图标同步（系统最大化，窗口矩形=工作区由后端子类钳制，
  // 判据见 windows.rs maximize_workarea_proc）
  const syncMaximized = () => {
    if (!tauriWin) return;
    tauriWin.isMaximized()
      .then((maximized) => bar.classList.toggle("is-maximized", !!maximized))
      .catch(() => {});
  };
  syncMaximized();
  onTauriEvent("tauri://resize", syncMaximized);
}

async function init() {
  // ✓ initTitleBar() 必须排在取包之前：它不依赖语言包（只用 location.search、DOM 句柄与
  //   窗口事件），而取包是一次跨进程 IPC 往返，排在前面会让自绘标题栏先画后摘
  //   （首帧判据见 initTitleBar 头注释）。
  initTitleBar();
  // ✓ 取包与替换必须排在 initNavigation 与各 init*Tab() 之前：判据见 i18n.js 的 applyI18n 头注释
  await i18nLoad();
  applyI18n();
  initNavigation();

  // 从托盘「关于」打开时定位到对应标签页
  const hash = location.hash.slice(1);
  if (hash) selectTab(hash);

  try {
    // 首份快照：本页还没有任何本地改动，**这是全仓唯一显式 `keepLocalEdits: false`**。
    // 其余调用点（含下方 config-changed 处理器与各分区脚本的「重新拉取」）一律
    // 走默认的 `true` —— 保留本页未落盘改动。
    acceptConfig(await invoke("get_config"), { keepLocalEdits: false });

    applyThemeMode(config.theme_mode || "follow_system");
    initLanTab();
    dlnaInitTab();
    initGeneralTab();
    initUpdateSettings();
    initLogSettings();
    initDeviceFilterTab();
    initAboutTab();
    initLowBatteryNotifyTab();
    initMaterialEffects();

    // 跟随系统时，实时响应系统主题切换 → 刷新 flyout 背景颜色
    new MutationObserver(() => updateFlyoutBackdrop(config?.window_material || "default"))
      .observe(document.documentElement, { attributes: true, attributeFilter: ["data-theme"] });

    loadDevicesAsync();
    loadAudioDevicesAsync();
    initAudioCardToggle();
    initMuteLockSettings();
    initFineAdjustSettings();
    initForceMuteSettings();
    initSpatialSoundSettings();
    initSimplifyNamesSettings();
    initShutdownVolumeSettings();
    initA2dpSinkSettings();
    initTaskbarTab();
    initShortcutSettings();
    initDeviceShortcutSettings();
    setupCardHoverSuppression();
  } catch (e) {
    console.error("Failed to load settings:", e);
  }

  // 预热：提前完成各面板首次布局/绘制，避免首次切换动画被渲染耗时吃掉
  document.querySelectorAll(".tab-content").forEach(p => {
    p.style.display = "block";
    void p.offsetHeight;
    p.style.display = "";
  });

  // 无条件放行导航（配置加载失败也必须可操作），并补执行就绪前的待处理切换
  settingsNavReady = true;
  if (pendingNavTab) {
    const pendingTab = pendingNavTab;
    pendingNavTab = null;
    pendingTab.click();
  }
}

// config-changed: 使用 payload 中的 config 快照，无需再调用 get_config
onTauriEvent("config-changed", async (event) => {
  // 后端传递完整 config 快照，直接使用。
  // ⚠ 这是**外部**变更（弹窗侧改名/隐藏、另一窗口保存），到达时本页可能有
  // 「刚点、还没落盘」的改动，整份替换会静默吞掉它们。`keepLocalEdits: true`
  // 是 `acceptConfig` 的**默认值**，这里仍显式写出——它是本条缺陷的原始现场，
  // 显式声明便于检索与评审。
  // 另注意：下面 `loadDevicesAsync()` / `loadAudioDevicesAsync()` 内部也会
  // `acceptConfig(await invoke("get_config"))`，**它们同样必须保留本地改动**，
  // 否则本处理器刚保住的那点改动会在紧随其后的渲染里被二次覆盖
  // （只改本函数是无效的，实测已确认）。
  if (event.payload) {
    acceptConfig(event.payload, { keepLocalEdits: true });
  } else {
    // 向后兼容：旧版后端可能传递空 payload
    acceptConfig(await invoke("get_config"), { keepLocalEdits: true });
  }
  await loadDevicesAsync();
  await loadAudioDevicesAsync();
  await renderShutdownVolumeDevices();
  // ✓ 任务栏卡片的「已添加清单」是**后端命令**的结果（`get_pinned_taskbar_list`），
  //   不随 `config` 快照自动更新 ⇒ 改名 / 钉移出后必须显式重拉，
  //   否则用户停在任务栏 tab 上会一直看到旧名字。
  if (typeof window.refreshTaskbarWidgetCardList === "function") {
    window.refreshTaskbarWidgetCardList();
  }
  // LAN 卡片的三字段不在 `config` 的写入口里（`guard_lan_fields` 回填），
  // 但服务可能在这趟广播前被别处启停 ⇒ 状态整份重读一次，口径同任务栏已添加清单。
  if (typeof window.refreshLanStatus === "function") {
    window.refreshLanStatus();
  }
  // DLNA 卡的可编辑项（端口/网卡/设备名/mpv 路径）不在 DlnaStatus 里，只在 config；
  //   外部改配置回灌后重读一次，口径同局域网卡片（见上）。
  if (typeof window.dlnaRefreshStatus === "function") {
    window.dlnaRefreshStatus();
  }
  const listEl = document.getElementById("device-shortcut-list");
  if (listEl) initDeviceShortcutSettings();
  await renderLowBatteryContent();
  // 材质切换进行中时跳过 initMaterialEffects，避免 data-material 被提前设置
  if (!window.__materialChangeInProgress) {
    initMaterialEffects();
  }
});

// 语言切换：整页重载。
// ✗ 不逐个重跑装配器——init() 里 20 个 init* 调用点漏一个就残留旧语言，重载天然覆盖全部；
//   后端广播本事件前已置好当前语言，重载后取包拿到的就是新文案。
// ⚠ 已知代价（接受，不修）：重载会丢掉「还在防抖窗口里、尚未落盘」的输入框改动——
//   两处定时器都是模块内闭包：`settings-devices.js` 过滤正则 500ms、`settings-audio.js`
//   关机音量数值框 300ms。触发条件是「停止键入后 300~500ms 内点完下拉框两次」，跨模块
//   flush 要新建一层定时器注册表，代价高于它防的那一次丢键。
//   ✗ 不得改成「键入即 saveConfig」消除窗口：那是把每一次按键变成一整份配置落盘。
onTauriEvent("locale-changed", () => {
  location.reload();
});

// 托盘「关于」指向设置页关于标签（窗口已存在时）
onTauriEvent("settings-tab", (e) => {
  selectTab(e.payload);
});

// 折叠卡 hover 抑制（事件委托，兼容动态添加的分组卡片）
function setupCardHoverSuppression() {
  document.addEventListener("mouseover", (e) => {
    const card = e.target.closest?.(".card.expandable");
    if (!card) return;
    const items = card.querySelector(".card-items");
    if (!items) return;
    card.classList.toggle("no-hover", items.contains(e.target));
  });
}

// ═══════════════════════════════════════════════════════════════
// 窗口材质辅助函数
// ═══════════════════════════════════════════════════════════════

/// 更新 flyout 背景模糊效果（Acrylic backdrop-filter）
function updateFlyoutBackdrop(material) {
  const root = document.documentElement;
  if (material === "recommended" || material === "acrylic") {
    root.style.setProperty("--flyout-backdrop", "blur(30px) saturate(125%)");
    const isDark = root.getAttribute("data-theme") === "dark";
    root.style.setProperty("--flyout-bg", isDark ? "rgba(44, 44, 44, 0.85)" : "rgba(252, 252, 252, 0.85)");
  } else {
    root.style.removeProperty("--flyout-backdrop");
    root.style.removeProperty("--flyout-bg");
  }
}

/// 初始化时应用当前材质的 CSS 效果
function initMaterialEffects() {
  const material = config?.window_material || "default";
  updateFlyoutBackdrop(material);
  applyMaterialMode(material);
}

init();
