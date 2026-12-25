/* popup.js — 主窗口·入口：导航指示条/tab 切换动画/按钮与 focus 刷新/托盘联动与语言切换重刷
 * 加载序 8/8（i18n → lan-transport → common → popup-lan → popup-music → popup-audio → popup-devices → 本文件）
 * 提供：（入口，无跨文件函数；switchToTab 为内部，由 switch-tab 事件/#volume 哈希驱动）；focus 处理器写入 popup-devices.js 的域缓存变量（同页全局作用域）
 * 依赖：common.js(initTheme/getInvoke/onTauriEvent) / popup-audio.js(loadAudioDevices/loadAudioSessions) /
 *       popup-devices.js(loadDevices/renderDevices)
 */
document.getElementById("btn-refresh").addEventListener("click", async () => {
  const activeTab = document.querySelector(".win-nav-item.active");
  if (!activeTab) return;
  const tabName = activeTab.dataset.tab;
  // 立即反馈：设备页强制现查耗时可达数秒，先提示避免误以为点击未生效
  if (tabName === "devices") {
    showToast(t("popup.refresh.busy"));
    try {
      // true = 强制现查 2.4G 设备连接状态与电量（绕过缓存）
      await loadDevices(true);
      showToast(t("popup.refresh.done"));
    } catch (e) {
      console.error("Refresh failed:", e);
      showToast(t("popup.refresh.failed"), null, true);
    }
  } else if (tabName === "volume") {
    showToast(t("popup.refresh.busy"));
    try {
      await loadAudioDevices();
      if (selectedDeviceId) {
        await loadAudioSessions(selectedDeviceId);
      }
      showToast(t("popup.refresh.done"));
    } catch (e) {
      console.error("Refresh failed:", e);
      showToast(t("popup.refresh.failed"), null, true);
    }
  }
});

document.getElementById("btn-settings").addEventListener("click", async () => {
  // ✓ 判据：设置窗口是主机专属入口，局域网侧提示并早退，
  // ✗ 不得让主机静默弹一个没人看的窗口。
  // 依据：`open_settings` 不在远程命令白名单里，远端发出去只会拿到一条拒绝。
  if (window.isLanRuntime()) { window.showLanHostOnlyToast(); return; }
  const invoke = getInvoke();
  if (invoke) {
    try { await invoke("open_settings"); } catch (e) { console.error(e); }
  }
});

let lastFocusRefresh = 0;

window.addEventListener("focus", async () => {
  const now = Date.now();
  if (now - lastFocusRefresh < 2000) return;
  const invoke = getInvoke();
  if (!invoke) return;
  try {
    const volumeTab = document.getElementById("tab-volume");
    const deviceTab = document.getElementById("tab-devices");
    // ✗ 判定不读内联样式：CSP 收紧后内联 style 属性被拦，`style.display` 恒为空串，
    //   会让这里恒取 volumeTab —— 每次 focus 都读写错误元素的 scrollTop，
    //   并无条件多跑一遍 loadAudioDevices()/loadAudioSessions()。
    // ✗ 也不读内容面板的 `active` 类：它只由 `applyTabContentDisplay` 同步，而该函数
    //   只有 reduced-motion 与「抑制动画」两条路径会被调用，默认动画分支从不碰它
    //   ⇒ 用户手点切到音量后，这个判定恒为 false。
    // ✓ 读权威状态 `tabOrder[currentTabIndex]`：导航点击处理器同步更新下标，
    //   `switchToTab` 经 `.click()` 汇入同一路径 ⇒ 手点 / `#volume` 哈希 / `switch-tab` 都覆盖。
    const isVolume = tabOrder[currentTabIndex] === "volume";
    const scrollTop = (isVolume ? volumeTab : deviceTab).scrollTop;

    // 复用 loadDevices 替代手工 config 赋值 + renderDevices
    await loadDevices();

    if (isVolume) {
      await loadAudioDevices();
      if (selectedDeviceId) {
        await loadAudioSessions(selectedDeviceId);
      }
    }
    (isVolume ? volumeTab : deviceTab).scrollTop = scrollTop;
    lastFocusRefresh = Date.now();
  } catch (e) {
    console.error("Failed to refresh on focus:", e);
  }
});

