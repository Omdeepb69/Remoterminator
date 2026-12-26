//! Staying reachable: sleep inhibitors, power and disk warnings, and a journal that explains gaps.
use crate::{app::App, config, jobs::span, system};
use anyhow::Result;
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use zbus::{zvariant::OwnedFd, Connection, Proxy};

pub struct Journal {
    path: PathBuf,
    keep_awake: Mutex<bool>,
}

fn boot_id() -> String {
    std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap_or_default().trim().into()
}

impl Journal {
    pub fn open(path: PathBuf) -> Self {
        Self { path, keep_awake: Mutex::new(false) }
    }
    fn alive(&self) -> PathBuf {
        self.path.with_file_name("alive")
    }
    fn beat(&self) {
        let _ = std::fs::write(self.alive(), format!("{} {}", config::now(), boot_id()));
    }
    pub fn add(&self, kind: &str, text: &str) {
        let l = json!({"ts": config::now(), "kind": kind, "text": text});
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&self.path) {
            let _ = writeln!(f, "{l}");
        }
    }
    pub fn recent(&self, n: usize) -> Vec<Value> {
        let s = std::fs::read_to_string(&self.path).unwrap_or_default();
        let mut v: Vec<Value> = s.lines().rev().take(n).filter_map(|l| serde_json::from_str(l).ok()).collect();
        if s.len() > 400_000 {
            v.reverse();
            let _ = std::fs::write(&self.path, v.iter().map(|l| format!("{l}\n")).collect::<String>());
            v.reverse();
        }
        v
    }
    /// Works out what happened while the agent was not running.
    fn explain_start(&self) {
        let last = std::fs::read_to_string(self.alive()).unwrap_or_default();
        let mut f = last.split(' ');
        let (Some(at), Some(boot)) = (f.next().and_then(|x| x.parse::<u64>().ok()), f.next()) else {
            return self.add("start", "Agent started for the first time");
        };
        let gap = span(config::now().saturating_sub(at));
        let clean = self.recent(1).first().is_some_and(|e| matches!(e["kind"].as_str(), Some("shutdown" | "stop")));
        match (boot == boot_id(), clean) {
            (true, true) => self.add("start", "Agent restarted"),
            (true, false) => self.add("crash", &format!("Agent recovered after stopping unexpectedly ({gap} gap)")),
            (false, true) => self.add("boot", &format!("Laptop started after being off for {gap}")),
            (false, false) => self.add("powerloss", &format!("Laptop started after losing power or freezing ({gap} gap)")),
        }
    }
    pub fn keep_awake(&self) -> bool {
        *self.keep_awake.lock().unwrap()
    }
}

async fn inhibit(p: &Proxy<'_>, what: &str, mode: &str) -> Result<OwnedFd> {
    Ok(p.call("Inhibit", &(what, "Remoterminator", "Keeps this computer reachable from your phone", mode)).await?)
}

async fn logind(app: &Arc<App>) -> Result<()> {
    let bus = Connection::system().await?;
    let p = Proxy::new(&bus, "org.freedesktop.login1", "/org/freedesktop/login1", "org.freedesktop.login1.Manager").await?;
    let mut sleep = p.receive_signal("PrepareForSleep").await?;
    let mut down = p.receive_signal("PrepareForShutdown").await?;
    // Delay locks buy the moment needed to tell the phone why we are about to vanish.
    let mut delay = inhibit(&p, "sleep:shutdown", "delay").await.ok();
    let mut awake: Option<OwnedFd> = None;
    let mut slept = 0;
    let mut every = tokio::time::interval(Duration::from_secs(5));
    loop {
        tokio::select! {
            _ = every.tick() => {
                let want = app.cfg.keep_awake_on_ac && system::battery().on_ac;
                if want && awake.is_none() {
                    // Lid handling may need more rights than a background service has.
                    awake = match inhibit(&p, "sleep:idle:handle-lid-switch", "block").await {
                        Ok(f) => Some(f),
                        Err(_) => inhibit(&p, "sleep:idle", "block").await.ok(),
                    };
                } else if !want {
                    awake = None;
                }
                *app.journal.keep_awake.lock().unwrap() = awake.is_some();
            }
            Some(m) = sleep.next() => if m.body().deserialize::<bool>()? {
                slept = config::now();
                app.journal.add("sleep", "Laptop went to sleep");
                app.emit(json!({"ev": "bye", "reason": "sleep"}));
                tokio::time::sleep(Duration::from_millis(600)).await;
                delay = None;
            } else {
                app.journal.add("wake", &format!("Laptop woke after {}", span(config::now().saturating_sub(slept))));
                delay = inhibit(&p, "sleep:shutdown", "delay").await.ok();
            },
            Some(m) = down.next() => if m.body().deserialize::<bool>()? {
                app.journal.add("shutdown", "Laptop is shutting down or restarting");
                app.emit(json!({"ev": "bye", "reason": "shutdown"}));
                tokio::time::sleep(Duration::from_millis(600)).await;
                drop(delay.take());
            },
        }
    }
}

