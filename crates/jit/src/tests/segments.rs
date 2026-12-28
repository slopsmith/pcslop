//! Segment loads of 32-bit code, which flat code does in the VM also when the
//! new segment is not flat.

use super::*;
use x86::cpu::{DescriptorTable, attr, flags};

const GDT: usize = 0x4000;
const LDT: usize = 0x4800;
const IDT: usize = 0x5000;
const HANDLER: u32 = 0x5800;
/// Data behind the window segment.
const WINDOW: u32 = 0x3_0000;

const FLAT_CODE: u64 = 0x00cf_9b00_0000_ffff;
const FLAT_DATA: u64 = 0x00cf_9300_0000_ffff;
const USER_CODE: u64 = 0x00cf_fb00_0000_ffff;
const USER_DATA: u64 = 0x00cf_f300_0000_ffff;

/// What the tests load, by selector. The LDT has the same as the GDT.
const TABLE: [(u16, u64); 16] = [
    (0x08, FLAT_CODE),
    (0x10, FLAT_DATA),
    (0x18, USER_CODE),
    (0x20, USER_DATA),
    // A window of 4 KiB, as Mac OS X uses to reach a program's memory.
    (0x28, 0x0040_f303_0000_0fff),
    // Not accessed yet, flat and not.
    (0x30, 0x00cf_f200_0000_ffff),
    (0x38, 0x0040_9203_0000_9fff),
    // Not present, a TSS, execute-only and conforming code.
    (0x40, 0x00cf_7300_0000_ffff),
    (0x48, 0x0000_8904_0000_0067),
    (0x50, 0x00cf_9900_0000_ffff),
    (0x58, 0x00cf_9f00_0000_ffff),
    // Read-only, readable code, expand-down with ESP and with SP.
    (0x60, 0x00cf_f100_0000_ffff),
    (0x68, 0x0040_fb03_0000_0fff),
    (0x70, 0x0040_f703_0000_00ff),
    (0x78, 0x0000_f703_0000_00ff),
    // Flat, but for the stack of 16-bit code.
    (0x80, 0x008f_9300_0000_ffff),
];

#[derive(Clone, Copy)]
struct Run {
    user: bool,
    paged: Option<fn(&mut Cpu, &mut FlatBus, bool)>,
}

impl Run {
    fn machine(self, code: &[u8]) -> (Cpu, FlatBus) {
        let mut cpu = flat_cpu(0x1000, 0x9000);
        let mut bus = bus_with(0x1000, code);
        let mem = bus.ram.as_mut_slice();
        let mut put = |at: usize, d: u64| mem[at..at + 8].copy_from_slice(&d.to_le_bytes());
        for (sel, d) in TABLE {
            put(GDT + sel as usize, d);
            put(LDT + sel as usize, d);
        }
        put(GDT + 0x90, 0x0000_8900_6000_0067);
        // Every fault pushes its vector and halts at CPL 0.
        for v in 0..32u32 {
            let at = HANDLER + 16 * v;
            put(IDT + 8 * v as usize, 0x0000_8e00_0008_0000 | at as u64);
        }
        for v in 0..32u32 {
            let at = (HANDLER + 16 * v) as usize;
            mem[at..at + 3].copy_from_slice(&[0x6a, v as u8, 0xf4]);
        }
        mem[0x6004..0x600a].copy_from_slice(&[0, 0xa0, 0, 0, 0x10, 0]);
        for i in 0..0x2000 {
            mem[WINDOW as usize + i] = (i * 7 + i / 256) as u8;
        }
        if let Some(paged) = self.paged {
            paged(&mut cpu, &mut bus, false);
        }
        cpu.gdtr = DescriptorTable { base: GDT as u64, limit: 0x97 };
        cpu.ldtr = Segment { selector: 0x88, attr: attr::P | 2, base: LDT as u64, limit: 0x87 };
        cpu.tr = Segment { selector: 0x90, attr: attr::P | 11, base: 0x6000, limit: 0x67 };
        cpu.idtr = DescriptorTable { base: IDT as u64, limit: 0xff };
        if self.user {
            for s in 0..6 {
                cpu.segs[s].selector = if s == CS { 0x1b } else { 0x23 };
                cpu.segs[s].attr |= 3 << 5;
            }
        }
        (cpu, bus)
    }

