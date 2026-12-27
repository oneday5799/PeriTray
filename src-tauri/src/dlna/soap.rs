//! SOAP 信封 → 动作分发 → 响应/故障信封（AVTransport / RenderingControl / ConnectionManager 共用一条腿）。
//!
//! 职责：把控制点 POST 的 XML 拆成「动作名 + 入参表」；显式表命中的动作调状态机，未命中的
//!   `Get*` 动作按服务模板声明的 `relatedStateVariable` 从状态机回填，其余按标准码出错。
//!   信封拼装与「码 → errorDescription」的映射都收敛在本文件。
//! 依赖：`roxmltree`（只读树解析）、`model::ServiceKind`、`renderer::Renderer`、
//!   `scpd`（三份服务模板常量的唯一来源）；
//!   服务模板文本只有 `scpd_xml` 一个读取点。
//!
//! ✓ 本模块只做「协议 ↔ 状态机」的翻译。
//! ✗ 不得在这里读写配置、碰网络或做文件 I/O
//!   （来源门与请求日志在 `httpd`，入参的业务语义与状态码在 `renderer`）。

use crate::dlna::model::{limits, ServiceKind};
use crate::dlna::renderer::Renderer;
use crate::dlna::scpd;

// ── 故障与出码 ──────────────────────────────────────────

/// UPnP SOAP 故障：标准错误码 + 英文 `faultString`（协议字段，✗ 不进语言包）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SoapFault {
    pub code: u16,
    pub description: String,
}

/// 信封本身读不懂：不是 XML、根不是 `Envelope`、`Body` 缺席或不唯一、`Body` 里不止一个元素。
const CODE_ACTION_FAILED: u16 = 500;
/// 入参的值不是该参数类型能表达的形态（音量非整数、静音非 0/1、`InstanceID` 非数字）。
const CODE_INVALID_ARGS: u16 = 402;
/// 未声明的动作（模板里没有）：UDA `control-1-0` 的标准档是 `401 = Invalid Action`。
/// ✓ 本码只给「模板里没有这个动作」；已声明但按排除项不做的动作走 701，两档不得互换。
/// 依据：蓝本对三服务动作 switch 的 fallthrough 全部出 401（`ck/windows-dlna-receiver/soap.go`
///   的 `errInvalidAction = {401, "Invalid Action"}`，`renderer.go` 四处返回），按互操作实测取齐。
const CODE_INVALID_ACTION: u16 = 401;
/// 模板声明了该动作，但它的出参不是状态机持有的量（兜底拿不到值）。
/// ⚠ 501 不在 UDA `control-1-0` 的标准列里（该表只有 401/402/500），现值沿用设计文档对蓝本
///   码族的转写；换码与否属真机抓包待裁项（语义更贴 500 Action Failed）。
const CODE_NOT_IMPLEMENTED: u16 = 501;
/// 队列类 / 分贝族 / 预设族：规范上存在、本接收端按排除项不做，只能给通用码。
const CODE_GENERAL_ERROR: u16 = 701;
/// `SetNextAVTransportURI`：无队列 ⇒ 当前状态不接受该转换。
const CODE_TRANSITION: u16 = 708;
/// `InstanceID` 非 0：本设备只有 0 号会话实例。
/// ⚠ AVTransport 服务模板的错误码表把 710 记作「Seek mode not supported」，Invalid InstanceID
///   在表里另有编号；状态机侧 `renderer::Reject::BadInstance` 用的也不是 710 —— 两腿现值分叉。
///   归一动作受本文件 `CODE_TRANSITION` 已占 708 所阻（同码两义 = 控制点按码分支会指错），
///   只能与服务模板表一并复核后再定，收敛判据见 `avt_action` 首部。
const CODE_INSTANCE_ID: u16 = 710;
/// `Seek` 的单位不是 `REL_TIME`，或目标串解不出秒数。
/// ⚠ 模板表把「单位不支持」与「目标非法」分成两档（710 与 711），状态机侧同样分立；
///   本层把两档合写成一枚 712，与状态机的目标档同码、与单位档不同码（分叉由测试区的
///   两腿对照用例钉成会红的账）。
const CODE_SEEK_TARGET: u16 = 712;
/// `Play` 带的倍速档位没有对应通道。
/// 依据：与 AVTransport 模板错误码表的 717「Play speed not supported」同档，蓝本亦出该码
///   （`soap.go` 的 `errPlaySpeed = {717, "Play speed not supported"}`）。
const CODE_PLAY_SPEED: u16 = 717;

/// 错误码 → `errorDescription` 的唯一映射点。
/// ✓ 出码点只给码、描述串一律由本函数派生。
/// ✗ 不得在分支里再写字面串（两处各写必然改一半）。
/// ✓ 兜底档只补「描述」，状态机给出的码必须原样上协议。
/// ✗ 不得改写码值——控制点按码分支的界面（灰掉的按钮 / 报错文案）会指错原因。
/// 依据：UDA 的 fault 结构把 `errorCode` 与 `errorDescription` 成对放在
///   `urn:schemas-upnp-org:control-1-0` 里，`faultString` 恒为 `UPnPError`；
///   描述串只给人读，控制点判读靠码，故措辞取服务模板的标准列。
/// 位置：本文件；`SoapFault` 的构造只经 `fault()`。
fn code_desc(code: u16) -> &'static str {
    match code {
        CODE_INVALID_ACTION => "Invalid Action",
        CODE_INVALID_ARGS => "Invalid Args",
        CODE_ACTION_FAILED => "Action Failed",
        CODE_NOT_IMPLEMENTED => "Action Not Implemented",
        700 => "Special Value",
        // ✓ 701 与末档兜底同串：未知码最接近的语义就是「通用错误」，本表不猜厂商自定义码。
        CODE_GENERAL_ERROR => "General Error",
        702 => "No Such Content",
        703 => "Not Authorized",
        // ✓ 707 的出码点在状态机（`Reject::BadUri`），本表只补描述：漏这一行会让上线的
        //   `faultString` 退成兜底串「General Error」，与「这个源本身不可用」的拒因不符。
        707 => "Invalid CurrentURI",
        CODE_TRANSITION => "Transition Not Available",
        709 => "Current State Is Independent Of Transition",
        CODE_INSTANCE_ID => "Invalid Instance ID",
        711 => "No Such Track",
        CODE_SEEK_TARGET => "Illegal Seek Target",
        713 => "Invalid Track Identifier",
        CODE_PLAY_SPEED => "Play Speed Not Supported",
        718 => "Invalid Transport Action",
        // 兜底只补描述，码值由 `fault()` 原样带走（判据见本函数首部 ✓）。
        _ => "General Error",
    }
}

/// 码 → 故障（本文件唯一的故障构造出口）。
fn fault(code: u16) -> SoapFault {
    SoapFault {
        code,
        description: code_desc(code).to_string(),
    }
}

// ── 信封 ────────────────────────────────────────────────

/// 请求与响应共用的信封头（含 XML 声明后的换行：控制点抓包里就是这个形态）。
const ENVELOPE_HEAD: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/"><s:Body>"#;
/// 信封尾。
/// ✓ 与 `ENVELOPE_HEAD` 成对出现。
/// ✗ 不得在别处再拼一份 Body 壳。
const ENVELOPE_TAIL: &str = "</s:Body></s:Envelope>";

/// 三服务的类型 URN：既是响应元素的命名空间，也是控制点匹配响应的依据。
/// ✓ 必须与 SCPD 里的 `serviceType` 逐字同串（差一个版本号控制点就认不出响应属于哪个动作）。
/// ✓ 唯一口径在服务模板侧（`scpd` 的 `AVT_URN` / `RC_URN` / `CM_URN` 三枚常量）；
///   本函数是接通前的本地副本，并入后改为引用那三枚。
/// ✗ 不得留两份（与 `esc` 同批在服务模板接通时收口）。
fn service_ns(svc: ServiceKind) -> &'static str {
    match svc {
        ServiceKind::Avt => "urn:schemas-upnp-org:service:AVTransport:1",
        ServiceKind::Rc => "urn:schemas-upnp-org:service:RenderingControl:1",
        ServiceKind::Cm => "urn:schemas-upnp-org:service:ConnectionManager:1",
    }
}

/// 出参表：`参数名 → 值`，顺序 = 模板声明顺序。
type Outputs = Vec<(String, String)>;

