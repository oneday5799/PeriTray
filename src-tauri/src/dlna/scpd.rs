//! DLNA DMR 的协议声明数据：设备描述模板、三份服务 SCPD、URN 与路径表。
//!
//! 依赖：`model::ServiceKind`（三服务寻址档位）
//! 提供：`render_description` / `xml_escape` / `AVT_SCPD_XML` / `RC_SCPD_XML` /
//!       `CM_SCPD_XML` / `CM_SINK_PROTOCOL_INFO` / `SERVICE_PATHS` / `DESCRIPTION_PATH` /
//!       设备与服务 URN 常量
//!
//! ✓ 本文件是「对外声明我能做什么」的**唯一**口径：`httpd` 的路由表从 `SERVICE_PATHS` 生成，
//!   `soap` 的 `Get*` 反射兜底从 SCPD 常量读 `relatedStateVariable`，`ssdp` 的 USN/ST 用这里的
//!   URN。✗ 不得在别处再抄一份动作清单 / 路径 / URN（两处各写必然改一半：描述里给了路径而
//!   路由没挂 = 控制点 404，声明了动作而分发表没有 = 701）。
//! ✗ 模板内的 XML 一律 ASCII：本模块的字符串字面量不进语言包口径，混中文会撞
//!   `check-i18n` 的裸中文棘轮（判据见该脚本判据 6）。

use crate::dlna::model::ServiceKind;

// ── URN ─────────────────────────────────────────────────

/// 设备类型。✓ 取 `MediaRenderer:1` 而非 `:4`：版本 4 需要额外的 `X_DLNacap` 与
///   `reqd` 特性声明，而 DMR-1.50 一致性只要求设备描述带 `X_DLNADOC`（见下面那条判据）。
pub const DEVICE_URN: &str = "urn:schemas-upnp-org:device:MediaRenderer:1";
/// AVTransport 服务类型 URN（SSDP 的 ST/USN 与 SOAP 命名空间共用它）。
pub const AVT_URN: &str = "urn:schemas-upnp-org:service:AVTransport:1";
/// RenderingControl 服务类型 URN。
pub const RC_URN: &str = "urn:schemas-upnp-org:service:RenderingControl:1";
/// ConnectionManager 服务类型 URN。
pub const CM_URN: &str = "urn:schemas-upnp-org:service:ConnectionManager:1";
/// AVTransport 的 `serviceId`（描述文档与 LastChange 事件的 `<ServiceID>` 都取它）。
pub const AVT_ID: &str = "urn:upnp-org:serviceId:AVTransport";
/// RenderingControl 的 `serviceId`。
pub const RC_ID: &str = "urn:upnp-org:serviceId:RenderingControl";
/// ConnectionManager 的 `serviceId`。
pub const CM_ID: &str = "urn:upnp-org:serviceId:ConnectionManager";
/// DLNA 设备信息命名空间。
/// ✓ 必须正是这个串（含结尾的 `device-1-0`，不是 `deviceinfo/1/` 也不是 `deviceinfo-1-0`）：
///   部分控制点（含国产音乐 App）按「命名空间 + `X_DLNADOC`」过滤设备列表，
///   写错命名空间与漏写等价——对端列表里根本没有这台设备。
///   依据：两家在用的蓝本此处逐字相同（Go `scpd.go` 的 `deviceDescription`、
///   Macast `xml/Description.xml` 的 `xmlns:dlna` 与元素内再声明）。
pub const DLNA_DOC_NS: &str = "urn:schemas-dlna-org:device-1-0";
/// DLNA 设备等级。✓ 取 `DMR-1.50`：声明高等级要连带实现该等级新增的动作与属性，
///   声明低了只是控制点少给特性，声明高了是「能被选中却播不了」。
pub const DLNA_DOC_CLASS: &str = "DMR-1.50";

// ── 路径表 ──────────────────────────────────────────────

/// 描述文档的访问路径。⚠ SSDP 的 `LOCATION` 必须拼同一支（取值口径在本文件，
///   `ssdp` 侧只搬不定义），否则控制点按通告地址取不到描述。
pub const DESCRIPTION_PATH: &str = "/description.xml";

/// 一个服务的三条 URL：SCPD 文档、控制入口、事件入口。
/// ✓ 描述文档与 `httpd` 路由表共用本表 ⇒ 「模板里写了 `/event/rc` 而路由没挂」这一类
///   漂移在结构上不可能发生。
/// 位置：本表是路径的唯一来源。
pub struct ServicePaths {
    pub kind: ServiceKind,
    pub scpd_url: &'static str,
    pub control_url: &'static str,
    pub event_url: &'static str,
    pub scpd_xml: &'static str,
    pub service_type: &'static str,
    pub service_id: &'static str,
}

