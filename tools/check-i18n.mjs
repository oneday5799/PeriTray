// check-i18n.mjs — 语言包完整性与「UI 不许硬编码中文」的机械判据（AGENTS.md 验收纪律）
// 用法：node tools/check-i18n.mjs [--budget-write|--dup-allow-write|--selftest]
// 依赖：仅 Node 标准库；✗ 不 exec Rust——locale_codes() 口径靠读
//   `src-tauri/src/i18n.rs` 里的字符串字面量对账（读不到 ⇒ 红，脚本需同步）。
//
// ── 「非日志中文串」识别口径（唯一实现点：isUiLiteral + fileLiterals + testModMask）──
// ✓ 一条中文字面量算 UI 串，当且仅当：不在测试模块区间、不在注释、
//   且所在行或前两行不含 append_log / append_verbose_log / _log!( / println! / assert! / assert_ / panic! / frontend_log / feLog；
//   但命中 UI 汇点表（`UI_SINKS`）的行窗口**优先级更高**——汇点内的中文一律算 UI 串。
// ✓ 测试模块区间从 `#[cfg(test)]` / `#[cfg(all(test, …))]` 属性行起，到紧随的
//   `mod … {` 闭合花括号行止；✗ 不得截断到文件尾——嵌套测试模块之后还接着大段生产代码。
// ✓ 单条目 `#[cfg(test)] fn` 不豁免（其后的生产区域仍要计数）。
// ✓ 取字面量走逐字符行扫描：行注释 / 块注释状态跨行携带，rs 的 `"` 与 js 的
//   `"` `'` `` ` `` 都算字面量定界符，HTML 另分标签段 / 文本段，CSS 只取引号内的值。
//   ✗ 别在别的脚本里再写一份同口径实现。
// ⚠ 已知盲区一：日志宏窗口只回溯两行，跨三行以上的日志调用会把中文误判成 UI 串。
//   正解是判「上一行的调用括号是否仍未闭合」，未实现；判据宁可假红（收紧预算表或
//   改写成单行日志），不可假绿。反向（把 UI 串误豁免成日志）曾真实发生——`set_load_error`
//   的行恰好贴着 `standard_log!`，成品句假绿；该方向由 `UI_SINKS` 堵，不再依赖邻接运气。
// ⚠ 已知盲区二：跨行模板字符串不计——未闭合的反引号按普通代码字符处理。
//   现仓库里成对的跨行反引号全部出现在中文注释里（反引号被当引号用），
//   引入跨行态会让一个游离反引号把后续整行吞进字符串段。
// ⚠ 已知盲区三：Rust 字符字面量（`'中'`）与 CJK Ext B 起（U+20000+）不计——
//   UI 文案不走这两个通道，出现即按评审处理。
//
// ── 「首帧占位」豁免（判据 6 唯一新口径，唯一实现点：scanHtmlLine 的 exemptText）──
// ✓ HTML 里所在行含 `data-i18n` ⇒ 该行中文**整行**不计预算：文本段与属性值同等对待，
//   两者都是首帧占位（`applyI18n()` 之前不许出现空白、图标按钮不许没有可访问名）。
// ✓ 依据：图标按钮的可访问名只有 `aria-label` 一条来源；同页 settings.html:26/37/942
//   本来就带静态中文 `aria-label`，只让带标记的按钮没有名字是不一致而非设计。
// ✓ 键名里的中文不吃这条豁免：`data-i18n="中文"` 由判据 5（HTML 引用键必须双包都存在）拦住。
//   ⚠ 判据 1 的 `KEY_RE` 只校验**包里的键**（不读 HTML），故这里护住键名的是判据 5 而非判据 1。
// ✓ 依据：豁免按**行**判定 ⇒ 中文文本节点必须留在带标记的元素自身；
//   包一层子标签把中文挪到无标记的行，豁免即失效。
// ✗ 豁免不扩大到 `.js` 里的同形串（JS 侧没有首帧概念，必须走 `t()`）。
// ⚠ 代价：与标记同行的**非 i18n 属性**漏翻的硬编码中文（`title="中文"` 一类）判据 6
//   看不见，由 `--lang en-US` 真机遍与评审兜——不为此把口径拆成逐属性白名单。
// ✓ 位置：样本 S14 / S14b / S14c / S14d 双向钉住「标记行不计、无标记行计入、JS 不豁免」。
//
// ── 「同值重复 / 翻译漂移 / 尖括号」三条提示（判据 7/8/9，advisory：✗ 不得影响 exit 码）──
// ✓ 判据 7 按 {zh 值, en 值} 分组，组内 >1 键即提示；判据 8 按 zh 值分组、组内 en 取值不唯一即
//   提示（翻译漏改的信号）；判据 9 逐键查包值含 `<` 即提示——applyI18n 只有 textContent /
//   placeholder / aria-label / tip 四条通道、data-i18n-html 是禁则，含尖括号的值会原样渲染成垃圾字符。
// ✓ 7/8 的静默单位是「键对」：组内**全部**键对都在 tools/i18n-dup-allow.txt 里**且该条目
//   通过取值快照审计**才整组静默；判据 9 不认名单（含 `<` 是逐键事实，不是口径问题）。
//   依据：本仓存在刻意同值的分档键（档位取值必须可分），✗ 把判据 7 做成硬失败会逼着把
//   不同 surface 的文案合并成一键。
// ✓ 名单条目必须带取值快照（六列 TAB）。依据：条目只记键对时，「改值了案再入名单」的键对
//   对未来漂移永久失明——把值回改成刚修掉的那个错误形态，判据 7 因双值不同不报、判据 8
//   又被名单静默 ⇒ 零输出，等于让豁免名单自己撤掉刚建的守门人。
// ✓ 审计的两条反向提示各出一条：键对已不构成同值组也不构成漂移组 ⇒ 出「名单条目已失效」
//   （否则分组关系消失的条目无声僵尸化，名单只增不减）；关系仍在但取值与快照不符 ⇒ 既不
//   静默、另出「豁免已过期」并写旧快照与现值。
// ✓ 位置：静默判定的唯一入口是 makeAllowGate，快照比对只写在它内部。
//   ✗ 判据 7/8 不得各自再写一遍快照比对。
// ✓ 提示级归属只有一个常量说了算：违规的 advisory 身份由 ADVISORY_RULES 派生，出口码只认
//   splitAdvisory 的 fatal 侧。依据：「不得做成硬失败」是承重判据，字面量散布三处时改一处
//   就破功；而现网提示条数恰可为 0（名单把分组全解释掉）⇒ main 的分离路径日常不被激励，
//   只能靠 --selftest 的样本经过它。位置：归属表 = ADVISORY_RULES，分离 = splitAdvisory。
// ✓ 提示输出必须列全键名与取值——只报「有 N 组重复」不指向任何动作。
// ✓ 位置：分组口径唯一实现点是 checkDupAdvice；✗ 不得在别处再算一遍同值关系。
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

const CJK = /[\u3400-\u9fff\uf900-\ufaff]/;
const PACKS = ["src-tauri/locales/zh-CN.json", "src-tauri/locales/en-US.json"];
const KEY_RE = /^[a-z0-9]+(-[a-z0-9]+)*(\.[a-z0-9]+(-[a-z0-9]+)*){1,4}$/;
// ✓ `lang.` 是唯一豁免命名空间：末段是 ISO 语言码原形（大小写敏感），与
//   `i18n::locale_codes()` 逐字相同——前端靠 `"lang." + code` 拼键，✗ 不改键名迁就通用文法。
const LANG_KEY_RE = /^lang\.[a-z]{2}-[A-Z]{2}$/;
// ✓ 键的命名空间首段必须在本表内（判据 1 的机械来源）：确有新的 surface 时先补本表再落键。
// ✗ 不得为绕过本判据把文案塞进语义不相干的既有段。
//   ⚠ 文档里的命名空间清单落后过两次（`app.`、`dialog.` 都是先落键、无人回头补清单），
//   而闸门只读本表 ⇒ 两处不一致时以本表为准，补段名必须同步回改文档。
const NAMESPACES = [
  "app", "common", "dialog", "enum", "error", "lan", "lang", "notify",
  "popup", "settings", "taskbar", "toast", "tray",
];
const LANG_CODES = ["zh-CN", "en-US"]; // 与 src-tauri/src/i18n.rs 的 locale_codes() 文本对账
// ⚠ 匹配占位符时一律 `new RegExp(PLACEHOLDER.source, "g")` 现取新对象：带 `g` 的
//   共享正则在 `test`/`exec` 之间保留 `lastIndex`，复用常量会漏判同一 key 的第二个占位符。
const PLACEHOLDER = /\{([a-z][a-z0-9_]*)\}/g;
const DEBT_FILE = "tools/i18n-debt.txt";
const DUP_ALLOW_FILE = "tools/i18n-dup-allow.txt";
const I18N_RS = "src-tauri/src/i18n.rs";
// ✓ 提示级判据的归属表——唯一一处说了算：违规的 advisory 身份由本表派生，新增提示级判据
//   只改这里。✗ 不得在 push 处写 advisory 字面量（散布多处 ⇒ 改一处就把提示级做成硬失败）。
const ADVISORY_RULES = new Set([7, 8, 9]);
// ✓ 日志关键字必须带边界形态（`assert!` / `assert_`）：裸 `assert` 会让任意含该子串的
//   行连带豁免其后两行，把真正的 UI 文案藏进窗口里。
// ✓ 前端诊断通道必须同表在册（`frontend_log` / `feLog`）：诊断文本与后端日志同性质——
//   开发者面、不进语言包；未在册时 `feLog("中文")` 与 `invoke("frontend_log", …)` 的消息行
//   按 UI 残留计数，预算表因此永远归不到 0。位置：本表唯一消费点是 isUiLiteral 的行窗口判定。
const LOG_HINTS = ["append_log", "append_verbose_log", "_log!(", "println!", "assert!", "assert_", "panic!", "frontend_log", "feLog"];
// ✓ UI 汇点表：命中行的中文字面量**必达用户界面**，优先级高于日志豁免（判定唯一实现点
//   在 isUiLiteral，✗ 别处不得再抄一份语义）。依据：`set_load_error` 把句子存进静态、
//   `get_config_load_error` 原样送前端弹 15s toast；`showToast(` / `show_toast(` 直接进
//   通知；`TextSlot::plain` / `SlotDetail::Key` 装的是任务栏槽位键（键旁路即 UI 通道）。
// ✗ 不得把「返回值可能被显示」的一般函数塞进来——只登记现仓已核实直达用户的汇点；
//   新表面出现时同批扩本表并补 --selftest 的成对样本（豁免侧 + 命中侧各一条）。
const UI_SINKS = ["set_load_error", "show_toast(", "showToast(", "TextSlot::plain", "SlotDetail::Key"];
// UI 文件口径 = 下面每条 glob 的全部命中（✗ 不维护白名单常量：新文件必须自动进表）。
const UI_GLOBS = [
  ["src-tauri/dist", /\.html$/],
  ["src-tauri/dist/scripts", /\.js$/],
  ["src-tauri/dist/styles", /\.css$/],
  ["src-tauri/src", /\.rs$/],
];
// ✓ 已闭的文案通道后缀：`content: "中文"` 一类的 CSS 通道、模板字符串通道都靠各自那条
//   glob 在册；删掉一条 glob 时 --selftest 的口径体检按这张表兜底。
const REQUIRED_EXT = [".html", ".js", ".css", ".rs"];

const ROOT = path.resolve(import.meta.dirname, "..");

// ── 文件清单与词法扫描 ──────────────────────────────────────────────

/** UI 文件口径：逐条 glob 递归读目录、按后缀筛、拼仓库根相对路径、排序去重。
 *  ✓ 按 UI_GLOBS 顺序分组返回，--selftest 的口径体检直接读每组条数（写坏一条 glob
 *    会让整类文件静默脱离监管，样本用例看不见）。 */
function listUiFilesByGlob(root) {
  const groups = [];
  for (const [dir, re] of UI_GLOBS) {
    const hits = [];
    const abs = path.join(root, dir);
    if (fs.existsSync(abs)) {
      for (const e of fs.readdirSync(abs, { recursive: true })) {
        const relInside = String(e).replace(/\\/g, "/");
        if (!re.test(relInside)) continue;
        const absFile = path.join(abs, relInside);
        if (!fs.statSync(absFile).isFile()) continue;
        hits.push(`${dir}/${relInside}`);
      }
    }
    groups.push(hits.sort());
  }
  return groups;
}

