mod audio;
mod capture;
mod cpus;
mod host_power;
mod keys;
mod machine;
mod nics;
mod savestate;
mod serial;
mod vnc;
#[cfg(feature = "window")]
mod window;

use std::collections::VecDeque;
use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use pc::battery::{Battery, Power};
use pc::roms::{self, Rom};
use pc::{Board, BoardModel, Config};
use cpus::OtherCpus;
use x86::cpu::Cpu;
use x86::interp::{Exit, step};

struct Args {
    machine: machine::Machine,
    bios: Option<String>,
    seabios: Option<String>,
    roms: Vec<PathBuf>,
    nvram: Option<PathBuf>,
    vgabios: Option<String>,
    vga_rom: Option<String>,
    gpu_trace: Option<String>,
    gpu_3d_metal: bool,
    gpu_thread: bool,
    /// Filled in by `main` once the event channel exists.
    serial_outs: Vec<Box<dyn std::io::Write + Send>>,
    max_instructions: Option<u64>,
    headless: bool,
    screenshots: Vec<(f64, PathBuf)>,
    exit_on_text: Option<String>,
    script: Option<PathBuf>,
    control: Option<PathBuf>,
    vnc: Option<String>,
    audio_wav: Option<PathBuf>,
    audio_latency: u32,
    /// The user described the network cards, so failing to start one is an error.
    nics_asked: bool,
    load: Option<savestate::Snapshot>,
    smc_osk: Option<[u8; pc::smc::OSK_LEN]>,
}

#[derive(Clone, Copy)]
enum BatterySource {
    Host,
    Fixed(Power),
}

/// The version and the commit this binary was built from (see `build.rs`).
const VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), " (", env!("SLOP_COMMIT"), ")");
const BOOT_MENU_MS: u16 = 3000;
const NVRAM_SAVE_INTERVAL: Duration = Duration::from_secs(1);
const SMC_OSK_VAR: &str = "PCSLOP_SMC_OSK";
const BATTERY_USAGE: &str = "host | off | PERCENT[:ac]";

/// `host` mirrors the Mac, `off` has no battery on AC power, and `PERCENT`
/// is a fixed level, discharging unless followed by `:ac`.
fn parse_battery(spec: &str) -> Result<BatterySource, String> {
    let bad = || format!("battery must be {BATTERY_USAGE}, not {spec:?}");
    match spec {
        "host" => Ok(BatterySource::Host),
        "off" => Ok(BatterySource::Fixed(Power::default())),
        _ => {
            let (level, ac) = match spec.strip_suffix(":ac") {
                Some(level) => (level, true),
                None => (spec, false),
            };
            let percent: u8 = level.parse().ok().filter(|&p| p <= 100).ok_or_else(bad)?;
            Ok(BatterySource::Fixed(Power { ac_online: ac, battery: Some(Battery::fake(percent, ac)) }))
        }
    }
}

fn describe_power(p: &Power) -> String {
    let ac = if p.ac_online { "AC online" } else { "AC offline" };
    let Some(b) = p.battery else {
        return format!("{ac}, no battery");
    };
    let direction = if b.charging {
        "charging"
    } else if p.ac_online {
        "idle"
    } else {
        "discharging"
    };
    let rate = b.rate_ma.map_or("unknown rate".into(), |r| format!("{r} mA"));
    format!(
        "{ac}, battery {}% {direction} at {rate}: {}/{} mAh (design {} mAh), {} mV (design {} mV)",
        b.percent(),
        b.remaining_mah,
        b.full_mah,
        b.design_mah,
        b.present_mv,
        b.design_mv
    )
}

/// An x86 PC for Windows XP and Linux guests, on Hypervisor.framework.
#[derive(clap::Parser)]
#[command(name = "pcslop", version = VERSION)]
struct Cli {
    /// The board's BIOS, instead of --seabios or the one that a real board finds in the ROM folders.
    #[arg(long, value_name = "FILE")]
    bios: Option<String>,
    /// SeaBIOS image, which the virtual boards run and real ones ignore [default:
    /// references/seabios in a checkout that holds the program or the current folder]
    #[arg(long, value_name = "FILE")]
    seabios: Option<String>,
    /// Folder with ROM images, recognized by their contents; may repeat. PCSLOP_ROMS and
    /// ~/Library/Application Support/pcslop/roms are searched too.
    #[arg(long, value_name = "DIR")]
    roms: Vec<PathBuf>,
    /// Keep the CMOS and flash chip of a real board in DIR, so that its BIOS settings last
    /// [default: nvram next to the --machine file]
    #[arg(long, value_name = "DIR")]
    nvram: Option<PathBuf>,
    /// VGA BIOS for the stdvga display [default: references/seavgabios, found like --seabios]
    #[arg(long, value_name = "FILE")]
    vgabios: Option<String>,
    /// CPU the guest sees: p2 (a 450 MHz Pentium II), p3 (a 1 GHz Pentium III),
    /// p3-133 (the same on a 133 MHz bus), p4 (a Pentium 4),
    /// p4-400 (a Pentium 4 on a 400 MT/s bus), core2 (a Core 2 Duo E6700 with one core,
    /// SSE3, SSSE3 and PAE, but no long mode), athlon (a 1.33 GHz Athlon) or
    /// athlon-xp (an Athlon XP 1800+) [default: the one that fits the board, p4 on fx and bx]
    #[arg(long, value_name = "p2|p3|p3-133|p4|p4-400|core2|athlon|athlon-xp", value_parser = machine::parse_cpu)]
    cpu: Option<x86::cpuid::Model>,
    /// How many CPUs the machine has.
    #[arg(long, value_name = "N")]
    cpus: Option<usize>,
    /// Board: fx (a virtual 440FX), bx (a virtual 440BX with AGP), p3bf (an ASUS P3B-F,
    /// Intel 440BX), a7v133 (an ASUS A7V133, VIA KT133A), p4b (an ASUS P4B, Intel 845),
    /// p4p800 (an ASUS P4P800, Intel 865PE) or rx360ds (a Sony VAIO PCV-RX360DS, Intel 815E),
    /// all but the first two with their maker's own BIOS [default: fx, or bx with --gpu radeon]
    #[arg(long, value_name = "fx|bx|p3bf|a7v133|p4b|p4p800|rx360ds", value_parser = machine::parse_board)]
    board: Option<BoardModel>,
    /// IDE controller the guest sees: piix3 (the PIIX3's own) or ich (an ICH7 parallel ATA
    /// controller, which Mac OS X drives with DMA instead of word-by-word PIO) [default: piix3]
    #[arg(long, value_name = "piix3|ich", value_parser = ["piix3", "ich", "ich7"])]
    ide: Option<String>,
    /// AC'97 controller the guest sees: ich (82801AA) or ich2 (82801BA, which Mac OS X's
    /// AppleAC97Audio drives) [default: ich]
    #[arg(long, value_name = "ich|ich2", value_parser = ["ich", "ich2"], conflicts_with = "sound")]
    ac97: Option<String>,
    /// Display card: stdvga or radeon (a Radeon 9700 Pro on the AGP bus) [default: stdvga]
    #[arg(long, value_name = "stdvga|radeon", value_parser = ["stdvga", "radeon"])]
    gpu: Option<String>,
    /// A Radeon 9700 Pro's video BIOS, instead of the one in the ROM folders.
    #[arg(long, value_name = "FILE")]
    vga_rom: Option<String>,
    /// Log the Radeon's register accesses to FILE.
    #[arg(long, value_name = "FILE")]
    gpu_trace: Option<String>,
    /// Where the Radeon's 3D engine draws: metal (the default) or cpu, the
    /// reference. PCSLOP_R3D sets the default.
    #[arg(long = "gpu-3d", value_name = "metal|cpu", value_parser = ["metal", "cpu"])]
    gpu_3d: Option<String>,
    /// Run the Radeon's command processor on a thread of its own (on, the
    /// default) or on the emulation thread (off). PCSLOP_GPU_THREAD sets the default.
    #[arg(long = "gpu-thread", value_name = "on|off", value_parser = ["on", "off"])]
    gpu_thread: Option<String>,
    /// CD-ROM image on the secondary master.
    #[arg(long, value_name = "ISO")]
    cdrom: Option<String>,
    /// Raw disk image on the primary master.
    #[arg(long, value_name = "IMG")]
    hda: Option<String>,
    /// Floppy drive A: with this disk image in it, or empty without IMG.
    #[arg(long, value_name = "IMG", num_args = 0..=1, default_missing_value = "")]
    fda: Option<String>,
    /// Floppy drive B: with this disk image in it, or empty without IMG.
    #[arg(long, value_name = "IMG", num_args = 0..=1, default_missing_value = "")]
    fdb: Option<String>,
    /// Raw disk image on the primary slave.
    #[arg(long, value_name = "IMG", conflicts_with = "load")]
    hdb: Option<String>,
    /// What COM1 connects to, then COM2 to COM4 when repeated: a file, - for
    /// stderr, tcp:HOST:PORT to dial a server (e.g. softmodem --tcp), or none.
    #[arg(long, value_name = serial::USAGE, value_parser = serial::parse)]
    serial: Vec<serial::SerialSpec>,
    /// Guest RAM in MiB [default: 256, or the snapshot's with --load].
    #[arg(long = "ram", value_name = "MiB")]
    ram_mb: Option<u32>,
    /// Stop after N instructions.
    #[arg(long, value_name = "N")]
    max_instructions: Option<u64>,
    /// Run without a window.
    #[arg(long)]
    headless: bool,
    /// Interpret every instruction instead of running translated code in the VM.
    #[arg(long)]
    no_jit: bool,
    /// Save a screenshot at SECONDS after start; may repeat.
    #[arg(long = "screenshot", value_name = "SECONDS:PATH", value_parser = parse_screenshot)]
    screenshots: Vec<(f64, PathBuf)>,
    /// Exit successfully once TEXT appears on a text-mode screen.
    #[arg(long, value_name = "TEXT")]
    exit_on_text: Option<String>,
    /// Run the input steps in FILE.
    #[arg(long, value_name = "FILE")]
    script: Option<PathBuf>,
    /// Listen for control commands on this Unix socket.
    #[arg(long, value_name = "SOCKET")]
    control: Option<PathBuf>,
    /// Serve the screen over VNC.
    #[arg(long, value_name = "[ADDR:]PORT", value_parser = vnc::parse_addr)]
    vnc: Option<String>,
    /// Leave out the sound card and play nothing on the Mac.
    #[arg(long, conflicts_with_all = ["audio_wav", "audio_silent"])]
    no_audio: bool,
    /// Sound card: ac97 (an ICH AC'97 controller) or hda (an ICH7 HD Audio controller with
    /// the SigmaTel codec of the first Intel Macs, for guests without AC'97 drivers) [default: ac97]
    #[arg(long, value_name = "ac97|hda", value_parser = ["ac97", "hda"])]
    sound: Option<String>,
    /// Also record what the guest plays to a WAV file.
    #[arg(long, value_name = "PATH")]
    audio_wav: Option<PathBuf>,
    /// Keep the sound card and the PC speaker in real time but play nothing on the Mac.
    #[arg(long)]
    audio_silent: bool,
    /// How far ahead of the speaker the sound card queues audio.
    #[arg(long, value_name = "MS", default_value_t = audio::LATENCY_MS, value_parser = clap::value_parser!(u32).range(10..=300))]
    audio_latency: u32,
    /// Leave out the network card.
    #[arg(long, conflicts_with = "nic")]
    no_net: bool,
    /// A network card, as with QEMU's -nic: user[,hostfwd=...] or a hub shared
    /// over multicast, socket,mcast=230.0.0.1:1234. May repeat [default: user].
    #[arg(long, alias = "net", value_name = "TYPE[,OPTION...]", value_parser = nics::parse)]
    nic: Vec<String>,
    /// Battery the guest sees: host mirrors the Mac, or a fixed PERCENT[:ac].
    #[arg(long, value_name = BATTERY_USAGE, value_parser = check_battery, conflicts_with = "no_battery")]
    battery: Option<String>,
    /// No battery: the guest runs on AC power.
    #[arg(long)]
    no_battery: bool,
    /// Add an HPET, which Mac OS X 10.5 and later need.
    #[arg(long)]
    hpet: bool,
    /// Add an Apple SMC that gives Mac OS X this 64-character OSK, which
    /// Dont Steal Mac OS X needs to run Apple's protected programs. PCSLOP_SMC_OSK
    /// holds the OSK for a --machine file with an SMC.
    #[arg(long, value_name = "KEY", value_parser = parse_osk)]
    smc_osk: Option<[u8; pc::smc::OSK_LEN]>,
    /// Plug in a USB keyboard. Keys go to it while the guest polls it and
    /// to the PS/2 keyboard otherwise. Mac OS X has no PS/2 driver.
    #[arg(long)]
    usb_keyboard: bool,
    /// Start the guest's clock at this local date and time instead of the Mac's
    /// (also over a --load snapshot's), e.g. for betas that expire.
    #[arg(long, value_name = "YYYY-MM-DD[THH:MM[:SS]]", value_parser = check_date)]
    rtc_base: Option<String>,
    /// Run the machine in a JSON file (docs/machine-format.md). The other options change it for this run.
    #[arg(long, value_name = "FILE")]
    machine: Option<PathBuf>,
    /// Change one value of the machine file for this run, e.g. hardware.slots.pci1.card=ne2k-pci
    /// or hardware.memory=[512]; null removes it. May repeat.
    #[arg(long, value_name = "KEY=VALUE", value_parser = machine::parse_set)]
    set: Vec<(String, serde_json::Value)>,
    /// Print the machine that the other options describe as a machine file, and exit.
    #[arg(long)]
    print_machine: bool,
    /// Print the boards and what fits on them as JSON, and exit.
    #[arg(long)]
    list_hardware: bool,
    /// Start from the snapshot in DIR (made with the control socket's save) instead of booting.
    #[arg(long, value_name = "DIR", conflicts_with = "hda")]
    load: Option<PathBuf>,
    /// What captures the mouse besides Ctrl+Option+G: key (nothing else), click
    /// (a click in the window) or auto (a click while the guest has no tablet driver) [default: key]
    #[arg(long, value_name = "key|click|auto", value_parser = ["key", "click", "auto"])]
    capture_mouse: Option<String>,
    /// Drives to boot from, in order: a and b are the floppy drives, c and e
    /// the primary master and slave disks, d the CD-ROM [default: the BIOS's own order].
    #[arg(long, value_name = "ORDER", value_parser = machine::parse_boot)]
    boot: Option<String>,
    /// Offer SeaBIOS's boot menu (Esc or F12) for a few seconds at startup.
    #[arg(long)]
    boot_menu: bool,
}

