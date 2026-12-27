//! An ACPI embedded controller (ACPI specification 3.0, chapter 12) with 256
//! bytes of memory and no events of its own. A Mac's SMC has one beside its
//! other ports, where the firmware's ACPI methods leave the sleep state.

use snapshot::{Reader, Result, Snap, Writer};

use crate::core::Core;
use crate::device::{Claims, Device, Io};
use crate::pci_bus::PciBus;

const DATA: u16 = 0x62;
const COMMAND: u16 = 0x66;

const OUTPUT_FULL: u8 = 1 << 0;
const LAST_WAS_COMMAND: u8 = 1 << 3;
const BURST: u8 = 1 << 4;

mod command {
    pub const READ: u8 = 0x80;
    pub const WRITE: u8 = 0x81;
    pub const BURST_ENABLE: u8 = 0x82;
    pub const BURST_DISABLE: u8 = 0x83;
    pub const QUERY: u8 = 0x84;
}
const BURST_ACKNOWLEDGE: u8 = 0x90;

/// What the next byte written to the data port is.
#[derive(Clone, Copy, Default, PartialEq, Eq, Snap)]
enum Expect {
    #[default]
    Nothing,
    ReadAddress,
    WriteAddress,
    Value(u8),
}

#[derive(Clone, Snap)]
pub(crate) struct EmbeddedController {
    memory: Vec<u8>,
    status: u8,
    output: u8,
    expect: Expect,
}

impl EmbeddedController {
    pub fn new() -> EmbeddedController {
        EmbeddedController { memory: vec![0; 256], status: 0, output: 0, expect: Expect::Nothing }
    }

    fn answer(&mut self, v: u8) {
        self.output = v;
        self.status |= OUTPUT_FULL;
    }

    fn command(&mut self, v: u8) {
        self.status = self.status & BURST | LAST_WAS_COMMAND;
        self.expect = Expect::Nothing;
        match v {
            command::READ => self.expect = Expect::ReadAddress,
            command::WRITE => self.expect = Expect::WriteAddress,
            command::BURST_ENABLE => {
                self.status |= BURST;
                self.answer(BURST_ACKNOWLEDGE);
            }
            command::BURST_DISABLE => self.status &= !BURST,
            command::QUERY => self.answer(0),
            _ => {}
        }
    }

    fn data(&mut self, v: u8) {
        self.status &= !LAST_WAS_COMMAND;
        match std::mem::take(&mut self.expect) {
            Expect::Nothing => {}
            Expect::ReadAddress => self.answer(self.memory[v as usize]),
            Expect::WriteAddress => self.expect = Expect::Value(v),
            Expect::Value(at) => self.memory[at as usize] = v,
        }
    }
}

impl Device for EmbeddedController {
    fn name(&self) -> &'static str {
        "embedded controller"
    }

    fn claims(&self, _pci: &PciBus, c: &mut Claims) {
        c.ports(0, DATA..DATA + 1);
        c.ports(0, COMMAND..COMMAND + 1);
    }

    fn io_read8(&mut self, at: Io, _core: &mut Core) -> u8 {
        if at.port == COMMAND {
            return self.status;
        }
        self.status &= !OUTPUT_FULL;
        self.output
    }

    fn io_write8(&mut self, at: Io, v: u8, _core: &mut Core) {
        if at.port == COMMAND { self.command(v) } else { self.data(v) }
    }

    fn reset(&mut self, _core: &mut Core) {
        *self = EmbeddedController::new();
    }

    fn schema(&self) -> u64 {
        <Self as Snap>::SCHEMA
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
    fn a_written_byte_reads_back_and_the_status_follows() {
        let mut ec = EmbeddedController::new();
        ec.command(command::WRITE);
        assert_eq!(ec.status, LAST_WAS_COMMAND);
        ec.data(0x10);
        ec.data(5);
        assert_eq!(ec.status, 0);
        ec.command(command::READ);
        ec.data(0x10);
        assert_eq!((ec.status, ec.output), (OUTPUT_FULL, 5));
    }

    #[test]
    fn burst_mode_is_acknowledged() {
        let mut ec = EmbeddedController::new();
        ec.command(command::BURST_ENABLE);
        assert_eq!((ec.status, ec.output), (LAST_WAS_COMMAND | BURST | OUTPUT_FULL, BURST_ACKNOWLEDGE));
        ec.command(command::BURST_DISABLE);
        assert_eq!(ec.status, LAST_WAS_COMMAND);
    }
}
