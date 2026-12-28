//! AOpen i945GTm-VHL: a desktop board for the Core Duo, with an Intel 945GT
//! and an ICH7-M DH. It runs AOpen's Award BIOS. Hard disks are on Serial ATA
//! and the CD-ROM drive is on the hub's one parallel ATA channel. The network
//! chips, FireWire and the chipset's own graphics are left out.

use x86::cpuid::Model;

use crate::audio::{self, Audio};
use crate::board::{Board, Parts, Slots, Sound};
use crate::boards::{self, BoardModel, Config, MemorySlots, SlotKind, Spec, w83627thf::HardwareMonitor};
use crate::chipset::ich2::{self, Lpc, Smbus};
use crate::chipset::ich7::{self, ChipsetConfiguration, ICH7};
use crate::chipset::i945::{self, Mch};
use crate::core::Core;
use crate::device::Devices;
use crate::display::{self, Gpu};
use crate::ehci::Ehci;
use crate::flash::{self, Flash};
use crate::i8042::I8042;
use crate::interrupts::Interrupts;
use crate::legacy::{Floppies, SerialPorts, SystemTimer};
use crate::pci::{self, Bdf};
use crate::pci_bus::PciBus;
use crate::roms::Rom;
use crate::rtc::Rtc;
use crate::smbus::{self, Chip, Registers};
use crate::storage::{Drives, Ide, Place};
use crate::super_io::{self, ParallelPort, SuperIo};
use crate::uart::Uart;
use crate::usb_host::UsbHost;

pub(crate) const SPEC: Spec = Spec {
    id: "aopen-i945gtm-vhl",
    short: "i945gtm",
    name: "AOpen i945GTm-VHL",
    chipset: "Intel 945GT",
    roms: &[Rom { name: "1.05", len: 0x8_0000, sha256: "5a3b333463c28865dcb74f9dd40a45f5e138c090ebd410bfc88f071cd441fe18" }],
    cpus: &[Model::CoreDuo],
    sockets: 1,
    memory: MemorySlots::Dimms { count: 2, smallest: 256, largest: 1024 },
    slots: &[
        boards::slot("pcie1", "PCI Express x16", SlotKind::PciExpress),
        boards::slot("pci1", "PCI 1", SlotKind::Pci),
        boards::slot("pci2", "PCI 2", SlotKind::Pci),
    ],
    serial_ports: 2,
    onboard_sound: true,
    free_usb_ports: 7,
};

const LPC: usize = 1;
const GRAPHICS_BUS: u8 = 1;
const PCI_BUS: u8 = 2;
/// The bus behind the ICH7's first root port. The others follow.
const FIRST_LINK: u8 = 3;

const SLOTS: Slots = Slots { sound: Sound::OnboardHda { at: ich7::AUDIO, config: ich7::audio }, pci: &[Bdf::new(PCI_BUS, 4, 0), Bdf::new(PCI_BUS, 5, 0)] };

/// As the BIOS's ACPI tables have it. The hub's own functions follow its registers instead.
fn pirq(at: Bdf, pin: u8) -> Option<usize> {
    let pin = pin as usize - 1;
    match at.bus {
        0 => Some(pin),
        PCI_BUS => Some((at.dev as usize + pin) & 3),
        _ => None,
    }
}

