//! What every device on a board shares: guest memory, the clock, the
//! interrupt controllers, the PCI bus, the ISA DMA controllers and the lines
//! that reset the machine.

use std::ops::Range;
use std::sync::Arc;
use std::time::Instant;

use x86::bus::{LegacyMemory, Routing};

use crate::agp::Aperture;
use crate::audio::SharedClock;
use crate::dma::Dma;
use crate::flash::Flash;
use crate::spi_flash::SpiFlash;
use crate::interrupts::Interrupts;
use crate::pci_bus::PciBus;
use crate::pm::PM_TIMER_HZ;
use crate::ram::Ram;

pub(crate) const LEGACY_START: u32 = 0xa_0000;
pub(crate) const LEGACY_END: u32 = 0x10_0000;
const ROM_START: u32 = 0xc_0000;

/// Physical pages holding translated code, and the ones written since the JIT last looked.
#[derive(Default)]
pub(crate) struct CodeWatch {
    bits: Vec<u64>,
    pub written: Vec<u32>,
    /// Gets the page numbers instead of `written`, before each write.
    pub on_written: Option<Box<dyn Fn(u32) + Send>>,
}

impl CodeWatch {
    #[inline]
    pub fn note_write(&mut self, addr: u32) {
        let page = (addr >> 12) as usize;
        if let Some(word) = self.bits.get_mut(page >> 6) {
            let bit = 1u64 << (page & 63);
            if *word & bit != 0 {
                *word &= !bit;
                match &self.on_written {
                    Some(f) => f(page as u32),
                    None => self.written.push(page as u32),
                }
            }
        }
    }

    pub fn watch(&mut self, addr: u32) {
        let page = (addr >> 12) as usize;
        if let Some(word) = self.bits.get_mut(page >> 6) {
            *word |= 1 << (page & 63);
        }
    }

    pub fn clear(&mut self) {
        self.bits.fill(0);
        self.written.clear();
    }
}

/// Guest RAM, which starts at guest physical 0.
pub(crate) struct Memory {
    pub ram: Ram,
    pub watch: CodeWatch,
}

/// The ROM as the CPU sees it, for translated code to read directly.
pub struct RomView {
    pub bytes: Ram,
    /// Firmware that runs before RAM works keeps its data in the CPU's cache.
    pub writable: bool,
}

impl Memory {
    pub fn new(bytes: u32) -> Memory {
        let watch = CodeWatch { bits: vec![0; (bytes as usize >> 12).div_ceil(64)], ..CodeWatch::default() };
        Memory { ram: Ram::new(bytes as usize), watch }
    }
}

/// The time every device goes by, in nanoseconds of host time.
pub(crate) struct Clock {
    start: Instant,
    /// Board time at `start`, which a restored snapshot carries on from.
    base_ns: u64,
    /// How fast the ACPI PM timer counts.
    pub pm_timer_hz: u64,
    /// The bits it has: 24 or 32 of them.
    pub pm_timer_mask: u32,
    /// The host tick count just after `start` was taken.
    pub start_ticks: u64,
    /// The same clock for device threads.
    pub shared: Arc<SharedClock>,
}

impl Clock {
    fn new() -> Clock {
        let start = Instant::now();
        Clock { start, base_ns: 0, pm_timer_hz: PM_TIMER_HZ as u64, pm_timer_mask: 0xff_ffff, start_ticks: x86::cpu::host_ticks(), shared: SharedClock::new(start) }
    }

    pub fn now_ns(&self) -> u64 {
        self.base_ns + self.start.elapsed().as_nanos() as u64
    }

    pub fn rebase(&mut self, now_ns: u64) {
        self.base_ns = now_ns;
        self.start = Instant::now();
        self.start_ticks = x86::cpu::host_ticks();
        self.shared.rebase(now_ns, self.start);
    }

    /// `mul` and `add` such that the ACPI PM timer's count is
    /// `umulh(host ticks, mul) + add`.
    pub fn pm_timer_formula(&self) -> (u64, u64) {
        let (numer, denom) = x86::cpu::host_timebase();
        let mul = ((numer as u128 * self.pm_timer_hz as u128) << 64) / (denom as u128 * 1_000_000_000);
        let mul = mul.min(u64::MAX as u128) as u64;
        let base = (self.base_ns as u128 * self.pm_timer_hz as u128 / 1_000_000_000) as u64;
        (mul, base.wrapping_sub(((self.start_ticks as u128 * mul as u128) >> 64) as u64))
    }