/// 服务顺序 = 描述文档里 `<serviceList>` 的顺序（AVT 在前：控制点按序取首个可用服务）。
pub const SERVICE_PATHS: [ServicePaths; 3] = [
    ServicePaths {
        kind: ServiceKind::Avt,
        scpd_url: "/scpd/AVTransport.xml",
        control_url: "/service/avt/action",
        event_url: "/event/avt",
        scpd_xml: AVT_SCPD_XML,
        service_type: AVT_URN,
        service_id: AVT_ID,
    },
    ServicePaths {
        kind: ServiceKind::Rc,
        scpd_url: "/scpd/RenderingControl.xml",
        control_url: "/service/rc/action",
        event_url: "/event/rc",
        scpd_xml: RC_SCPD_XML,
        service_type: RC_URN,
        service_id: RC_ID,
    },
    ServicePaths {
        kind: ServiceKind::Cm,
        scpd_url: "/scpd/ConnectionManager.xml",
        control_url: "/service/cm/action",
        event_url: "/event/cm",
        scpd_xml: CM_SCPD_XML,
        service_type: CM_URN,
        service_id: CM_ID,
    },
];

// ── 转义 ────────────────────────────────────────────────

/// XML 文本节点与属性值的最小转义。
/// ✓ 所有插入模板的外部取值必须过本函数；✗ 不得在调用点手抄 `&amp;` 一类替换链
///   （手抄必然漏一条，且漏的那条只在真机某个设备上炸）。
/// ✓ 按字符单遍逐枚映射；✗ 不得改写成链式 `replace` 序列——链式形态下 `&` 的替换
///   必须最先做，否则前序产物（`&lt;`）里的 `&` 会被再转义成 `&amp;lt;`。
/// 依据：五个字符是 XML 里唯一有语法含义的（`&` 开实体、`<>` 开标签、引号开属性边界）。
///   控制字符不在此列——它们没有合法 XML 表示，只能在**来源侧**剥掉
///   （`dlna_name` 的归一化已经做了控制字符剥离，见 `config`）。
/// 位置：全仓 XML 转义只此一处。
pub fn xml_escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

// ── 设备描述 ────────────────────────────────────────────

/// 渲染设备描述文档。
/// ✓ `udn` 按**现成串**插入（含 `uuid:` 前缀由 `model::device_udn` 负责），本函数
///   ✗ 不得再补前缀——两处各补一次就出现 `uuid:uuid:…`，控制点会当成两台设备。
/// ✓ 四个字符串插值点全部过 `xml_escape`：`ip` 来自对端的 `Host` 头，是对方可控输入，
///   不转义等于让任一同段设备向所有控制点注入标签。
/// 依据：`X_DLNADOC` 的 `xmlns:dlna` 在 `<root>` 与元素上各声明一次是刻意的重复——
///   存在按字符串匹配该命名空间的控制点（两家蓝本同款写法），XML 里内层声明覆盖外层且同值。
///   `<URLBase>` 取请求实际用的 Host 而非某个固定网卡地址：本机 TCP 绑 `0.0.0.0`，
///   同一份模板可能从任意一块网卡被取到，写死单网卡地址会让另一块网卡来的控制点
///   拿到够不着的 URL（两家蓝本各自只有一块绑定地址，故不写）。
/// 位置：`friendlyName` 的空值兜底在 `model::friendly_name`，✗ 模板里不得再写 `"PeriTray"`。
pub fn render_description(friendly_name: &str, udn: &str, ip: &str, port: u16) -> String {
    let mut services = String::new();
    for svc in SERVICE_PATHS.iter() {
        services.push_str(&format!(
            "      <service>\n        <serviceType>{svc_type}</serviceType>\n        \
             <serviceId>{svc_id}</serviceId>\n        <SCPDURL>{scpd}</SCPDURL>\n        \
             <controlURL>{ctl}</controlURL>\n        <eventSubURL>{evt}</eventSubURL>\n      \
             </service>\n",
            svc_type = svc.service_type,
            svc_id = svc.service_id,
            scpd = svc.scpd_url,
            ctl = svc.control_url,
            evt = svc.event_url,
        ));
    }
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<root xmlns="urn:schemas-upnp-org:device-1-0" xmlns:dlna="{doc_ns}">
  <specVersion><major>1</major><minor>0</minor></specVersion>
  <URLBase>http://{ip}:{port}/</URLBase>
  <device>
    <deviceType>{device}</deviceType>
    <friendlyName>{name}</friendlyName>
    <manufacturer>PeriTray</manufacturer>
    <modelDescription>PeriTray DLNA audio renderer</modelDescription>
    <modelName>PeriTray</modelName>
    <modelNumber>DMR1</modelNumber>
    <serialNumber>0000001</serialNumber>
    <UDN>{udn}</UDN>
    <dlna:X_DLNADOC xmlns:dlna="{doc_ns}">{doc_class}</dlna:X_DLNADOC>
    <serviceList>
{services}    </serviceList>
  </device>
</root>"#,
        doc_ns = DLNA_DOC_NS,
        device = DEVICE_URN,
        name = xml_escape(friendly_name),
        udn = xml_escape(udn),
        ip = xml_escape(ip),
        port = port,
        doc_class = DLNA_DOC_CLASS,
        services = services,
    )
}

