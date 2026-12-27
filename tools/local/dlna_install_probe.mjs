#!/usr/bin/env node
// 真机验收探针：mpv 快速安装按钮与状态行的 CDP 观测器。
// 用法：node dlna_install_probe.mjs [--click] [--secs N] [--every MS]
//   默认只观测：连接 dev 实例设置页，每 --every 毫秒采样一次按钮显隐/禁用与 mpv 状态行
//   文本，直到 --secs 超时或连续 20 拍无变化后收束打印事件序列。
//   --click 先点一次「快速安装」按钮（找不到可见按钮即退出非零）。
// 依赖：dev 实例以 CDP 端口注入启动（9222）；Node 22+ 内置 WebSocket。
// 定位口径：按 target URL 含 settings.html 选页面，✗ 不得按窗口标题（界面翻译即失效）。
import http from "node:http";

const argv = process.argv.slice(2);
const getFlag = (name, dflt) => {
  const i = argv.indexOf(name);
  return i >= 0 ? argv[i + 1] : dflt;
};
const CLICK = argv.includes("--click");
const SECS = Number(getFlag("--secs", "90"));
const EVERY = Number(getFlag("--every", "200"));

function httpGetJson(url) {
  return new Promise((resolve, reject) => {
    http.get(url, (res) => {
      let d = "";
      res.on("data", (c) => (d += c));
      res.on("end", () => { try { resolve(JSON.parse(d)); } catch (e) { reject(e); } });
    }).on("error", reject);
  });
}

const targets = await httpGetJson("http://127.0.0.1:9222/json");
const page = targets.find((x) => x.type === "page" && (x.url || "").includes("settings.html"));
if (!page) {
  console.error("[probe] 找不到设置页 target（dev 实例未起或 CDP 端口未注入）");
  process.exit(1);
}

const ws = new WebSocket(page.webSocketDebuggerUrl);
await new Promise((resolve, reject) => {
  ws.onopen = resolve;
  ws.onerror = (e) => reject(new Error("WebSocket 连接失败：" + (e.message || e.type)));
});
let nextId = 1;
const pending = new Map();
ws.onmessage = (ev) => {
  const msg = JSON.parse(ev.data);
  if (msg.id && pending.has(msg.id)) { pending.get(msg.id)(msg); pending.delete(msg.id); }
};
const send = (method, params = {}) =>
  new Promise((resolve) => {
    const i = nextId++;
    pending.set(i, resolve);
    ws.send(JSON.stringify({ id: i, method, params }));
  });

// 一次 Runtime.evaluate 拿全观测面：按钮态 + mpv 状态行（文案/红态）+ 页内安装会话位。
const SNAPSHOT = `(() => {
  const btn = document.getElementById("btn-dlna-install");
  const line = document.getElementById("dlna-mpv-status");
  const cs = (el) => el ? getComputedStyle(el).display : "absent";
  return JSON.stringify({
    btn: btn ? { display: cs(btn), disabled: !!btn.disabled, text: btn.textContent.trim() } : null,
    line: line ? { display: cs(line), bad: line.classList.contains("mpv-bad"), text: line.textContent.trim().replace(/\\s+/g, " ") } : null,
  });
})()`;

async function evalOnce(expr) {
  const r = await send("Runtime.evaluate", { expression: expr, returnByValue: true });
  if (r.error || r.result?.exceptionDetails) {
    throw new Error("求值失败：" + JSON.stringify(r.error || r.result.exceptionDetails).slice(0, 200));
  }
  return JSON.parse(r.result.value);
}

if (CLICK) {
  const s = await evalOnce(SNAPSHOT);
  if (!s.btn || s.btn.display === "none") {
    console.error("[probe] 安装按钮不可见（found 熄灭或页面未就绪），不点击");
    process.exit(2);
  }
  await evalOnce(`document.getElementById("btn-dlna-install").click(); "ok"`);
  console.log("[probe] 已点击");
}

const seq = [];
const t0 = Date.now();
let last = "";
let quiet = 0;
const deadline = t0 + SECS * 1000;
while (Date.now() < deadline) {
  const snap = await evalOnce(SNAPSHOT);
  const key = JSON.stringify(snap);
  if (key !== last) {
    seq.push({ t: Math.round((Date.now() - t0) / 10) / 100, snap });
    last = key;
    quiet = 0;
    const ln = snap.line && snap.line.display !== "none" ? snap.line.text : "—";
    console.log(`[probe] btn=${snap.btn ? snap.btn.display + (snap.btn.disabled ? "/禁用" : "") : "absent"} line=${ln}`);
  } else if (++quiet > 20 / (EVERY / 1000)) {
    break;
  }
  await new Promise((r) => setTimeout(r, EVERY));
}
// 采样节拍判据输出：相邻变化的时间差列表，供人核对 ~500ms 更新节奏与 pct 不倒退。
const gaps = seq.slice(1).map((x, i) => Math.round((x.t - seq[i].t) * 10) / 10);
console.log("[probe] 状态变化 " + seq.length + " 次，间隔(s): " + gaps.join(", "));
console.log("[probe] pct 序列: " + seq.map((x) => (x.snap.line?.text ?? "").match(/\d+/)?.[0] ?? "-").join("→"));
ws.close();
process.exit(seq.length > 1 ? 0 : 3);
