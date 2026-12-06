// 枚举显示名唯一入口 —— 静态审计 + 注入红点（不启动应用、不 exec Rust）。
// 用法：node tools/local/verify-enum-i18n.mjs [--rev <git rev>] [--only=base|inject]
// 依赖：仓库根的 `src-tauri/src/{config,taskbar_widget}.rs`、`src-tauri/dist/scripts/*.js`（全量扫描）、
//       `src-tauri/dist/settings.html`、`src-tauri/locales/*.json`；`git` 在 PATH 上（取基线 blob 做 zh 零漂移比对）。
//
// ── 判据口径 ──────────────────────────────────────────────────
// ✓ 键名一律**现算**：从 config.rs 读出枚举存储值，套 `enumLabel` 的归一规则拼键名再去包里查。
//   ✗ 不得把「键名清单」抄进本脚本——抄一份就等于第三个来源，改 config.rs 时本脚本会跟着一起错。
// ✓ 每条检查先断言**锚点命中次数**（0 次或 >1 次都直接红），✗ 不接受「没匹配到就算过」：
//   锚点丢失时后续断言全在空集合上成立，那是恒真式而非通过。
// ✓ 「两页枚举口径分叉」按**形态**判、不按值判，且 E4/E5 的扫描范围 = `dist/scripts/*.js` **全量**
//   （✗ 只扫点名文件会漏：非点名文件里的旁路形态判绿）。分工：E4 管配对项
//   `["bluetooth", "蓝牙"]`；E5 管文案字段 `bluetooth: { text: "蓝牙" }` /
//   `{ value: "bluetooth", text: "蓝牙" }` 与裸赋值 `el.textContent = "蓝牙"`。
//   与当前两边取值是否恰好相同无关——相同只是还没分叉，不是不会分叉。
// ⚠ 三种形态都以「键 ∈ config.rs 的枚举存储值」为门槛，所以**任意位置**出现一枚等于枚举 zh 值
//   的字符串字面量（实测 popup-audio.js 的菜单标题「输入设备」与 `enum.category.usb` 同值）
//   E4/E5 **判不到**——那一类由 `tools/check-i18n.mjs` 判据 6 的**逐文件裸中文预算相等**兜住
//   （实测：新增裸串或改预算都转红）。✗ 不得为了让本工装覆盖那一类就拆掉键门槛：
//   拆掉后「zh-CN/简体中文」这类合法配对会全体误报，判据反而没人看了。
// ✓ 任务栏位置六档另立两条：E9 按 config.rs 现算档位集，钉「config.rs ↔ 前端存储值表 ↔
//   settings.html 的 data-value」三处同集 + 双轴词条双包在册；E10 扫全量 dist JS 的
//   `档: vertical ? "中文" : "中文"` 与 `档: "包内档位值"` 两类对象项——E4/E5 的键门槛
//   （∈ DEVICE_TYPES / CONN_KINDS）盖不住档位值，这一类第二来源曾整体隐形。
// ✓ E8 的档位腿把基线 map 的每个三元臂 / 平值展开成（键, 中文）对做零漂移；E8b 反向钉
//   「包内 pos-mode 键集 ⊆ 基线档位 × 两轴」，凭空多造的键同样判红。
// ✓ zh 零漂移比对用**基线 blob**（`--rev`，默认 HEAD）：差分验收要求「搬运前后中文逐值不变」，
//   对不上就是改了文案。
//   ⚠ 基线必须是**改前**那个修订：落地后再跑，默认 HEAD 就是改后的形态，
//     配对表锚点必然丢失 ⇒ E8 直接判红（锚点丢失不静默放行）。复跑请带 `--rev 000afca`。
// ✓ 注入不是装饰：每个形态各造一份破损语料喂**同一批**检查函数，必须 DETECTED；
//   注入先自证「破损真的落地」（语料逐字节比对有变化），锚点漂移时判 MISSED 而非 PASS；
//   末尾再跑一次基线语料断言仍 PASS（证明破损是局地的，不是把检查整体打断）。
import fs from "node:fs";
import path from "node:path";
import { execFileSync } from "node:child_process";

const ROOT = path.resolve(path.dirname(new URL(import.meta.url).pathname.replace(/^\/([A-Za-z]:)/, "$1")), "..", "..");
const argv = process.argv.slice(2);
const flag = (name, dflt) => {
  const i = argv.indexOf(name);
  return i >= 0 ? argv[i + 1] : dflt;
};
const ONLY = flag("--only", null);
const HEAD_REV = flag("--rev", "HEAD");
const revExplicit = argv.includes("--rev");
// ⚠ 未带 --rev 时默认 HEAD 已是改后修订 ⇒ 配对表锚点必然丢失（预期红）。
//   复跑要求直接进失败消息：✗ 让读者靠读脚本头或第二份文档才知道该带什么参数。
const REV_HINT = revExplicit
  ? ""
  : "[enum-i18n] ⚠ 未带 --rev：默认 HEAD 是改后修订，配对表锚点必然丢失 ⇒ E8 系锚点红是预期红；复跑请带 --rev <改前修订>（脚本头「zh 零漂移」段）";
// ✓ git 参数走 execFileSync 数组形式且先校验形态，✗ 不接受任意字符串（防 shell 元字符）
if (!/^[0-9a-fA-F]{4,40}$|^HEAD$|^@h$/.test(HEAD_REV)) throw new Error(`非法 rev：${HEAD_REV}`);

const P = (...seg) => path.join(ROOT, ...seg);
const read = (...seg) => fs.readFileSync(P(...seg), "utf8");
const blob = (rel) => execFileSync("git", ["cat-file", "blob", `${HEAD_REV}:${rel}`],
  { cwd: ROOT, maxBuffer: 1 << 24 }).toString();