// ⚠ 这里**有意保留一个「捕获载体」**：它决定首屏走「快照水合」还是
// 「DOMContentLoaded 兜底」（浏览器/dev 打开时 Tauri 运行时不存在）。
// 但载体不直接读 `window.__TAURI__`，而是问抽象层「invoke 能力是否就绪」——
// 与本分支真正需要的能力一致（`i18nLoad()` / `initTheme()` / `loadDevices()` 都只需 invoke），
// 半初始化（`__TAURI__` 在、`.core` 不在）时也能正确落到兜底分支；
// ✓ 非 common.js 的脚本一律不得裸读 `window.__TAURI__`（口径唯一实现点在 common.js）。
if (getInvoke()) {
  i18nLoad().finally(() => {
    initTheme();
    applyI18n();
    // 首屏水合：有快照则秒显旧数据并提示「正在刷新」，完成后换「已刷新」
    loadDevices(false, { notify: true });
  });
} else {
  window.addEventListener("DOMContentLoaded", () => {
    setTimeout(loadDevices, 100);
  });
}

// WinUI NavigationView 顶栏指示条
const INDICATOR_SIZE = 16;
const EASE_OUT = "cubic-bezier(0.1, 0.9, 0.2, 1)";
let prevNavItem = null;

function getIndicatorLayoutPosition(element) {
  let left = 0;
  let top = 0;
  let offsetNode = element;
  while (offsetNode) {
    left += offsetNode.offsetLeft || 0;
    top += offsetNode.offsetTop || 0;
    offsetNode = offsetNode.offsetParent;
  }
  let parent = element ? element.parentElement : null;
  while (parent) {
    left -= parent.scrollLeft || 0;
    top -= parent.scrollTop || 0;
    parent = parent.parentElement;
  }
  return { left, top };
}

function getIndicatorItemRect(element, track) {
  const trackPos = getIndicatorLayoutPosition(track);
  const itemPos = getIndicatorLayoutPosition(element);
  const left = itemPos.left - trackPos.left;
  return { left, right: left + element.offsetWidth };
}

function setIndicatorVisibility(track, targetRect, sourceRect) {
  const width = track.offsetWidth || 1;
  const clamp = (rect) => {
    if (!rect) return null;
    const start = Math.max(0, Math.min(width, rect.left));
    const end = Math.max(start, Math.min(width, rect.right));
    return end > start ? { start, end } : null;
  };
  const target = clamp(targetRect);
  const source = clamp(sourceRect);
  if (!target) {
    track.style.clipPath = "inset(0 100% 0 0)";
    return;
  }
  const start = source ? Math.min(target.start, source.start) : target.start;
  const end = source ? Math.max(target.end, source.end) : target.end;
  track.style.clipPath = `inset(0px ${Math.max(0, width - end)}px 0px ${start}px)`;
}

function readIndicatorX(indicator, fallback) {
  const transform = getComputedStyle(indicator).transform;
  if (transform && transform !== "none") {
    const match = transform.match(/matrix\((.+)\)/);
    if (match) {
      const parts = match[1].split(",").map(s => parseFloat(s));
      if (parts.length >= 5 && !isNaN(parts[4])) return parts[4];
    }
  }
  return fallback;
}

