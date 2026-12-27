/* settings-dlna.js — 设置页·远程播控：DLNA 投播接收卡的开关/端口/网卡/设备名/mpv 路径与状态呈现
 * 加载序 4/11 · 提供：dlnaInitTab()（settings.js 的装配序列调用）/ dlnaRefreshStatus()
 * 依赖：common.js(invoke/showToast/errDetail/onTauriEvent) / i18n.js(t/tf) /
 *       settings.js(createExpandableCard/initComboBox/copyToClipboard/remoteEventPayload/
 *       remotePhaseTextKey/remotePhaseClass/makeFailureToaster) + config 全局快照 */

// ── 模块状态 ──────────────────────────────────────────────

// 本机管理面载荷是 snake_case：命令返回值与 `dlna-status-changed` 的 `DlnaStatus` 无 `rename_all`
//   （键名逐字为 `desired/phase/generation/address/error/transport`，`transport` 内 `rel_time` 等）。
// 与局域网卡片不同：`DlnaStatus.desired` 是**布尔意图位**而非整包选项，端口/网卡/设备名/mpv 路径
//   这些可编辑项只从 `config` 的 `dlna_*` 取值——所以本模块另存一份 `dlnaOpts` 草稿镜像兜住
//   「发命令与 config-changed 回灌之间」的空窗，见 `dlnaQueueWrite`。
let dlnaStatus = null;
// 用户意图镜像：`set_dlna_options` 的出网值与界面回显都读它，单一来源。
// 初值在 `dlnaInitTab` 从 `config` 播种；每次成功出网按「送出值」更新，`config-changed` 再对齐后端真值。
let dlnaOpts = { enabled: false, port: 0, interface_id: "", name: "", mpv_path: "" };
// 设备名 / mpv 路径的未提交草稿标记：失焦即存，键入期间状态事件不得把框里的字顶掉（口径同 `#lan-port`）。
let dlnaNameDraft = false;
let dlnaMpvDraft = false;
let dlnaComboBound = false;
let dlnaComboHandle = null;
let dlnaInstallActive = false;
// 探测回包未定标记：与安装会话位一起构成「检测」按钮禁点态的唯一输入（DOM 写点见 `dlnaSetInstallVisible`）。
let dlnaProbeActive = false;
// failed 码的 toast 去重位（工厂与判据见 settings.js::makeFailureToaster）。
// 位置：只在 `dlnaApplyStatus` 的失败腿用到，首次用到时惰性建——✗ 不得在模块顶层建，
//   settings.js 是本页最后加载的一支（11/11），顶层求值会 `ReferenceError`。
let dlnaFailureToast = null;
// ✓ 网卡条目缓存 `[{id, ip}]`：预测地址只读它，✗ 不得回读下拉条目节点。
// 依据：`bindComboBox` 每次展开都把浮层搬进 `document.body` 且收起不还原，搬移后
//   `combo.querySelectorAll(".win-combo-item")` 恒为空——「点开过一次下拉」预测腿就永久落空。
// 位置：唯一写点是 `dlnaLoadInterfaces` 建条目那一趟。
let dlnaIfaceList = [];
// 「自动」条目文本位的节点引用：同上按 DOM 现查会随搬移落空，建条目时抓一次引用。
// ⚠ 枚举到至少一块网卡时该节点会被摘出文档（见 `dlnaLoadInterfaces` 的 template.remove 腿），
//   此后写入落在脱离的节点上，呈现与「查不到节点」等价。
let dlnaAutoIpEl = null;
// 折叠骨架复用 settings.js::createExpandableCard。
// ✓ 展开高度取固定 "999px"：本卡明细区恒为 5 行常驻（状态 / 地址+端口 / 设备名 / mpv 路径 / 防火墙），
//   行高上界取「控件换行」档 ≈ 94px ⇒ 5 × 94 = 470px 远小于 999px。
// ✗ 不得取 "content"：状态文案（mpv 状态 / 当前曲目）随宽度与状态增行，切换瞬间的
//   scrollHeight 会把后出现的内容裁掉。
// ⚠ 固定值的代价是收起动画有死时间：`max-height` 从 999px 过渡回 0，只有末段约 650px 真有可见位移。
// 位置：算法口径与 settings-lan.js::LAN_FOLD_HEIGHT 同源；本卡取值只经 `DLNA_FOLD_HEIGHT` 一处，
//   消费点是 `dlnaSetExpanded` 与 `dlnaInitTab` 的 setInstant 腿。
const DLNA_FOLD_HEIGHT = "999px";
let dlnaExpanded = false;
let dlnaFold = null;

// ── 折叠与 DOM 取值 ───────────────────────────────────────

function dlnaEl(id) {
  return document.getElementById(id);
}

/// 判据：展开/收起只在 `dlnaSetExpanded` 一处落 DOM 与 `dlnaExpanded`——✗ 调用点不得再直接切
///   `.card-items` 的 `show` 类或 `style.maxHeight`（两份口径会互相顶掉）。
function dlnaSetExpanded(expanded) {
  if (!dlnaFold) return;
  dlnaExpanded = expanded;
  dlnaFold.set(expanded, DLNA_FOLD_HEIGHT);
}

