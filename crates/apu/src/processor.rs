//! The APU's two DSPs, the global processor (GP) that mixes the voices' bins
//! and the encode processor (EP) that makes the final output of its result,
//! with the DMA engine that each has for guest memory.
//!
//! After xemu's hw/xbox/mcpx/apu/dsp (espes, Matt Borgerson;
//! LGPL-2.0-or-later) and what xboxdevwiki.net has on the DMA blocks.

use crate::dsp::{Bus, Core, MIXBUF_LEN, Memory};
use crate::pages::Pages;
use crate::reg::{self, Registers};
use snapshot::Snap;
use sound::DmaMemory;

/// Interrupts that a DSP sees at X:$FFFFC5.
const FRAME_START: u32 = 1 << 1;
const DMA_END: u32 = 1 << 7;

const FROZEN: u32 = 1 << 3;
const RUNNING: u32 = 1 << 4;
const STOPPED: u32 = 1 << 5;

const LIST_END: u32 = 1 << 14;
/// Blocks a DMA run handles at most, for a list that never ends.
const MOST_BLOCKS: usize = 1024;
/// Words of the largest DSP memory.
const MOST_WORDS: u32 = 0x1800;

/// What a DSP reads where no register is known.
const UNKNOWN: u32 = 0xababa;

/// Both reset bits of a processor must be up for it to run.
const RUN: u32 = 3;

/// Where the APU's registers for one processor are.
struct Layout {
    scratch: u32,
    scratch_last: u32,
    fifo: u32,
    fifo_last: u32,
    outputs: u32,
    inputs: u32,
}

const GLOBAL: Layout = Layout {
    scratch: reg::GPSADDR,
    scratch_last: reg::GPSMAXSGE,
    fifo: reg::GPFADDR,
    fifo_last: reg::GPFMAXSGE,
    outputs: reg::GPOFBASE0,
    inputs: reg::GPIFBASE0,
};
const ENCODE: Layout = Layout {
    scratch: reg::EPSADDR,
    scratch_last: reg::EPSMAXSGE,
    fifo: reg::EPFADDR,
    fifo_last: reg::EPFMAXSGE,
    outputs: reg::EPOFBASE0,
    inputs: reg::EPIFBASE0,
};

/// Buffers of a DMA block: four FIFOs, then the scratch memory in two ways.
const SCRATCH_RING: u32 = 0xe;
const SCRATCH: u32 = 0xf;

#[derive(Snap)]
struct Peripherals {
    encoder: bool,
    interrupts: u32,
    next: u32,
    start: u32,
    control: u32,
    configuration: u32,
    /// How often the program looked at `control` since the DMA started.
    looks: u8,
}

struct Io<'a> {
    peripherals: &'a mut Peripherals,
    regs: &'a mut Registers,
    mem: &'a mut dyn DmaMemory,
}

/// An address of a DMA block: X, Y and P memory one behind the other.
fn dsp_read(memory: &Memory, address: u32) -> u32 {
    match address {
        0..0x1800 => memory.x(address),
        0x1800..0x2800 => memory.y(address - 0x1800),
        _ => memory.p(address - 0x2800),
    }
}

fn dsp_write(memory: &mut Memory, address: u32, value: u32) {
    match address {
        0..0x1800 => memory.set_x(address, value),
        0x1800..0x2800 => memory.set_y(address - 0x1800, value),
        _ => memory.set_p(address - 0x2800, value),
    }
}

/// The bytes that a sample takes in guest memory; none for a format the engine skips.
fn sample_size(format: u32) -> Option<usize> {
    match format {
        0 => Some(1),
        1 => Some(2),
        2 | 6 => Some(4),
        _ => None,
    }
}

