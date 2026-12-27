; PeriTray NSIS 卸载钩子（由 tauri.conf.json bundle.windows.nsis.installerHooks 注入主脚本）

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
!macroend
