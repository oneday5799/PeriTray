# 「浏览」腿的独立回归探针（已并入 nsis-dryrun.mjs --audit 收尾）：✗ 不得并进 nsis_audit.py —— 同步
#   SendMessage 点链接会阻塞到模态框关闭，而关闭只能由本进程消息泵派发，同进程等待 = 自死锁（实测 python ETIMEDOUT）。
#   本脚本从进程外驱动：点「浏览」→ 必须弹现代 IFileOpenDialog（DirectUI 面包屑标志类名）
#   → ESC 取消不改动编辑框且存活 → 再开框 Enter 确定 → 安装器编辑框回填当前路径且存活。
# 用法：python tools/local/nsis-browse-probe.py <样本exe>（样本须停在欢迎页，须反斜杠绝对路径）
import ctypes
import ctypes.wintypes as wt
import os
import subprocess
import sys
import time
import uuid

u = ctypes.windll.user32
EnumProc = ctypes.WINFUNCTYPE(ctypes.c_bool, ctypes.c_void_p, ctypes.c_void_p)
ROOT_TITLE = ""
WM_SETTEXT, WM_GETTEXT = 0x000C, 0x000D
# ✗ 不得给同一个 SendMessageW 设两套 argtypes（ctypes 函数对象全局共享，后设覆盖先设）
_send_s = u.SendMessageW
_send_s.restype = ctypes.c_long
_send_s.argtypes = [wt.HWND, ctypes.c_uint, wt.WPARAM, ctypes.c_wchar_p]


def kids(h):
    out = []

    def cb(c, _):
        out.append(c)
        return True

    u.EnumChildWindows(h, EnumProc(cb), 0)
    return out


def txt(c):
    b = ctypes.create_unicode_buffer(256)
    u.GetWindowTextW(c, b, 256)
    return b.value


def cls(c):
    b = ctypes.create_unicode_buffer(64)
    u.GetClassNameW(c, b, 64)
    return b.value


def shot(h, path):
    g = ctypes.windll.gdi32
    rr = wt.RECT()
    u.GetWindowRect(h, ctypes.byref(rr))
    w, hh = rr.right - rr.left, rr.bottom - rr.top
    hdc = u.GetWindowDC(h)
    mdc = g.CreateCompatibleDC(hdc)
    bmp = g.CreateCompatibleBitmap(hdc, w, hh)
    g.SelectObject(mdc, bmp)
    # ✓ 必须 PrintWindow(PW_RENDERFULLCONTENT=2)：BitBlt(GetWindowDC) 不含子窗，
    #   目录框的树/编辑框/按钮全是子窗（实测截出来只剩一片灰）
    if not u.PrintWindow(h, mdc, 2):
        u.BitBlt(mdc, 0, 0, w, hh, hdc, 0, 0, 0x00CC0020)

    class BIH(ctypes.Structure):
        _fields_ = [("s", ctypes.c_uint32), ("w", ctypes.c_int32), ("h", ctypes.c_int32),
                    ("p", ctypes.c_uint16), ("bc", ctypes.c_uint16), ("c", ctypes.c_uint32),
                    ("i", ctypes.c_uint32), ("x", ctypes.c_int32), ("y", ctypes.c_int32),
                    ("cu", ctypes.c_uint32), ("ci", ctypes.c_uint32)]

    hdr = BIH()
    hdr.s = ctypes.sizeof(hdr)
    hdr.w, hdr.h, hdr.p, hdr.bc, hdr.c = w, -hh, 1, 32, 0
    buf = (ctypes.c_uint8 * (w * hh * 4))()
    g.GetDIBits(mdc, bmp, 0, hh, buf, ctypes.byref(hdr), 0)
    from PIL import Image
    Image.frombytes("RGBA", (w, hh), bytes(buf), "raw", "BGRA").convert("RGB").save(path)


