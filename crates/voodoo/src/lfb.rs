//! The linear frame buffer: pixels the guest reads and writes itself, in any
//! of the chip's formats, straight to memory or through the pixel pipeline.
//!
//! Ported from MAME's `voodoo.cpp`, by Aaron Giles (BSD-3-Clause).

use crate::engine::Engine;
use crate::raster::{Counters, LfbPixel, dither_pixel, lfb_pixel};
use crate::regs::*;

#[derive(Clone, Copy, Default)]
struct Pixel {
    argb: u32,
    z: u16,
    has_color: bool,
    has_alpha: bool,
    has_depth: bool,
}

/// A colour with channels `(width, lowest bit)` for A, R, G and B.
fn unpack(v: u32, channels: [(u32, u32); 4]) -> u32 {
    channels.iter().fold(0, |out, &(width, lo)| {
        let c = bits(v, lo, width);
        let wide = match width {
            1 => c * 0xff,
            5 => c << 3 | c >> 2,
            6 => c << 2 | c >> 4,
            _ => c,
        };
        out << 8 | wide
    })
}

/// Splits a 32-bit write into one or two pixels. `lanes` is the order of the
/// channels: ARGB, ABGR, RGBA or BGRA.
fn expand(format: u32, lanes: u32, v: u32, za_color: u32) -> ([Pixel; 2], usize) {
    let blank = Pixel { argb: za_color & 0xff00_0000, z: za_color as u16, ..Default::default() };
    let bgr = lanes & 1 != 0;
    let color = |v: u32| {
        // The lowest bits of three equal or nearly equal channels.
        let rgb = |hi: u32, mid: (u32, u32), lo: u32, width: u32| {
            let (r, b) = if bgr { (lo, hi) } else { (hi, lo) };
            [(0, 0), (width, r), mid, (width, b)]
        };
        let shift = lanes >> 1;
        match format & 3 {
            0 => (unpack(v, rgb(11, (6, 5), 0, 5)), false),
            1 | 2 => {
                let mut c = rgb(10 + shift, (5, 5 + shift), shift, 5);
                c[0] = (1, if shift != 0 { 0 } else { 15 });
                (unpack(v, c), format & 3 == 2)
            }
            _ => (0, false),
        }
    };
    let pixel = |v: u32| {
        let (argb, has_alpha) = color(v);
        let argb = if has_alpha { argb } else { argb & 0xff_ffff | blank.argb };
        Pixel { argb, has_color: true, has_alpha, ..blank }
    };
    match format {
        0..=2 => ([pixel(v), pixel(v >> 16)], 2),
        4 | 5 => {
            let shift = 8 * (lanes >> 1);
            let (r, b) = if bgr { (shift, 16 + shift) } else { (16 + shift, shift) };
            let has_alpha = format == 5;
            let a = (8, if shift != 0 { 0 } else { 24 });
            let argb = unpack(v, [a, (8, r), (8, 8 + shift), (8, b)]);
            let argb = if has_alpha { argb } else { argb & 0xff_ffff | blank.argb };
            ([Pixel { argb, has_color: true, has_alpha, ..blank }, blank], 1)
        }
        12..=14 => ([Pixel { z: (v >> 16) as u16, has_depth: true, ..pixel(v) }, blank], 1),
        15 => ([v, v >> 16].map(|v| Pixel { z: v as u16, has_depth: true, ..blank }), 2),
        _ => ([blank; 2], 0),
    }
}

impl Engine {
    /// Reads two pixels. `at` is the word offset in the frame buffer area.
    pub fn lfb_read(&mut self, at: u32) -> u32 {
        self.flush();
        let mode = self.regs[LFB_MODE];
        let Some(start) = self.buffer(bits(mode, 6, 2)) else { return !0 };
        let (x, y) = ((at << 1 & 0x3ff) as i32, bits(at, 9, 10) as i32);
        let y = if bit(mode, 13) { self.y_origin() - y } else { y };
        let i = (start as i32 + y * self.row_pixels() + x) as usize;
        let mut v = self.fb.get(i) as u32 | (self.fb.get(i + 1) as u32) << 16;
        if bit(mode, 15) {
            v = v.rotate_left(16);
        }
        if bit(mode, 16) {
            v = v.swap_bytes();
        }
        v
    }

