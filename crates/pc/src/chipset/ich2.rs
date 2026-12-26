//! The Intel 82801BA I/O controller hub (ICH2): the LPC bridge with its
//! power management, the hub interface to PCI bridge, IDE, two UHCI
//! controllers and the SMBus controller. Register offsets follow its
//! datasheet (290687).

use snapshot::{Error, Reader, Result, Snap, Writer};

use crate::chipset::isa;
use crate::core::Core;
use crate::device::{Claims, Device, Io, bytes_le, floating};
use crate::pci::{self, BarKind, Bdf, ConfigSpace};
use crate::pci_bus::{PciBus, Wiring};
use crate::pm::{self, Pm};
use crate::usb_host::UsbHost;

/// The PCI device number of all functions but the hub interface bridge.
pub(crate) const DEVICE: u8 = 0x1f;
pub(crate) const HUB_BRIDGE_DEVICE: u8 = 0x1e;

const PMBASE: usize = 0x40;
const ACPI_CNTL: usize = 0x44;
/// ACPI_CNTL: ACPI_EN, PMBASE decodes.
const ACPI_EN: u8 = 1 << 4;
/// The interrupt the SCI goes to, by ACPI_CNTL bits 2:0. Above 15 it is an I/O APIC input.
fn sci_irq(acpi_cntl: u8) -> u8 {
    match acpi_cntl & 7 {
        n @ 0..=2 => 9 + n,
        n @ 4..=7 => 20 + n - 4,
        _ => pm::SCI_IRQ,
    }
}

const GPIOBASE: usize = 0x58;
const PIRQA_ROUT: usize = 0x60;
const PIRQE_ROUT: usize = 0x68;
const FUNC_DIS: usize = 0xf2;

/// How the ICH2 routes PCI interrupts, with its LPC bridge at index `router`.
pub(crate) fn wiring(router: usize, pirq: fn(Bdf, u8) -> Option<usize>) -> Wiring {
    fn route(router: &ConfigSpace, pirq: usize) -> Option<u8> {
        let reg = if pirq < 4 { PIRQA_ROUT + pirq } else { PIRQE_ROUT + pirq - 4 };
        pci::pirq_route(router.data[reg])
    }
    Wiring { pirq, router, route }
}

/// The PIRQ line of the ICH2's own functions: each INTx has the line of its
/// letter, but USB controller 2 is on PIRQH.
pub(crate) fn own_pirq(func: u8, pin: u8) -> usize {
    if func == USB2 { 7 } else { (pin as usize - 1) & 3 }
}

pub(crate) const LPC: u8 = 0;
pub(crate) const IDE: u8 = 1;
pub(crate) const USB1: u8 = 2;
pub(crate) const SMBUS: u8 = 3;
pub(crate) const USB2: u8 = 4;
pub(crate) const AC97: u8 = 5;
const LAST_FUNCTION: u8 = 6;

/// The LPC bridge, 8086:2440.
pub(crate) fn lpc() -> ConfigSpace {
    let mut c = ConfigSpace::new(0x8086, 0x2440, 0x06_01_00, 0x05, 0x80);
    c.set16(0x04, 0x000f);
    c.set16(0x06, 0x0280);
    c.lock(0x04, 2);
    c.set32(PMBASE, 1);
    c.set_mask32(PMBASE, 0x0000_ff80);
    c.set32(GPIOBASE, 1);
    c.set_mask32(GPIOBASE, 0x0000_ffc0);
    c.data[PIRQA_ROUT..PIRQA_ROUT + 4].fill(0x80);
    c.data[PIRQE_ROUT..PIRQE_ROUT + 4].fill(0x80);
    c.data[0x64] = 0x10;
    c.set32(0xd4, 0x0000_0f00);
    c.data[0xe3] = 0xff;
    c.set32(0xe8, 0x0011_2233);
    c.set16(0xee, 0x5678);
    c.data[0xf0] = 0x0f;
    c
}

/// The hub interface to PCI bridge, 8086:244E.
pub(crate) fn hub_bridge() -> ConfigSpace {
    let mut c = pci::i440bx_agp_bridge();
    c.set16(0x02, 0x244e);
    c.data[0x08] = 0x05;
    c.data[0x06] = 0x80;
    c.set16(0x1e, 0x0280);
    c
}