    pub fn pm_timer(&self) -> u32 {
        self.pm_count() as u32 & self.pm_timer_mask
    }

    /// The PM timer's count before it wraps.
    pub fn pm_count(&self) -> u64 {
        let (mul, add) = self.pm_timer_formula();
        let t = ((x86::cpu::host_ticks() as u128 * mul as u128) >> 64) as u64;
        t.wrapping_add(add)
    }
}

/// The A20 line, which port 0x92 and the keyboard controller drive together.
pub(crate) struct A20 {
    pub port92: bool,
    keyboard: bool,
    enabled: bool,
}

impl A20 {
    fn new() -> A20 {
        A20 { port92: true, keyboard: true, enabled: true }
    }

    pub fn set_port92(&mut self, on: bool) {
        self.port92 = on;
        self.enabled = self.port92 || self.keyboard;
    }

    pub fn set_keyboard(&mut self, on: bool) {
        self.keyboard = on;
        self.enabled = self.port92 || self.keyboard;
    }

    #[inline]
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn mask(&self, addr: u32) -> u32 {
        if self.enabled { addr } else { addr & !(1 << 20) }
    }
}

/// Where reads and writes of 0xC0000..0x100000 go, per 16 KiB, as the host
/// bridge's shadow RAM registers have it.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct Shadow {
    pub read_ram: bool,
    pub write_ram: bool,
}

/// The seven PAM registers of an Intel host bridge, from 0xF0000 up and then from 0xC0000 up.
pub(crate) fn shadow_from_pam(pam: &[u8]) -> [Shadow; 16] {
    let shadow = |bits: u8| Shadow { read_ram: bits & 1 != 0, write_ram: bits & 2 != 0 };
    std::array::from_fn(|chunk| match chunk {
        12.. => shadow(pam[0] >> 4),
        c => shadow(pam[1 + c / 2] >> (4 * (c & 1))),
    })
}

/// When 0xA0000..0xC0000 reaches SMRAM instead of the display.
#[derive(Clone, Copy, Default)]
pub(crate) struct Smram {
    /// While the CPU is in SMM.
    pub enabled: bool,
    /// Always, so that firmware can fill it.
    pub open: bool,
}

/// Where the host bridge decodes one rank of memory, and where that rank is in `Memory::ram`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Rank {
    pub start: u32,
    pub end: u32,
    pub ram: u32,
    pub size: u32,
}

pub(crate) struct Core {
    pub mem: Memory,
    pub clock: Clock,
    pub irq: Interrupts,
    pub pci: PciBus,
    pub dma: Dma,
    pub a20: A20,
    /// The system firmware's ROM, which ends at 4 GiB and at 1 MiB.
    pub rom: Vec<u8>,
    /// How much of the address space below 4 GiB repeats the ROM.
    pub rom_window: u32,
    /// What the CPU sees of the ROM, if the chipset lays a boot ROM over it.
    pub rom_view: Option<RomView>,
    /// RAM has no hole below 1 MiB.
    pub flat_ram: bool,
    /// The ROM is a flash chip that firmware can write.
    pub flash: Option<Flash>,
    /// The ROM is a flash chip behind an SPI controller instead.
    pub spi_flash: Option<SpiFlash>,
    pub smram: Smram,
    /// The RAM (TSEG) that only code in system management mode reaches. Empty if there is none.
    pub tseg: Range<u32>,
    /// The ranks while firmware that sizes memory keeps them apart. Otherwise RAM is in one piece from 0 on.
    pub ranks: Option<Vec<Rank>>,
    /// The CPUs in system management mode, a bit for each.
    pub smm: u32,
    /// The chipset pulls SMI#.
    pub smi: bool,
    /// The CPUs that SMI# reaches, a bit for each. CPU 0 alone unless the board says otherwise: the ABIT BP6's
    /// BIOS gives every CPU that takes one the same SMBASE, and so the same save area.
    pub smi_cpus: u32,
    /// The guest has read the SMC's OSK, as only Mac OS X does.
    pub mac_os_x: bool,
    /// USB controllers that ask for an SMI, by function index.
    pub usb_smi: u32,
    /// The USB 2.0 controller asks for one.
    pub usb2_smi: bool,
    /// As the chipset has it.
    shadow: [Shadow; 16],
    /// As the CPU has it, which goes first.
    legacy: LegacyMemory,
    /// What `shadowed_rom` or `hidden_ram` says changed.
    remapped: bool,
    /// The VRAM offset that `Board::vga_window` last found at 0xA0000.
    pub vga_bank: Option<u32>,
    /// The AGP aperture while it decodes.
    pub aperture: Option<Aperture>,
    /// Whether the chipset may cache aperture translations.
    pub gtlb: bool,
    /// Where all of RAM appears a second time, for the Xbox's GPU.
    ram_alias: Option<u32>,
    /// Counts events that flush the GTLB or move the aperture or the alias.
    pub gtlb_epoch: u64,
    /// Guest accesses to the aperture that the board translated itself.
    pub aperture_accesses: u64,
    /// A device changed what it decodes by itself.
    pub bars_changed: bool,
    pub reset_requested: bool,
    /// The host bridge resets only the CPU once that halts for good.
    pub cpu_reset_armed: bool,
    /// The guest asked for soft off.
    pub power_off_requested: bool,
    pub post_code: u8,
    pub isa_ports: IsaPorts,
}

