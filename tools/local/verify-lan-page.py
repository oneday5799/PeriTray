# -*- coding: utf-8 -*-
"""验收：局域网页面（LAN 档 popup）在真浏览器里的四项可判定断言。

职责：把「三类卡片有菜单按钮 / 桌面视口下的按钮计算高 ≥44px / 运行时标记 / 断线只读态」四项
      落到真 Edge 渲染的页面上核对，而不是只读磁盘 CSS。
前置条件：已开启的局域网控制服务（地址从本机的 dev 实例 `get_lan_control_status` 取，
      或由调用方显式给 `--url`）+ 本机装了 Edge 或 Chrome；脚本自己起浏览器进程。
用法：python tools/local/verify-lan-page.py [--url http://<ip>:<port>]
      python tools/local/verify-lan-page.py --selftest
凭据入口：访问码只经环境变量 LAN_ACCESS_CODE 传入（LAN_PAGE_URL 同样可代 --url），
      ✗ 不接命令行入参——判据见 run_live 的取参段。
退出码：0 全绿 / 1 有断言红 / 2 前置条件缺席 / 3 脚本自身出错
判据（定位口径）：浏览器窗口只按**类名 + 自己起的进程 PID** 认领。
      ✗ 绝不按用户可见文案 `FindWindow`——界面翻成英文后那批脚本会静默跳过而不是红
      （闸门第 10 类兜这一点）。
依赖：标准库 only（ctypes / subprocess / json / urllib / socket / base64 / hashlib）。
      ✗ 不引第三方（本仓工具语言分工：Python 只走标准库 FFI 与 Win32）。
"""

import base64
import hashlib
import json
import os
import re
import socket
import struct
import subprocess
import sys
import time
import urllib.error
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
OUT_DIR = os.path.join(HERE, "_out")
BROWSER_CLASSES = ("Chrome_WidgetWin_1",)
LOGIN_JS = (
    "(async () => {const r = await fetch('/api/v1/session',"
    "{method:'POST',headers:{'Content-Type':'application/json',"
    "'x-peritray-request':'1'},body:JSON.stringify({code:%s})});"
    "let j = {};try{j = await r.json()}catch(e){}"
    "return JSON.stringify({status:r.status,csrf:j.csrf_token||''})})()"
)


# ── 观测装配（live 与 selftest 共用）────────────────────────────
# ✓ 判据：断言只吃观测、观测只由装配器从「与真腿同形的原始件」造出来——这里即
#   `Runtime.evaluate` 回传的字符串。装配器一旦与真实返回值不同形，`--selftest`
#   就在证明桩而不是证明页面。


def obs_buttons(raw):
    try:
        n = int(raw)
    except (TypeError, ValueError):
        n = -1
    return {"count": n}


def obs_height(raw):
    try:
        d = json.loads(raw)
    except (TypeError, ValueError):
        d = {}
    heights = [h for h in (d.get("heights") or []) if isinstance(h, (int, float))]
    return {"count": len(heights), "min_height": min(heights) if heights else None}


def obs_runtime(raw):
    return {"runtime": "" if raw is None else str(raw)}


def obs_offline(raw):
    try:
        d = json.loads(raw)
    except (TypeError, ValueError):
        d = {}
    return {
        "state": str(d.get("state") or ""),
        "readonly": bool(d.get("readonly")),
        "bar": bool(d.get("bar")),
    }