const listUiFiles = (root) => [...new Set(listUiFilesByGlob(root).flat())].sort();

const kindOf = (rel) => (rel.endsWith(".rs") ? "rs" : rel.endsWith(".js") ? "js" : rel.endsWith(".css") ? "css" : "html");
const readLines = (abs) => fs.readFileSync(abs, "utf-8").split(/\r?\n/);

/** 从 start 处的引号读到配对闭引号；未闭合返回 null（本行余下按普通代码处理）。 */
function readQuoted(line, start, q) {
  let i = start + 1;
  while (i < line.length) {
    if (line[i] === "\\") {
      i += 2;
      continue;
    }
    if (line[i] === q) return { content: line.slice(start + 1, i), end: i + 1 };
    i += 1;
  }
  return null;
}

/** js/rs 单行扫描：返回代码段（非注释）内的字符串字面量、该行的花括号净增量、
 *  以及本行「注释起始列」（`commentAt`，Infinity = 整行到结尾都是代码）。
 *  ✓ 括号配对必须走这条同一个分词器：字符串里的 `{}`、Rust 字符字面量 `'{'`、
 *    行注释 / 块注释里的 `{}` 都会让朴素 strip 版算出假闭合点。
 *  ✓ `commentAt` 同属这把分词尺子：字符串里的 `//` 不算注释、块注释状态跨行携带，
 *    块注释若在本行闭合则其后按代码算；判据 5 的「注释不计引用」只用本字段。
 *  ⚠ 已知漏报类（判据 5 与判据 6 同向失明、无断言兜底）：本分词器不识别 js 正则字面量，
 *    正则内的转义斜杠（`/\//` 这类路径/URL 写法）被当成行注释起点 ⇒ 同行其后的真引用
 *    按注释跳过。依据：真仓现 0 例（判据 5 扫的 12 个 js 文件里字面 `\/` 计数为 0）。要补
 *    的是这把尺子对 `/` 前语境的判定并配一整批样本，✗ 不得在别处另写一份正则识别。 */
function scanCodeLine(line, st, kind) {
  const out = [];
  let depth = 0;
  let i = 0;
  let commentAt = st.block ? 0 : Infinity;
  while (i < line.length) {
    const ch = line[i];
    if (st.block) {
      if (ch === "*" && line[i + 1] === "/") {
        st.block = false;
        commentAt = Infinity;
        i += 2;
        continue;
      }
      i += 1;
      continue;
    }
    if (ch === "/" && line[i + 1] === "/") return { literals: out, depth, commentAt: i }; // 行注释到行尾
    if (ch === "/" && line[i + 1] === "*") {
      st.block = true;
      commentAt = i;
      i += 2;
      continue;
    }
    const inJs = kind === "js";
    // ✓ 反引号只对 js 生效：rs 无反引号语法，HTML 走 scanHtmlLine 另一条扫描器。
    if (ch === '"' || ((ch === "'" || ch === "`") && inJs)) {
      const r = readQuoted(line, i, ch);
      if (r) {
        out.push(r.content);
        i = r.end;
        continue;
      }
    }
    // Rust 字符字面量 `'{'`：整体跳过，既不取字面量也不计括号（生命周期 `'a` 不匹配）。
    if (kind === "rs" && ch === "'") {
      const close = i + 1 < line.length ? line.indexOf("'", i + 1) : -1;
      if (close === i + 2 || (line[i + 1] === "\\" && close > i + 2)) {
        i = close + 1;
        continue;
      }
    }
    if (ch === "{") depth += 1;
    else if (ch === "}") depth -= 1;
    i += 1;
  }
  return { literals: out, depth, commentAt };
}

/** html 单行扫描：标签外文本段 + 标签内带引号的属性值；st 携带 <!-- --> 与标签态。
 *  ✓ exemptText（所在行含 `data-i18n`）时文本段与属性值**一并**跳过，整行不计预算。
 *  ✓ 依据：图标按钮的可访问名只有 `aria-label` 一个来源，属性值不留原文 ⇒ paint→pack
 *    的 IPC 窗口内按钮处于「没有名字」状态；同页 settings.html:26/37/942 本就带静态值。
 *  ✗ 不拆成「逐属性白名单」：每加一种可译属性都要回来改闸门，不可维护。
 *  ✗ 不得挪进 scanCodeLine：豁免只挂在 html 分支，JS 侧没有首帧概念。 */
function scanHtmlLine(line, st, exemptText = false) {
  const out = [];
  let text = "";
  let i = 0;
  const flush = () => {
    if (text.trim() !== "" && !exemptText) out.push(text);
    text = "";
  };
  while (i < line.length) {
    const ch = line[i];
    if (st.block) {
      const e = line.indexOf("-->", i);
      if (e < 0) return out;
      st.block = false;
      i = e + 3;
      continue;
    }
    if (ch === "<") {
      flush();
      if (line.startsWith("<!--", i)) {
        st.block = true;
        i += 4;
        continue;
      }
      st.tag = true;
      i += 1;
      continue;
    }
    if (st.tag) {
      if (ch === ">") {
        st.tag = false;
        i += 1;
        continue;
      }
      if (ch === '"' || ch === "'") {
        const r = readQuoted(line, i, ch);
        if (r) {
          if (!exemptText) out.push(r.content);
          i = r.end;
          continue;
        }
      }
      i += 1;
      continue;
    }
    text += ch;
    i += 1;
  }
  flush();
  return out;
}

/** css 单行扫描：只取引号内的值——`content: "中文"` 是 CSS 唯一的用户可见文案通道；
 *  CSS 块注释跨行携带并豁免，选择器 / 属性名 / 未加引号的字体名一律不计。 */
function scanCssLine(line, st) {
  const out = [];
  let i = 0;
  while (i < line.length) {
    const ch = line[i];
    if (st.block) {
      if (ch === "*" && line[i + 1] === "/") {
        st.block = false;
        i += 2;
        continue;
      }
      i += 1;
      continue;
    }
    if (ch === "/" && line[i + 1] === "*") {
      st.block = true;
      i += 2;
      continue;
    }
    if (ch === '"' || ch === "'") {
      const r = readQuoted(line, i, ch);
      if (r) {
        out.push(r.content);
        i = r.end;
        continue;
      }
    }
    i += 1;
  }
  return out;
}

/** 判据 6 的行窗口口径：所在行或前两行含日志宏 / assert / panic 关键字 ⇒ 不算 UI 串；
 *  但**字面量所在行自己**命中 `UI_SINKS` ⇒ 即便贴着日志宏也照判 UI（汇点优先——
 *  存进 `set_load_error` 的句子必然流向用户，日志邻接不得把它豁免掉）。
 *  ✓ 汇点只看本行不看窗口：槽位构造行紧邻日志行是常态（a2dp_sink 实测 4 条纯日志
 *    被两行窗口误判成 UI），而「句子恰好写在汇点调用的下一行」形态现仓不存在。 */
function isUiLiteral(lines, idx0) {
  if (UI_SINKS.some((h) => lines[idx0].includes(h))) return true;
  for (let i = Math.max(0, idx0 - 2); i <= idx0; i++) {
    if (LOG_HINTS.some((h) => lines[i].includes(h))) return false;
  }
  return true;
}

/** 顶层逗号切分 cfg 条件（括号内的逗号不算分隔）。 */
function splitCfgTerms(inner) {
  const terms = [];
  let depth = 0;
  let cur = "";
  for (const ch of inner) {
    if (ch === "(") depth += 1;
    if (ch === ")") depth -= 1;
    if (ch === "," && depth === 0) {
      terms.push(cur.trim());
      cur = "";
      continue;
    }
    cur += ch;
  }
  terms.push(cur.trim());
  return terms;
}

/** cfg 条件是否「只在测试构建里成立」：`test`，或 `all(…, test, …)`（递归展开）。
 *  ✓ `any(test, …)` 与 `not(test)` 都不算——前者在非测试构建里同样编译，后者是生产分支。 */
function isTestCond(inner) {
  const terms = splitCfgTerms(inner);
  if (terms.length === 1) {
    const m = /^all\((.*)\)$/.exec(terms[0]);
    if (m) return isTestCond(m[1]);
    return terms[0] === "test";
  }
  return terms.some((t) => t === "test");
}

/** 属性行是否 `#[cfg(test)]` / `#[cfg(all(test, …))]` 形态。 */
function isTestAttrLine(line) {
  const m = /^\s*#\[cfg\((.*)\)\]\s*$/.exec(line);
  return m ? isTestCond(m[1]) : false;
}

