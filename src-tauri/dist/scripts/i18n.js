/* i18n.js — 界面文案装载与替换：向后端取当前语言包、套用 data-i18n 标记、提供 t()/tf()
 * 加载序 1/10（settings）· 1/8（popup）· 1/2（login），必须在 common.js 之前（本页其它脚本的顶层代码都要用 t()）
 * 提供：i18nLoad() / i18nUsePack() / t() / tf() / applyI18n() / i18nLocale() / i18nReady()
 * applyI18n() 只有四条通道：data-i18n（改文本）与 -placeholder / -aria-label / -tip（三条改属性）
 * ✗ 不得新增 data-i18n-html 一类通道：语言包来自外部翻译 PR，把包内值当 HTML 注入
 *   等于给翻译来源开一条 DOM 注入面（与 popup-devices.js 的占位块同口径）
 * 依赖：无（invoke 能力在 i18nLoad() 调用时才经 getInvoke() 取，允许 common.js 后加载）*/
const I18N = { locale: "zh-CN", strings: null, loaded: false };

// ✓ 判据：整包落地的唯一入口——校验 `strings` 是对象、写 `I18N` 三字段、同步 `<html lang>`；
//   包不合形状时返回 false 且一个字段都不改。
// 依据：登录页没有已认证通道，整包只能由引导载荷喂进来（`server.rs` 的 `bootstrap_payload`
//   与 `get_locale_pack` 同源）；把这段在消费端各抄一份，非中文主机上就会出现「文案翻对而 lang 错」。
// 位置：`i18nLoad` 与 `lan-login.js` 的 `applyStrings` 都调本函数，✗ 不得有第三份。
window.i18nUsePack = function (pack) {
  if (!pack || !pack.strings || typeof pack.strings !== "object") return false;
  I18N.locale = pack.locale || I18N.locale;
  I18N.strings = pack.strings;
  I18N.loaded = true;
  document.documentElement.setAttribute("lang", I18N.locale);
  return true;
};

async function i18nLoad(force = false) {
  if (I18N.loaded && !force) return true;
  const invoke = typeof getInvoke === "function" ? getInvoke() : null;
  if (!invoke) {
    console.warn("[i18n] no invoke available: pack not loaded, HTML keeps its original text");
    return false; // 浏览器直开（无 Tauri 运行时）：保持 HTML 原文，不阻塞渲染
  }
  try {
    const pack = await invoke("get_locale_pack");
    if (!window.i18nUsePack(pack)) {
      console.warn("[i18n] get_locale_pack returned no usable pack:", pack);
    }
  } catch (e) {
    console.error("i18n pack load failed:", e);
  }
  return I18N.loaded;
}

// 取文案：占位符按 `{name}` 具名替换。
// ✓ 缺包 / 缺键 / 空值一律回落成 key 原样（`|| key` 不区分这三态）——漏翻必须显眼，
//   ✗ 不得改回空串兜底：空文案在界面上是不可见的，用户与验收都看不见漏翻。
// ⚠ 前端链只有 current → key 两段：`get_locale_pack` 只下发**当前语言**的整包，
//   en-US 那一层在后端 `i18n::lookup_in` 里；跨语言不塌键由 `check-i18n.mjs` 判据 2 保证，
//   取值非空由判据 1 保证——✗ 不得在前端再写一份 en-US 兜底（第二份口径，且永远测不到）。
function t(key, args) {
  let s = (I18N.strings && I18N.strings[key]) || key;
  if (args) {
    for (const [name, value] of Object.entries(args)) {
      s = s.split("{" + name + "}").join(String(value));
    }
  }
  return s;
}

function tf(key, args) {
  return t(key, args);
}

function i18nLocale() {
  return I18N.locale;
}

function i18nReady() {
  return I18N.loaded;
}

// 把 root 子树内所有 data-i18n* 标记落成文本；必须在 bindComboBox 之前跑完，
// 否则组合框会把「未翻译的初始文本」当当前值回填。返回替换节点数（供验收断言 >0）。
// ✓ HTML 里与标记同行的中文原文（文本节点与属性值都算）是**有意的首帧占位**，
//   ✗ 不是冗余、不得删——删文本首帧塌成空节点，删 aria-label 首帧按钮就没有可访问名。
// ✓ 静态值只是首帧与取包失败时的兜底，语言包仍是译文的唯一权威来源：applyI18n() 无条件
//   覆写它，口径见 tools/check-i18n.mjs 判据 6 的「首帧占位」豁免。
// ✓ `data-i18n-tip` 走的是第四条通道「改属性而不改文本」：`[data-tip]` 的提示串由
//   settings.js 在 pointerenter 时读 `el.dataset.tip`，而宿主元素的文本是「?」字形，
//   ✗ 不能套 `data-i18n`（那会把「?」整棵子树覆写成词条）。
//   ✓ 与另两条属性通道同形，键名仍由判据 5 的 `data-i18n*` 模式在册校验。
function applyI18n(root = document) {
  if (!I18N.loaded) return 0;
  let n = 0;
  root.querySelectorAll("[data-i18n]").forEach((el) => { el.textContent = t(el.dataset.i18n); n++; });
  root.querySelectorAll("[data-i18n-placeholder]").forEach((el) => { el.placeholder = t(el.dataset.i18nPlaceholder); n++; });
  root.querySelectorAll("[data-i18n-aria-label]").forEach((el) => { el.setAttribute("aria-label", t(el.dataset.i18nAriaLabel)); n++; });
  root.querySelectorAll("[data-i18n-tip]").forEach((el) => { el.dataset.tip = t(el.dataset.i18nTip); n++; });
  return n;
}
