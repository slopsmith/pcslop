//! The 2D engine, run on the CPU: fills, blits with any ROP3, host data
//! uploads with colour expansion, and lines. Register writes and the CP's
//! 2D packets both end here.
//!
//! How DP_GUI_MASTER_CNTL splits into DP_DATATYPE and DP_MIX and loads the
//! default pitch, offset and scissor follows QEMU's ati-vga
//! (hw/display/ati.c, BALATON Zoltan, GPL-2.0-or-later); the packet layouts
//! follow AMD's R5xx Acceleration guide (v1.5, section 6.2.2).
//!
//! DP_SRC_ENDIAN's address and name come from Linux's radeonfb
//! (include/video/radeon.h, Ani Joshi, Ben Herrenschmidt and others, GPL-2.0).
//! Mac OS X uploads GL_UNSIGNED_INT_8_8_8_8 textures with it.
//!
//! Tiled surfaces are kept linear: the CRTC scans them out linearly too, and
//! CPU accesses through the SURFACE_* ranges are linear on real hardware.

use std::time::{Duration, Instant};

use crate::cp::op;
use crate::mem::BusMemory;
use crate::regs::*;
use crate::Radeon;

const COORD_MAX: i32 = 8192;

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, snapshot::Snap)]
pub(crate) struct Surface {
    /// In the memory controller's address space.
    pub offset: u32,
    pub pitch: u32,
}

impl Surface {
    fn from_pitch_offset(v: u32) -> Self {
        Surface { offset: (v & 0x3f_ffff) << 10, pitch: ((v >> 22) & 0xff) * 64 }
    }
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, snapshot::Snap)]
pub(crate) struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

/// A blit waiting for its source pixels through HOST_DATA.
#[derive(Debug, Default, snapshot::Snap)]
pub(crate) struct HostBlit {
    rect: Rect,
    data: Vec<u32>,
    needed: usize,
}

#[derive(Default, snapshot::Snap)]
pub(crate) struct Engine {
    pub dst: Surface,
    pub src: Surface,
    pub default: Surface,
    /// Left, top, right and bottom; right and bottom are exclusive.
    pub sc: [i32; 4],
    pub dst_x: i32,
    pub dst_y: i32,
    pub src_x: i32,
    pub src_y: i32,
    pub width: i32,
    pub height: i32,
    pub line: (i32, i32),
    pub host: Option<HostBlit>,
    pub ops: u64,
    /// GMC bit 27, the third bit of the source type, which selects palette
    /// sources (R5xx Acceleration guide v1.5, DP_GUI_MASTER_CNTL).
    pub src_type_hi: bool,
    /// Entries from LOAD_PALETTE, already in the destination format.
    pub palette: Vec<u32>,
    /// Operations Metal took.
    #[snap(skip)]
    pub metal_ops: u64,
    #[snap(skip)]
    pub stats: [KindStats; KINDS.len()],
}

struct Cursor<'a> {
    body: &'a [u32],
    i: usize,
}

impl<'a> Cursor<'a> {
    fn next(&mut self) -> Option<u32> {
        let v = self.body.get(self.i).copied();
        self.i += 1;
        v
    }

    fn take(&mut self, n: usize) -> &'a [u32] {
        let start = self.i.min(self.body.len());
        let end = (start + n).min(self.body.len());
        self.i = end;
        &self.body[start..end]
    }
}

enum Test {
    Always,
    Equal(u32),
    NotEqual(u32),
}

impl Test {
    fn holds(&self, v: u32) -> bool {
        match *self {
            Test::Always => true,
            Test::Equal(r) => v == r,
            Test::NotEqual(r) => v != r,
        }
    }
}

struct Compare {
    src: Option<Test>,
    dst: Option<Test>,
    mask: u32,
}

impl Compare {
    fn skips(&self, s: u32, d: u32) -> bool {
        self.src.as_ref().is_some_and(|t| t.holds(s & self.mask)) || self.dst.as_ref().is_some_and(|t| t.holds(d & self.mask))
    }
}

/// What a 2D operation is, for the counters in the status report.
#[derive(Clone, Copy)]
pub(crate) enum Kind {
    Fill,
    /// Within VRAM, SRCCOPY with every plane written.
    Copy,
    /// The same, with a surface in system memory.
    BusCopy,
    /// A copy that swaps bytes.
    Swap,
    /// Other ROPs, brushes, colour compares and masked writes.
    Mix,
    Host,
    Mono,
    Line,
}

const KINDS: [&str; 8] = ["fill", "copy", "bus copy", "swap", "mix", "host", "mono", "line"];

/// How often each kind of 2D operation ran, on Metal and on the CPU, and what the CPU's cost.
#[derive(Clone, Copy, Default)]
pub(crate) struct KindStats {
    metal: u64,
    cpu: u64,
    pixels: u64,
    /// Operations that waited for Metal, and the time that took.
    waits: u64,
    wait: Duration,
    /// Time on this thread without the waits.
    busy: Duration,
}

