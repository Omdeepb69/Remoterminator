//! Listener, handshake and per-channel dispatch.
//!
//! The phone pins the agent's certificate, so TLS 1.3 authenticates the laptop. The phone then signs a
//! fresh nonce together with that certificate's fingerprint, which authenticates the phone and ties the
//! signature to this very laptop.
use crate::{app::*, config, wire};
use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr};
use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::{watch, Semaphore};
use tokio_rustls::{server::TlsStream, TlsAcceptor};

pub type Tls = TlsStream<TcpStream>;

/// This machine's addresses inside the tailnet.
pub fn tailnet_addrs() -> Vec<IpAddr> {
    let mut out = vec![];
    unsafe {
        let mut p: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut p) != 0 {
            return out;
        }
        let mut c = p;
        while !c.is_null() {
            let i = &*c;
            let name = std::ffi::CStr::from_ptr(i.ifa_name).to_string_lossy();
            if name.starts_with("tailscale") && !i.ifa_addr.is_null() {
                match (*i.ifa_addr).sa_family as i32 {
                    libc::AF_INET => {
                        let a = &*(i.ifa_addr as *const libc::sockaddr_in);
                        out.push(IpAddr::from(a.sin_addr.s_addr.to_ne_bytes()));
                    }
                    libc::AF_INET6 => {
                        let a = &*(i.ifa_addr as *const libc::sockaddr_in6);
                        let ip = std::net::Ipv6Addr::from(a.sin6_addr.s6_addr);
                        if ip.segments()[0] & 0xffc0 != 0xfe80 {
                            out.push(IpAddr::V6(ip));
                        }
                    }
                    _ => {}
                }
            }
            c = i.ifa_next;
        }
        libc::freeifaddrs(p);
    }
    out
}

/// The addresses the configuration asks for, as far as they exist right now.
pub fn wanted(cfg: &config::Config) -> Result<Vec<IpAddr>> {
    let mut v = vec![];
    for b in &cfg.bind {
        if b == "tailscale" {
            v.extend(tailnet_addrs());
        } else {
            v.push(b.parse().with_context(|| format!("bad address in config: {b}"))?);
        }
    }
    Ok(v)
}

