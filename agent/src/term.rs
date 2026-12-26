//! Persistent terminals.
//!
//! The terminal emulator lives here, next to the shell. The phone receives only rows that changed, at a
//! bounded rate, so a flood of output cannot clog a slow link and reconnecting repaints instantly.
use crate::{app::App, config, net::Tls, wire};
use anyhow::{bail, Context, Result};
use portable_pty::{native_pty_system, CommandBuilder, MasterPty, PtySize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::watch;

const SCROLLBACK: usize = 4000;

#[derive(Default)]
struct Hooks {
    title: Option<String>,
    replies: Vec<u8>,
    bells: u64,
}
impl vt100::Callbacks for Hooks {
    fn set_window_title(&mut self, _: &mut vt100::Screen, t: &[u8]) {
        self.title = Some(String::from_utf8_lossy(t).chars().take(120).collect());
    }
    fn audible_bell(&mut self, _: &mut vt100::Screen) {
        self.bells += 1;
    }
    fn unhandled_csi(&mut self, s: &mut vt100::Screen, i1: Option<u8>, _: Option<u8>, p: &[&[u16]], c: char) {
        // Programs block or misdraw when these queries go unanswered.
        let first = p.first().and_then(|x| x.first()).copied().unwrap_or(0);
        match (i1, c, first) {
            (None, 'n', 6) => {
                let (r, col) = s.cursor_position();
                self.replies.extend(format!("\x1b[{};{}R", r + 1, col + 1).bytes());
            }
            (None, 'n', 5) => self.replies.extend(b"\x1b[0n"),
            (None, 'c', 0) => self.replies.extend(b"\x1b[?62;22c"),
            (Some(b'>'), 'c', 0) => self.replies.extend(b"\x1b[>0;10;1c"),
            _ => {}
        }
    }
}

pub struct Term {
    pub id: u64,
    pub created: u64,
    label: String,
    parser: Mutex<vt100::Parser<Hooks>>,
    writer: Mutex<Box<dyn Write + Send>>,
    master: Mutex<Box<dyn MasterPty + Send>>,
    pid: Option<u32>,
    changed: watch::Sender<u64>,
    exit: Mutex<Option<i32>>,
}

impl Term {
    fn title(&self) -> String {
        let t = self.parser.lock().unwrap().callbacks().title.clone().filter(|t| !t.is_empty());
        if self.label.is_empty() { t.unwrap_or_else(|| "Shell".into()) } else { self.label.clone() }
    }
    /// What runs in the foreground, e.g. "vim" while the shell waits.
    fn foreground(&self) -> String {
        let pg = self.master.lock().unwrap().process_group_leader();
        pg.and_then(|p| std::fs::read_to_string(format!("/proc/{p}/comm")).ok()).map(|s| s.trim().into()).unwrap_or_default()
    }
    fn info(&self) -> Value {
        json!({"id": self.id, "title": self.title(), "running": self.foreground(), "created": self.created, "exit": *self.exit.lock().unwrap()})
    }
    fn input(&self, b: &[u8]) -> Result<()> {
        let mut w = self.writer.lock().unwrap();
        w.write_all(b)?;
        Ok(w.flush()?)
    }
    fn resize(&self, cols: u16, rows: u16) {
        let (cols, rows) = (cols.clamp(10, 400), rows.clamp(3, 200));
        let mut p = self.parser.lock().unwrap();
        if p.screen().size() != (rows, cols) {
            p.screen_mut().set_size(rows, cols);
            let _ = self.master.lock().unwrap().resize(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 });
            self.changed.send_modify(|v| *v += 1);
        }
    }
}

#[derive(Default)]
pub struct Terminals(Mutex<BTreeMap<u64, Arc<Term>>>);

