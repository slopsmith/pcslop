//! NVIDIA GeForce 3 (NV20) and the Xbox's NV2A: the PCI function's registers
//! and its legacy VGA.
//!
//! The 16 MiB register file is reached through BAR0, or in real mode through
//! ports 0x3d0 to 0x3d3 once CRTC register 0x38 says so. All of it ends in
//! [`GeForce::access`]. The legacy VGA keeps its planes interleaved at the
//! start of VRAM. Commands run in `fifo` and `graph`; the 3D engine is the
//! `kelvin` crate. The NV2A has no VRAM and no ROM: it takes the machine's
//! memory for its own.
//!
//! What the registers do follows envytools (Marcelina Kościelnicka and
//! others), Linux's nouveau (Ben Skeggs and others) and nvidiafb (Mark
//! Vojkovich, Antonino Daplas), and xemu's nv2a (espes, Jannik Vogel, Matt
//! Borgerson and others).

mod card;
mod celsius;
mod display;
mod fifo;
mod graph;
mod mem;
mod overlay;
pub mod regs;
mod twod;

#[cfg(test)]
mod tests;

use std::io::Write;
use std::sync::Arc;

pub use card::{Card, CardTurn, CardWait, Presenter};
pub use display::Mode;
use display::{FRAME_NS, NV2A_FRAME_NS};
use hostmem::HostMemory;
pub use kelvin::{Chip, WrittenPages};
pub use mem::{BusMemory, NoBus, RAMIN_SIZE};
use regs::*;
use vga::ddc::Ddc;
use vga::{BankWindow, Trace, Vga};

pub const PCI_VENDOR: u16 = 0x10de;
pub const PCI_DEVICE: u16 = 0x0200;
pub const PCI_CLASS: u32 = 0x03_00_00;
/// Silicon A3, the one the retail cards' BIOS names.
pub const PCI_REVISION: u8 = 0xa3;
pub const NV2A_PCI_DEVICE: u16 = 0x02a0;
pub const NV2A_PCI_REVISION: u8 = 0xa1;
/// The aperture that shows the Xbox's memory.
pub const NV2A_VRAM_BAR: u32 = 128 << 20;
/// The GeForce 3's.
pub const VRAM_SIZE: usize = 64 << 20;
pub const MMIO_SIZE: u32 = 16 << 20;
/// Byte offset of the channels' own registers, 64 KiB for each.
pub const USER: u32 = 0x80_0000;

const PRMVIO: u32 = 0x0c_0000;
const PRMFB: u32 = 0x0a_0000;
const PROM: u32 = 0x30_0000;
const PRMCIO: u32 = 0x60_1000;
const PRMDIO: u32 = 0x68_1000;
const PRAMIN: u32 = 0x70_0000;

/// A 13.5 MHz crystal, no TV encoder, AGP 4x without sideband addressing and
/// fast writes left out, a 64 MiB frame buffer aperture, and memory type 0.
const STRAPS: u32 = 1 << 0 | 1 << 1 | 3 << 7 | 1 << 14 | 1 << 15;

/// The first word of the NV2A's registers, as xemu has it.
const NV2A_BOOT_0: u32 = 0x02a0_00a3;
/// Hertz of the NV2A's crystal.
const NV2A_CRYSTAL: u64 = 16_666_666;
/// The memory controller's set-up for 64 MiB and what 128 MiB add to it, as Cromwell writes them.
const NV2A_CFG0: u32 = 0x0307_0003;
const NV2A_CFG0_128M: u32 = 0x100;
const NV2A_CFG1: u32 = 0x1144_8000;

/// Registers with storage: ranges of BAR0, which follow each other in `GeForce::regs`.
const STORED: [(u32, u32); 5] =
    [(0, 0xc000), (0x10_0000, 0x2000), (PGRAPH, 0x8000), (0x60_0000, 0x1000), (0x68_0000, 0x1000)];
const STORED_SIZE: usize = 0x1_8000;