fn check_battery(v: &str) -> Result<String, String> {
    parse_battery(v).map(|_| v.into())
}

fn check_date(v: &str) -> Result<String, String> {
    pc::rtc::parse_date(v).map(|_| v.into())
}

fn parse_screenshot(v: &str) -> Result<(f64, PathBuf), String> {
    let (secs, path) = v.split_once(':').ok_or("expected SECONDS:PATH")?;
    Ok((secs.parse().map_err(|_| "expected SECONDS:PATH")?, PathBuf::from(path)))
}

/// What the command line asks for, or None if it only wanted something printed.
fn parse_args() -> Result<Option<Args>, String> {
    let (argv, source) = machine::expand(std::env::args_os().collect())?;
    let matches = <Cli as clap::CommandFactory>::command().args_override_self(true).get_matches_from(argv);
    let cli = <Cli as clap::FromArgMatches>::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());
    let mut roms = cli.roms.clone();
    roms.extend(std::env::var_os("PCSLOP_ROMS").iter().flat_map(std::env::split_paths));
    roms.extend(std::env::home_dir().map(|h| h.join("Library/Application Support/pcslop/roms")));
    if cli.list_hardware {
        println!("{:#}", machine::hardware(&roms));
        return Ok(None);
    }
    let load = cli.load.as_deref().map(savestate::read).transpose()?;
    let described = machine::describe(source.as_ref(), &cli, load.as_ref().map(|s| s.machine.ram_bytes >> 20))?;
    let mut machine = machine::build(&described)?;
    if cli.print_machine {
        println!("{described:#}");
        return Ok(None);
    }
    if load.is_some() {
        machine.disks = [None, None];
        machine.cdrom = cli.cdrom;
    }
    if !machine.radeon && (cli.vga_rom.is_some() || cli.gpu_trace.is_some()) {
        return Err("--vga-rom and --gpu-trace go with a Radeon".into());
    }
    if cli.nvram.is_some() && !machine.board.vendor_bios() {
        return Err(format!("--nvram goes with a real board; the {} keeps nothing", machine.board.spec().name));
    }
    let own_nvram = source.as_ref().filter(|_| machine.board.vendor_bios()).map(|s| s.folder.join("nvram"));
    let smc_osk = match cli.smc_osk {
        _ if !machine.smc => None,
        Some(key) => Some(key),
        None => {
            let key = std::env::var(SMC_OSK_VAR).map_err(|_| format!("the machine has an Apple SMC, so {SMC_OSK_VAR} must hold its OSK"))?;
            Some(parse_osk(&key).map_err(|e| format!("{SMC_OSK_VAR}: {e}"))?)
        }
    };
    let renderer = machine.renderer.clone().or_else(|| std::env::var("PCSLOP_R3D").ok());
    Ok(Some(Args {
        bios: cli.bios,
        seabios: cli.seabios,
        roms,
        nvram: cli.nvram.or(own_nvram),
        vgabios: cli.vgabios,
        vga_rom: cli.vga_rom,
        gpu_trace: cli.gpu_trace,
        gpu_3d_metal: renderer.as_deref() != Some("cpu"),
        gpu_thread: !matches!(cli.gpu_thread.or_else(|| std::env::var("PCSLOP_GPU_THREAD").ok()).as_deref(), Some("off" | "0")),
        serial_outs: Vec::new(),
        max_instructions: cli.max_instructions,
        headless: cli.headless,
        screenshots: cli.screenshots,
        exit_on_text: cli.exit_on_text,
        script: cli.script,
        control: cli.control,
        vnc: cli.vnc,
        audio_wav: cli.audio_wav,
        audio_latency: cli.audio_latency,
        nics_asked: source.is_some() || !cli.nic.is_empty(),
        load,
        smc_osk,
        machine,
    }))
}

fn parse_osk(s: &str) -> Result<[u8; pc::smc::OSK_LEN], String> {
    s.as_bytes().try_into().map_err(|_| format!("the OSK is {} bytes, not {}", s.len(), pc::smc::OSK_LEN))
}

enum Event {
    /// A key the window or VNC client pressed (true) or released, straight away.
    Key(u16, bool),
    /// Scancodes to press (true) and release, in order at a typing pace; the
    /// sender hears "ok" once the last one reached the guest.
    Keys(Vec<(u16, bool)>, Sender<String>),
    /// Bytes for the guest to receive on a COM port, counted from 0.
    Serial(usize, Vec<u8>),
    /// PS/2 mouse motion (positive dy is up), wheel detents and buttons.
    Mouse(i32, i32, i32, u8),
    /// Host pointer: absolute position (0..=`usb::MAX_COORD` on each axis),
    /// relative motion for PS/2, buttons and wheel detents.
    Pointer {
        x: u16,
        y: u16,
        dx: i32,
        dy: i32,
        buttons: u8,
        wheel: i32,
    },
    /// Tablet position in guest screen pixels, buttons and wheel detents.
    Tablet(u32, u32, u8, i32),
    Screenshot(PathBuf),
    /// A control-socket query answered by the emulator thread.
    Query(String, Sender<String>),
    PowerButton,
    HostPower(Power),
    Battery(BatterySource),
    Quit,
}

