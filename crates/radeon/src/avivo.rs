//! The display engine of the RV530 (Radeon X1600), which ATI calls AVIVO: two
//! CRTCs with registers 0x800 apart, their palettes, cursors and interrupts,
//! and the connectors' DDC and hot plug pins. Names and layouts follow AMD's
//! M56 register manual and Linux's radeon driver (radeon_reg.h, rs600d.h;
//! MIT license; Advanced Micro Devices, Inc. and Red Hat Inc.).

use crate::crtc::{Cursor, CursorKind, FRAME_NS, Mode};
use crate::regs::*;
use crate::{Chip, Radeon};

/// Distance from the first CRTC's registers to the second's.
const SECOND: u32 = 0x800;
const DISPLAY: u32 = 0x6000;
const DISPLAY_END: u32 = 0x7fff;

const D1VGA_CONTROL: u32 = 0x0330;
const D2VGA_CONTROL: u32 = 0x0338;
const VGA_MODE_ENABLE: u32 = 1 << 0;

const P1PLL_CNTL: u32 = 0x0450;
const P2PLL_CNTL: u32 = 0x0454;
/// What the ROMs' SetPixelClock table waits for after it starts a PLL.
const PLL_LOCKED: u32 = 3 << 20;

const D1CRTC_H_TOTAL: u32 = 0x6000;
const D1CRTC_V_TOTAL: u32 = 0x6020;
const D1CRTC_V_BLANK_START_END: u32 = 0x6024;
const D1CRTC_TRIGA_CNTL: u32 = 0x6060;
const TRIGA_SOURCE_SELECT: u32 = 0xf;
const TRIGA_VSYNCA_PIN: u32 = 7;
const TRIGA_OCCURRED: u32 = 1 << 11;
/// RISING_EDGE_DETECT_CNTL and FALLING_EDGE_DETECT_CNTL.
const TRIGA_EDGES: u32 = 3 << 12 | 3 << 16;
const TRIGA_CLEAR: u32 = 1 << 31;
const D1CRTC_CONTROL: u32 = 0x6080;
const MASTER_EN: u32 = 1 << 0;
const CURRENT_MASTER_EN: u32 = 1 << 16;
const D1CRTC_BLANK_CONTROL: u32 = 0x6084;
const CURRENT_BLANK: u32 = 1 << 0;
const BLANK_DATA_EN: u32 = 1 << 8;
const D1CRTC_STATUS: u32 = 0x609c;
const V_BLANK: u32 = 1 << 0;
const V_ACTIVE: u32 = 1 << 1;
const D1CRTC_STATUS_POSITION: u32 = 0x60a0;
const D1CRTC_STATUS_FRAME_COUNT: u32 = 0x60a4;
const D1CRTC_INTERRUPT_CONTROL: u32 = 0x60dc;
const TRIGA_INT_MSK: u32 = 1 << 24;
const D1GRPH_ENABLE: u32 = 0x6100;
const D1GRPH_CONTROL: u32 = 0x6104;
const D1GRPH_LUT_SEL: u32 = 0x6108;
const D1GRPH_PRIMARY_SURFACE_ADDRESS: u32 = 0x6110;
const D1GRPH_PITCH: u32 = 0x6120;
const D1GRPH_SURFACE_OFFSET_X: u32 = 0x6124;
const D1GRPH_SURFACE_OFFSET_Y: u32 = 0x6128;
const D1GRPH_X_END: u32 = 0x6134;
const D1GRPH_Y_END: u32 = 0x6138;
const D1GRPH_UPDATE: u32 = 0x6144;
const MODE_UPDATE_PENDING: u32 = 1 << 0;
const SURFACE_UPDATE_PENDING: u32 = 1 << 2;
const UPDATE_LOCK: u32 = 1 << 16;
const D1CUR_CONTROL: u32 = 0x6400;
const D1CUR_SURFACE_ADDRESS: u32 = 0x6408;
const D1CUR_SIZE: u32 = 0x6410;
const D1CUR_POSITION: u32 = 0x6414;
const D1CUR_HOT_SPOT: u32 = 0x6418;
const D1CUR_COLOR1: u32 = 0x641c;
const D1CUR_COLOR2: u32 = 0x6420;
const DC_LUT_RW_SELECT: u32 = 0x6480;
const DC_LUT_RW_INDEX: u32 = 0x6488;
const DC_LUT_SEQ_COLOR: u32 = 0x648c;
const DC_LUT_30_COLOR: u32 = 0x6494;
const DC_LUT_AUTOFILL: u32 = 0x64a0;
const AUTOFILL_START: u32 = 1 << 0;
const AUTOFILL_DONE: u32 = 1 << 1;
const D1MODE_VBLANK_STATUS: u32 = 0x6534;
const VBLANK_OCCURRED: u32 = 1 << 0;
const VBLANK_ACK: u32 = 1 << 4;
const VBLANK_STAT: u32 = 1 << 12;
const VBLANK_INTERRUPT: u32 = 1 << 16;
const DXMODE_INT_MASK: u32 = 0x6540;
const D1_VBLANK_INT: u32 = 1 << 0;
const D2_VBLANK_INT: u32 = 1 << 8;
const D1MODE_VIEWPORT_START: u32 = 0x6580;
const D1MODE_VIEWPORT_SIZE: u32 = 0x6584;
const DACA_AUTODETECT_STATUS: u32 = 0x7834;
const DAC_CONNECTED: u32 = 0x0101_0111;
const DACA_COMPARATOR_OUTPUT: u32 = 0x7860;
/// Red, green and blue all see a terminated cable.
const DAC_SENSE_RGB: u32 = 0xf;
const DC_HOT_PLUG_DETECT1_INT_STATUS: u32 = 0x7d04;
const DC_HOT_PLUG_DETECT2_INT_STATUS: u32 = 0x7d14;
const DC_I2C_STATUS1: u32 = 0x7d30;
const DC_I2C_EVENTS: u32 = I2C_DONE | I2C_NACK | I2C_HALT;
const DC_I2C_GO: u32 = 1 << 3;
const DC_I2C_RESET: u32 = 0x7d34;
const DC_I2C_CONTROL1: u32 = 0x7d38;
const DC_I2C_RECEIVE: u32 = 1 << 2;
const DC_I2C_CONTROL2: u32 = 0x7d3c;
const DC_I2C_DATA: u32 = 0x7d44;
const DC_I2C_ARBITRATION: u32 = 0x7d50;
const DC_I2C_SW_CAN_USE: u32 = 1 << 1;
/// DC_GPIO_DDC1_MASK. The A, EN and Y registers follow it, then DDC2 and DDC3.
const DDC_GPIO: u32 = 0x7e40;
const DDC_GPIO_END: u32 = 0x7e6f;
const DDC_CLK: u32 = 1 << 0;
const DDC_DATA: u32 = 1 << 8;
const DISP_INTERRUPT_STATUS: u32 = 0x7edc;
const LB_D1_VBLANK_INTERRUPT: u32 = 1 << 4;
const LB_D2_VBLANK_INTERRUPT: u32 = 1 << 5;
const CRTC1_TRIGA_INTERRUPT: u32 = 1 << 9;
const CRTC2_TRIGA_INTERRUPT: u32 = 1 << 14;

