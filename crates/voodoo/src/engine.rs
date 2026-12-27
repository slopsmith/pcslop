//! The drawing side of the chip: its registers, memories and commands.
//!
//! Ported from MAME's `voodoo.cpp` and `voodoo_2.cpp`, by Aaron Giles
//! (BSD-3-Clause).

use std::sync::Arc;

use snapshot::{Error, Reader, Result, Snap, Writer};

use crate::blit::Blit;
use crate::cmdfifo::CmdFifo;
use crate::pool::Pool;
use crate::raster::{Counters, FB_SIZE, Fill, FrameBuffer, Gradient, Job, Raster, State, Triangle};
use crate::regs::*;
use crate::setup::Setup;
use crate::texture::{TEX_SIZE, TextureRam, Tmu};

/// Rows a thread takes at a time.
const BAND: i32 = 16;
/// Work below this many pixels is not worth waking other threads for.
const SHARED_AREA: u32 = 6000;
/// The most a batch holds before it is drawn.
const BATCH_AREA: u32 = 300_000;
const BATCH_JOBS: usize = 4096;

impl Snap for FrameBuffer {
    const SCHEMA: u64 = snapshot::fnv(b"voodoo frame buffer");
    fn save(&self, w: &mut Writer) {
        let bytes: Vec<u8> = self.row(0, FB_SIZE / 2).flat_map(u16::to_le_bytes).collect();
        w.blob(&bytes);
    }
    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        let b = r.blob()?;
        if b.len() != FB_SIZE {
            return Err(Error::new("bad Voodoo frame buffer size"));
        }
        for (i, v) in b.as_chunks::<2>().0.iter().enumerate() {
            self.set(i, u16::from_le_bytes([v[0], v[1]]));
        }
        Ok(())
    }
}

/// One texture unit's memory.
pub struct TextureMemory(pub Box<TextureRam>);

impl Default for TextureMemory {
    fn default() -> Self {
        TextureMemory(vec![0; TEX_SIZE].into_boxed_slice().try_into().unwrap())
    }
}

impl Snap for TextureMemory {
    const SCHEMA: u64 = snapshot::fnv(b"voodoo texture memory");
    fn save(&self, w: &mut Writer) {
        w.blob(&self.0[..]);
    }
    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        let b: &TextureRam = r.blob()?.try_into().map_err(|_| Error::new("bad Voodoo texture memory size"))?;
        self.0.copy_from_slice(b);
        Ok(())
    }
}

/// A `swapbufferCMD` that waits for its vertical blank.
#[derive(Snap, Default, Clone, Copy)]
struct Swap {
    interval: u32,
    keep: bool,
    /// The count of vertical blanks when the command came.
    since: u32,
}

/// Batches of triangles and what they were made with.
#[derive(Default)]
struct Batch {
    jobs: Vec<Job>,
    area: u32,
    /// The current state, while no register changed.
    state: Option<Arc<State>>,
    /// Texture memory the jobs read, in 64 KiB pages.
    pages: [u64; 2],
    pool: Pool,
}

/// What a guest can count: work the card did.
#[derive(Default, Clone, Copy, Debug)]
pub struct Totals {
    pub triangles: u64,
    pub pixels: u64,
    pub swaps: u64,
}

#[derive(Snap, Default)]
pub struct Engine {
    pub(crate) regs: Table<u32, 256>,
    /// Start, change per pixel and per row of 1/W in the pixel chip.
    pub(crate) w: [i64; 3],
    pub(crate) tmu: [Tmu; 2],
    pub(crate) fb: FrameBuffer,
    pub(crate) tex: [TextureMemory; 2],
    fog_blend: Table<u8, 64>,
    fog_delta: Table<u8, 64>,
    /// Which colour buffer is shown and which is drawn to.
    front: u32,
    back: u32,
    /// First pixel of each colour buffer and the depth buffer.
    buffers: [Option<u32>; 3],
    depth: Option<u32>,
    row_pixels: u32,
    pub(crate) setup: Setup,
    pub(crate) fifo: CmdFifo,
    pub(crate) blit: Blit,
    clut: Table<u32, 33>,
    swap: Option<Swap>,
    /// Vertical blanks so far, as the owner counts them.
    pub vblanks: u32,
    last_swap: u32,
    /// Swaps finished since the owner last looked.
    pub swapped: u32,
    /// Set by `userIntrCMD` until the owner takes it.
    pub user_interrupt: Option<u32>,
    /// The shown picture changed.
    #[snap(skip)]
    pub front_dirty: bool,
    #[snap(skip)]
    batch: Batch,
    #[snap(skip)]
    pub totals: Totals,
}

