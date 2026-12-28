//! PFIFO: methods from the channels' ports or push buffers, through CACHE1,
//! to PGRAPH or the driver.
//!
//! Follows envytools' docs/hw/fifo (dma-pusher and puller), nouveau's nv17
//! channel context layout, and xemu's hw/xbox/nv2a/pfifo.c.

use crate::mem::DmaObject;
use crate::regs::*;
use crate::{BusMemory, GeForce, USER};

const CHANNELS: u32 = 32;
/// The channel that stands for none.
const NO_CHANNEL: u32 = CHANNELS - 1;
const CACHE_ENTRIES: u32 = 128;
const FETCH_WORDS: u32 = 1024;
/// Methods after which another channel with work gets its turn.
const TIMESLICE: u32 = 4096;

const STATE_FIXED_METHOD: u32 = 1;
const STATE_COUNT_SHIFT: u32 = 18;
const STATE_ERROR_SHIFT: u32 = 29;
const SUBROUTINE_ACTIVE: u32 = 1;

mod error {
    pub const CALL_SUBR_ACTIVE: u32 = 1;
    pub const RET_SUBR_INACTIVE: u32 = 3;
    pub const INVALID_CMD: u32 = 4;
    pub const MEM_FAULT: u32 = 6;
}

/// Channel registers and the words of a channel's context in RAMFC that hold them.
const CONTEXT: [(u32, u32); 12] = [
    (0x00, CACHE1_DMA_PUT),
    (0x04, CACHE1_DMA_GET),
    (0x08, CACHE1_REF),
    (0x10, CACHE1_DMA_STATE),
    (0x14, CACHE1_DMA_FETCH),
    (0x18, CACHE1_ENGINE),
    (0x1c, CACHE1_PULL1),
    (0x20, CACHE1_ACQUIRE_VALUE),
    (0x24, CACHE1_ACQUIRE_TIMESTAMP),
    (0x28, CACHE1_ACQUIRE_TIMEOUT),
    (0x2c, CACHE1_SEMAPHORE),
    (0x30, CACHE1_DMA_SUBROUTINE),
];
/// Words of `CONTEXT` that the chip saves without 64-byte contexts.
const SHORT_CONTEXT: usize = 7;
const CONTEXT_INSTANCE: u32 = 0x0c;

/// Methods of the channel itself rather than of an object.
mod channel {
    pub const SET_OBJECT: u32 = 0x00;
    pub const REF_CNT: u32 = 0x50;
    pub const DMA_SEMAPHORE: u32 = 0x60;
    pub const SEMAPHORE_OFFSET: u32 = 0x64;
    pub const SEMAPHORE_ACQUIRE: u32 = 0x68;
    pub const SEMAPHORE_RELEASE: u32 = 0x6c;
}

/// What was in CACHE1 when its channel had to give way.
#[derive(Default, snapshot::Snap)]
struct Parked {
    channel: u32,
    /// The channel's DMA_GET and push buffer, which differ once the driver has set it up anew.
    get: u32,
    push_buffer: u32,
    /// Methods, each followed by its data.
    entries: Vec<u32>,
}

#[derive(Default, snapshot::Snap)]
pub(crate) struct Fifo {
    /// Methods run since the channel got its turn.
    slice: u32,
    /// The puller waits for a semaphore that the CPU may release.
    pub waiting_for_memory: bool,
    parked: Vec<Parked>,
    /// The push buffer's words from offset `fetched_at` on.
    #[snap(skip)]
    fetched: Vec<u32>,
    #[snap(skip)]
    fetched_at: u32,
    #[snap(skip)]
    push_buffer: Option<DmaObject>,
}

impl Fifo {
    /// Instance memory or the push buffer's position changed.
    pub fn forget_fetched(&mut self) {
        self.push_buffer = None;
        self.fetched.clear();
    }
}

/// What a method led to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Pulled {
    Done,
    /// It has to run again later.
    Stalled,
    /// The driver has to look at it.
    Error(u32),
}

struct Hashed {
    instance: u32,
    graphics: bool,
}

impl GeForce {
    pub(crate) fn reset_fifo(&mut self) {
        for r in (PFIFO..PFIFO + 0x2000).step_by(4) {
            self.set_reg(r, 0);
        }
        self.fifo = Fifo::default();
    }