const MOD_OPEN_RE = /^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+[A-Za-z0-9_]+\s*\{/;

/** 属性行之后 `mod … {` 的行号：中间只允许属性行 / 文档行 / 空行，最远 4 行；否则返回 -1。
 *  ✓ 只认「属性 + 模块」这一种形态：`#[cfg(test)] fn` 单条目返回 -1，其后的生产区域不受豁免。 */
function findTestModLine(lines, i) {
  if (!isTestAttrLine(lines[i])) return -1;
  for (let j = i + 1; j <= Math.min(lines.length - 1, i + 4); j++) {
    const l = lines[j];
    if (l.trim() === "" || /^\s*(\/\/\/|#!?\[)/.test(l)) continue;
    return MOD_OPEN_RE.test(l) ? j : -1;
  }
  return -1;
}

/** Rust 测试模块豁免掩码：mask[i] 为真 ⇒ 第 i 行落在「属性行 … 模块闭合花括号行」区间内。
 *  ✓ 闭合点由 scanCodeLine 的花括号净增量推出，从 `mod … {` 行累计回到该行的起始深度为止；
 *  ⚠ 花括号不配对（未闭合 raw string 等）时区间延伸到文件尾，两条判据付出的代价**不对称**：
 *    判据 6 少计裸中文 ⇒ 撞上「条数 < 预算」分支当场转红，「宁严不松」只在这一侧成立；
 *    转红以**既有预算表**为前提，同一变体顺手 `--budget-write` 会把错数冻进表里、红就此消失。
 *    判据 5 把该区间内的引用一并豁免 ⇒ 静默漏报，没有任何断言会红。
 *    自查：临时去掉 `checkRefs` 里按 `mask[no]` 跳过的那一行再跑判据 5——报错集合**必然**有增量
 *    （测试区自己的引用被解开），只有新增报错的行号落在 `mod tests` 起点**之前**才算区间越界。 */
function testModMask(lines) {
  const mask = new Array(lines.length).fill(false);
  const st = { block: false };
  let depth = 0;
  let open = null;
  for (let i = 0; i < lines.length; i++) {
    if (!open) {
      const j = findTestModLine(lines, i);
      if (j >= 0) open = { modLine: j, base: depth };
    }
    if (open) mask[i] = true;
    depth += scanCodeLine(lines[i], st, "rs").depth;
    if (open && i >= open.modLine && depth <= open.base) open = null;
  }
  return mask;
}

/** 扫一个 UI 文件，返回「非日志中文字面量」清单 [{no, text}]（判据 6 的计数来源）。 */
function fileLiterals(rel, lines) {
  const kind = kindOf(rel);
  const st = { block: false, tag: false };
  const mask = kind === "rs" ? testModMask(lines) : null;
  const items = [];
  for (let i = 0; i < lines.length; i++) {
    // ✓ 豁免行照样过分词器：只跳「记账」，不跳「状态」——块注释状态跨行携带，连扫描一起跳过
    //   会让其后的代码按注释算。⚠ 本行顺序**没有样本能钉**：触发它的夹具必须让块注释跨掩码
    //   边界开合，而这样的形状会连带改变掩码区间自身（实测两种顺序计数相同 ⇒ 造不出可证伪样本）。
    const segs = kind === "html"
      ? scanHtmlLine(lines[i], st, lines[i].includes("data-i18n"))
      : kind === "css"
        ? scanCssLine(lines[i], st)
        : scanCodeLine(lines[i], st, kind).literals;
    if (mask && mask[i]) continue;
    for (const seg of segs) {
      if (!CJK.test(seg)) continue;
      if (!isUiLiteral(lines, i)) continue;
      items.push({ no: i + 1, text: seg });
    }
  }
  return items;
}

// ── 判据实现（每条打印命中的文件与行）────────────────────────────────

const placeholdersOf = (s) => {
  const re = new RegExp(PLACEHOLDER.source, "g");
  const set = new Set();
  for (const m of s.matchAll(re)) set.add(m[1]);
  return set;
};

function checkPacks(cfg, errors) {
  // 判据 1：包可解析 + 键命名合规 + 取值非空 + `lang.` 键集自洽 + 与 locale_codes() 字面量对账
  const packs = {};
  const keyLines = {};
  for (const role of ["zh", "en"]) {
    const rel = cfg.packs[role];
    const abs = path.join(cfg.root, rel);
    let obj;
    keyLines[role] = [];
    try {
      keyLines[role] = readLines(abs);
      obj = JSON.parse(fs.readFileSync(abs, "utf-8"));
    } catch (e) {
      errors.push({ rule: 1, where: rel, msg: `JSON 解析失败：${e.message}`, fix: "修复语言包语法" });
      obj = null;
    }
    packs[role] = obj && typeof obj === "object" ? obj : null;
    if (!packs[role]) continue;
    const lineOf = (k) => {
      const i = keyLines[role].findIndex((l) => l.includes(`"${k}"`));
      return i >= 0 ? `${rel}:${i + 1}` : rel;
    };
    for (const [k, v] of Object.entries(packs[role])) {
      const isLang = k.startsWith("lang.");
      if (isLang ? !LANG_KEY_RE.test(k) : !KEY_RE.test(k)) {
        errors.push({ rule: 1, where: lineOf(k), msg: `键 ${k} 违反文法（lang. 前缀只能走 LANG_KEY_RE）`, fix: "改成小写点分段，或恢复语言码原形" });
      }
      const ns = k.split(".")[0];
      if (!NAMESPACES.includes(ns)) {
        errors.push({ rule: 1, where: lineOf(k), msg: `键 ${k} 的命名空间首段「${ns}」未登记`, fix: `改用 NAMESPACES 里的段名；确有新 surface 时把「${ns}」补进 NAMESPACES 并同步文档清单` });
      }
      if (typeof v !== "string" || v.trim() === "") {
        errors.push({ rule: 1, where: lineOf(k), msg: `键 ${k} 的值必须是非空字符串`, fix: "补齐译文或删键" });
      }
    }
    const langKeys = Object.keys(packs[role]).filter((k) => LANG_KEY_RE.test(k)).sort();
    const want = LANG_CODES.map((c) => `lang.${c}`).sort();
    if (JSON.stringify(langKeys) !== JSON.stringify(want)) {
      errors.push({ rule: 1, where: rel, msg: `lang. 键集 ${JSON.stringify(langKeys)} ≠ LANG_CODES 映射 ${JSON.stringify(want)}`, fix: "lang. 键必须与 locale_codes() 一一对应" });
    }
  }

  // 判据 1 对账：脚本不 exec Rust，靠读 i18n.rs 里 locale_codes() 的字面量
  const srcAbs = path.join(cfg.root, cfg.localeSrc);
  let codes = null;
  try {
    const m = /fn\s+locale_codes\s*\(\s*\)[^{]*\{([\s\S]*?)\}/.exec(fs.readFileSync(srcAbs, "utf-8"));
    if (m) codes = [...m[1].matchAll(/"([^"]+)"/g)].map((x) => x[1]);
  } catch {
    codes = null;
  }
  if (!codes || JSON.stringify([...codes].sort()) !== JSON.stringify([...LANG_CODES].sort())) {
    errors.push({ rule: 1, where: cfg.localeSrc, msg: `locale_codes() 口径变了（源码 ${JSON.stringify(codes)} vs 脚本 ${JSON.stringify(LANG_CODES)}），脚本需同步`, fix: "同步本脚本 LANG_CODES / PACKS" });
  }

  if (!packs.zh || !packs.en) return packs;

  // 判据 2：两包键集完全一致（对称差分别列出）
  const zhKeys = new Set(Object.keys(packs.zh));
  const enKeys = new Set(Object.keys(packs.en));
  const lineOf = (role, k) => {
    const i = keyLines[role].findIndex((l) => l.includes(`"${k}"`));
    return i >= 0 ? `${cfg.packs[role]}:${i + 1}` : cfg.packs[role];
  };
  for (const k of [...zhKeys].sort()) {
    if (!enKeys.has(k)) errors.push({ rule: 2, where: lineOf("zh", k), msg: `missing in en: ${k}`, fix: "在 en-US.json 补齐该键" });
  }
  for (const k of [...enKeys].sort()) {
    if (!zhKeys.has(k)) errors.push({ rule: 2, where: lineOf("en", k), msg: `missing in zh: ${k}`, fix: "在 zh-CN.json 补齐该键" });
  }

  // 判据 3：同一 key 两包占位符集合一致（顺序无关）
  for (const k of [...zhKeys].sort()) {
    if (!enKeys.has(k)) continue;
    const vz = packs.zh[k];
    const ve = packs.en[k];
    if (typeof vz !== "string" || typeof ve !== "string") continue;
    const sz = placeholdersOf(vz);
    const se = placeholdersOf(ve);
    const diff = [...sz].filter((x) => !se.has(x)).concat([...se].filter((x) => !sz.has(x)));
    if (diff.length) {
      errors.push({ rule: 3, where: `${lineOf("zh", k)} / ${lineOf("en", k)}`, msg: `${k} 占位符集合不一致 zh{${[...sz].sort().join(",")}} vs en{${[...se].sort().join(",")}}，差集 {${diff.sort().join(",")}}`, fix: "两包同一键的占位符名必须相同" });
    }
  }

  // 判据 4：en-US 不含 CJK；例外只有 `lang.*` 自指键
  for (const [k, v] of Object.entries(packs.en)) {
    if (LANG_KEY_RE.test(k)) continue;
    if (typeof v === "string" && CJK.test(v)) {
      errors.push({ rule: 4, where: lineOf("en", k), msg: `en-US 键 ${k} 的值含中文（例外只有 lang. 自指键）`, fix: "翻成英文" });
    }
  }
  return packs;
}

const REF_I18N_QUALIFIED = /\bi18n::t(?:f)?\(\s*"([^"]+)"/g;
const REF_BARE = /(?<![\w.:])t(?:f)?\(\s*"([^"]+)"/g;
const REF_DATA_I18N = /data-i18n[a-zA-Z-]*="([^"]+)"/g;

/** 每行「注释起始列」（Infinity = 整行都是代码）。判据 5 用它把注释排除在引用之外。
 *  ✓ rs/js 直接复用 scanCodeLine —— 与判据 6 同一把分词尺子，两处的注释口径不会各自漂移。
 *  ✗ 不在这里再写一份注释判断：两份实现一旦分叉，判据 5 与判据 6 就会互相矛盾。
 *  ✓ html 只有块注释一条通道（起闭标记成对），按同一形态跨行携带 st.block。
 *  ⚠ 已知盲区：口径是「从哪一列起到行尾都是注释」这一个标量，表达不了「注释—代码—注释」，
 *    故与闭合标记同行、或同行开闭的注释**内部**键按代码处理——现仓 0 例，出现即按评审处理
 *    （宁留一条文档假红，不为此把口径拆成逐段区间表）。
 *  ⚠ 本段注释不得出现真正的注释定界符字面量：模块语法禁止 HTML 注释序列，块注释内的
 *    闭合标记也会提前结束整段。 */
function commentStops(lines, kind) {
  const st = { block: false };
  if (kind !== "html") return lines.map((l) => scanCodeLine(l, st, kind).commentAt);
  return lines.map((l) => {
    if (st.block) {
      const e = l.indexOf("-->");
      if (e < 0) return 0;
      st.block = false;
      return Infinity;
    }
    const o = l.indexOf("<!--");
    if (o < 0) return Infinity;
    if (l.indexOf("-->", o + 4) >= 0) return Infinity;
    st.block = true;
    return o;
  });
}

/** 行起始偏移表。✓ 必须由 `lines` 累加推出（行间分隔符恒 1 字符）——
 *  在原始字节上按「行长 + 1」累加会让 CRLF 文件整表行号漂移，把代码行误判成注释行。 */
function lineStarts(lines) {
  const starts = new Array(lines.length);
  let acc = 0;
  for (let i = 0; i < lines.length; i++) {
    starts[i] = acc;
    acc += lines[i].length + 1;
  }
  return starts;
}

/** 二分定位偏移所在行（0 基）。 */
function lineOf(starts, off) {
  let lo = 0;
  let hi = starts.length - 1;
  while (lo < hi) {
    const mid = (lo + hi + 1) >> 1;
    if (starts[mid] <= off) lo = mid;
    else hi = mid - 1;
  }
  return lo;
}

function checkRefs(cfg, packs, errors) {
  if (!packs.zh || !packs.en) return;
  // 判据 5：所有取文案的引用键必须存在于两份包
  for (const rel of cfg.uiFiles) {
    const kind = kindOf(rel);
    const lines = readLines(path.join(cfg.root, rel));
    // CSS 没有取文案的语法（值走判据 6 的裸中文口径），✗ 不得套用 js 的裸 `t(` 模式。
    const patterns = kind === "html"
      ? [REF_DATA_I18N]
      : kind === "rs"
        ? [REF_I18N_QUALIFIED, REF_BARE]
        : kind === "js"
          ? [REF_BARE]
          : [];
    if (!patterns.length) continue;
    const mask = kind === "rs" ? testModMask(lines) : null;
    // ✓ 必须整文件匹配再回推行号：`\s` 含换行，逐行 `matchAll` 永远够不到 `i18n::tf(` 与
    //   `"` 之间的换行。盲区量级（口径：拿生产闸门本身当 oracle——把两份包传成空表跑判据 5，
    //   逐键查有无「引用键 X 不在两份语言包」；集合取 `e45b7fa..94c7193` 的 zh 包键差集，
    //   ✓ 两端都必须钉成具体提交：写「→HEAD」会让集合随分支前进漂移、数字再也对不上）：
    //   这 70 枚新增键里判据 5 共 46 枚够不到，
    //   跨行形态 16 枚由本口径全部捞回，余 30 枚走槽位构造器、不在任何 `t()` 调用点上
    //   （由 `a2dp_sink.rs` 的槽位用例补）。
    //   ✗ 报错定位不得退化成只有文件名——判据 5 的可执行性靠行号，行号语义由 selftest
    //     的跨行样本逐字钉住（期望条目带 `where`）。
    const src = lines.join("\n");
    const starts = lineStarts(lines);
    const stops = commentStops(lines, kind);
    for (const re of patterns) {
      for (const m of src.matchAll(new RegExp(re.source, "g"))) {
        // ✓ 键偏移由命中尾部反推：三条 REF 模式的 `m[0]` 恒以键串 + 一个闭引号结尾 ⇒ 尾部
        //   回退键长必落在键串内（与键同行）。✗ 不得用 `m[0].indexOf(m[1])` 搜子串：键串与
        //   函数名同形时命中的是前缀里那一串，行号退回锚点行、列号也偏到注释判定之前。
        const keyAt = m.index + m[0].length - m[1].length;
        const no = lineOf(starts, keyAt);
        if (mask && mask[no]) continue;
        // ✓ 注释里的键名不计引用（口径与判据 6「注释不计裸中文」同向）：判定整条命中
        //   的两端——键本身、以及可能落在上一行的 `t(` 锚点，任一端在注释内就跳过。
        const anchorNo = lineOf(starts, m.index);
        if (keyAt - starts[no] >= stops[no] || m.index - starts[anchorNo] >= stops[anchorNo]) continue;
        const k = m[1];
        if (!(k in packs.zh) || !(k in packs.en)) {
          errors.push({ rule: 5, where: `${rel}:${no + 1}`, msg: `引用键 ${k} 不在两份语言包`, fix: "补键或改引用" });
        }
      }
    }
  }
}

/** 预算表取数：行格式必须严格是 `<路径>\t<非负整数>`。
 *  ✓ 非法行必须红并报到行号：`Number(" ")` 一类的静默 NaN 会让该文件同时躲过
 *    「超出」与「低于」两条比较，直接推翻表头「✗ 手改数字一律无效」。 */
function parseDebt(cfg, errors) {
  const abs = path.join(cfg.root, cfg.debt);
  if (!fs.existsSync(abs)) return null;
  const map = new Map();
  const rows = fs.readFileSync(abs, "utf-8").split(/\r?\n/);
  for (let i = 0; i < rows.length; i++) {
    const raw = rows[i];
    if (raw === "" || raw.startsWith("#")) continue;
    const m = /^([^\t]+)\t(\d+)$/.exec(raw);
    if (!m) {
      errors.push({ rule: 6, where: `${cfg.debt}:${i + 1}`, msg: `预算行格式非法（须为 <路径> TAB <非负整数>）：${JSON.stringify(raw)}`, fix: "node tools/check-i18n.mjs --budget-write 重生成" });
      continue;
    }
    map.set(m[1], Number(m[2]));
  }
  return map;
}