/// An array too long for the standard library's `Default`.
#[derive(Snap)]
pub(crate) struct Table<T: Snap, const N: usize>(pub [T; N]);

impl<T: Snap + Copy + Default, const N: usize> Default for Table<T, N> {
    fn default() -> Self {
        Table([T::default(); N])
    }
}

impl<T: Snap, const N: usize> std::ops::Index<usize> for Table<T, N> {
    type Output = T;
    fn index(&self, i: usize) -> &T {
        &self.0[i]
    }
}

impl<T: Snap, const N: usize> std::ops::IndexMut<usize> for Table<T, N> {
    fn index_mut(&mut self, i: usize) -> &mut T {
        &mut self.0[i]
    }
}

impl Engine {
    pub fn new() -> Engine {
        let mut e = Engine { back: 1, ..Default::default() };
        for (i, c) in e.clut.0.iter_mut().enumerate() {
            *c = ((i as u32 * 8) & 0xff) * 0x01_0101;
        }
        e.layout();
        e
    }

    /// Writes a register through the drawing pipeline. `chips` says which
    /// chips on the board take it.
    pub fn write(&mut self, chips: u32, reg: usize, v: u32) {
        let v = if width(reg) < 32 { bits(v, 0, width(reg)) } else { v };
        match reg {
            START_S..=START_W | DS_DX..=DW_DX | DS_DY..=DW_DY => {
                let n = (reg - START_S) % 8;
                let frac = if n == 2 { 2 } else { 14 };
                self.set_coord(chips, n, (reg - START_S) / 8, (v as i32 as i64) << frac);
            }
            FVERTEX_AX..=FDW_DY => {
                let plain = reg - (FVERTEX_AX - VERTEX_AX);
                match plain {
                    START_S..=START_W | DS_DX..=DW_DX | DS_DY..=DW_DY => {
                        self.set_coord(chips, (plain - START_S) % 8, (plain - START_S) / 8, float_to_i64(v, 32));
                    }
                    _ => {
                        let frac = if plain <= VERTEX_CY { 4 } else { 12 };
                        self.regs[plain] = float_to_i32(v, frac) as u32;
                    }
                }
            }
            TRIANGLE_CMD | FTRIANGLE_CMD => self.triangle(),
            NOP_CMD => {
                if bit(v, 0) {
                    self.flush();
                    self.regs.0[FBI_PIXELS_IN..=FBI_PIXELS_OUT].fill(0);
                }
                if bit(v, 1) {
                    self.regs[FBI_TRIANGLES_OUT] = 0;
                }
            }
            FASTFILL_CMD => self.fast_fill(),
            SWAPBUFFER_CMD => self.swap_command(v),
            USER_INTR_CMD => {
                self.flush();
                self.user_interrupt = Some(v & 0x3ff);
            }
            FOG_TABLE..CMDFIFO_BASE_ADDR => {
                let n = (reg - FOG_TABLE) * 2;
                let [d0, b0, d1, b1] = v.to_le_bytes();
                self.fog_delta.0[n..n + 2].copy_from_slice(&[d0, d1]);
                self.fog_blend.0[n..n + 2].copy_from_slice(&[b0, b1]);
                self.batch.state = None;
            }
            S_ARGB => {
                for (reg, lo) in [(S_ALPHA, 24), (S_RED, 16), (S_GREEN, 8), (S_BLUE, 0)] {
                    self.regs[reg] = (bits(v, lo, 8) as f32).to_bits();
                }
            }
            S_DRAW_TRI_CMD => self.setup_draw(),
            S_BEGIN_TRI_CMD => self.setup_begin(),
            BLT_SRC_BASE_ADDR..=BLT_DATA => self.blit_write(reg, v),
            TEXTURE_MODE..=TREX_INIT1 => self.each_tmu(chips, |t| t.write(reg, v)),
            NCC_TABLE..=NCC_TABLE_LAST => self.each_tmu(chips, |t| t.write_table(reg, v)),
            STATUS | FBI_PIXELS_IN..=FBI_PIXELS_OUT | FBI_SWAP_HISTORY | FBI_TRIANGLES_OUT => {}
            _ => {
                if chips & CHIP_FBI != 0 && self.regs[reg] != v {
                    self.regs[reg] = v;
                    if (FBZ_COLOR_PATH..=COLOR1).contains(&reg) {
                        self.batch.state = None;
                    }
                }
            }
        }
    }

