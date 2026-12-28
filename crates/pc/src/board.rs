//! A board with its parts in place: the CPU's view of it, and the host's.

use std::io::Write;
use std::sync::Arc;

use x86::bus::{ApicImage, Bus, LegacyMemory};

use crate::address_map::AddressMap;
use crate::apu::XboxAudio;
use crate::audio::{self, Audio};
use crate::battery::{self, PowerDevice};
use crate::chipset::{mcp51, vt82c686};
use crate::core::Core;
use crate::device::{Claim, Devices, Handle, Io, Mmio, bytes_le, floating};
use crate::display::Display;
use crate::fdc::Geometry;
use crate::i8042::I8042;
use crate::legacy::{Floppies, SerialPorts, SystemTimer};
use crate::pci::{self, Bdf, ConfigSpace};
use crate::pci_bus::PciBus;
use crate::pm::PowerManagement;
use crate::rtc::Rtc;
use crate::seabios::{self, BootDevice, SeaBios};
use crate::storage::Drives;
use crate::uart::{self, Uart};
use crate::usb_host::{self, UsbHost};
use crate::interrupts::Signals;
use crate::{BoardModel, Config, acpi, apic, boards, nic, nonvolatile, pic, pm, roms, voodoo};

/// The PCI identity of the AC'97 function; drivers pick it by ID.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Ac97Model {
    /// The ICH's AC'97 function (8086:2415).
    #[default]
    Ich,
    /// The ICH2's (8086:2445), which Mac OS X's AppleAC97AudioIntelICH drives.
    Ich2,
    /// The ICH5's (8086:24d5), whose registers are also in memory.
    Ich5,
    /// An ICH2 with a Crystal CS4299, whose subsystem IDs the firmware fills in.
    Ich2Cs4299,
    /// The MCP51's (10de:026b) with a Realtek ALC850.
    Mcp51,
    /// The VT82C686B's (1106:3058) with a VIA VT1612A.
    Via686,
}

/// The parts the host side talks to.
pub(crate) struct Parts {
    pub timer: Handle<SystemTimer>,
    pub rtc: Handle<Rtc>,
    pub floppies: Option<Handle<Floppies>>,
    pub serial: Handle<SerialPorts>,
    pub keyboard: Option<Handle<I8042>>,
    pub battery: Option<Battery>,
    pub drives: Drives,
    pub usb: Handle<UsbHost>,
    /// The controller for a printer: a second one if there is one, whose ports are all free.
    pub printer_usb: Handle<UsbHost>,
    /// Index of the device with the ACPI PM timer.
    pub pm: usize,
    pub display: Handle<Display>,
    pub sound: Option<Handle<Audio>>,
    pub nics: Vec<Handle<nic::Card>>,
    /// The board resets a CPU that halted for good.
    pub watchdog: bool,
}

/// The battery's registers, and the function whose GPE says they changed.
#[derive(Clone, Copy)]
pub(crate) struct Battery {
    pub device: Handle<PowerDevice>,
    pub pm: Handle<PowerManagement>,
}

/// Where a board's sound comes from.
pub(crate) enum Sound {
    /// A card in this slot.
    Slot(Bdf),
    /// The south bridge's own AC'97 function, with its interrupt pin.
    Onboard { at: Bdf, pin: u8, model: Ac97Model },
    /// The south bridge's own HD Audio function, with its configuration space.
    OnboardHda { at: Bdf, config: fn() -> ConfigSpace },
    /// The Xbox's APU and AC'97 controller, of which this is the second.
    Xbox(Handle<XboxAudio>),
    /// Only the PC speaker.
    None,
}

/// Where expansion cards go.
pub(crate) struct Slots {
    pub sound: Sound,
    pub pci: &'static [Bdf],
}

pub struct Board {
    pub(crate) model: BoardModel,
    // Devices stop their threads when dropped, so they go before the RAM those threads use.
    pub(crate) devices: Devices,
    pub(crate) core: Core,
    map: AddressMap,
    pub(crate) parts: Parts,
    slots: Slots,
    /// Only on boards that run SeaBIOS.
    seabios: Option<SeaBios>,
    /// Of the firmware the board was built with, before the guest reprogrammed any of it.
    pub(crate) rom_sha256: String,
    pub(crate) nonvolatile: Option<nonvolatile::Store>,
    /// Serial ports that something is connected to.
    serial_used: usize,
    /// The ISO in the CD-ROM drive.
    cdrom: Option<String>,
    disc_problem: Option<String>,
    /// The network chip soldered to the board, in the first place for cards.
    lan: Option<Handle<nic::Card>>,
    voodoo: Option<Handle<voodoo::Card>>,
    monitor: voodoo::Monitor,
    /// A Sound Blaster Live in a PCI slot, beside whatever else makes sound.
    live: Option<Handle<Audio>>,
}

const CONFIG_ADDRESS: u16 = 0xcf8;
const RESET_CONTROL: u16 = 0xcf9;
const CONFIG_DATA: u16 = 0xcfc;
/// Longest time between ticks while the CPU is halted.
const MAX_WAIT_NS: u64 = 1_000_000;

/// `PCSLOP_PORT_TRACE` logs accesses to ports that no device answers, except the POST delay port.
fn trace_unclaimed(what: &str, port: u16, v: u8) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if port != 0xe1 && *ON.get_or_init(|| std::env::var_os("PCSLOP_PORT_TRACE").is_some_and(|v| !v.is_empty())) {
        eprintln!("port: {what} {port:04x} {v:02x}");
    }
}

/// `PCSLOP_SMM_TRACE=io` also logs the port accesses that SMI handlers make.
fn traces_smm_ports() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("PCSLOP_SMM_TRACE").is_some_and(|v| v == "io"))
}

fn no_floppy_drive() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::NotFound, "this machine has no such floppy drive")
}

/// `PCSLOP_PCI_TRACE` logs accesses to PCI configuration space.
fn trace_config(what: &str, pci: &PciBus, f: Option<usize>, off: usize, size: u8, v: u32) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *ON.get_or_init(|| std::env::var_os("PCSLOP_PCI_TRACE").is_some_and(|v| !v.is_empty())) {
        let at = Bdf::new((pci.addr >> 16) as u8, (pci.addr >> 11) as u8 & 0x1f, (pci.addr >> 8) as u8 & 7);
        let nobody = if f.is_none() { "nobody at " } else { "" };
        eprintln!("pci: {what} {nobody}{:02x}:{:02x}.{} {off:03x}.{size} {v:0width$x}", at.bus, at.dev, at.func, width = 2 * size as usize);
    }
}

/// Mac OS X stretches the middle 85% of an absolute pointer's range over the
/// screen, so the whole screen goes there.
pub(crate) fn inside_apples_bounds(v: u16) -> u16 {
    let middle = usb::MAX_COORD as i32 / 2;
    (middle + (v as i32 - middle) * 85 / 100) as u16
}

impl Board {
    /// Builds the board that `cfg` describes, or says which part does not fit on it.
    pub fn new(cfg: Config) -> Result<Self, String> {
        boards::build(cfg)
    }

    pub(crate) fn assemble(model: BoardModel, devices: Devices, core: Core, parts: Parts, slots: Slots, seabios: Option<SeaBios>) -> Board {
        let rom_sha256 = roms::sha256(&core.rom);
        let mut b = Board { model, devices, core, map: AddressMap::new(), parts, slots, seabios, rom_sha256, nonvolatile: None, serial_used: 1, cdrom: None, disc_problem: None, lan: None, live: None, voodoo: None, monitor: Default::default() };
        if let Some(at) = b.parts.drives.cdrom {
            let ide = &mut b.devices.get_mut(at.ide).ide;
            match model {
                BoardModel::Xbox => ide.attach_xbox_drive(at.channel, at.slot, None, None),
                _ => ide.attach_cdrom(at.channel, at.slot, None),
            }
        }
        b.remap();
        b
    }

