//! Long mode. `scripts/amd64-test` compares single instructions with QEMU;
//! these tests cover the transitions around them and what QEMU gets wrong.

use super::{Exit, step};
use crate::bus::Bus;
use crate::cpu::{CS, Cpu, EAX, EBX, ECX, EDX, ESP, FS, GS, SS, Segment, attr, cr0, cr4, flags};
use crate::cpuid::Model;
use crate::msr;

const CODE: u32 = 0x1000;
const DATA: u32 = 0x2000;
const STACK: u64 = 0x4000;
const GDT: u32 = 0x5000;
const IDT: u32 = 0x6000;
const TSS: u32 = 0x7000;
const HANDLER: u32 = 0x8000;
const RSP0: u64 = 0x9000;
const IST1: u64 = 0xa000;
const PML4: u32 = 0x1_0000;
const PDPT: u32 = 0x1_1000;
const PD: u32 = 0x1_2000;
const PT: u32 = 0x1_3000;
/// Mapped to the same memory as the first 2 MiB.
const KERNEL_HALF: u64 = 0xffff_8000_0000_0000;

const KERNEL_CS: u16 = 0x08;
const KERNEL_SS: u16 = 0x10;
const USER_CS32: u16 = 0x1b;
const USER_SS: u16 = 0x23;
const USER_CS: u16 = 0x2b;

struct Ram {
    mem: Vec<u8>,
    tpr: u8,
}

impl Bus for Ram {
    fn read8(&mut self, addr: u32) -> u8 {
        self.mem[addr as usize & 0xf_ffff]
    }

    fn write8(&mut self, addr: u32, value: u8) {
        self.mem[addr as usize & 0xf_ffff] = value;
    }

    fn code_bytes(&mut self, addr: u32) -> Option<u128> {
        let a = addr as usize & 0xf_ffff;
        self.mem.get(a..a + 16).map(|b| u128::from_le_bytes(b.try_into().unwrap()))
    }

    fn io_read(&mut self, _: u16, _: u8) -> u32 {
        0
    }

    fn io_write(&mut self, _: u16, _: u8, _: u32) {}

    fn apic_tpr(&self) -> u8 {
        self.tpr
    }

    fn set_apic_tpr(&mut self, tpr: u8) {
        self.tpr = tpr;
    }
}

struct Machine {
    cpu: Cpu,
    ram: Ram,
}

impl Machine {
    /// 32-bit protected mode with everything in memory that long mode needs.
    fn protected(model: Model) -> Machine {
        let mut cpu = Cpu::new();
        cpu.model = model;
        let flat = attr::P | attr::S | attr::RW | attr::ACCESSED | attr::DB | attr::G;
        cpu.segs = [Segment { selector: KERNEL_SS, attr: flat, base: 0, limit: u32::MAX }; 6];
        cpu.segs[CS] = Segment { selector: 0x30, attr: flat | attr::CODE, base: 0, limit: u32::MAX };
        cpu.cr0 = cr0::PE | cr0::ET | cr0::NE;
        cpu.cr4 = cr4::OSFXSR | cr4::OSXMMEXCPT;
        cpu.regs[ESP] = STACK;
        (cpu.gdtr.base, cpu.gdtr.limit) = (GDT as u64, 0x4f);
        (cpu.idtr.base, cpu.idtr.limit) = (IDT as u64, 0xfff);
        cpu.tr = Segment { selector: 0x38, attr: attr::P | 11, base: TSS as u64, limit: 0x67 };
        let mut m = Machine { cpu, ram: Ram { mem: vec![0; 1 << 20], tpr: 0 } };
        for (i, d) in [
            0,
            0x00af_9b00_0000_ffff, // 08 kernel code
            0x00cf_9300_0000_ffff, // 10 kernel data
            0x00cf_fb00_0000_ffff, // 18 user code, 32 bits
            0x00cf_f300_0000_ffff, // 20 user data
            0x00af_fb00_0000_ffff, // 28 user code
            0x00cf_9b00_0000_ffff, // 30 kernel code, 32 bits
            0x0000_8900_7000_0067, // 38 TSS
            0xffff_8000,
        ]
        .into_iter()
        .enumerate()
        {
            m.ram.write64(GDT + 8 * i as u32, d);
        }
        for i in 0..512 {
            m.ram.write64(PT + 8 * i, (i as u64) << 12 | 7);
        }
        for (at, entry) in [(PML4, PDPT | 7), (PML4 + 8 * 256, PDPT | 7), (PDPT, PD | 7), (PD, PT | 7)] {
            m.ram.write64(at, entry as u64);
        }
        m.ram.write64(TSS + 4, RSP0);
        m.ram.write64(TSS + 0x24, IST1);
        for vector in 0..256 {
            m.gate(vector, KERNEL_CS, 0x8e, 0);
        }
        m
    }