    /// Writes a register that takes effect outside the pipeline, which must
    /// be idle.
    pub fn write_direct(&mut self, reg: usize, v: u32) {
        self.flush();
        self.regs[reg] = v;
        self.batch.state = None;
        match reg {
            FBI_INIT1 | FBI_INIT2 | FBI_INIT5 | FBI_INIT6 => self.layout(),
            _ => {}
        }
        self.front_dirty = true;
    }

    pub fn write_clut(&mut self, v: u32) {
        if let Some(c) = self.clut.0.get_mut(bits(v, 24, 8) as usize) {
            *c = v & 0xff_ffff;
            self.front_dirty = true;
        }
    }

    fn each_tmu(&mut self, chips: u32, mut f: impl FnMut(&mut Tmu) -> bool) {
        for (n, t) in self.tmu.iter_mut().enumerate() {
            if chips & CHIP_TMU0 << n != 0 && f(t) {
                self.batch.state = None;
            }
        }
    }

    /// Sets S, T or W (`axis`): its start, change per pixel or per row.
    pub(crate) fn set_coord(&mut self, chips: u32, axis: usize, part: usize, v: i64) {
        if axis == 2 && chips & CHIP_FBI != 0 {
            self.w[part] = v;
        }
        for (n, t) in self.tmu.iter_mut().enumerate() {
            if chips & CHIP_TMU0 << n != 0 {
                t.coords[part][axis] = v;
            }
        }
    }

    /// Where the buffers are in the frame buffer memory.
    fn layout(&mut self) {
        let pages = bits(self.regs[FBI_INIT2], 11, 9);
        let kind = if bit(self.regs[FBI_INIT2], 4) { 1 } else { bits(self.regs[FBI_INIT5], 9, 2) };
        let at = |n: u32| Some(n * pages * 0x1000 / 2);
        (self.buffers, self.depth) = match kind {
            1 => ([at(0), at(1), at(2)], None),
            2 => ([at(0), at(1), at(2)], at(3)),
            _ => ([at(0), at(1), None], at(2)),
        };
        if self.buffers[2].is_none() {
            self.front %= 2;
            self.back = (self.front + 1) % 2;
        }
        let init1 = self.regs[FBI_INIT1];
        let tiles = bits(self.regs[FBI_INIT6], 30, 1) | bits(init1, 4, 4) << 1 | bits(init1, 24, 1) << 5;
        self.row_pixels = tiles * 32;
        self.batch.state = None;
    }

    /// First pixel of the front (0), back (1) or depth buffer (2).
    pub(crate) fn buffer(&self, n: u32) -> Option<u32> {
        match n {
            0 => self.buffers[self.front as usize],
            1 => self.buffers[self.back as usize],
            2 => self.depth,
            _ => None,
        }
    }

    pub(crate) fn row_pixels(&self) -> i32 {
        self.row_pixels as i32
    }

    pub(crate) fn y_origin(&self) -> i32 {
        bits(self.regs[FBI_INIT3], 22, 10) as i32
    }

