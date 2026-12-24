/* popup-audio.js — 主窗口·音量控制 tab：设备/会话音量滑块渲染与调节/mute 切换/
 *            滚轮微调与 tooltip/强制静音记账/volume-changed 监听
 * 加载序 6/8 · 提供：loadAudioDevices()/loadAudioSessions()（render* 为内部函数）
 * 依赖：common.js(getInvoke/onTauriEvent/describeShortcutError/attachSessionTooltip/showToast/errDetail/createSubmenuShell/
 *       formatDeviceName/registerContextMenu/clampMenuPosition/hideAllContextMenus/
 *       showDeviceInfoDialog/createDialog/closeDialog/bindShortcutRecorder/attachTooltip)
 *       / i18n.js（t/tf）/ popup-devices.js(showListPlaceholder，仅运行时调用：本文件加载序在前，
 *       ✗ 顶层不得调用） */
let audioDevices = [];
let audioSessions = [];
let selectedDeviceId = null;
let hiddenAudioDevices = [];
let audioDeviceNames = {};
// 「修改信息」的覆盖表（键为后端下发的身份键）：仅用于对话框预填；
// 本页卡片不画连接标签
let audioDeviceTypes = {};
let audioConnKinds = {};
let deviceShortcuts = {};
let muteLockEnabled = false;
let fineAdjustEnabled = false;
let simplifyDeviceNames = true;
let forceMuteDevices = [];
let spatialSoundEnabled = false;
const forceMuteHold = {};
const forceMutePrevVolume = {};
const buttonMutedDevices = new Set();
let activeAudioMenu = null;

// 设备显示名：有重命名使用重命名，否则简化括号内名称（数据源为本页运行态）
// ✓ 收「名字」或「设备对象」都行：对象自带后端算好的 `core_name`；
// 只有字符串时回本页设备列表里按名字找一次（会话路由的 `outputDevice` 等
// 手里只有名字）。**前端不再自己推短名** —— `simplifyDeviceName` 不剥蓝牙
// 后缀，与后端 `core_name` 不是一回事。
function deviceDisplayName(nameOrDev) {
  const isStr = typeof nameOrDev === "string";
  const name = isStr ? nameOrDev : nameOrDev.name;
  let core = isStr ? undefined : nameOrDev.core_name;
  if (!core) {
    const hit = audioDevices.find((d) => d.name === name);
    core = hit && hit.core_name;
  }
  return window.formatDeviceName(name, audioDeviceNames, simplifyDeviceNames, core);
}

// config -> 本页运行态字段（config-changed 监听与初次加载共用）
function applyAudioRuntimeConfig(cfg) {
  muteLockEnabled = !!cfg.mute_lock;
  fineAdjustEnabled = !!cfg.volume_fine_adjust;
  spatialSoundEnabled = !!cfg.enable_spatial_sound;
  simplifyDeviceNames = cfg.simplify_device_names !== false;
  forceMuteDevices = cfg.force_mute_devices || [];
  audioDeviceTypes = cfg.device_types || {};
  audioConnKinds = cfg.conn_kinds || {};
}
registerContextMenu({ get menu() { return activeAudioMenu; }, set menu(v) { activeAudioMenu = v; } });

// ── 音量滑块工具（本页专属，自 common.js 迁入） ──────────────

// 节流 + 在途串行：首次立即执行，窗口内的后续调用合并成窗口末的一次补发。
// ✓ 判据：窗口内攒下的**最新**参数是唯一的待发末值，上一笔落地后补发 ⇒ 旧值不得在新值之后落地。
// ✗ 同一目标在上一笔没落地前不得发出下一笔——拖动腿、解静音补发腿与静音切换的离散腿（走 `.now`）
//   全部经本包装发出，任何绕开的直调都让这条判据当场失守。
// 依据：滑块每帧派发一次 input，而一次音量写入是一次网络往返（局域网侧走 HTTP，
//   耗时可远超 100/150ms 的窗口）；两支并发请求到达后端的先后序无人保证，
//   慢的那支若是旧值就会把新值盖回去——滑条停稳、系统音量却停在半路。
// ✓ 判据：`.now(...args)` 是离散动作的具名入口——入口即丢弃已攒的待发末值（连同它排下的定时器），
//   等在途那笔 settle 后占住同一闸门发出本笔，返回「本笔落地」的 Promise（成败都算落地）。
// 依据：离散动作按定义就是更新的用户意图，待发末值属于更早的拖动帧；本笔落不完，
//   紧随其后的读回就会把写前音量当现值画回去。等待期间不补发拖动值也是同一条判据——
//   否则连续拖动能把本笔无限延后。
// ⚠ 返回非 thenable 的 fn 走不到在途分支 ⇒ 与纯定时器节流逐帧等价，同步调用点行为零变化；
//   `.now` 在这种 fn 上同样同步落地、返回已完成的 Promise。
// 位置：本函数是本文件节流与在途序的唯一实现点，✗ 音量侧不再另立第二张在途登记表。
function throttle(fn, delay) {
  let lastCall = 0;
  let timer = null;
  let inFlight = false;
  let pending = null;
  let gate = null;
  // ⚠ 离散腿（`.now`）的排队计数：非零期间 onSettled 不补发待发末值——否则连续拖动会让
  //   每一次 settle 都立刻排上下一个音量写入，离散腿永远轮不到发。
  let nowWaiting = 0;

  const onSettled = () => {
    inFlight = false;
    if (nowWaiting || !pending || timer) return;
    const wait = delay - (Date.now() - lastCall);
    if (wait > 0) {
      timer = setTimeout(flush, wait);
    } else {
      flush();
    }
  };

  const invoke = (args) => {
    lastCall = Date.now();
    const ret = fn.apply(null, args);
    if (ret && typeof ret.then === "function") {
      inFlight = true;
      // ✓ 判据：成功与失败都要放行闸门，并把「已落地」交给 `.now` 的等待腿。
      // 依据：只挂 then 会让一次失败的请求把闸门永久悬住 ⇒ 之后再也发不出音量写入。
      gate = new Promise((resolve) => {
        ret.then(
          () => { onSettled(); resolve(); },
          () => { onSettled(); resolve(); }
        );
      });
      return gate;
    }
    onSettled();
    return null;
  };

  function flush() {
    timer = null;
    // 在途未落地：补发交给 onSettled，✗ 不得在这里另排一支定时器绕过串行。
    if (inFlight || !pending) return;
    const args = pending;
    pending = null;
    invoke(args);
  }

  const wrapper = function (...args) {
    if (Date.now() - lastCall >= delay && !inFlight && !timer && !pending) {
      invoke(args);
      return;
    }
    pending = args;
    // 补发点仍锚在「上一笔发出 + delay」，✗ 不得改成从本次调用起算（会把窗口拉长）。
    if (!timer) timer = setTimeout(flush, Math.max(0, delay - (Date.now() - lastCall)));
  };

  wrapper.now = (...args) => {
    // ✓ 判据：丢弃待发末值只在入口做一次，并连它排下的定时器一起撤。
    // 依据：写在重试腿里会把等待期间新到的拖动帧（比本笔更新的值）一并吞掉；定时器留着
    //   则本笔在途时白触发一次 flush。
    pending = null;
    if (timer) {
      clearTimeout(timer);
      timer = null;
    }
    nowWaiting += 1;
    const issue = () => {
      // onSettled 在 resolve 之前同步跑，这里读到的已是「下一笔在途」的状态。
      if (inFlight) return gate.then(issue);
      nowWaiting -= 1;
      return invoke(args) || Promise.resolve();
    };
    return issue();
  };
  return wrapper;
}

// 按当前值渲染滑轨填充渐变
function updateSliderGradient(slider) {
  const value = slider.value;
  const percentage = ((value - slider.min) / (slider.max - slider.min)) * 100;
  slider.style.setProperty("--track-color", `linear-gradient(to right, #0078d7 0%, #0078d7 ${percentage}%, var(--slider-track, #e0e0e0) ${percentage}%, var(--slider-track, #e0e0e0) 100%)`);
}

