//! Which instruction set extension each SIMD instruction came with, so that a
//! CPU without it raises #UD.

use crate::decode::{Insn, Rep};

/// Each level has everything below it, as on Intel's CPUs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Isa {
    Mmx,
    Sse,
    Sse2,
    Sse3,
    Ssse3,
}

/// The extension `insn` needs. `Isa::Mmx` stands for everything older than SSE, too.
pub fn needs(insn: &Insn) -> Isa {
    use Isa::*;
    let prefixed = insn.opsize_prefix || insn.rep != Rep::None;
    // A 66 or F2 prefix selects double precision.
    let double = match insn.rep {
        Rep::None => insn.opsize_prefix,
        Rep::Rep => false,
        Rep::Repne => true,
    };
    let fp = if double { Sse2 } else { Sse };
    let mmx = if prefixed { Sse2 } else { Mmx };
    let mmx_of_sse = if prefixed { Sse2 } else { Sse };
    match insn.op {
        0x200..=0x3ff => Ssse3,
        0x112 if insn.rep != Rep::None => Sse3,
        0x116 if insn.rep == Rep::Rep => Sse3,
        0x17c | 0x17d | 0x1d0 | 0x1f0 => Sse3,
        0x15a | 0x15b | 0x16c | 0x16d | 0x1c3 | 0x1d4 | 0x1d6 | 0x1e6 | 0x1f4 | 0x1fb => Sse2,
        0x110..=0x117 | 0x128..=0x12f | 0x150..=0x15f | 0x1c2 => fp,
        0x170 | 0x1c4..=0x1c6 | 0x1d7 | 0x1da | 0x1de | 0x1e0 | 0x1e3 | 0x1e4 | 0x1e7 | 0x1ea | 0x1ee | 0x1f6 | 0x1f7 => mmx_of_sse,
        0x160..=0x17f | 0x1d1..=0x1fe => mmx,
        0x1ae => match (insn.reg(), insn.mem.is_some()) {
            (0 | 1, true) => Mmx,
            (2 | 3, true) | (7, false) => Sse,
            _ => Sse2,
        },
        _ => Mmx,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::decode;

    fn of(bytes: &[u8]) -> Isa {
        needs(&decode::<()>(true, |i| Ok(bytes.get(i as usize).copied().unwrap_or(0))).unwrap())
    }

    #[test]
    fn prefixes_tell_the_generations_of_an_opcode_apart() {
        assert_eq!(of(&[0x0f, 0x58, 0xc1]), Isa::Sse, "addps");
        assert_eq!(of(&[0xf3, 0x0f, 0x58, 0xc1]), Isa::Sse, "addss");
        assert_eq!(of(&[0x66, 0x0f, 0x58, 0xc1]), Isa::Sse2, "addpd");
        assert_eq!(of(&[0xf2, 0x0f, 0x58, 0xc1]), Isa::Sse2, "addsd");
        assert_eq!(of(&[0x0f, 0x6f, 0xc1]), Isa::Mmx, "movq mm");
        assert_eq!(of(&[0x66, 0x0f, 0x6f, 0xc1]), Isa::Sse2, "movdqa");
        assert_eq!(of(&[0xf3, 0x0f, 0x7e, 0xc1]), Isa::Sse2, "movq xmm");
        assert_eq!(of(&[0x0f, 0x70, 0xc1, 0]), Isa::Sse, "pshufw");
        assert_eq!(of(&[0xf3, 0x0f, 0x12, 0xc1]), Isa::Sse3, "movsldup");
        assert_eq!(of(&[0x66, 0x0f, 0x12, 0x00]), Isa::Sse2, "movlpd");
        assert_eq!(of(&[0x0f, 0x38, 0x00, 0xc1]), Isa::Ssse3, "pshufb");
    }

    #[test]
    fn group_15_goes_by_its_register_field_and_operand() {
        assert_eq!(of(&[0x0f, 0xae, 0x00]), Isa::Mmx, "fxsave");
        assert_eq!(of(&[0x0f, 0xae, 0x10]), Isa::Sse, "ldmxcsr");
        assert_eq!(of(&[0x0f, 0xae, 0xf8]), Isa::Sse, "sfence");
        assert_eq!(of(&[0x0f, 0xae, 0x38]), Isa::Sse2, "clflush");
        assert_eq!(of(&[0x0f, 0xae, 0xe8]), Isa::Sse2, "lfence");
    }

    #[test]
    fn ordinary_instructions_need_nothing() {
        for bytes in [&[0x90][..], &[0xf3, 0x90], &[0x0f, 0xa2], &[0x0f, 0x18, 0x08], &[0x0f, 0x77], &[0x0f, 0xc8]] {
            assert_eq!(of(bytes), Isa::Mmx, "{bytes:x?}");
        }
    }
}