/// The DDC line of the VGA connector on DAC A, where the monitor is, counting from 0.
const MONITOR_DDC: u32 = 0;

#[derive(snapshot::Snap)]
pub(crate) struct Avivo {
    /// 0x00RRGGBB, first LUTA, then LUTB.
    lut: Vec<u32>,
    /// Colour that DC_LUT_SEQ_COLOR takes next: red, green, blue.
    seq: u8,
    /// DC_I2C_STATUS1's events that software has not cleared.
    i2c_events: u32,
    /// Frame in which each CRTC's surface address was written last.
    flip_frame: [u64; 2],
    /// Frame in which each CRTC's trigger A was cleared last.
    trigger_cleared: [u64; 2],
}

impl Default for Avivo {
    fn default() -> Self {
        Avivo { lut: vec![0; 512], seq: 0, i2c_events: 0, flip_frame: [u64::MAX; 2], trigger_cleared: [0; 2] }
    }
}

/// The register of the first CRTC that `reg` mirrors, and which CRTC's it is.
fn split(reg: u32) -> (u32, usize) {
    let head = (reg - DISPLAY) / SECOND;
    if head < 2 { (reg - head * SECOND, head as usize) } else { (reg, 0) }
}

impl Radeon {
    /// Offset of the registers of the CRTC that shows its own surface, or
    /// None while the VGA's picture is up.
    fn head(&self) -> Option<u32> {
        [(0, D1VGA_CONTROL), (SECOND, D2VGA_CONTROL)]
            .into_iter()
            .find(|&(h, vga)| self.reg(vga) & VGA_MODE_ENABLE == 0 && self.reg(D1CRTC_CONTROL + h) & MASTER_EN != 0 && self.reg(D1GRPH_ENABLE + h) & 1 != 0)
            .map(|(h, _)| h)
    }

