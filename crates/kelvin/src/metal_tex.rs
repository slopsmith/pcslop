//! Textures for the Metal renderer. A linear image in VRAM whose format Metal
//! has is a texture over VRAM itself. Others are copies: compressed ones by a
//! blit, the rest decoded by a compute kernel, both on the GPU and in order
//! with the drawing.
//!
//! A copy is made again when something wrote its source. Three things can:
//! queued work on the GPU and the card's own writes, which the log of writes
//! has, and the guest behind the card's back. The guest must wait for the
//! drawing that uses a texture before it changes the texture, and ring the
//! doorbell to draw with it again. So a copy's source is hashed and compared
//! only after a doorbell that came when the copy's last use had finished.

use std::collections::{HashMap, VecDeque};
use std::hash::{BuildHasherDefault, Hasher};
use std::ptr::NonNull;
use std::sync::Arc;

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_foundation::NSString;
use objc2_metal::*;

use crate::metal::{Batch, Buffer, MetalTexture, Running, bytes_of};
use crate::texture::{Image, Layout, Sampler, Shape, Texel, Unit, Wrap, swizzle_masks};
use crate::vertex::read;
use crate::{Memory, Target, WrittenPages, msl};

/// Bytes of copies kept at most.
const MAX_BYTES: usize = 1 << 30;
/// What Metal wants of linear textures' offsets and pitches.
pub(crate) const LINEAR_ALIGN: usize = 16;

/// A quick hash for keys made of small numbers.
#[derive(Default)]
pub(crate) struct Fx(u64);

impl Hasher for Fx {
    fn write(&mut self, bytes: &[u8]) {
        for b in bytes.chunks(8) {
            let mut w = [0; 8];
            w[..b.len()].copy_from_slice(b);
            self.write_u64(u64::from_le_bytes(w));
        }
    }

    fn write_u8(&mut self, v: u8) {
        self.write_u64(v as u64);
    }

    fn write_u16(&mut self, v: u16) {
        self.write_u64(v as u64);
    }

    fn write_u32(&mut self, v: u32) {
        self.write_u64(v as u64);
    }

    fn write_u64(&mut self, v: u64) {
        self.0 = (self.0.rotate_left(5) ^ v).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    fn write_usize(&mut self, v: usize) {
        self.write_u64(v as u64);
    }

    fn finish(&self) -> u64 {
        self.0 ^ self.0 >> 29
    }
}

pub(crate) type FastMap<K, V> = HashMap<K, V, BuildHasherDefault<Fx>>;

/// A hash of a texture's bytes, many at a time.
fn hash(data: &[u8]) -> u64 {
    const LANES: usize = 8;
    const KEYS: [u64; LANES] = [
        0xbe4b_a423_396c_feb8,
        0x1cad_2172_1f72_c017,
        0xdb97_9083_e96d_d4de,
        0x1f67_b3b7_a4a4_4072,
        0x78e5_c0cc_4ee6_79cb,
        0x2172_ffcc_7dd0_5a82,
        0x8e24_43f7_7446_08b9,
        0x4c26_3a81_e690_35e1,
    ];
    let mut lanes = KEYS;
    let mut mix = |block: &[u8; 64], n: u64| {
        for i in 0..LANES {
            let v = u64::from_le_bytes(block[8 * i..8 * i + 8].try_into().unwrap());
            let k = v ^ KEYS[i].wrapping_add(n);
            lanes[i] = lanes[i].rotate_left(23).wrapping_add(v).wrapping_add((k & 0xffff_ffff).wrapping_mul(k >> 32));
        }
    };
    let (blocks, rest) = data.as_chunks::<64>();
    for (n, b) in blocks.iter().enumerate() {
        mix(b, n as u64 + 1);
    }
    let mut last = [0; 64];
    last[..rest.len()].copy_from_slice(rest);
    mix(&last, data.len() as u64);
    let mut out = Fx::default();
    lanes.iter().for_each(|&l| out.write_u64(l));
    out.finish()
}

/// Where VRAM was written, for the copies made from it.
#[derive(Default)]
struct Log {
    /// Ranges with the generation they were written in, oldest first.
    writes: Vec<(usize, usize, u64)>,
    /// Goes up when a copy has seen the writes so far.
    now: u64,
    /// Writes before this generation have been dropped.
    floor: u64,
}

impl Log {
    fn write(&mut self, start: usize, end: usize) {
        if self.writes.iter().rev().take_while(|w| w.2 == self.now).any(|w| w.0 <= start && end <= w.1) {
            return;
        }
        self.writes.push((start, end, self.now));
        if self.writes.len() >= 512 {
            // Only the latest write of a range matters.
            let mut kept: Vec<(usize, usize, u64)> = Vec::new();
            for w in self.writes.iter().rev() {
                if !kept.iter().any(|k| k.0 <= w.0 && w.1 <= k.1) {
                    kept.push(*w);
                }
            }
            if kept.len() > 256 {
                self.floor = kept[128].2 + 1;
                kept.truncate(128);
            }
            kept.reverse();
            self.writes = kept;
        }
    }

