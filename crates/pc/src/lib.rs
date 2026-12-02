//! An i440FX + PIIX3 PC: memory map, chipset registers and legacy devices.

pub mod acpi;
pub mod apic;
mod audio;
pub mod battery;
pub mod dma;
pub mod fdc;
pub mod fw_cfg;
pub mod hpet;
pub mod i8042;
pub mod ioapic;
pub mod nic;
pub mod pci;
pub mod pic;
pub mod pit;
pub mod pm;
pub mod ram;
pub mod rtc;
pub mod smc;
mod state;
pub mod uart;

pub use state::Machine;

use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use pci::{Bdf, ConfigSpace, PAM0};
use x86::bus::Bus;

pub struct Config {
    pub ram_bytes: u32,
    pub bios: Vec<u8>,
    pub vgabios: Option<Vec<u8>>,
    /// Adds a local APIC and an I/O APIC.
    pub apic: bool,
    pub chipset: Chipset,
    pub ide: IdeModel,
    pub gpu: Gpu,
    pub power: battery::Power,
    /// Adds an HPET at 0xFED00000 with its ACPI table and device.
    pub hpet: bool,
    /// Adds an Apple SMC that hands out this OSK.
    pub smc_osk: Option<[u8; smc::OSK_LEN]>,
    /// Plugs a USB keyboard into the second USB port.
    pub usb_keyboard: bool,
}

/// The PCI identity of the AC'97 function; drivers pick it by ID.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Ac97Model {
    /// The ICH's AC'97 function (8086:2415).
    #[default]
    Ich,
    /// The ICH2's (8086:2445), which Mac OS X's AppleAC97AudioIntelICH drives.
    Ich2,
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

/// A drive SeaBIOS may boot from.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BootDevice {
    /// Floppy drive A: (0) or B: (1).
    Floppy(u8),
    /// The primary master (0) or slave (1) hard disk.
    Disk(u8),
    Cdrom,
}

#[derive(Default)]
pub enum Gpu {
    /// QEMU's stdvga at 00:02, running `vgabios`.
    #[default]
    StdVga,
    /// An ATI Radeon 9700 Pro on the AGP bus, running the card's own ROM, with
    /// its 3D engine drawing through Metal when `metal` is set and the Mac
    /// supports it, and on the CPU otherwise.
    Radeon { rom: Vec<u8>, trace: Option<Box<dyn Write + Send>>, metal: bool },
}

pub enum Display {
    Std(Box<vga::Vga>),
    Radeon(Box<radeon::Card>),
}

impl Display {
    pub fn with_vga<R>(&mut self, f: impl FnOnce(&mut vga::Vga) -> R) -> R {
        match self {
            Display::Std(v) => f(v),
            Display::Radeon(r) => r.with_vga(f),
        }
    }
}

/// Physical pages holding translated code, and the ones written since the JIT last looked.
#[derive(Default)]
struct CodeWatch {
    bits: Vec<u64>,
    written: Vec<u32>,
}

impl CodeWatch {
    #[inline]
    fn note_write(&mut self, addr: u32) {
        let page = (addr >> 12) as usize;
        if let Some(word) = self.bits.get_mut(page >> 6) {
            let bit = 1u64 << (page & 63);
            if *word & bit != 0 {
                *word &= !bit;
                self.written.push(page as u32);
            }
        }
    }
}

pub struct Board {
    ram: ram::Ram,
    code_watch: CodeWatch,
    bios: Vec<u8>,
    a20: bool,
    pci_addr: u32,
    pci: Vec<(Bdf, ConfigSpace)>,
    /// ISA IRQs currently held high by PCI interrupt lines and the SCI.
    pci_irqs: u16,
    /// Functions, by index in `pci`, whose interrupt was raised when last looked at.
    msi_raised: u64,
    sci: bool,
    pub pic: pic::Pic,
    pub lapic: Option<apic::LocalApic>,
    pub ioapic: ioapic::IoApic,
    pub pit: pit::Pit,
    pub hpet: Option<hpet::Hpet>,
    pub smc: Option<smc::Smc>,
    fdc: fdc::Fdc,
    dma: dma::Dma,
    /// Timer interrupts owed to the guest: Windows counts them to keep time,
    /// so ticks that arrive while one is still pending are delivered later.
    irq0_backlog: u32,
    pub rtc: rtc::Rtc,
    /// COM1 and any of COM2 to COM4 that `add_serial_port` added.
    pub serial: Vec<uart::Uart>,
    pub fw_cfg: fw_cfg::FwCfg,
    pub kbc: i8042::I8042,
    pub display: Display,
    chipset: Chipset,
    pub ide: ide::Ide,
    pub uhci: usb::Uhci,
    pub pm: pm::Pm,
    /// The sound card and its index in `pci`, when the board has one.
    sound: Option<(usize, audio::Audio)>,
    /// The network cards, each with its index in `pci`.
    nics: Vec<(usize, nic::Nic)>,
    power: battery::PowerDevice,
    vgabios: Vec<u8>,
    pub debugcon: Box<dyn Write + Send>,
    start: Instant,
    /// Board time at `start`, which a restored snapshot carries on from.
    clock_base: u64,
    /// The host tick count when `start` was taken.
    start_ticks: u64,
    /// The same clock for device threads.
    shared_clock: Arc<audio::SharedClock>,
    pub reset_requested: bool,
    pub post_code: u8,
    /// The ISO in the CD-ROM drive.
    cdrom: Option<String>,
    /// The image in each floppy drive.
    floppies: [Option<String>; fdc::DRIVES],
    /// Set while the Radeon runs its command processor on a thread of its own.
    gpu_bus: Option<Arc<GpuBusState>>,
    /// Counts host bridge configuration writes, which may flush the GTLB or
    /// move the aperture: see `aperture_page`.
    gtlb_epoch: u64,
    /// Guest accesses to the aperture that the board translated itself.
    pub aperture_accesses: u64,
    acpi_layout: acpi::Layout,
    apic: bool,
}

const LEGACY_START: u32 = 0xa_0000;
const HOST: usize = 0;
const PIIX3_ISA: usize = 1;
const IDE: usize = 2;
const DISPLAY: usize = 3;
const UHCI: usize = 4;
const PM: usize = 5;
/// Only on the 440BX.
const AGP_BRIDGE: usize = 6;
const UHCI_PORTS: u16 = 32;
const KEYBOARD_PORT: usize = 1;
/// The PCI slots network cards go in, in order. The sound card has slot 4
/// and the 440BX's PIIX4 slot 7.
pub const NIC_SLOTS: [u8; 8] = [3, 5, 6, 8, 9, 10, 11, 12];
const LEGACY_END: u32 = 0x10_0000;
/// The I/O APIC input that ISA IRQ 0 drives. QEMU wires it the same way
/// (hw/intc/ioapic.c), and SeaBIOS's MP table says so with etc/irq0-override.
const IRQ0_PIN: u8 = 2;
/// I/O APIC inputs wired straight to PIRQA..PIRQD.
const PIRQ_PIN: u8 = 16;
/// SMBIOS strings by (structure type, field offset within the structure).
const SMBIOS: &[(u8, u16, &str)] = &[
    (0, 4, "pcslop"),
    (0, 5, "SeaBIOS on Hypervisor.framework"),
    (0, 8, "11/17/2026"),
    (1, 4, "pcslop"),
    (1, 5, "Slop Station 86"),
    (1, 6, "Apple Silicon Edition"),
    (1, 26, "Totally Real PC"),
    (3, 4, "pcslop"),
    (4, 7, "pcslop"),
];

impl Board {
    pub fn new(cfg: Config) -> Self {
        assert!(cfg.bios.len().is_power_of_two() && cfg.bios.len() >= 0x2_0000, "BIOS must be a power of two >= 128 KiB");
        let ram_bytes = cfg.ram_bytes;
        let piix = match cfg.chipset {
            Chipset::I440fx => 1,
            Chipset::I440bx => 7,
        };
        let host = match cfg.chipset {
            Chipset::I440fx => pci::host_bridge(),
            Chipset::I440bx => pci::i440bx_host(ram_bytes),
        };
        let start = Instant::now();
        let mut b = Board {
            ram: ram::Ram::new(ram_bytes as usize),
            code_watch: CodeWatch { bits: vec![0; (ram_bytes as usize >> 12).div_ceil(64)], written: Vec::new() },
            bios: cfg.bios,
            a20: true,
            pci_addr: 0,
            pci_irqs: 0,
            msi_raised: 0,
            sci: false,
            pci: vec![(Bdf::new(0, 0, 0), host), (Bdf::new(0, piix, 0), pci::piix3_isa()), (Bdf::new(0, piix, 1), pci::ide(cfg.ide))],
            pic: pic::Pic::default(),
            lapic: cfg.apic.then(apic::LocalApic::default),
            ioapic: ioapic::IoApic::default(),
            pit: pit::Pit::default(),
            hpet: cfg.hpet.then(hpet::Hpet::default),
            smc: cfg.smc_osk.map(smc::Smc::new),
            fdc: fdc::Fdc::default(),
            dma: dma::Dma::new(),
            irq0_backlog: 0,
            rtc: rtc::Rtc::default(),
            serial: vec![uart::Uart::new(Box::new(std::io::sink()))],
            fw_cfg: fw_cfg::FwCfg::new(),
            kbc: i8042::I8042::default(),
            display: Display::Std(Box::new(vga::Vga::new())),
            chipset: cfg.chipset,
            ide: ide::Ide::new(),
            uhci: usb::Uhci::new(),
            pm: pm::Pm::default(),
            sound: None,
            nics: Vec::new(),
            power: battery::PowerDevice::new(cfg.power),
            vgabios: Vec::new(),
            debugcon: Box::new(std::io::stdout()),
            start,
            clock_base: 0,
            start_ticks: x86::cpu::host_ticks(),
            shared_clock: audio::SharedClock::new(start),
            reset_requested: false,
            post_code: 0,
            cdrom: None,
            floppies: Default::default(),
            gpu_bus: None,
            gtlb_epoch: 0,
            aperture_accesses: 0,
            acpi_layout: acpi::Layout {
                piix,
                agp: cfg.chipset == Chipset::I440bx,
                hpet: cfg.hpet,
                smc: cfg.smc_osk.is_some(),
                hda: false,
                serial_ports: 1,
            },
            apic: cfg.apic,
        };
        match cfg.gpu {
            Gpu::StdVga => {
                let mut display = pci::ConfigSpace::new(vga::PCI_VENDOR, vga::PCI_DEVICE, 0x03_00_00, 0x02, 0x00);
                display.set16(0x2c, 0x1af4);
                display.set16(0x2e, 0x1100);
                display.add_bar(0, pci::BarKind::MemPrefetch, vga::VRAM_SIZE as u32);
                if let Some(rom) = cfg.vgabios {
                    let size = (rom.len() as u32).next_power_of_two().max(0x800);
                    display.add_rom_bar(size);
                    b.vgabios = rom;
                    b.vgabios.resize(size as usize, 0xff);
                }
                b.pci.push((Bdf::new(0, 2, 0), display));
            }
            Gpu::Radeon { rom, trace, metal } => {
                assert_eq!(cfg.chipset, Chipset::I440bx, "the Radeon sits on the 440BX's AGP bus");
                let display = pci::radeon(rom.len());
                let mut card = radeon::Card::new(rom);
                if let Some(t) = trace {
                    card.set_trace(t);
                }
                if metal && !card.use_metal() {
                    eprintln!("radeon: Metal is not available; the 3D engine draws on the CPU");
                }
                b.display = Display::Radeon(Box::new(card));
                b.pci.push((Bdf::new(1, 0, 0), display));
            }
        }
        b.pci.push((Bdf::new(0, piix, 2), pci::piix3_uhci()));
        b.pci.push((Bdf::new(0, piix, 3), pm::config_space()));
        if cfg.chipset == Chipset::I440bx {
            b.pci.push((Bdf::new(0, 1, 0), pci::i440bx_agp_bridge()));
        }
        b.sync_display_bars();
        b.enable_agp();
        b.uhci.attach(0, Box::new(usb::Tablet::new()));
        if cfg.usb_keyboard {
            b.uhci.attach(KEYBOARD_PORT, Box::new(usb::Keyboard::new()));
        }
        b.ide.attach_cdrom(1, 0, None);
        b.setup_cmos(ram_bytes);
        b.fw_cfg.set(fw_cfg::key::RAM_SIZE, (ram_bytes as u64).to_le_bytes().to_vec());
        let e820 = fw_cfg::e820(&[(0, ram_bytes as u64, 1)]);
        b.fw_cfg.add_file("etc/e820", e820);
        b.fw_cfg.set(fw_cfg::key::SMBIOS_ENTRIES, fw_cfg::smbios_fields(SMBIOS));
        b.install_acpi();
        if cfg.apic {
            b.fw_cfg.add_file("etc/irq0-override", 1u32.to_le_bytes().to_vec());
        }
        b
    }

    /// Adds an AC'97 audio controller at 00:04.0 that plays into `out`.
    pub fn add_ac97(&mut self, model: Ac97Model, out: Box<dyn ac97::AudioOut>) {
        let device = match model {
            Ac97Model::Ich => ac97::PCI_DEVICE,
            Ac97Model::Ich2 => ac97::ICH2_PCI_DEVICE,
        };
        let mut c = ConfigSpace::new(ac97::PCI_VENDOR, device, ac97::PCI_CLASS_CODE, 0x01, 0x00);
        c.set16(0x2c, 0x1af4);
        c.set16(0x2e, 0x1100);
        c.add_bar(0, pci::BarKind::Io, ac97::NAM_LEN as u32);
        c.add_bar(1, pci::BarKind::Io, ac97::NABM_LEN as u32);
        c.writable[0x04] |= 0x04;
        c.data[pci::INTERRUPT_PIN] = 1;
        self.pci.push((Bdf::new(0, 4, 0), c));
        self.sound = Some((self.pci.len() - 1, audio::Audio::new(audio::Card::Ac97(ac97::Ac97::new(out)))));
    }

    fn install_acpi(&mut self) {
        let acpi = acpi::build(self.ram.len() as u32, self.apic, self.acpi_layout);
        self.fw_cfg.add_file(acpi::TABLES_FILE, acpi.tables);
        self.fw_cfg.add_file(acpi::RSDP_FILE, acpi.rsdp);
        self.fw_cfg.add_file(acpi::LOADER_FILE, acpi.loader);
    }