    /// The registers as the pixel pipeline takes them, drawing to `buffer`.
    pub(crate) fn state_for(&mut self, buffer: u32) -> Option<State> {
        let dest = self.buffer(buffer)? as i32;
        let r = &self.regs;
        let mut fbz_mode = r[FBZ_MODE];
        if bit(r[FBI_INIT2], 0) {
            fbz_mode &= !(1 << 19);
        }
        let clip = |reg: usize| [bits(r[reg], 16, 10) as i32, bits(r[reg], 0, 10) as i32];
        let ([left, right], [low, high]) = (clip(CLIP_LEFT_RIGHT), clip(CLIP_LOW_Y_HIGH_Y));
        let used = State::textured(r[FBZ_COLOR_PATH]) && !bit(r[FBI_INIT3], 6);
        let tex = |t: &mut Tmu| (used && t.enabled()).then(|| t.texture());
        let [t0, t1] = &mut self.tmu;
        Some(State {
            color_path: r[FBZ_COLOR_PATH],
            fog_mode: r[FOG_MODE],
            alpha_mode: r[ALPHA_MODE],
            fbz_mode,
            clip: [left, right, low, high],
            color0: r[COLOR0],
            color1: r[COLOR1],
            chroma_key: r[CHROMA_KEY],
            chroma_range: r[CHROMA_RANGE],
            fog_color: r[FOG_COLOR],
            za_color: r[ZA_COLOR],
            stipple: r[STIPPLE],
            fog_blend: self.fog_blend.0,
            fog_delta: self.fog_delta.0,
            tex: [tex(t0), tex(t1)],
            y_origin: bits(r[FBI_INIT3], 22, 10) as i32,
            row_pixels: self.row_pixels as i32,
            dest,
            depth: self.depth.map(|d| d as i32),
        })
    }

    fn state(&mut self) -> Option<Arc<State>> {
        if self.batch.state.is_none() {
            let state = self.state_for(bits(self.regs[FBZ_MODE], 14, 2))?;
            for (pages, tex) in self.batch.pages.iter_mut().zip(&state.tex) {
                *pages |= tex.as_ref().map_or(0, |t| t.pages());
            }
            self.batch.state = Some(Arc::new(state));
        }
        self.batch.state.clone()
    }

    fn queue(&mut self, job: Job) {
        if bits(self.regs[FBZ_MODE], 14, 2) == 0 {
            self.front_dirty = true;
        }
        self.batch.area += job.area();
        self.batch.jobs.push(job);
        if self.batch.area >= BATCH_AREA || self.batch.jobs.len() >= BATCH_JOBS {
            self.flush();
        }
    }

    fn fast_fill(&mut self) {
        if let Some(state) = self.state() {
            self.queue(Job::Fill(Fill { state }));
        }
    }

    pub(crate) fn triangle(&mut self) {
        let r = &self.regs;
        let xy = |n: usize| (r[VERTEX_AX + n * 2] as i16 as i32, r[VERTEX_AY + n * 2] as i16 as i32);
        let v = [xy(0), xy(1), xy(2)];
        if bit(r[FBZ_COLOR_PATH], 26) {
            self.move_to_centre(v[0]);
        }
        self.regs[FBI_TRIANGLES_OUT] = self.regs[FBI_TRIANGLES_OUT].wrapping_add(1) & 0xff_ffff;
        self.totals.triangles += 1;
        let Some(state) = self.state() else { return };
        let r = &self.regs;
        let c = |reg: usize| Gradient { start: sext(r[reg], 24), dx: sext(r[reg + 8], 24), dy: sext(r[reg + 16], 24) };
        let t = Triangle {
            v,
            argb: [c(START_R), c(START_G), c(START_B), c(START_A)],
            z: Gradient { start: r[START_Z] as i32, dx: r[DZ_DX] as i32, dy: r[DZ_DY] as i32 },
            w: Gradient { start: self.w[0], dx: self.w[1], dy: self.w[2] },
            tex: [self.tmu[0].coords(), self.tmu[1].coords()],
            state,
        };
        self.queue(Job::Triangle(t));
    }

    /// Moves the start values from vertex A to the centre of its pixel.
    fn move_to_centre(&mut self, a: (i32, i32)) {
        let (dx, dy) = (8 - (a.0 & 15), 8 - (a.1 & 15));
        for reg in START_R..=START_A {
            let r = &mut self.regs;
            let get = |v: u32| if reg == START_Z { v as i32 } else { sext(v, 24) };
            let step = dy.wrapping_mul(get(r[reg + 16])).wrapping_add(dx.wrapping_mul(get(r[reg + 8])));
            r[reg] = r[reg].wrapping_add((step >> 4) as u32);
        }
        let adjust = |start: &mut i64, x: i64, y: i64| {
            let step = (dy as i64).wrapping_mul(y).wrapping_add((dx as i64).wrapping_mul(x));
            *start = start.wrapping_add(step >> 4);
        };
        let [start, x, y] = &mut self.w;
        adjust(start, *x, *y);
        for t in &mut self.tmu {
            let [start, x, y] = &mut t.coords;
            for n in 0..3 {
                adjust(&mut start[n], x[n], y[n]);
            }
        }
    }

