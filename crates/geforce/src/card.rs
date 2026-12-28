//! The card as the board owns it. The registers, the engines and VRAM sit
//! behind a lock. After `start_thread`, a worker thread runs the push buffers
//! while the vCPU goes on: a write of a channel's DMA_PUT only posts the new
//! pointer and wakes the worker.
//!
//! The worker runs commands in short slices and lets the vCPU take the lock
//! between them. Any state it stops in is one that the chip could be in, so
//! register accesses need not wait for it to finish.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::*};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError, TryLockError};
use std::thread::{self, JoinHandle, Thread};
use std::time::{Duration, Instant};

use crate::regs::*;
use crate::{BusMemory, ConfigWrite, GeForce, IrqInputs, MMIO_SIZE, NoBus, USER, WrittenPages};

/// Steps of the FIFO the worker takes before it lets go of the lock.
const SLICE: u32 = 32;
/// How long an idle worker spins for more work before it parks.
const SPIN: Duration = Duration::from_micros(50);
/// How often the worker looks for finished drawing, a semaphore or a vertical blank.
const POLL: Duration = Duration::from_micros(50);
/// Live refreshes that may be skipped in a row, about 100 ms at 60 Hz, before one waits for the card.
const MAX_SKIPPED_REFRESHES: u32 = 6;
/// How long such a refresh blocks the emulation thread before it skips this frame too.
const REFRESH_LOCK_WAIT: Duration = Duration::from_millis(4);
/// How long a picture waits for a pause in the drawing before the worker waits for the GPU instead.
const PRESENT_WAIT: Duration = Duration::from_millis(33);

const POSTED: u64 = 1 << 63;

/// Receives finished pictures from the worker as 0x00RRGGBB pixels, width and
/// height; it may swap the buffer for another.
pub type Presenter = Box<dyn FnMut(&mut Vec<u32>, u32, u32) + Send>;

/// What both threads share without the lock.
#[derive(Default)]
struct Status {
    /// Times the vCPU gave the FIFO something to look at, and up to which the worker has looked.
    submitted: AtomicU64,
    done: AtomicU64,
    /// `POSTED`, a channel in bits 32 and up, and the DMA_PUT it was given.
    posted_put: AtomicU64,
    /// The channel in CACHE1, in bits 32 and up, and its DMA_GET.
    get: AtomicU64,
    graph_busy: AtomicBool,
    pending: AtomicU32,
    enabled: AtomicU32,
    vblank_at: AtomicU64,
    alarm_at: AtomicU64,
    overlay_at: AtomicU64,
    frame_ns: AtomicU64,
    /// The worker changed what the interrupt line depends on.
    irq_changed: AtomicBool,
    waits_for_vblank: AtomicBool,
    now_ns: AtomicU64,
    /// vCPU threads waiting for the lock; the worker yields to them.
    want_lock: AtomicU32,
    sleeping: AtomicBool,
    stop: AtomicBool,
    worker: OnceLock<Thread>,
    idle_lock: Mutex<()>,
    idle: Condvar,
    /// The guest wrote VRAM through its mapping.
    fb_written: AtomicBool,
    /// A live refresh found the shown picture unfinished; the worker presents it.
    present_wanted: AtomicBool,
    presenter: Mutex<Option<Presenter>>,
}

/// Spins, or sleeps once it has done so for a while. A yield would take the
/// thread's priority away for 10 ms on macOS.
fn wait_a_little(spins: &mut u32) {
    *spins += 1;
    if *spins < 1000 { std::hint::spin_loop() } else { thread::sleep(Duration::from_micros(5)) }
}

impl Status {
    fn let_others_lock(&self) {
        let mut spins = 0;
        while self.want_lock.load(Relaxed) > 0 {
            wait_a_little(&mut spins);
        }
    }

    fn working(&self) -> bool {
        self.submitted.load(SeqCst) != self.done.load(Acquire)
    }

    fn irq_inputs(&self) -> IrqInputs {
        IrqInputs {
            pending: self.pending.load(Relaxed),
            enabled: self.enabled.load(Relaxed),
            vblank_at: self.vblank_at.load(Relaxed),
            alarm_at: self.alarm_at.load(Relaxed),
            overlay_at: self.overlay_at.load(Relaxed),
        }
    }