    pub(crate) fn avivo_extended(&self) -> bool {
        self.head().is_some()
    }

    pub(crate) fn avivo_blanked(&self) -> bool {
        self.head().is_none_or(|h| self.reg(D1CRTC_BLANK_CONTROL + h) & BLANK_DATA_EN != 0)
    }

    pub(crate) fn avivo_flip_reg(&self) -> u32 {
        D1GRPH_PRIMARY_SURFACE_ADDRESS + self.head().unwrap_or(0)
    }

    pub(crate) fn avivo_mode(&self) -> Option<Mode> {
        let h = self.head()?;
        let ctl = self.reg(D1GRPH_CONTROL + h);
        let bits = match (ctl & 3, (ctl >> 8) & 7) {
            (0, _) => 8,
            (1, 0) => 15,
            (1, _) => 16,
            (2, 1) => 30,
            (2, _) => 32,
            _ => return None,
        };
        let bytes = u32::div_ceil(bits, 8);
        let pitch = (self.reg(D1GRPH_PITCH + h) & 0x3fff) * bytes;
        let size = self.reg(D1MODE_VIEWPORT_SIZE + h);
        let (width, height) = match (size >> 16 & 0x3fff, size & 0x3fff) {
            (0, _) | (_, 0) => (self.reg(D1GRPH_X_END + h) & 0x3fff, self.reg(D1GRPH_Y_END + h) & 0x3fff),
            both => both,
        };
        let (x, y) = self.pan(h);
        let x = x + (self.reg(D1GRPH_SURFACE_OFFSET_X + h) & 0x1fff);
        let y = y + (self.reg(D1GRPH_SURFACE_OFFSET_Y + h) & 0x1fff);
        let base = self.vram_of(self.shown_offset()) as u32;
        let offset = (base + y * pitch + x * bytes) % self.vram_size() as u32;
        (1..=4096).contains(&width).then_some(())?;
        (1..=4096).contains(&height).then_some(Mode { width, height, bits, pitch, offset, double_scan: false })
    }

    /// Where the viewport starts on the surface.
    fn pan(&self, h: u32) -> (u32, u32) {
        let v = self.reg(D1MODE_VIEWPORT_START + h);
        (v >> 16 & 0x1fff, v & 0x1fff)
    }

    pub(crate) fn avivo_palette(&self) -> [u32; 256] {
        let h = self.head().unwrap_or(0);
        let at = (self.reg(D1GRPH_LUT_SEL + h) & 1) as usize * 256;
        self.avivo.lut[at..at + 256].try_into().unwrap()
    }