// 拖动态的文档级兜底：手指/鼠标在滑块外面抬起时，节点自身收不到结束事件。
// ✓ 判据：兜底腿与节点腿同用 pointer 事件。
// ✗ 不得只留 `mouseup`。
// 依据：触摸抬手派发的是 `pointerup`，`mouseup` 只是兼容事件——浏览器把触摸手势判给
//   滚动时根本不补发它；漏一条就会让 `_isDragging` 永久停在 true（回写守卫从此长开）。
//   `pointercancel` 是同一缺口的另一条腿：手势被系统接管时既无 pointerup 也无 mouseup。
function clearAllSliderDrag() {
  document.querySelectorAll('input[type="range"]').forEach(s => { s._isDragging = false; });
}
document.addEventListener("pointerup", clearAllSliderDrag);
document.addEventListener("pointercancel", clearAllSliderDrag);

function updateSessionCard(session) {
  const cards = document.querySelectorAll(".card.session");
  for (const card of cards) {
    if (card.dataset.sessionId === session.id) {
      updateSliderValue(card.querySelector(".volume-slider"), session.volume);
      updateMuteButton(card.querySelector(".mute-btn"), session.is_muted, session.volume, session.permanentMute);
      break;
    }
  }
}

// 事件订阅统一经 common.js 的 onTauriEvent()：它就绪检查在内、未就绪静默跳过，
// 不再各自用 `if (window.__TAURI__ && window.__TAURI__.event)` 包一层裸访问。
onTauriEvent("volume-changed", (event) => {
  const changes = event.payload;
  if (Array.isArray(changes)) {
    for (const change of changes) {
      const device = audioDevices.find(d => d.id === change.device_id);
      if (device) {
        const isFM = forceMuteDevices.includes(device.name);
        const hold = isFM ? forceMuteHold[device.name] : null;
        if (hold) {
          device.is_muted = hold.muted;
          device.volume = hold.volume;
        } else if (isFM && change.is_muted) {
          device.is_muted = true;
        } else {
          device.volume = change.volume;
          device.is_muted = change.is_muted;
        }
        if (!device.is_muted) {
          device.permanentMute = false;
          buttonMutedDevices.delete(device.id);
        }
        applyAudioDeviceChange(device);
      }
      if (change.session_id) {
        const session = audioSessions.find(s => s.id === change.session_id);
        if (session) {
          session.volume = change.volume;
          session.is_muted = change.is_muted;
          updateSessionCard(session);
        }
      }
    }
  }
});

onTauriEvent("audio-devices-changed", () => {
  loadAudioDevices();
});

onTauriEvent("config-changed", async (event) => {
  try {
    // 后端传递完整 config 快照，直接使用
    let cfg;
    if (event.payload) {
      cfg = event.payload;
    } else {
      // 向后兼容：旧版后端可能传递空 payload
      const fn = getInvoke();
      // L1：getInvoke() 未就绪时返回 null。既无 payload 又取不到 invoke，
      // 就拿不到 config；直接跳过本次刷新，别让 undefined 进 applyAudioRuntimeConfig。
      if (!fn) return;
      cfg = await fn("get_config");
    }
    applyAudioRuntimeConfig(cfg);
    for (const d of audioDevices) {
      d.permanentMute = muteLockEnabled && buttonMutedDevices.has(d.id);
    }
    for (const s of audioSessions) {
      s.permanentMute = muteLockEnabled && !!(s.is_muted && s.volume > 0);
    }
    document.querySelectorAll(".volume-slider").forEach(s => {
      s.step = fineAdjustEnabled ? "0.1" : "1";
    });
    renderAudioDevices();
    renderAudioSessions();
  } catch (e) {
    console.error("Failed to reload mute lock config:", e);
  }
});

function applyAudioDeviceChange(device) {
  const cards = document.querySelectorAll(".card.audio-device");
  let targetCard = null;
  for (const card of cards) {
    if (card.dataset.deviceId === device.id) {
      targetCard = card;
      break;
    }
  }
  if (!targetCard) return;

  updateSliderValue(targetCard.querySelector(".volume-slider"), device.volume);
  updateMuteButton(targetCard.querySelector(".mute-btn"), device.is_muted, device.volume, device.permanentMute);
}

function updateSliderValue(slider, volume) {
  // ✓ 判据：拖动中的滑块不得回写 value。
  // 依据：拖动途中 `volume-changed` 与整卡刷新腿都会到达，回写会把拇指底下的当前值盖成
  //   上一次往返的旧值。`activeElement` 那道守卫在触摸下不可靠（range 是否聚焦随浏览器而定），
  //   所以必须叠加 `_isDragging`。
  // 位置：全部回写腿（volume-changed 应用 / 设备卡 reconcile / 卡内 change 回灌 / 会话卡 /
  //   会话 reconcile）共用本函数这一个写点，判据只落一次，✗ 调用点不再各判一遍。
  // ⚠ 建卡初值由 createAudioDeviceCard / createAudioSessionCard 直写 slider.value、不经这里——
  //   新建节点无脏态，不判拖动。
  if (slider && !slider._isDragging && document.activeElement !== slider) {
    slider.value = fineAdjustEnabled ? Math.round(volume * 1000) / 10 : Math.round(volume * 100);
    updateSliderGradient(slider);
  }
}

// 静音态提示：✗ 只作显示文本，不得当比较键（`updateMuteButton` 的幂等比较两侧
// 都取自本函数 ⇒ 切语言后旧文本必然不等、会被新语言的词覆盖）
function muteStateText(isMuted, volume) {
  return (isMuted || !(volume > 0)) ? t("popup.volume.muted") : t("popup.volume.unmuted");
}

function updateMuteButton(muteBtn, isMuted, volume, permanent) {
  if (muteBtn) {
    muteBtn.classList.toggle("muted", !!(isMuted && permanent));
    const html = isMuted ? getMuteIcon() : getVolumeIcon(volume);
    const iconEl = muteBtn.querySelector(".mute-icon");
    if (iconEl && iconEl.innerHTML !== html) iconEl.innerHTML = html;
    const tip = muteBtn.querySelector(".tooltip-content");
    const tipText = muteStateText(isMuted, volume);
    if (tip && tip.textContent !== tipText) tip.textContent = tipText;
  }
}