    pub(crate) fn fifo_channel(&self) -> u32 {
        self.reg(CACHE1_PUSH1) & (CHANNELS - 1)
    }

    fn cache_used(&self) -> u32 {
        (self.reg(CACHE1_PUT).wrapping_sub(self.reg(CACHE1_GET)) / 4) % CACHE_ENTRIES
    }

    fn cache_status(&self) -> u32 {
        match self.cache_used() {
            0 => 1 << 4,
            n if n == CACHE_ENTRIES - 1 => 1 << 8,
            _ => 0,
        }
    }

    pub(crate) fn fifo_read(&mut self, reg: u32) -> u32 {
        let v = self.reg(reg);
        match reg {
            PFIFO_CACHE0_STATUS => 1 << 4,
            CACHE1_STATUS => self.cache_status(),
            CACHE1_DMA_CTL => v | 1 << 31,
            PFIFO_RUNOUT_STATUS => match self.reg(PFIFO_RUNOUT_PUT) == self.reg(PFIFO_RUNOUT_GET) {
                true => 1 << 4,
                false => 1,
            },
            CACHE1_DMA_PUSH => {
                let idle = self.reg(CACHE1_DMA_GET) == self.reg(CACHE1_DMA_PUT);
                v & (DMA_PUSH_ACCESS | DMA_PUSH_SUSPENDED) | if idle { DMA_PUSH_EMPTY } else { DMA_PUSH_BUSY * (v & 1) }
            }
            _ => v,
        }
    }

    pub(crate) fn fifo_write(&mut self, reg: u32, written: u32, new: u32) {
        match reg {
            PFIFO_INTR => return self.set_reg(reg, self.reg(reg) & !written),
            CACHE1_STATUS | PFIFO_RUNOUT_STATUS | PFIFO_CACHE0_STATUS => return,
            CACHE1_PUT | CACHE1_GET => return self.set_reg(reg, (new % (CACHE_ENTRIES * 4)) & !3),
            CACHE1_DMA_PUT => self.graph.doorbell(),
            CACHE1_DMA_PUSH | CACHE1_DMA_INSTANCE | CACHE1_DMA_GET => self.fifo.forget_fetched(),
            _ => {}
        }
        self.set_reg(reg, new);
    }

    /// RAMFC address of a channel's context.
    fn context_at(&self, ch: u32) -> u32 {
        let v = self.reg(PFIFO_RAMFC);
        ((v & 0xffe) << 8) + ch * self.context_size()
    }

    fn context_size(&self) -> u32 {
        if self.reg(PFIFO_RAMFC) & 1 << 16 != 0 { 64 } else { 32 }
    }