/// Source pixels for one operation.
enum Src<'a> {
    None,
    /// A rectangle of `bpp`-byte pixels, `stride` pixels per row.
    Pixels {
        data: &'a [u8],
        stride: usize,
    },
    /// One bit per pixel; `row_bits` apart, starting at bit 0 of the rectangle.
    Mono {
        data: &'a [u32],
        row_bits: usize,
        lsb_first: bool,
    },
}

fn sext16(v: u32) -> i32 {
    v as u16 as i16 as i32
}

/// The Windows ROP3 of pattern, source and destination, bit by bit.
pub(crate) fn rop3(rop: u8, p: u32, s: u32, d: u32) -> u32 {
    let mut r = 0;
    for i in 0..8 {
        if rop >> i & 1 != 0 {
            let pm = if i & 4 != 0 { p } else { !p };
            let sm = if i & 2 != 0 { s } else { !s };
            let dm = if i & 1 != 0 { d } else { !d };
            r |= pm & sm & dm;
        }
    }
    r
}

fn uses_src(rop: u8) -> bool {
    (rop >> 2 ^ rop) & 0x33 != 0
}

fn uses_pat(rop: u8) -> bool {
    (rop >> 4 ^ rop) & 0x0f != 0
}

/// Bytes per pixel of a GMC/DP_DATATYPE destination type.
pub(crate) fn bytes_per_pixel(datatype: u32) -> Option<usize> {
    match datatype & 0xf {
        2 | 7 | 8 | 9 => Some(1),
        3 | 4 | 11 | 12 | 15 => Some(2),
        6 | 14 => Some(4),
        _ => None,
    }
}

fn pixel_mask(bpp: usize) -> u32 {
    if bpp >= 4 { u32::MAX } else { (1 << (8 * bpp)) - 1 }
}

fn mono_bit(data: &[u32], bit: usize, lsb_first: bool) -> bool {
    let word = data.get(bit / 32).copied().unwrap_or(0);
    let i = bit % 32;
    let shift = if lsb_first { i } else { (i & !7) | (7 - (i & 7)) };
    word >> shift & 1 != 0
}

impl Radeon {
    /// Runs a 2D operation of `pixels` pixels and counts it as `kind`.
    fn counted(&mut self, kind: Kind, pixels: i64, run: impl FnOnce(&mut Self)) {
        let waits = |r: &Self| r.metal.as_ref().map_or((0, Duration::ZERO), |m| (m.stats().2, m.waited()));
        let (metal, before, start) = (self.engine.metal_ops, waits(self), Instant::now());
        run(self);
        let took = start.elapsed();
        let after = waits(self);
        let on_metal = self.engine.metal_ops != metal;
        let s = &mut self.engine.stats[kind as usize];
        if on_metal { s.metal += 1 } else { s.cpu += 1 }
        s.pixels += pixels.max(0) as u64;
        s.waits += after.0 - before.0;
        s.wait += after.1 - before.1;
        s.busy += took.saturating_sub(after.1 - before.1);
    }

    /// The 2D engine's counters for the status report.
    pub(crate) fn describe_2d(&self) -> String {
        let mut s = String::from("radeon 2d:");
        for (name, k) in KINDS.iter().zip(&self.engine.stats).filter(|(_, k)| k.metal + k.cpu > 0) {
            s += &format!(
                " | {name} metal {} cpu {} kpixels {} waits {} wait us {} busy us {}",
                k.metal,
                k.cpu,
                k.pixels / 1000,
                k.waits,
                k.wait.as_micros(),
                k.busy.as_micros()
            );
        }
        s
    }

    /// What a blit from `src_source` 2 or without a source is.
    fn blit_kind(&self) -> Kind {
        let bpp = bytes_per_pixel(self.datatype()).unwrap_or(4);
        let plain = self.write_mask(bpp) == pixel_mask(bpp) && self.colour_compare().is_none();
        let solid = matches!((self.datatype() >> 8) & 0xf, 13 | 14);
        let in_vram = |s: Surface| self.surface_vram(s.offset).is_some();
        match self.rop() {
            0xcc if plain && self.src_source() == 2 => match (self.src_swap() != 0, in_vram(self.engine.src) && in_vram(self.engine.dst)) {
                (true, _) => Kind::Swap,
                (false, true) => Kind::Copy,
                (false, false) => Kind::BusCopy,
            },
            0x00 | 0xff if plain => Kind::Fill,
            0xf0 if plain && solid => Kind::Fill,
            _ => Kind::Mix,
        }
    }

    fn datatype(&self) -> u32 {
        self.reg(DP_DATATYPE)
    }

    /// 0 and 1 are mono opaque and transparent, 3 matches the destination,
    /// 5 indexes the palette with 8-bit pixels.
    fn src_type(&self) -> u32 {
        (self.datatype() >> 16) & 3 | (self.engine.src_type_hi as u32) << 2
    }

    fn rop(&self) -> u8 {
        (self.reg(DP_MIX) >> 16) as u8
    }

    /// DP_MIX's source select: 2 is VRAM, 3 and 4 are HOST_DATA.
    fn src_source(&self) -> u32 {
        (self.reg(DP_MIX) >> 8) & 7
    }

