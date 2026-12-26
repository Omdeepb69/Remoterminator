//! Machine state from /proc and /sys, plus processes, services, containers and ports.
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs::read_to_string as slurp;
use std::path::Path;
use std::sync::Mutex;
use std::time::Instant;
use tokio::process::Command;

fn num(path: impl AsRef<Path>) -> Option<i64> {
    slurp(path).ok()?.trim().parse().ok()
}

fn statvfs(p: &Path) -> Option<libc::statvfs> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(p.as_os_str().as_bytes()).ok()?;
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    (unsafe { libc::statvfs(c.as_ptr(), &mut s) } == 0).then_some(s)
}
pub fn disk_free(p: &Path) -> u64 {
    statvfs(p).map(|s| s.f_bavail * s.f_frsize).unwrap_or(u64::MAX / 2)
}

pub fn disks() -> Vec<Value> {
    let mut seen = std::collections::HashSet::new();
    let mut v = vec![];
    for l in slurp("/proc/mounts").unwrap_or_default().lines() {
        let f: Vec<&str> = l.split(' ').collect();
        if f.len() < 3 || !f[0].starts_with("/dev/") || matches!(f[2], "squashfs" | "vfat") || !seen.insert(f[0].to_string()) {
            continue;
        }
        let at = f[1].replace("\\040", " ");
        if let Some(s) = statvfs(Path::new(&at)).filter(|s| s.f_blocks > 0) {
            v.push(json!({"at": at, "total": s.f_blocks * s.f_frsize, "free": s.f_bavail * s.f_frsize}));
        }
    }
    v
}

#[derive(Default, Clone)]
pub struct Battery {
    pub percent: Option<i64>,
    pub status: String,
    pub on_ac: bool,
}
pub fn battery() -> Battery {
    let mut b = Battery { on_ac: true, ..Default::default() };
    let (mut mains, mut any) = (false, false);
    for e in std::fs::read_dir("/sys/class/power_supply").into_iter().flatten().flatten() {
        let p = e.path();
        match slurp(p.join("type")).unwrap_or_default().trim() {
            "Battery" if slurp(p.join("scope")).map(|s| s.trim() != "Device").unwrap_or(true) => {
                b.percent = num(p.join("capacity"));
                b.status = slurp(p.join("status")).unwrap_or_default().trim().into();
            }
            "Mains" => {
                any = true;
                mains |= num(p.join("online")) == Some(1);
            }
            _ => {}
        }
    }
    if any {
        b.on_ac = mains;
    } else if b.status == "Discharging" {
        b.on_ac = false;
    }
    b
}

fn temperature() -> Option<f64> {
    let mut best = None;
    for e in std::fs::read_dir("/sys/class/thermal").ok()?.flatten() {
        let t = slurp(e.path().join("type")).unwrap_or_default();
        if t.trim() == "x86_pkg_temp" || (best.is_none() && t.trim() == "acpitz") {
            best = num(e.path().join("temp")).map(|x| x as f64 / 1000.0);
        }
    }
    best
}

struct Prev {
    at: Instant,
    cpu: Vec<(u64, u64)>,
    net: (u64, u64),
    disk: (u64, u64),
}
/// Rates need two looks; each subscriber keeps its own previous one.
pub struct Sampler(Mutex<Prev>);

