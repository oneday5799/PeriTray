/**
 * 前端完整性闸门 —— **结构级静态检查**
 *
 * 运行：`node tools/check.mjs`（`.git/hooks/pre-commit` 与 CI 都会调用）
 *
 * ── 检查项（共 10 类）──────────────────────────────────────
 * 1. HTML 引用 ↔ 磁盘文件双向一致（含孤立文件检测）+ 加载序窄断言
 *    （同页同时引用 `scripts/i18n.js` 与 `scripts/common.js` ⇒ i18n.js 必须在最前）
 * 2. 跨文件调用审计：被调用的标识符必有声明
 * 3. 跨文件同名全局函数检测（经典脚本后加载会遮蔽先加载的，属静默逻辑错误）
 * 4. 全量 JS `node --check` 语法机检
 * 5. BOM 扫描（CSS / JS / HTML 禁止 UTF-8 BOM）
 * 6. 版本号一致性：tauri.conf.json / Cargo.toml / Cargo.lock /
 *    package.json / settings.html 五处须为同一版本
 * 7. Toast 契约（两半，必须成对）：`showToast` 实参不含 HTML 标签
 *    + `.toast` 的层叠 `white-space` 为 `pre-line`
 * 8. ✓ **GDI 文本入口必须有空串闸**（Rust 侧唯一一条）：凡把 `&[u16]`
 *    交给 `DrawTextW` 的地方，都必须先判 `text.is_empty()`
 *    ——`Vec::new().as_ptr()` 是**悬垂的对齐哨兵**，空串会让进程**访问违例**闪退
 * 9. 已安装钩子与 `tools/pre-commit` 模板逐字一致（`.git/hooks/` 不随仓库走，
 *    装的是旧钩子 ⇒ 模板里新增的闸门一次都不会跑，且全绿收场）；
 *    并钉模板里承重注释闸门的触发路径三档齐全（含 `src-tauri/dist`）
 * 10. 验收脚本不得按**用户可见文案**定位窗口 / 取元素（`tools/local` 的 `.py` + `.mjs`）：
 *     `FindWindow` 家族标题位若是字面量，必须在 Win32 类名白名单里；跨行调用、关键字形参、
 *     `f`/`r` 前缀、尾部链式调用四种形态都抓，空串与注释里的示例不报。
 *     `.mjs` 另加页面级两族：文本引擎选择器（`text=` / `:has-text()` / `getByText()`）与
 *     「读 DOM 可见文案再与字面量判等」
 *
 * ── 已知无法覆盖的类别（务必知情）──────────────────────────
 * 本脚本只做**静态结构**检查。下面这些它一律看不见，改动后**必须人工回归**：
 *
 * - **CSS 语义**：属性值写错、选择器不匹配、层叠被更高优先级规则压掉
 *   （例：`.toast` 的 `white-space` 被别的规则覆盖 —— 第 7 类只断言层叠结果，
 *   改选择器结构仍可能绕过）。只能靠渲染验证（无头 Edge 截图 / 真机）。
 * - **运行时逻辑**：合法语法下的逻辑 bug、状态机错误、事件时序问题
 *   （例：「先读取后注册」窗口期丢事件，语法与结构全对）。
 * - **Rust 侧只扫第 8 类**（GDI 文本入口的空串闸），其余一概拦不住：
 *   锁纪律（持锁调用会同步等主线程的 API）、异步上下文里的阻塞 sleep、
 *   锁序死锁、RAII 守卫未释放、异步上下文 `thread::sleep`……都看不见。
 *   ✗ 第 8 类是**文本级**判据（按「函数」切块后数 `DrawTextW` 与 `is_empty` 的个数），
 *   **不认识语义**：它保证「有闸」，不保证「闸写对了位置」——
 *   闸若放错分支（如只判了 `w <= 0`）仍会通过。
 * - **未加守卫的 API 访问**：未判空的 `window.__TAURI__` 使用、未 `.catch()` 的
 *   Promise、`try/catch` 漏网（「运行时未注入即整文件停摆」一类）。
 * - **跨文件加载序**：第 2 类审计的声明池由 `pageJs` **按页汇总**，是个**无序集合**
 *   ⇒ 重排 `<script>` 顺序、把定义搬到别的文件、或在「顶层声明」与 `window.` 挂载
 *   之间改形式，除第 1 类那条 i18n.js/common.js 窄断言外，本脚本**一律看不见**。
 *   实测把 `settings.html` 的 common.js 排到最后：
 *   本脚本仍输出「前端完整性检查通过」，而页面运行时报
 *   `Uncaught ReferenceError: registerContextMenu is not defined @settings.js:120`
 *   （两页顶层代码都隐式依赖 common.js 先执行；详见 `AGENTS.md`「防护边界」
 *   与 Wiki 04 §3.1）。
 * - **同名检测的边界**：第 3 类只认**顶层 `function` 声明**；`const f = () => {}`、
 *   对象方法、动态赋值（`window.f = …`）都不在检测范围内。
 *
 * 与 `AGENTS.md`「提交自动闸门 → 防护边界」是同一份边界的两种表述；
 * 修改其一请同步另一处，避免两处说法漂移。
 */
import fs from "node:fs";
import path from "node:path";
import { execFileSync } from "node:child_process";

const ROOT = path.resolve(import.meta.dirname, "..");
const DIST = path.join(ROOT, "src-tauri", "dist");
const PAGES = ["popup.html", "settings.html", "login.html"];

const KEYWORDS = new Set(
  ("if for while switch catch function return var let const new delete typeof void " +
    "in of do else try finally throw class extends super yield await async this " +
    "break continue case default debugger instanceof with").split(" "),
);