    pub(crate) fn avivo_cursor(&self) -> Option<Cursor> {
        let h = self.head()?;
        let ctl = self.reg(D1CUR_CONTROL + h);
        let kind = match (ctl >> 8) & 3 {
            0 => CursorKind::Mono([D1CUR_COLOR1, D1CUR_COLOR2].map(|r| self.reg(r + h) & 0xff_ffff)),
            1 => CursorKind::AndXor,
            2 => CursorKind::Premultiplied,
            _ => CursorKind::Alpha,
        };
        let pair = |r: u32, mask: u32| {
            let v = self.reg(r + h);
            ((v >> 16 & mask) as i32, (v & mask) as i32)
        };
        let (px, py) = pair(D1CUR_POSITION, 0x1fff);
        let (hx, hy) = pair(D1CUR_HOT_SPOT, 0x3f);
        // Vista's driver writes only 63, its width, when the pointer moves.
        let (w, hgt) = match pair(D1CUR_SIZE, 0x3f) {
            (0, _) => (0x3f, 0x3f),
            size => size,
        };
        let (vx, vy) = self.pan(h);
        (ctl & 1 != 0).then(|| Cursor {
            kind,
            left: px - hx - vx as i32,
            top: py - hy - vy as i32,
            skip: (0, 0),
            size: (w as u32 + 1, hgt as u32 + 1),
            base: self.vram_of(self.reg(D1CUR_SURFACE_ADDRESS + h)),
        })
    }

    /// Lines in a frame.
    pub(crate) fn avivo_v_total(&self) -> u32 {
        (self.reg(D1CRTC_V_TOTAL + self.head().unwrap_or(0)) & 0x1fff) + 1
    }

    pub(crate) fn avivo_in_vblank(&self) -> bool {
        let v = self.reg(D1CRTC_V_BLANK_START_END + self.head().unwrap_or(0));
        let (start, end) = (v & 0x1fff, v >> 16 & 0x1fff);
        let line = self.vline();
        start <= end || line >= start || line < end
    }

    fn vblank_occurred(&self) -> bool {
        self.frame() > self.vblank_acked[1]
    }

    /// Whether the vertical sync sets off `head`'s trigger A.
    fn trigger_armed(&self, head: usize) -> bool {
        let cntl = self.reg(D1CRTC_TRIGA_CNTL + head as u32 * SECOND);
        let running = self.reg(D1CRTC_CONTROL) & MASTER_EN != 0;
        running && cntl & TRIGA_SOURCE_SELECT == TRIGA_VSYNCA_PIN && cntl & TRIGA_EDGES != 0
    }

    fn trigger_occurred(&self, head: usize) -> bool {
        self.trigger_armed(head) && self.frame() > self.avivo.trigger_cleared[head]
    }

    fn trigger_interrupts(&self, head: usize) -> bool {
        self.trigger_armed(head) && self.reg(D1CRTC_INTERRUPT_CONTROL + head as u32 * SECOND) & TRIGA_INT_MSK != 0
    }

    /// The last frame whose interrupts software has acknowledged at every enabled source.
    pub(crate) fn vblank_irq_acked(&self) -> u64 {
        if self.chip != Chip::Rv530 {
            return self.vblank_acked[1];
        }
        let vblank = (self.reg(DXMODE_INT_MASK) & (D1_VBLANK_INT | D2_VBLANK_INT) != 0).then_some(self.vblank_acked[1]);
        let triggers = (0..2).filter(|&h| self.trigger_interrupts(h)).map(|h| self.avivo.trigger_cleared[h]);
        vblank.into_iter().chain(triggers).min().unwrap_or(self.vblank_acked[1])
    }

    /// GEN_INT_CNTL with the CRTCs' own interrupt enables folded into its vertical blank bit.
    pub(crate) fn irq_enable(&self) -> u32 {
        let cntl = self.reg(GEN_INT_CNTL);
        match self.chip {
            Chip::R300 | Chip::Rv370 => cntl,
            Chip::Rv530 => {
                let vblank = self.reg(DXMODE_INT_MASK) & (D1_VBLANK_INT | D2_VBLANK_INT) != 0 || (0..2).any(|h| self.trigger_interrupts(h));
                cntl & !(CRTC_VBLANK_STAT | VSYNC_INT) | (vblank as u32 * CRTC_VBLANK_STAT)
            }
        }
    }

