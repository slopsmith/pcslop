//! ASUS P4P800: an Intel 865PE and ICH5 board for socket 478 Pentium 4s,
//! with two channels of DDR memory. It runs ASUS's AMI BIOS. The 3Com
//! network chip is left out, and the Serial ATA ports are empty.

use x86::cpuid::Model;

use crate::board::{Ac97Model, Board, Parts, Slots, Sound};
use crate::boards::{self, w83627thf::HardwareMonitor, BoardModel, Config, MemorySlots, SlotKind, Spec};
use crate::chipset::ich2::{self, Lpc, Smbus};
use crate::chipset::ich5::{self, ICH5};
use crate::chipset::i865::{self, DramController, Fsb, Mch};
use crate::core::Core;
use crate::device::Devices;
use crate::display::{self, Gpu};
use crate::ehci::{self, Ehci};
use crate::flash::{self, Flash};
use crate::i8042::I8042;
use crate::interrupts::Interrupts;
use crate::legacy::{Floppies, SerialPorts, SystemTimer};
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
    id: "asus-p4p800",
    short: "p4p800",
    name: "ASUS P4P800",
    chipset: "Intel 865PE",
    roms: &[Rom { name: "1019", len: 0x8_0000, sha256: "c49dbdefe4eb0756dc8d1d009362659e379af50432cc4a5551fbc0717d8ac552" }],
    cpus: &[Model::Pentium4, Model::Pentium4Ht, Model::Pentium4Fsb400],
    sockets: 1,
    memory: MemorySlots::Dimms { count: 4, smallest: 128, largest: 512 },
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
    free_usb_ports: 7,
};

/// The slots of a pair are in different channels, and a pair goes in first.
const DIMM_ORDER: [u8; 4] = [0, 2, 1, 3];

const LPC: usize = 1;
const AGP_BUS: u8 = 1;
const PCI_BUS: u8 = 2;
const AGP_BRIDGE_DEVICE: u8 = 1;

const SLOTS: Slots = Slots {
    sound: Sound::Onboard { at: Bdf::new(0, ich2::DEVICE, ich5::AC97), pin: 2, model: Ac97Model::Ich5 },
    pci: &[slot(9), slot(10), slot(11), slot(12), slot(13)],
};

const fn slot(dev: u8) -> Bdf {
    Bdf::new(PCI_BUS, dev, 0)
}

fn pirq(at: Bdf, pin: u8) -> Option<usize> {
    let (dev, pin) = (at.dev as usize, pin as usize - 1);
    Some(match (at.bus, at.dev) {
        (0, ich5::DEVICE | ich5::USB_DEVICE) => ich5::own_pirq(at, pin as u8 + 1),
        (0 | AGP_BUS, _) => pin & 3,
        _ => 4 + ((dev + pin) & 3),
    })
}

pub(crate) fn build(cfg: Config) -> Result<Board, String> {
    let ram_bytes = cfg.ram_bytes();
    let interrupts = Interrupts::new(cfg.local_apics());
    let mut core = Core::new(ram_bytes, cfg.bios, interrupts, PciBus::new(ich2::wiring(LPC, pirq)));
    core.flash = Some(Flash::new(flash::SST_49LF004A));
    // Both threads of a CPU share its SMI# pin.
    core.smi_cpus = (1 << cfg.cpus) - 1;
    let mut d = Devices::default();

    // The MCH also resets the AGP bridge, and the LPC bridge the rest of its hub.
    const AGP_BRIDGE: usize = 2;
    const HUB_BRIDGE: usize = 3;
    const IDE: usize = 4;
    const SATA: usize = 5;
    const SMBUS: usize = 6;
    const FIRST_UHCI: usize = 7;
    const EHCI: usize = FIRST_UHCI + ich5::UHCI.len();
    let fsb = match cfg.cpu {
        Model::Pentium4Fsb400 => Fsb::Mt400,
        Model::Pentium4Ht => Fsb::Mt800,
        _ => Fsb::Mt533,
    };
    let (host, mch) = Mch::new(ram_bytes, fsb, AGP_BRIDGE);
    d.add_pci(&mut core, Bdf::new(0, 0, 0), host, mch);
    let mut reset: Vec<ich2::ResetConfig> =
        vec![(LPC, ich5::lpc), (HUB_BRIDGE, ich5::hub_bridge), (IDE, ich5::ide), (SATA, ich5::sata), (SMBUS, ich5::smbus)];
    reset.extend((FIRST_UHCI..).zip(ich5::UHCI));
    reset.push((EHCI, ehci::config_space));
    d.add_pci(&mut core, ich5::on_hub(ich5::LPC), ich5::lpc(), |f| Lpc::new(&ICH5, f, reset));
    let agp_bridge = core.pci.add_bridge(Bdf::new(0, AGP_BRIDGE_DEVICE, 0), i865::agp_bridge(), AGP_BUS);
    let hub_bridge = core.pci.add_bridge(Bdf::new(0, ich2::HUB_BRIDGE_DEVICE, 0), ich5::hub_bridge(), PCI_BUS);
    let ide = d.add_pci(&mut core, ich5::on_hub(ich5::IDE), ich5::ide(), Ide::new);
    let sata = core.pci.add(ich5::on_hub(ich5::SATA), ich5::sata(), None);
    assert_eq!((AGP_BRIDGE, HUB_BRIDGE, SATA), (agp_bridge, hub_bridge, sata));
    d.add_pci(&mut core, ich5::on_hub(ich5::SMBUS), ich5::smbus(), |f| Smbus::new(f, chips(fsb, &cfg.memory)));
    let usb = d.add_pci(&mut core, ich5::usb(0), ich5::UHCI[0](), |f| UsbHost::new(f, cfg.usb_keyboard).with_legacy_support());
    let printer_usb = d.add_pci(&mut core, ich5::usb(1), ich5::UHCI[1](), |f| UsbHost::empty(f).with_legacy_support());
    for (func, config) in (2..).zip(&ich5::UHCI[2..]) {
        d.add_pci(&mut core, ich5::usb(func), config(), |f| UsbHost::empty(f).with_legacy_support());
    }
    d.add_pci(&mut core, ich5::usb(ich5::EHCI), ehci::config_space(), Ehci::new);
    d.add_pci(&mut core, Bdf::new(0, i865::OVERFLOW_DEVICE, 0), i865::overflow(), DramController::new);

    let pm = d.add(ich2::PowerManagement::new(&ICH5, LPC));
    let timer = d.add(SystemTimer::with_delay_port(0xe1));
    let rtc = d.add(Rtc::ich());
    let floppies = d.add(Floppies::default());
    d.get_mut(floppies).fdc.add_drive(0);
    let serial = d.add(SerialPorts((0..2).map(|_| Uart::new(Box::new(std::io::sink()))).collect()));
    d.add(SuperIo::new(&super_io::W83627THF));
    d.add(HardwareMonitor::w83627thf());
    d.add(ParallelPort::default());
    d.add(ich2::Gpio::new(&ICH5, LPC));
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
        // The firmware halts after it reprograms the clock generator, whose watchdog then resets the board.
        watchdog: true,
    };
    let mut board = Board::assemble(BoardModel::AsusP4P800, d, core, parts, SLOTS, None);
    board.add_ac97(None, Box::new(ac97::NullOut))?;
    board.reset();
    Ok(board)
}

