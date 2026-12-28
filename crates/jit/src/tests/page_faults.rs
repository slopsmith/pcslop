//! Guest page faults, which the runtime delivers without an exit when it can,
//! against the interpreter's.

use super::*;
use x86::cpu::{DescriptorTable, cr4, flags};
use x86::cpuid::Model;

const GDT: usize = 0x2000;
const TSS: usize = 0x2100;
const IDT: usize = 0x2800;
const LOG_AT: usize = 0x2f00;
const LOG: u32 = 0x3_0000;
const HANDLER: usize = 0x3000;
const HALT: usize = 0x3800;
const STACK0: u32 = 0x9000;
/// The program touches one of these pages after the other.
const PAGES: u32 = 0x10_0000;
const COUNT: u32 = 40;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Tables {
    Plain,
    Pae,
}

struct Guest {
    user: bool,
    tables: Tables,
    /// The low bits of the entries of `PAGES`.
    pte: u32,
    xd: bool,
    op: Vec<u8>,
    /// Each round of the loop runs in another mapping of the code.
    moves: bool,
}

impl Guest {
    fn new(user: bool, op: &[u8]) -> Guest {
        Guest { user, tables: Tables::Plain, pte: 0, xd: false, op: op.to_vec(), moves: false }
    }

    fn setup(&self) -> (Cpu, FlatBus) {
        let mut code = vec![0x05, 0xf3, 0xff, 0xff, 0x7f]; // add eax, 0x7ffffff3
        code.extend(&self.op);
        code.extend([0x9c, 0x5d, 0x11, 0xc3, 0x01, 0xeb]); // pushfd; pop ebp; adc ebx, eax; add ebx, ebp
        code.extend([0x81, 0xc6, 0, 0x10, 0, 0]); // add esi, 0x1000
        if self.moves {
            code.extend([0xe8, 0, 0, 0, 0, 0x5a]); // call $+5; pop edx
            let start = (code.len() as i8 - 1).wrapping_neg() as u8;
            code.extend([0x81, 0xf2, 0, 0, 0x40, 0, 0x83, 0xc2, start]); // xor edx, 4 MiB; add edx, the start
            code.extend([0x49, 0x74, 0x02, 0xff, 0xe2]); // dec ecx; jz +2; jmp edx
        } else {
            code.push(0x49); // dec ecx
            code.extend([0x0f, 0x85]); // jnz to the start
            code.extend((-(code.len() as i32 + 4)).to_le_bytes());
        }
        code.extend([0xcd, 0x80]); // int 0x80
        let mut cpu = flat_cpu(0x1000, 0x7000);
        let mut bus = bus_with(0x1000, &code);
        let pae = self.tables == Tables::Pae;
        match self.tables {
            Tables::Plain => paged(&mut cpu, &mut bus, false),
            Tables::Pae => paged_pae(&mut cpu, &mut bus, false),
        }
        if self.moves {
            let (at, entry) = if pae { (0x1_1010, 0x1_2007u32) } else { (0x1_0004, 0x1_1007) };
            bus.ram.as_mut_slice()[at..at + 4].copy_from_slice(&entry.to_le_bytes());
        }
        cpu.cr4 |= cr4::OSFXSR;
        cpu.no_execute = pae;

        let mut handler = vec![
            0x50, 0x53, // push eax; push ebx
            0x8b, 0x1d, 0, 0x2f, 0, 0, // mov ebx, [LOG_AT]
            0x0f, 0x20, 0xd0, // mov eax, cr2
            0x89, 0x03, // mov [ebx], eax
        ];
        for i in 0..6 {
            handler.extend([0x8b, 0x44, 0x24, 8 + 4 * i, 0x89, 0x43, 4 + 4 * i]); // mov eax, [esp+8+4i]; mov [ebx+4+4i], eax
        }
        handler.extend([0x83, 0xc3, 0x20, 0x89, 0x1d, 0, 0x2f, 0, 0]); // add ebx, 32; mov [LOG_AT], ebx
        handler.extend([0x0f, 0x20, 0xd0, 0xc1, 0xe8, 12]); // mov eax, cr2; shr eax, 12
        if pae {
            handler.extend([0x83, 0x0c, 0xc5, 0, 0x20, 0x01, 0, 7]); // or dword [eax*8+0x12000], 7
            handler.extend([0xc7, 0x04, 0xc5, 4, 0x20, 0x01, 0, 0, 0, 0, 0]); // mov dword [eax*8+0x12004], 0
        } else {
            handler.extend([0x83, 0x0c, 0x85, 0, 0x10, 0x01, 0, 7]); // or dword [eax*4+0x11000], 7
        }
        handler.extend([0x0f, 0x20, 0xd0, 0x0f, 0x01, 0x38]); // mov eax, cr2; invlpg [eax]
        handler.extend([0x5b, 0x58, 0x83, 0xc4, 4, 0xcf]); // pop ebx; pop eax; add esp, 4; iretd

        let ram = bus.ram.as_mut_slice();
        ram[HANDLER..HANDLER + handler.len()].copy_from_slice(&handler);
        ram[HALT] = 0xf4;
        ram[LOG_AT..LOG_AT + 4].copy_from_slice(&LOG.to_le_bytes());
        let descriptors: [u64; 7] = [
            0,
            0x00cf_9b00_0000_ffff,
            0x00cf_9300_0000_ffff,
            0x00cf_fb00_0000_ffff,
            0x00cf_f300_0000_ffff,
            0x0000_8b00_0000_0067 | (TSS as u64) << 16,
            0x00cf_9b00_0000_ffff,
        ];
        for (i, d) in descriptors.into_iter().enumerate() {
            ram[GDT + 8 * i..GDT + 8 * i + 8].copy_from_slice(&d.to_le_bytes());
        }
        ram[TSS + 4..TSS + 8].copy_from_slice(&STACK0.to_le_bytes());
        ram[TSS + 8..TSS + 12].copy_from_slice(&0x10u32.to_le_bytes());
        for v in 0..0x81 {
            gate(ram, v, 0x08, HALT as u32, 0xee);
        }
        gate(ram, 14, 0x08, HANDLER as u32, 0x8e);
        ram[PAGES as usize..][..(COUNT as usize + 1) << 12].fill(0xc3);
        for page in 0..COUNT {
            let page = PAGES >> 12 | page;
            let entry = (page << 12 | self.pte).to_le_bytes();
            if pae {
                let at = 0x1_2000 + 8 * page as usize;
                ram[at..at + 4].copy_from_slice(&entry);
                ram[at + 7] = (self.xd as u8) << 7;
            } else {
                let at = 0x1_1000 + 4 * page as usize;
                ram[at..at + 4].copy_from_slice(&entry);
            }
        }

        cpu.gdtr = DescriptorTable { base: GDT as u64, limit: 0x37 };
        cpu.idtr = DescriptorTable { base: IDT as u64, limit: 0x407 };
        cpu.tr = Segment { selector: 0x28, attr: attr::P | 11, base: TSS as u64, limit: 0x67 };
        cpu.sysenter_cs = 8;
        cpu.eflags |= flags::IF;
        if self.user {
            for (i, seg) in cpu.segs.iter_mut().enumerate() {
                seg.selector = if i == CS { 0x1b } else { 0x23 };
                seg.attr |= 3 << 5;
            }
        }
        cpu.regs[0] = 0x1234_5678;
        cpu.regs[1] = COUNT as u64;
        cpu.regs[6] = PAGES as u64;
        cpu.regs[7] = 0x3_8000;
        (cpu, bus)
    }

