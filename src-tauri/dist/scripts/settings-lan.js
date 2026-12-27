/* settings-lan.js — 设置页·通用设置：局域网控制开关/端口/网卡/访问码/状态呈现与失败回退
 * 加载序 3/11 · 提供：initLanTab()（settings.js 的装配序列调用）/ refreshLanStatus()
 * 依赖：common.js(invoke/showToast/errDetail/onTauriEvent) /
 *       i18n.js(t/tf) / settings.js(initComboBox/copyToClipboard/remoteEventPayload/
 *       remotePhaseTextKey/remotePhaseClass/makeFailureToaster) */

// ── 模块状态 ──────────────────────────────────────────────

// 本机管理面的载荷字段是 snake_case（`LanStatus` / `LanControlOptions` 无 `rename_all`），
// 与远程页面的驼峰口径相反。对账用例见 `commands.rs` 的
// `settings_side_options_wire_keeps_snake_case`（本文件里的字段名由它逐字钉住）。
let lanStatus = null;
/// 判据：访问码的落点只有两处——本变量与 `#lan-access-code` 这一个输入框（`.value` / `.type`）。
/// ✗ 不得落 localStorage / 日志 / 事件载荷 / `title` / `data-*` / `aria-*`；远端页面与
///   `config-changed` 快照永远拿不到它。
/// 依据：`commands.rs` 每次保存配置都 `emit("config-changed", 整份 Config)`，口令进配置即进载荷；
///   落盘只有一条腿 = 后端 `data/lan_code.txt`，且只在用户改过框内值并让它失焦时写（记住码是需求本体）。
/// 位置：输入框在 `settings.html` 的 `#lan-access-row`，框内值只经 `lanWriteCodeField` 写、
///   呈现只经 `lanRenderAccess` 落，写命令只有 `lanCommitAccessCode` 一条腿。
let lanAccessCode = "";
let lanAccessShown = false;
// 未提交草稿标记：框内 trim 值与内存里的码不一致时为真。式子只有 `lanCodeSameAsModel` 一处，
//   赋值点是 `lanOnCodeInput`（置位）、`lanWriteCodeField` 与 `lanRenderAccess`（归假），
//   ✗ 调用点不得再各自判「框脏不脏」。
let lanCodeDraft = false;
// 提交在途标记：判据与唯一改点在 `lanCommitAccessCode`；本行不再有按钮可转灰（失焦即保存），
//   ✗ 不得再引第二处「按钮忙」状态位。
let lanCodeBusy = false;
// 在途那一次提交的 promise：赋值点只有 `initLanTab` 的 blur 腿。读取端（眼睛 / 复制 / 随机）
//   一律先 `await lanSettleCode()` 再碰模型——✗ 不得拿点下按钮那一刻的内存值当生效码。
let lanCodeFlight = null;
let lanComboBound = false;
// 网卡下拉的句柄（`bindComboBox` 返回的 `{getValue, selectExternal, destroy}`）：
//   ✗ 本模块只许经它同步选中态，不得自己切 `.selected`（判据见 common.js 的 selectExternal）。
let lanComboHandle = null;
// failed 码的 toast 去重位（工厂与判据见 settings.js::makeFailureToaster）。
// 位置：只在 `applyLanStatus` 的失败腿用到，首次用到时惰性建——✗ 不得在模块顶层建，
//   settings.js 是本页最后加载的一支（11/11），顶层求值会 `ReferenceError`。
let lanFailureToast = null;
// ✓ 网卡条目缓存 `[{id, ip}]`：预测地址只读它，✗ 不得回读下拉条目节点。
// 依据：`bindComboBox` 每次展开都把浮层搬进 `document.body` 且收起不还原，搬移后
//   `combo.querySelectorAll(".win-combo-item")` 恒为空——「点开过一次下拉」预测腿就永久落空。
// 位置：唯一写点是 `lanLoadInterfaces` 建条目那一趟。
let lanIfaceList = [];
// 「自动」条目文本位的节点引用：同上按 DOM 现查会随搬移落空，建条目时抓一次引用。
// ⚠ 枚举到至少一块网卡时该节点会被摘出文档（见 `lanLoadInterfaces` 的 template.remove 腿），
//   此后写入落在脱离的节点上，呈现与「查不到节点」等价。
let lanAutoIpEl = null;

// ── 折叠骨架 ────────────────────────────────────────────