    /// Copies what lock-free readers need out of `g`; true if the interrupt inputs changed.
    fn publish(&self, g: &GeForce) -> bool {
        self.get.store((g.fifo_channel() as u64) << 32 | g.reg(CACHE1_DMA_GET) as u64, Release);
        self.graph_busy.store(g.graph.busy(), Release);
        self.frame_ns.store(g.frame_ns, Relaxed);
        self.waits_for_vblank.store(g.graph.waits_for_vblank(), Relaxed);
        let new = g.irq_inputs();
        let changed = new != self.irq_inputs();
        self.pending.store(new.pending, Relaxed);
        self.enabled.store(new.enabled, Relaxed);
        self.vblank_at.store(new.vblank_at, Relaxed);
        self.alarm_at.store(new.alarm_at, Relaxed);
        self.overlay_at.store(new.overlay_at, Relaxed);
        changed
    }

    fn take_posted_put(&self, g: &mut GeForce) {
        if self.posted_put.load(Relaxed) & POSTED != 0 {
            let v = self.posted_put.swap(0, AcqRel);
            g.set_channel_put((v >> 32) as u32 & 0x1f, v as u32);
        }
    }

    /// Waits until the worker has done what it can with everything submitted so far.
    fn drain(&self) {
        if !self.working() {
            return;
        }
        self.wake_worker();
        let mut g = self.idle_lock.lock().unwrap_or_else(PoisonError::into_inner);
        while self.working() {
            g = self.idle.wait(g).unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn submit(&self) {
        self.submitted.fetch_add(1, SeqCst);
        self.wake_worker();
    }

    fn wake_worker(&self) {
        std::sync::atomic::fence(SeqCst);
        if self.sleeping.load(SeqCst)
            && let Some(t) = self.worker.get()
        {
            t.unpark();
        }
    }
}

/// A register access that has to wait until the worker lets go of the card.
pub struct CardWait {
    core: Arc<Mutex<GeForce>>,
    st: Arc<Status>,
}

impl CardWait {
    pub fn wait(self) -> CardTurn {
        self.st.want_lock.fetch_add(1, SeqCst);
        drop(self.core.lock().unwrap_or_else(PoisonError::into_inner));
        CardTurn(self.st)
    }
}

/// Keeps the worker from taking the card again until the access is done.
pub struct CardTurn(Arc<Status>);

impl Drop for CardTurn {
    fn drop(&mut self) {
        self.0.want_lock.fetch_sub(1, SeqCst);
    }
}

/// A GeForce, as the board sees it.
pub struct Card {
    core: Arc<Mutex<GeForce>>,
    st: Arc<Status>,
    worker: Option<JoinHandle<()>>,
    vram: *mut u8,
    vram_size: usize,
    /// The pages the NV2A wrote.
    written: Option<Arc<WrittenPages>>,
    rom: Vec<u8>,
    tracing: bool,
    config_writes: Vec<ConfigWrite>,
    /// Live display refreshes skipped in a row because the card was busy.
    skipped: u32,
}

// `vram` points into the VRAM of `core`, which never moves.
unsafe impl Send for Card {}

impl Card {
    pub fn new(rom: Vec<u8>) -> Self {
        Self::with_core(GeForce::new(rom))
    }

    /// The Xbox's GPU, which works in the machine's memory.
    ///
    /// # Safety
    /// The `len` bytes at `ram`, 64 or 128 MiB on a 16 KiB boundary, must stay
    /// valid and in place until the card is dropped. The card's thread and
    /// Metal read and write them at any time.
    pub unsafe fn nv2a(ram: *mut u8, len: usize) -> Self {
        // SAFETY: as the caller says.
        Self::with_core(unsafe { GeForce::nv2a(ram, len) })
    }

    fn with_core(mut g: GeForce) -> Self {
        let (vram, vram_size) = (g.vram_mut().as_mut_ptr(), g.vram_size());
        let (rom, written) = (g.rom().to_vec(), g.written.clone());
        let st = Arc::new(Status::default());
        st.publish(&g);
        let core = Arc::new(Mutex::new(g));
        Card { core, st, worker: None, vram, vram_size, written, rom, tracing: false, config_writes: Vec::new(), skipped: 0 }
    }

    pub fn is_nv2a(&self) -> bool {
        self.written.is_some()
    }

    /// Whether `take_written` has something.
    pub fn any_written(&self) -> bool {
        self.written.as_ref().is_some_and(|w| w.any())
    }

    /// Calls `f` with the offset of each page of the machine's memory that the
    /// NV2A wrote since the last call.
    pub fn take_written(&self, f: impl FnMut(usize)) {
        if let Some(w) = &self.written {
            w.drain(f);
        }
    }

    /// Changes how long the picture stays on screen, as the video encoder has it.
    pub fn set_frame_ns(&mut self, ns: u64) {
        let mut g = self.lock();
        g.set_frame_ns(ns);
        self.st.publish(&g);
    }

    fn lock(&self) -> MutexGuard<'_, GeForce> {
        self.st.want_lock.fetch_add(1, SeqCst);
        let g = lock(&self.core, &self.st);
        self.st.want_lock.fetch_sub(1, SeqCst);
        g
    }

    fn try_lock(&self) -> Option<MutexGuard<'_, GeForce>> {
        match self.core.try_lock() {
            Ok(g) => Some(g),
            Err(TryLockError::Poisoned(p)) => Some(p.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        }
    }

    fn lock_within(&self, limit: Duration) -> Option<MutexGuard<'_, GeForce>> {
        self.st.want_lock.fetch_add(1, SeqCst);
        let deadline = Instant::now() + limit;
        let mut spins = 0;
        let g = loop {
            if let Some(g) = self.try_lock() {
                break Some(g);
            }
            if Instant::now() >= deadline {
                break None;
            }
            wait_a_little(&mut spins);
        };
        self.st.want_lock.fetch_sub(1, SeqCst);
        g
    }

