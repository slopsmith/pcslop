//! System management mode: SMI entry and RSM (Intel SDM vol. 3, chapter 32).
//!
//! The state save map is the 32-bit one at SMBASE + 0xFE00..0x10000. Its
//! layout follows QEMU's do_smm_enter and helper_rsm (target/i386/tcg/
//! sysemu/smm_helper.c, by Fabrice Bellard and the QEMU contributors,
//! GPL-2.0-or-later), which match what Pentium 4 firmware expects. The K8 has
//! AMD's 64-bit one instead (BIOS and Kernel Developer's Guide 26094, table 60).

use crate::bus::Bus;
use crate::cpu::{CS, Cpu, DescriptorTable, SS, Segment, attr, cr0, flags};
use crate::msr;
use crate::cpuid::Model;

/// SMBASE after a hardware reset.
pub const SMBASE_RESET: u32 = 0x3_0000;
/// Revision ID: the 32-bit map, with SMBASE relocation.
const REVISION: u32 = 0x0002_0000;
/// The newest one with a 32-bit map. A BIOS for the Core Duo doesn't know the P6's.
const REVISION_CORE_DUO: u32 = 0x0003_0007;
const SMBASE_RELOCATION: u32 = 1 << 17;

/// Offsets from SMBASE + 0x8000.
mod save {
    pub const CR0: u32 = 0x7ffc;
    pub const CR3: u32 = 0x7ff8;
    pub const EFLAGS: u32 = 0x7ff4;
    pub const EIP: u32 = 0x7ff0;
    /// EDI first, down to EAX at 0x7fd0.
    pub const EDI: u32 = 0x7fec;
    pub const DR6: u32 = 0x7fcc;
    pub const DR7: u32 = 0x7fc8;
    pub const TR_SEL: u32 = 0x7fc4;
    pub const LDTR_SEL: u32 = 0x7fc0;
    /// Selectors of ES, CS, SS, DS, FS and GS, in that order.
    pub const SEG_SEL: u32 = 0x7fa8;
    /// The port access that raised the SMI, see [`super::io_misc_info`].
    pub const IO_MISC_INFO: u32 = 0x7fa4;
    pub const LDTR: u32 = 0x7f78;
    pub const GDT_BASE: u32 = 0x7f74;
    pub const GDT_LIMIT: u32 = 0x7f70;
    pub const TR: u32 = 0x7f5c;
    pub const IDT_BASE: u32 = 0x7f58;
    pub const IDT_LIMIT: u32 = 0x7f54;
    pub const CR4: u32 = 0x7f14;
    /// The CPU was halted, and RSM halts it again unless the handler clears this.
    pub const AUTO_HALT: u32 = 0x7f02;
    pub const REVISION: u32 = 0x7efc;
    pub const SMBASE: u32 = 0x7ef8;
}

/// AMD's 64-bit map, as offsets from SMBASE + 0x8000. Each register has eight bytes.
mod save64 {
    /// 16 bytes for each of ES, CS, SS, DS, FS and GS: selector, attributes, limit and base.
    pub const SEGS: u32 = 0x7e00;
    pub const GDTR: u32 = 0x7e60;
    pub const LDTR: u32 = 0x7e70;
    pub const IDTR: u32 = 0x7e80;
    pub const TR: u32 = 0x7e90;
    pub const AUTO_HALT: u32 = 0x7ec9;
    pub const EFER: u32 = 0x7ed0;
    pub const SMBASE: u32 = 0x7f00;
    pub const CR4: u32 = 0x7f48;
    pub const CR3: u32 = 0x7f50;
    pub const CR0: u32 = 0x7f58;
    pub const DR7: u32 = 0x7f60;
    pub const DR6: u32 = 0x7f68;
    pub const EFLAGS: u32 = 0x7f70;
    pub const EIP: u32 = 0x7f78;
    /// R15 first, down to R8.
    pub const R15: u32 = 0x7f80;
    /// EDI first, then in the order of `REGS`.
    pub const EDI: u32 = 0x7fc0;
    /// The numbers of EDI, ESI, EBP, ESP, EBX, EDX, ECX and EAX.
    pub const REGS: [usize; 8] = [7, 6, 5, 4, 3, 2, 1, 0];
    pub const REVISION: u32 = 0x0003_0064;
}

