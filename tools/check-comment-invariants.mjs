/**
 * 承重注释不变量的回归闸门。
 *
 * ── 为什么需要它 ────────────────────────────────────────────────
 * 本仓**没有任何闸门检查注释内容**（`check.mjs` 只查前端完整性，
 * `doc-table-audit` 只查 `AGENTS.md` / `README.md`）。
 * 而「清理冗余注释」这件事本身有**不可逆的风险**：删掉的注释里
 * 混着两种东西 ——
 *   · 承重的判据（「✗ 持锁区不得调 `SetWindowText`」这类，删了就没人知道为什么）
 *   · 纯叙事（「报『…』」「早先写成…改成…」这类，删了只丢历史）
 * 两者在文本上**无法机械区分** ⇒ 必须先把「承重的那些」锚定成可校验的清单，
 *   否则「清理」就退化成「凭感觉删」，而删错的代价是**静默的知识丢失**。
 *
 * ── 它保证什么、不保证什么 ──────────────────────────────────────
 * 保证：登记表里的每个 (文件, 锚点) 仍在、该处 `✗`/`✓` 数量没减少、
 *         全仓总数不低于 FLOOR、`§` 指针能解析到真实章节、
 *         注释里没有白名单外符号（现值 ✓/✗/⚠/↔，唯一口径是下面的 `GLYPH_WHITELIST` 常量）/
 *         变体选择符 / 符号连用、生产注释里没有日期形态。
 * ⚠ 前四条只看 `src-tauri/src` + `tools` 的 `.rs`/`.mjs`（登记锚点靠 Rust 符号正则，
 *    前端文件没有可用锚点）；**符号体检**与**日期体检**多看 `src-tauri/dist`——
 *    符号体检还覆盖 `.js`/`.html`/`.css`、`tools/local/*.py`、`src-tauri/msix/*.ps1` 与
 *    无后缀的 `tools/pre-commit`，日期体检另补 `src-tauri/build.rs` 与 `src-tauri/tao-fork/`
 *    （完整名单就是 `REGISTRY_*` / `SYMBOL_*` / `DATE_*` 八个常量）。
 *    ⇒ 前端注释里删掉一条判据不会转红，「符号写错 / 用了 emoji / 写了日期」会。
 * ✗ **不保证**「留下的解释都是对的」—— 哪些解释值得留是判断题，只能靠评审。
 *    登记表文件头已写明这条边界，避免它被当成「注释已达标」的证明。
 *
 * 用法：`node tools/check-comment-invariants.mjs`
 */
import fs from "node:fs";
import path from "node:path";

const ROOT = path.resolve(import.meta.dirname, "..");
const REGISTRY = path.join(ROOT, "tools", "comment-invariants.txt");
const MARKERS = ["✗", "✓"];
const WIKI_DIR = path.resolve(ROOT, "..", "PeriTray.wiki");

// ✓ 登记扫描与符号体检各用一套文件集。
// ✗ 不得合并回单个 `SCAN_DIRS`：登记锚点靠下面的 Rust 符号正则，`.js`/`.html` 里
//   一条都不命中 ⇒ 整文件只落一个 `<file>` 锚，「删一条判据」退化成「报一条文件级差异」。
// 依据：断言⑤ 只依赖 `commentLines` + `GLYPH_WHITELIST`，与锚点无关，
//   所以它能覆盖 `src-tauri/dist` 而登记表不能（前端注释只有符号层面的保护）。
// ✓ 符号禁则按**语言**生效，不按后缀名生效 ⇒ 每新增一种带注释的文件形态都必须同批登记
//   进下面三个符号集之一（目录 / 后缀 / 无后缀文件），漏一种就是那种文件的注释完全脱保。
// 依据：以下四类注释今天合规，但扩名单前**一枚符号都扫不到**（按 `GLYPH_WHITELIST`
//   里的字符做 `grep -rE … | wc -l` 即可复跑核对）：`src-tauri/dist/styles/*.css` 5 行 /
//   `tools/local/*.py` 267 行 / `src-tauri/msix/*.ps1` 2 行 / `tools/pre-commit` 4 行。
// 位置：文件集口径只在这八个常量里（`DATE_*` 三个是断言⑥ 的生产侧集合，与 `SYMBOL_*` 有交集
//   但**刻意更宽**——`build.rs` 与 `tao-fork` 只做日期体检），`--write`、断言⑤、断言⑥ 都从它们派生；
//   ✗ 不得在别处再拼一份文件列表（判据与名单分两处 = 必然漂移）。
const REGISTRY_DIRS = ["src-tauri/src", "tools"];
const REGISTRY_EXTS = [".rs", ".mjs"];
const SYMBOL_DIRS = [...REGISTRY_DIRS, "src-tauri/dist", "src-tauri/msix", "src-tauri/nsis"];
const SYMBOL_EXTS = [...REGISTRY_EXTS, ".js", ".html", ".css", ".py", ".ps1", ".nsh", ".nsi"];
const SYMBOL_FILES = ["tools/pre-commit"];