    fn threaded(&self) -> bool {
        self.worker.is_some()
    }

    /// Runs the FIFO on a worker thread from now on. `bus` is guest memory as
    /// the worker reaches it; `wake` gets the board to look at the card's
    /// interrupt line after the worker changed it.
    pub fn start_thread(&mut self, bus: Box<dyn BusMemory + Send>, wake: Box<dyn Fn() + Send + Sync>) {
        if self.threaded() {
            return;
        }
        let (core, st) = (self.core.clone(), self.st.clone());
        let handle = thread::Builder::new()
            .name("geforce-fifo".into())
            .spawn(move || {
                interactive_qos();
                let run = std::panic::AssertUnwindSafe(|| worker(&core, &st, bus, wake));
                if std::panic::catch_unwind(run).is_err() {
                    std::process::abort();
                }
            })
            .expect("cannot start the GeForce's FIFO thread");
        let _ = self.st.worker.set(handle.thread().clone());
        self.worker = Some(handle);
        self.st.submit();
    }

    /// Stops the worker thread after the work posted so far; the FIFO runs on
    /// the caller's thread again.
    pub fn stop_thread(&mut self) {
        let Some(handle) = self.worker.take() else { return };
        self.st.drain();
        self.st.stop.store(true, SeqCst);
        handle.thread().unpark();
        let _ = handle.join();
        self.st.stop.store(false, SeqCst);
    }

    /// What an access to the register at `off` would wait for, if it would.
    pub fn wait_for(&self, off: u32, write: bool) -> Option<CardWait> {
        if !self.threaded() || self.tracing {
            return None;
        }
        let fast = if write { self.can_post(off) } else { self.fast_read(off).is_some() };
        (!fast && self.try_lock().is_none()).then(|| CardWait { core: self.core.clone(), st: self.st.clone() })
    }

    pub fn set_trace(&mut self, out: Box<dyn std::io::Write + Send>) {
        self.tracing = true;
        self.lock().set_trace(out);
    }

    /// Draws 3D with Metal from now on, if this Mac can.
    pub fn use_metal(&mut self) -> bool {
        let vram = unsafe { std::slice::from_raw_parts_mut(self.vram, self.vram_size) };
        // The engine and VRAM belong to `GeForce`, which drops the engine first.
        unsafe { self.lock().graph.engine_mut().start_metal(vram) }
    }

    pub fn describe(&self) -> String {
        let g = self.lock();
        let mode = g.mode().map_or("vga".into(), |m| format!("{}x{}x{} at {:#x}", m.width, m.height, m.bits, m.offset));
        let s = g.graph.stats();
        let name = if self.is_nv2a() { "nv2a" } else { "geforce" };
        let mut text = format!(
            "{name}: {mode} | methods {} unknown {} 2d {} flips {} | 3d draws {} cpu {} uploads {} submits {} waits {}",
            g.graph.methods, g.graph.unknown, g.graph.blits, g.graph.flips, s.draws, s.cpu_draws, s.uploads, s.submits, s.waits
        );
        if let Some((method, data)) = s.last_ignored {
            text += &format!(" ignored {} (last {method:#06x} = {data:#x})", s.ignored);
        }
        text += &g.describe_fifo();
        if self.threaded() {
            text += &format!(" | fifo thread kicks {}", self.st.submitted.load(Relaxed));
        }
        text
    }

