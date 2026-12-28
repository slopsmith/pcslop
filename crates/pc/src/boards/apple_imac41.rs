//! Apple iMac4,1 (early 2006): a Core Duo on an Intel 945GM and an ICH7-M,
//! with a Radeon X1600 on the board. It runs Apple's 32-bit EFI, and an SMC
//! looks after its fans and sensors. The hard disk is on Serial ATA, the
//! optical drive on parallel ATA, and keyboard and mouse are on USB. Ethernet
//! is a Marvell Yukon 2, and nothing is plugged into FireWire. AirPort and the
//! camera are left out.

use std::hash::{BuildHasher, RandomState};

use snapshot::{Reader, Writer};
use x86::cpuid::Model;

use crate::audio::{self, Audio};
use crate::board::{Board, Parts, Slots, Sound};
use crate::boards::{self, BoardModel, Config, MemorySlots, SlotKind, Spec};
use crate::chipset::ich2::{self, Lpc, Smbus};
use crate::chipset::ich7::{self, ChipsetConfiguration, ICH7};
use crate::chipset::i945::{self, Mch};
use crate::core::Core;
use crate::device::{Claims, Device, Devices, Mmio, bytes_le};
use crate::display::{self, Gpu};
use crate::ehci::Ehci;
use crate::embedded_controller::EmbeddedController;
use crate::firewire::{self, FireWire};
use crate::interrupts::Interrupts;
use crate::legacy::{SerialPorts, SystemTimer};
use crate::nic;
use crate::pci::{Bdf, ConfigSpace};
use crate::pci_bus::PciBus;
use crate::roms::Rom;
use crate::rtc::Rtc;
use crate::smbus::{self, Chip, Registers};
use crate::smc::Smc;
use crate::spi_flash::SpiFlash;
use crate::storage::{Drives, Ide, Place};
use crate::usb_host::UsbHost;

pub(crate) const SPEC: Spec = Spec {
    id: "apple-imac41",
    short: "imac41",
    name: "Apple iMac4,1",
    chipset: "Intel 945GM",
    roms: &[Rom { name: "IM41.0055.B08", len: 0x20_0000, sha256: "d6846a84bc5f8dc31afc381d8a14000c928b5af92613e933fbe74e469c516d1c" }],
    cpus: &[Model::CoreDuo],
    sockets: 1,
    memory: MemorySlots::Dimms { count: 2, smallest: 256, largest: 1024 },
    slots: &[
        boards::slot("graphics", "Built-in graphics", SlotKind::BuiltInX1600),
        boards::slot("lan", "Built-in Ethernet", SlotKind::Lan(nic::Model::Yukon2)),
    ],
    serial_ports: 0,
    onboard_sound: true,
    free_usb_ports: 5,
};

/// GPIO 10 is high while someone holds the power button, which starts the firmware's recovery mode.
const POWER_BUTTON: u16 = 1 << 10;

const LPC: usize = 1;
const GRAPHICS_BUS: u8 = 1;
/// The bus behind the ICH7's first root port. The others follow.
const FIRST_LINK: u8 = 2;
const ROOT_PORTS: usize = 4;
const PCI_BUS: u8 = 6;
const INFRARED_UHCI: u8 = 3;
const FIREWIRE: Bdf = Bdf::new(PCI_BUS, 3, 0);
const ETHERNET: Bdf = Bdf::new(FIRST_LINK, 0, 0);
/// Apple's prefix, for a machine that no cable is set up for.
const ETHERNET_MAC: [u8; 6] = [0x00, 0x16, 0xcb, 0x36, 0x00, 0x01];
const PORTS: [fn() -> ConfigSpace; ROOT_PORTS] = [ich7::port_1_in_use, ich7::PORTS[1], ich7::PORTS[2], ich7::PORTS[3]];

const SLOTS: Slots = Slots { sound: Sound::OnboardHda { at: ich7::AUDIO, config: ich7::audio }, pci: &[] };

/// As the firmware's ACPI tables have it. The hub's own functions follow its
/// registers instead, which do not route what comes in through a root port.
fn pirq(at: Bdf, pin: u8) -> Option<usize> {
    const LAST_LINK: u8 = FIRST_LINK + ROOT_PORTS as u8 - 1;
    let pin = pin as usize - 1;
    match at.bus {
        0 => Some(pin),
        FIRST_LINK..=LAST_LINK => Some(((at.bus - FIRST_LINK + at.dev) as usize + pin) & 3),
        PCI_BUS => Some((at.dev as usize + pin) & 3),
        _ => None,
    }
}

