//! ATI Radeon 9700 Pro (R300), X300 (RV370) and X1600 (RV530): the PCI function's registers
//! and its legacy VGA.
//!
//! The register file is reached three ways, all ending in [`Radeon::access`]:
//! BAR2 (64 KiB of MMIO), BAR1 (256 I/O ports that mirror the first 256 bytes
//! of MMIO), and MM_INDEX/MM_DATA, which reach any register or VRAM through
//! those first bytes. The legacy VGA keeps its planes interleaved at the start
//! of VRAM, as QEMU's stdvga and ati-vga do.

mod avivo;
mod card;
mod cp;
mod crtc;
mod engine;
mod i2c;
mod mem;
mod names;
mod pcie;
mod r3d;
pub mod regs;
mod rv530;

#[cfg(test)]
mod card_tests;
#[cfg(test)]
mod cp_tests;
#[cfg(test)]
mod engine_tests;
#[cfg(test)]
mod tests;

use std::io::Write;

pub use card::{Card, CardTurn, CardWait, Presenter};
pub use crtc::Mode;
pub use mem::{BusMemory, NoBus};
use regs::*;
pub use vga::Trace;
use vga::{Vga, ddc};

pub const PCI_VENDOR: u16 = 0x1002;
/// Radeon 9700 Pro ("ND"), the ID in the supplied ROM's PCI data structure.
pub const PCI_DEVICE: u16 = 0x4e44;
/// Radeon X300, for video BIOSes without an ID of their own.
pub const PCI_DEVICE_X300: u16 = 0x5b60;
/// Mobility Radeon X1600 (M56), for video BIOSes without an ID of their own.
pub const PCI_DEVICE_X1600: u16 = 0x71c5;
pub const PCI_CLASS: u32 = 0x03_00_00;
pub const IO_SIZE: u32 = 256;
pub const MMIO_SIZE: u32 = 64 << 10;

/// The graphics chip on the card.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Chip {
    /// Radeon 9700 Pro, for AGP.
    #[default]
    R300,
    /// Radeon X300, for PCI Express: the R300's engines and display with fewer pipes.
    Rv370,
    /// Radeon X1600, for PCI Express.
    Rv530,
}

impl Chip {
    /// Bytes of VRAM on the card, which is also the size of BAR0.
    pub const fn vram_size(self) -> usize {
        match self {
            Chip::R300 | Chip::Rv370 => 128 << 20,
            Chip::Rv530 => 256 << 20,
        }
    }

    /// Size of one of the two apertures in BAR0, which CONFIG_APER_SIZE
    /// reports, as in QEMU's ati-vga (hw/display/ati.c, BALATON Zoltan).
    pub const fn aperture(self) -> u32 {
        self.vram_size() as u32 / 2
    }

    /// Bytes of VRAM that BAR0 reaches.
    pub const fn visible_vram(self) -> usize {
        match self {
            Chip::R300 => self.aperture() as usize,
            Chip::Rv370 | Chip::Rv530 => self.vram_size(),
        }
    }

    /// True for the cards with a PCI Express block, whose GART's table is in VRAM.
    pub(crate) const fn express(self) -> bool {
        !matches!(self, Chip::R300)
    }
}

/// The VGA port where ATI's cards report bits 15:8 of their I/O BAR.
const GENENB: u16 = 0x3c3;

/// Where an access to the register file came from, for the trace.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Source {
    /// BAR2.
    Mmio,
    /// BAR1.
    Io,
    /// MM_INDEX/MM_DATA.
    Indexed,
    /// A packet the command processor executed.
    Cp,
}

/// Bus addresses of the BARs, as the PCI configuration space last placed them.
#[derive(Clone, Copy, Default, Debug)]
pub struct Bars {
    pub fb: u32,
    pub io: u16,
    pub mmio: u32,
}

