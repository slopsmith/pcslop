//! Draws the 3D engine's triangles with Metal. The CPU still runs vertex
//! fetch, the vertex shader, clipping and triangle setup; Metal rasterizes,
//! runs the fragment program translated to MSL, and does the back end in
//! the same shader, reading and writing VRAM through a buffer that wraps
//! the card's memory without a copy. Raster order groups keep overlapping
//! fragments in submission order, so depth, stencil and blending behave as
//! on the CPU path.
//!
//! Draws collect in a command buffer until something needs finished pixels:
//! see `Radeon::gpu_sync`.

use super::metal_tex::{self, MetalTexture, TexCache};
use super::raster::{Captured, Raster};
use super::rs::Colour;
use super::tex::TexMem;
use super::vsgen::{ArraySrc, VertexJob, VsDesc};
use super::zmask::Fill;
use super::msl;
use super::shader::Shader;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_foundation::{NSArray, NSString};
use objc2_metal::*;
use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::NonNull;

/// Pixel stack registers a draw may interpolate; more go to the CPU.
const MAX_SLOTS: usize = 24;
pub(super) const ARENA_SIZE: usize = 32 << 20;
/// Command buffers in flight at most. Each holds an arena, so this bounds
/// the memory a GPU that falls behind the guest can tie up; past it, a kick
/// waits for the oldest one, as a driver's ring would fill up on the card.
const MAX_INFLIGHT: usize = 8;
/// How long draws collect before they are submitted in the middle of a ring
/// run, while fewer than half of MAX_INFLIGHT wait. Smaller command buffers
/// cost the GPU less per frame.
const SUBMIT_AFTER: std::time::Duration = std::time::Duration::from_micros(50);
/// Pipelines kept at most. Each compiled variant costs the driver about a
/// megabyte; past this the cache starts over.
const MAX_PIPELINES: usize = 1024;
/// Arenas that none of this many command buffers needed are given back.
const TRIM_EVERY: u64 = 1024;
pub(super) const ALIGN: usize = 256;
/// Occlusion counters: draws count passed pixels into the current one, and
/// each ZB_ZPASS_ADDR write starts a new one so later draws stay out of it.
const ZPASS_SLOTS: usize = 1 << 16;
/// The render target is attachmentless and covers the whole 4096x4096
/// coordinate space the scissor allows.
const TARGET: usize = 4096;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct TexDesc {
    enabled: u32,
    width: u32,
    height: u32,
    nlevels: u32,
    filter: u32,
    border: u32,
    kind: u32,
    depth: u32,
    first: u32,
    layers: u32,
    map: u32,
    sampler: u32,
    manual: u32,
    gamma: u32,
    pad: [u32; 2],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ColourDesc {
    offset: u32,
    pitch: u32,
    pad: [u32; 2],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Uniforms {
    consts: [[f32; 4]; 32],
    tex: [TexDesc; 16],
    cb: [ColourDesc; 4],
    constant_colour: [f32; 4],
    ncb: u32,
    has_depth: u32,
    depth_base: u32,
    depth_pitch: u32,
    z16: u32,
    zb_cntl: u32,
    cb_clear: u32,
    cb_clear_value: u32,
    zs_cntl: u32,
    stencil_ref: [u32; 2],
    depth_scale: f32,
    depth_bias: f32,
    clips: [i32; 16],
    clip_rule: u32,
    alpha_func: u32,
    alpha_ref: f32,
    vram_size: u32,
    fog: u32,
    fog_factor: f32,
    fog_colour: [f32; 3],
    poly: [f32; 4],
}

pub(super) type Buffer = Retained<ProtocolObject<dyn MTLBuffer>>;
pub(crate) type Pipeline = Retained<ProtocolObject<dyn MTLRenderPipelineState>>;
pub(super) type ComputePipeline = Retained<ProtocolObject<dyn MTLComputePipelineState>>;

const FILL_MSL: &str = r#"
#include <metal_stdlib>
using namespace metal;
struct FillArgs { uint offset; uint stride; uint bpp; uint value; };
kernel void fill(device uchar *vram [[buffer(0)]], constant FillArgs &a [[buffer(1)]],
                 uint2 id [[thread_position_in_grid]]) {
    uint at = a.offset + id.y * a.stride + id.x * a.bpp;
    if (a.bpp == 2) {
        *(device ushort *)(vram + at) = ushort(a.value);
    } else {
        *(device uint *)(vram + at) = a.value;
    }
}
"#;

#[repr(C)]
struct FillArgs {
    offset: u32,
    stride: u32,
    bpp: u32,
    value: u32,
}

pub(super) struct Arena {
    pub(super) buf: Buffer,
    pub(super) used: usize,
    /// VRAM ranges the command buffer using this arena writes.
    pub(super) dirty: Vec<(usize, usize)>,
    /// VRAM ranges it reads, other than the ones it also writes.
    pub(super) reads: Vec<(usize, usize)>,
    /// Textures its draws sample, kept alive until it finishes.
    keep: Vec<MetalTexture>,
}

impl Arena {
    /// Copies `data` in and returns its offset, or None when full.
    pub(super) fn put(&mut self, data: &[u8]) -> Option<usize> {
        let at = self.used.next_multiple_of(ALIGN);
        if at + data.len() > ARENA_SIZE {
            return None;
        }
        unsafe {
            let dst = self.buf.contents().as_ptr().cast::<u8>().add(at);
            std::ptr::copy_nonoverlapping(data.as_ptr(), dst, data.len());
        }
        self.used = at + data.len();
        Some(at)
    }

    pub(super) fn note_write(&mut self, range: (usize, usize)) {
        note(&mut self.dirty, range);
    }

    pub(super) fn note_read(&mut self, range: (usize, usize)) {
        note(&mut self.reads, range);
    }
}

/// Adds `range` to `set` unless one of the newest entries covers it.
fn note(set: &mut Vec<(usize, usize)>, range: (usize, usize)) {
    if !set.iter().rev().take(8).any(|r| r.0 <= range.0 && range.1 <= r.1) {
        set.push(range);
    }
}

/// A ZB_ZPASS_ADDR write that waits for its draws: `base` plus the
/// counters in `slots` once command buffer `serial` has finished.
struct Query {
    serial: u64,
    addr: u32,
    base: u32,
    slots: Vec<usize>,
}

/// A committed command buffer, the arena it reads, and its serial number.
type Inflight = (Retained<ProtocolObject<dyn MTLCommandBuffer>>, Arena, u64);

pub(super) struct Batch {
    pub(super) cmd: Retained<ProtocolObject<dyn MTLCommandBuffer>>,
    enc: Option<Retained<ProtocolObject<dyn MTLRenderCommandEncoder>>>,
    /// The 2D operations' encoder. At most one of the two encoders is open.
    pub(super) compute: Option<Retained<ProtocolObject<dyn MTLComputeCommandEncoder>>>,
    pub(super) arena: Arena,
    /// VRAM ranges the open encoder writes; a draw that samples one of them
    /// starts a new encoder so it sees the finished pixels.
    written: Vec<(usize, usize)>,
    opened: std::time::Instant,
}

impl Batch {
    pub(super) fn end_encoders(&mut self) {
        if let Some(enc) = self.enc.take() {
            enc.endEncoding();
        }
        if let Some(enc) = self.compute.take() {
            enc.endEncoding();
        }
    }
}

pub(crate) struct MetalR3d {
    pub(super) device: Retained<ProtocolObject<dyn MTLDevice>>,
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    pub(super) vram: Buffer,
    vram_len: usize,
    counter: Buffer,
    /// The counter slot draws add to, and every slot since the occlusion
    /// count was last read or set, plus what earlier slots held.
    slot: usize,
    chain: Vec<usize>,
    carried: u32,
    queries: std::collections::VecDeque<Query>,
    /// Each command buffer signals its serial number when its work is done,
    /// which shows up well before its status says Completed.
    finished: Retained<ProtocolObject<dyn MTLSharedEvent>>,
    pipelines: HashMap<Vec<u32>, Option<Pipeline>>,
    /// `sample_tex`, linked into every fragment shader, and
    /// `sample_tex_grad`, linked into those that call it.
    samplers: [Retained<ProtocolObject<dyn MTLFunction>>; 2],
    /// Built on first use; None inside if it failed.
    fill_pipeline: Option<Option<ComputePipeline>>,
    pub(super) kernels: Option<Option<super::metal_2d::Kernels>>,
    /// Holds the source of a 2D copy onto itself.
    pub(super) scratch: Option<Buffer>,
    pub(super) batch: Option<Batch>,
    /// Committed command buffers, oldest first, with their serial numbers.
    pub(super) inflight: std::collections::VecDeque<Inflight>,
    committed: u64,
    completed: u64,
    free: Vec<Arena>,
    /// The fewest free arenas since the last ones were given back.
    spare: usize,
    draws: u64,
    fallbacks: u64,
    waits: u64,
    /// Time spent in those waits.
    waited: std::time::Duration,
    /// Kicks that waited because MAX_INFLIGHT command buffers were queued.
    throttles: u64,
    /// Seconds the GPU spent running finished command buffers.
    gpu_seconds: f64,
    /// Seconds spent building pipelines.
    compile_seconds: f64,
    textures: TexCache,
    /// False to decode every texture on the CPU, for comparison.
    native_textures: bool,
    /// False to run every vertex program on the CPU, for comparison.
    gpu_vertices: bool,
    vertex_draws: u64,
}

// The Metal objects are only touched while the card's owner holds it.
unsafe impl Send for MetalR3d {}

/// Waits for submitted work, which writes VRAM that the owner frees next.
impl Drop for MetalR3d {
    fn drop(&mut self) {
        self.sync();
    }
}

fn bytes_of<T>(v: &T) -> &[u8] {
    unsafe { std::slice::from_raw_parts((v as *const T).cast::<u8>(), size_of::<T>()) }
}

pub(super) fn words_of(v: &[u32]) -> &[u8] {
    unsafe { std::slice::from_raw_parts(v.as_ptr().cast::<u8>(), v.len() * 4) }
}

fn vectors_of(v: &[[f32; 4]]) -> &[u8] {
    unsafe { std::slice::from_raw_parts(v.as_ptr().cast::<u8>(), size_of_val(v)) }
}

fn slice_bytes(v: &[u64]) -> &[u8] {
    unsafe { std::slice::from_raw_parts(v.as_ptr().cast::<u8>(), v.len() * 8) }
}

fn resource_id(id: MTLResourceID) -> u64 {
    unsafe { std::mem::transmute(id) }
}

impl MetalR3d {
    /// Wraps `vram`, which must be page aligned and stay put, for drawing.
    pub fn new(vram: &mut [u8]) -> Option<Self> {
        let device = MTLCreateSystemDefaultDevice()?;
        if !device.areRasterOrderGroupsSupported() {
            return None;
        }
        let queue = device.newCommandQueue()?;
        let ptr = NonNull::new(vram.as_mut_ptr().cast::<c_void>())?;
        let vram_buf =
            unsafe { device.newBufferWithBytesNoCopy_length_options_deallocator(ptr, vram.len(), MTLResourceOptions::StorageModeShared, None) }?;
        let counter = device.newBufferWithLength_options(4 * ZPASS_SLOTS, MTLResourceOptions::StorageModeShared)?;
        let finished = device.newSharedEvent()?;
        let textures = match device.newLibraryWithSource_options_error(&NSString::from_str(msl::TEXTURES), None) {
            Ok(l) => l,
            Err(e) => {
                eprintln!("radeon: MSL error in the texture library: {}", e.localizedDescription());
                return None;
            }
        };
        let function = |name| textures.newFunctionWithName(&NSString::from_str(name));
        let samplers = [function("sample_tex")?, function("sample_tex_grad")?];
        Some(MetalR3d {
            device,
            queue,
            vram: vram_buf,
            vram_len: vram.len(),
            counter,
            slot: 0,
            chain: vec![0],
            carried: 0,
            queries: Default::default(),
            finished,
            pipelines: HashMap::new(),
            samplers,
            fill_pipeline: None,
            kernels: None,
            scratch: None,
            batch: None,
            inflight: Default::default(),
            committed: 0,
            completed: 0,
            free: Vec::new(),
            spare: 0,
            draws: 0,
            fallbacks: 0,
            waits: 0,
            waited: Default::default(),
            throttles: 0,
            gpu_seconds: 0.0,
            compile_seconds: 0.0,
            textures: TexCache::new(),
            native_textures: std::env::var("PCSLOP_TEX").as_deref() != Ok("decode"),
            gpu_vertices: std::env::var("PCSLOP_VS").as_deref() != Ok("cpu"),
            vertex_draws: 0,
        })
    }

    /// The pipeline for a fragment program and the back end state it is
    /// compiled for (`msl::Backend`), built from MSL the first time. The key
    /// holds only the instructions the program runs, as the MSL does:
    /// drivers leave stale words in the slots around a program, and keying
    /// on them built a new pipeline for every combination.
    fn pipeline(&mut self, r: &Raster, slots: &[usize]) -> Option<Pipeline> {
        let backend = msl::Backend::new(r);
        let mut key = pipeline_key(&r.us, slots, r.perspective);
        key.extend(backend.key());
        key.extend(r.rs.specials().iter().map(|&(s, what)| {
            let code = match what {
                Colour::Position => 1,
                Colour::Signed(mask) => 2 + mask,
                _ => 0,
            };
            (s as u32) << 5 | code
        }));
        if let Some(p) = self.pipelines.get(&key) {
            return p.clone();
        }
        if self.pipelines.len() >= MAX_PIPELINES {
            self.pipelines.clear();
        }
        let built = self.build(&msl::shader(&r.us, &r.rs.specials(), slots, r.perspective, &backend));
        if built.is_none() {
            eprintln!("radeon: Metal pipeline failed; drawing on the CPU instead");
        }
        self.pipelines.insert(key, built.clone());
        built
    }

    /// The pipeline for a draw whose vertices `vs` describes, keyed like
    /// `pipeline` plus the vertex state.
    fn vs_pipeline(&mut self, r: &Raster, slots: &[usize], vs: &VsDesc) -> Option<Pipeline> {
        let backend = msl::Backend::new(r);
        let mut key = pipeline_key(&r.us, slots, r.perspective);
        key.extend(backend.key());
        key.push(u32::MAX);
        key.extend(vs.key());
        if let Some(p) = self.pipelines.get(&key) {
            return p.clone();
        }
        if self.pipelines.len() >= MAX_PIPELINES {
            self.pipelines.clear();
        }
        let built = self.build(&msl::shader_gpu(&r.us, slots, r.perspective, &backend, vs));
        if built.is_none() {
            eprintln!("radeon: Metal vertex pipeline failed; running vertices on the CPU instead");
        }
        self.pipelines.insert(key, built.clone());
        built
    }

    fn build(&mut self, src: &str) -> Option<Pipeline> {
        let start = std::time::Instant::now();
        let p = self.build_inner(src);
        self.compile_seconds += start.elapsed().as_secs_f64();
        if let Ok(dir) = std::env::var("PCSLOP_MSL_DUMP") {
            let _ = std::fs::write(format!("{dir}/{}.metal", self.pipelines.len()), src);
        }
        p
    }

    fn build_inner(&self, src: &str) -> Option<Pipeline> {
        let lib = match self.device.newLibraryWithSource_options_error(&NSString::from_str(src), None) {
            Ok(l) => l,
            Err(e) => {
                eprintln!("radeon: MSL error: {}", e.localizedDescription());
                return None;
            }
        };
        let vs = lib.newFunctionWithName(&NSString::from_str("vs"))?;
        let fs = lib.newFunctionWithName(&NSString::from_str("fs"))?;
        let desc = MTLRenderPipelineDescriptor::new();
        desc.setVertexFunction(Some(&vs));
        desc.setFragmentFunction(Some(&fs));
        let count = if src.contains(" sample_tex_grad(u.tex") { 2 } else { 1 };
        let linked = MTLLinkedFunctions::new();
        linked.setPrivateFunctions(Some(&NSArray::from_retained_slice(&self.samplers[..count])));
        desc.setFragmentLinkedFunctions(Some(&linked));
        desc.setRasterSampleCount(1);
        match self.device.newRenderPipelineStateWithDescriptor_error(&desc) {
            Ok(p) => Some(p),
            Err(e) => {
                eprintln!("radeon: pipeline error: {}", e.localizedDescription());
                None
            }
        }
    }

    fn arena(&mut self) -> Option<Arena> {
        let free = self.free.pop();
        self.spare = self.spare.min(self.free.len());
        if free.is_some() {
            return free;
        }
        let buf = self.device.newBufferWithLength_options(ARENA_SIZE, MTLResourceOptions::StorageModeShared)?;
        Some(Arena { buf, used: 0, dirty: Vec::new(), reads: Vec::new(), keep: Vec::new() })
    }

    pub(super) fn open(&mut self) -> Option<&mut Batch> {
        if self.batch.is_none() {
            let cmd = self.queue.commandBuffer()?;
            let arena = self.arena()?;
            self.batch = Some(Batch { cmd, enc: None, compute: None, arena, written: Vec::new(), opened: std::time::Instant::now() });
        }
        self.batch.as_mut()
    }

    fn encoder(batch: &mut Batch) -> Option<Retained<ProtocolObject<dyn MTLRenderCommandEncoder>>> {
        if batch.enc.is_none() {
            let pass = MTLRenderPassDescriptor::renderPassDescriptor();
            pass.setRenderTargetWidth(TARGET);
            pass.setRenderTargetHeight(TARGET);
            pass.setDefaultRasterSampleCount(1);
            batch.end_encoders();
            batch.enc = Some(batch.cmd.renderCommandEncoderWithDescriptor(&pass)?);
            batch.written.clear();
        }
        batch.enc.clone()
    }

    /// The pipeline for a draw, or None if the CPU must draw it.
    fn prepare_inner(&mut self, r: &Raster, cap: &Captured) -> Option<Pipeline> {
        if cap.slots.len() > MAX_SLOTS || !self.textures_fit(r) {
            self.fallbacks += 1;
            return None;
        }
        let p = self.pipeline(r, &cap.slots);
        if p.is_none() {
            self.fallbacks += 1;
        }
        p
    }

    /// Queues the captured triangles of a draw.
    fn draw_inner(&mut self, r: &Raster, cap: &Captured, pipeline: &Pipeline) {
        let [x0, y0, x1, y1] = r.bounds();
        if cap.vertices == 0 || x0 > x1 || y0 > y1 {
            return;
        }
        let stride = cap.stride();
        let per_chunk = ((ARENA_SIZE / 2) / (stride * 4) / 3 * 3).max(3);
        for chunk in cap.floats.chunks(per_chunk * stride) {
            self.draw_chunk(r, chunk, chunk.len() / stride, pipeline, [x0, y0, x1, y1]);
        }
    }

    fn draw_chunk(&mut self, r: &Raster, floats: &[f32], vertices: usize, pipeline: &Pipeline, bounds: [i32; 4]) {
        let floats: &[u8] = unsafe { std::slice::from_raw_parts(floats.as_ptr().cast::<u8>(), floats.len() * 4) };
        self.encode(r, pipeline, bounds, &[], floats.len(), |enc, arena| {
            let vb = arena.put(floats)?;
            enc.setCullMode(MTLCullMode::None);
            unsafe {
                enc.setVertexBuffer_offset_atIndex(Some(&arena.buf), vb, 0);
                enc.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::Triangle, 0, vertices);
            }
            Some(())
        });
    }

    /// Queues a draw of `r`'s fragment state with `pipeline`: `emit` puts
    /// the vertex data, `vertex_bytes` at most, in the arena and draws.
    /// `vertex_reads` are the VRAM ranges the vertex stage reads.
    fn encode(
        &mut self,
        r: &Raster,
        pipeline: &Pipeline,
        [x0, y0, x1, y1]: [i32; 4],
        vertex_reads: &[(usize, usize)],
        vertex_bytes: usize,
        emit: impl FnOnce(&ProtocolObject<dyn MTLRenderCommandEncoder>, &mut Arena) -> Option<()>,
    ) {
        let mut u = self.uniforms(r);
        let reads: Vec<(usize, usize)> = r
            .textures
            .iter()
            .filter_map(|t| match (t, t.as_ref().map(|t| &t.mem)) {
                (Some(t), Some(TexMem::Vram(o))) => Some((*o, o + t.span())),
                _ => None,
            })
            .chain(vertex_reads.iter().copied())
            .collect();
        let writes: Vec<(usize, usize)> = r
            .colour
            .iter()
            .map(|cb| {
                let bpp = cb.layout.bytes();
                (cb.offset + y0 as usize * cb.pitch * bpp, cb.offset + (y1 as usize + 1) * cb.pitch * bpp)
            })
            .chain(r.depth.iter().map(|d| {
                let bpp = if d.z16 { 2 } else { 4 };
                (d.offset + y0 as usize * d.pitch * bpp, d.offset + (y1 as usize + 1) * d.pitch * bpp)
            }))
            .collect();
        let (images, samplers, sampled) = self.texture_images(r, &mut u);
        let consts = r.us.msl_consts();
        let need = vertex_bytes + size_of::<Uniforms>() + 8 * (images.len() + samplers.len()) + size_of_val(&consts[..]) + 7 * ALIGN;
        if self.batch.as_ref().is_some_and(|b| b.arena.used + need > ARENA_SIZE) {
            self.kick();
        }
        let counter = self.counter.clone();
        let counter_at = 4 * self.slot;
        let vram = self.vram.clone();
        let Some(batch) = self.open() else { return };
        let Some(ub) = batch.arena.put(bytes_of(&u)) else { return };
        let ids: Vec<u64> = images.iter().map(|t| resource_id(t.gpuResourceID())).collect();
        let Some(tb) = batch.arena.put(slice_bytes(&ids)) else { return };
        let Some(sb) = batch.arena.put(slice_bytes(&samplers)) else { return };
        let Some(fc) = batch.arena.put(vectors_of(&consts)) else { return };
        if reads.iter().any(|&(a, b)| batch.written.iter().any(|&(c, d)| a < d && c < b))
            && let Some(enc) = batch.enc.take()
        {
            enc.endEncoding();
        }
        let Some(enc) = Self::encoder(batch) else { return };
        writes.iter().for_each(|&w| batch.arena.note_write(w));
        sampled.iter().chain(vertex_reads).for_each(|&r| batch.arena.note_read(r));
        batch.written.extend(writes);
        let arena = batch.arena.buf.clone();
        enc.setRenderPipelineState(pipeline);
        unsafe {
            enc.setFragmentBuffer_offset_atIndex(Some(&vram), 0, 0);
            enc.setFragmentBuffer_offset_atIndex(Some(&arena), ub, 3);
            enc.setFragmentBuffer_offset_atIndex(Some(&counter), counter_at, 4);
            enc.setFragmentBuffer_offset_atIndex(Some(&arena), tb, 5);
            enc.setFragmentBuffer_offset_atIndex(Some(&arena), sb, 6);
            enc.setFragmentBuffer_offset_atIndex(Some(&arena), fc, 7);
            if !images.is_empty() {
                let refs: Vec<NonNull<ProtocolObject<dyn MTLResource>>> =
                    images.iter().map(|t| NonNull::from(ProtocolObject::<dyn MTLResource>::from_ref(&**t))).collect();
                enc.useResources_count_usage_stages(
                    NonNull::new(refs.as_ptr().cast_mut()).unwrap(),
                    refs.len(),
                    MTLResourceUsage::Read,
                    MTLRenderStages::Fragment,
                );
            }
        }
        batch.arena.keep.extend(images);
        enc.setViewport(MTLViewport { originX: 0.0, originY: 0.0, width: TARGET as f64, height: TARGET as f64, znear: 0.0, zfar: 1.0 });
        enc.setScissorRect(MTLScissorRect { x: x0 as usize, y: y0 as usize, width: (x1 - x0 + 1) as usize, height: (y1 - y0 + 1) as usize });
        enc.setDepthClipMode(MTLDepthClipMode::Clamp);
        if emit(&enc, &mut batch.arena).is_some() {
            self.draws += 1;
            self.submit_when_due();
        }
    }

    /// Submits the open command buffer once it has collected for a while,
    /// if few enough others wait.
    pub(super) fn submit_when_due(&mut self) {
        let due = self.batch.as_ref().is_some_and(|b| b.opened.elapsed() >= SUBMIT_AFTER);
        if due && self.completed_inner() + (MAX_INFLIGHT as u64 / 2) > self.committed {
            self.kick();
        }
    }

    /// Queues a draw whose vertices the GPU fetches and shades. False if
    /// the CPU must run its vertices instead.
    fn draw_vertices_inner(&mut self, r: &Raster, slots: &[usize], vs: &VsDesc, job: &VertexJob) -> bool {
        let words = job.indices.len()
            + job.immediate.len()
            + job.consts.len()
            + job
                .arrays
                .iter()
                .map(|(a, _)| match a {
                    ArraySrc::Copy { data, .. } => data.len(),
                    ArraySrc::Vram(_) => 0,
                })
                .sum::<usize>();
        let bytes = 4 * words + size_of::<super::vsgen::VsUniforms>() + (job.arrays.len() + 4) * ALIGN;
        if slots.len() > MAX_SLOTS || bytes > ARENA_SIZE / 2 {
            return false;
        }
        if !self.textures_fit(r) {
            return false;
        }
        let Some(pipeline) = self.vs_pipeline(r, slots, vs) else { return false };
        self.vertex_draws += 1;
        let [x0, y0, x1, y1] = r.bounds();
        if job.cull & 3 == 3 || job.indices.is_empty() || x0 > x1 || y0 > y1 {
            return true;
        }
        let vram = self.vram.clone();
        let vram_dwords = (self.vram_len / 4) as i32;
        self.encode(r, &pipeline, [x0, y0, x1, y1], &job.reads, bytes, |enc, arena| {
            let ib = arena.put(words_of(&job.indices))?;
            let mut vu = job.uniforms;
            if !job.immediate.is_empty() {
                vu.imm_base = (arena.put(words_of(&job.immediate))? / 4) as u32;
            }
            for (a, (src, stride)) in job.arrays.iter().enumerate() {
                vu.arrays[a] = match src {
                    ArraySrc::Vram(at) => [0, *at as i32, *stride as i32, vram_dwords],
                    ArraySrc::Copy { data, first } => {
                        let at = (arena.put(words_of(data))? / 4) as i32;
                        [1, at - (*first * *stride) as i32, *stride as i32, at + data.len() as i32]
                    }
                };
            }
            let cb = arena.put(words_of(&job.consts))?;
            let ub = arena.put(bytes_of(&vu))?;
            let front = if job.cull & 4 == 0 { MTLWinding::CounterClockwise } else { MTLWinding::Clockwise };
            enc.setFrontFacingWinding(front);
            enc.setCullMode(match job.cull & 3 {
                1 => MTLCullMode::Front,
                2 => MTLCullMode::Back,
                _ => MTLCullMode::None,
            });
            unsafe {
                enc.setVertexBuffer_offset_atIndex(Some(&vram), 0, 0);
                enc.setVertexBuffer_offset_atIndex(Some(&arena.buf), 0, 1);
                enc.setVertexBuffer_offset_atIndex(Some(&arena.buf), ub, 2);
                enc.setVertexBuffer_offset_atIndex(Some(&arena.buf), cb, 3);
                enc.drawIndexedPrimitives_indexCount_indexType_indexBuffer_indexBufferOffset(
                    MTLPrimitiveType::Triangle,
                    job.indices.len(),
                    MTLIndexType::UInt32,
                    &arena.buf,
                    ib,
                );
            }
            Some(())
        });
        true
    }

    /// Runs every vertex program on the CPU when false.
    #[cfg(test)]
    pub fn set_gpu_vertices(&mut self, on: bool) {
        self.gpu_vertices = on;
    }

    pub fn gpu_vertices(&self) -> bool {
        self.gpu_vertices
    }

    /// Draws whose vertices the GPU shaded.
    pub fn vertex_draws(&self) -> u64 {
        self.vertex_draws
    }

    /// Whether every texture of `r` fits in a draw's tables.
    fn textures_fit(&self, r: &Raster) -> bool {
        r.textures.iter().flatten().all(|t| metal_tex::plan(t, self.vram_len, self.native_textures).is_some())
    }

    /// Points the descriptors of `r`'s textures at their images and
    /// samplers, and returns the images and sampler handles the draw's
    /// tables list, and the VRAM ranges the GPU samples in place. Copies of VRAM that queued draws still write wait for
    /// them first.
    fn texture_images(&mut self, r: &Raster, u: &mut Uniforms) -> (Vec<MetalTexture>, Vec<u64>, Vec<(usize, usize)>) {
        let (mut images, mut samplers, mut sampled) = (Vec::new(), Vec::new(), Vec::new());
        for (i, t) in r.textures.iter().enumerate() {
            let Some(t) = t else { continue };
            let Some(plan) = metal_tex::plan(t, self.vram_len, self.native_textures) else { continue };
            if let metal_tex::Origin::Vram(base) = plan.key.origin
                && plan.key.image != metal_tex::Image::Alias
                && self.writes_pending(base, base + plan.key.span)
            {
                self.wait_all();
                self.textures.invalidate();
            }
            let pair = [false, true].map(|linear| self.textures.sampler(&self.device, plan.sampler, linear));
            let [Some(near), Some(lin)] = pair else { continue };
            let vram = unsafe { std::slice::from_raw_parts(self.vram.contents().as_ptr().cast::<u8>(), self.vram_len) };
            self.textures.manual += plan.manual as u64;
            let Some(imgs) = self.textures.images(&self.device, &self.vram, vram, t, &plan.key) else { continue };
            if let (metal_tex::Origin::Vram(base), metal_tex::Image::Alias) = (plan.key.origin, plan.key.image) {
                sampled.push((base, base + plan.key.span));
            }
            let d = &mut u.tex[i];
            d.first = images.len() as u32;
            d.layers = plan.key.layers;
            d.map = plan.map;
            d.manual = plan.manual as u32;
            d.gamma = t.gamma as u32;
            d.sampler = samplers.len() as u32;
            images.extend(imgs.iter().cloned());
            samplers.push(resource_id(near.gpuResourceID()));
            samplers.push(resource_id(lin.gpuResourceID()));
        }
        (images, samplers, sampled)
    }

    /// Notes that VRAM may have changed outside the Metal pipeline.
    pub fn vram_written(&mut self) {
        self.textures.invalidate();
    }

    /// Decodes every texture on the CPU when false.
    #[cfg(test)]
    pub fn set_native_textures(&mut self, on: bool) {
        self.native_textures = on;
    }

    /// Texture binds sampled from native formats and from CPU-decoded
    /// images, binds the shader filtered itself, and copies and decodes
    /// made.
    pub fn texture_stats(&self) -> (u64, u64, u64, u64) {
        let t = &self.textures;
        (t.native, t.decoded, t.manual, t.uploads)
    }

    fn uniforms(&self, r: &Raster) -> Uniforms {
        let mut u = Uniforms {
            consts: [[0.0; 4]; 32],
            tex: [TexDesc::default(); 16],
            cb: [ColourDesc::default(); 4],
            constant_colour: r.constant,
            ncb: r.colour.len().min(4) as u32,
            has_depth: r.depth.is_some() as u32,
            depth_base: r.depth.map_or(0, |d| d.offset as u32),
            depth_pitch: r.depth.map_or(0, |d| d.pitch as u32),
            z16: r.depth.is_some_and(|d| d.z16) as u32,
            zb_cntl: r.zb_cntl,
            cb_clear: r.cb_clear.is_some() as u32,
            cb_clear_value: r.cb_clear.unwrap_or(0),
            zs_cntl: r.zs_cntl,
            stencil_ref: r.stencil_ref,
            depth_scale: r.depth_scale,
            depth_bias: r.depth_offset,
            clips: [0; 16],
            clip_rule: r.clip_rule,
            alpha_func: r.alpha_func,
            alpha_ref: r.alpha_ref.unwrap_or(0.0),
            vram_size: self.vram_len as u32,
            fog: r.fog,
            fog_factor: r.fog_factor,
            fog_colour: r.fog_colour,
            poly: r.poly_offset.1,
        };
        if let Shader::R300(us) = &r.us {
            for (i, c) in us.consts.iter().take(32).enumerate() {
                u.consts[i] = *c;
            }
        }
        for (k, c) in r.clips.iter().enumerate() {
            u.clips[4 * k..4 * k + 4].copy_from_slice(c);
        }
        for (i, cb) in r.colour.iter().take(4).enumerate() {
            u.cb[i] = ColourDesc { offset: cb.offset as u32, pitch: cb.pitch as u32, pad: [0; 2] };
        }
        for (i, t) in r.textures.iter().enumerate() {
            let Some(t) = t else { continue };
            let d = &mut u.tex[i];
            d.enabled = 1;
            d.width = t.width;
            d.height = t.height;
            d.nlevels = t.levels.len().min(12) as u32;
            d.filter = t.filter;
            d.border = t.border;
            d.kind = t.kind;
            d.depth = t.depth;
        }
        u
    }

    fn fill_pipeline(&mut self) -> Option<ComputePipeline> {
        if self.fill_pipeline.is_none() {
            let built = (|| {
                let lib = self.device.newLibraryWithSource_options_error(&NSString::from_str(FILL_MSL), None).ok()?;
                let f = lib.newFunctionWithName(&NSString::from_str("fill"))?;
                self.device.newComputePipelineStateWithFunction_error(&f).ok()
            })();
            if built.is_none() {
                eprintln!("radeon: Metal fill pipeline failed; filling on the CPU instead");
            }
            self.fill_pipeline = Some(built);
        }
        self.fill_pipeline.clone().flatten()
    }

    /// Queues a write of `value` into each `bpp`-byte pixel of `f`, after
    /// the draws queued so far. False if the CPU must do it.
    fn fill_inner(&mut self, f: Fill, bpp: usize, value: u32) -> bool {
        let Some(pipeline) = self.fill_pipeline() else { return false };
        let vram = self.vram.clone();
        let Some(batch) = self.open() else { return false };
        batch.end_encoders();
        let Some(enc) = batch.cmd.computeCommandEncoder() else { return false };
        batch.arena.note_write((f.offset, f.offset + (f.rows.max(1) - 1) * f.stride + f.width));
        let args = FillArgs { offset: f.offset as u32, stride: f.stride as u32, bpp: bpp as u32, value };
        enc.setComputePipelineState(&pipeline);
        unsafe {
            enc.setBuffer_offset_atIndex(Some(&vram), 0, 0);
            enc.setBytes_length_atIndex(NonNull::from(&args).cast(), size_of::<FillArgs>(), 1);
        }
        let grid = MTLSize { width: f.width / bpp, height: f.rows, depth: 1 };
        enc.dispatchThreads_threadsPerThreadgroup(grid, MTLSize { width: 64, height: 1, depth: 1 });
        enc.endEncoding();
        true
    }

    /// True if queued or running work writes VRAM between `start` and `end`.
    pub fn writes_pending(&mut self, start: usize, end: usize) -> bool {
        self.completed();
        let hit = |a: &Arena| a.dirty.iter().any(|&(s, e)| s < end && start < e);
        self.batch.as_ref().is_some_and(|b| hit(&b.arena)) || self.inflight.iter().any(|(_, a, _)| hit(a))
    }

    /// True while draws are queued or running.
    pub fn busy(&self) -> bool {
        self.batch.is_some() || !self.inflight.is_empty()
    }

    pub fn pipelines(&self) -> usize {
        self.pipelines.len()
    }

    /// Milliseconds spent building pipelines.
    pub fn compile_ms(&self) -> u64 {
        (self.compile_seconds * 1000.0) as u64
    }

    /// Milliseconds the GPU spent on finished work.
    pub fn gpu_ms(&self) -> u64 {
        (self.gpu_seconds * 1000.0) as u64
    }

    pub fn throttles(&self) -> u64 {
        self.throttles
    }

    pub fn committed(&self) -> u64 {
        self.committed
    }

    /// The serial number of the last command buffer whose work has finished,
    /// though Metal may not have retired it yet. Cheap enough for every
    /// register write: it autoreleases nothing.
    pub fn finished(&self) -> u64 {
        self.completed.max(self.finished.signaledValue())
    }

    /// Time the CPU waited for Metal to finish everything queued.
    pub fn waited(&self) -> std::time::Duration {
        self.waited
    }

    pub fn stats(&self) -> (u64, u64, u64) {
        (self.draws, self.fallbacks, self.waits)
    }

    /// Submits the queued draws without waiting for them and returns the
    /// serial number of the last command buffer submitted.
    fn kick_inner(&mut self) -> u64 {
        if let Some(mut b) = self.batch.take() {
            b.end_encoders();
            b.cmd.encodeSignalEvent_value(ProtocolObject::from_ref(&*self.finished), self.committed + 1);
            b.cmd.commit();
            self.committed += 1;
            self.inflight.push_back((b.cmd, b.arena, self.committed));
            if self.committed.is_multiple_of(TRIM_EVERY) {
                self.free.drain(..self.spare);
                self.spare = self.free.len();
            }
        }
        while self.inflight.len() > MAX_INFLIGHT {
            let (cmd, arena, serial) = self.inflight.pop_front().unwrap();
            self.throttles += 1;
            cmd.waitUntilCompleted();
            self.retire(&cmd, arena, serial);
        }
        self.committed
    }

    fn retire(&mut self, cmd: &ProtocolObject<dyn MTLCommandBuffer>, mut arena: Arena, serial: u64) {
        if let Some(e) = cmd.error() {
            eprintln!("radeon: Metal command buffer failed: {}", e.localizedDescription());
        }
        arena.used = 0;
        arena.dirty.clear();
        arena.reads.clear();
        arena.keep.clear();
        let (start, end) = (cmd.GPUStartTime(), cmd.GPUEndTime());
        if end > start && start > 0.0 {
            self.gpu_seconds += end - start;
        }
        if self.free.len() <= MAX_INFLIGHT {
            self.free.push(arena);
        }
        self.completed = serial;
    }

    /// The serial number of the last command buffer that has finished,
    /// without waiting.
    fn completed_inner(&mut self) -> u64 {
        while let Some((cmd, _, _)) = self.inflight.front() {
            if !matches!(cmd.status(), MTLCommandBufferStatus::Completed | MTLCommandBufferStatus::Error) {
                break;
            }
            let (cmd, arena, serial) = self.inflight.pop_front().unwrap();
            self.retire(&cmd, arena, serial);
        }
        self.completed
    }

    /// Submits the queued draws and waits for every draw to finish.
    fn wait_all(&mut self) {
        self.kick();
        if self.inflight.is_empty() {
            return;
        }
        self.waits += 1;
        let start = std::time::Instant::now();
        while let Some((cmd, arena, serial)) = self.inflight.pop_front() {
            cmd.waitUntilCompleted();
            self.retire(&cmd, arena, serial);
        }
        self.waited += start.elapsed();
    }

    /// Submits the queued draws, waits for every draw to finish, and returns
    /// how many pixels passed the depth and stencil tests since the last
    /// call or `zpass_restart`.
    fn sync_inner(&mut self) -> u32 {
        self.wait_all();
        let n = self.chain_value();
        if n != 0 || self.chain.len() > 1 {
            self.zpass_restart();
        }
        n
    }

    fn slot_value(&self, slot: usize) -> u32 {
        unsafe { self.counter.contents().as_ptr().cast::<u32>().add(slot).read_volatile() }
    }

    fn chain_value(&self) -> u32 {
        self.chain.iter().fold(self.carried, |n, &s| n.wrapping_add(self.slot_value(s)))
    }

    /// Moves draws to a fresh counter slot. Slots are reused only after
    /// everything that counts into them has finished.
    fn next_slot(&mut self) {
        self.slot = (self.slot + 1) % ZPASS_SLOTS;
        if self.slot == 0 {
            self.wait_all();
            self.carried = self.chain_value();
            self.chain.clear();
            let values: Vec<u32> = self.queries.iter().map(|q| q.slots.iter().fold(q.base, |n, &s| n.wrapping_add(self.slot_value(s)))).collect();
            for (q, v) in self.queries.iter_mut().zip(values) {
                q.base = v;
                q.slots.clear();
            }
        }
        unsafe { self.counter.contents().as_ptr().cast::<u32>().add(self.slot).write_volatile(0) };
        self.chain.push(self.slot);
    }

    /// ZB_ZPASS_DATA was written: draws from now on count from its value.
    pub fn zpass_restart(&mut self) {
        self.carried = 0;
        self.chain.clear();
        self.next_slot();
    }

    /// ZB_ZPASS_ADDR was written: `base`, the occlusion count register,
    /// plus what the draws queued so far pass goes to `addr` once they
    /// have finished.
    pub fn zpass_query(&mut self, addr: u32, base: u32) {
        let serial = self.kick();
        self.queries.push_back(Query { serial, addr, base: base.wrapping_add(self.carried), slots: self.chain.clone() });
        self.next_slot();
    }

    /// The address and value of each query whose draws finished by
    /// command buffer `done`, oldest first.
    pub fn zpass_done(&mut self, done: u64) -> Vec<(u32, u32)> {
        let mut out = Vec::new();
        while let Some(q) = self.queries.front() {
            if q.serial > done {
                break;
            }
            out.push((q.addr, q.slots.iter().fold(q.base, |n, &s| n.wrapping_add(self.slot_value(s)))));
            self.queries.pop_front();
        }
        out
    }

    pub fn zpass_pending(&self) -> bool {
        !self.queries.is_empty()
    }

    /// The command buffer the oldest query waiting to be written waits for.
    pub fn zpass_oldest(&self) -> Option<u64> {
        self.queries.front().map(|q| q.serial)
    }

    /// Drops the queries waiting for draws, for a reset or a loaded state.
    pub fn zpass_forget(&mut self) {
        self.queries.clear();
    }
}

/// Metal returns autoreleased objects (command buffers, encoders, pass
/// descriptors). The command processor thread has no run loop to drain them,
/// so every entry point runs in its own pool; without one, each command
/// buffer and the commands encoded into it lived until the thread exited.
impl MetalR3d {
    pub fn prepare(&mut self, r: &Raster, cap: &Captured) -> Option<Pipeline> {
        autoreleasepool(|_| self.prepare_inner(r, cap))
    }

    pub fn draw(&mut self, r: &Raster, cap: &Captured, pipeline: &Pipeline) {
        autoreleasepool(|_| self.draw_inner(r, cap, pipeline))
    }

    pub fn draw_vertices(&mut self, r: &Raster, slots: &[usize], vs: &VsDesc, job: &VertexJob) -> bool {
        autoreleasepool(|_| self.draw_vertices_inner(r, slots, vs, job))
    }

    pub fn fill(&mut self, f: Fill, bpp: usize, value: u32) -> bool {
        autoreleasepool(|_| self.fill_inner(f, bpp, value))
    }

    pub fn kick(&mut self) -> u64 {
        autoreleasepool(|_| self.kick_inner())
    }

    pub fn completed(&mut self) -> u64 {
        autoreleasepool(|_| self.completed_inner())
    }

    pub fn sync(&mut self) -> u32 {
        autoreleasepool(|_| self.sync_inner())
    }
}

pub(crate) fn pipeline_key(us: &Shader, slots: &[usize], perspective: bool) -> Vec<u32> {
    let mut key = vec![perspective as u32, slots.len() as u32];
    key.extend(slots.iter().map(|&s| s as u32));
    key.extend(us.key());
    key
}
