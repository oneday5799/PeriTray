/**
 * i18n 前端地基验收 —— 在**真实进程**里跑通「取包 → t() → DOM」全链
 *
 * 运行：
 *   node tools/local/verify-i18n.mjs                # 对已在跑的 CDP 实例跑断言
 *   node tools/local/verify-i18n.mjs --lang en-US   # 已把 config 的 language 改成
 *                                                   # en-US 并重启后再跑一次
 *   node tools/local/verify-i18n.mjs --start        # 脚本自己起 dev（等 CDP 就绪）
 *   node tools/local/verify-i18n.mjs --inject=both  # drop-aria / drop-placeholder / both
 *
 * 前置（`--start` 之外）：应用以 `PM_DEV_CDP_PORT=1 PM_DEV_OPEN_SETTINGS=1` 启动，
 *   判据见 windows.rs 的 browser_args 与 main.rs 的 dev 开关；通道复用
 *   `tools/cdp-eval.mjs`（target 按 url/title 子串匹配）。
 *
 * ── 判据口径 ──────────────────────────────────────────────────
 * ✓ 期望值一律现读 `src-tauri/locales/*.json`，与二进制内嵌的那份是两个来源。
 * ✗ 不调 `t()` / `get_locale_pack` 重算——判据调生产函数只验「函数自洽」，
 *   验不出「二进制里内嵌的是哪一份包」。
 * ✓ 三条通道各一条**哨兵抹除**断言：把该通道宿主的现值写成哨兵串 → 跑生产
 *   `applyI18n()` → 读回必须等于包里的值。哨兵是外来串，任何「没替换」都直接显形，
 *   故 zh 遍同样有区分度（HTML 首帧原文与哨兵不同）。
 * ✓ 该通道**零宿主**时用游离节点探分支：造 `<div>` 装一个 `<input data-i18n-placeholder>`
 *   → `applyI18n(div)` → 读回 → 丢弃。
 *   ✓ root 必须是**容器**而非带标记的那个元素本身：`querySelectorAll` 只匹配后代，
 *   传 `applyI18n(probe)` 时探针永远匹配不到自己 ⇒ 判据假红（实测：换成外层 div 才取到包值）。
 * ✗ 不钉聚合等式「替换数 == 标记数」：`applyI18n()` 的 n 按**通道访问次数**计、
 *   m 按**元素个数**计，一个元素同时挂两条标记（输入框 + placeholder + aria-label）
 *   就会 n > m ⇒ 正确代码被判红。聚合值只打印、不断言。
 * ✓ 断言必须**按形态**说话：Win11（build ≥ 22000）默认走原生标题栏 ⇒ URL 带 `?ntb`
 *   ⇒ settings.js 整块移除 `.settings-title-bar`，挂在标题栏里的宿主随之消失。
 * ✓ 标题栏专属宿主走**条件断言**：原生标题栏形态下标 `SKIP（宿主不在）`，
 *   ✗ 不得把宿主缺席当 PASS，也不得靠 dev 开关换形态来让断言变绿。
 * ✓ 稳定宿主（侧栏导航标签 + 信息条关闭按钮）不在 `.settings-title-bar` 内，
 *   两种形态下都必须 PASS —— 「标记数 > 0」由此在用户默认形态下也成立。
 * ✓ 标记条数：settings 侧只断「> 0」不写死数字（后续翻译批次会往同页加标记，
 *   写死会让本脚本在下一批落地后假红）；popup 侧**故意**钉 0 —— 弹窗翻译批次
 *   一落地这两行就翻红，那是给下一个任务的失败清单，不是回归。
 * ✓ `--inject` 不是可选装饰：它把「漏掉某条通道」的破损替换函数在页面里现搭一遍，
 *   同形地喂哨兵、同形地读回，证明上一条判据**真的会红**而不是恒真式。
 * ✓ 注入表达式末尾再跑一次生产 `applyI18n()` 复位，并断言复位后的值等于包值
 *   ——「破损版不等 + 生产版相等」两头都成立才算 DETECTED，只写前者会放过恒真。
 */
import { execFileSync, spawn } from "node:child_process";
import fs from "node:fs";
import path from "node:path";

