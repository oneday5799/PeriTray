//! 局域网控制访问码的持久化：`data/lan_code.txt` 的读盘 / 写盘唯一实现点。
//!
//! 依赖：`process::data_dir`（与 `config.toml` 同一可写根，口径见该函数）
//! 提供：`Stored` / `path` / `load_at` / `load_at_checked` / `save_at` / `is_valid_code`
//!
//! ✓ 「文件的形态 = 访问码的模式」是本层唯一的模式口径，只有两档：文件里有一枚合法码 =
//!   需要访问码；其余一切（不存在 / 读不到 / 空 / 内容非法）= 不需要访问码。
//! ✗ 不得再引第二处**对外**状态位（`Config` 字段、`LanStatus` 字段、任何能被读到的内存标志都不行）。
//! 依据：`commands::update_config` 每次保存都 `emit("config-changed", 整份 Config)`
//!   （`commands.rs:463`），口令进 `Config` 等于进事件载荷，并随快照流到弹窗页与远端页面的
//!   配置面——与协议「三类秘密不进载荷」直接冲突。
//! ✓ 档位的对外读数就是 `get_lan_control_access_code` 交出的那枚串：空串 = 不需要访问码，
//!   非空 = 要码。✗ 不得另开一枚「档位命令」把同一件事说第二遍（两处口径必改一半），
//!   ✗ 也不得把档位塞进 `LanStatus`——档位与运行态无关，停止态同样有答案。
//! ⚠ `AuthManager` 里的 `open` 字段是**执行态**：只在起服务与本机写命令两腿由 `Stored` 装配，
//!   读取端只有 `try_login` 的门禁支与 `code_required`（引导载荷据此渲染），
//!   ✗ 不得把它当设置页的档位读数——设置页永远读那枚串。
//! ✗ 码值不得进任何级别日志（`append_log` / `append_verbose_log`），不得进 `LanStatus` /
//!   事件载荷 / `title` / `data-*`；日志只许记「已记住 / 已改为不需要访问码 / 已重置 / 未能保存」
//!   这类动作。
//! 位置：动作日志的各条腿在 `commands.rs` 的本段命令里，本文件一次都不写日志。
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
/// ✗ 不得放宽字符集或长度档（放宽就是把生效码强度的下界改掉）。
/// 依据：字符集与随机码同源——`auth.rs::ACCESS_CODE_BYTES`（12）经
///   `URL_SAFE_NO_PAD` 编码恰好是 16 个该集合内的字符，自定义码用同一集合才不会
///   出现「随机发的那枚码本身过不了校验」。上界 16 = 与随机码同长（登录页 `.lan-code-input`
///   带 `letter-spacing: 2px`，手机键盘输更长的码要横向滚动才看得全）。下界 6 取
///   组合数下界：本集合 64 枚字符 ⇒ 6 位 = 64^6 ≈ 6.9×10^10 组合，按
///   `Limits::GLOBAL_ATTEMPTS = 30` / `Limits::WINDOW_MS = 60_000` 的全局上限
///   （0.5 次/秒，多来源共用这一档，是穷举能拿到的最快速率）算出
///   6.9×10^10 / 0.5 ≈ 1.4×10^11 秒 ≈ 4.4×10^3 年；per-IP 档
///   （`Limits::PER_IP_ATTEMPTS = 5` / 同一窗口 = 1/12 次/秒）单台更慢，
///   取更宽的那一组数才是可复核的下界。
/// 位置：唯一判定入口；`load_at` 的归档与命令层的入参校验都调本函数，✗ 不得各写一份。
pub(crate) fn is_valid_code(code: &str) -> bool {
    (6..=16).contains(&code.len())
        && code
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// 记住的访问码的两档形态 = 文件形态的读出结果（口径见文件头）。
/// ✗ 不 derive `Debug`（`Custom` 装的就是口令本体，判据同 `auth.rs::AuthManager`）；
///   断言一律走 `matches!` + `code()`，✗ 不得为省一句 `assert!` 把口令引进 panic 输出。
#[derive(Clone)]
pub(crate) enum Stored {
    /// 不需要访问码：文件不存在 / 读不到 / 内容为空 / 内容不是合法码。
    /// 依据：本档的判据是「文件里有没有一枚输得出来的码」，脏内容显然输不出来 ⇒ 与「没有码」
    ///   同档；两档穷尽后不再有第三种「说不清」的形态，界面与门禁不可能各说一套。
    Open,
    /// 文件里有一枚合法码 ⇒ 记住的自定义码
    Custom(String),
}

impl Stored {
    /// 记住的码本体：只有自定义档有值。
    pub(crate) fn code(&self) -> Option<&str> {
        match self {
            Stored::Custom(code) => Some(code),
            Stored::Open => None,
        }
    }
}

/// 读盘：一次读出「不需要访问码 / 记住的码」两档形态（口径见 `Stored`）。
/// ✓ 文件读不到（不存在 / IO 失败 / 非 UTF-8）与内容非法一律 `Open`；✗ 不得为它们新开一档，
///   也 ✗ 不得折成「要码却无码可用」——那一档会让服务在跑而谁都进不来（兜底取向见
///   `auth.rs::from_stored`）。
/// 依据：读失败与内容非法在用户侧是同一件事（「盘上没有输得出来的码」），✗ 不得为它们新增错误档；
///   空串天然落进 `is_valid_code` 的失败支（长度下界 6），✗ 不得在它之前另写一条空判早退
///   ——那会把「空文件」与「脏文件」重新拆成两档。
///   容忍行尾是必需的：文件可被记事本改过，留下的 `\r` 会让一枚合法码整条判非法而落进无码档。
/// 位置：本函数是「说不清」塌进无码档的唯一收口，解析体只在 `load_at_checked`。
pub(crate) fn load_at(file: &Path) -> Stored {
    load_at_checked(file).unwrap_or(Stored::Open)
}

/// 读盘并区分「确认无码」与「说不清」——解析的唯一实现点（对外两档由 `load_at` 交本函数兜底塌成）。
/// ✓ 三档划分：`Some(Stored::Open)` = 文件不存在（`NotFound`）或整读成功但内容非法（确认无码档）；
///   `Some(Stored::Custom)` = 读到一枚合法码；`None` = 非 `NotFound` 的读盘错误（说不清）。
/// ✗ 不得把非 `NotFound` 的读盘错误折进 `Open`：那会把「盘上读不出来」当成「盘上确是无码」，
///   让调用方据以放宽一道已经装好的门（缺陷链与判据见 `runtime.rs::reconcile_stored_code`）。
/// 依据：原子写已排除「读到半截内容」（结论见 `save_at` 头），读盘只剩「整读成功」与「整读失败」
///   两态；失败里 `NotFound` 是可确认的无码，其余（杀软 / 索引器在新 rename 出来的文件上短暂
///   独占共享读一类）是说不清，两件事不得混为一档。
/// 位置：`load_at` 只做 `unwrap_or(Open)` 的薄壳，✗ 不得在它之外再复制一份判档代码。
pub(crate) fn load_at_checked(file: &Path) -> Option<Stored> {
    let raw = match std::fs::read_to_string(file) {
        Ok(raw) => raw,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Some(Stored::Open),
        Err(_) => return None,
    };
    let code = raw.trim_end();
    if !is_valid_code(code) {
        return Some(Stored::Open);
    }
    Some(Stored::Custom(code.to_string()))
}

/// 原子写：`<path>.tmp` 落定后 `rename` 替换，父目录不存在先建。
/// ✓ 形态逐字沿用 `config::write_config_atomically`（先 `sync_all` 再 rename，
///   失败清临时文件）；临时文件与目标文件同卷，rename 才具备原子性。
/// ✓ 本层不校验入参：非空内容必须由调用方先过 `is_valid_code`（命令层的入参闸），
///   唯一合法的例外是写空串——那是无码档的磁盘形态之一（与文件缺席同档，判据见文件头）。
/// 依据：口令文件的可见态只有「完整新值」与「完整旧值」两种，半截内容会让下一次
///   `load_at` 判非法 ⇒ 无码档被凭空放宽，而用户以为码还记在那里。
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

    /// 判据：文件不存在与脏内容同档 = 不需要访问码（读不到 / 含非法字符 / 越界长度一律同形）。
    /// 可证伪：把 `load_at_checked` 的 `is_valid_code` 判定摘掉 ⇒ 含空格、含中文、含 `+`/`=`
    ///   与 17 字符四档全部转红（脏内容被当成码装上，谁都输不出来）。
    #[test]
    fn missing_or_dirty_file_means_open_access() {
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
                matches!(load_at(&file), Stored::Open),
                "{name} 的内容不应被当成有效码"
            );
        }
        assert!(
            matches!(load_at(&dir.join("missing.txt")), Stored::Open),
            "文件不存在就是不需要访问码"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 判据：空内容（含只有空白 / 只有换行）= 不需要访问码档，且**写空串与不写文件同档**——
    ///   两档口径下没有「第三种空」要区分，故清空腿只许走 `save_at(&file, "")` 这一条写腿。
    /// 可证伪：把 `Stored::Open` 改成只在「文件存在且空」时产生 ⇒ 末条 `missing` 断言转红；
    ///   给 `load_at_checked` 补一条「空文件另折成要码」的分支 ⇒ 前三档样本转红。
    #[test]
    fn empty_file_and_absent_file_are_the_same_mode() {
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
        save_at(&contrast, "").expect("空串必须写得进去（无码档的磁盘形态之一）");
        assert!(matches!(load_at(&contrast), Stored::Open));
        assert!(
            matches!(load_at(&dir.join("never-written.txt")), Stored::Open),
            "写出的空文件与从未存在的文件必须同档，否则两档口径就漏出了第三种形态"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 判据：只有自定义档交得出码，且交出的就是文件里那一枚；无码档永远是 `None`。
    /// 可证伪：给 `code()` 的 `Open` 臂错返 `Some` ⇒ 第二条转红（无码档会冒出一枚码上屏）；
    ///   把 `Custom` 臂改成返 `None` ⇒ 第一条转红（记住的码永远填不回输入框）。
    #[test]
    fn only_a_stored_code_yields_a_value() {
        assert_eq!(Stored::Custom("abcdef".to_string()).code(), Some("abcdef"));
        assert_eq!(Stored::Open.code(), None);
    }

    /// 判据：CRLF 结尾仍读出干净的码（记事本改过文件是常态）。
    /// 可证伪：删掉 `load_at_checked` 的 `trim_end` ⇒ 本条转红（`\r` 不在字符集里）。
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

    /// 判据：非 `NotFound` 的读盘失败落进 `load_at_checked` 的 `None`（说不清）档，且薄壳 `load_at`
    ///   把它塌回对外两档里的 `Open`——内部三档不得漏出界面对外读数。
    /// 可证伪：把 `load_at_checked` 的 `Err(_) => return None` 折成 `Some(Stored::Open)` ⇒
    ///   `None` 那条转红（说不清被当成确认无码，对账腿据此降档）；把它整段删早退 ⇒ 塌壳那条转红。
    /// ⚠ 触发用的是「路径指向一枚目录」：Windows 实测对目录 `read_to_string` 的 `kind()` =
    ///   `PermissionDenied`（`raw_os_error = 5`），与「杀软 / 索引器短暂独占共享读」同类，非
    ///   `NotFound`；缺文件才回 `NotFound`。断言只钉「非 NotFound」与「落 None」两档，
    ///   ✗ 不得把具体 `kind` 写死进判据（跨平台取值不同）。
    #[test]
    fn unreadable_read_is_say_cant_not_confirmed_open() {
        let dir = temp_dir("unreadable");
        std::fs::create_dir_all(&dir).expect("目录必须能建");
        let err =
            std::fs::read_to_string(&dir).expect_err("读目录应失败，否则 `None` 档没有真实触发");
        assert_ne!(
            err.kind(),
            io::ErrorKind::NotFound,
            "这条腿触发的必须是非 NotFound 的读盘失败，而不是「文件不存在」那一档"
        );
        assert!(
            load_at_checked(&dir).is_none(),
            "非 NotFound 的读盘失败应落说不清档"
        );
        assert!(
            matches!(load_at(&dir), Stored::Open),
            "薄壳 `load_at` 必须把说不清塌回对外两档里的无码档"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
