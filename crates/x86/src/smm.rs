//! System management mode: SMI entry and RSM (Intel SDM vol. 3, chapter 32).
//!
//! The state save map is the 32-bit one at SMBASE + 0xFE00..0x10000. Its
//! layout follows QEMU's do_smm_enter and helper_rsm (target/i386/tcg/
//! sysemu/smm_helper.c, by Fabrice Bellard and the QEMU contributors,
//! GPL-2.0-or-later), which match what Pentium 4 firmware expects.

use crate::bus::Bus;
use crate::cpu::{CS, Cpu, DescriptorTable, SS, Segment, attr, cr0, flags};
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
    bus.write32(at + 8, s.base);
}

fn get_seg<B: Bus>(bus: &mut B, at: u32, selector: u16) -> Segment {
    Segment { selector, attr: bus.read32(at) as u16 & 0xf0ff, limit: bus.read32(at + 4), base: bus.read32(at + 8) }
}

/// The I/O state field for an access of `size` bytes to `port` (SDM vol. 3,
/// chapter 32.7). `kind` is 0 for OUT and 1 for IN, plus 8 with an immediate port.
pub fn io_misc_info(kind: u32, port: u16, size: u32) -> u32 {
    (port as u32) << 16 | kind << 4 | size << 1 | 1
}

/// Takes an SMI: saves the CPU state to SMRAM and starts the handler at
/// SMBASE + 0x8000 in a real-mode-like state with 4 GiB limits. `io` is the
/// [`io_misc_info`] of the port access that raised it, 0 if none did.
pub fn enter<B: Bus>(cpu: &mut Cpu, bus: &mut B, io: u32) {
    cpu.smm = true;
    bus.set_smm(true);
    let s = cpu.smbase.wrapping_add(0x8000);
    bus.write32(s + save::CR0, cpu.cr0);
    bus.write32(s + save::CR3, cpu.cr3);
    bus.write32(s + save::EFLAGS, cpu.eflags);
    bus.write32(s + save::EIP, cpu.eip);
    for i in 0..8 {
        bus.write32(s + save::EDI - 4 * i as u32, cpu.regs[7 - i]);
    }
    bus.write32(s + save::DR6, cpu.dr[6]);
    bus.write32(s + save::DR7, cpu.dr[7]);
    bus.write32(s + save::TR_SEL, cpu.tr.selector as u32);
    put_seg(bus, s + save::TR, &cpu.tr);
    bus.write32(s + save::LDTR_SEL, cpu.ldtr.selector as u32);
    put_seg(bus, s + save::LDTR, &cpu.ldtr);
    bus.write32(s + save::GDT_BASE, cpu.gdtr.base);
    bus.write32(s + save::GDT_LIMIT, cpu.gdtr.limit as u32);
    bus.write32(s + save::IDT_BASE, cpu.idtr.base);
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

    cpu.eflags = flags::FIXED1;
    cpu.eip = 0x8000;
    let data = Segment { selector: 0, attr: attr::P | attr::S | attr::RW | attr::ACCESSED, base: 0, limit: 0xffff_ffff };
    cpu.segs.fill(data);
    cpu.segs[CS] = Segment {
        selector: (cpu.smbase >> 4) as u16,
        attr: attr::P | attr::S | attr::CODE | attr::RW | attr::ACCESSED,
        base: cpu.smbase,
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
    cpu.cr4 = bus.read32(s + save::CR4);
    cpu.cr3 = bus.read32(s + save::CR3);
    cpu.cr0 = bus.read32(s + save::CR0) | cr0::ET;
    cpu.eflags = bus.read32(s + save::EFLAGS) | flags::FIXED1;
    cpu.eip = bus.read32(s + save::EIP);
    for i in 0..8 {
        cpu.regs[7 - i] = bus.read32(s + save::EDI - 4 * i as u32);
    }
    cpu.dr[6] = bus.read32(s + save::DR6);
    cpu.dr[7] = bus.read32(s + save::DR7);
    let tr_sel = bus.read32(s + save::TR_SEL) as u16;
    cpu.tr = get_seg(bus, s + save::TR, tr_sel);
    let ldtr_sel = bus.read32(s + save::LDTR_SEL) as u16;
    cpu.ldtr = get_seg(bus, s + save::LDTR, ldtr_sel);
    cpu.gdtr = DescriptorTable { base: bus.read32(s + save::GDT_BASE), limit: bus.read32(s + save::GDT_LIMIT) as u16 };
    cpu.idtr = DescriptorTable { base: bus.read32(s + save::IDT_BASE), limit: bus.read32(s + save::IDT_LIMIT) as u16 };
    for i in 0..6 {
        let sel = bus.read32(s + save::SEG_SEL + 4 * i as u32) as u16;
        cpu.segs[i] = get_seg(bus, s + seg_slot(i, cpu.model), sel);
    }
    if bus.read32(s + save::REVISION) & SMBASE_RELOCATION != 0 {
        cpu.smbase = bus.read32(s + save::SMBASE);
    }
    cpu.halted = bus.read16(s + save::AUTO_HALT) & 1 != 0;
    cpu.smm = false;
    bus.set_smm(false);
    cpu.tlb.flush();
}
