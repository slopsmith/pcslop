//! The IDE controller as a PCI function.

use snapshot::{Reader, Result, Snap, Writer};

use crate::core::{Core, RamDma};
use crate::device::{Claims, Device, Handle, Io};
use crate::pci_bus::PciBus;

const COMMAND: [u16; 2] = [0x1f0, 0x170];
const CONTROL: [u16; 2] = [0x3f6, 0x376];
const IRQ: [u8; 2] = [14, 15];
const BUS_MASTER_BAR: usize = 4;

/// The region of the ports every PC has its disks at. BARs 0 to 3 are regions of their own.
const COMPATIBLE: u8 = 8;
const PROGRAMMING_INTERFACE: usize = 0x09;
/// The upper byte of each channel's timing register, whose top bit lets the channel decode.
const DECODE: [usize; 2] = [0x41, 0x43];
/// The port control and status register of a hub's Serial ATA function.
const PORTS: usize = 0x92;

/// A place for a drive.
#[derive(Clone, Copy)]
pub(crate) struct Place {
    pub ide: Handle<Ide>,
    pub channel: usize,
    pub slot: usize,
}

/// The board's disk controllers, and where the drives go.
pub(crate) struct Drives {
    pub controllers: Vec<Handle<Ide>>,
    pub disks: [Place; 2],
    pub cdrom: Option<Place>,
}

impl Drives {
    /// Two disks on the first channel of a parallel ATA controller, and a CD-ROM drive on the second.
    pub fn parallel(ide: Handle<Ide>, cdrom_drive: bool) -> Drives {
        let place = |channel, slot| Place { ide, channel, slot };
        Drives { controllers: vec![ide], disks: [place(0, 0), place(0, 1)], cdrom: cdrom_drive.then_some(place(1, 0)) }
    }
}

/// How a channel is on the bus.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Off,
    /// At the ports and interrupt every PC has its disks at.
    Compatible,
    /// At two BARs, with INTx.
    Native,
}

pub(crate) struct Ide {
    pub ide: ide::Ide,
    function: usize,
    /// The guest can move the channels or switch them off.
    switched: bool,
    serial: bool,
    modes: [Mode; 2],
}

impl Ide {
    /// A controller that is always at the compatible ports.
    pub fn new(function: usize) -> Ide {
        Ide { ide: ide::Ide::new(), function, switched: false, serial: false, modes: [Mode::Compatible; 2] }
    }

    /// A controller whose channels follow its configuration registers.
    pub fn switched(function: usize) -> Ide {
        Ide { switched: true, modes: [Mode::Off; 2], ..Ide::new(function) }
    }

    /// A Serial ATA controller that works like a switched parallel one. Its
    /// first channel has ports 0 and 2, and the second ports 1 and 3.
    pub fn serial(function: usize) -> Ide {
        Ide { serial: true, ..Ide::switched(function) }
    }

    fn mode(&self, pci: &PciBus, channel: usize) -> Mode {
        let c = pci.cfg(self.function);
        match (self.switched, c.data[DECODE[channel]] & 0x80 != 0, c.data[PROGRAMMING_INTERFACE] & 1 << (2 * channel) != 0) {
            (false, _, _) => Mode::Compatible,
            (true, false, _) => Mode::Off,
            (true, true, native) if c.command() & 1 != 0 => if native { Mode::Native } else { Mode::Compatible },
            _ => Mode::Off,
        }
    }

    /// The port that an access through a BAR stands for.
    fn port(at: Io) -> u16 {
        let channel = at.region as usize / 2;
        match at.region {
            0 | 2 => COMMAND[channel] + at.off,
            1 | 3 => CONTROL[channel] - 2 + at.off,
            _ => at.port,
        }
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
            let dropped = self.ide.take_irq_drop(ch);
            if self.modes[ch] != Mode::Compatible {
                core.irq.pci_changed |= self.modes[ch] == Mode::Native;
                continue;
            }
            if dropped {
                core.irq.set_irq(irq, false);
            }
            core.irq.set_irq(irq, self.ide.irq(ch));
        }
    }

    fn follow_config(&mut self, core: &mut Core) {
        self.ide.set_bus_master_base(core.pci.cfg(self.function).io_bar(BUS_MASTER_BAR));
        if self.serial {
            let attached = (0..4).fold(0, |a, port| a | (self.ide.attached(port & 1, port >> 1) as u8) << port);
            let c = core.pci.cfg_mut(self.function);
            let enabled = c.data[PORTS] & 0xf;
            c.data[PORTS] = enabled | (enabled & attached) << 4;
        }
        let modes = [0, 1].map(|ch| self.mode(&core.pci, ch));
        if modes != self.modes {
            for ch in 0..2 {
                if self.modes[ch] == Mode::Compatible && modes[ch] != Mode::Compatible {
                    core.irq.set_irq(IRQ[ch], false);
                }
            }
            self.modes = modes;
            self.drive_irqs(core);
        }
    }
}

impl Device for Ide {
    fn name(&self) -> &'static str {
        "IDE"
    }

    fn claims(&self, pci: &PciBus, c: &mut Claims) {
        for ch in 0..2 {
            match self.mode(pci, ch) {
                Mode::Off => {}
                Mode::Compatible => {
                    c.ports(COMPATIBLE, COMMAND[ch]..COMMAND[ch] + 8);
                    c.ports(COMPATIBLE, CONTROL[ch]..CONTROL[ch] + 1);
                }
                Mode::Native => {
                    c.io_bar(pci, self.function, 2 * ch);
                    c.io_bar(pci, self.function, 2 * ch + 1);
                }
            }
        }
        c.io_bar(pci, self.function, BUS_MASTER_BAR);
    }

    fn io_read(&mut self, at: Io, core: &mut Core) -> Option<u32> {
        self.poll(core);
        let v = self.ide.io_read(Ide::port(at), at.size)?;
        self.drive_irqs(core);
        Some(v)
    }

    fn io_write(&mut self, at: Io, v: u32, core: &mut Core) -> bool {
        let ours = self.ide.io_write(Ide::port(at), at.size, v, &mut RamDma(&mut core.mem));
        if ours {
            self.drive_irqs(core);
        }
        ours
    }

    fn port_data(&self, at: Io, out: &mut [u8]) -> usize {
        self.ide.data_ahead(Ide::port(at), at.size, out)
    }

    fn port_data_taken(&mut self, at: Io, bytes: usize) {
        self.ide.skip_data(Ide::port(at), at.size, bytes);
    }

    fn intx(&self) -> bool {
        (0..2).any(|ch| self.modes[ch] == Mode::Native && self.ide.irq(ch))
    }

    fn config_written(&mut self, core: &mut Core) {
        self.follow_config(core);
    }

    fn reset(&mut self, core: &mut Core) {
        self.finish(core);
        self.ide.reset();
        self.follow_config(core);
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
        self.follow_config(core);
    }
}