    /// Follows changes to the ranges devices decode.
    pub(crate) fn remap(&mut self) {
        self.map.update(self.devices.claims(&self.core.pci));
    }

    fn sync_pci_irqs(&mut self) {
        self.core.irq.pci_changed = false;
        let devices = &self.devices;
        let lines = self.core.pci.interrupt_lines(|dev| devices.at(dev).intx());
        for (addr, data) in lines.msis {
            self.core.irq.send_msi(addr, data);
        }
        self.core.irq.set_pci_lines(lines.pins, lines.irqs);
    }

    /// The PCI functions that hold their interrupt line.
    pub fn describe_pci_interrupts(&self) -> String {
        self.core.pci.describe_interrupts(|dev| self.devices.at(dev).intx())
    }

    fn sync_changed_irqs(&mut self) {
        if std::mem::take(&mut self.core.bars_changed) {
            self.remap();
        }
        if self.core.irq.pci_changed {
            self.sync_pci_irqs();
        }
    }

    /// Adds an AC'97 audio controller that plays into `out`. A board that has
    /// one built in connects that to `out` instead, and takes no other `model`.
    pub fn add_ac97(&mut self, model: Option<Ac97Model>, out: Box<dyn ac97::AudioOut>) -> Result<(), String> {
        let (at, pin, model) = match self.slots.sound {
            Sound::Slot(at) => (at, 1, model.unwrap_or_default()),
            Sound::Onboard { at, pin, model: own } if model.is_none_or(|m| m == own) => (at, pin, own),
            Sound::Onboard { .. } => return Err(format!("the {} has another AC'97 controller built in", self.model.spec().name)),
            Sound::OnboardHda { .. } | Sound::Xbox(_) | Sound::None => return Err(format!("the {} has no place for an AC'97 controller", self.model.spec().name)),
        };
        let device = match model {
            Ac97Model::Ich => ac97::PCI_DEVICE,
            Ac97Model::Ich2 | Ac97Model::Ich2Cs4299 => ac97::ICH2_PCI_DEVICE,
            Ac97Model::Ich5 => ac97::ICH5_PCI_DEVICE,
            Ac97Model::Mcp51 => {
                let card = audio::Card::Ac97(ac97::Ac97::nvidia(ac97::codec::Model::Alc850, out));
                self.connect_sound(at, mcp51::audio(), card);
                return Ok(());
            }
            Ac97Model::Via686 => {
                let card = audio::Card::Via(ac97::via::Via686::new(ac97::codec::Model::Vt1612a, out));
                self.connect_sound(at, vt82c686::audio(), card);
                return Ok(());
            }
        };
        let mut c = ConfigSpace::new(ac97::PCI_VENDOR, device, ac97::PCI_CLASS_CODE, 0x01, 0x00);
        let codec = if model == Ac97Model::Ich2Cs4299 {
            c.writable[0x2c..0x30].fill(0xff);
            ac97::codec::Model::Cs4299
        } else {
            c.set16(0x2c, 0x1af4);
            c.set16(0x2e, 0x1100);
            ac97::codec::Model::Stac9700
        };
        c.add_bar(0, pci::BarKind::Io, ac97::NAM_LEN as u32);
        c.add_bar(1, pci::BarKind::Io, ac97::NABM_LEN as u32);
        if model == Ac97Model::Ich5 {
            audio::add_memory_bars(&mut c);
        }
        c.writable[0x04] |= 0x04;
        c.data[pci::INTERRUPT_PIN] = pin;
        self.connect_sound(at, c, audio::Card::Ac97(ac97::Ac97::new(codec, out)));
        Ok(())
    }

    /// Adds `card`, or puts it in the place of the one that the board has built in.
    fn connect_sound(&mut self, at: Bdf, cfg: ConfigSpace, card: audio::Card) {
        match self.parts.sound {
            Some(built_in) => self.devices.get_mut(built_in).plug_speakers(card),
            None => self.add_sound(at, cfg, card),
        }
    }

    /// Whether the board has a sound chip of its own.
    pub fn has_onboard_sound(&self) -> bool {
        matches!(self.slots.sound, Sound::Onboard { .. } | Sound::OnboardHda { .. } | Sound::Xbox(_))
    }

    /// Connects the board's own sound chip to `out`.
    pub fn connect_onboard_sound(&mut self, out: Box<dyn sound::AudioOut>) -> Result<(), String> {
        match self.slots.sound {
            Sound::OnboardHda { .. } => self.add_hda(out),
            Sound::Xbox(h) => {
                self.devices.get_mut(h).plug_speakers(out);
                Ok(())
            }
            _ => self.add_ac97(None, out),
        }
    }

    /// Adds an ICH7 HD Audio controller that plays into `out`, or connects the
    /// one that the board has built in.
    pub fn add_hda(&mut self, out: Box<dyn sound::AudioOut>) -> Result<(), String> {
        let at = match self.slots.sound {
            Sound::Slot(at) => at,
            Sound::OnboardHda { at, config } => {
                self.connect_sound(at, config(), audio::Card::Hda(hda::Hda::new(out)));
                return Ok(());
            }
            _ => return Err(format!("the {} has no HD Audio", self.model.spec().name)),
        };
        self.change_layout(|l| l.hda = true);
        let mut c = audio::hda_config(hda::PCI_REVISION);
        // The Core Duo Mac mini's controller carries its codec's ID as subsystem,
        // which Linux's quirk tables key on.
        c.set32(0x2c, hda::codec::VENDOR_ID.rotate_left(16));
        c.add_msi(0x60);
        self.add_sound(at, c, audio::Card::Hda(hda::Hda::new(out)));
        Ok(())
    }

    /// Tells SeaBIOS, on a board that runs it, about a changed set of parts.
    fn change_layout(&mut self, f: impl FnOnce(&mut acpi::Layout)) {
        if let Some(s) = &mut self.seabios {
            s.change_layout(&mut self.devices, &self.core, f);
        }
    }

    fn add_sound(&mut self, at: Bdf, cfg: ConfigSpace, card: audio::Card) {
        self.parts.sound = Some(self.devices.add_pci(&mut self.core, at, cfg, |f| Audio::new(card, f)));
        self.remap();
    }

    /// Moves the sound card's bus masters onto a thread of their own, so they
    /// keep time while this one is busy. `wake` is called when the card
    /// raises its interrupt and should get the CPU to call [`Board::tick`].
    pub fn start_audio_thread(&mut self, wake: Box<dyn Fn() + Send + Sync>) {
        let wake: Arc<dyn Fn() + Send + Sync> = wake.into();
        for h in [self.parts.sound, self.live].into_iter().flatten() {
            let wake = wake.clone();
            self.devices.get_mut(h).start_thread(Box::new(move || wake()), &mut self.core);
        }
        if let Sound::Xbox(h) = self.slots.sound {
            self.devices.get_mut(h).start_thread(Box::new(move || wake()), &mut self.core);
        }
    }