def main():
    global ROOT_TITLE
    # ✓ 必须以反斜杠绝对路径启动：.onInit 的 GetOptions "/P" 是子串匹配，正斜杠相对路径里的
    #   「/PeriTrayProto…」会被误判成 /P 静默档，样本跳过自绘欢迎页直接跑安装段（实测退出码 0）。
    exe = os.path.normpath(os.path.abspath(sys.argv[1]))
    p = subprocess.Popen([exe])
    pid = p.pid
    root = None
    deadline = time.time() + 10
    while root is None and time.time() < deadline:
        tops = []

        def cb(h, _):
            o = wt.DWORD()
            u.GetWindowThreadProcessId(h, ctypes.byref(o))
            if o.value == pid and u.IsWindowVisible(h) and cls(h) == "#32770":
                tops.append(h)
            return True

        u.EnumWindows(EnumProc(cb), 0)
        root = tops[0] if tops else None
        if root is None:
            time.sleep(0.1)
    ROOT_TITLE = txt(root)

    def tops_now():
        got = []

        def cb(h, _):
            o = wt.DWORD()
            u.GetWindowThreadProcessId(h, ctypes.byref(o))
            if o.value == pid and u.IsWindowVisible(h):
                got.append(h)
            return True

        u.EnumWindows(EnumProc(cb), 0)
        return got

    ch = next((c for c in kids(root) if txt(c) == "更改"), None)
    if ch is None:
        print("FAIL 找不到「更改」链接（样本须停在欢迎页）")
        p.terminate()
        return 1
    u.PostMessageW(ch, 0x0201, 1, 20 | (20 << 16))
    u.PostMessageW(ch, 0x0202, 0, 20 | (20 << 16))
    time.sleep(0.6)
    br = next((c for c in kids(root) if txt(c) == "浏览"), None)
    if br is None:
        print("FAIL 编辑行没有出现「浏览」")
        p.terminate()
        return 1
    # ✓ 驱动只能用 PostMessage：点「浏览」后主线程进 shell 模态循环，页面定时器整段停摆，
    #   但跨线程 PostMessage 到目录框的消息仍会被其模态循环派发（实测全链可通）；
    #   ✗ 不得用同步 SendMessage 点链接——调用本身要等回调返回，而回调要等模态框关闭 = 自死锁。
    u.PostMessageW(br, 0x0201, 1, 20 | (20 << 16))
    u.PostMessageW(br, 0x0202, 0, 20 | (20 << 16))
    dlg = None
    deadline = time.time() + 3
    while dlg is None and time.time() < deadline:
        time.sleep(0.1)
        dlg = next((h for h in tops_now() if h != root and cls(h) == "#32770" and txt(h) != ROOT_TITLE), None)
    if dlg is None:
        if p.poll() is not None:
            print(f"FAIL 点「浏览」进程即崩（退出码 {p.poll()}）")
            return 1
        print("FAIL 点「浏览」没有出现目录选择框")
        p.terminate()
        return 1
    print("ok   「浏览」弹出目录选择框且进程存活")

    def get_text(h):
        b = ctypes.create_unicode_buffer(512)
        _send_s(h, WM_GETTEXT, 512, b)
        return b.value

    def ed_now():
        return next(c for c in kids(root) if cls(c) == "Edit" and u.IsWindowVisible(c))

    # ① 必须是现代框（Vista+ 通用项对话框）：DirectUIHWND / Breadcrumb Parent 是其标志类名，
    #    旧式 SHBrowseForFolder 树没有它们 ⇒ 证明走的是 IFileOpenDialog 而非降级回退腿。
    dcls = {cls(c) for c in kids(dlg)}
    if "DirectUIHWND" not in dcls and "Breadcrumb Parent" not in dcls:
        print("FAIL 弹框不是现代 IFileOpenDialog（缺 DirectUIHWND / Breadcrumb Parent）")
        print("     child classes:", sorted(dcls))
        u.PostMessageW(dlg, 0x0100, 0x1B, 0)
        p.terminate()
        return 1
    print("ok   弹框为现代 IFileOpenDialog（DirectUI 面包屑齐备）")
    time.sleep(0.6)
    # 截图落仓库本地暂存目录（不入库）：✗ 不得写死盘符绝对路径，异机 / 目录缺失即抛异常吞掉判据
    shot_dir = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..", ".superpowers", "scratch")
    os.makedirs(shot_dir, exist_ok=True)
    shot(dlg, os.path.join(shot_dir, "pt-browse-modern.png"))

    # 把安装器编辑框钉到一个必然存在的目录（%TEMP%），令 SetFolder 定位成功、确定可预期
    target = os.environ["TEMP"]
    _send_s(ed_now(), WM_SETTEXT, 0, target)
    cur = get_text(ed_now())

    # ② 取消腿：ESC 关框 → 编辑框不变 + 进程存活
    u.PostMessageW(dlg, 0x0100, 0x1B, 0)
    deadline = time.time() + 4
    while time.time() < deadline:
        if p.poll() is not None:
            break
        if not any(h != root and cls(h) == "#32770" and txt(h) != ROOT_TITLE for h in tops_now()):
            break
        time.sleep(0.1)
    if p.poll() is not None:
        print(f"FAIL 取消后进程退出（退出码 {p.poll()}）")
        return 1
    if get_text(ed_now()).lower() != cur.lower():
        print("FAIL ESC 取消改动了编辑框")
        p.terminate()
        return 1
    print("ok   ESC 取消不改动编辑框且进程存活")

    # ③ 确定腿：再开框 → Enter 触发默认按钮（现代框接受按钮文本随系统语言，Enter 最稳）
    #    SetFolder 已定位到 cur，无子项选中时 Enter 返回当前文件夹 ⇒ 回填应等于 cur
    u.PostMessageW(br, 0x0201, 1, 20 | (20 << 16))
    u.PostMessageW(br, 0x0202, 0, 20 | (20 << 16))
    dlg2 = None
    deadline = time.time() + 3
    while dlg2 is None and time.time() < deadline:
        time.sleep(0.1)
        dlg2 = next((h for h in tops_now() if h != root and cls(h) == "#32770" and txt(h) != ROOT_TITLE), None)
    if dlg2 is None:
        print("FAIL 第二次点「浏览」没弹框")
        p.terminate()
        return 1
    time.sleep(0.6)
    u.PostMessageW(dlg2, 0x0100, 0x0D, 0)
    u.PostMessageW(dlg2, 0x0101, 0x0D, 0)
    deadline = time.time() + 4
    while time.time() < deadline:
        if p.poll() is not None:
            break
        if not any(h != root and cls(h) == "#32770" and txt(h) != ROOT_TITLE for h in tops_now()):
            break
        time.sleep(0.1)
    if p.poll() is not None:
        print(f"FAIL 确定后进程退出（闪退，退出码 {p.poll()}）")
        return 1
    back = get_text(ed_now())
    if back and back.lower() == cur.lower():
        print(f"ok   确定后回填链完好 [{back}]")
    else:
        print(f"FAIL 回填不符（期望 [{cur}] 实际 [{back}]）")
        p.terminate()
        return 1
    p.terminate()
    return 0


if __name__ == "__main__":
    sys.exit(main())