const MOD_RE = /^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+([A-Za-z0-9_]+)/;
const FN_RE = /^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:unsafe\s+)?(?:const\s+|static\s+)?fn\s+([A-Za-z0-9_]+)/;
const CONST_RE = /^\s*(?:pub(?:\([^)]*\))?\s+)?(?:const|static)\s+([A-Z][A-Z0-9_]*)\s*:/;
const IMPL_RE = /^\s*impl\s/;
// ── 注释识别：块注释状态机（✗ 不是行首正则）──────────────────────
// ✓ 每行的注释文本必须由**逐字符状态机**给出：行首近似（`/^\s*(\/\/|\/\*|\*|<!--)/`）
//   只认「整行以注释符开头」，于是三类注释全漏——多行块注释的续行（`popup.css:270` 的
//   `⚠ …` 缩进续行）、行尾注释（`taskbar_widget.rs` 的 `// ✓ 用户改音量…`）、
//   以及 `.py` 的三引号 docstring。漏一类 = 那类注释里的违规符号静默放行。
// 依据：本仓实测在行首口径外还有 5 行多行 HTML 注释体、4 行 `.css` 判据、
//   1189 行 `.py` 注释、8 行带 `✓/✗/⚠` 的行尾注释完全不可见。
// 位置：词法只在这张 `LEX_BY_*` 表里，`--write` 与断言④⑤ 共用同一次扫描结果。
const LEX_C_LIKE = { line: ["//"], block: [["/*", "*/"]], str: ['"', "'", "`"] };
// ✓ `.py` 的三引号按**块注释**（进 `block`）而不是按字符串处理：docstring 写的就是判据正文，
//   按字符串跳过 ⇒ 整段脱保。代价是三引号当数据模板用的块也会被查符号——本仓只有
//   `tools/local/inject-pin-write-tests.py` 的 `RETAIN_BLOCK` 一处，内容本身合规。
const LEX_PY = { line: ["#"], block: [['"""', '"""'], ["'''", "'''"]], str: ['"', "'"] };
const LEX_CSS = { line: [], block: [["/*", "*/"]], str: ['"', "'"] };
// ⚠ HTML 只给 `<!-- -->`：两份 dist 页都是外链脚本、无内联 `<script>`/`<style>`，
//   加 C 系词法反而会把属性里的 `/` 当注释起点。
const LEX_HTML = { line: [], block: [["<!--", "-->"]], str: [] };
// ✓ `#` 系语言按**各自真实语法**给词法，✗ 不得合并成一条「有 `#` 就是行注释」：
//   POSIX shell（`tools/pre-commit`）只有行注释；PowerShell 另有块注释 `<# #>`，
//   块体里的行不含 `#` ⇒ 用 shell 词法扫 `.ps1` 会把那几行当代码放过（实测注入即漏）。
// 位置：两套词法分别由 `LEX_HASH` / `LEX_PS` 承担，选择点只有 `LEX_BY_EXT` / `LEX_BY_NAME`。
const LEX_HASH = { line: ["#"], block: [], str: ['"', "'"] };
const LEX_PS = { line: ["#"], block: [["<#", "#>"]], str: ['"', "'"] };
// ⚠ NSIS（`.nsh` / `.nsi`）行注释符是 `;` 与 `#`（上游模板即用 `#` 写分区头）、
//   块注释 `/* */`、字符串只有双引号；
//   走缺省 LEX_C_LIKE 会把整文件的 `;` 注释判据行静默漏掉。
const LEX_NSIS = { line: [";", "#"], block: [["/*", "*/"]], str: ['"'] };
const LEX_BY_EXT = {
  ".rs": LEX_C_LIKE, ".mjs": LEX_C_LIKE, ".js": LEX_C_LIKE,
  ".py": LEX_PY, ".css": LEX_CSS, ".html": LEX_HTML, ".ps1": LEX_PS,
  ".nsh": LEX_NSIS, ".nsi": LEX_NSIS,
};
// 无后缀文件按**文件名**取词法（`eachFile` 按后缀过滤，这类文件只能走 `SYMBOL_FILES`）
const LEX_BY_NAME = { "pre-commit": LEX_HASH };

/**
 * 跳过一个引号串。`'` `"` 按**单行**处理（Rust 生命周期 `\'a`、JS 撇号都不是串），
 * 未闭合就退回当普通字符，✗ 不得把后面整段吞掉；反引号可跨行。
 */
// ✓ 反引号串必须**递归跳过 `${ ... }` 里的嵌套反引号串**：`` `${x => `y`}` `` 若只按
//   「遇到第一个 ` 就收尾」处理，词法器从那里开始错位，其后所有注释行既不入登记表
//   也过不了符号体检 ⇒ 下一次 `--write` 会把「上游判据被静默脱保」当成正常下降写进 FLOOR。
// 依据：本仓实测踩中——`tools/check.mjs` 第 9 类的报错文案里一个 `` `\`${m}\`` `` 让该文件
//   尾部 5 行判据凭空消失（✓ 少 2 / ✗ 少 3），而两道闸当时全绿。
// 位置：跳过逻辑只有 `skipTemplate`/`skipBlock`/`skipString` 一份，`commentRanges` 与
//   它们互为递归；✗ 不得在别处再写一份「找闭合引号」的近似。
function skipTemplate(src, i) {
  let j = i + 1;
  while (j < src.length) {
    if (src[j] === "\\") { j += 2; continue; }
    if (src[j] === "`") return j + 1;
    if (src[j] === "$" && src[j + 1] === "{") { j = skipBraces(src, j + 1); continue; }
    j++;
  }
  return j;
}

/** 从 `{` 起跳到与之配对的 `}` 之后：模板插值里可以再有字符串、注释、嵌套模板。 */
function skipBraces(src, i) {
  let depth = 0;
  let j = i;
  while (j < src.length) {
    const c = src[j];
    if (c === "{") { depth++; j++; continue; }
    if (c === "}") {
      depth--;
      j++;
      if (depth === 0) return j;
      continue;
    }
    if (c === "`") { j = skipTemplate(src, j); continue; }
    if (c === '"' || c === "'") { j = skipString(src, j, c); continue; }
    if (c === "/" && src[j + 1] === "/") {
      const e = src.indexOf("\n", j);
      j = e < 0 ? src.length : e;
      continue;
    }
    if (c === "/" && src[j + 1] === "*") {
      const e = src.indexOf("*/", j + 2);
      j = e < 0 ? src.length : e + 2;
      continue;
    }
    j++;
  }
  return j;
}

/** 跳过 `src[i]` 处开始的字符串，返回串结束后的下标。 */
function skipString(src, i, q) {
  if (q === "`") return skipTemplate(src, i);
  let j = i + 1;
  while (j < src.length && src[j] !== "\n") {
    if (src[j] === "\\") { j += 2; continue; }
    if (src[j] === q) return j + 1;
    j++;
  }
  return i + 1;
}

