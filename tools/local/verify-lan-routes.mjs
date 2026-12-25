// 验收：局域网控制服务的**路由与鉴权面**（真 HTTP 请求打到真服务）。
// 职责：把协议里「未登录 302 / 表外 404 / Cookie 属性 / CSRF / 白名单 / 投影 / 事件代际 /
//       撤销 / 关停」十一类对外承诺钉成可复跑的判定，一条不落。
// 前置条件：`PM_DEV_CDP_PORT=1` 起的 dev 实例（`tools/cdp-eval.mjs` 靠它取地址与访问码）
//           + 已构建的前端资产（服务侧 `include_str!` 打进二进制，脚本不读磁盘）。
// 用法：node tools/local/verify-lan-routes.mjs            # 真服务
//       node tools/local/verify-lan-routes.mjs --selftest # 无需实例：注入假 transport 跑同一批断言
// 退出码：0 全绿 / 1 有断言红 / 2 前置条件缺席 / 3 脚本自身出错（runLive 的内层 try 捕获）
//         4 未预期 reject（绕过 report() 与 finally 恢复腿抛出的）——它必须与 1 分档，
//           否则「脚本自己炸了」会被读成「某条腿判红」；堆栈打在这一档的输出里
//         130 收到 SIGINT / SIGTERM：尽力恢复原配置后退出；恢复腿挂死时第二次信号 131 强退
// ⚠ 退出码只述判定、不述恢复：任何一档（含 0）都不保证本机配置已还原 ⇒ 跑完一律人工核对设置页。
// ⚠ 恢复腿只在 JS 还活着时生效：被强杀、控制台被关闭、断电都不进 JS ⇒ 仍可能把本机留在
//   「服务开启」的态，需人工核对设置页。
// 位置：本脚本**不是闸门**（不进 pre-commit / CI），判据全文与真机风险清单见 Wiki。
import http from "node:http";
import net from "node:net";
import { execFile } from "node:child_process";
import path from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..", "..");
const CDP_TOOL = path.join(ROOT, "tools", "cdp-eval.mjs");
const CDP_PORT = process.env.CDP_PORT || "9222";
const TARGET = "settings";

const LOGIN_PATH = "/login.html";
const POPUP_PATH = "/popup.html";
const SESSION_PATH = "/api/v1/session";
const COMMAND_PATH = "/api/v1/command";
const EVENTS_PATH = "/api/v1/events";
const CSRF_HEADER = "x-peritray-csrf";
const SESSION_COOKIE = "peritray_lan_session";
const REQUEST_HEADER = "x-peritray-request";
// 投影里必须缺席的三枚主机专属键：出现在响应里就是整份配置泄漏。
const FORBIDDEN_KEYS = ["lan_control_enabled", "log_level", "shutdown_volume_devices"];

// ── 观测装配（live 与 selftest 共用同一批装配器）──────────────────
// ✓ 判据：断言只吃「装配后的观测」，装配器只吃「与真腿同形的原始件」——
//   状态码 / 头表 / 体串 / SSE 帧 / connect 错误码。
// 依据：桩一旦与被替腿不同形，`--selftest` 就在证明桩而不是证明服务（本仓真发生过同类漏检）。
// 位置：原始件 → 观测的唯一装配点全在本节。
// ✗ 断言函数里不得再摸 `res.headers`。

const OBS = {
  redirect: (res) => ({ status: res.status, location: String(res.headers.location ?? "") }),
  status: (res) => ({ status: res.status }),
  traversal: (list) => ({ probes: list.map((r) => ({ p: r.path, status: r.status })) }),
  cookie: (res) => {
    // ✓ `set-cookie` 在 `node:http` 里可能是数组、在手搓样本里是裸串 ⇒ 一律先摊平成数组。
    const raw = [].concat(res.headers["set-cookie"] || []);
    return {
      status: res.status,
      setCookie: raw.join(" | "),
      // ✓ 判据：Cookie 属性只吃**单枚 `attrs`** 的整值相等（`;` 拆段、`trim()`、整值小写归一）。
      // ✗ 不得拿摊平串 `setCookie` 做子串匹配：属性值失去边界后 `Path=/lan` 也判合规，
      //   且摊平成一条串时 A 枚的 `HttpOnly` 能给 B 枚的缺失背书（跨枚借位）。
      // 位置：`setCookie` 只服务于 `got` 打印原文；逐枚形状的唯一装配点在本节。
      cookies: raw.map((line) => {
        const [head, ...rest] = String(line).split(";");
        return {
          name: head.split("=")[0].trim(),
          attrs: rest.map((a) => a.trim().toLowerCase()).filter((a) => a !== ""),
        };
      }),
    };
  },
  command: (res) => {
    let parsed = {};
    try {
      parsed = JSON.parse(res.body);
    } catch {
      parsed = {};
    }
    const data = parsed.data && typeof parsed.data === "object" ? parsed.data : {};
    return {
      status: res.status,
      code: String(parsed.error?.code ?? ""),
      keys: Object.keys(data),
    };
  },
  hello: (raw, statusGeneration) => {
    const frame = parseSseFrame(raw);
    return {
      event: frame.name,
      generation: Number.isFinite(frame.generation) ? frame.generation : null,
      statusGeneration: Number.isFinite(statusGeneration) ? statusGeneration : null,
    };
  },
  refused: (err) => ({ connected: false, code: String(err?.code ?? err ?? "") }),
};

