//! ABIT BP6: an Intel 440BX and PIIX4E board with an I/O APIC and two PPGA
//! Socket 370s, for Celerons that Intel never meant to work in pairs. It runs
//! ABIT's Award BIOS. Which chips are on the board and where follow 86Box's
//! BP6 machine (m_at_socket370.c, by the 86Box authors) and the BIOS's $PIR
//! and MP tables.

use x86::cpuid::Model;

use crate::board::{Board, Parts, Slots, Sound};
use crate::boards::{self, BoardModel, Config, MemorySlots, SlotKind, Spec, w83627thf::HardwareMonitor};
use crate::chipset::i440::{self, HostBridge};
use crate::chipset::piix4;
use crate::core::Core;
use crate::device::{Claims, Device, Devices, Io};
use crate::display::{self, Gpu};
use crate::flash::{self, Flash};
use crate::hpt366;
use crate::i8042::I8042;
use crate::interrupts::Interrupts;
use crate::legacy::{Floppies, SerialPorts, SystemTimer};
use crate::pci::{self, Bdf};
use crate::pci_bus::PciBus;
use crate::roms::Rom;
use crate::rtc::Rtc;
use crate::smbus;
use crate::storage::{Drives, Ide};
use crate::super_io::{self, ParallelPort, SuperIo};
use crate::uart::Uart;
use crate::usb_host::UsbHost;

pub(crate) const SPEC: Spec = Spec {
    id: "abit-bp6",
    short: "bp6",
    name: "ABIT BP6",
    chipset: "Intel 440BX",
    roms: &[Rom { name: "RU", len: 0x4_0000, sha256: "6aa88d185cfee0d7ca4f45404464feaef5ef2165f3cd65adc34ed7d43d94f640" }],
    cpus: &[Model::Celeron],
    sockets: 2,
    memory: MemorySlots::Dimms { count: 3, smallest: 32, largest: 256 },
    slots: &[
        boards::slot("agp", "AGP", SlotKind::Agp),
        boards::slot("pci1", "PCI 1", SlotKind::Pci),
        boards::slot("pci2", "PCI 2", SlotKind::Pci),
        boards::slot("pci3", "PCI 3", SlotKind::Pci),
        boards::slot("pci4", "PCI 4", SlotKind::Pci),
        boards::slot("pci5", "PCI 5", SlotKind::Pci),
    ],
    serial_ports: 2,
    onboard_sound: false,
    free_usb_ports: 1,
};

const HOST: usize = 0;
const ISA: usize = 1;
const IDE: usize = 2;
const USB: usize = 3;
const PM: usize = 4;
const AGP_BRIDGE: usize = 5;
const HPT366_0: usize = 6;
const HPT366_1: usize = 7;
const AGP_BUS: u8 = 1;
const SOUTH_BRIDGE_DEVICE: u8 = 7;
const HPT366_DEVICE: u8 = 0x13;

const SLOTS: Slots = Slots { sound: Sound::None, pci: &[slot(15), slot(13), slot(11), slot(9), slot(17)] };

const fn slot(dev: u8) -> Bdf {
    Bdf::new(0, dev, 0)
}

/// The BIOS's $PIR table. The two halves of the HPT366 share a line.
fn pirq(at: Bdf, pin: u8) -> Option<usize> {
    let first = match (at.bus, at.dev) {
        (0, HPT366_DEVICE) => return Some([2, 2, 0, 1][pin as usize - 1]),
        (0, 9 | 17) => 3,
        (0, 11) => 2,
        (0, 13) => 1,
        _ => 0,
    };
    Some((first + pin as usize - 1) & 3)
}

/// The BIOS restarts the board by writing here.
const RESET_PORTS: std::ops::Range<u16> = 0xd90..0xd94;

struct ResetPort;

impl Device for ResetPort {
    fn name(&self) -> &'static str {
        "BP6 reset port"
    }

    fn claims(&self, _pci: &PciBus, c: &mut Claims) {
        c.ports(0, RESET_PORTS);
    }

    fn io_write8(&mut self, _at: Io, _v: u8, core: &mut Core) {
        core.reset_requested = true;
    }
}

