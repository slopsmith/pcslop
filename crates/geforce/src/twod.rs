//! The 2D object classes, drawn on the CPU: surfaces, solid shapes, text,
//! blits, images from the CPU, scaled images and memory copies.
//!
//! Methods and formats follow envytools' rnndb/graph and docs/hw/graph/2d;
//! what alpha 0 means for patterns and text follows XFree86's nv driver and
//! nvidiafb's nv_accel.c (Mark Vojkovich, Antonino Daplas).

use kelvin::{Copy2d, Fill2d};

use crate::display::{expand555, expand565};
use crate::graph::object;
use crate::mem::DmaObject;
use crate::{BusMemory, GeForce};

const METHODS: usize = 0x2000 / 4;

/// Color formats of an object's second word.
mod color {
    pub const Y8: u32 = 0x01;
    pub const A1R5G5B5: u32 = 0x06;
    pub const X1R5G5B5: u32 = 0x07;
    pub const X16A1R5G5B5: u32 = 0x08;
    pub const R5G6B5: u32 = 0x0a;
    pub const A16R5G6B5: u32 = 0x0b;
    pub const A8R8G8B8: u32 = 0x0d;
    pub const X8R8G8B8: u32 = 0x0e;
    /// Y8, V8, Y8, U8 from the lowest byte on or, for the second, the other way round in pairs.
    pub const YUY2: u32 = 0x12;
    pub const UYVY: u32 = 0x13;
    pub const AY8: u32 = 0x15;
}

const OP_ROP: u32 = 1;
const OP_BLEND: u32 = 2;
const OP_SRCCOPY: u32 = 3;
const OP_SRCCOPY_PREMULTIPLIED: u32 = 4;
const OP_BLEND_PREMULTIPLIED: u32 = 5;

const ROP_SRCCOPY: u8 = 0xcc;

/// What a subchannel's object was last told, by method number divided by 4.
#[derive(snapshot::Snap)]
pub(crate) struct SubchannelState {
    args: Vec<u32>,
    /// Words of image data that are not drawn yet.
    data: Vec<u32>,
    /// Rows of image data drawn, or words of a mono bitmap taken.
    done: u32,
    /// Pixels drawn of the image row after those.
    column: u32,
}

impl Default for SubchannelState {
    fn default() -> Self {
        SubchannelState { args: vec![0; METHODS], data: Vec::new(), done: 0, column: 0 }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, snapshot::Snap)]
pub(crate) struct Color {
    format: u32,
    value: u32,
}

#[derive(Clone, Copy, Debug, Default, snapshot::Snap)]
struct Surface {
    dma: DmaObject,
    offset: u32,
    pitch: u32,
    format: u32,
    /// Base 2 logarithms of a swizzled surface's width and height.
    swizzle: Option<(u32, u32)>,
}

/// The state that all 2D objects of a channel share.
#[derive(snapshot::Snap)]
pub(crate) struct TwoD {
    source: Surface,
    destination: Surface,
    swizzled: Surface,
    rop: u8,
    beta: u32,
    beta4: u32,
    chroma: Color,
    clip: Rect,
    pattern: Pattern,
}

impl Default for TwoD {
    fn default() -> Self {
        TwoD {
            source: Surface::default(),
            destination: Surface::default(),
            swizzled: Surface::default(),
            rop: ROP_SRCCOPY,
            beta: 0x7f80_0000,
            beta4: u32::MAX,
            chroma: Color::default(),
            clip: Rect::EVERYTHING,
            pattern: Pattern::default(),
        }
    }
}

impl TwoD {
    /// The first of the pattern's two colors, as it was set.
    pub fn pattern_color(&self) -> u32 {
        self.pattern.colors[0].value
    }
}

#[derive(snapshot::Snap)]
struct Pattern {
    shape: u32,
    /// The 64 colors instead of the two-color bitmap.
    color: bool,
    bitmap: u64,
    colors: [Color; 2],
    cells: [u32; 64],
}

impl Default for Pattern {
    fn default() -> Self {
        let white = Color { format: color::A8R8G8B8, value: u32::MAX };
        Pattern { shape: 0, color: false, bitmap: u64::MAX, colors: [white; 2], cells: [0; 64] }
    }
}

impl Pattern {
    /// The pattern's color at a place on the destination, None if it is transparent.
    fn at(&self, x: i32, y: i32) -> Option<Color> {
        let (x, y) = (x as u32, y as u32);
        let cell = (y & 7) << 3 | x & 7;
        if self.color {
            return Some(Color { format: color::X8R8G8B8, value: self.cells[cell as usize] });
        }
        let bit = match self.shape {
            1 => x & 63,
            2 => y & 63,
            _ => cell,
        };
        let c = self.colors[(self.bitmap >> bit & 1) as usize];
        c.opaque().then_some(c)
    }
}

/// Left, top, right and bottom, the last two exclusive.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, snapshot::Snap)]
struct Rect {
    l: i32,
    t: i32,
    r: i32,
    b: i32,
}

impl Rect {
    const EVERYTHING: Rect = Rect { l: 0, t: 0, r: 0x8000, b: 0x8000 };

    fn at((l, t): (i32, i32), (w, h): (i32, i32)) -> Rect {
        Rect { l, t, r: l + w, b: t + h }
    }

    fn corners(lt: u32, rb: u32) -> Rect {
        let ((l, t), (r, b)) = (xy(lt), xy(rb));
        Rect { l, t, r, b }
    }

    fn and(self, o: Rect) -> Rect {
        Rect { l: self.l.max(o.l), t: self.t.max(o.t), r: self.r.min(o.r), b: self.b.min(o.b) }
    }

    fn is_empty(self) -> bool {
        self.l >= self.r || self.t >= self.b
    }
}

fn xy(v: u32) -> (i32, i32) {
    (v as i16 as i32, (v >> 16) as i16 as i32)
}

/// Unsigned halves: a size, or a rectangle's corner with x in the high half after `swap`.
fn wh(v: u32) -> (i32, i32) {
    ((v & 0xffff) as i32, (v >> 16) as i32)
}

fn swap(v: u32) -> u32 {
    v.rotate_left(16)
}

impl Color {
    fn bytes(format: u32) -> u32 {
        match format {
            color::Y8 | color::AY8 => 1,
            color::A1R5G5B5 | color::X1R5G5B5 | color::R5G6B5 | color::YUY2 | color::UYVY => 2,
            _ => 4,
        }
    }

    fn opaque(self) -> bool {
        match self.format {
            color::A16R5G6B5 => self.value >> 16 != 0,
            color::X16A1R5G5B5 | color::A1R5G5B5 => self.value & 0x8000 != 0,
            color::A8R8G8B8 => self.value >> 24 != 0,
            _ => true,
        }
    }

    fn argb(self) -> u32 {
        let v = self.value;
        match self.format {
            color::Y8 => 0xff00_0000 | ((v & 0xff) * 0x01_0101),
            color::AY8 => (v & 0xff) * 0x0101_0101,
            color::A1R5G5B5 | color::X16A1R5G5B5 => ((v >> 15 & 1) * 0xff00_0000) | expand555(v),
            color::X1R5G5B5 => 0xff00_0000 | expand555(v),
            color::R5G6B5 => 0xff00_0000 | expand565(v),
            color::A16R5G6B5 => (v >> 24) << 24 | expand565(v),
            color::A8R8G8B8 => v,
            _ => 0xff00_0000 | v,
        }
    }
}

impl Surface {
    fn bytes(&self) -> u32 {
        match self.format {
            1 => 1,
            2..=5 => 2,
            _ => 4,
        }
    }

    fn depth_555(&self) -> bool {
        matches!(self.format, 2 | 3)
    }

