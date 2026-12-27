//! The VIA VT82C686B south bridge: the ISA bridge with its interrupt
//! routing, IDE, two USB controllers, power management with SMIs, and the
//! built-in Super I/O and hardware monitor. Register offsets follow the
//! VT82C686A datasheet, revision 1.1. The 686B's identities, reset values
//! and SMI conditions, and the monitor's readings, follow 86Box's
//! via_pipc.c, acpi.c, sio_vt82c686.c and hwm_vt82c686.c, by Sarah Walker,
//! Miran Grca, RichardG and the 86Box authors. Its modem is left out, as on
//! boards without a modem codec.

use ac97::via;
use snapshot::{Reader, Result, Snap, Writer};

use crate::chipset::isa;
use crate::chipset::piix4::ResetConfig;
use crate::core::Core;
use crate::device::{Claims, Device, Io, bytes_le, floating};
use crate::pci::{BarKind, Bdf, CAP_PM, ConfigSpace, INTERRUPT_PIN};
use crate::pci_bus::{Inputs, PciBus, Wiring};
use crate::pm::{self, Pm, pm1};
use crate::usb_host::UsbHost;

pub(crate) const ISA: u8 = 0;
pub(crate) const IDE: u8 = 1;
pub(crate) const USB: u8 = 2;
pub(crate) const USB2: u8 = 3;
pub(crate) const PM: u8 = 4;
pub(crate) const AUDIO: u8 = 5;

const VENDOR: u16 = 0x1106;

const MISC_CONTROL_2: usize = 0x47;
/// MISC_CONTROL_2: resets the board.
const PCI_RESET: u8 = 1 << 0;
const MISC_CONTROL_3: usize = 0x48;
const IDE_OFF: u8 = 1 << 1;
const USB_OFF: u8 = 1 << 2;
/// The port, or a few from it on, that Programmable Chip Select 0 watches.
const PCS0_PORT: usize = 0x78;
const PCS_MASK: usize = 0x80;
const PCS_CONTROL: usize = 0x8b;
const PCS0_ON: u8 = 1 << 0;
const EXTENDED_FUNCTIONS: usize = 0x85;
const SUPER_IO_CONFIG: u8 = 1 << 1;
const AUDIO_OFF: u8 = 1 << 2;
const USB2_OFF: u8 = 1 << 4;

/// How the 686 routes PCI interrupts, with its ISA bridge at index `router`.
pub(crate) fn wiring(router: usize, pirq: fn(Bdf, u8) -> Option<usize>) -> Wiring {
    fn route(router: &ConfigSpace, pirq: usize) -> Option<u8> {
        let irq = match pirq {
            0 => router.data[0x55] >> 4,
            1 => router.data[0x56] & 0xf,
            2 => router.data[0x56] >> 4,
            _ => router.data[0x57] >> 4,
        };
        (!matches!(irq, 0 | 2 | 8 | 13)).then_some(irq)
    }
    Wiring { pirq, router, route, inputs: Inputs::Own }
}

/// The ISA bridge, 1106:0686.
pub(crate) fn isa_bridge() -> ConfigSpace {
    let mut c = ConfigSpace::new(VENDOR, 0x0686, 0x06_01_00, 0x40, 0x80);
    c.set16(0x04, 0x0087);
    c.lock(0x04, 2);
    c.writable[0x04] = 0x08;
    c.set16(0x06, 0x0200);
    for (reg, v) in [(MISC_CONTROL_3, 0x01), (0x4a, 0x04), (0x4f, 0x03), (0x50, 0x0e), (0x59, 0x04), (0x5a, 0x04), (0x5f, 0x04), (0x77, 0x10)] {
        c.data[reg] = v;
    }
    c
}

