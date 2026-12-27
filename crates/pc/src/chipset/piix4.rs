//! The Intel 82371EB (PIIX4E) south bridge under a real BIOS: the ISA
//! bridge, IDE and USB functions, and the power management function with its
//! SMIs and its SMBus host controller. Register offsets follow its datasheet
//! (290562). The virtual boards have a simpler one, in `piix` and `pm`.
//!
//! When an SMI is raised and how EOS holds the next one back follows 86Box's
//! acpi.c and intel_piix.c, by Sarah Walker, Miran Grca and the 86Box authors.

use snapshot::{Reader, Result, Snap, Writer};

use crate::chipset::isa;
use crate::core::Core;
use crate::device::{Claims, Device, Io, bytes_le, floating};
use crate::pci::{self, BarKind, Bdf, ConfigSpace};
use crate::pci_bus::{Inputs, PciBus, Wiring};
use crate::pm::{self, Pm};
use crate::smbus::{self, Chip, Chips, Transaction, protocol};
use crate::usb_host::UsbHost;

pub(crate) const ISA: u8 = 0;
pub(crate) const IDE: u8 = 1;
pub(crate) const USB: u8 = 2;
pub(crate) const PM: u8 = 3;

/// How the PIIX4 routes PCI interrupts, with its ISA bridge at index `router`.
pub(crate) fn wiring(router: usize, pirq: fn(Bdf, u8) -> Option<usize>) -> Wiring {
    fn route(router: &ConfigSpace, pirq: usize) -> Option<u8> {
        pci::pirq_route(router.data[pci::PIRQRC + pirq])
    }
    Wiring { pirq, router, route, inputs: Inputs::Own }
}

/// The ISA bridge, 8086:7110.
pub(crate) fn isa_bridge() -> ConfigSpace {
    let mut c = ConfigSpace::new(0x8086, 0x7110, 0x06_01_00, 0x02, 0x80);
    c.set16(0x04, 0x0007);
    c.lock(0x04, 2);
    c.set16(0x06, 0x0280);
    c.data[0x4c] = 0x4d;
    c.set16(0x4e, 0x0003);
    c.data[pci::PIRQRC..pci::PIRQRC + 4].fill(0x80);
    c.data[0x69] = 0x02;
    c.set16(0x76, 0x0c0c);
    c.data[0xcb] = 0x21;
    c
}

/// The IDE controller, 8086:7111.
pub(crate) fn ide() -> ConfigSpace {
    let mut c = ConfigSpace::new(0x8086, 0x7111, 0x01_01_80, 0x01, 0x00);
    c.set16(0x06, 0x0280);
    c.add_bar(4, BarKind::Io, 16);
    c
}

/// The USB controller, 8086:7112.
pub(crate) fn usb() -> ConfigSpace {
    let mut c = pci::piix3_uhci();
    c.set16(0x02, 0x7112);
    c.set16(0x06, 0x0280);
    UsbHost::add_legacy_support(&mut c);
    c
}

/// The power management function, 8086:7113.
pub(crate) fn power_management() -> ConfigSpace {
    let mut c = pm::config_space();
    c.data[0x08] = 0x02;
    c.lock(pci::INTERRUPT_PIN, 1);
    c.data[pci::INTERRUPT_PIN] = 0;
    c.set32(pm::DEVACTB, 0);
    c
}

/// A PCI function with its configuration after a reset.
pub(crate) type ResetConfig = (usize, fn() -> ConfigSpace);

/// The ISA bridge and the PC/AT ports behind it.
pub(crate) struct IsaBridge {
    /// The functions a platform reset takes back to their defaults.
    reset: Vec<ResetConfig>,
}

impl IsaBridge {
    pub fn new(reset: Vec<ResetConfig>) -> IsaBridge {
        IsaBridge { reset }
    }
}

impl Device for IsaBridge {
    fn name(&self) -> &'static str {
        "PIIX4 ISA bridge"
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