    /// Plugs a Sound Blaster Live that plays into `out` into a PCI slot,
    /// counted from 0. Call it before the guest starts, so the firmware sees the card.
    pub fn attach_live(&mut self, slot: usize, out: Box<dyn sound::AudioOut>) -> Result<(), String> {
        let at = self.free_slot(slot)?;
        let [sound, joystick] = audio::live_config();
        let card = audio::Card::Live(emu10k1::Emu10k1::new(out));
        self.live = Some(self.devices.add_pci(&mut self.core, at, sound, |f| Audio::new(card, f)));
        self.devices.add_pci(&mut self.core, Bdf { func: 1, ..at }, joystick, audio::GamePort::new);
        self.remap();
        Ok(())
    }

    /// Connects a parallel port printer to a USB port with a converter cable.
    pub fn plug_usb_printer(&mut self, printer: Box<dyn parallel::Peripheral>) -> Result<(), String> {
        let plugged = self.devices.get_mut(self.parts.printer_usb).plug_parallel(printer);
        plugged.then_some(()).ok_or_else(|| format!("every USB port of the {} is taken", self.model.spec().name))
    }

    /// Plugs in Xbox controller `n`, counted from 0, if it is not there yet.
    pub fn plug_gamepad(&mut self, n: usize) -> Result<(), String> {
        let plugged = n < usb_host::GAMEPADS && self.devices.get_mut(self.parts.printer_usb).plug_gamepad(n, &mut self.core);
        plugged.then_some(()).ok_or_else(|| format!("the {} has no USB port for gamepad {}", self.model.spec().name, n + 1))
    }

    pub fn unplug_gamepad(&mut self, n: usize) {
        if n < usb_host::GAMEPADS {
            self.devices.get_mut(self.parts.printer_usb).unplug_gamepad(n, &mut self.core);
        }
    }

    /// Xbox controller `n`, if it is plugged in.
    pub fn gamepad(&self, n: usize) -> Option<&usb::XboxController> {
        self.devices.get(self.parts.printer_usb).gamepad(n)
    }

    pub fn gamepad_mut(&mut self, n: usize) -> Option<&mut usb::XboxController> {
        self.devices.get_mut(self.parts.printer_usb).gamepad_mut(n)
    }

    /// Whether a gamepad is all a player has: no keyboard of either kind.
    pub fn only_gamepads(&self) -> bool {
        self.parts.keyboard.is_none() && !self.devices.get(self.parts.usb).has_keyboard() && self.gamepad(0).is_some()
    }

    fn free_slot(&self, slot: usize) -> Result<Bdf, String> {
        let slots = self.slots.pci;
        let at = *slots.get(slot).ok_or_else(|| format!("the {} has {} PCI slots", self.model.spec().name, slots.len()))?;
        if self.core.pci.functions().iter().any(|f| f.at == at) {
            return Err(format!("PCI slot {} is taken", slot + 1));
        }
        Ok(at)
    }

    /// Runs the disks' bus master transfers on a thread of their own from
    /// now on. `wake` gets this board's thread to call `tick` soon, which
    /// then completes them.
    pub fn start_ide_thread(&mut self, wake: Box<dyn Fn() + Send + Sync>) {
        let wake: Arc<dyn Fn() + Send + Sync> = wake.into();
        for &c in &self.parts.drives.controllers {
            let wake = wake.clone();
            self.devices.get_mut(c).ide.start_worker(Box::new(move || wake()));
        }
    }

    /// Runs the display card's command processor on a thread of its own from now
    /// on. `wake` gets this board's thread to call `tick` soon, which then
    /// raises the interrupts the card's thread asked for.
    pub fn start_gpu_thread(&mut self, wake: Box<dyn Fn() + Send + Sync>) {
        self.devices.get_mut(self.parts.display).start_thread(wake, &mut self.core);
    }

    /// Sends pictures the display card's thread finishes to `f`; see `radeon::Card::set_presenter`.
    pub fn set_frame_sink(&mut self, f: radeon::Presenter) {
        let f = self.monitor.main_card_only(f);
        self.devices.get_mut(self.parts.display).set_presenter(f);
    }

    /// Sends pictures the Voodoo 2's thread finishes to `f`. `wake` gets
    /// this board's thread to call `tick` soon.
    pub fn set_voodoo_sink(&mut self, wake: Box<dyn Fn() + Send>, f: radeon::Presenter) {
        if let Some(h) = self.voodoo {
            let card = self.devices.get_mut(h);
            card.chip.set_wake(wake);
            card.chip.set_presenter(f);
            self.monitor.pushed = true;
        }
    }

    /// The state of each sound card, for debugging.
    pub fn describe_audio(&self) -> Vec<String> {
        let console = match self.slots.sound {
            Sound::Xbox(h) => Some(self.devices.get(h).describe()),
            _ => None,
        };
        [self.parts.sound, self.live].into_iter().flatten().map(|h| self.devices.get(h).describe()).chain(console).collect()
    }

    pub fn describe_gpu(&self) -> Option<String> {
        self.devices.get(self.parts.display).describe()
    }

    pub fn describe_voodoo(&self) -> Option<String> {
        self.voodoo.map(|h| self.devices.get(h).chip.describe())
    }

    /// Plugs a 3dfx Voodoo 2 into a PCI slot, counted from 0, with the main
    /// display card's picture passing through it to the monitor. Call it
    /// before the guest starts, so the firmware sees the card.
    pub fn attach_voodoo(&mut self, slot: usize) -> Result<(), String> {
        let at = self.free_slot(slot)?;
        self.voodoo = Some(self.devices.add_pci(&mut self.core, at, voodoo::config_space(), voodoo::Card::new));
        self.remap();
        Ok(())
    }

    /// Plugs a network card into a PCI slot, counted from 0, cabled to
    /// `backend`. Call it before the guest starts, so the firmware sees the card.
    pub fn attach_nic(&mut self, slot: usize, model: nic::Model, mac: [u8; 6], backend: Box<dyn net::Backend>) -> Result<(), String> {
        if let Some(h) = self.lan.filter(|_| slot == 0) {
            let card = self.devices.get_mut(h);
            if model != card.nic.model() {
                return Err(format!("the {}'s own network chip is the {}", self.model.spec().name, card.nic.model().name()));
            }
            card.nic = nic::Nic::new(model, mac, backend);
            self.parts.nics.push(h);
            return Ok(());
        }
        if !model.is_pci_card() {
            return Err(format!("the {} is not a PCI card", model.name()));
        }
        let at = self.free_slot(slot)?;
        let h = self.add_nic(at, nic::Nic::new(model, mac, backend));
        self.parts.nics.push(h);
        Ok(())
    }

    fn add_nic(&mut self, at: Bdf, nic: nic::Nic) -> Handle<nic::Card> {
        let config = nic::Nic::config_space(nic.model());
        let h = self.devices.add_pci(&mut self.core, at, config, |f| nic::Card::new(nic, f));
        self.remap();
        h
    }

    /// Solders a network chip to the board, with no cable in it. It takes
    /// the first place for network cards.
    pub(crate) fn add_onboard_lan(&mut self, at: Bdf, model: nic::Model, mac: [u8; 6]) {
        self.lan = Some(self.add_nic(at, nic::Nic::new(model, mac, Box::new(net::Unplugged))));
    }

    /// Register and frame counts of each network card.
    pub fn nic_stats(&self) -> Vec<net::Stats> {
        self.parts.nics.iter().map(|&h| self.devices.get(h).nic.stats()).collect()
    }

    /// Cables each network card to another backend, dropping its old one first.
    pub fn replace_nic_backends(&mut self, mut start: impl FnMut(usize) -> Option<Box<dyn net::Backend>>) {
        for (k, &h) in self.parts.nics.iter().enumerate() {
            let nic = &mut self.devices.get_mut(h).nic;
            nic.set_backend(Box::new(net::Unplugged));
            if let Some(b) = start(k) {
                nic.set_backend(b);
            }
        }
    }