const BROWSER_GLOBALS = new Set(
  [
    "document", "window", "console", "setTimeout", "setInterval", "clearTimeout",
    "clearInterval", "requestAnimationFrame", "cancelAnimationFrame", "fetch",
    "Date", "Math", "JSON", "Object", "Array", "String", "Number", "Boolean",
    "Promise", "Error", "TypeError", "RangeError", "parseInt", "parseFloat",
    "isNaN", "encodeURIComponent", "decodeURIComponent", "getComputedStyle",
    "matchMedia", "localStorage", "sessionStorage", "URL", "URLSearchParams",
    "Blob", "FileReader", "CustomEvent", "Event", "MouseEvent", "PointerEvent",
    "KeyboardEvent", "WheelEvent", "InputEvent", "IntersectionObserver",
    "MutationObserver", "ResizeObserver", "alert", "confirm", "prompt",
    "open", "close", "focus", "blur", "scrollTo", "scrollBy", "structuredClone",
    "crypto", "navigator", "location", "history", "screen", "performance",
    "RegExp", "Map", "Set", "Symbol", "Proxy", "Reflect", "Function",
    // EventSource：局域网侧的事件流构造器。依据：Node 无这枚全局，而第 2 类审计按
    //   `new EventSource(` 抓标识符（负向后顾只看前一个字符）⇒ 不登记就是必然的假红。
    "EventSource",
  ],
);

const LOCAL_CALLBACKS = new Set(
  ["resolve", "reject", "get", "set"],
);

const errors = [];

function read(p) {
  return fs.readFileSync(p, "utf8");
}

function stripLiterals(src) {
  let out = "";
  let i = 0;
  const n = src.length;
  while (i < n) {
    const c = src[i];
    const d = src[i + 1];
    if (c === "/" && d === "*") {
      const j = src.indexOf("*/", i + 2);
      i = j < 0 ? n : j + 2;
      continue;
    }
    if (c === "/" && d === "/") {
      const j = src.indexOf("\n", i);
      i = j < 0 ? n : j;
      continue;
    }
    if (c === "'" || c === '"') {
      let j = i + 1;
      while (j < n) {
        if (src[j] === "\\") j += 2;
        else if (src[j] === c) break;
        else j++;
      }
      out += " ";
      i = j + 1;
      continue;
    }
    if (c === "`") {
      let j = i + 1;
      while (j < n) {
        if (src[j] === "\\") j += 2;
        else if (src[j] === "`") break;
        else j++;
      }
      out += " ";
      i = j + 1;
      continue;
    }
    out += c;
    i++;
  }
  return out;
}

