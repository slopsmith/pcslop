//! Runs every translated instruction form of `coverage.rs` on random state in
//! the interpreter and in the JIT and compares all of what they leave behind.

use std::collections::BTreeMap;

use x86::cpu::DescriptorTable;
use x86::decode::{Insn, Rep, decode};

use super::coverage::{Mode, cpu_in, forms, modes, name};
use super::*;
use crate::translate::{SegKind, translatable};

/// Everything a case can reach: random data, then the tables and handlers.
const DATA: usize = 0x20000;
const HANDLERS: usize = 0x20000;
const IDT: usize = 0x21000;
const GDT: usize = 0x22000;
const TSS: usize = 0x23000;
const STATE_END: usize = 0x26000;
const CODE: usize = 0x40000;
const STRIDE: usize = 128;
const AT: usize = 48;
const HLT: u8 = 0xf4;

struct Machine {
    jit: Jit,
    mine: FlatBus,
    theirs: FlatBus,
    used: usize,
    broken: bool,
    _kicks: Box<dyn std::any::Any>,
}

struct Stop(std::sync::Arc<std::sync::atomic::AtomicBool>, Option<std::thread::JoinHandle<()>>);

impl Drop for Stop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
        let _ = self.1.take().unwrap().join();
    }
}

impl Machine {
    fn new(smp: bool, tier2: bool) -> Machine {
        let bus = || {
            let mut bus = bus_with(0, &[]);
            bus.ram.as_mut_slice()[CODE - 0x1000..].fill(HLT);
            bus
        };
        let (mine, theirs) = (bus(), bus());
        let vm = unsafe { SharedVm::new(theirs.ram.as_ptr(), RAM, 1 + smp as usize).unwrap() };
        let mut jit = Jit::for_cpu(vm.into(), 0).unwrap();
        jit.vm_fill = true;
        jit.tier2_eager = tier2;
        let kicker = jit.kicker();
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop = done.clone();
        let kicks = std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(std::time::Duration::from_millis(5));
                kicker.kick();
            }
        });
        Machine { jit, mine, theirs, used: 0, broken: false, _kicks: Box::new(Stop(done, Some(kicks))) }
    }
}

/// Tables that send every exception to a HLT whose address tells the vector.
fn tables(mem: &mut [u8], seg: Option<SegKind>) {
    mem[HANDLERS..HANDLERS + 0x100].fill(HLT);
    let gdt: [u64; 14] = [
        0,
        0x00cf_9b00_0000_ffff, // 08: flat code
        0x00cf_9300_0000_ffff, // 10: flat data
        0x0000_9b04_0000_ffff, // 18: 16-bit code
        0x0000_9300_1000_ffff, // 20: 16-bit data
        0x00cf_fb00_0000_ffff, // 28: flat user code
        0x00cf_f300_0000_ffff, // 30: flat user data
        0x0040_f300_2000_0fff, // 38: small user data
        0x0000_f700_3000_0fff, // 40: expand-down user data
        0x0000_f100_4000_ffff, // 48: read-only user data
        0x0000_fb00_4000_ffff, // 50: 16-bit user code
        0x0040_7300_0000_ffff, // 58: not present
        0x0000_8902_3000_0067, // 60: free TSS
        0x0040_ff00_0000_ffff, // 68: conforming code
    ];
    for (i, d) in gdt.iter().enumerate() {
        // Flat code does not check the limits and types of FS and GS.
        let data = d >> 43 & 3 == 2;
        let d = if seg.is_none() && data { d & !(0x400 << 32) | 0x00cf_0200_0000_ffff } else { *d };
        mem[GDT + 8 * i..GDT + 8 * i + 8].copy_from_slice(&d.to_le_bytes());
    }
    mem[TSS..TSS + 0x68].fill(0);
    mem[TSS + 4..TSS + 8].copy_from_slice(&0x25000u32.to_le_bytes());
    mem[TSS + 8] = 0x10;
    mem[TSS + 0x66] = 0x68;
    for v in 0..256 {
        let to = (HANDLERS + v) as u64;
        let gate = (to & 0xffff) | 0x08 << 16 | 0xee00 << 32 | (to >> 16) << 48;
        mem[IDT + 8 * v..IDT + 8 * v + 8].copy_from_slice(&gate.to_le_bytes());
        if seg == Some(SegKind::Real) {
            mem[4 * v..4 * v + 4].copy_from_slice(&((HANDLERS as u32 >> 4) << 16 | v as u32).to_le_bytes());
        }
    }
}

