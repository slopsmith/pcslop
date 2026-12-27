//! NVIDIA's MCP51 (nForce 410 and 430) south bridge: the LPC bridge with
//! its interrupt routing, power management with SMIs, two SMBus
//! controllers, and the configuration of its IDE, Serial ATA, USB, sound
//! and network functions. NVIDIA published no manual. Identities and
//! capabilities are those of real boards. The routing and the system
//! control ports follow the ACPI tables and the code of Gigabyte's BIOS,
//! and the SMBus controller follows Linux's i2c-nforce2.c by Hans-Frieder
//! Vogt, Thomas Leibold and Patrick Dreker.

use snapshot::{Reader, Result, Snap, Writer};

use crate::chipset::c51::{add_msi_mapping, function, function_with_subsystem};
use crate::chipset::hypertransport::{self, Links, Slave};
use crate::chipset::isa;
use crate::core::Core;
use crate::device::{Claims, Device, Io, bytes_le, floating};
use crate::ehci;
use crate::pci::{self, BarKind, Bdf, CAP_DEBUG_PORT, CAP_MSI, CAP_PM, CAP_SUBSYSTEM, ConfigSpace, INTERRUPT_PIN};
use crate::pci_bus::{Inputs, PciBus, Wiring};
use crate::pm::{self, Pm};
use crate::smbus::{self, Chip, Chips, Transaction, protocol};

/// The base unit that firmware gives the chip, and where its functions are then.
pub(crate) const UNIT: u8 = 9;

const fn at(dev: u8, func: u8) -> Bdf {
    Bdf::new(0, UNIT + dev, func)
}

pub(crate) const HOST: Bdf = at(0, 0);
pub(crate) const LPC: Bdf = at(1, 0);
pub(crate) const SMBUS: Bdf = at(1, 1);
pub(crate) const MEMORY: Bdf = at(1, 2);
pub(crate) const OHCI: Bdf = at(2, 0);
pub(crate) const EHCI: Bdf = at(2, 1);
pub(crate) const IDE: Bdf = at(4, 0);
pub(crate) const SATA: [Bdf; 2] = [at(5, 0), at(6, 0)];
pub(crate) const PCI_BRIDGE: Bdf = at(7, 0);
pub(crate) const AC97: Bdf = at(7, 2);

/// The interrupts that the LPC bridge routes, by the place of their four bits from `LINKS` on.
pub(crate) mod link {
    pub const INTA: usize = 0;
    pub const PCEA: usize = 4;
    pub const SCI: usize = 8;
    pub const INTF: usize = 10;
    pub const INTQ: usize = 11;
    pub const INTU: usize = 12;
    pub const INTS: usize = 13;
    pub const IS0P: usize = 14;
    pub const ITID: usize = 15;
    pub const INTG: usize = 16;
    pub const INTJ: usize = 18;
    pub const INTK: usize = 19;
    pub const INTL: usize = 20;
    pub const INTM: usize = 21;
    pub const INTN: usize = 22;
}
const LINKS: usize = 0x7c;

/// How the chip routes PCI interrupts, with its LPC bridge at index `router`.
pub(crate) fn wiring(router: usize, pirq: fn(Bdf, u8) -> Option<usize>) -> Wiring {
    fn irq(router: &ConfigSpace, link: usize) -> u8 {
        router.data[LINKS + link / 2] >> (4 * (link % 2)) & 0xf
    }
    /// The 8259 input. The others belong to devices on the ISA bus.
    fn route(router: &ConfigSpace, link: usize) -> Option<u8> {
        let irq = irq(router, link);
        (!matches!(irq, 0..=2 | 6 | 8 | 13)).then_some(irq)
    }
    /// The I/O APIC input, which some values move above the ISA IRQs.
    fn input(router: &ConfigSpace, link: usize) -> Option<u8> {
        match irq(router, link) {
            1 => Some(23),
            2 => Some(22),
            3 => Some(16),
            4 => Some(17),
            6 => Some(18),
            8 => Some(20),
            12 => Some(19),
            13 => Some(21),
            _ => None,
        }
    }
    Wiring { pirq, router, route, inputs: Inputs::Routed(input) }
}