/** SSE 首帧 → `{name, generation}`：只认 `event:` / `data:` 两行，多余的留给真流。 */
function parseSseFrame(raw) {
  let name = "";
  let generation = null;
  for (const line of String(raw).split("\n")) {
    if (line.startsWith("event:")) name = line.slice(6).trim();
    if (line.startsWith("data:")) {
      try {
        const env = JSON.parse(line.slice(5).trim());
        name = env.name || name;
        generation = typeof env.generation === "number" ? env.generation : null;
      } catch {
        generation = null;
      }
    }
  }
  return { name, generation };
}

// ── 断言表（十一类，唯一清单）────────────────────────────────────

const CHECKS = [
  {
    id: "R1",
    title: "未登录访问 /popup.html → 302 到登录页",
    assert: (o) => ({
      ok: o.status === 302 && o.location === LOGIN_PATH,
      got: `${o.status} Location=${o.location || "（无）"}`,
    }),
    samples: [
      { want: true, obs: OBS.redirect({ status: 302, headers: { location: LOGIN_PATH } }) },
      { want: false, obs: OBS.redirect({ status: 200, headers: {} }), why: "直接吐页面内容" },
      { want: false, obs: OBS.redirect({ status: 302, headers: { location: "/settings.html" } }), why: "跳转目标错" },
      { want: false, obs: OBS.redirect({ status: 401, headers: {} }), why: "页面档回成 API 档" },
    ],
  },
  {
    id: "R2",
    title: "/settings.html 不在服务侧清单 → 404",
    assert: (o) => ({ ok: o.status === 404, got: String(o.status) }),
    samples: [
      { want: true, obs: OBS.status({ status: 404, headers: {} }) },
      { want: false, obs: OBS.status({ status: 200, headers: {} }), why: "本机管理面被远端取到" },
      { want: false, obs: OBS.status({ status: 302, headers: {} }), why: "用跳转替代不存在" },
    ],
  },
  {
    id: "R3",
    title: "路径穿越（含编码形态）→ 404",
    assert: (o) => ({
      ok: o.probes.length > 0 && o.probes.every((p) => p.status === 404),
      got: o.probes.map((p) => `${p.p}=${p.status}`).join(" "),
    }),
    samples: [
      {
        want: true,
        obs: OBS.traversal([
          { path: "/../Cargo.toml", status: 404 },
          { path: "/%2e%2e/%2e%2e/Cargo.toml", status: 404 },
        ]),
      },
      {
        want: false,
        obs: OBS.traversal([
          { path: "/../Cargo.toml", status: 200 },
          { path: "/%2e%2e/%2e%2e/Cargo.toml", status: 404 },
        ]),
        why: "裸点段读到仓外文件",
      },
      {
        want: false,
        obs: OBS.traversal([]),
        why: "探测集为空＝一条没跑",
      },
    ],
  },
  {
    id: "R4",
    title: "错访问码 → 401 且响应不含 Set-Cookie",
    // ✓ 判据：「没发会话」按**枚数**判定。
    // ✗ 不按摊平串是否为空串——`set-cookie: [""]` 摊平后就是空串，但它确实发过一枚。
    assert: (o) => ({
      ok: o.status === 401 && o.cookies.length === 0,
      got: `${o.status} 枚数=${o.cookies.length} Set-Cookie=${JSON.stringify(o.setCookie)}`,
    }),
    samples: [
      { want: true, obs: OBS.cookie({ status: 401, headers: {} }) },
      { want: false, obs: OBS.cookie({ status: 200, headers: {} }), why: "错码放行" },
      {
        want: false,
        obs: OBS.cookie({ status: 401, headers: { "set-cookie": `${SESSION_COOKIE}=abc; HttpOnly` } }),
        why: "失败仍发会话",
      },
      {
        want: false,
        obs: OBS.cookie({ status: 401, headers: { "set-cookie": [""] } }),
        why: "空串元素也是发过一枚",
      },
    ],
  },
  {
    id: "R5",
    title: "对访问码 → 200 且会话 Cookie 恰一枚含 HttpOnly/SameSite=Strict/Path=/ 且不含 Secure",
    // ✓ 判据：只认**恰一枚**名为 `SESSION_COOKIE` 的 Cookie，四个属性全落在这枚自己的 `attrs` 上
    //   且整值相等；其余枚的属性一律不参与判定。
    // 依据：服务端签发口径是单枚固定串（`server::insert_session_cookie`），同名多枚或缺枚都说明
    //   签发面与协议不符；整值相等才有属性边界，子串匹配会把 `Path=/lan` 读成合规。
    // 位置：逐枚形状的唯一装配点在 `OBS.cookie`，本断言只做整值比对。
    assert: (o) => {
      const session = o.cookies.filter((c) => c.name === SESSION_COOKIE);
      const attrs = session.length === 1 ? session[0].attrs : [];
      const perCookie = o.cookies.map((c) => `${c.name}#attrs=[${c.attrs.join(",")}]`).join(" ");
      return {
        ok:
          o.status === 200 &&
          session.length === 1 &&
          attrs.includes("httponly") &&
          attrs.includes("samesite=strict") &&
          attrs.includes("path=/") &&
          !attrs.includes("secure"),
        got: `${o.status} ${perCookie || "（无 Cookie）"} 原文=${JSON.stringify(o.setCookie)}`,
      };
    },
    samples: [
      {
        want: true,
        obs: OBS.cookie({
          status: 200,
          headers: {
            "set-cookie": `${SESSION_COOKIE}=tok; HttpOnly; SameSite=Strict; Path=/; Max-Age=3600`,
          },
        }),
      },
      {
        want: false,
        obs: OBS.cookie({ status: 200, headers: { "set-cookie": `${SESSION_COOKIE}=tok; Path=/` } }),
        why: "缺 HttpOnly / SameSite",
      },
      {
        want: false,
        obs: OBS.cookie({
          status: 200,
          headers: {
            "set-cookie": `${SESSION_COOKIE}=tok; HttpOnly; SameSite=Strict; Path=/; Secure`,
          },
        }),
        why: "HTTP 明文下发 Secure（浏览器直接丢弃）",
      },
      {
        want: false,
        obs: OBS.cookie({
          status: 200,
          headers: { "set-cookie": `${SESSION_COOKIE}=tok; HttpOnly; SameSite=Lax; Path=/` },
        }),
        why: "SameSite 降级为 Lax",
      },
      {
        want: false,
        obs: OBS.cookie({
          status: 200,
          headers: {
            "set-cookie": `${SESSION_COOKIE}=abc; HttpOnly; SameSite=Strict; Path=/lan; Max-Age=86400`,
          },
        }),
        why: "Path 值越界（/lan 不是 /）",
      },
      {
        want: false,
        obs: OBS.cookie({
          status: 200,
          headers: {
            "set-cookie": [`${SESSION_COOKIE}=abc; HttpOnly; SameSite=Strict`, "other=x; Path=/"],
          },
        }),
        why: "会话枚缺 Path=/，靠第二枚背书",
      },
      {
        want: false,
        obs: OBS.cookie({
          status: 200,
          headers: {
            "set-cookie": [
              `${SESSION_COOKIE}=a; HttpOnly; SameSite=Strict; Path=/`,
              `${SESSION_COOKIE}=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0`,
            ],
          },
        }),
        why: "同名两枚＝签发面与协议不符",
      },
    ],
  },
  {
    id: "R6",
    title: "带会话但缺 CSRF 头的命令 → 403 forbidden",
    assert: (o) => ({
      ok: o.status === 403 && o.code === "forbidden",
      got: `${o.status} code=${o.code || "（无）"}`,
    }),
    samples: [
      {
        want: true,
        obs: OBS.command({ status: 403, headers: {}, body: JSON.stringify({ request_id: "r1", ok: false, error: { code: "forbidden" } }) }),
      },
      {
        want: false,
        obs: OBS.command({ status: 200, headers: {}, body: JSON.stringify({ request_id: "r1", ok: true, data: {} }) }),
        why: "缺 CSRF 也执行",
      },
      {
        want: false,
        obs: OBS.command({ status: 401, headers: {}, body: JSON.stringify({ request_id: "r1", ok: false, error: { code: "unauthorized" } }) }),
        why: "会话档与 CSRF 档混用同一出口",
      },
    ],
  },
  {
    id: "R7",
    title: "整份覆盖命令 update_config → 403 command-blocked（日志取证在真机批）",
    assert: (o) => ({
      ok: o.status === 403 && o.code === "command-blocked",
      got: `${o.status} code=${o.code || "（无）"}`,
    }),
    samples: [
      {
        want: true,
        obs: OBS.command({ status: 403, headers: {}, body: JSON.stringify({ request_id: "r2", ok: false, error: { code: "command-blocked" } }) }),
      },
      {
        want: false,
        obs: OBS.command({ status: 200, headers: {}, body: JSON.stringify({ request_id: "r2", ok: true, data: null }) }),
        why: "白名单放进整份覆盖",
      },
      {
        want: false,
        obs: OBS.command({ status: 403, headers: {}, body: JSON.stringify({ request_id: "r2", ok: false, error: { code: "bad-argument" } }) }),
        why: "被当参数错误而非在册外命令",
      },
    ],
  },
  {
    id: "R8",
    title: "get_config → 200 且投影里没有三枚主机专属键",
    assert: (o) => {
      const leaked = FORBIDDEN_KEYS.filter((k) => o.keys.includes(k));
      return { ok: o.status === 200 && leaked.length === 0, got: `${o.status} 泄漏=${leaked.join(",") || "无"}（键 ${o.keys.length} 枚）` };
    },
    samples: [
      { want: true, obs: OBS.command({ status: 200, headers: {}, body: JSON.stringify({ request_id: "r3", ok: true, data: { theme_mode: "dark", tray_devices: [] } }) }) },
      { want: false, obs: OBS.command({ status: 200, headers: {}, body: JSON.stringify({ request_id: "r3", ok: true, data: { theme_mode: "dark", lan_control_enabled: true } }) }), why: "开关自身上屏" },
      { want: false, obs: OBS.command({ status: 200, headers: {}, body: JSON.stringify({ request_id: "r3", ok: true, data: { log_level: "详细" } }) }), why: "日志级别上屏" },
      { want: false, obs: OBS.command({ status: 200, headers: {}, body: JSON.stringify({ request_id: "r3", ok: true, data: { shutdown_volume_devices: ["x"] } }) }), why: "关机动作设备上屏" },
      { want: false, obs: OBS.command({ status: 500, headers: {}, body: "{}" }), why: "非 200 也算通过" },
    ],
  },
  {
    id: "R9",
    title: "SSE 首帧 hello 的 generation 与服务状态一致",
    assert: (o) => ({
      ok: o.event === "hello" && o.generation !== null && o.generation === o.statusGeneration,
      got: `event=${o.event || "（无）"} generation=${o.generation} status=${o.statusGeneration}`,
    }),
    samples: [
      { want: true, obs: OBS.hello('data: {"generation":7,"sequence":0,"name":"hello","payload":null}\n\n', 7) },
      { want: false, obs: OBS.hello('data: {"generation":8,"sequence":0,"name":"hello","payload":null}\n\n', 7), why: "跨代事件流没被挡住" },
      { want: false, obs: OBS.hello('data: {"generation":7,"sequence":0,"name":"config-changed","payload":{}}\n\n', 7), why: "首帧不是 hello" },
      { want: false, obs: OBS.hello(": keep-alive\n\n", 7), why: "心跳帧冒充首帧" },
    ],
  },
  {
    id: "R10",
    title: "重置访问码后旧 Cookie 立刻 401",
    assert: (o) => ({ ok: o.status === 401, got: String(o.status) }),
    samples: [
      { want: true, obs: OBS.status({ status: 401, headers: {} }) },
      { want: false, obs: OBS.status({ status: 200, headers: {} }), why: "换码不撤销会话" },
      { want: false, obs: OBS.status({ status: 403, headers: {} }), why: "把会话失效报成 CSRF 缺失" },
    ],
  },
  {
    id: "R11",
    title: "关闭服务后端口拒绝连接",
    assert: (o) => ({
      ok: o.connected === false && o.code === "ECONNREFUSED",
      got: `connected=${o.connected} code=${o.code || "（无）"}`,
    }),
    samples: [
      { want: true, obs: OBS.refused({ code: "ECONNREFUSED" }) },
      { want: false, obs: OBS.refused({ code: undefined, message: "ok" }), why: "连接其实成功了" },
    ],
  },
];