pub(crate) fn build(cfg: Config) -> Result<Board, String> {
    let interrupts = Interrupts::new(cfg.local_apics());
    let mut core = Core::new(cfg.ram_bytes(), cfg.bios, interrupts, PciBus::new(ich2::wiring(LPC, pirq)));
    core.flash = Some(Flash::new(flash::SST_49LF004A));
    // Both cores share the package's SMI# pin.
    core.smi_cpus = (1 << cfg.cpus) - 1;
    let mut d = Devices::default();

    // The MCH also resets its root port, and the LPC bridge the rest of its hub.
    const GRAPHICS_PORT: usize = 2;
    const PCI_BRIDGE: usize = 3;
    const IDE: usize = 4;
    const SATA: usize = 5;
    const FIRST_ROOT_PORT: usize = 6;
    const SMBUS: usize = FIRST_ROOT_PORT + ich7::ROOT_PORTS;
    const FIRST_UHCI: usize = SMBUS + 1;
    const EHCI: usize = FIRST_UHCI + 4;
    const AUDIO: usize = EHCI + 1;
    let (host, mch) = Mch::new(GRAPHICS_PORT);
    d.add_pci(&mut core, Bdf::new(0, 0, 0), host, mch);
    let mut reset: Vec<ich2::ResetConfig> = vec![
        (LPC, ich7::lpc),
        (PCI_BRIDGE, ich7::pci_bridge),
        (IDE, ich7::ide),
        (SATA, ich7::sata),
        (SMBUS, ich7::smbus),
        (EHCI, ich7::ehci),
        (AUDIO, ich7::audio),
    ];
    reset.extend((FIRST_ROOT_PORT..).zip(ich7::PORTS));
    reset.extend((FIRST_UHCI..).zip(ich7::UHCI));
    d.add_pci(&mut core, ich7::on_hub(0), ich7::lpc(), |f| Lpc::new(&ICH7, f, reset));
    core.pci.add_bridge(i945::ROOT_PORT, i945::root_port(), GRAPHICS_BUS);
    core.pci.add_bridge(Bdf::new(0, ich2::HUB_BRIDGE_DEVICE, 0), ich7::pci_bridge(), PCI_BUS);
    let ide = d.add_pci(&mut core, ich7::on_hub(ich7::IDE), ich7::ide(), Ide::switched);
    let sata = d.add_pci(&mut core, ich7::on_hub(ich7::SATA), ich7::sata(), |f| {
        assert_eq!(SATA, f);
        Ide::serial(f)
    });
    for (n, config) in (0..).zip(&ich7::PORTS) {
        core.pci.add_bridge(ich7::root_port(n), config(), FIRST_LINK + n);
    }
    d.add_pci(&mut core, ich7::on_hub(ich7::SMBUS), ich7::smbus(), |f| Smbus::new(f, chips(&cfg.memory)));
    let usb = d.add_pci(&mut core, ich7::usb(0), ich7::UHCI[0](), |f| UsbHost::new(f, cfg.usb_keyboard).with_legacy_support());
    let printer_usb = d.add_pci(&mut core, ich7::usb(1), ich7::UHCI[1](), |f| UsbHost::empty(f).with_legacy_support());
    for (func, config) in (2..).zip(&ich7::UHCI[2..]) {
        d.add_pci(&mut core, ich7::usb(func), config(), |f| UsbHost::empty(f).with_legacy_support());
    }
    d.add_pci(&mut core, ich7::usb(7), ich7::ehci(), Ehci::new);
    let codec = audio::Card::Hda(hda::Hda::new(Box::new(sound::NullOut)));
    let sound = d.add_pci(&mut core, ich7::AUDIO, ich7::audio(), |f| Audio::new(codec, f));
    d.add(ChipsetConfiguration::new(LPC));

    let pm = d.add(ich2::PowerManagement::new(&ICH7, LPC));
    let timer = d.add(SystemTimer::with_delay_port(0xeb));
    let rtc = d.add(Rtc::ich());
    let floppies = d.add(Floppies::default());
    d.get_mut(floppies).fdc.add_drive(0);
    let serial = d.add(SerialPorts((0..2).map(|_| Uart::new(Box::new(std::io::sink()))).collect()));
    d.add(SuperIo::new(&super_io::W83627THF));
    d.add(HardwareMonitor::w83627thf());
    d.add(ParallelPort::default());
    d.add(ich2::Gpio::new(&ICH7, LPC));
    let keyboard = d.add(I8042::amikey2());

    let slot = Bdf::new(GRAPHICS_BUS, 0, 0);
    let display = match cfg.gpu {
        Gpu::StdVga => {
            let (mut config, make) = display::stdvga(cfg.vgabios);
            pci::add_express_endpoint(&mut config, 0x80);
            d.add_pci(&mut core, slot, config, make)
        }
        Gpu::Radeon(card) => {
            let (config, make) = display::radeon(card);
            d.add_pci(&mut core, slot, config, make)
        }
    };
    let parts = Parts {
        timer,
        rtc,
        floppies: Some(floppies),
        serial,
        keyboard: Some(keyboard),
        battery: None,
        drives: Drives {
            controllers: vec![ide, sata],
            disks: [Place { ide: sata, channel: 0, slot: 0 }, Place { ide: sata, channel: 0, slot: 1 }],
            cdrom: cfg.cdrom_drive.then_some(Place { ide, channel: 0, slot: 0 }),
        },
        usb,
        printer_usb,
        pm: pm.index(),
        display,
        sound: Some(sound),
        nics: Vec::new(),
        watchdog: true,
    };
    let mut board = Board::assemble(BoardModel::AopenI945GTmVhl, d, core, parts, SLOTS, None);
    board.reset();
    Ok(board)
}

const CLOCK_GEN: u8 = 0x69;

fn chips(memory: &[u32]) -> Vec<(u8, Box<dyn Chip>)> {
    let mut chips: Vec<(u8, Box<dyn Chip>)> = vec![(CLOCK_GEN, Box::new(Registers([0; 256])))];
    chips.extend(smbus::ddr2_dimms(memory, &[0, 2]));
    chips
}
