mod app;
mod config;
mod control;
mod desktop;
mod files;
mod flow;
mod jobs;
mod net;
mod power;
mod system;
mod term;
mod video;
mod wire;

use anyhow::{bail, Context, Result};
use config::{Config, Paths, Perms};
use serde_json::{json, Value};
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

const HELP: &str = "\
Remoterminator: this computer, from your phone.

  remoterminator pair                 Show a code for a new phone to scan
  remoterminator status               What is running and who is connected
  remoterminator devices              Paired phones
  remoterminator revoke <id>          Stop trusting a phone, immediately
  remoterminator allow <id> <what>    Set permissions: all, or a list such as files,system
  remoterminator job <command...>     Run a command and tell the phone when it ends
  remoterminator notify <text...>     Send a message to the phone
  remoterminator run                  The service itself (started by systemd)
";

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(3).enable_all().build()?;
    rt.block_on(async {
        match args.first().map(String::as_str) {
            Some("run") => run().await,
            Some("pair") => pair().await,
            Some("status") => status().await,
            Some("devices") => devices().await,
            Some("revoke") => ask(json!({"op": "revoke", "device": args.get(1).context("which device? see: remoterminator devices")?})).await.map(|_| println!("Revoked. Its connections are closed.")),
            Some("allow") => allow(&args[1..]).await,
            Some("job") if args.len() > 1 => {
                let cwd = std::env::current_dir()?;
                // One argument is a shell line; several are kept as separate words.
                let cmd = if args.len() == 2 { args[1].clone() } else { args[1..].iter().map(|a| quote(a)).collect::<Vec<_>>().join(" ") };
                let r = ask(json!({"op": "job", "command": cmd, "cwd": cwd})).await?;
                println!("Started. Follow it with: tail -f {}", Paths::get().state.join("jobs").join(format!("{}.log", r["id"].as_str().unwrap_or(""))).display());
                Ok(())
            }
            Some("notify") if args.len() > 1 => ask(json!({"op": "notify", "text": args[1..].join(" ")})).await.map(|_| ()),
            Some("--version" | "version") => { println!("remoterminator {}", env!("CARGO_PKG_VERSION")); Ok(()) }
            None | Some("help" | "--help" | "-h") => { print!("{HELP}"); Ok(()) }
            Some(x) => bail!("unknown command: {x}\n\n{HELP}"),
        }
    })
}

fn quote(a: &str) -> String {
    if !a.is_empty() && a.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_./=:,@%+".contains(&b)) { a.into() } else { format!("'{}'", a.replace('\'', "'\\''")) }
}

fn sd_notify(m: &str) {
    if let Some(p) = std::env::var_os("NOTIFY_SOCKET") {
        if let Ok(s) = std::os::unix::net::UnixDatagram::unbound() {
            let _ = s.send_to(m.as_bytes(), p);
        }
    }
}

async fn run() -> Result<()> {
    let paths = Paths::get();
    paths.ensure()?;
    let cfg_path = paths.config.join("config.json");
    let cfg: Config = config::load(&cfg_path)?;
    if !cfg_path.exists() {
        config::save(&cfg_path, &cfg)?;
    }
    if UnixStream::connect(&paths.socket).await.is_ok() {
        bail!("the agent is already running");
    }
    let _ = std::fs::remove_file(&paths.socket);
    let sock = UnixListener::bind(&paths.socket).with_context(|| format!("binding {}", paths.socket.display()))?;
    std::fs::set_permissions(&paths.socket, std::fs::Permissions::from_mode(0o600))?;
    let id = config::identity(&paths.config)?;
    let app = app::App::new(cfg, paths, id.fingerprint)?;
    tokio::spawn(power::watch(app.clone()));
    tokio::spawn(jobs::follow(app.clone()));
    tokio::spawn(local(app.clone(), sock));
    tokio::spawn(async {
        loop {
            sd_notify("READY=1\nWATCHDOG=1");
            tokio::time::sleep(Duration::from_secs(20)).await;
        }
    });
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let r = tokio::select! {
        r = net::serve(app.clone(), id.tls) => r,
        _ = term.recv() => Ok(()),
        _ = tokio::signal::ctrl_c() => Ok(()),
    };
    if app.journal.recent(1).first().is_none_or(|e| e["kind"] != "shutdown") {
        app.journal.add("stop", "Agent stopped");
        app.emit(json!({"ev": "bye", "reason": "stop"}));
    }
    tokio::time::sleep(Duration::from_millis(250)).await;
    let _ = std::fs::remove_file(&app.paths.socket);
    r
}

