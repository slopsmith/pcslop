//! A Super I/O chip: its configuration registers, through which
//! firmware and ACPI methods set up and describe the serial, parallel,
//! keyboard and floppy ports. The ports themselves are devices of their own
//! at the standard addresses. The chip can switch the serial and parallel
//! ports off, but not move them. Also the parallel port, with nothing
//! connected to it.

use snapshot::{Reader, Result, Snap, Writer};

use crate::core::{Core, IsaPorts};
use crate::device::{Claims, Device, Io};
use crate::pci_bus::PciBus;

/// Two writes of this open the configuration registers.
const KEY: u8 = 0x87;
const CONTROL: u8 = 0x02;
const LOGICAL_DEVICE: u8 = 0x07;
/// Registers from here on exist once per logical device.
const PER_DEVICE: u8 = 0x30;
const ACTIVE: u8 = 0x30;
const DEVICES: usize = 16;

/// A kind of Super I/O chip.
pub(crate) struct Model {
    /// The index port. The data port follows it.
    index: u16,
    /// Writing this to the index port closes the configuration registers.
    exit_key: Option<u8>,
    /// A set bit here closes them in a write to the control register.
    exit_bit: u8,
    /// Logical devices of COM1 and COM2.
    serial: [usize; 2],
    /// Logical device of the parallel port.
    parallel: usize,
    /// Global registers and their values after a reset.
    global: &'static [(u8, u8)],
    /// Logical device, register and value after a reset.
    devices: &'static [(usize, u8, u8)],
}

pub(crate) const ITE: Model = Model {
    index: 0x2e,
    exit_key: None,
    exit_bit: 1 << 1,
    serial: [1, 2],
    parallel: 3,
    global: &[],
    devices: &[
        (0, 0x60, 0x03),
        (0, 0x61, 0xf0),
        (0, 0x70, 6),
        (0, 0x74, 2),
        (1, 0x60, 0x03),
        (1, 0x61, 0xf8),
        (1, 0x70, 4),
        (2, 0x60, 0x02),
        (2, 0x61, 0xf8),
        (2, 0x70, 3),
        (3, 0x60, 0x03),
        (3, 0x61, 0x78),
        (3, 0x70, 7),
        (3, 0x74, 4),
        (5, 0x30, 1),
        (5, 0x61, 0x60),
        (5, 0x63, 0x64),
        (5, 0x70, 1),
        (5, 0x71, 2),
        (6, 0x70, 12),
        (6, 0x71, 2),
        (8, 0x74, 4),
    ],
};

/// The Winbond W83977EF, strapped to port 0x3F0. Defaults as in 86Box's
/// sio_w83977.c, by Miran Grca.
pub(crate) const W83977EF: Model = Model {
    index: 0x3f0,
    exit_key: Some(0xaa),
    exit_bit: 1 << 1,
    serial: [2, 3],
    parallel: 1,
    global: &[(0x03, 0x03), (0x20, 0x52), (0x21, 0xf0), (0x22, 0xff), (0x23, 0xfe), (0x24, 0x80)],
    devices: &[
        (0, 0x30, 1),
        (0, 0x60, 0x03),
        (0, 0x61, 0xf0),
        (0, 0x70, 6),
        (0, 0x74, 2),
        (0, 0xf0, 0x0e),
        (0, 0xf2, 0xff),
        (1, 0x30, 1),
        (1, 0x60, 0x03),
        (1, 0x61, 0x78),
        (1, 0x70, 7),
        (1, 0x74, 4),
        (1, 0xf0, 0x3f),
        (2, 0x30, 1),
        (2, 0x60, 0x03),
        (2, 0x61, 0xf8),
        (2, 0x70, 4),
        (3, 0x30, 1),
        (3, 0x60, 0x02),
        (3, 0x61, 0xf8),
        (3, 0x70, 3),
        (3, 0x74, 4),
        (5, 0x30, 1),
        (5, 0x61, 0x60),
        (5, 0x63, 0x64),
        (5, 0x70, 1),
        (5, 0x72, 12),
        (5, 0xf0, 0x83),
        (7, 0xe0, 1),
        (7, 0xe1, 1),
        (7, 0xe2, 1),
        (7, 0xe3, 1),
        (7, 0xe4, 1),
        (7, 0xe5, 1),
        (7, 0xe6, 1),
        (7, 0xe7, 1),
        (8, 0xe8, 1),
        (8, 0xe9, 1),
        (8, 0xea, 1),
        (8, 0xeb, 1),
        (8, 0xec, 1),
        (8, 0xed, 1),
        (10, 0xe3, 0x10),
    ],
};

