//! The live desktop: Mutter's own remote-desktop interface, the one GNOME's built-in sharing uses. It
//! works on Wayland, needs no per-connection approval, and only this user can reach it.
use crate::{app::App, net::Tls, video::*, wire};
use anyhow::{bail, Context, Result};
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use zbus::zvariant::{OwnedFd, OwnedObjectPath, OwnedValue, Value as V};
use zbus::{Connection, Proxy};

const RD: &str = "org.gnome.Mutter.RemoteDesktop";
const SC: &str = "org.gnome.Mutter.ScreenCast";
const EXT: &str = "org.remoterminator.Shell";
const TEXT: &str = "text/plain;charset=utf-8";

#[derive(Default)]
pub struct Desk {
    bus: tokio::sync::Mutex<Option<Connection>>,
    viewers: AtomicUsize,
}

impl Desk {
    async fn bus(&self) -> Result<Connection> {
        let mut b = self.bus.lock().await;
        if let Some(c) = b.as_ref() {
            // The bus may have restarted together with the login session.
            if c.call_method(Some("org.freedesktop.DBus"), "/", Some("org.freedesktop.DBus.Peer"), "Ping", &()).await.is_ok() {
                return Ok(c.clone());
            }
        }
        let c = Connection::session().await?;
        *b = Some(c.clone());
        Ok(c)
    }
    pub async fn present(&self) -> bool {
        let Ok(c) = self.bus().await else { return false };
        c.call_method(Some("org.freedesktop.DBus"), "/", Some("org.freedesktop.DBus"), "NameHasOwner", &(RD,)).await.ok().and_then(|m| m.body().deserialize::<bool>().ok()).unwrap_or(false)
    }
    pub async fn locked(&self) -> Option<bool> {
        let c = self.bus().await.ok()?;
        let r = c.call_method(Some("org.gnome.ScreenSaver"), "/org/gnome/ScreenSaver", Some("org.gnome.ScreenSaver"), "GetActive", &()).await.ok()?;
        r.body().deserialize().ok()
    }
    pub async fn lock(&self) -> Result<Value> {
        self.bus().await?.call_method(Some("org.gnome.ScreenSaver"), "/org/gnome/ScreenSaver", Some("org.gnome.ScreenSaver"), "Lock", &()).await.context("Could not lock the screen")?;
        Ok(Value::Null)
    }
    /// The companion Shell extension: window list, app list, and keeping the lock screen visible.
    async fn ext<B: serde::Serialize + zbus::zvariant::DynamicType>(&self, method: &str, body: &B) -> Result<zbus::Message> {
        self.bus().await?.call_method(Some(EXT), "/org/remoterminator/Shell", Some(EXT), method, body).await
            .map_err(|_| anyhow::anyhow!("The Remoterminator Shell extension is not running. Log out of the laptop and back in once after installing."))
    }
    pub async fn extension(&self) -> bool {
        self.ext("Ping", &()).await.is_ok()
    }
    async fn ext_json(&self, m: &str) -> Result<Value> {
        let r = self.ext(m, &()).await?;
        Ok(serde_json::from_str(&r.body().deserialize::<String>()?)?)
    }
    pub async fn windows(&self) -> Result<Value> {
        self.ext_json("Windows").await
    }
    pub async fn apps(&self) -> Result<Value> {
        self.ext_json("Apps").await
    }
    pub async fn window(&self, id: u64, action: &str) -> Result<Value> {
        self.ext("WindowAction", &(id as u32, action)).await?;
        Ok(Value::Null)
    }
    pub async fn launch(&self, id: &str) -> Result<Value> {
        self.ext("Launch", &(id,)).await?;
        Ok(Value::Null)
    }
}

pub async fn state(app: &App) -> Value {
    let present = app.desk.present().await;
    let locked = if present { app.desk.locked().await } else { None };
    json!({"session": present, "locked": locked, "extension": present && app.desk.extension().await, "viewers": app.desk.viewers.load(Ordering::Relaxed)})
}

struct Session {
    bus: Connection,
    rd: Proxy<'static>,
    stream: OwnedObjectPath,
    size: (f64, f64),
    clip: Mutex<String>,
    held: Mutex<(BTreeSet<u32>, BTreeSet<i32>)>,
}

