//! Walks every instruction form the interpreter runs and lists those the
//! translator leaves to it. `coverage.txt` is the checked list; a run with
//! `PCSLOP_UPDATE_COVERAGE=1` rewrites it.

use std::collections::BTreeMap;
use std::fmt::Write;

use x86::cpu::flags;
use x86::cpuid::Model;
use x86::decode::{Insn, decode};
use x86::interp::vector;
use x86::isa::needs;

use super::*;
use crate::translate::{Seg, SegKind, tier2, translatable};

const LIST: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/coverage.txt");

pub(super) struct Mode {
    pub(super) letter: char,
    name: &'static str,
    pub(super) user: bool,
    pub(super) smp: bool,
    pub(super) seg: Option<Seg>,
    /// The mode whose privileges an instruction needs for its fault here to be the rule.
    privileged: Option<usize>,
}

pub(super) fn modes() -> Vec<Mode> {
    let flat = |letter, name, user, smp, privileged| Mode { letter, name, user, smp, seg: None, privileged };
    let seg = |letter, name, user, kind, code16, privileged| Mode {
        letter,
        name,
        user,
        smp: false,
        seg: Some(Seg { kind, code16, stack16: code16, cs_base: 0x1000 }),
        privileged,
    };
    vec![
        flat('k', "flat 32-bit, CPL 0", false, false, None),
        flat('u', "flat 32-bit, CPL 3", true, false, Some(0)),
        flat('s', "flat 32-bit, CPL 0, several CPUs", false, true, None),
        seg('r', "real mode", false, SegKind::Real, true, None),
        seg('v', "virtual-8086 mode", true, SegKind::V86, true, Some(3)),
        seg('p', "16-bit protected mode, CPL 3", true, SegKind::Pm, true, Some(0)),
        seg('w', "32-bit code with segment bases, CPL 3", true, SegKind::Pm, false, Some(0)),
    ]
}

pub(super) fn cpu_in(m: &Mode) -> Cpu {
    let mut cpu = flat_cpu(0, 0x8000);
    match m.seg {
        Some(Seg { kind: SegKind::Pm, code16, .. }) => {
            for s in &mut cpu.segs {
                s.base = 0x1000;
                if code16 {
                    s.attr &= !attr::DB;
                }
            }
        }
        Some(Seg { kind, .. }) => {
            cpu.segs = [Segment::real(0x100); 6];
            cpu.segs[CS].attr |= attr::CODE;
            if kind == SegKind::V86 {
                cpu.eflags |= flags::VM | 3 << 12;
            } else {
                cpu.cr0 &= !cr0::PE;
            }
        }
        None => cpu.eip = 0x1000,
    }
    if m.user {
        for s in &mut cpu.segs {
            s.selector |= 3;
            s.attr |= 3 << 5;
        }
    }
    cpu.cr4 |= x86::cpu::cr4::OSFXSR;
    cpu.regs[..8].copy_from_slice(&[1, 1, 0, 0x2000, 0x8000, 0x2300, 0x2100, 0x2200]);
    cpu
}