/// 成功响应 → 完整信封。
fn response_xml(svc: ServiceKind, action: &str, outputs: &Outputs) -> String {
    let mut body = String::new();
    for (name, value) in outputs {
        body.push('<');
        body.push_str(name);
        body.push('>');
        body.push_str(&esc(value));
        body.push_str("</");
        body.push_str(name);
        body.push('>');
    }
    let mut open = r#"<u:"#.to_string();
    open.push_str(action);
    open.push_str(r#"Response xmlns:u=""#);
    open.push_str(service_ns(svc));
    open.push_str(r#"">"#);
    let close = format!("</u:{action}Response>");
    let mut out =
        String::with_capacity(ENVELOPE_HEAD.len() + open.len() + body.len() + close.len());
    out.push_str(ENVELOPE_HEAD);
    out.push_str(&open);
    out.push_str(&body);
    out.push_str(&close);
    out.push_str(ENVELOPE_TAIL);
    out
}

/// 故障 → UPnP Fault 信封（`httpd` 的 Err 分支唯一出口）。
/// ✓ 出栈的描述串必须过 `esc`（描述是常量表、值安全，但本函数是 `pub`，
///   调用侧可能传入控制点自己的串）。
pub fn fault_xml(code: u16, description: &str) -> String {
    let desc = esc(description);
    let error = format!(
        r#"<UPnPError xmlns="urn:schemas-upnp-org:control-1-0"><errorCode>{code}</errorCode><errorDescription>{desc}</errorDescription></UPnPError>"#
    );
    let mut out = String::with_capacity(ENVELOPE_HEAD.len() + error.len() + 128);
    out.push_str(ENVELOPE_HEAD);
    out.push_str(
        "<s:Fault><faultcode>s:Client</faultcode><faultstring>UPnPError</faultstring><detail>",
    );
    out.push_str(&error);
    out.push_str("</detail></s:Fault>");
    out.push_str(ENVELOPE_TAIL);
    out
}

/// XML 文本转义。
/// ✓ 出栈的每一个值都必须过它——含原样回显的 DIDL 串：入参里的 `&lt;` 解出来是 `<`，
///   回显时再转回去（SOAP 的既有形态就是「文本节点里装一段转义过的 XML」）。
/// ✓ 全仓转义表只有一张，在 `scpd::xml_escape`（本函数是它的调用点而不是第二份实现）；
///   ✗ 要扩转义集只能改那一处。
fn esc(s: &str) -> String {
    scpd::xml_escape(s)
}

// ── 解析 ────────────────────────────────────────────────

/// 一次请求拆出来的「动作名 + 入参表」（入参保持报文顺序，重复名取先到的那个）。
#[derive(Debug)]
struct Parsed {
    action: String,
    args: Vec<(String, String)>,
}

impl Parsed {
    /// 取入参：参数名大小写不敏感、值去首尾空白、缺席读成空串。
    /// 依据：各家控制点的大小写并不统一，而「字段缺席」在真机报文里就是「用户没填」，
    ///   读成空串交给状态机判定比当场报错更贴近原意。
    fn arg(&self, name: &str) -> &str {
        self.args
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
            .unwrap_or("")
    }
}

/// `Envelope > Body >` 唯一子元素 = 动作名，其子元素 = 入参。
/// ✓ 只以 POST 体为准。
/// ✗ 不得按 `SOAPAction` 头二次校验（头可缺席、可与体不一致，以体为准是这一层既有的互操作事实）。
/// 位置：`dispatch` 是唯一调用者；形态问题一律 500，不细分「为什么读不懂」。
fn parse_envelope(request: &str) -> Result<Parsed, u16> {
    let doc = roxmltree::Document::parse(request).map_err(|_| CODE_ACTION_FAILED)?;
    let root = doc.root_element();
    if root.tag_name().name() != "Envelope" {
        return Err(CODE_ACTION_FAILED);
    }
    let body = find_unique_child(root, "Body").ok_or(CODE_ACTION_FAILED)?;
    let action_el = find_unique_child(body, "").ok_or(CODE_ACTION_FAILED)?;
    let mut args = Vec::new();
    for node in action_el.children().filter(|n| n.is_element()) {
        args.push((
            node.tag_name().name().to_string(),
            node.text().unwrap_or("").trim().to_string(),
        ));
    }
    Ok(Parsed {
        action: action_el.tag_name().name().to_string(),
        args,
    })
}

/// 找父元素下唯一的那个元素子节点：`tag` 传空串表示「任意标签，但只能有一个」。
/// ✓ 多义即失败（回 None）。
/// ✗ 不得「取第一个」——两个同名子节点说明报文本身不合形态，猜一个就是把错误状态写进状态机。
fn find_unique_child<'a, 'input: 'a>(
    parent: roxmltree::Node<'a, 'input>,
    tag: &str,
) -> Option<roxmltree::Node<'a, 'input>> {
    let mut hit: Option<roxmltree::Node<'a, 'input>> = None;
    for node in parent.children().filter(|n| n.is_element()) {
        if !tag.is_empty() && node.tag_name().name() != tag {
            continue;
        }
        if hit.is_some() {
            return None;
        }
        hit = Some(node);
    }
    hit
}

// ── 服务模板读取点 ──────────────────────────────────────

/// 生产侧：服务模板文本的唯一读取点。
/// ✓ 三条臂直接引用 `scpd` 的 `AVT_SCPD_XML` / `RC_SCPD_XML` / `CM_SCPD_XML`——模板全文的
///   唯一来源在服务侧常量里，本文件 ✗ 不得抄第二份（动作清单与模板同源单文件判据）。
/// ✗ 本臂不得 panic：release 配置是 `panic = "abort"`，这条路径由远端 SOAP 请求触发
///   ⇒ 一次 panic 就是整个托盘进程退出，不是「该请求失败」。
/// ✓ 模板里没有的动作按未声明出码（401），
///   ✗ 不得把「读不到模板」折成成功形态回空体。
/// 位置：本函数之外不得再出现 SCPD 文本；单测走下面的同名 `cfg(test)` 臂注入片段。
#[cfg(not(test))]
fn scpd_xml(svc: ServiceKind) -> &'static str {
    match svc {
        ServiceKind::Avt => scpd::AVT_SCPD_XML,
        ServiceKind::Rc => scpd::RC_SCPD_XML,
        ServiceKind::Cm => scpd::CM_SCPD_XML,
    }
}

/// 测试侧：同一读取点的夹具注入形态（片段常量见 `tests`），判据面与生产一致。
#[cfg(test)]
fn scpd_xml(svc: ServiceKind) -> &'static str {
    match svc {
        ServiceKind::Avt => tests::AVT_SCPD,
        ServiceKind::Rc => tests::RC_SCPD,
        ServiceKind::Cm => tests::CM_SCPD,
    }
}

/// 从服务模板取该动作的 out 参数表（`参数名 → relatedStateVariable`），保持声明顺序。
/// ✓ 返回 `None` 只有一种含义 = 模板里没有这个动作，由 `route` 末档按未声明出码（401）。
/// ✓ 兜底供值所需的键 = 本函数取到的 `relatedStateVariable` 原名，状态机侧必须按同名建键。
/// ✗ 不得把 `None` 当成「空出参」蒙混过去——那是把「不存在的动作」答成「成功且无字段」。
/// ✗ 不得为省解析在本文件另存一份动作清单；要提速只能给解析结果加常驻表。
/// 依据：模板是进程内常量串、`roxmltree` 只读解析属纯内存操作，重解析不触任何阻塞纪律。
fn declared_outputs(scpd: &str, action: &str) -> Option<Vec<(String, String)>> {
    let doc = roxmltree::Document::parse(scpd).ok()?;
    for node in doc.root().descendants() {
        if !node.is_element() || node.tag_name().name() != "action" {
            continue;
        }
        if child_text(node, "name") != action {
            continue;
        }
        let mut list = Vec::new();
        // `argument` 挂在 `argumentList` 下，隔了一层 ⇒ 取子树而非直接子节点。
        for arg in node.descendants() {
            if !arg.is_element() || arg.tag_name().name() != "argument" {
                continue;
            }
            if child_text(arg, "direction") != "out" {
                continue;
            }
            let var = child_text(arg, "relatedStateVariable");
            if !var.is_empty() {
                list.push((child_text(arg, "name"), var));
            }
        }
        return Some(list);
    }
    None
}

/// 取子元素的文本（缺席回空串）。
fn child_text<'a, 'input: 'a>(node: roxmltree::Node<'a, 'input>, tag: &str) -> String {
    node.children()
        .find(|n| n.is_element() && n.tag_name().name() == tag)
        .and_then(|n| n.text())
        .unwrap_or("")
        .trim()
        .to_string()
}

// ── 分发 ────────────────────────────────────────────────

/// 解析并执行一次动作，返回**完整** SOAP 响应信封。
/// ✓ 返回值与 `fault_xml` 同形，`httpd` 直接把 Ok 的内容当响应体写出。
/// ✗ 不得由调用侧再包一层信封（信封拼装的唯一实现点在本模块）。
/// ✓ 服务身份只认调用侧从 URL 路径定出的 `svc`。
/// ✗ 不得改读信封里的命名空间（各家写法不一：前缀、默认命名空间都可能不同）。
/// ✓ `source` 是**对端的 `ip:port` 呈现值**，只有 `SetAVTransportURI` 一支会用它，其余动作
///   与取不到对端地址的形态一律 `None`。
/// 依据：状态机冻结的方法面不带对端地址，来源只能由 HTTP 侧灌进来（判据见
///   `renderer::set_source`）；本层不做地址合法性判断，✗ 不得在此现算一个地址。
/// 位置：来源入表的唯一调用点在 `avt_action` 的 `SetAVTransportURI` 支。
pub async fn dispatch(
    svc: ServiceKind,
    request: &str,
    renderer: &Renderer,
    source: Option<&str>,
) -> Result<String, SoapFault> {
    let parsed = parse_envelope(request).map_err(fault)?;
    let outputs = route(svc, &parsed, renderer, source).await.map_err(fault)?;
    Ok(response_xml(svc, &parsed.action, &outputs))
}

/// 三条出码路径的次序：显式动作表 → 明确拒绝表 → `Get*` 兜底 → 未声明动作 401。
/// ✓ 拒绝表必须在兜底之前：队列族与分贝族里有 `GetQueueInfo` / `GetVolumeDBRange`
///   这类 `Get` 前缀且模板可能声明的动作，放进兜底等于「拿没有的状态硬凑一个回答」。
/// ✓ 末档是「模板里没有」⇒ 401 Invalid Action，与「有但按排除项不做」⇒ 701 分档。
async fn route(
    svc: ServiceKind,
    req: &Parsed,
    renderer: &Renderer,
    source: Option<&str>,
) -> Result<Outputs, u16> {
    let explicit = match svc {
        ServiceKind::Avt => avt_action(req, renderer, source).await,
        ServiceKind::Rc => rc_action(req, renderer).await,
        // CM 没有写动作，三动作全是读，走静态表与兜底。
        ServiceKind::Cm => None,
    };
    if let Some(result) = explicit {
        return result;
    }
    if let Some(code) = rejected_code(&req.action) {
        return Err(code);
    }
    if req.action.starts_with("Get") {
        if let Some(statics) = cm_static_outputs(svc, &req.action) {
            return Ok(statics);
        }
        return get_fallback(svc, &req.action, renderer);
    }
    Err(CODE_INVALID_ACTION)
}

/// 模板里存在、但本接收端按排除项不做的动作 → 码。
/// ✓ 三张模板之间无重名动作，故本表不分服务；若将来出现跨服务同名动作必须带 `ServiceKind` 分支。
/// 依据：首版不做队列 / 转码 / 分贝 / 预设，`SetNextAVTransportURI` 在无队列设备上属于
///   「当前状态不接受该转换」= 708，其余只能给 701。
fn rejected_code(action: &str) -> Option<u16> {
    match action {
        "SetNextAVTransportURI" => Some(CODE_TRANSITION),
        "Next"
        | "Previous"
        | "GetQueueInfo"
        | "RemoveAllTracksFromQueue"
        | "RemoveTrackFromQueue"
        | "AddTrackAsNext"
        | "AddTrackAsNextURI"
        | "AddTrackURI"
        | "ReorderTracksInQueue"
        | "ConfigureNextAVTransportURI"
        | "ListPresets"
        | "SelectPreset"
        | "SelectPresetEx"
        | "GetVolumeDB"
        | "SetVolumeDB"
        | "GetVolumeDBRange" => Some(CODE_GENERAL_ERROR),
        _ => None,
    }
}

