//! Seam `policy/job-worker-wake`: a job worker of the title that runs out of
//! jobs looks at its awake flag for a while ([`LOOKS`]) before it sleeps in Windows, so
//! the next job costs a store instead of two system calls.
//!
//! The title's protocol stays: the worker clears its flag, looks at its queue
//! once more, then sleeps; a waker picks the first workers whose flag is 0,
//! sets it to 1 and signals the worker's event. The flag alone says "awake".
//! What this seam adds is one mark per worker, "asleep in Windows", so that a
//! waker signals the event only for a worker that is.
//!
//! - Worker: flag seen -> run. Else mark, flag looked at again, event wait.
//! - Waker: flag = 1 (the title's store), mark taken with a locked swap (a
//!   full fence), event signalled only if the mark was set.
//!
//! Either the waker takes the mark or the worker sees the flag: no wake is
//! lost. The title's stop (`running = 0`, then every event signalled, no flag)
//! ends the wait too.

mod install;
#[cfg(test)]
mod tests;

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use enginehook_contract::refusal::{Refusal, Value, stop_with};
use enginehook_d3d12::machine::idle_looks;
use enginehook_telemetry::{count, counters};

pub use install::{audit, install, install_table};

/// Seam of the two calls.
pub const SEAM: &str = "policy/job-worker-wake";

counters! {
    // A worker saw its flag before it slept in Windows.
    pub CAUGHT = "job-wake/caught-awake";
    // A worker slept in Windows.
    pub SLEPT = "job-wake/slept";
    // A wake that had to signal the event.
    pub SIGNALLED = "job-wake/signalled";
}

/// A worker record whose queue or index is outside the title's tables.
const BAD_WORKER: Refusal = Refusal::new("job-worker-wake-record");

/// How long each queue-0 worker looks at its flag before it sleeps, in
/// microseconds, by its index. The title wakes the first sleeper in index
/// order, so the first workers get their next wake soonest and look longest;
/// the last ones, which idle for long, hardly look.
const LOOKS: [u32; WORKERS] = [200, 200, 100, 100, 50, 30, 20, 10];
/// Processors of the title's frame threads from which each of the eight
/// queue-0 workers has a core of its own; below, a waiting worker would hold up
/// other threads. All of a PC's processors where its cores are alike, else the
/// fast ones, which the frame threads cannot leave.
const SPIN_PROCESSORS: usize = 16;
/// The frame's job queue. Queue 1 idles for long, 2 and 3 are off the frame.
const FRAME_QUEUE: u32 = 0;

const QUEUES: usize = 4;
/// The build's most workers per queue.
const WORKERS: usize = 8;

/// Below this cap period (about 35.7 FPS) workers sleep at once unless overridden.
const SPIN_CAP_PERIOD_NS: i64 = 28_000_000;

/// Reads `ENGINEHOOK_JOB_SPIN`: `Some(true)` always spins, `Some(false)` never,
/// `None` (unset or auto) leaves the decision to the frame cap.
fn spin_override(value: Option<&str>) -> Option<bool> {
    match value.map(|v| v.trim().to_ascii_lowercase()) {
        Some(v) if matches!(v.as_str(), "1" | "on" | "true") => Some(true),
        Some(v) if matches!(v.as_str(), "0" | "off" | "false") => Some(false),
        _ => None,
    }
}

fn spin_allowed(setting: Option<bool>, cap_period_ns: Option<i64>) -> bool {
    setting.unwrap_or_else(|| cap_period_ns.is_none_or(|ns| ns < SPIN_CAP_PERIOD_NS))
}

fn spin_choice_cached(env: Option<Option<bool>>, configured: enginehook_settings::model::JobSpin) -> Option<bool> {
    match env {
        Some(parsed) => parsed,
        None => match configured {
            enginehook_settings::model::JobSpin::Auto => None,
            enginehook_settings::model::JobSpin::On => Some(true),
            enginehook_settings::model::JobSpin::Off => Some(false),
        },
    }
}

/// Env override when explicitly set, otherwise the configured `job_spin`.
#[cfg(test)]
fn spin_choice(env: Option<&str>, configured: enginehook_settings::model::JobSpin) -> Option<bool> {
    spin_choice_cached(env.map(|v| spin_override(Some(v))), configured)
}

