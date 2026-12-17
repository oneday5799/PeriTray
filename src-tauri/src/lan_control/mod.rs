// ── 模块职责 ─────────────────────────────────────────────
// 局域网控制（同网段设备经浏览器控制本机）模块树的根：子模块清单 + 生命周期装配。
// 契约层（选项 / 状态 / 错误码 / 限额）见 `model` 文件头，此处不抄第二份。
// ✓ 本文件只做装配，不做策略：绑端口 / 枚举网卡 / 关停网络动作全在 `runtime` 的消费任务里。
// 位置：`main.rs` 的两处接线点（`setup` 里 `install`、`RunEvent::ExitRequested` 里
//   `request_shutdown`）都只经由本文件，✗ 不得在 `main.rs` 直接摸 `runtime` 的类型。
pub(crate) mod assets;
pub(crate) mod auth;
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

/// 判据：装配 = 建槽位 → 装本机监听 → 建 actor → 按持久化意图投递恢复，四步同批完成。
/// ✓ 关闭态也照样建 actor 与槽位：恢复只有「投递一次 apply」这一条路，✗ 不得为「配置里没开启」
///   另起一条不建 actor 的分支——装配只跑一次，走了那条分支的用户此后在设置页里开不动服务。
/// ✗ 不得在本函数里同步绑定端口或枚举网卡：`setup` 跑在主线程，而 `GetAdaptersAddresses`
///   没有超时参数（AGENTS 纪律 6），界面会被按在启动路径上。
/// 位置：`Arc<Supervisor>` 进 `app.manage` 的唯一入口（读侧的取用口径见 `request_shutdown`）。
pub fn install(app: &AppHandle) {
    let slot = Arc::new(EventBusSlot::new());
    // ✓ 监听先于 actor：监听与服务代际无关（换代靠槽位替换），装早不会漏事件，装晚才会
    install_listeners(app, Arc::clone(&slot));
    // ✓ 意图位在 `with_config` 的读锁返回之后才交给 actor：CONFIG ↔ LAN 两向都是禁边（见 `state.rs`）
    let desired = config::with_config(LanControlOptions::from_config);
    let sup = Supervisor::new(AppSink::Live(app.clone()), slot, desired.clone());
    app.manage(Arc::clone(&sup));
    if !desired.enabled {
        append_log("[lan] 装配完成（配置未开启，等待界面命令）");
        return;
    }
    // 开机恢复：投递不等待（判据见 `Supervisor::post_restore`）
    sup.post_restore(desired);
}

/// 判据：退出腿只把关停动作排进队列，✗ 不得在退出路径 await 网络任务——`RunEvent::ExitRequested`
///   跑在主线程的泵里，等绑定收尾就是把退出压成一次同步阻塞（AGENTS 纪律 15）。
/// ✓ 拿不到状态就直接返回：装配未跑（安装失败）与退出竞态里的重复投递都是无后果路径，
///   没有第二种结局可报（`✗ 忽略 Result 要写明为什么安全` 的「无状态后果」一档）。
/// 位置：`RunEvent::ExitRequested` 里 `process::set_exiting()` 之后的唯一 LAN 动作。
pub fn request_shutdown(app: &AppHandle) {
    let Some(sup) = app.try_state::<Arc<Supervisor>>() else {
        return;
    };
    sup.post_shutdown();
}
