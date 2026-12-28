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
    both_named("", make)
}

fn both_named(what: &str, make: impl Fn() -> (Cpu, FlatBus)) -> (Cpu, Stats, u64, u64) {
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
    assert_eq!(a.regs, b.regs, "{what} registers");
    assert_eq!(a.eip, b.eip);
    assert_eq!(a.eflags & ARITH_MASK, b.eflags & ARITH_MASK, "{what} flags {:#x} vs {:#x}", a.eflags, b.eflags);
    assert_eq!((a.segs, a.kernel_gs_base, a.cr3), (b.segs, b.kernel_gs_base, b.cr3));
    assert_eq!((a.xmm, a.mxcsr), (b.xmm, b.mxcsr), "{what}");
    assert_eq!(format!("{:x?}", a.fpu), format!("{:x?}", b.fpu), "{what}");
    assert!(bus_a.ram.as_slice() == bus_b.ram.as_slice(), "{what}: memory differs at {:x?}", (0..RAM).filter(|&i| bus_a.ram.as_slice()[i] != bus_b.ram.as_slice()[i]).take(40).collect::<Vec<_>>());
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

/// Null, kernel code and data, null, user data and code, and data at other bases.
const GDT: [u64; 9] = [
    0,
    0x00af_9b00_0000_ffff,
    0x00cf_9300_0000_ffff,
    0,
    0x00cf_f300_0000_ffff,
    0x00af_fb00_0000_ffff,
    0x00cf_f305_0000_ffff,
    0x00cf_9306_0000_ffff,
    0x924a_f334_5678_1234,
];

fn load_gdt(cpu: &mut Cpu, bus: &mut FlatBus) {
    (cpu.gdtr.base, cpu.gdtr.limit) = (HIGH + 0x30000, 8 * GDT.len() as u16 - 1);
    for (i, d) in GDT.iter().enumerate() {
        bus.ram.as_mut_slice()[0x30000 + 8 * i..0x30008 + 8 * i].copy_from_slice(&d.to_le_bytes());
    }
}

/// System calls whose kernel loads DS with `ds` and returns with IRETQ.
fn iretq_after_loading(ds: u64) -> (Cpu, Stats) {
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
    let (cpu, stats, ..) = both(|| {
        let (mut cpu, mut bus) = machine(&code);
        user(&mut cpu);
        load_gdt(&mut cpu, &mut bus);
        let m = bus.ram.as_mut_slice();
        m[HANDLER..HANDLER + kernel.len()].copy_from_slice(&kernel);
        cpu.regs[2] = ds;
        cpu.regs[3] = 0;
        cpu.regs[6] = 0;
        (cpu, bus)
    });
    assert_eq!((cpu.regs[3], cpu.regs[6]), (10_000 * 0x2b, 10_001 * 8));
    (cpu, stats)
}

#[test]
pub(super) fn returns_to_user_code_through_iretq_stay_in_translated_code() {
    for ds in [0, 0x23] {
        let (cpu, stats) = iretq_after_loading(ds);
        assert_eq!(cpu.segs[DS].selector as u64, ds);
        assert!(stats.interp_exits < 100, "IRETQ leaves translated code: {stats:?}");
    }
}

#[test]
fn a_kernel_segment_does_not_survive_iretq_to_user_code() {
    iretq_after_loading(0x10);
}

#[test]
fn segment_loads_take_their_bases_from_the_gdt_and_null_ones_keep_them() {
    let code = [
        0xb9, 0xe8, 0x03, 0, 0, // mov ecx, 1000
        0x8e, 0x04, 0x25, 0x80, 0, 3, 0, // 5: mov es, [0x30080]
        0x8e, 0xe2, // mov fs, edx
        0x64, 0x48, 0x03, 0x1c, 0x25, 8, 0, 0, 0, // add rbx, [fs:8]
        0x8e, 0xef, // mov gs, edi
        0x65, 0x48, 0x03, 0x1c, 0x25, 8, 0, 0, 0, // add rbx, [gs:8]
        0x0f, 0xa0, // push fs
        0x8e, 0xd0, // mov ss, eax
        0x48, 0x89, 0xe6, // mov rsi, rsp
        0x0f, 0xa9, // pop gs
        0x65, 0x48, 0x03, 0x1c, 0x25, 8, 0, 0, 0, // add rbx, [gs:8]
        0x41, 0x8e, 0xd8, // mov ds, r8d
        0x41, 0x8e, 0xe0, // mov fs, r8d
        0x64, 0x48, 0x03, 0x1c, 0x25, 8, 0, 0, 0, // add rbx, [fs:8]
        0xff, 0xc9, // dec ecx
        0x75, 0xbe, // jnz 5
        0x41, 0x8e, 0xe9, // mov gs, r9d
        0xf4, // hlt
    ];
    let (cpu, stats, ..) = both(|| {
        let (mut cpu, mut bus) = machine(&code);
        load_gdt(&mut cpu, &mut bus);
        let m = bus.ram.as_mut_slice();
        (m[0x30080], m[0x50008], m[0x60008]) = (0x23, 3, 5);
        cpu.regs[0] = 0x10;
        cpu.regs[2] = 0x33;
        cpu.regs[3] = 0;
        cpu.regs[7] = 0x38;
        cpu.regs[9] = 0x40;
        (cpu, bus)
    });
    assert_eq!(cpu.regs[3], 1000 * (3 + 5 + 3 + 3));
    assert_eq!(cpu.segs[GS].base, 0x9234_5678);
    assert!(stats.interp_exits < 20, "segment loads leave translated code: {stats:?}");
}

/// Two pages of code that adds `n` to RBX, with data after it.
fn put_adders(m: &mut [u8]) {
    for (page, n) in [(0x100000, 1), (0x101000, 2), (0x102000, 3), (0x103000, 4)] {
        m[page..page + 5].copy_from_slice(&[0x48, 0x83, 0xc3, n, 0xc3]);
        m[page + 8] = 0x10 * n;
    }
}

#[test]
pub(super) fn invlpg_makes_a_changed_page_table_entry_count_for_data_and_code() {
    let code = [
        0xb9, 0xd0, 0x07, 0, 0, // mov ecx, 2000
        0x89, 0xc8, // 5: mov eax, ecx
        0x83, 0xe0, 0x01, // and eax, 1
        0xc1, 0xe0, 0x0c, // shl eax, 12
        0x05, 0x07, 0, 0x10, 0, // add eax, 0x100007
        0x48, 0x89, 0x04, 0x25, 0x18, 0x40, 1, 0, // mov [0x14018], rax
        0x0f, 0x01, 0x3c, 0x25, 0, 0x30, 0x20, 0, // invlpg [0x203000]
        0x48, 0x03, 0x1c, 0x25, 8, 0x30, 0x20, 0, // add rbx, [0x203008]
        0xba, 0, 0x30, 0x20, 0, // mov edx, 0x203000
        0xff, 0xd2, // call rdx
        0xff, 0xc9, // dec ecx
        0x75, 0xd0, // jnz 5
        0xf4, // hlt
    ];
    let (cpu, stats, ..) = both(|| {
        let (mut cpu, mut bus) = machine(&code);
        put_adders(bus.ram.as_mut_slice());
        cpu.regs[3] = 0;
        (cpu, bus)
    });
    assert_eq!(cpu.regs[3], 1000 * (1 + 2 + 0x10 + 0x20));
    assert!(stats.interp_exits < 20, "INVLPG leaves translated code: {stats:?}");
}

#[test]
fn invlpg_drops_all_of_a_large_page() {
    let code = [
        0xb9, 0x64, 0, 0, 0, // mov ecx, 100
        0x48, 0x81, 0x34, 0x25, 0x08, 0x20, 1, 0, 0, 0, 0x20, 0, // 5: xor qword [0x12008], 0x200000
        0x0f, 0x01, 0x3c, 0x25, 0, 0, 0x20, 0, // invlpg [0x200000]
        0x48, 0x03, 0x1c, 0x25, 8, 0, 0x20, 0, // add rbx, [0x200008]
        0x48, 0x03, 0x1c, 0x25, 8, 0x50, 0x3a, 0, // add rbx, [0x3a5008]
        0xff, 0xc9, // dec ecx
        0x75, 0xd8, // jnz 5
        0xf4, // hlt
    ];
    let (cpu, ..) = both(|| {
        let (mut cpu, mut bus) = machine(&code);
        let m = bus.ram.as_mut_slice();
        m[0x12008..0x12010].copy_from_slice(&0x87u64.to_le_bytes());
        (m[8], m[0x1a5008], m[0x20_0008], m[0x3a_5008]) = (1, 2, 4, 8);
        cpu.regs[3] = 0;
        (cpu, bus)
    });
    assert_eq!(cpu.regs[3], 50 * 15);
}

#[test]
pub(super) fn a_new_cr3_replaces_all_pages_but_global_ones() {
    let code = [
        0xb9, 0xd0, 0x07, 0, 0, // mov ecx, 2000
        0x0f, 0x20, 0xd8, // 5: mov rax, cr3
        0x35, 0, 0, 5, 0, // xor eax, 0x50000
        0x0f, 0x22, 0xd8, // mov cr3, rax
        0x48, 0x03, 0x1c, 0x25, 8, 0, 0x20, 0, // add rbx, [0x200008]
        0x48, 0x03, 0x1c, 0x25, 8, 0x10, 0x20, 0, // add rbx, [0x201008]
        0xba, 0, 0, 0x20, 0, // mov edx, 0x200000
        0xff, 0xd2, // call rdx
        0xff, 0xc9, // dec ecx
        0x75, 0xda, // jnz 5
        0xf4, // hlt
    ];
    let (cpu, stats, ..) = both(|| {
        let (mut cpu, mut bus) = machine(&code);
        let m = bus.ram.as_mut_slice();
        put_adders(m);
        let mut put = |at: usize, v: u64| m[at..at + 8].copy_from_slice(&v.to_le_bytes());
        for i in 0..512 {
            put(0x13000 + 8 * i, (i << 12 | 0x107) as u64);
        }
        for (at, to) in [(0x40000, 0x41007), (0x40800, 0x41007), (0x41000, 0x42007), (0x42000, 0x13007), (0x42008, 0x44007)] {
            put(at, to);
        }
        for (at, to) in [(0x14000, 0x100007), (0x14008, 0x102007), (0x44000, 0x101007), (0x44008, 0x103007)] {
            put(at, to);
        }
        cpu.cr4 |= cr4::PGE;
        cpu.regs[3] = 0;
        (cpu, bus)
    });
    assert_eq!(cpu.regs[3], 1000 * (1 + 2 + 0x10 * (1 + 2 + 3 + 4)));
    assert!(stats.interp_exits < 20, "MOV CR3 leaves translated code: {stats:?}");
}

#[test]
fn the_segment_base_msrs_are_read_and_written_in_translated_code() {
    let code = [
        0x41, 0xb8, 0xe8, 0x03, 0, 0, // mov r8d, 1000
        0xb9, 0, 1, 0, 0xc0, // 6: mov ecx, 0xc0000100
        0x0f, 0x32, // b: rdmsr
        0x83, 0xc0, 0x08, // add eax, 8
        0x0f, 0x30, // wrmsr
        0x64, 0x48, 0x03, 0x1c, 0x25, 0, 0, 0, 0, // add rbx, [fs:0]
        0x65, 0x48, 0x03, 0x1c, 0x25, 0, 0, 0, 0, // add rbx, [gs:0]
        0xff, 0xc1, // inc ecx
        0x81, 0xf9, 3, 1, 0, 0xc0, // cmp ecx, 0xc0000103
        0x75, 0xdd, // jnz b
        0x0f, 0x01, 0xf8, // swapgs
        0x41, 0xff, 0xc8, // dec r8d
        0x75, 0xd0, // jnz 6
        0xf4, // hlt
    ];
    let (_, stats, ..) = both(|| {
        let (mut cpu, mut bus) = machine(&code);
        for (i, b) in bus.ram.as_mut_slice()[0x50000..0x80000].iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        (cpu.segs[FS].base, cpu.segs[GS].base, cpu.kernel_gs_base) = (0x50000, HIGH + 0x60000, HIGH + 0x70000);
        (cpu, bus)
    });
    assert!(stats.interp_exits < 20, "WRMSR leaves translated code: {stats:?}");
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
        // Flat code written right before the switch, as when a cold block enters long mode.
        jit.code_changed(crate::layout::CODE_CACHE, 4);
        let (mut cpu, _) = machine(&CALLS);
        while !cpu.halted {
            jit.run(&mut cpu, &mut bus).unwrap();
        }
        assert_eq!(cpu.regs[0], 1_000_001 * 1_000_000 + 5_000_000);
    }
}