/// Which of the ports behind the Super I/O chip answer at their standard
/// addresses. All do on a board without such a chip.
pub(crate) struct IsaPorts {
    pub serial: [bool; 2],
    pub parallel: bool,
}

impl Default for IsaPorts {
    fn default() -> Self {
        IsaPorts { serial: [true; 2], parallel: true }
    }
}

impl Core {
    pub fn new(ram_bytes: u32, rom: Vec<u8>, irq: Interrupts, pci: PciBus) -> Core {
        assert!(rom.len().is_power_of_two() && rom.len() >= 0x2_0000, "BIOS must be a power of two >= 128 KiB");
        let rom_window = rom.len() as u32;
        Core {
            mem: Memory::new(ram_bytes),
            clock: Clock::new(),
            irq,
            pci,
            dma: Dma::new(),
            a20: A20::new(),
            rom,
            rom_window,
            rom_view: None,
            flat_ram: false,
            flash: None,
            spi_flash: None,
            smram: Smram::default(),
            tseg: 0..0,
            ranks: None,
            smm: 0,
            smi: false,
            smi_cpus: 1,
            mac_os_x: false,
            usb_smi: 0,
            usb2_smi: false,
            shadow: Default::default(),
            legacy: LegacyMemory::default(),
            remapped: false,
            vga_bank: None,
            aperture: None,
            gtlb: false,
            ram_alias: None,
            gtlb_epoch: 0,
            aperture_accesses: 0,
            bars_changed: false,
            reset_requested: false,
            cpu_reset_armed: false,
            power_off_requested: false,
            post_code: 0,
            isa_ports: IsaPorts::default(),
        }
    }

    pub fn now_ns(&self) -> u64 {
        self.clock.now_ns()
    }

    pub fn set_shadow(&mut self, shadow: [Shadow; 16]) {
        self.remapped |= self.shadow != shadow;
        self.shadow = shadow;
    }

    /// Follows the chipset's registers for SMRAM below 1 MiB and in `tseg`.
    pub fn set_smram(&mut self, smram: Smram, tseg: Range<u32>) {
        let old = self.hidden_ram();
        (self.smram, self.tseg) = (smram, tseg);
        self.remapped |= self.hidden_ram() != old || self.vga_bank.is_some();
    }

    pub fn set_legacy_memory(&mut self, m: LegacyMemory) {
        self.remapped |= self.legacy.routing != m.routing || self.vga_bank.is_some();
        self.legacy = m;
    }

    pub fn remapped(&self) -> bool {
        self.remapped
    }

    /// Notes what the display shows at 0xA0000 now.
    pub fn set_vga_bank(&mut self, at: Option<u32>) {
        self.remapped |= self.vga_bank != at;
    }

    /// Whether every access to 0xA0000..0xB0000 reaches the display.
    pub fn display_has_legacy_memory(&self) -> bool {
        !self.flat_ram && self.smm == 0 && (LEGACY_START..LEGACY_START + 0x1_0000).step_by(0x4000).all(|a| {
            let ram = self.smram_at(a);
            !ram.read_ram && !ram.write_ram
        })
    }

    pub fn take_remapped(&mut self) -> bool {
        std::mem::take(&mut self.remapped)
    }

    pub fn shadow_at(&self, addr: u32) -> Shadow {
        match self.legacy.routing {
            Some(r) => Self::routed(r, addr),
            None => self.shadow[((addr - ROM_START) >> 14) as usize],
        }
    }

