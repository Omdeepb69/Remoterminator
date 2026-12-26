//! On-disk configuration, device trust store and the agent's TLS identity.
use anyhow::{Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

pub const DEFAULT_PORT: u16 = 47800;

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub name: String,
    pub port: u16,
    /// Addresses to listen on. "tailscale" means this machine's tailnet addresses only.
    pub bind: Vec<String>,
    /// Hold a sleep inhibitor while on mains power.
    pub keep_awake_on_ac: bool,
    /// Lock the session the first time a desktop appears after boot (pairs with GDM auto-login).
    pub lock_on_first_login: bool,
    /// Lock the desktop when the last remote desktop viewer leaves.
    pub lock_on_disconnect: bool,
    /// "auto", "hardware" or "software".
    pub encoder: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            name: hostname(),
            port: DEFAULT_PORT,
            bind: vec!["tailscale".into()],
            keep_awake_on_ac: true,
            lock_on_first_login: false,
            lock_on_disconnect: false,
            encoder: "auto".into(),
        }
    }
}

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Debug)]
#[serde(default)]
pub struct Perms {
    pub desktop: bool,
    pub terminal: bool,
    pub files: bool,
    pub system: bool,
}
impl Default for Perms {
    fn default() -> Self {
        Self { desktop: true, terminal: true, files: true, system: true }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Device {
    pub id: String,
    pub name: String,
    /// Uncompressed P-256 point, base64url.
    pub public_key: String,
    pub paired_at: u64,
    #[serde(default)]
    pub last_seen: u64,
    #[serde(default)]
    pub perms: Perms,
}

pub struct Paths {
    pub config: PathBuf,
    pub state: PathBuf,
    pub socket: PathBuf,
}

impl Paths {
    pub fn get() -> Self {
        // RT_HOME gives a fully separate instance, used by the test-suite.
        if let Some(h) = std::env::var_os("RT_HOME") {
            let h = PathBuf::from(h);
            return Self { config: h.join("config"), state: h.join("state"), socket: h.join("agent.sock") };
        }
        let home = home();
        let env = |k: &str, d: PathBuf| std::env::var_os(k).map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or(d);
        let run = env("XDG_RUNTIME_DIR", PathBuf::from(format!("/run/user/{}", unsafe { libc::getuid() })));
        Self {
            config: env("XDG_CONFIG_HOME", home.join(".config")).join("remoterminator"),
            state: env("XDG_STATE_HOME", home.join(".local/state")).join("remoterminator"),
            socket: run.join("remoterminator.sock"),
        }
    }
    pub fn ensure(&self) -> Result<()> {
        for d in [&self.config, &self.state] {
            std::fs::DirBuilder::new().recursive(true).mode(0o700).create(d).with_context(|| format!("creating {}", d.display()))?;
        }
        Ok(())
    }
}

pub fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| "/".into())
}

pub fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname").map(|s| s.trim().to_string()).unwrap_or_else(|_| "computer".into())
}

pub fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

pub fn random_token(bytes: usize) -> String {
    let mut b = vec![0u8; bytes];
    SystemRandom::new().fill(&mut b).expect("system randomness");
    B64.encode(b)
}

/// Replace a file atomically, readable by the owner only.
pub fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    let tmp = path.with_extension("tmp");
    let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
    f.write_all(data)?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// A missing file gives the default. A damaged one is an error, so trust data is never silently reset.
pub fn load<T: serde::de::DeserializeOwned + Default>(path: &Path) -> Result<T> {
    match std::fs::read(path) {
        Ok(b) => serde_json::from_slice(&b).with_context(|| format!("{} is damaged", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

pub fn save<T: Serialize>(path: &Path, v: &T) -> Result<()> {
    write_private(path, &serde_json::to_vec_pretty(v)?)
}

pub struct Identity {
    pub tls: rustls::ServerConfig,
    /// base64url(SHA-256(certificate DER)); the phone pins this.
    pub fingerprint: String,
}

pub fn identity(dir: &Path) -> Result<Identity> {
    let (cp, kp) = (dir.join("cert.pem"), dir.join("key.pem"));
    if !cp.exists() || !kp.exists() {
        let mut params = rcgen::CertificateParams::new(vec!["remoterminator".to_string()])?;
        params.not_before = rcgen::date_time_ymd(2024, 1, 1);
        params.not_after = rcgen::date_time_ymd(2074, 1, 1);
        params.distinguished_name.push(rcgen::DnType::CommonName, "Remoterminator agent");
        let key = rcgen::KeyPair::generate()?;
        let cert = params.self_signed(&key)?;
        write_private(&kp, key.serialize_pem().as_bytes())?;
        write_private(&cp, cert.pem().as_bytes())?;
    }
    let cert = rustls_pemfile::certs(&mut std::fs::read(&cp)?.as_slice()).next().context("no certificate")??;
    let key = rustls_pemfile::private_key(&mut std::fs::read(&kp)?.as_slice())?.context("no private key")?;
    let fingerprint = B64.encode(ring::digest::digest(&ring::digest::SHA256, &cert));
    // Post-quantum key exchange would need a C toolchain at install time; the WireGuard tunnel wraps this anyway.
    #[allow(deprecated)]
    let tls = rustls::ServerConfig::builder_with_provider(std::sync::Arc::new(rustls::crypto::ring::default_provider()))
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)?;
    Ok(Identity { tls, fingerprint })
}