#[derive(Default)]
struct Frame {
    pixels: Vec<u32>,
    width: u32,
    height: u32,
    seq: u64,
}

#[derive(Default)]
struct Shared {
    frame: Mutex<Frame>,
    done: AtomicBool,
    instructions: AtomicU64,
    /// The guest gets relative PS/2 motion only and tablet input is dropped.
    mouse_captured: AtomicBool,
    tablet_in_use: AtomicBool,
    /// Wakes the window when a frame, the capture state or `done` changes.
    wake: Mutex<Option<Box<dyn Fn() + Send>>>,
}

impl Shared {
    fn wake(&self) {
        if let Some(wake) = &*self.wake.lock().unwrap() {
            wake();
        }
    }
}

fn dump(cpu: &Cpu) {
    let r = &cpu.regs;
    eprintln!(
        "eax={:08x} ecx={:08x} edx={:08x} ebx={:08x} esp={:08x} ebp={:08x} esi={:08x} edi={:08x}",
        r[0], r[1], r[2], r[3], r[4], r[5], r[6], r[7]
    );
    let s = &cpu.segs;
    eprintln!(
        "eip={:08x} eflags={:08x} cs={:04x} ss={:04x} ds={:04x} es={:04x} cr0={:08x} cr3={:08x}",
        cpu.eip, cpu.eflags, s[1].selector, s[2].selector, s[3].selector, s[0].selector, cpu.cr0, cpu.cr3
    );
}

/// The 80x25 text-mode screen as 25 newline-separated rows, with non-ASCII
/// characters shown as spaces.
fn text_screen(board: &mut Board) -> String {
    (0..25)
        .map(|row| {
            let line: String = (0..80)
                .map(|col| {
                    let b = x86::bus::Bus::read8(board, 0xb8000 + 2 * (row * 80 + col));
                    if b.is_ascii_graphic() || b == b' ' { b as char } else { ' ' }
                })
                .collect();
            line.trim_end().to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn save_png(path: &PathBuf, f: &Frame) -> Result<(), String> {
    if f.width == 0 {
        return Err("no picture to save yet".into());
    }
    let mut part = path.clone().into_os_string();
    part.push(".part");
    let part = PathBuf::from(part);
    let file = std::fs::File::create(&part).map_err(|e| e.to_string())?;
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), f.width, f.height);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    let mut w = enc.write_header().map_err(|e| e.to_string())?;
    let rgb: Vec<u8> = f.pixels.iter().flat_map(|p| [(p >> 16) as u8, (p >> 8) as u8, *p as u8]).collect();
    w.write_image_data(&rgb).map_err(|e| e.to_string())?;
    w.finish().map_err(|e| e.to_string())?;
    std::fs::rename(&part, path).map_err(|e| e.to_string())
}

/// Saves the shown frame on a thread of its own: encoding takes about 30 ms,
/// which would otherwise stall the guest and lengthen the frame it is drawing.
fn save_png_in_background(path: PathBuf, shared: &Shared) {
    let f = {
        let f = shared.frame.lock().unwrap();
        Frame { pixels: f.pixels.clone(), width: f.width, height: f.height, seq: f.seq }
    };
    std::thread::spawn(move || match save_png(&path, &f) {
        Ok(()) => eprintln!("saved {}", path.display()),
        Err(e) => eprintln!("screenshot failed: {e}"),
    });
}

/// Steps from a `--script` file, run against the text-mode screen:
/// `wait TEXT`, `key NAME[+NAME]`, `type TEXT`, `sleep SECONDS`, `shot PATH`, `quit`.
struct Script {
    steps: VecDeque<String>,
    sleep_until: Option<Instant>,
}

enum ScriptAction {
    Idle,
    Event(Event),
    Quit,
}

impl Script {
    fn load(path: &PathBuf) -> std::io::Result<Script> {
        let text = std::fs::read_to_string(path)?;
        let steps = text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).map(String::from).collect();
        Ok(Script { steps, sleep_until: None })
    }

    fn poll(&mut self, board: &mut Board, keyq: &mut KeyQueue) -> ScriptAction {
        if self.sleep_until.is_some_and(|t| Instant::now() < t) || !keyq.pending.is_empty() {
            return ScriptAction::Idle;
        }
        self.sleep_until = None;
        let Some(step) = self.steps.front().cloned() else { return ScriptAction::Idle };
        let (cmd, rest) = step.split_once(' ').unwrap_or((step.as_str(), ""));
        let action = match cmd {
            "wait" => {
                if !text_screen(board).contains(rest) {
                    return ScriptAction::Idle;
                }
                eprintln!("script: saw {rest:?}");
                ScriptAction::Idle
            }
            "key" | "type" => {
                if let Ok(Some(keys)) = input_keys(&step) {
                    keyq.pending.extend(keys.into_iter().map(|(c, down)| Queued::Key(c, down)));
                }
                ScriptAction::Idle
            }
            "sleep" => {
                self.sleep_until = Some(Instant::now() + Duration::from_secs_f64(rest.parse().unwrap_or(1.0)));
                ScriptAction::Idle
            }
            "shot" => ScriptAction::Event(Event::Screenshot(PathBuf::from(rest))),
            "quit" => ScriptAction::Quit,
            other => {
                eprintln!("script: unknown step {other:?}");
                ScriptAction::Idle
            }
        };
        self.steps.pop_front();
        action
    }
}

enum Queued {
    Key(u16, bool),
    Done(Sender<String>),
}

/// Keys from scripts and control commands, released into the guest at a human pace.
#[derive(Default)]
struct KeyQueue {
    pending: VecDeque<Queued>,
    next: Option<Instant>,
}

impl KeyQueue {
    fn poll(&mut self, board: &mut Board) {
        loop {
            match self.pending.front() {
                Some(Queued::Done(_)) => {
                    if let Some(Queued::Done(tx)) = self.pending.pop_front() {
                        tx.send("ok".into()).ok();
                    }
                }
                Some(&Queued::Key(code, down)) => {
                    let now = Instant::now();
                    if self.next.is_some_and(|t| now < t) {
                        return;
                    }
                    self.pending.pop_front();
                    board.key(code, down);
                    self.next = Some(now + Duration::from_millis(25));
                }
                None => return,
            }
        }
    }
}

/// The scancodes a `type`, `key`, `down` or `up` command presses and
/// releases, or None for any other command.
fn input_keys(line: &str) -> Result<Option<Vec<(u16, bool)>>, String> {
    let (cmd, rest) = line.split_once(' ').unwrap_or((line, ""));
    Ok(Some(match cmd {
        "type" => {
            let mut out = Vec::new();
            for (code, shift) in rest.chars().filter_map(keys::char_key) {
                if shift {
                    out.push((0x2a, true));
                }
                out.extend([(code, true), (code, false)]);
                if shift {
                    out.push((0x2a, false));
                }
            }
            out
        }
        "key" => {
            let codes: Option<Vec<u16>> = rest.split('+').map(keys::by_name).collect();
            let codes = codes.ok_or_else(|| format!("unknown key in {rest}"))?;
            codes.iter().map(|&c| (c, true)).chain(codes.iter().rev().map(|&c| (c, false))).collect()
        }
        "down" | "up" => {
            let code = keys::by_name(rest.trim()).ok_or_else(|| format!("unknown key {rest}"))?;
            vec![(code, cmd == "down")]
        }
        _ => return Ok(None),
    }))
}

// Guest speed follows this thread's core: keep it off the efficiency cores.
#[cfg(target_os = "macos")]
fn interactive_qos() {
    const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;
    unsafe extern "C" {
        fn pthread_set_qos_class_self_np(class: u32, relative_priority: i32) -> i32;
    }
    unsafe { pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0) };
}

#[cfg(not(target_os = "macos"))]
fn interactive_qos() {}

