//! The side of the card the guest talks to: the memory map, status, video
//! timing and the queue to the thread that draws.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering::*, fence};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle, Thread};
use std::time::{Duration, Instant};

use snapshot::{Reader, Result, Snap, Writer};

use crate::cmdfifo::chips;
use crate::dac::{Dac, Timing};
use crate::engine::{Engine, Table};
use crate::regs::*;
use crate::window::{Stall, Window};

/// Entries in the queue. The guest can have 64K words of command FIFO under
/// way and must not stop on them while a buffer swap waits for its blank.
const RING: usize = 1 << 17;
/// How long the drawing thread looks for more work before it sleeps.
const SPIN: Duration = Duration::from_micros(50);
/// How long a small batch waits for more triangles.
const GATHER: Duration = Duration::from_micros(30);
/// How long the drawing thread sleeps, at least and at most, between looks at
/// the command FIFO's window, which cannot wake it.
const WINDOW_NAP: (Duration, Duration) = (Duration::from_micros(20), Duration::from_millis(1));
/// Queue entries handled before the drawing thread lets others at the engine.
const SLICE: usize = 512;

/// Where the command FIFO is in the card's memory range.
pub const FIFO_WINDOW: u32 = 0x20_0000;

const DRIVES_MONITOR: u32 = 0;
const INIT_WRITES: u32 = 0;
const INIT_READS_DAC: u32 = 2;
const INIT_INTERRUPT: u32 = 20;
const INTR_VSYNC_START: u32 = 2;
const INTR_VSYNC_END: u32 = 3;
const INTR_USER: u32 = 5;

/// Takes a finished picture as 0x00RRGGBB with its width and height.
pub type Presenter = Box<dyn FnMut(&mut Vec<u32>, u32, u32) + Send>;

#[derive(Clone, Copy)]
enum Kind {
    Register,
    Fifo,
    Lfb,
    Texture,
}

fn entry(kind: Kind, at: u32, bytes: u32, v: u32) -> u64 {
    v as u64 | (at as u64) << 32 | (bytes as u64) << 56 | (kind as u64) << 60
}

#[derive(Default)]
struct Picture {
    pixels: Vec<u32>,
    size: (usize, usize),
}

