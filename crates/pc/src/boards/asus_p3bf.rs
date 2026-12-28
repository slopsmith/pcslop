//! ASUS P3B-F: an Intel 440BX and PIIX4E board for Slot 1 Pentium IIs and
//! IIIs on a 100 MHz bus. It runs ASUS's Award BIOS. Which chips are on the
//! board, where they sit on the PCI and SMBus and what their registers read
//! after a reset follow 86Box's P3B-F machine (m_at_slot1.c and clock_ics9xxx.c,
//! by Miran Grca, RichardG and the 86Box authors).

use x86::cpuid::Model;

use crate::board::{Board, Parts, Slots, Sound};
use crate::boards::{self, as99127f, clock_gen, BoardModel, Config, MemorySlots, SlotKind, Spec};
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
use crate::smbus::{self, Chip};
use crate::storage::{Drives, Ide};
use crate::super_io::{self, ParallelPort, SuperIo};
use crate::uart::Uart;
use crate::usb_host::UsbHost;

pub(crate) const SPEC: Spec = Spec {
    id: "asus-p3b-f",
    short: "p3bf",
    name: "ASUS P3B-F",
    chipset: "Intel 440BX",
    roms: &[Rom { name: "1008.004", len: 0x4_0000, sha256: "423abf7157c8a04f0922c0a1b44fee87575e21bfa201111aeb5ace94db1e923c" }],
    cpus: &[Model::PentiumIII, Model::PentiumII],
    sockets: 1,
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
    onboard_sound: false,
    free_usb_ports: 1,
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
    let interrupts = Interrupts::without_ioapic(cfg.local_apics());
    let mut core = Core::new(cfg.ram_bytes(), cfg.bios, interrupts, PciBus::new(piix4::wiring(ISA, pirq)));
    core.flash = Some(Flash::new(flash::SST_39SF020));
    let mut d = Devices::default();

    d.add_pci(&mut core, Bdf::new(0, 0, 0), i440::i440bx_after_reset(&cfg.memory), |f| HostBridge::i440bx_with_bios(f, AGP_BRIDGE, &cfg.memory));
    let south = |func| Bdf::new(0, SOUTH_BRIDGE_DEVICE, func);
    let reset: Vec<piix4::ResetConfig> =
        vec![(ISA, piix4::isa_bridge), (IDE, piix4::ide), (USB, piix4::usb), (PM, piix4::power_management)];
    d.add_pci(&mut core, south(piix4::ISA), piix4::isa_bridge(), |_| piix4::IsaBridge::new(reset));
    let ide = d.add_pci(&mut core, south(piix4::IDE), piix4::ide(), Ide::new);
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
    let mut board = Board::assemble(BoardModel::AsusP3bF, d, core, parts, SLOTS, None);
    board.reset();
    board
}

fn chips(cpu: Model, memory: &[u32]) -> Vec<(u8, Box<dyn Chip>)> {
    let mut chips = vec![clock_gen::chip()];
    // The VID pins for 2.00 V and 1.70 V (VRM 8.4).
    let (vcore_mv, vid) = if cpu == Model::PentiumII { (2000, 0x01) } else { (1700, 0x07) };
    chips.extend(as99127f::chips(vcore_mv, vid));
    chips.extend(smbus::dimms(memory));
    chips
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
}
