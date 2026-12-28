//! The Xbox's south bridge, NVIDIA's MCPX: the LPC bridge with its interrupt
//! routing and boot ROM, power management, the SMBus controller, and the
//! chips on that bus. NVIDIA published no manual. Identities, registers and
//! the chips' answers follow xemu's `hw/xbox` (Espen Tveit, Jannik Vogel,
//! Matt Borgerson and the xemu and XQEMU authors), and the SMBus controller
//! also Linux's i2c-amd756.c (Merlin Hughes, Frodo Looijaard, Philip Edelbrock).

use snapshot::{Reader, Result, Snap, Writer};

use crate::chipset::c51::function;
use crate::chipset::isa;
use crate::core::{Core, RomView};
use crate::device::{Claims, Device, Io, bytes_le, floating};
use crate::pci::{self, BarKind, Bdf, ConfigSpace, INTERRUPT_PIN};
use crate::pci_bus::{Inputs, PciBus, Wiring};
use crate::pm::{self, Pm};
use crate::ram::Ram;
use crate::smbus::{self, Chip, Chips, Registers, Transaction};
use crate::xbox_eeprom::Eeprom;

pub(crate) const HOST: Bdf = Bdf::new(0, 0, 0);
pub(crate) const MEMORY: Bdf = Bdf::new(0, 0, 3);
pub(crate) const LPC: Bdf = Bdf::new(0, 1, 0);
pub(crate) const SMBUS: Bdf = Bdf::new(0, 1, 1);
pub(crate) const USB: [Bdf; 2] = [Bdf::new(0, 2, 0), Bdf::new(0, 3, 0)];
pub(crate) const NETWORK: Bdf = Bdf::new(0, 4, 0);
pub(crate) const APU: Bdf = Bdf::new(0, 5, 0);
pub(crate) const AC97: Bdf = Bdf::new(0, 6, 0);
pub(crate) const IDE: Bdf = Bdf::new(0, 9, 0);
pub(crate) const AGP_BRIDGE: Bdf = Bdf::new(0, 30, 0);
/// The bus behind the AGP bridge.
pub(crate) const GRAPHICS_BUS: u8 = 1;

pub(crate) const PM_TIMER_HZ: u64 = 3_375_000;
pub(crate) const PIT_HZ: u64 = 1_125_000;

/// Registers of the LPC bridge.
mod reg {
    /// The IRQs of the SCI and of the SMBus controller, a byte for each.
    pub const ACPI_IRQS: usize = 0x64;
    /// The IRQs of PIRQA to PIRQD, a byte for each.
    pub const PIRQS: usize = 0x68;
    /// The IRQs of the chip's own functions, four bits for each.
    pub const OWN_IRQS: usize = 0x6c;
    /// The base of the power management ports, with bit 0 set once it counts.
    pub const PM_BASE: usize = 0x84;
    pub const BOOT_ROM: usize = 0x80;
    /// BOOT_ROM: the boot ROM is off until the next reset.
    pub const BOOT_ROM_OFF: u8 = 1 << 1;
}

/// The first of PIRQA to PIRQD, after the links of the chip's own functions.
const PIRQA: usize = 8;

fn link(at: Bdf, pin: u8) -> Option<usize> {
    match (at.bus, at.dev) {
        (0, 2..=6) => Some(at.dev as usize - 2),
        (0, 9) => Some(6),
        (0, 30) => Some(PIRQA + 2),
        (0, _) => Some(7),
        _ => Some(PIRQA + 1 + pin as usize),
    }
}

pub(crate) fn wiring(router: usize) -> Wiring {
    fn route(router: &ConfigSpace, link: usize) -> Option<u8> {
        let irq = match link.checked_sub(PIRQA) {
            None => router.data[reg::OWN_IRQS + link / 2] >> (4 * (link % 2)) & 0xf,
            Some(n) => router.data[reg::PIRQS + n % 4],
        };
        (1..16).contains(&irq).then_some(irq)
    }
    Wiring { pirq: link, router, route, inputs: Inputs::Routed(|_, _| None) }
}

const STATUS: u16 = 0x00b0;

/// The host bridge, 10DE:02A5.
pub(crate) fn host() -> ConfigSpace {
    let mut c = function(0x02a5, 0x06_00_00, 0xa1, 0x80, STATUS);
    c.writable[0x40..0x100].fill(0xff);
    c
}