struct Shared {
    engine: Mutex<Engine>,
    window: Window,
    ring: Box<[AtomicU64]>,
    /// Entries put in, taken out, and finished with their drawing done.
    tail: AtomicUsize,
    head: AtomicUsize,
    done: AtomicUsize,
    vblanks: AtomicU32,
    pending_swaps: AtomicU32,
    front: AtomicU32,
    fifo_read: AtomicU32,
    fifo_depth: AtomicU32,
    fifo_holes: AtomicU32,
    /// `userIntrCMD` data with bit 31 set until the front takes it.
    user_interrupt: AtomicU32,
    /// The guest waits for the drawing to finish.
    hurry: AtomicBool,
    /// Swaps do not wait for their vertical blank.
    force: AtomicBool,
    sleeping: AtomicBool,
    /// The sleeping thread wants to know about the next vertical blank.
    wants_vblank: AtomicBool,
    stop: AtomicBool,
    showing: AtomicBool,
    picture: Mutex<Picture>,
    serial: AtomicU64,
    presenter: Mutex<Option<Presenter>>,
    wake: Mutex<Option<Box<dyn Fn() + Send>>>,
    idle_lock: Mutex<()>,
    idle: Condvar,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A 3dfx Voodoo 2 with 4 MB of frame buffer and 2x4 MB of texture memory.
pub struct Voodoo {
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
    thread: Thread,
    front: Front,
}

/// What only the guest's side uses.
#[derive(Snap)]
struct Front {
    /// The registers that take effect outside the drawing pipeline.
    regs: Table<u32, 256>,
    init_enable: u32,
    dac: Dac,
    timing: Timing,
    /// When the frame with vertical blank 0 began, and how many blanks have
    /// started since.
    epoch_ns: u64,
    blanks: u64,
    interrupt: bool,
}

impl Default for Front {
    fn default() -> Self {
        let mut regs = Table::default();
        for (reg, v) in DEFAULTS {
            regs[reg] = v;
        }
        Front { regs, init_enable: 0, dac: Dac::default(), timing: Timing::default(), epoch_ns: 0, blanks: 0, interrupt: false }
    }
}

const DEFAULTS: [(usize, u32); 8] = [
    (FBI_INIT0, 0x1c10),
    (FBI_INIT1, 0x0020_1102),
    (FBI_INIT2, 0x8000_0040),
    (FBI_INIT3, 0x001e_4040),
    (FBI_INIT4, 0x0000_0001),
    (FBI_INIT5, 0x0840_8000),
    (FBI_INIT6, 0),
    (FBI_INIT7, 0),
];

fn fresh_engine() -> Engine {
    let mut e = Engine::new();
    DEFAULTS.iter().for_each(|&(reg, v)| e.write_direct(reg, v));
    e
}

impl Default for Voodoo {
    fn default() -> Self {
        Voodoo::new()
    }
}

impl Voodoo {
    pub fn new() -> Voodoo {
        let shared = Arc::new(Shared {
            engine: Mutex::new(fresh_engine()),
            window: Window::new(),
            ring: (0..RING).map(|_| AtomicU64::new(0)).collect(),
            tail: AtomicUsize::new(0),
            head: AtomicUsize::new(0),
            done: AtomicUsize::new(0),
            vblanks: AtomicU32::new(0),
            pending_swaps: AtomicU32::new(0),
            front: AtomicU32::new(0),
            fifo_read: AtomicU32::new(0),
            fifo_depth: AtomicU32::new(0),
            fifo_holes: AtomicU32::new(0),
            user_interrupt: AtomicU32::new(0),
            hurry: AtomicBool::new(false),
            force: AtomicBool::new(false),
            sleeping: AtomicBool::new(false),
            wants_vblank: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            showing: AtomicBool::new(false),
            picture: Mutex::default(),
            serial: AtomicU64::new(0),
            presenter: Mutex::new(None),
            wake: Mutex::new(None),
            idle_lock: Mutex::new(()),
            idle: Condvar::new(),
        });
        let worker = {
            let shared = shared.clone();
            thread::Builder::new().name("voodoo".into()).spawn(move || shared.work()).expect("cannot start the Voodoo thread")
        };
        Voodoo { shared, thread: worker.thread().clone(), worker: Some(worker), front: Front::default() }
    }

    /// Hands each new picture to `p` from the drawing thread, while the card
    /// drives the monitor.
    pub fn set_presenter(&mut self, p: Presenter) {
        *lock(&self.shared.presenter) = Some(p);
    }

    /// `wake` is called from the drawing thread when an interrupt waits for
    /// [`Voodoo::tick`].
    pub fn set_wake(&mut self, wake: Box<dyn Fn() + Send>) {
        *lock(&self.shared.wake) = Some(wake);
    }

    /// The `initEnable` register in PCI configuration space.
    pub fn set_init_enable(&mut self, v: u32) {
        self.front.init_enable = v;
    }

    /// Whether the card drives the monitor instead of passing the main
    /// display card's picture through.
    pub fn showing(&self) -> bool {
        bit(self.front.regs[FBI_INIT0], DRIVES_MONITOR)
    }

    /// Memory that takes the guest's writes to the command FIFO, with its
    /// size: as good as writing at offset [`FIFO_WINDOW`], and without the
    /// cost of a call for each word. `None` while the FIFO is off.
    pub fn fifo_window(&self) -> Option<(*mut u8, usize)> {
        self.shared.window.memory()
    }

    /// The level of the interrupt pin.
    pub fn interrupt(&self) -> bool {
        self.front.interrupt && bit(self.front.init_enable, INIT_INTERRUPT)
    }

    /// The picture on the monitor now.
    pub fn picture(&self, out: &mut Vec<u32>) -> (usize, usize) {
        let mut e = lock(&self.shared.engine);
        e.flush();
        e.picture(out)
    }