/// `insn`, whose operand at an address below 64 KiB has the form `[disp32]`
/// of 32-bit code, with one of the forms of 64-bit code for it.
fn in_64_bit_form(rng: &mut Rng, insn: &[u8], out: &mut Vec<u8>) {
    let at = if insn[0] == 0x0f { 2 } else { 1 };
    if insn.len() < at + 5 || insn[at] & 0xc7 != 5 {
        return out.extend(insn);
    }
    let (reg, addr) = (insn[at] & 0x38, u32::from_le_bytes(insn[at + 1..at + 5].try_into().unwrap()));
    let op = &insn[..at];
    let (prefix, form, disp): (&[u8], &[u8], u32) = match rng.below(6) {
        0 => (&[0x41], &[0x81], addr),                   // [r9 + disp32]
        1 => (&[0x43], &[0x84, 0xec], addr - 0x1200),    // [r12 + r13 * 8 + disp32]
        2 => (&[0x65], &[0x04, 0x25], addr - 0x2800),    // [gs:disp32]
        3 => (&[0x64], &[0x04, 0x25], addr - 0x2900),    // [fs:disp32]
        4 => (&[0x67, 0x41], &[0x82], addr + 0x1_0000), // [r10d + disp32]
        _ => (&[], &[0x04, 0x25], addr),
    };
    out.extend(prefix);
    out.extend(op);
    out.extend([form[0] | reg]);
    out.extend(&form[1..]);
    out.extend(disp.to_le_bytes());
}