    fn default_scissor(&self) -> [i32; 4] {
        let br = self.reg(DEFAULT_SC_BOTTOM_RIGHT);
        [0, 0, (br & 0x3fff) as i32, ((br >> 16) & 0x3fff) as i32]
    }

    fn gui_master_written(&mut self, g: u32) {
        self.engine.src_type_hi = g & 1 << 27 != 0;
        let dt = self.reg(DP_DATATYPE) & !0x4003_0f0f;
        self.regs[DP_DATATYPE as usize / 4] = dt | (g >> 8 & 0xf) | (g >> 4 & 0xf) << 8 | (g >> 12 & 3) << 16 | (g >> 14 & 1) << 30;
        let mix = self.reg(DP_MIX) & !0x00ff_0700;
        self.regs[DP_MIX as usize / 4] = mix | (g & 0x00ff_0000) | (g >> 24 & 7) << 8;
        // A GMC write also sets DP_CNTL's directions, as 86Box's Rage 128 model
        // does after ATI's RAGE 128 PRO Register Reference Guide (DP_CNTL).
        self.regs[DP_CNTL as usize / 4] |= DST_X_LEFT_TO_RIGHT | DST_Y_TOP_TO_BOTTOM;
        if g & GMC_SRC_PITCH_OFFSET_CNTL == 0 {
            self.engine.src = self.engine.default;
        }
        if g & GMC_DST_PITCH_OFFSET_CNTL == 0 {
            self.engine.dst = self.engine.default;
        }
        if g & GMC_DST_CLIPPING == 0 {
            self.engine.sc = self.default_scissor();
        }
        if g & GMC_WR_MSK_DIS != 0 {
            self.regs[DP_WRITE_MASK as usize / 4] = u32::MAX;
        }
        if g & GMC_CLR_CMP_CNTL_DIS != 0 {
            self.regs[CLR_CMP_CNTL as usize / 4] = 0;
        }
    }

    /// Side effects of writing a 2D engine register; false if `reg` has none.
    pub(crate) fn engine_register_written(&mut self, reg: u32, v: u32, mem: &mut dyn BusMemory) -> bool {
        let e = &mut self.engine;
        match reg {
            DP_GUI_MASTER_CNTL | DP_GUI_MASTER_CNTL_C => self.gui_master_written(v),
            DST_PITCH_OFFSET | DST_PITCH_OFFSET_C => e.dst = Surface::from_pitch_offset(v),
            SRC_PITCH_OFFSET => e.src = Surface::from_pitch_offset(v),
            DEFAULT_OFFSET => e.default = Surface::from_pitch_offset(v),
            DST_OFFSET => e.dst.offset = v,
            DST_PITCH => e.dst.pitch = v & 0x3fff,
            SRC_OFFSET => e.src.offset = v,
            SRC_PITCH => e.src.pitch = v & 0x3fff,
            SC_TOP_LEFT | SC_TOP_LEFT_C => {
                e.sc[0] = sext16(v);
                e.sc[1] = sext16(v >> 16);
            }
            SC_BOTTOM_RIGHT | SC_BOTTOM_RIGHT_C => {
                e.sc[2] = sext16(v);
                e.sc[3] = sext16(v >> 16);
            }
            SC_LEFT => e.sc[0] = sext16(v),
            SC_TOP => e.sc[1] = sext16(v),
            SC_RIGHT => e.sc[2] = sext16(v),
            SC_BOTTOM => e.sc[3] = sext16(v),
            SRC_Y_X => (e.src_y, e.src_x) = (sext16(v >> 16), sext16(v)),
            SRC_X_Y => (e.src_x, e.src_y) = (sext16(v >> 16), sext16(v)),
            SRC_X => e.src_x = sext16(v),
            SRC_Y => e.src_y = sext16(v),
            DST_Y_X => (e.dst_y, e.dst_x) = (sext16(v >> 16), sext16(v)),
            DST_X_Y => (e.dst_x, e.dst_y) = (sext16(v >> 16), sext16(v)),
            DST_X => e.dst_x = sext16(v),
            DST_Y => e.dst_y = sext16(v),
            DST_WIDTH => e.width = (v & 0x3fff) as i32,
            DST_HEIGHT => e.height = (v & 0x3fff) as i32,
            DST_HEIGHT_WIDTH | DST_HEIGHT_WIDTH_8 => {
                (e.height, e.width) = ((v >> 16 & 0x3fff) as i32, (v & 0x3fff) as i32);
                self.blit_from_registers(mem);
            }
            DST_WIDTH_HEIGHT => {
                (e.width, e.height) = ((v >> 16 & 0x3fff) as i32, (v & 0x3fff) as i32);
                self.blit_from_registers(mem);
            }
            DST_LINE_START => e.line = (sext16(v), sext16(v >> 16)),
            DST_LINE_END => {
                let from = e.line;
                let to = (sext16(v), sext16(v >> 16));
                self.line(from, to, mem);
                self.engine.line = to;
            }
            HOST_DATA0..=HOST_DATA_PORT => self.host_data(&[v], reg == HOST_DATA_LAST, mem),
            _ => return false,
        }
        true
    }