function createSliderTooltip(slider) {
  const tooltip = document.createElement("div");
  tooltip.className = "slider-tooltip";
  tooltip.textContent = slider.value;
  tooltip.style.display = "none";
  slider.parentElement.style.position = "relative";
  slider.parentElement.appendChild(tooltip);

  function positionTooltip() {
    const min = parseFloat(slider.min);
    const max = parseFloat(slider.max);
    const val = parseFloat(slider.value);
    const pct = (val - min) / (max - min);
    const trackWidth = slider.offsetWidth;
    const thumbWidth = 18;
    const center = thumbWidth / 2 + pct * (trackWidth - thumbWidth);
    tooltip.textContent = slider.value;
    tooltip.style.left = `${center}px`;
  }

  function showTooltip() {
    tooltip.style.display = "";
    positionTooltip();
  }

  function hideTooltip() {
    tooltip.style.display = "none";
  }

  function isOverThumb(e) {
    const rect = slider.getBoundingClientRect();
    const mouseX = e.clientX - rect.left;
    const trackWidth = rect.width;
    const min = parseFloat(slider.min);
    const max = parseFloat(slider.max);
    const val = parseFloat(slider.value);
    const pct = (val - min) / (max - min);
    const thumbWidth = 18;
    const thumbCenter = thumbWidth / 2 + pct * (trackWidth - thumbWidth);
    return Math.abs(mouseX - thumbCenter) <= thumbWidth / 2 + 4;
  }

  slider.addEventListener("mousemove", (e) => {
    if (slider._isDragging || isOverThumb(e)) {
      showTooltip();
    } else {
      hideTooltip();
    }
  });

  slider.addEventListener("mouseenter", () => {
    if (slider._isDragging) showTooltip();
  });

  slider.addEventListener("mouseleave", () => {
    if (!slider._isDragging) hideTooltip();
  });

  // ✓ 判据：拖动态由 pointer 事件驱动（`pointerdown` 起、`pointerup`/`pointercancel`/
  //   `lostpointercapture` 落），✗ 不得只绑 mouse 腿。
  // 依据：触摸拖动中途不保证有 mouse 兼容事件，`_isDragging` 会停在 true，
  //   于是 `updateSliderValue` 的回写守卫长开、界面再也跟不上后端。
  const endDrag = (e) => {
    slider._isDragging = false;
    // ⚠ 触摸没有真正的悬停：抬起后 `:hover` 常仍为真（粘滞悬停），沿用鼠标那条判定会把
    //   tooltip 永久留在屏幕上。非 mouse 的 pointerType 一律按「已离开」处理。
    if (e && e.pointerType && e.pointerType !== "mouse") {
      hideTooltip();
    } else if (slider.matches(":hover")) {
      showTooltip();
    } else {
      hideTooltip();
    }
  };

  slider.addEventListener("pointerdown", (e) => {
    slider._isDragging = true;
    // 捕获后 pointerup/pointercancel 恒派发到本节点：拇指滑出滑条宽度也不会丢结束事件。
    // ⚠ 捕获失败（指针已失效）不影响拖动本身，输入值仍由 input 事件驱动 ⇒ 忽略返回值。
    if (slider.setPointerCapture) {
      try { slider.setPointerCapture(e.pointerId); } catch (_) {}
    }
    showTooltip();
  });

  slider.addEventListener("pointerup", endDrag);

  // 手势被系统接管（滚动/长按菜单）：没有末值可发，直接收摊。
  slider.addEventListener("pointercancel", () => {
    slider._isDragging = false;
    hideTooltip();
  });

  // ✓ 判据：`lostpointercapture` 也必须复位拖动态。
  // 依据：捕获可能因元素被移除或指针异常消失而释放，此时不会有 `pointerup`；
  //   漏一条 = 复用的卡片带着脏 `_isDragging` 进入下一轮。
  slider.addEventListener("lostpointercapture", () => { slider._isDragging = false; });

  slider.addEventListener("blur", () => {
    slider._isDragging = false;
    if (!slider.matches(":hover")) hideTooltip();
  });

  slider.addEventListener("input", showTooltip);

  // ✓ 判据：滚轮腿自己写值，并成对派发 `input` + `change` 两枚事件。
  // 依据：Chromium / Edge 实测原生滚轮对 `input[type=range]` 既不改值也不派发任何事件，
  //   值与两枚事件全由本腿产出；漏掉 `change` 就没有收尾腿——回滚写进模型的真值无人读回
  //   （两枚守卫见 `updateSliderValue`，收尾口径见 `rollbackDeviceVolume`）。
  slider.addEventListener("wheel", (e) => {
    e.preventDefault();
    const min = parseFloat(slider.min);
    const max = parseFloat(slider.max);
    let val = parseFloat(slider.value);
    if (fineAdjustEnabled) {
      val = Math.round((val + (e.deltaY < 0 ? 0.1 : -0.1)) * 10) / 10;
    } else {
      val = e.deltaY < 0 ? Math.floor(val) + 1 : Math.ceil(val) - 1;
    }
    val = Math.min(Math.max(val, min), max);
    slider.value = val;
    slider.dispatchEvent(new Event("input"));
    slider.dispatchEvent(new Event("change"));
  }, { passive: false });
}

let audioMenuToken = 0;

async function showAudioContextMenu(x, y, device) {
  hideAllContextMenus();
  const invoke = getInvoke();
  if (!invoke) return;
  const token = ++audioMenuToken;

  const menu = document.createElement("div");
  menu.className = "context-menu";

  const renameItem = document.createElement("div");
  renameItem.className = "context-menu-item";
  renameItem.textContent = t("dialog.device.edit-info");
  renameItem.addEventListener("click", () => {
    hideAllContextMenus();
    showDeviceInfoDialog({
      deviceName: device.name,
      // ✓ 预填与「恢复默认」按钮的可见性都走两级查找：别名可能只落在短名键上
      //    （从设备页改名的情形），否则输入框会预填成端点名、且「恢复默认」不出现。
      displayName: window.lookupDeviceAlias(audioDeviceNames, device.name, device.core_name)
        || device.name,
      nameSource: window.lookupDeviceAlias(audioDeviceNames, device.name, device.core_name),
      deviceKey: device.device_key,
      deviceType: audioDeviceTypes[device.device_key],
      connKind: audioConnKinds[device.device_key],
      onUpdate: (config) => {
        applyAudioRuntimeConfig(config);
        audioDeviceNames = config.device_names || {};
      },
      onRender: renderAudioDevices,
    });
  });
  menu.appendChild(renameItem);

  const hideItem = document.createElement("div");
  hideItem.className = "context-menu-item";
  hideItem.textContent = t("popup.device.hide");
  hideItem.addEventListener("click", async () => {
    await invoke("toggle_audio_device_hidden", { name: device.name });
    const config = await invoke("get_config");
    hiddenAudioDevices = config.hidden_audio_devices || [];
    renderAudioDevices();
    hideAllContextMenus();
  });
  menu.appendChild(hideItem);

  // ✓ 判据：快捷键项在局域网运行时**整项不构造**。
  // ✗ 不是「构造出来再提示」。
  // 依据：录制依赖主机的全局热键钩子与 `shortcut-recorded` 事件，而 `set_device_shortcut`
  //   不在远程命令白名单里（远端点它必然 403）；远程录制要把按键回传网页，这份复杂度换不到收益。
  // 连带：局域网页面永不构造 `bindShortcutRecorder` ⇒ 不登记 `shortcut-recorded` 监听，
  //   与传输层「不转发该事件」的白名单自洽。
  // 位置：运行时判据的唯一实现点在 lan-transport.js 的 window.isLanRuntime，这里只问一次。
  if (!window.isLanRuntime()) {
    const shortcutItem = document.createElement("div");
    shortcutItem.className = "context-menu-item";
    shortcutItem.textContent = t("popup.volume.shortcut");
    shortcutItem.addEventListener("click", () => {
      hideAllContextMenus();
      showDeviceShortcutDialog(device);
    });
    menu.appendChild(shortcutItem);
  }

  // 空间音效（实验性，设置页开关控制）：查询当前格式后追加子菜单；接口不可用时降级为系统设置入口
  if (spatialSoundEnabled) {
    const spatialState = await invoke("get_spatial_sound", { deviceId: device.id }).catch(() => null);
    if (token !== audioMenuToken) return;
    if (spatialState && Array.isArray(spatialState.supported) && spatialState.supported.length > 0) {
      buildSpatialSoundSubmenu(menu, device, spatialState);
    } else {
      const fallbackItem = document.createElement("div");
      fallbackItem.className = "context-menu-item";
      fallbackItem.textContent = t("popup.volume.spatial-system");
      fallbackItem.addEventListener("click", () => {
        hideAllContextMenus();
        // ✓ 判据：`open_url("ms-settings:...")` 打开的是主机自己的设置页 ⇒ 局域网侧只提示、
        //   ✗ 不发命令（远端发出去也只会 403，且弹的是无人看见的窗口）。
        if (window.isLanRuntime()) { window.showLanHostOnlyToast(); return; }
        const isDefault = audioDevices.find(d => d.id === device.id)?.is_default;
        const url = isDefault ? "ms-settings:sound-defaultoutputproperties" : "ms-settings:sound-devices";
        invoke("open_url", { url }).catch(() => {});
      });
      menu.appendChild(fallbackItem);
    }
  }

  // ✓ 「钉到任务栏」——与设备信息页同一功能。
  //
  // ✓ 位置：**菜单最底部、「空间音效」之下**。
  //    本块必须排在上面那段 await 之后追加，天然满足
  //    ✗「菜单项必须在所有 await 之后追加」：`showAudioContextMenu` 带
  //    `audioMenuToken` 重入令牌，提前追加会与空间音效查询竞态。
  //
  // ⚠ 这里必须传 **`device_id`**（音频端点 id）而不能只传 `device.name`：
  //   音量页卡片的 `name` 是**音频端点名**（可能带「扬声器/耳机」前缀），
  //   与任务栏侧的 `PhysicalDevice.name` 不是同一个字符串 ⇒ 后端按名字查不到。
  //   端点 id 经后端 `audio_endpoint_key` 换算出的身份键**与设备页完全一致**，
  //   所以同一台设备在两页钉的结果是同一条记录（不会重复、不会各钉各的）。
  const pinItem = document.createElement("div");
  pinItem.className = "context-menu-item";
  // ✓ 音量页按**端点 id** 判（不是名字）：卡片的 `device.name` 是音频端点名，
  //    与 `PhysicalDevice.name` 不是同一个字符串 ⇒ 按名字判文案永远不变。
  pinItem.textContent = window.isTaskbarPinnedAudioId(device.id)
    ? t("popup.device.unpin-taskbar")
    : t("popup.device.pin-taskbar");
  pinItem.addEventListener("click", async () => {
    try {
      await invoke("toggle_taskbar_device_pin", {
        name: device.name,
        deviceId: device.id,
      });
      // ✓ 刷新的是**共用**名单（名字集 + 音频 id 集），音量页与设备页据此改文案。
      await window.refreshTaskbarPinnedNames();
    } catch (e) {
      showToast(e);
    }
    hideAllContextMenus();
  });
  // ✗ **只在「显示设备信息组件」开启时才追加这一项**。
  //   组件关着时，钉过去也不会显示 ⇒ 入口没有意义。
  // ⚠ 判据来自 `common.js` 的共用开关，与设备信息页**同一个函数**
  //   （`isTaskbarWidgetEnabled`）⇒ 两页不会分叉。
  // ✗ fail-closed：开关取不到时初值为 false ⇒ 宁可不显示，不显示一个点不动的项。
  // 即便组件关闭时仍有已钉设备，**取消入口也没丢**：设置页「任务栏组件」
  //   那张卡可以查看与移除。
  if (window.isTaskbarWidgetEnabled()) {
    menu.appendChild(pinItem);
  }

  document.body.appendChild(menu);
  clampMenuPosition(menu, x, y);
  activeAudioMenu = menu;
}

