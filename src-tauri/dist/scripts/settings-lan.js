/* settings-lan.js — 设置页·通用设置：局域网控制开关/端口/网卡/访问码/状态呈现与失败回退
 * 加载序 3/10 · 提供：initLanTab()（settings.js 的装配序列调用）/ refreshLanStatus()
 * 依赖：common.js(invoke/showToast/errDetail/onTauriEvent) /
 *       i18n.js(t/tf) / settings.js(initComboBox/copyToClipboard) */

// ── 模块状态 ──────────────────────────────────────────────

// 本机管理面的载荷字段是 snake_case（`LanStatus` / `LanControlOptions` 无 `rename_all`），
// 与远程页面的驼峰口径相反。对账用例见 `commands.rs` 的
// `settings_side_options_wire_keeps_snake_case`（本文件里的字段名由它逐字钉住）。
let lanStatus = null;
// ✓ 访问码只许活在内存：落点限定为 `lanAccessCode` 与它的文本节点。
// ✗ 不得落 localStorage / 日志 / 事件载荷 / title / data-* 属性
let lanAccessCode = "";
let lanAccessShown = false;
let lanComboBound = false;

// ── 折叠骨架 ────────────────────────────────────────────

// ✓ 展开高度取固定 "999px"、✗ 不得取 "content"。依据：卡内行随状态事件增删（`#lan-run`
//   三行与错误行进出），"content" 量的是切换瞬间的 scrollHeight，后来出现的行会被裁掉；
//   本卡行数上界固定（状态 / 错误 / 访问码 / 运行块 ≤ 6 行）⇒ 999px 恒够用。
const LAN_FOLD_HEIGHT = "999px";
// 展开态的唯一记录点：首帧收起，之后由标题点击与开关成功腿改它。
let lanExpanded = false;
let lanFold = null;

/// 判据：展开/收起只在 `lanSetExpanded` 一处落 DOM 与 `lanExpanded`——✗ 调用点不得再直接
///   切 `.card-items` 的 `show` 类或 `style.maxHeight`（两份口径会互相顶掉）。
/// 位置：骨架本体在 `settings.js::createExpandableCard`，本页各折叠卡共用同一份机制。
function lanSetExpanded(expanded) {
  if (!lanFold) return;
  lanExpanded = expanded;
  lanFold.set(expanded, LAN_FOLD_HEIGHT);
}

function lanEl(id) {
  return document.getElementById(id);
}

function lanQuery(selector) {
  return document.querySelector(selector);
}

/// 把 LAN 命令的失败体归一成一句可上屏的话。
/// 判据：`LanError.message` 已由后端按主机语言现取，取它上屏；✗ 不得把整个失败对象
///   丢给 `errDetail`——非字符串会塌成 `common.unknown`，用户看不到具体原因。
/// 位置：设置页 LAN 面的唯一取文点；远程侧同语义在 `lan-transport.js` 的 throw 腿。
function lanErrDetail(e) {
  if (e && typeof e.message === "string" && e.message.trim() !== "") return errDetail(e.message);
  return errDetail(e);
}

// ── 状态渲染（唯一入口）──────────────────────────────────

/// 判据：phase 文案只在这里取词——四个命令返回值与状态事件都汇到 `applyLanStatus`，
///   ✗ 调用点不得各写一份 phase → 文案的映射。
/// 依据：键名逐条写成字面量，`check-i18n.mjs` 判据 5 才认得出引用（拼接键对闸门隐形）。
function lanPhaseLabel(phase) {
  if (phase === "starting") return t("settings.lan.status.starting");
  if (phase === "running") return t("settings.lan.status.running");
  if (phase === "stopping") return t("settings.lan.status.stopping");
  if (phase === "failed") return t("settings.lan.status.failed");
  return t("settings.lan.status.stopped");
}

