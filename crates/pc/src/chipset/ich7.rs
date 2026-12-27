//! The Intel 82801GHM I/O controller hub (ICH7-M DH), by its datasheet
//! (307013). It keeps the ICH5's functions and adds PCI Express root ports,
//! HD Audio, and a block of memory-mapped chipset configuration registers
//! that switch functions off and route their interrupts.

use snapshot::{Reader, Result, Snap, Writer};

use crate::audio;
use crate::chipset::ich2::{self, Hub, Registers};
use crate::chipset::ich5;
use crate::core::Core;
use crate::device::{Claims, Device, Mmio, bytes_le, floating};
use crate::hpet::{self, Hpet};
use crate::pci::{self, BarKind, Bdf, CAP_MSI, CAP_PM, CAP_SUBSYSTEM, CAP_PCI_EXPRESS, ConfigSpace, INTERRUPT_PIN};
use crate::pci_bus::{EXTENDED_LEN, PciBus};

pub(crate) use crate::chipset::ich5::{IDE, SATA, SMBUS, on_hub, usb};

pub(crate) const AUDIO: Bdf = Bdf::new(0, 0x1b, 0);
const ROOT_PORT_DEVICE: u8 = 0x1c;
pub(crate) const ROOT_PORTS: usize = 6;

pub(crate) const fn root_port(n: u8) -> Bdf {
    Bdf::new(0, ROOT_PORT_DEVICE, n)
}

pub(crate) const ICH7: Hub = Hub {
    func_dis: &[],
    gpio: &[
        (0x00, 0x1f2a_f7ff),
        (0x04, 0xe0e8_ffff),
        (0x0c, 0x02fe_0000),
        (0x18, 0x0004_0000),
        (0x30, 0x0003_00fe),
        (0x34, 0x0000_00f0),
        (0x38, 0x0003_0003),
    ],
    write_one_to_clear: ich5::ICH5.write_one_to_clear,
    registers: Registers { acpi_en: 1 << 7, gpio_base: 0x48, gpio_cntl: 0x4c, cpu_straps: None },
};

const GEN_PMCON_2: usize = 0xa2;
const RCBA: usize = 0xf0;

/// The LPC bridge, 8086:27BD.
pub(crate) fn lpc() -> ConfigSpace {
    let mut c = ConfigSpace::new(0x8086, 0x27bd, 0x06_01_00, REVISION, 0x80);
    c.set16(0x04, 0x0007);
    c.lock(0x04, 1);
    c.set16(0x06, 0x0210);
    c.writable[0x2c..0x30].fill(0xff);
    c.set32(0x40, 1);
    c.set_mask32(0x40, 0x0000_ff80);
    c.set32(ICH7.registers.gpio_base, 1);
    c.set_mask32(ICH7.registers.gpio_base, 0x0000_ffc0);
    c.data[0x60..0x64].fill(0x80);
    c.data[0x64] = 0x10;
    c.data[0x68..0x6c].fill(0x80);
    c.writable[GEN_PMCON_2] = 0xe0;
    c.clear_on_one[GEN_PMCON_2] = 0x1d;
    c.set32(0xd0, 0x0011_2233);
    c.set16(0xd4, 0x4567);
    c.set16(0xd8, 0xffcf);
    c.set16(0xe0, 0x0009);
    c.set16(0xe2, 0x100c);
    c.data[pci::CAP_PTR] = 0xe0;
    c.lock(0xe0, 12);
    c.set_mask32(RCBA, 0xffff_c001);
    c
}

/// The LPC bridge of the ICH7-M, 8086:27B9.
pub(crate) fn mobile_lpc() -> ConfigSpace {
    let mut c = lpc();
    c.set16(0x02, 0x27b9);
    c
}

const REVISION: u8 = 0x02;

fn with_id(mut c: ConfigSpace, device: u16) -> ConfigSpace {
    c.set16(0x02, device);
    c.data[0x08] = REVISION;
    c.writable[0x2c..0x30].fill(0xff);
    c
}

/// The bridge to PCI, 8086:2448.
pub(crate) fn pci_bridge() -> ConfigSpace {
    let mut c = with_id(ich2::hub_bridge(), 0x2448);
    c.data[0x08] = 0xe0 | REVISION;
    c.data[0x09] = 0x01;
    c.data[0x0e] = 0x81;
    c.lock(0x2c, 4);
    c.writable[0x40..0x50].fill(0xff);
    c.set16(0x4c, 0x1200);
    c.add_capability(0x50, CAP_SUBSYSTEM);
    c.writable[0x54..0x58].fill(0xff);
    c
}

