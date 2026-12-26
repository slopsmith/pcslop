//! ASUS P4B: an Intel 845 and ICH2 board for socket 478 Pentium 4s on a
//! 400 MT/s bus, with PC133 SDRAM. It runs ASUS's Award BIOS, and has the
//! chips on the SMBus that its JumperFree setup and hardware monitor use.

use x86::cpuid::Model;

use crate::board::{Ac97Model, Board, Parts, Slots, Sound};
use crate::boards::{self, BoardModel, Config, MemorySlots, SlotKind, Spec};
use crate::chipset::ich2::{self, Chip, Lpc, Smbus};
use crate::chipset::i845::{self, Mch};
use crate::core::Core;
use crate::device::Devices;
use crate::display::{self, Gpu};
use crate::firmware_msrs::FirmwareMsrs;
use crate::flash::Flash;
use crate::i8042::I8042;
use crate::interrupts::Interrupts;
use crate::legacy::{Floppies, SerialPorts, SystemTimer};
use crate::pci::Bdf;
use crate::pci_bus::PciBus;
use crate::roms::Rom;
use crate::rtc::Rtc;
use crate::storage::Ide;
use crate::super_io::{ParallelPort, SuperIo};
use crate::uart::Uart;
use crate::usb_host::UsbHost;

pub(crate) const SPEC: Spec = Spec {
    id: "asus-p4b",
    short: "p4b",
    name: "ASUS P4B",
    roms: &[Rom { name: "1012", len: 0x4_0000, sha256: "a48f15af3be1753b8fdd7942172f602d45ddca43ec2bd5a6625567b8adae776d" }],
    cpus: &[Model::Pentium4Fsb400],
    memory: MemorySlots::Dimms { count: 3, smallest: 64, largest: 512 },
    slots: &[
        boards::slot("agp", "AGP", SlotKind::Agp),
        boards::slot("pci1", "PCI 1", SlotKind::Pci),
        boards::slot("pci2", "PCI 2", SlotKind::Pci),
        boards::slot("pci3", "PCI 3", SlotKind::Pci),
        boards::slot("pci4", "PCI 4", SlotKind::Pci),
        boards::slot("pci5", "PCI 5", SlotKind::Pci),
        boards::slot("pci6", "PCI 6", SlotKind::Pci),
    ],
    serial_ports: 2,
};

const HOST: usize = 0;
const LPC: usize = 1;
const AGP_BUS: u8 = 1;
const PCI_BUS: u8 = 2;
const AGP_BRIDGE_DEVICE: u8 = 1;

const SLOTS: Slots = Slots {
    sound: Sound::Onboard { at: Bdf::new(0, ich2::DEVICE, ich2::AC97), pin: 2, model: Ac97Model::Ich2 },
    pci: &[slot(9), slot(10), slot(11), slot(12), slot(13), slot(14)],
};

const fn slot(dev: u8) -> Bdf {
    Bdf::new(PCI_BUS, dev, 0)
}

/// The last PCI slot shares PIRQA to PIRQD with the AGP slot, the others take PIRQE to PIRQH (the BIOS's $PIR table).
fn pirq(at: Bdf, pin: u8) -> Option<usize> {
    let (dev, pin) = (at.dev as usize, pin as usize - 1);
    Some(match (at.bus, at.dev) {
        (0, ich2::DEVICE) => ich2::own_pirq(at.func, pin as u8 + 1),
        (0 | AGP_BUS, _) => pin & 3,
        (_, 14) => (2 + pin) & 3,
        _ => 4 + ((dev + pin) & 3),
    })
}

