// nsis-dryrun.mjs — NSIS 安装器 / 卸载器干跑样本构建 + 验收矩阵驱动（本机验收工具，不进 CI）
// 职责：把 tauri build 的渲染产物按「身份隔离 + 段模拟」变换成 PeriTrayProto 干跑样本（变体集见 VARIANTS），
//       驱动 nsis_audit.py 跑完安装器 / 卸载器矩阵并汇总，收尾跑 nsis-browse-probe.py 现代目录框腿，
//       结束时清干净全部现场痕迹。
// 用法：node tools/local/nsis-dryrun.mjs [--audit] [--only <前缀子串>]（--real 场景不受 --only 过滤：场景间有装机依赖，恒全跑）
// 依赖：先跑 `npm run tauri build -- --bundles nsis`（渲染脚本在 src-tauri/target/release/nsis/x64/）；
//       makensis（%LOCALAPPDATA%\tauri\NSIS）；python + 同目录 nsis_audit.py。
// ✗ 开发机上不得运行真实 PeriTray 安装器：本工具产出并只运行 PeriTrayProto 隔离样本。
//   依据：样本 MANUFACTURER / PRODUCTNAME / BUNDLEID 全部隔离，安装段被替换为模拟解压，
//   触不到真实产品的文件、注册表与桌面。
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";

const repoRoot = path.resolve(import.meta.dirname, "..", "..");
const genDir = path.join(repoRoot, "src-tauri", "target", "release", "nsis", "x64");
const genScript = path.join(genDir, "installer.nsi");
const nsisSrcDir = path.join(repoRoot, "src-tauri", "nsis");
const uiFile = path.join(nsisSrcDir, "installer-ui.nsh");
const hooksFile = path.join(nsisSrcDir, "installer-hooks.nsh");
const outDir = path.join(repoRoot, "tools", "local", "_out", "nsis-dryrun");
const shotsDir = path.join(outDir, "shots");
const logsDir = path.join(outDir, "logs");
const decoyDir = path.join(outDir, "decoy");
const unDir = path.join(outDir, "un");
const auditPy = path.join(repoRoot, "tools", "local", "nsis_audit.py");
// ✓ $TEMP 必须取 Windows 侧环境变量：NSIS 的 $TEMP = %TEMP%，与 Git Bash 的 /tmp 不是同一个目录
const tempDir = process.env.TEMP;
const dryDirs = ["PeriTrayProtoDryRun", "PeriTrayProtoDryRunFail"];
const markers = ["pt-dry-desktop.txt", "pt-dry-run.txt", "pt-un-data.txt"];
// 卸载数据勾选的真实清理目标：BUNDLEID 已隔离成 com.ptproto.tray（template 的 deleteAppData 段只删这两处 + 隔离注册表键）
const appDataDirs = [path.join(process.env.APPDATA, "com.ptproto.tray"), path.join(process.env.LOCALAPPDATA, "com.ptproto.tray")];
const decoyName = "PeriTrayProto.exe";

const argv = process.argv.slice(2);
const optAudit = argv.includes("--audit");
const optReal = argv.includes("--real");
const only = argv.includes("--only") ? argv[argv.indexOf("--only") + 1] : "";

// ── 变换引擎 ────────────────────────────────────────────────────────────────
// ✓ 两遍式：先全部断言命中数，再一次性应用；任一锚点不恰好命中期望次数 ⇒ ✗ 不写盘
class Jobs {
  constructor(text) {
    this.text = text;
    this.jobs = [];
  }

  sub(name, re, repl, expect = 1) {
    if (!(re instanceof RegExp)) throw new Error(`锚点「${name}」必须是正则`);
    this.jobs.push({ name, re, repl, expect });
  }

  apply() {
    let t = this.text;
    const bad = [];
    for (const j of this.jobs) {
      const flags = j.re.flags.includes("g") ? j.re.flags : j.re.flags + "g";
      const n = (t.match(new RegExp(j.re.source, flags)) || []).length;
      if (n !== j.expect) bad.push(`锚点「${j.name}」命中 ${n} 次（期望 ${j.expect}）`);
    }
    if (bad.length) throw new Error("变换断言失败：\n  " + bad.join("\n  "));
    for (const j of this.jobs) {
      // 替换文本含 NSIS 的 $ 序列，一律走函数式替换（字符串替换会解释 $& $' 等）
      t = t.replace(j.re, () => (typeof j.repl === "function" ? j.repl() : j.repl));
    }
    return t;
  }
}

function readNoBom(p) {
  return fs.readFileSync(p, "utf8").replace(/^\uFEFF/, "").replace(/\r\n/g, "\n");
}

// ── 干跑变换片段 ────────────────────────────────────────────────────────────
const dryDefines = [
  "; 干跑专用：显示名钉回真实产品名（PRODUCTNAME 已隔离），完成页两个动作换成写标记文件",
  "; ✓ 早于 installer-hooks.nsh 定义，供 installer-ui.nsh 的失焦确认选择「探针强制」而非 GetFocus 轮询",
  "!define PT_DRY_UI 1",
  '!define PT_DisplayName "PeriTray"',
  '!define PT_FN_CREATE_DESKTOP_SHORTCUT "PT_Dry_MarkDesktop"',
  '!define PT_FN_RUN_APP "PT_Dry_MarkRun"',
  "; 探针 Var 必须在 installer-hooks.nsh（其内展开 PT_DEFINE_UI）之前声明，否则替换行进 $PT_DryCurX 时报 6000 吞变量",
  "Var PT_DryProbeCmd",
  "Var PT_DryProbeDone",
  "Var PT_DryL0",
  "Var PT_DryL1",
  "Var PT_DryL2",
  "Var PT_DryL3",
  "Var PT_DryFh",
  "Var PT_DryCurX",
  "Var PT_DryCurY",
  "Var PT_DryCurL",
  "Var PT_DryBlur",
  "Var PT_DryCurH",
  "Var PT_DryCurRef",
].join("\n");

const hasChromeTick = readNoBom(uiFile).includes("Function ${P}PT_ChromeTick");

