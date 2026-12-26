//! Screen to H.264.
//!
//! Capture and encoding are separate pipelines joined by a mailbox that only ever holds the newest
//! picture. When the network is slow, pictures are skipped before encoding, so what does get sent is
//! current, and the final state of the screen always arrives.
use crate::flow::Flow;
use anyhow::{anyhow, Context, Result};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app::{AppSink, AppSrc};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::Sender;

#[derive(Clone, PartialEq, Debug)]
pub struct Settings {
    /// Longest side sent, 0 = adapt to the network.
    pub max_width: u32,
    pub fps: u32,
    pub cap_kbps: u32,
    /// "auto", "sharp" (favour detail) or "smooth" (favour motion).
    pub mode: String,
}

pub enum Out {
    Video { key: bool, seq: u32, w: u32, h: u32, data: gst::Buffer },
    Audio(gst::Buffer),
    Stats { kbps: u32, target: u32, fps: u32, w: u32, h: u32, encoder: &'static str, rtt: u32 },
    Ended(String),
}

pub struct Video {
    pub flow: Flow,
    settings: Mutex<Settings>,
    stop: AtomicBool,
    refresh: AtomicBool,
}

impl Video {
    pub fn start(node: u32, s: Settings, hint_kbps: u32, encoder: String, tx: Sender<Out>) -> Arc<Self> {
        let cap = if s.cap_kbps == 0 { 25e6 } else { s.cap_kbps as f64 * 1000.0 };
        let v = Arc::new(Self {
            flow: Flow::new(if hint_kbps == 0 { 2.5e6 } else { hint_kbps as f64 * 1000.0 }, cap, Instant::now()),
            settings: Mutex::new(s),
            stop: false.into(),
            refresh: false.into(),
        });
        let me = v.clone();
        std::thread::Builder::new().name("video".into()).spawn(move || {
            if let Err(e) = me.run(node, &encoder, &tx) {
                let _ = tx.blocking_send(Out::Ended(format!("{e:#}")));
            }
        }).expect("thread");
        v
    }
    pub fn configure(&self, s: Settings) {
        self.flow.set_cap(if s.cap_kbps == 0 { 25e6 } else { s.cap_kbps as f64 * 1000.0 });
        *self.settings.lock().unwrap() = s;
    }
    /// The phone lost its decoder state and needs a complete picture.
    pub fn refresh(&self) {
        self.refresh.store(true, Ordering::Relaxed);
    }
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    fn run(&self, node: u32, prefer: &str, tx: &Sender<Out>) -> Result<()> {
        let cap = launch(&format!(
            "pipewiresrc path={node} do-timestamp=true always-copy=true ! video/x-raw,format=BGRx,max-framerate=60/1 ! appsink name=out max-buffers=1 drop=true sync=false"
        ))?;
        let raw = cap.sink("out")?;
        let mut enc: Option<Encoder> = None;
        let mut hw_ok = prefer != "software";
        let mut last: Option<gst::Sample> = None;
        let (mut dirty, mut refined) = (false, 0u32);
        let (mut seq, mut due, mut changed) = (0u32, Instant::now(), Instant::now());
        let (mut tick, mut bytes, mut frames) = (Instant::now(), 0usize, 0u32);
        let mut pick = Picker::default();
        while !self.stop.load(Ordering::Relaxed) {
            if let Some(e) = cap.error() {
                return Err(e.context("screen capture stopped"));
            }
            let set = self.settings.lock().unwrap().clone();
            if tick.elapsed() >= Duration::from_secs(1) {
                let (target, rtt, blocked) = self.flow.read();
                let kbps = (bytes as f64 * 8.0 / tick.elapsed().as_secs_f64() / 1000.0) as u32;
                pick.tick(blocked.as_secs_f64() / tick.elapsed().as_secs_f64(), kbps as f64 * 1000.0 / target, frames);
                if let Some(e) = &enc {
                    let _ = tx.try_send(Out::Stats { kbps, target: (target / 1000.0) as u32, fps: frames, w: e.plan.w, h: e.plan.h, encoder: e.plan.kind(), rtt: rtt.as_millis() as u32 });
                }
                (tick, bytes, frames) = (Instant::now(), 0, 0);
            }
            if !self.flow.wait(Duration::from_millis(100)) {
                continue;
            }
            let wait = due.saturating_duration_since(Instant::now());
            if !wait.is_zero() {
                std::thread::sleep(wait);
            }
            if let Some(s) = raw.try_pull_sample(gst::ClockTime::from_mseconds(if dirty { 0 } else { 40 })) {
                // Metadata-only buffers (cursor moves) carry no picture.
                if s.buffer().is_some_and(|b| b.size() > 0 && !b.flags().contains(gst::BufferFlags::CORRUPTED)) {
                    (last, dirty, refined, changed) = (Some(s), true, 0, Instant::now());
                }
            }
            let Some(sample) = &last else { continue };
            let refresh = self.refresh.swap(false, Ordering::Relaxed);
            // Once the screen rests, spend a few more frames making it crisp.
            let polish = !dirty && refined < 4 && enc.as_ref().is_some_and(|e| !e.plan.hw || e.plan.qp > 24) && changed.elapsed() > Duration::from_millis(250 + 200 * refined as u64);
            if !(dirty || refresh || polish) {
                continue;
            }
            let (sw, sh) = size_of(sample)?;
            let target = self.flow.target();
            let mut plan = pick.plan(sw, sh, target, &set, hw_ok);
            if polish && plan.hw {
                if changed.elapsed() < Duration::from_millis(1200) || target < 4e6 {
                    continue;
                }
                pick.relax();
                plan = pick.plan(sw, sh, target, &set, hw_ok);
                refined = 4;
            } else if polish {
                refined += 1;
            }
            if refresh || enc.as_ref().is_none_or(|e| !e.fits(&plan, sw, sh)) {
                enc = None;
                enc = match Encoder::new(&plan, sw, sh) {
                    Ok(e) => Some(e),
                    Err(e) if plan.hw => {
                        eprintln!("hardware encoder unavailable, using software: {e:#}");
                        hw_ok = false;
                        continue;
                    }
                    Err(e) => return Err(e),
                };
            }
            let e = enc.as_mut().unwrap();
            let out = match e.encode(sample, &plan) {
                Ok(o) => o,
                Err(err) if plan.hw => {
                    eprintln!("hardware encoder failed, using software: {err:#}");
                    (hw_ok, enc) = (false, None);
                    continue;
                }
                Err(err) => return Err(err),
            };
            dirty = false;
            for data in out {
                let key = !data.flags().contains(gst::BufferFlags::DELTA_UNIT);
                self.flow.sent(seq, data.size(), Instant::now());
                bytes += data.size();
                frames += 1;
                let v = Out::Video { key, seq, w: e.plan.w, h: e.plan.h, data };
                if tx.blocking_send(v).is_err() {
                    return Ok(());
                }
                seq = seq.wrapping_add(1);
            }
            due = Instant::now().max(due) + Duration::from_secs_f64(0.92 / set.fps.clamp(1, 60) as f64);
        }
        Ok(())
    }
}

fn size_of(s: &gst::Sample) -> Result<(u32, u32)> {
    let c = s.caps().context("no caps")?.structure(0).context("no caps")?;
    Ok((c.get::<i32>("width")? as u32, c.get::<i32>("height")? as u32))
}

#[derive(Clone, PartialEq, Debug)]
struct Plan {
    w: u32,
    h: u32,
    hw: bool,
    qp: u32,
    kbps: u32,
    fps: u32,
}
impl Plan {
    fn kind(&self) -> &'static str {
        if self.hw { "hardware" } else { "software" }
    }
}

