//! The 2D engine: screen copies, images from the CPU and fills.
//!
//! Ported from 86Box's `vid_voodoo_blitter.c`, by Sarah Walker
//! (GPL-2.0-or-later).

use snapshot::Snap;

use crate::engine::Engine;
use crate::raster::{State, dither_pixel};
use crate::regs::*;

/// An image the CPU is sending.
#[derive(Snap, Default)]
pub(crate) struct Blit {
    active: bool,
    column: i32,
    y: i32,
    rows: i32,
}

/// The blitter registers, taken apart.
struct Setup {
    command: u32,
    src: Surface,
    dst: Surface,
    /// Pixels and rows to go, less one, and in which direction.
    size: (i32, i32),
    step: (i32, i32),
    clip: Option<[i32; 4]>,
    src_key: Option<u32>,
    dst_key: Option<u32>,
    rop: u32,
    color: u32,
}

struct Surface {
    base: i32,
    stride: i32,
    x: i32,
    y: i32,
}

impl Surface {
    fn index(&self, x: i32, y: i32) -> usize {
        ((self.base + y * self.stride) / 2 + x) as usize
    }
}

fn in_range(range: u32, p: u16) -> bool {
    let c = |v: u32| [bits(v, 11, 5), bits(v, 5, 6), bits(v, 0, 5)];
    let (min, max, p) = (c(range), c(range >> 16), c(p as u32));
    (0..3).all(|i| (min[i]..=max[i]).contains(&p[i]))
}

/// One of the 16 ways to mix source and destination.
fn mix(rop: u32, s: u16, d: u16) -> u16 {
    let m = |n: u32| if bit(rop, n) { !0u16 } else { 0 };
    m(3) & s & d | m(2) & s & !d | m(1) & !s & d | m(0) & !s & !d
}

impl Setup {
    fn visible(&self, x: i32, y: i32) -> bool {
        self.clip.is_none_or(|[l, r, t, b]| (l..r).contains(&x) && (t..b).contains(&y))
    }

    fn mix(&self, s: u16, d: u16) -> u16 {
        let hit = |key: Option<u32>, p| key.is_some_and(|k| in_range(k, p)) as u32;
        mix(self.rop >> (4 * (hit(self.src_key, s) << 1 | hit(self.dst_key, d))), s, d)
    }
}

impl Engine {
    pub(crate) fn blit_write(&mut self, reg: usize, v: u32) {
        self.regs[reg] = v;
        match reg {
            BLT_DST_XY | BLT_SIZE | BLT_COMMAND if bit(v, 31) => self.blit_start(),
            BLT_DATA if self.blit.active => self.blit_data(v),
            _ => {}
        }
    }

    fn blit_setup(&self) -> Setup {
        let r = &self.regs;
        let command = r[BLT_COMMAND];
        let surface = |tiled: bool, base: u32, stride: u32, xy: u32| Surface {
            base: if tiled { (base & 0x3ff) << 12 } else { base & 0x3f_fff8 } as i32,
            stride: if tiled { (stride & 0x3f) * 64 } else { stride & 0xff8 } as i32,
            x: bits(xy, 0, 11) as i32,
            y: bits(xy, 16, 11) as i32,
        };
        let size = [0, 16].map(|lo| sext(bits(r[BLT_SIZE], lo, 12), 12));
        let clip = |reg: usize| [bits(r[reg], 16, 12) as i32, bits(r[reg], 0, 12) as i32];
        let ([l, right], [t, b]) = (clip(BLT_CLIP_X), clip(BLT_CLIP_Y));
        Setup {
            command,
            src: surface(bit(command, 14), r[BLT_SRC_BASE_ADDR], bits(r[BLT_XY_STRIDES], 0, 12), r[BLT_SRC_XY]),
            dst: surface(bit(command, 15), r[BLT_DST_BASE_ADDR], bits(r[BLT_XY_STRIDES], 16, 12), r[BLT_DST_XY]),
            size: (size[0].abs(), size[1].abs()),
            step: (if size[0] > 0 { 1 } else { -1 }, if size[1] > 0 { 1 } else { -1 }),
            clip: bit(command, 16).then_some([l, right, t, b]),
            src_key: bit(command, 10).then_some(r[BLT_SRC_CHROMA_RANGE]),
            dst_key: bit(command, 12).then_some(r[BLT_DST_CHROMA_RANGE]),
            rop: r[BLT_ROP],
            color: r[BLT_COLOR],
        }
    }