/// Keeps one listener per wanted address, following addresses as they come and go (boot, VPN restarts).
pub async fn serve(app: Arc<App>, tls: rustls::ServerConfig) -> Result<()> {
    let acceptor = TlsAcceptor::from(Arc::new(tls));
    let gate = Arc::new(Semaphore::new(24)); // connections that have not authenticated yet
    let live: Arc<std::sync::Mutex<HashSet<IpAddr>>> = Default::default();
    let mut told = false;
    loop {
        let want = wanted(&app.cfg)?;
        if want.is_empty() && !told {
            eprintln!("waiting for Tailscale to come up");
            told = true;
        }
        for ip in want {
            if live.lock().unwrap().contains(&ip) {
                continue;
            }
            let l = match listen(SocketAddr::new(ip, app.cfg.port)) {
                Ok(l) => l,
                Err(e) => {
                    eprintln!("cannot listen on {ip}: {e:#}");
                    continue;
                }
            };
            eprintln!("listening on {ip} port {}", app.cfg.port);
            live.lock().unwrap().insert(ip);
            let (app, acceptor, gate, live) = (app.clone(), acceptor.clone(), gate.clone(), live.clone());
            tokio::spawn(async move {
                let tailnet = app.cfg.bind.iter().any(|b| b == "tailscale");
                loop {
                    tokio::select! {
                        r = l.accept() => match r {
                            Ok((s, a)) => {
                                let Ok(permit) = gate.clone().try_acquire_owned() else { continue };
                                let (app, acceptor) = (app.clone(), acceptor.clone());
                                tokio::spawn(async move {
                                    if let Err(e) = connection(app, acceptor, s, a, permit).await {
                                        let m = format!("{e:#}");
                                        // Phones vanish without goodbyes all day long; that is not news.
                                        if !["early eof", "close_notify", "reset by peer", "Broken pipe"].iter().any(|x| m.contains(x)) { eprintln!("connection from {}: {m}", a.ip()); }
                                    }
                                });
                            }
                            Err(_) => tokio::time::sleep(Duration::from_millis(200)).await,
                        },
                        _ = tokio::time::sleep(Duration::from_secs(10)) => {
                            if tailnet && !ip.is_loopback() && !tailnet_addrs().contains(&ip) { break }
                        }
                    }
                }
                live.lock().unwrap().remove(&ip);
            });
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
}

fn listen(a: SocketAddr) -> Result<TcpListener> {
    let s = if a.is_ipv4() { TcpSocket::new_v4()? } else { TcpSocket::new_v6()? };
    s.set_reuseaddr(true)?;
    s.bind(a)?;
    Ok(s.listen(64)?)
}

fn tune(s: &TcpStream) {
    let _ = s.set_nodelay(true);
    let fd = s.as_raw_fd();
    let set = |lvl, opt, v: i32| unsafe {
        libc::setsockopt(fd, lvl, opt, &v as *const _ as *const _, 4);
    };
    set(libc::SOL_SOCKET, libc::SO_KEEPALIVE, 1);
    set(libc::IPPROTO_TCP, libc::TCP_KEEPIDLE, 20);
    set(libc::IPPROTO_TCP, libc::TCP_KEEPINTVL, 10);
    set(libc::IPPROTO_TCP, libc::TCP_KEEPCNT, 3);
    set(libc::IPPROTO_TCP, libc::TCP_USER_TIMEOUT, 45_000);
    // Keep unsent data in our hands, where stale frames can still be dropped, not in the kernel.
    set(libc::IPPROTO_TCP, libc::TCP_NOTSENT_LOWAT, 32 * 1024);
}

pub fn auth_message(nonce: &str, fingerprint: &str, channel: &str, device: &str) -> String {
    format!("remoterminator-auth-v1\n{nonce}\n{fingerprint}\n{channel}\n{device}")
}

fn verify(public_key: &str, msg: &str, sig: &str) -> bool {
    let (Ok(k), Ok(s)) = (B64.decode(public_key), B64.decode(sig)) else { return false };
    ring::signature::UnparsedPublicKey::new(&ring::signature::ECDSA_P256_SHA256_ASN1, k).verify(msg.as_bytes(), &s).is_ok()
}

fn text<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("")
}

async fn connection(app: Arc<App>, acc: TlsAcceptor, tcp: TcpStream, addr: SocketAddr, permit: tokio::sync::OwnedSemaphorePermit) -> Result<()> {
    tune(&tcp);
    let nonce = config::random_token(32);
    let hello = async {
        let mut s = acc.accept(tcp).await?;
        wire::send(&mut s, &json!({"t": "hello", "v": 1, "nonce": nonce})).await?;
        let (k, b) = wire::read(&mut s, wire::MAX_HELLO).await?;
        if k != wire::JSON {
            bail!("unexpected frame");
        }
        Ok::<_, anyhow::Error>((s, serde_json::from_slice::<Value>(&b)?))
    };
    let (mut s, req) = tokio::time::timeout(Duration::from_secs(12), hello).await.context("handshake timed out")??;

    match text(&req, "t") {
        "pair" => {
            let r = pair(&app, &req, &nonce);
            if r.is_err() {
                tokio::time::sleep(Duration::from_millis(700)).await;
            }
            let reply = match &r {
                Ok(id) => json!({"t": "ok", "device": id, "name": app.cfg.name}),
                Err(e) => json!({"t": "err", "code": "pairing", "message": e.to_string()}),
            };
            let _ = wire::send(&mut s, &reply).await;
            return r.map(|_| ()).context("pairing refused");
        }
        "auth" => {}
        _ => bail!("unexpected message"),
    }
    let (id, chan) = (text(&req, "device").to_string(), text(&req, "chan").to_string());
    let dev = app.device(&id).filter(|d| verify(&d.public_key, &auth_message(&nonce, &app.fingerprint, &chan, &id), text(&req, "sig")));
    let Some(dev) = dev else {
        tokio::time::sleep(Duration::from_millis(700)).await;
        let _ = wire::send(&mut s, &json!({"t": "err", "code": "denied", "message": "This phone is not trusted by the laptop"})).await;
        bail!("unknown device or bad signature");
    };
    let allowed = match chan.as_str() {
        "control" => true,
        "desktop" => dev.perms.desktop,
        "terminal" => dev.perms.terminal,
        "file" => dev.perms.files,
        "tunnel" => dev.perms.system,
        _ => false,
    };
    if !allowed {
        let _ = wire::send(&mut s, &json!({"t": "err", "code": "forbidden", "message": "This phone does not have permission for that"})).await;
        return Ok(());
    }
    drop(permit);
    app.touch(&id);

    let (kill, mut killed) = watch::channel(false);
    let sid = app.next_id();
    app.sessions.lock().unwrap().insert(
        sid,
        Session { id: sid, device: id.clone(), channel: chan.clone(), since: config::now(), addr: addr.ip().to_string(), kill: Arc::new(kill) },
    );
    // Revoked between the check above and registration? Then nobody told us; look again.
    let still = app.device(&id).is_some();
    let run = async {
        match chan.as_str() {
            "control" => crate::control::run(app.clone(), s, dev, sid, addr.ip()).await,
            "desktop" => crate::desktop::run(app.clone(), s, req).await,
            "terminal" => crate::term::run(app.clone(), s, req).await,
            "file" => crate::files::run(s, req).await,
            _ => tunnel(s, req).await,
        }
    };
    let r = if still {
        tokio::select! { r = run => r, _ = killed.wait_for(|k| *k) => Ok(()) }
    } else {
        Ok(())
    };
    app.sessions.lock().unwrap().remove(&sid);
    app.emit(json!({"ev": "sessions"}));
    r
}

fn pair(app: &App, req: &Value, nonce: &str) -> Result<String> {
    // Prove possession of the key first, so a mistyped request does not burn the one-time code.
    let key = text(req, "key");
    if B64.decode(key).map(|k| k.len() != 65 || k[0] != 4).unwrap_or(true) {
        bail!("bad key");
    }
    if !verify(key, &auth_message(nonce, &app.fingerprint, "pair", text(req, "secret")), text(req, "sig")) {
        bail!("bad signature");
    }
    let Some(p) = app.take_pairing(text(req, "secret")) else { bail!("This pairing code has expired or was already used") };
    let name: String = text(req, "name").chars().filter(|c| !c.is_control()).take(60).collect();
    let id = config::random_token(12);
    app.add_device(config::Device {
        id: id.clone(),
        name: if name.is_empty() { "Phone".into() } else { name.clone() },
        public_key: key.into(),
        paired_at: config::now(),
        last_seen: config::now(),
        // Least privilege: the app is a terminal. More can be granted here with `remoterminator allow`.
        perms: config::Perms { terminal: true, desktop: false, files: false, system: false },
    })?;
    app.notice("info", "New device paired", &name, "devices");
    let _ = p.done.try_send(name);
    Ok(id)
}

/// Carries one TCP connection to a port on this laptop, so the phone's browser can open a dev server.
async fn tunnel(mut s: Tls, req: Value) -> Result<()> {
    let port = req["port"].as_u64().and_then(|p| u16::try_from(p).ok()).context("bad port")?;
    let conn = match TcpStream::connect(("127.0.0.1", port)).await {
        Ok(c) => Ok(c),
        Err(_) => TcpStream::connect(("::1", port)).await,
    };
    match conn {
        Ok(mut c) => {
            wire::send(&mut s, &json!({"t": "ok"})).await?;
            let _ = tokio::io::copy_bidirectional(&mut s, &mut c).await;
        }
        Err(e) => wire::send(&mut s, &json!({"t": "err", "code": "failed", "message": format!("Nothing answers on port {port}: {e}")})).await?,
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_ASN1_SIGNING as ALG};
    #[test]
    fn signatures_bind_channel_and_laptop() {
        let rng = ring::rand::SystemRandom::new();
        let k = EcdsaKeyPair::from_pkcs8(&ALG, EcdsaKeyPair::generate_pkcs8(&ALG, &rng).unwrap().as_ref(), &rng).unwrap();
        let public = B64.encode(k.public_key());
        let m = auth_message("n", "fp", "control", "d");
        let sig = B64.encode(k.sign(&rng, m.as_bytes()).unwrap());
        assert!(verify(&public, &m, &sig));
        for other in [auth_message("x", "fp", "control", "d"), auth_message("n", "xx", "control", "d"), auth_message("n", "fp", "desktop", "d")] {
            assert!(!verify(&public, &other, &sig));
        }
        assert!(!verify("", &m, &sig) && !verify(&public, &m, ""));
    }
}