    pub(crate) fn avivo_read(&mut self, reg: u32) -> Option<u32> {
        let v = match reg {
            P1PLL_CNTL | P2PLL_CNTL => return Some(self.reg(reg) | PLL_LOCKED),
            DC_I2C_DATA => return Some(self.i2c.pop() as u32),
            DISPLAY..=DISPLAY_END => self.reg(reg),
            _ => return None,
        };
        let mask = self.reg(DXMODE_INT_MASK);
        let occurred = self.vblank_occurred();
        let (base, head) = split(reg);
        Some(match base {
            D1CRTC_TRIGA_CNTL => v & !(TRIGA_CLEAR | TRIGA_OCCURRED) | (self.trigger_occurred(head) as u32 * TRIGA_OCCURRED),
            D1CRTC_CONTROL => v & !CURRENT_MASTER_EN | ((v & MASTER_EN) * CURRENT_MASTER_EN),
            D1CRTC_BLANK_CONTROL => v & !CURRENT_BLANK | ((v & BLANK_DATA_EN != 0) as u32 * CURRENT_BLANK),
            D1CRTC_STATUS => if self.avivo_in_vblank() { V_BLANK } else { V_ACTIVE },
            D1CRTC_STATUS_POSITION => self.vline() | self.hcount() << 16,
            D1CRTC_STATUS_FRAME_COUNT => self.frame() as u32 & 0xff_ffff,
            D1GRPH_UPDATE => {
                let running = self.reg(D1CRTC_CONTROL + reg - base) & MASTER_EN != 0;
                let written = self.avivo.flip_frame[head];
                let pending = running && written != u64::MAX && (v & UPDATE_LOCK != 0 || written == self.frame());
                v & !(MODE_UPDATE_PENDING | SURFACE_UPDATE_PENDING) | (pending as u32 * SURFACE_UPDATE_PENDING)
            }
            DC_LUT_30_COLOR => {
                let [_, r, g, b] = self.avivo.lut[self.lut_index()].to_be_bytes().map(|c| (c as u32) << 2 | c as u32 >> 6);
                r << 20 | g << 10 | b
            }
            DC_LUT_AUTOFILL => AUTOFILL_DONE,
            D1MODE_VBLANK_STATUS => {
                let enabled = mask & [D1_VBLANK_INT, D2_VBLANK_INT][head] != 0;
                (occurred as u32 * VBLANK_OCCURRED)
                    | (self.avivo_in_vblank() as u32 * VBLANK_STAT)
                    | ((occurred && enabled) as u32 * VBLANK_INTERRUPT)
            }
            DACA_AUTODETECT_STATUS => DAC_CONNECTED,
            DACA_COMPARATOR_OUTPUT => DAC_SENSE_RGB,
            DC_I2C_ARBITRATION => DC_I2C_SW_CAN_USE,
            DC_HOT_PLUG_DETECT1_INT_STATUS | DC_HOT_PLUG_DETECT2_INT_STATUS => 0,
            DDC_GPIO..=DDC_GPIO_END if reg & 0xc == 0xc => {
                let (scl, mut sda) = self.ddc_lines(reg & !0xf);
                if (reg - DDC_GPIO) / 0x10 == MONITOR_DDC {
                    sda &= self.monitor.sda_line();
                }
                (scl as u32 * DDC_CLK) | (sda as u32 * DDC_DATA)
            }
            DISP_INTERRUPT_STATUS => {
                let trigger = |h| self.trigger_interrupts(h) && self.trigger_occurred(h);
                ((occurred && mask & D1_VBLANK_INT != 0) as u32 * LB_D1_VBLANK_INTERRUPT)
                    | ((occurred && mask & D2_VBLANK_INT != 0) as u32 * LB_D2_VBLANK_INTERRUPT)
                    | (trigger(0) as u32 * CRTC1_TRIGA_INTERRUPT)
                    | (trigger(1) as u32 * CRTC2_TRIGA_INTERRUPT)
            }
            _ => v,
        })
    }

    /// SCL and SDA of the DDC pins at `gpio` as the card drives them.
    fn ddc_lines(&self, gpio: u32) -> (bool, bool) {
        let (a, en) = (self.reg(gpio + 4), self.reg(gpio + 8));
        let high = |bit: u32| en & bit == 0 || a & bit != 0;
        (high(DDC_CLK), high(DDC_DATA))
    }