const dryFuncs = [
  "; 干跑专用标记函数：文件出现即证明完成页回调真的调用了对应动作，又✗ 不碰真实桌面、不拉起应用",
  "Function PT_Dry_MarkDesktop",
  '  FileOpen $9 "$TEMP\\pt-dry-desktop.txt" w',
  '  FileWrite $9 "1"',
  "  FileClose $9",
  "FunctionEnd",
  "",
  "Function PT_Dry_MarkRun",
  '  FileOpen $9 "$TEMP\\pt-dry-run.txt" w',
  '  FileWrite $9 "1"',
  "  FileClose $9",
  "FunctionEnd",
  "",
  "; 隔离样本专用 UI 探针：外部审计写命令文件驱动状态，✗ 不移动真鼠标、不抢前台",
  "!macro _PT_DRY_PROBE P",
  "  Function ${P}PT_Dry_StartProbe",
  "    System::Call 'kernel32::GetCurrentProcessId() i .r0'",
  '    StrCpy $PT_DryProbeCmd "$TEMP\\pt-uiprobe-$0.cmd"',
  '    StrCpy $PT_DryProbeDone "$TEMP\\pt-uiprobe-$0.done"',
  "    Delete $PT_DryProbeCmd",
  "    Delete $PT_DryProbeDone",
  "    Delete $PT_DryProbeDone.tmp",
  '    ${NSD_CreateTimer} ${P}PT_Dry_TestTick 50',
  "  FunctionEnd",
  "  Function ${P}PT_Dry_Drive",
  ...(hasChromeTick
    ? ["    Call ${P}PT_ChromeTick", "    Call ${P}PT_BtnHoverTimer"]
    : ["    Call ${P}PT_BtnHoverTimer"]),
  "  FunctionEnd",
  "  Function ${P}PT_Dry_TestTick",
  "    ClearErrors",
  "    FileOpen $PT_DryFh $PT_DryProbeCmd r",
  "    ${If} ${Errors}",
  "      ClearErrors",
  "      Return",
  "    ${EndIf}",
  "    FileRead $PT_DryFh $PT_DryL0",
  "    FileRead $PT_DryFh $PT_DryL1",
  "    FileRead $PT_DryFh $PT_DryL2",
  "    FileRead $PT_DryFh $PT_DryL3",
  "    FileClose $PT_DryFh",
  "    Delete $PT_DryProbeCmd",
  "    IntOp $PT_DryL0 $PT_DryL0 + 0",
  "    IntOp $PT_DryL1 $PT_DryL1 + 0",
  "    IntOp $PT_DryL2 $PT_DryL2 + 0",
  "    IntOp $PT_DryL3 $PT_DryL3 + 0",
  "    ${If} $PT_DryL0 = 0",
  "      ${NSD_KillTimer} ${P}PT_BtnHoverTimer",
  ...(hasChromeTick ? ['      ${NSD_KillTimer} ${P}PT_ChromeTick'] : []),
  "    ${ElseIf} $PT_DryL0 = 1",
  "      StrCpy $PT_DryCurX $PT_DryL1",
  "      StrCpy $PT_DryCurY $PT_DryL2",
  "      StrCpy $PT_DryCurL $PT_DryL3",
  "      Call ${P}PT_Dry_Drive",
  "    ${ElseIf} $PT_DryL0 = 2",
  "      StrCpy $PT_DryCurX -20000",
  "      StrCpy $PT_DryCurY -20000",
  "      StrCpy $PT_DryCurL 0",
  "      Call ${P}PT_Dry_Drive",
  // ✓ 先杀再挂并取生产同节拍（60/15）：不先杀则重复 code-2 会叠定时器，节拍不同则验收口径失真
  "      ${NSD_KillTimer} ${P}PT_BtnHoverTimer",
  "      ${NSD_CreateTimer} ${P}PT_BtnHoverTimer 60",
  ...(hasChromeTick ? ['      ${NSD_KillTimer} ${P}PT_ChromeTick', '      ${NSD_CreateTimer} ${P}PT_ChromeTick 15'] : []),
  "    ${ElseIf} $PT_DryL0 = 6",
  "      StrCpy $PT_DryBlur 1",
  "      Call ${P}PT_Dry_Drive",
  "    ${EndIf}",
  // 光标取证与 Drive 同线程同拍：进程外（审计脚本线程）读不到样本线程的光标，只有写进回执才可靠。
  // ✓ 用 GetCursor（本线程最后一次 SetCursor 的句柄）而不是 GetCursorInfo：
  //   后者返回「当前显示」的共享光标，仅在输入队列获得前台派发后更新，后台样本线程读它拿到的是旧值
  //   （矩阵复跑实测：命中与 LH 翻转都正确，GetCursorInfo 整批读回箭头）。跨调用值走 .r0 + 命名 Var。
  "    System::Call 'user32::LoadCursorW(p 0, p 32649) p .r0'",
  "    StrCpy $PT_DryCurRef $0",
  "    System::Call 'user32::GetCursor() p .r0'",
  "    StrCpy $PT_DryCurH $0",
  // ✓ 回执走「写临时名 → Rename」：审计按 .done 存在即读取，直写会让轮询撞见半截文件（缺列→取证误判）
  "    FileOpen $PT_DryFh $PT_DryProbeDone.tmp w",
  '    FileWrite $PT_DryFh "$PT_DryL0$\\r$\\n$PT_BtnHover$\\r$\\n$PT_DryL1 $PT_DryL2 $PT_DryL3 $R5$\\r$\\n$PT_DryCurH $PT_DryCurRef$\\r$\\n"',
  "    FileClose $PT_DryFh",
  "    Rename $PT_DryProbeDone.tmp $PT_DryProbeDone",
  "  FunctionEnd",
  "!macroend",
  '!insertmacro _PT_DRY_PROBE ""',
  '!insertmacro _PT_DRY_PROBE "un."',
].join("\n");

const dryDirBlock = [
  "  !ifndef PT_DRY_DIR",
  '    !define PT_DRY_DIR "$TEMP\\PeriTrayProtoDryRun"',
  "  !endif",
].join("\n");

const drySleepBlock = [
  "  !ifndef PT_DRY_SLEEP",
  "    !define PT_DRY_SLEEP 120",
  "  !endif",
].join("\n");

// 模拟步进：n 段 × Sleep，让「安装中」状态有可测窗口期，进度值单调上行
function simSteps(prefix, from, n) {
  const lines = [];
  for (let i = 0; i < n; i++) {
    lines.push(`  \${${prefix}SetProgress} ${from + i * 10}`, "  Sleep ${PT_DRY_SLEEP}");
  }
  return lines;
}

// 保留真实宏与钩子（PREINSTALL 的旧版移除 / ENSURE_NOT_RUNNING / 阶段文字 / 收尾 100），
// 只把文件操作换成 Sleep 步进：矩阵测的是界面与流程链，不是 NSIS 自身的解包。
const simInstallSection = [
  "Section Install",
  "  ; 干跑专用：模拟解压替代真实文件操作",
  drySleepBlock,
  dryDirBlock,
  '  CreateDirectory "${PT_DRY_DIR}"',
  '  SetOutPath "${PT_DRY_DIR}"',
  "  ${PT_SetProgress} 3",
  "  !insertmacro NSIS_HOOK_PREINSTALL",
  '  !insertmacro PT_ENSURE_NOT_RUNNING ""',
  "  ${PT_SetStage} PT_StgCopy",
  "  ${PT_SetProgress} 8",
  ...simSteps("PT_", 15, 8),
  "  !ifdef PT_DRY_FAIL",
  '  Abort "无法写入文件: PeriTrayProto.exe"',
  "  !endif",
  "  !ifdef PT_DRY_BADWRITE",
  "  ; 真实 File 失败：目标名占成目录 ⇒ 置 Errors 并继续跑段（3.11 实测）⇒ PT_CHK_FILE 接线显式 Abort（测的是接线，不是模拟指令）",
  '  CreateDirectory "${PT_DRY_DIR}\\blocked"',
  '  File "/oname=${PT_DRY_DIR}\\blocked" "${MAINBINARYSRCPATH}"',
  "  !insertmacro PT_CHK_FILE",
  "  !endif",
  "  !insertmacro NSIS_HOOK_POSTINSTALL",
  "  !ifdef PT_DRY_UN",
  '  WriteUninstaller "${PT_DRY_DIR}\\uninstall.exe"',
  "  !else",
  '  RMDir /r "${PT_DRY_DIR}"',
  "  !endif",
  "  ${If} $PassiveMode = 1",
  "    SetAutoClose true",
  "  ${EndIf}",
  "SectionEnd",
].join("\n");

const simUninstallSection = [
  "Section Uninstall",
  "  ; 干跑专用：模拟移除替代真实删除；「删除应用程序数据」勾选值落标记供审计核对",
  drySleepBlock,
  dryDirBlock,
  '  !insertmacro PT_ENSURE_NOT_RUNNING "un."',
  '  FileOpen $9 "$TEMP\\pt-un-data.txt" w',
  '  FileWrite $9 "$DeleteAppDataCheckboxState"',
  "  FileClose $9",
  "  ${PT_SetStage} PT_StgRemoveFiles",
  "  ${UN_SetProgress} 5",
  ...simSteps("UN_", 15, 5),
  "  ${PT_SetStage} PT_StgRemoveShortcuts",
  "  ${UN_SetProgress} 60",
  ...simSteps("UN_", 70, 3),
  "  !ifdef PT_DRY_UN_FAIL",
  '  Abort "无法移除文件: PeriTrayProto.exe"',
  "  !endif",
  "  !insertmacro NSIS_HOOK_POSTUNINSTALL",
  "  ${If} $PassiveMode = 1",
  "  ${OrIf} $UpdateMode = 1",
  "    SetAutoClose true",
  "  ${EndIf}",
  "SectionEnd",
].join("\n");

// ── 安全闸 ──────────────────────────────────────────────────────────────────
// ✓ 编译前逐份断言：隔离身份必须全部到位，真实产品标识必须为零
//   依据：一旦漏改 PRODUCTNAME / BUNDLEID，样本会写进真实产品的注册表与安装目录。
function safetyGate(text, label) {
  const need = [
    '!define MANUFACTURER "ptproto"',
    '!define PRODUCTNAME "PeriTrayProto"',
    '!define MAINBINARYNAME "PeriTrayProto"',
    '!define BUNDLEID "com.ptproto.tray"',
  ];
  const ban = [
    '!define PRODUCTNAME "PeriTray"',
    '!define MAINBINARYNAME "PeriTray"',
    '!define MANUFACTURER "oneday5799"',
    "com.peri.tray",
    // ✓ 关联 / 深链面当前配置下渲染为零；一旦配置出现，样本会往 Software\Classes 写
    //   「PeriTrayProto.exe」的关联项——须先复核隔离性再接矩阵，✗ 不得静默放行
    "Software\\Classes",
    "APP_ASSOCIATE",
  ];
  for (const n of need) {
    if (!text.includes(n)) throw new Error(`安全闸：${label} 缺少 ${n}`);
  }
  for (const b of ban) {
    if (text.includes(b)) throw new Error(`安全闸：${label} 仍含真实产品标识 ${b}`);
  }
}

