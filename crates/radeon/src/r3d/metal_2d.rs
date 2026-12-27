//! 2D operations as compute dispatches in the same command stream as the 3D
//! draws, so an operation behind queued draws need not wait for them.

use super::metal::*;
use crate::engine::{Blit, Data};
use objc2::rc::autoreleasepool;
use objc2::runtime::ProtocolObject;
use objc2_foundation::NSString;
use objc2_metal::*;
use std::ptr::NonNull;

#[repr(C)]
#[derive(Clone, Copy)]
struct Args {
    dst_base: u32,
    dst_pitch: u32,
    dst_end: u32,
    x0: u32,
    y0: u32,
    bpp: u32,
    kind: u32,
    src_base: u32,
    src_pitch: u32,
    src_end: u32,
    sx: i32,
    sy: i32,
    swap: u32,
    row_bits: u32,
    lsb_first: u32,
    transparent: u32,
    fg: u32,
    bg: u32,
    fill: u32,
    rop: u32,
    mask: u32,
    cmp_src: u32,
    cmp_src_ref: u32,
    cmp_dst: u32,
    cmp_dst_ref: u32,
    cmp_mask: u32,
    pat_on: [u32; 2],
    pat: [u32; 64],
}

/// The kernels of `msl_2d.metal`.
#[derive(Clone)]
pub(super) struct Kernels {
    plain: ComputePipeline,
    mix: ComputePipeline,
}

/// Where a dispatch reads its source.
enum From {
    Vram,
    Scratch,
    /// At this offset of the arena.
    Arena(usize),
}

impl MetalR3d {
    fn kernels(&mut self) -> Option<Kernels> {
        if self.kernels.is_none() {
            let built = (|| {
                let lib = self.device.newLibraryWithSource_options_error(&NSString::from_str(include_str!("msl_2d.metal")), None);
                let lib = lib.map_err(|e| eprintln!("radeon: MSL error in the 2D kernels: {}", e.localizedDescription())).ok()?;
                let build = |name| {
                    let f = lib.newFunctionWithName(&NSString::from_str(name))?;
                    self.device.newComputePipelineStateWithFunction_error(&f).ok()
                };
                Some(Kernels { plain: build("plain")?, mix: build("mix")? })
            })();
            self.kernels = Some(built);
        }
        self.kernels.clone().flatten()
    }

    /// True if queued or running work writes one of the VRAM ranges, or
    /// reads the one in `write`.
    pub fn conflicts(&mut self, write: Option<(usize, usize)>, read: Option<(usize, usize)>) -> bool {
        let done = self.finished();
        let meets = |set: &[(usize, usize)], r: Option<(usize, usize)>| r.is_some_and(|(s, e)| set.iter().any(|&(a, b)| a < e && s < b));
        let hit = |a: &Arena| meets(&a.dirty, write) || meets(&a.dirty, read) || meets(&a.reads, write);
        self.batch.as_ref().is_some_and(|b| hit(&b.arena)) || self.inflight.iter().any(|(_, a, serial)| *serial > done && hit(a))
    }

    /// Queues `b` after everything queued so far. False if the CPU must do it.
    pub fn blit(&mut self, b: &Blit) -> bool {
        autoreleasepool(|_| self.blit_inner(b).is_some())
    }

