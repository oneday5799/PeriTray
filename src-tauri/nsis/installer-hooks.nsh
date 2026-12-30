; PeriTray NSIS 安装器钩子（由 tauri.conf.json bundle.windows.nsis.installerHooks 注入主脚本）
; 也是安装器界面代码的入口：本文件 !include installer-ui.nsh。
; 加载序：installer.nsi 在全部 !define / Var / 插件目录登记之后才接入本文件。
; 提供：NSIS_HOOK_PREINSTALL / POSTINSTALL / POSTUNINSTALL 三个钩子宏（模板按需展开）
; 依赖：installer-ui.nsh（界面、旧版检测与移除、进度节点宏）

; ✓ 必须用 ${__FILEDIR__} 拼绝对路径
;   依据：makensis 的 !include 相对路径只按主脚本目录与当前目录解析，被 include 的文件所在目录不在
;   搜索范围内；模板渲染产物在 target 目录，相对路径找不到本文件旁边的 installer-ui.nsh。
!include "${__FILEDIR__}\installer-ui.nsh"

; ── 安装前：升级安装先移除旧版 ────────────────────────────────────────────
; 口径（同版本重装不卸载 / 旧版卸载失败不中止）唯一实现在 PT_RemovePrevious
!macro NSIS_HOOK_PREINSTALL
  Call PT_RemovePrevious
!macroend

; ── 安装后：收尾进度 ──────────────────────────────────────────────────────
!macro NSIS_HOOK_POSTINSTALL
  ${PT_SetStage} PT_StgFinish
  ${PT_SetProgress} 100
!macroend

; ── 卸载勾选「删除应用程序数据」的清理面 ──────────────────────────────
; ✓ 勾选时安装目录下的运行时产物 deps/ logs/ data/ 必须一并删除。
; ✗ 更新流（UpdateMode=1）不得删——升级触发的静默卸载必须保数据。
;   依据：内置勾选清理只删 $APPDATA / $LOCALAPPDATA 下的 bundle id 目录，
;   而本应用运行时产物全部挂在 writable_root() = exe 目录（process.rs::writable_root，
;   同源由单测 writable_root_is_the_parent_of_persisted_dirs 钉住）⇒ 不接本钩子勾选即空转；
;   deps/ 整目录删除同时覆盖 .mpv-download.part / .mpv-extract 等下载残留。
;   位置：守卫条件逐字沿用内置勾选清理段（$DeleteAppDataCheckboxState / $UpdateMode），
;   目录清单与 writable_root 子目录口径单点对齐，新增持久化目录须同批入本段。
!macro NSIS_HOOK_POSTUNINSTALL
  ${If} $DeleteAppDataCheckboxState = 1
  ${AndIf} $UpdateMode <> 1
    RMDir /r "$INSTDIR\deps"
    RMDir /r "$INSTDIR\logs"
    RMDir /r "$INSTDIR\data"
    ; 内置的非递归 RMDir "$INSTDIR" 在钩子位之前执行、先于本段删除 ⇒
    ; 清完三目录后需再补一次，目录已空才删得掉，否则留空壳
    RMDir "$INSTDIR"
  ${EndIf}
  ; 收尾进度在钩子里给出：模板的卸载段在钩子之后只剩自动关闭的收尾
  ${PT_SetStage} PT_StgFinish
  ${UN_SetProgress} 100
!macroend
