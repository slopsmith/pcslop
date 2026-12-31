//! Draws with Metal. The GPU fetches and shades the vertices, reading them
//! from VRAM or from copies in an arena, rasterizes, and runs fragment
//! programs that also do depth, stencil and blending themselves.
//!
//! A surface with rows is a pair of attachments of a render pass: integer
//! textures over VRAM, so depth, stencil and color keep the card's own
//! formats and stay in tile memory while a pass lasts. Other surfaces are
//! read and written in VRAM by the fragment program, in raster order.
//!
//! Drawing collects in a batch, two command buffers of which the first has
//! texture copies that may run ahead. A batch is submitted when it has been
//! open for a while or something waits for it.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::c_void;
use std::hash::BuildHasherDefault;
use std::ptr::NonNull;
use std::sync::Arc;
use std::time::{Duration, Instant};

use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_foundation::{NSArray, NSString};
use objc2_metal::*;

use crate::context::{ATTRIBUTES, Context, Source, dirty};
use crate::methods::*;
use crate::metal_tex::{FastMap, Fx, Gpu, LINEAR_ALIGN, Textures, UnitTable, functions, library};
use crate::msl::{self, Access, FragmentKey, Input, Thin, VertexKey};
use crate::prims::{self, Fill};
use crate::ps::{PsState, PsValues};
use crate::raster::{culled, front_clockwise, is_polygon, line_width, perspective};
use crate::target::{Clear, Plane, RopState, RopValues, Surface, WindowClip};
use crate::texture::{Unit, swizzle_masks};
use crate::vertex::{self, Array, arrays, inline_words, kind};
use crate::vp::{self, Instr};
use crate::vs::{Lights, VsState, point_size};
use crate::{Chip, Copy2d, Fill2d, Memory, Stats, Target, WrittenPages};

pub(crate) type Buffer = Retained<ProtocolObject<dyn MTLBuffer>>;
pub(crate) type MetalTexture = Retained<ProtocolObject<dyn MTLTexture>>;
type Pipeline = Retained<ProtocolObject<dyn MTLRenderPipelineState>>;
type ComputePipeline = Retained<ProtocolObject<dyn MTLComputePipelineState>>;
type Function = Retained<ProtocolObject<dyn MTLFunction>>;
type CommandBuffer = Retained<ProtocolObject<dyn MTLCommandBuffer>>;
type RenderEncoder = Retained<ProtocolObject<dyn MTLRenderCommandEncoder>>;
type ComputeEncoder = Retained<ProtocolObject<dyn MTLComputeCommandEncoder>>;
type BlitEncoder = Retained<ProtocolObject<dyn MTLBlitCommandEncoder>>;

/// Bytes a batch may put in its arena, unless one draw needs more.
const ARENA: usize = 32 << 20;
const ALIGN: usize = 64;
/// Batches that may wait for the GPU; one more waits for the oldest.
const MAX_RUNNING: usize = 8;
/// How long a batch collects while the GPU has other work.
const SUBMIT_AFTER: Duration = Duration::from_micros(100);
/// Occlusion counters in a pool.
const COUNTERS: usize = 1 << 12;
/// The rasterizer's coordinate space.
const SPACE: usize = 4096;

pub(crate) fn bytes_of<T: Copy>(v: &T) -> &[u8] {
    unsafe { std::slice::from_raw_parts((v as *const T).cast(), size_of::<T>()) }
}

fn bytes_of_all<T: Copy>(v: &[T]) -> &[u8] {
    unsafe { std::slice::from_raw_parts(v.as_ptr().cast(), size_of_val(v)) }
}

fn overlaps(a: (usize, usize), b: (usize, usize)) -> bool {
    a.0 < b.1 && b.0 < a.1
}

/// Memory for what a batch's commands read, and what they touch in VRAM.
pub(crate) struct Arena {
    buffer: Buffer,
    size: usize,
    used: usize,
    written: Vec<(usize, usize)>,
    read: Vec<(usize, usize)>,
    keep: Vec<MetalTexture>,
}

impl Arena {
    pub fn writes(&self, start: usize, end: usize) -> bool {
        self.written.iter().any(|&r| overlaps(r, (start, end)))
    }

    fn reads(&self, start: usize, end: usize) -> bool {
        self.read.iter().any(|&r| overlaps(r, (start, end)))
    }
}

/// Adds a range unless one of the newest covers it.
fn note(set: &mut Vec<(usize, usize)>, range: (usize, usize)) {
    if range.0 < range.1 && !set.iter().rev().take(8).any(|r| r.0 <= range.0 && range.1 <= r.1) {
        set.push(range);
    }
}

/// A submitted batch.
pub(crate) struct Running {
    commands: [Option<CommandBuffer>; 2],
    pub arena: Arena,
    serial: u64,
}

/// A command buffer and the one encoder that may be open on it.
#[derive(Default)]
struct Stream {
    commands: Option<CommandBuffer>,
    compute: Option<ComputeEncoder>,
    blit: Option<BlitEncoder>,
}

impl Stream {
    fn close(&mut self) {
        if let Some(e) = self.compute.take() {
            e.endEncoding();
        }
        if let Some(e) = self.blit.take() {
            e.endEncoding();
        }
    }
}

/// The surfaces a render pass draws to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct PassKey {
    color: Option<(Plane, usize)>,
    zeta: Option<(Plane, usize)>,
    width: u32,
    height: u32,
    /// With attachments. Without them the pass is for any surface.
    tile: bool,
}

struct Pass {
    key: PassKey,
    /// Values that fill the attachments when the pass begins.
    clears: [Option<u32>; 2],
    /// Which attachments changed. Only those go back to shared memory.
    drawn: [bool; 2],
    encoder: Option<RenderEncoder>,
    /// VRAM this pass writes. Whoever reads it needs a new pass.
    written: Vec<(usize, usize)>,
    resident: HashSet<u64, BuildHasherDefault<Fx>>,
    pipeline: Option<(u32, u32)>,
    scissor: Option<[u32; 4]>,
}

pub(crate) struct Batch {
    pub serial: u64,
    vram: Buffer,
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    early: Stream,
    main: Stream,
    pass: Option<Pass>,
    arena: Arena,
    /// The textures of the draw being prepared.
    pub bound: Vec<(u64, MetalTexture)>,
    opened: Instant,
    /// The CPU's own data lies next to the surfaces.
    shared: bool,
}

impl Batch {
    pub fn arena(&self) -> Buffer {
        self.arena.buffer.clone()
    }

    /// Room in the arena. None if it is full.
    pub fn space(&mut self, bytes: usize) -> Option<(usize, &mut [u8])> {
        let at = self.arena.used.next_multiple_of(ALIGN);
        if at + bytes > self.arena.size {
            return None;
        }
        self.arena.used = at + bytes;
        let to = unsafe { self.arena.buffer.contents().as_ptr().cast::<u8>().add(at) };
        Some((at, unsafe { std::slice::from_raw_parts_mut(to, bytes) }))
    }

    pub fn put(&mut self, data: &[u8]) -> Option<usize> {
        let (at, to) = self.space(data.len())?;
        to.copy_from_slice(data);
        Some(at)
    }

    pub fn keep(&mut self, texture: MetalTexture) {
        self.arena.keep.push(texture);
    }

    pub fn note_read(&mut self, range: (usize, usize)) {
        note(&mut self.arena.read, range);
    }

    pub fn writes_queued(&self, start: usize, end: usize) -> bool {
        self.arena.writes(start, end)
    }

    /// An encoder for work that must come after the drawing so far, or else
    /// may run before all of it.
    pub fn compute(&mut self, after: bool) -> Option<ComputeEncoder> {
        self.stream(after, |s, commands| {
            if s.compute.is_none() {
                s.close();
                s.compute = commands.computeCommandEncoder();
            }
            s.compute.clone()
        })
    }

    pub fn blit(&mut self, after: bool) -> Option<BlitEncoder> {
        self.stream(after, |s, commands| {
            if s.blit.is_none() {
                s.close();
                s.blit = commands.blitCommandEncoder();
            }
            s.blit.clone()
        })
    }

    fn stream<T>(&mut self, after: bool, open: impl FnOnce(&mut Stream, &CommandBuffer) -> Option<T>) -> Option<T> {
        if after {
            self.end_pass();
        }
        let s = if after { &mut self.main } else { &mut self.early };
        if s.commands.is_none() {
            s.commands = self.queue.commandBuffer();
        }
        let commands = s.commands.clone()?;
        open(s, &commands)
    }

