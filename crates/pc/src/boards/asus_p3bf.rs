//! ASUS P3B-F: an Intel 440BX and PIIX4E board for Slot 1 Pentium IIs and
//! IIIs on a 100 MHz bus. It runs ASUS's Award BIOS. Which chips are on the
//! board, where they sit on the PCI and SMBus and what their registers read
//! after a reset follow 86Box's P3B-F machine (m_at_slot1.c, hwm_lm78.c and
//! clock_ics9xxx.c, by Miran Grca, RichardG and the 86Box authors).

use x86::cpuid::Model;

use crate::board::{Board, Parts, Slots, Sound};
use crate::boards::{self, BoardModel, Config, MemorySlots, SlotKind, Spec};
use crate::chipset::i440::{self, HostBridge};
use crate::chipset::piix4;
use crate::core::Core;
use crate::device::Devices;
use crate::display::{self, Gpu};
use crate::flash::{self, Flash};
use crate::i8042::I8042;
use crate::interrupts::Interrupts;
use crate::legacy::{Floppies, SerialPorts, SystemTimer};
use crate::pci::{self, Bdf};
use crate::pci_bus::PciBus;
use crate::roms::Rom;
use crate::rtc::Rtc;
use crate::smbus::{self, Chip, Registers};
use crate::storage::Ide;
use crate::super_io::{self, ParallelPort, SuperIo};
use crate::uart::Uart;
use crate::usb_host::UsbHost;

pub(crate) const SPEC: Spec = Spec {
    id: "asus-p3b-f",
    short: "p3bf",
    name: "ASUS P3B-F",
    roms: &[Rom { name: "1008.004", len: 0x4_0000, sha256: "423abf7157c8a04f0922c0a1b44fee87575e21bfa201111aeb5ace94db1e923c" }],
    cpus: &[Model::PentiumIII, Model::PentiumII],
    memory: MemorySlots::Dimms { count: 4, smallest: 32, largest: 256 },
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
const ISA: usize = 1;
const IDE: usize = 2;
const USB: usize = 3;
const PM: usize = 4;
const AGP_BRIDGE: usize = 5;
const AGP_BUS: u8 = 1;
const SOUTH_BRIDGE_DEVICE: u8 = 4;

const SLOTS: Slots = Slots { sound: Sound::None, pci: &[slot(12), slot(11), slot(10), slot(9), slot(13), slot(14)] };

const fn slot(dev: u8) -> Bdf {
    Bdf::new(0, dev, 0)
}

/// Each slot starts one PIRQ further on than the slot above it (the BIOS's $PIR table).
fn pirq(at: Bdf, pin: u8) -> Option<usize> {
    let first = match (at.bus, at.dev) {
        (0, 9 | 13) => 3,
        (0, 10 | 14) => 2,
        (0, 11) => 1,
        _ => 0,
    };
    Some((first + pin as usize - 1) & 3)
}

pub(crate) fn build(cfg: Config) -> Board {
    let mut core = Core::new(cfg.ram_bytes(), cfg.bios, Interrupts::without_ioapic(cfg.apic), PciBus::new(piix4::wiring(ISA, pirq)));
    core.flash = Some(Flash::new(flash::SST_39SF020));
    let mut d = Devices::default();

    d.add_pci(&mut core, Bdf::new(0, 0, 0), i440::i440bx_after_reset(&cfg.memory), |f| HostBridge::i440bx_with_bios(f, AGP_BRIDGE, &cfg.memory));
    let south = |func| Bdf::new(0, SOUTH_BRIDGE_DEVICE, func);
    let reset: Vec<piix4::ResetConfig> =
        vec![(ISA, piix4::isa_bridge), (IDE, piix4::ide), (USB, piix4::usb), (PM, piix4::power_management)];
    d.add_pci(&mut core, south(piix4::ISA), piix4::isa_bridge(), |_| piix4::IsaBridge::new(reset));
    let ide = d.add_pci(&mut core, south(piix4::IDE), piix4::ide(), Ide::new);
    if cfg.cdrom_drive {
        d.get_mut(ide).ide.attach_cdrom(1, 0, None);
    }
    let usb = d.add_pci(&mut core, south(piix4::USB), piix4::usb(), |f| UsbHost::new(f, cfg.usb_keyboard).with_legacy_support());
    let pm = d.add_pci(&mut core, south(piix4::PM), piix4::power_management(), piix4::PowerManagement::new);
    d.add(piix4::Smbus::new(PM, chips(cfg.cpu, &cfg.memory)));
    let agp_bridge = core.pci.add_bridge(Bdf::new(0, 1, 0), pci::i440bx_agp_bridge(), AGP_BUS);
    assert_eq!((HOST, AGP_BRIDGE), (0, agp_bridge));

    let timer = d.add(SystemTimer::with_delay_port(0xe1));
    let rtc = d.add(Rtc::ich());
    let floppies = d.add(Floppies::default());
    d.get_mut(floppies).fdc.add_drive(0);
    let serial = d.add(SerialPorts((0..2).map(|_| Uart::new(Box::new(std::io::sink()))).collect()));
    // Its index and data ports are unused registers of the floppy controller.
    d.add(SuperIo::new(&super_io::W83977EF));
    d.add(ParallelPort::default());
    let keyboard = d.add(I8042::amikey2());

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
        watchdog: false,
    };
    let mut board = Board::assemble(BoardModel::AsusP3bF, d, core, parts, SLOTS, None);
    board.reset();
    board
}