/// Where the first EFI variable goes in the flash chip, after the header of the store.
const FIRST_VARIABLE: usize = 0x1b_0058;

/// Stores the UUID that Mac OS X knows the machine by. The firmware
/// has none to give it.
fn add_platform_uuid(rom: &mut [u8], uuid: [u8; 16]) {
    const START: [u8; 2] = [0xaa, 0x55];
    const ADDED: u8 = 0x7f;
    const EVERYWHERE: u32 = 7;
    const APPLE: [u8; 16] = [0x10, 0x61, 0x43, 0x7c, 0x2a, 0xab, 0xbb, 0x4b, 0xa8, 0x80, 0xfe, 0x41, 0x99, 0x5c, 0x9f, 0x82];
    let name: Vec<u8> = "platform-uuid\0".encode_utf16().flat_map(u16::to_le_bytes).collect();
    let mut v = [&START[..], &[ADDED, 0], &EVERYWHERE.to_le_bytes()].concat();
    v.extend((name.len() as u32).to_le_bytes());
    v.extend((uuid.len() as u32).to_le_bytes());
    v.extend(APPLE);
    v.extend(name);
    v.extend(uuid);
    let Some(free) = rom.get_mut(FIRST_VARIABLE..FIRST_VARIABLE + v.len()) else { return };
    if free.iter().all(|&b| b == 0xff) {
        free.copy_from_slice(&v);
    }
}

fn random_uuid() -> [u8; 16] {
    let half = || RandomState::new().hash_one(0u8);
    let mut uuid = (u128::from(half()) << 64 | u128::from(half())).to_be_bytes();
    uuid[6] = uuid[6] & 0xf | 0x40;
    uuid[8] = uuid[8] & 0x3f | 0x80;
    uuid
}

