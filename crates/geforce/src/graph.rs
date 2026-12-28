//! PGRAPH: channel contexts, objects on subchannels, notifiers and
//! interrupts. 2D objects run in `twod`, 3D ones in `kelvin`.
//!
//! Object and interrupt handling follow envytools' docs/hw/graph and nouveau's
//! nvkm/engine/gr/nv04.c, nv10.c and nv20.c. What the Xbox does differently
//! follows xemu's hw/xbox/nv2a/pgraph and nxdk's pbkit (openxdk's authors).

use std::collections::VecDeque;

use kelvin::{Chip, Dma, Engine, Event, Order, Target};

use crate::celsius::{self, CLASS_CELSIUS};
use crate::mem::{DmaObject, ramin_word};
use crate::regs::*;
use crate::twod::{SubchannelState, TwoD};
use crate::{BusMemory, GeForce};

pub(crate) const CLASS_NULL: u32 = 0x30;
const CLASS_KELVIN: u32 = kelvin::CLASS_NV20 as u32;
const CLASS_M2MF: u32 = 0x39;

/// Bits of an object's first word.
pub(crate) mod object {
    pub const CHROMA: u32 = 1 << 12;
    pub const CLIP: u32 = 1 << 13;
    pub const SWIZZLE: u32 = 1 << 14;
    pub const OPERATION_SHIFT: u32 = 15;
}

const CONTEXT_LOADED: u32 = 1;
/// Word of a context image that says which saved context it stands for.
const CONTEXT_TAG: u32 = 4;
/// Word of a context image that holds PGRAPH_SURFACE. Drivers advance the read
/// index there when the channel that flips is not the loaded one.
const CONTEXT_SURFACE: u32 = 0xb8;
/// Where the vertex constants are in the NV2A's context image.
const CONTEXT_CONSTANTS: u32 = 0x231c;
/// Saved contexts kept before those whose images are gone are dropped.
const SAVED_CONTEXTS: usize = 40;
const CACHE_WORDS: u32 = 40;

/// All of PGRAPH's state that belongs to a channel.
#[derive(Default, snapshot::Snap)]
pub(crate) struct Channel {
    pub kelvin: kelvin::Context,
    /// The 3D object waits until the buffer that it draws to next has left the screen.
    flip_stalled: bool,
    pub two_d: TwoD,
    pub sub: [SubchannelState; 8],
    /// PGRAPH's object cache, while the channel is not loaded.
    cache: Vec<u32>,
    /// The parameter of a NOTIFY method that waits for the method after it.
    notify: Option<u32>,
}

#[derive(Default, snapshot::Snap)]
struct Saved {
    tag: u32,
    image: u32,
    channel: Box<Channel>,
}

/// Something the drawing before it has to finish for.
#[derive(Clone, Copy, Debug)]
struct Notifier {
    after: u64,
    /// Instance address of the DMA object, and the offset in it.
    dma: u32,
    offset: u32,
    interrupt: u32,
    /// The method that set it off, which the driver tells apart from NOTIFY itself.
    subc: u32,
    method: u32,
    data: u32,
}

/// The surface indices of the blit class's flip methods.
#[derive(Clone, Copy, Default, Debug, snapshot::Snap)]
struct Flip {
    read: u32,
    write: u32,
    modulo: u32,
    /// The frame whose vertical blank moves the read index.
    at_frame: Option<u64>,
    waiting: bool,
}

#[derive(snapshot::Snap)]
pub(crate) struct Graph {
    engine: Engine,
    pub channel: Box<Channel>,
    saved: Vec<Saved>,
    next_tag: u32,
    flip: Flip,
    #[snap(skip)]
    notifiers: VecDeque<Notifier>,
    /// Methods, 2D operations and unknown methods so far.
    #[snap(skip)]
    pub methods: u64,
    #[snap(skip)]
    pub blits: u64,
    /// How often the picture on screen moved to another buffer.
    #[snap(skip)]
    pub flips: u64,
    #[snap(skip)]
    pub unknown: u64,
}