// ✓ 判据：期望的类清单是**冻结裁定**，与 `CHECKS` 双向对账（缺类 / 多写未登记的类都转红）。
// 依据：`--selftest` 只遍历 `CHECKS`，删掉一条断言它自己永远看不见——与「用被守护的常量证明
//   自己」是同一类断点，故清单必须独立于表存在。
// 位置：本常量是「十一类」的唯一声明处，`CHECKS` 里不再重复计数。
const EXPECTED_IDS = [
  "R1", "R2", "R3", "R4", "R5", "R6", "R7", "R8", "R9", "R10", "R11",
];

// ── 传输层（真请求）────────────────────────────────────────────

function request(host, port, { method = "GET", path: reqPath = "/", headers = {}, body = null }) {
  return new Promise((resolve) => {
    const req = http.request(
      { host, port, path: reqPath, method, headers: { Host: `${host}:${port}`, ...headers }, timeout: 8000 },
      (res) => {
        const chunks = [];
        res.on("data", (c) => chunks.push(c));
        res.on("end", () => resolve({ status: res.statusCode, headers: res.headers, body: Buffer.concat(chunks).toString("utf8"), path: reqPath }));
      },
    );
    req.on("error", (e) => resolve({ status: 0, headers: {}, body: String(e.code || e.message), path: reqPath, error: e.code }));
    req.on("timeout", () => {
      req.destroy(new Error("ETIMEDOUT"));
    });
    if (body != null) req.write(body);
    req.end();
  });
}