/**
 * 判断 `src[i]` 处的 `/` 是正则字面量起始还是除法。
 * ✓ 按**前一个有效字符**分档：标识符 / 数字 / `)` / `]` / 引号 / `%` 收尾的按除法，
 *   `++` `--` 后缀收尾的也按除法，**表达式关键词**（`return` / `typeof` / `case` …）
 *   收尾的按正则——关键词后面是值上下文，`/` 只能是正则起点。
 * 依据：`--lex-selftest` 把这几档各钉成一条用例（`node tools/check-comment-invariants.mjs
 *   --lex-selftest`，全绿才算词法器没退化）；关键词档是实测必需的——`return /'/.test(s)`
 *   若按除法处理，正则里的 `'` 会去配注释里的撇号，整条行尾注释从登记表隐身。
 * ⚠ 残留代价（按除法处理、正则体又含引号的形态仍会漏）：`)` 之后接正则
 *   （`if (x) /re'/.test(y)`）与 `]` 之后接正则——本仓零实例，且误判成正则的代价（吞掉
 *   后文）比误判成除法大得多，故保守按除法。
 */
const REGEX_AFTER_WORDS = new Set([
  "return", "typeof", "instanceof", "in", "of", "case", "do", "else",
  "void", "delete", "throw", "yield", "await", "new",
]);
function isRegexStart(src, i) {
  let j = i - 1;
  while (j >= 0 && (src[j] === " " || src[j] === "\t" || src[j] === "\r" || src[j] === "\n")) j--;
  if (j < 0) return true;
  const c = src[j];
  if ((c === "+" || c === "-") && src[j - 1] === c) return false;
  if (/[A-Za-z]/.test(c)) {
    let k = j;
    while (k >= 0 && /[A-Za-z0-9_$]/.test(src[k])) k--;
    if (REGEX_AFTER_WORDS.has(src.slice(k + 1, j + 1))) return true;
  }
  return !/[A-Za-z0-9_$)\]"'`%]/.test(c);
}

/** 从正则起始 `/` 跳到字面量（含尾部 flags）之后；跨行未闭合就退回当普通字符。 */
function skipRegex(src, i) {
  let j = i + 1;
  let cls = false;
  while (j < src.length && src[j] !== "\n") {
    const c = src[j];
    if (c === "\\") { j += 2; continue; }
    if (cls) {
      if (c === "]") cls = false;
      j++;
      continue;
    }
    if (c === "[") { cls = true; j++; continue; }
    if (c === "/") {
      j++;
      while (j < src.length && /[a-z]/.test(src[j])) j++;
      return j;
    }
    j++;
  }
  return i + 1;
}

/** 返回源码里所有注释区间 `[起, 止)`；字符串内的注释符不算。 */
function commentRanges(src, lex) {
  const opens = new Set([
    ...lex.block.flatMap(([o]) => o[0]), ...lex.line.map((t) => t[0]), ...lex.str,
  ]);
  const ranges = [];
  let i = 0;
  while (i < src.length) {
    if (!opens.has(src[i])) { i++; continue; }
    const bk = lex.block.find(([o]) => src.startsWith(o, i));
    if (bk) {
      const j = src.indexOf(bk[1], i + bk[0].length);
      const e = j < 0 ? src.length : j + bk[1].length;
      ranges.push([i, e]);
      i = e;
      continue;
    }
    const lc = lex.line.find((t) => src.startsWith(t, i));
    if (lc) {
      const j = src.indexOf("\n", i);
      const e = j < 0 ? src.length : j;
      ranges.push([i, e]);
      i = e;
      continue;
    }
    // ✓ 只有 `lex.str` 里登记过的引号才算串起始，`/` 必须先分清**正则字面量与除法**，
    //   ✗ 不得把任意字符当定界符去找下一个同字符，也不得把 `/` 当普通字符直接放行：
    //   前者会把 `2; // ✗ 别删` 之间的内容当成串吞掉，后者会让正则字面量里的引号各自
    //   开串——`/["'`]enum\./g` 那枚反引号会一路吞到文件后段的下一个反引号。
    // 依据：按「`/` 直接放行」的变体实测该文件少算 16 枚判据符号（`tools/local/
    //   verify-enum-i18n.mjs` 全文件 40 → 24）、全仓 1788 → 1771；各档形态由
    //   `--lex-selftest` 逐条钉住，不必再靠这个数字复跑。
    // 位置：判定口径只在这里，词法表 `LEX_BY_*` 只声明每种语言有什么。
    if (src[i] === "/") { i = isRegexStart(src, i) ? skipRegex(src, i) : i + 1; continue; }
    if (!lex.str.includes(src[i])) { i++; continue; }
    i = skipString(src, i, src[i]);
  }
  return ranges;
}

/** 把注释区间摊成 `[{no, text}]`：一行只出一条，`text` 是**本行落在注释里的部分**。 */
function commentLinesOf(src, lex) {
  const ranges = commentRanges(src, lex);
  const lines = src.split("\n");
  const out = [];
  let pos = 0;
  let r = 0;
  for (let i = 0; i < lines.length; i++) {
    const end = pos + lines[i].length;
    while (r < ranges.length && ranges[r][1] <= pos) r++;
    let text = "";
    for (let k = r; k < ranges.length && ranges[k][0] < end; k++) {
      const s = Math.max(ranges[k][0], pos);
      const e = Math.min(ranges[k][1], end);
      if (s < e) text += `${text ? " " : ""}${src.slice(s, e)}`;
      if (ranges[k][1] > end) break; // 跨行块注释：同一条区间后面几行还要用
    }
    if (text.trim()) out.push({ no: i + 1, text });
    pos = end + 1;
  }
  return out;
}


/**
 * ✓ 词法器自检：每种「曾经把注释吃掉的形态」各钉一条夹具，断言 `✓` **恰好**出现在期望的
 *   行号上。依据：词法器两次因「串/注释定界误判」静默脱保（嵌套反引号、裸斜杠），而
 *   登记表按**下界**断言——漏扫不会转红，只有自检会。
 * 位置：跑法 `node tools/check-comment-invariants.mjs --lex-selftest`；新增语言或新档
 *   `/` 判档时**必须同批加一条用例**，否则该形态没有防线。
 */