impl Graph {
    pub fn new(chip: Chip) -> Self {
        Graph {
            engine: Engine::new(chip),
            channel: Box::default(),
            saved: Vec::new(),
            next_tag: 1,
            flip: Flip::default(),
            notifiers: VecDeque::new(),
            methods: 0,
            blits: 0,
            flips: 0,
            unknown: 0,
        }
    }

    /// The contexts in instance memory outlast the engine: drivers reset it to change the mode.
    pub fn reset(&mut self) {
        self.engine.reset();
        self.notifiers.clear();
        *self.channel = Default::default();
        self.flip = Flip::default();
    }

    pub fn doorbell(&mut self) {
        self.engine.doorbell();
    }

    pub fn flush(&mut self) {
        self.engine.flush();
    }

    pub fn busy(&self) -> bool {
        self.engine.busy() || !self.notifiers.is_empty()
    }

    pub fn flip_waits(&self) -> bool {
        self.flip.waiting || self.channel.flip_stalled
    }

    /// Whether time alone changes something here.
    pub fn waits(&self) -> bool {
        self.busy() || self.flip.at_frame.is_some()
    }

    /// Whether a vertical blank lets drawing go on.
    pub fn waits_for_vblank(&self) -> bool {
        self.flip.at_frame.is_some()
    }

    /// Frames are counted anew, and it is `now`.
    pub fn restart_frame(&mut self, now: u64) {
        self.flip.at_frame = self.flip.at_frame.map(|_| now + 1);
    }

    /// Whether unfinished drawing goes to VRAM between `start` and `end`.
    pub fn writes_pending(&mut self, start: usize, end: usize) -> bool {
        self.engine.writes_pending(start, end)
    }

    pub fn settle(&mut self, reads: &[(usize, usize)], writes: &[(usize, usize)]) {
        self.engine.settle(reads, writes);
    }

    pub fn vram_written(&mut self, start: usize, end: usize) {
        self.engine.vram_written(start, end);
    }

    pub fn engine_mut(&mut self) -> &mut Engine {
        &mut self.engine
    }

    pub fn stats(&self) -> kelvin::Stats {
        self.engine.stats()
    }
}

/// What the 3D engine reaches of the card. Its handles are instance addresses.
struct EngineMemory<'a> {
    vram: &'a mut [u8],
    bus: &'a mut dyn BusMemory,
    now: u64,
    /// The VRAM is the guest's memory.
    unified: bool,
}

impl kelvin::Memory for EngineMemory<'_> {
    fn vram(&mut self) -> &mut [u8] {
        self.vram
    }

    fn dma(&mut self, handle: u32) -> Option<Dma> {
        if handle == 0 {
            return None;
        }
        let o = DmaObject::load(self.vram, handle, self.unified);
        if o.class == CLASS_NULL {
            return None;
        }
        let target = if o.vram { Target::Vram } else { Target::System };
        let size = self.vram.len() as u32;
        let base = if o.vram { o.base() % size } else { 0 };
        // The Xbox's drivers make objects of 128 MiB whatever the memory is.
        let limit = if self.unified { o.limit.min(size - 1 - base) } else { o.limit };
        Some(Dma { handle, target, base, limit })
    }

    fn read(&mut self, dma: &Dma, offset: u32, buf: &mut [u8]) {
        DmaObject::load(self.vram, dma.handle, self.unified).read(self.vram, self.bus, offset, buf);
    }

    fn write(&mut self, dma: &Dma, offset: u32, data: &[u8]) {
        DmaObject::load(self.vram, dma.handle, self.unified).write(self.vram, self.bus, offset, data);
    }

    fn now(&mut self) -> u64 {
        self.now
    }
}

/// The word that holds an object's own instance address. Words 0 to 2 are the
/// first three of its entry in instance memory, and word 4 is the last.
pub(crate) const INSTANCE: u32 = 3;

/// Register that holds word `word` of the object on subchannel `subc`.
fn cached(subc: u32, word: u32) -> u32 {
    PGRAPH_CTX_CACHE + word * 0x20 + subc * 4
}

impl GeForce {
    pub(crate) fn reset_graph(&mut self) {
        for r in (PGRAPH..PGRAPH + 0x8000).step_by(4) {
            self.set_reg(r, 0);
        }
        // Nouveau expects methods to get in after a reset.
        self.set_reg(PGRAPH_FIFO, 1);
        self.graph.reset();
    }