    fn end_pass(&mut self) {
        let Some(mut pass) = self.pass.take() else { return };
        if pass.encoder.is_none() && pass.clears.iter().any(Option::is_some) {
            self.begin(&mut pass);
        }
        if let Some(e) = pass.encoder {
            if self.shared && pass.key.tile {
                for (i, _) in [pass.key.color, pass.key.zeta].iter().enumerate().filter(|(_, p)| p.is_some()) {
                    let action = if pass.drawn[i] { MTLStoreAction::Store } else { MTLStoreAction::DontCare };
                    unsafe { e.setColorStoreAction_atIndex(action, i) };
                }
            }
            e.endEncoding();
        }
    }

    /// Opens the pass's encoder.
    fn begin(&mut self, pass: &mut Pass) -> Option<RenderEncoder> {
        if let Some(e) = &pass.encoder {
            return Some(e.clone());
        }
        self.main.close();
        if self.main.commands.is_none() {
            self.main.commands = self.queue.commandBuffer();
        }
        let d = MTLRenderPassDescriptor::renderPassDescriptor();
        d.setRenderTargetWidth(pass.key.width as usize);
        d.setRenderTargetHeight(pass.key.height as usize);
        d.setDefaultRasterSampleCount(1);
        if pass.key.tile {
            for (i, (plane, clear)) in [pass.key.color, pass.key.zeta].into_iter().zip(pass.clears).enumerate() {
                let Some((plane, bytes)) = plane else { continue };
                let target = MTLTextureDescriptor::new();
                target.setPixelFormat(integer_format(bytes));
                unsafe {
                    target.setWidth(pass.key.width as usize);
                    target.setHeight(pass.key.height as usize);
                }
                target.setUsage(MTLTextureUsage::RenderTarget);
                target.setResourceOptions(MTLResourceOptions::StorageModeShared);
                let texture = self.vram.newTextureWithDescriptor_offset_bytesPerRow(&target, plane.base, plane.pitch)?;
                let a = unsafe { d.colorAttachments().objectAtIndexedSubscript(i) };
                a.setTexture(Some(&texture));
                a.setStoreAction(if self.shared { MTLStoreAction::Unknown } else { MTLStoreAction::Store });
                a.setLoadAction(if clear.is_some() { MTLLoadAction::Clear } else { MTLLoadAction::Load });
                a.setClearColor(MTLClearColor { red: clear.unwrap_or(0) as f64, green: 0.0, blue: 0.0, alpha: 0.0 });
            }
        }
        let e = self.main.commands.as_ref()?.renderCommandEncoderWithDescriptor(&d)?;
        e.setViewport(MTLViewport { originX: 0.0, originY: 0.0, width: SPACE as f64, height: SPACE as f64, znear: 0.0, zfar: 1.0 });
        e.setDepthClipMode(MTLDepthClipMode::Clamp);
        unsafe {
            e.setVertexBuffer_offset_atIndex(Some(&self.vram), 0, 0);
            e.setVertexBuffer_offset_atIndex(Some(&self.arena.buffer), 0, 1);
            for i in 2..7 {
                e.setVertexBuffer_offset_atIndex(Some(&self.arena.buffer), 0, i);
            }
            e.setFragmentBuffer_offset_atIndex(Some(&self.vram), 0, 0);
            for i in 1..5 {
                e.setFragmentBuffer_offset_atIndex(Some(&self.arena.buffer), 0, i);
            }
        }
        pass.clears = [None; 2];
        pass.encoder = Some(e.clone());
        pass.resident.clear();
        pass.pipeline = None;
        pass.scissor = None;
        Some(e)
    }
}

fn integer_format(bytes: usize) -> MTLPixelFormat {
    match bytes {
        1 => MTLPixelFormat::R8Uint,
        2 => MTLPixelFormat::R16Uint,
        _ => MTLPixelFormat::R32Uint,
    }
}

/// Counters that fragment programs add to.
struct Pool(Buffer);

// Only whole words are read, after the GPU has finished with them.
unsafe impl Send for Pool {}
unsafe impl Sync for Pool {}

#[derive(Clone)]
struct Counter {
    pool: Arc<Pool>,
    index: usize,
}

impl Counter {
    fn value(&self) -> u32 {
        unsafe { self.pool.0.contents().as_ptr().cast::<u32>().add(self.index).read_volatile() }
    }
}

/// Samples counted in batches that may not have finished yet.
#[derive(Clone, Default)]
pub(crate) struct Counted(Vec<Counter>);

impl Counted {
    /// The sum, once the batches have finished.
    pub fn value(&self) -> u32 {
        self.0.iter().fold(0, |n, c| n.wrapping_add(c.value()))
    }
}

