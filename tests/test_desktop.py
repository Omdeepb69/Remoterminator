"""Live video, input, clipboard, lock screen. usage: test_desktop.py DIR"""
import os, struct, subprocess, sys, time
from client import *
from test_core import cli, pairing, check, refused
import test_core

D = sys.argv[1]
SES = {**os.environ, "DBUS_SESSION_BUS_ADDRESS": open(f"{D}/bus").read().strip(), "WAYLAND_DISPLAY": "rt-test-0", "GDK_BACKEND": "wayland", "GSK_RENDERER": "cairo", "GDK_DEBUG": "no-portals", "GTK_USE_PORTAL": "0", "GTK_A11Y": "none"}
SES.pop("DISPLAY", None)
LOG = f"{D}/probe.log"


class Desk:
    def __init__(self, **k):
        self.c = ph.open("desktop", **{"fps": 30, "cursor": True, **k})
        self.frames, self.msgs, self.data = [], [], b""

    def pump(self, secs, until=None, ack=True):
        end = time.time() + secs
        while time.time() < end:
            self.c.s.settimeout(max(.02, end - time.time()))
            try:
                k, b = self.c.read()
            except TimeoutError:
                break
            if k == 0x10:
                key, seq, w, h = struct.unpack(">BIHH", b[:9])
                self.frames.append((time.time(), key, w, h, len(b) - 9)); self.data += b[9:]
                if ack: self.c.write(0x21, struct.pack(">I", seq))
            elif k == 1:
                self.msgs.append(json.loads(b))
            if until and until(): return True
        return bool(until and until())

    def inp(self, fmt, *a): self.c.write(0x20, struct.pack(">" + fmt, *a))
    def move(self, x, y): self.inp("BHH", 0, round(x / 1919 * 65535), round(y / 1079 * 65535))
    def button(self, b, down): self.inp("BBB", 1, b, down)
    def key(self, sym, down): self.inp("BIB", 3, sym, down)
    def text(self, t): self.c.write(0x20, b"\x04" + t.encode())
    def msg(self, t): return next((m for m in reversed(self.msgs) if m["t"] == t), None)

    def picture(self, name):
        open(f"{D}/{name}.h264", "wb").write(self.data)
        r = subprocess.run(["ffmpeg", "-v", "error", "-y", "-i", f"{D}/{name}.h264", "-update", "1", f"{D}/{name}.png"], capture_output=True, text=True)
        assert r.returncode == 0 and not r.stderr.strip(), r.stderr[-400:]


def log(): return open(LOG).read()
def wait(d, text, secs=4):
    assert d.pump(secs, lambda: text in log()), f"{text!r} not seen in:\n{log()[-500:]}"


def t_video():
    d = Desk(); assert (d.c.ok["w"], d.c.ok["h"]) == (1920, 1080)
    assert d.pump(5, lambda: d.frames), "no picture"
    assert d.frames[0][1] == 1, "must begin with a complete picture"
    d.move(900, 500); d.pump(1); n = len(d.frames)
    d.pump(4); idle = len(d.frames) - n
    d.pump(2); assert idle < 12, f"{idle} frames while nothing moved"
    d.picture("desk"); print("     stats", d.msg("stats"))


def t_input():
    d = Desk(); d.pump(.5)
    d.move(700, 400); d.button(0, 1); d.button(0, 0); wait(d, "click 1 700 400")
    d.inp("BhhB", 2, 0, 150, 0); d.inp("BhhB", 2, 0, 0, 1); wait(d, "scroll 15.00")
    d.move(1200, 300); d.button(1, 1); d.button(1, 0); wait(d, "click 3 1200 300")
    d.pump(.6); d.key(0xff1b, 1); d.key(0xff1b, 0); d.pump(.6)  # close the context menu
    d.move(700, 400); d.button(0, 1); d.button(0, 0); d.pump(.2)
    d.text("Pa$$ w0rd_{X}~|\n"); wait(d, "text Pa$$ w0rd_{X}~||")
    d.key(0xffe3, 1); d.key(ord("a"), 1); d.key(ord("a"), 0); wait(d, "key a 4")
    d.text("");
    d.c.s.close(); time.sleep(.8)  # connection lost with Ctrl held
    assert "up Control_L" in log(), "Ctrl stayed pressed after the connection dropped"
    d = Desk(); d.pump(.5); d.text("é नमस्ते 🙂"); wait(d, "é नमस्ते 🙂")


