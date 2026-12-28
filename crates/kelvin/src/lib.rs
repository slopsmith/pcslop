//! The 3D engine of NVIDIA's NV2x chips: class 0x0097, "Kelvin", of the
//! GeForce 3 (NV20) and, with a second vertex unit, of the Xbox (NV2A).
//!
//! This crate is the engine only. The card around it (PCI, PFIFO, RAMHT,
//! PGRAPH's registers and interrupts, the 2D classes, scanout) routes the
//! methods of a Kelvin object here and acts on what comes back:
//!
//! ```text
//! PFIFO -> card -> Engine::run(ctx, method, data, mem) -> Ran { taken, event }
//!                  Engine::poll(mem, now)              -> finished notifiers
//! ```
//!
//! # Order and time
//!
//! With Metal, drawing is queued: `run` returns long before the pixels are in
//! VRAM. Every command buffer has a serial number, and [`Engine::finished`]
//! says how far the GPU is. The engine itself keeps everything it writes to
//! memory for the guest in order with its drawing: semaphore releases,
//! occlusion reports and notifiers go out from [`Engine::poll`] once the
//! drawing before them is done. What the card does on its own has three ways
//! to stay in order:
//!
//! - An effect that must come after the drawing so far (a flip, a notifier or
//!   an interrupt of another class): take [`Engine::fence`] and hold the
//!   effect back until `finished()` reaches that number.
//! - CPU access to a range of VRAM (a 2D blit, a read by the driver through a
//!   register window, a loaded snapshot): call [`Engine::settle`] first, and
//!   [`Engine::vram_written`] after writes.
//! - Scanout, which must not stall: ask [`Engine::writes_pending`] and show
//!   the previous picture if the buffer is still being drawn.
//!
//! Direct guest access through the framebuffer BAR needs no call: a driver
//! waits for a notifier or an idle engine before it touches a surface. Report
//! PGRAPH as busy while [`Engine::busy`] is true.

mod context;
pub mod methods;

pub use context::Context;

/// Object classes this engine executes.
pub const CLASS_NV20: u16 = 0x0097;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Chip {
    /// GeForce 3.
    #[default]
    Nv20,
    /// The Xbox's chip. Its VRAM is the machine's whole memory, so its card
    /// reports every DMA object as [`Target::Vram`].
    Nv2a,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Target {
    #[default]
    Vram,
    /// Guest memory over PCI or AGP.
    System,
}

/// A DMA object as the card found it in instance memory.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Dma {
    /// The value SET_CONTEXT_DMA_* had, for the card to find the object again
    /// when the engine reads or writes through it.
    pub handle: u32,
    pub target: Target,
    /// VRAM offset of the object's first byte. The engine ignores it for
    /// [`Target::System`], whose pages the card translates.
    pub base: u32,
    /// Offset of the last byte the object covers.
    pub limit: u32,
}

/// What the engine reaches through the card.
pub trait Memory {
    /// All of VRAM. With Metal running this must be the slice given to
    /// [`Engine::start_metal`].
    fn vram(&mut self) -> &mut [u8];

    /// The DMA object a SET_CONTEXT_DMA_* method bound. `handle` is that
    /// method's data as the card passed it to [`Engine::run`]: a RAMHT handle
    /// or an instance address, whichever the card prefers. None for handle 0
    /// and for objects that do not exist. Called at least once per draw and
    /// bound object, so it should be cheap.
    fn dma(&mut self, handle: u32) -> Option<Dma>;

    /// Reads `buf.len()` bytes at `offset` into a [`Target::System`] object.
    /// The engine has checked the limit. Bytes that cannot be read are zero.
    fn read(&mut self, dma: &Dma, offset: u32, buf: &mut [u8]);

    /// Writes into a [`Target::System`] object, as `read` reads.
    fn write(&mut self, dma: &Dma, offset: u32, data: &[u8]);

    /// PTIMER's time in nanoseconds, for notifiers and reports.
    fn now(&mut self) -> u64;
}

/// Something [`Engine::run`] stopped for. The method that caused it counts as
/// taken; the card continues with the rest after it has acted.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Event {
    /// FLIP_STALL with `Context::flip` saying that no buffer is free. The
    /// card must not run this channel's methods until `Flip::stalled` is
    /// false. Its own clock or a PGRAPH_INCREMENT write from the guest moves
    /// the read index.
    FlipStall,
    /// PGRAPH's error interrupt. Hardware stops fetching methods until the
    /// guest acknowledges it.
    Trap(Trap),
}