const REVISION: u8 = 0xa2;
const STATUS: u16 = 0x00a0;

/// The HyperTransport host bridge, 10DE:0270.
pub(crate) fn host() -> ConfigSpace {
    let mut c = function(0x0270, 0x05_00_00, REVISION, 0x00, STATUS);
    add_msi_mapping(&mut c, 0xe0);
    hypertransport::add_capability(&mut c, Links { base_unit: 9, first: 0x0000_0020, second: 0x0000_00d0, second_frequencies: 0 });
    c
}

/// The LPC bridge, 10DE:0260.
pub(crate) fn lpc() -> ConfigSpace {
    let mut c = function(0x0260, 0x06_01_00, REVISION, 0x80, STATUS);
    c.set16(0x04, 0x000f);
    c.lock(0x04, 1);
    c
}

/// The SMBus and system control function, 10DE:0264.
pub(crate) fn smbus() -> ConfigSpace {
    let mut c = function(0x0264, 0x0c_05_00, REVISION, 0x80, STATUS);
    c.add_bar(4, BarKind::Io, SMBUS_LEN);
    c.add_bar(5, BarKind::Io, SMBUS_LEN);
    c.data[INTERRUPT_PIN] = 1;
    for base in BLOCKS {
        c.set32(base, 1);
        c.set_mask32(base, 0xff00);
    }
    add_power(&mut c, 0xc002);
    c
}

/// The memory controller, 10DE:0272.
pub(crate) fn memory() -> ConfigSpace {
    function_with_subsystem(0x0272, 0x05_00_00, REVISION, 0x80, STATUS)
}

fn add_power(c: &mut ConfigSpace, abilities: u16) {
    let pm = c.add_capability(0x44, CAP_PM);
    c.set16(pm + 2, abilities);
    c.lock(pm, 4);
}

/// The USB 1.1 controller, 10DE:026D.
pub(crate) fn ohci() -> ConfigSpace {
    let mut c = function(0x026d, 0x0c_03_10, REVISION, 0x80, STATUS);
    c.add_bar(0, BarKind::Mem, usb::ohci::REGS_LEN);
    c.data[INTERRUPT_PIN] = 1;
    c.set16(0x3e, 0x0103);
    add_power(&mut c, 0xfe02);
    c
}

/// The USB 2.0 controller, 10DE:026E.
pub(crate) fn ehci() -> ConfigSpace {
    let mut c = function(0x026e, 0x0c_03_20, REVISION, 0x80, STATUS);
    c.add_bar(0, BarKind::Mem, 0x100);
    c.data[INTERRUPT_PIN] = 2;
    c.set16(0x3e, 0x0103);
    c.data[0x60] = 0x20;
    c.data[0x61] = 0x20;
    let pm = c.add_capability(0x80, CAP_PM);
    c.set16(pm + 2, 0xfe02);
    c.lock(pm, 4);
    c.add_capability(0x44, CAP_DEBUG_PORT);
    c.set16(0x46, 0x2098);
    c.lock(0x44, 4);
    ehci::add_legacy_support(&mut c, &ehci::MCP51);
    c
}

/// The parallel ATA controller, 10DE:0265.
pub(crate) fn ide() -> ConfigSpace {
    let mut c = function(0x0265, 0x01_01_8a, 0xa1, 0x00, STATUS);
    c.add_bar(4, BarKind::Io, 16);
    c.set16(0x3e, 0x0103);
    add_power(&mut c, 0x0002);
    c
}

/// The AC'97 controller, 10DE:026B, with the ICH's registers.
pub(crate) fn audio() -> ConfigSpace {
    let mut c = function(0x026b, ac97::PCI_CLASS_CODE, REVISION, 0x80, STATUS);
    c.add_bar(0, BarKind::Io, ac97::NAM_LEN as u32);
    c.add_bar(1, BarKind::Io, ac97::NVIDIA_NABM_LEN as u32);
    c.data[INTERRUPT_PIN] = 1;
    c.set16(0x3e, 0x0502);
    add_power(&mut c, 0x0002);
    c
}