function showDeviceShortcutDialog(device) {
  const invoke = getInvoke();
  if (!invoke) return;

  const wrap = document.createElement("div");
  wrap.className = "shortcut-dialog";

  const deviceLabel = document.createElement("div");
  deviceLabel.className = "shortcut-dialog-device";
  deviceLabel.textContent = deviceDisplayName(device.name);
  wrap.appendChild(deviceLabel);

  const DEFAULT_HINT = t("popup.volume.shortcut-hint");

  const row = document.createElement("div");
  row.className = "shortcut-dialog-row";

  const input = document.createElement("input");
  input.type = "text";
  input.className = "shortcut-key-input dialog-input";
  input.placeholder = t("common.shortcut.record");
  input.readOnly = true;

  const hint = document.createElement("div");
  hint.className = "shortcut-dialog-hint";
  hint.textContent = DEFAULT_HINT;

  row.appendChild(input);
  wrap.appendChild(row);
  wrap.appendChild(hint);

  let savedShortcut = (deviceShortcuts[device.id] || {}).shortcut || null;
  let clearBtn = null;

  const clearShortcut = () => {
    invoke("set_device_shortcut", { deviceId: device.id, name: device.name, key: null }).catch(() => {});
    deviceShortcuts[device.id] = { name: device.name, shortcut: null };
    savedShortcut = null;
    input.value = "";
    input.placeholder = t("common.shortcut.record");
    if (clearBtn) clearBtn.disabled = true;
    hint.textContent = DEFAULT_HINT;
    hint.style.color = "#999";
  };

  const buttons = [];
  buttons.push({
    text: t("common.clear"),
    className: "danger",
    onClick: clearShortcut,
  });
  buttons.push({
    text: t("common.cancel"),
    className: "cancel",
    onClick: () => {
      if (recorderDispose) recorderDispose();
      closeDialog(overlay);
    },
  });
  buttons.push({
    text: t("common.done"),
    className: "confirm",
    onClick: () => {
      if (recorderDispose) recorderDispose();
      closeDialog(overlay);
    },
  });

  const overlay = createDialog({
    title: t("popup.volume.shortcut-title"),
    content: [wrap],
    buttons,
  });

  clearBtn = overlay.querySelector(".dialog-btn.danger");
  if (clearBtn) clearBtn.disabled = !savedShortcut;

  let recorderDispose = null;
  const { dispose } = bindShortcutRecorder(
    input,
    null,
    () => savedShortcut,
    (display, shortcut) => {
      invoke("set_device_shortcut", { deviceId: device.id, name: device.name, key: shortcut })
        .then(() => {
          deviceShortcuts[device.id] = { name: device.name, shortcut };
          savedShortcut = shortcut;
          if (clearBtn) clearBtn.disabled = false;
          hint.textContent = tf("toast.shortcut.saved", { key: display });
          hint.style.color = "#4caf50";
          setTimeout(() => {
            hint.textContent = DEFAULT_HINT;
            hint.style.color = "#999";
          }, 2500);
        })
        .catch((err) => {
          hint.textContent = describeShortcutError(err, display);
          hint.style.color = "#e81123";
        });
    }
  );
  recorderDispose = dispose;
}

async function loadAudioDevices() {
  const list = document.getElementById("audio-device-list");
  const invoke = getInvoke();
  if (!invoke) {
    return;
  }
  try {
    const [devices, cfg] = await Promise.all([invoke("get_audio_devices"), invoke("get_config")]);
    applyAudioRuntimeConfig(cfg);
    audioDevices = devices.map(d => ({ ...d, permanentMute: muteLockEnabled && buttonMutedDevices.has(d.id) }));
    hiddenAudioDevices = cfg.hidden_audio_devices || [];
    audioDeviceNames = cfg.device_names || {};
    deviceShortcuts = cfg.device_shortcuts || {};
    // 界面已与后端真值重新对齐 ⇒ 解除音量写腿的「本轮已报」锁（判据在 `volumeWriteFaulted` 头注释）。
    volumeWriteFaulted.clear();
    // ✓ 右键菜单「钉到任务栏/移出任务栏」要判当前状态 ⇒ 设备就绪后拉一次共用名单。
    //    不 await：菜单在用户右键时才用，届时早已拿到；不阻塞音量页首屏。
    window.refreshTaskbarPinnedNames();
    renderAudioDevices();
    if (audioDevices.length > 0 && !selectedDeviceId) {
      const firstVisible = audioDevices.find(d => !hiddenAudioDevices.includes(d.name));
      if (firstVisible) selectDevice(firstVisible.id);
    }
  } catch (e) {
    if (list.querySelectorAll(".card.audio-device").length === 0) {
      // 错误对象文本走 textContent 通道（判据见 popup-devices.js 的 showListPlaceholder）
      showListPlaceholder(list, tf("popup.load.failed", { detail: errDetail(e) }));
    }
  }
}

function renderAudioDevices() {
  const list = document.getElementById("audio-device-list");
  const visibleDevices = audioDevices.filter(d => !hiddenAudioDevices.includes(d.name));
  if (visibleDevices.length === 0) {
    // 空列表两态：一个音频设备都没有 / 有但全被隐藏。前者与设置页音量列表
    // 同一句 ⇒ 复用 `settings.audio.device-list.empty`（✗ 不建第二枚同值键）
    showListPlaceholder(list, audioDevices.length === 0
      ? t("settings.audio.device-list.empty")
      : t("popup.load.audio-all-hidden"));
    return;
  }

  list.querySelectorAll(".loading").forEach(el => el.remove());

  reconcileCards(list, ".card.audio-device", "deviceId", visibleDevices,
    createAudioDeviceCard, updateAudioDeviceCard);
}

// 确保"(默认)"角标存在（幂等：已存在则只跟上当前语言，不重复挂）
// ✓ 复用路径（`reconcileCards` 走 update 而非 create）也要刷文本，否则切语言后
//   角标停在旧语言 —— 词条在渲染期取，只有这里再取一次才跟得上
function ensureDefaultBadge(nameEl) {
  const text = t("common.badge.default");
  const existing = nameEl.querySelector(".default-badge");
  if (existing) {
    if (existing.textContent !== text) existing.textContent = text;
    return;
  }
  const badge = document.createElement("span");
  badge.className = "default-badge";
  badge.textContent = text;
  nameEl.appendChild(badge);
}