// 替换文本含 NSIS 的 $ 序列，一律走函数式替换（字符串替换会把 $9 一类当捕获组解释，
// 当前锚点无分组侥幸无事，✗ 不得依赖）
// simulate=false 时保留真实 Section Install / Uninstall（仅用于 --real 隔离样本），只换身份 + 清 WebView2
function transformBase({ simulate = true, outfile = "PeriTrayProto-dryrun" } = {}) {
  let t = readNoBom(genScript);
  const hooksRe = /^!include "[^"\n]*installer-hooks\.nsh"$/m;
  const jobs = new Jobs(t);
  jobs.sub("身份-MANUFACTURER", /^!define MANUFACTURER "[^"]*"$/m, '!define MANUFACTURER "ptproto"');
  jobs.sub("身份-PRODUCTNAME", /^!define PRODUCTNAME "[^"]*"$/m, '!define PRODUCTNAME "PeriTrayProto"');
  jobs.sub("身份-MAINBINARYNAME", /^!define MAINBINARYNAME "[^"]*"$/m, '!define MAINBINARYNAME "PeriTrayProto"');
  jobs.sub("身份-BUNDLEID", /^!define BUNDLEID "[^"]*"$/m, '!define BUNDLEID "com.ptproto.tray"');
  jobs.sub("产物-OUTFILE", /^!define OUTFILE "[^"]*"$/m, `!define OUTFILE "${outDir}\\${outfile}.exe"`);
  jobs.sub("产物-主二进制源", /^!define MAINBINARYSRCPATH "[^"]*"$/m, `!define MAINBINARYSRCPATH "${decoyDir}\\${decoyName}"`);
  jobs.sub("路径-utils", /^!include "utils\.nsh"$/m, `!include "${genDir}\\utils.nsh"`);
  jobs.sub("路径-FileAssociation", /^!include "FileAssociation\.nsh"$/m, `!include "${genDir}\\FileAssociation.nsh"`);
  jobs.sub("段-WebView2清空", /Section WebView2[\s\S]*?\nSectionEnd/, "Section WebView2\nSectionEnd");
  if (simulate) {
    jobs.sub("段-安装模拟", /^Section Install[\s\S]*?\nSectionEnd/m, simInstallSection);
    jobs.sub("段-卸载模拟", /^Section Uninstall[\s\S]*?\nSectionEnd/m, simUninstallSection);
  }
  t = jobs.apply();
  const m = t.match(hooksRe);
  if (!m || t.split(m[0]).length !== 2) {
    throw new Error(`变换断言失败：锚点「界面-钩子接入点」命中 ${m ? 1 : 0} 次（期望 1）`);
  }
  t = t.replace(m[0], () => dryDefines + `\n!include "${outDir}\\hooks-dry.nsh"\n` + dryFuncs);
  return t;
}

// 英文版：删中文语言表（内核按系统 UI 语言选表，安装器没有 /LANG 开关）、
// 钩子入口换指只含英文 LangString 的 installer-ui-en.nsh，段内 Abort 文案换英文。
// ✓ PT_UNGETLANGUAGE 不引用 ${LANG_SIMPCHINESE}：删表后语言判定链仍可编译
function deriveEn(zhText) {
  const j = new Jobs(zhText);
  j.sub("语言-删MUI表", /^!insertmacro MUI_LANGUAGE "SimpChinese"[^\n]*\n/m, "");
  j.sub("语言-删应用串", /^[ \t]*!include "[^"\n]*SimpChinese\.nsh"[^\n]*\n/m, "");
  j.sub("语言-钩子改道", /^!include "[^"\n]*hooks-dry\.nsh"$/m, `!include "${outDir}\\hooks-en.nsh"`);
  j.sub("文案-Abort写入", /Abort "无法写入文件: PeriTrayProto\.exe"/,
    'Abort "Error opening file for writing: PeriTrayProto.exe"');
  j.sub("文案-Abort删除", /Abort "无法移除文件: PeriTrayProto\.exe"/,
    'Abort "Error deleting file for deletion: PeriTrayProto.exe"');
  return j.apply();
}

function writeEnSupportFiles() {
  const uiText = readNoBom(uiFile);
  const probeJobs = new Jobs(uiText);
  probeJobs.sub("探针-安装欢迎页挂钩",
    /  StrCpy \$9 1\n  Call PT_BuildLocation\n\n  nsDialogs::Show/,
    '  StrCpy $9 1\n  Call PT_BuildLocation\n\n  Call PT_Dry_StartProbe\n  nsDialogs::Show');
  probeJobs.sub("探针-卸载欢迎页挂钩",
    /  Call un\.PT_BuildDataOption\n\n  nsDialogs::Show/,
    '  Call un.PT_BuildDataOption\n\n  Call un.PT_Dry_StartProbe\n  nsDialogs::Show');
  // ✓ 完成页也要重新起探针：NSD 定时器随欢迎页对话框销毁，不补挂钩则 done 页光标腿读不到回执
  probeJobs.sub("探针-安装完成页挂钩",
    /  \$\{NSD_Check\} \$PT_LaunchChk\n\n  nsDialogs::Show/,
    '  ${NSD_Check} $PT_LaunchChk\n\n  Call PT_Dry_StartProbe\n  nsDialogs::Show');
  probeJobs.sub("探针-卸载完成页挂钩",
    /  !insertmacro _PT_MainButton "un\." un\.PT_OnUnFinish\n\n  nsDialogs::Show/,
    '  !insertmacro _PT_MainButton "un." un.PT_OnUnFinish\n\n  Call un.PT_Dry_StartProbe\n  nsDialogs::Show');
  probeJobs.sub("探针-主按钮合成光标",
    /; PT_CURSOR_INPUT_BEGIN[\s\S]*?; PT_CURSOR_INPUT_END/,
    "; PT_CURSOR_INPUT_BEGIN\n    System::Call '*(i $PT_DryCurX, i $PT_DryCurY) p .r0'\n    ; PT_CURSOR_INPUT_END");
  if (hasChromeTick) {
    probeJobs.sub("探针-页头合成光标",
      /; PT_CHROME_INPUT_BEGIN[\s\S]*?; PT_CHROME_INPUT_END/,
      "; PT_CHROME_INPUT_BEGIN\n    StrCpy $PT_CurX $PT_DryCurX\n    StrCpy $PT_CurY $PT_DryCurY\n    StrCpy $PT_CurL $PT_DryCurL\n    ; PT_CHROME_INPUT_END");
  }
  const probeUi = probeJobs.apply();
  fs.writeFileSync(path.join(outDir, "installer-ui-dry.nsh"), "\uFEFF" + probeUi, "utf8");
  const dryHooksJobs = new Jobs(readNoBom(hooksFile));
  dryHooksJobs.sub("钩子-干跑界面改道", /^!include "\$\{__FILEDIR__\}\\installer-ui\.nsh"$/m,
    `!include "${outDir}\\installer-ui-dry.nsh"`);
  fs.writeFileSync(path.join(outDir, "hooks-dry.nsh"), "\uFEFF" + dryHooksJobs.apply(), "utf8");

  const uiLines = probeUi.split("\n");
  const kept = uiLines.filter((l) => !/LangString.*LANG_SIMPCHINESE/.test(l));
  const removed = uiLines.length - kept.length;
  if (removed < 1) throw new Error("英文派生失败：installer-ui.nsh 里没匹配到中文 LangString 行");
  // ✓ 派生正确性 = 双语成对：删掉的每条中文 LangString 必须在英文侧有同名键兜底，
  //   否则 en 样本运行时该文案直接报「未定义」——只数删除行数放行的是半残派生
  const langKey = (l) => (l.match(/^\s*LangString\s+(\S+)/) || [])[1];
  const zhKeys = new Set(uiLines.filter((l) => /^\s*LangString.*LANG_SIMPCHINESE/.test(l)).map(langKey));
  const enKeys = new Set(uiLines.filter((l) => /^\s*LangString.*LANG_ENGLISH/.test(l)).map(langKey));
  const missingEn = [...zhKeys].filter((k) => k && !enKeys.has(k));
  if (zhKeys.size === 0 || missingEn.length > 0) {
    throw new Error(`英文派生不健全：中文 LangString ${zhKeys.size} 条，缺英文对应 ${missingEn.length} 条（${missingEn.slice(0, 5).join(", ")}）`);
  }
  // 位图改纯 GDI 现画后 installer-ui.nsh 不再引 ${__FILEDIR__}\res\，en 版只需删中文 LangString 行
  fs.writeFileSync(path.join(outDir, "installer-ui-en.nsh"), "\uFEFF" + kept.join("\n"), "utf8");

  const hooks = readNoBom(hooksFile);
  const hj = new Jobs(hooks);
  hj.sub("钩子-界面改道", /^!include "\$\{__FILEDIR__\}\\installer-ui\.nsh"$/m,
    `!include "${outDir}\\installer-ui-en.nsh"`);
  fs.writeFileSync(path.join(outDir, "hooks-en.nsh"), "\uFEFF" + hj.apply(), "utf8");
  console.log(`[en] installer-ui-en.nsh（删中文 LangString ${removed} 行）+ hooks-en.nsh 已写出`);
}