fn value(rng: &mut Rng) -> u32 {
    match rng.below(8) {
        0..=2 => rng.below(DATA as u32 - 0x100),
        3 => rng.below(64),
        4 => (rng.below(14) << 3) | rng.below(4),
        5 => sse_value(rng),
        6 => 0u32.wrapping_sub(0x100 + rng.below(300)),
        _ => rng.next(),
    }
}

fn x87_value(rng: &mut Rng) -> x86::fpu::F80 {
    use x86::fpu::F80;
    match rng.below(10) {
        0 => F80::from_f32_bits(sse_value(rng)),
        1 => F80::from_i64(value(rng) as i32 as i64),
        2 => F80::ZERO,
        3 => F80::from_f64(f64::from_bits(0x3ff0_0000_0000_0000 | u64::from(rng.next()) << 20)),
        4 => F80 { se: (rng.next() as u16) & 0x8000 | 0x3fff, mant: 1 << 63 | u64::from(rng.next()) << 32 | u64::from(rng.next()) },
        _ => F80::from_f64((rng.next() as i32 as f64) / f64::from(1 << rng.below(31))),
    }
}

/// Random registers and data for one case.
fn randomise(cpu: &mut Cpu, mem: &mut [u8], rng: &mut Rng) {
    for at in (0..DATA).step_by(4) {
        // Most of the data stays as it was, which is as random.
        if rng.below(8) == 0 {
            mem[at..at + 4].copy_from_slice(&value(rng).to_le_bytes());
        }
    }
    for at in (0..64).map(|_| rng.below(DATA as u32 / 8 - 1) as usize * 8).collect::<Vec<_>>() {
        let v = f64::from(sse_value(rng) as i32) / f64::from(1 + rng.below(9));
        mem[at..at + 8].copy_from_slice(&v.to_bits().to_le_bytes());
    }
    for r in 0..8 {
        cpu.regs[r] = value(rng) as u64;
    }
    for r in [3, 4, 5, 6, 7] {
        if rng.below(16) != 0 {
            cpu.regs[r] = 0x1000 + rng.below(0xe000) as u64;
            if rng.below(3) != 0 {
                cpu.regs[r] &= !15;
            }
        }
    }
    if rng.below(4) != 0 {
        cpu.regs[1] = (rng.below(40) | if rng.below(4) == 0 { rng.next() << 16 } else { 0 }) as u64;
    }
    // A push must not wrap around the address space, which flat code does not check.
    if cpu.regs[4] < 0x40 {
        cpu.regs[4] += 0x1000;
    }
    if !cpu.segs[SS].big() && rng.below(2) == 0 {
        cpu.regs[4] |= (rng.next() << 16) as u64;
    }
    let keep = cpu.eflags & (x86::cpu::flags::VM | x86::cpu::flags::IOPL);
    cpu.eflags = keep | x86::cpu::flags::FIXED1 | rng.next() & (x86::cpu::flags::ARITH | if rng.below(3) == 0 { x86::cpu::flags::DF } else { 0 });
    for x in &mut cpu.xmm {
        *x = (0..4).fold(0, |v, k| v | u128::from(if rng.below(4) == 0 { value(rng) } else { sse_value(rng) }) << (32 * k));
    }
    cpu.mxcsr = [0x1f80, 0x1f80, 0x1f80, 0x3f80, 0x5f80, 0x7f80, 0x9f80, 0x1fc0, 0x1fbf][rng.below(9) as usize];
    let f = &mut cpu.fpu;
    f.cw = [0x27f, 0x27f, 0x27f, 0x37f, 0x7f, 0x67f, 0xa7f, 0xe7f][rng.below(8) as usize];
    f.sw = (rng.below(8) << 11 | rng.next() & 0x4700) as u16;
    f.tags = [0xff, 0, 0x7f, 0xfe, rng.next() as u8][rng.below(5) as usize];
    for r in &mut f.regs {
        *r = x87_value(rng);
    }
}

