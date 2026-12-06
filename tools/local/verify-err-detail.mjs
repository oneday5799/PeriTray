// 验收：错误对象 → 用户可见文本 的唯一归一入口（common.js 的 errDetail）与三处调用点。
// 运行：node tools/local/verify-err-detail.mjs
// 加载：vm 里按页序跑 i18n.js + common.js 的**生产源码**（不是重写一份实现）。
// 判据：
//  E1 字符串原样透传（后端 Err 载荷 = 已本地化的用户可见通道）
//  E2 JS 异常 → 语言包 common.unknown，✗ TypeError 文本上屏；原始异常必须进 console
//  E3 普通对象 → common.unknown（✗ [object Object] 上屏）
//  E4 undefined / null / 空白串 → common.unknown（不产生「加载失败: 」悬空冒号）
//  C1 五处调用点 `detail: errDetail(e)`（popup-audio 4 / popup-devices 1）各命中对应
//     次数（报命中数，锚点丢失不静默）
//  C2 全量 dist JS 无 `detail: e` 残留
//  C3 `function errDetail` 全仓唯一实现，且在 common.js
import fs from "node:fs";
import path from "node:path";
import vm from "node:vm";

const ROOT = path.resolve(
  path.dirname(new URL(import.meta.url).pathname.replace(/^\/([A-Za-z]:)/, "$1")),
  "..",
  "..",
);
const read = (...seg) => fs.readFileSync(path.join(ROOT, ...seg), "utf8");

const findings = [];
const report = (id, ok, detail) => {
  findings.push({ id, ok, detail });
  console.log(`${ok ? "PASS" : "FAIL"} ${id} —— ${detail}`);
};

// ── 沙箱：只提供 common.js 顶层真实用到的宿主能力 ──────────────────────
const domErrors = [];
const sandbox = {
  console: {
    log() {},
    warn() {},
    error(...args) {
      domErrors.push(args);
    },
  },
  setTimeout: () => 0,
  clearTimeout() {},
  matchMedia: () => ({ matches: false, addEventListener() {} }),
  document: {
    querySelector: () => null,
    querySelectorAll: () => [],
    getElementById: () => null,
    addEventListener() {},
    documentElement: { setAttribute() {}, style: { setProperty() {} } },
    body: { appendChild() {} },
    createElement: () => ({
      style: {},
      dataset: {},
      classList: { add() {}, remove() {}, toggle() {} },
      setAttribute() {},
      removeAttribute() {},
      appendChild() {},
      replaceChildren() {},
    }),
    execCommand: () => true,
  },
};
sandbox.window = sandbox;
sandbox.globalThis = sandbox;
sandbox.addEventListener = () => {};
const ctx = vm.createContext(sandbox);

vm.runInContext(read("src-tauri", "dist", "scripts", "i18n.js"), ctx, { filename: "i18n.js" });
const zh = JSON.parse(read("src-tauri", "locales", "zh-CN.json"));
const en = JSON.parse(read("src-tauri", "locales", "en-US.json"));
const unknown = zh["common.unknown"];
if (!unknown || !en["common.unknown"]) {
  report("E0", false, `双包缺 common.unknown（zh=${JSON.stringify(zh["common.unknown"])} en=${JSON.stringify(en["common.unknown"])}）`);
  process.exit(1);
}
vm.runInContext(`I18N.strings = ${JSON.stringify(zh)}; I18N.loaded = true; I18N.locale = "zh-CN";`, ctx);
vm.runInContext(read("src-tauri", "dist", "scripts", "common.js"), ctx, { filename: "common.js" });

const errDetail = sandbox.errDetail;
if (typeof errDetail !== "function") {
  console.log("FAIL E0 —— common.js 未导出 errDetail（顶层函数声明缺失）");
  console.log("[verify-err-detail] 1 条判定，红 1 条");
  process.exit(1);
}

// ── E1–E4：归一行为（调生产函数） ─────────────────────────────────────
const s = errDetail("获取音频端点失败: hr=0x80004005");
report("E1 字符串透传", s === "获取音频端点失败: hr=0x80004005", `实得 ${JSON.stringify(s)}`);

domErrors.length = 0;
const err = new TypeError("invoke is not a function");
const e2 = errDetail(err);
report(
  "E2 异常归一",
  e2 === unknown && domErrors.length === 1 && domErrors[0][1] === err,
  `实得 ${JSON.stringify(e2)}（期望 ${JSON.stringify(unknown)}）；console 收到原始异常 ${domErrors.length} 次`,
);

domErrors.length = 0;
const e3 = errDetail({ code: 5 });
report(
  "E3 对象归一",
  e3 === unknown && !String(e3).includes("[object"),
  `实得 ${JSON.stringify(e3)}；console 收到 ${domErrors.length} 次`,
);

const blanks = [undefined, null, "", "   "].map((v) => errDetail(v));
report(
  "E4 空值归一",
  blanks.every((v) => v === unknown),
  `实得 ${JSON.stringify(blanks)}（期望全为 ${JSON.stringify(unknown)}）`,
);

// ── C1–C3：调用点与唯一实现（钉文本，锚点命中数必须报告） ─────────────
const countOf = (src, needle) => src.split(needle).length - 1;
const audioSrc = read("src-tauri", "dist", "scripts", "popup-audio.js");
const devicesSrc = read("src-tauri", "dist", "scripts", "popup-devices.js");
const siteAudio = countOf(audioSrc, "detail: errDetail(e)");
const siteDevices = countOf(devicesSrc, "detail: errDetail(e)");
report(
  "C1 调用点钉文本",
  siteAudio === 4 && siteDevices === 1,
  `popup-audio.js 命中 ${siteAudio}/4，popup-devices.js 命中 ${siteDevices}/1`,
);

const scriptsDir = path.join(ROOT, "src-tauri", "dist", "scripts");
const jsFiles = fs.readdirSync(scriptsDir).filter((f) => f.endsWith(".js"));
const residual = [];
for (const f of jsFiles) {
  const src = fs.readFileSync(path.join(scriptsDir, f), "utf8");
  if (/detail:\s*e\b/.test(src)) residual.push(f);
}
report("C2 无 detail: e 残留", residual.length === 0, residual.length ? residual.join(", ") : "0 处");

const defs = jsFiles.filter((f) =>
  /function errDetail\s*\(/.test(fs.readFileSync(path.join(scriptsDir, f), "utf8")),
);
report(
  "C3 唯一实现点",
  defs.length === 1 && defs[0] === "common.js",
  `命中 ${defs.length} 处（${defs.join(", ") || "无"}），期望仅 common.js`,
);

const bad = findings.filter((f) => !f.ok).length;
console.log(`[verify-err-detail] ${findings.length} 条判定，红 ${bad} 条`);
process.exit(bad === 0 ? 0 : 1);
