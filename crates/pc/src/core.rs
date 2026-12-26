//! What every device on a board shares: guest memory, the clock, the
//! interrupt controllers, the PCI bus, the ISA DMA controllers and the lines
//! that reset the machine.

use std::sync::Arc;
use std::time::Instant;

use crate::agp::Aperture;
use crate::audio::SharedClock;
use crate::dma::Dma;
use crate::firmware_msrs::FirmwareMsrs;
use crate::flash::Flash;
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
}

impl CodeWatch {
    #[inline]
    pub fn note_write(&mut self, addr: u32) {
        let page = (addr >> 12) as usize;
        if let Some(word) = self.bits.get_mut(page >> 6) {
            let bit = 1u64 << (page & 63);
            if *word & bit != 0 {
                *word &= !bit;
                self.written.push(page as u32);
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

impl Memory {
    pub fn new(bytes: u32) -> Memory {
        let watch = CodeWatch { bits: vec![0; (bytes as usize >> 12).div_ceil(64)], written: Vec::new() };
        Memory { ram: Ram::new(bytes as usize), watch }
    }
}

/// The time every device goes by, in nanoseconds of host time.
pub(crate) struct Clock {
    start: Instant,
    /// Board time at `start`, which a restored snapshot carries on from.
    base_ns: u64,
    /// The host tick count when `start` was taken.
    start_ticks: u64,
    /// The same clock for device threads.
    pub shared: Arc<SharedClock>,
}

impl Clock {
    fn new() -> Clock {
        let start = Instant::now();
        Clock { start, base_ns: 0, start_ticks: x86::cpu::host_ticks(), shared: SharedClock::new(start) }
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

    /// `mul` and `add` such that the 24-bit ACPI PM timer count is
    /// `umulh(host ticks, mul) + add`.
    pub fn pm_timer_formula(&self) -> (u64, u64) {
        let (numer, denom) = x86::cpu::host_timebase();
        let mul = ((numer as u128 * PM_TIMER_HZ) << 64) / (denom as u128 * 1_000_000_000);
        let mul = mul.min(u64::MAX as u128) as u64;
        let base = (self.base_ns as u128 * PM_TIMER_HZ / 1_000_000_000) as u64;
        (mul, base.wrapping_sub(((self.start_ticks as u128 * mul as u128) >> 64) as u64))
    }

    pub fn pm_timer(&self) -> u32 {
        let (mul, add) = self.pm_timer_formula();
        let t = ((x86::cpu::host_ticks() as u128 * mul as u128) >> 64) as u64;
        (t.wrapping_add(add) & 0xff_ffff) as u32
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
#[derive(Clone, Copy, Default)]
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

pub(crate) struct Core {
    pub mem: Memory,
    pub clock: Clock,
    pub irq: Interrupts,
    pub pci: PciBus,
    pub dma: Dma,
    pub a20: A20,
    /// The system firmware's ROM, which ends at 4 GiB and at 1 MiB.
    pub rom: Vec<u8>,
    /// The ROM is a flash chip that firmware can write.
    pub flash: Option<Flash>,
    /// MSRs that vendor firmware programs, on boards that run one.
    pub firmware_msrs: Option<FirmwareMsrs>,
    pub smram: Smram,
    /// The CPU is in system management mode.
    pub smm: bool,
    /// The chipset wants the CPU to enter SMM.
    pub smi: bool,
    /// USB controllers that ask for an SMI, by function index.
    pub usb_smi: u32,
    pub shadow: [Shadow; 16],
    /// The AGP aperture while it decodes.
    pub aperture: Option<Aperture>,
    /// Whether the chipset may cache aperture translations.
    pub gtlb: bool,
    /// Counts events that flush the GTLB or move the aperture.
    pub gtlb_epoch: u64,
    /// Guest accesses to the aperture that the board translated itself.
    pub aperture_accesses: u64,
    pub reset_requested: bool,
    /// The guest asked for soft off.
    pub power_off_requested: bool,
    pub post_code: u8,
}

impl Core {
    pub fn new(ram_bytes: u32, rom: Vec<u8>, irq: Interrupts, pci: PciBus) -> Core {
        assert!(rom.len().is_power_of_two() && rom.len() >= 0x2_0000, "BIOS must be a power of two >= 128 KiB");
        Core {
            mem: Memory::new(ram_bytes),
            clock: Clock::new(),
            irq,
            pci,
            dma: Dma::new(),
            a20: A20::new(),
            rom,
            flash: None,
            firmware_msrs: None,
            smram: Smram::default(),
            smm: false,
            smi: false,
            usb_smi: 0,
            shadow: Default::default(),
            aperture: None,
            gtlb: false,
            gtlb_epoch: 0,
            aperture_accesses: 0,
            reset_requested: false,
            power_off_requested: false,
            post_code: 0,
        }
    }

    pub fn now_ns(&self) -> u64 {
        self.clock.now_ns()
    }

    pub fn shadow_at(&self, addr: u32) -> Shadow {
        self.shadow[((addr - ROM_START) >> 14) as usize]
    }

    /// The byte that ROM answers with at `addr` in 0xC0000..0x100000.
    pub fn legacy_rom_byte(&self, addr: u32) -> u8 {
        if addr < 0xe_0000 {
            return 0xff;
        }
        self.rom_byte(self.rom.len() - 0x2_0000 + (addr - 0xe_0000) as usize)
    }

    pub fn rom_byte(&self, off: usize) -> u8 {
        self.flash.as_ref().and_then(|f| f.id_byte(off)).unwrap_or(self.rom[off])
    }

    /// A write to the ROM's alias below 4 GiB, which only a flash chip takes.
    pub fn rom_write(&mut self, addr: u32, v: u8) {
        let off = (addr - self.rom_base()) as usize;
        if let Some(f) = &mut self.flash {
            f.write(&mut self.rom, off, v);
        }
    }

    /// Whether 0xA0000..0xC0000 reaches RAM for the CPU.
    pub fn smram_visible(&self) -> bool {
        self.smram.open || (self.smram.enabled && self.smm)
    }

    /// Where the ROM's alias below 4 GiB starts.
    pub fn rom_base(&self) -> u32 {
        0u32.wrapping_sub(self.rom.len() as u32)
    }

    /// The RAM address the aperture maps `addr` to.
    pub fn gart(&self, addr: u32) -> Option<u32> {
        self.aperture.and_then(|a| a.translate(&self.mem.ram, addr))
    }

    /// True when `[addr, addr + len)` is ordinary RAM with no special decoding.
    #[inline]
    pub fn plain_ram(&self, addr: u32, len: u32) -> bool {
        let end = addr as u64 + len as u64;
        self.a20.enabled() && end <= self.mem.ram.len() as u64 && (end <= LEGACY_START as u64 || addr >= LEGACY_END)
    }

    /// True if `addr` is above RAM and below the ROM, where only devices decode.
    pub fn is_mmio(&self, addr: u32) -> bool {
        addr as usize >= self.mem.ram.len() && addr < self.rom_base() && addr >= LEGACY_END
    }

    pub fn reset(&mut self) {
        self.a20 = A20::new();
        self.irq.reset();
        self.dma = Dma::new();
        self.smm = false;
        self.smi = false;
        self.usb_smi = 0;
        if let Some(f) = &mut self.flash {
            f.reset();
        }
        if let Some(m) = &mut self.firmware_msrs {
            m.reset();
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