    /// 64-bit code at CPL 0, entered the way a kernel does it.
    fn new() -> Machine {
        let mut m = Machine::protected(Model::Athlon64);
        m.enter_long_mode();
        m
    }

    fn enter_long_mode(&mut self) {
        self.cpu.cr4 |= cr4::PAE;
        self.cpu.cr3 = PML4 as u64;
        self.wrmsr(msr::EFER, msr::LME | msr::NXE | msr::SCE).unwrap();
        self.cpu.regs[EAX] = (self.cpu.cr0 | cr0::PG) as u64;
        self.ok(&[0x0f, 0x22, 0xc0]); // mov cr0, eax
        assert!(self.cpu.long_mode && !self.cpu.code64(), "paging starts in compatibility mode");
        self.ok(&[0xea, 0x00, 0x10, 0, 0, KERNEL_CS as u8, 0]); // jmp 8:CODE
        assert!(self.cpu.code64());
        self.cpu.eflags = flags::FIXED1;
    }

    fn user() -> Machine {
        let mut m = Machine::new();
        m.iretq(CODE as u64, USER_CS, 0x202, STACK, USER_SS);
        assert_eq!(m.cpu.cpl(), 3);
        m
    }

    fn compat() -> Machine {
        let mut m = Machine::new();
        m.iretq(CODE as u64, USER_CS32, 2, STACK, USER_SS);
        m.cpu.regs[EAX] = USER_SS as u64;
        m.ok(&[0x8e, 0xd8]); // mov ds, eax
        m
    }

    fn iretq(&mut self, rip: u64, cs: u16, rflags: u64, rsp: u64, ss: u16) {
        self.cpu.regs[ESP] = STACK - 40;
        for (i, v) in [rip, cs as u64, rflags, rsp, ss as u64].into_iter().enumerate() {
            self.ram.write64(STACK as u32 - 40 + 8 * i as u32, v);
        }
        self.ok(&[0x48, 0xcf]);
    }

    fn gate(&mut self, vector: u32, sel: u16, access: u32, ist: u32) {
        self.ram.write32(IDT + 16 * vector, (sel as u32) << 16 | HANDLER);
        self.ram.write32(IDT + 16 * vector + 4, access << 8 | ist);
        self.ram.write64(IDT + 16 * vector + 8, KERNEL_HALF >> 32);
    }

    fn wrmsr(&mut self, msr: u32, v: u64) -> Result<(), u8> {
        (self.cpu.regs[ECX], self.cpu.regs[EAX], self.cpu.regs[EDX]) = (msr as u64, v & 0xffff_ffff, v >> 32);
        self.run(&[0x0f, 0x30])
    }

    /// Runs one instruction at `CODE`. The error is the vector that it raised.
    fn run(&mut self, code: &[u8]) -> Result<(), u8> {
        self.ram.mem[CODE as usize..CODE as usize + code.len()].copy_from_slice(code);
        self.cpu.eip = CODE as u64;
        self.step()
    }

    fn step(&mut self) -> Result<(), u8> {
        // Every gate leads to the same place, so CR2 and the stack tell the vectors apart only after a look at the IDT.
        for v in 0..32 {
            let at = IDT + 16 * v;
            let low = self.ram.read32(at);
            self.ram.write32(at, low & 0xffff_0000 | (HANDLER + v));
        }
        assert_eq!(step(&mut self.cpu, &mut self.ram), Exit::Continue);
        match self.cpu.eip.wrapping_sub(KERNEL_HALF + HANDLER as u64) {
            v @ 0..32 => Err(v as u8),
            _ => Ok(()),
        }
    }

    fn ok(&mut self, code: &[u8]) {
        assert_eq!(self.run(code), Ok(()), "{code:02x?}");
    }

    /// The `i`th quadword from the top of the stack.
    fn stack(&mut self, i: u32) -> u64 {
        self.ram.read64((self.cpu.regs[ESP] as u32).wrapping_add(8 * i))
    }
}