fn function(device: u16, class: u32, io_bar_size: u32, pin: u8) -> ConfigSpace {
    let mut c = ConfigSpace::new(0x8086, device, class, 0x05, 0x00);
    c.set16(0x06, 0x0280);
    c.add_bar(4, BarKind::Io, io_bar_size);
    c.data[pci::INTERRUPT_PIN] = pin;
    c
}

/// The IDE controller, 8086:244B.
pub(crate) fn ide() -> ConfigSpace {
    function(0x244b, 0x01_01_80, 16, 0)
}

fn uhci(device: u16, pin: u8) -> ConfigSpace {
    let mut c = function(device, 0x0c_03_00, 32, pin);
    c.data[0x60] = 0x10;
    UsbHost::add_legacy_support(&mut c);
    c
}

/// USB controller 1, 8086:2442.
pub(crate) fn usb1() -> ConfigSpace {
    uhci(0x2442, 4)
}

/// USB controller 2, 8086:2444.
pub(crate) fn usb2() -> ConfigSpace {
    uhci(0x2444, 3)
}

/// The SMBus controller, 8086:2443.
pub(crate) fn smbus() -> ConfigSpace {
    let mut c = function(0x2443, 0x0c_05_00, 16, 2);
    c.writable[0x04] = 0x01;
    c.writable[0x05] = 0;
    c
}

/// Where the parts of an ICH2 are on the PCI bus, with their configuration after a reset.
pub(crate) type ResetConfig = (usize, fn() -> ConfigSpace);

/// The LPC bridge and the PC/AT ports behind it.
pub(crate) struct Lpc {
    function: usize,
    /// The hub's functions, which a platform reset takes back to their defaults.
    reset: Vec<ResetConfig>,
}

impl Lpc {
    pub fn new(function: usize, reset: Vec<ResetConfig>) -> Lpc {
        Lpc { function, reset }
    }

    fn follow_registers(&self, core: &mut Core) {
        let disabled = core.pci.cfg(self.function).read(FUNC_DIS, 2);
        core.irq.sci_irq = sci_irq(core.pci.cfg(self.function).data[ACPI_CNTL]);
        core.irq.pci_changed = true;
        for func in IDE..=LAST_FUNCTION {
            core.pci.set_hidden(Bdf::new(0, DEVICE, func), disabled & 1 << func != 0);
        }
    }
}

impl Device for Lpc {
    fn name(&self) -> &'static str {
        "ICH2 LPC bridge"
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
        self.follow_registers(core);
    }

    fn reset(&mut self, core: &mut Core) {
        for &(f, config) in &self.reset {
            *core.pci.cfg_mut(f) = config();
        }
        self.follow_registers(core);
    }

    fn loaded(&mut self, core: &mut Core) {
        self.follow_registers(core);
    }
}

const PM_IO_LEN: u16 = 128;
const PM_REGION: u8 = 0;
const APM_REGION: u8 = 1;
/// PM I/O registers from here on are not in `Pm`.
const EXTRA: u16 = 0x0c;
const SMI_EN: u16 = 0x30;
const SMI_STS: u16 = 0x34;
/// SMI_EN: global SMI enable.
const GBL_SMI_EN: u32 = 1 << 0;
/// SMI_EN and SMI_STS: a USB controller asks for one.
const LEGACY_USB: u32 = 1 << 3;
/// SMI_EN and SMI_STS: entering a sleep state raises an SMI instead.
const ON_SLEEP: u32 = 1 << 4;
/// SMI_EN and SMI_STS: a write to the APM control port raises an SMI.
const APM: u32 = 1 << 5;
/// SLP_TYP value of soft off.
const SOFT_OFF: u16 = 7;

/// Status registers whose bits software clears by writing ones: GPE0_STS,
/// GPE1_STS, SMI_STS, DEVACT_STS, TCO1_STS and TCO2_STS.
fn write_one_to_clear(off: u16) -> bool {
    matches!(off, 0x28..=0x29 | 0x2c..=0x2d | 0x34..=0x37 | 0x44..=0x45 | 0x64..=0x67)
}

