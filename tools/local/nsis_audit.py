"""NSIS 安装器 / 卸载器单页界面的本机验收：版式审计 + 全流程驾驭。

不碰真实鼠标、不抢前台：点击一律 PostMessage，截图按窗口矩形读屏，
窗口被别的窗口盖住时改走 PrintWindow（这类图只作参考，不作版式判据）。

流程：欢迎页 → 点主按钮 → 安装中（可注入 Esc / WM_CLOSE / 点叉号）→ 完成 / 失败页。
每个状态转储可见控件的矩形，核对图标 / 标题 / 小字 / 提示行 / 按钮 / 第 5 行 / 第 6 行
在各状态逐项相等；全程轮询有没有冒出任何对话框（本流程不应出现任何确认框）。

用法：
  python tools/local/nsis_audit.py --exe <样本.exe> --out <目录> [--prefix audit]
      [--mode installer|uninstaller] [--decoy <诱饵.exe>] [--guard] [--check-data]
      [--kill-fail] [--no-shots] [--close-at welcome|installing|done] [--args "/NS"]
      [--gone <安装目录>]（卸载器正常结束后该目录必须消失）
      [--ui-interact]（跑行内编辑 / 悬停 / 拖动交互腿）
      [--expect-btn-text <文案>]（主按钮文字断言：升级 / 降级场景）
      [--data-marker <文件>]（--check-data 勾选清理的正向标记）
      [--expect-kernel-box]（预期内核 A/R/I 错误框出现，如坏盘写失败场景）
      [--preflight]（只探读屏通道可用性：锁屏 / 显示关闭时 exit 3）

退出码：0 全部通过；2 有失败项；1 流程没走通（找不到窗口 / 没到完成页）。

✓ 期望值不得写死 DPI：版式常量从 src-tauri/nsis/installer-ui.nsh 的 !define 读取，
  按主窗口的 DPI 换算成物理像素（与 installer-ui.nsh 的 PT_Px 同一算法：v * dpi // 96）。
✓ 控件只按类名 / 控件 id / 尺寸 / 纵坐标定位
  ✗ 不得按可见文案定位。
"""
import argparse
import ctypes
import os
import re
import struct
import subprocess
import sys
import threading
import time
import zlib
from ctypes import wintypes as wt
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
UI_NSH = REPO_ROOT / "src-tauri" / "nsis" / "installer-ui.nsh"

user32 = ctypes.WinDLL("user32", use_last_error=True)
gdi32 = ctypes.WinDLL("gdi32", use_last_error=True)
kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)

# ✓ 在任何窗口查询前声明 PerMonitorV2 感知：否则本进程按 system DPI 虚拟化 GetWindowRect，
#   读到的矩形与真实物理屏幕错位 → BitBlt 拍到空白、render 判据假红（混合 DPI 桌面实测）。
#   DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2 = (HDCXT)-4；Win10 1703+，失败则退回不动。
try:
    user32.SetProcessDpiAwarenessContext(ctypes.c_void_p(-4))
except Exception:
    pass

WNDENUMPROC = ctypes.WINFUNCTYPE(wt.BOOL, wt.HWND, wt.LPARAM)

WM_CLOSE, WM_COMMAND, WM_LBUTTONDOWN, WM_LBUTTONUP, BM_GETCHECK = 0x10, 0x111, 0x201, 0x202, 0xF0
SRCCOPY, CAPTUREBLT, PW_RENDERFULLCONTENT = 0x00CC0020, 0x40000000, 2
PROCESS_TERMINATE, QUERY_LIMITED, SYNCHRONIZE = 0x0001, 0x1000, 0x00100000
WAIT_OBJECT_0 = 0
DECOY_NAME = "PeriTrayProto.exe"


def _proto(fn, restype, *argtypes):
    fn.restype = restype
    fn.argtypes = list(argtypes)
    return fn


GetWindowRect = _proto(user32.GetWindowRect, wt.BOOL, wt.HWND, ctypes.POINTER(wt.RECT))
GetClassName = _proto(user32.GetClassNameW, ctypes.c_int, wt.HWND, wt.LPWSTR, ctypes.c_int)
GetWindowText = _proto(user32.GetWindowTextW, ctypes.c_int, wt.HWND, wt.LPWSTR, ctypes.c_int)
GetDlgCtrlID = _proto(user32.GetDlgCtrlID, ctypes.c_int, wt.HWND)
IsWindowVisible = _proto(user32.IsWindowVisible, wt.BOOL, wt.HWND)
IsWindowEnabled = _proto(user32.IsWindowEnabled, wt.BOOL, wt.HWND)
GetWindowThreadProcessId = _proto(user32.GetWindowThreadProcessId, wt.DWORD, wt.HWND, ctypes.POINTER(wt.DWORD))
PostMessage = _proto(user32.PostMessageW, wt.BOOL, wt.HWND, wt.UINT, wt.WPARAM, wt.LPARAM)
SendMessage = _proto(user32.SendMessageW, wt.LPARAM, wt.HWND, wt.UINT, wt.WPARAM, wt.LPARAM)
EnumWindows = _proto(user32.EnumWindows, wt.BOOL, WNDENUMPROC, wt.LPARAM)
EnumChildWindows = _proto(user32.EnumChildWindows, wt.BOOL, wt.HWND, WNDENUMPROC, wt.LPARAM)
GetDpiForWindow = _proto(user32.GetDpiForWindow, wt.UINT, wt.HWND)
WindowFromPoint = _proto(user32.WindowFromPoint, wt.HWND, wt.POINT)
GetAncestor = _proto(user32.GetAncestor, wt.HWND, wt.HWND, wt.UINT)
PrintWindow = _proto(user32.PrintWindow, wt.BOOL, wt.HWND, wt.HDC, wt.UINT)
GetWindowDC = _proto(user32.GetWindowDC, wt.HDC, wt.HWND)
ReleaseDC = _proto(user32.ReleaseDC, ctypes.c_int, wt.HWND, wt.HDC)
CreateCompatibleDC = _proto(gdi32.CreateCompatibleDC, wt.HDC, wt.HDC)
DeleteDC = _proto(gdi32.DeleteDC, wt.BOOL, wt.HDC)
SelectObject = _proto(gdi32.SelectObject, wt.HGDIOBJ, wt.HDC, wt.HGDIOBJ)
DeleteObject = _proto(gdi32.DeleteObject, wt.BOOL, wt.HGDIOBJ)
BitBlt = _proto(gdi32.BitBlt, wt.BOOL, wt.HDC, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_int,
                wt.HDC, ctypes.c_int, ctypes.c_int, wt.DWORD)
GetSystemMetrics = _proto(user32.GetSystemMetrics, ctypes.c_int, ctypes.c_int)
SetWindowPos = _proto(user32.SetWindowPos, wt.BOOL, wt.HWND, ctypes.c_void_p,
                     ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_uint)
OpenProcess = _proto(kernel32.OpenProcess, wt.HANDLE, wt.DWORD, wt.BOOL, wt.DWORD)
CloseHandle = _proto(kernel32.CloseHandle, wt.BOOL, wt.HANDLE)
TerminateProcess = _proto(kernel32.TerminateProcess, wt.BOOL, wt.HANDLE, wt.UINT)
WaitForSingleObject = _proto(kernel32.WaitForSingleObject, wt.DWORD, wt.HANDLE, wt.DWORD)
GetExitCodeProcess = _proto(kernel32.GetExitCodeProcess, wt.BOOL, wt.HANDLE, ctypes.POINTER(wt.DWORD))
QueryFullProcessImageName = _proto(kernel32.QueryFullProcessImageNameW, wt.BOOL, wt.HANDLE, wt.DWORD,
                                   wt.LPWSTR, ctypes.POINTER(wt.DWORD))
GetProcessTimes = _proto(kernel32.GetProcessTimes, wt.BOOL, wt.HANDLE,
                         ctypes.POINTER(wt.FILETIME), ctypes.POINTER(wt.FILETIME),
                         ctypes.POINTER(wt.FILETIME), ctypes.POINTER(wt.FILETIME))
CreateToolhelp32Snapshot = _proto(kernel32.CreateToolhelp32Snapshot, wt.HANDLE, wt.DWORD, wt.DWORD)


class BITMAPINFOHEADER(ctypes.Structure):
    _fields_ = [("biSize", wt.DWORD), ("biWidth", wt.LONG), ("biHeight", wt.LONG),
                ("biPlanes", wt.WORD), ("biBitCount", wt.WORD), ("biCompression", wt.DWORD),
                ("biSizeImage", wt.DWORD), ("biXPelsPerMeter", wt.LONG), ("biYPelsPerMeter", wt.LONG),
                ("biClrUsed", wt.DWORD), ("biClrImportant", wt.DWORD)]


class BITMAPINFO(ctypes.Structure):
    _fields_ = [("bmiHeader", BITMAPINFOHEADER), ("bmiColors", wt.DWORD * 3)]


class PROCESSENTRY32W(ctypes.Structure):
    _fields_ = [("dwSize", wt.DWORD), ("cntUsage", wt.DWORD), ("th32ProcessID", wt.DWORD),
                ("th32DefaultHeapID", ctypes.c_size_t), ("th32ModuleID", wt.DWORD),
                ("cntThreads", wt.DWORD), ("th32ParentProcessID", wt.DWORD),
                ("pcPriClassBase", ctypes.c_long), ("dwFlags", wt.DWORD), ("szExeFile", wt.WCHAR * 260)]


# ── 进程 ─────────────────────────────────────────────────────────────────────
def processes():
    """全部进程的 (pid, 可执行文件名)。"""
    snap = CreateToolhelp32Snapshot(0x2, 0)
    try:
        pe = PROCESSENTRY32W()
        pe.dwSize = ctypes.sizeof(pe)
        ok = kernel32.Process32FirstW(snap, ctypes.byref(pe))
        while ok:
            yield pe.th32ProcessID, pe.szExeFile
            ok = kernel32.Process32NextW(snap, ctypes.byref(pe))
    finally:
        CloseHandle(snap)


def pids_named(name):
    return [pid for pid, exe in processes() if exe.lower() == name.lower()]


def exe_path(pid):
    h = OpenProcess(QUERY_LIMITED, False, pid)
    if not h:
        return ""
    try:
        buf = ctypes.create_unicode_buffer(1024)
        size = wt.DWORD(1024)
        if QueryFullProcessImageName(h, 0, buf, ctypes.byref(size)):
            return buf.value
        return ""
    finally:
        CloseHandle(h)


class Proc:
    """握住进程句柄：进程退出后还能读退出码（只拿 pid 的进程对象退出后读不到）。"""

    def __init__(self, pid):
        self.pid = pid
        self.h = OpenProcess(PROCESS_TERMINATE | SYNCHRONIZE | QUERY_LIMITED, False, pid)

    def valid(self):
        return bool(self.h)

    def exited(self):
        return self.h and WaitForSingleObject(self.h, 0) == WAIT_OBJECT_0

    def wait(self, timeout_ms):
        return bool(self.h) and WaitForSingleObject(self.h, timeout_ms) == WAIT_OBJECT_0

    def exit_code(self):
        code = wt.DWORD()
        if self.h and GetExitCodeProcess(self.h, ctypes.byref(code)):
            return code.value
        return None

    def create_time(self):
        if not self.h:
            return 0
        c, e, k, u = wt.FILETIME(), wt.FILETIME(), wt.FILETIME(), wt.FILETIME()
        if GetProcessTimes(self.h, ctypes.byref(c), ctypes.byref(e), ctypes.byref(k), ctypes.byref(u)):
            return (c.dwHighDateTime << 32) | c.dwLowDateTime
        return 0

    def kill(self):
        if self.h and not self.exited():
            TerminateProcess(self.h, 1)

    def close(self):
        if self.h:
            CloseHandle(self.h)
            self.h = None