CHECKS = [
    {
        "id": "P1",
        "title": "三类卡片的菜单按钮已挂上（.lan-menu-btn 数量 > 0）",
        "assert": lambda o: (o["count"] > 0, "count=%d" % o["count"]),
        "samples": [
            {"want": True, "obs": obs_buttons("6")},
            {"want": False, "obs": obs_buttons("0"), "why": "卡片一张没长按钮"},
            {"want": False, "obs": obs_buttons(None), "why": "求值没回值"},
        ],
    },
    {
        "id": "P2",
        "title": "菜单按钮的计算高度 ≥ 44px（桌面视口档）",
        # ✓ 判据：本段只声称**桌面视口**下的计算高——起窗走 `--window-size=1000,800`（见
        #   `launch()`）且全程不发 `Emulation.setDeviceMetricsOverride`，窄屏媒体查询把靶高
        #   压下去时本段恒绿 ⇒ ✗ 标题不得写成「触摸靶达标」的证明。
        # 依据：44px 是 `lan.css` 头部那条触控下限的口径；手机窄屏下的真实靶高**不在本脚本的
        #   观测面内**——本段不起仿真、不发 `Emulation.setDeviceMetricsOverride`，窄屏媒体查询
        #   把靶高压下去时这里照样绿，只能由控制方在真机 / CDP 手机仿真档人工核那一次。
        # 判据：数量也必须在册——`min()` 对空集回 None 时若不看数量就会「绿」。
        "assert": lambda o: (
            o["count"] > 0 and o["min_height"] is not None and o["min_height"] >= 44,
            "count=%d min_height=%s" % (o["count"], o["min_height"]),
        ),
        "samples": [
            {"want": True, "obs": obs_height('{"heights":[44,46,44]}')},
            {"want": False, "obs": obs_height('{"heights":[32,32]}'), "why": "靶高被压到 32"},
            {"want": False, "obs": obs_height('{"heights":[]}'), "why": "空集冒充通过"},
            {"want": False, "obs": obs_height("not json"), "why": "求值异常折成绿"},
        ],
    },
    {
        "id": "P3",
        "title": "页面运行时标记为 lan（body.dataset.runtime）",
        "assert": lambda o: (o["runtime"] == "lan", 'runtime=%r' % o["runtime"]),
        "samples": [
            {"want": True, "obs": obs_runtime("lan")},
            {"want": False, "obs": obs_runtime(""), "why": "服务端没注入标记"},
            {"want": False, "obs": obs_runtime("desktop"), "why": "错档标记"},
            {"want": False, "obs": obs_runtime(None), "why": "缺属性"},
        ],
    },
    {
        "id": "P4",
        "title": "断线后整页只读类 .lan-readonly 已加上",
        # 判据：状态必须是 offline——只读类在「首屏尚未连上」时也可能为真，
        # 两档要同时成立才算「断线触发」。
        "assert": lambda o: (
            o["state"] == "offline" and o["readonly"] and o["bar"],
            "state=%s readonly=%s bar=%s" % (o["state"], o["readonly"], o["bar"]),
        ),
        "samples": [
            {"want": True, "obs": obs_offline('{"state":"offline","readonly":true,"bar":true}')},
            {"want": False, "obs": obs_offline('{"state":"offline","readonly":false,"bar":true}'), "why": "断线不置只读"},
            {"want": False, "obs": obs_offline('{"state":"ready","readonly":true,"bar":true}'), "why": "把就绪态当断线"},
            {"want": False, "obs": obs_offline("{}"), "why": "求值空对象"},
        ],
    },
]

# ✓ 判据：期望的类清单是冻结裁定，与 CHECKS 双向对账（少一类 / 多一类都转红）。
# 依据：selftest 只遍历 CHECKS，删掉一条断言它自己看不见——清单必须独立存在。
EXPECTED_IDS = ["P1", "P2", "P3", "P4"]

