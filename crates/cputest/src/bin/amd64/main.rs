//! Compares the interpreter in long mode with QEMU, instruction by instruction.
//!
//! `amd64 build HARNESS IMAGE [--seed N] [--count N] [--only KIND]` writes a
//! multiboot image of the assembled harness and random test cases.
//! `amd64 check IMAGE RAM [-v N]` runs it and compares the results with those
//! in RAM, the memory of a QEMU that ran it. `scripts/amd64-test` does both.
//! `amd64 jit IMAGE [--cpus N] [-v N]` compares the JIT with the interpreter instead.

mod generate;
mod layout;

use std::collections::BTreeMap;
use std::sync::Arc;

use hvf::GuestMemory;
use jit::{Jit, RunExit, SharedVm, supported};
use layout::{result, *};
use x86::bus::Bus;
use x86::cpu::flags::*;
use x86::cpu::{Cpu, Segment, attr};
use x86::cpuid::Model;
use x86::decode::{CodeSize, Insn, Rep, decode_as};
use x86::interp::{Exit, step};

struct Ram {
    mem: GuestMemory,
    done: bool,
    tpr: u8,
}

impl Bus for Ram {
    fn read8(&mut self, addr: u32) -> u8 {
        self.mem.as_slice().get(addr as usize).copied().unwrap_or(0)
    }

    fn write8(&mut self, addr: u32, value: u8) {
        if let Some(b) = self.mem.as_mut_slice().get_mut(addr as usize) {
            *b = value;
        }
    }

    fn code_bytes(&mut self, addr: u32) -> Option<u128> {
        let b = self.mem.as_slice().get(addr as usize..addr as usize + 16)?;
        Some(u128::from_le_bytes(b.try_into().unwrap()))
    }

    fn io_read(&mut self, _port: u16, size: u8) -> u32 {
        u32::MAX >> (32 - 8 * size as u32)
    }

    fn io_write(&mut self, port: u16, _size: u8, _value: u32) {
        self.done |= port == DONE_PORT;
    }

    fn apic_tpr(&self) -> u8 {
        self.tpr
    }

    fn set_apic_tpr(&mut self, tpr: u8) {
        self.tpr = tpr;
    }
}

