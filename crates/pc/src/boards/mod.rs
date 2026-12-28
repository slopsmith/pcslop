//! The boards themselves: which parts each one has, how they connect, and
//! what fits on it.

use std::path::PathBuf;

use crate::battery::Power;
use crate::board::Board;
use crate::display::Gpu;
use crate::nic;
use crate::roms::{self, Rom};
use crate::smc;

mod aopen_i945gtm_vhl;
mod apple_imac41;
mod as99127f;
mod asus_a7v133;
mod abit_bp6;
mod asus_p3bf;
mod asus_p4b;
mod asus_p4p800;
mod clock_gen;
mod gigabyte_k8n51gmf;
mod sony_pcv_rx360ds;
mod virtual_i440;
mod w83627thf;
mod xbox;

pub struct Config {
    pub board: BoardModel,
    pub cpu: x86::cpuid::Model,
    /// How many logical CPUs, all the threads of each one. More than one needs `apic`.
    pub cpus: usize,
    /// The size of each memory module in MiB.
    pub memory: Vec<u32>,
    pub bios: Vec<u8>,
    /// The ROM in the south bridge that starts the BIOS, on a board that has one.
    pub boot_rom: Option<Vec<u8>>,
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
    /// Puts a CD-ROM drive on the secondary master.
    pub cdrom_drive: bool,
}

impl Config {
    pub(crate) fn local_apics(&self) -> usize {
        if self.apic { self.cpus } else { 0 }
    }

