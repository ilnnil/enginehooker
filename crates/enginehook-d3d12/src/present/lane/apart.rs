//! The present with pictures between the title's
//! ([`crate::framegen`]): made on the title's queue, shown from a thread.
//!
//! The swap chain belongs to a queue of its own then, which goes before the
//! title's. On the title's queue a present comes after whatever of the next
//! frame was submitted before it, so two pictures half a frame apart would be
//! shown at once by a card that is busy.
//!
//! Per frame of the title:
//!
//! 1. [`Apart::hand`], on the title's present thread, records one list on the
//!    title's queue: copies of the scene and the interface into textures of
//!    ours, and what makes the picture between. The planes are the title's
//!    again when that list ran, as after every present.
//! 2. The showing thread waits for that list, shows the picture between, waits
//!    half of what a frame takes just now, and shows the title's own. Each is
//!    one [`PresentLane::present_inner`] on the window's queue: the same
//!    compose, overlay and resize as without frame generation.
//!
//! A frame without a picture between is shown at once. At most [`ROOM`] frames
//! are on their way; the title's own frame wait ([`Apart::wait_room`]) stands on
//! that, not on the chain's latency object, which the showing thread takes.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HANDLE;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_FORMAT_R8G8B8A8_UNORM};
use windows::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, GetCurrentThread, INFINITE, SetThreadPriority,
    SetWaitableTimer, THREAD_PRIORITY_TIME_CRITICAL, WaitForSingleObject,
};
use windows::core::PCWSTR;

use super::super::compose::{HostColour, plane_view_format};
use super::{IMAGES, LanePlane, Pair, PresentLane, Presented, checked_extent, refuse, reset, wait_copied, wait_shown};
use crate::error::{Error, Result, Step, hr};
use crate::fence::{FenceTimeline, STALL_MS, Submit, wait_raw};
use crate::framegen::capture::texture;
use crate::framegen::shrink::{self, Shrink};
use crate::framegen::{self, For, Made, Maker, Moved, Pictures};
use crate::present::transition;
use crate::queue::DirectQueue;

enginehook_telemetry::counters! {
    pub SHOWN_BETWEEN = "frame-generation/shown-between";
    pub SHOWN_ALONE = "frame-generation/shown-alone";
}

/// Sets of textures: a frame that is shown and one that is recorded. They are
/// video memory on cards that may have little.
const SLOTS: usize = 2;
/// Frames on their way when the title begins the next one.
const ROOM: usize = 1;
/// The spin before a picture's time; the timer covers the rest.
const SPIN: Duration = Duration::from_micros(300);
/// Shown pictures between two log lines.
const SAID_EVERY: usize = 1800;

/// The window queue's fence order. Not the title's timeline: no label holds its
/// work, and the submission reports know the title's queues only.
struct WindowTimeline {
    queue: Arc<DirectQueue>,
    fence: ID3D12Fence,
    /// The newest value; raised under `order` alone.
    last: AtomicU64,
    order: Mutex<()>,
}

impl FenceTimeline for WindowTimeline {
    fn submit(&self, work: &Submit<'_, '_>, booked: &mut dyn FnMut(u64)) -> Result<u64> {
        let _order = self.order.lock().unwrap_or_else(PoisonError::into_inner);
        let value = self.last.load(Ordering::Relaxed) + 1;
        booked(value);
        match work {
            Submit::Signal => {}
            // SAFETY: closed lists of the lane.
            Submit::Lists(lists) => unsafe { self.queue.raw().ExecuteCommandLists(lists) },
            Submit::Batch(_) => return Err(Error::Unsupported { step: Step::Execute, shape: "present-window-batch" }),
        }
        // SAFETY: a live queue and its own fence.
        hr(Step::FenceSignal, unsafe { self.queue.raw().Signal(&self.fence, value) })?;
        self.last.store(value, Ordering::Release);
        Ok(value)
    }