/// Every form: the bytes of each prefix, opcode and ModRM combination, with
/// operands that name EBX (BX) or a register.
pub(super) fn forms(code16: bool) -> Vec<Vec<u8>> {
    const PREFIXES: [&[u8]; 6] = [&[], &[0x66], &[0xf3], &[0xf2], &[0x66, 0xf3], &[0x66, 0xf2]];
    const EXTRA: [&[u8]; 6] = [&[], &[0x64], &[0x65], &[0x67], &[0x64, 0x67], &[0xf0]];
    let is_prefix = |b: u8| matches!(b, 0x26 | 0x2e | 0x36 | 0x3e | 0x64..=0x67 | 0xf0 | 0xf2 | 0xf3);
    let mut opcodes: Vec<Vec<u8>> = (0..=0xffu8).filter(|&b| b != 0x0f && !is_prefix(b)).map(|b| vec![b]).collect();
    opcodes.extend((0..=0xffu8).filter(|&b| b != 0x38 && b != 0x3a).map(|b| vec![0x0f, b]));
    opcodes.extend((0..=0xffu8).map(|b| vec![0x0f, 0x38, b]));
    opcodes.extend((0..=0xffu8).map(|b| vec![0x0f, 0x3a, b]));
    let mut out = Vec::new();
    for op in &opcodes {
        for extra in EXTRA {
            for prefix in PREFIXES {
                let start = [extra, prefix, op].concat();
                let with = |rest: &[u8]| {
                    let bytes = [&start[..], rest].concat();
                    decode::<()>(!code16, |i| Ok(bytes.get(i as usize).copied().unwrap_or(0))).unwrap()
                };
                let i = with(&[]);
                let addresses = |i: &Insn| i.mem.is_some() || matches!(i.op, 0xa0..=0xa7 | 0xaa..=0xaf | 0x6c..=0x6f | 0xd7 | 0xe0..=0xe3);
                if !i.has_modrm {
                    if extra.is_empty() || extra[0] != 0xf0 && addresses(&i) {
                        out.push(start);
                    }
                    continue;
                }
                let bx = if i.addr32 { 3 } else { 7 };
                let all_rm = matches!(i.op, 0xd8..=0xdf | 0x101);
                for reg in 0..8u8 {
                    let suffixes: &[u8] = match i.op {
                        0x10f => &[0x0c, 0x0d, 0x1c, 0x1d, 0x8a, 0x8e, 0x90, 0x94, 0x96, 0x97, 0x9a, 0x9e, 0xa0, 0xa4, 0xa6, 0xa7, 0xaa, 0xae, 0xb0, 0xb4, 0xb6, 0xb7, 0xbb, 0xbf],
                        _ => &[1],
                    };
                    for &imm in suffixes {
                        out.push([&start[..], &[reg << 3 | bx, imm]].concat());
                        if extra.is_empty() {
                            for rm in if all_rm { 0..8 } else { 1..2 } {
                                out.push([&start[..], &[0xc0 | reg << 3 | rm, imm]].concat());
                            }
                        }
                    }
                }
            }
        }
    }
    out
}

/// What names a form in the list: its bytes without the immediate, a register
/// operand as `/n r` and a memory operand as `/n m`.
pub(super) fn name(bytes: &[u8], i: &Insn) -> (String, String) {
    let len = bytes.len() - if i.has_modrm { 2 } else { 0 };
    let hex: Vec<String> = bytes[..len].iter().map(|b| format!("{b:02x}")).collect();
    let mut op = hex.join(" ");
    if !i.has_modrm {
        return (op, String::new());
    }
    if i.op == 0x10f {
        write!(op, " .. {:02x}", i.imm).unwrap();
    }
    let rm = match i.mem {
        Some(_) => "m".into(),
        None if matches!(i.op, 0xd8..=0xdf | 0x101) => format!("r{}", i.rm()),
        None => "r".into(),
    };
    (op, format!("/{} {rm}", i.reg()))
}

fn tier_2_takes(bytes: &[u8], user: bool) -> bool {
    let isa = Model::Core2.isa().or(Model::Sempron.isa());
    [0x7f, 0xff].into_iter().any(|full| {
        let mut byte = |a: u32| Some(bytes.get(a.wrapping_sub(0x1000) as usize).copied().unwrap_or(0x90));
        tier2::takes_first(0x1000, isa, &mut byte, user, Some((0x37f, full)))
    })
}