    fn reset(&mut self, core: &mut Core) {
        for &(f, config) in &self.reset {
            *core.pci.cfg_mut(f) = config();
        }
        core.irq.pci_changed = true;
    }
}

const PM_REGION: u8 = 0;
const APM_REGION: u8 = 1;
const MONITOR_REGION: u8 = 2;
/// PM I/O registers from here on are not in `Pm`.
const EXTRA: u16 = 0x0c;
const GLBSTS: u16 = 0x18;
const DEVSTS: u16 = 0x1c;
const GLBEN: u16 = 0x20;
const GLBCTL: u16 = 0x28;
const DEVCTL: u16 = 0x2c;
const GPIREG: u16 = 0x30;

/// GLBSTS and GLBEN bits.
mod global {
    /// The OS released the global lock.
    pub const BIOS: u32 = 1 << 0;
    pub const BIOS_EN: u32 = 1 << 1;
    pub const LEGACY_USB_STS: u32 = 1 << 1;
    pub const DEV_STS: u32 = 1 << 4;
    pub const APM_STS: u32 = 1 << 5;
}

/// GLBCTL bits.
mod control {
    pub const SMI_EN: u32 = 1 << 0;
    /// Tells the OS that the firmware released the global lock.
    pub const BIOS_RLS: u32 = 1 << 1;
    /// End of SMI: the chip clears it with each SMI. When software sets it, whatever is still pending raises the next.
    pub const EOS: u32 = 1 << 16;
}

/// DEVACTB: a write to the APM control port raises an SMI.
const APMC_EN: u32 = 1 << 25;
/// PCI configuration: the I/O range of device monitor 13, with the address
/// bits it ignores in 19:16.
const DEVRESG: usize = 0x70;
const IO_EN_DEV13: u32 = 1 << 20;
/// DEVCTL and DEVSTS: device monitor 13 raises an SMI, and did.
const TRP_EN_DEV13: u32 = 1 << 25;
const TRP_STS_DEV13: u32 = 1 << 29;

/// The ports that device monitor 13 watches.
fn monitored(cfg: &ConfigSpace) -> Option<(u16, u16)> {
    let v = cfg.read(DEVRESG, 4);
    let ignored = (v >> 16) as u16 & 0xf;
    (v & IO_EN_DEV13 != 0 && (ignored + 1).is_power_of_two()).then_some((v as u16 & !ignored, ignored + 1))
}

/// A reserved SLP_TYP value that ASUS's ACPI tables use for S4 and S5.
const RESERVED_SOFF: u16 = 7;
/// PM1_CNT: the OS releases the global lock.
const GBL_RLS: u8 = 1 << 2;

/// Status registers whose bits software clears by writing ones: GPSTS, GLBSTS and DEVSTS.
fn write_one_to_clear(off: u16) -> bool {
    matches!(off, 0x0c..=0x0d | 0x18..=0x19 | 0x1c..=0x1f)
}

/// `PCSLOP_SMM_TRACE` logs what raises SMIs.
fn trace() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("PCSLOP_SMM_TRACE").is_some_and(|v| !v.is_empty()))
}

/// The power management I/O space, and the APM ports.
pub(crate) struct PowerManagement {
    function: usize,
    pm: Pm,
    regs: [u8; (pm::IO_LEN - EXTRA) as usize],
    apm: [u8; 2],
}

impl PowerManagement {
    pub fn new(function: usize) -> PowerManagement {
        let mut regs = [0; (pm::IO_LEN - EXTRA) as usize];
        regs[(GPIREG - EXTRA) as usize..][..3].fill(0xff);
        PowerManagement { function, pm: Pm::with_soft_off(&[pm::SLP_TYP_SOFF, RESERVED_SOFF]), regs, apm: [0; 2] }
    }