/// 把 DLNA 命令的失败体归一成一句可上屏的话（口径同 `settings-lan.js::lanErrDetail`）。
/// 判据：后端返回的失败若是 `{code,message}` 形态（`DlnaError` 序列化），取 `message` 上屏；
///   命令层抛出的纯字符串直接归一；✗ 不得把整个失败对象丢给 `errDetail`——非字符串会塌成通用文案。
function dlnaErrDetail(e) {
  if (e && typeof e === "object" && typeof e.message === "string" && e.message.trim() !== "") {
    return errDetail(e.message);
  }
  return errDetail(e);
}

// ── 状态渲染（唯一入口）──────────────────────────────────

/// 判据：本函数是这张卡片的**唯一**渲染入口——命令返回值与 `dlna-status-changed` 的载荷都喂给它；
///   ✗ 其它代码不得再改卡片里的节点（两处渲染必然显示两种状态）。
/// 依据：跨代残留按 `generation` 判弃（代际号只在成功起线时自增），同代 starting → running 仍要放行
///   ⇒ 比较用「小于即丢」，✗ 不得用「不等于」。
function dlnaApplyStatus(s) {
  // ✓ 形态闸：只接受 `DlnaStatus`（`phase` 是后端枚举序列化出的字符串，恒在）。
  if (!s || typeof s !== "object" || typeof s.phase !== "string") return;
  if (dlnaStatus && typeof s.generation === "number" && s.generation < dlnaStatus.generation) return;
  dlnaStatus = s;

  // `desired` 是布尔意图位（非整包）：开关态直接跟它走，✗ 不得再从载荷里摸 `desired.enabled`。
  const enabled = !!s.desired;
  const running = s.phase === "running";

  const toggle = dlnaEl("toggle-dlna");
  if (toggle) toggle.checked = enabled;

  const status = dlnaEl("dlna-status");
  if (status) {
    status.textContent = t(remotePhaseTextKey(s.phase, "settings.dlna.status"));
    status.className = remotePhaseClass(s.phase);
  }

  // 投播内容行只在 running 且有快照时给出曲目 / 来源，其余一律「空闲」。
  // ✓ 曲目腿必须按 `transport.state` 分「播放 / 暂停」两档：后端暂停时不清 `title`
  //   （`renderer.rs` 的 `snapshot()` 只挂状态位），只判 `snap.title` 就是在暂停中谎报「正在播放」。
  // 依据：`state` 是 UPnP `TransportState` 原词（`model.rs::TransportSnapshot`，大写、✗ 不本地化），
  //   暂停档的字面量就是 `"PAUSED_PLAYBACK"`；其余取值（含 `STOPPED`）沿用既有呈现——
  //   非暂停档的再分档未裁，✗ 不得顺手把 `STOPPED` 折进「空闲」。
  const track = dlnaEl("dlna-transport");
  if (track) {
    const snap = s.transport;
    const paused = !!snap && snap.state === "PAUSED_PLAYBACK";
    if (running && snap && snap.title) {
      track.textContent = paused
        ? tf("settings.dlna.track.paused", { title: String(snap.title) })
        : tf("settings.dlna.track.playing", { title: String(snap.title) });
    } else if (running && snap && snap.source) {
      // 来源腿不按 state 取档：「来自：IP:port」陈述的是控制点身份，与播不播无关，暂停下同样成立。
      track.textContent = tf("settings.dlna.track.source", { source: String(snap.source) });
    } else {
      track.textContent = running ? t("settings.dlna.track.idle") : "";
    }
  }

  // 判据：failed 的全部错误码只经本腿弹一次性 toast，✗ 不再落卡片错误行——节点已随本判据
  //   从 settings.html 移除；每句失败指引（指定路径 / 换端口 / 换网卡）对应的入口本就在
  //   常驻行里可改，整行提示只是把一次性的失败态钉成常驻噪声。
  // 判据：`DlnaError.message` 由后端 `i18n::t` 现取，直接上屏，✗ 前端不得按码再造第二份文案映射。
  // 位置：载荷取法与「同码只报一次」的去重位都在 settings.js::makeFailureToaster（两卡共用一份）。
  if (!dlnaFailureToast) dlnaFailureToast = makeFailureToaster();
  dlnaFailureToast(s);

  // ✓ 可编辑行（端口 / 网卡 / 设备名 / mpv 路径 / 防火墙引导）不做整块门控：可见域与 phase 无关，
  //   Failed(mpv-not-found) 与停止态都改得动配置再重试。整块 hidden 的门会把修复入口一起藏掉。
  //   仅运行有意义的呈现各在自己那条腿上切：当前曲目走上面的 `running` 分支，生效地址与复制可用性
  //   走下面的 `dlnaRenderAddress`（无地址 ⇒ 空态标签 + 复制按钮 disabled）。
  dlnaRenderAddress();
}

// ── 呈现：地址行 ──────────────────────────────────────────

/// 判据：「生效中的 `ip:port`」只经本函数从模型取，停止态为空串；界面侧的地址一律经
///   `dlnaAddressText`（生效优先、预测兜底），✗ 不得各自再摸 `dlnaStatus.address`。
/// 依据：后端地址口径为 `ip:port`（不带 scheme），停止态回 null/空串。
function dlnaLiveAddress() {
  const raw = dlnaStatus && typeof dlnaStatus.address === "string" ? dlnaStatus.address : "";
  return raw.trim();
}