// ── 变体矩阵 ────────────────────────────────────────────────────────────────
// 变体集 = {zh, en} × {成功, PT_DRY_FAIL, PT_DRY_BADWRITE(仅 zh 腿)} × 卸载器腿 {无, PT_DRY_UN, PT_DRY_UN+PT_DRY_UN_FAIL}；
// un-*-fail 用独立干跑目录（与成功版分目录，防卸载器样本互踩）
const VARIANTS = [
  { exe: "PeriTrayProto-dryrun", lang: "zh", flags: [], dir: dryDirs[0] },
  { exe: "PeriTrayProto-fail", lang: "zh", flags: ["PT_DRY_FAIL"], dir: dryDirs[0] },
  { exe: "PeriTrayProto-badwrite", lang: "zh", flags: ["PT_DRY_BADWRITE"], dir: dryDirs[0] },
  { exe: "PeriTrayProto-en", lang: "en", flags: [], dir: dryDirs[0] },
  { exe: "PeriTrayProto-en-fail", lang: "en", flags: ["PT_DRY_FAIL"], dir: dryDirs[0] },
  { exe: "PeriTrayProto-un", lang: "zh", flags: ["PT_DRY_UN"], dir: dryDirs[0] },
  { exe: "PeriTrayProto-un-fail", lang: "zh", flags: ["PT_DRY_UN", "PT_DRY_UN_FAIL"], dir: dryDirs[1] },
  { exe: "PeriTrayProto-un-en", lang: "en", flags: ["PT_DRY_UN"], dir: dryDirs[0] },
  { exe: "PeriTrayProto-un-en-fail", lang: "en", flags: ["PT_DRY_UN", "PT_DRY_UN_FAIL"], dir: dryDirs[1] },
];

// un-* 安装器 → 卸载器样本名（生成方式见 genUnSamples）
const UN_SAMPLES = [
  { from: "PeriTrayProto-un", sample: "un-zh", dir: dryDirs[0] },
  { from: "PeriTrayProto-un-fail", sample: "un-zh-fail", dir: dryDirs[1] },
  { from: "PeriTrayProto-un-en", sample: "un-en", dir: dryDirs[0] },
  { from: "PeriTrayProto-un-en-fail", sample: "un-en-fail", dir: dryDirs[1] },
];

function variantScript(baseZh, baseEn, v) {
  let t = v.lang === "en" ? baseEn : baseZh;
  const name = `${v.exe}.exe`;
  const key = "PeriTrayProto-dryrun.exe";
  if (t.split(key).length !== 2) throw new Error(`变体 ${v.exe}：OUTFILE 名锚点命中数异常`);
  t = t.replace(key, name);
  if (v.dir === dryDirs[1]) {
    if (!t.includes(dryDirs[0])) throw new Error(`变体 ${v.exe}：找不到待改名的干跑目录`);
    t = t.split(dryDirs[0]).join(dryDirs[1]);
  }
  return t;
}

function findMakensis() {
  const base = path.join(process.env.LOCALAPPDATA, "tauri", "NSIS");
  for (const p of [path.join(base, "Bin", "makensis.exe"), path.join(base, "makensis.exe")]) {
    if (fs.existsSync(p)) return p;
  }
  throw new Error(`找不到 makensis：${base} 下无 Bin\\makensis.exe 或 makensis.exe`);
}

function compile(makensis, scriptPath, flags, logPath) {
  const args = ["/INPUTCHARSET", "UTF8", "/V2", ...flags.map((f) => "/D" + f), scriptPath];
  const r = spawnSync(makensis, args, { encoding: "buffer", timeout: 300000 });
  const dec = new TextDecoder("gbk");
  const out = dec.decode(r.stdout || Buffer.alloc(0)) + dec.decode(r.stderr || Buffer.alloc(0));
  fs.writeFileSync(logPath, out);
  const unknownVar = out.split("\n").filter((l) => l.includes("warning 6000"));
  if (r.status !== 0 || unknownVar.length) {
    const errLines = out.split("\n").filter((l) => /rror|nvalid|defined|warning 6000/.test(l)).slice(0, 20);
    throw new Error(`makensis 失败（${path.basename(scriptPath)}，退出码 ${r.status}）：\n  ${errLines.join("\n  ") || out.slice(-800)}`);
  }
}

function buildSamples(needed) {
  const mk = findMakensis();
  const zh = transformBase();
  safetyGate(zh, "zh 基础脚本");
  const en = deriveEn(zh);
  safetyGate(en, "en 基础脚本");
  writeEnSupportFiles();
  fs.writeFileSync(path.join(outDir, "dryrun.nsi"), "\uFEFF" + zh, "utf8");
  fs.writeFileSync(path.join(outDir, "dryrun-en.nsi"), "\uFEFF" + en, "utf8");

  const built = [];
  for (const v of VARIANTS) {
    if (!needed.has(v.exe)) continue;
    const script = path.join(outDir, `build-${v.exe}.nsi`);
    const text = variantScript(zh, en, v);
    safetyGate(text, `变体 ${v.exe}`);
    fs.writeFileSync(script, "\uFEFF" + text, "utf8");
    const exe = path.join(outDir, `${v.exe}.exe`);
    rmRetry(exe);
    compile(mk, script, v.flags, path.join(logsDir, `${v.exe}.log`));
    if (!fs.existsSync(exe)) throw new Error(`编译成功但没产出 ${v.exe}.exe`);
    const size = fs.statSync(exe).size;
    console.log(`[build] ${v.exe}.exe ${size.toLocaleString("zh-CN")} 字节`);
    built.push(v);
  }
  if (!built.length) throw new Error("--only 没匹配到任何变体");
  return built;
}

// 样本 exe 可能刚被审计终止、句柄尚未释放：删除带短重试，重试尽仍失败才抛
function rmRetry(p) {
  for (let i = 0; i < 20; i++) {
    try {
      fs.rmSync(p, { force: true });
      return;
    } catch (e) {
      if (e.code !== "EBUSY" && e.code !== "EPERM") throw e;
      Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 500);
    }
  }
  fs.rmSync(p, { force: true });
}

// ── 审计驱动 ────────────────────────────────────────────────────────────────
function cleanMarkers() {
  for (const m of markers) fs.rmSync(path.join(tempDir, m), { force: true });
  // ✓ 探针 cmd/done/tmp 按 PID 落盘：样本进程崩溃时自身的 Delete 走不到，每腿开工前按前缀全扫兜底
  for (const f of fs.readdirSync(tempDir)) {
    if (f.startsWith("pt-uiprobe-")) fs.rmSync(path.join(tempDir, f), { force: true });
  }
}

function runAudit(prefix, exe, extra) {
  cleanMarkers();
  const args = ["-X", "utf8", auditPy, "--exe", exe, "--out", shotsDir, "--prefix", prefix, ...extra];
  const r = spawnSync("python", args, { encoding: "utf8", timeout: 240000, cwd: repoRoot });
  let out = (r.stdout || "") + (r.stderr || "");
  if (r.error) out += "\n" + String(r.error);
  const lines = out.split("\n").map((l) => l.replace(/\r$/, "")).filter((l) => l.trim() !== "");
  const failLines = lines.filter((l) => l.startsWith("FAIL") || /^=== .*[1-9]\d* 条失败/.test(l));
  const passed = r.status === 0;
  console.log(`[${passed ? "PASS" : "FAIL"}] ${prefix}（exit=${r.status}）`);
  if (!passed) {
    for (const l of failLines) console.log("    " + l);
    fs.writeFileSync(path.join(logsDir, `audit-${prefix}.log`), out);
    console.log(`    全文日志：${path.join(logsDir, `audit-${prefix}.log`)}`);
  }
  return passed;
}