    fn reg32(&self, off: u16) -> u32 {
        let at = (off - EXTRA) as usize;
        u32::from_le_bytes(self.regs[at..at + 4].try_into().unwrap())
    }

    fn set_reg32(&mut self, off: u16, v: u32) {
        let at = (off - EXTRA) as usize;
        self.regs[at..at + 4].copy_from_slice(&v.to_le_bytes());
    }

    fn write_extra(&mut self, off: u16, v: u8) {
        match off {
            _ if write_one_to_clear(off) => self.regs[(off - EXTRA) as usize] &= !v,
            GPIREG..=0x33 => {}
            _ => self.regs[(off - EXTRA) as usize] = v,
        }
    }

    fn pending_smi(&self) -> bool {
        let status = self.reg32(GLBSTS);
        let lock = status & global::BIOS != 0 && self.reg32(GLBEN) & global::BIOS_EN != 0;
        lock || status & (global::LEGACY_USB_STS | global::DEV_STS | global::APM_STS) != 0
    }

    fn raise_smi(&mut self, core: &mut Core) {
        let ctl = self.reg32(GLBCTL);
        if ctl & control::SMI_EN != 0 {
            self.set_reg32(GLBCTL, ctl & !control::EOS);
            core.smi = true;
            if trace() {
                eprintln!("smm: SMI, status {:08x}, apm {:02x}", self.reg32(GLBSTS), self.apm[0]);
            }
        }
    }

    /// Raises an SMI for what is still pending, once software has ended the last one.
    fn drive_smi(&mut self, core: &mut Core) {
        if self.reg32(GLBCTL) & control::EOS != 0 && self.pending_smi() {
            self.raise_smi(core);
        }
    }

    fn set_status(&mut self, bit: u32) {
        self.set_reg32(GLBSTS, self.reg32(GLBSTS) | bit);
    }

    /// These bits follow the USB controller's request and the device status; software cannot clear them.
    fn follow_sources(&mut self, core: &Core) {
        let mut status = self.reg32(GLBSTS) & !(global::LEGACY_USB_STS | global::DEV_STS);
        if core.usb_smi != 0 {
            status |= global::LEGACY_USB_STS;
        }
        if self.reg32(DEVSTS) != 0 {
            status |= global::DEV_STS;
        }
        self.set_reg32(GLBSTS, status);
    }

    /// An access to the monitored ports. ABIT's ACPI tables put PM1_CNT there,
    /// and the SMI handler carries the access out from the CPU's saved EAX.
    fn trap(&mut self, core: &mut Core) {
        if self.reg32(DEVCTL) & TRP_EN_DEV13 != 0 {
            self.set_reg32(DEVSTS, self.reg32(DEVSTS) | TRP_STS_DEV13);
            self.follow_sources(core);
            self.raise_smi(core);
        }
    }

    /// Power management events reach the SCI only once an ACPI OS took over;
    /// before that the firmware polls them.
    fn sci(&mut self, count: u64) -> bool {
        self.pm.sci(count) && self.pm.acpi_mode()
    }

    fn drive_sci(&mut self, core: &mut Core) {
        core.irq.sci = self.sci(core.clock.pm_count());
        core.irq.pci_changed = true;
    }
}

