//! Virtual i440FX and i440BX boards, laid out like QEMU's "pc" machine and
//! run by SeaBIOS. No real board carries their optional parts.

use crate::acpi;
use crate::battery::{Power, PowerDevice};
use crate::board::{Board, Parts, Slots};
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
use crate::smc::{self, Smc};
use crate::storage::Ide;
use crate::uart::Uart;
use crate::usb_host::UsbHost;

pub struct Config {
    pub ram_bytes: u32,
    pub bios: Vec<u8>,
    pub vgabios: Option<Vec<u8>>,
    /// Adds a local APIC and an I/O APIC.
    pub apic: bool,
    pub chipset: Chipset,
    pub ide: IdeModel,
    pub gpu: Gpu,
    pub power: Power,
    /// Adds an HPET at 0xFED00000 with its ACPI table and device.
    pub hpet: bool,
    /// Adds an Apple SMC that hands out this OSK.
    pub smc_osk: Option<[u8; smc::OSK_LEN]>,
    /// Plugs a USB keyboard into the second USB port.
    pub usb_keyboard: bool,
}

/// The PCI identity of the IDE function. Both are the same controller with
/// bus master DMA; drivers pick it by ID.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum IdeModel {
    /// The PIIX3's own IDE function (8086:7010).
    #[default]
    Piix3,
    /// An ICH7 parallel ATA controller (8086:27df), which Mac OS X drives with DMA.
    Ich7,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Chipset {
    /// 440FX: the PIIX3 at 00:01, the display at 00:02.
    #[default]
    I440fx,
    /// 440BX: its AGP bridge at 00:01 leads to bus 1, and the PIIX3 moves to 00:07.
    I440bx,
}

const HOST: usize = 0;
const ISA: usize = 1;
const AGP_BUS: u8 = 1;
const SLOTS: Slots = Slots { sound: 4, nics: &NIC_SLOTS };
/// The PCI slots network cards go in, first to last.
pub const NIC_SLOTS: [u8; 8] = [3, 5, 6, 8, 9, 10, 11, 12];

pub(crate) fn build(cfg: Config) -> Board {
    let agp = cfg.chipset == Chipset::I440bx;
    let piix = if agp { 7 } else { 1 };
    let mut core = Core::new(cfg.ram_bytes, cfg.bios, Interrupts::new(cfg.apic), PciBus::new(piix::wiring(ISA)));
    let mut d = Devices::default();

    let (host_cfg, host) = if agp {
        (pci::i440bx_host(cfg.ram_bytes), HostBridge::i440bx(HOST))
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
        d.add(Smc::new(osk));
    }
    let floppies = d.add(Floppies::default());
    let serial = d.add(SerialPorts(vec![Uart::new(Box::new(std::io::sink()))]));
    let keyboard = d.add(I8042::default());
    let power = d.add(PowerDevice::new(cfg.power));
    let fw_cfg = d.add(FwCfg::new());
    d.add(DebugPort(Box::new(std::io::stdout())));

    let ide = d.add_pci(&mut core, Bdf::new(0, piix, 1), pci::ide(cfg.ide), Ide::new);
    d.get_mut(ide).ide.attach_cdrom(1, 0, None);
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
        Gpu::Radeon { rom, trace, metal } => {
            assert!(agp, "the Radeon sits on the 440BX's AGP bus");
            let (config, make) = display::radeon(rom, trace, metal);
            let card = core.pci.functions().len();
            let display = d.add_pci(&mut core, Bdf::new(AGP_BUS, 0, 0), config, make);
            d.get_mut(host).enable_agp_with(card, &mut core);
            display
        }
    };

    let layout = acpi::Layout { piix, agp, hpet: cfg.hpet, smc: cfg.smc_osk.is_some(), hda: false, serial_ports: 1 };
    let seabios = SeaBios::new(fw_cfg, rtc, layout, &mut d, &core);
    let name = match cfg.chipset {
        Chipset::I440fx => "440FX",
        Chipset::I440bx => "440BX",
    };
    let parts = Parts { timer, rtc, floppies, serial, keyboard, power, ide, usb, pm, display, sound: None, nics: Vec::new() };
    Board::assemble(name, d, core, parts, SLOTS, seabios)
}