    /// True if the range may have been written since `seen`, which it brings
    /// up to date.
    fn written(&mut self, start: usize, end: usize, seen: &mut u64) -> bool {
        if self.writes.last().is_some_and(|w| w.2 == self.now) {
            self.now += 1;
        }
        let hit = *seen < self.floor || self.writes.iter().rev().take_while(|w| w.2 >= *seen).any(|w| w.0 < end && start < w.1);
        *seen = self.now;
        hit
    }
}

/// Where an image's bytes are.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Key {
    image: Image,
    target: Target,
    base: u32,
}

struct Entry {
    texture: MetalTexture,
    id: u64,
    /// Over VRAM itself.
    alias: bool,
    /// Of the bytes the copy was made from. None if the GPU wrote them.
    hash: Option<u64>,
    palette: u64,
    /// The generation of the log this copy is up to date with.
    seen: u64,
    /// The doorbell after which the source was last compared.
    checked: u64,
    /// The last command buffer that uses it.
    used: u64,
    bytes: usize,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct SamplerKey {
    wrap: [Wrap; 3],
    mag_linear: bool,
    min_linear: bool,
    mip_linear: Option<bool>,
    anisotropy: u8,
    min_lod: u16,
    max_lod: u16,
    white: bool,
}

type SamplerState = Retained<ProtocolObject<dyn MTLSamplerState>>;
type ComputePipeline = Retained<ProtocolObject<dyn MTLComputePipelineState>>;

/// A unit's place in the shaders' argument table; `Unit` in textures.metal.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct UnitTable {
    texture: u64,
    sampler: u64,
    white: u64,
    border: u32,
    bias: f32,
    wrap: u32,
    nudge: [f32; 3],
    pad: [u32; 4],
}

/// `Decode` in kernels.metal.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Decode {
    at: u32,
    palette: u32,
    pitch: u32,
    width: u32,
    height: u32,
    masks: [u32; 3],
    texel: u32,
    layout: u32,
    signs: u32,
    level: u32,
    face: u32,
    pad: [u32; 3],
}

/// What making textures needs of the renderer.
pub(crate) struct Gpu<'a> {
    pub device: &'a ProtocolObject<dyn MTLDevice>,
    pub vram: &'a Buffer,
    pub batch: &'a mut Batch,
    pub running: &'a VecDeque<Running>,
}

impl Gpu<'_> {
    /// True if work on the GPU that has not finished writes the range.
    fn writes(&self, start: usize, end: usize) -> bool {
        self.batch.writes_queued(start, end) || self.running.iter().any(|r| r.arena.writes(start, end))
    }
}

pub(crate) struct Textures {
    entries: FastMap<Key, Entry>,
    samplers: FastMap<SamplerKey, (SamplerState, u64)>,
    kernels: [ComputePipeline; 3],
    log: Log,
    bytes: usize,
    /// Doorbells so far, and how far the GPU was at the last one.
    bells: u64,
    idle: u64,
    pub uploads: u64,
    /// Where to note writes for the card's owner as well.
    pub pages: Option<Arc<WrittenPages>>,
}

pub(crate) fn resource_id(id: MTLResourceID) -> u64 {
    unsafe { std::mem::transmute(id) }
}