fn emulate(mut args: Args, board_cfg: Config, events: Receiver<Event>, shared: Arc<Shared>) -> ExitCode {
    let mut board = match Board::new(board_cfg) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    if let Some(dir) = args.nvram.as_ref().filter(|_| args.load.is_none())
        && let Err(e) = board.keep_nonvolatile(dir)
    {
        eprintln!("cannot keep the BIOS settings in {}: {e}", dir.display());
        return ExitCode::FAILURE;
    }
    if !args.machine.boot.is_empty() {
        board.set_boot_order(&args.machine.boot);
    }
    if args.machine.boot_menu {
        board.enable_boot_menu(BOOT_MENU_MS);
    }
    if let Some(path) = args.machine.cdrom.as_ref().filter(|_| args.load.is_none())
        && let Err(e) = board.attach_cdrom(path)
    {
        eprintln!("cannot open {path}: {e}");
        return ExitCode::FAILURE;
    }
    let mut audio_out = match audio::HostAudio::new(!args.machine.audio_silent, args.audio_wav.as_deref(), args.audio_latency) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("cannot start audio: {e}");
            return ExitCode::FAILURE;
        }
    };
    let speaker = (!args.machine.audio_silent || args.audio_wav.is_some()).then(|| audio_out.start_with_speaker());
    if let Some(s) = &speaker {
        board.plug_speaker(s.clone());
    }
    let mut _speaker_only = None;
    let added = match args.machine.sound {
        Some(machine::SoundCard::Ac97(model)) => board.add_ac97(Some(model), Box::new(audio_out)),
        Some(machine::SoundCard::Hda) => board.add_hda(Box::new(audio_out)),
        None if board.has_onboard_sound() => board.add_ac97(None, Box::new(audio_out)),
        None => {
            _speaker_only = Some(audio_out);
            Ok(())
        }
    };
    if let Err(e) = added {
        eprintln!("{e}");
        return ExitCode::FAILURE;
    }
    for (n, floppy) in args.machine.floppies.iter().enumerate() {
        if let Some(path) = floppy
            && let Err(e) = board.add_floppy_drive(n, Some(path.as_str()).filter(|p| !p.is_empty()))
        {
            eprintln!("cannot open {path}: {e}");
            return ExitCode::FAILURE;
        }
    }
    for (slot, disk) in args.machine.disks.iter().enumerate() {
        if let Some(path) = disk
            && let Err(e) = board.attach_disk_at(path, slot)
        {
            eprintln!("cannot open {path}: {e}");
            return ExitCode::FAILURE;
        }
    }
    for (n, out) in std::mem::take(&mut args.serial_outs).into_iter().enumerate() {
        if n == 0 {
            board.set_serial_output(out);
        } else if let Err(e) = board.add_serial_port(out) {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    }
    let mut jit = if args.machine.jit {
        let (ptr, len) = board.ram_region();
        let vm = unsafe { jit::SharedVm::new(ptr, len, args.machine.cpus) }.map(Arc::new);
        match vm.and_then(|vm| jit::Jit::for_cpu(vm, 0)) {
            Ok(j) => Some(j),
            Err(e) => {
                eprintln!("cannot start the VM: {e}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        None
    };
    if let Some(j) = &jit {
        let vm = j.shared().clone();
        let shared = shared.clone();
        std::thread::spawn(move || {
            while !shared.done.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_micros(500));
                vm.kick_all();
            }
        });
    }
    let start_net = {
        let emu = std::thread::current();
        let kicker = jit.as_ref().map(|j| j.kicker());
        move |spec: &nics::NicSpec| {
            let emu = emu.clone();
            let wake = Box::new(move || {
                emu.unpark();
                if let Some(k) = &kicker {
                    k.kick();
                }
            });
            match &spec.network {
                nics::Network::User(cfg) => net::start_user_network(cfg, wake),
                nics::Network::Mcast(cfg) => net::mcast::Mcast::start(cfg, spec.mac, wake).map(|m| Box::new(m) as Box<dyn net::Backend>),
                nics::Network::Unplugged => Ok(Box::new(net::Unplugged) as Box<dyn net::Backend>),
            }
        }
    };
    if std::env::var_os("PCSLOP_AUDIO_SYNC").is_none() {
        let emu = std::thread::current();
        let kicker = jit.as_ref().map(|j| j.kicker());
        board.start_audio_thread(Box::new(move || {
            emu.unpark();
            if let Some(k) = &kicker {
                k.kick();
            }
        }));
    }
    if std::env::var_os("PCSLOP_IDE_SYNC").is_none() {
        let emu = std::thread::current();
        let kicker = jit.as_ref().map(|j| j.kicker());
        board.start_ide_thread(Box::new(move || {
            emu.unpark();
            if let Some(k) = &kicker {
                k.kick();
            }
        }));
    }
    if args.gpu_thread {
        let emu = std::thread::current();
        let kicker = jit.as_ref().map(|j| j.kicker());
        board.start_gpu_thread(Box::new(move || {
            emu.unpark();
            if let Some(k) = &kicker {
                k.kick();
            }
        }));
        let sink = shared.clone();
        board.set_frame_sink(Box::new(move |pixels, w, h| {
            let mut f = sink.frame.lock().unwrap();
            std::mem::swap(&mut f.pixels, pixels);
            f.width = w;
            f.height = h;
            f.seq += 1;
            drop(f);
            sink.wake();
        }));
    }
    for (slot, spec) in &args.machine.nics {
        let backend = match start_net(spec) {
            Err(e) if !args.nics_asked => {
                eprintln!("the network card has no cable: {e}");
                Ok(Box::new(net::Unplugged) as Box<dyn net::Backend>)
            }
            started => started,
        };
        if let Err(e) = backend.and_then(|b| board.attach_nic(*slot, spec.model, spec.mac, b)) {
            let place = args.machine.board.spec().nic_slots().nth(*slot).map_or("?", |s| s.name);
            eprintln!("cannot start the network card in {place}: {e}");
            return ExitCode::FAILURE;
        }
    }
    let mut cpu = Cpu::new();
    cpu.model = args.machine.cpu;
    cpu.tsc_repeats = args.machine.cpus > 1;
    cpu.reset();
    cpu.start_host_tsc();
    let (mut others, mut board) = OtherCpus::new(board, jit.as_ref().map(|j| j.shared().clone()), args.machine.cpus);
    others.start(&cpu);
    let mut media = savestate::Media { hda: args.machine.disks[0].as_ref().map(PathBuf::from) };
    if let Some(snap) = args.load.take() {
        let iso = args.machine.cdrom.as_deref().map(Path::new);
        match others.with(&mut board, |board, others| savestate::restore(&snap, &mut cpu, others, board, iso)) {
            Ok((m, msg)) => {
                eprintln!("{msg}");
                media = m;
            }
            Err(e) => {
                eprintln!("{e}");
                return ExitCode::FAILURE;
            }
        }
    }
    if let Some(base) = args.machine.clock {
        board.set_rtc_base(base);
    }
    let started = Instant::now();
    let mut executed: u64 = 0;
    let mut keyq = KeyQueue::default();
    let mut mirror_host = matches!(args.machine.battery, BatterySource::Host);
    let mut paused = false;
    let pause_on_reset = std::env::var_os("PCSLOP_PAUSE_ON_RESET").is_some();
    let mut paused_for_reset = false;
    let mut last_status = (Instant::now(), 0u64);
    let mut time = HostTime::default();
    let mut last_time = HostTime::default();
    let mut last_stats = jit::Stats::default();
    let mut last_apic = pc::apic::Stats::default();
    let mut last_nic: Vec<net::Stats> = Vec::new();
    let mut last_aperture = 0;
    let mut last_ide = (0, 0);
    let mut script = match args.script.as_ref().map(Script::load).transpose() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("cannot read script: {e}");
            return ExitCode::FAILURE;
        }
    };
    let mut next_frame = Instant::now();
    let mut next_nvram_save = Instant::now() + NVRAM_SAVE_INTERVAL;
    let mut scratch = Vec::new();
    // Sleeps of the emulation thread that `stall` asks for: how long, how often, and the next one.
    let mut stall: Option<(Duration, Duration, Instant)> = None;

    let code = 'run: loop {
        board.give_way();
        let mut outcome = None;
        let irq_due = cpu.flag(x86::cpu::flags::IF) && x86::bus::Bus::intr(&mut board);
        if let Some(j) = jit.as_mut()
            && jit::supported(&cpu)
            && !cpu.halted
            && !irq_due
        {
            let t = Instant::now();
            let fb = board.framebuffer();
            j.set_pm_timer(board.pm_timer());
            let r = unsafe { j.shared().set_framebuffer(fb) }.and_then(|_| j.shared().set_shadowed_rom(board.shadowed_rom())).and_then(|_| j.run(&mut cpu, &mut board));
            time.jit += t.elapsed();
            match r {
                Ok(jit::RunExit::Kicked) => {}
                Ok(jit::RunExit::Interp(e)) => outcome = Some(e),
                Err(e) => {
                    eprintln!("VM error: {e}");
                    dump(&cpu);
                    break 'run ExitCode::FAILURE;
                }
            }
            if others.failed() {
                break 'run ExitCode::FAILURE;
            }
        } else {
            let t = Instant::now();
            let mode = jit::mode(&cpu) as usize;
            for _ in 0..1024 {
                let e = step(&mut cpu, &mut board);
                if e != Exit::Continue {
                    outcome = Some(e);
                    break;
                }
                executed += 1;
                if jit.is_some() && jit::supported(&cpu) {
                    break;
                }
            }
            time.interp += t.elapsed();
            time.interp_by_mode[mode] += t.elapsed();
        }
        match outcome {
            Some(Exit::Halted) => {
                if !cpu.flag(x86::cpu::flags::IF) && board.halted_for_good() {
                    cpu.reset();
                    continue;
                }
                let wait = board.next_event_ns().min(1_000_000);
                let t = Instant::now();
                board.sleep(Duration::from_nanos(wait));
                time.halted += t.elapsed();
            }
            Some(Exit::Shutdown) => {
                eprintln!("triple fault after {executed} instructions; resetting");
                dump(&cpu);
                cpu.reset();
                others.reset(&mut board, &cpu);
                board.reset();
            }
            Some(Exit::Unimplemented { eip, what }) => {
                eprintln!("unimplemented at {eip:#x}: {what} after {executed} instructions");
                dump(&cpu);
                break 'run ExitCode::FAILURE;
            }
            _ => {}
        }
        let jit_insns = jit.as_mut().map_or(0, |j| j.instructions());
        shared.instructions.store(executed + jit_insns + others.instructions(), Ordering::Relaxed);
        board.set_irq(13, cpu.ferr_pending);
        board.tick();
        if let Some((len, every, next)) = stall.as_mut()
            && Instant::now() >= *next
        {
            std::thread::sleep(*len);
            *next = Instant::now() + *every;
        }
        if board.reset_requested() {
            eprintln!("guest requested a reset after {executed} instructions");
            dump(&cpu);
            if pause_on_reset && !paused_for_reset {
                paused_for_reset = true;
                paused = true;
                continue;
            }
            paused_for_reset = false;
            save_nonvolatile(&mut board);
            cpu.reset();
            others.reset(&mut board, &cpu);
            board.reset();
        }
        if board.power_off_requested() {
            eprintln!("guest powered off");
            break ExitCode::SUCCESS;
        }
        keyq.poll(&mut board);
        if let Some(sc) = script.as_mut() {
            match sc.poll(&mut board, &mut keyq) {
                ScriptAction::Idle => {}
                ScriptAction::Event(Event::Screenshot(path)) => {
                    if let Some((w, h)) = board.render(&mut scratch) {
                        let f = Frame { pixels: scratch.clone(), width: w, height: h, seq: 0 };
                        match save_png(&path, &f) {
                            Ok(()) => eprintln!("saved {}", path.display()),
                            Err(e) => eprintln!("screenshot failed: {e}"),
                        }
                    }
                }
                ScriptAction::Event(_) => {}
                ScriptAction::Quit => break ExitCode::SUCCESS,
            }
        }
        shared.tablet_in_use.store(board.tablet_in_use(), Ordering::Relaxed);
        while let Ok(ev) = events.try_recv() {
            match ev {
                Event::Key(code, down) => board.key(code, down),
                Event::Keys(keys, done) => {
                    keyq.pending.extend(keys.into_iter().map(|(c, down)| Queued::Key(c, down)));
                    keyq.pending.push_back(Queued::Done(done));
                }
                Event::Serial(port, bytes) => board.serial_input(port, &bytes),
                Event::Mouse(dx, dy, wheel, b) => board.mouse_motion(dx, dy, wheel, b),
                // With a tablet driver, PS/2 too would move the cursor and click twice.
                Event::Pointer { x, y, dx, dy, buttons, wheel } => {
                    if board.tablet_in_use() && !shared.mouse_captured.load(Ordering::Relaxed) {
                        board.tablet(x, y, buttons, wheel);
                    } else {
                        board.mouse_motion(dx, dy, wheel, buttons);
                    }
                }
                Event::Tablet(..) if shared.mouse_captured.load(Ordering::Relaxed) => {}
                Event::Tablet(px, py, buttons, wheel) => {
                    let (w, h) = {
                        let f = shared.frame.lock().unwrap();
                        (f.width, f.height)
                    };
                    board.tablet(pixel_to_tablet(px, w), pixel_to_tablet(py, h), buttons, wheel);
                }
                Event::Screenshot(path) => save_png_in_background(path, &shared),
                Event::Query(q, reply) => {
                    let (cmd, rest) = q.split_once(' ').unwrap_or((q.as_str(), ""));
                    let answer = match cmd {
                        "screen" => text_screen(&mut board),
                        "cdrom" if rest.trim().is_empty() => board.cdrom().unwrap_or("empty").to_string(),
                        "cdrom" => match board.change_cdrom(Some(rest.trim())) {
                            Ok(()) => "ok".into(),
                            Err(e) => format!("cannot open {}: {e}", rest.trim()),
                        },
                        "fda" | "fdb" => {
                            let n = (cmd == "fdb") as usize;
                            match rest.trim() {
                                "" if board.has_floppy_drive(n) => board.floppy(n).unwrap_or("empty").to_string(),
                                "" => "no such drive".into(),
                                path => match board.change_floppy(n, Some(path)) {
                                    Ok(()) => "ok".into(),
                                    Err(e) => format!("cannot open {path}: {e}"),
                                },
                            }
                        }
                        "eject" => match rest.trim() {
                            "" | "cdrom" => {
                                let _ = board.change_cdrom(None);
                                "ok".into()
                            }
                            "fda" | "fdb" => match board.change_floppy((rest.trim() == "fdb") as usize, None) {
                                Ok(()) => "ok".into(),
                                Err(e) => e.to_string(),
                            },
                            other => format!("no drive called {other}"),
                        },
                        "regs" => format_regs(&cpu) + &others.describe(),
                        "battery" => {
                            let source = if mirror_host { "mirroring the host" } else { "fixed" };
                            format!("{} ({source})", describe_power(&board.power()))
                        }
                        "status" => {
                            let jit_insns = jit.as_mut().map_or(0, |j| j.instructions());
                            let total = executed + jit_insns + others.instructions();
                            let now = Instant::now();
                            let (t, n) = last_status;
                            let span = now.duration_since(t).as_secs_f64();
                            let mips = total.saturating_sub(n) as f64 / span / 1e6;
                            last_status = (now, total);
                            let pct = |a: Duration, b: Duration| 100.0 * (a - b).as_secs_f64() / span;
                            let host = format!(
                                "host: jit {:.0}% interp {:.0}% halted {:.0}% over {span:.1}s",
                                pct(time.jit, last_time.jit),
                                pct(time.interp, last_time.interp),
                                pct(time.halted, last_time.halted)
                            );
                            let by_mode = jit::Mode::ALL
                                .iter()
                                .map(|&m| format!("{} {:.0}%", m.name(), pct(time.interp_by_mode[m as usize], last_time.interp_by_mode[m as usize])))
                                .collect::<Vec<_>>()
                                .join(" ");
                            let host = format!("{host} (interp {by_mode})");
                            last_time = time;
                            let mode = if jit.is_some() && jit::supported(&cpu) { "jit" } else { "interp" };
                            let mut out = format!(
                                "time {:.1}s instructions {total} ({jit_insns} translated) mips {mips:.1} mode {mode} cpl {} halted {} smm {} paused {paused} post code {:02x}\n{}",
                                started.elapsed().as_secs_f64(),
                                cpu.cpl(),
                                cpu.halted,
                                cpu.smm,
                                board.post_code(),
                                format_regs(&cpu) + &others.describe()
                            );
                            let [m, sl] = board.pic().registers();
                            out += &format!(
                                "\n{host} timer backlog {} pic irr/isr/imr {:02x}/{:02x}/{:02x} {:02x}/{:02x}/{:02x}",
                                board.timer_backlog(),
                                m.0,
                                m.1,
                                m.2,
                                sl.0,
                                sl.1,
                                sl.2
                            );
                            if let Some(a) = board.describe_audio() {
                                out += &format!("\n{a}");
                            }
                            if let Some(g) = board.describe_gpu() {
                                out += &format!("\n{g}");
                            }
                            if let Some(l) = board.lapic() {
                                let (a, b) = (l.stats, last_apic);
                                let r = |x: u64, y: u64| (x - y) as f64 / span;
                                out += &format!(
                                    "\napic/s: reads {:.0} writes {:.0} tpr reads {:.0} tpr writes {:.0} eoi {:.0} | ppr {:02x}",
                                    r(a.reads, b.reads),
                                    r(a.writes, b.writes),
                                    r(a.tpr_reads, b.tpr_reads),
                                    r(a.tpr_writes, b.tpr_writes),
                                    r(a.eois, b.eois),
                                    l.ppr()
                                );
                                last_apic = a;
                            }
                            let nic_stats = board.nic_stats();
                            last_nic.resize(nic_stats.len(), Default::default());
                            for (k, (&a, b)) in nic_stats.iter().zip(&mut last_nic).enumerate() {
                                let b = std::mem::replace(b, a);
                                let frames = (a.tx_frames + a.rx_frames - b.tx_frames - b.rx_frames).max(1);
                                out += &format!(
                                    "\nnic{k}/s: tx {:.0} rx {:.0} dropped {:.0} | register accesses per frame {:.1}",
                                    (a.tx_frames - b.tx_frames) as f64 / span,
                                    (a.rx_frames - b.rx_frames) as f64 / span,
                                    (a.rx_dropped - b.rx_dropped) as f64 / span,
                                    (a.reads + a.writes - b.reads - b.writes) as f64 / frames as f64,
                                );
                            }
                            if let Some(j) = jit.as_mut() {
                                let (a, b) = (j.stats, last_stats);
                                let r = |x: u64, y: u64| (x - y) as f64 / span;
                                out += &format!(
                                    "\nexits/s: interp {:.0} miss {:.0} fault {:.0} mmio {:.0} | in-VM tpr/s {:.0} | translations/s {:.0} smc/s {:.0} flushes/s {:.0} guest #PF/s {:.0}",
                                    r(a.interp_exits, b.interp_exits),
                                    r(a.miss_exits, b.miss_exits),
                                    r(a.shadow_fills + a.page_faults, b.shadow_fills + b.page_faults),
                                    r(a.mmio_exits, b.mmio_exits),
                                    r(a.tpr_fast, b.tpr_fast),
                                    r(a.blocks, b.blocks),
                                    r(a.smc_invalidations, b.smc_invalidations),
                                    r(a.flushes, b.flushes),
                                    r(a.page_faults, b.page_faults),
                                );
                                last_stats = a;
                                out += &format!(
                                    "\naperture/s: emulated accesses {:.0} direct fills {:.0} flushes {:.0}",
                                    (board.aperture_accesses() - last_aperture) as f64 / span,
                                    r(a.aperture_fills, b.aperture_fills),
                                    r(a.aperture_flushes, b.aperture_flushes),
                                );
                                last_aperture = board.aperture_accesses();
                                let ide = board.disk_transfer_counts();
                                out += &format!(
                                    "\nide/s: data port accesses {:.0} DMA KiB {:.0}",
                                    (ide.0 - last_ide.0) as f64 / span,
                                    (ide.1 - last_ide.1) as f64 / span / 1024.0,
                                );
                                last_ide = ide;
                                out += &format!("\n{}\n{:?}", j.debug_state(), j.stats);
                            }
                            out
                        }
                        "profile" => match (jit.as_mut(), rest) {
                            (None, _) => "the JIT is off".into(),
                            (Some(j), "on" | "off") => {
                                j.set_profiling(rest == "on");
                                format!("profiling {rest}")
                            }
                            (Some(j), r) if r.starts_with("blocks ") || r.starts_with("counts ") => {
                                let by_count = r.starts_with("counts ");
                                let mut words = r[7..].split_whitespace();
                                let dir = words.next().unwrap_or(".");
                                let n = words.next().and_then(|w| w.parse().ok()).unwrap_or(30);
                                j.dump_hot_blocks(&mut board, Path::new(dir), n, by_count).unwrap_or_else(|e| format!("cannot write {dir}: {e}"))
                            }
                            (Some(j), _) => j.profile_report(),
                        },
                        "save" if !rest.is_empty() => {
                            let saved = others.with(&mut board, |board, others| savestate::save(Path::new(rest), &cpu, others, board, &media));
                            saved.unwrap_or_else(|e| e)
                        }
                        "load" if !rest.is_empty() => {
                            let restored = savestate::read(Path::new(rest)).and_then(|s| {
                                others.with(&mut board, |board, held| {
                                    others.forget_guest();
                                    savestate::restore(&s, &mut cpu, held, board, None)
                                })
                            });
                            match restored {
                                Ok((m, mut msg)) => {
                                    media = m;
                                    board.forget_nonvolatile();
                                    if let Some(j) = jit.as_mut() {
                                        j.forget_guest();
                                    }
                                    keyq = KeyQueue::default();
                                    if !args.machine.nics.is_empty() {
                                        board.replace_nic_backends(|k| {
                                            start_net(&args.machine.nics[k].1).map_err(|e| eprintln!("cannot restart network card {k}: {e}")).ok()
                                        });
                                        msg += ", network cards on fresh networks";
                                    }
                                    eprintln!("{msg}");
                                    msg
                                }
                                Err(e) => e,
                            }
                        }
                        "save" | "load" => format!("usage: {cmd} DIR"),
                        "capture" => {
                            let c = &shared.mouse_captured;
                            let now = c.load(Ordering::Relaxed);
                            let set = match rest.trim() {
                                "" => Some(now),
                                "on" => Some(true),
                                "off" => Some(false),
                                "toggle" => Some(!now),
                                _ => None,
                            };
                            if let Some(v) = set {
                                c.store(v, Ordering::Relaxed);
                                shared.wake();
                            }
                            if set.is_none() {
                                "usage: capture [on|off|toggle]".into()
                            } else if c.load(Ordering::Relaxed) {
                                "mouse captured: PS/2 motion only, tablet input dropped".into()
                            } else {
                                "mouse released".into()
                            }
                        }
                        "stall" => {
                            let v: Vec<u64> = rest.split_whitespace().filter_map(|x| x.parse().ok()).collect();
                            match v.as_slice() {
                                [0] => {
                                    stall = None;
                                    "not stalling".into()
                                }
                                &[ms, every] if ms > 0 => {
                                    stall = Some((Duration::from_millis(ms), Duration::from_millis(every), Instant::now()));
                                    format!("stalling {ms} ms every {every} ms")
                                }
                                _ => "usage: stall MS EVERY_MS | stall 0".into(),
                            }
                        }
                        "pause" => {
                            paused = true;
                            "paused".into()
                        }
                        "resume" => {
                            paused = false;
                            "resumed".into()
                        }
                        "mem" => {
                            let mut it = rest.split_whitespace();
                            let addr = hex_arg(it.next());
                            let len = it.next().and_then(|l| l.parse::<u32>().ok()).unwrap_or(64).min(4096);
                            let mut other = address_space(&cpu, it.next());
                            let space = other.as_mut().unwrap_or(&mut cpu);
                            match addr {
                                Some(a) => (0..len)
                                    .map(|i| match x86::interp::translate(space, &mut board, a + i, false) {
                                        Ok(p) => format!("{:02x}", x86::bus::Bus::read8(&mut board, p)),
                                        Err(_) => "??".into(),
                                    })
                                    .collect::<Vec<_>>()
                                    .chunks(16)
                                    .enumerate()
                                    .map(|(i, c)| format!("{:08x}: {}", a + 16 * i as u32, c.join(" ")))
                                    .collect::<Vec<_>>()
                                    .join("\n"),
                                None => "usage: mem HEXADDR [LEN [CR3|phys]]".into(),
                            }
                        }
                        "dump" => {
                            let mut it = rest.split_whitespace();
                            let (addr, len, path) = (hex_arg(it.next()), hex_arg(it.next()), it.next());
                            let mut other = address_space(&cpu, it.next());
                            let space = other.as_mut().unwrap_or(&mut cpu);
                            match (addr, len, path) {
                                (Some(a), Some(l), Some(path)) => {
                                    let data = (0..l)
                                        .map(|i| match x86::interp::translate(space, &mut board, a.wrapping_add(i), false) {
                                            Ok(p) => x86::bus::Bus::read8(&mut board, p),
                                            Err(_) => 0xcc,
                                        })
                                        .collect::<Vec<_>>();
                                    match std::fs::write(path, data) {
                                        Ok(()) => format!("dumped {l:#x} bytes"),
                                        Err(e) => format!("dump: {e}"),
                                    }
                                }
                                _ => "usage: dump HEXADDR HEXLEN PATH [CR3|phys]".into(),
                            }
                        }
                        "poke" => {
                            let mut it = rest.split_whitespace();
                            let addr = hex_arg(it.next());
                            let bytes = it.next().and_then(|h| {
                                (0..h.len() / 2).map(|i| u8::from_str_radix(h.get(2 * i..2 * i + 2)?, 16).ok()).collect::<Option<Vec<_>>>()
                            });
                            let mut other = address_space(&cpu, it.next());
                            let space = other.as_mut().unwrap_or(&mut cpu);
                            match (addr, bytes) {
                                (Some(a), Some(b)) => {
                                    // Translated as a read, so write-protected and copy-on-write pages can be patched.
                                    let written = b
                                        .iter()
                                        .enumerate()
                                        .filter(|&(i, &v)| {
                                            let Ok(p) = x86::interp::translate(space, &mut board, a.wrapping_add(i as u32), false) else {
                                                return false;
                                            };
                                            x86::bus::Bus::write8(&mut board, p, v);
                                            true
                                        })
                                        .count();
                                    format!("wrote {written} bytes")
                                }
                                _ => "usage: poke HEXADDR HEXBYTES [CR3|phys]".into(),
                            }
                        }
                        _ => format!("unknown query {cmd:?}"),
                    };
                    let _ = reply.send(answer);
                }
                Event::PowerButton => board.power_button(),
                Event::HostPower(p) => {
                    if mirror_host {
                        board.set_power(p);
                    }
                }
                Event::Battery(BatterySource::Host) => mirror_host = true,
                Event::Battery(BatterySource::Fixed(p)) => {
                    mirror_host = false;
                    board.set_power(p);
                }
                Event::Quit => break 'run ExitCode::SUCCESS,
            }
        }
        if let Some(s) = &speaker {
            s.mute(paused);
        }
        others.hold(&mut board, paused);
        if paused {
            std::thread::sleep(Duration::from_millis(5));
            continue;
        }
        if let Some(i) = args.screenshots.iter().position(|(t, _)| started.elapsed().as_secs_f64() >= *t) {
            let (_, path) = args.screenshots.remove(i);
            if let Some((w, h)) = board.render(&mut scratch) {
                let f = Frame { pixels: scratch.clone(), width: w, height: h, seq: 0 };
                match save_png(&path, &f) {
                    Ok(()) => eprintln!("saved {}", path.display()),
                    Err(e) => eprintln!("screenshot failed: {e}"),
                }
            }
        }
        if let Some(text) = &args.exit_on_text
            && Instant::now() >= next_frame
            && text_screen(&mut board).contains(text.as_str())
        {
            eprintln!("found {text:?} after {:.2}s", started.elapsed().as_secs_f64());
            break ExitCode::SUCCESS;
        }
        if Instant::now() >= next_nvram_save {
            next_nvram_save = Instant::now() + NVRAM_SAVE_INTERVAL;
            save_nonvolatile(&mut board);
        }
        if Instant::now() >= next_frame {
            next_frame = Instant::now() + Duration::from_millis(16);
            if jit.as_mut().is_some_and(|j| j.shared().take_framebuffer_written().unwrap_or(true)) {
                board.framebuffer_written();
            }
            if let Some((w, h)) = board.render_live(&mut scratch) {
                let mut f = shared.frame.lock().unwrap();
                std::mem::swap(&mut f.pixels, &mut scratch);
                f.width = w;
                f.height = h;
                f.seq += 1;
                drop(f);
                shared.wake();
            }
        }
        if args.max_instructions.is_some_and(|m| executed + jit_insns >= m) {
            break ExitCode::SUCCESS;
        }
    };
    others.stop(&mut board);
    save_nonvolatile(&mut board);
    let secs = started.elapsed().as_secs_f64();
    let jit_insns = jit.as_mut().map_or(0, |j| j.instructions());
    let total = executed + jit_insns;
    let eip = cpu.eip;
    if let Ok(phys) = x86::interp::translate(&mut cpu, &mut board, eip, false) {
        let bytes: Vec<String> = (0..64).map(|i| format!("{:02x}", x86::bus::Bus::read8(&mut board, phys - 32 + i))).collect();
        eprintln!("code at eip: {}", bytes.join(" "));
    }
    if let Some(addr) = std::env::var("PCSLOP_DUMP_STR").ok().and_then(|v| u32::from_str_radix(v.trim_start_matches("0x"), 16).ok()) {
        let mut text = String::new();
        for i in 0..256 {
            let Ok(p) = x86::interp::translate(&mut cpu, &mut board, addr + i, false) else { break };
            let b = x86::bus::Bus::read8(&mut board, p);
            if b == 0 {
                break;
            }
            text.push(if b.is_ascii_graphic() || b == b' ' { b as char } else { '.' });
        }
        eprintln!("string at {addr:#x}: {text}");
    }
    eprintln!("ran {total} instructions ({jit_insns} translated) in {secs:.1}s ({:.1} MIPS)", total as f64 / secs / 1e6);
    if let Some(j) = &jit {
        eprintln!("{:?}", j.stats);
        if j.profiling() {
            eprintln!("{}", j.profile_report());
        }
    }
    dump(&cpu);
    shared.done.store(true, Ordering::Relaxed);
    shared.wake();
    code
}

