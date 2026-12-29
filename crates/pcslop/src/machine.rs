//! Machine files: JSON that describes a machine and how the Mac runs it, laid
//! out as docs/machine-format.md says. The command line's options are
//! shorthand for changes to such a file, so both take the same checks.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use pc::battery::{Battery, Power};
use pc::{Ac97Model, BootDevice, GpuModel, IdeModel, MemorySlots, SlotKind, Spec};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use x86::cpuid::Model as Cpu;

use crate::capture::CaptureMode;
use crate::nics::{self, NicSpec};
use crate::serial::SerialSpec;
use crate::{BatterySource, BoardModel, Cli};

const VERSION: u64 = 2;
const DEFAULT_MEMORY_MIB: u32 = 256;
/// The sizes a CPU's cache of translated code can have.
pub const JIT_CACHE_MIB: std::ops::RangeInclusive<i64> = 32..=(jit::MAX_CODE_CACHE >> 20) as i64;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(rename = "version")]
    _version: u64,
    /// Belongs to the manager.
    #[serde(default, rename = "info")]
    _info: Value,
    hardware: Hardware,
    #[serde(default)]
    host: Host,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Hardware {
    board: Board,
    cpu: Option<CpuSockets>,
    memory: Vec<u32>,
    #[serde(default)]
    slots: BTreeMap<String, CardConfig>,
    #[serde(default)]
    drives: BTreeMap<String, Drive>,
    #[serde(default)]
    serial: BTreeMap<String, SerialPort>,
    #[serde(default)]
    usb: Vec<UsbDevice>,
    clock: Option<Clock>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Board {
    model: String,
    ide: Option<String>,
    #[serde(default)]
    hpet: bool,
    #[serde(default)]
    smc: bool,
    battery: Option<BatteryConfig>,
    boot: Option<Boot>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum BatteryConfig {
    Named(String),
    Fixed(FixedBattery),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FixedBattery {
    percent: u8,
    #[serde(default)]
    ac: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Boot {
    #[serde(default)]
    order: Vec<String>,
    #[serde(default)]
    menu: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CpuSockets {
    model: String,
    #[serde(default = "one")]
    count: usize,
}

fn one() -> usize {
    1
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CardConfig {
    card: String,
    mac: Option<String>,
    network: Option<Network>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", rename_all_fields = "camelCase", deny_unknown_fields)]
enum Network {
    User {
        #[serde(default)]
        forward: Vec<String>,
    },
    Hub {
        group: String,
        local_address: Option<String>,
    },
}

#[derive(Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum DriveKind {
    Disk,
    Cdrom,
    Floppy,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Drive {
    #[serde(rename = "type")]
    kind: DriveKind,
    image: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
enum SerialPort {
    None,
    Stderr,
    File { path: String },
    Tcp { address: String },
}

#[derive(Deserialize)]
#[serde(untagged, expecting = "expected \"keyboard\" or a \"printer\" with its \"folder\"")]
enum UsbDevice {
    Named(UsbName),
    Printer(PrinterConfig),
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum UsbName {
    Keyboard,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PrinterConfig {
    printer: String,
    folder: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Clock {
    start: String,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, rename_all = "camelCase", default)]
struct Host {
    renderer: Option<String>,
    capture_mouse: Option<String>,
    audio: Option<HostAudio>,
    jit: Option<bool>,
    jit_cache: Option<u32>,
    #[serde(rename = "args")]
    _args: Vec<String>,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum HostAudio {
    Play,
    Silent,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SoundCard {
    Ac97(Ac97Model),
    Hda,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Card {
    StdVga,
    Gpu(GpuModel),
    Sound(SoundCard),
    Nic(pc::nic::Model),
    Voodoo2,
    Live,
}

const CARDS: [(&str, &str, Card); 15] = [
    ("stdvga", "Standard VGA", Card::StdVga),
    ("radeon-9700-pro", "ATI Radeon 9700 Pro", Card::Gpu(GpuModel::Radeon9700)),
    ("radeon-x300", "ATI Radeon X300", Card::Gpu(GpuModel::RadeonX300)),
    ("radeon-x1600", "ATI Radeon X1600", Card::Gpu(GpuModel::RadeonX1600)),
    ("geforce3", "NVIDIA GeForce 3", Card::Gpu(GpuModel::GeForce3)),
    ("nv2a", "NVIDIA NV2A", Card::Gpu(GpuModel::Nv2a)),
    ("ac97-ich", "Intel ICH AC'97", Card::Sound(SoundCard::Ac97(Ac97Model::Ich))),
    ("ac97-ich2", "Intel ICH2 AC'97", Card::Sound(SoundCard::Ac97(Ac97Model::Ich2))),
    ("hda-ich7", "Intel ICH7 HD Audio", Card::Sound(SoundCard::Hda)),
    ("rtl8139", "Realtek RTL8139", Card::Nic(pc::nic::Model::Rtl8139)),
    ("ne2k-pci", "NE2000 PCI (Realtek RTL8029)", Card::Nic(pc::nic::Model::Ne2kPci)),
    ("yukon2", "Marvell Yukon 88E8053", Card::Nic(pc::nic::Model::Yukon2)),
    ("nvnet", "NVIDIA nForce Ethernet", Card::Nic(pc::nic::Model::Nvnet)),
    ("voodoo2", "3dfx Voodoo 2", Card::Voodoo2),
    ("sblive", "Sound Blaster Live! Value", Card::Live),
];

impl Card {
    fn fits(self, slot: SlotKind, board: &Spec) -> bool {
        match self {
            Card::StdVga => slot == board.display_slot().kind && !matches!(slot, SlotKind::BuiltInX1600 | SlotKind::BuiltInNv2a),
            Card::Gpu(model) => model.fits(slot),
            Card::Sound(_) => slot == SlotKind::Sound,
            Card::Nic(model) => slot == SlotKind::Pci && model.is_pci_card() || slot == SlotKind::Lan(model),
            Card::Voodoo2 => slot == SlotKind::Pci,
            Card::Live => slot == SlotKind::Pci,
        }
    }
}

fn card_id(card: Card) -> &'static str {
    CARDS.iter().find(|c| c.2 == card).map_or("?", |c| c.0)
}

/// The network card that goes into a slot unless another one is asked for.
fn usual_nic(slot: SlotKind) -> &'static str {
    match slot {
        SlotKind::Lan(own) => card_id(Card::Nic(own)),
        _ => card_id(Card::Nic(pc::nic::Model::default())),
    }
}

fn card_by_id(id: &str) -> Option<Card> {
    CARDS.iter().find(|c| c.0 == id).map(|c| c.2)
}

/// Each CPU with its names in machine files and on the command line.
pub const CPUS: [(&str, &str, &str, Cpu); 14] = [
    ("celeron", "celeron", "Intel Celeron 533 MHz", Cpu::Celeron),
    ("pentium2", "p2", "Intel Pentium II 450 MHz", Cpu::PentiumII),
    ("pentium3", "p3", "Intel Pentium III 1 GHz", Cpu::PentiumIII),
    ("pentium3-133", "p3-133", "Intel Pentium III 1 GHz, 133 MHz bus", Cpu::PentiumIIIFsb133),
    ("xbox-pentium3", "xbox", "Intel Pentium III 733 MHz of the Xbox", Cpu::XboxPentiumIII),
    ("pentium4", "p4", "Intel Pentium 4, 533 MT/s bus", Cpu::Pentium4),
    ("pentium4-400", "p4-400", "Intel Pentium 4, 400 MT/s bus", Cpu::Pentium4Fsb400),
    ("pentium4-ht", "p4-ht", "Intel Pentium 4 HT 3.0 GHz, 800 MT/s bus", Cpu::Pentium4Ht),
    ("core-duo", "core-duo", "Intel Core Duo T2600 2.16 GHz", Cpu::CoreDuo),
    ("core2", "core2", "Intel Core 2 Duo E6700, one core", Cpu::Core2),
    ("athlon", "athlon", "AMD Athlon 1.33 GHz", Cpu::Athlon),
    ("athlon-xp", "athlon-xp", "AMD Athlon XP 1800+", Cpu::AthlonXp),
    ("sempron", "sempron", "AMD Sempron 2800+ 1.6 GHz, Socket 754", Cpu::Sempron),
    ("athlon64", "athlon64", "AMD Athlon 64 3200+ 2.2 GHz, 64-bit", Cpu::Athlon64),
];

const IDES: [(&str, IdeModel); 2] = [("piix3", IdeModel::Piix3), ("ich7", IdeModel::Ich7)];

struct DriveBay {
    id: &'static str,
    name: &'static str,
    kind: DriveKind,
    letter: char,
    boot: BootDevice,
}

/// Where drives go, with the letters of `--boot`.
const BAYS: [DriveBay; 5] = [
    DriveBay { id: "floppy-a", name: "Floppy A:", kind: DriveKind::Floppy, letter: 'a', boot: BootDevice::Floppy(0) },
    DriveBay { id: "floppy-b", name: "Floppy B:", kind: DriveKind::Floppy, letter: 'b', boot: BootDevice::Floppy(1) },
    DriveBay { id: "primary-master", name: "Primary master", kind: DriveKind::Disk, letter: 'c', boot: BootDevice::Disk(0) },
    DriveBay { id: "primary-slave", name: "Primary slave", kind: DriveKind::Disk, letter: 'e', boot: BootDevice::Disk(1) },
    DriveBay { id: "secondary-master", name: "Secondary master", kind: DriveKind::Cdrom, letter: 'd', boot: BootDevice::Cdrom },
];

const COM_PORTS: [&str; pc::uart::PORTS.len()] = ["com1", "com2", "com3", "com4"];

fn list<'a>(ids: impl IntoIterator<Item = &'a str>) -> String {
    ids.into_iter().collect::<Vec<_>>().join(", ")
}

pub fn parse_cpu(v: &str) -> Result<Cpu, String> {
    CPUS.iter().find(|c| c.1 == v || c.0 == v).map(|c| c.3).ok_or_else(|| format!("expected {}", list(CPUS.iter().map(|c| c.1))))
}

fn cpu_id(m: Cpu) -> &'static str {
    CPUS.iter().find(|c| c.3 == m).map_or("?", |c| c.0)
}

pub fn parse_board(v: &str) -> Result<BoardModel, String> {
    let known = BoardModel::ALL.iter().map(|b| b.spec().short);
    BoardModel::ALL.into_iter().find(|b| b.spec().short == v || b.spec().id == v).ok_or_else(|| format!("expected {}", list(known)))
}

/// The board's chipset and the CPUs it takes, for the command line's help.
pub fn describe_board(board: BoardModel) -> String {
    let spec = board.spec();
    let cpus = match spec.cpus {
        all if all.len() > CPUS.len() / 2 => "any CPU".into(),
        some => list(some.iter().filter_map(|m| CPUS.iter().find(|c| c.3 == *m)).map(|c| c.1)),
    };
    let name = if board.vendor_bios() { spec.name } else { "Virtual board" };
    format!("{name}, {} ({cpus})", spec.chipset)
}

pub fn parse_boot(v: &str) -> Result<String, String> {
    match v.chars().find(|c| !BAYS.iter().any(|b| b.letter == *c)) {
        Some(c) => Err(format!("unknown boot drive {c:?}; expected letters from a, b, c, d, e")),
        None => Ok(v.into()),
    }
}

/// `--set KEY=VALUE`, with a JSON value or else a plain string.
pub fn parse_set(v: &str) -> Result<(String, Value), String> {
    let (key, value) = v.split_once('=').ok_or("expected KEY=VALUE, such as hardware.memory=[512]")?;
    if key.split('.').any(str::is_empty) {
        return Err(format!("{key:?} is not a key such as hardware.board.model"));
    }
    Ok((key.into(), serde_json::from_str(value).unwrap_or_else(|_| value.into())))
}

/// The emulated machine, with every part known to exist and to fit.
pub struct Machine {
    pub board: BoardModel,
    pub cpu: Cpu,
    pub cpus: usize,
    pub memory: Vec<u32>,
    pub ide: IdeModel,
    pub hpet: bool,
    pub smc: bool,
    pub battery: BatterySource,
    pub boot: Vec<BootDevice>,
    pub boot_menu: bool,
    pub gpu: Option<GpuModel>,
    pub sound: Option<SoundCard>,
    /// The Voodoo 2's place in [`Spec::nic_slots`].
    pub voodoo2: Option<usize>,
    /// The Sound Blaster Live's place in [`Spec::nic_slots`].
    pub live: Option<usize>,
    /// Each network card with its place in [`Spec::nic_slots`].
    pub nics: Vec<(usize, NicSpec)>,
    pub disks: [Option<String>; 2],
    pub cdrom_drive: bool,
    pub cdrom: Option<String>,
    /// Floppy drives A: and B:, with the image in each (an empty string for no disk).
    pub floppies: [Option<String>; 2],
    pub serial: Vec<SerialSpec>,
    pub usb_keyboard: bool,
    /// The printer, and the folder that its PDFs go into.
    pub printer: Option<(&'static printer::Model, String)>,
    pub clock: Option<i64>,
    pub renderer: Option<String>,
    pub capture_mouse: CaptureMode,
    pub audio_silent: bool,
    pub jit: bool,
    /// MiB of translated code to keep for each CPU, if not the JIT's own choice.
    pub jit_cache: Option<u32>,
}

/// A machine file with the paths in it made absolute.
pub struct Source {
    pub folder: PathBuf,
    value: Value,
}

impl Source {
    pub fn read(path: &Path) -> Result<Source, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        let folder = match path.parent() {
            Some(p) if p != Path::new("") => p.to_path_buf(),
            _ => PathBuf::from("."),
        };
        Source::parse(&text, folder).map_err(|e| format!("{}: {e}", path.display()))
    }

    fn parse(text: &str, folder: PathBuf) -> Result<Source, String> {
        let mut value: Value = serde_json::from_str(text).map_err(|e| format!("not a machine file: {e}"))?;
        match value.get("version") {
            Some(v) if v.as_u64() == Some(VERSION) => {}
            Some(v) if v.as_u64().is_some_and(|v| v > VERSION) => return Err(format!("version {v} was made by a newer pcslop")),
            None if value.get("config").is_some() => {
                return Err("made by an older pcslop; open the pcslop app once to convert it".into());
            }
            _ => return Err(format!("\"version\" must be {VERSION}")),
        }
        resolve_paths(&mut value, &folder);
        Ok(Source { folder, value })
    }

    /// The command line options in `host.args`.
    fn args(&self) -> Result<Vec<String>, String> {
        let Some(args) = self.value.pointer("/host/args") else { return Ok(Vec::new()) };
        let args: Vec<String> = serde_json::from_value(args.clone()).map_err(|_| "host.args must be a list of strings")?;
        match args.iter().find(|a| *a == "--machine" || a.starts_with("--machine=")) {
            Some(_) => Err("host.args cannot name another machine file".into()),
            None => Ok(args),
        }
    }
}

/// Makes relative host paths start at `folder`.
fn resolve_paths(value: &mut Value, folder: &Path) {
    let Some(hardware) = value.get_mut("hardware") else { return };
    for (group, key) in [("drives", "image"), ("serial", "path")] {
        let Some(entries) = hardware.get_mut(group).and_then(Value::as_object_mut) else { continue };
        for entry in entries.values_mut() {
            if let Some(Value::String(path)) = entry.get_mut(key)
                && !path.is_empty()
            {
                *path = folder.join(&path).to_string_lossy().into_owned();
            }
        }
    }
    for device in hardware.get_mut("usb").and_then(Value::as_array_mut).into_iter().flatten() {
        if let Some(Value::String(path)) = device.get_mut("folder")
            && !path.is_empty()
        {
            *path = folder.join(&path).to_string_lossy().into_owned();
        }
    }
}

/// The command line with the `host.args` of its machine file in front, and that file.
pub fn expand(mut args: Vec<OsString>) -> Result<(Vec<OsString>, Option<Source>), String> {
    let Some(at) = args.iter().position(|a| a == "--machine" || a.to_string_lossy().starts_with("--machine=")) else {
        return Ok((args, None));
    };
    let flag = args[at].to_string_lossy().into_owned();
    let path = match flag.strip_prefix("--machine=") {
        Some(p) => PathBuf::from(p),
        None => args.get(at + 1).map(PathBuf::from).ok_or("--machine needs a FILE")?,
    };
    let source = Source::read(&path)?;
    let extra = source.args().map_err(|e| format!("{}: {e}", path.display()))?;
    args.splice(1..1, extra.into_iter().map(OsString::from));
    Ok((args, Some(source)))
}

/// Puts `value` at the dotted `key`, or takes away what is there if it is null.
fn set(root: &mut Value, key: &str, value: Value) -> Result<(), String> {
    let mut parts: Vec<&str> = key.split('.').collect();
    let last = parts.pop().unwrap_or_default();
    let mut at = root;
    for part in parts {
        let object = at.as_object_mut().ok_or_else(|| format!("{key}: there is no {part:?} to change"))?;
        at = object.entry(part).or_insert_with(|| json!({}));
    }
    let object = at.as_object_mut().ok_or_else(|| format!("{key}: there is no {last:?} to change"))?;
    match value {
        Value::Null => drop(object.remove(last)),
        v => drop(object.insert(last.into(), v)),
    }
    Ok(())
}

/// The machine that no options at all describe, on `board`.
fn defaults(board: &Spec, memory_mib: u32) -> Value {
    let display = board.display_slot().id;
    let built_in = match board.display_slot().kind {
        SlotKind::BuiltInX1600 => Card::Gpu(GpuModel::RadeonX1600),
        SlotKind::BuiltInNv2a => Card::Gpu(GpuModel::Nv2a),
        _ => Card::StdVga,
    };
    let memory = if board.console() { board.memory.modules()[..1].to_vec() } else { board.memory.split(memory_mib) };
    let mut hardware = json!({
        "board": { "model": board.id },
        "memory": memory,
        "slots": {
            display: { "card": card_id(built_in) },
        },
        "drives": { "secondary-master": { "type": "cdrom" } },
    });
    if let Some(slot) = board.nic_slots().next() {
        hardware["slots"][slot.id] = json!({ "card": usual_nic(slot.kind), "network": { "type": "user" } });
    }
    if board.has(SlotKind::Sound) {
        hardware["slots"]["sound"] = json!({ "card": "ac97-ich" });
    }
    if board.roms.is_empty() {
        hardware["board"]["battery"] = "host".into();
    }
    json!({ "version": VERSION, "hardware": hardware })
}

fn absolute(path: &str) -> String {
    std::path::absolute(path).map_or_else(|_| path.into(), |p| p.to_string_lossy().into_owned())
}

/// Removes the cards that `gone` picks.
fn unplug(root: &mut Value, gone: impl Fn(Card) -> bool) {
    if let Some(slots) = root.pointer_mut("/hardware/slots").and_then(Value::as_object_mut) {
        slots.retain(|_, c| !c.get("card").and_then(Value::as_str).and_then(card_by_id).is_some_and(&gone));
    }
}

fn in_use(root: &Value, slot: &str) -> bool {
    root.pointer(&format!("/hardware/slots/{slot}")).is_some()
}

/// The slot that has `card`.
fn find_card(root: &Value, card: Card) -> Option<&str> {
    let slots = root.pointer("/hardware/slots")?.as_object()?;
    slots.iter().find(|(_, c)| c.get("card").and_then(Value::as_str) == Some(card_id(card))).map(|(slot, _)| slot.as_str())
}

/// The machine file that `source`, or else the default machine, becomes with
/// the options in `cli`. A snapshot brings its amount of RAM along.
pub fn describe(source: Option<&Source>, cli: &Cli, snapshot_mib: Option<u32>) -> Result<Value, String> {
    let mut root = match source {
        Some(s) => s.value.clone(),
        None => {
            let set = cli.set.iter().rev().find(|(k, _)| k == "hardware.board.model").and_then(|(_, v)| v.as_str()).map(board_by_id).transpose()?;
            let board = set.or(cli.board).unwrap_or(match cli.gpu.as_deref() {
                Some("radeon" | "geforce3") => BoardModel::VirtualI440bx,
                Some("x300" | "x1600") => BoardModel::AopenI945GTmVhl,
                _ => BoardModel::VirtualI440fx,
            });
            defaults(board.spec(), snapshot_mib.unwrap_or(DEFAULT_MEMORY_MIB))
        }
    };
    let r = &mut root;
    if let Some(b) = cli.board {
        set(r, "hardware.board.model", b.spec().id.into())?;
    }
    let board = r.pointer("/hardware/board/model").and_then(Value::as_str).ok_or("hardware.board.model is missing")?;
    let board = board_by_id(board)?.spec();
    if let Some(c) = cli.cpu {
        set(r, "hardware.cpu.model", cpu_id(c).into())?;
    }
    if let Some(n) = cli.cpus {
        if r.pointer("/hardware/cpu/model").is_none() {
            set(r, "hardware.cpu.model", cpu_id(board.cpus[0]).into())?;
        }
        set(r, "hardware.cpu.count", n.into())?;
    }
    if let Some(mib) = cli.ram_mb {
        set(r, "hardware.memory", json!(board.memory.split(mib)))?;
    }
    if let Some(ide) = &cli.ide {
        set(r, "hardware.board.ide", if ide == "ich" { "ich7" } else { ide.as_str() }.into())?;
    }
    for (on, key) in [(cli.hpet, "hpet"), (cli.smc_osk.is_some(), "smc")] {
        if on {
            set(r, &format!("hardware.board.{key}"), true.into())?;
        }
    }
    if let Some(gpu) = &cli.gpu {
        unplug(r, |c| matches!(c, Card::StdVga | Card::Gpu(_)));
        let (slot, card) = match gpu.as_str() {
            "radeon" => ("agp", Card::Gpu(GpuModel::Radeon9700)),
            "geforce3" => ("agp", Card::Gpu(GpuModel::GeForce3)),
            "x1600" if board.has(SlotKind::BuiltInX1600) => (board.display_slot().id, Card::Gpu(GpuModel::RadeonX1600)),
            "x300" => ("pcie1", Card::Gpu(GpuModel::RadeonX300)),
            "x1600" => ("pcie1", Card::Gpu(GpuModel::RadeonX1600)),
            _ => (board.display_slot().id, Card::StdVga),
        };
        set(r, &format!("hardware.slots.{slot}"), json!({ "card": card_id(card) }))?;
    }
    if cli.no_audio {
        unplug(r, |c| matches!(c, Card::Sound(_) | Card::Live));
    }
    if cli.audio_silent || cli.no_audio {
        set(r, "host.audio", "silent".into())?;
    }
    let sound = cli.sound.as_deref().map(|card| match card {
        "ac97" => "ac97-ich",
        "hda" => "hda-ich7",
        id => id,
    });
    let live = sound == Some(card_id(Card::Live)) && !cli.no_audio;
    if let Some(card) = sound.filter(|_| !cli.no_audio && !live) {
        unplug(r, |c| c == Card::Live);
        set(r, "hardware.slots.sound", json!({ "card": card }))?;
    }
    if live {
        unplug(r, |c| matches!(c, Card::Sound(_)));
    }
    if cli.no_net || !cli.nic.is_empty() {
        unplug(r, |c| matches!(c, Card::Nic(_)));
        let none = cli.nic.iter().any(|n| n == "none");
        if none && cli.nic.len() > 1 {
            return Err("--nic none goes alone".into());
        }
        let slots: Vec<_> = board.nic_slots().filter(|s| !in_use(r, s.id)).collect();
        if !none && cli.nic.len() > slots.len() {
            return Err(format!("at most {} network cards fit", slots.len()));
        }
        for (slot, spec) in slots.iter().zip(&cli.nic) {
            if let Some(card) = nics::to_json(spec, usual_nic(slot.kind)) {
                set(r, &format!("hardware.slots.{}", slot.id), card)?;
            }
        }
    }
    if cli.voodoo2 && find_card(r, Card::Voodoo2).is_none() {
        let free = board.slots.iter().rev().find(|s| s.kind == SlotKind::Pci && !in_use(r, s.id));
        let slot = free.ok_or_else(|| format!("the {} has no free PCI slot for a Voodoo 2", board.name))?;
        set(r, &format!("hardware.slots.{}", slot.id), json!({ "card": card_id(Card::Voodoo2) }))?;
    }
    if live && find_card(r, Card::Live).is_none() {
        let free = board.slots.iter().rev().find(|s| s.kind == SlotKind::Pci && !in_use(r, s.id));
        let slot = free.ok_or_else(|| format!("the {} has no free PCI slot for a Sound Blaster Live", board.name))?;
        set(r, &format!("hardware.slots.{}", slot.id), json!({ "card": card_id(Card::Live) }))?;
    }
    let disks = [("primary-master", "disk", &cli.hda), ("primary-slave", "disk", &cli.hdb), ("secondary-master", "cdrom", &cli.cdrom)];
    for (bay, kind, image) in disks.into_iter().chain([("floppy-a", "floppy", &cli.fda), ("floppy-b", "floppy", &cli.fdb)]) {
        match image.as_deref() {
            None => {}
            Some("") => set(r, &format!("hardware.drives.{bay}"), json!({ "type": kind }))?,
            Some(path) => set(r, &format!("hardware.drives.{bay}"), json!({ "type": kind, "image": absolute(path) }))?,
        }
    }
    if !cli.serial.is_empty() {
        if cli.serial.len() > COM_PORTS.len() {
            return Err(format!("at most {} serial ports fit", COM_PORTS.len()));
        }
        let ports: Map<String, Value> = COM_PORTS.iter().zip(&cli.serial).map(|(id, s)| (id.to_string(), serial_json(s))).collect();
        set(r, "hardware.serial", ports.into())?;
    }
    if cli.usb_keyboard {
        plug_usb(r, "keyboard".into(), |d| d == "keyboard")?;
    }
    if let Some(folder) = &cli.printer {
        let printer = json!({ "printer": printer::COLOR_LASERJET_4550.id, "folder": absolute(folder) });
        plug_usb(r, printer, |d| d.get("printer").is_some())?;
    }
    if let Some(start) = &cli.rtc_base {
        set(r, "hardware.clock.start", start.as_str().into())?;
    }
    if let Some(b) = &cli.battery {
        let fixed = |b: &str| match b.strip_suffix(":ac") {
            Some(p) => json!({ "percent": p.parse::<u8>().ok(), "ac": true }),
            None => json!({ "percent": b.parse::<u8>().ok() }),
        };
        let value = match b.as_str() {
            "host" => "host".into(),
            "off" => "none".into(),
            b => fixed(b),
        };
        set(r, "hardware.board.battery", value)?;
    }
    if let Some(order) = &cli.boot {
        let ids: Vec<_> = order.chars().filter_map(|c| BAYS.iter().find(|b| b.letter == c)).map(|b| b.id).collect();
        set(r, "hardware.board.boot.order", json!(ids))?;
    }
    if cli.boot_menu {
        set(r, "hardware.board.boot.menu", true.into())?;
    }
    if let Some(renderer) = &cli.gpu_3d {
        set(r, "host.renderer", renderer.as_str().into())?;
    }
    if let Some(mode) = &cli.capture_mouse {
        set(r, "host.captureMouse", mode.as_str().into())?;
    }
    if cli.no_jit {
        set(r, "host.jit", false.into())?;
    }
    if let Some(mib) = cli.jit_cache {
        set(r, "host.jitCache", mib.into())?;
    }
    for (key, value) in &cli.set {
        set(r, key, value.clone())?;
    }
    if !cli.set.is_empty() {
        resolve_paths(r, source.map_or(Path::new("."), |s| &s.folder));
    }
    Ok(root)
}

/// Adds a USB device in place of the ones that `same` picks.
fn plug_usb(root: &mut Value, device: Value, same: impl Fn(&Value) -> bool) -> Result<(), String> {
    let mut devices = root.pointer("/hardware/usb").and_then(Value::as_array).cloned().unwrap_or_default();
    devices.retain(|d| !same(d));
    devices.push(device);
    set(root, "hardware.usb", devices.into())
}

fn serial_json(s: &SerialSpec) -> Value {
    match s {
        SerialSpec::None => json!({ "type": "none" }),
        SerialSpec::Stderr => json!({ "type": "stderr" }),
        SerialSpec::File(p) => json!({ "type": "file", "path": absolute(&p.to_string_lossy()) }),
        SerialSpec::Tcp(a) => json!({ "type": "tcp", "address": a }),
    }
}

fn board_by_id(id: &str) -> Result<BoardModel, String> {
    let known = BoardModel::ALL.iter().map(|b| b.spec().id);
    BoardModel::by_id(id).ok_or_else(|| format!("hardware.board.model: unknown board {id:?}; expected one of {}", list(known)))
}

/// Checks a machine file and looks up its parts.
pub fn build(value: &Value) -> Result<Machine, String> {
    let file: File = serde_path_to_error::deserialize(value).map_err(|e| match e.path().to_string().as_str() {
        "." => e.inner().to_string(),
        path => format!("{path}: {}", e.inner()),
    })?;
    let hw = file.hardware;
    let board = board_by_id(&hw.board.model)?;
    let spec = board.spec();
    if board.vendor_bios() {
        let battery = !matches!(&hw.board.battery, None | Some(BatteryConfig::Named(_)));
        let host_battery = matches!(&hw.board.battery, Some(BatteryConfig::Named(n)) if n != "none");
        let extras = [
            (hw.board.ide.is_some(), "ide", "has its own IDE controller"),
            (hw.board.hpet, "hpet", "has no HPET"),
            (hw.board.smc && !spec.apple(), "smc", "has no SMC"),
            (battery || host_battery, "battery", "has no battery"),
            (hw.board.boot.is_some(), "boot", "keeps the boot order in its BIOS setup"),
        ];
        if let Some((_, key, why)) = extras.iter().find(|e| e.0) {
            return Err(format!("hardware.board.{key}: the {} {why}", spec.name));
        }
    }
    let cpu = match &hw.cpu {
        None => spec.cpus[0],
        Some(c) => {
            let found = CPUS.iter().find(|k| k.0 == c.model).map(|k| k.3).filter(|m| spec.cpus.contains(m));
            let fits = || list(spec.cpus.iter().map(|&m| cpu_id(m)));
            let cpu = found.ok_or_else(|| format!("hardware.cpu.model: the {} takes {}, not {}", spec.name, fits(), c.model))?;
            if !(1..=spec.sockets).contains(&c.count) {
                return Err(format!("hardware.cpu.count: the {} takes {}, not {}", spec.name, spec.cpu_count(), c.count));
            }
            cpu
        }
    };
    spec.memory.check(&hw.memory).map_err(|e| format!("hardware.memory: the {} {e}", spec.name))?;
    let ide = match hw.board.ide.as_deref() {
        None => IdeModel::default(),
        Some(id) => IDES
            .iter()
            .find(|i| i.0 == id)
            .map(|i| i.1)
            .ok_or_else(|| format!("hardware.board.ide: unknown controller {id:?}; expected {}", list(IDES.iter().map(|i| i.0))))?,
    };
    let battery = match hw.board.battery {
        None => BatterySource::Fixed(Power::default()),
        Some(BatteryConfig::Named(n)) if n == "none" => BatterySource::Fixed(Power::default()),
        Some(BatteryConfig::Named(n)) if n == "host" => BatterySource::Host,
        Some(BatteryConfig::Fixed(b)) if b.percent <= 100 => {
            BatterySource::Fixed(Power { ac_online: b.ac, battery: Some(Battery::fake(b.percent, b.ac)) })
        }
        Some(_) => return Err("hardware.board.battery: expected \"host\", \"none\" or a \"percent\" up to 100 with \"ac\"".into()),
    };
    let boot = hw.board.boot.unwrap_or(Boot { order: Vec::new(), menu: false });
    let order = boot.order.iter().map(|id| {
        let bay = BAYS.iter().find(|b| b.id == id);
        bay.map(|b| b.boot).ok_or_else(|| format!("hardware.board.boot.order: unknown drive {id:?}; expected {}", list(BAYS.iter().map(|b| b.id))))
    });
    let boot_order = order.collect::<Result<_, _>>()?;

    let mut display = None;
    let mut sound = None;
    let mut nics = Vec::new();
    let mut voodoo2 = None;
    let mut live = None;
    for (id, c) in &hw.slots {
        let key = format!("hardware.slots.{id}");
        let slot = spec
            .slots
            .iter()
            .find(|s| s.id == id)
            .ok_or_else(|| format!("{key}: the {} has the slots {}", spec.name, list(spec.slots.iter().map(|s| s.id))))?;
        let card = card_by_id(&c.card)
            .ok_or_else(|| format!("{key}.card: unknown card {:?}; expected one of {}", c.card, list(CARDS.iter().map(|c| c.0))))?;
        if !card.fits(slot.kind, spec) {
            let fits: Vec<_> = CARDS.iter().filter(|c| c.2.fits(slot.kind, spec)).map(|c| c.0).collect();
            return Err(format!("{key}.card: {} does not fit there; the slot takes {}", c.card, list(fits)));
        }
        if !matches!(card, Card::Nic(_)) && (c.mac.is_some() || c.network.is_some()) {
            return Err(format!("{key}: {} is not a network card", c.card));
        }
        match card {
            Card::StdVga | Card::Gpu(_) => {
                if display.replace(card).is_some() {
                    return Err(format!("{key}: only one display card works at a time"));
                }
            }
            Card::Sound(s) => sound = Some(s),
            Card::Voodoo2 => {
                if voodoo2.replace(spec.nic_slot(id).unwrap_or_default()).is_some() {
                    return Err(format!("{key}: only one Voodoo 2 works at a time"));
                }
            }
            Card::Live => {
                if live.replace(spec.nic_slot(id).unwrap_or_default()).is_some() {
                    return Err(format!("{key}: only one Sound Blaster Live works at a time"));
                }
            }
            Card::Nic(model) => {
                let at = spec.nic_slot(id).unwrap_or_default();
                nics.push((at, nic(model, at, c).map_err(|e| format!("{key}: {e}"))?));
            }
        }
    }
    let display = display.ok_or("hardware.slots: the machine needs a display card")?;
    nics.sort_by_key(|n| n.0);

    let mut images = BAYS.map(|_| None);
    for (id, d) in &hw.drives {
        let key = format!("hardware.drives.{id}");
        let at = BAYS
            .iter()
            .position(|b| b.id == id)
            .ok_or_else(|| format!("{key}: no such place; expected one of {}", list(BAYS.iter().map(|b| b.id))))?;
        if BAYS[at].kind == DriveKind::Floppy && !spec.has_floppy_controller() {
            return Err(format!("{key}: the {} has no floppy drives", spec.name));
        }
        if BAYS[at].boot == BootDevice::Disk(1) && spec.console() {
            return Err(format!("{key}: the {} has one hard disk", spec.name));
        }
        if BAYS[at].kind != d.kind {
            return Err(format!("{key}.type: only a {} works there", kind_id(BAYS[at].kind)));
        }
        let image = d.image.clone().unwrap_or_default();
        if d.kind == DriveKind::Disk && image.is_empty() {
            return Err(format!("{key}.image: a disk needs an image"));
        }
        images[at] = Some(image);
    }
    let [fda, fdb, hda, hdb, cdrom] = images;

    let mut serial = Vec::new();
    for (id, port) in &hw.serial {
        let ports = &COM_PORTS[..spec.serial_ports];
        let at = ports
            .iter()
            .position(|p| p == id)
            .ok_or_else(|| format!("hardware.serial.{id}: the {} has the ports {}", spec.name, list(ports.iter().copied())))?;
        if serial.len() <= at {
            serial.resize(at + 1, SerialSpec::None);
        }
        serial[at] = match port {
            SerialPort::None => SerialSpec::None,
            SerialPort::Stderr => SerialSpec::Stderr,
            SerialPort::File { path } => SerialSpec::File(path.into()),
            SerialPort::Tcp { address } => {
                crate::serial::parse(&format!("tcp:{address}")).map_err(|_| format!("hardware.serial.{id}.address: {address:?} is not HOST:PORT"))?
            }
        };
    }
    let mut usb_keyboard = false;
    let mut printer = None;
    for (n, device) in hw.usb.iter().enumerate() {
        match device {
            UsbDevice::Named(UsbName::Keyboard) => usb_keyboard = true,
            UsbDevice::Printer(p) => {
                let key = format!("hardware.usb[{n}]");
                let model = printer::MODELS.iter().find(|m| m.id == p.printer);
                let known = || list(printer::MODELS.iter().map(|m| m.id));
                let model = *model.ok_or_else(|| format!("{key}.printer: unknown printer {:?}; expected {}", p.printer, known()))?;
                if p.folder.is_empty() {
                    return Err(format!("{key}.folder: the printer needs a folder for its PDFs"));
                }
                if printer.replace((model, p.folder.clone())).is_some() {
                    return Err(format!("{key}: only one printer works at a time"));
                }
            }
        }
    }
    if usb_keyboard && printer.is_some() && spec.free_usb_ports < 2 {
        return Err(format!("hardware.usb: the {} has no port for both a USB keyboard and a printer", spec.name));
    }
    let clock = hw.clock.map(|c| pc::rtc::parse_date(&c.start)).transpose().map_err(|e| format!("hardware.clock.start: {e}"))?;
    let renderer = file.host.renderer;
    if let Some(r) = renderer.as_deref().filter(|r| !["metal", "cpu"].contains(r)) {
        return Err(format!("host.renderer: expected metal or cpu, not {r:?}"));
    }
    if let Some(mib) = file.host.jit_cache.filter(|&m| !JIT_CACHE_MIB.contains(&m.into())) {
        let (least, most) = (JIT_CACHE_MIB.start(), JIT_CACHE_MIB.end());
        return Err(format!("host.jitCache: {mib} is not a size from {least} to {most} MiB"));
    }
    let capture_mouse = file.host.capture_mouse.as_deref().map(crate::capture::parse_mode).transpose();
    Ok(Machine {
        board,
        cpu,
        cpus: hw.cpu.as_ref().map_or(1, |c| c.count) * cpu.threads(),
        memory: hw.memory,
        ide,
        hpet: hw.board.hpet,
        smc: hw.board.smc,
        battery,
        boot: boot_order,
        boot_menu: boot.menu,
        gpu: match display {
            Card::Gpu(model) => Some(model),
            _ => None,
        },
        sound,
        voodoo2,
        live,
        nics,
        disks: [hda, hdb],
        cdrom_drive: cdrom.is_some(),
        cdrom: cdrom.filter(|p| !p.is_empty()),
        floppies: [fda, fdb],
        serial,
        usb_keyboard,
        printer,
        clock,
        renderer,
        capture_mouse: capture_mouse.map_err(|e| format!("host.captureMouse: {e}"))?.unwrap_or_default(),
        audio_silent: file.host.audio == Some(HostAudio::Silent),
        jit: file.host.jit.unwrap_or(true),
        jit_cache: file.host.jit_cache,
    })
}

fn kind_id(k: DriveKind) -> &'static str {
    match k {
        DriveKind::Disk => "disk",
        DriveKind::Cdrom => "cdrom",
        DriveKind::Floppy => "floppy",
    }
}

fn nic(model: pc::nic::Model, index: usize, c: &CardConfig) -> Result<NicSpec, String> {
    let network = match &c.network {
        None => nics::Network::Unplugged,
        Some(Network::User { forward }) => {
            let opts: Vec<String> = forward.iter().map(|f| format!("hostfwd={f}")).collect();
            nics::Network::User(net::user::UserNet::from_opts(opts.iter().map(String::as_str))?)
        }
        Some(Network::Hub { group, local_address }) => {
            let opts = [Some(format!("mcast={group}")), local_address.as_ref().map(|a| format!("localaddr={a}"))];
            nics::Network::Mcast(net::mcast::McastNet::from_opts(opts.iter().flatten().map(String::as_str))?)
        }
    };
    let mac = match &c.mac {
        Some(m) => nics::parse_mac(m)?,
        None => nics::default_mac(index),
    };
    Ok(NicSpec { model, mac, network })
}

/// Whether there is a BIOS for the board, and the boot ROM for it on a board that has one.
fn has_firmware(roms: &[PathBuf], board: BoardModel) -> bool {
    let Some(bios) = pc::roms::find(roms, board.spec().roms) else { return false };
    let wanted = std::fs::read(bios.path).map(|b| board.boot_roms(&b)).unwrap_or_default();
    wanted.is_empty() || pc::roms::find(roms, wanted).is_some()
}

/// What `--list-hardware` prints: every board with what fits on it.
pub fn hardware(roms: &[PathBuf]) -> Value {
    let boards = BoardModel::ALL.map(|b| {
        let spec = b.spec();
        let slots: Vec<_> = spec
            .slots
            .iter()
            .map(|s| {
                let cards: Vec<_> = CARDS.iter().filter(|c| c.2.fits(s.kind, spec)).map(|c| c.0).collect();
                json!({ "id": s.id, "name": s.name, "cards": cards })
            })
            .collect();
        let memory = match spec.memory {
            MemorySlots::Any => json!({ "slots": 1 }),
            MemorySlots::Dimms { count, .. } => json!({ "slots": count, "modules": spec.memory.modules() }),
        };
        let options: &[&str] = match b.vendor_bios() {
            true if spec.apple() || spec.console() => &[],
            true => &["usbKeyboard"],
            false => &["ide", "hpet", "smc", "battery", "boot", "usbKeyboard"],
        };
        let fits = |bay: &&DriveBay| match bay.boot {
            BootDevice::Floppy(_) => spec.has_floppy_controller(),
            BootDevice::Disk(n) => n == 0 || !spec.console(),
            BootDevice::Cdrom => true,
        };
        let drives: Vec<_> = BAYS.iter().filter(fits).map(|b| b.id).collect();
        json!({
            "id": spec.id,
            "name": spec.name,
            "sockets": spec.sockets,
            "cpus": spec.cpus.iter().map(|&m| cpu_id(m)).collect::<Vec<_>>(),
            "memory": memory,
            "slots": slots,
            "serial": COM_PORTS[..spec.serial_ports],
            "drives": drives,
            "options": options,
            "freeUSBPorts": spec.free_usb_ports,
            "ownBIOS": b.vendor_bios(),
            "ownSound": spec.onboard_sound,
            "ownSMC": spec.apple(),
            "console": spec.console(),
            "hasBIOS": !b.vendor_bios() || has_firmware(roms, b),
        })
    });
    let named = |(id, name): (&str, &str)| json!({ "id": id, "name": name });
    json!({
        "boards": boards,
        "cpus": CPUS.map(|c| named((c.0, c.2))),
        "cards": CARDS.map(|(id, name, card)| match card {
            Card::Gpu(model) if !model.roms().is_empty() => json!({ "id": id, "name": name, "hasBIOS": pc::roms::find(roms, model.roms()).is_some() }),
            _ => named((id, name)),
        }),
        "printers": printer::MODELS.map(|m| named((m.id, m.name))),
        "drives": BAYS.iter().map(|b| json!({ "id": b.id, "name": b.name, "type": kind_id(b.kind) })).collect::<Vec<_>>(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const XP: &str = r#"{
        "version": 2,
        "info": { "name": "XP", "anything": ["the manager", "likes"] },
        "hardware": {
            "board": { "model": "virtual-i440bx", "battery": { "percent": 40, "ac": true }, "boot": { "order": ["secondary-master", "primary-master"] } },
            "cpu": { "model": "pentium4", "count": 1 },
            "memory": [512],
            "slots": {
                "agp": { "card": "radeon-9700-pro" },
                "sound": { "card": "hda-ich7" },
                "pci3": { "card": "ne2k-pci", "network": { "type": "hub", "group": "230.0.0.1:1234" } }
            },
            "drives": {
                "primary-master": { "type": "disk", "image": "disk.img" },
                "secondary-master": { "type": "cdrom", "image": "/isos/xp.iso" },
                "floppy-a": { "type": "floppy" }
            },
            "serial": { "com2": { "type": "tcp", "address": "localhost:4445" } },
            "clock": { "start": "2002-08-29T12:00:00" }
        },
        "host": { "captureMouse": "auto", "args": ["--vnc", "5900"] }
    }"#;

    fn cli(args: &[&str]) -> Cli {
        <Cli as clap::Parser>::try_parse_from([&["pcslop"], args].concat()).unwrap_or_else(|e| panic!("{e}"))
    }

    fn file(text: &str) -> Source {
        Source::parse(text, "/vms/xp".into()).unwrap()
    }

    fn with(source: Option<&Source>, args: &[&str]) -> Result<Machine, String> {
        build(&describe(source, &cli(args), None)?)
    }

    fn refusal(args: &[&str]) -> String {
        with(Some(&file(XP)), args).err().unwrap_or_else(|| panic!("{args:?} was accepted"))
    }

    #[test]
    fn a_file_describes_the_whole_machine() {
        let source = file(XP);
        assert_eq!(source.args().unwrap(), ["--vnc", "5900"]);
        let m = with(Some(&source), &[]).unwrap();
        assert!(m.board == BoardModel::VirtualI440bx && m.gpu.is_some() && m.cpu == Cpu::Pentium4);
        assert_eq!(m.memory, [512]);
        assert_eq!(m.sound, Some(SoundCard::Hda));
        assert_eq!(m.disks, [Some("/vms/xp/disk.img".into()), None], "relative paths start at the file");
        assert_eq!(m.cdrom.as_deref(), Some("/isos/xp.iso"));
        assert_eq!(m.floppies, [Some(String::new()), None]);
        assert_eq!(m.boot, [BootDevice::Cdrom, BootDevice::Disk(0)]);
        assert_eq!(m.serial, [SerialSpec::None, SerialSpec::Tcp("localhost:4445".into())]);
        assert!(matches!(m.battery, BatterySource::Fixed(Power { ac_online: true, battery: Some(_) })));
        assert_eq!(m.clock, pc::rtc::parse_date("2002-08-29T12:00:00").ok());
        assert_eq!(m.capture_mouse, CaptureMode::Auto);
    }

    #[test]
    fn a_card_keeps_its_slot_and_address_whatever_else_is_plugged_in() {
        let m = with(Some(&file(XP)), &[]).unwrap();
        assert_eq!((m.nics[0].0, m.nics[0].1.mac), (2, nics::default_mac(2)));
        let more = with(Some(&file(XP)), &["--set", "hardware.slots.pci1.card=rtl8139"]).unwrap();
        assert_eq!(more.nics.len(), 2);
        assert_eq!(more.nics[1], m.nics[0]);
        assert_eq!(more.nics[0].1.network, nics::Network::Unplugged);
    }

    #[test]
    fn what_a_file_leaves_out_is_not_there() {
        let m = with(
            Some(&file(
                r#"{"version": 2, "hardware": {"board": {"model": "virtual-i440fx"}, "memory": [64], "slots": {"video": {"card": "stdvga"}}}}"#,
            )),
            &[],
        )
        .unwrap();
        assert!(m.nics.is_empty() && m.sound.is_none() && !m.cdrom_drive && m.serial.is_empty());
        assert!(matches!(m.battery, BatterySource::Fixed(Power { battery: None, .. })));
    }

    #[test]
    fn options_and_then_set_change_the_file() {
        let m = with(Some(&file(XP)), &["--ram", "256", "--gpu", "stdvga", "--no-net", "--hda", "/other.img", "--set", "hardware.memory=[1024]"]).unwrap();
        assert_eq!(m.memory, [1024]);
        assert!(m.gpu.is_none() && m.nics.is_empty());
        assert_eq!(m.disks[0].as_deref(), Some("/other.img"));
        let m = with(Some(&file(XP)), &["--set", "hardware.drives.primary-master=null", "--set", "hardware.slots.sound=null"]).unwrap();
        assert!(m.disks[0].is_none() && m.sound.is_none());
        let m = with(Some(&file(XP)), &["--set", "host.jitCache=64"]).unwrap();
        assert_eq!(m.jit_cache, Some(64));
        assert_eq!(with(Some(&file(XP)), &["--jit-cache", "512"]).unwrap().jit_cache, Some(512));
        let m = with(Some(&file(XP)), &["--set", "hardware.drives.primary-master.image=b.img"]).unwrap();
        assert_eq!(m.disks[0].as_deref(), Some("/vms/xp/b.img"));
    }

    #[test]
    fn mistakes_are_refused_with_the_key_they_are_in() {
        for (change, key) in [
            ("hardware.colour=red", "hardware.colour"),
            ("hardware.slots.pci9.card=rtl8139", "hardware.slots.pci9"),
            ("hardware.slots.pci1.card=voodoo9", "hardware.slots.pci1.card"),
            ("hardware.slots.pci1.card=radeon-9700-pro", "hardware.slots.pci1.card"),
            ("hardware.slots.video.card=stdvga", "hardware.slots.video"),
            ("hardware.slots.agp=null", "hardware.slots"),
            ("hardware.slots.sound.mac=52:54:00:12:34:56", "hardware.slots.sound"),
            ("hardware.slots.pci3.network.group=10.0.0.1:1", "hardware.slots.pci3"),
            ("hardware.drives.secondary-slave.type=disk", "hardware.drives.secondary-slave"),
            ("hardware.drives.primary-slave.type=cdrom", "hardware.drives.primary-slave.type"),
            ("hardware.drives.primary-master.image=null", "hardware.drives.primary-master.image"),
            ("hardware.cpu.model=k7", "hardware.cpu.model"),
            ("hardware.cpu.count=9", "hardware.cpu.count"),
            ("hardware.memory=[256,256]", "hardware.memory"),
            ("hardware.board.model=p5q", "hardware.board.model"),
            ("hardware.board.battery=big", "hardware.board.battery"),
            ("hardware.serial.com5.type=stderr", "hardware.serial.com5"),
            ("hardware.serial.com1.type=lpt", "hardware.serial.com1.type"),
            ("hardware.clock.start=yesterday", "hardware.clock.start"),
            ("hardware.usb=[\"mouse\"]", "hardware.usb[0]"),
            ("hardware.usb=[{\"printer\":\"hp-color-laserjet-4550\"}]", "hardware.usb[0]"),
            ("hardware.usb=[{\"printer\":\"hp-color-laserjet-4550\",\"folder\":\"\"}]", "hardware.usb[0].folder"),
            ("hardware.usb=[\"keyboard\",{\"printer\":\"epson\",\"folder\":\"x\"}]", "hardware.usb[1].printer"),
            ("host.renderer=vulkan", "host.renderer"),
            ("host.captureMouse=no", "host.captureMouse"),
            ("host.jitCache=16", "host.jitCache"),
            ("host.jitCache=4096", "host.jitCache"),
        ] {
            let e = refusal(&["--set", change]);
            assert!(e.starts_with(&format!("{key}:")), "{change} should blame {key}: {e}");
        }
    }

    #[test]
    fn a_real_board_takes_only_what_fits_on_it() {
        let m = with(None, &["--board", "p4b", "--ram", "768"]).unwrap();
        assert_eq!(m.memory, [512, 256]);
        assert!(m.sound.is_none() && m.nics.len() == 1 && m.gpu.is_none());
        for args in [
            &["--hpet"][..],
            &["--boot", "dc"],
            &["--ide", "ich"],
            &["--sound", "hda"],
            &["--battery", "50"],
            &["--ram", "96"],
            &["--cpu", "core2"],
            &["--serial", "none", "--serial", "none", "--serial", "none"],
        ] {
            assert!(with(None, &[&["--board", "p4b"], args].concat()).is_err(), "{args:?}");
        }
        assert!(with(None, &["--board", "p4b", "--no-audio"]).unwrap().audio_silent);
        for cpu in ["p2", "p3"] {
            assert!(with(None, &["--board", "p3bf", "--cpu", cpu]).unwrap().sound.is_none());
        }
        assert!(with(None, &["--board", "p3bf", "--cpu", "p4"]).is_err());
        assert_eq!(with(None, &["--board", "a7v133"]).unwrap().cpu, Cpu::AthlonXp);
        assert!(with(None, &["--board", "a7v133", "--cpu", "athlon"]).is_ok());
        assert!(with(None, &["--board", "a7v133", "--cpu", "p3"]).is_err());
        let vaio = with(None, &["--board", "rx360ds", "--ram", "512", "--nic", "user", "--nic", "user,model=ne2k_pci"]);
        assert_eq!(vaio.unwrap().nics.iter().map(|(slot, _)| *slot).collect::<Vec<_>>(), [0, 1]);
        assert!(with(None, &["--board", "rx360ds", "--nic", "user,model=ne2k_pci"]).is_err(), "its own network chip is an RTL8139");
        assert!(with(None, &["--board", "rx360ds", "--ram", "768"]).is_err());
    }

    #[test]
    fn a_voodoo_2_shares_the_pci_slots_with_the_network_cards() {
        let places = |m: Result<Machine, String>| m.map(|m| (m.voodoo2, m.nics.iter().map(|n| n.0).collect::<Vec<_>>())).unwrap();
        assert_eq!(places(with(None, &["--board", "p3bf", "--voodoo2"])), (Some(5), vec![0]));
        let source = file(XP);
        let in_first = ["--set", "hardware.slots.pci1.card=voodoo2"];
        assert_eq!(places(with(Some(&source), &in_first)), (Some(0), vec![2]));
        let both = Source { folder: "/".into(), value: describe(Some(&source), &cli(&in_first), None).unwrap() };
        assert_eq!(places(with(Some(&both), &["--voodoo2", "--nic", "user", "--nic", "user"])), (Some(0), vec![1, 2]));
        assert!(with(Some(&both), &["--set", "hardware.slots.pci2.card=voodoo2"]).is_err(), "SLI is not emulated");
        assert!(with(None, &["--board", "imac41", "--voodoo2"]).is_err());
    }

    #[test]
    fn a_sound_blaster_live_shares_the_pci_slots_and_leaves_onboard_sound_alone() {
        let places = |m: Result<Machine, String>| m.map(|m| (m.live, m.sound, m.nics.iter().map(|n| n.0).collect::<Vec<_>>())).unwrap();
        assert_eq!(places(with(None, &["--board", "p3bf", "--sound", "sblive"])), (Some(5), None, vec![0]));
        assert_eq!(places(with(None, &["--sound", "sblive"])).1, None, "instead of the default card");
        let source = file(XP);
        let in_first = ["--set", "hardware.slots.pci1.card=sblive"];
        assert_eq!(places(with(Some(&source), &in_first)), (Some(0), Some(SoundCard::Hda), vec![2]), "a file may have both");
        let both = Source { folder: "/".into(), value: describe(Some(&source), &cli(&in_first), None).unwrap() };
        assert_eq!(places(with(Some(&both), &["--sound", "sblive", "--nic", "user", "--nic", "user"])), (Some(0), None, vec![1, 2]));
        assert_eq!(places(with(Some(&both), &["--no-audio"])), (None, None, vec![2]));
        assert!(with(Some(&both), &["--set", "hardware.slots.pci2.card=sblive"]).is_err());
        assert!(with(None, &["--board", "imac41", "--sound", "sblive"]).is_err(), "no PCI slot");
    }

    #[test]
    fn a_printer_goes_beside_the_usb_keyboard_where_there_is_a_port() {
        let folder = |m: Result<Machine, String>| m.map(|m| (m.usb_keyboard, m.printer.map(|p| p.1)));
        let set = ["--set", r#"hardware.usb=["keyboard",{"printer":"hp-color-laserjet-4550","folder":"Prints"}]"#];
        assert_eq!(folder(with(Some(&file(XP)), &["--printer", "/out"])), Ok((false, Some("/out".into()))));
        assert_eq!(folder(with(Some(&file(XP)), &[&["--board", "p4p800", "--cpu", "p4", "--ram", "512", "--no-net", "--no-audio", "--set", "hardware.board.battery=null", "--set", "hardware.board.boot=null"], &set[..]].concat())), Ok((true, Some("/vms/xp/Prints".into()))), "relative to the file");
        assert_eq!(folder(with(None, &["--board", "k8n51gmf", "--usb-keyboard", "--printer", "/out"])), Ok((true, Some("/out".into()))));
        assert_eq!(folder(with(None, &["--board", "imac41", "--printer", "/out"])), Ok((false, Some("/out".into()))));
        assert!(with(Some(&file(XP)), &set).is_err(), "a PIIX has two ports, and the tablet is in one");
        assert!(with(None, &["--board", "p3bf", "--usb-keyboard", "--printer", "/out"]).is_err());
    }

    #[test]
    fn sound_picks_the_card_and_battery_off_removes_the_battery() {
        for (name, card) in [("ac97", SoundCard::Ac97(Ac97Model::Ich)), ("ac97-ich2", SoundCard::Ac97(Ac97Model::Ich2)), ("hda", SoundCard::Hda), ("hda-ich7", SoundCard::Hda)] {
            assert_eq!(with(None, &["--sound", name]).unwrap().sound, Some(card), "{name}");
        }
        assert!(matches!(with(None, &["--battery", "off"]).unwrap().battery, BatterySource::Fixed(Power { battery: None, .. })));
    }

    #[test]
    fn no_options_give_the_usual_virtual_board() {
        let m = with(None, &[]).unwrap();
        assert!(m.board == BoardModel::VirtualI440fx && m.memory == [256] && m.cdrom_drive);
        assert_eq!(m.sound, Some(SoundCard::Ac97(Ac97Model::Ich)));
        assert!(matches!(m.battery, BatterySource::Host));
        assert_eq!(m.nics, [(0, nic(pc::nic::Model::Rtl8139, 0, &CardConfig { card: String::new(), mac: None, network: Some(Network::User { forward: vec![] }) }).unwrap())]);
        assert!(with(None, &["--gpu", "radeon"]).unwrap().board == BoardModel::VirtualI440bx);
        assert!(with(None, &["--gpu", "radeon", "--board", "fx"]).is_err());
        let geforce = with(None, &["--gpu", "geforce3"]).unwrap();
        assert!(geforce.board == BoardModel::VirtualI440bx && geforce.gpu == Some(GpuModel::GeForce3));
        assert!(with(None, &["--gpu", "geforce3", "--board", "i945gtm"]).is_err());
        let x1600 = with(None, &["--gpu", "x1600"]).unwrap();
        assert!(x1600.board == BoardModel::AopenI945GTmVhl && x1600.gpu == Some(GpuModel::RadeonX1600));
        assert!(with(None, &["--gpu", "x1600", "--board", "p4b"]).is_err());
        let x300 = with(None, &["--gpu", "x300", "--board", "k8n51gmf", "--cpu", "athlon64"]).unwrap();
        assert!(x300.board == BoardModel::GigabyteK8n51Gmf && x300.gpu == Some(GpuModel::RadeonX300));
        assert!(with(None, &["--gpu", "x300", "--board", "bx"]).is_err());
        assert!(with(None, &["--gpu", "x300", "--board", "imac41"]).is_err());
        let imac = with(None, &["--board", "imac41"]).unwrap();
        assert!(imac.gpu == Some(GpuModel::RadeonX1600));
        assert_eq!(imac.nics.iter().map(|(slot, n)| (*slot, n.model)).collect::<Vec<_>>(), [(0, pc::nic::Model::Yukon2)]);
        let shared = with(None, &["--board", "imac41", "--nic", "socket,mcast=230.0.0.1:1234"]).unwrap();
        assert_eq!(shared.nics[0].1.model, pc::nic::Model::Yukon2);
        assert!(with(None, &["--board", "imac41", "--no-net"]).unwrap().nics.is_empty());
        assert!(with(None, &["--board", "imac41", "--nic", "user,model=rtl8139"]).is_err());
        assert!(with(None, &["--board", "bx", "--nic", "user,model=yukon2"]).is_err(), "it is not a card");
        assert!(with(None, &["--board", "imac41", "--gpu", "stdvga"]).is_err());
        assert!(with(None, &["--board", "imac41", "--fda"]).is_err());
        assert!(with(None, &["--set", "hardware.board.model=asus-p4b"]).unwrap().board == BoardModel::AsusP4b);
    }

    #[test]
    fn other_versions_are_refused_with_a_way_out() {
        let parse = |t: &str| Source::parse(t, "/".into()).err().unwrap();
        assert!(parse(r#"{"id": "x", "name": "XP", "config": {}}"#).contains("open the pcslop app"));
        assert!(parse(r#"{"version": 3}"#).contains("newer pcslop"));
        assert!(parse("hda = \"xp.img\"").contains("not a machine file"));
        assert!(file(r#"{"version": 2, "host": {"args": ["--machine", "x"]}}"#).args().is_err());
    }

    #[test]
    fn every_board_lists_what_fits() {
        let listed = hardware(&[]);
        let p4b = &listed["boards"][4];
        assert_eq!(p4b["memory"], json!({ "slots": 3, "modules": [64, 128, 256, 512] }));
        assert_eq!(p4b["slots"][0]["cards"], json!(["stdvga", "radeon-9700-pro", "geforce3"]));
        assert_eq!(listed["boards"][1]["slots"][0]["cards"], json!(["radeon-9700-pro", "geforce3"]));
        let cards: Vec<_> = listed["cards"].as_array().unwrap().iter().filter_map(|c| Some((c["id"].as_str()?, c["hasBIOS"].as_bool()?))).collect();
        assert_eq!(cards, [("radeon-9700-pro", false), ("radeon-x300", false), ("radeon-x1600", false), ("geforce3", false)]);
        assert_eq!((&p4b["drives"][0], &p4b["options"]), (&json!("floppy-a"), &json!(["usbKeyboard"])));
        let xbox = listed["boards"].as_array().unwrap().iter().find(|b| b["console"] == true).unwrap();
        assert_eq!((&xbox["drives"], &xbox["options"]), (&json!(["primary-master", "secondary-master"]), &json!([])));
        let imac = &listed["boards"][10];
        assert_eq!((&imac["drives"], &imac["options"]), (&json!(["primary-master", "primary-slave", "secondary-master"]), &json!([])));
        assert_eq!(imac["slots"][1]["cards"], json!(["yukon2"]));
        assert!(!p4b["slots"].to_string().contains("yukon2"));
        assert_eq!((&p4b["ownSound"], &listed["boards"][7]["ownSound"]), (&json!(true), &json!(false)), "the BP6 has only the PC speaker");
        assert_eq!((&p4b["ownBIOS"], &p4b["hasBIOS"]), (&json!(true), &json!(false)));
    }
}