/// The IDE controller, 1106:0571, always at the legacy ports.
pub(crate) fn ide() -> ConfigSpace {
    let mut c = ConfigSpace::new(VENDOR, 0x0571, 0x01_01_8a, 0x06, 0x00);
    c.set16(0x06, 0x0290);
    c.add_bar(4, BarKind::Io, 16);
    c.data[0x3c] = 14;
    let regs = [
        (0x41, 0x06),
        (0x42, 0x09),
        (0x43, 0x0a),
        (0x44, 0x68),
        (0x45, 0x20),
        (0x46, 0xc0),
        (0x48, 0xa8),
        (0x49, 0xa8),
        (0x4a, 0xa8),
        (0x4b, 0xa8),
        (0x4c, 0xff),
        (0x50, 0x07),
        (0x51, 0x07),
        (0x52, 0x07),
        (0x53, 0x07),
        (0x54, 0x04),
        (0x61, 0x02),
        (0x69, 0x02),
    ];
    for (reg, v) in regs {
        c.data[reg] = v;
    }
    add_power_capability(&mut c, 0xc0);
    c
}

/// Either USB controller, 1106:3038.
pub(crate) fn usb() -> ConfigSpace {
    let mut c = ConfigSpace::new(VENDOR, 0x3038, 0x0c_03_00, 0x1a, 0x00);
    c.set16(0x06, 0x0210);
    c.data[0x0d] = 0x16;
    c.add_bar(4, BarKind::Io, 32);
    c.data[INTERRUPT_PIN] = 4;
    c.data[0x60] = 0x10;
    c.lock(0x60, 1);
    add_power_capability(&mut c, 0x80);
    UsbHost::add_legacy_support(&mut c);
    c
}

/// The power management function, 1106:3057.
pub(crate) fn power_management() -> ConfigSpace {
    let mut c = ConfigSpace::new(VENDOR, 0x3057, 0x06_80_00, 0x40, 0x00);
    c.set16(0x06, 0x0290);
    c.lock(0x04, 2);
    c.data[0x40] = 0x20;
    c.data[pm_config::INTERRUPT] = 0x50;
    c.writable[pm_config::INTERRUPT] = 0x0f;
    for (base, low) in [(pm_config::BASE, 0x80), (pm_config::MONITOR_BASE, 0x80), (pm::SMBBA, 0xf0)] {
        c.data[base] = 1;
        c.writable[base] = low;
    }
    c.lock(pm_config::BASE + 2, 2);
    c.lock(pm::SMBBA + 2, 2);
    add_power_capability(&mut c, 0x68);
    c
}

/// Registers of the audio function.
pub(crate) const LINK_STATUS: usize = 0x40;
pub(crate) const LINK_CONTROL: usize = 0x41;
pub(crate) const AUDIO_FUNCTIONS: usize = 0x42;
/// AUDIO_FUNCTIONS: lets the guest set the subsystem IDs.
pub(crate) const SUBSYSTEM_WRITABLE: u8 = 1 << 5;

/// The AC'97 audio controller, 1106:3058.
pub(crate) fn audio() -> ConfigSpace {
    let mut c = ConfigSpace::new(via::PCI_VENDOR, via::PCI_DEVICE, ac97::PCI_CLASS_CODE, via::PCI_REVISION, 0x00);
    c.lock(0x04, 2);
    c.writable[0x04] = 0x01;
    c.set16(0x06, 0x0200);
    c.lock(0x0d, 1);
    c.add_bar(0, BarKind::Io, via::REGS_LEN as u32);
    c.add_bar(1, BarKind::Io, 4);
    c.add_bar(2, BarKind::Io, 4);
    c.set16(0x18, 0x0331);
    c.writable[0x3c] = 0x0f;
    c.data[INTERRUPT_PIN] = 3;
    c.lock(0x40, 0xc0);
    for (reg, v, writable) in [(LINK_CONTROL, 0, 0xff), (AUDIO_FUNCTIONS, 0, 0xff), (0x43, 0x1c, 0xff), (0x48, 0x01, 0x0f), (0x4a, 0x00, 0xff), (0x4b, 0x02, 0xff)] {
        c.data[reg] = v;
        c.writable[reg] = writable;
    }
    add_power_capability(&mut c, 0xc0);
    c.writable[0xc4] = 0x03;
    c
}

fn add_power_capability(c: &mut ConfigSpace, off: usize) {
    c.add_capability(off, CAP_PM);
    c.data[off + 2] = 0x02;
    c.lock(off, 4);
}