    /// Runs `code` both ways and compares registers, segment registers and memory.
    fn compare(self, code: &[u8], what: &str) -> (Stats, Cpu) {
        let (mut a, mut bus_a) = self.machine(code);
        let (mut b, mut bus_b) = self.machine(code);
        run_interp(&mut a, &mut bus_a);
        let stats = run_jit(&mut b, &mut bus_b);
        assert_eq!((a.regs, a.eip, a.cr2), (b.regs, b.eip, b.cr2), "{what}: registers");
        assert_eq!(a.eflags & (ARITH_MASK | flags::DF), b.eflags & (ARITH_MASK | flags::DF), "{what}: flags");
        assert_eq!(a.segs, b.segs, "{what}: segment registers");
        let (ma, mb) = (bus_a.ram.as_slice(), bus_b.ram.as_slice());
        if let Some(at) = (0..RAM).find(|&i| ma[i] != mb[i]) {
            panic!("{what}: memory differs at {at:#x}: interpreter {:#04x}, JIT {:#04x}", ma[at], mb[at]);
        }
        (stats, a)
    }
}

/// Loads DS, ES, SS, FS or GS (`form`) with `sel`, then uses it.
fn load_and_use(seg: u8, form: &str, sel: u16) -> Vec<u8> {
    let mut code = vec![0xb9, 3, 0, 0, 0]; // mov ecx, 3
    let top = code.len();
    code.extend([0x83, 0xc3, 0x7f]); // add ebx, 0x7f
    match form {
        "mov" => {
            code.push(0xb8);
            code.extend((sel as u32 | 0x5555_0000).to_le_bytes());
            code.extend([0x8e, 0xc0 | seg << 3]);
        }
        "pop" => {
            code.push(0x68);
            code.extend((sel as u32).to_le_bytes());
            match seg {
                4 => code.extend([0x0f, 0xa1]),
                5 => code.extend([0x0f, 0xa9]),
                _ => code.push(0x07 | seg << 3),
            }
        }
        _ => {
            code.push(0x68);
            code.extend((sel as u32).to_le_bytes());
            code.extend([0x68, 0x10, 0, 0, 0]); // push 0x10
            match seg {
                0 => code.push(0xc4),
                3 => code.push(0xc5),
                2 => code.extend([0x0f, 0xb2]),
                4 => code.extend([0x0f, 0xb4]),
                _ => code.extend([0x0f, 0xb5]),
            }
            code.extend([0x3c, 0x24]); // edi, [esp]
            code.extend([0x83, 0xc4, 0x08]); // add esp, 8
        }
    }
    code.extend([0x9c, 0x5d]); // pushfd; pop ebp
    let prefix = [0x26, 0x2e, 0x36, 0x3e, 0x64, 0x65][seg as usize];
    // Flat code checks neither the type nor the limit of FS and GS.
    let unchecked = seg >= 4 && matches!(sel & !7, 0 | 0x08 | 0x18 | 0x58 | 0x60 | 0x68);
    if !unchecked {
        code.extend([prefix, 0x03, 0x35, 0x10, 0x01, 0, 0]); // add esi, [seg:0x110]
        code.extend([0x9c, 0x5f]); // pushfd; pop edi: a store that faults has to find these flags
        code.extend([prefix, 0x89, 0x35, 0x20, 0x01, 0, 0]); // mov [seg:0x120], esi
    }
    code.extend([0x89, 0xe2, 0x01, 0xea]); // mov edx, esp; add edx, ebp
    code.extend([0xba, 0x10, 0, 0, 0]); // mov edx, 0x10
    code.push(0x49); // dec ecx
    code.extend([0x75, (top as i32 - (code.len() as i32 + 2)) as u8]); // jnz top
    code.extend([0xcd, 0x03]); // int 3
    code
}

fn every_load(run: Run) {
    for seg in [0u8, 2, 3, 4, 5] {
        for form in ["mov", "pop", "far"] {
            for (index, _) in TABLE.into_iter().chain([(0, 0), (0xa0, 0)]) {
                for low in [0u16, 3, 4, 7] {
                    let sel = index | low;
                    run.compare(&load_and_use(seg, form, sel), &format!("{form} {seg} {sel:#x} user {}", run.user));
                }
            }
        }
    }
}

#[test]
fn kernel_segment_loads_match_the_interpreter() {
    every_load(Run { user: false, paged: None });
}

#[test]
fn kernel_segment_loads_with_paging_match_the_interpreter() {
    every_load(Run { user: false, paged: Some(paged) });
}

#[test]
fn kernel_segment_loads_with_pae_match_the_interpreter() {
    every_load(Run { user: false, paged: Some(paged_pae) });
}

#[test]
fn user_segment_loads_match_the_interpreter() {
    every_load(Run { user: true, paged: Some(paged) });
}

