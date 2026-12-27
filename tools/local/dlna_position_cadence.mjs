// 验收：AVT 位置事件节拍实测（手机投播页「歌词/进度几秒一跳」的服务端真值腿）。
// 职责：把「PLAYING 期间设备必须按 ~1s 推 RelTime/AbsTime」钉成可复跑判定：
//       C1 订阅 AVT 后，观测窗内至少收到 8 条含 RelTime 的 NOTIFY；
//       C2 相邻间隔中位数 ≤ 1300ms、最大值 ≤ 2200ms
//          （判据源 events.rs::POSITION_INTERVAL_MS=1000，容差 = 半个 500ms tick + 调度余量）；
//       C3 RelTime 单调不减，且总推进秒数 ≥ 事件数 − 3（水位被钉死反复重推 = 红）。
// 播放态：队列表在放（PlayStatus=PLAYING）就直接观测，✗ 不打断用户；空闲才注入本地
//       静音 wav（--wav，默认 _out/tone60.wav）走一趟，收束必 Stop + UNSUBSCRIBE 复原。
// 用法：node tools/local/dlna_position_cadence.mjs [--secs 15] [--wav <路径>] [--iface <本机 IPv4>]
// 前置条件：PeriTray 在跑且投播接收已开启；入口地址由 SSDP 现场发现。
// 退出码：0 全绿 / 1 有断言红 / 2 前置条件缺席 / 3 脚本自身出错
// 位置：本脚本**不是闸门**（不进 pre-commit / CI）。
import http from "node:http";
import path from "node:path";
import process from "node:process";
import {
  SERVER_MARK,
  SVC_AVT,
  fixedTargets,
  request,
  search,
} from "./dlna_probe_lib.mjs";

const argv = process.argv.slice(2);
const argAt = (flag) => {
  const i = argv.indexOf(flag);
  return i >= 0 ? argv[i + 1] : null;
};
const SECS = Number(argAt("--secs") || "15");
const iface = argAt("--iface");
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

function avtEnvelope(action, args) {
  const body = Object.entries(args || {})
    .map(([k, v]) => `<u:${k}>${v}</u:${k}>`)
    .join("");
  return (
    '<?xml version="1.0" encoding="utf-8"?>' +
    '<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"' +
    ' s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/">' +
    `<s:Body><u:${action} xmlns:u="${SVC_AVT}">${body}</u:${action}></s:Body></s:Envelope>`
  );
}

function escAttr(s) {
  return s
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;");
}

// RelTime val="H:M:S"（生产侧事件名口径见 events.rs::POSITION_VARS）
// ⚠ 嵌套层 LastChange 在报文里是 XML 转义形态（val=&quot;…&quot;），先归一再匹配。
function relSec(xml) {
  const un = xml.replace(/&quot;/g, '"');
  const m = /RelTime val="(\d+):(\d+):(\d+)"/.exec(un);
  return m ? Number(m[1]) * 3600 + Number(m[2]) * 60 + Number(m[3]) : null;
}

