//! The IDE controller as a PCI function.

use snapshot::{Reader, Result, Snap, Writer};

use crate::core::{Core, RamDma};
use crate::device::{Claims, Device, Io};
use crate::pci_bus::PciBus;

const COMMAND: [u16; 2] = [0x1f0, 0x170];
const CONTROL: [u16; 2] = [0x3f6, 0x376];
const IRQ: [u8; 2] = [14, 15];
const BUS_MASTER_BAR: usize = 4;

pub(crate) struct Ide {
    pub ide: ide::Ide,
    function: usize,
}

impl Ide {
    pub fn new(function: usize) -> Ide {
        Ide { ide: ide::Ide::new(), function }
    }

    fn poll(&mut self, core: &mut Core) {
        if self.ide.poll(&mut RamDma(&mut core.mem)) {
            self.drive_irqs(core);
        }
    }

    /// Completes the disk transfer in progress, waiting for it if needed.
    pub fn finish(&mut self, core: &mut Core) {
        self.ide.finish(&mut RamDma(&mut core.mem));
        self.drive_irqs(core);
    }

    fn drive_irqs(&mut self, core: &mut Core) {
        for (ch, irq) in IRQ.into_iter().enumerate() {
            if self.ide.take_irq_drop(ch) {
                core.irq.set_irq(irq, false);
            }
            core.irq.set_irq(irq, self.ide.irq(ch));
        }
    }

    fn follow_bus_master_bar(&mut self, core: &Core) {
        self.ide.set_bus_master_base(core.pci.cfg(self.function).io_bar(BUS_MASTER_BAR));
    }
}

impl Device for Ide {
    fn name(&self) -> &'static str {
        "IDE"
    }

    fn claims(&self, pci: &PciBus, c: &mut Claims) {
        for ch in 0..2 {
            c.ports(0, COMMAND[ch]..COMMAND[ch] + 8);
            c.ports(0, CONTROL[ch]..CONTROL[ch] + 1);
        }
        c.io_bar(pci, self.function, BUS_MASTER_BAR);
    }

    fn io_read(&mut self, at: Io, core: &mut Core) -> Option<u32> {
        self.poll(core);
        let v = self.ide.io_read(at.port, at.size)?;
        self.drive_irqs(core);
        Some(v)
    }

    fn io_write(&mut self, at: Io, v: u32, core: &mut Core) -> bool {
        let ours = self.ide.io_write(at.port, at.size, v, &mut RamDma(&mut core.mem));
        if ours {
            self.drive_irqs(core);
        }
        ours
    }

    fn config_written(&mut self, core: &mut Core) {
        self.follow_bus_master_bar(core);
    }

    fn reset(&mut self, core: &mut Core) {
        self.finish(core);
        self.ide.reset();
        self.drive_irqs(core);
    }

    fn ticks(&self) -> bool {
        true
    }

    fn tick(&mut self, _now: u64, core: &mut Core) {
        self.poll(core);
    }

    fn settle(&mut self, core: &mut Core) {
        self.finish(core);
    }

    fn schema(&self) -> u64 {
        ide::Ide::SCHEMA
    }

    fn save(&mut self, w: &mut Writer) {
        w.put(&self.ide)
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        self.ide.cancel();
        r.get(&mut self.ide)
    }

    fn loaded(&mut self, core: &mut Core) {
        self.follow_bus_master_bar(core);
    }
}