/// The Winbond W83627THF (datasheet revision 1.0, chapter 11).
pub(crate) const W83627THF: Model = Model {
    index: 0x2e,
    exit_key: Some(0xaa),
    exit_bit: 1 << 1,
    serial: [2, 3],
    parallel: 1,
    global: &[(0x20, 0x82), (0x21, 0x84), (0x22, 0xff), (0x24, 0x40)],
    devices: W83627_DEVICES,
};

/// The Winbond W83627HF, which has the same logical devices as the THF.
pub(crate) const W83627HF: Model = Model {
    index: 0x2e,
    exit_key: Some(0xaa),
    exit_bit: 1 << 1,
    serial: [2, 3],
    parallel: 1,
    global: &[(0x20, 0x52), (0x21, 0x17), (0x22, 0xff), (0x24, 0x40)],
    devices: W83627_DEVICES,
};

const W83627_DEVICES: &[(usize, u8, u8)] = &[
    (0, 0x30, 1),
    (0, 0x60, 0x03),
    (0, 0x61, 0xf0),
    (0, 0x70, 6),
    (0, 0x74, 2),
    (0, 0xf0, 0x0e),
    (0, 0xf2, 0xff),
    (1, 0x30, 1),
    (1, 0x60, 0x03),
    (1, 0x61, 0x78),
    (1, 0x70, 7),
    (1, 0x74, 4),
    (1, 0xf0, 0x3f),
    (2, 0x30, 1),
    (2, 0x60, 0x03),
    (2, 0x61, 0xf8),
    (2, 0x70, 4),
    (3, 0x30, 1),
    (3, 0x60, 0x02),
    (3, 0x61, 0xf8),
    (3, 0x70, 3),
    (5, 0x30, 1),
    (5, 0x61, 0x60),
    (5, 0x63, 0x64),
    (5, 0x70, 1),
    (5, 0x72, 12),
    (5, 0xf0, 0x80),
    (7, 0x60, 0x02),
    (7, 0x61, 0x01),
    (7, 0x62, 0x03),
    (7, 0x63, 0x30),
    (7, 0x70, 9),
    (7, 0xf0, 0xff),
    (8, 0xf0, 0xff),
    (9, 0xf0, 0xff),
    (11, 0x60, 0x02),
    (11, 0x61, 0x90),
];

#[derive(Snap)]
pub(crate) struct SuperIo {
    #[snap(skip)]
    model: &'static Model,
    keys: u8,
    index: u8,
    device: u8,
    global: [u8; PER_DEVICE as usize],
    devices: Vec<Vec<u8>>,
}

impl SuperIo {
    pub fn new(model: &'static Model) -> SuperIo {
        let mut devices = vec![vec![0; 256]; DEVICES];
        for &(device, reg, v) in model.devices {
            devices[device][reg as usize] = v;
        }
        let mut global = [0; PER_DEVICE as usize];
        for &(reg, v) in model.global {
            global[reg as usize] = v;
        }
        SuperIo { model, keys: 0, index: 0, device: 0, global, devices }
    }

    fn open(&self) -> bool {
        self.keys == 2
    }

    fn switch_ports(&self, core: &mut Core) {
        let on = |device: usize| self.devices[device][ACTIVE as usize] & 1 != 0;
        core.isa_ports = IsaPorts { serial: self.model.serial.map(on), parallel: on(self.model.parallel) };
    }

