//! The always-on channel: requests, live statistics and events.
use crate::{app::*, config::{self, Device, Perms}, desktop, files, net::Tls, system, term::Terminals, wire};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

pub async fn run(app: Arc<App>, s: Tls, dev: Device, sid: u64, ip: IpAddr) -> Result<()> {
    let (mut r, mut w) = tokio::io::split(s);
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Value>(64);
    let mut events = app.events.subscribe();
    wire::send(&mut w, &json!({"t": "ok", "host": app.cfg.name, "version": env!("CARGO_PKG_VERSION"), "session": sid, "device": dev.id, "perms": dev.perms, "state": state(&app).await})).await?;
    let (rate, mut rate_rx) = tokio::sync::watch::channel(0u64);
    let rate = Arc::new(rate);

    let stats_tx = tx.clone();
    let may_stats = dev.perms.system;
    let stats = async move {
        loop {
            let every = *rate_rx.borrow_and_update();
            if every == 0 || !may_stats {
                rate_rx.changed().await?;
                continue;
            }
            let sampler = system::Sampler::new();
            tokio::time::sleep(Duration::from_millis(250)).await;
            loop {
                stats_tx.send(json!({"ev": "stats", "s": sampler.sample()})).await?;
                tokio::select! {
                    r = rate_rx.changed() => { r?; break }
                    _ = tokio::time::sleep(Duration::from_millis(every.max(500))) => {}
                }
            }
        }
        #[allow(unreachable_code)]
        Ok::<(), anyhow::Error>(())
    };
    let writer = async move {
        loop {
            tokio::select! {
                Some(v) = rx.recv() => wire::send(&mut w, &v).await?,
                e = events.recv() => match e {
                    Ok(v) => wire::send(&mut w, &v).await?,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(e) => return Err::<(), anyhow::Error>(e.into()),
                },
            }
        }
    };
    let slots = Arc::new(tokio::sync::Semaphore::new(12));
    let reader = async {
        loop {
            let (k, b) = tokio::time::timeout(Duration::from_secs(900), wire::read(&mut r, wire::MAX_FRAME)).await.context("idle")??;
            if k != wire::JSON {
                bail!("unexpected frame");
            }
            let v: Value = serde_json::from_slice(&b)?;
            let id = v["id"].clone();
            if v["op"] == "ping" {
                tx.send(json!({"id": id, "ok": true})).await?;
                continue;
            }
            if v["op"] == "stats" {
                rate.send_replace(v["every"].as_u64().unwrap_or(0));
                continue;
            }
            let permit = slots.clone().acquire_owned().await?;
            let (app, dev, tx) = (app.clone(), dev.clone(), tx.clone());
            tokio::spawn(async move {
                let reply = match handle(&app, &dev, &v, ip, sid).await {
                    Ok(r) => json!({"id": id, "ok": true, "r": r}),
                    Err(e) => json!({"id": id, "ok": false, "e": format!("{e:#}")}),
                };
                drop(permit);
                let _ = tx.send(reply).await;
            });
        }
        #[allow(unreachable_code)]
        Ok::<(), anyhow::Error>(())
    };
    tokio::select! { r = reader => r, r = writer => r, r = stats => r }
}

pub async fn state(app: &App) -> Value {
    let b = system::battery();
    json!({"desk": desktop::state(app).await, "battery": {"percent": b.percent, "status": b.status, "ac": b.on_ac}, "awake": app.journal.keep_awake(), "now": config::now()})
}

async fn blocking<F: FnOnce() -> Result<Value> + Send + 'static>(f: F) -> Result<Value> {
    tokio::task::spawn_blocking(f).await?
}