fn put_seg64<B: Bus>(bus: &mut B, at: u32, s: &Segment) {
    bus.write16(at, s.selector);
    bus.write16(at + 2, s.attr & 0xff | (s.attr >> 4) & 0xf00);
    bus.write32(at + 4, s.limit);
    bus.write64(at + 8, s.base);
}

fn get_seg64<B: Bus>(bus: &mut B, at: u32) -> Segment {
    let attr = bus.read16(at + 2);
    Segment { selector: bus.read16(at), attr: attr & 0xff | (attr & 0xf00) << 4, limit: bus.read32(at + 4), base: bus.read64(at + 8) }
}

fn save_64<B: Bus>(cpu: &Cpu, bus: &mut B, s: u32) {
    for (i, seg) in (0..).zip(&cpu.segs) {
        put_seg64(bus, s + save64::SEGS + 16 * i, seg);
    }
    put_seg64(bus, s + save64::LDTR, &cpu.ldtr);
    put_seg64(bus, s + save64::TR, &cpu.tr);
    for (at, table) in [(save64::GDTR, &cpu.gdtr), (save64::IDTR, &cpu.idtr)] {
        bus.write32(s + at + 4, table.limit as u32);
        bus.write64(s + at + 8, table.base);
    }
    bus.write8(s + save64::AUTO_HALT, cpu.halted as u8);
    let active = if cpu.long_mode { msr::LMA } else { 0 };
    let efer = cpu.msrs.read(cpu.model, msr::EFER).unwrap_or(0) | active;
    let words = [
        (save64::EFER, efer),
        (save64::CR4, cpu.cr4 as u64),
        (save64::CR3, cpu.cr3),
        (save64::CR0, cpu.cr0 as u64),
        (save64::DR7, cpu.dr[7]),
        (save64::DR6, cpu.dr[6]),
        (save64::EFLAGS, cpu.eflags as u64),
        (save64::EIP, cpu.eip),
    ];
    for (at, v) in words {
        bus.write64(s + at, v);
    }
    for (i, reg) in (0..).zip(save64::REGS) {
        bus.write64(s + save64::EDI + 8 * i, cpu.regs[reg]);
    }
    if cpu.model.long_mode() {
        for (i, &v) in (0..).zip(cpu.regs[8..].iter().rev()) {
            bus.write64(s + save64::R15 + 8 * i, v);
        }
    }
    bus.write32(s + save::REVISION, save64::REVISION);
    bus.write32(s + save64::SMBASE, cpu.smbase);
}

fn set_efer(cpu: &mut Cpu, v: u64) {
    cpu.msrs.write(cpu.model, msr::EFER, v & !msr::LMA);
    cpu.no_execute = v & msr::NXE != 0;
    cpu.long_mode = v & msr::LMA != 0;
}

fn restore_64<B: Bus>(cpu: &mut Cpu, bus: &mut B, s: u32) {
    cpu.segs = [0, 1, 2, 3, 4, 5].map(|i| get_seg64(bus, s + save64::SEGS + 16 * i));
    cpu.ldtr = get_seg64(bus, s + save64::LDTR);
    cpu.tr = get_seg64(bus, s + save64::TR);
    let mut table = |at| DescriptorTable { base: bus.read64(s + at + 8), limit: bus.read32(s + at + 4) as u16 };
    (cpu.gdtr, cpu.idtr) = (table(save64::GDTR), table(save64::IDTR));
    cpu.halted = bus.read8(s + save64::AUTO_HALT) & 1 != 0;
    cpu.cr4 = bus.read32(s + save64::CR4);
    cpu.cr3 = bus.read64(s + save64::CR3);
    cpu.cr0 = bus.read32(s + save64::CR0) | cr0::ET;
    cpu.dr[7] = bus.read64(s + save64::DR7);
    cpu.dr[6] = bus.read64(s + save64::DR6);
    cpu.eflags = bus.read32(s + save64::EFLAGS) | flags::FIXED1;
    cpu.eip = bus.read64(s + save64::EIP);
    for (i, reg) in (0..).zip(save64::REGS) {
        cpu.regs[reg] = bus.read64(s + save64::EDI + 8 * i);
    }
    if cpu.model.long_mode() {
        for (i, v) in (0..).zip(cpu.regs[8..].iter_mut().rev()) {
            *v = bus.read64(s + save64::R15 + 8 * i);
        }
        set_efer(cpu, bus.read64(s + save64::EFER));
    }
    cpu.smbase = bus.read32(s + save64::SMBASE);
}