/// 判据：状态事件的 handler 收到的是 Tauri 的 `{ event, id, payload }` 包装
///   （`common.js::onTauriEvent` 把 handler 原样交给 `ev.listen`），解包只在本函数做一次。
/// 依据：命令返回值那条腿没有包装 ⇒ 无 `payload` 字段时原样回落，✗ 调用点不得各写一份取法。
function lanEventPayload(e) {
  if (e && typeof e === "object" && "payload" in e) return e.payload;
  return e;
}

/// 判据：本函数是这张卡片的**唯一**渲染入口——命令返回值与 `lan-control-status-changed`
///   的载荷都喂给它；✗ 其它代码不得再改卡片里的节点（两处渲染必然显示两种状态）。
/// 依据：跨代残留按 `generation` 判弃（代际号只在成功起线时自增，见
///   `runtime.rs::next_generation`），同代的 starting → running 推进仍要放行
///   ⇒ 比较用「小于即丢」，✗ 不得用「不等于」。
function applyLanStatus(s) {
  // ✓ 形态闸：只接受 `LanStatus`（`phase` 是后端枚举序列化出的字符串，恒在）。
  // 依据：两条腿都汇到这里，命令返回值的形态由 `commands.rs` 保证、事件载荷的形态由发送点保证，
  //   闸挡的是「以后有人拿别的载荷调它」——包装对象进 `lanStatus` 会让写入腿全线拒绝生效。
  if (!s || typeof s !== "object" || typeof s.phase !== "string") return;
  if (lanStatus && typeof s.generation === "number" && s.generation < lanStatus.generation) return;
  lanStatus = s;

  const desired = s.desired || {};
  const enabled = !!desired.enabled;
  const running = s.phase === "running";

  const toggle = lanEl("toggle-lan-control");
  if (toggle) toggle.checked = enabled;

  const status = lanEl("lan-status");
  if (status) {
    status.textContent = lanPhaseLabel(s.phase);
    status.className = "lan-status-text lan-phase-" + (s.phase || "stopped");
  }

  // 失败行只在 `failed` 且后端确实给了文案时出现：重试按钮与它同进同退。
  const message = s.phase === "failed" && s.error ? String(s.error.message || "").trim() : "";
  const errorLine = lanQuery(".lan-error-line");
  const errorText = lanEl("lan-error");
  if (errorLine) errorLine.hidden = message === "";
  if (errorText) errorText.textContent = message;

  const run = lanQuery(".lan-run");
  if (run) run.hidden = !running;
  if (!running) {
    lanAccessCode = "";
    lanAccessShown = false;
  }

  const address = typeof s.address === "string" ? s.address.trim() : "";
  const addressText = lanEl("lan-address");
  if (addressText) addressText.textContent = address === "" ? t("settings.lan.address.none") : address;
  const copyAddress = lanEl("btn-lan-copy-address");
  if (copyAddress) copyAddress.hidden = address === "";

  // 正在键入时不回写：状态事件会把用户刚敲的数字顶掉。
  const port = lanEl("lan-port");
  if (port && document.activeElement !== port && typeof desired.port === "number") {
    port.value = String(desired.port);
  }

  const clients = lanEl("lan-clients");
  if (clients) clients.textContent = tf("settings.lan.clients", { count: Number(s.client_count) || 0 });

  lanRenderAccess();
}

/// 判据：访问码的显隐只在 `lanRenderAccess` 里落 DOM——掩码先行，明文只进文本节点。
/// ✗ 属性初值不得带明文：`aria-label` / `title` / `data-*` 会随截图与辅助技术一起泄露。
function lanRenderAccess() {
  const cell = lanEl("lan-access-code");
  if (cell) {
    cell.textContent = lanAccessShown ? (lanAccessCode || LAN_NO_CODE_MARK) : LAN_CODE_MASK;
  }
  const toggle = lanEl("btn-lan-access-toggle");
  if (toggle) {
    toggle.textContent = lanAccessShown
      ? t("settings.lan.access-code.hide")
      : t("settings.lan.access-code.show");
  }
  const copy = lanEl("btn-lan-copy-code");
  if (copy) copy.disabled = lanAccessShown && lanAccessCode === "";
}

// ── 写入：开关 / 端口 / 网卡 ─────────────────────────────

