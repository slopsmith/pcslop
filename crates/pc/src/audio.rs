//! The board's side of the sound card: the lock it shares with the sound
//! card thread, and what that thread sees of guest RAM and the clock.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use snapshot::{Reader, Result, Snap, Writer};

use crate::chipset::vt82c686;
use crate::core::{Core, RamDma};
use crate::device::{Claims, Device, Io, Mmio};
use crate::pci::{BarKind, CAP_PM, ConfigSpace, INTERRUPT_PIN};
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
            if !pages.iter().rev().take(RECENT).any(|&p| p == page << 12) {
                pages.push(page << 12);
            }
        }
        drop(pages);
        unsafe { std::ptr::copy_nonoverlapping(buf.as_ptr(), self.ram.add(at), buf.len()) }
    }
}

/// The last pages written that a write is compared with, to queue a page once.
const RECENT: usize = 16;

/// The worker that runs a card, and the pages it wrote since the last tick.
pub(crate) type CardThread<C = Card> = (sound::Worker<C>, Arc<Mutex<Vec<u32>>>);

/// Runs `card` on a thread of its own. `wake` gets the CPU to look at the interrupts.
pub(crate) fn spawn<C: sound::Card + 'static>(card: &Arc<sound::Shared<C>>, wake: Box<dyn Fn() + Send>, core: &mut Core) -> CardThread<C> {
    let written = Arc::new(Mutex::new(Vec::new()));
    let mem = ThreadDma { ram: core.mem.ram.as_mut_ptr(), len: core.mem.ram.len(), written: written.clone() };
    let clock = core.clock.shared.clone();
    (sound::Worker::spawn(card.clone(), Box::new(mem), Box::new(move || clock.now_ns()), wake), written)
}

#[allow(clippy::large_enum_variant)]
pub(crate) enum Card {
    Ac97(ac97::Ac97),
    Via(ac97::via::Via686),
    Hda(hda::Hda),
    Live(emu10k1::Emu10k1),
}

impl sound::Card for Card {
    fn run(&mut self, now_ns: u64, mem: &mut dyn sound::DmaMemory) {
        match self {
            Card::Ac97(a) => a.run(now_ns, mem),
            Card::Via(a) => a.run(now_ns, mem),
            Card::Hda(h) => h.run(now_ns, mem),
            Card::Live(e) => e.run(now_ns, mem),
        }
    }

    fn irq(&self) -> bool {
        match self {
            Card::Ac97(a) => a.irq(),
            Card::Via(a) => a.irq(),
            Card::Hda(h) => h.irq(),
            Card::Live(e) => e.irq(),
        }
    }
}

impl Card {
    pub(crate) fn reset(&mut self) {
        match self {
            Card::Ac97(a) => a.reset(),
            Card::Via(a) => a.reset(),
            Card::Hda(h) => h.reset(),
            Card::Live(e) => e.reset(),
        }
    }

    pub(crate) fn resync(&mut self) {
        match self {
            Card::Ac97(a) => a.resync(),
            Card::Via(a) => a.resync(),
            Card::Hda(h) => h.resync(),
            Card::Live(e) => e.resync(),
        }
    }

    pub(crate) fn describe(&self) -> String {
        match self {
            Card::Ac97(a) => a.describe(),
            Card::Via(a) => a.describe(),
            Card::Hda(h) => h.describe(),
            Card::Live(e) => e.describe(),
        }
    }

    fn kind(&self) -> Kind {
        match self {
            Card::Ac97(_) => Kind::Ac97,
            Card::Via(_) => Kind::Via,
            Card::Hda(_) => Kind::Hda,
            Card::Live(_) => Kind::Live,
        }
    }

    /// The Intel AC'97 controller; the board only calls this for one of its BARs.
    pub(crate) fn ac97(&mut self) -> &mut ac97::Ac97 {
        match self {
            Card::Ac97(a) => a,
            _ => unreachable!("only Intel's AC'97 controller has these BARs"),
        }
    }

    /// VIA's AC'97 controller; the board only calls this for its BARs and configuration.
    pub(crate) fn via(&mut self) -> &mut ac97::via::Via686 {
        match self {
            Card::Via(a) => a,
            _ => unreachable!("only VIA's AC'97 controller has these registers"),
        }
    }