fn cpu_times() -> Vec<(u64, u64)> {
    slurp("/proc/stat").unwrap_or_default().lines().take_while(|l| l.starts_with("cpu")).map(|l| {
        let v: Vec<u64> = l.split_whitespace().skip(1).take(8).filter_map(|x| x.parse().ok()).collect();
        let total: u64 = v.iter().sum();
        (total - v.get(3).unwrap_or(&0) - v.get(4).unwrap_or(&0), total)
    }).collect()
}
fn net_bytes() -> (u64, u64) {
    slurp("/proc/net/dev").unwrap_or_default().lines().skip(2).fold((0, 0), |a, l| {
        let Some((n, rest)) = l.split_once(':') else { return a };
        // Physical links only; tunnels and bridges would count the same bytes twice.
        if !Path::new("/sys/class/net").join(n.trim()).join("device").exists() {
            return a;
        }
        let v: Vec<u64> = rest.split_whitespace().filter_map(|x| x.parse().ok()).collect();
        (a.0 + v.first().unwrap_or(&0), a.1 + v.get(8).unwrap_or(&0))
    })
}
fn disk_bytes() -> (u64, u64) {
    slurp("/proc/diskstats").unwrap_or_default().lines().fold((0, 0), |a, l| {
        let f: Vec<&str> = l.split_whitespace().collect();
        if f.len() < 10 || !Path::new("/sys/block").join(f[2]).join("device").exists() {
            return a;
        }
        (a.0 + f[5].parse::<u64>().unwrap_or(0) * 512, a.1 + f[9].parse::<u64>().unwrap_or(0) * 512)
    })
}

impl Sampler {
    pub fn new() -> Self {
        Self(Mutex::new(Prev { at: Instant::now(), cpu: cpu_times(), net: net_bytes(), disk: disk_bytes() }))
    }
    pub fn sample(&self) -> Value {
        let mut p = self.0.lock().unwrap();
        let now = Prev { at: Instant::now(), cpu: cpu_times(), net: net_bytes(), disk: disk_bytes() };
        let dt = now.at.duration_since(p.at).as_secs_f64().max(0.05);
        let cpu: Vec<u64> = now.cpu.iter().zip(&p.cpu).map(|(n, o)| 100 * n.0.saturating_sub(o.0) / n.1.saturating_sub(o.1).max(1)).collect();
        let rate = |n: u64, o: u64| (n.saturating_sub(o) as f64 / dt) as u64;
        let mem: HashMap<String, u64> = slurp("/proc/meminfo").unwrap_or_default().lines().filter_map(|l| {
            let (k, v) = l.split_once(':')?;
            Some((k.to_string(), v.split_whitespace().next()?.parse::<u64>().ok()? * 1024))
        }).collect();
        let m = |k: &str| mem.get(k).copied().unwrap_or(0);
        let b = battery();
        let load: Vec<f64> = slurp("/proc/loadavg").unwrap_or_default().split(' ').take(3).filter_map(|x| x.parse().ok()).collect();
        let up = slurp("/proc/uptime").ok().and_then(|s| s.split('.').next()?.parse::<u64>().ok());
        let v = json!({
            "cpu": cpu.first(), "cores": cpu.get(1..), "load": load, "uptime": up, "temp": temperature(),
            "mem": {"total": m("MemTotal"), "used": m("MemTotal").saturating_sub(m("MemAvailable")), "swap": m("SwapTotal"), "swap_used": m("SwapTotal").saturating_sub(m("SwapFree"))},
            "net": {"down": rate(now.net.0, p.net.0), "up": rate(now.net.1, p.net.1)},
            "io": {"read": rate(now.disk.0, p.disk.0), "write": rate(now.disk.1, p.disk.1)},
            "battery": {"percent": b.percent, "status": b.status, "ac": b.on_ac},
            "disks": disks(),
        });
        *p = now;
        v
    }
}

/// pid -> (jiffies, rss bytes, start time, state, comm, uid)
fn proc_table() -> HashMap<i32, (u64, u64, u64, String, String, u32)> {
    use std::os::unix::fs::MetadataExt;
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64;
    let mut t = HashMap::new();
    for e in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Ok(pid) = e.file_name().to_string_lossy().parse::<i32>() else { continue };
        let Ok(s) = slurp(e.path().join("stat")) else { continue };
        // The name sits in parentheses and may itself contain spaces and parentheses.
        let (Some(a), Some(b)) = (s.find('('), s.rfind(')')) else { continue };
        let f: Vec<&str> = s[b + 1..].split_whitespace().collect();
        let g = |i: usize| f.get(i).and_then(|x| x.parse::<u64>().ok()).unwrap_or(0);
        let uid = e.metadata().map(|m| m.uid()).unwrap_or(0);
        t.insert(pid, (g(11) + g(12), g(21) * page, g(19), f.first().unwrap_or(&"?").to_string(), s[a + 1..b].to_string(), uid));
    }
    t
}
pub fn start_time(pid: i32) -> Option<u64> {
    let s = slurp(format!("/proc/{pid}/stat")).ok()?;
    let f: Vec<&str> = s[s.rfind(')')? + 1..].split_whitespace().collect();
    if f.first() == Some(&"Z") {
        return None;
    }
    f.get(19)?.parse().ok()
}