const CJK = /[\u3400-\u4dbf\u4e00-\u9fff\uf900-\ufaff]/;
// 归一规则必须与 common.js 的 `enumLabel` 同义（`_`→`-` + 转小写）：本脚本是它的**镜像实现**，
// 不是调用它——调用生产函数只能验「函数自洽」，验不出「包里到底建了哪些键」。
const norm = (v) => String(v).replace(/_/g, "-").toLowerCase();

const findings = [];
const report = (id, ok, detail) => {
  findings.push({ id, ok, detail });
  console.log(`${ok ? "PASS" : "FAIL"} ${id} —— ${detail}`);
  return ok;
};

/** 锚点计数断言：命中次数必须恰为 want（默认 1），否则整条检查判红并返回 null。 */
function anchor(id, text, re, want = 1) {
  const gre = new RegExp(re.source, re.flags.includes("g") ? re.flags : `${re.flags}g`);
  const hits = [...text.matchAll(gre)];
  const ok = hits.length === want;
  if (!ok) report(`${id}/锚点`, false, `锚点 ${re.source} 命中 ${hits.length} 次（期望 ${want} 次）`);
  return ok ? hits : null;
}

/** 读 `pub const NAME: [&str; N] = [ "a", "b", … ];` 的字面量集合。 */
function rustConstValues(src, name) {
  const re = new RegExp(`pub const ${name}: \\[&str; \\d+\\] = \\[([\\s\\S]*?)\\];`);
  const m = anchor(`config.rs:${name}`, src, re);
  if (!m) return null;
  return [...m[0][0].matchAll(/"([^"]*)"/g)].map((x) => x[1]);
}

/** 读 `const NAME = [ … ];` / `window.NAME = [ … ];` 整块（含花括号对象数组形态）。 */
function jsArrayBlock(src, name) {
  const re = new RegExp(`(?:window\\.|const )${name} = \\[[\\s\\S]*?\\];`);
  const m = anchor(`js:${name}`, src, re);
  return m ? m[0][0] : null;
}

// ── dist/scripts 全量语料（「任何一页」这条宣称的落点）─────────
// ✓ 扫描范围按目录现取：新页面加进来就自动在册。
// ✗ 不得写死文件清单：清单外的页面永远扫不到，形态判据就退化成点名判据。
const DIST_JS_DIR = P("src-tauri", "dist", "scripts");
function readAllDistJs() {
  const out = {};
  for (const name of fs.readdirSync(DIST_JS_DIR).filter((n) => n.endsWith(".js")).sort()) {
    out[name] = fs.readFileSync(path.join(DIST_JS_DIR, name), "utf8");
  }
  return out;
}
/** 剥整行注释（口径与 5c 同）：判据说明里举的 `["bluetooth", "蓝牙"]` 不是第二份来源。 */
const stripCommentLines = (src) =>
  src.split("\n").filter((l) => !/^\s*(\/\/|\*|\/\*)/.test(l)).join("\n");
/** 枚举存储值白名单（含空值 = 自动探测、含归一形态），一律现算自 config.rs。 */
function enumStorageKeys(corpus) {
  const types = rustConstValues(corpus.configRs, "DEVICE_TYPES");
  const kinds = rustConstValues(corpus.configRs, "CONN_KINDS");
  if (!types || !kinds) return null;
  return new Set(["", ...types, ...kinds, ...types.map(norm), ...kinds.map(norm)]);
}

// ── 检查 1：config.rs 的每个存储值，其键在双包都存在 ──────────
function checkPackCoverage(corpus) {
  const kinds = [
    ["device-type", rustConstValues(corpus.configRs, "DEVICE_TYPES")],
    ["conn-kind", rustConstValues(corpus.configRs, "CONN_KINDS")],
  ];
  if (kinds.some(([, vals]) => !vals)) return false;
  const missing = [];
  const checked = [];
  for (const [kind, vals] of kinds) {
    for (const v of vals) {
      const key = `enum.${kind}.${norm(v)}`;
      checked.push(key);
      if (!corpus.zh[key]) missing.push(`${key}（zh 缺）`);
      if (!corpus.en[key]) missing.push(`${key}（en 缺）`);
      // ✓ en 值不得残留中文（判据 4 也管这条，这里管的是「枚举这一类漏翻最静默」：
      //   回落返回键名，界面上会直接显示 `enum.conn-kind.wired`）
      if (CJK.test(corpus.en[key] || "")) missing.push(`${key}（en 值含中文）`);
    }
  }
  return report("E1 枚举存储值 → 双包键", missing.length === 0,
    `现算 ${checked.length} 枚（device-type ${kinds[0][1].length} + conn-kind ${kinds[1][1].length}），缺失 ${missing.length ? missing.join(" / ") : "0 枚"}`);
}

// ── 检查 2：CATEGORIES 只存键，且存的键都在包里 ───────────────
function checkCategories(corpus) {
  const block = jsArrayBlock(corpus.commonJs, "CATEGORIES");
  if (!block) return false;
  // ✗ 出现 `label: "…"` / `subtitle: "…"`（存中文或存死串）即分叉
  const legacy = [...block.matchAll(/\b(label|subtitle):\s*"([^"]*)"/g)];
  const entries = block.split("\n").map((l) =>
    /key:\s*"([^"]+)".*labelKey:\s*"([^"]+)".*subtitleKey:\s*"([^"]+)"/.exec(l)).filter(Boolean);
  const badKey = [];
  for (const e of entries) {
    for (const k of [e[2], e[3]]) {
      if (!corpus.zh[k] || !corpus.en[k]) badKey.push(`${e[1]} → ${k}`);
    }
  }
  const ok = report("E2 CATEGORIES 只存词条键",
    legacy.length === 0 && entries.length === 5 && badKey.length === 0,
    `条目 ${entries.length} 条（期望 5），残留 label/subtitle ${legacy.length} 处，键不在包 ${badKey.length ? badKey.join(" / ") : "0"}`);
  // ✓ 分组键名文法也现算：`enum.category.<key 转小写>` 与 `-desc` 必须在包里
  const drift = [];
  for (const e of entries) {
    const base = `enum.category.${norm(e[1])}`;
    if (e[2] !== base) drift.push(`${e[1]}: labelKey=${e[2]} ≠ ${base}`);
    if (e[3] !== `${base}-desc`) drift.push(`${e[1]}: subtitleKey=${e[3]} ≠ ${base}-desc`);
  }
  return report("E3 分组键名 = 枚举键名文法", drift.length === 0,
    drift.length ? drift.join(" / ") : "5 组的 labelKey/subtitleKey 都由 key 现算得出");
}