    /// The last picture the drawing thread finished, unless the caller has
    /// it: `seen` is the number of the last one taken.
    pub fn new_picture(&self, seen: &mut u64, out: &mut Vec<u32>) -> Option<(usize, usize)> {
        let serial = self.shared.serial.load(Acquire);
        if std::mem::replace(seen, serial) == serial {
            return None;
        }
        let p = lock(&self.shared.picture);
        out.clone_from(&p.pixels);
        Some(p.size)
    }

    pub fn read(&mut self, off: u32, size: u8, now_ns: u64) -> u32 {
        let at = off >> 2 & 0x3f_ffff;
        let v = match at >> 20 {
            0 => self.read_register(bits(at, 0, 8) as usize, now_ns),
            1 => {
                self.sync(now_ns);
                lock(&self.shared.engine).lfb_read(at & 0xf_ffff)
            }
            _ => !0,
        };
        let v = v >> (8 * (off & 3));
        if size < 4 { bits(v, 0, 8 * size as u32) } else { v }
    }

    fn read_register(&mut self, reg: usize, now_ns: u64) -> u32 {
        let f = &self.front;
        match reg {
            STATUS => self.status(now_ns),
            INTR_CTRL => {
                self.advance(now_ns);
                self.front.regs[INTR_CTRL]
            }
            V_RETRACE => self.line(now_ns).0,
            HV_RETRACE => {
                let (line, part) = self.line(now_ns);
                let h = f.regs[H_SYNC];
                line | (part * (bits(h, 0, 9) + bits(h, 16, 11)) / 1000) << 16
            }
            CMDFIFO_RD_PTR => {
                self.wake();
                self.shared.fifo_read.load(Acquire)
            }
            CMDFIFO_DEPTH => {
                let waiting = !self.shared.window.drained(false) as u32;
                (self.shared.fifo_depth.load(Acquire) + waiting).min(0xffff)
            }
            CMDFIFO_HOLES => self.shared.fifo_holes.load(Acquire),
            FBI_INIT2 if bit(f.init_enable, INIT_READS_DAC) => f.dac.result,
            _ if !is_queued(reg) => f.regs[reg],
            _ => {
                self.sync(now_ns);
                lock(&self.shared.engine).read(reg)
            }
        }
    }

    fn busy(&self) -> bool {
        let s = &self.shared;
        !s.finished(s.tail.load(Relaxed)) || s.fifo_depth.load(Acquire) != 0
    }

    fn status(&mut self, now_ns: u64) -> u32 {
        self.advance(now_ns);
        let s = &self.shared;
        let busy = self.busy();
        if busy {
            s.hurry.store(true, Release);
            self.wake();
        }
        let s = &self.shared;
        let used = (s.tail.load(Relaxed) - s.head.load(Acquire)).min(0xffff) as u32;
        let shown = self.line(now_ns).0 != 0;
        0x3f | (shown as u32) << 6
            | (if busy { 7 } else { 0 }) << 7
            | s.front.load(Acquire) << 10
            | (0xffff - used) << 12
            | s.pending_swaps.load(Acquire).min(7) << 28
            | (self.front.interrupt as u32) << 31
    }

    /// The line being drawn, counted from 1, or 0 in the vertical blank; and
    /// how far along it is, in thousandths.
    fn line(&self, now_ns: u64) -> (u32, u32) {
        let t = &self.front.timing;
        let (line, part) = t.position(now_ns.saturating_sub(self.front.epoch_ns));
        (if line < t.visible { line + 1 } else { 0 }, part)
    }

    pub fn write(&mut self, off: u32, size: u8, v: u32, now_ns: u64) {
        let at = off >> 2 & 0x3f_ffff;
        let v = v << (8 * (off & 3));
        let bytes = (0xf >> (4 - size as u32)) << (off & 3) & 0xf;
        match at >> 20 {
            0 => self.write_register(at, v, now_ns),
            1 => self.push(Kind::Lfb, at & 0xf_ffff, bytes, v, now_ns),
            _ => self.push(Kind::Texture, at & 0x1f_ffff, bytes, v, now_ns),
        }
    }