function createAudioDeviceCard(device) {
  const card = document.createElement("div");
  card.className = "card column audio-device";
  card.dataset.deviceId = device.id;

  const header = document.createElement("div");
  header.className = "card-left";

  const nameEl = document.createElement("div");
  nameEl.className = "card-title audio-device-name" + (device.is_default ? " default" : "");
  nameEl.textContent = deviceDisplayName(device.name);
  if (device.is_default) ensureDefaultBadge(nameEl);
  nameEl.addEventListener("click", async (e) => {
    e.stopPropagation();
    if (nameEl.classList.contains("default")) return;
    const invoke = getInvoke();
    if (!invoke) return;
    try {
      nameEl.classList.add("default");
      ensureDefaultBadge(nameEl);
      await invoke("set_default_device", { deviceId: device.id });
      await new Promise(r => setTimeout(r, 500));
      await loadAudioDevices();
      selectDevice(device.id);
    } catch (err) {
      nameEl.classList.remove("default");
      const badge = nameEl.querySelector(".default-badge");
      if (badge) badge.remove();
      console.error("Failed to set default device:", err);
    }
  });
  header.appendChild(nameEl);
  card.appendChild(header);

  const controls = document.createElement("div");
  controls.className = "card-controls";

  const slider = document.createElement("input");
  slider.type = "range";
  slider.className = "volume-slider";
  slider.min = "0";
  slider.max = "100";
  slider.step = fineAdjustEnabled ? "0.1" : "1";
  slider.value = Math.round(device.volume * 100);

  const throttledSetDeviceVolume = throttle(setDeviceVolume, 150);
  // ✓ 判据：每个 input 帧在此同步记下本卡最新拖动意图，解除静音的补发腿只发它（依据见补发腿注释）。
  let latestVolume = null;

  slider.addEventListener("input", (e) => {
    const value = parseFloat(e.target.value) / 100;
    const dev = audioDevices.find(d => d.id === card.dataset.deviceId);
    if (!dev) return;
    const wasMuted = dev.is_muted;
    const targetMuted = value <= 0;
    dev.volume = value;
    latestVolume = value;
    updateSliderGradient(e.target);
    if (!dev.permanentMute && wasMuted && !targetMuted) {
      dev.is_muted = false;
      // 保序锚点：解除静音落地后再补发最终值，规避静音锁开启时后端"只许降"钳制竞态
      setDeviceMute(dev.id, false).then(() => {
        // ✓ 判据：补发同样走节流包装，且实参取闭包里的 `latestVolume`（本卡最新意图）。
        // ✗ 不得直调 setDeviceVolume 绕开在途串行，也不得现取 dev.volume 或本帧捕获值。
        // 依据：setDeviceMute 的成功腿会把服务端读数回写 cur.volume——从 0 解除静音那一刻
        //   服务端仍是 0，现取等于把拖动值清零；捕获值落地时手指已拖到更新处，旧值会顶掉
        //   pending 里的新值，「旧值不得在新值之后落地」当场破功（串行判据见 throttle 头）。
        throttledSetDeviceVolume(dev.id, latestVolume);
      });
    } else if (!dev.permanentMute) {
      // ✓ 判据：解除静音帧只由补发腿写一笔，与这条即时写腿互斥（if / else if），每帧至多一笔。
      throttledSetDeviceVolume(dev.id, value);
    }
    updateMuteButton(muteBtn, dev.is_muted, dev.volume, dev.permanentMute);
    if (dev.permanentMute && forceMuteDevices.includes(dev.name)) {
      forceMutePrevVolume[dev.name] = value;
    }
  });
  slider.addEventListener("change", () => {
    setTimeout(() => {
      slider.blur();
      const dev = audioDevices.find(d => d.id === card.dataset.deviceId);
      if (dev) updateSliderValue(slider, dev.volume);
    }, 100);
  });
  updateSliderGradient(slider);
  controls.appendChild(slider);

  createSliderTooltip(slider);

  const muteBtn = document.createElement("button");
  muteBtn.className = "mute-btn" + (device.is_muted && device.permanentMute ? " muted" : "");
  const muteIcon = document.createElement("span");
  muteIcon.className = "mute-icon";
  muteIcon.innerHTML = device.is_muted ? getMuteIcon() : getVolumeIcon(device.volume);
  muteBtn.appendChild(muteIcon);
  muteBtn.addEventListener("click", () => toggleDeviceMute(device.id, throttledSetDeviceVolume));
  controls.appendChild(muteBtn);
  attachTooltip(muteBtn, muteStateText(device.is_muted, device.volume));

  card.appendChild(controls);

  card.addEventListener("click", (e) => {
    if (e.target.tagName !== "INPUT" && e.target.tagName !== "BUTTON") {
      selectDevice(device.id);
    }
  });

  card.addEventListener("contextmenu", (e) => {
    e.preventDefault();
    showAudioContextMenu(e.clientX, e.clientY, device);
  });

  // ✓ 判据：触屏没有右键 ⇒ 按钮的 openFn 按 `card.dataset.deviceId` **现查**数据对象，
  //   ✗ 不闭包捕获建卡时的 device（reconcileCards 复用卡片、数据对象每轮换新）。
  //   上面的 contextmenu 腿保留原样：桌面有鼠标，且它不参与局域网渲染。
  // 位置：按钮构造与挂载全在 popup-lan.js 的 appendLanMenuButton，本机运行时返回 null。
  window.appendLanMenuButton(card, (x, y) => {
    const dev = audioDevices.find((d) => d.id === card.dataset.deviceId);
    if (dev) showAudioContextMenu(x, y, dev);
  });

  return card;
}

function updateAudioDeviceCard(card, device) {

  const nameEl = card.querySelector(".audio-device-name");
  if (nameEl) {
    const displayName = deviceDisplayName(device.name);
    const firstChild = nameEl.firstChild;
    if (firstChild && firstChild.nodeType === Node.TEXT_NODE) {
      if (firstChild.textContent !== displayName) {
        firstChild.textContent = displayName;
      }
    }
    if (device.is_default) {
      nameEl.classList.add("default");
      ensureDefaultBadge(nameEl);
    } else {
      nameEl.classList.remove("default");
      const badge = nameEl.querySelector(".default-badge");
      if (badge) badge.remove();
    }
  }

  updateSliderValue(card.querySelector(".volume-slider"), device.volume);
  updateMuteButton(card.querySelector(".mute-btn"), device.is_muted, device.volume, device.permanentMute);
}

function selectDevice(deviceId) {
  selectedDeviceId = deviceId;
  renderAudioDevices();
  loadAudioSessions(deviceId);
}

async function loadAudioSessions(deviceId) {
  const list = document.getElementById("audio-session-list");
  const invoke = getInvoke();
  if (!invoke) {
    return;
  }
  try {
    audioSessions = (await invoke("get_audio_sessions", { deviceId })).map(s => ({ ...s, permanentMute: muteLockEnabled && !!(s.is_muted && s.volume > 0) }));
    // 先把会话卡片渲染出来，再异步回填「已设置的输出/输入设备名」：
    // 解析要逐 pid 走 IPolicyConfig 查询，实测百毫秒级；原先把它串行 await 在
    // 渲染之前，会让首屏卡片一起等这段时间。设备名只影响图标上的「已路由」
    // 标记与 tooltip，晚一点到不影响卡片本身可用。
    renderAudioSessions();
    refreshSessionDeviceNames(invoke);
  } catch (e) {
    if (list.querySelectorAll(".card.session").length === 0) {
      // 同上：失败文案走 textContent 通道
      showListPlaceholder(list, tf("popup.load.failed", { detail: errDetail(e) }));
    }
  }
}

// 会话卡片图标解析的回填代际号。
//
// 解析是异步的，期间用户可能切了设备或再次刷新 ⇒ 旧请求的结果会落到新列表上。
// 每次发起解析递增一次，回填前比对，代际不符就丢弃。
let sessionNamesToken = 0;

// 异步解析「各会话已设置的输出/输入设备名」并回填到已渲染的卡片上。
//
// 解析失败时**静默保持**「无设备名」：卡片本身已经渲染好了，设备名只是图标上的
// 「已路由」标记与 tooltip 的补充信息，不值得为此打扰用户。
async function refreshSessionDeviceNames(invoke) {
  const pids = audioSessions.map(s => s.pid);
  if (pids.length === 0) {
    return;
  }
  const token = ++sessionNamesToken;
  let devInfo;
  try {
    devInfo = await invoke("get_sessions_device_names", { pids });
  } catch (_) {
    return;
  }
  if (token !== sessionNamesToken) {
    return;
  }
  audioSessions = audioSessions.map(s => {
    const info = devInfo[s.pid] || {};
    return { ...s, outputDevice: info.output || null, inputDevice: info.input || null };
  });
  renderAudioSessions();
}

function renderAudioSessions() {
  const list = document.getElementById("audio-session-list");
  if (audioSessions.length === 0) {
    showListPlaceholder(list, t("popup.load.no-playing"));
    return;
  }

  list.querySelectorAll(".loading").forEach(el => el.remove());

  reconcileCards(list, ".card.session", "sessionId", audioSessions,
    createAudioSessionCard, updateAudioSessionCard);
}