impl Terminals {
    pub fn list(&self) -> Vec<Value> {
        self.0.lock().unwrap().values().map(|t| t.info()).collect()
    }
    fn get(&self, id: u64) -> Option<Arc<Term>> {
        self.0.lock().unwrap().get(&id).cloned()
    }
    pub fn close(&self, id: u64) -> Result<()> {
        let t = self.0.lock().unwrap().remove(&id).context("no such terminal")?;
        if let (Some(pid), None) = (t.pid, *t.exit.lock().unwrap()) {
            unsafe { libc::kill(-(pid as i32), libc::SIGHUP) };
        }
        t.changed.send_modify(|v| *v += 1);
        Ok(())
    }
    /// `command` empty opens a login shell. Otherwise it runs in an interactive shell, so the user's own
    /// PATH and aliases apply, and the shell stays open afterwards.
    pub fn open(app: &Arc<App>, cwd: &str, command: &str, label: &str, cols: u16, rows: u16) -> Result<Arc<Term>> {
        let (cols, rows) = (cols.clamp(10, 400), rows.clamp(3, 200));
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/bash".into());
        let pair = native_pty_system().openpty(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 })?;
        let mut cmd = CommandBuilder::new(&shell);
        if command.is_empty() {
            cmd.arg("-l");
        } else {
            cmd.args(["-ic", &format!("{command}\nexec \"$SHELL\" -i")]);
        }
        let dir = if cwd.is_empty() { config::home() } else { cwd.into() };
        cmd.cwd(if dir.is_dir() { dir } else { config::home() });
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        for k in ["NOTIFY_SOCKET", "INVOCATION_ID", "JOURNAL_STREAM", "WATCHDOG_USEC", "WATCHDOG_PID"] {
            cmd.env_remove(k);
        }
        let mut child = pair.slave.spawn_command(cmd)?;
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader()?;
        let term = Arc::new(Term {
            id: app.next_id(),
            created: config::now(),
            label: label.chars().take(60).collect(),
            parser: Mutex::new(vt100::Parser::new_with_callbacks(rows, cols, SCROLLBACK, Hooks::default())),
            writer: Mutex::new(pair.master.take_writer()?),
            pid: child.process_id(),
            master: Mutex::new(pair.master),
            changed: watch::channel(0).0,
            exit: Mutex::new(None),
        });
        app.terms.0.lock().unwrap().insert(term.id, term.clone());
        let (t, app2) = (term.clone(), app.clone());
        std::thread::Builder::new().name(format!("term-{}", term.id)).spawn(move || {
            let mut buf = [0u8; 16384];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 {
                    break;
                }
                let replies = {
                    let mut p = t.parser.lock().unwrap();
                    // A bug in the emulator must not take the agent down.
                    let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| p.process(&buf[..n])));
                    if ok.is_err() {
                        let (r, c) = p.screen().size();
                        *p = vt100::Parser::new_with_callbacks(r, c, SCROLLBACK, Hooks::default());
                    }
                    std::mem::take(&mut p.callbacks_mut().replies)
                };
                if !replies.is_empty() {
                    let _ = t.input(&replies);
                }
                t.changed.send_modify(|v| *v += 1);
            }
            let code = child.wait().map(|s| s.exit_code() as i32).unwrap_or(-1);
            *t.exit.lock().unwrap() = Some(code);
            t.changed.send_modify(|v| *v += 1);
            app2.emit(json!({"ev": "terminals"}));
        })?;
        app.emit(json!({"ev": "terminals"}));
        Ok(term)
    }
}

fn color(c: vt100::Color) -> i64 {
    match c {
        vt100::Color::Default => -1,
        vt100::Color::Idx(i) => i as i64,
        vt100::Color::Rgb(r, g, b) => 0x1000000 | (r as i64) << 16 | (g as i64) << 8 | b as i64,
    }
}