const ROOT = path.resolve(import.meta.dirname, "..", "..");
const CDP_TOOL = path.join(ROOT, "tools", "cdp-eval.mjs");
const PORT = process.env.CDP_PORT || "9222";
const MARKERS = "[data-i18n],[data-i18n-placeholder],[data-i18n-aria-label]";
// ✓ 哨兵串只走 ASCII：表达式经进程 argv 传给 WebView，非 ASCII 在 Windows 上多一层
//   代码页转换的失败面；判据要的是「与包值和首帧原文都不同」，不需要好看。
const SENTINEL = "@@NONE@@";
// ⚠ placeholder 通道本页零宿主，探针借 app.name 键（两包都有、值互不相同）。
const PROBE_KEY = "app.name";
const argLang = (() => {
  const i = process.argv.indexOf("--lang");
  return i > 0 ? process.argv[i + 1] : null;
})();
const wantStart = process.argv.includes("--start");
const inject = (() => {
  const a = process.argv.find((x) => x.startsWith("--inject="));
  return a ? a.slice("--inject=".length) : null;
})();

const packs = {};
for (const code of ["zh-CN", "en-US"]) {
  packs[code] = JSON.parse(fs.readFileSync(path.join(ROOT, "src-tauri", "locales", `${code}.json`), "utf-8"));
}

async function portUp() {
  try {
    const res = await fetch(`http://127.0.0.1:${PORT}/json`);
    return res.ok;
  } catch {
    return false;
  }
}

/** 起一个带 CDP 的调试实例（✗ 不等价于「用户环境」，只是让断言有处可跑）。 */
async function startDev(waitSec) {
  const child = spawn("npm", ["run", "tauri", "dev"], {
    cwd: ROOT,
    detached: true,
    stdio: "ignore",
    env: { ...process.env, PM_DEV_CDP_PORT: "1", PM_DEV_OPEN_SETTINGS: "1" },
    shell: process.platform === "win32",
  });
  child.unref();
  for (let i = 0; i < waitSec; i++) {
    if (await portUp()) return true;
    await new Promise((r) => setTimeout(r, 1000));
  }
  return false;
}

/** 走 cdp-eval.mjs 求值：布尔/数字还原成原生类型，其余按字符串比。 */
function evalInPage(page, expr) {
  const out = execFileSync(process.execPath, [CDP_TOOL, page, expr], {
    cwd: ROOT,
    encoding: "utf8",
    stdio: ["ignore", "pipe", "pipe"],
  });
  const s = out.replace(/\r?\n+$/, "");
  if (s === "true") return true;
  if (s === "false") return false;
  if (s === "undefined" || s === "null") return null;
  if (/^-?\d+(\.\d+)?$/.test(s)) return Number(s);
  return s;
}

/** 取一个「只数标记、不写死数量」的表达式：把标记数注入到后续断言里。 */
const countMarkers = (page) => evalInPage(page, `document.querySelectorAll("${MARKERS}").length`);

/** 哨兵抹除表达式（正向通道判据的唯一实现点）。
 *  ✓ aria-label 走 setAttribute/getAttribute，textContent 与 placeholder 走同名属性。 */
function eraseExpr(host, channel) {
  const sent = JSON.stringify(SENTINEL);
  const write = channel === "aria-label" ? `el.setAttribute("aria-label", ${sent});` : `el.${channel} = ${sent};`;
  const read = channel === "aria-label" ? "el.getAttribute(\"aria-label\")" : `el.${channel}`;
  return `(() => { const el = ${host}; if (!el) return "NO HOST"; ${write} applyI18n(); return ${read}; })()`;
}

/** placeholder 通道本页零宿主 ⇒ 用游离容器探这一条分支（探完即弃，不给页面留标记）。 */
const PROBE_ERASE = `(() => {
  const root = document.createElement("div");
  const el = document.createElement("input");
  el.dataset.i18nPlaceholder = ${JSON.stringify(PROBE_KEY)};
  el.placeholder = ${JSON.stringify(SENTINEL)};
  root.appendChild(el);
  applyI18n(root);
  const got = el.placeholder;
  root.remove();
  return got;
})()`;

/** 聚合值：只打印不断言（n 按通道访问计、m 按元素计，同一元素多标记时 n > m 是正常的）。 */
const AGGREGATE = `(() => { const n = applyI18n(); const m = document.querySelectorAll("${MARKERS}").length; return "n=" + n + " m=" + m; })()`;