/// `Get*` 兜底：按模板声明的 `relatedStateVariable` 读状态机现值（省掉一半动作的手写 handler）。
/// ✓ 值必须来自状态机。
/// ✗ 不得在此现拼「看起来对」的默认值——兜底答错一次，控制点的界面就一直错下去。
/// ✓ 声明了却读不到值 ⇒ 501（模板里有、设备没实现）。
/// ✗ 不得回空串冒充「该状态就是空」。
/// ✓ 交给状态机的键名 = 模板 `relatedStateVariable` 的**原名**逐字（`TransportState` /
///   `RelativeTimePosition` / `Volume` 一类），装配期逐键对账。
/// ✗ 不得按响应参数名（`CurrentTransportState` / `RelTime`）建键——名字错一档的表现是
///   每个 `Get` 恒 501，控制点读不到播放态与进度，界面恒空白。
/// ✓ 装栈的值必须是**协议形态串**（时间 `HH:MM:SS`、布尔 `0/1`、音量 0–100 十进制），
///   格式化责任在状态机侧；本层原样装填不加工，装配对账时按形态逐键核。
fn get_fallback(svc: ServiceKind, action: &str, renderer: &Renderer) -> Result<Outputs, u16> {
    let declared = declared_outputs(scpd_xml(svc), action).ok_or(CODE_INVALID_ACTION)?;
    let mut out = Outputs::with_capacity(declared.len());
    for (name, var) in declared {
        let value = renderer.state_var(svc, &var).ok_or(CODE_NOT_IMPLEMENTED)?;
        out.push((name, value));
    }
    Ok(out)
}

/// `GetCurrentConnectionInfo` 的 `ProtocolInfo` 现值 = 本接收端 sink 声明清单的首项。
/// ✓ 本常量是协议串在本文件的唯一落点。
/// ✗ 不得在此之外再抄一份 sink 协议串清单，也不得让装配侧另拼一条——真源在服务模板的
///   `SinkProtocolInfo` 声明，装配期必须把本常量与该声明的首项**逐字对账**，两处各写一份 = 缺陷。
/// 依据：单输入连接只回一条当前协商协议，取声明表首项是这一族的既有形态。
/// 位置：对账臂在测试区 `connection_manager_getters_answer_without_state`（首项派生）。
pub const CM_PROTOCOL_INFO: &str = "http-get:*:audio/mpeg:*";

/// `ConnectionManager` 里出参**全部**是参数局部量的动作，只能静态给。
/// 依据：模板把 `GetCurrentConnectionInfo` 的出参关联到 `A_ARG_TYPE_*` 前缀的量，
///   该前缀在模板里的含义就是「这不是服务状态、只是这个参数的形状」⇒ 兜底路径永远读不到值。
/// ✓ 本表恒为「单输入连接、无队列」：`ConnectionID` 不参与判定，投播会话只有 0 号。
/// ✓ CM 的另两条读动作（`GetProtocolInfo` / `GetCurrentConnectionIDs`）的出参是**服务状态量**，
///   取值必须与模板里 `SinkProtocolInfo` 的声明同源，只能由状态机供给（走兜底）。
/// ✗ 不得把它们收进本表——在此抄第二份协议串清单 = 改一处漏一处。
fn cm_static_outputs(svc: ServiceKind, action: &str) -> Option<Outputs> {
    if svc != ServiceKind::Cm || action != "GetCurrentConnectionInfo" {
        return None;
    }
    Some(Outputs::from([
        ("RcsID".to_string(), "0".to_string()),
        ("AVTransportID".to_string(), "0".to_string()),
        ("ProtocolInfo".to_string(), CM_PROTOCOL_INFO.to_string()),
        ("PeerConnectionManager".to_string(), String::new()),
        ("PeerConnectionID".to_string(), "-1".to_string()),
        ("Direction".to_string(), "Input".to_string()),
        ("Status".to_string(), "OK".to_string()),
    ]))
}

// ── 显式动作表 ──────────────────────────────────────────

/// AVT 写动作。返回 `None` = 不在本表（交给拒绝表 / 兜底）。
/// ✓ 出码是两层的：**入参形态码**（`InstanceID`→710、`Seek` 的单位与目标→712、`Speed`→717）
///   属本层，它只回答「报文里这个字段能不能被该参数类型表达」。
/// ✓ 状态转移与业务语义码的唯一写者是状态机（`renderer::Reject`），本层原样透传。
/// ✗ 不得在本层改判状态机给的码，也不得在此新增业务语义判断。
/// 位置：状态机侧的出码点在 `renderer::Reject::fault()`；同义档的两腿现值有分叉
///   （`InstanceID` 本层 710 对状态机 708、Seek 单位本层 712 对状态机 711），且状态机的
///   形参面没有 `InstanceID` / `Speed` / `Unit` ⇒ 归一动作在装配期裁，
///   ✗ 不得让「同一入参两处各判各的」长期并存（收敛后本层判定退化为透传）。
async fn avt_action(
    req: &Parsed,
    renderer: &Renderer,
    source: Option<&str>,
) -> Option<Result<Outputs, u16>> {
    match req.action.as_str() {
        "SetAVTransportURI" => {
            if let Err(code) = check_instance(req) {
                return Some(Err(code));
            }
            // ✓ 来源**先写后装载**（判据与依据在 `renderer::set_source`，本处只调用）：
            //   装载腿的空 URI 档会连来源一起清掉，后写就会把刚记下的控制点地址留在表上。
            //   `source` 为 `None`（取不到对端）时**不写**，✗ 不得把它当成「清空来源」。
            if let Some(peer) = source {
                renderer.set_source(Some(peer.to_string()));
            }
            // DIDL 元数据不整体解析：只按原样回带，抠标题是状态机的事。
            Some(
                renderer
                    .set_uri(req.arg("CurrentURI"), req.arg("CurrentURIMetaData"))
                    .await
                    .map(|()| Outputs::new()),
            )
        }
        "Play" => {
            if let Err(code) = check_instance(req) {
                return Some(Err(code));
            }
            if let Err(code) = check_speed(req.arg("Speed")) {
                return Some(Err(code));
            }
            Some(renderer.play().await.map(|()| Outputs::new()))
        }
        "Pause" => {
            if let Err(code) = check_instance(req) {
                return Some(Err(code));
            }
            Some(renderer.pause().await.map(|()| Outputs::new()))
        }
        "Stop" => {
            if let Err(code) = check_instance(req) {
                return Some(Err(code));
            }
            Some(renderer.stop().await.map(|()| Outputs::new()))
        }
        "Seek" => {
            if let Err(code) = check_instance(req) {
                return Some(Err(code));
            }
            let unit = req.arg("Unit");
            // ✓ 只认 `REL_TIME`（大小写不敏感），其余单位一律 712；单位缺席按 `REL_TIME` 处理。
            //   依据：本接收端只有「一条流、一个位置」，ABS_TIME / TRACK_NR / AARN 无从落点。
            if !unit.is_empty() && !unit.eq_ignore_ascii_case("REL_TIME") {
                return Some(Err(CODE_SEEK_TARGET));
            }
            match parse_rel_time(req.arg("Target")) {
                Ok(sec) => Some(renderer.seek_rel(sec).await.map(|()| Outputs::new())),
                Err(code) => Some(Err(code)),
            }
        }
        _ => None,
    }
}

/// RC 写动作（`Get*` 一律走兜底：音量与静音本来就是状态机的量）。
async fn rc_action(req: &Parsed, renderer: &Renderer) -> Option<Result<Outputs, u16>> {
    match req.action.as_str() {
        "SetVolume" => {
            if let Err(code) = check_instance(req) {
                return Some(Err(code));
            }
            match parse_volume(req.arg("DesiredVolume")) {
                // 通道取值语义在状态机（只接受 `Master`），本层只透传不猜。
                Ok(vol) => Some(
                    renderer
                        .set_volume(vol, req.arg("Channel"))
                        .await
                        .map(|()| Outputs::new()),
                ),
                Err(code) => Some(Err(code)),
            }
        }
        "SetMute" => {
            if let Err(code) = check_instance(req) {
                return Some(Err(code));
            }
            match parse_flag(req.arg("DesiredMute")) {
                Ok(mute) => Some(
                    renderer
                        .set_mute(mute, req.arg("Channel"))
                        .await
                        .map(|()| Outputs::new()),
                ),
                Err(code) => Some(Err(code)),
            }
        }
        _ => None,
    }
}

// ── 入参校验 ────────────────────────────────────────────

/// `InstanceID` 必须为 0（缺席或空串按 0）。
/// 依据：本设备只有一个会话实例；非 0 说明控制点以为开了第二条流，
///   按它继续走会让两边的进度与音量指向不同的东西 ⇒ 拒。
/// 位置：本分区是入参形态码的唯一出码面；状态机侧同义档在 `renderer::Reject::fault()`，
///   两腿现值的分叉与归一口径见 `avt_action` 的首部判据。
fn check_instance(req: &Parsed) -> Result<(), u16> {
    let raw = req.arg("InstanceID");
    if raw.is_empty() {
        return Ok(());
    }
    match raw.parse::<u32>() {
        Ok(0) => Ok(()),
        Ok(_) => Err(CODE_INSTANCE_ID),
        Err(_) => Err(CODE_INVALID_ARGS),
    }
}

/// `Play` 的倍速：只有常速能放行。
/// ✓ 其余档位一律回 717，出码点只在本函数（常量见 `CODE_PLAY_SPEED`）。
/// ✗ 不得「按常速播但报成功」——控制点会把倍速按钮画成已生效的样子。
/// 依据：状态机没有倍速通道（动作面只有装载 / 播放 / 暂停 / 停止 / 定位 / 音量 / 静音）；
///   档位缺席或空串按常速，因为多数 App 只在需要时才带这个参数。
fn check_speed(raw: &str) -> Result<(), u16> {
    if raw.is_empty() || raw == "1" || raw == "1.0" {
        return Ok(());
    }
    Err(CODE_PLAY_SPEED)
}

/// `DesiredVolume` → 0–255 的整数（`u8` 装得下的部分）。
/// ✓ 解不出整数是入参形态错 ⇒ 402；能解出但越出 0–100 的界由状态机出码，本层不判。
/// 位置：越界档的出码点在 `renderer::set_volume`（拒因 `Reject::BadVolume`，与本层同枚 402，
///   同码性由 `code_values_across_the_two_layers_stay_on_the_ledger` 钉住）。
fn parse_volume(raw: &str) -> Result<u8, u16> {
    raw.parse::<u8>().map_err(|_| CODE_INVALID_ARGS)
}