    fn read_register(&self) -> u8 {
        match self.index {
            LOGICAL_DEVICE => self.device,
            i if i < PER_DEVICE => self.global[i as usize],
            i => self.devices[self.device as usize][i as usize],
        }
    }

    fn write_register(&mut self, v: u8) {
        match self.index {
            LOGICAL_DEVICE => self.device = v & (DEVICES as u8 - 1),
            CONTROL => {
                if v & self.model.exit_bit != 0 {
                    self.keys = 0;
                }
            }
            0x20 | 0x21 => {}
            i if i < PER_DEVICE => self.global[i as usize] = v,
            i => self.devices[self.device as usize][i as usize] = v,
        }
    }
}

impl Device for SuperIo {
    fn name(&self) -> &'static str {
        "Super I/O"
    }

    fn claims(&self, _pci: &PciBus, c: &mut Claims) {
        c.ports(0, self.model.index..self.model.index + 2);
    }

    fn io_read8(&mut self, at: Io, _core: &mut Core) -> u8 {
        match at.off {
            _ if !self.open() => 0xff,
            0 => self.index,
            _ => self.read_register(),
        }
    }

    fn io_write8(&mut self, at: Io, v: u8, core: &mut Core) {
        match at.off {
            0 if self.open() && self.model.exit_key == Some(v) => self.keys = 0,
            0 if self.open() => self.index = v,
            0 => self.keys = if v == KEY { self.keys + 1 } else { 0 },
            _ if self.open() => {
                self.write_register(v);
                self.switch_ports(core);
            }
            _ => {}
        }
    }

    fn reset(&mut self, core: &mut Core) {
        *self = SuperIo::new(self.model);
        self.switch_ports(core);
    }

    fn schema(&self) -> u64 {
        Self::SCHEMA
    }

    fn save(&mut self, w: &mut Writer) {
        w.put(self)
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        r.get(self)
    }

    fn loaded(&mut self, core: &mut Core) {
        self.switch_ports(core);
    }
}

const LPT1: u16 = 0x378;
/// Not busy, no paper, not selected, no error: the lines of an open connector.
const NOTHING_CONNECTED: u8 = 0x7f;

/// The parallel port's data, status and control registers.
#[derive(Default, Snap)]
pub(crate) struct ParallelPort {
    data: u8,
    control: u8,
}

impl Device for ParallelPort {
    fn name(&self) -> &'static str {
        "parallel port"
    }

    fn claims(&self, _pci: &PciBus, c: &mut Claims) {
        c.ports(0, LPT1..LPT1 + 3);
    }

    fn io_read8(&mut self, at: Io, core: &mut Core) -> u8 {
        match at.off {
            _ if !core.isa_ports.parallel => 0xff,
            0 => self.data,
            1 => NOTHING_CONNECTED,
            _ => self.control | 0xc0,
        }
    }

    fn io_write8(&mut self, at: Io, v: u8, core: &mut Core) {
        match at.off {
            _ if !core.isa_ports.parallel => {}
            0 => self.data = v,
            2 => self.control = v & 0x3f,
            _ => {}
        }
    }

    fn reset(&mut self, _core: &mut Core) {
        *self = ParallelPort::default();
    }

    fn schema(&self) -> u64 {
        Self::SCHEMA
    }

    fn save(&mut self, w: &mut Writer) {
        w.put(self)
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        r.get(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn select(s: &mut SuperIo, device: u8, reg: u8) -> u8 {
        (s.index, s.device) = (reg, device);
        s.read_register()
    }

    #[test]
    fn the_w83977ef_identifies_itself_and_describes_its_ports() {
        let mut s = SuperIo::new(&W83977EF);
        assert_eq!((select(&mut s, 0, 0x20), select(&mut s, 0, 0x21)), (0x52, 0xf0));
        assert_eq!([select(&mut s, 2, 0x60), select(&mut s, 2, 0x61)], [0x03, 0xf8]);
        s.index = 0x20;
        s.write_register(0);
        assert_eq!(s.read_register(), 0x52);
    }
}