    fn write_register(&mut self, at: u32, v: u32, now_ns: u64) {
        let fifo = bit(self.front.regs[FBI_INIT7], 8);
        let alternate = bit(at, 19);
        if alternate && fifo {
            let v = if bit(at, 16) { v.swap_bytes() } else { v };
            if self.shared.window.is_on() {
                self.shared.window.write(at as usize & 0xffff, v);
                return self.wake();
            }
            return self.push(Kind::Fifo, at & 0xffff, 0xf, v, now_ns);
        }
        let v = if bit(at, 18) && bit(self.front.regs[FBI_INIT0], 3) { v.swap_bytes() } else { v };
        let mut reg = bits(at, 0, 8) as usize;
        if alternate && bit(self.front.regs[FBI_INIT3], 0) {
            reg = remapped(reg);
        }
        if !is_queued(reg) {
            if chips(at) & CHIP_FBI != 0 {
                self.write_direct(reg, v, now_ns);
            }
            return;
        }
        if reg == SWAPBUFFER_CMD {
            self.shared.pending_swaps.fetch_add(1, AcqRel);
        }
        // With the command FIFO on, a swap written here only counts as
        // pending: the command itself comes through the FIFO.
        if !fifo {
            self.push(Kind::Register, at & 0xf00 | reg as u32, 0xf, v, now_ns);
        }
    }

    fn write_direct(&mut self, reg: usize, v: u32, now_ns: u64) {
        let mut v = if width(reg) < 32 { bits(v, 0, width(reg)) } else { v };
        match reg {
            INTR_CTRL => {
                if bit(v, 31) {
                    self.front.interrupt = false;
                }
                self.front.regs[reg] = v & !(1 << 31);
            }
            CMDFIFO_BASE_ADDR..=CMDFIFO_HOLES => {
                self.sync(now_ns);
                self.front.regs[reg] = v;
                let mut e = lock(&self.shared.engine);
                e.fifo_register(reg, v);
                self.shared.restart_window(&e);
                self.shared.publish(&mut e);
            }
            DAC_DATA => {
                self.front.dac.command(v);
                self.retime(now_ns);
            }
            CLUT_DATA => {
                if !bit(self.front.regs[FBI_INIT1], 8) {
                    self.sync(now_ns);
                    lock(&self.shared.engine).write_clut(v);
                }
            }
            FBI_INIT0..=FBI_INIT3 | FBI_INIT4 | FBI_INIT5..=FBI_INIT7 => {
                if !bit(self.front.init_enable, INIT_WRITES) {
                    return;
                }
                // Straps and the memory type come from the board.
                v &= match reg {
                    FBI_INIT3 => !0x700,
                    FBI_INIT5 => !0x1e0,
                    FBI_INIT7 => !0xff,
                    _ => !0,
                };
                self.sync(now_ns);
                self.front.regs[reg] = v;
                let mut e = lock(&self.shared.engine);
                e.write_direct(reg, v);
                if reg == FBI_INIT0 && bit(v, 1) {
                    self.front.regs[FBI_INIT7] &= !(1 << 8);
                    e.write_direct(FBI_INIT7, self.front.regs[FBI_INIT7]);
                    e.reset();
                    self.shared.pending_swaps.store(0, Release);
                }
                self.shared.restart_window(&e);
                self.shared.publish(&mut e);
                drop(e);
                self.shared.showing.store(self.showing(), Release);
            }
            _ => {
                self.sync(now_ns);
                self.front.regs[reg] = v;
                lock(&self.shared.engine).write_direct(reg, v);
                self.retime(now_ns);
            }
        }
        self.wake();
    }