/// `PCSLOP_SMM_TRACE` logs what raises SMIs.
fn trace() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("PCSLOP_SMM_TRACE").is_some_and(|v| !v.is_empty()))
}

/// The ICH2's power management I/O space, and the APM ports.
pub(crate) struct PowerManagement {
    function: usize,
    pm: Pm,
    regs: [u8; (PM_IO_LEN - EXTRA) as usize],
    apm: [u8; 2],
}

impl PowerManagement {
    pub fn new(lpc: usize) -> PowerManagement {
        PowerManagement { function: lpc, pm: Pm::with_soft_off(SOFT_OFF), regs: [0; (PM_IO_LEN - EXTRA) as usize], apm: [0; 2] }
    }

    fn base(&self, pci: &PciBus) -> Option<u16> {
        let lpc = pci.cfg(self.function);
        let base = lpc.read(PMBASE, 2) as u16 & 0xff80;
        (lpc.data[ACPI_CNTL] & ACPI_EN != 0 && base != 0).then_some(base)
    }

    fn reg32(&self, off: u16) -> u32 {
        let at = (off - EXTRA) as usize;
        u32::from_le_bytes(self.regs[at..at + 4].try_into().unwrap())
    }

    fn write_extra(&mut self, off: u16, v: u8) {
        if let Some(r) = self.regs.get_mut((off - EXTRA) as usize) {
            if write_one_to_clear(off) { *r &= !v } else { *r = v }
        }
    }

    /// Raises an SMI for `cause` if SMI_EN lets it through.
    fn raise_smi(&mut self, cause: u32, core: &mut Core) -> bool {
        let enabled = self.reg32(SMI_EN) & (GBL_SMI_EN | cause) == GBL_SMI_EN | cause;
        if enabled {
            let status = self.reg32(SMI_STS) | cause;
            let at = (SMI_STS - EXTRA) as usize;
            self.regs[at..at + 4].copy_from_slice(&status.to_le_bytes());
            core.smi = true;
            if trace() {
                eprintln!("smm: SMI, status {status:08x}, apm {:02x}", self.apm[0]);
            }
        }
        enabled
    }

    /// LEGACY_USB_STS follows the USB controllers' requests; software cannot clear it.
    fn follow_usb(&mut self, core: &Core) {
        let status = &mut self.regs[(SMI_STS - EXTRA) as usize];
        *status = if core.usb_smi != 0 { *status | LEGACY_USB as u8 } else { *status & !(LEGACY_USB as u8) };
    }

    fn sets_sleep_enable(at: Io, v: u32) -> bool {
        (0..at.size as u16).any(|i| at.off + i == pm::reg::PM1_CNT + 1 && (v >> (8 * i)) as u16 & (pm::pm1::SLP_EN >> 8) != 0)
    }

    /// Power management events reach the SCI only once an ACPI OS took over;
    /// before that the firmware polls them.
    fn sci(&mut self, now: u64) -> bool {
        self.pm.sci(now) && self.pm.acpi_mode()
    }

    fn drive_sci(&mut self, core: &mut Core) {
        core.irq.sci = self.sci(core.now_ns());
        core.irq.pci_changed = true;
    }
}