impl Device for PowerManagement {
    fn name(&self) -> &'static str {
        "PIIX4 power management"
    }

    fn claims(&self, pci: &PciBus, c: &mut Claims) {
        c.ports(APM_REGION, pm::PORT_APM_CNT..pm::PORT_APM_STS + 1);
        c.movable_ports(PM_REGION, pm::io_base(pci.cfg(self.function)), pm::IO_LEN);
        if let Some((base, len)) = monitored(pci.cfg(self.function)) {
            c.movable_ports(MONITOR_REGION, Some(base), len);
        }
    }

    fn io_read(&mut self, at: Io, core: &mut Core) -> Option<u32> {
        match at.region {
            // Translated code reads the timer by the same formula, so the count never steps back between the two.
            PM_REGION if (pm::reg::PM_TMR..pm::reg::PM_TMR + 4).contains(&at.off) => {
                Some(core.clock.pm_timer() >> (8 * (at.off - pm::reg::PM_TMR)) & floating(at.size))
            }
            PM_REGION if at.off >= EXTRA => {
                self.follow_sources(core);
                Some(bytes_le(at.size, |i| self.regs.get((at.off - EXTRA) as usize + i).copied().unwrap_or(0)))
            }
            PM_REGION => Some(self.pm.read(at.off, at.size, core.clock.pm_count())),
            MONITOR_REGION => {
                self.trap(core);
                Some(floating(at.size))
            }
            _ => None,
        }
    }

    fn io_write(&mut self, at: Io, v: u32, core: &mut Core) -> bool {
        if at.region == MONITOR_REGION {
            self.trap(core);
            return true;
        }
        if at.region != PM_REGION {
            return false;
        }
        let byte = |off: u16| off.checked_sub(at.off).filter(|&i| i < at.size as u16).map(|i| (v >> (8 * i)) as u8);
        if at.off >= EXTRA {
            for i in 0..at.size as u16 {
                self.write_extra(at.off + i, (v >> (8 * i)) as u8);
            }
            if byte(GLBCTL).is_some_and(|b| b as u32 & control::BIOS_RLS != 0) {
                self.set_reg32(GLBCTL, self.reg32(GLBCTL) & !control::BIOS_RLS);
                self.pm.raise_global_status();
                self.drive_sci(core);
            }
        } else {
            self.pm.write(at.off, at.size, v, core.clock.pm_count());
            if byte(pm::reg::PM1_CNT).is_some_and(|b| b & GBL_RLS != 0) {
                self.set_status(global::BIOS);
                if self.reg32(GLBEN) & global::BIOS_EN != 0 {
                    self.raise_smi(core);
                }
            }
            core.power_off_requested |= self.pm.power_off_requested;
            self.drive_sci(core);
        }
        self.follow_sources(core);
        self.drive_smi(core);
        true
    }

    fn io_read8(&mut self, at: Io, _core: &mut Core) -> u8 {
        self.apm[at.off as usize]
    }

    fn io_write8(&mut self, at: Io, v: u8, core: &mut Core) {
        self.apm[at.off as usize] = v;
        if at.port == pm::PORT_APM_CNT && core.pci.cfg(self.function).read(pm::DEVACTB, 4) & APMC_EN != 0 {
            self.set_status(global::APM_STS);
            self.raise_smi(core);
        }
    }

    fn ticks(&self) -> bool {
        true
    }

    fn tick(&mut self, _now: u64, core: &mut Core) {
        core.irq.sci = self.sci(core.clock.pm_count());
        self.follow_sources(core);
        if core.usb_smi != 0 && !core.in_smm() {
            self.drive_smi(core);
        }
    }

    fn power_button(&mut self, core: &mut Core) {
        self.pm.press_power_button();
        self.drive_sci(core);
    }

    fn pm_timer_port(&self, pci: &PciBus) -> Option<u16> {
        Some(pm::io_base(pci.cfg(self.function))? + pm::reg::PM_TMR)
    }

    fn reset(&mut self, _core: &mut Core) {
        *self = PowerManagement::new(self.function);
    }

    fn schema(&self) -> u64 {
        snapshot::mix(Pm::SCHEMA, &[snapshot::fnv(b"piix4 pm")])
    }

    fn save(&mut self, w: &mut Writer) {
        w.put(&self.pm);
        w.put(&self.regs);
        w.put(&self.apm);
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        r.get(&mut self.pm)?;
        r.get(&mut self.regs)?;
        r.get(&mut self.apm)
    }
}

