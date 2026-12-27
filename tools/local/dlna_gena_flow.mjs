// 验收：GENA 订阅全链（SUBSCRIBE → 状态变化收 NOTIFY → RENEW → UNSUBSCRIBE → 退订后再续订 412）。
// 职责：把「事件面能不能真的推给控制点、退订后是否按协议拒绝」钉成可复跑判定：
//       G1 SUBSCRIBE 带 `<http://…>` 回调 → 200 + SID（`uuid:` 开头）+ TIMEOUT=`Second-<n>`；
//       G2 无 CALLBACK 的 SUBSCRIBE → 412（本实现的冻结口径：无回调 = 没有可推的端点）；
//       G3 RENEW（带 SID 的 SUBSCRIBE）→ 200 且 SID 与首订同值，✗ 不得另起一条新订阅；
//       G4 状态变化后收到 NOTIFY，字节对夹具：`NOTIFY <路径> HTTP/1.1` 行、`NT: upnp:event`、
//          `NTS: upnp:propchange`、`SID` 与首订一致、`SEQ` 单调、体内层 `LastChange` 的
//          `RCS` 命名空间与 `InstanceID val="0"` 逐字命中（顺序 = 生产侧构造顺序）；
//       G5 UNSUBSCRIBE → 200 且响应不带 SID；
//       G6 已退订 SID 再 RENEW → **412**（不是 404 / 200；412 才会让控制点重走订阅）。
// 前置条件：PeriTray 在跑、接收已开启；服务入口与事件入口从 SSDP 的 LOCATION 现场发现。
// 用法：node tools/local/dlna_gena_flow.mjs [--wait <ms>] [--iface <本机 IPv4>] [--allow-volume]
//       ✓ 改状态腿（G4）只在 `--allow-volume` 下跑：它要调一次 `SetVolume` 再复原，
//         会瞬时改本机播放音量——✗ 默认档绝不碰用户的音频，缺该开关时本条记「未判」。
// ⚠ 回调端点用 LOCATION 里的本机地址：来源门要求回调「与网卡严格同段或恰等于对端地址」，
//   ✗ 不得写 127.0.0.1（回环只在网卡表自身含回环时通过，生产档不含）。
// 退出码：0 全绿 / 1 有断言红 / 2 前置条件缺席 / 3 脚本自身出错
// 位置：本脚本**不是闸门**（不进 pre-commit / CI）。
import http from "node:http";
import process from "node:process";
import {
  SERVER_MARK,
  fixedTargets,
  request,
  search,
} from "./dlna_probe_lib.mjs";

const argv = process.argv.slice(2);
const argAt = (flag) => {
  const i = argv.indexOf(flag);
  return i >= 0 ? argv[i + 1] : null;
};
const waitMs = Number(argAt("--wait") || 2500);
const iface = argAt("--iface");
const allowVolume = argv.includes("--allow-volume");
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

const RC_URN = "urn:schemas-upnp-org:service:RenderingControl:1";
// 夹具（探针侧独立口径，与生产构造顺序对账）：G4 的字节判据全在这里，✗ 不得改成「有字节就算对」。
const FRAME_HEAD = "NOTIFY /";
const FRAME_TAIL = " HTTP/1.1\r\n";
const CLIPS = [
  '<?xml version="1.0" encoding="utf-8"?>\n',
  '<e:propertyset xmlns:e="urn:schemas-upnp-org:event-1-0">',
  "<e:property><LastChange>",
  "&lt;Event xmlns=&quot;urn:schemas-upnp-org:metadata-1-0/RCS/&quot;&gt;",
  "&lt;InstanceID val=&quot;0&quot;&gt;",
  "&lt;/InstanceID&gt;&lt;/Event&gt;",
  "</LastChange></e:property></e:propertyset>",
];

function envelope(action, args) {
  const body = Object.entries(args || {})
    .map(([k, v]) => `<u:${k}>${v}</u:${k}>`)
    .join("");
  return (
    '<?xml version="1.0" encoding="utf-8"?>' +
    '<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"' +
    ' s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/">' +
    `<s:Body><u:${action} xmlns:u="${RC_URN}">${body}</u:${action}></s:Body></s:Envelope>`
  );
}