    pub(crate) fn graph_read(&mut self, reg: u32) -> u32 {
        match reg {
            PGRAPH_STATUS => self.graph.busy() as u32 | (self.graph.flip_waits() as u32) << 20,
            PGRAPH_SURFACE => {
                let (f, k) = (self.graph.flip, self.graph.channel.kelvin.flip);
                f.write << 8 | f.read << 12 | f.modulo << 16 | k.write << 20 | k.read << 24 | k.modulo << 28
            }
            PGRAPH_RDI_DATA if self.is_nv2a() => self.table_word(None),
            PGRAPH_PATTERN_COLOR_0 if self.is_nv2a() => self.graph.channel.two_d.pattern_color(),
            PGRAPH_PARAMETER_A if self.is_nv2a() => self.graph.channel.kelvin.reg(kelvin::methods::SET_ZSTENCIL_CLEAR_VALUE),
            PGRAPH_PARAMETER_B if self.is_nv2a() => self.graph.channel.kelvin.reg(kelvin::methods::SET_COLOR_CLEAR_VALUE),
            _ => self.reg(reg),
        }
    }

    /// The word of PGRAPH's internal memories that PGRAPH_RDI_INDEX selects, which it then moves
    /// on. Only the vertex constants are behind it here.
    fn table_word(&mut self, write: Option<u32>) -> u32 {
        let index = self.reg(PGRAPH_RDI_INDEX);
        self.set_reg(PGRAPH_RDI_INDEX, index & !0x1ffc | (index + 4) & 0x1ffc);
        let word = (index >> 2 & 0x7ff) as usize;
        let (row, column) = (word / 4, 3 - word % 4);
        if !matches!(index >> 16 & 0x1ff, RDI_VERTEX_CONSTANTS_0 | RDI_VERTEX_CONSTANTS_1) || row >= kelvin::CONSTANTS {
            return 0;
        }
        let context = &mut self.graph.channel.kelvin;
        if let Some(v) = write {
            context.set_constant(row, column, v);
        }
        context.constant(row, column)
    }

    pub(crate) fn graph_write(&mut self, reg: u32, written: u32, new: u32) {
        match reg {
            PGRAPH_INTR => {
                self.set_reg(reg, self.reg(reg) & !written);
                if self.reg(reg) & (PGRAPH_INTR_NOTIFY | PGRAPH_INTR_BUFFER_NOTIFY | PGRAPH_INTR_ERROR) == 0 {
                    self.set_reg(PGRAPH_NSOURCE, 0);
                }
                return;
            }
            PGRAPH_STATUS => return,
            PGRAPH_RDI_DATA if self.is_nv2a() => {
                self.table_word(Some(new));
                return;
            }
            PGRAPH_SURFACE => self.set_surface(new),
            PGRAPH_INCREMENT => {
                if new & INCREMENT_READ_2D != 0 {
                    self.advance_flip();
                }
                if new & INCREMENT_READ_3D != 0 {
                    self.graph.channel.kelvin.flip.advance_read();
                    self.end_flip_stall();
                }
                return;
            }
            PGRAPH_CHANNEL_CTX_TRIGGER => {
                let image = self.reg(PGRAPH_CHANNEL_CTX_POINTER) << 4;
                match new & 3 {
                    1 => {
                        self.load_context(image);
                        if self.is_nv2a() {
                            self.load_context_registers(image);
                        }
                    }
                    2 => self.save_context(image),
                    _ => {}
                }
                return;
            }
            _ => {}
        }
        self.set_reg(reg, new);
    }

    fn set_surface(&mut self, v: u32) {
        let field = |shift: u32| v >> shift & 7;
        let f = &mut self.graph.flip;
        (f.write, f.read, f.modulo) = (field(8), field(12), field(16));
        let k = &mut self.graph.channel.kelvin.flip;
        (k.write, k.read, k.modulo) = (field(20), field(24), field(28));
        self.end_flip_stall();
    }

    fn advance_flip(&mut self) {
        let f = &mut self.graph.flip;
        f.read = (f.read + 1).checked_rem(f.modulo).unwrap_or(0);
        f.waiting = f.waiting && f.read == f.write;
    }