/// The ISA bridge and the PC/AT ports behind it.
pub(crate) struct IsaBridge {
    function: usize,
    device: u8,
    /// The functions a platform reset takes back to their defaults.
    reset: Vec<ResetConfig>,
}

impl IsaBridge {
    /// `device` is the south bridge's device number on bus 0.
    pub fn new(function: usize, device: u8, reset: Vec<ResetConfig>) -> IsaBridge {
        IsaBridge { function, device, reset }
    }

    fn hide_functions(&self, core: &mut Core) {
        let c = core.pci.cfg(self.function);
        let (misc, extended) = (c.data[MISC_CONTROL_3], c.data[EXTENDED_FUNCTIONS]);
        for (func, off) in [(IDE, misc & IDE_OFF), (USB, misc & USB_OFF), (USB2, extended & USB2_OFF), (AUDIO, extended & AUDIO_OFF)] {
            core.pci.set_hidden(Bdf::new(0, self.device, func), off != 0);
        }
    }
}

impl Device for IsaBridge {
    fn name(&self) -> &'static str {
        "VT82C686B ISA bridge"
    }

    fn claims(&self, _pci: &PciBus, c: &mut Claims) {
        isa::claims(c);
    }

    fn io_read8(&mut self, at: Io, core: &mut Core) -> u8 {
        isa::read(at, core)
    }

    fn io_write8(&mut self, at: Io, v: u8, core: &mut Core) {
        isa::write(at, v, core)
    }

    fn config_written(&mut self, core: &mut Core) {
        let misc = &mut core.pci.cfg_mut(self.function).data[MISC_CONTROL_2];
        let reset = *misc & PCI_RESET != 0;
        *misc &= !PCI_RESET;
        core.reset_requested |= reset;
        self.hide_functions(core);
    }

    fn reset(&mut self, core: &mut Core) {
        for &(f, config) in &self.reset {
            *core.pci.cfg_mut(f) = config();
        }
        self.hide_functions(core);
        core.irq.pci_changed = true;
    }

    fn loaded(&mut self, core: &mut Core) {
        self.hide_functions(core);
    }
}

/// Registers of the power management function. Its SMBus registers are where the PIIX4 has them.
mod pm_config {
    pub const ENABLE: usize = 0x41;
    pub const IO_ENABLE: u8 = 1 << 7;
    pub const INTERRUPT: usize = 0x42;
    pub const BASE: usize = 0x48;
    pub const MONITOR_BASE: usize = 0x70;
    pub const MONITOR_CONTROL: usize = 0x74;
}

const PM_IO_LEN: u16 = 0x80;
/// PM I/O registers from here on are not in `Pm`.
const EXTRA: u16 = 0x0c;

/// Offsets in the PM I/O space.
mod reg {
    pub const GP_STS: u16 = 0x20;
    pub const GP_SMI_EN: u16 = 0x24;
    pub const GLB_STS: u16 = 0x28;
    pub const GLB_EN: u16 = 0x2a;
    pub const GLB_CTL: u16 = 0x2c;
    pub const SMI_ACTIVE: u16 = 0x2d;
    pub const SMI_CMD: u16 = 0x2f;
    pub const PACT_STS: u16 = 0x30;
    pub const TRAP_STS: u16 = 0x40;
    pub const EXTSMI_IN: u16 = 0x44;
    pub const TRAP_DIRECTION: u16 = 0x45;
    pub const GPI: u16 = 0x48;
    pub const GPO: u16 = 0x4c;
}

/// GLB_STS and GLB_EN bits.
mod global {
    pub const LEGACY_USB: u16 = 1 << 4;
    /// The OS released the global lock.
    pub const BIOS: u16 = 1 << 5;
    pub const SOFTWARE_SMI: u16 = 1 << 6;
    /// An access to PCS0's ports.
    pub const PCS0: u16 = 1 << 14;
}