function connectPort(host, port) {
  return new Promise((resolve) => {
    const sock = net.connect({ host, port });
    const done = (err) => {
      sock.destroy();
      resolve(err);
    };
    sock.setTimeout(4000);
    sock.once("connect", () => done(null));
    sock.once("timeout", () => done(new Error("ETIMEDOUT")));
    sock.once("error", (e) => done(e));
  });
}

/** 在 dev 实例的 settings 页求值（CDP 不通时抛错，由调用侧折成前置条件缺席）。 */
function cdpEval(expression) {
  return new Promise((resolve, reject) => {
    execFile(process.execPath, [CDP_TOOL, TARGET, expression], { cwd: ROOT, timeout: 60000 }, (err, stdout, stderr) => {
      if (err) reject(new Error((stderr || stdout || String(err.message)).trim()));
      else resolve(stdout.trim());
    });
  });
}

async function cdpInvoke(command, args) {
  const expr = `(async () => JSON.stringify(await window.__TAURI__.core.invoke(${JSON.stringify(command)}, ${JSON.stringify(args || {})})))()`;
  const raw = await cdpEval(expr);
  return JSON.parse(raw);
}

/** 写请求的四条同源指纹：Origin 精确同源 + JSON 类型 + 自有头 + 非跨站分类。 */
function writeHeaders(origin, extra = {}) {
  return {
    Origin: origin,
    "Content-Type": "application/json",
    [REQUEST_HEADER]: "1",
    "Sec-Fetch-Site": "same-origin",
    ...extra,
  };
}