/// Either Serial ATA controller, 10DE:0266 and 10DE:0267.
pub(crate) const SATA_CONFIG: [fn() -> ConfigSpace; 2] = [|| sata(0x0266), || sata(0x0267)];

fn sata(device: u16) -> ConfigSpace {
    let mut c = function(device, 0x01_01_85, 0xa1, 0x00, STATUS);
    for (bar, len) in [(0, 8), (1, 4), (2, 8), (3, 4), (4, 16)] {
        c.add_bar(bar, BarKind::Io, len);
    }
    c.add_bar(5, BarKind::Mem, 0x1000);
    c.data[INTERRUPT_PIN] = 1;
    c.set16(0x3e, 0x0103);
    add_msi_mapping(&mut c, 0xcc);
    c.add_capability(0xb0, CAP_MSI);
    c.data[0xb2] = 0x84;
    c.lock(0xb0, 2);
    c.writable[0xb2] = 0x71;
    add_power(&mut c, 0x0002);
    c
}

/// The bridge to PCI, 10DE:026F.
pub(crate) fn pci_bridge() -> ConfigSpace {
    let mut c = pci::i440bx_agp_bridge();
    c.set32(0x00, 0x026f_10de);
    c.data[0x08] = REVISION;
    c.data[0x09] = 0x01;
    c.data[0x0e] = 0x81;
    c.set16(0x06, STATUS);
    c.set16(0x1e, 0x0280);
    c.data[pci::BRIDGE_CONTROL] = 0;
    c.writable[0x40..0x100].fill(0xff);
    add_msi_mapping(&mut c, 0x8c);
    c.add_capability(0xb8, CAP_SUBSYSTEM);
    c.lock(0xb8, 4);
    c
}

/// In the SMBus function: which functions of the chip are off.
const DISABLED: usize = 0xe9;
/// Gigabyte's BIOS sets this bit if it finds no AC'97 codec.
const AC97_OFF: u8 = 1 << 4;

/// The registers of the SMBus function that place the four blocks of system control ports.
const BLOCKS: [usize; 4] = [0x60, 0x64, 0x68, 0x78];
const BLOCK_LEN: usize = 0x100;
const PM_BLOCK: u8 = 0;
const SMI_BLOCK: u8 = 1;
/// The regions of the SMBus controllers come after those of the blocks.
const SMBUS_REGION: u8 = 4;
const ISA_REGIONS: u8 = 8;

/// Offsets in the first block, after what `Pm` has.
mod power {
    pub const GPE_STATUS: usize = 0x20;
    pub const GPE_ENABLE: usize = 0x24;
}

/// Offsets in the second block.
mod smi {
    pub const STATUS: usize = 0x00;
    pub const ENABLE: usize = 0x04;
    pub const COMMAND: usize = 0x2e;
    /// ENABLE: lets any of the others through.
    pub const GLOBAL: u32 = 1 << 0;
    /// Software wrote to COMMAND.
    pub const SOFTWARE: u32 = 1 << 10;
}

/// SLP_TYP of soft off, by the BIOS's ACPI tables.
const SOFT_OFF: u16 = 7;

/// `PCSLOP_MCP_TRACE` logs accesses to the system control ports.
fn trace(what: &str, at: Io, v: u32) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if at.port != 0x1080 && *ON.get_or_init(|| std::env::var_os("PCSLOP_MCP_TRACE").is_some_and(|v| !v.is_empty())) {
        eprintln!("mcp: {what} {:04x}.{} {v:x}", at.port, at.size);
    }
}

/// Indices of the functions that the chip itself looks after.
pub(crate) struct Functions {
    pub lpc: usize,
    pub smbus: usize,
    /// The first function of the C51, which is nearer to the CPU.
    pub nearer: usize,
}

pub(crate) struct Mcp51 {
    f: Functions,
    slave: Slave,
    pm: Pm,
    blocks: [[u8; BLOCK_LEN]; BLOCKS.len()],
    smbus: [HostController; 2],
}