async fn monitors(c: &Connection) -> Result<Vec<Value>> {
    type Mode = (String, i32, i32, f64, f64, Vec<f64>, HashMap<String, OwnedValue>);
    type Mon = ((String, String, String, String), Vec<Mode>, HashMap<String, OwnedValue>);
    type Logical = (i32, i32, f64, u32, bool, Vec<(String, String, String, String)>, HashMap<String, OwnedValue>);
    let r = c.call_method(Some("org.gnome.Mutter.DisplayConfig"), "/org/gnome/Mutter/DisplayConfig", Some("org.gnome.Mutter.DisplayConfig"), "GetCurrentState", &()).await?;
    let (_, _, logical, _): (u32, Vec<Mon>, Vec<Logical>, HashMap<String, OwnedValue>) = r.body().deserialize()?;
    let mut v: Vec<Value> = logical.iter().filter_map(|l| l.5.first().map(|m| json!({"id": m.0, "name": m.2, "primary": l.4}))).collect();
    v.sort_by_key(|m| m["primary"] != true);
    Ok(v)
}

impl Session {
    async fn open(app: &App, monitor: &str, cursor: bool) -> Result<(Self, u32, Vec<Value>)> {
        let bus = app.desk.bus().await?;
        let mons = monitors(&bus).await.unwrap_or_default();
        let pick = mons.iter().find(|m| m["id"] == monitor).or(mons.first()).and_then(|m| m["id"].as_str()).unwrap_or("").to_string();
        let r = bus.call_method(Some(RD), "/org/gnome/Mutter/RemoteDesktop", Some(RD), "CreateSession", &()).await?;
        let rp: OwnedObjectPath = r.body().deserialize()?;
        let rd: Proxy<'static> = Proxy::new(&bus, RD, rp, "org.gnome.Mutter.RemoteDesktop.Session").await?;
        let opened = async {
            let sid: String = rd.get_property("SessionId").await?;
            let props = HashMap::from([("remote-desktop-session-id", V::from(sid)), ("disable-animations", V::from(true))]);
            let r = bus.call_method(Some(SC), "/org/gnome/Mutter/ScreenCast", Some(SC), "CreateSession", &(props,)).await?;
            let sp: OwnedObjectPath = r.body().deserialize()?;
            let props = HashMap::from([("cursor-mode", V::from(if cursor { 1u32 } else { 0 }))]);
            let r = bus.call_method(Some(SC), &sp, Some("org.gnome.Mutter.ScreenCast.Session"), "RecordMonitor", &(pick.as_str(), props)).await?;
            let stream: OwnedObjectPath = r.body().deserialize()?;
            let st: Proxy<'static> = Proxy::new(&bus, SC, stream.clone(), "org.gnome.Mutter.ScreenCast.Stream").await?;
            let mut added = st.receive_signal("PipeWireStreamAdded").await?;
            rd.call_method("Start", &()).await?;
            let m = tokio::time::timeout(Duration::from_secs(6), added.next()).await.context("the desktop did not deliver a stream")?.context("stream closed")?;
            let node: u32 = m.body().deserialize()?;
            let p: HashMap<String, OwnedValue> = st.get_property("Parameters").await.unwrap_or_default();
            let size = p.get("size").and_then(|v| <(i32, i32)>::try_from(v.clone()).ok()).unwrap_or((1920, 1080));
            Ok::<_, anyhow::Error>((stream, node, (size.0 as f64, size.1 as f64)))
        }
        .await;
        match opened {
            Ok((stream, node, size)) => Ok((Self { bus, rd, stream, size, clip: Default::default(), held: Default::default() }, node, mons)),
            Err(e) => {
                let _ = rd.call_method("Stop", &()).await;
                Err(e)
            }
        }
    }