/// The memory controller, 10DE:02A6.
pub(crate) fn memory() -> ConfigSpace {
    let mut c = function(0x02a6, 0x05_00_00, 0xa1, 0x80, STATUS);
    c.writable[0x40..0x100].fill(0xff);
    c
}

/// Revisions of the MCPX. Kernels expect a hub before the controller ports up to B3.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Revision {
    B2 = 0xb2,
    D4 = 0xd4,
}

/// The LPC bridge, 10DE:01B2.
pub(crate) fn lpc(revision: Revision) -> ConfigSpace {
    let mut c = function(0x01b2, 0x06_01_00, revision as u8, 0x80, STATUS);
    c.add_bar(0, BarKind::Io, PM_LEN as u32);
    c.writable[0x40..0x100].fill(0xff);
    c.set16(reg::ACPI_IRQS, 0x0b0c);
    c.set32(reg::PIRQS, 0x0003_1000);
    c.set32(reg::OWN_IRQS, 0x0e06_5491);
    c.lock(reg::PIRQS, 8);
    c
}

/// The SMBus controller, 10DE:01B4.
pub(crate) fn smbus() -> ConfigSpace {
    let mut c = function(0x01b4, 0x0c_05_00, 0xb1, 0x80, STATUS);
    c.add_bar(0, BarKind::Io, 16);
    c.add_bar(1, BarKind::Io, SMBUS_LEN as u32);
    c.add_bar(2, BarKind::Io, 32);
    c
}

/// Either USB controller, 10DE:01C2.
pub(crate) fn usb() -> ConfigSpace {
    let mut c = function(0x01c2, 0x0c_03_10, 0xb1, 0x00, STATUS);
    c.add_bar(0, BarKind::Mem, usb::ohci::REGS_LEN);
    c.data[INTERRUPT_PIN] = 1;
    c
}

/// The IDE controller, 10DE:01BC.
pub(crate) fn ide() -> ConfigSpace {
    let mut c = function(0x01bc, 0x01_01_8a, 0xb1, 0x00, STATUS);
    c.add_bar(4, BarKind::Io, 16);
    c
}

/// The audio processor, 10DE:01B0.
pub(crate) fn apu() -> ConfigSpace {
    let mut c = function(0x01b0, 0x04_01_00, 0xb1, 0x00, STATUS);
    c.add_bar(0, BarKind::Mem, 0x8_0000);
    c.data[INTERRUPT_PIN] = 1;
    c
}

/// The AC'97 controller, 10DE:01B1.
pub(crate) fn ac97() -> ConfigSpace {
    let mut c = function(0x01b1, 0x04_01_00, 0xb1, 0x00, STATUS);
    c.add_bar(0, BarKind::Io, 0x100);
    c.add_bar(1, BarKind::Io, 0x80);
    c.add_bar(2, BarKind::Mem, 0x1000);
    c.data[INTERRUPT_PIN] = 1;
    c
}

/// The AGP bridge, 10DE:01B7.
pub(crate) fn agp_bridge() -> ConfigSpace {
    let mut c = pci::i440bx_agp_bridge();
    c.set32(0x00, 0x01b7_10de);
    c.data[0x08] = 0xa1;
    c.writable[0x40..0x100].fill(0xff);
    c
}

const PM_LEN: usize = 0x100;
const PM_REGION: u8 = 0;
const SMBUS_REGION: u8 = 1;
const ISA_REGIONS: u8 = 8;

/// Offsets in the power management ports, after the PM1 registers and the timer.
mod power {
    pub const GPE: u16 = 0x20;
    pub const GPE_END: u16 = 0x24;
    /// What the video encoder's FIELD pin shows, in bit 5.
    pub const FIELD: usize = 0xc0;
    /// The system management controller pulled its interrupt line.
    pub const GPE_SMC: u8 = 1;
}

/// How long the TV signal's field pin stays at each level.
const FIELD_NS: u64 = 1_000_000_000 / 60;