// ✓ 展开高度取固定 "999px"、✗ 不得取 "content"。依据：本卡明细区 3 行常驻（状态 / 访问地址 /
//   访问密码），但行高仍随状态文案与控件换行浮动，"content" 量的是切换瞬间的 scrollHeight，
//   后换出来的行会被裁掉。999px 恒不裁的算法：行高上界取「控件换行」档 ≈ 94px
//   （`.card-item` 上下 padding 20 + `.card-item-controls` 放开 wrap 后两行 32px 控件加
//   10px 间距 = 74，字段名 + 描述行的左列 17 + 2 + 17 = 36 不及它），3 × 94 = 282px
//   ⇒ 远小于 999px。控件高 32px 见 base.css:650，描述行行高见 settings.css 的 `.lan-row-left .lan-note`。
//   ⚠ 固定值的代价是收起动画有死时间：`max-height` 从 999px 过渡回 0，只有末段约 280px 真有
//   可见位移（过渡见 base.css:404）。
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

/// 把 LAN 命令的失败体归一成一句可上屏的话。
/// 判据：`LanError.message` 已由后端按主机语言现取，取它上屏；✗ 不得把整个失败对象
///   丢给 `errDetail`——非字符串会塌成 `common.unknown`，用户看不到具体原因。
/// 位置：设置页 LAN 面的唯一取文点；远程侧同语义在 `lan-transport.js` 的 throw 腿。
function lanErrDetail(e) {
  if (e && typeof e.message === "string" && e.message.trim() !== "") return errDetail(e.message);
  return errDetail(e);
}

// ── 状态渲染（唯一入口）──────────────────────────────────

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

  const toggle = lanEl("toggle-lan-control");
  if (toggle) toggle.checked = enabled;

  const status = lanEl("lan-status");
  if (status) {
    status.textContent = t(remotePhaseTextKey(s.phase, "settings.lan.status"));
    status.className = remotePhaseClass(s.phase);
  }

  // 判据：failed 的全部错误码只经本腿弹一次性 toast，✗ 不再落卡片错误行——节点与「重试」按钮
  //   已随本判据从 settings.html 移除，恢复路径是改配置后重新开关（口径同 settings-dlna.js::dlnaApplyStatus）。
  // 判据：文案直接用后端 `LanError.message`（已 `i18n::t` 现取），✗ 前端不得按码再造第二份映射。
  // 位置：载荷取法与「同码只报一次」的去重位都在 settings.js::makeFailureToaster（两卡共用一份）。
  if (!lanFailureToast) lanFailureToast = makeFailureToaster();
  lanFailureToast(s);

  // ✓ 内存里的码 = 运行时的生效码，或停止时已记住的码；两者都无 ⇒ 空串。
  // ✗ 不得在每次状态事件里无脑清空它——那会把用户刚输进框的、和服务关掉后仍然记住的码一起
  //   抹掉，「记住」就只剩命令层那一半；取数只有 `lanFetchAccessCode` 一条腿（未起服时后端
  //   同样回记住的码）。
  // 依据：`#lan-access-row` 常驻、可见域与 phase 无关（地址行同批常驻，判据见 settings.html），
  //   停止态也要能把码改回去。

  // 正在键入时不回写：状态事件会把用户刚敲的数字顶掉。
  const port = lanEl("lan-port");
  if (port && document.activeElement !== port && typeof desired.port === "number") {
    port.value = String(desired.port);
  }

  const clients = lanEl("lan-clients");
  if (clients) clients.textContent = tf("settings.lan.clients", { count: Number(s.client_count) || 0 });

  // ✓ 本函数尾部两条呈现腿各写自己那一行、且在本函数内各只出现一次：`applyLanStatus` 是这张卡
  //   的唯一渲染入口（判据见函数头），✗ 不得在上面的分支里再补一次 `lanRenderAddress`——
  //   同一份输入连算两遍结果相同，多一处调用点只是多一个「改一半」的地方。
  lanRenderAccess();
  lanRenderAddress();
}

// ── 呈现：访问地址行 ────────────────────────────────────

/// 判据：「生效中的 `ip:port`」只经本函数从模型取，未开启时为空串；界面侧的地址一律经
///   `lanAddressText`（生效优先、预测兜底），✗ 不得各自再摸 `lanStatus.address`。
/// 依据：`runtime.rs` 断言地址口径是 `ip:port`（不带 scheme）；停止态后端回空串。
function lanLiveAddress() {
  const raw = lanStatus && typeof lanStatus.address === "string" ? lanStatus.address : "";
  return raw.trim();
}

