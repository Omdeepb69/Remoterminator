//! File browsing and transfers. Transfers resume, so a dropped connection costs nothing already sent.
use crate::{config, net::Tls, wire};
use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

const CHUNK: usize = 64 * 1024;

pub fn resolve(p: &str) -> Result<PathBuf> {
    let p = match p {
        "" | "~" => config::home(),
        p if p.starts_with("~/") => config::home().join(&p[2..]),
        p => PathBuf::from(p),
    };
    if !p.is_absolute() || p.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        bail!("Not a full path");
    }
    Ok(p)
}

/// A single file or folder name, never a path.
fn plain_name(n: &str) -> Result<&str> {
    if n.is_empty() || n == "." || n == ".." || n.contains(['/', '\0']) || n.len() > 255 {
        bail!("That name cannot be used");
    }
    Ok(n)
}

fn entry(p: &Path) -> Option<Value> {
    let link = std::fs::symlink_metadata(p).ok()?;
    let m = std::fs::metadata(p).unwrap_or_else(|_| link.clone());
    Some(json!({"name": p.file_name()?.to_string_lossy(), "path": p.to_string_lossy(), "dir": m.is_dir(), "size": m.len(), "mtime": m.mtime(), "link": link.is_symlink()}))
}

pub fn list(p: &str) -> Result<Value> {
    let p = resolve(p)?;
    let mut v: Vec<Value> = std::fs::read_dir(&p).with_context(|| format!("Cannot open {}", p.display()))?.flatten().filter_map(|e| entry(&e.path())).collect();
    v.sort_by_cached_key(|e| (!e["dir"].as_bool().unwrap_or(false), e["name"].as_str().unwrap_or("").to_lowercase()));
    let total = v.len();
    v.truncate(5000);
    Ok(json!({"path": p.to_string_lossy(), "entries": v, "total": total}))
}

pub fn places() -> Value {
    let h = config::home();
    let mut v = vec![json!({"name": "Home", "path": h.to_string_lossy()})];
    for d in ["Desktop", "Documents", "Downloads", "Pictures", "Videos", "Music"] {
        if h.join(d).is_dir() {
            v.push(json!({"name": d, "path": h.join(d).to_string_lossy()}));
        }
    }
    for l in std::fs::read_to_string("/proc/mounts").unwrap_or_default().lines() {
        let mut f = l.split(' ');
        let (dev, at) = (f.next().unwrap_or(""), f.next().unwrap_or("").replace("\\040", " "));
        if dev.starts_with("/dev/") && ["/mnt/", "/media/", "/run/media/"].iter().any(|p| at.starts_with(p)) {
            v.push(json!({"name": at.rsplit('/').next(), "path": at}));
        }
    }
    v.push(json!({"name": "Computer", "path": "/"}));
    json!(v)
}

/// Case-insensitive; every word must appear in the name. Bounded in time and results.
pub fn search(root: &str, query: &str) -> Result<Value> {
    let words: Vec<String> = query.to_lowercase().split_whitespace().map(Into::into).collect();
    if words.is_empty() {
        return Ok(json!({"entries": [], "partial": false}));
    }
    let start = Instant::now();
    let mut queue = std::collections::VecDeque::from([resolve(root)?]);
    let (mut out, mut partial) = (vec![], false);
    'walk: while let Some(d) = queue.pop_front() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_lowercase();
            if words.iter().all(|w| name.contains(w)) {
                out.extend(entry(&e.path()));
            }
            let skip = matches!(name.as_str(), "node_modules" | ".git" | "__pycache__" | ".cache" | "proc" | "sys");
            if !skip && e.file_type().is_ok_and(|t| t.is_dir()) {
                queue.push_back(e.path());
            }
            if out.len() >= 300 || start.elapsed() > Duration::from_secs(8) {
                partial = true;
                break 'walk;
            }
        }
    }
    Ok(json!({"entries": out, "partial": partial}))
}

pub fn mkdir(parent: &str, name: &str) -> Result<Value> {
    let p = resolve(parent)?.join(plain_name(name)?);
    std::fs::create_dir(&p).with_context(|| format!("Cannot create {}", p.display()))?;
    Ok(json!({"path": p.to_string_lossy()}))
}

pub fn rename(path: &str, name: &str) -> Result<Value> {
    let p = resolve(path)?;
    let to = p.parent().context("Cannot rename that")?.join(plain_name(name)?);
    if std::fs::symlink_metadata(&to).is_ok() {
        bail!("{} already exists", to.display());
    }
    std::fs::rename(&p, &to)?;
    Ok(json!({"path": to.to_string_lossy()}))
}

