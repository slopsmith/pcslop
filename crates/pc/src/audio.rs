//! The board's side of the sound card: the lock it shares with the sound
//! card thread, and what that thread sees of guest RAM and the clock.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use snapshot::{Reader, Result, Snap, Writer};

use crate::core::{Core, RamDma};
use crate::device::{Claims, Device, Io, Mmio};
use crate::pci::{BarKind, CAP_PM, ConfigSpace};
use crate::pci_bus::PciBus;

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

/// A sound card in a PCI slot.
pub(crate) struct Audio {
    shared: Arc<sound::Shared<Card>>,
    hda: bool,
    function: usize,
    thread: Option<CardThread>,
}

const NAM_BAR: u8 = 0;
/// The memory BARs with what the I/O BARs reach, on hubs from the ICH4 on.
const NAM_MEM_BAR: u8 = 2;
const NABM_MEM_BAR: u8 = 3;
const NAM_MEM_LEN: u32 = 512;
const NABM_MEM_LEN: u32 = 256;
/// The configuration register whose bit 0 lets the I/O BARs decode.
const CFG: usize = 0x41;
const IOSE: u8 = 1 << 0;

pub(crate) fn add_memory_bars(c: &mut ConfigSpace) {
    c.add_bar(NAM_MEM_BAR as usize, BarKind::Mem, NAM_MEM_LEN);
    c.add_bar(NABM_MEM_BAR as usize, BarKind::Mem, NABM_MEM_LEN);
    c.writable[0x2c..0x30].fill(0xff);
    c.lock(0x40, 0xc0);
    c.data[0x40] = 0x09;
    c.writable[0x40] = 0x0f;
    c.writable[CFG] = IOSE;
    c.add_capability(0x50, CAP_PM);
    c.set16(0x52, 0xc9c2);
    c.writable[0x54] = 0x03;
    c.writable[0x55] = 0x01;
}

impl Audio {
    pub fn new(dev: Card, function: usize) -> Audio {
        let hda = matches!(dev, Card::Hda(_));
        Audio { shared: sound::Shared::new(dev), hda, function, thread: None }
    }

    /// Replaces the card with a fresh one of the same kind and another output, before the guest starts.
    pub fn plug_speakers(&mut self, card: Card) {
        *self.shared.lock() = card;
    }

    pub fn describe(&self) -> String {
        self.shared.lock().describe()
    }

    /// Moves the bus masters onto a thread of their own. `wake` gets the CPU to look at INTA#.
    pub fn start_thread(&mut self, wake: Box<dyn Fn() + Send>, core: &mut Core) {
        let written = Arc::new(Mutex::new(Vec::new()));
        let mem = ThreadDma { ram: core.mem.ram.as_mut_ptr(), len: core.mem.ram.len(), written: written.clone() };
        let clock = core.clock.shared.clone();
        let worker = sound::Worker::spawn(self.shared.clone(), Box::new(mem), Box::new(move || clock.now_ns()), wake);
        self.thread = Some((worker, written));
    }
}

impl Device for Audio {
    fn name(&self) -> &'static str {
        if self.hda { "HD Audio" } else { "AC'97" }
    }

    fn claims(&self, pci: &PciBus, c: &mut Claims) {
        if self.hda {
            c.mem_bar(pci, self.function, 0);
        } else {
            c.io_bar(pci, self.function, 0);
            c.io_bar(pci, self.function, 1);
            c.mem_bar(pci, self.function, NAM_MEM_BAR as usize);
            c.mem_bar(pci, self.function, NABM_MEM_BAR as usize);
        }
    }

    fn io_read(&mut self, at: Io, _core: &mut Core) -> Option<u32> {
        Some(self.shared.with(|a| match at.region {
            NAM_BAR => a.ac97().nam_read(at.off, at.size),
            _ => a.ac97().nabm_read(at.off, at.size),
        }))
    }

    fn io_write(&mut self, at: Io, v: u32, core: &mut Core) -> bool {
        self.shared.with(|a| match at.region {
            NAM_BAR => a.ac97().nam_write(at.off, at.size, v),
            _ => a.ac97().nabm_write(at.off, at.size, v, &mut RamDma(&mut core.mem)),
        });
        core.irq.pci_changed = true;
        true
    }

    fn mmio_read(&mut self, at: Mmio, core: &mut Core) -> u32 {
        let now = core.now_ns();
        self.shared.with(|a| match at.region {
            NAM_MEM_BAR if at.off < ac97::NAM_LEN as u32 => a.ac97().nam_read(at.off as u16, at.size),
            NABM_MEM_BAR if at.off < ac97::NABM_LEN as u32 => a.ac97().nabm_read(at.off as u16, at.size),
            NAM_MEM_BAR | NABM_MEM_BAR => 0,
            _ => a.hda().mmio_read(at.off, at.size, now),
        })
    }

    fn mmio_write(&mut self, at: Mmio, v: u32, core: &mut Core) {
        let mem = &mut RamDma(&mut core.mem);
        self.shared.with(|a| match at.region {
            NAM_MEM_BAR if at.off < ac97::NAM_LEN as u32 => a.ac97().nam_write(at.off as u16, at.size, v),
            NABM_MEM_BAR if at.off < ac97::NABM_LEN as u32 => a.ac97().nabm_write(at.off as u16, at.size, v, mem),
            NAM_MEM_BAR | NABM_MEM_BAR => {}
            _ => a.hda().mmio_write(at.off, at.size, v, mem),
        });
        core.irq.pci_changed = true;
    }

    fn intx(&self) -> bool {
        self.shared.irq()
    }

    fn ticks(&self) -> bool {
        true
    }

    fn tick(&mut self, now: u64, core: &mut Core) {
        let master = core.pci.cfg(self.function).bus_master();
        self.shared.set_bus_master(master);
        if let Some((_, written)) = &self.thread {
            for addr in std::mem::take(&mut *written.lock().unwrap()) {
                core.mem.watch.note_write(addr);
            }
        } else if master {
            self.shared.with(|a| sound::Card::run(a, now, &mut RamDma(&mut core.mem)));
        }
    }

    fn reset(&mut self, _core: &mut Core) {
        self.shared.with(|a| a.reset());
    }

    /// Holds the thread's bus masters still until the next tick.
    fn settle(&mut self, _core: &mut Core) {
        self.shared.set_bus_master(false);
        drop(self.shared.lock());
    }

    fn schema(&self) -> u64 {
        if self.hda { hda::Hda::SCHEMA } else { ac97::Ac97::SCHEMA }
    }

    fn save(&mut self, w: &mut Writer) {
        match &*self.shared.lock() {
            Card::Ac97(a) => w.put(a),
            Card::Hda(h) => w.put(h),
        }
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        self.shared.with(|dev| {
            match dev {
                Card::Ac97(a) => r.get(a)?,
                Card::Hda(h) => r.get(h)?,
            }
            dev.resync();
            Ok(())
        })
    }
}