pub(crate) fn build(cfg: Config) -> Result<Board, String> {
    let ram_bytes = cfg.ram_bytes();
    let dimms = cfg.memory.iter().map(|&mib| ranks(mib)).collect();
    let mut core = Core::new(ram_bytes, cfg.bios, Interrupts::new(cfg.apic), PciBus::new(ich2::wiring(LPC, pirq)));
    core.flash = Some(Flash::default());
    core.firmware_msrs = Some(FirmwareMsrs::default());
    let mut d = Devices::default();

    // The MCH also resets the AGP bridge, the last function of the chipset below.
    const AGP_BRIDGE: usize = 7;
    d.add_pci(&mut core, Bdf::new(0, 0, 0), i845::config_space(ram_bytes), |f| Mch::new(f, AGP_BRIDGE));
    let hub = |func| Bdf::new(0, ich2::DEVICE, func);
    let reset: Vec<ich2::ResetConfig> =
        vec![(LPC, ich2::lpc), (2, ich2::ide), (3, ich2::usb1), (4, ich2::smbus), (5, ich2::usb2), (6, ich2::hub_bridge)];
    d.add_pci(&mut core, hub(ich2::LPC), ich2::lpc(), |f| Lpc::new(f, reset));
    let ide = d.add_pci(&mut core, hub(ich2::IDE), ich2::ide(), Ide::new);
    if cfg.cdrom_drive {
        d.get_mut(ide).ide.attach_cdrom(1, 0, None);
    }
    let usb = d.add_pci(&mut core, hub(ich2::USB1), ich2::usb1(), |f| UsbHost::new(f, cfg.usb_keyboard).with_legacy_support());
    d.add_pci(&mut core, hub(ich2::SMBUS), ich2::smbus(), |f| Smbus::new(f, chips(dimms)));
    d.add_pci(&mut core, hub(ich2::USB2), ich2::usb2(), |f| UsbHost::empty(f).with_legacy_support());
    core.pci.add_bridge(Bdf::new(0, ich2::HUB_BRIDGE_DEVICE, 0), ich2::hub_bridge(), PCI_BUS);
    let agp_bridge = core.pci.add_bridge(Bdf::new(0, AGP_BRIDGE_DEVICE, 0), i845::agp_bridge(), AGP_BUS);
    assert_eq!((HOST, AGP_BRIDGE), (0, agp_bridge));

    let pm = d.add(ich2::PowerManagement::new(LPC));
    let timer = d.add(SystemTimer::with_delay_port(0xe1));
    let rtc = d.add(Rtc::ich());
    let floppies = d.add(Floppies::default());
    // The BIOS stops at every start if the floppy drive it expects is missing.
    d.get_mut(floppies).fdc.add_drive(0);
    let serial = d.add(SerialPorts((0..2).map(|_| Uart::new(Box::new(std::io::sink()))).collect()));
    d.add(SuperIo::default());
    d.add(ParallelPort::default());
    d.add(ich2::Gpio::new(LPC));
    let keyboard = d.add(I8042::default());

    let agp_slot = Bdf::new(AGP_BUS, 0, 0);
    let display = match cfg.gpu {
        Gpu::StdVga => {
            let (config, make) = display::stdvga(cfg.vgabios);
            d.add_pci(&mut core, agp_slot, config, make)
        }
        Gpu::Radeon { rom, trace, metal } => {
            let (config, make) = display::radeon(rom, trace, metal);
            d.add_pci(&mut core, agp_slot, config, make)
        }
    };
    let parts = Parts {
        timer,
        rtc,
        floppies,
        serial,
        keyboard,
        battery: None,
        ide,
        usb,
        pm: pm.index(),
        display,
        sound: None,
        nics: Vec::new(),
        cdrom_drive: cfg.cdrom_drive,
        // JumperFree halts after it reprograms the clock generator, and the ASIC resets the board.
        watchdog: true,
    };
    let mut board = Board::assemble(BoardModel::AsusP4b, d, core, parts, SLOTS, None);
    board.add_ac97(None, Box::new(ac97::NullOut))?;
    board.reset();
    Ok(board)
}

const MIB: u32 = 1 << 20;

/// The size and number of the ranks on a DIMM of `mib`.
fn ranks(mib: u32) -> (u32, u8) {
    if mib > 256 { (mib / 2 * MIB, 2) } else { (mib * MIB, 1) }
}

fn chips(dimms: Vec<(u32, u8)>) -> Vec<(u8, Box<dyn Chip>)> {
    let mut chips: Vec<(u8, Box<dyn Chip>)> = vec![
        (ASIC, Box::new(Asic::new())),
        (ASB100, Box::new(Registers(asb100()))),
        (ASB100_TEMP2, Box::new(Registers([40; 256]))),
        (CLOCK_GEN, Box::new(ClockGen::new())),
    ];
    for (addr, (rank, ranks)) in (FIRST_DIMM..).zip(dimms) {
        chips.push((addr, Box::new(Spd(spd_sdram(rank, ranks)))));
    }
    chips
}

const FIRST_DIMM: u8 = 0x50;

/// The EEPROM on a DIMM that describes it.
struct Spd([u8; 128]);

impl Chip for Spd {
    fn read(&mut self, reg: u8) -> u8 {
        self.0.get(reg as usize).copied().unwrap_or(0xff)
    }
}

