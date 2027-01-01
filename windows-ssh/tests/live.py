#!/usr/bin/env python3
"""End-to-end test of the engine against a real OpenSSH server.

Needs root, iproute2 and openssh-server. Two network namespaces stand for the
computer and the server; no packet leaves this machine.

    cargo build --release --example cli && sudo tests/live.py
"""
import hashlib, http.client, http.server, json, os, queue, re, shutil, signal, socket, struct
import subprocess, sys, tempfile, threading, time

HERE = os.path.dirname(os.path.abspath(__file__))
CLI = os.path.join(HERE, "../target/release/examples/cli")
UDPGW = os.environ.get("UDPGW", "")
CLIENT, SERVER = "hv-client", "hv-server"
SSH_IP, CARD_IP, WEB, IRAN = "10.77.0.1", "10.77.0.2", "203.0.113.10", "2.144.0.1"
USER, PASSWORD = "hvtest", "p@ss:w0rd"


def sh(line, check=True):
    return subprocess.run(line, shell=True, check=check, capture_output=True, text=True).stdout


def enter(namespace):
    fd = os.open(f"/var/run/netns/{namespace}", os.O_RDONLY)
    os.setns(fd, os.CLONE_NEWNET)
    os.close(fd)


# --- the "internet" behind the server -------------------------------------
class Web(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_):
        pass

    def reply(self, body):
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def handle_one_request(self):
        try:
            super().handle_one_request()
        except ConnectionError:  # the "stalled" downloads hang up
            self.close_connection = True

    def do_GET(self):
        if self.path == "/ip":
            return self.reply(self.client_address[0].encode())
        size = int(self.path.rsplit("/", 1)[1])
        self.send_response(200)
        self.send_header("Content-Length", str(size))
        self.end_headers()
        block = bytes(range(256)) * 1024
        while size > 0:
            size -= self.wfile.write(block[:size])

    def do_POST(self):
        left, digest = int(self.headers["Content-Length"]), hashlib.sha256()
        while left:
            data = self.rfile.read(min(left, 1 << 18))
            digest.update(data)
            left -= len(data)
        self.reply(digest.hexdigest().encode())


def internet():
    enter(SERVER)
    http.server.ThreadingHTTPServer.request_queue_size = 512
    web = http.server.ThreadingHTTPServer(("0.0.0.0", 80), Web)
    threading.Thread(target=web.serve_forever, daemon=True).start()
    echo = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    echo.bind((WEB, 9000))

    def udp():
        while True:
            data, peer = echo.recvfrom(65535)
            echo.sendto(peer[0].encode() + b" " + data, peer)

    threading.Thread(target=udp, daemon=True).start()
    dns = socket.create_server(("1.1.1.1", 53))

    def serve(conn):
        conn.settimeout(5)  # like a real resolver, closes idle connections
        try:
            while True:
                n = struct.unpack(">H", conn.recv(2, socket.MSG_WAITALL))[0]
                q = conn.recv(n, socket.MSG_WAITALL)
                a = q[:2] + b"\x81\x80\0\1\0\1\0\0\0\0" + q[12:] + b"\xc0\x0c\0\1\0\1\0\0\0\x3c\0\4" + socket.inet_aton(WEB)
                conn.sendall(struct.pack(">H", len(a)) + a)
        except (OSError, struct.error):
            conn.close()

    while True:
        threading.Thread(target=serve, args=(dns.accept()[0],), daemon=True).start()


# --- what programs on the computer do -------------------------------------
def get(path, host=WEB, port=None, limit=20):
    c = http.client.HTTPConnection(host, 80, timeout=limit, source_address=("0.0.0.0", port) if port else None)
    c.request("GET", path)
    body = c.getresponse().read()
    c.close()
    return body


def lookup(kind, name=b"\x04test\0"):
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.settimeout(8)
    s.sendto(b"\xab\xcd\1\0\0\1\0\0\0\0\0\0" + name + struct.pack(">HH", kind, 1), ("172.19.0.2", 53))
    return s.recv(4096)