    /// Runs the guest in the interpreter and the JIT, and compares all there is.
    fn compare(&self, change: impl Fn(&mut Cpu, &mut FlatBus)) -> Stats {
        self.compare_but(0, change)
    }

    /// `compare`, except for the flags in `dead` that the handler sees: ones that
    /// the instruction overwrites are not kept up to date for it.
    fn compare_but(&self, dead: u32, change: impl Fn(&mut Cpu, &mut FlatBus)) -> Stats {
        let ((mut a, mut bus_a), (mut b, mut bus_b)) = (self.setup(), self.setup());
        change(&mut a, &mut bus_a);
        change(&mut b, &mut bus_b);
        run_interp(&mut a, &mut bus_a);
        let mut count = 0;
        let stats = run_jit_with(&mut b, &mut bus_b, |_| {}, |jit| count = jit.instructions());
        let case = format!("{:02x?} user {} {:?} entry {:x} xd {}", self.op, self.user, self.tables, self.pte, self.xd);
        if dead != 0 {
            // The frames themselves, and the handler's copies of EFLAGS.
            for bus in [&mut bus_a, &mut bus_b] {
                let ram = bus.ram.as_mut_slice();
                ram[0x6f00..0x7000].fill(0);
                ram[0x8f00..0x9000].fill(0);
                for i in 0..2 * COUNT as usize {
                    let at = LOG as usize + 32 * i + 16;
                    let flags = u32::from_le_bytes(ram[at..at + 4].try_into().unwrap());
                    ram[at..at + 4].copy_from_slice(&(flags & !dead).to_le_bytes());
                }
            }
        }
        let log = |bus: &FlatBus| -> Vec<[u32; 8]> {
            let bytes = &bus.ram.as_slice()[LOG as usize..][..2 * COUNT as usize * 32];
            bytes.chunks(32).map(|e| std::array::from_fn(|i| u32::from_le_bytes(e[4 * i..4 * i + 4].try_into().unwrap()))).collect()
        };
        for (i, (x, y)) in log(&bus_a).iter().zip(log(&bus_b)).enumerate() {
            assert_eq!(*x, y, "{case}: CR2, error code, EIP, CS, EFLAGS, ESP and SS of fault {i}");
        }
        assert!(count < 100_000, "{case}: {count} instructions");
        assert_eq!(a.regs, b.regs, "{case}: registers");
        assert_eq!((a.eip, a.cr2, a.eflags), (b.eip, b.cr2, b.eflags), "{case}: EIP, CR2 and EFLAGS");
        assert_eq!(a.segs.map(|s| (s.selector, s.base)), b.segs.map(|s| (s.selector, s.base)), "{case}: segments");
        assert_eq!((a.xmm, a.fpu.tags), (b.xmm, b.fpu.tags), "{case}: XMM and x87 registers");
        if let Some(i) = (0..RAM).find(|&i| bus_a.ram.as_slice()[i] != bus_b.ram.as_slice()[i]) {
            panic!("{case}: memory differs at {i:#x}");
        }
        stats
    }
}

