//! 局域网控制访问码的持久化：`data/lan_code.txt` 的读盘 / 写盘 / 删盘唯一实现点。
//!
//! 依赖：`process::data_dir`（与 `config.toml` 同一可写根，口径见该函数）
//! 提供：`Stored` / `path` / `load_at` / `save_at` / `delete_at` / `update_if_present_at` /
//!   `is_valid_code`
//!
//! ✓ 「文件的形态 = 访问码的模式」是本层唯一的模式口径，三档：不存在 = 每次启动随机新码、
//!   存在且 trim 后为空 = 不需要访问码、存在且是一枚合法码 = 记住的自定义码。
//! ✗ 不得再引第二处**对外**状态位（`Config` 字段、`LanStatus` 字段、任何能被读到的内存标志都不行）。
//! 依据：`commands::update_config` 每次保存都 `emit("config-changed", 整份 Config)`
//!   （`commands.rs:463`），口令进 `Config` 等于进事件载荷，并随快照流到弹窗页与远端页面的
//!   配置面——与协议「三类秘密不进载荷」直接冲突。
//! ✓ 档位的对外读数只许由 `load_at` 现算（`get_lan_control_code_mode` 是它的投影），
//!   ✗ 不得把档位塞进 `LanStatus`：那既是第二处状态位，又让停止态失去答案（本文件与运行态无关）。
//! ⚠ `AuthManager` 里的 `open` 字段是**执行态**而非对外口径：它只在起服务与本机写命令时由
//!   `Stored` 装配，没有任何读取端（`code_required` 走 `Stored` 现算，不走它），
//!   ✗ 不得为它新增对外 getter——那才是第二处状态位。
//! ✗ 码值不得进任何级别日志（`append_log` / `append_verbose_log`），不得进 `LanStatus` /
//!   事件载荷 / `title` / `data-*`；日志只许记「已记住 / 已改为不需要码 / 已回到随机 / 未能保存」
//!   这类动作。
//! 位置：动作日志的三条腿在 `commands.rs` 的本段命令里，本文件一次都不写日志。
//! ⚠ 落盘本身是用户显式要求的例外，保护级别 = `config.toml` 同级（同目录、同权限）；
//!   威胁模型是局域网远端，不是能读本机磁盘的本地攻击者。

use std::io;
use std::path::{Path, PathBuf};

/// 记住的访问码文件路径（`config.toml` 之外另有一支数据文件的既有做法见
/// `wireless_24g/persist.rs:46` 的 `cache_path`）。
/// ✓ 真实路径只由本函数给出，其余函数一律收 `&Path`。
/// 依据：收 `&Path` 才能把单测关进临时目录，✗ 生产函数不得读写用户真实 `data/`。
pub(crate) fn path() -> PathBuf {
    crate::process::data_dir().join("lan_code.txt")
}

/// 访问码字符合法性：长度 6..=16 且每个字节都在 `A-Za-z0-9_-`。
/// ✗ 不得放宽字符集或长度档（放宽就是把「随机码那档强度」的下界改掉）。
/// 依据：字符集与随机码同源——`auth.rs:38` 的 `ACCESS_CODE_BYTES = 12` 经
///   `URL_SAFE_NO_PAD` 编码恰好是 16 个该集合内的字符，自定义码用同一集合才不会
///   出现「随机码本身过不了校验」。上界 16 = 与随机码同长（登录页 `.lan-code-input`
///   带 `letter-spacing: 2px`，手机键盘输更长的码要横向滚动才看得全）。下界 6 取
///   组合数下界：本集合 64 枚字符 ⇒ 6 位 = 64^6 ≈ 6.9×10^10 组合，按
///   `Limits::GLOBAL_ATTEMPTS = 30` / `Limits::WINDOW_MS = 60_000` 的全局上限
///   （0.5 次/秒，多来源共用这一档，是穷举能拿到的最快速率）算出
///   6.9×10^10 / 0.5 ≈ 1.4×10^11 秒 ≈ 4.4×10^3 年；per-IP 档
///   （`Limits::PER_IP_ATTEMPTS = 5` / 同一窗口 = 1/12 次/秒）单台更慢，
///   取更宽的那档才是可复核的下界。
/// 位置：唯一判定入口；`load_at` 的兜底与命令层的入参校验都调本函数，✗ 不得各写一份。
pub(crate) fn is_valid_code(code: &str) -> bool {
    (6..=16).contains(&code.len())
        && code
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// 记住的访问码的三档形态 = 文件形态的读出结果（口径见文件头）。
/// ✗ 不 derive `Debug`（`Custom` 装的就是口令本体，判据同 `auth.rs::AuthManager`）；
///   断言一律走 `matches!` + `code()`，✗ 不得为省一句 `assert!` 把口令引进 panic 输出。
#[derive(Clone)]
pub(crate) enum Stored {
    /// 文件不存在 / 读不到 / 内容不是合法码 ⇒ 每次启动随机新码（fail-safe 回落档）
    Random,
    /// 文件存在且 trim 后为空 ⇒ 不需要访问码。
    /// 依据：空内容不可能是「写坏的半成品」——`save_at` 走 tmp + `rename` 的原子替换，落进
    ///   磁盘的只有完整新值与完整旧值两种，所以空文件必然是用户显式清空的结果，放宽门禁
    ///   不会被一次断电伪装出来。
    Open,
    /// 文件里有一枚合法码 ⇒ 记住的自定义码
    Custom(String),
}

impl Stored {
    /// 档位标签：`get_lan_control_code_mode` 对设置页的取值口径（前端按它选文案与入口）。
    /// ✓ 三档穷尽由 `match` 兜，✗ 不得用默认分支返 `"random"`（新增档位会静默塌档）。
    pub(crate) fn tag(&self) -> &'static str {
        match self {
            Stored::Random => "random",
            Stored::Open => "open",
            Stored::Custom(_) => "custom",
        }
    }

    /// 记住的码本体：只有自定义档有值。
    pub(crate) fn code(&self) -> Option<&str> {
        match self {
            Stored::Custom(code) => Some(code),
            Stored::Random | Stored::Open => None,
        }
    }
}