/// `PCSLOP_MCP_TRACE` logs accesses to the power management ports.
fn trace(what: &str, at: Io, v: u32) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if at.off != pm::reg::PM_TMR && *ON.get_or_init(|| std::env::var_os("PCSLOP_MCP_TRACE").is_some_and(|v| !v.is_empty())) {
        eprintln!("mcpx: {what} {:04x}.{} {v:x}", at.port, at.size);
    }
}

pub(crate) struct Mcpx {
    lpc: usize,
    smbus: usize,
    pm: Pm,
    ports: [u8; PM_LEN],
    host: HostController,
    pub smc: Smc,
    pub eeprom: Eeprom,
    chips: Chips,
    /// The last 512 bytes that the CPU sees of the ROM after a reset.
    boot_rom: Vec<u8>,
    boot_rom_on: bool,
}

impl Mcpx {
    /// Kernels from 4817 on place the power management ports with the register, older ones with the BAR.
    fn pm_base(&self, pci: &PciBus) -> Option<u16> {
        let set = pci.cfg(self.lpc).read(reg::PM_BASE, 4);
        if set & 1 != 0 { Some(set as u16 & 0xff00) } else { pci.cfg(self.lpc).io_bar(0) }
    }

    pub fn new(lpc: usize, smbus: usize, boot_rom: Vec<u8>) -> Mcpx {
        let chips: Vec<(u8, Box<dyn Chip>)> = vec![(VIDEO_ENCODER, Box::new(Registers([0; 256]))), (THERMOMETER, Box::new(Thermometer))];
        Mcpx {
            lpc,
            smbus,
            pm: Pm::with_32_bit_timer(),
            ports: [0; PM_LEN],
            host: HostController::default(),
            smc: Smc::default(),
            eeprom: Eeprom::default(),
            chips: Chips(chips),
            boot_rom,
            boot_rom_on: true,
        }
    }

    fn acpi_irq(&self, core: &Core, n: usize) -> u8 {
        core.pci.cfg(self.lpc).data[reg::ACPI_IRQS + n] & 0xf
    }

    fn drive_irqs(&mut self, core: &mut Core) {
        let (sci, smbus) = (self.acpi_irq(core, 0), self.acpi_irq(core, 1));
        core.irq.sci_irq = sci;
        core.irq.sci = sci != 0 && self.pm.sci(core.clock.pm_count());
        core.irq.pci_changed = true;
        if smbus != 0 {
            core.irq.set_irq(smbus, self.host.irq());
        }
    }

    /// The system management controller has something to say.
    fn raise_smc(&mut self, core: &mut Core) {
        self.pm.raise_gpe(power::GPE_SMC);
        self.drive_irqs(core);
    }

    fn follow_registers(&mut self, core: &mut Core) {
        if core.pci.cfg(self.lpc).data[reg::BOOT_ROM] & reg::BOOT_ROM_OFF != 0 && self.boot_rom_on {
            self.boot_rom_on = false;
            self.overlay(core);
        }
        self.drive_irqs(core);
    }

    fn overlay(&self, core: &mut Core) {
        let view = core.rom_view.get_or_insert_with(|| RomView { bytes: Ram::new(core.rom.len()), writable: false });
        view.writable = self.boot_rom_on;
        view.bytes.copy_from_slice(&core.rom);
        if self.boot_rom_on {
            let at = core.rom.len() - self.boot_rom.len();
            view.bytes[at..].copy_from_slice(&self.boot_rom);
        }
    }

    fn transact(&mut self, core: &mut Core) {
        let t = self.host.transaction();
        let mut data = self.host.data;
        let done = match t.addr {
            SMC => smbus::transact(&mut self.smc, t, &mut data),
            EEPROM => {
                self.eeprom.seal(&core.mem.ram);
                smbus::transact(&mut self.eeprom, t, &mut data)
            }
            _ => self.chips.transact(t, &mut data),
        };
        if smbus::trace() {
            eprintln!("smbus: {:02x} {} protocol {} [{:02x}] {data:02x?} {done}", t.addr, if t.read { "read" } else { "write" }, t.protocol, t.cmd);
        }
        self.host.finish(done, data);
        core.power_off_requested |= self.smc.powers_off();
        core.reset_requested |= self.smc.resets_board();
    }
}