    /// The value that `c` has on this surface.
    fn pixel(&self, c: Color) -> u32 {
        use color::*;
        let v = c.value;
        match self.format {
            1 => v & 0xff,
            5 => v & 0xffff,
            4 => match c.format {
                R5G6B5 | A16R5G6B5 => v & 0xffff,
                _ => {
                    let a = c.argb();
                    a >> 8 & 0xf800 | a >> 5 & 0x07e0 | a >> 3 & 0x1f
                }
            },
            2 | 3 => {
                let v = match c.format {
                    A1R5G5B5 | X1R5G5B5 | X16A1R5G5B5 => v & 0x7fff,
                    _ => {
                        let a = c.argb();
                        a >> 9 & 0x7c00 | a >> 6 & 0x03e0 | a >> 3 & 0x1f
                    }
                };
                self.fixed(v)
            }
            _ => self.fixed(c.argb()),
        }
    }

    /// `v` with the bits that the format has no component for.
    fn fixed(&self, v: u32) -> u32 {
        match self.format {
            1 => v & 0xff,
            2 => v & 0x7fff,
            3 => v & 0xffff | 0x8000,
            4 | 5 => v & 0xffff,
            6 => v & 0xff_ffff,
            7 => v | 0xff00_0000,
            8 => v & 0x7fff_ffff,
            9 => v | 0x8000_0000,
            _ => v,
        }
    }

    /// The format whose colors this surface holds.
    fn color_format(&self) -> u32 {
        match self.format {
            1 => color::Y8,
            2 | 3 => color::X1R5G5B5,
            4 => color::R5G6B5,
            6..=9 => color::X8R8G8B8,
            _ => color::A8R8G8B8,
        }
    }

    /// Offset in the surface's DMA object of a pixel.
    fn place(&self, x: i32, y: i32) -> u32 {
        let at = match self.swizzle {
            Some((w, h)) => swizzled(x as u32, y as u32, w, h) * self.bytes(),
            None => (y as u32).wrapping_mul(self.pitch).wrapping_add(x as u32 * self.bytes()),
        };
        self.offset.wrapping_add(at)
    }

    /// The part of `vram` bytes of VRAM from the first byte of `r` to its last, None if the surface is not in VRAM or the
    /// rectangle runs past the DMA object.
    fn range(&self, vram: usize, r: Rect) -> Option<(usize, usize)> {
        if r.is_empty() || !self.dma.vram {
            return None;
        }
        let (first, last) = match self.swizzle {
            Some((w, h)) => (self.offset as u64, self.offset as u64 + ((self.bytes() as u64) << (w + h))),
            None => {
                let row = |y: i32| self.offset as u64 + y as u64 * self.pitch as u64;
                let b = self.bytes() as u64;
                (row(r.t) + r.l as u64 * b, row(r.b - 1) + r.r as u64 * b)
            }
        };
        let base = self.dma.base() as u64 % vram as u64;
        (last <= self.dma.limit as u64 + 1 && base + last <= vram as u64)
            .then_some(((base + first) as usize, (base + last) as usize))
    }

    /// Any rectangle's worst case: all of VRAM.
    fn range_or_all(&self, vram: usize, r: Rect) -> (usize, usize) {
        self.range(vram, r).unwrap_or((0, vram))
    }
}

/// Index of a pixel whose x and y bits alternate until the smaller dimension runs out.
fn swizzled(x: u32, y: u32, log_w: u32, log_h: u32) -> u32 {
    let mut at = 0;
    let mut place = 0;
    for bit in 0..log_w.max(log_h) {
        if bit < log_w {
            at |= (x >> bit & 1) << place;
            place += 1;
        }
        if bit < log_h {
            at |= (y >> bit & 1) << place;
            place += 1;
        }
    }
    at
}

fn rop3(rop: u8, p: u32, s: u32, d: u32) -> u32 {
    match rop {
        0xcc => s,
        0xf0 => p,
        0x5a => p ^ d,
        0x66 => s ^ d,
        0x88 => s & d,
        0xee => s | d,
        0x55 => !d,
        0x00 => 0,
        0xff => u32::MAX,
        _ => (0..8).filter(|i| rop >> i & 1 != 0).fold(0, |v, i| {
            let term = |on: u32, x: u32| if on != 0 { x } else { !x };
            v | term(i & 4, p) & term(i & 2, s) & term(i & 1, d)
        }),
    }
}

fn rop_uses_pattern(rop: u8) -> bool {
    (rop >> 4 ^ rop) & 0xf != 0
}

fn rop_uses_destination(rop: u8) -> bool {
    (rop >> 1 ^ rop) & 0x55 != 0
}

fn scale(v: u32, by: u32) -> u32 {
    (v * by + 127) / 255
}

fn per_channel(f: impl Fn(u32) -> u32) -> u32 {
    (0..4).fold(0, |v, i| v | f(i * 8).min(255) << (i * 8))
}

/// How an object's pixels reach the destination.
#[derive(Clone, Copy)]
struct Paint {
    to: Surface,
    op: u32,
    rop: u8,
    clip: Rect,
    chroma: Option<u32>,
}

impl Paint {
    /// Pixels go to the destination as they are.
    fn copies(&self) -> bool {
        self.chroma.is_none() && (matches!(self.op, 0 | OP_SRCCOPY) || self.op == OP_ROP && self.rop == ROP_SRCCOPY)
    }

    fn needs_destination(&self) -> bool {
        match self.op {
            OP_ROP => rop_uses_destination(self.rop) || rop_uses_pattern(self.rop),
            OP_BLEND | OP_BLEND_PREMULTIPLIED => true,
            _ => false,
        }
    }
}

/// How a class numbers its context methods and what its image data are.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Rectangles,
    Lines,
    Triangles,
    Text,
    Blit,
    Image,
    IndexedImage,
    StretchedImage,
    ScaledImage,
    TextureUpload,
    Copy,
}

fn kind(class: u32) -> Option<Kind> {
    Some(match class {
        0x1c | 0x5c => Kind::Lines,
        0x1d | 0x5d => Kind::Triangles,
        0x1e | 0x5e => Kind::Rectangles,
        0x4a => Kind::Text,
        0x1f | 0x5f | 0x9f => Kind::Blit,
        0x21 | 0x61 | 0x65 | 0x8a => Kind::Image,
        0x60 | 0x64 => Kind::IndexedImage,
        0x36 | 0x76 | 0x66 => Kind::StretchedImage,
        0x37 | 0x77 | 0x63 | 0x89 => Kind::ScaledImage,
        0x7b => Kind::TextureUpload,
        0x39 => Kind::Copy,
        _ => return None,
    })
}

impl Kind {
    /// Methods that connect a color key, a clip rectangle and the operation.
    fn slots(self) -> (u32, u32, u32) {
        const NONE: u32 = 0;
        match self {
            Kind::Rectangles | Kind::Lines | Kind::Triangles => (NONE, 0x184, 0x2fc),
            Kind::Text => (NONE, NONE, 0x2fc),
            Kind::Blit | Kind::Image => (0x184, 0x188, 0x2fc),
            Kind::IndexedImage => (0x188, 0x18c, 0x3e4),
            Kind::StretchedImage => (0x184, NONE, 0x2fc),
            Kind::ScaledImage => (NONE, NONE, 0x304),
            Kind::TextureUpload | Kind::Copy => (NONE, NONE, NONE),
        }
    }