const LEX_CASES = [
  { name: "行首注释", lex: LEX_C_LIKE, want: [1], lines: ["// ✓ 最简形态"] },
  {
    name: "除法后的行尾注释",
    lex: LEX_C_LIKE,
    want: [2],
    lines: ["const w = 10;", "const h = w / 2; // ✓ 除法不得吞掉后续注释"],
  },
  {
    name: "正则含引号与反引号",
    lex: LEX_C_LIKE,
    want: [1],
    lines: ['const re = /["\'`]enum\\./g; // ✓ 正则体不得开串'],
  },
  {
    name: "关键词紧邻正则",
    lex: LEX_C_LIKE,
    want: [2],
    lines: ["function f(s) {", "  return /'/.test(s); // ✓ 撇号正则：注释里也带撇号（'）才会隐身"],
  },
  {
    name: "自增后缀后的除法",
    lex: LEX_C_LIKE,
    want: [2],
    lines: ["let y = 1;", "const c = y++ / 2; // ✓ ++ 是值上下文"],
  },
  {
    name: "自减后缀后的除法",
    lex: LEX_C_LIKE,
    want: [2],
    lines: ["let y = 1;", "const c = y-- / 2; // ✓ -- 是值上下文"],
  },
  {
    name: "右括号后的除法",
    lex: LEX_C_LIKE,
    want: [1],
    lines: ["const c = (a) / 2; // ✓ ) 之后按除法"],
  },
  {
    name: "取模后的除法",
    lex: LEX_C_LIKE,
    want: [1],
    lines: ["const c = a % 2; // ✓ % 之后是值上下文"],
  },
  {
    name: "串内双斜杠不算注释",
    lex: LEX_C_LIKE,
    want: [1],
    lines: ['const u = "https://x"; // ✓ 串里的 // 不得当注释起点'],
  },
  {
    name: "嵌套模板后的注释",
    lex: LEX_C_LIKE,
    want: [1],
    lines: ["const s = `${x => `y`}`; // ✓ 嵌套反引号不得让后文隐身"],
  },
  {
    name: "未闭合单引号不得吞行",
    lex: LEX_C_LIKE,
    want: [1],
    lines: ["const a = it's fine; // ✓ 撇号不是串（Rust 生命周期同形）"],
  },
  {
    name: "块注释续行",
    lex: LEX_C_LIKE,
    want: [1, 2],
    lines: ["/* ✓ 块首行", "   ✓ 块续行 */"],
  },
  {
    name: "运行时串里的符号不算注释",
    lex: LEX_C_LIKE,
    want: [],
    lines: ['const s = "文案 ✓ 属于产品文本";'],
  },
  {
    name: "py 三引号按块注释",
    lex: LEX_PY,
    want: [1, 2],
    lines: ['""" ✓ docstring 是判据正文 """', "x = 1  # ✓ 行注释"],
  },
  {
    name: "ps1 块注释体",
    lex: LEX_PS,
    want: [2],
    lines: ["<# 块首", "✓ 块体中间行", "#>"],
  },
  {
    name: "shell 没有块注释（同形写法不算注释）",
    lex: LEX_HASH,
    want: [],
    lines: ["# 行首", "✓ 这一行在 shell 里就是代码", "# 行尾"],
  },
  { name: "css 块注释", lex: LEX_CSS, want: [1], lines: [".a { /* ✓ 注释 */ }"] },
  { name: "html 注释", lex: LEX_HTML, want: [1], lines: ["<!-- ✓ 注释 -->"] },
  {
    name: "nsis 分号行注释与块续行",
    lex: LEX_NSIS,
    want: [1, 2, 3],
    lines: ["; ✓ 分号行注释", "/* ✓ 块首行", "✓ 块续行 */"],
  },
  {
    // ✓ 这条夹具按 `LEX_BY_EXT[".nsi"]` 取词法：后缀没登记时取到 undefined，
    //   commentLinesOf 直接抛错 ⇒ 自检转红，钉住「SYMBOL_EXTS 加了 .nsi 但词法表没加」的半截登记。
    name: ".nsi 后缀登记到 NSIS 词法（漏登记会回落成 C 系吃掉分号判据）",
    lex: LEX_BY_EXT[".nsi"],
    want: [1],
    lines: ["; ✓ 分号行注释"],
  },
  {
    name: "nsis # 行注释（上游模板的分区头形态）",
    lex: LEX_NSIS,
    want: [1],
    lines: ["# ✓ 井号行注释"],
  },
];

/** 跑全部夹具，返回不符项（空数组 = 全中）。✗ 不得在此 `process.exit`：常规校验也要调它。 */
function lexSelftest() {
  // ✓ 夹具条数与登记表 FLOOR 同口径按**下界**断言：空表 / 删用例都会让「全绿」变成自证。
  //   依据：本仓已踩两次「注入没命中 ⇒ 0 条不符 ⇒ 判绿」。
  const bad = LEX_CASES.length < 21
    ? [`夹具只剩 ${LEX_CASES.length} 条（下界 21）⇒ 自检本身失效，✗ 不得删用例让它变绿`]
    : [];
  for (const c of LEX_CASES) {
    const src = `${c.lines.join("\n")}\n`;
    const got = commentLinesOf(src, c.lex)
      .filter((l) => l.text.includes("✓"))
      .map((l) => l.no);
    if (got.join(",") !== c.want.join(",")) {
      bad.push(`${c.name}：期望 ✓ 落在行 [${c.want.join(",")}]，实得 [${got.join(",")}]`);
    }
  }
  return bad;
}

if (process.argv.includes("--lex-selftest")) {
  const bad = lexSelftest();
  for (const b of bad) console.log(`  · ${b}`);
  if (bad.length) {
    console.log(
      `[check-comment-invariants] ✗ 词法器自检 ${bad.length}/${LEX_CASES.length} 条不符 ⇒ 有形态重新被吃掉，` +
        `这些行上的判据既不入登记表也过不了符号体检`,
    );
    process.exit(1);
  }
  console.log(`[check-comment-invariants] 词法器自检通过（${LEX_CASES.length} 条形态全中）`);
  process.exit(0);
}

