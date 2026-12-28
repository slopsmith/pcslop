//! Measures how many draws a second the engine takes, with states like those
//! of a game's frame. `CPU` is the time in `Engine::run`, `all` until the GPU
//! is done. Usage: draws [SECONDS_PER_ROW]

use std::time::{Duration, Instant};

use kelvin::methods::*;
use kelvin::{Chip, Context, Dma, Engine, Memory, Order, Target};

const VRAM: usize = 64 << 20;
const TEXTURES: u32 = 16 << 20;
const VERTICES: u32 = 32 << 20;
const INDICES: usize = 300;
const DRAWS_PER_FRAME: u32 = 1000;

struct Ram(&'static mut [u8]);

impl Memory for Ram {
    fn vram(&mut self) -> &mut [u8] {
        self.0
    }

    fn dma(&mut self, handle: u32) -> Option<Dma> {
        (handle != 0).then_some(Dma { handle, target: Target::Vram, base: 0, limit: VRAM as u32 - 1 })
    }

    fn read(&mut self, _: &Dma, _: u32, buf: &mut [u8]) {
        buf.fill(0);
    }

    fn write(&mut self, _: &Dma, _: u32, _: &[u8]) {}

    fn now(&mut self) -> u64 {
        0
    }
}

struct Bench {
    engine: Engine,
    ctx: Context,
    mem: Ram,
}

impl Bench {
    fn new() -> Bench {
        let layout = std::alloc::Layout::from_size_align(VRAM, 16384).unwrap();
        let vram = unsafe { std::alloc::alloc_zeroed(layout) };
        let slice = || unsafe { std::slice::from_raw_parts_mut(vram, VRAM) };
        let mut b = Bench { engine: Engine::new(Chip::Nv20), ctx: Context::default(), mem: Ram(slice()) };
        assert!(unsafe { b.engine.start_metal(slice()) }, "no Metal");
        for i in 0..64 * 256usize {
            b.mem.0[TEXTURES as usize + 4 * i..][..4].copy_from_slice(&((i as u32 * 0x0101_0301) | 0xff00_0000).to_le_bytes());
        }
        // Position, normal, color and texture coordinates: 36 bytes. No three
        // neighbours are on a line.
        for i in 0..4096u32 {
            let (x, y) = ((i % 64) as f32 / 32.0 - 1.0, (i / 64) as f32 / 32.0 - 1.0 + (i % 3 % 2) as f32 / 40.0);
            let words = [x.to_bits(), y.to_bits(), 0.5f32.to_bits(), 0, 0, 1f32.to_bits(), 0xff80_c0ff, x.to_bits(), y.to_bits()];
            for (k, w) in words.iter().enumerate() {
                b.mem.0[VERTICES as usize + 36 * i as usize + 4 * k..][..4].copy_from_slice(&w.to_le_bytes());
            }
        }
        for dma in [SET_CONTEXT_DMA_A, SET_CONTEXT_DMA_B, SET_CONTEXT_DMA_COLOR, SET_CONTEXT_DMA_ZETA, SET_CONTEXT_DMA_VERTEX_A, SET_CONTEXT_DMA_VERTEX_B] {
            b.m(dma, &[1]);
        }
        b.m(SET_SURFACE_CLIP_HORIZONTAL, &[1024 << 16, 768 << 16, 0x128, 4096 << 16 | 4096, 0, 4 << 20]);
        b.m(SET_WINDOW_CLIP_HORIZONTAL, &[0x0fff_0000]);
        b.m(SET_WINDOW_CLIP_VERTICAL, &[0x0fff_0000]);
        for (method, data) in [
            (SET_ZSTENCIL_CLEAR_VALUE, !0),
            (SET_CLEAR_RECT_HORIZONTAL, 1023 << 16),
            (SET_CLEAR_RECT_HORIZONTAL + 4, 767 << 16),
            (SET_BLEND_FUNC_SFACTOR, 0x302),
            (SET_BLEND_FUNC_DFACTOR, 0x303),
            (SET_COLOR_MASK, 0x0101_0101),
            (SET_DEPTH_MASK, 1),
            (SET_DEPTH_TEST_ENABLE, 1),
            (SET_DEPTH_FUNC, 0x203),
            (SET_FRONT_POLYGON_MODE, 0x1b02),
            (SET_BACK_POLYGON_MODE, 0x1b02),
            (SET_SHADE_MODE, 0x1d01),
            (SET_CONTROL0, 1 << 20),
            (SET_SHADER_STAGE_PROGRAM, 1),
            (SET_COMBINER_SPECULAR_FOG_CW0, 0x0804_0000),
            (SET_COMBINER_SPECULAR_FOG_CW1, 0x0000_1400),
            (SET_VERTEX_DATA_ARRAY_FORMAT, 36 << 8 | 0x32),
            (SET_VERTEX_DATA_ARRAY_FORMAT + 8, 36 << 8 | 0x32),
            (SET_VERTEX_DATA_ARRAY_FORMAT + 12, 36 << 8 | 0x40),
            (SET_VERTEX_DATA_ARRAY_FORMAT + 36, 36 << 8 | 0x22),
        ] {
            b.m(method, &[data]);
        }
        b.f(SET_CLIP_MAX, &[16777215.0]);
        b.f(SET_VIEWPORT_OFFSET, &[512.0, 384.0, 0.0, 0.0]);
        for (i, at) in [(0, 0), (2, 12), (3, 24), (9, 28)] {
            b.m(SET_VERTEX_DATA_ARRAY_OFFSET + 4 * i, &[VERTICES + at]);
        }
        b.matrix(0.0);
        let identity: [f32; 16] = std::array::from_fn(|i| (i % 5 == 0) as u32 as f32);
        b.f(SET_MODEL_VIEW_MATRIX, &identity);
        b.f(SET_INVERSE_MODEL_VIEW_MATRIX, &identity);
        b.texture(0);
        b
    }

    fn m(&mut self, method: u32, data: &[u32]) {
        assert!(self.engine.run(&mut self.ctx, method, Order::Increasing, data, &mut self.mem).event.is_none());
    }

    fn f(&mut self, method: u32, data: &[f32]) {
        self.m(method, &data.iter().map(|f| f.to_bits()).collect::<Vec<_>>());
    }

    fn fixed(&mut self, method: u32, data: &[u32]) {
        assert!(self.engine.run(&mut self.ctx, method, Order::Fixed, data, &mut self.mem).event.is_none());
    }

    fn matrix(&mut self, z: f32) {
        self.f(SET_COMPOSITE_MATRIX, &[40.0, 0.0, 0.0, z, 0.0, 40.0, 0.0, 0.0, 0.0, 0.0, 1000.0, z, 0.0, 0.0, 0.0, 1.0]);
    }

    /// One of 16 textures of 32x32 texels.
    fn texture(&mut self, n: u32) {
        let at = TEXTURES + 4096 * (n % 16);
        self.m(SET_TEXTURE_OFFSET, &[at, 0x0551_0629, 0x0001_0101, 1 << 30, 0, 0x0202_0000]);
    }

    fn indexed(&mut self, first: u32) {
        let indices: [u32; INDICES / 2] = std::array::from_fn(|i| {
            let i = 2 * i as u32;
            let corner = |i: u32| first + i / 3 + [0, 1, 64][(i % 3) as usize];
            corner(i) | corner(i + 1) << 16
        });
        self.m(SET_BEGIN_END, &[5]);
        self.fixed(ARRAY_ELEMENT16, &indices);
        self.m(SET_BEGIN_END, &[0]);
    }
}

fn main() {
    let seconds = std::env::args().nth(1).map_or(1.0, |s| s.parse::<f32>().unwrap());
    let mut b = Bench::new();
    type Draw = fn(&mut Bench, u32);
    let rows: [(&str, Draw); 6] = [
        ("100 indexed triangles, same state", |b, i| b.indexed(i % 1000)),
        ("  and a new matrix", |b, i| {
            b.matrix(i as f32 / 1e6);
            b.indexed(i % 1000);
        }),
        ("  and a new matrix and texture", |b, i| {
            b.matrix(i as f32 / 1e6);
            b.texture(i);
            b.indexed(i % 1000);
        }),
        ("  and blending on and off", |b, i| {
            b.matrix(i as f32 / 1e6);
            b.texture(i);
            b.m(SET_BLEND_ENABLE, &[i & 1]);
            b.indexed(i % 1000);
        }),
        ("DRAW_ARRAYS of 99 vertices", |b, i| {
            b.m(SET_BEGIN_END, &[5]);
            b.m(DRAW_ARRAYS, &[98 << 24 | (i % 1000)]);
            b.m(SET_BEGIN_END, &[0]);
        }),
        ("inline quad of 4 vertices", |b, i| {
            let quad: Vec<u32> = (0..4).flat_map(|v| (0..9).map(move |k| (v, k))).map(|(v, k)| {
                let at = VERTICES as usize + 36 * ((i % 1000) as usize + v) + 4 * k;
                u32::from_le_bytes(b.mem.0[at..at + 4].try_into().unwrap())
            }).collect();
            b.m(SET_BEGIN_END, &[8]);
            b.fixed(INLINE_ARRAY, &quad);
            b.m(SET_BEGIN_END, &[0]);
        }),
    ];
    println!("{:<38}{:>12}{:>12}{:>14}", "", "draws/s CPU", "draws/s all", "us CPU/draw");
    for (name, draw) in rows {
        let frame = |b: &mut Bench| {
            let start = Instant::now();
            b.engine.doorbell();
            b.m(CLEAR_SURFACE, &[0xf3]);
            for i in 0..DRAWS_PER_FRAME {
                draw(b, i);
            }
            b.engine.flush();
            start.elapsed()
        };
        // The first frames compile shaders.
        for _ in 0..3 {
            frame(&mut b);
        }
        b.engine.sync(&mut b.mem);
        let (start, mut cpu, mut frames) = (Instant::now(), Duration::ZERO, 0);
        while start.elapsed().as_secs_f32() < seconds {
            cpu += frame(&mut b);
            frames += 1;
            // Two frames ahead, as a driver would be.
            if frames % 2 == 0 {
                b.engine.sync(&mut b.mem);
            }
        }
        b.engine.sync(&mut b.mem);
        let drawn = b.mem.0[..3 << 20].chunks(4).filter(|p| p[..3] != [0; 3]).count();
        assert!(drawn > 500, "{name}: only {drawn} pixels drawn");
        let draws = (frames * DRAWS_PER_FRAME) as f64;
        let rate = |t: Duration| draws / t.as_secs_f64();
        println!("{name:<38}{:>12.0}{:>12.0}{:>14.2}", rate(cpu), rate(start.elapsed()), cpu.as_secs_f64() * 1e6 / draws);
    }
    let stats = b.engine.stats();
    assert_eq!(stats.cpu_draws, 0);
    println!("{} pipelines, {} ms to compile them, {} ms on the GPU", stats.pipelines, stats.compile_ms, stats.gpu_ms);
    b.engine.stop_metal();
}