    /// Adds an ICH7 HD Audio controller at 00:04.0 that plays into `out`.
    pub fn add_hda(&mut self, out: Box<dyn sound::AudioOut>) {
        self.acpi_layout.hda = true;
        self.install_acpi();
        let mut c = ConfigSpace::new(hda::PCI_VENDOR, hda::PCI_DEVICE, hda::PCI_CLASS_CODE, hda::PCI_REVISION, 0x00);
        // The Core Duo Mac mini's controller carries its codec's ID as subsystem,
        // which Linux's quirk tables key on.
        c.set32(0x2c, hda::codec::VENDOR_ID.rotate_left(16));
        c.add_bar(0, pci::BarKind::Mem, hda::MMIO_LEN);
        c.add_msi(0x60);
        c.writable[0x04] |= 0x04;
        c.data[pci::INTERRUPT_PIN] = 1;
        c.data[hda::PCI_HDCTL] = 1;
        c.writable[hda::PCI_HDCTL] = 1;
        c.writable[hda::PCI_TCSEL] = 7;
        self.pci.push((Bdf::new(0, 4, 0), c));
        self.sound = Some((self.pci.len() - 1, audio::Audio::new(audio::Card::Hda(hda::Hda::new(out)))));
    }

    /// Moves the sound card's bus masters onto a thread of their own, so they
    /// keep time while this one is busy. `wake` is called when the card
    /// raises its interrupt and should get the CPU to call [`Board::tick`].
    pub fn start_audio_thread(&mut self, wake: Box<dyn Fn() + Send>) {
        let ram = (self.ram.as_mut_ptr(), self.ram.len());
        if let Some((_, a)) = self.sound.as_mut() {
            a.start_thread(ram, self.shared_clock.clone(), wake);
        }
    }

    /// Runs the disks' bus master transfers on a thread of their own from
    /// now on. `wake` gets this board's thread to call `tick` soon, which
    /// then completes them.
    pub fn start_ide_thread(&mut self, wake: Box<dyn Fn() + Send + Sync>) {
        self.ide.start_worker(wake);
    }

    /// The sound card's state, for debugging.
    pub fn describe_audio(&self) -> Option<String> {
        self.sound.as_ref().map(|(_, a)| a.shared.lock().describe())
    }

    pub fn describe_gpu(&self) -> Option<String> {
        match &self.display {
            Display::Radeon(card) => Some(card.describe()),
            Display::Std(_) => None,
        }
    }

    /// I/O BAR `bar` of the AC'97 controller, if the guest has it decoded.
    fn ac97_bar(&self, bar: usize) -> Option<u16> {
        self.sound.as_ref().and_then(|(i, _)| self.pci[*i].1.io_bar(bar))
    }

    /// Offset of `addr` in the HD Audio controller's memory BAR, if it falls there.
    fn hda_mmio(&self, addr: u32) -> Option<u32> {
        let (i, a) = self.sound.as_ref()?;
        let off = addr.wrapping_sub(self.pci[*i].1.mem_bar(0)?);
        (off < hda::MMIO_LEN && a.is_hda()).then_some(off)
    }

    /// Plugs a network card into the next free slot of `NIC_SLOTS`, cabled
    /// to `backend`. Call it before the guest starts, so the firmware sees the card.
    pub fn attach_nic(&mut self, model: nic::Model, mac: [u8; 6], backend: Box<dyn net::Backend>) -> Result<(), String> {
        let slot = *NIC_SLOTS.get(self.nics.len()).ok_or_else(|| format!("at most {} network cards fit", NIC_SLOTS.len()))?;
        self.pci.push((Bdf::new(0, slot, 0), nic::Nic::config_space(model)));
        self.nics.push((self.pci.len() - 1, nic::Nic::new(model, mac, backend)));
        Ok(())
    }

    /// Register and frame counts of each network card.
    pub fn nic_stats(&self) -> Vec<net::Stats> {
        self.nics.iter().map(|(_, n)| n.stats()).collect()
    }

    /// The card whose I/O BAR covers `port`, and the register offset.
    fn nic_port(&self, port: u16) -> Option<(usize, u8)> {
        self.nics.iter().enumerate().find_map(|(k, (i, n))| Some((k, n.port_offset(&self.pci[*i].1, port)?)))
    }

    fn nic_mmio(&self, addr: u32) -> Option<(usize, u8)> {
        self.nics.iter().enumerate().find_map(|(k, (i, n))| Some((k, n.mmio_offset(&self.pci[*i].1, addr)?)))
    }

    fn nic_read(&mut self, (k, off): (usize, u8), size: u8) -> u32 {
        let now = self.now_ns();
        self.nics[k].1.read(off, size, now)
    }

    fn nic_write(&mut self, (k, off): (usize, u8), size: u8, v: u32) {
        let now = self.now_ns();
        let (i, nic) = &mut self.nics[k];
        if self.pci[*i].1.bus_master() {
            nic.write(off, size, v, now, &mut RamDma(&mut self.ram[..], &mut self.code_watch));
        } else {
            nic.write(off, size, v, now, &mut NoDma);
        }
        self.sync_pci_irqs();
    }

    fn setup_cmos(&mut self, ram: u32) {
        let r = &mut self.rtc.ram;
        let ext_kb = ((ram.saturating_sub(0x10_0000)) / 1024).min(0xfc00);
        r[0x15] = 0x80;
        r[0x16] = 0x02;
        r[0x17] = ext_kb as u8;
        r[0x18] = (ext_kb >> 8) as u8;
        r[0x30] = ext_kb as u8;
        r[0x31] = (ext_kb >> 8) as u8;
        let above16 = (ram.saturating_sub(0x100_0000) / 0x1_0000).min(0xffff);
        r[0x34] = above16 as u8;
        r[0x35] = (above16 >> 8) as u8;
        r[0x3d] = 0x02 | 0x03 << 4;
        r[0x38] = 0x01;
        r[0x5f] = 0;
    }

    /// Host address and size of guest RAM, which starts at guest physical 0.
    pub fn ram_region(&mut self) -> (*mut u8, usize) {
        (self.ram.as_mut_ptr(), self.ram.len())
    }

    /// The ACPI PM timer as translated code computes it: its I/O port,
    /// and `mul` and `add` such that the 24-bit count is
    /// `umulh(host ticks, mul) + add`. The board reads the timer the same
    /// way, so the count never steps back between the two.
    pub fn pm_timer(&self) -> Option<(u16, u64, u64)> {
        let port = pm::io_base(&self.pci[PM].1)? + pm::reg::PM_TMR;
        let (numer, denom) = x86::cpu::host_timebase();
        let mul = ((numer as u128 * pm::PM_TIMER_HZ) << 64) / (denom as u128 * 1_000_000_000);
        let mul = mul.min(u64::MAX as u128) as u64;
        let base = (self.clock_base as u128 * pm::PM_TIMER_HZ / 1_000_000_000) as u64;
        let add = base.wrapping_sub(((self.start_ticks as u128 * mul as u128) >> 64) as u64);
        Some((port, mul, add))
    }

    fn pm_timer_now(&self, mul: u64, add: u64) -> u32 {
        let t = ((x86::cpu::host_ticks() as u128 * mul as u128) >> 64) as u64;
        (t.wrapping_add(add) & 0xff_ffff) as u32
    }

    pub fn now_ns(&self) -> u64 {
        self.clock_base + self.start.elapsed().as_nanos() as u64
    }

    /// Advances timers and raises their interrupts.
    pub fn tick(&mut self) {
        let now = self.now_ns();
        let legacy = self.hpet.as_ref().is_some_and(|h| h.legacy());
        let pit_ticks = self.pit.poll_irq0(now);
        if legacy {
            self.irq0_backlog = 0;
        } else {
            self.irq0_backlog = (self.irq0_backlog + pit_ticks).min(pit::MAX_BACKLOG);
        }
        if self.irq0_backlog > 0 && !self.irq0_waiting() {
            self.irq0_backlog -= 1;
            self.pulse_irq(0);
        }
        if self.rtc.poll(now) && !legacy {
            self.pulse_irq(8);
        }
        self.poll_hpet(now);
        if let Some(l) = self.lapic.as_mut() {
            l.poll(now);
        }
        if self.pci[UHCI].1.bus_master() {
            self.uhci.run(now, &mut RamDma(&mut self.ram[..], &mut self.code_watch));
        }
        self.poll_ide();
        if let Some((i, a)) = self.sound.as_ref() {
            let master = self.pci[*i].1.bus_master();
            a.shared.set_bus_master(master);
            if a.threaded() {
                for addr in a.take_written() {
                    self.code_watch.note_write(addr);
                }
            } else if master {
                a.shared.with(|a| sound::Card::run(a, now, &mut RamDma(&mut self.ram[..], &mut self.code_watch)));
            }
        }
        for (i, nic) in &mut self.nics {
            if self.pci[*i].1.bus_master() {
                nic.poll(now, &mut RamDma(&mut self.ram[..], &mut self.code_watch));
            } else {
                nic.poll(now, &mut NoDma);
            }
        }
        if let Display::Radeon(r) = &mut self.display {
            r.set_time(now);
            let written = self.gpu_bus.as_ref().is_some_and(|g| g.any_written.load(Ordering::Acquire));
            if r.wants_poll() || written {
                self.radeon_write(|r, bus| r.poll(bus));
            }
        }
        self.sync_sci();
    }

    fn sync_sci(&mut self) {
        let now = self.now_ns();
        self.sci = self.pm.sci(now);
        self.sync_pci_irqs();
    }

    /// Whether the guest has asked to enter the soft-off state.
    pub fn power_off_requested(&self) -> bool {
        self.pm.power_off_requested
    }

    /// Presses the power button. The DSDT turns the GPE into a notification.
    pub fn power_button(&mut self) {
        self.pm.raise_gpe(pm::GPE_POWER_BUTTON);
        self.sync_sci();
    }

    /// Updates the battery and AC adapter, raising a GPE if the guest should look again.
    pub fn set_power(&mut self, power: battery::Power) {
        if self.power.set(power) {
            self.pm.raise_gpe(pm::GPE_BATTERY);
            self.sync_sci();
        }
    }

    pub fn power(&self) -> battery::Power {
        self.power.power()
    }

    /// Timer interrupts not yet delivered; it grows when the guest falls behind.
    pub fn timer_backlog(&self) -> u32 {
        self.irq0_backlog
    }

    /// Nanoseconds until a timer will next need attention.
    pub fn next_event_ns(&self) -> u64 {
        let now = self.now_ns();
        if self.irq0_backlog > 0 && !self.irq0_waiting() {
            return 0;
        }
        let usb = self.uhci.next_frame_ns().map(|t| t.saturating_sub(now));
        let lapic = self.lapic.as_ref().and_then(|l| l.next_event_ns(now));
        let nic = self.nics.iter().filter_map(|(_, n)| n.next_event_ns()).min().map(|t| t.saturating_sub(now));
        let gpu = match &self.display {
            Display::Radeon(r) => r.next_irq_ns().map(|t| t.saturating_sub(now)),
            Display::Std(_) => None,
        };
        let rtc = self.rtc.next_event_ns(now);
        let hpet = self.hpet.as_ref().and_then(|h| h.next_event_ns(now));
        let others = usb
            .unwrap_or(u64::MAX)
            .min(lapic.unwrap_or(u64::MAX))
            .min(nic.unwrap_or(u64::MAX))
            .min(gpu.unwrap_or(u64::MAX))
            .min(rtc.unwrap_or(u64::MAX))
            .min(hpet.unwrap_or(u64::MAX));
        self.pit.next_irq0_ns(now).unwrap_or(1_000_000).min(others).min(1_000_000)
    }

    /// True while the last timer interrupt still waits to be taken, on
    /// whichever interrupt controller the guest lets it through.
    fn irq0_waiting(&self) -> bool {
        let pic_reaches_cpu = self.lapic.as_ref().is_none_or(|l| l.accepts_pic());
        let pic = pic_reaches_cpu && self.pic.requested(0) && self.pic.registers()[0].2 & 1 == 0;
        let e = self.ioapic.entry(IRQ0_PIN as usize);
        let ioapic = e & ioapic::redir::MASKED == 0 && self.lapic.as_ref().is_some_and(|l| l.requested(e as u8));
        pic || ioapic
    }

    /// Drives ISA interrupt line `irq` into the 8259s and the I/O APIC.
    pub fn set_irq(&mut self, irq: u8, level: bool) {
        self.pic.set_irq(irq, level);
        if self.lapic.is_some() {
            self.ioapic.set_irq(if irq == 0 { IRQ0_PIN } else { irq }, level);
            self.service_ioapic();
        }
    }

    fn pulse_irq(&mut self, irq: u8) {
        self.set_irq(irq, true);
        self.set_irq(irq, false);
    }

    fn drive_hpet(&mut self, route: hpet::Route, level: bool) {
        match route {
            hpet::Route::Isa(irq) => self.set_irq(irq, level),
            hpet::Route::Gsi(pin) if self.lapic.is_some() => {
                self.ioapic.set_irq(pin, level);
                self.service_ioapic();
            }
            hpet::Route::Gsi(_) => {}
        }
    }

    fn poll_hpet(&mut self, now: u64) {
        let Some(h) = self.hpet.as_mut() else { return };
        let fired = h.poll(now);
        for t in (0..3).filter(|t| fired & 1 << t != 0) {
            let h = self.hpet.as_ref().unwrap();
            let (route, level) = (h.route(t), h.level_triggered(t));
            self.drive_hpet(route, true);
            if !level {
                self.drive_hpet(route, false);
            }
        }
    }

    fn hpet_write(&mut self, off: u32, size: u8, v: u32) {
        let now = self.now_ns();
        let Some(h) = self.hpet.as_mut() else { return };
        let before: Vec<_> = (0..3).map(|t| (h.route(t), h.line(t))).collect();
        h.write(off, size, v, now);
        for (t, (route, was)) in before.into_iter().enumerate() {
            let h = self.hpet.as_ref().unwrap();
            if was && (!h.line(t) || h.route(t) != route) {
                self.drive_hpet(route, false);
            }
        }
    }

    fn service_ioapic(&mut self) {
        if let Some(l) = self.lapic.as_mut() {
            self.ioapic.service(|m| l.accept(m));
        }
    }

