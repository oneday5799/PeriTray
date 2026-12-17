//! 局域网控制的静态资产白名单：编译期内嵌 popup 运行所需的文件与「路径 → 内容」路由表。
//!
//! 依赖：无运行期依赖（内容在编译期由 `include_str!` 从 `src-tauri/dist` 取磁盘副本）
//! 提供：`ASSETS` / `POPUP_PATH` / `POPUP_HTML` / `BASE_CSS` / `POPUP_CSS` / `I18N_JS` /
//!       `COMMON_JS` / `POPUP_AUDIO_JS` / `POPUP_DEVICES_JS` / `POPUP_JS` /
//!       `render_popup_html` / `mime_of`
//!
//! ✓ 白名单即「编译期内嵌的文件清单」：新增 popup 依赖必须同批登记，漏登记会在真机上表现为
//!   控制台 404 而页面半瞎（闸门看不见——`check.mjs` 只查磁盘与 HTML 引用一致）。
//! ✗ 不得改成「按请求路径读磁盘」：安装目录在 MSIX 下只读且 frontendDist 已编译期内嵌
//!   （见 AGENTS「开发与调试」），运行时读盘 = 发布件必然 404。

// ── 内嵌副本 ────────────────────────────────────────────

/// popup 页面本体。
/// ✓ 磁盘副本必须**不带** `data-runtime` 标记：同一份文件同时服务 webview 与浏览器，
///   标记只在远端响应上由 `render_popup_html` 注入。
pub const POPUP_HTML: &str = include_str!("../../dist/popup.html");

/// popup 的两条样式与五条脚本 = `dist/popup.html:7-8` 与 `:68-72` 的实测引用清单。
/// ✓ 顺序与 `<script>` 加载序一致：popup 顶层代码隐式依赖 `common.js` 先执行（见 AGENTS
///   「前端架构备忘」），跨文件加载序闸门查不到，表序错了真机才报 `ReferenceError`。
pub const BASE_CSS: &str = include_str!("../../dist/styles/base.css");
pub const POPUP_CSS: &str = include_str!("../../dist/styles/popup.css");
pub const I18N_JS: &str = include_str!("../../dist/scripts/i18n.js");
pub const COMMON_JS: &str = include_str!("../../dist/scripts/common.js");
pub const POPUP_AUDIO_JS: &str = include_str!("../../dist/scripts/popup-audio.js");
pub const POPUP_DEVICES_JS: &str = include_str!("../../dist/scripts/popup-devices.js");
pub const POPUP_JS: &str = include_str!("../../dist/scripts/popup.js");

/// popup 的请求路径（唯一口径：路由表、页面判定与渲染入口都引这里）。
pub const POPUP_PATH: &str = "/popup.html";

// ── 路由表 ──────────────────────────────────────────────

/// 已登记资产：`(请求路径, MIME, 内容)`。
/// ✓ 这张表就是「能被读到的路径」的唯一口径：`server` 的白名单判定与分发都从它派生，
///   ✗ 不得在调用点另列一份路径清单（两处各改一半 = 表里有、门里无，或反过来 404）。
/// ✗ 未创建的文件不得先登记：`include_str!` 的路径必须已存在，否则本文件编译不过
///   ⇒ 白名单与实际文件天然对齐。登录页与远程传输脚本随各自文件同批补进来。
/// 依据：MIME 写字面量而非由 `mime_of` 现算——`str::ends_with` 在常量上下文里不可调用
///   （rustc 1.98.1 实测 E0015），而表中 MIME 是浏览器实际收到的值，必须是数据本身。
///   两者的一致性由 `asset_table_mimes_agree_with_mime_of` 逐行钉住。
pub const ASSETS: &[(&str, &str, &str)] = &[
    (POPUP_PATH, "text/html; charset=utf-8", POPUP_HTML),
    ("/styles/base.css", "text/css; charset=utf-8", BASE_CSS),
    ("/styles/popup.css", "text/css; charset=utf-8", POPUP_CSS),
    (
        "/scripts/i18n.js",
        "text/javascript; charset=utf-8",
        I18N_JS,
    ),
    (
        "/scripts/common.js",
        "text/javascript; charset=utf-8",
        COMMON_JS,
    ),
    (
        "/scripts/popup-audio.js",
        "text/javascript; charset=utf-8",
        POPUP_AUDIO_JS,
    ),
    (
        "/scripts/popup-devices.js",
        "text/javascript; charset=utf-8",
        POPUP_DEVICES_JS,
    ),
    (
        "/scripts/popup.js",
        "text/javascript; charset=utf-8",
        POPUP_JS,
    ),
];

// ── 派生与渲染 ──────────────────────────────────────────

