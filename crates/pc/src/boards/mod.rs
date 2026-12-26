//! The boards themselves: which parts each one has, how they connect, and
//! what fits on it.

use crate::battery::Power;
use crate::board::Board;
use crate::display::Gpu;
use crate::roms::Rom;
use crate::smc;

mod asus_p4b;
mod virtual_i440;

pub struct Config {
    pub board: BoardModel,
    pub ram_bytes: u32,
    pub bios: Vec<u8>,
    pub vgabios: Option<Vec<u8>>,
    /// Adds a local APIC and an I/O APIC.
    pub apic: bool,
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
pub enum BoardModel {
    /// A virtual 440FX board: the PIIX3 at 00:01, the display at 00:02.
    #[default]
    VirtualI440fx,
    /// A virtual 440BX board: its AGP bridge at 00:01 leads to bus 1, and the PIIX3 moves to 00:07.
    VirtualI440bx,
    /// An ASUS P4B: Intel 845 and ICH2, socket 478, running ASUS's own BIOS.
    AsusP4b,
}

/// What a board is and what fits on it.
pub struct Spec {
    /// The name on the command line.
    pub id: &'static str,
    pub name: &'static str,
    /// The board's own firmware, newest first. Empty for the virtual boards, which run SeaBIOS.
    pub roms: &'static [Rom],
    /// The CPUs it takes, the default one first.
    pub cpus: &'static [x86::cpuid::Model],
    pub agp: bool,
    /// Slots for network cards.
    pub nic_slots: usize,
}

impl BoardModel {
    pub const ALL: [BoardModel; 3] = [BoardModel::VirtualI440fx, BoardModel::VirtualI440bx, BoardModel::AsusP4b];

    pub fn spec(self) -> &'static Spec {
        match self {
            BoardModel::VirtualI440fx => &virtual_i440::FX,
            BoardModel::VirtualI440bx => &virtual_i440::BX,
            BoardModel::AsusP4b => &asus_p4b::SPEC,
        }
    }

    pub fn by_id(id: &str) -> Option<BoardModel> {
        BoardModel::ALL.into_iter().find(|b| b.spec().id == id)
    }

    /// Whether the board runs its vendor's BIOS, which sets it up by itself.
    pub fn vendor_bios(self) -> bool {
        !self.spec().roms.is_empty()
    }
}

/// Says why the parts in `cfg` do not fit on its board.
fn check(cfg: &Config) -> Result<(), String> {
    let spec = cfg.board.spec();
    let name = spec.name;
    if matches!(cfg.gpu, Gpu::Radeon { .. }) && !spec.agp {
        return Err(format!("the Radeon is an AGP card, and the {name} has no AGP slot"));
    }
    if !cfg.board.vendor_bios() {
        return Ok(());
    }
    if cfg.ide != IdeModel::default() {
        return Err(format!("the {name} has its own IDE controller"));
    }
    if cfg.hpet {
        return Err(format!("the {name} has no HPET"));
    }
    if cfg.smc_osk.is_some() {
        return Err(format!("the {name} has no SMC"));
    }
    Ok(())
}

pub(crate) fn build(cfg: Config) -> Result<Board, String> {
    check(&cfg)?;
    match cfg.board {
        BoardModel::VirtualI440fx | BoardModel::VirtualI440bx => Ok(virtual_i440::build(cfg)),
        BoardModel::AsusP4b => asus_p4b::build(cfg),
    }
}