pub async fn processes() -> Result<Value> {
    let (a, t0) = (proc_table(), Instant::now());
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    let (b, dt) = (proc_table(), t0.elapsed().as_secs_f64());
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
    let me = unsafe { libc::getuid() };
    let mut v: Vec<(f64, u64, Value)> = b.iter().filter(|(_, p)| p.1 > 0).map(|(pid, p)| {
        let cpu = a.get(pid).filter(|o| o.2 == p.2).map(|o| 100.0 * p.0.saturating_sub(o.0) as f64 / hz / dt).unwrap_or(0.0);
        let cmd = std::fs::read(format!("/proc/{pid}/cmdline")).map(|c| String::from_utf8_lossy(&c).replace('\0', " ").trim().chars().take(300).collect::<String>()).unwrap_or_default();
        (cpu, p.1, json!({"pid": pid, "name": p.4, "cmd": cmd, "cpu": (cpu * 10.0).round() / 10.0, "mem": p.1, "start": p.2, "state": p.3, "mine": p.5 == me}))
    }).collect();
    v.sort_by(|x, y| y.0.total_cmp(&x.0).then(y.1.cmp(&x.1)));
    Ok(v.into_iter().map(|x| x.2).take(250).collect())
}

/// `start` guards against signalling a new process that reused the number.
pub fn signal(pid: i32, start: u64, force: bool) -> Result<Value> {
    if pid <= 1 || start_time(pid) != Some(start) {
        bail!("That process has already ended");
    }
    if unsafe { libc::kill(pid, if force { libc::SIGKILL } else { libc::SIGTERM }) } != 0 {
        bail!("{}", std::io::Error::last_os_error());
    }
    Ok(Value::Null)
}

async fn out(cmd: &str, args: &[&str]) -> Result<String> {
    let f = Command::new(cmd).args(args).kill_on_drop(true).output();
    let o = tokio::time::timeout(std::time::Duration::from_secs(40), f).await.with_context(|| format!("{cmd} took too long"))?.with_context(|| format!("{cmd} is not available"))?;
    if !o.status.success() {
        bail!("{}", String::from_utf8_lossy(&o.stderr).trim().lines().last().unwrap_or("failed"));
    }
    Ok(String::from_utf8_lossy(&o.stdout).into_owned())
}

pub async fn services() -> Result<Value> {
    let args = ["list-units", "--type=service", "--all", "--output=json", "--no-pager"];
    let user = [&["--user"][..], &args[..]].concat();
    let (sys, usr) = tokio::join!(out("systemctl", &args), out("systemctl", &user));
    let mut v = vec![];
    for (scope, r) in [("user", usr), ("system", sys)] {
        for u in serde_json::from_str::<Vec<Value>>(&r.unwrap_or_default()).unwrap_or_default() {
            if u["load"] == "loaded" {
                v.push(json!({"scope": scope, "unit": u["unit"], "active": u["active"], "sub": u["sub"], "about": u["description"]}));
            }
        }
    }
    Ok(json!(v))
}

fn unit_ok(u: &str) -> Result<&str> {
    if u.is_empty() || u.starts_with('-') || !u.bytes().all(|b| b.is_ascii_alphanumeric() || b"@._:-\\".contains(&b)) {
        bail!("Bad unit name");
    }
    Ok(u)
}
/// User services are handled here. System services come back as a command for a terminal, where sudo asks
/// for the password the way it always does; the agent never sees or bypasses that.
pub async fn service_action(scope: &str, unit: &str, action: &str) -> Result<Value> {
    let unit = unit_ok(unit)?;
    if action == "logs" {
        let u = if scope == "user" { "--user-unit" } else { "-u" };
        return Ok(json!({"terminal": format!("journalctl {u} '{unit}' -n 200 -f")}));
    }
    if !["start", "stop", "restart"].contains(&action) {
        bail!("Unknown action");
    }
    if scope != "user" {
        return Ok(json!({"terminal": format!("sudo systemctl {action} '{unit}' && systemctl --no-pager status '{unit}'")}));
    }
    out("systemctl", &["--user", action, unit]).await?;
    Ok(Value::Null)
}