    pub fn set_time(&self, now_ns: u64) {
        self.st.now_ns.store(now_ns, Relaxed);
    }

    /// Level of the card's INTA line.
    pub fn irq(&self) -> bool {
        self.st.irq_inputs().level(self.st.now_ns.load(Relaxed))
    }

    /// When the clock alone raises the interrupt line, or lets drawing go on.
    pub fn next_event_ns(&self) -> Option<u64> {
        let now = self.st.now_ns.load(Relaxed);
        let length = self.st.frame_ns.load(Relaxed);
        let frame = self.st.waits_for_vblank.load(Relaxed).then(|| (now / length + 1) * length);
        self.st.irq_inputs().next(now).into_iter().chain(frame).min()
    }

    /// True once after the worker thread changed the interrupt line's inputs.
    pub fn take_irq_change(&self) -> bool {
        self.st.irq_changed.swap(false, AcqRel)
    }

    /// True when `poll` has something to do, or the interrupt line changed.
    pub fn wants_poll(&self) -> bool {
        self.st.irq_changed.load(Acquire)
            || (!self.threaded() && (self.st.graph_busy.load(Acquire) || self.st.waits_for_vblank.load(Relaxed)))
    }

    /// Goes on with work that waited, if there is no worker thread.
    pub fn poll(&mut self, mem: &mut dyn BusMemory) {
        if !self.threaded() {
            let mut g = self.lock();
            run_all(&mut g, mem);
            self.st.publish(&g);
        }
    }

    /// Runs everything posted and waits for the GPU, as a save state needs.
    pub fn finish(&mut self, mem: &mut dyn BusMemory) {
        self.st.drain();
        let mut g = self.lock();
        g.graph_sync(mem);
        self.st.publish(&g);
    }

    pub fn reset(&mut self) {
        self.st.drain();
        let mut g = self.lock();
        g.reset();
        self.st.publish(&g);
    }

    /// The PCI configuration space changed.
    pub fn set_config(&mut self, config: [u8; 256]) {
        self.lock().config = config;
    }

    /// Writes to the configuration space through the registers since the last call.
    pub fn take_config_writes(&mut self) -> Vec<ConfigWrite> {
        std::mem::take(&mut self.config_writes)
    }

    pub fn rom(&self) -> &[u8] {
        &self.rom
    }