/// Goes to the desktop's trash, so a slip of the thumb is recoverable.
pub async fn trash(path: &str) -> Result<Value> {
    let p = resolve(path)?;
    let o = tokio::process::Command::new("gio").arg("trash").arg("--").arg(&p).output().await?;
    if !o.status.success() {
        bail!("Could not move it to the trash: {}", String::from_utf8_lossy(&o.stderr).trim());
    }
    Ok(Value::Null)
}

pub fn preview(path: &str) -> Result<Value> {
    use std::io::Read;
    let p = resolve(path)?;
    let m = std::fs::metadata(&p)?;
    if !m.is_file() {
        bail!("Not a regular file");
    }
    let ext = p.extension().unwrap_or_default().to_string_lossy().to_lowercase();
    if ["png", "jpg", "jpeg", "webp", "gif", "bmp"].contains(&ext.as_str()) && m.len() < 60 << 20 {
        let mut r = image::ImageReader::open(&p)?.with_guessed_format()?;
        let mut lim = image::Limits::default();
        lim.max_alloc = Some(256 << 20); // a tiny file can claim to be an enormous picture
        r.limits(lim);
        let img = r.decode()?;
        let (w, h) = (img.width(), img.height());
        let img = if w.max(h) > 1280 { img.thumbnail(1280, 1280) } else { img };
        let mut out = std::io::Cursor::new(vec![]);
        img.to_rgb8().write_with_encoder(image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 78))?;
        return Ok(json!({"kind": "image", "width": w, "height": h, "data": STANDARD.encode(out.into_inner())}));
    }
    let mut b = vec![];
    std::fs::File::open(&p)?.take(200 << 10).read_to_end(&mut b)?;
    if b.contains(&0) {
        return Ok(json!({"kind": "none"}));
    }
    Ok(json!({"kind": "text", "text": String::from_utf8_lossy(&b), "cut": m.len() > b.len() as u64}))
}

pub async fn run(mut s: Tls, req: Value) -> Result<()> {
    let r = if req["dir"] == "up" { upload(&mut s, &req).await } else { download(&mut s, &req).await };
    if let Err(e) = &r {
        let _ = wire::send(&mut s, &json!({"t": "err", "code": "file", "message": format!("{e:#}")})).await;
    }
    Ok(())
}

async fn download(s: &mut Tls, req: &Value) -> Result<()> {
    let p = resolve(req["path"].as_str().unwrap_or(""))?;
    let m = tokio::fs::metadata(&p).await.with_context(|| format!("Cannot open {}", p.display()))?;
    let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "files".into());
    if m.is_dir() {
        wire::send(s, &json!({"t": "ok", "name": format!("{name}.zip"), "size": -1, "offset": 0, "mtime": m.mtime()})).await?;
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(8);
        let zipper = tokio::task::spawn_blocking(move || zip_dir(&p, tx));
        while let Some(b) = rx.recv().await {
            wire::write(s, wire::DATA, &[&b]).await?;
        }
        zipper.await??;
        return wire::write(s, wire::END, &[]).await;
    }
    if !m.is_file() {
        bail!("Not a regular file");
    }
    let mut f = tokio::fs::File::open(&p).await?;
    // Resume only if the file is still the one the phone has the beginning of.
    let same = req["mtime"].as_i64() == Some(m.mtime()) && req["size"].as_u64() == Some(m.len());
    let offset = if same { req["offset"].as_u64().unwrap_or(0).min(m.len()) } else { 0 };
    f.seek(std::io::SeekFrom::Start(offset)).await?;
    wire::send(s, &json!({"t": "ok", "name": name, "size": m.len(), "offset": offset, "mtime": m.mtime()})).await?;
    let mut left = m.len() - offset;
    let mut buf = vec![0; CHUNK];
    while left > 0 {
        let want = CHUNK.min(left as usize);
        let n = f.read(&mut buf[..want]).await?;
        if n == 0 {
            bail!("The file changed while it was being sent");
        }
        wire::write(s, wire::DATA, &[&buf[..n]]).await?;
        left -= n as u64;
    }
    wire::write(s, wire::END, &[]).await
}

