//! An ITE style Super I/O chip: its configuration registers, through which
//! firmware and ACPI methods set up and describe the serial, parallel,
//! keyboard and floppy ports. The ports themselves are devices of their own
//! that always answer at the standard addresses. Also the parallel port,
//! with nothing connected to it.

use snapshot::{Reader, Result, Snap, Writer};

use crate::core::Core;
use crate::device::{Claims, Device, Io};
use crate::pci_bus::PciBus;

const INDEX: u16 = 0x2e;
/// Two writes of this open the configuration registers.
const KEY: u8 = 0x87;
/// Writing bit 1 of this register closes them.
const CONTROL: u8 = 0x02;
const CONTROL_CLOSE: u8 = 1 << 1;
const LOGICAL_DEVICE: u8 = 0x07;
/// Registers from here on exist once per logical device.
const PER_DEVICE: u8 = 0x30;
const DEVICES: usize = 16;

/// Logical device, register and value after a reset.
const DEFAULTS: [(usize, u8, u8); 22] = [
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
];

#[derive(Snap)]
pub(crate) struct SuperIo {
    keys: u8,
    index: u8,
    device: u8,
    global: [u8; PER_DEVICE as usize],
    devices: Vec<Vec<u8>>,
}

impl Default for SuperIo {
    fn default() -> SuperIo {
        let mut devices = vec![vec![0; 256]; DEVICES];
        for (device, reg, v) in DEFAULTS {
            devices[device][reg as usize] = v;
        }
        SuperIo { keys: 0, index: 0, device: 0, global: [0; PER_DEVICE as usize], devices }
    }
}

impl SuperIo {
    fn open(&self) -> bool {
        self.keys == 2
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
                if v & CONTROL_CLOSE != 0 {
                    self.keys = 0;
                }
            }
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
        c.ports(0, INDEX..INDEX + 2);
    }

    fn io_read8(&mut self, at: Io, _core: &mut Core) -> u8 {
        match at.off {
            _ if !self.open() => 0xff,
            0 => self.index,
            _ => self.read_register(),
        }
    }

    fn io_write8(&mut self, at: Io, v: u8, _core: &mut Core) {
        match at.off {
            0 if self.open() => self.index = v,
            0 => self.keys = if v == KEY { self.keys + 1 } else { 0 },
            _ if self.open() => self.write_register(v),
            _ => {}
        }
    }

    fn reset(&mut self, _core: &mut Core) {
        *self = SuperIo::default();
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

    fn io_read8(&mut self, at: Io, _core: &mut Core) -> u8 {
        match at.off {
            0 => self.data,
            1 => NOTHING_CONNECTED,
            _ => self.control | 0xc0,
        }
    }

    fn io_write8(&mut self, at: Io, v: u8, _core: &mut Core) {
        match at.off {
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