pub async fn watch(app: Arc<App>) {
    app.journal.explain_start();
    app.journal.beat();
    let a = app.clone();
    tokio::spawn(async move {
        loop {
            if let Err(e) = logind(&a).await {
                eprintln!("logind: {e:#}");
            }
            tokio::time::sleep(Duration::from_secs(15)).await;
        }
    });
    let mut ac = system::battery().on_ac;
    let (mut low, mut tight) = (100, std::collections::HashSet::new());
    let (mut offline, mut desk) = (None::<u64>, false);
    let first = app.paths.state.join("locked-boot");
    let mut n = 0u64;
    loop {
        let b = system::battery();
        if b.on_ac != ac {
            ac = b.on_ac;
            let pc = b.percent.map(|p| format!("Battery at {p}%")).unwrap_or_default();
            if ac {
                app.journal.add("ac", "Mains power is back");
                app.notice("good", "Laptop is charging again", &pc, "system");
                low = 100;
            } else {
                app.journal.add("battery", "Running on battery");
                app.notice("bad", "Laptop lost mains power", &format!("{pc}. It will go offline when that runs out."), "system");
            }
        }
        if let (false, Some(p)) = (ac, b.percent) {
            for mark in [20, 8] {
                if p <= mark && low > mark {
                    low = mark;
                    app.notice("bad", &format!("Laptop battery at {p}%"), "It is not charging", "system");
                }
            }
        }
        if n % 12 == 0 {
            app.journal.beat();
            for d in system::disks() {
                let (at, free, total) = (d["at"].as_str().unwrap_or("").to_string(), d["free"].as_u64().unwrap_or(0), d["total"].as_u64().unwrap_or(1));
                let bad = total > 4 << 30 && free < (2u64 << 30).min(total / 20);
                if bad && tight.insert(at.clone()) {
                    app.notice("bad", &format!("Disk almost full: {at}"), &format!("{:.1} GB left", free as f64 / 1e9), "system");
                } else if !bad && free > total / 15 {
                    tight.remove(&at);
                }
            }
        }
        let route = std::fs::read_to_string("/proc/net/route").unwrap_or_default().lines().any(|l| l.split_whitespace().nth(1) == Some("00000000"));
        match (route, offline) {
            (false, None) => offline = Some(config::now()),
            (true, Some(t)) => {
                let gap = config::now() - t;
                if gap >= 20 {
                    app.journal.add("network", &format!("Network was down for {}", span(gap)));
                }
                offline = None;
            }
            _ => {}
        }
        let present = app.desk.present().await;
        if present != desk {
            desk = present;
            app.emit(json!({"ev": "desk"}));
            // Paired with GDM auto-login: the desktop exists after a power cut, but behind its lock.
            if present && app.cfg.lock_on_first_login && std::fs::read_to_string(&first).unwrap_or_default() != boot_id() {
                for _ in 0..20 {
                    if app.desk.lock().await.is_ok() && app.desk.locked().await == Some(true) {
                        let _ = std::fs::write(&first, boot_id());
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
            }
        }
        n += 1;
        tokio::time::sleep(Duration::from_secs(if app.cfg.lock_on_first_login && !desk { 1 } else { 5 })).await;
    }
}