    /// Starts the blit that DST_WIDTH_HEIGHT and friends trigger, honouring
    /// DP_CNTL: a right-to-left or bottom-to-top blit names its far edge.
    fn blit_from_registers(&mut self, mem: &mut dyn BusMemory) {
        let e = &self.engine;
        let ctl = self.reg(DP_CNTL);
        let (w, h) = (e.width, e.height);
        let (mut x, mut y, mut sx, mut sy) = (e.dst_x, e.dst_y, e.src_x, e.src_y);
        if ctl & DST_X_LEFT_TO_RIGHT == 0 {
            x += 1 - w;
            sx += 1 - w;
        }
        if ctl & DST_Y_TOP_TO_BOTTOM == 0 {
            y += 1 - h;
            sy += 1 - h;
        }
        self.blit(Rect { x, y, w, h }, (sx, sy), mem);
    }

    fn blit(&mut self, rect: Rect, src: (i32, i32), mem: &mut dyn BusMemory) {
        if rect.w <= 0 || rect.h <= 0 {
            return;
        }
        if matches!(self.src_source(), 3 | 4) && uses_src(self.rop()) {
            self.finish_host_blit(mem);
            let needed = self.host_dwords(rect);
            self.engine.host = Some(HostBlit { rect, data: Vec::with_capacity(needed), needed });
            return;
        }
        self.counted(self.blit_kind(), rect.w as i64 * rect.h as i64, |r| {
            if uses_src(r.rop()) && r.src_source() == 2 {
                r.copy_from_vram(rect, src, mem);
            } else {
                r.draw(rect, Src::None, mem);
            }
        });
    }

    /// Dwords of HOST_DATA a blit of `rect` takes.
    fn host_dwords(&self, rect: Rect) -> usize {
        let (w, h) = (rect.w as usize, rect.h as usize);
        match self.src_type() {
            3 => (w * h * bytes_per_pixel(self.datatype()).unwrap_or(4)).div_ceil(4),
            5 => (w * h).div_ceil(4),
            _ if self.src_source() == 4 => (w.div_ceil(8) * h).div_ceil(4),
            _ => (w * h).div_ceil(32),
        }
    }

    fn host_data(&mut self, data: &[u32], last: bool, mem: &mut dyn BusMemory) {
        let Some(hb) = self.engine.host.as_mut() else {
            return;
        };
        hb.data.extend_from_slice(data);
        if last || hb.data.len() >= hb.needed {
            self.finish_host_blit(mem);
        }
    }

    fn finish_host_blit(&mut self, mem: &mut dyn BusMemory) {
        let Some(hb) = self.engine.host.take() else {
            return;
        };
        let kind = if self.src_type() < 3 { Kind::Mono } else { Kind::Host };
        self.counted(kind, hb.rect.w as i64 * hb.rect.h as i64, |r| r.draw_host_blit(hb, mem));
    }

    fn draw_host_blit(&mut self, hb: HostBlit, mem: &mut dyn BusMemory) {
        let w = hb.rect.w as usize;
        let ty = self.src_type();
        if ty == 5 {
            let bpp = bytes_per_pixel(self.datatype()).unwrap_or(4);
            let bytes: Vec<u8> = hb
                .data
                .iter()
                .flat_map(|d| d.to_le_bytes())
                .take(w * hb.rect.h as usize)
                .flat_map(|i| self.engine.palette.get(i as usize).copied().unwrap_or(0).to_le_bytes().into_iter().take(bpp))
                .collect();
            self.draw(hb.rect, Src::Pixels { data: &bytes, stride: w }, mem);
        } else if ty < 3 {
            let row_bits = if self.src_source() == 4 { w.div_ceil(8) * 8 } else { w };
            let lsb_first = self.datatype() & 1 << 30 != 0;
            self.draw(hb.rect, Src::Mono { data: &hb.data, row_bits, lsb_first }, mem);
        } else if ty == 3 {
            let bytes: Vec<u8> = hb.data.iter().flat_map(|d| d.to_le_bytes()).collect();
            self.draw(hb.rect, Src::Pixels { data: &bytes, stride: w }, mem);
        }
    }

    /// DP_SRC_ENDIAN as the address bits that differ between a byte and the
    /// one it swaps with. Encoded like TX_OFFSET's ENDIAN_SWAP.
    fn src_swap(&self) -> usize {
        [0, 1, 3, 2][(self.reg(DP_SRC_ENDIAN) & 3) as usize]
    }

