// 枚举显示名唯一入口 —— 静态审计 + 注入红点（Task 9 的验收工装，不启动应用、不 exec Rust）。
// 用法：node tools/local/verify-enum-i18n.mjs [--rev <git rev>] [--only=base|inject]
// 依赖：仓库根的 `src-tauri/src/{config,taskbar_widget}.rs`、`src-tauri/dist/scripts/{common,popup-devices,settings-devices}.js`、
//       `src-tauri/locales/*.json`；`git` 在 PATH 上（取基线 blob 做 zh 零漂移比对）。
//
// ── 判据口径 ──────────────────────────────────────────────────
// ✓ 键名一律**现算**：从 config.rs 读出枚举存储值，套 `enumLabel` 的归一规则拼键名再去包里查。
//   ✗ 不得把「键名清单」抄进本脚本——抄一份就等于第三个来源，改 config.rs 时本脚本会跟着一起错。
// ✓ 每条检查先断言**锚点命中次数**（0 次或 >1 次都直接红），✗ 不接受「没匹配到就算过」：
//   锚点丢失时后续断言全在空集合上成立，那是恒真式而非通过。
// ✓ 「两页枚举口径分叉」按**形态**判，不按值判：只要任何一页重新出现「枚举存储值 → 中文」的
//   字面量映射（`text: "蓝牙"` / `["bluetooth", "蓝牙"]` / `textContent = "蓝牙"`）就红，
//   与当前两边取值是否恰好相同无关——相同只是还没分叉，不是不会分叉。
// ✓ zh 零漂移比对用**基线 blob**（`--rev`，默认 HEAD）：本轮宣称「纯搬运」，
//   那就把搬运前后的中文逐值对齐，对不上就是改了文案。
//   ⚠ 基线必须是**改前**那个修订：本轮落地后再跑，默认 HEAD 就是改后的形态，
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
  return report("E4 下拉表存纯值 + 与后端白名单同集", pairForm === 0 && han === 0 && off.length === 0,
    `配对形态的表 ${pairForm} 张（期望 0），表内中文 ${han} 枚（期望 0），与白名单差异 ${off.length ? off.join(" / ") : "0"}`);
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
  // 5c 全量：任何 JS 文件里与枚举 zh 值**完全相同**的字符串字面量都是第二份来源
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
  return report("E5 枚举文案无第二份来源", offenders.length === 0,
    offenders.length ? offenders.join(" / ") : "配色表只存 cls、显示名 3 处走 enumLabel、分组消费点 2 处走 t(labelKey)");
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
  const drift = pairs.filter(([k, v]) => corpus.zh[k] !== v)
    .map(([k, v]) => `${k}: 包 "${corpus.zh[k]}" ≠ 基线 "${v}"`);
  return report("E8 zh 零漂移（基线逐值比对）",
    pairs.length >= 24 && drift.length === 0,
    `比对 ${pairs.length} 值（基线卡片裸赋值 ${bare.length} 枚），不一致 ${drift.length ? drift.join(" / ") : "0"}`);
}

function buildCorpus(files) {
  return {
    configRs: files.configRs,
    taskbarRs: files.taskbarRs,
    commonJs: files.commonJs,
    popupJs: files.popupJs,
    settingsDevicesJs: files.settingsDevicesJs,
    settingsAudioJs: files.settingsAudioJs,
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
  zh: read("src-tauri", "locales", "zh-CN.json"),
  en: read("src-tauri", "locales", "en-US.json"),
};
const OLD_FILES = { commonJs: blob("src-tauri/dist/scripts/common.js"), popupJs: blob("src-tauri/dist/scripts/popup-devices.js") };
const CHECKS = [checkPackCoverage, checkCategories, checkOptionTables, checkNoSecondSource,
  checkSingleNormalizer, checkRustSide];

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
  ["zh 值被改写（不是搬运）", (c) => {
    c.zh["enum.device-type.phone"] = "移动电话";
  }, "E8 "],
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
process.exit(allOk && reds === 0 ? 0 : 1);