    fn context_words(&self) -> &'static [(u32, u32)] {
        if self.context_size() == 64 { &CONTEXT } else { &CONTEXT[..SHORT_CONTEXT] }
    }

    /// Puts another channel into CACHE1.
    fn switch_channel(&mut self, to: u32) {
        let from = self.fifo_channel();
        if from != NO_CHANNEL {
            let at = self.context_at(from);
            for &(word, reg) in self.context_words() {
                self.ramin_write(at + word, self.reg(reg));
            }
            let instance = self.reg(CACHE1_DMA_INSTANCE) & 0xffff | self.reg(CACHE1_DMA_DCOUNT) << 14 & 0xffff_0000;
            self.ramin_write(at + CONTEXT_INSTANCE, instance);
        }
        let at = self.context_at(to);
        for &(word, reg) in self.context_words() {
            let v = self.ramin_read(at + word);
            self.set_reg(reg, v);
        }
        let instance = self.ramin_read(at + CONTEXT_INSTANCE);
        self.set_reg(CACHE1_DMA_INSTANCE, instance & 0xffff);
        self.set_reg(CACHE1_DMA_DCOUNT, instance >> 14 & 0x3fffc);
        let dma = self.reg(PFIFO_MODE) >> to & 1;
        self.set_reg(CACHE1_PUSH1, to | (dma * PUSH1_DMA));
        // Nouveau never turns the pusher on, and off when it removes a channel, so a new channel must do it.
        let failed = self.reg(CACHE1_DMA_STATE) >> STATE_ERROR_SHIFT & 7 != 0;
        self.set_reg(CACHE1_DMA_PUSH, (dma * DMA_PUSH_ACCESS) | if failed { DMA_PUSH_SUSPENDED } else { 0 });
        self.set_reg(PFIFO_DMA_PENDING, self.reg(PFIFO_DMA_PENDING) & !(1 << to));
        if from != to {
            self.note(|| format!("fifo channel {from} -> {to}"));
        }
        self.fifo.forget_fetched();
        self.fifo.waiting_for_memory = false;
        self.fifo.slice = 0;
        self.unpark();
    }

    /// Where the FIFO is, and why it does not move on, for the status text.
    pub(crate) fn describe_fifo(&self) -> String {
        let r = |reg| self.reg(reg);
        let mut text = format!(" | fifo channel {} at {:#x} of {:#x}", self.fifo_channel(), r(CACHE1_DMA_GET), r(CACHE1_DMA_PUT));
        for (why, holds) in [
            ("semaphore", self.fifo.waiting_for_memory),
            ("flip", self.graph.flip_waits()),
            ("pusher", !self.pusher_ready()),
            ("puller", !self.puller_ready()),
            ("caches off", r(PFIFO_CACHES) & 1 == 0),
            ("pgraph off", r(PGRAPH_FIFO) & 1 == 0),
        ] {
            if holds {
                text += &format!(", {why}");
            }
        }
        text + &format!(", cache {:#x}-{:#x}, pending {:#x}", r(CACHE1_GET), r(CACHE1_PUT), r(PFIFO_DMA_PENDING))
    }

    fn dma_idle(&self) -> bool {
        self.reg(CACHE1_PUSH1) & PUSH1_DMA == 0 || self.reg(CACHE1_DMA_GET) == self.reg(CACHE1_DMA_PUT)
    }

    /// Gives CACHE1 to the next channel with work if the present one has none, had enough, or waits.
    fn next_channel(&mut self) -> bool {
        let pending = self.reg(PFIFO_DMA_PENDING) & self.reg(PFIFO_MODE);
        if pending == 0 || self.reg(PFIFO_CACHES) & 1 == 0 || self.reg(CACHE1_PUSH0) & 1 == 0 {
            return false;
        }
        let waiting = self.fifo.waiting_for_memory;
        if self.cache_used() != 0 && !waiting {
            return false;
        }
        if !self.dma_idle() && !waiting && self.fifo.slice < TIMESLICE {
            return false;
        }
        let from = self.fifo_channel();
        if !self.dma_idle() || self.cache_used() != 0 {
            if self.cache_used() != 0 {
                self.park();
            }
            self.set_reg(PFIFO_DMA_PENDING, pending | 1 << from);
        }
        let order = pending.rotate_right(from + 1);
        self.switch_channel((from + 1 + order.trailing_zeros()) % CHANNELS);
        true
    }

    /// Empties CACHE1 so that another channel can have it.
    fn park(&mut self) {
        let mut entries = Vec::new();
        while self.cache_used() != 0 {
            let at = self.reg(CACHE1_GET);
            entries.extend([self.reg(CACHE1_METHOD + at * 2), self.reg(CACHE1_DATA + at * 2)]);
            self.set_reg(CACHE1_GET, (at + 4) % (CACHE_ENTRIES * 4));
        }
        self.fifo.parked.push(Parked {
            channel: self.fifo_channel(),
            get: self.reg(CACHE1_DMA_GET),
            push_buffer: self.reg(CACHE1_DMA_INSTANCE) & 0xffff,
            entries,
        });
    }

    fn unpark(&mut self) {
        let ch = self.fifo_channel();
        let Some(i) = self.fifo.parked.iter().position(|p| p.channel == ch) else { return };
        let p = self.fifo.parked.swap_remove(i);
        if (p.get, p.push_buffer) != (self.reg(CACHE1_DMA_GET), self.reg(CACHE1_DMA_INSTANCE) & 0xffff) {
            return;
        }
        for e in p.entries.as_chunks::<2>().0 {
            self.put_in_cache(e[0] >> 13, e[0] & 0x1ffc, e[1]);
        }
    }

    /// Moves the FIFO on by a method or a packet. False if it can do nothing now.
    pub(crate) fn fifo_step(&mut self, bus: &mut dyn BusMemory) -> bool {
        self.graph_catch_up(bus);
        self.pull(bus) || self.push(bus) || self.next_channel()
    }

    /// Whether `fifo_step` may find something to do later without a register write.
    pub(crate) fn fifo_waits(&self) -> bool {
        self.fifo.waiting_for_memory || self.graph.waits()
    }

    fn put_in_cache(&mut self, subc: u32, method: u32, data: u32) {
        let at = self.reg(CACHE1_PUT);
        self.set_reg(CACHE1_METHOD + at * 2, subc << 13 | method);
        self.set_reg(CACHE1_DATA + at * 2, data);
        self.set_reg(CACHE1_PUT, (at + 4) % (CACHE_ENTRIES * 4));
    }

    fn pull(&mut self, bus: &mut dyn BusMemory) -> bool {
        if self.cache_used() == 0 || !self.puller_ready() {
            return false;
        }
        let get = self.reg(CACHE1_GET);
        let (method, data) = (self.reg(CACHE1_METHOD + get * 2), self.reg(CACHE1_DATA + get * 2));
        match self.run_method(method >> 13 & 7, method & 0x1ffc, data, bus) {
            Pulled::Done => {
                self.set_reg(CACHE1_GET, (get + 4) % (CACHE_ENTRIES * 4));
                self.fifo.slice += 1;
                true
            }
            Pulled::Stalled => false,
            Pulled::Error(why) => {
                self.note(|| format!("fifo cache error: method {method:#x} data {data:#x}"));
                self.set_reg(CACHE1_PULL0, self.reg(CACHE1_PULL0) | why);
                self.set_reg(PFIFO_INTR, self.reg(PFIFO_INTR) | PFIFO_INTR_CACHE_ERROR);
                true
            }
        }
    }

    /// An error holds the puller until the driver writes PULL0, which it does after it has
    /// acknowledged the interrupt and moved the read position on.
    fn puller_ready(&self) -> bool {
        self.reg(CACHE1_PULL0) & (PULL0_ACCESS | PULL0_HASH_FAILED | PULL0_SOFTWARE) == PULL0_ACCESS
    }

    fn run_method(&mut self, subc: u32, method: u32, data: u32, bus: &mut dyn BusMemory) -> Pulled {
        let ch = self.fifo_channel();
        let failed = Pulled::Error(PULL0_HASH_FAILED);
        match method {
            channel::SET_OBJECT => {
                let Some(o) = self.hash_lookup(data, ch) else { return failed };
                let shift = subc * 4;
                let engines = self.reg(CACHE1_ENGINE) & !(0xf << shift);
                self.set_reg(CACHE1_PULL1, o.graphics as u32);
                if !o.graphics {
                    self.set_reg(CACHE1_ENGINE, engines);
                    return Pulled::Error(PULL0_SOFTWARE);
                }
                if !self.graph_ready(ch) {
                    return Pulled::Stalled;
                }
                self.set_reg(CACHE1_ENGINE, engines | 1 << shift);
                self.bind(subc, o.instance);
                let class = self.object_class(subc);
                self.note(|| format!("graph subchannel {subc}: object {data:#x}, class {class:#04x} at {:#x}", o.instance));
                Pulled::Done
            }
            channel::REF_CNT => {
                self.set_reg(CACHE1_REF, data);
                Pulled::Done
            }
            channel::DMA_SEMAPHORE => {
                let Some(o) = self.hash_lookup(data, ch) else { return failed };
                self.set_reg(CACHE1_SEMAPHORE, o.instance >> 4 << 12 | self.reg(CACHE1_SEMAPHORE) & 0xfff);
                Pulled::Done
            }
            channel::SEMAPHORE_OFFSET => {
                self.set_reg(CACHE1_SEMAPHORE, self.reg(CACHE1_SEMAPHORE) & !0xfff | data & 0xffc);
                Pulled::Done
            }
            channel::SEMAPHORE_ACQUIRE => {
                let v = self.reg(CACHE1_SEMAPHORE);
                let mut word = [0; 4];
                self.dma_object(v >> 12 << 4).read(self.vga.vram(), bus, v & 0xfff, &mut word);
                let found = u32::from_le_bytes(word);
                if found != data && !self.fifo.waiting_for_memory {
                    self.note(|| format!("fifo waits for semaphore {v:#x}: {found:#x}, not {data:#x}"));
                }
                self.fifo.waiting_for_memory = found != data;
                self.set_reg(CACHE1_ACQUIRE_VALUE, data);
                if self.fifo.waiting_for_memory { Pulled::Stalled } else { Pulled::Done }
            }
            channel::SEMAPHORE_RELEASE => {
                self.graph_sync(bus);
                let v = self.reg(CACHE1_SEMAPHORE);
                self.note(|| format!("fifo releases semaphore {v:#x}: {data:#x}"));
                let dma = self.dma_object(v >> 12 << 4);
                self.dma_write(&dma, bus, v & 0xfff, &data.to_le_bytes());
                Pulled::Done
            }
            1..0x100 => Pulled::Error(PULL0_SOFTWARE),
            _ => {
                let engine = self.reg(CACHE1_ENGINE) >> (subc * 4) & 0xf;
                // NVIDIA's driver only steps over a failed method whose engine is software here.
                self.set_reg(CACHE1_PULL1, engine);
                if engine == 0 {
                    return Pulled::Error(PULL0_SOFTWARE);
                }
                let data = match method {
                    0x180..0x200 if data != 0 => match self.hash_lookup(data, ch) {
                        Some(o) => o.instance,
                        None => return failed,
                    },
                    _ => data,
                };
                if !self.graph_ready(ch) {
                    return Pulled::Stalled;
                }
                if self.graph_run(subc, method, false, &[data], bus) == 1 { Pulled::Done } else { Pulled::Stalled }
            }
        }
    }

    /// Finds the object that `handle` stands for on channel `ch` in RAMHT.
    fn hash_lookup(&mut self, handle: u32, ch: u32) -> Option<Hashed> {
        let v = self.reg(PFIFO_RAMHT);
        let base = (v & 0xff0) << 8;
        let bits = 9 + (v >> 16 & 3);
        let mut hash = 0;
        let mut h = handle;
        while h != 0 {
            hash ^= h & ((1 << bits) - 1);
            h >>= bits;
        }
        hash ^= ch << (bits - 4);
        let entries = 1 << bits;
        hash &= entries - 1;
        self.set_reg(CACHE1_HASH, hash * 8);
        for i in 0..entries {
            let at = base + (hash + i) % entries * 8;
            let context = self.ramin_read(at + 4);
            if context & 1 << 31 == 0 {
                return None;
            }
            if self.ramin_read(at) == handle && context >> 24 & 0x1f == ch {
                return Some(Hashed { instance: (context & 0xffff) << 4, graphics: context >> 16 & 3 == 1 });
            }
        }
        None
    }

    fn pusher_ready(&self) -> bool {
        self.reg(CACHE1_PUSH0) & 1 != 0
            && self.reg(CACHE1_PUSH1) & PUSH1_DMA != 0
            && self.reg(CACHE1_DMA_PUSH) & (DMA_PUSH_ACCESS | DMA_PUSH_SUSPENDED) == DMA_PUSH_ACCESS
    }

    /// Words of the push buffer from the read position on that are ready, at least one unless it has run empty.
    fn fetch(&mut self, bus: &mut dyn BusMemory) -> usize {
        let (get, put) = (self.reg(CACHE1_DMA_GET), self.reg(CACHE1_DMA_PUT));
        if get == put {
            return 0;
        }
        let left = if put > get { (put - get) / 4 } else { u32::MAX };
        let skip = get.wrapping_sub(self.fifo.fetched_at) / 4;
        if skip as usize >= self.fifo.fetched.len() || get < self.fifo.fetched_at {
            let dma = match self.fifo.push_buffer {
                Some(d) => d,
                None => self.dma_object((self.reg(CACHE1_DMA_INSTANCE) & 0xffff) << 4),
            };
            self.fifo.push_buffer = Some(dma);
            if get > dma.limit {
                self.pusher_error(error::MEM_FAULT);
                return 0;
            }
            let words = left.min(FETCH_WORDS).min((dma.limit - get) / 4 + 1);
            let mut bytes = vec![0; words as usize * 4];
            dma.read(self.vga.vram(), bus, get, &mut bytes);
            self.fifo.fetched.clear();
            self.fifo.fetched.extend(bytes.as_chunks::<4>().0.iter().map(|b| u32::from_le_bytes(*b)));
            self.fifo.fetched_at = get;
            return words as usize;
        }
        (self.fifo.fetched.len() - skip as usize).min(left as usize)
    }

    fn pusher_error(&mut self, why: u32) {
        let at = self.reg(CACHE1_DMA_GET);
        self.note(|| format!("fifo pusher error {why} at {at:#x}"));
        let state = self.reg(CACHE1_DMA_STATE) & !(7 << STATE_ERROR_SHIFT);
        self.set_reg(CACHE1_DMA_STATE, state | why << STATE_ERROR_SHIFT);
        self.set_reg(CACHE1_DMA_PUSH, self.reg(CACHE1_DMA_PUSH) | DMA_PUSH_SUSPENDED);
        self.set_reg(PFIFO_INTR, self.reg(PFIFO_INTR) | PFIFO_INTR_DMA_PUSHER);
    }

    fn jump(&mut self, to: u32) {
        self.set_reg(CACHE1_DMA_GET_JMP_SHADOW, self.reg(CACHE1_DMA_GET));
        self.set_reg(CACHE1_DMA_GET, to);
        self.fifo.fetched.clear();
    }

    fn push(&mut self, bus: &mut dyn BusMemory) -> bool {
        if !self.pusher_ready() || self.cache_used() == CACHE_ENTRIES - 1 {
            return false;
        }
        let ready = self.fetch(bus);
        if ready == 0 {
            return false;
        }
        let get = self.reg(CACHE1_DMA_GET);
        let first = (get - self.fifo.fetched_at) as usize / 4;
        let state = self.reg(CACHE1_DMA_STATE);
        let count = state >> STATE_COUNT_SHIFT & 0x7ff;
        if count > 0 {
            let words = std::mem::take(&mut self.fifo.fetched);
            let ready = ready.min(count as usize);
            let taken = self.push_data(state, &words[first..first + ready], bus) as u32;
            self.fifo.fetched = words;
            let step = if state & STATE_FIXED_METHOD != 0 { 0 } else { taken * 4 };
            let method = (state & 0x1ffc) + step;
            let left = count - taken;
            self.set_reg(CACHE1_DMA_STATE, state & 0xe001 | method & 0x1ffc | left << STATE_COUNT_SHIFT);
            self.set_reg(CACHE1_DMA_GET, get + taken * 4);
            self.set_reg(CACHE1_DMA_DCOUNT, if left == 0 { 0 } else { self.reg(CACHE1_DMA_DCOUNT) + taken * 4 });
            return taken > 0;
        }
        let w = self.fifo.fetched[first];
        self.set_reg(CACHE1_DMA_RSVD_SHADOW, w);
        let subroutine = self.reg(CACHE1_DMA_SUBROUTINE);
        if w & 0xe000_0003 == 0x2000_0000 {
            self.jump(w & 0x1fff_ffff);
        } else if w & 3 == 1 {
            self.jump(w & !3);
        } else if w & 3 == 2 {
            if subroutine & SUBROUTINE_ACTIVE != 0 {
                self.pusher_error(error::CALL_SUBR_ACTIVE);
                return true;
            }
            self.set_reg(CACHE1_DMA_SUBROUTINE, (get + 4) | SUBROUTINE_ACTIVE);
            self.jump(w & !3);
        } else if w == 0x0002_0000 {
            if subroutine & SUBROUTINE_ACTIVE == 0 {
                self.pusher_error(error::RET_SUBR_INACTIVE);
                return true;
            }
            self.jump(subroutine & !3);
            self.set_reg(CACHE1_DMA_SUBROUTINE, 0);
        } else if matches!(w & 0xe003_0003, 0 | 0x4000_0000) {
            self.set_reg(CACHE1_DMA_STATE, w & 0x1ffc_fffc | w >> 30 & STATE_FIXED_METHOD);
            self.set_reg(CACHE1_DMA_GET, get + 4);
        } else {
            self.pusher_error(error::INVALID_CMD);
        }
        true
    }

    /// Passes data words on, in one go if nothing has to look at each of them. Returns how many.
    fn push_data(&mut self, state: u32, words: &[u32], bus: &mut dyn BusMemory) -> usize {
        let (method, subc) = (state & 0x1ffc, state >> 13 & 7);
        let fixed = state & STATE_FIXED_METHOD != 0;
        let direct = self.cache_used() == 0
            && self.puller_ready()
            && (method >= 0x200 || method >= 0x100 && fixed && method < 0x180)
            && self.reg(CACHE1_ENGINE) >> (subc * 4) & 0xf != 0;
        if direct {
            if !self.graph_ready(self.fifo_channel()) {
                return 0;
            }
            let taken = self.graph_run(subc, method, !fixed, words, bus);
            self.fifo.slice += taken as u32;
            return taken;
        }
        self.put_in_cache(subc, method, words[0]);
        self.set_reg(CACHE1_DMA_DATA_SHADOW, words[0]);
        1
    }

    /// A channel's own registers: its pointers with DMA, or its methods without.
    pub(crate) fn user_access(&mut self, off: u32, size: u8, write: Option<u32>) -> u32 {
        let (ch, reg) = (off >> 16, off & 0x1ffc);
        if ch >= CHANNELS || size != 4 {
            return 0;
        }
        let dma = self.reg(PFIFO_MODE) >> ch & 1 != 0;
        let current = self.fifo_channel() == ch;
        let v = match write {
            None => match reg {
                0x10 if !dma => self.port_room(ch),
                0x40 | 0x44 | 0x48 => {
                    let (word, reg) = CONTEXT[(reg as usize - 0x40) / 4];
                    if current { self.reg(reg) } else { self.ramin_read(self.context_at(ch) + word) }
                }
                _ => 0,
            },
            Some(v) if dma => {
                if reg == 0x40 {
                    self.set_channel_put(ch, v);
                } else if self.is_nv2a() && current && matches!(reg, 0x44 | 0x48) {
                    self.fifo_write(CONTEXT[(reg as usize - 0x40) / 4].1, v, v);
                }
                0
            }
            Some(v) => {
                self.port_write(ch, off >> 13 & 7, reg, v);
                0
            }
        };
        self.note(|| match write {
            Some(v) => format!("user W {ch} {:#06x} = {v:#x}", off & 0xffff),
            None => format!("user R {ch} {:#06x} = {v:#x}", off & 0xffff),
        });
        v
    }

    pub(crate) fn set_channel_put(&mut self, ch: u32, v: u32) {
        self.graph.doorbell();
        if self.fifo_channel() == ch && self.reg(CACHE1_PUSH1) & PUSH1_DMA != 0 {
            self.set_reg(CACHE1_DMA_PUT, v);
        } else {
            self.ramin_write(self.context_at(ch), v);
            self.set_reg(PFIFO_DMA_PENDING, self.reg(PFIFO_DMA_PENDING) | 1 << ch);
        }
    }

    fn can_take_port(&self, ch: u32) -> bool {
        self.reg(CACHE1_PUSH0) & 1 != 0
            && (self.fifo_channel() == ch
                || (self.reg(PFIFO_CACHES) & 1 != 0 && self.cache_used() == 0 && self.dma_idle()))
    }

    /// Bytes of methods that a channel without DMA may write.
    fn port_room(&self, ch: u32) -> u32 {
        if self.can_take_port(ch) { (CACHE_ENTRIES - 1 - self.cache_used()) * 4 } else { 0 }
    }

    fn port_write(&mut self, ch: u32, subc: u32, method: u32, v: u32) {
        if self.can_take_port(ch) && self.cache_used() < CACHE_ENTRIES - 1 {
            if self.fifo_channel() != ch || self.reg(CACHE1_PUSH1) & PUSH1_DMA != 0 {
                self.switch_channel(ch);
            }
            return self.put_in_cache(subc, method, v);
        }
        // The runout area: entries of address and data, 512 bytes or 8 KiB of them.
        let ramro = self.reg(PFIFO_RAMRO);
        let size = if ramro & 1 << 16 != 0 { 0x2000 } else { 0x200 };
        let put = self.reg(PFIFO_RUNOUT_PUT);
        let at = ((ramro & 0xffe) << 8) + put;
        self.ramin_write(at, ch << 16 | subc << 13 | method);
        self.ramin_write(at + 4, v);
        let next = (put + 8) % size;
        let overflow = if next == self.reg(PFIFO_RUNOUT_GET) { PFIFO_INTR_RUNOUT_OVERFLOW } else { 0 };
        self.set_reg(PFIFO_RUNOUT_PUT, next);
        self.set_reg(PFIFO_INTR, self.reg(PFIFO_INTR) | PFIFO_INTR_RUNOUT | overflow);
        self.note(|| format!("fifo runout: channel {ch} method {method:#x}"));
    }

    /// BAR0 offset of the register that moves a channel's push buffer on.
    pub(crate) fn put_register(off: u32) -> Option<u32> {
        let o = off.checked_sub(USER)?;
        (o & 0xffff == 0x40 && o >> 16 < CHANNELS).then_some(o >> 16)
    }
}
