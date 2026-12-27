//! Names for instruction forms in the profile, written as in `coverage.txt`.

use std::fmt;

use x86::decode::{Insn, Rep};

/// An instruction form without its operands' values: prefixes, opcode and the
/// part of the ModRM byte that selects the operation.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct OpKey {
    op: u16,
    seg: Option<u8>,
    opsize: bool,
    addrsize: bool,
    lock: bool,
    rep: u8,
    rm: Rm,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Rm {
    None,
    Mem,
    Reg,
    GroupMem(u8),
    GroupReg(u8),
    /// The whole ModRM byte.
    X87(u8),
}

impl OpKey {
    pub fn new(i: &Insn, code32: bool) -> OpKey {
        let group = matches!(
            i.op,
            0x80..=0x83 | 0x8f | 0xc0 | 0xc1 | 0xc6 | 0xc7 | 0xd0..=0xd3 | 0xd8..=0xdf | 0xf6 | 0xf7 | 0xfe | 0xff | 0x100 | 0x101 | 0x171..=0x173 | 0x1ae | 0x1ba | 0x1c7
        );
        let rm = match i.mem {
            _ if !i.has_modrm => Rm::None,
            None if matches!(i.op, 0xd8..=0xdf) => Rm::X87(i.modrm),
            None if group => Rm::GroupReg(i.reg() as u8),
            None => Rm::Reg,
            Some(_) if group => Rm::GroupMem(i.reg() as u8),
            Some(_) => Rm::Mem,
        };
        OpKey {
            op: i.op,
            seg: i.seg_override.filter(|s| *s >= 4),
            opsize: i.opsize_prefix,
            addrsize: if i.code64 { !i.addr64 } else { i.addr32 != code32 },
            lock: i.lock,
            rep: match i.rep {
                Rep::None => 0,
                Rep::Rep => 0xf3,
                Rep::Repne => 0xf2,
            },
            rm,
        }
    }
}

impl fmt::Display for OpKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(s) = self.seg {
            write!(f, "{:02x} ", 0x60 + s)?;
        }
        for (on, byte) in [(self.addrsize, 0x67), (self.lock, 0xf0), (self.opsize, 0x66), (self.rep != 0, self.rep)] {
            if on {
                write!(f, "{byte:02x} ")?;
            }
        }
        match self.op >> 8 {
            0 => write!(f, "{:02x}", self.op)?,
            1 => write!(f, "0f {:02x}", self.op & 0xff)?,
            2 => write!(f, "0f 38 {:02x}", self.op & 0xff)?,
            _ => write!(f, "0f 3a {:02x}", self.op & 0xff)?,
        }
        match self.rm {
            Rm::None => Ok(()),
            Rm::Mem => write!(f, " m"),
            Rm::Reg => write!(f, " r"),
            Rm::GroupMem(n) => write!(f, " /{n} m"),
            Rm::GroupReg(n) => write!(f, " /{n} r"),
            Rm::X87(b) => write!(f, " {b:02x}"),
        }
    }
}