fn stored(reg: u32) -> Option<usize> {
    let at = |n: usize, before: u32| (reg.wrapping_sub(STORED[n].0) < STORED[n].1).then(|| (before + reg - STORED[n].0) as usize / 4);
    match reg >> 20 {
        0 => at(0, 0),
        1 => at(1, 0xc000),
        4 => at(2, 0xe000),
        6 => at(3, 0x1_6000).or_else(|| at(4, 0x1_7000)),
        _ => None,
    }
}

/// A write to the PCI configuration space through its mirror in BAR0.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ConfigWrite {
    pub offset: u8,
    pub size: u8,
    pub value: u32,
}

/// Ports 0x3d0 to 0x3d3 as a window onto the registers for real mode code.
#[derive(Default, snapshot::Snap)]
struct RealModeAccess {
    address: u32,
    data: u32,
}

#[derive(snapshot::Snap)]
pub struct GeForce {
    #[snap(skip)]
    chip: Chip,
    /// Goes before `vga`, whose VRAM it draws into.
    pub(crate) graph: graph::Graph,
    pub(crate) vga: Vga,
    #[snap(skip)]
    rom: Vec<u8>,
    regs: Vec<u32>,
    /// The PCI configuration space, which PBUS mirrors.
    #[snap(skip)]
    pub config: [u8; 256],
    #[snap(skip)]
    pub(crate) config_writes: Vec<ConfigWrite>,
    /// A register was written that can give the FIFO or PGRAPH something to do.
    #[snap(skip)]
    pub(crate) fifo_touched: bool,
    #[snap(skip)]
    pub(crate) now_ns: u64,
    /// How long a frame takes on screen.
    pub(crate) frame_ns: u64,
    /// The pages of the machine's memory that the NV2A wrote.
    #[snap(skip)]
    pub(crate) written: Option<Arc<WrittenPages>>,
    /// A checksum of the picture that `picture_changed` last saw.
    #[snap(skip)]
    pub(crate) shown_sum: u64,
    /// What PTIMER is ahead of the guest's clock.
    time_offset: u64,
    /// When PTIMER reaches its alarm next.
    alarm_ns: u64,
    /// The last frame whose vertical blank interrupt has been acknowledged.
    pub(crate) vblank_acked: u64,
    pub(crate) overlay: overlay::Overlay,
    pub(crate) fifo: fifo::Fifo,
    rma: RealModeAccess,
    /// The monitor on the VGA connector's DDC lines.
    monitor: Ddc,
    #[snap(skip)]
    trace: Option<Trace>,
}

/// The state of the interrupts, and the times at which the clock raises more.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct IrqInputs {
    pub pending: u32,
    pub enabled: u32,
    pub vblank_at: u64,
    pub alarm_at: u64,
    pub overlay_at: u64,
}

impl IrqInputs {
    /// PMC's view of the engines' interrupts.
    fn pending_at(&self, now: u64) -> u32 {
        let due = |at, bit| if now >= at { bit } else { 0 };
        self.pending | due(self.vblank_at, INTR_PCRTC) | due(self.alarm_at, INTR_PTIMER) | due(self.overlay_at, INTR_PVIDEO)
    }

    /// Level of the card's INTA line.
    pub fn level(&self, now: u64) -> bool {
        let pending = self.pending_at(now);
        (pending & !INTR_SOFTWARE != 0 && self.enabled & INTR_EN_HARDWARE != 0)
            || (pending & INTR_SOFTWARE != 0 && self.enabled & INTR_EN_SOFTWARE != 0)
    }

    /// When the clock alone raises the line next.
    pub fn next(&self, now: u64) -> Option<u64> {
        let at = self.vblank_at.min(self.alarm_at).min(self.overlay_at);
        (self.enabled & INTR_EN_HARDWARE != 0 && at != u64::MAX && !self.level(now)).then_some(at)
    }
}

/// PTIMER counts in steps of 32, which are nanoseconds on the GeForce 3.
const TIME_STEP: u64 = 32;
const ALARM_PERIOD: u64 = 1 << 32;

impl GeForce {
    pub fn new(rom: Vec<u8>) -> Self {
        Self::with_chip(Chip::Nv20, HostMemory::new(VRAM_SIZE).expect("out of memory for VRAM"), rom)
    }