    fn hcount(&self) -> u32 {
        let total = (self.reg(D1CRTC_H_TOTAL + self.head().unwrap_or(0)) & 0x1fff) as u64 + 1;
        let line_ns = (FRAME_NS / self.avivo_v_total() as u64).max(1);
        ((self.now_ns % FRAME_NS % line_ns) * total / line_ns) as u32
    }

    fn lut_index(&self) -> usize {
        (self.reg(DC_LUT_RW_SELECT) & 1) as usize * 256 + (self.reg(DC_LUT_RW_INDEX) & 0xff) as usize
    }

    fn lut_advance(&mut self) {
        let r = &mut self.regs[DC_LUT_RW_INDEX as usize / 4];
        *r = *r & !0xff | (*r + 1) & 0xff;
        self.avivo.seq = 0;
        self.vga.touch();
    }

    /// Handles a write whose new value is already in the register file; true if there is nothing else to do.
    pub(crate) fn avivo_written(&mut self, reg: u32, v: u32) -> bool {
        match reg {
            CRTC_EXT_CNTL | MEM_VGA_WP_SEL | MEM_VGA_RP_SEL => self.update_bank_window(),
            0x0300..=0x03ff => {}
            DISPLAY..=DISPLAY_END => {}
            _ => return false,
        }
        self.vga.touch();
        if reg < DISPLAY {
            return true;
        }
        let (base, head) = split(reg);
        match base {
            D1GRPH_PRIMARY_SURFACE_ADDRESS => self.avivo.flip_frame[head] = self.frame(),
            D1CRTC_TRIGA_CNTL if v & TRIGA_CLEAR != 0 => self.avivo.trigger_cleared[head] = self.frame(),
            D1MODE_VBLANK_STATUS if v & VBLANK_ACK != 0 => self.vblank_acked[1] = self.frame(),
            DC_LUT_RW_INDEX => self.avivo.seq = 0,
            DC_LUT_SEQ_COLOR => {
                let i = self.lut_index();
                let shift = 16 - 8 * self.avivo.seq as u32;
                self.avivo.lut[i] = self.avivo.lut[i] & !(0xff << shift) | (v >> 8 & 0xff) << shift;
                self.avivo.seq += 1;
                if self.avivo.seq == 3 {
                    self.lut_advance();
                }
            }
            DC_LUT_30_COLOR => {
                let i = self.lut_index();
                self.avivo.lut[i] = (v >> 22 & 0xff) << 16 | (v >> 12 & 0xff) << 8 | v >> 2 & 0xff;
                self.lut_advance();
            }
            DC_LUT_AUTOFILL if v & AUTOFILL_START != 0 => {
                for (i, e) in self.avivo.lut.iter_mut().enumerate() {
                    *e = (i as u32 & 0xff) * 0x01_0101;
                }
            }
            DC_I2C_STATUS1 => {
                let events = self.avivo.i2c_events & !(v & DC_I2C_EVENTS);
                self.avivo.i2c_events = if v & DC_I2C_GO != 0 { self.dc_i2c_transfer() } else { events };
                self.regs[reg as usize / 4] = self.avivo.i2c_events;
            }
            DC_I2C_RESET if v & 1 != 0 => self.i2c.clear(),
            DC_I2C_DATA => self.i2c.push(v as u8),
            DDC_GPIO..=DDC_GPIO_END if (reg - DDC_GPIO) / 0x10 == MONITOR_DDC => {
                let (scl, sda) = self.ddc_lines(reg & !0xf);
                self.monitor.drive(scl, sda);
            }
            _ => {}
        }
        true
    }

    fn dc_i2c_transfer(&mut self) -> u32 {
        let (control, counts) = (self.reg(DC_I2C_CONTROL1), self.reg(DC_I2C_CONTROL2));
        if control >> 16 & 3 != MONITOR_DDC {
            self.i2c.clear();
            return I2C_NACK;
        }
        let receive = control & DC_I2C_RECEIVE != 0;
        self.i2c.transfer(receive, counts >> 8 & 0xf, self.monitor.edid())
    }
}

#[cfg(test)]
#[path = "avivo_tests.rs"]
mod tests;