async fn handle(app: &Arc<App>, dev: &Device, v: &Value, ip: IpAddr, sid: u64) -> Result<Value> {
    let op = v["op"].as_str().unwrap_or("");
    let t = |k: &str| v[k].as_str().unwrap_or("").to_string();
    let n = |k: &str| v[k].as_u64().with_context(|| format!("missing {k}"));
    let Perms { desktop, terminal, files: may_files, system: may_system } = dev.perms;
    let need = match op.split('.').next().unwrap_or("") {
        "fs" => may_files,
        "sys" => may_system,
        "desk" => desktop,
        // Jobs run arbitrary commands, exactly as a terminal does.
        "term" | "job" => terminal,
        "state" | "notices" | "journal" | "path" | "device" => true,
        _ => bail!("Unknown request"),
    };
    if !need {
        bail!("This phone does not have permission for that");
    }
    match op {
        "state" => Ok(state(app).await),
        "path" => Ok(system::path_to(ip).await),
        "journal" => Ok(json!(app.journal.recent(80))),
        "notices" => {
            let since = v["since"].as_u64().unwrap_or(0);
            Ok(json!(app.notices.lock().unwrap().iter().filter(|n| n.id > since).collect::<Vec<_>>()))
        }

        "desk.lock" => app.desk.lock().await,
        "desk.windows" => app.desk.windows().await,
        "desk.apps" => app.desk.apps().await,
        "desk.window" => app.desk.window(n("window")?, &t("action")).await,
        "desk.launch" => app.desk.launch(&t("app")).await,

        "fs.list" => { let p = t("path"); blocking(move || files::list(&p)).await }
        "fs.places" => Ok(files::places()),
        "fs.search" => { let (p, q) = (t("path"), t("query")); blocking(move || files::search(&p, &q)).await }
        "fs.preview" => { let p = t("path"); blocking(move || files::preview(&p)).await }
        "fs.mkdir" => files::mkdir(&t("path"), &t("name")),
        "fs.rename" => files::rename(&t("path"), &t("name")),
        "fs.trash" => files::trash(&t("path")).await,

        "term.list" => Ok(json!(app.terms.list())),
        "term.open" => Ok(json!({"term": Terminals::open(app, &t("cwd"), &t("command"), &t("label"), 80, 24)?.id})),
        "term.close" => { app.terms.close(n("term")?)?; app.emit(json!({"ev": "terminals"})); Ok(Value::Null) }

        "job.list" => Ok(app.jobs.list()),
        "job.start" => app.jobs.start(app, &t("name"), &t("command"), &t("cwd")).await,
        "job.stop" => app.jobs.stop(&t("job")).await,
        "job.log" => app.jobs.log(&t("job")),
        "job.watch" => app.jobs.watch(app, n("pid")? as i32),

        "sys.processes" => system::processes().await,
        "sys.signal" => system::signal(n("pid")? as i32, n("start")?, v["force"] == true),
        "sys.services" => system::services().await,
        "sys.service" => system::service_action(&t("scope"), &t("unit"), &t("action")).await,
        "sys.containers" => system::containers().await,
        "sys.container" => system::container_action(&t("container"), &t("action")).await,
        "sys.ports" => system::ports().await,

        "device.list" => {
            let d: Vec<Value> = app.devices.lock().unwrap().iter().map(|d| json!({"id": d.id, "name": d.name, "paired": d.paired_at, "seen": d.last_seen, "perms": d.perms, "me": d.id == dev.id})).collect();
            let s: Vec<Session> = app.sessions.lock().unwrap().values().cloned().collect();
            Ok(json!({"devices": d, "sessions": s, "fingerprint": app.fingerprint}))
        }
        "device.revoke" => {
            // Cutting only one's own connection late keeps other revocations immediate.
            app.revoke(&t("device"), if t("device") == dev.id { sid } else { 0 })?;
            Ok(Value::Null)
        }
        "device.perms" => {
            let p: Perms = serde_json::from_value(v["perms"].clone())?;
            let old = app.device(&t("device")).context("no such device")?.perms;
            // A phone may give up rights, but only the laptop itself can grant them.
            if [(p.desktop, old.desktop), (p.terminal, old.terminal), (p.files, old.files), (p.system, old.system)].iter().any(|(new, old)| *new && !old) {
                bail!("Permissions can only be added on the laptop: remoterminator allow");
            }
            app.set_perms(&t("device"), p, if t("device") == dev.id { sid } else { 0 })?;
            Ok(Value::Null)
        }
        "device.end" => { let id = n("session")?; Ok(json!(app.kill_sessions(|s| s.id == id))) }
        _ => bail!("Unknown request"),
    }
}