    fn completed(&self) -> Result<u64> {
        // SAFETY: a live fence.
        match unsafe { self.fence.GetCompletedValue() } {
            u64::MAX => Err(Error::WaitUnsatisfied { step: Step::DeviceLost, value: self.last.load(Ordering::Acquire) }),
            value => Ok(value),
        }
    }

    fn wait_for(&self, value: u64, timeout_ms: u32) -> Result<()> {
        wait_raw(&self.fence, self.last.load(Ordering::Acquire), value, timeout_ms)
    }
}

/// The window's own queue, ahead of the title's, and its order.
pub(super) fn window_queue(device: &ID3D12Device) -> Result<(Arc<DirectQueue>, Arc<dyn FenceTimeline>)> {
    let desc = D3D12_COMMAND_QUEUE_DESC {
        Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
        Priority: D3D12_COMMAND_QUEUE_PRIORITY_HIGH.0,
        ..Default::default()
    };
    // SAFETY: a live device and a complete description.
    let queue = Arc::new(DirectQueue::from_raw(hr(Step::QueueCreation, unsafe { device.CreateCommandQueue(&desc) })?)?);
    // SAFETY: a live device.
    let fence = hr(Step::FenceCreation, unsafe { device.CreateFence(0, D3D12_FENCE_FLAG_NONE) })?;
    let timeline = Arc::new(WindowTimeline { queue: Arc::clone(&queue), fence, last: AtomicU64::new(0), order: Mutex::new(()) });
    Ok((queue, timeline))
}

/// What the textures are made for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Sizes {
    picture: (u32, u32),
    format: DXGI_FORMAT,
    /// The interface as it is kept ([`shrink::kept`]).
    over: Option<(u32, u32)>,
}

/// One frame's textures, in `COMMON` between lists.
#[derive(Clone)]
struct Slot {
    picture: ID3D12Resource,
    between: ID3D12Resource,
    over: Option<ID3D12Resource>,
}

impl Slot {
    fn create(device: &ID3D12Device, of: Sizes) -> Result<Slot> {
        let one = |size, format, flags| texture(device, size, format, flags);
        Ok(Slot {
            picture: one(of.picture, of.format, D3D12_RESOURCE_FLAG_NONE)?,
            between: one(of.picture, of.format, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS)?,
            // The interface is SDR in both outputs.
            over: of.over.map(|size| one(size, DXGI_FORMAT_R8G8B8A8_UNORM, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS)).transpose()?,
        })
    }
}

/// What only the title's present touches.
struct Making {
    of: Option<Sizes>,
    slots: Vec<Slot>,
    pairs: Vec<Pair>,
    /// The copies each slot's last list reads.
    held: [Option<Moved>; SLOTS],
    next: usize,
    /// The value of the newest list on the title's queue.
    last: u64,
    maker: Maker,
}

/// A frame on its way to the window.
struct Waiting {
    at: usize,
    slot: Slot,
    of: Sizes,
    between: bool,
    /// The title's queue reaches this when the pictures are made.
    made: u64,
    timing: super::super::late::Pending,
}

#[derive(Default)]
struct Line {
    waiting: VecDeque<Waiting>,
    showing: bool,
    /// Per slot the window queue's value of the last list that reads it.
    until: [u64; SLOTS],
    /// What ended the showing; the title's next present answers it.
    ended: Option<Result<Presented>>,
    /// Shown alone since the last log line, and the last reason.
    alone: u32,
    why: &'static str,
}

impl Line {
    fn under_way(&self) -> usize {
        self.waiting.len() + usize::from(self.showing)
    }
}

/// See the module text.
pub(super) struct Apart {
    device: ID3D12Device,
    shrink: Shrink,
    /// The title's direct queue's order.
    title: Arc<dyn FenceTimeline>,
    making: Mutex<Making>,
    line: Mutex<Line>,
    changed: Condvar,
}

