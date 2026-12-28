//! The Xbox's sound: the APU and the AC'97 controller, two PCI functions that share one card and one thread.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use apu::{Card, Lines, Part};
use snapshot::{Reader, Result, Snap, Writer};

use crate::audio::{self, CardThread};
use crate::core::{Core, RamDma};
use crate::device::{Claims, Device, Mmio};
use crate::pci_bus::PciBus;

/// The registers of the APU, and those of the AC'97 controller, are in one memory BAR each.
const APU_BAR: usize = 0;
const AC97_BAR: usize = 2;

pub(crate) type SharedCard = Arc<sound::Shared<Card>>;

/// The card behind both functions. It has one output, which the AC'97 controller plays into.
pub(crate) fn card(out: Box<dyn sound::AudioOut>) -> SharedCard {
    sound::Shared::new(Card::new(out))
}

/// The APU's PCI function.
pub(crate) fn apu(card: &SharedCard, function: usize) -> XboxAudio {
    XboxAudio::new(card, Part::Apu, function)
}

/// The AC'97 controller's PCI function, which also runs and saves the card.
pub(crate) fn ac97(card: &SharedCard, function: usize) -> XboxAudio {
    XboxAudio::new(card, Part::Ac97, function)
}

pub(crate) struct XboxAudio {
    card: SharedCard,
    part: Part,
    function: usize,
    lines: Lines,
    master: bool,
    thread: Option<CardThread<Card>>,
}

impl XboxAudio {
    fn new(card: &SharedCard, part: Part, function: usize) -> XboxAudio {
        XboxAudio { card: card.clone(), part, function, lines: card.lock().lines(), master: false, thread: None }
    }

    /// Connects the console's output to `out`, before the guest starts.
    pub fn plug_speakers(&mut self, out: Box<dyn sound::AudioOut>) {
        self.card.lock().ac97.plug_speakers(out);
    }

    pub fn describe(&self) -> String {
        self.card.lock().describe()
    }

    /// Moves the card onto a thread of its own. `wake` gets the CPU to look at the interrupts.
    pub fn start_thread(&mut self, wake: Box<dyn Fn() + Send>, core: &mut Core) {
        self.thread = Some(audio::spawn(&self.card, wake, core));
    }

    fn saves(&self) -> bool {
        self.part == Part::Ac97
    }
}

impl Device for XboxAudio {
    fn name(&self) -> &'static str {
        match self.part {
            Part::Apu => "MCPX APU",
            Part::Ac97 => "MCPX AC'97",
        }
    }

    fn claims(&self, pci: &PciBus, c: &mut Claims) {
        match self.part {
            Part::Apu => c.mem_bar(pci, self.function, APU_BAR),
            Part::Ac97 => c.mem_bar(pci, self.function, AC97_BAR),
        }
    }

    fn mmio_read(&mut self, at: Mmio, _core: &mut Core) -> u32 {
        self.card.with(|card| match self.part {
            Part::Apu => card.apu.read(at.off & !3) >> (8 * (at.off & 3)),
            Part::Ac97 => card.ac97_read(at.off, at.size),
        })
    }

    fn mmio_write(&mut self, at: Mmio, v: u32, core: &mut Core) {
        let mem = &mut RamDma(&mut core.mem);
        self.card.with(|card| match self.part {
            Part::Apu => card.apu.write(at.off & !3, v, mem),
            Part::Ac97 => card.ac97_write(at.off, at.size, v, mem),
        });
        core.irq.pci_changed = true;
    }

    fn intx(&self) -> bool {
        self.lines[self.part as usize].load(Ordering::Acquire)
    }

    fn ticks(&self) -> bool {
        true
    }

    fn tick(&mut self, now: u64, core: &mut Core) {
        let master = core.pci.cfg(self.function).bus_master();
        if master != self.master {
            self.master = master;
            self.card.with(|card| card.set_master(self.part, master));
        }
        if !self.saves() {
            return;
        }
        self.card.set_bus_master(true);
        if let Some((_, written)) = &self.thread {
            for addr in std::mem::take(&mut *written.lock().unwrap()) {
                core.mem.watch.note_write(addr);
            }
        } else {
            self.card.with(|card| sound::Card::run(card, now, &mut RamDma(&mut core.mem)));
        }
    }

    fn reset(&mut self, _core: &mut Core) {
        self.card.with(|card| card.reset(self.part));
    }

    /// Holds the thread still until the next tick.
    fn settle(&mut self, _core: &mut Core) {
        self.card.set_bus_master(false);
        drop(self.card.lock());
    }

    fn schema(&self) -> u64 {
        if self.saves() { Card::SCHEMA } else { 0 }
    }

    fn save(&mut self, w: &mut Writer) {
        if self.saves() {
            w.put(&*self.card.lock());
        }
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        if !self.saves() {
            return Ok(());
        }
        self.card.with(|card| {
            r.get(card)?;
            card.resync();
            Ok(())
        })
    }
}