FIND_JS = {
    "P1": "document.querySelectorAll('.lan-menu-btn').length",
    "P2": "JSON.stringify({heights:[...document.querySelectorAll('.lan-menu-btn')]"
          ".map(b=>Math.round(b.getBoundingClientRect().height))})",
    "P3": "document.body ? document.body.dataset.runtime || '' : ''",
    # 状态取自传输层的公开登记口（lanSetStateListener 登记即回灌当前状态）：
    # ✗ 不按界面上的中文文案判连接状态——切英文即失效。
    "P4": "(function(){if(typeof window.lanSetStateListener!=='function')"
          "{return JSON.stringify({state:'',readonly:false,bar:false})}"
          "if(window.__lanProbeReg!==true){window.__lanProbe='';"
          "window.lanSetStateListener(function(s){window.__lanProbe=String(s)});"
          "window.__lanProbeReg=true}"
          "return JSON.stringify({state:String(window.__lanProbe||''),"
          "readonly:document.body.classList.contains('lan-readonly'),"
          "bar:!!document.querySelector('.lan-status-bar--offline')})})()",
}


# ── selftest ─────────────────────────────────────────────

def run_selftest():
    fail = 0
    ids = [c["id"] for c in CHECKS]
    missing = [i for i in EXPECTED_IDS if i not in ids]
    extra = [i for i in ids if i not in EXPECTED_IDS]
    if missing or extra:
        print("ANCHOR MISS 类清单不符：缺 %s 多 %s" % (json.dumps(missing, ensure_ascii=False), json.dumps(extra, ensure_ascii=False)))
        fail = 1
    for c in CHECKS:
        good = [s for s in c["samples"] if s["want"]]
        bad = [s for s in c["samples"] if not s["want"]]
        if not good or not bad:
            print("ANCHOR MISS %s：样本不成对（绿 %d 红 %d）" % (c["id"], len(good), len(bad)))
            fail = 1
            continue
        misses = []
        for s in c["samples"]:
            ok, got = c["assert"](s["obs"])
            if bool(ok) != s["want"]:
                misses.append("%s样本判成 %s（%s）" % ("红" if not s["want"] else "绿", "绿" if ok else "红", got))
        if misses:
            print("ANCHOR MISS %s：%s" % (c["id"], json.dumps(misses, ensure_ascii=False)))
            fail = 1
        else:
            print("OK %s：绿 %d 红 %d（反向样本全部被生产断言判红）" % (c["id"], len(good), len(bad)))
    if fail == 0:
        print("[verify-lan-page] selftest：通过（%d 类）" % len(CHECKS))
    else:
        print("[verify-lan-page] selftest：不通过")
    return fail


# ── CDP（标准库 WebSocket 客户端）───────────────────────────────

def http_json(url, method="GET", timeout=3.0):
    req = urllib.request.Request(url, method=method)
    with urllib.request.urlopen(req, timeout=timeout) as r:
        return json.loads(r.read().decode("utf-8"))


def reachable(url, timeout=4.0):
    """只问「有没有 HTTP 回话」：✗ 不复用 http_json——登录页回的是 HTML，按 JSON 解析会
    把「服务活着」读成「服务不可达」。"""
    with urllib.request.urlopen(urllib.request.Request(url, method="GET"), timeout=timeout) as r:
        r.read(64)


