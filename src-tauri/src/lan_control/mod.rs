// ── 模块职责 ─────────────────────────────────────────────
// 局域网控制（同网段设备经浏览器控制本机）模块树的根。
// 契约层（选项 / 状态 / 错误码 / 限额）见 `model` 文件头，此处不抄第二份。
// ✗ 本文件不含逻辑，只列子模块。
pub(crate) mod assets;
pub(crate) mod auth;
pub(crate) mod dispatch;
pub(crate) mod events;
pub(crate) mod model;
pub(crate) mod network;
pub(crate) mod server;
