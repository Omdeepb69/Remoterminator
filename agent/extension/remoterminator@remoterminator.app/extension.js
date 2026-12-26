import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import Shell from 'gi://Shell';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';

// Session bus only, so nothing outside this login can reach it.
const IFACE = `<node><interface name="org.remoterminator.Shell">
  <method name="Ping"/>
  <method name="Windows"><arg type="s" direction="out"/></method>
  <method name="Apps"><arg type="s" direction="out"/></method>
  <method name="WindowAction"><arg type="u" direction="in"/><arg type="s" direction="in"/></method>
  <method name="Launch"><arg type="s" direction="in"/></method>
</interface></node>`;

export default class Remoterminator extends Extension {
    enable() {
        // GNOME ends every remote session when the screen locks. Keeping them allowed means the lock
        // screen itself is shown on the phone, where the password is typed as usual. Nothing is unlocked
        // here, and no part of the lock is weakened.
        this._allowed = Main.sessionMode.allowScreencast;
        Object.defineProperty(Main.sessionMode, 'allowScreencast', {
            configurable: true, enumerable: true, get: () => true, set: v => (this._allowed = v),
        });
        if (!this._allowed) // enabled while already locked: lift the block that is in place
            Main.sessionMode.emit('updated');
        this._dbus = Gio.DBusExportedObject.wrapJSObject(IFACE, this);
        this._dbus.export(Gio.DBus.session, '/org/remoterminator/Shell');
        this._name = Gio.bus_own_name(Gio.BusType.SESSION, 'org.remoterminator.Shell', Gio.BusNameOwnerFlags.NONE, null, null, null);
    }

    disable() {
        // Also runs in unlock-dialog mode, because the lock screen must stay visible remotely.
        Gio.bus_unown_name(this._name);
        this._dbus.unexport();
        this._dbus = null;
        Object.defineProperty(Main.sessionMode, 'allowScreencast', {
            configurable: true, enumerable: true, writable: true, value: this._allowed,
        });
        if (!this._allowed)
            Main.sessionMode.emit('updated');
    }

    Ping() {}

    _guard() {
        if (Main.sessionMode.isLocked)
            throw new GLib.Error(Gio.DBusError, Gio.DBusError.ACCESS_DENIED, 'The screen is locked');
    }

    _windows() {
        return global.display.get_tab_list(0, null);
    }

    Windows() {
        this._guard();
        const tracker = Shell.WindowTracker.get_default();
        return JSON.stringify(this._windows().map(w => {
            const r = w.get_frame_rect();
            return {
                id: w.get_id(), title: w.get_title() ?? '', class: w.get_wm_class() ?? '',
                app: tracker.get_window_app(w)?.get_name() ?? w.get_wm_class() ?? '',
                focused: w.has_focus(), minimized: w.minimized, maximized: w.get_maximized() === 3,
                workspace: w.get_workspace()?.index() ?? 0,
                rect: [r.x, r.y, r.width, r.height],
            };
        }));
    }

    WindowAction(id, action) {
        this._guard();
        const w = this._windows().find(x => x.get_id() === id);
        if (!w)
            throw new GLib.Error(Gio.DBusError, Gio.DBusError.FAILED, 'That window is gone');
        const now = global.get_current_time();
        switch (action) {
        case 'activate': Main.activateWindow(w); break;
        case 'close': w.delete(now); break;
        case 'minimize': w.minimize(); break;
        case 'maximize': w.get_maximized() === 3 ? w.unmaximize(3) : w.maximize(3); break;
        }
    }

    Apps() {
        this._guard();
        const usage = Shell.AppUsage.get_default();
        const used = usage.get_most_used().map(a => a.get_id());
        const rank = id => { const i = used.indexOf(id); return i < 0 ? 9999 : i; };
        const apps = Shell.AppSystem.get_default().get_installed().filter(a => a.should_show())
            .map(a => ({id: a.get_id(), name: a.get_display_name()}));
        apps.sort((a, b) => rank(a.id) - rank(b.id) || a.name.localeCompare(b.name));
        return JSON.stringify(apps);
    }

    Launch(id) {
        this._guard();
        const app = Shell.AppSystem.get_default().lookup_app(id);
        if (!app)
            throw new GLib.Error(Gio.DBusError, Gio.DBusError.FAILED, 'No such app');
        app.activate();
    }
}