/// A row as runs of [column, text, fg, bg, attributes]. Wide characters always start their own run.
/// Attributes: 1 bold, 2 dim, 4 italic, 8 underline, 16 inverse, 32 wide.
fn encode_row(s: &vt100::Screen, row: u16, cols: u16) -> Value {
    let mut runs: Vec<(u16, String, i64, i64, u8)> = vec![];
    for col in 0..cols {
        let Some(c) = s.cell(row, col) else { break };
        if c.is_wide_continuation() {
            continue;
        }
        let a = c.bold() as u8 | (c.dim() as u8) << 1 | (c.italic() as u8) << 2 | (c.underline() as u8) << 3 | (c.inverse() as u8) << 4 | (c.is_wide() as u8) << 5;
        let (f, b) = (color(c.fgcolor()), color(c.bgcolor()));
        let t = if c.has_contents() { c.contents() } else { " " };
        match runs.last_mut() {
            // Combining marks would shift later cells, so such cells stand alone too.
            Some(r) if (r.2, r.3, r.4) == (f, b, a) && a & 32 == 0 && t.chars().count() == 1 && r.1.is_char_boundary(r.1.len()) => r.1.push_str(t),
            _ => runs.push((col, t.into(), f, b, a)),
        }
    }
    while let Some(r) = runs.last_mut() {
        if r.3 != -1 || r.4 & (8 | 16) != 0 {
            break;
        }
        let keep = r.1.trim_end_matches(' ').len();
        r.1.truncate(keep);
        if keep > 0 {
            break;
        }
        runs.pop();
    }
    json!(runs)
}

fn snapshot(p: &mut vt100::Parser<Hooks>, back: usize) -> (Vec<Value>, Value) {
    let s = p.screen_mut();
    s.set_scrollback(back);
    let real = s.scrollback();
    let (rows, cols) = s.size();
    let out = (0..rows).map(|r| encode_row(s, r, cols)).collect();
    s.set_scrollback(usize::MAX);
    let depth = s.scrollback();
    s.set_scrollback(0);
    let (cr, cc) = s.cursor_position();
    // Programs that track the mouse scroll by its wheel: 0 not wanted, 1 the current encoding, 2 the original one.
    let mouse = match (s.mouse_protocol_mode(), s.mouse_protocol_encoding()) {
        (vt100::MouseProtocolMode::None, _) => 0,
        (_, vt100::MouseProtocolEncoding::Sgr) => 1,
        _ => 2,
    };
    let meta = json!({"rows": rows, "cols": cols, "cur": [cr, cc], "show": !s.hide_cursor() && real == 0, "alt": s.alternate_screen(),
        "app": s.application_cursor(), "mouse": mouse, "back": real, "depth": depth, "bell": p.callbacks().bells});
    (out, meta)
}