impl Device for Mcpx {
    fn name(&self) -> &'static str {
        "MCPX"
    }

    fn claims(&self, pci: &PciBus, c: &mut Claims) {
        c.movable_ports(PM_REGION, self.pm_base(pci), PM_LEN as u16);
        c.movable_ports(SMBUS_REGION, pci.cfg(self.smbus).io_bar(1), SMBUS_LEN);
        isa::claims_from(ISA_REGIONS, c);
    }

    fn io_read(&mut self, at: Io, core: &mut Core) -> Option<u32> {
        let v = match at.region {
            // Translated code reads the timer by the same formula, so the count never steps back between the two.
            PM_REGION if (pm::reg::PM_TMR..pm::reg::PM_TMR + 4).contains(&at.off) => core.clock.pm_timer() >> (8 * (at.off - pm::reg::PM_TMR)) & floating(at.size),
            PM_REGION if at.off < pm::reg::GPE0_STS => self.pm.read(at.off, at.size, core.clock.pm_count()),
            PM_REGION if (power::GPE..power::GPE_END).contains(&at.off) => self.pm.read(at.off - power::GPE + pm::reg::GPE0_STS, at.size, 0),
            PM_REGION => {
                self.ports[power::FIELD] = ((core.now_ns() / FIELD_NS % 2) as u8) << 5;
                bytes_le(at.size, |i| self.ports.get(at.off as usize + i).copied().unwrap_or(0xff))
            }
            SMBUS_REGION => bytes_le(at.size, |i| self.host.read(at.off as usize + i)),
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
            PM_REGION if at.off < pm::reg::GPE0_STS => self.pm.write(at.off, at.size, v, core.clock.pm_count()),
            PM_REGION if (power::GPE..power::GPE_END).contains(&at.off) => self.pm.write(at.off - power::GPE + pm::reg::GPE0_STS, at.size, v, 0),
            PM_REGION => bytes.filter(|(off, _)| *off < PM_LEN).for_each(|(off, v)| self.ports[off] = v),
            _ => {
                let start = bytes.fold(false, |start, (off, v)| self.host.write(off, v) || start);
                if start {
                    self.transact(core);
                }
            }
        }
        self.drive_irqs(core);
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
        core.irq.sci = core.irq.sci_irq != 0 && self.pm.sci(core.clock.pm_count());
    }

    fn power_button(&mut self, core: &mut Core) {
        self.smc.status |= smc::POWER_BUTTON;
        self.raise_smc(core);
    }

    fn disc_changed(&mut self, present: bool, core: &mut Core) {
        let ejected = std::mem::replace(&mut self.smc.disc, present);
        self.smc.move_tray(false);
        self.raise_smc(core);
        core.reset_requested |= ejected && self.smc.registers[smc::STAY_ON_EJECT as usize] == 0;
    }

    fn pm_timer_port(&self, pci: &PciBus) -> Option<u16> {
        Some(self.pm_base(pci)? + pm::reg::PM_TMR)
    }

    fn config_written(&mut self, core: &mut Core) {
        self.follow_registers(core);
    }

    fn nonvolatile(&self) -> Option<(&'static str, Vec<u8>)> {
        Some(("eeprom.bin", self.eeprom.open()))
    }

    fn restore_nonvolatile(&mut self, data: &[u8]) {
        if let Ok(data) = data.try_into() {
            self.eeprom = Eeprom::new(data);
        }
    }

    fn reset(&mut self, core: &mut Core) {
        self.pm.reset();
        self.ports = [0; PM_LEN];
        self.host = HostController::default();
        self.smc.reset();
        self.chips.reset();
        self.boot_rom_on = true;
        self.overlay(core);
        self.drive_irqs(core);
    }

    fn schema(&self) -> u64 {
        snapshot::mix(Pm::SCHEMA, &[HostController::SCHEMA, Smc::SCHEMA, Eeprom::SCHEMA, snapshot::fnv(b"mcpx")])
    }

    fn save(&mut self, w: &mut Writer) {
        w.put(&self.pm);
        w.put(&self.ports);
        w.put(&self.host);
        w.put(&self.smc);
        w.put(&self.eeprom);
        self.chips.save(w);
        w.put(&self.boot_rom_on);
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        r.get(&mut self.pm)?;
        r.get(&mut self.ports)?;
        r.get(&mut self.host)?;
        r.get(&mut self.smc)?;
        r.get(&mut self.eeprom)?;
        self.chips.load(r)?;
        r.get(&mut self.boot_rom_on)
    }

    fn loaded(&mut self, core: &mut Core) {
        self.overlay(core);
        self.drive_irqs(core);
    }
}