// ── ConnectionManager 取值 ──────────────────────────────

/// `GetProtocolInfo` 的 `Sink` 取值：本机实际接受的音频容器清单。
/// ✓ 精确声明，✗ 不得写 `http-get:*:*:*` 通配档：通配会让控制点把视频/图片源也投过来，
///   而本机 `--no-video` 且首版排除视频渲染——「投过来再失败」比「选设备阶段就过滤掉」体验差，
///   还要多一条运行期 MIME 判定腿。
/// 依据：清单逐字照设计节的音频 MIME 集（11 档）；mpv 的实际能力以用户侧版本为变量，
///   声明取「所有 mpv 版本都能解」的那一档交集。
/// 位置：本常量是唯一来源，`renderer`/`soap` 侧读它，✗ 不得各写一份。
pub const CM_SINK_PROTOCOL_INFO: &str = "http-get:*:audio/mpeg:*,\
http-get:*:audio/mp4:*,\
http-get:*:audio/aac:*,\
http-get:*:audio/flac:*,\
http-get:*:audio/x-flac:*,\
http-get:*:audio/wav:*,\
http-get:*:audio/x-wav:*,\
http-get:*:audio/ogg:*,\
http-get:*:audio/x-m4a:*,\
http-get:*:audio/x-ms-wma:*,\
http-get:*:application/ogg:*";

// ── AVTransport SCPD ────────────────────────────────────

