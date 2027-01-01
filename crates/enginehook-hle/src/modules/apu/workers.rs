//! Our audio worker threads.
//!
//! The console's Opus decoder (`xapu.dll`) and DSP (`chad.dll`) work beside
//! the title's CPU: the title queues a packet or a block and comes back for
//! its result one tick later. Decoding and convolving on the title's own
//! audio thread made that thread the one core that stayed full (a sibling port
//! measured decoding at about a third of it, xperf on a cutscene), so the
//! work runs here instead.
//!
//! A pool is a fixed set of threads, each with its own FIFO. Work is keyed
//! (an APU stream, a DSP stream): one key always goes to the same thread, so
//! its jobs run in the order they were queued, and a job never waits for a
//! lock another thread holds.
//!
//! Sizing follows Vodka (`apu/workers.rs`): a quarter
//! of the logical processors for Opus, at most four (fewer crackled on an
//! 8C/16T machine), and one or two threads for convolution.

use std::sync::mpsc::{Sender, channel};

pub(crate) struct Workers<J> {
    queues: Vec<Sender<J>>,
}

fn logical_processors() -> usize {
    std::thread::available_parallelism().map_or(4, std::num::NonZeroUsize::get)
}

/// Opus decoding threads: four on 16 logical processors, two on eight.
pub(crate) fn opus_threads() -> usize {
    (logical_processors() / 4).clamp(1, 4)
}

/// Convolution threads: a second one only on large machines.
pub(crate) fn convolution_threads() -> usize {
    (logical_processors() / 16).clamp(1, 2)
}

impl<J: Send + 'static> Workers<J> {
    /// Starts `count` threads at `THREAD_PRIORITY_HIGHEST` (urgent DSP convolution).
    pub(crate) fn spawn(name: &'static str, count: usize, run: fn(J)) -> Self {
        Self::spawn_with_priority(name, count, run, true)
    }

    /// Starts `count` threads at `THREAD_PRIORITY_NORMAL` (bulk Opus decode, PR #570 split audio).
    pub(crate) fn spawn_normal(name: &'static str, count: usize, run: fn(J)) -> Self {
        Self::spawn_with_priority(name, count, run, false)
    }

    fn spawn_with_priority(name: &'static str, count: usize, run: fn(J), high_priority: bool) -> Self {
        let queues = (0..count.max(1))
            .map(|i| {
                let (tx, rx) = channel::<J>();
                std::thread::Builder::new()
                    .name(format!("enginehook-{name}-{i}"))
                    .spawn(move || {
                        set_worker_priority(high_priority);
                        while let Ok(job) = rx.recv() {
                            run(job);
                        }
                    })
                    .expect("audio worker thread");
                tx
            })
            .collect();
        Self { queues }
    }

    /// Queues `job` on the thread that owns `key`.
    pub(crate) fn send(&self, key: usize, job: J) {
        // A worker only stops when its queue is dropped; `run` catches the
        // job's own panics, so the thread is always there to receive.
        self.queues[key % self.queues.len()]
            .send(job)
            .unwrap_or_else(|_| panic!("audio worker for key {key} has exited"));
    }

    pub(crate) fn threads(&self) -> usize {
        self.queues.len()
    }
}

/// Split audio scheduling (PR #570): urgent DSP convolution runs at
/// `THREAD_PRIORITY_HIGHEST`, while bulk Opus decode stays at
/// `THREAD_PRIORITY_NORMAL` so it never preempts render/job threads.
fn set_worker_priority(high_priority: bool) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST, THREAD_PRIORITY_NORMAL,
        };
        let prio = if high_priority { THREAD_PRIORITY_HIGHEST } else { THREAD_PRIORITY_NORMAL };
        // SAFETY: our own thread's pseudo handle.
        unsafe { SetThreadPriority(GetCurrentThread(), prio) };
        enginehook_host::cpus::place_current(enginehook_host::cpus::Work::Waited);
    }
    #[cfg(not(windows))]
    let _ = high_priority;
}
