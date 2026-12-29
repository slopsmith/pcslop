//! The command line. An option's first paragraph is its line in `-h`; `--help` shows all of it.

use std::path::PathBuf;

use clap::builder::{PossibleValue, PossibleValuesParser, TypedValueParser};

use crate::{BoardModel, audio, machine, nics, parse_battery, parse_osk, serial, vnc};

/// The version and the commit this binary was built from (see `build.rs`).
pub const VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), " (", env!("SLOP_COMMIT"), ")");

const EXAMPLES: &str = "\
Examples:
  pcslop --cdrom ubuntu.iso --ram 1024
  pcslop --board p4b --nvram p4b-nvram --hda xp.img --gpu radeon
  pcslop --machine machine.json --set 'hardware.memory=[512]'

-h is the short list, --help explains each option and its values.";

/// An x86 PC for Windows XP and Linux guests, on Hypervisor.framework.
#[derive(clap::Parser)]
#[command(name = "pcslop", version = VERSION, max_term_width = 100, after_help = EXAMPLES)]
pub struct Cli {
    /// Board to emulate [default: fx, bx with --gpu radeon and geforce3, i945gtm with --gpu x300 and x1600]
    ///
    /// The virtual boards run SeaBIOS and take every option. The others are real ones: they run their
    /// maker's own BIOS and take only what fits on them.
    #[arg(long, help_heading = "Machine", value_parser = boards())]
    pub board: Option<BoardModel>,
    /// CPU the guest sees [default: the first that the board takes]
    #[arg(long, help_heading = "Machine", value_parser = cpus())]
    pub cpu: Option<x86::cpuid::Model>,
    /// How many CPUs the machine has [default: 1]
    #[arg(long, help_heading = "Machine", value_name = "N")]
    pub cpus: Option<usize>,
    /// Guest RAM in MiB [default: 256, or the snapshot's with --load]
    #[arg(long = "ram", help_heading = "Machine", value_name = "MiB")]
    pub ram_mb: Option<u32>,
    /// IDE controller of a virtual board [default: piix3]
    #[arg(long, help_heading = "Machine", value_name = "CONTROLLER", value_parser = choices([
        PossibleValue::new("piix3").help("The PIIX3's own"),
        PossibleValue::new("ich").alias("ich7").help("An ICH7 parallel ATA controller, which Mac OS X drives with DMA"),
    ]))]
    pub ide: Option<String>,
    /// Add an HPET, which Mac OS X 10.5 and later need
    #[arg(long, help_heading = "Machine")]
    pub hpet: bool,
    /// Add an Apple SMC that holds this 64-character OSK
    ///
    /// Dont Steal Mac OS X needs it to run Apple's protected programs. PCSLOP_SMC_OSK holds the OSK
    /// for a --machine file with an SMC.
    #[arg(long, help_heading = "Machine", value_name = "KEY", value_parser = parse_osk)]
    pub smc_osk: Option<[u8; pc::smc::OSK_LEN]>,
    /// Battery the guest sees: host, off or PERCENT[:ac] [default: host]
    ///
    /// host mirrors the Mac, off is AC power without a battery, and PERCENT is a fixed level that
    /// discharges, or is on AC power when :ac follows it.
    #[arg(long, help_heading = "Machine", value_name = "BATTERY", value_parser = check_battery)]
    pub battery: Option<String>,
    /// Start the guest's clock at YYYY-MM-DD[THH:MM[:SS]] instead of the Mac's time
    ///
    /// The date and time are local. It also replaces the clock of a --load snapshot, and helps with
    /// betas that expire.
    #[arg(long, help_heading = "Machine", value_name = "DATE", value_parser = check_date)]
    pub rtc_base: Option<String>,

    /// Hard disk on the primary master, a raw or VHD image
    #[arg(long, help_heading = "Drives", value_name = "IMG")]
    pub hda: Option<String>,
    /// Hard disk on the primary slave, a raw or VHD image
    #[arg(long, help_heading = "Drives", value_name = "IMG", conflicts_with = "load")]
    pub hdb: Option<String>,
    /// CD-ROM on the secondary master
    #[arg(long, help_heading = "Drives", value_name = "ISO")]
    pub cdrom: Option<String>,
    /// Floppy drive A:, empty without IMG
    #[arg(long, help_heading = "Drives", value_name = "IMG", num_args = 0..=1, default_missing_value = "")]
    pub fda: Option<String>,
    /// Floppy drive B:, empty without IMG
    #[arg(long, help_heading = "Drives", value_name = "IMG", num_args = 0..=1, default_missing_value = "")]
    pub fdb: Option<String>,
    /// Drives to boot from, in order, such as dc [default: the BIOS's own order]
    ///
    /// a and b are the floppy drives, c and e the primary master and slave disks, d the CD-ROM. Real
    /// boards keep the order in their BIOS settings instead.
    #[arg(long, help_heading = "Drives", value_name = "LETTERS", value_parser = machine::parse_boot)]
    pub boot: Option<String>,
    /// Offer SeaBIOS's boot menu (Esc or F12) for a few seconds at startup
    #[arg(long, help_heading = "Drives")]
    pub boot_menu: bool,

    /// Display card [default: stdvga]
    #[arg(long, help_heading = "Display", value_name = "CARD", value_parser = choices([
        PossibleValue::new("stdvga").help("Standard VGA"),
        PossibleValue::new("radeon").help("ATI Radeon 9700 Pro for AGP"),
        PossibleValue::new("x300").help("ATI Radeon X300 for PCI Express"),
        PossibleValue::new("x1600").help("ATI Radeon X1600 for PCI Express"),
        PossibleValue::new("geforce3").help("NVIDIA GeForce 3 for AGP"),
    ]))]
    pub gpu: Option<String>,
    /// Add a 3dfx Voodoo 2 for 3D games, in the last free PCI slot
    ///
    /// The display card's picture passes through it until a game takes the screen.
    #[arg(long, help_heading = "Display")]
    pub voodoo2: bool,
    /// Where the graphics card's 3D engine draws [default: metal]
    ///
    /// PCSLOP_R3D sets the default.
    #[arg(long = "gpu-3d", help_heading = "Display", value_name = "RENDERER", value_parser = choices([
        PossibleValue::new("metal").help("On the Mac's GPU"),
        PossibleValue::new("cpu").help("In software: slow, the reference to compare with"),
    ]))]
    pub gpu_3d: Option<String>,
    /// Run the graphics card's command processor on a thread of its own [default: on]
    ///
    /// PCSLOP_GPU_THREAD sets the default.
    #[arg(long = "gpu-thread", help_heading = "Display", value_name = "SWITCH", value_parser = ["on", "off"])]
    pub gpu_thread: Option<String>,
    /// Run without a window
    #[arg(long, help_heading = "Display")]
    pub headless: bool,
    /// Serve the screen over VNC
    #[arg(long, help_heading = "Display", value_name = "[ADDR:]PORT", value_parser = vnc::parse_addr)]
    pub vnc: Option<String>,

    /// Sound card, of a virtual board but for sblive [default: ac97]
    #[arg(long, help_heading = "Sound", value_name = "CARD", value_parser = choices([
        PossibleValue::new("ac97").alias("ac97-ich").help("An ICH AC'97 controller"),
        PossibleValue::new("ac97-ich2").help("An ICH2 AC'97 controller, which Mac OS X's AppleAC97Audio drives"),
        PossibleValue::new("hda").alias("hda-ich7").help("An ICH7 HD Audio controller with the SigmaTel codec of the first Intel Macs"),
        PossibleValue::new("sblive").help("A Sound Blaster Live! Value, in the last free PCI slot of any board"),
    ]))]
    pub sound: Option<String>,
    /// Leave out the sound card and play nothing on the Mac
    #[arg(long, help_heading = "Sound", conflicts_with_all = ["audio_wav", "audio_silent"])]
    pub no_audio: bool,
    /// Keep the sound card and the PC speaker but play nothing on the Mac
    #[arg(long, help_heading = "Sound")]
    pub audio_silent: bool,
    /// Also record what the guest plays to a WAV file
    #[arg(long, help_heading = "Sound", value_name = "FILE")]
    pub audio_wav: Option<PathBuf>,
    /// How far ahead of the speaker the sound card queues audio, 10 to 300 ms
    #[arg(long, help_heading = "Sound", value_name = "MS", default_value_t = audio::LATENCY_MS, value_parser = clap::value_parser!(u32).range(10..=300))]
    pub audio_latency: u32,

    /// Add a network card, as with QEMU's -nic; may repeat [default: user]
    ///
    /// TYPE is one of:
    ///   user[,hostfwd=...]                           the Mac's network, behind NAT
    ///   socket,mcast=ADDR:PORT[,localaddr=ADDR]      a hub shared over multicast
    ///   none                                         no card
    ///
    /// The first two also take ,mac=XX:XX:XX:XX:XX:XX and ,model=rtl8139 (the default) or ,model=ne2k_pci.
    /// A chip that is built into the board comes first and needs no model.
    #[arg(long, alias = "net", help_heading = "Network and serial ports", value_name = "TYPE[,OPTION...]", verbatim_doc_comment, value_parser = nics::parse)]
    pub nic: Vec<String>,
    /// Leave out the network card
    #[arg(long, help_heading = "Network and serial ports", conflicts_with = "nic")]
    pub no_net: bool,
    /// What COM1 connects to, then COM2 to COM4 when repeated
    ///
    /// TARGET is one of:
    ///   PATH or file:PATH    a file that takes the output
    ///   -                    stderr
    ///   tcp:HOST:PORT        a server to dial, such as softmodem --tcp
    ///   none                 nothing
    #[arg(long, help_heading = "Network and serial ports", value_name = "TARGET", verbatim_doc_comment, value_parser = serial::parse)]
    pub serial: Vec<serial::SerialSpec>,

    /// Plug in a USB keyboard, which Mac OS X needs
    ///
    /// Keys go to it while the guest polls it and to the PS/2 keyboard otherwise.
    #[arg(long, help_heading = "Input")]
    pub usb_keyboard: bool,
    /// What captures the mouse besides Ctrl+Option+G [default: key]
    #[arg(long, help_heading = "Input", value_name = "MODE", value_parser = choices([
        PossibleValue::new("key").help("Nothing else"),
        PossibleValue::new("click").help("A click in the window"),
        PossibleValue::new("auto").help("A click while the guest has no tablet driver"),
    ]))]
    pub capture_mouse: Option<String>,

    /// Connect an HP Color LaserJet 4550 by USB, which prints PDFs into DIR
    #[arg(long, help_heading = "Printer", value_name = "DIR")]
    pub printer: Option<String>,
    /// Ghostscript, which makes the PDFs [default: the installed gs]
    #[arg(long, help_heading = "Printer", value_name = "FILE")]
    pub ghostscript: Option<PathBuf>,

    /// Folder with ROM images, recognized by their contents; may repeat
    ///
    /// PCSLOP_ROMS and ~/Library/Application Support/pcslop/roms are searched too.
    #[arg(long, help_heading = "Firmware", value_name = "DIR")]
    pub roms: Vec<PathBuf>,
    /// Keep the CMOS and flash chip of a real board in DIR, so that its BIOS settings last
    ///
    /// A --machine file keeps them in the nvram folder next to it by default.
    #[arg(long, help_heading = "Firmware", value_name = "DIR")]
    pub nvram: Option<PathBuf>,
    /// The board's BIOS, instead of the one that is found for it
    #[arg(long, help_heading = "Firmware", value_name = "FILE")]
    pub bios: Option<String>,
    /// The Xbox's 512-byte boot ROM, instead of the one in the ROM folders that goes with its BIOS
    #[arg(long, help_heading = "Firmware", value_name = "FILE")]
    pub boot_rom: Option<String>,
    /// SeaBIOS image for the virtual boards
    ///
    /// By default it is references/seabios in a checkout that holds the program or the current folder.
    #[arg(long, help_heading = "Firmware", value_name = "FILE")]
    pub seabios: Option<String>,
    /// VGA BIOS for the stdvga display
    ///
    /// By default it is references/seavgabios, found like --seabios.
    #[arg(long, help_heading = "Firmware", value_name = "FILE")]
    pub vgabios: Option<String>,
    /// Video BIOS for the graphics card, instead of the one in the ROM folders
    #[arg(long, help_heading = "Firmware", value_name = "FILE")]
    pub vga_rom: Option<String>,

    /// Run the machine in a JSON file; the other options change it for this run
    ///
    /// docs/machine-format.md describes the format.
    #[arg(long, help_heading = "Machine files and snapshots", value_name = "FILE")]
    pub machine: Option<PathBuf>,
    /// Change one value of the machine file for this run; may repeat
    ///
    /// For example hardware.slots.pci1.card=ne2k-pci or 'hardware.memory=[512]'. null removes a value.
    #[arg(long, help_heading = "Machine files and snapshots", value_name = "KEY=VALUE", value_parser = machine::parse_set)]
    pub set: Vec<(String, serde_json::Value)>,
    /// Print the machine that the other options describe as a machine file, and exit
    #[arg(long, help_heading = "Machine files and snapshots")]
    pub print_machine: bool,
    /// Print the boards and what fits on them as JSON, and exit
    #[arg(long, help_heading = "Machine files and snapshots")]
    pub list_hardware: bool,
    /// Start from the snapshot in DIR instead of booting
    ///
    /// The control socket's save command makes snapshots.
    #[arg(long, help_heading = "Machine files and snapshots", value_name = "DIR", conflicts_with = "hda")]
    pub load: Option<PathBuf>,

    /// Listen for control commands on this Unix socket
    #[arg(long, help_heading = "Automation and debugging", value_name = "SOCKET")]
    pub control: Option<PathBuf>,
    /// Run the input steps in FILE
    #[arg(long, help_heading = "Automation and debugging", value_name = "FILE")]
    pub script: Option<PathBuf>,
    /// Save a screenshot at SECONDS after start; may repeat
    #[arg(long = "screenshot", help_heading = "Automation and debugging", value_name = "SECONDS:FILE", value_parser = parse_screenshot)]
    pub screenshots: Vec<(f64, PathBuf)>,
    /// Exit successfully once TEXT appears on a text-mode screen
    #[arg(long, help_heading = "Automation and debugging", value_name = "TEXT")]
    pub exit_on_text: Option<String>,
    /// Stop after N instructions
    #[arg(long, help_heading = "Automation and debugging", value_name = "N")]
    pub max_instructions: Option<u64>,
    /// Interpret every instruction instead of translating code
    #[arg(long, help_heading = "Automation and debugging")]
    pub no_jit: bool,
    /// Keep up to this much translated code for each CPU, 32 to 512 MiB [default: 256, less with more than 2 CPUs]
    #[arg(long, help_heading = "Automation and debugging", value_name = "MiB", value_parser = clap::value_parser!(u32).range(machine::JIT_CACHE_MIB))]
    pub jit_cache: Option<u32>,
    /// Log the graphics card's register accesses to FILE
    #[arg(long, help_heading = "Automation and debugging", value_name = "FILE")]
    pub gpu_trace: Option<String>,
}

