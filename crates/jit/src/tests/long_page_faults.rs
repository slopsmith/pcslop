//! `page_faults.rs` for 64-bit guests.

use super::*;
use x86::cpu::{DescriptorTable, flags};

const GDT: usize = 0x2100;
const TSS: usize = 0x2200;
const LOG_AT: usize = 0x2f00;
const LOG: u64 = 0x3_0000;
const ENTRY: usize = 0x3000;
const HALT: usize = 0x3800;
const IDT: usize = 0x4000;
const PAGES: u64 = 0x10_0000;
const COUNT: u64 = 40;
const TABLE: usize = 0x1_3000;

struct Guest {
    user: bool,
    pte: u64,
    op: Vec<u8>,
}

fn put(ram: &mut [u8], at: usize, v: u64) {
    ram[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

fn gate(ram: &mut [u8], v: usize, sel: u16, to: u64, kind: u64) {
    put(ram, IDT + 16 * v, to & 0xffff | (sel as u64) << 16 | kind << 40 | (to >> 16 & 0xffff) << 48);
    put(ram, IDT + 16 * v + 8, to >> 32);
}

impl Guest {
    fn setup(&self) -> (Cpu, FlatBus) {
        let mut code = vec![0x48, 0x05, 0xf3, 0xff, 0xff, 0x7f]; // add rax, 0x7ffffff3
        code.extend(&self.op);
        code.extend([0x9c, 0x5d]); // pushfq; pop rbp
        code.extend([0x48, 0x11, 0xc3, 0x4c, 0x01, 0xc3, 0x48, 0x01, 0xeb]); // adc rbx, rax; add rbx, r8; add rbx, rbp
        code.extend([0x48, 0x81, 0xc6, 0, 0x10, 0, 0]); // add rsi, 0x1000
        code.extend([0xff, 0xc9, 0x0f, 0x85]); // dec ecx; jnz to the start
        code.extend((-(code.len() as i32 + 4)).to_le_bytes());
        code.extend([0xcd, 0x80]); // int 0x80
        let (mut cpu, mut bus) = machine(&code);
        let mut entry = vec![0x50, 0x53]; // push rax; push rbx
        entry.extend([0x48, 0xbb]); // mov rbx, LOG_AT
        entry.extend((HIGH + LOG_AT as u64).to_le_bytes());
        entry.extend([0x48, 0x8b, 0x1b, 0x0f, 0x20, 0xd0, 0x48, 0x89, 0x03]); // mov rbx, [rbx]; mov rax, cr2; mov [rbx], rax
        for i in 0..6 {
            // mov rax, [rsp+16+8i]; mov [rbx+8+8i], rax
            entry.extend([0x48, 0x8b, 0x44, 0x24, 16 + 8 * i, 0x48, 0x89, 0x43, 8 + 8 * i]);
        }
        entry.extend([0x48, 0x83, 0xc3, 0x40, 0x48, 0x89, 0xd8]); // add rbx, 64; mov rax, rbx
        entry.extend([0x48, 0xa3]); // mov [LOG_AT], rax
        entry.extend((HIGH + LOG_AT as u64).to_le_bytes());
        entry.extend([0x0f, 0x20, 0xd0, 0x48, 0xc1, 0xe8, 12]); // mov rax, cr2; shr rax, 12
        entry.extend([0x25, 0xff, 0x01, 0, 0]); // and eax, 0x1ff
        entry.extend([0x48, 0xbb]); // mov rbx, TABLE
        entry.extend((HIGH + TABLE as u64).to_le_bytes());
        entry.extend([0x48, 0x8d, 0x1c, 0xc3]); // lea rbx, [rbx+rax*8]
        entry.extend([0x48, 0x83, 0x0b, 7, 0x48, 0x0f, 0xba, 0x33, 63]); // or qword [rbx], 7; btr qword [rbx], 63
        entry.extend([0x0f, 0x20, 0xd0, 0x0f, 0x01, 0x38]); // mov rax, cr2; invlpg [rax]
        entry.extend([0x5b, 0x58, 0x48, 0x83, 0xc4, 8, 0x48, 0xcf]); // pop rbx; pop rax; add rsp, 8; iretq

        let ram = bus.ram.as_mut_slice();
        ram[ENTRY..ENTRY + entry.len()].copy_from_slice(&entry);
        ram[HALT] = 0xf4;
        put(ram, LOG_AT, HIGH + LOG);
        let descriptors = [
            0,
            0x00af_9b00_0000_ffff,
            0x00cf_9300_0000_ffff,
            0x00af_fb00_0000_ffff,
            0x00cf_f300_0000_ffff,
            0x00af_fb00_0000_ffff,
            0x00af_9b00_0000_ffff,
        ];
        for (i, d) in descriptors.into_iter().enumerate() {
            put(ram, GDT + 8 * i, d);
        }
        put(ram, TSS + 4, HIGH + 0x9008); // the CPU aligns it
        put(ram, TSS + 0x24, HIGH + 0xa000);
        for v in 0..0x81 {
            gate(ram, v, 8, HIGH + HALT as u64, 0xee);
        }
        gate(ram, 14, 8, HIGH + ENTRY as u64, 0x8e);
        ram[PAGES as usize..][..(COUNT as usize + 1) << 12].fill(0xc3);
        for page in 0..COUNT {
            put(ram, TABLE + 8 * (PAGES >> 12 | page) as usize, (PAGES + (page << 12)) | self.pte);
        }

        cpu.gdtr = DescriptorTable { base: HIGH + GDT as u64, limit: 0x37 };
        cpu.idtr = DescriptorTable { base: HIGH + IDT as u64, limit: 0x80f };
        cpu.tr = Segment { selector: 0x38, attr: attr::P | 11, base: HIGH + TSS as u64, limit: 0x67 };
        cpu.eflags |= flags::IF;
        cpu.regs[4] = 0x7000 | if self.user { 0 } else { HIGH };
        if self.user {
            cpu.eip &= !HIGH;
            for (i, seg) in cpu.segs.iter_mut().enumerate() {
                seg.selector = if i == CS { 0x2b } else { 0x23 };
                seg.attr |= 3 << 5;
            }
        } else {
            cpu.segs[SS] = Segment::default();
        }
        cpu.regs[0] = 0x1234_5678;
        cpu.regs[1] = COUNT;
        cpu.regs[6] = PAGES | if self.user { 0 } else { HIGH };
        cpu.regs[7] = cpu.regs[6] & HIGH | 0x3_8000;
        for (i, r) in cpu.regs[8..].iter_mut().enumerate() {
            *r = 0x1111_2222_3333 * (i as u64 + 1);
        }
        (cpu, bus)
    }

    /// Runs the guest in the interpreter and the JIT and compares them, except
    /// for the flags in `dead` that the handler sees (see `page_faults.rs`).
    fn compare(&self, dead: u32, change: impl Fn(&mut Cpu, &mut FlatBus)) -> Stats {
        let ((mut a, mut bus_a), (mut b, mut bus_b)) = (self.setup(), self.setup());
        change(&mut a, &mut bus_a);
        change(&mut b, &mut bus_b);
        run_interp(&mut a, &mut bus_a);
        let stats = run_jit(&mut b, &mut bus_b);
        let case = format!("{:02x?} user {} entry {:x}", self.op, self.user, self.pte);
        if dead != 0 {
            for bus in [&mut bus_a, &mut bus_b] {
                let ram = bus.ram.as_mut_slice();
                ram[0x6f00..0x7000].fill(0);
                ram[0x8f00..0x9000].fill(0);
                for i in 0..2 * COUNT as usize {
                    let at = LOG as usize + 64 * i + 32;
                    let flags = u32::from_le_bytes(ram[at..at + 4].try_into().unwrap());
                    ram[at..at + 4].copy_from_slice(&(flags & !dead).to_le_bytes());
                }
            }
        }
        for i in 0..2 * COUNT as usize {
            let [x, y]: [[u64; 7]; 2] = [&bus_a, &bus_b].map(|bus| {
                std::array::from_fn(|k| {
                    let at = LOG as usize + 64 * i + 8 * k;
                    u64::from_le_bytes(bus.ram.as_slice()[at..at + 8].try_into().unwrap())
                })
            });
            assert_eq!(x, y, "{case}: CR2, error code, RIP, CS, RFLAGS, RSP and SS of fault {i}");
        }
        assert_eq!(a.regs, b.regs, "{case}: registers");
        assert_eq!((a.eip, a.cr2, a.eflags, a.segs), (b.eip, b.cr2, b.eflags, b.segs), "{case}");
        assert_eq!(a.xmm, b.xmm, "{case}: XMM registers");
        if let Some(i) = (0..RAM).find(|&i| bus_a.ram.as_slice()[i] != bus_b.ram.as_slice()[i]) {
            panic!("{case}: memory differs at {i:#x}");
        }
        stats
    }
}

const READ: &[u8] = &[0x4c, 0x8b, 0x06]; // mov r8, [rsi]
const CALL: &[u8] = &[0xff, 0xd6]; // call rsi
const NX: u64 = 1 << 63;

/// Instructions that access the page at RSI, and the flags that they overwrite.
const OPS: &[(&[u8], u32)] = &[
    (READ, 0),
    (CALL, 0),
    (&[0x48, 0x89, 0x06], 0),                                     // mov [rsi], rax
    (&[0x4c, 0x01, 0x4e, 0x08], flags::ARITH),                    // add [rsi+8], r9
    (&[0xf0, 0x4c, 0x0f, 0xc1, 0x16], flags::ARITH),              // lock xadd [rsi], r10
    (&[0x87, 0x06], 0),                                           // xchg [rsi], eax
    (&[0xff, 0x36, 0x41, 0x58], 0),                               // push qword [rsi]; pop r8
    (&[0x48, 0x89, 0x86, 0xfb, 0x0f, 0, 0], 0),                   // mov [rsi+0xffb], rax
    (&[0x56, 0x48, 0xa5, 0x5e], 0),                               // push rsi; movsq; pop rsi
    (&[0x56, 0x57, 0x51, 0xb1, 9, 0xf3, 0x48, 0xa5, 0x59, 0x5f, 0x5e], 0), // rep movsq from rsi
    (&[0x56, 0x57, 0x51, 0x48, 0x87, 0xf7, 0xb1, 9, 0xf3, 0xab, 0x59, 0x5f, 0x5e], 0), // rep stosd at rsi
    (&[0x44, 0x0f, 0x10, 0x06], 0),                               // movups xmm8, [rsi]
    (&[0x66, 0x0f, 0xfe, 0x06], 0),                               // paddd xmm0, [rsi]
    (&[0x66, 0x4c, 0x0f, 0x6e, 0xc8, 0x44, 0x0f, 0x11, 0x0e], 0), // movq xmm9, rax; movups [rsi], xmm9
];

fn faults() {
    for &(op, dead) in OPS {
        for user in [true, false] {
            for pte in [0, 5, 3, NX] {
                let stats = Guest { user, pte, op: op.to_vec() }.compare(dead, |_, _| {});
                let all = stats.page_faults + stats.vm_page_faults;
                // The interpreter may take one itself while it runs on after an exit.
                assert!(pte & 7 != 0 || all >= COUNT - 2, "{op:02x?}: the pages did not fault: {stats:?}");
                assert!(all < COUNT - 2 || stats.page_faults <= 6, "{op:02x?} user {user} entry {pte:x}: faults left the VM: {stats:?}");
            }
        }
    }
}

#[test]
fn page_faults_in_64_bit_code_match_the_interpreter() {
    faults();
}

#[test]
fn page_faults_in_64_bit_code_match_the_interpreter_with_several_cpus() {
    SMP.with(|s| s.set(true));
    faults();
}

#[test]
fn fetches_from_nx_pages_in_64_bit_code_match_the_interpreter() {
    for user in [true, false] {
        Guest { user, pte: NX | 7, op: CALL.to_vec() }.compare(0, |_, _| {});
    }
}

#[test]
fn a_fault_with_a_stack_from_the_interrupt_stack_table_stays_in_the_vm() {
    for user in [true, false] {
        let stats = Guest { user, pte: 0, op: READ.to_vec() }.compare(0, |_, bus| {
            gate(bus.ram.as_mut_slice(), 14, 8, HIGH + ENTRY as u64, 0x8f);
            bus.ram.as_mut_slice()[IDT + 16 * 14 + 4] = 1;
        });
        assert!(stats.vm_page_faults >= COUNT - 4, "{stats:?}");
    }
}

#[test]
fn unusual_deliveries_in_64_bit_code_go_to_the_host() {
    type Change = fn(&mut Cpu, &mut FlatBus);
    let cases: &[(&str, bool, Change)] = &[
        ("a gate that is not present", true, |_, bus| gate(bus.ram.as_mut_slice(), 14, 8, HIGH + ENTRY as u64, 0x0e)),
        ("another kernel code segment", true, |_, bus| gate(bus.ram.as_mut_slice(), 14, 0x30, HIGH + ENTRY as u64, 0x8e)),
        ("another kernel code segment in the kernel", false, |_, bus| gate(bus.ram.as_mut_slice(), 14, 0x30, HIGH + ENTRY as u64, 0x8e)),
        ("a handler that is not canonical", true, |_, bus| gate(bus.ram.as_mut_slice(), 14, 8, 1 << 50, 0x8e)),
        ("a short IDT", true, |c, _| c.idtr.limit = 0xdf),
        ("a frame across two pages", true, |_, bus| put(bus.ram.as_mut_slice(), TSS + 4, HIGH + 0x9020)),
    ];
    for &(what, user, change) in cases {
        let stats = Guest { user, pte: 0, op: READ.to_vec() }.compare(0, change);
        assert_eq!(stats.vm_page_faults, 0, "{what}: {stats:?}");
        assert!(stats.page_faults > 0, "{what}: nothing faulted: {stats:?}");
    }
}
