use super::{Ctx, Exception, Exit, Leave, Trap, step_cold, vector};
use crate::bus::Bus;
use crate::cpu::{Cpu, Segment, attr, cr0, cr4, flags};
use crate::decode::Insn;
use crate::fpu::{F80, exc, sw};

const CODE: u32 = 0x1000;
const DATA: u32 = 0x2000;

struct Ram(Vec<u8>);

impl Bus for Ram {
    fn read8(&mut self, addr: u32) -> u8 {
        self.0[addr as usize & 0xf_ffff]
    }

    fn write8(&mut self, addr: u32, value: u8) {
        self.0[addr as usize & 0xf_ffff] = value;
    }

    fn io_read(&mut self, _: u16, _: u8) -> u32 {
        0
    }

    fn io_write(&mut self, _: u16, _: u8, _: u32) {}
}

/// A bus on which an interrupt waits.
struct Interrupting<'a>(&'a mut Ram);

impl Bus for Interrupting<'_> {
    fn read8(&mut self, addr: u32) -> u8 {
        self.0.read8(addr)
    }

    fn write8(&mut self, addr: u32, v: u8) {
        self.0.write8(addr, v)
    }

    fn io_read(&mut self, _port: u16, _size: u8) -> u32 {
        0
    }

    fn io_write(&mut self, _port: u16, _size: u8, _v: u32) {}

    fn intr(&mut self) -> bool {
        true
    }
}

struct Machine {
    cpu: Cpu,
    ram: Ram,
}

impl Machine {
    /// Flat 32-bit protected mode with SSE enabled and CR0.NE set.
    fn new() -> Machine {
        let mut cpu = Cpu::new();
        let flat = |code: bool| Segment {
            selector: if code { 8 } else { 0x10 },
            attr: attr::P | attr::S | attr::RW | attr::ACCESSED | attr::DB | attr::G | if code { attr::CODE } else { 0 },
            base: 0,
            limit: 0xffff_ffff,
        };
        for (i, s) in cpu.segs.iter_mut().enumerate() {
            *s = flat(i == crate::cpu::CS);
        }
        cpu.cr0 = cr0::PE | cr0::ET | cr0::NE;
        cpu.cr4 = cr4::OSFXSR | cr4::OSXMMEXCPT;
        Machine { cpu, ram: Ram(vec![0; 1 << 20]) }
    }

    fn with_ssse3() -> Machine {
        let mut mc = Machine::new();
        mc.cpu.model = crate::cpuid::Model::Core2;
        mc
    }

    fn run(&mut self, code: &[u8]) -> Result<(), Exception> {
        self.ram.0[CODE as usize..CODE as usize + code.len()].copy_from_slice(code);
        self.cpu.eip = CODE as u64;
        let end = CODE + code.len() as u32;
        while self.cpu.eip < end as u64 {
            let start = self.cpu.eip;
            let mut ctx = Ctx { cpu: &mut self.cpu, bus: &mut self.ram, insn: Insn::default(), start_eip: start, port_access: 0, leave: None };
            match ctx.exec() {
                Ok(()) => {}
                Err(Trap::Fault(e)) => {
                    self.cpu.eip = start;
                    return Err(e);
                }
                Err(Trap::Unimplemented(what)) => panic!("unimplemented: {what}"),
                Err(Trap::Left) => unreachable!("only asked for by step_cold"),
            }
        }
        Ok(())
    }

    /// Runs one instruction already in memory at `eip`, restoring EIP on a fault.
    fn run_at(&mut self, eip: u32) -> Result<(), Exception> {
        self.cpu.eip = eip as u64;
        let mut ctx = Ctx { cpu: &mut self.cpu, bus: &mut self.ram, insn: Insn::default(), start_eip: eip as u64, port_access: 0, leave: None };
        match ctx.exec() {
            Ok(()) => Ok(()),
            Err(Trap::Fault(e)) => {
                self.cpu.eip = eip as u64;
                Err(e)
            }
            Err(Trap::Unimplemented(what)) => panic!("unimplemented: {what}"),
            Err(Trap::Left) => unreachable!("only asked for by step_cold"),
        }
    }

    fn put(&mut self, addr: u32, bytes: &[u8]) {
        self.ram.0[addr as usize..addr as usize + bytes.len()].copy_from_slice(bytes);
    }

    fn get(&self, addr: u32, n: usize) -> &[u8] {
        &self.ram.0[addr as usize..addr as usize + n]
    }

    fn put_f64(&mut self, addr: u32, v: f64) {
        self.put(addr, &v.to_le_bytes());
    }

    fn get_f64(&self, addr: u32) -> f64 {
        f64::from_le_bytes(self.get(addr, 8).try_into().unwrap())
    }

    fn get_u32(&self, addr: u32) -> u32 {
        u32::from_le_bytes(self.get(addr, 4).try_into().unwrap())
    }

    fn st0(&self) -> f64 {
        self.cpu.fpu.st(0).to_f64(0).0
    }
}

/// `[disp32]` ModRM byte for a /`reg` memory operand.
fn m(reg: u8) -> u8 {
    reg << 3 | 5
}

fn addr(a: u32) -> [u8; 4] {
    a.to_le_bytes()
}

fn code(parts: &[&[u8]]) -> Vec<u8> {
    parts.concat()
}

#[test]
fn x87_loads_adds_and_stores_doubles() {
    let mut mc = Machine::new();
    mc.put_f64(DATA, 1.5);
    mc.put_f64(DATA + 8, 2.25);
    let c = code(&[&[0xdd, m(0)], &addr(DATA), &[0xdc, m(0)], &addr(DATA + 8), &[0xdd, m(3)], &addr(DATA + 16)]);
    mc.run(&c).unwrap();
    assert_eq!(mc.get_f64(DATA + 16), 3.75);
    assert_eq!(mc.cpu.fpu.tags, 0);
}

#[test]
fn x87_reversed_subtract_and_divide_pop_forms() {
    let mut mc = Machine::new();
    mc.put_f64(DATA, 10.0);
    mc.put_f64(DATA + 8, 4.0);
    // fld [a]; fld [b]; fsubp st(1), st0 (DE E9): st1 = st1 - st0 = 6
    let c = code(&[&[0xdd, m(0)], &addr(DATA), &[0xdd, m(0)], &addr(DATA + 8), &[0xde, 0xe9]]);
    mc.run(&c).unwrap();
    assert_eq!(mc.st0(), 6.0);
    // fld [b]; fdivrp st(1), st0 (DE F1): st1 = st0 / st1 = 4 / 6
    let c = code(&[&[0xdd, m(0)], &addr(DATA + 8), &[0xde, 0xf1]]);
    mc.run(&c).unwrap();
    assert_eq!(mc.st0(), 4.0 / 6.0);
}

#[test]
fn fistp_honours_rounding_control() {
    let mut mc = Machine::new();
    mc.put_f64(DATA, -2.5);
    let mut results = vec![];
    for rc in 0..4u16 {
        mc.put(DATA + 8, &(0x037f | rc << 10).to_le_bytes());
        let c = code(&[&[0xd9, m(5)], &addr(DATA + 8), &[0xdd, m(0)], &addr(DATA), &[0xdb, m(3)], &addr(DATA + 16)]);
        mc.run(&c).unwrap();
        results.push(mc.get_u32(DATA + 16) as i32);
    }
    assert_eq!(results, [-2, -3, -2, -2]);
    assert!(mc.cpu.fpu.sw & exc::PE != 0);
}

#[test]
fn fist_out_of_range_stores_integer_indefinite() {
    let mut mc = Machine::new();
    mc.put_f64(DATA, 40000.0);
    let c = code(&[&[0xdd, m(0)], &addr(DATA), &[0xdf, m(3)], &addr(DATA + 8)]);
    mc.run(&c).unwrap();
    assert_eq!(mc.get(DATA + 8, 2), [0x00, 0x80]);
    assert!(mc.cpu.fpu.sw & exc::IE != 0);
}

#[test]
fn fprem_reports_quotient_bits() {
    let mut mc = Machine::new();
    mc.put_f64(DATA, 3.0);
    mc.put_f64(DATA + 8, 10.5);
    let c = code(&[&[0xdd, m(0)], &addr(DATA), &[0xdd, m(0)], &addr(DATA + 8), &[0xd9, 0xf8]]);
    mc.run(&c).unwrap();
    assert_eq!(mc.st0(), 1.5);
    let s = mc.cpu.fpu.sw;
    assert_eq!((s & sw::C2, s & sw::C0 != 0, s & sw::C3 != 0, s & sw::C1 != 0), (0, false, true, true));
}

#[test]
fn fprem1_rounds_quotient_to_nearest() {
    let mut mc = Machine::new();
    mc.put_f64(DATA, 3.0);
    mc.put_f64(DATA + 8, 11.0);
    let c = code(&[&[0xdd, m(0)], &addr(DATA), &[0xdd, m(0)], &addr(DATA + 8), &[0xd9, 0xf5]]);
    mc.run(&c).unwrap();
    assert_eq!(mc.st0(), -1.0);
}

#[test]
fn fprem_on_huge_exponent_gap_is_partial() {
    let mut mc = Machine::new();
    mc.put_f64(DATA, 3.0);
    mc.put_f64(DATA + 8, 1e300);
    let c = code(&[&[0xdd, m(0)], &addr(DATA), &[0xdd, m(0)], &addr(DATA + 8), &[0xd9, 0xf8]]);
    mc.run(&c).unwrap();
    assert!(mc.cpu.fpu.sw & sw::C2 != 0);
    for _ in 0..40 {
        if mc.cpu.fpu.sw & sw::C2 == 0 {
            break;
        }
        mc.run(&[0xd9, 0xf8]).unwrap();
    }
    assert_eq!(mc.cpu.fpu.sw & sw::C2, 0);
    let expect = 1e300f64 % 3.0;
    assert_eq!(mc.st0(), expect);
}

#[test]
fn stack_overflow_sets_invalid_and_c1() {
    let mut mc = Machine::new();
    let c = [0xd9, 0xe8].repeat(9);
    mc.run(&c).unwrap();
    let s = mc.cpu.fpu.sw;
    assert_eq!(s & (exc::IE | sw::SF | sw::C1), exc::IE | sw::SF | sw::C1);
    assert_eq!(mc.cpu.fpu.st(0), F80::INDEFINITE);
}

#[test]
fn unmasked_exception_raises_mf_on_next_fp_instruction() {
    let mut mc = Machine::new();
    mc.put(DATA, &(0x037fu16 & !(exc::ZE)).to_le_bytes());
    mc.put_f64(DATA + 8, 0.0);
    // fldcw; fld1; fdiv qword [zero]
    let c = code(&[&[0xd9, m(5)], &addr(DATA), &[0xd9, 0xe8, 0xdc, m(6)], &addr(DATA + 8)]);
    mc.run(&c).unwrap();
    assert_eq!(mc.st0(), 1.0);
    assert!(mc.cpu.fpu.sw & (sw::ES | exc::ZE) == sw::ES | exc::ZE);
    assert_eq!(mc.run(&[0xd9, 0xe8]), Err(Exception::new(vector::MF)));
    assert_eq!(mc.run(&[0x9b]), Err(Exception::new(vector::MF)));
    mc.run(&[0xdb, 0xe2, 0x9b]).unwrap();
}

#[test]
fn pending_exception_without_ne_asserts_ferr() {
    let mut mc = Machine::new();
    mc.cpu.cr0 &= !cr0::NE;
    mc.put(DATA, &(0x037fu16 & !(exc::IE)).to_le_bytes());
    let c = code(&[&[0xd9, m(5)], &addr(DATA), &[0xd9, 0xe8, 0xd9, 0xfa, 0xd9, 0xe0, 0xd9, 0xfa, 0x9b]]);
    mc.run(&c).unwrap();
    assert!(mc.cpu.ferr_pending);
    mc.run(&[0xdb, 0xe2]).unwrap();
    assert!(!mc.cpu.ferr_pending);
}

#[test]
fn em_and_ts_raise_nm() {
    let mut mc = Machine::new();
    mc.cpu.cr0 |= cr0::TS;
    assert_eq!(mc.run(&[0xd9, 0xe8]), Err(Exception::new(vector::NM)));
    assert_eq!(mc.run(&[0x9b]), Ok(()));
    mc.cpu.cr0 |= cr0::MP;
    assert_eq!(mc.run(&[0x9b]), Err(Exception::new(vector::NM)));
    mc.cpu.cr0 = (mc.cpu.cr0 & !cr0::TS) | cr0::EM;
    assert_eq!(mc.run(&[0x0f, 0xfc, 0xc1]), Err(Exception::new(vector::UD)));
    assert_eq!(mc.run(&[0x0f, 0x58, 0xc1]), Err(Exception::new(vector::UD)));
}

#[test]
fn fcomi_sets_eflags() {
    let mut mc = Machine::new();
    mc.put_f64(DATA, 1.0);
    mc.put_f64(DATA + 8, 2.0);
    // fld [2.0]; fld [1.0]; fcomi st, st(1): 1 < 2 -> CF
    let c = code(&[&[0xdd, m(0)], &addr(DATA + 8), &[0xdd, m(0)], &addr(DATA), &[0xdb, 0xf1]]);
    mc.run(&c).unwrap();
    assert_eq!(mc.cpu.eflags & (flags::ZF | flags::PF | flags::CF), flags::CF);
    // fucomip with a QNaN in st0 -> unordered, no IE
    mc.put_f64(DATA + 16, f64::NAN);
    mc.cpu.fpu.sw &= !exc::IE;
    let c = code(&[&[0xdd, m(0)], &addr(DATA + 16), &[0xdf, 0xe9]]);
    mc.run(&c).unwrap();
    assert_eq!(mc.cpu.eflags & (flags::ZF | flags::PF | flags::CF), flags::ZF | flags::PF | flags::CF);
    assert_eq!(mc.cpu.fpu.sw & exc::IE, 0);
}