fn spin_wanted() -> bool {
    static ENV: std::sync::LazyLock<Option<Option<bool>>> =
        std::sync::LazyLock::new(|| std::env::var("ENGINEHOOK_JOB_SPIN").ok().map(|v| spin_override(Some(v.as_str()))));
    let setting = spin_choice_cached(*ENV, enginehook_settings::hub::job_spin());
    spin_allowed(setting, enginehook_d3d12::present::pacer::cap_period_ns())
}

/// The worker record (64 bytes, one cache line) and its queue.
mod off {
    pub const QUEUE: usize = 0x08;
    pub const FLAG: usize = 0x10;
    pub const EVENT: usize = 0x18;
    pub const INDEX: usize = 0x20;
    pub const QUEUE_ID: usize = 0x10;
    pub const QUEUE_RUNNING: usize = 0x20;
}

/// "Asleep in Windows", one per worker, each on its own cache line.
#[repr(align(64))]
struct Mark(AtomicU32);

static MARKS: [Mark; QUEUES * WORKERS] = [const { Mark(AtomicU32::new(0)) }; QUEUES * WORKERS];

/// The title's thunks (`WaitForSingleObject(h, INFINITE)`, `SetEvent(h)`),
/// set by `install` before any byte is patched.
static WAIT: AtomicUsize = AtomicUsize::new(0);
static SIGNAL: AtomicUsize = AtomicUsize::new(0);
/// Whether queue-0 workers look on this PC (false: they sleep at once).
static LOOKING: AtomicBool = AtomicBool::new(false);

/// Whether `processors` for the frame have room for looking workers.
fn looks_on(processors: usize) -> bool {
    processors >= SPIN_PROCESSORS
}

/// One worker, as its record names it.
#[derive(Clone, Copy)]
struct Worker<'a> {
    flag: &'a AtomicU32,
    running: &'a AtomicU32,
    mark: &'a AtomicU32,
    event: usize,
    queue: u32,
    index: u32,
}

impl Worker<'_> {
    /// # Safety
    /// `record` is a live worker record of the title.
    unsafe fn of(record: *const u8) -> Self {
        // SAFETY: by this function's contract; the queue outlives its workers.
        unsafe {
            let queue = record.add(off::QUEUE).cast::<*const u8>().read();
            let id = queue.add(off::QUEUE_ID).cast::<u32>().read();
            let index = record.add(off::INDEX).cast::<u32>().read();
            if id as usize >= QUEUES || index as usize >= WORKERS {
                stop_with(SEAM, BAD_WORKER, &[("queue", Value::U(id.into())), ("worker", Value::U(index.into()))]);
            }
            Self {
                flag: &*record.add(off::FLAG).cast(),
                running: &*queue.add(off::QUEUE_RUNNING).cast(),
                mark: &MARKS[id as usize * WORKERS + index as usize].0,
                event: record.add(off::EVENT).cast::<usize>().read(),
                queue: id,
                index,
            }
        }
    }

    /// How long this worker looks before it sleeps.
    fn look(self) -> Duration {
        if self.queue != FRAME_QUEUE || !LOOKING.load(Ordering::Relaxed) {
            return Duration::ZERO;
        }
        if !spin_wanted() {
            return Duration::ZERO;
        }
        // A/B trial `job-spin-off` (measuring build): no look, straight to sleep.
        if enginehook_telemetry::ab_on!("job-spin-off", false) {
            return Duration::ZERO;
        }
        LOOKS.get(self.index as usize).map_or(Duration::ZERO, |us| Duration::from_micros((*us).into()))
    }

    /// Returns when the flag is set or the queue stopped.
    fn sleep(self, spin: Duration, wait: impl Fn(usize)) {
        if self.seen_within(spin) {
            count!(CAUGHT);
            return;
        }
        loop {
            self.mark.store(1, Ordering::SeqCst);
            if self.flag.load(Ordering::SeqCst) != 0 {
                // A waker that took the mark signals (or has): that signal is
                // this sleep's, it must not end the next one.
                if self.mark.swap(0, Ordering::SeqCst) == 0 {
                    wait(self.event);
                }
                return;
            }
            count!(SLEPT);
            wait(self.event);
            if self.flag.load(Ordering::SeqCst) != 0 || self.running.load(Ordering::SeqCst) == 0 {
                self.mark.store(0, Ordering::SeqCst);
                return;
            }
        }
    }

    fn seen_within(self, spin: Duration) -> bool {
        if self.flag.load(Ordering::Acquire) != 0 {
            return true;
        }
        if spin.is_zero() {
            return false;
        }
        let start = Instant::now();
        let seen = 'look: loop {
            for _ in 0..16 {
                std::hint::spin_loop();
                if self.flag.load(Ordering::Acquire) != 0 {
                    break 'look true;
                }
            }
            if start.elapsed() >= spin {
                break false;
            }
        };
        // The panel's "busiest thread" is about work. Only queue 0 looks, so
        // the index names one thread. No look is longer than `spin`: the clock
        // also counts the time another thread had this processor.
        if idle_looks::read() {
            idle_looks::add(self.index as usize, start.elapsed().min(spin));
        }
        seen
    }

    /// After the title set the flag.
    fn wake(self, signal: impl Fn(usize)) {
        if self.mark.swap(0, Ordering::SeqCst) != 0 {
            count!(SIGNALLED);
            signal(self.event);
        }
    }
}