function eachFile(dir, exts, out = []) {
  for (const e of fs.readdirSync(dir, { withFileTypes: true })) {
    const p = path.join(dir, e.name);
    if (e.isDirectory()) {
      if (e.name === "target" || e.name === "node_modules") continue;
      eachFile(p, exts, out);
    } else if (exts.some((x) => e.name.endsWith(x))) {
      out.push(p);
    }
  }
  return out;
}

/** 扫一个文件，返回 Map<锚点, Map<标记, 次数>> 与该文件的注释行数组。 */
function scanFile(abs) {
  const rel = path.relative(ROOT, abs).replace(/\\/g, "/");
  const src = fs.readFileSync(abs, "utf-8");
  const lines = src.split("\n");
  const lex = LEX_BY_EXT[path.extname(abs)] || LEX_BY_NAME[path.basename(abs)] || LEX_C_LIKE;
  const commentByLine = new Map(commentLinesOf(src, lex).map((c) => [c.no, c.text]));
  const marks = new Map();
  const commentLines = [];
  // ⚠ 两种合成锚按名字检索源码都会落空，语义各自如下：
  //   `<file>` = 该注释位于本文件**第一条被识别符号声明行之前**，同文件后面照样可以有
  //     具名锚（账本里 `events.rs` 既有 `<file>` 两行、也有 `const FORWARDED_EVENTS` 等）；
  //   `X impl` = 上一条被识别符号 `X` 之后出现过 impl 行，`X` 与该 impl **不必有隶属关系**
  //     （账本里 `model.rs` 的 `const REMOTE_PROTOCOL_VERSION impl`：常量在文件级，
  //     紧接的 impl 是 `impl LanError`），块内有名字的项会另起锚。
  // ✗ 不得据此判「这条判据本来没登记」。
  let anchor = "<file>";
  for (let i = 0; i < lines.length; i++) {
    const l = lines[i];
    let m = MOD_RE.exec(l);
    if (m) anchor = `mod ${m[1]}`;
    else if ((m = FN_RE.exec(l))) anchor = `fn ${m[1]}`;
    else if ((m = CONST_RE.exec(l))) anchor = `const ${m[1]}`;
    else if (IMPL_RE.test(l)) anchor = `${anchor.split(" fn ")[0]} impl`;
    // ✓ 锚点行自己的行尾注释也要计入：`fn x() { // ✗ …` 的判据就挂在被保护的符号上，
    //   旧口径在锚点行 `continue` ⇒ 这类判据既不入登记表也过不了符号体检。
    const text = commentByLine.get(i + 1);
    if (text === undefined) continue;
    // ✓ 注释行带行号：断言⑤（符号体检）需要报到 file:line
    commentLines.push({ no: i + 1, text });
    // ✓ 每个标记按**注释行**计入，同一行同一符号只记一次（一行里两种符号齐备则各记 1）。
    // 依据：AGENTS「符号只许三种含义」节明文「登记表按『含符号的注释行』计数」；按出现
    //   次数计数会把**提及**符号的说明文字（本文件头部与断言⑤ 的判据句就有）算成额外判据，
    //   改一句解释文字即可让断言③ 报「该处判据被删」⇒ 假红会把人训练成无视这道闸。
    // 位置：「连用 / 同行多符号」的禁则由下面的符号体检（STACK_RE）拦，不靠计数口径兜。
    for (const k of MARKERS) {
      if (!text.includes(k)) continue;
      const byMark = marks.get(anchor) || new Map();
      byMark.set(k, (byMark.get(k) || 0) + 1);
      marks.set(anchor, byMark);
    }
  }
  return { rel, marks, commentLines };
}

function scanSet(dirs, exts, into) {
  for (const dir of dirs) {
    const abs = path.join(ROOT, dir);
    if (!fs.existsSync(abs)) continue;
    for (const f of eachFile(abs, exts)) {
      const r = scanFile(f);
      // 两套文件集有重叠（`tools` 同时属于两边）：重叠文件复用同一份记录，不重扫。
      if (!into.has(r.rel)) into.set(r.rel, r);
    }
  }
  return into;
}

// ── 扫全仓 ──
// 登记表与 FLOOR 只认 `scanned`（`REGISTRY_DIRS` 口径），
// 断言⑤ 走 `symbolScanned`（多看得见 `src-tauri/dist`）。
// ✓ 每次常规校验先跑词法器自检：词法器漏扫 ⇒ 登记表与符号体检同时失真，✗ 不得只在
//   `--lex-selftest` 里跑（没人会单独想起它）。
{
  const bad = lexSelftest();
  if (bad.length) {
    for (const b of bad) console.log(`  · ${b}`);
    console.log("[check-comment-invariants] ✗ 词法器自检不符 ⇒ 登记表数字不可信，先修词法器");
    process.exit(1);
  }
}

const scanned = scanSet(REGISTRY_DIRS, REGISTRY_EXTS, new Map());
let total = 0;
for (const rec of scanned.values()) {
  for (const byMark of rec.marks.values()) {
    for (const n of byMark.values()) total += n;
  }
}
const symbolScanned = scanSet(SYMBOL_DIRS, SYMBOL_EXTS, new Map(scanned));
for (const rel of SYMBOL_FILES) {
  const abs = path.join(ROOT, rel);
  if (!fs.existsSync(abs)) continue;
  const r = scanFile(abs);
  if (!symbolScanned.has(r.rel)) symbolScanned.set(r.rel, r);
}