    /// VRAM, read without synchronising with the engines, as the guest's own mapping of it does.
    pub fn vram(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.vram, self.vram_size) }
    }

    pub fn vram_mut(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.vram, self.vram_size) }
    }

    /// Where VRAM lives in host memory, for mapping it into a VM.
    pub fn vram_ptr(&self) -> *mut u8 {
        self.vram
    }

    pub fn with_vga<R>(&mut self, f: impl FnOnce(&mut vga::Vga) -> R) -> R {
        f(self.lock().vga())
    }

    /// Notes that the guest wrote VRAM through a direct mapping.
    pub fn mark_changed(&self) {
        self.st.fb_written.store(true, Relaxed);
    }

    /// Lets the worker thread hand pictures it finishes to `f` instead of
    /// making live refreshes wait for the GPU.
    pub fn set_presenter(&mut self, f: Presenter) {
        *self.st.presenter.lock().unwrap_or_else(PoisonError::into_inner) = Some(f);
    }

    /// The picture if it may have changed since the last call, for the display
    /// refresh on the emulation thread. While the card is busy it returns None,
    /// so the guest does not wait for it, and catches up later.
    pub fn render_live(&mut self, out: &mut Vec<u32>) -> Option<(u32, u32)> {
        let written = self.st.fb_written.swap(false, Relaxed);
        let deferred = self.threaded() && self.st.presenter.lock().unwrap_or_else(PoisonError::into_inner).is_some();
        let wait = self.skipped >= MAX_SKIPPED_REFRESHES && !deferred;
        let (frame, skipped) = {
            let guard = if wait { self.lock_within(REFRESH_LOCK_WAIT) } else { self.try_lock() };
            match guard {
                None => {
                    self.st.fb_written.fetch_or(written, Relaxed);
                    (None, true)
                }
                Some(mut g) => {
                    g.now_ns = self.st.now_ns.load(Relaxed);
                    let known = written || self.skipped > 0;
                    let changed = if g.is_nv2a() {
                        let known = g.vga().take_touched() || known;
                        g.picture_changed(known)
                    } else {
                        g.vga().take_changed() || known
                    };
                    if !changed {
                        (None, false)
                    } else {
                        match g.render_unless_drawing(out, wait) {
                            Some(frame) => (frame, false),
                            None if deferred => {
                                self.st.present_wanted.store(true, Release);
                                self.st.wake_worker();
                                (None, false)
                            }
                            None => (None, true),
                        }
                    }
                }
            }
        };
        self.skipped = if skipped { self.skipped + 1 } else { 0 };
        frame
    }

    /// Draws the current picture into `out` as 0x00RRGGBB pixels.
    pub fn render(&mut self, out: &mut Vec<u32>) -> Option<(u32, u32)> {
        self.lock().render_unless_drawing(out, true).flatten()
    }

    pub fn vga_io_read(&mut self, port: u16, size: u8) -> u32 {
        let mut g = self.lock();
        let v = g.vga_read(port, size);
        self.st.publish(&g);
        v
    }

    pub fn vga_io_write(&mut self, port: u16, size: u8, v: u32, mem: &mut dyn BusMemory) {
        let mut g = self.lock();
        g.vga_write(port, size, v);
        let writes = self.after_write(g, mem);
        self.config_writes.extend(writes);
    }

    fn fast_read(&self, off: u32) -> Option<u32> {
        match off & (MMIO_SIZE - 1) {
            PGRAPH_STATUS if self.st.graph_busy.load(Acquire) || self.st.working() => Some(1),
            o if o >= USER && o & 0xffff == 0x44 => {
                let v = self.st.get.load(Acquire);
                (v >> 32 == (o - USER) as u64 >> 16).then_some(v as u32)
            }
            _ => None,
        }
    }

    /// Whether a write is a new DMA_PUT that the worker can pick up by itself.
    fn can_post(&self, off: u32) -> bool {
        let posted = self.st.posted_put.load(Relaxed);
        GeForce::put_register(off & (MMIO_SIZE - 1))
            .is_some_and(|ch| self.st.get.load(Relaxed) >> 32 == ch as u64 && (posted == 0 || posted >> 32 & 0x1f == ch as u64))
    }

    pub fn mmio_read(&mut self, off: u32, size: u8) -> u32 {
        if self.threaded()
            && size == 4
            && !self.tracing
            && let Some(v) = self.fast_read(off)
        {
            return v;
        }
        let mut g = self.lock();
        let v = g.access(off, size, None);
        self.st.publish(&g);
        v
    }

    /// Writes a register. `mem` is what the card reaches by bus mastering when
    /// commands run on the caller's thread.
    pub fn mmio_write(&mut self, off: u32, size: u8, v: u32, mem: &mut dyn BusMemory) {
        if self.threaded() && size == 4 && !self.tracing && self.can_post(off) {
            let ch = ((off & (MMIO_SIZE - 1)) - USER) >> 16;
            self.st.posted_put.store(POSTED | (ch as u64) << 32 | v as u64, Release);
            return self.st.submit();
        }
        let mut g = self.lock();
        g.access(off, size, Some(v));
        let writes = self.after_write(g, mem);
        self.config_writes.extend(writes);
    }

    fn after_write(&self, mut g: MutexGuard<'_, GeForce>, mem: &mut dyn BusMemory) -> Vec<ConfigWrite> {
        let config_writes = std::mem::take(&mut g.config_writes);
        let fifo = std::mem::take(&mut g.fifo_touched);
        if fifo && !self.threaded() {
            run_all(&mut g, mem);
        }
        self.st.publish(&g);
        drop(g);
        if fifo && self.threaded() {
            self.st.submit();
        }
        config_writes
    }
}

fn run_all(g: &mut GeForce, mem: &mut dyn BusMemory) {
    while g.fifo_step(mem) {}
    g.graph.flush();
}

impl Drop for Card {
    fn drop(&mut self) {
        self.stop_thread();
    }
}

impl snapshot::Snap for Card {
    const SCHEMA: u64 = GeForce::SCHEMA;

    fn save(&self, w: &mut snapshot::Writer) {
        self.st.drain();
        self.lock().save(w);
    }