impl Io<'_> {
    fn layout(&self) -> &'static Layout {
        if self.peripherals.encoder { &ENCODE } else { &GLOBAL }
    }

    fn scratch(&self) -> Pages {
        let l = self.layout();
        Pages { list: self.regs.get(l.scratch), last: self.regs.get(l.scratch_last) }
    }

    /// Moves bytes through a buffer that wraps from `end` to `base`; returns the new position.
    fn ring(&mut self, pages: Pages, [base, end, at]: [u32; 3], buf: &mut [u8], out: bool) -> u32 {
        let mut at = at.max(base);
        if at >= end {
            at = base;
        }
        let mut done = 0;
        while done < buf.len() && base < end {
            let len = (buf.len() - done).min((end - at) as usize);
            let part = &mut buf[done..done + len];
            if out { pages.write(self.mem, at, part) } else { pages.read(self.mem, at, part) }
            done += len;
            at += len as u32;
            if at == end {
                at = base;
            }
        }
        at
    }

    fn fifo(&mut self, index: u32, buf: &mut [u8], out: bool) {
        const VALUE: u32 = 0xff_ffff;
        let l = self.layout();
        if !out && index > 1 {
            return;
        }
        let first = if out { l.outputs } else { l.inputs } + 0x10 * index;
        let pages = Pages { list: self.regs.get(l.fifo), last: self.regs.get(l.fifo_last) };
        let bounds = [0, 4, 8].map(|r| self.regs.get(first + r) & VALUE);
        let at = self.ring(pages, bounds, buf, out);
        self.regs.set(first + 8, at);
    }

    fn run_dma(&mut self, memory: &mut Memory) {
        for _ in 0..MOST_BLOCKS {
            let p = &self.peripherals;
            if p.control & RUNNING == 0 || p.control & FROZEN != 0 || p.next & LIST_END != 0 {
                return;
            }
            self.block(memory);
        }
    }

    fn block(&mut self, memory: &mut Memory) {
        let block = self.peripherals.next & 0x3fff;
        let [next, control, count, address, offset, base, last] = std::array::from_fn(|i| dsp_read(memory, block + i as u32));
        self.peripherals.next = next;
        if next & LIST_END != 0 {
            self.peripherals.interrupts |= DMA_END;
        }
        let Some(size) = sample_size(control >> 10 & 7) else { return };
        let out = control & 2 != 0;
        let (samples, channels) = if control & 1 != 0 { ((count >> 4).min(MOST_WORDS), (count & 15) + 1) } else { (count.min(MOST_WORDS), 1) };
        let words = (0..samples).flat_map(|i| (0..channels).map(move |ch| address + ch * samples + i));
        let mut buf = vec![0u8; (samples * channels) as usize * size];
        if out {
            for (bytes, word) in buf.chunks_exact_mut(size).zip(words.clone()) {
                let value = dsp_read(memory, word);
                match size {
                    1 => bytes[0] = (value >> 16) as u8 ^ 0x80,
                    2 => bytes.copy_from_slice(&((value >> 8) as u16).to_le_bytes()),
                    _ => bytes.copy_from_slice(&value.to_le_bytes()),
                }
            }
        }
        match control >> 5 & 15 {
            index @ 0..4 => self.fifo(index, &mut buf, out),
            SCRATCH_RING => {
                let at = if offset > last { 0 } else { offset };
                let end = base.wrapping_add(last).wrapping_add(1);
                let moved = self.ring(self.scratch(), [base, end, base.wrapping_add(at)], &mut buf, out);
                if control & 1 << 4 != 0 {
                    dsp_write(memory, block + 4, moved.wrapping_sub(base));
                }
            }
            SCRATCH if out => self.scratch().write(self.mem, base.wrapping_add(offset), &buf),
            SCRATCH => self.scratch().read(self.mem, base.wrapping_add(offset), &mut buf),
            _ => return,
        }
        if !out {
            for (bytes, word) in buf.chunks_exact(size).zip(words) {
                let value = match *bytes {
                    [b] => (b as u32 ^ 0x80) << 16,
                    [low, high] => (u16::from_le_bytes([low, high]) as u32) << 8,
                    _ => u32::from_le_bytes([bytes[0], bytes[1], bytes[2], 0]),
                };
                dsp_write(memory, word, value);
            }
        }
    }
}

impl Bus for Io<'_> {
    fn read(&mut self, address: u32) -> u32 {
        let p = &mut *self.peripherals;
        match address {
            0xff_ffb3 => 0,
            0xff_ffc5 => p.interrupts,
            0xff_ffd4 => p.next,
            0xff_ffd5 => p.start,
            0xff_ffd6 => {
                if p.control & RUNNING != 0 {
                    p.looks += 1;
                    if p.looks > 2 {
                        p.control = p.control & !RUNNING | STOPPED;
                    }
                }
                p.control
            }
            0xff_ffd7 => p.configuration,
            _ => UNKNOWN,
        }
    }

    fn write(&mut self, memory: &mut Memory, address: u32, value: u32) -> bool {
        let p = &mut *self.peripherals;
        match address {
            0xff_ffc4 => return value & 1 != 0,
            0xff_ffc5 => p.interrupts &= !value,
            0xff_ffd4 => p.next = value,
            0xff_ffd5 => p.start = value,
            0xff_ffd6 => {
                match value & 7 {
                    1 => {
                        p.control = p.control & !STOPPED | RUNNING;
                        p.looks = 0;
                    }
                    2 | 5 => p.control = p.control & !RUNNING | STOPPED,
                    3 => p.control |= FROZEN,
                    4 => p.control &= !FROZEN,
                    _ => {}
                }
                self.run_dma(memory);
            }
            0xff_ffd7 => p.configuration = value,
            _ => {}
        }
        false
    }
}