#[derive(snapshot::Snap)]
pub struct Radeon {
    #[snap(skip)]
    chip: Chip,
    vga: Vga,
    #[snap(skip)]
    rom: Vec<u8>,
    regs: Vec<u32>,
    indirect: rv530::Indirect,
    avivo: avivo::Avivo,
    pll: [u32; 64],
    #[snap(skip)]
    pub bars: Bars,
    /// The PCI configuration space, which MMIO mirrors at `MMIO_CONFIG_R300` or `MMIO_CONFIG_R500`.
    #[snap(skip)]
    pub config: [u8; 256],
    #[snap(skip)]
    now_ns: u64,
    /// Frames whose vertical blank CRTC_STATUS and GEN_INT_STATUS have been acknowledged up to.
    vblank_acked: [u64; 2],
    /// GEN_INT_STATUS bits other than the vertical blank, which follows the clock.
    int_status: u32,
    cp: cp::Cp,
    engine: engine::Engine,
    i2c: i2c::I2cEngine,
    r3d: r3d::ThreeD,
    /// The monitor on the VGA connector's DDC lines.
    monitor: ddc::Ddc,
    #[snap(skip)]
    trace: Option<Trace>,
    #[snap(skip)]
    metal: Option<Box<r3d::metal::MetalR3d>>,
    #[snap(skip)]
    fences: r3d::Fences,
    /// Set while a worker thread runs the ring: ring kicks only set `ring_kicked`.
    #[snap(skip)]
    defer_ring: bool,
    #[snap(skip)]
    ring_kicked: bool,
    #[snap(skip)]
    msi_rearmed: bool,
    /// What the worker thread shares without the lock, for status reads.
    #[snap(skip)]
    status: std::sync::Arc<card::Status>,
}

/// Metal may still be drawing into VRAM: the backend waits for it while
/// `vga`, which owns VRAM, is alive.
impl Drop for Radeon {
    fn drop(&mut self) {
        self.metal = None;
    }
}

impl Radeon {
    /// A graphics card with its video BIOS, or without one the chip that a Mac
    /// has built in for its own panel.
    pub fn new(chip: Chip, rom: Vec<u8>) -> Self {
        let monitor = ddc::Ddc::new(rom.is_empty());
        let mut r = Radeon {
            chip,
            vga: Vga::with_vram(chip.vram_size() + r3d::STAGING, false),
            rom,
            regs: vec![0; MMIO_SIZE as usize / 4],
            indirect: rv530::Indirect::default(),
            avivo: avivo::Avivo::default(),
            pll: [0; 64],
            bars: Bars::default(),
            config: [0; 256],
            now_ns: 0,
            vblank_acked: [0; 2],
            int_status: 0,
            cp: cp::Cp::default(),
            engine: engine::Engine::default(),
            i2c: i2c::I2cEngine::default(),
            r3d: r3d::ThreeD::default(),
            monitor,
            trace: None,
            metal: None,
            fences: r3d::Fences::default(),
            defer_ring: false,
            ring_kicked: false,
            msi_rearmed: false,
            status: Default::default(),
        };
        r.reset();
        r
    }

    /// Power-on register values.
    pub fn reset(&mut self) {
        self.regs.fill(0);
        self.indirect = rv530::Indirect::default();
        self.avivo = avivo::Avivo::default();
        self.pll = [0; 64];
        self.int_status = 0;
        self.cp = cp::Cp::default();
        self.engine.reset();
        self.i2c = i2c::I2cEngine::default();
        self.r3d = r3d::ThreeD::default();
        for r in [DEFAULT_SC_BOTTOM_RIGHT, SC_BOTTOM_RIGHT] {
            self.regs[r as usize / 4] = 0x1fff_1fff;
            self.engine_register_written(r, 0x1fff_1fff, &mut NoBus);
        }
        self.regs[DP_WRITE_MASK as usize / 4] = u32::MAX;
        self.regs[CLR_CMP_MASK as usize / 4] = u32::MAX;
        self.vga.set_bank_window(None);
        self.monitor = ddc::Ddc::new(self.rom.is_empty());
    }

    pub fn set_trace(&mut self, out: Box<dyn Write + Send>) {
        self.trace = Some(Trace::new(out));
    }

    /// Writes a free-form line to the trace, if there is one.
    pub fn note(&mut self, text: &str) {
        if let Some(t) = &mut self.trace {
            t.line(text.to_string());
        }
    }

    pub fn set_time(&mut self, now_ns: u64) {
        self.now_ns = now_ns;
    }