/// Copies through a window as Mac OS X's `copyin` and `copyout` do.
fn copy_loop(rounds: u8) -> Vec<u8> {
    let mut code = vec![0xb8, 0, 0, 0, 0]; // mov eax, 0
    let top = code.len();
    code.extend([
        0xb9, 0x28, 0, 0, 0, // mov ecx, 0x28
        0x8e, 0xd9, // mov ds, ecx
        0xbe, 0x40, 0, 0, 0, // mov esi, 0x40
        0xbf, 0, 0x70, 0, 0, // mov edi, 0x7000
        0xb9, 0x21, 0, 0, 0, // mov ecx, 0x21
        0xf3, 0xa5, // rep movsd
        0x66, 0x8c, 0xd1, // mov cx, ss
        0x8e, 0xd9, // mov ds, ecx
        0x8e, 0xc1, // mov es, ecx
        0x03, 0x05, 0x10, 0x70, 0, 0, // add eax, [0x7010]
        0xb9, 0x28, 0, 0, 0, // mov ecx, 0x28
        0x8e, 0xc1, // mov es, ecx
        0xbf, 0, 1, 0, 0, // mov edi, 0x100
        0xab, // stosd
        0x8e, 0xc2, // mov es, edx
        0x0f, 0x20, 0xdd, // mov ebp, cr3
        0x0f, 0x22, 0xdd, // mov cr3, ebp
        0x43, // inc ebx
        0x80, 0xfb, rounds, // cmp bl, rounds
        0x0f, 0x85, // jnz top
    ]);
    code.extend((top as i32 - (code.len() as i32 + 4)).to_le_bytes());
    code.push(0xf4); // hlt
    let mut all = vec![0xba, 0x10, 0, 0, 0, 0x31, 0xdb]; // mov edx, 0x10; xor ebx, ebx
    all.extend(code);
    all
}

#[test]
fn a_copy_through_a_window_segment_stays_in_the_vm() {
    let run = Run {
        user: false,
        paged: Some(|cpu, bus, big| {
            paged(cpu, bus, big);
            cpu.cr4 |= x86::cpu::cr4::PGE;
        }),
    };
    let (stats, cpu) = run.compare(&copy_loop(100), "copy");
    assert_eq!(cpu.regs[3], 100);
    assert!(stats.interp_exits <= 3, "the copies left the VM: {stats:?}");
    assert!(stats.vm_cr3_switches >= 95, "CR3 loads after a copy left the VM: {stats:?}");
}

#[test]
fn a_fault_past_the_window_reaches_the_handler_with_the_window_loaded() {
    let code = [
        0xb9, 0x28, 0, 0, 0, // mov ecx, 0x28
        0x8e, 0xd9, // mov ds, ecx
        0xa1, 0xfc, 0x0f, 0, 0, // mov eax, [0xffc]
        0x40, // inc eax
        0xa1, 0xfd, 0x0f, 0, 0, // mov eax, [0xffd]: #GP
        0xf4, // hlt
    ];
    let (_, cpu) = Run { user: false, paged: Some(paged) }.compare(&code, "fault");
    assert_eq!((cpu.eip as u32, cpu.segs[3].selector), (HANDLER + 16 * 13 + 3, 0x28));
}