    /// The APIC register at `addr`, if one of the APICs decodes it.
    fn apic_read(&mut self, addr: u32) -> Option<u32> {
        if self.lapic.as_ref().is_some_and(|l| l.claims(addr)) {
            let now = self.now_ns();
            let l = self.lapic.as_mut().unwrap();
            return Some(l.read(addr - l.base(), now));
        }
        if self.lapic.is_some() && addr.wrapping_sub(ioapic::BASE) < ioapic::SIZE {
            return Some(self.ioapic.read(addr - ioapic::BASE));
        }
        None
    }

    /// Writes an APIC register. Only aligned 32-bit writes do anything,
    /// as in QEMU; returns false if no APIC decodes `addr`.
    fn apic_write(&mut self, addr: u32, v: u32, size: u8) -> bool {
        let aligned = size == 4 && addr & 3 == 0;
        if self.lapic.as_ref().is_some_and(|l| l.claims(addr)) {
            let now = self.now_ns();
            let l = self.lapic.as_mut().unwrap();
            if aligned && let Some(vector) = l.write(addr - l.base(), v, now) {
                self.ioapic.eoi(vector);
                self.service_ioapic();
            }
            return true;
        }
        if self.lapic.is_some() && addr.wrapping_sub(ioapic::BASE) < ioapic::SIZE {
            if aligned {
                self.ioapic.write(addr - ioapic::BASE, v);
                self.service_ioapic();
            }
            return true;
        }
        false
    }

    fn a20_enabled(&self) -> bool {
        self.a20 || self.kbc.a20()
    }

    fn mask_a20(&self, addr: u32) -> u32 {
        if self.a20_enabled() { addr } else { addr & !(1 << 20) }
    }

    fn sync_kbc(&mut self) {
        let (kbd, aux) = self.kbc.irqs();
        self.set_irq(1, kbd);
        self.set_irq(12, aux);
        if self.kbc.reset_requested {
            self.kbc.reset_requested = false;
            self.reset_requested = true;
        }
    }

    /// Adds the next of COM2 to COM4. Call it before the guest starts.
    pub fn add_serial_port(&mut self, out: Box<dyn Write + Send>) -> Result<(), String> {
        if self.serial.len() == uart::PORTS.len() {
            return Err(format!("at most {} serial ports fit", uart::PORTS.len()));
        }
        self.serial.push(uart::Uart::new(out));
        self.acpi_layout.serial_ports = self.serial.len() as u8;
        self.install_acpi();
        Ok(())
    }

    /// Feeds bytes to the guest through COM`port + 1`.
    pub fn serial_input(&mut self, port: usize, bytes: &[u8]) {
        if let Some(u) = self.serial.get_mut(port) {
            u.send(bytes);
            self.sync_serial_irq(port);
        }
    }

    /// The COM port and register that I/O port `port` reaches.
    fn serial_port(&self, port: u16) -> Option<(usize, u16)> {
        uart::PORTS.iter().take(self.serial.len()).enumerate().find_map(|(n, &(base, _))| (port.wrapping_sub(base) < 8).then(|| (n, port - base)))
    }

    /// COM1 and COM3 share IRQ 4, COM2 and COM4 IRQ 3.
    fn sync_serial_irq(&mut self, port: usize) {
        let irq = uart::PORTS[port].1;
        let level = self.serial.iter().zip(uart::PORTS).any(|(u, (_, i))| i == irq && u.irq());
        self.set_irq(irq, level);
    }

    /// Presses or releases a key: on the USB keyboard while the guest polls
    /// it, otherwise on the PS/2 keyboard.
    pub fn key(&mut self, code: u16, pressed: bool) {
        if self.uhci.running()
            && let Some(k) = self.uhci.device_mut::<usb::Keyboard>(KEYBOARD_PORT)
            && k.in_use()
        {
            k.key(code, pressed);
            return;
        }
        self.kbc.key(code, pressed);
        self.sync_kbc();
    }

    /// PS/2 mouse motion (positive `dy` is up), wheel detents (positive is
    /// away from the user) and buttons.
    pub fn mouse_motion(&mut self, dx: i32, dy: i32, wheel: i32, buttons: u8) {
        self.kbc.mouse_motion(dx, dy, wheel, buttons);
        self.sync_kbc();
    }

    fn tablet_mut(&mut self) -> &mut usb::Tablet {
        self.uhci.device_mut(0).expect("the tablet sits on USB port 1")
    }

    /// Moves the USB tablet to (`x`, `y`), each 0..=`usb::MAX_COORD`.
    pub fn tablet(&mut self, x: u16, y: u16, buttons: u8, wheel: i32) {
        self.tablet_mut().input(x, y, buttons, wheel);
    }

    /// Whether the guest has a driver polling the USB tablet.
    pub fn tablet_in_use(&self) -> bool {
        self.uhci.running() && self.uhci.device::<usb::Tablet>(0).is_some_and(|t| t.in_use())
    }

    /// PAM attribute bits (bit 0 = read from RAM, bit 1 = write to RAM) for a
    /// legacy-region address in 0xC0000..0x100000.
    fn pam(&self, addr: u32) -> u8 {
        let host = &self.pci[0].1.data;
        if addr >= 0xf_0000 {
            return (host[PAM0] >> 4) & 3;
        }
        let chunk = ((addr - 0xc_0000) >> 14) as usize;
        let reg = host[PAM0 + 1 + chunk / 2];
        if chunk & 1 == 0 { reg & 3 } else { (reg >> 4) & 3 }
    }

    fn rom_byte(&self, addr: u32) -> u8 {
        if addr >= 0xe_0000 {
            let off = self.bios.len() - 0x2_0000 + (addr - 0xe_0000) as usize;
            return self.bios[off];
        }
        0xff
    }

    fn read_slow(&mut self, addr: u32) -> u8 {
        let addr = self.mask_a20(addr);
        if (LEGACY_START..LEGACY_END).contains(&addr) {
            if addr < 0xc_0000 {
                return self.display.with_vga(|v| v.mem_read8(addr));
            }
            return if self.pam(addr) & 1 != 0 { self.ram[addr as usize] } else { self.rom_byte(addr) };
        }
        if (addr as usize) < self.ram.len() {
            return self.ram[addr as usize];
        }
        let bios_base = 0u32.wrapping_sub(self.bios.len() as u32);
        if addr >= bios_base {
            return self.bios[(addr - bios_base) as usize];
        }
        self.mmio_read(addr, 1) as u8
    }

    /// Keeps the Radeon's view of its BARs and configuration space current.
    fn sync_display_bars(&mut self) {
        if let Display::Radeon(r) = &mut self.display {
            let c = &self.pci[DISPLAY].1;
            let bars = radeon::Bars { fb: c.read(0x10, 4) & !0xf, io: (c.read(0x14, 4) & !3) as u16, mmio: c.read(0x18, 4) & !0xf };
            r.set_bars(bars, c.data);
        }
    }

    /// True if `addr` is above RAM and below the BIOS, where only PCI devices decode.
    fn is_mmio(&self, addr: u32) -> bool {
        addr as usize >= self.ram.len() && addr < 0u32.wrapping_sub(self.bios.len() as u32) && addr >= LEGACY_END
    }

    /// Reads `size` bytes (1, 2 or 4) of a PCI memory range.
    fn mmio_read(&mut self, addr: u32, size: u8) -> u32 {
        if let Some(phys) = self.gart(addr) {
            self.aperture_accesses += 1;
            return bytes_le(size, |i| self.ram.get(phys as usize + i).copied().unwrap_or(0xff));
        }
        if let Some(v) = self.apic_read(addr & !3) {
            return (v >> (8 * (addr & 3))) & (u32::MAX >> (32 - 8 * size as u32));
        }
        if let Some(h) = self.hpet.as_ref()
            && addr.wrapping_sub(hpet::BASE) < hpet::SIZE
        {
            return h.read(addr - hpet::BASE, size, self.now_ns());
        }
        if let Some(at) = self.nic_mmio(addr) {
            return self.nic_read(at, size);
        }
        if let Some(off) = self.hda_mmio(addr) {
            let now = self.now_ns();
            return self.sound.as_ref().unwrap().1.shared.with(|a| a.hda().mmio_read(off, size, now));
        }
        let now = self.now_ns();
        let c = &self.pci[DISPLAY].1;
        let (fb, regs, rom) = (c.mem_bar(0), c.mem_bar(2), c.rom_bar());
        match &mut self.display {
            Display::Std(vga) => {
                if let Some(base) = fb
                    && (base..base + vga::VRAM_SIZE as u32).contains(&addr)
                {
                    return bytes_le(size, |i| vga.vram().get((addr - base) as usize + i).copied().unwrap_or(0xff));
                }
            }
            Display::Radeon(r) => {
                if let Some(base) = fb
                    && (base..base + radeon::VRAM_SIZE as u32).contains(&addr)
                {
                    let off = radeon::Radeon::fb_offset(addr - base);
                    return bytes_le(size, |i| r.vram()[(off + i) % radeon::VRAM_SIZE]);
                }
                if let Some(base) = regs
                    && (base..base + radeon::MMIO_SIZE).contains(&addr)
                {
                    r.set_time(now);
                    return r.mmio_read(addr - base, size);
                }
                if let Some(base) = rom
                    && (base..base + 0x2_0000).contains(&addr)
                {
                    let rom = r.rom();
                    return bytes_le(size, |i| rom.get((addr - base) as usize + i).copied().unwrap_or(0xff));
                }
            }
        }
        if let Display::Std(_) = self.display
            && let Some(base) = rom
            && (base..base + self.vgabios.len() as u32).contains(&addr)
        {
            return bytes_le(size, |i| self.vgabios.get((addr - base) as usize + i).copied().unwrap_or(0xff));
        }
        u32::MAX >> (32 - 8 * size as u32)
    }

    fn mmio_write(&mut self, addr: u32, size: u8, v: u32) {
        if let Some(phys) = self.gart(addr) {
            self.aperture_accesses += 1;
            for i in 0..size as u32 {
                let a = phys + i;
                if (a as usize) < self.ram.len() {
                    self.code_watch.note_write(a);
                    self.ram[a as usize] = (v >> (8 * i)) as u8;
                }
            }
            return;
        }
        if self.apic_write(addr, v, size) {
            return;
        }
        if self.hpet.is_some() && addr.wrapping_sub(hpet::BASE) < hpet::SIZE {
            return self.hpet_write(addr - hpet::BASE, size, v);
        }
        if let Some(at) = self.nic_mmio(addr) {
            return self.nic_write(at, size, v);
        }
        if let Some(off) = self.hda_mmio(addr) {
            let dma = &mut RamDma(&mut self.ram[..], &mut self.code_watch);
            self.sound.as_ref().unwrap().1.shared.with(|a| a.hda().mmio_write(off, size, v, dma));
            self.sync_pci_irqs();
            return;
        }
        let now = self.now_ns();
        let c = &self.pci[DISPLAY].1;
        let (fb, regs) = (c.mem_bar(0), c.mem_bar(2));
        match &mut self.display {
            Display::Std(vga) => {
                if let Some(base) = fb
                    && (base..base + vga::VRAM_SIZE as u32).contains(&addr)
                {
                    let vram = vga.vram_mut();
                    for i in 0..size as usize {
                        if let Some(b) = vram.get_mut((addr - base) as usize + i) {
                            *b = (v >> (8 * i)) as u8;
                        }
                    }
                }
            }
            Display::Radeon(r) => {
                if let Some(base) = fb
                    && (base..base + radeon::VRAM_SIZE as u32).contains(&addr)
                {
                    let off = radeon::Radeon::fb_offset(addr - base);
                    let vram = r.vram_mut();
                    for i in 0..size as usize {
                        vram[(off + i) % radeon::VRAM_SIZE] = (v >> (8 * i)) as u8;
                    }
                    return;
                }
                if let Some(base) = regs
                    && (base..base + radeon::MMIO_SIZE).contains(&addr)
                {
                    r.set_time(now);
                    self.radeon_write(|r, bus| r.mmio_write(addr - base, size, v, bus))
                }
            }
        }
    }

    fn gart(&self, addr: u32) -> Option<u32> {
        self.aperture().and_then(|a| a.translate(&self.ram, addr))
    }

    fn aperture(&self) -> Option<Aperture> {
        if self.chipset != Chipset::I440bx {
            return None;
        }
        let host = &self.pci[HOST].1;
        let (base, size) = pci::i440bx_aperture(host)?;
        Some(Aperture { base, size, attbase: host.read(pci::bx::ATTBASE, 4) & !0xfff })
    }

    fn write_slow(&mut self, addr: u32, v: u8) {
        let addr = self.mask_a20(addr);
        self.code_watch.note_write(addr);
        if (LEGACY_START..LEGACY_END).contains(&addr) {
            if addr < 0xc_0000 {
                self.display.with_vga(|vga| vga.mem_write8(addr, v));
            } else if self.pam(addr) & 2 != 0 {
                self.ram[addr as usize] = v;
            }
            return;
        }
        if (addr as usize) < self.ram.len() {
            self.ram[addr as usize] = v;
        } else {
            self.mmio_write(addr, 1, v as u32);
        }
    }

    /// True when `[addr, addr + len)` is ordinary RAM with no special decoding.
    #[inline]
    fn plain_ram(&self, addr: u32, len: u32) -> bool {
        let end = addr as u64 + len as u64;
        self.a20_enabled() && end <= self.ram.len() as u64 && (end <= LEGACY_START as u64 || addr >= LEGACY_END)
    }

    // Index into `self.pci`. Bus 1 is whatever number the AGP bridge's secondary bus register holds.
    fn pci_function(&self) -> Option<usize> {
        let a = self.pci_addr;
        if a & 0x8000_0000 == 0 {
            return None;
        }
        let bus = ((a >> 16) & 0xff) as u8;
        let bus = match bus {
            0 => 0,
            n if self.chipset == Chipset::I440bx && self.pci[AGP_BRIDGE].1.data[pci::SECONDARY_BUS] == n => 1,
            _ => return None,
        };
        let bdf = Bdf::new(bus, ((a >> 11) & 0x1f) as u8, ((a >> 8) & 7) as u8);
        self.pci.iter().position(|(b, _)| *b == bdf)
    }

