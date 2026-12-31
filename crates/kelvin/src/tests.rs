//! Method streams through the whole engine, on both renderers.

use crate::methods::*;
use crate::vp::asm::{S, W, X, XYZW, Y, Z, end, op};
use crate::*;

mod hardware;
#[cfg(target_os = "macos")]
mod queue;
mod pixels;
mod random;
mod state;
mod vertices;

const VRAM: usize = 4 << 20;
const SYSTEM: usize = 1 << 20;
/// Handles of the DMA objects a [`Rig`] has.
const DMA_VRAM: u32 = 1;
const DMA_SYSTEM: u32 = 2;
const DMA_SMALL: u32 = 3;

const COLOR: usize = 0;
const ZETA: usize = 0x10_0000;
const TEXTURES: usize = 0x20_0000;
const VERTICES: usize = 0x30_0000;
const SIZE: u32 = 64;
const PITCH: usize = 256;

struct Ram {
    vram: *mut [u8],
    system: Vec<u8>,
    now: u64,
}

impl Memory for Ram {
    fn vram(&mut self) -> &mut [u8] {
        unsafe { &mut *self.vram }
    }

    fn dma(&mut self, handle: u32) -> Option<Dma> {
        let (target, base, limit) = match handle {
            DMA_VRAM => (Target::Vram, 0, VRAM as u32 - 1),
            DMA_SYSTEM => (Target::System, 0, SYSTEM as u32 - 1),
            DMA_SMALL => (Target::Vram, 0x1000, 7),
            _ => return None,
        };
        Some(Dma { handle, target, base, limit })
    }

    fn read(&mut self, _: &Dma, offset: u32, buf: &mut [u8]) {
        buf.copy_from_slice(&self.system[offset as usize..offset as usize + buf.len()]);
    }

    fn write(&mut self, _: &Dma, offset: u32, data: &[u8]) {
        self.system[offset as usize..offset as usize + data.len()].copy_from_slice(data);
    }

    fn now(&mut self) -> u64 {
        self.now += 1;
        self.now
    }
}

/// An engine with a card's memory, set up for a 64x64 surface.
struct Rig {
    engine: Engine,
    ctx: Context,
    mem: Ram,
    layout: std::alloc::Layout,
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.engine.stop_metal();
        unsafe { std::alloc::dealloc(self.mem.vram as *mut u8, self.layout) };
    }
}

/// Input mappings and registers of combiner words.
const ONE: u32 = 0x20;
const PASS_V0: (u32, u32) = (0x0000_0004, 0x0000_1400);

impl Rig {
    fn new() -> Rig {
        let layout = std::alloc::Layout::from_size_align(VRAM, 16384).unwrap();
        let vram = unsafe { std::slice::from_raw_parts_mut(std::alloc::alloc_zeroed(layout), VRAM) };
        let mem = Ram { vram, system: vec![0; SYSTEM], now: 0 };
        let mut rig = Rig { engine: Engine::new(Chip::Nv20), ctx: Context::default(), mem, layout };
        for dma in [SET_CONTEXT_DMA_A, SET_CONTEXT_DMA_COLOR, SET_CONTEXT_DMA_ZETA, SET_CONTEXT_DMA_VERTEX_A] {
            rig.m(dma, DMA_VRAM);
        }
        for dma in [SET_CONTEXT_DMA_B, SET_CONTEXT_DMA_VERTEX_B, SET_CONTEXT_DMA_NOTIFIES] {
            rig.m(dma, DMA_SYSTEM);
        }
        for dma in [SET_CONTEXT_DMA_SEMAPHORE, SET_CONTEXT_DMA_REPORT] {
            rig.m(dma, DMA_SYSTEM);
        }
        rig.many(SET_SURFACE_CLIP_HORIZONTAL, &[SIZE << 16, SIZE << 16, 0x128, (PITCH << 16 | PITCH) as u32, COLOR as u32, ZETA as u32]);
        rig.many(SET_WINDOW_CLIP_HORIZONTAL, &[0x0fff_0000]);
        rig.many(SET_WINDOW_CLIP_VERTICAL, &[0x0fff_0000]);
        rig.m(SET_COLOR_MASK, 0x0101_0101);
        rig.m(SET_DEPTH_MASK, 1);
        rig.m(SET_DEPTH_FUNC, 0x203);
        rig.m(SET_STENCIL_MASK, 0xff);
        rig.m(SET_STENCIL_FUNC_MASK, 0xff);
        rig.f(SET_CLIP_MAX, &[16777215.0]);
        rig.m(SET_FRONT_POLYGON_MODE, 0x1b02);
        rig.m(SET_BACK_POLYGON_MODE, 0x1b02);
        rig.m(SET_SHADE_MODE, 0x1d01);
        rig.m(SET_CONTROL0, 1 << 20);
        rig.final_combiner(PASS_V0);
        rig.pass_through();
        rig
    }