fn read(path: &str) -> Vec<u8> {
    std::fs::read(path).unwrap_or_else(|e| panic!("{path}: {e}"))
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

fn build(harness: &str, image: &str, seed: u64, count: usize, only: Option<&str>) {
    assert!(count <= MAX_CASES, "at most {MAX_CASES} cases");
    let mut out = read(harness);
    assert_eq!(out.len(), HARNESS_SIZE);
    out[COUNT - LOAD..].copy_from_slice(&(count as u32).to_le_bytes());
    out.resize(CASES - LOAD, 0);
    let mut rng = generate::Rng(seed);
    for _ in 0..count {
        out.extend(generate::case(&mut rng, only).bytes());
    }
    std::fs::write(image, out).unwrap_or_else(|e| panic!("{image}: {e}"));
}

/// The machine as a multiboot loader leaves it.
fn machine(image: &[u8]) -> (Cpu, Ram) {
    let mut bus = Ram { mem: GuestMemory::new(RAM_SIZE).expect("memory"), done: false, tpr: 0 };
    bus.mem.as_mut_slice()[LOAD..LOAD + image.len()].copy_from_slice(image);
    let mut cpu = Cpu::new();
    cpu.model = Model::Athlon64;
    cpu.cr0 = 0x11;
    cpu.eflags = 2;
    let flat = attr::P | attr::S | attr::RW | attr::ACCESSED | attr::DB | attr::G;
    cpu.segs = [Segment { selector: 0x10, attr: flat, base: 0, limit: u32::MAX }; 6];
    cpu.segs[1] = Segment { selector: 8, attr: flat | attr::CODE, base: 0, limit: u32::MAX };
    cpu.eip = u32::from_le_bytes(image[28..32].try_into().unwrap()) as u64;
    (cpu, bus)
}

fn run(image: &[u8]) -> GuestMemory {
    let (mut cpu, mut bus) = machine(image);
    while !bus.done {
        match step(&mut cpu, &mut bus) {
            Exit::Continue => {}
            e => panic!("stopped at {:#x} with {e:?} in case {}", cpu.eip, bus_case(&bus)),
        }
    }
    bus.mem
}

/// With more than one CPU the others stay idle; the translator then has other code for LOCK.
fn run_jit(image: &[u8], cpus: usize) -> GuestMemory {
    let (mut cpu, mut bus) = machine(image);
    let vm = unsafe { SharedVm::new(bus.mem.as_ptr(), RAM_SIZE, cpus) }.expect("a VM");
    let mut jit = Jit::for_cpu(Arc::new(vm), 0).expect("a vCPU");
    jit.interp_runs = false;
    jit.warmup = Some(1);
    while !bus.done {
        let exit = if supported(&cpu) {
            match jit.run(&mut cpu, &mut bus).expect("running the vCPU") {
                RunExit::Interp(e) => e,
                RunExit::Kicked => Exit::Continue,
            }
        } else {
            step(&mut cpu, &mut bus)
        };
        if exit != Exit::Continue {
            panic!("stopped at {:#x} with {exit:?} in case {}", cpu.eip, bus_case(&bus));
        }
    }
    println!("{:?}", jit.stats);
    bus.mem
}

fn bus_case(bus: &Ram) -> usize {
    let left = u32::from_le_bytes(bus.mem.as_slice()[COUNT..COUNT + 4].try_into().unwrap());
    (0..MAX_CASES).take_while(|i| u64_at(bus.mem.as_slice(), RESULTS + i * RESULT_SIZE + result::RIP) != 0).count() + (left == u32::MAX) as usize
}

fn decode(case: &[u8]) -> Option<Insn> {
    let size = match u64_at(case, case::FRAME + 8) as u16 {
        selector::USER_CODE32 => CodeSize::Bits32,
        selector::USER_CODE16 => CodeSize::Bits16,
        _ => CodeSize::Bits64,
    };
    decode_as::<()>(size, |i| case.get(case::CODE + i as usize).copied().ok_or(())).ok()
}

/// Arithmetic flags that the manuals leave undefined for an instruction.
fn undefined_flags(i: &Insn) -> u32 {
    let group = i.modrm >> 3 & 7;
    match (i.op, group) {
        (0x1a3 | 0x1ab | 0x1b3 | 0x1bb | 0x1ba, _) => OF | SF | ZF | AF | PF,
        (0x1af | 0x69 | 0x6b, _) | (0xf6 | 0xf7, 4 | 5) => SF | ZF | AF | PF,
        (0xf6 | 0xf7, 6 | 7) => ARITH,
        (0x1bc | 0x1bd, _) => CF | OF | SF | AF | PF,
        (0x1a4 | 0x1a5 | 0x1ac | 0x1ad, _) => OF | AF,
        (0xc0 | 0xc1 | 0xd0..=0xd3, 4..=7) => OF | AF | CF,
        (0xc0 | 0xc1 | 0xd0..=0xd3, _) => OF | AF,
        (0x08..=0x0d | 0x20..=0x25 | 0x30..=0x35 | 0x84 | 0x85 | 0xa8 | 0xa9, _) => AF,
        (0x80..=0x83, 1 | 4 | 6) => AF,
        (0x27 | 0x2f, _) => OF,
        (0x37 | 0x3f, _) => OF | SF | ZF | PF,
        (0xd4 | 0xd5, _) => OF | AF | CF,
        // QEMU forgets the arithmetic flags in SYSCALL.
        (0x105, _) => ARITH,
        _ => 0,
    }
}

/// Why the two may differ over this instruction, if they may.
fn excused(i: Option<&Insn>) -> bool {
    let Some(i) = i else { return false };
    let group = i.modrm >> 3 & 7;
    match i.op {
        // Approximations: RSQRTPS, RCPPS, 3DNow!
        0x152 | 0x153 | 0x10f => true,
        // RDTSC, RDPMC, CPUID
        0x131 | 0x133 | 0x1a2 => true,
        // The upper bits of BSF and BSR for a zero source, and BSWAP of 16 bits
        0x1c8..=0x1cf => !i.op32 && !i.op64,
        // SHLD and SHRD by more than 16 bits
        0x1a4 | 0x1a5 | 0x1ac | 0x1ad => !i.op32 && !i.op64,
        // x87
        0xd8..=0xdf => i.mem.is_none() || group > 1,
        _ => false,
    }
}

fn is_canonical(v: u64) -> bool {
    (v << 16) as i64 >> 16 == v as i64
}

fn near_branch(i: &Insn) -> bool {
    let group = i.modrm >> 3 & 7;
    matches!((i.op, group), (0x70..=0x7f | 0x180..=0x18f | 0xe0..=0xe3 | 0xe8 | 0xe9 | 0xeb | 0xc2 | 0xc3, _) | (0xff, 2 | 4))
}

/// Whether QEMU, and not we, strays from AMD's manual here, or the manual leaves it open.
fn qemu_differs(case: &[u8], got: &[u8], want: &[u8], i: &Insn) -> bool {
    const UD: u64 = 6;
    const NP: u64 = 11;
    const SS: u64 = 12;
    const GP: u64 = 13;
    const PF: u64 = 14;
    let group = i.modrm >> 3 & 7;
    let register = i.modrm >= 0xc0;
    let vectors = (u64_at(got, result::VECTOR), u64_at(want, result::VECTOR));
    let prefixes = &case[case::CODE..case::CODE + i.len as usize];
    let prefix = |b: u8| prefixes.iter().take_while(|&&p| matches!(p, 0x26 | 0x2e | 0x36 | 0x3e | 0x64..=0x67 | 0xf0 | 0xf2 | 0xf3)).any(|&p| p == b);
    // A new RIP that is not canonical, or beyond the limit, faults before RIP changes.
    let far_return = matches!(i.op, 0xcf | 0xca | 0xcb);
    let (rip, cs) = (u64_at(want, result::RIP), u64_at(want, 152) as u16);
    if (near_branch(i) || far_return) && vectors.0 == GP && !is_canonical(rip) {
        return true;
    }
    let limit = match cs {
        selector::USER_CODE32 | 0x40 => 0xffff_ffff,
        selector::USER_CODE16 => 0xffff,
        _ => !0,
    };
    if far_return && vectors.0 == GP && rip > limit {
        return true;
    }
    // A code segment with both L and D set is not valid; QEMU does not mind.
    if (far_return || i.op == 0xff) && vectors.0 == GP && u64_at(got, result::VECTOR + 8) == 0x98 {
        return true;
    }
    // Whether the offset or the selectors of a far transfer come first
    if (far_return || i.op == 0xff) && vectors.0 == GP && matches!(vectors.1, GP | NP | SS) && u64_at(got, result::VECTOR + 8) == 0 {
        return true;
    }
    // Data that starts in the last bytes of the address space's lower half, or of the 4 GiB, and goes on beyond them
    let cr2 = u64_at(want, result::CR2);
    if matches!(vectors, (GP | SS, PF)) && (cr2.wrapping_add(16) >> 47 == 1 || cr2 >> 4 == 0xfff_ffff) {
        return true;
    }
    // Operands that have to be aligned fault for that first; QEMU also misses it for CVTPD2PI.
    if vectors.0 == GP && matches!(i.op, 0x110..=0x17f | 0x1c2..=0x1c6 | 0x1d0..=0x1ff) && (vectors.1 == PF && cr2 & 15 != 0 || matches!(i.op, 0x12c | 0x12d)) {
        return true;
    }
    match i.op {
        // Near branches with a 66 prefix truncate RIP to 16 bits; QEMU follows Intel, which ignores the prefix.
        _ if i.code64 && near_branch(i) && i.opsize_prefix && i.rex & 8 == 0 => true,
        // Which comes first for a control or debug register that does not exist: the check of the CPL or of its number
        0x120..=0x123 if vectors == (GP, UD) => true,
        // A stack segment as the base makes it a stack fault, and the ignored prefixes do not change that.
        _ if vectors == (SS, GP) => true,
        // A stack segment that is not present is a stack fault, too.
        0xcf | 0xca | 0xcb if vectors == (SS, NP) => true,
        // QEMU lets code segments be written.
        _ if !i.code64 && prefix(0x2e) && vectors.0 == GP => true,
        // Nor does it check limits at the end of the 4 GiB, or wrap MASKMOVDQU around there.
        _ if !i.code64 && (prefix(0x64) || prefix(0x65)) && vectors.0 == GP => true,
        0x1f7 if !i.addr64 && cr2 >> 32 != 0 => true,
        // ARPL writes only what changes.
        0x63 if !i.code64 && vectors.1 == PF => true,
        // FS and GS bases that are not canonical, and CR8 beyond 15
        0x130 | 0x122 => vectors.0 == GP,
        // WBINVD and INVD belong to the kernel.
        0x108 | 0x109 => vectors.0 == GP,
        // An SS of 1 to 3 needs a matching CPL; so does a null SS for compatibility mode.
        0x8e | 0x1b2 | 0xcf | 0xca | 0xcb if vectors.0 == GP && (u64_at(want, 176) & !3 == 0 || cs == 0x40) => true,
        // Far pointers have a 32-bit offset at most.
        0xff if i.op64 && matches!(group, 3 | 5) => true,
        0x1b2 | 0x1b4 | 0x1b5 if i.op64 => true,
        // CMPXCHG8B ignores such prefixes.
        0x1c7 if i.opsize_prefix || i.rep != Rep::None => true,
        // The gate with an offset that is not canonical
        0xcd => vectors.0 == GP && !is_canonical(rip),
        // QEMU extends the sign of the immediate.
        0xc2 | 0xca | 0xc8 => i.imm & 0x8000 != 0,
        0xd4 => i.imm & 0x80 != 0,
        // QEMU gives CS the RPL of a conforming segment instead of the CPL.
        0xff if group == 3 && cs == 0x50 => true,
        // The shifts by a count in memory, which QEMU does not always read
        0x1d1..=0x1d3 | 0x1e1 | 0x1e2 | 0x1f1..=0x1f3 if !register && matches!(vectors.0, GP | PF) => true,
        // EMMS with a prefix, and SYSENTER, which AMD's long mode does not have
        0x177 | 0x134 | 0x135 if vectors.0 == UD => true,
        // LDMXCSR and the others next to it with a prefix, and FEMMS, which QEMU lacks
        0x1ae if i.opsize_prefix || i.rep != Rep::None => true,
        // CLFLUSH can fault.
        0x1ae if group == 7 && matches!(vectors.0, GP | PF) => true,
        0x10e => true,
        // The destination for a source of zero
        0x1bc | 0x1bd if !i.op64 && u64_at(want, result::RFLAGS) & ZF as u64 != 0 => true,
        // MOVNTQ, MOVNTDQ and the halves with a 66 prefix only go to memory.
        0x112 | 0x113 | 0x116 | 0x117 | 0x1e7 | 0x12b if register && vectors.0 == UD => true,
        // Which of the two operands faults first
        0xa6 | 0xa7 => matches!(vectors.0, GP | PF) && matches!(vectors.1, GP | PF),
        _ => false,
    }
}

/// The names and values that differ.
fn compare(case: &[u8], got: &[u8], want: &[u8], insn: Option<&Insn>) -> Vec<String> {
    let mut out = Vec::new();
    if insn.is_some_and(|i| qemu_differs(case, got, want, i)) {
        return out;
    }
    let undefined = insn.map_or(0, undefined_flags);
    let is = |ops: &[u16]| insn.is_some_and(|i| ops.contains(&i.op));
    for (at, name) in result::NAMES {
        let (g, w) = (u64_at(got, at), u64_at(want, at));
        let x87 = insn.is_some_and(|i| i.op >> 3 == 0x1b);
        let vector = u64_at(want, result::VECTOR);
        let mut mask = match name {
            // QEMU lets SYSRET load VM, and IRET and SYSRET not VIF and VIP.
            "rflags" if is(&[0x107, 0xcf]) => !((VIF | VIP | VM) as u64),
            "rflags" => !(undefined as u64),
            "mxcsr" => 0xffff_ffff,
            // CVTPI2PS from memory and faults, for which QEMU switches to MMX, and the exceptions of x87 stores that fault
            "fcw fsw ftw fop" if is(&[0x12a]) || vector != 3 => 0xffff,
            // The stack fault flag, which QEMU lacks
            "fcw fsw ftw fop" if x87 => 0xff_ffbf_ffff,
            // Without the last opcode
            "fcw fsw ftw fop" => 0xff_ffff_ffff,
            // A null selector leaves the base alone on AMD's CPUs.
            "fs base" | "gs base" if w == 0 && is(&[0x8e, 0x1a1, 0x1a9, 0x1b4, 0x1b5]) => 0,
            // Not defined by the manuals: the bits of the limit
            _ if name.starts_with('r') && name != "rip" && is(&[0x102]) => !0xf_0000,
            // Instructions that read and write memory check for the write first; QEMU reads first.
            "error" if vector == 14 && g & 2 != 0 => !2,
            _ => !0,
        };
        // The upper halves are not defined after compatibility mode.
        if at < 64 && insn.is_some_and(|i| !i.code64) {
            mask &= 0xffff_ffff;
        }
        if (g ^ w) & mask != 0 {
            out.push(format!("{name}: {g:x}, QEMU {w:x}"));
        }
    }
    for i in 0..16 {
        let at = result::XMM + 16 * i;
        let v = |b: &[u8]| u128::from_le_bytes(b[at..at + 16].try_into().unwrap());
        // Of two NaNs the first operand wins; QEMU picks the second at times.
        let nans = |b: &[u8]| {
            let same = |shift: u32, mask: u128| (v(got) ^ v(want)) >> shift & mask == 0;
            let single = |l: u32| same(32 * l, u32::MAX as u128) || f32::from_bits((v(b) >> (32 * l)) as u32).is_nan();
            let double = |l: u32| same(64 * l, u64::MAX as u128) || f64::from_bits((v(b) >> (64 * l)) as u64).is_nan();
            (0..4).all(single) || (0..2).all(double)
        };
        if v(got) != v(want) && !(is(&[0x158, 0x159, 0x15c, 0x15e]) && nans(got) && nans(want)) {
            out.push(format!("xmm{i}: {:032x}, QEMU {:032x}, before {:032x}", v(got), v(want), {
                let at = case::FX + 160 + 16 * i;
                u128::from_le_bytes(case[at..at + 16].try_into().unwrap())
            }));
        }
    }
    for i in 0..8 {
        let at = result::FX + 32 + 16 * i;
        // QEMU leaves the exponent alone in MOVDQ2Q.
        let len = if insn.is_some_and(|i| i.op == 0x1d6) { 8 } else { 10 };
        if got[at..at + len] != want[at..at + len] {
            out.push(format!("st{i}: {:02x?}, QEMU {:02x?}", &got[at..at + 10], &want[at..at + 10]));
        }
    }
    for (at, name) in [(result::DATA, "data"), (result::STACK, "stack")] {
        for i in 0..16 {
            let (g, w) = (u64_at(got, at + 8 * i), u64_at(want, at + 8 * i));
            // A stack frame holds flags, too.
            if g != w && !(undefined != 0 && name == "stack" && (g ^ w) & !(undefined as u64) == 0) {
                out.push(format!("{name}+{:#x}: {g:x}, QEMU {w:x}", 8 * i));
            }
        }
    }
    out
}

fn check(image: &str, ram: &str, verbose: usize) -> bool {
    let image = read(image);
    let want = read(ram);
    let got = run(&image);
    let got = got.as_slice();
    let count = u32::from_le_bytes(image[COUNT - LOAD..COUNT - LOAD + 4].try_into().unwrap()) as usize;
    let mut failures: BTreeMap<u16, (usize, usize)> = BTreeMap::new();
    let (mut failed, mut excused_cases) = (0, 0);
    for n in 0..count {
        let case = &image[CASES - LOAD + n * CASE_SIZE..][..CASE_SIZE];
        let at = RESULTS + n * RESULT_SIZE;
        let insn = decode(case);
        if excused(insn.as_ref()) {
            excused_cases += 1;
            continue;
        }
        let differences = compare(case, &got[at..at + RESULT_SIZE], &want[at..at + RESULT_SIZE], insn.as_ref());
        let seen = failures.entry(insn.map_or(0xffff, |i| i.op)).or_default();
        seen.1 += 1;
        if differences.is_empty() {
            continue;
        }
        failed += 1;
        seen.0 += 1;
        if seen.0 <= verbose {
            let code: Vec<String> = case[case::CODE..case::CODE + insn.map_or(15, |i| i.len as usize)].iter().map(|b| format!("{b:02x}")).collect();
            let cs = u64_at(case, case::FRAME + 8);
            println!("case {n}: {} (cs {cs:x}, op {:x})", code.join(" "), insn.map_or(0xffff, |i| i.op));
            let regs: Vec<String> = (0..16).map(|r| format!("{:x}", u64_at(case, 8 * r))).collect();
            println!("  before: {} flags {:x}", regs.join(" "), u64_at(case, case::FRAME + 16));
            println!("  vector {:x} error {:x}", u64_at(&want[at..], result::VECTOR), u64_at(&want[at..], result::VECTOR + 8));
            for d in differences {
                println!("  {d}");
            }
        }
    }
    for (op, (bad, all)) in failures.iter().filter(|(_, v)| v.0 != 0) {
        println!("FAIL {op:03x}: {bad} of {all}");
    }
    println!("{} of {} cases agree, {excused_cases} left out", count - excused_cases - failed, count - excused_cases);
    failed == 0
}

/// Whether the JIT may differ here: it knows no denormal operand exception for
/// SQRTPS and the conversions, and at a fault the arithmetic flags may be
/// those of an instruction that the handler's IRET restarts. The upper halves
/// of registers are not defined after compatibility mode.
fn jit_differs(at: usize, got: &[u8], want: &[u8], compat: bool) -> bool {
    let changed = u64_at(got, at) ^ u64_at(want, at);
    match at {
        result::RFLAGS => matches!(u64_at(want, result::VECTOR), 6 | 12..=14) && changed & !(ARITH as u64) == 0,
        0..64 => compat && changed as u32 == 0,
        MXCSR => changed == 2 && u64_at(want, at) & 2 != 0,
        _ => false,
    }
}

const MXCSR: usize = result::FX + 24;

/// Compares every byte of the results of the JIT with the interpreter's.
fn check_jit(image: &str, cpus: usize, verbose: usize) -> bool {
    let image = read(image);
    let (got, want) = std::thread::scope(|s| {
        let interpreter = s.spawn(|| run(&image));
        (run_jit(&image, cpus), interpreter.join().expect("the interpreter"))
    });
    let count = u32::from_le_bytes(image[COUNT - LOAD..COUNT - LOAD + 4].try_into().unwrap()) as usize;
    let mut failures: BTreeMap<u16, usize> = BTreeMap::new();
    for n in 0..count {
        let case = &image[CASES - LOAD + n * CASE_SIZE..][..CASE_SIZE];
        let at = RESULTS + n * RESULT_SIZE;
        let (got, want) = (&got.as_slice()[at..at + RESULT_SIZE], &want.as_slice()[at..at + RESULT_SIZE]);
        let compat = matches!(u64_at(case, case::FRAME + 8) as u16, selector::USER_CODE32 | selector::USER_CODE16);
        let differ: Vec<usize> = (0..RESULT_SIZE).step_by(8).filter(|&at| got[at..at + 8] != want[at..at + 8] && !jit_differs(at, got, want, compat)).collect();
        if differ.is_empty() {
            continue;
        }
        let op = decode(case).map_or(0xffff, |i| i.op);
        let seen = failures.entry(op).or_default();
        *seen += 1;
        if *seen > verbose {
            continue;
        }
        let code: Vec<String> = case[case::CODE..case::DATA].iter().map(|b| format!("{b:02x}")).collect();
        println!("case {n}: {} (cs {:x}, op {op:x})", code.join(" "), u64_at(case, case::FRAME + 8));
        let regs: Vec<String> = (0..16).map(|r| format!("{:x}", u64_at(case, 8 * r))).collect();
        println!("  before: {} flags {:x}", regs.join(" "), u64_at(case, case::FRAME + 16));
        for at in differ {
            let name = result::NAMES.iter().find(|n| n.0 == at).map_or_else(|| format!("+{at:#x}"), |n| n.1.to_string());
            println!("  {name}: {:x}, interpreter {:x}", u64_at(got, at), u64_at(want, at));
        }
    }
    for (op, bad) in &failures {
        println!("FAIL {op:03x}: {bad}");
    }
    println!("{} of {count} cases agree with the interpreter", count - failures.values().sum::<usize>());
    failures.is_empty()
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let option = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1));
    let number = |name: &str, default: u64| option(name).map_or(default, |v| v.parse().unwrap_or_else(|_| panic!("{name} takes a number")));
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["build", harness, image, ..] => {
            build(harness, image, number("--seed", 1), number("--count", 20_000) as usize, option("--only").map(String::as_str));
        }
        ["check", image, ram, ..] => {
            if !check(image, ram, number("-v", 1) as usize) {
                std::process::exit(1);
            }
        }
        ["jit", image, ..] => {
            if !check_jit(image, number("--cpus", 1) as usize, number("-v", 1) as usize) {
                std::process::exit(1);
            }
        }
        _ => {
            eprintln!("usage: amd64 build HARNESS IMAGE [--seed N] [--count N] [--only KIND] | amd64 check IMAGE RAM [-v N] | amd64 jit IMAGE [--cpus N] [-v N]");
            std::process::exit(2);
        }
    }
}