/// The counters in use since the last report or reset.
struct Counters {
    pool: Arc<Pool>,
    next: usize,
    /// Each with the last batch that adds to it.
    open: Vec<(Counter, u64)>,
    /// The newest one may take more draws.
    current: bool,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Fetch {
    base: u32,
    stride: u32,
    count: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct VsUniforms {
    arrays: [Fetch; ATTRIBUTES],
    samples: [f32; 2],
    depth_scale: f32,
    clip_min: f32,
    point_size: f32,
    line_width: f32,
    keep: [u32; 2],
    front_clockwise: u32,
    pad: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct PlaneValues {
    base: u32,
    end: u32,
    pitch: u32,
    masks: [u32; 2],
    pad: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct PixelUniforms {
    depth_scale: f32,
    pad: [u32; 3],
    color: PlaneValues,
    zeta: PlaneValues,
}

/// `Rect` in kernels.metal.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Rect {
    src: u32,
    dst: u32,
    src_pitch: u32,
    dst_pitch: u32,
    value: u32,
    mask: u32,
    bytes: u32,
    masks: [u32; 2],
    x: u32,
    y: u32,
    end: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ClearValues {
    rect: [f32; 4],
    color: u32,
    color_mask: u32,
    zeta: u32,
    zeta_mask: u32,
}

/// Where the values of the last draw are in the arena.
#[derive(Clone, Copy, Default)]
struct Places {
    constants: usize,
    lights: usize,
    attrs: usize,
    ps: usize,
    rop: usize,
}

/// The last draw's state, made from its context. A draw makes only the parts
/// again whose registers have changed.
struct Bound {
    context: u64,
    dirty: u32,
    /// The batch whose arena `places` is about.
    batch: u64,
    places: Places,
    surface: Surface,
    polygons: bool,
    fill: Fill,
    points: bool,
    units: [Option<Unit>; 4],
    ps: PsState,
    rop: RopState,
    scissor: [u32; 4],
    depth_range: f32,
    vs: VsState,
    program: u32,
    instructions: Arc<Vec<Instr>>,
    arrays: [Array; ATTRIBUTES],
    vertex: (VertexKey, u32),
    fragment: Option<(FragmentKey, u32)>,
}

/// A number for a decoded program, and its instructions.
type Program = (u32, Arc<Vec<Instr>>);

/// The order in which a draw visits the guest's vertices.
enum Visits<'a> {
    Range(u32, u32),
    List(&'a [u32]),
}

impl Visits<'_> {
    fn len(&self) -> u32 {
        match self {
            Visits::Range(_, n) => *n,
            Visits::List(l) => l.len() as u32,
        }
    }

    fn at(&self, i: u32) -> u32 {
        match self {
            Visits::Range(start, _) => start + i,
            Visits::List(l) => l[i as usize],
        }
    }
}

/// Primitives as Metal takes them.
enum Shape {
    Range(MTLPrimitiveType, u32, u32),
    /// Offset of 32-bit indices in the arena, and how many.
    Indices(MTLPrimitiveType, usize, usize),
    /// Offset and number of `prims::Thin` in the arena.
    Thin(usize, usize),
}

pub(crate) struct Metal {
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    vram: Buffer,
    vram_len: usize,
    /// Vertices in VRAM are read when a draw is queued, not when it runs.
    reads_vertices_early: bool,
    /// Reaches a batch's serial number when its work is done.
    event: Retained<ProtocolObject<dyn MTLSharedEvent>>,
    textures: Textures,
    functions: HashMap<&'static str, Function>,
    kernels: [ComputePipeline; 3],
    batch: Option<Batch>,
    running: VecDeque<Running>,
    submitted: u64,
    free: Vec<Arena>,
    counters: Counters,
    bound: Bound,
    /// Programs by their words.
    programs: FastMap<Vec<[u32; 4]>, Program>,
    vertex_functions: FastMap<VertexKey, u32>,
    fragment_functions: FastMap<FragmentKey, u32>,
    /// All functions, by the numbers above. None if one did not compile.
    built: Vec<Option<Function>>,
    links: Vec<Vec<&'static str>>,
    pipelines: FastMap<(u32, u32, usize, usize), Option<Pipeline>>,
    clears: FastMap<(usize, usize), Option<Pipeline>>,
    scratch: Vec<u32>,
    compiling: Duration,
    gpu_seconds: f64,
    waits: u64,
}

// Metal's objects may be used from any thread; the engine's owner lets only
// one at a time in here.
unsafe impl Send for Metal {}

/// The GPU writes to VRAM, which the owner may free next.
impl Drop for Metal {
    fn drop(&mut self) {
        self.wait_all();
    }
}

fn pool(device: &ProtocolObject<dyn MTLDevice>) -> Option<Arc<Pool>> {
    Some(Arc::new(Pool(device.newBufferWithLength_options(4 * COUNTERS, MTLResourceOptions::StorageModeShared)?)))
}

/// The GPU, if it can run the renderer. The one in a macOS VM cannot.
pub(crate) fn device() -> Option<Retained<ProtocolObject<dyn MTLDevice>>> {
    MTLCreateSystemDefaultDevice().filter(|d| d.supportsFamily(MTLGPUFamily::Apple7))
}

impl Metal {
    /// `vram` must be page aligned and stay where it is.
    pub fn new(vram: &mut [u8], chip: Chip) -> Option<Metal> {
        let device = device()?;
        let queue = device.newCommandQueue()?;
        let start = NonNull::new(vram.as_mut_ptr().cast::<c_void>())?;
        let buffer =
            unsafe { device.newBufferWithBytesNoCopy_length_options_deallocator(start, vram.len(), MTLResourceOptions::StorageModeShared, None) }?;
        let kernels = library(&device, &msl::kernels())?;
        let kernel = |name: &str| {
            let f = kernels.newFunctionWithName(&NSString::from_str(name))?;
            device.newComputePipelineStateWithFunction_error(&f).ok()
        };
        Some(Metal {
            event: device.newSharedEvent()?,
            textures: Textures::new(&device, &kernels)?,
            functions: functions(&device)?,
            kernels: [kernel("copy")?, kernel("fill")?, kernel("clear")?],
            batch: None,
            running: VecDeque::new(),
            submitted: 0,
            free: Vec::new(),
            counters: Counters { pool: pool(&device)?, next: 0, open: Vec::new(), current: false },
            bound: Bound {
                context: 0,
                dirty: dirty::ALL,
                batch: 0,
                places: Places::default(),
                surface: Surface::default(),
                polygons: false,
                fill: Fill::Solid,
                points: false,
                units: [None; 4],
                ps: PsState::default(),
                rop: RopState::default(),
                scissor: [0; 4],
                depth_range: 1.0,
                vs: VsState::default(),
                program: 0,
                instructions: Arc::default(),
                arrays: [Array::default(); ATTRIBUTES],
                vertex: (VertexKey::default(), u32::MAX),
                fragment: None,
            },
            programs: Default::default(),
            vertex_functions: Default::default(),
            fragment_functions: Default::default(),
            built: Vec::new(),
            links: Vec::new(),
            pipelines: Default::default(),
            clears: Default::default(),
            scratch: Vec::new(),
            compiling: Duration::ZERO,
            gpu_seconds: 0.0,
            waits: 0,
            vram_len: vram.len(),
            reads_vertices_early: chip == Chip::Nv2a,
            vram: buffer,
            device,
            queue,
        })
    }

    fn open(&mut self, bytes: usize) -> Option<&mut Batch> {
        if self.batch.as_ref().is_some_and(|b| b.arena.used + bytes > b.arena.size) {
            self.submit();
        }
        if self.batch.is_none() {
            let fits = self.free.iter().position(|a| a.size >= bytes);
            let arena = match fits {
                Some(i) => self.free.swap_remove(i),
                None => {
                    let size = bytes.max(ARENA).next_multiple_of(1 << 16);
                    let buffer = self.device.newBufferWithLength_options(size, MTLResourceOptions::StorageModeShared)?;
                    Arena { buffer, size, used: 0, written: Vec::new(), read: Vec::new(), keep: Vec::new() }
                }
            };
            self.batch = Some(Batch {
                serial: self.submitted + 1,
                vram: self.vram.clone(),
                queue: self.queue.clone(),
                early: Stream::default(),
                main: Stream::default(),
                pass: None,
                arena,
                bound: Vec::new(),
                opened: Instant::now(),
                shared: self.textures.pages.is_some(),
            });
        }
        self.batch.as_mut()
    }

    /// Submits the open batch. Returns the last serial number given out.
    fn submit(&mut self) -> u64 {
        if let Some(mut b) = self.batch.take() {
            b.end_pass();
            b.early.close();
            b.main.close();
            if let Some(c) = &b.early.commands {
                c.commit();
            }
            if b.main.commands.is_none() {
                b.main.commands = self.queue.commandBuffer();
            }
            if let Some(c) = &b.main.commands {
                c.encodeSignalEvent_value(ProtocolObject::from_ref(&*self.event), b.serial);
                c.commit();
            }
            self.submitted = b.serial;
            self.running.push_back(Running { commands: [b.early.commands, b.main.commands], arena: b.arena, serial: b.serial });
        }
        self.retire();
        while self.running.len() > MAX_RUNNING {
            self.wait_for(self.running[0].serial);
        }
        self.submitted
    }

    /// Takes back the arenas of finished batches.
    fn retire(&mut self) {
        while let Some(r) = self.running.front() {
            let last = r.commands[1].as_ref();
            if last.is_some_and(|c| !matches!(c.status(), MTLCommandBufferStatus::Completed | MTLCommandBufferStatus::Error)) {
                break;
            }
            let mut r = self.running.pop_front().unwrap();
            for c in r.commands.iter().flatten() {
                if let Some(e) = c.error() {
                    eprintln!("kelvin: Metal command buffer failed: {}", e.localizedDescription());
                }
                self.gpu_seconds += (c.GPUEndTime() - c.GPUStartTime()).max(0.0);
            }
            r.arena.used = 0;
            r.arena.written.clear();
            r.arena.read.clear();
            r.arena.keep.clear();
            if r.arena.size == ARENA && self.free.len() <= MAX_RUNNING {
                self.free.push(r.arena);
            }
        }
    }

    fn wait_for(&mut self, serial: u64) {
        let Some(r) = self.running.iter().rfind(|r| r.serial <= serial) else { return };
        if self.event.signaledValue() < serial {
            self.waits += 1;
        }
        if let Some(c) = &r.commands[1] {
            c.waitUntilCompleted();
        }
        self.retire();
    }

    pub fn finished(&self) -> u64 {
        self.event.signaledValue()
    }

    pub fn busy(&self) -> bool {
        self.batch.is_some() || self.finished() < self.submitted
    }

    pub fn flush(&mut self) -> u64 {
        autoreleasepool(|_| self.submit())
    }

    pub fn wait_all(&mut self) {
        autoreleasepool(|_| {
            let last = self.submit();
            self.wait_for(last);
        });
    }

    fn submit_when_due(&mut self) {
        let due = self.batch.as_ref().is_some_and(|b| b.opened.elapsed() >= SUBMIT_AFTER);
        if due && self.finished() + (MAX_RUNNING as u64 / 2) > self.submitted {
            self.submit();
        }
    }

    pub fn doorbell(&mut self) {
        self.textures.doorbell(self.event.signaledValue());
    }

    pub fn note_written(&mut self, pages: Arc<WrittenPages>) {
        self.textures.pages = Some(pages);
    }

    pub fn vram_written(&mut self, start: usize, end: usize) {
        self.textures.written(start, end);
    }

    pub fn writes_pending(&self, start: usize, end: usize) -> bool {
        let done = self.finished();
        self.batch.as_ref().is_some_and(|b| b.writes_queued(start, end)) || self.running.iter().any(|r| r.serial > done && r.arena.writes(start, end))
    }

    pub fn settle(&mut self, reads: &[(usize, usize)], writes: &[(usize, usize)]) {
        autoreleasepool(|_| {
            let hit = |a: &Arena| {
                reads.iter().any(|r| a.writes(r.0, r.1)) || writes.iter().any(|w| a.writes(w.0, w.1) || a.reads(w.0, w.1))
            };
            if self.batch.as_ref().is_some_and(|b| hit(&b.arena)) {
                self.submit();
            }
            let done = self.finished();
            if let Some(serial) = self.running.iter().rev().take_while(|r| r.serial > done).find(|r| hit(&r.arena)).map(|r| r.serial) {
                self.wait_for(serial);
            }
        });
    }

    /// Takes the counts that are known.
    pub fn fold_counts(&mut self) -> u32 {
        let done = self.finished();
        let open = &mut self.counters.open;
        let n = open.iter().take_while(|c| c.1 <= done).count();
        self.counters.current &= n < open.len();
        open.drain(..n).fold(0, |sum, (c, _)| sum.wrapping_add(c.value()))
    }

    /// The counts that are not known yet. Later draws count apart from them.
    pub fn open_counts(&mut self) -> Counted {
        self.counters.current = false;
        Counted(self.counters.open.iter().map(|c| c.0.clone()).collect())
    }

    pub fn clear_counts(&mut self) {
        self.counters.current = false;
        self.counters.open.clear();
    }

    fn counter(&mut self) -> Option<Counter> {
        let c = &mut self.counters;
        let serial = self.submitted + 1;
        if c.current
            && let Some(last) = c.open.last_mut()
        {
            last.1 = serial;
            return Some(last.0.clone());
        }
        if c.next == COUNTERS {
            c.pool = pool(&self.device)?;
            c.next = 0;
        }
        let counter = Counter { pool: c.pool.clone(), index: c.next };
        c.next += 1;
        c.current = true;
        c.open.push((counter.clone(), serial));
        Some(counter)
    }

    pub fn stats(&self, stats: &mut Stats) {
        stats.pipelines = self.pipelines.len() as u64;
        stats.compile_ms = self.compiling.as_millis() as u64;
        stats.uploads = self.textures.uploads;
        stats.submits = self.submitted;
        stats.waits = self.waits;
        stats.gpu_ms = (self.gpu_seconds * 1000.0) as u64;
    }

    /// Queues the context's assembly. False if the CPU must draw it.
    pub fn draw(&mut self, ctx: &mut Context, mem: &mut dyn Memory, stats: &mut Stats) -> bool {
        autoreleasepool(|_| {
            let drawn = self.queue_draw(ctx, mem, stats).is_some();
            self.submit_when_due();
            drawn
        })
    }

    fn queue_draw(&mut self, ctx: &mut Context, mem: &mut dyn Memory, stats: &mut Stats) -> Option<()> {
        let b = &mut self.bound;
        if b.context != ctx.id.0 {
            b.context = ctx.id.0;
            b.dirty = dirty::ALL;
        }
        b.dirty |= std::mem::take(&mut ctx.dirty.0);
        let ctx = &*ctx;
        let a = &ctx.assembly;
        let surface = Surface::new(ctx, mem);
        if surface != b.surface {
            b.surface = surface;
            b.dirty |= dirty::RASTER | dirty::SURFACE;
        }
        let polygons = is_polygon(a.prim);
        let fills = [SET_FRONT_POLYGON_MODE, SET_BACK_POLYGON_MODE].map(|m| if polygons { Fill::from_gl(ctx.reg(m)) } else { Fill::Solid });
        if (b.polygons, b.fill) != (polygons, fills[0]) {
            (b.polygons, b.fill) = (polygons, fills[0]);
            b.dirty |= dirty::RASTER;
        }
        let points = a.prim == prim::POINTS || polygons && fills[0] == Fill::Point;
        if points != b.points {
            b.points = points;
            b.dirty |= dirty::PIXEL;
        }

        let raster = b.dirty & (dirty::RASTER | dirty::SURFACE) != 0;
        let mut rop_values = None;
        if raster {
            b.rop = RopState::new(ctx, &surface);
            let values = RopValues::new(ctx, &surface, fills[0], polygons);
            b.scissor = surface.clip;
            if b.rop.window_clip == WindowClip::Inside && values.windows.iter().all(|w| *w == values.windows[0]) {
                let [l, t, r, bottom] = values.windows[0];
                let c = surface.clip;
                b.scissor = [l.max(c[0]), t.max(c[1]), r.min(c[2]), bottom.min(c[3])];
                b.rop.window_clip = WindowClip::Open;
            }
            // Twice the range, so that depth beyond it can be told.
            let range = values.clip_max.max(1.0).min((1u128 << 100) as f32);
            b.depth_range = f32::from_bits((range.to_bits() + 0x7f_ffff) & 0x7f80_0000) * 2.0;
            rop_values = Some(values);
        }
        if b.rop.idle() || b.scissor[0] >= b.scissor[2] || b.scissor[1] >= b.scissor[3] {
            // The values above are made again by the next draw.
            b.dirty |= if raster { dirty::RASTER } else { 0 };
            return Some(());
        }
        for i in 0..4 {
            if b.dirty & dirty::TEXTURE << i != 0 {
                b.units[i] = Unit::new(ctx, i);
            }
        }
        let pixel = b.dirty & (dirty::PIXEL | (dirty::TEXTURE * 15)) != 0;
        let mut ps_values = None;
        if pixel {
            b.ps = PsState::new(ctx, &b.units, points);
            ps_values = Some(PsValues::new(ctx, &b.units));
        }
        if b.dirty & (dirty::VERTEX | dirty::PIXEL) != 0 {
            b.vs = VsState::new(ctx);
        }
        if b.dirty & (dirty::PROGRAM | dirty::VERTEX) != 0 {
            (b.program, b.instructions) = if b.vs.program {
                let slots = ctx.program.get(ctx.reg(SET_TRANSFORM_PROGRAM_START) as usize..).unwrap_or(&[]);
                let n = slots.iter().position(|s| s[3] & 1 != 0).map_or(slots.len(), |n| n + 1);
                match self.programs.get(&slots[..n]) {
                    Some(p) => p.clone(),
                    None => {
                        let p = (self.programs.len() as u32 + 1, Arc::new(vp::program(&slots[..n], 0)));
                        self.programs.insert(slots[..n].to_vec(), p.clone());
                        p
                    }
                }
            } else {
                (0, Arc::default())
            };
        }
        if b.dirty & dirty::ARRAYS != 0 {
            b.arrays = arrays(ctx);
        }

        // The vertices a draw visits, and the room it needs.
        let inline = if a.source == Source::Inline { inline_words(&b.arrays) } else { 0 };
        let count = a.count(inline) as u32;
        if count == 0 {
            b.dirty |= if raster { dirty::RASTER } else { 0 } | if pixel { dirty::PIXEL } else { 0 };
            return Some(());
        }
        stats.vertices += count as u64;
        self.scratch.clear();
        let visits = match a.source {
            Source::Elements => Visits::List(&a.words),
            Source::Arrays if a.runs.len() == 1 => Visits::Range(a.runs[0].0, count),
            Source::Arrays => {
                self.scratch.extend(a.runs.iter().flat_map(|r| r.0..r.0 + r.1));
                Visits::List(&self.scratch)
            }
            _ => Visits::Range(0, count),
        };
        let ends = match &visits {
            Visits::Range(start, n) => (*start, start + n - 1),
            Visits::List(l) => l.iter().fold((u32::MAX, 0), |e, &i| (e.0.min(i), e.1.max(i))),
        };
        let read = msl::attributes_read(&b.vs, &b.instructions);
        let mut vertices = Vertices::plan(ctx, mem, &b.arrays, read, ends, count, self.reads_vertices_early);
        if self.reads_vertices_early && vertices.vram(ctx, mem).iter().any(|&(start, end)| self.writes_pending(start, end)) {
            vertices = Vertices::plan(ctx, mem, &self.bound.arrays, read, ends, count, false);
        }
        let b = &self.bound;
        let system: usize = b.units.iter().flatten().map(|u| if mem.dma(u.image.dma).is_some_and(|d| d.target == Target::System) { u.image.bytes() } else { 0 }).sum();
        let thin = !polygons || fills != [Fill::Solid; 2];
        let need = (1 << 16) + 4 * a.words.len() + vertices.bytes() + count as usize * if thin { 160 } else { 12 } + system;

        // `self` is borrowed in parts from here on.
        let visits: Visits<'_> = match visits {
            Visits::Range(a, n) => Visits::Range(a, n),
            Visits::List(l) => Visits::List(unsafe { std::slice::from_raw_parts(l.as_ptr(), l.len()) }),
        };
        self.open(need)?;
        let counter = if self.bound.rop.count { self.counter()? } else { Counter { pool: self.counters.pool.clone(), index: 0 } };
        let batch = self.batch.as_mut()?;
        let b = &mut self.bound;
        if b.batch != batch.serial {
            b.batch = batch.serial;
            b.dirty |= dirty::CONSTANTS | dirty::LIGHTS | dirty::ATTRS;
            rop_values = rop_values.or_else(|| Some(RopValues::new(ctx, &surface, fills[0], polygons)));
            ps_values = ps_values.or_else(|| Some(PsValues::new(ctx, &b.units)));
        }

        // Textures come first, as their copies may end the pass.
        batch.bound.clear();
        let mut table = [UnitTable::default(); 4];
        let mut ps = b.ps.clone();
        let mut reads: Vec<(usize, usize)> = Vec::new();
        for (i, to) in table.iter_mut().enumerate() {
            let (Some(unit), true) = (&b.units[i], ps.stages[i].unit.is_some()) else { continue };
            let mut gpu = Gpu { device: &self.device, vram: &self.vram, batch, running: &self.running };
            match self.textures.bind(&mut gpu, unit, mem) {
                Some((entry, direct)) => {
                    *to = entry;
                    reads.extend(direct);
                }
                None => ps.stages[i].unit = None,
            }
        }

        let vertices = vertices.fetch(ctx, mem, batch, self.vram_len)?;
        let visits = if vertices.renumbered { Visits::Range(0, count) } else { visits };
        reads.extend(vertices.reads);
        let flat = ctx.reg(SET_SHADE_MODE) == 0x1d00;
        let first = ctx.reg(SET_FLAT_SHADE_OP) & 1 != 0;
        let clockwise = front_clockwise(ctx);
        let cull = if polygons { culled(ctx) } else { [false; 2] };

        // One round for filled polygons, and one for each other mode.
        let mut rounds: Vec<(Option<Fill>, [bool; 2], Shape)> = Vec::new();
        if polygons {
            let keep = [0, 1].map(|i| !cull[i] && fills[i] == Fill::Solid);
            if keep != [false; 2]
                && let Some(shape) = solid(batch, a.prim, &visits, flat, first)?
            {
                rounds.push((None, keep, shape));
            }
        }
        let modes: &[Fill] = if fills[0] == fills[1] { &fills[..1] } else { &fills };
        for &fill in modes.iter().filter(|&&f| !polygons || f != Fill::Solid) {
            let keep = [0, 1].map(|i| !polygons || !cull[i] && fills[i] == fill);
            let mut list: Vec<prims::Thin> = Vec::new();
            prims::thin(a.prim, visits.len(), first, fill, |t| {
                list.push(prims::Thin { ends: t.ends.map(|i| visits.at(i)), flat: visits.at(t.flat), polygon: t.polygon.map(|i| visits.at(i)) });
            });
            if keep != [false; 2] && !list.is_empty() {
                rounds.push((Some(fill), keep, Shape::Thin(batch.put(bytes_of_all(&list))?, list.len())));
            }
        }

        // The pass.
        let uses = (b.rop.color_mask != 0, b.rop.reads_zeta());
        let key = batch.key(&surface, uses);
        let access = if key.tile { Access::Tile } else { Access::Memory { swizzled: surface.swizzled.is_some() } };
        if batch.pass.as_ref().is_some_and(|p| p.written.iter().any(|&w| reads.iter().any(|&r| overlaps(w, r)))) {
            batch.end_pass();
        }
        reads.iter().for_each(|&r| batch.note_read(r));
        batch.set_pass(key);
        let mut writes: Vec<(usize, usize)> = Vec::new();
        writes.extend(surface.color_range().filter(|_| uses.0));
        writes.extend(surface.zeta_range().filter(|_| b.rop.writes_zeta()));

        // Values.
        if b.dirty & dirty::CONSTANTS != 0 {
            b.places.constants = batch.put(bytes_of_all(&ctx.constants))?;
        }
        if b.dirty & dirty::LIGHTS != 0 {
            b.places.lights = batch.put(bytes_of(&Lights::new(ctx)))?;
        }
        if b.dirty & (dirty::ATTRS | dirty::ARRAYS) != 0 {
            let mut attrs = ctx.attrs;
            attrs[0][3] = 1f32.to_bits();
            b.places.attrs = batch.put(bytes_of(&attrs))?;
        }
        if let Some(v) = &rop_values {
            b.places.rop = batch.put(bytes_of(v))?;
        }
        if let Some(v) = &ps_values {
            b.places.ps = batch.put(bytes_of(v))?;
        }
        let plane = |p: Option<Plane>| {
            let p = p.unwrap_or_default();
            let masks = surface.swizzled.map_or([0; 2], |[w, h]| {
                let [x, y, _] = swizzle_masks(1 << w, 1 << h, 1);
                [x, y]
            });
            PlaneValues { base: p.base as u32, end: p.end as u32, pitch: p.pitch as u32, masks, pad: [0; 3] }
        };
        let pixel_at = batch.put(bytes_of(&PixelUniforms {
            depth_scale: b.depth_range,
            pad: [0; 3],
            color: plane(surface.color),
            zeta: plane(surface.zeta),
        }))?;
        let table_at = batch.put(bytes_of(&table))?;
        let mut uniforms = VsUniforms {
            arrays: vertices.table,
            samples: surface.samples.map(|s| s as f32),
            depth_scale: 1.0 / b.depth_range,
            clip_min: ctx.regf(SET_CLIP_MIN),
            point_size: point_size(ctx),
            line_width: line_width(ctx),
            front_clockwise: clockwise as u32,
            ..VsUniforms::default()
        };
        b.dirty = 0;

        for (fill, keep, shape) in rounds {
            uniforms.keep = keep.map(u32::from);
            let vertex_key = VertexKey {
                state: b.vs.clone(),
                program: b.program,
                inputs: vertices.inputs,
                depth_clip: !b.rop.depth_clamp && !b.rop.w_buffer,
                thin: fill.map(|_| Thin { polygons, flat, sprite: b.ps.point_sprite }),
            };
            if b.vertex.1 == u32::MAX || b.vertex.0 != vertex_key {
                let next = self.built.len() as u32;
                let id = *self.vertex_functions.entry(vertex_key.clone()).or_insert(next);
                if id == next {
                    let start = Instant::now();
                    self.built.push(function(&self.device, &msl::vertex(&vertex_key, &b.instructions), "vs", next));
                    self.links.push(Vec::new());
                    self.compiling += start.elapsed();
                }
                b.vertex = (vertex_key, id);
            }
            let fragment_key = FragmentKey { ps: ps.clone(), rop: b.rop, access, flat, perspective: perspective(ctx), thin: fill.is_some() };
            if b.fragment.as_ref().is_none_or(|f| f.0 != fragment_key) {
                let next = self.built.len() as u32;
                let id = *self.fragment_functions.entry(fragment_key.clone()).or_insert(next);
                if id == next {
                    let start = Instant::now();
                    self.built.push(function(&self.device, &msl::fragment(&fragment_key), "fs", next));
                    self.links.push(msl::linked(&fragment_key.ps));
                    self.compiling += start.elapsed();
                }
                b.fragment = Some((fragment_key, id));
            }
            let ids = (b.vertex.1, b.fragment.as_ref()?.1);
            let mut pass = batch.pass.take()?;
            let formats = [pass.key.color, pass.key.zeta].map(|p| p.map_or(0, |p| p.1));
            let pipeline = match self.pipelines.get(&(ids.0, ids.1, formats[0], formats[1])) {
                Some(p) => p.clone(),
                None => {
                    let start = Instant::now();
                    let linked: Vec<Function> = self.links[ids.1 as usize].iter().map(|n| self.functions[n].clone()).collect();
                    let functions = [&self.built[ids.0 as usize], &self.built[ids.1 as usize]];
                    let p = render_pipeline(&self.device, functions, &linked, formats, [uses.0, b.rop.writes_zeta()]);
                    self.compiling += start.elapsed();
                    self.pipelines.insert((ids.0, ids.1, formats[0], formats[1]), p.clone());
                    p
                }
            };
            let encoder = pipeline.as_ref().and_then(|_| batch.begin(&mut pass));
            let (Some(pipeline), Some(e)) = (pipeline, encoder) else {
                batch.pass = Some(pass);
                return None;
            };
            if pass.pipeline != Some(ids) {
                pass.pipeline = Some(ids);
                e.setRenderPipelineState(&pipeline);
            }
            let s = b.scissor;
            let s = [s[0], s[1], s[2].min(pass.key.width), s[3].min(pass.key.height)];
            if s[0] >= s[2] || s[1] >= s[3] {
                batch.pass = Some(pass);
                continue;
            }
            if pass.scissor != Some(s) {
                pass.scissor = Some(s);
                e.setScissorRect(MTLScissorRect { x: s[0] as usize, y: s[1] as usize, width: (s[2] - s[0]) as usize, height: (s[3] - s[1]) as usize });
            }
            for (id, texture) in &batch.bound {
                if pass.resident.insert(*id) {
                    e.useResource_usage_stages(ProtocolObject::from_ref(&**texture), MTLResourceUsage::Read, MTLRenderStages::Fragment);
                }
            }
            let uniforms_at = batch.put(bytes_of(&uniforms));
            let Some(uniforms_at) = uniforms_at else {
                batch.pass = Some(pass);
                return None;
            };
            unsafe {
                e.setVertexBufferOffset_atIndex(uniforms_at, 2);
                e.setVertexBufferOffset_atIndex(b.places.constants, 3);
                e.setVertexBufferOffset_atIndex(b.places.lights, 4);
                e.setVertexBufferOffset_atIndex(b.places.attrs, 5);
                e.setFragmentBufferOffset_atIndex(b.places.ps, 1);
                e.setFragmentBufferOffset_atIndex(b.places.rop, 2);
                e.setFragmentBufferOffset_atIndex(pixel_at, 3);
                e.setFragmentBufferOffset_atIndex(table_at, 4);
                if b.rop.count {
                    e.setFragmentBuffer_offset_atIndex(Some(&counter.pool.0), 4 * counter.index, 5);
                }
            }
            e.setFrontFacingWinding(if clockwise { MTLWinding::Clockwise } else { MTLWinding::CounterClockwise });
            e.setCullMode(match keep {
                _ if fill.is_some() => MTLCullMode::None,
                [true, false] => MTLCullMode::Back,
                [false, true] => MTLCullMode::Front,
                _ => MTLCullMode::None,
            });
            unsafe {
                match shape {
                    Shape::Range(ty, start, n) => e.drawPrimitives_vertexStart_vertexCount(ty, start as usize, n as usize),
                    Shape::Indices(ty, at, n) => e.drawIndexedPrimitives_indexCount_indexType_indexBuffer_indexBufferOffset(
                        ty,
                        n,
                        MTLIndexType::UInt32,
                        &batch.arena.buffer,
                        at,
                    ),
                    Shape::Thin(at, n) => {
                        e.setVertexBufferOffset_atIndex(at, 6);
                        e.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::Triangle, 0, 6 * n);
                    }
                }
            }
            pass.drawn = [pass.drawn[0] | uses.0, pass.drawn[1] | b.rop.writes_zeta()];
            for &w in &writes {
                note(&mut pass.written, w);
                note(&mut batch.arena.written, w);
                self.textures.written(w.0, w.1);
            }
            batch.pass = Some(pass);
        }
        Some(())
    }

    /// Queues a clear. False if the CPU must do it.
    pub fn clear(&mut self, surface: &Surface, clear: &Clear) -> bool {
        autoreleasepool(|_| self.queue_clear(surface, clear).is_some())
    }

    fn queue_clear(&mut self, surface: &Surface, c: &Clear) -> Option<()> {
        let uses = (c.color_mask != 0, c.zeta_mask != 0);
        self.open(1 << 12)?;
        let batch = self.batch.as_mut()?;
        let key = batch.key(surface, uses);
        for range in [surface.color_range().filter(|_| uses.0), surface.zeta_range().filter(|_| uses.1)].into_iter().flatten() {
            note(&mut batch.arena.written, range);
            self.textures.written(range.0, range.1);
        }
        if !key.tile {
            let e = batch.compute(true)?;
            e.setComputePipelineState(&self.kernels[2]);
            let masks = surface.swizzled.map_or([0; 2], |[w, h]| {
                let [x, y, _] = swizzle_masks(1 << w, 1 << h, 1);
                [x, y]
            });
            let planes = [
                (surface.color, surface.color_format.bytes(), c.color, c.color_mask),
                (surface.zeta, surface.zeta_format.bytes(), c.zeta, c.zeta_mask),
            ];
            for (plane, bytes, value, mask) in planes {
                let Some(plane) = plane.filter(|_| mask != 0) else { continue };
                let rect = Rect {
                    dst: plane.base as u32,
                    dst_pitch: plane.pitch as u32,
                    end: plane.end as u32,
                    value,
                    mask,
                    bytes: bytes as u32,
                    masks,
                    x: c.rect[0],
                    y: c.rect[1],
                    ..Rect::default()
                };
                dispatch(&e, &self.vram, &self.vram, &rect, (c.rect[2] - c.rect[0]) as usize, (c.rect[3] - c.rect[1]) as usize);
            }
            return Some(());
        }

        batch.set_pass(key);
        let mut pass = batch.pass.take()?;
        let covers = c.rect[0] == 0 && c.rect[1] == 0 && c.rect[2] >= key.width && c.rect[3] >= key.height;
        let full = |bytes: usize| !0u32 >> (32 - 8 * bytes);
        let mut left = *c;
        pass.drawn = [pass.drawn[0] | uses.0, pass.drawn[1] | uses.1];
        if covers && pass.encoder.is_none() {
            if let Some((_, bytes)) = key.color
                && c.color_mask == full(bytes)
            {
                pass.clears[0] = Some(c.color & full(bytes));
                left.color_mask = 0;
            }
            if let Some((_, bytes)) = key.zeta
                && c.zeta_mask == full(bytes)
            {
                pass.clears[1] = Some(c.zeta & full(bytes));
                left.zeta_mask = 0;
            }
        }
        for range in [surface.color_range().filter(|_| uses.0), surface.zeta_range().filter(|_| uses.1)].into_iter().flatten() {
            note(&mut pass.written, range);
        }
        if left.color_mask | left.zeta_mask == 0 {
            batch.pass = Some(pass);
            return Some(());
        }
        let formats = [key.color, key.zeta].map(|p| p.map_or(0, |p| p.1));
        let device = &self.device;
        let pipeline = self
            .clears
            .entry((formats[0], formats[1]))
            .or_insert_with(|| {
                let source = msl::clear(formats[0] != 0, formats[1] != 0);
                let f = ["vs", "fs"].map(|name| function(device, &source, name, u32::MAX));
                render_pipeline(device, [&f[0], &f[1]], &[], formats, [true; 2])
            })
            .clone();
        let encoder = pipeline.as_ref().and_then(|_| batch.begin(&mut pass));
        let r = [c.rect[0], c.rect[1], c.rect[2].min(key.width), c.rect[3].min(key.height)];
        if let (Some(p), Some(e)) = (&pipeline, &encoder)
            && r[0] < r[2]
            && r[1] < r[3]
        {
            let values = ClearValues {
                rect: r.map(|v| v as f32),
                color: c.color,
                color_mask: left.color_mask,
                zeta: c.zeta,
                zeta_mask: left.zeta_mask,
            };
            e.setRenderPipelineState(p);
            e.setCullMode(MTLCullMode::None);
            e.setScissorRect(MTLScissorRect { x: r[0] as usize, y: r[1] as usize, width: (r[2] - r[0]) as usize, height: (r[3] - r[1]) as usize });
            pass.scissor = Some(r);
            pass.pipeline = None;
            let at = batch.put(bytes_of(&values));
            if let Some(at) = at {
                let arena = batch.arena();
                unsafe {
                    e.setVertexBuffer_offset_atIndex(Some(&arena), at, 0);
                    e.setFragmentBuffer_offset_atIndex(Some(&arena), at, 0);
                    e.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::TriangleStrip, 0, 4);
                    e.setVertexBuffer_offset_atIndex(Some(&self.vram), 0, 0);
                    e.setFragmentBuffer_offset_atIndex(Some(&self.vram), 0, 0);
                }
            }
        }
        batch.pass = Some(pass);
        pipeline.map(|_| ())
    }