#[test]
fn fnstsw_ax_reports_condition_codes() {
    let mut mc = Machine::new();
    // fldz; ftst; fnstsw ax -> C3 set
    mc.run(&[0xd9, 0xee, 0xd9, 0xe4, 0xdf, 0xe0]).unwrap();
    assert_eq!(mc.cpu.regs[0] as u16 & (sw::C3 | sw::C2 | sw::C0), sw::C3);
    assert_eq!((mc.cpu.regs[0] as u16 & sw::TOP) >> 11, 7);
}

#[test]
fn fbstp_and_fbld_round_trip() {
    let mut mc = Machine::new();
    mc.put_f64(DATA, -1234567.0);
    let c = code(&[&[0xdd, m(0)], &addr(DATA), &[0xdf, m(6)], &addr(DATA + 16), &[0xdf, m(4)], &addr(DATA + 16)]);
    mc.run(&c).unwrap();
    assert_eq!(mc.get(DATA + 16, 10), [0x67, 0x45, 0x23, 0x01, 0, 0, 0, 0, 0, 0x80]);
    assert_eq!(mc.st0(), -1234567.0);
}

#[test]
fn fsave_frstor_round_trip_and_reinitialise() {
    let mut mc = Machine::new();
    // fld1; fldpi; fldz; fnsave [DATA]
    let c = code(&[&[0xd9, 0xe8, 0xd9, 0xeb, 0xd9, 0xee, 0xdd, m(6)], &addr(DATA)]);
    mc.run(&c).unwrap();
    assert_eq!(mc.cpu.fpu.tags, 0);
    assert_eq!(mc.cpu.fpu.cw, 0x037f);
    let tw = u16::from_le_bytes(mc.get(DATA + 8, 2).try_into().unwrap());
    assert_eq!(tw, 0x03ff | 1 << 10);
    assert_eq!(mc.get(DATA + 28, 10), &F80::ZERO.to_bytes());
    let c = code(&[&[0xdd, m(4)], &addr(DATA)]);
    mc.run(&c).unwrap();
    assert_eq!(mc.cpu.fpu.top(), 5);
    assert_eq!(mc.st0(), 0.0);
    assert_eq!(mc.cpu.fpu.st(2), F80::ONE);
}

#[test]
fn fstenv_16bit_real_mode_stores_linear_ip() {
    let mut mc = Machine::new();
    mc.cpu.cr0 = cr0::ET | cr0::NE;
    for s in mc.cpu.segs.iter_mut() {
        *s = Segment::real(0x100);
    }
    mc.cpu.segs[crate::cpu::CS].attr |= attr::CODE;
    // In real mode the code lives at 0x1000 + 0x1000 = linear 0x2000.
    let fld1 = [0xd9u8, 0xe8];
    let fnstenv = [0xd9u8, 0x36, 0x00, 0x30];
    mc.put(0x2000, &fld1);
    mc.put(0x2002, &fnstenv);
    mc.cpu.eip = 0x1000;
    for _ in 0..2 {
        let start = mc.cpu.eip;
        let mut ctx = Ctx { cpu: &mut mc.cpu, bus: &mut mc.ram, insn: Insn::default(), start_eip: start, port_access: 0, leave: None };
        ctx.exec().unwrap();
    }
    let env = mc.get(0x4000, 14).to_vec();
    let w = |i: usize| u16::from_le_bytes([env[2 * i], env[2 * i + 1]]);
    assert_eq!(w(0), 0x037f);
    assert_eq!(w(3), 0x2000);
    assert_eq!(w(4), 0x01e8);
    assert_eq!(mc.cpu.fpu.cw & 0x3f, 0x3f);
}

#[test]
fn transcendentals_and_constants() {
    let mut mc = Machine::new();
    // fldpi; fsin -> ~0
    mc.run(&[0xd9, 0xeb, 0xd9, 0xfe]).unwrap();
    assert!(mc.st0().abs() < 1e-15);
    // fld1; fld1; fpatan -> pi/4
    mc.run(&[0xd9, 0xe8, 0xd9, 0xe8, 0xd9, 0xf3]).unwrap();
    assert!((mc.st0() - std::f64::consts::FRAC_PI_4).abs() < 1e-15);
    // fld1; f2xm1 -> 1
    mc.run(&[0xd9, 0xe8, 0xd9, 0xf0]).unwrap();
    assert!((mc.st0() - 1.0).abs() < 1e-15);
    // fld1; fld1; fadd st0; fscale (st0 = 2 * 2^1)
    mc.run(&[0xd9, 0xe8, 0xd9, 0xe8, 0xd8, 0xc0, 0xd9, 0xfd]).unwrap();
    assert_eq!(mc.st0(), 4.0);
}

#[test]
fn fxtract_splits_exponent_and_significand() {
    let mut mc = Machine::new();
    mc.put_f64(DATA, -24.0);
    let c = code(&[&[0xdd, m(0)], &addr(DATA), &[0xd9, 0xf4]]);
    mc.run(&c).unwrap();
    assert_eq!(mc.st0(), -1.5);
    assert_eq!(mc.cpu.fpu.st(1).to_f64(0).0, 4.0);
}

#[test]
fn frndint_uses_rounding_control() {
    let mut mc = Machine::new();
    mc.put_f64(DATA, 2.5);
    mc.put(DATA + 8, &0x0b7fu16.to_le_bytes());
    let c = code(&[&[0xdd, m(0)], &addr(DATA), &[0xd9, 0xfc]]);
    mc.run(&c).unwrap();
    assert_eq!(mc.st0(), 2.0);
    let c = code(&[&[0xd9, m(5)], &addr(DATA + 8), &[0xdd, m(0)], &addr(DATA), &[0xd9, 0xfc]]);
    mc.run(&c).unwrap();
    assert_eq!(mc.st0(), 3.0);
}

#[test]
fn single_precision_control_rounds_results() {
    let mut mc = Machine::new();
    mc.put(DATA, &0x007fu16.to_le_bytes());
    mc.put_f64(DATA + 8, 3.0);
    // fldcw (PC = single); fld1; fdiv qword [3.0]
    let c = code(&[&[0xd9, m(5)], &addr(DATA), &[0xd9, 0xe8, 0xdc, m(6)], &addr(DATA + 8)]);
    mc.run(&c).unwrap();
    assert_eq!(mc.st0(), (1.0f32 / 3.0) as f64);
}

#[test]
fn mmx_instruction_sets_top_zero_and_tags_valid() {
    let mut mc = Machine::new();
    // fld1 (TOP=7); movd mm0, eax; emms
    mc.cpu.regs[0] = 0x1234_5678;
    mc.run(&[0xd9, 0xe8, 0x0f, 0x6e, 0xc0]).unwrap();
    assert_eq!(mc.cpu.fpu.top(), 0);
    assert_eq!(mc.cpu.fpu.tags, 0xff);
    assert_eq!(mc.cpu.fpu.regs[0], F80::new(0xffff, 0x1234_5678));
    mc.run(&[0x0f, 0x77]).unwrap();
    assert_eq!(mc.cpu.fpu.tags, 0);
}

#[test]
fn mmx_saturating_and_multiply_ops() {
    let mut mc = Machine::new();
    mc.cpu.fpu.set_mm(0, 0x7ff0_8000_0001_fffe);
    mc.cpu.fpu.set_mm(1, 0x0020_8000_0002_0003);
    // paddsw mm0, mm1
    mc.run(&[0x0f, 0xed, 0xc1]).unwrap();
    assert_eq!(mc.cpu.fpu.mm(0), 0x7fff_8000_0003_0001);
    mc.cpu.fpu.set_mm(2, 0x0001_0002_0003_0004);
    mc.cpu.fpu.set_mm(3, 0x0005_0006_0007_0008);
    // pmaddwd mm2, mm3
    mc.run(&[0x0f, 0xf5, 0xd3]).unwrap();
    assert_eq!(mc.cpu.fpu.mm(2), (5 + 12u64) << 32 | (21 + 32));
    // psadbw mm4, mm5
    mc.cpu.fpu.set_mm(4, 0x0102_0304_0506_0708);
    mc.cpu.fpu.set_mm(5, 0x0807_0605_0403_0201);
    mc.run(&[0x0f, 0xf6, 0xe5]).unwrap();
    assert_eq!(mc.cpu.fpu.mm(4), 32);
}

#[test]
fn pshufw_and_pextrw() {
    let mut mc = Machine::new();
    mc.cpu.fpu.set_mm(1, 0x4444_3333_2222_1111);
    mc.run(&[0x0f, 0x70, 0xc1, 0x1b, 0x0f, 0xc5, 0xd8, 0x01]).unwrap();
    assert_eq!(mc.cpu.fpu.mm(0), 0x1111_2222_3333_4444);
    assert_eq!(mc.cpu.regs[3], 0x3333);
}

#[test]
fn cvttsd2si_out_of_range_gives_integer_indefinite() {
    let mut mc = Machine::new();
    mc.cpu.xmm[1] = 3e10f64.to_bits() as u128;
    mc.run(&[0xf2, 0x0f, 0x2c, 0xc1]).unwrap();
    assert_eq!(mc.cpu.regs[0], 0x8000_0000);
    assert!(mc.cpu.mxcsr & 1 != 0);
    mc.cpu.xmm[1] = (-2.7f64).to_bits() as u128;
    mc.run(&[0xf2, 0x0f, 0x2c, 0xc1]).unwrap();
    assert_eq!(mc.cpu.regs[0] as i32, -2);
    mc.run(&[0xf2, 0x0f, 0x2d, 0xc1]).unwrap();
    assert_eq!(mc.cpu.regs[0] as i32, -3);
}

#[test]
fn cvtss2si_follows_mxcsr_rounding() {
    let mut mc = Machine::new();
    mc.cpu.xmm[1] = 2.5f32.to_bits() as u128;
    mc.cpu.mxcsr = 0x1f80 | 2 << 13;
    mc.run(&[0xf3, 0x0f, 0x2d, 0xc1]).unwrap();
    assert_eq!(mc.cpu.regs[0], 3);
}

#[test]
fn minps_returns_second_operand_on_nan_and_zeros() {
    let mut mc = Machine::new();
    let lanes = |v: [f32; 4]| v.iter().enumerate().fold(0u128, |a, (i, x)| a | (x.to_bits() as u128) << (32 * i));
    mc.cpu.xmm[0] = lanes([f32::NAN, 1.0, 0.0, -0.0]);
    mc.cpu.xmm[1] = lanes([5.0, f32::NAN, -0.0, 0.0]);
    mc.run(&[0x0f, 0x5d, 0xc1]).unwrap();
    assert_eq!(mc.cpu.xmm[0], lanes([5.0, f32::NAN, -0.0, 0.0]));
    assert!(mc.cpu.mxcsr & 1 != 0);
}

#[test]
fn maxsd_keeps_upper_lane_of_destination() {
    let mut mc = Machine::new();
    mc.cpu.xmm[0] = (7.0f64.to_bits() as u128) << 64 | 1.0f64.to_bits() as u128;
    mc.cpu.xmm[1] = (9.0f64.to_bits() as u128) << 64 | 2.0f64.to_bits() as u128;
    mc.run(&[0xf2, 0x0f, 0x5f, 0xc1]).unwrap();
    assert_eq!(mc.cpu.xmm[0], (7.0f64.to_bits() as u128) << 64 | 2.0f64.to_bits() as u128);
}

#[test]
fn cmpps_predicates() {
    let mut mc = Machine::new();
    let lanes = |v: [f32; 4]| v.iter().enumerate().fold(0u128, |a, (i, x)| a | (x.to_bits() as u128) << (32 * i));
    let a = lanes([1.0, 2.0, f32::NAN, 4.0]);
    let b = lanes([1.0, 1.0, 1.0, 5.0]);
    let mut got = vec![];
    for pred in 0..8u8 {
        mc.cpu.xmm[0] = a;
        mc.cpu.xmm[1] = b;
        mc.run(&[0x0f, 0xc2, 0xc1, pred]).unwrap();
        got.push((0..4).map(|i| (mc.cpu.xmm[0] >> (32 * i)) as u32 != 0).collect::<Vec<_>>());
    }
    let t = true;
    let f = false;
    assert_eq!(got, [[t, f, f, f], [f, f, f, t], [t, f, f, t], [f, f, t, f], [f, t, t, t], [t, t, t, f], [f, t, t, f], [t, t, f, t]]);
}

#[test]
fn comisd_sets_flags_and_signals_on_qnan() {
    let mut mc = Machine::new();
    mc.cpu.xmm[0] = 1.0f64.to_bits() as u128;
    mc.cpu.xmm[1] = 1.0f64.to_bits() as u128;
    mc.run(&[0x66, 0x0f, 0x2f, 0xc1]).unwrap();
    assert_eq!(mc.cpu.eflags & (flags::ZF | flags::PF | flags::CF), flags::ZF);
    mc.cpu.xmm[1] = f64::NAN.to_bits() as u128;
    mc.run(&[0x66, 0x0f, 0x2e, 0xc1]).unwrap();
    assert_eq!(mc.cpu.mxcsr & 1, 0);
    assert_eq!(mc.cpu.eflags & (flags::ZF | flags::PF | flags::CF), flags::ZF | flags::PF | flags::CF);
    mc.run(&[0x66, 0x0f, 0x2f, 0xc1]).unwrap();
    assert_eq!(mc.cpu.mxcsr & 1, 1);
}

#[test]
fn unmasked_simd_exception_raises_xm_or_ud_and_keeps_destination() {
    let mut mc = Machine::new();
    mc.cpu.mxcsr = 0x1f80 & !(1 << 9);
    mc.cpu.xmm[0] = 1.0f32.to_bits() as u128;
    mc.cpu.xmm[1] = 0;
    assert_eq!(mc.run(&[0xf3, 0x0f, 0x5e, 0xc1]), Err(Exception::new(vector::XM)));
    assert_eq!(mc.cpu.xmm[0], 1.0f32.to_bits() as u128);
    mc.cpu.cr4 &= !cr4::OSXMMEXCPT;
    assert_eq!(mc.run(&[0xf3, 0x0f, 0x5e, 0xc1]), Err(Exception::new(vector::UD)));
}