/// Chooses size, encoder and quality. The hardware encoder here offers constant quality only, and every
/// quality change costs a full picture, so it moves in rare, large steps. Thin links get the software
/// encoder, which can hold a bitrate exactly; at those rates it is cheap.
#[derive(Default)]
struct Picker {
    step: i32,
    calm: u32,
    size: Option<(usize, Instant)>,
    hw: Option<(bool, Instant)>,
}
const WIDTHS: [(u32, f64); 5] = [(1920, 5.0e6), (1600, 2.6e6), (1280, 1.1e6), (960, 0.45e6), (720, 0.0)];

impl Picker {
    fn tick(&mut self, blocked: f64, used: f64, frames: u32) {
        if blocked > 0.35 && frames > 2 {
            self.step = (self.step + 1).min(4);
            self.calm = 0;
        } else if blocked < 0.05 && used < 0.5 {
            self.calm += 1;
            if self.calm >= 6 {
                self.relax();
            }
        }
    }
    fn relax(&mut self) {
        self.step = (self.step - 1).max(-1);
        self.calm = 0;
    }
    fn plan(&mut self, sw: u32, sh: u32, target: f64, s: &Settings, hw_ok: bool) -> Plan {
        let bias = match s.mode.as_str() { "sharp" => 0.5, "smooth" => 1.8, _ => 1.0 };
        let fit = WIDTHS.iter().position(|(_, need)| target >= need * bias).unwrap_or(WIDTHS.len() - 1);
        let old = self.size.unwrap_or((fit, Instant::now()));
        let i = match fit.cmp(&old.0) {
            // Shrink soon, grow only once the better network has proved itself.
            std::cmp::Ordering::Greater if old.1.elapsed() > Duration::from_secs(2) => fit,
            std::cmp::Ordering::Less if old.1.elapsed() > Duration::from_secs(8) => fit,
            _ => old.0,
        };
        if i != old.0 || self.size.is_none() {
            self.size = Some((i, Instant::now()));
        }
        let long = if s.max_width > 0 { s.max_width } else { WIDTHS[i].0 }.min(sw.max(sh)).max(320);
        let scale = long as f64 / sw.max(sh) as f64;
        let even = |v: u32| (((v as f64 * scale) / 2.0).round() as u32 * 2).max(16);

        let was = self.hw.unwrap_or((target > 3.5e6, Instant::now()));
        let want = if was.0 { target > 2.2e6 } else { target > 4.0e6 };
        let hw = if want != was.0 && was.1.elapsed() > Duration::from_secs(4) { want } else { was.0 };
        if hw != was.0 || self.hw.is_none() {
            self.hw = Some((hw, Instant::now()));
        }
        let base: i32 = match s.mode.as_str() { "sharp" => 22, "smooth" => 28, _ => 25 };
        Plan {
            w: even(sw), h: even(sh), hw: hw && hw_ok,
            qp: (base + self.step * 3).clamp(18, 40) as u32,
            kbps: ((target * 0.85 / 1000.0) as u32).max(100),
            fps: s.fps.clamp(1, 60),
        }
    }
}