    /// True if work that has not finished reads or writes the range.
    fn touches(&self, start: usize, end: usize) -> bool {
        let done = self.finished();
        let hit = |a: &Arena| a.writes(start, end) || a.reads(start, end);
        self.batch.as_ref().is_some_and(|b| hit(&b.arena)) || self.running.iter().any(|r| r.serial > done && hit(&r.arena))
    }

    /// Queues the copy if drawing that has not finished is in the way.
    /// Otherwise the CPU is done sooner than the GPU would start.
    pub fn copy(&mut self, c: &Copy2d) -> bool {
        autoreleasepool(|_| self.queue_copy(c).is_some())
    }

    fn queue_copy(&mut self, c: &Copy2d) -> Option<()> {
        if c.width == 0 || c.rows == 0 {
            return Some(());
        }
        let span = |at: usize, pitch: usize| (at, at + (c.rows - 1) * pitch + c.width);
        let (from, to) = (span(c.src, c.src_pitch), span(c.dst, c.dst_pitch));
        if from.1.max(to.1) > self.vram_len || !(self.writes_pending(from.0, from.1) || self.touches(to.0, to.1)) {
            return None;
        }
        let all = c.src | c.dst | c.src_pitch | c.dst_pitch | c.width;
        let bytes = 1 << all.trailing_zeros().min(2);
        let overlap = overlaps(from, to);
        let packed = c.width.next_multiple_of(4);
        let room = if overlap { packed * c.rows } else { 0 };
        self.open(room + 256)?;
        let batch = self.batch.as_mut()?;
        let direct = Rect {
            src: c.src as u32,
            dst: c.dst as u32,
            src_pitch: c.src_pitch as u32,
            dst_pitch: c.dst_pitch as u32,
            bytes: bytes as u32,
            ..Rect::default()
        };
        let through = if overlap { Some(batch.space(room)?.0) } else { None };
        let e = batch.compute(true)?;
        e.setComputePipelineState(&self.kernels[0]);
        let size = (c.width / bytes, c.rows);
        match through {
            Some(at) => {
                let arena = batch.arena();
                dispatch(&e, &self.vram, &arena, &Rect { dst: at as u32, dst_pitch: packed as u32, ..direct }, size.0, size.1);
                dispatch(&e, &arena, &self.vram, &Rect { src: at as u32, src_pitch: packed as u32, ..direct }, size.0, size.1);
            }
            None => dispatch(&e, &self.vram, &self.vram, &direct, size.0, size.1),
        }
        batch.note_read(from);
        note(&mut batch.arena.written, to);
        self.textures.written(to.0, to.1);
        Some(())
    }