/// 判据：停止态的预测 = 网卡条目缓存 `lanIfaceList` 按 `desired.interface_id` 取命中项，自动档取首条——
///   首条恒等于自动档会挑的那张卡，同源由后端 `network.rs::display_order` 保证，
///   ✗ 前端不得再写一套过滤或排序。
/// 判据：只读缓存，✗ 不得按 `combo.querySelectorAll(".win-combo-item")` 现取条目——浮层被
///   `bindComboBox` 搬进 `document.body` 后那条腿恒空（缓存写点见 `lanLoadInterfaces`）。
/// 依据：「自动」模板只在枚举失败档留存，建缓存时它就不在列表里；指定档的卡不在列表里
///   （卡已拔掉）没有可信预测源，返回空串落「暂无」。
/// 位置：唯一消费点 = `lanAddressText`。
function lanPredictedIp() {
  const iface = (lanStatus && lanStatus.desired && lanStatus.desired.interface_id) || "";
  let first = "";
  for (const it of lanIfaceList) {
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
///   未开启时退「预测 IP:desired.port」；✗ 三处不得各自摸 `lanStatus.address`。
/// 依据：服务未开启时后端 address 恒空，而地址本就是「网卡 IP + 配置端口」，停止态给出
///   即将生效的地址才有预用价值（用户点名与投播卡一致的常驻口径）。
function lanAddressText() {
  const live = lanLiveAddress();
  if (live !== "") return live;
  const ip = lanPredictedIp();
  const port = lanStatus && lanStatus.desired ? Number(lanStatus.desired.port) : 0;
  return ip === "" || !port ? "" : ip + ":" + port;
}

/// 判据：地址行只有本函数一个写手（下拉按钮的 IP 标签 + 「自动」条目的文本 + 复制按钮可用性）；
///   ✗ 静态标记里 `.win-combo-content` 不得挂 `data-i18n` —— 它是「生效 IP」的显示位，
///   挂上键就会被下一次 `applyI18n()` 翻回模式名而谎报地址。
/// ✓ 「自动」条目的文本必须与按钮标签同源（同一个 IP）：`bindComboBox` 在绑定、开合与回滚三处
///   都会按「选中条目的文本」回写按钮，两处同源那次回写就只是抄同一个值；✗ 条目留「自动选择」
///   时，一开下拉按钮就从 IP 翻回模式名，两个写手互相顶。模式身份交给条目上的 `.lan-auto-tag`。
/// 位置：网卡条目（克隆体）的文本只在 `lanLoadInterfaces` 建条目时落，本函数不碰它们；
///   语言切换由 `settings.js` 的 `locale-changed` 整页重载兜，JS 写的文本不会停在旧语言。
/// ✓ 本函数是「下拉选中态」的唯一同步点，必须经句柄的 `selectExternal` 落，✗ 不得在此切
///   `.selected` 类：网卡有两条改腿——条目点选（`bindComboBox` 内部已同步）与描述行的
///   「回到自动」链接（不经过条目点击），只有从模型反向刷才能让两条腿收敛到同一份高亮。
/// 依据：句柄闭包里的 `currentValue` 只在条目点击时改；「回到自动」把 `interface_id` 写回空串后
///   若不补这一下，下一次开合浮层 `selectItem(currentValue)` 会把上一块网卡的 IP 抄回按钮标签。
/// 位置：`selectExternal` 的唯一实现点见 `common.js::bindComboBox`，它必须在写标签之前调用——
///   命中条目时它会顺手抄一次文本，本函数是最后一个写手。
function lanRenderAddress() {
  const address = lanAddressText();
  // 取最后一个冒号前的一段当 IP：`ip:port` 里只有那一个冒号是分隔符，且服务只绑 IPv4
  //   （`network.rs` 只放行 `Ipv4Addr`），不存在 IPv6 里成串的冒号。
  const sep = address.lastIndexOf(":");
  const ip = sep > 0 ? address.slice(0, sep) : address;
  const iface = (lanStatus && lanStatus.desired && lanStatus.desired.interface_id) || "";
  if (lanComboHandle) lanComboHandle.selectExternal(iface);
  const combo = lanEl("combo-lan-interface");
  const label = combo ? combo.querySelector(".win-combo-content") : null;
  if (label) label.textContent = ip === "" ? t("settings.lan.address.none") : ip;
  // 位置：节点引用在 `lanLoadInterfaces` 抓一次，✗ 不按 combo 现查（浮层搬出后现查恒空，
  //   判据见 `lanPredictedIp`）。
  if (lanAutoIpEl && ip !== "") lanAutoIpEl.textContent = ip;
  // ✓ 「回到自动」链接用 `hidden` 而不是 `disabled`：自动档下它没有任何可做的事，摆在那里只是
  //   多一个读不懂的 affordance；`disabled` 的灰态反而邀请点击。本卡没有别的入口能回自动档
  //   （下拉里已无「自动」条目），所以它是唯一的回档门。
  // 依据：`.setting-link` 不声明 `display` ⇒ UA 的 `[hidden] { display: none }` 直接生效，
  //   ✗ 不得给它补 `display` 声明，那会让 `hidden` 静默失效（见 `settings.css` 的 `[hidden]` 清单）。
  const autoLink = lanEl("btn-lan-auto");
  if (autoLink) autoLink.hidden = iface === "";
  // ✓ 「无地址可复制」用 `disabled` 表达，✗ 不用 `hidden`：按钮留在文档里才继续吃 `data-i18n`，
  //   摘掉再装回来会让它的译文停在语言切换前那一刻（隐藏态还要另补一条 `[hidden]` 兜底规则）。
  const copy = lanEl("btn-lan-copy-address");
  if (copy) copy.disabled = address === "";
}

// ── 呈现与写入：访问码 ──────────────────────────────────
// 判据：内存里那枚码只有三条写腿（取码 / 提交成功 / 随机成功），读取端一律读 `lanAccessCode`
//   这个模块状态，✗ 不得从输入框反推「有没有码」——框里可能装着未定稿的草稿。

/// 判据：写 `#lan-access-code` 的框内值只有本函数一条腿——模型一改（取到码 / 提交成功归一 /
///   非法与失败的回滚 / 重置出新码）就必须落框；✗ 调用点不得各自再写一份 `input.value =`。
/// 依据：提交是异步腿，成功 / 归一 / 回滚落到写框时用户可能已点回框里续敲，渲染腿按「编辑中不回写」
///   会跳过，回滚与归一得由写腿自己兜。
/// ✓ 本函数落框即结束草稿态（`lanCodeDraft` 归假）：框里此刻与模型同源，✗ 不得留一个
///   「模型已改、框还自认是草稿」的中间态——那会让下一次渲染永远跳过回写。
/// 位置：「框内与内存同值」这条式子只有 `lanCodeSameAsModel` 一处，草稿位与提交前的同值早退都取它。
function lanWriteCodeField(value) {
  const input = lanEl("lan-access-code");
  if (input) input.value = value;
  lanCodeDraft = false;
}

/// 判据：「框内值与内存里的码同值」这条式子只有本函数一处——草稿位与提交前的同值早退都取它；
///   ✗ 不得再抄第二份 trim 比较（两份必然随改动作漂移）。
/// 依据：比较用 trim 后的值，与 `lanCommitAccessCode` 真正送审的值同档——「有没有未提交改动」
///   必须用提交端的口径，否则「框里只有空格」会被算成草稿而挡住回写。
function lanCodeSameAsModel(input) {
  return ((input && input.value) || "").trim() === lanAccessCode;
}

/// 判据：访问码进 DOM 只有 `lanRenderAccess` 一处——框内值、`.type` 与眼睛按钮的 `aria-pressed`
///   都在那里落；✗ 调用点不得再各自改这些节点。
/// ✗ 眼睛两枚图标不得用 `hidden` 属性切：Chromium 的 UA `[hidden] { display: none }` 不吃 SVG
///   元素（实测 `<svg hidden>` 仍是 `display: inline`），两枚会同时显示——显隐只由
///   `aria-pressed` 驱动，样式见 `settings.css` 的 `.lan-eye-btn[aria-pressed=…]` 那两条。
/// ✗ 属性初值不得带明文：`aria-label` / `title` / `data-*` 会随截图与辅助技术一起泄露。
function lanRenderAccess() {
  const input = lanEl("lan-access-code");
  // ✓ 编辑保护两条腿缺一不可：焦点还在框里、或框里装着未提交草稿时绝不回写。
  //   依据：点「复制 / 随机」会把焦点从框里移走（那也正是失焦提交的那一下），只判
  //   `activeElement` 时这一腿正好在焦点已离开之后回写，用户刚敲的字符被模型顶掉；草稿位堵住它。
  // ✓ 跳过回写时若框内其实已与内存同值，草稿位必须归假：否则它会悬真到下一次写腿为止，
  //   把「有未保存改动」这件事一直谎报给后面的渲染（真实入口：用户先手输了已记住的那枚码，
  //   再点眼睛让取码腿把内存填成同一个值）。
  // ✓ 框里无草稿时始终是「当前生效 / 记住的码」，显隐只切 `.type`——✗ 不得在隐藏态清空框：
  //   空框与「用户想清除记忆」同形，会让下一次失焦白撤一次全部会话。
  if (input && document.activeElement !== input && !lanCodeDraft) lanWriteCodeField(lanAccessCode);
  else if (input && lanCodeSameAsModel(input)) lanCodeDraft = false;
  if (input) input.type = lanAccessShown ? "text" : "password";
  const eye = lanEl("btn-lan-eye");
  if (eye) {
    // ✓ 图标态、`aria-pressed` 与 `.type` 同读一个 `lanAccessShown`：✗ 不得只换图标——
    //   辅助技术读到的展开态会和屏幕上的反着。图标本身靠本属性选样式（判据见函数头注释）。
    eye.setAttribute("aria-pressed", lanAccessShown ? "true" : "false");
  }
  // ✓ 码行的复制按钮不再有不可点态：✗ 不得回来用灰态表达「当前没有密码可复制」。
  // 依据：码的读数是惰性的（判据见 `lanFetchAccessCode` 头），而软件重启与切换语言都走整页重载，
  //   重载后必然停在「还没取过码」——任何以读数为准的可用性在这两个入口都会显出错误的样子。
  // 位置：「此刻没有密码可复制」改由点击腿的一句话承载，见 `lanCopyAccessCode`。
  // ✗ 地址行那一档灰不得跟着撤：`lanStatus` 随状态事件常驻、没有惰性读数，那一档灰与屏幕上
  //   可见的「未开启」同源，不会在这两类入口上说谎。
}

/// 判据：框内值一变就走本函数重算草稿位（式子取 `lanCodeSameAsModel`）并重刷 DOM；
///   ✗ 绑定处不得再另写一份比较、也不得只调 `lanRenderAccess` 而不置位（那样草稿永远不成立）。
/// 位置：绑定在 `initLanTab` 里输入框的 `input` 事件。
function lanOnCodeInput() {
  const input = lanEl("lan-access-code");
  if (!input) return;
  lanCodeDraft = !lanCodeSameAsModel(input);
  lanRenderAccess();
}

/// 判据：失焦即保存 ⇒ 「眼睛 / 复制 / 随机」按下时可能正有一条换码命令在途，读取端一律先过
///   本函数再碰模型；✗ 不得拿点下按钮那一刻的内存值当生效码——那条命令一落，它就作废了，
///   复制到手的是一枚已经登不上去的码。
/// 依据：`lanCodeFlight` 只有一个赋值点（`initLanTab` 的 blur 腿），已落定的 promise 再 await
///   只是一次微任务，✗ 不需要「谁来清空它」。
/// 位置：`lanCodeFlight` 的读取端只有本函数，✗ 各条腿不得自己 await 那个变量（两处判空必漂移）。
async function lanSettleCode() {
  if (lanCodeFlight) await lanCodeFlight;
}

/// 判据：拉码只在「内存为空」时发一次，取到就填进内存并重刷 DOM。
/// ✓ 返回值是「本次读数可信」：本来就有码 / 取码成功 ⇒ 真，命令失败 ⇒ 假——调用点据此决定要不要
///   把「没有密码」讲给用户；✗ 不得在读数失败时再补一句「没有密码」，那是两种不同的错。
/// 依据：`get_lan_control_access_code` 无生效码时才回落读 `data/lan_code.txt`，未起服也回记住的码
///   ⇒ 内存为空只说明「还没取过」，不能当成「没有码」；后端回空串才是真的没有码（空串同时就是
///   「不需要访问码」这一档，档位没有第二个读数，判据见 `code_store.rs` 文件头）。
/// 位置：眼睛 / 复制两条腿共用的唯一取码点（提交腿带送审值、「随机」腿带命令返回值，两腿都不必
///   再读盘），✗ 各写一份 invoke 会重复读盘。
async function lanFetchAccessCode() {
  if (lanAccessCode !== "") return true;
  let read;
  try {
    read = await invoke("get_lan_control_access_code");
  } catch (e) {
    showToast(lanErrDetail(e), null, true);
    return false;
  }
  lanAccessCode = typeof read === "string" ? read : "";
  // 落框由 `lanRenderAccess` 那一条写腿做（取码只在点眼睛 / 复制时发生，那两腿都不在输入态）。
  lanRenderAccess();
  return true;
}

/// 判据：本地粗筛与后端 `code_store::is_valid_code` 同档（非空时长度 6..=16 且只含
///   `[A-Za-z0-9_-]`），✗ 不得各写一套宽严；不合格只上屏文案、**不发命令**。
/// ✓ 失败路径不得留下成功状态（AGENTS 纪律 4）：本地挡下与命令失败都把框内值改回
///   `lanAccessCode`（写值走 `lanWriteCodeField`、重刷口径同 `lanCommitPort`），
///   ✗ 不得把失败后的输入留在框里冒充已生效。
/// ✓ 清空 = 空串入参，是「改成不需要访问码」的唯一出口；✗ 不得为清空另加二次确认——失焦即保存
///   的口径下，一次确认等于把整行改动吞回去。
///   ⚠ 两档口径下「留空」与「文件里没有码」同形，✗ 不得在前端另开一条删档的腿。
/// ✓ 在途不得重入：闸落在本函数头上（`lanCodeBusy`），✗ 不得只靠「框与内存同值」挡——
///   命令在途时内存还是旧码，同值早退对它一律不成立：重新点框再失焦（或连按两次 Enter）会在
///   上一条返回前再发一枚换码命令，每枚都撤一次全部会话。
/// 位置：本函数是**框内值**唯一的写腿，入口只有 `initLanTab` 的 blur 一条（Enter 先 blur ⇒ 复用同
///   一条腿，口径同 `#lan-port`），状态字段仍由 `lanQueueWrite` 那一条链负责，两腿不共用命令。
async function lanCommitAccessCode(input) {
  // ✓ 同值直接不发命令：每次换码都撤销全部会话（判据见 `runtime.rs::Supervisor::set_access_code`），
  //   重发同一枚码等于白撤一次登录；式子取 `lanCodeSameAsModel`。空框且内存也为空 = 确实没有码可清，
  //   同属「同值」这一档。
  if (lanCodeBusy || lanCodeSameAsModel(input)) return;
  const value = (input.value || "").trim();
  if (value !== "" && !/^[A-Za-z0-9_-]{6,16}$/.test(value)) {
    lanWriteCodeField(lanAccessCode);
    // ✓ 回滚后必须整份重刷：写框之外还要重算 `.type` / 眼睛态 / 复制可用性，✗ 不得只改框
    //   就返回——那会让界面停在「非法值还在、态位却是上一次的」这种与状态不一致的样子。
    lanRenderAccess();
    showToast(t("settings.lan.access-code.invalid"), null, true);
    return;
  }
  lanCodeBusy = true;
  // ✓ 送审值先回写框：后端按 trim 后的值落盘，把归一结果立刻上屏免得「框里带空格、存进去没有」
  //   两副样子；写腿顺带结束草稿态——此刻框里的就是正在送审的值。
  lanWriteCodeField(value);
  lanRenderAccess();
  try {
    const applied = await invoke("set_lan_control_access_code", { code: value });
    lanAccessCode = typeof applied === "string" ? applied : value;
    // ✗ 成功腿不得顺手把 `lanAccessShown` 翻成真：失焦即保存 ⇒ 提交常常只是「点了一下别处」，
    //   替用户把码摊成明文会跟着截图与旁人一起可见。要看码只有眼睛那一条腿。
    //   本判据只管「失焦即保存」这一条腿。
    // ✓ 唯一例外是重置腿 `lanResetAccessCode`：随机换码交回用户手上的东西就是那 16 字符明文，
    //   那一腿把它摊开是动作的目的而非疏漏。
    // ✗ 不得拿上一条去把重置腿也折成密文态。
    // ✓ 异步返回后的每一次写框都要先核草稿（成功腿 / 清除腿 / 失败回滚三条同一条式子）：
    //   命令在途时用户可能已经点回框里续敲，无脑写框就是「点相邻按钮吞掉刚敲的字符」的失焦版。
    if (!lanCodeDraft) lanWriteCodeField(lanAccessCode);
    showToast(value === "" ? t("settings.lan.access-code.opened")
      : t("settings.lan.access-code.saved"), null, false, 6000);
    // ⚠ 清空腿不补取码：无码档没有「本次运行的生效码」这件事，后端两档读值都是空串；
    //   把码再取一次只会留下「说好的不需要码，框里却冒出一枚码」的矛盾界面。
    await refreshLanStatus();
  } catch (e) {
    // ✓ 失败回滚同样让位在途新草稿（判据同清除腿）：用户在命令返回前又敲了新值，
    //   回滚会把那次编辑一起吃掉，而失败的只是上一条命令。
    if (!lanCodeDraft) lanWriteCodeField(lanAccessCode);
    lanRenderAccess();
    showToast(lanErrDetail(e), null, true);
  } finally {
    lanCodeBusy = false;
    lanRenderAccess();
  }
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
  // ✓ 与 DLNA 投播撞同一端口直接拦下（两服务同进程两枚监听器，同端口必有一方 bind 失败）；
  //   只看对端配置值不看启用态——同值即给未来开双方埋雷。
  if (config && Number(value) === Number(config.dlna_port)) {
    input.value = previous;
    showToast(tf("settings.lan.port.conflict", { port: value }), null, true);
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
/// ✓ 条目文本只取 `item.address`，✗ 不带网卡名：本行是「访问地址」，名称 + 破折号会把 IP 顶进
///   省略号（行宽按 15 字符 IPv4 定，见 `settings.css` 的 `.lan-addr-combo`）。
/// 位置：克隆体必须摘掉角标 `.lan-auto-tag`——它是「自动」档的身份牌，跟着克隆进每一块网卡就把
///   条目说成了模式；条目文本位无 `data-i18n`（模板里就不挂），故 `applyI18n()` 不会碰它们。
///   按钮标签不归本函数写，见 `lanRenderAddress`。条目集合只在绑定这一次枚举，
///   ✗ 不得在这里重绑（`bindComboBox` 的监听挂在按钮与条目节点上，重绑一次就多一套处理器）。
/// 位置：本函数同时是 `lanIfaceList` 与 `lanAutoIpEl` 的唯一写点——✓ 必须与 DOM 同笔落缓存
///   （条目随后随浮层搬移脱离 combo，现查拿不到）。
async function lanLoadInterfaces() {
  const combo = lanEl("combo-lan-interface");
  if (!combo || lanComboBound) return;
  const presenter = combo.querySelector(".win-combo-items-presenter");
  const template = presenter ? presenter.querySelector(".win-combo-item") : null;
  if (template) lanAutoIpEl = template.querySelector(".win-combo-item-content");
  let appended = 0;
  let list = [];
  try {
    list = (await invoke("get_lan_control_interfaces")) || [];
  } catch (e) {
    // 枚举失败仍要绑定：首项「自动」档本身就是可用档位。
    showToast(lanErrDetail(e), null, true);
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
      lanIfaceList.push({ id: item.id, ip: typeof item.address === "string" ? item.address.trim() : "" });
      appended += 1;
    }
  }
  // ✓ 列出了至少一块网卡 ⇒ 把「自动」模板摘出文档，下拉只剩 IP：自动档与它挑中的那块网卡
  //   显示同一个 IP，留着就是两行重复，而用户要的是「只显示 IP」。回档入口改在描述行的
  //   「回到自动」链接（见 `lanRenderAddress`），✗ 不得改成 `hidden` 留着——
  //   `bindComboBox` 按位置算浮层高度与滚动量，藏着的一条仍占 36px。
  // 依据：一条网卡都没有时（枚举失败）模板是唯一可用档位，摘掉下拉就空了；摘除必须发生在
  //   `initComboBox` 之前，绑定时一次性快照 `.win-combo-item`（判据见本函数头）。
  if (template && appended > 0) template.remove();
  lanComboBound = true;
  lanComboHandle = initComboBox("combo-lan-interface",
    (lanStatus && lanStatus.desired.interface_id) || "", lanCommitInterface);
  // ✓ 绑定完必须补一次地址渲染：`bindComboBox` 收尾会把「选中条目的文本」抄进按钮标签，而条目
  //   文本位是空的（IP 由状态给，静态标记里没有）——不补这一下，按钮在第一次状态事件前是一片空白。
  lanRenderAddress();
}

/// 判据：拉取顺序固定「先状态、后网卡」——下拉的初值取状态里的 `interface_id`，
///   反过来会在首帧选错项（`getSelectedIndex()` 匹配不到时塌回首项）。
/// ✓ 折叠接线必须在本函数内：`createExpandableCard` / `bindHeaderClick` 的宿主 `settings.js`
///   是本页最后加载的一支（本文件 3/11），模块顶层引用会 `ReferenceError`，而 check.mjs 的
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

  const eye = lanEl("btn-lan-eye");
  if (eye) {
    // ✓ 眼睛的 `mousedown` 必须挡默认动作：它一抢走焦点就触发失焦提交，把「看一眼」变成「定稿」
    //   （顺带撤掉全部会话）。挡下之后焦点留在框里，这一腿只切 `.type`。
    eye.addEventListener("mousedown", (e) => e.preventDefault());
    eye.addEventListener("click", lanToggleAccessCode);
  }
  const copyCode = lanEl("btn-lan-copy-code");
  if (copyCode) copyCode.addEventListener("click", lanCopyAccessCode);
  const resetCode = lanEl("btn-lan-reset-code");
  if (resetCode) resetCode.addEventListener("click", lanResetAccessCode);
  const accessInput = lanEl("lan-access-code");
  if (accessInput) {
    // ✓ 提交只有「失焦」一条腿：Enter 先 `blur()` 复用同一条腿（口径同本页端口框 `#lan-port`），
    //   ✗ 不得再留一条 Enter 直提的腿——两条提交腿必然改一半。
    //   依据：误触定稿的代价由两条式子兜住——与内存同值不发命令（`lanCodeSameAsModel`）、
    //   非法值本地挡下并回滚框；眼睛不抢焦点，所以「点相邻处」只剩真正离开输入框这一种。
    accessInput.addEventListener("blur", () => {
      lanCodeFlight = lanCommitAccessCode(accessInput);
    });
    accessInput.addEventListener("keydown", (e) => {
      if (e.key === "Enter") { e.preventDefault(); accessInput.blur(); }
    });
    // 框里的值一变：重算草稿标记并重刷呈现（口径同 `lanRenderAccess`）。
    accessInput.addEventListener("input", lanOnCodeInput);
  }
  const copyAddress = lanEl("btn-lan-copy-address");
  if (copyAddress) {
    copyAddress.addEventListener("click", () => {
      // ✓ 复制读模型（`ip:port` 整串，口径同地址行见 `lanAddressText`），✗ 不读界面：
      //   行里现在只有 IP 段与端口段两个节点，拼 DOM 等于把地址的口径交给排印。
      const address = lanAddressText();
      if (address !== "") lanCopyText(address);
    });
  }
  const autoLink = lanEl("btn-lan-auto");
  if (autoLink) {
    // ✓ 挡默认动作：`href="#"` 只是给共享的 `.setting-link` 一个可点的语义载体，
    //   ✗ 不许真去改 URL 哈希——本页无路由，脏哈希会跟着前进/后退一起抖。
    // 依据：`lanCommitInterface` 失败时上屏文案后重抛，那一下是给 `bindComboBox` 的回滚腿用的；
    //   本腿没有选中项要回滚（高亮由 `lanRenderAddress` 从模型刷），✗ 但必须 catch，
    //   否则留一个未捕获的 promise rejection。
    autoLink.addEventListener("click", (e) => {
      e.preventDefault();
      lanCommitInterface("").catch(() => {});
    });
  }

  // 状态事件只在本机设置页订阅：协议 §9 的转发清单不含它（判据见 runtime.rs::STATUS_EVENT）。
  onTauriEvent("lan-control-status-changed", (event) => applyLanStatus(remoteEventPayload(event)));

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

/// 判据：点眼睛只切 `.type`、不发请求；切到「显示」才确保取过一次码（唯一取码腿
///   `lanFetchAccessCode`）。取不到码（空串）就留空框，✗ 不得折成第三种状态、也不得为此新增错误码。
/// ✓ 先 `lanSettleCode()`：焦点留在框里时这条腿不会撞上在途提交，但从 Enter / 别处失焦进来的
///   那一下可能正有命令在飞，拿旧内存值判断「要不要取码」会白取一次。
async function lanToggleAccessCode() {
  await lanSettleCode();
  if (!lanAccessShown) await lanFetchAccessCode();
  lanAccessShown = !lanAccessShown;
  lanRenderAccess();
}

/// 判据：复制读的永远是内存里的生效码，✗ 不读框（框是编辑器，可能装着没定稿的草稿）。
/// ✓ 无码档那一下必须说话：本按钮不再有不可点态（判据见 `lanRenderAccess` 尾），既不写剪贴板
///   又不给原因，用户只能把它读成「按钮坏了」——那正是不可点态想避免的误解，换个形式又回来了。
/// 位置：读数不可信（取码失败）时只留 `lanFetchAccessCode` 里那条错误提示，✗ 不得叠第二句。
async function lanCopyAccessCode() {
  await lanSettleCode();
  const known = await lanFetchAccessCode();
  if (lanAccessCode !== "") lanCopyText(lanAccessCode);
  else if (known) showToast(t("settings.lan.access-code.none"), null, false, 6000);
}

/// 判据：随机成功后必须整份状态重刷——它在同一动作内撤销全部会话
///   （判据见 `runtime.rs` 的 `Supervisor::set_access_code`），只换界面上的码会让「已连接设备」停在旧数。
/// 依据：命令层先判运行态、再落盘、最后交内存（顺序判据在 `commands.rs::reset_lan_control_access_code`
///   头上），未起服时回 `busy` 且盘上一位不写；失败腿只上屏文案、不动内存里的码。
/// ✓ 这一腿发出去的码是**记住**的（写进 `data/lan_code.txt`），重启后还是它——两档口径下没有
///   「每次启动换一枚」的第三种档位，✗ 不得把成功腿折成「框里显示新码但档位没变」。
async function lanResetAccessCode() {
  await lanSettleCode();
  try {
    const fresh = await invoke("reset_lan_control_access_code");
    lanAccessCode = typeof fresh === "string" ? fresh : "";
    lanAccessShown = lanAccessCode !== "";
    // ✓ 本腿是模型侧改码，框内任何未提交编辑一律覆盖（与 F2 不是一条式子）：新码已由后端落盘，
    //   留在框里的旧草稿再失焦一次就会把刚生成的码盖掉，而用户以为用的是随机码。
    lanWriteCodeField(lanAccessCode);
    showToast(t("settings.lan.access-code.reset-done"), null, false, 6000);
    await refreshLanStatus();
  } catch (e) {
    showToast(lanErrDetail(e), null, true);
  }
}
