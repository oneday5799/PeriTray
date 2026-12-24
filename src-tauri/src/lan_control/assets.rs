//! 局域网控制的静态资产白名单：编译期内嵌两支页面运行所需的文件与「路径 → 内容」路由表。
//!
//! 依赖：无运行期依赖（内容在编译期由 `include_str!` 从 `src-tauri/dist` 取磁盘副本）
//! 提供：`ASSETS` / `POPUP_PATH` / `LOGIN_PATH` / `POPUP_HTML` / `LOGIN_HTML` / `BASE_CSS` /
//!       `POPUP_CSS` / `LAN_CSS` / `I18N_JS` / `LAN_TRANSPORT_JS` / `COMMON_JS` /
//!       `POPUP_LAN_JS` / `POPUP_MUSIC_JS` / `POPUP_AUDIO_JS` / `POPUP_DEVICES_JS` /
//!       `POPUP_JS` / `LAN_LOGIN_JS` / `render_popup_html` / `mime_of`
//!
//! ✓ 白名单即「编译期内嵌的文件清单」：新增 popup 或登录页的依赖必须同批登记，漏登记会在真机上
//!   表现为该条引用 404、页面半瞎（`check.mjs` 只查磁盘与 HTML 引用一致，运行期那一档看不见）。
//!   引用集 ↔ 登记集的双向对账由本文件末尾两条用例兜。
//! ✗ 不得改成「按请求路径读磁盘」：安装目录在 MSIX 下只读且 frontendDist 已编译期内嵌
//!   （见 AGENTS「开发与调试」），运行时读盘 = 发布件必然 404。

// ── 内嵌副本 ────────────────────────────────────────────

/// popup 页面本体。
/// ✓ 磁盘副本必须**不带** `data-runtime` 标记：同一份文件同时服务 webview 与浏览器，
///   标记只在远端响应上由 `render_popup_html` 注入。
pub const POPUP_HTML: &str = include_str!("../../dist/popup.html");

/// 两支页面各自的样式与脚本引用清单：popup = `dist/popup.html` 的三条样式 + 八条脚本，
/// 登录壳 = `dist/login.html` 的两条样式 + 两支脚本。
/// ⚠ 行序按引用序排，纯为读表对齐：`ASSETS` 是按键查表的常量表，浏览器里的执行序只由 HTML
///   的标签序决定（popup 顶层代码隐式依赖 `common.js` 先执行，见 AGENTS「前端架构备忘」），
///   表序对运行期零影响。引用集与登记集的互相覆盖由两条测试对账：
///   `every_page_reference_is_registered` 与 `no_registered_asset_goes_unreferenced`。
pub const BASE_CSS: &str = include_str!("../../dist/styles/base.css");
pub const POPUP_CSS: &str = include_str!("../../dist/styles/popup.css");
pub const LAN_CSS: &str = include_str!("../../dist/styles/lan.css");
pub const I18N_JS: &str = include_str!("../../dist/scripts/i18n.js");
pub const LAN_TRANSPORT_JS: &str = include_str!("../../dist/scripts/lan-transport.js");
pub const COMMON_JS: &str = include_str!("../../dist/scripts/common.js");
pub const POPUP_LAN_JS: &str = include_str!("../../dist/scripts/popup-lan.js");
pub const POPUP_MUSIC_JS: &str = include_str!("../../dist/scripts/popup-music.js");
pub const POPUP_AUDIO_JS: &str = include_str!("../../dist/scripts/popup-audio.js");
pub const POPUP_DEVICES_JS: &str = include_str!("../../dist/scripts/popup-devices.js");
pub const POPUP_JS: &str = include_str!("../../dist/scripts/popup.js");
pub const LAN_LOGIN_JS: &str = include_str!("../../dist/scripts/lan-login.js");

/// 登录壳页面本体：只有访问码输入框，✗ 不得扩成第二套控制页面（控制面在 popup）。
/// ✓ 与 popup 的磁盘副本同一口径——不带运行时标记，也不经任何渲染改写。
pub const LOGIN_HTML: &str = include_str!("../../dist/login.html");

/// popup 的请求路径（唯一口径：路由表、页面判定与渲染入口都引这里）。
pub const POPUP_PATH: &str = "/popup.html";

