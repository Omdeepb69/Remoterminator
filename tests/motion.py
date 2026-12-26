"""A window full of constant motion, the worst case for screen video."""
import sys, random, gi
gi.require_version("Gtk", "4.0"); from gi.repository import Gtk, GLib
words = open("/usr/share/common-licenses/GPL-3").read().split()
def go(app):
    w = Gtk.ApplicationWindow(application=app); a = Gtk.DrawingArea(); w.set_child(a); t = [0]
    def draw(a, c, W, H):
        t[0] += 1; r = random.Random(1); c.set_source_rgb(.1, .1, .15); c.paint(); c.set_font_size(20)
        for i in range(60):
            y = (i * 30 - t[0] * 12) % 1800 - 60; c.set_source_rgb(r.random(), r.random(), 1); c.move_to(20, y); c.show_text(" ".join(words[i * 14:i * 14 + 16]))
    a.set_draw_func(draw); w.fullscreen(); w.present(); GLib.timeout_add(33, lambda: a.queue_draw() or True)
app = Gtk.Application(application_id="t.motion"); app.connect("activate", go); app.run([])
