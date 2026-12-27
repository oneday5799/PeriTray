// 验收：SOAP 故障面（未声明动作 → HTTP 500 + 可读 UPnPError）。
// 职责：把「控制点调错动作时拿到的是协议错误还是哑巴响应」钉成判定，也是错误码族真机侧的证据腿：
//       F1 未声明动作 → **HTTP 500**（UDA 把控制错误编码在 500 的 Fault 里，✗ 不是 4xx 空体）；
//       F2 Fault 体含 `errorCode` 且为 `401`（Invalid Action），`errorDescription` 非空；
//       F3 声明过的只读动作（GetTransportSettings / GetVolume）→ 200 + 出参可读，
//          ⇒ 证明 F1/F2 的 500 不是「整条服务腿都打不通」；
//       F4 空 SOAPACTION 与错服务入口（把 AVT 动作打到 RC 入口）同属未声明档，必须同码；
//       F5 描述文档里声明过的 SCPD 地址逐个可取（✗ 声明了却 404 = 控制点解析动作表失败）。
// 前置条件：PeriTray 在跑且接收已开启；入口地址由 SSDP 的 LOCATION 现场发现。
// 用法：node tools/local/dlna_soap_fault.mjs [--wait <ms>] [--iface <本机 IPv4>]
// ⚠ 只读边界：F3 只调**读**动作，✗ 不得发 SetAVTransportURI / Play / Stop / SetVolume——
//   那些会动用户的播放，属真机清单第 1 条的人工验收面。
// 退出码：0 全绿 / 1 有断言红 / 2 前置条件缺席 / 3 脚本自身出错
// 位置：本脚本**不是闸门**（不进 pre-commit / CI）。
import process from "node:process";
import {
  SERVER_MARK,
  fixedTargets,
  pickTag,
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

const AVT_URN = "urn:schemas-upnp-org:service:AVTransport:1";
const RC_URN = "urn:schemas-upnp-org:service:RenderingControl:1";

/** 判据：SOAP 信封的命名空间与 `s:Envelope` 前缀必须规范，否则服务在解析阶段就拒，
 *  测到的是「信封不合法」而不是「动作未声明」这一档。 */
function envelope(serviceUrn, action, args) {
  const body = Object.entries(args || {})
    .map(([k, v]) => `<u:${k}>${v}</u:${k}>`)
    .join("");
  return (
    '<?xml version="1.0" encoding="utf-8"?>' +
    '<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"' +
    ' s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/">' +
    `<s:Body><u:${action} xmlns:u="${serviceUrn}">${body}</u:${action}></s:Body></s:Envelope>`
  );
}

function soapHeaders(serviceUrn, action, xml) {
  return {
    "Content-Type": 'text/xml; charset="utf-8"',
    SOAPAction: `"${serviceUrn}#${action}"`,
    "Content-Length": Buffer.byteLength(xml),
  };
}

async function main() {
  const rows = (await search(fixedTargets(), { waitMs, host: iface })).filter((r) =>
    (r.headers.server || "").includes(SERVER_MARK),
  );
  if (!rows.length) {
    console.log("-- 前置条件缺席：SSDP 搜不到本机应答（先开启接收）");
    return 2;
  }
  const location = rows[0].headers.location || "";
  const desc = await request("GET", location);
  const u = new URL(location);
  const base = `${u.protocol}//${u.host}`;
  let red = 0;
  const ok = (id, d) => console.log(`OK ${id}：${d}`);
  const bad = (id, d) => {
    red += 1;
    console.log(`NG ${id}：${d}`);
  };

  // F5 先取路径表：SCPD / 控制入口都从描述文档里读，✗ 不写死（改路径时探针必须跟着真机走）
  const controlOf = (urn) => {
    const re = new RegExp(
      `<service>.*?${urn.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")}.*?<controlURL>([^<]+)</controlURL>`,
      "s",
    );
    const m = re.exec(desc.text);
    return m ? m[1] : null;
  };
  const scpdOf = (urn) => {
    const re = new RegExp(
      `<service>.*?<SCPDURL>([^<]+)</SCPDURL>.*?${urn.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")}`,
      "s",
    );
    const m = re.exec(desc.text);
    return m ? m[1] : null;
  };
  const avtCtl = controlOf(AVT_URN);
  const rcCtl = controlOf(RC_URN);
  if (!avtCtl || !rcCtl) {
    bad("F5", `描述文档里读不到控制入口（avt=${avtCtl} rc=${rcCtl}）⇒ 后续判定无从下手`);
    return 1;
  }
  for (const urn of [AVT_URN, "urn:schemas-upnp-org:service:ConnectionManager:1"]) {
    const scpd = scpdOf(urn);
    if (!scpd) {
      bad("F5", `${urn} 无 SCPDURL`);
      continue;
    }
    const r = await request("GET", new URL(scpd, base).href);
    if (r.status === 200 && r.text.includes("<actionList>")) ok("F5", `SCPD ${scpd} 可取（${r.text.length} 字节）`);
    else bad("F5", `SCPD ${scpd} 不可用：状态 ${r.status}`);
  }

  // F1 / F2 未声明动作
  const ghost = envelope(AVT_URN, "PeriTrayProbeNoSuchAction", {});
  const g = await request("POST", new URL(avtCtl, base).href, {
    headers: soapHeaders(AVT_URN, "PeriTrayProbeNoSuchAction", ghost),
    body: ghost,
  });
  const code = pickTag(g.text, "errorCode");
  const descText = pickTag(g.text, "errorDescription");
  if (g.status === 500) ok("F1", `未声明动作回 HTTP 500（UDA 的控制错误编码在 500 的 Fault 里）`);
  else bad("F1", `未声明动作期望 500，实得 ${g.status}`);
  if (code === "401" && descText) ok("F2", `Fault 体可读：errorCode=401 / errorDescription=${descText}`);
  else bad("F2", `Fault 体不合格：errorCode=${code} / errorDescription=${descText} / 体首 ${JSON.stringify(g.text.slice(0, 120))}`);

  // F3 声明过的只读动作必须 200（否则 F1/F2 的 500 说明不了问题）
  const readLeg = async (urn, ctl, action, argName) => {
    const xml = envelope(urn, action, argName ? { [argName]: "0" } : {});
    const r = await request("POST", new URL(ctl, base).href, {
      headers: soapHeaders(urn, action, xml),
      body: xml,
    });
    return r;
  };
  const st = await readLeg(AVT_URN, avtCtl, "GetTransportInfo", null);
  if (st.status === 200 && st.text.includes("CurrentTransportState")) {
    ok("F3", `GetTransportInfo → 200，${pickTag(st.text, "CurrentTransportState")}`);
  } else {
    bad("F3", `GetTransportInfo 不可用：状态 ${st.status}，体首 ${JSON.stringify(st.text.slice(0, 120))}`);
  }
  const vol = await readLeg(RC_URN, rcCtl, "GetVolume", "InstanceID");
  if (vol.status === 200 && pickTag(vol.text, "CurrentVolume") !== null) {
    ok("F3", `GetVolume → 200，现值 ${pickTag(vol.text, "CurrentVolume")}`);
  } else {
    bad("F3", `GetVolume 不可用：状态 ${vol.status}，体首 ${JSON.stringify(vol.text.slice(0, 120))}`);
  }

  // F4 跨入口：AVT 动作打到 RC 入口，仍属「该服务未声明此动作」
  const cross = await readLeg(RC_URN, rcCtl, "GetTransportInfo", null);
  const crossCode = pickTag(cross.text, "errorCode");
  if (cross.status === 500 && crossCode === "401") ok("F4", `跨入口同名动作按未声明出码：500 / ${crossCode}`);
  else bad("F4", `跨入口期望 500/401，实得 ${cross.status}/${crossCode}`);
  // 空 SOAPACTION：头在场却读不出动作，必须仍是可读的协议错误而非连接被掐
  const noAct = await request("POST", new URL(avtCtl, base).href, {
    headers: { "Content-Type": 'text/xml; charset="utf-8"', SOAPAction: "", "Content-Length": Buffer.byteLength(ghost) },
    body: ghost,
  });
  if ([400, 500].includes(noAct.status)) ok("F4", `空 SOAPACTION → ${noAct.status}（✗ 不得是 200 空体）`);
  else bad("F4", `空 SOAPACTION → ${noAct.status}，期望 400 或 500`);

  console.log(red ? `[dlna_soap_fault] 不通过：${red} 条判红` : "[dlna_soap_fault] 通过");
  return red ? 1 : 0;
}

main()
  .then((code) => process.exit(code))
  .catch((e) => {
    console.error(`脚本自身出错（判定条数不可信）：${e && e.stack ? e.stack : e}`);
    process.exit(3);
  });