    fn io_read8(&mut self, port: u16) -> u8 {
        match port {
            0x20 | 0x21 | 0xa0 | 0xa1 | 0x4d0 | 0x4d1 => self.pic.io_read(port),
            0x40..=0x43 | 0x61 => {
                let now = self.now_ns();
                self.pit.read(port, now)
            }
            0x70 | 0x71 => self.rtc.read(port),
            0x3f0..=0x3f5 | 0x3f7 => {
                let v = self.fdc.read(port);
                self.set_irq(6, self.fdc.irq());
                v
            }
            0x92 => (self.a20 as u8) << 1,
            p if dma::Dma::claims(p) => self.dma.read(p),
            p if self.smc.is_some() && p.wrapping_sub(smc::BASE) < smc::PORTS => self.smc.as_mut().unwrap().read(p - smc::BASE),
            p if let Some((n, reg)) = self.serial_port(p) => {
                let v = self.serial[n].read(reg);
                self.sync_serial_irq(n);
                v
            }
            0x402 => 0xe9,
            pm::PORT_APM_CNT | pm::PORT_APM_STS => self.pm.apm_read(port),
            0x510 => 0,
            0x511 => self.fw_cfg.read_data(),
            0x60 | 0x64 => {
                let v = self.kbc.read(port);
                if port == 0x60 {
                    // Reading the output buffer drops IRQ 1/12; dropping them here gives the
                    // PIC an edge for the next byte even when it is loaded straight away.
                    self.set_irq(1, false);
                    self.set_irq(12, false);
                }
                self.sync_kbc();
                v
            }
            _ => 0xff,
        }
    }

    fn io_write8(&mut self, port: u16, v: u8) {
        match port {
            0x20 | 0x21 | 0xa0 | 0xa1 | 0x4d0 | 0x4d1 => self.pic.io_write(port, v),
            0x40..=0x43 | 0x61 => {
                let now = self.now_ns();
                self.pit.write(port, v, now)
            }
            0x70 | 0x71 => self.rtc.write(port, v),
            0x3f0..=0x3f5 | 0x3f7 => {
                let mut mem = RamDma(&mut self.ram[..], &mut self.code_watch);
                self.fdc.write(port, v, &mut self.dma, &mut mem);
                self.set_irq(6, self.fdc.irq());
            }
            0x80 => self.post_code = v,
            p if dma::Dma::claims(p) => self.dma.write(p, v),
            p if self.smc.is_some() && p.wrapping_sub(smc::BASE) < smc::PORTS => self.smc.as_mut().unwrap().write(p - smc::BASE, v),
            p if let Some((n, reg)) = self.serial_port(p) => {
                self.serial[n].write(reg, v);
                self.sync_serial_irq(n);
            }
            0x92 => {
                self.a20 = v & 2 != 0;
                if v & 1 != 0 {
                    self.reset_requested = true;
                }
            }
            0x402 => {
                let _ = self.debugcon.write_all(&[v]);
                if v == b'\n' {
                    let _ = self.debugcon.flush();
                }
            }
            pm::PORT_APM_CNT | pm::PORT_APM_STS => self.pm.apm_write(port, v),
            0xcf9 if v & 4 != 0 => self.reset_requested = true,
            0x60 | 0x64 => {
                self.kbc.write(port, v);
                self.sync_kbc();
            }
            _ => {}
        }
    }

    /// Draws the display into `out` as 0x00RRGGBB pixels.
    pub fn render(&mut self, out: &mut Vec<u32>) -> Option<(u32, u32)> {
        match &mut self.display {
            Display::Std(v) => v.render(out),
            Display::Radeon(r) => r.render(out),
        }
    }

    /// The picture for the display's regular refresh, if it may have changed
    /// and the display can provide it without the guest waiting for the GPU.
    pub fn render_live(&mut self, out: &mut Vec<u32>) -> Option<(u32, u32)> {
        match &mut self.display {
            Display::Std(v) => v.take_changed().then(|| v.render(out)).flatten(),
            Display::Radeon(r) => r.render_live(out),
        }
    }

    /// The display's linear framebuffer: its guest physical base, host memory
    /// and size, while the guest has it decoded.
    pub fn framebuffer(&mut self) -> Option<(u32, *mut u8, usize)> {
        let base = self.pci[DISPLAY].1.mem_bar(0)?;
        match &mut self.display {
            Display::Std(v) => Some((base, v.vram_ptr(), vga::VRAM_SIZE)),
            Display::Radeon(r) => Some((base, r.vram_ptr(), radeon::APER_SIZE as usize)),
        }
    }

    /// Notes that the guest wrote the framebuffer through a direct mapping.
    pub fn framebuffer_written(&mut self) {
        match &mut self.display {
            Display::Std(v) => v.mark_changed(),
            Display::Radeon(r) => r.mark_changed(),
        }
    }

    /// For each 16 KiB chunk of 0xC0000..0x100000: `Some(writable)` when the
    /// PAM registers send reads to RAM (a shadowed ROM), `None` when they go
    /// to ROM.
    pub fn shadowed_rom(&self) -> [Option<bool>; 16] {
        std::array::from_fn(|i| {
            let pam = self.pam(0xc_0000 + i as u32 * 0x4000);
            (pam & 1 != 0).then_some(pam & 2 != 0)
        })
    }

    /// Inserts an ISO image into the CD-ROM drive on the secondary master.
    pub fn attach_cdrom(&mut self, path: &str) -> std::io::Result<()> {
        self.change_cdrom(Some(path))
    }

    /// Puts the ISO at `path` in the CD-ROM drive, or empties it with `None`.
    /// The guest sees a medium change, as if someone swapped the disc, even
    /// if it had locked the tray.
    pub fn change_cdrom(&mut self, path: Option<&str>) -> std::io::Result<()> {
        let medium = match path {
            Some(p) => Some(Box::new(ide::FileBackend::open(p, true)?) as Box<dyn ide::BlockBackend>),
            None => None,
        };
        self.finish_ide();
        self.ide.attach_cdrom(1, 0, medium);
        self.cdrom = path.map(str::to_string);
        Ok(())
    }

    /// The ISO in the CD-ROM drive, if any.
    pub fn cdrom(&self) -> Option<&str> {
        self.cdrom.as_deref()
    }

    /// Connects floppy drive `n` (0 is A:, 1 is B:), of a kind that reads
    /// `image` or a 1.44 MB drive without one, and inserts `image`.
    pub fn add_floppy_drive(&mut self, n: usize, image: Option<&str>) -> std::io::Result<()> {
        self.fdc.add_drive(n);
        self.change_floppy(n, image)?;
        let geometry = self.floppies[n].as_deref().map(|p| std::fs::metadata(p).map(|m| fdc::Geometry::for_size(m.len())));
        let drive_type = match geometry.transpose()?.flatten() {
            Some(g) => g.drive_type,
            None => fdc::DEFAULT_DRIVE_TYPE,
        };
        let r = &mut self.rtc.ram;
        let shift = if n == 0 { 4 } else { 0 };
        r[0x10] = r[0x10] & !(0xf << shift) | drive_type << shift;
        let drives = (r[0x10] >> 4 != 0) as u8 + (r[0x10] & 0xf != 0) as u8;
        r[0x14] = r[0x14] & 0x3e | (drives - 1) << 6 | 1;
        Ok(())
    }

    /// Puts the floppy image at `path` in drive `n`, or takes the disk out
    /// with `None`. An image the user cannot write is write-protected.
    pub fn change_floppy(&mut self, n: usize, path: Option<&str>) -> std::io::Result<()> {
        if !self.fdc.has_drive(n) {
            return Err(std::io::Error::new(std::io::ErrorKind::NotFound, "this machine has no such floppy drive"));
        }
        let image = match path {
            Some(p) => Some(match ide::FileBackend::open(p, false) {
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => ide::FileBackend::open(p, true)?,
                other => other?,
            }),
            None => None,
        };
        self.fdc.insert(n, image.map(|i| Box::new(i) as Box<dyn ide::BlockBackend>))?;
        self.floppies[n] = path.map(str::to_string);
        Ok(())
    }

    /// The image in floppy drive `n`, if any.
    pub fn floppy(&self, n: usize) -> Option<&str> {
        self.floppies[n].as_deref()
    }

    pub fn has_floppy_drive(&self, n: usize) -> bool {
        self.fdc.has_drive(n)
    }

    /// Makes SeaBIOS try `order` first, in that order, then the drives left out.
    pub fn set_boot_order(&mut self, order: &[BootDevice]) {
        let piix = self.pci[PIIX3_ISA].0.dev;
        let mut list = String::new();
        for dev in order {
            let path = match *dev {
                BootDevice::Floppy(n) => format!("/pci@i0cf8/isa@{piix:x}/fdc@03f0/floppy@{n}"),
                BootDevice::Disk(n) => format!("/pci@i0cf8/*@{piix:x},1/drive@0/disk@{n}"),
                BootDevice::Cdrom => format!("/pci@i0cf8/*@{piix:x},1/drive@1/disk@0"),
            };
            list += &path;
            list.push('\n');
        }
        self.fw_cfg.add_file("bootorder", list.into_bytes());
    }

    /// Has SeaBIOS offer its boot menu (Esc or F12) for `wait_ms` before booting.
    pub fn enable_boot_menu(&mut self, wait_ms: u16) {
        self.fw_cfg.set(fw_cfg::key::BOOT_MENU, 1u16.to_le_bytes().to_vec());
        self.fw_cfg.add_file("etc/boot-menu-wait", wait_ms.to_le_bytes().to_vec());
    }

    /// Attaches a raw disk image as the primary master.
    pub fn attach_disk(&mut self, path: &str) -> std::io::Result<()> {
        self.attach_disk_at(path, 0)
    }

    /// Attaches a raw disk image as the primary master (`slot` 0) or slave (1).
    pub fn attach_disk_at(&mut self, path: &str, slot: usize) -> std::io::Result<()> {
        let mut b = ide::FileBackend::open(path, false)?;
        let mut mbr = [0u8; 512];
        let len = ide::BlockBackend::len(&b);
        if len >= 512 {
            ide::BlockBackend::read_at(&mut b, 0, &mut mbr)?;
        }
        let shift = 2 * slot;
        self.rtc.ram[0x39] = self.rtc.ram[0x39] & !(3 << shift) | disk_translation(&mbr, len) << shift;
        self.finish_ide();
        self.ide.attach_disk(0, slot, Box::new(b));
        Ok(())
    }

    /// Writes a Radeon register, letting the card reach memory and raise INTA.
    pub(crate) fn radeon_write(&mut self, f: impl FnOnce(&mut radeon::Card, &mut CardBus)) {
        let aperture = self.aperture();
        let master = self.pci[DISPLAY].1.bus_master();
        if let Some(g) = &self.gpu_bus {
            g.set(aperture, master);
            g.drain_written(&mut self.code_watch);
        }
        let Display::Radeon(r) = &mut self.display else { return };
        let before = r.irq();
        let mut bus = CardBus { ram: &mut self.ram[..], watch: &mut self.code_watch, aperture, master };
        f(r, &mut bus);
        if r.irq() != before || r.take_irq_change() {
            self.sync_pci_irqs();
        }
    }

    /// Runs the Radeon's command processor on a thread of its own from now
    /// on. `wake` gets this board's thread to call `tick` soon, which then
    /// raises the interrupts the card's thread asked for.
    pub fn start_gpu_thread(&mut self, wake: Box<dyn Fn() + Send + Sync>) {
        let Display::Radeon(r) = &mut self.display else { return };
        let st = Arc::new(GpuBusState::default());
        let bus = GpuBus { ram: self.ram.as_mut_ptr(), len: self.ram.len(), st: st.clone() };
        r.start_thread(Box::new(bus), wake);
        self.gpu_bus = Some(st);
    }

    /// Sends pictures the Radeon's thread finishes to `f`; see `radeon::Card::set_presenter`.
    pub fn set_frame_sink(&mut self, f: radeon::Presenter) {
        if let Display::Radeon(r) = &mut self.display {
            r.set_presenter(f);
        }
    }

    /// Level of the INTx line of `self.pci[function]`.
    fn intx(&self, function: usize) -> bool {
        if function == DISPLAY
            && let Display::Radeon(r) = &self.display
        {
            return r.irq();
        }
        if let Some((i, a)) = &self.sound
            && *i == function
        {
            return a.shared.irq();
        }
        match function {
            UHCI => self.uhci.irq(),
            _ => self.nics.iter().any(|(i, n)| *i == function && n.irq()),
        }
    }

    /// PCI interrupts and the SCI are level-triggered and may share an IRQ.
    fn sync_pci_irqs(&mut self) {
        let route = &self.pci[PIIX3_ISA].1.data[pci::PIRQRC..pci::PIRQRC + 4];
        let mut levels = (self.sci as u16) << pm::SCI_IRQ;
        let mut pirqs = 0u8;
        let mut msis = Vec::new();
        for (i, (bdf, cfg)) in self.pci.iter().enumerate() {
            let pin = cfg.data[pci::INTERRUPT_PIN];
            if let Some(msi) = cfg.msi() {
                let raised = self.intx(i);
                if raised && self.msi_raised & 1 << i == 0 {
                    msis.push(msi);
                }
                self.msi_raised = self.msi_raised & !(1 << i) | (raised as u64) << i;
                continue;
            }
            if pin == 0 || !self.intx(i) {
                continue;
            }
            // Behind the AGP bridge at slot 1, INTx swizzles by the device number.
            let (slot, pin) = if bdf.bus == 0 { (bdf.dev, pin) } else { (1, pin + bdf.dev) };
            let pirq = pci::pirq_for(slot, pin);
            pirqs |= 1 << pirq;
            if let Some(irq) = pci::pirq_route(route[pirq]) {
                levels |= 1 << irq;
            }
        }
        if let Some(l) = self.lapic.as_mut() {
            for (addr, data) in msis {
                l.accept(apic::Message {
                    vector: data as u8,
                    mode: (data >> 8) as u8 & 7,
                    dest: (addr >> 12) as u8,
                    logical: addr & 4 != 0,
                    level: false,
                });
            }
        }
        if self.lapic.is_some() {
            for i in 0..4 {
                self.ioapic.set_irq(PIRQ_PIN + i, pirqs & 1 << i != 0);
            }
            self.service_ioapic();
        }
        let changed = levels ^ self.pci_irqs;
        self.pci_irqs = levels;
        for irq in 0..16 {
            if changed & 1 << irq != 0 {
                self.set_irq(irq, levels & 1 << irq != 0);
            }
        }
    }

    fn poll_ide(&mut self) {
        if self.ide.poll(&mut RamDma(&mut self.ram[..], &mut self.code_watch)) {
            self.sync_ide();
        }
    }