    /// Host address and size of guest RAM, which starts at guest physical 0.
    pub fn ram_region(&mut self) -> (*mut u8, usize) {
        (self.core.mem.ram.as_mut_ptr(), self.core.mem.ram.len())
    }

    /// Whether RAM goes on through 0xA0000 to 0xFFFFF.
    pub fn flat_ram(&self) -> bool {
        self.core.flat_ram
    }

    pub fn ram(&self) -> &[u8] {
        &self.core.mem.ram
    }

    pub fn ram_mut(&mut self) -> &mut [u8] {
        &mut self.core.mem.ram
    }

    /// The ACPI PM timer as translated code computes it: its I/O port,
    /// and `mul`, `add` and `mask` such that the count is
    /// `umulh(host ticks, mul) + add & mask`.
    pub fn pm_timer(&self) -> Option<(u16, u64, u64, u32)> {
        let port = self.devices.at(self.parts.pm).pm_timer_port(&self.core.pci)?;
        let (mul, add) = self.core.clock.pm_timer_formula();
        Some((port, mul, add, self.core.clock.pm_timer_mask))
    }

    /// How often `tick` has to run for the system timer's interrupts to keep up,
    /// or 0 if it does not matter.
    pub fn timer_period_ns(&self) -> u64 {
        if self.core.irq.timers_replaced { 0 } else { self.devices.get(self.parts.timer).period_ns() }
    }

    pub fn now_ns(&self) -> u64 {
        self.core.now_ns()
    }

    /// Advances timers and raises their interrupts.
    pub fn tick(&mut self) {
        let now = self.now_ns();
        self.devices.tick(now, &mut self.core);
        self.core.irq.poll_timers(now);
        self.sync_pci_irqs();
    }

    /// Advances the timers in the CPUs' local APICs. The first CPU does this in `tick`.
    pub fn tick_cpu(&mut self) {
        let now = self.now_ns();
        self.core.irq.poll_timers(now);
    }

    /// Has `f` called with the number of each `watch_code_page` page before it
    /// is written, instead of keeping it for `take_written_code_pages`.
    pub fn on_code_written(&mut self, f: Box<dyn Fn(u32) + Send>) {
        self.core.mem.watch.on_written = Some(f);
    }

    /// Nanoseconds until a timer will next need the attention of the CPU
    /// being served. The first one also looks after the devices.
    pub fn next_event_ns(&self) -> u64 {
        let now = self.now_ns();
        let irq = &self.core.irq;
        let apics = irq.lapic().and_then(|l| l.next_event_ns(now)).into_iter().chain(irq.ioapic.next_event_ns(now));
        if irq.cpu != 0 {
            return apics.min().unwrap_or(u64::MAX);
        }
        let devices = self.devices.iter().filter_map(|d| d.next_event_ns(now, &self.core));
        devices.chain(apics).fold(MAX_WAIT_NS, u64::min)
    }

    /// Whether the guest has asked for a reset, which the caller then does.
    pub fn reset_requested(&self) -> bool {
        self.core.reset_requested
    }

    /// Whether the guest has asked to enter the soft-off state.
    pub fn power_off_requested(&self) -> bool {
        self.core.power_off_requested
    }

    /// Presses the power button.
    pub fn power_button(&mut self) {
        let core = &mut self.core;
        self.devices.for_each(|d| d.power_button(core));
        self.sync_changed_irqs();
    }

    /// Updates the battery and AC adapter, raising a GPE if the guest should
    /// look again. Boards without a battery ignore it.
    pub fn set_power(&mut self, power: battery::Power) {
        if let Some(b) = self.parts.battery
            && self.devices.get_mut(b.device).set(power)
        {
            self.devices.get_mut(b.pm).raise_gpe(pm::GPE_BATTERY, &mut self.core);
            self.sync_changed_irqs();
        }
    }

    pub fn power(&self) -> battery::Power {
        self.parts.battery.map(|b| self.devices.get(b.device).power()).unwrap_or_default()
    }

    /// The CPU halted with interrupts off, which only a reset ends. Returns
    /// whether the caller has to reset the CPUs alone.
    pub fn halted_for_good(&mut self) -> bool {
        if self.core.cpu_reset_armed {
            self.core.reset_cpus();
            return true;
        }
        if self.parts.watchdog {
            eprintln!("watchdog: the CPU halted with interrupts off; resetting the board");
            self.core.reset_requested = true;
        }
        false
    }

    pub fn post_code(&self) -> u8 {
        self.core.post_code
    }

    /// Timer interrupts not yet delivered; it grows when the guest falls behind.
    pub fn timer_backlog(&self) -> u32 {
        self.devices.get(self.parts.timer).backlog()
    }

    /// Drives ISA interrupt line `irq`.
    pub fn set_irq(&mut self, irq: u8, level: bool) {
        self.core.irq.set_irq(irq, level);
    }

    /// Serves CPU `n` from now on: its local APIC, its interrupts and its SMRAM.
    pub fn select_cpu(&mut self, n: usize) {
        self.core.irq.cpu = n;
    }

    /// The CPUs besides the one being served that have to look at the board
    /// again, a bit for each, since the last call.
    pub fn take_wakes(&mut self) -> u32 {
        self.spread_smi();
        let irq = &mut self.core.irq;
        std::mem::take(&mut irq.wake) & !(1 << irq.cpu)
    }

    /// Notes whether the CPU being served runs code.
    pub fn set_busy(&mut self, busy: bool) {
        let irq = &mut self.core.irq;
        let busy = busy || irq.starting(1 << irq.cpu);
        irq.busy = irq.busy & !(1 << irq.cpu) | (busy as u32) << irq.cpu;
    }

    /// When an access to `port` that software uses as a delay ends, if other CPUs are busy.
    pub fn delay_until(&self, port: u16) -> Option<u64> {
        let irq = &self.core.irq;
        let others = irq.busy & !(1 << irq.cpu) != 0;
        others.then(|| self.devices.get(self.parts.timer).delay_until(port, self.core.now_ns())).flatten()
    }

    /// Whether another CPU was told to start and has not yet.
    pub fn others_starting(&self) -> bool {
        self.core.irq.starting(!(1 << self.core.irq.cpu))
    }

    fn spread_smi(&mut self) {
        if std::mem::take(&mut self.core.smi) {
            self.core.irq.raise_smi(self.core.smi_cpus);
        }
    }

    /// Takes what others asked of the CPU being served.
    pub fn take_signals(&mut self) -> Signals {
        let n = self.core.irq.cpu;
        self.core.irq.signals.get_mut(n).map(std::mem::take).unwrap_or_default()
    }

    /// Resets the machine, for a CPU that cannot do it itself.
    pub fn request_reset(&mut self) {
        self.core.reset_requested = true;
        self.core.irq.wake |= 1;
    }

    pub fn pic(&self) -> &pic::Pic {
        &self.core.irq.pic
    }

    pub fn lapic(&self) -> Option<&apic::LocalApic> {
        self.core.irq.lapic()
    }

    /// Guest accesses to the AGP aperture that the board translated itself.
    pub fn aperture_accesses(&self) -> u64 {
        self.core.aperture_accesses
    }

    /// Every disk channel that waits for the guest or for a transfer.
    pub fn describe_disks(&self) -> String {
        let controllers = self.parts.drives.controllers.iter().enumerate();
        controllers.map(|(i, &c)| (i, self.devices.get(c).ide.describe())).filter(|(_, s)| !s.is_empty()).map(|(i, s)| format!(" ide{i}{s}")).collect()
    }

