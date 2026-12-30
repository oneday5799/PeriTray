# tools/ —— 闸门、诊断与验收脚本

> 单一来源：闸门清单与纪律见 `AGENTS.md`「提交自动闸门（强制）」，机制与踩坑见 Wiki
> [08-工程化与工具链](https://github.com/oneday5799/PeriTray/wiki/08-%E5%B7%A5%E7%A8%8B%E5%8C%96%E4%B8%8E%E5%B7%A5%E5%85%B7%E9%93%BE)。
> 本文件只回答一个问题：**每个文件是什么、什么时候该用它。**

## 一、闸门类（**承重，删不得**）

| 文件 | 干什么 | 谁调用它 |
|---|---|---|
| `check.mjs` | 前端完整性**十类校验**（HTML 引用双向一致 / 跨文件调用审计 / 同名全局函数遮蔽 / `node --check` / BOM / 五处版本号一致 / Toast 契约 / GDI 空串闸 / 钩子不落后 / 验收脚本不得按用户可见文案定位（窗口与页面元素）） | pre-commit、CI、`verify-final.mjs` |
| `check-i18n.mjs` | 语言包闸门（九条：1–6 致命、7–9 提示）+ 三个开关 `--selftest` / `--budget-write` / `--dup-allow-write`（口径：只数**本脚本**的开关，`--write` / `--lex-selftest` 属 `check-comment-invariants.mjs`，✗ 不合成跨脚本总数）。判据细节见 Wiki 17 §8 / §10 | pre-commit（`src-tauri/locales` / `dist` / `src` / `i18n-debt.txt` / 本文件有暂存改动时）、CI（含 `--selftest`） |
| `i18n-debt.txt` | 判据 6 的**裸中文预算账本**（棘轮：超出红、悄悄变少也红）。只由 `--budget-write` 重写，✗ 不手改 | `check-i18n.mjs` |
| `i18n-dup-allow.txt` | 同值/漂移提示的**豁免名单**（六列 TAB：键A / 键B / zh 快照 / A 的 en 值 / B 的 en 值 / 理由）。每条必须带理由，✗ 不得为凑「提示 0 条」合并文案 | `check-i18n.mjs`（只由 `--dup-allow-write` 重写快照列） |
| `check-clippy.mjs` | `cargo clippy` 闸门：**`-D warnings` + 存量基线 `-A` + 3 条显式开启**（`await_holding_lock` 等）。条数以本文件的 `BASELINE_ALLOW` 为准 | pre-commit（带 `--optional`）、CI（不带，硬失败） |
| `check-rust-warnings.mjs` | 「零**源码**警告」判据：区分 rustc 的 lint 警告与 **Cargo 自己的产物 I/O 诊断**（本机增量目录锁被拒 ⇒ os error 5 的假红） | pre-commit（**唯一调用点**）；CI 走 `RUSTFLAGS: -D warnings` |
| `check-comment-invariants.mjs` | 承重注释不变量闸：登记表 `comment-invariants.txt` 锚定每个承重判据的位置符号与 `✗`/`✓` 计数（删注释 / 改符号 / 删锚点都转红），并机械检出注释内白名单外符号与连用；`--write` 重写行数据与 FLOOR（**保留登记表头原样**），`--lex-selftest` 钉词法器不吃注释 | pre-commit（`src-tauri/src` / `src-tauri/dist` / `tools` 有暂存改动时）、CI（全量） |
| `doc-table-audit.mjs` | 文档体检：表格列数 + 自指型断言（`§N.x` 活指针 / 裸占位符） | CI、pre-commit 手动、`verify-final.mjs` |
| `doc-table-audit.selftest.md` | **故意损坏**的夹具：断言体检判据仍承重（须「退出码 1 且恰好 4 个问题」） | `verify-final.mjs` 第 2 段 |
| `pre-commit` | 提交钩子本体。⚠ **不随仓库走**，重克隆后须 `cp tools/pre-commit .git/hooks/pre-commit` | git |

## 二、诊断类

| 文件 | 干什么 |
|---|---|
| `cdp-eval.mjs` | 通过 **CDP**（WebView2 的调试端口）向运行中的应用求值。⚠ 日志不可用时的兜底手段；端口持有者是 `msedgewebview2.exe` ⇒ **身份用端口不用 PID** |

## 三、生成器与批处理类

| 文件 | 干什么 |
|---|---|
| `generate-app-icons.mjs` | 从内联 SVG 产出 `src-tauri/icons/` 下的**应用 / 托盘**图标。纪律：**生成脚本必须与产物一起入库**——脚本不入库 ⇒ 没人能重新生成、也没人知道它统一过一次 ⇒ 线宽不一致长期残留（widget 图标那批的教训） |
| `generate-widget-icons.mjs` | 把 `icons/widget/*.svg` 渲染成任务栏组件图标（描边统一 13px@256）；源 SVG 与实测记录（`ICON-SOURCES.md` / `MEASURED.txt`）在 `icons/widget/` |
| `svg-offset.mjs` | SVG 路径的**矢量法线偏移**——像素域腐蚀必动外轮廓（断口/鼓包），偏移必须走矢量域；图标生成链的内部工序 |
| `strip-comment-narrative.mjs` | 注释叙事剥离批处理（`--dry` 预览 / `--write` 落盘）——注释体例收敛的执行工具，逐文件传参；体例判据见 Wiki 13 §24 |

## 四、整改验收类（一次性，⚠ 见下方「为什么没删」）

`verify-final.mjs` 是入口（`node tools/verify-final.mjs`），它串起四段：
闸门段 → 文档段 → 脚本段 → MANUAL 段（评审类条目，脚本不做）。

| 文件 | 覆盖 |
|---|---|
| `verify-batch-0.mjs` / `-1.mjs` / `-2.mjs` | 2026-09 审查整改的前三批判据 |
| `verify-batch-4.mjs` | 第四批（58 条）。✓ **2026-09-28 实跑抓到真违规**：v1.4.0-beta.1 新增的任务栏代码里有 12 处裸 `.lock()`，违反「除 `state.rs` 外无例外」 |
| `local/verify-b14.mjs` / `local/verify-l1l2.mjs` | 两条已结案缺陷（B14 快照吞改动 / L1·L2 裸访问 `__TAURI__`）的一次性验收器。**已被移入 `local/`**：不被任何脚本调用，且其观测通道（无头 Edge `--dump-dom`）在本机输出 0 字节 ⇒ 只会 `exit 2` |
| `local/verify-native-crash-capture.mjs` | 原生崩溃自取证的**活体**对照验证：负例（未装过滤器）不得产出文件、正例必须产出 `native_crash_*.txt/.dmp`；两个用例都会让测试进程崩溃退出，属预期 | 改 SEH 过滤器后手动跑 |

### 为什么没删掉这批脚本

三条理由，都是**实跑过**才敢下的结论（2026-09-28）：

1. **它们还能跑，而且有用**：`batch-0/1/2/4` 实跑分别 1 / 3 / 7 / 58 条 PASS，
   `batch-4` 当场抓到上面那条 `.lock()` 真违规——**所有常设闸门都没抓到它**
   （`check.mjs` 不看 Rust 源码，clippy 的 `mutex_atomic` 也不管裸 `.lock()`）。
   「看着过时」和「没价值」是两件事，判据是**跑一遍看它说什么**。
2. **它们是那批整改的账**：判据写死的是「修复前转红 / 修复后转绿」的具体机制，
   删了就等于删掉「当初凭什么说修好了」的证据（Wiki 12 只记结论，不记判据）。
3. **`§x` 指针指向已删除的《修复方案》**：`verify-final.mjs` 头部已写明这一点并给出
   现行出处（Wiki 12 / 13 / 14），**保留原指针正是为了还能对账**。

⚠ **唯一真该修的时点是判据本身腐烂时**（比如绑定到已改名的符号）。发现某条判据
恒真或恒假，就地修或删，**不要**因为「脚本碍眼」而删——`batch-4` 已经证明了它的价值。

## 五、本机脚本类

- `local/` —— 自包含脚本（`probe_*` / `verify-*` / `inject-*` / `shot-*` / `measure-*` / `diag-*` / `cdp-*` /
  `hover-repro` / `dlna_*` 等家族；**总数以 `ls tools/local/*.py tools/local/*.mjs | wc -l` 为准，不在文档写死**）
  + 归档与活体两类 `verify-*.mjs`（见上表）。✗ **全是本机口径**（写死 DPI 125%、任务栏 2560 宽、具体设备名）
  ⇒ 换机器必须重跑并复核期望值。见 `local/README.md`。
- `local/verify-lan-routes.mjs` —— 局域网控制的十一类路由断言（`node:http` 真请求打真服务）。
  **需要** `PM_DEV_CDP_PORT=1` 起的 dev 实例（现取地址与访问码）；`--selftest` 一支不需要实例。
  ⚠ 非零码的分档口径只写在脚本头（红 ≠ 脚本炸），且退出码不述恢复 ⇒ 跑完人工核对设置页。
- `local/verify-lan-page.py` —— LAN 页面在真浏览器里的四项 DOM 断言（自己起 Edge 调试端口，
  按类名 + PID 认领窗口）。**需要**已开启的局域网控制服务；`--selftest` 喂假 CDP 响应，不需要服务。
  ⚠ 上面两支脚本的 **live 腿在本特性批次内未对真服务 / 真浏览器执行过** ⇒ **首次执行即验收
  本身**：红与跳都要按判据口径复核，✗ 不得为了让脚本绿而改断言（`--selftest` 只证判据逻辑没坏）。
- `local/nsis-dryrun.mjs` —— NSIS 单页安装器 / 卸载器的**干跑构建 + 矩阵驱动**：把 `tauri build`
  渲染产物按「身份隔离（PeriTrayProto）+ 段模拟」变换成整套变体样本，`--audit` 串起安装器 / 卸载器
  各场景调 `nsis_audit.py`，收尾跑 `nsis-browse-probe.py` 现代目录框腿，跑完清现场。前置 `npm run tauri build -- --bundles nsis`。
  ✓ 只产隔离样本，✗ 开发机上绝不跑真实 PeriTray 安装器（详见 AGENTS.md NSIS 节）。
- `local/nsis-browse-probe.py` —— 「浏览」弹框腿的进程外回归探针（已并入 `nsis-dryrun.mjs --audit`
  收尾）：点链接 → 必须弹现代
  IFileOpenDialog（DirectUI 面包屑标志类名）→ ESC 取消不改动编辑框且存活 → 再开框 Enter 确定 →
  回填当前路径且进程存活。✗ 不得并进 `nsis_audit.py`：模态框会挂停页面线程的全部定时器，
  审计的探针握手随之停摆（实测同进程等待自死锁）。
- `local/nsis_audit.py` —— 单页界面的本机验收器（版式矩形逐状态相等 / 状态机 / 全程无对话框 /
  叉号置灰 / 诱饵静默结束 / 强杀失败停欢迎页 / 主按钮文案断言 `--expect-btn-text` / 悬停、标题条拖动与
  位置行居中像素断言与「更改」行内编辑链路断言（编辑框预填现值 / 非法路径拒绝 / 取消还原 / 失焦回写 /
  编辑行整体居中）/ 全部可点控件悬停手型光标断言（主按钮 / −/× / 勾选框 / 协议行两链接 / 更改与编辑行链接，
  光标句柄取样本线程探针回执，禁用控件按「灰=箭头」；卸载器欢迎页与完成页同跑）/ 版本号常驻标签各态在场与 × 文字纯度断言
  `--ui-interact`（坐标经干跑样本内探针注入，同样不动真实鼠标）/ 退出码）。**只按类名 + 尺寸 + 纵坐标定位控件**（文案只作断言期望），
  窗口按 `#32770` + PID 认领，点击一律 `PostMessage`（不动真实鼠标）；版式常量从
  `src-tauri/nsis/installer-ui.nsh` 读、按主窗口物理宽反推换算基准（混合 DPI 下 `GetDpiForWindow`
  会与内核模板单位错位）。由 `nsis-dryrun.mjs` 驱动，也可单跑一支样本。
- `skills/peri-tray-release.md` —— 发版 playbook。

## 六、命名约定

- `check-*` = **常设闸门**（进 pre-commit / CI）；`verify-*` = 整改批次验收（一次性）。
- ⚠ 两个家族的**文件名会撞**（`tools/verify-final.mjs` 与 `tools/local/verify-*.py`），
  区别只在目录：**仓库根的是闸门链的一环，`local/` 里的是本机一次性探针**。
- `*_test` / `*_selftest` = 判据自身的承重性夹具，**不是**测试用例。