/// GLB_CTL bits.
mod control {
    pub const SMI_EN: u16 = 1 << 0;
    /// Tells the OS that the firmware released the global lock.
    pub const BIOS_RLS: u16 = 1 << 1;
    /// Holds the next SMI back until software clears SMI_ACTIVE.
    pub const SMI_LOCK: u16 = 1 << 4;
    pub const SMI_ACTIVE: u16 = 1 << 8;
}

/// PM1_CNT: the OS releases the global lock.
const GBL_RLS: u8 = 1 << 2;
/// TRAP_DIRECTION: the trapped access was a write.
const TRAPPED_WRITE: u8 = 1 << 4;
const SLEEP_BUTTON: u16 = 1 << 9;
/// PM1 events that raise an SMI until the OS sets SCI_EN.
const SMI_EVENTS: u16 = pm1::RTC | SLEEP_BUTTON | pm1::PWRBTN;
/// SLP_TYP of suspend to disk, which is also soft off.
const SOFT_OFF: u16 = 2;

fn write_one_to_clear(off: u16) -> bool {
    matches!(off, reg::GP_STS..=0x21 | reg::GLB_STS..=0x29 | reg::PACT_STS..=0x33 | reg::TRAP_STS)
}

/// `PCSLOP_SMM_TRACE` logs what raises SMIs.
fn trace() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("PCSLOP_SMM_TRACE").is_some_and(|v| !v.is_empty()))
}

/// The power management I/O space.
pub(crate) struct PowerManagement {
    function: usize,
    isa_bridge: usize,
    pm: Pm,
    regs: [u8; (PM_IO_LEN - EXTRA) as usize],
    /// Whether an SMI was called for when last looked at.
    smi_level: bool,
}

impl PowerManagement {
    pub fn new(function: usize, isa_bridge: usize) -> PowerManagement {
        let mut p = PowerManagement { function, isa_bridge, pm: Pm::with_soft_off(&[SOFT_OFF]), regs: [0; _], smi_level: false };
        p.set_reg16(reg::GLB_CTL, control::SMI_LOCK);
        p.regs[(reg::EXTSMI_IN - EXTRA) as usize] = 0xff;
        p.regs[(reg::GPI - EXTRA) as usize..][..2].copy_from_slice(&[0xff, 0x0f]);
        p.regs[(reg::GPO - EXTRA) as usize..][..4].copy_from_slice(&0x03ff_ffffu32.to_le_bytes());
        p
    }

    fn base(&self, pci: &PciBus) -> Option<u16> {
        let c = pci.cfg(self.function);
        let base = c.read(pm_config::BASE, 2) as u16 & 0xff80;
        (c.data[pm_config::ENABLE] & pm_config::IO_ENABLE != 0 && base != 0).then_some(base)
    }

    fn reg16(&self, off: u16) -> u16 {
        let at = (off - EXTRA) as usize;
        u16::from_le_bytes([self.regs[at], self.regs[at + 1]])
    }

    fn set_reg16(&mut self, off: u16, v: u16) {
        let at = (off - EXTRA) as usize;
        self.regs[at..at + 2].copy_from_slice(&v.to_le_bytes());
    }

    fn write_extra(&mut self, off: u16, v: u8) {
        let at = (off - EXTRA) as usize;
        match off {
            _ if write_one_to_clear(off) => self.regs[at] &= !v,
            reg::SMI_ACTIVE => {
                self.regs[at] &= !v;
                self.smi_level &= v & (control::SMI_ACTIVE >> 8) as u8 == 0;
            }
            0x14..=0x15 | reg::EXTSMI_IN | reg::TRAP_DIRECTION | reg::GPI..=0x4b => {}
            _ => self.regs[at] = v,
        }
    }

    /// Notes a write that PCS0 traps. Only these registers are watched, not all
    /// ports: the BIOS finishes the OS's sleep request this way.
    fn trap_write(&mut self, at: Io, core: &Core) {
        let isa = core.pci.cfg(self.isa_bridge);
        let mask = isa.data[PCS_MASK] as u16 & 0xf;
        let first = isa.read(PCS0_PORT, 2) as u16 & !mask;
        let hit = at.port <= first + mask && first < at.port + at.size as u16;
        if hit && isa.data[PCS_CONTROL] & PCS0_ON != 0 && self.reg16(reg::GLB_EN) & global::PCS0 != 0 {
            self.set_reg16(reg::GLB_STS, self.reg16(reg::GLB_STS) | global::PCS0);
            self.regs[(reg::TRAP_DIRECTION - EXTRA) as usize] |= TRAPPED_WRITE;
        }
    }

