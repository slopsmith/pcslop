//! x86 instruction decoder (one-byte, `0F`, `0F 38` and `0F 3A` maps).

use std::marker::PhantomData;

pub const MAX_LEN: usize = 15;

pub const NO_REG: u8 = 0xff;
/// A `MemOperand` base: the address of the next instruction.
pub const RIP: u8 = 0xfe;

/// The default operand and address size, by CS.D and CS.L.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodeSize {
    Bits16,
    Bits32,
    /// 32-bit operands and 64-bit addresses.
    Bits64,
}

/// REX prefix bits.
mod rex {
    pub const B: u8 = 1;
    pub const X: u8 = 2;
    pub const R: u8 = 4;
    pub const W: u8 = 8;
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Rep {
    #[default]
    None,
    /// `F3`: REP / REPE.
    Rep,
    /// `F2`: REPNE.
    Repne,
}

/// A decoded memory operand. The effective address is
/// `base + (index << scale) + disp`, truncated to 16 bits when `addr32` is false.
/// `disp` is sign-extended for a 64-bit address.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemOperand {
    pub base: u8,
    pub index: u8,
    pub scale: u8,
    pub disp: u32,
    /// Segment used when there is no override: SS for BP/EBP/ESP-based forms.
    pub default_seg: u8,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Insn {
    /// `0x000..=0x0ff` for the one-byte map, `0x100..=0x1ff` for `0F xx`,
    /// `0x200..=0x2ff` for `0F 38 xx` and `0x300..=0x3ff` for `0F 3A xx`.
    pub op: u16,
    pub len: u8,
    pub op32: bool,
    pub addr32: bool,
    /// 64-bit code. The next two and `rex` are clear in any other, and `addr32` is set in it.
    pub code64: bool,
    pub op64: bool,
    pub addr64: bool,
    /// The REX prefix, or 0.
    pub rex: u8,
    /// Set when a `66` prefix was present; SSE uses it as a mandatory prefix.
    pub opsize_prefix: bool,
    pub seg_override: Option<u8>,
    pub rep: Rep,
    pub lock: bool,
    pub has_modrm: bool,
    pub modrm: u8,
    pub mem: Option<MemOperand>,
    /// Sign-extended for a 64-bit operand.
    pub imm: u32,
    /// A second immediate, or the upper half of a 64-bit one.
    pub imm2: u32,
}

impl Insn {
    pub fn reg(&self) -> usize {
        ((self.modrm >> 3) & 7 | (self.rex & rex::R) << 1) as usize
    }

    pub fn rm(&self) -> usize {
        (self.modrm & 7 | (self.rex & rex::B) << 3) as usize
    }

    /// ModRM's `reg` field where it selects an operation or a segment register.
    pub fn ext(&self) -> usize {
        ((self.modrm >> 3) & 7) as usize
    }

    /// The register in the lowest three bits of the opcode.
    pub fn op_reg(&self) -> usize {
        (self.op as u8 & 7 | (self.rex & rex::B) << 3) as usize
    }

