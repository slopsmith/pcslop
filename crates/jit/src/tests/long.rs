//! Long mode in the translator. `scripts/amd64-test --jit` compares single
//! instructions with the interpreter; these are about how blocks connect.

use super::*;

#[path = "long_page_faults.rs"]
mod page_faults;

use x86::cpu::{cr4, flags};
use x86::msr;

pub(super) const HIGH: u64 = 0xffff_8000_0000_0000;
const HANDLER: usize = 0x2000;

/// A kernel at the bottom of the upper half with `code` at 0x1000. The 4 MiB
/// of RAM are at 0, too, and open to user code.
pub(super) fn machine(code: &[u8]) -> (Cpu, FlatBus) {
    let mut cpu = flat_cpu(0x1000, 0x8000);
    let mut bus = bus_with(0x1000, code);
    let mut put = |at: usize, v: u64| bus.ram.as_mut_slice()[at..at + 8].copy_from_slice(&v.to_le_bytes());
    for (at, to) in [(0x10000, 0x11007), (0x10800, 0x11007), (0x11000, 0x12007), (0x12000, 0x13007), (0x12008, 0x14007)] {
        put(at, to);
    }
    for i in 0..1024 {
        put(0x13000 + 8 * i, (i << 12 | 7) as u64);
    }
    cpu.model = x86::cpuid::Model::Athlon64;
    cpu.cr0 |= cr0::PG | cr0::WP;
    cpu.cr4 |= cr4::PAE | cr4::OSFXSR;
    cpu.cr3 = 0x10000;
    for (n, v) in [(msr::EFER, 0xd01), (msr::STAR, 0x001b_0008_0000_0000), (msr::LSTAR, HIGH + HANDLER as u64), (msr::SFMASK, 0x4700)] {
        assert!(cpu.msrs.write(cpu.model, n, v));
    }
    (cpu.long_mode, cpu.no_execute) = (true, true);
    cpu.segs[CS].attr = cpu.segs[CS].attr & !attr::DB | attr::L;
    cpu.eip |= HIGH;
    cpu.regs[4] |= HIGH;
    (cpu, bus)
}

fn user(cpu: &mut Cpu) {
    for seg in &mut cpu.segs {
        seg.selector |= 3;
        seg.attr |= 3 << 5;
    }
    cpu.eip &= !HIGH;
}

/// Runs both until HLT and compares them. Returns the statistics and how many
/// instructions the interpreter and translated code ran.
pub(super) fn both(make: impl Fn() -> (Cpu, FlatBus)) -> (Cpu, Stats, u64, u64) {
    let (mut a, mut bus_a) = make();
    let (mut b, mut bus_b) = make();
    let mut steps = 0;
    while !a.halted {
        assert_eq!(interp::step(&mut a, &mut bus_a), interp::Exit::Continue);
        steps += 1;
        assert!(steps < 10_000_000, "the interpreter did not halt");
    }
    let mut translated = 0;
    let stats = run_jit_with(&mut b, &mut bus_b, |_| {}, |j| translated = j.instructions());
    assert!(b.halted, "did not halt: rip {:#x}", b.eip);
    assert_eq!(a.regs, b.regs, "registers");
    assert_eq!(a.eip, b.eip);
    assert_eq!(a.eflags & ARITH_MASK, b.eflags & ARITH_MASK, "flags {:#x} vs {:#x}", a.eflags, b.eflags);
    assert_eq!((a.segs, a.kernel_gs_base), (b.segs, b.kernel_gs_base));
    assert!(bus_a.ram.as_slice() == bus_b.ram.as_slice(), "memory differs");
    (b, stats, steps, translated)
}

const CALLS: [u8; 24] = [
    0xb9, 0x40, 0x42, 0x0f, 0, // mov ecx, 1000000
    0xe8, 0x08, 0, 0, 0, // 5: call 0x12
    0x48, 0xff, 0xc9, // dec rcx
    0x75, 0xf6, // jnz 5
    0xf4, // hlt
    0x90, 0x90, //
    0x48, 0x8d, 0x44, 0x48, 0x05, // 0x12: lea rax, [rax+rcx*2+5]
    0xc3, // ret
];

#[test]
fn calls_and_loops_in_64_bit_code_stay_in_translated_code_and_are_counted() {
    let (_, stats, steps, translated) = both(|| machine(&CALLS));
    assert!(stats.miss_exits < 100, "blocks are not linked: {stats:?}");
    assert_eq!(translated, steps - 1, "instructions are miscounted, so MIPS are wrong");
}