function buildSessionTooltipText(session) {
  let tipText = session.name;
  // 换行是排版不是文案：`\n` 留在调用点，词条只装「标签：值」这一句（冒号随语言变）
  if (session.outputDevice) tipText += "\n" + tf("popup.volume.tip-output", { device: deviceDisplayName(session.outputDevice) });
  if (session.inputDevice) tipText += "\n" + tf("popup.volume.tip-input", { device: deviceDisplayName(session.inputDevice) });
  return tipText;
}

function createAudioSessionCard(session) {
  const card = document.createElement("div");
  card.className = "card session";
  card.dataset.sessionId = session.id;

  const iconEl = document.createElement("div");
  iconEl.className = "card-icon session-icon";
  if (session.icon && session.icon.length > 100) {
    const img = document.createElement("img");
    img.src = `data:image/png;base64,${session.icon}`;
    img.style.width = "100%";
    img.style.height = "100%";
    img.style.borderRadius = "4px";
    img.onerror = () => { iconEl.textContent = session.name.charAt(0).toUpperCase(); };
    iconEl.style.background = "transparent";
    iconEl.appendChild(img);
  } else {
    iconEl.textContent = session.name.charAt(0).toUpperCase();
    iconEl.style.background = stringToColor(session.name);
    iconEl.style.color = "#fff";
    iconEl.style.fontWeight = "bold";
  }
  if (session.outputDevice || session.inputDevice) {
    iconEl.classList.add("session-icon--routed");
  }
  const iconWrap = document.createElement("div");
  iconWrap.className = "session-icon-wrap";
  iconWrap.appendChild(iconEl);
  card.appendChild(iconWrap);
  window.attachSessionTooltip(iconWrap, buildSessionTooltipText(session));

  const controls = document.createElement("div");
  controls.className = "card-controls session-controls";

  const slider = document.createElement("input");
  slider.type = "range";
  slider.className = "volume-slider session-slider";
  slider.min = "0";
  slider.max = "100";
  slider.step = fineAdjustEnabled ? "0.1" : "1";
  slider.value = Math.round(session.volume * 100);

  const throttledSetSessionVolume = throttle(setSessionVolume, 100);

  slider.addEventListener("input", async (e) => {
    const value = parseFloat(e.target.value) / 100;
    const sess = audioSessions.find(s => s.id === card.dataset.sessionId);
    if (!sess) return;
    const wasMuted = sess.is_muted;
    sess.volume = value;
    updateSliderGradient(e.target);
    if (!sess.permanentMute) {
      const targetMuted = value <= 0;
      if (targetMuted !== wasMuted) {
        sess.is_muted = targetMuted;
        setSessionMute(sess.id, sess.device_id, targetMuted);
      }
    }
    updateMuteButton(muteBtn, sess.is_muted, sess.volume, sess.permanentMute);
    throttledSetSessionVolume(sess.id, sess.device_id, value);
  });
  slider.addEventListener("change", () => {
    setTimeout(() => slider.blur(), 100);
  });
  updateSliderGradient(slider);
  controls.appendChild(slider);

  createSliderTooltip(slider);

  const muteBtn = document.createElement("button");
  muteBtn.className = "mute-btn" + (session.is_muted && session.permanentMute ? " muted" : "");
  const muteIcon = document.createElement("span");
  muteIcon.className = "mute-icon";
  muteIcon.innerHTML = session.is_muted ? getMuteIcon() : getVolumeIcon(session.volume);
  muteBtn.appendChild(muteIcon);
  muteBtn.addEventListener("click", async () => {
    const sessionId = card.dataset.sessionId;
    const sess = audioSessions.find(s => s.id === sessionId);
    if (!sess) return;
    const targetMuted = !sess.is_muted;
    try {
      await setSessionMute(sessionId, sess.device_id, targetMuted);
      sess.is_muted = targetMuted;
      sess.permanentMute = muteLockEnabled && targetMuted;
      updateMuteButton(muteBtn, sess.is_muted, sess.volume, sess.permanentMute);
    } catch (e) {
      console.error("Failed to set session mute:", e);
    }
  });
  controls.appendChild(muteBtn);
  attachTooltip(muteBtn, muteStateText(session.is_muted, session.volume));

  card.appendChild(controls);

  card.addEventListener("contextmenu", (e) => {
    e.preventDefault();
    showSessionContextMenu(e.clientX, e.clientY, session);
  });
  // ✓ 判据：同音频设备卡——按 `card.dataset.sessionId` 现查会话对象。
  // ✗ 不闭包捕获 session。
  window.appendLanMenuButton(card, (x, y) => {
    const sess = audioSessions.find((s) => s.id === card.dataset.sessionId);
    if (sess) showSessionContextMenu(x, y, sess);
  });
  return card;
}

function updateAudioSessionCard(card, session) {
  updateSliderValue(card.querySelector(".volume-slider"), session.volume);
  updateMuteButton(card.querySelector(".mute-btn"), session.is_muted, session.volume, session.permanentMute);
  const iconEl = card.querySelector(".session-icon");
  if (iconEl) {
    iconEl.classList.toggle("session-icon--routed", !!(session.outputDevice || session.inputDevice));
  }
  const iconWrap = card.querySelector(".session-icon-wrap");
  if (iconWrap) window.setSessionTooltip(iconWrap, buildSessionTooltipText(session));
}

let sessionMenuToken = 0;

async function showSessionContextMenu(x, y, session) {
  const token = ++sessionMenuToken;
  hideAllContextMenus();
  const invoke = getInvoke();
  if (!invoke) return;

  const menu = document.createElement("div");
  menu.className = "context-menu";

  const [curOut, inDevices, curIn] = await Promise.all([
    invoke("get_session_device", { pid: session.pid, direction: "output" }).catch(() => null),
    invoke("get_input_devices").catch(() => []),
    invoke("get_session_device", { pid: session.pid, direction: "input" }).catch(() => null),
  ]);
  if (token !== sessionMenuToken) return;

  const visibleOutDevices = audioDevices.filter(d => !hiddenAudioDevices.includes(d.name));
  buildSessionSubmenu(menu, t("popup.volume.output"), visibleOutDevices, audioDevices, curOut, (deviceId) => {
    setSessionDevice(session, "output", deviceId);
  });
  const visibleInDevices = inDevices.filter(d => !hiddenAudioDevices.includes(d.name));
  buildSessionSubmenu(menu, t("popup.volume.input"), visibleInDevices, inDevices, curIn, (deviceId) => {
    setSessionDevice(session, "input", deviceId);
  });

  document.body.appendChild(menu);
  clampMenuPosition(menu, x, y);
  activeAudioMenu = menu;
}

function buildSessionSubmenu(menu, label, devices, allDevices, currentId, onSelect) {
  const shell = createSubmenuShell(menu, label);

  const connected = currentId && allDevices.some(d => d.id === currentId);
  const listed = currentId ? devices.some(d => d.id === currentId) : false;
  // 未设置，或所设设备已断开（跟随系统默认），都视为「系统默认」
  const isDefault = !currentId || !connected;

  shell.addItem(t("popup.volume.system-default"), isDefault, () => onSelect(""));
  for (const dev of devices) {
    shell.addItem(deviceDisplayName(dev), dev.id === currentId, () => onSelect(dev.id));
  }
  // 覆盖设备连接中但被隐藏（不在可见列表）：补「设备已隐藏」已选提示
  if (currentId && !listed && connected) {
    shell.addItem(t("popup.volume.device-hidden"), true, () => {});
  }

  shell.finish();
}

function buildSpatialSoundSubmenu(menu, device, state) {
  // 功能名与设置页那一行开关是同一所指 ⇒ 复用同一枚键（✗ 不建第二枚「空间音效」）
  const shell = createSubmenuShell(menu, t("settings.audio.spatial-sound.title"));

  // ✓ 空 `guid` 才是「关闭」的身份值（后端按它下 null），`name` 只作显示
  const entries = [{ guid: "", name: t("popup.volume.spatial-off") }].concat(state.supported);
  for (const format of entries) {
    const checked = (state.current || "") === format.guid;
    shell.addItem(format.name, checked, async () => {
      const invoke = getInvoke();
      if (!invoke) return;
      try {
        await invoke("set_spatial_sound", { deviceId: device.id, formatGuid: format.guid || null });
      } catch (e) {
        showToast(tf("popup.volume.spatial-failed", { detail: errDetail(e) }), null, true);
      }
    });
  }

  shell.finish();
}

