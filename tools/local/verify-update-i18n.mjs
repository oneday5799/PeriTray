// 差分验收脚本：把某个修订与工作区的「更新检测」块喂**同一批输入**，逐字节比对渲染结果。
// 用途 = 改动 `settings.js` 错误分类/取词后的回归核对（档位顺序、marker 前缀、fallback 措辞
// 三处不变式在 `check-i18n` 与承重注释登记表里都没有锚点：后者 `SCAN_DIRS` 只含
// `src-tauri/src` 与 `tools`，✗ 别把「登记表数字未变」当成 JS 侧判据仍在册的证据）。
// 用法：node tools/local/verify-update-i18n.mjs [--locale zh-CN|en-US] [--rev <git rev>]
// 依赖：仓库根的 `src-tauri/dist/scripts/{settings,i18n}.js` 与 `src-tauri/locales/*.json`；
//       `git` 在 PATH 上（取基线 blob）。不启动应用、不 exec Rust。
import fs from "node:fs";
import path from "node:path";
import { execFileSync } from "node:child_process";
import vm from "node:vm";

// ✓ 仓库根由脚本自身位置推导（本文件在 `tools/local/`），✗ 不写死盘符 —— 换机器即可复跑
const ROOT = path.resolve(path.dirname(new URL(import.meta.url).pathname.replace(/^\/([A-Za-z]:)/, "$1")), "..", "..");
const argv = process.argv.slice(2);
const flag = (name, dflt) => {
  const i = argv.indexOf(name);
  return i >= 0 ? argv[i + 1] : dflt;
};
const locale = flag("--locale", "zh-CN");
const HEAD_REV = flag("--rev", "HEAD");
// ✓ git 参数走 execFileSync 数组形式且先校验形态，✗ 不接受任意字符串（防 shell 元字符）
if (!/^[0-9a-fA-F]{4,40}$|^HEAD$|^@h$/.test(HEAD_REV)) throw new Error(`非法 rev：${HEAD_REV}`);

const NEW_SRC = fs.readFileSync(path.join(ROOT, "src-tauri/dist/scripts/settings.js"), "utf8");
const OLD_SRC = execFileSync("git", ["cat-file", "blob", `${HEAD_REV}:src-tauri/dist/scripts/settings.js`],
  { cwd: ROOT, maxBuffer: 1 << 24 }).toString();
const I18N_SRC = fs.readFileSync(path.join(ROOT, "src-tauri/dist/scripts/i18n.js"), "utf8");
const PACK = JSON.parse(fs.readFileSync(path.join(ROOT, `src-tauri/locales/${locale}.json`), "utf8"));
const OTHER = JSON.parse(fs.readFileSync(
  path.join(ROOT, `src-tauri/locales/${locale === "zh-CN" ? "en-US" : "zh-CN"}.json`), "utf8"));

for (const [label, src] of [["HEAD", OLD_SRC], ["work", NEW_SRC]]) {
  for (const [m] of [["async function runUpdateCheck("], ["\nfunction selectTab("],
    ["const UPDATE_ICONS = {"], ["\n// ═"]]) {
    if (!src.includes(m)) throw new Error(`${label} 版锚点丢失：${JSON.stringify(m)}`);
  }
}
const slice = (src, s, e, label) => src.slice(src.indexOf(s), src.indexOf(e, src.indexOf(s) + 1));
const BLOCKS = [
  ["runUpdateCheck", "async function runUpdateCheck(", "\nfunction selectTab("],
  ["updateViews", "const UPDATE_ICONS = {", "\n// ═"]
];
const parts = { OLD: [], NEW: [] };
for (const [name, s, e] of BLOCKS) {
  parts.OLD.push(`// <<${name}>>\n` + slice(OLD_SRC, s, e));
  parts.NEW.push(`// <<${name}>>\n` + slice(NEW_SRC, s, e));
}

function el(id) {
  return {
    id, textContent: "", innerHTML: "", hidden: false, disabled: false, style: {},
    classList: { add() {}, remove() {}, toggle() {}, contains: () => false },
    getBoundingClientRect: () => ({ top: 100, bottom: 130, left: 400, right: 640, width: 240, height: 30 }),
    offsetWidth: 320, offsetHeight: 180, onclick: null, contains: () => false,
    appendChild() {}, removeChild() {}, focus() {}, select() {}, value: "",
    querySelector: () => null, querySelectorAll: () => [], addEventListener() {}
  };
}