    /// Queues the fill if drawing is in the way, as `copy` does.
    pub fn fill(&mut self, f: &Fill2d) -> bool {
        autoreleasepool(|_| self.queue_fill(f).is_some())
    }

    fn queue_fill(&mut self, f: &Fill2d) -> Option<()> {
        if f.width == 0 || f.rows == 0 {
            return Some(());
        }
        let to = (f.dst, f.dst + (f.rows - 1) * f.pitch + f.width * f.bpp);
        if to.1 > self.vram_len || !self.touches(to.0, to.1) || !matches!(f.bpp, 1 | 2 | 4) {
            return None;
        }
        self.open(256)?;
        let batch = self.batch.as_mut()?;
        let e = batch.compute(true)?;
        e.setComputePipelineState(&self.kernels[1]);
        let rect = Rect { dst: f.dst as u32, dst_pitch: f.pitch as u32, bytes: f.bpp as u32, value: f.value, ..Rect::default() };
        dispatch(&e, &self.vram, &self.vram, &rect, f.width, f.rows);
        note(&mut batch.arena.written, to);
        self.textures.written(to.0, to.1);
        Some(())
    }
}

fn dispatch(e: &ProtocolObject<dyn MTLComputeCommandEncoder>, from: &Buffer, to: &Buffer, rect: &Rect, width: usize, height: usize) {
    unsafe {
        e.setBuffer_offset_atIndex(Some(from), 0, 0);
        e.setBuffer_offset_atIndex(Some(to), 0, 1);
        e.setBytes_length_atIndex(NonNull::from(rect).cast(), size_of::<Rect>(), 2);
    }
    e.dispatchThreads_threadsPerThreadgroup(MTLSize { width, height, depth: 1 }, MTLSize { width: 64, height: 1, depth: 1 });
}