// 卸载器样本：带 PT_DRY_UN 的安装器干跑一遍（点完成）写出 uninstall.exe，再拷进 un/
// ✓ 生成前先删旧文件：安装器没写出卸载器时必须报错，✗ 不能拿上一个变体的残留冒领
function genUnSamples(built, results) {
  const names = new Set(built.map((v) => v.exe));
  for (const s of UN_SAMPLES) {
    if (!names.has(s.from)) continue;
    rmRetry(path.join(unDir, `${s.sample}.exe`));
    rmRetry(path.join(tempDir, s.dir, "uninstall.exe"));
    const okRun = runAudit(`gen-${s.sample}`, path.join(outDir, `${s.from}.exe`),
      ["--close-at", "done", "--no-shots"]);
    results.push({ prefix: `gen-${s.sample}`, passed: okRun });
    const src = path.join(tempDir, s.dir, "uninstall.exe");
    if (!fs.existsSync(src)) {
      console.log(`[FAIL] gen-${s.sample}：安装器没有写出 uninstall.exe`);
      continue;
    }
    fs.copyFileSync(src, path.join(unDir, `${s.sample}.exe`));
    console.log(`[sample] un/${s.sample}.exe ${fs.statSync(path.join(unDir, `${s.sample}.exe`)).size.toLocaleString("zh-CN")} 字节`);
  }
}

// 矩阵 = 安装器（版式 / 段内 Abort 失败 / 真实 File 写失败 / 英文 / 诱饵 / 强杀失败 / 叉号出口 / 预置旧版注册表的欢迎页文案）
//      + 卸载器（同一套 + 数据勾选与否双向标记；被动路径未测项留给 --real）；--audit 另跑 gen 生成场景
// preVer：审计前预写 HKCU 卸载键 DisplayVersion + 指向不存在路径的 UninstallString（PT_DetectPrevious 只读这两项，
// PT_RemovePrevious 卸载失败按既有判据覆盖继续），场景间由 purgeReal 清键保证隔离
function scenarioTable() {
  const decoy = path.join(decoyDir, decoyName);
  const exe = (n) => path.join(outDir, `${n}.exe`);
  const un = (n) => path.join(unDir, `${n}.exe`);
  const dataMarker = path.join(tempDir, "pt-un-data.txt");
  return [
    // ✓ zh / en 两条成功腿正向断言完成页标记文件（pt-dry-*），证明 done 页两个动作真的被调用；
    //   gen-* 只写 uninstall.exe 判据，不在此列
    { prefix: "zh", src: "PeriTrayProto-dryrun", exe: exe("PeriTrayProto-dryrun"), extra: ["--guard"], expectMarkers: true },
    { prefix: "zh-ui-interact", src: "PeriTrayProto-dryrun", exe: exe("PeriTrayProto-dryrun"), extra: ["--ui-interact", "--guard"] },
    { prefix: "zh-fail", src: "PeriTrayProto-fail", exe: exe("PeriTrayProto-fail"), extra: ["--guard"] },
    { prefix: "zh-fail-write", src: "PeriTrayProto-badwrite", exe: exe("PeriTrayProto-badwrite"), extra: ["--guard", "--expect-kernel-box"] },
    { prefix: "en", src: "PeriTrayProto-en", exe: exe("PeriTrayProto-en"), extra: ["--guard"], expectMarkers: true },
    { prefix: "en-fail", src: "PeriTrayProto-en-fail", exe: exe("PeriTrayProto-en-fail"), extra: ["--guard"] },
    { prefix: "zh-running", src: "PeriTrayProto-dryrun", exe: exe("PeriTrayProto-dryrun"), extra: ["--decoy", decoy, "--guard"] },
    { prefix: "zh-killfail", src: "PeriTrayProto-dryrun", exe: exe("PeriTrayProto-dryrun"), extra: ["--decoy", decoy, "--kill-fail", "--guard"] },
    { prefix: "en-killfail", src: "PeriTrayProto-en", exe: exe("PeriTrayProto-en"), extra: ["--decoy", decoy, "--kill-fail"] },
    { prefix: "zh-close-welcome", src: "PeriTrayProto-dryrun", exe: exe("PeriTrayProto-dryrun"), extra: ["--close-at", "welcome", "--no-shots"] },
    { prefix: "zh-close-done", src: "PeriTrayProto-dryrun", exe: exe("PeriTrayProto-dryrun"), extra: ["--close-at", "done", "--no-shots"] },
    { prefix: "zh-upgrade-btn", src: "PeriTrayProto-dryrun", exe: exe("PeriTrayProto-dryrun"), preVer: "0.1.0", extra: ["--expect-btn-text", "升级", "--guard"] },
    { prefix: "zh-downgrade-btn", src: "PeriTrayProto-dryrun", exe: exe("PeriTrayProto-dryrun"), preVer: "99.0.0", extra: ["--expect-btn-text", "降级", "--guard"] },
    { prefix: "en-downgrade-btn", src: "PeriTrayProto-en", exe: exe("PeriTrayProto-en"), preVer: "99.0.0", extra: ["--expect-btn-text", "Downgrade", "--guard"] },
    { prefix: "un-zh", sample: "un-zh", exe: un("un-zh"), extra: ["--mode", "uninstaller", "--guard"] },
    // ✓ 卸载器也必须走交互腿：手型光标覆盖清单与勾选框 BUTTON 类腿是双端共用代码，✗ 只测安装器会漏掉整半
    { prefix: "un-zh-ui-interact", sample: "un-zh", exe: un("un-zh"), extra: ["--mode", "uninstaller", "--ui-interact", "--guard"] },
    { prefix: "un-zh-fail", sample: "un-zh-fail", exe: un("un-zh-fail"), extra: ["--mode", "uninstaller", "--guard"] },
    { prefix: "un-en", sample: "un-en", exe: un("un-en"), extra: ["--mode", "uninstaller", "--guard"] },
    { prefix: "un-en-fail", sample: "un-en-fail", exe: un("un-en-fail"), extra: ["--mode", "uninstaller", "--guard"] },
    { prefix: "un-zh-data", sample: "un-zh", exe: un("un-zh"), extra: ["--mode", "uninstaller", "--check-data", "--data-marker", dataMarker] },
    { prefix: "un-zh-data-off", sample: "un-zh", exe: un("un-zh"), extra: ["--mode", "uninstaller", "--data-marker", dataMarker] },
    { prefix: "un-zh-running", sample: "un-zh", exe: un("un-zh"), extra: ["--mode", "uninstaller", "--decoy", decoy, "--guard"] },
    { prefix: "un-zh-killfail", sample: "un-zh", exe: un("un-zh"), extra: ["--mode", "uninstaller", "--decoy", decoy, "--kill-fail", "--guard"] },
    { prefix: "un-zh-close-welcome", sample: "un-zh", exe: un("un-zh"), extra: ["--mode", "uninstaller", "--close-at", "welcome", "--no-shots"] },
    { prefix: "un-zh-close-done", sample: "un-zh", exe: un("un-zh"), extra: ["--mode", "uninstaller", "--close-at", "done", "--no-shots"] },
  ];
}

// ── 现场清理 ────────────────────────────────────────────────────────────────
// ✓ 只按「启动前快照 + ~nsu*.tmp\Un.exe 路径形态」清理本次产生的卸载器副本：
//   用户自己历史留下的 ~nsu* 目录一律不碰
function snapshotUnCopies() {
  const found = [];
  for (const d of fs.readdirSync(tempDir)) {
    if (/^~nsu[^\\/]*$/i.test(d) && fs.existsSync(path.join(tempDir, d, "Un.exe"))) found.push(d);
  }
  return new Set(found);
}

// reg query 命中 = 键存在（用于「跑完之后必须一无所有」的隔离断言）
function regKeyExists(key) {
  const r = spawnSync("reg", ["query", key], { encoding: "utf8", windowsHide: true });
  return r.status === 0;
}

// ✓ 按 PeriTrayProto* 通配收：样本进程名带变体后缀（PeriTrayProto-un.exe 等），只杀主名会漏
function killStragglers() {
  spawnSync("taskkill", ["/F", "/IM", "PeriTrayProto*"], { encoding: "utf8", windowsHide: true });
}