impl Device for PowerManagement {
    fn name(&self) -> &'static str {
        "ICH2 PM"
    }

    fn claims(&self, pci: &PciBus, c: &mut Claims) {
        c.ports(APM_REGION, pm::PORT_APM_CNT..pm::PORT_APM_STS + 1);
        c.movable_ports(PM_REGION, self.base(pci), PM_IO_LEN);
    }

    fn io_read(&mut self, at: Io, core: &mut Core) -> Option<u32> {
        match at.region {
            // Translated code reads the timer by the same formula, so the count never steps back between the two.
            PM_REGION if (pm::reg::PM_TMR..pm::reg::PM_TMR + 4).contains(&at.off) => {
                Some(core.clock.pm_timer() >> (8 * (at.off - pm::reg::PM_TMR)) & floating(at.size))
            }
            PM_REGION if at.off >= EXTRA => {
                self.follow_usb(core);
                Some(bytes_le(at.size, |i| self.regs.get((at.off - EXTRA) as usize + i).copied().unwrap_or(0)))
            }
            PM_REGION => Some(self.pm.read(at.off, at.size, core.now_ns())),
            _ => None,
        }
    }

    fn io_write(&mut self, at: Io, v: u32, core: &mut Core) -> bool {
        if at.region != PM_REGION {
            return false;
        }
        if at.off >= EXTRA {
            for i in 0..at.size as u16 {
                self.write_extra(at.off + i, (v >> (8 * i)) as u8);
            }
            return true;
        }
        if trace() && (pm::reg::PM1_CNT..pm::reg::PM1_CNT + 2).contains(&(at.off + at.size as u16 - 1)) {
            eprintln!("smm: PM1_CNT <- {v:x} at {:02x}, SMI_EN {:08x}, in SMM: {}", at.off, self.reg32(SMI_EN), core.smm);
        }
        let v = if Self::sets_sleep_enable(at, v) && self.raise_smi(ON_SLEEP, core) {
            let slp_en = (pm::pm1::SLP_EN as u64) << (8 * pm::reg::PM1_CNT) >> (8 * at.off);
            v & !(slp_en as u32)
        } else {
            v
        };
        self.pm.write(at.off, at.size, v, core.now_ns());
        core.power_off_requested |= self.pm.power_off_requested;
        self.drive_sci(core);
        true
    }

    fn io_read8(&mut self, at: Io, _core: &mut Core) -> u8 {
        self.apm[at.off as usize]
    }

    fn io_write8(&mut self, at: Io, v: u8, core: &mut Core) {
        self.apm[at.off as usize] = v;
        if at.port == pm::PORT_APM_CNT {
            self.raise_smi(APM, core);
        }
    }

    fn ticks(&self) -> bool {
        true
    }

    fn tick(&mut self, now: u64, core: &mut Core) {
        core.irq.sci = self.sci(now);
        self.follow_usb(core);
        if core.usb_smi != 0 && !core.smm {
            self.raise_smi(LEGACY_USB, core);
        }
    }

    fn power_button(&mut self, core: &mut Core) {
        self.pm.press_power_button();
        self.drive_sci(core);
    }

    fn pm_timer_port(&self, pci: &PciBus) -> Option<u16> {
        Some(self.base(pci)? + pm::reg::PM_TMR)
    }

    fn reset(&mut self, _core: &mut Core) {
        *self = PowerManagement::new(self.function);
    }

    fn schema(&self) -> u64 {
        snapshot::mix(Pm::SCHEMA, &[snapshot::fnv(b"ich2 pm")])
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

const GPIO_CNTL: usize = 0x5c;
const GPIO_EN: u8 = 1 << 4;
const GPIO_LEN: u16 = 64;

mod gpio {
    pub const LEVEL: usize = 0x0c;
    /// Offsets and values after a reset.
    pub const DEFAULTS: [(usize, u32); 4] = [(0x00, 0x1a00_3180), (0x04, 0x0000_ffff), (LEVEL, 0x1f1f_0000), (0x14, 0x0663_0000)];
    /// GPIO 0 to 15 are inputs, pulled up here.
    pub const INPUTS: u8 = 0xff;
}

/// The general purpose I/O registers, with nothing on the pins.
pub(crate) struct Gpio {
    function: usize,
    regs: [u8; GPIO_LEN as usize],
}

impl Gpio {
    pub fn new(lpc: usize) -> Gpio {
        let mut regs = [0; GPIO_LEN as usize];
        for (off, v) in gpio::DEFAULTS {
            regs[off..off + 4].copy_from_slice(&v.to_le_bytes());
        }
        Gpio { function: lpc, regs }
    }
}

impl Device for Gpio {
    fn name(&self) -> &'static str {
        "ICH2 GPIO"
    }

    fn claims(&self, pci: &PciBus, c: &mut Claims) {
        let lpc = pci.cfg(self.function);
        let base = lpc.read(GPIOBASE, 2) as u16 & 0xffc0;
        c.movable_ports(0, (lpc.data[GPIO_CNTL] & GPIO_EN != 0 && base != 0).then_some(base), GPIO_LEN);
    }

    fn io_read8(&mut self, at: Io, _core: &mut Core) -> u8 {
        match at.off as usize {
            0x0c | 0x0d => gpio::INPUTS,
            off => self.regs[off],
        }
    }

    fn io_write8(&mut self, at: Io, v: u8, _core: &mut Core) {
        self.regs[at.off as usize] = v;
    }

    fn reset(&mut self, _core: &mut Core) {
        *self = Gpio::new(self.function);
    }

    fn schema(&self) -> u64 {
        snapshot::fnv(b"ich2 gpio")
    }

    fn save(&mut self, w: &mut Writer) {
        w.put(&self.regs);
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        r.get(&mut self.regs)
    }
}