/// 读盘：一次读出「不需要码 / 记住的码 / 回落随机」三档形态（口径见 `Stored`）。
/// ✓ 文件读不到（不存在 / IO 失败 / 非 UTF-8）一律 `Random`；✗ 脏文件既不得让服务「无码可用」，
///   也不得折成 `Open`——放宽门禁那一档只能由用户显式写入空内容产生（判据顺序 = 先判空、再判合法性）。
/// 依据：读失败与内容非法在用户侧是同一件事（「这次没记住」），✗ 不得为它们新增错误档；
///   容忍行尾是必需的：文件可被记事本改过，留下的 `\r` 会让一枚合法码整条判非法而掉回随机档。
pub(crate) fn load_at(file: &Path) -> Stored {
    let Ok(raw) = std::fs::read_to_string(file) else {
        return Stored::Random;
    };
    let code = raw.trim_end();
    if code.is_empty() {
        return Stored::Open;
    }
    if !is_valid_code(code) {
        return Stored::Random;
    }
    Stored::Custom(code.to_string())
}

/// 原子写：`<path>.tmp` 落定后 `rename` 替换，父目录不存在先建。
/// ✓ 形态逐字沿用 `config::write_config_atomically`（先 `sync_all` 再 rename，
///   失败清临时文件）；临时文件与目标文件同卷，rename 才具备原子性。
/// ✓ 本层不校验入参：非空内容必须由调用方先过 `is_valid_code`（命令层的入参闸），
///   唯一合法的例外是写空串——那是 `Stored::Open` 的磁盘形态（不需要访问码档）。
/// 依据：口令文件的可见态只有「完整新值」与「完整旧值」两种，半截内容会让下一次
///   `load_at` 判非法 ⇒ 静默回落随机码，用户以为记住了其实没有。
pub(crate) fn save_at(file: &Path, code: &str) -> io::Result<()> {
    use std::io::Write;
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = append_tmp(file);
    let result = std::fs::File::create(&tmp)
        .and_then(|mut f| {
            f.write_all(code.as_bytes())?;
            f.sync_all()?;
            Ok(())
        })
        .and_then(|_| std::fs::rename(&tmp, file));
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// 删盘：文件不存在视为成功（幂等）。
/// 依据：清除动作的语义是「之后不再有记住的码」，本来就没有 ⇒ 目标已达成；
///   ✗ 不得把 `NotFound` 报成失败，那会让「清空并保存」在首次使用时无故转红。
pub(crate) fn delete_at(file: &Path) -> io::Result<()> {
    match std::fs::remove_file(file) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// 仅当文件已存在才覆写；不存在 ⇒ 什么都不做。
/// ✓ 这就是「随机档不得因为重置而开始记住」的唯一实现点（`reset_lan_control_access_code` 用它）。
/// 依据：随机模式下重置必须保持随机——此刻凭空建一个文件就把用户切成了「记住」模式，
///   而用户从未要求记住任何码。
/// ⚠ 无码档（空文件）在「文件已存在」这一判里与自定义档同档 ⇒ 重置会写入一枚码而升档成
///   自定义，那是「随机」按钮的语义（用户要的正是「给我一枚随机码」），✗ 不得为它再加一条
///   「空文件算不存在」的特例（加完随机档与无码档就共用了同一个「存在性」含义）。
pub(crate) fn update_if_present_at(file: &Path, code: &str) -> io::Result<()> {
    if !file.exists() {
        return Ok(());
    }
    save_at(file, code)
}

/// `<path>.tmp` 形态（不给 `Path` 加方法，就地拼一次）。
fn append_tmp(file: &Path) -> PathBuf {
    let mut os = file.as_os_str().to_os_string();
    os.push(".tmp");
    PathBuf::from(os)
}

// ── 测试 ────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// 临时目录按「pid + 用例名」命名。
    /// ✓ 每支用例独占一支子目录：只按 pid 分档时，并行用例收尾的 `remove_dir_all` 会把
    ///   另一支刚写好的文件连目录一起删掉（实测：`save_at` 报 `NotFound`、`load_at` 回 `None`）。
    /// 位置：仿 `config.rs` 的 `b11_temp_dir`，在其之上多一枚用例名。
    fn temp_dir(case: &str) -> PathBuf {
        std::env::temp_dir().join(format!("peritray-lancode-{}-{}", std::process::id(), case))
    }

    /// 判据：save→load 必须原样回读，且不残留 `.tmp`。
    /// 可证伪：删掉 `save_at` 的 rename ⇒ 读不到目标文件转红；
    ///   删掉失败清理支不影响本条（成功腿本就不该留临时文件，留了就是第二条真值）。
    #[test]
    fn save_then_load_roundtrip() {
        let dir = temp_dir("roundtrip");
        std::fs::create_dir_all(&dir).expect("临时目录必须能建");
        let file = dir.join("code.txt");
        save_at(&file, "Ab3_-9").expect("写入应成功");
        assert_eq!(load_at(&file).code(), Some("Ab3_-9"));
        assert!(!append_tmp(&file).exists(), "成功后不得残留临时文件");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 判据：父目录不存在时 `save_at` 自己建目录（首启时 `data/` 可能还没被谁建过）。
    /// 可证伪：删掉 `create_dir_all` 那一支 ⇒ 本条转红。
    #[test]
    fn save_creates_missing_parent() {
        let dir = temp_dir("missing-parent");
        let file = dir.join("sub").join("deep.txt");
        save_at(&file, "123456").expect("应能补出父目录后写入");
        assert_eq!(load_at(&file).code(), Some("123456"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 判据：`update_if_present_at` 只在文件已存在时覆写，✗ 不得新建文件。
    /// 可证伪：把它体内的存在性早退删掉 ⇒ 第二条断言转红（随机模式被重置成「已记住」）。
    #[test]
    fn update_if_present_never_creates_the_file() {
        let dir = temp_dir("update-present");
        std::fs::create_dir_all(&dir).expect("临时目录必须能建");
        let absent = dir.join("absent.txt");
        let _ = std::fs::remove_file(&absent);
        update_if_present_at(&absent, "aaaaaaaa").expect("不存在的覆写应静默成功");
        assert!(!absent.exists(), "不存在时不得新建文件");
        let present = dir.join("present.txt");
        save_at(&present, "aaaaaaaa").expect("写入应成功");
        update_if_present_at(&present, "bbbbbbbb").expect("已存在时应覆写");
        assert_eq!(load_at(&present).code(), Some("bbbbbbbb"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 判据：删除是幂等的——连删两次、删从未存在过的都回 `Ok`。
    /// 可证伪：把 `delete_at` 的 `NotFound` 豁免删掉 ⇒ 第二次与第三次 `expect` 转红。
    #[test]
    fn delete_is_idempotent() {
        let dir = temp_dir("delete");
        std::fs::create_dir_all(&dir).expect("临时目录必须能建");
        let file = dir.join("delete.txt");
        save_at(&file, "cccccccc").expect("写入应成功");
        delete_at(&file).expect("首次删除应成功");
        assert!(
            matches!(load_at(&file), Stored::Random),
            "删除后应回到每次启动随机档"
        );
        delete_at(&file).expect("重复删除必须幂等");
        delete_at(&dir.join("never-existed.txt")).expect("删不存在的文件必须幂等");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 判据：脏内容一律回落随机档（读不到 / 含非法字符 / 越界长度同形，都是「这次没记住」）。
    /// 可证伪：把 `load_at` 的 `is_valid_code` 判定摘掉 ⇒ 含空格、含中文、含 `+`/`=`
    ///   与 17 字符四档全部转红。
    #[test]
    fn dirty_content_falls_back_to_random_mode() {
        let dir = temp_dir("dirty");
        std::fs::create_dir_all(&dir).expect("临时目录必须能建");
        let cases = [
            ("space.txt", "abc def"),
            ("cjk.txt", "访问码abcdef"),
            ("pad.txt", "abcdef+="),
            ("long.txt", "12345678901234567"),
            ("short.txt", "abcde"),
        ];
        for (name, content) in cases {
            let file = dir.join(name);
            std::fs::write(&file, content).expect("脏样本必须写得进去");
            assert!(
                matches!(load_at(&file), Stored::Random),
                "{name} 的内容不应被当成有效码"
            );
        }
        assert!(
            matches!(load_at(&dir.join("missing.txt")), Stored::Random),
            "文件不存在应是随机档"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 判据：空内容（含只有空白 / 只有换行）= 不需要访问码档，与「脏文件回落随机」不同档。
    /// ✓ 「无码档」与「随机档」的磁盘形态必须不同（空文件 vs 文件缺席）——这是清空腿写空文件
    ///   而**不删文件**的全部理由，两档一旦同形就无法回答「回到每次启动随机」。
    /// 可证伪：摘掉 `load_at` 的空串早退 ⇒ 三档空样本都掉进 `is_valid_code` 失败支、本条转红
    ///   （用户清空访问码却被当成「没记住」，下一次重启又要码）；把「空」并进「脏」那一支
    ///   ⇒ 本条同样转红（无码档被静默撤回随机档）；把命令层清空腿改成删文件 ⇒ 最后一条转红。
    #[test]
    fn empty_file_means_open_access() {
        let dir = temp_dir("open");
        std::fs::create_dir_all(&dir).expect("临时目录必须能建");
        for (name, content) in [
            ("empty.txt", ""),
            ("blank.txt", "   "),
            ("crlf.txt", "\r\n"),
        ] {
            let file = dir.join(name);
            std::fs::write(&file, content).expect("空样本必须写得进去");
            assert!(matches!(load_at(&file), Stored::Open), "{name} 应是无码档");
        }
        let contrast = dir.join("shape.txt");
        save_at(&contrast, "").expect("空串必须写得进去（无码档的磁盘形态）");
        assert!(matches!(load_at(&contrast), Stored::Open));
        delete_at(&contrast).expect("删除应成功");
        assert!(
            matches!(load_at(&contrast), Stored::Random),
            "删掉文件与写成空档必须是两档，否则「回到每次随机」无从表达"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 判据：档位标签是三档各自的字面量，`Custom` 的标签不随码值变；只有自定义档交得出码。
    /// 可证伪：把 `Stored::tag` 任一臂改名 ⇒ 对应断言转红；给 `code()` 的无码臂错返 `Some`
    ///   ⇒ 后两条转红。
    #[test]
    fn mode_tags_and_code_are_pinned() {
        assert_eq!(Stored::Random.tag(), "random");
        assert_eq!(Stored::Open.tag(), "open");
        let custom = Stored::Custom("abcdef".to_string());
        assert_eq!(custom.tag(), "custom");
        assert_eq!(custom.code(), Some("abcdef"));
        assert_eq!(Stored::Open.code(), None);
        assert_eq!(Stored::Random.code(), None);
    }

    /// 判据：CRLF 结尾仍读出干净的码（记事本改过文件是常态）。
    /// 可证伪：删掉 `load_at` 的 `trim_end` ⇒ 本条转红（`\r` 不在字符集里）。
    #[test]
    fn trailing_crlf_is_tolerated() {
        let dir = temp_dir("crlf");
        std::fs::create_dir_all(&dir).expect("临时目录必须能建");
        let file = dir.join("crlf.txt");
        std::fs::write(&file, "Zz9_01\r\n").expect("CRLF 样本必须写得进去");
        assert_eq!(load_at(&file).code(), Some("Zz9_01"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 判据：长度与字符集两条界都按 `is_valid_code` 的字面档位生效。
    /// 可证伪：把 `6..=16` 改成 `6..=15` ⇒ 16 字符那档转红；放宽字符集 ⇒ 含 `+` 那档转红。
    #[test]
    fn code_validity_bounds_are_pinned() {
        for good in ["abcdef", "Ab3_-9", "1234567890123456", "zzzzzz"] {
            assert!(is_valid_code(good), "{good} 应是合法码");
        }
        for bad in [
            "",
            "abcde",
            "12345678901234567",
            "abc def",
            "abcdé",
            "访问码abcdef",
            "abcdef+=",
            "abcdef\r",
        ] {
            assert!(!is_valid_code(bad), "{bad} 不应是合法码");
        }
    }
}