    fn blit_start(&mut self) {
        self.flush();
        self.front_dirty = true;
        let b = self.blit_setup();
        self.blit.active = false;
        let fill = b.color as u16;
        match b.command & 7 {
            0 => {
                for (i, j) in (0..=b.size.1).flat_map(|j| (0..=b.size.0).map(move |i| (i, j))) {
                    let (dx, dy) = (i * b.step.0, j * b.step.1);
                    let (x, y) = (b.dst.x + dx, b.dst.y + dy);
                    if b.visible(x, y) {
                        let s = self.fb.get(b.src.index(b.src.x + dx, b.src.y + dy));
                        let to = b.dst.index(x, y);
                        self.fb.set(to, b.mix(s, self.fb.get(to)));
                    }
                }
            }
            1 => self.blit = Blit { active: true, column: 0, y: b.dst.y, rows: b.size.1 },
            2 => {
                for (i, j) in (0..=b.size.1).flat_map(|j| (0..b.size.0).map(move |i| (i, j))) {
                    let (x, y) = (b.dst.x + i * b.step.0, b.dst.y + j * b.step.1);
                    if b.visible(x, y) {
                        self.fb.set(b.dst.index(x, y), fill);
                    }
                }
            }
            3 => {
                let (first, last) = (bits(self.regs[BLT_DST_XY], 16, 10), bits(self.regs[BLT_SIZE], 16, 10));
                for i in 0..(last as usize + 1) * 2048 {
                    self.fb.set(first as usize * 2048 + i, fill);
                }
            }
            _ => {}
        }
    }

    fn blit_data(&mut self, data: u32) {
        let b = self.blit_setup();
        let order = bits(b.command, 6, 2);
        let mut pixels = [0u16; 32];
        let mut n = 1;
        match bits(b.command, 3, 3) {
            0 | 1 => {
                n = 32;
                for (i, p) in pixels.iter_mut().enumerate() {
                    *p = (if bit(data, i as u32) { b.color } else { b.color >> 16 }) as u16;
                }
            }
            2 => {
                n = 2;
                let swap = |v: u16| if order & 1 != 0 { v >> 11 | v & 0x7e0 | v << 11 } else { v };
                pixels[..2].copy_from_slice(&[data as u16, (data >> 16) as u16].map(swap));
            }
            format => {
                let v = if order >= 2 { data >> 8 } else { data };
                let rgb = if order & 1 != 0 { v.swap_bytes() >> 8 } else { v & 0xff_ffff };
                let mode = match format {
                    4 => 1 << 8 | 1 << 11,
                    5 => 1 << 8,
                    _ => 0,
                };
                if let Some(st) = self.state_for(0) {
                    let st = State { fbz_mode: mode, ..st };
                    let x = b.dst.x + self.blit.column * b.step.0;
                    pixels[0] = dither_pixel(&st, x, self.blit.y, rgb);
                }
            }
        }
        self.flush();
        for &p in &pixels[..n] {
            if self.blit.column > b.size.0 {
                break;
            }
            let (x, y) = (b.dst.x + self.blit.column * b.step.0, self.blit.y);
            if b.visible(x, y) {
                let to = b.dst.index(x, y);
                self.fb.set(to, b.mix(p, self.fb.get(to)));
            }
            self.blit.column += 1;
        }
        self.front_dirty = true;
        if self.blit.column > b.size.0 {
            self.blit.column = 0;
            self.blit.y += b.step.1;
            self.blit.rows -= 1;
            self.blit.active = self.blit.rows >= 0;
        }
    }
}