    fn end_flip_stall(&mut self) {
        let channel = &mut self.graph.channel;
        channel.flip_stalled &= channel.kelvin.flip.stalled();
    }

    /// Raises one of PGRAPH's interrupts for a method.
    fn graph_interrupt(&mut self, intr: u32, source: u32, subc: u32, method: u32, data: u32) {
        let ch = self.reg(PGRAPH_CTX_USER) >> 24 & 0x1f;
        self.trap(intr, source, ch, subc, method, data);
    }

    fn trap(&mut self, intr: u32, source: u32, ch: u32, subc: u32, method: u32, data: u32) {
        self.set_reg(PGRAPH_NSOURCE, source);
        self.set_reg(PGRAPH_TRAPPED_ADDR, ch << 20 | subc << 16 | method);
        self.set_reg(PGRAPH_TRAPPED_DATA, data);
        self.set_reg(PGRAPH_INTR, self.reg(PGRAPH_INTR) | intr);
        if self.graph_interrupted() && !self.is_nv2a() {
            // Methods stay out until the driver has finished, not only until it has acknowledged.
            self.set_reg(PGRAPH_FIFO, self.reg(PGRAPH_FIFO) & !1);
        }
        self.note(|| format!("graph interrupt {intr:#x} source {source:#x}: channel {ch} subchannel {subc} method {method:#x} = {data:#x}"));
    }

    fn graph_interrupted(&self) -> bool {
        self.reg(PGRAPH_INTR) & self.reg(PGRAPH_INTR_EN) != 0
    }

    /// Whether PGRAPH takes a method of channel `ch` now, after loading its context if it can.
    pub(crate) fn graph_ready(&mut self, ch: u32) -> bool {
        if self.reg(PGRAPH_FIFO) & 1 == 0 || self.graph_interrupted() || self.graph.flip_waits() {
            return false;
        }
        let control = self.reg(PGRAPH_CTX_CONTROL);
        let valid = control & CTX_CONTROL_CHID_VALID != 0;
        let loaded = self.reg(PGRAPH_CTX_USER) >> 24 & 0x1f;
        if valid && loaded == ch {
            return true;
        }
        if self.reg(PGRAPH_DEBUG_3) & DEBUG_3_HW_CONTEXT_SWITCH == 0 && self.reg(PGRAPH_INTR_EN) & PGRAPH_INTR_CONTEXT_SWITCH != 0 {
            self.trap(PGRAPH_INTR_CONTEXT_SWITCH, 0, ch, 0, 0, 0);
            return false;
        }
        let table = self.reg(PGRAPH_CHANNEL_CTX_TABLE) << 4;
        if valid {
            let image = self.ramin_read(table + loaded * 4) << 4;
            self.save_context(image);
        }
        let image = self.ramin_read(table + ch * 4) << 4;
        self.load_context(image);
        self.note(|| format!("graph channel {loaded} -> {ch}, context at {image:#x}"));
        self.set_reg(PGRAPH_CTX_USER, ch << 24);
        self.set_reg(PGRAPH_CTX_CONTROL, control | CTX_CONTROL_CHID_VALID);
        true
    }

    /// Puts the loaded context away. Its image in instance memory only gets a
    /// tag, by which `load_context` finds it again.
    fn save_context(&mut self, image: u32) {
        if image == 0 {
            return;
        }
        let surface = self.graph_read(PGRAPH_SURFACE);
        self.ramin_write(image + CONTEXT_SURFACE, surface);
        let mut channel = std::mem::take(&mut self.graph.channel);
        if self.is_nv2a() {
            self.ramin_write(image, self.reg(PGRAPH_CTX_USER));
            for i in 0..4 * kelvin::CONSTANTS {
                self.ramin_write(image + CONTEXT_CONSTANTS + 4 * i as u32, channel.kelvin.constant(i / 4, 3 - i % 4));
            }
        }
        channel.cache = (0..CACHE_WORDS).map(|i| self.reg(PGRAPH_CTX_CACHE + i * 4)).collect();
        if self.graph.saved.len() >= SAVED_CONTEXTS {
            let vram = self.vga.vram();
            self.graph.saved.retain(|s| ramin_word(vram, s.image + CONTEXT_TAG) == s.tag);
        }
        let tag = self.graph.next_tag;
        self.graph.next_tag = tag.wrapping_add(1).max(1);
        self.graph.saved.retain(|s| s.image != image);
        self.graph.saved.push(Saved { tag, image, channel });
        self.ramin_write(image + CONTEXT_TAG, tag);
        self.ramin_write(image, self.ramin_read(image) | CONTEXT_LOADED);
    }