    fn copy_from_vram(&mut self, rect: Rect, (sx, sy): (i32, i32), mem: &mut dyn BusMemory) {
        self.gpu_sync();
        let Some(bpp) = bytes_per_pixel(self.datatype()) else {
            return;
        };
        let src = self.engine.src;
        let pitch = src.pitch as usize;
        let (w, h) = (rect.w as usize, rect.h as usize);
        let swap = self.src_swap();
        if swap == 0 && self.simple_copy(rect, (sx, sy), bpp) {
            return;
        }
        let staged = match self.surface_vram(src.offset) {
            Some(_) => None,
            None => {
                let first = sy.max(0) as usize;
                let mut buf = vec![0; h * pitch];
                self.mc_read(mem, src.offset.wrapping_add((first * pitch) as u32), &mut buf);
                Some((first, buf))
            }
        };
        let (data, base): (&[u8], usize) = match &staged {
            Some((first, buf)) => (buf, 0usize.wrapping_sub(first * pitch)),
            None => (self.vram(), self.vram_of(src.offset)),
        };
        let mut pixels = vec![0u8; w * h * bpp];
        for j in 0..h {
            let row = sy + j as i32;
            if row < 0 {
                continue;
            }
            for i in 0..w {
                let col = sx + i as i32;
                if col < 0 {
                    continue;
                }
                let a = base.wrapping_add(row as usize * pitch + col as usize * bpp);
                for (b, p) in pixels[(j * w + i) * bpp..][..bpp].iter_mut().enumerate() {
                    *p = data.get(a.wrapping_add(b) ^ swap).copied().unwrap_or(0);
                }
            }
        }
        self.draw(rect, Src::Pixels { data: &pixels, stride: w }, mem);
    }

    /// The common SRCCOPY with every plane written, done a row at a time.
    fn simple_copy(&mut self, rect: Rect, (sx, sy): (i32, i32), bpp: usize) -> bool {
        if self.rop() != 0xcc || self.write_mask(bpp) != pixel_mask(bpp) || self.colour_compare().is_some() {
            return false;
        }
        let Some(clip) = self.clip(rect) else {
            return true;
        };
        let (dx0, dy0) = (clip.x, clip.y);
        let (sx0, sy0) = (sx + (clip.x - rect.x), sy + (clip.y - rect.y));
        if sx0 < 0 || sy0 < 0 {
            return false;
        }
        let (src, dst) = (self.engine.src, self.engine.dst);
        let (Some(sbase), Some(dbase)) = (self.surface_vram(src.offset), self.surface_vram(dst.offset)) else {
            return false;
        };
        let (sp, dp) = (src.pitch as usize, dst.pitch as usize);
        let row_bytes = clip.w as usize * bpp;
        let last = |base: usize, pitch: usize, x: i32, y: i32| base + (y as usize + clip.h as usize - 1) * pitch + x as usize * bpp + row_bytes;
        if last(sbase, sp, sx0, sy0) > self.vram_size() || last(dbase, dp, dx0, dy0) > self.vram_size() {
            return false;
        }
        let vram = self.guest_vram();
        let rows: Box<dyn Iterator<Item = usize>> =
            if dbase + dy0 as usize * dp > sbase + sy0 as usize * sp { Box::new((0..clip.h as usize).rev()) } else { Box::new(0..clip.h as usize) };
        for j in rows {
            let s = sbase + (sy0 as usize + j) * sp + sx0 as usize * bpp;
            let d = dbase + (dy0 as usize + j) * dp + dx0 as usize * bpp;
            vram.copy_within(s..s + row_bytes, d);
        }
        self.engine.ops += 1;
        true
    }

    fn write_mask(&self, bpp: usize) -> u32 {
        self.reg(DP_WRITE_MASK) & pixel_mask(bpp)
    }

    /// CLR_CMP_CNTL's source and destination compares. A pixel whose compare
    /// holds is left alone, which is how X's transparent blits use it.
    fn colour_compare(&self) -> Option<Compare> {
        let cntl = self.reg(CLR_CMP_CNTL);
        let mask = self.reg(CLR_CMP_MASK);
        let test = |f: u32, reg: u32| match f & 7 {
            1 => Some(Test::Always),
            4 => Some(Test::Equal(self.reg(reg) & mask)),
            5 => Some(Test::NotEqual(self.reg(reg) & mask)),
            _ => None,
        };
        let (use_src, use_dst) = match (cntl >> 24) & 3 {
            0 => (false, true),
            1 => (true, false),
            _ => (true, true),
        };
        let src = test(cntl, CLR_CMP_CLR_SRC).filter(|_| use_src);
        let dst = test(cntl >> 8, CLR_CMP_CLR_DST).filter(|_| use_dst);
        (src.is_some() || dst.is_some()).then_some(Compare { src, dst, mask })
    }

    /// `rect` cut to the scissor and the engine's coordinate range.
    fn clip(&self, rect: Rect) -> Option<Rect> {
        let sc = self.engine.sc;
        let x0 = rect.x.max(sc[0]).max(0);
        let y0 = rect.y.max(sc[1]).max(0);
        let x1 = (rect.x + rect.w).min(sc[2]).min(COORD_MAX);
        let y1 = (rect.y + rect.h).min(sc[3]).min(COORD_MAX);
        (x1 > x0 && y1 > y0).then_some(Rect { x: x0, y: y0, w: x1 - x0, h: y1 - y0 })
    }