    fn smi_called_for(&mut self, count: u64) -> bool {
        let legacy = !self.pm.acpi_mode() && self.pm.enabled_events(count) & SMI_EVENTS != 0;
        let general = self.reg16(reg::GP_STS) & self.reg16(reg::GP_SMI_EN) != 0;
        let global = self.reg16(reg::GLB_STS) & self.reg16(reg::GLB_EN) != 0;
        self.reg16(reg::GLB_CTL) & control::SMI_EN != 0 && (legacy || general || global)
    }

    fn raise_smi(&mut self, core: &mut Core) {
        let ctl = self.reg16(reg::GLB_CTL);
        self.set_reg16(reg::GLB_CTL, ctl | control::SMI_ACTIVE);
        core.smi = true;
        if trace() {
            eprintln!(
                "smm: SMI, status {:04x}, pm1 {:04x}, command {:02x}",
                self.reg16(reg::GLB_STS),
                self.pm.read(pm::reg::PM1_STS, 2, core.clock.pm_count()),
                self.regs[(reg::SMI_CMD - EXTRA) as usize]
            );
        }
    }

    /// Raises an SMI when something new calls for one, or something still does after software ended the last.
    fn drive_smi(&mut self, core: &mut Core) {
        let usb = if core.usb_smi != 0 { global::LEGACY_USB } else { 0 };
        self.set_reg16(reg::GLB_STS, self.reg16(reg::GLB_STS) | usb);
        let level = self.smi_called_for(core.clock.pm_count());
        let ctl = self.reg16(reg::GLB_CTL);
        let held = ctl & control::SMI_LOCK != 0 && ctl & control::SMI_ACTIVE != 0;
        if level && !self.smi_level {
            if held {
                return;
            }
            self.raise_smi(core);
        }
        self.smi_level = level;
    }

    fn drive_sci(&mut self, core: &mut Core) {
        core.irq.sci = self.sci(core.clock.pm_count(), core);
        core.irq.pci_changed = true;
    }

    fn sci(&mut self, count: u64, core: &Core) -> bool {
        let routed = core.pci.cfg(self.function).data[pm_config::INTERRUPT] & 0xf != 0;
        routed && self.pm.acpi_mode() && self.pm.sci(count)
    }

    fn route_sci(&self, core: &mut Core) {
        core.irq.sci_irq = core.pci.cfg(self.function).data[pm_config::INTERRUPT] & 0xf;
    }
}