/// An instruction that uses registers which x87 code borrows, or moves the whole state.
fn random_neighbour(rng: &mut Rng, out: &mut Vec<u8>) {
    match rng.below(7) {
        0 => out.extend([0x4d, 0x01, modrm_rr(rng.below(8) as u8 & 3, 6 + rng.below(2) as u8)]), // add r14, r8
        1 => out.extend([0x45, 0x0f, 0x58, modrm_rr(rng.below(8) as u8, rng.below(8) as u8)]),    // addps xmm8, xmm9
        2 => out.extend([0x0f, 0x58, modrm_rr(rng.below(8) as u8, rng.below(8) as u8)]),
        3 | 4 => {
            if rng.below(2) == 0 {
                out.push(0x48);
            }
            // fxsave or fxrstor [0x3800]
            out.extend([0x0f, 0xae, [0x04, 0x0c][rng.below(3) as usize / 2], 0x25, 0, 0x38, 0, 0]);
        }
        5 => out.extend([0xeb, 0x00]),
        _ => out.extend([0x41, 0x39, 0xf3]), // cmp r11d, esi
    }
}

/// A program of x87, MMX and other instructions with a random state. With `faults`, it keeps
/// unmapping its data, and the page fault handler saves the x87 state and maps it again.
fn x87_program(seed: u64, code64: bool, faults: bool) -> (Cpu, FlatBus) {
    let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
    let mut code = Vec::new();
    let mut insn = Vec::new();
    for k in 0..34 {
        insn.clear();
        match rng.below(8) {
            _ if k < 4 => mem_abs(&mut insn, 0xdd, 0, 0x3000 + 8 * k),
            0 => random_mmx(&mut rng, &mut insn),
            1 if code64 => random_neighbour(&mut rng, &mut insn),
            2 if faults => insn.extend([0x48, 0x83, 0x24, 0x25, 0x18, 0x30, 1, 0, 0, 0x0f, 0x01, 0x3c, 0x25, 0, 0x30, 0, 0]),
            _ => random_x87(&mut rng, &mut insn),
        }
        if code64 && insn.len() < 10 { in_64_bit_form(&mut rng, &insn, &mut code) } else { code.extend(&insn) }
    }
    // Over the flags that a page fault pushed: translated code leaves out those nobody reads.
    code.extend([0x50; 6]);
    code.push(0xf4);
    let (mut cpu, mut bus) = machine(&code);
    let floats = |rng: &mut Rng| (0..4).fold(0, |v, _| v << 32 | ((rng.below(2001) as f32 - 1000.0) / 7.0).to_bits() as u128);
    let m = bus.ram.as_mut_slice();
    m[0x3000..0x3600].copy_from_slice(&x87_memory(&mut rng));
    // An image for FXRSTOR, with the defaults in FCW and MXCSR.
    let image: Vec<u8> = (0..512).map(|_| rng.next() as u8).collect();
    m[0x3800..0x3a00].copy_from_slice(&image);
    for x in m[0x38a0..0x39a0].chunks_mut(16) {
        x.copy_from_slice(&floats(&mut rng).to_le_bytes());
    }
    m[0x3800..0x3804].copy_from_slice(&[0x7f, 3, 0, image[3] & 0x7f]);
    m[0x3818..0x381c].copy_from_slice(&[0x80 | image[24] & 0x3f, 0x1f, 0, 0]);
    for r in [0, 1, 2, 3, 5, 6, 7, 8, 11, 14, 15] {
        cpu.regs[r] = (rng.next() as u64) << 32 | rng.next() as u64;
    }
    (cpu.regs[9], cpu.regs[10], cpu.regs[12], cpu.regs[13]) = (0, 0x7_ffff_0000, 0x1000, 0x40);
    for x in &mut cpu.xmm {
        *x = floats(&mut rng);
    }
    cpu.fpu.cw = [0x37f, 0x27f, 0x07f, 0xc7f, 0x77f, 0xb7f][rng.below(6) as usize];
    if rng.below(4) == 0 {
        cpu.mxcsr |= 0x3f;
    }
    (cpu.segs[FS].base, cpu.segs[GS].base) = (0x2900, 0x2800);
    if faults {
        let handler = [
            0x48, 0x83, 0x0c, 0x25, 0x18, 0x30, 1, 0, 7, // or qword [0x13018], 7
            0x0f, 0xae, 0x04, 0x25, 0, 0x50, 0, 0, // fxsave [0x5000]
            0x48, 0x83, 0xc4, 0x08, // add rsp, 8
            0x48, 0xcf, // iretq
        ];
        m[HANDLER..HANDLER + handler.len()].copy_from_slice(&handler);
        m[0x310e0..0x310ec].copy_from_slice(&[0, 0x20, 8, 0, 0, 0x8e, 0, 0, 0, 0x80, 0xff, 0xff]);
        load_gdt(&mut cpu, &mut bus);
        (cpu.idtr.base, cpu.idtr.limit) = (HIGH + 0x31000, 0xfff);
    }
    if !code64 {
        user(&mut cpu);
        cpu.segs[CS].attr = cpu.segs[CS].attr & !attr::L | attr::DB;
        for r in &mut cpu.regs[..8] {
            *r &= 0xffff_ffff;
        }
        // HLT faults here, and the handler halts.
        let m = bus.ram.as_mut_slice();
        m[HANDLER] = 0xf4;
        m[0x310d0..0x310dc].copy_from_slice(&[0, 0x20, 8, 0, 0, 0x8e, 0, 0, 0, 0x80, 0xff, 0xff]);
        m[0x32004..0x3200c].copy_from_slice(&(HIGH + 0x9000).to_le_bytes());
        load_gdt(&mut cpu, &mut bus);
        (cpu.idtr.base, cpu.idtr.limit) = (HIGH + 0x31000, 0xfff);
        (cpu.tr.base, cpu.tr.limit) = (HIGH + 0x32000, 0x67);
    }
    (cpu, bus)
}