/// 判据：停止态的预测 = 网卡条目缓存 `dlnaIfaceList` 按 `dlnaOpts.interface_id` 取命中项，自动档取
///   首条——首条恒等于自动档会挑的卡，同源由后端 `network.rs::display_order` 保证，
///   ✗ 前端不得再写一套过滤或排序（判据同 `settings-lan.js::lanPredictedIp`）。
/// 判据：只读缓存，✗ 不得按 `combo.querySelectorAll(".win-combo-item")` 现取条目——浮层被
///   `bindComboBox` 搬进 `document.body` 后那条腿恒空（缓存写点见 `dlnaLoadInterfaces`）。
function dlnaPredictedIp() {
  const iface = dlnaOpts.interface_id || "";
  let first = "";
  for (const it of dlnaIfaceList) {
    if (it.ip === "") continue;
    if (iface !== "") {
      if (it.id === iface) return it.ip;
      continue;
    }
    if (first === "") first = it.ip;
  }
  return first;
}

/// 判据：地址行的标签、「自动」条目文本与复制腿只有本函数一个地址源——生效地址优先，
///   未开启时退「预测 IP:dlnaOpts.port」；✗ 三处不得各自取数。
function dlnaAddressText() {
  const live = dlnaLiveAddress();
  if (live !== "") return live;
  const ip = dlnaPredictedIp();
  const port = Number(dlnaOpts.port) || 0;
  return ip === "" || !port ? "" : ip + ":" + port;
}

/// 判据：地址行只有本函数一个写手（下拉按钮的 IP 标签 + 复制按钮可用性）；
///   ✗ 静态标记里 `.win-combo-content` 不得挂 `data-i18n` —— 它是「生效 IP」的显示位。
/// ✓ 本函数是「下拉选中态」的唯一同步点，必须经句柄 `selectExternal` 落，✗ 不得在此切 `.selected` 类。
function dlnaRenderAddress() {
  const address = dlnaAddressText();
  // 取最后一个冒号前的一段当 IP：服务只绑 IPv4，`ip:port` 里只有那一个冒号是分隔符。
  const sep = address.lastIndexOf(":");
  const ip = sep > 0 ? address.slice(0, sep) : address;
  const iface = dlnaOpts.interface_id || "";
  if (dlnaComboHandle) dlnaComboHandle.selectExternal(iface);
  const combo = dlnaEl("combo-dlna-interface");
  const label = combo ? combo.querySelector(".win-combo-content") : null;
  if (label) label.textContent = ip === "" ? t("settings.dlna.address.none") : ip;
  // 位置：节点引用在 `dlnaLoadInterfaces` 抓一次，✗ 不按 combo 现查（浮层搬出后现查恒空，
  //   判据见 `dlnaPredictedIp`）。
  if (dlnaAutoIpEl && ip !== "") dlnaAutoIpEl.textContent = ip;
  // ✓ 「回到自动」用 `hidden` 而非 `disabled`：自动档下它无事可做（判据同 `lanRenderAddress`，
  //   `.setting-link` 不声明 display，UA 的 `[hidden]{display:none}` 直接生效）。
  const autoLink = dlnaEl("btn-dlna-auto");
  if (autoLink) autoLink.hidden = iface === "";
  // ✓ 「无地址可复制」用 `disabled` 表达，✗ 不用 `hidden`：按钮留在文档里才继续吃 `data-i18n`。
  const copy = dlnaEl("btn-dlna-copy-address");
  if (copy) copy.disabled = address === "";
}

// ── 写入（唯一出网口 + 串行链）────────────────────────────

/// 判据：五个字段整份回发——`DlnaOptions` 带 `deny_unknown_fields` 且无字段默认值，漏一个即反序列化失败；
///   未改的字段一律取 `dlnaOpts` 镜像现值。位置：唯一的出网点也是本函数。
/// 判据：形参名与出网键同名（`opts`）——本层是纯透传，换个名字就是下一个改的人最容易「顺手对齐」
///   成 `options` 的地方，一改就动到 invoke 载荷的键名（契约键名 `opts` 由命令侧形参冻结）。
async function dlnaCommit(opts) {
  const next = await invoke("set_dlna_options", { opts });
  return next;
}

/// 判据：多笔写串在同一条链上按序出网——并发写各带各的调用时刻快照，后返回者赢，
///   用户刚改的那枚会被前一笔的旧值静默改回。出网时从 `dlnaOpts` 现取其余字段（链上等待期间前一笔已改）。
/// 位置：链只在本函数内拼接，失败用 `then(null, …)` 吃掉以保证不断链。
let dlnaWriteChain = Promise.resolve();

function dlnaQueueWrite(own) {
  const send = () => {
    const live = dlnaOpts;
    const payload = {
      enabled: own.enabled !== undefined ? own.enabled : live.enabled,
      port: own.port !== undefined ? own.port : live.port,
      interface_id: own.interface_id !== undefined ? own.interface_id : live.interface_id,
      name: own.name !== undefined ? own.name : live.name,
      mpv_path: own.mpv_path !== undefined ? own.mpv_path : live.mpv_path,
    };
    return dlnaCommit(payload).then((next) => {
      // ✓ 成功才落镜像：后端按出网值落盘（`dlna_*` 经 `config-changed` 回灌），失败保持旧镜像，
      //   界面与后端一致——「失败路径不得留下成功状态」。
      dlnaOpts = payload;
      dlnaApplyStatus(next);
      // ✓ 落完镜像立刻回显一次：端口提交前被 `dlnaCommitPort` 强制改回过 `previous`，
      //   写成功后不补这一下，框里会一路显示旧值（设备名 / mpv 路径的后端归一差异同理）。
      // ✗ 不得把这一下交给 `config-changed` 回灌：`set_dlna_options` 是否发广播不由前端掌握。
      dlnaRenderFields();
      return next;
    });
  };
  const task = dlnaWriteChain.then(send);
  dlnaWriteChain = task.then(null, () => {});
  return task;
}