const SMBUS_LEN: u16 = 16;

mod host {
    pub const STATUS: usize = 0x0;
    pub const CONTROL: usize = 0x2;
    pub const ADDRESS: usize = 0x4;
    pub const DATA: usize = 0x6;
    pub const COMMAND: usize = 0x8;
    /// STATUS: nothing answered at the address.
    pub const NO_ACKNOWLEDGE: u8 = 1 << 2;
    pub const DONE: u8 = 1 << 4;
    /// STATUS: writing 1 clears these.
    pub const EVENTS: u8 = 0x37;
    pub const PROTOCOL: u8 = 7;
    pub const START: u8 = 1 << 3;
    pub const INTERRUPT: u8 = 1 << 4;
}

/// The SMBus controller, which has the registers of AMD's 756.
#[derive(Default, Snap)]
struct HostController {
    status: u8,
    control: u8,
    address: u8,
    command: u8,
    data: [u8; 2],
}

impl HostController {
    fn irq(&self) -> bool {
        self.control & host::INTERRUPT != 0 && self.status & host::EVENTS != 0
    }

    fn transaction(&self) -> Transaction {
        Transaction { protocol: self.control & host::PROTOCOL, addr: self.address >> 1, read: self.address & 1 != 0, cmd: self.command }
    }

    fn finish(&mut self, done: bool, data: [u8; 2]) {
        self.data = data;
        self.status |= if done { host::DONE } else { host::NO_ACKNOWLEDGE };
    }

    fn read(&self, off: usize) -> u8 {
        match off {
            host::STATUS => self.status,
            host::CONTROL => self.control,
            host::ADDRESS => self.address,
            host::DATA => self.data[0],
            n if n == host::DATA + 1 => self.data[1],
            host::COMMAND => self.command,
            _ => 0,
        }
    }

    /// True if the write starts a transaction.
    fn write(&mut self, off: usize, v: u8) -> bool {
        match off {
            host::STATUS => self.status &= !v,
            host::CONTROL => {
                self.control = v & !host::START;
                return v & host::START != 0;
            }
            host::ADDRESS => self.address = v,
            host::DATA => self.data[0] = v,
            n if n == host::DATA + 1 => self.data[1] = v,
            host::COMMAND => self.command = v,
            _ => {}
        }
        false
    }
}

const SMC: u8 = 0x10;
/// A Conexant CX25871.
const VIDEO_ENCODER: u8 = 0x45;
const THERMOMETER: u8 = 0x4c;
const EEPROM: u8 = 0x54;

/// The registers of the system management controller, a PIC16LC63A.
mod smc {
    pub const VERSION: u8 = 0x01;
    pub const POWER: u8 = 0x02;
    pub const TRAY: u8 = 0x03;
    pub const AV_PACK: u8 = 0x04;
    pub const CPU_TEMPERATURE: u8 = 0x09;
    pub const BOARD_TEMPERATURE: u8 = 0x0a;
    pub const TRAY_CONTROL: u8 = 0x0c;
    pub const ERROR_WRITE: u8 = 0x0e;
    pub const ERROR_READ: u8 = 0x0f;
    pub const STATUS: u8 = 0x11;
    /// Zero for a reset when the tray opens.
    pub const STAY_ON_EJECT: u8 = 0x19;
    pub const CHALLENGE: u8 = 0x1c;
    pub const CHALLENGE_END: u8 = 0x1f;

    /// POWER: a reset, a power cycle and off.
    pub const RESET: u8 = 0x01;
    pub const CYCLE: u8 = 0x40;
    pub const OFF: u8 = 0x80;

    /// STATUS.
    pub const POWER_BUTTON: u8 = 0x01;
    pub const TRAY_CLOSED: u8 = 0x02;
    pub const TRAY_OPENING: u8 = 0x04;
}

/// The cable at the AV port.
const HDTV_PACK: u8 = 1;
const TEMPERATURE: u8 = 40;