fn chips(cpu: Model, memory: &[u32]) -> Vec<(u8, Box<dyn Chip>)> {
    let mut chips: Vec<(u8, Box<dyn Chip>)> = vec![
        (MONITOR, Box::new(Monitor(monitor_registers(cpu)))),
        (SENSOR1, Box::new(Sensor::new())),
        (SENSOR2, Box::new(Registers([TEMPERATURE; 256]))),
        (CLOCK_GEN, Box::new(ClockGen::new())),
    ];
    chips.extend(smbus::dimms(memory));
    chips
}

/// The AS99127F hardware monitor, ASUS's relative of the Winbond W83781D.
const MONITOR: u8 = 0x2d;
/// Its two outside temperature sensors, each at an address of its own like an LM75.
const SENSOR1: u8 = 0x48;
const SENSOR2: u8 = 0x49;
const TEMPERATURE: u8 = 30;

const BANK: u8 = 0x4e;
const VENDOR_ID: u8 = 0x4f;
/// BANK: VENDOR_ID reads the ID's upper byte.
const VENDOR_HIGH: u8 = 1 << 7;
const ASUS_ID: [u8; 2] = 0x12c3u16.to_be_bytes();

const FAN_RPM: u32 = 3000;

struct Monitor([u8; 256]);

impl Monitor {
    /// Software picks the divisor that keeps a fan's count within a byte.
    fn fan_count(&self, fan: u8) -> u8 {
        let divisor = match fan {
            0 => self.0[0x47] >> 4 & 3,
            1 => self.0[0x47] >> 6,
            _ => self.0[0x4b] >> 6,
        };
        (1_350_000 / (FAN_RPM << divisor)).min(255) as u8
    }
}

/// The registers of a healthy board, with the CPU's own core voltage. One
/// voltage step is 16 mV.
fn monitor_registers(cpu: Model) -> [u8; 256] {
    let mut r = [0; 256];
    // The VID pins for 2.00 V and 1.70 V (VRM 8.4).
    let (vcore_mv, vid) = if cpu == Model::PentiumII { (2000, 0x01) } else { (1700, 0x07) };
    r[0xc0..0xe0].fill(0xff);
    for (reg, v) in [
        (0x20, (vcore_mv / 16) as u8),
        (0x22, 0xce),
        (0x23, 0xb9),
        (0x24, 0xbd),
        (0x25, 0xbd),
        (0x26, 0xcf),
        (0x27, TEMPERATURE),
        (0x40, 0x08),
        (0x46, 0x40),
        (0x47, 0x50 | vid),
        (0x48, MONITOR),
        (0x49, 0x20),
        (0x4a, 0x01),
        (0x4b, 0x44),
        (0x4d, 0x15),
        (BANK as usize, VENDOR_HIGH),
        (0x56, 0xff),
        (0x57, 0xff),
        (0x58, 0x31),
        (0x59, 0x8f),
        (0x5a, 0x8f),
        (0x5b, 0x2a),
        (0x5c, 0xe0),
        (0x5d, 0x48),
        (0x5e, 0xe2),
        (0x5f, 0x1f),
    ] {
        r[reg] = v;
    }
    r
}

impl Chip for Monitor {
    fn read(&mut self, reg: u8) -> u8 {
        let bank = self.0[BANK as usize];
        match (reg, bank & 7) {
            (VENDOR_ID, _) => ASUS_ID[(bank & VENDOR_HIGH == 0) as usize],
            (0x50..=0x57, 1 | 2) => if reg == 0x50 { TEMPERATURE } else { 0 },
            (0x28..=0x2a, _) => self.fan_count(reg - 0x28),
            _ => self.0[reg as usize],
        }
    }

    fn write(&mut self, reg: u8, v: u8) {
        // The measurements and the CPU's VID pins are inputs.
        match reg {
            0x20..=0x2a | 0x58 => {}
            0x47 => self.0[0x47] = v & 0xf0 | self.0[0x47] & 0x0f,
            _ => self.0[reg as usize] = v,
        }
    }