/// 判据：开关失败必须把复选框**改回去**并给出原因——镜像未改 ⇒ 界面回退到后端真值，
///   ✗ 不得留下「界面已开启、服务其实没起」的不一致。
async function dlnaOnToggleChange(input) {
  const wanted = !!input.checked;
  input.disabled = true;
  try {
    await dlnaQueueWrite({ enabled: wanted });
    dlnaSetExpanded(wanted);
  } catch (e) {
    input.checked = !wanted;
    showToast(tf("settings.dlna.failed", { detail: dlnaErrDetail(e) }), null, true);
  } finally {
    input.disabled = false;
  }
}

/// 判据：提交后要么界面与后端一致，要么回退到镜像真值——✗ 不得把非法输入留在框里。
/// 依据：`^\d{4,5}$` 只是位数粗筛（1024-65535 全落在此区间），越界段仍会走到后端 `bad-argument`，
///   那一档由失败腿回退 + 上屏后端文案兜。位置：下界校验的唯一权威在后端命令层。
/// 位置：区间真源是 `dlna/model.rs::MIN_DLNA_PORT` / `MAX_DLNA_PORT`，本句与文案键
///   `settings.dlna.port.hint` 里的「1024-65535」都只是它的复述——后端改界值必须同批改这两处，
///   ✗ 无机械腿（`check-i18n.mjs` 判据 5 只认键名、不解析值里的数字）。
async function dlnaCommitPort(input) {
  const previous = String(dlnaOpts.port);
  const value = (input.value || "").trim();
  if (value === previous) return;
  if (!/^\d{4,5}$/.test(value)) {
    input.value = previous;
    showToast(t("settings.dlna.port.hint"), null, true);
    return;
  }
  // ✓ 与局域网控制撞同一端口直接拦下：两服务是同进程两枚监听器，同端口必有一方 bind 失败；
  //   比对只看对端配置值不看启用态——同值即给未来开双方埋雷。
  if (config && Number(value) === Number(config.lan_control_port)) {
    input.value = previous;
    showToast(tf("settings.dlna.port.conflict", { port: value }), null, true);
    return;
  }
  input.value = previous;
  try {
    await dlnaQueueWrite({ port: Number(value) });
  } catch (e) {
    showToast(dlnaErrDetail(e), null, true);
  }
}

/// 判据：设备名**失焦即存**，键入期间不回写（草稿位 `dlnaNameDraft`）。后端按 trim + 控制字符剥离 +
///   ≤64 归一，✗ 前端不再另立一档；归一差异由成功后的镜像与回显兜。
/// 位置：与 `#lan-access-code` 同一条「blur 提交、Enter 复用 blur」的口径。
async function dlnaCommitName(input) {
  dlnaNameDraft = false;
  const value = (input.value || "").trim();
  if (value === dlnaOpts.name) {
    if (input.value !== value) input.value = value;
    return;
  }
  try {
    await dlnaQueueWrite({ name: value });
    showToast(t("settings.dlna.saved"));
  } catch (e) {
    if (document.activeElement !== input) input.value = dlnaOpts.name;
    showToast(dlnaErrDetail(e), null, true);
  }
}

/// 判据：mpv 路径**失焦即存**；空串 = 「交给起线时探测」（口径同 config 的 `dlna_mpv_path`），
///   非空必须是绝对路径 + `.exe`，合法性由后端判定、失败上屏文案，✗ 前端不校验存在性（避免运行期文件锁）。
async function dlnaCommitMpv(input) {
  dlnaMpvDraft = false;
  const value = (input.value || "").trim();
  if (value === dlnaOpts.mpv_path) {
    if (input.value !== value) input.value = value;
    return;
  }
  try {
    await dlnaQueueWrite({ mpv_path: value });
    showToast(t("settings.dlna.saved"));
  } catch (e) {
    if (document.activeElement !== input) input.value = dlnaOpts.mpv_path;
    showToast(dlnaErrDetail(e), null, true);
  }
}

/// 判据：网卡改动失败时必须把 rejected promise 抛回 `bindComboBox`——它的 catch 腿负责回滚选中项
///   （唯一实现点在 `common.js::bindComboBox`）。
async function dlnaCommitInterface(value) {
  try {
    await dlnaQueueWrite({ interface_id: value });
  } catch (e) {
    showToast(dlnaErrDetail(e), null, true);
    throw e;
  }
}

// ── 探测 / 复制 / 防火墙 ──────────────────────────────────

/// 判据：`ProbeResult.version` → 可上屏字符串只在本函数归一，探测 found 腿与安装 installed 腿共用，
///   ✗ 两条腿各写一份取值。
/// 依据：`runtime.rs::probe_mpv` 明写「找得到可执行就是 found，版本读不出来不翻这一位」
///   ⇒ 版本可能是空串；空串经 `t()` 的具名替换渲染成缺位，✗ 不得拿「未知」或键名冒充版本号。
function dlnaProbeVersion(probe) {
  return probe && probe.version ? String(probe.version) : "";
}