    /// The Xbox's chip, whose VRAM is the machine's memory.
    ///
    /// # Safety
    /// The `len` bytes at `ram` must stay valid and in place until the result is dropped.
    pub unsafe fn nv2a(ram: *mut u8, len: usize) -> Self {
        assert!(len.is_power_of_two() && len >= 2 * RAMIN_SIZE as usize, "an Xbox has 64 or 128 MiB");
        // SAFETY: as the caller says.
        let mut g = Self::with_chip(Chip::Nv2a, unsafe { HostMemory::borrowed(ram, len) }, Vec::new());
        let written = Arc::new(WrittenPages::new(len));
        g.graph.engine_mut().note_written(written.clone());
        g.written = Some(written);
        g
    }

    fn with_chip(chip: Chip, vram: HostMemory, rom: Vec<u8>) -> Self {
        let mut g = GeForce {
            chip,
            graph: graph::Graph::new(chip),
            vga: Vga::with_memory(vram, false),
            rom,
            regs: vec![0; STORED_SIZE / 4],
            config: [0; 256],
            config_writes: Vec::new(),
            fifo_touched: false,
            now_ns: 0,
            frame_ns: if chip == Chip::Nv2a { NV2A_FRAME_NS } else { FRAME_NS },
            written: None,
            shown_sum: 0,
            time_offset: 0,
            alarm_ns: 0,
            vblank_acked: 0,
            overlay: overlay::Overlay::default(),
            fifo: fifo::Fifo::default(),
            rma: RealModeAccess::default(),
            monitor: Ddc::new(false),
            trace: None,
        };
        g.reset();
        g
    }

    /// Power-on register values.
    pub fn reset(&mut self) {
        self.regs.fill(0);
        self.reset_graph();
        self.overlay = overlay::Overlay::default();
        self.fifo = fifo::Fifo::default();
        self.rma = RealModeAccess::default();
        self.monitor = Ddc::new(false);
        self.time_offset = 0;
        self.alarm_ns = u64::MAX;
        self.vblank_acked = self.frame();
        self.set_reg(PMC_ENABLE, u32::MAX);
        self.set_reg(PFB_MEM_AMOUNT, self.vram_size() as u32);
        if self.is_nv2a() {
            let more = if self.vram_size() > 64 << 20 { NV2A_CFG0_128M } else { 0 };
            self.set_reg(PFB_CFG0, NV2A_CFG0 | more);
            self.set_reg(PFB_CFG1, NV2A_CFG1);
            self.set_reg(PTIMER_CLOCK_DIV, 1);
            self.set_reg(PTIMER_CLOCK_MUL, 1);
            self.frame_ns = NV2A_FRAME_NS;
            // It starts with the color ports.
            self.vga.io_write(0x3c2, 1, 1);
        } else {
            self.set_reg(PSTRAPS, STRAPS);
        }
        // The reset values that xemu's nv2a uses.
        self.set_reg(PRAMDAC_NVPLL, 0x0001_1c01);
        self.set_reg(PRAMDAC_VPLL, 0x0003_c20d);
        for i in 0..=255 {
            self.vga.io_write(0x3d4, 1, i);
            self.vga.io_write(0x3d5, 1, 0);
        }
        if self.is_nv2a() {
            for (i, v) in [(cr::LOCK, 3), (cr::INTERLACE, cr::NOT_INTERLACED)] {
                self.vga.io_write(0x3d4, 1, i as u32);
                self.vga.io_write(0x3d5, 1, v as u32);
            }
        }
        self.extended_mode_changed();
    }

    pub fn is_nv2a(&self) -> bool {
        self.chip == Chip::Nv2a
    }

    pub(crate) fn vram_size(&self) -> usize {
        self.vga.vram().len()
    }

    pub fn set_trace(&mut self, out: Box<dyn Write + Send>) {
        self.trace = Some(Trace::new(out));
    }

    pub(crate) fn tracing(&self) -> bool {
        self.trace.is_some()
    }

    pub(crate) fn note(&mut self, text: impl FnOnce() -> String) {
        if let Some(t) = &mut self.trace {
            t.line(text());
        }
    }

    pub fn rom(&self) -> &[u8] {
        &self.rom
    }

    pub fn vga(&mut self) -> &mut Vga {
        &mut self.vga
    }