impl Device for PowerManagement {
    fn name(&self) -> &'static str {
        "VT82C686B power management"
    }

    fn claims(&self, pci: &PciBus, c: &mut Claims) {
        c.movable_ports(0, self.base(pci), PM_IO_LEN);
    }

    fn io_read(&mut self, at: Io, core: &mut Core) -> Option<u32> {
        // Translated code reads the timer by the same formula, so the count never steps back between the two.
        if (pm::reg::PM_TMR..pm::reg::PM_TMR + 4).contains(&at.off) {
            return Some(core.clock.pm_timer() >> (8 * (at.off - pm::reg::PM_TMR)) & floating(at.size));
        }
        if at.off >= EXTRA {
            return Some(bytes_le(at.size, |i| self.regs.get((at.off - EXTRA) as usize + i).copied().unwrap_or(0)));
        }
        Some(self.pm.read(at.off, at.size, core.clock.pm_count()))
    }

    fn io_write(&mut self, at: Io, v: u32, core: &mut Core) -> bool {
        let byte = |off: u16| off.checked_sub(at.off).filter(|&i| i < at.size as u16).map(|i| (v >> (8 * i)) as u8);
        if at.off >= EXTRA {
            for i in 0..at.size as u16 {
                if at.off + i < PM_IO_LEN {
                    self.write_extra(at.off + i, (v >> (8 * i)) as u8);
                }
            }
            if self.reg16(reg::GLB_CTL) & control::BIOS_RLS != 0 {
                self.set_reg16(reg::GLB_CTL, self.reg16(reg::GLB_CTL) & !control::BIOS_RLS);
                self.pm.raise_global_status();
            }
            if byte(reg::SMI_CMD).is_some() {
                self.set_reg16(reg::GLB_STS, self.reg16(reg::GLB_STS) | global::SOFTWARE_SMI);
            }
        } else {
            self.pm.write(at.off, at.size, v, core.clock.pm_count());
            if byte(pm::reg::PM1_CNT).is_some_and(|b| b & GBL_RLS != 0) {
                self.set_reg16(reg::GLB_STS, self.reg16(reg::GLB_STS) | global::BIOS);
            }
            core.power_off_requested |= self.pm.power_off_requested;
        }
        self.trap_write(at, core);
        self.drive_sci(core);
        self.drive_smi(core);
        true
    }

    fn ticks(&self) -> bool {
        true
    }

    fn tick(&mut self, _now: u64, core: &mut Core) {
        core.irq.sci = self.sci(core.clock.pm_count(), core);
        self.drive_smi(core);
    }

    fn power_button(&mut self, core: &mut Core) {
        self.pm.press_power_button();
        self.drive_sci(core);
        self.drive_smi(core);
    }

    fn config_written(&mut self, core: &mut Core) {
        self.route_sci(core);
    }

    fn loaded(&mut self, core: &mut Core) {
        self.route_sci(core);
    }

    fn pm_timer_port(&self, pci: &PciBus) -> Option<u16> {
        Some(self.base(pci)? + pm::reg::PM_TMR)
    }

    fn reset(&mut self, core: &mut Core) {
        *self = PowerManagement::new(self.function, self.isa_bridge);
        self.route_sci(core);
    }

    fn schema(&self) -> u64 {
        snapshot::mix(Pm::SCHEMA, &[snapshot::fnv(b"vt82c686 pm")])
    }

    fn save(&mut self, w: &mut Writer) {
        w.put(&self.pm);
        w.put(&self.regs);
        w.put(&self.smi_level);
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        r.get(&mut self.pm)?;
        r.get(&mut self.regs)?;
        r.get(&mut self.smi_level)
    }
}

const SIO_PORT: u16 = 0x3f0;
const SIO_FIRST: u8 = 0xe0;
const SIO_LEN: usize = 0x19;

/// The configuration registers of the built-in Super I/O. The ports they
/// describe are devices of their own that always answer at the standard addresses.
#[derive(Snap)]
pub(crate) struct SuperIo {
    #[snap(skip)]
    isa_bridge: usize,
    index: u8,
    regs: [u8; SIO_LEN],
}

impl SuperIo {
    pub fn new(isa_bridge: usize) -> SuperIo {
        let mut regs = [0; SIO_LEN];
        regs[0] = 0x3c;
        regs[2] = 0x03;
        SuperIo { isa_bridge, index: 0, regs }
    }

    fn selected(&self) -> Option<usize> {
        self.index.checked_sub(SIO_FIRST).map(usize::from).filter(|&i| i < SIO_LEN)
    }
}

impl Device for SuperIo {
    fn name(&self) -> &'static str {
        "VT82C686B Super I/O"
    }

    fn claims(&self, pci: &PciBus, c: &mut Claims) {
        let open = pci.cfg(self.isa_bridge).data[EXTENDED_FUNCTIONS] & SUPER_IO_CONFIG != 0;
        c.movable_ports(0, open.then_some(SIO_PORT), 2);
    }

    fn io_read8(&mut self, at: Io, _core: &mut Core) -> u8 {
        match at.off {
            0 => self.index,
            _ => self.selected().map_or(0xff, |i| self.regs[i]),
        }
    }

    fn io_write8(&mut self, at: Io, v: u8, _core: &mut Core) {
        match at.off {
            0 => self.index = v,
            _ => {
                if let Some(i) = self.selected().filter(|&i| i >= 2) {
                    self.regs[i] = v;
                }
            }
        }
    }

    fn reset(&mut self, _core: &mut Core) {
        *self = SuperIo::new(self.isa_bridge);
    }

    fn schema(&self) -> u64 {
        Self::SCHEMA
    }

    fn save(&mut self, w: &mut Writer) {
        w.put(self)
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        r.get(self)
    }
}