    pub(crate) fn vram_size(&self) -> usize {
        self.chip.vram_size()
    }

    pub fn rom(&self) -> &[u8] {
        &self.rom
    }

    pub fn vga(&mut self) -> &mut Vga {
        &mut self.vga
    }

    pub fn vram(&self) -> &[u8] {
        &self.vga.vram()[..self.vram_size()]
    }

    pub fn vram_mut(&mut self) -> &mut [u8] {
        self.vram_written();
        self.guest_vram()
    }

    /// `vram_mut` for writes that drawing already knows about.
    pub(crate) fn guest_vram(&mut self) -> &mut [u8] {
        let size = self.vram_size();
        &mut self.vga.vram_mut()[..size]
    }

    pub fn mmio_read(&mut self, off: u32, size: u8) -> u32 {
        self.access(Source::Mmio, off, size, None, &mut NoBus)
    }

    /// Writes a register. `mem` is what the card reaches by bus mastering.
    pub fn mmio_write(&mut self, off: u32, size: u8, v: u32, mem: &mut dyn BusMemory) {
        self.access(Source::Mmio, off, size, Some(v), mem);
    }

    pub fn io_read(&mut self, off: u16, size: u8) -> u32 {
        self.access(Source::Io, off as u32 & 0xff, size, None, &mut NoBus)
    }

    pub fn io_write(&mut self, off: u16, size: u8, v: u32, mem: &mut dyn BusMemory) {
        self.access(Source::Io, off as u32 & 0xff, size, Some(v), mem);
    }

    /// A legacy VGA port. None if the VGA does not decode it.
    pub fn vga_io_read(&mut self, port: u16, size: u8) -> Option<u32> {
        let v = match port {
            GENENB if self.chip.express() && size == 1 => self.bars.io as u32 >> 8,
            _ => self.vga.io_read(port, size, self.now_ns)?,
        };
        if port != GENENB && let Some(t) = &mut self.trace {
            t.line(format!("vga R{size} {port:#05x} = {v:#x}"));
        }
        Some(v)
    }

    pub fn vga_io_write(&mut self, port: u16, size: u8, v: u32) -> bool {
        let ours = self.vga.io_write(port, size, v);
        if ours && let Some(t) = &mut self.trace {
            t.line(format!("vga W{size} {port:#05x} = {v:#x}"));
        }
        if ours && self.chip != Chip::Rv530 && port & 0xfff0 == if self.vga_mono() { 0x3b0 } else { 0x3d0 } {
            let data = matches!((port & 0xf, size), (4, 2..) | (5, _));
            if data {
                self.shadow_vga_crtc(self.vga.crtc_index());
            }
        }
        ours
    }

    fn vga_mono(&mut self) -> bool {
        self.vga.io_read(0x3cc, 1, self.now_ns).is_some_and(|m| m & 1 == 0)
    }

    // The ROM's mode set writes CR12 and checks that CRTC_V_TOTAL_DISP follows,
    // or it never clears CRTC_EXT_DISP_EN again.
    fn shadow_vga_crtc(&mut self, index: u8) {
        let cr = |i: u8| self.vga.crtc(i) as u32;
        let ov = cr(7);
        let field = |reg: u32, shift: u32, bits: u32, v: u32| {
            let mask = ((1u32 << bits) - 1) << shift;
            (reg & !mask) | ((v << shift) & mask)
        };
        match index {
            0 => {
                let r = field(self.reg(CRTC_H_TOTAL_DISP), 0, 10, cr(0) + 4);
                self.regs[CRTC_H_TOTAL_DISP as usize / 4] = r;
            }
            1 => {
                let r = field(self.reg(CRTC_H_TOTAL_DISP), 16, 9, cr(1));
                self.regs[CRTC_H_TOTAL_DISP as usize / 4] = r;
            }
            6 | 7 | 0x12 => {
                let total = cr(6) | (ov & 1) << 8 | (ov & 0x20) << 4;
                let disp = cr(0x12) | (ov & 2) << 7 | (ov & 0x40) << 3;
                let r = field(self.reg(CRTC_V_TOTAL_DISP), 0, 11, total + 1);
                self.regs[CRTC_V_TOTAL_DISP as usize / 4] = field(r, 16, 11, disp);
            }
            _ => {}
        }
    }