    /// Completes the disk transfer in progress, waiting for it if needed.
    fn finish_ide(&mut self) {
        self.ide.finish(&mut RamDma(&mut self.ram[..], &mut self.code_watch));
        self.sync_ide();
    }

    fn sync_ide(&mut self) {
        for (ch, irq) in [(0, 14), (1, 15)] {
            if self.ide.take_irq_drop(ch) {
                self.set_irq(irq, false);
            }
            self.set_irq(irq, self.ide.irq(ch));
        }
    }

    fn enable_agp(&mut self) {
        if let Display::Radeon(_) = self.display {
            let (host, rest) = self.pci.split_at_mut(DISPLAY);
            pci::enable_agp(&mut host[HOST].1, &mut rest[0].1);
        }
    }

    pub fn reset(&mut self) {
        self.a20 = true;
        self.kbc = i8042::I8042::default();
        for r in PAM0..PAM0 + 7 {
            self.pci[0].1.data[r] = 0;
        }
        for r in pci::PIRQRC..pci::PIRQRC + 4 {
            self.pci[PIIX3_ISA].1.data[r] = 0x80;
        }
        self.pic = pic::Pic::default();
        if let Some(l) = self.lapic.as_mut() {
            let stats = l.stats;
            *l = apic::LocalApic::default();
            l.stats = stats;
        }
        self.ioapic = ioapic::IoApic::default();
        self.pci_irqs = 0;
        if let Display::Radeon(r) = &mut self.display {
            r.reset();
        }
        self.enable_agp();
        self.uhci.reset();
        if let Some((_, a)) = self.sound.as_ref() {
            a.shared.with(|a| a.reset());
        }
        for (_, nic) in &mut self.nics {
            nic.reset();
        }
        self.pm.reset();
        self.power.reset();
        self.sci = false;
        self.pci[PM].1 = pm::config_space();
        self.pit = pit::Pit::default();
        if let Some(h) = self.hpet.as_mut() {
            *h = hpet::Hpet::default();
        }
        if let Some(s) = self.smc.as_mut() {
            s.reset();
        }
        self.fdc.power_on();
        self.dma = dma::Dma::new();
        for u in &mut self.serial {
            u.reset();
        }
        self.irq0_backlog = 0;
        self.reset_requested = false;
    }
}

impl Drop for Board {
    fn drop(&mut self) {
        if let Some((_, a)) = self.sound.as_mut() {
            a.stop_thread();
        }
        if let Display::Radeon(r) = &mut self.display {
            r.stop_thread();
        }
    }
}

/// The 440BX's AGP aperture and the GATT that maps it onto RAM.
#[derive(Clone, Copy)]
struct Aperture {
    base: u32,
    size: u32,
    attbase: u32,
}

impl Aperture {
    // GATT entries are a page address with bit 0 as the valid bit, as Linux's intel-agp writes them.
    fn translate(&self, ram: &[u8], addr: u32) -> Option<u32> {
        let off = addr.wrapping_sub(self.base);
        if off >= self.size {
            return None;
        }
        let entry_addr = self.attbase as usize + (off >> 12) as usize * 4;
        let entry = u32::from_le_bytes(ram.get(entry_addr..entry_addr + 4)?.try_into().unwrap());
        (entry & 1 != 0).then_some((entry & !0xfff) | (off & 0xfff))
    }
}

/// Guest memory as the Radeon's bus master sees it, through the aperture.
struct CardBus<'a> {
    ram: &'a mut [u8],
    watch: &'a mut CodeWatch,
    aperture: Option<Aperture>,
    master: bool,
}

/// RAM offset that the card's bus address `addr` reaches.
fn card_ram_addr(ram: &[u8], aperture: Option<Aperture>, master: bool, addr: u32) -> Option<usize> {
    let phys = aperture.and_then(|a| a.translate(ram, addr)).unwrap_or(addr) as usize;
    (phys < ram.len() && master).then_some(phys)
}

fn card_read(ram: &[u8], aperture: Option<Aperture>, master: bool, addr: u32, buf: &mut [u8]) {
    let mut done = 0;
    while done < buf.len() {
        let a = addr.wrapping_add(done as u32);
        let n = (0x1000 - (a & 0xfff) as usize).min(buf.len() - done);
        match card_ram_addr(ram, aperture, master, a) {
            Some(p) if p + n <= ram.len() => buf[done..done + n].copy_from_slice(&ram[p..p + n]),
            _ => buf[done..done + n].fill(0xff),
        }
        done += n;
    }
}

fn card_write(ram: &mut [u8], aperture: Option<Aperture>, master: bool, addr: u32, buf: &[u8], mut note: impl FnMut(u32)) {
    let mut done = 0;
    while done < buf.len() {
        let a = addr.wrapping_add(done as u32);
        let n = (0x1000 - (a & 0xfff) as usize).min(buf.len() - done);
        if let Some(p) = card_ram_addr(ram, aperture, master, a).filter(|p| p + n <= ram.len()) {
            note(p as u32);
            ram[p..p + n].copy_from_slice(&buf[done..done + n]);
        }
        done += n;
    }
}

impl radeon::BusMemory for CardBus<'_> {
    fn read(&mut self, addr: u32, buf: &mut [u8]) {
        card_read(self.ram, self.aperture, self.master, addr, buf);
    }

    fn write(&mut self, addr: u32, buf: &[u8]) {
        let watch = &mut *self.watch;
        card_write(self.ram, self.aperture, self.master, addr, buf, |p| watch.note_write(p));
    }
}

/// What the board tells the Radeon's worker thread about the bus, and the
/// pages the worker wrote, which the board passes on to the JIT.
#[derive(Default)]
struct GpuBusState {
    aperture: [AtomicU32; 3],
    has_aperture: AtomicBool,
    master: AtomicBool,
    written: Mutex<Vec<u32>>,
    any_written: AtomicBool,
}

impl GpuBusState {
    fn set(&self, aperture: Option<Aperture>, master: bool) {
        if let Some(a) = aperture {
            for (slot, v) in self.aperture.iter().zip([a.base, a.size, a.attbase]) {
                slot.store(v, Ordering::Relaxed);
            }
        }
        self.has_aperture.store(aperture.is_some(), Ordering::Relaxed);
        self.master.store(master, Ordering::Release);
    }

    fn get(&self) -> (Option<Aperture>, bool) {
        let master = self.master.load(Ordering::Acquire);
        let [base, size, attbase] = self.aperture.each_ref().map(|a| a.load(Ordering::Relaxed));
        (self.has_aperture.load(Ordering::Relaxed).then_some(Aperture { base, size, attbase }), master)
    }

    fn drain_written(&self, watch: &mut CodeWatch) {
        if self.any_written.swap(false, Ordering::Acquire) {
            for page in self.written.lock().unwrap().drain(..) {
                watch.note_write(page);
            }
        }
    }
}

/// Guest memory as the Radeon's worker thread reaches it. Guest RAM is plain
/// host memory, so another thread may read and write it.
struct GpuBus {
    ram: *mut u8,
    len: usize,
    st: Arc<GpuBusState>,
}

// `ram` stays valid until the board stops the worker in its Drop.
unsafe impl Send for GpuBus {}

impl GpuBus {
    fn ram(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.ram, self.len) }
    }
}

impl radeon::BusMemory for GpuBus {
    fn read(&mut self, addr: u32, buf: &mut [u8]) {
        let (aperture, master) = self.st.get();
        card_read(self.ram(), aperture, master, addr, buf);
    }

    fn write(&mut self, addr: u32, buf: &[u8]) {
        let (aperture, master) = self.st.get();
        let st = self.st.clone();
        let mut pages = Vec::new();
        card_write(self.ram(), aperture, master, addr, buf, |p| pages.push(p & !0xfff));
        if !pages.is_empty() {
            let mut w = st.written.lock().unwrap();
            for p in pages {
                if w.last() != Some(&p) {
                    w.push(p);
                }
            }
            st.any_written.store(true, Ordering::Release);
        }
    }
}

fn bytes_le(size: u8, mut byte: impl FnMut(usize) -> u8) -> u32 {
    (0..size as usize).fold(0, |v, i| v | (byte(i) as u32) << (8 * i))
}

struct RamDma<'a>(&'a mut [u8], &'a mut CodeWatch);

impl ide::DmaMemory for RamDma<'_> {
    fn read_phys(&mut self, addr: u32, buf: &mut [u8]) {
        let start = (addr as usize).min(self.0.len());
        let n = buf.len().min(self.0.len() - start);
        buf[..n].copy_from_slice(&self.0[start..start + n]);
        buf[n..].fill(0xff);
    }

    fn write_phys(&mut self, addr: u32, buf: &[u8]) {
        let mut page = addr & !0xfff;
        while page < addr.saturating_add(buf.len() as u32) {
            self.1.note_write(page);
            page += 0x1000;
        }
        let start = (addr as usize).min(self.0.len());
        let n = buf.len().min(self.0.len() - start);
        self.0[start..start + n].copy_from_slice(&buf[..n]);
    }
}

impl sound::DmaMemory for RamDma<'_> {
    fn read_phys(&mut self, addr: u32, buf: &mut [u8]) {
        ide::DmaMemory::read_phys(self, addr, buf)
    }

    fn write_phys(&mut self, addr: u32, buf: &[u8]) {
        ide::DmaMemory::write_phys(self, addr, buf)
    }
}

impl net::DmaMemory for RamDma<'_> {
    fn read_phys(&mut self, addr: u64, buf: &mut [u8]) {
        match u32::try_from(addr) {
            Ok(a) => ide::DmaMemory::read_phys(self, a, buf),
            Err(_) => buf.fill(0xff),
        }
    }

    fn write_phys(&mut self, addr: u64, buf: &[u8]) {
        if let Ok(a) = u32::try_from(addr) {
            ide::DmaMemory::write_phys(self, a, buf)
        }
    }
}

/// What a card sees while the guest has bus mastering turned off.
struct NoDma;

impl net::DmaMemory for NoDma {
    fn read_phys(&mut self, _addr: u64, buf: &mut [u8]) {
        buf.fill(0xff);
    }

    fn write_phys(&mut self, _addr: u64, _buf: &[u8]) {}
}

impl usb::DmaMemory for RamDma<'_> {
    fn read_phys(&mut self, addr: u32, buf: &mut [u8]) {
        ide::DmaMemory::read_phys(self, addr, buf)
    }

    fn write_phys(&mut self, addr: u32, buf: &[u8]) {
        ide::DmaMemory::write_phys(self, addr, buf)
    }
}

impl Bus for Board {
    #[inline]
    fn read8(&mut self, addr: u32) -> u8 {
        if self.plain_ram(addr, 1) {
            return self.ram[addr as usize];
        }
        self.read_slow(addr)
    }

    #[inline]
    fn write8(&mut self, addr: u32, value: u8) {
        if self.plain_ram(addr, 1) {
            self.code_watch.note_write(addr);
            self.ram[addr as usize] = value;
            return;
        }
        self.write_slow(addr, value)
    }

    #[inline]
    fn read16(&mut self, addr: u32) -> u16 {
        if self.plain_ram(addr, 2) {
            let a = addr as usize;
            return u16::from_le_bytes([self.ram[a], self.ram[a + 1]]);
        }
        if self.is_mmio(addr) {
            return self.mmio_read(addr, 2) as u16;
        }
        u16::from_le_bytes([self.read_slow(addr), self.read_slow(addr.wrapping_add(1))])
    }

    #[inline]
    fn read32(&mut self, addr: u32) -> u32 {
        if self.plain_ram(addr, 4) {
            let a = addr as usize;
            return u32::from_le_bytes(self.ram[a..a + 4].try_into().unwrap());
        }
        if addr & 3 == 0
            && let Some(v) = self.apic_read(addr)
        {
            return v;
        }
        if self.is_mmio(addr) {
            return self.mmio_read(addr, 4);
        }
        let b = [0, 1, 2, 3].map(|i| self.read_slow(addr.wrapping_add(i)));
        u32::from_le_bytes(b)
    }

    #[inline]
    fn write16(&mut self, addr: u32, value: u16) {
        if self.plain_ram(addr, 2) {
            self.code_watch.note_write(addr);
            self.code_watch.note_write(addr + 1);
            let a = addr as usize;
            self.ram[a..a + 2].copy_from_slice(&value.to_le_bytes());
            return;
        }
        if self.is_mmio(addr) {
            return self.mmio_write(addr, 2, value as u32);
        }
        for (i, b) in value.to_le_bytes().into_iter().enumerate() {
            self.write_slow(addr.wrapping_add(i as u32), b);
        }
    }

    #[inline]
    fn write32(&mut self, addr: u32, value: u32) {
        if self.plain_ram(addr, 4) {
            self.code_watch.note_write(addr);
            self.code_watch.note_write(addr + 3);
            let a = addr as usize;
            self.ram[a..a + 4].copy_from_slice(&value.to_le_bytes());
            return;
        }
        if self.apic_write(addr, value, 4) {
            return;
        }
        if self.is_mmio(addr) {
            return self.mmio_write(addr, 4, value);
        }
        for (i, b) in value.to_le_bytes().into_iter().enumerate() {
            self.write_slow(addr.wrapping_add(i as u32), b);
        }
    }