#[test]
fn clearing_paging_leaves_long_mode() {
    let mut m = Machine::new();
    m.ram.write32(DATA, CODE);
    m.ram.write16(DATA + 4, 0x30);
    m.ok(&[0xff, 0x2c, 0x25, 0x00, 0x20, 0, 0]); // jmp far [DATA]
    assert!(m.cpu.long_mode && !m.cpu.code64());
    m.cpu.regs[EAX] = (m.cpu.cr0 & !cr0::PG) as u64;
    m.ok(&[0x0f, 0x22, 0xc0]);
    assert!(!m.cpu.long_mode);
}

#[test]
fn paging_with_lme_needs_pae() {
    let mut m = Machine::protected(Model::Athlon64);
    m.cpu.cr3 = PML4 as u64;
    assert_eq!(m.wrmsr(msr::EFER, msr::LME), Ok(()));
    m.cpu.regs[EAX] = (m.cpu.cr0 | cr0::PG) as u64;
    m.ram.mem[CODE as usize..CODE as usize + 3].copy_from_slice(&[0x0f, 0x22, 0xc0]);
    let before = m.cpu.cr0;
    m.cpu.eip = CODE as u64;
    step(&mut m.cpu, &mut m.ram);
    assert_eq!((m.cpu.cr0, m.cpu.long_mode), (before, false));
}

#[test]
fn models_without_long_mode_refuse_lme() {
    let mut m = Machine::protected(Model::Sempron);
    m.run(&[0x90]).unwrap();
    m.cpu.regs[ECX] = msr::EFER as u64;
    (m.cpu.regs[EAX], m.cpu.regs[EDX]) = (msr::LME, 0);
    m.ram.mem[CODE as usize..CODE as usize + 2].copy_from_slice(&[0x0f, 0x30]);
    m.cpu.eip = CODE as u64;
    step(&mut m.cpu, &mut m.ram);
    assert_ne!(m.cpu.eip, CODE as u64 + 2);
}

#[test]
fn lme_cannot_change_while_paging_is_on() {
    let mut m = Machine::new();
    assert_eq!(m.wrmsr(msr::EFER, msr::NXE | msr::SCE), Err(13));
    let mut m = Machine::new();
    assert_eq!(m.wrmsr(msr::EFER, msr::LME | msr::NXE), Ok(()), "LMA is read-only");
    assert!(m.cpu.long_mode);
}

#[test]
fn addresses_that_are_not_canonical_raise_gp_and_ss_through_the_stack() {
    let mut m = Machine::new();
    m.cpu.regs[EBX] = 1 << 47;
    assert_eq!(m.run(&[0x48, 0x8b, 0x03]), Err(13)); // mov rax, [rbx]
    let mut m = Machine::new();
    m.gate(12, KERNEL_CS, 0x8e, 1);
    m.cpu.regs[ESP] = 1 << 47;
    assert_eq!(m.run(&[0x58]), Err(12)); // pop rax
}

#[test]
fn the_nx_bit_stops_fetches_only() {
    let mut m = Machine::new();
    let entry = m.ram.read64(PT + 8 * 2);
    m.ram.write64(PT + 8 * 2, entry | 1 << 63);
    m.ok(&[0x48, 0x8b, 0x04, 0x25, 0x00, 0x20, 0, 0]); // mov rax, [DATA]
    m.cpu.regs[EAX] = DATA as u64;
    m.ok(&[0xff, 0xe0]);
    assert_eq!(m.step(), Err(14));
    assert_eq!((m.stack(0), m.cpu.cr2), (0x11, DATA as u64), "a fetch from a page that is present");
}

#[test]
fn a_2_mib_page_ends_the_walk_in_the_third_table() {
    let mut m = Machine::new();
    m.ram.write64(PD + 8, 0x83);
    m.ram.write32(DATA, 0x1234_5678);
    m.ok(&[0x8b, 0x04, 0x25, 0x00, 0x20, 0x20, 0]); // mov eax, [0x202000]
    assert_eq!(m.cpu.regs[EAX], 0x1234_5678);
    assert_ne!(m.ram.read32(PD + 8) & 0x20, 0, "accessed");
}

#[test]
fn an_interrupt_from_user_mode_takes_rsp0_and_a_null_ss() {
    let mut m = Machine::user();
    assert_eq!(m.run(&[0x0f, 0x0b]), Err(6));
    assert_eq!((m.cpu.regs[ESP], m.cpu.segs[SS].selector, m.cpu.cpl()), (RSP0 - 40, 0, 0));
    let frame: Vec<u64> = (0..5).map(|i| m.stack(i)).collect();
    assert_eq!(frame, [CODE as u64, USER_CS as u64, 0x202 | flags::RF as u64, STACK, USER_SS as u64]);
    assert!(!m.cpu.flag(flags::IF));
}