/// Why the translator leaves `insn` to the interpreter; None makes the test fail.
fn reason(insn: &Insn) -> Option<&'static str> {
    Some(match (insn.op, insn.reg()) {
        (0x6c..=0x6f | 0xe4..=0xe7 | 0xec..=0xef, _) => "port I/O: the devices are in the host",
        (0xf4, _) => "waits for an interrupt, in the host",
        (0xcc | 0xcd | 0xf1, _) => "interrupt through the IDT, which the host delivers",
        (0xd4, _) => "AAM by 0 raises #DE",
        (0x9a | 0xea | 0xca | 0xcb, _) | (0xff, 3 | 5) => "far transfer that can change the code's mode, base or CPL",
        (0xcf, _) => "IRET that can change the code's mode, base or CPL",
        (0x134 | 0x135, _) => "SYSENTER and SYSEXIT between segmented and flat code",
        (0x122, 0) | (0x101, 6) => "CR0 bits that change the mode, paging or FPU state",
        (0x122, 3 | 4) => "changes the shadow page tables",
        (0x101, 7) => "INVLPG in real mode, where nothing is mapped",
        (0x122, 2) | (0x121 | 0x123, 4 | 5) => "CR2 writes, DR4 and DR5: too rare",
        (0x100, 2 | 3) => "LTR, and LLDT that faults outside CPL 0",
        (0x101, 2 | 3) => "LGDT and LIDT: too rare outside firmware, and a mode change follows",
        (0x101, 1) => "MONITOR and MWAIT wait in the host",
        (0x130 | 0x132, _) => "model-specific registers are in the host",
        (0x1a2, _) => "CPUID: the tables are in the host",
        (0x1ab | 0x1b3 | 0x1bb, _) => "16-bit LOCK bit strings with several CPUs: too rare",
        (0xd9 | 0xdd, 4 | 6) => "x87 environment and state images: too rare and long",
        (0xdf, 4 | 6) => "FBLD and FBSTP: too rare",
        _ => return None,
    })
}

/// Joins forms that differ only in the ModRM reg field and leaves out the
/// field when all eight are alike.
fn ranges(forms: &[String]) -> String {
    let mut by_rm: BTreeMap<&str, Vec<u8>> = BTreeMap::new();
    for f in forms.iter().filter(|f| !f.is_empty()) {
        let (reg, rm) = f[1..].split_once(' ').unwrap();
        by_rm.entry(rm).or_default().push(reg.parse().unwrap());
    }
    let mut same: BTreeMap<Vec<u8>, Vec<&str>> = BTreeMap::new();
    for (rm, regs) in by_rm {
        same.entry(regs).or_default().push(rm);
    }
    let regs = |r: &[u8]| if r.len() == 8 { "/r".into() } else { format!("/{}", r.iter().map(|n| n.to_string()).collect::<String>()) };
    same.iter().map(|(r, rms)| format!("{} {}", regs(r), rms.join(","))).collect::<Vec<_>>().join("; ")
}