/// In place of the worker's `WaitForSingleObject(record.event, INFINITE)`;
/// the caller ignores the result.
extern "system" fn sleep(record: *const u8) {
    // SAFETY: the worker loop passes its own record.
    let worker = unsafe { Worker::of(record) };
    // SAFETY: the title's thunk, set before the call was redirected.
    let wait = unsafe { std::mem::transmute::<usize, extern "system" fn(usize) -> u32>(WAIT.load(Ordering::Relaxed)) };
    worker.sleep(worker.look(), |event| {
        wait(event);
    });
}

/// In place of the waker's `SetEvent(record.event)`, with the address of the
/// record's flag; the caller ignores the result.
extern "system" fn wake(flag: *const u8) {
    // SAFETY: the waker passes the flag of a live record of its queue.
    let worker = unsafe { Worker::of(flag.sub(off::FLAG)) };
    // SAFETY: the title's thunk, set before the call was redirected.
    let signal = unsafe { std::mem::transmute::<usize, extern "system" fn(usize) -> i32>(SIGNAL.load(Ordering::Relaxed)) };
    worker.wake(|event| {
        signal(event);
    });
}

#[cfg(test)]
mod spin_tests {
    use super::*;

    #[test]
    fn spin_gate_follows_env_and_pacer_cap() {
        assert_eq!(spin_override(Some("1")), Some(true));
        assert_eq!(spin_override(Some(" ON ")), Some(true));
        assert_eq!(spin_override(Some("true")), Some(true));
        assert_eq!(spin_override(Some("0")), Some(false));
        assert_eq!(spin_override(Some("off")), Some(false));
        assert_eq!(spin_override(Some("false")), Some(false));
        assert_eq!(spin_override(Some("auto")), None);
        assert_eq!(spin_override(None), None);

        assert!(spin_allowed(None, None));
        assert!(spin_allowed(None, Some(SPIN_CAP_PERIOD_NS - 1)));
        assert!(!spin_allowed(None, Some(SPIN_CAP_PERIOD_NS)));
        assert!(!spin_allowed(None, Some(33_333_333)));
        assert!(spin_allowed(Some(true), Some(33_333_333)));
        assert!(!spin_allowed(Some(false), None));
    }

    #[test]
    fn spin_setting_applies_when_env_is_unset() {
        use enginehook_settings::model::JobSpin::{Auto, Off, On};
        assert_eq!(spin_choice(None, Auto), None);
        assert_eq!(spin_choice(None, On), Some(true));
        assert_eq!(spin_choice(None, Off), Some(false));
        assert_eq!(spin_choice(Some("off"), On), Some(false));
        assert_eq!(spin_choice(Some("1"), Off), Some(true));
        assert_eq!(spin_choice(Some("auto"), On), None);
    }
}