    /// The disks' data port accesses and DMA bytes.
    pub fn disk_transfer_counts(&self) -> (u64, u64) {
        let counts = self.parts.drives.controllers.iter().map(|&c| self.devices.get(c).ide.transfer_counts());
        counts.fold((0, 0), |sum, n| (sum.0 + n.0, sum.1 + n.1))
    }

    /// Starts the guest's clock at `local_seconds`, as `rtc::parse_date` counts them.
    pub fn set_rtc_base(&mut self, local_seconds: i64) {
        self.devices.get_mut(self.parts.rtc).set_base(local_seconds);
    }

    pub fn plug_speaker(&mut self, speaker: sound::speaker::Speaker) {
        self.devices.get_mut(self.parts.timer).plug_speaker(speaker);
    }

    /// Connects COM1 to `out`.
    pub fn set_serial_output(&mut self, out: Box<dyn Write + Send>) {
        if let Some(first) = self.devices.get_mut(self.parts.serial).0.first_mut() {
            first.set_output(out);
        }
    }

    /// Adds the next of COM2 to COM4. Call it before the guest starts.
    pub fn add_serial_port(&mut self, out: Box<dyn Write + Send>) -> Result<(), String> {
        let ports = &mut self.devices.get_mut(self.parts.serial).0;
        self.serial_used += 1;
        if let Some(built_in) = ports.get_mut(self.serial_used - 1) {
            built_in.set_output(out);
            return Ok(());
        }
        if self.model.vendor_bios() || ports.len() == uart::PORTS.len() {
            return Err(format!("the {} has {} serial ports", self.model.spec().name, ports.len()));
        }
        ports.push(Uart::new(out));
        let count = ports.len() as u8;
        self.change_layout(|l| l.serial_ports = count);
        self.remap();
        Ok(())
    }

    /// Feeds bytes to the guest through COM`port + 1`.
    pub fn serial_input(&mut self, port: usize, bytes: &[u8]) {
        self.devices.get_mut(self.parts.serial).input(port, bytes, &mut self.core);
    }

    /// Presses or releases a key: on the USB keyboard while the guest polls
    /// it or the board has no other, otherwise on the PS/2 keyboard.
    pub fn key(&mut self, code: u16, pressed: bool) {
        if self.devices.get_mut(self.parts.usb).key(code, pressed, self.parts.keyboard.is_none()) {
            return;
        }
        if let Some(h) = self.parts.keyboard {
            let kbc = self.devices.get_mut(h);
            kbc.key(code, pressed);
            kbc.drive_lines(&mut self.core);
        }
    }

    /// PS/2 mouse motion (positive `dy` is up), wheel detents (positive is
    /// away from the user) and buttons.
    pub fn mouse_motion(&mut self, dx: i32, dy: i32, wheel: i32, buttons: u8) {
        if let Some(h) = self.parts.keyboard {
            let kbc = self.devices.get_mut(h);
            kbc.mouse_motion(dx, dy, wheel, buttons);
            kbc.drive_lines(&mut self.core);
        }
    }

    /// Moves the USB tablet to (`x`, `y`), each 0..=`usb::MAX_COORD`.
    pub fn tablet(&mut self, x: u16, y: u16, buttons: u8, wheel: i32) {
        let [x, y] = if self.core.mac_os_x { [x, y].map(inside_apples_bounds) } else { [x, y] };
        self.devices.get_mut(self.parts.usb).tablet(x, y, buttons, wheel);
    }

    /// Whether the guest has a driver polling the USB tablet.
    pub fn tablet_in_use(&self) -> bool {
        self.devices.get(self.parts.usb).tablet_in_use()
    }

    /// Draws what the monitor shows into `out` as 0x00RRGGBB pixels.
    pub fn render(&mut self, out: &mut Vec<u32>) -> Option<(u32, u32)> {
        if let Some(h) = self.voodoo
            && let Some(size) = self.devices.get(h).render(out)
        {
            return Some(size);
        }
        self.devices.get_mut(self.parts.display).render(out)
    }

    /// The picture for the display's regular refresh, if it may have changed
    /// and the display can provide it without the guest waiting for the GPU.
    pub fn render_live(&mut self, out: &mut Vec<u32>) -> Option<(u32, u32)> {
        if let Some(h) = self.voodoo {
            match self.monitor.follow(&self.devices.get(h).chip, out) {
                voodoo::View::MainCard => {}
                voodoo::View::BackToMainCard => return self.render(out),
                voodoo::View::Voodoo(picture) => return picture,
            }
        }
        self.devices.get_mut(self.parts.display).render_live(out)
    }

    /// The display's linear framebuffer: its guest physical base, host memory
    /// and size, while the guest has it decoded. While the Voodoo 2 has the
    /// monitor, it is the memory of that card's command FIFO.
    pub fn framebuffer(&mut self) -> Option<(u32, *mut u8, usize)> {
        if let Some(card) = self.voodoo.map(|h| self.devices.get(h)).filter(|c| c.chip.showing())
            && let Some(window) = card.fifo_window(&self.core.pci)
        {
            return Some(window);
        }
        self.devices.get_mut(self.parts.display).framebuffer(&self.core.pci)
    }

    /// The VRAM behind 0xA0000..0xB0000 while a display with a plain bank there gets every access.
    /// Only for a single CPU: another one would go on using the bank it had.
    pub fn vga_window(&mut self) -> Option<*mut u8> {
        let window = self.devices.get_mut(self.parts.display).vga_window();
        self.core.vga_bank = window.map(|(at, _)| at);
        let usable = self.core.irq.lapics.len() <= 1 && self.core.display_has_legacy_memory();
        window.filter(|_| usable).map(|(_, host)| host)
    }

    /// What an access to the display's registers at `addr` would wait for, if it would.
    pub fn card_wait(&self, addr: u32, write: bool) -> Option<crate::display::CardWait> {
        self.devices.get(self.parts.display).wait_at(addr, write, &self.core.pci)
    }

    /// Notes that the guest wrote the framebuffer through a direct mapping.
    pub fn framebuffer_written(&mut self) {
        self.devices.get_mut(self.parts.display).mark_changed();
    }

    /// The display's own VRAM, which a snapshot stores beside the device state.
    pub fn vram_mut(&mut self) -> Option<&mut [u8]> {
        self.devices.get_mut(self.parts.display).vram_mut()
    }

    /// For each 16 KiB chunk of 0xC0000..0x100000: `Some(writable)` when
    /// all reads go to RAM (a shadowed ROM), `None` otherwise.
    pub fn shadowed_rom(&self) -> [Option<bool>; 16] {
        self.core.shadowed_rom()
    }

    /// The address space that repeats the ROM up to 4 GiB, and the ROM's bytes, if translated code may read them directly.
    pub fn readable_rom(&mut self) -> Option<(u32, &mut [u8])> {
        let base = self.core.rom_base();
        self.core.rom_view.as_mut().map(|v| (base, &mut v.bytes[..]))
    }

    /// The RAM that only system management mode reaches, which translated code must not see.
    pub fn hidden_ram(&self) -> std::ops::Range<u32> {
        self.core.hidden_ram()
    }

    fn finish_ide(&mut self) {
        for &c in &self.parts.drives.controllers {
            self.devices.get_mut(c).finish(&mut self.core);
        }
    }

