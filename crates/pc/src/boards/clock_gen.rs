//! The clock generator that sets a board's bus speed. A reset does not reach it.

use crate::smbus::Chip;

const ADDRESS: u8 = 0x69;
const BYTES: usize = 6;
/// What an ICS9250-08 holds at power-up.
const POWER_UP: [u8; BYTES] = [0x00, 0xff, 0xff, 0xff, 0x6d, 0xbf];

struct ClockGen([u8; BYTES]);

pub(super) fn chip() -> (u8, Box<dyn Chip>) {
    (ADDRESS, Box::new(ClockGen(POWER_UP)))
}

impl Chip for ClockGen {
    fn read(&mut self, reg: u8) -> u8 {
        self.0.get(reg as usize).copied().unwrap_or(0)
    }

    fn write(&mut self, reg: u8, v: u8) {
        if let Some(r) = self.0.get_mut(reg as usize) {
            *r = v;
        }
    }

    fn block_len(&self) -> Option<u8> {
        Some(BYTES as u8)
    }

    fn state(&mut self) -> &mut [u8] {
        &mut self.0
    }
}