    pub(crate) fn ram_bytes(&self) -> u32 {
        self.memory.iter().sum::<u32>() << 20
    }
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
    /// An ASUS P3B-F: Intel 440BX and PIIX4E, Slot 1, running ASUS's own BIOS.
    AsusP3bF,
    /// An ASUS A7V133: VIA KT133A and VT82C686B, Socket A, running ASUS's own BIOS.
    AsusA7V133,
    /// An ASUS P4B: Intel 845 and ICH2, socket 478, running ASUS's own BIOS.
    AsusP4b,
    /// An ASUS P4P800: Intel 865PE and ICH5, socket 478, running ASUS's own BIOS.
    AsusP4P800,
    /// A Sony VAIO PCV-RX360DS: ASUS's CUSL-LV with an Intel 815E and ICH2, Socket 370, running Sony's BIOS.
    SonyPcvRx360ds,
    /// An ABIT BP6: Intel 440BX and PIIX4E, two Socket 370s, running ABIT's own BIOS.
    AbitBp6,
    /// An AOpen i945GTm-VHL: Intel 945GT and ICH7-M DH, Socket M, running AOpen's own BIOS.
    AopenI945GTmVhl,
    /// A Gigabyte GA-K8N51GMF: NVIDIA GeForce 6100 and nForce 410, Socket 754, running Gigabyte's own BIOS.
    GigabyteK8n51Gmf,
    /// An Apple iMac4,1: Intel 945GM and ICH7-M with a Radeon X1600, Socket M, running Apple's own EFI.
    AppleImac41,
    /// A Microsoft Xbox: a Pentium III with NVIDIA's NV2A and MCPX, running the console's own BIOS.
    Xbox,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SlotKind {
    Agp,
    /// A PCI Express x16 slot for a graphics card.
    PciExpress,
    /// A Radeon X1600 soldered to the board, whose video BIOS is part of the board's firmware.
    BuiltInX1600,
    /// The Xbox's GPU, which works from the board's RAM.
    BuiltInNv2a,
    Pci,
    /// A network chip built into the board, whose cable is all there is to choose.
    Lan(nic::Model),
    /// The virtual boards' own places for a VGA and a sound card.
    Video,
    Sound,
}

pub struct Slot {
    pub id: &'static str,
    pub name: &'static str,
    pub kind: SlotKind,
}

const fn slot(id: &'static str, name: &'static str, kind: SlotKind) -> Slot {
    Slot { id, name, kind }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MemorySlots {
    /// One module of any size.
    Any,
    /// `count` slots for modules of a power of two between the sizes, in MiB.
    Dimms { count: usize, smallest: u32, largest: u32 },
}

/// 4 GiB less the room that PCI devices need below it.
const MAX_MEMORY_MIB: u32 = 3584;

impl MemorySlots {
    pub fn check(self, modules: &[u32]) -> Result<(), String> {
        match self {
            MemorySlots::Any => match modules {
                [mib] if (1..=MAX_MEMORY_MIB).contains(mib) => Ok(()),
                [_] => Err(format!("takes 1 to {MAX_MEMORY_MIB} MiB")),
                _ => Err("takes one memory module of any size".into()),
            },
            MemorySlots::Dimms { count, smallest, largest } => {
                let fits = |m: &u32| m.is_power_of_two() && (smallest..=largest).contains(m);
                let ok = (1..=count).contains(&modules.len()) && modules.iter().all(fits);
                ok.then_some(()).ok_or_else(|| format!("takes 1 to {count} memory modules of {} MiB", self.sizes().join(", ")))
            }
        }
    }

    fn sizes(self) -> Vec<String> {
        self.modules().iter().map(u32::to_string).collect()
    }

    /// The module sizes to choose from, or none when any size fits.
    pub fn modules(self) -> Vec<u32> {
        match self {
            MemorySlots::Any => Vec::new(),
            MemorySlots::Dimms { smallest, largest, .. } => {
                std::iter::successors(Some(smallest), |m| Some(m * 2)).take_while(|&m| m <= largest).collect()
            }
        }
    }

    /// The fewest modules that together hold `mib`. They may still not fit.
    pub fn split(self, mib: u32) -> Vec<u32> {
        let MemorySlots::Dimms { largest, .. } = self else { return vec![mib] };
        let mut left = mib;
        let mut out = Vec::new();
        while left > 0 {
            let module = (1 << left.ilog2()).min(largest);
            out.push(module);
            left -= module;
        }
        out
    }
}

/// What a board is and what fits on it.
pub struct Spec {
    /// The name in machine files.
    pub id: &'static str,
    /// The name on the command line.
    pub short: &'static str,
    pub name: &'static str,
    pub chipset: &'static str,
    /// The board's own firmware, newest first. Empty for the virtual boards, which run SeaBIOS.
    pub roms: &'static [Rom],
    /// The CPUs it takes, the default one first.
    pub cpus: &'static [x86::cpuid::Model],
    /// How many CPUs fit.
    pub sockets: usize,
    pub memory: MemorySlots,
    pub slots: &'static [Slot],
    pub serial_ports: usize,
    pub onboard_sound: bool,
    /// USB ports beside those of the tablet and of what is built in.
    pub free_usb_ports: usize,
}

impl Spec {
    /// How many CPUs fit, in words.
    pub fn cpu_count(&self) -> String {
        if self.sockets == 1 { "one CPU".into() } else { format!("1 to {} CPUs", self.sockets) }
    }

    /// A Mac, which has an SMC and takes the user's OSK for it.
    pub fn apple(&self) -> bool {
        self.has(SlotKind::BuiltInX1600)
    }

    pub fn has_floppy_controller(&self) -> bool {
        !self.apple() && !self.console()
    }

    /// A game console, with nothing to choose but its BIOS and its drives.
    pub fn console(&self) -> bool {
        self.has(SlotKind::BuiltInNv2a)
    }

    pub fn has(&self, kind: SlotKind) -> bool {
        self.slots.iter().any(|s| s.kind == kind)
    }

    /// The place for the display adapter.
    pub fn display_slot(&self) -> &Slot {
        let kinds = [SlotKind::Video, SlotKind::Agp, SlotKind::PciExpress, SlotKind::BuiltInX1600, SlotKind::BuiltInNv2a];
        let slot = kinds.into_iter().find_map(|k| self.slots.iter().find(|s| s.kind == k));
        slot.expect("every board has a place for a display adapter")
    }

    /// The places for network cards, in the order that [`Board::attach_nic`] counts.
    pub fn nic_slots(&self) -> impl Iterator<Item = &Slot> {
        self.slots.iter().filter(|s| matches!(s.kind, SlotKind::Pci | SlotKind::Lan(_)))
    }

    /// Where the slot `id` comes in [`Spec::nic_slots`].
    pub fn nic_slot(&self, id: &str) -> Option<usize> {
        self.nic_slots().position(|s| s.id == id)
    }
}

impl BoardModel {
    pub const ALL: [BoardModel; 12] = [
        BoardModel::VirtualI440fx,
        BoardModel::VirtualI440bx,
        BoardModel::AsusP3bF,
        BoardModel::AsusA7V133,
        BoardModel::AsusP4b,
        BoardModel::AsusP4P800,
        BoardModel::SonyPcvRx360ds,
        BoardModel::AbitBp6,
        BoardModel::AopenI945GTmVhl,
        BoardModel::GigabyteK8n51Gmf,
        BoardModel::AppleImac41,
        BoardModel::Xbox,
    ];

    pub fn spec(self) -> &'static Spec {
        match self {
            BoardModel::VirtualI440fx => &virtual_i440::FX,
            BoardModel::VirtualI440bx => &virtual_i440::BX,
            BoardModel::AsusP3bF => &asus_p3bf::SPEC,
            BoardModel::AsusA7V133 => &asus_a7v133::SPEC,
            BoardModel::AsusP4b => &asus_p4b::SPEC,
            BoardModel::AsusP4P800 => &asus_p4p800::SPEC,
            BoardModel::SonyPcvRx360ds => &sony_pcv_rx360ds::SPEC,
            BoardModel::AbitBp6 => &abit_bp6::SPEC,
            BoardModel::AopenI945GTmVhl => &aopen_i945gtm_vhl::SPEC,
            BoardModel::GigabyteK8n51Gmf => &gigabyte_k8n51gmf::SPEC,
            BoardModel::AppleImac41 => &apple_imac41::SPEC,
            BoardModel::Xbox => &xbox::SPEC,
        }
    }

    pub fn by_id(id: &str) -> Option<BoardModel> {
        BoardModel::ALL.into_iter().find(|b| b.spec().id == id)
    }

    /// The boot ROMs that may start `bios`. Empty on a board without one.
    pub fn boot_roms(self, bios: &[u8]) -> &'static [Rom] {
        if self == BoardModel::Xbox { xbox::boot_roms(&roms::sha256(bios)) } else { &[] }
    }

