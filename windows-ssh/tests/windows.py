"""Tests the real Windows layer: routes, DNS, leaks, kill switch, crash.

Changes the network of the machine it runs on, so it belongs on a CI runner:

    python tests/windows.py <folder with cli.exe, server.exe, wintun.dll and hesam-void-ssh.exe>

The test server runs on this same machine and is listed as a "direct"
program; what it prints shows exactly what went through the tunnel.
"""
import ctypes, http.server, json, os, queue, re, shutil, socket, struct, subprocess, sys, tempfile, threading, time

BIN = os.path.abspath(sys.argv[1])
WORK = tempfile.mkdtemp()
IP_UNICAST_IF = 31
SHOTS = os.path.abspath("screenshots")


def powershell(script):
    return subprocess.run(["powershell", "-NoProfile", "-Command", script], capture_output=True, text=True).stdout.strip()


class Process:
    def __init__(self, *args):
        self.p = subprocess.Popen(args, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
        self.lines, self.log = queue.Queue(), []
        threading.Thread(target=self.pump, daemon=True).start()

    def pump(self):
        for line in self.p.stdout:
            self.log.append(line.strip())
            self.lines.put(line.strip())

    def until(self, pattern, limit=30):
        end = time.time() + limit
        while time.time() < end:
            try:
                line = self.lines.get(timeout=0.2)
            except queue.Empty:
                continue
            if re.search(pattern, line):
                return line
        raise AssertionError(f"never saw {pattern!r}; last: {self.log[-5:]}")

    def tell(self, text):
        self.p.stdin.write(text + "\n")
        self.p.stdin.flush()

    def kill(self):
        self.p.kill()
        self.p.wait()


def server(key="host"):
    s = Process(f"{BIN}\\server.exe", "2222", f"{WORK}\\{key}")
    s.until("^READY")
    return s


def app(name, profile, settings):
    path = f"{WORK}\\{name}.json"
    with open(path, "w") as f:
        json.dump({"profiles": [profile], "settings": settings}, f)
    return Process(f"{BIN}\\cli.exe", path)


def fetch(program="curl.exe", url="https://example.com/", limit=15, *extra):
    done = subprocess.run([program, "-sS", "-m", str(limit), "-o", "NUL", "-w", "%{http_code} %{remote_ip}", *extra, url],
                          capture_output=True, text=True)
    return done.stdout if done.returncode == 0 else f"failed: {done.stderr.strip()}"


def outside(kind, target, payload=None):
    """Tries to get past the tunnel by choosing the real network card."""
    s = socket.socket(socket.AF_INET, kind)
    s.settimeout(4)
    s.setsockopt(socket.IPPROTO_IP, IP_UNICAST_IF, struct.pack(">I", CARD))
    try:
        s.connect(target)
        if payload:
            s.send(payload)
            s.recv(512)
        return "passed"
    except OSError as e:
        return f"blocked ({e})"
    finally:
        s.close()


QUERY = b"\x12\x34\1\0\0\1\0\0\0\0\0\0\7example\3com\0\0\1\0\1"


class Files(http.server.BaseHTTPRequestHandler):
    """200 MB in each direction, reached through the tunnel as 198.51.100.7."""

    protocol_version = "HTTP/1.1"

    def log_message(self, *_):
        pass

    def do_GET(self):
        self.send_response(200)
        self.send_header("Content-Length", str(200 << 20))
        self.end_headers()
        block = bytes(1 << 20)
        for _ in range(200):
            self.wfile.write(block)

    def do_PUT(self):
        if self.headers.get("Expect"):
            self.send_response_only(100)
            self.end_headers()
        left = int(self.headers["Content-Length"])
        while left:
            left -= len(self.rfile.read(min(left, 1 << 20)))
        self.send_response(200)
        self.send_header("Content-Length", "0")
        self.end_headers()


def dns_server():
    return powershell(f"(Get-DnsClientServerAddress -InterfaceIndex {CARD} -AddressFamily IPv4).ServerAddresses | select -First 1")


def routes():
    return powershell("Get-NetRoute -AddressFamily IPv4 | ? DestinationPrefix -in '0.0.0.0/1','128.0.0.0/1' | % DestinationPrefix")


def adapters():
    return powershell("Get-NetAdapter -IncludeHidden | ? Name -like 'Hesam*' | % Name")


def check(name, condition, detail=""):
    print(f"{'ok  ' if condition else 'FAIL'} {name} {detail}", flush=True)
    if not condition:
        FAILED.append(name)


def normal(when):
    check(f"{when}: normal internet is back", fetch().startswith("200"), fetch())
    check(f"{when}: no routes or adapter left", routes() == "" and adapters() == "", routes() + adapters())
    check(f"{when}: outside traffic allowed again", outside(socket.SOCK_STREAM, ("1.1.1.1", 443)) == "passed")


def tests():
    global SSH, APP
    check("baseline: internet works", fetch().startswith("200"), fetch())
    check("baseline: outside TCP passes", outside(socket.SOCK_STREAM, ("1.1.1.1", 443)) == "passed")
    resolver = dns_server()
    check("baseline: outside DNS passes", outside(socket.SOCK_DGRAM, (resolver, 53), QUERY) == "passed", resolver)

    SSH = server()
    direct_curl = f"{WORK}\\direct-curl.exe"
    shutil.copy(shutil.which("curl.exe"), direct_curl)
    profile = {"name": "Test", "host": "127.0.0.1", "port": 2222, "user": "u", "password": "test"}
    settings = {"direct_apps": [f"{BIN}\\server.exe", direct_curl]}
    started = time.time()
    APP = app("main", profile, settings)
    profile["host_key"] = APP.until("^KEY ").split(" ", 1)[1]
    APP.until("^Connected", 60)
    print(f"     connected after {time.time() - started:.1f} s")
    time.sleep(1)

    page = fetch()
    opened = [l for l in SSH.log if l.endswith(" 443")]
    check("web traffic goes through the server", page.startswith("200") and f"OPEN {page.split()[-1]} 443" in opened, page)
    check("DNS goes through the server", "OPEN 1.1.1.1 53" in SSH.log)
    answer = powershell("(Resolve-DnsName example.org -Type A).IPAddress")
    check("Windows resolves names", re.match(r"\d+\.", answer), answer)
    check("no IPv6 answers", ":" not in powershell("(Resolve-DnsName example.org -Type AAAA).IPAddress"))

    for name, result in {
        "TCP": outside(socket.SOCK_STREAM, ("1.1.1.1", 443)),
        "UDP": outside(socket.SOCK_DGRAM, ("8.8.8.8", 53), QUERY),
        "DNS of the network": outside(socket.SOCK_DGRAM, (resolver, 53), QUERY),
    }.items():
        check(f"leak: {name} cannot leave outside the tunnel", result != "passed", result)
    began = time.time()
    try:
        socket.create_connection(("2606:4700:4700::1111", 443), 5).close()
        v6 = "passed"
    except OSError as e:
        v6 = str(e)
    check("leak: IPv6 is refused at once", v6 != "passed" and time.time() - began < 1, v6)
    began = time.time()
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.settimeout(4)
    s.connect(("1.1.1.1", 443))
    try:
        s.send(b"x")
        s.recv(10)
        udp = "answered"
    except OSError as e:
        udp = type(e).__name__
    check("UDP without a gateway is refused at once", udp == "ConnectionResetError" and time.time() - began < 1, udp)

    count = len(opened)
    result = fetch(direct_curl)
    opened = [l for l in SSH.log if l.endswith(" 443") and result.split()[-1] in l]
    check("a chosen program stays outside", result.startswith("200") and len(opened) <= 1, f"{result} {count}")

    sizes = {"download": "%{speed_download}", "upload": "%{speed_upload}"}
    for name, field in sizes.items():
        args = ["-T", BLOB] if name == "upload" else []
        done = subprocess.run(["curl.exe", "-sS", "-m", "40", "-o", "NUL", "-w", field, *args, "http://198.51.100.7:8099/"],
                              capture_output=True, text=True)
        mbit = float(done.stdout or 0) * 8 / 1e6
        check(f"speed: {name}", mbit > 100, f"{mbit:.0f} Mbit/s {done.stderr.strip()}")

    SSH.kill()
    APP.until("^Reconnecting blocked=true", 20)
    check("kill switch: web is blocked", fetch(limit=4).startswith("failed"))
    check("kill switch: no way outside", outside(socket.SOCK_STREAM, ("1.1.1.1", 443)) != "passed")
    SSH = server()
    APP.until("^Connected", 40)
    check("everything resumes", fetch().startswith("200"))

    APP.tell("stop")
    APP.until("^Disconnected", 15)
    APP.p.wait(10)
    normal("disconnect")

    APP = app("crash", profile, settings)
    APP.until("^Connected", 60)
    check("second connection works", fetch().startswith("200"))
    APP.kill()
    time.sleep(3)
    normal("crash")

    APP = app("open", profile, {**settings, "kill_switch": False})
    APP.until("^Connected", 60)
    SSH.kill()
    APP.until("^Reconnecting blocked=false", 20)
    time.sleep(1)
    check("kill switch off: normal internet during a drop", fetch().startswith("200"), fetch())
    SSH = server()
    APP.until("^Connected", 40)
    before = len(SSH.log)
    check("kill switch off: back in the tunnel", fetch().startswith("200") and len(SSH.log) > before)
    check("kill switch off: leaks closed again", outside(socket.SOCK_STREAM, ("1.1.1.1", 443)) != "passed")
    APP.tell("stop")
    APP.p.wait(20)

    window(profile, settings)

    cli = lambda *a: subprocess.run([f"{BIN}\\cli.exe", *a], capture_output=True, text=True)
    check("start with Windows: on", cli("autostart", "on").stdout.strip() == "true")
    task = powershell("schtasks /Query /TN 'Hesam Void SSH' /XML")
    check("start with Windows: protected copy", "Program Files" in task and "HighestAvailable" in task)
    check("start with Windows: off", cli("autostart", "off").stdout.strip() == "false")


def window(profile, settings):
    """Opens the real app, lets it connect by itself, and closes it."""
    global SSH
    settings = {**settings, "connect_on_start": True}
    path = f"{WORK}\\window.json"
    with open(path, "w") as f:
        json.dump({"profiles": [profile], "settings": settings}, f)
    subprocess.run([f"{BIN}\\cli.exe", "save", path], check=True)
    saved = open(os.path.expandvars(r"%LOCALAPPDATA%\Hesam Void SSH\servers.dat"), "rb").read()
    check("saved servers are encrypted", b"2222" not in saved and b"password" not in saved)
    gui = subprocess.Popen([f"{BIN}\\hesam-void-ssh.exe"])
    try:
        user32 = ctypes.windll.user32
        user32.FindWindowW.restype = ctypes.c_void_p
        for _ in range(40):
            time.sleep(0.5)
            if adapters():
                break
        time.sleep(4)
        before = len(SSH.log)
        check("window: the app connects by itself", fetch().startswith("200") and len(SSH.log) > before)
        os.makedirs(SHOTS, exist_ok=True)
        try:
            from PIL import ImageGrab
            ImageGrab.grab().save(f"{SHOTS}\\connected.png")
        except Exception as e:
            print("     no screenshot:", e)
        handle = user32.FindWindowW("HesamVoidSSH", "Hesam Void SSH")
        check("window: exists", bool(handle))
        user32.PostMessageW(ctypes.c_void_p(handle), 0x0111, 131, 0)  # File > Exit
        gui.wait(20)
        check("window: exits cleanly", gui.returncode == 0, gui.returncode)
        normal("exit")
    finally:
        gui.kill()


if __name__ == "__main__":
    FAILED, SSH, APP = [], None, None
    CARD = int(powershell("(Get-NetRoute -DestinationPrefix 0.0.0.0/0 | sort { $_.RouteMetric + $_.InterfaceMetric } | select -First 1).ifIndex"))
    print(powershell("(Get-CimInstance Win32_OperatingSystem).Caption"), "card", CARD)
    BLOB = f"{WORK}\\blob"
    with open(BLOB, "wb") as f:
        f.truncate(200 << 20)
    files = http.server.ThreadingHTTPServer(("127.0.0.1", 8099), Files)
    threading.Thread(target=files.serve_forever, daemon=True).start()
    try:
        tests()
    except Exception as e:
        FAILED.append(repr(e))
    finally:
        for process in (APP, SSH):
            if process:
                process.kill()
    if FAILED:
        print("app log:", *(APP.log[-15:] if APP else []), sep="\n  ")
        sys.exit(f"{len(FAILED)} failed: {FAILED}")
    print("all passed")