function build(pack, loc) {
  const log = { toasts: [], opened: [] };
  const nodes = new Map();
  const get = (id) => {
    if (!nodes.has(id)) nodes.set(id, el(id));
    return nodes.get(id);
  };
  const sandbox = {
    console, setTimeout: () => 1, clearTimeout: () => {},
    document: {
      getElementById: get,
      createElement: (tag) => ({ tag, style: {}, value: "", focus() {}, select() {} }),
      addEventListener() {}, removeEventListener() {},
      body: { appendChild() {}, removeChild() {} },
      querySelector: () => null, querySelectorAll: () => [],
      documentElement: { setAttribute() {} }, execCommand: () => true
    },
    navigator: { clipboard: { writeText: (s) => { log.copied = s; return Promise.resolve(); } } },
    window: { innerHeight: 900, addEventListener() {}, removeEventListener() {} },
    location: { search: "" },
    config: { include_prerelease: false },
    invoke: async (cmd, args) => {
      log.opened.push([cmd, args && args.url]);
      return cmd === "check_for_update" ? sandbox.__nextStatus : null;
    },
    showToast: (msg, onClick) => { log.toasts.push(msg); log.toastClick = onClick; },
    __nextStatus: null, __PACK: pack, __LOCALE: loc,
    Promise, JSON, String, Number, Array, Object, RegExp, Error, Math, Set, Map, structuredClone
  };
  sandbox.globalThis = sandbox;
  const ctx = vm.createContext(sandbox);
  // 真 i18n.js 装进沙箱后直接把盘上的包塞给 I18N（跳过 invoke 取包，其余逻辑一字不改）
  vm.runInContext(I18N_SRC, ctx, { filename: "i18n.js" });
  vm.runInContext("I18N.strings = __PACK; I18N.loaded = true; I18N.locale = __LOCALE;", ctx);
  return { sandbox, ctx, log, nodes };
}

function load(which) {
  const S = build(PACK, locale);
  vm.runInContext(parts[which].join("\n"), S.ctx, { filename: `settings-${which}.js` });
  return S;
}
const OLD = load("OLD");
const NEW = load("NEW");

// ── 输入语料：后端可能回的每一条错误文本（两包的 error.update.* 全渲染）──
function fill(tpl) {
  const vals = { detail: "12002", size: "4325376", limit: "4194304", msg: "x", name: "y" };
  return tpl.replace(/\{([a-z][a-z0-9_]*)\}/g, (_, k) => vals[k] ?? "1");
}
const ERRORS = [];
for (const [k, v] of Object.entries(PACK)) {
  if (k.startsWith("error.update.")) ERRORS.push([`${locale}/${k}`, fill(v)]);
}
for (const [k, v] of Object.entries(OTHER)) {
  if (k.startsWith("error.update.")) ERRORS.push([`他包/${k}`, fill(v)]);
}
ERRORS.push(
  ["空串", ""],
  ["tokio", "task error: agent gone"],
  ["英文原词", "request timeout while contacting api.github.com"],
  ["下划线标记", "github rate_limited backoff"],
  ["裸码 403", "HTTP 403 Forbidden"],
  ["裸码 404", "HTTP 404 Not Found"],
  ["英文 Store", "Store update request failed: Error(0x80070490)"],
  ["中文 Store", "Store 请求失败: Error(0x80070490)"],
  ["DNS 中文", "DNS 解析失败 (12007)"]
);

const STATUSES = [
  ["update", { status: "update", currentVersion: "1.4.5", latestVersion: "1.5.0", releaseUrl: "https://github.com/oneday5799/PeriTray/releases/tag/v1.5.0", error: "" }],
  ["storeUpdate", { status: "storeUpdate", currentVersion: "1.4.5", latestVersion: "", releaseUrl: "ms-windows-store://pdp/?productid=9PLTSS6S80XJ", error: "" }],
  ["latest", { status: "latest", currentVersion: "1.4.5", latestVersion: "1.4.5", releaseUrl: "https://github.com/oneday5799/PeriTray/releases", error: "" }],
  ["latest-store", { status: "latest", currentVersion: "1.4.5", latestVersion: "1.4.5", releaseUrl: "ms-windows-store://pdp/?productid=9PLTSS6S80XJ", error: "" }]
];

let diffs = 0;
let checked = 0;
const lines = [];
function eq(label, a, b) {
  checked++;
  if (a === b) return;
  diffs++;
  lines.push(`DIFF ${label}\n  OLD ${JSON.stringify(a)}\n  NEW ${JSON.stringify(b)}`);
}
async function runCheck(S, st) {
  S.log.toasts.length = 0;
  S.ctx.__nextStatus = st;
  const p = S.sandbox.runUpdateCheck("about-version-btn");
  const pressed = S.nodes.get("about-version-btn").textContent; // 「检测中」是同步写入
  await p;
  return pressed;
}

// 1) 四种非 error 状态：按钮态 / toast / infobar 三节点逐字节比
for (const [name, st] of STATUSES) {
  const a = await runCheck(OLD, st);
  const b = await runCheck(NEW, st);
  eq(`checking-label[${name}]`, a, b);
  eq(`toast[${name}]`, OLD.log.toasts.join("|"), NEW.log.toasts.join("|"));
  eq(`content[${name}]`, OLD.nodes.get("about-update-content")?.textContent,
    NEW.nodes.get("about-update-content")?.textContent);
  eq(`action[${name}]`, OLD.nodes.get("about-update-action")?.textContent,
    NEW.nodes.get("about-update-action")?.textContent);
  eq(`action.hidden[${name}]`, String(OLD.nodes.get("about-update-action")?.hidden),
    String(NEW.nodes.get("about-update-action")?.hidden));
  eq(`open_url[${name}]`, JSON.stringify(OLD.log.opened), JSON.stringify(NEW.log.opened));
  OLD.log.opened.length = 0;
  NEW.log.opened.length = 0;
}