class CdpWs(object):
    """最小 CDP 客户端：握手 + 掩码发帧 + 按 id 收应答（够 Runtime/Page/Network 用）。"""

    def __init__(self, ws_url, timeout=10.0):
        m = re.match(r"ws://([^:/]+):(\d+)(/.*)$", ws_url)
        if not m:
            raise ValueError("webSocketDebuggerUrl 形态不认识：%s" % ws_url)
        host, port, path = m.group(1), int(m.group(2)), m.group(3)
        self.sock = socket.create_connection((host, port), timeout=timeout)
        key = base64.b64encode(os.urandom(16)).decode("ascii")
        req = (
            "GET %s HTTP/1.1\r\nHost: %s:%d\r\nUpgrade: websocket\r\n"
            "Connection: Upgrade\r\nSec-WebSocket-Key: %s\r\n"
            "Sec-WebSocket-Version: 13\r\n\r\n" % (path, host, port, key)
        )
        self.sock.sendall(req.encode("ascii"))
        self.buf = b""
        accept = self._read_until_headers()
        expect = base64.b64encode(hashlib.sha1((key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode("ascii")).digest()).decode("ascii")
        if expect not in accept.decode("latin-1"):
            raise RuntimeError("WebSocket 握手校验失败（Sec-WebSocket-Accept 不符）")
        self.next_id = 0

    def _recv(self, n):
        while len(self.buf) < n:
            chunk = self.sock.recv(65536)
            if not chunk:
                raise RuntimeError("CDP 连接被对端关闭")
            self.buf += chunk
        out, self.buf = self.buf[:n], self.buf[n:]
        return out

    def _read_until_headers(self):
        while b"\r\n\r\n" not in self.buf:
            chunk = self.sock.recv(4096)
            if not chunk:
                raise RuntimeError("握手未完成即断开")
            self.buf += chunk
        head, self.buf = self.buf.split(b"\r\n\r\n", 1)
        return head

    def _send(self, payload):
        mask = os.urandom(4)
        data = bytes(b ^ mask[i % 4] for i, b in enumerate(payload))
        n = len(payload)
        if n < 126:
            head = struct.pack("!BB", 0x81, 0x80 | n)
        elif n < 65536:
            head = struct.pack("!BBH", 0x81, 0x80 | 126, n)
        else:
            head = struct.pack("!BBQ", 0x81, 0x80 | 127, n)
        self.sock.sendall(head + mask + data)

    def _frame(self):
        # 判据：数据帧必须按 FIN 位续接——截图这类大应答在 Chrome 侧按 16KB 分片，
        # 只读首片会得到截断的 JSON（解析失败被读成「页面没数据」）。
        opcode = None
        parts = []
        while True:
            b0, b1 = self._recv(2)
            fin = bool(b0 & 0x80)
            op = b0 & 0x0F
            if op >= 0x8:
                n = b1 & 0x7F
                if n > 125:
                    raise RuntimeError("控制帧长度非法：%d" % n)
                return op, self._recv(n)
            if opcode is None:
                opcode = op
            n = b1 & 0x7F
            if n == 126:
                n = struct.unpack("!H", self._recv(2))[0]
            elif n == 127:
                n = struct.unpack("!Q", self._recv(8))[0]
            parts.append(self._recv(n))
            if fin:
                return opcode, b"".join(parts)

    def call(self, method, timeout=20.0, **params):
        self.next_id += 1
        want = self.next_id
        self._send(json.dumps({"id": want, "method": method, "params": params}).encode("utf-8"))
        self.sock.settimeout(timeout)
        while True:
            opcode, body = self._frame()
            if opcode == 0x8:
                raise RuntimeError("CDP 连接被对端关闭（close 帧，method=%s）" % method)
            if opcode != 0x1:
                continue
            msg = json.loads(body.decode("utf-8"))
            if msg.get("id") == want:
                if "error" in msg:
                    raise RuntimeError("%s → %s" % (method, json.dumps(msg["error"], ensure_ascii=False)))
                return msg.get("result", {})

    def evaluate(self, expression, timeout=20.0):
        r = self.call("Runtime.evaluate", timeout=timeout, expression=expression,
                      returnByValue=True, awaitPromise=True)
        res = r.get("result") or {}
        if r.get("exceptionDetails"):
            raise RuntimeError("页面内异常：%s" % json.dumps(r["exceptionDetails"], ensure_ascii=False)[:300])
        return res.get("value")

    def close(self):
        try:
            self.sock.close()
        except OSError:
            pass


# ── 浏览器进程与窗口认领 ─────────────────────────────────────

def find_browser():
    """msedge 优先、chrome 兜底：注册表 App Paths 是唯一口径，路径目录只作兜底。"""
    try:
        import winreg

        for exe in ("msedge.exe", "chrome.exe"):
            for root in (winreg.HKEY_LOCAL_MACHINE, winreg.HKEY_CURRENT_USER):
                try:
                    with winreg.OpenKey(root, r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\%s" % exe) as k:
                        val, _ = winreg.QueryValueEx(k, None)
                        if val and os.path.isfile(val):
                            return val
                except OSError:
                    continue
    except ImportError:
        pass
    for cand in (
        r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
        r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
        r"C:\Program Files\Google\Chrome\Application\chrome.exe",
    ):
        if os.path.isfile(cand):
            return cand
    return None


def free_port():
    s = socket.socket()
    try:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]
    finally:
        s.close()


def windows_of_pid(pid):
    """按 PID 认领顶层窗口并回类名——✗ 不读标题文案，界面语言与判定无关。"""
    try:
        import ctypes
        from ctypes import wintypes
    except ImportError:
        return []
    user32 = ctypes.windll.user32
    found = []

    @ctypes.WINFUNCTYPE(ctypes.c_bool, wintypes.HWND, wintypes.LPARAM)
    def cb(hwnd, _lparam):
        if not user32.IsWindowVisible(hwnd):
            return True
        got = wintypes.DWORD()
        user32.GetWindowThreadProcessId(hwnd, ctypes.byref(got))
        if got.value != pid:
            return True
        buf = ctypes.create_unicode_buffer(256)
        user32.GetClassNameW(hwnd, buf, 256)
        if buf.value in BROWSER_CLASSES:
            found.append((hwnd, buf.value))
        return True

    user32.EnumWindows(cb, 0)
    return found


def launch(exe, port, url):
    profile = os.path.join(OUT_DIR, "lan-profile")
    args = [
        exe,
        "--remote-debugging-port=%d" % port,
        "--user-data-dir=%s" % profile,
        "--no-first-run",
        "--no-default-browser-check",
        "--disable-extensions",
        # ⚠ 桌面视口档：本脚本不做手机仿真（全程不发 `Emulation.setDeviceMetricsOverride`），
        #   计算高判定的口径边界见 `CHECKS` 里那条断言的注释。
        "--window-size=1000,800",
        url,
    ]
    flags = getattr(subprocess, "CREATE_NEW_PROCESS_GROUP", 0)
    return subprocess.Popen(args, creationflags=flags)


def wait_cdp(port, deadline_s):
    end = time.time() + deadline_s
    last = ""
    while time.time() < end:
        try:
            return http_json("http://127.0.0.1:%d/json/version" % port)
        except Exception as e:  # 端口未起 / 连接被拒都算「还没就绪」
            last = str(e)
            time.sleep(0.3)
    raise RuntimeError("CDP 端口 %d 在 %.0fs 内没应答：%s" % (port, deadline_s, last))


def page_target(port, want_sub):
    # 判据：先按 URL 片段命中，命不中再取任一 page target——登录页可能已被重定向走了，
    # 但同一条 target 仍是那个浏览器里的页面；✗ 兜底也不得按标题文案挑。
    pages = [t for t in http_json("http://127.0.0.1:%d/json/list" % port) if t.get("type") == "page"]
    for t in pages:
        if want_sub in (t.get("url") or ""):
            return t
    return pages[0] if pages else None


# ── live 主流程 ───────────────────────────────────────────

def run_live(argv):
    url = None
    i = 0
    while i < len(argv):
        if argv[i] == "--url" and i + 1 < len(argv):
            url = argv[i + 1]
            i += 2
        else:
            # 未知参数一律非零退出，回话里点明凭据的入口口径。
            print("未知参数 %s（访问码只经环境变量 LAN_ACCESS_CODE 传入）" % argv[i])
            return 3
    url = url or os.environ.get("LAN_PAGE_URL")
    # ✓ 判据：访问码只准经环境变量进进程。
    # ✗ 不得接命令行入参。
    # 依据：命令行与环境块同在 PEB→ProcessParameters，同用户进程读两者都要
    #   PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ，默认 DACL 就给进程创建者，
    #   不存在「环境块要调试权限」那档不对称；成立的差别在工具面——任务管理器的命令行
    #   列与 Get-CimInstance Win32_Process 会整串带出，还会进 Sysmon EID 1 与 shell 历史，
    #   环境块没有常规工具会顺手打印。这枚串能换取接管主机的会话，故按凭据对待；
    #   地址不是凭据，`--url` 留在命令行。
    # 位置：本脚本的凭据入口只有这一行，✗ 下游取码处不再各读一遍环境变量。
    code = os.environ.get("LAN_ACCESS_CODE")
    if not code:
        # 早退排在起浏览器之前：缺码时登录腿必红，先起进程再报会把「前置条件缺席」拖成一次浏览器启动。
        print("前置条件缺席：LAN_ACCESS_CODE 为空，登录腿取不到访问码。")
        return 2
    if not url:
        print("前置条件缺席：未给 --url（LAN 服务地址）且 LAN_PAGE_URL 为空。")
        print("地址必须从运行中实例的 get_lan_control_status 现取，✗ 不写死网卡与 IP。")
        return 2
    m = re.match(r"^(https?://[^/]+)", url)
    if not m:
        print("前置条件缺席：--url 形态不是 http(s)://authority：%s" % url)
        return 2
    origin = m.group(1)
    # 判据：先用一次 HTTP 探活再起浏览器——服务没开 / 不同子网被门挡下时，浏览器里那条
    # 登录 fetch 会以「Failed to parse URL」一类的页面异常收场，那是**前置条件缺席**，
    # ✗ 不得报成脚本自身出错（读报告的人会把「起不来」当成「跑挂了」）。
    try:
        reachable(origin + "/login.html")
    except urllib.error.HTTPError:
        pass  # 有 HTTP 回话即服务在跑（403 是同子网判据挡住了本机，属可达分支）
    except Exception as e:
        print("前置条件缺席：%s 不可达（%s）" % (origin, e))
        print("需已开启的局域网控制服务；地址从 dev 实例的 get_lan_control_status 现取。")
        return 2
    exe = find_browser()
    if not exe:
        print("前置条件缺席：本机没找到 Edge / Chrome 可执行文件（注册表 App Paths 与常见目录都空）。")
        return 2
    if not os.path.isdir(OUT_DIR):
        os.makedirs(OUT_DIR)

    port = free_port()
    proc = None
    ws = None
    findings = []

    def note(cid, ok, got):
        findings.append(ok)
        print("%s %s —— 实测 %s" % ("ok" if ok else "not ok", cid, got))

    try:
        proc = launch(exe, port, origin + "/login.html")
        try:
            info = wait_cdp(port, 40)
        except RuntimeError as e:
            print("前置条件缺席：浏览器调试端口起不来（%s）" % e)
            return 2
        print("浏览器：%s pid=%d cdp=%d version=%s"
              % (os.path.basename(exe), proc.pid, port, info.get("Browser", "?")))
        wins = windows_of_pid(proc.pid)
        if wins:
            print("窗口认领：%d 个（类名 %s，hwnd=%d）" % (len(wins), wins[0][1], wins[0][0]))
        else:
            print("窗口认领：本进程暂无可见顶层窗口（判定只走 PID / CDP，✗ 不读文案）")

        target = page_target(port, "/login.html")
        if not target:
            print("前置条件缺席：CDP 目标里没有页面 target（服务不可达时登录页也打不开）")
            return 2
        ws = CdpWs(target["webSocketDebuggerUrl"])
        ws.call("Runtime.enable")
        ws.call("Page.enable")
        raw = ws.evaluate(LOGIN_JS % json.dumps(code))
        login = json.loads(raw) if raw else {}
        if login.get("status") != 200:
            print("前置条件缺席：登录未成功（status=%s），需已开启的局域网控制与 LAN_ACCESS_CODE 里的有效访问码。" % login.get("status"))
            return 2
        ws.call("Page.navigate", url=origin + "/popup.html")
        if not wait_for_page(ws, 30):
            print("前置条件缺席：页面未落到 popup 的 LAN 运行时（会话没带过去 ⇒ 被弹回登录页）")
            return 2
        for cid in ("P1", "P2", "P3"):
            c = check_of(cid)
            ok, got = c["assert"](to_obs(cid, ws.evaluate(FIND_JS[cid])))
            note(cid, ok, got)
        shot = ws.call("Page.captureScreenshot", format="png")
        with open(os.path.join(OUT_DIR, "lan-page.png"), "wb") as f:
            f.write(base64.b64decode(shot.get("data", "")))
        print("截图：tools/local/_out/lan-page.png")
        # 断线模拟：只挡事件流端点——bootstrap 仍通，页面留在 LAN 档并落到 offline。
        # ✓ 不靠停服务造断线：停服务是路由脚本那一类的判据，这里要的是「流断了、页还在」的界面态。
        ws.call("Network.enable")
        ws.call("Network.setBlockedURLs", urls=["*/api/v1/events*"])
        ws.call("Page.navigate", url=origin + "/popup.html")
        c = check_of("P4")
        ok, got, waited = wait_until(ws, c, 25)
        note("P4", ok, "%s（等待 %.1fs）" % (got, waited))
    except (urllib.error.URLError, ConnectionError, OSError) as e:
        print("脚本自身出错：与浏览器通信失败 %s" % e)
        return 3
    except RuntimeError as e:
        print("脚本自身出错：%s" % e)
        return 3
    finally:
        if ws:
            ws.close()
        if proc and proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                proc.kill()
            print("浏览器进程已收（pid=%d）" % proc.pid)
    bad = sum(1 for f in findings if not f)
    print("[verify-lan-page] %d 条判定，红 %d 条" % (len(findings), bad))
    return 0 if bad == 0 and len(findings) == len(CHECKS) else 1


def check_of(cid):
    for c in CHECKS:
        if c["id"] == cid:
            return c
    raise RuntimeError("未登记的断言类 %s" % cid)


# 判据：原始件 → 观测的装配器与 `CHECKS` 同表登记。
# ✗ 不得在两处各写一份映射。
ASSEMBLERS = {
    "P1": obs_buttons,
    "P2": obs_height,
    "P3": obs_runtime,
    "P4": obs_offline,
}


def to_obs(cid, raw):
    return ASSEMBLERS[cid](raw)


def wait_until(ws, c, deadline_s):
    """轮询到断言成立或超时：只读最后一次的实测值，✗ 不因「等过」而改判据。"""
    end = time.time() + deadline_s
    t0 = time.time()
    ok, got = False, "（没跑过）"
    while time.time() < end:
        try:
            ok, got = c["assert"](to_obs(c["id"], ws.evaluate(FIND_JS[c["id"]])))
        except RuntimeError as e:
            ok, got = False, "求值失败 %s" % e
        if ok:
            return ok, got, time.time() - t0
        time.sleep(0.5)
    return ok, got, time.time() - t0


def wait_for_page(ws, deadline_s):
    end = time.time() + deadline_s
    while time.time() < end:
        try:
            if ws.evaluate("document.body && document.body.dataset.runtime || ''") == "lan":
                return True
        except RuntimeError:
            pass
        time.sleep(0.4)
    return False


if __name__ == "__main__":
    # 判据：输出显式走 UTF-8——控制台默认码页（本机 GBK）会把中文判据文案打成乱码，
    # 贴进报告的原样输出就无法逐字复核。
    for stream in (sys.stdout, sys.stderr):
        try:
            stream.reconfigure(encoding="utf-8")
        except (AttributeError, ValueError):
            pass
    if len(sys.argv) > 1 and sys.argv[1] == "--selftest":
        sys.exit(run_selftest())
    sys.exit(run_live(sys.argv[1:]))