mod host {
    pub const STS: u16 = 0;
    pub const CNT: u16 = 2;
    pub const CMD: usize = 3;
    pub const ADDR: usize = 4;
    pub const D0: usize = 5;
    pub const D1: usize = 6;
    pub const BLOCK: u16 = 7;
    pub const INTR: u8 = 1 << 1;
    pub const DEV_ERR: u8 = 1 << 2;
    pub const START: u8 = 1 << 6;
}

const BLOCK_LEN: usize = 32;

/// The SMBus host controller (datasheet chapter 7.3), which transfers blocks
/// through a buffer of its own.
pub(crate) struct Smbus {
    function: usize,
    regs: [u8; pm::SMBUS_LEN as usize],
    buffer: [u8; BLOCK_LEN],
    next: u8,
    chips: Chips,
}

impl Smbus {
    /// `function` is the power management function.
    pub fn new(function: usize, chips: Vec<(u8, Box<dyn Chip>)>) -> Smbus {
        Smbus { function, regs: [0; pm::SMBUS_LEN as usize], buffer: [0; BLOCK_LEN], next: 0, chips: Chips(chips) }
    }

    fn buffer_byte(&mut self) -> &mut u8 {
        let at = self.next as usize % BLOCK_LEN;
        self.next = self.next.wrapping_add(1);
        &mut self.buffer[at]
    }

    fn read_register(&mut self, off: u16) -> u8 {
        match off {
            host::CNT => self.next = 0,
            host::BLOCK => return *self.buffer_byte(),
            _ => {}
        }
        self.regs[off as usize]
    }

    fn write_register(&mut self, off: u16, v: u8) {
        match off {
            host::STS => self.regs[0] &= !v,
            host::CNT => {
                self.regs[2] = v & 0x1f;
                if v & host::START != 0 {
                    self.start((v >> 2) & 7);
                }
            }
            host::BLOCK => *self.buffer_byte() = v,
            _ => self.regs[off as usize] = v,
        }
    }

    fn start(&mut self, protocol: u8) {
        let (addr, cmd) = (self.regs[host::ADDR], self.regs[host::CMD]);
        let t = Transaction { protocol, addr: addr >> 1, read: addr & 1 != 0, cmd };
        let done = if protocol == protocol::BLOCK {
            self.transfer_block(t)
        } else {
            let mut data = [self.regs[host::D0], self.regs[host::D1]];
            let done = self.chips.transact(t, &mut data);
            [self.regs[host::D0], self.regs[host::D1]] = data;
            done
        };
        self.regs[0] |= if done { host::INTR } else { host::DEV_ERR };
        if smbus::trace() {
            let answer = if done { format!("{:02x} {:02x}", self.regs[host::D0], self.regs[host::D1]) } else { "no answer".into() };
            eprintln!("smbus: {:02x} {} [{cmd:02x}] protocol {protocol} {answer}", t.addr, if t.read { "read" } else { "write" });
        }
    }

    fn transfer_block(&mut self, t: Transaction) -> bool {
        let Some(at) = self.chips.find(t.addr) else { return false };
        let chip = self.chips.chip(at);
        let Some(own_len) = chip.block_len() else { return false };
        let len = if t.read { own_len } else { self.regs[host::D0] };
        for (i, b) in self.buffer.iter_mut().enumerate().take(len as usize) {
            let reg = t.cmd.wrapping_add(i as u8);
            if t.read { *b = chip.read(reg) } else { chip.write(reg, *b) }
        }
        self.regs[host::D0] = len;
        self.next = 0;
        if smbus::trace() {
            eprintln!("smbus: block {:02x?}", &self.buffer[..(len as usize).min(BLOCK_LEN)]);
        }
        true
    }
}