    fn state(&mut self) -> &mut [u8] {
        &mut self.0
    }
}

/// Registers of the first sensor's address from here on are ASUS's own.
const OWN: usize = 0x80;
const CLOCK_RESET: u8 = 0x81;
/// CLOCK_RESET: clear, it resets the board.
const NO_RESET: u8 = 1 << 4;
const OUTPUTS: u8 = 0x87;
/// OUTPUTS: wired to the board's reset line.
const RESET_LINE: u8 = 1 << 0;

struct Sensor {
    regs: [u8; 256],
    reset: bool,
}

impl Sensor {
    fn new() -> Sensor {
        let mut regs = [0; 256];
        regs[..OWN].fill(TEMPERATURE);
        for (reg, v) in [(0x80, 0x88), (CLOCK_RESET, NO_RESET), (0x83, 0x02), (0x84, 0x01), (0x85, 0x1f), (0x86, 0x2f)] {
            regs[reg as usize] = v;
        }
        Sensor { regs, reset: false }
    }
}

impl Chip for Sensor {
    fn read(&mut self, reg: u8) -> u8 {
        self.regs[reg as usize]
    }

    fn write(&mut self, reg: u8, v: u8) {
        self.regs[reg as usize] = v;
        self.reset |= (reg == CLOCK_RESET && v & NO_RESET == 0) || (reg == OUTPUTS && v & RESET_LINE != 0);
    }

    fn resets_board(&mut self) -> bool {
        std::mem::take(&mut self.reset)
    }

    fn reset(&mut self) {
        self.regs[CLOCK_RESET as usize] |= NO_RESET;
        self.regs[OUTPUTS as usize] &= !RESET_LINE;
    }

    fn state(&mut self) -> &mut [u8] {
        &mut self.regs
    }
}

/// The ICS9250-08 clock generator, which sets the bus speed. A reset does
/// not reach it.
const CLOCK_GEN: u8 = 0x69;
const CLOCK_GEN_BYTES: usize = 6;

struct ClockGen([u8; CLOCK_GEN_BYTES]);

impl ClockGen {
    fn new() -> ClockGen {
        ClockGen([0x00, 0xff, 0xff, 0xff, 0x6d, 0xbf])
    }
}

impl Chip for ClockGen {
    fn read(&mut self, reg: u8) -> u8 {
        self.0.get(reg as usize).copied().unwrap_or(0)
    }

    fn write(&mut self, reg: u8, v: u8) {
        if let Some(r) = self.0.get_mut(reg as usize) {
            *r = v;
        }
    }

    fn block_len(&self) -> Option<u8> {
        Some(CLOCK_GEN_BYTES as u8)
    }

    fn state(&mut self) -> &mut [u8] {
        &mut self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pci_interrupts_match_the_pir_table_of_bios_1008() {
        let links = |dev| [1, 2, 3, 4].map(|pin| pirq(slot(dev), pin).unwrap());
        assert_eq!([9, 10, 11, 12, 13, 14].map(links), [[3, 0, 1, 2], [2, 3, 0, 1], [1, 2, 3, 0], [0, 1, 2, 3], [3, 0, 1, 2], [2, 3, 0, 1]]);
        assert_eq!(links(SOUTH_BRIDGE_DEVICE), [0, 1, 2, 3]);
        assert_eq!(pirq(Bdf::new(AGP_BUS, 0, 0), 1), Some(0));
    }

    #[test]
    fn the_monitor_shows_the_cpus_voltage_and_asus_id() {
        let mut m = Monitor(monitor_registers(Model::PentiumII));
        assert_eq!((m.read(0x20), m.read(0x47) & 0xf), (125, 1));
        m.write(0x20, 0);
        assert_eq!(m.read(0x20), 125);
        assert_eq!(m.read(VENDOR_ID), 0x12);
        m.write(BANK, 0);
        assert_eq!(m.read(VENDOR_ID), 0xc3);
    }

    #[test]
    fn a_fans_count_follows_its_divisor() {
        let mut m = Monitor(monitor_registers(Model::PentiumIII));
        assert_eq!(m.read(0x28), 225);
        m.write(0x47, 0xa0);
        assert_eq!((m.read(0x28), m.read(0x29)), (112, 112));
    }

    #[test]
    fn the_monitor_can_reset_the_board_once() {
        let mut s = Sensor::new();
        s.write(OUTPUTS, 0x02);
        assert!(!s.resets_board());
        s.write(OUTPUTS, 0x03);
        assert!(s.resets_board() && !s.resets_board());
    }
}