/// ✓ 动作清单与状态表同源：每条 `<argument>` 的 `relatedStateVariable` 必须在下面
///   `<serviceStateTable>` 里声明（对账判据见本文件的 well-formed 单测），
///   否则 `soap` 的 `Get*` 兜底取不到变量名而回 701。
/// ✓ 只有 `LastChange` 是 `sendEvents="yes"`：DLNA 把 AVT 的状态变化全部折进 `LastChange`
///   包装，其余变量再标事件化等于对同一份变化推两遍（蓝本之一把 `TransportPlaySpeed`
///   也标了 yes，属可省的第二遍）。
/// ✓ `TransportPlaySpeed` 只允许 `1`、`A_ARG_TYPE_SeekMode` 只允许 `REL_TIME`：
///   `<allowedValueList>` 的语义是「本机接受这些取值」，声明了做不到的取值就是让控制点
///   去踩运行期的 701/708 档（倍速与按曲目号跳转首版都不做）。
#[rustfmt::skip]
pub const AVT_SCPD_XML: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<scpd xmlns="urn:schemas-upnp-org:service-1-0">
  <specVersion><major>1</major><minor>0</minor></specVersion>
  <actionList>
    <action>
      <name>SetAVTransportURI</name>
      <argumentList>
        <argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
        <argument><name>CurrentURI</name><direction>in</direction><relatedStateVariable>AVTransportURI</relatedStateVariable></argument>
        <argument><name>CurrentURIMetaData</name><direction>in</direction><relatedStateVariable>AVTransportURIMetaData</relatedStateVariable></argument>
      </argumentList>
    </action>
    <action>
      <name>SetNextAVTransportURI</name>
      <argumentList>
        <argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
        <argument><name>NextURI</name><direction>in</direction><relatedStateVariable>NextAVTransportURI</relatedStateVariable></argument>
        <argument><name>NextURIMetaData</name><direction>in</direction><relatedStateVariable>NextAVTransportURIMetaData</relatedStateVariable></argument>
      </argumentList>
    </action>
    <action>
      <name>GetMediaInfo</name>
      <argumentList>
        <argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
        <argument><name>NrTracks</name><direction>out</direction><relatedStateVariable>NumberOfTracks</relatedStateVariable></argument>
        <argument><name>MediaDuration</name><direction>out</direction><relatedStateVariable>CurrentMediaDuration</relatedStateVariable></argument>
        <argument><name>CurrentURI</name><direction>out</direction><relatedStateVariable>AVTransportURI</relatedStateVariable></argument>
        <argument><name>CurrentURIMetaData</name><direction>out</direction><relatedStateVariable>AVTransportURIMetaData</relatedStateVariable></argument>
        <argument><name>NextURI</name><direction>out</direction><relatedStateVariable>NextAVTransportURI</relatedStateVariable></argument>
        <argument><name>NextURIMetaData</name><direction>out</direction><relatedStateVariable>NextAVTransportURIMetaData</relatedStateVariable></argument>
        <argument><name>PlayMedium</name><direction>out</direction><relatedStateVariable>PlaybackStorageMedium</relatedStateVariable></argument>
        <argument><name>RecordMedium</name><direction>out</direction><relatedStateVariable>RecordStorageMedium</relatedStateVariable></argument>
        <argument><name>WriteStatus</name><direction>out</direction><relatedStateVariable>RecordMediumWriteStatus</relatedStateVariable></argument>
      </argumentList>
    </action>
    <action>
      <name>GetTransportInfo</name>
      <argumentList>
        <argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
        <argument><name>CurrentTransportState</name><direction>out</direction><relatedStateVariable>TransportState</relatedStateVariable></argument>
        <argument><name>CurrentTransportStatus</name><direction>out</direction><relatedStateVariable>TransportStatus</relatedStateVariable></argument>
        <argument><name>CurrentSpeed</name><direction>out</direction><relatedStateVariable>TransportPlaySpeed</relatedStateVariable></argument>
      </argumentList>
    </action>
    <action>
      <name>GetPositionInfo</name>
      <argumentList>
        <argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
        <argument><name>Track</name><direction>out</direction><relatedStateVariable>CurrentTrack</relatedStateVariable></argument>
        <argument><name>TrackDuration</name><direction>out</direction><relatedStateVariable>CurrentTrackDuration</relatedStateVariable></argument>
        <argument><name>TrackMetaData</name><direction>out</direction><relatedStateVariable>CurrentTrackMetaData</relatedStateVariable></argument>
        <argument><name>TrackURI</name><direction>out</direction><relatedStateVariable>CurrentTrackURI</relatedStateVariable></argument>
        <argument><name>RelTime</name><direction>out</direction><relatedStateVariable>RelativeTimePosition</relatedStateVariable></argument>
        <argument><name>AbsTime</name><direction>out</direction><relatedStateVariable>AbsoluteTimePosition</relatedStateVariable></argument>
        <argument><name>RelCount</name><direction>out</direction><relatedStateVariable>RelativeCounterPosition</relatedStateVariable></argument>
        <argument><name>AbsCount</name><direction>out</direction><relatedStateVariable>AbsoluteCounterPosition</relatedStateVariable></argument>
      </argumentList>
    </action>
    <action>
      <name>GetDeviceCapabilities</name>
      <argumentList>
        <argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
        <argument><name>PlayMedia</name><direction>out</direction><relatedStateVariable>PossiblePlaybackStorageMedia</relatedStateVariable></argument>
        <argument><name>RecMedia</name><direction>out</direction><relatedStateVariable>PossibleRecordStorageMedia</relatedStateVariable></argument>
        <argument><name>RecQualityModes</name><direction>out</direction><relatedStateVariable>PossibleRecordQualityModes</relatedStateVariable></argument>
      </argumentList>
    </action>
    <action>
      <name>GetTransportSettings</name>
      <argumentList>
        <argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
        <argument><name>PlayMode</name><direction>out</direction><relatedStateVariable>CurrentPlayMode</relatedStateVariable></argument>
        <argument><name>RecQualityMode</name><direction>out</direction><relatedStateVariable>CurrentRecordQualityMode</relatedStateVariable></argument>
      </argumentList>
    </action>
    <action>
      <name>GetCurrentTransportActions</name>
      <argumentList>
        <argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
        <argument><name>Actions</name><direction>out</direction><relatedStateVariable>CurrentTransportActions</relatedStateVariable></argument>
      </argumentList>
    </action>
    <action>
      <name>Play</name>
      <argumentList>
        <argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
        <argument><name>Speed</name><direction>in</direction><relatedStateVariable>TransportPlaySpeed</relatedStateVariable></argument>
      </argumentList>
    </action>
    <action>
      <name>Stop</name>
      <argumentList>
        <argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
      </argumentList>
    </action>
    <action>
      <name>Pause</name>
      <argumentList>
        <argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
      </argumentList>
    </action>
    <action>
      <name>Seek</name>
      <argumentList>
        <argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
        <argument><name>Unit</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_SeekMode</relatedStateVariable></argument>
        <argument><name>Target</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_SeekTarget</relatedStateVariable></argument>
      </argumentList>
    </action>
    <action>
      <name>Next</name>
      <argumentList>
        <argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
      </argumentList>
    </action>
    <action>
      <name>Previous</name>
      <argumentList>
        <argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
      </argumentList>
    </action>
  </actionList>
  <serviceStateTable>
    <stateVariable sendEvents="no"><name>A_ARG_TYPE_InstanceID</name><dataType>ui4</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>A_ARG_TYPE_SeekMode</name><dataType>string</dataType>
      <allowedValueList><allowedValue>REL_TIME</allowedValue></allowedValueList>
    </stateVariable>
    <stateVariable sendEvents="no"><name>A_ARG_TYPE_SeekTarget</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="yes"><name>LastChange</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>AVTransportURI</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>AVTransportURIMetaData</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>NextAVTransportURI</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>NextAVTransportURIMetaData</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>NumberOfTracks</name><dataType>ui4</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>CurrentMediaDuration</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>PlaybackStorageMedium</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>RecordStorageMedium</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>RecordMediumWriteStatus</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>TransportState</name><dataType>string</dataType>
      <allowedValueList>
        <allowedValue>STOPPED</allowedValue><allowedValue>PLAYING</allowedValue>
        <allowedValue>PAUSED_PLAYBACK</allowedValue><allowedValue>TRANSITIONING</allowedValue>
        <allowedValue>NO_MEDIA_PRESENT</allowedValue>
      </allowedValueList>
    </stateVariable>
    <stateVariable sendEvents="no"><name>TransportStatus</name><dataType>string</dataType>
      <allowedValueList><allowedValue>OK</allowedValue><allowedValue>ERROR_OCCURRED</allowedValue></allowedValueList>
    </stateVariable>
    <stateVariable sendEvents="no"><name>TransportPlaySpeed</name><dataType>string</dataType>
      <allowedValueList><allowedValue>1</allowedValue></allowedValueList>
    </stateVariable>
    <stateVariable sendEvents="no"><name>CurrentTrack</name><dataType>ui4</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>CurrentTrackDuration</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>CurrentTrackMetaData</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>CurrentTrackURI</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>RelativeTimePosition</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>AbsoluteTimePosition</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>RelativeCounterPosition</name><dataType>i4</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>AbsoluteCounterPosition</name><dataType>i4</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>PossiblePlaybackStorageMedia</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>PossibleRecordStorageMedia</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>PossibleRecordQualityModes</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>CurrentPlayMode</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>CurrentRecordQualityMode</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>CurrentTransportActions</name><dataType>string</dataType></stateVariable>
  </serviceStateTable>