pub(crate) fn build(cfg: Config) -> Result<Board, String> {
    let interrupts = Interrupts::new(cfg.local_apics());
    let mut core = Core::new(cfg.ram_bytes(), cfg.bios, interrupts, PciBus::new(ich2::wiring(LPC, pirq)));
    core.spi_flash = Some(SpiFlash::new());
    core.smi_cpus = (1 << cfg.cpus) - 1;
    let mut d = Devices::default();

    // The MCH also resets its root port, and the LPC bridge the rest of its hub.
    const GRAPHICS_PORT: usize = 2;
    const PCI_BRIDGE: usize = 3;
    const IDE: usize = 4;
    const SATA: usize = 5;
    const FIRST_ROOT_PORT: usize = 6;
    const SMBUS: usize = FIRST_ROOT_PORT + ROOT_PORTS;
    const FIRST_UHCI: usize = SMBUS + 1;
    const EHCI: usize = FIRST_UHCI + 4;
    const AUDIO: usize = EHCI + 1;
    let (host, mch) = Mch::new(GRAPHICS_PORT);
    d.add_pci(&mut core, Bdf::new(0, 0, 0), host, mch);
    let mut reset: Vec<ich2::ResetConfig> = vec![
        (LPC, ich7::mobile_lpc),
        (PCI_BRIDGE, ich7::pci_bridge),
        (IDE, ich7::ide),
        (SATA, ich7::sata),
        (SMBUS, ich7::smbus),
        (EHCI, ich7::ehci),
        (AUDIO, ich7::audio),
    ];
    reset.extend((FIRST_ROOT_PORT..).zip(PORTS));
    reset.extend((FIRST_UHCI..).zip(ich7::UHCI));
    d.add_pci(&mut core, ich7::on_hub(0), ich7::mobile_lpc(), |f| Lpc::new(&ICH7, f, reset));
    core.pci.add_bridge(i945::ROOT_PORT, i945::root_port(), GRAPHICS_BUS);
    core.pci.add_bridge(Bdf::new(0, ich2::HUB_BRIDGE_DEVICE, 0), ich7::pci_bridge(), PCI_BUS);
    let ide = d.add_pci(&mut core, ich7::on_hub(ich7::IDE), ich7::ide(), Ide::switched);
    let sata = d.add_pci(&mut core, ich7::on_hub(ich7::SATA), ich7::sata(), |f| {
        assert_eq!(SATA, f);
        Ide::serial(f)
    });
    for (n, config) in (0..).zip(PORTS) {
        core.pci.add_bridge(ich7::root_port(n), config(), FIRST_LINK + n);
    }
    d.add_pci(&mut core, ich7::on_hub(ich7::SMBUS), ich7::smbus(), |f| Smbus::new(f, chips(&cfg.memory)));
    let usb = d.add_pci(&mut core, ich7::usb(0), ich7::UHCI[0](), |f| UsbHost::new(f, true).with_legacy_support());
    let printer_usb = d.add_pci(&mut core, ich7::usb(1), ich7::UHCI[1](), |f| UsbHost::empty(f).with_legacy_support());
    for (func, config) in (2..).zip(&ich7::UHCI[2..]) {
        d.add_pci(&mut core, ich7::usb(func), config(), |f| {
            let host = UsbHost::empty(f).with_legacy_support();
            if func == INFRARED_UHCI { host.with_ir_receiver() } else { host }
        });
    }
    d.add_pci(&mut core, ich7::usb(7), ich7::ehci(), Ehci::new);
    let codec = audio::Card::Hda(hda::Hda::new(Box::new(sound::NullOut)));
    let sound = d.add_pci(&mut core, ich7::AUDIO, ich7::audio(), |f| Audio::new(codec, f));
    d.add_pci(&mut core, FIREWIRE, firewire::config(), FireWire::new);
    d.add(ChipsetConfiguration::new(LPC));
    d.add(CacheMemory(vec![0; CACHE_MEMORY_LEN]));

    let pm = d.add(ich2::PowerManagement::new(&ICH7, LPC));
    let timer = d.add(SystemTimer::default());
    let rtc = d.add(Rtc::ich());
    let serial = d.add(SerialPorts(Vec::new()));
    d.add(ich2::Gpio::new(&ICH7, LPC).with_low(POWER_BUTTON));
    d.add(Smc::imac41(cfg.smc_osk));
    d.add(EmbeddedController::new());

    let Gpu::Radeon(card) = cfg.gpu else { return Err(format!("the {} has a Radeon X1600 built in", SPEC.name)) };
    let (config, make) = display::radeon(card);
    let display = d.add_pci(&mut core, Bdf::new(GRAPHICS_BUS, 0, 0), config, make);
    let parts = Parts {
        timer,
        rtc,
        floppies: None,
        serial,
        keyboard: None,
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
        watchdog: false,
    };
    let mut board = Board::assemble(BoardModel::AppleImac41, d, core, parts, SLOTS, None);
    board.add_onboard_lan(ETHERNET, nic::Model::Yukon2, ETHERNET_MAC);
    add_platform_uuid(&mut board.core.rom, random_uuid());
    board.reset();
    Ok(board)
}

/// The part of the CPU's cache that the firmware uses as memory until the
/// real memory works. Nothing else answers there, so it always does here.
struct CacheMemory(Vec<u8>);

const CACHE_MEMORY: u32 = 0xfef0_0000;
const CACHE_MEMORY_LEN: usize = 0x1_0000;

impl Device for CacheMemory {
    fn name(&self) -> &'static str {
        "cache as memory"
    }

    fn claims(&self, _pci: &PciBus, c: &mut Claims) {
        c.mem(0, CACHE_MEMORY, CACHE_MEMORY_LEN as u32);
    }

    fn mmio_read(&mut self, at: Mmio, _core: &mut Core) -> u32 {
        bytes_le(at.size, |i| self.0.get(at.off as usize + i).copied().unwrap_or(0xff))
    }

    fn mmio_write(&mut self, at: Mmio, v: u32, _core: &mut Core) {
        for (i, b) in self.0[at.off as usize..].iter_mut().take(at.size as usize).enumerate() {
            *b = (v >> (8 * i)) as u8;
        }
    }

    fn schema(&self) -> u64 {
        snapshot::fnv(b"cache as memory")
    }

    fn save(&mut self, w: &mut Writer) {
        w.blob(&self.0);
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<(), snapshot::Error> {
        self.0.copy_from_slice(r.blob()?);
        Ok(())
    }
}

const CLOCK_GEN: u8 = 0x69;

fn chips(memory: &[u32]) -> Vec<(u8, Box<dyn Chip>)> {
    let mut chips: Vec<(u8, Box<dyn Chip>)> = vec![(CLOCK_GEN, Box::new(Registers([0; 256])))];
    chips.extend(smbus::ddr2_dimms(memory, &[0, 2]));
    chips
}