    fn io_read(&mut self, port: u16, size: u8) -> u32 {
        if matches!(port, 0x1ce..=0x1cf | 0x3b0..=0x3df) {
            let now = self.now_ns();
            let v = match &mut self.display {
                Display::Std(vga) => vga.io_read(port, size, now),
                Display::Radeon(r) => {
                    r.set_time(now);
                    r.vga_io_read(port, size)
                }
            };
            if let Some(v) = v {
                return v;
            }
        }
        if let Display::Radeon(r) = &mut self.display
            && let Some(base) = self.pci[DISPLAY].1.io_bar(1)
            && (base..base.wrapping_add(radeon::IO_SIZE as u16)).contains(&port)
        {
            r.set_time(self.clock_base + self.start.elapsed().as_nanos() as u64);
            return r.io_read(port - base, size);
        }
        if let Some(base) = self.pci[UHCI].1.io_bar(4)
            && (base..base + UHCI_PORTS).contains(&port)
        {
            return self.uhci.read(port - base, size);
        }
        if let Some(base) = self.ac97_bar(0)
            && (base..base + ac97::NAM_LEN).contains(&port)
        {
            return self.sound.as_ref().unwrap().1.shared.with(|a| a.ac97().nam_read(port - base, size));
        }
        if let Some(base) = self.ac97_bar(1)
            && (base..base + ac97::NABM_LEN).contains(&port)
        {
            return self.sound.as_ref().unwrap().1.shared.with(|a| a.ac97().nabm_read(port - base, size));
        }
        if let Some(base) = pm::io_base(&self.pci[PM].1)
            && (base..base + pm::IO_LEN).contains(&port)
        {
            let off = port - base;
            if (pm::reg::PM_TMR..pm::reg::PM_TMR + 4).contains(&off)
                && let Some((_, mul, add)) = self.pm_timer()
            {
                let v = self.pm_timer_now(mul, add) >> (8 * (off - pm::reg::PM_TMR));
                return v & (u32::MAX >> (32 - 8 * size as u32));
            }
            let now = self.now_ns();
            return self.pm.read(off, size, now);
        }
        if let Some(base) = pm::smbus_base(&self.pci[PM].1)
            && (base..base + pm::SMBUS_LEN).contains(&port)
        {
            return (0..size as u16).fold(0, |v, i| v | (self.pm.smbus_read(port - base + i) as u32) << (8 * i));
        }
        if let Some(at) = self.nic_port(port) {
            return self.nic_read(at, size);
        }
        if (battery::BASE..battery::BASE + battery::LEN).contains(&port) {
            return self.power.read(port - battery::BASE, size);
        }
        self.ide.set_bus_master_base(self.pci[IDE].1.io_bar(4));
        self.poll_ide();
        if let Some(v) = self.ide.io_read(port, size) {
            self.sync_ide();
            return v;
        }
        match port {
            0xcf8 if size == 4 => return self.pci_addr,
            0xcfc..=0xcff => {
                let off = (self.pci_addr & 0xfc) as usize + (port - 0xcfc) as usize;
                return match self.pci_function() {
                    Some(f) => self.pci[f].1.read(off, size as usize),
                    None => u32::MAX >> (32 - 8 * size as u32),
                };
            }
            _ => {}
        }
        let mut v = 0;
        for i in 0..size as u16 {
            v |= (self.io_read8(port.wrapping_add(i)) as u32) << (8 * i);
        }
        v
    }

    fn io_write(&mut self, port: u16, size: u8, value: u32) {
        let ours = match &mut self.display {
            Display::Std(vga) => vga.io_write(port, size, value),
            Display::Radeon(r) => {
                if let Some(base) = self.pci[DISPLAY].1.io_bar(1)
                    && (base..base.wrapping_add(radeon::IO_SIZE as u16)).contains(&port)
                {
                    r.set_time(self.clock_base + self.start.elapsed().as_nanos() as u64);
                    return self.radeon_write(|r, bus| r.io_write(port - base, size, value, bus));
                }
                matches!(port, 0x1ce..=0x1cf | 0x3b0..=0x3df) && r.vga_io_write(port, size, value)
            }
        };
        if ours {
            return;
        }
        if let Some(base) = self.pci[UHCI].1.io_bar(4)
            && (base..base + UHCI_PORTS).contains(&port)
        {
            let now = self.now_ns();
            self.uhci.write(port - base, size, value, now);
            self.sync_pci_irqs();
            return;
        }
        if let Some(base) = self.ac97_bar(0)
            && (base..base + ac97::NAM_LEN).contains(&port)
        {
            self.sound.as_ref().unwrap().1.shared.with(|a| a.ac97().nam_write(port - base, size, value));
            return;
        }
        if let Some(base) = self.ac97_bar(1)
            && (base..base + ac97::NABM_LEN).contains(&port)
        {
            let dma = &mut RamDma(&mut self.ram[..], &mut self.code_watch);
            self.sound.as_ref().unwrap().1.shared.with(|a| a.ac97().nabm_write(port - base, size, value, dma));
            self.sync_pci_irqs();
            return;
        }
        if let Some(base) = pm::io_base(&self.pci[PM].1)
            && (base..base + pm::IO_LEN).contains(&port)
        {
            let now = self.now_ns();
            self.pm.write(port - base, size, value, now);
            self.sync_sci();
            return;
        }
        if let Some(base) = pm::smbus_base(&self.pci[PM].1)
            && (base..base + pm::SMBUS_LEN).contains(&port)
        {
            for i in 0..size as u16 {
                self.pm.smbus_write(port - base + i, (value >> (8 * i)) as u8);
            }
            return;
        }
        if let Some(at) = self.nic_port(port) {
            return self.nic_write(at, size, value);
        }
        if (battery::BASE..battery::BASE + battery::LEN).contains(&port) {
            self.power.write(port - battery::BASE, size, value);
            return;
        }
        self.ide.set_bus_master_base(self.pci[IDE].1.io_bar(4));
        if self.ide.io_write(port, size, value, &mut RamDma(&mut self.ram[..], &mut self.code_watch)) {
            self.sync_ide();
            return;
        }
        match port {
            0xcf8 if size == 4 => {
                self.pci_addr = value;
                return;
            }
            0xcfc..=0xcff => {
                let off = (self.pci_addr & 0xfc) as usize + (port - 0xcfc) as usize;
                if let Some(f) = self.pci_function() {
                    self.pci[f].1.write(off, size as usize, value);
                    if f == HOST && self.chipset == Chipset::I440bx {
                        pci::i440bx_update(&mut self.pci[HOST].1);
                        self.gtlb_epoch += 1;
                    }
                    if f == DISPLAY {
                        self.sync_display_bars();
                    }
                }
                self.sync_pci_irqs();
                return;
            }
            fw_cfg::PORT_SELECTOR if size == 2 => {
                self.fw_cfg.write_selector(value as u16);
                return;
            }
            _ => {}
        }
        for i in 0..size as u16 {
            self.io_write8(port.wrapping_add(i), (value >> (8 * i)) as u8);
        }
    }

    fn intr(&mut self) -> bool {
        match &self.lapic {
            Some(l) if l.hw_enabled() => (l.accepts_pic() && self.pic.intr()) || l.pending().is_some(),
            _ => self.pic.intr(),
        }
    }

    fn rdmsr(&mut self, msr: u32) -> Option<u64> {
        let l = self.lapic.as_ref()?;
        (msr == apic::msr::APIC_BASE).then(|| l.msr())
    }

    fn wrmsr(&mut self, msr: u32, value: u64) -> bool {
        match self.lapic.as_mut() {
            Some(l) if msr == apic::msr::APIC_BASE => {
                l.set_msr(value);
                true
            }
            _ => false,
        }
    }

    fn apic_present(&self) -> bool {
        self.lapic.as_ref().is_some_and(|l| l.hw_enabled())
    }

    fn apic_page(&self) -> Option<u32> {
        self.lapic.as_ref().filter(|l| l.hw_enabled()).map(|l| l.base())
    }

    fn apic_tpr(&self) -> u8 {
        self.lapic.as_ref().map_or(0, |l| l.tpr())
    }

    fn set_apic_tpr(&mut self, tpr: u8) {
        if let Some(l) = self.lapic.as_mut() {
            l.set_tpr(tpr);
        }
    }

    fn tpr_threshold(&self) -> u8 {
        self.lapic.as_ref().map_or(0, |l| l.tpr_threshold())
    }

    fn watch_code_page(&mut self, addr: u32) {
        let page = (addr >> 12) as usize;
        if let Some(word) = self.code_watch.bits.get_mut(page >> 6) {
            *word |= 1 << (page & 63);
        }
    }

    // The 82443BX caches GATT entries in its GTLB and only rereads them once
    // software clears AGPCTRL.GTLB_EN (datasheet 3.3.34). Linux's intel-agp
    // does that after every GATT update (intel_tlbflush), so translations
    // stay valid until the next host bridge configuration write, and while
    // the GTLB is off nothing may be cached at all.
    fn aperture_page(&mut self, addr: u32) -> Option<u32> {
        if self.pci[HOST].1.read(pci::bx::AGPCTRL, 4) & pci::bx::GTLB_ENABLE == 0 {
            return None;
        }
        let page = self.gart(addr & !0xfff)?;
        self.plain_ram(page, 0x1000).then_some(page)
    }

    fn aperture_epoch(&self) -> u64 {
        self.gtlb_epoch
    }

    fn a20(&self) -> bool {
        self.a20_enabled()
    }

    fn take_written_code_pages(&mut self) -> Vec<u32> {
        std::mem::take(&mut self.code_watch.written)
    }

    /// 8259 interrupts come first, as in QEMU's apic_get_interrupt: ExtINT
    /// ignores the APIC's priorities.
    fn inta(&mut self) -> u8 {
        if let Some(l) = self.lapic.as_mut()
            && l.hw_enabled()
            && !(l.accepts_pic() && self.pic.intr())
        {
            return l.ack();
        }
        self.pic.inta()
    }
}

const TRANSLATION_NONE: u8 = 0;
const TRANSLATION_LBA: u8 = 1;