    /// Whether triangles wait to be drawn.
    pub fn has_work(&self) -> bool {
        !self.batch.jobs.is_empty()
    }

    /// Draws everything queued.
    pub fn flush(&mut self) {
        if self.batch.jobs.is_empty() {
            return;
        }
        let jobs = std::mem::take(&mut self.batch.jobs);
        let area = std::mem::take(&mut self.batch.area);
        let raster = Raster { fb: &self.fb, tex: [&self.tex[0].0, &self.tex[1].0] };
        let mut total = Counters::default();
        if area < SHARED_AREA {
            for job in &jobs {
                raster.draw(job, i32::MIN / 2..i32::MAX / 2, &mut total);
            }
        } else {
            let rows: Vec<_> = jobs.iter().map(Job::rows).collect();
            let first = rows.iter().map(|r| r.start).min().unwrap_or(0).div_euclid(BAND);
            let last = rows.iter().map(|r| r.end).max().unwrap_or(0).div_euclid(BAND);
            let sum = std::sync::Mutex::new(&mut total);
            self.batch.pool.run((last - first + 1).max(0) as usize, &|n| {
                let top = (first + n as i32) * BAND;
                let mut count = Counters::default();
                for (job, r) in jobs.iter().zip(&rows) {
                    if r.start < top + BAND && r.end > top {
                        raster.draw(job, top..top + BAND, &mut count);
                    }
                }
                sum.lock().unwrap_or_else(std::sync::PoisonError::into_inner).add(&count);
            });
        }
        self.batch.jobs = jobs;
        self.batch.jobs.clear();
        self.batch.pages = [0; 2];
        if let Some(state) = &self.batch.state {
            for (pages, tex) in self.batch.pages.iter_mut().zip(&state.tex) {
                *pages = tex.as_ref().map_or(0, |t| t.pages());
            }
        }
        self.count(&total);
    }

    pub(crate) fn count(&mut self, c: &Counters) {
        self.totals.pixels += c.pixels_out as u64;
        for (reg, n) in [
            (FBI_PIXELS_IN, c.pixels_in),
            (FBI_CHROMA_FAIL, c.chroma_fail),
            (FBI_ZFUNC_FAIL, c.z_fail),
            (FBI_AFUNC_FAIL, c.alpha_fail),
            (FBI_PIXELS_OUT, c.pixels_out),
        ] {
            self.regs[reg] = self.regs[reg].wrapping_add(n) & 0xff_ffff;
        }
    }

    /// Stores 32 bits of texels. `at` is the word offset in the texture area.
    pub fn texture_write(&mut self, at: u32, v: u32) {
        let n = bits(at, 19, 2) as usize;
        let lod = bits(at, 15, 4) as usize;
        if n > 1 || lod > 8 {
            return;
        }
        let packed = bit(self.tmu[0].regs[TEXTURE_MODE], 31);
        let format = self.tmu[n].regs[T_LOD];
        let tex = self.tmu[n].texture();
        let mut v = v;
        if bit(format, 25) {
            v = v.swap_bytes();
        }
        if bit(format, 26) {
            v = v.rotate_left(16);
        }
        let shift = if packed && tex.texel_size() == 1 { 2 } else { 1 };
        let to = tex.address(lod, (at << shift & 0xff) as usize, bits(at, 7, 8) as usize);
        if self.batch.pages[n] >> (to >> 16) & 1 != 0 && self.has_work() {
            self.flush();
        }
        self.tex[n].0[to..to + 4].copy_from_slice(&v.to_le_bytes());
    }

    fn swap_command(&mut self, v: u32) {
        self.flush();
        let swap = Swap { interval: bits(v, 1, 8), keep: bit(v, 9), since: self.vblanks };
        if bit(v, 0) {
            self.swap = Some(swap);
        } else {
            self.finish_swap(swap);
        }
    }