def udp(data):
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.settimeout(3)
    s.connect((WEB, 9000))
    s.send(data)
    return s.recv(65535)


class App:
    def __init__(self, profile, settings=None, env=None):
        self.path = tempfile.mktemp(suffix=".json", dir=WORK)
        with open(self.path, "w") as f:
            json.dump({"profiles": [profile], "settings": settings or {}}, f)
        self.p = subprocess.Popen([CLI, self.path], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
                                  env={**os.environ, "HV_UPLINK": "vcli", **(env or {})})
        self.lines, self.log, self.status = queue.Queue(), [], ""
        threading.Thread(target=lambda: [self.lines.put(l.strip()) for l in self.p.stdout], daemon=True).start()

    def until(self, pattern, limit=30):
        end = time.time() + limit
        while time.time() < end:
            try:
                line = self.lines.get(timeout=0.2)
            except queue.Empty:
                continue
            self.log.append(line)
            if re.search(pattern, line):
                return line
        raise AssertionError(f"never saw {pattern!r}; last: {self.log[-4:]}")

    def tell(self, command):
        self.p.stdin.write(command + "\n")
        self.p.stdin.flush()

    def close(self):
        if self.p.poll() is None:
            self.tell("stop")
        try:
            self.p.wait(10)
        finally:
            self.p.kill()


def start_sshd(key="host"):
    with open(f"{WORK}/sshd_config", "w") as f:
        f.write(f"ListenAddress {SSH_IP}:22\nHostKey {WORK}/{key}\nPidFile {WORK}/sshd.pid\nUsePAM no\n"
                f"AuthorizedKeysFile {WORK}/authorized_keys\nStrictModes no\nLogLevel VERBOSE\n"
                "PasswordAuthentication yes\nMaxStartups 100\n")
    sh(f"ip netns exec {SERVER} /usr/sbin/sshd -f {WORK}/sshd_config -E {WORK}/sshd.log")


def stop_sshd():
    os.kill(int(open(f"{WORK}/sshd.pid").read()), signal.SIGTERM)
    sh(f"pkill -u {USER} sshd; pkill -f '[s]shd: {USER}'", check=False)
    time.sleep(0.3)


def step(name):
    print(f"  {name} ... ", end="", flush=True)


def ok(note=""):
    print(f"ok {note}", flush=True)