    async fn call<B: serde::Serialize + zbus::zvariant::DynamicType>(&self, m: &str, b: &B) -> Result<()> {
        Ok(self.rd.call_noreply(m, b).await?)
    }
    async fn key(&self, sym: u32, down: bool) -> Result<()> {
        {
            let mut h = self.held.lock().unwrap();
            if down { h.0.insert(sym) } else { h.0.remove(&sym) };
        }
        self.call("NotifyKeyboardKeysym", &(sym, down)).await
    }
    async fn button(&self, b: i32, down: bool) -> Result<()> {
        {
            let mut h = self.held.lock().unwrap();
            if down { h.1.insert(b) } else { h.1.remove(&b) };
        }
        self.call("NotifyPointerButton", &(b, down)).await
    }
    /// A lost connection must not leave Ctrl or a mouse button pressed on the laptop.
    async fn release(&self) {
        let (keys, buttons) = std::mem::take(&mut *self.held.lock().unwrap());
        for k in keys {
            let _ = self.call("NotifyKeyboardKeysym", &(k, false)).await;
        }
        for b in buttons {
            let _ = self.call("NotifyPointerButton", &(b, false)).await;
        }
    }

    async fn input(&self, b: &[u8], app: &App) -> Result<()> {
        let u16at = |i: usize| b.get(i..i + 2).map(|x| u16::from_be_bytes([x[0], x[1]])).context("short input");
        match b.first() {
            Some(0) => {
                let f = |v: u16, n: f64| v as f64 / 65535.0 * (n - 1.0);
                let (x, y) = (f(u16at(1)?, self.size.0), f(u16at(3)?, self.size.1));
                self.call("NotifyPointerMotionAbsolute", &(self.stream.as_str(), x, y)).await
            }
            Some(1) if b.len() >= 3 => self.button(match b[1] { 1 => 0x111, 2 => 0x112, _ => 0x110 }, b[2] != 0).await,
            Some(2) if b.len() >= 6 => {
                let (dx, dy) = (u16at(1)? as i16 as f64 / 10.0, u16at(3)? as i16 as f64 / 10.0);
                // 4 = finger source, so applications scroll smoothly; 1 = the gesture ended.
                self.call("NotifyPointerAxis", &(dx, dy, 4u32 | (b[5] != 0) as u32)).await
            }
            Some(3) if b.len() >= 6 => self.key(u32::from_be_bytes([b[1], b[2], b[3], b[4]]), b[5] != 0).await,
            Some(4) => self.text(std::str::from_utf8(&b[1..])?, app).await,
            _ => bail!("unknown input"),
        }
    }
    async fn tap(&self, sym: u32) -> Result<()> {
        self.key(sym, true).await?;
        self.key(sym, false).await
    }
    async fn text(&self, t: &str, app: &App) -> Result<()> {
        // Characters outside the laptop's keyboard layout cannot be pressed; those go by clipboard.
        if t.chars().all(|c| c.is_ascii()) {
            for c in t.chars() {
                match keysym(c) {
                    Some(k) => self.tap(k).await?,
                    None => continue,
                }
            }
            return Ok(());
        }
        self.offer(t).await?;
        let w = app.desk.windows().await.unwrap_or_default();
        let class = w.as_array().and_then(|a| a.iter().find(|w| w["focused"] == true)).and_then(|w| w["class"].as_str()).unwrap_or("").to_lowercase();
        let term = ["term", "console", "kitty", "alacritty", "ghostty", "ptyxis"].iter().any(|t| class.contains(t));
        self.key(0xffe3, true).await?;
        if term {
            self.key(0xffe1, true).await?;
        }
        self.tap('v' as u32).await?;
        if term {
            self.key(0xffe1, false).await?;
        }
        self.key(0xffe3, false).await
    }
    async fn offer(&self, t: &str) -> Result<()> {
        *self.clip.lock().unwrap() = t.into();
        let o = HashMap::from([("mime-types", V::from(vec![TEXT, "UTF8_STRING", "text/plain"]))]);
        self.call("SetSelection", &(o,)).await
    }
    async fn give(&self, serial: u32) -> Result<()> {
        let fd: OwnedFd = self.rd.call("SelectionWrite", &(serial,)).await?;
        let t = self.clip.lock().unwrap().clone();
        let mut f = tokio::fs::File::from_std(std::fs::File::from(std::os::fd::OwnedFd::from(fd)));
        let ok = f.write_all(t.as_bytes()).await.is_ok() && f.flush().await.is_ok();
        drop(f);
        self.call("SelectionWriteDone", &(serial, ok)).await
    }
    async fn take(&self) -> Result<String> {
        let fd: OwnedFd = self.rd.call("SelectionRead", &(TEXT,)).await?;
        let f = tokio::fs::File::from_std(std::fs::File::from(std::os::fd::OwnedFd::from(fd)));
        let mut b = vec![];
        tokio::time::timeout(Duration::from_secs(3), f.take(512 << 10).read_to_end(&mut b)).await??;
        Ok(String::from_utf8_lossy(&b).into_owned())
    }
}