fn save_nonvolatile(board: &mut Board) {
    if let Err(e) = board.save_nonvolatile() {
        eprintln!("cannot save the BIOS settings: {e}; they are lost when this run ends");
        board.forget_nonvolatile();
    }
}

/// Host time spent running translated code, interpreting, and sleeping in HLT.
#[derive(Default, Clone, Copy)]
struct HostTime {
    jit: Duration,
    interp: Duration,
    /// `interp` by `jit::Mode`.
    interp_by_mode: [Duration; 5],
    halted: Duration,
}

/// Tablet coordinate for the middle of pixel `p` on an axis `size` pixels long.
fn pixel_to_tablet(p: u32, size: u32) -> u16 {
    let size = size.max(1) as u64;
    let range = usb::MAX_COORD as u64 + 1;
    ((2 * p as u64 + 1) * range / (2 * size)).min(usb::MAX_COORD as u64) as u16
}

fn format_regs(cpu: &Cpu) -> String {
    let r = &cpu.regs;
    let s = &cpu.segs;
    format!(
        "eax={:08x} ecx={:08x} edx={:08x} ebx={:08x} esp={:08x} ebp={:08x} esi={:08x} edi={:08x}\n\
         eip={:08x} eflags={:08x} cs={:04x} ss={:04x} ds={:04x} es={:04x} fs={:04x} cr0={:08x} cr3={:08x}\n\
         fcw={:04x} fsw={:04x} ftags={:02x} mxcsr={:08x} cr4={:08x}",
        r[0],
        r[1],
        r[2],
        r[3],
        r[4],
        r[5],
        r[6],
        r[7],
        cpu.eip,
        cpu.eflags,
        s[1].selector,
        s[2].selector,
        s[3].selector,
        s[0].selector,
        s[4].selector,
        cpu.cr0,
        cpu.cr3,
        cpu.fpu.cw,
        cpu.fpu.sw,
        cpu.fpu.tags,
        cpu.mxcsr,
        cpu.cr4
    ) + &format!(
        "\nsegments (base/limit/attr): {} gdt {:08x}/{:x}",
        ["es", "cs", "ss", "ds", "fs", "gs"]
            .iter()
            .zip(s)
            .map(|(n, g)| format!("{n} {:08x}/{:x}/{:x}", g.base, g.limit, g.attr))
            .collect::<Vec<_>>()
            .join(" "),
        cpu.gdtr.base,
        cpu.gdtr.limit
    )
}