struct Pipe(gst::Pipeline);
impl Pipe {
    fn sink(&self, n: &str) -> Result<AppSink> {
        self.0.by_name(n).and_then(|e| e.downcast().ok()).context("no sink")
    }
    fn error(&self) -> Option<anyhow::Error> {
        let m = self.0.bus()?.pop_filtered(&[gst::MessageType::Error, gst::MessageType::Eos])?;
        Some(match m.view() {
            gst::MessageView::Error(e) => anyhow!("{}", e.error()),
            _ => anyhow!("stream ended"),
        })
    }
}
impl Drop for Pipe {
    fn drop(&mut self) {
        let _ = self.0.set_state(gst::State::Null);
    }
}
fn launch(d: &str) -> Result<Pipe> {
    let p = gst::parse::launch(d)?.downcast::<gst::Pipeline>().map_err(|_| anyhow!("not a pipeline"))?;
    let p = Pipe(p);
    p.0.set_state(gst::State::Playing).map_err(|e| p.error().unwrap_or(e.into()))?;
    Ok(p)
}

struct Encoder {
    pipe: Pipe,
    src: AppSrc,
    sink: AppSink,
    el: gst::Element,
    plan: Plan,
    from: (u32, u32),
    n: u64,
}

impl Encoder {
    fn new(p: &Plan, sw: u32, sh: u32) -> Result<Self> {
        let input = format!("appsrc name=in is-live=true format=time max-buffers=1 caps=video/x-raw,format=BGRx,width={sw},height={sh},framerate={}/1", p.fps);
        let tail = "h264parse config-interval=-1 ! video/x-h264,stream-format=byte-stream,alignment=au ! appsink name=out sync=false";
        let desc = if p.hw {
            format!("{input} ! vapostproc ! video/x-raw(memory:VAMemory),format=NV12,width={},height={} ! vah264lpenc name=enc rate-control=cqp key-int-max=1024 ref-frames=1 b-frames=0 target-usage=6 qpi={} qpp={} ! {tail}", p.w, p.h, p.qp, p.qp)
        } else {
            format!("{input} ! videoconvertscale method=bilinear n-threads=2 ! video/x-raw,format=NV12,width={},height={} ! x264enc name=enc tune=zerolatency speed-preset=superfast threads=3 key-int-max=3000 bitrate={} vbv-buf-capacity=350 ! video/x-h264,profile=main ! {tail}", p.w, p.h, p.kbps)
        };
        let pipe = launch(&desc)?;
        let get = |n: &str| pipe.0.by_name(n).context("missing element");
        let (src, el, sink) = (get("in")?.downcast::<AppSrc>().map_err(|_| anyhow!("appsrc"))?, get("enc")?, pipe.sink("out")?);
        Ok(Self { src, sink, el, plan: p.clone(), from: (sw, sh), n: 0, pipe })
    }
    fn fits(&self, p: &Plan, sw: u32, sh: u32) -> bool {
        self.from == (sw, sh) && (self.plan.w, self.plan.h, self.plan.hw, self.plan.fps) == (p.w, p.h, p.hw, p.fps)
    }
    fn encode(&mut self, s: &gst::Sample, p: &Plan) -> Result<Vec<gst::Buffer>> {
        if p.hw && p.qp != self.plan.qp {
            self.el.set_property("qpi", p.qp);
            self.el.set_property("qpp", p.qp);
        } else if !p.hw && p.kbps.abs_diff(self.plan.kbps) * 12 > self.plan.kbps {
            self.el.set_property("bitrate", p.kbps);
        } else {
            // Not applied, so keep comparing with what the encoder really uses.
            return self.push(s, false, p);
        }
        self.push(s, true, p)
    }
    fn push(&mut self, s: &gst::Sample, applied: bool, p: &Plan) -> Result<Vec<gst::Buffer>> {
        if applied {
            self.plan = p.clone();
        }
        let mut b = s.buffer().context("empty sample")?.copy();
        let dur = 1_000_000_000 / self.plan.fps as u64;
        {
            let m = b.make_mut();
            m.set_pts(gst::ClockTime::from_nseconds(self.n * dur));
            m.set_dts(None);
            m.set_duration(gst::ClockTime::from_nseconds(dur));
        }
        self.n += 1;
        self.src.push_buffer(b).map_err(|e| self.pipe.error().unwrap_or(anyhow!("encoder refused a frame: {e}")))?;
        let mut out = vec![];
        let first = self.sink.try_pull_sample(gst::ClockTime::from_mseconds(1500));
        let first = first.ok_or_else(|| self.pipe.error().unwrap_or(anyhow!("encoder produced nothing")))?;
        out.extend(first.buffer_owned());
        while let Some(s) = self.sink.try_pull_sample(gst::ClockTime::ZERO) {
            out.extend(s.buffer_owned());
        }
        Ok(out)
    }
}