#[test]
fn random_x87_and_mmx_programs_of_64_bit_code_match_the_interpreter() {
    let (mut exits, mut insns) = (0, 0);
    for seed in 0..600 {
        let (_, stats, steps, _) = both_named(&format!("seed {seed}"), || x87_program(seed, true, false));
        (exits, insns) = (exits + stats.interp_exits, insns + steps);
    }
    assert!(exits * 4 < insns, "{exits} interpreter exits for {insns} instructions");
}

#[test]
fn random_x87_and_mmx_programs_of_compatibility_mode_match_the_interpreter() {
    let (mut exits, mut insns) = (0, 0);
    for seed in 0..300 {
        let (_, stats, steps, _) = both_named(&format!("seed {seed}"), || x87_program(seed, false, false));
        (exits, insns) = (exits + stats.interp_exits, insns + steps);
    }
    assert!(exits * 4 < insns, "{exits} interpreter exits for {insns} instructions");
}

#[test]
fn x87_and_mmx_programs_of_64_bit_code_survive_page_faults() {
    for seed in 0..400 {
        both_named(&format!("seed {seed}"), || x87_program(seed, true, true));
    }
}

#[test]
fn switching_the_x87_and_sse_state_of_processes_stays_in_translated_code() {
    let code = [
        0xb9, 0xe8, 0x03, 0, 0, // mov ecx, 1000
        0x48, 0x0f, 0xae, 0x04, 0x25, 0, 0, 2, 0, // 5: fxsave64 [0x20000]
        0xdb, 0xe2, // fnclex
        0x0f, 0x77, // emms
        0xdb, 0x04, 0x25, 0, 4, 2, 0, // fild dword [0x20400]
        0x0f, 0xae, 0x04, 0x25, 0, 2, 2, 0, // fxsave [0x20200]
        0x48, 0x0f, 0xae, 0x0c, 0x25, 0, 0, 2, 0, // fxrstor64 [0x20000]
        0x9b, // fwait
        0x0f, 0xae, 0x0c, 0x25, 0, 2, 2, 0, // fxrstor [0x20200]
        0xd9, 0xc0, // fld st0
        0xdd, 0xd9, // fstp st1
        0xff, 0xc9, // dec ecx
        0x75, 0xca, // jnz 5
        0xf4, // hlt
    ];
    let (_, stats, steps, _) = both(|| {
        let (mut cpu, mut bus) = machine(&code);
        bus.ram.as_mut_slice()[0x20400] = 42;
        for (i, x) in cpu.xmm.iter_mut().enumerate() {
            *x = 0x3f80_0000_4000_0000 + i as u128;
        }
        (cpu, bus)
    });
    assert_eq!(steps, 12_002);
    assert!(stats.interp_exits < 20, "{stats:?}");
}