    /// The HD Audio controller; the board only calls this for its BAR.
    pub(crate) fn hda(&mut self) -> &mut hda::Hda {
        match self {
            Card::Hda(h) => h,
            _ => unreachable!("an AC'97 controller has no such memory BAR"),
        }
    }

    /// The Sound Blaster Live; the board only calls this for its BAR.
    fn live(&mut self) -> &mut emu10k1::Emu10k1 {
        match self {
            Card::Live(e) => e,
            _ => unreachable!("only the Sound Blaster Live has these registers"),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Ac97,
    Via,
    Hda,
    Live,
}

/// A sound card in a PCI slot, or built into the south bridge.
pub(crate) struct Audio {
    shared: Arc<sound::Shared<Card>>,
    kind: Kind,
    function: usize,
    thread: Option<CardThread>,
}

const NAM_BAR: u8 = 0;
const VIA_REGS_BAR: u8 = 0;
/// Status of the FM ports' trap, which never catches anything.
const VIA_FM_BAR: u8 = 1;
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

/// The ICH7's HD Audio function without its subsystem ID and capabilities.
pub(crate) fn hda_config(revision: u8) -> ConfigSpace {
    let mut c = ConfigSpace::new(hda::PCI_VENDOR, hda::PCI_DEVICE, hda::PCI_CLASS_CODE, revision, 0x00);
    c.add_bar(0, BarKind::Mem, hda::MMIO_LEN);
    c.writable[0x04] |= 0x04;
    c.data[INTERRUPT_PIN] = 1;
    c.data[hda::PCI_HDCTL] = 1;
    c.writable[hda::PCI_HDCTL] = 1;
    c.writable[hda::PCI_TCSEL] = 7;
    c
}

/// The Sound Blaster Live's sound chip and its game port, two functions of one device.
pub(crate) fn live_config() -> [ConfigSpace; 2] {
    use emu10k1::{PCI_VENDOR, gameport};
    const MULTIFUNCTION: u8 = 0x80;
    let mut sound = ConfigSpace::new(PCI_VENDOR, emu10k1::PCI_DEVICE, emu10k1::PCI_CLASS_CODE, emu10k1::PCI_REVISION, MULTIFUNCTION);
    sound.add_bar(0, BarKind::Io, emu10k1::IO_LEN);
    sound.set16(0x2c, PCI_VENDOR);
    sound.set16(0x2e, emu10k1::PCI_SUBSYSTEM);
    sound.data[INTERRUPT_PIN] = 1;
    sound.data[0x3e] = 2;
    sound.data[0x3f] = 20;
    let mut joystick = ConfigSpace::new(PCI_VENDOR, gameport::PCI_DEVICE, gameport::PCI_CLASS_CODE, emu10k1::PCI_REVISION, MULTIFUNCTION);
    joystick.add_bar(0, BarKind::Io, gameport::IO_LEN);
    joystick.set16(0x2c, PCI_VENDOR);
    joystick.set16(0x2e, gameport::PCI_SUBSYSTEM);
    [sound, joystick].map(|mut c| {
        c.add_capability(0xdc, CAP_PM);
        c.set16(0xde, 0x0001);
        c.writable[0xe0] = 0x03;
        c
    })
}

/// A game port on PCI with no joystick in it.
pub(crate) struct GamePort {
    function: usize,
}

impl GamePort {
    pub fn new(function: usize) -> GamePort {
        GamePort { function }
    }
}

impl Device for GamePort {
    fn name(&self) -> &'static str {
        "game port"
    }

    fn claims(&self, pci: &PciBus, c: &mut Claims) {
        c.io_bar(pci, self.function, 0);
    }

    fn io_read(&mut self, at: Io, _core: &mut Core) -> Option<u32> {
        Some(u32::from_le_bytes([emu10k1::gameport::NO_JOYSTICK; 4]) >> (32 - 8 * at.size as u32))
    }

    fn io_write(&mut self, _at: Io, _v: u32, _core: &mut Core) -> bool {
        true
    }
}

impl Audio {
    pub fn new(dev: Card, function: usize) -> Audio {
        let kind = dev.kind();
        Audio { shared: sound::Shared::new(dev), kind, function, thread: None }
    }