/// 判据：`ProbeResult` → 界面（状态行文案 + 路径回填 + 按钮可见域）只在本函数落，检测腿与安装成功腿
///   共用，✗ 调用点不得各写一份 `mpv.found` 取词。
/// 依据：`install_dlna_mpv` 按设计返回**最终** `ProbeResult`，直接消费它可以省掉「装完再重跑一次
///   探测」那条没有顺序保证的腿——重探取的是输入框现值，路径回灌走 `config-changed`，两者在
///   webview 侧无先后约束，落空会停在「未找到 + 按钮仍亮」且没有第二条腿会再探一次。
/// 位置：调用点 = `dlnaProbeMpv`（探测命令腿）与 `dlnaInstallMpv`（安装成功腿）。
function dlnaApplyProbeResult(probe) {
  const install = dlnaEl("btn-dlna-install");
  const found = !!(probe && probe.found);
  if (found) {
    dlnaSetMpvStatus(tf("settings.dlna.mpv.found", { version: dlnaProbeVersion(probe) }));
    // ✓ found 即把生效路径回填进输入框（唯一回填点，检测腿与安装成功腿共用）：呈现与状态行同源，
    //   用户过目后 blur/Enter 定稿为指定档；不回填则「自动探到」在界面上无处落地。
    // 依据：编辑中不覆盖与 `dlnaRenderFields` 同形——点「检测」时 blur 先提交、回填到达时框通常
    //   已不在编辑态，但异步回包窗口里用户可能重新聚焦敲草稿，这条闸挡住顶草稿。
    // 判据：回填后必须同步草稿位（赋值不触发 `input` 事件），✗ 不得留「框已改、位还认同源」
    //   的中间态——那会让下一次 `dlnaRenderFields` 拿镜像空值清掉回填。
    const input = dlnaEl("dlna-mpv-path");
    if (input && probe.path && document.activeElement !== input) {
      input.value = String(probe.path);
      dlnaMpvDraft = input.value.trim() !== (dlnaOpts.mpv_path || "");
    }
  } else {
    dlnaSetMpvStatus(t("settings.dlna.mpv.missing"), true);
  }
  // 可见域只跟探测结论走，✗ 不跟状态节点在不在走。
  dlnaSetInstallVisible(install, !found);
}

/// 判据：检测只跑 `probe_dlna_mpv`（命令内 `spawn_blocking` 起 mpv --version，
///   同步命令不得做进程创建——架构纪律 6），状态行与路径回填都只经 `dlnaApplyProbeResult` 落，
///   ✗ 调用点不得在命令返回后自己再写一遍框。
/// 判据：found / missing 两档同时决定「安装」按钮的可见域（唯一落点 `dlnaSetInstallVisible`）——
///   已装好 mpv 再留一枚安装按钮 = 诱导重复下载几十 MB。
/// 判据：本腿的禁点只翻 `dlnaProbeActive` 再交 `dlnaSetInstallVisible(null)` 落 DOM，✗ 不得在此
///   直接写 `probe.disabled`——回包窗口里安装可能已开始，无条件置 `false` 会把「安装中禁点」顶掉。
async function dlnaProbeMpv() {
  const input = dlnaEl("dlna-mpv-path");
  dlnaSetMpvStatus(t("settings.dlna.mpv.probing"));
  dlnaProbeActive = true;
  dlnaSetInstallVisible(null);
  try {
    dlnaApplyProbeResult(await invoke("probe_dlna_mpv", { path: input ? (input.value || "").trim() : "" }));
  } catch (e) {
    dlnaSetMpvStatus(dlnaErrDetail(e), true);
  } finally {
    dlnaProbeActive = false;
    dlnaSetInstallVisible(null);
  }
}

/// 判据：复制走 `settings.js::copyToClipboard` 这一份出口，✗ 不得另写一份复制实现。
/// 位置：失败提示复用既有 `settings.update.copy-failed`（同页同一动作），✗ 不新增第三枚复制键。
function dlnaCopyText(text) {
  copyToClipboard(text).then(
    () => showToast(t("settings.dlna.copied")),
    () => showToast(t("settings.update.copy-failed"))
  );
}

/// 判据：防火墙链接打开的是主机自己的设置页（`ms-settings:network-firewall`），
///   走 `open_url` 白名单里的 `ms-settings:` 协议（口径同 `popup-audio.js` 的 sound 设置回退）。
function dlnaOpenFirewall() {
  // ✓ 走专用命令（firewall.cpl）：ms-settings 没有公开的防火墙页，无效 URI 只会落设置主页。
  invoke("open_firewall_settings").catch(() => {});
}

// ── 安装 mpv ──────────────────────────────────────────────