/// SPD bytes of an unbuffered, non-ECC PC133 CL3 SDRAM DIMM with `ranks`
/// ranks of `rank_bytes` each, built from x8 chips with four banks and
/// 1024 columns (JEDEC SPD for SDRAM, revision 1.2).
fn spd_sdram(rank_bytes: u32, ranks: u8) -> [u8; 128] {
    let row_bits = (rank_bytes / (4 * 8 * 1024)).trailing_zeros() as u8;
    let density = (rank_bytes / (4 * MIB)).trailing_zeros();
    let mut s = [0u8; 128];
    #[rustfmt::skip]
    let head = [
        0x80, 0x08, 0x04, row_bits, 10, ranks, 0x40, 0x00, 0x01, 0x75, 0x54, 0x00, 0x80, 0x08, 0x00, 0x01, 0x8f, 0x04, 0x06, 0x01, 0x01,
        0x00, 0x0e, 0xa0, 0x60, 0x00, 0x00, 0x14, 0x0f, 0x14, 0x2d, 1 << density, 0x15, 0x08, 0x15, 0x08,
    ];
    s[..head.len()].copy_from_slice(&head);
    s[62] = 0x12;
    s[63] = s[..63].iter().fold(0u8, |a, &b| a.wrapping_add(b));
    s[126] = 0x64;
    s[127] = 0xc5;
    s
}

/// A chip that keeps whatever is written to it.
struct Registers([u8; 256]);

impl Chip for Registers {
    fn read(&mut self, reg: u8) -> u8 {
        self.0[reg as usize]
    }

    fn write(&mut self, reg: u8, v: u8) {
        self.0[reg as usize] = v;
    }

    fn state(&mut self) -> &mut [u8] {
        &mut self.0
    }
}

const ASIC: u8 = 0x48;
const ASIC_CONTROL: u8 = 0x80;
const ASIC_POWER: u8 = 0x82;
const ASIC_VID: u8 = 0x90;
/// ASIC_CONTROL: sets ASIC_BOOTED.
const ASIC_SET_BOOTED: u8 = 1 << 1;
/// ASIC_CONTROL: cuts the power. The BIOS's SMI handler sets it when the OS asks for soft off.
const ASIC_POWER_OFF: u8 = 1 << 6;
/// ASIC_POWER: the board has booted since it was plugged in.
const ASIC_BOOTED: u8 = 1 << 0;
/// ASIC_POWER: someone switched the board on. Without it the firmware goes back to soft off.
const ASIC_SWITCHED_ON: u8 = 1 << 1;
/// The CPU's VID pins in bits 4:0, VRM 9.0 code 01110 for a 1.500 V
/// Northwood: firmware checks the measured Vcore against it.
const VID_1V500: u8 = 0x0e;

/// ASUS's own chip, which keeps its power state in standby and resets the
/// board. While it says that the board has not booted yet, JumperFree goes
/// to safe mode and asks for the CPU speed.
struct Asic([u8; 256]);

impl Asic {
    fn new() -> Asic {
        let mut r = [0; 256];
        r[ASIC_POWER as usize] = ASIC_SWITCHED_ON;
        r[ASIC_VID as usize] = VID_1V500;
        Asic(r)
    }

    fn booted(&self) -> u8 {
        self.0[ASIC_POWER as usize] & ASIC_BOOTED
    }
}

impl Chip for Asic {
    fn read(&mut self, reg: u8) -> u8 {
        self.0[reg as usize]
    }

    fn write(&mut self, reg: u8, v: u8) {
        self.0[reg as usize] = v;
        if reg == ASIC_CONTROL && v & ASIC_SET_BOOTED != 0 {
            self.0[ASIC_POWER as usize] |= ASIC_BOOTED;
        }
    }

    fn reset(&mut self) {
        let booted = self.booted();
        *self = Asic::new();
        self.0[ASIC_POWER as usize] |= booted;
    }

    fn state(&mut self) -> &mut [u8] {
        &mut self.0
    }

    fn powers_off(&self) -> bool {
        self.0[ASIC_CONTROL as usize] & ASIC_POWER_OFF != 0
    }

    fn standby(&self) -> Option<(&'static str, Vec<u8>)> {
        Some(("standby.bin", vec![self.booted()]))
    }

    fn restore_standby(&mut self, data: &[u8]) {
        self.0[ASIC_POWER as usize] |= data.first().map_or(0, |b| b & ASIC_BOOTED);
    }
}

/// The ASB100 "Bach" hardware monitor, a Winbond W83781D work-alike, and
/// the LM75-style temperature sensor behind it.
const ASB100: u8 = 0x2d;
const ASB100_TEMP2: u8 = 0x49;

/// Its registers as a healthy board reads them (W83781D datasheet register
/// map; Linux's asb100 driver for the ASUS IDs): Vcore 1.5 V, 3.3 V, 5 V
/// and 12 V in range, 40 C, three fans near 5000 RPM with a divisor of 2.
fn asb100() -> [u8; 256] {
    let mut r = [0; 256];
    for (reg, v) in [
        (0x20, 0x5d),
        (0x21, 0x5d),
        (0x22, 0xd0),
        (0x23, 0xbb),
        (0x24, 0xc8),
        (0x25, 0x60),
        (0x26, 0x60),
        (0x27, 40),
        (0x28, 0x90),
        (0x29, 0x90),
        (0x2a, 0x90),
        (0x40, 0x01),
        (0x47, 0x5e),
        (0x48, ASB100),
        (0x4a, 0x01),
        (0x4b, 0x44),
        (0x4e, 0x80),
        (0x4f, 0x06),
        (0x58, 0x31),
    ] {
        r[reg] = v;
    }
    r
}