    fn routed(r: Routing, addr: u32) -> Shadow {
        let page = (addr - LEGACY_START) >> 12;
        Shadow { read_ram: r.read_ram >> page & 1 != 0, write_ram: r.write_ram >> page & 1 != 0 }
    }

    /// For each 16 KiB chunk of 0xC0000..0x100000: `Some(writable)` when
    /// all reads go to RAM (a shadowed ROM), `None` otherwise.
    pub fn shadowed_rom(&self) -> [Option<bool>; 16] {
        if self.flat_ram {
            return [None; 16];
        }
        std::array::from_fn(|chunk| {
            let pages = [0, 1, 2, 3].map(|page| self.shadow_at(ROM_START + (chunk as u32) * 0x4000 + page * 0x1000));
            pages.iter().all(|s| s.read_ram).then(|| pages.iter().all(|s| s.write_ram))
        })
    }

    /// The byte that ROM answers with at `addr` in 0xC0000..0x100000.
    pub fn legacy_rom_byte(&self, addr: u32) -> u8 {
        if addr < 0xe_0000 {
            return 0xff;
        }
        self.rom_byte(self.rom.len() - 0x2_0000 + (addr - 0xe_0000) as usize)
    }

    /// The guest can change the ROM.
    pub fn has_flash(&self) -> bool {
        self.flash.is_some() || self.spi_flash.is_some()
    }

    pub fn rom_byte(&self, off: usize) -> u8 {
        let off = off % self.rom.len();
        if let Some(v) = &self.rom_view {
            return v.bytes[off];
        }
        self.flash.as_ref().and_then(|f| f.id_byte(off)).unwrap_or(self.rom[off])
    }

    /// A write to the ROM's alias below 4 GiB, which only a flash chip takes.
    pub fn rom_write(&mut self, addr: u32, v: u8) {
        let off = (addr - self.rom_base()) as usize % self.rom.len();
        if let Some(view) = &mut self.rom_view {
            if view.writable {
                view.bytes[off] = v;
            }
        } else if let Some(f) = &mut self.flash {
            f.write(&mut self.rom, off, v);
        }
    }

    /// Where the CPU's accesses to `addr` in 0xA0000..0xC0000 go. What does not reach RAM reaches the display.
    pub fn smram_at(&self, addr: u32) -> Shadow {
        let all = |ram| Shadow { read_ram: ram, write_ram: ram };
        match self.legacy {
            LegacyMemory { smram: true, .. } => all(self.in_smm()),
            LegacyMemory { routing: Some(r), .. } => Self::routed(r, addr),
            _ => all(self.smram.open || (self.smram.enabled && self.in_smm())),
        }
    }

    /// Where the ROM's alias below 4 GiB starts.
    pub fn rom_base(&self) -> u32 {
        0u32.wrapping_sub(self.rom_window)
    }

    pub fn set_ram_alias(&mut self, base: Option<u32>) {
        if self.ram_alias != base {
            self.ram_alias = base;
            self.gtlb_epoch += 1;
        }
    }

    fn in_ram_alias(&self, addr: u32) -> Option<u32> {
        self.ram_alias.map(|base| addr.wrapping_sub(base)).filter(|&at| (at as usize) < self.mem.ram.len())
    }

    /// The RAM page at the page `addr` for as long as `gtlb_epoch` stays the same.
    pub fn lasting_page(&self, addr: u32) -> Option<u32> {
        let page = self.in_ram_alias(addr).or_else(|| self.gart(addr).filter(|_| self.gtlb))?;
        self.plain_ram(page, 0x1000).then_some(page)
    }

    /// The RAM address the aperture or the alias maps `addr` to.
    pub fn gart(&self, addr: u32) -> Option<u32> {
        if let Some(at) = self.in_ram_alias(addr) {
            return Some(at);
        }
        self.aperture.and_then(|a| a.translate(&self.mem.ram, addr))
    }

    /// True when `[addr, addr + len)` is ordinary RAM with no special decoding.
    #[inline]
    pub fn plain_ram(&self, addr: u32, len: u32) -> bool {
        let end = addr as u64 + len as u64;
        (self.a20.enabled() || self.in_smm())
            && self.ranks.is_none()
            && end <= self.mem.ram.len() as u64
            && (self.flat_ram || end <= LEGACY_START as u64 || addr >= LEGACY_END)
            && (addr >= self.tseg.end || end <= self.tseg.start as u64 || self.reaches_tseg())
    }