fn differences(a: &Cpu, b: &Cpu) -> Vec<String> {
    let mut d = Vec::new();
    let mut check = |what: &str, a: String, b: String| {
        if a != b {
            d.push(format!("{what}: interpreter {a}, JIT {b}"));
        }
    };
    for r in 0..8 {
        check(["eax", "ecx", "edx", "ebx", "esp", "ebp", "esi", "edi"][r], format!("{:x}", a.regs[r]), format!("{:x}", b.regs[r]));
    }
    check("eip", format!("{:x}", a.eip), format!("{:x}", b.eip));
    check("eflags", format!("{:x}", a.eflags), format!("{:x}", b.eflags));
    for s in 0..6 {
        let f = |c: &Cpu| format!("{:x} {:x} {:x} {:x}", c.segs[s].selector, c.segs[s].base, c.segs[s].limit, c.segs[s].attr);
        check(["es", "cs", "ss", "ds", "fs", "gs"][s], f(a), f(b));
    }
    for i in 0..8 {
        check(&format!("fpr{i}"), format!("{:x?}", a.fpu.regs[i]), format!("{:x?}", b.fpu.regs[i]));
        check(&format!("xmm{i}"), format!("{:x}", a.xmm[i]), format!("{:x}", b.xmm[i]));
    }
    let f = |c: &Cpu| format!("{:x} {:x} {:x}", c.fpu.cw, c.fpu.sw, c.fpu.tags);
    check("x87 cw sw tags", f(a), f(b));
    // Translated code does not track DE.
    check("mxcsr", format!("{:x}", a.mxcsr & !2), format!("{:x}", b.mxcsr & !2));
    let sys = |c: &Cpu| format!("{:x} {:x} {:x} {:x?} {:x} {:x} {:x} {:x}", c.cr0, c.cr2, c.cr4, c.dr, c.gdtr.base, c.gdtr.limit, c.idtr.base, c.idtr.limit);
    check("system registers", sys(a), sys(b));
    check("tables", format!("{:x?} {:x?}", a.ldtr, a.tr), format!("{:x?} {:x?}", b.ldtr, b.tr));
    d
}

fn state(m: &Mode) -> Cpu {
    let mut cpu = cpu_in(m);
    cpu.gdtr = DescriptorTable { base: GDT as u64, limit: 14 * 8 - 1 };
    cpu.idtr = DescriptorTable { base: IDT as u64, limit: 0x7ff };
    cpu.tr = Segment { selector: 0x60, attr: attr::P | 0xb, base: TSS as u64, limit: 0x67 };
    match m.seg.map(|s| s.kind) {
        None => {
            for (s, base) in [(FS, 0x1230), (GS, 0x2300)] {
                cpu.segs[s].base = base;
            }
            let (code, data) = if m.user { (0x2b, 0x33) } else { (0x08, 0x10) };
            for (s, seg) in cpu.segs.iter_mut().enumerate() {
                seg.selector = if s == CS { code } else { data };
            }
        }
        Some(SegKind::Pm) => {
            for (s, seg) in cpu.segs.iter_mut().enumerate() {
                seg.selector = 0x33;
                seg.base = 0x800 * s as u64;
                seg.limit = 0xffff;
            }
        }
        Some(kind) => {
            for (s, seg) in cpu.segs.iter_mut().enumerate() {
                *seg = Segment { attr: seg.attr, ..Segment::real(0x80 * s as u16) };
            }
            if kind == SegKind::Real {
                cpu.idtr = DescriptorTable { base: 0, limit: 0x3ff };
            }
        }
    }
    cpu
}

fn untestable(insn: &Insn, chain: usize, tier2: bool) -> bool {
    // Clocks never read the same, and FXSAVE and STMXCSR store the DE flag of earlier code.
    // Tier 2 leaves out x87 flags FNSTSW stores and the result of `FADDP st0, st0` and the like.
    let x87 = matches!(insn.modrm, 0xe0) && insn.op == 0xdf || insn.op == 0xdd && insn.mem.is_some() && insn.reg() == 7 || insn.op == 0xde && insn.mem.is_none() && insn.rm() == 0;
    insn.op == 0x131 || chain > 1 && (insn.op == 0x1ae || tier2 && x87)
}

/// Whether the next instruction repeats too often to wait for.
fn repeats_long(cpu: &Cpu, bus: &FlatBus) -> bool {
    let at = cpu.segs[CS].base.wrapping_add(cpu.eip) as usize;
    let Some(code) = bus.ram.as_slice().get(at..at + 15) else { return false };
    let prefixes = code.iter().take_while(|b| matches!(b, 0x26 | 0x2e | 0x36 | 0x3e | 0x64..=0x67 | 0xf0 | 0xf2 | 0xf3)).count();
    cpu.regs[1] > 0x1_0000 && code[..prefixes].iter().any(|b| matches!(b, 0xf2 | 0xf3)) && matches!(code.get(prefixes), Some(0x6c..=0x6f | 0xa4..=0xa7 | 0xaa..=0xaf))
}