function checkBudget(cfg, errors) {
  // 判据 6：裸中文预算棘轮——超出红，低于也红（防「悄悄少翻」）
  const budget = parseDebt(cfg, errors);
  if (!budget) {
    errors.push({ rule: 6, where: cfg.debt, msg: "预算表不存在", fix: "node tools/check-i18n.mjs --budget-write" });
    return;
  }
  const seen = new Set();
  for (const rel of cfg.uiFiles) {
    const items = fileLiterals(rel, readLines(path.join(cfg.root, rel)));
    seen.add(rel);
    const limit = budget.get(rel);
    if (limit === undefined) {
      errors.push({ rule: 6, where: rel, msg: `不在预算表（现状 ${items.length} 条）`, fix: "node tools/check-i18n.mjs --budget-write 入表" });
      continue;
    }
    if (items.length > limit) {
      errors.push({ rule: 6, where: rel, msg: `裸中文 ${items.length} 条 > 预算 ${limit}，超出的每一串：`, fix: "迁入语言包，或确属非 UI 文案再 --budget-write", items: items.map((it) => ({ where: `${rel}:${it.no}`, text: it.text })) });
    } else if (items.length < limit) {
      errors.push({ rule: 6, where: rel, msg: `裸中文 ${items.length} 条 < 预算 ${limit}`, fix: "node tools/check-i18n.mjs --budget-write 收紧（防「悄悄少翻」）" });
    }
  }
  for (const rel of budget.keys()) {
    if (!seen.has(rel)) {
      errors.push({ rule: 6, where: cfg.debt, msg: `预算表残留已不存在的文件 ${rel}`, fix: "node tools/check-i18n.mjs --budget-write 重生成" });
    }
  }
}

/** 键对的规范形（A/B 书写顺序无关）。✓ TAB 作分隔：键名文法不含 TAB，拼成裸串会让
 *  「a|b」与「a|b|c」这类歧义键对相互碰撞。位置：名单取数与静默判定共用本函数。 */
const pairOf = (a, b) => (a <= b ? a + "\t" + b : b + "\t" + a);

/** 豁免名单取数：行格式必须严格是
 *  `<键A>\t<键B>\t<zh 快照>\t<enA 快照>\t<enB 快照>\t<理由>`；`#` 注释与空行跳过。
 *  ✓ 非法行必须提示并指到行号，且该条**不生效**：静默当成「无此条」时目标键对会重新
 *    出现在提示里（可见方向）；若宽容地把整行按首个 TAB 拆成键对，误配会静默消掉无关组。
 *  ✓ 快照列按**书写顺序**跟着自己那一侧的键（第 4 列 = 键A 的 en 值、第 5 列 = 键B 的）：
 *    A/B 顺序无关只指静默判定，不指快照列语义，否则反向书写的条目必然比对不上。 */
function parseDupAllow(cfg, out) {
  const entries = [];
  const abs = path.join(cfg.root, cfg.dupAllow);
  if (!fs.existsSync(abs)) return entries;
  const rows = fs.readFileSync(abs, "utf-8").split(/\r?\n/);
  for (let i = 0; i < rows.length; i++) {
    const raw = rows[i];
    if (raw === "" || raw.startsWith("#")) continue;
    const f = raw.split("\t");
    if (f.length !== 6 || f.slice(0, 5).some((c) => c === "") || f[5].trim() === "") {
      out.push({ rule: 7, where: `${cfg.dupAllow}:${i + 1}`, msg: `豁免行格式非法（须 <键A> TAB <键B> TAB <zh 快照> TAB <enA 快照> TAB <enB 快照> TAB <理由>）：${JSON.stringify(raw)}`, fix: "跑 node tools/check-i18n.mjs --dup-allow-write 重生快照列；该行当前未生效" });
      continue;
    }
    entries.push({ a: f[0], b: f[1], snapZh: f[2], snapEnA: f[3], snapEnB: f[4], reason: f[5], line: i + 1 });
  }
  return entries;
}

/** 名单静默判定的唯一入口：条目审计 + 键对查询都只写在这里。
 *  ✓ 在册键对**当前双包取值与快照逐字相符**才允许静默；不符 ⇒ 既不静默，另出一条「豁免
 *    已过期」指到名单行号并写旧快照与现值——快照记的是裁定当时的取值，值一改就现形。
 *  ✓ 在册键对既不构成同值组也不构成漂移组（zh 侧被改得两侧不同，或键已删）⇒ 出一条
 *    「名单条目已失效」：没有这条，快照列仍对上而分组关系已消失的条目会无声僵尸化。
 *  ✓ 同一键对重复登记 ⇒ 出一条「名单重复登记」指到后一行：✗ 不得让第二行被 `Set` 静默吞掉，
 *    那是一条改什么都不生效的僵尸裁定（反向书写算同一对，见 `pairOf`）。
 *  ✓ 位置：判据 7/8 只调本函数返回的 gate；✗ 两个判据里各写一遍快照比对。 */
function makeAllowGate(cfg, packs, out) {
  const live = new Set();
  for (const r of parseDupAllow(cfg, out)) {
    const where = `${cfg.dupAllow}:${r.line}`;
    const zvA = packs.zh[r.a];
    const zvB = packs.zh[r.b];
    const grouped = r.a in packs.zh && r.b in packs.zh && r.a in packs.en && r.b in packs.en && zvA === zvB;
    if (!grouped) {
      out.push({ rule: 7, where, msg: `名单条目已失效：${r.a} 与 ${r.b} 现在既不构成同值组也不构成漂移组（zh=${JSON.stringify(zvA)} vs ${JSON.stringify(zvB)}）`, fix: "删掉该行，或重新裁定后跑 --dup-allow-write 刷新快照" });
      continue;
    }
    const evA = packs.en[r.a];
    const evB = packs.en[r.b];
    if (zvA !== r.snapZh || evA !== r.snapEnA || evB !== r.snapEnB) {
      out.push({ rule: 7, where, msg: `豁免已过期：${r.a} 与 ${r.b} 现值 zh=${JSON.stringify(zvA)} en=${JSON.stringify([evA, evB])}，在册快照 zh=${JSON.stringify(r.snapZh)} en=${JSON.stringify([r.snapEnA, r.snapEnB])}`, fix: "取值改过就要重新裁定：仍属刻意则跑 --dup-allow-write 刷新快照，否则改值或删行" });
      continue;
    }
    const p = pairOf(r.a, r.b);
    if (live.has(p)) {
      // ✓ 重复登记的行必须现形：`Set` 会把第二行静默吞掉，而两行的快照/理由可能已不同——
      //   留着它等于留一条**永不生效**的僵尸裁定（改动它看不出任何反应）。
      out.push({ rule: 7, where, msg: `名单重复登记：${r.a} 与 ${r.b} 已在更早的行登记过`, fix: "删掉本行（保留首次登记），或改成真正不同的键对" });
      continue;
    }
    live.add(p);
  }

  return (ks) => {
    for (let i = 0; i < ks.length; i++) {
      for (let j = i + 1; j < ks.length; j++) {
        if (!live.has(pairOf(ks[i], ks[j]))) return false;
      }
    }
    return true;
  };
}

/** 判据 7/8/9：同值重复 / zh 同 en 异 / 值含尖括号 三条 advisory 提示（同一套分组判定，✗ 不各写一遍）。
 *  ✓ 组内键排序、组间按组首键排序——输出必须确定性，随机序会让两次运行的提示无法逐字比对。
 *  ✓ 7 与 8 共用名单闸门 makeAllowGate：键对逐对齐全**且快照相符**才整组静默，半收录仍提示。
 *  ✓ 位置：本函数是同值关系口径的唯一实现点。 */
function checkDupAdvice(cfg, packs, out) {
  if (!packs.zh || !packs.en) return;
  const allowed = makeAllowGate(cfg, packs, out);
  const keys = Object.keys(packs.zh).filter((k) => k in packs.en).sort();
  const packsWhere = cfg.packs.zh + " / " + cfg.packs.en;

  // 判据 7：按 {zh 值, en 值} 双值分组，组内 >1 键即提示（名单已列全的组跳过）。
  const bySig = new Map();
  for (const k of keys) {
    const sig = packs.zh[k] + "\u0000" + packs.en[k];
    if (!bySig.has(sig)) bySig.set(sig, []);
    bySig.get(sig).push(k);
  }
  const sortedGroups = [...bySig.values()].filter((ks) => ks.length > 1).sort((a, b) => (a[0] < b[0] ? -1 : 1));
  for (const ks of sortedGroups) {
    if (allowed(ks)) continue;
    const zv = packs.zh[ks[0]];
    const ev = packs.en[ks[0]];
    out.push({ rule: 7, where: packsWhere, msg: "同值重复键 " + ks.join(" <=> ") + "（zh=" + JSON.stringify(zv) + " en=" + JSON.stringify(ev) + "）", fix: "确属漏翻就合并/改值；刻意同值则用 --dup-allow-write 把每个键对连同取值快照与理由写入 tools/i18n-dup-allow.txt" });
  }

  // 判据 8：按 zh 值分组，组内 en 取值不唯一 ⇒ 翻译漏改信号。
  const byZh = new Map();
  for (const k of keys) {
    if (!byZh.has(packs.zh[k])) byZh.set(packs.zh[k], []);
    byZh.get(packs.zh[k]).push(k);
  }
  const driftGroups = [...byZh.entries()].filter(([, ks]) => ks.length > 1).sort((a, b) => (a[1][0] < b[1][0] ? -1 : 1));
  for (const [zv, ks] of driftGroups) {
    if (new Set(ks.map((k) => packs.en[k])).size < 2 || allowed(ks)) continue;
    out.push({ rule: 8, where: packsWhere, msg: "zh 同值 " + JSON.stringify(zv) + " 但 en 取值不同: " + ks.map((k) => k + "=" + JSON.stringify(packs.en[k])).join(", "), fix: "核对是否翻译漏改；语义确应不同则改 zh 分档，或用 --dup-allow-write 把键对与取值快照写入豁免名单" });
  }

  // 判据 9：包值含 `<` 的条目——渲染只有 textContent / placeholder / aria-label / tip 四条
  //   通道、data-i18n-html 是禁则，尖括号会原样显示成垃圾字符。✗ 只提示，不改任何包值。
  for (const k of keys) {
    if (packs.zh[k].includes("<") || packs.en[k].includes("<")) {
      out.push({ rule: 9, where: packsWhere, msg: "键 " + k + " 的包值含 '<'：zh=" + JSON.stringify(packs.zh[k]) + " en=" + JSON.stringify(packs.en[k]), fix: "去掉尖括号或改用全角/文字表述（渲染走 textContent，原样显示）" });
    }
  }
}

function collectViolations(cfg) {
  const errors = [];
  const packs = checkPacks(cfg, errors);
  checkRefs(cfg, packs, errors);
  checkBudget(cfg, errors);
  checkDupAdvice(cfg, packs, errors);
  // ✓ 提示级身份在这一点统一派生（✗ 各 push 处自带字面量）：写一处 ⇒ 改归属表就全局生效，
  //   漏派生也不会出现「同一条判据时而致命时而提示」。位置：归属表 = ADVISORY_RULES。
  for (const e of errors) e.advisory = ADVISORY_RULES.has(e.rule);
  return errors;
}

/** 致命/提示两侧分离：出口码只看 fatal 侧。✓ main 与 --selftest 必须同走本函数——
 *  分离逻辑内嵌在 main 里时样本永远不经过它，「把提示做成硬失败」就无人可检。 */
function splitAdvisory(violations) {
  const fatal = [];
  const advice = [];
  for (const e of violations) (e.advisory ? advice : fatal).push(e);
  return { fatal, advice };
}

const fmt = (e) => {
  const head = `[i18n] ${e.where} [判据${e.rule}] ${e.msg} → ${e.fix}`;
  if (!e.items) return head;
  const shown = e.items.slice(0, 30).map((it) => `[i18n] ${it.where} [判据6] ${JSON.stringify(it.text).slice(0, 60)} → 迁入语言包`);
  const more = e.items.length > 30 ? [`[i18n]   …… 另有 ${e.items.length - 30} 条`] : [];
  return [head, ...shown, ...more].join("\n");
};

// ── 主流程与子命令 ──────────────────────────────────────────────────