    /// The one of `boot_roms` that starts `bios`, from those in `dirs`.
    pub fn find_boot_rom(self, dirs: &[PathBuf], bios: &[u8]) -> Option<roms::Found> {
        match self.boot_roms(bios) {
            [first, rest @ ..] if !rest.is_empty() => {
                roms::find(dirs, std::slice::from_ref(first)).filter(|f| xbox::decrypts(&f.data, bios)).or_else(|| roms::find(dirs, rest))
            }
            wanted => roms::find(dirs, wanted),
        }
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
    if let Gpu::Card(card) = &cfg.gpu
        && !spec.slots.iter().any(|s| card.model.fits(s.kind))
    {
        return Err(format!("the {} needs a slot that the {name} does not have", card.model.name()));
    }
    spec.memory.check(&cfg.memory).map_err(|e| format!("the {name} {e}"))?;
    if !(1..=spec.sockets).contains(&(cfg.cpus / cfg.cpu.threads())) || !cfg.cpus.is_multiple_of(cfg.cpu.threads()) {
        return Err(format!("the {name} takes {}", spec.cpu_count()));
    }
    if cfg.cpus > 1 && !cfg.apic {
        return Err("more than one CPU needs APICs".into());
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
    if cfg.smc_osk.is_some() && !spec.apple() {
        return Err(format!("the {name} has no SMC"));
    }
    Ok(())
}

pub(crate) fn build(cfg: Config) -> Result<Board, String> {
    check(&cfg)?;
    match cfg.board {
        BoardModel::VirtualI440fx | BoardModel::VirtualI440bx => Ok(virtual_i440::build(cfg)),
        BoardModel::AsusP3bF => Ok(asus_p3bf::build(cfg)),
        BoardModel::AsusA7V133 => asus_a7v133::build(cfg),
        BoardModel::AsusP4b => asus_p4b::build(cfg),
        BoardModel::AsusP4P800 => asus_p4p800::build(cfg),
        BoardModel::SonyPcvRx360ds => sony_pcv_rx360ds::build(cfg),
        BoardModel::AbitBp6 => Ok(abit_bp6::build(cfg)),
        BoardModel::AopenI945GTmVhl => aopen_i945gtm_vhl::build(cfg),
        BoardModel::GigabyteK8n51Gmf => gigabyte_k8n51gmf::build(cfg),
        BoardModel::AppleImac41 => apple_imac41::build(cfg),
        BoardModel::Xbox => xbox::build(cfg),
    }
}