async function setSessionDevice(session, direction, deviceId) {
  const invoke = getInvoke();
  if (!invoke) return;
  try {
    await invoke("set_session_device", { pid: session.pid, direction, deviceId });
    loadAudioSessions(selectedDeviceId);
  } catch (e) {
    console.error("Failed to set session device:", e);
    showToast(tf("popup.volume.set-device-failed", { detail: errDetail(e) }), null, true);
  }
}

// 音量写腿的「本轮已报」锁：记下正在被同一故障拖累的设备。
// ✓ 判据：一轮写入连发（一次拖动的 input 帧、一次静音恢复的补发笔）至多一条 toast、一次真值回滚；
//   锁只在界面与后端真值重新对齐时解除——写入成功腿清该设备，`loadAudioDevices` 整表读回清全部。
// ⚠ 同一故障持续期内的第二轮拖动不再上屏、也不再回滚（乐观值暂留，到下一次整表读回才对齐）。
// 依据：`throttle(setDeviceVolume, 150)` 把连发压成一笔在途 + 末值补发，服务不可达时每笔都失败，
//   逐笔上屏会把一条原因刷成十几遍、逐笔读回还会与仍在途的拖动笔互相覆盖。
// 位置：音量写腿的失败去重只在本 Set，✗ 调用点不得再各写一份计时器或计数。
const volumeWriteFaulted = new Set();

async function setDeviceVolume(deviceId, volume) {
  const invoke = getInvoke();
  if (!invoke) return;
  try {
    await invoke("set_device_volume", { deviceId, volume });
    volumeWriteFaulted.delete(deviceId);
  } catch (e) {
    console.error("Failed to set volume:", e);
    if (volumeWriteFaulted.has(deviceId)) return;
    volumeWriteFaulted.add(deviceId);
    showToast(tf("popup.volume.set-volume-failed", { detail: errDetail(e) }), null, true);
    await rollbackDeviceVolume(invoke, deviceId, volume);
  }
}

// 音量乐观写的反向补偿：写失败后把该设备的音量改回服务端真值。
// ✓ 判据：回滚只读服务端真值，
// ✗ 不得改回「本轮拖动前的本地值」——滑块 input 已把乐观值写进
//   `audioDevices`，本地链上没有任何一格存过可信的写前值。
// ✓ 判据：反向补偿只在模型里仍是本笔留下的乐观值时才落地（实参 `volume` = 本笔的目标值），
// ✗ 不得无条件盖真值——从写失败到 `get_audio_devices` 往返之间，滑块 `input` 腿还能把更晚的
//   乐观值写进模型，无条件回滚等于让更早那次失败的真值顶掉更晚的用户意图。
// 依据：`throttle` 的 `inFlight` 只串行写腿、不保护模型层（模型格在 input 帧同步改写）；
//   后端没改音量就不会发 `volume-changed` / `audio-devices-changed`（两条回灌腿都不会到），
//   所以界面唯一的真相来源是再读一次 `get_audio_devices`（与 `setDeviceMute` 成功腿同一形状）。
// 位置：音量乐观写的反向补偿只在这一支；节流与在途串行仍在 `throttle`，✗ 不在这里另立。
async function rollbackDeviceVolume(invoke, deviceId, volume) {
  let devices;
  try {
    devices = await invoke("get_audio_devices");
  } catch (e) {
    // ⚠ 真值也读不到时不再叠第二条 toast：同一故障已由上面那条上屏，此处只留 console。
    //   界面暂留乐观值由「整表读回」腿（`loadAudioDevices`）与传输层离线口径兜。
    console.error("Failed to re-read volume after write failure:", e);
    return;
  }
  // ✓ 判据：非数组载荷与读失败走同一条腿（留 console、直接 return），本支 ✗ 不得向上抛穿写腿。
  // 依据：`devices.find` 在 try 之外，`lan-transport` 允许「成功但 `data: null`」的合法形态，
  //   抛穿会把整支 `setDeviceVolume` 转成 reject，并给 `toggleDeviceMute` 那条
  //   「`.now` 能抛的只有两种」的枚举添上第三种（判据见那里）。
  // 位置：回滚腿的容错只在这一处，✗ 调用点不再各判一遍 `Array.isArray`。
  if (!Array.isArray(devices)) {
    console.error("Failed to re-read volume after write failure: non-array payload");
    return;
  }
  const fresh = devices.find(d => d.id === deviceId);
  const cur = audioDevices.find(d => d.id === deviceId);
  // ⚠ 不等 = 往返窗口里已有更晚的意图进模型 ⇒ 本笔回滚作废：不动模型也不上屏
  //   （判据见函数头），屏幕上继续留那条更晚的乐观值。
  if (cur && cur.volume !== volume) return;
  if (fresh && cur) cur.volume = fresh.volume;
  // ✓ 判据：回滚落在守卫期内时，真值由 `change` 腿的「blur + 读回」收尾，两枚守卫各有一条腿交还：
  //   `_isDragging` 由指针抬起后原生派发的 `change` 覆盖，
  //   `document.activeElement === slider` 由同一条腿里的 `blur` 覆盖。
  // 依据：滚轮与键盘改值不经指针事件，靠 `createSliderTooltip` 的滚轮腿自己派发 `change`；
  //   少这一枚，聚焦中的滚轮微调会把拇指永久留在假值上，而 `updateMuteButton` 不受该守卫
  //   保护、按真值画 ⇒ 界面自相矛盾。
  renderAudioDevices();
}

async function setDeviceMute(deviceId, muted) {
  const invoke = getInvoke();
  if (!invoke) return;
  try {
    await invoke("set_device_mute", { deviceId, muted });
    const devices = await invoke("get_audio_devices");
    const fresh = devices.find(d => d.id === deviceId);
    const cur = audioDevices.find(d => d.id === deviceId);
    if (fresh && cur) {
      cur.is_muted = fresh.is_muted;
      cur.volume = fresh.volume;
    }
    renderAudioDevices();
  } catch (e) {
    console.error("Failed to set mute:", e);
  }
}

// volumeWriter = 本卡滑块的节流包装：恢复音量是经它具名的 `.now` 入口发出的离散一笔
//（串行与丢弃待发末值的判据在 throttle 头，这里只引用）。
async function toggleDeviceMute(deviceId, volumeWriter) {
  const invoke = getInvoke();
  if (!invoke) return;
  const cur = audioDevices.find(d => d.id === deviceId);
  const prevVolume = cur ? cur.volume : null;
  const devName = cur ? cur.name : "";
  const isForceMute = forceMuteDevices.includes(devName);
  try {
    const wasLocked = !!(cur && cur.permanentMute);
    if (isForceMute) {
      forceMuteHold[devName] = { muted: !(cur && cur.is_muted), volume: prevVolume };
    }
    await invoke("toggle_device_mute", { deviceId });
    if (wasLocked) {
      // ✓ 判据：恢复音量的两笔都必须 await `.now` 落地后才走 get_audio_devices 回灌。
      // 依据：回灌读的是后端当时的音量，本笔没落地就会把写前值画回滑条；
      //   绕开 `.now` 直调则与拖动腿并发、旧值可后落地。
      // ⚠ prevVolume 取的是本地 cur.volume——input 帧已同步写过它，`.now` 之前无需再读一次。
      // ✓ 判据：恢复腿失败就地吞掉、继续走读回。
      // 依据：这条 await 能抛的只有两种——调用点漏传 volumeWriter（TypeError）、`fn` 同步抛异常；
      //   网络往返的失败到不了这里（`.now` 返回的 gate 成败两腿都 resolve）。两种都不改变
      //   「静音已经切换」这个事实，而让它冒到外层 catch 会让卡片停在「没按到的静音态」——
      //   紧随的 get_audio_devices 读回才是界面唯一的真相来源。
      try {
        if (isForceMute) {
          const intended = forceMutePrevVolume[devName];
          if (intended != null) {
            await volumeWriter.now(deviceId, intended);
          }
        } else {
          await volumeWriter.now(deviceId, prevVolume != null ? prevVolume : 0);
        }
      } catch (e) {
        console.error("Failed to restore volume after mute toggle:", e);
      }
    }
    const devices = await invoke("get_audio_devices");
    const fresh = devices.find(d => d.id === deviceId);
    if (fresh && cur) {
      cur.is_muted = fresh.is_muted;
      if (isForceMute && fresh.is_muted) {
        cur.volume = prevVolume != null ? prevVolume : fresh.volume;
        if (prevVolume != null) forceMutePrevVolume[devName] = prevVolume;
      } else {
        cur.volume = fresh.volume;
      }
      if (fresh.is_muted) buttonMutedDevices.add(deviceId); else buttonMutedDevices.delete(deviceId);
      cur.permanentMute = muteLockEnabled && fresh.is_muted;
      if (isForceMute && !fresh.is_muted) delete forceMutePrevVolume[devName];
    }
    if (isForceMute) delete forceMuteHold[devName];
    renderAudioDevices();
  } catch (e) {
    console.error("Failed to toggle mute:", e);
    // toggle 失败时清理 forceMuteHold，防止脏 hold 常驻
    if (isForceMute) delete forceMuteHold[devName];
  }
}