/// 判据：「安装」按钮的显隐与「检测」按钮的可点态只经本函数一并落——两枚按钮是同一趟安装的两个入口，
///   只闸其一，用户就能在安装进行中点「检测」把状态行顶成互斥结论（先落「正在检测 mpv 路径…」、
///   回包落 found/missing，再被随后的进度事件改回「正在安装…」），且 `!found` 的瞬时读数会把
///   「安装」按钮重新显形，与安装自己的 `disabled` 叠成「看得见、点不动」。
/// 判据：显隐只切 `hidden` 属性，✗ 不得再补 `style.display`——那是在 JS 侧抄第二份呈现口径；
///   禁点只读两个会话位，✗ 调用点不得各写一份禁点判据。
/// 依据：`el` 传空 = 只同步禁点态、不动可见域（探测腿首尾用这一档）；`[hidden]` 的兜底规则按 id
///   登记在 settings.css 的兜底清单段（层叠起源与「为什么按 id 不按类」的判据全文只在该段头注释），
///   禁点呈现吃 base.css `.dialog-btn:disabled` 的通用口径，✗ 不为本按钮另写样式。
/// 位置：唯一写手 = 本函数（`#btn-dlna-install.hidden` 与 `#btn-dlna-probe.disabled`）；会话位在
///   `dlnaInstallMpv` 翻转、探测位在 `dlnaProbeMpv` 翻转；✗ 不得回读 `el.style.display` 反推显隐。
function dlnaSetInstallVisible(el, visible) {
  if (el) el.hidden = !visible;
  const probe = dlnaEl("btn-dlna-probe");
  if (probe) probe.disabled = dlnaInstallActive || dlnaProbeActive;
}

/// 判据：mpv 状态节点的文案与标红只经本函数落——初始 hint、probing、found / missing、
///   安装进度与失败腿全走它，✗ 调用点不得再写一遍 `textContent` 或单独切颜色类。
/// 依据：文案与红态同笔赋值（分开写必漂成「红字写着已安装」）；节点常驻、无退场态，
///   空文案只出现在装配前，装配起即由 hint 占位。
/// 位置：静态标记不挂 `data-i18n` 的判据见 `settings.html` 该节点注释；红态类 `mpv-bad`
///   在 `settings.css` 的局域网卡段。
function dlnaSetMpvStatus(text, bad) {
  const node = dlnaEl("dlna-mpv-status");
  if (!node) return;
  node.textContent = text;
  node.classList.toggle("mpv-bad", !!bad);
}

/// 判据：安装进度的 phase → 文案只在本函数取词，✗ handler 与命令腿不得各写一份映射。
/// 依据：安装腿的三档（downloading/extracting/verifying）与状态行的相位五档是两套枚举，
///   ✗ 不得折成 `remotePhaseTextKey` 那一份（口径不同，合并会让状态行冒出「下载中」档）。
/// 依据：载荷 `{ phase, pct }` 里 `pct` 只在 `downloading` 档给出（后端上界 99，其余档为 null）；
///   未知 phase 整条丢弃——把它刷成「下载中 0%」是假进度。
/// 判据：会话已结束（`dlnaInstallActive` 为假）的事件整条丢弃——一次安装的终态由命令返回那趟落，
///   此后到达的 phase 事件 ✗ 不得改写状态行，也不得盖掉失败腿留在状态行上的后端文案。
/// 依据：事件出自后端下载/校验线程、命令返回值走 invoke 的 promise，两条通道到 webview 无先后约束；
///   守卫口径同本页状态腿 `dlnaApplyStatus` 的 `generation`「小于即丢」，本腿比的是会话在不在。
/// 位置：会话位只在 `dlnaInstallMpv` 起停翻转。
function dlnaApplyInstallProgress(p) {
  if (!dlnaInstallActive) return;
  if (!p || typeof p !== "object") return;
  const phase = p.phase;
  if (phase === "downloading") {
    const raw = Number(p.pct);
    const pct = Number.isFinite(raw) ? Math.min(Math.max(Math.trunc(raw), 0), 100) : 0;
    dlnaSetMpvStatus(tf("settings.dlna.mpv.install.downloading", { pct: pct }), true);
  } else if (phase === "extracting") {
    dlnaSetMpvStatus(t("settings.dlna.mpv.install.extracting"), true);
  } else if (phase === "verifying") {
    dlnaSetMpvStatus(t("settings.dlna.mpv.install.verifying"), true);
  }
}

/// 判据：安装腿只跑 `install_dlna_mpv`（无实参），中间态由 `dlna-mpv-install` 事件驱动，
///   命令返回即终态。
/// 判据：成功腿直接消费返回的 `ProbeResult` 落状态行（渲染口径见 `dlnaApplyProbeResult`），
///   ✗ 不得改成重跑 `dlnaProbeMpv()`。
/// 判据：安装的终态不以 `config-changed` 的路径回灌为准，✗ 不得拿它当「装好了」的信号——
///   竞态判据见 `dlnaApplyProbeResult` 依据段。
/// 判据：失败把后端文案留在状态行上（红态）、按钮恢复可点（重试 = 再来一趟，后端的续传临时件接力），
///   「检测」的解禁同批经 `dlnaSetInstallVisible` 落——本腿自己早退时没有探测回包会再刷一次可见域。
/// 判据：成功档的两句呈现都带版本号（toast 与状态行的 found 档同源取 `dlnaProbeVersion`），
///   ✗ 不得只让状态行带、toast 停在无版本句——刚装完那一屏是用户对「装的是哪个 mpv」的唯一读数。
/// 依据：起态先落 0% 而非等第一个事件——下载首包前有数秒静默，空白状态行会被读成「点了没反应」。
async function dlnaInstallMpv() {
  const button = dlnaEl("btn-dlna-install");
  if (button) button.disabled = true;
  dlnaInstallActive = true;
  dlnaSetInstallVisible(button, true);
  dlnaSetMpvStatus(tf("settings.dlna.mpv.install.downloading", { pct: 0 }), true);
  let probe = null;
  let failure = null;
  try {
    probe = await invoke("install_dlna_mpv");
  } catch (e) {
    failure = e;
  } finally {
    if (button) button.disabled = false;
  }
  // ✓ 落下会话位与写终态文案之间不得插进 await：留出空档，迟到事件就能在终态之后再改写这一行。
  dlnaInstallActive = false;
  if (failure) {
    dlnaSetMpvStatus(dlnaErrDetail(failure), true);
    dlnaSetInstallVisible(button, true);
    return;
  }
  showToast(tf("settings.dlna.mpv.install.installed", { version: dlnaProbeVersion(probe) }));
  dlnaApplyProbeResult(probe);
}

