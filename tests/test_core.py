"""Pairing, permissions, terminals, files, jobs, system. usage: test_core.py DIR"""
import http.server, io, os, ssl, struct, subprocess, sys, threading, time, zipfile
from client import *

D = sys.argv[1]
BIN = os.path.join(os.path.dirname(os.path.abspath(__file__)), "../agent/target/release/remoterminator")
ENV = {**os.environ, "RT_HOME": f"{D}/rt"}


def cli(*a):
    return subprocess.run([BIN, *a], env=ENV, capture_output=True, text=True)


def pairing():
    p = subprocess.Popen([BIN, "pair"], env=ENV, stdout=subprocess.PIPE, text=True, bufsize=1)
    return p, next(l.strip() for l in p.stdout if l.startswith("remoterminator://"))


def refused(f, *a, has="", **k):
    try:
        f(*a, **k)
    except Refused as e:
        assert has in str(e), e
        return
    raise AssertionError("should have been refused")


def check(name, f):
    t = time.time()
    f()
    print(f"ok   {name} ({time.time() - t:.1f}s)", flush=True)


def t_pairing():
    refused(ph.pair, "wrong-secret", has="expired or was already used")
    ph.pair()
    assert "Paired with Test phone" in proc.stdout.read()
    refused(Phone(link).pair, has="already used")
    refused(ph.open, "file", dir="down", path="/etc/hostname", has="forbidden")  # terminal only by default
    assert cli("allow", ph.id, "all").returncode == 0
    other = Phone(link); other.id = ph.id  # right name, wrong key
    refused(other.open, "control", has="denied")
    stranger = Phone(link); stranger.fp = "x" * 43
    refused(stranger.open, "control", has="wrong certificate")


def t_unauthenticated_limits():
    c = Conn(ph.host, ph.port, ph.fp)
    c.s.sendall(struct.pack(">IB", 1 << 20, 1) + b"x" * 5000)
    try:
        assert c.s.recv(10) == b""
    except (ConnectionError, ssl.SSLError):
        pass


def t_terminal():
    t = ph.open("terminal", cols=60, rows=20)
    screen = {}
    def until(text, limit=10):
        t.s.settimeout(limit)
        while True:
            v = t.json()
            for i, runs in v.get("lines", []):
                screen[i] = "".join(r[1] for r in runs)
            if any(text in l for l in screen.values()):
                return v
    t.write(0x31, b"echo $((40+2))-$TERM\r"); until("42-xterm-256color")
    # A flood must not be sent line by line.
    t.write(0x31, b"seq 1 200000; echo flood-$((1+1))\r")
    n0 = time.time(); until("flood-2", 20); assert time.time() - n0 < 10
    t.write(0x31, b"sleep 77\r"); time.sleep(.5)
    tid = t.ok["term"]; t.s.close()
    t = ph.open("terminal", term=tid, cols=60, rows=20); screen.clear()
    until("sleep 77")
    ctl = Control(ph)
    assert next(x for x in ctl("term.list") if x["id"] == tid)["running"] == "sleep"
    t.send({"t": "view", "back": 1000}); v = t.json()
    while v.get("back") != 1000: v = t.json()
    assert v["depth"] > 3000
    ctl("term.close", term=tid)
    refused(ph.open, "terminal", term=tid, has="gone")


def t_files():
    ctl = Control(ph); base = f"{D}/files-{os.getpid()}"; os.makedirs(base + "/sub dir/deep")
    data = os.urandom(3_000_000)
    # upload, cut in the middle, resume
    up = dict(dir="up", path=base, name="blob.bin", size=len(data), upload="abc123")
    c = ph.open("file", **up)
    for i in range(0, 1_000_000, 50_000): c.write(0x40, data[i:i + 50_000]); c.read()
    c.s.close(); time.sleep(.3)
    c = ph.open("file", **up); off = c.ok["offset"]; assert off == 1_000_000, off
    for i in range(off, len(data), 50_000): c.write(0x40, data[i:i + 50_000]); c.read()
    c.write(0x41); assert c.json()["path"].endswith("blob.bin")
    assert open(base + "/blob.bin", "rb").read() == data
    # download, resuming from the middle
    def get(**k):
        c = ph.open("file", dir="down", **k); out = b""
        while True:
            kind, b = c.read()
            if kind == 0x41: return c.ok, out
            assert kind == 0x40, b
            out += b
    info, out = get(path=base + "/blob.bin"); assert out == data
    info, out = get(path=base + "/blob.bin", offset=2_000_000, size=info["size"], mtime=info["mtime"]); assert out == data[2_000_000:]
    info, out = get(path=base + "/blob.bin", offset=2_000_000, size=5, mtime=1); assert info["offset"] == 0 and out == data
    open(base + "/sub dir/deep/héllo.txt", "w").write("hi")
    os.symlink("/", base + "/sub dir/loop")
    info, out = get(path=base + "/sub dir")
    z = zipfile.ZipFile(io.BytesIO(out)); assert z.testzip() is None
    assert z.read("sub dir/deep/héllo.txt") == b"hi" and not any("loop" in n for n in z.namelist())
    refused(ph.open, "file", dir="up", path=base, name="../evil", size=1, upload="x1", has="cannot be used")
    refused(ph.open, "file", dir="up", path=base, name="a", sub="../..", size=1, upload="x1", has="cannot be used")
    refused(ph.open, "file", dir="up", path=base, name="big", size=10**15, upload="x2", has="free space")
    assert [e["name"] for e in ctl("fs.search", path=base, query="LLO tx")["entries"]] == ["héllo.txt"]
    assert ctl("fs.preview", path=base + "/sub dir/deep/héllo.txt")["text"] == "hi"
    assert ctl("fs.preview", path=base + "/blob.bin")["kind"] == "none"
    refused(ctl, "fs.preview", path="/dev/zero", has="regular")
    ctl("fs.rename", path=base + "/blob.bin", name="b2.bin"); assert os.path.exists(base + "/b2.bin")
    refused(ctl, "fs.rename", path=base + "/b2.bin", name="sub dir", has="exists")
    assert ctl("fs.list", path=base)["entries"][0]["name"] == "sub dir"