fn seed() -> u64 {
    std::env::var("PCSLOP_FORMS_SEED").ok().and_then(|s| s.parse().ok()).unwrap_or(0x86)
}

/// Runs `rounds` cases of each form `wanted` takes, or `chain` random ones in a row.
fn compare_forms(letters: &str, tier2: bool, chain: usize, wanted: impl Fn(&Insn) -> bool) {
    let _vm = VM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut rng = Rng(seed());
    let only = std::env::var("PCSLOP_FORMS_ONLY").ok();
    let mut failures: BTreeMap<(String, char), (usize, String)> = BTreeMap::new();
    let (mut ran, mut hollow) = (0, BTreeMap::<(String, char), (u32, u32)>::new());
    for m in modes().iter().filter(|m| letters.contains(m.letter)) {
        let code32 = m.seg.is_none_or(|s| !s.code16);
        let isa = x86::cpuid::Model::Core2.isa();
        let all: Vec<(Vec<u8>, Insn, bool)> = forms(!code32)
            .into_iter()
            .filter_map(|bytes| {
                let insn = decode::<()>(code32, |i| Ok(bytes.get(i as usize).copied().unwrap_or(0))).unwrap();
                let sempron = !isa.runs(x86::isa::needs(&insn));
                (!untestable(&insn, chain, tier2) && wanted(&insn) && translatable(&insn, 0x1000, m.user, m.smp, m.seg)).then_some((bytes, insn, sempron))
            })
            .filter(|(bytes, insn, _)| only.as_ref().is_none_or(|o| name(bytes, insn).0 == *o))
            .collect();
        let start = state(m);
        let mut vm: Option<Machine> = None;
        let mut template = vec![0u8; STATE_END];
        let (step, runs) = rounds().map_or((4, all.len() / 4), |n| (1, all.len() * n));
        for case in 0..runs / chain {
            let limit = if m.seg.is_none() { RAM } else { 0xa0000 };
            if vm.as_ref().is_none_or(|v| v.broken || CODE + (v.used + 2) * STRIDE > limit) {
                drop(vm.take());
                vm = Some(Machine::new(m.smp, tier2));
            }
            let vm = vm.as_mut().unwrap();
            let lin = CODE + vm.used * STRIDE + AT;
            vm.used += 1;
            let mut cpu = start.clone();
            let mut code = Vec::new();
            let mut names = Vec::new();
            let mut repeats = false;
            let mut x87 = false;
            for k in 0..chain {
                let (bytes, insn, sempron) = &all[if chain == 1 { case * step % all.len() } else { (rng.next() as usize + k) % all.len() }];
                if code.len() + 15 > STRIDE - AT - 8 {
                    break;
                }
                x87 |= matches!(insn.op, 0xd8..=0xdf);
                if tier2 && x87 && matches!(insn.op, 0x10f | 0x12a | 0x160..=0x17f | 0x1d0..=0x1ff) {
                    // MMX code shows what popped registers held, which tier 2 does not keep.
                    continue;
                }
                if *sempron {
                    cpu.model = x86::cpuid::Model::Sempron;
                }
                names.push(name(bytes, insn));
                repeats |= insn.rep != Rep::None;
                let mut one = bytes.clone();
                if insn.has_modrm {
                    let at = one.len() - 1;
                    one.truncate(if insn.op == 0x10f { at + 1 } else { at });
                }
                // Bytes for the displacement and the immediate.
                let from = one.len() - (insn.op == 0x10f) as usize;
                if insn.op != 0x10f {
                    one.extend((0..8).map(|_| rng.next() as u8));
                }
                let branch = matches!(insn.op, 0x70..=0x7f | 0xe0..=0xe3 | 0xe8 | 0xe9 | 0xeb | 0x180..=0x18f);
                if branch {
                    let rel = rng.below(80) as i32 - 40;
                    one[from..from + 4].copy_from_slice(&rel.to_le_bytes());
                }
                let len = decode::<()>(code32, |i| Ok(one.get(i as usize).copied().unwrap_or(0))).unwrap().len as usize;
                one.truncate(len);
                code.extend(one);
            }
            if m.seg.is_some() {
                let ip = 0x100 + (lin - CODE) % 0x2000;
                cpu.segs[CS].base = (lin - ip) as u64;
                if m.seg.is_some_and(|s| s.kind != SegKind::Pm) {
                    cpu.segs[CS].selector = ((lin - ip) >> 4) as u16;
                }
                cpu.eip = ip as u64;
            } else {
                cpu.eip = lin as u64;
            }
            randomise(&mut cpu, &mut template, &mut rng);
            if repeats {
                cpu.regs[1] &= if rng.below(2) == 0 { 0x3f } else { 0xffff_003f };
                if code32 {
                    cpu.regs[1] &= 0x3f;
                }
            }
            tables(&mut template, m.seg.map(|s| s.kind));
            for bus in [&mut vm.mine, &mut vm.theirs] {
                let mem = bus.ram.as_mut_slice();
                mem[..STATE_END].copy_from_slice(&template);
                mem[lin - AT..lin - AT + STRIDE].fill(HLT);
                mem[lin..lin + code.len()].copy_from_slice(&code);
                bus.a20 = true;
            }
            let before = cpu.clone();
            let (mut a, mut b) = (cpu.clone(), cpu);
            let mut steps = 0;
            let mut wild = false;
            while !a.halted && steps < 400 && !repeats_long(&a, &vm.mine) && interp::step(&mut a, &mut vm.mine) == interp::Exit::Continue {
                steps += 1;
                wild |= (a.segs[CS].base.wrapping_add(a.eip) as usize) < HANDLERS;
            }
            if !a.halted {
                continue;
            }
            if wild && chain > 1 {
                // The random data can hold what `untestable` leaves out.
                vm.broken = true;
                continue;
            }
            if wild {
                // It ran the random data, which changed since the JIT last saw it.
                let pages = 0..STATE_END as u32 >> 12;
                if m.smp {
                    pages.for_each(|p| vm.jit.shared().code_written(p));
                } else {
                    vm.theirs.written_code.extend(pages);
                }
            }
            let exits = vm.jit.stats.interp_exits;
            let mut kicked = 0;
            for _ in 0..2000 {
                if b.halted || kicked == 4 {
                    break;
                }
                let began = std::time::Instant::now();
                if !supported(&b) {
                    interp::step(&mut b, &mut vm.theirs);
                } else {
                    vm.jit.run(&mut b, &mut vm.theirs).unwrap();
                }
                kicked += (began.elapsed().as_millis() > 3) as u32;
            }
            ran += 1;
            let sp = if a.segs[SS].big() { a.regs[4] } else { a.regs[4] & 0xffff } as usize;
            let frame = sp % (RAM - 8);
            let other_fault = sp > RAM - 8 || vm.mine.ram.as_slice()[frame..][..8] != vm.theirs.ram.as_slice()[frame..][..8];
            // A fault in the middle of a block may leave stale flags, see `flags.rs`.
            let handler = (a.segs[CS].base.wrapping_add(a.eip) as usize).wrapping_sub(1);
            if (chain > 1 || steps > 2) && (HANDLERS..HANDLERS + 0x100).contains(&handler) {
                b.eflags = b.eflags & !x86::cpu::flags::ARITH | a.eflags & x86::cpu::flags::ARITH;
                let sp = if a.segs[SS].big() { a.regs[4] } else { a.regs[4] & 0xffff };
                let frame = a.segs[SS].base.wrapping_add(sp) as usize;
                if frame < STATE_END - 16 && a.regs[4] == b.regs[4] {
                    for at in [2, 4, 8, 12] {
                        // The arithmetic flags of a word that differs in nothing else.
                        let word = |bus: &FlatBus| u32::from_le_bytes(bus.ram.as_slice()[frame + at..frame + at + 4].try_into().unwrap());
                        let (x, y) = (word(&vm.mine), word(&vm.theirs));
                        if (x ^ y) & !x86::cpu::flags::ARITH == 0 {
                            vm.theirs.ram.as_mut_slice()[frame + at..frame + at + 4].copy_from_slice(&x.to_le_bytes());
                        }
                    }
                }
            }
            if tier2 {
                // Tier 2 does not track the x87 exception flags and C1, the payload of a NaN it
                // rounds to single, nor what a popped register holds, which an MMX instruction shows.
                let mmx = chain > 1 && a.fpu.tags == 0xff && a.fpu.sw & 0x3800 == 0;
                let nan = |f: &x86::fpu::F80| f.se & 0x7fff == 0x7fff && f.mant << 1 != 0;
                b.fpu.sw = b.fpu.sw & !0x23f | a.fpu.sw & 0x23f;
                for i in 0..8 {
                    // Results below the normal doubles have no more precision than a double.
                    let tiny = (1..0x3c01).contains(&(a.fpu.regs[i].se & 0x7fff)) && b.fpu.regs[i].se & 0x7fff < 0x3c01;
                    if mmx || tiny || a.fpu.tags >> i & 1 == 0 || nan(&a.fpu.regs[i]) && nan(&b.fpu.regs[i]) {
                        b.fpu.regs[i] = a.fpu.regs[i];
                    }
                }
            }
            let mut d = differences(&a, &b);
            let (ma, mb) = (vm.mine.ram.as_slice(), vm.theirs.ram.as_slice());
            if ma[..STATE_END] != mb[..STATE_END] {
                let at = (0..STATE_END).find(|&i| ma[i] != mb[i]).unwrap();
                d.push(format!("memory at {at:x}: interpreter {:02x?}, JIT {:02x?}", &ma[at..at + 16], &mb[at..at + 16]));
            }
            if !b.halted {
                d.push("the JIT did not reach the HLT".into());
            }
            // Flat code does not check that an access ends below 4 GiB or that FS and GS are not null,
            // or that CS is not written to.
            if m.seg.is_none() && (chain > 1 || steps > 2) && matches!(handler.wrapping_sub(HANDLERS), 12 | 13) && (!b.halted || a.eip != b.eip || other_fault) {
                d.clear();
                vm.broken = true;
            }
            let key = (names.iter().map(|(a, b)| format!("{a} {b}")).collect::<Vec<_>>().join("; "), m.letter);
            if chain == 1 {
                let h = hollow.entry(key.clone()).or_default();
                h.0 += 1;
                h.1 += (vm.jit.stats.interp_exits - exits > 1) as u32;
            }
            if !d.is_empty() {
                let hex: String = code.iter().map(|b| format!("{b:02x} ")).collect();
                let text = format!(
                    "code {hex}\n    regs {:x?} eflags {:x} cw {:x} sw {:x} tags {:x} mxcsr {:x}\n    {}",
                    before.regs, before.eflags, before.fpu.cw, before.fpu.sw, before.fpu.tags, before.mxcsr,
                    d.join("\n    ")
                );
                failures.entry(key).or_insert((0, text)).0 += 1;
                vm.broken = true;
            }
        }
    }
    if std::env::var_os("PCSLOP_FORMS_HOLLOW").is_some() {
        for ((form, mode), (n, _)) in hollow.iter().filter(|(_, (n, left))| n == left) {
            println!("always leaves the VM ({n} cases): {mode} {form}");
        }
    }
    println!("{ran} cases ran");
    assert!(ran > 0 || only.is_some(), "no case ran");
    if !failures.is_empty() {
        let list: Vec<String> = failures.iter().take(40).map(|((form, mode), (n, text))| format!("{mode} {form} ({n} times): {text}")).collect();
        panic!("{} forms differ from the interpreter:\n{}", failures.len(), list.join("\n"));
    }
}

/// How often each form runs, or None for once every fourth of them.
fn rounds() -> Option<usize> {
    std::env::var("PCSLOP_FORMS_ROUNDS").ok().and_then(|s| s.parse().ok())
}

#[test]
fn every_translated_form_matches_the_interpreter_in_flat_code() {
    compare_forms("ku", false, 1, |_| true);
}

#[test]
fn every_translated_form_matches_the_interpreter_in_segmented_code() {
    compare_forms("rvpw", false, 1, |_| true);
}

#[test]
fn every_translated_form_matches_the_interpreter_with_several_cpus() {
    compare_forms("s", false, 1, |_| true);
}

#[test]
fn every_translated_form_matches_the_interpreter_in_tier_2() {
    compare_forms("ku", true, 1, |_| true);
}

#[test]
fn random_forms_in_a_row_match_the_interpreter() {
    compare_forms("kurvpw", false, 6, |_| true);
}

#[test]
fn random_forms_in_a_row_match_the_interpreter_in_tier_2() {
    compare_forms("ku", true, 6, |_| true);
}