/// The inode of the control socket this process bound.
static CONTROL_INODE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();

/// Serves the control socket: one command per line, the answer followed by a
/// line containing a single `.`. Input commands are the same as on stdin.
fn control_server(path: PathBuf, tx: Sender<Event>) {
    use std::io::Write;
    use std::os::unix::net::UnixListener;
    let _ = std::fs::remove_file(&path);
    let listener = match UnixListener::bind(&path) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("cannot listen on {}: {e}", path.display());
            return;
        }
    };
    if let Ok(m) = std::fs::metadata(&path) {
        let _ = CONTROL_INODE.set(std::os::unix::fs::MetadataExt::ino(&m));
    }
    eprintln!("control socket at {}", path.display());
    for conn in listener.incoming() {
        let Ok(conn) = conn else { continue };
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut out = match conn.try_clone() {
                Ok(c) => c,
                Err(_) => return,
            };
            for line in std::io::BufReader::new(conn).lines() {
                let Ok(line) = line else { break };
                let line = line.trim().to_string();
                if line.is_empty() {
                    continue;
                }
                let Some(answer) = run_command(&line, &tx) else { break };
                if writeln!(out, "{answer}\n.").is_err() {
                    break;
                }
            }
        });
    }
}

/// Runs one stdin or control-socket command and returns its answer, or None
/// once the emulator has stopped.
fn hex_arg(arg: Option<&str>) -> Option<u32> {
    u32::from_str_radix(arg?.trim_start_matches("0x"), 16).ok()
}