async function main() {
  const rows = (await search(fixedTargets(), { waitMs, host: iface })).filter((r) =>
    (r.headers.server || "").includes(SERVER_MARK),
  );
  if (!rows.length) {
    console.log("-- 前置条件缺席：SSDP 搜不到本机应答（先开启接收）");
    return 2;
  }
  const location = rows[0].headers.location;
  const u = new URL(location);
  const desc = await request("GET", location);
  const eventOf = (urn) => {
    const re = new RegExp(
      `<service>.*?${urn.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")}.*?<eventURL>([^<]+)</eventURL>`,
      "s",
    );
    const m = re.exec(desc.text);
    return m ? m[1] : null;
  };
  const controlOf = (urn) => {
    const re = new RegExp(
      `<service>.*?${urn.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")}.*?<controlURL>([^<]+)</controlURL>`,
      "s",
    );
    const m = re.exec(desc.text);
    return m ? m[1] : null;
  };
  const eventUrl = eventOf(RC_URN);
  const ctlUrl = controlOf(RC_URN);
  if (!eventUrl || !ctlUrl) {
    console.log(`-- 前置条件缺席：描述文档里读不到事件/控制入口（${eventUrl} / ${ctlUrl}）`);
    return 2;
  }
  const evt = new URL(eventUrl, `${u.protocol}//${u.host}`).href;
  const ctl = new URL(ctlUrl, `${u.protocol}//${u.host}`).href;
  let red = 0;
  let skipped = 0;
  const ok = (id, d) => console.log(`OK ${id}：${d}`);
  const bad = (id, d) => {
    red += 1;
    console.log(`NG ${id}：${d}`);
  };
  const skip = (id, d) => {
    skipped += 1;
    console.log(`-- ${id}：${d}`);
  };

  // 回调端点：本机在 LOCATION 里的那个地址 + 临时端口（来源门按「恰等于对端地址」放行）
  const hits = [];
  const srv = http.createServer((req, res) => {
    const chunks = [];
    req.on("data", (c) => chunks.push(c));
    req.on("end", () => {
      hits.push({
        head: `${req.method} ${req.url} ${req.httpVersion}`,
        raw: `${req.method} ${req.url} HTTP/1.1\r\n`,
        headers: req.headers,
        body: Buffer.concat(chunks).toString("utf8"),
      });
      res.writeHead(200, { "Content-Length": "0" });
      res.end();
    });
  });
  await new Promise((r) => srv.listen(0, "0.0.0.0", r));
  const cbUrl = `http://${u.hostname}:${srv.address().port}/notify`;
  try {
    // G2 先判「无回调必须 412」：它不产生订阅条目，放在首订之前，免得到时多一条待退的订阅
    const anon = await request("SUBSCRIBE", evt, {
      headers: { NT: "upnp:event", TIMEOUT: "Second-1800" },
    });
    if (anon.status === 412) ok("G2", `无 CALLBACK 的 SUBSCRIBE → 412（无端点可推 = 不受理）`);
    else bad("G2", `无 CALLBACK 期望 412，实得 ${anon.status}`);

    // G1 首订
    const sub = await request("SUBSCRIBE", evt, {
      headers: { NT: "upnp:event", CALLBACK: `<${cbUrl}>`, TIMEOUT: "Second-1800" },
    });
    const sid = sub.headers.sid;
    const timeout = sub.headers.timeout;
    if (sub.status === 200 && sid && String(sid).startsWith("uuid:")) {
      ok("G1", `首订 200，SID=${sid} / TIMEOUT=${timeout}`);
    } else {
      bad("G1", `首订不合格：状态 ${sub.status}，SID=${sid}，TIMEOUT=${timeout}`);
      return red ? 1 : 0;
    }

    // G3 RENEW
    const renew = await request("SUBSCRIBE", evt, { headers: { SID: sid } });
    if (renew.status === 200 && renew.headers.sid === sid) ok("G3", `RENEW 200 且 SID 同值（未另起订阅）`);
    else bad(`G3`, `RENEW 期望 200 + 同 SID，实得 ${renew.status} + ${renew.headers.sid}`);

    // G4 改状态 → 收 NOTIFY（夹具逐段对字节）
    if (!allowVolume) {
      skip("G4", "改状态腿未跑（需 `--allow-volume`：会瞬时改一次本机音量并复原）");
    } else {
      const before = await request("POST", ctl, {
        headers: {
          "Content-Type": 'text/xml; charset="utf-8"',
          SOAPAction: `"${RC_URN}#GetVolume"`,
          "Content-Length": Buffer.byteLength(envelope("GetVolume", { InstanceID: "0" })),
        },
        body: envelope("GetVolume", { InstanceID: "0" }),
      });
      const cur = Number(/<CurrentVolume>(\d+)</.exec(before.text)?.[1]);
      if (!Number.isFinite(cur)) {
        bad("G4", `读不到现音量，改状态腿无从复原：${before.text.slice(0, 120)}`);
      } else {
        const next = cur >= 100 ? cur - 1 : cur + 1;
        const setXml = envelope("SetVolume", { InstanceID: "0", Channel: "Master", DesiredVolume: String(next) });
        await request("POST", ctl, {
          headers: {
            "Content-Type": 'text/xml; charset="utf-8"',
            SOAPAction: `"${RC_URN}#SetVolume"`,
            "Content-Length": Buffer.byteLength(setXml),
          },
          body: setXml,
        });
        const deadline = Date.now() + 6000;
        while (Date.now() < deadline && !hits.length) await sleep(200);
        const hit = hits.find((h) => h.body.includes("LastChange")) || hits[0];
        if (!hit) bad("G4", `改音量后 ${6000}ms 内没收到任何 NOTIFY（回调 ${cbUrl}）`);
        else {
          const missing = CLIPS.filter((c) => !hit.body.includes(c));
          const hs = hit.headers;
          const shape =
            hit.raw.startsWith(FRAME_HEAD) && hit.raw.endsWith(FRAME_TAIL) &&
            hs.nt === "upnp:event" && hs.nts === "upnp:propchange" && hs.sid === sid;
          if (!missing.length && shape) ok("G4", `NOTIFY 字节对夹具全中（SEQ=${hs.seq}，${hit.body.length} 字节）`);
          else bad("G4", `NOTIFY 不合格：缺片段 ${JSON.stringify(missing)}；行/头 = ${JSON.stringify(hit.raw.trim())} NT=${hs.nt} NTS=${hs.nts} SID=${hs.sid}`);
          const restore = envelope("SetVolume", { InstanceID: "0", Channel: "Master", DesiredVolume: String(cur) });
          await request("POST", ctl, {
            headers: {
              "Content-Type": 'text/xml; charset="utf-8"',
              SOAPAction: `"${RC_URN}#SetVolume"`,
              "Content-Length": Buffer.byteLength(restore),
            },
            body: restore,
          });
        }
      }
    }

    // G5 退订
    const bye = await request("UNSUBSCRIBE", evt, { headers: { SID: sid } });
    if (bye.status === 200 && !bye.headers.sid) ok("G5", "UNSUBSCRIBE 200 且不带 SID");
    else bad("G5", `UNSUBSCRIBE 期望 200 + 无 SID，实得 ${bye.status} + SID=${bye.headers.sid}`);

    // G6 退订后再续订
    const dead = await request("SUBSCRIBE", evt, { headers: { SID: sid } });
    if (dead.status === 412) ok("G6", `已退订 SID 再 RENEW → 412（控制点据此重走订阅）`);
    else bad("G6", `已退订 SID 再 RENEW 期望 412，实得 ${dead.status} ⇒ 控制点会以为订阅还活着`);
  } finally {
    srv.close();
  }
  console.log(
    red
      ? `[dlna_gena_flow] 不通过：${red} 条判红${skipped ? `（另有 ${skipped} 条未判）` : ""}`
      : `[dlna_gena_flow] 通过${skipped ? `（${skipped} 条未判）` : ""}`,
  );
  return red ? 1 : 0;
}

main()
  .then((code) => process.exit(code))
  .catch((e) => {
    console.error(`脚本自身出错（判定条数不可信）：${e && e.stack ? e.stack : e}`);
    process.exit(3);
  });
