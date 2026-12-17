/* popup-lan.js — popup 页的局域网连接状态条与断线只读态：把传输层的连接状态落成界面
 * 加载序 4/7（common.js → 本文件 → popup-audio.js → popup-devices.js → popup.js）
 * 提供：无全局名（顶层 IIFE，只在 LAN 运行时登记状态监听）
 * 依赖：lan-transport.js 的 window.isLanRuntime / lanSetStateListener / lanReconnect，
 *       i18n.js 的 t()（换文案要过语言包，✗ 不得内联中文）*/
(() => {
  // ✓ 判据：本机 webview 里本文件一行都不执行——状态条是局域网侧的产物，
  //   原生窗口掉线由进程自己负责，不存在「远端页面连不上主机」这档。
  // 依据：判据问 `window.isLanRuntime()`（口径唯一实现点在 lan-transport.js），
  //   本文件不判 `__TAURI__`；popup.html 两态共用一份文档，节点在原生态同样存在但永不 `.show`。
  if (!window.isLanRuntime || !window.isLanRuntime()) return;

  // ── 宿主节点 ────────────────────────────────────────────
  // ✓ 判据：状态条三枚节点由 popup.html 静态给出，本文件只取不建。
  // 依据：lan.css 的 `.lan-status-bar` / `.show` / `--offline` / `.lan-status-bar button` 四族规则
  //   已在 lan.css 备好，宿主就是这一支节点；结构挪进脚本会让样式与结构分两处。
  // ⚠ id 不复用登录页的 lan-form / lan-code / lan-submit / lan-error——两页不共用文档，
  //   但同名会让按 id 定位的验收脚本串页。
  const bar = document.getElementById("lan-status-bar");
  const label = document.getElementById("lan-status-text");
  const retry = document.getElementById("lan-reconnect");
  if (!bar || !label || !retry) {
    console.error("[lan] status bar nodes missing in popup.html");
    return;
  }

  // ✓ 判据：只读态只加在 `<body>` 上（`.lan-readonly` 是整页类），作用面由 lan.css 限定为
  //   `.connect-btn` / `.mute-btn` 两类按钮。
  // 依据：音量滑块在 LAN 下继续可用（`set_device_volume` / `set_session_volume` 都在远程白名单），
  //   ✗ 不得扩成整页 `pointer-events: none`——那是「断线后连能用的功能一起锁死」。
  function setReadonly(on) {
    document.body.classList.toggle("lan-readonly", on);
  }

  // ✓ 判据：换文案必须同时改 `data-i18n` 与文本。
  // 依据：`applyI18n()` 按 `data-i18n` 的键取词，语言切换事件会再跑一次它；只改文本
  //   就会被下一次 `applyI18n` 用旧键的文案盖回去。
  function setLabel(key) {
    if (label.dataset.i18n === key) return;
    label.dataset.i18n = key;
    label.textContent = t(key);
  }

  // ⚠ `connecting` 不动视觉：首屏它本就不显示（节点无 `.show`），手动重连途中要让状态条
  //   和「重连」按钮留在原地，否则失败一次就闪一下空白。
  function render(next) {
    if (next === "ready") {
      bar.classList.remove("show", "lan-status-bar--offline");
      setReadonly(false);
      return;
    }
    if (next === "mismatch") {
      setLabel("popup.lan.mismatch");
      bar.classList.add("show");
      bar.classList.remove("lan-status-bar--offline");
      setReadonly(true);
      return;
    }
    if (next === "offline") {
      setLabel("popup.lan.offline");
      bar.classList.add("show", "lan-status-bar--offline");
      setReadonly(true);
    }
  }

  // ✓ 判据：重连走传输层的入口，✗ 不得 `location.reload()`——文档本身由主机下发，
  //   主机没起来时刷新会把页面换成浏览器的错误页，连状态条都不剩。
  retry.addEventListener("click", () => window.lanReconnect());

  // 登记即回灌当前状态（判据见 lan-transport.js 的 lanSetStateListener）。
  window.lanSetStateListener(render);
})();