    /// Reads or writes `size` bytes of the register file at byte offset `off`.
    pub fn access(&mut self, src: Source, off: u32, size: u8, write: Option<u32>, mem: &mut dyn BusMemory) -> u32 {
        let reg = off & 0xfffc;
        let shift = (off & 3) * 8;
        let lanes = if size >= 4 { u32::MAX } else { (1u32 << (8 * size as u32)) - 1 };
        let mask = lanes << shift;
        match reg {
            MM_DATA => {
                let index = self.regs[MM_INDEX as usize / 4];
                if index & 0x8000_0000 != 0 {
                    return self.vram_dword(index & 0x7fff_fffc, shift, mask, write);
                }
                return self.access(Source::Indexed, (index & 0xfffc) + (off & 3), size, write, mem);
            }
            CLOCK_CNTL_DATA => return self.pll_access(shift, mask, write),
            _ => {}
        }
        match write {
            None => {
                let v = (self.read_reg(reg) & mask) >> shift;
                if reg != MM_INDEX && reg != CLOCK_CNTL_INDEX {
                    self.trace_reg(src, 'R', size, off, v);
                }
                v
            }
            Some(v) => {
                let v = (v << shift) & mask;
                if reg != MM_INDEX && reg != CLOCK_CNTL_INDEX {
                    self.trace_reg(src, 'W', size, off, v >> shift);
                }
                self.write_reg(reg, v, mask, mem);
                0
            }
        }
    }

    fn vram_dword(&mut self, addr: u32, shift: u32, mask: u32, write: Option<u32>) -> u32 {
        let a = addr as usize % self.vram_size();
        let mut d = u32::from_le_bytes(self.vga.vram()[a..a + 4].try_into().unwrap());
        match write {
            None => (d & mask) >> shift,
            Some(v) => {
                d = (d & !mask) | ((v << shift) & mask);
                self.vram_written();
                self.vga.vram_mut()[a..a + 4].copy_from_slice(&d.to_le_bytes());
                0
            }
        }
    }

    fn pll_access(&mut self, shift: u32, mask: u32, write: Option<u32>) -> u32 {
        let index_reg = self.regs[CLOCK_CNTL_INDEX as usize / 4];
        let index = (index_reg & 0x3f) as usize;
        match write {
            None => {
                let v = self.read_pll(index);
                let name = names::pll_name(index as u32);
                if let Some(t) = &mut self.trace {
                    t.line(format!("pll R {index:#04x} {name} = {v:#010x}"));
                }
                (v & mask) >> shift
            }
            Some(v) => {
                let v = (v << shift) & mask;
                let enabled = index_reg & PLL_WR_EN != 0;
                let name = names::pll_name(index as u32);
                if let Some(t) = &mut self.trace {
                    let note = if enabled { "" } else { " (PLL_WR_EN clear: dropped)" };
                    t.line(format!("pll W {index:#04x} {name} = {:#010x} mask {mask:#010x}{note}", v));
                }
                if enabled {
                    self.write_pll(index, v, mask);
                }
                0
            }
        }
    }

    fn read_pll(&self, index: usize) -> u32 {
        match index {
            PPLL_REF_DIV | P2PLL_REF_DIV => self.pll[index] & !PLL_ATOMIC_UPDATE,
            PLL_CHIP_ID if self.chip == Chip::Rv530 => u16::from_le_bytes([self.config[2], self.config[3]]) as u32,
            _ => self.pll[index],
        }
    }

    fn write_pll(&mut self, index: usize, v: u32, mask: u32) {
        let p = &mut self.pll[index];
        *p = (*p & !mask) | (v & mask);
    }