def t_latency():
    d = Desk(); d.pump(1.5); times = []
    for i in range(12):
        n = len(d.frames); t = time.time(); d.text("m"); assert d.pump(2, lambda: len(d.frames) > n); times.append(time.time() - t); d.pump(.15)
    times.sort(); print(f"     key press to picture: median {times[6] * 1000:.0f} ms, worst {times[-1] * 1000:.0f} ms")
    assert times[6] < .15


def t_slow_link():
    # Acknowledge nothing: frames must stop instead of piling up.
    d = Desk(); d.pump(1.5)
    n = len(d.frames)
    for i in range(60): d.text("x"); d.pump(.05, ack=False)
    assert len(d.frames) - n <= 18, len(d.frames) - n


def t_clipboard():
    d = Desk(); d.pump(.5)
    d.c.send({"t": "clip", "text": "from phone ✓"}); d.pump(.3)
    d.move(700, 400); d.button(0, 1); d.button(0, 0)
    d.key(0xffe3, 1); d.key(ord("v"), 1); d.key(ord("v"), 0); wait(d, "from phone ✓")
    d.key(ord("a"), 1); d.key(ord("a"), 0); d.key(ord("c"), 1); d.key(ord("c"), 0); d.key(0xffe3, 0)
    assert d.pump(3, lambda: d.msg("clip")), "nothing came back"
    assert "from phone ✓" in d.msg("clip")["text"]


def t_windows():
    c = Control(ph); w = c("desk.windows"); assert any(x["title"] == "Probe window" for x in w), w
    c("desk.apps"); s = c("state"); assert s["desk"]["session"] and s["desk"]["extension"], s
    refused(c, "desk.launch", app="nope.desktop")


def t_lock():
    c = Control(ph); d = Desk(); d.pump(1)
    c("desk.lock"); assert d.pump(5, lambda: d.msg("locked") and d.msg("locked")["on"]), d.msgs
    assert not d.msg("closed"), "the stream ended at the lock screen"
    refused(c, "desk.windows")
    d.pump(1.5); n = len(d.frames); d.move(500, 500); d.key(0xffe1, 1); d.key(0xffe1, 0); d.text("w")
    d.pump(2); assert len(d.frames) > n, "the lock screen is not visible"
    d.c.s.close(); time.sleep(.3)
    d = Desk(); assert d.c.ok["locked"] and d.pump(5, lambda: d.frames), "cannot connect while locked"
    d.text("w"); d.pump(1.5); d.picture("locked")


if __name__ == "__main__":
    proc, link = pairing(); ph = Phone(link); ph.pair(); test_core.ph = ph; test_core.cli('allow', ph.id, 'all')
    probe = None
    try:
        check("desktop streams and rests when idle", t_video)
        open(LOG, "w").close(); probe = subprocess.Popen(["/usr/bin/python3", os.path.join(os.path.dirname(os.path.abspath(__file__)), "probe.py"), LOG], env=SES, stderr=open(f"{D}/probe.err", "w"))
        for _ in range(50):
            time.sleep(.2)
            if os.path.exists(LOG) and "ready" in log(): break
        d = Desk(); d.pump(.5); d.key(0xff1b, 1); d.key(0xff1b, 0); d.pump(.8); d.c.s.close()  # GNOME starts in its overview
        for n, f in [("pointer, keys, scrolling and typing arrive", t_input), ("latency", t_latency), ("a stalled phone does not build a backlog", t_slow_link), ("clipboard both ways", t_clipboard), ("window list", t_windows), ("lock screen stays visible", t_lock)]:
            check(n, f)
    finally:
        proc.kill()
        if probe: probe.kill()
