//! 界面文案的单一来源：语言包内嵌、当前语言持有、取值与回落。
//!
//! 依赖：`src-tauri/locales/{zh-CN,en-US}.json`（`include_str!` 编译期内嵌）
//! 提供：`Locale` / `current()` / `set()` / `resolve_system()` / `system_default()` /
//!       `t()` / `tf()` / `raw_pack()` / `locale_codes()`
//!
//! ✓ 本模块只做「取文案」：调用点在托盘线程、任务栏绘制线程与通知线程。
//! ✗ 任何持锁 / 跨线程等待都会踩架构纪律 1/2/7。
//! ✗ 不碰 UI 构造。
//! ⚠ `lang.` 命名空间的键保留语言码原大小写（`lang.zh-CN`）——前端按
//!   `"lang." + locale_codes()[i]` 拼键，键名必须与语言码同一份字符串；
//!   键名文法的大小写豁免由 `tools/check-i18n.mjs` 的 `LANG_KEY_RE` 兜底。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::OnceLock;

const ZH_RAW: &str = include_str!("../locales/zh-CN.json");
const EN_RAW: &str = include_str!("../locales/en-US.json");

/// 系统区域名的最大长度（LOCALE_NAME_MAX_LENGTH）。
#[cfg(target_os = "windows")]
const LOCALE_NAME_MAX: i32 = 85;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Locale {
    ZhCn = 0,
    EnUs = 1,
}

impl Locale {
    pub fn as_str(self) -> &'static str {
        match self {
            Locale::ZhCn => "zh-CN",
            Locale::EnUs => "en-US",
        }
    }

    /// 严格匹配小写语言码 + 大写地区码：配置值与 `VALID_LANGUAGES`
    /// 共用这一口径，宽松匹配会让「zh_cn」这类脏值静默入账。
    pub fn parse(code: &str) -> Option<Locale> {
        match code {
            "zh-CN" => Some(Locale::ZhCn),
            "en-US" => Some(Locale::EnUs),
            _ => None,
        }
    }
}

/// 支持的语言码清单（config 归一与前端下拉复用，单一来源）。
pub const fn locale_codes() -> [&'static str; 2] {
    ["zh-CN", "en-US"]
}

/// ✓ 用原子量而不是 Mutex：读点在托盘重建、任务栏重绘、通知线程三处，
///   ✗ 任何一条都不许为取一句文案而持锁（架构纪律 1/2）。
static CURRENT: AtomicU8 = AtomicU8::new(Locale::EnUs as u8);

pub fn current() -> Locale {
    match CURRENT.load(Ordering::Relaxed) {
        0 => Locale::ZhCn,
        _ => Locale::EnUs,
    }
}

pub fn set(locale: Locale) {
    CURRENT.store(locale as u8, Ordering::Relaxed);
}

/// 系统区域推导出的首启语言：进程内只解析一次。
/// ✓ 必须缓存：`config::normalize_config` 在 CONFIG 锁内被调用（写入路径
///   `finalize_before_persist`），未缓存就是「持锁做 FFI」（架构纪律 1）；
///   也兑现「首启解析一次后即固定」——运行期不再随系统语言漂移。
pub fn system_default() -> Locale {
    static SYSTEM_DEFAULT: OnceLock<Locale> = OnceLock::new();
    *SYSTEM_DEFAULT.get_or_init(resolve_system)
}

fn table(locale: Locale) -> &'static HashMap<String, String> {
    static ZH: OnceLock<HashMap<String, String>> = OnceLock::new();
    static EN: OnceLock<HashMap<String, String>> = OnceLock::new();
    match locale {
        Locale::ZhCn => ZH.get_or_init(|| load(ZH_RAW, Locale::ZhCn)),
        Locale::EnUs => EN.get_or_init(|| load(EN_RAW, Locale::EnUs)),
    }
}

