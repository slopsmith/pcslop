//! IDE controllers as PCI functions, and Serial ATA controllers that look like them.

use snapshot::{Reader, Result, Snap, Writer};

use crate::core::{Core, RamDma};
use crate::device::{Claims, Device, Handle, Io, Mmio, bytes_le};
use crate::pci::ConfigSpace;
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
/// NVIDIA's register with an enable bit for each channel, bit 1 for the first.
const NVIDIA_ENABLE: usize = 0x50;
/// The memory of an NVIDIA Serial ATA controller, with the SCRs of its ports `NVIDIA_PORT_STEP` apart.
const NVIDIA_SERIAL_BAR: usize = 5;
const NVIDIA_PORT_STEP: usize = 0x40;
const NVIDIA_INTERRUPTS: usize = 0x440;

/// Serial ATA status, error and control registers, by their numbers in the standard.
mod scr {
    pub const STATUS: usize = 0;
    pub const ERROR: usize = 1;
    pub const CONTROL: usize = 2;
    /// STATUS: a drive answers at 1.5 Gbit/s.
    pub const CONNECTED: u32 = 0x113;
}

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

/// Where a controller has the registers that switch its channels on.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Family {
    /// The channels are always at the compatible ports.
    Fixed,
    Intel,
    /// Works like the parallel one. Channel 0 has ports 0 and 2, and channel 1 has ports 1 and 3.
    IntelSerial,
    Nvidia,
    /// Each channel has one port.
    NvidiaSerial,
}

impl Family {
    fn enables(self, c: &ConfigSpace, channel: usize) -> bool {
        match self {
            Family::Fixed => true,
            Family::Intel | Family::IntelSerial => c.data[DECODE[channel]] & 0x80 != 0,
            Family::Nvidia | Family::NvidiaSerial => c.data[NVIDIA_ENABLE] & 2 >> channel != 0,
        }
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
    family: Family,
    modes: [Mode; 2],
    /// The status and control registers of an NVIDIA controller's Serial ATA ports.
    ports: [[u32; 3]; 2],
    /// What NVIDIA_INTERRUPTS enables, in its upper byte.
    enabled_interrupts: u8,
}

impl Ide {
    /// A controller that is always at the compatible ports.
    pub fn new(function: usize) -> Ide {
        Ide { ide: ide::Ide::new(), function, family: Family::Fixed, modes: [Mode::Compatible; 2], ports: [[0; 3]; 2], enabled_interrupts: 0 }
    }

    /// A controller whose channels follow its configuration registers.
    pub fn switched(function: usize) -> Ide {
        Ide::with(Family::Intel, function)
    }

    fn with(family: Family, function: usize) -> Ide {
        Ide { family, modes: [Mode::Off; 2], ..Ide::new(function) }
    }

    pub fn nvidia(function: usize) -> Ide {
        Ide::with(Family::Nvidia, function)
    }

    pub fn nvidia_serial(function: usize) -> Ide {
        Ide::with(Family::NvidiaSerial, function)
    }

    /// Intel's Serial ATA controller, in the mode where it looks like a parallel one.
    pub fn serial(function: usize) -> Ide {
        Ide::with(Family::IntelSerial, function)
    }

    fn mode(&self, pci: &PciBus, channel: usize) -> Mode {
        let c = pci.cfg(self.function);
        if self.family == Family::Fixed {
            return Mode::Compatible;
        }
        let native = c.data[PROGRAMMING_INTERFACE] & 1 << (2 * channel) != 0;
        match self.family.enables(c, channel) && c.command() & 1 != 0 {
            false => Mode::Off,
            true if native => Mode::Native,
            true => Mode::Compatible,
        }
    }

    /// The register at `off` of an NVIDIA Serial ATA port, with the port's number.
    fn port_register(off: usize) -> Option<(usize, usize)> {
        let (port, reg) = (off / NVIDIA_PORT_STEP, off % NVIDIA_PORT_STEP / 4);
        (port < 2 && reg <= scr::CONTROL).then_some((port, reg))
    }

    fn serial_register(&self, off: usize) -> u32 {
        const DEVICE: u8 = 1;
        match Ide::port_register(off) {
            Some((port, scr::STATUS)) => if self.ide.attached(port, 0) { scr::CONNECTED } else { 0 },
            Some((port, reg)) => self.ports[port][reg],
            None if off == NVIDIA_INTERRUPTS => {
                let pending = (0..2).fold(0, |s, ch| s | if self.ide.irq(ch) { DEVICE << (4 * ch) } else { 0 });
                pending as u32 | (self.enabled_interrupts as u32) << 8
            }
            None => 0,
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
        if self.family == Family::IntelSerial {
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
        if self.family == Family::NvidiaSerial {
            c.mem_bar(pci, self.function, NVIDIA_SERIAL_BAR);
        }
    }

    fn mmio_read(&mut self, at: Mmio, _core: &mut Core) -> u32 {
        let v = self.serial_register(at.off as usize & !3);
        bytes_le(at.size, |i| v.to_le_bytes().get((at.off & 3) as usize + i).copied().unwrap_or(0))
    }

    fn mmio_write(&mut self, at: Mmio, v: u32, _core: &mut Core) {
        match (Ide::port_register(at.off as usize), at.size) {
            (Some((port, scr::ERROR)), 4) => self.ports[port][scr::ERROR] &= !v,
            (Some((port, scr::CONTROL)), 4) => self.ports[port][scr::CONTROL] = v & 0xfff,
            (None, 1) if at.off as usize == NVIDIA_INTERRUPTS + 1 => self.enabled_interrupts = v as u8,
            _ => {}
        }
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
        (self.ports, self.enabled_interrupts) = ([[0; 3]; 2], 0);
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
        snapshot::mix(ide::Ide::SCHEMA, &[snapshot::fnv(b"ports")])
    }

    fn save(&mut self, w: &mut Writer) {
        w.put(&self.ide);
        w.put(&self.ports);
        w.put(&self.enabled_interrupts);
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        self.ide.cancel();
        r.get(&mut self.ide)?;
        r.get(&mut self.ports)?;
        r.get(&mut self.enabled_interrupts)
    }

    fn loaded(&mut self, core: &mut Core) {
        self.follow_config(core);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chipset::mcp51;
    use crate::interrupts::Interrupts;

    #[test]
    fn an_nvidia_serial_port_reports_its_drive_and_keeps_the_errors_until_they_are_cleared() {
        let mut core = Core::new(1 << 20, vec![0; 0x2_0000], Interrupts::new(0), PciBus::new(mcp51::wiring(0, |_, _| None)));
        let mut d = Ide::nvidia_serial(0);
        d.ide.attach_cdrom(1, 0, None);
        let at = |port: usize, reg: usize| Mmio { off: (port * NVIDIA_PORT_STEP + reg * 4) as u32, region: 0, size: 4 };
        assert_eq!([0, 1].map(|port| d.mmio_read(at(port, scr::STATUS), &mut core)), [0, scr::CONNECTED]);
        d.ports[1][scr::ERROR] = 0x0005_0000;
        d.mmio_write(at(1, scr::ERROR), 0x0001_0000, &mut core);
        assert_eq!(d.mmio_read(at(1, scr::ERROR), &mut core), 0x0004_0000);
        d.mmio_write(at(1, scr::CONTROL), 0x301, &mut core);
        assert_eq!([0, 1].map(|port| d.mmio_read(at(port, scr::CONTROL), &mut core)), [0, 0x301]);
    }
}
