//! Gigabyte GA-K8N51GMF: a Socket 754 board with NVIDIA's GeForce 6100
//! (C51) and nForce 410 (MCP51). It runs Gigabyte's Award BIOS, whose ACPI
//! tables have the interrupt wiring. Hard disks are on Serial ATA and the
//! CD-ROM drive is on the first of two parallel ATA channels. The chipset's
//! own graphics, its network controller and FireWire are left out.

use x86::cpuid::Model;

use crate::board::{Ac97Model, Board, Parts, Slots, Sound};
use crate::boards::{self, BoardModel, Config, MemorySlots, SlotKind, Spec, w83627thf::HardwareMonitor};
use crate::chipset::c51::{self, C51};
use crate::chipset::k8::{self, Northbridge};
use crate::chipset::mcp51::{self, Functions, Mcp51, link};
use crate::core::Core;
use crate::device::Devices;
use crate::display::{self, Gpu};
use crate::ehci::{self, Ehci};
use crate::flash::{self, Flash};
use crate::i8042::I8042;
use crate::interrupts::Interrupts;
use crate::legacy::{Floppies, SerialPorts, SystemTimer};
use crate::pci::{self, Bdf};
use crate::pci_bus::PciBus;
use crate::roms::Rom;
use crate::rtc::Rtc;
use crate::smbus;
use crate::storage::{Drives, Ide, Place};
use crate::super_io::{self, ParallelPort, SuperIo};
use crate::uart::Uart;
use crate::usb_host::UsbHost;

pub(crate) const SPEC: Spec = Spec {
    id: "gigabyte-ga-k8n51gmf",
    short: "k8n51gmf",
    name: "Gigabyte GA-K8N51GMF",
    chipset: "NVIDIA GeForce 6100 and nForce 410",
    roms: &[Rom { name: "F9", len: 0x8_0000, sha256: "d7997eab70cc61e6dc266bdb5c9511d8a8b4848815eff3f79a8e853454b06ea2" }],
    cpus: &[Model::Sempron, Model::Athlon64],
    sockets: 1,
    memory: MemorySlots::Dimms { count: 2, smallest: 128, largest: 1024 },
    slots: &[
        boards::slot("pcie1", "PCI Express x16", SlotKind::PciExpress),
        boards::slot("pci1", "PCI 1", SlotKind::Pci),
        boards::slot("pci2", "PCI 2", SlotKind::Pci),
    ],
    serial_ports: 2,
    onboard_sound: true,
    free_usb_ports: 7,
};

const GRAPHICS_BUS: u8 = 1;
const PCI_BUS: u8 = 2;
/// The bus behind the first root port with one lane. The other one's follows.
const FIRST_LINK: u8 = 3;

const SLOTS: Slots = Slots { sound: Sound::Onboard { at: mcp51::AC97, pin: 1, model: Ac97Model::Mcp51 }, pci: &[Bdf::new(PCI_BUS, 6, 0), Bdf::new(PCI_BUS, 7, 0)] };

fn pirq(at: Bdf, pin: u8) -> Option<usize> {
    let pin = pin as usize - 1;
    let rotated = |first: usize, start: usize| Some(first + (start + pin) % 4);
    match (at.bus, at.dev) {
        (PCI_BUS, 6) => rotated(link::INTA, 1),
        (PCI_BUS, 7) => rotated(link::INTA, 2),
        (PCI_BUS, _) => Some(link::INTA + 3),
        (0, dev) => Some(match (dev, pin) {
            (0xa, 0) => link::INTF,
            (0xa, _) => link::INTS,
            (0xb, 0) => link::INTG,
            (0xb, _) => link::INTQ,
            (0xd, _) => link::INTN,
            (0xe, _) => link::ITID,
            (0xf, _) => link::IS0P,
            (0x10, 1) => link::INTK,
            (0x10, 3) => link::INTM,
            (0x10, _) => link::INTL,
            (0x14, _) => link::INTJ,
            _ => link::INTU,
        }),
        (GRAPHICS_BUS, _) => rotated(link::PCEA, 0),
        (bus, _) => rotated(link::PCEA, if bus == FIRST_LINK { 1 } else { 0 }),
    }
}