    /// Puts an ISO image in the CD-ROM drive before the machine starts. The
    /// guest sees a disc that was there at power-on, not a medium change: the
    /// ABIT BP6 BIOS doesn't boot from a drive that says it is empty first.
    pub fn attach_cdrom(&mut self, path: &str) -> std::io::Result<()> {
        self.change_cdrom(Some(path))?;
        if let Some(at) = self.parts.drives.cdrom {
            self.devices.get_mut(at.ide).ide.reset();
        }
        Ok(())
    }

    /// Puts the ISO at `path` in the CD-ROM drive, or empties it with `None`.
    /// The guest sees a medium change, as if someone swapped the disc, even
    /// if it had locked the tray.
    pub fn change_cdrom(&mut self, path: Option<&str>) -> std::io::Result<()> {
        let Some(at) = self.parts.drives.cdrom else {
            return if path.is_none() { Ok(()) } else { Err(std::io::Error::other("the machine has no CD-ROM drive")) };
        };
        let mut medium = match path {
            Some(p) => Some(Box::new(ide::FileBackend::open(p, true)?) as Box<dyn ide::BlockBackend>),
            None => None,
        };
        self.finish_ide();
        if self.model == BoardModel::Xbox {
            let (security, problem) = match path.map(|p| ide::xbox::Security::beside(p.as_ref())) {
                Some(Ok(security)) => (security, None),
                Some(Err(e)) => (None, Some(e)),
                None => (None, None),
            };
            let disc = match &mut medium {
                Some(m) => ide::xbox::Disc::new(m.as_mut(), security)?,
                None => None,
            };
            let stock = self.model.spec().roms.iter().any(|r| r.sha256 == self.rom_sha256);
            self.disc_problem = disc.as_ref().filter(|d| !d.has_security()).and_then(|d| {
                let who = match (d.is_burned(), stock) {
                    (true, false) => return None,
                    (true, true) => "only a modified BIOS starts",
                    (false, _) => "no BIOS starts",
                };
                Some(problem.unwrap_or_else(|| format!("{who} this disc without its security sector: put SS.bin from the disc's dump next to the image")))
            });
            self.devices.get_mut(at.ide).ide.attach_xbox_drive(at.channel, at.slot, medium, disc);
        } else {
            self.devices.get_mut(at.ide).ide.attach_cdrom(at.channel, at.slot, medium);
        }
        self.cdrom = path.map(str::to_string);
        self.devices.at_mut(self.parts.pm).disc_changed(path.is_some(), &mut self.core);
        Ok(())
    }

    /// Why the guest will not take the disc in the drive, as far as that can be told.
    pub fn disc_problem(&self) -> Option<&str> {
        self.disc_problem.as_deref()
    }

    /// The ISO in the CD-ROM drive, if any.
    pub fn cdrom(&self) -> Option<&str> {
        self.cdrom.as_deref()
    }

    /// Connects floppy drive `n` (0 is A:, 1 is B:), of a kind that reads
    /// `image` or a 1.44 MB drive without one, and inserts `image`.
    pub fn add_floppy_drive(&mut self, n: usize, image: Option<&str>) -> std::io::Result<()> {
        let floppies = self.parts.floppies.ok_or_else(no_floppy_drive)?;
        self.devices.get_mut(floppies).fdc.add_drive(n);
        self.change_floppy(n, image)?;
        let size = image.map(|p| std::fs::metadata(p).map(|m| m.len())).transpose()?;
        if self.seabios.is_some() {
            seabios::describe_floppy(self.devices.get_mut(self.parts.rtc), n, size.and_then(Geometry::for_size));
        }
        Ok(())
    }

    /// Puts the floppy image at `path` in drive `n`, or takes the disk out
    /// with `None`. An image the user cannot write is write-protected.
    pub fn change_floppy(&mut self, n: usize, path: Option<&str>) -> std::io::Result<()> {
        let floppies = self.devices.get_mut(self.parts.floppies.ok_or_else(no_floppy_drive)?);
        if !floppies.fdc.has_drive(n) {
            return Err(no_floppy_drive());
        }
        let image = match path {
            Some(p) => Some(match ide::FileBackend::open(p, false) {
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => ide::FileBackend::open(p, true)?,
                other => other?,
            }),
            None => None,
        };
        floppies.fdc.insert(n, image.map(|i| Box::new(i) as Box<dyn ide::BlockBackend>))?;
        floppies.images[n] = path.map(str::to_string);
        Ok(())
    }

    /// The image in floppy drive `n`, if any.
    pub fn floppy(&self, n: usize) -> Option<&str> {
        self.devices.get(self.parts.floppies?).images[n].as_deref()
    }

    pub fn has_floppy_drive(&self, n: usize) -> bool {
        self.parts.floppies.is_some_and(|f| self.devices.get(f).fdc.has_drive(n))
    }

    /// Makes SeaBIOS try `order` first, in that order, then the drives left out.
    /// False on boards whose own BIOS keeps the boot order in its setup.
    pub fn set_boot_order(&mut self, order: &[BootDevice]) -> bool {
        self.seabios.as_ref().map(|s| s.set_boot_order(&mut self.devices, order)).is_some()
    }

    /// Has SeaBIOS offer its boot menu (Esc or F12) for `wait_ms` before booting.
    /// False on boards with their own BIOS.
    pub fn enable_boot_menu(&mut self, wait_ms: u16) -> bool {
        self.seabios.as_ref().map(|s| s.enable_boot_menu(&mut self.devices, wait_ms)).is_some()
    }

    /// Attaches a raw or VHD disk image as the first hard disk.
    pub fn attach_disk(&mut self, path: &str) -> std::io::Result<()> {
        self.attach_disk_at(path, 0)
    }

    /// Attaches a raw or VHD disk image as hard disk `n`, counted from 0: the primary
    /// master or slave, or the first or second Serial ATA disk.
    pub fn attach_disk_at(&mut self, path: &str, n: usize) -> std::io::Result<()> {
        let mut b = ide::open_disk(path, false)?;
        let mut mbr = [0u8; 512];
        let len = b.len();
        if len >= 512 {
            b.read_at(0, &mut mbr)?;
        }
        if self.seabios.is_some() {
            seabios::describe_disk(self.devices.get_mut(self.parts.rtc), n, &mbr, len);
        }
        self.finish_ide();
        let at = self.parts.drives.disks[n];
        let ide = &mut self.devices.get_mut(at.ide).ide;
        ide.attach_disk(at.channel, at.slot, b);
        if self.model.spec().console() {
            ide.lock_disk(at.channel, at.slot);
        }
        Ok(())
    }

    /// Takes out the hard disk, for a snapshot that had none.
    pub fn remove_disk(&mut self) {
        let at = self.parts.drives.disks[0];
        self.devices.get_mut(at.ide).ide.detach(at.channel, at.slot);
    }

    /// Writes buffered disk data to the image files.
    pub fn flush_disks(&mut self) -> std::io::Result<()> {
        self.finish_ide();
        for &c in &self.parts.drives.controllers {
            self.devices.get_mut(c).ide.flush()?;
        }
        self.parts.floppies.map_or(Ok(()), |f| self.devices.get_mut(f).fdc.flush())
    }

    pub fn reset(&mut self) {
        let core = &mut self.core;
        core.reset();
        self.devices.for_each(|d| d.reset(core));
        self.remap();
    }