pub async fn containers() -> Result<Value> {
    let s = out("docker", &["ps", "-a", "--no-trunc", "--format", "{{json .}}"]).await?;
    Ok(s.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).map(|c| {
        json!({"id": c["ID"], "name": c["Names"], "image": c["Image"], "state": c["State"], "status": c["Status"], "ports": c["Ports"]})
    }).collect())
}
pub async fn container_action(id: &str, action: &str) -> Result<Value> {
    if id.len() < 12 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("Bad container");
    }
    match action {
        "logs" => Ok(json!({"terminal": format!("docker logs --tail 200 -f {id}")})),
        "shell" => Ok(json!({"terminal": format!("docker exec -it {id} sh -c 'command -v bash >/dev/null && exec bash || exec sh'")})),
        "start" | "stop" | "restart" => out("docker", &[action, id]).await.map(|_| Value::Null),
        _ => bail!("Unknown action"),
    }
}

/// Listening TCP ports with their programs: this is where dev servers show up.
pub async fn ports() -> Result<Value> {
    let s = out("ss", &["-Hltnp"]).await?;
    let mut m = std::collections::BTreeMap::new();
    for l in s.lines() {
        let f: Vec<&str> = l.split_whitespace().collect();
        let Some((addr, port)) = f.get(3).and_then(|a| a.rsplit_once(':')) else { continue };
        let Ok(port) = port.parse::<u16>() else { continue };
        let name = l.split("((\"").nth(1).and_then(|x| x.split('"').next()).unwrap_or("");
        let pid = l.split("pid=").nth(1).and_then(|x| x.split(',').next()).and_then(|x| x.parse::<i32>().ok());
        let cwd = pid.and_then(|p| std::fs::read_link(format!("/proc/{p}/cwd")).ok()).map(|p| p.to_string_lossy().into_owned());
        let e = m.entry(port).or_insert(json!({"port": port, "addr": addr, "name": name, "pid": pid, "cwd": cwd}));
        if e["name"] == "" && !name.is_empty() {
            *e = json!({"port": port, "addr": addr, "name": name, "pid": pid, "cwd": cwd});
        }
    }
    Ok(json!(m.values().collect::<Vec<_>>()))
}

/// How packets currently reach a peer: straight, or through a relay.
pub async fn path_to(ip: std::net::IpAddr) -> Value {
    let Ok(s) = out("tailscale", &["status", "--json"]).await else { return Value::Null };
    let Ok(v) = serde_json::from_str::<Value>(&s) else { return Value::Null };
    let ip = ip.to_string();
    for p in v["Peer"].as_object().into_iter().flat_map(|m| m.values()) {
        if p["TailscaleIPs"].as_array().is_some_and(|a| a.iter().any(|x| x == ip.as_str())) {
            let direct = p["CurAddr"].as_str().is_some_and(|a| !a.is_empty());
            return json!({"kind": if direct { "direct" } else { "relay" }, "relay": p["Relay"]});
        }
    }
    Value::Null
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unit_names_cannot_carry_shell() {
        assert!(unit_ok("app-foo@1.service").is_ok());
        for bad in ["", "-x", "a;b", "a'b", "a b", "$(x)"] {
            assert!(unit_ok(bad).is_err(), "{bad:?}");
        }
    }
    #[test]
    fn samples_this_machine() {
        let v = Sampler::new().sample();
        assert!(v["mem"]["total"].as_u64().unwrap() > 0 && !v["cores"].as_array().unwrap().is_empty());
        assert!(signal(std::process::id() as i32, 1, false).is_err(), "stale start time must be refused");
    }
}