/// The parallel ATA controller, 8086:27DF.
pub(crate) fn ide() -> ConfigSpace {
    let mut c = with_id(ich5::ide(), 0x27df);
    c.writable[0x09] = 0x05;
    for (bar, len) in [(0, 8), (1, 4), (2, 8), (3, 4)] {
        c.add_bar(bar, BarKind::Io, len);
    }
    c
}

/// The Serial ATA controller as an IDE controller, 8086:27C4.
pub(crate) fn sata() -> ConfigSpace {
    let mut c = with_id(ich5::sata(), 0x27c4);
    c.writable[0x92] = 0x0f;
    c.set32(0xa8, 0x0010_0012);
    c.set32(0xac, 0x0000_0048);
    c.lock(0xa8, 8);
    c
}

/// UHCI controllers 1 to 4: 8086:27C8 to 27CB.
pub(crate) const UHCI: [fn() -> ConfigSpace; 4] = [
    || {
        let mut c = uhci(0x27c8, 1);
        c.data[0x0e] = 0x80;
        c
    },
    || uhci(0x27c9, 2),
    || uhci(0x27ca, 3),
    || uhci(0x27cb, 4),
];

fn uhci(device: u16, pin: u8) -> ConfigSpace {
    with_id(ich2::uhci(device, pin), device)
}

/// The EHCI controller, 8086:27CC.
pub(crate) fn ehci() -> ConfigSpace {
    let mut c = with_id(crate::ehci::config_space(), 0x27cc);
    c.data[INTERRUPT_PIN] = 1;
    c.writable[0xc0..0x100].fill(0xff);
    c
}

/// The SMBus controller, 8086:27DA.
pub(crate) fn smbus() -> ConfigSpace {
    with_id(ich5::smbus(), 0x27da)
}

/// The HD Audio controller, 8086:27D8.
pub(crate) fn audio() -> ConfigSpace {
    const INTEGRATED_ENDPOINT_V1: u16 = 0x0091;
    /// CLKDET#: no AC'97 codec drives the link's clock.
    const NO_BITCLK: u8 = 1 << 1;
    let mut c = audio::hda_config(REVISION);
    c.data[hda::PCI_HDCTL] = NO_BITCLK;
    c.writable[hda::PCI_HDCTL] = 0x0d;
    c.writable[0x2c..0x30].fill(0xff);
    let e = c.add_capability(0x70, CAP_PCI_EXPRESS);
    c.set16(e + 2, INTEGRATED_ENDPOINT_V1);
    c.writable[e + 8..e + 10].copy_from_slice(&[0xff, 0x7f]);
    c.add_msi(0x60);
    let pm = c.add_capability(0x50, CAP_PM);
    c.set16(pm + 2, 0xc842);
    c.writable[pm + 4] = 0x03;
    c.writable[pm + 5] = 0x01;
    c
}

/// PCI Express root ports 1 to 6 with nothing on their links: 8086:27D0, 27D2, 27D4, 27D6, 27E0 and 27E2.
pub(crate) const PORTS: [fn() -> ConfigSpace; ROOT_PORTS] = [
    || port(0x27d0, 1),
    || port(0x27d2, 2),
    || port(0x27d4, 3),
    || port(0x27d6, 4),
    || port(0x27e0, 1),
    || port(0x27e2, 2),
];

/// Root port 1 with a chip on its link.
pub(crate) fn port_1_in_use() -> ConfigSpace {
    const LINK_UP_GEN1_X1: u16 = 0x3011;
    const PRESENT: u8 = 1 << 6;
    let mut c = PORTS[0]();
    let e = 0x40;
    c.set16(e + 0x12, LINK_UP_GEN1_X1);
    c.data[e + 0x1a] = PRESENT;
    c.lock(e + 0x1a, 1);
    c
}