impl Mcp51 {
    /// `functions` are all of the chip's with their device numbers from the
    /// base unit on, the host bridge first. `chips` are on its first SMBus.
    pub fn new(f: Functions, functions: Vec<(usize, u8)>, chips: Vec<(u8, Box<dyn Chip>)>) -> Mcp51 {
        Mcp51 {
            f,
            slave: Slave::new(functions),
            pm: Pm::with_soft_off(&[SOFT_OFF]),
            blocks: [[0; BLOCK_LEN]; _],
            smbus: [HostController::new(chips), HostController::new(Vec::new())],
        }
    }

    fn block(&self, pci: &PciBus, n: usize) -> Option<u16> {
        let base = pci.cfg(self.f.smbus).read(BLOCKS[n], 2) as u16 & 0xff00;
        (base != 0).then_some(base)
    }

    fn reg32(&self, block: u8, off: usize) -> u32 {
        u32::from_le_bytes(self.blocks[block as usize][off..off + 4].try_into().unwrap())
    }

    fn write_block(&mut self, block: u8, off: usize, v: u8) {
        let clears = match block {
            PM_BLOCK => (power::GPE_STATUS..power::GPE_ENABLE).contains(&off),
            SMI_BLOCK => off < smi::ENABLE,
            _ => false,
        };
        let reg = &mut self.blocks[block as usize][off];
        *reg = if clears { *reg & !v } else { v };
        if (block, off) == (SMI_BLOCK, smi::COMMAND) {
            self.blocks[SMI_BLOCK as usize][smi::STATUS + 1] |= (smi::SOFTWARE >> 8) as u8;
        }
    }

    fn drive_smi(&self, core: &mut Core) {
        let enable = self.reg32(SMI_BLOCK, smi::ENABLE);
        let causes = self.reg32(SMI_BLOCK, smi::STATUS) & enable & !smi::GLOBAL;
        if enable & smi::GLOBAL != 0 && causes != 0 {
            core.smi = true;
        }
    }

    fn sci(&mut self, count: u64) -> bool {
        let general = self.reg32(PM_BLOCK, power::GPE_STATUS) & self.reg32(PM_BLOCK, power::GPE_ENABLE) != 0;
        self.pm.acpi_mode() && (self.pm.sci(count) || general)
    }

    fn drive_sci(&mut self, core: &mut Core) {
        core.irq.sci = self.sci(core.clock.pm_count());
        core.irq.pci_changed = true;
    }

    fn follow_registers(&mut self, core: &mut Core) {
        self.slave.follow(Some(&hypertransport::unit_of(self.f.nearer)), core);
        let ac97_off = core.pci.cfg(self.f.smbus).data[DISABLED] & AC97_OFF != 0;
        core.pci.set_hidden(AC97, ac97_off);
        let lpc = core.pci.cfg(self.f.lpc);
        let irq = lpc.data[LINKS + link::SCI / 2] & 0xf;
        core.irq.sci_irq = if irq == 0 { pm::SCI_IRQ } else { irq };
    }
}