function cleanup(beforeUn) {
  if (optReal) purgeReal();
  killStragglers();
  cleanMarkers();
  for (const d of dryDirs) fs.rmSync(path.join(tempDir, d), { recursive: true, force: true });
  for (const d of appDataDirs) fs.rmSync(d, { recursive: true, force: true });
  for (const d of snapshotUnCopies()) {
    if (!beforeUn.has(d)) fs.rmSync(path.join(tempDir, d), { recursive: true, force: true });
  }
  const left = [];
  const tl = spawnSync("tasklist", ["/FI", `IMAGENAME eq ${decoyName}`, "/NH"], { encoding: "utf8" });
  if ((tl.stdout || "").toLowerCase().includes(decoyName.toLowerCase())) left.push(`残留进程 ${decoyName}`);
  for (const d of dryDirs) {
    if (fs.existsSync(path.join(tempDir, d))) left.push(`残留目录 ${d}`);
  }
  for (const m of markers) {
    if (fs.existsSync(path.join(tempDir, m))) left.push(`残留标记 ${m}`);
  }
  for (const f of fs.readdirSync(tempDir)) {
    if (f.startsWith("pt-uiprobe-")) left.push(`残留探针文件 ${f}`);
  }
  // ✓ 同样按快照差集判残留：用户自己历史的 ~nsu* 不算本次遗留（✗ 直接全数会误伤）
  for (const d of snapshotUnCopies()) {
    if (!beforeUn.has(d)) left.push(`残留卸载器副本 ${d}`);
  }
  // ✓ 隔离身份在收尾后必须一无所有（不区分是否跑了 --real：干跑腿也不许碰这些落点）
  if (fs.existsSync(realInstallDir)) left.push(`残留安装目录 ${realInstallDir}`);
  if (regKeyExists(regUninstallKey)) left.push("残留注册表卸载键 PeriTrayProto");
  for (const d of appDataDirs) {
    if (fs.existsSync(d)) left.push(`残留数据目录 ${d}`);
  }
  if (regKeyExists(regManuKey)) left.push(`残留注册表键 ${regManuKey}`);
  if (regKeyExists("HKCU\\Software\\ptproto")) left.push("残留注册表厂商键 HKCU\\Software\\ptproto");
  if (fs.existsSync(startMenuLnk)) left.push(`残留开始菜单快捷方式 ${startMenuLnk}`);
  if (fs.existsSync(path.join(process.env.USERPROFILE, "Desktop", "PeriTrayProto.lnk"))) left.push("残留桌面快捷方式");
  if (left.length) {
    console.log("残留检查：");
    for (const l of left) console.log("  FAIL " + l);
    // ✓ 判红之外必须兜底清扫：失败腿留下的键 / 目录 / 快捷方式若不清，下次快照差集与断言全被污染
    for (const k of [regUninstallKey, "HKCU\\Software\\ptproto"]) {
      if (regKeyExists(k)) spawnSync("reg", ["delete", k, "/f"], { stdio: "ignore" });
    }
    for (const p of [realInstallDir, startMenuLnk, ...appDataDirs, path.join(process.env.USERPROFILE, "Desktop", "PeriTrayProto.lnk")]) {
      fs.rmSync(p, { recursive: true, force: true });
    }
    for (const d of snapshotUnCopies()) {
      if (!beforeUn.has(d)) fs.rmSync(path.join(tempDir, d), { recursive: true, force: true });
    }
    console.log("  已兜底清扫隔离身份产物（判红保留）");
    return false;
  }
  console.log("残留检查：全部清干净（进程 / 目录 / 标记 / 卸载器副本 / 注册表 / 快捷方式）");
  return true;
}

// ── 真实安装段隔离样本（--real）───────────────────────────────────────────────
// 保留真实 Section Install / Uninstall，装的是 ping.exe 改名的 PeriTrayProto.exe，
// 身份全隔离（HKCU\Software\ptproto\PeriTrayProto + 卸载键 + %LOCALAPPDATA%\PeriTrayProto）。
// 场景：/S 静默、/P 被动、旧版→新版升级、静默写入失败（PT_CHK_FILE 接线）、
//       带 UI 完整流程（真实段 × 自绘页链）、卸载器 UI 流程、UI 升级按钮文案与勾选删除数据的真实清理。
const realExe = () => path.join(outDir, "PeriTrayProto-real.exe");
const oldExe = () => path.join(outDir, "PeriTrayProto-old.exe");
const wfExe = () => path.join(outDir, "PeriTrayProto-real-wf.exe");
const realInstallDir = path.join(process.env.LOCALAPPDATA, "PeriTrayProto");
const regUninstallKey = "HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\PeriTrayProto";
const regManuKey = "HKCU\\Software\\ptproto\\PeriTrayProto";
const startMenuLnk = path.join(process.env.APPDATA, "Microsoft\\Windows\\Start Menu\\Programs", "PeriTrayProto.lnk");

function purgeReal() {
  spawnSync("taskkill", ["/F", "/IM", "PeriTrayProto.exe"], { windowsHide: true });
  fs.rmSync(realInstallDir, { recursive: true, force: true });
  for (const key of [regUninstallKey, regManuKey, "HKCU\\Software\\ptproto"]) {
    spawnSync("reg", ["delete", key, "/f"], { windowsHide: true });
  }
  fs.rmSync(startMenuLnk, { force: true });
  fs.rmSync(path.join(process.env.USERPROFILE, "Desktop", "PeriTrayProto.lnk"), { force: true });
  for (const d of appDataDirs) fs.rmSync(d, { recursive: true, force: true });
}

// 预置「已装旧版」卸载登记：UninstallString 指向不存在文件，防止误启动真实卸载器
function seedPrevVersion(ver) {
  for (const [name, val] of [["UninstallString", `"C:\\nonexistent\\PeriTrayProto-un.exe"`], ["DisplayVersion", ver]]) {
    const r = spawnSync("reg", ["add", regUninstallKey, "/v", name, "/d", val, "/f"], { windowsHide: true });
    if (r.status !== 0) throw new Error(`预置卸载键 ${name} 失败：reg add exit=${r.status}`);
  }
}

// 从渲染脚本读回真实版本号，✗ 不写死（bump 后自动跟随）
function realVersion() {
  const m = readNoBom(genScript).match(/^!define VERSION "([^"]*)"/m);
  if (!m) throw new Error("读不到 !define VERSION");
  return m[1];
}

// 单发替换 + 命中断言：锚点漂移必须报错，✗ 不得静默产出「没改成的旧版样本」
function mustReplace(text, re, repl, label) {
  const flags = re.flags.includes("g") ? re.flags : re.flags + "g";
  const n = (text.match(new RegExp(re.source, flags)) || []).length;
  if (n !== 1) throw new Error(`锚点「${label}」命中 ${n} 次（期望 1）`);
  return text.replace(re, () => repl);
}

function buildRealSamples() {
  const mk = findMakensis();
  const real = transformBase({ simulate: false, outfile: "PeriTrayProto-real" });
  safetyGate(real, "real 脚本");
  fs.writeFileSync(path.join(outDir, "build-PeriTrayProto-real.nsi"), "\uFEFF" + real, "utf8");
  rmRetry(realExe());
  compile(mk, path.join(outDir, "build-PeriTrayProto-real.nsi"), [], path.join(logsDir, "PeriTrayProto-real.log"));
  if (!fs.existsSync(realExe())) throw new Error("real 编译成功但没产出 exe");
  console.log(`[real] PeriTrayProto-real.exe ${fs.statSync(realExe()).size.toLocaleString("zh-CN")} 字节`);
  // 旧版：把 VERSION / VERSIONWITHBUILD 钉成 0.9.0，供升级场景先装
  let old = mustReplace(real, /^!define VERSION "[^"]*"/m, '!define VERSION "0.9.0"', "real-旧版号");
  old = mustReplace(old, /^!define VERSIONWITHBUILD "[^"]*"/m, '!define VERSIONWITHBUILD "0.9.0.0"', "real-旧版完整号");
  old = mustReplace(old, /^!define OUTFILE "[^"]*"/m, `!define OUTFILE "${outDir}\\PeriTrayProto-old.exe"`, "real-旧版产物名");
  fs.writeFileSync(path.join(outDir, "build-PeriTrayProto-old.nsi"), "\uFEFF" + old, "utf8");
  rmRetry(oldExe());
  compile(mk, path.join(outDir, "build-PeriTrayProto-old.nsi"), [], path.join(logsDir, "PeriTrayProto-old.log"));
  console.log(`[real] PeriTrayProto-old.exe ${fs.statSync(oldExe()).size.toLocaleString("zh-CN")} 字节`);
  // 写入失败样本：SetOutPath 后把主程序路径占成目录 ⇒ 真实 Section 的第一条 File 撞墙
  // ⇒ PT_CHK_FILE（IfErrors→Abort）显式中止（验的是模板接线的真实链条，不是模拟指令）
  let wf = mustReplace(real, /^!define OUTFILE "[^"]*"/m, `!define OUTFILE "${outDir}\\PeriTrayProto-real-wf.exe"`, "real-wf-产物名");
  wf = mustReplace(wf, /^  SetOutPath \$INSTDIR$/m,
    '  SetOutPath $INSTDIR\n  CreateDirectory "$INSTDIR\\PeriTrayProto.exe"', "real-wf-占目录注入");
  fs.writeFileSync(path.join(outDir, "build-PeriTrayProto-real-wf.nsi"), "\uFEFF" + wf, "utf8");
  rmRetry(wfExe());
  compile(mk, path.join(outDir, "build-PeriTrayProto-real-wf.nsi"), [], path.join(logsDir, "PeriTrayProto-real-wf.log"));
  if (!fs.existsSync(wfExe())) throw new Error("real-wf 编译成功但没产出 exe");
  console.log(`[real] PeriTrayProto-real-wf.exe ${fs.statSync(wfExe()).size.toLocaleString("zh-CN")} 字节`);
}

