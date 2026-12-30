; PeriTray 安装器 / 卸载器单页界面：欢迎 → 原地安装 → 完成，自绘，无分页向导
; 加载序：installer.nsi 在全部 !define / Var / 插件目录登记之后 !include installer-hooks.nsh，
;         后者再 !include 本文件；
;         页面声明处 !insertmacro PT_DECLARE_PAGES 与 PT_DECLARE_UNPAGES；
;         全部 MUI_LANGUAGE 之后 !insertmacro PT_DECLARE_LANG；
;         卸载器取语言 !insertmacro PT_UNGETLANGUAGE。
; 依赖：MUI2.nsh / nsDialogs.nsh / LogicLib.nsh / WinMessages.nsh，
;       主脚本的 PRODUCTNAME / VERSION / INSTDIR / PassiveMode / WixMode / NoShortcutMode，
;       模板语言包的 deleteAppData，以及 PT_FN_* 指向的两个模板函数。
; 点「安装」后页面元素原位不动，按钮本身变为进度胶囊；进度由安装段的各节点显式给出（PT_SetProgress）。
; 安装器与卸载器共用同一套界面：NSIS 要求卸载器侧的函数带 un. 前缀，
; PT_DEFINE_UI 按前缀把共用函数与节段宏各生成一份。

!include "nsDialogs.nsh"
!include "LogicLib.nsh"
!include "WinMessages.nsh"

; 安装页控件句柄变量由 MUI_INSTFILESPAGE_INTERFACE 声明，默认要到 MUI_PAGE_INSTFILES
; 展开时才有，而下方 PT_InstShow 的定义更早。
; ✓ 必须在此提前声明：不提前声明则句柄运行时为空串。
!insertmacro MUI_INSTFILESPAGE_INTERFACE

!ifndef SS_PATHELLIPSIS
  !define SS_PATHELLIPSIS 0x0C00
!endif

; ── 可配置项：主脚本可在 include 本文件前 !define 覆盖 ─────────────────────────────────────
!ifndef PT_DisplayName
  !define PT_DisplayName "${PRODUCTNAME}"
!endif
!ifndef PT_WIN_W
  !define PT_WIN_W 660
!endif
!ifndef PT_WIN_H
  !define PT_WIN_H 584
!endif
!ifndef PT_URL_LICENSE
  !define PT_URL_LICENSE "https://github.com/oneday5799/PeriTray/blob/main/LICENSE"
!endif
!ifndef PT_URL_PRIVACY
  !define PT_URL_PRIVACY "https://github.com/oneday5799/PeriTray"
!endif
; 完成页的两个动作由模板函数实现，这里只留函数名
!ifndef PT_FN_CREATE_DESKTOP_SHORTCUT
  !define PT_FN_CREATE_DESKTOP_SHORTCUT "CreateOrUpdateDesktopShortcut"
!endif
!ifndef PT_FN_RUN_APP
  !define PT_FN_RUN_APP "RunMainBinary"
!endif

; 版式（逻辑像素）：图标 / 标题 / 小字 / 提示行 / 按钮 / 版本号 / 第 5 行 / 第 6 行的纵坐标与尺寸
; ✓ 各页各状态只许引用这组常量，✗ 页面代码不得另写坐标。
;   依据：跨状态同行同位是 tools/local/nsis_audit.py check_layout 的硬断言（逐态比对矩形），
;   另写坐标即断言两态不等直接转红。
!define PT_ICON 104
!define PT_Y_ICON 84
!define PT_Y_TITLE 220
!define PT_H_TITLE 48
!define PT_Y_SUB 274
!define PT_H_SUB 26
; 提示行：小字与主按钮之间，各状态默认空白，只承载「无法结束运行中的程序」这类原地提示
!define PT_Y_NOTE 314
!define PT_H_NOTE 24
; 版本号常驻标签：提示行与主按钮之间的空白区居中，各状态页随页头一起重建 ⇒ 全程显示
!define PT_Y_VERSION 350
!define PT_H_VERSION 24
!define PT_W_BTN 318
!define PT_H_BTN 57
!define PT_Y_BTN 384
!define PT_Y_ROW5 468
!define PT_H_ROW5 24
!define PT_Y_ROW6 514
!define PT_H_ROW6 24
; 编辑框回读容量单一口径：PT_EDITCAP = WM_GETTEXT 的字符数上限，PT_EDITBYTES = 缓冲字节数
; ✓ 全部长度参数与分配都由这两个常量派生，✗ 不得再写字面量：分配与 count 不同源即越界毁堆
!define PT_EDITCAP 512
!define PT_EDITBYTES 1024
; 失败态露出内核详情列表的洞：从第 6 行起开到底
!define PT_Y_HOLE 496
; 失败态露出的内核详情日志矩形（逻辑像素）：左 / 上边距、上沿、下边距
!define PT_X_LOG 40
!define PT_Y_LOG 522
!define PT_H_LOGPAD 16