function updateTopNavIndicator(animate) {
  const track = document.getElementById("nav-indicator-track");
  const indicator = document.getElementById("nav-indicator");
  const active = document.querySelector(".win-nav-item.active");
  if (!track || !indicator || !active) return;
  const rect = getIndicatorItemRect(active, track);
  const newX = rect.left + (rect.right - rect.left) / 2 - (INDICATOR_SIZE / 2);

  if (!animate) {
    indicator.getAnimations().forEach(a => a.cancel());
    indicator.style.transition = "none";
    indicator.style.transform = `translateX(${newX}px)`;
    indicator.style.width = INDICATOR_SIZE + "px";
    setIndicatorVisibility(track, rect, null);
    prevNavItem = active;
    return;
  }

  const oldX = readIndicatorX(indicator, newX);
  const dist = Math.abs(newX - oldX);
  if (dist < 1) {
    indicator.style.transform = `translateX(${newX}px)`;
    indicator.style.width = INDICATOR_SIZE + "px";
    prevNavItem = active;
    return;
  }

  const sourceRect = prevNavItem ? getIndicatorItemRect(prevNavItem, track) : null;
  setIndicatorVisibility(track, rect, sourceRect);
  const edge = Math.min(oldX, newX);
  const keyframes = [
    { transform: `translateX(${oldX}px)`, width: INDICATOR_SIZE + "px", offset: 0, easing: "cubic-bezier(0.9, 0.1, 1, 0.2)" },
    { transform: `translateX(${edge}px)`, width: (dist + INDICATOR_SIZE) + "px", offset: 0.333, easing: EASE_OUT },
    { transform: `translateX(${newX}px)`, width: INDICATOR_SIZE + "px", offset: 1 }
  ];
  indicator.getAnimations().forEach(a => a.cancel());
  const anim = indicator.animate(keyframes, { duration: 600, fill: "forwards" });
  anim.onfinish = () => {
    indicator.style.transform = `translateX(${newX}px)`;
    indicator.style.width = INDICATOR_SIZE + "px";
    setIndicatorVisibility(track, rect, null);
  };
  prevNavItem = active;
}

// ── 标签页切换（WinUI 滑动过渡风格） ─────────────────────────
const tabOrder = ["devices", "volume"];
let currentTabIndex = 0;
let suppressNextSwitchAnimation = false;
// 切换代际：连续快速切换时使上一次的收尾定时器失效，防止旧定时器隐藏正在进入的标签
let tabAnimToken = 0;

function applyTabContentDisplay(tabName) {
  const isVolume = tabName === "volume";
  const deviceTab = document.getElementById("tab-devices");
  const volumeTab = document.getElementById("tab-volume");
  deviceTab.style.display = isVolume ? "none" : "block";
  volumeTab.style.display = isVolume ? "block" : "none";
  // `active` 是标签可见性的语义状态源（样式表据它给出初始 display），
  // 必须与内联 display 同步维护，否则读类的判据会读到过期状态。
  deviceTab.classList.toggle("active", !isVolume);
  volumeTab.classList.toggle("active", isVolume);
}

function animateTabSwitch(oldIndex, newIndex) {
  const token = ++tabAnimToken;
  const oldTab = tabOrder[oldIndex];
  const newTab = tabOrder[newIndex];
  const oldContent = document.getElementById("tab-" + oldTab);
  const newContent = document.getElementById("tab-" + newTab);
  const forward = newIndex > oldIndex;
  const leaveClass = forward ? "slide-leave-left" : "slide-leave-right";
  const enterClass = forward ? "slide-enter-right" : "slide-enter-left";
  const reduced = window.matchMedia("(prefers-reduced-motion: reduce)").matches;

  document.querySelectorAll(".tab-content").forEach(c => {
    c.classList.remove("slide-leave-left", "slide-enter-right", "slide-leave-right", "slide-enter-left");
    c.style.zIndex = "";
  });

  if (reduced) {
    applyTabContentDisplay(newTab);
    return;
  }

  oldContent.style.display = "block";
  newContent.style.display = "block";
  newContent.style.zIndex = "2";
  oldContent.classList.add(leaveClass);
  newContent.classList.add(enterClass);

  setTimeout(() => {
    if (token !== tabAnimToken) return;
    oldContent.style.display = "none";
    oldContent.classList.remove(leaveClass);
    oldContent.style.zIndex = "";
    newContent.style.zIndex = "";
  }, 150);

  setTimeout(() => {
    if (token !== tabAnimToken) return;
    newContent.classList.remove(enterClass);
  }, 450);
}

