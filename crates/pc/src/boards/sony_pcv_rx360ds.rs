//! Sony VAIO PCV-RX360DS: ASUS's CUSL-LV board with an Intel 815E for
//! Socket 370 Pentium IIIs, PC133 SDRAM and a network chip. It runs Sony's
//! version of ASUS's Award BIOS. The internal graphics and the FireWire
//! controller are left out.

use x86::cpuid::Model;

use crate::board::{Ac97Model, Board, Parts, Slots, Sound};
use crate::boards::{self, clock_gen, w83627thf::HardwareMonitor, BoardModel, Config, MemorySlots, SlotKind, Spec};
use crate::chipset::i815::{self, Mch};
use crate::chipset::ich2::{self, Lpc, Smbus};
use crate::core::Core;
use crate::device::Devices;
use crate::display::{self, Gpu};
use crate::flash::{self, Flash};
use crate::i8042::I8042;
use crate::interrupts::Interrupts;
use crate::legacy::{Floppies, SerialPorts, SystemTimer};
use crate::nic;
use crate::pci::Bdf;
use crate::pci_bus::PciBus;
use crate::roms::Rom;
use crate::rtc::Rtc;
use crate::smbus::{self, Chip};
use crate::storage::{Drives, Ide};
use crate::super_io::{self, ParallelPort, SuperIo};
use crate::uart::Uart;
use crate::usb_host::UsbHost;

pub(crate) const SPEC: Spec = Spec {
    id: "sony-pcv-rx360ds",
    short: "rx360ds",
    name: "Sony VAIO PCV-RX360DS",
    chipset: "Intel 815E",
    roms: &[Rom { name: "1004", len: 0x4_0000, sha256: "11d251282194fab15fb133e4c538bc620a6090137c95cbf2201a553d72c7b0c3" }],
    cpus: &[Model::PentiumIIIFsb133],
    sockets: 1,
    memory: MemorySlots::Dimms { count: 2, smallest: 64, largest: 256 },
    slots: &[
        boards::slot("agp", "AGP", SlotKind::Agp),
        boards::slot("lan", "Built-in LAN", SlotKind::Lan(nic::Model::Rtl8139)),
        boards::slot("pci1", "PCI 1", SlotKind::Pci),
        boards::slot("pci2", "PCI 2", SlotKind::Pci),
        boards::slot("pci3", "PCI 3", SlotKind::Pci),
    ],
    serial_ports: 2,
    onboard_sound: true,
    free_usb_ports: 3,
};

const HOST: usize = 0;
const LPC: usize = 1;
const AGP_BUS: u8 = 1;
const PCI_BUS: u8 = 2;

const SLOTS: Slots = Slots {
    sound: Sound::Onboard { at: Bdf::new(0, ich2::DEVICE, ich2::AC97), pin: 2, model: Ac97Model::Ich2Cs4299 },
    pci: &[slot(LAN), slot(9), slot(10), slot(11)],
};

/// The BIOS stops bus mastering here before it switches the board off.
const LAN: u8 = 14;
/// Realtek's prefix, for a machine that no cable is set up for.
const LAN_MAC: [u8; 6] = [0x00, 0xe0, 0x4c, 0x36, 0x00, 0x01];

const fn slot(dev: u8) -> Bdf {
    Bdf::new(PCI_BUS, dev, 0)
}

/// The BIOS's $PIR table.
fn pirq(at: Bdf, pin: u8) -> Option<usize> {
    let first = match (at.bus, at.dev) {
        (0, ich2::DEVICE) => return Some(ich2::own_pirq(at.func, pin)),
        (PCI_BUS, 5 | 9 | 13) => 1,
        (PCI_BUS, 10 | 14) => 2,
        (PCI_BUS, 11) => 3,
        _ => 0,
    };
    Some((first + pin as usize - 1) & 3)
}