/// The causes that PGRAPH's NSOURCE register reports.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Cause {
    /// NO_OPERATION with a parameter: the driver's software method.
    Notification,
    /// A method's data is invalid.
    DataError,
    /// A DMA object is missing or too small for a surface or a report.
    ProtectionError,
    /// The class has no such method.
    IllegalMethod,
}

impl Cause {
    /// This cause's bit in NV_PGRAPH_NSOURCE.
    pub const fn nsource(self) -> u32 {
        match self {
            Cause::Notification => 1 << 0,
            Cause::DataError => 1 << 1,
            Cause::ProtectionError => 1 << 2,
            Cause::IllegalMethod => 1 << 6,
        }
    }
}

/// What PGRAPH's TRAPPED_ADDR and TRAPPED_DATA report. The card adds channel
/// and subchannel.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Trap {
    pub cause: Cause,
    pub method: u32,
    pub data: u32,
}

/// The result of [`Engine::run`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[must_use]
pub struct Ran {
    /// Words of data consumed, all of them unless `event` is set.
    pub taken: usize,
    pub event: Option<Event>,
}

/// The surface indices of FLIP_STALL, which the PGRAPH_SURFACE register of
/// the card shows.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, snapshot::Snap)]
pub struct Flip {
    pub read: u32,
    pub write: u32,
    pub modulo: u32,
}

impl Flip {
    /// True while the buffer to draw next is still the one shown.
    pub fn stalled(&self) -> bool {
        self.read == self.write
    }

    /// The buffer at the read index has been shown.
    pub fn advance_read(&mut self) {
        self.read = Self::next(self.read, self.modulo);
    }

    /// FLIP_INCREMENT_WRITE, which the engine does itself.
    pub fn advance_write(&mut self) {
        self.write = Self::next(self.write, self.modulo);
    }

    fn next(index: u32, modulo: u32) -> u32 {
        (index + 1).checked_rem(modulo).unwrap_or(0)
    }
}

/// How the data words of one PFIFO packet map to methods.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Order {
    /// Each word goes to the next method, 4 bytes on.
    Increasing,
    /// All words go to the same method.
    Fixed,
}

/// A rectangle copy between two places in VRAM for [`Engine::copy`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Copy2d {
    /// VRAM offset of the first byte to read and to write.
    pub src: usize,
    pub dst: usize,
    /// Bytes from one row to the next.
    pub src_pitch: usize,
    pub dst_pitch: usize,
    /// Bytes per row.
    pub width: usize,
    pub rows: usize,
}

/// A solid rectangle for [`Engine::fill`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Fill2d {
    pub dst: usize,
    pub pitch: usize,
    /// Pixels per row.
    pub width: usize,
    pub rows: usize,
    /// Bytes per pixel: 1, 2 or 4.
    pub bpp: usize,
    pub value: u32,
}

/// Counters since the engine started, for a status display.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Stats {
    pub draws: u64,
    pub vertices: u64,
    /// Draws the CPU renderer did although Metal is running.
    pub cpu_draws: u64,
    pub pipelines: u64,
    pub compile_ms: u64,
    /// Texture images made or refreshed.
    pub uploads: u64,
    /// Command buffers submitted, and times the CPU waited for one.
    pub submits: u64,
    pub waits: u64,
    pub gpu_ms: u64,
}

/// One per card. Drawing state is in a [`Context`] per channel.
///
/// The snapshot of an engine is only the occlusion counter; call
/// [`Engine::sync`] before saving.
#[derive(snapshot::Snap)]
pub struct Engine {
    #[snap(skip)]
    chip: Chip,
    /// Pixels that passed the depth test since CLEAR_REPORT_VALUE.
    zpass: u32,
    #[snap(skip)]
    stats: Stats,
}

impl Engine {
    /// An engine that draws on the CPU.
    pub fn new(chip: Chip) -> Self {
        Engine { chip, zpass: 0, stats: Stats::default() }
    }

    pub fn chip(&self) -> Chip {
        self.chip
    }

