//! The clock and DAC chip (an ICS5342) and the video timing it drives.
//!
//! The chip's identification values and clock formula follow 86Box's
//! `vid_voodoo.c`, by Sarah Walker (GPL-2.0-or-later).

use snapshot::Snap;

use crate::regs::*;

const CRYSTAL_HZ: f64 = 14_318_184.0;

const PLL_WRITE_ADDRESS: usize = 4;
const PLL_DATA: usize = 5;
const COMMAND: usize = 6;
const PLL_READ_ADDRESS: usize = 7;

#[derive(Snap, Default)]
pub(crate) struct Dac {
    regs: [u8; 8],
    plls: [u16; 16],
    high_byte: bool,
    /// What the last read command fetched.
    pub result: u32,
}

impl Dac {
    /// Takes a `dacData` write: a read or write of one of the chip's
    /// registers.
    pub fn command(&mut self, v: u32) {
        let reg = bits(v, 8, 3) as usize;
        if bit(v, 11) {
            self.result = match (reg, self.regs[PLL_READ_ADDRESS]) {
                (PLL_DATA, 0x01) => 0x55,
                (PLL_DATA, 0x07) => 0x71,
                (PLL_DATA, 0x0b) => 0x79,
                _ => self.regs[reg] as u32,
            };
        } else if reg == PLL_DATA {
            let pll = &mut self.plls[self.regs[PLL_WRITE_ADDRESS] as usize & 15];
            let mut b = pll.to_le_bytes();
            b[self.high_byte as usize] = v as u8;
            *pll = u16::from_le_bytes(b);
            if self.high_byte {
                self.regs[PLL_WRITE_ADDRESS] = self.regs[PLL_WRITE_ADDRESS].wrapping_add(1);
            }
            self.high_byte = !self.high_byte;
        } else {
            self.regs[reg] = v as u8;
            self.high_byte = false;
        }
    }

    fn pixel_clock(&self) -> f64 {
        let v = self.plls[0] as u32;
        let hz = CRYSTAL_HZ * (bits(v, 0, 7) + 2) as f64 / (bits(v, 8, 5) + 2) as f64 / (1 << bits(v, 13, 3)) as f64;
        if matches!(self.regs[COMMAND] >> 4, 2 | 6 | 7) { hz / 2.0 } else { hz }
    }
}

/// When lines and frames start.
#[derive(Snap, Clone, Copy, Debug, PartialEq)]
pub(crate) struct Timing {
    pub frame_ns: u64,
    /// Lines in a frame, and how many of them show the picture.
    pub lines: u32,
    pub visible: u32,
}

impl Default for Timing {
    fn default() -> Self {
        Timing { frame_ns: 16_683_350, lines: 525, visible: 480 }
    }
}

impl Timing {
    /// The programmed mode, or the default one while that makes no sense.
    pub fn new(h_sync: u32, v_sync: u32, dimensions: u32, dac: &Dac) -> Timing {
        let pixels = bits(h_sync, 0, 9) + bits(h_sync, 16, 11) + 2;
        let lines = bits(v_sync, 0, 13) + bits(v_sync, 16, 13);
        let visible = bits(dimensions, 16, 11);
        let frame_ns = (pixels as f64 * lines as f64 / dac.pixel_clock() * 1e9) as u64;
        if visible == 0 || lines <= visible || !(4_000_000..30_000_000).contains(&frame_ns) {
            return Timing::default();
        }
        Timing { frame_ns, lines, visible }
    }

    pub fn hz(&self) -> f64 {
        1e9 / self.frame_ns as f64
    }

    /// From the start of a frame to its vertical blank.
    pub fn visible_ns(&self) -> u64 {
        self.frame_ns * self.visible as u64 / self.lines as u64
    }

    /// The line and the thousandth of it that are drawn `ns` into a frame.
    pub fn position(&self, ns: u64) -> (u32, u32) {
        let at = (ns % self.frame_ns) * self.lines as u64 * 1000 / self.frame_ns;
        ((at / 1000) as u32, (at % 1000) as u32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pll(dac: &mut Dac, reg: u32, v: u32) {
        dac.command(4 << 8 | reg);
        dac.command(5 << 8 | v & 0xff);
        dac.command(5 << 8 | v >> 8);
    }

    #[test]
    fn drivers_find_an_ics5342() {
        let mut dac = Dac::default();
        let ids = [1, 7, 0xb].map(|n| {
            dac.command(7 << 8 | n);
            dac.command(1 << 11 | 5 << 8);
            dac.result
        });
        assert_eq!(ids, [0x55, 0x71, 0x79]);
    }

    #[test]
    fn a_vga_mode_runs_at_its_refresh_rate() {
        let mut dac = Dac::default();
        // 14.318 MHz * 109 / 31 / 2 = 25.17 MHz
        pll(&mut dac, 0, 107 | 29 << 8 | 1 << 13);
        let t = Timing::new(95 | 703 << 16, 2 | 523 << 16, 639 | 480 << 16, &dac);
        assert_eq!((t.lines, t.visible), (525, 480));
        assert!((59.0..61.0).contains(&t.hz()), "{}", t.hz());
    }

    #[test]
    fn an_unprogrammed_clock_falls_back_to_a_plain_mode() {
        assert_eq!(Timing::new(0, 0, 0, &Dac::default()), Timing::default());
    }
}
