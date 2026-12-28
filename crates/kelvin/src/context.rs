//! The state of one channel's Kelvin object, and how methods change it.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use snapshot::Snap;

use crate::Flip;
use crate::methods::*;
use crate::vertex::{arrays, inline_words};

/// Groups of state for the renderers to know what changed between draws.
pub(crate) mod dirty {
    pub const SURFACE: u32 = 1 << 0;
    /// Fragment processing up to the fragment's color.
    pub const PIXEL: u32 = 1 << 1;
    /// Culling, window clips, depth, stencil and blending.
    pub const RASTER: u32 = 1 << 2;
    /// How vertices are processed, except constants, lights and programs.
    pub const VERTEX: u32 = 1 << 3;
    pub const CONSTANTS: u32 = 1 << 4;
    pub const LIGHTS: u32 = 1 << 5;
    pub const PROGRAM: u32 = 1 << 6;
    pub const ARRAYS: u32 = 1 << 7;
    /// The attribute values that vertices without an array take.
    pub const ATTRS: u32 = 1 << 8;
    /// The first of four, one per unit.
    pub const TEXTURE: u32 = 1 << 9;
    pub const ALL: u32 = !0;
}

/// Rows of the vertex constants where the fixed function has its state.
pub(crate) mod xfctx {
    pub const COMPOSITE: usize = 0x00;
    pub const PROJECTION: usize = 0x04;
    /// Followed by the inverse; the next matrix is 8 rows on.
    pub const MODEL_VIEW: usize = 0x08;
    pub const INVERSE_MODEL_VIEW: usize = 0x0c;
    pub const EYE_POSITION: usize = 0x38;
    pub const FOG_PLANE: usize = 0x39;
    pub const VIEWPORT_SCALE: usize = 0x3a;
    pub const VIEWPORT_OFFSET: usize = 0x3b;
    /// Followed by the texture matrix; the next unit is 8 rows on.
    pub const TEXGEN_PLANE: usize = 0x40;
    pub const TEXTURE_MATRIX: usize = 0x44;
}

/// Rows of vertex constants.
pub const CONSTANTS: usize = 192;
pub(crate) const PROGRAM_SLOTS: usize = 136;
pub(crate) const ATTRIBUTES: usize = 16;

/// Vertex attribute numbers.
pub(crate) mod attr {
    pub const POSITION: usize = 0;
    pub const WEIGHT: usize = 1;
    pub const NORMAL: usize = 2;
    pub const DIFFUSE: usize = 3;
    pub const SPECULAR: usize = 4;
    pub const FOG: usize = 5;
    pub const BACK_DIFFUSE: usize = 7;
    pub const BACK_SPECULAR: usize = 8;
    pub const TEXTURE: usize = 9;
}

/// The most words a guest can queue between BEGIN and END.
const ASSEMBLY_LIMIT: usize = 1 << 24;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Snap)]
pub(crate) enum Source {
    #[default]
    None,
    /// DRAW_ARRAYS: `runs` has first vertex and count.
    Arrays,
    /// `words` has one vertex number each.
    Elements,
    /// `words` has whole vertices laid out by the array formats.
    Inline,
    /// `words` has four floats for each attribute in `touched`.
    Immediate,
}

/// The primitive between BEGIN and END.
#[derive(Default, Snap)]
pub(crate) struct Assembly {
    /// Zero outside of BEGIN and END.
    pub prim: u32,
    pub source: Source,
    pub runs: Vec<(u32, u32)>,
    pub words: Vec<u32>,
    /// Which of the inline vertices are copies made by IDX_UNK1828.
    pub copies: Vec<u32>,
    pub touched: u32,
}

impl Assembly {
    fn begin(&mut self, prim: u32) {
        self.prim = prim;
        self.clear();
    }

    pub fn clear(&mut self) {
        self.source = Source::None;
        self.runs.clear();
        self.words.clear();
        self.copies.clear();
        self.touched = 0;
    }