impl Batch {
    /// The pass for a surface. In shared memory only what a draw uses belongs
    /// to it, unless the current pass has the rest already.
    fn key(&self, s: &Surface, uses: (bool, bool)) -> PassKey {
        let key = pass_key(s, uses);
        if !self.shared || !key.tile || self.pass.as_ref().is_some_and(|p| p.key == key) {
            return key;
        }
        let used = PassKey { color: key.color.filter(|_| uses.0), zeta: key.zeta.filter(|_| uses.1), ..key };
        if used.color.is_some() || used.zeta.is_some() { used } else { key }
    }

    /// Makes the pass for these surfaces the current one.
    fn set_pass(&mut self, key: PassKey) {
        if self.pass.as_ref().is_some_and(|p| p.key == key) {
            return;
        }
        self.end_pass();
        self.pass = Some(Pass { key, clears: [None; 2], drawn: [false; 2], encoder: None, written: Vec::new(), resident: Default::default(), pipeline: None, scissor: None });
    }
}

/// The pass for a surface; `uses` says whether color and zeta matter.
fn pass_key(s: &Surface, uses: (bool, bool)) -> PassKey {
    let [_, _, width, height] = s.clip;
    let fits = |p: &Plane, bytes: usize| {
        s.swizzled.is_none()
            && p.base.is_multiple_of(LINEAR_ALIGN)
            && p.pitch.is_multiple_of(LINEAR_ALIGN)
            && p.pitch >= width as usize * bytes
            && p.base + p.pitch * height as usize <= p.end
    };
    let mut color = s.color.map(|p| (p, s.color_format.bytes())).filter(|(p, b)| uses.0 || fits(p, *b));
    let mut zeta = s.zeta.map(|p| (p, s.zeta_format.bytes())).filter(|(p, b)| uses.1 || fits(p, *b));
    if let (Some(c), Some(z)) = (s.color_range(), s.zeta_range())
        && overlaps(c, z)
    {
        color = color.filter(|_| uses.0);
        zeta = zeta.filter(|_| uses.1);
    }
    let apart = color.is_none() || zeta.is_none() || !overlaps(s.color_range().unwrap_or_default(), s.zeta_range().unwrap_or_default());
    let tile = width > 0 && height > 0 && apart && [color, zeta].iter().flatten().all(|(p, b)| fits(p, *b)) && (color.is_some() || zeta.is_some());
    if tile { PassKey { color, zeta, width, height, tile } } else { PassKey { color: None, zeta: None, width: SPACE as u32, height: SPACE as u32, tile } }
}