/// 登录页的请求路径（未认证时的跳转目标）。
/// ✗ 不得在 `server` 侧再留同值私有常量：页面路径与这张表同源，两处各改一半就是
///   「表里有、门里无」那一类缺陷。
pub const LOGIN_PATH: &str = "/login.html";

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
    // ⚠ 这一行的三格在生产路径上都不被读取：`/popup.html` 由 `server.rs` 的显式路由应答
    //   （内容取 `render_popup_html()`、MIME 由 `mime_of` 现算），`known_path` 也先命中
    //   `SESSION_PAGES`。
    // ✗ 不得因「内容位没人读」删行：这张表是「能被读到的路径」的唯一口径，页面路径的登记
    //   由 `page_paths_are_registered` 单独钉住。
    (POPUP_PATH, "text/html; charset=utf-8", POPUP_HTML),
    (LOGIN_PATH, "text/html; charset=utf-8", LOGIN_HTML),
    ("/styles/base.css", "text/css; charset=utf-8", BASE_CSS),
    ("/styles/popup.css", "text/css; charset=utf-8", POPUP_CSS),
    ("/styles/lan.css", "text/css; charset=utf-8", LAN_CSS),
    (
        "/scripts/i18n.js",
        "text/javascript; charset=utf-8",
        I18N_JS,
    ),
    (
        "/scripts/lan-transport.js",
        "text/javascript; charset=utf-8",
        LAN_TRANSPORT_JS,
    ),
    (
        "/scripts/common.js",
        "text/javascript; charset=utf-8",
        COMMON_JS,
    ),
    (
        "/scripts/popup-lan.js",
        "text/javascript; charset=utf-8",
        POPUP_LAN_JS,
    ),
    (
        "/scripts/popup-music.js",
        "text/javascript; charset=utf-8",
        POPUP_MUSIC_JS,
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
    (
        "/scripts/lan-login.js",
        "text/javascript; charset=utf-8",
        LAN_LOGIN_JS,
    ),
];

// ── 派生与渲染 ──────────────────────────────────────────

