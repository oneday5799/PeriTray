/**
 * i18n 前端地基验收 —— 在**真实进程**里跑通「取包 → t() → DOM」全链
 *
 * 运行：
 *   node tools/local/verify-i18n.mjs                # 对已在跑的 CDP 实例跑断言
 *   node tools/local/verify-i18n.mjs --lang en-US   # 已把 config 的 language 改成
 *                                                   # en-US 并重启后再跑一次
 *   node tools/local/verify-i18n.mjs --start        # 脚本自己起 dev（等 CDP 就绪）
 *
 * 前置（`--start` 之外）：应用以 `PM_DEV_CDP_PORT=1 PM_DEV_OPEN_SETTINGS=1` 启动，
 *   判据见 windows.rs 的 browser_args 与 main.rs 的 dev 开关；通道复用
 *   `tools/cdp-eval.mjs`（target 按 url/title 子串匹配）。
 *
 * ── 判据口径 ──────────────────────────────────────────────────
 * ✓ 期望值一律现读 `src-tauri/locales/*.json`，与二进制内嵌的那份是两个来源。
 * ✗ 不调 `t()` / `get_locale_pack` 重算——判据调生产函数只验「函数自洽」，
 *   验不出「二进制里内嵌的是哪一份包」。
 * ✓ 区分度靠两条独立证据：`settings.btn.minimize` 在 HTML 里**没有**静态中文
 *   （属性通道不留首帧原文）⇒ 任意语言下取到非 null 都只能来自语言包；
 *   `settings.title` 保留中文原文当首帧占位 ⇒ 只有 en-US 那次跑才能区分
 *   「翻译过」与「什么都没做」，故 `--lang en-US` 这一遍不是可选项。
 * ✓ 替换数必须等于标记数，且标记数必须 >0（否则等式在零标记时恒真）。
 * ✓ 断言必须**按形态**说话：Win11（build ≥ 22000）默认走原生标题栏 ⇒ URL 带 `?ntb`
 *   ⇒ settings.js 整块移除 `.settings-title-bar`，挂在标题栏里的宿主随之消失。
 * ✓ 标题栏专属宿主走**条件断言**：原生标题栏形态下标 `SKIP（宿主不在）`，
 *   ✗ 不得把宿主缺席当 PASS，也不得靠 dev 开关换形态来让断言变绿。
 * ✓ 稳定宿主（侧栏导航标签 + 信息条关闭按钮）不在 `.settings-title-bar` 内，
 *   两种形态下都必须 PASS —— 「标记数 >0」由此在用户默认形态下也成立。
 * ✗ 不写死标记条数：后续翻译批次会往同页加标记，写死会让本脚本在下一批落地后假红。
 * ✓ `--inject` 不是可选装饰：它把「漏掉一条属性通道」的破损函数在页面里现搭一遍，
 *   证明上一条判据**真的会红**，而不是恒真式。
 */
import { execFileSync, spawn } from "node:child_process";
import fs from "node:fs";
import path from "node:path";

const ROOT = path.resolve(import.meta.dirname, "..", "..");
const CDP_TOOL = path.join(ROOT, "tools", "cdp-eval.mjs");
const PORT = process.env.CDP_PORT || "9222";
const MARKERS = "[data-i18n],[data-i18n-placeholder],[data-i18n-aria-label]";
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

function buildCases(locale, expectTitle, ntb) {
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
      name: "标记数",
      expr: `document.querySelectorAll("${MARKERS}").length`,
      want: 0,
      note: "期望 0 是**现状**不是缺陷：popup.html 的标记属弹窗翻译批次",
    },
    { page: "popup", name: "替换数", expr: "applyI18n()", want: 0, note: "零标记 ⇒ 恒 0，替换链由 settings 侧的 S5 钉住" },
    { page: "popup", name: "是否存在可替换标记", expr: `document.querySelectorAll("${MARKERS}").length > 0`, want: false, note: "弹窗翻译落地后此行自动翻成 true，当失败清单用" },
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
      name: "aria-label 通道·稳定宿主",
      expr: 'document.getElementById("infobar-close").getAttribute("aria-label")',
      want: p["common.close"],
      note: "HTML 不留静态 aria-label ⇒ 非 null 只能来自语言包；宿主在 tab 页内，两种形态都在",
    },
    {
      page: "settings",
      name: "textContent 通道·稳定宿主",
      expr: `document.querySelector('[data-i18n="settings.nav.device"]').textContent`,
      want: p["settings.nav.device"],
      note: "侧栏导航标签不在 .settings-title-bar 内；zh 下与首帧原文同值，区分度靠 --lang en-US 遍",
    },
    {
      page: "settings",
      name: "aria-label 通道·标题栏",
      expr: 'document.getElementById("btn-titlebar-min").getAttribute("aria-label")',
      want: p["settings.btn.minimize"],
      only: "frameless",
      note: "HTML 无静态中文 ⇒ 非 null 只能来自语言包（两种语言下都有区分度）",
    },
    {
      page: "settings",
      name: "textContent 通道·标题栏",
      expr: 'document.querySelector(".settings-title-text").textContent',
      want: expectTitle,
      only: "frameless",
      note: locale === "en-US" ? "en 下与首帧原文不同 ⇒ 真正区分「翻译过」" : "zh 下与首帧原文同值 ⇒ 无区分度，必须再跑 --lang en-US",
    },
    {
      page: "settings",
      name: "替换数 == 标记数 且 > 0",
      expr: `(() => { const m = document.querySelectorAll("${MARKERS}").length;`
        + " const n = applyI18n(); return n === m && m > 0 ? \"OK n=\" + n + \" m=\" + m : \"NG n=\" + n + \" m=\" + m; })()",
      want: /^OK n=\d+ m=\d+$/,
      note: "漏任一属性通道立刻不等",
    },
    {
      page: "settings",
      name: "html lang 已写回",
      expr: "document.documentElement.getAttribute(\"lang\")",
      want: locale,
      note: locale === "en-US" ? "en 下证明是 i18nLoad 写的" : "HTML 静态就是 zh-CN ⇒ 仅 en 那遍有区分度",
    },
  ];
}

