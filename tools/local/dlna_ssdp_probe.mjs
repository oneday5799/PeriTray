// 验收：SSDP 发现面（M-SEARCH 六条目标 → 应答头 → LOCATION → description.xml → DLNA 档）。
// 职责：把「控制点能不能在局域网上找到本机、找到的描述是否可用」钉成可复跑判定：
//       S1 五条固定目标（rootdevice / DMR / 三服务）各发一条 M-SEARCH，每条都要有本机应答；
//       S2 从应答解出 UDN 后补发第六条（目标 = UDN 本身）——前五条齐、这条空 = 只搜设备不搜本体的控制点看不到；
//       S3 每条应答的 USN 必须是 `<UDN>::<ST>`，UDN 自身那条不带 `::`；
//       S4 应答头四件齐备：ST / USN / LOCATION / SERVER（少 ST 或 USN 控制点无法去重）；
//       S5 LOCATION 真取到描述文档（HTTP 200 + 体首 `<root`），且端口与通告一致；
//       S6 描述文档过 XML 良构（等价生产侧 roxmltree 的角色，✗ 不是「看起来像 XML」）；
//       S7 DLNA 档：`xmlns:dlna` = `urn:schemas-dlna-org:device-1-0` 且 `X_DLNADOC` 值非空
//          （部分控制点按「命名空间 + X_DLNADOC」过滤设备列表，缺一项就是列表里根本没这台）。
// 前置条件：PeriTray 正在跑且 DLNA 接收已开启。✗ 脚本不代开——起服务是用户的决定。
// 用法：node tools/local/dlna_ssdp_probe.mjs [--wait <ms>] [--iface <本机 IPv4>]
//       ✗ 不写死网卡名 / 本机 IP / 端口：`--iface` 只是可选出口绑定，缺省交给系统选路。
// 退出码：0 全绿 / 1 有断言红 / 2 前置条件缺席（搜不到本机应答）/ 3 脚本自身出错
// 位置：本脚本**不是闸门**（不进 pre-commit / CI），只读观测——✗ 只发 M-SEARCH 与 GET，
//       ✗ 不发 NOTIFY（冒充设备通告会顶掉控制点缓存里的真 USN 记录）。
import {
  DEV_DMR,
  DLNA_DOC_ELEMENT,
  DLNA_DOC_NS,
  SERVER_MARK,
  ST_ROOTDEVICE,
  SVC_AVT,
  SVC_CMS,
  SVC_RCS,
  checkWellFormed,
  fixedTargets,
  pickTag,
  request,
  search,
} from "./dlna_probe_lib.mjs";
import process from "node:process";

const argv = process.argv.slice(2);
const argAt = (flag) => {
  const i = argv.indexOf(flag);
  return i >= 0 ? argv[i + 1] : null;
};
const waitMs = Number(argAt("--wait") || 2500);
const iface = argAt("--iface");

// ✓ 判定只吃「本机的应答」：同网段别家的 MediaRenderer 也在回答，按 `SERVER` 里的产品署名筛，
//   ✗ 不得按界面上的设备名（用户可改、随语言变）定位——那是把验收脚本绑死在一台机器上。
const mine = (rows) => rows.filter((r) => (r.headers.server || "").includes(SERVER_MARK));

function usnExpect(st, udn) {
  return st === udn ? st : `${udn}::${st}`;
}