const prodCfg = () => ({
  root: ROOT,
  packs: { zh: PACKS[0], en: PACKS[1] },
  localeSrc: I18N_RS,
  uiFiles: listUiFiles(ROOT),
  debt: DEBT_FILE,
  dupAllow: DUP_ALLOW_FILE,
});

/** 收预算表：✓ 必须先过一致性判据 1–5——语言包已损坏时收表会把「引用键缺失」一类
 *    真问题一并冻进预算，后续提交就再也看不见它。 */
function budgetWrite() {
  const cfg = prodCfg();
  const errors = [];
  const packs = checkPacks(cfg, errors);
  checkRefs(cfg, packs, errors);
  if (errors.length) {
    for (const e of errors) console.log(fmt(e));
    console.log(`[i18n] ✗ 判据 1–5 有 ${errors.length} 项不通过，拒绝写预算表`);
    process.exit(1);
  }
  const rows = cfg.uiFiles.map((rel) => [rel, fileLiterals(rel, readLines(path.join(ROOT, rel))).length]);
  const total = rows.reduce((s, [, n]) => s + n, 0);
  const header = [
    "# 裸中文预算棘轮表 —— 由 tools/check-i18n.mjs（判据 6）消费。",
    "# 格式：<仓库根相对路径>\t<允许的非日志中文串条数>",
    "# ✗ 手改数字一律无效：复跑全量校验时实际条数与表内任何方向不一致都会转红。",
    "#   翻译落地后跑 `node tools/check-i18n.mjs --budget-write` 收紧（后续翻译的棘轮方向只降不升）。",
  ].join("\n");
  fs.writeFileSync(path.join(ROOT, DEBT_FILE), `${header}\n${rows.map(([f, n]) => `${f}\t${n}`).join("\n")}\n`);
  console.log(`[i18n] 已写 ${DEBT_FILE}：${rows.length} 个文件，裸中文合计 ${total} 条`);
}

/** 豁免名单快照维护：按当前双包取值重写第 3–5 列，键对顺序 / A/B 书写序 / 理由列与 `#` 行
 *  逐字保留，并打印变更了哪几行。✗ 不得手改快照列：五列 TAB 手写必错，翻译 PR 改值后
 *    只有本命令能把快照对齐回现值。
 *  ✓ 写前先过判据 1–5（拒绝写闸门口径同 budgetWrite）：包本身坏着时把「坏值」冻成快照，
 *    等于给刚出现的漂移发一张长期豁免票。
 *  ✓ 取值含 TAB / 换行时整表拒写并指到键：这类值落进快照列会把一行拆成多列（判据当场判
 *    格式非法），静默跳过更糟——快照与现值再不可能相等，条目变成长鸣的「已过期」。
 *  ✓ 名单里引用了不存在的键时该行原样保留并计入报告：快照列无从生成，写成 "undefined"
 *    会让下一轮把它当真实取值。 */
function dupAllowWrite() {
  const cfg = prodCfg();
  const errors = [];
  const packs = checkPacks(cfg, errors);
  checkRefs(cfg, packs, errors);
  if (errors.length) {
    for (const e of errors) console.log(fmt(e));
    console.log(`[i18n] ✗ 判据 1–5 有 ${errors.length} 项不通过，拒绝写豁免名单`);
    process.exit(1);
  }
  if (!packs.zh || !packs.en) {
    console.log(`[i18n] ✗ 语言包不可解析，拒绝写豁免名单`);
    process.exit(1);
  }
  const abs = path.join(ROOT, DUP_ALLOW_FILE);
  if (!fs.existsSync(abs)) {
    console.log(`[i18n] ✗ ${DUP_ALLOW_FILE} 不存在，拒绝写（本命令只改快照列，不建表）`);
    process.exit(1);
  }
  const src = fs.readFileSync(abs, "utf-8");
  const eol = src.includes("\r\n") ? "\r\n" : "\n";
  const lines = src.split(/\r?\n/);
  const changed = [];
  const skipped = [];
  const broken = [];
  const out = lines.map((raw, i) => {
    if (raw === "" || raw.startsWith("#")) return raw;
    const f = raw.split("\t");
    // 迁移口径：三列（无快照）也接，六列照收；其余属非法行，原样留给判据 7 报行号。
    if (f.length !== 3 && f.length !== 6) {
      broken.push(i + 1);
      return raw;
    }
    const [a, b] = f;
    const reason = f.length === 3 ? f[2] : f.slice(5).join("\t");
    if (!(a in packs.zh) || !(b in packs.zh) || !(a in packs.en) || !(b in packs.en)) {
      skipped.push(`${i + 1}(${a} / ${b})`);
      return raw;
    }
    const cells = [a, b, packs.zh[a], packs.en[a], packs.en[b], reason];
    for (const c of cells.slice(2, 5)) {
      if (/[\t\r\n]/.test(c)) {
        console.log(`[i18n] ✗ 键 ${a} / ${b} 的取值含 TAB 或换行，无法进快照列，拒绝写 ${DUP_ALLOW_FILE}`);
        process.exit(1);
      }
    }
    const next = cells.join("\t");
    if (next !== raw) changed.push(i + 1);
    return next;
  });
  fs.writeFileSync(abs, out.join(eol));
  console.log(`[i18n] 已写 ${DUP_ALLOW_FILE}：${lines.filter((l) => l !== "" && !l.startsWith("#")).length} 数据行，快照变更 ${changed.length ? changed.join("/") : "0"} 行`);
  if (skipped.length) console.log(`[i18n] ⚠ 键不在语言包、该行原样保留：${skipped.join(", ")}`);
  if (broken.length) console.log(`[i18n] ⚠ 列数非 3/6、该行原样保留：${broken.join("/")}`);
}

// ── selftest：判据的常驻注入用例 ───────────────────────────────────
// ✓ 每个样本声明期望命中的「判据编号 + 消息子串」，必要时再加 `where`：锚点粒度必须细到
//   子分支——只按编号匹配时，删掉某个子检查仍会以同一编号命中，锚点照报 OK。
// ✓ 期望条目可带 `where`：带上就必须与报错定位**逐字相等**（含行号）——只比 msg 时，
//   把定位写成裸文件名、写成锚点行、或把匹配主体换成含 `\r` 的原文，样本一律看不见。
// ✓ expect 条目只认 rule / msg / where / advisory 四个键，且 msg 与 where 至少给一个：拼错的
//   字段会被静默忽略，样本就退化成「只按判据号命中」的空断言。
// ✓ 每个期望条目都必须显式声明 `advisory`（致命写 false、提示写 true）：这条是**双向**钉子——
//   只钉提示侧时，把致命判据挪进归属表不会让任何样本落空，一道致命判据就此静默失效。
//   声明值是**冻结的裁定**，✗ 不得改成由归属表现算（现算等于用被守护的常量自己证明自己）。
// ✓ 期望落空与多余违例都要打印 ANCHOR MISS（样本与期望**双向全等**）：只罚期望落空时，
//   名单/分组改动顺带触发的其它违例在样本里不可见；只报「几红几绿」而不指认判据，等于没自测。
// ✓ 绿样本同样受锚点保护：该分支的豁免逻辑一旦失效，多出的违规同样报 MISS。
const zhGood = { "app.name": "外设监控", "common.count": "共 {n} 项", "lang.zh-CN": "简体中文", "lang.en-US": "English" };
const enGood = { "app.name": "Peripherals", "common.count": "{n} items", "lang.zh-CN": "简体中文", "lang.en-US": "English" };
const I18N_FAKE = 'pub const fn locale_codes() -> [&\'static str; 2] {\n    ["zh-CN", "en-US"]\n}\n';
const I18N_DRIFT = 'pub const fn locale_codes() -> [&\'static str; 1] {\n    ["zh-CN"]\n}\n';
const clone = (o) => JSON.parse(JSON.stringify(o));

/** 样本的共同底座：语言包正常、两个 UI 文件各 0 条中文。 */
function sampleBase() {
  return {
    "locales/zh-CN.json": clone(zhGood),
    "locales/en-US.json": clone(enGood),
    "src/i18n.rs": I18N_FAKE,
    "src/app.js": "const x = 1;\n",
  };
}

/** rs 样本片段：测试模块（内含中文）+ 模块闭合之后的一条生产 UI 串。
 *  ✓ Rust 行逐条成串、不得行首裸排：注释登记表的锚点提取认 Rust 文法，行首出现
 *    `mod … {` / `fn …` 会把样本当真实符号，本文件后半段的判据就被记到幻影锚点上。 */
function rsTestModThenProd(attr) {
  return [
    attr,
    "mod tests {",
    "    #[test]",
    "    fn covers_something() {",
    '        let s = "测试模块内部文案";',
    "        let _ = s;",
    "    }",
    "}",
    "",
    "pub fn label() -> String {",
    '    "模块闭合后的生产文案".to_string()',
    "}",
    "",
  ].join("\n");
}