/// Filled polygons as Metal draws them, None if there are none.
fn solid(batch: &mut Batch, kind: u32, visits: &Visits, flat: bool, first: bool) -> Option<Option<Shape>> {
    let n = visits.len();
    let direct = match kind {
        prim::TRIANGLES if n >= 3 => Some(MTLPrimitiveType::Triangle),
        prim::TRIANGLE_STRIP if n >= 3 => Some(MTLPrimitiveType::TriangleStrip),
        _ => None,
    };
    if let Some(ty) = direct.filter(|_| !flat || first) {
        return Some(Some(match visits {
            Visits::Range(start, n) => Shape::Range(ty, *start, *n),
            Visits::List(l) => Shape::Indices(ty, batch.put(bytes_of_all(l))?, l.len()),
        }));
    }
    let mut count = 0;
    let (at, to) = batch.space(12 * n as usize)?;
    prims::triangles(kind, n, flat, first, |t| {
        for i in t {
            to[4 * count..4 * count + 4].copy_from_slice(&visits.at(i).to_le_bytes());
            count += 1;
        }
    });
    Some((count > 0).then_some(Shape::Indices(MTLPrimitiveType::Triangle, at, count)))
}

fn function(device: &ProtocolObject<dyn MTLDevice>, source: &str, name: &str, id: u32) -> Option<Function> {
    if let Ok(dir) = std::env::var("PCSLOP_MSL_DUMP") {
        let _ = std::fs::write(format!("{dir}/kelvin-{id}-{name}.metal"), source);
    }
    library(device, source)?.newFunctionWithName(&NSString::from_str(name))
}