    /// Vertices in the primitive. `inline_words` is the size of an inline one.
    pub fn count(&self, inline_words: usize) -> usize {
        match self.source {
            Source::None => 0,
            Source::Arrays => self.runs.iter().map(|r| r.1 as usize).sum(),
            Source::Elements => self.words.len(),
            Source::Inline => self.words.len().checked_div(inline_words).unwrap_or(0),
            Source::Immediate => self.words.len() / (4 * self.touched.count_ones().max(1) as usize),
        }
    }

    fn arrays(&mut self, start: u32, count: u32) {
        if self.source == Source::Elements {
            if self.words.len() < ASSEMBLY_LIMIT {
                self.words.extend(start..start + count);
            }
            return;
        }
        self.source = Source::Arrays;
        if let Some(last) = self.runs.last_mut()
            && last.0 + last.1 == start
        {
            last.1 += count;
        } else if self.runs.len() < ASSEMBLY_LIMIT {
            self.runs.push((start, count));
        }
    }

    fn elements(&mut self, elements: impl Iterator<Item = u32>) {
        if self.source == Source::Arrays {
            for (start, count) in std::mem::take(&mut self.runs) {
                self.words.extend(start..start + count);
            }
        }
        self.source = Source::Elements;
        if self.words.len() < ASSEMBLY_LIMIT {
            self.words.extend(elements);
        }
    }

    fn inline(&mut self, words: &[u32]) {
        self.source = Source::Inline;
        if self.words.len() < ASSEMBLY_LIMIT {
            self.words.extend_from_slice(words);
        }
    }

    /// Makes room for an attribute that earlier vertices of this primitive
    /// took from the current value.
    fn touch(&mut self, attr: usize, value: [u32; 4]) {
        let old = self.touched;
        self.touched |= 1 << attr;
        if self.words.is_empty() || old == 0 {
            return;
        }
        let stride = 4 * old.count_ones() as usize;
        let at = 4 * (old & ((1 << attr) - 1)).count_ones() as usize;
        let mut words = Vec::with_capacity(self.words.len() / stride * (stride + 4));
        for vertex in self.words.chunks_exact(stride) {
            words.extend_from_slice(&vertex[..at]);
            words.extend_from_slice(&value);
            words.extend_from_slice(&vertex[at..]);
        }
        self.words = words;
    }
}

/// Bits for renderers, set by methods and cleared by the draw that used them.
pub(crate) struct Dirty(pub u32);

impl Default for Dirty {
    fn default() -> Self {
        Dirty(dirty::ALL)
    }
}

/// Tells contexts apart, so that a renderer notices a switch.
pub(crate) struct Id(pub u64);