const CLOCK_GEN: u8 = 0x69;
const CLOCK_GEN_BYTES: u8 = 23;
/// Firmware finds the bus speed by looking up the PLL divider bytes 11-14 in
/// its frequency table, here the 100 MHz entry.
const DIVIDERS: usize = 11;
const DIVIDERS_100MHZ: [u8; 4] = [0x8e, 0xbb, 0x39, 0x38];
/// It picks the table by the read-only bytes 15-16: 0x44 0x5X is the chip
/// whose table covers 100 to 132 MHz.
const CHIP_ID: usize = 15;
const CHIP_ID_BYTES: [u8; 2] = [0x44, 0x50];

/// The clock generator, which JumperFree programs to set the front side bus.
/// A reset does not reach it, so it keeps the speed.
struct ClockGen([u8; 256]);

impl ClockGen {
    fn new() -> ClockGen {
        let mut r = [0; 256];
        r[DIVIDERS..DIVIDERS + 4].copy_from_slice(&DIVIDERS_100MHZ);
        r[CHIP_ID..CHIP_ID + 2].copy_from_slice(&CHIP_ID_BYTES);
        ClockGen(r)
    }
}

impl Chip for ClockGen {
    fn read(&mut self, reg: u8) -> u8 {
        self.0[reg as usize]
    }

    fn write(&mut self, reg: u8, v: u8) {
        if !(CHIP_ID..CHIP_ID + 2).contains(&(reg as usize)) {
            self.0[reg as usize] = v;
        }
    }

    fn block_len(&self) -> Option<u8> {
        Some(CLOCK_GEN_BYTES)
    }

    fn state(&mut self) -> &mut [u8] {
        &mut self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spd_describes_256_mib_as_one_rank_of_13_row_bits() {
        let s = spd_sdram(256 * MIB, 1);
        assert_eq!((s[2], s[3], s[4], s[5], s[31]), (0x04, 13, 10, 1, 0x40));
        assert_eq!(s[63], s[..63].iter().fold(0u8, |a, &b| a.wrapping_add(b)));
    }

    #[test]
    fn ram_has_to_fit_in_three_dimms() {
        let memory = SPEC.memory;
        assert_eq!(memory.split(768), [512, 256]);
        assert_eq!(memory.split(1536), [512; 3]);
        for modules in [vec![], vec![32], vec![96], vec![1024], vec![64; 4]] {
            assert!(memory.check(&modules).is_err(), "{modules:?}");
        }
        assert!(memory.check(&[64, 512, 128]).is_ok());
        assert_eq!((ranks(512), ranks(128)), ((256 * MIB, 2), (128 * MIB, 1)));
    }

    #[test]
    fn pci_interrupts_match_the_pir_table_of_bios_1012() {
        let links = |dev| [1, 2, 3, 4].map(|pin| pirq(slot(dev), pin).unwrap());
        assert_eq!(links(9), [5, 6, 7, 4]);
        assert_eq!(links(12), [4, 5, 6, 7]);
        assert_eq!(links(14), [2, 3, 0, 1]);
        assert_eq!(pirq(Bdf::new(AGP_BUS, 0, 0), 1), Some(0));
        assert_eq!(pirq(Bdf::new(0, ich2::DEVICE, ich2::AC97), 2), Some(1));
    }

    #[test]
    fn the_asic_remembers_a_boot_over_resets_and_in_standby() {
        let mut a = Asic::new();
        a.write(ASIC_CONTROL, ASIC_SET_BOOTED);
        a.reset();
        assert_eq!(a.read(ASIC_POWER), ASIC_SWITCHED_ON | ASIC_BOOTED);
        let (_, standby) = a.standby().unwrap();
        let mut b = Asic::new();
        b.restore_standby(&standby);
        assert_eq!(b.read(ASIC_POWER), ASIC_SWITCHED_ON | ASIC_BOOTED);
    }

    #[test]
    fn the_asic_cuts_the_power_when_the_firmware_asks() {
        let mut a = Asic::new();
        a.write(ASIC_CONTROL, 0x80);
        assert!(!a.powers_off());
        a.write(ASIC_CONTROL, 0xc0);
        assert!(a.powers_off());
    }

    #[test]
    fn the_clock_generators_id_survives_writes() {
        let mut c = ClockGen::new();
        c.write(CHIP_ID as u8, 0);
        assert_eq!(c.read(CHIP_ID as u8), CHIP_ID_BYTES[0]);
    }
}