/// `DesiredMute` → 布尔。UPnP 的 boolean 在报文里既写 `1/0` 也写 `true/false`。
fn parse_flag(raw: &str) -> Result<bool, u16> {
    match raw.to_ascii_lowercase().as_str() {
        "1" | "true" => Ok(true),
        "0" | "false" => Ok(false),
        _ => Err(CODE_INVALID_ARGS),
    }
}

/// `REL_TIME` 目标（`HH:MM:SS` / `MM:SS` / 纯秒，允许小数）→ 整秒。
/// ✓ 负值或解不出的段一律 712。
/// ✓ 累计值越出 `0.0..=limits::MAX_TIME_SECS` 同样按 712 拒。
/// ✗ 不得钳到 0——把「跳到 -5s」播成「从头播」是撒谎。
/// ✗ 也不得把上界外的累计交给 `as u64`——那一步是**饱和**转换（越界得 `u64::MAX`），
///   会把「跳不出去的段数串」洗成一个看起来合法的目标秒数（依据见该常量）。
/// 依据：截断到整秒的代价是进度条最多差 1s，而状态机的位置读数本来就是秒级。
/// 位置：上界数值在 `model::limits::MAX_TIME_SECS`，本函数是它唯一的消费点。
fn parse_rel_time(raw: &str) -> Result<u64, u16> {
    if raw.is_empty() {
        return Err(CODE_SEEK_TARGET);
    }
    let mut total = 0.0f64;
    for part in raw.split(':') {
        let Ok(value) = part.trim().parse::<f64>() else {
            return Err(CODE_SEEK_TARGET);
        };
        if !value.is_finite() || value < 0.0 {
            return Err(CODE_SEEK_TARGET);
        }
        total = total * 60.0 + value;
    }
    // 段数没有上限 ⇒ 累计本身可溢出成 inf，与「超出可接受秒数」同档拒掉。
    if !total.is_finite() || total > limits::MAX_TIME_SECS {
        return Err(CODE_SEEK_TARGET);
    }
    Ok(total as u64)
}

// ── 测试 ────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::{
        cm_static_outputs, code_desc, declared_outputs, dispatch, esc, fault_xml, limits,
        parse_envelope, parse_rel_time, parse_volume, rejected_code, response_xml, Outputs,
        CM_PROTOCOL_INFO, CODE_ACTION_FAILED, CODE_GENERAL_ERROR, CODE_INSTANCE_ID,
        CODE_INVALID_ACTION, CODE_INVALID_ARGS, CODE_NOT_IMPLEMENTED, CODE_PLAY_SPEED,
        CODE_SEEK_TARGET, CODE_TRANSITION,
    };
    use crate::dlna::model::ServiceKind;
    use crate::dlna::mpv::MpvClient;
    use crate::dlna::renderer::{Reject, Renderer};
    use std::sync::Arc;

    // ── 模板片段夹具 ────────────────────────────────────
    // ✓ 只是注入给 `scpd_xml` 测试臂的**片段**，全文唯一来源是 `scpd` 的三份 SCPD 常量。
    //   覆盖面按判据取：兜底要读到的 out 参数、拒绝表要命中的动作、显式表要命中的 in 参数。
    pub const AVT_SCPD: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<scpd xmlns="urn:schemas-upnp-org:service-1-0"><actionList>
  <action><name>SetAVTransportURI</name><argumentList>
    <argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
    <argument><name>CurrentURI</name><direction>in</direction><relatedStateVariable>AVTransportURI</relatedStateVariable></argument>
    <argument><name>CurrentURIMetaData</name><direction>in</direction><relatedStateVariable>AVTransportURIMetaData</relatedStateVariable></argument>
  </argumentList></action>
  <action><name>SetNextAVTransportURI</name><argumentList>
    <argument><name>NextURI</name><direction>in</direction><relatedStateVariable>NextAVTransportURI</relatedStateVariable></argument>
  </argumentList></action>
  <action><name>GetTransportInfo</name><argumentList>
    <argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
    <argument><name>CurrentTransportState</name><direction>out</direction><relatedStateVariable>TransportState</relatedStateVariable></argument>
    <argument><name>CurrentTransportStatus</name><direction>out</direction><relatedStateVariable>TransportStatus</relatedStateVariable></argument>
    <argument><name>CurrentSpeed</name><direction>out</direction><relatedStateVariable>TransportPlaySpeed</relatedStateVariable></argument>
  </argumentList></action>
  <action><name>GetQueueInfo</name><argumentList>
    <argument><name>QueueLength</name><direction>out</direction><relatedStateVariable>QueueLength</relatedStateVariable></argument>
  </argumentList></action>
</actionList></scpd>"#;

    pub const RC_SCPD: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<scpd xmlns="urn:schemas-upnp-org:service-1-0"><actionList>
  <action><name>GetVolume</name><argumentList>
    <argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
    <argument><name>Channel</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_Channel</relatedStateVariable></argument>
    <argument><name>CurrentVolume</name><direction>out</direction><relatedStateVariable>Volume</relatedStateVariable></argument>
  </argumentList></action>
  <action><name>SetVolume</name><argumentList>
    <argument><name>DesiredVolume</name><direction>in</direction><relatedStateVariable>Volume</relatedStateVariable></argument>
  </argumentList></action>
  <action><name>GetMute</name><argumentList>
    <argument><name>CurrentMute</name><direction>out</direction><relatedStateVariable>Mute</relatedStateVariable></argument>
  </argumentList></action>
  <action><name>GetLoudness</name><argumentList>
    <argument><name>CurrentLoudness</name><direction>out</direction><relatedStateVariable>Loudness</relatedStateVariable></argument>
  </argumentList></action>
  <action><name>GetVolumeDBRange</name><argumentList>
    <argument><name>MinValue</name><direction>out</direction><relatedStateVariable>VolumeDB</relatedStateVariable></argument>
    <argument><name>MaxValue</name><direction>out</direction><relatedStateVariable>VolumeDB</relatedStateVariable></argument>
  </argumentList></action>
</actionList></scpd>"#;

    pub const CM_SCPD: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<scpd xmlns="urn:schemas-upnp-org:service-1-0"><actionList>
  <action><name>GetProtocolInfo</name><argumentList>
    <argument><name>Source</name><direction>out</direction><relatedStateVariable>SourceProtocolInfo</relatedStateVariable></argument>
    <argument><name>Sink</name><direction>out</direction><relatedStateVariable>SinkProtocolInfo</relatedStateVariable></argument>
  </argumentList></action>
  <action><name>GetCurrentConnectionIDs</name><argumentList>
    <argument><name>ConnectionIDs</name><direction>out</direction><relatedStateVariable>CurrentConnectionIDs</relatedStateVariable></argument>
  </argumentList></action>
  <action><name>GetCurrentConnectionInfo</name><argumentList>
    <argument><name>ConnectionID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_ConnectionID</relatedStateVariable></argument>
    <argument><name>RcsID</name><direction>out</direction><relatedStateVariable>A_ARG_TYPE_RcsID</relatedStateVariable></argument>
    <argument><name>AVTransportID</name><direction>out</direction><relatedStateVariable>A_ARG_TYPE_AVTransportID</relatedStateVariable></argument>
    <argument><name>ProtocolInfo</name><direction>out</direction><relatedStateVariable>A_ARG_TYPE_ProtocolInfo</relatedStateVariable></argument>
    <argument><name>PeerConnectionManager</name><direction>out</direction><relatedStateVariable>A_ARG_TYPE_ConnectionManager</relatedStateVariable></argument>
    <argument><name>PeerConnectionID</name><direction>out</direction><relatedStateVariable>A_ARG_TYPE_ConnectionID</relatedStateVariable></argument>
    <argument><name>Direction</name><direction>out</direction><relatedStateVariable>A_ARG_TYPE_Direction</relatedStateVariable></argument>
    <argument><name>Status</name><direction>out</direction><relatedStateVariable>A_ARG_TYPE_ConnectionStatus</relatedStateVariable></argument>
  </argumentList></action>