// ── --write：用当前扫描结果重写登记表（**唯一来源**，避免两套扫描逻辑漂移）──
if (process.argv.includes("--write")) {
  const rows = [];
  for (const rec of scanned.values()) {
    for (const [anchor, byMark] of rec.marks) {
      for (const [mark, n] of byMark) rows.push([rec.rel, anchor, mark, n]);
    }
  }
  rows.sort((a, b) => (a[0] + a[1]).localeCompare(b[0] + b[1]) || a[2].localeCompare(b[2]));
  const head = fs
    .readFileSync(REGISTRY, "utf-8")
    .split("\n")
    // ✗ FLOOR 行是尾部元数据、每次重写都会新追加一份——必须排除，否则旧 FLOOR
    //   会并进 head，每次重生成累积一条重复 FLOOR（实测：1308/1311 两条并存）。
    .filter((l) => l.startsWith("#") && !l.startsWith("# FLOOR"))
    .join("\n");
  const body = rows.map(([f, a2, mk, n]) => `${f}\t${a2}\t${mk}\t${n}`).join("\n");
  // ✓ `--write` 必须把**下降**逐条打出来：FLOOR 由本次扫描重算，静默重写等于让
  //   「上游判据消失」的证据当场蒸发（词法器错位时曾一次吞掉 5 行判据而无人看见）。
  // 依据：断言③ 只在**校验模式**比对登记表，`--write` 路径自己就是唯一口径。
  // 位置：下降口径与断言③ 同源——都按 `文件 @ 锚点 标记` 逐行比，含整行消失。
  const prev = new Map();
  let prevFloor = 0;
  for (const l of fs.readFileSync(REGISTRY, "utf-8").split("\n")) {
    const p = l.split("\t");
    if (p[0] === "# FLOOR") prevFloor = +p[2] || 0;
    else if (p.length === 4) prev.set(`${p[0]} @ ${p[1]} ${p[2]}`, +p[3]);
  }
  const drops = [];
  for (const [key, n] of prev) {
    const cur = rows
      .filter((r) => `${r[0]} @ ${r[1]} ${r[2]}` === key)
      .reduce((s, r) => s + r[3], 0);
    if (cur < n) drops.push(`  ↓ ${key}: ${n} → ${cur}`);
  }
  fs.writeFileSync(REGISTRY, `${head}\n\n${body}\n\n# FLOOR\t✗+✓ 总数下界\t${total}\n`);
  console.log(`[check-comment-invariants] 已重写登记表：${rows.length} 个锚条目，FLOOR=${total}`);
  if (drops.length || total < prevFloor) {
    console.log(`[check-comment-invariants] ⚠ 本次重写让 ${drops.length} 处判据计数下降` +
      `（FLOOR ${prevFloor} → ${total}）——确认是「删了判据」而不是「判据没被扫到」：`);
    for (const d of drops) console.log(d);
  }
  process.exit(0);
}