    fn m(&mut self, method: u32, data: u32) {
        assert_eq!(self.engine.method(&mut self.ctx, method, data, &mut self.mem), None);
    }

    fn many(&mut self, method: u32, data: &[u32]) {
        let ran = self.engine.run(&mut self.ctx, method, Order::Increasing, data, &mut self.mem);
        assert_eq!(ran, Ran { taken: data.len(), event: None });
    }

    fn fixed(&mut self, method: u32, data: &[u32]) {
        let ran = self.engine.run(&mut self.ctx, method, Order::Fixed, data, &mut self.mem);
        assert_eq!(ran, Ran { taken: data.len(), event: None });
    }

    fn f(&mut self, method: u32, data: &[f32]) {
        self.many(method, &data.iter().map(|f| f.to_bits()).collect::<Vec<_>>());
    }

    fn final_combiner(&mut self, words: (u32, u32)) {
        self.many(SET_COMBINER_SPECULAR_FOG_CW0, &[words.0, words.1]);
    }

    /// Shows the texel of unit 0.
    fn show_texture(&mut self, mode: u32) {
        self.m(SET_SHADER_STAGE_PROGRAM, mode);
        self.final_combiner((0x0000_0008, 0x0000_1800));
    }

    fn program(&mut self, program: Vec<[u32; 4]>) {
        self.m(SET_TRANSFORM_EXECUTION_MODE, 2);
        self.m(SET_TRANSFORM_PROGRAM_LOAD, 0);
        self.m(SET_TRANSFORM_PROGRAM_START, 0);
        for i in end(program) {
            self.many(SET_TRANSFORM_PROGRAM, &i);
        }
    }

    /// Attributes go through as they are.
    fn pass_through(&mut self) {
        let mov = |from, to| op((1, 0), S::V(from), S::R(0), S::R(0), (to, XYZW), (0, 0));
        self.program(vec![mov(0, 0), mov(3, 3), mov(4, 4), mov(5, 5), mov(9, 9), mov(10, 10), mov(11, 11), mov(12, 12)]);
    }

    fn color(&mut self, c: [f32; 4]) {
        self.f(SET_DIFFUSE_COLOR4F, &c);
    }

    fn begin(&mut self, kind: u32) {
        self.m(SET_BEGIN_END, kind);
    }

    fn end(&mut self) {
        self.m(SET_BEGIN_END, 0);
    }

    fn vertex(&mut self, x: f32, y: f32, z: f32) {
        self.f(SET_VERTEX4F, &[x, y, z, 1.0]);
    }

    /// A rectangle at depth `z`, with texture coordinates from 0 to `st`.
    fn rect(&mut self, [x0, y0, x1, y1]: [f32; 4], z: f32, st: f32) {
        self.begin(prim::QUADS);
        for (x, y, s, t) in [(x0, y0, 0.0, 0.0), (x1, y0, st, 0.0), (x1, y1, st, st), (x0, y1, 0.0, st)] {
            self.f(SET_TEXCOORD0_2F, &[s, t]);
            self.vertex(x, y, z);
        }
        self.end();
    }

    fn all(&mut self, z: f32) {
        self.rect([0.0, 0.0, SIZE as f32, SIZE as f32], z, 1.0);
    }

    fn clear(&mut self, color: u32, zeta: u32) {
        self.m(SET_COLOR_CLEAR_VALUE, color);
        self.m(SET_ZSTENCIL_CLEAR_VALUE, zeta);
        self.many(SET_CLEAR_RECT_HORIZONTAL, &[0x0fff_0000, 0x0fff_0000]);
        self.m(CLEAR_SURFACE, 0xf3);
    }