#[test]
fn sse_requires_osfxsr() {
    let mut mc = Machine::new();
    mc.cpu.cr4 = 0;
    assert_eq!(mc.run(&[0x0f, 0x28, 0xc1]), Err(Exception::new(vector::UD)));
    assert_eq!(mc.run(&[0x0f, 0xfc, 0xc1]), Ok(()));
}

#[test]
fn movaps_faults_on_misaligned_memory() {
    let mut mc = Machine::new();
    let c = code(&[&[0x0f, 0x28, m(0)], &addr(DATA + 8)]);
    assert_eq!(mc.run(&c), Err(Exception::with_error(vector::GP, 0)));
    let c = code(&[&[0x0f, 0x10, m(0)], &addr(DATA + 8)]);
    assert_eq!(mc.run(&c), Ok(()));
}

#[test]
fn daz_and_ftz() {
    let mut mc = Machine::new();
    let tiny = f32::from_bits(1);
    mc.cpu.xmm[0] = tiny.to_bits() as u128;
    mc.cpu.xmm[1] = 1.0f32.to_bits() as u128;
    mc.cpu.mxcsr = 0x1f80 | 1 << 6;
    mc.run(&[0xf3, 0x0f, 0x59, 0xc1]).unwrap();
    assert_eq!(mc.cpu.xmm[0] as u32, 0);
    assert_eq!(mc.cpu.mxcsr & exc::DE as u32, 0);
    mc.cpu.xmm[0] = f32::MIN_POSITIVE.to_bits() as u128;
    mc.cpu.xmm[1] = 0.5f32.to_bits() as u128;
    mc.cpu.mxcsr = 0x1f80 | 1 << 15;
    mc.run(&[0xf3, 0x0f, 0x59, 0xc1]).unwrap();
    assert_eq!(mc.cpu.xmm[0] as u32, 0);
    assert_eq!(mc.cpu.mxcsr & 0x30, 0x30);
}

#[test]
fn sse2_integer_shuffles_and_byte_shifts() {
    let mut mc = Machine::new();
    mc.cpu.xmm[1] = 0x0f0e0d0c_0b0a0908_07060504_03020100;
    // pshufd xmm0, xmm1, 0x1b
    mc.run(&[0x66, 0x0f, 0x70, 0xc1, 0x1b]).unwrap();
    assert_eq!(mc.cpu.xmm[0], 0x03020100_07060504_0b0a0908_0f0e0d0c);
    // psrldq xmm1, 3
    mc.run(&[0x66, 0x0f, 0x73, 0xd9, 0x03]).unwrap();
    assert_eq!(mc.cpu.xmm[1], 0x0f0e0d0c_0b0a0908_07060504_03020100 >> 24);
    // pshuflw xmm2, xmm0, 0x00
    mc.run(&[0xf2, 0x0f, 0x70, 0xd0, 0x00]).unwrap();
    assert_eq!(mc.cpu.xmm[2] as u64, 0x0d0c_0d0c_0d0c_0d0c);
    assert_eq!((mc.cpu.xmm[2] >> 64) as u64, (mc.cpu.xmm[0] >> 64) as u64);
}

#[test]
fn pmuludq_and_paddq() {
    let mut mc = Machine::new();
    mc.cpu.xmm[0] = (0xffff_ffffu128 << 64) | 3;
    mc.cpu.xmm[1] = (0xffff_ffffu128 << 64) | 0x1_0000_0005;
    mc.run(&[0x66, 0x0f, 0xf4, 0xc1]).unwrap();
    assert_eq!(mc.cpu.xmm[0], (0xffff_fffe_0000_0001u128 << 64) | 15);
    mc.cpu.fpu.set_mm(0, u64::MAX);
    mc.cpu.fpu.set_mm(1, 2);
    mc.run(&[0x0f, 0xd4, 0xc1]).unwrap();
    assert_eq!(mc.cpu.fpu.mm(0), 1);
}

#[test]
fn mandatory_66_prefix_does_not_change_operand_size() {
    let mut mc = Machine::new();
    mc.cpu.regs[0] = 0xdead_beef;
    mc.cpu.xmm[1] = 0x1122_3344_5566_7788;
    // movd xmm1, eax then movd [DATA], xmm1
    let c = code(&[&[0x66, 0x0f, 0x6e, 0xc8, 0x66, 0x0f, 0x7e, m(1)], &addr(DATA)]);
    mc.run(&c).unwrap();
    assert_eq!(mc.cpu.xmm[1], 0xdead_beef);
    assert_eq!(mc.get_u32(DATA), 0xdead_beef);
}

#[test]
fn conversions_between_widths() {
    let mut mc = Machine::new();
    mc.cpu.xmm[1] = (2.5f64.to_bits() as u128) << 64 | (1e40f64).to_bits() as u128;
    // cvtpd2ps xmm0, xmm1
    mc.run(&[0x66, 0x0f, 0x5a, 0xc1]).unwrap();
    assert_eq!(mc.cpu.xmm[0], (2.5f32.to_bits() as u128) << 32 | f32::INFINITY.to_bits() as u128);
    assert!(mc.cpu.mxcsr & exc::OE as u32 != 0);
    mc.cpu.xmm[1] = (-7i32 as u32 as u128) << 32 | 16_777_217;
    // cvtdq2pd xmm0, xmm1
    mc.run(&[0xf3, 0x0f, 0xe6, 0xc1]).unwrap();
    assert_eq!(mc.cpu.xmm[0], ((-7.0f64).to_bits() as u128) << 64 | 16_777_217.0f64.to_bits() as u128);
}

#[test]
fn fxsave_layout_and_restore() {
    let mut mc = Machine::new();
    mc.cpu.xmm[3] = 0x0123_4567_89ab_cdef_0011_2233_4455_6677;
    mc.cpu.mxcsr = 0x1f80 | 3 << 13;
    // fld1; fldz; fxsave [DATA]
    let c = code(&[&[0xd9, 0xe8, 0xd9, 0xee, 0x0f, 0xae, m(0)], &addr(DATA)]);
    mc.run(&c).unwrap();
    let img = mc.get(DATA, 512).to_vec();
    assert_eq!(&img[0..2], &[0x7f, 0x03]);
    assert_eq!(u16::from_le_bytes([img[2], img[3]]) >> 11 & 7, 6);
    assert_eq!(img[4], 0b1100_0000);
    assert_eq!(u32::from_le_bytes(img[24..28].try_into().unwrap()), 0x7f80);
    assert_eq!(u32::from_le_bytes(img[28..32].try_into().unwrap()), 0xffff);
    assert_eq!(&img[32..42], &F80::ZERO.to_bytes());
    assert_eq!(&img[48..58], &F80::ONE.to_bytes());
    assert_eq!(&img[160 + 48..160 + 64], &mc.cpu.xmm[3].to_le_bytes());
    let saved = mc.cpu.clone();
    mc.run(&[0xdb, 0xe3, 0x0f, 0x57, 0xdb]).unwrap();
    let c = code(&[&[0x0f, 0xae, m(1)], &addr(DATA)]);
    mc.run(&c).unwrap();
    assert_eq!(mc.cpu.fpu, saved.fpu);
    assert_eq!(mc.cpu.xmm, saved.xmm);
    assert_eq!(mc.cpu.mxcsr, saved.mxcsr);
}

#[test]
fn fxsave_skips_xmm_without_osfxsr_and_checks_alignment() {
    let mut mc = Machine::new();
    mc.cpu.cr4 = 0;
    mc.cpu.xmm[0] = u128::MAX;
    let c = code(&[&[0x0f, 0xae, m(0)], &addr(DATA)]);
    mc.run(&c).unwrap();
    assert_eq!(mc.get(DATA + 160, 16), [0; 16]);
    let c = code(&[&[0x0f, 0xae, m(0)], &addr(DATA + 4)]);
    assert_eq!(mc.run(&c), Err(Exception::with_error(vector::GP, 0)));
}

#[test]
fn ldmxcsr_rejects_reserved_bits() {
    let mut mc = Machine::new();
    mc.put(DATA, &0x1_0000u32.to_le_bytes());
    let c = code(&[&[0x0f, 0xae, m(2)], &addr(DATA)]);
    assert_eq!(mc.run(&c), Err(Exception::with_error(vector::GP, 0)));
}

#[test]
fn maskmovq_writes_selected_bytes() {
    let mut mc = Machine::new();
    mc.cpu.regs[crate::cpu::EDI] = DATA as u64;
    mc.put(DATA, &[0xaa; 8]);
    mc.cpu.fpu.set_mm(0, 0x1122_3344_5566_7788);
    mc.cpu.fpu.set_mm(1, 0x8000_0000_0000_0080);
    mc.run(&[0x0f, 0xf7, 0xc1]).unwrap();
    assert_eq!(mc.get(DATA, 8), [0x88, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0x11]);
}

#[test]
fn rdmsr_reports_the_northwood_bus_and_core_ratio() {
    use crate::cpu::{EAX, ECX, EDX};
    let mut mc = Machine::new();
    mc.cpu.regs[ECX] = 0x2c;
    mc.run(&[0x0f, 0x32]).unwrap();
    assert_eq!((mc.cpu.regs[EAX] >> 24, mc.cpu.regs[EAX] >> 16 & 7, mc.cpu.regs[EDX]), (21, 1, 0), "133 MHz x 21 is the 2.8 GHz TSC");
}

#[test]
fn debugctl_keeps_its_bits_and_the_branch_records_read_empty() {
    use crate::cpu::{EAX, ECX, EDX};
    let mut mc = Machine::new();
    mc.cpu.regs[ECX] = 0x1d9;
    mc.cpu.regs[EAX] = 0xffff_ff43;
    mc.cpu.regs[EDX] = 0;
    mc.run(&[0x0f, 0x30]).unwrap();
    mc.cpu.regs[EAX] = 0;
    mc.run(&[0x0f, 0x32]).unwrap();
    assert_eq!(mc.cpu.regs[EAX], 0x43);
    for msr in [0x1d7, 0x1d8, 0x1da, 0x1db, 0x1de] {
        mc.cpu.regs[ECX] = msr;
        mc.cpu.regs[EAX] = 1;
        mc.run(&[0x0f, 0x32]).unwrap();
        assert_eq!((mc.cpu.regs[EAX], mc.cpu.regs[EDX]), (0, 0), "MSR {msr:#x}");
    }
}

#[test]
fn misc_enable_reads_fast_strings_and_ignores_writes() {
    use crate::cpu::{EAX, ECX, EDX};
    let mut mc = Machine::new();
    mc.cpu.regs[ECX] = 0x1a0;
    mc.cpu.regs[EAX] = 0;
    mc.cpu.regs[EDX] = 0;
    mc.run(&[0x0f, 0x30]).unwrap();
    mc.run(&[0x0f, 0x32]).unwrap();
    assert_eq!((mc.cpu.regs[EAX], mc.cpu.regs[EDX]), (0x1801, 0));
}

#[test]
fn back_to_back_rdtsc_reads_always_advance() {
    use crate::cpu::{EAX, EDX};
    let mut mc = Machine::new();
    mc.cpu.start_host_tsc();
    let mut last = None;
    for _ in 0..1000 {
        mc.run(&[0x0f, 0x31]).unwrap();
        let t = mc.cpu.regs[EDX] << 32 | mc.cpu.regs[EAX];
        assert!(last.is_none_or(|l| t > l), "Windows 7 divides by the TSC delta of two reads a few instructions apart: {last:?} then {t}");
        last = Some(t);
    }
}

#[test]
fn machine_check_msrs_report_no_banks_and_no_error() {
    use crate::cpu::{EAX, ECX, EDX};
    let mut mc = Machine::new();
    for msr in [0x179, 0x17a] {
        mc.cpu.regs[ECX] = msr;
        mc.cpu.regs[EAX] = 1;
        mc.cpu.regs[EDX] = 1;
        mc.run(&[0x0f, 0x32]).unwrap();
        assert_eq!((mc.cpu.regs[EAX], mc.cpu.regs[EDX]), (0, 0), "Windows 7's HAL reads MSR {msr:#x} without checking CPUID");
    }
}

#[test]
fn cpuid_reports_pat() {
    assert_ne!(
        crate::cpuid::cpuid(crate::cpuid::Model::Pentium4, 1, 0)[3] & crate::cpuid::edx::PAT,
        0,
        "Vista maps RAM write-combined only through PAT"
    );
}

#[test]
fn core2_reports_sse3_ssse3_pae_and_one_core_without_long_mode() {
    use crate::cpuid::{Model, cpuid, ecx, edx};
    let [sig, ebx, c, d] = cpuid(Model::CoreDuo, 1, 0);
    assert_eq!((sig, ebx, c, d), (0x6e8, 2 << 16 | 8 << 8, 0xc189, 0xbfe9_f9ff), "APIC, VMX and XD aside, a T2600's");
    let [sig, ebx, c, d] = cpuid(Model::Core2, 1, 0);
    assert_eq!(sig, 0x6f6);
    assert_eq!((ebx >> 16) & 0xff, 1, "one logical processor");
    assert_eq!(c & (ecx::SSE3 | ecx::SSSE3), ecx::SSE3 | ecx::SSSE3);
    assert_eq!(d & (edx::MCE | edx::PAE), edx::MCE | edx::PAE);
    assert_eq!(cpuid(Model::Core2, 4, 0)[0] >> 26, 0, "one core per package");
    assert_eq!(cpuid(Model::Core2, 0x8000_0001, 0), [0; 4], "no long mode, XD or SYSCALL");
}

#[test]
fn brand_strings_name_real_parts() {
    use crate::cpuid::{Model, cpuid};
    let brand = |m| {
        let words: Vec<u32> = (0x8000_0002..=0x8000_0004).flat_map(|l| cpuid(m, l, 0)).collect();
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        String::from_utf8(bytes).unwrap().trim_end_matches('\0').trim_start().to_string()
    };
    assert_eq!(brand(Model::Pentium4), "Intel(R) Pentium(R) 4 CPU 2.80GHz");
    assert_eq!(brand(Model::Core2), "Intel(R) Core(TM)2 CPU          6700  @ 2.66GHz");
}