#[test]
fn an_ist_entry_moves_even_the_kernel_to_its_stack_and_aligns_it() {
    let mut m = Machine::new();
    m.gate(6, KERNEL_CS, 0x8e, 1);
    m.ram.write64(TSS + 0x24, IST1 + 9);
    m.cpu.regs[ESP] = 0x3ff3;
    assert_eq!(m.run(&[0x0f, 0x0b]), Err(6));
    assert_eq!((m.cpu.regs[ESP], m.stack(3)), (IST1 - 40, 0x3ff3));
}

#[test]
fn a_fault_with_nowhere_to_push_its_frame_becomes_a_double_fault() {
    let mut m = Machine::new();
    m.gate(8, KERNEL_CS, 0x8e, 1);
    m.cpu.regs[ESP] = 0x40_0000;
    assert_eq!(m.run(&[0x0f, 0x0b]), Err(8), "the page fault on the way to #UD has no stack either");
    let mut m = Machine::new();
    m.gate(8, KERNEL_CS, 0x8e, 1);
    m.cpu.regs[ESP] = 0x40_0000;
    assert_eq!(m.run(&[0x8b, 0x04, 0x25, 0, 0, 0x50, 0]), Err(8), "a page fault that page-faults");
}

#[test]
fn syscall_and_sysret_go_to_the_kernel_and_back() {
    let mut m = Machine::new();
    let entry = KERNEL_HALF + 0x3000;
    for (n, v) in [(msr::STAR, 0x001b_0008 << 32), (msr::LSTAR, entry), (msr::SFMASK, flags::IF as u64)] {
        m.wrmsr(n, v).unwrap();
    }
    m.iretq(CODE as u64, USER_CS, 0x246, STACK, USER_SS);
    m.ok(&[0x0f, 0x05]);
    assert_eq!((m.cpu.eip, m.cpu.cpl(), m.cpu.regs[ESP]), (entry, 0, STACK), "the stack stays");
    assert_eq!((m.cpu.regs[ECX], m.cpu.regs[11], m.cpu.eflags), (CODE as u64 + 2, 0x246, 0x46));
    m.ram.mem[0x3000..0x3003].copy_from_slice(&[0x48, 0x0f, 0x07]);
    m.step().unwrap();
    assert_eq!((m.cpu.eip, m.cpu.cpl(), m.cpu.eflags), (CODE as u64 + 2, 3, 0x246));
    assert_eq!((m.cpu.segs[CS].selector, m.cpu.segs[SS].selector), (USER_CS, USER_SS));
    assert!(m.cpu.code64());
}

#[test]
fn syscall_from_compatibility_mode_goes_to_cstar() {
    let mut m = Machine::new();
    for (n, v) in [(msr::STAR, 0x001b_0008 << 32), (msr::LSTAR, KERNEL_HALF), (msr::CSTAR, KERNEL_HALF + 0x3000)] {
        m.wrmsr(n, v).unwrap();
    }
    m.iretq(CODE as u64, USER_CS32, 2, STACK, USER_SS);
    m.ok(&[0x0f, 0x05]);
    assert_eq!((m.cpu.eip, m.cpu.code64()), (KERNEL_HALF + 0x3000, true));
}

#[test]
fn sysenter_is_undefined_in_amds_long_mode() {
    assert_eq!(Machine::user().run(&[0x0f, 0x34]), Err(6));
    assert_eq!(Machine::compat().run(&[0x0f, 0x34]), Err(6));
}

#[test]
fn swapgs_exchanges_the_bases_for_the_kernel_only() {
    let mut m = Machine::new();
    m.wrmsr(msr::GS_BASE, 0x1111).unwrap();
    m.wrmsr(msr::KERNEL_GS_BASE, KERNEL_HALF).unwrap();
    m.ok(&[0x0f, 0x01, 0xf8]);
    assert_eq!((m.cpu.segs[GS].base, m.cpu.kernel_gs_base), (KERNEL_HALF, 0x1111));
    assert_eq!(Machine::user().run(&[0x0f, 0x01, 0xf8]), Err(13));
}