/** 破损替身：漏掉一条通道，同形地喂哨兵 / 同形地读回，末尾用生产函数复位。
 *  ✓ 返回「破损值|复位值」两段——复位段证明探针形状本身有效（否则「不等」是恒真）。 */
function brokenInjector(channels) {
  const handlers = {
    text: 'root.querySelectorAll("[data-i18n]").forEach((e) => { e.textContent = t(e.dataset.i18n); });',
    placeholder: 'root.querySelectorAll("[data-i18n-placeholder]").forEach((e) => { e.placeholder = t(e.dataset.i18nPlaceholder); });',
    aria: 'root.querySelectorAll("[data-i18n-aria-label]").forEach((e) => { e.setAttribute("aria-label", t(e.dataset.i18nAriaLabel)); });',
  };
  return `(() => {
  const root = document.createElement("div");
  const el = document.createElement(${JSON.stringify(channels.probeTag)});
  ${channels.setup}
  root.appendChild(el);
  ${channels.kept.map((k) => handlers[k]).join("\n  ")}
  const broken = ${channels.read};
  applyI18n(root);
  const restored = ${channels.read};
  root.remove();
  return broken + "|" + restored;
})()`;
}

const INJECTS = {
  "drop-aria": {
    name: "注入：漏 aria 通道",
    key: "common.close",
    expr: brokenInjector({
      probeTag: "button",
      setup: 'el.dataset.i18nAriaLabel = "common.close";\n  el.setAttribute("aria-label", ' + JSON.stringify(SENTINEL) + ");",
      kept: ["text", "placeholder"],
      read: "el.getAttribute(\"aria-label\")",
    }),
  },
  "drop-placeholder": {
    name: "注入：漏 placeholder 通道",
    key: PROBE_KEY,
    expr: brokenInjector({
      probeTag: "input",
      setup: 'el.dataset.i18nPlaceholder = ' + JSON.stringify(PROBE_KEY) + ";\n  el.placeholder = " + JSON.stringify(SENTINEL) + ";",
      kept: ["text", "aria"],
      read: "el.placeholder",
    }),
  },
};

function buildCases(locale, ntb) {
  const p = packs[locale];
  return [
    {
      page: "popup",
      name: "六个全局符号已在运行时可见",
      expr: 'typeof i18nLoad === "function" && typeof t === "function" && typeof tf === "function"'
        + ' && typeof applyI18n === "function" && typeof i18nLocale === "function" && typeof i18nReady === "function"',
      want: true,
      note: "闸门全绿 ≠ 运行时可见（AGENTS「开发与调试」）",
    },
    { page: "popup", name: "语言包已取到", expr: "i18nReady()", want: true, note: "" },
    { page: "popup", name: "当前语言码", expr: "i18nLocale()", want: locale, note: "与后端 Config.language 同源" },
    {
      page: "popup",
      name: "标记数（故意钉 0）",
      expr: `document.querySelectorAll("${MARKERS}").length`,
      want: 0,
      note: "弹窗翻译批次落地即翻红 ⇒ 那是给下一个任务的失败清单，不是回归",
    },
    { page: "popup", name: "是否存在可替换标记", expr: `document.querySelectorAll("${MARKERS}").length > 0`, want: false, note: "同上：钉 true 等于把后续批次判红" },
    { page: "settings", name: "语言包已取到", expr: "i18nReady()", want: true, note: "" },
    { page: "settings", name: "当前语言码", expr: "i18nLocale()", want: locale, note: "" },
    {
      page: "settings",
      name: "标题栏宿主在位（形态自证）",
      expr: '!!document.querySelector(".settings-title-bar")',
      want: !ntb,
      note: "取值必须与 location.search 里的 ntb 相反 ⇒ 形态判定不是猜的",
    },
    {
      page: "settings",
      name: "textContent 通道·哨兵抹除",
      expr: eraseExpr(`document.querySelector("[data-i18n='settings.nav.device']")`, "textContent"),
      want: p["settings.nav.device"],
      note: "哨兵是外来串 ⇒ zh 遍同样能区分「替换过」与「没动」",
    },
    {
      page: "settings",
      name: "aria-label 通道·哨兵抹除",
      expr: eraseExpr('document.getElementById("infobar-close")', "aria-label"),
      want: p["common.close"],
      note: "宿主是信息条关闭按钮，两种标题栏形态都在",
    },
    {
      page: "settings",
      name: "placeholder 通道·游离探针",
      expr: PROBE_ERASE,
      want: p[PROBE_KEY],
      note: "本页零 placeholder 宿主 ⇒ 造 div+input 游离节点探这一条分支，探完丢弃",
    },
    {
      page: "settings",
      name: "aria-label 通道·标题栏",
      expr: eraseExpr('document.getElementById("btn-titlebar-min")', "aria-label"),
      want: p["settings.btn.minimize"],
      only: "frameless",
      note: "首帧原文与哨兵不同 ⇒ 非哨兵只能来自语言包",
    },
    {
      page: "settings",
      name: "textContent 通道·标题栏",
      expr: eraseExpr('document.querySelector(".settings-title-text")', "textContent"),
      want: p["settings.title"],
      only: "frameless",
      note: locale === "en-US" ? "en 下与首帧原文不同 ⇒ 真正区分「翻译过」" : "哨兵抹除后 zh 也有区分度",
    },
    {
      page: "settings",
      name: "标记数 > 0（宿主在位）",
      expr: `document.querySelectorAll("${MARKERS}").length > 0`,
      want: true,
      note: "通道断言的宿主前提；✗ 不钉具体条数，后续批次加标记不会假红",
    },
    {
      page: "settings",
      name: "html lang 已写回",
      expr: "document.documentElement.getAttribute(\"lang\")",
      want: locale,
      note: locale === "en-US" ? "en 下证明是 i18nLoad 写的" : "HTML 静态就是 zh-CN ⇒ 仅 en 那遍有区分度",
    },
    {
      page: "settings",
      name: "聚合替换数 / 标记数",
      expr: AGGREGATE,
      want: /^n=\d+ m=\d+$/,
      info: true,
      note: "n 按通道访问计、m 按元素计 ⇒ 同一元素多标记时 n > m 属正常，只打印",
    },
  ];
}