/// Commands from this same user on this same machine; the socket is private to them.
async fn local(app: Arc<app::App>, l: UnixListener) {
    while let Ok((s, _)) = l.accept().await {
        let app = app.clone();
        tokio::spawn(async move {
            let (r, mut w) = s.into_split();
            let mut line = String::new();
            BufReader::new(r).read_line(&mut line).await.ok()?;
            let v: Value = serde_json::from_str(&line).ok()?;
            let t = |k: &str| v[k].as_str().unwrap_or("");
            let reply = match t("op") {
                "pair" => {
                    let (secret, mut done) = app.open_pairing();
                    let hosts: Vec<String> = net::wanted(&app.cfg).unwrap_or_default().iter().map(|a| a.to_string()).collect();
                    let first = json!({"ok": true, "secret": secret, "hosts": hosts, "port": app.cfg.port, "fingerprint": app.fingerprint, "name": app.cfg.name});
                    w.write_all(format!("{first}\n").as_bytes()).await.ok()?;
                    match tokio::time::timeout(Duration::from_secs(300), done.recv()).await {
                        Ok(Some(name)) => json!({"ok": true, "paired": name}),
                        _ => json!({"ok": false, "e": "No phone paired within five minutes"}),
                    }
                }
                "status" => {
                    let s: Vec<_> = app.sessions.lock().unwrap().values().cloned().collect();
                    let names: std::collections::HashMap<String, String> = app.devices.lock().unwrap().iter().map(|d| (d.id.clone(), d.name.clone())).collect();
                    json!({"ok": true, "sessions": s, "names": names, "state": control::state(&app).await, "journal": app.journal.recent(8), "port": app.cfg.port, "addrs": net::wanted(&app.cfg).unwrap_or_default()})
                }
                "devices" => json!({"ok": true, "devices": *app.devices.lock().unwrap()}),
                "notify" => { app.notice("info", "From the laptop", t("text"), ""); json!({"ok": true}) }
                op @ ("revoke" | "allow" | "job") => {
                    let r = match op {
                        "revoke" => app.revoke(t("device"), 0).map(|_| Value::Null),
                        "job" => app.jobs.start(&app, "", t("command"), t("cwd")).await,
                        _ => serde_json::from_value::<Perms>(v["perms"].clone()).map_err(Into::into).and_then(|p| {
                            app.device(t("device")).context("no such device")?;
                            app.set_perms(t("device"), p, 0).map(|_| Value::Null)
                        }),
                    };
                    match r {
                        Ok(mut r) => { if !r.is_object() { r = json!({}) } r["ok"] = json!(true); r }
                        Err(e) => json!({"ok": false, "e": format!("{e:#}")}),
                    }
                }
                _ => json!({"ok": false, "e": "unknown request"}),
            };
            w.write_all(format!("{reply}\n").as_bytes()).await.ok()
        });
    }
}

async fn open(v: Value) -> Result<BufReader<UnixStream>> {
    let mut s = UnixStream::connect(Paths::get().socket).await.context("The agent is not running. Start it with: systemctl --user start remoterminator")?;
    s.write_all(format!("{v}\n").as_bytes()).await?;
    Ok(BufReader::new(s))
}
async fn next(r: &mut BufReader<UnixStream>) -> Result<Value> {
    let mut l = String::new();
    r.read_line(&mut l).await?;
    let v: Value = serde_json::from_str(&l).context("the agent closed the connection")?;
    if v["ok"] != true {
        bail!("{}", v["e"].as_str().unwrap_or("failed"));
    }
    Ok(v)
}
async fn ask(v: Value) -> Result<Value> {
    next(&mut open(v).await?).await
}