/// 后缀 → MIME。
/// ✓ 只覆盖白名单可能出现的形态；未知后缀回落 `text/plain`。
/// ✗ 不得回落 `application/octet-stream`——那会让浏览器按内容猜测，与
///   `X-Content-Type-Options: nosniff` 相反。
/// 依据：`text/javascript` 是 WHATWG MIME Sniffing 标准的现行 JS 类型（`application/javascript`
///   已废弃，Chrome/Firefox 仍认但 Safari 对 `application/json` 之外的形态无差异）；
///   `charset=utf-8` 必须显式带——HTTP 响应不继承 HTML 的 `<meta charset>`，漏掉时
///   浏览器按 CP1252 解中文界面文案即成乱码。
/// 位置：已登记资产的 MIME 以 `ASSETS` 行内字面量为准，本函数是「后缀口径」的一侧，
///   两侧一致性由测试 `asset_table_mimes_agree_with_mime_of` 对账。
/// ⚠ 生产侧今天只有一处取用它（页面分发按 popup 路径现算 MIME），表内其余行写的是字面量；
///   留 `pub` 是给登录页与尚未登记的资产复用同一后缀口径，不是第二份 MIME 来源。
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
    use super::{
        mime_of, ASSETS, LAN_CSS, LOGIN_HTML, LOGIN_PATH, POPUP_HTML, POPUP_MUSIC_JS, POPUP_PATH,
    };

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

    /// 判据：两支页面（popup 与登录页）的页面路径都必须登记在表里（`server` 的页面判定、
    ///   无会话可读名单与 302 目标都靠它）。
    /// 依据：页面路径不在 HTML 的引用清单里（没有页面自引用），双向对账看不见它 ⇒ 缺席时
    ///   真机表现是「302 到 /login.html 拿到 404」，与漏登记一条样式同一类缺陷。
    /// 可证伪：删掉 `ASSETS` 里 `POPUP_PATH` 或 `LOGIN_PATH` 那一行 ⇒ 对应断言转红。
    #[test]
    fn page_paths_are_registered() {
        assert!(
            ASSETS.iter().any(|(p, ..)| *p == POPUP_PATH),
            "popup 页面缺席白名单"
        );
        assert!(
            ASSETS.iter().any(|(p, ..)| *p == LOGIN_PATH),
            "登录页缺席白名单"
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

    /// 判据（测试侧口径）：从 HTML 取 `src="…"` / `href="…"` 的属性值，只留**本地**形态，
    ///   并按页面的挂载位置补成绝对路径。
    /// 依据：两支页面的引用全是无斜杠开头的相对路径，popup 又同时挂在 `/popup.html` 与 `/` 下 ⇒
    ///   两种挂载位置的解析结果同为 `/styles/…` 与 `/scripts/…`（登录页只挂 `/login.html` 一处），
    ///   与 `ASSETS` 的行同形可比。
    ///   外链 / `data:` / 片段形态一律跳过：它们本来就不该进白名单（取值含 `:` 即这两类之一）。
    /// ⚠ 本函数只读 HTML、不查表 ⇒ 才能作为「登记集」之外的独立一侧。
    fn local_refs(html: &str) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for attr in ["src=\"", "href=\""] {
            let mut rest = html;
            while let Some(at) = rest.find(attr) {
                let tail = &rest[at + attr.len()..];
                let Some(end) = tail.find('"') else { break };
                let value = &tail[..end];
                rest = &tail[end..];
                let local = !value.is_empty() && !value.contains(':') && !value.starts_with('#');
                if local {
                    let trimmed = value.trim_start_matches("./").trim_start_matches('/');
                    out.push(format!("/{trimmed}"));
                }
            }
        }
        out
    }

    /// 判据：`popup.html` 与 `login.html` 引用的每一条本地资产都必须登记在 `ASSETS` 里。
    /// 依据：漏登记在真机上表现为该条引用 404、页面半瞎；而按表自证的三条用例（分发命中、
    ///   MIME 对账、磁盘对账）与 `check.mjs` 都只比对表自身 ↔ 磁盘，看不出「表少了页面要的那行」。
    ///   引用集取两支页面的**并集**：只扫一支就等于让另一支脱保。
    /// ✓ 非空守卫必须逐页各断言一次：并集非空挡不住单页归零，恒绿的不是断言而是循环。
    /// 依据：`local_refs` 跳过含 `:` 的取值，所以「把某页引用整批改成外链」与「那页没写引用」
    ///   同形；单页归零后并集仍非空，循环照跑但只覆盖另一支页面。
    /// 可证伪：删掉 `("/scripts/i18n.js", …)` 或 `("/scripts/lan-login.js", …)` 那一行 ⇒
    ///   本条单独转红（注入实测）。
    #[test]
    fn every_page_reference_is_registered() {
        let popup_refs = local_refs(POPUP_HTML);
        let login_refs = local_refs(LOGIN_HTML);
        assert!(
            !popup_refs.is_empty(),
            "popup 页一条本地引用都没提到 ⇒ 循环空转，本条恒绿"
        );
        assert!(
            !login_refs.is_empty(),
            "登录页一条本地引用都没提到 ⇒ 循环空转，本条恒绿"
        );
        let refs: Vec<String> = popup_refs.into_iter().chain(login_refs).collect();
        for path in &refs {
            assert!(
                ASSETS.iter().any(|(p, ..)| *p == path.as_str()),
                "页面引用未登记进白名单: {path}"
            );
        }
    }

    /// 判据：`ASSETS` 里不得有两支页面都用不到的登记项（多登记 = 把未引用资产摆上局域网）。
    /// ✗ 不得为了消掉假红把比对放宽成子串 / 前缀匹配 —— 放宽后本条与上一条同时失效。
    /// ✓ 非空守卫同款：逐页断言引用非空，并断言剔除例外后登记表非空——恒绿的不是断言而是循环。
    /// 依据：登记表只剩两枚页面路径时 `for` 一轮不跑，本条对「登记了什么」就完全不设防。
    /// 可证伪：加一行 `("/scripts/settings.js", "text/javascript; charset=utf-8", …)`——正文取
    ///   该文件的磁盘真身（`include_str!`），免把「正文 ↔ 磁盘」那一判混进红集合 ⇒ 本条与
    ///   `server` 侧「白名单外路径 404」那一判同时转红（注入实测）。
    #[test]
    fn no_registered_asset_goes_unreferenced() {
        // 逐条例外：两枚页面路径都是本体，HTML 不会自引用自己，它们由页面路由分发而非资产分发。
        let exceptions: &[&str] = &[POPUP_PATH, LOGIN_PATH];
        let popup_refs = local_refs(POPUP_HTML);
        let login_refs = local_refs(LOGIN_HTML);
        assert!(
            !popup_refs.is_empty(),
            "popup 页一条本地引用都没提到 ⇒ 循环空转，本条恒绿"
        );
        assert!(
            !login_refs.is_empty(),
            "登录页一条本地引用都没提到 ⇒ 循环空转，本条恒绿"
        );
        assert!(
            ASSETS.len() > exceptions.len(),
            "剔除页面路径后无可对账的登记项 ⇒ 循环空转，本条恒绿"
        );
        let refs: Vec<String> = popup_refs.into_iter().chain(login_refs).collect();
        for (path, ..) in ASSETS {
            if exceptions.contains(path) {
                continue;
            }
            assert!(
                refs.iter().any(|r| r == path),
                "登记了页面未引用的资产: {path}"
            );
        }
    }

    /// 从 CSS 抓 `.前缀…` 形态的**完整类名**（读到非类名字符为止），去重后排序返回。
    /// 依据：类名字符集 = ASCII 字母数字 + `-` + `_`；`lan.css` 里每枚动画类名各出现两档
    ///   （正常档与 `prefers-reduced-motion` 档），去重是「集合相等」成立的前提。
    fn css_class_names(css: &str, prefix: &str) -> Vec<String> {
        let marker = format!(".{prefix}");
        let mut out: Vec<String> = Vec::new();
        let mut rest = css;
        while let Some(at) = rest.find(&marker) {
            let tail = &rest[at + marker.len()..];
            let end = tail
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
                .unwrap_or(tail.len());
            let name = format!("{prefix}{}", &tail[..end]);
            if !out.contains(&name) {
                out.push(name);
            }
            rest = &tail[end..];
        }
        out.sort();
        out
    }

    /// 从脚本抓 `"前缀…"` 形态的双引号字符串字面量（本仓 JS 统一双引号），去重后排序返回。
    fn js_string_names(js: &str, prefix: &str) -> Vec<String> {
        let marker = format!("\"{prefix}");
        let mut out: Vec<String> = Vec::new();
        let mut rest = js;
        while let Some(at) = rest.find(&marker) {
            let tail = &rest[at + marker.len()..];
            let Some(end) = tail.find('"') else { break };
            let name = format!("{prefix}{}", &tail[..end]);
            if !out.contains(&name) {
                out.push(name);
            }
            rest = &tail[end + 1..];
        }
        out.sort();
        out
    }

    /// 取脚本里 `const <name> = [ … ]` 方括号之间的片段——两组常量数组的字面量口径。
    /// 依据：切片以 `const` 声明为锚，✗ 不按行号定位（行号随任何编辑漂移）。
    fn const_array_body<'a>(js: &'a str, name: &str) -> &'a str {
        let head = format!("const {name} = [");
        let at = js
            .find(&head)
            .unwrap_or_else(|| panic!("脚本里找不到常量数组声明: {name}"));
        let body = &js[at + head.len()..];
        let end = body.find(']').expect("常量数组必须有闭括号");
        &body[..end]
    }

    /// 判据：LAN 音乐底栏的动画类名，CSS 定义集与脚本常量数组**逐项相等**（双向：CSS 有脚本无、
    ///   脚本有 CSS 无都算红），且脚本里**每一处**该族字面量（含内联 `replay` 调用点）都必须
    ///   落在 CSS 定义集里。
    /// 依据：两侧今天全靠人工对齐——`popup-music.js` 顶部的 `SWAP_CLASSES` / `NUDGE_CLASSES`
    ///   与 `lan.css` 的选择器各写一份，改一边不会有任何机械信号：脚本改名 = 动画静默不跑，
    ///   CSS 改名 = 留下永不命中的死样式。
    ///   抓取必须去重（`lan.css` 的正常档与 `prefers-reduced-motion` 档各写一遍同一类名），
    ///   ✗ 不得按 `lan-swap--` 前缀切一刀就当作拿到了名字——那样比对的是前缀而不是成员。
    /// 可证伪（注入实测）：把 `lan.css` 里 `lan-nudge--left` 的**两处**各改同一个字母 ⇒ 第二组
    ///   相等断言红（CSS 集与数组集成员不同）；只改其中一处 ⇒ 同一条相等断言照样红，左列多出
    ///   一枚近名——去重只并同名、不并近名，「正常档改了而 `prefers-reduced-motion` 档没跟上」
    ///   正是本锁要抓的半改形态；只改 `popup-music.js` 内联 `replay` 调用点的一枚字面量 ⇒
    ///   两组相等断言仍绿，只有第三条覆盖断言红。
    #[test]
    fn lan_music_animation_classes_agree_between_css_and_script() {
        let swap_defined = css_class_names(LAN_CSS, "lan-swap--");
        let nudge_defined = css_class_names(LAN_CSS, "lan-nudge--");
        assert!(
            !swap_defined.is_empty() && !nudge_defined.is_empty(),
            "lan.css 里一枚动画类都没抓到 ⇒ 提取失效，不得当成干净放行"
        );
        assert!(
            swap_defined.len() >= 2 && nudge_defined.len() >= 2,
            "去重后的定义集只剩一枚：左右两档方向类名必须各有一枚，否则本条在对上只写一档的漂移下恒绿"
        );
        let swap_in_array = js_string_names(
            const_array_body(POPUP_MUSIC_JS, "SWAP_CLASSES"),
            "lan-swap--",
        );
        let nudge_in_array = js_string_names(
            const_array_body(POPUP_MUSIC_JS, "NUDGE_CLASSES"),
            "lan-nudge--",
        );
        assert!(
            !swap_in_array.is_empty() && !nudge_in_array.is_empty(),
            "脚本侧两组常量数组里没抓到类名字面量 ⇒ 提取失效，不得当成干净放行"
        );
        assert_eq!(
            swap_defined, swap_in_array,
            "lan-swap-- 族：CSS 定义集与 SWAP_CLASSES 数组不一致"
        );
        assert_eq!(
            nudge_defined, nudge_in_array,
            "lan-nudge-- 族：CSS 定义集与 NUDGE_CLASSES 数组不一致"
        );
        for (prefix, defined) in [
            ("lan-swap--", &swap_defined),
            ("lan-nudge--", &nudge_defined),
        ] {
            let used = js_string_names(POPUP_MUSIC_JS, prefix);
            assert!(
                !used.is_empty(),
                "脚本里没抓到 {prefix} 族的任何字面量 ⇒ 提取失效，不得当成干净放行"
            );
            for name in &used {
                assert!(
                    defined.contains(name),
                    "脚本引用的动画类 {name} 在 lan.css 里没有定义：改名只改了一边"
                );
            }
        }
    }

    /// 判据：路由表的行数必须与本文件里「`pub const` + `: &str =` + 指向 `dist/` 的内嵌声明」
    ///   的条数成对——只补内嵌副本不补路由行（或反向删一行）都在这里转红。
    /// 依据：`dispatch.rs` 的局域网命令名对账把 `ASSETS` 的正文位当作**唯一**语料口径，
    ///   漏登记的那门前端文件永远进不了语料 ⇒ 它里面的命令名改名重新变成静默失效，
    ///   对账面比发布面窄就等于没对。实测今天两侧都是 14（12 个脚本 / 样式 + 两支页面）。
    /// ✓ 新增一门要随页面发布的前端文件 = 同批补一枚内嵌常量与一行路由表，两侧成对；
    ///   ✗ 不得改成在测试里另手写一份路径清单再数一遍——那份清单正是本条要防的形态。
    /// 可证伪：删掉 `("/scripts/popup.js", …)` 那一行 ⇒ 本条转红；只加内嵌常量不加路由行 ⇒
    ///   同样转红（两侧计数不再成对），而其余四条按表自证的用例都看不出少了那一行。
    #[test]
    fn shipped_asset_rows_match_embedded_declarations() {
        // needle 含转义引号，故本行源码文本自身不会被自己扫到。
        const NEEDLE: &str = ": &str = include_str!(\"../../dist/";
        let src = include_str!("assets.rs");
        let mut declared = 0usize;
        let mut rest = src;
        while let Some(at) = rest.find(NEEDLE) {
            declared += 1;
            rest = &rest[at + NEEDLE.len()..];
        }
        assert!(
            declared > 0,
            "本文件一枚指向 dist 的内嵌声明都没扫到 ⇒ 计数口径失效，不得当成干净放行"
        );
        assert_eq!(
            ASSETS.len(),
            declared,
            "内嵌副本声明数 {declared} 与路由表行数 {} 不成对：新增发布文件必须同批登记两侧",
            ASSETS.len()
        );
    }
}