#[derive(Default, Snap)]
pub(crate) struct Smc {
    registers: [u8; 32],
    version_at: u8,
    tray_open: bool,
    disc: bool,
    pub status: u8,
    off: bool,
    reset: bool,
}

impl Smc {
    fn move_tray(&mut self, open: bool) {
        self.tray_open = open;
        self.status |= if self.tray_open { smc::TRAY_OPENING } else { smc::TRAY_CLOSED };
    }

    fn tray_state(&self) -> u8 {
        match (self.tray_open, self.disc) {
            (true, _) => 0x10,
            (false, false) => 0x40,
            (false, true) => 0x60,
        }
    }
}

impl Chip for Smc {
    fn read(&mut self, reg: u8) -> u8 {
        match reg {
            smc::VERSION => {
                self.version_at = (self.version_at + 1) % 3;
                b"1P0"[self.version_at as usize]
            }
            smc::TRAY => self.tray_state(),
            smc::AV_PACK => HDTV_PACK,
            smc::CPU_TEMPERATURE | smc::BOARD_TEMPERATURE => TEMPERATURE,
            smc::ERROR_READ => self.registers[smc::ERROR_WRITE as usize],
            smc::STATUS => std::mem::take(&mut self.status),
            // Any numbers but zeros will do.
            smc::CHALLENGE..=smc::CHALLENGE_END => reg | 0x40,
            _ => self.registers.get(reg as usize).copied().unwrap_or(0),
        }
    }

    fn write(&mut self, reg: u8, v: u8) {
        match reg {
            smc::VERSION => self.version_at = v % 3,
            smc::POWER => {
                self.reset |= v & (smc::RESET | smc::CYCLE) != 0;
                self.off |= v & smc::OFF != 0;
            }
            smc::TRAY_CONTROL => self.move_tray(v & 1 == 0),
            _ => {
                if let Some(r) = self.registers.get_mut(reg as usize) {
                    *r = v;
                }
            }
        }
    }

    /// The controller keeps running, and what software left in it stays.
    fn reset(&mut self) {
        (self.off, self.reset) = (false, false);
    }

    fn powers_off(&self) -> bool {
        self.off
    }

    fn resets_board(&mut self) -> bool {
        std::mem::take(&mut self.reset)
    }
}

/// An ADM1032.
struct Thermometer;