    fn retime(&mut self, now_ns: u64) {
        self.advance(now_ns);
        let f = &mut self.front;
        let t = Timing::new(f.regs[H_SYNC], f.regs[V_SYNC], f.regs[VIDEO_DIMENSIONS], &f.dac);
        if t != f.timing {
            (f.timing, f.epoch_ns, f.blanks) = (t, now_ns, 0);
        }
    }

    fn wake(&self) {
        if self.shared.sleeping.load(SeqCst) {
            self.thread.unpark();
        }
    }

    fn push(&mut self, kind: Kind, at: u32, bytes: u32, v: u32, now_ns: u64) {
        // What the guest wrote to the FIFO before comes first.
        if !self.shared.window.drained(false) {
            self.wait(now_ns, |s| s.window.drained(false));
        }
        let s = &self.shared;
        let tail = s.tail.load(Relaxed);
        if tail - s.head.load(Acquire) >= RING {
            self.wait(now_ns, |s| tail - s.head.load(Acquire) < RING);
        }
        let s = &self.shared;
        s.ring[tail % RING].store(entry(kind, at, bytes, v), Relaxed);
        s.tail.store(tail + 1, SeqCst);
        fence(SeqCst);
        self.wake();
    }

    /// Waits until everything the guest sent is drawn.
    fn sync(&mut self, now_ns: u64) {
        let tail = self.shared.tail.load(Relaxed);
        if !self.shared.finished(tail) {
            self.wait(now_ns, |s| s.finished(tail));
        }
    }

    /// Waits for the drawing thread. Vertical blanks keep coming meanwhile,
    /// since the thread may wait for one itself.
    fn wait(&mut self, now_ns: u64, ready: impl Fn(&Shared) -> bool) {
        let start = Instant::now();
        while !ready(&self.shared) {
            self.shared.hurry.store(true, Release);
            let waited = start.elapsed();
            self.advance(now_ns + waited.as_nanos() as u64);
            self.wake();
            if waited < SPIN {
                std::hint::spin_loop();
                continue;
            }
            let g = lock(&self.shared.idle_lock);
            if !ready(&self.shared) {
                let _ = self.shared.idle.wait_timeout(g, Duration::from_micros(500));
            }
        }
    }

    /// Counts the vertical blanks up to `now_ns`.
    fn advance(&mut self, now_ns: u64) {
        let f = &mut self.front;
        let into = now_ns.saturating_sub(f.epoch_ns);
        let first = f.timing.visible_ns();
        let blanks = if into < first { 0 } else { (into - first) / f.timing.frame_ns + 1 };
        let s = &self.shared;
        if blanks > f.blanks {
            let new = (blanks - f.blanks).min(1000) as u32;
            f.blanks = blanks;
            s.vblanks.fetch_add(new, SeqCst);
            if s.sleeping.load(SeqCst) && s.wants_vblank.load(SeqCst) {
                self.thread.unpark();
            }
            for n in [INTR_VSYNC_START, INTR_VSYNC_END] {
                if bit(f.regs[INTR_CTRL], n) {
                    f.regs[INTR_CTRL] |= 1 << (n + 6);
                    f.interrupt = true;
                }
            }
        }
        if s.user_interrupt.load(Relaxed) != 0 {
            let v = s.user_interrupt.swap(0, AcqRel);
            if bit(f.regs[INTR_CTRL], INTR_USER) {
                let ctrl = f.regs[INTR_CTRL] & !(0xff << 12);
                f.regs[INTR_CTRL] = ctrl | (v << 10 & 0xff << 12) | 1 << (INTR_USER + 6);
                f.interrupt = true;
            }
        }
    }

    /// Delivers vertical blanks and interrupts due by `now_ns`.
    pub fn tick(&mut self, now_ns: u64) {
        self.advance(now_ns);
    }

    /// When [`Voodoo::tick`] is needed next. `None` while no guest has set
    /// the card up.
    pub fn next_event_ns(&self) -> Option<u64> {
        let f = &self.front;
        let used = f.regs[VIDEO_DIMENSIONS] != 0 || self.shared.tail.load(Relaxed) != 0;
        used.then(|| f.epoch_ns + f.timing.visible_ns() + f.blanks * f.timing.frame_ns)
    }