#[test]
fn segment_bases_count_only_for_fs_and_gs_and_have_to_be_canonical() {
    let mut m = Machine::new();
    assert_eq!(m.wrmsr(msr::FS_BASE, 1 << 47), Err(13));
    let mut m = Machine::new();
    m.wrmsr(msr::FS_BASE, KERNEL_HALF + DATA as u64).unwrap();
    m.cpu.segs[crate::cpu::DS].base = 0x100;
    m.ram.write64(DATA + 8, 0x1122_3344_5566_7788);
    m.ok(&[0x64, 0x48, 0x8b, 0x04, 0x25, 8, 0, 0, 0]); // mov rax, fs:[8]
    assert_eq!(m.cpu.regs[EAX], 0x1122_3344_5566_7788);
    m.ok(&[0x48, 0x8b, 0x1c, 0x25, 8, 0x20, 0, 0]); // mov rbx, [DATA + 8]
    assert_eq!(m.cpu.regs[EBX], 0x1122_3344_5566_7788);
    m.cpu.regs[EAX] = 0;
    m.ok(&[0x8e, 0xe0]); // mov fs, ax
    assert_eq!(m.cpu.segs[FS].base, KERNEL_HALF + DATA as u64, "an AMD CPU keeps the base");
}

#[test]
fn cr8_is_the_upper_half_of_the_tpr() {
    let mut m = Machine::new();
    m.cpu.regs[EAX] = 9;
    m.ok(&[0x44, 0x0f, 0x22, 0xc0]); // mov cr8, rax
    assert_eq!(m.ram.tpr, 0x90);
    m.ram.tpr = 0x5f;
    m.ok(&[0x44, 0x0f, 0x20, 0xc3]); // mov rbx, cr8
    assert_eq!(m.cpu.regs[EBX], 5);
    m.cpu.regs[EAX] = 16;
    assert_eq!(m.run(&[0x44, 0x0f, 0x22, 0xc0]), Err(13));
}

#[test]
fn a_far_call_through_a_gate_switches_to_64_bit_code_and_the_inner_stack() {
    let mut m = Machine::protected(Model::Athlon64);
    m.ram.write64(GDT + 0x48, 0x0000_ec00_0008_3000); // to 8:3000 with DPL 3
    m.cpu.gdtr.limit = 0x57;
    m.enter_long_mode();
    m.iretq(CODE as u64, USER_CS32, 2, STACK, USER_SS);
    m.ok(&[0x9a, 0, 0, 0, 0, 0x4b, 0]);
    assert_eq!((m.cpu.eip, m.cpu.code64(), m.cpu.cpl()), (0x3000, true, 0));
    let frame: Vec<u64> = (0..4).map(|i| m.stack(i)).collect();
    assert_eq!(frame, [CODE as u64 + 7, USER_CS32 as u64, STACK, USER_SS as u64]);
    assert_eq!(m.cpu.regs[ESP], RSP0 - 32);
}

#[test]
fn a_task_gate_or_a_nested_task_raises_gp() {
    let mut m = Machine::new();
    m.cpu.eflags |= flags::NT;
    assert_eq!(m.run(&[0x48, 0xcf]), Err(13));
    let mut m = Machine::new();
    m.gate(3, 0x38, 0x85, 0);
    assert_eq!(m.run(&[0xcc]), Err(13));
}

#[test]
fn a_32_bit_result_clears_the_upper_half_and_smaller_ones_keep_it() {
    let mut m = Machine::new();
    m.cpu.regs = [!0; 16];
    m.ok(&[0xb8, 1, 0, 0, 0]); // mov eax, 1
    m.ok(&[0x66, 0xbb, 1, 0]); // mov bx, 1
    m.ok(&[0x40, 0xb6, 1]); // mov sil, 1
    m.ok(&[0xb6, 1]); // mov dh, 1
    assert_eq!(m.cpu.regs[EAX], 1);
    assert_eq!(m.cpu.regs[EBX], 0xffff_ffff_ffff_0001);
    assert_eq!(m.cpu.regs[6], 0xffff_ffff_ffff_ff01);
    assert_eq!(m.cpu.regs[EDX], 0xffff_ffff_ffff_01ff);
}

#[test]
fn compatibility_mode_runs_32_bit_code() {
    let mut m = Machine::compat();
    m.cpu.regs[EAX] = 5;
    m.ok(&[0x48]); // dec eax, and no REX prefix
    assert_eq!(m.cpu.regs[EAX], 4);
    m.cpu.regs[EBX] = 0xffff_ffff;
    m.ram.write32(DATA, 77);
    m.ok(&[0x8b, 0x83, 0x01, 0x20, 0, 0]); // mov eax, [ebx + DATA + 1]
    assert_eq!(m.cpu.regs[EAX], 77, "addresses wrap at 4 GiB");
}

