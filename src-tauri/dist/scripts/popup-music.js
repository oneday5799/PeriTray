/* popup-music.js — 局域网手机页底部常驻音乐控制条：轮询媒体会话、拉取封面、发控制命令与左右滑动切换
 * 加载序 5/8（i18n → lan-transport → common → popup-lan → 本文件 → popup-audio → popup-devices → popup）
 * 提供：（无跨文件导出，仅局域网运行时激活；桌面窗口节点恒 hidden）
 * 依赖：lan-transport.js（isLanRuntime / lanInvoke / lanSetStateListener / lanHasCapability）、
 *       common.js（showToast）、i18n.js（t）
 * ⚠ 动画只靠 `lan.css` 里的类名表达，✗ 不得使用内联 style（远程 CSP `style-src 'self'` 会拦）。 */

(() => {
  // ✓ 判据：桌面弹窗不执行本文件一行逻辑——底部常驻音乐条只在手机局域网页出现，
  //   桌面端另有独立任务栏音乐组件，宿主节点在桌面页恒保持 hidden。
  if (!window.isLanRuntime || !window.isLanRuntime()) return;

  // ── 宿主节点 ────────────────────────────────────────────
  // ✓ 判据：全部节点由 popup.html 静态给出，本文件只取不建；id 接缝由 events.rs 组 5 机械钉住。
  const bar = document.getElementById("lan-music-bar");
  const coverImg = document.getElementById("lan-music-cover-img");
  const coverPlaceholder = document.getElementById("lan-music-cover-placeholder");
  const titleEl = document.getElementById("lan-music-title");
  const artistEl = document.getElementById("lan-music-artist");
  const prevBtn = document.getElementById("lan-music-prev");
  const playBtn = document.getElementById("lan-music-play");
  const nextBtn = document.getElementById("lan-music-next");

  if (
    !bar ||
    !coverImg ||
    !coverPlaceholder ||
    !titleEl ||
    !artistEl ||
    !prevBtn ||
    !playBtn ||
    !nextBtn
  ) {
    console.error(
      "[lan] popup.html music nodes missing:",
      "lan-music-bar=" + !!bar,
      "lan-music-cover-img=" + !!coverImg,
      "lan-music-cover-placeholder=" + !!coverPlaceholder,
      "lan-music-title=" + !!titleEl,
      "lan-music-artist=" + !!artistEl,
      "lan-music-prev=" + !!prevBtn,
      "lan-music-play=" + !!playBtn,
      "lan-music-next=" + !!nextBtn
    );
    return;
  }

  // ── 轮询与封面防竞态状态 ─────────────────────────────────
  // 依据：后端 SMTC worker 的兜底取数节奏就是 1.5s（`taskbar_music::music_worker_loop`），
  //   这里取同档；按完键后追加 3×120ms 快轮询，✗ 不做乐观翻转播放态，以主机回读的真实状态为准。
  const POLL_MS = 1500;
  const BURST_MS = 120;
  const BURST_ROUNDS = 3;
  // 滑动判定：横向位移下限 32 CSS px（约一枚指节），且必须大于纵向位移才算横向手势。
  const SWIPE_MIN_PX = 32;

  let connState = "connecting";
  let unsupported = false;
  let available = false;
  let sessionCount = 0;
  let signature = "";
  let pendingDir = null;
  let pollTimer = null;
  let burstTimer = null;
  let burstLeft = 0;
  let inFlight = false;
  let currentCoverHash = "";
  let loadedCoverHash = "";
  let coverFailedHash = "";
  let coverReqSeq = 0;
  let swipeOrigin = null;

  const metaEl = document.querySelector(".lan-music-meta");
  const coverBox = document.querySelector(".lan-music-cover");
  const SWAP_CLASSES = ["lan-swap--from-right", "lan-swap--from-left"];
  const NUDGE_CLASSES = ["lan-nudge--left", "lan-nudge--right"];

  // ✓ 判据：动画一律用「换类名」表达，✗ 不得改回逐条内联样式。
  // 依据：远程页 CSP 是 `style-src 'self'`，它拦的是标记里的 style 属性文本与
  //   `setAttribute("style")`（连 `<style>` 块一起），CSSOM 的单属性赋值并不拦——同目录
  //   `popup-audio.js` 的滑轨配色、`popup.js` 的 `applyTabContentDisplay()` 就靠它生效；
  //   本文件仍走类名是为了动画可复用，且能被 lan.css 的 `prefers-reduced-motion` 段一处收口。
  // 依据：重放同一动画要先摘类、强制重排、再挂类，否则浏览器视为"动画没变化"不再跑。
  function replay(el, cls, all) {
    if (!el) return;
    for (const c of all) el.classList.remove(c);
    void el.offsetWidth;
    el.classList.add(cls);
  }

  for (const el of [metaEl, coverBox]) {
    if (el) {
      el.addEventListener("animationend", () => {
        for (const c of SWAP_CLASSES) el.classList.remove(c);
      });
    }
  }
  bar.addEventListener("animationend", () => {
    for (const c of NUDGE_CLASSES) bar.classList.remove(c);
  });

  function showPlaceholderCover() {
    coverImg.hidden = true;
    coverImg.removeAttribute("src");
    coverPlaceholder.hidden = false;
    loadedCoverHash = "";
  }

  function requestCover(hash) {
    if (!hash) {
      currentCoverHash = "";
      // ✓ 无封面档一并撤掉失败锁：锁只管「这一张别再重发」，撤掉后同一张封面回到视野时还能再试。
      coverFailedHash = "";
      showPlaceholderCover();
      return;
    }
    currentCoverHash = hash;
    if (hash === loadedCoverHash) return;
    // ✓ 判据：同一张封面的读命令失败一次就锁到 hash 变更——不锁则每 `POLL_MS` 重发一次整张
    //   JPEG 的读命令（后端每次都要读盘 + base64 再走一趟 SSE/HTTP）。
    // 位置：置锁在 `get_music_cover` 的 reject 腿，撤锁只有「装上成功图」与「切到无封面档」两处。
    if (hash === coverFailedHash) return;
    const seq = ++coverReqSeq;
    // 切歌瞬间先清旧图，避免短暂把上一首封面挂在新歌名旁边。
    showPlaceholderCover();
    window
      .lanInvoke("get_music_cover", { hash: hash })
      .then((b64) => {
        // ✓ 判据：回包必须同时过「序号仍是最后一次请求」与「hash 仍是当前要显示的那张」两判，
        //   否则切歌竞态下会让上一首的封面落在当前曲目上（请求返回次序不保证）。
        if (seq !== coverReqSeq || currentCoverHash !== hash) return;
        if (typeof b64 === "string" && b64.length > 0) {
          loadedCoverHash = hash;
          coverFailedHash = "";
          coverImg.src = "data:image/jpeg;base64," + b64;
          coverImg.hidden = false;
          coverPlaceholder.hidden = true;
          // 新封面是「晚到的一步」：此刻再放一次进场，避免切换瞬间切到占位后硬跳成封面。
          replay(coverBox, "lan-swap--from-right", SWAP_CLASSES);
        }
      })
      .catch(() => {
        // 封面非关键路径：失败保持占位音符，并记入失败锁——重试只在 hash 变更时发生。
        coverFailedHash = hash;
      });
  }

  function setPlayButtonState(playing) {
    playBtn.classList.toggle("is-playing", !!playing);
    const key = playing ? "popup.music.pause" : "popup.music.play";
    playBtn.dataset.i18nAriaLabel = key;
    playBtn.setAttribute("aria-label", t(key));
  }

  function renderState(s) {
    bar.hidden = false;
    available = !!(s && s.available);
    sessionCount = typeof s.session_count === "number" ? s.session_count : 0;
    bar.classList.toggle("lan-music-bar--empty", !available);

    if (!available) {
      titleEl.dataset.i18n = "popup.music.empty";
      titleEl.textContent = t("popup.music.empty");
      artistEl.textContent = "";
      artistEl.hidden = true;
      setPlayButtonState(false);
      requestCover("");
      signature = "";
      pendingDir = null;
      return;
    }

    const title = typeof s.title === "string" ? s.title.trim() : "";
    const artist = typeof s.artist === "string" ? s.artist.trim() : "";
    if (title) {
      // ✓ 判据：有真实曲名时必须移除 data-i18n，防止切语言触发 applyI18n 把歌名盖回空态文案。
      delete titleEl.dataset.i18n;
      titleEl.textContent = title;
    } else {
      titleEl.dataset.i18n = "popup.music.empty";
      titleEl.textContent = t("popup.music.empty");
    }

    if (artist) {
      artistEl.textContent = artist;
      artistEl.hidden = false;
    } else {
      artistEl.textContent = "";
      artistEl.hidden = true;
    }

    setPlayButtonState(!!s.playing);
    requestCover(typeof s.cover_hash === "string" ? s.cover_hash : "");

    // ✓ 判据：只在**内容真的换了**时放过渡动画（曲目未变的一轮轮询不得反复抖）。
    //   进入方向取滑动那一次的方向；无用户手势的自然换曲按「自右侧进入」走。
    const nextSignature = title + "\n" + artist;
    if (nextSignature !== signature && signature !== "") {
      const cls = pendingDir === "prev" ? "lan-swap--from-left" : "lan-swap--from-right";
      replay(metaEl, cls, SWAP_CLASSES);
      replay(coverBox, cls, SWAP_CLASSES);
    }
    signature = nextSignature;
    pendingDir = null;
  }

  function stopTimers() {
    if (pollTimer !== null) {
      clearInterval(pollTimer);
      pollTimer = null;
    }
    if (burstTimer !== null) {
      clearTimeout(burstTimer);
      burstTimer = null;
    }
    burstLeft = 0;
  }

  function disableForUnsupported() {
    // 位置：置真只在这里，复位只在 `lanSetStateListener` 的 ready 腿（判据在该腿）。
    unsupported = true;
    stopTimers();
    bar.hidden = true;
  }

  function pollOnce() {
    if (unsupported || connState !== "ready" || document.visibilityState === "hidden") return;
    if (inFlight) return;
    inFlight = true;
    window
      .lanInvoke("get_music_state", {})
      .then((data) => {
        renderState(data);
      })
      .catch(() => {
        // ✓ 判据：本腿不做协议兼容判定——「不支持」只有能力位一处口径（`syncPolling` 里的
        //   `lanHasCapability("get_music_state")` 分支）。
        // 依据：错误回包是给用户看的句子、随主机语言变化，✗ 不得拿它比对字符串当机器判据；
        //   而本功能从未发布过不带 `capabilities` 的服务端，靠错误文案兜的那一档不可达。
        // 位置：单轮取数失败不改界面，下一拍轮询自然重来。
      })
      .finally(() => {
        inFlight = false;
      });
  }

  function scheduleBurst() {
    if (burstTimer !== null) {
      clearTimeout(burstTimer);
      burstTimer = null;
    }
    burstLeft = BURST_ROUNDS;
    const step = () => {
      burstTimer = null;
      if (unsupported || connState !== "ready" || burstLeft <= 0) return;
      burstLeft -= 1;
      pollOnce();
      if (burstLeft > 0) {
        burstTimer = setTimeout(step, BURST_MS);
      }
    };
    burstTimer = setTimeout(step, BURST_MS);
  }

  function syncPolling() {
    if (unsupported) {
      stopTimers();
      return;
    }
    const shouldRun = connState === "ready" && document.visibilityState !== "hidden";
    if (!shouldRun) {
      stopTimers();
      // ✓ 判据：停轮询必须连带丢掉待播的进场方向——`pendingDir` 只在 `renderState` 里被消费，
      //   而非 ready 档没有轮询；留着它就把断线前那次滑动的手感泄漏到重连后的第一支进场动画上。
      pendingDir = null;
      return;
    }
    if (typeof window.lanHasCapability === "function" && !window.lanHasCapability("get_music_state")) {
      disableForUnsupported();
      return;
    }
    bar.hidden = false;
    pollOnce();
    if (pollTimer === null) {
      pollTimer = setInterval(pollOnce, POLL_MS);
    }
  }

  function sendMusicCommand(cmd, args) {
    if (unsupported || connState !== "ready") return;
    window
      .lanInvoke(cmd, args || {})
      .then(() => {
        scheduleBurst();
      })
      .catch(() => {
        showToast(t("popup.lan.command-failed"));
      });
  }

  // ✓ 判据：三枚操作按钮不做不可点态——SMTC 能力位为假时按下去由系统自己忽略，
  //   界面不表达一个可能滞留的状态（断线那一档才由 `.lan-readonly` 统一置灰，见 lan.css）。
  prevBtn.addEventListener("click", () => sendMusicCommand("music_previous"));
  playBtn.addEventListener("click", () => sendMusicCommand("music_play_pause"));
  nextBtn.addEventListener("click", () => sendMusicCommand("music_next"));

  // ── 左右滑动切换会话 ────────────────────────────────────
  // ✓ 判据：左滑 = 下一个会话、右滑 = 上一个；只有**确有可切对象**（有会话且 ≥2）才发命令。
  // 依据：会话数 ≤1 时后端即便回环成功、界面仍是同一首，滑动手势看着像失灵；改为放一次回弹，
  //   用「弹回来了」表达「没得切」，同时 ✗ 不占一次写队列往返、也不把 `pinned_session_id`
  //   无意义地钉上（钉住之后组件与底栏都不再跟随系统的当前会话）。
  // ⚠ 后端 `cycle_session` 保留单会话回环语义——API 不随 UI 判定收窄。
  // 依据：底栏不显示会话数与切换按钮（三枚 44px 靶已占满窄屏操作区），滑动是该动作唯一入口。
  // ⚠ 监听一律 passive：本条不 preventDefault，✗ 不得改成非 passive 去挡纵向滚动手感。
  bar.addEventListener(
    "touchstart",
    (e) => {
      if (e.touches.length !== 1) {
        swipeOrigin = null;
        return;
      }
      // 起点落在按钮上时不接管：按钮要保留正常的点击与按压反馈。
      const onControl = e.target && typeof e.target.closest === "function" && e.target.closest("button");
      const t0 = e.touches[0];
      swipeOrigin = onControl ? null : { x: t0.clientX, y: t0.clientY };
    },
    { passive: true }
  );

  bar.addEventListener(
    "touchend",
    (e) => {
      const from = swipeOrigin;
      swipeOrigin = null;
      if (!from || !available) return;
      const t0 = e.changedTouches && e.changedTouches[0];
      if (!t0) return;
      const dx = t0.clientX - from.x;
      const dy = t0.clientY - from.y;
      if (Math.abs(dx) < SWIPE_MIN_PX || Math.abs(dx) <= Math.abs(dy)) return;
      // ✓ 判据：连接不在 ready（含「旧后端不支持」）时，滑动手势一律按「没得切」那一档处置——
      //   放一次回弹、丢掉待播方向后返回，✗ 不得让手势走到 `sendMusicCommand` 里被静默吞掉。
      // 依据：`available` 是 SMTC 能力位、不是连接态，`.lan-readonly` 的 `pointer-events: none`
      //   只加在三类按钮上（见 lan.css），底栏本身仍接得到触摸；静默 return 对用户就是「划了没反应」。
      if (connState !== "ready" || unsupported) {
        pendingDir = null;
        replay(bar, dx < 0 ? "lan-nudge--left" : "lan-nudge--right", NUDGE_CLASSES);
        return;
      }
      if (sessionCount < 2) {
        replay(bar, dx < 0 ? "lan-nudge--left" : "lan-nudge--right", NUDGE_CLASSES);
        return;
      }
      pendingDir = dx < 0 ? "next" : "prev";
      sendMusicCommand("music_switch_session", { direction: pendingDir });
    },
    { passive: true }
  );

  document.addEventListener("visibilitychange", () => {
    syncPolling();
  });

  window.lanSetStateListener((next) => {
    connState = next;
    // ✓ 判据：回到 ready 必须先撤掉「旧后端不支持」的判定再重跑 `syncPolling`——那是**一次连接**
    //   的结论，✗ 不得跟着页面生命周期滞留（撤掉后仍由能力位重新裁决，真不支持会当场置回）。
    // 依据：置真只有 `disableForUnsupported` 一处，没有复位点就成「一次判定管到页面重载」。
    if (next === "ready") unsupported = false;
    syncPolling();
  });
})();