impl Default for Id {
    fn default() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Id(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

/// Saves nothing. A loaded context is new to the renderers.
macro_rules! renew_on_load {
    ($($type:ty),*) => { $(impl Snap for $type {
        const SCHEMA: u64 = 0;
        fn save(&self, _: &mut snapshot::Writer) {}
        fn load(&mut self, _: &mut snapshot::Reader<'_>) -> snapshot::Result<()> {
            *self = Self::default();
            Ok(())
        }
    })* };
}

renew_on_load!(Dirty, Id);

/// All drawing state, as PGRAPH keeps it in a channel's context.
#[derive(Snap)]
pub struct Context {
    /// The last data of each method, by method number divided by 4.
    pub(crate) regs: Vec<u32>,
    pub flip: Flip,
    pub(crate) attrs: [[u32; 4]; ATTRIBUTES],
    pub(crate) constants: Vec<[u32; 4]>,
    pub(crate) program: Vec<[u32; 4]>,
    /// Where the next words of TRANSFORM_PROGRAM and _CONSTANT go, in rows.
    program_load: u32,
    constant_load: u32,
    pub(crate) assembly: Assembly,
    pub(crate) dirty: Dirty,
    pub(crate) id: Id,
}

impl Default for Context {
    fn default() -> Self {
        let one = 1f32.to_bits();
        let mut attrs = [[0, 0, 0, one]; ATTRIBUTES];
        attrs[attr::DIFFUSE] = [one; 4];
        attrs[attr::BACK_DIFFUSE] = [one; 4];
        let mut regs = vec![0; METHODS];
        // Every sample may be written until a driver says otherwise.
        regs[(SET_ANTI_ALIASING_CONTROL / 4) as usize] = 0xffff_0000;
        regs[(SET_POINT_SIZE / 4) as usize] = 8;
        regs[(SET_LINE_WIDTH / 4) as usize] = 8;
        Context {
            regs,
            flip: Flip::default(),
            attrs,
            constants: vec![[0; 4]; CONSTANTS],
            program: vec![[0; 4]; PROGRAM_SLOTS],
            program_load: 0,
            constant_load: 0,
            assembly: Assembly::default(),
            dirty: Dirty::default(),
            id: Id::default(),
        }
    }
}

/// What a method does.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Op {
    /// Only state, in these dirty groups.
    State(u32),
    /// A word of a vertex constant: row and column.
    Constant(u8, u8),
    WindowClip(u8),
    ConstantUpload(u8),
    ProgramUpload(u8),
    ConstantLoad,
    ProgramLoad,
    /// One float of an attribute: number, column and how many the method sets.
    Float(u8, u8, u8),
    /// Two shorts for an attribute, all it has.
    Short2(u8),
    /// Two shorts, the first or second pair.
    Short4(u8, u8),
    Normal3s(u8),
    Bytes4(u8),
    FogCoord,
    Weight1,
    BeginEnd,
    Element16,
    Element32,
    DrawArrays,
    InlineArray,
    /// Repeats a vertex.
    Repeat,
    /// Acts at once, in the engine.
    Action,
}

fn op_of(method: u32) -> Op {
    use Op::*;
    use dirty as d;
    let col = |base: u32| ((method - base) / 4 % 4) as u8;
    let row = |base: u32, at: usize| (at as u32 + (method - base) / 16) as u8;
    let float = |attr: usize, base: u32, n: u8| Float(attr as u8, ((method - base) / 4) as u8, n);
    match method {
        NO_OPERATION | NOTIFY | WAIT_FOR_IDLE | FLIP_INCREMENT_WRITE | FLIP_STALL => Action,
        SET_FLIP_READ | SET_FLIP_WRITE | SET_FLIP_MODULO => Action,
        CLEAR_REPORT_VALUE | GET_REPORT | BACK_END_WRITE_SEMAPHORE_RELEASE | CLEAR_SURFACE => Action,
        LAUNCH_TRANSFORM_PROGRAM => Action,
        SET_CONTEXT_DMA_A | SET_CONTEXT_DMA_B => State(d::TEXTURE * 15),
        SET_CONTEXT_DMA_COLOR | SET_CONTEXT_DMA_ZETA => State(d::SURFACE),
        SET_CONTEXT_DMA_VERTEX_A | SET_CONTEXT_DMA_VERTEX_B => State(d::ARRAYS),
        0x0200..=0x0217 => State(d::SURFACE | d::RASTER | d::VERTEX | d::PIXEL),
        SET_CONTROL0 => State(d::PIXEL | d::RASTER | d::VERTEX),
        SET_FOG_ENABLE | SET_FOG_MODE => State(d::PIXEL | d::VERTEX),
        SET_WINDOW_CLIP_HORIZONTAL..0x02e0 => WindowClip(((method - SET_WINDOW_CLIP_HORIZONTAL) / 4) as u8),
        SET_WINDOW_CLIP_VERTICAL..0x0300 => WindowClip(((method - SET_WINDOW_CLIP_VERTICAL) / 4) as u8),
        SET_WINDOW_CLIP_TYPE => State(d::RASTER),
        0x0260..=0x028f | SET_FOG_COLOR => State(d::PIXEL),
        SET_LIGHT_CONTROL | SET_COLOR_MATERIAL | SET_FOG_GEN_MODE => State(d::VERTEX),
        SET_ALPHA_TEST_ENABLE | SET_ALPHA_FUNC | SET_ALPHA_REF => State(d::PIXEL),
        SET_LIGHTING_ENABLE | SET_POINT_PARAMS_ENABLE | SET_SKIN_MODE | SET_NORMALIZATION_ENABLE => State(d::VERTEX),
        SET_POINT_SMOOTH_ENABLE | SET_SHADE_MODE | SET_FLAT_SHADE_OP => State(d::PIXEL | d::VERTEX | d::RASTER),
        SET_CLIP_MIN | SET_CLIP_MAX => State(d::PIXEL | d::RASTER | d::VERTEX),
        SET_SPECULAR_ENABLE | SET_LIGHT_ENABLE_MASK | SET_POINT_SIZE => State(d::VERTEX),
        SET_TEXGEN_S..=0x042f | SET_TEXGEN_VIEW_MODEL => State(d::VERTEX),
        SET_MATERIAL_EMISSION..=SET_MATERIAL_ALPHA => State(d::LIGHTS),
        0x0300..=0x03a3 => State(d::RASTER),
        SET_PROJECTION_MATRIX..0x0480 => Constant(row(SET_PROJECTION_MATRIX, xfctx::PROJECTION), col(SET_PROJECTION_MATRIX)),
        SET_MODEL_VIEW_MATRIX..0x0580 => {
            let n = (method - SET_MODEL_VIEW_MATRIX) / 4;
            Constant((xfctx::MODEL_VIEW as u32 + n / 16 * 8 + n % 16 / 4) as u8, (n % 4) as u8)
        }
        SET_INVERSE_MODEL_VIEW_MATRIX..0x0680 => {
            let n = (method - SET_INVERSE_MODEL_VIEW_MATRIX) / 4;
            Constant((xfctx::INVERSE_MODEL_VIEW as u32 + n / 16 * 8 + n % 16 / 4) as u8, (n % 4) as u8)
        }
        SET_COMPOSITE_MATRIX..0x06c0 => Constant(row(SET_COMPOSITE_MATRIX, xfctx::COMPOSITE), col(SET_COMPOSITE_MATRIX)),
        SET_TEXTURE_MATRIX..0x07c0 => {
            let n = (method - SET_TEXTURE_MATRIX) / 4;
            Constant((xfctx::TEXTURE_MATRIX as u32 + n / 16 * 8 + n % 16 / 4) as u8, (n % 4) as u8)
        }
        SET_TEXGEN_PLANE..0x0940 => {
            let n = (method - SET_TEXGEN_PLANE) / 4;
            Constant((xfctx::TEXGEN_PLANE as u32 + n / 16 * 8 + n % 16 / 4) as u8, (n % 4) as u8)
        }
        SET_FOG_PARAMS..0x09cc => State(d::PIXEL),
        SET_FOG_PLANE..0x09e0 => Constant(xfctx::FOG_PLANE as u8, col(SET_FOG_PLANE)),
        SET_SPECULAR_PARAMS..0x09f8 => State(d::LIGHTS),
        SET_SCENE_AMBIENT_COLOR..0x0a1c => State(d::LIGHTS),
        SET_VIEWPORT_OFFSET..0x0a30 => Constant(xfctx::VIEWPORT_OFFSET as u8, col(SET_VIEWPORT_OFFSET)),
        SET_POINT_PARAMS..0x0a50 => State(d::LIGHTS),
        SET_EYE_POSITION..0x0a60 => Constant(xfctx::EYE_POSITION as u8, col(SET_EYE_POSITION)),
        SET_COMBINER_FACTOR0..0x0af0 => State(d::PIXEL),
        SET_VIEWPORT_SCALE..0x0b00 => Constant(xfctx::VIEWPORT_SCALE as u8, col(SET_VIEWPORT_SCALE)),
        SET_TRANSFORM_PROGRAM..0x0b80 => ProgramUpload(col(SET_TRANSFORM_PROGRAM)),
        SET_TRANSFORM_CONSTANT..0x0c00 => ConstantUpload(col(SET_TRANSFORM_CONSTANT)),
        SET_BACK_LIGHT..0x0e00 | SET_LIGHT..0x1400 => State(d::LIGHTS),

        SET_STIPPLE_ENABLE..0x1500 => State(d::RASTER),
        SET_VERTEX3F..0x150c => float(attr::POSITION, SET_VERTEX3F, 3),
        SET_VERTEX4F..0x1528 => float(attr::POSITION, SET_VERTEX4F, 4),
        SET_VERTEX4S..0x1530 => Short4(attr::POSITION as u8, col(SET_VERTEX4S)),
        SET_NORMAL3F..0x153c => float(attr::NORMAL, SET_NORMAL3F, 3),
        SET_NORMAL3S..0x1548 => Normal3s(col(SET_NORMAL3S)),
        SET_DIFFUSE_COLOR4F..0x1560 => float(attr::DIFFUSE, SET_DIFFUSE_COLOR4F, 4),
        SET_DIFFUSE_COLOR3F..0x156c => float(attr::DIFFUSE, SET_DIFFUSE_COLOR3F, 3),
        SET_DIFFUSE_COLOR4UB => Bytes4(attr::DIFFUSE as u8),
        SET_SPECULAR_COLOR4F..0x1580 => float(attr::SPECULAR, SET_SPECULAR_COLOR4F, 4),
        SET_SPECULAR_COLOR3F..0x158c => float(attr::SPECULAR, SET_SPECULAR_COLOR3F, 3),
        SET_SPECULAR_COLOR4UB => Bytes4(attr::SPECULAR as u8),
        SET_TEXCOORD0_2F..0x1598 => float(attr::TEXTURE, SET_TEXCOORD0_2F, 2),
        SET_TEXCOORD0_2S => Short2(attr::TEXTURE as u8),
        SET_TEXCOORD0_4F..0x15b0 => float(attr::TEXTURE, SET_TEXCOORD0_4F, 4),
        SET_TEXCOORD0_4S..0x15b8 => Short4(attr::TEXTURE as u8, ((method - SET_TEXCOORD0_4S) / 4) as u8),
        SET_TEXCOORD1_2F..0x15c0 => float(attr::TEXTURE + 1, SET_TEXCOORD1_2F, 2),
        SET_TEXCOORD1_2S => Short2(attr::TEXTURE as u8 + 1),
        SET_TEXCOORD1_4F..0x15d8 => float(attr::TEXTURE + 1, SET_TEXCOORD1_4F, 4),
        SET_TEXCOORD1_4S..0x15e0 => Short4(attr::TEXTURE as u8 + 1, ((method - SET_TEXCOORD1_4S) / 4) as u8),
        SET_TEXCOORD2_2F..0x15e8 => float(attr::TEXTURE + 2, SET_TEXCOORD2_2F, 2),
        SET_TEXCOORD2_2S => Short2(attr::TEXTURE as u8 + 2),
        SET_TEXCOORD2_4F..0x1600 => float(attr::TEXTURE + 2, SET_TEXCOORD2_4F, 4),
        SET_TEXCOORD2_4S..0x1608 => Short4(attr::TEXTURE as u8 + 2, ((method - SET_TEXCOORD2_4S) / 4) as u8),
        SET_TEXCOORD3_2F..0x1610 => float(attr::TEXTURE + 3, SET_TEXCOORD3_2F, 2),
        SET_TEXCOORD3_2S => Short2(attr::TEXTURE as u8 + 3),
        SET_TEXCOORD3_4F..0x1630 => float(attr::TEXTURE + 3, SET_TEXCOORD3_4F, 4),
        SET_TEXCOORD3_4S..0x1638 => Short4(attr::TEXTURE as u8 + 3, ((method - SET_TEXCOORD3_4S) / 4) as u8),
        SET_FOG_COORD => FogCoord,
        SET_WEIGHT1F => Weight1,
        SET_WEIGHT2F..0x16a8 => float(attr::WEIGHT, SET_WEIGHT2F, 2),
        SET_WEIGHT3F..0x16bc => float(attr::WEIGHT, SET_WEIGHT3F, 3),
        SET_WEIGHT4F..0x16d0 => float(attr::WEIGHT, SET_WEIGHT4F, 4),
        SET_VERTEX_DATA2F..0x1900 => {
            let n = (method - SET_VERTEX_DATA2F) / 4;
            Float((n / 2) as u8, (n % 2) as u8, 2)
        }
        SET_VERTEX_DATA2S..0x1940 => Short2(((method - SET_VERTEX_DATA2S) / 4) as u8),
        SET_VERTEX_DATA4UB..0x1980 => Bytes4(((method - SET_VERTEX_DATA4UB) / 4) as u8),
        SET_VERTEX_DATA4S..0x1a00 => {
            let n = (method - SET_VERTEX_DATA4S) / 4;
            Short4((n / 2) as u8, (n % 2) as u8)
        }
        SET_VERTEX_DATA4F..0x1b00 => {
            let n = (method - SET_VERTEX_DATA4F) / 4;
            Float((n / 4) as u8, (n % 4) as u8, 4)
        }

        SET_VERTEX_DATA_ARRAY_OFFSET..0x17a0 => State(d::ARRAYS),
        SET_BACK_SCENE_AMBIENT_COLOR..SET_LOGIC_OP_ENABLE => State(d::LIGHTS),
        SET_LOGIC_OP_ENABLE | SET_LOGIC_OP => State(d::RASTER),
        SET_TWO_SIDED_LIGHT_EN => State(d::VERTEX | d::PIXEL),
        SET_ZPASS_PIXEL_COUNT_ENABLE => State(d::RASTER),
        SET_SHADER_CLIP_PLANE_MODE | 0x181c..=0x1827 | SET_EYE_DIRECTION..0x17ec => State(d::PIXEL),
        SET_BEGIN_END => BeginEnd,
        ARRAY_ELEMENT16 => Element16,
        ARRAY_ELEMENT32 => Element32,
        DRAW_ARRAYS => DrawArrays,
        INLINE_ARRAY => InlineArray,
        IDX_UNK1828 => Repeat,
        SET_TEXTURE_OFFSET..0x1c00 => State(d::TEXTURE << ((method - SET_TEXTURE_OFFSET) / 64) | d::PIXEL),
        SET_ZMIN_MAX_CONTROL => State(d::PIXEL | d::RASTER),
        SET_ANTI_ALIASING_CONTROL => State(d::RASTER),
        0x1e20..=0x1e7b => State(d::PIXEL | d::VERTEX | d::LIGHTS | (d::TEXTURE * 15)),
        SET_TRANSFORM_EXECUTION_MODE => State(d::VERTEX | d::PROGRAM),
        SET_TRANSFORM_PROGRAM_START => State(d::PROGRAM),
        SET_TRANSFORM_PROGRAM_LOAD => ProgramLoad,
        SET_TRANSFORM_CONSTANT_LOAD => ConstantLoad,
        _ => State(0),
    }
}

pub(crate) fn op(method: u32) -> Op {
    static TABLE: OnceLock<Vec<Op>> = OnceLock::new();
    TABLE.get_or_init(|| (0..METHODS as u32).map(|m| op_of(m * 4)).collect())[(method as usize / 4) % METHODS]
}

/// Whether a method takes this value. The chip keeps the last one in place of
/// numbers it does not know.
fn accepts(method: u32, v: u32) -> bool {
    match method {
        SET_ALPHA_FUNC | SET_DEPTH_FUNC | SET_STENCIL_FUNC => matches!(v, 0x200..=0x207),
        SET_BLEND_FUNC_SFACTOR | SET_BLEND_FUNC_DFACTOR => matches!(v, 0 | 1 | 0x300..=0x308 | 0x8001..=0x8004),
        SET_BLEND_EQUATION => matches!(v, 0x8006..=0x8008 | 0x800a | 0x800b | 0xf005 | 0xf006),
        SET_STENCIL_OP_FAIL | SET_STENCIL_OP_ZFAIL | SET_STENCIL_OP_ZPASS => matches!(v, 0 | 0x1e00..=0x1e03 | 0x150a | 0x8507 | 0x8508),
        SET_LOGIC_OP => matches!(v, 0x1500..=0x150f),
        SET_SHADE_MODE => matches!(v, 0x1d00 | 0x1d01),
        SET_FRONT_POLYGON_MODE | SET_BACK_POLYGON_MODE => matches!(v, 0x1b00..=0x1b02),
        SET_CULL_FACE => matches!(v, 0x404 | 0x405 | 0x408),
        SET_FRONT_FACE => matches!(v, 0x900 | 0x901),
        SET_POINT_SIZE | SET_LINE_WIDTH => v < 0x200,
        _ => true,
    }
}

/// What a method leaves for the engine to do.
pub(crate) enum Then {
    Nothing,
    /// END was reached, or a change of vertex source: draw the assembly.
    Draw,
    Act,
}

fn short(v: u32) -> f32 {
    v as u16 as i16 as f32
}

impl Context {
    pub fn reg(&self, method: u32) -> u32 {
        self.regs[method as usize / 4]
    }

