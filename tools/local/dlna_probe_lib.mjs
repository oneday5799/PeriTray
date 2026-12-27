// 共用件：DLNA 投播接收的**外部控制点视角**观测原语（SSDP 组播 + 裸 HTTP）。
// 职责：三支 `dlna_*.mjs` 探针共享同一套「发搜索 / 收应答 / 取 HTTP / 判 XML 良构 / 记账退出码」，
//       ✗ 每支各写一份 = 三条探针各按各的口径判绿，同一台设备可以一边过一边红。
// 依赖：仅 Node 标准库（`node:dgram` / `node:http` / `node:net`）。
// ⚠ 本文件**不是闸门**（不进 pre-commit / CI），跑法见各探针头。
//
// ✓ 判据：协议常量在本文件**独立复述一份**，✗ 不得从生产侧读取或生成。
// 依据：探针的角色是外部控制点，与生产代码共享常量时「生产把 URN 写错」会连探针一起变绿——
//   那正是探针唯一存在的理由被抹掉。复述代价（改协议要两处动）由本行判据点名。
// 位置：生产侧取值口径在 `src-tauri/src/dlna/ssdp.rs` 与 `scpd.rs` 的常量，本文件是探针侧口径。
import dgram from "node:dgram";
import http from "node:http";

// ── 协议常量（探针侧独立口径）──────────────────────────────

export const SSDP_ADDR = "239.255.255.250";
export const SSDP_PORT = 1900;
export const ST_ROOTDEVICE = "upnp:rootdevice";
export const DEV_DMR = "urn:schemas-upnp-org:device:MediaRenderer:1";
export const SVC_AVT = "urn:schemas-upnp-org:service:AVTransport:1";
export const SVC_RCS = "urn:schemas-upnp-org:service:RenderingControl:1";
export const SVC_CMS = "urn:schemas-upnp-org:service:ConnectionManager:1";
/// 产品署名：只进协议头，✗ 探针不得按界面上的设备名（用户可改、随语言变）定位被测机。
export const SERVER_MARK = "PeriTray/";
/// DLNA 档：命名空间串与 `X_DLNADOC` 元素名（真机侧「设备列表里看得见」的过滤键）。
export const DLNA_DOC_NS = "urn:schemas-dlna-org:device-1-0";
export const DLNA_DOC_ELEMENT = "X_DLNADOC";

/** 六条搜索目标里除 UDN 自身以外的五条（UDN 那条要先从应答里解出来才能发）。 */
export function fixedTargets() {
  return [ST_ROOTDEVICE, DEV_DMR, SVC_AVT, SVC_RCS, SVC_CMS];
}

/** 判据：USN 的规范形态是 `<UDN>::<ST>`，只有 UDN 自身那条不带 `::`。 */
// ── SSDP 搜索 ────────────────────────────────────────────

/**
 * 对 `targets` 各发一条 M-SEARCH，收 `waitMs` 毫秒的应答。
 * ✓ 只发 `M-SEARCH`，✗ 不得发 `NOTIFY`：通告是设备的权利，探针冒充设备会把真设备的
 *   USN 记录顶掉，控制点侧看到的是被污染的缓存。
 * 位置：组播发送与应答解析只在本函数，三支探针共用。
 */
export function search(targets, { waitMs = 2500, host = null } = {}) {
  return new Promise((resolve, reject) => {
    const sock = dgram.createSocket({ type: "udp4", reuseAddr: true });
    const rows = [];
    const seen = new Set();
    const frame = (st) =>
      `M-SEARCH * HTTP/1.1\r\nHOST: ${SSDP_ADDR}:${SSDP_PORT}\r\nMAN: "ssdp:discover"\r\n` +
      `ST: ${st}\r\nMX: 1\r\n\r\n`;
    sock.on("message", (msg, rinfo) => {
      const text = msg.toString("latin1");
      const headers = parseHeadBlock(text);
      if (!headers) return;
      const key = `${rinfo.address}|${headers.usn}|${headers.st}|${headers.location}`;
      if (seen.has(key)) return;
      seen.add(key);
      rows.push({ from: rinfo.address, port: rinfo.port, headers, raw: text });
    });
    sock.on("error", reject);
    sock.bind(0, host, () => {
      try {
        sock.setMulticastTTL(2);
        // ✓ 组播出口按 `null` 交给系统选：写死网卡名 / 本机 IP 会让脚本换机器即失效。
        if (host) sock.setMulticastInterface(host);
      } catch {
        // 多网卡机器上组播选项可能部分不被接受；发得出去就继续判，判红由应答数兜。
      }
      for (const st of targets) {
        const buf = Buffer.from(frame(st), "latin1");
        sock.send(buf, 0, buf.length, SSDP_PORT, SSDP_ADDR, () => {});
      }
      setTimeout(() => {
        sock.close();
        resolve(rows);
      }, waitMs);
    });
  });
}