    /// Brings VIA's controller and the registers it has in configuration space in line.
    fn follow_config(&self, core: &mut Core) {
        if self.kind == Kind::Via {
            let c = core.pci.cfg_mut(self.function);
            c.data[vt82c686::LINK_STATUS] = self.shared.with(|a| {
                a.via().set_link(c.data[vt82c686::LINK_CONTROL]);
                a.via().codec_ready() as u8
            });
            let subsystem = c.data[vt82c686::AUDIO_FUNCTIONS] & vt82c686::SUBSYSTEM_WRITABLE != 0;
            c.writable[0x2c..0x30].fill(if subsystem { 0xff } else { 0 });
        }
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
        self.thread = Some(spawn(&self.shared, wake, core));
    }
}

impl Device for Audio {
    fn name(&self) -> &'static str {
        match self.kind {
            Kind::Ac97 => "AC'97",
            Kind::Via => "VT82C686B AC'97",
            Kind::Hda => "HD Audio",
            Kind::Live => "EMU10K1",
        }
    }

    fn claims(&self, pci: &PciBus, c: &mut Claims) {
        match self.kind {
            Kind::Hda => c.mem_bar(pci, self.function, 0),
            Kind::Live => c.io_bar(pci, self.function, 0),
            Kind::Via => {
                c.io_bar(pci, self.function, VIA_REGS_BAR as usize);
                c.io_bar(pci, self.function, VIA_FM_BAR as usize);
            }
            Kind::Ac97 => {
                c.io_bar(pci, self.function, 0);
                c.io_bar(pci, self.function, 1);
                c.mem_bar(pci, self.function, NAM_MEM_BAR as usize);
                c.mem_bar(pci, self.function, NABM_MEM_BAR as usize);
            }
        }
    }

    fn io_read(&mut self, at: Io, core: &mut Core) -> Option<u32> {
        let now = core.now_ns();
        Some(self.shared.with(|a| match at.region {
            _ if self.kind == Kind::Live => a.live().read(at.off, at.size, now),
            VIA_REGS_BAR if self.kind == Kind::Via => a.via().read(at.off, at.size),
            _ if self.kind == Kind::Via => 0,
            NAM_BAR => a.ac97().nam_read(at.off, at.size),
            _ => a.ac97().nabm_read(at.off, at.size),
        }))
    }

    fn io_write(&mut self, at: Io, v: u32, core: &mut Core) -> bool {
        self.shared.with(|a| match at.region {
            _ if self.kind == Kind::Live => a.live().write(at.off, at.size, v),
            VIA_REGS_BAR if self.kind == Kind::Via => a.via().write(at.off, at.size, v, &mut RamDma(&mut core.mem)),
            _ if self.kind == Kind::Via => {}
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
        // VIA's controller has no bus master enable; the bit reads as zero.
        let master = self.kind == Kind::Via || core.pci.cfg(self.function).bus_master();
        self.shared.set_bus_master(master);
        if let Some((_, written)) = &self.thread {
            for addr in std::mem::take(&mut *written.lock().unwrap()) {
                core.mem.watch.note_write(addr);
            }
        } else if master {
            self.shared.with(|a| sound::Card::run(a, now, &mut RamDma(&mut core.mem)));
        }
    }

    fn config_written(&mut self, core: &mut Core) {
        self.follow_config(core);
    }

    fn reset(&mut self, core: &mut Core) {
        self.shared.with(|a| a.reset());
        self.follow_config(core);
    }

    fn loaded(&mut self, core: &mut Core) {
        self.follow_config(core);
    }

    /// Holds the thread's bus masters still until the next tick.
    fn settle(&mut self, _core: &mut Core) {
        self.shared.set_bus_master(false);
        drop(self.shared.lock());
    }

    fn schema(&self) -> u64 {
        match self.kind {
            Kind::Ac97 => ac97::Ac97::SCHEMA,
            Kind::Via => ac97::via::Via686::SCHEMA,
            Kind::Hda => hda::Hda::SCHEMA,
            Kind::Live => emu10k1::Emu10k1::SCHEMA,
        }
    }

    fn save(&mut self, w: &mut Writer) {
        match &*self.shared.lock() {
            Card::Ac97(a) => w.put(a),
            Card::Via(a) => w.put(a),
            Card::Hda(h) => w.put(h),
            Card::Live(e) => w.put(e),
        }
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        self.shared.with(|dev| {
            match dev {
                Card::Ac97(a) => r.get(a)?,
                Card::Via(a) => r.get(a)?,
                Card::Hda(h) => r.get(h)?,
                Card::Live(e) => r.get(e)?,
            }
            dev.resync();
            Ok(())
        })
    }
}