    /// The color format that value `v` of the object's format method stands for.
    fn color_format(self, v: u32) -> Option<u32> {
        use color::*;
        let known: &[u32] = match self {
            Kind::Image | Kind::IndexedImage | Kind::StretchedImage | Kind::TextureUpload => &[R5G6B5, A1R5G5B5, X1R5G5B5, A8R8G8B8, X8R8G8B8],
            Kind::ScaledImage => &[A1R5G5B5, X1R5G5B5, A8R8G8B8, X8R8G8B8, YUY2, UYVY, R5G6B5, Y8, AY8],
            _ => &[A16R5G6B5, X16A1R5G5B5, A8R8G8B8],
        };
        known.get(v.checked_sub(1)? as usize).copied()
    }
}

/// Methods of the text class that set the same thing. NVIDIA's XP driver gives a glyph's size and
/// place as for two-color bitmaps and its clip rectangle as for rectangles, then sends the bits of a
/// one-color bitmap.
const TEXT_ALIASES: [&[u32]; 4] = [&[0x5f4, 0x7ec, 0xbe4], &[0x5f8, 0x7f0, 0xbe8], &[0x7f8, 0xbf4, 0xbf8], &[0x7fc, 0xbfc]];

impl GeForce {
    fn arg(&self, subc: u32, method: u32) -> u32 {
        self.graph.channel.sub[subc as usize].args[method as usize / 4]
    }

    fn state(&mut self, subc: u32) -> &mut SubchannelState {
        &mut self.graph.channel.sub[subc as usize]
    }

    fn object_color(&self, subc: u32, value: u32) -> Color {
        Color { format: self.object_word(subc, 1) >> 8 & 0x3f, value }
    }

    /// Runs a method of a 2D object. False if there is none like it.
    pub(crate) fn two_d_method(&mut self, subc: u32, class: u32, method: u32, data: u32, bus: &mut dyn BusMemory) -> bool {
        if matches!(class, 0x12 | 0x72 | 0x17 | 0x57 | 0x18 | 0x44 | 0x19 | 0x43 | 0x42 | 0x62 | 0x52 | 0x9e) {
            return self.context_method(subc, class, method, data);
        }
        let Some(kind) = kind(class) else { return false };
        self.state(subc).args[method as usize / 4] = data;
        let (chroma, clip, operation) = kind.slots();
        if (0x184..0x200).contains(&method) {
            return self.connect(subc, kind, method, data, chroma, clip);
        }
        if method == operation {
            let word = self.object_word(subc, 0) & !(7 << object::OPERATION_SHIFT) | (data & 7) << object::OPERATION_SHIFT;
            self.set_object_word(subc, 0, word);
            return true;
        }
        let format_method = if kind == Kind::IndexedImage { 0x3e8 } else { 0x300 };
        if method == format_method && !matches!(kind, Kind::Blit | Kind::Copy) {
            let Some(f) = kind.color_format(data) else { return false };
            let word = self.object_word(subc, 1) & !0x3f00 | f << 8;
            self.set_object_word(subc, 1, word);
            return true;
        }
        match kind {
            Kind::Rectangles => self.rectangle_method(subc, method),
            Kind::Lines => self.line_method(subc, method, data),
            Kind::Triangles => self.triangle_method(subc, method, data),
            Kind::Text => self.text_method(subc, method, data, bus),
            Kind::Blit => {
                if method == 0x308 {
                    self.blit(subc, bus);
                }
                true
            }
            Kind::Image => self.image_method(subc, method, data, bus),
            Kind::StretchedImage => self.stretched_method(subc, method, data, bus),
            Kind::IndexedImage => self.indexed_method(subc, method, data, bus),
            Kind::TextureUpload => self.upload_method(subc, method, data, bus),
            Kind::ScaledImage => {
                if method == 0x40c {
                    self.scaled_image(subc, bus);
                }
                true
            }
            Kind::Copy => true,
        }
    }

    /// Connects a context object, or stops using one.
    fn connect(&mut self, subc: u32, kind: Kind, method: u32, instance: u32, chroma: u32, clip: u32) -> bool {
        let class = if instance == 0 { crate::graph::CLASS_NULL } else { self.ramin_read(instance) & 0xff };
        let on = class != crate::graph::CLASS_NULL;
        let old = self.object_word(subc, 0);
        let set = |bit: u32, on: bool| if on { old | bit } else { old & !bit };
        let new = match class {
            _ if method == chroma => set(object::CHROMA, on),
            _ if method == clip => set(object::CLIP, on),
            0x52 | 0x9e => set(object::SWIZZLE, true),
            0x42 | 0x62 => set(object::SWIZZLE, false),
            _ if method == 0x184 && matches!(kind, Kind::Copy | Kind::Text | Kind::ScaledImage | Kind::IndexedImage) => {
                let word = self.object_word(subc, 2) & !0xffff | instance >> 4;
                self.set_object_word(subc, 2, word);
                return true;
            }
            _ if method == 0x188 && kind == Kind::Copy => {
                let word = self.object_word(subc, 2) & 0xffff | instance >> 4 << 16;
                self.set_object_word(subc, 2, word);
                return true;
            }
            _ => return true,
        };
        if new != old {
            self.set_object_word(subc, 0, new);
        }
        true
    }

    /// Objects that hold state for the others.
    fn context_method(&mut self, subc: u32, class: u32, method: u32, data: u32) -> bool {
        let dma = |g: &GeForce| if data == 0 { DmaObject::default() } else { g.dma_object(data) };
        let format = || match data {
            1 => color::A16R5G6B5,
            2 => color::X16A1R5G5B5,
            _ => color::A8R8G8B8,
        };
        let dma = if (0x184..=0x188).contains(&method) { dma(self) } else { DmaObject::default() };
        let mono = self.object_word(subc, 1) & 3;
        let d = &mut self.graph.channel.two_d;
        match (class, method) {
            (0x12, 0x300) => d.beta = if data >> 31 != 0 { 0 } else { data },
            (0x72, 0x300) => d.beta4 = data,
            (0x17 | 0x57, 0x300) => d.chroma.format = format(),
            (0x17 | 0x57, 0x304) => d.chroma.value = data,
            (0x19, 0x300) => {
                let ((x, y), c) = (xy(data), d.clip);
                d.clip = Rect::at((x, y), (c.r - c.l, c.b - c.t));
            }
            (0x19, 0x304) => d.clip = Rect::at((d.clip.l, d.clip.t), wh(data)),
            (0x43, 0x300) => d.rop = data as u8,
            (0x42 | 0x62, 0x184) => d.source.dma = dma,
            (0x42 | 0x62, 0x188) => d.destination.dma = dma,
            (0x42 | 0x62, 0x300) => (d.source.format, d.destination.format) = (data & 0xff, data & 0xff),
            (0x42 | 0x62, 0x304) => (d.source.pitch, d.destination.pitch) = (data & 0xffff, data >> 16),
            (0x42 | 0x62, 0x308) => d.source.offset = data,
            (0x42 | 0x62, 0x30c) => d.destination.offset = data,
            (0x52 | 0x9e, 0x184) => d.swizzled.dma = dma,
            (0x52 | 0x9e, 0x300) => {
                d.swizzled.format = data & 0xff;
                d.swizzled.swizzle = Some((data >> 16 & 0x1f, data >> 24 & 0x1f));
            }
            (0x52 | 0x9e, 0x304) => d.swizzled.offset = data,
            (0x18 | 0x44, _) => {
                let p = &mut d.pattern;
                match method {
                    0x300 => p.colors.iter_mut().for_each(|c| c.format = format()),
                    0x304 => {
                        let word = self.object_word(subc, 1) & !3 | data & 3;
                        self.set_object_word(subc, 1, word);
                    }
                    0x308 => p.shape = data,
                    0x30c => p.color = data == 2,
                    0x310 | 0x314 => p.colors[(method as usize - 0x310) / 4].value = data,
                    0x318 | 0x31c => {
                        let v = if mono == MONO_CGA6 { data.swap_bytes().reverse_bits() } else { data };
                        let shift = (method - 0x318) * 8;
                        p.bitmap = p.bitmap & !(0xffff_ffff << shift) | (v as u64) << shift;
                    }
                    0x400..0x440 => {
                        let i = (method as usize - 0x400) / 4 * 4;
                        (0..4).for_each(|k| p.cells[i + k] = (data >> (8 * k) & 0xff) * 0x01_0101);
                    }
                    0x500..0x580 | 0x600..0x680 => {
                        let i = (method as usize & 0xff) / 4 * 2;
                        let expand = if method < 0x600 { expand565 } else { expand555 };
                        (0..2).for_each(|k| p.cells[i + k] = expand(data >> (16 * k) & 0xffff));
                    }
                    0x700..0x800 => p.cells[(method as usize - 0x700) / 4] = data & 0xff_ffff,
                    _ => return false,
                }
            }
            _ => return false,
        }
        true
    }

