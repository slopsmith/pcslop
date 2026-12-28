//! The APU's registers, by the names that xemu's hw/xbox/mcpx/apu/apu_regs.h
//! has for them (espes, Jannik Vogel, Matt Borgerson; LGPL-2.0-or-later).

use snapshot::Snap;

pub const ISTS: u32 = 0x1000;
pub const IEN: u32 = 0x1004;
pub const FECTL: u32 = 0x1100;
pub const FECV: u32 = 0x1110;
pub const FEAV: u32 = 0x1118;
pub const FENADDR: u32 = 0x115c;
pub const FEDECMETH: u32 = 0x1300;
pub const FEDECPARAM: u32 = 0x1304;
pub const FEMEMADDR: u32 = 0x1324;
pub const FEMEMDATA: u32 = 0x1334;
pub const FETFORCE1: u32 = 0x1504;
pub const SECTL: u32 = 0x2000;
pub const XGSCNT: u32 = 0x200c;
pub const VPVADDR: u32 = 0x202c;
pub const VPSGEADDR: u32 = 0x2030;
pub const VPSSLADDR: u32 = 0x2034;
pub const GPSADDR: u32 = 0x2040;
pub const GPFADDR: u32 = 0x2044;
pub const EPSADDR: u32 = 0x2048;
pub const EPFADDR: u32 = 0x204c;
/// First of the three voice lists' registers: top, current and next voice, for 2D, 3D and multipass.
pub const TVL2D: u32 = 0x2054;
pub const GPSMAXSGE: u32 = 0x20d4;
pub const GPFMAXSGE: u32 = 0x20d8;
pub const EPSMAXSGE: u32 = 0x20dc;
pub const EPFMAXSGE: u32 = 0x20e0;
pub const GPOFBASE0: u32 = 0x3024;
pub const GPIFBASE0: u32 = 0x3064;
pub const EPOFBASE0: u32 = 0x4024;
pub const EPIFBASE0: u32 = 0x4064;

/// Interrupt bits of ISTS and IEN.
pub const GINT: u32 = 1;
pub const FETINT: u32 = 1 << 4;
pub const FENINT: u32 = 1 << 5;
pub const FEVINT: u32 = 1 << 6;

/// Method modes in FECTL.
pub const METHOD_MODE: u32 = 0xe0;
pub const HALTED: u32 = 0x80;
pub const TRAPPED: u32 = 0xe0;
pub const TRAP_REASON: u32 = 0xf00;
pub const TRAP_REQUESTED: u32 = 0xf00;

/// SECTL bits that start the sample counter, and all else with it.
pub const COUNTER_MODE: u32 = 0x18;

/// Bytes of plain registers in front of the windows.
pub const LEN: u32 = 0x2_0000;

#[derive(Snap)]
pub struct Registers {
    words: Vec<u32>,
}

impl Registers {
    pub fn new() -> Registers {
        Registers { words: vec![0; LEN as usize / 4] }
    }

    pub fn get(&self, offset: u32) -> u32 {
        self.words[(offset % LEN / 4) as usize]
    }

    pub fn set(&mut self, offset: u32, value: u32) {
        self.words[(offset % LEN / 4) as usize] = value;
    }
}