/// 12 bytes each: attributes, limit and base. On a Core Duo the I/O state
/// field takes SS's place, so SS moves to a reserved one.
fn seg_slot(i: usize, model: Model) -> u32 {
    if i == SS && model == Model::CoreDuo {
        0x7e20
    } else if i < 3 {
        0x7f84 + i as u32 * 12
    } else {
        0x7f2c + (i as u32 - 3) * 12
    }
}

fn put_seg<B: Bus>(bus: &mut B, at: u32, s: &Segment) {
    bus.write32(at, (s.attr & 0xf0ff) as u32);
    bus.write32(at + 4, s.limit);
    bus.write32(at + 8, s.base as u32);
}

fn get_seg<B: Bus>(bus: &mut B, at: u32, selector: u16) -> Segment {
    Segment { selector, attr: bus.read32(at) as u16 & 0xf0ff, limit: bus.read32(at + 4), base: bus.read32(at + 8) as u64 }
}

/// The I/O state field for an access of `size` bytes to `port` (SDM vol. 3,
/// chapter 32.7). `kind` is 0 for OUT and 1 for IN, plus 8 with an immediate port.
pub fn io_misc_info(kind: u32, port: u16, size: u32) -> u32 {
    (port as u32) << 16 | kind << 4 | size << 1 | 1
}

fn save_32<B: Bus>(cpu: &Cpu, bus: &mut B, s: u32, io: u32) {
    bus.write32(s + save::CR0, cpu.cr0);
    bus.write32(s + save::CR3, cpu.cr3 as u32);
    bus.write32(s + save::EFLAGS, cpu.eflags);
    bus.write32(s + save::EIP, cpu.eip as u32);
    for i in 0..8 {
        bus.write32(s + save::EDI - 4 * i as u32, cpu.regs[7 - i] as u32);
    }
    bus.write32(s + save::DR6, cpu.dr[6] as u32);
    bus.write32(s + save::DR7, cpu.dr[7] as u32);
    bus.write32(s + save::TR_SEL, cpu.tr.selector as u32);
    put_seg(bus, s + save::TR, &cpu.tr);
    bus.write32(s + save::LDTR_SEL, cpu.ldtr.selector as u32);
    put_seg(bus, s + save::LDTR, &cpu.ldtr);
    bus.write32(s + save::GDT_BASE, cpu.gdtr.base as u32);
    bus.write32(s + save::GDT_LIMIT, cpu.gdtr.limit as u32);
    bus.write32(s + save::IDT_BASE, cpu.idtr.base as u32);
    bus.write32(s + save::IDT_LIMIT, cpu.idtr.limit as u32);
    for i in 0..6 {
        let seg = cpu.segs[i];
        bus.write32(s + save::SEG_SEL + 4 * i as u32, seg.selector as u32);
        put_seg(bus, s + seg_slot(i, cpu.model), &seg);
    }
    bus.write32(s + save::CR4, cpu.cr4);
    bus.write16(s + save::AUTO_HALT, cpu.halted as u16);
    if cpu.model == Model::CoreDuo {
        bus.write32(s + save::REVISION, REVISION_CORE_DUO);
        bus.write32(s + save::IO_MISC_INFO, io);
    } else {
        bus.write32(s + save::REVISION, REVISION);
    }
    bus.write32(s + save::SMBASE, cpu.smbase);
}