    /// The pipeline that the object on `subc` draws through.
    fn paint(&self, subc: u32) -> Paint {
        let word = self.object_word(subc, 0);
        let d = &self.graph.channel.two_d;
        let to = if word & object::SWIZZLE != 0 { d.swizzled } else { d.destination };
        let clip = if word & object::CLIP != 0 { d.clip.and(Rect::EVERYTHING) } else { Rect::EVERYTHING };
        let bounds = match to.swizzle {
            Some((w, h)) => Rect { l: 0, t: 0, r: 1 << w, b: 1 << h },
            None => Rect::EVERYTHING,
        };
        let chroma = (word & object::CHROMA != 0 && d.chroma.opaque()).then(|| to.pixel(d.chroma));
        Paint { to, op: word >> object::OPERATION_SHIFT & 7, rop: d.rop, clip: clip.and(bounds), chroma }
    }

    /// Draws one row of `pixels` from `x` on. Pixels that are None stay as they are.
    fn draw_row(&mut self, p: &Paint, x: i32, y: i32, pixels: &[Option<Color>], bus: &mut dyn BusMemory) {
        if y < p.clip.t || y >= p.clip.b {
            return;
        }
        let from = (p.clip.l - x).max(0) as usize;
        let to = ((p.clip.r - x).max(0) as usize).min(pixels.len());
        if from >= to {
            return;
        }
        let pixels = &pixels[from..to];
        let x = x + from as i32;
        let bytes = p.to.bytes() as usize;
        if p.to.swizzle.is_some() {
            for (i, c) in pixels.iter().enumerate() {
                let Some(c) = c else { continue };
                let at = p.to.place(x + i as i32, y);
                let mut old = [0; 4];
                p.to.dma.read(self.vga.vram(), bus, at, &mut old[..bytes]);
                if let Some(v) = self.combine(p, x + i as i32, y, *c, u32::from_le_bytes(old)) {
                    p.to.dma.write(self.vga.vram_mut(), bus, at, &v.to_le_bytes()[..bytes]);
                }
            }
            return;
        }
        let at = p.to.place(x, y);
        let mut row = vec![0; pixels.len() * bytes];
        if p.needs_destination() || p.chroma.is_some() || pixels.iter().any(|c| c.is_none()) {
            p.to.dma.read(self.vga.vram(), bus, at, &mut row);
        }
        for (i, (c, out)) in pixels.iter().zip(row.chunks_exact_mut(bytes)).enumerate() {
            let Some(c) = c else { continue };
            let mut old = [0; 4];
            old[..bytes].copy_from_slice(out);
            if let Some(v) = self.combine(p, x + i as i32, y, *c, u32::from_le_bytes(old)) {
                out.copy_from_slice(&v.to_le_bytes()[..bytes]);
            }
        }
        p.to.dma.write(self.vga.vram_mut(), bus, at, &row);
    }

    /// The new value of a destination pixel, None if it stays.
    fn combine(&self, p: &Paint, x: i32, y: i32, c: Color, old: u32) -> Option<u32> {
        let d = &self.graph.channel.two_d;
        let source = p.to.pixel(c);
        if p.chroma.is_some_and(|key| same_color(&p.to, key, source)) {
            return None;
        }
        Some(match p.op {
            OP_ROP => {
                let pattern = if rop_uses_pattern(p.rop) { p.to.pixel(d.pattern.at(x, y)?) } else { 0 };
                p.to.fixed(rop3(p.rop, pattern, source, old))
            }
            OP_BLEND | OP_SRCCOPY_PREMULTIPLIED | OP_BLEND_PREMULTIPLIED => {
                let s = c.argb();
                let back = Color { format: p.to.color_format(), value: old }.argb();
                let of = |v: u32, shift: u32| v >> shift & 0xff;
                let beta = d.beta >> 23 & 0xff;
                let v = per_channel(|i| match p.op {
                    OP_BLEND => {
                        let a = scale(s >> 24, beta);
                        scale(of(s, i), a) + scale(of(back, i), 255 - a)
                    }
                    OP_SRCCOPY_PREMULTIPLIED => scale(of(s, i), of(d.beta4, i)),
                    _ => scale(of(s, i), of(d.beta4, i)) + scale(of(back, i), 255 - scale(s >> 24, d.beta4 >> 24)),
                });
                p.to.pixel(Color { format: color::A8R8G8B8, value: v })
            }
            _ => source,
        })
    }

    /// Waits for 3D drawing that reads or writes what a 2D operation is about to touch.
    fn settle(&mut self, reads: &[(usize, usize)], write: Option<(usize, usize)>) {
        self.graph.blits += 1;
        self.graph.settle(reads, write.as_slice());
        if let Some((start, end)) = write {
            self.graph.vram_written(start, end);
        }
    }

    fn fill(&mut self, p: &Paint, r: Rect, c: Color) {
        let r = r.and(p.clip);
        if r.is_empty() {
            return;
        }
        let range = p.to.range(self.vram_size(), r);
        let bytes = p.to.bytes() as usize;
        let value = match p.op {
            OP_ROP if p.rop == 0 => Some(p.to.fixed(0)),
            OP_ROP if p.rop == 0xff => Some(p.to.fixed(u32::MAX)),
            _ => p.copies().then(|| p.to.pixel(c)),
        };
        if let (Some(value), Some((start, end)), None) = (value, range, p.to.swizzle) {
            let width = (r.r - r.l) as usize;
            let (rows, pitch) = ((r.b - r.t) as usize, p.to.pitch as usize);
            if self.graph.engine_mut().fill(&Fill2d { dst: start, pitch, width, rows, bpp: bytes, value }) {
                self.graph.blits += 1;
                return;
            }
            self.settle(&[], range);
            let row: Vec<u8> = value.to_le_bytes()[..bytes].repeat(width);
            let vram = &mut self.vga.vram_mut()[start..end];
            for line in 0..rows {
                vram[line * pitch..][..row.len()].copy_from_slice(&row);
            }
            return;
        }
        self.settle(&[], Some(p.to.range_or_all(self.vram_size(), r)));
        let pixels = vec![Some(c); (r.r - r.l) as usize];
        for y in r.t..r.b {
            self.draw_row(p, r.l, y, &pixels, &mut crate::NoBus);
        }
    }

    fn rectangle_method(&mut self, subc: u32, method: u32) -> bool {
        if (0x400..0x480).contains(&method) && method & 4 != 0 {
            let r = Rect::at(xy(self.arg(subc, method - 4)), wh(self.arg(subc, method)));
            let c = self.object_color(subc, self.arg(subc, 0x304));
            self.fill(&self.paint(subc), r, c);
        }
        true
    }