function declaredNames(cleanSrc) {
  const names = new Set();
  for (
    const m of cleanSrc.matchAll(
      /(?:^|\n)\s*(?:async\s+)?function\s+([A-Za-z_$][\w$]*)/g,
    )
  ) names.add(m[1]);
  for (const m of cleanSrc.matchAll(/window\.([A-Za-z_$][\w$]*)\s*=/g)) {
    names.add(m[1]);
  }
  for (
    const m of cleanSrc.matchAll(
      /(?:^|\n)\s*(?:let|const|var)\s+([A-Za-z_$][\w$]*)/g,
    )
  ) names.add(m[1]);
  // 解构声明（const { invoke } = ...）：绑定名计入声明池，
  // 否则 settings 各脚本裸调 invoke 只能靠 common 内部局部变量意外通过审计
  for (
    const m of cleanSrc.matchAll(
      /(?:^|\n)\s*(?:let|const|var)\s*\{([^}]*)\}\s*=/g,
    )
  ) collectParams(m[1], names);
  for (const m of cleanSrc.matchAll(/\bfunction\s*[A-Za-z_$]?[\w$]*\s*\(([^()]*)\)/g)) {
    collectParams(m[1], names);
  }
  for (const m of cleanSrc.matchAll(/([A-Za-z_$][\w$]*)\s*=>/g)) names.add(m[1]);
  for (const m of cleanSrc.matchAll(/\(([^()]*)\)\s*=>/g)) {
    collectParams(m[1], names);
  }
  for (
    const m of cleanSrc.matchAll(
      /[,{]\s*([A-Za-z_$][\w$]*)\s*\([^()]*\)\s*\{/g,
    )
  ) names.add(m[1]);
  // 方法简写的形参计入声明池（含解构与默认值，如 bindHeaderClick(card, { onChanged } = {})），
  // 锚点与方法名规则一致（前置 , 或 {），不会误吞 if/for 等控制结构
  for (
    const m of cleanSrc.matchAll(
      /[,{]\s*[A-Za-z_$][\w$]*\s*\(([^()]*)\)\s*\{/g,
    )
  ) collectParams(m[1], names);
  return names;
}

function collectParams(raw, into) {
  for (const p of raw.split(",")) {
    let t = p.trim();
    // 浅剥外层包裹（解构花括号/数组字面量等），不做嵌套递归
    t = t.replace(/^[{[(]+/, "").replace(/[}\])]$/, "");
    if (!t) continue;
    // 解构重命名 { a: b } 的绑定名是 b；默认值 { a = 1 } 的绑定名是 a
    const renamed = t.includes(":") ? t.split(":").pop() : t;
    const id = renamed.trim().split(/[=\s]/)[0].trim();
    if (/^[A-Za-z_$][\w$]*$/.test(id)) into.add(id);
  }
}

function calledNames(cleanSrc) {
  const out = new Set();
  for (
    const m of cleanSrc.matchAll(/(?<![.\w$"'])([A-Za-z_$][\w$]*)\s*\(/g)
  ) out.add(m[1]);
  return out;
}

function hasBom(p) {
  const b = fs.readFileSync(p);
  return b.length >= 3 && b[0] === 0xef && b[1] === 0xbb && b[2] === 0xbf;
}

const referencedJs = new Set();
const referencedCss = new Set();

for (const page of PAGES) {
  const htmlPath = path.join(DIST, page);
  const html = read(htmlPath);
  const dir = path.dirname(htmlPath);

  for (const m of html.matchAll(/<link[^>]+href="([^"]+\.css)"/g)) {
    const abs = path.resolve(dir, m[1]);
    referencedCss.add(abs);
    if (!fs.existsSync(abs)) errors.push(`${page} 引用不存在的样式: ${m[1]}`);
  }

  const pageJs = [];
  for (const m of html.matchAll(/<script[^>]+src="([^"]+\.js)"/g)) {
    const abs = path.resolve(dir, m[1]);
    referencedJs.add(abs);
    if (!fs.existsSync(abs)) {
      errors.push(`${page} 引用不存在的脚本: ${m[1]}`);
      continue;
    }
    pageJs.push(abs);
  }

  // ── 加载序窄断言（第 1 类顺带的一条，✗ 不是通用加载序推断）──────────
  // ✓ 同页同时引用 scripts/i18n.js 与 scripts/common.js 时，前者下标必须更小。
  // ✓ 依据：经典脚本按 `<script>` 顺序逐个求值，函数声明只在**本文件内**提升，
  //   故 common.js 及其后各脚本的**顶层** `t()` 调用若排在 i18n.js 之前必然
  //   ReferenceError；common.js 是其余脚本的依赖根 ⇒ 它成了「i18n 是否在最前」的哨兵。
  // ✗ 通用加载序推断不在本闸门范围（第 2 类审计的声明池按页汇总且无序，
  //   见文件头「已知无法覆盖的类别」与 AGENTS「防护边界」）。
  {
    const at = (name) => pageJs.findIndex((f) => f.endsWith(path.join("scripts", name)));
    const i18n = at("i18n.js");
    const common = at("common.js");
    if (i18n >= 0 && common >= 0 && i18n > common) {
      errors.push(
        `${page}: scripts/i18n.js 必须排在 scripts/common.js 之前` +
          `（当前 ${i18n + 1} > ${common + 1}，跨文件顶层 t() 调用会 ReferenceError）`,
      );
    }
  }

  const defined = new Set();
  for (const f of pageJs) {
    for (const n of declaredNames(stripLiterals(read(f)))) defined.add(n);
  }

  // ── 跨文件同名全局函数检测 ──────────────────────────────
  // 经典脚本共享全局作用域，同名顶层 function 声明会互相遮蔽（后加载者
  // 覆盖先加载者），属静默逻辑错误。判例：updateDeviceCard 在音量页与
  // 设备信息页同名，volume-changed 事件误调设备信息版函数致滑块永不更新。
  const fnOwners = new Map();
  for (const f of pageJs) {
    const clean = stripLiterals(read(f));
    for (const m of clean.matchAll(/^(?:async\s+)?function\s+([A-Za-z_$][\w$]*)/gm)) {
      const name = m[1];
      if (!fnOwners.has(name)) fnOwners.set(name, []);
      fnOwners.get(name).push(path.basename(f));
    }
  }
  for (const [name, files] of fnOwners) {
    if (files.length > 1) {
      errors.push(
        `${page}: 同名全局函数 "${name}" 在 ${files.join("、")} 中重复定义（后加载会遮蔽前加载）`,
      );
    }
  }

  for (const f of pageJs) {
    const clean = stripLiterals(read(f));
    for (const name of calledNames(clean)) {
      if (
        !KEYWORDS.has(name) &&
        !BROWSER_GLOBALS.has(name) &&
        !LOCAL_CALLBACKS.has(name) &&
        !defined.has(name) &&
        !(name in globalThis)
      ) {
        errors.push(`${page}: ${path.basename(f)} 调用了未定义的 "${name}"`);
      }
    }
  }
}

for (const dirName of ["scripts", "styles"]) {
  const dirPath = path.join(DIST, dirName);
  const refSet = dirName === "scripts" ? referencedJs : referencedCss;
  for (const f of fs.readdirSync(dirPath)) {
    const abs = path.join(dirPath, f);
    if (!refSet.has(abs)) {
      errors.push(`孤立文件(未被任何页面引用): ${dirName}/${f}`);
    }
  }
}

const bomTargets = [PAGES.map((p) => path.join(DIST, p))].flat();
for (const dirName of ["styles", "scripts"]) {
  for (const f of fs.readdirSync(path.join(DIST, dirName))) {
    bomTargets.push(path.join(DIST, dirName, f));
  }
}
for (const p of bomTargets) {
  if (hasBom(p)) errors.push(`BOM: ${path.relative(ROOT, p)}`);
}

for (const dirName of ["scripts"]) {
  for (const f of fs.readdirSync(path.join(DIST, dirName))) {
    if (!f.endsWith(".js")) continue;
    try {
      execFileSync(process.execPath, ["--check", path.join(DIST, dirName, f)], {
        // ⚠ stdin 必须是 "ignore"：`node --check` 不读 stdin，而某些环境下 libuv
        // 创建「子进程 stdin 管道」会失败（本机返回 EBUSY / errno -4082，子进程从未被创建）。
        // 用默认的 stdio:"pipe" 会让本检查对**全部**文件假红，进而拦死 pre-commit。
        // 实测矩阵与已排除假设见 Wiki「08-工程化与工具链」第 4 类校验。
        stdio: ["ignore", "pipe", "pipe"],
      });
    } catch (e) {
      // ⚠ spawn 本身失败时（如 EBUSY）`e.stderr` 为空 —— 只打它会输出字面量 `undefined`，
      // 把「环境问题」伪装成「语法错误」，排查时极易走错方向。故优先 stderr、退回 code/message。
      const detail =
        (e.stderr && e.stderr.toString().split("\n")[0]) ||
        (e.code
          ? e.code + " " + String(e.message).split("\n")[0]
          : String(e.message).split("\n")[0]);
      errors.push(`语法错误 ${dirName}/${f}: ${detail}`);
    }
  }
}

// ── Toast 文案不得含 HTML 标签──────────────────────────────
// `showToast` 用 `textContent` 写入（防 XSS，必须保持），所以文案里的 HTML 换行标签
// 会被原样显示成字面量。换行请写 `\n`，由 `.toast` 的 `white-space: pre-line` 渲染。
//
// 只扫 `showToast(...)` 的**实参文本**，不误伤页面里合法拼装的 innerHTML / 内联 SVG。
// 括注配对时会跳过字符串与注释，故多行调用、实参里含 `(` `)` 都能正确取到边界。
//
// 定位调用起点前先屏蔽注释：否则注释掉的 showToast 调用（实参里带 HTML 标签）会被当成真调用
// 而误报（这类误报会让闸门被开发者忽略，比漏报更糟）。屏蔽时保持字符偏移量不变，
// 实参仍从**原文**切片，故字符串内容不会丢。
// 词法表：`line` 行注释起始串 / `block` 成对的块注释 [开, 闭] / `str` 单行字符串引号。
// ✓ Python 的三引号归入 **block 而不是 str**：docstring 写的就是判据正文，里面引用的
//   `FindWindowW(None, "外设信息")` 示例必须当注释屏蔽，否则第 10 类误报。
const JS_LEX = { line: ["//"], block: [["/*", "*/"]], str: ['"', "'", "`"] };
const PY_LEX = { line: ["#"], block: [['"""', '"""'], ["'''", "'''"]], str: ['"', "'"] };

/** 从 `i` 处跳到该单行字符串字面量之后（未闭合时跳到下一个引号，与旧口径一致）。 */
function skipString(src, i) {
  const q = src[i];
  let j = i + 1;
  while (j < src.length) {
    if (src[j] === "\\") j += 2;
    else if (src[j] === q) break;
    else j++;
  }
  return j + 1;
}

function maskComments(src, lex = JS_LEX) {
  const out = src.split("");
  let i = 0;
  while (i < src.length) {
    const bk = lex.block.find(([o]) => src.startsWith(o, i));
    if (bk) {
      const j = src.indexOf(bk[1], i + bk[0].length);
      const e = j < 0 ? src.length : j + bk[1].length;
      for (let k = i; k < e; k++) if (out[k] !== "\n") out[k] = " ";
      i = e;
      continue;
    }
    const lc = lex.line.find((t) => src.startsWith(t, i));
    if (lc) {
      let j = i;
      while (j < src.length && src[j] !== "\n") j++;
      for (let k = i; k < j; k++) out[k] = " ";
      i = j;
      continue;
    }
    if (lex.str.includes(src[i])) {
      i = skipString(src, i);
      continue;
    }
    i++;
  }
  return out.join("");
}

/**
 * 从「`(` 之后一位」做到位的括号配对，返回 [实参原文, 右括号下标]。
 * 跳过字符串与注释 ⇒ 实参里的 `(` `)` 与多行调用都能取到正确边界。
 * 位置：第 7 类与第 10 类共用，✗ 不得各写一份配对逻辑（两处的边界语义必须同口径）。
 */
function matchArgs(src, start, lex = JS_LEX) {
  let i = start;
  let depth = 1;
  while (i < src.length && depth > 0) {
    const bk = lex.block.find(([o]) => src.startsWith(o, i));
    if (bk) {
      const j = src.indexOf(bk[1], i + bk[0].length);
      i = j < 0 ? src.length : j + bk[1].length;
      continue;
    }
    if (lex.line.some((t) => src.startsWith(t, i))) {
      const j = src.indexOf("\n", i);
      i = j < 0 ? src.length : j;
      continue;
    }
    if (lex.str.includes(src[i])) {
      i = skipString(src, i);
      continue;
    }
    if (src[i] === "(") depth++;
    else if (src[i] === ")") {
      depth--;
      if (depth === 0) break;
    }
    i++;
  }
  return [src.slice(start, i), i];
}

/** 按**顶层**逗号切分实参：嵌套括号（任意种类）与字符串里的逗号不算分隔符。 */
function splitArgs(text, lex = JS_LEX) {
  const parts = [];
  let cur = "";
  let depth = 0;
  let i = 0;
  while (i < text.length) {
    const bk = lex.block.find(([o]) => text.startsWith(o, i));
    if (bk) {
      const j = text.indexOf(bk[1], i + bk[0].length);
      const e = j < 0 ? text.length : j + bk[1].length;
      cur += text.slice(i, e);
      i = e;
      continue;
    }
    if (lex.line.some((t) => text.startsWith(t, i))) {
      const j = text.indexOf("\n", i);
      const e = j < 0 ? text.length : j;
      cur += text.slice(i, e);
      i = e;
      continue;
    }
    if (lex.str.includes(text[i])) {
      const e = skipString(text, i);
      cur += text.slice(i, e);
      i = e;
      continue;
    }
    const ch = text[i];
    if ("([{".includes(ch)) depth++;
    else if (")]}".includes(ch)) depth--;
    if (ch === "," && depth === 0) {
      parts.push(cur);
      cur = "";
      i++;
      continue;
    }
    cur += ch;
    i++;
  }
  parts.push(cur);
  return parts;
}

function toastCallArgs(src) {
  const args = [];
  const masked = maskComments(src);
  const re = /\bshowToast\s*\(/g;
  let m;
  while ((m = re.exec(masked))) {
    const start = m.index + m[0].length;
    const [argText, end] = matchArgs(src, start);
    args.push(argText);
    re.lastIndex = end; // 跳过已扫描区间，避免同一调用被重复计入
  }
  return args;
}

for (const f of fs.readdirSync(path.join(DIST, "scripts"))) {
  if (!f.endsWith(".js")) continue;
  const src = read(path.join(DIST, "scripts", f));
  for (const argText of toastCallArgs(src)) {
    const tag = argText.match(/<\/?[a-zA-Z][a-zA-Z0-9]*\s*\/?>/);
    if (tag) {
      errors.push(
        `scripts/${f}: showToast 文案含 HTML 标签 ${tag[0]}` +
          `（showToast 走 textContent，会显示成字面量；换行请用 \\n）`,
      );
    }
  }
}

// ── `.toast` 必须能渲染换行（第 7 类的另一半）──────────────
// showToast 的文案是纯文本（textContent），换行靠 `\n` + `white-space: pre-line`。
// 少了这条样式，上面那批 `\n` 会退化成空格、两行提示挤成一行——
// 与「文案里写 HTML 换行标签」是同一个 bug 的两面，故必须成对守住。
{
  const css = read(path.join(DIST, "styles", "base.css"));
  // 注意 `.toast` 会同时出现在两处：① 与 tooltip 共用的「flyout surface」选择器组
  // （组的最后一行正好是 `.toast {`，故也会被匹配到，且它确实作用于 .toast）；
  // ② 独立的 `.toast` 规则块。同特异性下后者覆盖前者，故按出现顺序取
  // **最后一次声明的 white-space 值**——这就是该属性的层叠结果。
  const rules = [...css.matchAll(/^\.toast\s*\{([^}]*)\}/gm)];
  let effective = null;
  for (const r of rules) {
    const decl = r[1].match(/white-space\s*:\s*([^;]+);/);
    if (decl) effective = decl[1].trim();
  }
  if (effective !== "pre-line") {
    errors.push(
      `base.css: .toast 的 white-space 应为 pre-line，实为 ${effective ?? "(未声明)"}` +
        `（toast 文案里的 \\n 将不换行）`,
    );
  }
}

// ── 版本号一致性：五处须为同一版本 ─────────────────────────
// tauri.conf.json / Cargo.toml [package] / Cargo.lock(PeriTray) /
// package.json / settings.html 关于页占位文案
{
  const versions = {
    "tauri.conf.json": (() => {
      try { return JSON.parse(read(path.join(ROOT, "src-tauri", "tauri.conf.json"))).version; }
      catch { return undefined; }
    })(),
    "Cargo.toml": read(path.join(ROOT, "src-tauri", "Cargo.toml"))
      .match(/^version\s*=\s*"([^"]+)"/m)?.[1],
    "Cargo.lock": read(path.join(ROOT, "src-tauri", "Cargo.lock"))
      .match(/name = "PeriTray"\s*\nversion = "([^"]+)"/)?.[1],
    "package.json": (() => {
      try { return JSON.parse(read(path.join(ROOT, "package.json"))).version; }
      catch { return undefined; }
    })(),
    "settings.html": read(path.join(DIST, "settings.html"))
      .match(/版本 v(\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?)/)?.[1],
  };
  const bad = Object.values(versions).some((v) => !v);
  if (new Set(Object.values(versions)).size > 1 || bad) {
    const detail = Object.entries(versions)
      .map(([k, v]) => `${k}=${v ?? "?"}`)
      .join(", ");
    errors.push(`版本号不一致（五处需同步）: ${detail}`);
  }
}

// ── 第 8 类：GDI 文本入口必须有空串闸 ────────────────────────
// `Vec::<u16>::new().as_ptr()` 是**悬垂的对齐哨兵指针**（u16 对齐 = 2），
// 而 `DrawTextW` 即使 `cch = 0` 也会解引用它 ⇒ **访问违例**：
// 进程直接消失，**无 panic、无 WER、看门狗不触发**。
// 真机实测：某个会话上报 `artist = ""` ⇒ 同一首歌画得好好的，
// 「切换媒体会话」后崩 ⇒ 看起来像会话切换的 bug，实际是**空串**。
//
// ✓ **为什么要有这条静态规则**：那三处闸是**逐个查出来、逐个补的**
// （`measure_text` / `render_text_mask` / `taskbar_tooltip::draw_text`），
// 而「凡是 `&[u16]` 进 GDI 的入口都要有闸」这条**没有机械检查** ⇒
// 新增第四处时没有任何东西会拦。
{
  // 只认「把切片交给 GDI」的那种调用：`DrawTextW(.., X.as_ptr(), ..)`
  const CALL = /DrawTextW\s*\(([^;]*?)as_ptr\(\)/gs;
  // 空串闸的两种写法都认：`if text.is_empty() { return }` 与 `if !text.is_empty() { … }`
  const GUARD = /!?\w*text\w*\.is_empty\(\)/g;
  // 按「函数」切块：Rust 的文本级判据只能到这里，再细就得真解析语法了。
  //
  // ⚠ 行首缩进**只能用 [ \t]、绝不能用 \s**：\s 含 \n，`^\s*` 会把前一个空行
  //   一并吃掉 ⇒ match 的 index 落到**上一行** ⇒ 函数边界整体错位一行
  //   ⇒ 函数**开头**的空串闸被切到块外
  //   ⇒ **假阳性**（实测踩过：blit_text_opaque 报「0 处闸」，实际有 2 道）。
  const FN_START =
    /^[ \t]*(?:pub(?:\([^)]*\))?[ \t]+)?(?:unsafe[ \t]+)?(?:extern[ \t]+"system"[ \t]+)?fn[ \t]+\w+/gm;

  // 扫 `src-tauri/src/` 下**全部** `.rs`，不维护文件白名单 ——
  // 白名单本身就是「有人新写了一个文件却忘了登记」这类漏检的来源，
  // 而那正是这条规则要消灭的那类缺陷（闸靠人记得加）。
  const SRC_DIR = path.join(ROOT, "src-tauri", "src");
  for (const rel of fs.readdirSync(SRC_DIR).filter((f) => f.endsWith(".rs")).sort()) {
    const p = path.join(SRC_DIR, rel);
    if (!fs.statSync(p).isFile()) continue;
    const src = read(p);
    const starts = [...src.matchAll(FN_START)].map((m) => m.index);
    if (!starts.length) continue;
    const bounds = [...starts, src.length];
    for (let i = 0; i < starts.length; i++) {
      const body = src.slice(bounds[i], bounds[i + 1]);
      const nl = body.indexOf("\n");
      const name = body.slice(0, nl < 0 ? body.length : nl).trim().replace(/\s*\{$/, "");
      const sites = [...body.matchAll(CALL)].length;
      if (!sites) continue;
      const guards = [...body.matchAll(GUARD)].length;
      if (guards < sites) {
        errors.push(
          `${rel}: 函数 \`${name}\` 有 ${sites} 处 \`DrawTextW(.., ..as_ptr(), ..)\`` +
            `但只有 ${guards} 处空串闸。\n` +
            `    GDI 会解引用空切片的悬垂哨兵指针 ⇒ 访问违例闪退（无 panic / 无 WER）。\n` +
            `    加闸：入口处 \`if text.is_empty() { return …; }\`，` +
            `或把调用包进 \`if !text.is_empty() { … }\`。`,
        );
      }
    }
  }
}

// ── 第 9 类：已安装的钩子不得落后于 `tools/pre-commit` 模板 ─────────────
// ✓ **为什么要有这条**：`.git/hooks/` 不随仓库走，所以「模板加了新闸门、钩子还是旧的」
//   是**静默**的——旧钩子照样绿，新闸门一次都不会跑。实测踩过：`tools/pre-commit`
//   已加承重注释不变量闸门，`.git/hooks/pre-commit` 仍是旧版，
//   于是「只改注释」的提交**不受任何闸门约束**，而 `AGENTS.md` 当时并无任何提示。
//
// ⚠ 「钩子与模板一致」这条只在**钩子已安装**时报错：没装钩子的人（CI、只读 clone）不该
//   被它拦住，所以缺失即跳过；落后才转红，并直接给出修复命令。
// ✓ 下面的**触发路径**断言与钩子在否无关，✗ 不得理解成「没装钩子就整类跳过」：实测
//   把 `.git/hooks/pre-commit` 移走、只改坏模板，该类照样转红。
// ✓ 同一条还钉**模板自己的触发路径**必须含 `src-tauri/dist`：`tools/pre-commit` 无后缀
//   ⇒ 不进登记表也不进符号体检，把 `src-tauri/dist` 从触发行删掉时两道闸都照样绿
//   （钩子与模板同步改，第 9 类比的是二者一致，不是内容对错）。
// 依据：真实踩过的形态——dist 的符号体检扩出来后，纯前端提交一次都没跑过它。
// 位置：触发路径的正确口径由 `tools/pre-commit` 自己说明，本处只钉「三档都在」。
{
  const tmpl = path.join(ROOT, "tools", "pre-commit");
  const hook = path.join(ROOT, ".git", "hooks", "pre-commit");
  if (!fs.existsSync(tmpl)) {
    errors.push(
      `tools/pre-commit 不存在（第 9 类无法比对）⇒ 新克隆/重装的人装不到闸门。\n` +
        `    修复：从仓库恢复该文件，再 cp tools/pre-commit .git/hooks/pre-commit`,
    );
  } else if (fs.existsSync(hook) && read(hook) !== read(tmpl)) {
    errors.push(
      `.git/hooks/pre-commit 与 tools/pre-commit 不一致：钩子装的是旧版，\n` +
        `    模板里新增的闸门（如承重注释不变量）在钩子里**不会执行**。\n` +
        `    修复：cp tools/pre-commit .git/hooks/pre-commit && chmod +x .git/hooks/pre-commit`,
    );
  }
  if (fs.existsSync(tmpl)) {
    const lines = read(tmpl).split(/\r?\n/);
    // ✓ 模板里**每一条**执行该闸门的 `if` 都要核，✗ 不得用「第一条提及」代表全部：
    //   再加一条路径不完整的调用、或让上方注释先提一次这个名字，都能把检查锚到别处去
    //  （实测：复制一条缺 `src-tauri/dist` 的门 ⇒ exit=0；把注释插在 trigger 与执行行之间
    //   ⇒ exit=0；把注释插在整道门上方 ⇒ 当时为红但报的是误配行，不算拦住）。
    //   行首 `#` 的是文档提及、不是执行点，跳过。
    const cmds = lines
      .map((l, i) => [i, l])
      .filter(([, l]) => /node\s+tools\/check-comment-invariants\.mjs/.test(l) && !/^\s*#/.test(l));
    const recognized = new Set();
    if (!cmds.length) {
      errors.push(
        "tools/pre-commit 里没有任何执行 `check-comment-invariants` 的行 ⇒ 承重注释闸门不会跑",
      );
    }
    for (const [idx] of cmds) {
      let trigger = null;
      // 回看窗口从执行行**自身**起（单行 `if …; then node …; fi` 的触发路径就在本行），
      // 但只许紧邻 6 行：越过窗口就当「没找到」，✗ 不得一路回跳到别的 `if` 上
      //（模板里有三条同形态触发行——i18n 门 / 本门 / Rust 门，误配会报出与真实缺陷无关的缺项）
      for (let i = idx; i >= 0 && i >= idx - 6 && trigger === null; i--) {
        const m = lines[i].match(/^\s*if git diff --cached --name-only\s+--\s+(.+?)\s*\|\s*grep/);
        if (m) trigger = m[1];
      }
      recognized.add(idx);
      const missing = ["src-tauri/src", "src-tauri/dist", "src-tauri/nsis", "tools"].filter(
        (p) => !trigger || !trigger.split(/\s+/).includes(p),
      );
      if (missing.length) {
        errors.push(
          `tools/pre-commit 第 ${idx + 1} 行的承重注释闸门触发路径不完整（实得 ${JSON.stringify(trigger)}）：\n` +
            `    缺 ${missing.map((m) => `\`${m}\``).join(" / ")} ⇒ 该路径下的纯改动提交不会跑\n` +
            `    check-comment-invariants，dist 与 nsis 的注释符号体检形同虚设。`,
        );
      }
    }
    // ✓ 上面只认**直写** `node tools/check-comment-invariants.mjs` 的执行行；因此必须再钉
    //   一条覆盖口径：模板里每一枚该文件名字面量都要落在已识别行上，✗ 不得让闸门以
    //   `GATE="tools/check-comment-invariants.mjs"; node "$GATE"` 一类间接写法溜出锚定范围
    //  （实测该注入让缺 dist 的第二条门静默通过，exit=0）。折行与单行 `then…fi` 同理落网。
    // 位置：行首 `#` 的文档提及与 trigger 行里列出的路径不算执行点，各自放行。
    const gateTriggerLines = new Set();
    for (const [idx] of cmds) {
      for (let i = idx - 1; i >= 0 && i >= idx - 6; i--) {
        if (/^\s*if git diff --cached --name-only\s+--/.test(lines[i])) gateTriggerLines.add(i);
      }
    }
    const orphan = [];
    lines.forEach((l, i) => {
      if (!l.includes("tools/check-comment-invariants.mjs")) return;
      if (/^\s*#/.test(l) || recognized.has(i) || gateTriggerLines.has(i)) return;
      orphan.push(`第 ${i + 1} 行：${l.trim()}`);
    });
    if (orphan.length) {
      errors.push(
        `tools/pre-commit 里有 ${orphan.length} 处 ` +
          "`tools/check-comment-invariants.mjs` 字面量落在第 9 类认不出的行上：\n" +
          orphan.map((o) => `    ${o}`).join("\n") +
          "\n    ⇒ 间接调用（变量/折行）逃过触发路径核对。改回直写 `node tools/check-comment-invariants.mjs`，" +
          "\n    或在此处扩锚定口径（扩了必须同批改本注释与自检）。",
      );
    }
  }
}

// ── 第 10 类：验收脚本不得按用户可见文案定位窗口 / 取元素 ──────────────
// ✓ 判据（窗口级，`.py` 与 `.mjs` 同扫）：`FindWindow` 家族（`FindWindow` / `FindWindowW` /
//   `FindWindowA` / `FindWindowEx` / `FindWindowExW`）的**标题位**（普通版第 2 参数、
//   Ex 版第 4 参数）若是字符串字面量，必须落在 Win32 类名白名单里。首参数写类名字面量
//   一律合法；空串与仅空白串不是用户可见文案，一律放过。
// ✓ 窗口级判据**不看语言**：任何标题字面量都不是稳定键，白名单是唯一出口。
// ✓ 判据必须**跨行、跨写法**都成立：参数换行、写成关键字形参（`lpWindowName=`）、
//   带 `f` / `r` / `b` 前缀、尾部链式调用（`.strip()`）四种形态都要抓到——
//   放过任何一种，下一次踩坑就从「红」退化成「静默跳过」。
// ✓ 判据（页面级，仅 `.mjs`）：文案被当成选择器或判定键的两族形态同样转红——
//   ① 文本引擎：串里的 `text=` 前缀（只认「前一个字符是引号」与 `>> ` 链后两种位置——不收边界
//   就会把属性名、查询串里的 `text=` 子串一起收进来）、
//   `:text()` / `:text-is()` / `:text-matches()` / `:has-text()`、`.getByText()` 一族的首参、
//   `.getByRole()` 的 `name:`；载荷剥掉 `${…}` 插值后仍非空即违规（引擎能匹配的只有可见文案）。
//   ② 读 DOM 可见文案再与字面量判等：读取位（`.textContent` / `.innerText` / `.placeholder` /
//   `.title` / `.getAttribute("aria-label"|"title"|"placeholder")`，字面量在左右两侧同形）后跟
//   `==` 系比较符（允许中间夹 `.trim()`）或 `includes` / `startsWith` / `endsWith` 的字面量实参，
//   且该字面量**含非 ASCII** 才算违规。
//   依据：纯 ASCII 在同一位置上是脚本自产的机器标记（`"B14-RED"` 一类写进 `document.title` 的
//   哨兵、协议键、控件 id），非 ASCII 才一定是界面文案。
//   ✗ 不得把 ② 放宽成「行内出现中文即红」——i18n 验证脚本里的中文是**被检对象与夹具**，
//   一刀切会把它们整批判红。
//   ✗ 页面级判据只接 `.mjs`：两族的键都在浏览器侧 JS 里；`.py` 侧同形要先穿过外层串，而 Python
//   的 `{x}` 插值与本判据只剥的 `${x}` 不同形 ⇒ 照搬会把取值插值判成写死的文案。
// 依据：窗口级这条缺陷在本仓真发生过——三个脚本用同一句标题取弹窗句柄，界面切到英文后拿到
//   0 句柄，判据不是「红」而是**静默跳过**。页面级是同一件事换了 API：`FindWindow` 换成
//   `locator("text=…")` 改不掉「键随界面语言变」，故现状为零也要落这道防线。
//   ✗ 光靠脚本注释拦不住下一次，故进闸门。
// 位置：取值的唯一口径是 locales 包的 `popup.title`，判据全文写在
//   `tools/local/` 里 `find_popup_window` 的 docstring（三处同口径）。
//   注释/字符串的屏蔽与括号配对复用第 7 类的 `maskComments` / `matchArgs` / `splitArgs`，
//   ✗ 不得在本类另写一套剥离逻辑。
{
  // 本仓真实用到的窗口类名：资源管理器的主/副屏任务栏 + 本应用自绘的两个窗类。
  const CLASS_OK = new Set([
    "Shell_TrayWnd",
    "Shell_SecondaryTrayWnd",
    "PeriTrayTaskbarWidget",
    "PeriTrayZOrderIntruder",
  ]);
  // `(?:W|A)?` 而非 `W`：本仓当前只用 W 版，放过无后缀版就是留一处盲区。
  const CALL_RE = /\bFindWindow(?:Ex)?(?:W|A)?\s*\(/g;
  const LOCAL_DIR = path.join(ROOT, "tools", "local");
  // ✓ 词法表按后缀选：两族共用同一套剥离与配对，只是行注释的分界不同；新增可扫后缀 = 加一行。
  const SCAN_LEX = { ".py": PY_LEX, ".mjs": JS_LEX };

  /**
   * 把标题位归一化成「字面量内容」，不是字面量返回 `null`。
   * 剥的三样东西按判据顺序：关键字形参名 → 尾部链式调用 → 字符串前缀。
   */
  function titleLiteral(raw) {
    let a = (raw ?? "").trim();
    // 关键字形参：`lpWindowName="…"` / `windowTitle='…'`（`(?!=)` 排除 `==` 比较）
    a = a.replace(/^[A-Za-z_]\w*\s*=(?!=)\s*/, "");
    // 尾部链式调用：`"…".strip()` / `f"…".format(x)` —— 只摘 `.方法(…)` 这一段
    while (a.endsWith(")")) {
      let d = 0;
      let open = -1;
      for (let i = a.length - 1; i >= 0; i--) {
        if (a[i] === ")") d++;
        else if (a[i] === "(") {
          d--;
          if (d === 0) { open = i; break; }
        }
      }
      if (open < 0) break;
      const head = a.slice(0, open).replace(/\s+$/, "");
      if (!/\.[A-Za-z_]\w*$/.test(head)) break;
      a = head.slice(0, head.lastIndexOf("."));
    }
    const pm = a.match(/^([rRbBuUfF]{1,3})(?=["'])/);
    if (pm) a = a.slice(pm[1].length);
    const q = a[0];
    // 反引号是 `.mjs` 侧拼标题的常见写法；Python 无反引号串，两族共用一支不会互相放行。
    if (a.length < 2 || (q !== '"' && q !== "'" && q !== "`") || a[a.length - 1] !== q) return null;
    let inner = a.slice(1, -1);
    // f-string 的 `{expr}` 与 JS 模板的 `${expr}` 都是取值占位 ⇒ 剥后为空就放过
    if (pm && /[fF]/.test(pm[1])) inner = inner.replace(/\{[^{}]*\}/g, "");
    if (q === "`") inner = inner.replace(/\$\{[^{}]*\}/g, "");
    return inner;
  }

  // ── 页面级两族（仅 `.mjs`）──────────────────────────────────────────
  // 非 ASCII 才判红：本仓界面源语言是中文，纯 ASCII 在读取位上是脚本自产的机器标记。
  const COPY_RE = /[^\x20-\x7e]/;
  const ENGINE_RES = [
    // `text=` 只认串首（前一个字符是引号）与 `>> ` 链后两种位置。
    /(?:["'`]|>>\s*)text=([^"'`\n]+)/g,
    /:(?:has-)?text(?:-is|-matches)?\(\s*\\?["'`]?([^"'`\n)]+)/g,
    /\.getBy(?:Text|Label|Placeholder|Title|AltText)\s*\(\s*(?:new\s+RegExp\(\s*)?\\?["'`]([^"'`\n]+)/g,
    /\.getByRole\s*\([^)]*\bname\s*:\s*(?:new\s+RegExp\(\s*)?\\?["'`]([^"'`\n]+)/g,
  ];
  const READ_RE =
    /\.\s*(?:textContent|innerText|placeholder|title)\b|\.getAttribute\s*\(\s*\\?["'](?:aria-?label|title|placeholder)\\?["']\s*\)/g;
  // 读取位之后的判定形态；`trim()` 中缀让 `el.textContent.trim() === "…"` 同判。
  const JUDGE_TAIL_RE =
    /^(?:\s*\.\s*trim\s*\(\s*\))?\s*(?:[=!]==?)\s*\\?["'`]([^"'`\n]*)|^(?:\s*\.\s*trim\s*\(\s*\))?\s*\.\s*(?:includes|startsWith|endsWith)\s*\(\s*\\?["'`]([^"'`\n]*)/;
  const JUDGE_HEAD_RE = /\\?["'`]([^"'`\n]*)\\?["'`]\s*[=!]==?\s*[\w$. ]*$/;

  /** 载荷剥掉模板插值与首尾空白；返回空串表示「键来自变量」，按判据放过。 */
  function payloadOf(raw) {
    return (raw ?? "").replace(/\$\{[^{}]*\}/g, "").trim();
  }

  /**
   * `.mjs` 的页面级扫描：`masked` 只填白注释，CDP 求值体那种「串里再嵌串」的写法照样命中；
   * 转义引号 `\"` 由各正则的 `\\?` 负责。同一行只报一次（引擎标记与读取位可能叠在一句里）。
   */
  function scanPageTextKeys(rel, src, masked) {
    const seen = new Set();
    const pushHit = (idx) => {
      const line = src.slice(0, idx).split("\n").length;
      if (seen.has(line)) return;
      seen.add(line);
      const from = src.lastIndexOf("\n", idx - 1) + 1;
      const to = src.indexOf("\n", idx);
      errors.push(
        `tools/local/${rel}:${line} 按用户可见文案定位元素 / 判定：\n` +
          `    ${src.slice(from, to < 0 ? src.length : to).trim()}\n` +
          `    界面语言一切换就取不到东西，判据被**静默跳过**（脚本全绿 ≠ 真测过）。\n` +
          `    定位改类名 / 控件 id / data-i18n 键，连接状态取传输层的公开口——现成口径见\n` +
          `    tools/local/verify-lan-page.py 的 FIND_JS 段。`,
      );
    };
    for (const re of ENGINE_RES) {
      re.lastIndex = 0;
      let m;
      while ((m = re.exec(masked)) !== null) {
        if (payloadOf(m[1])) pushHit(m.index);
      }
    }
    READ_RE.lastIndex = 0;
    let r;
    while ((r = READ_RE.exec(masked)) !== null) {
      const tail = masked.slice(r.index + r[0].length, r.index + r[0].length + 60);
      const after = JUDGE_TAIL_RE.exec(tail);
      const before = JUDGE_HEAD_RE.exec(masked.slice(Math.max(0, r.index - 60), r.index));
      const lit = after ? (after[1] ?? after[2]) : before ? before[1] : null;
      if (lit !== null && COPY_RE.test(payloadOf(lit))) pushHit(r.index);
    }
  }

  if (fs.existsSync(LOCAL_DIR)) {
    // ✗ 不得写死脚本清单：`tools/local` 的脚本随提交增删，只按后缀扫全目录。
    for (const rel of fs.readdirSync(LOCAL_DIR).sort()) {
      const lex = SCAN_LEX[path.extname(rel)];
      if (!lex) continue;
      const src = read(path.join(LOCAL_DIR, rel));
      // 屏蔽注释与 docstring / 块注释：里面的示例文本不是调用（判据正文本身就要能引用这个坑）。
      const masked = maskComments(src, lex);
      let m;
      CALL_RE.lastIndex = 0;
      while ((m = CALL_RE.exec(masked)) !== null) {
        const start = m.index + m[0].length;
        const [argText, end] = matchArgs(src, start, lex);
        CALL_RE.lastIndex = end; // 已扫描区间不再重入，避免同一调用重复计数
        const parts = splitArgs(argText, lex);
        const lit = titleLiteral(m[0].includes("Ex") ? parts[3] : parts[1]);
        if (lit === null || !lit.trim() || CLASS_OK.has(lit)) continue;
        // 报错报到**调用起始行**：跨行调用若按右括号所在行报，指不到真正要改的那一行。
        const line = src.slice(0, m.index).split("\n").length;
        errors.push(
          `tools/local/${rel}:${line} 按用户可见文案定位窗口：` +
            `\`${src.slice(m.index, end + 1).replace(/\s+/g, " ").trim()}\`\n` +
            `    界面语言一切换就拿到 0 句柄，判据被**静默跳过**（脚本全绿 ≠ 真测过）。\n` +
            `    改按语言包取值，清单见 tools/local 里 find_popup_window 的判据。`,
        );
      }
      if (lex === JS_LEX) scanPageTextKeys(rel, src, masked);
    }
  }
}

if (errors.length) {
  console.error("检查失败:");
  for (const e of errors) console.error("  ✗ " + e);
  process.exit(1);
}
console.log("前端完整性检查通过");