/// The format and component order in which Metal can read VRAM directly.
fn alias_format(texel: Texel) -> Option<(MTLPixelFormat, [MTLTextureSwizzle; 4])> {
    use MTLPixelFormat as P;
    use MTLTextureSwizzle as S;
    const ID: [MTLTextureSwizzle; 4] = [S::Red, S::Green, S::Blue, S::Alpha];
    Some(match texel {
        Texel::A8r8g8b8 => (P::BGRA8Unorm, ID),
        Texel::X8r8g8b8 => (P::BGRA8Unorm, [S::Red, S::Green, S::Blue, S::One]),
        Texel::A8b8g8r8 => (P::RGBA8Unorm, ID),
        Texel::R5g6b5 => (P::B5G6R5Unorm, ID),
        Texel::A1r5g5b5 => (P::BGR5A1Unorm, ID),
        Texel::X1r5g5b5 => (P::BGR5A1Unorm, [S::Red, S::Green, S::Blue, S::One]),
        Texel::Y8 => (P::R8Unorm, [S::Red, S::Red, S::Red, S::One]),
        Texel::Ay8 => (P::R8Unorm, [S::Red; 4]),
        Texel::A8 => (P::R8Unorm, [S::One, S::One, S::One, S::Red]),
        Texel::A8y8 => (P::RG8Unorm, [S::Red, S::Red, S::Red, S::Green]),
        Texel::G8b8 => (P::RG8Unorm, [S::Red, S::Green, S::Red, S::Green]),
        _ => return None,
    })
}

fn wrap_code(w: Wrap) -> u32 {
    match w {
        Wrap::Repeat => 0,
        Wrap::Mirror => 1,
        Wrap::Edge => 2,
        Wrap::Border => 3,
    }
}

impl Textures {
    pub fn new(device: &ProtocolObject<dyn MTLDevice>, kernels: &ProtocolObject<dyn MTLLibrary>) -> Option<Textures> {
        let kernel = |name: &str| {
            let f = kernels.newFunctionWithName(&NSString::from_str(name))?;
            device.newComputePipelineStateWithFunction_error(&f).ok()
        };
        Some(Textures {
            entries: Default::default(),
            samplers: Default::default(),
            kernels: [kernel("decode_flat")?, kernel("decode_cube")?, kernel("decode_volume")?],
            log: Log::default(),
            bytes: 0,
            bells: 0,
            idle: 0,
            uploads: 0,
            pages: None,
        })
    }

    /// The guest may have changed the source of textures that were not in use
    /// after command buffer `finished`.
    pub fn doorbell(&mut self, finished: u64) {
        self.bells += 1;
        self.idle = finished;
    }

    pub fn written(&mut self, start: usize, end: usize) {
        self.log.write(start, end);
        if let Some(pages) = &self.pages {
            pages.mark(start, end);
        }
    }

    fn sampler(&mut self, device: &ProtocolObject<dyn MTLDevice>, s: &Sampler, white: bool) -> Option<u64> {
        let key = SamplerKey {
            wrap: s.wrap,
            mag_linear: s.mag_linear || s.kernel != 0,
            min_linear: s.min_linear,
            mip_linear: s.mip_linear,
            anisotropy: if s.min_linear { s.anisotropy } else { 1 },
            min_lod: s.min_lod,
            max_lod: s.max_lod,
            white,
        };
        if let Some(s) = self.samplers.get(&key) {
            return Some(s.1);
        }
        let d = MTLSamplerDescriptor::new();
        let mode = |w| match w {
            Wrap::Repeat => MTLSamplerAddressMode::Repeat,
            Wrap::Mirror => MTLSamplerAddressMode::MirrorRepeat,
            Wrap::Edge => MTLSamplerAddressMode::ClampToEdge,
            Wrap::Border => MTLSamplerAddressMode::ClampToBorderColor,
        };
        let filter = |linear| if linear { MTLSamplerMinMagFilter::Linear } else { MTLSamplerMinMagFilter::Nearest };
        d.setSAddressMode(mode(key.wrap[0]));
        d.setTAddressMode(mode(key.wrap[1]));
        d.setRAddressMode(mode(key.wrap[2]));
        d.setBorderColor(if white { MTLSamplerBorderColor::OpaqueWhite } else { MTLSamplerBorderColor::TransparentBlack });
        d.setMagFilter(filter(key.mag_linear));
        d.setMinFilter(filter(key.min_linear));
        if let Some(linear) = key.mip_linear {
            d.setMipFilter(if linear { MTLSamplerMipFilter::Linear } else { MTLSamplerMipFilter::Nearest });
            d.setLodMinClamp(key.min_lod as f32 / 256.0);
            d.setLodMaxClamp(key.max_lod as f32 / 256.0);
        }
        d.setMaxAnisotropy(key.anisotropy.max(1) as usize);
        d.setSupportArgumentBuffers(true);
        let state = device.newSamplerStateWithDescriptor(&d)?;
        let id = resource_id(state.gpuResourceID());
        self.samplers.insert(key, (state, id));
        Some(id)
    }

