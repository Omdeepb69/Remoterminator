//! Long-running commands. Each runs in its own systemd unit, so it outlives the phone's connection and
//! the agent itself; the agent reports when it ends.
use crate::{app::App, config, system};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::{Read, Seek};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Clone, Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    pub name: String,
    pub command: String,
    pub cwd: String,
    pub started: u64,
    #[serde(default)]
    pub ended: Option<u64>,
    /// None while running or when it was stopped or lost.
    #[serde(default)]
    pub code: Option<i32>,
    /// running, done, failed, stopped, lost
    pub state: String,
}

struct Watch {
    pid: i32,
    start: u64,
    name: String,
    since: u64,
}

pub struct Jobs {
    dir: PathBuf,
    list: Mutex<Vec<Job>>,
    watches: Mutex<Vec<Watch>>,
}

fn unit(id: &str) -> String {
    format!("rt-job-{id}.service")
}

impl Jobs {
    pub fn open(dir: PathBuf) -> Result<Self> {
        std::fs::create_dir_all(&dir)?;
        let list = config::load(&dir.join("jobs.json")).unwrap_or_default();
        Ok(Self { dir, list: Mutex::new(list), watches: Default::default() })
    }
    fn save(&self, l: &[Job]) {
        if let Err(e) = config::save(&self.dir.join("jobs.json"), &l) {
            eprintln!("could not save jobs: {e:#}");
        }
    }
    pub fn list(&self) -> Value {
        let mut l = self.list.lock().unwrap().clone();
        l.reverse();
        let w: Vec<Value> = self.watches.lock().unwrap().iter().map(|w| json!({"pid": w.pid, "name": w.name, "since": w.since})).collect();
        json!({"jobs": l, "watches": w})
    }
    fn get(&self, id: &str) -> Result<Job> {
        self.list.lock().unwrap().iter().find(|j| j.id == id).cloned().context("No such job")
    }

    pub async fn start(&self, app: &App, name: &str, command: &str, cwd: &str) -> Result<Value> {
        if command.trim().is_empty() {
            bail!("Nothing to run");
        }
        let cwd = crate::files::resolve(cwd)?;
        if !cwd.is_dir() {
            bail!("{} is not a folder", cwd.display());
        }
        let id: String = ring::digest::digest(&ring::digest::SHA256, config::random_token(16).as_bytes()).as_ref()[..5].iter().map(|b| format!("{b:02x}")).collect();
        let (log, exit) = (self.dir.join(format!("{id}.log")), self.dir.join(format!("{id}.exit")));
        // `script` provides a terminal, so programs flush their progress instead of buffering it.
        let wrap = r#"script -qefc "$1" /dev/null </dev/null; echo $? > "$2""#;
        let inner = "exec bash -ic \"$RT_JOB_COMMAND\"";
        let o = tokio::process::Command::new("systemd-run")
            .args(["--user", "--collect", "--quiet", &format!("--unit={}", unit(&id))])
            .arg(format!("--property=WorkingDirectory={}", cwd.display()))
            .arg(format!("--property=StandardOutput=append:{}", log.display()))
            .arg(format!("--property=StandardError=append:{}", log.display()))
            .arg(format!("--setenv=RT_JOB_COMMAND={command}"))
            .args(["--setenv=TERM=xterm-256color", "--", "/bin/bash", "-c", wrap, "job", inner])
            .arg(&exit)
            .output()
            .await?;
        if !o.status.success() {
            bail!("Could not start: {}", String::from_utf8_lossy(&o.stderr).trim());
        }
        let name = if name.trim().is_empty() { command.chars().take(48).collect() } else { name.trim().to_string() };
        let job = Job { id, name, command: command.into(), cwd: cwd.to_string_lossy().into(), started: config::now(), ended: None, code: None, state: "running".into() };
        {
            let mut l = self.list.lock().unwrap();
            l.push(job.clone());
            while l.len() > 100 {
                let Some(i) = l.iter().position(|j| j.state != "running") else { break };
                let old = l.remove(i);
                for e in ["log", "exit"] {
                    let _ = std::fs::remove_file(self.dir.join(format!("{}.{e}", old.id)));
                }
            }
            self.save(&l);
        }
        app.emit(json!({"ev": "jobs"}));
        Ok(json!(job))
    }

    pub async fn stop(&self, id: &str) -> Result<Value> {
        let j = self.get(id)?;
        let s = tokio::process::Command::new("systemctl").args(["--user", "stop", &unit(&j.id)]).status().await?;
        if !s.success() {
            bail!("Could not stop it");
        }
        Ok(Value::Null)
    }