</scpd>"#;

// ── RenderingControl SCPD ───────────────────────────────

/// ✓ `Volume` 的 `allowedValueRange` 是 0-100 整数（不是 0-100.0，也不是系统混音器的
///   0-65535 档位）：本机映射到 mpv 的会话音量，✗ 不碰系统主音量。
/// ✓ `A_ARG_TYPE_Channel` 只声明 `Master`：声明多个声道而只有一路实际生效，
///   控制点就会给出「左右分别调音」的界面。
#[rustfmt::skip]
pub const RC_SCPD_XML: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<scpd xmlns="urn:schemas-upnp-org:service-1-0">
  <specVersion><major>1</major><minor>0</minor></specVersion>
  <actionList>
    <action>
      <name>ListPresets</name>
      <argumentList>
        <argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
        <argument><name>CurrentPresetNameList</name><direction>out</direction><relatedStateVariable>PresetNameList</relatedStateVariable></argument>
      </argumentList>
    </action>
    <action>
      <name>SelectPreset</name>
      <argumentList>
        <argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
        <argument><name>PresetName</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_PresetName</relatedStateVariable></argument>
      </argumentList>
    </action>
    <action>
      <name>GetVolume</name>
      <argumentList>
        <argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
        <argument><name>Channel</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_Channel</relatedStateVariable></argument>
        <argument><name>CurrentVolume</name><direction>out</direction><relatedStateVariable>Volume</relatedStateVariable></argument>
      </argumentList>
    </action>
    <action>
      <name>SetVolume</name>
      <argumentList>
        <argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
        <argument><name>Channel</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_Channel</relatedStateVariable></argument>
        <argument><name>DesiredVolume</name><direction>in</direction><relatedStateVariable>Volume</relatedStateVariable></argument>
      </argumentList>
    </action>
    <action>
      <name>GetMute</name>
      <argumentList>
        <argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
        <argument><name>Channel</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_Channel</relatedStateVariable></argument>
        <argument><name>CurrentMute</name><direction>out</direction><relatedStateVariable>Mute</relatedStateVariable></argument>
      </argumentList>
    </action>
    <action>
      <name>SetMute</name>
      <argumentList>
        <argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
        <argument><name>Channel</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_Channel</relatedStateVariable></argument>
        <argument><name>DesiredMute</name><direction>in</direction><relatedStateVariable>Mute</relatedStateVariable></argument>
      </argumentList>
    </action>
    <action>
      <name>GetVolumeDBRange</name>
      <argumentList>
        <argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
        <argument><name>Channel</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_Channel</relatedStateVariable></argument>
        <argument><name>MinValue</name><direction>out</direction><relatedStateVariable>VolumeDB</relatedStateVariable></argument>
        <argument><name>MaxValue</name><direction>out</direction><relatedStateVariable>VolumeDB</relatedStateVariable></argument>
      </argumentList>
    </action>
  </actionList>
  <serviceStateTable>
    <stateVariable sendEvents="no"><name>A_ARG_TYPE_InstanceID</name><dataType>ui4</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>A_ARG_TYPE_Channel</name><dataType>string</dataType>
      <allowedValueList><allowedValue>Master</allowedValue></allowedValueList>
    </stateVariable>
    <stateVariable sendEvents="no"><name>A_ARG_TYPE_PresetName</name><dataType>string</dataType>
      <allowedValueList><allowedValue>FactoryDefaults</allowedValue></allowedValueList>
    </stateVariable>
    <stateVariable sendEvents="no"><name>PresetNameList</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="yes"><name>LastChange</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>Volume</name><dataType>ui2</dataType>
      <allowedValueRange><minimum>0</minimum><maximum>100</maximum><step>1</step></allowedValueRange>
    </stateVariable>
    <stateVariable sendEvents="no"><name>Mute</name><dataType>boolean</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>VolumeDB</name><dataType>i2</dataType></stateVariable>
  </serviceStateTable>
