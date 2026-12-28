//! ASUS A7V133: a VIA KT133A (VT8363A and VT82C686B) board for Socket A
//! Athlons. It runs ASUS's Award BIOS. The PCI layout comes from that BIOS's
//! interrupt routing table. The Promise IDE controller that some of these
//! boards have is left out.

use x86::cpuid::Model;

use crate::board::{Ac97Model, Board, Parts, Slots, Sound};
use crate::boards::{self, as99127f, clock_gen, BoardModel, Config, MemorySlots, SlotKind, Spec};
use crate::chipset::piix4::{ResetConfig, Smbus};
use crate::chipset::vt82c686::{self, IsaBridge, Monitor, PowerManagement, SuperIo};
use crate::chipset::vt8363::{self, NorthBridge};
use crate::core::Core;
use crate::device::Devices;
use crate::display::{self, Gpu};
use crate::flash::{self, Flash};
use crate::i8042::I8042;
use crate::interrupts::Interrupts;
use crate::legacy::{Floppies, SerialPorts, SystemTimer};
use crate::pci::Bdf;
use crate::pci_bus::PciBus;
use crate::roms::Rom;
use crate::rtc::Rtc;
use crate::smbus;
use crate::storage::{Drives, Ide};
use crate::super_io::ParallelPort;
use crate::uart::Uart;
use crate::usb_host::UsbHost;

pub(crate) const SPEC: Spec = Spec {
    id: "asus-a7v133",
    short: "a7v133",
    name: "ASUS A7V133",
    chipset: "VIA KT133A",
    roms: &[Rom { name: "1009", len: 0x4_0000, sha256: "8848137ecfb02ac8ce40952ed7baf573b05715523ea639bf7c7a9c42f73da8f2" }],
    cpus: &[Model::AthlonXp, Model::Athlon],
    sockets: 1,
    memory: MemorySlots::Dimms { count: 3, smallest: 32, largest: 512 },
    slots: &[
        boards::slot("agp", "AGP", SlotKind::Agp),
        boards::slot("pci1", "PCI 1", SlotKind::Pci),
        boards::slot("pci2", "PCI 2", SlotKind::Pci),
        boards::slot("pci3", "PCI 3", SlotKind::Pci),
        boards::slot("pci4", "PCI 4", SlotKind::Pci),
        boards::slot("pci5", "PCI 5", SlotKind::Pci),
    ],
    serial_ports: 2,
    onboard_sound: true,
    free_usb_ports: 3,
};

const HOST: usize = 0;
const ISA: usize = 1;
const IDE: usize = 2;
const USB: usize = 3;
const USB2: usize = 4;
const PM: usize = 5;
const AGP_BRIDGE: usize = 6;
const AUDIO: usize = 8;
const AGP_BUS: u8 = 1;
const SOUTH_BRIDGE_DEVICE: u8 = 4;

const SLOTS: Slots = Slots {
    sound: Sound::Onboard { at: Bdf::new(0, SOUTH_BRIDGE_DEVICE, vt82c686::AUDIO), pin: 3, model: Ac97Model::Via686 },
    pci: &[slot(12), slot(11), slot(10), slot(9), slot(13)],
};

const fn slot(dev: u8) -> Bdf {
    Bdf::new(0, dev, 0)
}

/// Each slot starts one PIRQ further on than the slot above it (the BIOS's $PIR table).
fn pirq(at: Bdf, pin: u8) -> Option<usize> {
    let first = match (at.bus, at.dev) {
        (0, 9 | 13) => 3,
        (0, 10) => 2,
        (0, 11) => 1,
        _ => 0,
    };
    Some((first + pin as usize - 1) & 3)
}

/// The clock multiplier as the CPU's pins encode it, for a 133 MHz bus.
fn multiplier_straps(cpu: Model) -> u8 {
    if cpu == Model::Athlon { 0b01110 } else { 0b00001 }
}