    pub fn vram(&self) -> &[u8] {
        self.vga.vram()
    }

    pub fn vram_mut(&mut self) -> &mut [u8] {
        self.vga.vram_mut()
    }

    pub(crate) fn reg(&self, r: u32) -> u32 {
        stored(r).map_or(0, |i| self.regs[i])
    }

    pub(crate) fn set_reg(&mut self, r: u32, v: u32) {
        if let Some(i) = stored(r) {
            self.regs[i] = v;
        }
    }

    /// Units of PTIMER for each nanosecond, as a fraction.
    fn time_rate(&self) -> (u128, u128) {
        if !self.is_nv2a() {
            return (1, 1);
        }
        let pll = self.reg(PRAMDAC_NVPLL) as u64;
        let (m, n, p) = ((pll & 0xff).max(1), pll >> 8 & 0xff, pll >> 16 & 7);
        let clock = (NV2A_CRYSTAL * n / m) >> p;
        let factor = |reg| (self.reg(reg) & 0xffff) as u128;
        (clock as u128 * TIME_STEP as u128 * factor(PTIMER_CLOCK_MUL), 1_000_000_000 * factor(PTIMER_CLOCK_DIV).max(1))
    }

    /// PTIMER without what the driver set it to.
    fn time_passed(&self) -> u64 {
        let (mul, div) = self.time_rate();
        (self.now_ns as u128 * mul / div) as u64
    }

    /// How long PTIMER takes for `units`.
    fn time_until(&self, units: u64) -> u64 {
        let (mul, div) = self.time_rate();
        (units as u128 * div).checked_div(mul).map_or(u64::MAX, |ns| ns as u64 + (ns * mul < units as u128 * div) as u64)
    }

    pub(crate) fn time(&self) -> u64 {
        self.time_passed().wrapping_add(self.time_offset) & !(TIME_STEP - 1)
    }

    /// Writes a register that PTIMER's rate depends on, without making the time jump.
    fn change_rate(&mut self, reg: u32, v: u32) {
        let now = self.time();
        self.set_reg(reg, v);
        self.time_offset = now.wrapping_sub(self.time_passed());
        if self.alarm_ns != u64::MAX {
            self.set_alarm(self.reg(PTIMER_ALARM));
        }
    }

    fn set_time_part(&mut self, shift: u32, v: u32) {
        let now = self.time();
        let kept = now & !(0xffff_ffff << shift);
        self.time_offset = (kept | (v as u64) << shift).wrapping_sub(self.time_passed());
        self.set_alarm(self.reg(PTIMER_ALARM));
    }

    fn set_alarm(&mut self, at: u32) {
        let left = at.wrapping_sub(self.time() as u32) as u64;
        self.alarm_ns = self.now_ns.saturating_add(self.time_until(if left == 0 { ALARM_PERIOD } else { left }));
    }

    /// Latches what the clock has brought about.
    pub(crate) fn catch_up(&mut self) {
        self.overlay_catch_up();
        if self.now_ns >= self.alarm_ns {
            let period = self.time_until(ALARM_PERIOD);
            self.alarm_ns = self.alarm_ns.saturating_add(((self.now_ns - self.alarm_ns) / period + 1).saturating_mul(period));
            self.set_reg(PTIMER_INTR, 1);
        }
    }

    /// What the interrupt line depends on.
    pub(crate) fn irq_inputs(&self) -> IrqInputs {
        let raised = |intr, enable, bit| if self.reg(intr) & self.reg(enable) != 0 { bit } else { 0 };
        IrqInputs {
            pending: self.reg(PMC_INTR) & INTR_SOFTWARE
                | raised(PFIFO_INTR, PFIFO_INTR_EN, INTR_PFIFO)
                | raised(PGRAPH_INTR, PGRAPH_INTR_EN, INTR_PGRAPH)
                | raised(PVIDEO_INTR, PVIDEO_INTR_EN, INTR_PVIDEO)
                | raised(PTIMER_INTR, PTIMER_INTR_EN, INTR_PTIMER),
            enabled: self.reg(PMC_INTR_EN),
            vblank_at: if self.reg(PCRTC_INTR_EN) & 1 != 0 { (self.vblank_acked + 1) * self.frame_ns } else { u64::MAX },
            alarm_at: if self.reg(PTIMER_INTR_EN) & 1 != 0 { self.alarm_ns } else { u64::MAX },
            overlay_at: self.overlay_interrupt_at(),
        }
    }