#[test]
fn cr4_mce_is_accepted_only_by_a_model_that_has_it() {
    use crate::cpu::EAX;
    for (model, ok) in [(crate::cpuid::Model::Pentium4, false), (crate::cpuid::Model::Core2, true)] {
        let mut mc = Machine::new();
        mc.cpu.model = model;
        mc.cpu.regs[EAX] = crate::cpu::cr4::MCE as u64;
        assert_eq!(mc.run(&[0x0f, 0x22, 0xe0]).is_ok(), ok, "{model:?}");
    }
}

#[test]
fn core2_bus_msrs_agree_with_its_clock() {
    use crate::cpu::{EAX, ECX, EDX};
    let mut mc = Machine::new();
    mc.cpu.model = crate::cpuid::Model::Core2;
    mc.cpu.regs[ECX] = 0x198;
    mc.run(&[0x0f, 0x32]).unwrap();
    assert_eq!((mc.cpu.regs[EDX] >> 8) & 0x1f, 10, "maximum bus ratio");
    assert_eq!((mc.cpu.regs[EAX] >> 8) & 0xff, 10, "current bus ratio");
    mc.cpu.regs[ECX] = 0xcd;
    mc.run(&[0x0f, 0x32]).unwrap();
    assert_eq!(mc.cpu.regs[EAX] & 7, 0, "266 MHz bus");
    assert_eq!(crate::cpuid::Model::Core2.tsc_hz().round(), 2_666_666_670.0);
}

#[test]
fn pentium4_rejects_core2_msrs() {
    use crate::cpu::ECX;
    let mut mc = Machine::new();
    mc.cpu.regs[ECX] = 0x198;
    assert!(mc.run(&[0x0f, 0x32]).is_err());
}

#[test]
fn ia32_pat_starts_at_its_power_on_value_and_keeps_writes() {
    use crate::cpu::{EAX, ECX, EDX};
    let mut mc = Machine::new();
    mc.cpu.regs[ECX] = 0x277;
    mc.run(&[0x0f, 0x32]).unwrap();
    assert_eq!((mc.cpu.regs[EAX], mc.cpu.regs[EDX]), (0x0007_0406, 0x0007_0406));
    mc.cpu.regs[EAX] = 0x0007_0106;
    mc.cpu.regs[EDX] = 0x0007_0406;
    mc.run(&[0x0f, 0x30]).unwrap();
    mc.cpu.regs[EAX] = 0;
    mc.run(&[0x0f, 0x32]).unwrap();
    assert_eq!(mc.cpu.regs[EAX], 0x0007_0106);
}

#[test]
fn ia32_pat_rejects_reserved_memory_types() {
    use crate::cpu::{EAX, ECX, EDX};
    let mut mc = Machine::new();
    mc.cpu.regs[ECX] = 0x277;
    mc.cpu.regs[EAX] = 0x0007_0402;
    mc.cpu.regs[EDX] = 0;
    assert_eq!(mc.run(&[0x0f, 0x30]), Err(Exception::with_error(vector::GP, 0)));
    mc.cpu.regs[EAX] = 0x0807_0406;
    assert_eq!(mc.run(&[0x0f, 0x30]), Err(Exception::with_error(vector::GP, 0)));
}

#[test]
fn rdmsr_of_an_unknown_msr_raises_gp() {
    let mut mc = Machine::new();
    mc.cpu.regs[crate::cpu::ECX] = 0x9999;
    assert_eq!(mc.run(&[0x0f, 0x32]), Err(Exception::with_error(vector::GP, 0)));
}

#[test]
fn undefined_opcodes_raise_ud() {
    let mut mc = Machine::new();
    assert_eq!(mc.run(&[0x0f, 0x3f]), Err(Exception::new(vector::UD)), "CPU-Z probes VIA's ALTINST jump");
}

fn descriptor(base: u32, limit: u32, access: u8, flags: u8) -> [u8; 8] {
    let lo = (limit & 0xffff) | (base & 0xffff) << 16;
    let hi = (base >> 16 & 0xff) | (access as u32) << 8 | (limit & 0xf_0000) | ((flags as u32) << 20) | (base & 0xff00_0000);
    let mut d = [0; 8];
    d[..4].copy_from_slice(&lo.to_le_bytes());
    d[4..].copy_from_slice(&hi.to_le_bytes());
    d
}

#[test]
fn double_fault_through_a_task_gate_switches_tasks_and_iret_returns() {
    use crate::cpu::{ESP, Segment};
    const GDT: u32 = 0x3000;
    const IDT: u32 = 0x3800;
    const TSS_A: u32 = 0x4000;
    const TSS_B: u32 = 0x4100;
    const HANDLER: u32 = 0x5000;
    let mut mc = Machine::new();
    mc.put(GDT + 0x08, &descriptor(0, 0xfffff, 0x9b, 0xc));
    mc.put(GDT + 0x10, &descriptor(0, 0xfffff, 0x93, 0xc));
    mc.put(GDT + 0x18, &descriptor(TSS_A, 0x67, 0x8b, 0));
    mc.put(GDT + 0x20, &descriptor(TSS_B, 0x67, 0x89, 0));
    mc.put(IDT + 8 * 8, &[0, 0, 0x20, 0, 0, 0x85, 0, 0]);
    let fields: [(u32, u32); 6] = [(0x20, HANDLER), (0x24, 0x2), (0x38, 0x9000), (0x4c, 0x08), (0x50, 0x10), (0x54, 0x10)];
    for (off, v) in fields {
        mc.put(TSS_B + off, &v.to_le_bytes());
    }
    mc.put(TSS_B + 0x48, &0x10u32.to_le_bytes());
    mc.cpu.gdtr = crate::cpu::DescriptorTable { base: GDT as u64, limit: 0x27 };
    mc.cpu.idtr = crate::cpu::DescriptorTable { base: IDT as u64, limit: 0x7ff };
    mc.cpu.tr = Segment { selector: 0x18, attr: 0x8b, base: TSS_A as u64, limit: 0x67 };
    mc.cpu.regs[ESP] = 0x8000;
    mc.cpu.eip = 0x1234;

    super::deliver_fault(&mut mc.cpu, &mut mc.ram, Exception::with_error(vector::DF, 0));
    assert_eq!((mc.cpu.tr.selector, mc.cpu.eip, mc.cpu.regs[ESP]), (0x20, HANDLER as u64, 0x8ffc));
    assert!(mc.cpu.flag(flags::NT) && mc.cpu.cr0 & cr0::TS != 0);
    assert_eq!(mc.get(TSS_B, 2), [0x18, 0], "back link");
    assert_eq!(mc.get(TSS_A + 0x20, 4), 0x1234u32.to_le_bytes(), "saved EIP");
    assert_eq!(mc.get(TSS_A + 0x38, 4), 0x8000u32.to_le_bytes(), "saved ESP");
    assert_eq!(mc.get(GDT + 0x25, 1)[0] & 0xf, 0xb, "new TSS busy");

    mc.put(HANDLER, &[0xcf]);
    let mut ctx = Ctx { cpu: &mut mc.cpu, bus: &mut mc.ram, insn: Insn::default(), start_eip: HANDLER as u64, port_access: 0, leave: None };
    assert!(ctx.exec().is_ok());
    assert_eq!((mc.cpu.tr.selector, mc.cpu.eip, mc.cpu.regs[ESP]), (0x18, 0x1234, 0x8000));
    assert!(!mc.cpu.flag(flags::NT));
    assert_eq!(mc.get(GDT + 0x25, 1)[0] & 0xf, 0x9, "IRET frees the handler's TSS");
}

#[test]
fn entering_protected_mode_from_a_cs_with_low_bits_set_runs_at_cpl0() {
    use crate::cpu::{CS, EAX, SS};
    const GDT: u32 = 0x3000;
    let mut mc = Machine::new();
    mc.cpu.cr0 = cr0::ET | cr0::NE;
    for s in mc.cpu.segs.iter_mut() {
        *s = Segment::real(0x100);
    }
    mc.cpu.segs[CS] = Segment::real(0x0b33);
    mc.cpu.segs[CS].attr |= attr::CODE;
    mc.cpu.segs[SS] = Segment::real(0x7000);
    mc.put(GDT + 0x08, &descriptor(0, 0xfffff, 0x9b, 0xc));
    mc.cpu.gdtr = crate::cpu::DescriptorTable { base: GDT as u64, limit: 0x0f };
    mc.cpu.regs[EAX] = (mc.cpu.cr0 | cr0::PE) as u64;
    let at = 0xb330 + 0x100;
    mc.put(at, &[0x0f, 0x22, 0xc0, 0xea, 0x00, 0x60, 0x08, 0x00]);
    mc.cpu.eip = 0x100;
    for _ in 0..2 {
        let start = mc.cpu.eip;
        let mut ctx = Ctx { cpu: &mut mc.cpu, bus: &mut mc.ram, insn: Insn::default(), start_eip: start, port_access: 0, leave: None };
        assert_eq!(ctx.exec().map_err(|_| ()), Ok(()), "HIMEM's #GP handler makes this jump");
    }
    assert_eq!((mc.cpu.segs[CS].selector, mc.cpu.eip, mc.cpu.cpl()), (0x08, 0x6000, 0));
}

fn call_gate(sel: u16, offset: u32, typ: u8, dpl: u8, params: u8) -> [u8; 8] {
    let lo = (offset & 0xffff) | (sel as u32) << 16;
    let hi = (offset & 0xffff_0000) | 1 << 15 | (dpl as u32) << 13 | (typ as u32) << 8 | params as u32;
    let mut d = [0; 8];
    d[..4].copy_from_slice(&lo.to_le_bytes());
    d[4..].copy_from_slice(&hi.to_le_bytes());
    d
}

/// Ring-3 16-bit code with a ring-0 16-bit code segment and stack, as a DOS extender sets up.
fn ring3_machine_with_gates() -> Machine {
    use crate::cpu::{CS, SS};
    const GDT: u32 = 0x3000;
    const TSS: u32 = 0x4000;
    let mut mc = Machine::new();
    mc.put(GDT + 0x08, &descriptor(0, 0xffff, 0x9b, 0));
    mc.put(GDT + 0x10, &descriptor(0, 0xffff, 0x93, 0));
    mc.put(GDT + 0x18, &descriptor(0, 0xffff, 0xfb, 0));
    mc.put(GDT + 0x20, &descriptor(0, 0xffff, 0xf3, 0));
    mc.put(GDT + 0x28, &descriptor(TSS, 0x67, 0x8b, 0));
    mc.put(GDT + 0x30, &call_gate(0x08, 0x6000, 4, 3, 2));
    mc.put(GDT + 0x38, &call_gate(0x1b, 0x7000, 4, 3, 0));
    mc.put(TSS + 4, &0x9000u32.to_le_bytes());
    mc.put(TSS + 8, &0x10u32.to_le_bytes());
    mc.cpu.gdtr = crate::cpu::DescriptorTable { base: GDT as u64, limit: 0x3f };
    mc.cpu.tr = Segment { selector: 0x28, attr: 0x8b, base: TSS as u64, limit: 0x67 };
    for s in mc.cpu.segs.iter_mut() {
        *s = Segment { selector: 0x23, attr: 0xf3, base: 0, limit: 0xffff };
    }
    mc.cpu.segs[CS] = Segment { selector: 0x1b, attr: 0xfb, base: 0, limit: 0xffff };
    mc.cpu.segs[SS] = Segment { selector: 0x23, attr: 0xf3, base: 0, limit: 0xffff };
    mc
}

fn step(mc: &mut Machine) -> Result<(), ()> {
    let start = mc.cpu.eip;
    let mut ctx = Ctx { cpu: &mut mc.cpu, bus: &mut mc.ram, insn: Insn::default(), start_eip: start, port_access: 0, leave: None };
    ctx.exec().map_err(|_| ())
}

