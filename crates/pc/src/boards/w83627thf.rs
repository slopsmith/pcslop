//! The hardware monitor in the Winbond W83627THF Super I/O chip, behind an
//! index and a data port (datasheet revision 1.0, chapter 7), and the
//! similar ones in the W83627HF and the W83782D.

use snapshot::{Reader, Result, Snap, Writer};

use crate::core::Core;
use crate::device::{Claims, Device, Io};
use crate::pci_bus::PciBus;

const BASE: u16 = 0x290;
const INDEX: u16 = 5;
const DATA: u16 = 6;

const FAN_DIVISOR: u8 = 0x47;
const FAN3_DIVISOR: u8 = 0x4b;
const BANK: u8 = 0x4e;
const VENDOR_ID: u8 = 0x4f;
/// BANK: VENDOR_ID reads the ID's upper byte.
const VENDOR_HIGH: u8 = 1 << 7;
const WINBOND_ID: [u8; 2] = 0x5ca3u16.to_be_bytes();
const CHIP_ID: u8 = 0x58;

const TEMPERATURE: u8 = 35;
const FAN_RPM: u32 = 3000;

#[derive(Snap)]
pub(super) struct HardwareMonitor {
    #[snap(skip)]
    after_reset: [u8; 256],
    index: u8,
    regs: [u8; 256],
}

impl HardwareMonitor {
    pub fn w83627thf() -> HardwareMonitor {
        HardwareMonitor::new(0x90, [0x5f, 0xc3, 0xba, 0xba])
    }

    /// The same chip on a board that measures the core voltage in steps of 8 mV.
    pub fn with_fine_core_volts(millivolts: u32) -> HardwareMonitor {
        HardwareMonitor::new(0x90, [(millivolts / 8) as u8, 0xc3, 0xba, 0xba])
    }

    /// With a Pentium III at 1.70 V. Its inputs 5 and 6 are -12 V and -5 V.
    pub fn w83627hf() -> HardwareMonitor {
        HardwareMonitor::new(0x21, [0x6a, 0xc3, 0x23, 0x36])
    }

    /// A W83782D of its own on the ABIT BP6, with Celerons at 2.00 V and a bus termination voltage of 1.50 V.
    pub fn w83782d() -> HardwareMonitor {
        HardwareMonitor::new(0x30, [0x7d, 0x5e, 0x23, 0x36])
    }

    /// The monitor on a healthy board, which measures `volts` at its inputs
    /// 0, 1, 5 and 6. One step is 16 mV after the board's dividers.
    fn new(chip_id: u8, volts: [u8; 4]) -> HardwareMonitor {
        let mut regs = [0; 256];
        for (reg, v) in [
            (0x20, volts[0]),
            (0x21, volts[1]),
            (0x22, 0xce),
            (0x23, 0xba),
            (0x24, 0xc3),
            (0x25, volts[2]),
            (0x26, volts[3]),
            (0x27, TEMPERATURE),
            (0x40, 0x01),
            (FAN_DIVISOR as usize, 0x50),
            (0x48, 0x2d),
            (FAN3_DIVISOR as usize, 0x44),
            (BANK as usize, VENDOR_HIGH),
            (CHIP_ID as usize, chip_id),
            (0x5d, 0x05),
        ] {
            regs[reg] = v;
        }
        HardwareMonitor { after_reset: regs, index: 0, regs }
    }

    fn fan_count(&self, fan: u8) -> u8 {
        let divisor = match fan {
            0 => self.regs[FAN_DIVISOR as usize] >> 4 & 3,
            1 => self.regs[FAN_DIVISOR as usize] >> 6,
            _ => self.regs[FAN3_DIVISOR as usize] >> 6,
        };
        (1_350_000 / (FAN_RPM << divisor)).min(255) as u8
    }

    fn read(&self) -> u8 {
        let bank = self.regs[BANK as usize];
        match (self.index, bank & 7) {
            (VENDOR_ID, _) => WINBOND_ID[(bank & VENDOR_HIGH == 0) as usize],
            (0x50, 1 | 2) => TEMPERATURE,
            (0x51..=0x57, 1 | 2) => 0,
            (reg @ 0x28..=0x2a, _) => self.fan_count(reg - 0x28),
            (reg, _) => self.regs[reg as usize],
        }
    }

    fn write(&mut self, v: u8) {
        if !matches!(self.index, 0x20..=0x2a | VENDOR_ID | CHIP_ID) {
            self.regs[self.index as usize] = v;
        }
    }
}

impl Device for HardwareMonitor {
    fn name(&self) -> &'static str {
        "W83627THF hardware monitor"
    }

    fn claims(&self, _pci: &PciBus, c: &mut Claims) {
        c.ports(0, BASE..BASE + 8);
    }

    fn io_read8(&mut self, at: Io, _core: &mut Core) -> u8 {
        match at.off {
            INDEX => self.index,
            DATA => self.read(),
            _ => 0xff,
        }
    }

    fn io_write8(&mut self, at: Io, v: u8, _core: &mut Core) {
        match at.off {
            INDEX => self.index = v & 0x7f,
            DATA => self.write(v),
            _ => {}
        }
    }

    fn reset(&mut self, _core: &mut Core) {
        (self.index, self.regs) = (0, self.after_reset);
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

    #[test]
    fn identifies_itself_and_reads_fans_by_their_divisor() {
        let mut m = HardwareMonitor::w83627thf();
        let read = |m: &mut HardwareMonitor, reg| {
            m.index = reg;
            m.read()
        };
        assert_eq!((read(&mut m, VENDOR_ID), read(&mut m, CHIP_ID)), (0x5c, 0x90));
        assert_eq!(read(&mut m, 0x28), 225);
        m.index = FAN_DIVISOR;
        m.write(0x60);
        assert_eq!(read(&mut m, 0x28), 112);
    }
}