// ── live 主流程 ──────────────────────────────────────────────

/** 端口现取：优先 `desired.port`，缺席时从 `address` 尾段解析；两者都拿不到返回 0。 */
function portOf(status) {
  const declared = Number(status && status.desired && status.desired.port);
  if (Number.isInteger(declared) && declared > 0) return declared;
  const tail = Number(String((status && status.address) || "").split(":").pop());
  return Number.isInteger(tail) && tail > 0 ? tail : 0;
}

async function runLive() {
  const findings = [];
  const note = (id, ok, got) => {
    findings.push({ id, ok });
    console.log(`${ok ? "ok" : "not ok"} ${id} —— 实测 ${got}`);
  };
  const failAll = (ids, why) => {
    for (const id of ids) note(id, false, `前置失败：${why}`);
  };

  let first;
  try {
    first = await cdpInvoke("get_lan_control_status");
  } catch (e) {
    const why = String(e.message).split("\n").map((l) => l.trim()).filter(Boolean).slice(0, 2).join(" / ");
    console.error(`前置条件缺席：CDP 求值失败（${why}）`);
    console.error(`需 PM_DEV_CDP_PORT=1 起的 dev 实例，且 CDP_PORT=${CDP_PORT} 可达。`);
    console.error("✗ 本脚本不静默跳过：跳过在报告里会被读成通过。");
    return 2;
  }

  const original = first.desired;
  // ✓ 判据：端口从状态现取、脚本只用这一个来源——下发取 `first.desired.port`（保持用户既有
  //   端口），请求与 origin 取返回值里的端口；两处都拿不到端口按「前置条件缺席」非零退出，
  //   ✗ 不得回落常量（写死端口会对着没人听的端口发请求，一整屏红全是假失败）。
  // 依据：`config.rs` 把 `lan_control_port` 钳在 [MIN_LAN_PORT, MAX_LAN_PORT] 且越界缺省回落
  //   `DEFAULT_LAN_PORT`，故状态里的 0 只能是「状态没交出来」，不可能是主机真意。
  // 位置：端口的解析口径只在 `portOf`，✗ 调用点不再各拆一次字符串。
  const initialPort = portOf(first);
  if (!initialPort) {
    console.error("前置条件缺席：get_lan_control_status 既无 desired.port 也无可解析的 address。");
    return 2;
  }
  let srvPort = initialPort;
  const gated = CHECKS.map((c) => c.id);
  // ✓ 判据：脚本用的那枚码必须过 `code_store::is_valid_code`（6-16 位 `[A-Za-z0-9_-]`），
  //   ✗ 不得放宽成任意串——命令层按同一档拒收，前置腿会直接把整批判成红。
  const SCRIPT_CODE = "verify-lan-0";
  // 档位恢复要写回的原读数：`null` = 前置腿没读到（那一档不做恢复，✗ 不得凭空写空串冒充「无码档」）。
  let originalCode = null;
  // ✓ 判据：恢复只有一支实现（`restoreOriginal`），finally 与信号腿共用——两处各写一份迟早改一半。
  const restoreOriginal = async () =>
    cdpInvoke("set_lan_control_options", {
      options: {
        enabled: Boolean(original.enabled),
        port: original.port || srvPort,
        interface_id: original.interface_id ?? "",
      },
    });
  // ✓ 判据：档位恢复同样只有一支实现（`restoreCode`），finally 与信号腿共用；前置腿没读到过
  //   （`originalCode === null`）时它无事可做——✗ 不得把读失败折成写空串，那会悄悄撤掉用户的记住档。
  // 依据：两档口径下「原那枚串」就是原档位（空串 = 无码档，与文件缺席同档），写命令在未起服时
  //   同样落盘，故停服后的恢复腿仍然有效。
  const restoreCode = async () => {
    if (originalCode === null) return;
    try {
      await cdpInvoke("set_lan_control_access_code", { code: originalCode });
      console.log(`已恢复访问码档位：${originalCode === "" ? "不需要访问码" : "记住档"}`);
    } catch (e) {
      console.error(`恢复访问码档位失败（需人工核对设置页）：${String(e && e.message ? e.message : e).split("\n")[0]}`);
    }
  };
  // ✓ 判据：收到 SIGINT / SIGTERM 必须先尽力恢复再退出——`set_lan_control_options` 经
  //   `commit_intent` 落盘，脚本留下的是用户的配置文件而不是运行时态。
  // 依据：恢复腿带 1500ms 上限，第二次信号直接强退 ⇒ 恢复腿挂死时用户仍能脱身（131）。
  let signalled = false;
  for (const sig of ["SIGINT", "SIGTERM"]) {
    process.on(sig, () => {
      if (signalled) process.exit(131);
      signalled = true;
      console.error(`收到 ${sig}：尽力恢复原配置后退出（被强杀仍可能留残留，需人工核对设置页）`);
      Promise.race([
        restoreOriginal()
          .catch((e) => {
            console.error(`恢复腿出错（需人工核对设置页）：${String(e && e.message ? e.message : e).split("\n")[0]}`);
            return null;
          })
          .then(restoreCode),
        new Promise((r) => setTimeout(r, 1500)),
      ]).finally(() => process.exit(130));
    });
  }
  // ✓ 判据：恢复动作既进 finally 也进信号腿——finally 只覆盖 JS 异常，`process.on` 覆盖
  //   Ctrl-C 与终止信号。
  // ✗ 不得据此以为还原有保证：强杀、控制台被关闭、断电都不进 JS。
  try {
    // ✓ 判据：下发不得改用户的网卡选择——网卡身份不是本脚本的依赖（请求地址从
    //   `started.address` 现取），写 `interface_id: ""` 会让服务绑到自动选出的网卡，对刻意
    //   锁定网卡的用户等于悄悄放宽入站边界。
    const started = await cdpInvoke("set_lan_control_options", {
      options: { enabled: true, port: initialPort, interface_id: original.interface_id ?? "" },
    });
    if (started.phase !== "running" || !started.address) {
      console.error(`服务未起来：phase=${started.phase} address=${started.address ?? "（无）"} error=${JSON.stringify(started.error ?? null)}`);
      failAll(gated, "set_lan_control_options 未进入 running");
      return report(findings);
    }
    const host = started.address.replace(/:\d+$/, "");
    srvPort = portOf(started);
    if (!srvPort) {
      // ⚠ 服务确实起来了、只是没交出端口：这不算「环境缺席」，十一类记红收 1 比借 2 号退出码诚实。
      console.error(`running 态未交出端口（address=${started.address}）：十一类全部记红。`);
      failAll(gated, "running 态未交出端口");
      return report(findings);
    }
    const origin = `http://${host}:${srvPort}`;

    // ✓ 判据：开跑前把档位钉成「要码」——R4 / R5 的「错误码必须被拒」在无码档下恒不成立
    //   （那一档放行任何输入，两档口径见 `code_store.rs` 文件头），不钉档位就是拿环境态冒充被测代码。
    // 依据：档位的对外读数就是 `get_lan_control_access_code` 那枚串，收尾腿把它原样写回即复原两档
    //   （空串 = 无码档，与文件缺席同档）；写命令在未起服时同样落盘，故恢复腿在停服后仍有效。
    try {
      originalCode = (await cdpInvoke("get_lan_control_access_code")) || "";
      await cdpInvoke("set_lan_control_access_code", { code: SCRIPT_CODE });
    } catch (e) {
      console.error(`档位前置失败：${String(e.message).split("\n")[0]}`);
      failAll(gated, "访问码档位未能钉成要码档");
      return report(findings);
    }

    note("R1", ...apply("R1", OBS.redirect(await request(host, srvPort, { path: POPUP_PATH }))));
    note("R2", ...apply("R2", OBS.status(await request(host, srvPort, { path: "/settings.html" }))));
    note(
      "R3",
      ...apply(
        "R3",
        OBS.traversal([
          await request(host, srvPort, { path: "/../Cargo.toml" }),
          await request(host, srvPort, { path: "/%2e%2e/%2e%2e/Cargo.toml" }),
        ]),
      ),
    );
    note(
      "R4",
      ...apply(
        "R4",
        OBS.cookie(
          await request(host, srvPort, {
            method: "POST",
            path: SESSION_PATH,
            headers: writeHeaders(origin),
            body: JSON.stringify({ code: "0000-0000-0000-0000" }),
          }),
        ),
      ),
    );

    let code = "";
    try {
      code = await cdpInvoke("get_lan_control_access_code");
    } catch (e) {
      console.error(`访问码读取失败：${String(e.message).split("\n")[0]}`);
    }
    const login = await request(host, srvPort, {
      method: "POST",
      path: SESSION_PATH,
      headers: writeHeaders(origin),
      body: JSON.stringify({ code }),
    });
    let parsed = {};
    try {
      parsed = JSON.parse(login.body);
    } catch {
      parsed = {};
    }
    const csrf = typeof parsed.csrf_token === "string" ? parsed.csrf_token : "";
    const setCookie = [].concat(login.headers["set-cookie"] || []).map((c) => c.split(";")[0]).join("; ");
    note("R5", ...apply("R5", OBS.cookie(login)));
    if (login.status !== 200 || !setCookie || !csrf) {
      failAll(["R6", "R7", "R8", "R9", "R10", "R11"], `登录未成功（${login.status}）`);
      return report(findings);
    }

    const authed = { Cookie: setCookie };
    note(
      "R6",
      ...apply(
        "R6",
        OBS.command(
          await request(host, srvPort, {
            method: "POST",
            path: COMMAND_PATH,
            headers: writeHeaders(origin, authed),
            body: JSON.stringify({ request_id: "v-r6", command: "get_devices", args: {} }),
          }),
        ),
      ),
    );
    const csrfd = writeHeaders(origin, { ...authed, [CSRF_HEADER]: csrf });
    note(
      "R7",
      ...apply(
        "R7",
        OBS.command(
          await request(host, srvPort, {
            method: "POST",
            path: COMMAND_PATH,
            headers: csrfd,
            body: JSON.stringify({ request_id: "v-r7", command: "update_config", args: { config: {} } }),
          }),
        ),
      ),
    );
    note(
      "R8",
      ...apply(
        "R8",
        OBS.command(
          await request(host, srvPort, {
            method: "POST",
            path: COMMAND_PATH,
            headers: csrfd,
            body: JSON.stringify({ request_id: "v-r8", command: "get_config", args: {} }),
          }),
        ),
      ),
    );
    note("R9", ...apply("R9", await helloObservation(host, srvPort, origin, setCookie, started.generation)));
    let rotated = null;
    try {
      rotated = await cdpInvoke("reset_lan_control_access_code");
    } catch (e) {
      console.error(`重置访问码失败：${String(e.message).split("\n")[0]}`);
    }
    note(
      "R10",
      ...apply(
        "R10",
        rotated === null
          ? { status: 0 }
          : OBS.status(await request(host, srvPort, { method: "GET", path: EVENTS_PATH, headers: authed })),
      ),
    );
    const stopped = await cdpInvoke("set_lan_control_options", {
      options: { enabled: false, port: original.port || srvPort, interface_id: original.interface_id ?? "" },
    });
    const err = await connectPort(host, srvPort);
    note("R11", ...apply("R11", err ? OBS.refused(err) : { connected: true, code: "" }));
    console.log(`（关停回话 phase=${stopped.phase}）`);
  } catch (e) {
    console.error(`脚本自身出错：${String(e && e.stack ? e.stack : e)}`);
    return 3;
  } finally {
    try {
      const back = await restoreOriginal();
      const phase = back && back.phase;
      // ✓ 判据：只有相位落在预期档才报「已恢复」，意外态必须点名「需人工核对」——
      //   无条件报成功会让用户以为配置已还原而不去核对。
      const expected = original.enabled
        ? phase === "running"
        : phase === "stopped" || phase === "failed";
      if (expected) {
        console.log(`已恢复开关：enabled=${Boolean(original.enabled)} port=${original.port} interface_id="${original.interface_id ?? ""}" phase=${phase}`);
      } else {
        console.error(`恢复相位意外：phase=${phase}（期望 ${original.enabled ? "running" : "stopped/failed"}）⇒ 需人工核对设置页`);
      }
    } catch (e) {
      console.error(`恢复开关失败（需人工核对设置页）：${String(e.message).split("\n")[0]}`);
    }
    await restoreCode();
  }
  return report(findings);
}