fn render_pipeline(
    device: &ProtocolObject<dyn MTLDevice>,
    functions: [&Option<Function>; 2],
    linked: &[Function],
    formats: [usize; 2],
    writes: [bool; 2],
) -> Option<Pipeline> {
    let d = MTLRenderPipelineDescriptor::new();
    d.setVertexFunction(Some(functions[0].as_ref()?));
    d.setFragmentFunction(Some(functions[1].as_ref()?));
    if !linked.is_empty() {
        let l = MTLLinkedFunctions::new();
        l.setPrivateFunctions(Some(&NSArray::from_retained_slice(linked)));
        d.setFragmentLinkedFunctions(Some(&l));
    }
    for i in 0..2 {
        if formats[i] != 0 {
            let a = unsafe { d.colorAttachments().objectAtIndexedSubscript(i) };
            a.setPixelFormat(integer_format(formats[i]));
            a.setWriteMask(if writes[i] { MTLColorWriteMask::All } else { MTLColorWriteMask::None });
        }
    }
    match device.newRenderPipelineStateWithDescriptor_error(&d) {
        Ok(p) => Some(p),
        Err(e) => {
            eprintln!("kelvin: Metal pipeline error: {}", e.localizedDescription());
            None
        }
    }
}

/// How the attributes of a draw reach the vertex function.
struct Vertices {
    arrays: [Array; ATTRIBUTES],
    used: u16,
    ends: (u32, u32),
    /// Pieces of memory to copy: DMA object, offset and end.
    pieces: Vec<(usize, u32, u32)>,
    /// So few of many vertices are used that they are read one by one.
    sparse: bool,
    count: u32,
}

struct Fetched {
    inputs: [Input; ATTRIBUTES],
    table: [Fetch; ATTRIBUTES],
    /// VRAM the vertex function reads.
    reads: Vec<(usize, usize)>,
    /// Vertices count from 0 now, in the order the draw visits them.
    renumbered: bool,
}

const VERTEX_DMA: [u32; 2] = [SET_CONTEXT_DMA_VERTEX_A, SET_CONTEXT_DMA_VERTEX_B];

impl Vertices {
    fn plan(ctx: &Context, mem: &mut dyn Memory, arrays: &[Array; ATTRIBUTES], read: u16, ends: (u32, u32), count: u32, copy_vram: bool) -> Vertices {
        let mut used = 0;
        for (i, a) in arrays.iter().enumerate() {
            used |= ((a.size != 0 && read & 1 << i != 0) as u16) << i;
        }
        let mut v = Vertices { arrays: *arrays, used, ends, pieces: Vec::new(), sparse: false, count };
        if !matches!(ctx.assembly.source, Source::Arrays | Source::Elements) {
            return v;
        }
        let mut each = 0;
        for a in v.arrays() {
            let dma = a.1.second as usize;
            each += a.1.bytes();
            if mem.dma(ctx.reg(VERTEX_DMA[dma])).is_some_and(|d| copy_vram || d.target == Target::System) {
                let at = |i: u32| (a.1.offset as u64 + i as u64 * a.1.stride as u64).min(u32::MAX as u64) as u32;
                v.pieces.push((dma, at(ends.0), at(ends.1).saturating_add(a.1.bytes() as u32)));
            }
        }
        v.pieces.sort();
        v.pieces.dedup_by(|next, last| {
            let joins = next.0 == last.0 && next.1 <= last.2.saturating_add(64);
            if joins {
                last.2 = last.2.max(next.2);
            }
            joins
        });
        let copied: usize = v.pieces.iter().map(|p| (p.2 - p.1) as usize).sum();
        v.sparse = copied > (1 << 20) + 4 * each * count as usize;
        v
    }

    fn arrays(&self) -> impl Iterator<Item = (usize, Array)> + use<> {
        let (used, arrays) = (self.used, self.arrays);
        (0..ATTRIBUTES).filter(move |i| used & 1 << i != 0).map(move |i| (i, arrays[i]))
    }

    /// The VRAM that `fetch` copies.
    fn vram(&self, ctx: &Context, mem: &mut dyn Memory) -> Vec<(usize, usize)> {
        let piece = |&(dma, start, end): &(usize, u32, u32)| {
            let object = mem.dma(ctx.reg(VERTEX_DMA[dma])).filter(|d| d.target == Target::Vram)?;
            Some((object.base as usize + start as usize, object.base as usize + end as usize))
        };
        self.pieces.iter().filter_map(piece).collect()
    }

    /// Room for the copies in the arena.
    fn bytes(&self) -> usize {
        if self.sparse {
            return size_of::<vertex::Attributes>() * self.count as usize;
        }
        self.pieces.iter().map(|p| (p.2 - p.1) as usize + 2 * ALIGN).sum()
    }

    fn fetch(&self, ctx: &Context, mem: &mut dyn Memory, batch: &mut Batch, vram_len: usize) -> Option<Fetched> {
        let mut out = Fetched { inputs: Default::default(), table: Default::default(), reads: Vec::new(), renumbered: false };
        let a = &ctx.assembly;
        let float4 = Input { kind: kind::F, size: 4, aligned: true, arena: true };
        match a.source {
            Source::None => {}
            _ if self.sparse => {
                let all = vertex::assemble(ctx, mem, usize::MAX);
                let at = batch.put(bytes_of_all(&all))? as u32;
                let stride = size_of::<vertex::Attributes>() as u32;
                for i in 0..ATTRIBUTES {
                    out.inputs[i] = float4;
                    out.table[i] = Fetch { base: at + 16 * i as u32, stride, count: self.count, pad: 0 };
                }
                out.renumbered = true;
            }
            Source::Immediate => {
                let at = batch.put(bytes_of_all(&a.words))? as u32;
                let stride = 16 * a.touched.count_ones();
                for (n, i) in (0..ATTRIBUTES).filter(|i| a.touched & 1 << i != 0).enumerate() {
                    out.inputs[i] = float4;
                    out.table[i] = Fetch { base: at + 16 * n as u32, stride, count: self.count, pad: 0 };
                }
            }
            Source::Inline => {
                let at = batch.put(bytes_of_all(&a.words))? as u32;
                let stride = 4 * inline_words(&self.arrays) as u32;
                let mut offset = 0;
                for (i, array) in self.arrays.iter().enumerate().filter(|a| a.1.size != 0) {
                    out.inputs[i] = Input { kind: array.kind, size: array.size, aligned: true, arena: true };
                    out.table[i] = Fetch { base: at + offset, stride, count: self.count, pad: 0 };
                    offset += array.bytes().next_multiple_of(4) as u32;
                }
            }
            Source::Arrays | Source::Elements => {
                let mut copies = Vec::new();
                for &(dma, start, end) in &self.pieces {
                    let object = mem.dma(ctx.reg(VERTEX_DMA[dma]))?;
                    let (at, to) = batch.space((end - start) as usize)?;
                    vertex::read(mem, &object, start, to);
                    copies.push(at);
                }
                for (i, array) in self.arrays() {
                    let (dma, bytes) = (array.second as usize, array.bytes() as u32);
                    out.inputs[i] = Input { kind: array.kind, size: array.size, aligned: true, arena: false };
                    let Some(object) = mem.dma(ctx.reg(VERTEX_DMA[dma])) else { continue };
                    let stride = array.stride as u32;
                    let start = (array.offset as u64 + self.ends.0 as u64 * stride as u64).min(u32::MAX as u64) as u32;
                    let base = if let Some(n) = self.pieces.iter().rposition(|p| p.0 == dma && p.1 <= start) {
                        out.inputs[i].arena = true;
                        out.table[i].count = self.ends.1 + 1;
                        (copies[n] as u32 + (start - self.pieces[n].1)).wrapping_sub(self.ends.0.wrapping_mul(stride))
                    } else {
                        let base = object.base as u64 + array.offset as u64;
                        let end = (object.base as u64 + object.limit as u64 + 1).min(vram_len as u64);
                        out.table[i].count = match end.checked_sub(base + bytes as u64) {
                            None => 0,
                            Some(_) if stride == 0 => u32::MAX,
                            Some(room) => (room / stride as u64) as u32 + 1,
                        };
                        let last = base + self.ends.1 as u64 * stride as u64 + bytes as u64;
                        out.reads.push(((base + self.ends.0 as u64 * stride as u64).min(end) as usize, last.min(end) as usize));
                        base.min(u32::MAX as u64) as u32
                    };
                    out.inputs[i].aligned = (base | stride) & 3 == 0;
                    (out.table[i].base, out.table[i].stride) = (base, stride);
                }
            }
        }
        Some(out)
    }
}