    pub fn seg(&self, mem: &MemOperand) -> usize {
        self.seg_override.unwrap_or(mem.default_seg) as usize
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeError<E> {
    /// The instruction would be longer than 15 bytes.
    TooLong,
    Fetch(E),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Imm {
    None = 0,
    B,
    W,
    /// 16 or 32 bits, by operand size.
    Z,
    /// 16, 32 or 64 bits, by operand size.
    V,
    /// 16, 32 or 64 bits, by address size (moffs).
    A,
    /// Far pointer: offset (Z) then a 16-bit selector.
    P,
    /// ENTER: 16-bit size then 8-bit level.
    WB,
}

const fn has_modrm_1(op: u8) -> bool {
    match op {
        0x00..=0x3f => op & 7 < 4,
        0x62 | 0x63 | 0x69 | 0x6b => true,
        0x80..=0x8f => true,
        0xc0 | 0xc1 | 0xc4..=0xc7 => true,
        0xd0..=0xd3 | 0xd8..=0xdf => true,
        0xf6 | 0xf7 | 0xfe | 0xff => true,
        _ => false,
    }
}

const fn has_modrm_0f(op: u8) -> bool {
    matches!(
        op,
        0x00..=0x03
            | 0x0d
            | 0x0f
            | 0x10..=0x23
            | 0x28..=0x2f
            | 0x40..=0x76
            | 0x78..=0x7f
            | 0x90..=0x9f
            | 0xa3..=0xa5
            | 0xab..=0xb7
            | 0xb9..=0xc7
            | 0xd0..=0xff
    )
}

const fn imm_1(op: u8) -> Imm {
    match op {
        0x00..=0x3f => match op & 7 {
            4 => Imm::B,
            5 => Imm::Z,
            _ => Imm::None,
        },
        0x68 | 0x69 | 0x81 | 0xa9 | 0xc7 | 0xe8 | 0xe9 => Imm::Z,
        0xb8..=0xbf => Imm::V,
        0x6a | 0x6b | 0x70..=0x7f | 0x80 | 0x82 | 0x83 | 0xa8 | 0xb0..=0xb7 => Imm::B,
        0xc0 | 0xc1 | 0xc6 | 0xcd | 0xd4 | 0xd5 | 0xe0..=0xe7 | 0xeb => Imm::B,
        0xa0..=0xa3 => Imm::A,
        0x9a | 0xea => Imm::P,
        0xc2 | 0xca => Imm::W,
        0xc8 => Imm::WB,
        0xf6 => Imm::B,
        0xf7 => Imm::Z,
        _ => Imm::None,
    }
}

const fn imm_0f(op: u8) -> Imm {
    match op {
        0x0f | 0x70..=0x73 | 0xa4 | 0xac | 0xba | 0xc2 | 0xc4..=0xc6 => Imm::B,
        0x80..=0x8f => Imm::Z,
        _ => Imm::None,
    }
}

/// What follows an opcode byte.
#[derive(Clone, Copy)]
struct Shape {
    prefix: bool,
    modrm: bool,
    /// For group 3 (`F6` and `F7`), the immediate of its first two instructions.
    imm: Imm,
}

const fn shapes(two_byte: bool) -> [Shape; 256] {
    let mut t = [Shape { prefix: false, modrm: false, imm: Imm::None }; 256];
    let mut i = 0;
    while i < 256 {
        let op = i as u8;
        t[i] = if two_byte {
            Shape { prefix: false, modrm: has_modrm_0f(op), imm: imm_0f(op) }
        } else {
            let prefix = matches!(op, 0x26 | 0x2e | 0x36 | 0x3e | 0x64..=0x67 | 0xf0 | 0xf2 | 0xf3);
            Shape { prefix, modrm: has_modrm_1(op), imm: imm_1(op) }
        };
        i += 1;
    }
    t
}

static ONE_BYTE: [Shape; 256] = shapes(false);
static TWO_BYTE: [Shape; 256] = shapes(true);

/// The bytes of an instruction, by offset from its start.
trait Bytes<E> {
    fn byte(&mut self, i: u32) -> Result<u8, E>;

    /// `n` bytes from `i` on, at most four.
    fn number(&mut self, i: u32, n: u32) -> Result<u32, DecodeError<E>> {
        let mut v = 0;
        for k in 0..n {
            if (i + k) as usize >= MAX_LEN {
                return Err(DecodeError::TooLong);
            }
            v |= (self.byte(i + k).map_err(DecodeError::Fetch)? as u32) << (8 * k);
        }
        Ok(v)
    }
}

impl<E, F: FnMut(u32) -> Result<u8, E>> Bytes<E> for F {
    fn byte(&mut self, i: u32) -> Result<u8, E> {
        self(i)
    }
}

/// Reads an instruction from start to end.
struct Cursor<B, E> {
    bytes: B,
    pos: u32,
    error: PhantomData<E>,
}

impl<E, B: Bytes<E>> Cursor<B, E> {
    #[inline(always)]
    fn next(&mut self) -> Result<u8, DecodeError<E>> {
        if self.pos as usize >= MAX_LEN {
            return Err(DecodeError::TooLong);
        }
        let b = self.bytes.byte(self.pos).map_err(DecodeError::Fetch)?;
        self.pos += 1;
        Ok(b)
    }

    /// The next `n` bytes as a number, at most four.
    #[inline(always)]
    fn number(&mut self, n: u32) -> Result<u32, DecodeError<E>> {
        let v = self.bytes.number(self.pos, n)?;
        self.pos += n;
        Ok(v)
    }
}

/// 16 bytes of code, and room to read past them.
struct Window([u8; 20]);

impl Bytes<()> for Window {
    #[inline(always)]
    fn byte(&mut self, i: u32) -> Result<u8, ()> {
        Ok(self.0[i as usize & 15])
    }

    #[inline(always)]
    fn number(&mut self, i: u32, n: u32) -> Result<u32, DecodeError<()>> {
        let i = i as usize;
        if i + n as usize > MAX_LEN {
            return Err(DecodeError::TooLong);
        }
        let v = u32::from_le_bytes([self.0[i], self.0[i + 1], self.0[i + 2], self.0[i + 3]]);
        Ok(v & (u32::MAX >> (32 - 8 * n)))
    }
}

/// Opcodes that 64-bit code does not have.
fn gone_in_64(op: u16) -> bool {
    matches!(op, 0x06 | 0x07 | 0x0e | 0x16 | 0x17 | 0x1e | 0x1f | 0x27 | 0x2f | 0x37 | 0x3f)
        || matches!(op, 0x60..=0x62 | 0x82 | 0x9a | 0xc4 | 0xc5 | 0xce | 0xd4..=0xd6 | 0xea)
}

/// Stands for every opcode that 64-bit code does not have. No CPU defines it.
pub const INVALID: u16 = 0x1ff;

/// Decodes one instruction. `fetch(i)` returns the byte at offset `i` from the
/// start of the instruction; `code32` is the default operand/address size.
pub fn decode<E>(code32: bool, fetch: impl FnMut(u32) -> Result<u8, E>) -> Result<Insn, DecodeError<E>> {
    decode_as(if code32 { CodeSize::Bits32 } else { CodeSize::Bits16 }, fetch)
}

/// Like `decode`, for 64-bit code, too.
#[inline]
pub fn decode_as<E>(size: CodeSize, fetch: impl FnMut(u32) -> Result<u8, E>) -> Result<Insn, DecodeError<E>> {
    decode_bytes(size, fetch)
}

#[inline]
fn decode_bytes<E>(size: CodeSize, fetch: impl Bytes<E>) -> Result<Insn, DecodeError<E>> {
    match size {
        CodeSize::Bits16 => decode_for::<E, false>(false, fetch),
        CodeSize::Bits32 => decode_for::<E, false>(true, fetch),
        CodeSize::Bits64 => decode_for::<E, true>(true, fetch),
    }
}

/// `decode_as` for the bytes of `window`, of which at most `MAX_LEN` count.
/// None if the instruction would be longer.
pub fn decode_window(size: CodeSize, window: u128) -> Option<Insn> {
    let mut bytes = [0; 20];
    bytes[..16].copy_from_slice(&window.to_le_bytes());
    decode_bytes(size, Window(bytes)).ok()
}

/// Compiled once more for 64-bit code, so that other code does not pay for it.
fn decode_for<E, const CODE64: bool>(code32: bool, bytes: impl Bytes<E>) -> Result<Insn, DecodeError<E>> {
    let code64 = CODE64;
    let mut insn = Insn { op32: code32, addr32: code32, code64, addr64: code64, ..Default::default() };
    let mut code = Cursor { bytes, pos: 0, error: PhantomData };

    let mut op = loop {
        let b = code.next()?;
        if code64 && b & 0xf0 == 0x40 {
            insn.rex = b;
            continue;
        }
        if !ONE_BYTE[b as usize].prefix {
            break b as u16;
        }
        insn.rex = 0;
        match b {
            0x26 | 0x2e | 0x36 | 0x3e if code64 => {}
            0x26 => insn.seg_override = Some(0),
            0x2e => insn.seg_override = Some(1),
            0x36 => insn.seg_override = Some(2),
            0x3e => insn.seg_override = Some(3),
            0x64 => insn.seg_override = Some(4),
            0x65 => insn.seg_override = Some(5),
            0x66 => {
                insn.op32 = !code32;
                insn.opsize_prefix = true;
            }
            0x67 if code64 => insn.addr64 = false,
            0x67 => insn.addr32 = !code32,
            0xf0 => insn.lock = true,
            0xf2 => insn.rep = Rep::Repne,
            _ => insn.rep = Rep::Rep,
        }
    };

    if insn.rex & rex::W != 0 {
        insn.op64 = true;
        insn.op32 = true;
    }

    let two_byte = op == 0x0f;
    if two_byte {
        op = 0x100 | code.next()? as u16;
        match op {
            0x138 => op = 0x200 | code.next()? as u16,
            0x13a => op = 0x300 | code.next()? as u16,
            _ => {}
        }
    }
    insn.op = op;
    if code64 && gone_in_64(op) {
        insn.op = INVALID;
        insn.len = code.pos as u8;
        return Ok(insn);
    }

    let shape = match op >> 8 {
        0 => ONE_BYTE[op as usize],
        1 => TWO_BYTE[op as usize & 0xff],
        2 => Shape { prefix: false, modrm: true, imm: Imm::None },
        _ => Shape { prefix: false, modrm: true, imm: Imm::B },
    };
    insn.has_modrm = shape.modrm;
    if insn.has_modrm {
        let modrm = code.next()?;
        insn.modrm = modrm;
        let md = modrm >> 6;
        let rm = modrm & 7;
        // MOV to/from control and debug registers ignores `mod` and always uses a register.
        let forced_reg = (0x120..=0x123).contains(&op);
        if md != 3 && !forced_reg {
            insn.mem = Some(if code64 { decode_mem64(md, rm, insn.rex, &mut code)? } else if insn.addr32 { decode_mem32(md, rm, &mut code)?.0 } else { decode_mem16(md, rm, &mut code)? });
        }
    }

    let z = if insn.op32 { 4 } else { 2 };
    match shape.imm {
        Imm::B | Imm::Z if matches!(op, 0xf6 | 0xf7) && insn.ext() >= 2 => {}
        Imm::None => {}
        Imm::B => insn.imm = code.number(1)?,
        Imm::W => insn.imm = code.number(2)?,
        Imm::Z => insn.imm = code.number(z)?,
        Imm::V => {
            insn.imm = code.number(z)?;
            if insn.op64 {
                insn.imm2 = code.number(4)?;
            }
        }
        Imm::A => {
            insn.imm = code.number(if insn.addr32 { 4 } else { 2 })?;
            if insn.addr64 {
                insn.imm2 = code.number(4)?;
            }
        }
        Imm::P => {
            insn.imm = code.number(z)?;
            insn.imm2 = code.number(2)?;
        }
        Imm::WB => {
            insn.imm = code.number(2)?;
            insn.imm2 = code.number(1)?;
        }
    }

    insn.len = code.pos as u8;
    Ok(insn)
}

fn decode_mem16<E>(md: u8, rm: u8, code: &mut Cursor<impl Bytes<E>, E>) -> Result<MemOperand, DecodeError<E>> {
    use crate::cpu::{EBP, EBX, EDI, ESI};
    const SS: u8 = crate::cpu::SS as u8;
    const DS: u8 = crate::cpu::DS as u8;
    let (base, index, seg) = match rm {
        0 => (EBX as u8, ESI as u8, DS),
        1 => (EBX as u8, EDI as u8, DS),
        2 => (EBP as u8, ESI as u8, SS),
        3 => (EBP as u8, EDI as u8, SS),
        4 => (ESI as u8, NO_REG, DS),
        5 => (EDI as u8, NO_REG, DS),
        6 if md == 0 => (NO_REG, NO_REG, DS),
        6 => (EBP as u8, NO_REG, SS),
        _ => (EBX as u8, NO_REG, DS),
    };
    let disp = match (md, rm) {
        (0, 6) | (2, _) => code.number(2)?,
        (1, _) => code.next()? as i8 as i32 as u32,
        _ => 0,
    };
    Ok(MemOperand { base, index, scale: 0, disp, default_seg: seg })
}

/// The operand and its SIB byte, or 0.
fn decode_mem32<E>(md: u8, rm: u8, code: &mut Cursor<impl Bytes<E>, E>) -> Result<(MemOperand, u8), DecodeError<E>> {
    const SS: u8 = crate::cpu::SS as u8;
    const DS: u8 = crate::cpu::DS as u8;
    let mut m = MemOperand { base: rm, index: NO_REG, scale: 0, disp: 0, default_seg: DS };
    let mut disp32 = md == 2;
    let mut sib = 0;
    if rm == 4 {
        sib = code.next()?;
        let base = sib & 7;
        let index = (sib >> 3) & 7;
        m.scale = sib >> 6;
        m.index = if index == 4 { NO_REG } else { index };
        m.base = base;
        if base == 5 && md == 0 {
            m.base = NO_REG;
            disp32 = true;
        }
    } else if rm == 5 && md == 0 {
        m.base = NO_REG;
        disp32 = true;
    }
    if m.base == 4 || m.base == 5 {
        m.default_seg = SS;
    }
    if disp32 {
        m.disp = code.number(4)?;
    } else if md == 1 {
        m.disp = code.next()? as i8 as i32 as u32;
    }
    Ok((m, sib))
}

fn decode_mem64<E>(md: u8, rm: u8, prefix: u8, code: &mut Cursor<impl Bytes<E>, E>) -> Result<MemOperand, DecodeError<E>> {
    if md == 0 && rm == 5 {
        let disp = code.number(4)?;
        return Ok(MemOperand { base: RIP, index: NO_REG, scale: 0, disp, default_seg: crate::cpu::DS as u8 });
    }
    let (mut m, sib) = decode_mem32(md, rm, code)?;
    // Index 4 means none only without REX.X, so the field has to be read from the SIB byte itself.
    if rm == 4 && prefix & rex::X != 0 {
        m.index = (sib >> 3) & 7 | 8;
    }
    if m.base != NO_REG && prefix & rex::B != 0 {
        m.base |= 8;
        m.default_seg = crate::cpu::DS as u8;
    }
    Ok(m)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dec(code32: bool, bytes: &[u8]) -> Insn {
        decode::<()>(code32, |i| bytes.get(i as usize).copied().ok_or(())).unwrap()
    }

    #[test]
    fn a_window_decodes_like_its_bytes() {
        let mut state = 1u128;
        for round in 0..400_000u32 {
            state = state.wrapping_mul(0x2360_ed05_1fc6_5da4_4385_df64_9fcc_f645).wrapping_add(1);
            let mut bytes = (state ^ state >> 64).to_le_bytes();
            bytes[(round >> 16 & 3) as usize] = round as u8;
            bytes[(round >> 16 & 3) as usize + 1] = (round >> 8) as u8;
            for size in [CodeSize::Bits16, CodeSize::Bits32, CodeSize::Bits64] {
                let by_byte = decode_as::<()>(size, |i| Ok(bytes[i as usize]));
                assert_eq!(decode_window(size, u128::from_le_bytes(bytes)), by_byte.ok(), "{size:?} {bytes:02x?}");
            }
        }
    }

    #[test]
    fn a_window_of_prefixes_is_no_instruction() {
        let window = u128::from_le_bytes([0x66; 16]);
        assert_eq!(decode_window(CodeSize::Bits32, window), None);
        assert_eq!(decode_window(CodeSize::Bits32, window ^ (0x66 ^ 0x90) << 112), Some(Insn { op: 0x90, len: 15, addr32: true, opsize_prefix: true, ..Default::default() }));
    }

    #[test]
    fn decodes_sib_with_disp8() {
        let i = dec(true, &[0x8b, 0x44, 0x24, 0x08]);
        assert_eq!((i.op, i.len), (0x8b, 4));
        assert_eq!(i.mem, Some(MemOperand { base: 4, index: NO_REG, scale: 0, disp: 8, default_seg: 2 }));
    }

    #[test]
    fn decodes_16bit_bp_disp_as_ss() {
        let i = dec(false, &[0x88, 0x5e, 0x60]);
        assert_eq!(i.mem.unwrap().default_seg, 2);
        assert_eq!(i.mem.unwrap().disp, 0x60);
    }

    #[test]
    fn decodes_prefixes_and_far_jump() {
        let i = dec(false, &[0x66, 0xea, 0x78, 0x56, 0x34, 0x12, 0x08, 0x00]);
        assert!(i.op32);
        assert_eq!((i.imm, i.imm2, i.len), (0x1234_5678, 8, 8));
    }

    #[test]
    fn group3_test_takes_immediate_only_for_test() {
        assert_eq!(dec(true, &[0xf6, 0xc0, 0x01]).len, 3);
        assert_eq!(dec(true, &[0xf6, 0xd0]).len, 2);
    }

    #[test]
    fn sse_opcodes_take_imm8_only_where_defined() {
        assert_eq!(dec(true, &[0x66, 0x0f, 0x73, 0xfb, 0x03]).len, 5);
        assert_eq!(dec(true, &[0x0f, 0xc2, 0x41, 0x10, 0x01]).len, 5);
        assert_eq!(dec(true, &[0xf2, 0x0f, 0x70, 0xc1, 0x1b]).len, 5);
        assert_eq!(dec(true, &[0x66, 0x0f, 0xc5, 0xc1, 0x07]).len, 5);
        assert_eq!(dec(true, &[0x0f, 0xc6, 0xc1, 0x44]).len, 4);
        assert_eq!(dec(true, &[0x0f, 0x77]).len, 2);
        assert_eq!(dec(true, &[0x66, 0x0f, 0xd6, 0xc1]).len, 4);
        assert_eq!(dec(true, &[0x0f, 0xae, 0xf8]).len, 3);
    }

    #[test]
    fn mandatory_66_is_recorded_separately_from_operand_size() {
        let i = dec(false, &[0x66, 0x0f, 0x58, 0xc1]);
        assert!(i.opsize_prefix);
        let i = dec(true, &[0x66, 0xf3, 0x0f, 0x6f, 0xc1]);
        assert_eq!((i.opsize_prefix, i.rep), (true, Rep::Rep));
    }

    #[test]
    fn three_byte_maps_take_modrm_and_0f3a_takes_imm8() {
        let i = dec(true, &[0x66, 0x0f, 0x38, 0x00, 0x44, 0x24, 0x08]);
        assert_eq!((i.op, i.len, i.mem.is_some()), (0x200, 7, true));
        let i = dec(true, &[0x0f, 0x38, 0x1c, 0xc1]);
        assert_eq!((i.op, i.len, i.mem), (0x21c, 4, None));
        let i = dec(true, &[0x66, 0x0f, 0x3a, 0x0f, 0xc1, 0x05]);
        assert_eq!((i.op, i.len, i.imm), (0x30f, 6, 5));
        let i = dec(false, &[0x0f, 0x3a, 0x0f, 0x06, 0x34, 0x12, 0x09]);
        assert_eq!((i.op, i.len, i.imm), (0x30f, 7, 9));
    }

    fn dec64(bytes: &[u8]) -> Insn {
        decode_as::<()>(CodeSize::Bits64, |i| bytes.get(i as usize).copied().ok_or(())).unwrap()
    }

    #[test]
    fn rex_extends_registers_and_counts_only_right_before_the_opcode() {
        let i = dec64(&[0x4d, 0x8b, 0x44, 0xa5, 0x08]);
        assert_eq!((i.op, i.op64, i.reg()), (0x8b, true, 8));
        assert_eq!(i.mem, Some(MemOperand { base: 13, index: NO_REG, scale: 2, disp: 8, default_seg: 3 }));
        let i = dec64(&[0x4e, 0x8b, 0x04, 0x25, 0x10, 0, 0, 0]);
        assert_eq!(i.mem, Some(MemOperand { base: NO_REG, index: 12, scale: 0, disp: 0x10, default_seg: 3 }));
        let i = dec64(&[0x48, 0x66, 0x89, 0xc3]);
        assert_eq!((i.rex, i.op64, i.op32), (0, false, false));
        let i = dec64(&[0x66, 0x48, 0x89, 0xc3]);
        assert_eq!((i.op64, i.opsize_prefix), (true, true));
        assert_eq!(dec64(&[0x41, 0xbf, 1, 0, 0, 0]).op_reg(), 15);
    }

    #[test]
    fn long_mode_addresses_and_immediates() {
        let i = dec64(&[0x8b, 0x05, 0xf0, 0xff, 0xff, 0xff]);
        assert_eq!(i.mem, Some(MemOperand { base: RIP, index: NO_REG, scale: 0, disp: 0xffff_fff0, default_seg: 3 }));
        let i = dec64(&[0x48, 0xb8, 1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!((i.imm, i.imm2, i.len), (0x0403_0201, 0x0807_0605, 10));
        let i = dec64(&[0xa1, 1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!((i.imm2, i.len), (0x0807_0605, 9));
        let i = dec64(&[0x67, 0xa1, 1, 2, 3, 4]);
        assert_eq!((i.addr64, i.addr32, i.len), (false, true, 6));
        assert_eq!(dec64(&[0x48, 0xc7, 0xc0, 1, 2, 3, 4]).len, 7);
        assert_eq!(dec64(&[0x2e, 0x64, 0x3e, 0x8b, 0x00]).seg_override, Some(4));
    }

    #[test]
    fn opcodes_that_long_mode_dropped_are_invalid() {
        for op in [0x06, 0x27, 0x60, 0x62, 0x82, 0x9a, 0xc4, 0xce, 0xd4, 0xd6, 0xea] {
            assert_eq!(dec64(&[op, 0, 0, 0, 0, 0, 0, 0]).op, INVALID, "{op:#x}");
            assert_ne!(dec(true, &[op, 0, 0, 0, 0, 0, 0, 0]).op, INVALID);
        }
    }

    #[test]
    fn rejects_too_long() {
        let bytes = [0x26u8; 16];
        assert_eq!(decode::<()>(true, |i| Ok(bytes[i as usize])), Err(DecodeError::TooLong));
    }
}
