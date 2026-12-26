"""A full-screen window that records every input it receives. Run inside the test session."""
import sys, gi
gi.require_version("Gtk", "4.0"); from gi.repository import Gtk, Gdk, GLib
log = open(sys.argv[1], "w", buffering=1)
def go(app):
    w = Gtk.ApplicationWindow(application=app, title="Probe window"); e = Gtk.TextView(); w.set_child(e)
    k = Gtk.EventControllerKey(propagation_phase=Gtk.PropagationPhase.CAPTURE)
    k.connect("key-pressed", lambda c, v, code, st: (log.write(f"key {Gdk.keyval_name(v)} {int(st) & 0x400000d}\n"), False)[1]); w.add_controller(k)
    k.connect("key-released", lambda c, v, code, st: log.write(f"up {Gdk.keyval_name(v)}\n"))
    g = Gtk.GestureClick(button=0, propagation_phase=Gtk.PropagationPhase.CAPTURE)
    g.connect("pressed", lambda g, n, x, y: log.write(f"click {g.get_current_button()} {x:.0f} {y:.0f}\n")); w.add_controller(g)
    s = Gtk.EventControllerScroll(flags=Gtk.EventControllerScrollFlags.VERTICAL, propagation_phase=Gtk.PropagationPhase.CAPTURE)
    s.connect("scroll", lambda c, x, y: (log.write(f"scroll {y:.2f}\n"), False)[1]); w.add_controller(s)
    e.get_buffer().connect("changed", lambda b: log.write("text " + b.get_text(b.get_start_iter(), b.get_end_iter(), False).replace("\n", "|") + "\n"))
    w.fullscreen(); w.present(); GLib.timeout_add(600, lambda: log.write("ready\n") and False)
app = Gtk.Application(application_id="t.probe"); app.connect("activate", go); app.run([])
