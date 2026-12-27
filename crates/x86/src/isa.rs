//! Which instruction set extension each SIMD instruction came with, so that a
//! CPU without it raises #UD.

use crate::decode::{Insn, Rep};

/// A set of extensions. Two of AMD's overlap Intel's: the K7's extended MMX is
/// the part of SSE that works on MMX registers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Isa(u16);

#[allow(non_upper_case_globals)]
impl Isa {
    pub const Mmx: Isa = Isa(1 << 0);
    pub const Sse: Isa = Isa(1 << 1);
    pub const Sse2: Isa = Isa(1 << 2);
    pub const Sse3: Isa = Isa(1 << 3);
    pub const Ssse3: Isa = Isa(1 << 4);
    /// AMD's MMX extensions, all of them also in SSE.
    pub const MmxExt: Isa = Isa(1 << 5);
    pub const ThreeDNow: Isa = Isa(1 << 6);
    pub const ThreeDNowExt: Isa = Isa(1 << 7);
    pub const Syscall: Isa = Isa(1 << 8);
    pub const LongMode: Isa = Isa(1 << 9);
    /// CMPXCHG16B.
    pub const Cx16: Isa = Isa(1 << 10);
    /// LAHF and SAHF in 64-bit code.
    pub const Lahf64: Isa = Isa(1 << 11);

    pub const fn or(self, other: Isa) -> Isa {
        Isa(self.0 | other.0)
    }

    /// Whether a CPU with this set runs an instruction that came with any of `needed`.
    pub const fn runs(self, needed: Isa) -> bool {
        self.0 & needed.0 != 0
    }
}

/// The extensions that have `insn`, any one of which is enough. `Isa::Mmx`
/// stands for everything older than SSE, too.
#[inline]
pub fn needs(insn: &Insn) -> Isa {
    if insn.op < 0x100 { Isa::Mmx } else { needs_of_two_bytes(insn) }
}

fn needs_of_two_bytes(insn: &Insn) -> Isa {
    let prefixed = insn.opsize_prefix || insn.rep != Rep::None;
    // A 66 or F2 prefix selects double precision.
    let double = match insn.rep {
        Rep::None => insn.opsize_prefix,
        Rep::Rep => false,
        Rep::Repne => true,
    };
    let fp = if double { Isa::Sse2 } else { Isa::Sse };
    let mmx = if prefixed { Isa::Sse2 } else { Isa::Mmx };
    let mmx_of_sse = if prefixed { Isa::Sse2 } else { Isa::Sse.or(Isa::MmxExt) };
    match insn.op {
        0x200..=0x3ff => Isa::Ssse3,
        0x105 | 0x107 => Isa::Syscall,
        0x10d | 0x10e => Isa::ThreeDNow,
        0x10f => match insn.imm {
            0x0c | 0x1c | 0x8a | 0x8e | 0xbb => Isa::ThreeDNowExt,
            _ => Isa::ThreeDNow,
        },
        0x112 if insn.rep != Rep::None => Isa::Sse3,
        0x116 if insn.rep == Rep::Rep => Isa::Sse3,
        0x17c | 0x17d | 0x1d0 | 0x1f0 => Isa::Sse3,
        0x15a | 0x15b | 0x16c | 0x16d | 0x1c3 | 0x1d4 | 0x1d6 | 0x1e6 | 0x1f4 | 0x1fb => Isa::Sse2,
        0x110..=0x117 | 0x128..=0x12f | 0x150..=0x15f | 0x1c2 | 0x1c6 => fp,
        0x170 | 0x1c4 | 0x1c5 | 0x1d7 | 0x1da | 0x1de | 0x1e0 | 0x1e3 | 0x1e4 | 0x1e7 | 0x1ea | 0x1ee | 0x1f6 | 0x1f7 => mmx_of_sse,
        0x160..=0x17f | 0x1d1..=0x1fe => mmx,
        0x1ae => match (insn.ext(), insn.mem.is_some()) {
            (0 | 1, true) => Isa::Mmx,
            (2 | 3, true) => Isa::Sse,
            (7, false) => Isa::Sse.or(Isa::MmxExt),
            _ => Isa::Sse2,
        },
        _ => Isa::Mmx,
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
        assert_eq!(of(&[0x0f, 0x70, 0xc1, 0]), Isa::Sse.or(Isa::MmxExt), "pshufw");
        assert_eq!(of(&[0x66, 0x0f, 0xc6, 0xc1, 0]), Isa::Sse2, "shufpd");
        assert_eq!(of(&[0xf3, 0x0f, 0x12, 0xc1]), Isa::Sse3, "movsldup");
        assert_eq!(of(&[0x66, 0x0f, 0x12, 0x00]), Isa::Sse2, "movlpd");
        assert_eq!(of(&[0x0f, 0x38, 0x00, 0xc1]), Isa::Ssse3, "pshufb");
    }

    #[test]
    fn group_15_goes_by_its_register_field_and_operand() {
        assert_eq!(of(&[0x0f, 0xae, 0x00]), Isa::Mmx, "fxsave");
        assert_eq!(of(&[0x0f, 0xae, 0x10]), Isa::Sse, "ldmxcsr");
        assert_eq!(of(&[0x0f, 0xae, 0xf8]), Isa::Sse.or(Isa::MmxExt), "sfence");
        assert_eq!(of(&[0x0f, 0xae, 0x38]), Isa::Sse2, "clflush");
        assert_eq!(of(&[0x0f, 0xae, 0xe8]), Isa::Sse2, "lfence");
    }

    #[test]
    fn ordinary_instructions_need_nothing() {
        for bytes in [&[0x90][..], &[0xf3, 0x90], &[0x0f, 0xa2], &[0x0f, 0x18, 0x08], &[0x0f, 0x77], &[0x0f, 0xc8]] {
            assert_eq!(of(bytes), Isa::Mmx, "{bytes:x?}");
        }
    }

    #[test]
    fn a_k7_runs_the_mmx_part_of_sse_and_3dnow() {
        let k7 = crate::cpuid::Model::Athlon.isa();
        assert!(k7.runs(of(&[0x0f, 0xe7, 0x00])), "movntq");
        assert!(!k7.runs(of(&[0x0f, 0x58, 0xc1])), "addps");
        assert!(!k7.runs(of(&[0x66, 0x0f, 0xe7, 0x00])), "movntdq");
        assert!(k7.runs(of(&[0x0f, 0x0f, 0xc1, 0x9e])), "pfadd");
        assert!(k7.runs(of(&[0x0f, 0x0f, 0xc1, 0xbb])), "pswapd");
        let p3 = crate::cpuid::Model::PentiumIII.isa();
        assert!(p3.runs(of(&[0x0f, 0xe7, 0x00])));
        assert!(!p3.runs(of(&[0x0f, 0x0f, 0xc1, 0x9e])));
        assert!(!p3.runs(of(&[0x0f, 0x05])), "syscall");
    }
}