</actionList></scpd>"#;

    // ── 报文夹具 ────────────────────────────────────────
    // 形态取自网易云音乐 / BubbleUPnP 一类控制点：签名 URL 的 `&` 转义、DIDL 整段二次转义、
    // `Play` 带 `Speed`。判据面在「动作名与入参提取」，不在逐字节的报文还原。
    const REQ_SET_URI: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/"><s:Body><u:SetAVTransportURI xmlns:u="urn:schemas-upnp-org:service:AVTransport:1"><InstanceID>0</InstanceID><CurrentURI>http://192.168.1.9:10000/song/123.mp3?br=320&amp;sig=ab%2Fcd</CurrentURI><CurrentURIMetaData>&lt;DIDL-Lite xmlns="urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/"&gt;&lt;dc:title&gt;夜曲&lt;/dc:title&gt;&lt;res protocolInfo="http-get:*:audio/mpeg:*"&gt;http://192.168.1.9:10000/song/123.mp3&lt;/res&gt;&lt;/DIDL-Lite&gt;</CurrentURIMetaData></u:SetAVTransportURI></s:Body></s:Envelope>"#;

    const REQ_PLAY: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/"><s:Body><u:Play xmlns:u="urn:schemas-upnp-org:service:AVTransport:1"><InstanceID>0</InstanceID><Speed>1</Speed></u:Play></s:Body></s:Envelope>"#;

    fn renderer() -> Arc<Renderer> {
        // 渲染腿取桩体（判据见 `mpv::MpvClient::stubbed`）：本模块测的是分发与出码。
        Renderer::new(Arc::new(MpvClient::stubbed()))
    }

    /// 按控制点形态拼一条请求（命名空间只作还原，分发用的服务身份来自调用侧的 `svc`）。
    fn request(svc: ServiceKind, action: &str, args: &[(&str, &str)]) -> String {
        let mut inner = String::new();
        for (name, value) in args {
            inner.push_str(&format!("<{name}>{value}</{name}>"));
        }
        let ns = super::service_ns(svc);
        format!(
            r#"<?xml version="1.0" encoding="utf-8"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:{action} xmlns:u="{ns}">{inner}</u:{action}></s:Body></s:Envelope>"#
        )
    }

    /// 判据：控制点形态的报文必须拆出「动作名 + 入参表」——`&amp;` 解成 `&`、
    ///   DIDL 的转义文本解成可读串、参数名大小写不敏感、缺席读成空串。
    /// 可证伪：把 `arg` 的 `eq_ignore_ascii_case` 换成 `==`，或删掉 `text().trim()` ⇒ 转红。
    #[test]
    fn phone_fixtures_yield_action_name_and_argument_map() {
        let set = parse_envelope(REQ_SET_URI).expect("SetAVTransportURI 报文必须解析成功");
        assert_eq!(set.action, "SetAVTransportURI");
        assert_eq!(set.arg("InstanceID"), "0");
        assert_eq!(
            set.arg("CurrentURI"),
            "http://192.168.1.9:10000/song/123.mp3?br=320&sig=ab%2Fcd",
            "签名 URL 的 & 必须被解出来"
        );
        let meta = set.arg("CurrentURIMetaData");
        assert!(
            meta.starts_with("<DIDL-Lite"),
            "元数据解出来是未转义的 XML：{meta}"
        );
        assert!(
            meta.contains("<dc:title>夜曲</dc:title>"),
            "标题段缺席：{meta}"
        );
        assert_eq!(set.arg("NoSuchArg"), "", "缺席参数必须读成空串");

        let play = parse_envelope(REQ_PLAY).expect("Play 报文必须解析成功");
        assert_eq!(play.action, "Play");
        assert_eq!(play.arg("speed"), "1", "参数名大小写必须不敏感");
    }

    /// 判据：信封形态问题一律 500，且必须**逐类**命中（无 Body、两个 Body、空 Body、
    ///   Body 里多子元素、根不是 Envelope）；而非 XML / 空请求走的是「读不懂」那条臂。
    /// ✓ 形态档的夹具本身必须是**合法 XML**（前缀全部声明）。
    /// ✗ 不得拿一条解析就失败的串当形态判据——「解析器先报错」会让形态分支的覆盖假绿。
    /// 可证伪：把 `find_unique_child` 改成「取第一个」⇒ 两个 Body / 多子元素两条转红。
    #[test]
    fn malformed_envelopes_all_fail_as_action_failed() {
        let avt_ns = "urn:schemas-upnp-org:service:AVTransport:1";
        let head = format!(
            r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" xmlns:u="{avt_ns}">"#
        );
        let shape_cases = [
            ("无 Body", format!("{head}</s:Envelope>")),
            (
                "两个 Body",
                format!("{head}<s:Body><u:Play/></s:Body><s:Body><u:Stop/></s:Body></s:Envelope>"),
            ),
            ("空 Body", format!("{head}<s:Body></s:Body></s:Envelope>")),
            (
                "多子元素",
                format!("{head}<s:Body><u:Play/><u:Stop/></s:Body></s:Envelope>"),
            ),
            (
                "根不是 Envelope",
                format!(
                    r#"<w:Wrapper xmlns:w="http://schemas.xmlsoap.org/soap/envelope/" xmlns:u="{avt_ns}"><w:Body><u:Play/></w:Body></w:Wrapper>"#
                ),
            ),
        ];
        for (label, body) in shape_cases {
            assert!(
                roxmltree::Document::parse(&body).is_ok(),
                "{label} 的夹具本身不是合法 XML，形态判据会假绿"
            );
            let err = parse_envelope(&body).expect_err("形态不合的信封必须解析失败");
            assert_eq!(err, CODE_ACTION_FAILED, "{label} 的出码不是 500");
        }
        for (label, body) in [
            ("非 XML", "this is not xml <<".to_string()),
            ("空请求", String::new()),
        ] {
            let err = parse_envelope(&body).expect_err("读不懂的请求体必须解析失败");
            assert_eq!(err, CODE_ACTION_FAILED, "{label} 的出码不是 500");
        }
    }

    /// 判据：模板里没有的动作 → 401 Invalid Action，且**服务是区分的**（AVT 的 `Play`
    ///   发到 RC 路径同样按 RC 判定）；701 只留给「模板里有但按排除项不做」。
    /// 可证伪：把 `route` 的服务分支去掉（三服务共用一张表）⇒ 末条断言转红；
    ///   把末档换回 701 ⇒ 两条断言同时转红。
    #[tokio::test]
    async fn undeclared_action_returns_invalid_action() {
        let r = renderer();
        let err = dispatch(
            ServiceKind::Avt,
            &request(ServiceKind::Avt, "Browse", &[("InstanceID", "0")]),
            &r,
            None,
        )
        .await
        .expect_err("ContentDirectory 的动作在接收端不存在");
        assert_eq!(err.code, CODE_INVALID_ACTION);
        assert_eq!(err.description, "Invalid Action");

        let err = dispatch(
            ServiceKind::Rc,
            &request(ServiceKind::Rc, "Play", &[]),
            &r,
            None,
        )
        .await
        .expect_err("Play 不属于 RenderingControl");
        assert_eq!(err.code, CODE_INVALID_ACTION, "动作表必须按服务分域");
    }

    /// 判据：装配漏接的形态（模板为空 / 模板读不懂）必须读成「动作不存在」，
    ///   由 `get_fallback` 的 `ok_or` 落到未声明档，✗ 不得伪装成形态错 500 或空出参成功。
    /// 可证伪：把 `declared_outputs` 解析失败腿从 `.ok()?` 改成回空表 ⇒ 两条断言同时转红
    ///   （漏接会被答成「成功且无字段」）。
    #[test]
    fn unwired_template_reads_as_undeclared() {
        assert!(
            declared_outputs("", "GetVolume").is_none(),
            "空模板不得读成「有动作且无出参」"
        );
        assert!(
            declared_outputs("<scpd><action><name>", "GetVolume").is_none(),
            "读不懂的模板与「没有该动作」必须同档"
        );
    }

    /// 判据：队列族 / 分贝族 / 预设族 → 701，`SetNextAVTransportURI` → 708，
    ///   且**拒绝表在兜底之前**（`GetQueueInfo` 在模板里声明了，仍不得走兜底）。
    /// 可证伪：把 `route` 里两张表的次序调换 ⇒ `GetQueueInfo` 变成 501（走到兜底）而转红。
    #[tokio::test]
    async fn queue_and_decibel_families_are_rejected_before_fallback() {
        assert!(
            declared_outputs(AVT_SCPD, "GetQueueInfo").is_some(),
            "夹具必须声明该动作，否则本判据自证"
        );
        let r = renderer();
        for action in ["GetQueueInfo", "RemoveAllTracksFromQueue", "Next"] {
            let err = dispatch(
                ServiceKind::Avt,
                &request(ServiceKind::Avt, action, &[]),
                &r,
                None,
            )
            .await
            .expect_err("排除项动作必须被拒");
            assert_eq!(err.code, CODE_GENERAL_ERROR, "{action} 的码不对");
        }
        let err = dispatch(
            ServiceKind::Rc,
            &request(ServiceKind::Rc, "GetVolumeDBRange", &[]),
            &r,
            None,
        )
        .await
        .expect_err("分贝族必须被拒");
        assert_eq!(err.code, CODE_GENERAL_ERROR);

        let err = dispatch(
            ServiceKind::Avt,
            &request(ServiceKind::Avt, "SetNextAVTransportURI", &[]),
            &r,
            None,
        )
        .await
        .expect_err("无队列 ⇒ 转换不可用");
        assert_eq!(
            err.code, CODE_TRANSITION,
            "SetNextAVTransportURI 必须回 708"
        );
    }

    /// 判据：模板声明的 `Get*` 必须走兜底分支——出参表逐条取自模板的 `relatedStateVariable`
    ///   （顺序 = 声明顺序），且**只取 out**；模板里没有的 `Get*` 按未声明出 401 而不是走兜底。
    /// 可证伪：把 `direction != "out"` 的判定删掉 ⇒ in 参数混进表里而转红；
    ///   把模板解析的 `argument` 取成直接子节点 ⇒ 表变空而转红。
    #[test]
    fn fallback_reads_out_arguments_from_the_template() {
        let decl = declared_outputs(RC_SCPD, "GetVolume").expect("GetVolume 在模板里");
        assert_eq!(
            decl,
            vec![("CurrentVolume".to_string(), "Volume".to_string())]
        );

        let info =
            declared_outputs(AVT_SCPD, "GetTransportInfo").expect("GetTransportInfo 在模板里");
        assert_eq!(
            info,
            vec![
                (
                    "CurrentTransportState".to_string(),
                    "TransportState".to_string()
                ),
                (
                    "CurrentTransportStatus".to_string(),
                    "TransportStatus".to_string()
                ),
                ("CurrentSpeed".to_string(), "TransportPlaySpeed".to_string()),
            ],
            "出参顺序与关联量必须照模板声明"
        );
        assert!(declared_outputs(AVT_SCPD, "GetNoSuchThing").is_none());
        assert_eq!(rejected_code("GetQueueInfo"), Some(CODE_GENERAL_ERROR));
    }

    /// 判据：兜底走到「声明了但状态机没这个量」时出 501，✗ 不得回空串冒充合法值；
    ///   而 `Get` 前缀救不了未声明的动作——模板里没有就按未声明出码，不得进兜底。
    /// 可证伪：把 `ok_or(CODE_NOT_IMPLEMENTED)` 换成 `unwrap_or_default()` ⇒ 首条返回 Ok 而转红；
    ///   把兜底入口改成「凡 Get 都试」⇒ 第二条转红。
    #[tokio::test]
    async fn declared_get_without_state_is_not_implemented() {
        let r = renderer();
        let err = dispatch(
            ServiceKind::Rc,
            &request(ServiceKind::Rc, "GetLoudness", &[]),
            &r,
            None,
        )
        .await
        .expect_err("状态机不持有 Loudness 这个量");
        assert_eq!(err.code, CODE_NOT_IMPLEMENTED, "模板声明 + 无状态 ⇒ 501");
        assert_eq!(err.description, "Action Not Implemented");

        let err = dispatch(
            ServiceKind::Avt,
            &request(ServiceKind::Avt, "GetVolume", &[]),
            &r,
            None,
        )
        .await
        .expect_err("AVT 模板里没有 GetVolume");
        assert_eq!(err.code, CODE_INVALID_ACTION, "未声明的 Get 不得走兜底");
    }

    /// 判据：兜底把状态机现值**原样**装栈——出参名取模板的 `name`、取值键取同一 `argument` 的
    ///   `relatedStateVariable`，且回的是协议形态串（音量十进制、布尔 `0/1`、状态名全大写）。
    /// ✓ 本层不得换算或格式化（换算归状态机，两处各做必然不一致）。
    /// 可证伪：把 `state_var(svc, &var)` 改成 `state_var(svc, &name)`（按响应参数名取值）⇒
    ///   后两条断言转红（`TransportState` 一族的别名靠运气，`RelativeTimePosition` 必空）；
    ///   在本层把秒换算成 `HH:MM:SS` ⇒ 音量与布尔两条形态断言转红。
    /// 可证伪（现值档）：把兜底读出的值换成初值常量 ⇒ 最后那条「改过之后读新值」的断言转红。
    #[tokio::test]
    async fn fallback_answers_with_protocol_shaped_state_values() {
        let r = renderer();
        let xml = dispatch(
            ServiceKind::Rc,
            &request(ServiceKind::Rc, "GetMute", &[]),
            &r,
            None,
        )
        .await
        .expect("Mute 是状态机持有的量");
        assert!(
            xml.contains("<CurrentMute>0</CurrentMute>")
                || xml.contains("<CurrentMute>1</CurrentMute>"),
            "布尔必须回 0/1：{xml}"
        );

        let xml = dispatch(
            ServiceKind::Rc,
            &request(ServiceKind::Rc, "GetVolume", &[]),
            &r,
            None,
        )
        .await
        .expect("Volume 是状态机持有的量");
        assert!(
            xml.contains("<CurrentVolume>100</CurrentVolume>"),
            "音量必须回 0–100 十进制（初值满音量）：{xml}"
        );

        // 现值跟随：只有兜底真去读状态机才会变成 37，写死初值档的实现在这里必红。
        r.set_volume(37, "Master").await.expect("桩体接音量");
        let xml = dispatch(
            ServiceKind::Rc,
            &request(ServiceKind::Rc, "GetVolume", &[]),
            &r,
            None,
        )
        .await
        .expect("Volume 是状态机持有的量");
        assert!(
            xml.contains("<CurrentVolume>37</CurrentVolume>"),
            "兜底必须回改后的现值：{xml}"
        );

        let xml = dispatch(
            ServiceKind::Avt,
            &request(ServiceKind::Avt, "GetTransportInfo", &[]),
            &r,
            None,
        )
        .await
        .expect("传输状态三档都由状态机供给");
        assert!(
            xml.contains("<CurrentTransportState>NO_MEDIA_PRESENT</CurrentTransportState>"),
            "出参名 CurrentXxx 必须由 relatedStateVariable 取值：{xml}"
        );
        assert!(
            xml.contains("<CurrentSpeed>1</CurrentSpeed>"),
            "倍速现值必须原样上栈：{xml}"
        );
    }

    /// 判据：`GetCurrentConnectionInfo` 的出参全是参数局部量 ⇒ 必须由静态表答，
    ///   ✗ 不得走兜底（走兜底就是 501，控制点看不到连接信息）。
    ///   ✓ 出参里的 `ProtocolInfo` 只能由 `CM_PROTOCOL_INFO` 装配，而该常量必须等于模板
    ///   `SinkProtocolInfo` 清单的**首项**——✗ 两侧都不得再写字面量（写死字面量的对账臂
    ///   对「清单换首档」永远绿，正是它守不住的那类漂移）。
    /// 可证伪：删掉 `cm_static_outputs` 的分支 ⇒ 该动作落到兜底转成 501 而红；把 `scpd` 里
    ///   `CM_SINK_PROTOCOL_INFO` 的首档与次档对调 ⇒ 首项派生那条当场转红（改完还原）。
    #[tokio::test]
    async fn connection_manager_getters_answer_without_state() {
        let r = renderer();
        let xml = dispatch(
            ServiceKind::Cm,
            &request(ServiceKind::Cm, "GetCurrentConnectionInfo", &[]),
            &r,
            None,
        )
        .await
        .expect("静态表必须应答");
        assert!(
            xml.contains("<Direction>Input</Direction>"),
            "缺 Direction：{xml}"
        );
        assert!(
            xml.contains("<PeerConnectionID>-1</PeerConnectionID>"),
            "缺 PeerConnectionID"
        );
        assert!(
            xml.contains(&format!("<ProtocolInfo>{CM_PROTOCOL_INFO}</ProtocolInfo>")),
            "出参必须由那枚唯一常量装配：{xml}"
        );
        // 首项派生：装配期现值必须逐字等于服务模板 `SinkProtocolInfo` 清单的首项。
        assert_eq!(
            CM_PROTOCOL_INFO,
            crate::dlna::scpd::CM_SINK_PROTOCOL_INFO
                .split(',')
                .next()
                .unwrap(),
            "协议串是模板 sink 清单的首项，✗ 不是另写一份字面量——清单首档一改本常量必须同批改；\
             逐字严格等值，✗ 不得加 trim 给空白漂移留宽容位"
        );
        assert_eq!(
            cm_static_outputs(ServiceKind::Avt, "GetCurrentConnectionInfo"),
            None,
            "静态表只对 CM 生效"
        );

        let xml = dispatch(
            ServiceKind::Cm,
            &request(ServiceKind::Cm, "GetProtocolInfo", &[]),
            &r,
            None,
        )
        .await
        .expect("Sink 是状态机的量，兜底必须答得出");
        assert!(
            xml.contains(crate::dlna::scpd::CM_SINK_PROTOCOL_INFO),
            "sink 现值必须逐字来自服务模板侧那一份清单：{xml}"
        );
    }

    /// 判据：故障信封逐字节对齐 UPnP 形态——`faultcode` 为 `s:Client`、`faultstring` 恒为
    ///   `UPnPError`、错误码与描述装在 `urn:schemas-upnp-org:control-1-0` 的 `UPnPError` 里。
    /// 可证伪：把命名空间写成 `urn:schemas-upnp-org:service-1-0` 或漏 `<detail>` ⇒ 整串不等。
    #[test]
    fn fault_envelope_is_byte_exact() {
        let want = "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body><s:Fault><faultcode>s:Client</faultcode><faultstring>UPnPError</faultstring><detail><UPnPError xmlns=\"urn:schemas-upnp-org:control-1-0\"><errorCode>701</errorCode><errorDescription>General Error</errorDescription></UPnPError></detail></s:Fault></s:Body></s:Envelope>";
        assert_eq!(fault_xml(701, "General Error"), want);
        // 描述里的尖括号与 & 必须被转义，码值必须原样上协议（✗ 不得归一成 500）。
        let want_esc = "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body><s:Fault><faultcode>s:Client</faultcode><faultstring>UPnPError</faultstring><detail><UPnPError xmlns=\"urn:schemas-upnp-org:control-1-0\"><errorCode>401</errorCode><errorDescription>Invalid &lt;Action&gt; &amp; co</errorDescription></UPnPError></detail></s:Fault></s:Body></s:Envelope>";
        assert_eq!(fault_xml(401, "Invalid <Action> & co"), want_esc);
    }

    /// 判据：响应信封的命名空间 = 该服务的 serviceType，元素名 = `动作名Response`，
    ///   出参名不带前缀、值一律转义（含回显的 DIDL 双重转义）。
    /// 可证伪：把 `service_ns` 的 RC 串写错一位 ⇒ 第一条断言转红。
    #[test]
    fn response_envelope_shape_and_escaping() {
        let xml = response_xml(
            ServiceKind::Cm,
            "GetProtocolInfo",
            &Outputs::from([("Sink".to_string(), "a<b>&c\"d'e".to_string())]),
        );
        assert!(xml.contains(r#"<u:GetProtocolInfoResponse xmlns:u="urn:schemas-upnp-org:service:ConnectionManager:1">"#), "{xml}");
        assert!(
            xml.contains("<Sink>a&lt;b&gt;&amp;c&quot;d&apos;e</Sink>"),
            "值未转义：{xml}"
        );
        assert!(xml.ends_with("</u:GetProtocolInfoResponse></s:Body></s:Envelope>"));
        assert_eq!(esc("<a & b>"), "&lt;a &amp; b&gt;");
    }

    /// 判据：显式动作成功后返回**完整**信封，且写动作按模板不带出参。
    /// ✓ 被状态机拒绝的写动作必须把状态机的码原样上栈（本层不改判、也不伪造成功）。
    /// 可证伪：让 `dispatch` 只回片段（漏掉信封）⇒ 信封计数断言转红；
    ///   在本层把「无媒体的 Play」改判成 500 或成功 ⇒ 末条断言转红。
    #[tokio::test]
    async fn explicit_writers_answer_empty_response_body() {
        let r = renderer();
        // 空 URI = 「清空」语义：无媒体初值上状态机直接回成功且不碰渲染腿。
        let xml = dispatch(
            ServiceKind::Avt,
            &request(
                ServiceKind::Avt,
                "SetAVTransportURI",
                &[("InstanceID", "0"), ("CurrentURI", "")],
            ),
            &r,
            None,
        )
        .await
        .expect("清空装载必须成功");
        assert!(xml.contains(r#"<u:SetAVTransportURIResponse xmlns:u="urn:schemas-upnp-org:service:AVTransport:1"></u:SetAVTransportURIResponse>"#), "{xml}");
        assert!(xml.starts_with("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<s:Envelope"));
        assert_eq!(xml.matches("<s:Envelope").count(), 1, "信封唯一");
        assert_eq!(xml.matches("<s:Body>").count(), 1, "Body 唯一");

        let err = dispatch(ServiceKind::Avt, REQ_PLAY, &r, None)
            .await
            .expect_err("无媒体时 Play 由状态机拒");
        assert_eq!(
            err.code,
            Reject::NoTransition.code(),
            "状态转移码的唯一写者是状态机"
        );
    }

    /// 判据：越面装载沿完整 SOAP 链落到分发层就是 `707 / "Invalid CurrentURI"` 的故障——
    ///   出码点在状态机（`renderer::uri_allowed`），但透传链（`avt_action` → `fault` →
    ///   `fault_xml`）成不成立只能真打 `dispatch` 判，`code_desc` 的文本对账证不了上线。
    /// 可证伪：把 `Reject::BadUri.fault()` 的码改掉 ⇒ 首条断言转红；摘掉 `code_desc` 的
    ///   707 行 ⇒ 描述断言转红（退成兜底 "General Error"）。
    #[tokio::test]
    async fn out_of_scope_uri_faults_as_707_through_dispatch() {
        let r = renderer();
        let err = dispatch(
            ServiceKind::Avt,
            &request(
                ServiceKind::Avt,
                "SetAVTransportURI",
                &[("InstanceID", "0"), ("CurrentURI", "file:///C:/x")],
            ),
            &r,
            None,
        )
        .await
        .expect_err("越面 URI 必须在分发层被拒");
        assert_eq!(err.code, Reject::BadUri.code(), "上线码必须是 707 档");
        assert_eq!(
            err.description, "Invalid CurrentURI",
            "描述串不得退成兜底 General Error"
        );
    }

    /// 判据：`SetAVTransportURI` 带对端地址 ⇒ 来源随装载落进状态机快照；不带对端 ⇒ 既不写也不清。
    /// 依据：来源的写点只有 `renderer::set_source` 一处，装配漏穿线时的现象是「装载成功、
    ///   响应正常、来源恒为未知」，控制点侧看不出任何异常，只能由本条在分发层钉住。
    /// 可证伪：删掉 `avt_action` 的 `set_source` 调用 ⇒ 首条断言转红；
    ///   把「无对端」也写成清空（`set_source(None)`）⇒ 第二条断言转红。
    #[tokio::test]
    async fn set_uri_records_the_calling_peer() {
        let r = renderer();
        let load = request(
            ServiceKind::Avt,
            "SetAVTransportURI",
            &[
                ("InstanceID", "0"),
                ("CurrentURI", "http://192.168.1.9:8000/a.mp3"),
            ],
        );
        dispatch(ServiceKind::Avt, &load, &r, Some("192.168.1.9:51234"))
            .await
            .expect("带来源的装载必须成功");
        assert_eq!(
            r.snapshot().source.as_deref(),
            Some("192.168.1.9:51234"),
            "对端地址要随 SetAVTransportURI 入表"
        );

        dispatch(ServiceKind::Avt, &load, &r, None)
            .await
            .expect("取不到对端的装载同样是成功");
        assert_eq!(
            r.snapshot().source.as_deref(),
            Some("192.168.1.9:51234"),
            "取不到对端不得被当成「清空来源」"
        );
    }

    /// 判据：入参校验的出码逐档钉住——`InstanceID` 非 0 → 710、非数字 → 402、
    ///   倍速非 1 → 717、单位非 REL_TIME 或目标解不出 → 712、音量/静音形态错 → 402；
    ///   而 `InstanceID` 空串、单位小写、带小数的目标、缺 Channel 的合法音量都必须放行，
    ///   放行后的出码必须等于状态机给的那枚（分层判据的可执行面）。
    /// 可证伪：把 `check_instance` 的 `is_empty()` 早退删掉 ⇒ 空串档位转红；
    ///   在本层替状态机判通道（把缺省 Channel 当 Master）⇒ 通道档转红。
    #[tokio::test]
    async fn argument_validation_maps_to_codes() {
        let r = renderer();
        let avt = |action: &str, args: &[(&str, &str)]| request(ServiceKind::Avt, action, args);
        let rc = |action: &str, args: &[(&str, &str)]| request(ServiceKind::Rc, action, args);

        let err = dispatch(
            ServiceKind::Avt,
            &avt("Play", &[("InstanceID", "2")]),
            &r,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, CODE_INSTANCE_ID);
        let err = dispatch(
            ServiceKind::Avt,
            &avt("Play", &[("InstanceID", "x")]),
            &r,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, CODE_INVALID_ARGS);

        let err = dispatch(
            ServiceKind::Avt,
            &avt("Play", &[("Speed", "1.5")]),
            &r,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.code, CODE_PLAY_SPEED,
            "无倍速通道 ⇒ 717，不得静默按常速"
        );

        let err = dispatch(
            ServiceKind::Avt,
            &avt("Seek", &[("Unit", "ABS_TIME"), ("Target", "00:00:10")]),
            &r,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, CODE_SEEK_TARGET);
        let err = dispatch(
            ServiceKind::Avt,
            &avt("Seek", &[("Unit", "REL_TIME"), ("Target", "-5")]),
            &r,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, CODE_SEEK_TARGET, "负目标不得钳成 0");

        // 单位大小写与小数目标：本层放行 ⇒ 出码来自状态机（无媒体 ⇒ 转换不可用）。
        for args in [
            [("Unit", "rel_time"), ("Target", "00:01:30")].as_slice(),
            [("Target", "12.5")].as_slice(),
        ] {
            let err = dispatch(ServiceKind::Avt, &avt("Seek", args), &r, None)
                .await
                .expect_err("无媒体时定位由状态机拒");
            assert_ne!(
                err.code, CODE_SEEK_TARGET,
                "放行档不得被本层判成 712：{args:?}"
            );
            assert_eq!(
                err.code,
                Reject::NoTransition.code(),
                "放行后由状态机出码：{args:?}"
            );
        }

        let err = dispatch(
            ServiceKind::Rc,
            &rc("SetVolume", &[("DesiredVolume", "loud")]),
            &r,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, CODE_INVALID_ARGS);
        let err = dispatch(
            ServiceKind::Rc,
            &rc("SetMute", &[("DesiredMute", "maybe")]),
            &r,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, CODE_INVALID_ARGS);
        // 合法形态由本层放行；通道语义在状态机 ⇒ Channel 缺省由它出码，本层不猜。
        let err = dispatch(
            ServiceKind::Rc,
            &rc("SetVolume", &[("DesiredVolume", "35")]),
            &r,
            None,
        )
        .await
        .expect_err("通道缺省不是 Master");
        assert_eq!(
            err.code,
            Reject::BadChannel.code(),
            "合法音量必须由本层放行、通道码归状态机"
        );
        dispatch(
            ServiceKind::Rc,
            &rc(
                "SetVolume",
                &[("DesiredVolume", "35"), ("Channel", "Master")],
            ),
            &r,
            None,
        )
        .await
        .expect("合法音量 + Master 通道必须放行");
        // 越界形态：本层放行 ⇒ 402 来自状态机（`Reject::BadVolume`）。
        let err = dispatch(
            ServiceKind::Rc,
            &rc(
                "SetVolume",
                &[("DesiredVolume", "101"), ("Channel", "Master")],
            ),
            &r,
            None,
        )
        .await
        .expect_err("越界音量必须由状态机拒");
        assert_eq!(
            err.code, CODE_INVALID_ARGS,
            "越界值是本层放行、状态机出码，✗ 不是形态错"
        );
        assert_eq!(err.description, "Invalid Args", "描述串仍由码派生");
        dispatch(
            ServiceKind::Rc,
            &rc("SetMute", &[("DesiredMute", "0"), ("Channel", "master")]),
            &r,
            None,
        )
        .await
        .expect("0/1 形态的布尔放行");
    }

    /// 判据：上界外的 `REL_TIME` 一律 712，✗ 不得交给 `as u64` 的饱和行为产出一个「合法」目标；
    ///   界内取值（含恰压线）照常放行。
    /// 可证伪：摘掉 `parse_rel_time` 尾部的上界判定 ⇒ 三条界外断言一起转红（`u64::MAX` 与
    ///   `u64::MAX` 同值正是漏判的样子）；把判定改成 `>=` ⇒ 恰压线那条转红。
    /// 位置：数值口径在 `model::limits::MAX_TIME_SECS`，本用例只验判定腿。
    #[test]
    fn rel_time_upper_bound_rejects_absurd_targets() {
        assert_eq!(parse_rel_time("01:00:30").unwrap(), 3630, "界内不受影响");
        assert_eq!(
            parse_rel_time(&limits::MAX_TIME_SECS.to_string()).unwrap(),
            limits::MAX_TIME_SECS as u64,
            "恰在界上必须放行"
        );
        // 压线 +1 秒。
        assert_eq!(
            parse_rel_time(&(limits::MAX_TIME_SECS + 1.0).to_string()),
            Err(CODE_SEEK_TARGET)
        );
        // 段数堆出来的天文数字：每段都合法，累计远超上界（无上界时 `as u64` 饱和成 `u64::MAX`）。
        let piled = "9:9:9:9:9:9:9:9:9:9:9:9:9:9:9:9:9:9:9:9";
        assert_eq!(parse_rel_time(piled), Err(CODE_SEEK_TARGET), "段数不是上界");
        // 每段都有限、累计溢出成 inf：单段 `is_finite` 那条腿放行的就是这一档。
        assert_eq!(
            parse_rel_time("1e308:1e308:1e308"),
            Err(CODE_SEEK_TARGET),
            "累计 inf 不得过 `as u64`"
        );
    }

    /// 判据：`parse_volume` 只判「能不能解成 `u8`」，101–255 必须放行给状态机出界定的码。
    /// 可证伪：在本层顺手加 `v > 100` 的判界 ⇒ `101` / `255` 两条从 `Ok` 转 `Err` 而红
    ///   （同时让 `renderer::set_volume` 那条腿不可达，两层出码口径分叉）。
    #[test]
    fn volume_parsing_stops_at_the_type_boundary() {
        assert_eq!(parse_volume("0"), Ok(0));
        assert_eq!(parse_volume("100"), Ok(100));
        assert_eq!(parse_volume("101"), Ok(101), "越界值归状态机");
        assert_eq!(parse_volume("255"), Ok(255));
        assert_eq!(
            parse_volume("256"),
            Err(CODE_INVALID_ARGS),
            "装不进类型才是形态错"
        );
        assert_eq!(parse_volume("loud"), Err(CODE_INVALID_ARGS));
    }

    /// 判据：服务身份只认调用侧从 URL 路径定出的 `svc`，与信封里的命名空间写法无关；
    ///   标签名解析必须前缀无关（默认命名空间 / 无 `s:` 与 `u:` 前缀同样解得出动作与入参）。
    /// 可证伪：把 `route` 改成按信封里的 `xmlns:u` 反推服务 ⇒ 首条转红；
    ///   把 `find_unique_child` / `parse_envelope` 的标签比较改成要求前缀 ⇒ 后两条转红。
    #[tokio::test]
    async fn namespace_variants_do_not_change_the_service_identity() {
        let r = renderer();
        // AVT 命名空间的 Play 发到 RC 服务腿：按 RC 判定 ⇒ 模板里没有 ⇒ 未声明。
        let avt_play = request(ServiceKind::Avt, "Play", &[("InstanceID", "0")]);
        let err = dispatch(ServiceKind::Rc, &avt_play, &r, None)
            .await
            .expect_err("服务身份来自调用侧，不来自信封");
        assert_eq!(err.code, CODE_INVALID_ACTION);

        // 默认命名空间（不带 `s:` / `u:` 前缀）的控制点报文。
        let plain = concat!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>",
            "<Envelope xmlns=\"http://schemas.xmlsoap.org/soap/envelope/\">",
            "<Body><SetAVTransportURI xmlns=\"urn:schemas-upnp-org:service:AVTransport:1\">",
            "<InstanceID>0</InstanceID><CurrentURI></CurrentURI>",
            "</SetAVTransportURI></Body></Envelope>"
        );
        let xml = dispatch(ServiceKind::Avt, plain, &r, None)
            .await
            .expect("默认命名空间必须照常解析");
        assert!(xml.contains(r#"<u:SetAVTransportURIResponse xmlns:u="urn:schemas-upnp-org:service:AVTransport:1">"#), "{xml}");
        let err = dispatch(ServiceKind::Cm, plain, &r, None)
            .await
            .expect_err("同一条报文换到 CM 腿就不存在该动作");
        assert_ne!(err.code, CODE_ACTION_FAILED, "命名空间差异不是「读不懂」");
        assert_eq!(err.code, CODE_INVALID_ACTION);
    }

    /// 判据：两腿出码的现值对照必须是**会红的账**——同码档用等式钉住、分叉档用不等式钉住，
    ///   归一时两侧都会转红，逼改动者同步另一侧。
    /// ✓ 本测试是唯一允许断言「两腿不等」的地方。
    /// ✗ 不得把分叉只写成注释里的相等约定——那不会红。
    /// 可证伪：把状态机的 Seek 目标档挪成别的码 ⇒ 等式转红；把本层 `CODE_INSTANCE_ID`
    ///   归一到状态机那枚 ⇒ 不等式转红（预期内的红，删该条即完成收口）。
    #[test]
    fn code_values_across_the_two_layers_stay_on_the_ledger() {
        assert_eq!(
            CODE_SEEK_TARGET,
            Reject::BadSeekTarget.code(),
            "seek 目标档两腿必须同码"
        );
        assert_eq!(
            CODE_INVALID_ARGS,
            Reject::BadVolume.code(),
            "音量越界由状态机出码，码值必须与本层入参形态档同枚（判据见 `parse_volume`）"
        );
        assert_eq!(
            CODE_GENERAL_ERROR,
            Reject::NoTransition.code(),
            "通用错档两腿必须同码"
        );
        assert_ne!(
            CODE_INSTANCE_ID,
            Reject::BadInstance.code(),
            "未归一的已知分叉（本层 710 对状态机 708）"
        );
    }

    /// 判据：描述表必须覆盖本文件会发出的**每一枚**码（漏一条就退化成兜底串），
    ///   未知码只补描述、不改码值。
    /// ✓ 码与描述成对装在同一个条目里——两枚平行数组会让「新增出码臂却漏登记」照样绿。
    /// 可证伪：删掉表中 `CODE_SEEK_TARGET` 那一臂 ⇒ 对应断言转红。
    #[test]
    fn description_table_covers_every_emitted_code() {
        let emitted = [
            (CODE_INVALID_ACTION, "Invalid Action"),
            (CODE_INVALID_ARGS, "Invalid Args"),
            (CODE_ACTION_FAILED, "Action Failed"),
            (CODE_NOT_IMPLEMENTED, "Action Not Implemented"),
            (CODE_GENERAL_ERROR, "General Error"),
            (CODE_TRANSITION, "Transition Not Available"),
            (CODE_INSTANCE_ID, "Invalid Instance ID"),
            (CODE_SEEK_TARGET, "Illegal Seek Target"),
            (CODE_PLAY_SPEED, "Play Speed Not Supported"),
        ];
        for (code, name) in emitted {
            assert_eq!(code_desc(code), name, "码 {code} 的描述与标准列不符");
        }
        // 兜底：描述可缺，码不可改（判据见 `fault()` 未对 code 做任何归一）。
        assert_eq!(
            code_desc(718),
            "Invalid Transport Action",
            "状态机侧的码也要有标准串"
        );
        assert_eq!(
            code_desc(Reject::BadUri.code()),
            "Invalid CurrentURI",
            "URI 越面档由状态机出 707，本表必须有同码描述串（判据见 `renderer::uri_allowed`）"
        );
        assert_eq!(code_desc(999), "General Error");
    }

    /// 判据：三份夹具片段与 `scpd` 全量模板必须**同名同形**——片段里凡是全量模板也声明的
    ///   动作，其参数的「名字 + 方向 + `relatedStateVariable`」必须逐条落在全量模板的行集里。
    /// 依据：片段是注入给 `scpd_xml` 测试臂的夹具（✗ 删夹具等于拆掉注入面），生产读的是
    ///   `scpd` 的三份常量；两侧一旦漂移（改名 / 换状态变量），单测全绿而真机对该动作出
    ///   401/501 —— 本用例是这条接缝唯一的机械防线。片段另含「全量没有」的动作
    ///   （`GetQueueInfo` / `GetLoudness`，用来打「模板声明但状态机无此量」那一档），
    ///   故对账取共同动作逐参数，而非整表全等。
    /// 可证伪：把片段 `GetVolume` 的出参名 `CurrentVolume` 写成 `Volume` ⇒ RC 那条转红；
    ///   把全量模板 `GetTransportInfo` 的 `CurrentSpeed` 状态变量改名 ⇒ AVT 那条转红；
    ///   把片段整表清空 ⇒ 共同动作不足三条，同批转红（防「对账失焦冒充干净」）。
    /// 位置：片段与常量的形状对账只在本用例；取值同源见
    ///   `fallback_answers_with_protocol_shaped_state_values`。
    #[test]
    fn scpd_fixture_fragments_match_the_constants_on_shared_actions() {
        use crate::dlna::scpd;
        for (tag, fragment, full) in [
            ("AVT", AVT_SCPD, scpd::AVT_SCPD_XML),
            ("RC", RC_SCPD, scpd::RC_SCPD_XML),
            ("CM", CM_SCPD, scpd::CM_SCPD_XML),
        ] {
            let rows = scpd_rows(fragment);
            let all = scpd_rows(full);
            let action_names = |list: &[(String, String, String, String)]| -> Vec<String> {
                let mut v: Vec<String> = list.iter().map(|row| row.0.clone()).collect();
                v.sort();
                v.dedup();
                v
            };
            let full_actions = action_names(&all);
            let shared: Vec<String> = action_names(&rows)
                .into_iter()
                .filter(|name| full_actions.contains(name))
                .collect();
            assert!(
                shared.len() >= 3,
                "{tag} 片段与全量模板的共同动作不足三条 ⇒ 对账已失焦：{shared:?}"
            );
            for row in &rows {
                if !shared.contains(&row.0) {
                    continue;
                }
                assert!(all.contains(row), "{tag} 片段条目 {row:?} 与全量模板不同形");
            }
        }
    }

    /// 判据：SOAP 回退对账必须**直读产线 SCPD 常量**，✗ 不得经 `scpd_xml()`——后者正是被夹具
    ///   遮蔽的那个出口。产线模板里每个**可达兜底**的 out 参 `relatedStateVariable` 都必须被
    ///   `renderer::state_var` 读出值；读不到的真实表现是该动作整条回 501，控制点界面恒空白。
    /// 依据：`scpd_xml` 的 `cfg(test)` 臂返回片段夹具，夹具只覆盖三条动作，「模板声明了、
    ///   状态机没建键」的缺口在夹具路径上永远不会转红；排除两类不落到 `get_fallback` 的键——
    ///   `A_ARG_TYPE_` 前缀是「参数的形状」不是服务状态量（由 `cm_static_outputs` 静态供值），
    ///   `rejected_code` 命中的动作在兜底之前就被拒（`GetQueueInfo` / `GetVolumeDBRange` 一类），
    ///   为其建键等于给永远读不到的路径供值。
    /// 可证伪：删掉 `state_var` 任一被产线模板声明的键臂 ⇒ 该键进红名单转红；把本测试的模板
    ///   来源换成 `scpd_xml()` ⇒ 红名单消失（正是本次缺陷的成因，故 ✗ 不得这样改）。
    /// 位置：兜底取值的读点在 `get_fallback`，产线模板的唯一来源是 `scpd` 的三份常量。
    #[test]
    fn production_template_out_arguments_are_all_readable_from_the_state_machine() {
        use crate::dlna::scpd;
        let renderer = renderer();
        let mut checked = 0usize;
        for (svc, xml) in [
            (ServiceKind::Avt, scpd::AVT_SCPD_XML),
            (ServiceKind::Rc, scpd::RC_SCPD_XML),
            (ServiceKind::Cm, scpd::CM_SCPD_XML),
        ] {
            let mut missing = Vec::new();
            for (action, arg, direction, var) in scpd_rows(xml) {
                if direction != "out"
                    || var.starts_with("A_ARG_TYPE_")
                    || super::rejected_code(&action).is_some()
                {
                    continue;
                }
                checked += 1;
                if renderer.state_var(svc, &var).is_none() {
                    missing.push(format!("{action}.{arg}→{var}"));
                }
            }
            assert!(
                missing.is_empty(),
                "{svc:?} 兜底读不到值的 out 参：{missing:?}"
            );
        }
        // ⚠ 反空转门：三服务可达兜底的出参远超十条，取不满说明解析或过滤已失焦。
        assert!(
            checked >= 12,
            "产线模板只解析出 {checked} 条待对账出参 ⇒ 本条在空转"
        );
    }

    /// 把一份 SCPD 摊平成 `(动作名, 参数名, 方向, 状态变量)` 行集合（对账用，保持声明顺序）。
    fn scpd_rows(xml: &str) -> Vec<(String, String, String, String)> {
        let doc = roxmltree::Document::parse(xml).expect("SCPD 文本必须良构");
        let child_text = |node: roxmltree::Node<'_, '_>, tag: &str| -> String {
            node.children()
                .find(|c| c.has_tag_name(tag))
                .and_then(|c| c.text())
                .unwrap_or_default()
                .trim()
                .to_string()
        };
        let mut rows = Vec::new();
        for action in doc.descendants().filter(|n| n.has_tag_name("action")) {
            let name = child_text(action, "name");
            for arg in action.descendants().filter(|n| n.has_tag_name("argument")) {
                rows.push((
                    name.clone(),
                    child_text(arg, "name"),
                    child_text(arg, "direction"),
                    child_text(arg, "relatedStateVariable"),
                ));
            }
        }
        rows
    }
}