    fn load_context(&mut self, image: u32) {
        let tag = self.ramin_read(image + CONTEXT_TAG);
        let found = self.graph.saved.iter().position(|s| s.image == image && s.tag == tag && tag != 0);
        let channel = match found {
            Some(i) if self.ramin_read(image) & CONTEXT_LOADED != 0 => self.graph.saved.swap_remove(i).channel,
            _ => Box::default(),
        };
        for i in 0..CACHE_WORDS {
            self.set_reg(PGRAPH_CTX_CACHE + i * 4, channel.cache.get(i as usize).copied().unwrap_or(0));
        }
        self.graph.channel = channel;
        let surface = self.ramin_read(image + CONTEXT_SURFACE);
        self.set_surface(surface);
    }

    /// The Xbox's software makes contexts in instance memory itself, so what it can put there counts.
    fn load_context_registers(&mut self, image: u32) {
        let user = self.ramin_read(image);
        self.set_reg(PGRAPH_CTX_USER, user);
        if user & CTX_USER_3D != 0 {
            for i in 0..4 * kelvin::CONSTANTS {
                let v = self.ramin_read(image + CONTEXT_CONSTANTS + 4 * i as u32);
                self.graph.channel.kelvin.set_constant(i / 4, 3 - i % 4, v);
            }
        }
    }

    /// The words of the object on subchannel `subc`.
    pub(crate) fn object_word(&self, subc: u32, word: u32) -> u32 {
        self.reg(cached(subc, word))
    }

    /// Changes a word of the object on `subc`, in instance memory too.
    pub(crate) fn set_object_word(&mut self, subc: u32, word: u32, v: u32) {
        self.set_reg(cached(subc, word), v);
        self.set_reg(PGRAPH_CTX_SWITCH + word * 4, v);
        let instance = self.object_word(subc, INSTANCE) << 4;
        if instance != 0 {
            self.ramin_write(instance + word * 4, v);
        }
    }

    pub(crate) fn object_class(&self, subc: u32) -> u32 {
        self.object_word(subc, 0) & 0xff
    }

    /// Puts the object at instance address `instance` on a subchannel.
    pub(crate) fn bind(&mut self, subc: u32, instance: u32) {
        for (offset, word) in [(0, 0), (4, 1), (8, 2), (12, 4)] {
            let v = self.ramin_read(instance + offset);
            self.set_reg(cached(subc, word), v);
        }
        self.set_reg(cached(subc, INSTANCE), instance >> 4);
        self.select(subc);
    }

    fn select(&mut self, subc: u32) {
        for word in 0..5 {
            self.set_reg(PGRAPH_CTX_SWITCH + word * 4, self.object_word(subc, word));
        }
        self.set_reg(PGRAPH_CTX_USER, self.reg(PGRAPH_CTX_USER) & 0x1f00_0000 | subc << 13);
    }

    /// Runs methods of the object on `subc`, one after the other if
    /// `increasing`. Returns how many of `words` it took.
    pub(crate) fn graph_run(&mut self, subc: u32, method: u32, increasing: bool, words: &[u32], bus: &mut dyn BusMemory) -> usize {
        if self.reg(PGRAPH_CTX_USER) >> 13 & 7 != subc {
            self.select(subc);
        }
        self.graph.methods += words.len() as u64;
        if self.object_class(subc) == CLASS_KELVIN {
            return self.run_kelvin(subc, method, increasing, words, bus);
        }
        if self.object_class(subc) == CLASS_CELSIUS {
            return self.run_celsius(subc, method, increasing, words, bus);
        }
        if self.tracing() {
            let class = self.object_class(subc);
            for (i, w) in words.iter().enumerate().take(if method >= 0x400 { 4 } else { usize::MAX }) {
                let m = if increasing { method + 4 * i as u32 } else { method };
                self.note(|| format!("graph {subc}/{class:#04x} {m:#06x} = {w:#x}"));
            }
        }
        for (i, &data) in words.iter().enumerate() {
            let m = if increasing { method + 4 * i as u32 } else { method };
            if !self.object_method(subc, m, data, bus) {
                self.graph.unknown += 1;
                let class = self.object_class(subc);
                self.note(|| format!("graph unknown method: class {class:#04x} {m:#06x} = {data:#x}"));
            }
            if self.graph.flip.waiting || self.graph_interrupted() {
                return i + 1;
            }
        }
        if method >= 0x400 {
            self.finish_image_words(subc, bus);
        }
        words.len()
    }