#[test]
fn fcomi_that_raises_an_unmasked_exception_leaves_the_flags() {
    let code = [
        0xd9, 0x2c, 0x25, 0, 4, 2, 0, // fldcw [0x20400]
        0x48, 0x83, 0x24, 0x25, 0, 5, 2, 0, 0, // and qword [0x20500], 0
        0xdb, 0xf4, // fcomi st4
        0x9c, // pushfq
        0xf4, // hlt
    ];
    both(|| {
        let (cpu, mut bus) = machine(&code);
        bus.ram.as_mut_slice()[0x20400] = 0x40;
        (cpu, bus)
    });
}

#[test]
fn a_task_switched_x87_unit_faults_before_anything_is_saved() {
    let mut code = vec![0xb9, 0x64, 0, 0, 0]; // mov ecx, 100
    for insn in [&[0xd9u8, 0xe8][..], &[0x0f, 0xef, 0xc0], &[0x48, 0x0f, 0xae, 0x04, 0x25, 0, 0, 2, 0], &[0x48, 0x0f, 0xae, 0x0c, 0x25, 0, 0, 2, 0], &[0x9b]] {
        code.extend([0x0f, 0x20, 0xc0, 0x83, 0xc8, 0x0a, 0x0f, 0x22, 0xc0]); // mov rax, cr0; or eax, TS | MP; mov cr0, rax
        code.extend(insn);
    }
    code.extend([0xff, 0xc9, 0x75]); // dec ecx; jnz 5
    code.push((5 - (code.len() as i32 + 1)) as i8 as u8);
    code.push(0xf4);
    let (cpu, ..) = both(|| {
        let (mut cpu, mut bus) = machine(&code);
        let m = bus.ram.as_mut_slice();
        m[HANDLER..HANDLER + 7].copy_from_slice(&[0x48, 0xff, 0xc3, 0x0f, 0x06, 0x48, 0xcf]); // inc rbx; clts; iretq
        m[0x31070..0x3107c].copy_from_slice(&[0, 0x20, 8, 0, 0, 0x8e, 0, 0, 0, 0x80, 0xff, 0xff]);
        load_gdt(&mut cpu, &mut bus);
        (cpu.idtr.base, cpu.idtr.limit) = (HIGH + 0x31000, 0xfff);
        cpu.regs[3] = 0;
        (cpu, bus)
    });
    assert_eq!(cpu.regs[3], 500);
}