def main():
    password = {"name": "t", "host": SSH_IP, "port": 22, "user": USER, "password": PASSWORD}
    direct_ip, server_ip = CARD_IP.encode(), WEB.encode()
    assert get("/ip") == direct_ip

    step("an untrusted server gets no sign-in")
    app = App(password, env={"HV_REFUSE": "1"})
    app.until("^TRUST SHA256:")
    app.until("^Disconnected")
    log = open(f"{WORK}/sshd.log").read()
    assert USER not in log, log
    ok()

    step("password sign-in, and traffic leaves from the server")
    app = App(password)
    key = app.until("^KEY ").split(" ", 1)[1]
    app.until("^Connected")
    assert get("/ip") == server_ip
    ok()

    step("DNS inside the tunnel, no IPv6 answers, idle resolver")
    a = lookup(1)
    assert a[:2] == b"\xab\xcd" and a.endswith(socket.inet_aton(WEB))
    assert lookup(28)[6:8] == b"\0\0"
    time.sleep(6)
    assert lookup(1).endswith(socket.inet_aton(WEB))
    ok()

    step("UDP is refused at once without a gateway")
    t = time.time()
    try:
        udp(b"x")
        raise AssertionError("UDP passed")
    except ConnectionRefusedError:
        assert time.time() - t < 1
    ok()
    app.close()
    assert get("/ip") == direct_ip and "hv0" not in sh(f"ip netns exec {CLIENT} ip link")

    pinned = {**password, "host_key": key}
    with_key = {**pinned, "password": "", "private_key": open(f"{WORK}/user").read()}

    step("private key sign-in")
    app = App(with_key, {"iran_direct": True, "direct_apps": ["/test/direct.exe"]})
    app.until("^Connected")
    assert get("/ip") == server_ip
    assert not any(l.startswith("TRUST") for l in app.log)
    ok()

    step("Iranian addresses and chosen programs stay outside")
    assert get("/ip", IRAN) == direct_ip
    assert get("/ip", WEB, 45454) == direct_ip
    assert get("/ip") == server_ip
    ok()

    step("local addresses never reach the server")
    try:
        get("/ip", "192.168.99.1", limit=5)
        raise AssertionError("reached")
    except (OSError, http.client.HTTPException):
        pass
    ok()

    step("a stalled download does not hold up others")
    stalled = [socket.create_connection((WEB, 80)) for _ in range(4)]
    for s in stalled:
        s.sendall(b"GET /big/500000000 HTTP/1.1\r\nHost: x\r\n\r\n")
    time.sleep(3)
    t = time.time()
    assert get("/ip") == server_ip
    fast = time.time() - t
    rss = int(re.search(r"VmRSS:\s+(\d+)", open(f"/proc/{app.p.pid}/status").read())[1]) // 1024
    assert fast < 1, fast
    assert rss < 250, rss
    for s in stalled:
        s.close()
    ok(f"({fast * 1000:.0f} ms, {rss} MB)")

    step("200 connections at once")
    results = []
    threads = [threading.Thread(target=lambda: results.append(get("/ip"))) for _ in range(200)]
    [t.start() for t in threads]
    [t.join() for t in threads]
    assert results == [server_ip] * 200, len(results)
    ok()

    step("uploads arrive intact")
    data = os.urandom(1 << 20) * 60
    c = http.client.HTTPConnection(WEB, 80, timeout=60)
    t = time.time()
    c.request("POST", "/hash", data)
    assert c.getresponse().read().decode() == hashlib.sha256(data).hexdigest()
    ok(f"({60 * 8 / (time.time() - t):.0f} Mbit/s)")

    step("downloads arrive intact")
    t = time.time()
    data = get("/big/300000000", limit=90)
    took = time.time() - t
    assert hashlib.sha256(data).digest() == hashlib.sha256((bytes(range(256)) * 1171876)[:300000000]).digest()
    ok(f"({2400 / took:.0f} Mbit/s)")

    step("a dropped server blocks traffic, then everything resumes")
    stop_sshd()
    app.until("^Reconnecting blocked=True|^Reconnecting blocked=true", 20)
    late = []
    waiting = threading.Thread(target=lambda: late.append(get("/ip", limit=40)))
    waiting.start()
    time.sleep(2)
    assert late == []
    start_sshd()
    app.until("^Connected", 30)
    waiting.join()
    assert late == [server_ip], late
    assert lookup(1).endswith(socket.inet_aton(WEB))
    ok()

    step("a changed server identity is refused and stays blocked")
    stop_sshd()
    app.until("^Reconnecting")
    start_sshd("other")
    app.until("identity has changed", 30)
    time.sleep(1)
    assert app.p.poll() is None
    try:
        get("/ip", limit=3)
        raise AssertionError("traffic passed")
    except OSError:
        pass
    app.close()
    assert get("/ip") == direct_ip
    stop_sshd()
    start_sshd()
    ok()

    step("without the kill switch a drop opens the normal network")
    app = App(with_key, {"kill_switch": False})
    app.until("^Connected")
    stop_sshd()
    app.until("^Reconnecting blocked=false", 20)
    assert get("/ip") == direct_ip
    start_sshd()
    app.until("^Connected", 30)
    assert get("/ip") == server_ip
    app.close()
    ok()

    step("started with the computer, it waits for the network")
    stop_sshd()
    app = App(with_key, env={"HV_PATIENT": "1"})
    app.until("^Connecting.*cannot be reached", 20)
    start_sshd()
    app.until("^Connected", 30)
    assert get("/ip") == server_ip
    ok()

    step("memory stays flat over 6000 connections")
    memory = lambda: int(re.search(r"VmRSS:\s+(\d+)", open(f"/proc/{app.p.pid}/status").read())[1]) // 1024

    def churn():
        for _ in range(100):
            get("/ip")

    sizes = []
    for _ in range(3):
        threads = [threading.Thread(target=churn) for _ in range(20)]
        [t.start() for t in threads]
        [t.join() for t in threads]
        time.sleep(3)
        sizes.append(memory())
    assert sizes[2] - sizes[0] < 15, sizes
    app.close()
    ok(f"({sizes} MB)")

    step("losing the network card and getting it back")
    app = App(with_key)
    app.until("^Connected")
    sh(f"ip -n {CLIENT} link set vcli down")
    app.until("^Reconnecting.*no internet", 20)
    sh(f"ip -n {CLIENT} link set vcli up; ip -n {CLIENT} route replace default via {SSH_IP}")
    app.until("^Connected", 30)
    assert get("/ip") == server_ip
    app.close()
    ok()

    step("wrong password and wrong key are explained")
    app = App({**pinned, "password": "nope"})
    app.until("^Disconnected.*password")
    app = App({**with_key, "private_key": open(f"{WORK}/stranger").read()})
    app.until("^Disconnected.*private key")
    ok()

    if UDPGW:
        step("UDP through the gateway")
        gw = subprocess.Popen(["ip", "netns", "exec", SERVER, UDPGW, "--listen-addr", "127.0.0.1:7300",
                               "--loglevel", "none"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        time.sleep(0.5)
        app = App({**with_key, "udpgw_port": 7300}, {"direct_apps": ["/test/direct.exe"]})
        app.until("^Connected.*udp=true")
        assert udp(b"call") == server_ip + b" call"
        assert udp(b"z" * 1400).endswith(b"z" * 1400)
        gone = [udp(b"%d" % i) for i in range(400)]
        assert gone[-1] == server_ip + b" 399"
        app.close()
        gw.kill()
        ok()


if __name__ == "__main__":
    WORK = tempfile.mkdtemp(prefix="hv-live-")
    os.chmod(WORK, 0o755)
    child = None
    try:
        sh(f"useradd -M -s /usr/sbin/nologin {USER}; echo '{USER}:{PASSWORD}' | chpasswd; mkdir -p /run/sshd")
        for name in ("host", "other", "user", "stranger"):
            sh(f"ssh-keygen -q -t ed25519 -N '' -C '' -f {WORK}/{name}")
        sh(f"cp {WORK}/user.pub {WORK}/authorized_keys; chmod 644 {WORK}/authorized_keys")
        sh(f"""set -e
            ip netns add {SERVER}; ip netns add {CLIENT}
            ip link add vsrv netns {SERVER} type veth peer name vcli netns {CLIENT}
            ip -n {SERVER} link set lo up; ip -n {CLIENT} link set lo up
            ip -n {SERVER} addr add {SSH_IP}/24 dev vsrv; ip -n {CLIENT} addr add {CARD_IP}/24 dev vcli
            for a in {WEB} {IRAN} 1.1.1.1; do ip -n {SERVER} addr add $a/32 dev lo; done
            ip -n {SERVER} link set vsrv up; ip -n {CLIENT} link set vcli up
            ip -n {CLIENT} route add default via {SSH_IP}""")
        child = os.fork()
        if child == 0:
            internet()
        start_sshd()
        time.sleep(0.5)
        enter(CLIENT)
        main()
        print("all passed")
    finally:
        if child:
            os.kill(child, signal.SIGKILL)
        sh("pkill -x cli", check=False)
        sh(f"kill $(cat {WORK}/sshd.pid); pkill -f '[s]shd: {USER}'; ip netns del {SERVER}; ip netns del {CLIENT}; userdel {USER}", check=False)
        if os.environ.get("KEEP"):
            print("kept", WORK)
        else:
            shutil.rmtree(WORK, ignore_errors=True)
