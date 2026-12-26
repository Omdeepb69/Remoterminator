//! State shared by every connection.
use crate::config::{self, Config, Device, Paths, Perms};
use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, watch};

#[derive(Clone, Serialize)]
pub struct Session {
    pub id: u64,
    pub device: String,
    pub channel: String,
    pub since: u64,
    pub addr: String,
    #[serde(skip)]
    pub kill: Arc<watch::Sender<bool>>,
}

pub struct Pairing {
    pub secret: String,
    pub expires: Instant,
    pub done: tokio::sync::mpsc::Sender<String>,
}

/// Something worth telling the phone about, kept so that a phone that was away still learns of it.
#[derive(Clone, Serialize, Deserialize)]
pub struct Notice {
    pub id: u64,
    pub ts: u64,
    pub level: String,
    pub title: String,
    pub body: String,
    #[serde(default)]
    pub link: String,
}

pub struct App {
    pub cfg: Config,
    pub paths: Paths,
    pub fingerprint: String,
    pub devices: Mutex<Vec<Device>>,
    pub sessions: Mutex<HashMap<u64, Session>>,
    pub pairing: Mutex<Option<Pairing>>,
    pub events: broadcast::Sender<Arc<Value>>,
    pub notices: Mutex<Vec<Notice>>,
    pub journal: crate::power::Journal,
    pub terms: crate::term::Terminals,
    pub jobs: crate::jobs::Jobs,
    pub desk: crate::desktop::Desk,
    next: AtomicU64,
}

impl App {
    pub fn new(cfg: Config, paths: Paths, fingerprint: String) -> Result<Arc<Self>> {
        let devices = config::load(&paths.config.join("devices.json"))?;
        let notices: Vec<Notice> = config::load(&paths.state.join("notices.json")).unwrap_or_default();
        let journal = crate::power::Journal::open(paths.state.join("journal.jsonl"));
        let jobs = crate::jobs::Jobs::open(paths.state.join("jobs"))?;
        Ok(Arc::new(Self {
            cfg,
            fingerprint,
            devices: Mutex::new(devices),
            sessions: Default::default(),
            pairing: Default::default(),
            events: broadcast::channel(256).0,
            notices: Mutex::new(notices),
            journal,
            terms: Default::default(),
            jobs,
            desk: Default::default(),
            next: AtomicU64::new(1),
            paths,
        }))
    }
    pub fn next_id(&self) -> u64 {
        self.next.fetch_add(1, Ordering::Relaxed)
    }
    pub fn emit(&self, v: Value) {
        let _ = self.events.send(Arc::new(v));
    }

    pub fn notice(&self, level: &str, title: &str, body: &str, link: &str) {
        let n = {
            let mut all = self.notices.lock().unwrap();
            let id = all.last().map(|n| n.id + 1).unwrap_or(1);
            let n = Notice { id, ts: config::now(), level: level.into(), title: title.into(), body: body.into(), link: link.into() };
            all.push(n.clone());
            let extra = all.len().saturating_sub(200);
            all.drain(..extra);
            if let Err(e) = config::save(&self.paths.state.join("notices.json"), &*all) {
                eprintln!("could not save notices: {e:#}");
            }
            n
        };
        self.emit(json!({"ev": "notice", "notice": n}));
    }

    pub fn device(&self, id: &str) -> Option<Device> {
        self.devices.lock().unwrap().iter().find(|d| d.id == id).cloned()
    }
    fn edit_devices<R>(&self, f: impl FnOnce(&mut Vec<Device>) -> R) -> Result<R> {
        let mut d = self.devices.lock().unwrap();
        let mut copy = d.clone();
        let r = f(&mut copy);
        // Disk first: a revocation that is not durable must not be reported as done.
        config::save(&self.paths.config.join("devices.json"), &copy)?;
        *d = copy;
        Ok(r)
    }
    pub fn add_device(&self, dev: Device) -> Result<()> {
        self.edit_devices(|d| {
            d.retain(|x| x.public_key != dev.public_key);
            d.push(dev);
        })
    }
    pub fn touch(&self, id: &str) {
        let now = config::now();
        let stale = self.device(id).is_some_and(|d| now.saturating_sub(d.last_seen) > 60);
        if stale {
            let _ = self.edit_devices(|d| d.iter_mut().filter(|x| x.id == id).for_each(|x| x.last_seen = now));
        }
    }
    /// Remove trust and cut every live connection of that device. `asker` is the session that requested
    /// it; it is cut a moment later, so the answer still gets through.
    pub fn revoke(self: &Arc<Self>, id: &str, asker: u64) -> Result<()> {
        let n = self.edit_devices(|d| {
            let before = d.len();
            d.retain(|x| x.id != id);
            before - d.len()
        })?;
        if n == 0 {
            bail!("no such device");
        }
        self.cut(id, asker);
        Ok(())
    }
    fn cut(self: &Arc<Self>, id: &str, asker: u64) {
        self.kill_sessions(|s| s.device == id && s.id != asker);
        let app = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            app.kill_sessions(|s| s.id == asker && asker != 0);
        });
    }
    pub fn set_perms(self: &Arc<Self>, id: &str, p: Perms, asker: u64) -> Result<()> {
        self.edit_devices(|d| d.iter_mut().filter(|x| x.id == id).for_each(|x| x.perms = p))?;
        self.cut(id, asker); // they reconnect with the new permissions
        Ok(())
    }
    pub fn kill_sessions(&self, f: impl Fn(&Session) -> bool) -> usize {
        let s = self.sessions.lock().unwrap();
        s.values().filter(|s| f(s)).map(|s| s.kill.send_replace(true)).count()
    }

    pub fn open_pairing(&self) -> (String, tokio::sync::mpsc::Receiver<String>) {
        let secret = config::random_token(24);
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        *self.pairing.lock().unwrap() =
            Some(Pairing { secret: secret.clone(), expires: Instant::now() + Duration::from_secs(300), done: tx });
        (secret, rx)
    }
    /// Single use: a matching secret closes the window.
    pub fn take_pairing(&self, secret: &str) -> Option<Pairing> {
        let mut p = self.pairing.lock().unwrap();
        let cur = p.as_ref()?;
        if cur.expires < Instant::now() {
            *p = None;
            return None;
        }
        let a = ring::digest::digest(&ring::digest::SHA256, secret.as_bytes());
        let b = ring::digest::digest(&ring::digest::SHA256, cur.secret.as_bytes());
        if a.as_ref() == b.as_ref() { p.take() } else { None }
    }
}
