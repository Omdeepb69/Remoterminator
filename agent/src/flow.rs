//! Decides how much video the network can take right now.
//!
//! The phone acknowledges each frame. From the acknowledgements we learn the base round trip and how long
//! data sits in queues, and keep the amount in flight just below what builds a queue: latency first.
use std::collections::VecDeque;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

struct Sent {
    seq: u32,
    size: usize,
    at: Instant,
    delivered: u64,
}

pub struct State {
    inflight: VecDeque<Sent>,
    bytes: usize,
    delivered: u64,
    min_rtt: Option<(Duration, Instant)>,
    pub rtt: Duration,
    /// Bits per second we aim to stay under.
    pub target: f64,
    pub cap: f64,
    last_cut: Instant,
    last_grow: Instant,
    blocked: Duration,
}

pub struct Flow {
    s: Mutex<State>,
    wake: Condvar,
}

const FLOOR: f64 = 150_000.0;

impl Flow {
    pub fn new(start: f64, cap: f64, now: Instant) -> Self {
        Self {
            s: Mutex::new(State {
                inflight: VecDeque::new(), bytes: 0, delivered: 0, min_rtt: None, rtt: Duration::from_millis(80),
                target: start.clamp(FLOOR, cap), cap, last_cut: now, last_grow: now, blocked: Duration::ZERO,
            }),
            wake: Condvar::new(),
        }
    }
    pub fn set_cap(&self, cap: f64) {
        let mut s = self.s.lock().unwrap();
        s.cap = cap.max(FLOOR);
        s.target = s.target.min(s.cap);
    }
    pub fn sent(&self, seq: u32, size: usize, now: Instant) {
        let mut s = self.s.lock().unwrap();
        let delivered = s.delivered;
        s.bytes += size;
        s.inflight.push_back(Sent { seq, size, at: now, delivered });
    }
    pub fn acked(&self, seq: u32, now: Instant) {
        let mut s = self.s.lock().unwrap();
        while s.inflight.front().is_some_and(|f| f.seq.wrapping_sub(seq) as i32 <= 0) {
            let f = s.inflight.pop_front().unwrap();
            s.bytes -= f.size;
            s.delivered += f.size as u64;
            if f.seq != seq {
                continue;
            }
            let rtt = now.saturating_duration_since(f.at);
            s.rtt = (s.rtt * 7 + rtt) / 8;
            let wire = Duration::from_secs_f64(f.size as f64 * 8.0 / s.target);
            let base = rtt.saturating_sub(wire).max(Duration::from_millis(1));
            // Forget old minima so a move from Wi-Fi to mobile data is learnt within half a minute.
            if s.min_rtt.is_none_or(|(m, at)| base < m || now.duration_since(at) > Duration::from_secs(30)) {
                s.min_rtt = Some((base, now));
            }
            let min = s.min_rtt.unwrap().0;
            let rate = (s.delivered - f.delivered) as f64 * 8.0 / rtt.as_secs_f64().max(0.001);
            let queued = rtt.saturating_sub(min + wire);
            if queued > min.mul_f64(0.6).max(Duration::from_millis(100)) {
                if now.duration_since(s.last_cut) > rtt.max(Duration::from_millis(300)) {
                    s.target = (rate * 0.85).clamp(s.target * 0.5, s.target * 0.95).max(FLOOR);
                    s.last_cut = now;
                }
            } else if rate > s.target * 0.4
                && now.duration_since(s.last_grow) > Duration::from_millis(200)
                && now.duration_since(s.last_cut) > Duration::from_secs(1)
            {
                s.target = (s.target * 1.06).min(s.cap);
                s.last_grow = now;
            }
        }
        self.wake.notify_all();
    }
    fn open(s: &State) -> bool {
        let rtt = s.min_rtt.map(|m| m.0).unwrap_or(Duration::from_millis(80));
        let window = s.target / 8.0 * (rtt.as_secs_f64() + 0.08) + 12_000.0;
        s.inflight.is_empty() || (s.bytes as f64) < window && s.inflight.len() < 16
    }
    /// Wait until another frame may leave. False on timeout.
    pub fn wait(&self, max: Duration) -> bool {
        let t = Instant::now();
        let mut s = self.s.lock().unwrap();
        while !Self::open(&s) {
            let left = max.saturating_sub(t.elapsed());
            if left.is_zero() {
                break;
            }
            s = self.wake.wait_timeout(s, left).unwrap().0;
        }
        s.blocked += t.elapsed();
        Self::open(&s)
    }
    pub fn target(&self) -> f64 {
        self.s.lock().unwrap().target
    }
    /// (target bits/s, smoothed round trip, time spent waiting since the last call)
    pub fn read(&self) -> (f64, Duration, Duration) {
        let mut s = self.s.lock().unwrap();
        (s.target, s.rtt, std::mem::take(&mut s.blocked))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// A link of `bps` with 60 ms round trip and an unlimited queue, fed at the pace the controller allows.
    fn simulate(bps: impl Fn(f64) -> f64, start: f64, secs: f64) -> (f64, f64) {
        let t0 = Instant::now();
        let at = |t: f64| t0 + Duration::from_secs_f64(t);
        let f = Flow::new(start, 40e6, t0);
        let (mut t, mut link_free, mut seq, mut worst) = (0.0f64, 0.0f64, 0u32, 0.0f64);
        let mut acks: VecDeque<(f64, u32, f64)> = VecDeque::new();
        while t < secs {
            while acks.front().is_some_and(|a| a.0 <= t) {
                let (when, s, sent) = acks.pop_front().unwrap();
                f.acked(s, at(when));
                if t > secs / 2.0 {
                    worst = worst.max(when - sent);
                }
            }
            let (open, target) = { let s = f.s.lock().unwrap(); (Flow::open(&s), s.target) };
            if open {
                let size = (target / 8.0 / 30.0) as usize;
                f.sent(seq, size, at(t));
                link_free = link_free.max(t) + size as f64 * 8.0 / bps(t);
                acks.push_back((link_free + 0.06, seq, t));
                seq += 1;
            }
            t += 1.0 / 30.0;
        }
        let r = (f.read().0, worst);
        r
    }
    #[test]
    fn finds_the_capacity_without_building_a_queue() {
        let (target, worst) = simulate(|_| 5e6, 1e6, 30.0);
        assert!((2.5e6..8e6).contains(&target), "target {target}");
        assert!(worst < 0.45, "worst delay {worst}");
    }
    #[test]
    fn backs_off_when_the_network_collapses() {
        let (target, _) = simulate(|t| if t < 10.0 { 10e6 } else { 5e5 }, 5e6, 30.0);
        assert!(target < 1.2e6, "target {target}");
    }
}