    fn load(&mut self, r: &mut snapshot::Reader<'_>) -> snapshot::Result<()> {
        self.st.drain();
        let mut g = self.lock();
        g.graph.engine_mut().reset();
        g.load(r)?;
        g.fifo.forget_fetched();
        g.vga().mark_changed();
        self.st.publish(&g);
        drop(g);
        self.st.submit();
        if !self.threaded() {
            self.st.done.store(self.st.submitted.load(SeqCst), Release);
        }
        Ok(())
    }
}

// The guest waits on this thread, so it belongs on a performance core.
#[cfg(target_os = "macos")]
fn interactive_qos() {
    const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;
    unsafe extern "C" {
        fn pthread_set_qos_class_self_np(class: u32, relative_priority: i32) -> i32;
    }
    unsafe { pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0) };
}

#[cfg(not(target_os = "macos"))]
fn interactive_qos() {}

fn lock<'a>(core: &'a Mutex<GeForce>, st: &Status) -> MutexGuard<'a, GeForce> {
    let mut g = core.lock().unwrap_or_else(PoisonError::into_inner);
    g.now_ns = st.now_ns.load(Relaxed);
    st.take_posted_put(&mut g);
    g
}

/// Hands the shown picture to the presenter once nothing still draws into it,
/// or after waiting for that if `wait` says so.
fn present(g: &mut GeForce, st: &Status, picture: &mut Vec<u32>, wait: bool) {
    if !st.present_wanted.load(Acquire) {
        return;
    }
    let Some(frame) = g.render_unless_drawing(picture, wait) else { return };
    st.present_wanted.store(false, Release);
    if let Some((w, h)) = frame
        && let Some(p) = st.presenter.lock().unwrap_or_else(PoisonError::into_inner).as_mut()
    {
        p(picture, w, h);
    }
}

fn worker(core: &Mutex<GeForce>, st: &Status, mut bus: Box<dyn BusMemory + Send>, wake: Box<dyn Fn() + Send + Sync>) {
    let bus = &mut *bus;
    let publish = |g: &GeForce| {
        if st.publish(g) {
            st.irq_changed.store(true, Release);
            wake();
        }
    };
    let mut picture = Vec::new();
    let mut idle_since: Option<Instant> = None;
    let mut unshown: Option<Instant> = None;
    while !st.stop.load(Acquire) {
        let target = st.submitted.load(SeqCst);
        let fresh = target != st.done.load(Relaxed);
        let mut g = lock(core, st);
        let mut steps = 0;
        while g.fifo_step(bus) {
            steps += 1;
            if steps % SLICE == 0 || st.want_lock.load(Relaxed) > 0 {
                publish(&g);
                drop(g);
                st.let_others_lock();
                g = lock(core, st);
            }
        }
        if steps > 0 {
            g.graph.flush();
        }
        publish(&g);
        let waits = g.fifo_waits();
        if st.present_wanted.load(Acquire) {
            let overdue = unshown.get_or_insert_with(Instant::now).elapsed() >= PRESENT_WAIT;
            present(&mut g, st, &mut picture, overdue);
        }
        if !st.present_wanted.load(Acquire) {
            unshown = None;
        }
        drop(g);
        if fresh {
            {
                let _l = st.idle_lock.lock().unwrap_or_else(PoisonError::into_inner);
                st.done.store(target, Release);
            }
            st.idle.notify_all();
        }
        if steps > 0 || fresh {
            idle_since = None;
        }
        if waits || st.present_wanted.load(Acquire) {
            sleep(st, Some(POLL));
            continue;
        }
        let since = *idle_since.get_or_insert_with(Instant::now);
        while since.elapsed() < SPIN && !st.working() && !st.stop.load(Relaxed) {
            std::hint::spin_loop();
        }
        if !st.working() {
            sleep(st, None);
        }
    }
}

/// Parks the worker until it has work, or for `limit`.
fn sleep(st: &Status, limit: Option<Duration>) {
    st.sleeping.store(true, SeqCst);
    if !st.working() && !st.stop.load(SeqCst) && (limit.is_some() || !st.present_wanted.load(SeqCst)) {
        match limit {
            Some(t) => thread::park_timeout(t),
            None => thread::park(),
        }
    }
    st.sleeping.store(false, SeqCst);
}

/// Runs what a caller without a board needs, for tests.
#[cfg(test)]
impl Card {
    pub(crate) fn write(&mut self, off: u32, v: u32) {
        self.mmio_write(off, 4, v, &mut NoBus);
    }
}

#[cfg(not(test))]
const _: NoBus = NoBus;