    /// Writes the bytes of `v` that `bytes` has bits for.
    pub fn lfb_write(&mut self, at: u32, v: u32, bytes: u32) {
        let mode = self.regs[LFB_MODE];
        let (mut v, mut low, mut high) = (v, bytes & 3 != 0, bytes & 0xc != 0);
        if bit(mode, 12) {
            v = v.swap_bytes();
            (low, high) = (high, low);
        }
        if bit(mode, 11) {
            v = v.rotate_left(16);
            (low, high) = (high, low);
        }
        let za_color = self.regs[ZA_COLOR];
        let (mut px, n) = expand(bits(mode, 0, 4), bits(mode, 9, 2), v, za_color);
        let half = |on: bool, p: &mut Pixel| {
            if !on {
                *p = Pixel::default();
            }
        };
        if n == 2 {
            half(low, &mut px[0]);
            half(high, &mut px[1]);
        } else {
            px[0].has_color &= low;
            px[0].has_alpha &= low;
            px[0].has_depth &= high;
        }
        let (x, y) = if n == 2 { ((at << 1 & 0x3ff) as i32, bits(at, 9, 10) as i32) } else { ((at & 0x3ff) as i32, bits(at, 10, 10) as i32) };

        let buffer = bits(mode, 4, 2);
        if buffer > 1 {
            return;
        }
        self.flush();
        let Some(st) = self.state_for(buffer) else { return };
        self.front_dirty |= buffer == 0;
        let mut count = Counters::default();
        for (x, p) in (x..).zip(&px[..n]) {
            if !(p.has_color || p.has_alpha || p.has_depth) {
                continue;
            }
            if bit(mode, 8) {
                let p = LfbPixel { x, y, argb: p.argb, z: p.z, const_w: bit(mode, 14) };
                lfb_pixel(&st, &self.fb, &p, &mut count);
                continue;
            }
            let y = if bit(mode, 13) { st.y_origin - y } else { y };
            let i = y * st.row_pixels + x;
            if p.has_color {
                self.fb.set((st.dest + i) as usize, dither_pixel(&st, x, y, p.argb));
            }
            if let Some(depth) = st.depth {
                if bit(st.fbz_mode, 18) {
                    if p.has_alpha {
                        self.fb.set((depth + i) as usize, (p.argb >> 24) as u16);
                    }
                } else if p.has_depth {
                    self.fb.set((depth + i) as usize, p.z);
                }
            }
            count.pixels_out += 1;
        }
        self.count(&count);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_order_follows_the_lane_setting() {
        let red = |format, lanes, v| expand(format, lanes, v, 0).0[0].argb & 0xff_ffff;
        assert_eq!([0, 1, 2, 3].map(|l| red(0, l, 0xf800)), [0xff_0000, 0xff, 0xff_0000, 0xff]);
        assert_eq!([0, 1].map(|l| red(1, l, 0x7c00)), [0xff_0000, 0xff]);
        assert_eq!([2, 3].map(|l| red(1, l, 0xf800)), [0xff_0000, 0xff]);
        let v = 0x1122_3344;
        assert_eq!([0, 1, 2, 3].map(|l| expand(5, l, v, 0).0[0].argb), [0x1122_3344, 0x1144_3322, 0x4411_2233, 0x4433_2211]);
    }

    #[test]
    fn alpha_and_depth_come_from_za_color_unless_the_format_has_them() {
        let (px, n) = expand(0, 0, 0xffff_0000, 0x8000_1234);
        assert_eq!((n, px[0].argb, px[1].argb, px[0].z), (2, 0x8000_0000, 0x80ff_ffff, 0x1234));
        let (px, n) = expand(14, 0, 0x5678_8000, 0x8000_1234);
        assert_eq!((n, px[0].argb, px[0].z), (1, 0xff00_0000, 0x5678));
    }
}