    fn finish_swap(&mut self, swap: Swap) {
        let waited = self.vblanks.wrapping_sub(self.last_swap).min(15);
        self.regs[FBI_SWAP_HISTORY] = self.regs[FBI_SWAP_HISTORY] << 4 | waited;
        if !swap.keep {
            let count = if self.buffers[2].is_some() { 3 } else { 2 };
            self.front = (self.front + 1) % count;
            self.back = (self.front + 1) % count;
            self.batch.state = None;
        }
        self.last_swap = self.vblanks;
        self.swap = None;
        self.swapped += 1;
        self.totals.swaps += 1;
        self.front_dirty = true;
    }

    /// Whether commands wait for a buffer swap.
    pub fn swap_waits(&self) -> bool {
        self.swap.is_some()
    }

    /// Finishes the pending swap if its vertical blank has come, or at once
    /// if `force` says so.
    pub fn try_swap(&mut self, force: bool) {
        if let Some(s) = self.swap {
            let now = self.vblanks;
            if force || now != s.since && now.wrapping_sub(self.last_swap) >= s.interval {
                self.finish_swap(s);
            }
        }
    }

    pub fn front_index(&self) -> u32 {
        self.front
    }

    /// The register as reads see it. Drawing must be finished.
    pub fn read(&mut self, reg: usize) -> u32 {
        self.flush();
        self.regs[reg]
    }

    /// Goes back to the state after a graphics reset. The memories keep
    /// their contents.
    pub fn reset(&mut self) {
        self.batch.jobs.clear();
        self.batch.area = 0;
        self.swap = None;
        self.fifo = CmdFifo::default();
        self.regs.0[FBI_PIXELS_IN..=FBI_PIXELS_OUT].fill(0);
        self.regs[FBI_TRIANGLES_OUT] = 0;
        (self.front, self.back) = (0, 1);
        self.layout();
    }

    /// Forgets what was derived from saved state, after a load.
    pub fn loaded(&mut self) {
        self.batch.jobs.clear();
        self.batch.area = 0;
        self.batch.state = None;
        self.tmu.iter_mut().for_each(Tmu::refresh);
        self.front_dirty = true;
    }

    /// Size of the shown picture.
    pub fn size(&self) -> (usize, usize) {
        let v = self.regs[VIDEO_DIMENSIONS];
        let height = bits(v, 16, 11) as usize;
        // Drivers program two lines more than these modes show.
        let height = if matches!(height, 386 | 402 | 482 | 602) { height - 2 } else { height };
        (bits(v, 0, 11) as usize + 1, height)
    }

    /// Draws the shown picture into `out` as 0x00RRGGBB.
    pub fn picture(&self, out: &mut Vec<u32>) -> (usize, usize) {
        let (w, h) = self.size();
        out.clear();
        let blank = self.regs[FBI_INIT1] & (1 << 8 | 1 << 12) != 0;
        let Some(start) = self.buffer(0).filter(|_| !blank && self.row_pixels > 0) else {
            out.resize(w * h, 0);
            return (w, h);
        };
        let ramp = |lo: u32| -> [u8; 256] {
            std::array::from_fn(|v| {
                let (i, f) = (v >> 3, v as u32 & 7);
                // Drivers write 0 to the last entry to say 256.
                let c = |i: usize| match bits(self.clut[i], lo, 8) {
                    0 if i == 32 && bits(self.clut[31], lo, 8) != 0 => 256,
                    c => c,
                };
                ((c(i) * (8 - f) + c(i + 1) * f) >> 3) as u8
            })
        };
        let (r, g, b) = (ramp(16), ramp(8), ramp(0));
        let red: [u32; 32] = std::array::from_fn(|v| (r[v << 3 | v >> 2] as u32) << 16);
        let green: [u32; 64] = std::array::from_fn(|v| (g[v << 2 | v >> 4] as u32) << 8);
        let blue: [u32; 32] = std::array::from_fn(|v| b[v << 3 | v >> 2] as u32);
        out.reserve(w * h);
        for y in 0..h {
            let row = start as usize + y * self.row_pixels as usize;
            out.extend(self.fb.row(row, w).map(|p| {
                let p = p as usize;
                red[p >> 11] | green[p >> 5 & 0x3f] | blue[p & 0x1f]
            }));
        }
        (w, h)
    }
}

#[cfg(test)]
#[path = "engine_tests.rs"]
mod tests;