    /// The brush at a screen pixel, or None where a transparent brush leaves
    /// the destination alone.
    fn pattern(&self, x: i32, y: i32, bpp: usize) -> Option<u32> {
        let fg = self.reg(DP_BRUSH_FRGD_CLR);
        let bg = self.reg(DP_BRUSH_BKGD_CLR);
        let org = self.reg(BRUSH_Y_X);
        let (px, py) = ((x + (org & 7) as i32) & 7, (y + (org >> 8 & 7) as i32) & 7);
        match (self.datatype() >> 8) & 0xf {
            t @ (0 | 1) => {
                let word = self.reg(BRUSH_DATA0 + 4 * (py as u32 / 4));
                let row = word >> (8 * (py % 4));
                if row >> px & 1 != 0 { Some(fg) } else { (t == 0).then_some(bg) }
            }
            10 => {
                let stride = if bpp == 3 { 4 } else { bpp };
                let off = (py as usize * 8 + px as usize) * stride;
                let word = self.reg(BRUSH_DATA0 + (off / 4) as u32);
                Some(word >> (8 * (off % 4)))
            }
            15 => Some(0),
            _ => Some(fg),
        }
    }

    /// Writes `rect` through the scissor with the current ROP, brush and
    /// write mask, taking source pixels from `src`.
    fn draw(&mut self, rect: Rect, src: Src, mem: &mut dyn BusMemory) {
        self.gpu_sync();
        let Some(bpp) = bytes_per_pixel(self.datatype()) else {
            return;
        };
        let Some(clip) = self.clip(rect) else { return };
        self.engine.ops += 1;
        let rop = self.rop();
        let pmask = pixel_mask(bpp);
        let mask = self.write_mask(bpp);
        let compare = self.colour_compare();
        let dst = self.engine.dst;
        let pitch = dst.pitch as usize;
        let in_vram = self.surface_vram(dst.offset);
        let base = in_vram.unwrap_or(0);
        let need_pat = uses_pat(rop);
        let need_src = uses_src(rop);
        let mono = self.src_type();
        let (sfg, sbg) = (self.reg(DP_SRC_FRGD_CLR), self.reg(DP_SRC_BKGD_CLR));
        let solid = matches!((self.datatype() >> 8) & 0xf, 13 | 14);
        if solid && !need_src && rop == 0xf0 && mask == pmask && in_vram.is_some() && self.fill_fast(clip, base, pitch, bpp) {
            return;
        }
        let pats: Vec<Option<u32>> = match (need_pat, solid) {
            (false, _) => vec![Some(0)],
            (true, true) => vec![Some(self.reg(DP_BRUSH_FRGD_CLR))],
            (true, false) => (0..64).map(|i| self.pattern(clip.x + (i % 8), clip.y + (i / 8), bpp)).collect(),
        };
        let first_row = clip.y as usize * pitch;
        let mut staged = match in_vram {
            Some(_) => None,
            None => {
                let mut buf = vec![0; clip.h as usize * pitch];
                self.mc_read(mem, dst.offset.wrapping_add(first_row as u32), &mut buf);
                Some(buf)
            }
        };
        let (vram, base): (&mut [u8], usize) = match &mut staged {
            Some(buf) => (buf, 0usize.wrapping_sub(first_row)),
            None => (self.guest_vram(), base),
        };
        for j in 0..clip.h {
            let y = clip.y + j;
            let row = (y - rect.y) as usize;
            for i in 0..clip.w {
                let x = clip.x + i;
                let col = (x - rect.x) as usize;
                let k = if pats.len() == 64 { ((j & 7) * 8 + (i & 7)) as usize } else { 0 };
                let Some(p) = pats[k] else { continue };
                let s = if need_src {
                    match &src {
                        Src::None => 0,
                        Src::Pixels { data, stride } => {
                            let k = (row * stride + col) * bpp;
                            match data.get(k..k + bpp) {
                                Some(b) => b.iter().rev().fold(0, |v, &b| v << 8 | b as u32),
                                None => 0,
                            }
                        }
                        Src::Mono { data, row_bits, lsb_first } => {
                            if mono_bit(data, row * row_bits + col, *lsb_first) {
                                sfg
                            } else if mono == 1 {
                                continue;
                            } else {
                                sbg
                            }
                        }
                    }
                } else {
                    0
                };
                let a = base.wrapping_add(y as usize * pitch + x as usize * bpp);
                let Some(px) = vram.get_mut(a..a.wrapping_add(bpp)) else {
                    continue;
                };
                let d = px.iter().rev().fold(0, |v, &b| v << 8 | b as u32);
                if let Some(c) = &compare
                    && c.skips(s, d)
                {
                    continue;
                }
                let r = (rop3(rop, p, s, d) & mask) | (d & !mask);
                px.copy_from_slice(&r.to_le_bytes()[..bpp]);
            }
        }
        if let Some(buf) = staged {
            self.mc_write(mem, dst.offset.wrapping_add(first_row as u32), &buf);
        }
    }

    fn fill_fast(&mut self, clip: Rect, base: usize, pitch: usize, bpp: usize) -> bool {
        let end = base + (clip.y + clip.h - 1) as usize * pitch + (clip.x + clip.w) as usize * bpp;
        if end > self.vram_size() {
            return false;
        }
        let colour = self.reg(DP_BRUSH_FRGD_CLR).to_le_bytes();
        let vram = self.guest_vram();
        for y in clip.y..clip.y + clip.h {
            let a = base + y as usize * pitch + clip.x as usize * bpp;
            for px in vram[a..a + clip.w as usize * bpp].chunks_exact_mut(bpp) {
                px.copy_from_slice(&colour[..bpp]);
            }
        }
        true
    }