    /// The table entry for a unit, with its texture made or refreshed, and the
    /// VRAM that drawing reads directly. None if the DMA object is missing or
    /// Metal cannot make the texture.
    pub fn bind(&mut self, gpu: &mut Gpu, unit: &Unit, mem: &mut dyn Memory) -> Option<(UnitTable, Option<(usize, usize)>)> {
        let border = unit.sampler.wrap.contains(&Wrap::Border) && unit.sampler.border != 0;
        let (id, direct) = self.texture(gpu, unit, border, mem)?;
        let device = gpu.device;
        let s = &unit.sampler;
        let sampler = self.sampler(device, s, false)?;
        let white = if border { self.sampler(device, s, true)? } else { sampler };
        let wrap = wrap_code(s.wrap[0]) | wrap_code(s.wrap[1]) << 8 | (border as u32) << 24;
        Some((UnitTable { texture: id, sampler, white, border: s.border, bias: s.bias as f32 / 256.0, wrap, nudge: unit.nudge(), pad: [0; 4] }, direct))
    }

    fn texture(&mut self, gpu: &mut Gpu, unit: &Unit, border: bool, mem: &mut dyn Memory) -> Option<(u64, Option<(usize, usize)>)> {
        let image = &unit.image;
        let dma = mem.dma(image.dma)?;
        let key = Key { image: *image, target: dma.target, base: dma.base };
        let bytes = image.bytes();
        let start = dma.base as usize + image.offset as usize;
        let inside = dma.target == Target::Vram && start + bytes <= mem.vram().len() && image.offset as u64 + bytes as u64 <= dma.limit as u64 + 1;
        let palette: Option<Vec<u8>> = image.palette.map(|p| {
            let mut colors = vec![0; 1024];
            if let Some(dma) = mem.dma(p.dma) {
                read(mem, &dma, p.offset, &mut colors[..p.entries as usize * 4]);
            }
            colors
        });
        let palette_hash = palette.as_deref().map_or(0, hash);

        let mut replace = None;
        if let Some(e) = self.entries.get_mut(&key)
            && !(e.alias && border)
        {
            let written = !e.alias && inside && self.log.written(start, start + bytes, &mut e.seen);
            let compare = !e.alias && !written && e.checked != self.bells && e.used <= self.idle;
            let mut fresh = !written && e.palette == palette_hash;
            let mut now = None;
            if (compare || written) && !(inside && gpu.writes(start, start + bytes)) {
                now = Some(if inside {
                    hash(&mem.vram()[start..start + bytes])
                } else {
                    let mut copy = vec![0; bytes];
                    read(mem, &dma, image.offset, &mut copy);
                    hash(&copy)
                });
                fresh = now == e.hash && e.palette == palette_hash;
                e.checked = self.bells;
            }
            if fresh {
                return Some((use_texture(e, gpu.batch), e.alias.then_some((start, start + bytes))));
            }
            replace = Some(now);
        }
        // The hash of what is about to be copied, if the CPU can see it.
        let source_hash = match replace {
            Some(now) => now,
            None if inside && gpu.writes(start, start + bytes) => None,
            None if inside => Some(hash(&mem.vram()[start..start + bytes])),
            None => {
                let mut copy = vec![0; bytes];
                read(mem, &dma, image.offset, &mut copy);
                Some(hash(&copy))
            }
        };

        if inside
            && !border
            && image.layout == Layout::Linear
            && image.signed == 0
            && !image.texel.wide()
            && start.is_multiple_of(LINEAR_ALIGN)
            && (image.pitch as usize).is_multiple_of(LINEAR_ALIGN)
            && image.pitch as usize >= image.width as usize * image.texel.bytes()
            && unit.shape == Shape::Flat
            && let Some((format, [r, g, b, a])) = alias_format(image.texel)
        {
            let d = unsafe {
                MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(format, image.width as usize, image.height as usize, false)
            };
            d.setUsage(MTLTextureUsage::ShaderRead);
            d.setResourceOptions(MTLResourceOptions::StorageModeShared);
            d.setSwizzle(MTLTextureSwizzleChannels { red: r, green: g, blue: b, alpha: a });
            let texture = gpu.vram.newTextureWithDescriptor_offset_bytesPerRow(&d, start, image.pitch as usize)?;
            let id = resource_id(texture.gpuResourceID());
            let e = Entry { texture, id, alias: true, hash: None, palette: 0, seen: 0, checked: 0, used: 0, bytes: 0 };
            let e = self.entries.entry(key).insert_entry(e).into_mut();
            return Some((use_texture(e, gpu.batch), Some((start, start + bytes))));
        }

        // The texture of draws already in this command buffer must stay as it
        // is, because copies may run before them.
        let old = self.entries.remove(&key).filter(|e| !e.alias);
        self.bytes -= old.as_ref().map_or(0, |e| e.bytes);
        let texture = match old {
            Some(e) if e.used != gpu.batch.serial => e.texture,
            _ => new_texture(gpu.device, unit)?,
        };
        let size = MTLAllocation::allocatedSize(&*texture);
        let source = inside.then_some(start);
        self.copy(gpu, unit, &texture, source, palette.as_deref(), mem, &dma)?;
        self.uploads += 1;
        if self.bytes + size > MAX_BYTES {
            let recent = gpu.batch.serial.saturating_sub(64);
            self.entries.retain(|_, e| e.used >= recent);
            self.bytes = self.entries.values().map(|e| e.bytes).sum();
        }
        self.bytes += size;
        let id = resource_id(texture.gpuResourceID());
        if self.log.writes.last().is_some_and(|w| w.2 == self.log.now) {
            self.log.now += 1;
        }
        let e = Entry {
            texture,
            id,
            alias: false,
            hash: source_hash,
            palette: palette_hash,
            seen: self.log.now,
            checked: self.bells,
            used: 0,
            bytes: size,
        };
        let e = self.entries.entry(key).insert_entry(e).into_mut();
        Some((use_texture(e, gpu.batch), None))
    }