def t_jobs():
    ctl = Control(ph)
    good = ctl("job.start", name="good", command="echo start; sleep 1; echo \"it's $((1+1))\"", cwd="~")
    bad = ctl("job.start", name="bad", command="exit 3", cwd="/")
    long = ctl("job.start", name="long", command="sleep 60", cwd="/")
    seen = {}
    while len(seen) < 2:
        n = ctl.event(lambda e: e.get("ev") == "notice" and e["notice"]["link"].startswith("job/"))["notice"]
        seen[n["link"][4:]] = n
    assert "finished" in seen[good["id"]]["title"] and "Exit code 3" in seen[bad["id"]]["body"]
    assert "it's 2" in ctl("job.log", job=good["id"])["text"]
    ctl("job.stop", job=long["id"])
    for _ in range(20):
        j = next(j for j in ctl("job.list")["jobs"] if j["id"] == long["id"])
        if j["state"] != "running": break
        time.sleep(.4)
    assert j["state"] == "stopped", j
    p = subprocess.Popen(["sleep", "1.5"]); ctl("job.watch", pid=p.pid); p.wait()
    assert "sleep has ended" in ctl.event(lambda e: e.get("ev") == "notice" and e["notice"]["link"] == "jobs")["notice"]["title"]
    assert len(Control(ph)("notices", since=0)) >= 4


def t_system():
    ctl = Control(ph); ctl.c.send({"op": "stats", "every": 500})
    s = [ctl.event(lambda e: e.get("ev") == "stats")["s"] for _ in range(3)][-1]
    assert s["mem"]["used"] > 0 and len(s["cores"]) == os.cpu_count() and s["disks"]
    p = subprocess.Popen(["sleep", "300"])
    st = int(open(f"/proc/{p.pid}/stat").read().rsplit(")", 1)[1].split()[19])
    refused(ctl, "sys.signal", pid=p.pid, start=st + 1, has="already ended")
    ctl("sys.signal", pid=p.pid, start=st); assert p.wait(5) == -15
    assert len(ctl("sys.processes")) > 20 and len(ctl("sys.services")) > 20
    assert ctl("sys.service", scope="system", unit="cron.service", action="restart")["terminal"].startswith("sudo ")
    refused(ctl, "sys.service", scope="system", unit="a;b", action="restart", has="Bad unit")
    assert isinstance(ctl("sys.containers"), list)
    assert any(x["port"] == ph.port for x in ctl("sys.ports"))


def t_tunnel():
    class H(http.server.BaseHTTPRequestHandler):
        def do_GET(self): self.send_response(200); self.end_headers(); self.wfile.write(b"dev server")
        def log_message(self, *a): pass
    srv = http.server.HTTPServer(("127.0.0.1", 0), H); threading.Thread(target=srv.serve_forever, daemon=True).start()
    c = ph.open("tunnel", port=srv.server_port); c.s.sendall(b"GET / HTTP/1.0\r\n\r\n")
    out = b""
    while b := c.s.recv(999): out += b
    assert out.endswith(b"dev server"); srv.shutdown()


def t_revocation():
    ctl = Control(ph)
    ctl("device.perms", device=ph.id, perms={"desktop": True, "terminal": True, "files": False, "system": True}); time.sleep(.3)
    refused(ph.open, "file", dir="down", path="/etc/hostname", has="forbidden")
    ctl = Control(ph)
    refused(ctl, "fs.list", path="/", has="permission")
    refused(ctl, "device.perms", device=ph.id, perms={"files": True}, has="only be added on the laptop")
    assert cli("allow", ph.id, "all").returncode == 0; time.sleep(.3)
    t = ph.open("terminal", cols=80, rows=24)
    r = cli("revoke", ph.id); assert "Revoked" in r.stdout, r.stderr
    t.s.settimeout(3)
    try:
        while True: t.read()
    except (EOFError, ssl.SSLError, ConnectionError): pass
    refused(ph.open, "control", has="denied")
    mode = oct(os.stat(f"{D}/rt/config/key.pem").st_mode)[-3:]; assert mode == "600", mode


if __name__ == "__main__":
    proc, link = pairing()
    ph = Phone(link)
    try:
        check("pairing works once and pins both sides", t_pairing)
        check("unauthenticated peers are cut off", t_unauthenticated_limits)
        for n, f in [("terminals survive disconnects and floods", t_terminal), ("files transfer, resume and stay confined", t_files), ("jobs report success and failure", t_jobs), ("system view and control", t_system), ("port tunnel", t_tunnel)]:
            check(n, f)
        check("permissions and revocation bite immediately", t_revocation)
    finally:
        proc.kill()