    fn read_reg(&mut self, reg: u32) -> u32 {
        let busy = idle_polled(reg) && self.engine_busy();
        if idle_polled(reg) && (!self.defer_ring || idle_polled_blind(reg)) {
            self.gpu_sync();
        } else if (SCRATCH_REG0..=SCRATCH_REG7).contains(&reg) && !self.fences.is_empty() {
            let done = self.metal.as_mut().map_or(u64::MAX, |m| m.finished());
            self.retire_fences(done);
        }
        if self.chip.express()
            && let Some(v) = self.pcie_read(reg)
        {
            return v;
        }
        if self.chip == Chip::Rv530
            && let Some(v) = self.rv530_read(reg)
        {
            return v;
        }
        match reg {
            CRTC_STATUS => {
                let saved = if self.frame() > self.vblank_acked[0] { CRTC_VBLANK_SAVE } else { 0 };
                saved | (self.in_vblank() as u32 * CRTC_VBLANK_CUR)
            }
            GEN_INT_STATUS => self.gen_int_status(),
            CP_RB_RPTR => self.cp_rptr(),
            I2C_DATA => self.i2c.pop() as u32,
            WAIT_UNTIL if self.chip == Chip::Rv530 => !busy as u32 * WAIT_2D_3D_IDLE,
            CP_STAT if busy => CP_BUSY | CSF_RING_BUSY,
            CP_STAT | CP_CSQ_STAT => 0,
            0x0790 | 0x07b0 | 0x0a10 => IDLE_QUEUE_STATUS.iter().find(|e| e.0 == reg).map_or(0, |e| e.1),
            RB2D_DSTCACHE_CTLSTAT | DSTCACHE_CTLSTAT | RB3D_DSTCACHE_CTLSTAT | R300_RB3D_DSTCACHE_CTLSTAT | R300_RB3D_ZCACHE_CTLSTAT => {
                (self.reg(reg) & !CACHE_BUSY) | (busy as u32 * CACHE_BUSY)
            }
            DAC_CNTL => {
                let v = self.reg(DAC_CNTL);
                if v & DAC_CMP_EN != 0 { v | DAC_CMP_OUTPUT } else { v & !DAC_CMP_OUTPUT }
            }
            GPIO_VGA_DDC | GPIO_DVI_DDC | GPIO_MONID | GPIO_CRT2_DDC => {
                let v = self.reg(reg);
                let (scl, mut sda) = gpio_lines(v);
                if reg == GPIO_VGA_DDC {
                    sda &= self.monitor.sda_line();
                }
                (v & !(GPIO_Y_0 | GPIO_Y_1)) | ((sda as u32) * GPIO_Y_0) | ((scl as u32) * GPIO_Y_1)
            }
            CRTC_VLINE_CRNT_VLINE => self.vline() << 16,
            CRTC_CRNT_FRAME => self.frame() as u32 & 0x1f_ffff,
            PALETTE_DATA | PALETTE_30_DATA => {
                let index = self.reg(PALETTE_INDEX);
                let [r, g, b] = self.vga.dac_entry((index >> 16) as u8);
                self.regs[PALETTE_INDEX as usize / 4] = (index & !0x00ff_0000) | ((index + 0x1_0000) & 0x00ff_0000);
                if reg == PALETTE_DATA {
                    (r as u32) << 16 | (g as u32) << 8 | b as u32
                } else {
                    (r as u32) << 22 | (g as u32) << 12 | (b as u32) << 2
                }
            }
            // For A11, the first R300 silicon, Catalyst zeroes COLORPITCH0's pitch before
            // each 2D blit and leaves it there for the 3D draws after it.
            CONFIG_CNTL => (self.reg(CONFIG_CNTL) & !CFG_ATI_REV_ID_MASK) | CFG_ATI_REV_A13,
            CONFIG_APER_0_BASE => self.bars.fb,
            CONFIG_APER_1_BASE => self.bars.fb.wrapping_add(self.chip.aperture()),
            CONFIG_APER_SIZE => self.chip.aperture(),
            CONFIG_REG_1_BASE => self.bars.mmio,
            CONFIG_REG_APER_SIZE => MMIO_SIZE,
            RBBM_STATUS => RBBM_FIFOCNT_IDLE | (busy as u32 * RBBM_ACTIVE),
            IDCT_STATUS => self.reg(IDCT_STATUS) | IDCT_IDLE,
            MC_STATUS => self.reg(MC_STATUS) | MC_STATUS_IDLE,
            0x1fc0..=0x1fdc if reg & 4 == 0 => match self.reg(reg) {
                0 => RNG_READY,
                v if v & RNG_FLUSH != 0 => 0,
                _ => RNG_BUSY,
            },
            0x1fc0..=0x1fdc => self.random_word(reg),
            MMIO_CONFIG_R300..=0x0ffc => {
                let i = (reg - MMIO_CONFIG_R300) as usize;
                u32::from_le_bytes(self.config[i..i + 4].try_into().unwrap())
            }
            _ => self.regs[reg as usize / 4],
        }
    }