fn keysym(c: char) -> Option<u32> {
    match c {
        '\n' | '\r' => Some(0xff0d),
        '\t' => Some(0xff09),
        ' '..='~' => Some(c as u32),
        _ => None,
    }
}

fn settings(v: &Value) -> Settings {
    let n = |k: &str, d: u64| v[k].as_u64().unwrap_or(d) as u32;
    Settings { max_width: n("maxw", 0), fps: n("fps", 30), cap_kbps: n("cap", 0), mode: v["mode"].as_str().unwrap_or("auto").into() }
}

pub async fn run(app: Arc<App>, mut s: Tls, req: Value) -> Result<()> {
    let opened = async {
        if !app.desk.present().await {
            return Err(("nosession", "Nobody is logged in to the laptop's desktop. Terminal and files still work.".to_string()));
        }
        let locked = app.desk.locked().await == Some(true);
        if locked && !app.desk.extension().await {
            return Err(("locked", "The screen is locked, and the Shell extension that shows the lock screen remotely is not running.".to_string()));
        }
        Session::open(&app, req["monitor"].as_str().unwrap_or(""), req["cursor"].as_bool().unwrap_or(true)).await.map_err(|e| ("failed", format!("{e:#}")))
    };
    let (sess, node, mons) = match opened.await {
        Ok(x) => x,
        Err((code, m)) => return wire::send(&mut s, &json!({"t": "err", "code": code, "message": m})).await,
    };
    gstreamer::init()?; // only now: a terminal-only agent never loads it
    app.desk.viewers.fetch_add(1, Ordering::Relaxed);
    let r = stream(&app, &sess, node, mons, s, req).await;
    sess.release().await;
    let _ = sess.rd.call_method("Stop", &()).await;
    if app.desk.viewers.fetch_sub(1, Ordering::Relaxed) == 1 && app.cfg.lock_on_disconnect {
        let _ = app.desk.lock().await;
    }
    r
}

struct StopOnDrop(Arc<Video>);
impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.stop();
    }
}