    fn line_method(&mut self, subc: u32, method: u32, data: u32) -> bool {
        let point32 = |x: u32, y: u32| (x as i32, y as i32);
        let color = self.arg(subc, 0x304);
        let (from, to, color) = match method {
            0x400..0x480 if method & 4 != 0 => (xy(self.arg(subc, method - 4)), xy(data), color),
            0x480..0x500 if method & 0xc == 0xc => {
                let a = |back| self.arg(subc, method - back);
                (point32(a(12), a(8)), point32(a(4), data), color)
            }
            0x504..0x580 => (xy(self.arg(subc, method - 4)), xy(data), color),
            0x58c..0x600 if method & 4 != 0 => {
                let a = |back| self.arg(subc, method - back);
                (point32(a(12), a(8)), point32(a(4), data), color)
            }
            0x60c..0x680 if method & 4 != 0 => (xy(self.arg(subc, method - 8)), xy(data), self.arg(subc, method - 4)),
            _ => return true,
        };
        self.line(subc, from, to, color);
        true
    }

    /// A line without its last pixel, as Bresenham draws it.
    fn line(&mut self, subc: u32, from: (i32, i32), to: (i32, i32), color: u32) {
        let p = self.paint(subc);
        let c = self.object_color(subc, color);
        let (dx, dy) = ((to.0 - from.0).abs(), (to.1 - from.1).abs());
        if dx.max(dy) > 0x1_0000 {
            return;
        }
        if dy == 0 || dx == 0 {
            let n = dx.max(dy);
            let l = if to.0 < from.0 { to.0 + 1 } else { from.0 };
            let t = if to.1 < from.1 { to.1 + 1 } else { from.1 };
            return self.fill(&p, Rect::at((l, t), if dy == 0 { (n, 1) } else { (1, n) }), c);
        }
        let all = Rect { l: from.0.min(to.0), t: from.1.min(to.1), r: from.0.max(to.0) + 1, b: from.1.max(to.1) + 1 }.and(p.clip);
        if all.is_empty() {
            return;
        }
        self.settle(&[], Some(p.to.range_or_all(self.vram_size(), all)));
        let (sx, sy) = ((to.0 - from.0).signum(), (to.1 - from.1).signum());
        let (mut x, mut y) = from;
        let (long, short) = (dx.max(dy), dx.min(dy));
        let mut error = 2 * short - long;
        for _ in 0..long {
            self.draw_row(&p, x, y, &[Some(c)], &mut crate::NoBus);
            let step = error > 0;
            error += 2 * short - if step { 2 * long } else { 0 };
            if dx >= dy || step {
                x += sx;
            }
            if dy > dx || step {
                y += sy;
            }
        }
    }

    fn triangle_method(&mut self, subc: u32, method: u32, data: u32) -> bool {
        let a = |back: u32| self.arg(subc, method - back);
        let color = self.arg(subc, 0x304);
        let (points, color) = match method {
            0x318 => ([xy(a(8)), xy(a(4)), xy(data)], color),
            0x334 => {
                let p = |back: u32| (a(back + 4) as i32, a(back) as i32);
                ([p(16), p(8), (a(4) as i32, data as i32)], color)
            }
            0x408..0x480 => ([xy(a(8)), xy(a(4)), xy(data)], color),
            0x494..0x500 if method & 4 != 0 => {
                let p = |back: u32| (a(back + 4) as i32, a(back) as i32);
                ([p(16), p(8), (a(4) as i32, data as i32)], color)
            }
            0x500..0x580 if method & 0xc == 0xc => ([xy(a(8)), xy(a(4)), xy(data)], a(12)),
            0x594..0x600 if method & 4 != 0 => ([xy(a(16)), xy(a(8)), xy(data)], a(4)),
            _ => return true,
        };
        self.triangle(subc, points, color);
        true
    }

    fn triangle(&mut self, subc: u32, mut v: [(i32, i32); 3], color: u32) {
        let p = self.paint(subc);
        let c = self.object_color(subc, color);
        v.sort_by_key(|&(x, y)| (y, x));
        let edge = |a: (i32, i32), b: (i32, i32), y: i32| {
            let (dy, dx) = ((b.1 - a.1) as i64, (b.0 - a.0) as i64);
            // Pixel centers: x at height y + 1/2, rounded so that a center on the edge counts to its right.
            (a.0 as i64 + (dx * (2 * (y - a.1) as i64 + 1) + dy - 1).div_euclid(2 * dy)) as i32
        };
        for y in v[0].1.max(p.clip.t)..v[2].1.min(p.clip.b) {
            let long = edge(v[0], v[2], y);
            let short = if y < v[1].1 { edge(v[0], v[1], y) } else { edge(v[1], v[2], y) };
            self.fill(&p, Rect { l: long.min(short), t: y, r: long.max(short), b: y + 1 }, c);
        }
    }

    /// Rectangles and mono bitmaps of the GDI class.
    fn text_method(&mut self, subc: u32, method: u32, data: u32, bus: &mut dyn BusMemory) -> bool {
        let clip = |g: &GeForce, at: u32| Rect::corners(g.arg(subc, at), g.arg(subc, at + 4));
        let color = |g: &GeForce, at: u32| g.object_color(subc, g.arg(subc, at));
        // The size in a one-color bitmap's own method is both sizes of the other kind.
        if let Some(same) = TEXT_ALIASES.iter().find(|a| a.contains(&method) && !matches!(method, 0xbf4 | 0xbf8)) {
            for &m in *same {
                self.state(subc).args[m as usize / 4] = data;
            }
        }
        match method {
            0x304 => {
                let word = self.object_word(subc, 1) & !3 | data & 3;
                self.set_object_word(subc, 1, word);
            }
            0x400..0x500 if method & 4 != 0 => {
                let r = Rect::at(xy(swap(self.arg(subc, method - 4))), wh(swap(data)));
                self.fill(&self.paint(subc), r, color(self, 0x3fc));
            }
            0x600..0x700 if method & 4 != 0 => {
                let mut p = self.paint(subc);
                p.clip = p.clip.and(clip(self, 0x5f4));
                self.fill(&p, Rect::corners(self.arg(subc, method - 4), data), color(self, 0x5fc));
            }
            0x7fc | 0xbfc => {
                let s = self.state(subc);
                s.data.clear();
                s.done = 0;
            }
            0x800..0xa00 => {
                let bitmap = Mono {
                    clip: clip(self, 0x7ec),
                    size_in: wh(self.arg(subc, 0xbf4)),
                    size_out: wh(self.arg(subc, 0xbf8)),
                    at: xy(self.arg(subc, 0xbfc)),
                    colors: [None, Some(color(self, 0x7f4))],
                };
                self.mono_data(subc, &bitmap, data, bus);
            }
            0xc00..0xe00 => {
                // The operations that envytools calls SRCCOPY_AND, ROP_AND and BLEND_AND skip colors
                // without alpha. The nv driver depends on it, nouveau's console on the others.
                let skips = self.object_word(subc, 0) >> object::OPERATION_SHIFT & 7 <= OP_BLEND;
                let opaque = |c: Color| (!skips || c.opaque()).then_some(c);
                let bitmap = Mono {
                    clip: clip(self, 0xbe4),
                    size_in: wh(self.arg(subc, 0xbf4)),
                    size_out: wh(self.arg(subc, 0xbf8)),
                    at: xy(self.arg(subc, 0xbfc)),
                    colors: [opaque(color(self, 0xbec)), opaque(color(self, 0xbf0))],
                };
                self.mono_data(subc, &bitmap, data, bus);
            }
            0x1000..0x1400 => {
                let at = ((data >> 8 & 0xfff) as i32, (data >> 20) as i32);
                self.character(subc, 0xff0, data & 0xff, at, bus);
            }
            0x1800..0x2000 if method & 4 != 0 => {
                let at = xy(self.arg(subc, method - 4));
                self.character(subc, 0x17f0, data, at, bus);
            }
            _ => {}
        }
        true
    }

