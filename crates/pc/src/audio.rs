//! The board's side of the sound card: the lock it shares with the sound
//! card thread, and what that thread sees of guest RAM and the clock.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// The board clock in a form another thread can read.
pub(crate) struct SharedClock {
    epoch: Instant,
    offset_ns: AtomicI64,
}

impl SharedClock {
    pub(crate) fn new(epoch: Instant) -> Arc<SharedClock> {
        Arc::new(SharedClock { epoch, offset_ns: AtomicI64::new(0) })
    }

    /// Follows the board clock reading `base_ns` at `start`.
    pub(crate) fn rebase(&self, base_ns: u64, start: Instant) {
        let since_epoch = start.duration_since(self.epoch).as_nanos() as i64;
        self.offset_ns.store(base_ns as i64 - since_epoch, Ordering::Release);
    }

    pub(crate) fn now_ns(&self) -> u64 {
        (self.epoch.elapsed().as_nanos() as i64 + self.offset_ns.load(Ordering::Acquire)).max(0) as u64
    }
}

/// Guest RAM for the sound card thread. The pages it writes are queued
/// for the board, which hands them to the JIT's code watch on its next tick.
struct ThreadDma {
    ram: *mut u8,
    len: usize,
    written: Arc<Mutex<Vec<u32>>>,
}

// The board stops the thread before it frees the RAM. Guest code may write
// the same bytes meanwhile, as it could while a real bus master reads them.
unsafe impl Send for ThreadDma {}

impl ThreadDma {
    fn range(&self, addr: u32, len: usize) -> Option<usize> {
        let start = addr as usize;
        (start.checked_add(len)? <= self.len).then_some(start)
    }
}

impl sound::DmaMemory for ThreadDma {
    fn read_phys(&mut self, addr: u32, buf: &mut [u8]) {
        match self.range(addr, buf.len()) {
            Some(at) => unsafe { std::ptr::copy_nonoverlapping(self.ram.add(at), buf.as_mut_ptr(), buf.len()) },
            None => buf.fill(0xff),
        }
    }

    fn write_phys(&mut self, addr: u32, buf: &[u8]) {
        let Some(at) = self.range(addr, buf.len()) else { return };
        let mut pages = self.written.lock().unwrap();
        for page in (addr >> 12)..=((addr as usize + buf.len().max(1) - 1) >> 12) as u32 {
            pages.push(page << 12);
        }
        drop(pages);
        unsafe { std::ptr::copy_nonoverlapping(buf.as_ptr(), self.ram.add(at), buf.len()) }
    }
}

/// The worker that runs the card, and the pages it wrote since the last tick.
type CardThread = (sound::Worker<Card>, Arc<Mutex<Vec<u32>>>);

#[allow(clippy::large_enum_variant)]
pub(crate) enum Card {
    Ac97(ac97::Ac97),
    Hda(hda::Hda),
}

impl sound::Card for Card {
    fn run(&mut self, now_ns: u64, mem: &mut dyn sound::DmaMemory) {
        match self {
            Card::Ac97(a) => a.run(now_ns, mem),
            Card::Hda(h) => h.run(now_ns, mem),
        }
    }

    fn irq(&self) -> bool {
        match self {
            Card::Ac97(a) => a.irq(),
            Card::Hda(h) => h.irq(),
        }
    }
}

impl Card {
    pub(crate) fn reset(&mut self) {
        match self {
            Card::Ac97(a) => a.reset(),
            Card::Hda(h) => h.reset(),
        }
    }

    pub(crate) fn resync(&mut self) {
        match self {
            Card::Ac97(a) => a.resync(),
            Card::Hda(h) => h.resync(),
        }
    }

    pub(crate) fn describe(&self) -> String {
        match self {
            Card::Ac97(a) => a.describe(),
            Card::Hda(h) => h.describe(),
        }
    }

    /// The AC'97 controller; the board only calls this for an AC'97 BAR.
    pub(crate) fn ac97(&mut self) -> &mut ac97::Ac97 {
        match self {
            Card::Ac97(a) => a,
            Card::Hda(_) => unreachable!("the HD Audio controller has no AC'97 BARs"),
        }
    }

    /// The HD Audio controller; the board only calls this for its BAR.
    pub(crate) fn hda(&mut self) -> &mut hda::Hda {
        match self {
            Card::Hda(h) => h,
            Card::Ac97(_) => unreachable!("the AC'97 controller has no memory BAR"),
        }
    }
}

/// The AC'97 controller saves as it always did; the HD Audio controller
/// leads with its schema, which the board's device schema does not cover.
impl snapshot::Snap for Card {
    const SCHEMA: u64 = ac97::Ac97::SCHEMA;

    fn save(&self, w: &mut snapshot::Writer) {
        match self {
            Card::Ac97(a) => a.save(w),
            Card::Hda(h) => {
                w.u64(hda::Hda::SCHEMA);
                h.save(w);
            }
        }
    }

    fn load(&mut self, r: &mut snapshot::Reader<'_>) -> snapshot::Result<()> {
        match self {
            Card::Ac97(a) => a.load(r),
            Card::Hda(h) => {
                if r.u64()? != hda::Hda::SCHEMA {
                    return Err(snapshot::Error::new("the snapshot's HD Audio controller is from another build"));
                }
                h.load(r)
            }
        }
    }
}

pub(crate) struct Audio {
    pub(crate) shared: Arc<sound::Shared<Card>>,
    hda: bool,
    thread: Option<CardThread>,
}

impl Audio {
    pub(crate) fn new(dev: Card) -> Audio {
        let hda = matches!(dev, Card::Hda(_));
        Audio { shared: sound::Shared::new(dev), hda, thread: None }
    }

    pub(crate) fn is_hda(&self) -> bool {
        self.hda
    }

    pub(crate) fn threaded(&self) -> bool {
        self.thread.is_some()
    }

    /// Moves the bus masters onto a thread of their own that reaches guest
    /// RAM at `ram` and reads `clock`. `wake` gets the CPU to look at INTA#.
    pub(crate) fn start_thread(&mut self, ram: (*mut u8, usize), clock: Arc<SharedClock>, wake: Box<dyn Fn() + Send>) {
        let written = Arc::new(Mutex::new(Vec::new()));
        let mem = ThreadDma { ram: ram.0, len: ram.1, written: written.clone() };
        let worker = sound::Worker::spawn(self.shared.clone(), Box::new(mem), Box::new(move || clock.now_ns()), wake);
        self.thread = Some((worker, written));
    }

    pub(crate) fn stop_thread(&mut self) {
        self.thread = None;
    }

    /// Guest addresses the thread wrote since the last call.
    pub(crate) fn take_written(&self) -> Vec<u32> {
        self.thread.as_ref().map(|(_, w)| std::mem::take(&mut *w.lock().unwrap())).unwrap_or_default()
    }
}