async fn stream(app: &Arc<App>, sess: &Session, node: u32, mons: Vec<Value>, mut s: Tls, req: Value) -> Result<()> {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Out>(48);
    wire::send(&mut s, &json!({"t": "ok", "w": sess.size.0, "h": sess.size.1, "monitors": mons, "locked": app.desk.locked().await})).await?;
    let _ = sess.rd.call_method("EnableClipboard", &(HashMap::<&str, V>::new(),)).await;
    // Wakes a blanked display; a sleeping display delivers no pictures.
    let _ = sess.call("NotifyPointerMotionAbsolute", &(sess.stream.as_str(), sess.size.0 / 2.0, sess.size.1 / 2.0)).await;
    // The virtual keyboard comes into being with its first key, and that key can get lost. Spend a harmless one.
    let _ = sess.tap(0xffe1).await;
    let video = StopOnDrop(Video::start(node, settings(&req), req["hint"].as_u64().unwrap_or(0) as u32, app.cfg.encoder.clone(), tx.clone()));
    let mut closed = sess.rd.receive_signal("Closed").await?;
    let mut owner = sess.rd.receive_signal("SelectionOwnerChanged").await?;
    let mut wanted = sess.rd.receive_signal("SelectionTransfer").await?;
    let saver = Proxy::new(&sess.bus, "org.gnome.ScreenSaver", "/org/gnome/ScreenSaver", "org.gnome.ScreenSaver").await?;
    let mut lock = saver.receive_signal("ActiveChanged").await?;

    let (mut r, mut w) = tokio::io::split(s);
    let (note, mut notes) = tokio::sync::mpsc::unbounded_channel::<Value>();

    let writer = async {
        loop {
            tokio::select! {
                biased;
                Some(v) = notes.recv() => wire::send(&mut w, &v).await?,
                o = rx.recv() => match o.context("video stopped")? {
                    Out::Video { key, seq, w: vw, h: vh, data } => {
                        let m = data.map_readable()?;
                        let mut head = [0u8; 9];
                        head[0] = key as u8;
                        head[1..5].copy_from_slice(&seq.to_be_bytes());
                        head[5..7].copy_from_slice(&(vw as u16).to_be_bytes());
                        head[7..9].copy_from_slice(&(vh as u16).to_be_bytes());
                        wire::write(&mut w, wire::VIDEO, &[&head, &m]).await?;
                    }
                    Out::Audio(b) => wire::write(&mut w, wire::AUDIO, &[&b.map_readable()?]).await?,
                    Out::Stats { kbps, target, fps, w: vw, h: vh, encoder, rtt } =>
                        wire::send(&mut w, &json!({"t": "stats", "kbps": kbps, "target": target, "fps": fps, "w": vw, "h": vh, "encoder": encoder, "rtt": rtt})).await?,
                    Out::Ended(m) => {
                        wire::send(&mut w, &json!({"t": "closed", "message": m})).await?;
                        bail!("video: {m}");
                    }
                },
            }
        }
        #[allow(unreachable_code)]
        Ok::<(), anyhow::Error>(())
    };
    let reader = async {
        let mut audio: Option<Audio> = None;
        if req["audio"] == true {
            audio = Audio::start(tx.clone()).map_err(|e| eprintln!("audio: {e:#}")).ok();
        }
        loop {
            let (k, b) = wire::read(&mut r, wire::MAX_FRAME).await?;
            let b = zeroize::Zeroizing::new(b); // may be a password being typed
            match k {
                wire::INPUT => sess.input(&b, app).await?,
                wire::ACK if b.len() == 4 => video.0.flow.acked(u32::from_be_bytes([b[0], b[1], b[2], b[3]]), std::time::Instant::now()),
                wire::JSON => {
                    let v: Value = serde_json::from_slice(&b)?;
                    match v["t"].as_str() {
                        Some("cfg") => video.0.configure(settings(&v)),
                        Some("key") => video.0.refresh(),
                        Some("clip") => sess.offer(v["text"].as_str().unwrap_or("")).await?,
                        Some("ping") => { let _ = note.send(json!({"t": "pong"})); }
                        Some("audio") if v["on"] == true && audio.is_none() => audio = Audio::start(tx.clone()).map_err(|e| eprintln!("audio: {e:#}")).ok(),
                        Some("audio") if v["on"] != true => audio = None,
                        _ => {}
                    }
                }
                _ => bail!("unexpected frame"),
            }
        }
        #[allow(unreachable_code)]
        Ok::<(), anyhow::Error>(())
    };
    let signals = async {
        loop {
            tokio::select! {
                Some(m) = owner.next() => {
                    let (o,): (HashMap<String, OwnedValue>,) = m.body().deserialize().map(|x| (x,))?;
                    let mine = o.get("session-is-owner").and_then(|v| bool::try_from(v).ok()).unwrap_or(false);
                    let types = o.get("mime-types").map(|v| format!("{v:?}")).unwrap_or_default();
                    // Password managers mark what they copy; that never leaves the laptop by itself.
                    if !mine && types.contains(TEXT) && !types.contains("passwordManagerHint") {
                        if let Ok(t) = sess.take().await {
                            let _ = note.send(json!({"t": "clip", "text": t}));
                        }
                    }
                }
                Some(m) = wanted.next() => {
                    let (_, serial): (String, u32) = m.body().deserialize()?;
                    let _ = sess.give(serial).await;
                }
                Some(m) = lock.next() => {
                    let on: bool = m.body().deserialize()?;
                    let _ = note.send(json!({"t": "locked", "on": on}));
                    app.emit(json!({"ev": "desk"}));
                }
                Some(_) = closed.next() => {
                    let _ = note.send(json!({"t": "closed", "message": "The laptop ended the desktop session"}));
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    bail!("closed by the desktop");
                }
            }
        }
        #[allow(unreachable_code)]
        Ok::<(), anyhow::Error>(())
    };
    tokio::select! { r = writer => r, r = reader => r, r = signals => r }
}