fn restore_32<B: Bus>(cpu: &mut Cpu, bus: &mut B, s: u32) {
    cpu.cr4 = bus.read32(s + save::CR4);
    cpu.cr3 = bus.read32(s + save::CR3) as u64;
    cpu.cr0 = bus.read32(s + save::CR0) | cr0::ET;
    cpu.eflags = bus.read32(s + save::EFLAGS) | flags::FIXED1;
    cpu.eip = bus.read32(s + save::EIP) as u64;
    for i in 0..8 {
        cpu.regs[7 - i] = bus.read32(s + save::EDI - 4 * i as u32) as u64;
    }
    cpu.dr[6] = bus.read32(s + save::DR6) as u64;
    cpu.dr[7] = bus.read32(s + save::DR7) as u64;
    let tr_sel = bus.read32(s + save::TR_SEL) as u16;
    cpu.tr = get_seg(bus, s + save::TR, tr_sel);
    let ldtr_sel = bus.read32(s + save::LDTR_SEL) as u16;
    cpu.ldtr = get_seg(bus, s + save::LDTR, ldtr_sel);
    cpu.gdtr = DescriptorTable { base: bus.read32(s + save::GDT_BASE) as u64, limit: bus.read32(s + save::GDT_LIMIT) as u16 };
    cpu.idtr = DescriptorTable { base: bus.read32(s + save::IDT_BASE) as u64, limit: bus.read32(s + save::IDT_LIMIT) as u16 };
    for i in 0..6 {
        let sel = bus.read32(s + save::SEG_SEL + 4 * i as u32) as u16;
        cpu.segs[i] = get_seg(bus, s + seg_slot(i, cpu.model), sel);
    }
    if bus.read32(s + save::REVISION) & SMBASE_RELOCATION != 0 {
        cpu.smbase = bus.read32(s + save::SMBASE);
    }
    cpu.halted = bus.read16(s + save::AUTO_HALT) & 1 != 0;
}

/// Takes an SMI: saves the CPU state to SMRAM and starts the handler at
/// SMBASE + 0x8000 in a real-mode-like state with 4 GiB limits. `io` is the
/// [`io_misc_info`] of the port access that raised it, 0 if none did.
pub fn enter<B: Bus>(cpu: &mut Cpu, bus: &mut B, io: u32) {
    cpu.smm = true;
    bus.set_smm(true);
    let s = cpu.smbase.wrapping_add(0x8000);
    if cpu.model.k8() {
        save_64(cpu, bus, s);
    } else {
        save_32(cpu, bus, s, io);
    }

    if cpu.model.long_mode() {
        set_efer(cpu, 0);
    }
    cpu.eflags = flags::FIXED1;
    cpu.eip = 0x8000;
    let data = Segment { selector: 0, attr: attr::P | attr::S | attr::RW | attr::ACCESSED, base: 0, limit: 0xffff_ffff };
    cpu.segs.fill(data);
    cpu.segs[CS] = Segment {
        selector: (cpu.smbase >> 4) as u16,
        attr: attr::P | attr::S | attr::CODE | attr::RW | attr::ACCESSED,
        base: cpu.smbase as u64,
        limit: 0xffff_ffff,
    };
    cpu.cr0 &= !(cr0::PE | cr0::EM | cr0::TS | cr0::PG);
    cpu.cr4 = 0;
    cpu.dr[7] = 0x400;
    cpu.halted = false;
    cpu.interrupt_shadow = false;
    cpu.tlb.flush();
}

/// Returns from SMM, restoring the state `enter` saved and taking a new
/// SMBASE if the handler relocated it.
pub fn rsm<B: Bus>(cpu: &mut Cpu, bus: &mut B) {
    let s = cpu.smbase.wrapping_add(0x8000);
    if cpu.model.k8() {
        restore_64(cpu, bus, s);
    } else {
        restore_32(cpu, bus, s);
    }
    cpu.smm = false;
    bus.set_smm(false);
    cpu.tlb.flush();
}