fn gate(ram: &mut [u8], v: usize, sel: u16, to: u32, kind: u8) {
    set_gate(ram, IDT, v, sel, to, kind);
}

pub(super) fn set_gate(ram: &mut [u8], idt: usize, v: usize, sel: u16, to: u32, kind: u8) {
    let g = to as u64 & 0xffff | (sel as u64) << 16 | (kind as u64) << 40 | (to as u64 >> 16) << 48;
    ram[idt + 8 * v..idt + 8 * v + 8].copy_from_slice(&g.to_le_bytes());
}

fn set_pte(bus: &mut FlatBus, page: usize, entry: u32) {
    let at = 0x1_1000 + 4 * page;
    bus.ram.as_mut_slice()[at..at + 4].copy_from_slice(&entry.to_le_bytes());
}

const READ: &[u8] = &[0x8b, 0x16]; // mov edx, [esi]
const WRITE: &[u8] = &[0x89, 0x06]; // mov [esi], eax
const CALL: &[u8] = &[0xff, 0xd6]; // call esi

const ARITH: u32 = flags::ARITH;

/// Instructions that access the page at ESI, whether x87, MMX or SSE state may
/// be in registers at the fault, which sends it to the host, and the flags that
/// they overwrite.
const OPS: &[(&[u8], bool, u32)] = &[
    (READ, false, 0),
    (WRITE, false, 0),
    (CALL, false, 0),
    (&[0x01, 0x06], false, ARITH),                                             // add [esi], eax
    (&[0x11, 0x46, 0x10], false, ARITH),                                       // adc [esi+0x10], eax
    (&[0xfe, 0x46, 0x03], false, ARITH & !flags::CF),                          // inc byte [esi+3]
    (&[0xf0, 0x0f, 0xc1, 0x06], false, ARITH),                                 // lock xadd [esi], eax
    (&[0x87, 0x06], false, 0),                                                 // xchg [esi], eax
    (&[0xd1, 0x26], false, ARITH),                                             // shl dword [esi], 1
    (&[0x3b, 0x06], false, ARITH),                                             // cmp eax, [esi]
    (&[0xff, 0x36, 0x5a], false, 0),                                           // push dword [esi]; pop edx
    (&[0x52, 0x8f, 0x06], false, 0),                                           // push edx; pop dword [esi]
    (&[0x89, 0x86, 0xfe, 0x0f, 0, 0], false, 0),                               // mov [esi+0xffe], eax
    (&[0x8b, 0x96, 0xfd, 0x0f, 0, 0], false, 0),                               // mov edx, [esi+0xffd]
    (&[0x56, 0xa5, 0x5e], false, 0),                                           // push esi; movsd; pop esi
    (&[0x56, 0x57, 0x87, 0xf7, 0xab, 0x87, 0xf7, 0x5f, 0x5e], false, 0),       // stosd at esi
    (&[0x56, 0x57, 0x51, 0xb1, 9, 0xf3, 0xa5, 0x59, 0x5f, 0x5e], false, 0),    // rep movsd from esi
    (&[0x56, 0x57, 0x51, 0x87, 0xf7, 0xb1, 9, 0xf3, 0xab, 0x59, 0x5f, 0x5e], false, 0), // rep stosd at esi
    (&[0xdd, 0x06, 0xdd, 0x1f], true, 0),                                      // fld qword [esi]; fstp qword [edi]
    (&[0xd9, 0xe8, 0xdc, 0x06, 0xdd, 0x1f], true, 0),                          // fld1; fadd qword [esi]; fstp qword [edi]
    (&[0xd9, 0xe8, 0xdd, 0x1e], true, 0),                                      // fld1; fstp qword [esi]
    (&[0x0f, 0x10, 0x06], true, 0),                                            // movups xmm0, [esi]
    (&[0x66, 0x0f, 0xef, 0xc1, 0x66, 0x0f, 0xfe, 0x06], true, 0),              // pxor xmm0, xmm1; paddd xmm0, [esi]
    (&[0x66, 0x0f, 0x6e, 0xc0, 0x0f, 0x11, 0x06], true, 0),                    // movd xmm0, eax; movups [esi], xmm0
    (&[0x0f, 0x6e, 0xc0, 0x0f, 0x7f, 0x06, 0x0f, 0x77], true, 0),              // movd mm0, eax; movq [esi], mm0; emms
];

