"""Full-motion video through a throttled link. usage: test_network.py DIR"""
import collections, os, socket, subprocess, sys, threading, time
import test_desktop as T, test_core
D = sys.argv[1]
AGENT = open(f"{D}/agent.pid").read().strip()


class Link:
    """One-way delay and a rate limit with an unlimited queue: a mobile network at its worst."""
    def __init__(self, port):
        self.port, self.bps, self.delay, self.waits = port, 1e9, 0, []
        self.l = socket.create_server(("127.0.0.1", 0)); self.me = self.l.getsockname()[1]
        threading.Thread(target=self.accept, daemon=True).start()
    def accept(self):
        while True:
            a, _ = self.l.accept(); b = socket.create_connection(("127.0.0.1", self.port))
            b.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 32768)
            for s in (a, b): s.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            self.pipe(a, b, False); self.pipe(b, a, True)
    def pipe(self, src, dst, limited):
        q, cv, free = collections.deque(), threading.Condition(), [0.0]
        def rd():
            while True:
                try: b = src.recv(1400)
                except OSError: b = b""
                now = time.time(); start = max(now, free[0]); 
                free[0] = start + (len(b) * 8 / self.bps if limited else 0)
                if limited: self.waits.append((now, free[0] - now))
                with cv: q.append((free[0] + self.delay, b)); cv.notify()
                if not b: return
        def wr():
            while True:
                with cv:
                    while not q: cv.wait()
                    t, b = q.popleft()
                time.sleep(max(0, t - time.time()))
                try:
                    if not b: dst.shutdown(socket.SHUT_WR); return
                    dst.sendall(b)
                except OSError: return
        for f in (rd, wr): threading.Thread(target=f, daemon=True).start()


def cpu():
    f = open(f"/proc/{AGENT}/stat").read().rsplit(")", 1)[1].split(); return (int(f[11]) + int(f[12])) / os.sysconf("SC_CLK_TCK")


proc, link = T.pairing(); T.ph = T.Phone(link); T.ph.pair(); T.cli('allow', T.ph.id, 'all'); test_core.ph = T.ph
net = Link(T.ph.port); T.ph.port = net.me
m = subprocess.Popen(["/usr/bin/python3", os.path.join(os.path.dirname(os.path.abspath(__file__)), "motion.py")], env=T.SES, stderr=subprocess.DEVNULL); time.sleep(1.5)
bad = 0
try:
    d = T.Desk(); d.pump(.5); d.key(0xff1b, 1); d.key(0xff1b, 0); d.c.s.close()
    only = sys.argv[2] if len(sys.argv) > 2 else ""
    for name, mbps, delay, secs in [x for x in [("home Wi-Fi", 60, .003, 12), ("4G", 8, .04, 12), ("weak 3G", 1.2, .08, 14), ("4G that collapses to 0.6 Mbit/s", 8, .04, 16)] if only in x[0]]:
        net.bps, net.delay = mbps * 1e6, delay; d = T.Desk(); 
        if "collapses" in name: d.pump(7); net.bps = .6e6; d.pump(3.5)
        else: d.pump(secs / 2)
        t0, n0, c0 = time.time(), len(d.frames), cpu(); d.pump(secs / 2 if "collapses" not in name else 5)
        el = time.time() - t0; w = sorted(x[1] for x in net.waits if x[0] > t0) or [0]; s = d.msg("stats"); fps = (len(d.frames) - n0) / el
        kbps = sum(f[4] for f in d.frames[n0:]) * 8 / el / 1000; p95 = w[int(len(w) * .95)]
        print(f"{name:34} {fps:5.1f} fps {s['w']}x{s['h']} {s['encoder']:8} {kbps:6.0f} kbit/s  queue p50 {w[len(w)//2]*1000:4.0f} ms p95 {p95*1000:4.0f} ms  agent CPU {100*(cpu()-c0)/el:3.0f}%")
        if only:
            print("keyframes", [(round(f[0] - t0, 1), f[4] // 1000, f[2]) for f in d.frames if f[1]])
            for m_ in d.msgs:
                if m_["t"] == "stats": print({k: m_[k] for k in ("fps", "kbps", "target", "rtt", "w", "encoder")})
        bad |= p95 > .5 or fps < 4; d.c.s.close(); time.sleep(.5)
finally:
    m.kill(); proc.kill()
sys.exit(bad)
