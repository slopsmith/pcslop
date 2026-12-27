//! The command FIFO: packets the guest writes into frame buffer memory.
//!
//! Ported from MAME's `voodoo_2.cpp`, by Aaron Giles (BSD-3-Clause).

use snapshot::Snap;

use crate::engine::Engine;
use crate::regs::*;
use crate::setup::field::*;

#[derive(Snap, Default)]
pub(crate) struct CmdFifo {
    /// Byte addresses in the frame buffer.
    base: u32,
    end: u32,
    /// Word address of the next packet.
    read: u32,
    /// Where a `RET` goes.
    link: u32,
    /// The guest may write out of order: every word up to `min` is there,
    /// `max` is the furthest one, and `holes` are missing in between.
    min: u32,
    max: u32,
    holes: u32,
    /// Words ready to be read.
    depth: u32,
    /// Where the guest writes the next word, when words are taken in order:
    /// its word address, and how many words the packet there still needs.
    intake: u32,
    missing: u32,
    intake_link: u32,
}

/// Words the guest can reach through the FIFO's address range.
pub(crate) const WINDOW_WORDS: usize = 1 << 16;

impl CmdFifo {
    pub fn read_pointer(&self) -> u32 {
        self.read * 4
    }

    pub fn depth(&self) -> u32 {
        self.depth
    }

    pub fn holes(&self) -> u32 {
        self.holes
    }

    /// Which word of the address range the guest writes next.
    pub fn next_word(&self) -> usize {
        self.intake.wrapping_sub(self.base / 4) as usize % WINDOW_WORDS
    }

    /// Whether a packet has begun but not all of it is there.
    pub fn cut_short(&self) -> bool {
        self.missing > 0
    }

    /// Accounts for the next word in the order of the stream, which `JMP`
    /// packets continue elsewhere.
    fn took(&mut self, v: u32) {
        self.depth += 1;
        self.intake = self.intake.wrapping_add(1);
        if self.missing > 0 {
            self.missing -= 1;
            return;
        }
        self.missing = length(v) - 1;
        if v & 7 == 0 {
            match bits(v, 3, 3) {
                1 => (self.intake_link, self.intake) = (self.intake, bits(v, 6, 23)),
                2 => self.intake = self.intake_link,
                3 => self.intake = bits(v, 6, 23),
                _ => {}
            }
        }
    }

    /// Counts the word at byte address `at` as written.
    fn arrived(&mut self, at: u32) {
        if self.holes == 0 && at == self.min.wrapping_add(4) {
            (self.min, self.max) = (at, at);
            self.depth += 1;
        } else if at < self.min {
            self.holes = self.holes.wrapping_add((at - self.base) / 4);
            (self.min, self.max) = (self.base, at);
            self.depth += 1;
        } else if at < self.max {
            self.holes = self.holes.saturating_sub(1);
            if self.holes == 0 {
                self.depth += (self.max - self.min) / 4;
                self.min = self.max;
            }
        } else {
            self.holes = self.holes.wrapping_add((at.wrapping_sub(self.max) / 4).wrapping_sub(1));
            self.max = at;
        }
    }
}

/// Words in the packet that starts with `c`.
fn length(c: u32) -> u32 {
    match c & 7 {
        0 => 1 + (bits(c, 3, 3) == 4) as u32,
        1 => 1 + bits(c, 16, 16),
        2 => 1 + bits(c, 3, 29).count_ones(),
        3 => {
            let n = |b| bits(c, b, 1);
            let colour = if bit(c, 28) { n(10) | n(11) } else { 3 * n(10) + n(11) };
            let vertex = 2 + colour + n(12) + n(13) + n(14) + 2 * n(15) + n(16) + 2 * n(17);
            1 + vertex * bits(c, 6, 4) + bits(c, 29, 3)
        }
        4 => 1 + bits(c, 15, 14).count_ones() + bits(c, 29, 3),
        5 => 2 + bits(c, 3, 19),
        _ => 1,
    }
}

impl Engine {
    fn fifo_on(&self) -> bool {
        bit(self.regs[FBI_INIT7], 8)
    }

    /// Takes a write to the command FIFO's registers.
    pub fn fifo_register(&mut self, reg: usize, v: u32) {
        self.regs[reg] = v;
        let f = &mut self.fifo;
        match reg {
            CMDFIFO_BASE_ADDR => {
                f.base = bits(v, 0, 10) << 12;
                f.end = (bits(v, 16, 10) + 1) << 12;
            }
            CMDFIFO_BUMP => f.depth += v & 0xffff,
            CMDFIFO_RD_PTR => f.read = v / 4,
            CMDFIFO_AMIN => f.min = v,
            CMDFIFO_AMAX => f.max = v,
            CMDFIFO_DEPTH => f.depth = v & 0xffff,
            CMDFIFO_HOLES => f.holes = v & 0xffff,
            _ => {}
        }
        if f.depth == 0 {
            (f.intake, f.missing) = (f.read, 0);
        }
        self.run_fifo();
    }

    /// Stores words that continue the stream, and runs the packets that are
    /// complete. Returns how many words belonged to it: a jump ends them.
    pub fn fifo_append(&mut self, words: &[u32]) -> usize {
        let mut used = 0;
        for &v in words {
            let at = self.fifo.intake;
            if at * 4 < self.fifo.end {
                self.fb.set32(at as usize, v);
            }
            self.fifo.took(v);
            used += 1;
            if self.fifo.intake != at + 1 {
                break;
            }
        }
        self.run_fifo();
        used
    }