async function main() {
  const rows = (await search(fixedTargets(), { waitMs: 2500, host: iface })).filter((r) =>
    (r.headers.server || "").includes(SERVER_MARK),
  );
  if (!rows.length) {
    console.log("-- 前置条件缺席：SSDP 搜不到本机应答（先开启投播接收）");
    return 2;
  }
  const u = new URL(rows[0].headers.location);
  const desc = await request("GET", rows[0].headers.location);
  const re = (urn) =>
    new RegExp(
      `<service>.*?${urn.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")}.*?<eventSubURL>([^<]+)</eventSubURL>`,
      "s",
    );
  const reCtl = new RegExp(
    `<service>.*?${SVC_AVT.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")}.*?<controlURL>([^<]+)</controlURL>`,
    "s",
  );
  const evt = new URL((re(SVC_AVT).exec(desc.text) || [])[1] || "", u).href;
  const ctl = new URL((reCtl.exec(desc.text) || [])[1] || "", u).href;
  if (!re(SVC_AVT).test(desc.text) || !reCtl.test(desc.text)) {
    console.log("-- 前置条件缺席：描述文档里没有 AVT 入口");
    return 2;
  }
  const soap = (action, args) =>
    request("POST", ctl, {
      headers: {
        "Content-Type": 'text/xml; charset="utf-8"',
        SOAPACTION: `"urn:schemas-upnp-org:service:AVTransport:1#${action}"`,
      },
      body: avtEnvelope(action, args),
    });

  const info = await soap("GetTransportInfo", { InstanceID: 0 });
  const state = (/CurrentTransportState>([^<]*)/.exec(info.text) || [])[1] || "";
  const playing = state === "PLAYING" || state === "TRANSITIONING";

  const hits = [];
  const srv = http.createServer((req, res) => {
    const chunks = [];
    req.on("data", (c) => chunks.push(c));
    req.on("end", () => {
      hits.push({ at: Date.now(), body: Buffer.concat(chunks).toString("utf8") });
      res.writeHead(200, { "Content-Length": "0" });
      res.end();
    });
  });
  await new Promise((r) => srv.listen(0, "0.0.0.0", r));
  const cb = `http://${u.hostname}:${srv.address().port}/notify`;
  const sub = await request("SUBSCRIBE", evt, {
    headers: { NT: "upnp:event", CALLBACK: `<${cb}>`, TIMEOUT: "Second-1800" },
  });
  const sid = sub.headers.sid;
  if (sub.status !== 200 || !sid) {
    console.log(`-- 前置条件缺席：SUBSCRIBE 失败（${sub.status}）`);
    srv.close();
    return 2;
  }

  let injected = false;
  try {
    if (!playing) {
      const wav = path.resolve(argAt("--wav") || "_out/tone60.wav");
      const uri = "file:///" + wav.replace(/\\/g, "/");
      const didl = escAttr(
        `<DIDL-Lite xmlns="urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/">` +
          `<item id="0" parentID="0" restricted="1"><dc:title>节拍量测</dc:title>` +
          `<res protocolInfo="*:${uri}">x</res></item></DIDL-Lite>`,
      );
      const set = await soap("SetAVTransportURI", {
        InstanceID: 0,
        CurrentURI: uri,
        CurrentURIMetaData: didl,
      });
      const play = await soap("Play", { InstanceID: 0, TransportSettings: "" });
      if (set.status !== 200 || play.status !== 200) {
        console.log(`-- 前置条件缺席：注入失败（Set ${set.status} / Play ${play.status}）`);
        return 2;
      }
      injected = true;
      await sleep(1200);
    }
    hits.length = 0;
    await sleep(SECS * 1000);
  } finally {
    if (injected) await soap("Stop", { InstanceID: 0 }).catch(() => {});
    await request("UNSUBSCRIBE", evt, { headers: { SID: sid } }).catch(() => {});
    srv.close();
  }

  const rel = hits
    .map((h) => ({ at: h.at, sec: relSec(h.body) }))
    .filter((h) => h.sec !== null);
  let red = 0;
  const ok = (id, d) => console.log(`OK ${id}：${d}`);
  const bad = (id, d) => {
    red += 1;
    console.log(`NG ${id}：${d}`);
  };
  if (!playing) console.log(`-- 观测窗：注入静音 wav（已 Stop 复原）`);
  else console.log(`-- 观测窗：队列原生 PLAYING（未动播放）`);
  if (rel.length < 8) bad("C1", `${SECS}s 内仅 ${rel.length} 条 RelTime 事件（含无事件=位置专轨断了）`);
  else ok("C1", `${rel.length} 条 RelTime 事件`);
  const gaps = rel.slice(1).map((h, i) => h.at - rel[i].at);
  if (gaps.length) {
    const sorted = [...gaps].sort((a, b) => a - b);
    const med = sorted[Math.floor(sorted.length / 2)];
    const max = Math.max(...gaps);
    if (med <= 1300 && max <= 2200) ok("C2", `间隔中位 ${med}ms / 最大 ${max}ms`);
    else bad("C2", `间隔中位 ${med}ms / 最大 ${max}ms（判据 ≤1300/≤2200）`);
  } else if (rel.length > 0) bad("C2", "只有一条事件，算不出间隔");
  const sec = rel.map((h) => h.sec);
  const mono = sec.every((v, i) => i === 0 || v >= sec[i - 1]);
  const advance = sec.length ? sec[sec.length - 1] - sec[0] : 0;
  if (!sec.length) bad("C3", "无 RelTime 可判");
  else if (mono && advance >= sec.length - 3) ok("C3", `RelTime 单调且推进 ${advance}s（${sec.join("→")}）`);
  else bad("C3", `单调=${mono} 推进=${advance}s 序列 ${sec.join("→")}`);
  console.log(red ? `[cadence] ${red} 条红` : "[cadence] 全绿");
  return red ? 1 : 0;
}

main().then(
  (code) => process.exit(code),
  (e) => {
    console.error("[cadence] 脚本自身出错：", e);
    process.exit(3);
  },
);