/// 判据：三字段整份回发——`LanControlOptions` 带 `deny_unknown_fields` 且字段无默认值，
///   漏一个即反序列化失败；未改的字段一律取 `desired` 里的后端真值。
/// 位置：端口下界的唯一校验点在 `commands.rs::set_lan_control_options`，✗ 前端不得自成一档。
///   唯一的出网点也是本函数：写腿一律经 `lanQueueWrite`，✗ 不得绕过它直调 `invoke`（绕过即插队）。
async function lanCommit(options) {
  const next = await invoke("set_lan_control_options", { options: options });
  applyLanStatus(next);
  return next;
}

/// 判据：三笔写串在同一条链上按序出网——并发写各带各的调用时刻快照，后返回者赢，
///   用户刚改的那枚会被前一笔的旧值静默改回。
/// 依据：本腿自己改的那一枚在调用时刻捕获、其余两枚在**真正发请求的那一刻**现取——
///   链上等待期间前一笔已改掉它，出网时读到的才是新值；反之本腿的意图若出网才读，
///   等待期间用户又动过一次就会重发已被顶替的意图。禁用控件挡不住：`blur` / Enter /
///   重试按钮仍能发请求，且用户看到的是「按了没反应」。
/// 位置：链只在本函数内拼接，失败用 `then(null, …)` 吃掉以保证不断链（断链后无人再排队）。
let lanWriteChain = Promise.resolve();

function lanQueueWrite(own) {
  const captured = (lanStatus && lanStatus.desired) || {};
  const send = () => {
    const live = (lanStatus && lanStatus.desired) || captured;
    return lanCommit({
      enabled: own.enabled !== undefined ? own.enabled : live.enabled,
      port: own.port !== undefined ? own.port : live.port,
      interface_id: own.interface_id !== undefined ? own.interface_id : live.interface_id,
    });
  };
  const task = lanWriteChain.then(send);
  lanWriteChain = task.then(null, () => {});
  return task;
}

/// 判据：开关失败必须把复选框**改回去**并给出原因——`bindToggle` 是「先落盘再 onChange、
///   且 saveConfig 吞错」的口径，复用它会留下「界面已开启、服务其实没起」的不一致
///   （AGENTS「失败路径不得留下成功状态」）。
/// 依据：`LanControlOptions.interface_id` 无默认值 ⇒ 状态未到就发请求必然带上空串，
///   故状态缺失时直接回退界面、不发请求。
async function onLanToggleChange(input) {
  const wanted = !!input.checked;
  const desired = lanStatus && lanStatus.desired;
  if (!desired) { input.checked = !wanted; return; }
  input.disabled = true;
  try {
    await lanQueueWrite({ enabled: wanted });
    // ✓ 开关落定即联动展开/收起（口径同低电量卡）：失败腿不动折叠，界面与服务保持一致。
    lanSetExpanded(wanted);
  } catch (e) {
    input.checked = !wanted;
    showToast(tf("settings.lan.failed", { detail: lanErrDetail(e) }), null, true);
  } finally {
    input.disabled = false;
  }
}

/// 判据：提交后要么界面与后端一致，要么回退到后端真值——✗ 不得把非法输入留在框里。
/// 依据：`^\d{4,5}$` 只是位数粗筛（1024-65535 全落在这个位数区间），1000-1023 与
///   保留段仍会走到后端的 `bad-argument`，那一档由失败腿回退 + 上屏后端文案兜。
async function lanCommitPort(input) {
  const known = lanStatus && lanStatus.desired;
  const previous = known ? String(known.port) : "";
  const value = (input.value || "").trim();
  if (value === previous) return;
  if (!/^\d{4,5}$/.test(value)) {
    input.value = previous;
    showToast(t("settings.lan.port.hint"), null, true);
    return;
  }
  if (!known) { input.value = previous; return; }
  input.value = previous;
  try {
    await lanQueueWrite({ port: Number(value) });
  } catch (e) {
    showToast(lanErrDetail(e), null, true);
  }
}