pub(crate) fn build(cfg: Config) -> Result<Board, String> {
    let interrupts = Interrupts::new(cfg.local_apics());
    let mut core = Core::new(cfg.ram_bytes(), cfg.bios, interrupts, PciBus::new(ich2::wiring(LPC, pirq)));
    core.flash = Some(Flash::new(flash::SST_49LF002A));
    let mut d = Devices::default();

    // The GMCH also resets the AGP bridge, the last function of the chipset below.
    const AGP_BRIDGE: usize = 7;
    d.add_pci(&mut core, Bdf::new(0, 0, 0), i815::config_space(), |f| Mch::new(f, AGP_BRIDGE));
    let hub = |func| Bdf::new(0, ich2::DEVICE, func);
    let reset: Vec<ich2::ResetConfig> =
        vec![(LPC, ich2::lpc), (2, ich2::ide), (3, ich2::usb1), (4, ich2::smbus), (5, ich2::usb2), (6, ich2::hub_bridge)];
    d.add_pci(&mut core, hub(ich2::LPC), ich2::lpc(), |f| Lpc::new(&ich2::ICH2, f, reset));
    let ide = d.add_pci(&mut core, hub(ich2::IDE), ich2::ide(), Ide::new);
    let usb = d.add_pci(&mut core, hub(ich2::USB1), ich2::usb1(), |f| UsbHost::new(f, cfg.usb_keyboard).with_legacy_support());
    d.add_pci(&mut core, hub(ich2::SMBUS), ich2::smbus(), |f| Smbus::new(f, chips(&cfg.memory)));
    let printer_usb = d.add_pci(&mut core, hub(ich2::USB2), ich2::usb2(), |f| UsbHost::empty(f).with_legacy_support());
    core.pci.add_bridge(Bdf::new(0, ich2::HUB_BRIDGE_DEVICE, 0), ich2::hub_bridge(), PCI_BUS);
    let agp_bridge = core.pci.add_bridge(Bdf::new(0, i815::AGP_BRIDGE_DEVICE, 0), i815::agp_bridge(), AGP_BUS);
    assert_eq!((HOST, AGP_BRIDGE), (0, agp_bridge));

    let pm = d.add(ich2::PowerManagement::new(&ich2::ICH2, LPC));
    let timer = d.add(SystemTimer::with_delay_port(0xe1));
    let rtc = d.add(Rtc::ich());
    let floppies = d.add(Floppies::default());
    d.get_mut(floppies).fdc.add_drive(0);
    let serial = d.add(SerialPorts((0..2).map(|_| Uart::new(Box::new(std::io::sink()))).collect()));
    d.add(SuperIo::new(&super_io::W83627HF));
    d.add(HardwareMonitor::w83627hf());
    d.add(ParallelPort::default());
    d.add(ich2::Gpio::new(&ich2::ICH2, LPC));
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
        printer_usb,
        pm: pm.index(),
        display,
        sound: None,
        nics: Vec::new(),
        watchdog: false,
    };
    let mut board = Board::assemble(BoardModel::SonyPcvRx360ds, d, core, parts, SLOTS, None);
    board.add_ac97(None, Box::new(ac97::NullOut))?;
    board.add_onboard_lan(SLOTS.pci[0], nic::Model::Rtl8139, LAN_MAC);
    board.reset();
    Ok(board)
}

fn chips(memory: &[u32]) -> Vec<(u8, Box<dyn Chip>)> {
    let mut chips = vec![clock_gen::chip()];
    chips.extend(smbus::dimms(memory));
    chips
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pci_interrupts_match_the_pir_table_of_bios_1004() {
        let links = |dev| [1, 2, 3, 4].map(|pin| pirq(slot(dev), pin).unwrap());
        assert_eq!([9, 10, 11, LAN].map(links), [[1, 2, 3, 0], [2, 3, 0, 1], [3, 0, 1, 2], [2, 3, 0, 1]]);
        assert_eq!(pirq(Bdf::new(AGP_BUS, 0, 0), 1), Some(0));
        assert_eq!(pirq(Bdf::new(0, ich2::DEVICE, ich2::AC97), 2), Some(1));
    }
}