function runInstaller(exe, args) {
  const r = spawnSync(exe, args, { encoding: "utf8", timeout: 60000, windowsHide: true });
  return r.status;
}

function pollGone(p, timeoutMs) {
  const end = Date.now() + timeoutMs;
  while (Date.now() < end) {
    if (!fs.existsSync(p)) return true;
    Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 300);
  }
  return !fs.existsSync(p);
}

function regValue(key, name) {
  const r = spawnSync("reg", ["query", key, "/v", name], { encoding: "utf8" });
  if (r.status !== 0) return null;
  const m = (r.stdout || "").match(new RegExp(name + "\\s+REG_[A-Z]+\\s+(.+)", "i"));
  return m ? m[1].trim() : null;
}

// 卸载：uninstall.exe /S 会把自身拷到临时目录再从副本跑，启动器立即退出 ⇒ 轮询安装目录消失
function uninstallSilent() {
  const un = path.join(realInstallDir, "uninstall.exe");
  if (!fs.existsSync(un)) return false;
  runInstaller(un, ["/S"]);
  return pollGone(realInstallDir, 30000);
}

function checkReal(label, results, body) {
  const fails = [];
  body((msg) => fails.push(msg));
  const passed = fails.length === 0;
  console.log(`[${passed ? "PASS" : "FAIL"}] ${label}`);
  for (const f of fails) console.log("    FAIL " + f);
  results.push({ prefix: label, passed });
}

function runRealScenarios(results) {
  const ver = realVersion();
  // ① /S 静默：退出 0 + 文件 + 注册表 + ✗ 无标记（静默不跑页面回调）+ 卸载清干净
  checkReal("real-silent", results, (fail) => {
    purgeReal();
    if (runInstaller(realExe(), ["/S", "/NS"]) !== 0) fail("静默安装退出码非 0");
    if (!fs.existsSync(path.join(realInstallDir, "PeriTrayProto.exe"))) fail("主程序没装出来");
    if (!fs.existsSync(path.join(realInstallDir, "uninstall.exe"))) fail("卸载器没写出");
    if (regValue(regUninstallKey, "DisplayVersion") !== ver) fail(`DisplayVersion 应为 ${ver}`);
    if (fs.existsSync(path.join(tempDir, "pt-dry-desktop.txt")) || fs.existsSync(path.join(tempDir, "pt-dry-run.txt")))
      fail("静默模式出现了完成页标记（静默模式不该跑页面回调）");
    if (!uninstallSilent()) fail("静默卸载后安装目录仍在");
    if (regValue(regUninstallKey, "DisplayName") !== null) fail("卸载后注册表卸载键仍在");
    purgeReal();
  });
  // ② /P 被动：退出 0（链：自定义页 Abort/Return → 系统进度页 → SetAutoClose）
  checkReal("real-passive", results, (fail) => {
    purgeReal();
    if (runInstaller(realExe(), ["/P", "/NS"]) !== 0) fail("被动安装退出码非 0");
    if (!fs.existsSync(path.join(realInstallDir, "PeriTrayProto.exe"))) fail("被动安装没装出主程序");
    if (regValue(regUninstallKey, "DisplayVersion") !== ver) fail("被动安装 DisplayVersion 不对");
    if (!uninstallSilent()) fail("被动安装后静默卸载没清干净");
    purgeReal();
  });
  // ③ 升级：先装旧版 0.9.0 → 新版静默装 → DisplayVersion 变新 + 只有一个 uninstall.exe
  checkReal("real-upgrade", results, (fail) => {
    purgeReal();
    if (runInstaller(oldExe(), ["/S", "/NS"]) !== 0) fail("旧版安装退出码非 0");
    if (regValue(regUninstallKey, "DisplayVersion") !== "0.9.0") fail("旧版 DisplayVersion 不是 0.9.0");
    if (runInstaller(realExe(), ["/S", "/NS"]) !== 0) fail("新版覆盖安装退出码非 0");
    if (regValue(regUninstallKey, "DisplayVersion") !== ver) fail(`升级后 DisplayVersion 应为 ${ver}`);
    const unCount = fs.existsSync(realInstallDir)
      ? fs.readdirSync(realInstallDir).filter((f) => f.toLowerCase() === "uninstall.exe").length : 0;
    if (unCount !== 1) fail(`升级后应只有一个 uninstall.exe，实际 ${unCount}`);
    if (!uninstallSilent()) fail("升级后静默卸载没清干净");
    purgeReal();
  });
  // ④ 真实写入失败（静默）：主程序路径被占成目录 ⇒ PT_CHK_FILE 接线显式 Abort；
  //    退出码 2（探针实测：接线后静默失败 = 2）、没写出卸载器、没有卸载登记 ⇒ 失败没有被当成成功
  checkReal("real-writefail", results, (fail) => {
    purgeReal();
    const ec = runInstaller(wfExe(), ["/S", "/NS"]);
    if (ec !== 2) fail(`写入失败样本静默安装退出码应为 2，实际 [${ec}]（0 = 失败被当成成功）`);
    if (fs.existsSync(path.join(realInstallDir, "uninstall.exe"))) fail("失败安装写出了卸载器");
    if (regValue(regUninstallKey, "DisplayName") !== null) fail("失败安装写了卸载登记");
    purgeReal();
  });
  // ⑤ 带 UI 完整流程（/NS 避免动真实桌面）：真实段 + 自绘页链全程走通
  checkReal("real-ui", results, (fail) => {
    purgeReal();
    if (!runAudit("real-ui", realExe(), ["--args", "/NS"])) fail("real-ui 审计未通过");
    if (!fs.existsSync(path.join(realInstallDir, "PeriTrayProto.exe"))) fail("真实安装段没装出主程序");
    if (!fs.existsSync(path.join(realInstallDir, "uninstall.exe"))) fail("真实安装段没写出卸载器");
    if (regValue(regUninstallKey, "DisplayVersion") !== ver) fail(`真实安装段 DisplayVersion 应为 ${ver}`);
  });
  // ⑥ 卸载器带 UI 流程：吃 ⑤ 的装机，走完向导后安装目录必须消失、登记必须清掉
  checkReal("real-un-ui", results, (fail) => {
    const un = path.join(realInstallDir, "uninstall.exe");
    if (!fs.existsSync(un)) {
      fail("real-un-ui 前置缺失：安装目录里没有 uninstall.exe（⑤ 没装上）");
    } else if (!runAudit("real-un-ui", un, ["--mode", "uninstaller", "--gone", realInstallDir])) {
      fail("real-un-ui 审计未通过");
    }
    if (regValue(regUninstallKey, "DisplayName") !== null) fail("卸载向导后注册表卸载键仍在");
    purgeReal();
  });
  // ⑦ UI 升级：先装 0.9.0 → 带 UI 跑新版，断言欢迎页主按钮是升级文案并走完真实安装段（放 ⑥ 后，不动 ⑤→⑥ 的装机依赖）
  checkReal("real-ui-upgrade", results, (fail) => {
    purgeReal();
    if (runInstaller(oldExe(), ["/S", "/NS"]) !== 0) fail("旧版安装退出码非 0");
    if (!runAudit("real-ui-upgrade", realExe(), ["--args", "/NS", "--expect-btn-text", "升级", "Update"])) fail("real-ui-upgrade 审计未通过");
    if (regValue(regUninstallKey, "DisplayVersion") !== ver) fail(`UI 升级后 DisplayVersion 应为 ${ver}`);
    if (!uninstallSilent()) fail("UI 升级后静默卸载没清干净");
    purgeReal();
  });
  // ⑧ 卸载数据勾选真实清理：静默装机 → 在两处 com.ptproto.tray 数据目录放探针文件 → 勾选「删除应用程序数据」走卸载向导
  //    ✓ 真实腿只以目录消失为判据（pt-un-data.txt 只由干跑模拟段写出，真实卸载段不产生）
  checkReal("real-un-data-ui", results, (fail) => {
    purgeReal();
    if (runInstaller(realExe(), ["/S", "/NS"]) !== 0) fail("前置静默安装退出码非 0");
    for (const d of appDataDirs) {
      fs.mkdirSync(d, { recursive: true });
      fs.writeFileSync(path.join(d, "probe.txt"), "1");
    }
    const un = path.join(realInstallDir, "uninstall.exe");
    if (!runAudit("real-un-data-ui", un, ["--mode", "uninstaller", "--check-data",
      "--gone", realInstallDir])) {
      fail("real-un-data-ui 审计未通过");
    }
    for (const d of appDataDirs) {
      if (fs.existsSync(d)) fail(`勾选删除数据后目录仍在：${d}`);
    }
    if (regValue(regUninstallKey, "DisplayName") !== null) fail("卸载向导后注册表卸载键仍在");
    purgeReal();
  });
}