    /// The address that `addr` leaves the CPU as. SMRAM has to work whatever
    /// the interrupted code did with A20, so SMM ignores the gate.
    pub fn mask_a20(&self, addr: u32) -> u32 {
        if self.in_smm() { addr } else { self.a20.mask(addr) }
    }

    fn reaches_tseg(&self) -> bool {
        self.smram.open || self.in_smm()
    }

    /// The RAM that nothing outside system management mode reaches at the moment.
    pub fn hidden_ram(&self) -> Range<u32> {
        if self.smram.open { 0..0 } else { self.tseg.clone() }
    }

    /// Whether `addr` is in TSEG and out of reach for the CPU the board is serving.
    pub fn hides(&self, addr: u32) -> bool {
        self.tseg.contains(&addr) && !self.reaches_tseg()
    }

    /// Whether `addr` is in the hole that PCs have in their RAM below 1 MiB.
    pub fn in_legacy_hole(&self, addr: u32) -> bool {
        !self.flat_ram && (LEGACY_START..LEGACY_END).contains(&addr)
    }

    /// The offset in `Memory::ram` that the host bridge decodes `addr` to.
    pub fn ram_offset(&self, addr: u32) -> Option<usize> {
        match &self.ranks {
            None => Some(addr as usize).filter(|&a| a < self.mem.ram.len()),
            Some(ranks) => ranks.iter().find(|r| (r.start..r.end).contains(&addr)).map(|r| (r.ram + (addr - r.start) % r.size) as usize),
        }
    }

    /// True if `addr` is above RAM and below the ROM, where only devices decode.
    pub fn is_mmio(&self, addr: u32) -> bool {
        addr as usize >= self.mem.ram.len() && self.ranks.is_none() && addr < self.rom_base() && addr >= LEGACY_END
    }

    /// Whether the CPU the board is serving is in system management mode.
    pub fn in_smm(&self) -> bool {
        self.smm >> self.irq.cpu & 1 != 0
    }

    pub fn set_smm(&mut self, smm: bool) {
        self.remapped |= self.vga_bank.is_some();
        self.smm = self.smm & !(1 << self.irq.cpu) | (smm as u32) << self.irq.cpu;
    }

    /// What the CPUs' reset pin reaches outside their registers.
    pub fn reset_cpus(&mut self) {
        self.irq.reset_cpus();
        self.smm = 0;
        self.smi = false;
        self.cpu_reset_armed = false;
    }

    pub fn reset(&mut self) {
        self.reset_cpus();
        self.pci.reset();
        self.a20 = A20::new();
        self.irq.reset();
        self.dma = Dma::new();
        self.usb_smi = 0;
        self.usb2_smi = false;
        self.set_legacy_memory(LegacyMemory::default());
        if let Some(f) = &mut self.flash {
            f.reset();
        }
        if let Some(f) = &mut self.spi_flash {
            *f = SpiFlash::new();
        }
        self.reset_requested = false;
    }
}

/// Guest memory for a bus master.
pub(crate) struct RamDma<'a>(pub &'a mut Memory);

impl ide::DmaMemory for RamDma<'_> {
    fn read_phys(&mut self, addr: u32, buf: &mut [u8]) {
        let ram = &self.0.ram;
        let start = (addr as usize).min(ram.len());
        let n = buf.len().min(ram.len() - start);
        buf[..n].copy_from_slice(&ram[start..start + n]);
        buf[n..].fill(0xff);
    }

    fn write_phys(&mut self, addr: u32, buf: &[u8]) {
        let mut page = addr & !0xfff;
        while page < addr.saturating_add(buf.len() as u32) {
            self.0.watch.note_write(page);
            page += 0x1000;
        }
        let ram = &mut self.0.ram;
        let start = (addr as usize).min(ram.len());
        let n = buf.len().min(ram.len() - start);
        ram[start..start + n].copy_from_slice(&buf[..n]);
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

impl usb::DmaMemory for RamDma<'_> {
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
pub(crate) struct NoDma;

impl net::DmaMemory for NoDma {
    fn read_phys(&mut self, _addr: u64, buf: &mut [u8]) {
        buf.fill(0xff);
    }

    fn write_phys(&mut self, _addr: u64, _buf: &[u8]) {}
}