// After QEMU's hd_geometry_guess (hw/block/hd-geometry.c, Fabrice Bellard, Markus
// Armbruster), minus its 16383-cylinder cap: 16-head tables on 8 GB disks stay untranslated.
fn disk_translation(mbr: &[u8; 512], len: u64) -> u8 {
    let sectors = len / 512;
    if mbr[510..] == [0x55, 0xaa] {
        for p in mbr[446..510].chunks(16) {
            let (end_head, end_sector) = (p[5] as u64, (p[6] & 63) as u64);
            let size = u32::from_le_bytes(p[12..16].try_into().unwrap());
            if size == 0 || end_head == 0 || end_sector == 0 {
                continue;
            }
            if sectors >= (end_head + 1) * end_sector {
                return if end_head >= 16 { TRANSLATION_LBA } else { TRANSLATION_NONE };
            }
        }
    }
    if sectors > 1024 * 16 * 63 { TRANSLATION_LBA } else { TRANSLATION_NONE }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn board() -> Board {
        Board::new(Config {
            ram_bytes: 1 << 20,
            bios: vec![0; 0x2_0000],
            vgabios: None,
            apic: true,
            chipset: Chipset::I440fx,
            ide: IdeModel::Piix3,
            gpu: Gpu::StdVga,
            power: battery::Power::default(),
            hpet: false,
            smc_osk: None,
            usb_keyboard: false,
        })
    }

    #[test]
    fn a_disk_attached_as_the_primary_slave_answers_identify() {
        let path = std::env::temp_dir().join(format!("pcslop-hdb-{}.img", std::process::id()));
        std::fs::write(&path, vec![0u8; 1 << 20]).unwrap();
        let mut b = board();
        b.attach_disk_at(path.to_str().unwrap(), 1).unwrap();
        b.io_write(0x1f6, 1, 0xb0);
        b.io_write(0x1f7, 1, 0xec);
        let status = b.io_read(0x1f7, 1);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(status & 0x09, 0x08, "the slave must hand over IDENTIFY data, or the guest never sees the second disk: status {status:#x}");
    }

    fn mbr_ending_on_head(end_head: u8) -> [u8; 512] {
        let mut mbr = [0u8; 512];
        mbr[446 + 4] = 0x07;
        mbr[446 + 5] = end_head;
        mbr[446 + 6] = 0xff;
        mbr[446 + 7] = 0xff;
        mbr[446 + 12..446 + 16].copy_from_slice(&1_000_000u32.to_le_bytes());
        mbr[510] = 0x55;
        mbr[511] = 0xaa;
        mbr
    }

    #[test]
    fn disk_translation_follows_the_partition_table_or_the_disk_size() {
        const GIB4: u64 = 4 << 30;
        assert_eq!(disk_translation(&[0; 512], GIB4), TRANSLATION_LBA, "a blank disk past 504 MB");
        assert_eq!(disk_translation(&[0; 512], 100 << 20), TRANSLATION_NONE, "a blank disk within 1024 cylinders");
        assert_eq!(disk_translation(&mbr_ending_on_head(15), GIB4), TRANSLATION_NONE, "partitioned with 16 heads");
        assert_eq!(disk_translation(&mbr_ending_on_head(254), GIB4), TRANSLATION_LBA, "partitioned with 255 heads");
        assert_eq!(disk_translation(&mbr_ending_on_head(15), 8 << 30), TRANSLATION_NONE, "16 heads past 16383 cylinders");
    }

    #[test]
    fn the_cmos_tells_seabios_each_disks_translation() {
        let dir = std::env::temp_dir();
        let (a, b_) = (dir.join(format!("pcslop-tr0-{}.img", std::process::id())), dir.join(format!("pcslop-tr1-{}.img", std::process::id())));
        let mut big = vec![0u8; 512];
        big.resize(1 << 20, 0);
        std::fs::write(&a, &big).unwrap();
        std::fs::File::create(&b_).unwrap().set_len(4 << 30).unwrap();
        let mut b = board();
        b.attach_disk_at(a.to_str().unwrap(), 0).unwrap();
        b.attach_disk_at(b_.to_str().unwrap(), 1).unwrap();
        std::fs::remove_file(&a).unwrap();
        std::fs::remove_file(&b_).unwrap();
        assert_eq!(b.rtc.ram[0x39], TRANSLATION_LBA << 2);
    }

    #[test]
    fn the_pm_timer_reads_the_formula_translated_code_uses_at_3_58_mhz() {
        let mut b = board();
        assert_eq!(b.pm_timer(), None);
        b.pci[PM].1.write(pm::PMBA, 4, acpi::PM_BASE as u32 | 1);
        b.pci[PM].1.write(pm::PMREGMISC, 1, 1);
        let (port, mul, add) = b.pm_timer().unwrap();
        assert_eq!(port, acpi::PM_BASE + pm::reg::PM_TMR);
        let formula = || (((x86::cpu::host_ticks() as u128 * mul as u128) >> 64) as u64).wrapping_add(add) & 0xff_ffff;
        let (before, read, after) = (formula(), b.io_read(port, 4) as u64, formula());
        assert!((read.wrapping_sub(before) & 0xff_ffff) <= (after.wrapping_sub(before) & 0xff_ffff));
        let t = std::time::Instant::now();
        let first = b.io_read(port, 4);
        std::thread::sleep(std::time::Duration::from_millis(20));
        let ticks = (b.io_read(port, 4).wrapping_sub(first) & 0xff_ffff) as f64;
        let hz = ticks / t.elapsed().as_secs_f64();
        assert!((3.4e6..3.7e6).contains(&hz), "XP takes the PM timer to tick at 3.579545 MHz, not {hz} Hz");
    }

    #[test]
    fn a_battery_change_raises_the_sci_through_gpe0_and_shows_in_the_window() {
        let mut b = board();
        b.pci[PM].1.write(pm::PMBA, 4, acpi::PM_BASE as u32 | 1);
        b.pci[PM].1.write(pm::PMREGMISC, 1, 1);
        let gpe0_en = acpi::PM_BASE + pm::reg::GPE0_EN;
        b.io_write(gpe0_en, 1, 1 << pm::GPE_BATTERY);
        b.set_power(battery::Power { ac_online: false, battery: Some(battery::Battery::fake(42, false)) });
        assert!(b.sci);
        let window = |r| battery::BASE + r;
        assert_eq!(b.io_read(window(battery::reg::STATUS), 4), battery::status::BATTERY_PRESENT);
        assert_eq!(b.io_read(window(battery::reg::EVENTS), 4), battery::event::AC | battery::event::BATTERY_STATUS | battery::event::BATTERY_INFO);
    }

    #[test]
    fn timer_through_io_apic_is_not_held_back_by_an_unreachable_pic() {
        let mut b = board();
        for (port, v) in [(0x20, 0x11), (0x21, 0x08), (0x21, 0x04), (0x21, 0x01), (0x21, 0x00)] {
            b.io_write(port, 1, v);
        }
        b.write32(apic::DEFAULT_BASE + apic::reg::SVR, 0x1ff);
        b.write32(ioapic::BASE, 0x10 + 2 * IRQ0_PIN as u32);
        b.write32(ioapic::BASE + 0x10, 0x30);
        b.pulse_irq(0);
        assert!(b.irq0_waiting());
        assert!(b.intr());
        assert_eq!(b.inta(), 0x30);
        assert!(b.pic.requested(0), "the 8259 latched IRQ 0 but LINT0 is masked");
        assert!(!b.irq0_waiting());
    }

    #[test]
    fn pic_reaches_the_cpu_through_lint0_as_extint() {
        let mut b = board();
        for (port, v) in [(0x20, 0x11), (0x21, 0x08), (0x21, 0x04), (0x21, 0x01), (0x21, 0x00)] {
            b.io_write(port, 1, v);
        }
        b.pulse_irq(1);
        assert!(!b.intr());
        b.write32(apic::DEFAULT_BASE + apic::reg::SVR, 0x1ff);
        b.write32(apic::DEFAULT_BASE + apic::reg::LVT_LINT0, 0x8700);
        assert!(b.intr());
        assert_eq!(b.inta(), 0x09);
    }

    fn pci_write(b: &mut Board, dev: u32, off: u32, v: u32) {
        b.io_write(0xcf8, 4, 0x8000_0000 | dev << 11 | off);
        b.io_write(0xcfc, 4, v);
    }

    #[test]
    fn ich2_ac97_model_reports_the_ich2_id() {
        let mut b = board();
        b.add_ac97(Ac97Model::Ich2, Box::new(ac97::NullOut));
        b.io_write(0xcf8, 4, 0x8000_0000 | 4 << 11);
        assert_eq!(b.io_read(0xcfc, 4), 0x2445_8086);
    }

    /// AC'97 playing a two-frame buffer that interrupts on PIRQD (IRQ 11);
    /// it finishes on the first tick after a millisecond.
    fn ac97_playing_short_buffer() -> Board {
        let mut b = board();
        b.add_ac97(Ac97Model::Ich, Box::new(ac97::NullOut));
        pci_write(&mut b, 4, 0x10, 0xc000);
        pci_write(&mut b, 4, 0x14, 0xc100);
        pci_write(&mut b, 4, 0x04, 5);
        b.io_write(0xcf8, 4, 0x8000_0000 | 1 << 11 | pci::PIRQRC as u32);
        b.io_write(0xcfc + 3, 1, 11);
        b.write32(0x1000, 0x2000);
        b.write32(0x1004, ac97::BD_IOC | 4);
        b.io_write(0xc000 + ac97::codec::reg::MASTER_VOLUME as u16, 2, 0);
        b.io_write(0xc100 + ac97::PCM_OUT + ac97::bm::BDBAR, 4, 0x1000);
        b.io_write(0xc100 + ac97::PCM_OUT + ac97::bm::CR, 1, (ac97::cr::RPBM | ac97::cr::IOCE) as u32);
        b.tick();
        std::thread::sleep(std::time::Duration::from_millis(1));
        b
    }

    #[test]
    fn ac97_interrupt_reaches_the_8259_through_its_pirq() {
        let mut b = ac97_playing_short_buffer();
        let slave_irr = |b: &Board| b.pic.registers()[1].0;
        assert_eq!(slave_irr(&b), 0);
        b.tick();
        assert_eq!(slave_irr(&b), 1 << (11 - 8));
    }

    #[test]
    fn ac97_interrupt_reaches_the_io_apic_on_pirqd() {
        let mut b = ac97_playing_short_buffer();
        b.write32(apic::DEFAULT_BASE + apic::reg::SVR, 0x1ff);
        b.write32(ioapic::BASE, 0x10 + 2 * (PIRQ_PIN as u32 + 3));
        b.write32(ioapic::BASE + 0x10, 0x8000 | 0x45);
        b.tick();
        assert_eq!(b.inta(), 0x45);
    }

    #[test]
    fn the_sound_card_thread_raises_the_interrupt_and_wakes_the_cpu_without_ticks() {
        let mut b = ac97_playing_short_buffer();
        let (tx, rx) = std::sync::mpsc::channel();
        let tx = std::sync::Mutex::new(tx);
        b.start_audio_thread(Box::new(move || {
            let _ = tx.lock().unwrap().send(());
        }));
        rx.recv_timeout(std::time::Duration::from_secs(5)).expect("no wakeup");
        let slave_irr = |b: &Board| b.pic.registers()[1].0;
        assert_eq!(slave_irr(&b), 0, "the PIC hears of it on the next tick");
        b.tick();
        assert_eq!(slave_irr(&b), 1 << (11 - 8));
    }

    #[test]
    fn a_snapshot_taken_while_the_sound_card_thread_runs_restores() {
        let mut b = ac97_playing_short_buffer();
        b.start_audio_thread(Box::new(|| {}));
        std::thread::sleep(std::time::Duration::from_millis(5));
        let mut w = snapshot::Writer::new();
        b.save_devices(&mut w).unwrap();
        let saved = w.buf;
        let mut c = ac97_playing_short_buffer();
        c.start_audio_thread(Box::new(|| {}));
        c.load_devices(&mut snapshot::Reader::new(&saved)).unwrap();
        c.tick();
        assert_eq!(c.pic.registers()[1].0, 1 << (11 - 8), "the finished buffer's interrupt comes back");
    }

    #[test]
    fn board_has_no_sound_card_unless_one_is_added() {
        let mut b = board();
        b.io_write(0xcf8, 4, 0x8000_0000 | 4 << 11);
        assert_eq!(b.io_read(0xcfc, 4), u32::MAX);
        b.add_ac97(Ac97Model::Ich, Box::new(ac97::NullOut));
        assert_eq!(b.io_read(0xcfc, 4), 0x2415_8086);
    }

    const HDA_BAR: u32 = 0xfebf_0000;

    /// A board whose HD Audio controller is playing a two-frame buffer
    /// marked for an interrupt, with PIRQD routed to IRQ 11. It finishes on
    /// the first tick after a millisecond.
    fn hda_playing_short_buffer() -> Board {
        let mut b = board();
        b.add_hda(Box::new(sound::NullOut));
        pci_write(&mut b, 4, 0x10, HDA_BAR);
        pci_write(&mut b, 4, 0x04, 6);
        b.io_write(0xcf8, 4, 0x8000_0000 | 1 << 11 | pci::PIRQRC as u32);
        b.io_write(0xcfc + 3, 1, 11);
        let sd4 = HDA_BAR + hda::reg::SD0 + 4 * hda::reg::SD_LEN;
        b.write32(HDA_BAR + hda::reg::GCTL, hda::GCTL_CRST);
        b.write32(HDA_BAR + hda::reg::INTCTL, hda::INT_GIE | 1 << 4);
        b.write32(HDA_BAR + hda::reg::ICOI, 0x02 << 20 | hda::codec::verb::SET_CONVERTER_STREAM << 8 | 1 << 4);
        b.write32(HDA_BAR + hda::reg::ICIS, hda::ICIS_ICB as u32);
        b.write32(0x1000, 0x2000);
        b.write32(0x1008, 8);
        b.write32(0x100c, hda::BD_IOC);
        b.write32(sd4 + hda::sd::BDPL, 0x1000);
        b.write32(sd4 + hda::sd::CBL, 8);
        b.write32(sd4 + hda::sd::FIFOS, 0x0011 << 16);
        b.write32(sd4 + hda::sd::CTL, 1 << hda::ctl::STRM_SHIFT | hda::ctl::IOCE | hda::ctl::RUN);
        b.tick();
        std::thread::sleep(std::time::Duration::from_millis(1));
        b
    }

    #[test]
    fn hda_sits_in_the_sound_slot_as_an_audio_device_with_a_memory_bar() {
        let mut b = board();
        b.add_hda(Box::new(sound::NullOut));
        assert_eq!(pci_read(&mut b, 4, 0), 0x27d8_8086);
        assert_eq!(pci_read(&mut b, 4, 0x08) >> 8, 0x04_03_00);
        pci_write(&mut b, 4, 0x10, u32::MAX);
        assert_eq!(pci_read(&mut b, 4, 0x10), !(hda::MMIO_LEN - 1));
    }

    #[test]
    fn hda_registers_answer_through_the_memory_bar() {
        let mut b = hda_playing_short_buffer();
        assert_eq!(b.read32(HDA_BAR + hda::reg::GCAP) & 0xffff, 0x4401);
        assert_eq!(b.read32(HDA_BAR + hda::reg::IRII), 0, "the converter verb answered");
    }

    #[test]
    fn hda_interrupt_reaches_the_8259_through_its_pirq() {
        let mut b = hda_playing_short_buffer();
        let slave_irr = |b: &Board| b.pic.registers()[1].0;
        assert_eq!(slave_irr(&b), 0);
        b.tick();
        assert_eq!(slave_irr(&b), 1 << (11 - 8));
    }

    #[test]
    fn an_hda_snapshot_restores_the_finished_buffer() {
        let mut b = hda_playing_short_buffer();
        b.tick();
        let mut w = snapshot::Writer::new();
        b.save_devices(&mut w).unwrap();
        let saved = w.buf;
        let mut c = hda_playing_short_buffer();
        c.load_devices(&mut snapshot::Reader::new(&saved)).unwrap();
        c.tick();
        assert_eq!(c.pic.registers()[1].0, 1 << (11 - 8));
    }

    #[test]
    fn an_ac97_snapshot_does_not_load_into_an_hda_board() {
        let mut b = ac97_playing_short_buffer();
        let mut w = snapshot::Writer::new();
        b.save_devices(&mut w).unwrap();
        let saved = w.buf;
        let mut c = hda_playing_short_buffer();
        assert!(c.load_devices(&mut snapshot::Reader::new(&saved)).is_err());
    }

    struct Silent;

    impl net::Backend for Silent {
        fn send(&mut self, _frame: &[u8]) {}
        fn recv(&mut self) -> Option<Vec<u8>> {
            None
        }
    }

    fn pci_write_sized(b: &mut Board, dev: u32, reg: u32, size: u8, v: u32) {
        b.io_write(0xcf8, 4, 0x8000_0000 | dev << 11 | (reg & !3));
        b.io_write(0xcfc + (reg & 3) as u16, size, v);
    }

    fn pci_read(b: &mut Board, dev: u32, reg: u32) -> u32 {
        b.io_write(0xcf8, 4, 0x8000_0000 | dev << 11 | reg);
        b.io_read(0xcfc, 4)
    }

    /// A board with the card's BARs at I/O 0xc100 and 0xfebf1000, as SeaBIOS
    /// would place them, and PIRQC routed to IRQ 11.
    fn board_with_nic() -> Board {
        let mut b = board();
        b.attach_nic(nic::Model::Rtl8139, net::DEFAULT_MAC, Box::new(Silent)).unwrap();
        pci_write_sized(&mut b, 3, 0x10, 4, 0xc100);
        pci_write_sized(&mut b, 3, 0x14, 4, 0xfebf_1000);
        pci_write_sized(&mut b, 3, 0x04, 2, 0x07);
        pci_write_sized(&mut b, 1, pci::PIRQRC as u32 + 2, 1, 11);
        b
    }

    #[test]
    fn nic_is_absent_unless_attached() {
        let mut b = board();
        assert_eq!(pci_read(&mut b, 3, 0), 0xffff_ffff);
    }

    #[test]
    fn nic_sits_at_slot_3_with_an_io_and_a_memory_bar() {
        let mut b = board();
        b.attach_nic(nic::Model::Rtl8139, net::DEFAULT_MAC, Box::new(Silent)).unwrap();
        assert_eq!(pci_read(&mut b, 3, 0), 0x8139_10ec);
        assert_eq!(pci_read(&mut b, 3, 0x08), 0x0200_0020);
        assert_eq!(pci_read(&mut b, 3, 0x3c) >> 8 & 0xff, 1, "INTA#");
        pci_write_sized(&mut b, 3, 0x10, 4, 0xffff_ffff);
        pci_write_sized(&mut b, 3, 0x14, 4, 0xffff_ffff);
        assert_eq!(pci_read(&mut b, 3, 0x10), 0xffff_ff01);
        assert_eq!(pci_read(&mut b, 3, 0x14), 0xffff_ff00);
    }

    #[test]
    fn added_serial_ports_answer_at_com2_and_com3_only() {
        let mut b = board();
        b.add_serial_port(Box::new(std::io::sink())).unwrap();
        b.add_serial_port(Box::new(std::io::sink())).unwrap();
        for (base, present) in [(0x3f8, true), (0x2f8, true), (0x3e8, true), (0x2e8, false)] {
            b.io_write(base + 7, 1, 0x5a);
            assert_eq!(b.io_read(base + 7, 1) == 0x5a, present, "scratch register at {base:#x}");
        }
        b.add_serial_port(Box::new(std::io::sink())).unwrap();
        assert!(b.add_serial_port(Box::new(std::io::sink())).is_err());
    }

    #[test]
    fn com3_input_raises_irq_4() {
        let mut b = board();
        b.add_serial_port(Box::new(std::io::sink())).unwrap();
        b.add_serial_port(Box::new(std::io::sink())).unwrap();
        b.io_write(0x3e8 + 1, 1, 0x01);
        b.io_write(0x3e8 + 4, 1, 0x08);
        b.serial_input(2, b"x");
        assert!(b.pic.registers()[0].0 & 1 << 4 != 0);
        assert_eq!(b.io_read(0x3e8, 1), u32::from(b'x'));
    }

    #[test]
    fn further_nics_take_the_next_free_slots() {
        let mut b = board();
        for _ in 0..3 {
            b.attach_nic(nic::Model::Rtl8139, net::DEFAULT_MAC, Box::new(Silent)).unwrap();
        }
        for dev in [3, 5, 6] {
            assert_eq!(pci_read(&mut b, dev, 0), 0x8139_10ec, "slot {dev} holds no card");
        }
        assert_eq!(pci_read(&mut b, 4, 0), 0xffff_ffff);
    }

    #[test]
    fn each_nic_answers_at_its_own_bar() {
        let mut b = board_with_nic();
        b.attach_nic(nic::Model::Rtl8139, [2, 0, 0, 0, 0, 9], Box::new(Silent)).unwrap();
        pci_write_sized(&mut b, 5, 0x10, 4, 0xc200);
        pci_write_sized(&mut b, 5, 0x04, 2, 0x07);
        assert_eq!(b.io_read(0xc100, 1), 0x52);
        assert_eq!(b.io_read(0xc200, 1), 0x02);
    }

    #[test]
    fn nic_registers_answer_through_both_bars() {
        let mut b = board_with_nic();
        assert_eq!(b.io_read(0xc100, 4), u32::from_le_bytes([0x52, 0x54, 0x00, 0x12]));
        assert_eq!(b.read16(0xfebf_1004), 0x5634);
        b.write32(0xfebf_1030, 0x0012_3400);
        assert_eq!(b.io_read(0xc130, 4), 0x0012_3400, "a 32-bit MMIO write reaches RxBuf whole");
    }

    #[test]
    fn nic_interrupt_reaches_irq_11_through_pirqc() {
        let mut b = board_with_nic();
        for (port, v) in [
            (0x20, 0x11),
            (0x21, 0x08),
            (0x21, 0x04),
            (0x21, 0x01),
            (0x21, 0x00),
            (0xa0, 0x11),
            (0xa1, 0x70),
            (0xa1, 0x02),
            (0xa1, 0x01),
            (0xa1, 0x00),
        ] {
            b.io_write(port, 1, v);
        }
        b.io_write(0x4d1, 1, 0x08);
        b.write32(apic::DEFAULT_BASE + apic::reg::SVR, 0x1ff);
        b.write32(apic::DEFAULT_BASE + apic::reg::LVT_LINT0, 0x8700);
        b.io_write(0xc137, 1, 0x0c);
        b.io_write(0xc13c, 2, 0x0004);
        b.io_write(0xc120, 4, 0x2000);
        b.io_write(0xc110, 4, 60);
        let irr11 = |b: &Board| b.pic.registers()[1].0 & 1 << 3 != 0;
        assert!(irr11(&b));
        assert_eq!(b.inta(), 0x73);
        b.io_write(0xc13e, 2, 0x0004);
        assert!(!irr11(&b));
    }

    #[test]
    fn nic_interrupt_reaches_io_apic_input_18() {
        let mut b = board_with_nic();
        b.write32(apic::DEFAULT_BASE + apic::reg::SVR, 0x1ff);
        b.write32(ioapic::BASE, 0x10 + 2 * (PIRQ_PIN as u32 + 2));
        b.write32(ioapic::BASE + 0x10, 0x8000 | 0x42);
        b.io_write(0xc137, 1, 0x0c);
        b.io_write(0xc13c, 2, 0x0004);
        b.io_write(0xc120, 4, 0x2000);
        b.io_write(0xc110, 4, 60);
        assert!(b.intr());
        assert_eq!(b.inta(), 0x42);
        b.io_write(0xc13e, 2, 0x0004);
        b.write32(apic::DEFAULT_BASE + apic::reg::EOI, 0);
        assert!(!b.intr());
    }

    #[test]
    fn level_triggered_pci_interrupt_repeats_after_eoi_while_asserted() {
        let mut b = board();
        b.write32(apic::DEFAULT_BASE + apic::reg::SVR, 0x1ff);
        b.write32(ioapic::BASE, 0x10 + 2 * 11);
        b.write32(ioapic::BASE + 0x10, 0x8000 | 0x41);
        b.set_irq(11, true);
        assert_eq!(b.inta(), 0x41);
        assert!(!b.intr());
        b.write32(apic::DEFAULT_BASE + apic::reg::EOI, 0);
        assert_eq!(b.inta(), 0x41);
        b.set_irq(11, false);
        b.write32(apic::DEFAULT_BASE + apic::reg::EOI, 0);
        assert!(!b.intr());
    }

    #[test]
    fn reset_keeps_apic_access_counters_running() {
        let mut b = board();
        b.write32(apic::DEFAULT_BASE + apic::reg::TPR, 0x20);
        b.reset();
        b.write32(apic::DEFAULT_BASE + apic::reg::TPR, 0x20);
        assert_eq!(b.lapic.as_ref().unwrap().stats.tpr_writes, 2);
    }

    fn bx_board() -> Board {
        Board::new(Config {
            ram_bytes: 64 << 20,
            bios: vec![0; 0x2_0000],
            vgabios: None,
            apic: true,
            power: battery::Power::default(),
            chipset: Chipset::I440bx,
            ide: IdeModel::Piix3,
            gpu: Gpu::Radeon { rom: vec![0x55, 0xaa], trace: None, metal: false },
            hpet: false,
            smc_osk: None,
            usb_keyboard: false,
        })
    }

    #[test]
    fn ich7_ide_model_reports_its_id_with_both_channels_decoding() {
        let mut b = Board::new(Config {
            ram_bytes: 1 << 20,
            bios: vec![0; 0x2_0000],
            vgabios: None,
            apic: true,
            chipset: Chipset::I440fx,
            ide: IdeModel::Ich7,
            gpu: Gpu::StdVga,
            power: battery::Power::default(),
            hpet: false,
            smc_osk: None,
            usb_keyboard: false,
        });
        let mut read = |off: u32| {
            b.io_write(0xcf8, 4, 0x8000_0000 | 1 << 11 | 1 << 8 | off);
            b.io_read(0xcfc, 4)
        };
        assert_eq!(read(0), 0x27df_8086);
        assert_eq!(read(0x40), 0x8000_8000, "IDETIM decode enable on both channels");
        assert_eq!(read(8) >> 8, 0x01_01_80, "IDE class, legacy channels, bus master capable");
    }

    fn config_read(b: &mut Board, bus: u32, dev: u32, off: u32) -> u32 {
        b.io_write(0xcf8, 4, 0x8000_0000 | bus << 16 | dev << 11 | off);
        b.io_read(0xcfc, 4)
    }

    fn config_write(b: &mut Board, bus: u32, dev: u32, off: u32, v: u32) {
        b.io_write(0xcf8, 4, 0x8000_0000 | bus << 16 | dev << 11 | off);
        b.io_write(0xcfc, 4, v);
    }

    #[test]
    fn the_cdrom_drive_is_there_without_a_disc_and_takes_one_later() {
        let mut b = board();
        b.io_write(0x176, 1, 0xa0);
        assert_eq!((b.io_read(0x174, 1), b.io_read(0x175, 1)), (0x14, 0xeb), "guests only look for a drive at boot");
        assert_eq!(b.cdrom(), None);
        let iso = std::env::temp_dir().join(format!("pcslop-cdrom-test-{}.iso", std::process::id()));
        std::fs::write(&iso, vec![0u8; 2048 * 16]).unwrap();
        let path = iso.to_str().unwrap();
        b.change_cdrom(Some(path)).unwrap();
        assert_eq!(b.cdrom(), Some(path));
        b.change_cdrom(None).unwrap();
        assert_eq!(b.cdrom(), None);
        assert!(b.change_cdrom(Some("/nonexistent/disc.iso")).is_err());
        std::fs::remove_file(iso).unwrap();
    }

    #[test]
    fn agp_bus_answers_at_the_bridge_secondary_number() {
        let mut b = bx_board();
        assert_eq!(config_read(&mut b, 0, 0, 0), 0x7190_8086);
        assert_eq!(config_read(&mut b, 0, 1, 0), 0x7191_8086);
        assert_eq!(config_read(&mut b, 0, 7, 0), 0x7000_8086);
        assert_eq!(config_read(&mut b, 1, 0, 0), u32::MAX);
        config_write(&mut b, 0, 1, 0x18, 0x0002_0200);
        assert_eq!(config_read(&mut b, 2, 0, 0), 0x4e44_1002);
        assert_eq!(config_read(&mut b, 1, 0, 0), u32::MAX);
    }

    #[test]
    fn firmware_leaves_agp_enabled_on_the_radeon_after_each_reset() {
        let mut b = bx_board();
        config_write(&mut b, 0, 1, 0x18, 0x0001_0100);
        let cmd = pci::RADEON_AGP as u32 + 8;
        assert_ne!(config_read(&mut b, 1, 0, cmd) & pci::agp::ENABLE, 0, "AGP must be on at power-on");
        config_write(&mut b, 1, 0, cmd, 0);
        b.reset();
        assert_ne!(config_read(&mut b, 1, 0, cmd) & pci::agp::ENABLE, 0, "a reboot must enable AGP again");
    }

    #[test]
    fn radeon_mmio_takes_whole_dwords() {
        let mut b = bx_board();
        config_write(&mut b, 0, 1, 0x18, 0x0001_0100);
        config_write(&mut b, 1, 0, 0x10, 0xe000_0000);
        config_write(&mut b, 1, 0, 0x18, 0xfe00_0000);
        config_write(&mut b, 1, 0, 0x04, 0x0003);
        b.write32(0xfe00_0010, 0x1234_5678);
        assert_eq!(b.read32(0xfe00_0010), 0x1234_5678);
        assert_eq!(b.read32(0xfe00_0100), 0xe000_0000);
        assert_eq!(b.read16(0xfe00_0f02), 0x4e44);
        b.write32(0xe000_1000, 0xcafe_f00d);
        assert_eq!(b.read8(0xe000_1001), 0xf0);
    }

    #[test]
    fn gart_aperture_maps_pages_through_attbase() {
        let mut b = bx_board();
        config_write(&mut b, 0, 0, 0x10, 0xe000_0000);
        config_write(&mut b, 0, 0, pci::bx::ATTBASE as u32, 0x0010_0000);
        b.write32(0x0010_0004, 0x0020_0001);
        assert_eq!(b.read32(0xe000_1010), u32::MAX);
        config_write(&mut b, 0, 0, pci::bx::NBXCFG as u32, pci::bx::APERTURE_ENABLE);
        b.write32(0x0020_0010, 0xabcd_ef01);
        assert_eq!(b.read32(0xe000_1010), 0xabcd_ef01);
        b.write16(0xe000_1012, 0x5555);
        assert_eq!(b.read32(0x0020_0010), 0x5555_ef01);
        assert_eq!(b.read32(0xe000_2000), u32::MAX);
    }

    #[test]
    fn aperture_pages_are_cacheable_only_while_the_gtlb_is_on() {
        let mut b = bx_board();
        config_write(&mut b, 0, 0, 0x10, 0xe000_0000);
        config_write(&mut b, 0, 0, pci::bx::ATTBASE as u32, 0x0010_0000);
        config_write(&mut b, 0, 0, pci::bx::NBXCFG as u32, pci::bx::APERTURE_ENABLE);
        b.write32(0x0010_0004, 0x0020_0001);
        assert_eq!(b.aperture_page(0xe000_1234), None, "the GTLB is off, so every access reads the GATT");
        let before = b.aperture_epoch();
        config_write(&mut b, 0, 0, pci::bx::AGPCTRL as u32, pci::bx::GTLB_ENABLE);
        assert_ne!(b.aperture_epoch(), before);
        assert_eq!(b.aperture_page(0xe000_1234), Some(0x0020_0000));
        assert_eq!(b.aperture_page(0xe000_2000), None, "invalid GATT entry");
        assert_eq!(b.aperture_page(0xd000_0000), None, "outside the aperture");
        b.write32(0x0010_0008, 0x000a_0001);
        assert_eq!(b.aperture_page(0xe000_2000), None, "legacy VGA hole");
        b.write32(0x0010_0004, 0x0021_0001);
        let before = b.aperture_epoch();
        config_write(&mut b, 0, 0, pci::bx::AGPCTRL as u32, 0);
        config_write(&mut b, 0, 0, pci::bx::AGPCTRL as u32, pci::bx::GTLB_ENABLE);
        assert_ne!(b.aperture_epoch(), before, "a GTLB flush must invalidate cached translations");
        assert_eq!(b.aperture_page(0xe000_1000), Some(0x0021_0000));
    }

    #[test]
    fn radeon_scratch_writeback_reaches_ram_through_the_aperture() {
        let mut b = bx_board();
        config_write(&mut b, 0, 0, 0x10, 0xd000_0000);
        config_write(&mut b, 0, 0, pci::bx::ATTBASE as u32, 0x0010_0000);
        config_write(&mut b, 0, 0, pci::bx::NBXCFG as u32, pci::bx::APERTURE_ENABLE);
        b.write32(0x0010_0000, 0x0030_0001);
        config_write(&mut b, 0, 1, 0x18, 0x0001_0100);
        config_write(&mut b, 1, 0, 0x18, 0xfe00_0000);
        config_write(&mut b, 1, 0, 0x04, 0x0002);
        b.write32(0xfe00_0000 + radeon::regs::MC_AGP_LOCATION, 0xf87f_f800);
        b.write32(0xfe00_0000 + radeon::regs::AGP_BASE, 0xd000_0000);
        b.write32(0xfe00_0000 + radeon::regs::SCRATCH_ADDR, 0xf800_0100);
        b.write32(0xfe00_0000 + radeon::regs::SCRATCH_UMSK, 1);
        b.write32(0xfe00_0000 + radeon::regs::SCRATCH_REG0, 0xdead_beef);
        assert_eq!(b.read32(0x0030_0100), 0, "bus mastering is off");
        config_write(&mut b, 1, 0, 0x04, 0x0006);
        b.write32(0xfe00_0000 + radeon::regs::SCRATCH_REG0, 0xdead_beef);
        assert_eq!(b.read32(0x0030_0100), 0xdead_beef);
    }
}