// ── 装配 ──────────────────────────────────────────────────

/// 判据：网卡条目在 `initComboBox` **之前**填好——`bindComboBox` 绑定时一次性快照条目，绑完追加的点不动。
/// 依据：DLNA 无专用枚举命令，网卡候选直接复用局域网的 `get_lan_control_interfaces`——
///   两者是同一台机器的同一批物理网卡、id 口径同源（`interface_id` 即该 id），✗ 不得为投播另造枚举。
/// 位置：条目结构复用静态标记里的首项克隆（判据同 `settings-lan.js::lanLoadInterfaces`）；
///   本函数同时是 `dlnaIfaceList` 与 `dlnaAutoIpEl` 的唯一写点——条目集合只在这一次枚举，
///   ✓ 必须与 DOM 同笔落缓存（后续条目随浮层搬移而脱离 combo，现查拿不到）。
async function dlnaLoadInterfaces() {
  const combo = dlnaEl("combo-dlna-interface");
  if (!combo || dlnaComboBound) return;
  const presenter = combo.querySelector(".win-combo-items-presenter");
  const template = presenter ? presenter.querySelector(".win-combo-item") : null;
  if (template) dlnaAutoIpEl = template.querySelector(".win-combo-item-content");
  let appended = 0;
  let list = [];
  try {
    list = (await invoke("get_lan_control_interfaces")) || [];
  } catch (e) {
    // 枚举失败仍要绑定：首项「自动」档本身就是可用档位。
    showToast(dlnaErrDetail(e), null, true);
  }
  if (template && Array.isArray(list)) {
    for (const item of list) {
      if (!item || typeof item.id !== "string" || item.id === "") continue;
      const node = template.cloneNode(true);
      node.dataset.value = item.id;
      const tag = node.querySelector(".lan-auto-tag");
      if (tag) tag.remove();
      const content = node.querySelector(".win-combo-item-content");
      if (content) content.textContent = item.address;
      presenter.appendChild(node);
      dlnaIfaceList.push({ id: item.id, ip: typeof item.address === "string" ? item.address.trim() : "" });
      appended += 1;
    }
  }
  // ✓ 列出了至少一块网卡 ⇒ 摘出「自动」模板：回档入口改到描述行的「回到自动」链接（判据同局域网卡）。
  if (template && appended > 0) template.remove();
  dlnaComboBound = true;
  dlnaComboHandle = initComboBox("combo-dlna-interface", dlnaOpts.interface_id || "", dlnaCommitInterface);
  // ✓ 绑定完补一次地址渲染：条目文本位是空的（IP 由状态给），不补这一下按钮标签在首帧前是一片空白。
  dlnaRenderAddress();
}

/// 判据：`config` 的 `dlna_*` 是端口/网卡/设备名/mpv 路径的落盘真值（服务由 `desired` 布尔位驱动）；
///   进页先把镜像播种成 config 现值，输入框回显也取它，✗ 不得从 `DlnaStatus` 摸这些字段（它没有）。
function dlnaSeedFromConfig() {
  if (!config) return;
  dlnaOpts = {
    enabled: !!config.dlna_enabled,
    port: Number(config.dlna_port) || 0,
    interface_id: config.dlna_interface || "",
    name: config.dlna_name || "",
    mpv_path: config.dlna_mpv_path || "",
  };
}

/// 判据：进页时把镜像里的静态字段回显进输入框（编辑中的框不覆盖，草稿位挡住回写）。
function dlnaRenderFields() {
  const port = dlnaEl("dlna-port");
  if (port && document.activeElement !== port) port.value = String(dlnaOpts.port || "");
  const name = dlnaEl("dlna-name");
  if (name && document.activeElement !== name && !dlnaNameDraft) name.value = dlnaOpts.name || "";
  const mpv = dlnaEl("dlna-mpv-path");
  if (mpv && document.activeElement !== mpv && !dlnaMpvDraft) mpv.value = dlnaOpts.mpv_path || "";
}