fn chips(fsb: Fsb, memory: &[u32]) -> Vec<(u8, Box<dyn Chip>)> {
    let mut chips: Vec<(u8, Box<dyn Chip>)> = vec![(CLOCK_GEN, Box::new(ClockGen::new(fsb)))];
    chips.extend(smbus::ddr_dimms(memory, &DIMM_ORDER));
    chips
}

const CLOCK_GEN: u8 = 0x69;
const CLOCK_GEN_BYTES: usize = 32;
/// How many bytes a block read returns.
const BYTE_COUNT: usize = 8;
/// The bus speed that the CPU's pins ask for, in the low five bits. The
/// firmware compares it with the speed it wants to set.
const LATCHED: usize = 24;

/// The clock generator, which the firmware programs to set the bus speeds.
/// A reset does not reach it.
struct ClockGen([u8; CLOCK_GEN_BYTES]);

impl ClockGen {
    fn new(fsb: Fsb) -> ClockGen {
        let mut r = [0; CLOCK_GEN_BYTES];
        let speed = match fsb {
            Fsb::Mt400 => 0,
            Fsb::Mt800 => 1,
            Fsb::Mt533 => 2,
        };
        (r[0], r[LATCHED]) = (speed, speed);
        r[BYTE_COUNT] = 0x0f;
        ClockGen(r)
    }
}

impl Chip for ClockGen {
    fn read(&mut self, reg: u8) -> u8 {
        self.0.get(reg as usize).copied().unwrap_or(0)
    }

    fn write(&mut self, reg: u8, v: u8) {
        if let Some(r) = self.0.get_mut(reg as usize).filter(|_| reg as usize != LATCHED) {
            *r = v;
        }
    }

    fn block_len(&self) -> Option<u8> {
        Some(self.0[BYTE_COUNT].clamp(1, CLOCK_GEN_BYTES as u8))
    }

    fn state(&mut self) -> &mut [u8] {
        &mut self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pci_interrupts_match_the_pir_table_of_bios_1019() {
        let links = |dev| [1, 2, 3, 4].map(|pin| pirq(slot(dev), pin).unwrap());
        assert_eq!([9, 10, 11, 12, 13].map(links), [[5, 6, 7, 4], [6, 7, 4, 5], [7, 4, 5, 6], [4, 5, 6, 7], [5, 6, 7, 4]]);
        assert_eq!(pirq(Bdf::new(AGP_BUS, 0, 0), 1), Some(0));
        assert_eq!([(ich5::IDE, 1), (ich5::AC97, 2)].map(|(func, pin)| pirq(ich5::on_hub(func), pin)), [Some(2), Some(1)]);
        let usb = [(0, 1), (1, 2), (2, 3), (ich5::EHCI, 4)];
        assert_eq!(usb.map(|(func, pin)| pirq(ich5::usb(func), pin)), [Some(0), Some(3), Some(2), Some(7)]);
    }

    #[test]
    fn the_clock_generator_keeps_the_latched_bus_speed() {
        let mut c = ClockGen::new(Fsb::Mt533);
        c.write(0, 1);
        c.write(LATCHED as u8, 1);
        assert_eq!((c.read(0), c.read(LATCHED as u8)), (1, 2));
        c.write(BYTE_COUNT as u8, 25);
        assert_eq!(c.block_len(), Some(25));
    }
}