    /// Registers the RV530 has in place of the R300's.
    fn rv530_read(&mut self, reg: u32) -> Option<u32> {
        match reg {
            0x0050..=0x006c | 0x00b0..=0x00b8 | CONFIG_CNTL | 0x0148..=0x0150 | 0x0200..=0x03ff | MMIO_CONFIG_R300..=0x0fff => Some(self.reg(reg)),
            _ => self.indirect_read(reg).or_else(|| self.avivo_read(reg)),
        }
    }

    fn write_reg(&mut self, reg: u32, v: u32, mask: u32, mem: &mut dyn BusMemory) {
        if fence_written(reg, v & mask) {
            self.gpu_sync();
        }
        self.poll_fences(mem);
        let old = self.reg(reg);
        let scratch = match reg {
            SCRATCH_REG0..=SCRATCH_REG7 => Some((reg - SCRATCH_REG0) / 4),
            CP_RESYNC_DATA => Some(self.reg(CP_RESYNC_ADDR) & 7),
            _ => None,
        };
        if let Some(n) = scratch
            && self.defer_fence(n, (old & !mask) | (v & mask))
        {
            return;
        }
        if self.chip.express() && self.pcie_write(reg, v, mask) || self.chip == Chip::Rv530 && self.indirect_write(reg, v, mask) {
            return;
        }
        let legacy = self.chip != Chip::Rv530;
        let new = (old & !mask) | (v & mask);
        if reg == self.flip_reg() {
            self.defer_flip(old, new);
        }
        match reg {
            // Vista's driver parks the pitch at 0 before mid-buffer 2D blits and
            // draws again without restoring it, so a zero pitch keeps the old state.
            r3d::regs::RB3D_COLORPITCH0 if new & 0x3ffe == 0 => return,
            CRTC_STATUS if legacy => {
                if new & CRTC_VBLANK_SAVE != 0 {
                    self.vblank_acked[0] = self.frame();
                }
                return;
            }
            GEN_INT_STATUS => {
                if legacy && v & mask & (VSYNC_INT | CRTC_VBLANK_STAT) != 0 {
                    self.vblank_acked[1] = self.frame();
                }
                self.int_status &= !(v & mask & (SW_INT_TEST | GUIDMA_INT));
                if v & mask & SW_INT_FIRE != 0 {
                    self.int_status |= SW_INT_TEST;
                }
                return;
            }
            MSI_REARM_EN if self.chip.express() => self.msi_rearmed |= v & mask & MSI_REARM != 0,
            PALETTE_DATA | PALETTE_30_DATA if legacy => {
                let rgb = if reg == PALETTE_DATA {
                    [(new >> 16) as u8, (new >> 8) as u8, new as u8]
                } else {
                    [(new >> 22) as u8, (new >> 12) as u8, (new >> 2) as u8]
                };
                let index = self.reg(PALETTE_INDEX);
                self.vga.set_dac_entry(index as u8, rgb);
                self.regs[PALETTE_INDEX as usize / 4] = (index & !0xff) | ((index + 1) & 0xff);
                return;
            }
            _ => {}
        }
        self.regs[reg as usize / 4] = new;
        if !legacy && self.avivo_written(reg, new) {
            return;
        }
        match reg {
            0x1fc0..=0x1fdc if reg & 4 != 0 => {
                self.regs[reg as usize / 4 - 1] = RNG_BUSY;
                return;
            }
            I2C_CNTL_0 if !legacy => {
                let nack = if new & I2C_GO != 0 { I2C_NACK } else { 0 };
                self.regs[reg as usize / 4] = new & !(I2C_GO | I2C_ABORT) | nack;
                return;
            }
            I2C_CNTL_0 => {
                let cntl0 = self.i2c.control(new, self.reg(I2C_CNTL_1), self.monitor.edid());
                self.regs[reg as usize / 4] = cntl0;
                return;
            }
            I2C_DATA => return self.i2c.push(new as u8),
            AIC_PT_BASE_MAC => {
                self.regs[AIC_PT_BASE as usize / 4] = new;
                return;
            }
            _ => {}
        }
        if self.cp_register_written(reg, mem)
            || self.engine_register_written(reg, new, mem)
            || self.r3d_register_written(reg, new)
            || self.zpass_written(reg, new, mem)
        {
            return;
        }
        if !legacy {
            return;
        }
        match reg {
            DAC_CNTL => self.vga.set_dac_8bit(new & DAC_8BIT_EN != 0),
            GPIO_VGA_DDC => {
                let (scl, sda) = gpio_lines(new);
                self.monitor.drive(scl, sda);
            }
            CRTC_GEN_CNTL | CRTC_EXT_CNTL | MEM_VGA_WP_SEL | MEM_VGA_RP_SEL => {
                self.update_bank_window();
                self.vga.touch();
            }
            0x0200..=0x027c => self.vga.touch(),
            _ => {}
        }
    }