impl Device for Mcp51 {
    fn name(&self) -> &'static str {
        "MCP51"
    }

    fn claims(&self, pci: &PciBus, c: &mut Claims) {
        for n in 0..BLOCKS.len() {
            c.movable_ports(n as u8, self.block(pci, n), BLOCK_LEN as u16);
        }
        let smbus = pci.cfg(self.f.smbus);
        for (region, bar) in (SMBUS_REGION..).zip([4, 5]) {
            c.movable_ports(region, smbus.io_bar(bar), SMBUS_LEN as u16);
        }
        isa::claims_from(ISA_REGIONS, c);
    }

    fn io_read(&mut self, at: Io, core: &mut Core) -> Option<u32> {
        let v = match at.region {
            // Translated code reads the timer by the same formula, so the count never steps back between the two.
            PM_BLOCK if (pm::reg::PM_TMR..pm::reg::PM_TMR + 4).contains(&at.off) => core.clock.pm_timer() >> (8 * (at.off - pm::reg::PM_TMR)) & floating(at.size),
            PM_BLOCK if at.off < pm::reg::GPE0_STS => self.pm.read(at.off, at.size, core.clock.pm_count()),
            n @ 0..SMBUS_REGION => bytes_le(at.size, |i| self.blocks[n as usize].get(at.off as usize + i).copied().unwrap_or(0xff)),
            SMBUS_REGION..ISA_REGIONS => bytes_le(at.size, |i| self.smbus[(at.region - SMBUS_REGION) as usize].read(at.off as usize + i)),
            _ => return None,
        };
        trace("read", at, v);
        Some(v)
    }

    fn io_write(&mut self, at: Io, v: u32, core: &mut Core) -> bool {
        if at.region >= ISA_REGIONS {
            return false;
        }
        trace("write", at, v);
        let bytes = (0..at.size as usize).map(|i| (at.off as usize + i, (v >> (8 * i)) as u8));
        match at.region {
            PM_BLOCK if at.off < pm::reg::GPE0_STS => {
                self.pm.write(at.off, at.size, v, core.clock.pm_count());
                core.power_off_requested |= self.pm.power_off_requested;
            }
            n @ 0..SMBUS_REGION => bytes.filter(|(off, _)| *off < BLOCK_LEN).for_each(|(off, v)| self.write_block(n, off, v)),
            n => bytes.for_each(|(off, v)| self.smbus[(n - SMBUS_REGION) as usize].write(off, v)),
        }
        self.drive_sci(core);
        self.drive_smi(core);
        true
    }

    fn io_read8(&mut self, at: Io, core: &mut Core) -> u8 {
        isa::read(Io { region: at.region - ISA_REGIONS, ..at }, core)
    }

    fn io_write8(&mut self, at: Io, v: u8, core: &mut Core) {
        isa::write(Io { region: at.region - ISA_REGIONS, ..at }, v, core)
    }

    fn ticks(&self) -> bool {
        true
    }

    fn tick(&mut self, _now: u64, core: &mut Core) {
        core.irq.sci = self.sci(core.clock.pm_count());
    }

    fn power_button(&mut self, core: &mut Core) {
        self.pm.press_power_button();
        self.drive_sci(core);
    }

    fn pm_timer_port(&self, pci: &PciBus) -> Option<u16> {
        Some(self.block(pci, PM_BLOCK as usize)? + pm::reg::PM_TMR)
    }

    fn config_written(&mut self, core: &mut Core) {
        self.follow_registers(core);
    }

    fn loaded(&mut self, core: &mut Core) {
        self.follow_registers(core);
    }

    fn reset(&mut self, core: &mut Core) {
        self.pm.reset();
        self.blocks = [[0; BLOCK_LEN]; _];
        self.smbus.iter_mut().for_each(HostController::reset);
        self.slave.restore(core);
        self.follow_registers(core);
    }

    fn schema(&self) -> u64 {
        snapshot::mix(Pm::SCHEMA, &[snapshot::fnv(b"mcp51")])
    }

    fn save(&mut self, w: &mut Writer) {
        w.put(&self.pm);
        w.put(&self.blocks);
        for s in &mut self.smbus {
            w.put(&s.regs);
            s.chips.save(w);
        }
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        r.get(&mut self.pm)?;
        r.get(&mut self.blocks)?;
        for s in &mut self.smbus {
            r.get(&mut s.regs)?;
            s.chips.load(r)?;
        }
        Ok(())
    }
}

const SMBUS_LEN: u32 = 64;

mod host {
    pub const PROTOCOL: usize = 0x00;
    pub const STATUS: usize = 0x01;
    pub const ADDRESS: usize = 0x02;
    pub const COMMAND: usize = 0x03;
    pub const DATA: usize = 0x04;
    pub const BLOCK_COUNT: usize = 0x24;
    pub const READ: u8 = 1 << 0;
    pub const DONE: u8 = 1 << 7;
    /// STATUS: nothing answered at the address.
    pub const NO_ACKNOWLEDGE: u8 = 0x10;
}

/// An SMBus host controller and the chips behind it.
struct HostController {
    regs: [u8; SMBUS_LEN as usize],
    chips: Chips,
}

