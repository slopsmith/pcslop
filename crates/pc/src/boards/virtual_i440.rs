//! Virtual i440FX and i440BX boards, laid out like QEMU's "pc" machine and
//! run by SeaBIOS. No real board carries their optional parts.

use crate::acpi;
use crate::battery::PowerDevice;
use crate::board::{Battery, Board, Parts, Slots, Sound};
use crate::boards::{self, BoardModel, Config, MemorySlots, SlotKind, Spec};
use crate::chipset::{i440::HostBridge, piix};
use crate::core::Core;
use crate::device::Devices;
use crate::display::{self, Gpu};
use crate::fw_cfg::FwCfg;
use crate::hpet::Hpet;
use crate::i8042::I8042;
use crate::interrupts::Interrupts;
use crate::legacy::{DebugPort, Floppies, SerialPorts, SystemTimer};
use crate::pci::{self, Bdf};
use crate::pci_bus::PciBus;
use crate::pm::{self, PowerManagement};
use crate::rtc::Rtc;
use crate::seabios::SeaBios;
use crate::smc::Smc;
use crate::storage::{Drives, Ide};
use crate::uart::{PORTS, Uart};
use crate::usb_host::UsbHost;
use x86::cpuid::Model;

pub(crate) const FX: Spec = Spec {
    id: "virtual-i440fx",
    short: "fx",
    name: "virtual 440FX",
    chipset: "Intel 440FX",
    roms: &[],
    cpus: CPUS,
    sockets: 8,
    memory: MemorySlots::Any,
    slots: PCI_SLOTS,
    serial_ports: PORTS.len(),
    onboard_sound: false,
    free_usb_ports: 1,
};
pub(crate) const BX: Spec = Spec { id: "virtual-i440bx", short: "bx", name: "virtual 440BX", chipset: "Intel 440BX with AGP", slots: AGP_AND_PCI_SLOTS, ..FX };

const CPUS: &[Model] = &[Model::Pentium4, Model::Pentium4Fsb400, Model::Core2, Model::Celeron, Model::PentiumII, Model::PentiumIII, Model::PentiumIIIFsb133, Model::Athlon, Model::AthlonXp, Model::Athlon64];
const HOST: usize = 0;
const ISA: usize = 1;
const AGP_BUS: u8 = 1;
const SLOTS: Slots = Slots {
    sound: Sound::Slot(slot(4)),
    pci: &[slot(3), slot(5), slot(6), slot(8), slot(9), slot(10), slot(11), slot(12)],
};

const AGP_AND_PCI_SLOTS: &[boards::Slot] = &[
    boards::slot("agp", "AGP", SlotKind::Agp),
    boards::slot("video", "Video", SlotKind::Video),
    boards::slot("sound", "Sound", SlotKind::Sound),
    boards::slot("pci1", "PCI 1", SlotKind::Pci),
    boards::slot("pci2", "PCI 2", SlotKind::Pci),
    boards::slot("pci3", "PCI 3", SlotKind::Pci),
    boards::slot("pci4", "PCI 4", SlotKind::Pci),
    boards::slot("pci5", "PCI 5", SlotKind::Pci),
    boards::slot("pci6", "PCI 6", SlotKind::Pci),
    boards::slot("pci7", "PCI 7", SlotKind::Pci),
    boards::slot("pci8", "PCI 8", SlotKind::Pci),
];
const PCI_SLOTS: &[boards::Slot] = AGP_AND_PCI_SLOTS.split_at(1).1;

const fn slot(dev: u8) -> Bdf {
    Bdf::new(0, dev, 0)
}

pub(crate) fn build(cfg: Config) -> Board {
    let ram_bytes = cfg.ram_bytes();
    let agp = cfg.board == BoardModel::VirtualI440bx;
    let piix = if agp { 7 } else { 1 };
    let interrupts = Interrupts::new(cfg.local_apics());
    let mut core = Core::new(ram_bytes, cfg.bios, interrupts, PciBus::new(piix::wiring(ISA)));
    let mut d = Devices::default();

    let (host_cfg, host) = if agp {
        (pci::i440bx_host(ram_bytes), HostBridge::i440bx(HOST))
    } else {
        (pci::host_bridge(), HostBridge::i440fx(HOST))
    };
    let host = d.add_pci(&mut core, Bdf::new(0, 0, 0), host_cfg, |_| host);
    d.add_pci(&mut core, Bdf::new(0, piix, 0), pci::piix3_isa(), piix::IsaBridge::new);
    let timer = d.add(SystemTimer::default());
    let rtc = d.add(Rtc::default());
    if cfg.hpet {
        d.add(Hpet::default());
    }
    if let Some(osk) = cfg.smc_osk {
        d.add(Smc::new(Some(osk)));
    }
    let floppies = d.add(Floppies::default());
    let serial = d.add(SerialPorts(vec![Uart::new(Box::new(std::io::sink()))]));
    let keyboard = d.add(I8042::default());
    let power = d.add(PowerDevice::new(cfg.power));
    let fw_cfg = d.add(FwCfg::new());
    d.add(DebugPort(Box::new(std::io::stdout())));

    let ide = d.add_pci(&mut core, Bdf::new(0, piix, 1), pci::ide(cfg.ide), Ide::new);
    let usb = d.add_pci(&mut core, Bdf::new(0, piix, 2), pci::piix3_uhci(), |f| UsbHost::new(f, cfg.usb_keyboard));
    let pm = d.add_pci(&mut core, Bdf::new(0, piix, 3), pm::config_space(), PowerManagement::new);
    if agp {
        core.pci.add_bridge(Bdf::new(0, 1, 0), pci::i440bx_agp_bridge(), AGP_BUS);
    }
    let display = match cfg.gpu {
        Gpu::StdVga => {
            let (config, make) = display::stdvga(cfg.vgabios);
            d.add_pci(&mut core, Bdf::new(0, 2, 0), config, make)
        }
        Gpu::Radeon(card) => {
            let (config, make) = display::radeon(card);
            let card = core.pci.functions().len();
            let display = d.add_pci(&mut core, Bdf::new(AGP_BUS, 0, 0), config, make);
            d.get_mut(host).enable_agp_with(card, &mut core);
            display
        }
    };

    let layout = acpi::Layout { piix, agp, hpet: cfg.hpet, smc: cfg.smc_osk.is_some(), hda: false, serial_ports: 1 };
    let seabios = SeaBios::new(fw_cfg, rtc, layout, &mut d, &core);
    let parts = Parts {
        timer,
        rtc,
        floppies: Some(floppies),
        serial,
        keyboard: Some(keyboard),
        battery: Some(Battery { device: power, pm }),
        drives: Drives::parallel(ide, cfg.cdrom_drive),
        usb,
        printer_usb: usb,
        pm: pm.index(),
        display,
        sound: None,
        nics: Vec::new(),
        watchdog: false,
    };
    Board::assemble(cfg.board, d, core, parts, SLOTS, Some(seabios))
}