    /// Queues the copy or decoding of all levels.
    #[allow(clippy::too_many_arguments)]
    fn copy(
        &self,
        gpu: &mut Gpu,
        unit: &Unit,
        texture: &MetalTexture,
        start: Option<usize>,
        palette: Option<&[u8]>,
        mem: &mut dyn Memory,
        dma: &crate::Dma,
    ) -> Option<()> {
        let image = &unit.image;
        let bytes = image.bytes();
        let batch = &mut *gpu.batch;
        let (source, start, after) = match start {
            Some(start) => {
                batch.note_read((start, start + bytes));
                (gpu.vram.clone(), start, batch.writes_queued(start, start + bytes))
            }
            None => {
                let (at, to) = batch.space(bytes)?;
                read(mem, dma, image.offset, to);
                (batch.arena(), at, false)
            }
        };
        let palette = match palette {
            Some(p) => batch.put(p)?,
            None => 0,
        };
        let compressed = !matches!(image.layout, Layout::Linear | Layout::Swizzled);
        let block = if image.layout == Layout::Dxt1 { 8 } else { 16 };
        if blits(unit) && start.is_multiple_of(block) {
            let enc = batch.blit(after)?;
            for face in 0..image.faces() {
                let mut at = start + face as usize * image.face_bytes();
                for level in 0..image.levels {
                    let (w, h, _) = image.level_size(level);
                    let row = w.div_ceil(4) as usize * block;
                    unsafe {
                        enc.copyFromBuffer_sourceOffset_sourceBytesPerRow_sourceBytesPerImage_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(
                            &source,
                            at,
                            row,
                            row * h.div_ceil(4) as usize,
                            MTLSize { width: w as usize, height: h as usize, depth: 1 },
                            texture,
                            face as usize,
                            level as usize,
                            MTLOrigin { x: 0, y: 0, z: 0 },
                        );
                    }
                    at += image.level_bytes(level);
                }
            }
            return Some(());
        }
        let arena = batch.arena();
        let enc = batch.compute(after)?;
        enc.setComputePipelineState(&self.kernels[unit.shape as usize]);
        unsafe {
            enc.setTexture_atIndex(Some(texture), 0);
            enc.setBuffer_offset_atIndex(Some(&source), 0, 0);
            enc.setBuffer_offset_atIndex(Some(&arena), 0, 1);
        }
        for face in 0..image.faces() {
            let mut at = start + face as usize * image.face_bytes();
            for level in 0..image.levels {
                let (width, height, depth) = image.level_size(level);
                let masks = if compressed { [0; 3] } else { swizzle_masks(width, height, depth) };
                let d = Decode {
                    at: at as u32,
                    palette: palette as u32,
                    pitch: image.pitch,
                    width,
                    height,
                    masks,
                    texel: image.texel as u32,
                    layout: image.layout as u32,
                    signs: image.signed as u32,
                    level,
                    face,
                    pad: [0; 3],
                };
                let size = MTLSize { width: width as usize, height: height as usize, depth: depth as usize };
                unsafe { enc.setBytes_length_atIndex(NonNull::from(bytes_of(&d)).cast(), size_of::<Decode>(), 2) };
                enc.dispatchThreads_threadsPerThreadgroup(size, MTLSize { width: 8, height: 8, depth: 1 });
                at += image.level_bytes(level);
            }
        }
        Some(())
    }
}