    fn read_port(&mut self, port: u16, size: u8) -> u32 {
        if let Some(c) = self.map.port(port)
            && let Some(v) = self.devices.at_mut(c.dev as usize).io_read(Self::port_access(c, port, size), &mut self.core)
        {
            return v;
        }
        match port {
            CONFIG_ADDRESS if size == 4 => return self.core.pci.addr,
            CONFIG_DATA..=0xcff => return self.config_read(port, size),
            _ => {}
        }
        bytes_le(size, |i| {
            let port = port.wrapping_add(i as u16);
            match self.map.port(port) {
                Some(c) => self.devices.at_mut(c.dev as usize).io_read8(Self::port_access(c, port, 1), &mut self.core),
                None => {
                    trace_unclaimed("read", port, 0xff);
                    0xff
                }
            }
        })
    }

    fn write_port(&mut self, port: u16, size: u8, value: u32) {
        if let Some(c) = self.map.port(port)
            && self.devices.at_mut(c.dev as usize).io_write(Self::port_access(c, port, size), value, &mut self.core)
        {
            return self.sync_changed_irqs();
        }
        match port {
            CONFIG_ADDRESS if size == 4 => {
                self.core.pci.addr = value;
                return;
            }
            CONFIG_DATA..=0xcff => return self.config_write(port, size, value),
            _ => {}
        }
        for i in 0..size as u16 {
            let (port, v) = (port.wrapping_add(i), (value >> (8 * i)) as u8);
            if port == RESET_CONTROL && v & 4 != 0 {
                self.core.reset_requested = true;
            } else if let Some(c) = self.map.port(port) {
                self.devices.at_mut(c.dev as usize).io_write8(Self::port_access(c, port, 1), v, &mut self.core);
            } else {
                trace_unclaimed("write", port, v);
            }
        }
        self.sync_changed_irqs();
    }

    fn read_slow(&mut self, addr: u32) -> u8 {
        let core = &mut self.core;
        let addr = core.mask_a20(addr);
        if core.in_legacy_hole(addr) {
            if addr < 0xc_0000 {
                if core.smram_at(addr).read_ram {
                    return core.mem.ram[addr as usize];
                }
                return self.devices.get_mut(self.parts.display).with_vga(|v| v.mem_read8(addr));
            }
            return if core.shadow_at(addr).read_ram { core.mem.ram[addr as usize] } else { core.legacy_rom_byte(addr) };
        }
        if core.hides(addr) {
            return 0xff;
        }
        if let Some(at) = core.ram_offset(addr) {
            return core.mem.ram[at];
        }
        if addr >= core.rom_base() {
            return core.rom_byte((addr - core.rom_base()) as usize);
        }
        self.mmio_read(addr, 1) as u8
    }

    fn write_slow(&mut self, addr: u32, v: u8) {
        let core = &mut self.core;
        let addr = core.mask_a20(addr);
        core.mem.watch.note_write(addr);
        if core.in_legacy_hole(addr) {
            if addr < 0xc_0000 {
                if core.smram_at(addr).write_ram {
                    core.mem.ram[addr as usize] = v;
                } else {
                    self.devices.get_mut(self.parts.display).with_vga(|vga| vga.mem_write8(addr, v));
                }
            } else if core.shadow_at(addr).write_ram {
                core.mem.ram[addr as usize] = v;
            } else if addr >= 0xe_0000 {
                core.rom_write(core.rom_base() + (core.rom.len() as u32 - 0x2_0000 + (addr - 0xe_0000)), v);
            }
            return;
        }
        if addr >= core.rom_base() {
            return core.rom_write(addr, v);
        }
        if core.hides(addr) {
            return;
        }
        match core.ram_offset(addr) {
            Some(at) => core.mem.ram[at] = v,
            None => self.mmio_write(addr, 1, v as u32),
        }
    }

    /// Reads `size` bytes (1, 2 or 4) above RAM.
    fn mmio_read(&mut self, addr: u32, size: u8) -> u32 {
        let core = &mut self.core;
        if let Some(phys) = core.gart(addr) {
            core.aperture_accesses += 1;
            return bytes_le(size, |i| core.mem.ram.get(phys as usize + i).copied().unwrap_or(0xff));
        }
        let clock = &core.clock;
        if let Some(v) = core.irq.read(addr & !3, || clock.now_ns()) {
            return (v >> (8 * (addr & 3))) & floating(size);
        }
        if let Some((f, off)) = core.pci.mapped(addr) {
            return self.function_read(f, off, size);
        }
        match self.map.mem(addr) {
            Some(c) => self.devices.at_mut(c.dev as usize).mmio_read(Mmio { off: addr - c.base, region: c.region, size }, core),
            None => floating(size),
        }
    }

    fn mmio_write(&mut self, addr: u32, size: u8, v: u32) {
        let core = &mut self.core;
        if let Some(phys) = core.gart(addr) {
            core.aperture_accesses += 1;
            for i in 0..size as u32 {
                let a = phys + i;
                if let Some(b) = core.mem.ram.get_mut(a as usize) {
                    core.mem.watch.note_write(a);
                    *b = (v >> (8 * i)) as u8;
                }
            }
            return;
        }
        if self.apic_write(addr, v, size) {
            return;
        }
        if let Some((f, off)) = self.core.pci.mapped(addr) {
            return self.function_write(f, off, size, v);
        }
        if let Some(c) = self.map.mem(addr) {
            self.devices.at_mut(c.dev as usize).mmio_write(Mmio { off: addr - c.base, region: c.region, size }, v, &mut self.core);
            self.sync_changed_irqs();
        }
    }

    fn apic_write(&mut self, addr: u32, v: u32, size: u8) -> bool {
        let clock = &self.core.clock;
        self.core.irq.write(addr, v, size, || clock.now_ns())
    }

    fn config_write(&mut self, port: u16, size: u8, v: u32) {
        let off = (self.core.pci.addr & 0xfc) as usize + (port - CONFIG_DATA) as usize;
        self.function_write(self.core.pci.selected(), off, size, v);
    }

    fn function_write(&mut self, f: Option<usize>, off: usize, size: u8, v: u32) {
        trace_config("write", &self.core.pci, f, off, size, v);
        if let Some(f) = f {
            self.core.pci.write_config(f, off, size as usize, v);
            if let Some(dev) = self.core.pci.owner(f) {
                self.devices.at_mut(dev).config_written(&mut self.core);
            }
            self.remap();
        }
        self.sync_pci_irqs();
    }

    fn config_read(&self, port: u16, size: u8) -> u32 {
        let off = (self.core.pci.addr & 0xfc) as usize + (port - CONFIG_DATA) as usize;
        self.function_read(self.core.pci.selected(), off, size)
    }

    fn function_read(&self, f: Option<usize>, off: usize, size: u8) -> u32 {
        let v = f.map_or(floating(size), |f| self.core.pci.read_config(f, off, size as usize));
        trace_config("read", &self.core.pci, f, off, size, v);
        v
    }

    fn port_access(c: Claim, port: u16, size: u8) -> Io {
        Io { port, off: port - c.base as u16, region: c.region, size }
    }
}

impl Bus for Board {
    #[inline]
    fn read8(&mut self, addr: u32) -> u8 {
        if self.core.plain_ram(addr, 1) {
            return self.core.mem.ram[addr as usize];
        }
        self.read_slow(addr)
    }

    #[inline]
    fn write8(&mut self, addr: u32, value: u8) {
        if self.core.plain_ram(addr, 1) {
            self.core.mem.watch.note_write(addr);
            self.core.mem.ram[addr as usize] = value;
            return;
        }
        self.write_slow(addr, value)
    }