// ── 主流程 ──────────────────────────────────────────────────────────────────
// ✓ Ctrl+C / 异常退出也要走同一套清场（杀进程、删标记、删 dry 目录）；
//   紧急路径拿不到起始快照时按「当前全是历史」处理——宁漏删本次副本，✗ 不误删用户数据
let emergencyUn = null;
let emergencyDone = false;
function emergencyCleanup() {
  if (emergencyDone) return;
  emergencyDone = true;
  try {
    cleanup(emergencyUn ?? snapshotUnCopies());
  } catch {
    /* 尽力而为：紧急清理失败不再级联抛错 */
  }
}
process.on("SIGINT", () => {
  emergencyCleanup();
  process.exit(130);
});
process.on("exit", emergencyCleanup);

function main() {
  if (!tempDir) throw new Error("环境缺少 TEMP 变量：$TEMP 口径无法对齐");
  if (!fs.existsSync(genScript)) {
    throw new Error(`渲染脚本不存在：${genScript}\n  先跑 npm run tauri build -- --bundles nsis`);
  }
  const genM = fs.statSync(genScript).mtimeMs;
  // ✓ 只有模板 installer.nsi 的内容被烘进渲染产物，须比对它；
  //   installer-ui.nsh / installer-hooks.nsh 由渲染脚本按绝对路径 !include，makensis 实时读取，
  //   改这两个文件无需重跑 tauri build（✗ 若把它们也纳入比对，纯界面迭代会被误拦）。
  if (fs.statSync(path.join(nsisSrcDir, "installer.nsi")).mtimeMs > genM) {
    throw new Error("渲染脚本落后于 src-tauri/nsis/installer.nsi：先重跑 npm run tauri build -- --bundles nsis");
  }
  // ✓ tauri.conf.json 的 bundle 段（安装器语言、图标、卸载数据勾选等）同样被烘进渲染产物
  if (fs.statSync(path.join(repoRoot, "src-tauri", "tauri.conf.json")).mtimeMs > genM) {
    throw new Error("渲染脚本落后于 src-tauri/tauri.conf.json：先重跑 npm run tauri build -- --bundles nsis");
  }
  for (const d of [outDir, shotsDir, logsDir, decoyDir, unDir]) fs.mkdirSync(d, { recursive: true });
  // 诱饵：ping.exe 改名复制，参数由审计侧给 -n 120，跑完自己退或被抓走
  const decoyPath = path.join(decoyDir, decoyName);
  if (!fs.existsSync(decoyPath)) {
    fs.copyFileSync(path.join(process.env.SystemRoot, "System32", "ping.exe"), decoyPath);
  }

  const beforeUn = snapshotUnCopies();
  emergencyUn = beforeUn;
  const allScen = scenarioTable().filter((s) => !only || s.prefix.includes(only));
  const scenUn = new Set(allScen.filter((s) => s.sample).map((s) => s.sample));
  const scenExe = new Set(allScen.filter((s) => s.src).map((s) => s.src));
  // 选中的 un 场景需要先由对应安装器生成样本，安装器本身也须在编译集里
  for (const m of UN_SAMPLES) {
    if (scenUn.has(m.sample)) scenExe.add(m.from);
  }
  const needed = only ? scenExe : new Set(VARIANTS.map((v) => v.exe));

  const results = [];
  let crashed = false;
  try {
    // ✓ 像素腿跑前先探读屏：锁屏 / 显示关闭时 BitBlt 全黑，审计场景会整批假红——判环境不可用直接收工
    if (optAudit || optReal) {
      const pf = spawnSync("python", ["-X", "utf8", auditPy, "--preflight"], { encoding: "utf8", timeout: 30000, cwd: repoRoot });
      if (pf.status === 3) {
        throw new Error(`读屏通道不可用：${String(pf.stdout || "").trim()}\n  解锁屏幕 / 唤醒显示后重跑`);
      }
      if (pf.status !== 0) throw new Error(`preflight 异常退出 ${pf.status}：${pf.stderr || pf.stdout}`);
    }
    if (optAudit) {
      const built = buildSamples(needed);
      genUnSamples(built, results);
      purgeReal();
      for (const s of allScen) {
        if (s.preVer) {
          purgeReal();
          seedPrevVersion(s.preVer);
        }
        let passed = runAudit(s.prefix, s.exe, s.extra);
        // ✓ 每场景收尾即 purge：干跑样本写的是真实卸载注册键，攒到终局只剩兜底清扫，
        //   「残留未清干净」每次必红且场景间不再互相独立
        purgeReal();
        // ✓ 成功腿的正向断言：审计只证「界面链走通」，标记文件才证 done 页动作真的执行
        if (passed && s.expectMarkers) {
          for (const m of ["pt-dry-desktop.txt", "pt-dry-run.txt"]) {
            if (!fs.existsSync(path.join(tempDir, m))) {
              console.log(`${s.prefix}: FAIL done 页标记缺失 ${m}`);
              passed = false;
            }
          }
        }
        results.push({ prefix: s.prefix, passed });
      }
      // ✓ 浏览现代框腿并入矩阵：进程外由 nsis-browse-probe.py 驱动——模态循环里页面定时器停摆，
      //   进程内握手自死锁（判据在该脚本头注释），只能外部断言。样本走 zh 基础形态。
      {
        const probePy = path.join(repoRoot, "tools", "local", "nsis-browse-probe.py");
        const probeExe = path.join(outDir, "PeriTrayProto-dryrun.exe");
        const r = spawnSync("python", ["-X", "utf8", probePy, probeExe], { encoding: "utf8", timeout: 180000, cwd: repoRoot });
        const tail = String(r.stdout || "").trim().split("\n").pop() || "";
        results.push({ prefix: "browse-probe", passed: r.status === 0 });
        if (r.status === 0) console.log(`browse-probe: PASS ${tail}`);
        else console.log(`browse-probe: FAIL exit=${r.status}\n${String(r.stdout || "").slice(-600)}\n${String(r.stderr || "").slice(-300)}`);
        purgeReal();
      }
    }
    if (optReal) {
      buildRealSamples();
      runRealScenarios(results);
    }
    if (!optAudit && !optReal) {
      buildSamples(needed);
      console.log("（未加 --audit/--real：只编译干跑样本）");
    }
  } catch (e) {
    crashed = true;
    console.error("中断：" + (e && e.message ? e.message : e));
  }
  const cleanOk = cleanup(beforeUn);
  emergencyDone = true;
  const failed = results.filter((r) => !r.passed);
  console.log(`=== 汇总：${results.length} 个场景，失败 ${failed.length} 个${crashed ? "（流程中断）" : ""}${cleanOk ? "" : "（残留未清干净）"}`);
  for (const f of failed) console.log("  FAIL " + f.prefix);
  process.exit(failed.length || crashed || !cleanOk ? 1 : 0);
}

main();