/// The GPU's texture unit reads the image's blocks as they are.
fn blits(unit: &Unit) -> bool {
    !matches!(unit.image.layout, Layout::Linear | Layout::Swizzled) && unit.shape != Shape::Volume && unit.image.signed == 0
}

/// Notes a use in the open command buffer.
fn use_texture(e: &mut Entry, batch: &mut Batch) -> u64 {
    if e.used != batch.serial {
        e.used = batch.serial;
        batch.keep(e.texture.clone());
    }
    batch.bound.push((e.id, e.texture.clone()));
    e.id
}

fn new_texture(device: &ProtocolObject<dyn MTLDevice>, unit: &Unit) -> Option<MetalTexture> {
    let image = &unit.image;
    let format = match image.layout {
        _ if image.depth_format() => MTLPixelFormat::R32Float,
        Layout::Dxt1 if blits(unit) => MTLPixelFormat::BC1_RGBA,
        Layout::Dxt3 if blits(unit) => MTLPixelFormat::BC2_RGBA,
        Layout::Dxt5 if blits(unit) => MTLPixelFormat::BC3_RGBA,
        _ if image.texel.wide() => MTLPixelFormat::RG16Unorm,
        _ => MTLPixelFormat::RGBA8Unorm,
    };
    let d = MTLTextureDescriptor::new();
    d.setTextureType(match unit.shape {
        Shape::Flat => MTLTextureType::Type2D,
        Shape::Cube => MTLTextureType::TypeCube,
        Shape::Volume => MTLTextureType::Type3D,
    });
    d.setPixelFormat(format);
    unsafe {
        d.setWidth(image.width as usize);
        d.setHeight(if image.cube { image.width } else { image.height } as usize);
        d.setDepth(image.depth as usize);
        d.setMipmapLevelCount(image.levels as usize);
    }
    d.setStorageMode(MTLStorageMode::Private);
    d.setUsage(if blits(unit) { MTLTextureUsage::ShaderRead } else { MTLTextureUsage::ShaderRead | MTLTextureUsage::ShaderWrite });
    device.newTextureWithDescriptor(&d)
}

pub(crate) fn library(device: &ProtocolObject<dyn MTLDevice>, source: &str) -> Option<Retained<ProtocolObject<dyn MTLLibrary>>> {
    let options = MTLCompileOptions::new();
    options.setMathMode(MTLMathMode::Safe);
    match device.newLibraryWithSource_options_error(&NSString::from_str(source), Some(&options)) {
        Ok(l) => Some(l),
        Err(e) => {
            eprintln!("kelvin: MSL error: {}", e.localizedDescription());
            None
        }
    }
}

/// The sampling functions fragment functions link to, by name.
pub(crate) fn functions(device: &ProtocolObject<dyn MTLDevice>) -> Option<HashMap<&'static str, Retained<ProtocolObject<dyn MTLFunction>>>> {
    let lib = library(device, &msl::textures())?;
    ["tex_flat", "tex_flat_border", "tex_convolve", "tex_cube", "tex_volume", "tex_volume_border", "tex_shadow"]
        .into_iter()
        .map(|name| Some((name, lib.newFunctionWithName(&NSString::from_str(name))?)))
        .collect()
}