    fn blit_inner(&mut self, b: &Blit) -> Option<()> {
        let bpp = b.bpp;
        if !b.dst_base.is_multiple_of(bpp) || !b.dst_pitch.is_multiple_of(bpp) {
            return None;
        }
        let kernels = self.kernels()?;
        let bytes: &[u8] = match b.src.data {
            Data::Bytes(d) => d,
            Data::Bits(d) => words_of(d),
            Data::None | Data::Vram(_) => &[],
        };
        if bytes.len() > ARENA_SIZE / 2 {
            return None;
        }
        if self.batch.as_ref().is_some_and(|x| x.arena.used + bytes.len() + ALIGN > ARENA_SIZE) {
            self.kick();
        }
        let (w, h) = (b.clip.w as usize, b.clip.h as usize);
        let mut args = Args {
            dst_base: b.dst_base as u32,
            dst_pitch: b.dst_pitch as u32,
            dst_end: b.vram_len as u32,
            x0: b.clip.x as u32,
            y0: b.clip.y as u32,
            bpp: bpp as u32,
            kind: 0,
            src_base: 0,
            src_pitch: b.src.pitch as u32,
            src_end: 0,
            sx: b.src.x,
            sy: b.src.y,
            swap: b.src.swap as u32,
            row_bits: b.src.pitch as u32,
            lsb_first: b.src.lsb_first as u32,
            transparent: b.src.transparent as u32,
            fg: b.src.fg,
            bg: b.src.bg,
            fill: b.fill().unwrap_or(0),
            rop: b.rop as u32,
            mask: b.mask,
            cmp_src: b.compare.src.0,
            cmp_src_ref: b.compare.src.1,
            cmp_dst: b.compare.dst.0,
            cmp_dst_ref: b.compare.dst.1,
            cmp_mask: b.compare.mask,
            pat_on: [b.pattern_on as u32, (b.pattern_on >> 32) as u32],
            pat: *b.pattern,
        };
        let mut from = From::Vram;
        let mut gather = None;
        match b.src.data {
            Data::None => {}
            Data::Vram(base) => {
                args.kind = 1;
                args.src_base = base as u32;
                args.src_end = b.vram_len as u32;
                let ((ds, de), (ss, se)) = (b.dst_range(), b.src_range()?);
                if ds < se && ss < de {
                    let row = w * bpp;
                    self.reserve_scratch(row * h)?;
                    gather = Some(Args { dst_base: 0, dst_pitch: row as u32, dst_end: (row * h) as u32, x0: 0, y0: 0, ..args });
                    args = Args { src_base: 0, src_pitch: row as u32, src_end: (row * h) as u32, sx: 0, sy: 0, swap: 0, ..args };
                    from = From::Scratch;
                }
            }
            Data::Bytes(d) => {
                args.kind = 1;
                args.src_end = d.len() as u32;
            }
            Data::Bits(d) => {
                args.kind = 2;
                args.src_end = d.len() as u32;
            }
        }
        let (vram, scratch) = (self.vram.clone(), self.scratch.clone());
        let batch = self.open()?;
        if !bytes.is_empty() {
            from = From::Arena(batch.arena.put(bytes)?);
        }
        let enc = Self::compute_encoder(batch)?;
        batch.arena.note_write(b.dst_range());
        if let Some(r) = b.src_range() {
            batch.arena.note_read(r);
        }
        let arena = &batch.arena.buf;
        let dispatch = |pipeline: &ComputePipeline, dst: &Buffer, args: &Args, src: (&Buffer, usize)| {
            enc.setComputePipelineState(pipeline);
            unsafe {
                enc.setBuffer_offset_atIndex(Some(dst), 0, 0);
                enc.setBytes_length_atIndex(NonNull::from(args).cast(), size_of::<Args>(), 1);
                enc.setBuffer_offset_atIndex(Some(src.0), src.1, 2);
            }
            let group = MTLSize { width: pipeline.threadExecutionWidth(), height: 8, depth: 1 };
            enc.dispatchThreads_threadsPerThreadgroup(MTLSize { width: w, height: h, depth: 1 }, group);
        };
        if let (Some(g), Some(s)) = (&gather, &scratch) {
            dispatch(&kernels.plain, s, g, (&vram, 0));
        }
        let src = match (from, &scratch) {
            (From::Arena(at), _) => (arena, at),
            (From::Scratch, Some(s)) => (s, 0),
            _ => (&vram, 0),
        };
        dispatch(if b.plain() { &kernels.plain } else { &kernels.mix }, &vram, &args, src);
        self.submit_when_due();
        Some(())
    }

    fn reserve_scratch(&mut self, len: usize) -> Option<()> {
        if self.scratch.as_ref().is_none_or(|s| s.length() < len) {
            let len = len.next_multiple_of(4 << 20);
            self.scratch = Some(self.device.newBufferWithLength_options(len, MTLResourceOptions::StorageModePrivate)?);
        }
        Some(())
    }

    fn compute_encoder(batch: &mut Batch) -> Option<objc2::rc::Retained<ProtocolObject<dyn MTLComputeCommandEncoder>>> {
        if batch.compute.is_none() {
            batch.end_encoders();
            batch.compute = Some(batch.cmd.computeCommandEncoder()?);
        }
        batch.compute.clone()
    }
}
