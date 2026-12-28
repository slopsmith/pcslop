//! PVIDEO: the overlay that scales a YUV picture onto the screen, where the
//! frame buffer has the key color if the driver wants that.
//!
//! The registers follow envytools' rnndb/display/nv10_pvideo.xml, nouveau's
//! dispnv04/overlay.c (Ilia Mirkin) and xemu's nv2a_regs.h. How the hardware
//! filters and when it raises its interrupts is not documented; here a buffer
//! is taken over, and reported, at the next vertical blank.

use snapshot::Snap;

use crate::display::FRAME_NS;
use crate::regs::*;
use crate::{GeForce, VRAM_SIZE};

const FORMAT_PITCH: u32 = 0x1fff;
const FORMAT_YUY2: u32 = 1 << 16;
const FORMAT_COLOR_KEY: u32 = 1 << 20;
const FORMAT_BT709: u32 = 1 << 24;
const STOP: u32 = 1;
const BUFFERS: u32 = 0x11;
/// Fraction bits of positions in the source.
const FRACTION: u32 = 20;

#[derive(Default, Snap)]
pub(crate) struct Overlay {
    /// The buffer on screen, 0 or 1.
    shown: Option<u32>,
    /// The buffer handed in last, and in which frame.
    next: u32,
    since: u64,
}

/// An overlay on screen.
pub(crate) struct Picture {
    x: usize,
    y: usize,
    width: usize,
    height: usize,
    /// Source position of the top left pixel, and the step from one pixel to the next.
    start: [u32; 2],
    step: [u32; 2],
    source: [usize; 2],
    offset: usize,
    pitch: usize,
    yuy2: bool,
    key: Option<u32>,
    colors: Colors,
    rows: [(usize, Vec<u32>); 2],
}

/// YUV to RGB in 1/4096, with the driver's contrast, saturation and hue.
struct Colors {
    luma: i32,
    brightness: i32,
    red: [i32; 2],
    green: [i32; 2],
    blue: [i32; 2],
}

impl Colors {
    fn new(luminance: u32, chrominance: u32, bt709: bool) -> Self {
        let half = |v: u32| v as u16 as i16 as f32 / 4096.0;
        let (cos, sin) = (half(chrominance), half(chrominance >> 16));
        let (rv, gu, gv, bu) = if bt709 { (1.793, -0.213, -0.533, 2.112) } else { (1.596, -0.392, -0.813, 2.017) };
        let hue = |u: f32, v: f32| [u * cos - v * sin, u * sin + v * cos].map(|c| (c * 4096.0) as i32);
        Colors {
            luma: (half(luminance) * 1.164 * 4096.0) as i32,
            brightness: (luminance >> 16) as i16 as i32,
            red: hue(0.0, rv),
            green: hue(gu, gv),
            blue: hue(bu, 0.0),
        }
    }

    fn rgb(&self, y: u8, u: u8, v: u8) -> u32 {
        let [y, u, v] = [y as i32 - 16, u as i32 - 128, v as i32 - 128];
        let channel = |c: &[i32; 2]| (((y * self.luma + u * c[0] + v * c[1] + 2048) >> 12) + self.brightness).clamp(0, 255) as u32;
        channel(&self.red) << 16 | channel(&self.green) << 8 | channel(&self.blue)
    }
}

/// `a` and `b` mixed, `part` in 1/256 of `b`.
fn mix(a: u32, b: u32, part: u32) -> u32 {
    let two = |a: u32, b: u32| (a * (256 - part) + b * part) >> 8 & 0xff_00ff;
    two(a & 0xff_00ff, b & 0xff_00ff) | two(a >> 8 & 0xff, b >> 8 & 0xff) << 8
}

impl Picture {
    /// The part of screen line `y` in `row`, whose pixels `raw` gives as they are in VRAM.
    pub fn draw(&mut self, y: usize, row: &mut [u32], raw: impl Fn(usize) -> u32, vram: &[u8]) {
        if !(self.y..self.y + self.height).contains(&y) || self.x >= row.len() {
            return;
        }
        let at = self.start[1] as u64 + (y - self.y) as u64 * self.step[1] as u64;
        let line = (at >> FRACTION) as usize;
        for (i, line) in [line, line + 1].map(|l| l.min(self.source[1] - 1)).into_iter().enumerate() {
            if self.rows[i].0 != line {
                self.fetch(i, line, vram);
            }
        }
        let below = (at >> (FRACTION - 8) & 0xff) as u32;
        let last = self.source[0] - 1;
        let mut s = self.start[0] as u64;
        let end = (self.x + self.width).min(row.len());
        for (i, p) in row[self.x..end].iter_mut().enumerate() {
            if self.key.is_none_or(|key| raw(self.x + i) == key) {
                let left = ((s >> FRACTION) as usize).min(last);
                let part = (s >> (FRACTION - 8) & 0xff) as u32;
                let [up, down] = [0, 1].map(|r| {
                    let row = &self.rows[r].1;
                    mix(row[left], row[(left + 1).min(last)], part)
                });
                *p = mix(up, down, below);
            }
            s += self.step[0] as u64;
        }
    }