    /// A line from `from` to `to` without its last pixel, as the engine draws
    /// DST_LINE_START to DST_LINE_END.
    fn line(&mut self, from: (i32, i32), to: (i32, i32), mem: &mut dyn BusMemory) {
        let pixels = (to.0 - from.0).abs().max((to.1 - from.1).abs());
        self.counted(Kind::Line, pixels as i64, |r| r.draw_line(from, to, mem));
    }

    fn draw_line(&mut self, from: (i32, i32), to: (i32, i32), mem: &mut dyn BusMemory) {
        let (mut x, mut y) = from;
        let (dx, dy) = ((to.0 - x).abs(), -(to.1 - y).abs());
        let (stepx, stepy) = (if x < to.0 { 1 } else { -1 }, if y < to.1 { 1 } else { -1 });
        let mut err = dx + dy;
        let brush = (self.datatype() >> 8) & 0xf;
        let mut count = self.reg(DST_LINE_PATCOUNT) & 0x1f;
        let pat = self.reg(BRUSH_DATA0);
        let (fg, bg) = (self.reg(DP_BRUSH_FRGD_CLR), self.reg(DP_BRUSH_BKGD_CLR));
        let saved = self.regs[DP_BRUSH_FRGD_CLR as usize / 4];
        let saved_type = self.regs[DP_DATATYPE as usize / 4];
        while (x, y) != to {
            let colour = match brush {
                6 | 7 => {
                    let on = pat >> count & 1 != 0;
                    count = (count + 1) & 31;
                    if on { Some(fg) } else { (brush == 6).then_some(bg) }
                }
                _ => Some(fg),
            };
            if let Some(c) = colour {
                self.regs[DP_BRUSH_FRGD_CLR as usize / 4] = c;
                self.regs[DP_DATATYPE as usize / 4] = (saved_type & !0xf00) | 13 << 8;
                self.draw(Rect { x, y, w: 1, h: 1 }, Src::None, mem);
            }
            let e2 = 2 * err;
            if e2 >= dy {
                err += dy;
                x += stepx;
            }
            if e2 <= dx {
                err += dx;
                y += stepy;
            }
        }
        self.regs[DP_BRUSH_FRGD_CLR as usize / 4] = saved;
        self.regs[DP_DATATYPE as usize / 4] = saved_type;
    }

    /// A type-3 2D packet: its SETTINGS become register writes, then its
    /// DATA_BLOCK draws.
    /// Blits (source X,Y; destination X,Y; width,height) triples with the current settings.
    /// Mac OS X's ATIRadeon9700 sends these after the BITBLT_MULTI that set them up.
    pub(crate) fn bitblt_rects(&mut self, mem: &mut dyn BusMemory, body: &[u32]) {
        for t in body.as_chunks::<3>().0 {
            let (s, d, size) = (t[0], t[1], t[2]);
            let rect = Rect { x: sext16(d >> 16), y: sext16(d), w: (size >> 16 & 0x3fff) as i32, h: (size & 0x3fff) as i32 };
            self.blit(rect, (sext16(s >> 16), sext16(s)), mem);
        }
    }