</scpd>"#;

// ── ConnectionManager SCPD ──────────────────────────────

/// ✓ 三个状态变量全部 `sendEvents="yes"`：CM 没有 `LastChange` 包装，
///   取值又全静态 ⇒ 订阅成功时推一次即可（本模块声明，推送时序在 `events`）。
#[rustfmt::skip]
pub const CM_SCPD_XML: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<scpd xmlns="urn:schemas-upnp-org:service-1-0">
  <specVersion><major>1</major><minor>0</minor></specVersion>
  <actionList>
    <action>
      <name>GetProtocolInfo</name>
      <argumentList>
        <argument><name>Source</name><direction>out</direction><relatedStateVariable>SourceProtocolInfo</relatedStateVariable></argument>
        <argument><name>Sink</name><direction>out</direction><relatedStateVariable>SinkProtocolInfo</relatedStateVariable></argument>
      </argumentList>
    </action>
    <action>
      <name>GetCurrentConnectionIDs</name>
      <argumentList>
        <argument><name>ConnectionIDs</name><direction>out</direction><relatedStateVariable>CurrentConnectionIDs</relatedStateVariable></argument>
      </argumentList>
    </action>
    <action>
      <name>GetCurrentConnectionInfo</name>
      <argumentList>
        <argument><name>ConnectionID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_ConnectionID</relatedStateVariable></argument>
        <argument><name>RcsID</name><direction>out</direction><relatedStateVariable>A_ARG_TYPE_RcsID</relatedStateVariable></argument>
        <argument><name>AVTransportID</name><direction>out</direction><relatedStateVariable>A_ARG_TYPE_AVTransportID</relatedStateVariable></argument>
        <argument><name>ProtocolInfo</name><direction>out</direction><relatedStateVariable>A_ARG_TYPE_ProtocolInfo</relatedStateVariable></argument>
        <argument><name>PeerConnectionManager</name><direction>out</direction><relatedStateVariable>A_ARG_TYPE_ConnectionManager</relatedStateVariable></argument>
        <argument><name>PeerConnectionID</name><direction>out</direction><relatedStateVariable>A_ARG_TYPE_ConnectionID</relatedStateVariable></argument>
        <argument><name>Direction</name><direction>out</direction><relatedStateVariable>A_ARG_TYPE_Direction</relatedStateVariable></argument>
        <argument><name>Status</name><direction>out</direction><relatedStateVariable>A_ARG_TYPE_ConnectionStatus</relatedStateVariable></argument>
      </argumentList>
    </action>
  </actionList>
  <serviceStateTable>
    <stateVariable sendEvents="yes"><name>SourceProtocolInfo</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="yes"><name>SinkProtocolInfo</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="yes"><name>CurrentConnectionIDs</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>A_ARG_TYPE_ConnectionStatus</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>A_ARG_TYPE_ConnectionManager</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>A_ARG_TYPE_Direction</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>A_ARG_TYPE_ProtocolInfo</name><dataType>string</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>A_ARG_TYPE_ConnectionID</name><dataType>i4</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>A_ARG_TYPE_AVTransportID</name><dataType>i4</dataType></stateVariable>
    <stateVariable sendEvents="no"><name>A_ARG_TYPE_RcsID</name><dataType>i4</dataType></stateVariable>
  </serviceStateTable>