impl HostController {
    fn new(chips: Vec<(u8, Box<dyn Chip>)>) -> HostController {
        HostController { regs: [0; _], chips: Chips(chips) }
    }

    fn reset(&mut self) {
        self.regs = [0; _];
        self.chips.reset();
    }

    fn read(&self, off: usize) -> u8 {
        self.regs.get(off).copied().unwrap_or(0xff)
    }

    fn write(&mut self, off: usize, v: u8) {
        match off {
            host::PROTOCOL => {
                self.regs[host::PROTOCOL] = 0;
                self.regs[host::STATUS] = host::DONE | if self.transact(v) { 0 } else { host::NO_ACKNOWLEDGE };
            }
            host::STATUS => self.regs[off] &= !v,
            _ => {
                if let Some(r) = self.regs.get_mut(off) {
                    *r = v;
                }
            }
        }
    }

    /// Runs the transaction that `v` in the protocol register starts. False if nothing answers.
    fn transact(&mut self, v: u8) -> bool {
        let (addr, read, cmd) = (self.regs[host::ADDRESS] >> 1, v & host::READ != 0, self.regs[host::COMMAND]);
        let kind = match v >> 1 & 7 {
            1 => protocol::QUICK,
            2 => protocol::BYTE,
            3 => protocol::BYTE_DATA,
            4 => protocol::WORD_DATA,
            5 => protocol::BLOCK,
            _ => return false,
        };
        let done = if kind == protocol::BLOCK {
            self.block(addr, read, cmd)
        } else {
            let mut data = [self.regs[host::DATA], self.regs[host::DATA + 1]];
            let done = self.chips.transact(Transaction { protocol: kind, addr, read, cmd }, &mut data);
            self.regs[host::DATA..host::DATA + 2].copy_from_slice(&data);
            done
        };
        if smbus::trace() {
            eprintln!("smbus: {addr:02x} {} protocol {kind} [{cmd:02x}] {:02x?} {done}", if read { "read" } else { "write" }, &self.regs[host::DATA..host::DATA + 2]);
        }
        done
    }