def kill_pid(pid):
    p = Proc(pid)
    p.kill()
    p.close()


# ── 窗口 ─────────────────────────────────────────────────────────────────────
def class_name(h):
    buf = ctypes.create_unicode_buffer(64)
    GetClassName(h, buf, 64)
    return buf.value


def text(h):
    buf = ctypes.create_unicode_buffer(512)
    GetWindowText(h, buf, 512)
    return buf.value


def window_rect(h):
    r = wt.RECT()
    GetWindowRect(h, ctypes.byref(r))
    return r


def children(parent):
    found = []

    @WNDENUMPROC
    def cb(h, _):
        found.append(h)
        return True

    EnumChildWindows(parent, cb, 0)
    return found


def top_level(pid):
    found = []

    @WNDENUMPROC
    def cb(h, _):
        owner = wt.DWORD()
        GetWindowThreadProcessId(h, ctypes.byref(owner))
        if owner.value == pid:
            found.append(h)
        return True

    EnumWindows(cb, 0)
    return found


def main_visible(pid):
    """进程里面积最大的可见 #32770 = 主窗口。"""
    best, best_area = None, 0
    for h in top_level(pid):
        if not IsWindowVisible(h) or class_name(h) != "#32770":
            continue
        r = window_rect(h)
        area = (r.right - r.left) * (r.bottom - r.top)
        if area > best_area:
            best, best_area = h, area
    return best


def message_box_of(pid, main):
    """进程里除主窗口外可见的 #32770（宽度明显小于主窗口的那个）= 冒出来的对话框。
    ✓ 宽度门限必须相对主窗口取：本进程 PM-aware 而安装器 Unaware，内核 A/R/I 框逻辑宽 445
      物理虚报成 556，旧的固定 <520 门限在 125% 缩放下恰好把它滤掉。"""
    mr = window_rect(main)
    mw = mr.right - mr.left
    for h in top_level(pid):
        if h == main or not IsWindowVisible(h) or class_name(h) != "#32770":
            continue
        r = window_rect(h)
        if (r.right - r.left) < mw * 0.85:
            return h
    return None


def point_ours(x, y, pid):
    h = WindowFromPoint(wt.POINT(x, y))
    if not h:
        return False
    owner = wt.DWORD()
    GetWindowThreadProcessId(GetAncestor(h, 2), ctypes.byref(owner))
    return owner.value == pid


def click(h):
    pos = (20 << 16) | 20
    PostMessage(h, WM_LBUTTONDOWN, 1, pos)
    PostMessage(h, WM_LBUTTONUP, 0, pos)


def un_copies(exclude):
    """卸载器的临时副本（%TEMP%\\~nsu*.tmp\\Un.exe），按路径过滤，避免误伤同名的无关进程。"""
    found = []
    for pid in pids_named("Un.exe"):
        path = exe_path(pid)
        if pid not in exclude and re.search(r"\\~nsu[^\\]*\.tmp\\Un\.exe$", path, re.I):
            found.append(pid)
    return found


# ── 截图（GDI 读屏 / PrintWindow → BGRA 缓冲） ─────────────────────────────────
class Shot:
    def __init__(self, w, h, bgra):
        self.w, self.h, self.bgra = w, h, bgra

    def px(self, x, y):
        i = (y * self.w + x) * 4
        b = self.bgra
        return b[i + 2], b[i + 1], b[i]

    def save_png(self, path):
        raw = bytearray()
        rgb = bytearray(self.w * 3)
        for y in range(self.h):
            row = self.bgra[y * self.w * 4:(y + 1) * self.w * 4]
            rgb[0::3], rgb[1::3], rgb[2::3] = row[2::4], row[1::4], row[0::4]
            raw.append(0)
            raw += rgb

        def chunk(tag, data):
            return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF)

        png = (b"\x89PNG\r\n\x1a\n"
               + chunk(b"IHDR", struct.pack(">IIBBBBB", self.w, self.h, 8, 2, 0, 0, 0))
               + chunk(b"IDAT", zlib.compress(bytes(raw), 6)) + chunk(b"IEND", b""))
        Path(path).write_bytes(png)


def _capture(w, h, draw):
    """建一张 w×h 的 32 位 DIB，交给 draw(mdc) 画满，返回 BGRA 字节。
    ✗ 尺寸非法或 DIB 建不出来时不得抛异常崩掉进程：PrintWindow 对部分窗口会失败，此时返回 None 由调用方处理。"""
    if w <= 0 or h <= 0:
        return None
    screen = GetWindowDC(None)
    mdc = CreateCompatibleDC(screen)
    bmi = BITMAPINFO()
    bmi.bmiHeader.biSize = ctypes.sizeof(BITMAPINFOHEADER)
    bmi.bmiHeader.biWidth, bmi.bmiHeader.biHeight, bmi.bmiHeader.biPlanes = w, -h, 1
    bmi.bmiHeader.biBitCount = 32
    bits = ctypes.c_void_p()
    bmp = _proto(gdi32.CreateDIBSection, wt.HBITMAP, wt.HDC, ctypes.POINTER(BITMAPINFO), wt.UINT,
                 ctypes.POINTER(ctypes.c_void_p), wt.HANDLE, wt.DWORD)(mdc, ctypes.byref(bmi), 0, ctypes.byref(bits), None, 0)
    if not bmp or not bits.value:
        DeleteDC(mdc)
        ReleaseDC(None, screen)
        return None
    old = SelectObject(mdc, bmp)
    draw(mdc)
    buf = (ctypes.c_char * (w * h * 4)).from_address(bits.value)
    data = bytes(buf)
    SelectObject(mdc, old)
    DeleteObject(bmp)
    DeleteDC(mdc)
    ReleaseDC(None, screen)
    return data


def shot_from_screen(r):
    return _capture(r.right - r.left, r.bottom - r.top,
                    lambda mdc: BitBlt(mdc, 0, 0, r.right - r.left, r.bottom - r.top,
                                       GetWindowDC(None), r.left, r.top, SRCCOPY | CAPTUREBLT))


def shot_print_window(h, r):
    return _capture(r.right - r.left, r.bottom - r.top, lambda mdc: PrintWindow(h, mdc, PW_RENDERFULLCONTENT))


# ── 版式 ─────────────────────────────────────────────────────────────────────
def read_layout():
    """installer-ui.nsh 顶部的数值 !define（版式常量的唯一实现点）。"""
    # ✓ 允许行首缩进：PT_WIN_W 一类带 !ifndef 守卫的写在块内
    defs = {k: int(v) for k, v in re.findall(r"^[ \t]*!define\s+(PT_[A-Z_0-9]+)\s+(\d+)\s*$", UI_NSH.read_text(encoding="utf-8"), re.M)}
    need = ["PT_WIN_W", "PT_ICON", "PT_Y_ICON", "PT_Y_TITLE", "PT_H_TITLE", "PT_Y_SUB", "PT_H_SUB", "PT_Y_NOTE",
            "PT_H_NOTE", "PT_Y_VERSION", "PT_H_VERSION", "PT_W_BTN", "PT_H_BTN", "PT_Y_ROW5", "PT_H_ROW5",
            "PT_Y_ROW6", "PT_H_ROW6", "PT_Y_LOG"]
    missing = [n for n in need if n not in defs]
    if missing:
        sys.exit(f"installer-ui.nsh 里缺少版式常量：{missing}")
    return defs