    /// Takes 32 pixels of a mono bitmap, whose rows follow each other bit by bit.
    fn mono_data(&mut self, subc: u32, m: &Mono, data: u32, bus: &mut dyn BusMemory) {
        let (w, h) = m.size_in;
        if w == 0 || h == 0 {
            return;
        }
        let bits = if self.object_word(subc, 1) & 3 == MONO_CGA6 { data.swap_bytes().reverse_bits() } else { data };
        let s = self.state(subc);
        if s.done >= h as u32 {
            return;
        }
        s.data.push(bits);
        let words = (w as usize).div_ceil(32);
        let whole = w % 32 == 0;
        // Rows of a width that is no multiple of 32 share words, so all of the bitmap is drawn at its end.
        let total = if whole { words } else { (w as usize * h as usize).div_ceil(32) };
        if s.data.len() < total {
            return;
        }
        let bitmap = std::mem::take(&mut s.data);
        let first = s.done as i32;
        let rows = if whole { 1 } else { h };
        s.done += rows as u32;
        let mut p = self.paint(subc);
        p.clip = p.clip.and(m.clip).and(Rect::at(m.at, m.size_out));
        let area = Rect::at((m.at.0, m.at.1 + first), (w, rows)).and(p.clip);
        if area.is_empty() {
            return;
        }
        self.settle(&[], Some(p.to.range_or_all(self.vram_size(), area)));
        let mut pixels = Vec::with_capacity(w as usize);
        for row in 0..rows {
            pixels.clear();
            let start = (row * w) as usize;
            pixels.extend((start..start + w as usize).map(|i| m.colors[(bitmap[i / 32] >> (i % 32) & 1) as usize]));
            self.draw_row(&p, m.at.0, m.at.1 + first + row, &pixels, bus);
        }
    }

    /// A character of a font in memory: 1 bit a pixel, square cells of the font's pitch.
    fn character(&mut self, subc: u32, font: u32, index: u32, at: (i32, i32), bus: &mut dyn BusMemory) {
        let (offset, pitch) = (self.arg(subc, font) & 0x0fff_ffff, self.arg(subc, font) >> 28);
        let size = 1u32 << pitch;
        let dma = self.dma_object((self.object_word(subc, 2) & 0xffff) << 4);
        let row_bytes = (size / 8).max(1);
        let mut glyph = vec![0; (row_bytes * size) as usize];
        dma.read(self.vga.vram(), bus, offset + index * row_bytes * size, &mut glyph);
        let cga = self.object_word(subc, 1) & 3 == MONO_CGA6;
        let mut p = self.paint(subc);
        p.clip = p.clip.and(Rect::corners(self.arg(subc, font + 4), self.arg(subc, font + 8)));
        let c = self.object_color(subc, self.arg(subc, font + 12));
        let area = Rect::at(at, (size as i32, size as i32)).and(p.clip);
        if area.is_empty() {
            return;
        }
        self.settle(&[], Some(p.to.range_or_all(self.vram_size(), area)));
        for y in 0..size {
            let pixels: Vec<_> = (0..size)
                .map(|x| {
                    let b = glyph[(y * row_bytes + x / 8) as usize];
                    let bit = if cga { 7 - x % 8 } else { x % 8 };
                    (b >> bit & 1 != 0).then_some(c)
                })
                .collect();
            self.draw_row(&p, at.0, at.1 + y as i32, &pixels, bus);
        }
    }

    fn blit(&mut self, subc: u32, bus: &mut dyn BusMemory) {
        let p = self.paint(subc);
        let from = self.graph.channel.two_d.source;
        let (sx, sy) = xy(self.arg(subc, 0x300));
        let (dx, dy) = xy(self.arg(subc, 0x304));
        let r = Rect::at((dx, dy), wh(self.arg(subc, 0x308))).and(p.clip);
        let r = Rect { l: r.l.max(dx - sx), t: r.t.max(dy - sy), ..r };
        if r.is_empty() {
            return;
        }
        let read = Rect { l: r.l - dx + sx, t: r.t - dy + sy, r: r.r - dx + sx, b: r.b - dy + sy };
        let (width, rows) = ((r.r - r.l) as usize, (r.b - r.t) as usize);
        let bytes = p.to.bytes() as usize;
        let same = from.bytes() as usize == bytes && p.to.swizzle.is_none();
        let ranges = from.range(self.vram_size(), read).zip(p.to.range(self.vram_size(), r));
        if p.copies() && same && let Some((src, dst)) = ranges {
            let copy = Copy2d {
                src: src.0,
                dst: dst.0,
                src_pitch: from.pitch as usize,
                dst_pitch: p.to.pitch as usize,
                width: width * bytes,
                rows,
            };
            if self.graph.engine_mut().copy(&copy) {
                self.graph.blits += 1;
                return;
            }
            self.settle(&[src], Some(dst));
            let vram = self.vga.vram_mut();
            let mut line = |i: usize| {
                let s = copy.src + i * copy.src_pitch;
                vram.copy_within(s..s + copy.width, copy.dst + i * copy.dst_pitch);
            };
            if copy.dst > copy.src { (0..rows).rev().for_each(&mut line) } else { (0..rows).for_each(&mut line) }
            return;
        }
        self.settle(&[from.range_or_all(self.vram_size(), read)], Some(p.to.range_or_all(self.vram_size(), r)));
        let format = from.color_format();
        let bytes = from.bytes() as usize;
        let mut line = vec![0; width * bytes];
        let mut pixels = Vec::with_capacity(width);
        let up = from.place(read.l, read.t) < p.to.place(r.l, r.t);
        for i in 0..rows as i32 {
            let i = if up { rows as i32 - 1 - i } else { i };
            from.dma.read(self.vga.vram(), bus, from.place(read.l, read.t + i), &mut line);
            pixels.clear();
            pixels.extend(line.chunks_exact(bytes).map(|b| Some(Color { format, value: little_endian(b) })));
            self.draw_row(&p, r.l, r.t + i, &pixels, bus);
        }
    }

    /// Takes the pixels up to the end of the next row out of the image data that has arrived, or
    /// with `partial` as many as there are. Returns the row and the column of the first one.
    /// Rows follow each other without padding, so they share words if their size is no multiple
    /// of 4 bytes.
    fn image_row(&mut self, subc: u32, (width, height): (i32, i32), format: u32, partial: bool) -> Option<(i32, i32, Vec<Color>)> {
        let bytes = Color::bytes(format) as usize;
        let s = self.state(subc);
        let (row, column) = (s.done as usize, s.column as usize);
        if width == 0 || row >= height as usize {
            s.data.clear();
            return None;
        }
        let start = (row * width as usize + column) * bytes % 4;
        let there = (s.data.len() * 4).saturating_sub(start) / bytes;
        let left = width as usize - column;
        if there == 0 || there < left && !partial {
            return None;
        }
        let end = start + there.min(left) * bytes;
        let raw: Vec<u8> = s.data[..end.div_ceil(4)].iter().flat_map(|w| w.to_le_bytes()).collect();
        s.data.drain(..end / 4);
        if there < left {
            s.column += there as u32;
        } else {
            s.done += 1;
            s.column = 0;
        }
        let pixels = raw[start..end].chunks_exact(bytes).map(|b| Color { format, value: little_endian(b) }).collect();
        Some((row as i32, column as i32, pixels))
    }

    /// Draws the part of an image row that has arrived. Drivers fill memory with images that
    /// they never finish.
    pub(crate) fn finish_image_words(&mut self, subc: u32, bus: &mut dyn BusMemory) {
        if !self.state(subc).data.is_empty() {
            match kind(self.object_class(subc)) {
                Some(Kind::Image) => self.draw_image(subc, true, bus),
                Some(Kind::TextureUpload) => self.draw_upload(subc, true, bus),
                _ => {}
            }
        }
    }