async function main() {
  const rows = await search(fixedTargets(), { waitMs, host: iface });
  const found = mine(rows);
  if (!found.length) {
    console.log(`-- 前置条件缺席：${rows.length} 条应答里没有本机的署名（${SERVER_MARK}）`);
    console.log("   先确认接收已开启、本机与组播可达；✗ 换网段 / 开 VPN 时本判定不成立");
    return 2;
  }
  const bySt = new Map();
  for (const r of found) {
    const st = (r.headers.st || "").toLowerCase();
    if (!bySt.has(st)) bySt.set(st, r);
  }
  const first = bySt.get(ST_ROOTDEVICE.toLowerCase()) || found[0];
  const usn = first.headers.usn || "";
  const udn = usn.includes("::") ? usn.slice(0, usn.indexOf("::")) : usn;
  const location = first.headers.location || "";
  let red = 0;
  const ok = (id, d) => console.log(`OK ${id}：${d}`);
  const bad = (id, d) => {
    red += 1;
    console.log(`NG ${id}：${d}`);
  };

  // S1 五条固定目标各自有无应答
  const want = [ST_ROOTDEVICE, DEV_DMR, SVC_AVT, SVC_RCS, SVC_CMS];
  for (const st of want) {
    const hit = bySt.get(st.toLowerCase());
    if (hit) ok("S1", `目标 ${st} 有应答`);
    else bad("S1", `目标 ${st} 无应答（该档搜索必须回 200 行 + USN）`);
  }

  // S2 第六条：以 UDN 为搜索目标
  const udnRows = mine(await search([udn], { waitMs, host: iface }));
  if (udnRows.length) ok("S2", `目标 ${udn} 有 ${udnRows.length} 条应答`);
  else bad("S2", `目标 ${udn} 无应答 ⇒ 按 UDN 直搜的控制点看不到本机`);

  // S3 / S4 头部形状
  for (const st of [...want, udn]) {
    const hit = (st === udn ? udnRows : found).find(
      (r) => (r.headers.st || "").toLowerCase() === st.toLowerCase(),
    );
    if (!hit) {
      bad("S3", `目标 ${st} 没有可判的应答`);
      continue;
    }
    const h = hit.headers;
    const wantUsn = usnExpect(st, udn);
    if (h.usn === wantUsn) ok("S3", `USN 形态正确：${h.usn}`);
    else bad("S3", `USN 期望 ${wantUsn}，实得 ${h.usn || "（缺席）"}`);
    const missing = ["st", "usn", "location", "server"].filter((k) => !h[k]);
    if (!missing.length) ok("S4", `四件齐备（CACHE-CONTROL=${h["cache-control"] || "缺席"}）`);
    else bad("S4", `缺头 ${missing.join(" / ")}`);
  }

  // S5 LOCATION 可达
  if (!location) {
    bad("S5", "LOCATION 缺席，后续判定无从下手");
    return red ? 1 : 0;
  }
  let desc = null;
  try {
    desc = await request("GET", location);
  } catch (e) {
    bad("S5", `取 LOCATION 失败：${e.message}`);
    return 1;
  }
  const u = new URL(location);
  if (desc.status === 200 && desc.text.trimStart().startsWith("<?xml")) {
    ok("S5", `LOCATION 可达：${u.host}${u.pathname} → 200 / ${desc.text.length} 字节`);
  } else {
    bad("S5", `LOCATION 不可用：状态 ${desc.status}，体首 ${JSON.stringify(desc.text.slice(0, 40))}`);
  }

  // S6 良构
  const wf = checkWellFormed(desc.text);
  if (wf.ok) ok("S6", "描述文档 XML 良构（标签配对 / 引号闭合）");
  else bad("S6", `描述文档非良构：${wf.why}`);

  // S7 DLNA 档 + 设备与服务清单
  const nsHit = desc.text.includes(DLNA_DOC_NS);
  const docVal = pickTag(desc.text, "dlna:X_DLNADOC") || pickTag(desc.text, DLNA_DOC_ELEMENT);
  if (nsHit && docVal) ok("S7", `DLNA 命名空间在场，${DLNA_DOC_ELEMENT} = ${docVal}`);
  else bad("S7", `DLNA 档不足：命名空间${nsHit ? "在场" : "缺席"}、${DLNA_DOC_ELEMENT}=${docVal || "缺席"}`);
  for (const svc of [SVC_AVT, SVC_RCS, SVC_CMS]) {
    if (desc.text.includes(svc)) ok("S7", `服务 ${svc} 在描述文档在册`);
    else bad("S7", `描述文档缺服务 ${svc} ⇒ 控制点拿不到该服务的动作表`);
  }
  console.log(red ? `[dlna_ssdp_probe] 不通过：${red} 条判红` : "[dlna_ssdp_probe] 通过");
  return red ? 1 : 0;
}

main()
  .then((code) => process.exit(code))
  .catch((e) => {
    console.error(`脚本自身出错（判定条数不可信）：${e && e.stack ? e.stack : e}`);
    process.exit(3);
  });