/// Every operation from user and kernel code, on pages that are absent, read-only
/// or the supervisor's.
fn faults() {
    faults_from(false);
}

fn faults_from(moves: bool) {
    for &(op, simd, dead) in OPS {
        for user in [true, false] {
            for tables in [Tables::Plain, Tables::Pae] {
                for pte in [0, 5, 3] {
                    let guest = Guest { tables, pte, moves, ..Guest::new(user, op) };
                    let stats = guest.compare_but(dead, |_, _| {});
                    let all = stats.page_faults + stats.vm_page_faults;
                    if !simd && all >= COUNT as u64 {
                        assert!(stats.page_faults <= 6, "{op:02x?} user {user} {tables:?} entry {pte:x}: faults left the VM: {stats:?}");
                    }
                    assert!(pte != 0 || all >= COUNT as u64, "{op:02x?}: the pages did not fault: {stats:?}");
                }
            }
        }
    }
}

#[test]
fn page_faults_match_the_interpreter() {
    faults();
}

#[test]
fn page_faults_have_the_address_of_the_mapping_the_code_runs_in() {
    faults_from(true);
}

#[test]
fn page_faults_in_tier_2_have_the_address_of_the_mapping_the_code_runs_in() {
    TIER2.with(|t| t.set(true));
    faults_from(true);
}

#[test]
fn page_faults_match_the_interpreter_in_tier_2() {
    in_tier2(faults);
}

#[test]
fn page_faults_match_the_interpreter_in_48_bit_space() {
    in_full48(faults);
}

#[test]
fn page_faults_match_the_interpreter_with_several_cpus() {
    SMP.with(|s| s.set(true));
    faults();
}

#[test]
fn a_push_onto_an_absent_page_faults_before_esp_moves() {
    // mov edx, esp; lea esp, [esi+8]; push eax; mov esp, edx
    let stats = Guest::new(true, &[0x89, 0xe2, 0x8d, 0x66, 0x08, 0x50, 0x89, 0xd4]).compare(|_, _| {});
    assert!(stats.vm_page_faults >= COUNT as u64 - 4, "{stats:?}");
}

#[test]
fn fetches_from_xd_pages_have_the_fetch_bit_in_their_error_code() {
    for user in [true, false] {
        let guest = Guest { tables: Tables::Pae, xd: true, ..Guest::new(user, CALL) };
        guest.compare(|c, _| c.model = Model::CoreDuo);
    }
}