/// 判据：网卡改动失败时必须把 rejected promise 抛回 `bindComboBox`——它的 catch 腿
///   负责把选中项回滚成改前的值（唯一实现点在 `common.js::bindComboBox`）。
async function lanCommitInterface(value) {
  const known = lanStatus && lanStatus.desired;
  if (!known) return;
  try {
    await lanQueueWrite({ interface_id: value });
  } catch (e) {
    showToast(lanErrDetail(e), null, true);
    throw e;
  }
}

// ── 读取与装配 ──────────────────────────────────────────

function refreshLanStatus() {
  return invoke("get_lan_control_status").then(applyLanStatus, (e) => {
    showToast(lanErrDetail(e), null, true);
  });
}
window.refreshLanStatus = refreshLanStatus;

/// 判据：网卡条目在 `initComboBox` **之前**填好——`bindComboBox` 在绑定时一次性快照
///   `.win-combo-item`，绑完再追加的条目永远点不动。
/// 依据：条目节点按静态标记里的首项克隆，✗ 不得在 JS 里重写一遍
///   `win-combo-item/-layout/-pill/-content` 结构（两份结构必然与样式漂移）。
/// 位置：克隆体必须摘掉 `data-i18n`——留着它会让下一次 `applyI18n()` 把网卡名翻成「自动选择」。
async function lanLoadInterfaces() {
  const combo = lanEl("combo-lan-interface");
  if (!combo || lanComboBound) return;
  const presenter = combo.querySelector(".win-combo-items-presenter");
  const template = presenter ? presenter.querySelector(".win-combo-item") : null;
  let list = [];
  try {
    list = (await invoke("get_lan_control_interfaces")) || [];
  } catch (e) {
    // 枚举失败仍要绑定：静态的「自动选择」项本身就是可用档位。
    showToast(lanErrDetail(e), null, true);
  }
  if (template && Array.isArray(list)) {
    for (const item of list) {
      if (!item || typeof item.id !== "string" || item.id === "") continue;
      const node = template.cloneNode(true);
      node.dataset.value = item.id;
      const content = node.querySelector(".win-combo-item-content");
      if (content) {
        content.removeAttribute("data-i18n");
        content.textContent = item.name + " — " + item.address;
      }
      presenter.appendChild(node);
    }
  }
  lanComboBound = true;
  initComboBox("combo-lan-interface", (lanStatus && lanStatus.desired.interface_id) || "",
    lanCommitInterface);
}