    /// Reads or writes `size` bytes of BAR0 at `off`.
    pub fn access(&mut self, off: u32, size: u8, write: Option<u32>) -> u32 {
        self.catch_up();
        let off = off & (MMIO_SIZE - 1);
        self.fifo_touched |= write.is_some() && matches!(off, PMC_ENABLE | 0x2000..=0x3fff | 0x40_0000..=0x40_7fff | USER..);
        let v = match off >> 20 {
            7 => return self.ramin_access(off - PRAMIN, size, write),
            8.. => return self.user_access(off - USER, size, write),
            3 => {
                let at = (off - PROM) as usize;
                let byte = |i| self.rom.get(at + i).copied().unwrap_or(0xff);
                (0..size as usize).fold(0, |v, i| v | (byte(i) as u32) << (8 * i))
            }
            _ => match off & !0xfff {
                // Nothing on an Xbox draws through the VGA's planes, which would be the kernel's memory.
                PRMFB..PRMVIO if self.is_nv2a() => 0,
                PRMFB..PRMVIO => {
                    let addr = off - PRMFB + 0xa_0000;
                    match write {
                        Some(v) => (0..size as u32).for_each(|i| self.vga.mem_write8(addr + i, (v >> (8 * i)) as u8)),
                        None => return (0..size as u32).fold(0, |v, i| v | (self.vga.mem_read8(addr + i) as u32) << (8 * i)),
                    }
                    0
                }
                PRMVIO | PRMCIO | PRMDIO if (0x3b0..0x3e0).contains(&(off & 0xfff)) => {
                    let port = (off & 0xfff) as u16;
                    match write {
                        Some(v) => self.vga_write(port, size, v),
                        None => return self.vga_read(port, size),
                    }
                    0
                }
                _ => self.register(off, size, write),
            },
        };
        self.note(|| match write {
            Some(v) => format!("W{size} {off:#08x} = {v:#x}"),
            None => format!("R{size} {off:#08x} = {v:#x}"),
        });
        v
    }

    fn register(&mut self, off: u32, size: u8, write: Option<u32>) -> u32 {
        let reg = off & !3;
        let shift = (off & 3) * 8;
        let mask = if size >= 4 { u32::MAX } else { ((1u32 << (8 * size as u32)) - 1) << shift };
        match write {
            None => (self.read_reg(reg) & mask) >> shift,
            Some(v) => {
                self.write_reg(reg, v << shift & mask, mask);
                0
            }
        }
    }

    fn ramin_access(&mut self, off: u32, size: u8, write: Option<u32>) -> u32 {
        let shift = (off & 3) * 8;
        let mask = if size >= 4 { u32::MAX } else { ((1u32 << (8 * size as u32)) - 1) << shift };
        let old = self.ramin_read(off);
        match write {
            Some(v) => {
                self.ramin_write(off, old & !mask | v << shift & mask);
                self.fifo.forget_fetched();
                self.note(|| format!("ramin W{size} {off:#07x} = {v:#x}"));
                0
            }
            None => (old & mask) >> shift,
        }
    }

    fn read_reg(&mut self, reg: u32) -> u32 {
        match reg {
            PMC_BOOT_0 if self.is_nv2a() => NV2A_BOOT_0,
            PMC_BOOT_0 => 0x0202_0000 | PCI_REVISION as u32,
            PVIDEO_STOP | PFB_WBC if self.is_nv2a() => 0,
            PMC_INTR | PMC_INTR_READ => self.irq_inputs().pending_at(self.now_ns),
            PBUS_CONFIG..=0x18ff => {
                let i = (reg - PBUS_CONFIG) as usize;
                u32::from_le_bytes(self.config[i..i + 4].try_into().unwrap())
            }
            0x2000..=0x3fff => self.fifo_read(reg),
            PTIMER_TIME_LOW => self.time() as u32,
            PTIMER_TIME_HIGH => (self.time() >> 32) as u32 & 0x1fff_ffff,
            PGRAPH..=0x40_7fff => self.graph_read(reg),
            PCRTC_INTR => (self.frame() > self.vblank_acked) as u32,
            PCRTC_RASTER => self.raster() | (self.in_vblank() as u32 * RASTER_VBLANK),
            PRAMDAC_PLL_TEST => u32::MAX,
            PRAMDAC_SET if self.is_nv2a() => self.reg(reg) & 1 | (self.reg(reg) & 1) << 4,
            PRAMDAC_TEST_CONTROL => self.reg(reg) | TEST_SENSE,
            _ => self.reg(reg),
        }
    }

