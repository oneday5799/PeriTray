// ── 模块职责 ─────────────────────────────────────────────
// 局域网控制（同网段设备经浏览器控制本机）模块树的根：子模块清单 + 生命周期装配。
// 契约层（选项 / 状态 / 错误码 / 限额）见 `model` 文件头，此处不抄第二份。
// ✓ 本文件只做装配，不做策略：绑端口 / 枚举网卡 / 关停网络动作全在 `runtime` 的消费任务里。
// 位置：接线点全部只经由本文件——`setup` 里 `install`，以及三处退出腿（`main.rs` 的
//   `RunEvent::ExitRequested` 与看门狗自愈重启腿、`process.rs` 哨兵窗口的 ENDSESSION 腿）
//   里的 `request_shutdown`；✗ 不得在调用方直接摸 `runtime` 的类型。
pub(crate) mod assets;
pub(crate) mod auth;
pub(crate) mod code_store;
pub(crate) mod dispatch;
pub(crate) mod events;
pub(crate) mod model;
pub(crate) mod network;
pub(crate) mod runtime;
pub(crate) mod server;

use std::sync::Arc;

use tauri::{AppHandle, Manager};

use crate::config;
use crate::lan_control::events::{install_listeners, EventBusSlot};
use crate::lan_control::model::LanControlOptions;
use crate::lan_control::runtime::{AppSink, Supervisor};
use crate::process::append_log;

/// actor 的模块内只读单例：退出腿的调用点摸不到 `AppHandle`，故在装配时留一份持有者。
/// ✓ 唯一写入口 = `install` 里 `app.manage` 的同一批，
/// ✗ 不得出现第二个写入点（两处各写一份
///   必然改一半，且第二条腿会读到与界面不同的那枚 actor）。
/// 依据：`process.rs` 的哨兵窗口 WNDPROC 只有 `hwnd` 参数，拿不到 `AppHandle`；仓内同族退出
///   入口一律无参（`audio_notify::request_shutdown`、`a2dp_sink::request_shutdown`，后者靠
///   `a2dp_sink.rs:224` 的 `static A2DP_HANDLE: OnceLock<AppHandle>`）。
static SUPERVISOR: std::sync::OnceLock<Arc<Supervisor>> = std::sync::OnceLock::new();

/// 判据：装配 = 建槽位 → 装本机监听 → 建 actor → 按持久化意图投递恢复，四步同批完成。
/// ✓ 关闭态也照样建 actor 与槽位：恢复只有「投递一次 apply」这一条路，
/// ✗ 不得为「配置里没开启」
///   另起一条不建 actor 的分支——装配只跑一次，走了那条分支的用户此后在设置页里开不动服务。
/// ✗ 不得在本函数里同步绑定端口或枚举网卡：`setup` 跑在主线程，而 `GetAdaptersAddresses`
///   没有超时参数（AGENTS 纪律 6），界面会被按在启动路径上。
/// 位置：`Arc<Supervisor>` 进 `app.manage` 与写 `SUPERVISOR` 的唯一入口（读侧口径见
///   `request_shutdown`）。
pub fn install(app: &AppHandle) {
    let slot = Arc::new(EventBusSlot::new());
    // ✓ 监听先于 actor：监听与服务代际无关（换代靠槽位替换），装早不会漏事件，装晚才会
    install_listeners(app, Arc::clone(&slot));
    // ✓ 意图位在 `with_config` 的读锁返回之后才交给 actor：CONFIG ↔ LAN 两向都是禁边（见 `state.rs`）
    let desired = config::with_config(LanControlOptions::from_config);
    let sup = Supervisor::new(AppSink::Live(app.clone()), slot, desired.clone());
    app.manage(Arc::clone(&sup));
    // ✓ 与 `app.manage` 同批写入（判据见 `SUPERVISOR`）。忽略 `set` 的失败属「无状态后果」：
    //   装配全程只跑一次（`setup` 腿），落空即重复装配，此时保留首枚 actor 也比覆盖更正确——
    //   覆盖会让首枚 actor 的队列再没人关停，端口挂在无人持有的那一代上。
    let _ = SUPERVISOR.set(Arc::clone(&sup));
    if !desired.enabled {
        append_log("[lan] 装配完成（配置未开启，等待界面命令）");
        return;
    }
    // 开机恢复：投递不等待（判据见 `Supervisor::post_restore`）
    sup.post_restore(desired);
}

/// 判据：退出腿只把关停动作排进队列，✗ 不得在退出路径 await 网络任务。
/// 依据：三处调用点里两处跑在主线程的泵里（`RunEvent::ExitRequested` 与哨兵窗口的 WNDPROC），
///   第三处在看门狗自愈腿（`main.rs` 的 `watchdog_self_restart`）里紧接 flush 与 `process::exit`
///   ⇒ 等绑定收尾就是把退出压成一次同步阻塞（AGENTS 纪律 15）。
/// ✓ 接线必须存在，不是仪式：`set_exiting()` 之后主线程回到消息泵、tokio 运行时仍活着，
///   actor 会在 flush 窗口（`flush_log` 上界 2000ms，`process.rs:265`）内 poll 到这次投递；
///   而 `AppSink::commit_intent` 不受 `is_exiting` 拦（只拦 `emit`，`runtime.rs:83`）
///   ⇒ 不接线的这段窗口里远端写仍可改配置并排进落盘队列，而 `flush_persist` 已经跑过
///   ⇒ 「命令回 200 但改动永远不落盘」，正是 AGENTS 纪律 4 的反面。
/// ⚠ 接线把这段竞态**收窄**而非闭合：`post_shutdown` 用 `try_send`（`runtime.rs:448`
///   起，`ACTOR_QUEUE = 8`，`model.rs:199`）⇒ 队列满时投递被丢弃、只落一行日志；
///   且队列里排在 `Shutdown` 之前的 `Apply` 仍会执行，其 `commit_intent` 若落在
///   `flush_persist()` 之后 ⇒ 只进无人排空的落盘队列，残窗依旧，彻底闭合需真机判定。
/// ✓ 拿不到单例就直接返回：装配未跑（安装失败）与退出竞态里的重复投递都是无后果路径，
///   没有第二种结局可报（`✗ 忽略 Result 要写明为什么安全` 的「无状态后果」一档）。
/// 位置：三处退出腿里 `process::set_exiting()` 之后的唯一 LAN 动作。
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
    ///   （无测试缝，判据见 `runtime::AppSink::recording`），故单例恒空，装配后的行为由
    ///   `runtime` 侧的关停用例覆盖。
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