// ── 读登记表 ──
if (!fs.existsSync(REGISTRY)) {
  console.error("✗ 缺少 tools/comment-invariants.txt（承重不变量登记表）");
  process.exit(1);
}
const regText = fs.readFileSync(REGISTRY, "utf-8");
const entries = [];
let floor = null;
for (const raw of regText.split("\n")) {
  if (!raw) continue;
  // ✗ FLOOR 行以 `#` 开头（它是注释性元数据），**必须在跳过注释之前解析** ——
  //   先跳注释再解析的话，FLOOR 行永远读不到（恒报「没有 FLOOR 行」）。
  const cols = raw.replace(/^#\s*/, "").split("\t");
  if (cols[0] === "FLOOR") {
    floor = Number(cols[cols.length - 1]);
    continue;
  }
  if (raw.startsWith("#")) continue;
  const parts = cols;
  if (parts.length < 4) continue;
  entries.push({ file: parts[0], anchor: parts[1], mark: parts[2], n: Number(parts[3]) });
}
if (floor === null || !Number.isFinite(floor)) {
  console.error("✗ 登记表里没有 FLOOR 行");
  process.exit(1);
}

// ── 断言 ①②③ ──
const problems = [];
for (const e of entries) {
  const rec = scanned.get(e.file);
  if (!rec) {
    problems.push(`${e.file}：登记表引用的文件已不存在`);
    continue;
  }
  const byMark = rec.marks.get(e.anchor);
  if (!byMark) {
    problems.push(`${e.file}：锚点 \`${e.anchor}\` 已不存在（符号被删或改名）`);
    continue;
  }
  const have = byMark.get(e.mark) || 0;
  if (have < e.n) {
    problems.push(
      `${e.file} @ ${e.anchor}：${e.mark} 由 ${e.n} 降到 ${have} ⇒ 该处的判据被删了`,
    );
  }
}
if (total < floor) {
  problems.push(`全仓 ${MARKERS.join("+")} 总数 ${total} < 下界 ${floor} ⇒ 有承重判据被删`);
}

// ── 断言 ④：`§` 指针可解析 ──
// ⚠ Wiki 目录不在主仓内（`../PeriTray.wiki`），缺失时**降级为 INFO**而不是硬失败
//    ——「拿不到输入」不等于「有问题」，也不等于「没问题」。
const pointers = new Map();     // `${page}|${sec}`
let barePointers = 0;
// ✗ 指针校验**只硬校验显式带 `Wiki NN` 前缀的**：裸 `§x.y` 无法判定指向哪份文档
//   （`Spec §0.4` 这类外部文档指针混进去会把校验判死），
//   报 INFO 而不是失败 —— 「拿不到输入」不等于「有问题」。
const PTR_RE = /Wiki\s*(\d{2})[^\n]{0,16}?§(\d+(?:\.\d+)*)/g;
const BARE_RE = /§(\d+(?:\.\d+)*)/g;
for (const rec of scanned.values()) {
  for (const { text } of rec.commentLines) {
    PTR_RE.lastIndex = 0;
    let m;
    while ((m = PTR_RE.exec(text)) !== null) pointers.set(`${m[1]}|${m[2]}`, 1);
    BARE_RE.lastIndex = 0;
    const masked = text.replace(PTR_RE, " ");
    while (BARE_RE.exec(masked) !== null) barePointers++;
  }
}
const info = [];
if (fs.existsSync(WIKI_DIR)) {
  const headings = new Map();   // `${page}|${secTop}` -> 真实标题串
  for (const f of fs.readdirSync(WIKI_DIR)) {
    const mm = /^(\d{2})-.+\.md$/.exec(f);
    if (!mm) continue;
    const page = mm[1];
    const txt = fs.readFileSync(path.join(WIKI_DIR, f), "utf-8");
    for (const h of txt.split("\n")) {
      const hm = /^#{2,4}\s+(\d+(?:\.\d+)*)/.exec(h);
      if (hm) headings.set(`${page}|${hm[1]}`, h.trim());
    }
  }
  for (const key of pointers.keys()) {
    const [page, sec] = key.split("|");
    const top = sec.split(".")[0];
    if (!headings.has(`${page}|${sec}`) && !headings.has(`${page}|${top}`)) {
      problems.push(
        `代码注释里的指针 \`§${sec}\`（默认指 Wiki ${page}）在 Wiki 里查不到对应章节`,
      );
    }
  }
  info.push(
    `已校验 ${pointers.size} 个带 Wiki 前缀的 § 指针（Wiki 目录存在）；` +
      `另有 ${barePointers} 处裸 §x.y 指向别处（Spec 等），未校验`,
  );
} else {
  info.push(
    `✗ 指针校验**已跳过**：找不到 ${WIKI_DIR} —— 属「拿不到输入」，既不算通过也不算失败`,
  );
}

// ── 断言 ⑤：注释符号体检（白名单外 emoji / 变体选择符 / 符号连用）──
// ✓ 判据：注释里只许 ✓ / ✗ / ⚠（承重与事实）与 ↔（排版箭头，与 → ⇒ 同类的
//   文字字形，非 emoji 呈现），其余 Extended_Pictographic 一律拦。
//   变体选择符 U+FE0F 也拦——带 VS16 的 ⚠ 是 emoji 呈现，裸字符是唯一合规形态。
//   同一符号双写、或 ✓ 与 ✗ 相邻连用（含仅隔空格的形态）拦：一行只写一条判据，
//   同行多符号会让「按行锚定的登记表」与判据条目对不上号。
//   ⚠ `STACK_RE` 只命中紧邻形态——被正文隔开的同行多判据不会转红，那一档靠评审兜；
//   加宽正则会把存量一次刷红，等于把评审禁则硬接成闸门，故禁则宽于闸门；
//   ⚠ 加宽还会命中本文件解释连用的那几行（它们自己就是两种符号同形）⇒ 真要加宽
//     须同批给闸门文件加豁免。
// ✓ 本条走 `SYMBOL_DIRS` 口径（含 `src-tauri/dist` 的 `.js`/`.html`/`.css` 与
//   `tools/local/*.py`）——它与锚点无关，多覆盖一处只会多报，
//   不会像登记表那样把粒度稀释成 `<file>`。
const GLYPH_WHITELIST = new Set([0x2713, 0x2717, 0x26a0, 0x2194]);
// 报错文案里的清单从常量派生：手抄一份字符清单，常量改了它不会转红。
const GLYPH_WHITELIST_TEXT = [...GLYPH_WHITELIST].map((c) => String.fromCodePoint(c)).join(" ");
const STACK_RE = /✓\s*✓|✗\s*✗|⚠\s*⚠|✗\s*✓|✓\s*✗/;
for (const rec of symbolScanned.values()) {
  for (const { no, text } of rec.commentLines) {
    let reported = false;
    for (const ch of text) {
      const cp = ch.codePointAt(0);
      if (cp === 0xfe0f) {
        problems.push(`${rec.rel}:${no} 注释含变体选择符 U+FE0F——⚠ 等符号必须用裸字符`);
        reported = true;
        break;
      }
      if (/\p{Extended_Pictographic}/u.test(ch) && !GLYPH_WHITELIST.has(cp)) {
        problems.push(`${rec.rel}:${no} 注释含未放行符号 U+${cp.toString(16)}（只拦 emoji 呈现类；白名单 ${GLYPH_WHITELIST_TEXT}）`);
        reported = true;
        break;
      }
    }
    if (!reported && STACK_RE.test(text)) {
      problems.push(`${rec.rel}:${no} 符号连用（同行至多一个）`);
    }
  }
}

// ── 断言 ⑥：生产注释禁日期形态 ──────────────────────────────────
// ✓ 判据：`DATE_DIRS` 里的注释文本不得出现 `20YY-MM` / `20YY-MM-DD`；要留时间线一律进 Wiki，
//   代码里最多留一句 `→ Wiki NN §x.y`。
// 依据：日期记的是「当时怎么推出来的」，属演进史——它随分支前进腐烂（写「HEAD」的集合端点
//   实测已从 70 枚漂到 360 枚，见 `check-i18n.mjs` 盲区量级那条），且删掉日期不影响判据成立。
//   ⚠ 裸年份（`2026`）与平台构建号（`26300`）不在此列——它们是**可复核的事实依据**，
//   删掉反而让「为什么不能用魔数」失去数字，故正则要求 `20\d{2}` 后**必须紧跟 `-`**。
// ✓ 位置：日期形态只在下面四个常量里，✗ 不得在文档里另抄一份正则（双源必然漂移）。
// ⚠ `tools/` 不在口径内：一次性验收脚本的日期与提交号是「证据位置」本身（AGENTS 注释三段
//   里的「位置」段），钉成硬零会毁掉可复核性；而且本条的夹具自己就得含日期。
const DATE_DIRS = ["src-tauri/src", "src-tauri/dist", "src-tauri/nsis"];
// ✓ 生产侧还有两处不在 `SYMBOL_DIRS` 里、必须单独补扫：`src-tauri/build.rs`（仓根单文件）
//   与 `src-tauri/tao-fork/`（vendored 树——上游文件不受本仓符号纪律约束，故**不进**符号体检，
//   但我们自己加的中文注释里的日期照样属演进史）。
//   依据：实测 fork 的 112 个 `.rs` 只有 1 处日期命中 ⇒ 纳入只多一次剥离。
//   位置：文件集仍走 `scanSet` / `scanFile` 与 `SYMBOL_EXTS`，✗ 不另写一套读取与后缀表。
const DATE_EXTRA_DIRS = ["src-tauri/tao-fork"];
const DATE_EXTRA_FILES = ["src-tauri/build.rs"];
// ⚠ 区间写法（夹具钉住的两向边界）：`2020-2025` **不命中**——四位年份后没有 `-NN` 续接，
//   而 `(?:-\d{2}){1,2}` 的下限是 1；`2025-27` **命中**——两位结尾恰好像「年-月」。
//   后者是假红方向（改写成「2025 至 2027」即解），✗ 不得为它放宽正则：放宽会连带漏掉 `2026-11`。
const DATE_RE = /\b20\d{2}(?:-\d{2}){1,2}\b/g;
// ✓ 夹具是这条断言的**正向对照**：词法器一旦把某种注释形态吃掉，生产侧扫描会「零命中」
//   并判绿——只有夹具按形态逐条要求命中数，才能区分「确实干净」与「没扫到」。
//   依据：本仓已因「嵌套反引号模板让文件尾部 5 行判据凭空消失」踩过一次假绿。
const DATE_CASES = [
  { name: "行注释里的完整日期", lex: LEX_C_LIKE, lines: ["let _ = 1; // 记于 2026-09-28"], want: 1 },
  { name: "块注释续行里的年月", lex: LEX_C_LIKE, lines: ["/* 首行", " * 2026-11 实测否决", " */"], want: 1 },
  { name: "HTML 注释", lex: LEX_HTML, lines: ["<div></div>", "<!-- 用户 2026-09-28 要求 -->"], want: 1 },
  { name: "字符串字面量不算", lex: LEX_C_LIKE, lines: ['const V: &str = "2026-09-28";'], want: 0 },
  { name: "裸年份与构建号不算", lex: LEX_C_LIKE, lines: ["// 26300 与 2026 都不是日期"], want: 0 },
  { name: "四位年份区间不算日期", lex: LEX_C_LIKE, lines: ["// 覆盖 2020-2025 与 2021-2024 两段"], want: 0 },
  { name: "两位结尾的区间按年月命中", lex: LEX_C_LIKE, lines: ["// 区间 2025-27 会被当成年月"], want: 1 },
  { name: "nsis 分号注释里的日期", lex: LEX_NSIS, lines: ["; 记于 2026-09-28"], want: 1 },
];

/** 跑日期夹具，返回不符项（空数组 = 全中）。✗ 不得在此 `process.exit`：断言⑥ 每次都要调它。 */
function dateSelftest() {
  // ✓ 条数按下界断言（同 `lexSelftest`）：删夹具会让自检当场失效。
  const bad = DATE_CASES.length < 8
    ? [`日期夹具只剩 ${DATE_CASES.length} 条（下界 8）⇒ 自检本身失效，✗ 不得删用例让它变绿`]
    : [];
  for (const c of DATE_CASES) {
    const src = `${c.lines.join("\n")}\n`;
    // ✓ 每次现取新正则对象：带 `g` 的共享正则在 `matchAll` / `test` 之间保留 `lastIndex`。
    const re = new RegExp(DATE_RE.source, "g");
    const got = commentLinesOf(src, c.lex)
      .reduce((n, l) => n + [...l.text.matchAll(re)].length, 0);
    if (got !== c.want) bad.push(`${c.name}：期望命中 ${c.want} 处，实得 ${got}`);
  }
  return bad;
}

{
  const bad = dateSelftest();
  if (bad.length) {
    for (const b of bad) console.log(`  · ${b}`);
    console.log("[check-comment-invariants] ✗ 日期夹具不符 ⇒ 断言⑥ 的零命中不可信，先修扫描");
    process.exit(1);
  }
  // ✓ 记录集从 `symbolScanned` 复用（同一份注释行与行号），补扫部分才新建：
  //   两处集合合成一个 Map，✗ 不得对同一文件扫两遍（口径漂移就从这里开始）。
  const dateRecs = new Map();
  for (const [rel, rec] of symbolScanned) {
    if (DATE_DIRS.some((d) => rel.startsWith(`${d}/`))) dateRecs.set(rel, rec);
  }
  scanSet(DATE_EXTRA_DIRS, SYMBOL_EXTS, dateRecs);
  for (const rel of DATE_EXTRA_FILES) {
    const abs = path.join(ROOT, rel);
    if (fs.existsSync(abs) && !dateRecs.has(rel)) dateRecs.set(rel, scanFile(abs));
  }
  let dateHits = 0;
  for (const rec of dateRecs.values()) {
    const re = new RegExp(DATE_RE.source, "g");
    for (const { no, text } of rec.commentLines) {
      for (const m of text.matchAll(re)) {
        dateHits++;
        problems.push(`${rec.rel}:${no} 注释含日期「${m[0]}」——演进史进 Wiki，代码只留判据`);
      }
    }
  }
  // ✓ 报告必须打出「扫了几个文件 / 命中几处」：漏登记一种文件形态与真的干净，
  //   只能靠这行数字区分（同符号体检的 dist 计数口径）。
  info.push(
    `日期体检 ${dateRecs.size} 个生产文件（夹具 ${DATE_CASES.length} 条全中）命中 ${dateHits} 处`,
  );
}

// ── 报告 ──
console.log(
  `[check-comment-invariants] 登记 ${entries.length} 个锚条目；` +
    `全仓 ${MARKERS.join("+")} = ${total}（下界 ${floor}）`,
);
// ✓ 报告必须打出 dist 的命中数：「扩了却没扫到」与「扫了但零命中」都只能靠这行数字区分。
const distRecs = [...symbolScanned.values()].filter((r) => r.rel.startsWith("src-tauri/dist/"));
const distLines = distRecs.reduce((n, r) => n + r.commentLines.length, 0);
console.log(
  `[check-comment-invariants] 符号体检 ${symbolScanned.size} 个文件` +
    `（dist ${distRecs.length} 个 / ${distLines} 条注释行）`,
);
for (const s of info) console.log(`[check-comment-invariants] ${s}`);
if (problems.length) {
  console.error(`[check-comment-invariants] ✗ ${problems.length} 项不通过：`);
  for (const p of problems.slice(0, 20)) console.error(`  · ${p}`);
  if (problems.length > 20) console.error(`  …… 另有 ${problems.length - 20} 项`);
  process.exit(1);
}
console.log("[check-comment-invariants] 承重不变量登记表校验通过");