pub(crate) fn build(cfg: Config) -> Result<Board, String> {
    // The BIOS never touches the local APIC, so the Athlon has to start without it.
    let interrupts = Interrupts::without_ioapic(cfg.local_apics()).with_lapic_off();
    let mut core = Core::new(cfg.ram_bytes(), cfg.bios, interrupts, PciBus::new(vt82c686::wiring(ISA, pirq)));
    core.flash = Some(Flash::new(flash::SST_39SF020));
    let mut d = Devices::default();

    let straps = multiplier_straps(cfg.cpu);
    d.add_pci(&mut core, Bdf::new(0, 0, 0), vt8363::host_bridge(straps), |f| NorthBridge::new(f, AGP_BRIDGE, straps, &cfg.memory));
    let south = |func| Bdf::new(0, SOUTH_BRIDGE_DEVICE, func);
    let reset: Vec<ResetConfig> = vec![
        (ISA, vt82c686::isa_bridge),
        (IDE, vt82c686::ide),
        (USB, vt82c686::usb),
        (USB2, vt82c686::usb),
        (PM, vt82c686::power_management),
        (AUDIO, vt82c686::audio),
    ];
    d.add_pci(&mut core, south(vt82c686::ISA), vt82c686::isa_bridge(), |f| IsaBridge::new(f, SOUTH_BRIDGE_DEVICE, reset));
    let ide = d.add_pci(&mut core, south(vt82c686::IDE), vt82c686::ide(), Ide::new);
    let usb = d.add_pci(&mut core, south(vt82c686::USB), vt82c686::usb(), |f| UsbHost::new(f, cfg.usb_keyboard).with_legacy_support());
    let printer_usb = d.add_pci(&mut core, south(vt82c686::USB2), vt82c686::usb(), |f| UsbHost::empty(f).with_legacy_support());
    let pm = d.add_pci(&mut core, south(vt82c686::PM), vt82c686::power_management(), |f| PowerManagement::new(f, ISA));
    // The VID pins for 1.75 V.
    let mut chips = Vec::from(as99127f::chips(1750, 0x04));
    chips.push(clock_gen::chip());
    chips.extend(smbus::dimms(&cfg.memory));
    d.add(Smbus::new(PM, chips));
    d.add(Monitor::new(PM));
    d.add(SuperIo::new(ISA));
    let agp_bridge = core.pci.add_bridge(Bdf::new(0, 1, 0), vt8363::agp_bridge(), AGP_BUS);
    assert_eq!((HOST, AGP_BRIDGE), (0, agp_bridge));

    let timer = d.add(SystemTimer::with_delay_port(0xe1));
    let rtc = d.add(Rtc::ich());
    let floppies = d.add(Floppies::default());
    d.get_mut(floppies).fdc.add_drive(0);
    let serial = d.add(SerialPorts((0..2).map(|_| Uart::new(Box::new(std::io::sink()))).collect()));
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
        printer_usb,
        pm: pm.index(),
        display,
        sound: None,
        nics: Vec::new(),
        watchdog: false,
    };
    let mut board = Board::assemble(BoardModel::AsusA7V133, d, core, parts, SLOTS, None);
    board.add_ac97(None, Box::new(ac97::NullOut))?;
    assert_eq!(board.core.pci.cfg(AUDIO).read(0, 4), vt82c686::audio().read(0, 4));
    board.reset();
    Ok(board)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pci_interrupts_match_the_pir_table_of_bios_1009() {
        let links = |dev| [1, 2, 3, 4].map(|pin| pirq(slot(dev), pin).unwrap());
        assert_eq!([9, 10, 11, 12, 13].map(links), [[3, 0, 1, 2], [2, 3, 0, 1], [1, 2, 3, 0], [0, 1, 2, 3], [3, 0, 1, 2]]);
        assert_eq!(links(SOUTH_BRIDGE_DEVICE), [0, 1, 2, 3]);
        assert_eq!(pirq(Bdf::new(AGP_BUS, 0, 0), 1), Some(0));
    }
}