/// The modes each form is missing in, and why.
type Gaps = BTreeMap<(String, String), (String, &'static str)>;

/// Writes one line for the forms of an opcode that share their modes, with the
/// prefixes they come with in brackets and the reason after a `#`.
fn section(out: &mut String, gaps: Gaps) {
    let mut lines: BTreeMap<(String, (String, &str)), Vec<String>> = BTreeMap::new();
    for ((op, form), letters) in gaps {
        lines.entry((op, letters)).or_default().push(form);
    }
    let mut joined: BTreeMap<_, Vec<String>> = BTreeMap::new();
    for ((op, letters), forms) in lines {
        let bytes: Vec<&str> = op.split(' ').collect();
        let at = bytes.iter().position(|b| !matches!(*b, "64" | "65" | "66" | "67" | "f0" | "f2" | "f3")).unwrap();
        joined.entry((bytes[at..].join(" "), ranges(&forms), letters)).or_default().push(bytes[..at].join(" "));
    }
    for ((op, forms, (letters, why)), prefixes) in joined {
        let prefixes = if prefixes == [""] { String::new() } else { format!(" [{}]", prefixes.join(" | ")) };
        let why = if why.is_empty() { String::new() } else { format!("  # {why}") };
        writeln!(out, "{letters:8}{op} {forms}{prefixes}{why}").unwrap();
    }
}

#[test]
fn the_list_of_untranslated_instructions_is_up_to_date() {
    let modes = modes();
    let mut bus = bus_with(0x1000, &[]);
    let mut gaps = Gaps::new();
    let mut unexplained = Vec::new();
    let mut tier2_gaps = Gaps::new();
    let mut counts = vec![(0, 0); modes.len()];
    let mut tier2_count = (0, 0);
    let cpus: Vec<Cpu> = modes.iter().map(cpu_in).collect();
    for code16 in [false, true] {
        for bytes in forms(code16) {
            let insn = decode::<()>(!code16, |i| Ok(bytes.get(i as usize).copied().unwrap_or(0))).unwrap();
            let need = needs(&insn);
            let mut code = [0; 15];
            code[..bytes.len()].copy_from_slice(&bytes);
            let mut run = |mode: usize| {
                bus.ram.as_mut_slice()[0x1000..0x100f].copy_from_slice(&code);
                let mut cpu = cpus[mode].clone();
                if !cpu.model.isa().runs(need) {
                    cpu.model = Model::Sempron;
                }
                interp::raised_by(&mut cpu, &mut bus).map(|e| e.vector)
            };
            for (at, m) in modes.iter().enumerate() {
                if m.seg.is_some_and(|s| s.code16) != code16 {
                    continue;
                }
                let fault = run(at);
                if fault == Some(vector::UD) || fault == Some(vector::GP) && m.privileged.is_some_and(|p| run(p) != Some(vector::GP)) {
                    continue;
                }
                counts[at].0 += 1;
                let taken = translatable(&insn, if m.seg.is_some() { 0 } else { 0x1000 }, m.user, m.smp, m.seg);
                let key = name(&bytes, &insn);
                if !taken {
                    counts[at].1 += 1;
                    let why = reason(&insn).unwrap_or_else(|| {
                        unexplained.push(format!("{} {} {}", m.letter, key.0, key.1));
                        "?"
                    });
                    let gap = gaps.entry(key).or_default();
                    gap.0.push(m.letter);
                    gap.1 = why;
                } else if m.letter == 'k' {
                    tier2_count.0 += 1;
                    if !tier_2_takes(&bytes, false) {
                        tier2_count.1 += 1;
                        tier2_gaps.entry(key).or_default().0.push('k');
                    }
                }
            }
        }
    }
    assert!(unexplained.is_empty(), "translate these or give a reason for them: {unexplained:?}");
    let mut out = String::from(
        "# Instruction forms that the interpreter runs and the JIT leaves to it, written by\n\
         # PCSLOP_UPDATE_COVERAGE=1 cargo test -p jit untranslated_instructions\n\
         # Each line: the modes, the prefixes and opcode, and the ModRM reg fields with\n\
         # r for register and m for memory operands. Brackets hold the prefixes a form has\n\
         # there: 64 and 65 are FS and GS overrides, 67 the other address size, f0 LOCK.\n\
         # Tier 1's lines end with the reason, from `reason` in tests/coverage.rs.\n#\n",
    );
    for (m, (all, left)) in modes.iter().zip(&counts) {
        writeln!(out, "# {} {}: {left} of {all} forms", m.letter, m.name).unwrap();
    }
    writeln!(out, "# tier 2: {} of the {} forms that tier 1 takes at CPL 0", tier2_count.1, tier2_count.0).unwrap();
    writeln!(out, "\n[tier 1]").unwrap();
    section(&mut out, gaps);
    writeln!(out, "\n[tier 2]").unwrap();
    section(&mut out, tier2_gaps);
    if std::env::var_os("PCSLOP_UPDATE_COVERAGE").is_some() {
        std::fs::write(LIST, &out).unwrap();
        return;
    }
    let list = std::fs::read_to_string(LIST).unwrap_or_default();
    let first = list.lines().zip(out.lines()).find(|(a, b)| a != b);
    assert!(list == out, "coverage.txt is out of date (rewrite it with PCSLOP_UPDATE_COVERAGE=1), first at {first:?}");
}