/// 判据：拉取顺序固定「先状态、后网卡」——下拉的初值取状态里的 `interface_id`，
///   反过来会在首帧选错项（`getSelectedIndex()` 匹配不到时塌回首项）。
/// ✓ 折叠接线必须在本函数内：`createExpandableCard` / `bindHeaderClick` 的宿主 `settings.js`
///   是本页最后加载的一支（本文件 3/10），模块顶层引用会 `ReferenceError`，而 check.mjs 的
///   加载序审计拦不住它（AGENTS「防护边界」）。本函数由 `settings.js` 的装配序列调用一次。
function initLanTab() {
  const card = lanEl("lan-card");
  const items = lanEl("lan-items");
  const arrow = lanEl("arrow-lan");
  if (card && items && arrow) {
    lanFold = createExpandableCard(items, arrow);
    lanFold.setInstant(lanExpanded, LAN_FOLD_HEIGHT);
    // ✓ `extraGuards` 排除开关、按钮与输入框：点在控件上只做控件自己的事，✗ 不得顺手收起卡片。
    lanFold.bindHeaderClick(card, {
      extraGuards: [".toggle", "button", "input"],
      expandHeight: LAN_FOLD_HEIGHT,
      onChanged: (v) => { lanExpanded = v; },
    });
  }

  const toggle = lanEl("toggle-lan-control");
  if (toggle) toggle.addEventListener("change", () => onLanToggleChange(toggle));

  const port = lanEl("lan-port");
  if (port) {
    port.addEventListener("blur", () => lanCommitPort(port));
    port.addEventListener("keydown", (e) => {
      if (e.key === "Enter") { e.preventDefault(); port.blur(); }
    });
  }

  const retry = lanEl("btn-lan-retry");
  if (retry) {
    retry.addEventListener("click", () => {
      const known = lanStatus && lanStatus.desired;
      if (!known) return;
      retry.disabled = true;
      lanQueueWrite({})
        .catch((e) => showToast(lanErrDetail(e), null, true))
        .finally(() => { retry.disabled = false; });
    });
  }

  const accessToggle = lanEl("btn-lan-access-toggle");
  if (accessToggle) accessToggle.addEventListener("click", lanToggleAccessCode);
  const copyCode = lanEl("btn-lan-copy-code");
  if (copyCode) copyCode.addEventListener("click", lanCopyAccessCode);
  const resetCode = lanEl("btn-lan-reset-code");
  if (resetCode) resetCode.addEventListener("click", lanResetAccessCode);
  const copyAddress = lanEl("btn-lan-copy-address");
  if (copyAddress) {
    copyAddress.addEventListener("click", () => {
      const address = lanEl("lan-address");
      const text = address ? address.textContent.trim() : "";
      if (text !== "") lanCopyText(text);
    });
  }

  // 状态事件只在本机设置页订阅：协议 §9 的转发清单不含它（判据见 runtime.rs::STATUS_EVENT）。
  onTauriEvent("lan-control-status-changed", (event) => applyLanStatus(lanEventPayload(event)));
  refreshLanStatus().then(() => {
    // ✓ 进页时服务已开启 ⇒ 明细区直接展开：可见域跟 `desired.enabled` 走，✗ 不得等用户
    //   再点一次开关才看得到地址。状态未到（首帧 lanStatus 为 null）时保持折叠。
    if (lanStatus && lanStatus.desired && lanStatus.desired.enabled) lanSetExpanded(true);
    return lanLoadInterfaces();
  });
}

/// 判据：复制走 `settings.js::copyToClipboard` 这一份出口——它的兜底腿把值写进临时
///   `<textarea>` 后立刻移除，不落 title / data-* / innerHTML；✗ 不得另写一份复制实现。
/// 位置：失败提示复用既有 `settings.update.copy-failed` 文案（同页同一动作），✗ 不新增第三枚复制键。
function lanCopyText(text) {
  copyToClipboard(text).then(
    () => showToast(t("settings.lan.copied")),
    () => showToast(t("settings.update.copy-failed"))
  );
}

/// 判据：明文只在点「显示」时才向后端取一次；取不到码（空串）按「无访问码」渲染，
///   ✗ 不得折成第三种状态、也不得为此新增错误码。
async function lanToggleAccessCode() {
  if (lanAccessShown) {
    lanAccessShown = false;
    lanRenderAccess();
    return;
  }
  if (lanAccessCode === "") {
    try {
      lanAccessCode = (await invoke("get_lan_control_access_code")) || "";
    } catch (e) {
      showToast(lanErrDetail(e), null, true);
      return;
    }
  }
  lanAccessShown = true;
  lanRenderAccess();
}

async function lanCopyAccessCode() {
  if (lanAccessCode === "") {
    try {
      lanAccessCode = (await invoke("get_lan_control_access_code")) || "";
    } catch (e) {
      showToast(lanErrDetail(e), null, true);
      return;
    }
  }
  if (lanAccessCode !== "") lanCopyText(lanAccessCode);
}

/// 判据：重置成功后必须整份状态重刷——重置在同一动作内撤销全部会话
///   （判据见 `runtime.rs::rotate_access_code`），只换界面上的码会让「已连接设备」停在旧数。
async function lanResetAccessCode() {
  try {
    const fresh = await invoke("reset_lan_control_access_code");
    lanAccessCode = typeof fresh === "string" ? fresh : "";
    lanAccessShown = lanAccessCode !== "";
    lanRenderAccess();
    showToast(t("settings.lan.access-code.reset-done"), null, false, 6000);
    await refreshLanStatus();
  } catch (e) {
    showToast(lanErrDetail(e), null, true);
  }
}