    /// Draws with Metal from now on. False if there is no suitable GPU, and
    /// drawing stays on the CPU.
    ///
    /// # Safety
    ///
    /// `vram` must start on a page boundary, be a whole number of pages, and
    /// stay valid at this address until the engine is dropped or
    /// [`Engine::stop_metal`] returns: the GPU writes to it at any time. An
    /// owner of both must drop the engine first.
    pub unsafe fn start_metal(&mut self, vram: &mut [u8]) -> bool {
        let _ = vram;
        false
    }

    /// Waits for the GPU and draws on the CPU from now on.
    pub fn stop_metal(&mut self) {}

    /// Runs the methods of one packet, or of a part of one. `method` is the
    /// byte offset of the first (0x0100 to 0x1ffc). Passing long runs whole
    /// is much faster than one word at a time, above all for inline vertices
    /// and indices.
    ///
    /// The card handles SET_OBJECT and binds `ctx` itself.
    pub fn run(&mut self, ctx: &mut Context, method: u32, order: Order, data: &[u32], mem: &mut dyn Memory) -> Ran {
        let _ = (ctx, method, order, mem);
        Ran { taken: data.len(), event: None }
    }

    /// Runs one method.
    pub fn method(&mut self, ctx: &mut Context, method: u32, data: u32, mem: &mut dyn Memory) -> Option<Event> {
        self.run(ctx, method, Order::Fixed, &[data], mem).event
    }

    /// The guest moved a channel's PUT pointer. It may have written textures
    /// before that, so the engine compares its copies with VRAM at their next
    /// use. Cheap; call it for each write of PUT.
    pub fn doorbell(&mut self) {}

    /// Submits what has been queued. Call it when the FIFO runs empty.
    pub fn flush(&mut self) {}

    /// Submits what has been queued and returns the serial number that
    /// [`Engine::finished`] reaches once all of it is in VRAM.
    pub fn fence(&mut self) -> u64 {
        0
    }

    /// The serial number up to which all work is done. Cheap.
    pub fn finished(&self) -> u64 {
        0
    }

    /// Writes the semaphores, reports and notifiers whose drawing has
    /// finished. Returns how many notifiers asked for an interrupt
    /// (WRITE_THEN_AWAKEN), which PGRAPH raises as its notify interrupt. Call
    /// it regularly while [`Engine::busy`], and before a guest read of a
    /// PGRAPH status register.
    pub fn poll(&mut self, mem: &mut dyn Memory) -> u32 {
        let _ = mem;
        0
    }

    /// True while work is queued or running, or a semaphore, report or
    /// notifier has not been written.
    pub fn busy(&self) -> bool {
        false
    }

    /// Waits until everything is done and written; returns what `poll` does.
    pub fn sync(&mut self, mem: &mut dyn Memory) -> u32 {
        self.poll(mem)
    }

    /// True if queued or running work will write VRAM between `start` and
    /// `end`. Never waits.
    pub fn writes_pending(&mut self, start: usize, end: usize) -> bool {
        let _ = (start, end);
        false
    }

    /// Waits as long as queued work writes the ranges the CPU is about to
    /// read, or reads or writes those it is about to write. Ranges are VRAM
    /// offsets, start and end. Returns at once if nothing is in the way.
    pub fn settle(&mut self, reads: &[(usize, usize)], writes: &[(usize, usize)]) {
        let _ = (reads, writes);
    }

    /// The card or the CPU wrote this range of VRAM, so textures made from it
    /// are looked at again. Guest writes through the BAR come under
    /// [`Engine::doorbell`] instead.
    pub fn vram_written(&mut self, start: usize, end: usize) {
        let _ = (start, end);
    }

    /// Queues a copy in order with the drawing, so that the 2D engine need
    /// not wait. Overlapping rectangles copy as if through a buffer. False if
    /// the card must do it itself, after [`Engine::settle`].
    pub fn copy(&mut self, copy: &Copy2d) -> bool {
        let _ = copy;
        false
    }

    /// Queues a fill, as `copy` does.
    pub fn fill(&mut self, fill: &Fill2d) -> bool {
        let _ = fill;
        false
    }

    /// Forgets everything queued for a reset or before a snapshot is loaded:
    /// waits for the GPU, but drops semaphores, reports and notifiers.
    pub fn reset(&mut self) {
        self.zpass = 0;
    }

    pub fn stats(&self) -> Stats {
        self.stats
    }
}