#[test]
fn a_program_in_an_ldt_enters_and_leaves_the_kernel_in_the_vm() {
    // As in Mac OS X: SYSENTER_CS is the LDT's first segment, and user code runs on 0x17 and 0x1f.
    let user = [
        0x40, // inc eax
        0x89, 0xe1, // mov ecx, esp
        0xba, 0x09, 0x10, 0, 0, // mov edx, 0x1009
        0x90, // nop
        0x0f, 0x34, // sysenter; the kernel returns to 0x1009 + 2
        0x65, 0x03, 0x35, 0, 0, 0, 0, // add esi, [gs:0]
        0xeb, 0xec, // jmp 0x1000
    ];
    let kernel = [
        0x1e, 0x06, 0x0f, 0xa0, 0x0f, 0xa8, // push ds, es, fs, gs
        0x52, 0x51, // push edx; push ecx
        0x8c, 0xd1, // mov ecx, ss
        0x8e, 0xd9, 0x8e, 0xe1, 0x8e, 0xc1, // mov ds, fs, es from ecx
        0xb9, 0x48, 0, 0, 0, // mov ecx, 0x48
        0x8e, 0xe9, // mov gs, ecx
        0x65, 0x03, 0x3d, 4, 0, 0, 0, // add edi, [gs:4]
        0x59, 0x5a, // pop ecx; pop edx
        0x0f, 0xa9, 0x0f, 0xa1, 0x07, 0x1f, // pop gs, fs, es, ds
        0x3c, 100, // cmp al, 100
        0x74, 0x05, // jz the end
        0x83, 0xc2, 0x02, // add edx, 2
        0x0f, 0x35, // sysexit
        0xf4, // hlt
    ];
    let machine = || {
        let mut cpu = flat_cpu(0x1000, 0x8000);
        let mut bus = bus_with(0x1000, &user);
        let mem = bus.ram.as_mut_slice();
        mem[0x2000..0x2000 + kernel.len()].copy_from_slice(&kernel);
        let ldt = [FLAT_CODE, FLAT_DATA, USER_CODE, USER_DATA, 0x0040_f303_0000_0fff];
        for (i, d) in ldt.into_iter().enumerate() {
            mem[LDT + 8 * i..LDT + 8 * i + 8].copy_from_slice(&d.to_le_bytes());
        }
        mem[GDT + 0x48..GDT + 0x50].copy_from_slice(&0x0040_9303_1000_05ffu64.to_le_bytes());
        for (at, v) in [(WINDOW, 0x1001u32), (WINDOW + 0x1004, 0x20002)] {
            mem[at as usize..at as usize + 4].copy_from_slice(&v.to_le_bytes());
        }
        paged_pae(&mut cpu, &mut bus, false);
        cpu.gdtr = DescriptorTable { base: GDT as u64, limit: 0x8f };
        cpu.ldtr = Segment { selector: 0x18, attr: attr::P | 2, base: LDT as u64, limit: 0x37 };
        (cpu.sysenter_cs, cpu.sysenter_esp, cpu.sysenter_eip) = (7, 0x9000, 0x2000);
        for s in 0..6 {
            cpu.segs[s].selector = if s == CS { 0x17 } else { 0x1f };
            cpu.segs[s].attr |= 3 << 5;
        }
        let gs = interp::load_segment(&mut cpu, &mut bus, 5, 0x27);
        assert!(gs);
        (cpu, bus)
    };
    let ((mut a, mut bus_a), (mut b, mut bus_b)) = (machine(), machine());
    run_interp(&mut a, &mut bus_a);
    let stats = run_jit(&mut b, &mut bus_b);
    assert_eq!((a.regs, a.eip, a.segs), (b.regs, b.eip, b.segs));
    assert_eq!((a.regs[0], a.regs[6]), (100, 99 * 0x1001));
    assert!(stats.interp_exits <= 3, "system calls left the VM: {stats:?}");
}

#[test]
fn a_cr3_switch_with_an_apic_mapping_that_is_not_global_stays_in_the_vm() {
    let code = [
        0xb9, 100, 0, 0, 0, // mov ecx, 100
        0xba, 0x00, 0x00, 0x01, 0x00, // mov edx, 0x10000
        0xa1, 0x20, 0x00, 0xe0, 0xfe, // loop: mov eax, [0xfee00020]
        0x01, 0xc3, // add ebx, eax
        0x0f, 0x22, 0xda, // mov cr3, edx
        0x0f, 0x22, 0xda, // mov cr3, edx
        0x49, // dec ecx
        0x75, 0xf0, // jnz loop
        0xf4,
    ];
    let (mut cpu, mut bus) = apic_setup(&code);
    cpu.cr4 |= x86::cpu::cr4::PGE;
    let (stats, _) = run_apic(&mut cpu, &mut bus);
    assert_eq!(bus.other.len(), 100);
    assert_eq!(cpu.regs[3], 0x5005_0014u32.wrapping_mul(100) as u64);
    assert!(stats.vm_cr3_switches >= 195, "{stats:?}");
}

#[test]
fn invlpg_of_32_bit_code_drops_all_of_a_large_page() {
    let code = [
        0xa1, 0x00, 0x30, 0x40, 0, // mov eax, [0x403000]
        0xc7, 0x05, 0x10, 0x10, 0x01, 0, 0x87, 0, 0x20, 0, // mov dword [0x11010], 0x200087
        0x0f, 0x01, 0x3d, 0, 0, 0x40, 0, // invlpg [0x400000]
        0x8b, 0x1d, 0x00, 0x30, 0x40, 0, // mov ebx, [0x403000]
        0xf4,
    ];
    let mut cpu = flat_cpu(0x1000, 0x8000);
    let mut bus = bus_with(0x1000, &code);
    paged_pae(&mut cpu, &mut bus, false);
    let mem = bus.ram.as_mut_slice();
    mem[0x11010..0x11018].copy_from_slice(&0x87u64.to_le_bytes());
    mem[0x3000..0x3004].copy_from_slice(&0x1111_1111u32.to_le_bytes());
    mem[0x20_3000..0x20_3004].copy_from_slice(&0x2222_2222u32.to_le_bytes());
    run_jit(&mut cpu, &mut bus);
    assert_eq!((cpu.regs[0], cpu.regs[3]), (0x1111_1111, 0x2222_2222));
}