    /// Stores a word `at` words into the FIFO, and runs the packets that are
    /// complete.
    pub fn fifo_write(&mut self, at: u32, v: u32) {
        let at = self.fifo.base + at * 4;
        if at < self.fifo.end {
            self.fb.set32(at as usize / 4, v);
        }
        if !bit(self.regs[FBI_INIT7], 10) {
            self.fifo.arrived(at);
        }
        self.run_fifo();
    }

    /// Runs complete packets until one has to wait for a buffer swap.
    pub fn run_fifo(&mut self) {
        while self.fifo_on() && self.fifo.depth > 0 && !self.swap_waits() {
            let c = self.fb.get32(self.fifo.read as usize);
            if self.fifo.depth < length(c) {
                return;
            }
            self.next();
            match c & 7 {
                0 => self.jump(c),
                1 => {
                    for n in 0..bits(c, 16, 16) {
                        let v = self.next();
                        self.fifo_target(bits(c, 3, 12) + n * bits(c, 15, 1), v);
                    }
                }
                2 => {
                    for n in (0..29).filter(|n| bit(c, 3 + n)) {
                        let v = self.next();
                        self.write(CHIP_FBI, BLT_SRC_BASE_ADDR + n as usize, v);
                    }
                }
                3 => self.vertices(c),
                4 => {
                    for n in (0..14).filter(|n| bit(c, 15 + n)) {
                        let v = self.next();
                        self.fifo_target(bits(c, 3, 12) + n, v);
                    }
                    self.skip(bits(c, 29, 3));
                }
                5 => self.block(c),
                _ => {}
            }
        }
    }

    fn next(&mut self) -> u32 {
        let v = self.fb.get32(self.fifo.read as usize);
        self.skip(1);
        v
    }

    fn skip(&mut self, n: u32) {
        self.fifo.read = self.fifo.read.wrapping_add(n);
        self.fifo.depth = self.fifo.depth.saturating_sub(n);
    }

    fn fifo_target(&mut self, target: u32, v: u32) {
        let reg = bits(target, 0, 8) as usize;
        if is_queued(reg) {
            self.write(chips(target), reg, v);
        }
    }

    fn jump(&mut self, c: u32) {
        let to = bits(c, 6, 23);
        match bits(c, 3, 3) {
            1 => (self.fifo.link, self.fifo.read) = (self.fifo.read, to),
            2 => self.fifo.read = self.fifo.link,
            3 => self.fifo.read = to,
            _ => {}
        }
    }

    /// Packet 5: a block of data for one of the memories.
    fn block(&mut self, c: u32) {
        let to = self.next() / 4;
        let space = bits(c, 30, 2);
        if space == 0 {
            self.flush();
        }
        for n in 0..bits(c, 3, 19) {
            let v = self.next();
            let at = to.wrapping_add(n);
            match space {
                0 => self.fb.set32(at as usize, v),
                2 => self.lfb_write(at & 0xf_ffff, v, 0xf),
                3 => self.texture_write(at & 0x1f_ffff, v),
                _ => {}
            }
        }
    }

    /// Packet 3: vertices for the setup unit.
    fn vertices(&mut self, c: u32) {
        self.regs[S_SETUP_MODE] = bits(c, 10, 8) | bits(c, 22, 4) << 16;
        let mut v = [0f32; crate::setup::FIELDS];
        for n in 0..bits(c, 6, 4) {
            let mut take = |on: bool, fields: &[usize]| {
                for &f in fields.iter().filter(|_| on) {
                    v[f] = f32::from_bits(self.next());
                }
            };
            take(true, &[X, Y]);
            let packed = bit(c, 28);
            take(!packed && bit(c, 10), &[R, G, B]);
            take(!packed && bit(c, 11), &[A]);
            if packed && bits(c, 10, 2) != 0 {
                let [b, g, r, a] = self.next().to_le_bytes().map(f32::from);
                if bit(c, 10) {
                    (v[R], v[G], v[B]) = (r, g, b);
                }
                if bit(c, 11) {
                    v[A] = a;
                }
            }
            let mut take = |on: bool, field: usize, copies: &[usize]| {
                if on {
                    v[field] = f32::from_bits(self.next());
                    copies.iter().for_each(|&f| v[f] = v[field]);
                }
            };
            take(bit(c, 12), Z, &[]);
            take(bit(c, 13), WB, &[W0, W1]);
            take(bit(c, 14), W0, &[W1]);
            take(bit(c, 15), S0, &[S1]);
            take(bit(c, 15), T0, &[T1]);
            take(bit(c, 16), W1, &[]);
            take(bit(c, 17), S1, &[]);
            take(bit(c, 17), T1, &[]);
            match bits(c, 3, 3) {
                0 if n % 3 == 0 => self.first_vertex(v),
                1 if n == 0 => self.first_vertex(v),
                _ => self.next_vertex(v),
            }
        }
        self.skip(bits(c, 29, 3));
    }
}

/// Which chips a register offset addresses; none means all of them.
pub(crate) fn chips(target: u32) -> u32 {
    match bits(target, 8, 4) {
        0 => 0xf,
        n => n,
    }
}