fn load(raw: &str, locale: Locale) -> HashMap<String, String> {
    match serde_json::from_str::<HashMap<String, String>>(raw) {
        Ok(map) => map,
        // ✗ 不 panic：包是编译期内嵌的，坏包在 `tools/check-i18n.mjs` 就红了；
        //   这里只剩「发布件损坏」这一条路径，得让它退到英文而不是崩掉托盘线程。
        Err(e) => {
            crate::standard_log!(
                "[i18n] 语言包 {} 解析失败，退回空表：{}",
                locale.as_str(),
                e
            );
            HashMap::new()
        }
    }
}

/// 回落链的**唯一实现点**：当前语言 → `en-US` → `None`（`t()` 据此返回 key）。
/// ✓ 两张表由参数注入：生产传 OnceLock 里的真表，测试传构造表。
///   链序写反（先查 en 再查当前语言）在注入表下立刻失败；
///   ✗ 若函数内部直接读全局表，测试对「链序」完全失明。
fn lookup_in(
    cur: Locale,
    key: &str,
    zh: &HashMap<String, String>,
    en: &HashMap<String, String>,
) -> Option<String> {
    // cur 已是 en：回落分支是同表重查（多一次 hash + clone 的死分支），单查即全链。
    if cur == Locale::EnUs {
        return en.get(key).cloned();
    }
    zh.get(key).cloned().or_else(|| en.get(key).cloned())
}

/// 按指定语言取值的**唯一实现点**：生产 `t()` 与全部单测都走这里。
/// ✓ 单测把语言作为入参传入。
/// ✗ 不得为测试改写 `CURRENT` 全局——并行用例会互翻语言，上锁串行又违背本模块的
///   无锁读纪律。
fn t_in(loc: Locale, key: &str) -> String {
    lookup_in(loc, key, table(Locale::ZhCn), table(Locale::EnUs)).unwrap_or_else(|| key.to_string())
}

// ⚠ 消费点尚未接满。
// ✗ 不得为消 dead_code 警告删掉入口。
#[allow(dead_code)]
pub fn t(key: &str) -> String {
    t_in(current(), key)
}

/// 具名占位符替换（指定语言入口，与 `t_in` 同一口径）：只替换 `args` 里给出的
/// `{name}`，未知占位符原样留着。
fn tf_in(loc: Locale, key: &str, args: &[(&str, &str)]) -> String {
    let mut out = t_in(loc, key);
    for (name, value) in args {
        out = out.replace(&format!("{{{name}}}"), value);
    }
    out
}

#[allow(dead_code)]
pub fn tf(key: &str, args: &[(&str, &str)]) -> String {
    tf_in(current(), key, args)
}

/// 前端取包用的原始 JSON 文本（原始文本直取；解析发生在命令侧，一次）。
pub fn raw_pack(locale: Locale) -> &'static str {
    match locale {
        Locale::ZhCn => ZH_RAW,
        Locale::EnUs => EN_RAW,
    }
}

/// 从系统区域设置推断首启语言：中文 → `zh-CN`，其余与取不到都 → `en-US`。
///
/// 内部 unsafe 的安全性：缓冲区按 LOCALE_NAME_MAX 传入，API 保证不越界
/// 且以 NUL 结尾；用户级线程安全，可在任意线程调用。
#[cfg(target_os = "windows")]
pub fn resolve_system() -> Locale {
    use windows_sys::Win32::Globalization::GetUserDefaultLocaleName;

    let mut buf = [0u16; LOCALE_NAME_MAX as usize];
    // 失败返回 0，成功返回含 NUL 的写入长度
    let n = unsafe { GetUserDefaultLocaleName(buf.as_mut_ptr(), LOCALE_NAME_MAX) };
    if n <= 0 {
        return Locale::EnUs;
    }
    let name = String::from_utf16_lossy(&buf[..(n - 1) as usize]);
    // zh-CN / zh-TW / zh-HK 一律走简体：本仓只提供一份中文包，按「看得懂中文」判定
    if name.to_ascii_lowercase().starts_with("zh") {
        Locale::ZhCn
    } else {
        Locale::EnUs
    }
}