    /// Finishes everything, swaps that wait for a vertical blank included.
    pub fn settle(&mut self, now_ns: u64) {
        self.shared.force.store(true, Release);
        self.sync(now_ns);
        self.shared.force.store(false, Release);
    }

    /// The card after a PCI reset.
    pub fn reset(&mut self, now_ns: u64) {
        self.settle(now_ns);
        let mut e = lock(&self.shared.engine);
        *e = fresh_engine();
        e.vblanks = self.shared.vblanks.load(Acquire);
        self.shared.pending_swaps.store(0, Release);
        self.shared.restart_window(&e);
        self.shared.publish(&mut e);
        drop(e);
        self.front = Front { epoch_ns: now_ns, ..Front::default() };
        self.shared.showing.store(false, Release);
    }

    /// One line about what the card does, for people.
    pub fn describe(&self) -> String {
        let e = lock(&self.shared.engine);
        let ((w, h), t) = (e.size(), e.totals);
        format!(
            "{}, {w}x{h} at {:.1} Hz, {} triangles, {} pixels, {} swaps",
            if self.showing() { "on the monitor" } else { "passes the picture through" },
            self.front.timing.hz(),
            t.triangles,
            t.pixels,
            t.swaps,
        )
    }

    pub fn schema() -> u64 {
        snapshot::mix(Front::SCHEMA, &[Engine::SCHEMA])
    }

    /// Saves the card. [`Voodoo::settle`] must come first.
    pub fn save(&self, w: &mut Writer) {
        w.put(&self.front);
        w.put(&*lock(&self.shared.engine));
        w.put(&self.shared.pending_swaps.load(Acquire));
        w.put(&self.shared.vblanks.load(Acquire));
    }