    fn run_kelvin(&mut self, subc: u32, method: u32, increasing: bool, words: &[u32], bus: &mut dyn BusMemory) -> usize {
        if self.tracing() {
            for (i, w) in words.iter().enumerate() {
                let m = if increasing { method + 4 * i as u32 } else { method };
                self.note(|| format!("graph {subc}/0x97 {m:#06x} = {w:#x}"));
            }
        }
        let now = self.time();
        let order = if increasing { Order::Increasing } else { Order::Fixed };
        let unified = self.is_nv2a();
        let mut mem = EngineMemory { vram: self.vga.vram_mut(), bus, now, unified };
        let ran = self.graph.engine.run(&mut self.graph.channel.kelvin, method, order, words, &mut mem);
        match ran.event {
            Some(Event::Trap(t)) => self.graph_interrupt(PGRAPH_INTR_ERROR, t.cause.nsource(), subc, t.method, t.data),
            Some(Event::FlipStall) => self.graph.channel.flip_stalled = self.graph.channel.kelvin.flip.modulo != 0,
            None => {}
        }
        let step = if increasing { 4 } else { 0 };
        if let Some(i) = (0..ran.taken).rfind(|&i| method + step * i as u32 == 0x180) {
            self.set_notifier(subc, words[i]);
        }
        if method <= 0x104 && (0..ran.taken).any(|i| method + step * i as u32 == 0x104 && words[i] == 1) {
            // The driver looks at the object in use to see who woke it.
            self.graph_sync(bus);
        }
        ran.taken
    }

    fn run_celsius(&mut self, subc: u32, method: u32, increasing: bool, words: &[u32], bus: &mut dyn BusMemory) -> usize {
        for (i, &data) in words.iter().enumerate() {
            let m = if increasing { method + 4 * i as u32 } else { method };
            let Some(methods) = celsius::translate(&self.graph.channel.kelvin, m, data) else {
                self.graph.unknown += 1;
                self.note(|| format!("graph unknown method: class {CLASS_CELSIUS:#04x} {m:#06x} = {data:#x}"));
                continue;
            };
            for (to, data) in methods.into_iter().flatten() {
                self.run_kelvin(subc, to, false, &[data], bus);
            }
            if self.graph_interrupted() || self.graph.channel.flip_stalled {
                return i + 1;
            }
        }
        words.len()
    }

    /// The driver finds the notifier of an interrupt in the object's words.
    fn set_notifier(&mut self, subc: u32, instance: u32) {
        let word = self.object_word(subc, 1) & 0xffff | instance >> 4 << 16;
        self.set_object_word(subc, 1, word);
    }

    /// Runs a method of a 2D object. False if there is none like it.
    fn object_method(&mut self, subc: u32, method: u32, data: u32, bus: &mut dyn BusMemory) -> bool {
        let class = self.object_class(subc);
        let known = match (class, method) {
            (_, 0x100 | 0x108 | 0x10c) => true,
            (_, 0x104) => {
                self.graph.channel.notify = Some(data);
                return true;
            }
            (_, 0x180) => {
                self.set_notifier(subc, data);
                true
            }
            (0x9f, 0x120..=0x134) => {
                self.flip_method(method, data);
                true
            }
            (CLASS_M2MF, 0x328) => {
                self.copy_lines(subc, bus);
                self.notify(subc, (method, data), 0x10, if data & 1 != 0 { PGRAPH_INTR_BUFFER_NOTIFY } else { 0 }, bus);
                true
            }
            (CLASS_NULL, _) => true,
            _ => self.two_d_method(subc, class, method, data, bus),
        };
        if let Some(how) = self.graph.channel.notify.take() {
            self.notify(subc, (method, data), 0, if how & 1 != 0 { PGRAPH_INTR_NOTIFY } else { 0 }, bus);
        }
        known
    }