    /// An A8R8G8B8 texture on a unit, not swizzled.
    fn linear_texture(&mut self, unit: u32, w: u32, h: u32, texels: &[u32]) {
        self.put(TEXTURES + 0x1_0000 * unit as usize, texels);
        let at = SET_TEXTURE_OFFSET + 0x40 * unit;
        let filter = 0x0101_0000;
        self.many(at, &[(TEXTURES as u32) + 0x1_0000 * unit, 0x0001_1229, 0x0003_0303, 1 << 30, (w * 4) << 16, filter]);
        self.m(at + 0x1c, w << 16 | h);
    }

    /// Texels as they are in memory, power of two sizes.
    fn swizzled_texture(&mut self, unit: u32, code: u32, logs: [u32; 2], texels: &[u32]) {
        self.put(TEXTURES + 0x1_0000 * unit as usize, texels);
        let at = SET_TEXTURE_OFFSET + 0x40 * unit;
        let format = logs[1] << 24 | logs[0] << 20 | 1 << 16 | code << 8 | 0x29;
        self.many(at, &[(TEXTURES as u32) + 0x1_0000 * unit, format, 0x0001_0101, 1 << 30, 0, 0x0101_0000]);
    }

    fn put(&mut self, at: usize, words: &[u32]) {
        self.engine.settle(&[], &[(at, at + 4 * words.len())]);
        for (i, w) in words.iter().enumerate() {
            self.mem.vram()[at + 4 * i..at + 4 * i + 4].copy_from_slice(&w.to_le_bytes());
        }
        self.engine.vram_written(at, at + 4 * words.len());
    }

    fn word(&mut self, at: usize) -> u32 {
        self.engine.sync(&mut self.mem);
        u32::from_le_bytes(self.mem.vram()[at..at + 4].try_into().unwrap())
    }

    fn pixel(&mut self, x: u32, y: u32) -> u32 {
        self.word(COLOR + y as usize * PITCH + 4 * x as usize)
    }

    fn depth(&mut self, x: u32, y: u32) -> u32 {
        self.word(ZETA + y as usize * PITCH + 4 * x as usize)
    }

    /// Pixels that are not zero.
    fn covered(&mut self) -> usize {
        self.engine.sync(&mut self.mem);
        let vram = self.mem.vram();
        (0..(SIZE * SIZE) as usize).filter(|i| vram[COLOR + 4 * i..COLOR + 4 * i + 4] != [0; 4]).count()
    }

    fn system(&self, at: usize) -> u32 {
        u32::from_le_bytes(self.mem.system[at..at + 4].try_into().unwrap())
    }
}

fn has_metal() -> bool {
    #[cfg(target_os = "macos")]
    return metal::device().is_some();
    #[cfg(not(target_os = "macos"))]
    false
}

/// Runs a test on the CPU and, if the GPU can, with Metal in a card's memory
/// and in shared memory. `tolerance` is per byte.
fn on_both(tolerance: u8, test: impl Fn(&mut Rig)) {
    let mut cpu = Rig::new();
    test(&mut cpu);
    cpu.engine.sync(&mut cpu.mem);

    for shared in [false, true] {
        let mut gpu = Rig::new();
        if shared {
            gpu.engine.note_written(std::sync::Arc::new(WrittenPages::new(VRAM)));
        }
        let vram = unsafe { &mut *gpu.mem.vram };
        let started = unsafe { gpu.engine.start_metal(vram) };
        assert_eq!(started, has_metal(), "Metal did not start");
        if !started {
            return;
        }
        test(&mut gpu);
        gpu.engine.sync(&mut gpu.mem);
        let stats = gpu.engine.stats();
        assert_eq!(stats.cpu_draws, 0);
        assert!(stats.submits > 0, "Metal did nothing");
        let differs = |(a, b): (&u8, &u8)| a.abs_diff(*b) > tolerance;
        let first = cpu.mem.vram().iter().zip(gpu.mem.vram().iter()).position(differs);
        if let Some(at) = first {
            let at = at & !3;
            let n = cpu.mem.vram().iter().zip(gpu.mem.vram().iter()).filter(|p| differs(*p)).count();
            panic!("{n} bytes differ, first at {at:#x}: {:#010x} on the CPU, {:#010x} with Metal", cpu.word(at), gpu.word(at));
        }
    }
}

fn near(a: u32, b: u32) -> bool {
    a.to_le_bytes().iter().zip(b.to_le_bytes()).all(|(a, b)| a.abs_diff(b) <= 1)
}