/** 破损替身：只处理 textContent 与 placeholder，故意漏掉 aria-label 通道。 */
const INJECT_DROP_ARIA = `(() => {
  const m = document.querySelectorAll("${MARKERS}").length;
  let n = 0;
  document.querySelectorAll("[data-i18n]").forEach((e) => { e.textContent = t(e.dataset.i18n); n += 1; });
  document.querySelectorAll("[data-i18n-placeholder]").forEach((e) => { e.placeholder = t(e.dataset.i18nPlaceholder); n += 1; });
  return n === m && m > 0 ? "UNDETECTED n=" + n + " m=" + m : "DETECTED n=" + n + " m=" + m;
})()`;

function verdict(name, got, want) {
  if (want instanceof RegExp) return want.test(String(got)) ? "PASS" : "FAIL";
  return String(got) === String(want) ? "PASS" : "FAIL";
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
  const expectTitle = packs[locale]["settings.title"];
  const search = String(evalInPage("settings", "location.search") ?? "");
  const ntb = new URLSearchParams(search).has("ntb");
  const cases = buildCases(locale, expectTitle, ntb);

  console.log(`\n[verify-i18n] 实例语言 = ${locale}（期望值取自 src-tauri/locales/${locale}.json）`);
  console.log(`[verify-i18n] 标题栏形态 = ${ntb ? "原生（?ntb ⇒ 自绘标题栏整块移除）" : "自绘无框"}`
    + `，location.search = ${JSON.stringify(search)}\n`);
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
    const r = verdict(c.name, got, c.want);
    if (r === "FAIL") fail += 1;
    const wantTxt = c.want instanceof RegExp ? c.want.source : JSON.stringify(c.want);
    console.log(`${c.page.padEnd(9)} ${c.name.padEnd(25)} ${String(wantTxt).padEnd(31)} ${String(JSON.stringify(got)).padEnd(31)} ${r}`);
  }
  if (inject === "drop-aria") {
    const got = evalInPage("settings", INJECT_DROP_ARIA);
    const ok = String(got).startsWith("DETECTED");
    if (!ok) fail += 1;
    console.log(`${"settings".padEnd(9)} ${"注入：漏 aria 通道".padEnd(25)} ${"DETECTED …".padEnd(31)} ${String(JSON.stringify(got)).padEnd(31)} ${ok ? "PASS" : "FAIL"}`);
  }
  console.log("─".repeat(100));
  const m = countMarkers("settings");
  console.log(`[verify-i18n] settings 标记数 = ${m}，popup 标记数 = ${countMarkers("popup")}`);
  if (locale === "zh-CN") {
    console.log("[verify-i18n] ⚠ zh-CN 这一遍里两条 textContent 与 lang 与首帧原文同值，**不构成**"
      + "「语言包驱动界面」的证据；两条 aria-label 无静态原文，在 zh 下已构成区分。"
      + "仍须把 config 的 language 改成 en-US 重启后再跑 --lang en-US。");
  }
  console.log(fail === 0
    ? `[verify-i18n] 通过（${cases.length - skip}${inject ? " + 注入" : ""} 条，`
      + `跳过 ${skip} 条标题栏宿主，注入项：${inject || "未跑"}）`
    : `[verify-i18n] ✗ ${fail} 条不通过（跳过 ${skip} 条标题栏宿主）`);
  process.exit(fail === 0 ? 0 : 1);
}

main();