/// 后缀 → MIME。
/// ✓ 只覆盖白名单可能出现的形态；未知后缀回落 `text/plain`（✗ 不得回落 `application/`
///   `octet-stream`——那会让浏览器按内容猜测，与 `X-Content-Type-Options: nosniff` 相反）。
/// 依据：`text/javascript` 是 WHATWG MIME Sniffing 标准的现行 JS 类型（`application/javascript`
///   已废弃，Chrome/Firefox 仍认但 Safari 对 `application/json` 之外的形态无差异）；
///   `charset=utf-8` 必须显式带——HTTP 响应不继承 HTML 的 `<meta charset>`，漏掉时
///   浏览器按 CP1252 解中文界面文案即成乱码。
/// 位置：已登记资产的 MIME 以 `ASSETS` 行内字面量为准，本函数是「后缀口径」的一侧，
///   两侧一致性由测试 `asset_table_mimes_agree_with_mime_of` 对账。
#[allow(dead_code)]
pub fn mime_of(path: &str) -> &'static str {
    if path.ends_with(".html") {
        "text/html; charset=utf-8"
    } else if path.ends_with(".css") {
        "text/css; charset=utf-8"
    } else if path.ends_with(".js") {
        "text/javascript; charset=utf-8"
    } else if path.ends_with(".svg") {
        "image/svg+xml"
    } else if path.ends_with(".png") {
        "image/png"
    } else if path.ends_with(".json") {
        "application/json"
    } else {
        "text/plain; charset=utf-8"
    }
}

/// 远端响应形态的 popup HTML：裸 `<body>` → 带运行时标记的 `<body>`。
/// ✓ 只替第一处（`replacen`，count = 1）：HTML 里 `<body` 的合法形态只有文档那一个开标签，
///   脚本串里若再出现同名片段，全量 `replace` 会把无关文本一起改掉。
/// 依据：标记的唯一消费者是前端传输选择（远程侧走 HTTP，本机侧走 `invoke`），
///   webview 直接读磁盘副本 ⇒ 无标记才是正确的本机形态。
/// 位置：磁盘副本保持无标记，注入只发生在这里。
pub fn render_popup_html() -> String {
    POPUP_HTML.replacen("<body>", "<body data-runtime=\"lan\">", 1)
}

#[cfg(test)]
mod tests {
    use super::{mime_of, ASSETS, POPUP_HTML, POPUP_PATH};

    /// 判据：`ASSETS` 每行的 MIME 字面量必须与 `mime_of(路径)` 同值，且路径唯一、
    ///   以 `/` 开头、不含 `..`。
    /// 可证伪：把某行 MIME 写错一个字母 ⇒ 同值断言转红；把两行写成同一路径 ⇒ 唯一性
    ///   断言转红（重复路径会让 `iter().find` 只命中第一行，第二行内容永远发不出去）。
    #[test]
    fn asset_table_mimes_agree_with_mime_of() {
        let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for (path, mime, body) in ASSETS {
            assert_eq!(mime_of(path), *mime, "资产 {path} 的 MIME 与后缀口径不一致");
            assert!(path.starts_with('/'), "资产路径必须是绝对路径: {path}");
            assert!(!path.contains(".."), "资产路径不得含穿越片段: {path}");
            assert!(
                seen.insert(*path),
                "资产路径重复，后一行永远发不出去: {path}"
            );
            assert!(!body.is_empty(), "资产 {path} 的内嵌内容为空");
        }
    }

    /// 判据：popup 的页面路径必须登记在表里（`server` 的页面判定与 302 目标都靠它）。
    /// 可证伪：删掉 `ASSETS` 里 `POPUP_PATH` 那一行 ⇒ 断言转红。
    #[test]
    fn popup_page_is_registered() {
        assert!(
            ASSETS.iter().any(|(p, ..)| *p == POPUP_PATH),
            "popup 页面缺席白名单"
        );
        assert!(
            !POPUP_HTML.contains("data-runtime"),
            "磁盘副本不得带 LAN 标记"
        );
    }

    /// 判据：每一行的内嵌正文必须等于**磁盘上同一路径**的那支文件。
    /// 依据：登记路径与 `include_str!` 的源文件按同一规则对齐（`dist/` + 去掉首斜杠的路径），
    ///   所以磁盘这一侧是**独立**口径——HTTP 侧的比对拿表证表，接错常量看不出来；
    ///   这里换成读文件才对得上。`include_str!` 不改写行尾，`read_to_string` 也不 ⇒ 可比。
    /// 可证伪：把某行的正文常量换成另一支已登记的脚本（`POPUP_JS` → `POPUP_AUDIO_JS`）⇒
    ///   那一行转红，而 `server` 侧按表比对的用例照样全绿。
    #[test]
    fn embedded_bodies_match_the_files_on_disk() {
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/dist");
        for (path, _, body) in ASSETS {
            let file = format!("{root}{path}");
            let on_disk = std::fs::read_to_string(&file)
                .unwrap_or_else(|e| panic!("资产 {path} 读不到 {file}: {e}"));
            assert_eq!(
                *body,
                on_disk.as_str(),
                "资产 {path} 的内嵌正文与磁盘文件不一致"
            );
        }
    }
}