/// A copy of `cpu` that walks the page tables at `cr3`, if one is given.
fn address_space(cpu: &Cpu, arg: Option<&str>) -> Option<Cpu> {
    let mut c = cpu.clone();
    match arg? {
        "phys" => c.cr0 &= !x86::cpu::cr0::PG,
        cr3 => c.cr3 = hex_arg(Some(cr3))?,
    }
    c.tlb.flush();
    Some(c)
}

fn run_command(line: &str, tx: &Sender<Event>) -> Option<String> {
    let cmd = line.split_whitespace().next().unwrap_or("");
    let battery_query = cmd == "battery" && line.split_whitespace().nth(1).is_none();
    if battery_query
        || matches!(
            cmd,
            "screen"
                | "regs"
                | "status"
                | "capture"
                | "pause"
                | "resume"
                | "mem"
                | "poke"
                | "dump"
                | "profile"
                | "cdrom"
                | "fda"
                | "fdb"
                | "eject"
                | "save"
                | "load"
                | "stall"
        )
    {
        let (rtx, rrx) = channel();
        tx.send(Event::Query(line.to_string(), rtx)).ok()?;
        let wait = Duration::from_secs(if matches!(cmd, "save" | "load") { 120 } else { 10 });
        return Some(rrx.recv_timeout(wait).unwrap_or_else(|_| "no answer".into()));
    }
    match input_keys(line) {
        Ok(Some(keys)) => {
            let wait = Duration::from_secs(10) + Duration::from_millis(25) * keys.len() as u32;
            let (rtx, rrx) = channel();
            tx.send(Event::Keys(keys, rtx)).ok()?;
            return Some(rrx.recv_timeout(wait).unwrap_or_else(|_| "no answer".into()));
        }
        Err(e) => return Some(e),
        Ok(None) => {}
    }
    Some(match command_event(line) {
        Ok(evs) => {
            for e in evs {
                tx.send(e).ok()?;
            }
            "ok".into()
        }
        Err(e) => e,
    })
}

/// Parses an input command (`shot`, `serial`, `mouse`, `tablet`, `power`, `quit`) into events.
fn command_event(line: &str) -> Result<Vec<Event>, String> {
    let (cmd, rest) = line.split_once(' ').unwrap_or((line, ""));
    Ok(match cmd {
        "shot" => vec![Event::Screenshot(PathBuf::from(if rest.is_empty() { "screen.png" } else { rest }))],
        "serial" => vec![Event::Serial(0, format!("{rest}\r").into_bytes())],
        "mouse" => {
            let v: Vec<i32> = rest.split_whitespace().filter_map(|x| x.parse().ok()).collect();
            match v.as_slice() {
                [dx, dy] => vec![Event::Mouse(*dx, *dy, 0, 0)],
                [dx, dy, b] => vec![Event::Mouse(*dx, *dy, 0, *b as u8)],
                [dx, dy, b, w] => vec![Event::Mouse(*dx, *dy, *w, *b as u8)],
                _ => return Err("usage: mouse DX DY [BUTTONS [WHEEL]]".into()),
            }
        }
        "tablet" => {
            let v: Vec<i64> = rest.split_whitespace().filter_map(|x| x.parse().ok()).collect();
            match v.as_slice() {
                &[x, y, ref more @ ..] if x >= 0 && y >= 0 && more.len() <= 2 => {
                    let buttons = more.first().copied().unwrap_or(0) as u8;
                    let wheel = more.get(1).copied().unwrap_or(0) as i32;
                    vec![Event::Tablet(x as u32, y as u32, buttons, wheel)]
                }
                _ => return Err("usage: tablet X Y [BUTTONS [WHEEL]] (guest screen pixels)".into()),
            }
        }
        "power" => vec![Event::PowerButton],
        "battery" => vec![Event::Battery(parse_battery(rest.trim())?)],
        "quit" => vec![Event::Quit],
        _ => {
            return Err("commands: screen | status | regs | mem HEXADDR [LEN [CR3]] | dump HEXADDR HEXLEN PATH [CR3] | poke HEXADDR HEXBYTES [CR3] | profile [on|off] | pause | resume | save DIR | load DIR | shot PATH | type TEXT | serial LINE | key NAME[+NAME] | down NAME | up NAME | mouse DX DY [BUTTONS [WHEEL]] | tablet X Y [BUTTONS [WHEEL]] | capture [on|off|toggle] | power | battery [host|off|PERCENT[:ac]] | cdrom [ISO] | fda [IMG] | fdb [IMG] | eject [cdrom|fda|fdb] | stall MS EVERY_MS | quit\n\
                 down and up press or release one key and hold it in between;\n\
                 mouse sends relative PS/2 motion; tablet moves the USB tablet to guest screen pixel (X, Y);\n\
                 capture sends the window's mouse as PS/2 motion only and drops tablet input;\n\
                 stall sleeps the emulation thread for MS every EVERY_MS, to test devices under load".into());
        }
    })
}

fn stdin_commands(tx: Sender<Event>) {
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Some(answer) = run_command(line, &tx) else { break };
        println!("{answer}");
    }
}

fn read_file(path: &str) -> Result<Vec<u8>, String> {
    std::fs::read(path).map_err(|e| format!("cannot read {path}: {e}"))
}

/// A file under `references` in a checkout of pcslop at or above `starts`.
fn in_checkout(starts: &[PathBuf], file: &str) -> Option<String> {
    let found = starts.iter().flat_map(|s| s.ancestors()).map(|d| d.join("references").join(file)).find(|p| p.is_file())?;
    Some(found.to_string_lossy().into_owned())
}