pub async fn run(app: Arc<App>, mut s: Tls, req: Value) -> Result<()> {
    let n = |k: &str, d: u64| req[k].as_u64().unwrap_or(d) as u16;
    let t = |k: &str| req[k].as_str().unwrap_or("");
    let (cols, rows) = (n("cols", 80), n("rows", 24));
    let found = match req["term"].as_u64() {
        Some(id) => app.terms.get(id).context("That terminal is gone"),
        None => Terminals::open(&app, t("cwd"), t("command"), t("label"), cols, rows),
    };
    let term = match found {
        Ok(t) => t,
        Err(e) => return wire::send(&mut s, &json!({"t": "err", "code": "gone", "message": e.to_string()})).await,
    };
    term.resize(cols, rows);
    wire::send(&mut s, &json!({"t": "ok", "term": term.id})).await?;

    let (mut r, mut w) = tokio::io::split(s);
    let (view_tx, mut view) = watch::channel(0usize);
    let (ping_tx, mut ping) = watch::channel(());
    let mut changed = term.changed.subscribe();
    let t2 = term.clone();
    let reader = async move {
        loop {
            let (k, b) = wire::read(&mut r, wire::MAX_FRAME).await?;
            match k {
                wire::TERM_INPUT => {
                    view_tx.send_if_modified(|v| std::mem::replace(v, 0) != 0);
                    let b = zeroize::Zeroizing::new(b); // may be a sudo password
                    let t3 = t2.clone();
                    tokio::task::spawn_blocking(move || t3.input(&b)).await??;
                }
                wire::JSON => {
                    let v: Value = serde_json::from_slice(&b)?;
                    match v["t"].as_str() {
                        Some("size") => t2.resize(v["cols"].as_u64().unwrap_or(80) as u16, v["rows"].as_u64().unwrap_or(24) as u16),
                        Some("view") => {
                            view_tx.send_replace(v["back"].as_u64().unwrap_or(0) as usize);
                        }
                        // Lets the phone tell "nothing to show" from "connection is dead".
                        Some("ping") => { ping_tx.send_replace(()); }
                        Some("paste") => {
                            let text = v["text"].as_str().unwrap_or("").replace("\r\n", "\r").replace('\n', "\r");
                            let wrap = t2.parser.lock().unwrap().screen().bracketed_paste();
                            // An embedded end marker would let pasted text escape the paste.
                            let text = text.replace("\x1b[201~", "");
                            let out = if wrap { format!("\x1b[200~{text}\x1b[201~") } else { text };
                            let t3 = t2.clone();
                            tokio::task::spawn_blocking(move || t3.input(out.as_bytes())).await??;
                        }
                        _ => {}
                    }
                }
                _ => bail!("unexpected frame"),
            }
        }
        #[allow(unreachable_code)]
        Ok::<(), anyhow::Error>(())
    };
    let writer = async {
        let mut sent: Vec<Value> = vec![];
        let mut last = Value::Null;
        loop {
            changed.borrow_and_update();
            let back = *view.borrow_and_update();
            let (rows, mut meta) = snapshot(&mut term.parser.lock().unwrap(), back);
            let exit = *term.exit.lock().unwrap();
            let full = rows.len() != sent.len();
            let diff: Vec<Value> = rows.iter().enumerate().filter(|(i, r)| full || sent[*i] != **r).map(|(i, r)| json!([i, r])).collect();
            meta["exit"] = json!(exit);
            meta["title"] = json!(term.title());
            if !diff.is_empty() || meta != last {
                last = meta.clone();
                meta["t"] = json!("screen");
                meta["lines"] = json!(diff);
                wire::send(&mut w, &meta).await?;
                sent = rows;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
            tokio::select! {
                r = changed.changed() => { r?; }
                r = view.changed() => { r?; }
                r = ping.changed() => { r?; wire::send(&mut w, &json!({"t": "beat"})).await? }
                _ = tokio::time::sleep(Duration::from_secs(15)) => wire::send(&mut w, &json!({"t": "beat"})).await?,
            }
        }
        #[allow(unreachable_code)]
        Ok::<(), anyhow::Error>(())
    };
    tokio::select! { r = reader => r, r = writer => r }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn parser(input: &[u8]) -> vt100::Parser<Hooks> {
        let mut p = vt100::Parser::new_with_callbacks(4, 20, 100, Hooks::default());
        p.process(input);
        p
    }
    #[test]
    fn rows_become_runs() {
        let (rows, meta) = snapshot(&mut parser("ab\x1b[31mcd\x1b[0m\r\n日x".as_bytes()), 0);
        assert_eq!(rows[0], json!([[0, "ab", -1, -1, 0], [2, "cd", 1, -1, 0]]));
        assert_eq!(rows[1], json!([[0, "日", -1, -1, 32], [2, "x", -1, -1, 0]]));
        assert_eq!(meta["cur"], json!([1, 3]));
    }
    #[test]
    fn scrollback_is_readable_beyond_one_screen() {
        let text: String = (0..50).map(|i| format!("line{i}\r\n")).collect();
        let mut p = parser(text.as_bytes());
        let (rows, meta) = snapshot(&mut p, 40);
        assert_eq!((meta["back"].as_u64(), meta["depth"].as_u64()), (Some(40), Some(47)));
        assert_eq!(rows[0][0][1], "line7");
        assert_eq!(snapshot(&mut p, 0).0[0][0][1], "line47");
    }
    #[test]
    fn says_when_a_program_wants_the_wheel() {
        let mouse = |b: &[u8]| snapshot(&mut parser(b), 0).1["mouse"].as_u64().unwrap();
        assert_eq!(mouse(b"\x1b[?1049h"), 0);
        assert_eq!(mouse(b"\x1b[?1049h\x1b[?1000h\x1b[?1006h"), 1);
        assert_eq!(mouse(b"\x1b[?1000h"), 2);
        assert_eq!(mouse(b"\x1b[?1000h\x1b[?1006h\x1b[?1000l"), 0);
    }
    #[test]
    fn answers_cursor_queries() {
        let p = parser(b"hi\x1b[6n");
        assert_eq!(p.callbacks().replies, b"\x1b[1;3R");
    }
}
