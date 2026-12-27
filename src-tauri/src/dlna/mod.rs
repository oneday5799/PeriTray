//! DLNA 投播接收（DMR）模块树的根：子模块清单 + 生命周期装配。
//!
//! 依赖：`config::with_config`（意图快照）、`dlna::{model, runtime}`、`process::append_log`、
//!       `tauri`（`AppHandle` / `Manager`）
//! 提供：`install` / `request_shutdown`（装配与退出腿的两个入口）；子模块清单 =
//!       `model`（契约）/ `scpd`（描述文档与三份服务模板）/ `ssdp` / `httpd` / `soap` /
//!       `renderer` / `mpv` / `mpv_install` / `events` / `runtime`（生命周期 actor）
//!
//! ✓ 本文件只做装配，不做策略：绑端口 / 枚举网卡 / 拉起 mpv / 关停网络动作全在 `runtime` 的
//!   消费任务里（架构纪律 6）。
//! ✓ 子模块清单只在本文件登记：漏一支声明，那支文件既不进编译图也不进注释闸门——
//!   登记表按锚点计数，未声明的锚点连「删了判据会红」这层兜底都没有。
//! ✓ 接线点只有两种形态：`setup` 里的 `install`、三处退出腿里的 `request_shutdown`。
//! ✗ 不得在调用方直接摸 `runtime` 的类型：调用侧只见本文件的两个入口。
//! ✗ 子模块一律 `pub(crate)`：投播面没有 crate 外的消费者，升成 `pub` 等于给内部面开承诺。

use std::sync::Arc;

use tauri::{AppHandle, Manager};

pub(crate) mod events;
pub(crate) mod httpd;
pub(crate) mod model;
pub(crate) mod mpv;
pub(crate) mod mpv_install;
pub(crate) mod renderer;
pub(crate) mod runtime;
pub(crate) mod scpd;
pub(crate) mod soap;
pub(crate) mod ssdp;

use crate::config;
use crate::dlna::model::DlnaOptions;
use crate::dlna::runtime::{AppSink, Supervisor};
use crate::process::append_log;

/// actor 的模块内只读单例：退出腿的调用点摸不到 `AppHandle`，故在装配时留一份持有者。
/// ✓ 唯一写入口 = `install` 里 `app.manage` 的同一批，
///   ✗ 不得出现第二个写入点（两处各写一份必然改一半，且第二条腿会读到与界面不同的那枚 actor）。
/// 依据：`process.rs` 的哨兵窗口 WNDPROC 只有 `hwnd` 参数，拿不到 `AppHandle`；仓内同族退出
///   入口一律无参（`lan_control::request_shutdown`、`audio_notify::request_shutdown`）。
/// 位置：读侧口径见 `request_shutdown`。
static SUPERVISOR: std::sync::OnceLock<Arc<Supervisor>> = std::sync::OnceLock::new();

/// 判据：`Config` 的投播字段 → `DlnaOptions` 的唯一映射点（形态照
///   `LanControlOptions::from_config`）。
/// 依据：六枚 `dlna_*` 字段里只有五枚进选项包——`dlna_uuid` 是设备身份而不是用户意图，
///   进包等于给「生成后永不再变」的 UDN 开一条可被界面回写的路（判据见
///   `runtime::AppSink::device_uuid`）。
/// 位置：装配腿与命令层的未装配档共用本函数，✗ 不得在两处各拼一份字段清单。
pub(crate) fn desired_from_config() -> DlnaOptions {
    config::with_config(|c| DlnaOptions {
        enabled: c.dlna_enabled,
        port: c.dlna_port,
        interface_id: c.dlna_interface.clone(),
        name: c.dlna_name.clone(),
        mpv_path: c.dlna_mpv_path.clone(),
    })
}