    fn start_image(&mut self, subc: u32) {
        let s = self.state(subc);
        s.data.clear();
        s.done = 0;
        s.column = 0;
    }

    fn image_method(&mut self, subc: u32, method: u32, data: u32, bus: &mut dyn BusMemory) -> bool {
        match method {
            0x30c => self.start_image(subc),
            0x400.. => {
                self.state(subc).data.push(data);
                self.draw_image(subc, false, bus);
            }
            _ => {}
        }
        true
    }

    fn draw_image(&mut self, subc: u32, partial: bool, bus: &mut dyn BusMemory) {
        let size = wh(self.arg(subc, 0x30c));
        let format = self.object_word(subc, 1) >> 8 & 0x3f;
        while let Some((row, column, pixels)) = self.image_row(subc, size, format, partial) {
            let mut p = self.paint(subc);
            let at = xy(self.arg(subc, 0x304));
            p.clip = p.clip.and(Rect::at(at, wh(self.arg(subc, 0x308))));
            self.image_pixels(&p, at.0 + column, at.1 + row, &pixels, bus);
        }
    }

    fn image_pixels(&mut self, p: &Paint, x: i32, y: i32, pixels: &[Color], bus: &mut dyn BusMemory) {
        let area = Rect::at((x, y), (pixels.len() as i32, 1)).and(p.clip);
        if area.is_empty() {
            return;
        }
        self.settle(&[], Some(p.to.range_or_all(self.vram_size(), area)));
        let pixels: Vec<_> = pixels.iter().copied().map(Some).collect();
        self.draw_row(p, x, y, &pixels, bus);
    }

    fn upload_method(&mut self, subc: u32, method: u32, data: u32, bus: &mut dyn BusMemory) -> bool {
        match method {
            0x308 => self.start_image(subc),
            0x400.. => {
                self.state(subc).data.push(data);
                self.draw_upload(subc, false, bus);
            }
            _ => {}
        }
        true
    }

    fn draw_upload(&mut self, subc: u32, partial: bool, bus: &mut dyn BusMemory) {
        let size = wh(self.arg(subc, 0x308));
        let format = self.object_word(subc, 1) >> 8 & 0x3f;
        while let Some((row, column, pixels)) = self.image_row(subc, size, format, partial) {
            let mut p = self.paint(subc);
            p.op = OP_SRCCOPY;
            p.chroma = None;
            let at = xy(self.arg(subc, 0x304));
            let (across, down) = (wh(self.arg(subc, 0x30c)), wh(self.arg(subc, 0x310)));
            p.clip = p.clip.and(Rect::at((across.0, down.0), (across.1, down.1)));
            self.image_pixels(&p, at.0 + column, at.1 + row, &pixels, bus);
        }
    }

    fn indexed_method(&mut self, subc: u32, method: u32, data: u32, bus: &mut dyn BusMemory) -> bool {
        match method {
            0x3fc => self.start_image(subc),
            0x400.. => {
                self.state(subc).data.push(data);
                let (w, h) = wh(self.arg(subc, 0x3fc));
                let nibbles = self.arg(subc, 0x3ec) == 1;
                let bytes = if nibbles { (w + 1) / 2 } else { w };
                while let Some((row, _, raw)) = self.image_row(subc, (bytes, h), color::Y8, false) {
                    let format = self.object_word(subc, 1) >> 8 & 0x3f;
                    let size = Color::bytes(format) as usize;
                    let dma = self.dma_object((self.object_word(subc, 2) & 0xffff) << 4);
                    let mut table = vec![0; if nibbles { 16 } else { 256 } * size];
                    dma.read(self.vga.vram(), bus, self.arg(subc, 0x3f0), &mut table);
                    let index = |i: usize| match nibbles {
                        true => raw[i / 2].value >> (4 * (1 - i % 2)) & 0xf,
                        false => raw[i].value,
                    };
                    let pixels: Vec<_> = (0..w as usize)
                        .map(|i| Color { format, value: little_endian(&table[index(i) as usize * size..][..size]) })
                        .collect();
                    let mut p = self.paint(subc);
                    let at = xy(self.arg(subc, 0x3f4));
                    p.clip = p.clip.and(Rect::at(at, wh(self.arg(subc, 0x3f8))));
                    self.image_pixels(&p, at.0, at.1 + row, &pixels, bus);
                }
            }
            _ => {}
        }
        true
    }

    fn stretched_method(&mut self, subc: u32, method: u32, data: u32, bus: &mut dyn BusMemory) -> bool {
        match method {
            0x318 => self.start_image(subc),
            0x400.. => {
                self.state(subc).data.push(data);
                let size = wh(self.arg(subc, 0x304));
                let format = self.object_word(subc, 1) >> 8 & 0x3f;
                while let Some((row, _, source)) = self.image_row(subc, size, format, false) {
                    self.stretched_row(subc, row, &source, bus);
                }
            }
            _ => {}
        }
        true
    }

    fn stretched_row(&mut self, subc: u32, row: i32, source: &[Color], bus: &mut dyn BusMemory) {
        let w = source.len() as i64;
        let mut p = self.paint(subc);
        let clip = Rect::at(xy(self.arg(subc, 0x310)), wh(self.arg(subc, 0x314)));
        p.clip = p.clip.and(clip);
        // Steps are 12.20 fixed point, the point 12.4.
        let step = |g: &GeForce, at| g.arg(subc, at) as i32 as i64;
        let (dx, dy) = (step(self, 0x308), step(self, 0x30c));
        let (x0, y0) = xy(self.arg(subc, 0x318));
        let (x0, y0) = ((x0 as i64) << 16, (y0 as i64) << 16);
        let edge = |start: i64, step: i64, i: i64| ((start + step * i + (1 << 19) - 1) >> 20) as i32;
        let (l, r) = (edge(x0, dx, 0).max(p.clip.l), edge(x0, dx, w).min(p.clip.r));
        if dx <= 0 || dy <= 0 || l >= r {
            return;
        }
        let pixels: Vec<_> = (l..r)
            .map(|x| {
                let u = ((((x as i64) << 20) + (1 << 19) - x0) / dx).clamp(0, w - 1);
                source[u as usize]
            })
            .collect();
        for y in edge(y0, dy, row as i64).max(p.clip.t)..edge(y0, dy, row as i64 + 1).min(p.clip.b) {
            self.image_pixels(&p, l, y, &pixels, bus);
        }
    }