#[test]
fn saving_and_restoring_mxcsr_stays_in_translated_code() {
    let code = [
        0xb9, 0xe8, 0x03, 0, 0, // mov ecx, 1000
        0x0f, 0xae, 0x14, 0x25, 0, 4, 2, 0, // 5: ldmxcsr [0x20400]
        0x0f, 0x58, 0xc1, // addps xmm0, xmm1
        0x41, 0x0f, 0xae, 0x18, // stmxcsr [r8]
        0x41, 0x03, 0x18, // add ebx, [r8]
        0x0f, 0x09, // wbinvd
        0xff, 0xc9, // dec ecx
        0x75, 0xe8, // jnz 5
        0x0f, 0xae, 0x14, 0x25, 4, 4, 2, 0, // ldmxcsr [0x20404]
        0x0f, 0x58, 0xc1, // addps xmm0, xmm1
        0x41, 0x0f, 0xae, 0x18, // stmxcsr [r8]
        0xf4, // hlt
    ];
    let (_, stats, ..) = both(|| {
        let (mut cpu, mut bus) = machine(&code);
        let m = bus.ram.as_mut_slice();
        m[0x20400..0x20408].copy_from_slice(&[0x80, 0x1f, 0, 0, 0x80, 0x7f, 0, 0]);
        cpu.regs[8] = HIGH + 0x20500;
        (cpu.xmm[0], cpu.xmm[1]) = (0x3f80_0000, 0x3dcc_cccd);
        (cpu, bus)
    });
    assert!(stats.interp_exits < 20, "{stats:?}");
}