impl Apart {
    pub(super) fn new(device: &ID3D12Device, title: Arc<dyn FenceTimeline>) -> Result<Apart> {
        let pairs = (0..SLOTS).map(|_| Pair::create(device)).collect::<Result<Vec<_>>>()?;
        Ok(Apart {
            device: device.clone(),
            shrink: Shrink::new(device, SLOTS as u32)?,
            title,
            making: Mutex::new(Making { of: None, slots: Vec::new(), pairs, held: [const { None }; SLOTS], next: 0, last: 0, maker: Maker::default() }),
            line: Mutex::new(Line::default()),
            changed: Condvar::new(),
        })
    }

    fn line(&self) -> MutexGuard<'_, Line> {
        self.line.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The title's queue: completed, and the newest value handed to it.
    pub(super) fn stall_view(&self) -> (Option<u64>, Option<u64>) {
        (self.title.completed().ok(), self.making.try_lock().ok().map(|making| making.last))
    }

    /// Waits until at most `most` frames are on their way, or the showing ended.
    /// Not reached only when the title's queue stood still for `still_ms`.
    fn wait_until(&self, most: usize, still_ms: u32) -> Result<()> {
        crate::fence::wait_while_moving(still_ms, || self.title.passed(), |ms| {
            let line = self.line();
            let done = |line: &Line| line.ended.is_some() || line.under_way() <= most;
            let (line, _) = self
                .changed
                .wait_timeout_while(line, Duration::from_millis(ms.into()), |line| !done(line))
                .unwrap_or_else(PoisonError::into_inner);
            if done(&line) {
                return Ok(());
            }
            Err(self.title.completed().err().unwrap_or(Error::WaitUnsatisfied { step: Step::FenceWait, value: 0 }))
        })
    }

    /// The title's frame wait ([`PresentLane::wait_latency`]).
    pub(super) fn wait_room(&self, still_ms: u32) -> Result<()> {
        self.wait_until(ROOM, still_ms)
    }