    fn scaled_image(&mut self, subc: u32, bus: &mut dyn BusMemory) {
        let a = |method| self.arg(subc, method);
        let mut p = self.paint(subc);
        let out = Rect::at(xy(a(0x310)), wh(a(0x314)));
        p.clip = p.clip.and(Rect::at(xy(a(0x308)), wh(a(0x30c)))).and(out);
        let r = p.clip;
        if r.is_empty() {
            return;
        }
        let (du, dv) = (a(0x318) as i32 as i64, a(0x31c) as i32 as i64);
        let (w, h) = wh(a(0x400));
        let (pitch, center, bilinear) = (a(0x404) & 0xffff, a(0x404) >> 16 & 0xff != 2, a(0x404) >> 24 == 1);
        let (offset, point) = (a(0x408), a(0x40c));
        let format = self.object_word(subc, 1) >> 8 & 0x3f;
        let bytes = Color::bytes(format);
        if w == 0 || h == 0 {
            return;
        }
        let dma = self.dma_object((self.object_word(subc, 2) & 0xffff) << 4);
        // Source coordinates as 12.20 fixed point, whole at the middle of a texel.
        // The point is where the first pixel's middle is, or its corner.
        let (u0, v0) = (((point & 0xffff) as i64) << 16, ((point >> 16) as i64) << 16);
        let at = |start: i64, step: i64, i: i32| start + step * i as i64 + if center { 0 } else { step / 2 - (1 << 19) };
        let read = if dma.vram {
            let base = dma.base() as usize % self.vram_size() + offset as usize;
            (base, (base + pitch as usize * h as usize).min(self.vram_size()))
        } else {
            (0, 0)
        };
        self.settle(if dma.vram { std::slice::from_ref(&read) } else { &[] }, Some(p.to.range_or_all(self.vram_size(), r)));
        let row_bytes = (w as u32 * bytes).next_multiple_of(4) as usize;
        let mut lines: [(i64, Vec<u32>); 2] = [(-1, Vec::new()), (-1, Vec::new())];
        let mut raw = vec![0; row_bytes];
        let mut pixels = Vec::with_capacity((r.r - r.l) as usize);
        let packed = !bilinear && !matches!(format, color::YUY2 | color::UYVY);
        for y in r.t..r.b {
            let v = at(v0, dv, y - out.t);
            let wanted = [v >> 20, (v >> 20) + 1].map(|l| l.clamp(0, h as i64 - 1));
            for (slot, line) in wanted.into_iter().enumerate().take(if bilinear { 2 } else { 1 }) {
                if lines[slot].0 == line {
                    continue;
                }
                if slot == 0 && lines[1].0 == line {
                    lines.swap(0, 1);
                    continue;
                }
                dma.read(self.vga.vram(), bus, offset.wrapping_add(line as u32 * pitch), &mut raw);
                lines[slot].0 = line;
                unpack_row(format, &raw, w as usize, packed, &mut lines[slot].1);
            }
            pixels.clear();
            for x in r.l..r.r {
                let u = at(u0, du, x - out.l);
                let color = if bilinear {
                    let column = |i: i64| i.clamp(0, w as i64 - 1) as usize;
                    let (a, b) = (column(u >> 20), column((u >> 20) + 1));
                    let (fx, fy) = ((u >> 12 & 0xff) as u32, (v >> 12 & 0xff) as u32);
                    let top = mix(lines[0].1[a], lines[0].1[b], fx);
                    let bottom = mix(lines[1].1[a], lines[1].1[b], fx);
                    Color { format: color::A8R8G8B8, value: mix(top, bottom, fy) }
                } else {
                    let value = lines[0].1[(u >> 20).clamp(0, w as i64 - 1) as usize];
                    Color { format: if packed { format } else { color::A8R8G8B8 }, value }
                };
                pixels.push(Some(color));
            }
            self.draw_row(&p, r.l, y, &pixels, bus);
        }
    }

    /// Does the memory-to-memory copy that the object on `subc` describes.
    pub(crate) fn copy_lines(&mut self, subc: u32, bus: &mut dyn BusMemory) {
        let a = |method| self.arg(subc, method);
        let word = self.object_word(subc, 2);
        let (from, to) = (self.dma_object((word & 0xffff) << 4), self.dma_object(word >> 16 << 4));
        let (mut src, mut dst) = (a(0x30c), a(0x310));
        let (src_pitch, dst_pitch) = (a(0x314), a(0x318));
        let (length, count) = (a(0x31c) as usize, a(0x320));
        let (step_in, step_out) = ((a(0x324) & 0xff).max(1) as usize, (a(0x324) >> 8 & 0xff).max(1) as usize);
        let all = self.vram_size();
        let place = |d: &DmaObject, off: u32, pitch: u32| {
            let start = d.base() as usize % all + off as usize;
            let rows = pitch as i32 as i64 * (count as i64 - 1).max(0);
            (d.vram && rows >= 0).then(|| (start, start + rows as usize + length)).filter(|r| r.1 <= all)
        };
        let ranges = (place(&from, src, src_pitch), place(&to, dst, dst_pitch));
        if let (Some(s), Some(d)) = ranges
            && (step_in, step_out) == (1, 1)
            && length > 0
            && count > 0
        {
            let copy = Copy2d { src: s.0, dst: d.0, src_pitch: src_pitch as usize, dst_pitch: dst_pitch as usize, width: length, rows: count as usize };
            if self.graph.engine_mut().copy(&copy) {
                self.graph.blits += 1;
                return;
            }
        }
        let read = if from.vram { Some(ranges.0.unwrap_or((0, all))) } else { None };
        let write = if to.vram { Some(ranges.1.unwrap_or((0, all))) } else { None };
        self.settle(read.as_slice(), write);
        let mut line = vec![0; length];
        for _ in 0..count {
            if (step_in, step_out) == (1, 1) {
                from.read(self.vga.vram(), bus, src, &mut line);
                to.write(self.vga.vram_mut(), bus, dst, &line);
            } else {
                for i in 0..length {
                    let mut byte = [0];
                    from.read(self.vga.vram(), bus, src + (i * step_in) as u32, &mut byte);
                    to.write(self.vga.vram_mut(), bus, dst + (i * step_out) as u32, &byte);
                }
            }
            src = src.wrapping_add(src_pitch);
            dst = dst.wrapping_add(dst_pitch);
        }
    }
}

/// The format of mono bitmaps that begin with bit 7 of each byte rather than bit 0.
const MONO_CGA6: u32 = 1;

struct Mono {
    clip: Rect,
    size_in: (i32, i32),
    size_out: (i32, i32),
    at: (i32, i32),
    colors: [Option<Color>; 2],
}

fn little_endian(b: &[u8]) -> u32 {
    b.iter().rev().fold(0, |v, &b| v << 8 | b as u32)
}

/// Compares two pixels of `s` without the bits that are no color.
fn same_color(s: &Surface, a: u32, b: u32) -> bool {
    let mask = match s.bytes() {
        1 => 0xff,
        2 if s.depth_555() => 0x7fff,
        2 => 0xffff,
        _ => 0xff_ffff,
    };
    (a ^ b) & mask == 0
}

fn mix(a: u32, b: u32, by: u32) -> u32 {
    if a == b { a } else { per_channel(|i| ((a >> i & 0xff) * (256 - by) + (b >> i & 0xff) * by + 128) >> 8) }
}

/// A row of `w` source pixels, as they are if `packed` and as ARGB otherwise.
fn unpack_row(format: u32, raw: &[u8], w: usize, packed: bool, out: &mut Vec<u32>) {
    out.clear();
    if matches!(format, color::YUY2 | color::UYVY) {
        let luma = if format == color::YUY2 { 0 } else { 1 };
        out.extend((0..w).map(|i| {
            let pair = &raw[i / 2 * 4..][..4];
            let (y, u, v) = (pair[luma + i % 2 * 2], pair[1 - luma], pair[3 - luma]);
            yuv_to_rgb(y, u, v)
        }));
        return;
    }
    let bytes = Color::bytes(format) as usize;
    let pixels = raw.chunks_exact(bytes).take(w).map(|b| Color { format, value: little_endian(b) });
    if packed { out.extend(pixels.map(|c| c.value)) } else { out.extend(pixels.map(Color::argb)) }
}

/// ITU-R BT.601 with video levels.
pub(crate) fn yuv_to_rgb(y: u8, u: u8, v: u8) -> u32 {
    let (y, u, v) = (298 * (y as i32 - 16), u as i32 - 128, v as i32 - 128);
    let c = |x: i32| ((x + 128) >> 8).clamp(0, 255) as u32;
    0xff00_0000 | c(y + 409 * v) << 16 | c(y - 100 * u - 208 * v) << 8 | c(y + 516 * u)
}