const MONITOR_LEN: u16 = 0x80;
const FAN_RPM: u32 = 3000;
/// 30 degrees Celsius on the sensor's curve.
const TEMPERATURE: u8 = 142;
/// The core voltage of 1.75 V, then 2.5, 3.3, 5 and 12 V.
const VOLTAGES: [u8; 5] = [142, 205, 202, 197, 195];

/// The hardware monitor's I/O space.
#[derive(Snap)]
pub(crate) struct Monitor {
    #[snap(skip)]
    function: usize,
    regs: [u8; MONITOR_LEN as usize],
}

impl Monitor {
    /// `function` is the power management function.
    pub fn new(function: usize) -> Monitor {
        let mut regs = [0; MONITOR_LEN as usize];
        for (reg, v) in [(0x17, 0x80), (0x3f, 0xa2), (0x40, 0x08), (0x47, 0x50), (0x4b, 0x15)] {
            regs[reg] = v;
        }
        Monitor { function, regs }
    }

    fn read(&self, reg: u16) -> u8 {
        match reg {
            0x1f..=0x21 => TEMPERATURE,
            0x22..=0x26 => VOLTAGES[(reg - 0x22) as usize],
            0x29 | 0x2a => (1_350_000 / (FAN_RPM << (self.regs[0x47] >> (4 + 2 * (reg - 0x29)) & 3))).min(255) as u8,
            0x00..=0x0f | 0x50.. => self.regs[0x40],
            _ => self.regs[reg as usize],
        }
    }
}