    fn write_reg(&mut self, reg: u32, v: u32, mask: u32) {
        let new = self.reg(reg) & !mask | v;
        match reg {
            PMC_BOOT_0 | PMC_INTR_READ | PFB_MEM_AMOUNT | PCRTC_RASTER => {}
            PMC_INTR => self.set_reg(PMC_INTR, new & INTR_SOFTWARE),
            PMC_ENABLE => {
                let off = self.reg(reg) & !new;
                self.set_reg(reg, new);
                if off & ENABLE_PFIFO != 0 {
                    self.reset_fifo();
                }
                if off & ENABLE_PGRAPH != 0 {
                    self.reset_graph();
                }
            }
            PBUS_CONFIG..=0x18ff => {
                let first = mask.trailing_zeros() / 8;
                let size = mask.count_ones() / 8;
                let offset = (reg - PBUS_CONFIG + first) as u8;
                self.config_writes.push(ConfigWrite { offset, size: size as u8, value: v >> (first * 8) });
            }
            0x2000..=0x3fff => self.fifo_write(reg, v, new),
            PVIDEO..=0x8fff => self.overlay_write(reg, v, new),
            PTIMER_INTR => self.set_reg(reg, self.reg(reg) & !v),
            PTIMER_TIME_LOW => self.set_time_part(0, new),
            PTIMER_TIME_HIGH => self.set_time_part(32, new & 0x1fff_ffff),
            PTIMER_ALARM => {
                self.set_reg(reg, new);
                self.set_alarm(new);
            }
            PTIMER_CLOCK_DIV | PTIMER_CLOCK_MUL | PRAMDAC_NVPLL if self.is_nv2a() => self.change_rate(reg, new),
            PSTRAPS if self.is_nv2a() => self.set_reg(reg, new),
            PSTRAPS => self.set_reg(reg, if new & STRAPS_OVERRIDE != 0 { new } else { STRAPS }),
            PGRAPH..=0x40_7fff => self.graph_write(reg, v, new),
            PCRTC_INTR => {
                if v & 1 != 0 {
                    self.vblank_acked = self.frame();
                }
            }
            PCRTC_START => {
                let start = new & (self.vram_size() as u32 - 4);
                self.graph.flips += (start != self.reg(reg)) as u64;
                self.set_reg(reg, start);
                self.vga.touch();
            }
            _ => {
                self.set_reg(reg, new);
                if reg == PRAMDAC_GENERAL_CONTROL {
                    self.vga.set_dac_8bit(new & GENERAL_DAC_8BIT != 0);
                }
                if reg >= 0x60_0000 {
                    self.vga.touch();
                }
            }
        }
    }

    /// A legacy VGA port, or the same register through BAR0.
    pub fn vga_read(&mut self, port: u16, size: u8) -> u32 {
        let v = (0..size as u16).fold(0, |v, i| v | (self.vga_read8(port + i) as u32) << (8 * i));
        if self.rma_mode().is_none() {
            self.note(|| format!("vga R{size} {port:#05x} = {v:#x}"));
        }
        v
    }

    pub fn vga_write(&mut self, port: u16, size: u8, v: u32) {
        if self.rma_mode().is_none() {
            self.note(|| format!("vga W{size} {port:#05x} = {v:#x}"));
        }
        for i in 0..size as u16 {
            self.vga_write8(port + i, (v >> (8 * i)) as u8);
        }
    }