const HOSTC: usize = 0x40;
const HST_EN: u8 = 1 << 0;
const SMBUS_BAR: usize = 4;

mod host {
    pub const STS: u16 = 0;
    pub const CNT: u16 = 2;
    pub const CMD: usize = 3;
    pub const ADDR: usize = 4;
    pub const D0: usize = 5;
    pub const D1: usize = 6;
    pub const BLOCK: usize = 7;
    pub const BUSY: u8 = 1 << 0;
    pub const INTR: u8 = 1 << 1;
    pub const DEV_ERR: u8 = 1 << 2;
    pub const INUSE: u8 = 1 << 6;
    pub const BYTE_DONE: u8 = 1 << 7;
    pub const START: u8 = 1 << 6;
}

mod protocol {
    pub const QUICK: u8 = 0;
    pub const BYTE: u8 = 1;
    pub const BYTE_DATA: u8 = 2;
    pub const WORD_DATA: u8 = 3;
    pub const BLOCK: u8 = 5;
}

/// A chip on the SMBus with byte registers.
pub(crate) trait Chip {
    fn read(&mut self, reg: u8) -> u8;
    fn write(&mut self, _reg: u8, _v: u8) {}

    /// Bytes a block read returns, on chips that support it.
    fn block_len(&self) -> Option<u8> {
        None
    }

    /// The board's reset signal.
    fn reset(&mut self) {}

    /// The chip switched the board off.
    fn powers_off(&self) -> bool {
        false
    }

    /// The state to save, empty for a chip that has none.
    fn state(&mut self) -> &mut [u8] {
        &mut []
    }

    /// What standby power keeps while the board is off, and the name of the file for it.
    fn standby(&self) -> Option<(&'static str, Vec<u8>)> {
        None
    }

    fn restore_standby(&mut self, _data: &[u8]) {}
}

/// The block transfer in progress.
#[derive(Clone, Copy, Default, Snap)]
struct Block {
    chip: usize,
    read: bool,
    /// The register the next byte goes to or comes from.
    next: u8,
    left: u8,
}

/// `PCSLOP_SMBUS_TRACE` logs every transaction.
fn trace_smbus() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("PCSLOP_SMBUS_TRACE").is_some_and(|v| !v.is_empty()))
}

/// The SMBus host controller (datasheet chapter 12) and the chips on the bus
/// by their 7-bit addresses.
pub(crate) struct Smbus {
    function: usize,
    regs: [u8; 16],
    block: Option<Block>,
    chips: Vec<(u8, Box<dyn Chip>)>,
}

impl Smbus {
    pub fn new(function: usize, chips: Vec<(u8, Box<dyn Chip>)>) -> Smbus {
        Smbus { function, regs: [0; 16], block: None, chips }
    }

    fn read_register(&mut self, off: u16) -> u8 {
        let v = self.regs.get(off as usize).copied().unwrap_or(0xff);
        if off == host::STS {
            self.regs[0] |= host::INUSE;
        }
        v
    }

    fn write_register(&mut self, off: u16, v: u8) {
        match off {
            host::STS => {
                self.regs[0] &= !v;
                if v & host::BYTE_DONE != 0 {
                    self.next_block_byte();
                }
            }
            host::CNT => {
                self.regs[2] = v & 0x1f;
                if v & host::START != 0 {
                    self.start((v >> 2) & 7);
                }
            }
            o if (o as usize) < self.regs.len() => self.regs[o as usize] = v,
            _ => {}
        }
    }