impl Device for Monitor {
    fn name(&self) -> &'static str {
        "VT82C686B hardware monitor"
    }

    fn claims(&self, pci: &PciBus, c: &mut Claims) {
        let cfg = pci.cfg(self.function);
        let base = cfg.read(pm_config::MONITOR_BASE, 2) as u16 & 0xff80;
        let on = cfg.data[pm_config::MONITOR_CONTROL] & 1 != 0 && base != 0;
        c.movable_ports(0, on.then_some(base), MONITOR_LEN);
    }

    fn io_read8(&mut self, at: Io, _core: &mut Core) -> u8 {
        self.read(at.off)
    }

    fn io_write8(&mut self, at: Io, v: u8, _core: &mut Core) {
        match at.off {
            0x40 if v & 0x80 != 0 => *self = Monitor::new(self.function),
            0x10..=0x3e | 0x40 | 0x43..=0x49 | 0x4b => self.regs[at.off as usize] = v,
            _ => {}
        }
    }

    fn reset(&mut self, _core: &mut Core) {
        *self = Monitor::new(self.function);
    }

    fn schema(&self) -> u64 {
        Self::SCHEMA
    }

    fn save(&mut self, w: &mut Writer) {
        w.put(self)
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        r.get(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interrupts::Interrupts;

    fn pm_with_core() -> (PowerManagement, Core) {
        let mut core = Core::new(1 << 20, vec![0; 0x2_0000], Interrupts::new(0), PciBus::new(wiring(0, |_, _| None)));
        let isa = core.pci.add(Bdf::new(0, 4, ISA), isa_bridge(), None);
        let f = core.pci.add(Bdf::new(0, 4, PM), power_management(), None);
        core.pci.cfg_mut(f).write(pm_config::INTERRUPT, 1, 9);
        (PowerManagement::new(f, isa), core)
    }

    fn write(p: &mut PowerManagement, core: &mut Core, off: u16, size: u8, v: u32) {
        assert!(p.io_write(Io { port: 0xe400 + off, off, region: 0, size }, v, core));
    }

    #[test]
    fn each_pirq_has_its_own_nibble() {
        let mut c = isa_bridge();
        c.set32(0x54, 0xb0_a5_90_00);
        let route = wiring(0, |_, _| None).route;
        assert_eq!([0, 1, 2, 3].map(|p| route(&c, p)), [Some(9), Some(5), Some(10), Some(11)]);
        assert_eq!([0, 1, 2, 3].map(|p| route(&isa_bridge(), p)), [None; 4]);
    }

    #[test]
    fn a_software_smi_waits_until_the_last_one_has_ended() {
        let (mut p, mut core) = pm_with_core();
        write(&mut p, &mut core, reg::GLB_EN, 2, global::SOFTWARE_SMI as u32);
        write(&mut p, &mut core, reg::GLB_CTL, 1, (control::SMI_EN | control::SMI_LOCK) as u32);
        write(&mut p, &mut core, reg::SMI_CMD, 1, 0xa1);
        assert!(std::mem::take(&mut core.smi));
        write(&mut p, &mut core, reg::GLB_STS, 2, global::SOFTWARE_SMI as u32);
        write(&mut p, &mut core, reg::SMI_CMD, 1, 0xa2);
        assert!(!core.smi, "the last SMI is still active");
        write(&mut p, &mut core, reg::SMI_ACTIVE, 1, 1);
        assert!(std::mem::take(&mut core.smi));
        write(&mut p, &mut core, reg::GLB_STS, 2, global::SOFTWARE_SMI as u32);
        write(&mut p, &mut core, reg::SMI_ACTIVE, 1, 1);
        assert!(!core.smi);
    }

    #[test]
    fn the_power_button_reaches_the_bios_before_acpi_and_the_os_after() {
        let (mut p, mut core) = pm_with_core();
        write(&mut p, &mut core, reg::GLB_CTL, 1, control::SMI_EN as u32);
        write(&mut p, &mut core, pm::reg::PM1_EN, 2, pm1::PWRBTN as u32);
        p.power_button(&mut core);
        assert!(std::mem::take(&mut core.smi) && !core.irq.sci);
        write(&mut p, &mut core, pm::reg::PM1_STS, 2, pm1::PWRBTN as u32);
        write(&mut p, &mut core, pm::reg::PM1_CNT, 2, pm1::SCI_EN as u32);
        p.power_button(&mut core);
        assert!(!core.smi && core.irq.sci);
    }

    #[test]
    fn suspend_to_disk_is_soft_off() {
        let (mut p, mut core) = pm_with_core();
        write(&mut p, &mut core, pm::reg::PM1_CNT, 2, (SOFT_OFF << pm1::SLP_TYP_SHIFT | pm1::SLP_EN) as u32);
        assert!(core.power_off_requested);
    }

    #[test]
    fn a_trapped_sleep_request_raises_an_smi() {
        let (mut p, mut core) = pm_with_core();
        core.pci.cfg_mut(p.isa_bridge).write(PCS0_PORT, 2, 0xe405);
        write(&mut p, &mut core, reg::GLB_EN, 2, global::PCS0 as u32);
        write(&mut p, &mut core, reg::GLB_CTL, 1, control::SMI_EN as u32);
        let sleep = (7 << pm1::SLP_TYP_SHIFT | pm1::SLP_EN) as u32;
        write(&mut p, &mut core, pm::reg::PM1_CNT, 2, sleep);
        assert!(!core.smi);
        core.pci.cfg_mut(p.isa_bridge).write(PCS_CONTROL, 1, PCS0_ON as u32);
        write(&mut p, &mut core, pm::reg::PM1_CNT, 2, sleep);
        assert!(core.smi && !core.power_off_requested);
        assert_eq!(p.reg16(reg::GLB_STS), global::PCS0);
    }

    #[test]
    fn a_fans_count_follows_its_divisor() {
        let mut m = Monitor::new(0);
        assert_eq!((m.read(0x29), m.read(0x2a)), (225, 225));
        m.regs[0x47] = 0x90;
        assert_eq!((m.read(0x29), m.read(0x2a)), (225, 112));
    }
}