fn choices<const N: usize>(values: [PossibleValue; N]) -> PossibleValuesParser {
    PossibleValuesParser::new(values)
}

fn boards() -> impl TypedValueParser<Value = BoardModel> {
    PossibleValuesParser::new(BoardModel::ALL.map(|b| {
        let spec = b.spec();
        PossibleValue::new(spec.short).alias(spec.id).help(machine::describe_board(b))
    }))
    .try_map(|v| machine::parse_board(&v))
}

fn cpus() -> impl TypedValueParser<Value = x86::cpuid::Model> {
    PossibleValuesParser::new(machine::CPUS.map(|(id, short, name, _)| PossibleValue::new(short).alias(id).help(name)))
        .try_map(|v| machine::parse_cpu(&v))
}

fn check_battery(v: &str) -> Result<String, String> {
    parse_battery(v).map(|_| v.into())
}

fn check_date(v: &str) -> Result<String, String> {
    pc::rtc::parse_date(v).map(|_| v.into())
}

fn parse_screenshot(v: &str) -> Result<(f64, PathBuf), String> {
    let (secs, path) = v.split_once(':').ok_or("expected SECONDS:FILE")?;
    Ok((secs.parse().map_err(|_| "expected SECONDS:FILE")?, PathBuf::from(path)))
}

#[cfg(test)]
mod tests {
    use clap::{CommandFactory, Parser};

    use super::*;

    #[test]
    fn boards_and_cpus_go_by_their_short_and_their_machine_file_names() {
        for board in BoardModel::ALL {
            for name in [board.spec().short, board.spec().id] {
                assert!(Cli::try_parse_from(["pcslop", "--board", name]).unwrap().board == Some(board), "{name}");
            }
        }
        for (id, short, _, cpu) in machine::CPUS {
            for name in [short, id] {
                assert_eq!(Cli::try_parse_from(["pcslop", "--cpu", name]).unwrap().cpu, Some(cpu), "{name}");
            }
        }
    }

    #[test]
    fn every_option_is_in_a_section_of_the_help() {
        let command = Cli::command();
        let loose: Vec<_> = command.get_arguments().filter(|a| a.get_help_heading().is_none()).map(|a| a.get_id()).collect();
        assert!(loose.is_empty(), "{loose:?}");
    }
}