    fn flip_method(&mut self, method: u32, data: u32) {
        let frame = self.frame();
        let f = &mut self.graph.flip;
        match method {
            0x120 => f.read = data & 7,
            0x124 => f.write = data & 7,
            0x128 => f.modulo = data & 7,
            0x12c => f.write = (f.write + 1).checked_rem(f.modulo).unwrap_or(0),
            0x130 => f.waiting = f.read == f.write && f.modulo != 0,
            _ => f.at_frame = Some(frame + 1),
        }
    }

    /// Tells the driver through the object's notifier, and by an interrupt if
    /// `interrupt` names one, that everything so far is done.
    fn notify(&mut self, subc: u32, (method, data): (u32, u32), offset: u32, interrupt: u32, bus: &mut dyn BusMemory) {
        if interrupt != 0 {
            // The driver looks at the object in use to see who woke it.
            self.graph_sync(bus);
        }
        let style = if offset == 0 { NOTIFY_AWAKEN } else { NOTIFY_BUFFER_AWAKEN };
        self.set_notify_style(style, interrupt != 0);
        let dma = self.object_word(subc, 1) >> 16 << 4;
        let after = if self.graph.engine.busy() { self.graph.engine.fence() } else { 0 };
        self.graph.notifiers.push_back(Notifier { after, dma, offset, interrupt, subc, method, data });
        self.deliver_notifiers(bus);
    }

    fn set_notify_style(&mut self, awaken: u32, on: bool) {
        self.set_reg(PGRAPH_NOTIFY, self.reg(PGRAPH_NOTIFY) & !awaken | if on { awaken } else { 0 });
    }

    fn deliver_notifiers(&mut self, bus: &mut dyn BusMemory) {
        while let Some(n) = self.graph.notifiers.front().copied().filter(|n| n.after <= self.graph.engine.finished()) {
            self.graph.notifiers.pop_front();
            let now = self.time();
            if n.dma != 0 {
                let mut record = [0; 16];
                record[..8].copy_from_slice(&now.to_le_bytes());
                let dma = self.dma_object(n.dma);
                self.dma_write(&dma, bus, n.offset, &record);
            }
            if n.interrupt != 0 {
                self.graph_interrupt(n.interrupt, NSOURCE_NOTIFICATION, n.subc, n.method, n.data);
            }
        }
    }

    /// Acts on what time and the GPU have finished.
    pub(crate) fn graph_catch_up(&mut self, bus: &mut dyn BusMemory) {
        if self.graph.flip.at_frame.is_some_and(|f| self.frame() >= f) {
            self.graph.flip.at_frame = None;
            self.advance_flip();
        }
        if self.graph.busy() {
            let (now, unified) = (self.time(), self.is_nv2a());
            let woken = self.graph.engine.poll(&mut EngineMemory { vram: self.vga.vram_mut(), bus, now, unified });
            self.kelvin_notified(woken);
            self.deliver_notifiers(bus);
        }
    }

    fn kelvin_notified(&mut self, woken: u32) {
        if woken > 0 {
            self.set_notify_style(NOTIFY_AWAKEN, true);
            self.graph_interrupt(PGRAPH_INTR_NOTIFY, NSOURCE_NOTIFICATION, self.reg(PGRAPH_CTX_USER) >> 13 & 7, 0x100, 0);
        }
    }

    /// Waits until everything drawn is in memory.
    pub(crate) fn graph_sync(&mut self, bus: &mut dyn BusMemory) {
        if self.graph.busy() {
            let (now, unified) = (self.time(), self.is_nv2a());
            let woken = self.graph.engine.sync(&mut EngineMemory { vram: self.vga.vram_mut(), bus, now, unified });
            self.kelvin_notified(woken);
            self.deliver_notifiers(bus);
        }
    }
}