#[test]
fn ldmxcsr_changes_the_rounding_in_64_bit_code() {
    let code = [
        0xb9, 0xe8, 0x03, 0, 0, // mov ecx, 1000
        0x0f, 0xae, 0x14, 0x25, 0, 4, 2, 0, // 5: ldmxcsr [0x20400], rounding down
        0x0f, 0x58, 0xc1, // addps xmm0, xmm1
        0x0f, 0xae, 0x14, 0x25, 4, 4, 2, 0, // ldmxcsr [0x20404], rounding up
        0x0f, 0x58, 0xd1, // addps xmm2, xmm1
        0xff, 0xc9, // dec ecx
        0x75, 0xe6, // jnz 5
        0xf4, // hlt
    ];
    let (_, stats, ..) = both(|| {
        let (mut cpu, mut bus) = machine(&code);
        let m = bus.ram.as_mut_slice();
        m[0x20400..0x20408].copy_from_slice(&[0x80, 0x3f, 0, 0, 0x80, 0x5f, 0, 0]);
        (cpu.xmm[0], cpu.xmm[1], cpu.xmm[2]) = (0x3f80_0000, 0x3dcc_cccd, 0x3f80_0000);
        (cpu, bus)
    });
    assert!(stats.interp_exits < 20, "{stats:?}");
}

#[test]
fn moves_between_rax_and_an_address_in_fs_or_gs_stay_in_translated_code() {
    let code = [
        0xb9, 0xe8, 0x03, 0, 0, // mov ecx, 1000
        0x65, 0x48, 0xa1, 8, 0, 0, 0, 0, 0, 0, 0, // 5: movabs rax, [gs:8]
        0x48, 0x01, 0xc8, // add rax, rcx
        0x64, 0x48, 0xa3, 0x10, 0, 0, 0, 0, 0, 0, 0, // movabs [fs:0x10], rax
        0x65, 0xa2, 0x20, 0, 0, 0, 0, 0, 0, 0, // movabs [gs:0x20], al
        0xff, 0xc9, // dec ecx
        0x75, 0xd9, // jnz 5
        0xf4, // hlt
    ];
    let (_, stats, ..) = both(|| {
        let (mut cpu, mut bus) = machine(&code);
        (cpu.segs[FS].base, cpu.segs[GS].base) = (0x20000, HIGH + 0x21000);
        bus.ram.as_mut_slice()[0x21008..0x21010].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        (cpu, bus)
    });
    assert!(stats.interp_exits < 20, "{stats:?}");
}