    fn block(&mut self, addr: u8, read: bool, cmd: u8) -> bool {
        let Some(chip) = self.chips.find(addr) else { return false };
        let chip = self.chips.chip(chip);
        if read {
            let Some(len) = chip.block_len() else { return false };
            self.regs[host::BLOCK_COUNT] = len;
        }
        let len = self.regs[host::BLOCK_COUNT].min(32);
        for i in 0..len {
            let (reg, data) = (cmd.wrapping_add(i), &mut self.regs[host::DATA + i as usize]);
            if read {
                *data = chip.read(reg);
            } else {
                chip.write(reg, *data);
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interrupts::Interrupts;

    const PM: u16 = 0x1000;
    const SMI: u16 = 0x1400;

    struct Dimm;

    impl Chip for Dimm {
        fn read(&mut self, reg: u8) -> u8 {
            reg ^ 0xff
        }
    }

    /// The chip next to the CPU sits at unit `nearer`.
    fn chip(nearer: u16) -> (Mcp51, Core) {
        let mut core = Core::new(1 << 20, vec![0; 0x2_0000], Interrupts::new(0), PciBus::new(wiring(1, |_, _| None)));
        let own = [(HOST, host()), (LPC, lpc()), (SMBUS, smbus()), (AC97, audio())].map(|(at, c)| (core.pci.add(at, c, Some(0)), at.dev - UNIT));
        let near = core.pci.add(Bdf::new(0, 0, 0), host(), None);
        core.pci.cfg_mut(near).write(0x46, 1, nearer.into());
        let mut m = Mcp51::new(Functions { lpc: 1, smbus: 2, nearer: near }, own.to_vec(), vec![(0x50, Box::new(Dimm))]);
        for (base, v) in [(BLOCKS[0], PM), (BLOCKS[1], SMI)] {
            core.pci.cfg_mut(2).write(base, 2, v.into());
        }
        m.config_written(&mut core);
        (m, core)
    }

    fn write(m: &mut Mcp51, core: &mut Core, region: u8, off: u16, size: u8, v: u32) {
        assert!(m.io_write(Io { port: off, off, region, size }, v, core));
    }

    fn read(m: &mut Mcp51, core: &mut Core, region: u8, off: u16, size: u8) -> u32 {
        m.io_read(Io { port: off, off, region, size }, core).unwrap()
    }

    #[test]
    fn a_link_has_four_bits_that_pick_an_irq_or_a_higher_io_apic_input() {
        let mut c = lpc();
        c.data[LINKS] = 0xb5;
        c.data[LINKS + 1] = 0x81;
        let Wiring { route, inputs: Inputs::Routed(input), .. } = wiring(0, |_, _| None) else { unreachable!() };
        assert_eq!([0, 1, 2, 3].map(|l| route(&c, l)), [Some(5), Some(11), None, None]);
        assert_eq!([0, 1, 2, 3].map(|l| input(&c, l)), [None, None, Some(23), Some(20)]);
    }

    #[test]
    fn a_command_raises_an_smi_only_while_software_smis_are_on() {
        let (mut m, mut core) = chip(0);
        write(&mut m, &mut core, SMI_BLOCK, smi::COMMAND as u16, 1, 0xa1);
        assert!(!core.smi);
        assert_eq!(read(&mut m, &mut core, SMI_BLOCK, smi::COMMAND as u16, 1), 0xa1);
        write(&mut m, &mut core, SMI_BLOCK, 0, 4, u32::MAX);
        write(&mut m, &mut core, SMI_BLOCK, smi::ENABLE as u16, 4, smi::GLOBAL | smi::SOFTWARE);
        assert!(!core.smi, "the status bit was cleared before");
        write(&mut m, &mut core, SMI_BLOCK, smi::COMMAND as u16, 1, 0xa0);
        assert!(core.smi);
    }

    #[test]
    fn sleep_type_7_is_soft_off() {
        let (mut m, mut core) = chip(0);
        write(&mut m, &mut core, PM_BLOCK, pm::reg::PM1_CNT, 2, 1 << 10 | 1 << 13);
        assert!(!core.power_off_requested);
        write(&mut m, &mut core, PM_BLOCK, pm::reg::PM1_CNT, 2, 7 << 10 | 1 << 13);
        assert!(core.power_off_requested);
    }

    #[test]
    fn the_smbus_reads_a_module_and_reports_an_empty_socket() {
        let (mut m, mut core) = chip(0);
        let mut receive = |addr: u32| {
            write(&mut m, &mut core, SMBUS_REGION, host::ADDRESS as u16, 1, addr << 1);
            write(&mut m, &mut core, SMBUS_REGION, host::COMMAND as u16, 1, 2);
            write(&mut m, &mut core, SMBUS_REGION, host::PROTOCOL as u16, 1, 0x07);
            [host::STATUS, host::DATA].map(|r| read(&mut m, &mut core, SMBUS_REGION, r as u16, 1) as u8)
        };
        assert_eq!(receive(0x50), [host::DONE, 0xfd]);
        assert_eq!(receive(0x51)[0], host::DONE | host::NO_ACKNOWLEDGE);
    }

    #[test]
    fn the_firmware_can_switch_the_sound_controller_off() {
        let (mut m, mut core) = chip(0);
        let hidden = |core: &Core| core.pci.functions()[3].hidden;
        assert!(!hidden(&core));
        core.pci.cfg_mut(2).write(DISABLED, 1, AC97_OFF.into());
        m.config_written(&mut core);
        assert!(hidden(&core));
    }

    #[test]
    fn the_chip_nearer_to_the_cpu_covers_it_until_one_of_them_moves() {
        let (mut m, mut core) = chip(UNIT.into());
        assert!(core.pci.functions()[0].covered);
        core.pci.cfg_mut(0).write(0x46, 1, 0x10);
        m.config_written(&mut core);
        let f = core.pci.functions();
        assert!(!f[0].covered);
        assert_eq!([0, 1, 2, 3].map(|i| f[i].at.dev), [0x10, 0x11, 0x11, 0x17]);
    }
}