    pub(crate) fn packet_2d(&mut self, mem: &mut dyn BusMemory, opcode: u8, body: &[u32]) {
        let Some(start) = self.packet_settings(mem, body) else {
            return;
        };
        let mut c = Cursor { body, i: start };
        let mut next = || c.next();
        let xy = |v: u32| (sext16(v >> 16), sext16(v));
        match opcode {
            op::PAINT_MULTI => {
                while let (Some(pos), Some(size)) = (next(), next()) {
                    let ((x, y), (w, h)) = (xy(pos), xy(size));
                    self.blit(Rect { x, y, w, h }, (0, 0), mem);
                }
            }
            op::PAINT => {
                while let (Some(tl), Some(br)) = (next(), next()) {
                    let ((y, x), (b, r)) = (xy(tl), xy(br));
                    self.blit(Rect { x, y, w: r - x, h: b - y }, (0, 0), mem);
                }
            }
            op::BITBLT | op::BITBLT_MULTI => {
                while let (Some(s), Some(d), Some(size)) = (next(), next(), next()) {
                    let (s, (x, y)) = (xy(s), xy(d));
                    let (w, h) = ((size >> 16 & 0x3fff) as i32, (size & 0x3fff) as i32);
                    self.blit(Rect { x, y, w, h }, s, mem);
                }
            }
            op::HOSTDATA_BLT => {
                drop(next);
                let (Some(fg), Some(bg)) = (c.next(), c.next()) else {
                    return;
                };
                self.regs[DP_SRC_FRGD_CLR as usize / 4] = fg;
                self.regs[DP_SRC_BKGD_CLR as usize / 4] = bg;
                while let (Some(pos), Some(size), Some(n)) = (c.next(), c.next(), c.next()) {
                    let ((y, x), (h, w)) = (xy(pos), xy(size));
                    let data = c.take((n & 0x3fff) as usize);
                    self.blit(Rect { x, y, w, h }, (0, 0), mem);
                    self.host_data(data, true, mem);
                }
            }
            op::TRANS_BITBLT => {
                let (Some(cntl), Some(src_ref), Some(dst_ref)) = (next(), next(), next()) else { return };
                self.regs[CLR_CMP_CNTL as usize / 4] = cntl;
                self.regs[CLR_CMP_CLR_SRC as usize / 4] = src_ref;
                self.regs[CLR_CMP_CLR_DST as usize / 4] = dst_ref;
                while let (Some(s), Some(d), Some(size)) = (next(), next(), next()) {
                    let (s, (x, y)) = (xy(s), xy(d));
                    let (w, h) = ((size >> 16 & 0x3fff) as i32, (size & 0x3fff) as i32);
                    self.blit(Rect { x, y, w, h }, s, mem);
                }
            }
            op::POLYLINE => {
                let mut prev = None;
                while let Some(p) = next() {
                    let (y, x) = xy(p);
                    if let Some(from) = prev {
                        self.line(from, (x, y), mem);
                    }
                    prev = Some((x, y));
                }
            }
            op::POLYSCANLINES => {
                let Some(count) = next() else { return };
                for _ in 0..count {
                    let (Some(n), Some(top)) = (next(), next()) else {
                        return;
                    };
                    let (h, y) = xy(top);
                    for _ in 0..(n & 0x3fff) {
                        let Some(seg) = next() else { return };
                        let (end, start) = xy(seg);
                        self.blit(Rect { x: start, y, w: end - start, h }, (0, 0), mem);
                    }
                }
            }
            _ => self.note(&format!("cp: 2D opcode {opcode:#04x} not drawn")),
        }
    }

    /// NEXTCHAR: a monochrome bitmap drawn with the current colours and ROP.
    pub(crate) fn next_char(&mut self, body: &[u32], mem: &mut dyn BusMemory) {
        let (Some(&pos), Some(&size)) = (body.first(), body.get(1)) else { return };
        let rect = Rect { x: sext16(pos), y: sext16(pos >> 16), w: (size & 0xffff) as i32, h: (size >> 16 & 0xffff) as i32 };
        let lsb_first = self.datatype() & 1 << 30 != 0;
        self.counted(Kind::Mono, rect.w as i64 * rect.h as i64, |r| {
            r.draw(rect, Src::Mono { data: &body[2..], row_bits: rect.w as usize, lsb_first }, mem);
        });
    }

    /// Applies a 2D packet's SETTINGS and returns where its DATA_BLOCK starts.
    fn packet_settings(&mut self, mem: &mut dyn BusMemory, body: &[u32]) -> Option<usize> {
        let g = *body.first()?;
        let mut i = 1;
        let mut take = |n: usize| {
            let v = body.get(i..i + n);
            i += n;
            v
        };
        let mut writes = vec![(DP_GUI_MASTER_CNTL, g)];
        if g & GMC_SRC_PITCH_OFFSET_CNTL != 0 {
            writes.push((SRC_PITCH_OFFSET, take(1)?[0]));
        }
        if g & GMC_DST_PITCH_OFFSET_CNTL != 0 {
            writes.push((DST_PITCH_OFFSET, take(1)?[0]));
        }
        if g & GMC_SRC_CLIPPING != 0 {
            take(1)?;
        }
        if g & GMC_DST_CLIPPING != 0 {
            let sc = take(2)?;
            writes.push((SC_TOP_LEFT, sc[0]));
            writes.push((SC_BOTTOM_RIGHT, sc[1]));
        }
        let brush: &[u32] = match (g >> 4) & 0xf {
            0 => &[DP_BRUSH_BKGD_CLR, DP_BRUSH_FRGD_CLR, BRUSH_DATA0, BRUSH_DATA0 + 4],
            1 => &[DP_BRUSH_FRGD_CLR, BRUSH_DATA0, BRUSH_DATA0 + 4],
            6 => &[DP_BRUSH_BKGD_CLR, DP_BRUSH_FRGD_CLR, BRUSH_DATA0],
            7 => &[DP_BRUSH_FRGD_CLR, BRUSH_DATA0],
            13 | 14 => &[DP_BRUSH_FRGD_CLR],
            _ => &[],
        };
        for &reg in brush {
            writes.push((reg, take(1)?[0]));
        }
        if (g >> 4) & 0xf == 10 {
            let bpp = bytes_per_pixel(g >> 8).unwrap_or(4);
            for (k, &v) in take(16 * bpp)?.iter().enumerate() {
                writes.push((BRUSH_DATA0 + 4 * k as u32, v));
            }
        }
        if g & GMC_LD_BRUSH_Y_X != 0 {
            writes.push((BRUSH_Y_X, take(1)?[0]));
        }
        for (reg, v) in writes {
            self.write_reg(reg, v, u32::MAX, mem);
        }
        Some(i)
    }
}