/** 把一段头部区（`HTTP/1.1 200 OK` 之后的行）摊成小写键表；非 HTTP 帧回 `null`。 */
export function parseHeadBlock(text) {
  const lines = text.split(/\r?\n/);
  if (!/^HTTP\/1\.[01]/i.test(lines[0] || "")) return null;
  const out = { __status: lines[0] };
  for (const line of lines.slice(1)) {
    if (!line.trim()) break;
    const i = line.indexOf(":");
    if (i < 1) continue;
    const k = line.slice(0, i).trim().toLowerCase();
    const v = line.slice(i + 1).trim();
    out[k] = out[k] === undefined ? v : `${out[k]} , ${v}`;
  }
  return out;
}

// ── 裸 HTTP ──────────────────────────────────────────────

/**
 * 发一个 HTTP 请求并读完整响应体。
 * ✓ 走 `node:http` 而不是 `fetch`：`fetch` 会把非 2xx 变成需要额外判分支的 reject，
 *   而 SOAP 故障腿的判据要的正是「500 + 可读 Fault 体」这一对。
 */
export function request(method, url, { headers = {}, body = null, timeoutMs = 4000 } = {}) {
  return new Promise((resolve, reject) => {
    const u = new URL(url);
    const req = http.request(
      {
        method,
        hostname: u.hostname,
        port: u.port || 80,
        path: `${u.pathname}${u.search}`,
        headers,
        timeout: timeoutMs,
      },
      (res) => {
        const chunks = [];
        res.on("data", (c) => chunks.push(c));
        res.on("end", () =>
          resolve({
            status: res.statusCode,
            headers: res.headers,
            text: Buffer.concat(chunks).toString("utf8"),
          }),
        );
      },
    );
    req.on("timeout", () => req.destroy(new Error(`超时 ${timeoutMs}ms`)));
    req.on("error", reject);
    if (body) req.write(body);
    req.end();
  });
}

// ── XML 良构（等价生产侧 roxmltree 的角色）───────────────────

const TAG_RE = /<(\/?)([A-Za-z_][\w.:-]*)((?:"[^"]*"|'[^']*'|[^'"<>])*)(\/?)>/g;

/**
 * 判 XML 良构：标签必须配对、属性引号必须闭合、声明必须在场。
 * ✓ 只做「能不能被解析」这一层，✗ 不得在此判业务字段——字段判据各探针自己写。
 * 依据：生产侧 `scpd` 与 `soap` 都过 `roxmltree`；一个未闭合标签在 Rust 侧是错误、
 *   在浏览器控制点侧是整台设备被丢弃，探针必须能在真机前抓到同一件事。
 */
export function checkWellFormed(xml) {
  const stack = [];
  if (!xml.trimStart().startsWith("<?xml")) return { ok: false, why: "缺 XML 声明" };
  TAG_RE.lastIndex = 0;
  let m;
  let touched = 0;
  while ((m = TAG_RE.exec(xml))) {
    touched += 1;
    const [, closing, name, attrs, selfClose] = m;
    if (/<[A-Za-z_][\w.:-]*[^>]*["'][^>]*$/.test(m[0])) return { ok: false, why: `属性引号未闭合：${name}` };
    if (attrs && (attrs.match(/"/g) || []).length % 2 !== 0) {
      return { ok: false, why: `属性引号不成对：${name}` };
    }
    if (closing) {
      const top = stack.pop();
      if (top !== name) return { ok: false, why: `标签错配：期望 </${top}>，实得 </${name}>` };
    } else if (!selfClose) {
      stack.push(name);
    }
  }
  if (touched === 0) return { ok: false, why: "一个标签都没解析出来" };
  if (stack.length) return { ok: false, why: `未闭合标签：${stack.join(" > ")}` };
  return { ok: true, why: "" };
}

/** 取 `<tag>值</tag>` 的第一个值（只服务探针断言，✗ 不当解析器用）。 */
export function pickTag(xml, tag) {
  const re = new RegExp(`<${tag}[^>]*>([\\s\\S]*?)</${tag}>`, "i");
  const m = re.exec(xml);
  return m ? m[1].trim() : null;
}