#[test]
fn faults_in_a_region_without_a_shadow_table_reach_the_guest() {
    // mov edx, [esi]; add esi, 0x3ff000: each access is 4 MiB after the last.
    let stats = Guest::new(true, &[0x8b, 0x16, 0x81, 0xc6, 0, 0xf0, 0x3f, 0]).compare_but(ARITH, |c, bus| {
        (c.regs[1], c.regs[6]) = (20, 4 << 22);
        for i in 4..24u32 {
            let at = 0x1_0000 + 4 * i as usize;
            bus.ram.as_mut_slice()[at..at + 4].copy_from_slice(&(0x1_1007 + (i << 12)).to_le_bytes());
        }
    });
    assert!(stats.vm_page_faults >= 16, "{stats:?}");
}

#[test]
fn a_trap_gate_leaves_interrupts_on() {
    let stats = Guest::new(true, WRITE).compare(|_, bus| gate(bus.ram.as_mut_slice(), 14, 8, HANDLER as u32, 0x8f));
    assert!(stats.vm_page_faults >= COUNT as u64 - 4, "{stats:?}");
}

#[test]
fn the_gate_need_not_lead_to_the_segments_of_sysenter() {
    let stats = Guest::new(true, READ).compare(|c, bus| {
        let ram = bus.ram.as_mut_slice();
        ram.copy_within(GDT + 8..GDT + 0x18, GDT + 0x38);
        ram[TSS + 8] = 0x40;
        gate(ram, 14, 0x38, HANDLER as u32, 0x8e);
        c.gdtr.limit = 0x47;
    });
    assert!(stats.vm_page_faults >= COUNT as u64 - 4, "{stats:?}");
}

/// Mac OS X's kernel runs with a CS from its LDT but handles faults with one from the GDT.
#[test]
fn a_kernel_fault_may_go_to_another_flat_code_segment_and_back() {
    let handler_in_0x30 = |c: &mut Cpu, bus: &mut FlatBus| {
        gate(bus.ram.as_mut_slice(), 14, 0x30, HANDLER as u32, 0x8e);
        c.gdtr.limit = 0x3f;
    };
    let from_gdt = Guest::new(false, READ).compare(handler_in_0x30);
    let from_ldt = Guest::new(false, READ).compare(|c, bus| {
        handler_in_0x30(c, bus);
        bus.ram.as_mut_slice().copy_within(GDT + 8..GDT + 0x10, GDT + 0x100);
        c.ldtr = Segment { selector: 0x38, attr: attr::P | 2, base: GDT as u64 + 0x100, limit: 7 };
        c.segs[CS].selector = 4;
    });
    for stats in [from_gdt, from_ldt] {
        assert!(stats.vm_page_faults >= COUNT as u64 - 4, "{stats:?}");
        assert!(stats.interp_exits < 10, "IRET left translated code: {stats:?}");
    }
}

#[test]
fn iret_to_a_kernel_segment_that_is_not_flat_matches_the_interpreter() {
    Guest::new(false, READ).compare(|_, bus| {
        let ram = bus.ram.as_mut_slice();
        gate(ram, 14, 0x30, HANDLER as u32, 0x8e);
        ram[GDT + 0xe] = 0xc7;
    });
    Guest::new(false, READ).compare(|c, bus| {
        gate(bus.ram.as_mut_slice(), 14, 0x30, HANDLER as u32, 0x8e);
        bus.ram.as_mut_slice().copy_within(GDT + 8..GDT + 0x10, GDT + 0x100);
        // The descriptor is past the LDT's limit, so IRET raises #GP.
        c.ldtr = Segment { selector: 0x38, attr: attr::P | 2, base: GDT as u64 + 0x100, limit: 6 };
        c.segs[CS].selector = 4;
    });
}