/// One of the APU's DSPs with its window of the register space.
#[derive(Snap)]
pub struct Processor {
    core: Core,
    peripherals: Peripherals,
    reset: u32,
}

/// Offsets in a processor's window.
const MIXBUF: u32 = 0x5000;
const Y: u32 = 0x6000;
const P: u32 = 0xa000;
pub const RESET: u32 = 0xfffc;

/// Bytes of scratch memory that become the program when a processor starts.
const BOOT_LEN: usize = 0x2000;
/// Cycles that a program has to set itself up before the first frame, 1 ms.
const BOOT_CYCLES: i64 = 160_000;

impl Processor {
    pub fn global() -> Processor {
        Processor::new(Memory::new(0x1000, 0x800, 0x1000), false)
    }

    pub fn encode() -> Processor {
        Processor::new(Memory::new(0xc00, 0x100, 0x1000), true)
    }

    fn new(memory: Memory, encoder: bool) -> Processor {
        let peripherals = Peripherals { encoder, interrupts: 0, next: 0, start: 0, control: 0, configuration: 0, looks: 0 };
        Processor { core: Core::new(memory), peripherals, reset: 0 }
    }

    pub fn running(&self) -> bool {
        self.reset & RUN == RUN
    }

    pub fn describe(&self) -> String {
        format!("reset {:x} pc {:x} dma {:x} {:x}", self.reset, self.core.pc, self.peripherals.next, self.peripherals.control)
    }

    pub fn mixbuf(&mut self) -> &mut [u32] {
        self.core.memory.mixbuf()
    }

    pub fn read(&self, offset: u32) -> u32 {
        let memory = &self.core.memory;
        match offset {
            0..0x4000 => memory.x(offset / 4),
            MIXBUF..Y if !self.peripherals.encoder => memory.x(crate::dsp::MIXBUF as u32 + (offset - MIXBUF) / 4),
            Y..0x8000 => memory.y((offset - Y) / 4),
            P..0xe000 => memory.p((offset - P) / 4),
            RESET => self.reset,
            _ => 0,
        }
    }

    pub fn write(&mut self, offset: u32, value: u32, regs: &mut Registers, mem: &mut dyn DmaMemory) {
        let memory = &mut self.core.memory;
        match offset {
            0..0x4000 => memory.set_x(offset / 4, value),
            MIXBUF..Y if !self.peripherals.encoder => memory.set_x(crate::dsp::MIXBUF as u32 + (offset - MIXBUF) / 4, value),
            Y..0x8000 => memory.set_y((offset - Y) / 4, value),
            P..0xe000 => memory.set_p((offset - P) / 4, value),
            RESET => {
                let ran = self.running();
                self.reset = value;
                if !self.running() {
                    self.core.reset();
                    self.stop_peripherals();
                } else if !ran {
                    self.boot(regs, mem);
                }
            }
            _ => {}
        }
    }

    fn stop_peripherals(&mut self) {
        let p = &mut self.peripherals;
        *p = Peripherals { encoder: p.encoder, interrupts: 0, next: 0, start: 0, control: 0, configuration: 0, looks: 0 };
    }

    fn boot(&mut self, regs: &mut Registers, mem: &mut dyn DmaMemory) {
        let mut program = [0; BOOT_LEN];
        let io = Io { peripherals: &mut self.peripherals, regs, mem };
        let pages = io.scratch();
        pages.read(io.mem, 0, &mut program);
        for (address, word) in program.as_chunks::<4>().0.iter().enumerate() {
            self.core.memory.set_p(address as u32, u32::from_le_bytes(*word));
        }
        self.core.run(BOOT_CYCLES, &mut Io { peripherals: &mut self.peripherals, regs, mem });
    }

    /// Lets the program handle a new frame, for `cycles` at most.
    pub fn frame(&mut self, cycles: i64, regs: &mut Registers, mem: &mut dyn DmaMemory) {
        self.peripherals.interrupts |= FRAME_START;
        self.core.run(cycles, &mut Io { peripherals: &mut self.peripherals, regs, mem });
    }
}

/// The voices' bins fill the whole mix buffer.
const _: () = assert!(MIXBUF_LEN == crate::BINS * crate::FRAME);