; ✓ SetCtlColors 的色值按 0xRRGGBB 书写：编译期 makensis 把它换成 COLORREF，内核原样交给 SetTextColor
;   （实测 0xC06700 画成橙色而不是蓝 #0067C0）；✗ 不得把 PBM_SETBARCOLOR 那套 0x00BBGGRR 抄到这里
!define PT_ColorTitle "0x141414"
!define PT_ColorError "0xC42B1C"
!define PT_ColorText "0x2B2B2B"
!define PT_ColorMuted "0x767676"
!define PT_ColorFaint "0x8C8C8C"
!define PT_ColorLink "0x0067C0"
!define PT_ColorDisabled "0xBFBFBF"
; 进度胶囊：蓝字 #0067C0 在浅蓝轨道 #DCEBF8 上对比度 4.7:1；填充底 = 主按钮的品牌蓝 #0078D7
!define PT_ColorTrack "0xDCEBF8"
!define PT_ColorFill "0x0078D7"
!define PT_ColorTrackFailed "0xF9DFDD"
!define PT_ColorPillText "0x0067C0"
; 主按钮悬停 / 禁用底色：✓ 与上一组同按 0xRRGGBB 书写——PT_MakePill 的入参契约就是 0xRRGGBB，
;   内部换序成 COLORREF；✗ 按 0x00BBGGRR 抄进来会画成反色（实测悬停蓝画成橙色）
!define PT_ColorBtnHover "0x106EBE"
!define PT_ColorBtnDisabled "0xC5C7CC"
; 最小化键悬停底色：比页底 COLOR_BTNFACE(#F0F0F0) 深 11，关态/离开态用页底色恢复
!define PT_ColorCapHover "0xE5E5E5"
; 顶部可拖动标题条逻辑高度：最小化 / 关闭键位于 y=8..44 逻辑像素内
!define PT_CAPTION_H 52
; 不透明底的控件取页面对话框的背景色。系统色只认数字索引（SYSCLR:15 = COLOR_BTNFACE）：
; 写颜色名不报错但落到索引 0（滚动条色，实测 #C8C8C8）
!define PT_ColorBg "SYSCLR:15"

Var PT_Dpi
Var PT_ClientW
Var PT_ClientH
Var PT_Dialog
; PT_CreateIcon 的跨 System::Call 存值：图标边长（物理像素）与自身模块句柄，✗ 不得留在 $0-$9/$R0-$R9
Var PT_IcoPx
Var PT_IcoMod
Var PT_FontTitle
Var PT_FontSub
Var PT_FontBody
Var PT_FontBtn
Var PT_FontSmall
Var PT_FontCap
Var PT_FontLink
Var PT_FontLinkSmall
Var PT_IsUpgrade
Var PT_VerCmp
Var PT_OldVersion
Var PT_WixKey
Var PT_TitleText
Var PT_SubText
Var PT_hNote
Var PT_ProgVerb
Var PT_FailTitle
Var PT_FailText
Var PT_hHint
Var PT_AgreeChk
Var PT_AgreeState
Var PT_hBtnBmp
Var PT_hBtnText
Var PT_BtnCur
Var PT_BtnHover
Var PT_hMin
Var PT_CapHover
; PT_ChromeTick 的游标输入：生产由 GetCursorPos / GetAsyncKeyState 写入，干跑探针改写为合成值
Var PT_CurX
Var PT_CurY
Var PT_CurL
Var PT_Dragging
Var PT_DragLDown
Var PT_DragOffX
Var PT_DragOffY
Var PT_chHwnd
Var PT_chHit
Var PT_chL
Var PT_chT
Var PT_chR
Var PT_chB
Var PT_chTarget
Var PT_chDown
Var PT_chTmp
Var PT_chNx
Var PT_chNy
Var PT_chBandH
Var PT_chPt
Var PT_chCapX
Var PT_chCapY
Var PT_locPathW
Var PT_locLinkW
Var PT_locCap
Var PT_locX
Var PT_locY
Var PT_locH
Var PT_locLinkX
; 纯 GDI 现画的胶囊位图（进程内一次建、多页复用；✗ 不再随页加载/删除，退出由系统回收）
Var PT_ImgPrimary
Var PT_ImgHover
Var PT_ImgDisabled
Var PT_ImgTrack
Var PT_ImgFailed
; PT_MakePill 的暂存槽：✓ 必须用命名 Var——System::Call 会破坏 $0-$9 / $R0-$R9，
;   跨多条 System::Call 存活的 DC / 位图 / 画刷 / 尺寸句柄放寄存器里会被冲成垃圾。
Var PT_mkW
Var PT_mkH
Var PT_mkC
Var PT_mkW2
Var PT_mkH2
Var PT_mkScr
Var PT_mkMem
Var PT_mkBmp
Var PT_mkOld
Var PT_mkBg
Var PT_mkOldBg
Var PT_mkPBr
Var PT_mkRgn
Var PT_mkFdc
Var PT_mkFbmp
Var PT_mkFold
; PT_TextWidth 的暂存槽：✓ 同 PT_mk* 的理由（System::Call 破坏 $0-$9 / $R0-$R9）
Var PT_twFont
Var PT_twText
Var PT_twDc
Var PT_twOld
Var PT_twLen
Var PT_twSize
Var PT_twW
; PT_GuiInit 的暂存槽：✓ .r 捕获只认寄存器，取值经 .r0 + StrCpy 立即转存本组 Var
Var PT_gW
Var PT_gH
Var PT_gMon
Var PT_gDpi
Var PT_gWinW
Var PT_gWinH
Var PT_gX
Var PT_gY
Var PT_hLoc
Var PT_hChange
Var PT_hLocEdit
Var PT_hBrowse
Var PT_hLocCancel
Var PT_BrowseBusy
Var PT_LayHadFocus
Var PT_LayY
Var PT_LayH
Var PT_LayWE
Var PT_LayWB
Var PT_LayWC
Var PT_LayPad
Var PT_LayGap
Var PT_LayX0
Var PT_LayX1
Var PT_LayX2
Var PT_IFD
Var PT_SI
Var PT_BrowsePath
Var PT_CoOwned
; 主按钮放行标志：PT_OnInstall 全部闸门通过才置 1，欢迎页 LEAVE 据此拦下 Enter 等旁路 IDOK
Var PT_Ready
; WM_GETTEXT 缓冲（LocalAlloc，函数内即还）
Var PT_EdBuf
; 悬停轮询命名 Var：✓ 跨 System::Call 存活的指针与数值一律走这组（AGENTS「System::Call 破坏 $0-$9」）
Var PT_HvPt0
Var PT_HvPt3
Var PT_HvX
Var PT_HvY
Var PT_HvW
Var PT_HvH
Var PT_hLic
Var PT_hPriv
Var PT_LinkHover
Var PT_CurId
Var PT_CurH
Var PT_DeskChk
Var PT_LaunchChk
Var PT_DataChk
Var PT_DataState
; 模板的卸载段按这两个变量决定是否清理应用数据，✗ 不得删；
; 声明必须在 include 本文件的位置：卸载页函数在上面就引用了它，而页面声明宏在主脚本更靠后才展开
Var DeleteAppDataCheckbox
Var DeleteAppDataCheckboxState
Var PT_Installing
Var PT_RootProc
Var PT_hClose
Var PT_ProgTarget
Var PT_hFill
Var PT_hTrack
Var PT_hPillText
Var PT_hFillText
Var PT_PillW
Var PT_PillH
Var PT_PillX
Var PT_PillY
Var PT_PillRect

; ── 通用宏 ───────────────────────────────────────────────────────────────────
; 逻辑像素 -> 物理像素。
; ✓ 所有坐标必须经本宏换算：
;   依据：窗口 ManifestDPIAware，125% 下 660 逻辑宽实测 825 物理宽。
; ✗ 不得直接写像素常量。
!macro _PT_Px RAW OUT
  IntOp ${OUT} ${RAW} * $PT_Dpi
  IntOp ${OUT} ${OUT} / 96
!macroend
!define PT_Px "!insertmacro _PT_Px "

; 宽为 W 的控件水平居中时的 x
!macro _PT_CenterX W OUT
  IntOp ${OUT} $PT_ClientW - ${W}
  IntOp ${OUT} ${OUT} / 2
!macroend

; 整行居中的一行文字，句柄落在 $R8。
; 用法：!insertmacro _PT_CenteredText "<文字>" <y 逻辑像素> <高 逻辑像素> <字体句柄> <文字颜色> <底色>
; ✓ 颜色与底色必须是编译期字面量（底色 transparent 或 0xRRGGBB / SYSCLR:n）
; ✗ 不得经 $ 变量传入
;   SetCtlColors 是内置指令，颜色与「透明」判定在编译期烤进 ctlcolors 块，运行期只把块指针挂到控件上；
;   传变量时判不出 transparent、色值解析成 0，实测底色变黑、红字变深色。
!macro _PT_CenteredText TEXT Y H FONT COLOR BG
  ${PT_Px} ${Y} $R2
  ${PT_Px} ${H} $R3
  ${NSD_CreateLabel} 0 $R2 100% $R3 "${TEXT}"
  Pop $R8
  ${NSD_AddStyle} $R8 ${SS_CENTER}|${SS_CENTERIMAGE}
  SetCtlColors $R8 ${COLOR} ${BG}
  SendMessage $R8 ${WM_SETFONT} ${FONT} 1
!macroend
!define PT_CenterX "!insertmacro _PT_CenterX "

; 带文字的控件取宽（像素）：MIN 与 PAD 为逻辑像素，取「MIN」与「文本实测宽 + PAD」的较大者 ⇒ OUT。
; P 为函数前缀（"" = 安装器，"un." = 卸载器）。各前缀的调用名由 PT_DEFINE_UI 生成（PT_FitWidth / UN_FitWidth）。
; ✓ 定宽的文字控件必须经本宏取宽：定值按中文估定，英文更长，窄了会折行（复选框的 PAD 含勾选框）
!macro _PT_FitWidth P FONT TEXT MIN PAD OUT
  Push $9
  Push $8
  StrCpy $9 ${FONT}
  StrCpy $8 "${TEXT}"
  Call ${P}PT_TextWidth
  ${PT_Px} ${MIN} $8
  ${PT_Px} ${PAD} $9
  IntOp $9 $9 + $R0
  ${If} $9 > $8
    StrCpy $8 $9
  ${EndIf}
  StrCpy ${OUT} $8
  Pop $8
  Pop $9
!macroend

; 页头阶段提示行文字：NAME 为 LangString 名。安装 / 卸载**同名共用**（卸载段用法见
; installer-hooks.nsh 的 POSTUNINSTALL）；目标页可能不存在（被动 / 静默 / 尚未进入），句柄为空即跳过。
; ✓ 只在安装 / 卸载线程的节点上使用（用法与 PT_SetProgress 相同）。
; ✗ 不得由定时器驱动。
!macro _PT_SetStage NAME
  ${If} $PT_hHint <> ""
    SendMessage $PT_hHint ${WM_SETTEXT} 0 "STR:$(${NAME})"
    System::Call 'user32::UpdateWindow(p $PT_hHint)'
  ${EndIf}
!macroend
!define PT_SetStage "!insertmacro _PT_SetStage "

; 安装段里的进度节点：PCT 为 0-100 的整数。不处于可显示状态（被动 / 静默 / 胶囊未建）时为空操作。
; 各前缀的调用名由 PT_DEFINE_UI 生成（PT_SetProgress / UN_SetProgress）。
!macro _PT_SetProgress P PCT
  StrCpy $PT_ProgTarget ${PCT}
  Call ${P}PT_UpdateProgress
!macroend

; 文字链接：与同行普通文字同款 Static（同字体、同纵向居中），蓝字下划线。
; 输入 $9 = 文字，$R7 / $R2 / $R4 / $R3 = x / y / 宽 / 高；参数 HANDLER = 点击回调，FONT = 字体 ⇒ 输出 $R8 = 句柄
; ✓ 链接必须用 Static：
;   依据：NSD_CreateLink 建的是 SysLink，自带上下留白，同一行里它的字比 Static 高出一截（协议行 / 安装位置行实测）。
; ✗ 不得改回 NSD_CreateLink。
!macro _PT_Link HANDLER FONT
  ; ✓ 先建空标签、定色定字体后再塞文字：直接带文字创建会先按默认字体黑色画一遍，
  ;   运行期新建的链接（如编辑行浏览/取消）没有页面首绘覆盖，黑字底会留成偏移鬼影
  ${NSD_CreateLabel} $R7 $R2 $R4 $R3 ""
  Pop $R8
  ${NSD_AddStyle} $R8 ${SS_CENTER}|${SS_CENTERIMAGE}
  SetCtlColors $R8 ${PT_ColorLink} transparent
  SendMessage $R8 ${WM_SETFONT} ${FONT} 1
  SendMessage $R8 ${WM_SETTEXT} 0 "STR:$9"
  ${NSD_OnClick} $R8 ${HANDLER}
!macroend

; 主按钮：圆角位图打底 + 透明文字层，各页同一位置同一尺寸。
; 输入 $9 = 文字；参数 P = 函数前缀（"" / "un."），HANDLER = 点击回调
!macro _PT_MainButton P HANDLER
  ${PT_Px} ${PT_W_BTN} $R1
  ${PT_Px} ${PT_H_BTN} $R3
  ${PT_Px} ${PT_Y_BTN} $R2
  ${PT_CenterX} $R1 $R0
  nsDialogs::CreateControl ${__NSD_Bitmap_CLASS} ${__NSD_Bitmap_STYLE}|${SS_CENTERIMAGE} ${__NSD_Bitmap_EXSTYLE} $R0 $R2 $R1 $R3 ""
  Pop $PT_hBtnBmp
  ${NSD_OnClick} $PT_hBtnBmp ${HANDLER}
  ${NSD_CreateLabel} $R0 $R2 $R1 $R3 $9
  Pop $PT_hBtnText
  ; SWP_NOSIZE|SWP_NOMOVE|SWP_NOACTIVATE = 0x1|0x2|0x10（SWP_NOZORDER 是 0x4，此处刻意不设：文字层要提到 z 序顶）
  System::Call 'user32::SetWindowPos(p $PT_hBtnText, p 0, i 0, i 0, i 0, i 0, i 0x13)'
  ; 真实点击命中的是文字层（WS_EX_TRANSPARENT 只管绘制顺序，不让鼠标穿透）⇒ 两层都绑
  ${NSD_OnClick} $PT_hBtnText ${HANDLER}
  ${NSD_AddStyle} $PT_hBtnText ${SS_CENTER}|${SS_CENTERIMAGE}
  SetCtlColors $PT_hBtnText 0xFFFFFF transparent
  SendMessage $PT_hBtnText ${WM_SETFONT} $PT_FontBtn 1
  StrCpy $PT_BtnCur ""
  StrCpy $PT_BtnHover 0
  StrCpy $PT_LinkHover 0
  Call ${P}PT_BtnRefresh
  ; 悬停态靠轮询：位图控件是 Static，系统不给悬停消息。
  ; nsDialogs::Show 在用户翻页后才返回；定时器与位图在 PT_PageLeave 清理
  ${NSD_CreateTimer} ${P}PT_BtnHoverTimer 60
!macroend

; 调试日志：仅 PT_DEBUG 构建有效。P 为函数前缀。用法：StrCpy $9 "文本" 后 !insertmacro _PT_DBG ""
!macro _PT_DBG P
  Call ${P}PT_DebugLog
!macroend

; ── 页面声明 ───────────────────────────────────────────────────────────────────
!macro PT_DECLARE_PAGES
  Page custom PT_WelcomeCreate PT_WelcomeLeave
  ; ✗ 安装页不得挂「被动即跳过」的 PRE：被动模式靠这一页执行安装段。
  !define MUI_PAGE_CUSTOMFUNCTION_SHOW PT_InstShow
  !define MUI_PAGE_CUSTOMFUNCTION_LEAVE PT_InstLeave
  !insertmacro MUI_PAGE_INSTFILES

  ; 开始菜单页：未配置目录时原模板就跳过它，✗ 不得删——安装段写、卸载段清开始菜单
  ; 快捷方式的两个宏都依赖它展开出的内部状态
  Var AppStartMenuFolder
  !define MUI_PAGE_CUSTOMFUNCTION_PRE Skip
  !insertmacro MUI_PAGE_STARTMENU Application $AppStartMenuFolder

  Page custom PT_DoneCreate PT_PageLeave

  ; .onUserAbort / .onGUIInit / un.onUserAbort / un.onGUIInit 由首个 MUI_LANGUAGE 展开生成并读取这些 define，
  ; ✗ 必须在语言声明之前就位
  !define MUI_PAGE_FUNCTION_ABORTWARNING PT_OnUserAbort
  !define MUI_CUSTOMFUNCTION_GUIINIT PT_GuiInit
  !define MUI_CUSTOMFUNCTION_UNGUIINIT un.PT_GuiInit
  !define MUI_UNPAGE_FUNCTION_ABORTWARNING un.PT_OnUserAbort
!macroend

!macro PT_DECLARE_UNPAGES
  UninstPage custom un.PT_WelcomeCreate un.PT_WelcomeLeave
  !define MUI_PAGE_CUSTOMFUNCTION_SHOW un.PT_InstShow
  !define MUI_PAGE_CUSTOMFUNCTION_LEAVE un.PT_InstLeave
  !insertmacro MUI_UNPAGE_INSTFILES
  UninstPage custom un.PT_DoneCreate un.PT_PageLeave
!macroend

; ── 文案 ─────────────────────────────────────────────────────────────────────
; ✓ 界面文案只许来自本宏的 LangString。
; ✗ 不得在页面函数里写死。
!macro PT_DECLARE_LANG
  LangString PT_FontUI        ${LANG_ENGLISH}     "Segoe UI"
  LangString PT_FontUI        ${LANG_SIMPCHINESE} "Microsoft YaHei UI"

  LangString PT_Tagline       ${LANG_ENGLISH}     "Peripheral status at a glance"
  LangString PT_Tagline       ${LANG_SIMPCHINESE} "外设状态，一目了然"
  LangString PT_Install       ${LANG_ENGLISH}     "Install"
  LangString PT_Install       ${LANG_SIMPCHINESE} "安装"
  LangString PT_Update        ${LANG_ENGLISH}     "Update"
  LangString PT_Update        ${LANG_SIMPCHINESE} "升级"
  LangString PT_Downgrade     ${LANG_ENGLISH}     "Downgrade"
  LangString PT_Downgrade     ${LANG_SIMPCHINESE} "降级"
  LangString PT_Agree         ${LANG_ENGLISH}     "I agree to the"
  LangString PT_Agree         ${LANG_SIMPCHINESE} "同意"
  LangString PT_License       ${LANG_ENGLISH}     "License"
  LangString PT_License       ${LANG_SIMPCHINESE} "许可协议"
  LangString PT_And           ${LANG_ENGLISH}     "and"
  LangString PT_And           ${LANG_SIMPCHINESE} "与"
  LangString PT_Privacy       ${LANG_ENGLISH}     "Privacy Policy"
  LangString PT_Privacy       ${LANG_SIMPCHINESE} "隐私政策"
  LangString PT_NeedAgree     ${LANG_ENGLISH}     "Please accept the agreement to continue."
  LangString PT_NeedAgree     ${LANG_SIMPCHINESE} "请先同意协议后再安装。"
  LangString PT_InstallTo     ${LANG_ENGLISH}     "Install location:"
  LangString PT_InstallTo     ${LANG_SIMPCHINESE} "安装位置："
  LangString PT_Change        ${LANG_ENGLISH}     "Change"
  LangString PT_Change        ${LANG_SIMPCHINESE} "更改"
  LangString PT_Browse        ${LANG_ENGLISH}     "Browse"
  LangString PT_Browse        ${LANG_SIMPCHINESE} "浏览"
  LangString PT_LocCancel     ${LANG_ENGLISH}     "Cancel"
  LangString PT_LocCancel     ${LANG_SIMPCHINESE} "取消"
  LangString PT_LocBad        ${LANG_ENGLISH}     "Invalid path. Use the drive:\folder form."
  LangString PT_LocBad        ${LANG_SIMPCHINESE} "路径无效，须为「盘:\文件夹」形式的绝对路径。"
  LangString PT_UnknownVer    ${LANG_ENGLISH}     "unknown"
  LangString PT_UnknownVer    ${LANG_SIMPCHINESE} "未知"
  LangString PT_NewerInstalled ${LANG_ENGLISH}    "A newer version is already installed."
  LangString PT_NewerInstalled ${LANG_SIMPCHINESE} "已安装更新的版本。"
  LangString PT_KillFailed    ${LANG_ENGLISH}     "Could not close ${PT_DisplayName}. Close it manually and try again."
  LangString PT_KillFailed    ${LANG_SIMPCHINESE} "无法关闭 ${PT_DisplayName}，请手动关闭后重试。"
  LangString PT_WriteFailed   ${LANG_ENGLISH}     "Could not write files. Check disk space and permissions, then try again."
  LangString PT_WriteFailed   ${LANG_SIMPCHINESE} "文件写入失败，请检查磁盘空间与权限后重试。"

  LangString PT_StgInstall    ${LANG_ENGLISH}     "Installing"
  LangString PT_StgInstall    ${LANG_SIMPCHINESE} "正在安装"
  LangString PT_StgUpdate     ${LANG_ENGLISH}     "Updating"
  LangString PT_StgUpdate     ${LANG_SIMPCHINESE} "正在升级"
  LangString PT_StgDowngrade  ${LANG_ENGLISH}     "Downgrading"
  LangString PT_StgDowngrade  ${LANG_SIMPCHINESE} "正在降级"
  LangString PT_StgUninstall  ${LANG_ENGLISH}     "Uninstalling"
  LangString PT_StgUninstall  ${LANG_SIMPCHINESE} "正在卸载"
  LangString PT_StgPrepare    ${LANG_ENGLISH}     "Preparing"
  LangString PT_StgPrepare    ${LANG_SIMPCHINESE} "正在准备"
  LangString PT_StgRemoveOld  ${LANG_ENGLISH}     "Removing the previous version"
  LangString PT_StgRemoveOld  ${LANG_SIMPCHINESE} "正在移除旧版本"
  LangString PT_StgCopy       ${LANG_ENGLISH}     "Copying files"
  LangString PT_StgCopy       ${LANG_SIMPCHINESE} "正在复制文件"
  LangString PT_StgRemoveFiles ${LANG_ENGLISH}    "Removing files"
  LangString PT_StgRemoveFiles ${LANG_SIMPCHINESE} "正在移除文件"
  LangString PT_StgRemoveShortcuts ${LANG_ENGLISH} "Removing shortcuts"
  LangString PT_StgRemoveShortcuts ${LANG_SIMPCHINESE} "正在清理快捷方式"
  LangString PT_StgWebview    ${LANG_ENGLISH}     "Setting up Microsoft Edge WebView2"
  LangString PT_StgWebview    ${LANG_SIMPCHINESE} "正在安装 WebView2 运行时"
  LangString PT_StgFinish     ${LANG_ENGLISH}     "Finishing up"
  LangString PT_StgFinish     ${LANG_SIMPCHINESE} "即将完成"

  LangString PT_DoneInstall   ${LANG_ENGLISH}     "Installed"
  LangString PT_DoneInstall   ${LANG_SIMPCHINESE} "安装完成"
  LangString PT_DoneUpdate    ${LANG_ENGLISH}     "Updated"
  LangString PT_DoneUpdate    ${LANG_SIMPCHINESE} "升级完成"
  LangString PT_DoneSub       ${LANG_ENGLISH}     "${PT_DisplayName} is ready to use."
  LangString PT_DoneSub       ${LANG_SIMPCHINESE} "${PT_DisplayName} 已准备就绪。"
  LangString PT_Desktop       ${LANG_ENGLISH}     "Create a desktop shortcut"
  LangString PT_Desktop       ${LANG_SIMPCHINESE} "创建桌面快捷方式"
  LangString PT_Launch        ${LANG_ENGLISH}     "Launch ${PT_DisplayName}"
  LangString PT_Launch        ${LANG_SIMPCHINESE} "立即启动 ${PT_DisplayName}"
  LangString PT_Finish        ${LANG_ENGLISH}     "Finish"
  LangString PT_Finish        ${LANG_SIMPCHINESE} "完成"
  LangString PT_StgFailed     ${LANG_ENGLISH}     "Installation failed"
  LangString PT_StgFailed     ${LANG_SIMPCHINESE} "安装失败"
  LangString PT_InstallFailed ${LANG_ENGLISH}     "Setup could not finish. See the details below."
  LangString PT_InstallFailed ${LANG_SIMPCHINESE} "安装未完成，请查看下方详细信息。"

  LangString PT_UnTitle       ${LANG_ENGLISH}     "Uninstall ${PT_DisplayName}"
  LangString PT_UnTitle       ${LANG_SIMPCHINESE} "卸载 ${PT_DisplayName}"
  LangString PT_UnSub         ${LANG_ENGLISH}     "${PT_DisplayName} will be removed from this PC."
  LangString PT_UnSub         ${LANG_SIMPCHINESE} "${PT_DisplayName} 将从电脑中移除。"
  LangString PT_Uninstall     ${LANG_ENGLISH}     "Uninstall"
  LangString PT_Uninstall     ${LANG_SIMPCHINESE} "卸载"
  LangString PT_UnDone        ${LANG_ENGLISH}     "Uninstall complete"
  LangString PT_UnDone        ${LANG_SIMPCHINESE} "卸载完成"
  LangString PT_UnDoneSub     ${LANG_ENGLISH}     "${PT_DisplayName} has been removed from this PC."
  LangString PT_UnDoneSub     ${LANG_SIMPCHINESE} "${PT_DisplayName} 已从电脑中移除。"
  LangString PT_UnFailed      ${LANG_ENGLISH}     "Uninstall failed"
  LangString PT_UnFailed      ${LANG_SIMPCHINESE} "卸载失败"
  LangString PT_UnFailedSub   ${LANG_ENGLISH}     "Removal could not finish. See the details below."
  LangString PT_UnFailedSub   ${LANG_SIMPCHINESE} "卸载未完成，请查看下方详细信息。"
!macroend

; ── 共用界面：按前缀各生成一份 ───────────────────────────────────────────────────────────────
; P = 函数前缀（"" 安装器 / "un." 卸载器），M = 节段宏前缀（"PT_" / "UN_"）
!macro PT_DEFINE_UI P M
  !define ${M}FitWidth '!insertmacro _PT_FitWidth "${P}" '
  !define ${M}SetProgress '!insertmacro _PT_SetProgress "${P}" '

  ; 输入 $9 = 字体句柄，$8 = 文字；输出 $R0 = 文字像素宽。
  ; ✓ System::Call 的 .r 捕获只认寄存器：`.rVar` / `.r$Var` 两种写法都静默不写、
  ;   留空串（makensis 6001「never set」+ 同进程 .r0 取到 2048 / .rVar 取到空的对照探针），
  ;   ✗ 不得直写命名 Var。跨 System::Call 存活的值走命名 Var，但必须经寄存器 + StrCpy 转存；
  ;   指针字符串原样拷贝即可回传（p 参数按 System 的进制解析）。
  Function ${P}PT_TextWidth
    StrCpy $PT_twFont $9
    StrCpy $PT_twText $8
    System::Call 'user32::GetDC(p $HWNDPARENT) p .r0'
    StrCpy $PT_twDc $0
    System::Call 'gdi32::SelectObject(p $PT_twDc, p $PT_twFont) p .r0'
    StrCpy $PT_twOld $0
    StrLen $PT_twLen $PT_twText
    System::Call '*(i 0, i 0) p .r0'
    StrCpy $PT_twSize $0
    System::Call 'gdi32::GetTextExtentPoint32W(p $PT_twDc, w "$PT_twText", i $PT_twLen, p $PT_twSize)'
    ; System 插件寄存器名区分大小写：.R0 写 $R0，.r0 写 $0（探针实测）
    System::Call '*$PT_twSize(i .r0)'
    StrCpy $PT_twW $0
    System::Call 'gdi32::SelectObject(p $PT_twDc, p $PT_twOld)'
    System::Call 'user32::ReleaseDC(p $HWNDPARENT, p $PT_twDc)'
    System::Free $PT_twSize
    StrCpy $R0 $PT_twW
  FunctionEnd

  !ifdef PT_DEBUG
  ; 把 $9 的一行追加到 $TEMP\pt-debug.log
  Function ${P}PT_DebugLog
    StrCpy $R9 "$TEMP\pt-debug.log"
    ClearErrors
    FileOpen $8 $R9 a
    ${If} ${Errors}
      FileOpen $8 $R9 w
    ${EndIf}
    FileSeek $8 0 END
    FileWrite $8 "$9$\r$\n"
    FileClose $8
  FunctionEnd
  !define ${M}DBG '!insertmacro _PT_DBG "${P}" '
  !endif

  ; ── 窗口改造（共用部分） ──
  ; 纯 GDI 现画一枚实心圆角胶囊位图。
  ; ✓ 2× 画 + StretchBlt(HALFTONE) 降采样：拿到抗锯齿圆角边，
  ;   ✗ 直接 1× FillRgn 圆角区域是硬边（无 GdiPlus 平滑）。
  ; ✓ 四角先按 GetSysColor(COLOR_BTNFACE) 铺底：位图无 alpha，角色须等于页面对话框底色才不露脏边。
  ; ✗ 不得为 GDI 句柄为空铺失败分支：GetDC / CreateBitmap 只在桌面窗口站资源耗尽时建不出来，
  ;   届时整套界面都不可用，胶囊退化为无色块——不值得为它加防御代码。
  Function ${P}PT_MakePill
    ; 入 $PT_mkW/$PT_mkH/$PT_mkC（调用点先写入，色为 0xRRGGBB）；出 $R0=HBITMAP。
    ; ✓ 先转 COLORREF：SetCtlColors 用 0xRRGGBB，GDI 画刷用 0x00BBGGRR（红蓝反序），
    ;   ✗ 直接把 0x0078D7 喂 CreateSolidBrush 会画成橙色。
    IntOp $0 $PT_mkC & 0x0000FF
    IntOp $1 $PT_mkC >> 8
    IntOp $1 $1 & 0x0000FF
    IntOp $2 $PT_mkC >> 16
    ; COLORREF = 0x00BBGGRR：蓝<<16 | 绿<<8 | 红（红在最低位不移）
    IntOp $0 $0 << 16
    IntOp $1 $1 << 8
    IntOp $0 $0 | $1
    IntOp $0 $0 | $2
    StrCpy $PT_mkC $0
    ; ✓ 全部跨调用值走命名 Var（$1 仅作单条 System::Call 的即时输出，随即转存）
    IntOp $PT_mkW2 $PT_mkW * 2
    IntOp $PT_mkH2 $PT_mkH * 2
    System::Call 'user32::GetDC(p 0) p .r1'
    StrCpy $PT_mkScr $1
    System::Call 'gdi32::CreateCompatibleDC(p $PT_mkScr) p .r1'
    StrCpy $PT_mkMem $1
    System::Call 'gdi32::CreateCompatibleBitmap(p $PT_mkScr, i $PT_mkW2, i $PT_mkH2) p .r1'
    StrCpy $PT_mkBmp $1
    System::Call 'gdi32::SelectObject(p $PT_mkMem, p $PT_mkBmp) p .r1'
    StrCpy $PT_mkOld $1
    ; 底色铺满 2× 画布（COLOR_BTNFACE，与页面对话框同色，四角不露脏边）
    System::Call 'user32::GetSysColor(i 15) i .r1'
    System::Call 'gdi32::CreateSolidBrush(i r1) p .r1'
    StrCpy $PT_mkBg $1
    System::Call 'gdi32::SelectObject(p $PT_mkMem, p $PT_mkBg) p .r1'
    StrCpy $PT_mkOldBg $1
    System::Call 'gdi32::PatBlt(p $PT_mkMem, i 0, i 0, i $PT_mkW2, i $PT_mkH2, i 0x00F000AC) i .'
    ; 胶囊实心：椭圆轴 = 高 ⇒ 两端半圆（全圆角）
    System::Call 'gdi32::CreateSolidBrush(i $PT_mkC) p .r1'
    StrCpy $PT_mkPBr $1
    System::Call 'gdi32::CreateRoundRectRgn(i 0, i 0, i $PT_mkW2, i $PT_mkH2, i $PT_mkH2, i $PT_mkH2) p .r1'
    StrCpy $PT_mkRgn $1
    System::Call 'gdi32::FillRgn(p $PT_mkMem, p $PT_mkRgn, p $PT_mkPBr) i .'
    System::Call 'gdi32::DeleteObject(p $PT_mkRgn) i .'
    ; 降采样到 1×
    System::Call 'gdi32::CreateCompatibleDC(p $PT_mkScr) p .r1'
    StrCpy $PT_mkFdc $1
    System::Call 'gdi32::CreateCompatibleBitmap(p $PT_mkScr, i $PT_mkW, i $PT_mkH) p .r1'
    StrCpy $PT_mkFbmp $1
    System::Call 'gdi32::SelectObject(p $PT_mkFdc, p $PT_mkFbmp) p .r1'
    StrCpy $PT_mkFold $1
    System::Call 'gdi32::SetStretchBltMode(p $PT_mkFdc, i 4) i .'
    System::Call 'gdi32::StretchBlt(p $PT_mkFdc, i 0, i 0, i $PT_mkW, i $PT_mkH, p $PT_mkMem, i 0, i 0, i $PT_mkW2, i $PT_mkH2, i 0x00CC0020) i .'
    ; 释放 2× 画布与画刷（先还原选择再删）
    System::Call 'gdi32::SelectObject(p $PT_mkMem, p $PT_mkOld) i .'
    System::Call 'gdi32::SelectObject(p $PT_mkMem, p $PT_mkOldBg) i .'
    System::Call 'gdi32::DeleteObject(p $PT_mkBg) i .'
    System::Call 'gdi32::DeleteObject(p $PT_mkPBr) i .'
    System::Call 'gdi32::DeleteObject(p $PT_mkBmp) i .'
    System::Call 'gdi32::DeleteDC(p $PT_mkMem) i .'
    ; 还原最终 DC 上的旧图后删 DC，保留 $PT_mkFbmp 句柄返回
    System::Call 'gdi32::SelectObject(p $PT_mkFdc, p $PT_mkFold) i .'
    System::Call 'gdi32::DeleteDC(p $PT_mkFdc) i .'
    System::Call 'user32::ReleaseDC(p 0, p $PT_mkScr) i .'
    StrCpy $R0 $PT_mkFbmp
  FunctionEnd

  ; 建 5 枚胶囊位图（primary 兼作填充）。✓ 依赖 $PT_Dpi 已置，故在 PT_GuiInit 取到 DPI 之后调用。
  Function ${P}PT_BuildImages
    ${PT_Px} ${PT_W_BTN} $PT_mkW
    ${PT_Px} ${PT_H_BTN} $PT_mkH
    StrCpy $PT_mkC "${PT_ColorFill}"
    Call ${P}PT_MakePill
    StrCpy $PT_ImgPrimary $R0
    StrCpy $PT_mkC "${PT_ColorBtnHover}"
    Call ${P}PT_MakePill
    StrCpy $PT_ImgHover $R0
    StrCpy $PT_mkC "${PT_ColorBtnDisabled}"
    Call ${P}PT_MakePill
    StrCpy $PT_ImgDisabled $R0
    StrCpy $PT_mkC "${PT_ColorTrack}"
    Call ${P}PT_MakePill
    StrCpy $PT_ImgTrack $R0
    StrCpy $PT_mkC "${PT_ColorTrackFailed}"
    Call ${P}PT_MakePill
    StrCpy $PT_ImgFailed $R0
  FunctionEnd

  ; 由主脚本经 MUI_CUSTOMFUNCTION_GUIINIT（卸载器为 UNGUIINIT）挂入。
  ; ✗ 被动模式不得改造窗口：它只显示系统安装进度页，保留标题栏。
  Function ${P}PT_GuiInit
    ${If} $PassiveMode = 1
      Return
    ${EndIf}

    ; ✓ DPI 按「窗口最终落点」取：窗口居中到主屏，取数必须在移动之前，
    ;   且不能用 GetDpiForWindow 的当前位置值——开发机多屏混合 DPI（主屏 96 + 副屏 120）实测，
    ;   窗口被内核开在副屏时它返回 120，挪回主屏后整套版式仍是 120 的比例。
    ;   依据：GetSystemMetrics(0/1) 返回主屏物理尺寸，主屏中心点经 MonitorFromPoint 必命中主屏。
    ; shcore 仅 Win8.1+：取不到（失败留空串）回落 GetDpiForWindow，再取不到兜 96。
    ; ✓ 捕获一律 .r0 + StrCpy 转命名 Var（.rVar 直写静默失效，判据见 PT_TextWidth）
    System::Call 'user32::GetSystemMetrics(i 0) i .r0'
    StrCpy $PT_gW $0
    System::Call 'user32::GetSystemMetrics(i 1) i .r0'
    StrCpy $PT_gH $0
    IntOp $PT_gX $PT_gW / 2
    IntOp $PT_gY $PT_gH / 2
    ; MONITOR_DEFAULTTOPRIMARY = 1；POINT 按值入栈，✗ 不得传指针（PT_BtnHoverTimer 同一判据）
    System::Call 'user32::MonitorFromPoint(i $PT_gX, i $PT_gY, i 1) p .r0'
    StrCpy $PT_gMon $0
    ; MDT_EFFECTIVE_DPI = 0
    System::Call 'shcore::GetDpiForMonitor(p $PT_gMon, i 0, *i .r0, *i .r1)'
    StrCpy $PT_gDpi $0
    ${If} $PT_gDpi < 96
      System::Call 'user32::GetDpiForWindow(p $HWNDPARENT) i .r0'
      StrCpy $PT_gDpi $0
    ${EndIf}
    ${If} $PT_gDpi < 96
      StrCpy $PT_gDpi 96
    ${EndIf}
    StrCpy $PT_Dpi $PT_gDpi
    ; ✓ 建胶囊位图必须在 $PT_Dpi 就位之后（PT_BuildImages 用 ${PT_Px} 换算尺寸）
    Call ${P}PT_BuildImages

    ; 清 WS_CAPTION(0x00C00000)。掩码连带清 bit31，只是为了让常量落在 int32 内
    System::Call 'user32::GetWindowLongW(p $HWNDPARENT, i -16) i .r0'
    IntOp $0 $0 & 0x7F3FFFFF
    System::Call 'user32::SetWindowLongW(p $HWNDPARENT, i -16, i r0)'
    ; 清 ex-style 的 WS_EX_WINDOWEDGE(0x100) / WS_EX_CLIENTEDGE(0x200)。
    ;   ✗ 不写 WS_EX_DLGMODALFRAME：无框外观已由版式验收核对过，扩掩码属无对照的行为改动
    System::Call 'user32::GetWindowLongW(p $HWNDPARENT, i -20) i .r0'
    IntOp $0 $0 & 0x7FFFFCFF
    System::Call 'user32::SetWindowLongW(p $HWNDPARENT, i -20, i r0)'

    ; 新尺寸并居中到主屏：✓ 跨 SetWindowPos 的值走命名 Var（PT_gW/PT_gH 上面已读，不再重取）
    ${PT_Px} ${PT_WIN_W} $PT_gWinW
    ${PT_Px} ${PT_WIN_H} $PT_gWinH
    IntOp $PT_gX $PT_gW - $PT_gWinW
    IntOp $PT_gX $PT_gX / 2
    IntOp $PT_gY $PT_gH - $PT_gWinH
    IntOp $PT_gY $PT_gY / 2
    System::Call 'user32::SetWindowPos(p $HWNDPARENT, p 0, i $PT_gX, i $PT_gY, i $PT_gWinW, i $PT_gWinH, i 0x14)'

    ; 客户区尺寸：各页共用，✗ 各页不得自行重算
    System::Call 'user32::GetClientRect(p $HWNDPARENT, @r0)'
    System::Call '*$0(i .r1, i .r2, i .r3, i .r4)'
    IntOp $3 $3 - $1
    IntOp $4 $4 - $2
    StrCpy $PT_ClientW $3
    StrCpy $PT_ClientH $4
    System::Free $0

    ; 圆角：DWMWA_WINDOW_CORNER_PREFERENCE=33 / DWMWCP_ROUND=2。Win10 无此属性，调用失败即直角
    System::Call 'dwmapi::DwmSetWindowAttribute(p $HWNDPARENT, i 33, *i 2, i 4)'

    ; 字体：语言决定字体族，✗ 不得写死单一字体
    CreateFont $PT_FontTitle "$(PT_FontUI)" 21 700
    CreateFont $PT_FontSub "$(PT_FontUI)" 11 400
    CreateFont $PT_FontBody "$(PT_FontUI)" 10 400
    CreateFont $PT_FontBtn "$(PT_FontUI)" 15 400
    CreateFont $PT_FontSmall "$(PT_FontUI)" 9 400
    ; 标题键字形字体是例外：−/× 的字形量测按 Segoe UI 钉死（依据见 PT_OnMinimize 的 U+2212 判据），
    ;   换字族则宽度失衡判据作废，✗ 不随 $(PT_FontUI) 切换
    CreateFont $PT_FontCap "Segoe UI" 12 400
    ; 链接字体 = 同号字体的下划线版，度量与正文一致
    CreateFont $PT_FontLink "$(PT_FontUI)" 11 400 /UNDERLINE
    CreateFont $PT_FontLinkSmall "$(PT_FontUI)" 9 400 /UNDERLINE
  FunctionEnd

  ; 隐藏主窗口上除页面容器(1018)以外的全部标准控件。
  ; ✓ 每页进入时都要调一次：内核切页时可能重新显示「取消」按钮。
  Function ${P}PT_HideChrome
    StrCpy $R9 0
    pt_hide_loop:
    IntOp $R9 $R9 + 1
    ${If} $R9 > 1300
      Return
    ${EndIf}
    ${If} $R9 = 1018
      Goto pt_hide_loop
    ${EndIf}
    GetDlgItem $0 $HWNDPARENT $R9
    ${If} $0 <> 0
      ShowWindow $0 0
    ${EndIf}
    Goto pt_hide_loop
  FunctionEnd

  ; 输入 $9 = 窗口句柄；补 WS_CLIPSIBLINGS 并立即生效
  ; ✓ 铺满客户区的页面对话框必须裁剪兄弟：关闭键挂在主窗口上、与页面是兄弟，
  ;   页面每次擦背景都会把它盖掉，而按钮自身不会重绘（实测连原生主题按钮都空白）。
  Function ${P}PT_ClipSiblings
    System::Call 'user32::GetWindowLongW(p r9, i -16) i .R0'
    IntOp $R0 $R0 | ${WS_CLIPSIBLINGS}
    System::Call 'user32::SetWindowLongW(p r9, i -16, i R0)'
    ; SWP_NOSIZE|SWP_NOMOVE|SWP_NOZORDER|SWP_NOACTIVATE|SWP_FRAMECHANGED
    System::Call 'user32::SetWindowPos(p r9, p 0, i 0, i 0, i 0, i 0, i 0x37)'
  FunctionEnd

  ; 关闭键销毁唯一实现点。
  ; ✓ 任何离页路径都必须销毁 ×：它的控件 id = IDCANCEL，内核切页会 SetDlgItemText(2,"取消")+ShowWindow，
  ;   × 还活着就会被刷成「取消」闪一帧；销毁后内核这次操作落到被页面对话框盖住的真实取消键上（不可见），
  ;   新页 PT_BuildHeader 再重建 ×。位置：必须在内核 show 下一页之前，故放 Leave / 翻页收尾，不放 Show。
  Function ${P}PT_KillClose
    ${If} $PT_hClose <> ""
      System::Call 'user32::DestroyWindow(p $PT_hClose) i .R0'
      StrCpy $PT_hClose ""
    ${EndIf}
  FunctionEnd

  ; 页面容器撑满客户区，并在其上建 nsDialogs 对话框；句柄存 $PT_Dialog
  Function ${P}PT_OpenDialog
    ; 关闭键挂在主窗口上，✗ 不随页面对话框销毁，换页时在这里收掉上一页那一个
    Call ${P}PT_KillClose
    ; 提示行与链接随页面对话框销毁，句柄一并作废：悬停轮询拿链接句柄比对，旧句柄值可能被新页面的窗口复用
    StrCpy $PT_hNote ""
    StrCpy $PT_hLic ""
    StrCpy $PT_hPriv ""
    StrCpy $PT_hChange ""
    StrCpy $PT_hLocEdit ""
    StrCpy $PT_hBrowse ""
    StrCpy $PT_hLocCancel ""
    StrCpy $PT_hMin ""
    ; ✓ 主按钮两层句柄同理作废：悬停轮询的胶囊矩形命中以位图层句柄为坐标原点，旧句柄被新窗口复用即假命中
    StrCpy $PT_hBtnBmp ""
    StrCpy $PT_hBtnText ""
    ; ✓ 勾选框句柄与链接同理作废：悬停轮询按句柄比对，旧句柄值可能被新页面的窗口复用
    StrCpy $PT_AgreeChk ""
    StrCpy $PT_DeskChk ""
    StrCpy $PT_LaunchChk ""
    StrCpy $PT_DataChk ""
    StrCpy $PT_CapHover 0
    GetDlgItem $0 $HWNDPARENT 1018
    System::Call 'user32::MoveWindow(p r0, i 0, i 0, i $PT_ClientW, i $PT_ClientH, i 1)'
    nsDialogs::Create 1018
    Pop $PT_Dialog
    ; 子窗口后创建的在 z 序底部，✗ 不置顶会被内核的安装页盖住
    System::Call 'user32::SetWindowPos(p $PT_Dialog, p 0, i 0, i 0, i $PT_ClientW, i $PT_ClientH, i 0x22)'
    StrCpy $9 $PT_Dialog
    Call ${P}PT_ClipSiblings
  FunctionEnd

  ; 输入 $9 = 父窗口，$8 = 逻辑尺寸，$7 = 纵向 y；创建图标控件并载入对应尺寸的图标
  ; ✓ 图标必须从自身资源加载（图标组 103 = NSIS 嵌入的安装器 / 卸载器图标）：
  ;   依据：nsDialogs 的 NSD_SetIconFromInstaller 取的同样是 103。
  ; ✗ 不得用 ${INSTALLERICON} 的文件路径：那是构建机路径，用户机器上不存在。
  Function ${P}PT_CreateIcon
    ${PT_Px} $8 $R1
    ${PT_Px} $7 $R2
    ${PT_CenterX} $R1 $R3
    StrCpy $PT_IcoPx $R1
    nsDialogs::CreateControl ${__NSD_Icon_CLASS} ${__NSD_Icon_STYLE}|${SS_CENTERIMAGE} ${__NSD_Icon_EXSTYLE} $R3 $R2 $R1 $R1 ""
    ; LoadImage 带 cx/cy 会把多尺寸图标按需要的大小重新取样，比默认 32px 清晰
    ; ✓ 带 LR_SHARED(0x80)：句柄走系统共享缓存，安装器与卸载器各页复用同一枚，✗ 不得 DeleteObject
    ; ✓ 模块句柄捕获即转存命名 Var、HWND 的 Pop 排在调用之后：System::Call 清寄存器，✗ 不得用 $R5/$R0 跨调用（AGENTS NSIS 节）
    System::Call 'kernel32::GetModuleHandle(i 0) p .r1'
    StrCpy $PT_IcoMod $1
    System::Call 'user32::LoadImageW(p $PT_IcoMod, p 103, i 1, i $PT_IcoPx, i $PT_IcoPx, i 0x80) p .r1'
    Pop $R0
    SendMessage $R0 ${STM_SETICON} $1 0
  FunctionEnd

  ; 在当前页面对话框的右上角建「−」最小化键，各页同一位置同一字体
  ; ✓ 字形用 U+2212 减号、✗ 用 em dash「—」：em dash 实测宽 20px 对 × 的 8px，视觉重量失衡；减号实测 10px 与 × 同量级（位置：两键同用 $PT_FontCap）
  Function ${P}PT_CreateMinimize
    ${PT_Px} -92 $R1
    ${PT_Px} 8 $R2
    ${PT_Px} 44 $R3
    ${PT_Px} 36 $R4
    ${NSD_CreateLabel} $R1 $R2 $R3 $R4 −
    Pop $PT_hMin
    ${NSD_AddStyle} $PT_hMin ${SS_CENTER}|${SS_CENTERIMAGE}
    SetCtlColors $PT_hMin ${PT_ColorText} ${PT_ColorBg}
    SendMessage $PT_hMin ${WM_SETFONT} $PT_FontCap 1
    ${NSD_OnClick} $PT_hMin ${P}PT_OnMinimize
  FunctionEnd

  ; 关闭键：STATIC(SS_NOTIFY) 类、id=IDCANCEL、父窗口为主窗口。输入 $9 = 字体句柄
  ; ✓ 点击必须走内核的 IDCANCEL 通道：内核对 IDCANCEL 的处理在「安装中 = 取消」「中止后 = 退出」
  ;   两种状态下都成立，界面不会卡死。内核只认 WM_COMMAND 里的控件 id，不要求发送者是 BUTTON 类。
  ; ✗ 不得用 BUTTON 类：去主题后仍画 1px 边框，窗口区域裁边在任一次重绘（悬停 / 点击）后失效，
  ;   边框会原样回来；STATIC 不画边框，与「—」同款。
  Function ${P}PT_CreateCloseButton
    StrCpy $1 ${WS_CHILD}
    IntOp $1 $1 | ${WS_VISIBLE}
    IntOp $1 $1 | ${SS_NOTIFY}
    IntOp $1 $1 | ${SS_CENTER}
    IntOp $1 $1 | ${SS_CENTERIMAGE}
    ; 原生 CreateWindowEx 不认 nsDialogs 的「负数从右算」，✗ 贴右缘必须用客户区宽减
    ${PT_Px} 48 $2
    IntOp $2 $PT_ClientW - $2
    ${PT_Px} 8 $3
    ${PT_Px} 44 $4
    ${PT_Px} 36 $5
    System::Call 'user32::CreateWindowExW(i 0, w "STATIC", w "×", i r1, i r2, i r3, i r4, i r5, p $HWNDPARENT, p 2, p 0, p 0) p .R0'
    StrCpy $PT_hClose $R0
    ; 置顶：内核按 id 查找「取消」按钮时先命中本控件，✗ 不置顶会把被隐藏的那个重新显示出来
    System::Call 'user32::SetWindowPos(p R0, p 0, i 0, i 0, i 0, i 0, i 0x13)'
    SendMessage $R0 ${WM_SETFONT} $9 1
    SetCtlColors $PT_hClose ${PT_ColorText} ${PT_ColorBg}
    ; ✓ 关闭键重建后必须把 $PT_CapHover 归零：句柄已换，不归零会让仍悬停的新键跳过首次上色
    StrCpy $PT_CapHover 0
  FunctionEnd

  ; 关闭键启停：输入 $9 = 1 可点 / 0 置灰不可点
  ; ✓ 进度期间必须禁用：叉号是本页唯一能中止进度的入口。
  ; ✓ 失败后必须恢复：失败态停在本页，用户要靠它退出。
  ; ✓ 恢复只能销毁后重建（新建的窗口不收 WM_ENABLE）。
  ; ✗ 不得 EnableWindow 1 恢复：
  ;   依据：SS_NOTIFY 的 Static 收到 WM_ENABLE 会向父窗口发 STN_ENABLE（WM_COMMAND，通知码 3），
  ;   内核的 WM_COMMAND 处理不看通知码、只认控件 id = IDCANCEL，安装已中止时据此调 onInstFailed
  ;   并以退出码 2 结束（实测恢复后进程在 EnableWindow 内立刻自退）。
  ; ✓ 禁用可以直接 EnableWindow 0：STN_DISABLE 到达内核时本控件已是禁用态，内核按禁用丢弃。
  ; ✓ 必须在 PT_BuildHeader 之后调用：关闭键随页头重建，页头之前 $PT_hClose 为空。
  Function ${P}PT_SetCloseEnabled
    ${If} $9 = 1
      Call ${P}PT_KillClose
      StrCpy $9 $PT_FontCap
      Call ${P}PT_CreateCloseButton
    ${Else}
      EnableWindow $PT_hClose 0
    ${EndIf}
  FunctionEnd

  ; ── 页面构件（共用部分） ──
  ; 页头：最小化 / 关闭 / 图标 / 标题 / 小字 / 提示行。
  ; 输入 $PT_TitleText / $PT_SubText 由各页先写好；进度页沿用欢迎页写下的值。
  ; 提示行每页都建成空白：强杀失败的红字写在这一行，各状态同一位置。
  ; ✓ 各页必须走同一份实现：点「安装」后页头原位不动，各算一套坐标就会出现跳动。
  Function ${P}PT_BuildHeader
    Call ${P}PT_CreateMinimize
    StrCpy $9 $PT_FontCap
    Call ${P}PT_CreateCloseButton

    StrCpy $9 $PT_Dialog
    StrCpy $8 ${PT_ICON}
    StrCpy $7 ${PT_Y_ICON}
    Call ${P}PT_CreateIcon

    !insertmacro _PT_CenteredText "$PT_TitleText" ${PT_Y_TITLE} ${PT_H_TITLE} $PT_FontTitle "${PT_ColorTitle}" transparent
    !insertmacro _PT_CenteredText "$PT_SubText" ${PT_Y_SUB} ${PT_H_SUB} $PT_FontSub "${PT_ColorMuted}" transparent
    ; 提示行建成错误红 + 不透明底：强杀失败的红字写在这一行，底色不透明才能在清除时擦掉旧字
    !insertmacro _PT_CenteredText "" ${PT_Y_NOTE} ${PT_H_NOTE} $PT_FontBody "${PT_ColorError}" "${PT_ColorBg}"
    StrCpy $PT_hNote $R8
    ; 版本号常驻：固定在提示行与主按钮之间的空白区居中，随页头每状态重建 ⇒ 安装/卸载全程可见
    !insertmacro _PT_CenteredText "${VERSION}" ${PT_Y_VERSION} ${PT_H_VERSION} $PT_FontSmall "${PT_ColorFaint}" transparent
    ${NSD_KillTimer} ${P}PT_ChromeTick
    ; ✓ 页头轮询节拍取 15ms 而非 30ms：30ms 把标题栏拖动封顶在 33fps（实测中位 31ms），
    ;   15ms 实测中位 16ms≈63fps、消息洪水下 p95 仍 16ms；System 插件非线程安全，
    ;   安装段执行期间本定时器必须整体停摆（唯一口径见 PT_InstShow）。
    ${NSD_CreateTimer} ${P}PT_ChromeTick 15
  FunctionEnd

  ; 提示行写文字：输入 $9 = 文字（空串 = 清除）。颜色在建行时已定（错误红 + 不透明底），提示行不在场时为空操作。
  Function ${P}PT_SetNote
    ${If} $PT_hNote <> ""
      SendMessage $PT_hNote ${WM_SETTEXT} 0 "STR:$9"
    ${EndIf}
  FunctionEnd

  ; 悬停光标：输入 $9 = 1 手型 / 0 箭头，改 STATIC 与 BUTTON 两个窗口类的光标并立即生效
  ; ✓ 改类光标而不是只调 SetCursor：鼠标每动一下 DefWindowProc 都按类光标重设，单调 SetCursor 只能撑到下一条鼠标消息。
  ;   依据：SetClassLong 改的是本进程内的类副本，其他进程的 Static / Button 不受影响。
  ;   GCL_HCURSOR = -12，IDC_HAND = 32649，IDC_ARROW = 32512
  ;   ✗ 不得把箭头写成 32650：那是 IDC_APPSTARTING（箭头带转圈），离开链接后光标会一直转圈
  ; ✓ 两个类必须一并写：STATIC 类管链接 / 标题键 / 主按钮，BUTTON 类管勾选框——
  ;   漏掉哪个，指针在对应控件上移动时该类光标就把手型刷回箭头（轮询只在静止瞬间 SetCursor）。
  ; ✓ BUTTON 类句柄用内核 IDOK 当探针：它随主对话框全程存活；✗ 不得借页面勾选框变量取句柄（跨页有消失期）
  Function ${P}PT_LinkCursor
    StrCpy $PT_CurId 32512
    ${If} $9 = 1
      StrCpy $PT_CurId 32649
    ${EndIf}
    System::Call 'user32::LoadCursorW(p 0, p $PT_CurId) p .r0'
    StrCpy $PT_CurH $0
    ; ✓ 位图控件可能已随换页作废（PT_OpenDialog 置空）：空句柄跳过 STATIC 类这一路，
    ;   BUTTON 类与 SetCursor 仍生效；句柄在场时才需要它（IDOK 探针只覆盖 BUTTON 类）
    ${If} $PT_hBtnBmp <> ""
      System::Call 'user32::SetClassLongW(p $PT_hBtnBmp, i -12, p $PT_CurH)'
    ${EndIf}
    GetDlgItem $0 $HWNDPARENT 1
    System::Call 'user32::SetClassLongW(p r0, i -12, p $PT_CurH)'
    System::Call 'user32::SetCursor(p $PT_CurH)'
  FunctionEnd

  ; 主按钮三态位图：禁用态优先于悬停态
  Function ${P}PT_BtnRefresh
    StrCpy $1 "disabled"
    ${If} $PT_AgreeState = 1
      StrCpy $1 "primary"
      ${If} $PT_BtnHover = 1
        StrCpy $1 "hover"
      ${EndIf}
    ${EndIf}
    ${If} $1 == $PT_BtnCur
      Return
    ${EndIf}
    StrCpy $PT_BtnCur $1
    ; 三态各对应一枚进程内共享位图；STM_SETIMAGE 返回旧句柄但不删（共享，✗ 不得 DeleteObject）
    ${If} $1 == "hover"
      StrCpy $R9 $PT_ImgHover
    ${ElseIf} $1 == "disabled"
      StrCpy $R9 $PT_ImgDisabled
    ${Else}
      StrCpy $R9 $PT_ImgPrimary
    ${EndIf}
    SendMessage $PT_hBtnBmp ${STM_SETIMAGE} 0 $R9
    ; ✓ 换底图后必须立即重绘上层透明文字层：RDW_INVALIDATE|RDW_ERASE|RDW_UPDATENOW = 0x105
    ;   依据：STM_SETIMAGE 只触发位图层重绘，透明 Static 不会自动补画，实测换图后白字像素从 4.48% 掉到 0，重绘文字层即恢复
    System::Call 'user32::RedrawWindow(p $PT_hBtnText, p 0, p 0, i 0x105) i .'
  FunctionEnd

  ; 输入 $PT_chHwnd 与屏幕坐标 $PT_CurX/$PT_CurY，输出 $PT_chHit = 1（点落在窗口矩形内且窗口有效）/ 0
  ; ✓ 跨 System::Call 的矩形值一律经命名 Var 传递（依据：System::Call 会破坏 $0-$9 / $R0-$R9，位置：PT_ChromeHitWnd）
  Function ${P}PT_ChromeHitWnd
    StrCpy $PT_chHit 0
    ${If} $PT_chHwnd = ""
      Return
    ${EndIf}
    System::Call 'user32::IsWindow(p $PT_chHwnd) i .r0'
    ${If} $0 <> 0
      System::Call 'user32::GetWindowRect(p $PT_chHwnd, @r0)'
      System::Call '*$0(i .r1, i .r2, i .r3, i .r4)'
      StrCpy $PT_chL $1
      StrCpy $PT_chT $2
      StrCpy $PT_chR $3
      StrCpy $PT_chB $4
      System::Free $0
      ${If} $PT_CurX >= $PT_chL
      ${AndIf} $PT_CurX < $PT_chR
      ${AndIf} $PT_CurY >= $PT_chT
      ${AndIf} $PT_CurY < $PT_chB
        StrCpy $PT_chHit 1
      ${EndIf}
    ${EndIf}
  FunctionEnd


  ; 页头悬停与标题条拖动：由页头定时器驱动，干跑探针把输入块替换成合成坐标（锚点 PT_CHROME_INPUT）
  ; ✓ SetCtlColors 分支只写字面量色值（含 ${PT_Color...} 宏常量，依据：传变量解析成 0 画成黑底，位置：PT_ChromeTick 各分支）
  Function ${P}PT_ChromeTick
    ; ✓ 浏览弹窗期间整段跳过：现代框模态循环仍派发本页 WM_TIMER，不跳过则拖动弹窗会连带拖动
    ;   安装窗、编辑框失焦会被误判成提交（判据见 PT_OnBrowseDir 的 PT_BrowseBusy）
    ${If} $PT_BrowseBusy <> 0
      Return
    ${EndIf}
    ; PT_CHROME_INPUT_BEGIN
    System::Call 'user32::GetCursorPos(@r0)'
    System::Call '*$0(i .r1, i .r2)'
    StrCpy $PT_CurX $1
    StrCpy $PT_CurY $2
    System::Free $0
    System::Call 'user32::GetAsyncKeyState(i 1) i .r0'
    IntOp $PT_CurL $0 & 0x8000
    ; PT_CHROME_INPUT_END

    ; ✓ 拖动期间跳过悬停切换：窗口随光标移动会让静止光标扫过按钮、误点亮起，原生标题栏拖动同样不响应悬停
    ${If} $PT_Dragging = 0
      StrCpy $PT_chTarget 0
      StrCpy $PT_chHwnd $PT_hMin
      Call ${P}PT_ChromeHitWnd
      ${If} $PT_chHit = 1
        StrCpy $PT_chTarget 1
      ${Else}
        StrCpy $PT_chHwnd $PT_hClose
        Call ${P}PT_ChromeHitWnd
        ${If} $PT_chHit = 1
          System::Call 'user32::IsWindowEnabled(p $PT_hClose) i .r0'
          ${If} $0 <> 0
            StrCpy $PT_chTarget 2
          ${EndIf}
        ${EndIf}
      ${EndIf}
      ${If} $PT_chTarget != $PT_CapHover
        ${If} $PT_CapHover = 1
          System::Call 'user32::IsWindow(p $PT_hMin) i .r0'
          ${If} $0 <> 0
            SetCtlColors $PT_hMin ${PT_ColorText} ${PT_ColorBg}
            System::Call 'user32::RedrawWindow(p $PT_hMin, p 0, p 0, i 0x105) i .'
          ${EndIf}
        ${ElseIf} $PT_CapHover = 2
          System::Call 'user32::IsWindow(p $PT_hClose) i .r0'
          ${If} $0 <> 0
            SetCtlColors $PT_hClose ${PT_ColorText} ${PT_ColorBg}
            System::Call 'user32::RedrawWindow(p $PT_hClose, p 0, p 0, i 0x105) i .'
          ${EndIf}
        ${EndIf}
        ${If} $PT_chTarget = 1
          SetCtlColors $PT_hMin ${PT_ColorText} ${PT_ColorCapHover}
          System::Call 'user32::RedrawWindow(p $PT_hMin, p 0, p 0, i 0x105) i .'
        ${ElseIf} $PT_chTarget = 2
          SetCtlColors $PT_hClose 0xFFFFFF ${PT_ColorError}
          System::Call 'user32::RedrawWindow(p $PT_hClose, p 0, p 0, i 0x105) i .'
        ${EndIf}
        StrCpy $PT_CapHover $PT_chTarget
      ${EndIf}
    ${EndIf}

    StrCpy $PT_chDown 0
    IntOp $PT_chTmp $PT_CurL & 0x8000
    ${If} $PT_chTmp <> 0
      StrCpy $PT_chDown 1
    ${EndIf}
    ${If} $PT_Dragging = 1
      ${If} $PT_chDown = 0
        StrCpy $PT_Dragging 0
      ${Else}
        IntOp $PT_chNx $PT_CurX - $PT_DragOffX
        IntOp $PT_chNy $PT_CurY - $PT_DragOffY
        System::Call 'user32::SetWindowPos(p $HWNDPARENT, p 0, i $PT_chNx, i $PT_chNy, i 0, i 0, i 0x15) i .'
      ${EndIf}
    ${ElseIf} $PT_chDown = 1
    ${AndIf} $PT_DragLDown = 0
      ; 只在左键按下上升沿起拖：从最小化/关闭键或窗口外按下的拖动整段不跟窗
      ${PT_Px} ${PT_CAPTION_H} $PT_chBandH
      System::Call '*(i $PT_CurX, i $PT_CurY) p .r0'
      StrCpy $PT_chPt $0
      System::Call 'user32::ScreenToClient(p $HWNDPARENT, p $PT_chPt)'
      System::Call '*$PT_chPt(i .r1, i .r2)'
      StrCpy $PT_chCapX $1
      StrCpy $PT_chCapY $2
      System::Free $PT_chPt
      ${If} $PT_chCapX >= 0
      ${AndIf} $PT_chCapX < $PT_ClientW
      ${AndIf} $PT_chCapY >= 0
      ${AndIf} $PT_chCapY < $PT_chBandH
        StrCpy $PT_chHwnd $PT_hMin
        Call ${P}PT_ChromeHitWnd
        ${If} $PT_chHit = 0
          StrCpy $PT_chHwnd $PT_hClose
          Call ${P}PT_ChromeHitWnd
          ${If} $PT_chHit = 0
            System::Call 'user32::GetWindowRect(p $HWNDPARENT, @r0)'
            System::Call '*$0(i .r1, i .r2)'
            StrCpy $PT_chL $1
            StrCpy $PT_chT $2
            System::Free $0
            IntOp $PT_DragOffX $PT_CurX - $PT_chL
            IntOp $PT_DragOffY $PT_CurY - $PT_chT
            StrCpy $PT_Dragging 1
          ${EndIf}
        ${EndIf}
      ${EndIf}
    ${EndIf}
    ; ── 编辑框失焦自动确认 ──
    ; ✓ 仅安装前缀编译：PT_LocCommit 是顶层安装态函数，un. 展开里 Call 非 un. 函数会被 makensis 拒
    ; ✓ 只在编辑态、非弹窗期跑；真实构建轮询 GetFocus，干跑构建由探针置 $PT_DryBlur 强制触发
    ;   （干跑样本窗口未必前台，GetFocus 恒 0 无法可靠复现「先得焦再失焦」，故走显式标志）
!if "${P}" == ""
    ${If} $PT_hLocEdit != ""
!ifdef PT_DRY_UI
      ${If} $PT_DryBlur = 1
        StrCpy $PT_DryBlur 0
        Call PT_LocCommit
      ${EndIf}
!else
      System::Call 'user32::GetFocus() p .r0'
      ${If} $0 = $PT_hLocEdit
        StrCpy $PT_LayHadFocus 1
      ${ElseIf} $PT_LayHadFocus = 1
        StrCpy $PT_LayHadFocus 0
        Call PT_LocCommit
      ${EndIf}
!endif
    ${EndIf}
!endif
    StrCpy $PT_DragLDown $PT_chDown
  FunctionEnd

  Function ${P}PT_BtnHoverTimer
    ; ✓ 浏览弹窗期间整段跳过（与 PT_ChromeTick 同一门槛，判据见 PT_OnBrowseDir 的 PT_BrowseBusy）：
    ;   不跳过则手型类光标会经弹窗内的同类控件复活——类副本按窗口类全进程共享，shell 对话框同进程。
    ;   ✓ 门槛必须排在任何 System::Call 之前：弹窗期间整段一次 API 都不许碰
    ${If} $PT_BrowseBusy <> 0
      Return
    ${EndIf}
    ; PT_CURSOR_INPUT_BEGIN：干跑探针在接缝处换装合成坐标（替换腿见 nsis-dryrun.mjs「探针-主按钮合成光标」）
    System::Call 'user32::GetCursorPos(@r0)'
    ; PT_CURSOR_INPUT_END
    ; ✓ POINT 缓冲指针在后续任何 System::Call 之前先转存命名 Var：跨调用存活值不得留在 $0-$9（AGENTS）
    StrCpy $PT_HvPt0 $0
    ; 悬停手型光标：指针落在任一可点控件上就换手型，离开换回箭头。覆盖清单：
    ; 链接（协议 / 隐私 / 更改 / 浏览 / 取消）、标题条「− / ×」、勾选框（协议 / 桌面 / 启动 / 删数据）
    ; ✓ 新增可点控件必须同批改这份清单与主按钮矩形命中——漏列的控件永远箭头，评审是唯一防线
    ; ✓ 只能轮询：System 插件的回调只在 System::Call 执行期间派发，NSIS 函数当不了异步的窗口过程，
    ;   给链接子类化处理 WM_SETCURSOR 走不通。
    ; ✓ WindowFromPoint 的 POINT 按值原样入栈（两个 32 位，导出名 WindowFromPoint@8）
    ;   依据：传指针少压 4 字节，stdcall 让被调方多弹 4 字节，System 插件每次调用都栈失衡，
    ;   注入实测取回的句柄恒为 0。
    ; ✗ 不得把 POINT 的指针传给 WindowFromPoint
    ; ✓ 置灰控件天然箭头：WindowFromPoint 不返回禁用窗口（安装中的 ×、失败的勾选框即此路径），
    ;   与「灰 = 不可点」一致，✗ 不得改用 ChildWindowFromPointEx 之类能命中禁用窗口的变体
    System::Call '*$PT_HvPt0(i .R0, i .R1)'
    System::Call 'user32::WindowFromPoint(i R0, i R1) p .R0'
    StrCpy $7 0
    ${If} $R0 <> 0
      ${If} $R0 = $PT_hLic
      ${OrIf} $R0 = $PT_hPriv
      ${OrIf} $R0 = $PT_hChange
      ${OrIf} $R0 = $PT_hBrowse
      ${OrIf} $R0 = $PT_hLocCancel
      ${OrIf} $R0 = $PT_hMin
      ${OrIf} $R0 = $PT_hClose
      ${OrIf} $R0 = $PT_AgreeChk
      ${OrIf} $R0 = $PT_DeskChk
      ${OrIf} $R0 = $PT_LaunchChk
      ${OrIf} $R0 = $PT_DataChk
        StrCpy $7 1
      ${EndIf}
    ${EndIf}
    ; ✓ 胶囊命中区只在位图控件在场时判定：句柄随换页作废后 ✗ 不得拿旧句柄做 ScreenToClient
    ;   （旧句柄值可能被新窗口复用 ⇒ 假命中），不在场页 $6 恒 0，只剩链接/勾选框清单生效
    StrCpy $6 0
    ${If} $PT_hBtnBmp <> ""
      ; ScreenToClient 把缓冲原地改写成客户区坐标（上一步已用它取过屏幕坐标，此处起读的是换算结果）
      System::Call 'user32::ScreenToClient(p $PT_hBtnBmp, p $PT_HvPt0)'
      System::Call '*$PT_HvPt0(i .r1, i .r2)'
      StrCpy $PT_HvX $1
      StrCpy $PT_HvY $2
      System::Call 'user32::GetClientRect(p $PT_hBtnBmp, @r3)'
      StrCpy $PT_HvPt3 $3
      ; System 插件寄存器名区分大小写：下方取宽高用 $R4 / $R5，这里必须写 .R4 / .R5（探针实测 .r4 落到 $4）
      System::Call '*$PT_HvPt3(i, i, i .R4, i .R5)'
      StrCpy $PT_HvW $R4
      StrCpy $PT_HvH $R5
      ${If} $PT_HvX >= 0
      ${AndIf} $PT_HvX < $PT_HvW
      ${AndIf} $PT_HvY >= 0
      ${AndIf} $PT_HvY < $PT_HvH
        StrCpy $6 1
      ${EndIf}
    ${EndIf}

    ; ✓ 主按钮与填充悬停共用同一门槛后并入手型：未同意协议是禁用态不给手型
    ;   （与 PT_BtnRefresh「禁用态优先于悬停态」同一判据，两态必须一起变，否则灰按钮配手型）
    ${If} $6 = 1
    ${AndIf} $PT_AgreeState = 1
      StrCpy $7 1
    ${EndIf}
    ${If} $7 <> $PT_LinkHover
      StrCpy $PT_LinkHover $7
      StrCpy $9 $7
      Call ${P}PT_LinkCursor
    ${EndIf}

    System::Free $PT_HvPt0
    ; ✓ Pt3 只在胶囊分支里分配，释放必须同门槛：跳过分支时它还是上一拍的旧指针，再 Free 即双释
    ${If} $PT_hBtnBmp <> ""
      System::Free $PT_HvPt3
    ${EndIf}

    ${If} $6 != $PT_BtnHover
      StrCpy $PT_BtnHover $6
      Call ${P}PT_BtnRefresh
    ${EndIf}
  FunctionEnd

  ; 最小化：✓ 只许用不占寄存器、不动栈的指令——本回调在界面线程执行，安装段可能正在另一线程跑
  ; ⚠ 无边框（GuiInit 已清 WS_CAPTION）没有系统最小化/恢复动画，本机量测证实该动画以保留 WS_CAPTION
  ;   为前提；接回原生动画需子类化窗口过程接 WM_NCCALCSIZE，NSIS 纯脚本无回调机制，裁定接受无动画。
  Function ${P}PT_OnMinimize
    ShowWindow $HWNDPARENT ${SW_MINIMIZE}
  FunctionEnd

  ; 自定义页的 LEAVE：停悬停定时器，指针停在链接上时光标换回箭头（按钮位图进程内共享，不在此删）
  Function ${P}PT_PageLeave
    ${NSD_KillTimer} ${P}PT_BtnHoverTimer
    ${NSD_KillTimer} ${P}PT_ChromeTick
    ; ✓ 离页即销毁关闭键（判据见 ${P}PT_KillClose）
    Call ${P}PT_KillClose
    ; 类光标不随页面销毁，✗ 不换回箭头会让下一页的 Static 继续显示手型
    ${If} $PT_LinkHover = 1
      StrCpy $PT_LinkHover 0
      StrCpy $9 0
      Call ${P}PT_LinkCursor
    ${EndIf}
  FunctionEnd

  ; ── 运行中的程序（共用） ──
  ; 应用是否在运行：输出 $0 = 1 表示在运行
  ; ✓ 插件返回 0 表示找到进程（与模板 CheckIfAppIsRunning 的判据同向），必须在本函数归一成布尔，
  ;   ✗ 调用点不得直接比较插件原始值
  Function ${P}PT_IsAppRunning
    !if "${INSTALLMODE}" == "currentUser"
      nsis_tauri_utils::FindProcessCurrentUser "${MAINBINARYNAME}.exe"
    !else
      nsis_tauri_utils::FindProcess "${MAINBINARYNAME}.exe"
    !endif
    Pop $1
    StrCpy $0 0
    ${If} $1 = 0
      StrCpy $0 1
    ${EndIf}
  FunctionEnd

  ; 结束运行中的程序并复查：输出 $0 = 1 表示仍在运行
  ; ✓ 直接结束进程，不询问：静默 / 被动 / 升级安装本就不询问，交互路径与之同口径。
  ; ✓ 结束后必须复查一次
  ;   依据：插件的 KillProcess 是 TerminateProcess，不等进程退出。
  Function ${P}PT_KillApp
    !if "${INSTALLMODE}" == "currentUser"
      nsis_tauri_utils::KillProcessCurrentUser "${MAINBINARYNAME}.exe"
    !else
      nsis_tauri_utils::KillProcess "${MAINBINARYNAME}.exe"
    !endif
    Pop $1
    Sleep 500
    Call ${P}PT_IsAppRunning
  FunctionEnd

  ; ── 进度页（共用） ──
  ; 立即重绘：安装段里的 ExecWait / Sleep 不泵消息，✗ 切换阶段文字后不调用会一直停在旧文字
  Function ${P}PT_RedrawNow
    System::Call 'user32::RedrawWindow(p $HWNDPARENT, p 0, p 0, i 0x185)'
  FunctionEnd

  ; 内核安装页之上叠一层同布局的自绘页，按钮位置换成进度胶囊
  ; ✓ 本页在安装段执行期间保持显示。内核在该期间照常派发消息，
  ;   nsDialogs 回调可用；✗ 回调里不得阻塞等待，安装段会停在当前指令直到回调返回。
  Function ${P}PT_InstShow
    ${If} $PassiveMode = 1
      Return
    ${EndIf}
    StrCpy $PT_Installing 1
    Call ${P}PT_HideChrome
    ; 根窗口的对话框过程先存下来：nsDialogs::Create 会把它换成自己的 ParentProc，本页建完控件就还原。
    ; 索引 4 = DWLP_DLGPROC（= sizeof(LRESULT)，安装器是 32 位进程）；✗ -4 是 GWL_WNDPROC，读写它等于空操作
    System::Call 'user32::GetWindowLongW(p $HWNDPARENT, i 4) i .R0'
    StrCpy $PT_RootProc $R0
    Call ${P}PT_OpenDialog
    StrCpy $PT_hHint ""
    StrCpy $PT_hFill ""
    StrCpy $PT_hPillText ""
    StrCpy $PT_hFillText ""
    StrCpy $PT_hTrack ""
    StrCpy $PT_hLoc ""
    StrCpy $PT_DataChk ""

    ; 内核的页面在 nsDialogs 页面之下：铺满客户区并裁剪兄弟
    StrCpy $9 $mui.InstFilesPage
    System::Call 'user32::MoveWindow(p r9, i 0, i 0, i $PT_ClientW, i $PT_ClientH, i 1)'
    Call ${P}PT_ClipSiblings
    ShowWindow $mui.InstFilesPage.Text 0
    ShowWindow $mui.InstFilesPage.Log 0
    ShowWindow $mui.InstFilesPage.ShowLogButton 0
    ; 内核进度条不显示，进度改由各节点显式给出（PT_SetProgress）
    ShowWindow $mui.InstFilesPage.ProgressBar 0

    Call ${P}PT_BuildHeader
    ; ✗ 安装段执行期间必须停掉 PT_ChromeTick 定时器（页头重建后随即杀掉）：
    ;   依据：安装段在独立工作线程执行、段内 PT_UpdateProgress 密集调用 System::Call，System 插件不支持两线程并发调用；
    ;   界面线程 30ms 定时器里仅一条 IsWindow 与它并发实测 2/24 次运行异常（插件副本按串名误落盘、进程早退），无 System::Call 对照 0/24。
    ;   位置：定时器只在非段执行页运行，段结束恢复见 PT_InstLeave 失败分支与完成页的 PT_BuildHeader。
    ${NSD_KillTimer} ${P}PT_ChromeTick
    ; 关闭键随页头重建，置灰必须在页头之后
    StrCpy $9 0
    Call ${P}PT_SetCloseEnabled

    ; 第 5 行：阶段提示行，与欢迎页的协议行同一位置
    ${PT_Px} ${PT_Y_ROW5} $R2
    ${PT_Px} ${PT_H_ROW5} $R3
    ${NSD_CreateLabel} 0 $R2 100% $R3 ""
    Pop $PT_hHint
    ${NSD_AddStyle} $PT_hHint ${SS_CENTER}|${SS_CENTERIMAGE}
    ; ✓ 底色必须不透明：阶段文字在安装中原地更换。
    ;   依据：透明底的 Static 改文字不擦旧字，新文案比旧的短时两头露出旧笔画（英文 Preparing files → Copying files 实测）。
    SetCtlColors $PT_hHint ${PT_ColorMuted} ${PT_ColorBg}
    SendMessage $PT_hHint ${WM_SETFONT} $PT_FontBody 1

    Call ${P}PT_BuildPill

    ; 第 6 行：原位重建欢迎页的那一行，入口置灰锁定
    !if "${P}" == ""
      StrCpy $9 2
      Call PT_BuildLocation
    !else
      StrCpy $9 0
      Call un.PT_BuildDataOption
    !endif

    ; ✗ 本页不得调 nsDialogs::Show：它进入插件自己的消息循环、直到用户翻页才返回，
    ;   而安装段要等本回调返回才开始。只显示窗口，事件由内核在安装段执行期间照常派发。
    ; ✓ 对话框的销毁与根过程还原都挂在 Show 的循环上，本页不调 Show 就得自己做：
    ;   根过程在此还原，对话框在 PT_InstLeave 销毁。✗ 否则根过程停在 ParentProc，
    ;   完成页再 Create 时 parentOriginalWndproc 被覆盖成 ParentProc 自身 ⇒ 无限递归栈溢出
    System::Call 'user32::SetWindowLongW(p $HWNDPARENT, i 4, i $PT_RootProc) i .R0'
    ShowWindow $PT_Dialog 1
    Call ${P}PT_RedrawNow
    StrCpy $PT_ProgTarget 0
    Call ${P}PT_UpdateProgress
    ${PT_SetStage} PT_StgPrepare
    ; 安装结束自动进入完成页；✗ 被动模式不得在此置位，它由安装段末尾自己关窗
    SetAutoClose true
  FunctionEnd

  ; 进度胶囊：白字标签 → 填充位图 → 蓝字标签 → 轨道位图，四者同一矩形，位置与主按钮相同。
  ; ✓ 层序靠创建顺序（先创建的在上）：
  ; ✗ 不得调换。
  ; 依据：两个标签都是不透明底色、靠窗口区域裁形。
  ; ✓ 改文字时各层自己整块重绘：
  ;   依据：透明底的标签改文字会留下旧字的笔画，只能靠整页擦背景，而擦除到重绘之间文字会闪一下空白。
  ; ✗ 不得改成透明底。
  ; ✓ 圆弧边缘只由两张位图提供（轨道 = 未填充段、填充 = 已填充段）：
  ;   依据：GDI 区域按像素裁切、没有抗锯齿，8 倍放大可见台阶；位图自带 1px 渐变边。
  ; ✗ 不得用窗口区域画圆弧。
  ;       两张位图的四角都填页面底色，同矩形叠放不露方角；标签各内缩 1px，区域的台阶落在位图的实心区内。
  ;       窗口区域只做直线裁切：填充位图 = 左端对齐、宽为填充宽度的矩形（右缘平切）。
  ;       标签不带 WS_EX_TRANSPARENT（PT_Untransparent）⇒ 上层裁下层，绘制顺序无关。
  Function ${P}PT_BuildPill
    ${PT_Px} ${PT_W_BTN} $R1
    ${PT_Px} ${PT_H_BTN} $R3
    ${PT_Px} ${PT_Y_BTN} $R2
    ${PT_CenterX} $R1 $R0
    StrCpy $PT_PillW $R1
    StrCpy $PT_PillH $R3
    StrCpy $PT_PillX $R0
    StrCpy $PT_PillY $R2

    ; 蓝字的窗口区域 = 胶囊形内缩 1px（与轨道位图的圆弧同心、半径小 1）。
    ; ✓ 句柄必须在建控件之前算好：区域调用会改写 $R0 / $R1，而它们是下面四个控件的 x / 宽
    IntOp $0 $R3 - 2
    System::Call 'gdi32::CreateRoundRectRgn(i 1, i 1, i R1, i R3, i r0, i r0) p .R9'

    ; 白字 = 已填充段的文字：窗口区域随进度变化，由 PT_UpdateProgress 维护
    ${NSD_CreateLabel} $R0 $R2 $R1 $R3 $PT_ProgVerb
    Pop $PT_hFillText
    ${NSD_AddStyle} $PT_hFillText ${SS_CENTER}|${SS_CENTERIMAGE}
    SetCtlColors $PT_hFillText 0xFFFFFF ${PT_ColorFill}
    SendMessage $PT_hFillText ${WM_SETFONT} $PT_FontBtn 1
    ShowWindow $PT_hFillText 0

    ; 填充位图 = 已填充段的底色：整颗品牌蓝胶囊，只显示左端宽为填充宽度的一段
    nsDialogs::CreateControl ${__NSD_Bitmap_CLASS} ${__NSD_Bitmap_STYLE}|${SS_CENTERIMAGE} ${__NSD_Bitmap_EXSTYLE} $R0 $R2 $R1 $R3 ""
    Pop $PT_hFill
    ; 填充底 = 品牌蓝胶囊，复用主按钮的 primary 位图（同色同形）；左端裁剪由 PT_UpdateProgress 的窗口区域做
    SendMessage $PT_hFill ${STM_SETIMAGE} 0 $PT_ImgPrimary
    ShowWindow $PT_hFill 0

    ; 蓝字 = 未填充段的文字
    ${NSD_CreateLabel} $R0 $R2 $R1 $R3 $PT_ProgVerb
    Pop $PT_hPillText
    ${NSD_AddStyle} $PT_hPillText ${SS_CENTER}|${SS_CENTERIMAGE}
    SetCtlColors $PT_hPillText ${PT_ColorPillText} ${PT_ColorTrack}
    SendMessage $PT_hPillText ${WM_SETFONT} $PT_FontBtn 1
    System::Call 'user32::SetWindowRgn(p $PT_hPillText, p R9, i 1) i .R9'

    ; 轨道位图 = 未填充段的底色
    nsDialogs::CreateControl ${__NSD_Bitmap_CLASS} ${__NSD_Bitmap_STYLE}|${SS_CENTERIMAGE} ${__NSD_Bitmap_EXSTYLE} $R0 $R2 $R1 $R3 ""
    Pop $PT_hTrack
    SendMessage $PT_hTrack ${STM_SETIMAGE} 0 $PT_ImgTrack

    StrCpy $9 $PT_hFillText
    Call ${P}PT_Untransparent
    StrCpy $9 $PT_hPillText
    Call ${P}PT_Untransparent

    ; 记录胶囊外接矩形（客户区坐标，含 2px 余量），供 PT_UpdateProgress 只重绘按钮带
    IntOp $0 $PT_PillX - 2
    IntOp $1 $PT_PillY - 2
    IntOp $2 $PT_PillX + $PT_PillW
    IntOp $2 $2 + 2
    IntOp $3 $PT_PillY + $PT_PillH
    IntOp $3 $3 + 2
    System::Call '*(i r0, i r1, i r2, i r3) p .r0'
    StrCpy $PT_PillRect $0
  FunctionEnd

  ; 输入 $9 = 标签句柄；去掉其 WS_EX_TRANSPARENT(0x20)
  ; ✓ 进度胶囊的两个标签必须去掉它：nsDialogs 给标签默认带此扩展样式，带它的窗口不裁剪其下的兄弟，
  ;   下层标签一旦后画就整块盖上来（实测填充层被轨道面盖住，只有把它重新置顶才露出来）。
  ;   位图控件不带它（__NSD_Bitmap_EXSTYLE = 0），不必处理
  Function ${P}PT_Untransparent
    System::Call 'user32::GetWindowLongW(p r9, i -20) i .r0'
    IntOp $1 $0 & 0x20
    ${If} $1 = 0x20
      IntOp $0 $0 - 0x20
      System::Call 'user32::SetWindowLongW(p r9, i -20, i r0) i .R0'
    ${EndIf}
  FunctionEnd

  ; 把目标百分比（$PT_ProgTarget）画到胶囊上：两层文字 + 填充位图与白字的窗口区域。
  ; ✓ 进度只由安装段各节点的 ${M}SetProgress 显式给出：
  ;   依据：内核进度 = 已执行指令数 / 总指令数，与耗时无关（ExecWait / 下载都只算一条），
  ;   而且采样本身也是指令，读数会被上一次采样顶高（实测首个节点就跳到 60% 以上）。
  ; ✗ 不得改读内核进度条。
  ; ✓ 刷新只发生在安装线程的节点上：
  ;   依据：定时器回调在界面线程执行脚本，与安装线程争用 $0-$9 / $R* 与栈（内核不做线程间的变量切换）。
  ; ✗ 不得用定时器驱动。
  ; 用到的寄存器经栈保存还原，调用点不必知道本函数动了哪些寄存器。
  Function ${P}PT_UpdateProgress
    ${If} $PT_hPillText = ""
      Return
    ${EndIf}
    Push $0
    Push $1
    Push $2
    Push $R0
    Push $R1
    StrCpy $0 $PT_ProgTarget
    ${If} $0 > 100
      StrCpy $0 100
    ${EndIf}
    ${If} $0 < 0
      StrCpy $0 0
    ${EndIf}
    IntOp $1 $PT_PillW * $0
    IntOp $1 $1 / 100
    StrCpy $R1 "$PT_ProgVerb $0%"
    SendMessage $PT_hPillText ${WM_SETTEXT} 0 "STR:$R1"
    SendMessage $PT_hFillText ${WM_SETTEXT} 0 "STR:$R1"
    ${If} $1 > 0
      ; 填充位图的区域 = 左端对齐、宽为填充宽度的矩形：左端圆弧来自位图自身，右缘平切
      System::Call 'gdi32::CreateRectRgn(i 0, i 0, i r1, i $PT_PillH) p .R0'
      System::Call 'user32::SetWindowRgn(p $PT_hFill, p R0, i 1) i .R1'
      ShowWindow $PT_hFill 1
      ; 白字的区域 = 胶囊左端（与蓝字同款内缩）∩ 宽为填充宽度的矩形，右缘平切、不内缩。
      ;   圆角矩形先画得比填充宽出一个高度，右端的圆角整体落在矩形之外，被交集切平
      IntOp $2 $PT_PillH - 2
      IntOp $R1 $1 + $PT_PillH
      System::Call 'gdi32::CreateRoundRectRgn(i 1, i 1, i R1, i $PT_PillH, i r2, i r2) p .R0'
      System::Call 'gdi32::CreateRectRgn(i 0, i 0, i r1, i $PT_PillH) p .R1'
      ; RGN_AND = 1；R1 由本处释放
      System::Call 'gdi32::CombineRgn(p R0, p R0, p R1, i 1)'
      System::Call 'gdi32::DeleteObject(p R1)'
      ; SetWindowRgn 成功后区域句柄归系统所有（替换与销毁窗口时由系统释放），每次都新建一个
      System::Call 'user32::SetWindowRgn(p $PT_hFillText, p R0, i 1) i .R1'
      ShowWindow $PT_hFillText 1
    ${Else}
      ShowWindow $PT_hFill 0
      ShowWindow $PT_hFillText 0
    ${EndIf}
    ; 只同步重绘胶囊外接矩形内的四层（不透明、盖满该矩形），✗ 不得 ValidateRect 整页——那会把尚未
    ;   首绘的标题/副标题/版本一并标记为已画，导致它们不重绘而空白（实测 installing 态标题 0% 深色）。
    ;   也 ✗ 不得整页 ALLCHILDREN——密集刷新时会连累图标/文字/链接强制重绘，真机表现为整屏闪烁。
    ; RDW_INVALIDATE|RDW_ALLCHILDREN|RDW_UPDATENOW = 0x181
    System::Call 'user32::RedrawWindow(p $PT_Dialog, p $PT_PillRect, p 0, i 0x181) i .R1'
    Pop $R1
    Pop $R0
    Pop $2
    Pop $1
    Pop $0
  FunctionEnd

  ; 清空胶囊控件句柄；✓ 位图是进程内共享的（PT_BuildImages 一次建），✗ 销毁页面不得删
  Function ${P}PT_DestroyPill
    StrCpy $PT_hFill ""
    StrCpy $PT_hTrack ""
    StrCpy $PT_hPillText ""
    StrCpy $PT_hFillText ""
    StrCpy $PT_hHint ""
    ${If} $PT_PillRect <> ""
      System::Free $PT_PillRect
      StrCpy $PT_PillRect ""
    ${EndIf}
  FunctionEnd

  ; 安装段结束：成功 ⇒ 拆掉本页进完成页；失败 ⇒ 停在本页并给出可见的失败信息。
  ; ✗ 不得让失败的安装随自动关闭静默消失：本页隐藏了内核的状态行与日志，用户会什么也看不到。
  Function ${P}PT_InstLeave
    ${If} $PassiveMode = 1
      Return
    ${EndIf}
    StrCpy $PT_Installing 0
    ; ✓ 成败只看 Abort 标志，✗ 不得用 ${Errors} 判失败：失败点已全部由模板侧 IfErrors
    ;   接线显式 Abort（判据全文见 AGENTS「NSIS 安装器 / 卸载器界面」），这里 IfAbort 一次接全。
    ; 失败之外的路径都要离开本页：✗ 本页对话框不随翻页销毁（没走 nsDialogs::Show），不在这里销毁就会盖在完成页上
    IfAbort pt_failed
    ${NSD_KillTimer} ${P}PT_ChromeTick
    Call ${P}PT_DestroyPill
    ; ✓ 成功翻页同样要收 ×：本页没挂 PT_PageLeave，销毁腿必须在这里走（判据见 ${P}PT_KillClose）
    Call ${P}PT_KillClose
    System::Call 'user32::DestroyWindow(p $PT_Dialog) i .R0'
    StrCpy $PT_Dialog ""
    Return

    pt_failed:
    StrCpy $9 1
    Call ${P}PT_SetCloseEnabled
    ; 胶囊改为失败态：填充收起，轨道面与边缘换浅红，文字改「安装失败」
    ; （先换色再改文字：改文字触发的重绘才用得上新色）
    ShowWindow $PT_hFill 0
    ShowWindow $PT_hFillText 0
    SetCtlColors $PT_hPillText ${PT_ColorError} ${PT_ColorTrackFailed}
    SendMessage $PT_hTrack ${STM_SETIMAGE} 0 $PT_ImgFailed
    SendMessage $PT_hPillText ${WM_SETTEXT} 0 "STR:$PT_FailTitle"
    SetCtlColors $PT_hHint ${PT_ColorError} ${PT_ColorBg}
    SendMessage $PT_hHint ${WM_SETTEXT} 0 "STR:$PT_FailText"
    ${If} $PT_hLoc <> ""
      ShowWindow $PT_hLoc 0
    ${EndIf}
    ${If} $PT_hChange <> ""
      ShowWindow $PT_hChange 0
    ${EndIf}
    ${If} $PT_DataChk <> ""
      ShowWindow $PT_DataChk 0
    ${EndIf}

    ; 页面对话框从第 6 行起开一洞，露出内核详情日志（$R1 边距 / $R2 宽 / $R6 洞上沿）
    ; ✓ 内核的状态行保持隐藏：出错原因已由第 5 行的红字给出，详情在日志里，
    ;   再显示状态行等于把日志的最后一行重复一遍；日志的位置不变
    ${PT_Px} ${PT_X_LOG} $R1
    IntOp $R2 $PT_ClientW - $R1
    IntOp $R2 $R2 - $R1
    ${PT_Px} ${PT_Y_HOLE} $R6
    ${PT_Px} ${PT_Y_LOG} $R3
    IntOp $R4 $PT_ClientH - $R3
    ${PT_Px} ${PT_H_LOGPAD} $R5
    IntOp $R4 $R4 - $R5
    System::Call 'user32::MoveWindow(p $mui.InstFilesPage.Log, i R1, i R3, i R2, i R4, i 1)'
    ShowWindow $mui.InstFilesPage.Log 1
    ; ✓ 列表显示后滚到末行：出错原因在最后一行，而安装段写行时的 EnsureVisible 发生在列表隐藏期间，
    ;   对移位后的可见区不生效（实测 top 停在 4），不滚则可见三行全是「解压缩」。LVM_ENSUREVISIBLE = LVM_FIRST + 19。
    SendMessage $mui.InstFilesPage.Log ${LVM_GETITEMCOUNT} 0 0 $R9
    IntOp $R9 $R9 - 1
    IntOp $R8 ${LVM_FIRST} + 19
    SendMessage $mui.InstFilesPage.Log $R8 $R9 0
    System::Call 'gdi32::CreateRectRgn(i 0, i 0, i $PT_ClientW, i $PT_ClientH) p .R5'
    System::Call 'gdi32::CreateRectRgn(i 0, i R6, i $PT_ClientW, i $PT_ClientH) p .R7'
    ; RGN_DIFF = 4；区域句柄 R5 归窗口所有，R7 由本处释放
    System::Call 'gdi32::CombineRgn(p R5, p R5, p R7, i 4)'
    System::Call 'gdi32::DeleteObject(p R7)'
    System::Call 'user32::SetWindowRgn(p $PT_Dialog, p R5, i 1)'
    Call ${P}PT_RedrawNow

    ; ✓ 失败分支必须以 Abort 结束（内核停在整理按钮之前）：leave 回调正常返回后，内核会按「下一页」
    ;   整理主窗口——按 id 把关闭键的文字改成「取消」、重新显示「上一步」——之后却不再调用任何页面回调。
    ;   停在本页后关闭键仍走 IDCANCEL 通道，内核见安装已中止，以退出码 2 结束。
    ; ✓ 失败留在本页时必须重建 PT_ChromeTick：此处安装段已结束，不会再与段线程并发调 System::Call（禁则依据见 PT_InstShow）
    ${NSD_KillTimer} ${P}PT_ChromeTick
    ${NSD_CreateTimer} ${P}PT_ChromeTick 15
    ; ✓ 悬停轮询必须一并重挂（节拍与 _PT_MainButton 处 60ms 同口径）：失败页 × 已解禁、链接在场，
    ;   不重挂则可点控件永远箭头——胶囊分支靠 hBtnBmp 已作废自动缺席，不会给死胶囊假手型
    ${NSD_KillTimer} ${P}PT_BtnHoverTimer
    ${NSD_CreateTimer} ${P}PT_BtnHoverTimer 60
    ; ✓ 先切 SetDetailsPrint textonly
    ;   依据：出错原因安装段已记进详情列表一遍，这里的 Abort 再写一遍就是重复。
    ;   Abort 不带消息：它只写进已隐藏的状态行，出错原因已由第 5 行给出。
    SetDetailsPrint textonly
    Abort
  FunctionEnd

  ; onUserAbort 的前置回调（MUI 在首个 MUI_LANGUAGE 展开时生成 .onUserAbort / un.onUserAbort 并读取函数名）。
  ; ✓ 进度期间一律 Abort：内核据此撤回中止，安装段从中止点继续执行。
  ;   依据：Esc / Alt+F4 / 任务栏「关闭窗口」不经过叉号，仍会送到内核；实测本回调 Abort 后安装段继续跑完。
  ; ✓ 其余页面正常返回 = 允许退出（内核自行以退出码 1 结束向导），不弹确认。
  ; ✗ 不得在本回调里调 Quit：它投递的 WM_QUIT 会被 nsDialogs::Show 的消息循环取走，
  ;   向导不结束（关闭键失效）。
  Function ${P}PT_OnUserAbort
    ${If} $PT_Installing = 1
      Abort
    ${EndIf}
  FunctionEnd

  !if "${P}" != ""
  ; 卸载页第 6 行：「删除应用程序数据」选项，整体居中。输入 $9 = 1 可操作 / 0 置灰锁定
  ; ✓ 默认不勾：删除用户数据必须由用户主动选择（与模板确认页口径一致）。
  Function un.PT_BuildDataOption
    ${PT_Px} ${PT_Y_ROW6} $R2
    ${PT_Px} ${PT_H_ROW6} $R3
    ${UN_FitWidth} $PT_FontSub "$(deleteAppData)" 150 20 $R4
    ${PT_CenterX} $R4 $R7
    ${NSD_CreateCheckBox} $R7 $R2 $R4 $R3 "$(deleteAppData)"
    Pop $PT_DataChk
    SendMessage $PT_DataChk ${WM_SETFONT} $PT_FontSub 1
    SetCtlColors $PT_DataChk ${PT_ColorText} transparent
    ${If} $PT_DataState = 1
      ${NSD_Check} $PT_DataChk
    ${EndIf}
    ${If} $9 = 0
      EnableWindow $PT_DataChk 0
    ${EndIf}
  FunctionEnd
  !endif
!macroend

!insertmacro PT_DEFINE_UI "" "PT_"
!insertmacro PT_DEFINE_UI "un." "UN_"

; ── 段内兜底：运行中的程序直接结束 ─────────────────────────────────────────────────────────────
; 由安装段 / 卸载段开头调用。参数 P = 函数前缀（"" 安装器 / "un." 卸载器）。
; 交互路径在点按钮时已经结束过进程，这里兜住被动、静默、升级三种路径。
; ✓ 结束失败必须中止：带着运行中的进程覆盖可执行文件会失败
; ✗ 不得弹确认框：非静默模式下段内 Abort 不弹框，本页的 leave 回调会把它接成失败态
!macro PT_ENSURE_NOT_RUNNING P
  Call ${P}PT_IsAppRunning
  ${If} $0 = 1
    Call ${P}PT_KillApp
    ${If} $0 = 1
      Abort "$(PT_KillFailed)"
    ${EndIf}
  ${EndIf}
!macroend

; ── 旧安装检测（仅安装器） ──────────────────────────────────────────────────────────────────
; ✓ 欢迎页按钮文案与升级前卸载共用同一份检测结果。
; ✗ 两处不得各写一份。
; 结果：$PT_IsUpgrade / $PT_VerCmp(1 升级 0 同版 -1 降级 2 无旧版) / $PT_OldVersion / $WixMode / $PT_WixKey
Function PT_DetectPrevious
  StrCpy $PT_IsUpgrade 0
  StrCpy $PT_VerCmp 2
  StrCpy $PT_OldVersion ""
  StrCpy $WixMode 0
  StrCpy $PT_WixKey ""

  ; 旧版 WiX(MSI) 安装：注册表用 GUID 键，只能按 DisplayName + Publisher 匹配
  StrCpy $0 0
  pt_wix_loop:
    EnumRegKey $1 HKLM "SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall" $0
    StrCmp $1 "" pt_wix_done
    IntOp $0 $0 + 1
    ReadRegStr $R0 HKLM "SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\$1" "DisplayName"
    ReadRegStr $R1 HKLM "SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\$1" "Publisher"
    StrCmp "$R0$R1" "${PRODUCTNAME}${MANUFACTURER}" 0 pt_wix_loop
    ReadRegStr $R0 HKLM "SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\$1" "UninstallString"
    ${StrCase} $R1 $R0 "L"
    ${StrLoc} $R0 $R1 "msiexec" ">"
    StrCmp $R0 0 0 pt_wix_done
    StrCpy $WixMode 1
    StrCpy $PT_WixKey "SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\$1"
    StrCpy $PT_IsUpgrade 1
    StrCpy $PT_OldVersion "$(PT_UnknownVer)"
    StrCpy $PT_VerCmp 1
    Return
  pt_wix_done:

  ReadRegStr $R0 SHCTX "${UNINSTKEY}" ""
  ReadRegStr $R1 SHCTX "${UNINSTKEY}" "UninstallString"
  ${If} "$R0$R1" == ""
    Return
  ${EndIf}
  StrCpy $PT_IsUpgrade 1
  ReadRegStr $PT_OldVersion SHCTX "${UNINSTKEY}" "DisplayVersion"
  ${If} $PT_OldVersion == ""
    StrCpy $PT_OldVersion "$(PT_UnknownVer)"
  ${EndIf}
  nsis_tauri_utils::SemverCompare "${VERSION}" $PT_OldVersion
  Pop $PT_VerCmp
FunctionEnd


; 升级前移除旧版：由安装段的 PREINSTALL 钩子调用。
; ✓ 同版本重装不卸载，与原「添加/重新安装组件」口径一致。
; ✓ 旧版卸载失败不得中止：沿用覆盖安装。
Function PT_RemovePrevious
  Call PT_DetectPrevious
  ${If} $PT_IsUpgrade = 0
    Return
  ${EndIf}
  ${If} $WixMode <> 1
  ${AndIf} $PT_VerCmp = 0
    Return
  ${EndIf}

  ${PT_SetStage} PT_StgRemoveOld
  Call PT_RedrawNow

  ${If} $WixMode = 1
    ReadRegStr $R1 HKLM "$PT_WixKey" "UninstallString"
    ExecWait '$R1 /quiet /norestart' $0
    Return
  ${EndIf}

  ReadRegStr $4 SHCTX "${MANUPRODUCTKEY}" ""
  ReadRegStr $R1 SHCTX "${UNINSTKEY}" "UninstallString"
  ; /S：静默卸载不弹向导；_?= 让卸载器原地运行，ExecWait 才等得到它结束
  ; ✓ 必须带 /UPDATE：这是「先卸后装」链，旧卸载器不得删 Run 键 / 桌面快捷方式——本安装器随后重建，
  ;   删了再建之间若用户勾掉「创建快捷方式」就是静默丢入口；卸载器侧解析与守护见 installer.nsi 的 UpdateMode
  StrCpy $R1 "$R1 /S _?=$4 /UPDATE"
  ClearErrors
  ExecWait '$R1' $0
  ${If} ${Errors}
  ${OrIf} $0 <> 0
    DetailPrint "previous uninstaller returned $0, installing in place"
  ${EndIf}
  Sleep 300
FunctionEnd

; ── 欢迎页（仅安装器） ──────────────────────────────────────────────────────────────────────
; 第 6 行：路径 + 「更改」链接。输入 $9 = 1 链接可点 / 2 链接置灰锁定；路径标签句柄存 $PT_hLoc，链接存 $PT_hChange
; ✓ 安装页必须带着置灰的链接一起建：
;   依据：整行按「路径 + 链接」的总宽居中，少建链接会让路径在开始安装的那一刻横移。
; ✗ 进度期间不得留一个点得动的入口：开始安装后再改路径不会生效。
; 按实测墨迹宽重排「路径 + 更改」并整体居中：左缘 x = (ClientW - 路径宽 - 链接宽)/2，路径 SS_LEFT 紧贴链接框
; ✓ 居中必须按实测文本宽而非定宽框名义宽：写死 420 框右对齐时可见灰字随路径长度漂移（实测偏右 +44 物理像素）
Function PT_CenterLocationRow
  StrCpy $9 $PT_FontSmall
  StrCpy $8 "$(PT_InstallTo) $INSTDIR"
  Call PT_TextWidth
  IntOp $PT_locPathW $R0 + 2
  ${PT_Px} 340 $PT_locCap
  ${If} $PT_locPathW > $PT_locCap
    StrCpy $PT_locPathW $PT_locCap
  ${EndIf}
  ${PT_FitWidth} $PT_FontSmall "$(PT_Change)" 46 4 $PT_locLinkW
  ${PT_Px} ${PT_Y_ROW6} $PT_locY
  ${PT_Px} ${PT_H_ROW6} $PT_locH
  IntOp $PT_locX $PT_ClientW - $PT_locPathW
  IntOp $PT_locX $PT_locX - $PT_locLinkW
  IntOp $PT_locX $PT_locX / 2
  IntOp $PT_locLinkX $PT_locX + $PT_locPathW
  System::Call 'user32::MoveWindow(p $PT_hLoc, i $PT_locX, i $PT_locY, i $PT_locPathW, i $PT_locH, i 1) i .'
  System::Call 'user32::MoveWindow(p $PT_hChange, i $PT_locLinkX, i $PT_locY, i $PT_locLinkW, i $PT_locH, i 1) i .'
FunctionEnd

Function PT_BuildLocation
  StrCpy $R5 $9
  ${PT_Px} ${PT_Y_ROW6} $R2
  ${PT_Px} ${PT_H_ROW6} $R3
  ${PT_Px} 340 $R4
  ${NSD_CreateLabel} 0 $R2 $R4 $R3 "$(PT_InstallTo) $INSTDIR"
  Pop $PT_hLoc
  ${NSD_AddStyle} $PT_hLoc ${SS_LEFT}|${SS_CENTERIMAGE}|${SS_PATHELLIPSIS}
  ; ✓ 底色取页面同色实底：透明底 Static 改文字不擦旧字（与提示行、阶段文字同一判据），✗ 不得用 transparent
  SetCtlColors $PT_hLoc ${PT_ColorFaint} ${PT_ColorBg}
  SendMessage $PT_hLoc ${WM_SETFONT} $PT_FontSmall 1
  StrCpy $R7 0
  ${PT_Px} 46 $R4
  StrCpy $9 "$(PT_Change)"
  !insertmacro _PT_Link PT_OnChangeDir $PT_FontLinkSmall
  StrCpy $PT_hChange $R8
  ${If} $R5 = 2
    EnableWindow $PT_hChange 0
    SetCtlColors $PT_hChange ${PT_ColorDisabled} transparent
  ${EndIf}
  Call PT_CenterLocationRow
FunctionEnd

Function PT_WelcomeCreate
  ${If} $PassiveMode = 1
    Abort
  ${EndIf}

  Call PT_HideChrome
  Call PT_OpenDialog
  Call PT_DetectPrevious

  StrCpy $PT_TitleText "${PT_DisplayName}"
  StrCpy $PT_SubText "$(PT_Tagline)"
  StrCpy $PT_ProgVerb "$(PT_StgInstall)"
  StrCpy $PT_FailTitle "$(PT_StgFailed)"
  StrCpy $PT_FailText "$(PT_InstallFailed)"
  Call PT_BuildHeader

  ; 主按钮：无旧版「安装」，有旧版按 $PT_VerCmp 分「降级」（-1）与「升级」（其余）；胶囊动词与之同口径。
  ; 协议位先置为已同意：下方协议行默认勾选，而按钮位图在创建时就按协议位取色
  StrCpy $PT_AgreeState 1
  StrCpy $9 "$(PT_Install)"
  ${If} $PT_IsUpgrade = 1
    ${If} $PT_VerCmp = -1
      StrCpy $9 "$(PT_Downgrade)"
      StrCpy $PT_ProgVerb "$(PT_StgDowngrade)"
    ${Else}
      StrCpy $9 "$(PT_Update)"
      StrCpy $PT_ProgVerb "$(PT_StgUpdate)"
    ${EndIf}
  ${EndIf}
  !insertmacro _PT_MainButton "" PT_OnInstall

  ; 第 5 行：协议行（勾选 + 两个链接 + 「与」），整体居中；各段宽度经 PT_FitWidth 取，行宽随之求和
  ${PT_Px} ${PT_Y_ROW5} $R2
  ${PT_Px} ${PT_H_ROW5} $R3
  ${PT_FitWidth} $PT_FontSub "$(PT_Agree)" 62 20 $R4
  StrCpy $R5 $R4
  ${PT_FitWidth} $PT_FontSub "$(PT_License)" 72 4 $R0
  IntOp $R5 $R5 + $R0
  ${PT_FitWidth} $PT_FontSub "$(PT_And)" 30 0 $R0
  IntOp $R5 $R5 + $R0
  ${PT_FitWidth} $PT_FontSub "$(PT_Privacy)" 86 4 $R0
  IntOp $R5 $R5 + $R0
  ${PT_CenterX} $R5 $R7
  ${NSD_CreateCheckBox} $R7 $R2 $R4 $R3 "$(PT_Agree)"
  Pop $PT_AgreeChk
  SendMessage $PT_AgreeChk ${WM_SETFONT} $PT_FontSub 1
  SetCtlColors $PT_AgreeChk ${PT_ColorText} transparent
  ${NSD_Check} $PT_AgreeChk
  StrCpy $PT_AgreeState 1
  ${NSD_OnClick} $PT_AgreeChk PT_OnAgreeToggle

  IntOp $R7 $R7 + $R4
  ${PT_FitWidth} $PT_FontSub "$(PT_License)" 72 4 $R4
  StrCpy $9 "$(PT_License)"
  !insertmacro _PT_Link PT_OnLicense $PT_FontLink
  StrCpy $PT_hLic $R8

  IntOp $R7 $R7 + $R4
  ${PT_FitWidth} $PT_FontSub "$(PT_And)" 30 0 $R4
  StrCpy $9 "$(PT_And)"
  StrCpy $8 ${PT_Y_ROW5}
  StrCpy $7 ${PT_H_ROW5}
  StrCpy $6 $PT_FontSub
  StrCpy $5 "${PT_ColorText}"
  Push $R7
  ${PT_Px} $8 $R2
  ${PT_Px} $7 $R3
  Pop $R7
  ${NSD_CreateLabel} $R7 $R2 $R4 $R3 $9
  Pop $R8
  ${NSD_AddStyle} $R8 ${SS_CENTER}|${SS_CENTERIMAGE}
  SetCtlColors $R8 ${PT_ColorText} transparent
  SendMessage $R8 ${WM_SETFONT} $PT_FontSub 1

  IntOp $R7 $R7 + $R4
  ${PT_FitWidth} $PT_FontSub "$(PT_Privacy)" 86 4 $R4
  StrCpy $9 "$(PT_Privacy)"
  !insertmacro _PT_Link PT_OnPrivacy $PT_FontLink
  StrCpy $PT_hPriv $R8

  StrCpy $9 1
  Call PT_BuildLocation

  nsDialogs::Show
FunctionEnd

Function PT_OnAgreeToggle
  StrCpy $PT_AgreeState 0
  ${NSD_GetState} $PT_AgreeChk $0
  ${If} $0 = ${BST_CHECKED}
    StrCpy $PT_AgreeState 1
  ${EndIf}
  Call PT_BtnRefresh
FunctionEnd

; 「更改」= 行内编辑：隐藏展示行，原位建「编辑框 + 浏览 + 取消」，编辑框预填当前 $INSTDIR。
; ✓ 控件必须直接建在最终居中坐标：✗ 不得先建在别处再 MoveWindow（实测会闪一帧错位、且首帧偏左）。
; ✓ 先量宽再算坐标：PT_TextWidth 经 System::Call 冲 $R1-$R9/$1-$9，量宽与建控件之间不得依赖寄存器。
; ✓ 编辑框样式取单行 + 自动横滚 = 0x54000080（WS_CHILD|WS_VISIBLE|WS_TABSTOP|ES_AUTOHSCROLL）：
;   ✗ 不得含 ES_MULTILINE(0x4)（长路径换行、看不到尾部）与 ES_UPPERCASE(0x8)（「路径全大写」的根因，
;   0x5400000C 低位 0xC=MULTILINE|UPPERCASE）。
; ✓ Enter 的提交点在页 LEAVE（PT_WelcomeLeave），不指望编辑框拦键：单行 EDIT 把 Enter 直接发成
;   对话框默认按钮 IDOK，那正是内核翻页通道——闸门做在 leave 侧才盖得住全部旁路。
; 提交入口改为「失焦自动确认」（见 PT_ChromeTick），故不再有「确定」链接。
Function PT_OnChangeDir
  ${If} $PT_hLocEdit <> ""
    Return
  ${EndIf}
  ShowWindow $PT_hLoc 0
  ShowWindow $PT_hChange 0
  ; 编辑态开始时清掉旧提示：✗ 不得让上一次的红字挂在本次编辑上
  StrCpy $9 ""
  Call PT_SetNote

  ; ① 量宽（结果全落命名 Var，扛住 PT_TextWidth 的寄存器破坏）
  ${PT_Px} ${PT_Y_ROW6} $PT_LayY
  ${PT_Px} ${PT_H_ROW6} $PT_LayH
  ${PT_Px} 300 $PT_LayWE
  ${PT_Px} 4 $PT_LayPad
  ${PT_Px} 12 $PT_LayGap
  StrCpy $9 "$PT_FontLinkSmall"
  StrCpy $8 "$(PT_Browse)"
  Call PT_TextWidth
  StrCpy $PT_LayWB $R0
  IntOp $PT_LayWB $PT_LayWB + $PT_LayPad
  StrCpy $9 "$PT_FontLinkSmall"
  StrCpy $8 "$(PT_LocCancel)"
  Call PT_TextWidth
  StrCpy $PT_LayWC $R0
  IntOp $PT_LayWC $PT_LayWC + $PT_LayPad

  ; ② 总宽居中 → 三段 x（编辑框 / 浏览 / 取消，间隙 12）
  IntOp $R6 $PT_LayWE + $PT_LayGap
  IntOp $R6 $R6 + $PT_LayWB
  IntOp $R6 $R6 + $PT_LayGap
  IntOp $R6 $R6 + $PT_LayWC
  ${PT_CenterX} $R6 $R7
  StrCpy $PT_LayX0 $R7
  IntOp $R7 $R7 + $PT_LayWE
  IntOp $R7 $R7 + $PT_LayGap
  StrCpy $PT_LayX1 $R7
  IntOp $R7 $R7 + $PT_LayWB
  IntOp $R7 $R7 + $PT_LayGap
  StrCpy $PT_LayX2 $R7

  ; ③ 直接落最终坐标建控件
  ; ✓ CreateControl 无 parent 参数（签名 = class style exstyle x y w h text，控件自动挂当前 nsDialogs 页）；
  ;   ✗ 不得把 $PT_Dialog 塞进参数列——会把 x 顶成句柄值、整体错位到屏幕外（实测编辑框 x=26214 消失）
  nsDialogs::CreateControl EDIT 0x54000080 0x200 $PT_LayX0 $PT_LayY $PT_LayWE $PT_LayH ""
  Pop $PT_hLocEdit
  ${NSD_SetText} $PT_hLocEdit "$INSTDIR"
  SendMessage $PT_hLocEdit ${WM_SETFONT} $PT_FontSmall 1
  ; 底色必须不透明：编辑框自绘背景，透明底会透出页面底色导致文字残影
  SetCtlColors $PT_hLocEdit ${PT_ColorText} 0xFFFFFF

  StrCpy $7 0
  StrCpy $9 "$(PT_Browse)"
  StrCpy $R7 $PT_LayX1
  StrCpy $R4 $PT_LayWB
  StrCpy $R2 $PT_LayY
  StrCpy $R3 $PT_LayH
  !insertmacro _PT_Link PT_OnBrowseDir $PT_FontLinkSmall
  StrCpy $PT_hBrowse $R8
  StrCpy $7 0
  StrCpy $9 "$(PT_LocCancel)"
  StrCpy $R7 $PT_LayX2
  StrCpy $R4 $PT_LayWC
  StrCpy $R2 $PT_LayY
  StrCpy $R3 $PT_LayH
  !insertmacro _PT_Link PT_OnLocCancel $PT_FontLinkSmall
  StrCpy $PT_hLocCancel $R8

  StrCpy $PT_LayHadFocus 0
  System::Call 'user32::SetFocus(p $PT_hLocEdit)'
  ; EM_SETSEL(0,-1)：全选现值，直接打字即整体替换
  SendMessage $PT_hLocEdit 0xB1 0 -1
FunctionEnd

; 收起编辑行、恢复展示行。✗ 不写 $INSTDIR——提交与放弃都走这里，写值由调用方负责
Function PT_LocEditEnd
  ${If} $PT_hLocEdit == ""
    Return
  ${EndIf}
  System::Call 'user32::DestroyWindow(p $PT_hLocEdit) i .R0'
  StrCpy $PT_hLocEdit ""
  System::Call 'user32::DestroyWindow(p $PT_hBrowse) i .R0'
  StrCpy $PT_hBrowse ""
  System::Call 'user32::DestroyWindow(p $PT_hLocCancel) i .R0'
  StrCpy $PT_hLocCancel ""
  ShowWindow $PT_hLoc 1
  ShowWindow $PT_hChange 1
  ; 展示行文字随 $INSTDIR 重建：✗ 不得只靠创建时的初值（改路径后标签会停在旧值）
  ; ✓ 展示行文字恒取 $INSTDIR，✗ 不得取编辑框串：提交后 $INSTDIR 才是权威值，编辑框可能含未提交的临时文本
  ${NSD_SetText} $PT_hLoc "$(PT_InstallTo) $INSTDIR"
  Call PT_CenterLocationRow
FunctionEnd

; 读编辑框文本到 $9：✗ 不得用 SendMessage WM_GETTEXT 直写变量
;   依据：实测 NSIS 只把指针串写进变量，且它按 512 字符越界覆写变量的窄缓冲，
;   紧随其后的 nsDialogs::SelectFolderDialog 必崩（最小样本复现，退出码 0xC000041D）
; ✓ 缓冲与两处 count 全部取自 PT_EDITCAP / PT_EDITBYTES（单一口径与判据见其定义处）
Function PT_ReadEditOut
  System::Call 'kernel32::LocalAlloc(i 0, i ${PT_EDITBYTES}) p .r0'
  StrCpy $PT_EdBuf $0
  System::Call 'user32::SendMessageW(p $PT_hLocEdit, i 0x000D, i ${PT_EDITCAP}, p $PT_EdBuf) i .r0'
  System::Call 'kernel32::lstrcpynW(t .r9, p $PT_EdBuf, i ${PT_EDITCAP}) i .r0'
  System::Call 'kernel32::LocalFree(p $PT_EdBuf) i .r0'
  StrCpy $PT_EdBuf ""
FunctionEnd

; 提交编辑框：$0 = 1 已写入 $INSTDIR（或本就无编辑态）/ 0 路径无效（编辑行保持打开）
; ✓ 校验只认「盘符绝对路径」：第 2 字符必须是冒号且总长 ≥3，相对路径与 UNC 一律拒绝
;   依据：内核 File 以 $INSTDIR 为根，相对路径会落到安装器自身目录（实测同文本在 --real 腿写出错位）
Function PT_LocCommit
  ${If} $PT_hLocEdit == ""
    StrCpy $0 1
    Return
  ${EndIf}
  Call PT_ReadEditOut
  StrCpy $1 $9
  ; ✓ 先规范化再校验：剥尾部 \ / 与空格，光杆盘符回补成根目录。
  ;   依据：尾分隔符让拼接出 C:\foo\\uninstall.exe、注册表 InstallLocation 带引号尾斜杠；
  ;   裸 "C:" 剥不成根 ⇒ 回补 "C:\"，否则装到当前目录下的相对 \ 路径
  pt_lc_trim:
    StrCpy $3 $1 1 -1
    ${If} $3 == "\\"
    ${OrIf} $3 == "/"
    ${OrIf} $3 == " "
      StrCpy $1 $1 -1
      Goto pt_lc_trim
    ${EndIf}
    StrCpy $3 $1 1 1
    ${If} $3 == ":"
      StrCpy $1 "$1\\"
    ${EndIf}
  ; ✓ 含引号一律判非法：Windows 目录名字法禁 "（NTFS），放行只会把引号带进带引号的
  ;   UninstallString / 注册表值破坏引号结构，拒绝比清洗便宜
  StrCpy $4 0
  pt_lc_scan:
    StrCpy $3 $1 1 $4
    ${If} $3 == ""
      Goto pt_lc_check
    ${EndIf}
    ${If} $3 == '"'
      Goto pt_lc_bad
    ${EndIf}
    IntOp $4 $4 + 1
    Goto pt_lc_scan
  pt_lc_check:
    StrLen $2 $1
    StrCpy $3 $1 1 1
    ${If} $2 < 3
    ${OrIf} $3 != ":"
      Goto pt_lc_bad
    ${EndIf}
  StrCpy $INSTDIR $1
  Call PT_LocEditEnd
  StrCpy $9 ""
  Call PT_SetNote
  StrCpy $0 1
  Return
  pt_lc_bad:
  StrCpy $0 0
  StrCpy $9 "$(PT_LocBad)"
  Call PT_SetNote
FunctionEnd

; ── 「浏览」：纯脚本 IFileOpenDialog 现代框 ──────────────────────────────
; 现代框（Vista+ 通用项对话框）天生带可见可输入的「文件夹:」路径框，直接满足「弹窗内看路径 +
;   手输路径」，✗ 不得再退回 nsDialogs 旧式树 + 助手实例跨进程显形那套（已退役）。
; ✓ 全程用 System 插件手工搭 COM vtable 调用，✗ 不引第三方二进制插件；✗ 不得让「浏览」点了没反应。
; ✓ CoInitialize / CoCreateInstance / SetOptions / Show 任一步失败即降级旧 nsDialogs 腿；
;   SetTitle / SetFolder 属外观性调用，失败仅落对话框默认标题 / 默认位置，✗ 不得因它们降级。
; ✓ 接口指针跨 System::Call 必须放命名 Var（System 破坏 $0-$9），捕获先落寄存器再 StrCpy 转存。
; IFileOpenDialog 的 CLSID/IID 与 IShellItem 的 IID
!define PT_CLSID_FOD "{DC1C5A9C-E88A-4DDE-A5A1-60F82A20AEF7}"
!define PT_IID_FOD   "{d57c7288-d4ad-4768-be02-9d969532d960}"
!define PT_IID_SI    "{43826d1e-e718-42ee-bc55-a1e261c37bfe}"
; IFileOpenDialog : IFileDialog : IModalWindow : IUnknown 的 vtable 槽（0 基）
!define PT_IFD_Release    2
!define PT_IFD_Show       3
!define PT_IFD_SetOptions 9
!define PT_IFD_SetFolder  12
!define PT_IFD_SetTitle   17
!define PT_IFD_GetResult  20
; IShellItem : IUnknown：GetDisplayName 在槽 5
!define PT_SI_Release        2
!define PT_SI_GetDisplayName 5
; FOS_PICKFOLDERS(0x20)|FOS_FORCEFILESYSTEM(0x40)；SIGDN_FILESYSPATH
!define PT_FOS_FOLDER 0x60
!define PT_SIGDN_PATH 0x80058000

Function PT_OnBrowseDir
  ${If} $PT_hLocEdit == ""
    Return
  ${EndIf}
  ; ✓ 弹窗期间挂起 PT_ChromeTick：现代框的模态循环仍派发页面 WM_TIMER，不挂起则拖动弹窗会
  ;   连带拖动安装窗（实测），且编辑框失焦会被误判成「提交」。收尾统一在 pt_browse_close 复位。
  StrCpy $PT_BrowseBusy 1
  ; ✓ 进模态前把类光标冻结回箭头：此刻轮询即将被上面的 BrowseBusy 门槛停摆，
  ;   若停在手型，弹窗里的 shell 同类控件（STATIC/BUTTON 类副本全进程共享）会一路手型到框关
  ${If} $PT_LinkHover = 1
    StrCpy $PT_LinkHover 0
    StrCpy $9 0
    Call PT_LinkCursor
  ${EndIf}
  Call PT_ReadEditOut
  StrCpy $PT_BrowsePath $9
  ; ✓ 含引号即弃整串、落对话框默认位置：System::Call 参数按 " 收尾，带引号路径会把
  ;   SHCreateItemFromParsingName 的实参错位（与提交链 pt_lc_scan「含引号一律判非法」同一口径，
  ;   此处读的是未提交的编辑框原文，提交链挡不住它）
  StrCpy $4 0
  pt_browse_qscan:
    StrCpy $3 $PT_BrowsePath 1 $4
    ${If} $3 == ""
      Goto pt_browse_qdone
    ${EndIf}
    ${If} $3 == '"'
      StrCpy $PT_BrowsePath ""
      Goto pt_browse_qdone
    ${EndIf}
    IntOp $4 $4 + 1
    Goto pt_browse_qscan
  pt_browse_qdone:
  StrCpy $PT_CoOwned 0

  System::Call 'ole32::CoInitialize(p 0) i .r0'
  ${If} $0 < 0
    Goto pt_browse_fallback
  ${EndIf}
  StrCpy $PT_CoOwned 1

  System::Call 'ole32::CoCreateInstance(g "${PT_CLSID_FOD}", p 0, i 1, g "${PT_IID_FOD}", *p .r1) i .r0'
  ${If} $0 <> 0
    Goto pt_browse_fallback
  ${EndIf}
  StrCpy $PT_IFD $1

  ; SetOptions(FOS_PICKFOLDERS|FOS_FORCEFILESYSTEM)：只要文件夹且限文件系统路径
  ; ✓ 失败必须降级：选项没设上的对话框是文件选择框，回填文件路径当安装目录即缺陷
  StrCpy $0 "$PT_IFD"
  System::Call '$0->${PT_IFD_SetOptions}(i ${PT_FOS_FOLDER}) i .r0'
  ${If} $0 <> 0
    Goto pt_browse_fallback
  ${EndIf}
  ; SetTitle 复用「安装位置」语言包文案；失败保持对话框默认标题，不判返回值（判据见节头）
  StrCpy $0 "$PT_IFD"
  System::Call '$0->${PT_IFD_SetTitle}(w "$(PT_InstallTo)") i .r0'
  ; SetFolder：预定位当前路径；路径非法/空则跳过，失败落系统默认位置，不判返回值（判据见节头）
  ${If} $PT_BrowsePath != ""
    System::Call 'shell32::SHCreateItemFromParsingName(w "$PT_BrowsePath", p 0, g "${PT_IID_SI}", *p .r1) i .r0'
    ${If} $0 = 0
      StrCpy $PT_SI $1
      StrCpy $0 "$PT_IFD"
      System::Call '$0->${PT_IFD_SetFolder}(p r1) i .r0'
      StrCpy $0 "$PT_SI"
      System::Call '$0->${PT_SI_Release}()'
      StrCpy $PT_SI ""
    ${EndIf}
  ${EndIf}

  ; Show(主窗) 模态弹出；取消/失败返回非 S_OK，走收尾不回填
  StrCpy $0 "$PT_IFD"
  System::Call '$0->${PT_IFD_Show}(p $HWNDPARENT) i .r0'
  ${If} $0 <> 0
    Goto pt_browse_close
  ${EndIf}

  ; GetResult → IShellItem → GetDisplayName(SIGDN_FILESYSPATH) → PWSTR → NSIS 串
  StrCpy $0 "$PT_IFD"
  System::Call '$0->${PT_IFD_GetResult}(*p .r1) i .r0'
  ${If} $0 <> 0
    Goto pt_browse_close
  ${EndIf}
  StrCpy $PT_SI $1
  StrCpy $0 "$PT_SI"
  System::Call '$0->${PT_SI_GetDisplayName}(i ${PT_SIGDN_PATH}, *p .r1) i .r0'
  ${If} $0 <> 0
    StrCpy $0 "$PT_SI"
    System::Call '$0->${PT_SI_Release}()'
    StrCpy $PT_SI ""
    Goto pt_browse_close
  ${EndIf}
  ; $1 = COM 分配的 PWSTR，取串后必须 CoTaskMemFree
  System::Call '*$1(&w${NSIS_MAX_STRLEN} .r2)'
  System::Call 'ole32::CoTaskMemFree(p r1)'
  StrCpy $0 "$PT_SI"
  System::Call '$0->${PT_SI_Release}()'
  StrCpy $PT_SI ""
  SendMessage $PT_hLocEdit ${WM_SETTEXT} 0 STR:$2
  Goto pt_browse_close

pt_browse_fallback:
  ; COM 不可用时的降级：旧式 nsDialogs 目录树（无现代路径框，但可选目录）
  nsDialogs::SelectFolderDialog "$(PT_InstallTo)" "$PT_BrowsePath"
  Pop $1
  ${If} $1 == "error"
    Goto pt_browse_close
  ${EndIf}
  ; ✓ 回填前必须是真实目录：旧框文本非法时 shell 也可能带残留串关闭，✗ 不得直接回填垃圾。
  ;   目录位必须判：GetFileAttributesW 对不存在的 PATH 返 -1，但 -1 & 0x10 = 0x10 ——
  ;   ✗ 只判目录位会把无效路径放行，先排 -1 再看 FILE_ATTRIBUTE_DIRECTORY(0x10)
  System::Call 'kernel32::GetFileAttributesW(t r1) i .r2'
  ${If} $2 <> -1
    IntOp $3 $2 & 0x10
    ${If} $3 = 0x10
      SendMessage $PT_hLocEdit ${WM_SETTEXT} 0 STR:$1
    ${EndIf}
  ${EndIf}

pt_browse_close:
  ${If} $PT_IFD != ""
    StrCpy $0 "$PT_IFD"
    System::Call '$0->${PT_IFD_Release}()'
    StrCpy $PT_IFD ""
  ${EndIf}
  ${If} $PT_CoOwned = 1
    System::Call 'ole32::CoUninitialize()'
    StrCpy $PT_CoOwned 0
  ${EndIf}
  ; 弹窗关闭后把焦点交还编辑框，失焦自动确认的 hadFocus 闩锁据此重新起算
  ${If} $PT_hLocEdit != ""
    System::Call 'user32::SetFocus(p $PT_hLocEdit)'
  ${EndIf}
  StrCpy $PT_BrowseBusy 0
FunctionEnd

Function PT_OnLocCancel
  Call PT_LocEditEnd
  StrCpy $9 ""
  Call PT_SetNote
FunctionEnd

Function PT_OnLicense
  ExecShell "open" "${PT_URL_LICENSE}"
FunctionEnd

Function PT_OnPrivacy
  ExecShell "open" "${PT_URL_PRIVACY}"
FunctionEnd

; 欢迎页 LEAVE：✓ 主按钮是唯一合法出口，未放行的 IDOK 一律 Abort 拦下。
;   依据：单行 EDIT 把 Enter 直接发成对话框默认按钮 IDOK，不经 PT_OnInstall 就绕过
;   提交 / 协议 / 强杀 / 降级全部闸门，静默开装旧 $INSTDIR——界面与行为脱钩。
;   编辑态开着先提交再拦：Enter 等于「确认这条路径」，但发起安装必须落回按钮。
Function PT_WelcomeLeave
  ${If} $PassiveMode = 1
    Return
  ${EndIf}
  ${If} ${Silent}
    Return
  ${EndIf}
  ${If} $PT_hLocEdit <> ""
    Call PT_LocCommit
  ${EndIf}
  ${If} $PT_Ready <> 1
    Abort
  ${EndIf}
  Call PT_PageLeave
FunctionEnd

; 「安装 / 升级 / 降级」：全部检查通过后结束运行中的程序，发 IDOK 离开本页，安装段在下一页执行。
; ✓ 运行中的程序必须在进入安装段前结束
;   依据：安装段开头还有一道 PT_ENSURE_NOT_RUNNING，在那里失败只会中止安装，页面给不出原因。
; ✓ 结束失败只在本页提示行写红字、页面原地不动：关掉程序后再点一次即可
; ✗ 不得弹窗
Function PT_OnInstall
  StrCpy $9 ""
  Call PT_SetNote

  ; 编辑行开着就必须先提交：✗ 不得带着未提交的编辑进安装段（输入被静默丢弃即界面与行为脱钩）
  Call PT_LocCommit
  ${If} $0 = 0
    StrCpy $9 "$(PT_LocBad)"
    Call PT_SetNote
    Return
  ${EndIf}

  ${If} $PT_AgreeState <> 1
    StrCpy $9 "$(PT_NeedAgree)"
    Call PT_SetNote
    Return
  ${EndIf}

  !if "${ALLOWDOWNGRADES}" == "false"
    ${If} $PT_VerCmp = -1
      StrCpy $9 "$(PT_NewerInstalled)"
      Call PT_SetNote
      Return
    ${EndIf}
  !endif

  Call PT_IsAppRunning
  ${If} $0 = 1
    Call PT_KillApp
    ${If} $0 = 1
      StrCpy $9 "$(PT_KillFailed)"
      Call PT_SetNote
      Return
    ${EndIf}
  ${EndIf}

  ; 全部闸门通过：置放行标志再发 IDOK，欢迎页 LEAVE 据此放行（顺序 ✗ 不得颠倒）
  StrCpy $PT_Ready 1
  System::Call 'user32::PostMessageW(p $HWNDPARENT, i ${WM_COMMAND}, p 1, p 0)'
FunctionEnd

; ── 完成页（仅安装器） ──────────────────────────────────────────────────────────────────────
Function PT_DoneCreate
  ${If} $PassiveMode = 1
    Abort
  ${EndIf}
  Call PT_HideChrome
  Call PT_OpenDialog
  StrCpy $PT_AgreeState 1

  ; 页头沿用欢迎页的布局，标题与小字换成完成措辞
  StrCpy $PT_TitleText "$(PT_DoneInstall)"
  ${If} $PT_IsUpgrade = 1
  ${AndIf} $PT_VerCmp = 1
    StrCpy $PT_TitleText "$(PT_DoneUpdate)"
  ${EndIf}
  StrCpy $PT_SubText "$(PT_DoneSub)"
  Call PT_BuildHeader

  ; 「完成」按钮：复用主按钮三态逻辑，协议位恒为已同意即无禁用态
  StrCpy $9 "$(PT_Finish)"
  !insertmacro _PT_MainButton "" PT_OnFinish

  ; 第 6 行：两个可选项，整体居中；宽度经 PT_FitWidth 取
  ${PT_Px} ${PT_Y_ROW6} $R2
  ${PT_Px} ${PT_H_ROW6} $R3
  ${PT_FitWidth} $PT_FontSub "$(PT_Desktop)" 150 20 $R4
  StrCpy $R5 $R4
  ${PT_FitWidth} $PT_FontSub "$(PT_Launch)" 136 20 $R0
  IntOp $R5 $R5 + $R0
  ${PT_Px} 24 $R6
  IntOp $R5 $R5 + $R6
  ${PT_CenterX} $R5 $R7
  ${NSD_CreateCheckBox} $R7 $R2 $R4 $R3 "$(PT_Desktop)"
  Pop $PT_DeskChk
  SendMessage $PT_DeskChk ${WM_SETFONT} $PT_FontSub 1
  SetCtlColors $PT_DeskChk ${PT_ColorText} transparent
  ; 桌面快捷方式默认勾选；带 /NS（不建快捷方式）启动时不勾，与模板函数的跳过条件一致
  ${If} $NoShortcutMode <> 1
    ${NSD_Check} $PT_DeskChk
  ${EndIf}

  IntOp $R7 $R7 + $R4
  IntOp $R7 $R7 + $R6
  ${PT_FitWidth} $PT_FontSub "$(PT_Launch)" 136 20 $R4
  ${NSD_CreateCheckBox} $R7 $R2 $R4 $R3 "$(PT_Launch)"
  Pop $PT_LaunchChk
  SendMessage $PT_LaunchChk ${WM_SETFONT} $PT_FontSub 1
  SetCtlColors $PT_LaunchChk ${PT_ColorText} transparent
  ${NSD_Check} $PT_LaunchChk

  nsDialogs::Show
FunctionEnd

; 「完成」：先执行两个可选项，再投递「下一页」交给内核收尾（.onInstSuccess 与退出码 0）。
; ✗ 不得在此调 Quit：其 WM_QUIT 被 nsDialogs::Show 的消息循环取走，向导不会结束。
Function PT_OnFinish
  ${NSD_GetState} $PT_DeskChk $0
  ${If} $0 = ${BST_CHECKED}
    Call "${PT_FN_CREATE_DESKTOP_SHORTCUT}"
  ${EndIf}
  ${NSD_GetState} $PT_LaunchChk $0
  ${If} $0 = ${BST_CHECKED}
    Call "${PT_FN_RUN_APP}"
  ${EndIf}
  System::Call 'user32::PostMessageW(p $HWNDPARENT, i ${WM_COMMAND}, p 1, p 0)'
FunctionEnd

; ── 卸载器页面 ──────────────────────────────────────────────────────────────────────────────
Function un.PT_WelcomeCreate
  ${If} $PassiveMode = 1
    Abort
  ${EndIf}
  Call un.PT_HideChrome
  Call un.PT_OpenDialog
  StrCpy $PT_AgreeState 1

  StrCpy $PT_TitleText "$(PT_UnTitle)"
  StrCpy $PT_SubText "$(PT_UnSub)"
  StrCpy $PT_ProgVerb "$(PT_StgUninstall)"
  StrCpy $PT_FailTitle "$(PT_UnFailed)"
  StrCpy $PT_FailText "$(PT_UnFailedSub)"
  Call un.PT_BuildHeader

  StrCpy $9 "$(PT_Uninstall)"
  !insertmacro _PT_MainButton "un." un.PT_OnUninstall

  StrCpy $PT_DataState 0
  StrCpy $9 1
  Call un.PT_BuildDataOption

  nsDialogs::Show
FunctionEnd

; 卸载欢迎页 LEAVE：同一闸门（判据见 PT_WelcomeLeave）；卸载页无行内编辑，只拦未放行的 IDOK
Function un.PT_WelcomeLeave
  ${If} $PassiveMode = 1
    Return
  ${EndIf}
  ${If} ${Silent}
    Return
  ${EndIf}
  ${If} $PT_Ready <> 1
    Abort
  ${EndIf}
  Call un.PT_PageLeave
FunctionEnd

; 「卸载」：结束运行中的程序，记下数据选项，发 IDOK 进入卸载段
; ✓ 结束失败只在本页提示行写红字、页面原地不动（与安装器同一口径）
; ✗ 不得弹窗
Function un.PT_OnUninstall
  StrCpy $9 ""
  Call un.PT_SetNote

  Call un.PT_IsAppRunning
  ${If} $0 = 1
    Call un.PT_KillApp
    ${If} $0 = 1
      StrCpy $9 "$(PT_KillFailed)"
      Call un.PT_SetNote
      Return
    ${EndIf}
  ${EndIf}
  StrCpy $DeleteAppDataCheckboxState 0
  ${NSD_GetState} $PT_DataChk $DeleteAppDataCheckboxState
  StrCpy $PT_DataState $DeleteAppDataCheckboxState
  ; 全部闸门通过：置放行标志再发 IDOK（判据见 PT_OnInstall）
  StrCpy $PT_Ready 1
  System::Call 'user32::PostMessageW(p $HWNDPARENT, i ${WM_COMMAND}, p 1, p 0)'
FunctionEnd

Function un.PT_DoneCreate
  ${If} $PassiveMode = 1
    Abort
  ${EndIf}
  Call un.PT_HideChrome
  Call un.PT_OpenDialog
  StrCpy $PT_AgreeState 1

  StrCpy $PT_TitleText "$(PT_UnDone)"
  StrCpy $PT_SubText "$(PT_UnDoneSub)"
  Call un.PT_BuildHeader

  StrCpy $9 "$(PT_Finish)"
  !insertmacro _PT_MainButton "un." un.PT_OnUnFinish

  nsDialogs::Show
FunctionEnd

Function un.PT_OnUnFinish
  System::Call 'user32::PostMessageW(p $HWNDPARENT, i ${WM_COMMAND}, p 1, p 0)'
FunctionEnd

; ── 卸载器取语言 ────────────────────────────────────────────────────────────────────────────
; 替代 MUI_UNGETLANGUAGE：原宏在注册表无记录时必进 MUI_LANGDLL_DISPLAY，
; 卸载向导因此每次弹语言框。
; 卸载器与安装器同一规则：语言 = 系统界面语言。安装器没有语言选择，注册表里的值不可能代表用户选择。
; ✓ 只写 $LANGUAGE，回调返回后内核自己再跑一遍 set_language
; （精确 LANGID → 主语言 → 兜底）：匹配规则的唯一实现在内核。
; ✗ 不读注册表的 Installer Language：残留的旧值会把系统语言顶掉
; （注入 1033 实测：中文系统的卸载器整页英文）。
!macro PT_UNGETLANGUAGE
  System::Call 'kernel32::GetUserDefaultUILanguage() i .r0'
  StrCpy $LANGUAGE $0
!macroend