/// Runs INT 0x81 in a loop, with a handler in the kernel that reads its frame.
fn int_loop(user: bool, change: impl Fn(&mut Cpu, &mut FlatBus)) -> Stats {
    let guest = Guest::new(user, READ);
    let setup = || {
        let (mut cpu, mut bus) = guest.setup();
        let code = [
            0x3d, 0x78, 0x56, 0x34, 0x12, // cmp eax, 0x12345678
            0xcd, 0x81, // int 0x81
            0x9c, 0x5d, 0x01, 0xeb, // pushfd; pop ebp; add ebx, ebp
            0x05, 0xf3, 0xff, 0xff, 0x7f, // add eax, 0x7ffffff3
            0x49, 0x75, 0xed, // dec ecx; jnz to the start
            0xcd, 0x80, // int 0x80
        ];
        let handler = [
            0x03, 0x1c, 0x24, // add ebx, [esp]
            0x33, 0x5c, 0x24, 0x04, // xor ebx, [esp+4]
            0x03, 0x5c, 0x24, 0x08, // add ebx, [esp+8]
            0x9c, 0x5a, 0x01, 0xd3, // pushfd; pop edx; add ebx, edx
            0x33, 0xdc, // xor ebx, esp
            0xcf, // iretd
        ];
        let ram = bus.ram.as_mut_slice();
        ram[0x1000..0x1000 + code.len()].copy_from_slice(&code);
        ram[HANDLER..HANDLER + handler.len()].copy_from_slice(&handler);
        gate(ram, 0x81, 0x08, HANDLER as u32, 0xee);
        cpu.idtr.limit = 0x40f;
        cpu.regs[1] = 500;
        change(&mut cpu, &mut bus);
        (cpu, bus)
    };
    let ((mut a, mut bus_a), (mut b, mut bus_b)) = (setup(), setup());
    run_interp(&mut a, &mut bus_a);
    let stats = run_jit(&mut b, &mut bus_b);
    assert_eq!((a.regs, a.eip, a.cr2), (b.regs, b.eip, b.cr2));
    assert_eq!(a.eflags & ARITH_MASK, b.eflags & ARITH_MASK);
    assert_eq!(a.segs, b.segs);
    assert!(bus_a.ram.as_slice() == bus_b.ram.as_slice(), "memory differs");
    stats
}

#[test]
fn int_enters_the_kernel_in_the_vm() {
    for user in [true, false] {
        for kind in [0xee, 0xef] {
            let stats = int_loop(user, |_, bus| gate(bus.ram.as_mut_slice(), 0x81, 0x08, HANDLER as u32, kind));
            assert!(stats.interp_exits < 10, "user {user}, gate {kind:x}: {stats:?}");
        }
    }
}

#[test]
fn unusual_ints_match_the_interpreter() {
    let cases: &[(&str, bool, Change)] = &[
        ("a gate that user code may not use", true, |_, bus| gate(bus.ram.as_mut_slice(), 0x81, 8, HANDLER as u32, 0x8e)),
        ("a gate past the end of the IDT", true, |c, _| c.idtr.limit = 0x40e),
        ("a gate that is not present", false, |_, bus| gate(bus.ram.as_mut_slice(), 0x81, 8, HANDLER as u32, 0x6e)),
        ("a stack across two pages", true, |_, bus| bus.ram.as_mut_slice()[TSS + 4] = 8),
    ];
    for &(what, user, change) in cases {
        let stats = int_loop(user, change);
        assert!(stats.interp_exits > 0, "{what}: {stats:?}");
    }
    let stats = int_loop(false, |_, bus| gate(bus.ram.as_mut_slice(), 0x81, 8, HANDLER as u32, 0x8e));
    assert!(stats.interp_exits < 10, "the kernel may use a gate of DPL 0: {stats:?}");
}

type Change = fn(&mut Cpu, &mut FlatBus);

#[test]
fn unusual_deliveries_go_to_the_host() {
    let cases: &[(&str, bool, Change)] = &[
        ("a gate that is not present", true, |_, bus| gate(bus.ram.as_mut_slice(), 14, 8, HANDLER as u32, 0x0e)),
        ("a 16-bit gate", true, |_, bus| gate(bus.ram.as_mut_slice(), 14, 8, HALT as u32, 0x86)),
        ("another kernel code segment", true, |_, bus| gate(bus.ram.as_mut_slice(), 14, 0x30, HANDLER as u32, 0x8e)),
        ("a null selector", true, |_, bus| gate(bus.ram.as_mut_slice(), 14, 0, HANDLER as u32, 0x8e)),
        ("a short IDT", true, |c, _| c.idtr.limit = 0x6f),
        ("a 16-bit TSS", true, |c, bus| {
            c.tr.attr = attr::P | 3;
            bus.ram.as_mut_slice()[TSS + 2..TSS + 6].copy_from_slice(&[0, 0x90, 0x10, 0]);
        }),
        ("a frame across two pages", true, |_, bus| bus.ram.as_mut_slice()[TSS + 4] = 8),
        ("a segment with a limit", true, |_, bus| bus.ram.as_mut_slice()[GDT + 0xe] = 0xc7),
    ];
    for &(what, user, change) in cases {
        let stats = Guest::new(user, READ).compare(change);
        assert_eq!(stats.vm_page_faults, 0, "{what}: {stats:?}");
        assert!(stats.page_faults > 0, "{what}: nothing faulted: {stats:?}");
    }
}