struct ChannelWriter(tokio::sync::mpsc::Sender<Vec<u8>>, Vec<u8>);
impl std::io::Write for ChannelWriter {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.1.extend_from_slice(b);
        if self.1.len() >= CHUNK {
            self.send()?;
        }
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
impl ChannelWriter {
    fn send(&mut self) -> std::io::Result<()> {
        self.0.blocking_send(std::mem::take(&mut self.1)).map_err(|_| std::io::ErrorKind::BrokenPipe.into())
    }
}

fn zip_dir(root: &Path, tx: tokio::sync::mpsc::Sender<Vec<u8>>) -> Result<()> {
    let base = root.parent().unwrap_or(root);
    let mut z = zip::ZipWriter::new_stream(ChannelWriter(tx, vec![]));
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        z.add_directory(d.strip_prefix(base)?.to_string_lossy(), zip::write::SimpleFileOptions::default())?;
        for e in rd.flatten() {
            // Links are left out: they could loop, or drag in half the disk.
            let Ok(t) = e.file_type() else { continue };
            if t.is_dir() {
                stack.push(e.path());
            } else if t.is_file() {
                let Ok(mut f) = std::fs::File::open(e.path()) else { continue };
                let big = e.metadata().map(|m| m.len() > 0xF000_0000).unwrap_or(false);
                let o = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored).large_file(big);
                z.start_file(e.path().strip_prefix(base)?.to_string_lossy(), o)?;
                std::io::copy(&mut f, &mut z)?;
            }
        }
    }
    let mut w = z.finish()?.into_inner();
    Ok(w.send()?)
}

fn free_name(p: &Path) -> PathBuf {
    if std::fs::symlink_metadata(p).is_err() {
        return p.into();
    }
    let stem = p.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let ext = p.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    (2..).map(|i| p.with_file_name(format!("{stem} ({i}){ext}"))).find(|c| std::fs::symlink_metadata(c).is_err()).unwrap()
}

async fn upload(s: &mut Tls, req: &Value) -> Result<()> {
    let dir = resolve(req["path"].as_str().unwrap_or(""))?;
    let name = plain_name(req["name"].as_str().unwrap_or(""))?;
    let id = req["upload"].as_str().unwrap_or("");
    if id.is_empty() || id.len() > 40 || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        bail!("Bad upload id");
    }
    // Folder uploads carry the sub-path of each file.
    let mut into = dir.clone();
    for part in req["sub"].as_str().unwrap_or("").split('/').filter(|p| !p.is_empty()) {
        into.push(plain_name(part)?);
    }
    if !dir.is_dir() {
        bail!("{} is not a folder", dir.display());
    }
    tokio::fs::create_dir_all(&into).await?;
    let part = into.join(format!(".{id}.rtpart"));
    let mut f = tokio::fs::OpenOptions::from({
        let mut o = std::fs::OpenOptions::new();
        o.create(true).append(true).mode(0o644).custom_flags(libc::O_NOFOLLOW);
        o
    })
    .open(&part)
    .await
    .with_context(|| format!("Cannot write in {}", into.display()))?;
    let mut have = f.metadata().await?.len();
    let size = req["size"].as_i64().unwrap_or(-1);
    if size >= 0 && have > size as u64 {
        f.set_len(0).await?;
        have = 0;
    }
    if size >= 0 && crate::system::disk_free(&into) < size as u64 - have + (64 << 20) {
        bail!("Not enough free space on the laptop");
    }
    wire::send(s, &json!({"t": "ok", "offset": have})).await?;
    loop {
        let (k, b) = wire::read(s, wire::MAX_FRAME).await?;
        match k {
            wire::DATA => {
                f.write_all(&b).await?;
                have += b.len() as u64;
                // Progress the phone can trust: bytes that arrived, not bytes it buffered.
                wire::write(s, wire::ACK, &[&have.to_be_bytes()]).await?;
            }
            wire::END => break,
            _ => bail!("unexpected frame"),
        }
    }
    f.flush().await?;
    if size >= 0 && have != size as u64 {
        bail!("Expected {size} bytes, got {have}");
    }
    f.sync_all().await?;
    let to = free_name(&into.join(name));
    tokio::fs::rename(&part, &to).await?;
    wire::send(s, &json!({"t": "ok", "path": to.to_string_lossy()})).await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn names_and_paths_are_confined() {
        for bad in ["", ".", "..", "a/b", "a\0b"] {
            assert!(plain_name(bad).is_err(), "{bad:?}");
        }
        assert!(plain_name("notes (1).txt").is_ok());
        assert!(resolve("relative").is_err() && resolve("/a/../b").is_err());
        assert_eq!(resolve("~/x").unwrap(), config::home().join("x"));
    }
}
