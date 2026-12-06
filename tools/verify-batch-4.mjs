// 第四批验收脚本（P2-3 ~ P2-10、P3-1 ~ P3-11，共 18 条）
//
// 用法：在仓库根执行 `node tools/verify-batch-4.mjs`
// 依据：主方案 §6.3「第四批：逐条按 §六 表格『验证』列执行」+ §6.2 的
//       「验证必须可证伪」原则（凡「修复前后取值相同」的检查一律不算验收）。
// 迁移注记：由 verify-batch-4.sh 迁为 .mjs（工具脚本语言收敛）；判据集合与 PASS/FAIL
//   输出口径不变，迁移对账 diff 为空。语言分工 → Wiki 08 §1.1。
//
// ⚠ 硬约定（沿用 verify-batch-2.mjs）：
//   · `grep -c` 零匹配时退出码为 1 ⇒ 一律赋值后比较（sh 时代的坑；
//     .mjs 自实现计数命中 0 是合法值）。
//   · 判据只能锚在**会真正变化的符号**上；写不出命令的条目一律进 MANUAL，
//     不给评审类条目编造「命令」（主方案 §6.3 明文批评过这种伪装）。
//
// 本脚本把 18 条分成四类：
//   命令类（跑具名单测）   —— 逐条列出**真实存在**的测试名（已用 `cargo test -- --list` 核对）
//   结构类（grep 判据）    —— 只对能机械判真伪的条目使用
//   INFO                   —— 存量计数，**不作为闸门**（值会随正常改动漂移）
//   MANUAL                 —— 注入类 / 评审类，脚本不做（会误报）