pub(crate) fn build(cfg: Config) -> Result<Board, String> {
    const LPC: usize = 1;
    let interrupts = Interrupts::new(cfg.local_apics());
    let mut core = Core::new(cfg.ram_bytes(), cfg.bios, interrupts, PciBus::new(mcp51::wiring(LPC, pirq)));
    core.flash = Some(Flash::new(flash::SST_49LF004A));
    let mut d = Devices::default();

    // The south bridge looks after these four functions itself.
    let south = d.len();
    let host = core.pci.add(mcp51::HOST, mcp51::host(), Some(south));
    let lpc = core.pci.add(mcp51::LPC, mcp51::lpc(), Some(south));
    let smbus = core.pci.add(mcp51::SMBUS, mcp51::smbus(), Some(south));
    core.pci.add(mcp51::MEMORY, mcp51::memory(), Some(south));
    assert_eq!(LPC, lpc);
    let north = core.pci.functions().len();
    let mut own = vec![(host, 0), (lpc, 1), (smbus, 1), (smbus + 1, 1)];
    own.extend([(mcp51::OHCI, 0), (mcp51::EHCI, 1), (mcp51::IDE, 2), (mcp51::SATA[0], 3), (mcp51::SATA[1], 4), (mcp51::PCI_BRIDGE, 5)].map(|(at, n)| (north + 11 + n, at.dev - mcp51::UNIT)));
    let pm = d.add(Mcp51::new(Functions { lpc, smbus, nearer: north }, own, smbus::ddr_dimms(&cfg.memory, &[0, 1])));

    let c51 = d.len();
    let mut own = Vec::new();
    for (func, config) in (0..).zip(c51::HOST_FUNCTIONS) {
        own.push((core.pci.add(Bdf::new(0, 0, func), config(), Some(c51)), 0));
    }
    let mut link_bus = FIRST_LINK;
    for (dev, config) in c51::ROOT_PORTS {
        let bus = if dev == c51::GRAPHICS_PORT { GRAPHICS_BUS } else { std::mem::replace(&mut link_bus, FIRST_LINK + 1) };
        own.push((core.pci.add_bridge(Bdf::new(0, dev, 0), config(), bus), dev));
    }
    d.add(C51::new(own));

    let usb = d.add_pci(&mut core, mcp51::OHCI, mcp51::ohci(), |f| UsbHost::ohci(f, cfg.usb_keyboard));
    d.add_pci(&mut core, mcp51::EHCI, mcp51::ehci(), |f| Ehci::with(&ehci::MCP51, f));
    let ide = d.add_pci(&mut core, mcp51::IDE, mcp51::ide(), Ide::nvidia);
    let [first, second] = mcp51::SATA.map(|at| {
        let config = mcp51::SATA_CONFIG[(at == mcp51::SATA[1]) as usize]();
        d.add_pci(&mut core, at, config, Ide::nvidia_serial)
    });
    core.pci.add_bridge(mcp51::PCI_BRIDGE, mcp51::pci_bridge(), PCI_BUS);

    let k8 = core.pci.functions().len();
    for func in 0..k8::FUNCTIONS {
        core.pci.add(k8::at(func), k8::config(func), Some(d.len()));
    }
    d.add(Northbridge::new(k8));

    let timer = d.add(SystemTimer::with_delay_port(0xeb));
    let rtc = d.add(Rtc::ich());
    let floppies = d.add(Floppies::default());
    d.get_mut(floppies).fdc.add_drive(0);
    let serial = d.add(SerialPorts((0..2).map(|_| Uart::new(Box::new(std::io::sink()))).collect()));
    d.add(SuperIo::new(&super_io::W83627THF));
    d.add(HardwareMonitor::with_fine_core_volts(if cfg.cpu == Model::Athlon64 { 1500 } else { 1400 }));
    d.add(ParallelPort::default());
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
            controllers: vec![ide, first, second],
            disks: [Place { ide: first, channel: 0, slot: 0 }, Place { ide: first, channel: 1, slot: 0 }],
            cdrom: cfg.cdrom_drive.then_some(Place { ide, channel: 0, slot: 0 }),
        },
        usb,
        printer_usb: usb,
        pm: pm.index(),
        display,
        sound: None,
        nics: Vec::new(),
        watchdog: true,
    };
    let mut board = Board::assemble(BoardModel::GigabyteK8n51Gmf, d, core, parts, SLOTS, None);
    board.add_ac97(None, Box::new(ac97::NullOut))?;
    board.reset();
    Ok(board)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pci_interrupts_match_the_acpi_tables_of_bios_f9() {
        let links = |bus, dev| [1, 2, 3, 4].map(|pin| pirq(Bdf::new(bus, dev, 0), pin).unwrap());
        assert_eq!(links(PCI_BUS, 6), [link::INTA + 1, link::INTA + 2, link::INTA + 3, link::INTA]);
        assert_eq!(links(PCI_BUS, 7), [link::INTA + 2, link::INTA + 3, link::INTA, link::INTA + 1]);
        assert_eq!(links(GRAPHICS_BUS, 0), [link::PCEA, link::PCEA + 1, link::PCEA + 2, link::PCEA + 3]);
        let own = [mcp51::OHCI, mcp51::EHCI, mcp51::SATA[0], mcp51::SATA[1], mcp51::AC97];
        assert_eq!(own.map(|at| pirq(at, if at == mcp51::EHCI { 2 } else { 1 })), [link::INTG, link::INTQ, link::ITID, link::IS0P, link::INTL].map(Some));
    }
}