    /// Word `column` of row `row` of the vertex constants.
    pub fn constant(&self, row: usize, column: usize) -> u32 {
        self.constants.get(row).map_or(0, |c| c[column])
    }

    pub(crate) fn regf(&self, method: u32) -> f32 {
        f32::from_bits(self.reg(method))
    }

    pub(crate) fn flag(&self, method: u32) -> bool {
        self.reg(method) & 1 != 0
    }

    pub(crate) fn reg3(&self, method: u32) -> [f32; 3] {
        std::array::from_fn(|i| self.regf(method + 4 * i as u32))
    }

    /// Applies one method. The engine handles actions, and draws.
    #[inline]
    pub(crate) fn apply(&mut self, method: u32, data: u32) -> Then {
        let at = (method as usize / 4) % METHODS;
        match op(method) {
            Op::State(groups) => {
                if self.regs[at] != data && accepts(method, data) && (method != SET_POINT_SIZE || self.assembly.prim == 0) {
                    self.regs[at] = data;
                    self.dirty.0 |= groups;
                }
            }
            Op::Constant(row, col) => self.set_constant(row as usize, col as usize, data),
            Op::ConstantUpload(col) => {
                self.set_constant(self.constant_load as usize, col as usize, data);
                if col == 3 {
                    self.constant_load = (self.constant_load + 1) % CONSTANTS as u32;
                }
            }
            Op::ProgramUpload(col) => {
                let slot = &mut self.program[self.program_load as usize][col as usize];
                if *slot != data {
                    *slot = data;
                    self.dirty.0 |= dirty::PROGRAM;
                }
                if col == 3 {
                    self.program_load = (self.program_load + 1) % PROGRAM_SLOTS as u32;
                }
            }
            Op::ConstantLoad => self.constant_load = data % CONSTANTS as u32,
            Op::ProgramLoad => self.program_load = data % PROGRAM_SLOTS as u32,
            Op::WindowClip(first) => {
                // Hardware fills the later rectangles too.
                for i in 0..8 - first as usize {
                    self.regs[at + i] = data;
                }
                self.dirty.0 |= dirty::RASTER;
            }
            Op::Float(attr, col, n) => {
                let mut v = self.attrs[attr as usize];
                v[col as usize] = data;
                if n < 4 {
                    v[3] = 1f32.to_bits();
                }
                if n < 3 {
                    v[2] = 0;
                }
                self.set_attr(attr as usize, v, col + 1 == n);
            }
            Op::Short2(attr) => self.set_attr(attr as usize, [short(data), short(data >> 16), 0.0, 1.0].map(f32::to_bits), true),
            Op::Short4(attr, pair) => {
                let mut v = self.attrs[attr as usize];
                v[pair as usize * 2] = short(data).to_bits();
                v[pair as usize * 2 + 1] = short(data >> 16).to_bits();
                self.set_attr(attr as usize, v, pair == 1);
            }
            Op::Normal3s(pair) => {
                let mut v = self.attrs[attr::NORMAL];
                let norm = |s: u32| (short(s) / 32767.0).max(-1.0).to_bits();
                v[pair as usize * 2] = norm(data);
                if pair == 0 {
                    v[1] = norm(data >> 16);
                }
                v[3] = 1f32.to_bits();
                self.set_attr(attr::NORMAL, v, false);
            }
            Op::Bytes4(attr) => self.set_attr(attr as usize, data.to_le_bytes().map(|b| (b as f32 / 255.0).to_bits()), true),
            Op::FogCoord => self.set_attr(attr::FOG, [data; 4], false),
            Op::Weight1 => self.set_attr(attr::WEIGHT, [data, 0, 0, 1f32.to_bits()], false),
            Op::BeginEnd => {
                self.regs[at] = data;
                if data == 0 {
                    return if self.assembly.prim != 0 { Then::Draw } else { Then::Nothing };
                }
                self.assembly.begin(data);
            }
            Op::Element16 | Op::Element32 | Op::DrawArrays | Op::InlineArray => {
                return self.vertices(method, &[data]);
            }
            Op::Repeat => {
                if !self.repeat_inline(data) {
                    return Then::Act;
                }
            }
            Op::Action => {
                self.regs[at] = data;
                return Then::Act;
            }
        }
        Then::Nothing
    }