    /// Converts line `line` of the source for `rows[i]`.
    fn fetch(&mut self, i: usize, line: usize, vram: &[u8]) {
        let (number, row) = &mut self.rows[i];
        *number = line;
        row.clear();
        let start = self.offset + line * self.pitch;
        for x in 0..self.source[0] {
            let pair: [u8; 4] = std::array::from_fn(|b| vram[(start + x / 2 * 4 + b) % VRAM_SIZE]);
            let [y0, u, y1, v] = if self.yuy2 { pair } else { [pair[1], pair[0], pair[3], pair[2]] };
            row.push(self.colors.rgb(if x & 1 == 0 { y0 } else { y1 }, u, v));
        }
    }
}

impl GeForce {
    /// A write to PVIDEO.
    pub(crate) fn overlay_write(&mut self, reg: u32, v: u32, new: u32) {
        match reg {
            PVIDEO_INTR => self.set_reg(reg, self.reg(reg) & !v),
            PVIDEO_BUFFER => {
                if v & BUFFERS != 0 {
                    self.set_reg(reg, self.reg(reg) | v & BUFFERS);
                    self.overlay.next = (v & 0x10 != 0) as u32;
                    self.overlay.since = self.frame();
                }
            }
            PVIDEO_STOP => {
                self.set_reg(reg, new);
                if new & STOP != 0 {
                    self.set_reg(PVIDEO_BUFFER, 0);
                    self.overlay.shown = None;
                }
            }
            _ => self.set_reg(reg, new),
        }
        self.vga.touch();
    }

    /// When the vertical blank comes that takes over a buffer and raises an interrupt for it.
    pub(crate) fn overlay_interrupt_at(&self) -> u64 {
        let raises = self.reg(PVIDEO_BUFFER) & self.reg(PVIDEO_INTR_EN) != 0;
        if raises { (self.overlay.since + 1) * FRAME_NS } else { u64::MAX }
    }

    pub(crate) fn overlay_catch_up(&mut self) {
        let waiting = self.reg(PVIDEO_BUFFER);
        if waiting != 0 && self.frame() > self.overlay.since {
            self.overlay.shown = Some(self.overlay.next);
            self.set_reg(PVIDEO_BUFFER, 0);
            self.set_reg(PVIDEO_INTR, self.reg(PVIDEO_INTR) | waiting);
        }
    }

    pub(crate) fn overlay_picture(&self) -> Option<Picture> {
        let buffer = self.overlay.shown?;
        let reg = |r: u32| self.reg(r + 4 * buffer);
        let halves = |v: u32| [v as usize & 0x7ff, v as usize >> 16 & 0x7ff];
        let format = reg(PVIDEO_FORMAT);
        let (source, place, size) = (halves(reg(PVIDEO_SIZE_IN)), reg(PVIDEO_POINT_OUT), reg(PVIDEO_SIZE_OUT));
        let point = reg(PVIDEO_POINT_IN);
        if source.contains(&0) {
            return None;
        }
        Some(Picture {
            x: place as usize & 0xfff,
            y: place as usize >> 16 & 0xfff,
            width: size as usize & 0xfff,
            height: size as usize >> 16 & 0xfff,
            start: [(point & 0x7fff) << (FRACTION - 4), (point >> 17) << (FRACTION - 3)],
            step: [reg(PVIDEO_DS_DX), reg(PVIDEO_DT_DY)],
            source,
            offset: reg(PVIDEO_BASE).wrapping_add(reg(PVIDEO_OFFSET)) as usize % VRAM_SIZE,
            pitch: (format & FORMAT_PITCH) as usize,
            yuy2: format & FORMAT_YUY2 != 0,
            key: (format & FORMAT_COLOR_KEY != 0).then(|| self.reg(PVIDEO_COLOR_KEY)),
            colors: Colors::new(reg(PVIDEO_LUMINANCE), reg(PVIDEO_CHROMINANCE), format & FORMAT_BT709 != 0),
            rows: [(usize::MAX, Vec::new()), (usize::MAX, Vec::new())],
        })
    }

    /// The VRAM that the overlay shows.
    pub(crate) fn overlay_range(&self) -> Option<(usize, usize)> {
        let p = self.overlay_picture()?;
        Some((p.offset, (p.offset + p.pitch * p.source[1]).min(VRAM_SIZE)))
    }
}