/// 判据：装配 = 建 actor → 按持久化意图投递恢复，两步同批完成。
/// ✓ 与局域网控制的差别只在没有「事件槽位」那一层：状态广播直接走 `AppSink::Live`，
///   ✗ 不得为此复用 `lan_control::events::EventBusSlot`——那是远端页面的代际转发载体，
///   本机设置页要状态走命令返回值与 `STATUS_EVENT`。
/// ✓ 关闭态也照样建 actor：恢复只有「投递一次 apply」这一条路，✗ 不得为「配置里没开启」
///   另起一条不建 actor 的分支——装配只跑一次，走了那条分支的用户此后在设置页里开不动服务。
/// ✗ 不得在本函数里同步绑定端口、枚举网卡或探测 mpv：`setup` 跑在主线程（架构纪律 6），
///   而 `GetAdaptersAddresses` 没有超时参数，界面会被按在启动路径上。
/// 位置：`Arc<Supervisor>` 进 `app.manage` 与写 `SUPERVISOR` 的唯一入口。
pub fn install(app: &AppHandle) {
    // ✓ 意图位在 `with_config` 的读锁返回之后才交给 actor：CONFIG ↔ DLNA 两向都是禁边
    let desired = desired_from_config();
    let sup = Supervisor::new(AppSink::Live(app.clone()), desired.clone());
    app.manage(Arc::clone(&sup));
    // ✓ 与 `app.manage` 同批写入（判据见 `SUPERVISOR`）。忽略 `set` 的失败属「无状态后果」：
    //   装配全程只跑一次（`setup` 腿），落空即重复装配，此时保留首枚 actor 也比覆盖更正确——
    //   覆盖会让首枚 actor 的队列再没人关停，端口挂在无人持有的那一代上。
    let _ = SUPERVISOR.set(Arc::clone(&sup));
    if !desired.enabled {
        append_log("[dlna] 装配完成（配置未开启，等待界面命令）");
        return;
    }
    // 开机恢复：投递不等待（判据见 `Supervisor::post_restore`）
    sup.post_restore(desired);
}

/// 判据：退出腿只把关停动作排进队列，✗ 不得在退出路径 await 网络任务。
/// 依据：三处调用点里两处跑在主线程的泵里（`RunEvent::ExitRequested` 与哨兵窗口的 WNDPROC），
///   第三处在看门狗自愈腿里紧接 flush 与 `process::exit` ⇒ 等关停收尾就是把退出压成一次
///   同步阻塞（架构纪律 15）。
/// ✓ 接线必须存在，不是仪式：`set_exiting()` 之后 tokio 运行时仍活着，actor 会在 flush 窗口内
///   poll 到这次投递，`AppSink::commit_intent` 不受 `is_exiting` 拦（只拦 `emit`）
///   ⇒ 不接线的这段窗口里远端 SOAP 写仍可改配置并排进落盘队列，而 `flush_persist` 已经跑过。
/// ✓ 拿不到单例就直接返回：装配未跑（`setup` 之前退出）与退出竞态里的重复投递都是无后果路径，
///   没有第二种结局可报（「忽略 Result 要写明为什么安全」的「无状态后果」一档）。
/// 位置：三处退出腿里 `process::set_exiting()` 之后的唯一投波动作（次序紧随局域网关停）。
pub fn request_shutdown() {
    let Some(sup) = SUPERVISOR.get() else {
        return;
    };
    sup.post_shutdown();
}

// ── 测试 ────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// 判据：装配未跑（拿不到单例）时 `request_shutdown` 不 panic、也不产生任何状态。
    /// 可证伪：把取用改成 `SUPERVISOR.get().unwrap()` ⇒ 本用例转红（退出腿会 panic 在
    ///   WNDPROC 里，而那里没有 panic 捕获边界）。
    /// ⚠ 断言的是「无副作用」而不是「投了动作」：本编译图里 `install` 需要真 `AppHandle`
    ///   （无测试缝，判据见 `runtime::AppSink::recording`），故单例恒空；装配后的关停次序由
    ///   `runtime` 侧的 `shutdown_follows_the_fixed_order` 覆盖。
    #[test]
    fn request_shutdown_without_install_is_inert() {
        assert!(
            SUPERVISOR.get().is_none(),
            "装配需要真 AppHandle，测试编译图里必须从未写入"
        );
        request_shutdown();
        assert!(SUPERVISOR.get().is_none(), "退出腿不得反向装配 actor");
    }
}