#[test]
pub(super) fn system_calls_and_swapgs_stay_in_translated_code() {
    let code = [
        0x41, 0xba, 0x10, 0x27, 0, 0, // mov r10d, 10000
        0x0f, 0x05, // 6: syscall
        0x65, 0x48, 0x03, 0x1c, 0x25, 0x40, 0, 0, 0, // add rbx, [gs:0x40]
        0x49, 0xff, 0xca, // dec r10
        0x75, 0xf0, // jnz 6
        0x41, 0xff, 0xc1, // inc r9d
        0x0f, 0x05, // syscall
    ];
    let kernel = [
        0x0f, 0x01, 0xf8, // swapgs
        0x65, 0x48, 0x89, 0x24, 0x25, 0x40, 0, 0, 0, // mov [gs:0x40], rsp
        0x65, 0x48, 0x03, 0x04, 0x25, 0x40, 0, 0, 0, // add rax, [gs:0x40]
        0x4d, 0x85, 0xc9, // test r9, r9
        0x75, 0x06, // jnz 0x20
        0x0f, 0x01, 0xf8, // swapgs
        0x48, 0x0f, 0x07, // sysretq
        0xf4, // hlt
    ];
    let (cpu, stats, ..) = both(|| {
        let (mut cpu, mut bus) = machine(&code);
        user(&mut cpu);
        cpu.segs[GS].base = 0x20000;
        cpu.kernel_gs_base = HIGH + 0x21000;
        let m = bus.ram.as_mut_slice();
        m[HANDLER..HANDLER + kernel.len()].copy_from_slice(&kernel);
        m[0x20040] = 7;
        (cpu, bus)
    });
    assert_eq!(cpu.regs[3], 70_000);
    assert!(stats.interp_exits < 100, "system calls leave translated code: {stats:?}");
}

#[test]
pub(super) fn returns_to_user_code_through_iretq_stay_in_translated_code() {
    let code = [
        0x41, 0xba, 0x10, 0x27, 0, 0, // mov r10d, 10000
        0x0f, 0x05, // 6: syscall
        0x8c, 0xc8, // mov eax, cs
        0x48, 0x01, 0xc3, // add rbx, rax
        0x49, 0xff, 0xca, // dec r10
        0x75, 0xf4, // jnz 6
        0x41, 0xff, 0xc1, // inc r9d
        0x0f, 0x05, // syscall
    ];
    let kernel = [
        0x8e, 0xda, // mov ds, edx
        0x8c, 0xc8, // mov eax, cs
        0x48, 0x01, 0xc6, // add rsi, rax
        0x4d, 0x85, 0xc9, // test r9, r9
        0x75, 0x0e, // jnz 0x1a
        0x6a, 0x23, // push 0x23
        0x68, 0, 0x70, 0, 0, // push 0x7000
        0x41, 0x53, // push r11
        0x6a, 0x2b, // push 0x2b
        0x51, // push rcx
        0x48, 0xcf, // iretq
        0xf4, // hlt
    ];
    let gdt = [0x00af_9b00_0000_ffff_u64, 0x00cf_9300_0000_ffff, 0, 0x00cf_f300_0000_ffff, 0x00af_fb00_0000_ffff];
    let (cpu, stats, ..) = both(|| {
        let (mut cpu, mut bus) = machine(&code);
        user(&mut cpu);
        (cpu.gdtr.base, cpu.gdtr.limit) = (HIGH + 0x30000, 0x2f);
        let m = bus.ram.as_mut_slice();
        m[HANDLER..HANDLER + kernel.len()].copy_from_slice(&kernel);
        for (i, d) in gdt.iter().enumerate() {
            m[0x30008 + 8 * i..0x30010 + 8 * i].copy_from_slice(&d.to_le_bytes());
        }
        cpu.regs[2] = 0;
        cpu.regs[3] = 0;
        cpu.regs[6] = 0;
        (cpu, bus)
    });
    assert_eq!((cpu.regs[3], cpu.regs[6]), (10_000 * 0x2b, 10_001 * 8));
    assert!(stats.interp_exits < 100, "IRETQ leaves translated code: {stats:?}");
}