impl Chip for Thermometer {
    fn read(&mut self, reg: u8) -> u8 {
        if reg < 2 { TEMPERATURE } else { 0 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interrupts::Interrupts;

    const PM: u16 = 0x8000;
    const BUS: u16 = 0xc000;
    const LPC_AT: usize = 0;

    fn board() -> (Mcpx, Core) {
        let mut core = Core::new(64 << 20, vec![0x11; 0x4_0000], Interrupts::new(0), PciBus::new(wiring(LPC_AT)));
        core.rom_window = 16 << 20;
        core.flat_ram = true;
        let lpc = core.pci.add(LPC, lpc(Revision::D4), Some(0));
        let smbus = core.pci.add(SMBUS, smbus(), Some(0));
        let mut m = Mcpx::new(lpc, smbus, vec![0x22; 512]);
        m.reset(&mut core);
        core.pci.write_config(lpc, reg::ACPI_IRQS, 2, 0x0b0c);
        (m, core)
    }

    fn smbus_io(off: u16) -> Io {
        Io { port: BUS + off, off, region: SMBUS_REGION, size: 1 }
    }

    fn read_register(m: &mut Mcpx, core: &mut Core, chip: u8, reg: u8) -> Option<u8> {
        m.io_write(smbus_io(0), 0xff, core);
        m.io_write(smbus_io(4), (chip << 1 | 1) as u32, core);
        m.io_write(smbus_io(8), reg as u32, core);
        m.io_write(smbus_io(2), 0x1a, core);
        let status = m.io_read(smbus_io(0), core).unwrap() as u8;
        (status & host::DONE != 0).then(|| m.io_read(smbus_io(6), core).unwrap() as u8)
    }

    #[test]
    fn the_boot_rom_covers_the_end_of_every_copy_of_the_bios_until_it_is_switched_off() {
        let (mut m, mut core) = board();
        let end = core.rom_window as usize - 1;
        assert_eq!([core.rom_byte(end), core.rom_byte(end - 511), core.rom_byte(end - 512)], [0x22, 0x22, 0x11]);
        core.rom_write(0xffff_d52c, 0x77);
        assert_eq!(core.rom_byte((0xffff_d52c - core.rom_base()) as usize), 0x77, "the cache holds what early code writes there");
        core.pci.write_config(LPC_AT, reg::BOOT_ROM, 4, 2);
        m.config_written(&mut core);
        assert_eq!([core.rom_byte(end), core.rom_byte((0xffff_d52c - core.rom_base()) as usize)], [0x11, 0x11]);
        core.pci.write_config(LPC_AT, reg::BOOT_ROM, 4, 0);
        m.config_written(&mut core);
        assert_eq!(core.rom_byte(end), 0x11, "it stays off until a reset");
        m.reset(&mut core);
        assert_eq!(core.rom_byte(end), 0x22);
    }

    #[test]
    fn the_management_controller_spells_its_version_one_letter_at_a_time() {
        let (mut m, mut core) = board();
        let letters: Vec<u8> = (0..4).map(|_| read_register(&mut m, &mut core, SMC, smc::VERSION).unwrap()).collect();
        assert_eq!(letters, b"P01P");
        assert_eq!(read_register(&mut m, &mut core, 0x33, 0), None, "nothing is at this address");
    }

    #[test]
    fn a_finished_transaction_interrupts_until_it_is_acknowledged() {
        let (mut m, mut core) = board();
        read_register(&mut m, &mut core, SMC, smc::VERSION);
        assert_eq!(core.irq.pic.registers()[1].0, 1 << 3);
        m.io_write(smbus_io(0), 0x10, &mut core);
        assert!(!m.host.irq());
    }

    #[test]
    fn the_power_button_interrupts_and_says_so_once() {
        let (mut m, mut core) = board();
        let enable = Io { port: PM + 0x22, off: 0x22, region: PM_REGION, size: 2 };
        m.io_write(enable, 1 << power::GPE_SMC, &mut core);
        m.power_button(&mut core);
        assert!(core.irq.sci && core.irq.sci_irq == 12);
        assert_eq!(read_register(&mut m, &mut core, SMC, smc::STATUS), Some(smc::POWER_BUTTON));
        assert_eq!(read_register(&mut m, &mut core, SMC, smc::STATUS), Some(0));
    }

    #[test]
    fn the_tray_shows_the_disc_and_closes_with_what_is_in_it() {
        let (mut m, mut core) = board();
        let tray = |m: &mut Mcpx, core: &mut Core| read_register(m, core, SMC, smc::TRAY).unwrap();
        assert_eq!(tray(&mut m, &mut core), 0x40);
        m.disc_changed(true, &mut core);
        assert_eq!(tray(&mut m, &mut core), 0x60);
        m.smc.write(smc::TRAY_CONTROL, 0);
        assert_eq!(tray(&mut m, &mut core), 0x10);
        m.smc.write(smc::TRAY_CONTROL, 1);
        assert_eq!(tray(&mut m, &mut core), 0x60);
    }

    #[test]
    fn taking_the_disc_out_resets_unless_software_said_no() {
        let (mut m, mut core) = board();
        m.disc_changed(true, &mut core);
        assert!(!core.reset_requested);
        m.smc.write(smc::STAY_ON_EJECT, 1);
        m.disc_changed(false, &mut core);
        assert!(!core.reset_requested);
        m.disc_changed(true, &mut core);
        m.smc.write(smc::STAY_ON_EJECT, 0);
        m.disc_changed(false, &mut core);
        assert!(core.reset_requested);
    }

    #[test]
    fn the_power_management_ports_go_where_either_register_puts_them() {
        let (m, mut core) = board();
        assert_eq!(m.pm_timer_port(&core.pci), None);
        core.pci.write_config(LPC_AT, reg::PM_BASE, 4, 0x8001);
        assert_eq!(m.pm_timer_port(&core.pci), Some(0x8008));
        core.pci.write_config(LPC_AT, reg::PM_BASE, 4, 0);
        core.pci.write_config(LPC_AT, 0x10, 4, 0x9001);
        core.pci.write_config(LPC_AT, 0x04, 2, 1);
        assert_eq!(m.pm_timer_port(&core.pci), Some(0x9008));
    }
}