    /// Queues a run of words for one of the vertex methods. `Then::Draw` asks
    /// for the assembly to be drawn, and for the same call again.
    pub(crate) fn vertices(&mut self, method: u32, data: &[u32]) -> Then {
        let a = &mut self.assembly;
        if a.prim == 0 {
            return Then::Nothing;
        }
        let indexed = matches!(a.source, Source::Arrays | Source::Elements);
        let fits = match op(method) {
            Op::InlineArray => a.source == Source::Inline,
            _ => indexed,
        };
        if a.source != Source::None && !fits {
            return Then::Draw;
        }
        match op(method) {
            Op::Element16 => a.elements(data.iter().flat_map(|w| [w & 0xffff, w >> 16])),
            Op::Element32 => a.elements(data.iter().copied()),
            Op::DrawArrays => data.iter().for_each(|w| a.arrays(w & 0xff_ffff, (w >> 24) + 1)),
            _ => a.inline(data),
        }
        Then::Nothing
    }

    /// Appends an earlier inline vertex again: the last one sent for `back` 0,
    /// the one before it for 1. False if there is none.
    ///
    /// NVIDIA's drivers for Windows XP do this with IDX_UNK1828 where triangles
    /// share corners. Their OpenGL sends a strip as `v0 v1 v2, 0 1 v3, 1 0 v4`,
    /// so copies don't count. Nothing is known of vertices from arrays.
    fn repeat_inline(&mut self, back: u32) -> bool {
        let words = inline_words(&arrays(self));
        let a = &mut self.assembly;
        let n = a.words.len();
        if a.source != Source::Inline || words == 0 || !n.is_multiple_of(words) {
            return false;
        }
        let mut copies = a.copies.iter().rev().peekable();
        let mut sent = (0..(n / words) as u32).rev().filter(|&v| copies.next_if(|&&c| c == v).is_none());
        let Some(vertex) = sent.nth(back as usize) else { return false };
        if n < ASSEMBLY_LIMIT {
            a.words.extend_from_within(vertex as usize * words..(vertex as usize + 1) * words);
            a.copies.push((n / words) as u32);
        }
        true
    }

    pub fn set_constant(&mut self, row: usize, col: usize, data: u32) {
        let at = &mut self.constants[row][col];
        if *at != data {
            *at = data;
            self.dirty.0 |= dirty::CONSTANTS;
        }
    }

    #[inline]
    fn set_attr(&mut self, attr: usize, value: [u32; 4], complete: bool) {
        let old = std::mem::replace(&mut self.attrs[attr], value);
        if self.assembly.prim == 0 {
            if old != value {
                self.dirty.0 |= dirty::ATTRS;
            }
            return;
        }
        let a = &mut self.assembly;
        if a.touched & 1 << attr == 0 {
            a.touch(attr, old);
            self.dirty.0 |= dirty::ATTRS;
        }
        if attr == attr::POSITION && complete && matches!(a.source, Source::None | Source::Immediate) {
            a.source = Source::Immediate;
            if a.words.len() < ASSEMBLY_LIMIT {
                let mut left = a.touched;
                while left != 0 {
                    a.words.extend_from_slice(&self.attrs[left.trailing_zeros() as usize]);
                    left &= left - 1;
                }
            }
        }
    }
}
