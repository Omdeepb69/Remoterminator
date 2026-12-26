#!/bin/bash
# Starts an isolated headless GNOME session plus an agent, away from the real desktop and real config.
# usage: session.sh start|stop DIR
set -e
D=${2:?usage: session.sh start|stop DIR}; HERE=$(cd "$(dirname "$0")" && pwd)
if [ "$1" = stop ]; then
  for f in agent gnome; do
    pid=$(cat "${D:?}/$f.pid" 2>/dev/null || true)
    if [ -n "$pid" ]; then kill -- "-$pid" 2>/dev/null || true; : > "${D:?}/$f.pid"; fi
  done
  exit 0
fi
mkdir -p "$D"/{cfg/glib-2.0/settings,data/gnome-shell/extensions,cache,rt/config}
cp -r "$HERE"/../agent/extension/* "$D/data/gnome-shell/extensions/"
printf "[org/gnome/shell]\nenabled-extensions=['remoterminator@remoterminator.app']\nwelcome-dialog-last-shown-version='99'\n" > "$D/cfg/glib-2.0/settings/keyfile"
echo '{"bind":["127.0.0.1"],"port":47911,"name":"test-laptop","keep_awake_on_ac":false}' > "$D/rt/config/config.json"
cat > "$D/inner.sh" <<I
#!/bin/bash
export XDG_CONFIG_HOME=$D/cfg XDG_DATA_HOME=$D/data XDG_CACHE_HOME=$D/cache GSETTINGS_BACKEND=keyfile
unset DISPLAY WAYLAND_DISPLAY
echo "\$DBUS_SESSION_BUS_ADDRESS" > $D/bus
exec gnome-shell --headless --wayland --no-x11 --virtual-monitor 1920x1080 --wayland-display rt-test-0
I
chmod +x "$D/inner.sh"; : > "${D:?}/bus"
# Portals cannot start here and would stall every GTK program for half a minute; make them fail at once.
mkdir -p "$D/data/dbus-1/services"
for n in Desktop Documents; do printf "[D-BUS Service]\nName=org.freedesktop.portal.$n\nExec=/bin/false\n" > "$D/data/dbus-1/services/org.freedesktop.portal.$n.service"; done
XDG_DATA_HOME=$D/data setsid dbus-run-session -- "$D/inner.sh" > "$D/gnome.log" 2>&1 & echo $! > "$D/gnome.pid"
for i in $(seq 60); do sleep .25; [ -s "$D/bus" ] && DBUS_SESSION_BUS_ADDRESS=$(cat "$D/bus") busctl --user status org.gnome.Mutter.RemoteDesktop >/dev/null 2>&1 && break; done
sleep 1
RT_HOME=$D/rt DBUS_SESSION_BUS_ADDRESS=$(cat "$D/bus") setsid "$HERE/../agent/target/release/remoterminator" run > "$D/agent.log" 2>&1 & echo $! > "$D/agent.pid"
for i in $(seq 40); do sleep .1; [ -S "$D/rt/agent.sock" ] && exit 0; done
cat "$D/agent.log"; exit 1
