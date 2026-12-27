//! A 3dfx Voodoo 2 in a PCI slot, and the monitor that the main display
//! card and it share: the main card's VGA cable runs through the Voodoo,
//! which either passes that picture on or shows its own.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use snapshot::{Reader, Result, Writer};
use voodoo::Voodoo;

use crate::core::Core;
use crate::device::{Claims, Device, Mmio};
use crate::pci::{self, ConfigSpace};
use crate::pci_bus::PciBus;

const INIT_ENABLE: usize = 0x40;
/// Bits 12 to 15 say revision 5 and bits 16 to 19 which plant made the chip.
const INIT_ENABLE_ID: u32 = 0x5000;
const SI_PROCESS: usize = 0x54;
/// Oscillator pulses that the chip counted, which Glide only logs.
const SI_PROCESS_COUNT: u32 = 3500;

pub(crate) fn config_space() -> ConfigSpace {
    let mut c = ConfigSpace::new(0x121a, 0x0002, 0x04_00_00, 0x02, 0x00);
    c.add_bar(0, pci::BarKind::Mem, 16 << 20);
    c.data[pci::INTERRUPT_PIN] = 1;
    c.set32(INIT_ENABLE, INIT_ENABLE_ID);
    c.set_mask32(INIT_ENABLE, !0xf_f000);
    c.set32(SI_PROCESS, SI_PROCESS_COUNT);
    c.lock(SI_PROCESS, 4);
    c
}

pub(crate) struct Card {
    pub chip: Voodoo,
    function: usize,
    /// The board's time at the last access.
    now: u64,
}

impl Card {
    pub fn new(function: usize) -> Card {
        Card { chip: Voodoo::new(), function, now: 0 }
    }

    /// The card's own picture, while it drives the monitor.
    pub fn render(&self, out: &mut Vec<u32>) -> Option<(u32, u32)> {
        self.chip.showing().then(|| self.chip.picture(out)).map(size)
    }

    /// The command FIFO's place in the guest's memory and the host memory
    /// behind it, while the guest uses it.
    pub fn fifo_window(&self, pci: &PciBus) -> Option<(u32, *mut u8, usize)> {
        let base = pci.cfg(self.function).mem_bar(0)?;
        self.chip.fifo_window().map(|(memory, size)| (base + voodoo::FIFO_WINDOW, memory, size))
    }

    fn run<R>(&mut self, core: &mut Core, f: impl FnOnce(&mut Voodoo, u64) -> R) -> R {
        self.now = core.now_ns();
        let before = self.chip.interrupt();
        let r = f(&mut self.chip, self.now);
        if self.chip.interrupt() != before {
            core.irq.pci_changed = true;
        }
        r
    }

    fn follow_config(&mut self, core: &Core) {
        self.chip.set_init_enable(core.pci.cfg(self.function).read(INIT_ENABLE, 4));
    }
}

fn size((w, h): (usize, usize)) -> (u32, u32) {
    (w as u32, h as u32)
}

impl Device for Card {
    fn name(&self) -> &'static str {
        "voodoo2"
    }

    fn claims(&self, pci: &PciBus, c: &mut Claims) {
        c.mem_bar(pci, self.function, 0);
    }

    fn mmio_read(&mut self, at: Mmio, core: &mut Core) -> u32 {
        self.run(core, |chip, now| chip.read(at.off, at.size, now))
    }

    fn mmio_write(&mut self, at: Mmio, v: u32, core: &mut Core) {
        self.run(core, |chip, now| chip.write(at.off, at.size, v, now));
    }

    fn config_written(&mut self, core: &mut Core) {
        let before = self.chip.interrupt();
        self.follow_config(core);
        core.irq.pci_changed |= self.chip.interrupt() != before;
    }

    fn intx(&self) -> bool {
        self.chip.interrupt()
    }

    fn ticks(&self) -> bool {
        true
    }

    fn tick(&mut self, _now: u64, core: &mut Core) {
        self.run(core, |chip, now| chip.tick(now));
    }

    fn next_event_ns(&self, now: u64, _core: &Core) -> Option<u64> {
        self.chip.next_event_ns().map(|t| t.saturating_sub(now))
    }

    fn reset(&mut self, core: &mut Core) {
        self.run(core, |chip, now| chip.reset(now));
        self.follow_config(core);
    }

    fn settle(&mut self, core: &mut Core) {
        self.run(core, |chip, now| chip.settle(now));
    }

    fn schema(&self) -> u64 {
        Voodoo::schema()
    }

    fn save(&mut self, w: &mut Writer) {
        self.chip.save(w);
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        self.chip.load(r, self.now)
    }

    fn loaded(&mut self, core: &mut Core) {
        self.follow_config(core);
    }
}

pub(crate) enum View {
    /// The main card's picture passes through.
    MainCard,
    /// The same, for the first time since the Voodoo showed its own.
    BackToMainCard,
    /// The Voodoo's picture, if there is a new one to collect.
    Voodoo(Option<(u32, u32)>),
}

/// Keeps track of whose picture the monitor shows.
#[derive(Default)]
pub(crate) struct Monitor {
    /// Tells the main card's drawing thread to keep its pictures.
    voodoo_shows: Arc<AtomicBool>,
    /// The number of the last Voodoo picture collected.
    seen: u64,
    /// The Voodoo's thread delivers its pictures itself.
    pub pushed: bool,
}

impl Monitor {
    /// `f`, but only for pictures that reach the monitor.
    pub fn main_card_only(&self, mut f: radeon::Presenter) -> radeon::Presenter {
        let hidden = self.voodoo_shows.clone();
        Box::new(move |pixels, w, h| {
            if !hidden.load(Ordering::Acquire) {
                f(pixels, w, h);
            }
        })
    }

    pub fn follow(&mut self, chip: &Voodoo, out: &mut Vec<u32>) -> View {
        let shows = chip.showing();
        let did = self.voodoo_shows.swap(shows, Ordering::AcqRel);
        match (shows, did) {
            (false, false) => View::MainCard,
            (false, true) => View::BackToMainCard,
            (true, _) if self.pushed => View::Voodoo(None),
            (true, _) => View::Voodoo(chip.new_picture(&mut self.seen, out).map(size)),
        }
    }
}