    /// Moves a block transfer on once software has taken or supplied the
    /// last byte (5.17.1.1, Block Read/Write).
    fn next_block_byte(&mut self) {
        let Some(b) = self.block else { return };
        if b.left == 0 {
            self.block = None;
            self.regs[0] = (self.regs[0] & !host::BUSY) | host::INTR;
            return;
        }
        self.transfer_block_byte(b);
    }

    fn transfer_block_byte(&mut self, b: Block) {
        let (addr, chip) = &mut self.chips[b.chip];
        if b.read {
            self.regs[host::BLOCK] = chip.read(b.next);
        } else {
            chip.write(b.next, self.regs[host::BLOCK]);
        }
        if trace_smbus() {
            eprintln!("smbus: {addr:02x} block {} [{:02x}] {:02x}", if b.read { "read" } else { "write" }, b.next, self.regs[host::BLOCK]);
        }
        self.block = Some(Block { next: b.next.wrapping_add(1), left: b.left - 1, ..b });
        self.regs[0] |= host::BYTE_DONE;
    }

    fn start(&mut self, protocol: u8) {
        let (addr, read, cmd) = (self.regs[host::ADDR] >> 1, self.regs[host::ADDR] & 1 != 0, self.regs[host::CMD]);
        let done = self.transact(protocol, addr, read, cmd);
        if !done {
            self.regs[0] |= host::DEV_ERR;
        }
        if trace_smbus() {
            let d0 = self.regs[host::D0];
            let answer = if done { format!("{d0:02x}") } else { "no answer".into() };
            eprintln!("smbus: {addr:02x} {} [{cmd:02x}] protocol {protocol} {answer}", if read { "read" } else { "write" });
        }
    }

    /// Runs one transaction, or the first byte of a block transfer. False if nothing answers.
    fn transact(&mut self, protocol: u8, addr: u8, read: bool, cmd: u8) -> bool {
        let Some(at) = self.chips.iter().position(|(a, _)| *a == addr) else { return false };
        let chip = &mut self.chips[at].1;
        let regs = &mut self.regs;
        match (protocol, read) {
            (protocol::QUICK, _) | (protocol::BYTE, false) => {}
            (protocol::BYTE, true) => regs[host::D0] = chip.read(0),
            (protocol::BYTE_DATA, true) => regs[host::D0] = chip.read(cmd),
            (protocol::BYTE_DATA, false) => chip.write(cmd, regs[host::D0]),
            (protocol::WORD_DATA, true) => {
                regs[host::D0] = chip.read(cmd);
                regs[host::D1] = chip.read(cmd.wrapping_add(1));
            }
            (protocol::WORD_DATA, false) => {
                chip.write(cmd, regs[host::D0]);
                chip.write(cmd.wrapping_add(1), regs[host::D1]);
            }
            (protocol::BLOCK, _) => {
                let Some(len) = chip.block_len() else { return false };
                let left = if read { len } else { regs[host::D0] };
                if left == 0 {
                    return false;
                }
                regs[host::D0] = left;
                regs[0] |= host::BUSY;
                self.transfer_block_byte(Block { chip: at, read, next: cmd, left });
                return true;
            }
            _ => return false,
        }
        self.regs[0] |= host::INTR;
        true
    }
}