    pub fn load(&mut self, r: &mut Reader<'_>, now_ns: u64) -> Result<()> {
        self.settle(now_ns);
        let s = &self.shared;
        r.get(&mut self.front)?;
        let mut e = lock(&s.engine);
        r.get(&mut *e)?;
        e.loaded();
        s.pending_swaps.store(r.u32()?, Release);
        s.vblanks.store(r.u32()?, Release);
        s.restart_window(&e);
        s.publish(&mut e);
        drop(e);
        s.showing.store(self.showing(), Release);
        self.wake();
        Ok(())
    }
}

impl Drop for Voodoo {
    fn drop(&mut self) {
        self.shared.stop.store(true, SeqCst);
        self.thread.unpark();
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

impl Shared {
    /// Whether everything is drawn that the guest sent up to queue entry `tail`.
    fn finished(&self, tail: usize) -> bool {
        self.done.load(Acquire) == tail && self.window.drained(true)
    }

    /// Starts over with the FIFO's window after a change to its registers.
    fn restart_window(&self, e: &Engine) {
        let counts_holes = !bit(e.regs[FBI_INIT7], 10);
        self.window.restart(bit(e.regs[FBI_INIT7], 8) && counts_holes);
        self.window.follow(e);
        self.window.finish();
    }

    /// Copies what the guest polls out of the engine.
    fn publish(&self, e: &mut Engine) {
        self.front.store(e.front_index(), Release);
        self.fifo_read.store(e.fifo.read_pointer(), Release);
        self.fifo_depth.store(e.fifo.depth(), Release);
        self.fifo_holes.store(e.fifo.holes(), Release);
        self.window.follow(e);
        let swapped = std::mem::take(&mut e.swapped);
        if swapped > 0 {
            let _ = self.pending_swaps.try_update(AcqRel, Acquire, |n| Some(n.saturating_sub(swapped)));
        }
        if let Some(v) = e.user_interrupt.take() {
            self.user_interrupt.store(v | 1 << 31, Release);
            if let Some(wake) = lock(&self.wake).as_ref() {
                wake();
            }
        }
    }

    fn run(&self, e: &mut Engine, entry: u64) {
        let (v, at, bytes) = (entry as u32, (entry >> 32) as u32 & 0xff_ffff, (entry >> 56) as u32 & 0xf);
        match entry >> 60 {
            k if k == Kind::Register as u64 => e.write(chips(at), bits(at, 0, 8) as usize, v),
            k if k == Kind::Fifo as u64 => e.fifo_write(at, v),
            k if k == Kind::Lfb as u64 => e.lfb_write(at, v, bytes),
            _ => e.texture_write(at, v),
        }
    }

    fn show(&self, e: &mut Engine) {
        e.flush();
        e.front_dirty = false;
        let mut p = lock(&self.picture);
        p.size = e.picture(&mut p.pixels);
        let (w, h) = p.size;
        if let Some(present) = lock(&self.presenter).as_mut() {
            let mut copy = p.pixels.clone();
            present(&mut copy, w as u32, h as u32);
        }
        self.serial.fetch_add(1, Release);
    }

    /// The drawing thread.
    fn work(&self) {
        interactive_qos();
        let mut head = 0;
        let mut quiet: Option<Instant> = None;
        let mut shown_at = 0;
        let mut stall = Stall::default();
        while !self.stop.load(SeqCst) {
            let mut e = lock(&self.engine);
            let blanks = self.vblanks.load(SeqCst);
            e.vblanks = blanks;
            let waited = e.swap_waits();
            e.try_swap(self.force.load(Acquire));
            if waited && !e.swap_waits() {
                e.run_fifo();
            }
            let from = head;
            let tail = self.tail.load(SeqCst);
            while head != tail && head - from < SLICE && !e.swap_waits() {
                self.run(&mut e, self.ring[head % RING].load(Relaxed));
                head += 1;
            }
            self.head.store(head, Release);
            let hurry = self.hurry.load(Acquire);
            let taken = head == tail && self.window.take(&mut e, &mut stall, hurry, || self.tail.load(SeqCst) != tail) > 0;
            if head != from || taken {
                quiet = None;
            }
            let since = *quiet.get_or_insert_with(Instant::now);
            let empty = head == tail && !taken && !e.swap_waits();
            if empty && (self.hurry.load(Acquire) || since.elapsed() >= GATHER) {
                e.flush();
            }
            self.publish(&mut e);
            if empty && !e.has_work() && (self.done.load(Relaxed) != head || !self.window.finished()) {
                self.hurry.store(false, Release);
                let g = lock(&self.idle_lock);
                self.done.store(head, Release);
                self.window.finish();
                drop(g);
                self.idle.notify_all();
            } else if head != from {
                self.idle.notify_all();
            }
            if e.front_dirty && blanks != shown_at && self.showing.load(Acquire) {
                shown_at = blanks;
                self.show(&mut e);
            }
            let waits = e.swap_waits();
            let wants_vblank = waits || e.front_dirty;
            let gathering = e.has_work();
            drop(e);
            if head != tail && !waits || gathering || since.elapsed() < SPIN {
                std::hint::spin_loop();
                continue;
            }
            self.wants_vblank.store(wants_vblank, SeqCst);
            self.sleeping.store(true, SeqCst);
            let news = self.vblanks.load(SeqCst) != blanks && wants_vblank
                || self.tail.load(SeqCst) != head && !waits
                || waits && self.force.load(SeqCst)
                || self.stop.load(SeqCst);
            if !news && self.window.is_on() {
                thread::park_timeout((since.elapsed() / 4).clamp(WINDOW_NAP.0, WINDOW_NAP.1));
            } else if !news {
                thread::park();
            }
            self.sleeping.store(false, SeqCst);
        }
    }
}

const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;

// The guest waits on these threads, so they belong on performance cores.
#[cfg(target_os = "macos")]
pub(crate) fn interactive_qos() {
    unsafe extern "C" {
        fn pthread_set_qos_class_self_np(class: u32, relative_priority: i32) -> i32;
    }
    unsafe { pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0) };
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn interactive_qos() {}

#[cfg(test)]
#[path = "device_tests.rs"]
mod tests;