fn escape(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~:,".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

async fn pair() -> Result<()> {
    let mut s = open(json!({"op": "pair"})).await?;
    let v = next(&mut s).await?;
    let hosts: Vec<&str> = v["hosts"].as_array().into_iter().flatten().filter_map(|h| h.as_str()).collect();
    if hosts.is_empty() {
        bail!("This computer has no Tailscale address yet. Run: sudo tailscale up");
    }
    let g = |k: &str| v[k].as_str().unwrap_or("");
    let link = format!("remoterminator://pair?h={}&p={}&f={}&s={}&n={}", escape(&hosts.join(",")), v["port"], g("fingerprint"), g("secret"), escape(g("name")));
    let code = qrcode::QrCode::with_error_correction_level(&link, qrcode::EcLevel::L)?;
    // Fixed colours: scanners cannot read an inverted code, which a dark theme would otherwise produce.
    println!();
    for l in code.render::<qrcode::render::unicode::Dense1x2>().build().lines() {
        println!("\x1b[38;5;16;48;5;231m{l}\x1b[0m");
    }
    println!();
    println!("Open Remoterminator on your phone and scan this. It works once, for five minutes.\n\nCannot scan? Paste this into the app instead, and share it with nobody:\n{link}\n");
    println!("Paired with {}.", next(&mut s).await?["paired"].as_str().unwrap_or("a phone"));
    Ok(())
}

async fn status() -> Result<()> {
    let v = ask(json!({"op": "status"})).await?;
    let d = &v["state"]["desk"];
    let yes = |b: &Value| if b == true { "yes" } else { "no" };
    let addrs: Vec<&str> = v["addrs"].as_array().into_iter().flatten().filter_map(|a| a.as_str()).collect();
    println!("Agent running on port {} ({})", v["port"], if addrs.is_empty() { "waiting for Tailscale".to_string() } else { addrs.join(", ") });
    println!("Desktop session: {}   locked: {}   Shell extension: {}   kept awake: {}", yes(&d["session"]), yes(&d["locked"]), yes(&d["extension"]), yes(&v["state"]["awake"]));
    let s = v["sessions"].as_array().cloned().unwrap_or_default();
    println!("\nConnected now: {}", if s.is_empty() { "nobody" } else { "" });
    for x in s {
        println!("  {:<10} {} from {}", x["channel"].as_str().unwrap_or(""), v["names"][x["device"].as_str().unwrap_or("")].as_str().unwrap_or("?"), x["addr"].as_str().unwrap_or(""));
    }
    println!("\nRecently:");
    for x in v["journal"].as_array().into_iter().flatten() {
        println!("  {:>12} ago  {}", jobs::span(config::now().saturating_sub(x["ts"].as_u64().unwrap_or(0))), x["text"].as_str().unwrap_or(""));
    }
    Ok(())
}

async fn devices() -> Result<()> {
    let v = ask(json!({"op": "devices"})).await?;
    let l = v["devices"].as_array().cloned().unwrap_or_default();
    if l.is_empty() {
        println!("No phones are paired. Add one with: remoterminator pair");
    }
    for d in l {
        let p: Vec<&str> = ["desktop", "terminal", "files", "system"].into_iter().filter(|k| d["perms"][k] == true).collect();
        println!("{}  {}  last seen {} ago  can use: {}", d["id"].as_str().unwrap_or(""), d["name"].as_str().unwrap_or(""), jobs::span(config::now().saturating_sub(d["last_seen"].as_u64().unwrap_or(0))), p.join(", "));
    }
    Ok(())
}

async fn allow(a: &[String]) -> Result<()> {
    let [id, what] = a else { bail!("usage: remoterminator allow <id> all | desktop,terminal,files,system") };
    let l: Vec<&str> = what.split(',').collect();
    if let Some(x) = l.iter().find(|x| !["all", "desktop", "terminal", "files", "system"].contains(x)) {
        bail!("unknown permission: {x}");
    }
    let has = |k: &str| l.contains(&k) || l.contains(&"all");
    let p = Perms { desktop: has("desktop"), terminal: has("terminal"), files: has("files"), system: has("system") };
    ask(json!({"op": "allow", "device": id, "perms": p})).await?;
    println!("Saved.");
    Ok(())
}