#[test]
fn a_frame_on_a_page_with_code_drops_the_code() {
    let stats = Guest::new(true, READ).compare(|_, bus| {
        bus.ram.as_mut_slice()[TSS + 4..TSS + 8].copy_from_slice(&0x1f00u32.to_le_bytes());
    });
    assert!(stats.smc_invalidations > 0, "{stats:?}");
}

#[test]
fn faults_that_cannot_be_delivered_shut_the_cpu_down() {
    let stack: Change = |_, bus| bus.ram.as_mut_slice()[TSS + 4..TSS + 8].copy_from_slice(&0x4_1000u32.to_le_bytes());
    let cases: [(u32, Change); 5] = [
        (0, stack),
        (0x4_0005, stack),
        (0, |c, _| c.idtr.base = 0x4_0000),
        (0, |c, _| c.tr.limit = 5),
        (0, |_, bus| bus.ram.as_mut_slice()[TSS + 8] = 8), // a stack segment that is code
    ];
    for (entry, change) in cases {
        let [mut a, mut b] = [(); 2].map(|_| {
            let (mut cpu, mut bus) = Guest::new(true, READ).setup();
            change(&mut cpu, &mut bus);
            set_pte(&mut bus, 0x40, entry);
            (cpu, bus)
        });
        let exit = (0..1000).find_map(|_| Some(interp::step(&mut a.0, &mut a.1)).filter(|e| *e != interp::Exit::Continue));
        assert_eq!(exit, Some(interp::Exit::Shutdown));
        let _vm = VM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let vm = unsafe { SharedVm::new(b.1.ram.as_ptr(), RAM, 1).unwrap() };
        let mut jit = Jit::with_space(vm.into(), 0, default_space()).unwrap();
        jit.vm_fill = true;
        let exit = jit.run(&mut b.0, &mut b.1).unwrap();
        assert!(matches!(exit, RunExit::Interp(interp::Exit::Shutdown)), "{exit:?}");
        assert_eq!((a.0.regs, a.0.cr2, jit.stats.vm_page_faults), (b.0.regs, b.0.cr2, 0));
    }
}

#[test]
fn faults_from_virtual_8086_code_go_to_the_host() {
    let run = |jit: bool| {
        let (mut cpu, mut bus) = Guest::new(true, READ).setup();
        // mov ax, [si]; add si, 0x1000; dec cx; jnz to the start; int 0x80
        bus.ram.as_mut_slice()[0x1000..0x100b].copy_from_slice(&[0x8b, 0x04, 0x81, 0xc6, 0, 0x10, 0x49, 0x75, 0xf7, 0xcd, 0x80]);
        // push 0x10; pop ds; jmp to the handler
        bus.ram.as_mut_slice()[0x3700..0x3708].copy_from_slice(&[0x6a, 0x10, 0x1f, 0xe9, 0xf8, 0xf8, 0xff, 0xff]);
        gate(bus.ram.as_mut_slice(), 14, 8, 0x3700, 0x8e);
        for page in 0x50..0x58 {
            set_pte(&mut bus, page, page as u32 * 0x1000);
        }
        cpu.eflags |= flags::VM | flags::IOPL;
        for (i, seg) in cpu.segs.iter_mut().enumerate() {
            *seg = Segment::real([0x5000, 0x100][(i == CS) as usize]);
            seg.attr |= 3 << 5 | if i == CS { attr::CODE } else { 0 };
        }
        (cpu.eip, cpu.regs[1], cpu.regs[6]) = (0, 8, 0);
        let stats = if jit {
            run_jit(&mut cpu, &mut bus)
        } else {
            run_interp(&mut cpu, &mut bus);
            Stats::default()
        };
        assert_eq!(stats.vm_page_faults, 0);
        (cpu.regs, cpu.cr2, cpu.eip, bus.ram.as_slice()[LOG as usize..][..0x200].to_vec())
    };
    let (a, b) = (run(false), run(true));
    assert_eq!(a.1, 0x5_7000);
    assert_eq!(a, b);
}
