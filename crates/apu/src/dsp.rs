//! A Motorola DSP56300 core, as the APU's global and encode processors have it.
//!
//! An interpreter over predecoded instructions. How each instruction behaves,
//! down to the flags, follows Matt Borgerson's dsp56300 (MIT), whose results
//! were compared with an Xbox; the tests replay those comparisons.

mod core;
mod decode;

pub use self::core::Core;

/// Register numbers, as the instruction set encodes them.
pub mod reg {
    pub const NONE: u8 = 0;
    /// X1 and X0 as one 48-bit operand of the ALU, and Y1 and Y0.
    pub const X: u8 = 1;
    pub const Y: u8 = 2;
    pub const X0: u8 = 4;
    pub const X1: u8 = 5;
    pub const Y0: u8 = 6;
    pub const Y1: u8 = 7;
    pub const A0: u8 = 8;
    pub const B0: u8 = 9;
    pub const A2: u8 = 10;
    pub const B2: u8 = 11;
    pub const A1: u8 = 12;
    pub const B1: u8 = 13;
    pub const A: u8 = 14;
    pub const B: u8 = 15;
    pub const R0: u8 = 16;
    pub const N0: u8 = 24;
    pub const M0: u8 = 32;
    pub const VBA: u8 = 0x30;
    pub const SC: u8 = 0x31;
    pub const SR: u8 = 0x39;
    pub const OMR: u8 = 0x3a;
    pub const SP: u8 = 0x3b;
    pub const SSH: u8 = 0x3c;
    pub const SSL: u8 = 0x3d;
    pub const LA: u8 = 0x3e;
    pub const LC: u8 = 0x3f;
}

/// The words of a DSP's memories, and what is decoded of its program.
pub struct Memory {
    x: Vec<u32>,
    y: Vec<u32>,
    p: Vec<u32>,
    code: Vec<decode::Slot>,
}

/// Words of the mix buffer, at [`MIXBUF`] in X memory.
pub const MIXBUF_LEN: usize = 0x400;
pub const MIXBUF: usize = 0x1400;
/// The mix buffer is also the top of the global processor's X memory.
const MIXBUF_ALIAS: usize = 0xc00;

impl Memory {
    pub fn new(x: usize, y: usize, p: usize) -> Memory {
        Memory { x: vec![0; x], y: vec![0; y], p: vec![0; p], code: vec![decode::UNDECODED; p] }
    }

    fn x_index(address: u32) -> usize {
        let address = address as usize;
        if (MIXBUF..MIXBUF + MIXBUF_LEN).contains(&address) { address - MIXBUF + MIXBUF_ALIAS } else { address }
    }

    #[inline]
    pub fn x(&self, address: u32) -> u32 {
        self.x.get(Self::x_index(address)).copied().unwrap_or(0)
    }

    #[inline]
    pub fn y(&self, address: u32) -> u32 {
        self.y.get(address as usize).copied().unwrap_or(0)
    }

    #[inline]
    pub fn p(&self, address: u32) -> u32 {
        self.p.get(address as usize).copied().unwrap_or(0)
    }

    #[inline]
    pub fn set_x(&mut self, address: u32, value: u32) {
        if let Some(word) = self.x.get_mut(Self::x_index(address)) {
            *word = value & 0xff_ffff;
        }
    }

    #[inline]
    pub fn set_y(&mut self, address: u32, value: u32) {
        if let Some(word) = self.y.get_mut(address as usize) {
            *word = value & 0xff_ffff;
        }
    }

    pub fn set_p(&mut self, address: u32, value: u32) {
        let address = address as usize;
        let value = value & 0xff_ffff;
        if self.p.get(address).is_none_or(|&old| old == value) {
            return;
        }
        self.p[address] = value;
        self.code[address] = decode::UNDECODED;
        if address > 0 {
            self.code[address - 1] = decode::UNDECODED;
        }
    }

    pub fn mixbuf(&mut self) -> &mut [u32] {
        &mut self.x[MIXBUF_ALIAS..][..MIXBUF_LEN]
    }
}

impl snapshot::Snap for Memory {
    const SCHEMA: u64 = snapshot::fnv(b"dsp memory");

    fn save(&self, w: &mut snapshot::Writer) {
        w.put(&self.x);
        w.put(&self.y);
        w.put(&self.p);
    }

    fn load(&mut self, r: &mut snapshot::Reader<'_>) -> snapshot::Result<()> {
        for memory in [&mut self.x, &mut self.y, &mut self.p] {
            let len = memory.len();
            r.get(memory)?;
            if memory.len() != len {
                return Err(snapshot::Error::new("a DSP memory has another size"));
            }
        }
        self.code.fill(decode::UNDECODED);
        Ok(())
    }
}

/// The peripheral registers at the top of X memory.
pub trait Bus {
    fn read(&mut self, address: u32) -> u32;
    /// Returns whether the core has to stop.
    fn write(&mut self, memory: &mut Memory, address: u32, value: u32) -> bool;
}
