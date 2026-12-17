/* lan-login.js — 登录壳的唯一脚本：取引导载荷落文案、提交访问码换会话、按状态码分流失败提示
 * 加载序 2/2（login.html：i18n.js → 本文件）
 * 依赖：i18n.js 的 t() 与 applyI18n()（✗ 不加载 common.js——本页没有 Tauri 运行时）
 * 提供：无全局名（顶层 IIFE 自挂监听，状态只在本文件内流转）
 * ✓ 判据：主题口径的唯一实现点是 common.js 的 applyThemeMode，本壳不加载它 ⇒ 恒浅色，这是有意的。
 * ✗ 不得在本文件另写一份 matchMedia 深浅判定（那是第二个主题口径），也不得为深色把 common.js
 *   引进登录页——它会连带触发 set_window_theme 一整套本机窗口动作。
 * 依据：common.js:105-119 实测，默认 `themeMode = "follow_system"`、深浅由
 *   matchMedia("(prefers-color-scheme: dark)") 现算、`data-theme` 也在同一函数里落 ⇒ 主机若设了
 *   强制 light/dark，本文件另算一份就会与主机设定相反。*/
(() => {
  // ── 端点与档位 ──────────────────────────────────────────
  const BOOTSTRAP_URL = "/api/v1/bootstrap";
  const SESSION_URL = "/api/v1/session";
  const POPUP_URL = "/popup.html";
  const REQUEST_HEADER = "X-PeriTray-Request";
  const REQUEST_HEADER_VALUE = "1";
  // ✓ 判据：429 之后按整窗禁用提交，到点自动放开。
  // 依据：认证预算「每来源 IP 一个窗口 5 次」取自 `model::Limits::PER_IP_ATTEMPTS` 与
  //   `model::Limits::WINDOW_MS` = 60_000，而 429 响应**没有** Retry-After ⇒ 剩余秒数不可知，
  //   整窗 60 秒是最短的可辩护等待。
  // ✗ 不得写比窗口更短的定时器（用户照撞墙），也不得「禁用直到某次成功」——成功入口正是
  //   被禁的那枚按钮，那是死锁。
  const RATE_LOCK_MS = 60000;

  // ✓ 判据：登录页没有命令通道，`getInvoke` 在这里恒 null——它是给 i18n.js 的那条探测用的。
  // 依据：i18n.js 只在 `i18nLoad()` 被调用时才取 `getInvoke`，而登录页从不调它（整包只走引导
  //   载荷）；`check.mjs` 第 2 类审计按页汇总声明池，✗ 不补这一枚就是「调用了未定义的 getInvoke」。
  // 位置：webview 侧那份在 common.js，两页不共用脚本集 ⇒ 不是同一判据的第二处实现。
  window.getInvoke = () => null;

  const form = document.getElementById("lan-form");
  const input = document.getElementById("lan-code");
  const submit = document.getElementById("lan-submit");
  const errorBox = document.getElementById("lan-error");

  let busy = false;
  let locked = false;

  // ── 呈现 ────────────────────────────────────────────────
  // ⚠ 提示文案一律走 t()：包未落地时它回落成键名本身（漏翻必须显眼）。
  // ✗ 不得在此写中文字面量。
  function showError(key) {
    errorBox.textContent = t(key);
  }

  function clearError() {
    errorBox.textContent = "";
  }

  // ✓ 判据：提交按钮的禁用由「在途 / 限流窗口 / 输入为空」三档并集在这一处算，改任一档都重算整式。
  // 依据：三档的生命周期互不相同（在途随响应结束、窗口随定时器结束、空态随每次输入变化），
  //   逐处直接写 `submit.disabled` 就会出现「放开自己那档时把别档的禁用一起冲掉」。
  function syncSubmit() {
    submit.disabled = busy || locked || !input.value.trim();
  }

  function setBusy(value) {
    busy = value;
    syncSubmit();
  }

  function lockFor(ms) {
    busy = false;
    locked = true;
    syncSubmit();
    setTimeout(() => {
      locked = false;
      // ✓ 解禁即撤提示：那句话描述的是「此刻还在窗口内」，留着就是把过期状态当现况。
      clearError();
      setBusy(false);
    }, ms);
  }

  // ── 文案整包 ────────────────────────────────────────────
  // ✓ 判据：整包文案与 `<html lang>` 的唯一口径在 i18n.js。
  // ✗ 不得在本文件另写一份 strings 缓存或 setAttribute("lang")（两处各写一份必然分叉）。
  // 依据：i18nLoad 那条通道靠 invoke 取包，登录页既无 Tauri 也无会话 ⇒ 只能由引导载荷喂进来，
  //   而引导返回的整包本就是界面词、非机密。
  // ⚠ 这里是能力探测而非直接调用：通道缺席时退回 HTML 里的首帧原文——那是有意的兜底、不是漏翻。
  // ✗ 登录页不判 protocol_version：没有登录档的版本不符文案，判定归 popup 侧的传输层。
  function applyStrings(info) {
    if (typeof window.i18nUsePack !== "function") return;
    window.i18nUsePack({ locale: info.locale, strings: info.strings });
    applyI18n();
  }

  /** 引导载荷：无会话即可取（200），取不到才 null。 */
  async function loadBootstrap() {
    try {
      const resp = await fetch(BOOTSTRAP_URL, { credentials: "same-origin" });
      if (!resp.ok) return null;
      return await resp.json();
    } catch {
      return null;
    }
  }

  // ── 提交 ────────────────────────────────────────────────
  // ✓ 判据：失败只按**状态码**分流，且非 401/400/429 的拒绝与 fetch 抛错同一档。
  // 依据：拒绝腿是空体响应，前端拿不到任何 error.code ⇒ 状态码是唯一可读的事实。
  //   401 = 码不对、400 = 载荷不合法（本前端不该出现，与 401 同句），429 = 触发预算。
  //   403 的 5 条来源腿（peer 取不到 / 网段外 / Host 指纹 / Origin 指纹 / 写侧指纹，
  //   `server.rs:742-773`）都是「请求到了服务却被指纹挡下」，用户可做的动作与
  //   「服务不可达」同一档——回电脑上确认
  //   局域网控制状态；报「码不对」会把人引向翻访问码这个方向，而那里什么都没发生。
  // ✗ 不得读响应 Cookie 判成功：它是 httpOnly，成功判定只看状态码。
  async function submitCode(event) {
    event.preventDefault();
    if (busy || locked) return;
    const code = input.value.trim();
    // ✓ 判据：空输入直接返回，不发请求也不落任何提示。
    // 依据：预算按来源 IP 计次，为一次误触烧掉一格不值；空态由 `syncSubmit` 的禁用表达——
    //   WHATWG HTML §4.10.22.2 的隐式提交在「表单有默认按钮」那一步就 Return，禁用连带挡住回车腿。
    if (!code) return;
    clearError();
    setBusy(true);
    let resp = null;
    try {
      resp = await fetch(SESSION_URL, {
        method: "POST",
        credentials: "same-origin",
        headers: {
          "Content-Type": "application/json",
          [REQUEST_HEADER]: REQUEST_HEADER_VALUE,
        },
        body: JSON.stringify({ code: code }),
      });
    } catch {
      console.warn("[lan-login] session request failed: network layer");
      setBusy(false);
      showError("lan.unreachable");
      return;
    }
    if (resp.ok) {
      // ✓ 跳转在途保持禁用：成功腿不回退 busy，页面换掉前按钮一直是禁用态。
      // ✗ 不得放开按钮让第二次提交与跳转抢同一条会话链。
      location.replace(POPUP_URL);
      return;
    }
    if (resp.status === 429) {
      setBusy(false);
      showError("lan.rate-limited");
      lockFor(RATE_LOCK_MS);
      return;
    }
    setBusy(false);
    showError(resp.status === 401 || resp.status === 400 ? "lan.failed" : "lan.unreachable");
  }

  // ── 入口 ────────────────────────────────────────────────
  form.addEventListener("submit", submitCode);
  input.addEventListener("input", syncSubmit);
  syncSubmit();

  (async () => {
    const info = await loadBootstrap();
    if (!info) {
      // ⚠ 引导失败时连文案都取不到，提示只能是键名（包与载荷同一来源，无第二道兜底）。
      console.warn("[lan-login] bootstrap unavailable");
      showError("lan.unreachable");
      return;
    }
    applyStrings(info);
  })();
})();