/** 事件流首帧：只读够一帧就断连（长连接不该由验收脚本占着名额）。 */
function helloObservation(host, port, origin, cookie, statusGeneration) {
  return new Promise((resolve) => {
    const req = http.request(
      { host, port, path: EVENTS_PATH, method: "GET", headers: { Host: `${host}:${port}`, Cookie: cookie, Origin: origin }, timeout: 8000 },
      (res) => {
        let buf = "";
        res.setEncoding("utf8");
        res.on("data", (chunk) => {
          buf += chunk;
          const cut = buf.indexOf("\n\n");
          if (cut >= 0) {
            res.destroy();
            resolve(OBS.hello(buf.slice(0, cut), statusGeneration));
          }
        });
        res.on("close", () => resolve(OBS.hello(buf, statusGeneration)));
        res.on("end", () => resolve(OBS.hello(buf, statusGeneration)));
      },
    );
    req.on("error", () => resolve(OBS.hello("", statusGeneration)));
    req.end();
  });
}

function apply(id, obs) {
  const c = CHECKS.find((x) => x.id === id);
  if (!c) throw new Error(`未登记的断言类 ${id}`);
  const r = c.assert(obs);
  return [r.ok, r.got];
}

function report(findings) {
  const bad = findings.filter((f) => !f.ok).length;
  console.log(`[verify-lan-routes] ${findings.length} 条判定，红 ${bad} 条`);
  return bad === 0 ? 0 : 1;
}