#[test]
fn a_rewritten_instruction_runs_as_rewritten_in_64_bit_code() {
    let code = [
        0xb9, 0x28, 0, 0, 0, // mov ecx, 40
        0x88, 0x0d, 0x0a, 0, 0, 0, // 5: mov [rip+0xa], cl
        0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, //
        0xb8, 0, 0, 0, 0, // 0x14: mov eax, 0, whose immediate the store sets
        0x48, 0x01, 0xc3, // add rbx, rax
        0xff, 0xc9, // dec ecx
        0x75, 0xe5, // jnz 5
        0xf4, // hlt
    ];
    let (cpu, ..) = both(|| machine(&code));
    assert_eq!(cpu.regs[3], (1..=40).sum::<u64>());
}

#[test]
fn an_interrupt_in_64_bit_code_goes_through_its_stack_table_and_back() {
    let code = [
        0x48, 0xff, 0xc0, // inc rax
        0x48, 0x85, 0xdb, // test rbx, rbx
        0x74, 0xf8, // jz 0
        0xfa, // cli
        0xf4, // hlt
    ];
    let handler = [
        0x48, 0x89, 0xe3, // mov rbx, rsp
        0x48, 0xcf, // iretq
    ];
    let (mut cpu, mut flat) = machine(&code);
    let m = flat.ram.as_mut_slice();
    m[HANDLER..HANDLER + handler.len()].copy_from_slice(&handler);
    let (gdt, idt, tss) = (0x30000, 0x31000, 0x32000);
    m[gdt + 8..gdt + 24].copy_from_slice(&[0xff, 0xff, 0, 0, 0, 0x9b, 0xaf, 0, 0xff, 0xff, 0, 0, 0, 0x93, 0xcf, 0]);
    m[idt + 0x200..idt + 0x20c].copy_from_slice(&[0, 0x20, 8, 0, 3, 0x8e, 0, 0, 0, 0x80, 0xff, 0xff]);
    m[tss + 0x34..tss + 0x3c].copy_from_slice(&(HIGH + 0x9000).to_le_bytes());
    (cpu.gdtr.base, cpu.gdtr.limit) = (HIGH + gdt as u64, 0xff);
    (cpu.idtr.base, cpu.idtr.limit) = (HIGH + idt as u64, 0xfff);
    (cpu.tr.base, cpu.tr.limit) = (HIGH + tss as u64, 0x67);
    cpu.eflags |= flags::IF;
    let irq = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut bus = IrqBus { flat, irq: irq.clone() };
    let _vm = VM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut jit = unsafe { Jit::new(bus.flat.ram.as_ptr(), RAM).unwrap() };
    let kicker = jit.kicker();
    let device = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(20));
        irq.store(true, Ordering::Relaxed);
        kicker.kick();
    });
    let start = std::time::Instant::now();
    while !cpu.halted && start.elapsed() < std::time::Duration::from_secs(10) {
        jit.run(&mut cpu, &mut bus).unwrap();
        if cpu.flag(flags::IF) && bus.intr() {
            interp::step(&mut cpu, &mut bus);
        }
    }
    device.join().unwrap();
    assert!(cpu.halted, "the handler did not return: rip {:#x}", cpu.eip);
    assert_eq!(cpu.regs[3], HIGH + 0x9000 - 40, "the handler's stack");
    assert!(cpu.regs[0] > 1_000_000, "the loop ran in the interpreter");
}

#[test]
fn a_vcpu_goes_in_and_out_of_long_mode() {
    let flat = [
        0xb8, 7, 0, 0, 0, // mov eax, 7
        0xa3, 0, 0x50, 0, 0, // mov [0x5000], eax
        0xf4, // hlt
    ];
    let (_, mut bus) = machine(&CALLS);
    bus.ram.as_mut_slice()[0x4000..0x4000 + flat.len()].copy_from_slice(&flat);
    let _vm = VM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut jit = unsafe { Jit::new(bus.ram.as_ptr(), RAM).unwrap() };
    for _ in 0..3 {
        let mut cpu = flat_cpu(0x4000, 0x8000);
        while !cpu.halted {
            jit.run(&mut cpu, &mut bus).unwrap();
        }
        assert_eq!(cpu.regs[0], 7);
        assert_eq!(std::mem::take(&mut bus.ram.as_mut_slice()[0x5000]), 7);
        let (mut cpu, _) = machine(&CALLS);
        while !cpu.halted {
            jit.run(&mut cpu, &mut bus).unwrap();
        }
        assert_eq!(cpu.regs[0], 1_000_001 * 1_000_000 + 5_000_000);
    }
}