// ── 检查 4：枚举下拉表存纯值（不存配对）────────────────────
function checkOptionTables(corpus) {
  const blocks = ["DEVICE_TYPE_OPTIONS", "CONN_KIND_OPTIONS"].map((n) => jsArrayBlock(corpus.commonJs, n));
  if (blocks.some((b) => !b)) return false;
  // 配对形态 = 表项自身是数组（`["", "默认"],`）；纯值表不会出现 `[[`
  const pairForm = blocks.filter((b) => /\[\s*\[/.test(b)).length;
  const han = blocks.reduce((n, b) => n + [...b.matchAll(/"([^"]*)"/g)].filter((x) => CJK.test(x[1])).length, 0);
  // ✓ 表里的值必须是 config.rs 白名单的子集（空值 = 自动探测，唯一允许白名单外的项）
  const sets = {
    DEVICE_TYPE_OPTIONS: rustConstValues(corpus.configRs, "DEVICE_TYPES"),
    CONN_KIND_OPTIONS: rustConstValues(corpus.configRs, "CONN_KINDS"),
  };
  const off = [];
  for (const [name, vals] of Object.entries(sets)) {
    if (!vals) return false;
    const table = [...(jsArrayBlock(corpus.commonJs, name).matchAll(/"([^"]*)"/g))].map((x) => x[1]);
    for (const v of table) if (v !== "" && !vals.includes(v)) off.push(`${name} 里的 "${v}" 不在 config.rs`);
    for (const v of vals) if (!table.includes(v)) off.push(`${name} 少了 config.rs 的 "${v}"`);
  }
  // ✓ 全量配对项扫描（E4 的覆盖面）：dist/scripts 里**任何**一个 JS 文件重新出现
  //   `["<枚举存储值>", "<中文>"]`，就是枚举显示名的第二份来源（点名表之外的旁路实测判绿过）。
  //   锚点 = 装配点 `enumOptions` 恰一处：它没了 ⇒ 显示名没有合法来源，本检查在空前提上恒真。
  const asm = anchor("common.js:enumOptions", corpus.commonJs, /function enumOptions\(/);
  if (!asm) return false;
  const keys = enumStorageKeys(corpus);
  if (!keys) return false;
  let sweptFiles = 0;
  const pairHits = [];
  for (const [name, src] of Object.entries(corpus.jsFiles)) {
    sweptFiles += 1;
    for (const x of stripCommentLines(src).matchAll(/\[\s*"([A-Za-z0-9_-]*)"\s*,\s*"([^"\n]*)"\s*\]/g)) {
      if (keys.has(x[1]) && CJK.test(x[2])) pairHits.push(`${name}: ["${x[1]}", "${x[2]}"]`);
    }
  }
  return report("E4 下拉表存纯值 + 与后端白名单同集",
    pairForm === 0 && han === 0 && off.length === 0 && pairHits.length === 0,
    `配对形态的表 ${pairForm} 张（期望 0），表内中文 ${han} 枚（期望 0），与白名单差异 ${off.length ? off.join(" / ") : "0"}，`
      + `全量 ${sweptFiles} 个 JS 文件的枚举配对项 ${pairHits.length ? pairHits.join(" / ") : "0"} 处（期望 0），`
      + `装配点锚点命中 ${asm.length} 次（期望 1）`);
}

// ── 检查 5：任何一页不得再自带「存储值 → 中文」映射（两页分叉的形态判据）──
function checkNoSecondSource(corpus) {
  const offenders = [];
  // 5a popup 的配色表不得带文案字段、不得带中文值
  const re = /const CONN_TAG_OVERRIDES = \{[\s\S]*?\n\};/g;
  const m = anchor("popup-devices.js:CONN_TAG_OVERRIDES", corpus.popupJs, re);
  if (!m) return false;
  const table = m[0][0];
  if (/\btext\s*:/.test(table)) offenders.push("CONN_TAG_OVERRIDES 仍有 text 字段");
  if (CJK.test(table)) offenders.push("CONN_TAG_OVERRIDES 内含中文");
  // 5b 卡片标签的显示名必须来自 enumLabel（三处连接标签分支）
  const tagNames = [...corpus.popupJs.matchAll(/textContent\s*=\s*enumLabel\(\s*"conn-kind"/g)].length;
  if (tagNames !== 3) offenders.push(`enumLabel("conn-kind"…) 赋值 ${tagNames} 处（期望 3）`);
  // 5c 点名文件的严格口径：任何与枚举 zh 值**完全相同**的字符串字面量都是第二份来源。
  // ✓ zh 值集合现算自语言包 `enum.*`。
  // ✗ 不在本脚本抄一份中文清单：抄了就成显示名的第三个来源，改包时脚本跟着一起错。
  const zhValues = new Set(Object.entries(corpus.zh)
    .filter(([k]) => k.startsWith("enum.")).map(([, v]) => v));
  for (const [rel, src] of [["popup-devices.js", corpus.popupJs], ["settings-devices.js", corpus.settingsDevicesJs]]) {
    const code = src.split("\n").filter((l) => !/^\s*(\/\/|\*|\/\*)/.test(l)).join("\n");
    for (const x of code.matchAll(/"([^"\n]*)"/g)) {
      if (zhValues.has(x[1])) offenders.push(`${rel} 直出枚举文案 "${x[1]}"`);
    }
  }
  // 5d CATEGORIES 消费点必须现取（两处：分组布局 + 更改分组子菜单）
  const labelKeys = [...corpus.popupJs.matchAll(/t\(\s*cat\.labelKey\s*\)/g)].length;
  if (labelKeys !== 2) offenders.push(`t(cat.labelKey) 消费点 ${labelKeys} 处（期望 2）`);
  if (/cat\.label\b|group\.label\b|\.subtitle\b/.test(corpus.popupJs + corpus.settingsDevicesJs)) {
    offenders.push("仍在读 .label/.subtitle（表里已只剩键）");
  }
  // 5e ✓ 全量形态扫描（E5 的覆盖面）：dist/scripts **每个** JS 文件都扫三种「存储值 → 文案」
  //   形态——对象文案字段、`{ value, text }` 配对、裸赋值给 textContent/innerText/innerHTML。
  //   锚点 = 唯一入口 `enumLabel` 的定义恰一处：定义丢了 ⇒ 前提被拆，判红而非在空集合上算过。
  const allCode = Object.values(corpus.jsFiles).map(stripCommentLines).join("\n");
  const def = anchor("dist 全量:enumLabel 定义", allCode, /function enumLabel\(/);
  if (!def) return false;
  const keys = enumStorageKeys(corpus);
  if (!keys) return false;
  let sweptFiles = 0;
  let formHits = 0;
  for (const [name, src] of Object.entries(corpus.jsFiles)) {
    sweptFiles += 1;
    const code = stripCommentLines(src);
    for (const x of code.matchAll(/([A-Za-z0-9_-]+)\s*:\s*\{[^{}]*?\btext\s*:\s*"([^"\n]*)"/g)) {
      if (keys.has(x[1]) && CJK.test(x[2])) { formHits += 1; offenders.push(`${name} ${x[1]}: { text: "${x[2]}" }`); }
    }
    for (const x of code.matchAll(/\{\s*value\s*:\s*"([A-Za-z0-9_-]*)"[^{}]*?\btext\s*:\s*"([^"\n]*)"/g)) {
      if (keys.has(x[1]) && CJK.test(x[2])) { formHits += 1; offenders.push(`${name} { value: "${x[1]}", text: "${x[2]}" }`); }
    }
    for (const x of code.matchAll(/\.\s*(?:textContent|innerText|innerHTML)\s*=\s*"([^"\n]*)"/g)) {
      if (zhValues.has(x[1])) { formHits += 1; offenders.push(`${name} 裸赋值枚举文案 "${x[1]}"`); }
    }
  }
  return report("E5 枚举文案无第二份来源", offenders.length === 0,
    offenders.length
      ? offenders.join(" / ")
      : `配色表只存 cls、显示名 3 处走 enumLabel、分组消费点 2 处走 t(labelKey)、`
        + `全量 ${sweptFiles} 个 JS 文件的三种映射形态命中 ${formHits} 处（期望 0），`
        + `唯一入口锚点命中 ${def.length} 次（期望 1）`);
}

// ── 检查 6：归一逻辑只有一处（`enum.` 字面量不外泄）──────────
function checkSingleNormalizer(corpus) {
  const all = corpus.commonJs + corpus.popupJs + corpus.settingsDevicesJs + corpus.settingsAudioJs;
  // ✓ 注释行先剥：`enum.<kind>.<config-key>` 这类**写法说明**里的反引号不是引用
  const code = all.split("\n").filter((l) => !/^\s*(\/\/|\*|\/\*)/.test(l)).join("\n");
  const normSites = [...code.matchAll(/replace\(\s*\/_\/g/g)].length;
  const hardKeys = [...code.matchAll(/["'`]enum\./g)];
  // ✓ 上限 = CATEGORIES 的 10 枚键 + `enumLabel` 体内那一枚模板串
  const allowed = 11;
  const off = hardKeys.length !== allowed;
  return report("E6 归一与键名拼接单点", normSites === 1 && !off,
    `归一实现 ${normSites} 处（期望 1），JS 侧 "enum." 字面量 ${hardKeys.length} 枚（期望 ${allowed} = CATEGORIES 10 + enumLabel 模板 1）`);
}

// ── 检查 7：Rust 侧 tooltip 走同一批键，✗ 不得另立 `taskbar.conn.*` ──
function checkRustSide(corpus) {
  const stale = [...corpus.taskbarRs.matchAll(/"(taskbar\.conn\.[a-z0-9-]+)"/g)].map((x) => x[1]);
  const used = [...corpus.taskbarRs.matchAll(/"enum\.conn-kind\.([a-z0-9-]+)"/g)].map((x) => x[1]);
  const kinds = rustConstValues(corpus.configRs, "CONN_KINDS");
  if (!kinds) return false;
  // ✓ tooltip 需要词条的三个变体（蓝牙 / 有线 / 未知走 common.unknown）都要在册
  const expect = ["bluetooth", "wired"];
  const miss = expect.filter((v) => !used.includes(v));
  const unknown = kinds.map(norm);
  const extra = used.filter((v) => !unknown.includes(v));
  const stillInPack = stale.filter((k) => corpus.zh[k]).length;
  return report("E7 Rust tooltip 同键源",
    stale.length === 0 && miss.length === 0 && extra.length === 0 && stillInPack === 0,
    `残留 taskbar.conn 引用 ${stale.length ? stale.join(" / ") : "0"}（包内仍有 ${stillInPack} 枚），enum.conn-kind 用到 ${used.join(",") || "无"}，越界 ${extra.join(",") || "0"} 枚`);
}

// ── 检查 8：zh 零漂移（基线 blob 的中文 ↔ 新包值逐值对齐）──────
function checkZhNoDrift(corpus, old) {
  const pairs = [];
  const posPairs = [];
  let posTiers = [];
  // 8a 对话框下拉：旧表是 `["phone","手机"]` 配对形态
  for (const [blockName, kind] of [["DEVICE_TYPE_OPTIONS", "device-type"], ["CONN_KIND_OPTIONS", "conn-kind"]]) {
    const m = new RegExp(`const ${blockName} = \\[[\\s\\S]*?\\];`).exec(old.commonJs);
    if (!m) {
      report("E8/锚点", false, `基线 ${blockName} 锚点丢失`);
      continue;
    }
    for (const x of m[0].matchAll(/\[\s*"([^"]*)"\s*,\s*"([^"]*)"\s*\]/g)) {
      pairs.push([x[1] ? `enum.${kind}.${norm(x[1])}` : "common.default", x[2], blockName]);
    }
  }
  // 8b 卡片连接标签：旧 `CONN_TAG_OVERRIDES` 的 text
  for (const x of old.popupJs.matchAll(/(\w+):\s*\{\s*text:\s*"([^"]*)"/g)) {
    pairs.push([`enum.conn-kind.${norm(x[1])}`, x[2], "CONN_TAG_OVERRIDES"]);
  }
  // 8c 分组标题/副标题：旧 CATEGORIES 的 label/subtitle
  const catBlock = /window\.CATEGORIES = \[[\s\S]*?\];/.exec(old.commonJs);
  if (!catBlock) report("E8/锚点", false, "基线 CATEGORIES 锚点丢失");
  else {
    for (const x of catBlock[0].matchAll(/key:\s*"([^"]+)"[^}]*label:\s*"([^"]*)"[^}]*subtitle:\s*"([^"]*)"/g)) {
      pairs.push([`enum.category.${norm(x[1])}`, x[2], "CATEGORIES.label"]);
      pairs.push([`enum.category.${norm(x[1])}-desc`, x[3], "CATEGORIES.subtitle"]);
    }
  }
  // 8d 卡片直出的连接标签：旧文件里 `else if (dev.is_bluetooth) { … textContent = "蓝牙" }`
  //    —— 键名从**分支条件**取，✗ 不得从中文值反推（反推等于用被测结论当判据）
  const bare = [...old.popupJs.matchAll(/dev\.is_(bluetooth|wireless_24g)\)\s*\{[\s\S]{0,160}?textContent\s*=\s*"([^"\n]*)"/g)]
    .map((x) => [`enum.conn-kind.${norm(x[1])}`, x[2], "卡片标签裸赋值"]);
  pairs.push(...bare);
  // 8e 任务栏位置六档：基线形态是 `档: vertical ? "纵排" : "横排"`，平值（固定居中 / 手动拖拽）
  //    两轴同值 ⇒ 各展开成两对。键名从**档位键**与**轴**推，✗ 不从中文值反推。
  const mapHits = [...old.settingsTaskbarJs.matchAll(/const map = \{/g)];
  if (mapHits.length !== 1) {
    report("E8/锚点", false, `基线档位 map 锚点命中 ${mapHits.length} 次（期望 1）`);
  } else {
    const body = /const map = \{([\s\S]*?)\n {4}\};/.exec(old.settingsTaskbarJs)[1];
    const seen = new Set();
    for (const x of body.matchAll(/\b([a-z_]+)\s*:\s*vertical\s*\?\s*"([^"]*)"\s*:\s*"([^"]*)"/g)) {
      posPairs.push([`enum.pos-mode-v.${norm(x[1])}`, x[2], "档位 map/纵轴"]);
      posPairs.push([`enum.pos-mode-h.${norm(x[1])}`, x[3], "档位 map/横轴"]);
      seen.add(x[1]);
    }
    for (const x of body.matchAll(/\b([a-z_]+)\s*:\s*"([^"\n]*)"/g)) {
      if (seen.has(x[1])) continue;
      posPairs.push([`enum.pos-mode-v.${norm(x[1])}`, x[2], "档位 map/两轴同值"]);
      posPairs.push([`enum.pos-mode-h.${norm(x[1])}`, x[2], "档位 map/两轴同值"]);
      seen.add(x[1]);
    }
    posTiers = [...seen];
    if (seen.size !== 6) report("E8/锚点", false, `基线档位 map 解析出 ${seen.size} 档（期望 6）`);
  }
  pairs.push(...posPairs);
  const drift = pairs.filter(([k, v]) => corpus.zh[k] !== v)
    .map(([k, v]) => `${k}: 包 "${corpus.zh[k]}" ≠ 基线 "${v}"`);
  const okE8 = report("E8 zh 零漂移（基线逐值比对）",
    pairs.length >= 36 && drift.length === 0,
    `比对 ${pairs.length} 值（基线卡片裸赋值 ${bare.length} 枚、位置档位 ${posPairs.length} 枚 / `
      + `档位 map 锚点 ${mapHits.length} 次），不一致 ${drift.length ? drift.join(" / ") : "0"}`);
  // 8b 键集零扩张：包内 `enum.pos-mode-*` 必须恰等于基线档位 × 两轴，多一枚也算红——
  //    凭空造的键没有任何调用点，却会永久占住 ratchet 与包体积。
  const want = new Set();
  for (const v of posTiers) for (const axis of ["h", "v"]) want.add(`enum.pos-mode-${axis}.${norm(v)}`);
  const extra = [];
  for (const [packName, pack] of [["zh", corpus.zh], ["en", corpus.en]]) {
    for (const k of Object.keys(pack)) {
      if (k.startsWith("enum.pos-mode-") && !want.has(k)) extra.push(`${packName}:${k}`);
    }
  }
  const okE8b = report("E8b pos-mode 键集零扩张",
    want.size === 12 && extra.length === 0,
    `基线推得 ${want.size} 枚键（锚点命中 ${mapHits.length} 次），包内越界 ${extra.length ? extra.join(" / ") : "0"} 枚`);
  return okE8 && okE8b;
}

// ── 检查 9：任务栏位置六档「三处同集」+ 双轴词条双包在册 ──────
// ✓ 档位存储值的权威源 = config.rs 的 `VALID_TASKBAR_POSITIONS`（现算，✗ 不抄清单）：
//   前端表与 settings.html 的 `data-value` 必须与它同集。任一处漏档都不报错，
//   该档只是永远选不出来（后端把非法值归一化回默认档）。
// ✓ 键名文法 = `enum.pos-mode-<h|v>.<存储值归一>`：六档 × 两轴，两包都要在、en 不得残留中文。
function readPositionTiers(corpus) {
  const m = anchor("E9/锚点 config.rs:VALID_TASKBAR_POSITIONS", corpus.configRs,
    /const VALID_TASKBAR_POSITIONS: &\[&str\] = &\[([\s\S]*?)\];/);
  if (!m) return null;
  return [...m[0][1].matchAll(/"([^"]*)"/g)].map((x) => x[1]);
}

function checkPositionTiers(corpus) {
  const tiers = readPositionTiers(corpus);
  const js = anchor("E9/锚点 settings-taskbar.js:POS_MODE_VALUES", corpus.settingsTaskbarJs,
    /const POS_MODE_VALUES = \[([\s\S]*?)\];/);
  if (!tiers || !js) return false;
  const jsVals = [...js[0][1].matchAll(/"([^"]*)"/g)].map((x) => x[1]);
  // HTML 段锚点：两个下拉的 id 各必须命中一次，否则截到的是空段（空集合恒真）
  const idPos = corpus.settingsHtml.split('id="combo-taskbar-position"').length - 1;
  const idScale = corpus.settingsHtml.split('id="combo-taskbar-content-scale"').length - 1;
  if (idPos !== 1 || idScale !== 1) {
    return report("E9/锚点", false, `位置下拉 id 锚点命中 ${idPos}/${idScale} 次（期望 1/1）`);
  }
  const seg = corpus.settingsHtml.slice(
    corpus.settingsHtml.indexOf('id="combo-taskbar-position"'),
    corpus.settingsHtml.indexOf('id="combo-taskbar-content-scale"'),
  );
  const htmlVals = [...seg.matchAll(/data-value="([^"]*)"/g)].map((x) => x[1]);
  const off = [];
  for (const v of tiers) {
    if (!jsVals.includes(v)) off.push(`JS 表少了 "${v}"`);
    if (!htmlVals.includes(v)) off.push(`HTML 少了 data-value "${v}"`);
  }
  for (const v of jsVals) if (!tiers.includes(v)) off.push(`JS 表多出 "${v}"（不在 config.rs）`);
  for (const v of htmlVals) if (!tiers.includes(v)) off.push(`HTML 多出 "${v}"（不在 config.rs）`);
  const missing = [];
  // ⚠ 锚点命中次数按文本现数后**打进结论**（`anchor()` 只判「≠1 就红」，报出的数一律按实测值）
  const hitCfg = corpus.configRs.split("const VALID_TASKBAR_POSITIONS: &[&str] = &[").length - 1;
  const hitJs = corpus.settingsTaskbarJs.split("const POS_MODE_VALUES = [").length - 1;
  for (const v of tiers) {
    for (const axis of ["h", "v"]) {
      const key = `enum.pos-mode-${axis}.${norm(v)}`;
      if (!corpus.zh[key]) missing.push(`${key}（zh 缺）`);
      if (!corpus.en[key]) missing.push(`${key}（en 缺）`);
      if (CJK.test(corpus.en[key] || "")) missing.push(`${key}（en 值含中文）`);
    }
  }
  return report("E9 位置六档三处同集 + 双轴词条在册",
    off.length === 0 && missing.length === 0,
    `现算 ${tiers.length} 档（config.rs ${tiers.length} / JS 表 ${jsVals.length} / HTML ${htmlVals.length}），`
      + `锚点命中 config.rs ${hitCfg} / POS_MODE_VALUES ${hitJs} / combo id ${idPos}+${idScale}（期望各 1），`
      + `集差异 ${off.length ? off.join(" / ") : "0"} 处，${tiers.length * 2} 枚键缺失 ${missing.length ? missing.join(" / ") : "0"} 枚`);
}

// ── 检查 10：位置标签没有「存储值 → 中文」的第二份来源 ──────────
// ✓ 补 E4/E5 的形态盲区：那两条按 `DEVICE_TYPES` / `CONN_KINDS` 白名单筛键，
//   档位值不在其中，`auto_left: vertical ? "自动靠上" : "自动靠左"` 一类曾整体隐形。
//   本检查改用**档位键名 + 包内 pos-mode 的 zh 值**双门槛，扫全量 dist JS 的对象字面量。
function checkPositionLabelSource(corpus) {
  const tiers = readPositionTiers(corpus);
  const asm = anchor("E10/锚点 settings-taskbar.js:enumLabel 取词点", corpus.settingsTaskbarJs,
    /enumLabel\(\s*vertical \? "pos-mode-v" : "pos-mode-h"/);
  if (!tiers || !asm) return false;
  const zhValues = new Set(Object.entries(corpus.zh)
    .filter(([k]) => k.startsWith("enum.pos-mode-")).map(([, v]) => v));
  const offenders = [];
  let swept = 0;
  // ✓ 两条形态各自一次全量扫描（键名门槛用集合筛，✗ 不按档位拼正则：拼出来的
  //   动态正则需要双重转义，是本工装最易写错的一类）
  const reTernary = /\b([a-z_]+)\s*:\s*[^\n{}]*\?\s*"([^"\n]*)"[^\n{}]*:\s*"([^"\n]*)"/g;
  const rePlain = /\b([a-z_]+)\s*:\s*"([^"\n]*)"/g;
  const tierSet = new Set(tiers);
  for (const [name, src] of Object.entries(corpus.jsFiles)) {
    swept += 1;
    const code = stripCommentLines(src);
    for (const x of code.matchAll(reTernary)) {
      if (tierSet.has(x[1]) && (CJK.test(x[2]) || CJK.test(x[3]))) {
        offenders.push(`${name} ${x[1]}: 三元中文 "${x[2]}"/"${x[3]}"`);
      }
    }
    for (const x of code.matchAll(rePlain)) {
      if (tierSet.has(x[1]) && zhValues.has(x[2])) offenders.push(`${name} ${x[1]}: "${x[2]}"`);
    }
  }
  return report("E10 位置标签无第二来源（三元 / 对象项形态）", offenders.length === 0,
    offenders.length
      ? offenders.join(" / ")
      : `全量 ${swept} 个 JS 文件的两类形态命中 0 处，取词点锚点命中 ${asm.length} 次（期望 1）`);
}

function buildCorpus(files) {
  return {
    configRs: files.configRs,
    taskbarRs: files.taskbarRs,
    commonJs: files.commonJs,
    popupJs: files.popupJs,
    settingsDevicesJs: files.settingsDevicesJs,
    settingsAudioJs: files.settingsAudioJs,
    settingsTaskbarJs: files.settingsTaskbarJs,
    settingsHtml: files.settingsHtml,
    // ✓ 逐键浅拷贝：注入只改这一份语料。
    // ✗ 不得写回 BASE_FILES，否则后续检查读到的是上一轮的破损语料。
    jsFiles: { ...files.jsFiles },
    zh: JSON.parse(files.zh),
    en: JSON.parse(files.en),
  };
}

const BASE_FILES = {
  configRs: read("src-tauri", "src", "config.rs"),
  taskbarRs: read("src-tauri", "src", "taskbar_widget.rs"),
  commonJs: read("src-tauri", "dist", "scripts", "common.js"),
  popupJs: read("src-tauri", "dist", "scripts", "popup-devices.js"),
  settingsDevicesJs: read("src-tauri", "dist", "scripts", "settings-devices.js"),
  settingsAudioJs: read("src-tauri", "dist", "scripts", "settings-audio.js"),
  settingsTaskbarJs: read("src-tauri", "dist", "scripts", "settings-taskbar.js"),
  settingsHtml: read("src-tauri", "dist", "settings.html"),
  jsFiles: readAllDistJs(),
  zh: read("src-tauri", "locales", "zh-CN.json"),
  en: read("src-tauri", "locales", "en-US.json"),
};
const OLD_FILES = {
  commonJs: blob("src-tauri/dist/scripts/common.js"),
  popupJs: blob("src-tauri/dist/scripts/popup-devices.js"),
  settingsTaskbarJs: blob("src-tauri/dist/scripts/settings-taskbar.js"),
};
const CHECKS = [checkPackCoverage, checkCategories, checkOptionTables, checkNoSecondSource,
  checkSingleNormalizer, checkRustSide, checkPositionTiers, checkPositionLabelSource];

function runBase() {
  const corpus = buildCorpus(BASE_FILES);
  for (const fn of CHECKS) fn(corpus);
  checkZhNoDrift(corpus, OLD_FILES);
  return findings.every((f) => f.ok);
}

// 破损语料：只动被验的那一处，其余保持生产形态。第三项 = **必须**转红的那条检查
// （✗ 不接受「任意一条红」算 DETECTED：被无关检查碰响，等于本次破损没被对应形态抓到）。
const INJECTIONS = [
  ["包缺键（config 加了 wireless24g 而没建词条）", (c) => {
    c.configRs = c.configRs.replace('"wireless_24g"', '"wireless24g"');
  }, "E1 "],
  ["CATEGORIES 回存中文 label", (c) => {
    c.commonJs = c.commonJs.replace('{ key: "Audio", labelKey:', '{ key: "Audio", label: "音响", labelKey:');
  }, "E2 "],
  ["下拉表退回配对形态（存中文显示名）", (c) => {
    c.commonJs = c.commonJs.replace('const CONN_KIND_OPTIONS = [\n  "",', 'const CONN_KIND_OPTIONS = [\n  ["", "默认"],');
  }, "E4 "],
  ["两页分叉：卡片表重新自带 text 文案", (c) => {
    c.popupJs = c.popupJs.replace('bluetooth: { cls: "bluetooth" },', 'bluetooth: { cls: "bluetooth", text: "蓝牙" },');
  }, "E5 "],
  ["两页分叉：卡片标签硬编码中文", (c) => {
    c.popupJs = c.popupJs.replace('tagEl.textContent = enumLabel("conn-kind", "bluetooth");', 'tagEl.textContent = "蓝牙";');
  }, "E5 "],
  ["归一逻辑外泄到调用点", (c) => {
    c.popupJs = c.popupJs.replace('enumLabel("conn-kind", connOverrideKey);', 'enumLabel("conn-kind", connOverrideKey.replace(/_/g, "-"));');
  }, "E6 "],
  ["Rust tooltip 退回旧键", (c) => {
    c.taskbarRs = c.taskbarRs.replace('crate::i18n::t("enum.conn-kind.wired")', 'crate::i18n::t("taskbar.conn.wired")');
  }, "E7 "],
  ["分组词条键与 key 不再对应（改枚举漏改包）", (c) => {
    c.commonJs = c.commonJs.replace('labelKey: "enum.category.usb"', 'labelKey: "enum.category.other"');
  }, "E3 "],
  ["设置页分组副标题退回硬编码中文", (c) => {
    c.settingsDevicesJs = c.settingsDevicesJs.replace(
      "subtitle.textContent = t(group.subtitleKey);", 'subtitle.textContent = "音频设备";');
  }, "E5 "],
  // ↓ 三条覆盖**新扩的全量范围**（破损都落在点名文件之外，证明扫描真的铺到了整个目录）
  ["非点名文件另立枚举配对表（E4 全量覆盖面）", (c) => {
    c.jsFiles["settings-taskbar.js"] += '\nconst EXTRA_CONN_LABELS = [["wired", "有线"], ["bluetooth", "蓝牙"]];\n';
  }, "E4 "],
  ["非点名文件裸赋值枚举文案（E5 全量覆盖面）", (c) => {
    c.jsFiles["settings-audio.js"] += '\nlabelEl.textContent = "蓝牙";\n';
  }, "E5 "],
  ["从未入册的文件里出现 text 字段映射（E5 全量覆盖面）", (c) => {
    c.jsFiles["settings-about.js"] += '\nconst CONN_TEXTS = { bluetooth: { text: "蓝牙" } };\n';
  }, "E5 "],
  ["zh 值被改写（不是搬运）", (c) => {
    c.zh["enum.device-type.phone"] = "移动电话";
  }, "E8 "],
  // ↓ 七条覆盖**位置六档**这一新增枚举面：E9 的三处同集与锚点丢失、E10 的两类旁路形态、
  //   E8/8e 的档位值零漂移、E8b 的键集零扩张
  ["前端档位表漏一档（集差异）", (c) => {
    c.settingsTaskbarJs = c.settingsTaskbarJs.replace(/^\s*"fixed_center",\r?\n/m, "");
  }, "E9 "],
  ["前端档位表整块丢失（锚点 0 次必须红，不接受空集合恒真）", (c) => {
    c.settingsTaskbarJs = c.settingsTaskbarJs.replace(/const POS_MODE_VALUES = \[[\s\S]*?\];/, "");
  }, "E9"],
  ["HTML 档位项漏一条 data-value（三处同集）", (c) => {
    c.settingsHtml = c.settingsHtml.replace('data-value="fixed_right"', 'data-value="fixed"');
  }, "E9 "],
  ["en 包漏一枚档位词条（双轴在册）", (c) => {
    delete c.en["enum.pos-mode-v.fixed-center"];
  }, "E9 "],
  ["档位标签退回「存储值 → 三元中文」表（E10 的第一类旁路形态，落在非点名文件）", (c) => {
    c.jsFiles["settings-shortcut.js"] +=
      "\nconst POS_LABELS = { auto_left: vertical ? \"自动靠上\" : \"自动靠左\" };\n";
  }, "E10 "],
  ["档位标签退回「存储值 → 平值中文」表（E10 的第二类旁路形态）", (c) => {
    c.jsFiles["settings-about.js"] += "\nconst POS_LABELS = { auto_right: \"自动靠右\" };\n";
  }, "E10 "],
  ["档位 zh 值被改写（8e 腿的零漂移）", (c) => {
    c.zh["enum.pos-mode-h.auto-left"] = "靠左";
  }, "E8 "],
  ["包里凭空多一枚档位键（键集零扩张）", (c) => {
    c.zh["enum.pos-mode-v.auto-leftx"] = "自动靠上";
  }, "E8b"],
];

function runInject() {
  let allOk = true;
  for (const [label, mutate, expect] of INJECTIONS) {
    const corpus = buildCorpus(BASE_FILES);
    const before = JSON.stringify(corpus);
    mutate(corpus);
    // ✓ 破损必须真的落地：注入写的是精确锚点串，锚点漂移时 replace 静默无操作 ⇒ 恒绿的假 DETECTED
    if (JSON.stringify(corpus) === before) {
      console.log(`MISSED   注入：${label} —— 破损未落地（注入锚点没命中）`);
      allOk = false;
      continue;
    }
    findings.length = 0;
    for (const fn of CHECKS) fn(corpus);
    checkZhNoDrift(corpus, OLD_FILES);
    const red = findings.filter((f) => !f.ok);
    const hit = red.some((f) => f.id.startsWith(expect));
    console.log(`${hit ? "DETECTED" : "MISSED   "} 注入：${label} → 期望 ${expect.trim()}，实得 ${red.map((f) => f.id).join(", ") || "无"}`);
    if (!hit) allOk = false;
  }
  // ✓ 注入跑完再验一次基线：破损必须局地，整体被打断的注入没有意义
  findings.length = 0;
  const ok = runBase();
  console.log(`${ok ? "PASS" : "FAIL"} 注入后基线复跑（破损必须局地）`);
  return allOk && ok;
}

let allOk = true;
if (ONLY !== "inject") allOk = runBase() && allOk;
if (ONLY !== "base") allOk = runInject() && allOk;
const reds = findings.filter((f) => !f.ok).length;
console.log(`[enum-i18n] ${ONLY || "base+inject"}：${findings.length} 条判定，红 ${reds} 条`);
if (REV_HINT && findings.some((f) => !f.ok && (f.id.startsWith("E8") || f.id.startsWith("注入后基线")))) {
  console.log(REV_HINT);
}
process.exit(allOk && reds === 0 ? 0 : 1);