import { readFileSync, readdirSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { spawnSync } from "node:child_process";

const ROOT = join(dirname(fileURLToPath(import.meta.url)), "..");
process.chdir(ROOT);

let fail = 0;
const chkEq = (name, got, want) => {
  if (String(got) === String(want)) console.log(`PASS  ${name}（实得 ${got}）`);
  else {
    console.log(`FAIL  ${name}（期望 ${want}，实得 ${got}）`);
    fail = 1;
  }
};

const readLines = (p) => readFileSync(join(ROOT, p), "utf-8").split("\n");
const grepCount = (pat, file) =>
  readLines(file).filter((l) => (pat instanceof RegExp ? pat.test(l) : l.includes(pat))).length;

// 统计「代码行」中匹配正则的行数：剔除 `//` 行注释与 `//` 之后的内容，
// 并跳过块注释续行（首个非空白字符是 `*`）。
// ⚠ 已知局限：字符串字面量里的 `//`（如 URL）会被误当注释截断；本仓当前无此情形。
// sh 原版用 awk ERE；迁移后 pattern 一律传 RegExp（`[.]`/`[(]` 已手工改写为 JS 转义）。
const codeCount = (pat, files) => {
  let n = 0;
  for (const f of files) {
    for (const l of readLines(f)) {
      const cut = l.replace(/\/\/.*/, "");
      if (cut.trimStart().startsWith("*")) continue;
      if (pat.test(cut)) n++;
    }
  }
  return n;
};

const walkFiles = (dir, ext) => {
  const out = [];
  for (const e of readdirSync(dir, { withFileTypes: true })) {
    const p = join(dir, e.name);
    if (e.isDirectory()) out.push(...walkFiles(p, ext));
    else if (p.endsWith(ext)) out.push(p);
  }
  return out;
};

console.log("== 第四批（18 条）验收 ==");
console.log("");
console.log("-- 0) 先跑一次完整测试套件，下面逐条从结果里取（避免 18 次 cargo 调用）--");
const r = spawnSync("cargo test --no-default-features", {
  cwd: join(ROOT, "src-tauri"),
  encoding: "utf-8",
  shell: true,
  maxBuffer: 64 * 1024 * 1024,
});
const RESULTS = `${r.stdout ?? ""}${r.stderr ?? ""}`;
const resultLines = RESULTS.split("\n");
// sh 口径：`grep -q "test result: ok"`——输出里出现「test result: ok」才算通过。
// ✗ 不得改判「没有 FAILED 就算过」：编译失败时输出里两者都没有，
// 按「无 FAILED」会误 PASS，且 PASS 行打出 undefined。
if (!RESULTS.includes("test result: ok")) {
  console.log("FAIL  测试套件未通过 —— 后续「命令类」判据将全部失败，请先看 cargo test 输出");
  fail = 1;
} else {
  const last = resultLines.filter((l) => l.includes("test result:")).at(-1);
  console.log(`PASS  测试套件整体通过：${last}`);
}

// sh 口径：`grep -q "^test $2 [.]* ok$"`——`[.]` 是**方括号表达式 = 字面点号**（BRE 与 JS
// 正则同义），匹配 cargo「名字 ... ok」里的分隔点串。✗ 原样保留方括号形态，勿「等价改写」
// 成 `.*`：二者对真实 cargo 输出结果相同（名字后的空格已挡住同名前缀更长的行，注入 A/B
// 实测），但字面忠实是 sh→mjs 对账逐行可比的前提——本次迁移漂移的根因正是把语义读反。
const chkTest = (item, testName) => {
  const re = new RegExp(`^test ${testName} [.]* ok$`);
  if (resultLines.some((l) => re.test(l))) {
    console.log(`PASS  ${item}：${testName}`);
  } else {
    console.log(`FAIL  ${item}：单测 ${testName} 未通过或不存在`);
    fail = 1;
  }
};

// ── 命令类：逐条对应的具名单测 ───────────────────────────────────────
// 每条按主方案 §六「验证」列改写后的口径：抽纯函数 / 边界单测 / 含正控。
console.log("");
console.log("-- 命令类：具名单测（每条对应主方案 §六 该行的『验证』列）--");

// P2-4：重启门槛判定抽成纯函数（主方案要求拆成两个独立谓词，勿合并）
chkTest("P2-4", "tests::should_restart_only_after_two_consecutive_timeouts");
chkTest("P2-4", "tests::is_time_jump_is_strictly_greater_than_8s");
// P2-5：HRESULT 判定抽成纯函数（含「不过度宽泛」的反向断言）
chkTest("P2-5", "audio::tests::apartment_mode_conflict_is_recognized_and_not_over_broad");
// P2-6：图标只写一次（比对两次调用的路径与 mtime）
chkTest("P2-6", "windows::tests::toast_icon_is_written_once_then_cached");
// P2-7：本条的可证伪主判据——两个探针直接断言「发送阶段设备缓存锁已释放」。
//        注入旧形态（guard 活到发送处）后该用例转红，故它不是存在性检查。
chkTest("P2-7", "battery_notify::tests::cache_lock_is_released_before_emit");
// P2-8：上限判定抽成只接 `&mut Config` 的纯函数后，可脱离 AppHandle 直接测
chkTest("P2-8", "commands::tests::tray_device_limit_rejects_without_writing");
chkTest("P2-8", "commands::tests::tray_device_limit_allows_when_one_below");
chkTest("P2-8", "commands::tests::tray_device_toggle_removes_existing_even_at_limit");
// P2-9：只删本应用生成格式（含「用户的 debug_user.log 不得被碰」）
chkTest("P2-9", "process::tests::managed_log_name_accepts_only_own_formats");
chkTest("P2-9", "process::tests::should_delete_log_respects_retention_boundary");
// P2-10：「让出执行器」这条性质由该用例证伪（改回阻塞式 sleep 即转红）
chkTest("P2-10", "windows::tests::dpi_settle_wait_yields_the_executor");
// P3-1：响应体上限的边界两侧
chkTest("P3-1", "update::tests::body_limit_boundary_is_exclusive_at_exact_size");
chkTest("P3-1", "update::tests::body_limit_covers_realistic_and_degenerate_sizes");
// P3-2：版本号缺失段按 0 补齐（并保留「真升级仍能被检出」的正控）
chkTest("P3-2", "update::tests::compare_versions_ignores_missing_trailing_segment");
chkTest("P3-2", "update::tests::version_nums_treat_trailing_zeros_as_equal");
chkTest("P3-2", "update::tests::compare_versions_still_detects_real_bumps");
// P3-3：回差重新武装（含「抖动带内不得重复提醒」的反向断言）
chkTest("P3-3", "battery_notify::tests::rearm_boundary_excludes_the_jitter_band");
chkTest("P3-3", "battery_notify::tests::recharge_then_drain_notifies_again");
chkTest("P3-3", "battery_notify::tests::rearm_is_per_threshold");
chkTest("P3-3", "battery_notify::tests::jitter_within_band_does_not_re_alert");
// P3-5：超长路径走一遍转换（不 panic 且结果完整）
chkTest("P3-5", "app_icon::tests::long_path_survives_wide_round_trip");
chkTest("P3-5", "app_icon::tests::nt_length_guard_rejects_oversized_reports");
chkTest("P3-5", "app_icon::tests::split_device_path_splits_volume_and_rest");
// P3-6：复用 P1-8 的 CAS 单飞守卫，故随 P1-8 的四个用例验收
chkTest("P3-6", "state::tests::animation_guard_is_exclusive_and_released_on_drop");
chkTest("P3-6", "state::tests::animation_guard_released_when_animation_panics");
chkTest("P3-6", "state::tests::animation_flag_is_reclaimed_after_timeout");
chkTest("P3-6", "state::tests::animation_timeout_boundary");
// P3-9：字段级容错 + 集中归一化（含「合法值不得被动」的反向断言）
chkTest("P3-9", "config::tests::invalid_enum_value_does_not_kill_whole_config");
chkTest("P3-9", "config::tests::normalize_config_replaces_invalid_values_field_by_field");
chkTest("P3-9", "config::tests::normalize_config_keeps_valid_values_untouched");
chkTest("P3-9", "config::tests::normalize_config_battery_threshold_rules_match_frontend");
chkTest("P3-9", "config::tests::default_config_roundtrips_unchanged");
chkTest("P3-9", "config::tests::write_path_finalize_normalizes_before_serializing");
chkTest("P3-9", "config::tests::missing_fields_fall_back_to_field_defaults_not_zero_values");
// P3-11：注册 -> 读取 -> 等待 的顺序（含「先读后注册会丢变更」的证伪用例）
chkTest("P3-11", "tray::tests::theme_watch::register_is_called_before_read");
chkTest("P3-11", "tray::tests::theme_watch::reading_before_registering_would_lose_the_change");
chkTest("P3-11", "tray::tests::theme_watch::change_between_register_and_load_is_captured");
chkTest("P3-11", "tray::tests::theme_watch::read_still_happens_even_if_register_fails");

// ── 结构类：能机械判真伪的条目 ───────────────────────────────────────
console.log("");
console.log("-- 结构类：grep 判据 --");

// P2-3：前端惰性访问层的**边界**——`window.__TAURI__` 的代码行只允许出现在 common.js。
// ✓ 判据按**文件分组钉死现状**（基线 = `settings.js` 恰好 2 处，其余脚本 0 处），
//   ✗ 不得断言「除 common.js 外全为 0」：`settings.js` 那两处是无框标题栏子系统的既有
//   实现，改它属另一条战线（需真机复测最小化/最大化），期望 0 会让本条长期红。
//   新增一处裸访问、或既有两处被改动，分组集合都会变 ⇒ 仍可证伪。
// 注意：本条的可证伪主判据仍是 MANUAL 里的注入项，这条结构判据只保证
//   「裸访问点没有扩散到基线之外」。
// sh 口径：`find src-tauri/dist/scripts -name '*.js' | grep -v '/common.js$'`
const scriptsExceptCommon = walkFiles("src-tauri/dist/scripts", ".js").filter(
  (p) => !p.replace(/\\/g, "/").endsWith("/common.js")
);
// 复用 codeCount 的剥注释口径，✗ 不在此另写一份「什么算代码行」的判定
const bareAccessByFile = scriptsExceptCommon
  .map((p) => [p.replace(/\\/g, "/"), codeCount(/window\.__TAURI__/, [p])])
  .filter(([, n]) => n > 0)
  .sort((a, b) => a[0].localeCompare(b[0]))
  .map(([f, n]) => `${f}:${n}`)
  .join(",");
chkEq("P2-3：裸访问 window.__TAURI__ 的代码行 = 基线集合", bareAccessByFile, "src-tauri/dist/scripts/settings.js:2");
chkEq("P2-3：惰性事件订阅入口 onTauriEvent 存在", grepCount("function onTauriEvent", "src-tauri/dist/scripts/common.js"), 1);

// P2-7：锁内只收集、锁外发送——两个阶段必须拆成独立函数才可能做到
chkEq("P2-7：收集阶段 collect_pending_notices 存在", grepCount("pub fn collect_pending_notices", "src-tauri/src/battery_notify.rs"), 1);
chkEq("P2-7：发送阶段 emit_notifications 存在", codeCount(/fn emit_notifications\(/, ["src-tauri/src/battery_notify.rs"]), 1);
// 本条的**可证伪判据**是单测 `cache_lock_is_released_before_emit`（见上面「命令类」段），
//   它用两个探针直接断言「发送阶段锁已释放」，注入旧形态即转红。
//   下面三条结构判据只负责堵住「绕过唯一入口」这一层，不能替代上面的单测。
chkEq(
  "P2-7：emit_notifications 不得为 pub（杜绝仓内第二处持锁调用）",
  codeCount(/pub fn emit_notifications/, ["src-tauri/src/battery_notify.rs"]),
  0
);
chkEq("P2-7：两段式承载点 notify_low_battery 存在", codeCount(/fn notify_low_battery\(/, ["src-tauri/src/battery_notify.rs"]), 1);
chkEq(
  "P2-7：tray.rs 不得直接调用 emit_notifications（只走 notify_low_battery）",
  codeCount(/emit_notifications/, ["src-tauri/src/tray.rs"]),
  0
);

// P2-8：读与写必须物理上落在同一次加锁内 ⇒ 调用方只允许出现一次 `with_config_mut`
// ⚠ 必须用 code_count 而非 `grep -c`：`commands.rs:333` 的**文档注释**里引用了同一调用
//    形态（用来说明改法），`grep -c` 会把它算成第 2 处 —— 首次运行即产出这个假阳性。
chkEq(
  "P2-8：toggle 的检查+写入合并在同一次 with_config_mut 内",
  codeCount(/with_config_mut\(\|c\| try_toggle_tray_device/, ["src-tauri/src/commands.rs"]),
  1
);
chkEq(
  "P2-8：纯函数 try_toggle_tray_device 存在（脱离 AppHandle 可测）",
  codeCount(/fn try_toggle_tray_device\(c: &mut Config/, ["src-tauri/src/commands.rs"]),
  1
);

// P2-10：异步上下文里的等待必须用 tokio 版；AGENTS.md 与 check.mjs 都要登记
chkEq(
  "P2-10：DPI 等待使用 tokio::time::sleep(..).await",
  grepCount(
    /tokio::time::sleep\(std::time::Duration::from_millis\(200\)\)\.await/,
    "src-tauri/src/windows.rs"
  ),
  1
);
// ✓ 「文档里登记过某条判据」这类检查只能锚**承载它的结构**（索引表行 / 禁则行 / 清单条目），
//   ✗ 不得写成「某个短语全文命中 == 1」：短语计数把「有一处登记」误实现成「全文只出现一次」
//   ⇒ 文档补一句引用、或换个措辞就红，而这种红与缺陷无关，只会教人跳过这条判据。
// 依据：AGENTS.md 的短语在正文与索引表里可被合法复用；check.mjs 头部同类短语在
//   第 8 类的注释里就被再次提及。
// 位置：锚点写法只改本文件下面这几行，判据集合一条不少。
chkEq(
  "P2-10：AGENTS.md 架构纪律索引表已登记「异步上下文禁止 std::thread::sleep」",
  grepCount(/^\|\s*\d+\s*\|\s*异步上下文禁止/, "AGENTS.md"),
  1
);
chkEq(
  "P2-10：check.mjs 头部静态覆盖清单已登记该类别（锚 ` * ` 行首）",
  grepCount(/^ \* .*异步上下文里的阻塞 sleep/, "tools/check.mjs"),
  1
);

// P3-7：约定必须写进 AGENTS.md（分类表本身是评审类）
// ⚠ 原判据的 `.` 是 BRE 任意字符（匹配行内代码反引号），迁移后保留正则语义，
//   并按上面的口径把锚点收到行首的 `✗` 禁则上，不再全文计数短语。
chkEq(
  "P3-7：AGENTS.md 已登记「忽略 Result / let _ = 必须写明为何安全」（✗ 禁则行）",
  grepCount(/^✗ \*\*忽略 .Result. \/ .let _ =. 必须写明/, "AGENTS.md"),
  1
);

// P3-8：check.mjs 头部必须有「已知无法覆盖的类别」一节（与 AGENTS.md 防护边界互相印证）
// ✓ 判据锚定头部那条**装饰线本身**，✗ 不得按全文计数该节名：节名在代码注释里被再次
//   提及是正常写法（第 8 类就写着「见文件头『已知无法覆盖的类别』」），
//   全文计数把「头部有一节」误实现成「全文只出现一次」⇒ 加一句引用就红。
// ✓ 锚点里不得带计划编号：编号不进判据（AGENTS），且它随章节重排漂移，
//   写进锚点等于让「文档改个编号」变成「验收红」。
chkEq(
  "P3-8：check.mjs 头部含「已知无法覆盖的类别」一节",
  grepCount(/^ \* ── 已知无法覆盖的类别/, "tools/check.mjs"),
  1
);

// P3-10：锁序登记表五节齐全 + 加锁入口唯一性（本轮 P3-10 遗留项收敛后新增的判据）
// ✓ 五节的锚点必须带 `//! ` 行首（那是「模块文档的一节标题」这一结构），
//   ✗ 只数短语会放行正文里的引用、也会因正文复用而假红。
for (const sec of [
  "## 一、允许的嵌套边",
  "## 二、禁止的反向边",
  "## 三、锁清单",
  "## 四、持锁做 I/O",
  "## 五、自查方法",
]) {
  const anchored = new RegExp(`^//! ${sec.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")}`);
  chkEq(`P3-10：state.rs 锁序登记含「${sec}」`, grepCount(anchored, "src-tauri/src/state.rs"), 1);
}
// `.lock()` 的代码行只允许出现在 state.rs（lock_unpoisoned 的实现 + 中毒单测）
// sh 口径：`git ls-files 'src-tauri/src/*.rs'`——路径通配会**跨目录**命中全部嵌套 .rs，
// 迁移后用递归枚举等价替代（本仓 src 下无未跟踪 .rs，集合相同）。
const rsExceptState = walkFiles("src-tauri/src", ".rs").filter(
  (p) => !p.replace(/\\/g, "/").endsWith("/state.rs")
);
chkEq(
  "P3-10：state.rs 之外的代码行不得出现裸 .lock()（加锁入口唯一）",
  codeCount(/\.lock\(\)/, rsExceptState),
  0
);

// ── INFO：存量计数（会随正常改动漂移，**不作为闸门**）─────────────────
console.log("");
console.log("-- INFO：存量计数（仅记录，不判失败）--");
{
  let n = 0;
  for (const f of walkFiles("src-tauri/src", ".rs"))
    for (const l of readLines(f)) if (l.includes("let _ = ")) n++;
  console.log(
    `INFO  P3-7：全仓 \`let _ = \` 命中 ${n} 处（报告写作时为 115；该数字随正常改动漂移，故不作判据）`
  );
}

// ── MANUAL：注入类 / 评审类（不给它们编造命令）───────────────────────
console.log("");
console.log(`MANUAL  以下条目按主方案 §六「验证」列只能靠**注入**或**评审**，脚本不做（会误报）：

  · P2-3【已由等价判据覆盖，2026-09-19 实跑】原注入项是「DevTools 里
    \`delete window.__TAURI__\` 后触发一次事件监听路径，断言走防御式分支」。
    等价判据是 \`node tools/local/verify-l1l2.mjs\` 的 H 组：无头 Edge 加载**真实 popup.html**，
    桩把 \`window.__TAURI__\` 做成**部分注入**（\`event\` 在、\`core\` 不在）——
    这正是原注入项要构造的场景。其中 H0 是**前置断言**（此刻 \`getInvoke()\` 为 null，
    否则 H1/H2 是恒真）、H0b 是**对照**（旧形态确实抛 \`TypeError\` ⇒ 守卫非多余）。
    ⚠ 可证伪性已实测：\`--inject-broken=l1\` ⇒ H2 转红（多打一条误导性错误日志）；
    正常模式 H 组全绿。上面那条结构判据（common.js 之外 0 处裸访问）只是**边界检查**，
    不能替代 H 组，但它负责堵住「别处又冒出一个裸访问」。
  · P2-5【评审】COM 公寓契约的文字部分（「进程内统一 STA，不做反初始化」）只能人读。
  · P2-7【已固化为常驻单测，2026-09-19】原注入项（发送前 \`get_devices_cache().try_lock()\`
    应**成功**）已落成 \`battery_notify::tests::cache_lock_is_released_before_emit\`：
    两个 \`#[cfg(test)]\` 探针在两个**真实函数**入口记录锁状态，三段式断言
    ——① 前置：收集阶段**确实持锁**；② 正控：两阶段都被走到（探针被写过）；
    ③ 被测：发送阶段锁**可获取**。对照判据已实测：把 \`emit_notifications\` 挪进
    guard 所在的花括号后，该用例报 \`left: 0, right: 1\` 转红。
    配套改动：\`emit_notifications\` 降为**私有**，仓内不再存在「持锁发送」的第二处入口。
    ⇒ **本条已从 MANUAL 移出**（上面「命令类」段已登记该用例）。
    仍属 MANUAL 的部分：真实硬件上的低电量通知**外观**，那与锁范围无关，不在本轮范围。
  · P2-8【压力手测】脚本化并发发起 N 次 \`toggle_device_tray\`，断言
    \`tray_devices.len()\` 从不超过 \`TRAY_DEVICE_LIMIT\`（= 4）。人手的连点间隔远大于
    竞态窗口，**修复前后都可能通过**，故不算验收。
    （主方案第二十二轮已说明：纯函数单测天然复现不了 TOCTOU；上面的单测覆盖的是
      上限判定本身，不是并发窗口。）
  · P3-7【评审】\`let _ =\` 分类表本身。
  · P3-8【评审】check.mjs 头部与 AGENTS.md「防护边界」的一致性。
  · P3-10【评审】锁序白名单与「持锁区不得调用」清单的语义正确性（脚本只能查存在性）。
  · P3-11【机制层已由等价判据覆盖，2026-09-19 实跑；端到端注入不再执行，接受残余风险】
    原注入项是「在读取点插 \`sleep(50ms)\` 人为撑开窗口，切换主题，观察是否被捕获」。
    它要证的机制是「注册先于读取 ⇒ 窗口内发生的变更不会丢」，而这正是
    \`register_is_called_before_read\` 的**唯一契约**：它断言
    \`ordered_register_then_read\` 的**真实调用序列**。可证伪性已实测：把该函数里
    \`register()\` 与 \`read()\` 两行交换后，\`register_is_called_before_read\` 与
    \`read_still_happens_even_if_register_fails\` **两条同时转红**
    （\`left: ["read","register"]\`）。
    ⇒ 端到端注入相对它的**唯一增量**是「注册表通知链路本身可用」，该层已由
    \`real_state_wrapper_does_not_panic\` 覆盖到「不 panic」；而真实切换系统主题会
    **闪烁用户桌面**，故**不单独执行该注入，接受这一残余风险**（主方案 §8.3 第 14 条
    允许的第二种落地方式）。

  另注：**P3-4 不在本批**。它是 P1-10 的硬前置条件，已在第二批执行并验收
  （见 tools/verify-batch-2.mjs），主方案第二十三轮已把它的「改法+验证」正式移出 §六。`);

console.log("");
if (fail === 0) {
  console.log("第四批验收：通过（含 MANUAL 项，需另行执行）");
} else {
  console.log("第四批验收：**未通过**");
  process.exit(1);
}