class Layout:
    def __init__(self, dpi):
        self.dpi = dpi
        self.c = read_layout()

    @staticmethod
    def dpi_from_window(px_w):
        """主窗口物理宽 ÷ 逻辑宽 ⇒ 实际生效换算（无框窗口 rect 宽 = 客户区宽）。"""
        return max(96, px_w * 96 // read_layout()["PT_WIN_W"])

    def px(self, logical):
        # ✓ 与 installer-ui.nsh 的 _PT_Px 同一口径：IntOp 先乘后除（向零截断），✗ 不是四舍五入
        return logical * self.dpi // 96

    def __getattr__(self, name):
        # PT_W_BTN → self.px(318)：按 UI 文件的逻辑值换算成物理像素
        return self.px(self.c[name])


# ✓ 判据色值一律从 installer-ui.nsh 的 !define 派生，✗ 不得在脚本里另抄一份 RGB：
#   调色板改了而审计阈值没改 = 拿旧口径验新界面（黑条事故当时的判据同样会放行走完版式面）
_HEXES = re.findall(r'!define\s+(PT_Color\w+)\s+"0x([0-9A-Fa-f]{6})"', UI_NSH.read_text(encoding="utf-8"))
COLORS = {k: (int(v[0:2], 16), int(v[2:4], 16), int(v[4:6], 16)) for k, v in _HEXES}
for _k in ("PT_ColorTitle", "PT_ColorMuted", "PT_ColorError", "PT_ColorFill", "PT_ColorTrack", "PT_ColorTrackFailed",
           "PT_ColorFaint", "PT_ColorLink", "PT_ColorBtnHover"):
    if _k not in COLORS:
        sys.exit(f"installer-ui.nsh 里缺少颜色常量定义：{_k}")
_TITLE, _MUTED, _ERR, _FILL, _TRACK, _FAILTRACK = (COLORS[k] for k in
    ("PT_ColorTitle", "PT_ColorMuted", "PT_ColorError", "PT_ColorFill", "PT_ColorTrack", "PT_ColorTrackFailed"))


def is_dark(p):
    return all(p[i] <= _TITLE[i] + 30 for i in range(3))


def is_muted(p):
    return all(abs(p[i] - _MUTED[i]) <= 20 for i in range(3))


def is_err(p):
    # 错误红字：R 对 G/B 双通道压制（AA 混向浅色底仍保持）
    return p[0] - p[1] >= 80 and p[0] - p[2] >= 80 and p[0] >= _ERR[0] - 60


def is_fill(p):
    # 品牌蓝填充：B 高 R 低；✗ 橙色（换序回归形态 R>B）与浅蓝轨道（R=220）都过不了 R<= 这一支
    return p[2] >= _FILL[2] - 70 and p[0] <= _FILL[0] + 70


def is_track(p):
    return all(abs(p[i] - _TRACK[i]) <= 24 for i in range(3))


def is_failred(p):
    # 失败轨道底色：偏红（R>B）；正常浅蓝轨道 B>R 必不过
    return p[0] > p[2] + 10


class Ctl:
    __slots__ = ("h", "cls", "id", "vis", "en", "l", "t", "r", "b", "text")

    @property
    def w(self):
        return self.r - self.l

    @property
    def ht(self):
        return self.b - self.t


def snap(root):
    rr = window_rect(root)
    out = []
    for h in children(root):
        r = window_rect(h)
        c = Ctl()
        c.h, c.cls, c.id, c.vis, c.en = h, class_name(h), GetDlgCtrlID(h), bool(IsWindowVisible(h)), bool(IsWindowEnabled(h))
        c.l, c.t, c.r, c.b = r.left - rr.left, r.top - rr.top, r.right - rr.left, r.bottom - rr.top
        c.text = text(h)
        out.append(c)
    return out


def vis(s):
    return [c for c in s if c.vis]


def rect(c):
    return f"({c.l},{c.t})-({c.r},{c.b}) {c.w}x{c.ht}" if c else "<none>"


def is_pill(c, layout):
    return c.w == layout.PT_W_BTN and c.ht == layout.PT_H_BTN


def state_of(s, seen):
    """状态分类：带 % 进度胶囊 = installing；详情列表可见 = failed；进度后的稳定完成页 = done；其余换页帧 = transition / welcome。

    ✓ installing 只凭带 % 的进度胶囊认定（完成页与失败页的胶囊文字都不带 %）。
    ✗ 不得把换页空档或失败分支过渡帧判成 installing/done：done 另要求关闭键可点、无 % 胶囊在场、第 5 行无全宽阶段标签。
    依据：PT_InstLeave 失败分支先改胶囊文字、藏第 6 行、恢复关闭键、保留第 5 行红字标签，最后才 ShowWindow 详情列表。
    """
    v = vis(s)
    if any(c.cls == "Static" and is_pill(c, LAYOUT) and re.search(r"\d+%", c.text) for c in v):
        seen["installing"] = True
        return "installing"
    if any(c.cls == "SysListView32" for c in v):
        return "failed"
    if not seen.get("installing"):
        return "welcome"
    x = close_key(s)
    has_hint = any(c.cls == "Static" and c.t == LAYOUT.PT_Y_ROW5 and c.w == LAYOUT.PT_WIN_W for c in v)
    has_btn = any(c.cls == "Static" and is_pill(c, LAYOUT) for c in v)
    if x is not None and x.en and has_btn and not has_hint:
        return "done"
    return "transition"


def key_rects(s):
    v = vis(s)
    uniq = lambda items: ";".join(sorted(set(items)))
    icon = [c for c in v if c.cls == "Static" and c.text == "" and c.w == LAYOUT.PT_ICON and c.ht == LAYOUT.PT_ICON]
    title = [c for c in v if c.cls == "Static" and c.w == LAYOUT.PT_WIN_W and c.ht == LAYOUT.PT_H_TITLE]
    sub = [c for c in v if c.cls == "Static" and c.w == LAYOUT.PT_WIN_W and c.ht == LAYOUT.PT_H_SUB]
    note = note_of(s)
    # 版本号常驻标签：整行宽 + 专属高度 + 专属纵坐标三条件定位（PT_H_VERSION 与提示行/第 5 行同值，✗ 不得只按高度）
    ver = [c for c in v if c.cls == "Static" and c.w == LAYOUT.PT_WIN_W and c.ht == LAYOUT.PT_H_VERSION
           and c.t == LAYOUT.PT_Y_VERSION]
    btn = [c for c in v if is_pill(c, LAYOUT)]
    row5 = [c for c in v if c.t == LAYOUT.PT_Y_ROW5]
    row6 = [c for c in v if c.t == LAYOUT.PT_Y_ROW6]
    return {
        "Icon": uniq(rect(c) for c in icon), "Title": uniq(rect(c) for c in title),
        "Sub": uniq(rect(c) for c in sub), "Note": rect(note) if note else "",
        "Ver": uniq(rect(c) for c in ver),
        "Btn": uniq(rect(c) for c in btn),
        "Row5": uniq(f"{c.t}-{c.b}" for c in row5), "Row6": uniq(f"{c.t}-{c.b}" for c in row6),
        "Row6R": uniq(rect(c) for c in row6),
    }


def note_of(s):
    for c in vis(s):
        if c.cls == "Static" and c.w == LAYOUT.PT_WIN_W and c.ht == LAYOUT.PT_H_NOTE and c.t == LAYOUT.PT_Y_NOTE:
            return c
    return None


def close_key(s):
    for c in vis(s):
        if c.id == 2 and c.cls == "Static":
            return c
    return None


# ── 断言 ─────────────────────────────────────────────────────────────────────
fails = []
any_box = False
shot_screen = False
shot_tries = 0
shot_screen_hits = 0
no_shots = False
expect_kernel_box = False
kernel_box_hits = 0
kernel_box_dismissed = None  # 已点过 Ignore 的框句柄——忽略生效前框还在，不得重复计数
topmost_hwnd = None  # 场景期间被置 TOPMOST 的主窗，收尾必须还原（见 run 内设置点判据）
LAYOUT = None  # 版式常量表（Layout），run() 认出主窗宽度后才实例化；裸读它的函数都只在窗口出现后被调


def fail(msg):
    fails.append(msg)
    print(f"FAIL  {msg}")


def ok(msg):
    print(f"ok    {msg}")


def expect_exit(where, want, timeout_ms, proc):
    if not proc.wait(timeout_ms):
        fail(f"{where}: 进程没有退出")
        return
    code = proc.exit_code()
    if code == want:
        ok(f"{where}: 退出码 = {want}")
    else:
        fail(f"{where}: 退出码应为 {want}，实际 [{code}]")


def save_shot(h, path, pid):
    """按窗口矩形读屏；中心点被别的窗口盖住时改走 PrintWindow。返回 Shot（--no-shots 时为 None）。
    ✓ 两条通道都拍不到必须判失败：静默返回 None 会让 render / pill 判据整体空转，
      「截图通道挂了」和「界面没问题」就再也分不开。"""
    global shot_screen, shot_tries, shot_screen_hits
    if no_shots:
        return None
    shot_tries += 1
    r = window_rect(h)
    cx, cy = (r.left + r.right) // 2, (r.top + r.bottom) // 2
    deadline = time.time() + 2.5
    while not point_ours(cx, cy, pid) and time.time() < deadline:
        time.sleep(0.1)
    data = shot_from_screen(r) if point_ours(cx, cy, pid) else None
    via_screen = data is not None
    if data is None:
        data = shot_print_window(h, r)
    if data is None:
        fail(f"shot: {os.path.basename(path)} 读屏与 PrintWindow 都拍不到")
        return None
    shot_screen = via_screen
    if via_screen:
        shot_screen_hits += 1
    else:
        print(f"pw-shot: {os.path.basename(path)}（窗口被遮挡，不作判据）")
    shot = Shot(r.right - r.left, r.bottom - r.top, data)
    shot.save_png(path)
    return shot


def ctl_shot(shot, c, step=2):
    """控件矩形内的像素（隔 step 列取样）。"""
    for y in range(max(0, c.t), min(shot.h, c.b)):
        for x in range(0, min(shot.w, c.r), step):
            yield shot.px(x, y)


def check_render(where, s, shot, retry=None):
    """页头渲染判据（只对读屏截图）：标题矩形里近黑像素（标题色 #141414）占比须在 0.5%~40% 之间，
    小字矩形里灰色像素（小字色 #767676）占比 >= 0.2% 且近黑 <= 5%。
    控件矩形审计看不见这类问题：色值经 $ 变量传给 SetCtlColors 时整行变黑条，而矩形与文字都还对。
    ✓ 「没画出来」下界 miss 须隔 200ms 重拍复检（retry 回传新截图）后才判红：状态靠控件文本认出，
      Static 重绘晚一帧 ⇒ 单次采样落在擦除/重绘间隙即假红（实测 zh-fail 腿偶发、复跑即绿）；
      黑条一类上界 miss 是稳定的换序缺陷，✗ 不重试。
    """
    if shot is None or not shot_screen:
        print(f"skip   render[{where}]: 未读屏")
        return
    title = next((c for c in vis(s) if c.cls == "Static" and c.w == LAYOUT.PT_WIN_W and c.ht == LAYOUT.PT_H_TITLE), None)
    sub = next((c for c in vis(s) if c.cls == "Static" and c.w == LAYOUT.PT_WIN_W and c.ht == LAYOUT.PT_H_SUB), None)
    if not title or not sub:
        fail(f"render[{where}]: 缺标题 / 小字控件")
        return
    dark = is_dark
    grey = is_muted
    for attempt in range(3):
        tp = list(ctl_shot(shot, title))
        sp = list(ctl_shot(shot, sub))
        tn, tt = sum(map(dark, tp)), len(tp)
        sn, sg, st = sum(map(dark, sp)), sum(map(grey, sp)), len(sp)
        tr, sr, snr = tn / tt, sg / st, sn / st
        if (tr >= 0.005 and sr >= 0.002) or retry is None or attempt == 2:
            break
        time.sleep(0.2)
        fresh = retry()
        if fresh is None:
            break
        shot = fresh
    if tr < 0.005:
        fail(f"render[{where}]: 标题矩形没有深色像素，标题没画出来？（近黑占比 {tr:.2%}）")
    elif tr > 0.40:
        fail(f"render[{where}]: 标题矩形近黑占比 {tr:.1%}，是黑条不是文字")
    else:
        ok(f"render[{where}]: 标题近黑占比 {tr:.1%}")
    if sr < 0.002:
        fail(f"render[{where}]: 小字矩形没有灰色像素，小字没画出来？（灰占比 {sr:.2%}）")
    elif snr > 0.05:
        fail(f"render[{where}]: 小字矩形近黑占比 {snr:.1%}，是黑条不是文字")
    else:
        ok(f"render[{where}]: 小字灰占比 {sr:.1%}")


def pill_band(shot, c, x0, x1):
    """胶囊矩形内、纵向居中 ±6、横向 [x0,x1) 的像素序列（避开圆角、居中文题与描边）。"""
    my = (c.t + c.b) // 2
    for y in range(max(0, my - 6), min(shot.h, my + 7)):
        for x in range(max(0, x0), min(shot.w, x1)):
            yield shot.px(x, y)


def check_pill(where, s, shot, mode):
    """胶囊底色判据（只对读屏截图）：色值换序（0xRRGGBB 喂成 0x00BBGGRR）会把蓝画成橙，
    控件矩形审计完全看不出来——这里按底色谓词逐段采样兜住。
    mode: primary = 整颗品牌蓝；progress = 左段品牌蓝 + 右段浅蓝轨道；failed = 偏红失败轨道。
    """
    if shot is None or not shot_screen:
        print(f"skip   pill[{where}]: 未读屏")
        return
    c = next((x for x in vis(s) if is_pill(x, LAYOUT)), None)
    if c is None:
        fail(f"pill[{where}]: 找不到胶囊控件")
        return

    def ratio(pred, x0, x1):
        px = list(pill_band(shot, c, x0, x1))
        return (sum(1 for p in px if pred(p)) / len(px)) if px else 0.0

    if mode == "primary":
        for tag, x0, x1 in (("左", c.l + 6, c.l + 14), ("右", c.r - 14, c.r - 6)):
            rt = ratio(is_fill, x0, x1)
            if rt < 0.7:
                fail(f"pill[{where}]: 胶囊{tag}段品牌蓝占比 {rt:.0%}（期望 >=70%，底色换序回归形态）")
            else:
                ok(f"pill[{where}]: 胶囊{tag}段品牌蓝占比 {rt:.0%}")
        return
    if mode == "progress":
        m = next((re.search(r"(\d+)%", x.text or "") for x in vis(s) if re.search(r"(\d+)%", x.text or "")), None)
        if m is None:
            print(f"skip   pill[{where}]: 读不到进度百分比")
            return
        pct = int(m.group(1))
        fill_w = c.w * pct // 100
        if fill_w < 24:
            print(f"skip   pill[{where}]: 进度 {pct}% 填充宽 {fill_w}px 不足采样带，未检")
            return
        rt = ratio(is_fill, c.l + 6, c.l + 14)
        if rt < 0.7:
            fail(f"pill[{where}]: 填充段品牌蓝占比 {rt:.0%}（进度 {pct}%，底色换序回归形态）")
        else:
            ok(f"pill[{where}]: 填充段品牌蓝占比 {rt:.0%}（进度 {pct}%）")
        if pct >= 95:
            print(f"skip   pill[{where}]: 进度 {pct}% 已满，轨道段未检")
        else:
            rt = ratio(is_track, c.r - 14, c.r - 6)
            if rt < 0.7:
                fail(f"pill[{where}]: 轨道段浅蓝占比 {rt:.0%}（期望 >=70%）")
            else:
                ok(f"pill[{where}]: 轨道段浅蓝占比 {rt:.0%}")
        return
    # failed：整颗是失败轨道底色，两段都必须偏红且不蓝
    for tag, x0, x1 in (("左", c.l + 6, c.l + 14), ("右", c.r - 14, c.r - 6)):
        rt = ratio(is_failred, x0, x1)
        if rt < 0.7:
            fail(f"pill[{where}]: 胶囊{tag}段偏红底色占比 {rt:.0%}（期望 >=70%，失败态没换图？）")
        else:
            ok(f"pill[{where}]: 胶囊{tag}段偏红底色占比 {rt:.0%}")


def check_location_row(where, s, shot):
    """安装位置行按可见墨迹整体居中：灰字路径墨迹与蓝色「更改」墨迹合成一组的中心须落在窗口水平中心附近。

    控件外框居中不等于可见文字居中：路径框写死宽并右对齐时，框内右侧贴满而左侧留白，
    灰字中心与链接中心都会偏离窗口中心。只对读屏截图判定。
    """
    if shot is None or not shot_screen:
        print(f"skip   location[{where}]: 未读屏")
        return
    row = sorted([c for c in vis(s) if c.cls == "Static" and c.t == LAYOUT.PT_Y_ROW6], key=lambda c: c.l)
    if len(row) != 2:
        fail(f"location[{where}]: 第 6 行应有 2 个 Static（路径框 + 更改链接），实际 {len(row)}")
        return
    fg_g, fg_b = COLORS["PT_ColorFaint"], COLORS["PT_ColorLink"]
    y0, y1 = max(0, row[0].t + 2), min(shot.h, row[0].b - 2)

    def is_gray(p):
        return (all(abs(p[i] - fg_g[i]) <= 36 for i in range(3)) and max(p) - min(p) <= 12)

    def is_link(p):
        return all(abs(p[i] - fg_b[i]) <= 48 for i in range(3))

    gray_x, blue_x = [], []
    for y in range(y0, y1):
        for x in range(max(0, row[0].l), min(shot.w, row[0].r)):
            if is_gray(shot.px(x, y)):
                gray_x.append(x)
        for x in range(max(0, row[1].l), min(shot.w, row[1].r)):
            if is_link(shot.px(x, y)):
                blue_x.append(x)
    if not gray_x or not blue_x:
        fail(f"location[{where}]: 第 6 行没拍到路径灰字或链接蓝字墨迹（gray={len(gray_x)}, blue={len(blue_x)}）")
        return
    ink_l, ink_r = min(gray_x), max(blue_x)
    g_right, b_left = max(gray_x), min(blue_x)
    center = (ink_l + ink_r) / 2.0
    win_c = shot.w / 2.0
    tol = max(8, LAYOUT.px(8))
    gap = b_left - g_right
    if abs(center - win_c) > tol:
        fail(f"location[{where}]: 「路径+更改」墨迹组中心 {center:.1f} 偏离窗口中心 {win_c:.1f} 达 {center - win_c:+.1f}px（容差 {tol}）")
    else:
        ok(f"location[{where}]: 「路径+更改」墨迹组居中（中心 {center:.1f} vs {win_c:.1f}）")
    if gap < 0 or gap > LAYOUT.px(20):
        fail(f"location[{where}]: 路径与更改间距异常 gap={gap}px（期望 0..{LAYOUT.px(20)}）")
    else:
        ok(f"location[{where}]: 路径与更改紧相邻（间距 {gap}px）")


def probe_roundtrip(pid, code, p1=0, p2=0, p3=0, timeout=6.0):
    """经 %TEMP%\\pt-uiprobe-<pid>.cmd/.done 与隔离样本内探针做一次同步问答。"""
    base = Path(os.environ["TEMP"])
    cmd_p = base / f"pt-uiprobe-{pid}.cmd"
    done_p = base / f"pt-uiprobe-{pid}.done"
    tmp_p = base / f"pt-uiprobe-{pid}.tmp"
    done_p.unlink(missing_ok=True)
    tmp_p.write_text(f"{code}\n{p1}\n{p2}\n{p3}\n", encoding="ascii")
    os.replace(tmp_p, cmd_p)
    deadline = time.time() + timeout
    while time.time() < deadline:
        if done_p.exists():
            try:
                parts = done_p.read_text(encoding="ascii").split()
            except OSError:
                parts = []
            if parts:
                done_p.unlink(missing_ok=True)
                return [int(x) for x in parts]
        time.sleep(0.03)
    raise RuntimeError(f"UI 探针超时（cmd={code}, pid={pid}）")


def probe_restart(pid):
    """交互腿收尾重挂生产 tick：异常就地转 fail，✗ 不得裸放 finally（会顶掉腿体原始异常，故障被误归因）。"""
    try:
        probe_roundtrip(pid, 2)
    except Exception as e:
        fail(f"probe: 收尾重启轮询失败（后续腿可能拿残留态读数）：{e}")


def grab_fresh_shot(root, pid):
    r = window_rect(root)
    data = shot_from_screen(r) if point_ours((r.left + r.right) // 2, (r.top + r.bottom) // 2, pid) else None
    via_screen = data is not None
    if data is None:
        data = shot_print_window(root, r)
    if data is None:
        return None, False
    return Shot(r.right - r.left, r.bottom - r.top, data), via_screen


def _btn_white_ratio(shot, btn):
    x0, x1 = btn.l + int(btn.w * 0.30), btn.r - int(btn.w * 0.30)
    cy = (btn.t + btn.b) // 2
    half = max(4, int(btn.ht * 0.24))
    y0, y1 = max(0, cy - half), min(shot.h, cy + half)
    tot = hit = 0
    for y in range(y0, y1):
        for x in range(x0, x1):
            p = shot.px(x, y)
            tot += 1
            if p[0] >= 225 and p[1] >= 225 and p[2] >= 225:
                hit += 1
    return (hit / tot) if tot else 0.0


def _pt_screen_center(root, c):
    rr = window_rect(root)
    return rr.left + (c.l + c.r) // 2, rr.top + (c.t + c.b) // 2


def _find_min_close(s):
    ck = close_key(s)
    if ck is None:
        return None, None
    mins = [c for c in vis(s) if c.cls == "Static" and abs(c.t - ck.t) <= 2
            and abs(c.w - ck.w) <= 2 and abs(c.ht - ck.ht) <= 2
            and 0 <= ck.l - c.r <= LAYOUT.px(24)]
    return (mins[0] if len(mins) == 1 else None), ck


def check_main_btn_hover_text(root, pid):
    """主按钮 hover 与离开 hover 两态都必须同时保住底色胶囊与白字（合成坐标驱动生产 tick）。"""
    s0 = snap(root)
    btn = next((c for c in vis(s0) if c.cls == "Static" and is_pill(c, LAYOUT)), None)
    if btn is None:
        fail("hover-btn: 找不到主按钮")
        return
    hover_c = COLORS["PT_ColorBtnHover"]
    fill_c = COLORS["PT_ColorFill"]

    def is_hb(p):
        return all(abs(p[i] - hover_c[i]) <= 6 for i in range(3))

    def is_fb(p):
        return all(abs(p[i] - fill_c[i]) <= 6 for i in range(3))

    sx, sy = _pt_screen_center(root, btn)
    try:
        probe_roundtrip(pid, 0)
        for tag, px_pos, pred in (("悬停态", (sx, sy), is_hb), ("离开悬停后", (-20000, -20000), is_fb)):
            probe_roundtrip(pid, 1, px_pos[0], px_pos[1], 0)
            time.sleep(0.2)
            shot, scr = grab_fresh_shot(root, pid)
            if shot is None or not scr:
                print(f"skip   hover-btn[{tag}]: 未读屏")
                continue
            edge_px = list(pill_band(shot, btn, btn.l + 6, btn.l + 14))
            bg_r = sum(1 for p in edge_px if pred(p)) / len(edge_px) if edge_px else 0.0
            wr = _btn_white_ratio(shot, btn)
            if bg_r < 0.7:
                fail(f"hover-btn[{tag}]: 按钮底色未切到对应状态（边缘匹配占比 {bg_r:.0%}）")
            else:
                ok(f"hover-btn[{tag}]: 按钮底色切换到位（边缘匹配 {bg_r:.0%}）")
            if wr < 0.015:
                fail(f"hover-btn[{tag}]: 主按钮白字像素消失（中部近白像素占比 {wr:.2%}）")
            else:
                ok(f"hover-btn[{tag}]: 主按钮白字在位（中部近白占比 {wr:.1%}）")
    finally:
        probe_restart(pid)


def check_caption_hover(root, pid):
    """最小化与关闭键悬停时底色高亮且离开即恢复；最小化用浅灰底、关闭键用错误红底白字。"""
    mn, ck = _find_min_close(snap(root))
    if mn is None or ck is None:
        fail(f"cap-hover: 未定位到最小化/关闭键（min={mn is not None}, close={ck is not None}）")
        return
    cap_hc = COLORS.get("PT_ColorCapHover", (0xE5, 0xE5, 0xE5))
    close_c = COLORS["PT_ColorError"]
    try:
        probe_roundtrip(pid, 0)
        for tag, ctl, hc in (("最小化", mn, cap_hc), ("关闭", ck, close_c)):
            def near_hc(p):
                return all(abs(p[i] - hc[i]) <= 5 for i in range(3))

            sx, sy = _pt_screen_center(root, ctl)
            probe_roundtrip(pid, 1, sx, sy, 0)
            time.sleep(0.18)
            shot, scr = grab_fresh_shot(root, pid)
            if shot is None or not scr:
                print(f"skip   cap-hover[{tag}]: 未读屏")
                continue
            bg_ref = shot.px(LAYOUT.px(200), LAYOUT.px(20))
            inner = [shot.px(x, y) for y in range(max(0, ctl.t + 4), min(shot.h, ctl.b - 4))
                     for x in range(max(0, ctl.l + 4), min(shot.w, ctl.r - 4))]
            hr = sum(1 for p in inner if near_hc(p)) / len(inner) if inner else 0.0
            if hr < 0.35:
                fail(f"cap-hover[{tag}]: 悬停底色未出现（悬停色像素占比 {hr:.1%}）")
            else:
                ok(f"cap-hover[{tag}]: 悬停底色出现（占比 {hr:.0%}）")
            if ctl is ck:
                # ClearType 子像素使白字峰值带 R 偏低色偏（实测 (236,255,255)），红底 G/B 仅 43/28 ⇒ 卡 G、B ≥248
                w_cnt = sum(1 for p in inner if p[1] >= 248 and p[2] >= 248)
                if w_cnt < 4:
                    fail(f"cap-hover[{tag}]: 悬停态叉号白字不可见（白像素 {w_cnt}）")
                else:
                    ok(f"cap-hover[{tag}]: 悬停态叉号白字在位（白像素 {w_cnt}）")

            probe_roundtrip(pid, 1, -20000, -20000, 0)
            time.sleep(0.18)
            shot2, scr2 = grab_fresh_shot(root, pid)
            if shot2 is None or not scr2:
                print(f"skip   cap-leave[{tag}]: 未读屏")
                continue
            inner2 = [shot2.px(x, y) for y in range(max(0, ctl.t + 4), min(shot2.h, ctl.b - 4))
                      for x in range(max(0, ctl.l + 4), min(shot2.w, ctl.r - 4))]
            hr2 = sum(1 for p in inner2 if near_hc(p)) / len(inner2) if inner2 else 1.0
            corners = [shot2.px(ctl.l + 5, ctl.t + 5), shot2.px(ctl.r - 6, ctl.t + 5),
                       shot2.px(ctl.l + 5, ctl.b - 6), shot2.px(ctl.r - 6, ctl.b - 6)]
            bg_ok = all(all(abs(p[i] - bg_ref[i]) <= 5 for i in range(3)) for p in corners)
            if hr2 >= 0.05 or not bg_ok:
                fail(f"cap-leave[{tag}]: 离开悬停后底色未恢复（残留悬停色 {hr2:.1%}, 背景吻合={bg_ok}）")
            else:
                ok(f"cap-leave[{tag}]: 离开悬停后底色恢复")
    finally:
        probe_restart(pid)


def check_hand_cursor(root, pid, mode):
    """悬停手型光标必须覆盖欢迎页全部可点控件：主按钮、−/×、勾选框（BUTTON 类）、协议行两枚链接、
    更改链路与编辑行的浏览/取消；纯文本标签（「和」连接词、版本行）与离开窗口区一律箭头。
    ✓ 判定只读样本线程回执的光标两列（进程外读不到样本线程光标），
    ✗ 控件定位只按类名 + 几何（文案随界面语言变，行内取「最右」一类几何锚点）。
    ✓ mode 非 "installer" 时跳过「协议行 / 更改 / 编辑行」腿（卸载欢迎页没有协议链接，完成页第 6 行的行内静态是勾选框文字标签，不是链接）。"""

    def probe_cursor_at(x, y):
        parts = probe_roundtrip(pid, 1, int(x), int(y), 0)
        if len(parts) < 8:
            return None, parts
        if parts[6] == 0 or parts[7] == 0:
            return None, parts  # 光标句柄为 0 = 取证失败，✗ 不得拿「两 0 相等」冒充手型命中
        return parts[6] == parts[7], parts

    def row_statics(y):
        return sorted((c for c in vis(snap(root)) if c.cls == "Static" and abs(c.t - y) <= LAYOUT.px(2) and c.w > 0), key=lambda c: c.l)

    def _dbg_echo(sx, sy, ctl):
        # ✓ 光标腿失败必须回显注入坐标、控件几何与进程外 WindowFromPoint 命中对比：
        #   本机混合 DPI 会让同一脚本在 dpi120/dpi97 两态漂移，无此现场则「命中偏移」类失败无法归因。
        bits = [f"inject=({sx},{sy})", f"ctl={ctl.h} t={ctl.t} l={ctl.l} w={ctl.w}", f"dpi={LAYOUT.dpi}"]
        try:
            wf = WindowFromPoint(wt.POINT(int(sx), int(sy)))
            bits.append(f"pyWFP={wf}(==ctl:{wf == ctl.h})")
        except Exception as e:
            bits.append(f"pyWFP!{e}")
        return " ".join(bits)

    def expect(tag, ctl, want_hand):
        # ✓ 每腿先打远点清场：断言的光标必须由本次注入的状态翻转产生。
        #   依据：PostMessage 的点击会让系统向根对话框派发 WM_SETCURSOR 置回箭头，
        #   若不清场，上一腿残留的 LH=1 会让本腿 Drive 无翻转、跳过 SetCursor，读到的就是残留态。
        probe_cursor_at(-20000, -20000)
        sx, sy = _pt_screen_center(root, ctl)
        hand, parts = probe_cursor_at(sx, sy)
        if hand is None:
            fail(f"hand-cursor[{tag}]: 光标取证无效（回执缺列或句柄为 0）{parts}")
        elif hand == want_hand:
            ok(f"hand-cursor[{tag}]: {'手型' if want_hand else '箭头'}符合")
        else:
            fail(f"hand-cursor[{tag}]: 期望{'手型' if want_hand else '箭头'}，实际{'手型' if hand else '箭头'} | {_dbg_echo(sx, sy, ctl)}")

    try:
        probe_roundtrip(pid, 0)
        s0 = snap(root)
        btn = next((c for c in vis(s0) if c.cls == "Static" and is_pill(c, LAYOUT)), None)
        if btn is None:
            fail("hand-cursor: 找不到主按钮")
            return
        expect("主按钮", btn, True)
        mn, ck = _find_min_close(s0)
        if mn is not None:
            expect("最小化", mn, True)
        else:
            fail("hand-cursor[最小化]: 未定位到控件")
        if ck is not None:
            expect("关闭键", ck, True)
        else:
            fail("hand-cursor[关闭键]: 未定位到控件")
        chks = [c for c in vis(snap(root)) if c.cls == "Button"]
        if not chks and mode != "done":
            # ✓ 完成页豁免：卸载器完成页没有勾选框（数据勾选在欢迎页），BUTTON 类腿只在两页有勾选框时才是硬覆盖项
            fail("hand-cursor: 页面上没有 Button 类勾选框（BUTTON 类腿失去覆盖）")
        for c in chks:
            # 禁用勾选框（无应用数据可删）按「灰=不可点」保持箭头
            expect(f"勾选框#{c.h & 0xFFFF:04x}", c, bool(c.en))
        if mode == "installer":
            # 协议行按几何取三枚内容宽小静态（勾后顺序 = 协议 / 和 / 隐私）：
            #   提示行与版本行都是全宽框，被宽度过滤天然排除；「和」是普通标签，必须保持箭头
            row5 = [c for c in row_statics(LAYOUT.PT_Y_ROW5) if c.w <= LAYOUT.px(120)]
            if len(row5) != 3:
                fail(f"hand-cursor[协议行]: 行内应为三枚小静态（协议/和/隐私），实际 {len(row5)}")
            else:
                expect("协议链接", row5[0], True)
                expect("和标签", row5[1], False)
                expect("隐私链接", row5[2], True)
            row6 = row_statics(LAYOUT.PT_Y_ROW6)
            if len(row6) >= 2:
                expect("更改", row6[-1], True)
                click(row6[-1].h)
                time.sleep(0.25)
                edit_row = row_statics(LAYOUT.PT_Y_ROW6)
                if len(edit_row) >= 2:
                    expect("浏览", edit_row[-2], True)
                    expect("取消", edit_row[-1], True)
                else:
                    fail(f"hand-cursor[编辑行]: 展开后行内静态不足两枚（{len(edit_row)}）")
                cancel = row_statics(LAYOUT.PT_Y_ROW6)
                if cancel:
                    click(cancel[-1].h)  # 行内最右 = 取消，收起编辑行恢复展示态
                    time.sleep(0.2)
        ver = next((c for c in vis(snap(root)) if c.cls == "Static" and c.w == LAYOUT.PT_WIN_W
                    and c.ht == LAYOUT.PT_H_VERSION and abs(c.t - LAYOUT.PT_Y_VERSION) <= 2), None)
        if ver is not None:
            expect("版本标签", ver, False)
        hand, parts = probe_cursor_at(-20000, -20000)
        if hand is None:
            fail(f"hand-cursor[离窗]: 光标取证无效 {parts}")
        elif hand:
            fail("hand-cursor[离窗]: 指针离开控件区后仍是手型（恢复腿失守）")
        else:
            ok("hand-cursor[离窗]: 离开后回箭头")
    finally:
        probe_restart(pid)


def check_loc_edit(root, pid):
    """「更改」= 行内编辑：编辑框必须预填当前安装位置、可手输、失焦自动回写、取消还原、非法路径拒绝并留提示。

    ✓ 全程不弹文件对话框：nsDialogs 的弹窗编辑框恒隐藏（实测 vis=0），既看不到现值也无法手输，
      判据只认行内编辑这条腿。
    """
    WM_SETTEXT, WM_GETTEXT = 0x000C, 0x000D
    get_txt = _proto(user32.SendMessageW, wt.LPARAM, wt.HWND, wt.UINT, wt.WPARAM, wt.LPWSTR)
    set_txt = _proto(user32.SendMessageW, wt.LPARAM, wt.HWND, wt.UINT, wt.WPARAM, ctypes.c_wchar_p)

    def read_edit(h):
        buf = ctypes.create_unicode_buffer(512)
        get_txt(wt.HWND(h), WM_GETTEXT, 512, buf)
        return buf.value

    def write_edit(h, v):
        _proto(user32.SendMessageW, wt.LPARAM, wt.HWND, wt.UINT, wt.WPARAM, ctypes.c_wchar_p)
        user32.SendMessageW(wt.HWND(h), WM_SETTEXT, 0, v)

    def note_texts():
        """提示行（$PT_hNote）的可见文字：复用 note_of 的唯一口径（PT_Y_NOTE 全宽高框），
        ✗ 不得按内容关键词定位（文案随界面语言变），✗ 也不得按协议行 y 找（提示行在 314，协议行在 468）。"""
        n = note_of(snap(root))
        return [n.text] if n is not None else []

    def dump_note_row():
        for c in snap(root):
            if c.cls == "Static" and abs(c.t - LAYOUT.PT_Y_NOTE) <= LAYOUT.px(6):
                print(f"  note-row: t={c.t} yNote={LAYOUT.PT_Y_NOTE} vis={c.vis} w={c.w} ht={c.ht} text={c.text!r}")
    # ✓ 控件一律按几何选（展示行 = 恰好两枚静态：左为路径标签、右为「更改」链接），文案只作断言期望
    def row6_statics(s):
        return sorted((c for c in vis(s) if c.cls == "Static"
                       and abs(c.t - LAYOUT.PT_Y_ROW6) <= LAYOUT.px(2)), key=lambda c: c.l)
    s0 = snap(root)
    r6 = row6_statics(s0)
    if len(r6) < 2:
        fail(f"locedit: 展示行静态不足两枚（{len(r6)}）")
        return
    ch = r6[-1]
    orig = r6[0]
    orig_text = orig.text
    click(ch.h)
    time.sleep(0.3)

    def edit_of():
        e = next((c for c in vis(snap(root)) if c.cls == "Edit"), None)
        return e

    def statics_at_row6():
        return [c for c in vis(snap(root)) if c.cls == "Static" and abs(c.t - LAYOUT.PT_Y_ROW6) <= LAYOUT.px(2)]

    e = edit_of()
    if e is None:
        fail("locedit: 点「更改」后没有出现编辑框")
        return
    cur = read_edit(e.h)
    INSTDIR_DEFAULT = cur
    # 编辑框预填现值（大小写无关，兼容注册表旧值大小写差异）
    if not cur or cur.lower() != orig_text.replace("安装位置：", "").strip().lower():
        fail(f"locedit: 编辑框未预填当前安装位置（编辑=[{cur}] 展示行=[{orig_text}]）")
    else:
        ok(f"locedit: 编辑框预填现值 [{cur}]")
    # ✓ 编辑态静态恰好两枚（浏览/取消）即结构正确：「确定」若复活会成第三枚，计数天然覆盖该判据
    links = statics_at_row6()
    if len(links) != 2:
        fail(f"locedit: 编辑行链接应为两枚（浏览/取消），实际 {len(links)}：{sorted(c.text for c in links)}")
    if any(t.strip() for t in note_texts()):
        fail(f"locedit: 进入编辑态前提示行应为空，实际 {note_texts()}")

    # 两枚链接（浏览/取消）的横向间隙必须等于设计 12 逻辑像素（±4 容差）
    # ✓ len<2 必须 fail：静默跳过 = 「浏览没建出来」也能走完版式腿
    row = sorted(links, key=lambda c: c.l)
    if len(row) < 2:
        fail(f"locedit: 编辑行链接少于两枚（{sorted(c.text for c in links)}）")
    else:
        gap1 = row[1].l - row[0].r
        want = LAYOUT.px(12)
        if abs(gap1 - want) <= 4:
            ok(f"locedit: 链接间隙 {gap1}px ≈ 设计 {want}px")
        else:
            fail(f"locedit: 链接间隙异常（{gap1}px，期望 {want}±4）")
        # ✓ 整行（编辑框 + 两链接）横向居中：三段坐标由 PT_CenterX 一次算出，
        #   只断间隙防不住「整体偏右」——居中轴取主窗中线 ±6px（无框窗外框 = 客户区）
        wr = window_rect(root)
        lo = min(e.l, row[0].l)
        hi = max(e.r, row[-1].r)
        off = (lo + hi) // 2 - (wr.right - wr.left) // 2
        if abs(off) <= 6:
            ok(f"locedit: 编辑行整体居中（偏移 {off}px）")
        else:
            fail(f"locedit: 编辑行整体不居中（偏移 {off}px，容差 ±6）")

    # ✗ 不得在审计里真点「浏览」：模态框会挂停页面定时器，探针 .done 握手随之停摆自死锁。
    #   弹框与「关闭后存活」两条回归由独立脚本 tools/local/nsis-browse-probe.py 从进程外驱动。

    # 非法路径 → 失焦自动确认必须拒绝：编辑行保持打开、提示行写红字
    write_edit(e.h, "relative/path")
    probe_roundtrip(pid, 6)  # 探针置失焦标志，驱动 PT_ChromeTick 走提交
    time.sleep(0.3)
    if edit_of() is None:
        fail("locedit: 非法路径竟被接受（编辑行已收起）")
    elif not any(t.strip() for t in note_texts()):
        fail(f"locedit: 非法路径被拒但提示行没有给出拒绝文案，实际 {note_texts()}")
        dump_note_row()
    else:
        ok("locedit: 非法路径失焦被拒并给出提示")
        # 取消还原：编辑行最右一枚静态
        canc = sorted(statics_at_row6(), key=lambda c: c.l)
        if not canc:
            fail("locedit: 取消还原前编辑行静态消失")
            return
        click(canc[-1].h)
        time.sleep(0.3)
        if edit_of() is not None:
            fail("locedit: 取消后编辑行未收起")
        else:
            ok("locedit: 取消还原编辑行")
        # 合法路径 → 失焦自动确认回写展示行（收起后展示行最右 = 「更改」链接）
        r = row6_statics(snap(root))
        if len(r) < 2:
            fail(f"locedit: 还原后展示行静态不足两枚（{len(r)}）")
            return
        click(r[-1].h)
        time.sleep(0.3)
        e = edit_of()
        write_edit(e.h, r"D:\TestLoc")
        probe_roundtrip(pid, 6)
        time.sleep(0.3)
        s2 = snap(root)
        r2 = row6_statics(s2)
        row = r2[0] if len(r2) >= 2 else None
        if edit_of() is None and row is not None and row.text.lower().endswith(r"d:\testloc"):
            ok("locedit: 合法路径失焦后回写展示行")
        else:
            fail(f"locedit: 合法路径未被回写（展示行=[{row.text if row else None}]）")
        # 恢复原路径，避免影响后续场景；✗ 不得用截自 SS_PATHELLIPSIS 标签的显示文本来恢复
        #   （截断串写回会把居中重排后的行宽改变，版式「各状态一致」判据随之假红）
        r = row6_statics(snap(root))
        if len(r) < 2:
            fail(f"locedit: 回写后展示行静态不足两枚（{len(r)}），无法恢复原路径")
            return
        click(r[-1].h)
        time.sleep(0.3)
        e = edit_of()
        write_edit(e.h, INSTDIR_DEFAULT)
        probe_roundtrip(pid, 6)
        time.sleep(0.3)


def check_caption_drag(root, pid):
    """按住顶部标题区可拖动窗口，松键即停，按住最小化/关闭键位置拖动不动窗。"""
    r0 = window_rect(root)
    orig_l, orig_t = r0.left, r0.top
    cap_h = LAYOUT.px(LAYOUT.c.get("PT_CAPTION_H", 52))
    x0, y0 = r0.left + (r0.right - r0.left) // 4, r0.top + cap_h // 2
    mn, ck = _find_min_close(snap(root))
    try:
        probe_roundtrip(pid, 0)
        probe_roundtrip(pid, 1, x0, y0, 0x8000)
        for i in (1, 2, 3):
            probe_roundtrip(pid, 1, x0 + 40 * i, y0 + 25 * i, 0x8000)
        r1 = window_rect(root)
        err_l, err_t = (r1.left - orig_l) - 120, (r1.top - orig_t) - 75
        if abs(err_l) <= 10 and abs(err_t) <= 10 and (abs(r1.left - orig_l) > 40):
            ok(f"drag: 按住标题区拖动到位（位移 {r1.left - orig_l:+d},{r1.top - orig_t:+d}）")
        else:
            fail(f"drag: 按住标题区拖动位移异常（期望 +120,+75，实际 {r1.left - orig_l:+d},{r1.top - orig_t:+d}）")

        cur_x, cur_y = x0 + 120, y0 + 75
        probe_roundtrip(pid, 1, cur_x, cur_y, 0)
        probe_roundtrip(pid, 1, cur_x + 80, cur_y + 50, 0)
        r2 = window_rect(root)
        if abs(r2.left - r1.left) <= 5 and abs(r2.top - r1.top) <= 5:
            ok("drag: 松开左键后窗口停住不再跟随")
        else:
            fail(f"drag: 松开左键后窗口仍在移动（{r1.left},{r1.top} → {r2.left},{r2.top}）")

        if mn is not None:
            bx, by = _pt_screen_center(root, mn)
            probe_roundtrip(pid, 1, bx, by, 0x8000)
            probe_roundtrip(pid, 1, bx + 60, by + 40, 0x8000)
            r3 = window_rect(root)
            probe_roundtrip(pid, 1, bx + 60, by + 40, 0)
            if abs(r3.left - r2.left) <= 6 and abs(r3.top - r2.top) <= 6:
                ok("drag: 从最小化键按下拖动不移动窗口")
            else:
                fail(f"drag: 从最小化键按下竟拖动窗口（{r2.left},{r2.top} → {r3.left},{r3.top}）")
    finally:
        SetWindowPos(root, None, orig_l, orig_t, 0, 0, 0x15)
        probe_restart(pid)


def handle_box(mb, pid, out_dir, prefix, where):
    """接住冒出来的对话框。✓ fail-write 腿的内核写失败框（Abort/Retry/Ignore 三键）是预期形态：
      点 Ignore 交回 PT_CHK_FILE 显式 Abort——测的正是这条接线，✗ 不点 Retry（会循环弹框）。
      其余任何框都按「不应出现确认框」判红。"""
    global any_box, kernel_box_hits, kernel_box_dismissed
    if kernel_box_dismissed == mb and IsWindowVisible(mb):
        return  # Ignore 已投递、框还没消失的窗口期
    btns = [text(h) for h in children(mb) if class_name(h) == "Button"]
    named = sum(1 for b in btns if any(k in b for k in ("Abort", "Retry", "Ignore", "中止", "重试", "忽略")))
    if expect_kernel_box and named >= 3:
        kernel_box_hits += 1
        if kernel_box_hits > 1:
            fail(f"{where}: 内核写失败框第二次冒出（{kernel_box_hits} 次）——Ignore 没有生效")
            return
        ok(f"{where}: 内核写失败框出现（Abort/Retry/Ignore 三键齐全），点 Ignore 交回 PT_CHK_FILE")
        save_shot(mb, os.path.join(out_dir, f"{prefix}-kernelbox.png"), pid)
        kernel_box_dismissed = mb
        PostMessage(mb, WM_COMMAND, 5, 0)
        return
    any_box = True
    items = " | ".join(t for t in (text(h) for h in children(mb)) if t)
    fail(f"{where}: 冒出了对话框 title=[{text(mb)}] items=[{items}]")
    save_shot(mb, os.path.join(out_dir, f"{prefix}-box.png"), pid)
    PostMessage(mb, WM_COMMAND, 1, 0)


def check_box(where, pid, root, out_dir, prefix):
    mb = message_box_of(pid, root)
    if mb is not None:
        handle_box(mb, pid, out_dir, prefix, where)


def wait_state(names, timeout_ms, root, proc, seen, out_dir, prefix):
    """轮询等状态迁移。

    ✓ 等待期间冒出的框必须当场接住：BADWRITE 的内核写失败框只在等待期间存在，漏接会把「全程无对话框」假绿。
    ✓ installing 首次目击即返回：% 胶囊只在进度页存在，而真卸载进度可短于 150ms，加稳定窗会漏掉 installing。
    ✓ done/failed 候选须连续保持 ≥150ms 才采纳：这两个状态后续要截图与点按钮，不能落在换页中间帧上。
    """
    deadline = time.time() + timeout_ms / 1000
    cand = None
    cand_since = 0.0
    while time.time() < deadline:
        if proc.exited():
            print(f"exit   code={proc.exit_code()}")
            return "exited"
        mb = message_box_of(proc.pid, root)
        if mb is not None:
            handle_box(mb, proc.pid, out_dir, prefix, "wait")
        st = state_of(snap(root), seen)
        if st in names:
            if st == "installing":
                return st
            now = time.time()
            if st != cand:
                cand, cand_since = st, now
            elif (now - cand_since) * 1000 >= 150:
                return st
        else:
            cand = None
        time.sleep(0.05)
    return "timeout"


# ── 诱饵看门狗：诱饵一退出就再拉一个，复现「结束后又被拉起」的程序 ──────────────
class Watchdog:
    def __init__(self, decoy):
        self.stop = threading.Event()
        self.last = None
        self.thread = threading.Thread(target=self._run, args=(decoy,), daemon=True)

    def _run(self, decoy):
        while not self.stop.is_set():
            self.last = subprocess.Popen([decoy, "-n", "120", "127.0.0.1"], creationflags=0x08000000)
            self.last.wait()

    def start(self):
        self.thread.start()

    def halt(self):
        self.stop.set()
        for pid in pids_named(DECOY_NAME):
            kill_pid(pid)
        self.thread.join(5)
        if self.thread.is_alive() and self.last is not None:
            self.last.kill()

# ── 主流程 ───────────────────────────────────────────────────────────────────
def parse_args():
    ap = argparse.ArgumentParser(description="NSIS 单页安装器 / 卸载器的本机验收")
    ap.add_argument("--exe")
    ap.add_argument("--out")
    ap.add_argument("--preflight", action="store_true", help="只探测读屏通道是否可用（全黑=锁屏/显示关闭，exit 3）")
    ap.add_argument("--prefix", default="audit")
    ap.add_argument("--mode", choices=["installer", "uninstaller"], default="installer")
    ap.add_argument("--decoy", default="")
    ap.add_argument("--guard", action="store_true")
    ap.add_argument("--check-data", action="store_true", help="卸载器：先勾上「删除应用程序数据」再走流程")
    ap.add_argument("--data-marker", default="", help="卸载器结束后读这个文件，内容须为 1（勾选）/ 0（未勾选）")
    ap.add_argument("--kill-fail", action="store_true", help="配合 --decoy：看门狗反复拉起诱饵，复现「结束运行中的程序」失败")
    ap.add_argument("--no-shots", action="store_true")
    ap.add_argument("--close-at", choices=["welcome", "installing", "done"], default="")
    ap.add_argument("--expect-btn-text", nargs="+", default=[],
                    help="欢迎页主按钮文字须命中候选之一（双语言样本按系统选语言的腿可给多个候选；只作断言，不作定位）")
    ap.add_argument("--ui-interact", action="store_true",
                    help="欢迎页经隔离样本探针驱动悬停态并核对像素（不移动真鼠标，不能与 --close-at 同用）")
    ap.add_argument("--args", default="", help="样本的额外启动参数，如 /NS")
    ap.add_argument("--gone", default="", help="卸载正常结束后该目录必须消失（轮询至多 10s）")
    ap.add_argument("--expect-kernel-box", action="store_true",
                    help="fail-write 腿：允许内核 File 写失败 Abort/Retry/Ignore 框并点 Ignore 接住")
    args = ap.parse_args()
    if not args.preflight and (not args.exe or not args.out):
        ap.error("--exe / --out 必填（--preflight 除外）")
    # ✓ 路径必须绝对化反斜杠形态：NSIS GetOptions 按「含 / 的片段」匹配旗标，
    #   正斜杠相对路径里的目录段（如 /PeriTrayProto）会被卸载器误吃成旗标 ⇒ 无窗口静默跑完
    if args.exe:
        args.exe = os.path.normpath(os.path.abspath(args.exe))
    if args.decoy:
        args.decoy = os.path.normpath(os.path.abspath(args.decoy))
    if args.data_marker:
        args.data_marker = os.path.normpath(os.path.abspath(args.data_marker))
    if args.out:
        args.out = os.path.normpath(os.path.abspath(args.out))
    return args


def desktop_alive():
    """桌面中心 64×64 采样有任一非零字节才算读屏可用。
    ✓ 锁屏 / 显示关闭时 BitBlt 出全黑帧，render / pill 会整批假红——不如先判环境不可用退出。"""
    cx, cy = GetSystemMetrics(0) // 2 - 32, GetSystemMetrics(1) // 2 - 32
    data = _capture(64, 64, lambda mdc: BitBlt(mdc, 0, 0, 64, 64, GetWindowDC(None), cx, cy, SRCCOPY | CAPTUREBLT))
    return data is not None and any(data)


def newest_un_copy(exclude):
    """卸载器临时副本里最新的那个（启动器可能被拉起过多次）。"""
    best, best_t = None, 0
    for pid in un_copies(exclude):
        pr = Proc(pid)
        t = pr.create_time()
        pr.close()
        if t > best_t:
            best, best_t = pid, t
    return best


def run(args):
    """走完整流程，返回 (退出码, 流程是否走通)。失败项累在 fails 里。"""
    global LAYOUT
    pre_un = un_copies([])
    decoy = watch = proc = None
    try:
        if args.kill_fail:
            watch = Watchdog(args.decoy)
            watch.start()
            deadline = time.time() + 10
            while not pids_named(DECOY_NAME) and time.time() < deadline:
                time.sleep(0.1)
            decoy_pids = pids_named(DECOY_NAME)
            print(f"watchdog decoy={decoy_pids}")
        elif args.decoy:
            decoy = subprocess.Popen([args.decoy, "-n", "120", "127.0.0.1"], creationflags=0x08000000)
            time.sleep(0.4)
            print(f"decoy started pid={decoy.pid}")

        launch_args = [args.exe] + (args.args.split() if args.args else [])
        popen = subprocess.Popen(launch_args)
        pid = popen.pid
        proc = Proc(pid)
        root = None

        # 卸载器会把自己复制到临时目录再从副本运行：主窗口属于副本进程
        deadline = time.time() + 25
        while root is None and time.time() < deadline:
            time.sleep(0.1)
            if args.mode == "uninstaller":
                newest = newest_un_copy(pre_un)
                if newest:
                    proc.close()
                    proc = Proc(newest)
                    pid = newest
            root = main_visible(pid)
        if root is None:
            alive = not proc.exited()
            print(f"no window（进程存活={alive}{' code=' + str(proc.exit_code()) if not alive else ''}）")
            return 1, False

        # ✓ 主窗一律临时置 TOPMOST（NOACTIVATE，不抢焦点不挪鼠标）：
        #   桌面被 IDE 大窗 / 残留系统对话框盖住时 WindowFromPoint 判遮挡，
        #   读屏腿全灭、render / pill 判据静默空转；进程结束窗口自毁，收尾仍显式还原。
        global topmost_hwnd
        if SetWindowPos(root, ctypes.c_void_p(-1), 0, 0, 0, 0, 0x1 | 0x2 | 0x10):
            topmost_hwnd = root

        # ✓ 换算基准从主窗口物理宽度反推，✗ 不得用 GetDpiForWindow：
        #   依据：UI 尺寸由内核模板 DLU × 系统字体单位决定；混合 DPI 桌面（system 96 + 屏 120）
        #   下 GetDpiForWindow 给出屏幕值，而布局按系统值，期望全体错位。
        rr = window_rect(root)
        base_w = Layout.dpi_from_window(rr.right - rr.left)
        LAYOUT = Layout(base_w)
        print(f"dpi    {LAYOUT.dpi}（窗口宽 {rr.right - rr.left} 反推 → 逻辑 → 物理）")
        time.sleep(1.2)
        seen = {}
        states = {}
        s = snap(root)
        st = state_of(s, seen)
        states[st] = s
        print(f"state  {st}")
        shot = save_shot(root, os.path.join(args.out, f"{args.prefix}-{st}.png"), pid)
        check_render(st, s, shot, retry=lambda p=os.path.join(args.out, f"{args.prefix}-{st}.png"): save_shot(root, p, pid))
        if st == "welcome":
            check_pill("welcome", s, shot, "primary")
            if args.mode == "installer":
                check_location_row("welcome", s, shot)
        if args.ui_interact and st == "welcome":
            check_main_btn_hover_text(root, pid)
            check_caption_hover(root, pid)
            check_hand_cursor(root, pid, args.mode)
            check_caption_drag(root, pid)
            if args.mode == "installer":
                check_loc_edit(root, pid)
                # 交互检查会真实改写 $INSTDIR 与展示行，welcome 快照必须重拍，
                # ✗ 不得拿检查前的旧快照与安装页比版式
                states[st] = snap(root)
        check_box("welcome", pid, root, args.out, args.prefix)

        if args.close_at == "welcome":
            click(close_key(s).h)
            # 欢迎页点叉号 = 用户中止：退出码 1
            expect_exit("close@welcome", 1, 5000, proc)
            return (2 if fails else 0), True

        if args.check_data:
            cb = next((c for c in vis(s) if c.cls == "Button" and c.t == LAYOUT.PT_Y_ROW6), None)
            if cb is None:
                fail("welcome: 没找到「删除应用程序数据」复选框")
            else:
                click(cb.h)
                time.sleep(0.2)

        if decoy is not None:
            # 点击前诱饵必须活着：「结束后继续」才有被测对象（诱饵自己先退出会让后面的检查空过）
            if decoy.poll() is not None:
                fail(f"decoy: 点击前诱饵已退出 code={decoy.returncode}")
            else:
                ok(f"decoy: 点击前诱饵在运行 pid={decoy.pid}")

        # 主按钮：最上层的胶囊尺寸 Static（文字层），不按文案定位
        btn = next((c for c in vis(s) if c.cls == "Static" and is_pill(c, LAYOUT)), None)
        if btn is None:
            fail("welcome: 没找到主按钮")
            return 1, False
        if args.expect_btn_text:
            if btn.text in args.expect_btn_text:
                ok(f"welcome: 主按钮文字 = 「{btn.text}」")
            else:
                fail(f"welcome: 主按钮文字应命中 {args.expect_btn_text}，实际「{btn.text}」")

        if args.kill_fail:
            # 强杀失败：诱饵被结束后由看门狗立刻拉起 ⇒ 复查仍在运行。期望：停在欢迎页、提示行出红字、不弹窗
            click(btn.h)
            time.sleep(1.5)
            s1 = snap(root)
            st1 = state_of(s1, seen)
            if st1 != "welcome":
                fail(f"killfail: 首次点击后离开了欢迎页（state={st1}）")
            else:
                ok("killfail: 首次点击后停在欢迎页")
            check_box("killfail", pid, root, args.out, args.prefix)
            n = note_of(s1)
            if n is None:
                fail("killfail: 提示行缺失")
            elif n.text == "":
                fail("killfail: 提示行没有给出文字")
            else:
                ok(f"killfail: 提示行文字 = 「{n.text}」")
            shot1 = save_shot(root, os.path.join(args.out, f"{args.prefix}-killfail.png"), pid)
            check_render("killfail", s1, shot1, retry=lambda p=os.path.join(args.out, f"{args.prefix}-killfail.png"): save_shot(root, p, pid))
            if n is not None and shot1 is not None and shot_screen:
                # 红字判据：提示行矩形内必须有接近 PT_ColorError 的像素（谓词从 nsh 色值派生）
                red = sum(1 for p in ctl_shot(shot1, n, 1) if is_err(p))
                if red > 0:
                    ok(f"killfail: 提示行为红字（红色像素 {red} 个）")
                else:
                    fail("killfail: 提示行里没有红色像素")
            elif shot1 is not None:
                print("skip   killfail: 窗口被遮挡，截图不是读屏，红字像素未检")
            # 存活的必须是新 pid：旧进程确已被结束、看门狗又拉起一个，才是「结束后复查仍在运行」
            alive = pids_named(DECOY_NAME)
            fresh = [p for p in alive if p not in decoy_pids]
            if not alive:
                fail("killfail: 诱饵没有起来")
            elif not fresh:
                fail(f"killfail: 诱饵还是原来的进程（pid={alive}），没有被结束")
            else:
                ok(f"killfail: 旧诱饵已被结束，看门狗拉起了新进程（{decoy_pids} → {fresh}）")
            states["killfail"] = s1
            # 用户手动关掉程序后再点一次：期望提示行清空、流程照常走完
            watch.halt()
            alive = pids_named(DECOY_NAME)
            if alive:
                fail(f"killfail: 收不掉诱饵（pid={alive}）")
            btn = next((c for c in vis(snap(root)) if c.cls == "Static" and is_pill(c, LAYOUT)), None)

        click(btn.h)
        t0 = time.time()
        st = wait_state(["installing", "done", "failed"], 4000, root, proc, seen, args.out, args.prefix)
        print(f"state  {st} (+{int((time.time() - t0) * 1000)}ms)")
        if st != "installing":
            fail(f"点击主按钮后没有经过安装中状态（state={st}）")
        else:
            s = snap(root)
            if state_of(s, seen) != "installing":
                if args.guard:
                    fail("installing: 目击 % 胶囊后快照时已离开进度页，无法执行 guard 注入")
                print("skip   installing 控件与像素检查：真实进度极短，快照时已离开进度页")
            else:
                states["installing"] = s
                x = close_key(s)
                if x is None:
                    fail("installing: 没有关闭键")
                elif x.en:
                    fail("installing: 关闭键仍可点")
                elif x.text != "×":
                    # ✓ 断文字不只断存在：内核切页对 id=2 SetDlgItemText 会把「取消」刷到 × 上，
                    #   销毁腿失守即在此现形（英文环境同样成立，✗ 不得比对中文「取消」）
                    fail(f"installing: 关闭键文字应为「×」，实际「{x.text}」（× 销毁腿失守）")
                else:
                    ok("installing: 关闭键已置灰")
                # 先注入再截图：截图要等窗口不被别的窗口盖住（最长 2.5s），而模拟安装 1.4s 左右就跑完，
                # 注入晚于完成页就成了在完成页上按取消，会把「安装中撤回关闭」误判成进程退出
                if args.guard:
                    # Esc 与 Alt+F4 / 任务栏关闭：对话框管理器把 Esc 翻成 WM_COMMAND(IDCANCEL)，这里直接投递同一条消息
                    PostMessage(root, WM_COMMAND, 2, 0)
                    time.sleep(0.15)
                    PostMessage(root, WM_CLOSE, 0, 0)
                    time.sleep(0.15)
                    if x is not None:
                        click(x.h)
                    time.sleep(0.2)
                    check_box("guard", pid, root, args.out, args.prefix)
                    if proc.exited():
                        fail(f"guard: 注入关闭请求后进程退出了 code={proc.exit_code()}")
                    elif state_of(snap(root), seen) == "installing":
                        ok("guard: IDCANCEL + WM_CLOSE + 点叉号 之后仍在安装")
                    else:
                        fail(f"guard: 注入后状态异常 state={state_of(snap(root), seen)}")
                if state_of(snap(root), seen) == "installing":
                    check_box("installing", pid, root, args.out, args.prefix)
                    shot = save_shot(root, os.path.join(args.out, f"{args.prefix}-installing.png"), pid)
                    if state_of(snap(root), seen) == "installing":
                        check_render("installing", s, shot, retry=lambda p=os.path.join(args.out, f"{args.prefix}-installing.png"): save_shot(root, p, pid))
                        check_pill("installing", s, shot, "progress")
                    else:
                        print("skip   pill[installing]: 截图期间进度页已翻走，不作像素判据")

        if args.close_at == "installing":
            x = close_key(snap(root))
            if x is not None:
                click(x.h)
            time.sleep(0.8)
            if proc.exited():
                fail(f"close@installing: 点叉号让进程退出了 code={proc.exit_code()}")
            else:
                ok("close@installing: 点叉号后进程仍在运行")

        st = wait_state(["done", "failed"], 15000, root, proc, seen, args.out, args.prefix)
        print(f"state  {st} (+{int((time.time() - t0) * 1000)}ms)")
        if st not in ("done", "failed"):
            fail(f"没有到达完成 / 失败页（state={st}）")
            return 1, False
        states[st] = snap(root)
        shot = save_shot(root, os.path.join(args.out, f"{args.prefix}-{st}.png"), pid)
        check_render(st, states[st], shot, retry=lambda p=os.path.join(args.out, f"{args.prefix}-{st}.png"): save_shot(root, p, pid))
        if st == "done":
            check_pill("done", states[st], shot, "primary")
        elif st == "failed":
            check_pill("failed", states[st], shot, "failed")
        check_box(st, pid, root, args.out, args.prefix)
        x = close_key(states[st])
        if x is None:
            fail(f"{st}: 没有关闭键")
        elif not x.en:
            fail(f"{st}: 关闭键仍是置灰的")
        elif x.text != "×":
            fail(f"{st}: 关闭键文字应为「×」，实际「{x.text}」（判据同 installing 腿）")
        else:
            ok(f"{st}: 关闭键已恢复可点")
        if args.decoy and not args.kill_fail:
            time.sleep(0.3)
            left = pids_named(DECOY_NAME)
            if left:
                fail(f"decoy: 运行中的程序没有被结束（pid={left}）")
            else:
                ok("decoy: 运行中的程序已被静默结束")

        # ── 版式审计：各状态承重控件矩形逐项相等 ──
        print("--- 控件矩形（物理像素，相对主窗口左上角）")
        keys = {name: key_rects(snap_) for name, snap_ in states.items()}
        for name in states:
            print(f"[{name}]")
            for prop, val in keys[name].items():
                print(f"  {prop:<5} {val}")
        names = list(states)
        for prop in ("Icon", "Title", "Sub", "Note", "Ver", "Btn"):
            vals = sorted({keys[n][prop] for n in names})
            detail = "  ".join(f"{n}={keys[n][prop]}" for n in names)
            if len(vals) != 1 or vals[0] == "":
                fail(f"版式：{prop} 在各状态不一致 / 缺失 → {detail}")
            else:
                ok(f"版式：{prop} 各状态一致 {vals[0]}")
        # ✓ 版本号常驻标签必须各态在场且文字是版本号：矩形断言只证「有整行控件」，
        #   ✗ 不得让它被任何同矩形空 Static 顶替
        ver_ok = True
        for name in names:
            verc = [c for c in vis(states[name]) if c.cls == "Static" and c.w == LAYOUT.PT_WIN_W
                    and c.ht == LAYOUT.PT_H_VERSION and c.t == LAYOUT.PT_Y_VERSION]
            if not verc or not re.match(r"^\d+\.\d+", verc[0].text):
                fail(f"版本标签：[{name}] 态不在场或非版本号文字 → {[c.text for c in verc]}")
                ver_ok = False
        if ver_ok:
            ok("版本标签：各态在场且为版本号文字")
        for prop in ("Row5", "Row6"):
            for name in names:
                vals = [v for v in keys[name][prop].split(";") if v]
                if not vals:
                    continue
                if len(vals) != 1:
                    fail(f"版式：{prop} 行内上下不齐 [{name}] → {' ; '.join(vals)}")
                else:
                    ok(f"版式：{prop} 行内上下对齐 [{name}] {vals[0]}")
            vals = sorted({keys[n][prop] for n in names if keys[n][prop]})
            if len(vals) > 1:
                fail(f"版式：{prop} 在各状态纵坐标不一致 → " + "  ".join(f"{n}={keys[n][prop]}" for n in names))
            elif len(vals) == 1:
                ok(f"版式：{prop} 各状态同一纵坐标 {vals[0]}")
        # 提示行：除强杀失败之外的各状态必须空白（版本行已去掉，这一行只承载原地提示）
        dirty = [f"{n}=「{note_of(states[n]).text}」" for n in names if n != "killfail" and note_of(states[n]) is not None
                 and note_of(states[n]).text != ""]
        if dirty:
            fail("提示行：应为空白的状态带了文字 → " + "  ".join(dirty))
        else:
            ok("提示行：各状态空白")
        # 失败页：内核状态行必须保持隐藏（出错原因已由第 5 行红字给出，再显示等于重复日志末行）
        if "failed" in states:
            band = [c for c in vis(states["failed"]) if LAYOUT.PT_Y_ROW5 + LAYOUT.PT_H_ROW5 <= c.t < LAYOUT.PT_Y_ROW6]
            if band:
                fail("失败页：内核状态行仍可见 → " + " ; ".join(f"{c.cls} {rect(c)} [{c.text}]" for c in band))
            else:
                ok("失败页：内核状态行已隐藏")
            lv = next((c for c in vis(states["failed"]) if c.cls == "SysListView32"), None)
            # ✓ 列表洞上沿钉值 = installer-ui.nsh 的 PT_Y_LOG（失败页 MoveWindow 同一常量）；
            #   洞区上沿 PT_Y_HOLE 在其上方，列表从 PT_Y_LOG 起填满洞。
            if lv is None:
                fail("失败页：详情日志不见了")
            elif lv.t == LAYOUT.PT_Y_LOG:
                ok(f"失败页：详情日志位置不变 {rect(lv)}")
            else:
                fail(f"失败页：详情日志位置变了 {rect(lv)}（期望顶边 = {LAYOUT.PT_Y_LOG}）")
        if args.mode == "installer" and "installing" in states:
            a = ";".join(rect(c) for c in vis(states["welcome"]) if c.t == LAYOUT.PT_Y_ROW6)
            b = ";".join(rect(c) for c in vis(states["installing"]) if c.t == LAYOUT.PT_Y_ROW6)
            if a == b:
                ok("版式：安装位置行从欢迎页到安装页矩形不变（无横移）")
            else:
                fail(f"版式：安装位置行横移了 [{a}] → [{b}]")
            chg = [c for c in vis(states["installing"]) if c.t == LAYOUT.PT_Y_ROW6 and c.text != ""][-1:]
            if chg and chg[0].en:
                fail("installing: 「更改」链接仍可点")
            elif chg:
                ok("installing: 「更改」链接已置灰")
        if args.mode == "installer" and "done" in states:
            boxes = [c for c in vis(states["done"]) if c.cls == "Button" and c.t == LAYOUT.PT_Y_ROW6]
            print(f"done: 第 6 行选项数={len(boxes)}")
            if not boxes:
                fail("done: 没有完成页选项")
            else:
                # BM_GETCHECK：第一个（左边的）是「创建桌面快捷方式」；带 /NS（不建快捷方式）启动时默认不勾
                want = 0 if "/NS" in (args.args or "").upper().split() else 1
                _proto(user32.SendMessageW, wt.LPARAM, wt.HWND, wt.UINT, wt.WPARAM, wt.LPARAM)
                chk = user32.SendMessageW(wt.HWND(boxes[0].h), BM_GETCHECK, 0, 0)
                if chk == want:
                    ok(f"done: 「创建桌面快捷方式」勾选态 = {want}")
                else:
                    fail(f"done: 「创建桌面快捷方式」勾选态应为 {want}（BM_GETCHECK={chk}）")
        # ✓ 完成页的手型光标判据安装 / 卸载都要跑（mode 传 "done"：跳过协议行 / 行内编辑腿，勾选框缺失豁免）
        if args.ui_interact and "done" in states:
            check_hand_cursor(root, pid, "done")
        if args.data_marker:
            time.sleep(0.3)
            want = "1" if args.check_data else "0"
            got = Path(args.data_marker).read_text(encoding="utf-8") if Path(args.data_marker).exists() else "<缺失>"
            if got == want:
                ok(f"卸载：删除应用程序数据 取值 = {want}")
            else:
                fail(f"卸载：删除应用程序数据 取值应为 {want}，实际 [{got}]")

        if st == "done" and args.close_at == "done":
            click(x.h)
            expect_exit("close@done", 1, 6000, proc)
        elif st == "done":
            click(next(c for c in vis(states["done"]) if c.cls == "Static" and is_pill(c, LAYOUT)).h)
            # 点完成 = 正常结束：退出码 0
            expect_exit("finish", 0, 6000, proc)
        elif st == "failed":
            click(x.h)
            # 失败页点叉号：安装 / 卸载段已中止，内核走 onInstFailed 后以 2 结束
            expect_exit("close@failed", 2, 6000, proc)
        if args.gone:
            # ✓ 卸载段末尾 RMDir "$INSTDIR" 只在目录清空时生效——目录消失同时证明
            #   「文件删净」与「RMDir 被执行」；卸载器从 ~nsu 副本运行，不锁安装目录。
            deadline = time.time() + 10
            while os.path.isdir(args.gone) and time.time() < deadline:
                time.sleep(0.2)
            if os.path.isdir(args.gone):
                fail(f"gone: 卸载结束后目录仍在 → {args.gone}")
            else:
                ok("gone: 安装目录已随卸载删除")
        return (2 if fails else 0), True
    finally:
        if watch is not None:
            watch.halt()
        if decoy is not None and decoy.poll() is None:
            decoy.kill()
        if proc is not None:
            proc.kill()
            proc.close()
        for p in un_copies(pre_un):
            kill_pid(p)


def main():
    args = parse_args()
    if args.preflight:
        if desktop_alive():
            print("preflight: 读屏可用")
            return 0
        print("ENVFAIL: 桌面采样全黑——锁屏或显示关闭，像素判据不可跑（判据不是红，是环境不可用）")
        return 3
    global no_shots, expect_kernel_box
    no_shots = args.no_shots
    expect_kernel_box = args.expect_kernel_box
    if args.kill_fail and not args.decoy:
        print("FAIL  --kill-fail 需要 --decoy")
        return 2
    os.makedirs(args.out, exist_ok=True)
    t_start = time.time()
    code, completed = run(args)
    if topmost_hwnd is not None:
        SetWindowPos(topmost_hwnd, ctypes.c_void_p(-3), 0, 0, 0, 0, 0x1 | 0x2 | 0x10)
    if any_box:
        fail("流程中出现过对话框")
    elif expect_kernel_box:
        if kernel_box_hits:
            ok(f"内核写失败框按预期出现并被 Ignore 接住（{kernel_box_hits} 次）")
        else:
            fail("预期内核写失败框但全程未见——BADWRITE 注入失效或框形态变了（三键匹配失败）")
    else:
        ok("全程没有出现任何对话框")
    # ✓ 截图覆盖断言：一次读屏都没有 ⇒ render / pill 判据全部空转，「没报红」不等于「没问题」
    if not no_shots and shot_tries and not shot_screen_hits:
        fail(f"截图覆盖：{shot_tries} 次截图没有一次走读屏，render / pill 判据均未生效")
    print(f"=== {args.prefix}：{len(fails)} 条失败（{time.time() - t_start:.1f}s）")
    return (2 if fails else 0) if completed else 1


if __name__ == "__main__":
    sys.exit(main())
