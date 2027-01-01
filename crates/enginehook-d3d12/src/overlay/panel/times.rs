//! The frames' times: the present thread writes each into a ring (two plain
//! stores), the panel's worker takes them out four times a second and keeps
//! the last minute.
//!
//! A frame is one the game drew. A picture frame generation made is none: the
//! frame after it carries a mark, and the time runs from frame to frame.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use super::figures::Frames;

/// Frames the ring holds between two visits of the worker.
const RING: usize = 4096;
/// What the frame rate is taken over.
const RATE_MS: f32 = 1_000.0;
/// What the graph shows.
pub const GRAPH_MS: f32 = 10_000.0;
/// What the lows and the longest frame are taken over.
const MINUTE_MS: f32 = 60_000.0;

/// One writer (the lane's lock is held), one reader. A negative time: a made
/// picture was shown before the frame.
pub struct Ring {
    times: [AtomicU32; RING],
    written: AtomicU64,
}

impl Ring {
    pub const fn new() -> Self {
        Ring { times: [const { AtomicU32::new(0) }; RING], written: AtomicU64::new(0) }
    }

    #[inline]
    pub fn push(&self, frame: Frame) {
        let n = self.written.load(Ordering::Relaxed);
        let word = if frame.made { -frame.ms } else { frame.ms };
        self.times[n as usize % RING].store(word.to_bits(), Ordering::Relaxed);
        self.written.store(n + 1, Ordering::Release);
    }
}

/// One frame of the game's, as shown.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Frame {
    /// Since the frame before it.
    pub ms: f32,
    /// Frame generation showed a picture between the two.
    pub made: bool,
}

/// The worker's side.
#[derive(Default)]
pub struct Minute {
    read: u64,
    frames: VecDeque<Frame>,
    sum: f32,
    scratch: Vec<f32>,
}

impl Minute {
    /// Starts anew with the frames from here on.
    pub fn restart(&mut self, ring: &Ring) {
        self.read = ring.written.load(Ordering::Acquire);
        self.frames.clear();
        self.sum = 0.0;
    }

    pub fn take(&mut self, ring: &Ring) {
        let written = ring.written.load(Ordering::Acquire);
        // Frames the ring no longer holds are lost, never read as others.
        self.read = self.read.max(written.saturating_sub(RING as u64 / 2));
        while self.read < written {
            let word = f32::from_bits(ring.times[self.read as usize % RING].load(Ordering::Relaxed));
            self.add(Frame { ms: word.abs(), made: word.is_sign_negative() });
            self.read += 1;
        }
    }

    pub fn add(&mut self, frame: Frame) {
        self.frames.push_back(frame);
        while self.frames.len() > 1 && self.frames.front().is_some_and(|first| self.sum + frame.ms - first.ms >= MINUTE_MS) {
            self.sum -= self.frames.pop_front().map_or(0.0, |first| first.ms);
        }
        self.sum += frame.ms;
    }

    /// The mean of the last second's frames, the pictures shown in it, and the
    /// graph in `slices` slices: what changes at every picture.
    pub fn now(&self, out: &mut Frames, slices: usize) {
        let (mut sum, mut count, mut made) = (0.0, 0, 0);
        for frame in self.frames.iter().rev() {
            if count > 0 && sum + frame.ms > RATE_MS {
                break;
            }
            sum += frame.ms;
            count += 1;
            made += u32::from(frame.made);
        }
        out.mean = (count > 0).then(|| sum / count as f32);
        out.shown = (made > 0 && sum > 0.0).then(|| (count + made) as f32 * 1000.0 / sum);
        out.graph.clear();
        out.graph.resize(slices, f32::NAN);
        let mut age = 0.0;
        for &Frame { ms, .. } in self.frames.iter().rev() {
            let back = (age / GRAPH_MS * slices as f32) as usize;
            if back >= slices {
                break;
            }
            let slot = &mut out.graph[slices - 1 - back];
            *slot = slot.max(ms);
            age += ms;
        }
        // Between two frames longer than a slice the line goes straight.
        let mut last: Option<usize> = None;
        for i in 0..slices {
            if out.graph[i].is_nan() {
                continue;
            }
            if let Some(before) = last.filter(|&b| i - b > 1) {
                let (from, to) = (out.graph[before], out.graph[i]);
                for k in before + 1..i {
                    out.graph[k] = from + (to - from) * (k - before) as f32 / (i - before) as f32;
                }
            }
            last = Some(i);
        }
    }

    /// The lows and the longest frame: once a second.
    pub fn lows(&mut self, out: &mut Frames) {
        out.covered = self.sum / 1000.0;
        self.scratch.clear();
        self.scratch.extend(self.frames.iter().map(|frame| frame.ms));
        // The mean time of the slowest `1 / share` of the frames, as a rate.
        let mut slowest = |share: usize| {
            let n = self.scratch.len() / share;
            if n == 0 {
                return None;
            }
            self.scratch.select_nth_unstable_by(n - 1, |a, b| b.total_cmp(a));
            let mean = self.scratch[..n].iter().sum::<f32>() / n as f32;
            (mean > 0.0).then(|| 1000.0 / mean)
        };
        (out.low_1, out.low_01) = (slowest(100), slowest(1000));
        out.longest = self.scratch.iter().copied().reduce(f32::max);
    }
}