pub(crate) fn build(cfg: Config) -> Board {
    let interrupts = Interrupts::new(cfg.local_apics());
    let mut core = Core::new(cfg.ram_bytes(), cfg.bios, interrupts, PciBus::new(piix4::wiring(ISA, pirq)));
    core.flash = Some(Flash::new(flash::WINBOND_W29C020));
    let mut d = Devices::default();

    d.add_pci(&mut core, Bdf::new(0, 0, 0), i440::i440bx_after_reset(&cfg.memory), |f| HostBridge::i440bx_with_bios(f, AGP_BRIDGE, &cfg.memory));
    let south = |func| Bdf::new(0, SOUTH_BRIDGE_DEVICE, func);
    let reset: Vec<piix4::ResetConfig> = vec![
        (ISA, piix4::isa_bridge),
        (IDE, piix4::ide),
        (USB, piix4::usb),
        (PM, piix4::power_management),
        (HPT366_0, hpt366::first_channel),
        (HPT366_1, hpt366::second_channel),
    ];
    d.add_pci(&mut core, south(piix4::ISA), piix4::isa_bridge(), |_| piix4::IsaBridge::new(reset));
    let ide = d.add_pci(&mut core, south(piix4::IDE), piix4::ide(), Ide::new);
    let usb = d.add_pci(&mut core, south(piix4::USB), piix4::usb(), |f| UsbHost::new(f, cfg.usb_keyboard).with_legacy_support());
    let pm = d.add_pci(&mut core, south(piix4::PM), piix4::power_management(), piix4::PowerManagement::new);
    d.add(piix4::Smbus::new(PM, smbus::dimms(&cfg.memory)));
    let agp_bridge = core.pci.add_bridge(Bdf::new(0, 1, 0), pci::i440bx_agp_bridge(), AGP_BUS);
    assert_eq!((HOST, AGP_BRIDGE), (0, agp_bridge));
    d.add_pci(&mut core, Bdf::new(0, HPT366_DEVICE, 0), hpt366::first_channel(), hpt366::Channel::new);
    d.add_pci(&mut core, Bdf::new(0, HPT366_DEVICE, 1), hpt366::second_channel(), hpt366::Channel::new);

    let timer = d.add(SystemTimer::with_delay_port(0xe1));
    let rtc = d.add(Rtc::ich());
    let floppies = d.add(Floppies::default());
    d.get_mut(floppies).fdc.add_drive(0);
    let serial = d.add(SerialPorts((0..2).map(|_| Uart::new(Box::new(std::io::sink()))).collect()));
    // Its index and data ports are unused registers of the floppy controller.
    d.add(SuperIo::new(&super_io::W83977EF));
    d.add(ParallelPort::default());
    d.add(HardwareMonitor::w83782d());
    d.add(ResetPort);
    let keyboard = d.add(I8042::amikey2());

    let agp_slot = Bdf::new(AGP_BUS, 0, 0);
    let display = match cfg.gpu {
        Gpu::StdVga => {
            let (config, make) = display::stdvga(cfg.vgabios);
            d.add_pci(&mut core, agp_slot, config, make)
        }
        Gpu::Radeon(card) => {
            let (config, make) = display::radeon(card);
            d.add_pci(&mut core, agp_slot, config, make)
        }
    };
    let parts = Parts {
        timer,
        rtc,
        floppies: Some(floppies),
        serial,
        keyboard: Some(keyboard),
        battery: None,
        drives: Drives::parallel(ide, cfg.cdrom_drive),
        usb,
        printer_usb: usb,
        pm: pm.index(),
        display,
        sound: None,
        nics: Vec::new(),
        watchdog: false,
    };
    let mut board = Board::assemble(BoardModel::AbitBp6, d, core, parts, SLOTS, None);
    board.reset();
    board
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pci_interrupts_match_the_pir_table_of_the_bios() {
        let links = |dev| [1, 2, 3, 4].map(|pin| pirq(slot(dev), pin).unwrap());
        assert_eq!([15, 13, 11, 9, 17].map(links), [[0, 1, 2, 3], [1, 2, 3, 0], [2, 3, 0, 1], [3, 0, 1, 2], [3, 0, 1, 2]]);
        assert_eq!(links(HPT366_DEVICE), [2, 2, 0, 1]);
        assert_eq!(links(SOUTH_BRIDGE_DEVICE), [0, 1, 2, 3]);
        assert_eq!(pirq(Bdf::new(AGP_BUS, 0, 0), 1), Some(0));
    }
}