// 2) error 状态：逐条错误文本比 toast / infobar 正文 / 浮层摘要与详情
for (const [label, err] of ERRORS) {
  const st = { status: "error", currentVersion: "1.4.5", latestVersion: "", releaseUrl: "", error: err };
  await runCheck(OLD, st);
  await runCheck(NEW, st);
  eq(`toast[err:${label}]`, OLD.log.toasts.join("|"), NEW.log.toasts.join("|"));
  eq(`content[err:${label}]`, OLD.nodes.get("about-update-content")?.textContent,
    NEW.nodes.get("about-update-content")?.textContent);
  eq(`action[err:${label}]`, OLD.nodes.get("about-update-action")?.textContent,
    NEW.nodes.get("about-update-action")?.textContent);
  eq(`detail[err:${label}]`, OLD.nodes.get("about-update-error-text")?.textContent,
    NEW.nodes.get("about-update-error-text")?.textContent);
}

// 3) 浮层摘要与详情：全部错误语料 + 三个特殊入参（空 errorText / 带码 / 无码）
const FLYOUT = [...ERRORS.map(([l, t]) => [`fly:${l}`, t]),
  ["空 errorText", ""], ["带码", "请求过于频繁，请稍后再试 (403)"], ["无码", "纯文本错误"]];
for (const [label, txt] of FLYOUT) {
  for (const S of [OLD, NEW]) {
    const sum = S.sandbox.document.getElementById("about-update-error-summary");
    const det = S.sandbox.document.getElementById("about-update-error-text");
    sum.textContent = "";
    sum.hidden = true;
    det.textContent = "";
    S.ctx.showUpdateErrorFlyout(txt, S.nodes.get("about-update-action"));
  }
  eq(`flyout[${label}]`, JSON.stringify([
    OLD.nodes.get("about-update-error-summary")?.textContent,
    OLD.nodes.get("about-update-error-summary")?.hidden,
    OLD.nodes.get("about-update-error-text")?.textContent
  ]), JSON.stringify([
    NEW.nodes.get("about-update-error-summary")?.textContent,
    NEW.nodes.get("about-update-error-summary")?.hidden,
    NEW.nodes.get("about-update-error-text")?.textContent
  ]));
}

// 4) 复制按钮的两条 toast（闭包内，跑一次 onclick；跨 realm 的 await 用宏任务刷干净）
const flush = () => new Promise((r) => setTimeout(r, 10));
for (const S of [OLD, NEW]) {
  S.log.toasts.length = 0;
  S.ctx.showUpdateErrorFlyout("x (403)", S.nodes.get("about-update-action"));
  S.nodes.get("about-update-error-copy").onclick();
  await flush();
}
eq("copy-toast", OLD.log.toasts.join("|"), NEW.log.toasts.join("|"));

// 5) 异常分支：invoke 抛错时的 toast（catch 路径）
for (const S of [OLD, NEW]) {
  S.log.toasts.length = 0;
  S.ctx.__nextStatus = null;
  S.sandbox.invoke = async (cmd, args) => {
    if (cmd === "check_for_update") throw new Error("网络连接超时 (12002)");
    S.log.opened.push([cmd, args && args.url]);
    return null;
  };
  await S.sandbox.runUpdateCheck("about-version-btn");
}
eq("catch-toast", OLD.log.toasts.join("|"), NEW.log.toasts.join("|"));

console.log(`[verify-8b] locale=${locale} rev=${HEAD_REV} 比对 ${checked} 项，差异 ${diffs} 项`);
for (const l of lines) console.log(l);

// 6) 单向残留审计：新版渲染出的**每一个**界面串是否还含 CJK（旧版作对照基线）
const CJK = /[㐀-䶿一-鿿豈-﫿]/;
(async () => {
  for (const [tag, S] of [["NEW", NEW], ["OLD", OLD]]) {
    const found = new Set();
    S.sandbox.document.getElementById("about-update-error-summary");
    S.sandbox.document.getElementById("about-update-error-text");
    for (const [, st] of STATUSES) { S.ctx.__nextStatus = st; await S.sandbox.runUpdateCheck("about-version-btn"); }
    for (const [, err] of ERRORS) {
      S.ctx.__nextStatus = { status: "error", currentVersion: "1.4.5", latestVersion: "", releaseUrl: "", error: err };
      await S.sandbox.runUpdateCheck("about-version-btn");
      S.ctx.showUpdateErrorFlyout(err, S.nodes.get("about-update-action"));
    }
    for (const [, v] of S.nodes) if (CJK.test(String(v.textContent))) found.add(v.textContent);
    for (const m of S.log.toasts) if (CJK.test(m)) found.add(m);
    console.log(`[residue] ${tag} 界面中文残留 ${found.size} 种`);
    if (tag === "OLD") globalThis.__oldFound = [...found];
    else for (const f of globalThis.__oldFound ?? []) if (!found.has(f)) console.log(`  OLD 独有 ${JSON.stringify(f)}`);
  }
})();