const SAMPLES = [
  {
    name: "S1 键名文法违规",
    files: () => {
      const s = sampleBase();
      s["locales/zh-CN.json"]["Common.Bad"] = "x";
      s["locales/en-US.json"]["Common.Bad"] = "x";
      return s;
    },
    // ✓ 全等比对下 `Common.Bad` 的两条子判据都得钉：文法与未登记是两条独立检查，
    //   只钉一条时另一条整体失效也不会红。
    expect: [{ rule: 1, advisory: false, msg: "违反文法" }, { rule: 1, advisory: false, msg: "命名空间首段" }],
  },
  {
    name: "S1b lang. 键集多出语言码",
    files: () => {
      const s = sampleBase();
      s["locales/zh-CN.json"]["lang.fr-FR"] = "Français";
      s["locales/en-US.json"]["lang.fr-FR"] = "Français";
      return s;
    },
    expect: [{ rule: 1, advisory: false, msg: "lang. 键集" }],
  },
  {
    name: "S1c locale_codes() 口径漂移",
    files: () => {
      const s = sampleBase();
      s["src/i18n.rs"] = I18N_DRIFT;
      return s;
    },
    expect: [{ rule: 1, advisory: false, msg: "locale_codes() 口径变了" }],
  },
  {
    name: "S1d 命名空间首段未登记",
    files: () => {
      const s = sampleBase();
      s["locales/zh-CN.json"]["menu.quit"] = "退出";
      s["locales/en-US.json"]["menu.quit"] = "Quit";
      return s;
    },
    expect: [{ rule: 1, advisory: false, msg: "命名空间首段" }],
  },
  {
    // ✓ 空值必须双包同时留空：只留一包会让判据 8（同 zh 值下 en 取值不唯一）也报，
    //   样本就分不清「红的是哪条」——全等比对下钉不住单条判据的样本等于没钉。
    //   依据：`lookup_in` 用 `get(key).cloned()`、不判 `is_empty()`，故空串在后端渲染成
    //   **空白**、在前端 `t()` 的 `|| key` 渲染成**键名**——同一句两侧不同且都不报错。
    name: "S1e 包值为空串",
    files: () => {
      const s = sampleBase();
      s["locales/zh-CN.json"]["app.name"] = "";
      s["locales/en-US.json"]["app.name"] = "";
      return s;
    },
    expect: [{ rule: 1, advisory: false, msg: "值必须是非空字符串" }],
  },
  {
    name: "S2 en 缺键",
    files: () => {
      const s = sampleBase();
      delete s["locales/en-US.json"]["app.name"];
      return s;
    },
    expect: [{ rule: 2, advisory: false, msg: "missing in en: app.name" }],
  },
  {
    name: "S2b zh 缺键",
    files: () => {
      const s = sampleBase();
      delete s["locales/zh-CN.json"]["common.count"];
      return s;
    },
    expect: [{ rule: 2, advisory: false, msg: "missing in zh: common.count" }],
  },
  {
    name: "S3 占位符改名",
    files: () => {
      const s = sampleBase();
      s["locales/zh-CN.json"]["common.count"] = "共 {num} 项";
      return s;
    },
    expect: [{ rule: 3, advisory: false, msg: "common.count 占位符集合不一致" }],
  },
  {
    name: "S4 en 值含中文",
    files: () => {
      const s = sampleBase();
      s["locales/en-US.json"]["app.name"] = "外设监控";
      return s;
    },
    expect: [{ rule: 4, advisory: false, msg: "en-US 键 app.name 的值含中文" }],
  },
  {
    name: "S5 js 裸 t() 引用缺键",
    files: () => {
      const s = sampleBase();
      s["src/app.js"] = 'const a = t("no.key.js");\nconst b = tf("no.key.js2");\n';
      return s;
    },
    expect: [{ rule: 5, advisory: false, msg: "引用键 no.key.js 不在两份语言包" }, { rule: 5, advisory: false, msg: "引用键 no.key.js2" }],
  },
  {
    name: "S5b rs 限定名 i18n::t() 引用缺键",
    files: () => {
      const s = sampleBase();
      s["src/widget.rs"] = 'let s = i18n::t("no.key.rs");\nlet u = i18n::tf("no.key.rs2", &[]);\n';
      return s;
    },
    expect: [{ rule: 5, advisory: false, msg: "引用键 no.key.rs" }, { rule: 5, advisory: false, msg: "引用键 no.key.rs2" }],
  },
  {
    name: "S5c HTML data-i18n* 引用缺键",
    files: () => {
      const s = sampleBase();
      s["index.html"] = '<span data-i18n="no.key.html">x</span>\n<i data-i18n-title="no.key.attr">y</i>\n';
      return s;
    },
    expect: [{ rule: 5, advisory: false, msg: "引用键 no.key.html" }, { rule: 5, advisory: false, msg: "引用键 no.key.attr" }],
  },
  {
    name: "S6 裸中文超出预算",
    files: () => {
      const s = sampleBase();
      s["src/app.js"] = 'const a = "确定";\nconst b = "取消";\n';
      return s;
    },
    expect: [{ rule: 6, advisory: false, msg: "裸中文 2 条 > 预算 0" }],
  },
  {
    name: "S7 预算虚高不收紧",
    files: () => ({ ...sampleBase(), __debt: [["src/i18n.rs", 0], ["src/app.js", 2]] }),
    expect: [{ rule: 6, advisory: false, msg: "裸中文 0 条 < 预算 2" }],
  },
  {
    name: "S8 JS 模板字符串中文",
    files: () => {
      const s = sampleBase();
      s["src/app.js"] = "const el = document.body;\nel.textContent = `已保存`;\n";
      return s;
    },
    expect: [{ rule: 6, advisory: false, msg: "裸中文 1 条 > 预算 0" }, { rule: 6, advisory: false, msg: "已保存" }],
  },
  {
    name: "S9 测试模块闭合后恢复计数",
    files: () => {
      const s = sampleBase();
      s["src/widget.rs"] = rsTestModThenProd("#[cfg(test)]");
      return s;
    },
    // ⚠ 期望条数是 1 而不是 2：模块内那条中文必须被豁免，只算闭合之后的生产串。
    expect: [{ rule: 6, advisory: false, msg: "裸中文 1 条 > 预算 0" }, { rule: 6, advisory: false, msg: "模块闭合后的生产文案" }],
  },
  {
    name: "S10 cfg(all(test, …)) 测试模块豁免",
    files: () => {
      const s = sampleBase();
      const rs = rsTestModThenProd('#[cfg(all(test, target_os = "windows"))]')
        .replace('    "模块闭合后的生产文案".to_string()\n', '    "ok"\n');
      s["src/widget.rs"] = rs;
      return s;
    },
    expect: [],
  },
  {
    name: "S11 文件不在预算表",
    files: () => ({ ...sampleBase(), __debt: [["src/i18n.rs", 0]] }),
    expect: [{ rule: 6, advisory: false, msg: "不在预算表" }],
  },
  {
    name: "S12 预算表残留已不存在的文件",
    files: () => ({ ...sampleBase(), __debt: [["src/i18n.rs", 0], ["src/app.js", 0], ["src/gone.js", 3]] }),
    expect: [{ rule: 6, advisory: false, msg: "预算表残留已不存在的文件 src/gone.js" }],
  },
  {
    name: "S13 预算表计数非整数",
    files: () => ({ ...sampleBase(), __debt: [["src/i18n.rs", 0], ["src/app.js", "x"]] }),
    // ✓ 计数非整数的行等于没登记，故同文件还会落一条「不在预算表」——全等比对要求两条都钉。
    expect: [{ rule: 6, advisory: false, msg: "预算行格式非法" }, { rule: 6, advisory: false, msg: "不在预算表", where: "src/app.js" }],
  },
  {
    // ✓ 双向样本：同一条中文，带标记的行不计、不带的计入——只断言「不计」时
    //   把豁免写反（豁免无标记行）也会绿，故计数值本身就是另一头的锚。
    name: "S14 首帧占位豁免只放过带标记行的文本段",
    files: () => {
      const s = sampleBase();
      s["index.html"] = '<span data-i18n="app.name">外设监控</span>\n<span>未标记中文</span>\n';
      return s;
    },
    expect: [{ rule: 6, advisory: false, msg: "裸中文 1 条 > 预算 0" }, { rule: 6, advisory: false, msg: "未标记中文" }],
  },
  {
    // ✓ 首帧占位豁免覆盖属性值：标记行的 `aria-label` 中文与文本段一并跳过——图标按钮的
    //   可访问名只有这一条来源，不留静态值首帧就是无名按钮。期望全绿 ⇒ 一旦豁免失效，
    //   多出的那条违规会让本样本报 ANCHOR MISS。
    name: "S14b 标记行的属性值一并豁免",
    files: () => {
      const s = sampleBase();
      s["index.html"] = '<span data-i18n="app.name" aria-label="最小化">外设监控</span>\n';
      return s;
    },
    expect: [],
  },
  {
    // ✓ JS 没有首帧概念：同一行同时含 `data-i18n` 与中文照计（豁免只挂在 html 分支）。
    name: "S14c JS 同形串不豁免",
    files: () => {
      const s = sampleBase();
      s["src/app.js"] = 'const a = "确定"; // 该行同样含 data-i18n 字样\n';
      return s;
    },
    expect: [{ rule: 6, advisory: false, msg: "裸中文 1 条 > 预算 0" }, { rule: 6, advisory: false, msg: "确定" }],
  },
  {
    // ✓ 反向钉住豁免边界：没有 `data-i18n` 的行中文属性值照计——只断言「标记行不计」时，
    //   把豁免写成「所有属性都不计」也会绿，故这一头必须单独钉。
    name: "S14d 无标记行的属性值照计",
    files: () => {
      const s = sampleBase();
      s["index.html"] = '<span aria-label="最小化">x</span>\n';
      return s;
    },
    expect: [{ rule: 6, advisory: false, msg: "裸中文 1 条 > 预算 0" }, { rule: 6, advisory: false, msg: "最小化" }],
  },
  {
    // ✓ 跨行写法必须计入引用：`\s` 含换行，旧口径逐行 `matchAll` 够不到 `i18n::tf(` 与
    //   `"` 之间的换行 ⇒ 这一形态的键曾完全脱离判据 5（改前实测 70 枚新增键里占 16 枚）。
    //   样本在修复前必须漏红（报 ANCHOR MISS），修复后才转红——这就是本次改动的可证伪点。
    name: "S15 rs 跨行 i18n::tf() 引用缺键",
    files: () => {
      const s = sampleBase();
      s["src/widget.rs"] = 'let s = i18n::tf(\n    "no.key.cross",\n    &[("n", "1")],\n);\n';
      return s;
    },
    expect: [{ rule: 5, advisory: false, msg: "引用键 no.key.cross 不在两份语言包" }],
  },
  {
    // ✓ 反向钉住「注释不计引用」：整行 `//` 与**行尾** `//` 两头的注释键名都不得转红——
    //   注释里写错键名是文档问题，不是「界面渲染出键名」的缺陷，口径与判据 6「注释不计
    //   裸中文」同向。⚠ 行尾那一头同时钉住「必须走分词器而不是行首前缀判断」。
    name: "S15b 注释行内的 t() 不计引用",
    files: () => {
      const s = sampleBase();
      s["src/widget.rs"] = 'let a = t("app.name");\n// 文档里的示例键 t("no.key.in.comment");\nlet b = t("app.name"); // 同上 t("no.key.trailing")\n';
      return s;
    },
    expect: [],
  },
  {
    // ✓ 跨行命中的报错行号必须是**键所在行**：整文件匹配拿到的是字符偏移，取锚点行还是键
    //   行报出的 msg 完全相同 ⇒ 只有逐字比 `where` 才分得开这两种退化。
    name: "S16 跨行引用的行号取键所在行",
    files: () => {
      const s = sampleBase();
      s["src/widget.rs"] = 'fn f() {\n    let s = i18n::tf(\n        "no.key.crossline",\n        &[("n", "1")],\n    );\n}\n';
      return s;
    },
    expect: [{ rule: 5, advisory: false, msg: "引用键 no.key.crossline 不在两份语言包", where: "src/widget.rs:3" }],
  },
  {
    // ✓ CRLF 夹具必须给出与 LF 同一套行号：`readLines` 已剥 `\r`、`lineStarts` 按「行长 + 1」
    //   累加 ⇒ 匹配主体只能是 `lines.join("\n")`。依据：判据 5 扫的 69 个 UI 文件里 38 个含
    //   CRLF；把 `\r` 留在主体里的漂移量 = 键之前的行数，故夹具必须给足前置行，否则漂移不
    //   跨行、退化看不出来（24 行短注释 + 键行 22 字符 ⇒ 漂移 26 > 22 必然错行）。
    name: "S16b CRLF 夹具下行号仍取键所在行",
    files: () => {
      const s = sampleBase();
      const pad = Array.from({ length: 24 }, (_, i) => `// 说明 ${i}`).join("\r\n");
      s["src/widget.rs"] = `${pad}\r\nfn f() {\r\n    let s = i18n::tf(\r\n        "no.key.crlf",\r\n// 尾行是注释\r\n    );\r\n}\r\n`;
      return s;
    },
    expect: [{ rule: 5, advisory: false, msg: "引用键 no.key.crlf 不在两份语言包", where: "src/widget.rs:27" }],
  },
  {
    // ✓ 键偏移由「命中尾部」反推，不得用 `indexOf(m[1])` 在命中串里搜：`m[0]` 恒以键串加一个
    //   闭引号结尾 ⇒ 尾部回退必落在键行；键串与函数名同形（`tf(` 换行 `"tf"`）时搜子串命中的
    //   是前缀里的同一串，行号退回锚点行。真仓 0 例，只能靠样本钉。
    name: "S16c 键串与锚点同形时按尾部回推",
    files: () => {
      const s = sampleBase();
      s["src/widget.rs"] = 'let s = tf(\n    "tf",\n);\n';
      return s;
    },
    expect: [{ rule: 5, advisory: false, msg: "引用键 tf 不在两份语言包", where: "src/widget.rs:2" }],
  },
  {
    // ✓ 整段落在块注释里的跨行示例不得转红（S15b 只钉了 `//` 两头）：本样本的承重面是**锚点侧**
    //   判定——`/*` 与 `i18n::tf(` 同行，锚点行的 `commentAt` 就把整条命中挡掉了，与跨行携带无关。
    name: "S16d 块注释区间内的跨行示例不计引用",
    files: () => {
      const s = sampleBase();
      s["src/widget.rs"] = '/* 用法示例：i18n::tf(\n    "no.key.docblock",\n    &[("n", "1")],\n)\n*/\nfn f() {\n    let s = t("app.name");\n}\n';
      return s;
    },
    expect: [],
  },
  {
    // ✓ `/*` 独占一行、调用整体写在**续行**上 ⇒ 锚点行与键行的注释身份只剩 `st.block` 跨行携带
    //   这一条防线；逐行独立判定的变体必须在这里转红（携带机制唯一的可执行钉子）。
    name: "S16f 块注释续行内的跨行示例不计引用",
    files: () => {
      const s = sampleBase();
      s["src/widget.rs"] = '/*\ni18n::tf(\n    "no.key.block-cont",\n)\n*/\nfn f() {\n    let s = t("app.name");\n}\n';
      return s;
    },
    expect: [],
  },
  {
    // ✓ 跨行命中要**两端各自**问注释：锚点行是注释、键行是代码 ⇒ 不算引用（那个 `(` 不在
    //   代码里）。同线的 S15b 两端同时落注释，区分不出「只判键行」的退化写法。
    name: "S16e 跨行命中的锚点落在注释里不计引用",
    files: () => {
      const s = sampleBase();
      s["src/widget.rs"] = '// 文档：写法是 i18n::tf(\n    "no.key.anchor-in-comment",\nlet c = t("app.name");\n';
      return s;
    },
    expect: [],
  },
  {
    // ✓ 判据 7 红头：同值组未被名单收录必须提示且列全键名——只测绿头时「名单永远生效」
    //   与「分组根本不跑」两种坏法都看不见。
    name: "S17 同值重复键未入名单出提示",
    files: () => {
      const s = sampleBase();
      s["locales/zh-CN.json"]["app.dup-a"] = "同值";
      s["locales/zh-CN.json"]["app.dup-b"] = "同值";
      s["locales/en-US.json"]["app.dup-a"] = "Same";
      s["locales/en-US.json"]["app.dup-b"] = "Same";
      s["__dupAllow"] = ["# 空名单：这对未收录"];
      return s;
    },
    expect: [{ rule: 7, msg: "app.dup-a <=> app.dup-b", advisory: true }],
  },
  {
    // ✓ 判据 7 绿头 + 名单方向无关：反向键对同样静默——「读了名单但没应用」的变体
    //   在红头样本下同样绿，必须靠这条反向钉。
    // ✓ 第二条在册对是 en 不等的漂移对：两列快照取值不同，故「第 4 列跟着键A」这条书写序
    //   语义只有这里能钉——把第 4/5 列对调比对的变体会判成过期，本样本立刻转红。
    name: "S17b 同值重复键名单全覆盖即静默",
    files: () => {
      const s = sampleBase();
      s["locales/zh-CN.json"]["app.dup-a"] = "同值";
      s["locales/zh-CN.json"]["app.dup-b"] = "同值";
      s["locales/en-US.json"]["app.dup-a"] = "Same";
      s["locales/en-US.json"]["app.dup-b"] = "Same";
      s["locales/zh-CN.json"]["app.drift-a"] = "同文";
      s["locales/zh-CN.json"]["app.drift-b"] = "同文";
      s["locales/en-US.json"]["app.drift-a"] = "One";
      s["locales/en-US.json"]["app.drift-b"] = "Two";
      s["__dupAllow"] = [
        "app.dup-b\tapp.dup-a\t同值\tSame\tSame\t反向书写同样生效",
        "app.drift-a\tapp.drift-b\t同文\tOne\tTwo\t快照列跟着书写顺序",
      ];
      return s;
    },
    expect: [],
  },
  {
    // ✓ 名单必须**整组逐对收录**才静默：三键同值组只列一对 ⇒ 整组照报。
    // 依据：S17b 是两键组（一对即等于全组覆盖），「查到任一在册对就静默整组」这种半覆盖
    //   坏法在两键组上不可见；三键组才有「一对在册、另两对不在册」的中间态。
    // 位置：同值分组只在判据 7 的唯一实现点，本样本不另算分组口径。
    name: "S17c 半组收录仍整组提示",
    files: () => {
      const s = sampleBase();
      for (const k of ["app.d1", "app.d2", "app.d3"]) {
        s["locales/zh-CN.json"][k] = "同值";
        s["locales/en-US.json"][k] = "Same";
      }
      s["__dupAllow"] = ["app.d1\tapp.d2\t同值\tSame\tSame\t只收录这一对"];
      return s;
    },
    expect: [{ rule: 7, msg: "app.d1 <=> app.d2 <=> app.d3", advisory: true }],
  },
  {
    // ✓ 名单里重复登记的键对必须现形（指到后一行行号）：`Set` 会吞掉第二行，不显式报就成了
    //   「改了没反应」的僵尸裁定。键对已全覆盖 ⇒ 同值组本身静默，本样本只应有这一条提示。
    name: "S17d 名单重复登记出提示",
    files: () => {
      const s = sampleBase();
      for (const k of ["app.x-a", "app.x-b"]) {
        s["locales/zh-CN.json"][k] = "同值";
        s["locales/en-US.json"][k] = "Same";
      }
      s["__dupAllow"] = [
        "app.x-a\tapp.x-b\t同值\tSame\tSame\t首次登记",
        "app.x-b\tapp.x-a\t同值\tSame\tSame\t重复登记（反向书写也是同一对）",
      ];
      return s;
    },
    expect: [{ rule: 7, msg: "名单重复登记", where: "dup-allow.txt:2", advisory: true }],
  },
  {
    // ✓ 判据 8 红头：zh 同而 en 异——判据 7 看不见这类（双值不同组），必须单钉。
    name: "S18 zh 同值 en 不同出提示",
    files: () => {
      const s = sampleBase();
      s["locales/zh-CN.json"]["app.z-a"] = "同文";
      s["locales/zh-CN.json"]["app.z-b"] = "同文";
      s["locales/en-US.json"]["app.z-a"] = "One";
      s["locales/en-US.json"]["app.z-b"] = "Two";
      return s;
    },
    expect: [{ rule: 8, msg: "app.z-a", advisory: true }, { rule: 8, msg: "app.z-b", advisory: true }],
  },
  {
    // ✓ 判据 8 绿头：zh 无重复 ⇒ 静默（防「无条件提示」变体）。
    name: "S18b zh 不重复判据 8 静默",
    files: () => {
      const s = sampleBase();
      s["locales/zh-CN.json"]["app.z-a"] = "甲";
      s["locales/zh-CN.json"]["app.z-b"] = "乙";
      s["locales/en-US.json"]["app.z-a"] = "One";
      s["locales/en-US.json"]["app.z-b"] = "Two";
      return s;
    },
    expect: [],
  },
  {
    // ✓ 判据 9 红头：任一包值含 `<` 即按键提示（渲染只有 textContent/placeholder/
    //   aria-label/tip 四条通道，尖括号原样上屏）。
    name: "S19 包值含尖括号出提示",
    files: () => {
      const s = sampleBase();
      s["locales/zh-CN.json"]["app.lt"] = "提示<占位>";
      s["locales/en-US.json"]["app.lt"] = "Tip <x>";
      return s;
    },
    expect: [{ rule: 9, msg: "键 app.lt 的包值含 '<'", advisory: true }],
  },
  {
    // ✓ 判据 9 绿头：同键不含 `<` ⇒ 静默（防「无条件提示」变体）。
    name: "S19b 值不含尖括号即静默",
    files: () => {
      const s = sampleBase();
      s["locales/zh-CN.json"]["app.lt"] = "提示";
      s["locales/en-US.json"]["app.lt"] = "Tip";
      return s;
    },
    expect: [],
  },
  {
    // ✓ 在册键对的当前取值与快照不符 ⇒ 既不静默、另出一条「豁免已过期」并指到名单行号：
    //   快照是裁定当时的取值，值一改就现形（绿头同 S17b——快照相符即静默）。
    name: "S20 快照与现值不符出过期提示",
    files: () => {
      const s = sampleBase();
      s["locales/zh-CN.json"]["app.dup-a"] = "同值";
      s["locales/zh-CN.json"]["app.dup-b"] = "同值";
      s["locales/en-US.json"]["app.dup-a"] = "Same";
      s["locales/en-US.json"]["app.dup-b"] = "Same";
      s["__dupAllow"] = ["app.dup-a\tapp.dup-b\t同值\tOld\tOld\t入表后 en 被改过"];
      return s;
    },
    expect: [
      { rule: 7, msg: "豁免已过期", where: "dup-allow.txt:1", advisory: true },
      { rule: 7, msg: "app.dup-a <=> app.dup-b", advisory: true },
    ],
  },
  {
    // ✓ 在册键对既不构成同值组也不构成漂移组（zh 侧被改得两侧不同）⇒ 出「名单条目已失效」：
    //   没有这条提示，分组关系已消失的条目会无声僵尸化、名单只增不减。
    name: "S21 分组关系消失出失效提示",
    files: () => {
      const s = sampleBase();
      s["locales/zh-CN.json"]["app.q-a"] = "甲";
      s["locales/zh-CN.json"]["app.q-b"] = "乙";
      s["locales/en-US.json"]["app.q-a"] = "One";
      s["locales/en-US.json"]["app.q-b"] = "Two";
      s["__dupAllow"] = ["app.q-a\tapp.q-b\t甲\tOne\tTwo\tzh 侧已分档，键对不再成组"];
      return s;
    },
    expect: [{ rule: 7, msg: "名单条目已失效", where: "dup-allow.txt:1", advisory: true }],
  },
  {
    // ✓ UI 汇点优先：`set_load_error` 行贴着 `standard_log!`（现仓真实发生过的形态），
    //   仍必须照判 UI 串——「日志邻接豁免」吃掉汇点就是假绿的来源。
    name: "S22 日志宏邻接豁免不掉 UI 汇点",
    files: () => {
      const s = sampleBase();
      s["src/widget.rs"] =
        "standard_log!(\"[x] ok\");\nset_load_error(format!(\"配置文件解析失败，已恢复默认设置。{}\", hint));\n";
      return s;
    },
    expect: [{ rule: 6, advisory: false, msg: "裸中文 1 条 > 预算 0" }, { rule: 6, advisory: false, msg: "配置文件解析失败" }],
  },
  {
    // ✓ 对照侧：同形但无汇点仍要豁免——「汇点优先」写反成「一律照判」会让本样本报红；
    //   日志宏自身的豁免能力不因新增汇点表而失效。
    name: "S22b 非汇点的邻接日志照旧豁免",
    files: () => {
      const s = sampleBase();
      s["src/widget.rs"] =
        "standard_log!(\"[x] ok\");\nlet msg = format!(\"配置已按默认值重建\");\nprintln!(\"{}\", msg);\n";
      return s;
    },
    expect: [],
  },
  {
    name: "GOOD 全绿基线",
    files: () => {
      const s = sampleBase();
      s["src/app.js"] = 'const s = t("app.name");\n';
      return s;
    },
    expect: [],
  },
];