// ── selftest：同批评据函数的可证伪性 ─────────────────────────

/**
 * ✓ 判据：每条断言至少一条反向样本（把状态码 / Cookie 串 / 键集合 / generation 改坏），
 *   且反向样本必须被**生产断言函数**判红——本函数只比对 `want` 声明，✗ 不另写判定逻辑。
 * 依据：删掉一条断言时 `CHECKS` 会少一类、`EXPECTED_IDS` 不变 ⇒ 双向对账转红；
 *   把断言写松（恒真）时反向样本转绿 ⇒ 同样转红。两种失效形态都有钉子。
 */
function runSelftest() {
  let fail = 0;
  const ids = CHECKS.map((c) => c.id);
  const missing = EXPECTED_IDS.filter((id) => !ids.includes(id));
  const extra = ids.filter((id) => !EXPECTED_IDS.includes(id));
  if (missing.length || extra.length) {
    console.log(`ANCHOR MISS 类清单不符：缺 ${JSON.stringify(missing)} 多 ${JSON.stringify(extra)}`);
    fail = 1;
  }
  for (const c of CHECKS) {
    const good = c.samples.filter((s) => s.want);
    const bad = c.samples.filter((s) => !s.want);
    if (!good.length || !bad.length) {
      console.log(`ANCHOR MISS ${c.id}：样本不成对（绿 ${good.length} 红 ${bad.length}）`);
      fail = 1;
      continue;
    }
    const misses = [];
    for (const s of c.samples) {
      const r = c.assert(s.obs);
      if (r.ok !== s.want) misses.push(`${s.want ? "绿" : "红"}样本判成 ${r.ok ? "绿" : "红"}（${r.got}）`);
    }
    if (misses.length) {
      console.log(`ANCHOR MISS ${c.id}：${JSON.stringify(misses)}`);
      fail = 1;
    } else {
      console.log(`OK ${c.id}：绿 ${good.length} 红 ${bad.length}（反向样本全部被生产断言判红）`);
    }
  }
  console.log(fail === 0 ? `[verify-lan-routes] selftest：通过（${CHECKS.length} 类）` : "[verify-lan-routes] selftest：不通过");
  return fail;
}

const flag = process.argv[2];
if (flag === "--selftest") process.exit(runSelftest());
if (flag && flag !== undefined) {
  console.error(`未知参数 ${flag}；可用：--selftest`);
  process.exit(3);
}
// ✓ 判据：`runLive()` 的 Promise 必须同时接 `.then` 与 `.catch`——漏 `.catch` 时 Node 对未处理
//   reject 按默认码 1 退出，与「有断言红」撞码，读报告的人会把它当成某条腿判红。
// 依据：`return 3` 只兜内层 try 块，`report()` 汇总与 then 腿都在它之外，那两处抛的错直接 reject。
// 位置：退出码档的唯一口径在本文件头那张表，✗ 不得在别处再抄一份分档清单。
runLive()
  .then((code) => process.exit(code))
  .catch((e) => {
    console.error(`未预期 reject（没走 report()，判定条数不可信）：${String(e && e.stack ? e.stack : e)}`);
    process.exit(4);
  });