function verdict(name, got, want) {
  if (want instanceof RegExp) return want.test(String(got)) ? "PASS" : "FAIL";
  return String(got) === String(want) ? "PASS" : "FAIL";
}

/** 注入项判定：破损段必须 ≠ 包值（判据咬住），复位段必须 == 包值（探针形状有效）。 */
function injectionVerdict(raw, want) {
  const s = String(raw);
  if (!s.includes("|")) return { text: `UNDETECTED 无返回 ${JSON.stringify(s)}`, ok: false };
  const [broken, restored] = s.split("|");
  const bit = broken !== String(want);
  const fit = restored === String(want);
  const ok = bit && fit;
  const text = ok
    ? `DETECTED 破损=${JSON.stringify(broken)} / 复位=${JSON.stringify(restored)}`
    : `${bit ? "复位段未通过" : "注入未被判红"} 破损=${JSON.stringify(broken)} 复位=${JSON.stringify(restored)} 期望=${JSON.stringify(want)}`;
  return { text, ok };
}

async function main() {
  if (wantStart && !(await portUp())) {
    console.log(`[verify-i18n] CDP ${PORT} 未就绪，起 dev（最多等 420s）…`);
    if (!(await startDev(420))) {
      console.log("[verify-i18n] ✗ 起 dev 后仍连不上 CDP：手动跑 "
        + "`PM_DEV_CDP_PORT=1 PM_DEV_OPEN_SETTINGS=1 npm run tauri dev`");
      process.exit(2);
    }
  }
  if (!(await portUp())) {
    console.log(`[verify-i18n] ✗ 连不上 CDP ${PORT}。前置：`
      + " `PM_DEV_CDP_PORT=1 PM_DEV_OPEN_SETTINGS=1 npm run tauri dev`（或加 --start）");
    process.exit(2);
  }

  const observed = evalInPage("settings", "i18nLocale()");
  const ready = evalInPage("settings", "i18nReady()");
  if (!ready) {
    console.log("[verify-i18n] ✗ settings 页 i18nReady() 为假：语言包没取到，断言无从谈起");
    process.exit(1);
  }
  if (argLang && argLang !== observed) {
    console.log(`[verify-i18n] ✗ --lang ${argLang} 与实例实际语言 ${observed} 不符（配置没改或没重启）`);
    process.exit(1);
  }
  const locale = observed;
  if (!packs[locale]) {
    console.log(`[verify-i18n] ✗ 语言码 ${locale} 没有对应的本地包`);
    process.exit(1);
  }
  const search = String(evalInPage("settings", "location.search") ?? "");
  const ntb = new URLSearchParams(search).has("ntb");
  const cases = buildCases(locale, ntb);
  const injectNames = inject === "both" ? Object.keys(INJECTS) : inject ? [inject] : [];
  const unknownInject = injectNames.filter((x) => !INJECTS[x]);
  if (unknownInject.length) {
    console.log(`[verify-i18n] ✗ --inject 取值不识别：${JSON.stringify(unknownInject)}（可选 ${Object.keys(INJECTS).join(" / ")} / both）`);
    process.exit(2);
  }

  console.log(`\n[verify-i18n] 实例语言 = ${locale}（期望值取自 src-tauri/locales/${locale}.json）`);
  console.log(`[verify-i18n] 标题栏形态 = ${ntb ? "原生（?ntb ⇒ 自绘标题栏整块移除）" : "自绘无框"}`
    + `，location.search = ${JSON.stringify(search)}，哨兵 = ${JSON.stringify(SENTINEL)}\n`);
  console.log("页面      判据                        期望                              实得                              结果");
  console.log("─".repeat(100));
  let fail = 0;
  let skip = 0;
  for (const c of cases) {
    if (c.only === "frameless" && ntb) {
      skip += 1;
      console.log(`${c.page.padEnd(9)} ${c.name.padEnd(25)} ${"宿主不在".padEnd(33)} ${"".padEnd(33)} SKIP`);
      continue;
    }
    let got;
    try {
      got = evalInPage(c.page, c.expr);
    } catch (e) {
      got = `ERR ${String(e.message).split("\n")[0].slice(0, 28)}`;
    }
    const wantTxt = c.want instanceof RegExp ? c.want.source : JSON.stringify(c.want);
    if (c.info) {
      console.log(`${c.page.padEnd(9)} ${c.name.padEnd(25)} ${String(wantTxt).padEnd(31)} ${String(JSON.stringify(got)).padEnd(31)} INFO`);
      continue;
    }
    const r = verdict(c.name, got, c.want);
    if (r === "FAIL") fail += 1;
    console.log(`${c.page.padEnd(9)} ${c.name.padEnd(25)} ${String(wantTxt).padEnd(31)} ${String(JSON.stringify(got)).padEnd(31)} ${r}`);
  }
  for (const name of injectNames) {
    const inj = INJECTS[name];
    let raw;
    try {
      raw = evalInPage("settings", inj.expr);
    } catch (e) {
      raw = `ERR ${String(e.message).split("\n")[0].slice(0, 28)}`;
    }
    const v = injectionVerdict(raw, packs[locale][inj.key]);
    if (!v.ok) fail += 1;
    console.log(`${"settings".padEnd(9)} ${inj.name.padEnd(25)} ${("!= 包值 且复位 == 包值").padEnd(31)} ${v.text.padEnd(31)} ${v.ok ? "PASS" : "FAIL"}`);
  }
  console.log("─".repeat(100));
  const m = countMarkers("settings");
  console.log(`[verify-i18n] settings 标记数 = ${m}，popup 标记数 = ${countMarkers("popup")}`);
  if (locale === "zh-CN") {
    console.log("[verify-i18n] ⚠ 哨兵抹除下 zh 遍也有区分度（首帧原文 ≠ 哨兵），但它验不出"
      + "「后端按 language 发了不同包」——那一条只有 --lang en-US 遍能证，仍须再跑一遍。");
  }
  console.log(fail === 0
    ? `[verify-i18n] 通过（${cases.filter((c) => !c.info).length - skip}${injectNames.length ? " + 注入 " + injectNames.length : ""} 条，`
      + `跳过 ${skip} 条标题栏宿主，聚合值仅打印，注入项：${injectNames.join(",") || "未跑"}）`
    : `[verify-i18n] ✗ ${fail} 条不通过（跳过 ${skip} 条标题栏宿主）`);
  process.exit(fail === 0 ? 0 : 1);
}

main();