    #[inline]
    fn code_bytes(&mut self, addr: u32) -> Option<u128> {
        let a = addr as usize;
        self.core.plain_ram(addr, 16).then(|| u128::from_le_bytes(self.core.mem.ram[a..a + 16].try_into().unwrap()))
    }

    #[inline]
    fn read16(&mut self, addr: u32) -> u16 {
        if self.core.plain_ram(addr, 2) {
            let a = addr as usize;
            return u16::from_le_bytes([self.core.mem.ram[a], self.core.mem.ram[a + 1]]);
        }
        if self.core.is_mmio(addr) {
            return self.mmio_read(addr, 2) as u16;
        }
        u16::from_le_bytes([self.read_slow(addr), self.read_slow(addr.wrapping_add(1))])
    }

    #[inline]
    fn read32(&mut self, addr: u32) -> u32 {
        if self.core.plain_ram(addr, 4) {
            let a = addr as usize;
            return u32::from_le_bytes(self.core.mem.ram[a..a + 4].try_into().unwrap());
        }
        let clock = &self.core.clock;
        if addr & 3 == 0
            && let Some(v) = self.core.irq.read(addr, || clock.now_ns())
        {
            return v;
        }
        if self.core.is_mmio(addr) {
            return self.mmio_read(addr, 4);
        }
        let b = [0, 1, 2, 3].map(|i| self.read_slow(addr.wrapping_add(i)));
        u32::from_le_bytes(b)
    }

    #[inline]
    fn write16(&mut self, addr: u32, value: u16) {
        if self.core.plain_ram(addr, 2) {
            let mem = &mut self.core.mem;
            mem.watch.note_write(addr);
            mem.watch.note_write(addr + 1);
            let a = addr as usize;
            mem.ram[a..a + 2].copy_from_slice(&value.to_le_bytes());
            return;
        }
        if self.core.is_mmio(addr) {
            return self.mmio_write(addr, 2, value as u32);
        }
        for (i, b) in value.to_le_bytes().into_iter().enumerate() {
            self.write_slow(addr.wrapping_add(i as u32), b);
        }
    }

    #[inline]
    fn write32(&mut self, addr: u32, value: u32) {
        if self.core.plain_ram(addr, 4) {
            let mem = &mut self.core.mem;
            mem.watch.note_write(addr);
            mem.watch.note_write(addr + 3);
            let a = addr as usize;
            mem.ram[a..a + 4].copy_from_slice(&value.to_le_bytes());
            return;
        }
        if self.apic_write(addr, value, 4) {
            return;
        }
        if self.core.is_mmio(addr) {
            return self.mmio_write(addr, 4, value);
        }
        for (i, b) in value.to_le_bytes().into_iter().enumerate() {
            self.write_slow(addr.wrapping_add(i as u32), b);
        }
    }

    fn port_data(&mut self, port: u16, size: u8, out: &mut [u8]) -> usize {
        self.map.port(port).map_or(0, |c| self.devices.at(c.dev as usize).port_data(Self::port_access(c, port, size), out))
    }

    fn port_data_taken(&mut self, port: u16, size: u8, bytes: usize) {
        if let Some(c) = self.map.port(port) {
            self.devices.at_mut(c.dev as usize).port_data_taken(Self::port_access(c, port, size), bytes);
        }
    }

    fn io_read(&mut self, port: u16, size: u8) -> u32 {
        let v = self.read_port(port, size);
        if traces_smm_ports() && self.core.in_smm() {
            eprintln!("smm: read {port:04x}.{size} {v:x}");
        }
        v
    }

    fn io_write(&mut self, port: u16, size: u8, value: u32) {
        if traces_smm_ports() && self.core.in_smm() {
            eprintln!("smm: write {port:04x}.{size} {value:x}");
        }
        self.write_port(port, size, value);
    }
    fn intr(&mut self) -> bool {
        self.core.irq.intr()
    }

    fn inta(&mut self) -> u8 {
        self.core.irq.inta()
    }

    fn rdmsr(&mut self, msr: u32) -> Option<u64> {
        self.core.irq.lapic().filter(|_| msr == apic::msr::APIC_BASE).map(|l| l.msr())
    }

    fn wrmsr(&mut self, msr: u32, value: u64) -> bool {
        match self.core.irq.lapic_mut() {
            Some(l) if msr == apic::msr::APIC_BASE => {
                l.set_msr(value);
                true
            }
            _ => false,
        }
    }

    fn time_passed(&mut self) {
        if self.core.irq.cpu == 0 { self.tick() } else { self.tick_cpu() }
    }

    fn smi_due(&self) -> bool {
        let core = &self.core;
        let pending = core.irq.smi | if core.smi { core.smi_cpus } else { 0 };
        pending >> core.irq.cpu & 1 != 0
    }

    fn take_smi(&mut self) -> bool {
        self.spread_smi();
        self.core.irq.take_smi()
    }

    fn set_smm(&mut self, smm: bool) {
        self.core.set_smm(smm);
    }

    fn apic_present(&self) -> bool {
        self.lapic().is_some_and(|l| l.hw_enabled())
    }

    fn apic_page(&self) -> Option<u32> {
        self.lapic().filter(|l| l.hw_enabled()).map(|l| l.base())
    }

    fn apic_tpr(&self) -> u8 {
        self.lapic().map_or(0, |l| l.tpr())
    }

    fn set_apic_tpr(&mut self, tpr: u8) {
        if let Some(l) = self.core.irq.lapic_mut() {
            l.set_tpr(tpr);
        }
    }

    fn tpr_threshold(&self) -> u8 {
        self.lapic().map_or(0, |l| l.tpr_threshold())
    }

    fn apic_image(&self, image: &mut ApicImage) {
        if let Some(l) = self.lapic() {
            l.image(image);
        }
    }

    fn apic_eoi(&mut self) {
        let now = self.now_ns();
        if let Some(base) = self.apic_page() {
            self.core.irq.write(base + apic::reg::EOI, 0, 4, || now);
        }
    }

    fn apic_timer(&mut self, count: u32, at: u64) {
        let (numer, denom) = x86::cpu::host_timebase();
        let ago = x86::cpu::host_ticks().saturating_sub(at) * numer as u64 / denom as u64;
        let then = self.now_ns().saturating_sub(ago);
        if let Some(base) = self.apic_page() {
            self.core.irq.write(base + apic::reg::TIMER_INITIAL, count, 4, || then);
        }
    }

    fn watch_code_page(&mut self, addr: u32) {
        self.core.mem.watch.watch(addr);
    }

    fn take_written_code_pages(&mut self) -> Vec<u32> {
        std::mem::take(&mut self.core.mem.watch.written)
    }

    fn aperture_page(&mut self, addr: u32) -> Option<u32> {
        self.core.lasting_page(addr & !0xfff)
    }

    fn aperture_epoch(&self) -> u64 {
        self.core.gtlb_epoch
    }

    fn set_legacy_memory(&mut self, m: LegacyMemory) {
        self.core.set_legacy_memory(m);
    }

    fn remapped(&self) -> bool {
        self.core.remapped()
    }

    fn take_remapped(&mut self) -> bool {
        self.core.take_remapped()
    }

    fn ram_in_place(&self) -> bool {
        self.core.ranks.is_none()
    }

    fn a20(&self) -> bool {
        self.core.a20.enabled()
    }

    fn replace32(&mut self, addr: u32, old: u32, new: u32) -> bool {
        if addr & 3 == 0 && self.core.plain_ram(addr, 4) {
            self.core.mem.watch.note_write(addr);
            return self.core.mem.ram.replace32(addr as usize, old, new);
        }
        self.write32(addr, new);
        true
    }
}