</scpd>"#;

// ── 测试 ────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::{
        render_description, xml_escape, AVT_SCPD_XML, CM_SCPD_XML, CM_SINK_PROTOCOL_INFO,
        DESCRIPTION_PATH, DLNA_DOC_NS, RC_SCPD_XML, SERVICE_PATHS,
    };

    /// 判据：描述文档必须同时命中「DMR 设备类型 / `X_DLNADOC` 与它的命名空间 / 三份 SCPD 与
    ///   控制与事件路径」，且 `UDN` 只出现一次前缀。
    /// 可证伪：把 `DLNA_DOC_NS` 改成任何别的串 ⇒ 该断言转红（对端列表看不见设备正是这一档）；
    ///   删掉 `serviceList` 里的任一条 URL ⇒ 对应断言转红。
    #[test]
    fn description_carries_dlna_doc_and_all_service_urls() {
        let xml = render_description(
            "PeriTray",
            "uuid:11111111-2222-4333-8444-555555555555",
            "192.168.1.20",
            17891,
        );
        assert!(
            xml.contains("<deviceType>urn:schemas-upnp-org:device:MediaRenderer:1</deviceType>")
        );
        assert!(xml.contains(&format!("xmlns:dlna=\"{DLNA_DOC_NS}\"")));
        assert!(xml.contains(">DMR-1.50</dlna:X_DLNADOC>"));
        assert_eq!(
            xml.matches("uuid:").count(),
            1,
            "模板不得自己再补一次 uuid: 前缀"
        );
        for svc in SERVICE_PATHS.iter() {
            assert!(xml.contains(svc.scpd_url), "缺 SCPDURL {}", svc.scpd_url);
            assert!(
                xml.contains(svc.control_url),
                "缺 controlURL {}",
                svc.control_url
            );
            assert!(
                xml.contains(svc.event_url),
                "缺 eventSubURL {}",
                svc.event_url
            );
        }
        assert!(
            xml.contains("<URLBase>http://192.168.1.20:17891/</URLBase>"),
            "URLBase 必须由传入的 Host 现算"
        );
        assert!(
            !xml.contains(DESCRIPTION_PATH),
            "描述文档不该自我引用自己的路径"
        );
    }

    /// 判据：设备名里的 `& < > "` 必须成实体，且原始形态不得出现在输出里（否则对端解析器
    ///   会把名字当标签读）。
    /// 可证伪：删掉 `xml_escape` 里任一条分支 ⇒ 对应实体断言转红；改成不转义 ⇒ 首条转红。
    #[test]
    fn description_escapes_the_configured_name() {
        let name = "客厅 & <音箱> \"顶\" 号";
        let xml = render_description(name, "uuid:x", "10.0.0.5", 17891);
        assert!(xml.contains("&amp;"), "& 必须成 &amp;");
        assert!(xml.contains("&lt;音箱&gt;"), "< > 必须成实体");
        assert!(xml.contains("&quot;顶&quot;"), "引号必须成实体");
        assert!(
            !xml.contains("<音箱>"),
            "原始尖括号留在输出里 = 描述文档结构被名字破坏"
        );
        assert_eq!(xml_escape("a&b"), "a&amp;b");
        assert_eq!(xml_escape("'"), "&apos;");
        assert_eq!(
            xml_escape("plain"),
            "plain",
            "无特殊字符必须原样（避免二次转义成 &amp;amp;）"
        );
    }

    /// 判据：三份 SCPD 必须是良构 XML，且每条 `relatedStateVariable` 都在同一份文件的
    ///   `<serviceStateTable>` 里有声明——`soap` 的 `Get*` 兜底正是按这个对应关系取现值。
    /// 可证伪：把任一 `relatedStateVariable` 改成一个不存在的名字 ⇒ 本条转红；
    ///   少写一个闭合标签 ⇒ `parse` 直接报错。
    #[test]
    fn scpd_is_well_formed_and_state_vars_all_declared() {
        for (tag, xml) in [
            ("AVT", AVT_SCPD_XML),
            ("RC", RC_SCPD_XML),
            ("CM", CM_SCPD_XML),
        ] {
            let doc = roxmltree::Document::parse(xml)
                .unwrap_or_else(|err| panic!("{tag} 的 SCPD 必须是良构 XML: {err}"));
            let declared: Vec<String> = doc
                .descendants()
                .filter(|n| n.has_tag_name("stateVariable"))
                .filter_map(|n| {
                    n.children()
                        .find(|c| c.has_tag_name("name"))
                        .map(|c| c.text().unwrap_or_default().to_string())
                })
                .collect();
            assert!(!declared.is_empty(), "{tag} 没有状态变量表");
            let referenced: Vec<String> = doc
                .descendants()
                .filter(|n| n.has_tag_name("relatedStateVariable"))
                .map(|n| n.text().unwrap_or_default().to_string())
                .collect();
            assert!(
                !referenced.is_empty(),
                "{tag} 没有任何 relatedStateVariable"
            );
            for name in &referenced {
                assert!(
                    declared.contains(name),
                    "{tag} 引用了未声明的状态变量 {name}"
                );
            }
        }
    }

    /// 判据：只有 CM 的三个协议信息变量是事件化的，AVT/RC 有且只有 `LastChange`。
    ///   依据：DLNA 把 AVT/RC 的变化折进 `LastChange` 包装，多标一个等于对同一份变化推两遍。
    /// 可证伪：把 `TransportPlaySpeed` 改回 `sendEvents="yes"` ⇒ AVT 那条断言转红。
    #[test]
    fn only_lastchange_is_evented_except_connection_manager() {
        let evented = |xml: &str| -> Vec<String> {
            let doc = roxmltree::Document::parse(xml).unwrap();
            doc.descendants()
                .filter(|n| {
                    n.has_tag_name("stateVariable") && n.attribute("sendEvents") == Some("yes")
                })
                .filter_map(|n| {
                    n.children()
                        .find(|c| c.has_tag_name("name"))
                        .map(|c| c.text().unwrap_or_default().to_string())
                })
                .collect()
        };
        assert_eq!(evented(AVT_SCPD_XML), vec!["LastChange".to_string()]);
        assert_eq!(evented(RC_SCPD_XML), vec!["LastChange".to_string()]);
        let mut cm = evented(CM_SCPD_XML);
        cm.sort();
        assert_eq!(
            cm,
            vec![
                "CurrentConnectionIDs".to_string(),
                "SinkProtocolInfo".to_string(),
                "SourceProtocolInfo".to_string()
            ]
        );
    }

    /// 判据：AVT 声明必须覆盖动作面的全部条目（`Get*` 族靠兜底、写族靠显式表），
    ///   CM 三动作齐全；✗ 声明里出现 `SetPlayMode` 一类本机不答的动作只会让控制点去踩 701。
    /// 可证伪：删掉 `<name>Pause</name>` ⇒ 本条转红。
    #[test]
    fn declared_actions_cover_the_transport_face() {
        let names = |xml: &str| -> Vec<String> {
            let doc = roxmltree::Document::parse(xml).unwrap();
            doc.descendants()
                .filter(|n| n.has_tag_name("action"))
                .filter_map(|n| {
                    n.children()
                        .find(|c| c.has_tag_name("name"))
                        .map(|c| c.text().unwrap_or_default().to_string())
                })
                .collect()
        };
        let avt = names(AVT_SCPD_XML);
        for want in [
            "SetAVTransportURI",
            "Play",
            "Pause",
            "Stop",
            "Seek",
            "GetTransportInfo",
            "GetPositionInfo",
            "GetMediaInfo",
            "GetTransportSettings",
            "GetDeviceCapabilities",
            "GetCurrentTransportActions",
        ] {
            assert!(avt.iter().any(|n| n == want), "AVT 缺动作 {want}");
        }
        let rc = names(RC_SCPD_XML);
        for want in ["GetVolume", "SetVolume", "GetMute", "SetMute"] {
            assert!(rc.iter().any(|n| n == want), "RC 缺动作 {want}");
        }
        let cm = names(CM_SCPD_XML);
        assert_eq!(cm.len(), 3, "CM 动作数与设计面不符：{cm:?}");
    }

    /// 判据：`Sink` 取值必须是设计定的 11 档音频容器，且**不含**任何通配 `*:*` 档。
    /// 可证伪：把某档换成 `http-get:*:*:*` ⇒ 通配断言转红；漏写一档 ⇒ 档数断言转红。
    #[test]
    fn sink_protocol_info_is_the_exact_audio_list_without_wildcard() {
        let items: Vec<&str> = CM_SINK_PROTOCOL_INFO.split(',').collect();
        assert_eq!(items.len(), 11, "档位数量与设计表不符：{items:?}");
        for item in &items {
            assert!(
                item.starts_with("http-get:*:audio/") || *item == "http-get:*:application/ogg:*",
                "非音频档 {item}"
            );
            assert!(!item.contains(":*:*,"), "不得出现通配容器 {item}");
            assert!(item.ends_with(":*"), "第四段（额外信息位）必须补全：{item}");
        }
        assert!(
            !CM_SINK_PROTOCOL_INFO.contains("http-get:*:*:*"),
            "通配档会让控制点把视频源也投过来"
        );
        assert!(items.iter().any(|i| i.contains("audio/x-ms-wma")));
    }
}