    // Page units of 8 KiB, or 32 KiB with VGA_ATI_LINEAR, follow 86Box's Rage 128
    // model (vid_ati_rage128_display.c); this ROM's VBE window calls agree.
    fn update_bank_window(&mut self) {
        let ext = self.reg(CRTC_EXT_CNTL);
        let paged = match self.chip {
            Chip::R300 | Chip::Rv370 => self.extended() || ext & VGA_MEM_PS_EN != 0,
            Chip::Rv530 => ext & VGA_MEM_PS_EN != 0,
        };
        let shift = if ext & VGA_ATI_LINEAR != 0 { 15 } else { 13 };
        let pages = |r: u32| [(r & 0x3ff) << shift, ((r >> 16) & 0x3ff) << shift];
        let w = paged.then(|| vga::BankWindow { read: pages(self.reg(MEM_VGA_RP_SEL)), write: pages(self.reg(MEM_VGA_WP_SEL)) });
        self.vga.set_bank_window(w);
    }

    fn trace_reg(&mut self, src: Source, dir: char, size: u8, off: u32, v: u32) {
        if self.chip == Chip::Rv530 && dir == 'R' && off & 0xfffc == BIOS_1_SCRATCH {
            return;
        }
        let indirect = self.trace.as_ref().and_then(|_| self.indirect_name(off & 0xfffc));
        if let Some(t) = &mut self.trace {
            let src = match src {
                Source::Mmio => "mmio",
                Source::Io => "io",
                Source::Indexed => "idx",
                Source::Cp => "cp",
            };
            let name = match self.chip {
                Chip::R300 | Chip::Rv370 => names::mmio_name(off & 0xfffc),
                Chip::Rv530 => names::rv530_name(off & 0xfffc),
            };
            let name = indirect.as_deref().unwrap_or(name);
            let byte = if off & 3 != 0 { format!("+{}", off & 3) } else { String::new() };
            t.line(format!("{src} {dir}{size} {:#06x}{byte} {name} = {v:#x}", off & 0xfffc));
        }
    }

    /// Draws the current picture into `out` as 0x00RRGGBB pixels.
    pub fn render(&mut self, out: &mut Vec<u32>) -> Option<(u32, u32)> {
        if self.extended() {
            return self.render_extended(out, true).flatten();
        }
        self.vga.render(out)
    }

    /// Like `render`, but if `wait` is false and Metal still draws into the
    /// visible buffer, returns None instead of waiting.
    pub fn render_unless_drawing(&mut self, out: &mut Vec<u32>, wait: bool) -> Option<Option<(u32, u32)>> {
        if self.extended() {
            return self.render_extended(out, wait);
        }
        Some(self.vga.render(out))
    }

    /// The next word of a random source channel's data register, which keeps
    /// the generator's state. SplitMix64's finalizer (Sebastiano Vigna).
    fn random_word(&mut self, reg: u32) -> u32 {
        let mut z = (self.reg(reg) as u64) << 32 ^ self.now_ns ^ 0x9e37_79b9_7f4a_7c15;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        let word = ((z ^ (z >> 31)) as u32).max(1);
        self.regs[reg as usize / 4] = word;
        word
    }