impl Device for Smbus {
    fn name(&self) -> &'static str {
        "ICH2 SMBus"
    }

    fn claims(&self, pci: &PciBus, c: &mut Claims) {
        if pci.cfg(self.function).data[HOSTC] & HST_EN != 0 {
            c.io_bar(pci, self.function, SMBUS_BAR);
        }
    }

    fn io_read8(&mut self, at: Io, _core: &mut Core) -> u8 {
        self.read_register(at.off)
    }

    fn io_write8(&mut self, at: Io, v: u8, core: &mut Core) {
        self.write_register(at.off, v);
        core.power_off_requested |= self.chips.iter().any(|(_, c)| c.powers_off());
    }

    fn reset(&mut self, _core: &mut Core) {
        self.regs = [0; 16];
        self.block = None;
        for (_, chip) in &mut self.chips {
            chip.reset();
        }
    }

    fn nonvolatile(&self) -> Option<(&'static str, Vec<u8>)> {
        self.chips.iter().find_map(|(_, c)| c.standby())
    }

    fn restore_nonvolatile(&mut self, data: &[u8]) {
        for (_, chip) in &mut self.chips {
            chip.restore_standby(data);
        }
    }

    fn schema(&self) -> u64 {
        snapshot::mix(Block::SCHEMA, &[snapshot::fnv(b"ich2 smbus")])
    }

    fn save(&mut self, w: &mut Writer) {
        w.put(&self.regs);
        w.put(&self.block);
        for (_, chip) in &mut self.chips {
            w.blob(chip.state());
        }
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        r.get(&mut self.regs)?;
        r.get(&mut self.block)?;
        for (addr, chip) in &mut self.chips {
            let (saved, state) = (r.blob()?, chip.state());
            if saved.len() != state.len() {
                return Err(Error::new(format!("the snapshot has another chip at SMBus address {addr:#x}")));
            }
            state.copy_from_slice(saved);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Ram([u8; 256]);

    impl Chip for Ram {
        fn read(&mut self, reg: u8) -> u8 {
            self.0[reg as usize]
        }

        fn write(&mut self, reg: u8, v: u8) {
            self.0[reg as usize] = v;
        }

        fn block_len(&self) -> Option<u8> {
            Some(2)
        }
    }

    const CHIP: u8 = 0x69;

    fn bus() -> Smbus {
        Smbus::new(0, vec![(CHIP, Box::new(Ram(std::array::from_fn(|i| i as u8))))])
    }

    fn start(s: &mut Smbus, addr: u8, read: bool, cmd: u8, protocol: u8) -> u8 {
        s.write_register(host::STS, 0xff);
        s.write_register(host::ADDR as u16, addr << 1 | read as u8);
        s.write_register(host::CMD as u16, cmd);
        s.write_register(host::CNT, host::START | protocol << 2);
        s.read_register(host::STS)
    }

    #[test]
    fn the_sci_goes_to_an_isa_irq_or_to_the_upper_io_apic_inputs() {
        assert_eq!([0x10, 0x11, 0x12, 0x14, 0x16, 0x17].map(sci_irq), [9, 10, 11, 20, 22, 23]);
    }

    #[test]
    fn byte_and_word_reads_return_registers_and_empty_addresses_fail() {
        let mut s = bus();
        assert_eq!(start(&mut s, CHIP, true, 3, protocol::BYTE_DATA) & (host::INTR | host::DEV_ERR), host::INTR);
        assert_eq!(s.regs[host::D0], 3);
        start(&mut s, CHIP, true, 7, protocol::WORD_DATA);
        assert_eq!((s.regs[host::D0], s.regs[host::D1]), (7, 8));
        assert_eq!(start(&mut s, 0x51, true, 0, protocol::BYTE_DATA) & (host::INTR | host::DEV_ERR), host::DEV_ERR);
    }

    #[test]
    fn a_block_write_hands_over_one_byte_per_byte_done_and_reads_back() {
        let mut s = bus();
        let running = host::BYTE_DONE | host::BUSY;
        s.write_register(host::D0 as u16, 2);
        s.write_register(host::BLOCK as u16, 0x11);
        assert_eq!(start(&mut s, CHIP, false, 0, protocol::BLOCK) & running, running);
        s.write_register(host::BLOCK as u16, 0x22);
        s.write_register(host::STS, host::BYTE_DONE);
        assert_ne!(s.read_register(host::STS) & host::BYTE_DONE, 0);
        s.write_register(host::STS, host::BYTE_DONE);
        assert_eq!(s.read_register(host::STS) & (host::INTR | host::BUSY), host::INTR);
        start(&mut s, CHIP, true, 0, protocol::BLOCK);
        assert_eq!((s.regs[host::D0], s.regs[host::BLOCK]), (2, 0x11));
        s.write_register(host::STS, host::BYTE_DONE);
        assert_eq!(s.regs[host::BLOCK], 0x22);
    }
}