/** 真实仓库的 UI 口径体检：每条 glob 必须都有命中，且四类通道都在扩展名集合里。
 *  ✓ 样本全在临时目录里跑，看不见 UI_GLOBS 本身——路径打错会让整类真实文件静默
 *    脱离监管；「删掉一条 glob」比写坏更隐蔽（剩下的每条仍 >0 命中），故再按扩展名
 *    钉一遍：新增一类文案通道时这里与 UI_GLOBS 必须一起改。 */
function checkGlobCoverage() {
  const groups = listUiFilesByGlob(ROOT);
  const exts = new Set(groups.flat().map((f) => path.extname(f)));
  let fail = 0;
  for (let i = 0; i < UI_GLOBS.length; i++) {
    const [dir, re] = UI_GLOBS[i];
    if (groups[i].length > 0) {
      console.log(`OK  UI 口径 ${dir} ${re}：${groups[i].length} 个文件`);
    } else {
      console.log(`ANCHOR MISS  UI 口径 ${dir} ${re}：真实仓库 0 命中（路径或后缀写坏）`);
      fail = 1;
    }
  }
  for (const ext of REQUIRED_EXT) {
    if (exts.has(ext)) continue;
    console.log(`ANCHOR MISS  UI 口径缺少 ${ext} 通道（真实仓库该后缀 0 命中）`);
    fail = 1;
  }
  return fail;
}

/** 落盘一个样本并跑全量判据；wantDebt 为 null 时按「每个 UI 文件预算 0」生成表。 */
function runSample(dir, spec, wantDebt) {
  const uiFiles = [];
  for (const [rel, content] of Object.entries(spec)) {
    if (rel.startsWith("__")) continue;
    const abs = path.join(dir, rel);
    fs.mkdirSync(path.dirname(abs), { recursive: true });
    fs.writeFileSync(abs, typeof content === "string" ? content : `${JSON.stringify(content, null, 2)}\n`);
    if (!rel.startsWith("locales/")) uiFiles.push(rel);
  }
  const rows = wantDebt || uiFiles.map((f) => [f, 0]);
  fs.writeFileSync(path.join(dir, "debt.txt"), `${rows.map(([f, n]) => `${f}\t${n}`).join("\n")}\n`);
  if (Array.isArray(spec.__dupAllow)) {
    fs.writeFileSync(path.join(dir, "dup-allow.txt"), `${spec.__dupAllow.join("\n")}\n`);
  }
  return collectViolations({
    root: dir,
    packs: { zh: "locales/zh-CN.json", en: "locales/en-US.json" },
    localeSrc: "src/i18n.rs",
    uiFiles: uiFiles.sort(),
    debt: "debt.txt",
    dupAllow: "dup-allow.txt",
  });
}

/** 期望条目允许的键。✓ 出现别的键名必须转红：拼错的 `whre` 若被静默忽略，样本就退化成
 *  「只比 msg」的空断言——这正是行号语义失去防线的那条路径。
 *  ✓ `advisory` 每个条目都必须声明（口径与理由见 `specProblems`）。 */
const EXPECT_KEYS = ["rule", "msg", "where", "advisory"];