#[cfg(not(target_os = "windows"))]
pub fn resolve_system() -> Locale {
    Locale::EnUs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packs_builtin_keys_resolve_non_empty() {
        for code in locale_codes() {
            let loc = Locale::parse(code).unwrap();
            for key in ["app.name", "common.unknown", "lang.zh-CN", "lang.en-US"] {
                let v = t_in(loc, key);
                assert!(!v.is_empty(), "{code}/{key} 取到空串");
                assert_ne!(v, key, "{code}/{key} 回落成 key，说明包里没有这个键");
            }
        }
    }

    #[test]
    fn fallback_chain_current_then_en_then_none() {
        let mut zh = HashMap::new();
        zh.insert("shared".to_string(), "中文".to_string());
        let mut en = HashMap::new();
        en.insert("shared".to_string(), "English".to_string());
        en.insert("only-in-en".to_string(), "EN ONLY".to_string());
        // 当前语言有 ⇒ 用当前语言
        assert_eq!(
            lookup_in(Locale::ZhCn, "shared", &zh, &en).as_deref(),
            Some("中文")
        );
        // 当前语言缺 ⇒ 回落 en-US
        assert_eq!(
            lookup_in(Locale::ZhCn, "only-in-en", &zh, &en).as_deref(),
            Some("EN ONLY")
        );
        // en-US 自己也缺 ⇒ None（`t()` 据此返回 key）
        assert_eq!(lookup_in(Locale::EnUs, "nope", &zh, &en), None);
    }

    #[test]
    fn missing_key_returns_key_not_empty() {
        assert_eq!(
            t_in(Locale::ZhCn, "no.such.key.anywhere"),
            "no.such.key.anywhere"
        );
    }

    #[test]
    fn placeholder_replacement_only_named_args() {
        let raw = t_in(Locale::ZhCn, "common.count"); // zh: "共 {n} 项，剩 {left}"
        assert!(
            raw.contains("{n}") && raw.contains("{left}"),
            "包本身被改坏：{raw}"
        );
        assert_eq!(
            tf_in(Locale::ZhCn, "common.count", &[("n", "7")]),
            raw.replace("{n}", "7")
        );
        assert_eq!(
            tf_in(Locale::ZhCn, "common.count", &[("wrong", "7")]),
            raw,
            "未知占位符不得被动"
        );
        // 字面量期望：上面两条的期望值由包文案派生（文案一改判据跟着漂），
        // 这条钉死当前真值，防「改了包顺手改判据」。
        assert_eq!(
            tf_in(Locale::ZhCn, "common.count", &[("n", "7")]),
            "共 7 项，剩 {left}"
        );
    }

    #[test]
    fn locale_parse_rejects_case_and_empty() {
        assert_eq!(Locale::parse("zh-CN"), Some(Locale::ZhCn));
        assert_eq!(Locale::parse("en-US"), Some(Locale::EnUs));
        assert_eq!(Locale::parse("ZH-cn"), None);
        assert_eq!(Locale::parse(""), None);
        assert_eq!(Locale::parse("fr-FR"), None);
    }

    /// 语言名自指：`lang.*` 的取值是语言自己的名字，两包必须同键同值，
    /// 译者改任何一方都会在切语言后暴露。走 `raw_pack` 解析，不依赖 `CURRENT`。
    #[test]
    fn lang_name_keys_are_self_referential_in_both_packs() {
        for loc in [Locale::ZhCn, Locale::EnUs] {
            let pack: HashMap<String, String> =
                serde_json::from_str(raw_pack(loc)).expect("内嵌包必须是合法 JSON");
            assert_eq!(
                pack.get("lang.zh-CN").map(String::as_str),
                Some("简体中文"),
                "{} 包的 lang.zh-CN 必须是「简体中文」",
                loc.as_str()
            );
            assert_eq!(
                pack.get("lang.en-US").map(String::as_str),
                Some("English"),
                "{} 包的 lang.en-US 必须是 English",
                loc.as_str()
            );
        }
    }

    /// 缓存语义的稳定性断言。⚠ 局限：删掉 `get_or_init` 改成每次 `resolve_system()`
    /// 本用例照样通过（两次返回值仍相同）——「FFI 只调一次」由 `OnceLock` 结构 +
    /// 评审保证，未单测覆盖。
    #[test]
    fn system_default_is_stable_across_calls() {
        assert_eq!(system_default(), system_default());
    }
}