document.querySelectorAll(".win-nav-item").forEach(tab => {
  tab.addEventListener("click", async () => {
    const newIndex = tabOrder.indexOf(tab.dataset.tab);
    // 抑制标志一次性消费：托盘重开时若目标==当前 tab 会提前早退，
    // 标志必须在此之前复位，否则残留并吞掉下一次手动切换的动画
    const suppressed = suppressNextSwitchAnimation;
    suppressNextSwitchAnimation = false;
    if (newIndex === currentTabIndex) return;
    const oldIndex = currentTabIndex;
    // 同步更新，避免 await 加载期间再次点击时以旧值重复触发切换
    currentTabIndex = newIndex;
    document.querySelectorAll(".win-nav-item").forEach(item => {
      item.classList.remove("active");
      item.setAttribute("aria-selected", "false");
    });
    tab.classList.add("active");
    tab.setAttribute("aria-selected", "true");
    const tabName = tab.dataset.tab;
    if (suppressed) {
      applyTabContentDisplay(tabName);
    } else {
      animateTabSwitch(oldIndex, newIndex);
    }
    updateTopNavIndicator(true);
    if (tabName === "volume") {
      await loadAudioDevices();
      if (selectedDeviceId) {
        await loadAudioSessions(selectedDeviceId);
      }
    }
  });
});

function switchToTab(tabName) {
  const target = document.querySelector(`.win-nav-item[data-tab="${tabName}"]`);
  if (!target) return;
  suppressNextSwitchAnimation = true;
  target.click();
}

window.addEventListener("DOMContentLoaded", () => {
  setTimeout(() => updateTopNavIndicator(false), 100);
});
setTimeout(() => updateTopNavIndicator(false), 200);

if (location.hash === "#volume") {
  switchToTab("volume");
}

onTauriEvent("switch-tab", (e) => {
  switchToTab(e.payload);
});

// 语言切换：强制重取语言包 + 重落静态标记 + 重算导航指示点 + 重渲染设备卡片与音量面板。
// ✓ 缺一不可——`i18nLoad(true)` 的 `force` 是绕开「已加载就不取」的短路，
//   不重取则 `applyI18n()` 仍用旧包；设备卡片由渲染期 `t()` 取名，不重渲染则残留旧语言。
// ✓ 音量面板文案同为渲染期 `t()` 产出，且 `switchToTab` 在目标==当前 tab 时早退，
//   故停在音量 tab 时必须在此显式重取，否则残留旧语言。
// ✓ `notify: false`：这条链路是文案刷新，不是用户点「刷新」，不该报「已刷新」。
onTauriEvent("locale-changed", async () => {
  await i18nLoad(true);
  applyI18n();
  // ✓ 文案落完必须重算顶部导航指示点：落点由 active 标签的文本宽度推导，
  //   语言切换只改文本、不走 tab 点击处理器，不重算则按旧语言词宽偏位。
  //   animate 传 false 取「取消动画立即落位」分支（见 updateTopNavIndicator），
  //   语言切换是文案刷新不是用户切页，不该播位移动画。
  updateTopNavIndicator(false);
  // ✗ 失败不得留成未处理的 Promise rejection：本路径失败后界面只停在旧文案，
  //   不产生「状态与用户操作不一致」，故 catch 后仅记日志即可
  try {
    await loadDevices(false, { notify: false });
    if (tabOrder[currentTabIndex] === "volume") {
      await loadAudioDevices();
      if (selectedDeviceId) {
        await loadAudioSessions(selectedDeviceId);
      }
    }
  } catch (e) {
    console.error("locale-changed refresh failed:", e);
  }
});