    /// GEN_INT_STATUS: the latched vertical blank and the software interrupt.
    fn gen_int_status(&self) -> u32 {
        let vblank = if self.frame() > self.vblank_irq_acked() { VSYNC_INT | CRTC_VBLANK_STAT } else { 0 };
        self.int_status | vblank & self.vblank_source()
    }

    /// The vertical blank bits GEN_INT_STATUS shows.
    fn vblank_source(&self) -> u32 {
        match self.chip {
            Chip::R300 | Chip::Rv370 => u32::MAX,
            Chip::Rv530 => self.irq_enable() & CRTC_VBLANK_STAT,
        }
    }

    /// Level of the card's INTA line.
    pub fn irq(&self) -> bool {
        irq_level(self.int_status, self.irq_enable(), self.vblank_irq_acked(), self.frame())
    }

    /// When the next vertical blank interrupt is due, if one is enabled and not pending.
    pub fn next_irq_ns(&self) -> Option<u64> {
        let enabled = self.irq_enable() & (CRTC_VBLANK_STAT | VSYNC_INT) != 0;
        (enabled && !self.irq()).then(|| self.next_frame_ns())
    }

    /// Commands, 2D operations and 3D draws run so far.
    pub fn stats(&self) -> (u64, u64, u64) {
        (self.cp.packets, self.engine.ops, self.r3d.draws)
    }

    pub fn take_changed(&mut self) -> bool {
        self.vga.take_changed()
    }
}

/// Level of INTA from GEN_INT_STATUS's latched bits, GEN_INT_CNTL, the
/// frame whose vertical blank was acknowledged last and the current frame.
fn irq_level(int_status: u32, int_cntl: u32, vblank_acked: u64, frame: u64) -> bool {
    let vblank = if frame > vblank_acked { VSYNC_INT | CRTC_VBLANK_STAT } else { 0 };
    (int_status | vblank) & int_cntl & (CRTC_VBLANK_STAT | VSYNC_INT | SW_INT_TEST | GUIDMA_INT) != 0
}

/// SCL and SDA as the card drives them: a line is low only while its output is
/// enabled with a 0 (A_1 and EN_1 are SCL, A_0 and EN_0 are SDA).
fn gpio_lines(v: u32) -> (bool, bool) {
    let low = |a: u32, en: u32| v & en != 0 && v & a == 0;
    (!low(GPIO_A_1, GPIO_EN_1), !low(GPIO_A_0, GPIO_EN_0))
}

/// Writes after which the guest may look at finished pixels at once:
/// software and GUI DMA interrupts and the occlusion counter. Scratch registers and
/// CP_RESYNC wait in `defer_fence` instead. WAIT_UNTIL needs no wait of its
/// own: Metal runs draws in order, and everything else that touches VRAM
/// waits for Metal first.
fn fence_written(reg: u32, v: u32) -> bool {
    (reg == GEN_INT_STATUS && v & SW_INT_FIRE != 0) || (reg == GUI_DMA_CMD && v & (GUI_DMA_EOL | GUI_DMA_INTDIS) == GUI_DMA_EOL)
}

/// Idle polls whose busy encoding we do not know. With a worker thread
/// they wait for it to finish instead of reporting busy.
fn idle_polled_blind(reg: u32) -> bool {
    matches!(reg, IDCT_STATUS | 0x0790 | 0x07b0 | 0x0a10)
}

/// Status registers drivers poll until the engines go idle.
fn idle_polled(reg: u32) -> bool {
    matches!(
        reg,
        RBBM_STATUS
            | WAIT_UNTIL
            | CP_STAT
            | CP_CSQ_STAT
            | RB2D_DSTCACHE_CTLSTAT
            | DSTCACHE_CTLSTAT
            | RB3D_DSTCACHE_CTLSTAT
            | R300_RB3D_DSTCACHE_CTLSTAT
            | R300_RB3D_ZCACHE_CTLSTAT
            | IDCT_STATUS
            | 0x0790
            | 0x07b0
            | 0x0a10
    )
}