/// What the laptop is playing, as Opus.
pub struct Audio(#[allow(dead_code)] Pipe);
impl Audio {
    pub fn start(tx: Sender<Out>) -> Result<Self> {
        let p = launch("pulsesrc device=@DEFAULT_MONITOR@ client-name=Remoterminator buffer-time=60000 latency-time=20000 ! audio/x-raw,rate=48000,channels=2 ! audioconvert ! audioresample ! opusenc bitrate=64000 frame-size=20 audio-type=restricted-lowdelay dtx=true ! appsink name=out sync=false max-buffers=8 drop=true")?;
        p.sink("out")?.set_callbacks(
            gstreamer_app::AppSinkCallbacks::builder()
                .new_sample(move |s| {
                    if let Some(b) = s.pull_sample().ok().and_then(|s| s.buffer_owned()) {
                        let _ = tx.try_send(Out::Audio(b)); // late audio is worse than missing audio
                    }
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
        Ok(Self(p))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn picture(w: i32, h: i32, shade: u8) -> gst::Sample {
        let caps = gst::Caps::builder("video/x-raw").field("format", "BGRx").field("width", w).field("height", h).field("framerate", gst::Fraction::new(30, 1)).build();
        let data: Vec<u8> = (0..(w * h * 4) as usize).map(|i| (i / 97) as u8 ^ shade).collect();
        gst::Sample::builder().buffer(&gst::Buffer::from_slice(data)).caps(&caps).build()
    }
    #[test]
    fn every_frame_comes_out_immediately() {
        gst::init().unwrap();
        for hw in [false, true] {
            let p = Plan { w: 1280, h: 720, hw, qp: 28, kbps: 1500, fps: 30 };
            let mut e = match Encoder::new(&p, 1920, 1080) {
                Ok(e) => e,
                Err(e) if hw => { eprintln!("skipped, no hardware encoder: {e:#}"); continue }
                Err(e) => panic!("{e:#}"),
            };
            for i in 0..12 {
                let out = e.encode(&picture(1920, 1080, i), &p).unwrap();
                assert_eq!(out.len(), 1, "hw={hw} frame {i}");
                assert_eq!(!out[0].flags().contains(gst::BufferFlags::DELTA_UNIT), i == 0, "hw={hw} frame {i}");
            }
        }
    }
    #[test]
    fn plans_follow_the_network() {
        let s = Settings { max_width: 0, fps: 30, cap_kbps: 0, mode: "auto".into() };
        let slow = Picker::default().plan(1920, 1080, 4e5, &s, true);
        let fast = Picker::default().plan(1920, 1080, 2e7, &s, true);
        assert_eq!((slow.w, slow.h, slow.hw), (720, 406, false));
        assert_eq!((fast.w, fast.h, fast.hw), (1920, 1080, true));
        assert!(!Picker::default().plan(1920, 1080, 2e7, &s, false).hw);
    }
}