impl Device for Smbus {
    fn name(&self) -> &'static str {
        "PIIX4 SMBus"
    }

    fn claims(&self, pci: &PciBus, c: &mut Claims) {
        c.movable_ports(0, pm::smbus_base(pci.cfg(self.function)), pm::SMBUS_LEN);
    }

    fn io_read8(&mut self, at: Io, _core: &mut Core) -> u8 {
        self.read_register(at.off)
    }

    fn io_write8(&mut self, at: Io, v: u8, core: &mut Core) {
        self.write_register(at.off, v);
        core.power_off_requested |= self.chips.power_off();
        core.reset_requested |= self.chips.reset_board();
    }

    fn reset(&mut self, _core: &mut Core) {
        self.regs = [0; pm::SMBUS_LEN as usize];
        self.next = 0;
        self.chips.reset();
    }

    fn nonvolatile(&self) -> Option<(&'static str, Vec<u8>)> {
        self.chips.standby()
    }

    fn restore_nonvolatile(&mut self, data: &[u8]) {
        self.chips.restore_standby(data);
    }

    fn schema(&self) -> u64 {
        snapshot::fnv(b"piix4 smbus")
    }

    fn save(&mut self, w: &mut Writer) {
        w.put(&self.regs);
        w.put(&self.buffer);
        w.put(&self.next);
        self.chips.save(w);
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        r.get(&mut self.regs)?;
        r.get(&mut self.buffer)?;
        r.get(&mut self.next)?;
        self.chips.load(r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interrupts::Interrupts;
    use crate::smbus::Registers;

    struct Block([u8; 4]);

    impl Chip for Block {
        fn read(&mut self, reg: u8) -> u8 {
            self.0[reg as usize]
        }

        fn write(&mut self, reg: u8, v: u8) {
            self.0[reg as usize] = v;
        }

        fn block_len(&self) -> Option<u8> {
            Some(4)
        }
    }

    fn start(s: &mut Smbus, addr: u8, read: bool, protocol: u8) -> u8 {
        s.write_register(host::STS, 0xff);
        s.write_register(host::ADDR as u16, addr << 1 | read as u8);
        s.write_register(host::CNT, host::START | protocol << 2);
        s.read_register(host::STS)
    }

    #[test]
    fn a_block_goes_through_the_buffer_from_its_start() {
        let mut s = Smbus::new(0, vec![(0x69, Box::new(Block([1, 2, 3, 4])))]);
        assert_eq!(start(&mut s, 0x69, true, protocol::BLOCK), host::INTR);
        assert_eq!(s.regs[host::D0], 4);
        assert_eq!([(); 4].map(|()| s.read_register(host::BLOCK)), [1, 2, 3, 4]);
        s.read_register(host::CNT);
        s.write_register(host::BLOCK, 9);
        s.write_register(host::D0 as u16, 1);
        start(&mut s, 0x69, false, protocol::BLOCK);
        assert_eq!(s.chips.chip(0).read(0), 9);
        assert_eq!(start(&mut s, 0x50, true, protocol::BYTE_DATA), host::DEV_ERR);
    }

    #[test]
    fn only_chips_with_blocks_answer_a_block_read() {
        let mut s = Smbus::new(0, vec![(0x2d, Box::new(Registers([0; 256])))]);
        assert_eq!(start(&mut s, 0x2d, true, protocol::BLOCK), host::DEV_ERR);
        assert_eq!(start(&mut s, 0x2d, true, protocol::QUICK), host::INTR);
    }

    fn pm_with_core() -> (PowerManagement, Core) {
        let mut core = Core::new(1 << 20, vec![0; 0x2_0000], Interrupts::new(0), PciBus::new(wiring(0, |_, _| None)));
        let f = core.pci.add(Bdf::new(0, 4, PM), power_management(), None);
        core.pci.cfg_mut(f).set32(pm::DEVACTB, APMC_EN);
        (PowerManagement::new(f), core)
    }

    fn write(p: &mut PowerManagement, core: &mut Core, off: u16, v: u32) {
        assert!(p.io_write(Io { port: 0xe400 + off, off, region: PM_REGION, size: 4 }, v, core));
    }

    fn apm(p: &mut PowerManagement, core: &mut Core, v: u8) {
        p.io_write8(Io { port: pm::PORT_APM_CNT, off: 0, region: APM_REGION, size: 1 }, v, core);
    }

    #[test]
    fn an_apm_write_raises_an_smi_at_once_and_again_if_software_ends_it_unhandled() {
        let (mut p, mut core) = pm_with_core();
        write(&mut p, &mut core, GLBCTL, control::SMI_EN);
        apm(&mut p, &mut core, 0xa1);
        assert!(std::mem::take(&mut core.smi), "ASUS's BIOS moves SMBASE with an SMI before it ever sets EOS");
        write(&mut p, &mut core, GLBCTL, control::SMI_EN | control::EOS);
        assert!(std::mem::take(&mut core.smi), "the status is still set");
        assert_eq!(p.reg32(GLBCTL) & control::EOS, 0);
        write(&mut p, &mut core, GLBSTS, global::APM_STS);
        write(&mut p, &mut core, GLBCTL, control::SMI_EN | control::EOS);
        assert!(!core.smi);
    }

    #[test]
    fn an_access_to_the_monitored_ports_raises_an_smi() {
        let (mut p, mut core) = pm_with_core();
        core.pci.cfg_mut(p.function).set32(DEVRESG, 0x0011_4040);
        assert_eq!(monitored(core.pci.cfg(p.function)), Some((0x4040, 2)));
        let port = Io { port: 0x4040, off: 0, region: MONITOR_REGION, size: 2 };
        write(&mut p, &mut core, GLBCTL, control::SMI_EN | control::EOS);
        assert_eq!(p.io_read(port, &mut core), Some(0xffff));
        assert!(!core.smi, "the trap is off");
        write(&mut p, &mut core, DEVCTL, TRP_EN_DEV13);
        assert_eq!(p.io_read(port, &mut core), Some(0xffff));
        assert!(std::mem::take(&mut core.smi));
        assert_ne!(p.reg32(GLBSTS) & global::DEV_STS, 0);
        write(&mut p, &mut core, DEVSTS, TRP_STS_DEV13);
        write(&mut p, &mut core, GLBCTL, control::SMI_EN | control::EOS);
        assert!(!core.smi);
        assert!(p.io_write(port, 0x2000, &mut core));
        assert!(core.smi);
    }

    #[test]
    fn asus_s5_type_turns_the_machine_off() {
        let (mut p, mut core) = pm_with_core();
        write(&mut p, &mut core, pm::reg::PM1_CNT, 6 << 10 | 1 << 13);
        assert!(!p.pm.power_off_requested);
        write(&mut p, &mut core, pm::reg::PM1_CNT, 7 << 10 | 1 << 13);
        assert!(p.pm.power_off_requested);
    }

    #[test]
    fn a_usb_request_waits_for_the_end_of_the_last_smi() {
        let (mut p, mut core) = pm_with_core();
        write(&mut p, &mut core, GLBCTL, control::SMI_EN);
        core.usb_smi = 1;
        p.tick(0, &mut core);
        assert!(!core.smi);
        write(&mut p, &mut core, GLBCTL, control::SMI_EN | control::EOS);
        assert!(core.smi);
    }

    #[test]
    fn releasing_the_global_lock_tells_the_other_side() {
        let (mut p, mut core) = pm_with_core();
        write(&mut p, &mut core, GLBEN, global::BIOS_EN);
        write(&mut p, &mut core, GLBCTL, control::SMI_EN | control::EOS);
        write(&mut p, &mut core, pm::reg::PM1_CNT, GBL_RLS as u32);
        assert!(core.smi);
        write(&mut p, &mut core, GLBCTL, control::BIOS_RLS);
        assert_ne!(p.pm.read(pm::reg::PM1_STS, 2, 0) as u16 & pm::pm1::GBL, 0);
        assert_eq!(p.reg32(GLBCTL) & control::BIOS_RLS, 0);
    }
}