    /// Which half of the VGA's ports the CRTC answers at.
    fn crtc_port(&mut self, port: u16) -> Option<u16> {
        let color = self.vga.io_read(0x3cc, 1, self.now_ns).is_some_and(|m| m & 1 != 0);
        (port & 0xfff0 == if color { 0x3d0 } else { 0x3b0 }).then_some(port & 0xf)
    }

    fn rma_mode(&self) -> Option<u8> {
        let v = self.vga.crtc(cr::RMA);
        (v & 1 != 0).then_some(v >> 1 & 7)
    }

    fn vga_read8(&mut self, port: u16) -> u8 {
        if let 0x3d0..=0x3d3 = port
            && let Some(mode) = self.rma_mode()
        {
            let v = match mode {
                0 => 0x2b16_d065,
                1 => self.rma.address,
                _ if port & 3 == 0 || port & 3 == 2 => {
                    self.rma.data = self.access(self.rma.address, 4, None);
                    self.rma.data
                }
                _ => self.rma.data,
            };
            return (v >> (8 * (port & 3))) as u8;
        }
        let index = self.vga.crtc_index();
        match self.crtc_port(port) {
            Some(5) => match index {
                cr::DDC1_STATUS => {
                    let scl = self.vga.crtc(cr::DDC1_WRITE) & 0x20 != 0;
                    (scl as u8) << 2 | (self.monitor.sda_line() as u8) << 3
                }
                cr::DDC0_STATUS => {
                    let v = self.vga.crtc(cr::DDC0_WRITE);
                    (v & 0x20) >> 3 | (v & 0x10) >> 1
                }
                _ => self.vga.crtc(index),
            },
            Some(0xa) if self.extended() => {
                self.vga.io_read(port, 1, self.now_ns);
                self.input_status1()
            }
            _ => self.vga.io_read(port, 1, self.now_ns).unwrap_or(0xff) as u8,
        }
    }

    fn vga_write8(&mut self, port: u16, v: u8) {
        if let 0x3d0..=0x3d3 = port
            && let Some(mode) = self.rma_mode()
        {
            let shift = 8 * (port & 3);
            let slot = if mode == 1 { &mut self.rma.address } else { &mut self.rma.data };
            *slot = *slot & !(0xff << shift) | (v as u32) << shift;
            if mode > 1 && port & 3 == 3 {
                self.access(self.rma.address, 4, Some(self.rma.data));
            }
            return;
        }
        if self.crtc_port(port) == Some(5) {
            return self.crtc_write(self.vga.crtc_index(), port, v);
        }
        self.vga.io_write(port, 1, v as u32);
    }

    fn crtc_write(&mut self, index: u8, port: u16, v: u8) {
        let v = match index {
            cr::LOCK => match v {
                cr::UNLOCK => 3,
                _ => 0,
            },
            cr::REPAINT_0.. if self.vga.crtc(cr::LOCK) == 0 => return,
            _ => v,
        };
        self.vga.io_write(port, 1, v as u32);
        match index {
            // The Xbox's modes leave other values there than PCRTC has.
            cr::START_HIGH | cr::START_LOW | cr::REPAINT_0 | cr::CURSOR_0 | cr::CURSOR_1 | cr::CURSOR_2 if self.is_nv2a() => {}
            cr::START_HIGH | cr::START_LOW | cr::REPAINT_0 => self.start_from_crtc(),
            cr::WRITE_BANK | cr::READ_BANK | cr::PIXEL => self.extended_mode_changed(),
            cr::CURSOR_0 | cr::CURSOR_1 | cr::CURSOR_2 => self.cursor_from_crtc(),
            cr::DDC1_WRITE => self.monitor.drive(v & 0x20 != 0, v & 0x10 != 0),
            _ => {}
        }
    }

    /// In extended modes 0xa0000 shows VRAM as it is, from a bank of 32 KiB on.
    pub(crate) fn extended_mode_changed(&mut self) {
        let window = |bank: u8| [bank as u32 * 0x8000, (bank as u32 + 1) * 0x8000];
        let banks = BankWindow { read: window(self.vga.crtc(cr::READ_BANK)), write: window(self.vga.crtc(cr::WRITE_BANK)) };
        self.vga.set_bank_window(self.extended().then_some(banks));
    }
}