fn port(device: u16, pin: u8) -> ConfigSpace {
    let mut c = pci::express_bridge(device, REVISION);
    c.data[0x0e] = 0x81;
    c.data[INTERRUPT_PIN] = pin;
    let pm = c.add_capability(0xa0, CAP_PM);
    c.set16(pm + 2, 0xc802);
    c.lock(pm, 4);
    c.add_capability(0x90, CAP_SUBSYSTEM);
    let msi = c.add_capability(0x80, CAP_MSI);
    c.lock(msi, 2);
    let e = c.add_capability(0x40, CAP_PCI_EXPRESS);
    c.set16(e + 2, 0x0041);
    c.set32(e + 4, 0x0000_0fe0);
    c.set16(e + 0xa, 0x0010);
    c.set32(e + 0xc, (pin as u32) << 24 | 0x0001_4c11);
    c.set16(e + 0x12, 0x1001);
    c.set32(e + 0x14, 0x0000_0060);
    c.lock(e + 0x12, 2);
    c
}

/// What a root port has beyond the first 256 bytes: a virtual channel and a root complex link capability.
fn port_extended() -> Vec<u8> {
    let mut e = vec![0; EXTENDED_LEN];
    for (off, v) in [(0x000, 0x1801_0002u32), (0x014, 0x8000_00ff), (0x080, 0x0001_0005), (0x084, 0x0000_0201)] {
        e[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }
    e
}

const LEN: usize = 0x4000;
/// Which I/O traps have hit. None ever does here, but firmware clears their bits.
const TRAP_STATUS: usize = 0x1e00;
/// HPTC: whether the HPET answers, and at which of four addresses.
const HPET_CONTROL: usize = 0x3404;
const HPET_ENABLE: u32 = 1 << 7;
const HPET_STEP: u32 = 0x1000;
const FD: usize = 0x3418;
/// The function that each bit of FD switches off.
const DISABLES: [(u8, Bdf); 15] = [
    (1, on_hub(IDE)),
    (2, on_hub(SATA)),
    (3, on_hub(SMBUS)),
    (4, AUDIO),
    (8, usb(0)),
    (9, usb(1)),
    (10, usb(2)),
    (11, usb(3)),
    (15, usb(ich5::EHCI)),
    (16, root_port(0)),
    (17, root_port(1)),
    (18, root_port(2)),
    (19, root_port(3)),
    (20, root_port(4)),
    (21, root_port(5)),
];

/// The register and shift that hold the interrupt pin of a function.
const PINS: [(Bdf, usize, u8); 15] = [
    (on_hub(IDE), 0x3100, 4),
    (on_hub(SATA), 0x3100, 8),
    (on_hub(SMBUS), 0x3100, 12),
    (usb(0), 0x3108, 0),
    (usb(1), 0x3108, 4),
    (usb(2), 0x3108, 8),
    (usb(3), 0x3108, 12),
    (usb(ich5::EHCI), 0x3108, 28),
    (root_port(0), 0x310c, 0),
    (root_port(1), 0x310c, 4),
    (root_port(2), 0x310c, 8),
    (root_port(3), 0x310c, 12),
    (root_port(4), 0x310c, 16),
    (root_port(5), 0x310c, 20),
    (AUDIO, 0x3110, 0),
];

/// The register that routes the pins of a device.
const ROUTES: [(u8, usize); 5] = [(0x1f, 0x3140), (0x1e, 0x3142), (0x1d, 0x3144), (0x1c, 0x3146), (0x1b, 0x3148)];

const AFTER_RESET: [(usize, u32); 39] = [
    (0x0000, 0x1001_0002),
    (0x0004, 0x0000_0801),
    (0x0008, 0x0000_0001),
    (0x0010, 0x0000_0001),
    (0x0014, 0x8000_00ff),
    (0x001c, 0x3000_8010),
    (0x0100, 0x1a01_0005),
    (0x0104, 0x0000_0602),
    (0x0110, 0x0000_0001),
    (0x0120, 0x0100_0002),
    (0x0128, 0x000e_0000),
    (0x0130, 0x0200_0002),
    (0x0138, 0x000e_1000),
    (0x0140, 0x0300_0002),
    (0x0148, 0x000e_2000),
    (0x0150, 0x0400_0002),
    (0x0158, 0x000e_3000),
    (0x0160, 0x0500_0002),
    (0x0168, 0x000d_8000),
    (0x0170, 0x0500_0002),
    (0x0178, 0x000e_4000),
    (0x0180, 0x0600_0002),
    (0x0188, 0x000e_5000),
    (0x01a0, 0x0001_0006),
    (0x01a4, 0x0001_2441),
    (LINK, 0x0041_0000),
    (0x0224, 0),
    (0x0238, 0x0054_3210),
    (0x3100, 0x0004_2210),
    (0x3104, 0x0000_2100),
    (0x3108, 0x1000_4321),
    (0x310c, 0x0000_4321),
    (0x3110, 0x0000_0001),
    (0x3140, 0x3210_3210),
    (0x3144, 0x3210_3210),
    (0x3148, 0x0000_3210),
    (0x3410, 0),
    (0x3414, 0x0000_0002),
    (FD, 0),
];
/// LCTL, with the read-only LSTS in the upper half: four lanes to the north bridge.
const LINK: usize = 0x01a8;

/// The SPI controller. The offsets below are from here.
const SPI: usize = 0x3020;
const SPI_LEN: usize = 0x70;
const SPI_STATUS: usize = 0x00;
const SPI_GRANT: u8 = 1 << 1;
const SPI_DONE: u8 = 1 << 2;
/// The cycle finished, or something blocked it.
const SPI_WRITE_ONE_TO_CLEAR: u8 = SPI_DONE | 1 << 3;
/// In the upper byte of the status: only a reset opens the registers from `SPI_LOCKED` on again.
const SPI_LOCK: u8 = 1 << 7;
const SPI_CONTROL: usize = 0x02;
const SPI_REQUEST: u8 = 1 << 0;
const SPI_GO: u8 = 1 << 1;
const SPI_ADDRESS: usize = 0x04;
const SPI_DATA: usize = 0x08;
const SPI_LOCKED: usize = 0x50;
const SPI_PREFIXES: usize = 0x54;
const SPI_TYPES: usize = 0x56;
const SPI_OPCODES: usize = 0x58;

/// The chipset configuration registers, in memory where the LPC bridge's RCBA
/// puts them, and the HPET, which they switch on.
pub(crate) struct ChipsetConfiguration {
    lpc: usize,
    regs: Vec<u8>,
    hpet: Hpet,
}

/// The two ranges that the block claims.
const REGISTERS: u8 = 0;
const HPET: u8 = 1;

impl ChipsetConfiguration {
    pub fn new(lpc: usize) -> ChipsetConfiguration {
        let mut regs = vec![0; LEN];
        for (off, v) in AFTER_RESET {
            regs[off..off + 4].copy_from_slice(&v.to_le_bytes());
        }
        ChipsetConfiguration { lpc, regs, hpet: Hpet::default() }
    }

    fn reg(&self, off: usize) -> u32 {
        u32::from_le_bytes(self.regs[off..off + 4].try_into().unwrap())
    }

    /// A byte for the SPI controller. True if it starts a cycle.
    fn write_spi(&mut self, off: usize, v: u8) -> bool {
        let regs = &mut self.regs[SPI..SPI + SPI_LEN];
        match off {
            SPI_STATUS => regs[off] &= !(v & SPI_WRITE_ONE_TO_CLEAR),
            1 => regs[off] |= v & SPI_LOCK,
            SPI_CONTROL => {
                regs[off] = v & !SPI_GO;
                let granted = if v & SPI_REQUEST != 0 { SPI_GRANT } else { 0 };
                regs[SPI_STATUS] = regs[SPI_STATUS] & !SPI_GRANT | granted;
                return v & SPI_GO != 0;
            }
            SPI_LOCKED.. if regs[1] & SPI_LOCK != 0 => {}
            _ => regs[off] = v,
        }
        false
    }

    fn run_spi_cycle(&mut self, core: &mut Core) {
        let regs = &mut self.regs[SPI..SPI + SPI_LEN];
        let control = u16::from_le_bytes([regs[SPI_CONTROL], regs[SPI_CONTROL + 1]]);
        let choice = control as usize >> 4 & 7;
        let op = regs[SPI_OPCODES + choice];
        let kind = u16::from_le_bytes([regs[SPI_TYPES], regs[SPI_TYPES + 1]]) >> (2 * choice);
        let (writes, has_address) = (kind & 1 != 0, kind & 2 != 0);
        let len = if control & 1 << 14 != 0 { (control as usize >> 8 & 0x3f) + 1 } else { 0 };
        let mut sent = Vec::new();
        if has_address {
            sent.extend([2, 1, 0].map(|i| regs[SPI_ADDRESS + i]));
        }
        let data = SPI_DATA..SPI_DATA + len;
        if writes {
            sent.extend(&regs[data.clone()]);
        }
        let mut reply = vec![0xff; if writes { 0 } else { len }];
        if let Some(chip) = &mut core.spi_flash {
            if control & 1 << 2 != 0 {
                chip.command(&mut core.rom, regs[SPI_PREFIXES + (control as usize >> 3 & 1)], &[], &mut []);
            }
            chip.command(&mut core.rom, op, &sent, &mut reply);
        }
        if !writes {
            regs[data].copy_from_slice(&reply);
        }
        regs[SPI_STATUS] |= SPI_DONE;
    }

    /// The access as the HPET sees it, if it answers there.
    fn on_hpet(&self, at: Mmio) -> Option<Mmio> {
        let control = self.reg(HPET_CONTROL);
        let off = at.off.checked_sub((control & 3) * HPET_STEP)?;
        (control & HPET_ENABLE != 0 && off < hpet::SIZE).then_some(Mmio { off, ..at })
    }

    fn follow_registers(&self, core: &mut Core) {
        let disabled = self.reg(FD);
        for (bit, at) in DISABLES {
            core.pci.set_hidden(at, disabled & 1 << bit != 0);
        }
        for (at, reg, shift) in PINS {
            let pin = (self.reg(reg) >> shift) as u8 & 0xf;
            for f in core.pci.functions_mut().iter_mut().filter(|f| f.at == at) {
                f.cfg.data[INTERRUPT_PIN] = pin.min(4);
            }
        }
        core.pci.routes = ROUTES.map(|(dev, reg)| (dev, u16::from_le_bytes([self.regs[reg], self.regs[reg + 1]]))).into();
        core.irq.pci_changed = true;
    }
}

impl Device for ChipsetConfiguration {
    fn name(&self) -> &'static str {
        "ICH7 chipset configuration"
    }

    fn claims(&self, pci: &PciBus, c: &mut Claims) {
        let base = pci.cfg(self.lpc).read(RCBA, 4);
        if base & 1 != 0 {
            c.mem(REGISTERS, base & !(LEN as u32 - 1), LEN as u32);
        }
        c.mem(HPET, hpet::BASE, 4 * HPET_STEP);
    }

    fn mmio_read(&mut self, at: Mmio, core: &mut Core) -> u32 {
        if at.region == HPET {
            return self.on_hpet(at).map_or(floating(at.size), |at| self.hpet.mmio_read(at, core));
        }
        bytes_le(at.size, |i| self.regs.get(at.off as usize + i).copied().unwrap_or(0))
    }

    fn mmio_write(&mut self, at: Mmio, v: u32, core: &mut Core) {
        if at.region == HPET {
            if let Some(at) = self.on_hpet(at) {
                self.hpet.mmio_write(at, v, core);
            }
            return;
        }
        let mut start_spi = false;
        for i in 0..at.size as usize {
            let off = at.off as usize + i;
            if (SPI..SPI + SPI_LEN).contains(&off) {
                start_spi |= self.write_spi(off - SPI, (v >> (8 * i)) as u8);
            } else if (TRAP_STATUS..TRAP_STATUS + 4).contains(&off) {
                self.regs[off] &= !(v >> (8 * i)) as u8;
            } else if off < LEN && !(LINK + 2..LINK + 4).contains(&off) {
                self.regs[off] = (v >> (8 * i)) as u8;
            }
        }
        if start_spi {
            self.run_spi_cycle(core);
        }
        if (0x3100..FD + 4).contains(&(at.off as usize)) {
            self.follow_registers(core);
        }
    }

    fn ticks(&self) -> bool {
        true
    }

    fn tick(&mut self, now: u64, core: &mut Core) {
        self.hpet.tick(now, core);
    }

    fn next_event_ns(&self, now: u64, _core: &Core) -> Option<u64> {
        self.hpet.next_event_ns(now)
    }

    fn reset(&mut self, core: &mut Core) {
        *self = ChipsetConfiguration::new(self.lpc);
        self.hpet.reset(core);
        for f in core.pci.functions_mut().iter_mut().filter(|f| f.at.bus == 0 && f.at.dev == ROOT_PORT_DEVICE) {
            f.extended = port_extended();
        }
        self.follow_registers(core);
    }

    fn loaded(&mut self, core: &mut Core) {
        self.hpet.loaded(core);
        self.follow_registers(core);
    }

    fn schema(&self) -> u64 {
        snapshot::fnv(b"ICH7 chipset configuration") ^ Hpet::SCHEMA
    }

    fn save(&mut self, w: &mut Writer) {
        w.blob(&self.regs);
        w.put(&self.hpet);
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        self.regs.copy_from_slice(r.blob()?);
        r.get(&mut self.hpet)
    }
}
