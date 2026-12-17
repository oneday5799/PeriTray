/* popup-lan.js — popup 页的局域网连接状态条与断线只读态：把传输层的连接状态落成界面
 * 加载序 4/7（common.js → 本文件 → popup-audio.js → popup-devices.js → popup.js）
 * 提供：window.appendLanMenuButton(card, openFn)（卡片右侧菜单按钮的唯一挂载点）
 * 依赖：lan-transport.js 的 window.isLanRuntime / lanSetStateListener / lanReconnect，
 *       common.js 的 hideAllContextMenus，i18n.js 的 t()（换文案要过语言包，✗ 不得内联中文）*/

// ── 卡片菜单按钮（唯一实现点）───────────────────────────
// ✓ 判据：菜单图标逐个 createElementNS 组装，✗ 不拼 innerHTML。
// 依据：局域网响应的 CSP 是 `script-src 'self'`，且 innerHTML 会把字符串当结构解析
//   （同 common.js 的 createChevronIcon，它是纯 createElementNS 形态；createCheckIcon 仍拼了
//   一条 path，✗ 不照抄那一行）。
function makeDotsIcon() {
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("class", "lan-menu-icon");
  svg.setAttribute("width", "16");
  svg.setAttribute("height", "16");
  svg.setAttribute("viewBox", "0 0 16 16");
  svg.setAttribute("fill", "currentColor");
  // ✓ 纯装饰图标必须 aria-hidden，否则辅助技术会在可访问名之外再念一遍无名元素。
  svg.setAttribute("aria-hidden", "true");
  // 三点均分 16 宽（半径 1.5、间距 5）：奇数枚点才能左右对称，边距与间距同为 1.5/5 的整数倍。
  for (const cx of [3, 8, 13]) {
    const dot = document.createElementNS("http://www.w3.org/2000/svg", "circle");
    dot.setAttribute("cx", String(cx));
    dot.setAttribute("cy", "8");
    dot.setAttribute("r", "1.5");
    svg.appendChild(dot);
  }
  return svg;
}

// ✓ 判据：落点只给按钮矩形，出界避让交给菜单自己；✗ 本函数不得再算一遍视口边界。
// 依据：各 show*ContextMenu 定位时统一调 common.js 的 clampMenuPosition（两页共用），
//   在这里重复钳制会出现两套边界口径。
function openAnchoredMenu(btn, openFn) {
  // 卡片会被 reconcileCards 复用，上一轮的菜单可能还挂着 ⇒ 先清再开。
  hideAllContextMenus();
  const r = btn.getBoundingClientRect();
  openFn(r.right, r.top + r.height / 2);
}

// ✓ 判据：本函数是卡片菜单按钮的唯一构造点；非局域网运行时直接返回 null，✗ 桌面不构造节点。
// 依据：运行时判据只在 window.isLanRuntime 一处实现（口径见 lan-transport.js），调用点不得再判。
// 位置：样式在 lan.css 的 `.lan-menu-btn` 一族，幂等守卫靠类名查询 ⇒ 复用卡片不会长出第二枚。
window.appendLanMenuButton = function (card, openFn) {
  if (!window.isLanRuntime || !window.isLanRuntime()) return null;
  const existing = card.querySelector(".lan-menu-btn");
  if (existing) return existing;

  const btn = document.createElement("button");
  btn.type = "button";
  btn.className = "lan-menu-btn";
  // ✓ 可访问名走语言包，且同批留 `data-i18n-aria-label`：换语言后 applyI18n 会重刷整篇文档，
  // 只赋一次 aria-label 会让复用中的卡片停在旧语言的文案上。
  btn.dataset.i18nAriaLabel = "popup.lan.menu-label";
  btn.setAttribute("aria-label", t("popup.lan.menu-label"));
  // ⚠ aria-haspopup 的读者是辅助技术，本仓代码与样式都不取它（与 aria-label 配对才成立）。
  btn.setAttribute("aria-haspopup", "menu");
  btn.appendChild(makeDotsIcon());

  // ✓ 判据：pointerdown / pointerup / click 三条冒泡一律截断。
  // 依据：音频卡的 selectDevice 挂在 card 的 click 上、设备名点击（设为默认）挂在同一棵子树，
  //   document 级 click 又绑着 hideAllContextMenus ⇒ 漏任一条就是「开菜单的同时切了选中项」
  //   或「菜单刚开就被关掉」。
  const stop = (e) => e.stopPropagation();
  btn.addEventListener("pointerdown", stop);
  btn.addEventListener("pointerup", stop);
  btn.addEventListener("click", (e) => {
    e.stopPropagation();
    // preventDefault 兜住浏览器把点击当默认激活的动作；承重的是上面那两句。
    e.preventDefault();
    openAnchoredMenu(btn, openFn);
  });

  // ✓ 判据：有控件行的卡片把按钮接进控件行末尾，没有的才接进卡片本身。
  // 依据：音频设备卡是 `.card.column` 两行布局，直接 append 到卡片会多出第三行把卡片撑高；
  //   改成绝对定位又会压住同一行右端的 28px 静音按钮。接进 `.card-controls` 两种卡片都不变形。
  //   位置：挂载点只在这里决定一次，✗ 调用点不得自备宿主。
  const host = card.querySelector(".card-controls") || card;
  host.appendChild(btn);
  return btn;
};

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