#[test]
fn call_through_a_16bit_gate_to_ring0_switches_stacks_and_copies_parameters() {
    use crate::cpu::{CS, ESP, SS};
    let mut mc = ring3_machine_with_gates();
    mc.cpu.regs[ESP] = 0x8000 - 4;
    mc.put(0x8000 - 4, &[0x11, 0x11, 0x22, 0x22]);
    mc.put(0x5000, &[0x9a, 0x00, 0x00, 0x33, 0x00]);
    mc.cpu.eip = 0x5000;
    assert_eq!(step(&mut mc), Ok(()), "the Japanese Windows 98 Setup calls one at ring 3");
    assert_eq!((mc.cpu.segs[CS].selector, mc.cpu.eip, mc.cpu.cpl()), (0x08, 0x6000, 0));
    assert_eq!((mc.cpu.segs[SS].selector, mc.cpu.regs[ESP]), (0x10, 0x9000 - 12));
    let frame: Vec<u16> = mc.get(0x9000 - 12, 12).chunks(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
    assert_eq!(frame, [0x5005, 0x1b, 0x1111, 0x2222, 0x7ffc, 0x23], "return IP, CS, parameters, old SP, old SS");
}

#[test]
fn a_16bit_tss_supplies_the_inner_stack() {
    use crate::cpu::{CS, ESP, SS};
    let mut mc = ring3_machine_with_gates();
    const TSS16: u32 = 0x4800;
    mc.put(0x3000 + 0x28, &descriptor(TSS16, 0x2b, 0x83, 0));
    mc.put(TSS16 + 2, &0x9000u16.to_le_bytes());
    mc.put(TSS16 + 4, &0x10u16.to_le_bytes());
    mc.cpu.tr = Segment { selector: 0x28, attr: 0x83, base: TSS16 as u64, limit: 0x2b };
    mc.cpu.regs[ESP] = 0x8000;
    mc.put(0x5000, &[0x9a, 0x00, 0x00, 0x33, 0x00]);
    mc.cpu.eip = 0x5000;
    assert_eq!(step(&mut mc), Ok(()), "Windows 95 Setup's ScanDisk runs under a 286 TSS");
    assert_eq!((mc.cpu.segs[CS].selector, mc.cpu.cpl()), (0x08, 0));
    assert_eq!((mc.cpu.segs[SS].selector, mc.cpu.regs[ESP]), (0x10, 0x9000 - 12));
}

#[test]
fn retf_with_parameter_bytes_returns_from_a_ring0_gate_call() {
    use crate::cpu::{CS, ESP, SS};
    let mut mc = ring3_machine_with_gates();
    mc.cpu.regs[ESP] = 0x8000 - 4;
    mc.put(0x5000, &[0x9a, 0x00, 0x00, 0x33, 0x00]);
    mc.put(0x6000, &[0xca, 0x04, 0x00]);
    mc.cpu.eip = 0x5000;
    step(&mut mc).unwrap();
    step(&mut mc).unwrap();
    assert_eq!((mc.cpu.segs[CS].selector, mc.cpu.eip, mc.cpu.cpl()), (0x1b, 0x5005, 3));
    assert_eq!((mc.cpu.segs[SS].selector, mc.cpu.regs[ESP]), (0x23, 0x8000));
}

#[test]
fn jmp_through_a_gate_to_the_same_ring_keeps_the_stack() {
    use crate::cpu::{CS, ESP};
    let mut mc = ring3_machine_with_gates();
    mc.cpu.regs[ESP] = 0x8000;
    mc.put(0x5000, &[0xea, 0x00, 0x00, 0x3b, 0x00]);
    mc.cpu.eip = 0x5000;
    step(&mut mc).unwrap();
    assert_eq!((mc.cpu.segs[CS].selector, mc.cpu.eip, mc.cpu.regs[ESP]), (0x1b, 0x7000, 0x8000));
}

#[test]
fn jmp_through_a_gate_to_an_inner_ring_faults() {
    let mut mc = ring3_machine_with_gates();
    mc.put(0x5000, &[0xea, 0x00, 0x00, 0x33, 0x00]);
    mc.cpu.eip = 0x5000;
    assert_eq!(mc.run_at(0x5000), Err(Exception::with_error(vector::GP, 0x08)));
}

#[test]
fn call_through_a_gate_more_privileged_than_the_caller_faults() {
    let mut mc = ring3_machine_with_gates();
    mc.put(0x3000 + 0x30, &call_gate(0x08, 0x6000, 4, 0, 0));
    mc.put(0x5000, &[0x9a, 0x00, 0x00, 0x33, 0x00]);
    assert_eq!(mc.run_at(0x5000), Err(Exception::with_error(vector::GP, 0x30)));
}

const PDPT: u32 = 0x10000;
const PD: u32 = 0x11000;
const PT: u32 = 0x12000;

/// PAE paging on a Core 2 with CR3 at PDPT, and nothing mapped yet.
fn pae_machine() -> Machine {
    let mut mc = Machine::new();
    mc.cpu.model = crate::cpuid::Model::Core2;
    mc.cpu.cr0 |= cr0::PG | cr0::WP;
    mc.cpu.cr4 |= cr4::PAE;
    mc.cpu.cr3 = PDPT as u64;
    mc
}

fn put64(mc: &mut Machine, addr: u32, v: u64) {
    mc.ram.0[addr as usize..addr as usize + 8].copy_from_slice(&v.to_le_bytes());
}

fn get32(mc: &Machine, addr: u32) -> u32 {
    u32::from_le_bytes(mc.ram.0[addr as usize..addr as usize + 4].try_into().unwrap())
}

fn translate(mc: &mut Machine, lin: u32, write: bool, user: bool) -> Result<u32, Exception> {
    let acc = if write { super::mem::Access::Write } else { super::mem::Access::Read };
    let mut ctx = Ctx { cpu: &mut mc.cpu, bus: &mut mc.ram, insn: Insn::default(), start_eip: 0, port_access: 0, leave: None };
    ctx.translate(lin as u64, acc, user).map_err(|t| match t {
        Trap::Fault(e) => e,
        Trap::Unimplemented(w) => panic!("{w}"),
        Trap::Left => panic!("left alone"),
    })
}

/// Maps 0x4012_3000 to 0x5000 with a 4 KiB page through PDPTE 1, PDE 0, PTE 0x123.
fn map_4k(mc: &mut Machine, pte_flags: u64) {
    put64(mc, PDPT + 8, PD as u64 | 1);
    put64(mc, PD, PT as u64 | 7);
    put64(mc, PT + 0x123 * 8, 0x5000 | pte_flags);
}

#[test]
fn pae_maps_a_4k_page_through_three_levels_and_sets_accessed_and_dirty() {
    let mut mc = pae_machine();
    map_4k(&mut mc, 7);
    assert_eq!(translate(&mut mc, 0x4012_3456, true, false), Ok(0x5456));
    assert_ne!(get32(&mc, PD) & 0x20, 0, "PDE accessed");
    assert_eq!(get32(&mc, PT + 0x123 * 8) & 0x60, 0x60, "PTE accessed and dirty");
}

#[test]
fn pae_honours_2m_pages_without_cr4_pse() {
    let mut mc = pae_machine();
    put64(&mut mc, PDPT, PD as u64 | 1);
    put64(&mut mc, PD + 8, 0x0060_0000 | 0x80 | 3);
    assert_eq!(translate(&mut mc, 0x0034_5678, false, false), Ok(0x0074_5678));
}

#[test]
fn pae_uses_cr3_bits_above_the_low_five() {
    let mut mc = pae_machine();
    mc.cpu.cr3 = (PDPT + 0x20) as u64;
    put64(&mut mc, PDPT + 0x20, PD as u64 | 1);
    put64(&mut mc, PD, 0x0020_0000 | 0x80 | 3);
    assert_eq!(translate(&mut mc, 0x1234, false, false), Ok(0x0020_1234));
}

#[test]
fn pae_not_present_pdpte_faults_without_the_present_bit() {
    let mut mc = pae_machine();
    let e = translate(&mut mc, 0x4012_3456, false, false).unwrap_err();
    assert_eq!((e.vector, e.error, mc.cpu.cr2), (vector::PF, Some(0), 0x4012_3456));
}

#[test]
fn pae_entry_with_a_physical_address_above_4g_faults_as_reserved() {
    let mut mc = pae_machine();
    map_4k(&mut mc, 7 | 1 << 32);
    let e = translate(&mut mc, 0x4012_3000, true, true).unwrap_err();
    assert_eq!((e.vector, e.error), (vector::PF, Some(1 | 2 | 4 | 8)));
}

#[test]
fn pages_above_4g_reach_nothing_on_a_cpu_that_can_address_them() {
    let nowhere = super::mem::NOWHERE;
    let mut mc = pae_machine();
    mc.cpu.model = crate::cpuid::Model::PentiumIII;
    map_4k(&mut mc, 7 | 1 << 35);
    assert_eq!(translate(&mut mc, 0x4012_3456, true, true), Ok(nowhere | 0x456));
    put64(&mut mc, PD + 8, 0x1_0000_0000 | 0x80 | 3);
    assert_eq!(translate(&mut mc, 0x4034_5678, false, false), Ok(nowhere | 0x678));
    put64(&mut mc, PD + 16, 1 << 36 | 0x80 | 3);
    assert!(translate(&mut mc, 0x4040_0000, false, false).is_err(), "a P6 has 36 address bits");
}

#[test]
fn pae_xd_bit_is_reserved_without_xd_support() {
    let mut mc = pae_machine();
    map_4k(&mut mc, 7 | 1 << 63);
    assert_eq!(translate(&mut mc, 0x4012_3000, false, false).unwrap_err().error, Some(1 | 8));
}

#[test]
fn pae_reserved_pdpte_flag_bits_fault() {
    let mut mc = pae_machine();
    map_4k(&mut mc, 7);
    put64(&mut mc, PDPT + 8, PD as u64 | 1 | 2);
    assert_eq!(translate(&mut mc, 0x4012_3000, false, false).unwrap_err().error, Some(1 | 8));
}

#[test]
fn pae_checks_user_and_write_permissions_of_both_levels() {
    let mut mc = pae_machine();
    map_4k(&mut mc, 1 | 4);
    assert_eq!(translate(&mut mc, 0x4012_3000, true, false).unwrap_err().error, Some(1 | 2), "read-only with CR0.WP");
    put64(&mut mc, PD, PT as u64 | 3);
    put64(&mut mc, PT + 0x123 * 8, 0x5000 | 7);
    assert_eq!(translate(&mut mc, 0x4012_3000, false, true).unwrap_err().error, Some(1 | 4), "supervisor PDE");
}

#[test]
fn pentium4_rejects_cr4_pae() {
    use crate::cpu::EAX;
    let mut mc = Machine::new();
    mc.cpu.regs[EAX] = cr4::PAE as u64;
    assert_eq!(mc.run(&[0x0f, 0x22, 0xe0]).unwrap_err().vector, vector::GP);
}

fn ps4(v: [f32; 4]) -> u128 {
    v.iter().enumerate().fold(0, |a, (i, x)| a | (x.to_bits() as u128) << (32 * i))
}

fn pd2(lo: f64, hi: f64) -> u128 {
    lo.to_bits() as u128 | (hi.to_bits() as u128) << 64
}

#[test]
fn fisttp_truncates_whatever_the_rounding_control() {
    let mut mc = Machine::new();
    mc.put_f64(DATA, -2.7);
    mc.put_f64(DATA + 8, 32767.9);
    mc.put_f64(DATA + 16, -123456789012.75);
    mc.put(DATA + 24, &0x0b7fu16.to_le_bytes());
    let c = code(&[
        &[0xd9, m(5)],
        &addr(DATA + 24),
        &[0xdd, m(0)],
        &addr(DATA),
        &[0xdb, m(1)],
        &addr(DATA + 32),
        &[0xdd, m(0)],
        &addr(DATA + 8),
        &[0xdf, m(1)],
        &addr(DATA + 36),
        &[0xdd, m(0)],
        &addr(DATA + 16),
        &[0xdd, m(1)],
        &addr(DATA + 40),
    ]);
    mc.run(&c).unwrap();
    assert_eq!(mc.get_u32(DATA + 32) as i32, -2);
    assert_eq!(mc.get(DATA + 36, 2), 32767i16.to_le_bytes());
    assert_eq!(mc.get(DATA + 40, 8), (-123456789012i64).to_le_bytes());
    assert_eq!(mc.cpu.fpu.tags, 0);
    assert!(mc.cpu.fpu.sw & exc::PE != 0);
}

#[test]
fn fisttp_out_of_range_stores_integer_indefinite_and_pops() {
    let mut mc = Machine::new();
    mc.put_f64(DATA, -32768.9);
    mc.put_f64(DATA + 8, 32768.0);
    let c = code(&[&[0xdd, m(0)], &addr(DATA), &[0xdf, m(1)], &addr(DATA + 16)]);
    mc.run(&c).unwrap();
    assert_eq!(mc.get(DATA + 16, 2), (-32768i16).to_le_bytes());
    assert_eq!(mc.cpu.fpu.sw & exc::IE, 0);
    let c = code(&[&[0xdd, m(0)], &addr(DATA + 8), &[0xdf, m(1)], &addr(DATA + 16)]);
    mc.run(&c).unwrap();
    assert_eq!(mc.get(DATA + 16, 2), [0x00, 0x80]);
    assert!(mc.cpu.fpu.sw & exc::IE != 0);
    assert_eq!(mc.cpu.fpu.tags, 0);
}

#[test]
fn fisttp_with_empty_stack_reports_stack_underflow() {
    let mut mc = Machine::new();
    let c = code(&[&[0xdb, m(1)], &addr(DATA)]);
    mc.run(&c).unwrap();
    assert_eq!(mc.get_u32(DATA), 0x8000_0000);
    assert_eq!(mc.cpu.fpu.sw & (exc::IE | sw::SF), exc::IE | sw::SF);
}

#[test]
fn movddup_movsldup_and_movshdup_duplicate_lanes() {
    let mut mc = Machine::with_ssse3();
    mc.cpu.xmm[1] = 0x4444_4444_3333_3333_2222_2222_1111_1111;
    mc.run(&[0xf2, 0x0f, 0x12, 0xc1, 0xf3, 0x0f, 0x12, 0xd1, 0xf3, 0x0f, 0x16, 0xd9]).unwrap();
    assert_eq!(mc.cpu.xmm[0], 0x2222_2222_1111_1111_2222_2222_1111_1111);
    assert_eq!(mc.cpu.xmm[2], 0x3333_3333_3333_3333_1111_1111_1111_1111);
    assert_eq!(mc.cpu.xmm[3], 0x4444_4444_4444_4444_2222_2222_2222_2222);
}

#[test]
fn movddup_reads_eight_unaligned_bytes() {
    let mut mc = Machine::with_ssse3();
    mc.put(DATA + 8, &0x0123_4567_89ab_cdefu64.to_le_bytes());
    let c = code(&[&[0xf2, 0x0f, 0x12, m(0)], &addr(DATA + 8)]);
    mc.run(&c).unwrap();
    assert_eq!(mc.cpu.xmm[0], 0x0123_4567_89ab_cdef_0123_4567_89ab_cdef);
}

#[test]
fn movshdup_faults_on_misaligned_memory_and_f2_0f_16_is_undefined() {
    let mut mc = Machine::with_ssse3();
    let c = code(&[&[0xf3, 0x0f, 0x16, m(0)], &addr(DATA + 8)]);
    assert_eq!(mc.run(&c), Err(Exception::with_error(vector::GP, 0)));
    assert_eq!(mc.run(&[0xf2, 0x0f, 0x16, 0xc1]), Err(Exception::new(vector::UD)));
}

#[test]
fn horizontal_add_and_subtract() {
    let mut mc = Machine::with_ssse3();
    let (a, b) = (ps4([1.0, 2.0, 3.0, 4.0]), ps4([10.0, 20.0, 30.0, 40.0]));
    mc.cpu.xmm[0] = a;
    mc.cpu.xmm[1] = b;
    mc.run(&[0xf2, 0x0f, 0x7c, 0xc1]).unwrap();
    assert_eq!(mc.cpu.xmm[0], ps4([3.0, 7.0, 30.0, 70.0]));
    mc.cpu.xmm[0] = a;
    mc.run(&[0xf2, 0x0f, 0x7d, 0xc1]).unwrap();
    assert_eq!(mc.cpu.xmm[0], ps4([-1.0, -1.0, -10.0, -10.0]));
    mc.cpu.xmm[0] = pd2(1.0, 2.0);
    mc.cpu.xmm[1] = pd2(10.0, 30.0);
    mc.run(&[0x66, 0x0f, 0x7c, 0xc1]).unwrap();
    assert_eq!(mc.cpu.xmm[0], pd2(3.0, 40.0));
    mc.cpu.xmm[0] = pd2(1.0, 2.0);
    mc.run(&[0x66, 0x0f, 0x7d, 0xc1]).unwrap();
    assert_eq!(mc.cpu.xmm[0], pd2(-1.0, -20.0));
}

#[test]
fn addsub_subtracts_even_lanes_and_adds_odd_lanes() {
    let mut mc = Machine::with_ssse3();
    mc.cpu.xmm[0] = ps4([1.0, 2.0, 3.0, 4.0]);
    mc.cpu.xmm[1] = ps4([10.0, 20.0, 30.0, 40.0]);
    mc.run(&[0xf2, 0x0f, 0xd0, 0xc1]).unwrap();
    assert_eq!(mc.cpu.xmm[0], ps4([-9.0, 22.0, -27.0, 44.0]));
    mc.cpu.xmm[0] = pd2(1.0, 2.0);
    mc.cpu.xmm[1] = pd2(10.0, 20.0);
    mc.run(&[0x66, 0x0f, 0xd0, 0xc1]).unwrap();
    assert_eq!(mc.cpu.xmm[0], pd2(-9.0, 22.0));
}

#[test]
fn sse3_arithmetic_without_a_mandatory_prefix_is_undefined() {
    let mut mc = Machine::new();
    assert_eq!(mc.run(&[0x0f, 0x7c, 0xc1]), Err(Exception::new(vector::UD)));
    assert_eq!(mc.run(&[0xf3, 0x0f, 0x7d, 0xc1]), Err(Exception::new(vector::UD)));
    assert_eq!(mc.run(&[0x0f, 0xd0, 0xc1]), Err(Exception::new(vector::UD)));
}

#[test]
fn haddps_faults_on_misaligned_memory() {
    let mut mc = Machine::with_ssse3();
    let c = code(&[&[0xf2, 0x0f, 0x7c, m(0)], &addr(DATA + 4)]);
    assert_eq!(mc.run(&c), Err(Exception::with_error(vector::GP, 0)));
}

#[test]
fn haddpd_on_snan_with_unmasked_invalid_raises_xm_and_keeps_destination() {
    let mut mc = Machine::with_ssse3();
    let snan = f64::from_bits(0x7ff0_0000_0000_0001);
    mc.cpu.xmm[0] = pd2(snan, 1.0);
    mc.cpu.xmm[1] = pd2(2.0, 3.0);
    mc.run(&[0x66, 0x0f, 0x7c, 0xc1]).unwrap();
    assert_eq!(mc.cpu.xmm[0] as u64, 0x7ff8_0000_0000_0001);
    assert_eq!(mc.cpu.mxcsr & 1, 1);
    mc.cpu.xmm[0] = pd2(snan, 1.0);
    mc.cpu.mxcsr = 0x1f80 & !(1 << 7);
    assert_eq!(mc.run(&[0x66, 0x0f, 0x7c, 0xc1]), Err(Exception::new(vector::XM)));
    assert_eq!(mc.cpu.xmm[0], pd2(snan, 1.0));
}

#[test]
fn lddqu_loads_unaligned_memory_and_rejects_registers() {
    let mut mc = Machine::with_ssse3();
    let bytes: Vec<u8> = (1..=16).collect();
    mc.put(DATA + 3, &bytes);
    let c = code(&[&[0xf2, 0x0f, 0xf0, m(2)], &addr(DATA + 3)]);
    mc.run(&c).unwrap();
    assert_eq!(mc.cpu.xmm[2], u128::from_le_bytes(bytes.try_into().unwrap()));
    assert_eq!(mc.run(&[0xf2, 0x0f, 0xf0, 0xc1]), Err(Exception::new(vector::UD)));
}

fn words(v: &[u16]) -> u128 {
    v.iter().enumerate().fold(0, |a, (i, &x)| a | (x as u128) << (16 * i))
}

fn dwords(v: [u32; 4]) -> u128 {
    v.iter().enumerate().fold(0, |a, (i, &x)| a | (x as u128) << (32 * i))
}

fn seq16(first: u8) -> u128 {
    u128::from_le_bytes(std::array::from_fn(|i| first + i as u8))
}

#[test]
fn pshufb_selects_bytes_and_zeroes_on_bit_7() {
    let mut mc = Machine::with_ssse3();
    mc.cpu.xmm[0] = seq16(0x10);
    mc.cpu.xmm[1] = u128::from_le_bytes([15, 0x80, 0, 0x11, 0xff, 0x7f, 2, 2, 8, 9, 10, 11, 12, 13, 14, 1]);
    mc.run(&[0x66, 0x0f, 0x38, 0x00, 0xc1]).unwrap();
    let want = [0x1f, 0, 0x10, 0x11, 0, 0x1f, 0x12, 0x12, 0x18, 0x19, 0x1a, 0x1b, 0x1c, 0x1d, 0x1e, 0x11];
    assert_eq!(mc.cpu.xmm[0], u128::from_le_bytes(want));
    mc.cpu.fpu.set_mm(0, 0x0706_0504_0302_0100);
    mc.cpu.fpu.set_mm(1, u64::from_le_bytes([0x0f, 0x80, 0x09, 3, 4, 5, 6, 0]));
    mc.run(&[0x0f, 0x38, 0x00, 0xc1]).unwrap();
    assert_eq!(mc.cpu.fpu.mm(0), 0x0006_0504_0301_0007);
}

#[test]
fn horizontal_integer_add_and_subtract() {
    let mut mc = Machine::with_ssse3();
    let a = words(&[1, 2, 3, 0xffff]) as u64;
    let b = words(&[0x7fff, 1, 10, 20]) as u64;
    let run = |mc: &mut Machine, op: u8, a: u64, b: u64| {
        mc.cpu.fpu.set_mm(0, a);
        mc.cpu.fpu.set_mm(1, b);
        mc.run(&[0x0f, 0x38, op, 0xc1]).unwrap();
        mc.cpu.fpu.mm(0)
    };
    assert_eq!(run(&mut mc, 0x01, a, b), 0x001e_8000_0002_0003);
    assert_eq!(run(&mut mc, 0x03, a, b), 0x001e_7fff_0002_0003);
    let (a, b) = (words(&[5, 3, 0, 1]) as u64, words(&[1, 2, 3, 4]) as u64);
    assert_eq!(run(&mut mc, 0x05, a, b), 0xffff_ffff_ffff_0002);
    let (a, b) = (words(&[0x8000, 1, 5, 7]) as u64, words(&[0, 0, 0x7fff, 0xffff]) as u64);
    assert_eq!(run(&mut mc, 0x07, a, b), 0x7fff_0000_fffe_8000);

    mc.cpu.xmm[0] = dwords([1, 2, 3, 4]);
    mc.cpu.xmm[1] = dwords([10, 20, 0xffff_ffff, 1]);
    mc.run(&[0x66, 0x0f, 0x38, 0x02, 0xc1]).unwrap();
    assert_eq!(mc.cpu.xmm[0], dwords([3, 7, 30, 0]));
    mc.cpu.xmm[0] = dwords([1, 2, 3, 4]);
    mc.run(&[0x66, 0x0f, 0x38, 0x06, 0xc1]).unwrap();
    assert_eq!(mc.cpu.xmm[0], dwords([0xffff_ffff, 0xffff_ffff, 0xffff_fff6, 0xffff_fffe]));
    mc.cpu.xmm[0] = words(&[1, 2, 3, 4, 5, 6, 0x7fff, 0x7fff]);
    mc.cpu.xmm[1] = words(&[0x8000, 0xffff, 9, 1, 0, 0, 2, 2]);
    mc.run(&[0x66, 0x0f, 0x38, 0x03, 0xc1]).unwrap();
    assert_eq!(mc.cpu.xmm[0], words(&[3, 7, 11, 0x7fff, 0x8000, 10, 0, 4]));
}

#[test]
fn pmaddubsw_multiplies_unsigned_by_signed_bytes_with_saturation() {
    let mut mc = Machine::with_ssse3();
    mc.cpu.fpu.set_mm(0, u64::from_le_bytes([255, 255, 1, 2, 0xff, 0xff, 0, 0]));
    mc.cpu.fpu.set_mm(1, u64::from_le_bytes([127, 127, 0xff, 3, 0x80, 0x80, 5, 5]));
    mc.run(&[0x0f, 0x38, 0x04, 0xc1]).unwrap();
    assert_eq!(mc.cpu.fpu.mm(0), 0x0000_8000_0005_7fff);
}

#[test]
fn psign_negates_zeroes_or_keeps_by_source_sign() {
    let mut mc = Machine::with_ssse3();
    mc.cpu.fpu.set_mm(0, u64::from_le_bytes([5, 5, 5, 0x80, 7, 7, 7, 7]));
    mc.cpu.fpu.set_mm(1, u64::from_le_bytes([0xff, 0, 1, 0xff, 0x80, 0x7f, 0, 1]));
    mc.run(&[0x0f, 0x38, 0x08, 0xc1]).unwrap();
    assert_eq!(mc.cpu.fpu.mm(0), u64::from_le_bytes([0xfb, 0, 5, 0x80, 0xf9, 7, 0, 7]));
    mc.cpu.xmm[0] = words(&[3, 3, 3, 3, 0, 0, 0, 0]);
    mc.cpu.xmm[1] = words(&[0x8000, 0, 1, 0xffff, 0, 0, 0, 0]);
    mc.run(&[0x66, 0x0f, 0x38, 0x09, 0xc1]).unwrap();
    assert_eq!(mc.cpu.xmm[0], words(&[0xfffd, 0, 3, 0xfffd, 0, 0, 0, 0]));
    mc.cpu.xmm[0] = dwords([10, 10, 10, 10]);
    mc.cpu.xmm[1] = dwords([0xffff_ffff, 0, 1, 0x8000_0000]);
    mc.run(&[0x66, 0x0f, 0x38, 0x0a, 0xc1]).unwrap();
    assert_eq!(mc.cpu.xmm[0], dwords([(-10i32) as u32, 0, 10, (-10i32) as u32]));
}

#[test]
fn pmulhrsw_rounds_the_scaled_product() {
    let mut mc = Machine::with_ssse3();
    mc.cpu.xmm[0] = words(&[0x4000, 0x8000, 0x8000, 0x7fff, 1, 0xffff, 0x6000, 0]);
    mc.cpu.xmm[1] = words(&[0x4000, 0x8000, 0x7fff, 0x7fff, 1, 1, 0x6000, 5]);
    mc.run(&[0x66, 0x0f, 0x38, 0x0b, 0xc1]).unwrap();
    assert_eq!(mc.cpu.xmm[0], words(&[0x2000, 0x8000, 0x8001, 0x7ffe, 0, 0, 0x4800, 0]));
}

#[test]
fn pabs_takes_absolute_value_of_the_source() {
    let mut mc = Machine::with_ssse3();
    mc.cpu.fpu.set_mm(1, u64::from_le_bytes([0x80, 0xff, 0x7f, 0, 1, 0xfe, 0x81, 0x10]));
    mc.run(&[0x0f, 0x38, 0x1c, 0xc1]).unwrap();
    assert_eq!(mc.cpu.fpu.mm(0), u64::from_le_bytes([0x80, 1, 0x7f, 0, 1, 2, 0x7f, 0x10]));
    mc.cpu.xmm[1] = words(&[0x8000, 0xffff, 0x7fff, 0, 0xfff0, 2, 0, 0]);
    mc.run(&[0x66, 0x0f, 0x38, 0x1d, 0xc1]).unwrap();
    assert_eq!(mc.cpu.xmm[0], words(&[0x8000, 1, 0x7fff, 0, 0x10, 2, 0, 0]));
    mc.cpu.xmm[1] = dwords([0x8000_0000, (-5i32) as u32, 5, 0]);
    mc.run(&[0x66, 0x0f, 0x38, 0x1e, 0xc1]).unwrap();
    assert_eq!(mc.cpu.xmm[0], dwords([0x8000_0000, 5, 5, 0]));
}

#[test]
fn palignr_shifts_the_concatenation_and_zeroes_past_it() {
    let mut mc = Machine::with_ssse3();
    let mut xmm = |imm: u8| {
        mc.cpu.xmm[0] = seq16(0x10);
        mc.cpu.xmm[1] = seq16(0);
        mc.run(&[0x66, 0x0f, 0x3a, 0x0f, 0xc1, imm]).unwrap();
        mc.cpu.xmm[0]
    };
    assert_eq!(xmm(5), seq16(5));
    assert_eq!(xmm(20), seq16(0x14) & (u128::MAX >> 32));
    assert_eq!(xmm(32), 0);
    assert_eq!(xmm(255), 0);
    let mut mmx = |imm: u8| {
        mc.cpu.fpu.set_mm(0, 0x1716_1514_1312_1110);
        mc.cpu.fpu.set_mm(1, 0x0706_0504_0302_0100);
        mc.run(&[0x0f, 0x3a, 0x0f, 0xc1, imm]).unwrap();
        mc.cpu.fpu.mm(0)
    };
    assert_eq!(mmx(3), 0x1211_1007_0605_0403);
    assert_eq!(mmx(9), 0x0017_1615_1413_1211);
    assert_eq!(mmx(16), 0);
}

#[test]
fn ssse3_xmm_forms_fault_on_misaligned_memory_but_mmx_forms_do_not() {
    let mut mc = Machine::with_ssse3();
    let c = code(&[&[0x66, 0x0f, 0x38, 0x00, m(0)], &addr(DATA + 8)]);
    assert_eq!(mc.run(&c), Err(Exception::with_error(vector::GP, 0)));
    let c = code(&[&[0x66, 0x0f, 0x3a, 0x0f, m(0)], &addr(DATA + 4), &[1]]);
    assert_eq!(mc.run(&c), Err(Exception::with_error(vector::GP, 0)));
    let c = code(&[&[0x0f, 0x38, 0x00, m(0)], &addr(DATA + 1)]);
    assert_eq!(mc.run(&c), Ok(()));
}

#[test]
fn undefined_three_byte_opcodes_and_prefixes_raise_ud() {
    let mut mc = Machine::new();
    for c in [
        &[0x66, 0x0f, 0x38, 0x0c, 0xc1][..],
        &[0x0f, 0x38, 0x1f, 0xc1],
        &[0xf2, 0x0f, 0x38, 0xf0, 0xc1],
        &[0x66, 0x0f, 0x38, 0x10, 0xc1],
        &[0xf3, 0x0f, 0x38, 0x00, 0xc1],
        &[0x66, 0x0f, 0x3a, 0x0e, 0xc1, 0x00],
        &[0x0f, 0x3a, 0x0e, 0xc1, 0x00],
    ] {
        assert_eq!(mc.run(c), Err(Exception::new(vector::UD)), "{c:x?}");
    }
}

#[test]
fn ssse3_mmx_forms_switch_the_fpu_to_mmx_and_honour_cr0() {
    let mut mc = Machine::with_ssse3();
    mc.run(&[0xd9, 0xe8, 0x0f, 0x38, 0x1c, 0xc1]).unwrap();
    assert_eq!((mc.cpu.fpu.top(), mc.cpu.fpu.tags), (0, 0xff));
    mc.cpu.cr0 |= cr0::TS;
    assert_eq!(mc.run(&[0x0f, 0x38, 0x1c, 0xc1]), Err(Exception::new(vector::NM)));
    assert_eq!(mc.run(&[0x66, 0x0f, 0x38, 0x1c, 0xc1]), Err(Exception::new(vector::NM)));
    mc.cpu.cr0 |= cr0::EM;
    assert_eq!(mc.run(&[0x0f, 0x38, 0x1c, 0xc1]), Err(Exception::new(vector::UD)));
}

#[test]
fn a_loop_to_itself_takes_real_time_in_slices() {
    use crate::cpu::ECX;
    let mut mc = Machine::new();
    mc.put(0x5000, &[0xe2, 0xfe]);
    mc.cpu.eip = 0x5000;
    mc.cpu.regs[ECX] = 10_000;
    let start = std::time::Instant::now();
    let mut steps = 0;
    while mc.cpu.eip == 0x5000 {
        step(&mut mc).unwrap();
        steps += 1;
    }
    assert_eq!((mc.cpu.eip, mc.cpu.regs[ECX], steps), (0x5002, 0, 3), "interrupts get a chance between slices");
    assert!(start.elapsed() >= std::time::Duration::from_micros(100), "Windows 95's IOS times a million of these");
}

#[test]
fn rsm_returns_to_the_interrupted_code_with_its_state() {
    use crate::cpu::{CS, EAX, ESP};
    let mut mc = Machine::new();
    mc.cpu.regs[EAX] = 0x1234_5678;
    mc.cpu.regs[ESP] = 0x9_0000;
    mc.cpu.eip = 0x1234;
    let (eflags, cr0, cr4, cs) = (mc.cpu.eflags, mc.cpu.cr0, mc.cpu.cr4, mc.cpu.segs[CS]);
    crate::smm::enter(&mut mc.cpu, &mut mc.ram, 0);
    assert!(mc.cpu.smm);
    assert_eq!((mc.cpu.segs[CS].base, mc.cpu.eip, mc.cpu.cr0 & cr0::PE), (mc.cpu.smbase as u64, 0x8000, 0));
    mc.cpu.regs[EAX] = 0;
    crate::smm::rsm(&mut mc.cpu, &mut mc.ram);
    assert!(!mc.cpu.smm);
    assert_eq!((mc.cpu.regs[EAX], mc.cpu.regs[ESP], mc.cpu.eip), (0x1234_5678, 0x9_0000, 0x1234));
    assert_eq!((mc.cpu.eflags, mc.cpu.cr0, mc.cpu.cr4), (eflags, cr0, cr4));
    let back = mc.cpu.segs[CS];
    assert_eq!((back.selector, back.base, back.limit, back.attr), (cs.selector, cs.base, cs.limit, cs.attr));
}

#[test]
fn a_k8_saves_its_state_in_amds_64_bit_map() {
    use crate::cpu::{EAX, SS};
    let mut mc = Machine::new();
    mc.cpu.model = crate::cpuid::Model::Sempron;
    mc.cpu.regs[EAX] = 0x1234_5678;
    mc.cpu.eip = 0x4321;
    mc.cpu.halted = true;
    mc.cpu.segs[SS] = Segment { selector: 0x10, attr: 0xc093, base: 0x55_0000, limit: 0xf_ffff };
    crate::smm::enter(&mut mc.cpu, &mut mc.ram, 0);
    let area = crate::smm::SMBASE_RESET + 0xfe00;
    assert_eq!(mc.get(area + 0xfc, 4), 0x0003_0064u32.to_le_bytes(), "revision");
    assert_eq!((mc.ram.read32(area + 0x1f8), mc.ram.read32(area + 0x178)), (0x1234_5678, 0x4321));
    assert_eq!(mc.ram.read32(area + 0x20), 0x0c93_0010, "SS");
    mc.ram.write32(area + 0x1f8, 0x99);
    mc.ram.write32(area + 0x100, 0xa_0000);
    crate::smm::rsm(&mut mc.cpu, &mut mc.ram);
    assert_eq!((mc.cpu.regs[EAX], mc.cpu.eip, mc.cpu.halted, mc.cpu.smbase), (0x99, 0x4321, true, 0xa_0000));
    let ss = mc.cpu.segs[SS];
    assert_eq!((ss.selector, ss.attr, ss.base, ss.limit), (0x10, 0xc093, 0x55_0000, 0xf_ffff));
}

#[test]
fn mwait_ends_when_another_cpu_writes_the_monitored_line() {
    let mut mc = Machine::with_ssse3();
    mc.cpu.eflags |= flags::IF;
    mc.cpu.regs[0] = (DATA + 8) as u64;
    mc.run(&[0x0f, 0x01, 0xc8, 0x0f, 0x01, 0xc9]).unwrap();
    let step = |mc: &mut Machine| crate::interp::step(&mut mc.cpu, &mut mc.ram);
    assert_eq!(step(&mut mc), crate::interp::Exit::Halted);
    mc.ram.write8(DATA + 64, 1);
    assert_eq!(step(&mut mc), crate::interp::Exit::Halted);
    mc.ram.write8(DATA + 63, 1);
    mc.ram.write8(mc.cpu.eip as u32, 0x90);
    assert_eq!((step(&mut mc), mc.cpu.halted), (crate::interp::Exit::Continue, false));
}

#[test]
fn mwait_does_not_sleep_through_a_write_that_came_before_it() {
    let mut mc = Machine::with_ssse3();
    mc.cpu.eflags |= flags::IF;
    mc.cpu.regs[0] = DATA as u64;
    mc.run(&[0x0f, 0x01, 0xc8]).unwrap();
    mc.ram.write32(DATA, 7);
    mc.run(&[0x0f, 0x01, 0xc9]).unwrap();
    assert!(!mc.cpu.halted);
}

#[test]
fn a_masked_interrupt_ends_mwait_only_if_ecx_asks_for_it() {
    for (ecx, halted) in [(0, true), (1, false)] {
        let mut mc = Machine::with_ssse3();
        mc.cpu.regs[0] = DATA as u64;
        mc.run(&[0x0f, 0x01, 0xc8]).unwrap();
        mc.cpu.regs[crate::cpu::ECX] = ecx;
        mc.run(&[0x0f, 0x01, 0xc9]).unwrap();
        assert!(mc.cpu.halted);
        crate::interp::step(&mut mc.cpu, &mut Interrupting(&mut mc.ram));
        assert_eq!(mc.cpu.halted, halted);
    }
}

#[test]
fn a_core_duo_tells_the_handler_which_port_raised_the_smi() {
    let mut mc = Machine::new();
    mc.cpu.model = crate::cpuid::Model::CoreDuo;
    mc.cpu.segs[crate::cpu::SS].base = 0x1234_0000;
    crate::smm::enter(&mut mc.cpu, &mut mc.ram, crate::smm::io_misc_info(8, 0xb2, 1));
    let save = crate::smm::SMBASE_RESET + 0xff00;
    assert_eq!((mc.ram.read32(save - 4), mc.ram.read32(save + 0xa4)), (0x3_0007, 0x00b2_0083));
    crate::smm::rsm(&mut mc.cpu, &mut mc.ram);
    assert_eq!(mc.cpu.segs[crate::cpu::SS].base, 0x1234_0000);
}

#[test]
fn a_handler_can_move_smram_by_less_than_32_kib() {
    let mut mc = Machine::new();
    crate::smm::enter(&mut mc.cpu, &mut mc.ram, 0);
    mc.ram.write32(mc.cpu.smbase + 0xfef8, 0x9_8200);
    crate::smm::rsm(&mut mc.cpu, &mut mc.ram);
    assert_eq!(mc.cpu.smbase, 0x9_8200, "threads of a Pentium 4 overlap their save areas like this");
}

#[test]
fn a_cpu_raises_ud_for_simd_instructions_from_after_its_time() {
    use crate::cpuid::Model::*;
    let runs = |model, code: &[u8]| {
        let mut mc = Machine::new();
        mc.cpu.model = model;
        mc.cpu.cr4 |= crate::cpu::cr4::OSFXSR;
        match mc.run(code) {
            Ok(_) => true,
            Err(e) => {
                assert_eq!(e.vector, super::vector::UD, "{model:?} {code:x?}");
                false
            }
        }
    };
    let (paddb, addps, pshufw, addpd) = ([0x0f, 0xfc, 0xc1], [0x0f, 0x58, 0xc1], [0x0f, 0x70, 0xc1, 0], [0x66, 0x0f, 0x58, 0xc1]);
    let (haddps, pabsb) = ([0xf2, 0x0f, 0x7c, 0xc1], [0x66, 0x0f, 0x38, 0x1c, 0xc1]);
    for (model, newest) in [(PentiumII, 1), (PentiumIII, 3), (Pentium4, 4), (Core2, 6)] {
        let codes: [&[u8]; 6] = [&paddb, &addps, &pshufw, &addpd, &haddps, &pabsb];
        for (i, code) in codes.into_iter().enumerate() {
            assert_eq!(runs(model, code), i < newest, "{model:?} {code:x?}");
        }
    }
}

#[test]
fn the_serial_number_disappears_from_cpuid_until_a_reset() {
    use crate::cpu::{EAX, ECX, EDX};
    use crate::cpuid::{Model, edx};
    let mut mc = Machine::new();
    mc.cpu.model = Model::PentiumIII;
    let cpuid = |mc: &mut Machine, leaf| {
        mc.cpu.regs[EAX] = leaf;
        mc.run(&[0x0f, 0xa2]).unwrap();
        (mc.cpu.regs[EAX], mc.cpu.regs[EDX])
    };
    assert_eq!(cpuid(&mut mc, 0).0, 3);
    assert_ne!(cpuid(&mut mc, 1).1 & edx::PSN as u64, 0);
    (mc.cpu.regs[ECX], mc.cpu.regs[EAX]) = (0x119, 1 << 21);
    mc.run(&[0x0f, 0x30]).unwrap();
    assert_eq!(cpuid(&mut mc, 0).0, 2);
    assert_eq!(cpuid(&mut mc, 1).1 & edx::PSN as u64, 0);
    assert_eq!(cpuid(&mut mc, 3), cpuid(&mut mc, 2));
}

#[test]
fn a_microcode_update_loads_only_on_the_cpu_it_is_for() {
    use crate::cpu::{EAX, ECX, EDX};
    let mut mc = Machine::new();
    mc.cpu.model = crate::cpuid::Model::Pentium4Fsb400;
    for (at, v) in [(0x5000, 1), (0x5004, 0x24), (0x500c, 0xf27), (0x5018, 0b10)] {
        mc.ram.write32(at, v);
    }
    let load = |mc: &mut Machine| {
        mc.cpu.regs[ECX] = 0x79;
        mc.cpu.regs[EAX] = 0x5030;
        mc.cpu.regs[EDX] = 0;
        mc.run(&[0x0f, 0x30]).unwrap();
        mc.cpu.regs[ECX] = 0x8b;
        mc.run(&[0x0f, 0x32]).unwrap();
        mc.cpu.regs[EDX]
    };
    assert_eq!(load(&mut mc), 0, "for another socket");
    mc.ram.write32(0x5018, 0b100);
    assert_eq!(load(&mut mc), 0x24);
}

fn k7() -> Machine {
    let mut mc = Machine::new();
    mc.cpu.model = crate::cpuid::Model::Athlon;
    mc
}

fn pair(lo: f32, hi: f32) -> u64 {
    lo.to_bits() as u64 | (hi.to_bits() as u64) << 32
}

#[test]
fn three_d_now_arithmetic_works_on_both_halves() {
    for (suffix, want) in [
        (0x9e, pair(4.0, 5.0)),         // pfadd
        (0x9a, pair(2.0, -9.0)),        // pfsub
        (0xaa, pair(-2.0, 9.0)),        // pfsubr
        (0xb4, pair(3.0, -14.0)),       // pfmul
        (0xae, pair(1.0, 8.0)),         // pfacc
        (0x8a, pair(5.0, -6.0)),        // pfnacc
        (0x8e, pair(5.0, 8.0)),         // pfpnacc
        (0x94, pair(1.0, -2.0)),        // pfmin
        (0xa4, pair(3.0, 7.0)),         // pfmax
        (0xa0, 0x0000_0000_ffff_ffff),  // pfcmpgt
        (0xb0, 0),                      // pfcmpeq
        (0x1d, 0x0000_0007_0000_0001),  // pf2id
        (0x96, pair(1.0, 1.0)),         // pfrcp
        (0x97, pair(1.0, 1.0)),         // pfrsqrt
        (0xbb, pair(7.0, 1.0)),         // pswapd
    ] {
        let mut mc = k7();
        mc.cpu.fpu.set_mm(0, pair(3.0, -2.0));
        mc.cpu.fpu.set_mm(1, pair(1.0, 7.0));
        mc.run(&[0x0f, 0x0f, 0xc1, suffix]).unwrap();
        assert_eq!(mc.cpu.fpu.mm(0), want, "suffix {suffix:02x}");
    }
}

#[test]
fn a_3dnow_result_that_overflows_is_the_largest_number() {
    for (suffix, d, s, want) in [
        (0xb4, pair(f32::MAX, f32::MAX), pair(2.0, -2.0), pair(f32::MAX, f32::MIN)),
        (0x9e, pair(f32::MAX, 1.0), pair(f32::MAX, 1.0), pair(f32::MAX, 2.0)),
        (0x96, 0, pair(-0.0, 1.0), pair(f32::MIN, f32::MIN)),
        (0x97, 0, pair(0.0, 1.0), pair(f32::MAX, f32::MAX)),
    ] {
        let mut mc = k7();
        mc.cpu.fpu.set_mm(0, d);
        mc.cpu.fpu.set_mm(1, s);
        mc.run(&[0x0f, 0x0f, 0xc1, suffix]).unwrap();
        assert_eq!(mc.cpu.fpu.mm(0), want, "suffix {suffix:02x}");
    }
}

#[test]
fn a_reciprocal_square_root_survives_its_refinement() {
    let mut mc = k7();
    mc.cpu.fpu.set_mm(0, pair(16.0, 0.0));
    mc.run(&[
        0x0f, 0x0f, 0xc8, 0x97, // pfrsqrt mm1, mm0
        0x0f, 0x6f, 0xd1, // movq mm2, mm1
        0x0f, 0x0f, 0xc9, 0xb4, // pfmul mm1, mm1
        0x0f, 0x0f, 0xc8, 0xa7, // pfrsqit1 mm1, mm0
        0x0f, 0x0f, 0xca, 0xb6, // pfrcpit2 mm1, mm2
        0x0f, 0x0e, // femms
    ])
    .unwrap();
    assert_eq!(mc.cpu.fpu.mm(1), pair(0.25, 0.25));
    assert_eq!(mc.cpu.fpu.tags, 0);
}

#[test]
fn unassigned_3dnow_suffixes_and_other_cpus_raise_ud() {
    assert_eq!(k7().run(&[0x0f, 0x0f, 0xc1, 0x00]).unwrap_err().vector, vector::UD);
    assert_eq!(Machine::new().run(&[0x0f, 0x0f, 0xc1, 0x9e]).unwrap_err().vector, vector::UD);
    k7().run(&[0x0f, 0x0d, 0x08]).unwrap(); // prefetchw [eax]
    assert_eq!(Machine::new().run(&[0x0f, 0x0d, 0x08]).unwrap_err().vector, vector::UD);
    assert_eq!(k7().run(&[0x0f, 0x58, 0xc1]).unwrap_err().vector, vector::UD, "addps");
}

#[test]
fn syscall_enters_the_kernel_star_names_once_efer_allows_it() {
    use crate::msr::{EFER, SCE, STAR};
    let mut mc = k7();
    assert_eq!(mc.run(&[0x0f, 0x05]).unwrap_err().vector, vector::UD);
    let model = mc.cpu.model;
    assert!(mc.cpu.msrs.write(model, EFER, SCE));
    assert!(mc.cpu.msrs.write(model, STAR, 0x001b_0008_0000_0000 | (CODE as u64 + 0x100)));
    mc.cpu.eflags |= flags::IF;
    mc.run(&[0x0f, 0x05]).unwrap();
    assert_eq!((mc.cpu.eip, mc.cpu.regs[1], mc.cpu.cpl()), (CODE as u64 + 0x100, CODE as u64 + 2, 0));
    assert!(!mc.cpu.flag(flags::IF));
    mc.run(&[0x0f, 0x07]).unwrap();
    assert_eq!((mc.cpu.eip, mc.cpu.cpl()), (CODE as u64 + 2, 3));
    assert_eq!((mc.cpu.segs[crate::cpu::CS].selector, mc.cpu.segs[crate::cpu::SS].selector), (0x1b, 0x23));
    assert!(mc.cpu.flag(flags::IF));
}

#[test]
fn a_far_jump_and_a_far_call_switch_tasks() {
    use crate::cpu::ESP;
    const GDT: u32 = 0x3000;
    const TSS_A: u32 = 0x4000;
    const TSS_B: u32 = 0x4100;
    for (op, nested) in [(0xea, false), (0x9a, true)] {
        let mut mc = Machine::new();
        mc.put(CODE, &[op, 0, 0, 0, 0, 0x20, 0]);
        mc.put(GDT + 0x08, &descriptor(0, 0xfffff, 0x9b, 0xc));
        mc.put(GDT + 0x10, &descriptor(0, 0xfffff, 0x93, 0xc));
        mc.cpu.gdtr = crate::cpu::DescriptorTable { base: GDT as u64, limit: 0x27 };
        mc.put(GDT + 0x18, &descriptor(TSS_A, 0x67, 0x8b, 0));
        mc.put(GDT + 0x20, &descriptor(TSS_B, 0x67, 0x89, 0));
        for (off, v) in [(0x20, 0x2000u32), (0x24, 2), (0x38, 0x9000), (0x48, 0x10), (0x4c, 8), (0x50, 0x10), (0x54, 0x10)] {
            mc.put(TSS_B + off, &v.to_le_bytes());
        }
        mc.cpu.tr = Segment { selector: 0x18, attr: 0x8b, base: TSS_A as u64, limit: 0x67 };
        assert_eq!(mc.run_at(CODE), Ok(()));
        assert_eq!((mc.cpu.eip, mc.cpu.regs[ESP], mc.cpu.tr.selector), (0x2000, 0x9000, 0x20));
        assert_eq!(mc.get(TSS_A + 0x20, 4), 0x1007u32.to_le_bytes(), "saved EIP");
        assert_eq!(mc.get(GDT + 0x1d, 1)[0] & 0xf, if nested { 0xb } else { 0x9 }, "a jump frees the old TSS");
        assert_eq!(mc.get(GDT + 0x25, 1)[0] & 0xf, 0xb, "new TSS busy");
        assert_eq!((mc.cpu.flag(flags::NT), mc.get(TSS_B, 1)[0]), (nested, if nested { 0x18 } else { 0 }));
    }
}

#[test]
fn efer_nxe_makes_xd_pages_data_only() {
    let fetch = |mc: &mut Machine| {
        let mut ctx = Ctx { cpu: &mut mc.cpu, bus: &mut mc.ram, insn: Insn::default(), start_eip: 0, port_access: 0, leave: None };
        match ctx.translate(0x4012_3000, super::mem::Access::Fetch, true) {
            Err(Trap::Fault(e)) => Err(e),
            r => Ok(r.is_ok()),
        }
    };
    let mut mc = pae_machine();
    mc.cpu.model = crate::cpuid::Model::CoreDuo;
    map_4k(&mut mc, 1 << 63 | 7);
    assert_eq!(translate(&mut mc, 0x4012_3000, false, true).unwrap_err().error, Some(0xd), "reserved without NXE");
    mc.cpu.no_execute = true;
    assert_eq!(fetch(&mut mc).unwrap_err().error, Some(0x15));
    assert_eq!(translate(&mut mc, 0x4012_3000, true, true), Ok(0x5000));
    assert_eq!(fetch(&mut mc).unwrap_err().error, Some(0x15), "with the page in the TLB");
    map_4k(&mut mc, 7);
    mc.cpu.tlb.flush();
    assert_eq!(fetch(&mut mc), Ok(true));
}

#[test]
fn a_sempron_has_efer_with_nx_but_no_long_mode() {
    use crate::cpu::{EAX, ECX, EDX};
    use crate::msr::{EFER, NXE, SCE};
    let mut mc = Machine::new();
    mc.cpu.model = crate::cpuid::Model::Sempron;
    let efer = (NXE | SCE) as u32;
    mc.cpu.regs[EDX] = 0;
    (mc.cpu.regs[ECX], mc.cpu.regs[EAX]) = (EFER as u64, efer as u64);
    assert_eq!((mc.run(&[0x0f, 0x30]), mc.cpu.no_execute), (Ok(()), true));
    assert_eq!((mc.run(&[0x0f, 0x32]), mc.cpu.regs[EAX]), (Ok(()), efer as u64));
    mc.cpu.regs[EAX] = 1 << 8;
    assert!(mc.run(&[0x0f, 0x30]).is_err());
    let extended = crate::cpuid::cpuid(mc.cpu.model, 0x8000_0001, 0);
    assert_eq!((extended[0], extended[3]), (0x0002_0fc0, 0xc3d3_f9ff));
}

#[test]
fn only_a_core_duo_with_xd_has_efer() {
    use crate::cpu::{EAX, ECX, EDX};
    let nxe = crate::msr::NXE as u32;
    let mut mc = Machine::new();
    mc.cpu.model = crate::cpuid::Model::CoreDuo;
    mc.cpu.regs[EDX] = 0;
    (mc.cpu.regs[ECX], mc.cpu.regs[EAX]) = (crate::msr::EFER as u64, nxe as u64);
    assert_eq!((mc.run(&[0x0f, 0x30]), mc.cpu.no_execute), (Ok(()), true));
    assert_eq!((mc.run(&[0x0f, 0x32]), mc.cpu.regs[EAX]), (Ok(()), nxe as u64));
    mc.cpu.regs[EAX] = (nxe | 1) as u64;
    assert!(mc.run(&[0x0f, 0x30]).is_err());
    mc.cpu.model = crate::cpuid::Model::Core2;
    mc.cpu.regs[EAX] = nxe as u64;
    assert!(mc.run(&[0x0f, 0x30]).is_err());
}

#[test]
fn a_wide_operand_at_the_end_of_a_16_bit_address_range_does_not_wrap() {
    let mut mc = Machine::new();
    mc.put(0xfffc, &[1, 2, 3, 4, 5, 6, 7, 8]);
    mc.cpu.regs[3] = 0xfffc;
    // movq mm0, [bx]
    mc.run(&[0x67, 0x0f, 0x6f, 0x07]).unwrap();
    assert_eq!(mc.cpu.fpu.regs[0].mant, 0x0807_0605_0403_0201);
    // cmpxchg8b [bx]
    mc.run(&[0x67, 0x0f, 0xc7, 0x0f]).unwrap();
    assert_eq!((mc.cpu.regs[0], mc.cpu.regs[2]), (0x0403_0201, 0x0807_0605));
}

#[test]
fn pop_ss_steps_the_stack_pointer_by_the_old_stack_size() {
    use crate::cpu::{ESP, SS};
    const GDT: u32 = 0x3000;
    let mut mc = Machine::new();
    mc.put(GDT + 0x10, &[0xff, 0xff, 0, 0, 0, 0x93, 0xcf, 0]);
    mc.cpu.gdtr = crate::cpu::DescriptorTable { base: GDT as u64, limit: 0x17 };
    mc.cpu.segs[SS].attr &= !attr::DB;
    mc.cpu.regs[ESP] = 0x2_fffc;
    mc.put(0xfffc, &0x10u32.to_le_bytes());
    mc.run(&[0x17]).unwrap();
    assert!(mc.cpu.segs[SS].big());
    assert_eq!(mc.cpu.regs[ESP], 0x2_0000);
}

#[test]
fn a_32_bit_enter_on_a_16_bit_stack_takes_all_of_esp_as_the_frame() {
    use crate::cpu::{EBP, ESP, SS};
    let mut mc = Machine::new();
    mc.cpu.segs[SS].attr &= !attr::DB;
    mc.cpu.regs[ESP] = 0x2_8000;
    mc.cpu.regs[EBP] = 0x1234_5678;
    mc.run(&[0xc8, 8, 0, 1]).unwrap();
    assert_eq!((mc.cpu.regs[EBP], mc.cpu.regs[ESP]), (0x2_7ffc, 0x2_7ff0));
    assert_eq!((mc.get_u32(0x7ffc), mc.get_u32(0x7ff8)), (0x1234_5678, 0x2_7ffc));
}

#[test]
fn step_cold_leaves_long_string_instructions_and_on_request_locked_ones_alone() {
    let run = |code: &[u8], ecx: u64, leave| {
        let mut mc = Machine::new();
        mc.put(0x1000, code);
        (mc.cpu.eip, mc.cpu.regs[1], mc.cpu.regs[7]) = (0x1000, ecx, 0x3000);
        let e = step_cold(&mut mc.cpu, &mut mc.ram, leave);
        (e, mc.cpu.eip, mc.cpu.regs[1])
    };
    let (stos, locked) = (&[0xf3, 0xaa][..], &[0xf0, 0xff, 0x07][..]); // rep stosb; lock inc dword [edi]
    assert_eq!(run(stos, 1000, Leave::Strings), (None, 0x1000, 1000));
    assert_eq!(run(stos, 8, Leave::Strings), (Some(Exit::Continue), 0x1002, 0));
    assert_eq!(run(locked, 0, Leave::Locked), (None, 0x1000, 0));
    assert_eq!(run(locked, 0, Leave::Strings), (Some(Exit::Continue), 0x1003, 0));
}