    /// The end of the log, readable: escapes removed, progress bars collapsed to their last state.
    pub fn log(&self, id: &str) -> Result<Value> {
        let j = self.get(id)?;
        let mut b = vec![];
        if let Ok(mut f) = std::fs::File::open(self.dir.join(format!("{}.log", j.id))) {
            let n = f.metadata()?.len();
            f.seek(std::io::SeekFrom::Start(n.saturating_sub(96 << 10)))?;
            f.take(96 << 10).read_to_end(&mut b)?;
        }
        Ok(json!({"job": j, "text": plain(&String::from_utf8_lossy(&b))}))
    }

    pub fn watch(&self, app: &App, pid: i32) -> Result<Value> {
        let start = system::start_time(pid).context("That process has already ended")?;
        let name = std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default().trim().to_string();
        let mut w = self.watches.lock().unwrap();
        if !w.iter().any(|x| x.pid == pid && x.start == start) {
            w.push(Watch { pid, start, name, since: config::now() });
        }
        drop(w);
        app.emit(json!({"ev": "jobs"}));
        Ok(Value::Null)
    }

    async fn check(&self, app: &App) {
        let gone: Vec<Watch> = {
            let mut w = self.watches.lock().unwrap();
            let (gone, keep) = std::mem::take(&mut *w).into_iter().partition(|x| system::start_time(x.pid) != Some(x.start));
            *w = keep;
            gone
        };
        for g in &gone {
            app.notice("info", &format!("{} has ended", g.name), &format!("Process {} ran for {} since you asked to watch it", g.pid, span(config::now() - g.since)), "jobs");
        }
        let running: Vec<Job> = self.list.lock().unwrap().iter().filter(|j| j.state == "running").cloned().collect();
        let mut any = !gone.is_empty();
        for mut j in running {
            let read = || std::fs::read_to_string(self.dir.join(format!("{}.exit", j.id))).ok().and_then(|s| s.trim().parse::<i32>().ok());
            let mut code = read();
            if code.is_none() {
                let active = tokio::process::Command::new("systemctl").args(["--user", "show", "-p", "ActiveState", "--value", &unit(&j.id)]).output().await;
                match active {
                    Ok(o) if matches!(String::from_utf8_lossy(&o.stdout).trim(), "inactive" | "failed") => code = read(),
                    _ => continue,
                }
            }
            j.ended = Some(config::now());
            j.code = code;
            let boot = config::now().saturating_sub(std::fs::read_to_string("/proc/uptime").ok().and_then(|s| s.split('.').next()?.parse::<u64>().ok()).unwrap_or(0));
            j.state = match code {
                Some(0) => "done",
                Some(_) => "failed",
                None if j.started < boot => "lost",
                None => "stopped",
            }.into();
            {
                let mut l = self.list.lock().unwrap();
                l.iter_mut().filter(|x| x.id == j.id).for_each(|x| *x = j.clone());
                self.save(&l);
            }
            let took = span(j.ended.unwrap_or(0) - j.started);
            match j.state.as_str() {
                "done" => app.notice("good", &format!("{} finished", j.name), &format!("Took {took}"), &format!("job/{}", j.id)),
                "failed" => app.notice("bad", &format!("{} failed", j.name), &format!("Exit code {} after {took}", code.unwrap_or(-1)), &format!("job/{}", j.id)),
                "lost" => app.notice("bad", &format!("{} was cut off", j.name), "The laptop restarted while it was running", &format!("job/{}", j.id)),
                _ => {}
            }
            any = true;
        }
        if any {
            app.emit(json!({"ev": "jobs"}));
        }
    }
}

pub async fn follow(app: Arc<App>) {
    loop {
        app.jobs.check(&app).await;
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

pub fn span(s: u64) -> String {
    match s {
        0..=59 => format!("{s} s"),
        60..=3599 => format!("{} min", s / 60),
        3600..=86399 => format!("{} h {} min", s / 3600, s % 3600 / 60),
        _ => format!("{} d {} h", s / 86400, s % 86400 / 3600),
    }
}

pub fn plain(s: &str) -> String {
    let mut out = String::new();
    let mut line = String::new();
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '\x1b' => match it.next() {
                Some('[') => while it.next().is_some_and(|c| !('@'..='~').contains(&c)) {},
                Some(']') => while let Some(c) = it.next() {
                    if c == '\x07' { break }
                    if c == '\x1b' { it.next(); break }
                },
                _ => {}
            },
            '\n' => {
                out.push_str(line.trim_end());
                out.push('\n');
                line.clear();
            }
            '\r' if it.peek() == Some(&'\n') => {}
            '\r' => line.clear(),
            '\x08' => { line.pop(); }
            c if c.is_control() && c != '\t' => {}
            c => line.push(c),
        }
    }
    out + line.trim_end()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn logs_read_cleanly() {
        assert_eq!(plain("\x1b[32mok\x1b[0m\r\n10%\r50%\r100%\n\x1b]0;title\x07end"), "ok\n100%\nend");
        assert_eq!(span(3700), "1 h 1 min");
    }
}