    /// The title's present of the frame `token` (module text, 1).
    pub(super) fn hand(
        &self,
        lane: &PresentLane,
        token: u64,
        base: LanePlane<'_>,
        overlay: Option<LanePlane<'_>>,
        submit: &mut dyn FnMut(&ID3D12CommandList) -> Result<u64>,
    ) -> Result<Presented> {
        // SAFETY: live resources the book published.
        let base_desc = unsafe { base.resource.GetDesc() };
        checked_extent(&base_desc, base.extent, lane.colour)?;
        if let Some(plane) = overlay.as_ref() {
            // SAFETY: as above.
            checked_extent(&unsafe { plane.resource.GetDesc() }, plane.extent, HostColour::Sdr709)?;
        }
        self.wait_until(SLOTS - 1, STALL_MS)?;
        if let Some(answer) = self.line().ended.take() {
            return answer;
        }
        let mut making = self.making.lock().unwrap_or_else(PoisonError::into_inner);
        let making = &mut *making;
        let of = Sizes { picture: base.extent, format: plane_view_format(base_desc.Format)?, over: overlay.as_ref().map(|plane| shrink::kept(plane.extent, base.extent)) };
        if making.of != Some(of) {
            self.make_slots(lane, making, of)?;
        }
        let at = making.next;
        making.next = (at + 1) % SLOTS;
        let until = self.line().until[at];
        lane.timeline.wait_while_moving(until, STALL_MS)?;
        let (Some(slot), Some(pair)) = (making.slots.get(at), making.pairs.get_mut(at)) else {
            return Err(refuse("present-back-buffer"));
        };
        let through = self.title.completed()?;
        super::super::late::gpu_behind(through < making.last);
        if through < pair.last {
            wait_copied(&*self.title, &pair.allocator, pair.last, STALL_MS)?;
        }
        reset(pair)?;
        let moved = framegen::taken(token);
        // SAFETY: a recording list; the planes are the title's in the layout
        // `COMMON`, which a copy reads without a barrier, and the rest is ours.
        let made = unsafe {
            record_copy(&pair.list, &slot.picture, base.resource);
            if let (Some(to), Some(plane), Some(size)) = (slot.over.as_ref(), overlay.as_ref(), of.over) {
                if size == plane.extent {
                    record_copy(&pair.list, to, plane.resource);
                } else {
                    let (common, writes) = (D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
                    pair.list.ResourceBarrier(&[transition(to, common, writes)]);
                    // This slot's last list ran: so its table is free.
                    self.shrink.record(&pair.list, at as u32, plane.resource, to, size)?;
                    pair.list.ResourceBarrier(&[transition(to, writes, common)]);
                }
            }
            match &moved {
                None => {
                    making.maker.idle((making.last, through));
                    Made::None("nothing upscaled it")
                }
                Some(moved) => {
                    let made_for = For { picture: of.picture, format: of.format, render: moved.about.render };
                    let pictures = Pictures { newest: &slot.picture, into: &slot.between, moved, hdr: lane.colour == HostColour::Hdr10 };
                    let read = [&slot.picture, &moved.depth, &moved.motion];
                    let (common, reads, writes) = (D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
                    pair.list.ResourceBarrier(&read.map(|t| transition(t, common, reads)));
                    pair.list.ResourceBarrier(&[transition(&slot.between, common, writes)]);
                    let made = making.maker.make(&pair.list, made_for, &pictures, (making.last, through));
                    pair.list.ResourceBarrier(&[transition(&slot.between, writes, common)]);
                    pair.list.ResourceBarrier(&read.map(|t| transition(t, reads, common)));
                    if made == Made::Between {
                        moved.about.bars.keep(&pair.list, &slot.picture, &slot.between, of.picture);
                    }
                    made
                }
            }
        };
        // SAFETY: a recording list.
        hr(Step::CommandListClose, unsafe { pair.list.Close() })?;
        pair.last = submit(<&ID3D12CommandList>::from(&pair.list))?;
        #[cfg(any(feature = "telemetry", feature = "diagnostics"))]
        crate::measure::mesh_groups::present(&self.title, pair.last);
        making.last = pair.last;
        making.held[at] = moved;
        let frame = Waiting { at, slot: slot.clone(), of, between: made == Made::Between, made: pair.last, timing: super::title_frame() };
        let mut line = self.line();
        if let Made::None(why) = made {
            (line.alone, line.why) = (line.alone + 1, why);
        }
        line.waiting.push_back(frame);
        drop(line);
        self.changed.notify_all();
        Ok(Presented::Shown)
    }

    /// Textures for frames of another size, once nobody has the old ones.
    fn make_slots(&self, lane: &PresentLane, making: &mut Making, of: Sizes) -> Result<()> {
        self.wait_until(0, STALL_MS)?;
        let until = self.line().until.into_iter().max().unwrap_or(0);
        lane.timeline.wait_while_moving(until, STALL_MS)?;
        self.title.wait_while_moving(making.last, STALL_MS)?;
        making.slots.clear();
        making.of = None;
        making.maker.skip();
        for _ in 0..SLOTS {
            making.slots.push(Slot::create(&self.device, of)?);
        }
        making.of = Some(of);
        tracing::info!(picture = ?of.picture, interface = ?of.over, format = of.format.0, "frame generation: textures made");
        Ok(())
    }

    /// The next frame to show.
    fn next(&self) -> Waiting {
        let mut line = self.line();
        loop {
            if let Some(frame) = line.waiting.pop_front() {
                line.showing = true;
                return frame;
            }
            line = self.changed.wait(line).unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// `frame` was shown, its last list being the window queue's `until`.
    fn shown(&self, at: usize, until: u64) {
        let mut line = self.line();
        line.showing = false;
        line.until[at] = until;
        drop(line);
        self.changed.notify_all();
    }

    fn end(&self, answer: Result<Presented>) {
        let mut line = self.line();
        line.showing = false;
        line.waiting.clear();
        line.ended = Some(answer);
        drop(line);
        self.changed.notify_all();
    }
}

/// Copies a plane of the title's into `to`, a texture of ours.
///
/// # Safety
/// `list` records; `plane` is in the layout `COMMON`, and both stay until the
/// card ran it.
unsafe fn record_copy(list: &ID3D12GraphicsCommandList, to: &ID3D12Resource, plane: &ID3D12Resource) {
    let (common, writes) = (D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST);
    // SAFETY: by contract.
    unsafe {
        list.ResourceBarrier(&[transition(to, common, writes)]);
        list.CopyResource(to, plane);
        list.ResourceBarrier(&[transition(to, writes, common)]);
    }
}

/// How long the title's frames take just now. Half of it is how long this one
/// took, half how long they took before: one long frame does not hold the next
/// ones up.
#[derive(Default)]
struct Steps {
    last: Option<Instant>,
    frame: Duration,
}

impl Steps {
    /// A frame's pictures are made; the time from the one between to its own.
    fn next(&mut self, now: Instant) -> Duration {
        // A pause is no frame.
        let took = self.last.replace(now).map(|last| now.saturating_duration_since(last).clamp(Duration::from_millis(2), Duration::from_millis(100)));
        self.frame = match took {
            Some(took) if !self.frame.is_zero() => (self.frame + took) / 2,
            Some(took) => took,
            None => Duration::ZERO,
        };
        self.frame / 2
    }
}

/// Sleeps to a time: the high-resolution timer, then a short spin.
struct Sleeper(Option<HANDLE>);

impl Sleeper {
    fn new() -> Sleeper {
        const TIMER_ALL_ACCESS: u32 = 0x1F_0003;
        // SAFETY: a plain creation; the handle lives as long as the process.
        Sleeper(unsafe { CreateWaitableTimerExW(None, PCWSTR::null(), CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS) }.ok())
    }

    fn until(&self, at: Instant) {
        let left = at.saturating_duration_since(Instant::now());
        if let (Some(timer), Some(sleep)) = (self.0, left.checked_sub(SPIN)) {
            // Relative, in 100 ns.
            let due = -((sleep.as_nanos() / 100) as i64);
            // SAFETY: a live timer of this thread's.
            unsafe {
                if due < 0 && SetWaitableTimer(timer, &due, 0, None, None, false).is_ok() {
                    WaitForSingleObject(timer, INFINITE);
                }
            }
        }
        while Instant::now() < at {
            std::hint::spin_loop();
        }
    }
}

/// How far apart the pictures were shown, for the log.
#[derive(Default)]
struct Distances {
    last: Option<Instant>,
    us: Vec<u32>,
    between: usize,
}

impl Distances {
    fn one(&mut self, now: Instant) {
        if let Some(last) = self.last.replace(now) {
            self.us.push(now.saturating_duration_since(last).as_micros().min(u32::MAX.into()) as u32);
        }
    }

    /// The median, the 5th and the 95th of a hundred and the longest, in ms.
    fn line(&mut self) -> [f32; 4] {
        self.us.sort_unstable();
        let at = |of_100: usize| self.us.get(self.us.len().saturating_sub(1) * of_100 / 100).map_or(0.0, |us| *us as f32 / 1000.0);
        let line = [at(50), at(5), at(95), at(100)];
        self.us.clear();
        line
    }
}

impl PresentLane {
    /// Shows one picture on the window's queue, `made` or the title's own; the
    /// value of its list.
    fn show(&self, picture: &ID3D12Resource, made: bool, frame: &Waiting) -> Result<(Presented, u64)> {
        wait_shown(self.waitable, &*self.timeline, STALL_MS)?;
        let mut last = 0;
        let mut submit = |list: &ID3D12CommandList| {
            last = self.timeline.submit(&Submit::Lists(&[Some(list.clone())]), &mut |_| {})?;
            Ok(last)
        };
        let base = LanePlane { resource: picture, extent: frame.of.picture };
        let over = frame.slot.over.as_ref().zip(frame.of.over).map(|(resource, extent)| LanePlane { resource, extent });
        let answer = self.present_inner(base, over, made, &mut submit)?;
        Ok((answer, last))
    }
}

/// Starts the showing thread (once, from [`super::install`]).
pub(super) fn start() -> std::result::Result<(), &'static str> {
    std::thread::Builder::new()
        .name("enginehook-frame-generation".into())
        .spawn(run)
        .map(|_| ())
        .map_err(|_| "frame-generation-thread")
}

fn run() {
    let Some((lane, apart)) = super::installed().and_then(|lane| Some((lane, lane.apart.as_ref()?))) else { return };
    // SAFETY: the pseudo handle of this thread. Refused: usual priority.
    let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL) };
    let (sleeper, mut steps, mut distances) = (Sleeper::new(), Steps::default(), Distances::default());
    loop {
        let frame = apart.next();
        match one(lane, apart, &frame, &sleeper, &mut steps, &mut distances) {
            Ok((Presented::Shown, until)) => {
                frame.timing.finish();
                apart.shown(frame.at, until);
            }
            Ok((lost, _)) => return apart.end(Ok(lost)),
            Err(why) => return apart.end(Err(why)),
        }
        if distances.us.len() >= SAID_EVERY {
            let [median_ms, p5_ms, p95_ms, longest_ms] = distances.line();
            let (alone, why) = {
                let mut line = apart.line();
                (std::mem::take(&mut line.alone), line.why)
            };
            tracing::info!(between = std::mem::take(&mut distances.between), alone, last_alone = why, median_ms, p5_ms, p95_ms, longest_ms, "frame generation: pictures shown");
        }
    }
}

/// Shows one frame's pictures.
fn one(lane: &PresentLane, apart: &Apart, frame: &Waiting, sleeper: &Sleeper, steps: &mut Steps, distances: &mut Distances) -> Result<(Presented, u64)> {
    apart.title.wait_while_moving(frame.made, STALL_MS)?;
    let step = steps.next(Instant::now());
    if frame.between {
        let (answer, _) = lane.show(&frame.slot.between, true, frame)?;
        let now = Instant::now();
        distances.one(now);
        distances.between += 1;
        enginehook_telemetry::count!(SHOWN_BETWEEN);
        if answer != Presented::Shown {
            return Ok((answer, 0));
        }
        sleeper.until(now + step);
    } else {
        enginehook_telemetry::count!(SHOWN_ALONE);
    }
    let shown = lane.show(&frame.slot.picture, false, frame)?;
    distances.one(Instant::now());
    Ok(shown)
}

const _: () = assert!(SLOTS <= IMAGES);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_picture_between_is_shown_half_a_frame_before_the_titles_own() {
        let ms = Duration::from_millis;
        let start = Instant::now();
        let mut steps = Steps::default();
        assert_eq!(steps.next(start), Duration::ZERO, "nobody knows yet how long a frame takes");
        assert_eq!(steps.next(start + ms(20)), ms(10));
        assert_eq!(steps.next(start + ms(40)), ms(10));
        // One long frame counts half, a pause as a tenth of a second at most.
        assert_eq!(steps.next(start + ms(80)), ms(15));
        assert_eq!(steps.next(start + ms(5000)), (ms(30) + ms(100)) / 4);
    }

    #[test]
    fn the_sleeper_wakes_at_its_time_and_not_before() {
        let sleeper = Sleeper::new();
        for ms in [0, 1, 5] {
            let at = Instant::now() + Duration::from_millis(ms);
            sleeper.until(at);
            assert!(Instant::now() >= at);
        }
        // A time that is over does not hold.
        let past = Instant::now();
        sleeper.until(past);
        assert!(past.elapsed() < Duration::from_millis(50));
    }

    #[test]
    fn the_distances_are_told_by_their_hundredths() {
        let start = Instant::now();
        let mut distances = Distances::default();
        for n in 0..=100u64 {
            distances.one(start + Duration::from_millis(8 * n));
        }
        assert_eq!(distances.line(), [8.0; 4]);
        assert_eq!(distances.line(), [0.0; 4], "told once");
    }
}
