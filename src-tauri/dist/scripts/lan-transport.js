/* lan-transport.js — popup 页的局域网传输层：引导认证、命令通道、事件流与断线自愈
 * 加载序 2/8（i18n.js 之后、common.js 之前——common 的传输分流要在这里取四个入口）
 * 提供：window.isLanRuntime() / lanReady() / lanInvoke() / lanOn() / lanLogout() /
 *       lanSetStateListener() / lanReconnect() / lanHasCapability()
 * 依赖：i18n.js 的 t() / applyI18n() / i18nUsePack()；重拉腿调 popup-audio.js 与
 *       popup-devices.js 的取数函数（只在定时器回调里调，脚本先后不影响取用）*/
(() => {
  // ── 端点与档位 ──────────────────────────────────────────
  const BOOTSTRAP_URL = "/api/v1/bootstrap";
  const SESSION_URL = "/api/v1/session";
  const COMMAND_URL = "/api/v1/command";
  const EVENTS_URL = "/api/v1/events";
  const LOGIN_URL = "/login.html";
  // ✓ 判据：协议版本不符就停在错误态，
  // ✗ 不得「尽量兼容」地继续发命令。
  // 依据：口径唯一在 `model::REMOTE_PROTOCOL_VERSION`（现值 1）；封套四键与命令体键名都随它变，
  //   版本不符还继续跑 = 按错的键读结果，用户看到的成功是假的。
  const EXPECTED_PROTOCOL = 1;
  // ✓ 判据：写请求的四枚同源指纹里前端只出得了三枚——Content-Type、请求标记头、CSRF 头；
  //   Origin 与 Sec-Fetch-Site 由浏览器带，✗ 不得手写 Origin（fetch 里它是 forbidden header）。
  // 依据：判定在 `server.rs` 的 `write_ok`；`DELETE /api/v1/session` 豁免 Content-Type（无体请求）。
  // 位置：头名的小写规范分别取自 `auth::CSRF_HEADER` 与 `server::REQUEST_HEADER`，本处只声明用名。
  const CSRF_HEADER = "x-peritray-csrf";
  const REQUEST_HEADER = "x-peritray-request";
  const REQUEST_HEADER_VALUE = "1";
  // ⚠ 服务端从不写 SSE 的 `event:` 字段（`events.rs` 的控制帧与数据帧都只 `.data(...)`）
  //   ⇒ 浏览器把每一帧派发成默认 `message`，「按名单逐个 addEventListener」是一条都不触发的死代码。
  //   分发只看帧内的 `name` 键，四键形状口径在 `events.rs` 的 `EventEnvelope`。
  const HELLO_EVENT = "hello";
  const RESYNC_EVENT = "resync";
  // ✓ 判据：缺口与 resync 只准经一次合帧的重拉补，窗口 ≥300ms。
  // 依据：一次 config-changed 会连着触发设备与音量两条取数腿，不合帧就是点一下卡刷好几遍。
  const RESYNC_MS = 300;
  // ✓ 判据：重连退避从 1s 起翻倍、封顶 15s，连上任一腿成功即归零。
  // 依据：主机重启期每次重试都要吃一次 TCP + 认证，无上限的快速重试是在给重启中的进程加压。
  const BACKOFF_BASE_MS = 1000;
  const BACKOFF_CAP_MS = 15000;

  // ── 连接态 ──────────────────────────────────────────────
  let csrfToken = "";
  let capabilities = null;
  let source = null;
  let generation = -1;
  let lastSeq = -1;
  let reqSeq = 0;
  let resyncTimer = null;
  let retryTimer = null;
  let backoffMs = BACKOFF_BASE_MS;
  let attempt = null;
  let everReady = false;
  // ✓ 判据：停摆位只由「会话掉回登录页」与「协议换代不符」置起，置起后
  // ✗ 不得再自动发起引导
  //   （前者页面已换、后者重试一百次也不会变兼容），放开它的唯一入口是「重连」按钮。
  let stopped = false;
  let state = "connecting";
  const handlers = new Map();
  const stateListeners = [];

  function setState(next) {
    if (state === next) return;
    state = next;
    // ✓ 判据：逐支监听各包一层 try——一支回调抛错不得让后面的回调收不到本次状态。
    for (const fn of stateListeners) {
      try {
        fn(state);
      } catch (e) {
        console.error("[lan] state listener threw:", e);
      }
    }
  }

  // ✓ 判据：回到登录页只准 `location.replace`，
  // ✗ 不得用 assign 或新建历史项——
  //   否则返回键会退回这张已经没有会话的页面，再触发一次跳转，来回弹。
  function gotoLogin() {
    stopped = true;
    stopStream();
    location.replace(LOGIN_URL);
  }

  // ── 运行时判据 ──────────────────────────────────────────
  // ✓ 判据：运行时只认 `<body data-runtime="lan">`，
  // ✗ 不得用「有没有 `__TAURI__`」推断。
  // 依据：标记由 `assets.rs` 的 `render_popup_html` 在**服务端响应**上注入，磁盘副本无标记
  //   （`page_paths_are_registered` 逐字对账）；普通浏览器直开 popup 同样没有 Tauri，
  //   但那时不该去联网猜一台主机——那会对着任意来源发命令。
  // 位置：判据只在这里实现一次，common.js 的三个入口与 popup-lan.js 都问本函数。
  window.isLanRuntime = function () {
    return !!document.body && document.body.dataset.runtime === "lan";
  };

  // ✓ 判据：引导载荷的形状摘要只出「类型 + 成员存在性」，
  // ✗ 不得带任何成员值——载荷含
  //   `csrf_token`（`server.rs` 的 `bootstrap_payload`），整包进 devtools 控制台等于把凭据落盘。
  // 依据：命令失败腿与坏帧腿是同族「整份载荷」日志，口径一并收敛——
  //   命令体是 `server.rs` 里 `CommandResponse::failed` 的三键（`request_id` /
  //   `ok` / `error`），帧原文是 `EventEnvelope` 的字节，两处今天恰好不含凭据，
  //   ✗ 不得拿「当前字段白名单里没有」当口径——白名单是会长大的。
  // 位置：引导失败的日志口径只在本函数，✗ 调用点不得再打印 `info` 本身；
  //   命令失败腿与坏帧腿的摘要口径见 `payloadDigest`。
  function bootstrapShape(info) {
    const usable = !!info && typeof info === "object";
    const o = usable ? info : {};
    return {
      shape: Array.isArray(info) ? "array" : typeof info,
      authenticated: typeof o.authenticated,
      protocolVersion: typeof o.protocol_version,
      csrfToken: typeof o.csrf_token === "string",
      locale: typeof o.locale === "string",
      strings: usable && typeof o.strings === "object",
    };
  }

  // ✓ 判据：命令失败与坏帧的日志只出「键名 + 字符数」，✗ 不得把整份载荷或帧原文交给控制台。
  // 依据：两处的体都是后端按字段白名单投影过一次的结果（`CommandResponse::failed` 三键 /
  //   `EventEnvelope.payload`），白名单加字段不会通知这里，只有摘要形态不受加字段影响。
  // 位置：摘要口径只在本函数，✗ 两个调用点不得各自再拼一份键名。
  function payloadDigest(value) {
    if (typeof value === "string") return "string len:" + value.length;
    if (!value || typeof value !== "object") return typeof value;
    const keys = Array.isArray(value) ? "array" : Object.keys(value).sort().join("+");
    return keys + " len:" + JSON.stringify(value).length;
  }

  // ── 引导 ────────────────────────────────────────────────
  async function boot() {
    let info = null;
    try {
      const resp = await fetch(BOOTSTRAP_URL, { credentials: "same-origin" });
      info = await resp.json();
    } catch (e) {
      console.error("[lan] bootstrap request failed:", e);
      throw t("popup.lan.offline");
    }
    if (!info || typeof info.authenticated !== "boolean") {
      console.error("[lan] bootstrap payload unusable:", bootstrapShape(info));
      throw t("popup.lan.offline");
    }
    // ✓ 判据：整包只经 `i18nUsePack` 落地（`<html lang>` 随它一起搬）。
    // ✗ 不得在本文件直写 I18N 的字段——绕过它的形状自校验就是「半套落地」的唯一入口。
    // 依据：引导载荷的 `strings` 与 `get_locale_pack` 同源，两条腿落的是同一份包，`applyI18n` 幂等。
    //   先于协议与认证两条失败腿落地是安全的：`i18nUsePack` 自校验形状、不合形状返回 false 且
    //   一个字段都不改（见 i18n.js 的 `window.i18nUsePack`），旧页面拿到新协议的包最坏是回落
    //   键原文、不会半套落地——换来的是这两条腿的状态条有译文。
    // 位置：四步次序口径 形状 → 整包 → 协议 → 认证，✗ 不得挪回协议校验之后。
    window.i18nUsePack({ locale: info.locale, strings: info.strings });
    applyI18n();
    if (info.protocol_version !== EXPECTED_PROTOCOL) {
      console.error("[lan] protocol mismatch, page expects:", EXPECTED_PROTOCOL, "host:", info.protocol_version);
      // ✓ 判据：换代不符直接置停摆位——旧页面对新协议重试一百次也不会变兼容，
      //   ✗ 不得留自动重连（每轮都在给刚升级完的主机加压，而界面只能停在「版本不匹配」）。
      stopped = true;
      setState("mismatch");
      throw t("popup.lan.mismatch");
    }
    if (!info.authenticated) {
      // 会话没了 ⇒ 控制面一页都不该继续演，直接回登录页；抛错让排队中的调用一起落地失败。
      gotoLogin();
      throw t("popup.lan.offline");
    }
    // ⚠ `authenticated` 与 `csrf_token` 同时出现是后端契约（`bootstrap_payload` 按同一枚
    //   `Option` 填两项），缺席即未认证 ⇒ 这里只兜形状，不另立「已认证却无 CSRF」的第三态。
    csrfToken = typeof info.csrf_token === "string" ? info.csrf_token : "";
    capabilities = Array.isArray(info.capabilities) ? new Set(info.capabilities) : null;
    openStream();
  }

  function ensureAttempt() {
    if (attempt) return attempt;
    if (stopped || retryTimer !== null) {
      return Promise.reject(t(state === "mismatch" ? "popup.lan.mismatch" : "popup.lan.offline"));
    }
    attempt = connect();
    return attempt;
  }

  async function connect() {
    try {
      await boot();
    } catch (e) {
      attempt = null;
      // 换代不符已置停摆位 ⇒ scheduleRetry 自己会挡掉，这里不需要额外分支。
      scheduleRetry();
      throw e;
    }
  }

  function scheduleRetry() {
    if (stopped || retryTimer !== null) return;
    setState("offline");
    const wait = backoffMs;
    backoffMs = Math.min(backoffMs * 2, BACKOFF_CAP_MS);
    retryTimer = setTimeout(() => {
      retryTimer = null;
      // ✓ 判据：重连前必须放开尝试位——boot 成功过的那条 Promise 已经落地，不清就是
      //   「立刻 resolve、一个网络动作都不做」，事件流再也不会被重开。
      attempt = null;
      // ✓ 判据：这一支的拒绝必须就地吞掉——失败已经过 scheduleRetry 落到状态条与退避节奏，
      //   Promise 的拒绝在这里没有消费者；与 lanReconnect 的发起腿同形。
      ensureAttempt().catch(() => {});
    }, wait);
  }

  // ── 命令通道 ────────────────────────────────────────────
  // ✓ 判据：页面级 offline 只由事件腿驱动——命令腿这一笔失败、而事件源 `readyState === OPEN`
  //   （流还活着）时，只 reject 当次调用、保留 ready，✗ 不得 setState("offline") 连坐整页只读。
  //   流不在（未开 / CONNECTING / CLOSED）才按既有口径进退避。
  // 依据：命令 fetch 抛错可能只是一次往返抖动，此时 `onFrame` 还在分发业务帧，连坐就把
  //   「报离线 + 只读 + 数据仍在刷新」叠成三态。而流掉线那一档根本挡不住命令腿——
  //   `scheduleRetry` 不碰 `attempt`（置空点只有引导失败的 catch、重连定时器回调与
  //   `lanReconnect`），`ensureAttempt` 首行照返回上一拍已 resolve 的 Promise，真 HTTP 仍发；
  //   就地拒绝只发生在「引导本身失败」那一档，那时页面确实在退避。
  // 位置：命令腿的连坐判定只在本函数，✗ 两个调用点不再各判一遍 `readyState`。
  // ⚠ 挂账：单次抖动让整页闪一次只读态的观感仍需真机判，本判据只消掉「写腿被整页拒」这一档。
  function commandLegFault() {
    if (source && source.readyState === EventSource.OPEN) return t("popup.lan.command-failed");
    scheduleRetry();
    return t("popup.lan.offline");
  }

  async function postCommand(command, args) {
    reqSeq += 1;
    // ✓ 判据：`request_id` 用自增短串，形状受 `server.rs` 的 `request_id_ok` 判
    //   （非空、≤64、ASCII 字母数字 + `_` + `-`）；它只用于请求/应答配对，无副作用。
    const body = JSON.stringify({ request_id: "r" + reqSeq, command: command, args: args || {} });
    let resp = null;
    try {
      resp = await fetch(COMMAND_URL, {
        method: "POST",
        credentials: "same-origin",
        headers: {
          "Content-Type": "application/json",
          [REQUEST_HEADER]: REQUEST_HEADER_VALUE,
          [CSRF_HEADER]: csrfToken,
        },
        body: body,
      });
    } catch (e) {
      console.error("[lan] command transport failed:", command, e);
      throw commandLegFault();
    }
    // ✓ 判据：非 2xx 不会让 `fetch` 抛（只有网络层抛）⇒ 必须先读体再判 `ok`，体优先于状态码。
    // 依据：命令端点的业务失败带 `{request_id, ok:false, error}` 契约体（`command_error`），
    //   而门里的拒绝是空体（`deny`）——只有读不到体时才按状态码分流。
    //   `data` / `error` 互斥且**缺席不是 null** ⇒ 成功取 `data`（✗ 不是事件帧的 `payload`），
    //   `data: null` 是「执行了但没返回值」的合法形态，✗ 不得因取到 null 就判失败。
    let json = null;
    try {
      json = await resp.json();
    } catch (e) {
      json = null;
    }
    if (json && json.ok === true) return json.data;
    if (json && json.ok === false && json.error && typeof json.error.message === "string") {
      // 后端 `LanError::message` 已按主机语言本地化（`model.rs` 由错误码走 `crate::i18n::t`）
      // ⇒ 这里 reject **裸串**：`errDetail` 的直传通道判的是 `typeof e === "string"`，
      //   包一层 Error 会让界面只剩「未知」，与 webview 侧 `invoke` 对 `Err(String)` 的形态也不一致。
      throw json.error.message;
    }
    console.error("[lan] command rejected:", command, resp.status, payloadDigest(json));
    if (resp.status === 401) {
      // 会话掉了：先跳登录页，再让这条调用失败——顺序反了用户会先看到一句错误再被换页。
      gotoLogin();
      throw t("popup.lan.offline");
    }
    throw commandLegFault();
  }

  // ✓ 判据：`lanInvoke` 一律排在 `ensureAttempt()` 之后——就绪前的调用挂在同一条引导 Promise 上，
  //   ✗ 不得因传输未就绪就丢调用（popup.js 的 `if (getInvoke())` 首屏腿靠这一点在 LAN 下照常水合）。
  window.lanInvoke = function (command, args) {
    return ensureAttempt().then(() => postCommand(command, args));
  };

  // ── 事件流 ──────────────────────────────────────────────
  function stopStream() {
    if (source) {
      source.close();
      source = null;
    }
  }

  function openStream() {
    stopStream();
    source = new EventSource(EVENTS_URL);
    source.addEventListener("open", () => {
      backoffMs = BACKOFF_BASE_MS;
      setState("ready");
      // ✓ 判据：断线后重连成功必须补一次全量刷新——掉线期间的事件不会重发（订阅队列随流析构），
      //   只靠 hello 置基线会让界面停在断线前那一刻的数据上，而状态条已经报「已连接」。
      if (everReady) scheduleResync();
      everReady = true;
    });
    source.addEventListener("message", onFrame);
    source.addEventListener("error", onStreamError);
  }

  // ✓ 判据：帧一律从单路 `message` 进，按帧内 `name` 查登记表分发。
  // 依据：见文件顶部那枚 ⚠——服务端不设 `event:` 字段，逐个 addEventListener 收不到任何东西。
  function onFrame(event) {
    let env = null;
    try {
      env = JSON.parse(event.data);
    } catch (e) {
      console.error("[lan] unparsable SSE frame:", payloadDigest(event.data));
      return;
    }
    if (!env || typeof env.name !== "string") return;
    // ✓ 判据：代际变化 = 服务端重启 / 接口重绑 ⇒ 当一次全量刷新处理并重置序号基线；
    //   代际本身不参与缺口算术（它是总线身份，不是序号）。
    if (typeof env.generation === "number") {
      if (generation >= 0 && env.generation !== generation) {
        lastSeq = -1;
        generation = env.generation;
        scheduleResync();
      } else if (generation < 0) {
        generation = env.generation;
      }
    }
    if (env.name === HELLO_EVENT || env.name === RESYNC_EVENT) {
      // ✓ 判据：两枚控制帧都不得转给业务 handler——它们的 `payload` 恒 null，转发下去等于让
      //   每个监听者自己判空；hello 只置基线，resync 置基线后触发重拉。
      if (typeof env.sequence === "number") lastSeq = env.sequence;
      if (env.name === RESYNC_EVENT) scheduleResync();
      return;
    }
    // ✓ 判据：`sequence <= lastSeq` 与 `sequence > lastSeq + 1` 都算缺口。
    // 依据：序号在**入队之前**分配（`EventEnvelope::sequence` 的判据），被溢出丢掉的号照样消耗
    //   ⇒ 缺口是「要重拉」的唯一可见信号，回退与跳号同源。
    if (lastSeq >= 0 && (env.sequence <= lastSeq || env.sequence > lastSeq + 1)) scheduleResync();
    if (typeof env.sequence === "number") lastSeq = env.sequence;
    const list = handlers.get(env.name);
    if (!list) return;
    // ✓ 判据：回调包成 `{ payload }`——既有 handler 全按 Tauri 的事件对象取载荷
    //   （口径见 `events.rs` 的「前端适配为现有 handler 的 `{payload}`」）。
    for (const fn of list) {
      try {
        fn({ payload: env.payload });
      } catch (e) {
        console.error("[lan] event handler threw:", env.name, e);
      }
    }
  }

  // ✓ 判据：`lanOn` 同名可挂多支 handler（`config-changed` 在 common/popup-audio/popup-devices
  //   三支脚本里各订了一回），返回值语义同 `onTauriEvent`：登记成功 true / 拿不到函数 false。
  // 依据：名单外的事件名照样登记——服务端不转发它们（`FORWARDED_EVENTS` 之外），收不到帧属预期，
  //   ✗ 不得在这里再抄一份名单做拒绝分支（那是第二个源，`events.rs` 的名单才是唯一口径）。
  window.lanOn = function (name, handler) {
    if (typeof handler !== "function") return false;
    const list = handlers.get(name);
    if (list) {
      list.push(handler);
    } else {
      handlers.set(name, [handler]);
    }
    return true;
  };

  // ⚠ EventSource 读不到响应状态码：`CLOSED` 表示服务端答了不可重连的那档
  //   （401 无会话 / 429 满额 / 503 总线关停），其余是流断了而浏览器还在自己重试。
  //   两种都要接管——留在浏览器手里就等于放弃对重试节奏的控制。
  function onStreamError() {
    if (!source) return;
    const rejected = source.readyState === EventSource.CLOSED;
    stopStream();
    if (rejected) {
      recheckSession();
    } else {
      scheduleRetry();
    }
  }

  // ✓ 判据：事件流被服务端拒绝时先用一次廉价引导复查会话，再决定去登录页还是退避重连。
  // 依据：界面只有两档处置——会话没了（`authenticated === false`）只能回登录页，429 满额与
  //   503 总线关停都等下一拍退避（命令通道不依赖事件流，重连本身就是有效动作），给额度满
  //   单独播报得另立文案。而 `GET /api/v1/bootstrap` 是公开档、未认证也回 200，载荷的
  //   `authenticated` 就是那一判。
  //   ✗ 取不到引导时不得跳登录页——主机整台不在的时候，登录页同样是死路。
  async function recheckSession() {
    try {
      const resp = await fetch(BOOTSTRAP_URL, { credentials: "same-origin" });
      const info = resp.ok ? await resp.json() : null;
      if (info && info.authenticated === false) {
        gotoLogin();
        return;
      }
    } catch (e) {
      console.error("[lan] session recheck unreachable:", e);
    }
    scheduleRetry();
  }

  // ── 重拉 ────────────────────────────────────────────────
  function scheduleResync() {
    if (resyncTimer !== null) return;
    resyncTimer = setTimeout(() => {
      resyncTimer = null;
      refreshVisibleTab();
    }, RESYNC_MS);
  }

  // ✓ 判据：重拉只调当前可见 tab 的既有取数函数，
  // ✗ 不得在这里自己拼命令或改渲染。
  // 依据：设备腿是 `loadDevices()`，音量腿另需 `loadAudioDevices()` 加选中设备的会话；
  //   这套组合与 popup.js 焦点刷新腿逐条一致，含「权威 tab 取 `tabOrder[currentTabIndex]`」那条判据。
  function refreshVisibleTab() {
    try {
      loadDevices();
      if (tabOrder[currentTabIndex] === "volume") {
        loadAudioDevices();
        if (selectedDeviceId) loadAudioSessions(selectedDeviceId);
      }
    } catch (e) {
      console.error("[lan] resync refresh failed:", e);
    }
  }

  // ── 对外入口 ────────────────────────────────────────────
  // ⚠ 供调用方等就绪的协议入口，当前无消费者——common.js 的分流直接调 lanInvoke，不经这里。
  window.lanReady = function () {
    return ensureAttempt();
  };

  // ✓ 判据：「重连」是把停摆位与退避节奏一起归零的**唯一**入口，其余路径一律走自动退避。
  // 依据：状态条上的按钮是用户对「连不上」唯一的主动手段；`location.reload()` 不适用——
  //   文档本身由主机下发，主机没起来时刷新只会把页面换成浏览器的错误页，连状态条都不剩。
  window.lanReconnect = function () {
    stopped = false;
    backoffMs = BACKOFF_BASE_MS;
    if (retryTimer !== null) {
      clearTimeout(retryTimer);
      retryTimer = null;
    }
    if (resyncTimer !== null) {
      clearTimeout(resyncTimer);
      resyncTimer = null;
    }
    attempt = null;
    stopStream();
    setState("connecting");
    // 失败不在此处处理：连接状态已经过 setState 落到状态条，重连节奏由 scheduleRetry 兜。
    ensureAttempt().catch(() => {});
  };

  // ✓ 判据：退出登录 = 撤销服务端会话 + 立刻离页，撤销请求本身失败也要离开控制面。
  // 依据：留在原地就是「用户点了退出、页面却还能操作」的假状态；无体请求靠
  //   `write_ok` 的 DELETE 豁免过 Content-Type 一判，另两枚指纹头照发。
  // ⚠ 当前无界面消费者（与 lanReady 同档，服务端 DELETE /session 协议仍保留）；
  //   撤销远端会话由主机侧重置访问码或关闭局域网控制完成。
  window.lanLogout = function () {
    return fetch(SESSION_URL, {
      method: "DELETE",
      credentials: "same-origin",
      headers: { [REQUEST_HEADER]: REQUEST_HEADER_VALUE, [CSRF_HEADER]: csrfToken },
    })
      .catch((e) => {
        console.error("[lan] logout request failed:", e);
      })
      .then(() => {
        gotoLogin();
      });
  };

  window.lanSetStateListener = function (fn) {
    if (typeof fn !== "function") return;
    stateListeners.push(fn);
    // ✓ 判据：登记时立刻回灌当前状态——popup-lan.js 挂监听可能晚于一次状态跃迁，
    //   不回灌就会把已经断线的页面显示成「一切正常」。
    fn(state);
  };

  // ✓ 判据：查 bootstrap 下发的命令白名单（尚未完成首轮 bootstrap 时返回 true，放行后续探查）。
  // 位置：白名单唯一来源是后端 `dispatch::ALLOWED_COMMANDS`，前端只读此表，✗ 不另抄清单。
  window.lanHasCapability = function (name) {
    return !capabilities || capabilities.has(name);
  };

  // ✓ 判据：页面从后台回到可见时补一次重连/刷新；进入监听体第一判是运行时。
  // 依据：手机锁屏会掐掉长连接，回到前台时浏览器自己的重连节奏不可控；已经连上则只需重拉
  //   （掉线期间的事件不会重发，缺口算术也看不见——流本来就断了）。
  //   桌面 popup 是 hide/show 复用同一份文档、本文件在两态下都会加载——无运行时早退时
  //   窗口每次开合都可能对 asset 宿主发一次引导请求并起 1→2→4→8→15s 的退避重试永动机。
  // ✓ 守卫形态必须保持「注册无条件、进入即判」。
  // ✗ 不得改成整块包 if 后才注册——那是第二种守卫口径，与文件其余入口不同形。
  // 位置：运行时判据唯一实现点是本文件的 window.isLanRuntime。
  document.addEventListener("visibilitychange", () => {
    if (!window.isLanRuntime()) return;
    if (document.visibilityState !== "visible" || stopped) return;
    if (source) {
      scheduleResync();
    } else {
      window.lanReconnect();
    }
  });
})();