/** 单个期望条目的合法性检查，返回问题描述数组（空 = 合法）。
 *  ✓ 判据：未知键 / msg 与 where 全缺 / 未声明 `advisory` 三种都必须报。
 *  ✓ 位置：唯一口径——样本循环与 `checkSeverityGuard` 的探针都走这里，✗ 不得在两处各写一份
 *    判定（写两份就是「删掉一份仍然全绿」的来源）。
 *  依据：`--selftest` 只能看见「样本命中与否」，看不见「校验本身被删」——43 条真实期望都已
 *    声明，把缺声明那条摘掉后没有任何样本会落空，故必须有合成条目反查本函数。 */
function specProblems(w) {
  const bad = [];
  for (const k of Object.keys(w)) if (!EXPECT_KEYS.includes(k)) bad.push(`未知键 ${JSON.stringify(k)}`);
  if (w.msg === undefined && w.where === undefined) bad.push("msg 与 where 至少要给一个");
  if (w.advisory === undefined) bad.push("未声明 advisory（致命写 false，提示写 true）");
  return bad;
}

/** 单条期望与真实报错的比对。✓ `where` 缺席时维持「只比判据号 + 消息子串」的旧行为，
 *  带上则逐字相等（判据 5 的行号语义只有这一处能钉）。
 *  ✓ `advisory` 声明后逐字相等：提示级归属被改成 fatal 时，期望 `advisory: true` 的样本
 *    当场落空——这是「不得做成硬失败」这条 ✗ 条款唯一的机械钉子。
 *  ⚠ items 侧仍按子串比：判据 6 一条违规携带整批条目，逐字比会把期望钉死在首个条目上。 */
function matchesExpect(e, w) {
  if (e.rule !== w.rule) return false;
  if (w.where !== undefined && e.where !== w.where) return false;
  if (w.advisory !== undefined && e.advisory !== w.advisory) return false;
  if (w.msg === undefined) return true;
  return e.msg.includes(w.msg) || (e.items || []).some((it) => it.text.includes(w.msg));
}

function selftest() {
  const parent = fs.mkdtempSync(path.join(os.tmpdir(), "i18n-selftest-"));
  let fail = 0;
  const results = [];
  try {
    fail = checkGlobCoverage();
    for (const s of SAMPLES) {
      // ✓ 期望条目必须先过 `specProblems`（未知键 / msg+where 全缺 / 缺 `advisory` 声明一律转红），
      //   判据全文在该函数注释，此处不重复。
      const badSpec = s.expect
        .flatMap((w) => specProblems(w).map((p) => `${JSON.stringify(w)} → ${p}`));
      if (badSpec.length) {
        console.log(`ANCHOR MISS  ${s.name}：期望条目非法 ${JSON.stringify(badSpec)}`);
        fail = 1;
        continue;
      }
      const dir = path.join(parent, s.name.replace(/[^\w-]+/g, "_"));
      const spec = s.files();
      let errors;
      try {
        errors = runSample(dir, spec, spec.__debt);
      } catch (e) {
        console.log(`ANCHOR MISS  ${s.name}：样本执行抛异常 ${e.message}`);
        fail = 1;
        continue;
      }
      results.push({ name: s.name, errors });
      const fired = [...new Set(errors.map((e) => e.rule))].sort();
      const missed = s.expect.filter((w) => !errors.some((e) => matchesExpect(e, w)));
      // ✓ 全等比对（双向）：期望落空要红，**没有被任何期望覆盖的实发条目**同样要红。
      //   依据：只罚「期望落空」时，名单/分组改动顺带触发的其它违例（含提示级混进致命侧）
      //   在样本里完全不可见——与「删掉修复本身它照样通过」是同一类断点。
      const extra = errors.filter((e) => !s.expect.some((w) => matchesExpect(e, w)));
      if (missed.length) {
        // ✓ 实发定位一并打印：`where` 不符时只报「期望什么」，读的人仍要自己复跑才看得见
        //   闸门当下算出的行号——点名行号才是这条判据的可执行部分。
        const got = [...new Set(errors.filter((e) => missed.some((w) => e.rule === w.rule)).map((e) => e.where))];
        console.log(`ANCHOR MISS  ${s.name}：期望 ${JSON.stringify(s.expect)}，实发判据 ${JSON.stringify(fired)}（${errors.length} 条），实发定位 ${JSON.stringify(got)}`);
        fail = 1;
      } else if (extra.length) {
        const shown = [...new Set(extra.map((e) => `${e.rule}@${e.where} ${JSON.stringify(e.msg.slice(0, 46))}`))];
        console.log(`ANCHOR MISS  ${s.name}：实发 ${errors.length} 条中有 ${extra.length} 条未被期望覆盖（多余违例）${JSON.stringify(shown)}`);
        fail = 1;
      } else {
        console.log(`OK  ${s.name}：命中判据 ${JSON.stringify(fired)}（${errors.length} 条违规）`);
      }
    }
    fail = checkAdvisoryRouting(results) || fail;
    fail = checkAdvisoryCallSite() || fail;
    fail = checkSeverityGuard() || fail;
  } finally {
    // ✓ temp 目录在 finally 里清：中途抛异常时既不留残留，退出码也仍是失败。
    fs.rmSync(parent, { recursive: true, force: true });
  }
  const bad = SAMPLES.filter((s) => s.expect.length > 0).length;
  console.log(fail === 0
    ? `[i18n] selftest：通过（${bad} 坏 ${SAMPLES.length - bad} 好，锚点全命中）`
    : "[i18n] selftest：不通过");
  process.exit(fail);
}

/** 提示级归属的常驻防线：归属表里每条判据都必须有样本经过，且样本产出的违规经生产分离函数
 *  后落在提示侧、纯提示样本的致命侧必须为空。
 *  ✓ 依据：现网提示条数恰可为 0（名单把分组全解释掉），main 的分离路径在日常运行里一次都
 *    不被激励；无这条断言时「把过滤改成恒 fatal」全部闸门照绿。
 *  ✓ 位置：归属表 = ADVISORY_RULES，分离 = splitAdvisory，本函数只消费它们，✗ 不第三处重算。 */
function checkAdvisoryRouting(results) {
  let fail = 0;
  const split = results.filter((r) => r.errors.length).map((r) => ({ name: r.name, count: r.errors.length, ...splitAdvisory(r.errors) }));
  for (const rule of [...ADVISORY_RULES].sort((a, b) => a - b)) {
    // ✓ 样本必须**纯提示**（致命侧为空）：混在致命样本里时「提示侧被丢弃」看不见退出码差异。
    if (!split.some((r) => r.fatal.length === 0 && r.advice.some((e) => e.rule === rule))) {
      console.log(`ANCHOR MISS  判据${rule} 登记在提示级归属表里，却没有致命侧为空的样本经过分离函数`);
      fail = 1;
    }
  }
  for (const r of split) {
    const leaked = [...new Set(r.fatal.filter((e) => ADVISORY_RULES.has(e.rule)).map((e) => e.rule))];
    if (leaked.length) {
      console.log(`ANCHOR MISS  ${r.name}：判据 ${leaked.join("/")} 属提示级却落进致命侧`);
      fail = 1;
    }
    if (r.fatal.length === 0 && r.advice.length === 0) {
      console.log(`ANCHOR MISS  ${r.name}：${r.count} 条违规经分离后两侧皆空`);
      fail = 1;
    }
  }
  if (!fail) console.log(`OK  提示级归属：判据 ${[...ADVISORY_RULES].sort((a, b) => a - b).join("/")} 各有纯提示样本经过分离函数`);
  return fail;
}

/** 关键调用点的文本钉：四处都必须各存在一次——main 经分离函数取两侧、样本循环经 `specProblems`
 *  校验期望条目、selftest 调用 severity 探针、`matchesExpect` 里 severity 参与比对的那一行。
 *  ✓ 依据：其余防线走的都是**函数本身**，看不见调用点。把 main 的调用删掉退回就地 filter，提示级
 *    就悄悄变成硬失败；把样本循环的 `specProblems` 换成就地判定，校验就分裂成两份口径；把探针的
 *    调用删掉，「缺声明即非法」重新回到无锚点状态；把 severity 那行比对删掉，声明就只是摆设——
 *    四种删除都不会让别的断言变红（注入实证）。
 *  ⚠ 位置：三条正则各自只匹配「带实参的调用形态」，函数定义与本注释都落不进命中数，故每处期望
 *    恰好 1 次；改名或挪走调用点要同步这里的正则。
 *  ⚠ 信任链止于本函数：它自己的调用点没有更下游的钉子——再往下就是进程退出码，无处可钉。 */
function checkAdvisoryCallSite() {
  const src = fs.readFileSync(import.meta.filename, "utf-8");
  const pins = [
    [/=\s*splitAdvisory\(\s*violations\s*\)/g, "main 经分离函数取两侧的调用"],
    [/\.flatMap\(\(\s*w\s*\)\s*=>\s*specProblems\(\s*w\s*\)/g, "样本循环经 specProblems 校验的调用"],
    [/\n\s*fail\s*=\s*checkSeverityGuard\(\)\s*\|\|\s*fail;/g, "selftest 调用 severity 探针"],
    [/if \(\s*w\.advisory !== undefined\s*&&\s*e\.advisory !== w\.advisory\s*\)\s*return false;/g,
      "severity 参与期望比对的判定行"],
  ];
  let fail = 0;
  for (const [re, what] of pins) {
    const hits = (src.match(re) || []).length;
    if (hits !== 1) {
      console.log(`ANCHOR MISS  ${what} ${hits} 处（期望恰好 1 次）`);
      fail = 1;
    }
  }
  if (!fail) console.log(`OK  调用点文本钉：${pins.length} 处各 1`);
  return fail;
}

/** 「期望条目必须声明 `advisory`」这条判据自身的探针：拿合成条目反查 `specProblems`。
 *  ✓ 依据：样本循环里的校验没有独立锚点——现网期望全部已声明，把「缺声明即非法」那半句删掉后
 *    没有任何样本会落空，`--selftest` 照旧以 0 退出。探针直接断言「缺声明即
 *    非法 / 补齐即合法」，改坏校验或改坏 `EXPECT_KEYS` 都会当场转红。
 *  ⚠ 只判 `advisory` 这一维：未知键与 msg/where 全缺两维每条真实期望都会经过，不需合成条目。 */
function checkSeverityGuard() {
  const missing = specProblems({ rule: 1, msg: "x" });
  const declared = specProblems({ rule: 1, msg: "x", advisory: false });
  if (!missing.some((p) => /advisory/.test(p))) {
    console.log("ANCHOR MISS  severity 守卫失效：缺 `advisory` 的期望条目未被判非法");
    return 1;
  }
  if (declared.length) {
    console.log(`ANCHOR MISS  severity 守卫误伤：已声明的合法条目被判非法 ${JSON.stringify(declared)}`);
    return 1;
  }
  console.log("OK  severity 守卫：缺声明即非法、补齐即合法");
  return 0;
}

const ALLOWED_FLAGS = ["--selftest", "--budget-write", "--dup-allow-write"];
const flags = process.argv.slice(2);
const unknown = flags.filter((f) => !ALLOWED_FLAGS.includes(f));
// ✓ 未知参数必须红：`--budgetwrite` 这类拼写若静默走全量分支，会以「通过」收场。
if (unknown.length || flags.length > 1) {
  console.log(`[i18n] ✗ 参数不识别：${JSON.stringify(flags)}（只支持 ${ALLOWED_FLAGS.join(" / ")}，且只能给一个）`);
  process.exit(1);
}

if (flags[0] === "--selftest") selftest();
else if (flags[0] === "--budget-write") budgetWrite();
else if (flags[0] === "--dup-allow-write") dupAllowWrite();
else {
  const cfg = prodCfg();
  const violations = collectViolations(cfg);
  // ✓ 判据 7/8/9 是 advisory：打印但 ✗ 不得进入不通过计数与退出码——同值是否刻意只有人能判。
  const { fatal, advice } = splitAdvisory(violations);
  for (const e of fatal) console.log(fmt(e));
  for (const n of advice) console.log(fmt(n));
  if (fatal.length) {
    console.log(`[i18n] ✗ ${fatal.length} 项不通过（判据 ${[...new Set(fatal.map((e) => e.rule))].sort().join("/")}）`);
    process.exit(1);
  }
  console.log(`[i18n] 通过：致命判据全绿${advice.length ? `；提示 ${advice.length} 条（判据 ${[...new Set(advice.map((e) => e.rule))].sort().join("/")} advisory，不影响退出码）` : ""}`);
}