#[test]
fn near_branches_with_an_operand_size_prefix_cut_rip_to_16_bits() {
    let mut m = Machine::new();
    m.ram.mem[0x1_8000..0x1_8004].copy_from_slice(&[0x66, 0xe9, 0x10, 0]);
    m.cpu.eip = 0x1_8000;
    step(&mut m.cpu, &mut m.ram);
    assert_eq!(m.cpu.eip, 0x8014);
}

#[test]
fn fxsave_keeps_the_upper_xmm_registers_of_64_bit_code_only() {
    let mut m = Machine::new();
    m.cpu.xmm[12] = 0x1234 << 100;
    m.cpu.regs[EBX] = DATA as u64;
    m.ok(&[0x0f, 0xae, 0x03]);
    assert_eq!(m.ram.read64(DATA + 160 + 16 * 12 + 8), 0x1234 << 36);
    m.cpu.xmm[12] = 0;
    m.ok(&[0x0f, 0xae, 0x0b]);
    assert_eq!(m.cpu.xmm[12], 0x1234 << 100);
    let mut m = Machine::compat();
    m.cpu.xmm[12] = 1;
    m.cpu.regs[EBX] = DATA as u64;
    m.ok(&[0x0f, 0xae, 0x03]);
    assert_eq!(m.ram.read64(DATA + 160 + 16 * 12), 0);
}

#[test]
fn cmpxchg16b_belongs_to_the_models_that_have_it_and_wants_its_operand_aligned() {
    const CODE: &[u8] = &[0x48, 0x0f, 0xc7, 0x0e]; // cmpxchg16b [rsi]
    let mut m = Machine::new();
    m.cpu.regs[6] = DATA as u64;
    assert_eq!(m.run(CODE), Err(6), "the first Athlon 64s lack it");
    let mut m = Machine::new();
    m.cpu.model = Model::Core2;
    (m.cpu.regs[6], m.cpu.regs[EAX], m.cpu.regs[EDX]) = (DATA as u64, 1, 2);
    (m.cpu.regs[EBX], m.cpu.regs[ECX]) = (3, 4);
    m.ok(CODE);
    assert_eq!((m.cpu.regs[EAX], m.cpu.regs[EDX], m.cpu.flag(flags::ZF)), (0, 0, false));
    m.ok(CODE);
    assert_eq!((m.ram.read64(DATA), m.ram.read64(DATA + 8), m.cpu.flag(flags::ZF)), (3, 4, true));
    m.cpu.regs[6] += 8;
    assert_eq!(m.run(CODE), Err(13));
}

#[test]
fn an_smi_in_long_mode_saves_all_of_it_and_rsm_goes_back() {
    let mut m = Machine::new();
    m.cpu.regs[13] = 0x1234_5678_9abc_def0;
    m.cpu.eip = KERNEL_HALF + CODE as u64;
    crate::smm::enter(&mut m.cpu, &mut m.ram, 0);
    assert!(!m.cpu.long_mode && !m.cpu.code64());
    m.cpu.regs[13] = 0;
    crate::smm::rsm(&mut m.cpu, &mut m.ram);
    assert!(m.cpu.long_mode && m.cpu.code64());
    assert_eq!((m.cpu.regs[13], m.cpu.eip), (0x1234_5678_9abc_def0, KERNEL_HALF + CODE as u64));
    m.ok(&[0x48, 0x8b, 0x04, 0x25, 0x00, 0x20, 0, 0]);
}

#[test]
fn an_int_instruction_drops_the_single_step_trap() {
    let mut m = Machine::new();
    m.cpu.eflags |= flags::TF;
    assert_eq!(m.run(&[0xcc]), Err(3));
    assert_eq!(m.stack(2) as u32 & flags::TF, flags::TF);
}

#[test]
fn a_repeated_string_instruction_traps_after_each_pass() {
    let mut m = Machine::new();
    (m.cpu.regs[ECX], m.cpu.regs[7]) = (3, DATA as u64);
    m.cpu.eflags |= flags::TF;
    assert_eq!(m.run(&[0xf3, 0xaa]), Err(1)); // rep stosb
    assert_eq!((m.cpu.regs[ECX], m.stack(0)), (2, CODE as u64));
}