async function setSessionMute(sessionId, deviceId, muted) {
  const invoke = getInvoke();
  if (!invoke) return;
  await invoke("set_session_mute", { sessionId, deviceId, muted });
}

async function setSessionVolume(sessionId, deviceId, volume) {
  const invoke = getInvoke();
  if (!invoke) return;
  try {
    await invoke("set_session_volume", { sessionId, deviceId, volume });
  } catch (e) {
    console.error("Failed to set session volume:", e);
  }
}

function getVolumeIcon(volume) {
  if (!(volume > 0)) return getMuteIcon();
  const pct = Math.floor(volume * 100);
  if (pct <= 32) {
    return `<svg width="16" height="16" viewBox="0 0 1024 1024" fill="currentColor" aria-hidden="true"><path d="M256 298.965333L341.162667 298.666667l199.466666-159.36q31.914667-20.906667 65.493334-2.730667 33.578667 18.133333 34.048 56.32v638.72q0 38.101333-33.536 56.234667-33.578667 18.176-65.536-2.730667L341.674667 726.186667l-85.162667 0.256q-35.370667 0-60.330667-25.002667-25.002667-25.002667-25.514666-60.330667v-256.853333q0-35.328 25.002666-60.288 25.002667-25.002667 60.330667-25.002667zM366.592 384L256 384.298667l0.512 256.810666 110.549333-0.256 187.733334 151.338667-0.426667-559.786667L366.549333 384z m361.386667-0.128a42.666667 42.666667 0 0 0 7.594666 24.32q32.042667 46.208 32.426667 102.442667 0.341333 56.234667-31.061333 102.869333l-1.706667 2.56a42.666667 42.666667 0 1 0 70.826667 47.658667l1.664-2.517334q22.826667-33.877333 34.474666-72.96 11.392-38.229333 11.136-78.165333-0.256-39.978667-12.16-78.037333-12.202667-38.912-35.456-72.490667a42.666667 42.666667 0 0 0-77.781333 24.32z"/></svg>`;
  }
  if (pct <= 65) {
    return `<svg width="16" height="16" viewBox="0 0 1024 1024" fill="currentColor" aria-hidden="true"><path d="M298.538667 298.666667l-85.12 0.298666q-35.370667 0-60.373334 25.002667-25.002667 24.96-25.002666 60.330667v256.810666q0.512 35.328 25.514666 60.330667t60.330667 25.002667l85.162667-0.256 199.466666 158.976q31.957333 20.906667 65.493334 2.730666 33.578667-18.133333 33.578666-56.277333V192.896q-0.512-38.144-34.048-56.277333-33.578667-18.133333-65.536 2.730666L298.538667 298.709333zM213.418667 384.341333L323.968 384l187.733333-151.68 0.512 559.786667-187.733333-151.296-110.592 0.256-0.469333-256.853334z m527.957333-57.770666a42.666667 42.666667 0 1 1 64.512-55.893334q44.373333 51.157333 67.541333 114.346667 22.528 61.354667 22.528 126.933333 0 65.536-22.528 126.933334-23.210667 63.189333-67.584 114.346666a42.666667 42.666667 0 0 1-64.426666-55.893333q34.048-39.338667 51.882666-87.850667 17.28-47.146667 17.28-97.536t-17.28-97.536q-17.834667-48.554667-51.925333-87.850666z m-92.117333 81.706666a42.666667 42.666667 0 1 1 70.144-48.64q23.253333 33.578667 35.413333 72.490667 11.946667 38.058667 12.202667 78.037333 0.256 39.936-11.093334 78.165334-11.690667 39.082667-34.56 72.96l-1.664 2.517333a42.666667 42.666667 0 0 1-70.784-47.701333l1.706667-2.517334q31.402667-46.634667 31.061333-102.826666-0.426667-56.277333-32.426666-102.485334z"/></svg>`;
  }
  return `<svg width="16" height="16" viewBox="0 0 1024 1024" fill="currentColor" aria-hidden="true"><path d="M255.829333 298.666667L170.666667 299.008q-35.328 0-60.330667 25.002667Q85.333333 348.928 85.333333 384.298667v256.810666q0.512 35.328 25.514667 60.330667t60.330667 25.002667l85.162666-0.256 199.466667 158.976q31.957333 20.906667 65.493333 2.730666 33.578667-18.133333 33.578667-56.277333V192.896q-0.512-38.144-34.090667-56.277333-33.578667-18.133333-65.493333 2.730666L255.829333 298.709333z m655.658667 43.946666q-27.733333-83.968-81.066667-154.965333a42.666667 42.666667 0 1 0-68.266666 51.2q44.928 59.818667 68.266666 130.56 22.784 68.992 22.912 141.866667 0.085333 72.874667-22.528 141.994666-23.125333 70.784-67.882666 130.688l-0.853334 1.066667a42.666667 42.666667 0 1 0 68.394667 51.072l0.853333-1.066667q53.12-71.168 80.64-155.264 26.837333-82.090667 26.709334-168.618666-0.128-86.485333-27.178667-168.533334zM170.666667 384.298667L281.258667 384l187.733333-151.68 0.512 559.786667-187.733333-151.296-110.592 0.256L170.666667 384.256z m490.666666-85.76a42.666667 42.666667 0 0 0 10.453334 27.989333q34.090667 39.296 51.882666 87.850667 17.322667 47.146667 17.322667 97.536t-17.322667 97.536q-17.792 48.512-51.882666 87.850666a42.666667 42.666667 0 1 0 64.426666 55.893334q44.373333-51.157333 67.584-114.346667 22.528-61.397333 22.528-126.933333 0-65.578667-22.528-126.933334-23.168-63.189333-67.498666-114.346666a42.666667 42.666667 0 0 0-74.965334 27.946666z m-66.218666 109.696a42.666667 42.666667 0 1 1 70.144-48.64q23.296 33.578667 35.413333 72.490666 11.946667 38.058667 12.202667 78.037334 0.298667 39.936-11.093334 78.165333-11.690667 39.082667-34.56 72.96l-1.664 2.517333a42.666667 42.666667 0 0 1-70.784-47.701333l1.706667-2.517333q31.445333-46.634667 31.061333-102.826667-0.384-56.277333-32.426666-102.485333z"/></svg>`;
}

function getMuteIcon() {
  return `<svg width="16" height="16" viewBox="0 0 1024 1024" fill="currentColor" aria-hidden="true"><path d="M170.666667 298.666667l85.162666-0.213334L455.253333 139.093333q31.914667-20.906667 65.493334-2.730666 33.578667 18.133333 34.048 56.32v638.677333q0 38.144-33.536 56.32-33.578667 18.133333-65.493334-2.773333l-199.466666-158.976-85.162667 0.256q-35.370667 0-60.330667-25.002667-25.002667-25.002667-25.514666-60.330667V384q0-35.328 25.002666-60.330667Q135.338667 298.709333 170.666667 298.666667z m110.592 85.12L170.666667 384l0.512 256.853333 110.592-0.256 187.733333 151.338667-0.512-559.829333-187.733333 151.68z m403.541333-42.709334a42.666667 42.666667 0 1 0-60.330667 60.330667l90.496 90.496-90.453333 90.538667a42.666667 42.666667 0 0 0 60.288 60.330666l90.538667-90.538666 90.496 90.538666a42.666667 42.666667 0 0 0 60.330666-60.330666l-90.496-90.538667 90.496-90.496a42.666667 42.666667 0 0 0-60.330666-60.330667l-90.496 90.496-90.538667-90.496z"/></svg>`;
}

function stringToColor(str) {
  let hash = 0;
  for (let i = 0; i < str.length; i++) {
    hash = str.charCodeAt(i) + ((hash << 5) - hash);
  }
  const hue = Math.abs(hash) % 360;
  return `hsl(${hue}, 60%, 50%)`;
}