/// `asked`, or the file that `nix build` left in the checkout.
fn firmware(what: &str, option: &str, asked: Option<&String>, file: &str) -> Result<Vec<u8>, String> {
    let starts: Vec<PathBuf> = std::env::current_dir().into_iter().chain(std::env::current_exe()).collect();
    let path = asked.cloned().or_else(|| in_checkout(&starts, file));
    read_file(&path.ok_or_else(|| format!("no {what}: name a file with {option}, or build references/{file} as the README says"))?)
}

fn find_rom(what: &str, option: &str, dirs: &[PathBuf], wanted: &'static [Rom]) -> Result<Vec<u8>, String> {
    let Some(found) = roms::find(dirs, wanted) else {
        let known: Vec<_> = wanted.iter().map(|r| format!("  {} ({} bytes, SHA-256 {})", r.name, r.len, r.sha256)).collect();
        let dirs: Vec<_> = dirs.iter().map(|d| format!("  {}", d.display())).collect();
        return Err(format!(
            "no {what} in the ROM folders:\n{}\nPut one of these there, or name a file with {option}:\n{}",
            dirs.join("\n"),
            known.join("\n")
        ));
    };
    eprintln!("{what}: {} from {}", found.rom.name, found.path.display());
    Ok(found.data)
}

fn read_bios(args: &Args) -> Result<Vec<u8>, String> {
    let board = args.machine.board;
    let spec = board.spec();
    match &args.bios {
        Some(path) => {
            let bios = read_file(path)?;
            if board.vendor_bios() && !spec.roms.iter().any(|r| r.sha256 == roms::sha256(&bios)) {
                eprintln!("warning: {path} is not a BIOS that the {} is known to run", spec.name);
            }
            Ok(bios)
        }
        None if board.vendor_bios() => find_rom(&format!("{} BIOS", spec.name), "--bios", &args.roms, spec.roms),
        None => firmware(&format!("SeaBIOS for the {}", spec.name), "--seabios", args.seabios.as_ref(), "seabios/share/seabios/bios.bin"),
    }
}

fn read_vga_rom(args: &Args) -> Result<Vec<u8>, String> {
    match &args.vga_rom {
        Some(path) => read_file(path),
        None => find_rom("Radeon 9700 Pro video BIOS", "--vga-rom", &args.roms, roms::RADEON_9700_PRO),
    }
}

const HOST_POWER_INTERVAL: Duration = Duration::from_secs(2);

fn main() -> ExitCode {
    let mut args = match parse_args() {
        Ok(Some(a)) => a,
        Ok(None) => return ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    eprintln!("pcslop {VERSION}");
    let bios = match read_bios(&args) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    let vgabios = match firmware("VGA BIOS for the stdvga", "--vgabios", args.vgabios.as_ref(), "seavgabios/share/seabios/vgabios.bin") {
        Ok(v) => Some(v),
        Err(_) if args.machine.radeon && args.vgabios.is_none() => None,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    let gpu = match args.machine.radeon {
        true => {
            let rom = match read_vga_rom(&args) {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("{e}");
                    return ExitCode::FAILURE;
                }
            };
            let trace = match args.gpu_trace.as_deref().map(std::fs::File::create).transpose() {
                Ok(f) => f.map(|f| Box::new(std::io::LineWriter::new(f)) as Box<dyn std::io::Write + Send>),
                Err(e) => {
                    eprintln!("cannot create the GPU trace: {e}");
                    return ExitCode::FAILURE;
                }
            };
            pc::Gpu::Radeon { rom, trace, metal: args.gpu_3d_metal }
        }
        false => pc::Gpu::StdVga,
    };
    let power = match args.machine.battery {
        BatterySource::Host => host_power::read(),
        BatterySource::Fixed(p) => p,
    };
    let cfg = Config {
        memory: args.machine.memory.clone(),
        bios,
        vgabios,
        cpus: args.machine.cpus,
        apic: true,
        board: args.machine.board,
        cpu: args.machine.cpu,
        ide: args.machine.ide,
        gpu,
        power,
        hpet: args.machine.hpet,
        smc_osk: args.smc_osk,
        usb_keyboard: args.machine.usb_keyboard,
        cdrom_drive: args.machine.cdrom_drive,
    };
    let shared = Arc::new(Shared::default());
    let (tx, rx) = channel();
    let headless = args.headless || !cfg!(feature = "window");
    let control_path = args.control.clone().unwrap_or_else(|| std::env::temp_dir().join(format!("pcslop-{}.sock", std::process::id())));
    if let Some(addr) = &args.vnc {
        let listener = match std::net::TcpListener::bind(addr) {
            Ok(l) => l,
            Err(e) => {
                eprintln!("cannot listen for VNC on {addr}: {e}");
                return ExitCode::FAILURE;
            }
        };
        let password = std::env::var(vnc::PASSWORD_VAR).ok().filter(|p| !p.is_empty());
        let local = listener.local_addr().is_ok_and(|a| a.ip().is_loopback());
        match &password {
            Some(p) if p.len() > 8 => eprintln!("vnc: only the first 8 bytes of {} count", vnc::PASSWORD_VAR),
            None if !local => eprintln!("vnc: warning: anyone who can reach {addr} gets the VM; set {}", vnc::PASSWORD_VAR),
            _ => {}
        }
        eprintln!("VNC server on {addr}{}", if password.is_some() { " (password set)" } else { "" });
        let (tx, shared) = (tx.clone(), shared.clone());
        std::thread::spawn(move || vnc::serve(listener, tx, shared, password));
    }
    host_power::poll(HOST_POWER_INTERVAL, tx.clone(), Event::HostPower);
    let capture_mode = args.machine.capture_mouse;
    for (n, spec) in args.machine.serial.iter().enumerate() {
        match serial::open(spec, n, tx.clone()) {
            Ok(out) => args.serial_outs.push(out),
            Err(e) => {
                eprintln!("COM{}: {e}", n + 1);
                return ExitCode::FAILURE;
            }
        }
    }
    let emu_shared = shared.clone();
    let emu = std::thread::spawn(move || {
        interactive_qos();
        emulate(args, cfg, rx, emu_shared)
    });

    let stdin_tx = tx.clone();
    std::thread::spawn(move || stdin_commands(stdin_tx));
    let ctl_tx = tx.clone();
    let ctl_path = control_path.clone();
    std::thread::spawn(move || control_server(ctl_path, ctl_tx));
    #[cfg(feature = "window")]
    if !headless {
        window::run(tx, shared, capture_mode);
    }
    #[cfg(not(feature = "window"))]
    let _ = (tx, shared, capture_mode);
    let _ = headless;
    let code = emu.join().unwrap_or(ExitCode::FAILURE);
    if std::fs::metadata(&control_path).is_ok_and(|m| CONTROL_INODE.get() == Some(&std::os::unix::fs::MetadataExt::ino(&m))) {
        let _ = std::fs::remove_file(&control_path);
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn firmware_is_found_in_a_checkout_above_the_program() {
        let top = std::env::temp_dir().join(format!("pcslop-checkout-{}", std::process::id()));
        let (file, deep) = (top.join("references/vga/x.bin"), top.join("target/debug"));
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(&file, [1]).unwrap();
        let found = in_checkout(&["/nowhere".into(), deep.join("pcslop")], "vga/x.bin");
        let missing = in_checkout(&[deep], "vga/y.bin");
        std::fs::remove_dir_all(&top).unwrap();
        assert_eq!((found, missing), (Some(file.to_string_lossy().into_owned()), None));
    }

    #[test]
    fn typing_and_key_commands_become_ordered_presses_and_releases() {
        assert_eq!(input_keys("type aB"), Ok(Some(vec![(0x1e, true), (0x1e, false), (0x2a, true), (0x30, true), (0x30, false), (0x2a, false)])));
        assert_eq!(input_keys("key ctrl+c"), Ok(Some(vec![(0x1d, true), (0x2e, true), (0x2e, false), (0x1d, false)])));
        assert_eq!(input_keys("down shift"), Ok(Some(vec![(0x2a, true)])));
        assert_eq!(input_keys("status"), Ok(None), "only input commands wait for the guest");
        assert!(input_keys("key nosuchkey").is_err());
    }

    fn fixed(spec: &str) -> Power {
        match parse_battery(spec) {
            Ok(BatterySource::Fixed(p)) => p,
            _ => panic!("{spec} should be a fixed battery"),
        }
    }

    #[test]
    fn a_bare_percentage_is_a_discharging_battery() {
        let p = fixed("42");
        assert!(!p.ac_online);
        assert_eq!(p.battery.unwrap().percent(), 42);
    }

    #[test]
    fn an_ac_suffix_charges_the_battery() {
        let p = fixed("42:ac");
        assert!(p.ac_online && p.battery.unwrap().charging);
    }

    #[test]
    fn off_means_no_battery_on_ac() {
        assert_eq!(fixed("off"), Power::default());
    }

    #[test]
    fn battery_levels_above_100_or_garbage_are_rejected() {
        for spec in ["101", "-1", "", "42:dc", "full"] {
            assert!(parse_battery(spec).is_err(), "{spec:?} was accepted");
        }
        assert!(matches!(parse_battery("host"), Ok(BatterySource::Host)));
    }

    #[test]
    fn pixels_map_to_tablet_coordinates() {
        assert_eq!(pixel_to_tablet(0, 800), 20);
        assert_eq!(pixel_to_tablet(400, 800), 0x4014);
        assert_eq!(pixel_to_tablet(799, 800), 0x7feb);
        assert_eq!(pixel_to_tablet(5000, 800), usb::MAX_COORD);
        // Windows scales the tablet's 0..=0x7fff to 0..=0xffff and then to pixels.
        for p in [0, 1, 319, 640, 1023] {
            assert_eq!(pixel_to_tablet(p, 1024) as u32 * 2 * 1024 / 0x10000, p);
        }
    }
}