/// 判据：拉取顺序固定「先播种、再状态、后网卡」——下拉初值与端口回显都取镜像，
///   反过来会在首帧选错项 / 显示空端口。折叠接线必须在本函数内（宿主 settings.js 最后加载）。
function dlnaInitTab() {
  dlnaSeedFromConfig();
  // ✓ 状态节点装配起就落 hint 初值：静态标记是中文兜底，英文界面靠这一笔；
  //   后续所有改写都经 `dlnaSetMpvStatus` 单口。
  dlnaSetMpvStatus(t("settings.dlna.mpv.hint"));

  const card = dlnaEl("dlna-card");
  const items = dlnaEl("dlna-items");
  const arrow = dlnaEl("arrow-dlna");
  if (card && items && arrow) {
    dlnaFold = createExpandableCard(items, arrow);
    dlnaFold.setInstant(dlnaExpanded, DLNA_FOLD_HEIGHT);
    // ✓ `extraGuards` 排除开关、按钮与输入框：点在控件上只做控件自己的事，✗ 不得顺手收起卡片。
    dlnaFold.bindHeaderClick(card, {
      extraGuards: [".toggle", "button", "input", "a"],
      expandHeight: DLNA_FOLD_HEIGHT,
      onChanged: (v) => { dlnaExpanded = v; },
    });
  }

  const toggle = dlnaEl("toggle-dlna");
  if (toggle) toggle.addEventListener("change", () => dlnaOnToggleChange(toggle));

  const port = dlnaEl("dlna-port");
  if (port) {
    port.addEventListener("blur", () => dlnaCommitPort(port));
    port.addEventListener("keydown", (e) => {
      if (e.key === "Enter") { e.preventDefault(); port.blur(); }
    });
  }

  const name = dlnaEl("dlna-name");
  if (name) {
    name.addEventListener("input", () => {
      dlnaNameDraft = ((name.value || "")).trim() !== dlnaOpts.name;
    });
    name.addEventListener("blur", () => dlnaCommitName(name));
    name.addEventListener("keydown", (e) => {
      if (e.key === "Enter") { e.preventDefault(); name.blur(); }
    });
  }

  const mpv = dlnaEl("dlna-mpv-path");
  if (mpv) {
    mpv.addEventListener("input", () => {
      dlnaMpvDraft = ((mpv.value || "")).trim() !== dlnaOpts.mpv_path;
    });
    mpv.addEventListener("blur", () => dlnaCommitMpv(mpv));
    mpv.addEventListener("keydown", (e) => {
      if (e.key === "Enter") { e.preventDefault(); mpv.blur(); }
    });
  }

  const probe = dlnaEl("btn-dlna-probe");
  if (probe) probe.addEventListener("click", dlnaProbeMpv);

  const install = dlnaEl("btn-dlna-install");
  if (install) install.addEventListener("click", dlnaInstallMpv);

  const copyAddress = dlnaEl("btn-dlna-copy-address");
  if (copyAddress) {
    copyAddress.addEventListener("click", () => {
      // ✓ 复制与地址行同源（生效优先、预测兜底），✗ 不读界面拼串。
      const address = dlnaAddressText();
      if (address !== "") dlnaCopyText(address);
    });
  }

  const autoLink = dlnaEl("btn-dlna-auto");
  if (autoLink) {
    // ✓ 挡默认动作：`href="#"` 只给共享 `.setting-link` 一个可点载体，本页无路由。
    // 位置：这一句 `.catch(() => {})` 的「为什么安全」判据全文在 settings-lan.js::initLanTab 的
    //   autoLink 腿（同一条回档链、同一份理由），✗ 此处不抄第二份。
    autoLink.addEventListener("click", (e) => {
      e.preventDefault();
      dlnaCommitInterface("").catch(() => {});
    });
  }

  const firewall = dlnaEl("btn-dlna-firewall");
  if (firewall) firewall.addEventListener("click", dlnaOpenFirewall);

  // 状态事件只在本机设置页订阅：协议清单不含它（口径同局域网卡「状态事件仅本机」）。
  onTauriEvent("dlna-status-changed", (event) => dlnaApplyStatus(remoteEventPayload(event)));

  // 安装进度事件与上一条同域（仅本机设置页），载荷 `{ phase, pct }` 共用 `remoteEventPayload` 那条解包腿。
  onTauriEvent("dlna-mpv-install", (event) => dlnaApplyInstallProgress(remoteEventPayload(event)));

  // 外部改配置（弹窗侧 / 另一窗口）回灌后对齐镜像与回显——DLNA 的可编辑项不在 `DlnaStatus` 里，
  //   只在 `config`，故必须跟 `config-changed` 重播种（判据见 `dlnaSeedFromConfig`）。
  onTauriEvent("config-changed", () => {
    dlnaSeedFromConfig();
    dlnaRenderFields();
    dlnaRenderAddress();
  });

  dlnaRefreshStatus().then(() => {
    // ✓ 进页时服务已开启 ⇒ 明细区直接展开；状态未到时保持折叠。
    if (dlnaStatus && dlnaStatus.desired) dlnaSetExpanded(true);
    dlnaRenderFields();
    // ✓ 进页自动跑一次探测（✗ 不等用户点「检测」）：状态行是会话内真值，软件重启后卡片
    //   还停在初始 hint，会把「已装好且在播」读成「未检测到、投播不能用」。探测吃的
    //   hint = 路径框的镜像回显值，与服务起线同一枚 ⇒ 呈现与实况同源；探测腿是
    //   `spawn_blocking`（本机扫描 156ms 上界，判据见 runtime.rs::auto_roots），不挡装配。
    dlnaProbeMpv();
    return dlnaLoadInterfaces();
  });
}

/// 判据：`config` 是端口/名称等字段的真值，`get_dlna_status` 只给相位/地址/错误/transport；
///   两条腿合起来才是这张卡的完整视图，命令返回值喂 `dlnaApplyStatus`（与事件同一条渲染入口）。
function dlnaRefreshStatus() {
  return invoke("get_dlna_status").then(dlnaApplyStatus, (e) => {
    showToast(dlnaErrDetail(e), null, true);
  });
}
window.dlnaRefreshStatus = dlnaRefreshStatus;
