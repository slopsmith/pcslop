use snapshot::{Reader, Snap, Writer};

use crate::display::FRAME_NS;
use crate::regs::*;
use crate::*;

const RAMHT: u32 = 0x1_0000;
const RAMFC: u32 = 0x1_1000;
const PUSH: u32 = 0x1000;
const WHITE: u32 = 0x00ff_ffff;

const M2MF: u32 = 0x39;
const RECT: u32 = 0x4a;
const INDEXED_IFC: u32 = 0x64;
const SOLID_RECT: u32 = 0x5e;
const SURFACES: u32 = 0x62;
const BLIT: u32 = 0x9f;
const IFC: u32 = 0x65;
const Y32: u32 = 0xb;
const SIFM: u32 = 0x89;
const ROP: u32 = 0x43;
const CLIP: u32 = 0x19;

const SRCCOPY: u32 = 3 << 15;
const ROP_AND: u32 = 1 << 15;
const ARGB: u32 = 0xa;
const RGB565: u32 = 4;

struct Ram(Vec<u8>);

impl BusMemory for Ram {
    fn read(&mut self, addr: u32, buf: &mut [u8]) {
        buf.copy_from_slice(&self.0[addr as usize..][..buf.len()]);
    }

    fn write(&mut self, addr: u32, buf: &[u8]) {
        self.0[addr as usize..][..buf.len()].copy_from_slice(buf);
    }
}

/// A card with channel 0 set up as a driver does, and guest memory, which the
/// NV2A shares.
struct Rig {
    g: GeForce,
    _shared: Option<hostmem::HostMemory>,
    ram: Ram,
    put: u32,
    next: u32,
}

const VRAM_DMA: u32 = 0xd0;
const BUS_DMA: u32 = 0xd1;

impl Rig {
    fn new() -> Rig {
        Self::with(GeForce::new(vec![0x55, 0xaa]), None)
    }

    fn nv2a() -> Rig {
        let mut memory = hostmem::HostMemory::new(64 << 20).unwrap();
        // The rig drops `g` first.
        let g = unsafe { GeForce::nv2a(memory.as_mut_ptr(), memory.len()) };
        Self::with(g, Some(memory))
    }

    fn with(g: GeForce, shared: Option<hostmem::HostMemory>) -> Rig {
        let mut r = Rig { g, _shared: shared, ram: Ram(vec![0; 1 << 20]), put: PUSH, next: 0x2000 };
        r.g.write(PFIFO_RAMHT, 0x0300_0100);
        r.g.write(PFIFO_RAMFC, 1 << 16 | 0x110);
        let vram = r.dma(0, VRAM_SIZE as u32 - 1, 0);
        let bus = r.dma(0, (1 << 20) - 1, 2);
        r.name(VRAM_DMA, vram, 0, 0);
        r.name(BUS_DMA, bus, 0, 0);
        r.context(0, bus, PUSH);
        r.g.write(PFIFO_MODE, 1);
        r.g.write(CACHE1_PUSH1, 0x100);
        r.g.write(CACHE1_DMA_INSTANCE, bus >> 4);
        r.g.write(CACHE1_DMA_PUT, PUSH);
        r.g.write(CACHE1_DMA_GET, PUSH);
        r.g.write(CACHE1_DMA_PUSH, 1);
        r.g.write(PGRAPH_DEBUG_3, 0xf20e_0431 | DEBUG_3_HW_CONTEXT_SWITCH);
        r.g.write(PGRAPH_CTX_CONTROL, 0x1001_0100);
        r.g.write(PGRAPH_FIFO, 1);
        r.g.write(CACHE1_PUSH0, 1);
        r.g.write(CACHE1_PULL0, 1);
        r.g.write(PFIFO_CACHES, 1);
        r
    }

    fn context(&mut self, ch: u32, dma: u32, get: u32) {
        let at = RAMFC + ch * 0x40;
        self.g.ramin_write(at, get);
        self.g.ramin_write(at + 4, get);
        self.g.ramin_write(at + 0xc, dma >> 4);
    }

    fn instance(&mut self, words: &[u32]) -> u32 {
        let at = self.next;
        self.next += 0x20;
        for (i, &w) in words.iter().enumerate() {
            self.g.ramin_write(0x1_0000 + at + i as u32 * 4, w);
        }
        0x1_0000 + at
    }

    fn dma(&mut self, base: u32, limit: u32, target: u32) -> u32 {
        self.instance(&[0x3d | 3 << 12 | target << 16 | (base & 0xfff) << 20, limit, base & !0xfff | 3, u32::MAX])
    }

    fn name(&mut self, handle: u32, instance: u32, engine: u32, ch: u32) {
        let hash = (handle ^ handle >> 9 ^ handle >> 18 ^ handle >> 27) & 0x1ff ^ ch << 5;
        let mut at = RAMHT + hash * 8;
        while self.g.ramin_read(at + 4) != 0 {
            at += 8;
        }
        self.g.ramin_write(at, handle);
        self.g.ramin_write(at + 4, 1 << 31 | ch << 24 | engine << 16 | instance >> 4);
    }

    /// Makes an object and binds it to subchannel `subc`.
    fn object(&mut self, subc: u32, class: u32, flags: u32) {
        let at = self.instance(&[class | flags, 0, 0, 0]);
        let handle = 0x8000_0000 | at;
        self.name(handle, at, 1, 0);
        self.send(subc, 0, &[handle]);
    }

    /// The handle of the object on `subc`.
    fn handle(&self, subc: u32) -> u32 {
        0x8000_0000 | self.g.object_word(subc, crate::graph::INSTANCE) << 4
    }

    fn word(&mut self, v: u32) {
        if self.g.is_nv2a() {
            self.put_pixel(self.put, v);
        } else {
            self.ram.write(self.put, &v.to_le_bytes());
        }
        self.put += 4;
    }

    /// Puts a method into the push buffer and runs it.
    fn send(&mut self, subc: u32, method: u32, data: &[u32]) {
        self.word((data.len() as u32) << 18 | subc << 13 | method);
        data.iter().for_each(|&d| self.word(d));
        self.kick();
    }

    fn kick(&mut self) {
        self.g.write(USER + 0x40, self.put);
        self.run();
    }

    fn run(&mut self) {
        while self.g.fifo_step(&mut self.ram) {}
        self.g.graph_sync(&mut self.ram);
    }

    /// A surface in `format` that all 2D objects draw on, with rows of `pitch` bytes.
    fn surface(&mut self, format: u32, pitch: u32, source: u32, destination: u32) {
        self.object(0, SURFACES, 0);
        self.send(0, 0x184, &[VRAM_DMA, VRAM_DMA]);
        self.send(0, 0x300, &[format, pitch << 16 | pitch, source, destination]);
    }

    fn fill(&mut self, color: u32, x: u32, y: u32, w: u32, h: u32) {
        self.send(1, 0x3fc, &[color]);
        self.send(1, 0x400, &[x << 16 | y, w << 16 | h]);
    }

    fn pixel(&self, at: u32) -> u32 {
        u32::from_le_bytes(self.g.vram()[at as usize..][..4].try_into().unwrap())
    }

    fn put_pixel(&mut self, at: u32, v: u32) {
        self.g.vram_mut()[at as usize..][..4].copy_from_slice(&v.to_le_bytes());
    }
}

impl GeForce {
    fn read(&mut self, off: u32) -> u32 {
        self.access(off, 4, None)
    }

    fn write(&mut self, off: u32, v: u32) {
        self.access(off, 4, Some(v));
    }

    fn set_crtc(&mut self, index: u8, v: u8) {
        self.vga_write(0x3d4, 2, (v as u32) << 8 | index as u32);
    }
}

fn card() -> GeForce {
    let mut g = GeForce::new(vec![0x55, 0xaa, 0x5c]);
    g.vga_write(0x3c2, 1, 1);
    g.set_crtc(cr::LOCK, cr::UNLOCK);
    g
}

#[test]
fn real_mode_code_reaches_every_register_through_the_crtc_ports() {
    let mut g = card();
    g.set_crtc(cr::RMA, 3);
    g.vga_write(0x3d2, 2, PTIMER_ALARM >> 16);
    g.vga_write(0x3d0, 2, PTIMER_ALARM & 0xffff);
    g.set_crtc(cr::RMA, 7);
    g.vga_write(0x3d0, 2, 0x5678);
    assert_eq!(g.read(PTIMER_ALARM), 0, "the register changes with the upper half");
    g.vga_write(0x3d2, 2, 0x1234);
    assert_eq!(g.read(PTIMER_ALARM), 0x1234_5678);
    g.set_crtc(cr::RMA, 5);
    assert_eq!((g.vga_read(0x3d0, 2), g.vga_read(0x3d2, 2)), (0x5678, 0x1234));
    g.set_crtc(cr::RMA, 0);
    assert_ne!(g.vga_read(0x3d0, 2), 0x5678);
}

#[test]
fn extended_crtc_registers_ignore_writes_while_locked() {
    let mut g = card();
    g.set_crtc(cr::REPAINT_0, 0x12);
    g.set_crtc(cr::LOCK, 0x99);
    g.set_crtc(cr::REPAINT_0, 0x34);
    g.vga_write(0x3d4, 1, cr::REPAINT_0 as u32);
    assert_eq!(g.vga_read(0x3d5, 1), 0x12);
}

#[test]
fn the_rom_and_instance_memory_show_through_the_registers() {
    let mut g = card();
    assert_eq!(g.read(0x30_0000), 0xff5c_aa55);
    g.write(0x70_0004, 0xcafe_f00d);
    assert_eq!(&g.vram()[VRAM_SIZE - 12..][..4], &0xcafe_f00du32.to_le_bytes(), "instance memory starts at VRAM's last 16 bytes");
    g.access(0x70_0015, 1, Some(0xab));
    assert_eq!(g.vram()[VRAM_SIZE - 32 + 5], 0xab);
}

#[test]
fn writes_to_the_configuration_mirror_are_handed_on() {
    let mut g = card();
    g.config[4] = 7;
    assert_eq!(g.read(0x1804), 7);
    g.access(0x1851, 1, Some(0xff));
    assert_eq!(g.config_writes, [ConfigWrite { offset: 0x51, size: 1, value: 0xff }]);
}

#[test]
fn the_monitor_on_the_vga_connector_answers_ddc() {
    let mut g = card();
    let mut set = |scl: bool, sda: bool| {
        g.set_crtc(cr::DDC1_WRITE, (scl as u8) << 5 | (sda as u8) << 4);
        g.vga_write(0x3d4, 1, cr::DDC1_STATUS as u32);
        g.vga_read(0x3d5, 1) >> 3 & 1
    };
    set(true, true);
    set(true, false);
    for bit in (0..8).rev() {
        let v = 0xa0 >> bit & 1 != 0;
        set(false, v);
        set(true, v);
        set(false, v);
    }
    set(false, true);
    assert_eq!(set(true, true), 0, "the display data channel must acknowledge address 0xa0");
}

/// Puts the CRTC into a mode of 64 by 32 pixels.
fn small_mode(g: &mut GeForce, format: u8, bytes: u32) {
    g.set_crtc(0x11, 0);
    g.set_crtc(0x01, 7);
    g.set_crtc(0x12, 31);
    g.set_crtc(0x07, 0);
    g.set_crtc(0x09, 0);
    let pitch = 64 * bytes / 8;
    g.set_crtc(0x13, pitch as u8);
    g.set_crtc(cr::REPAINT_0, ((pitch >> 8 & 7) << 5) as u8);
    g.set_crtc(cr::PIXEL, format);
    g.vga_write(0x3c0, 1, 0x20);
}

fn screen(g: &mut GeForce) -> Vec<u32> {
    let mut out = Vec::new();
    assert_eq!(g.render(&mut out), Some((64, 32)));
    out
}

#[test]
fn a_page_flip_moves_the_picture_in_32_and_16_bits() {
    let mut g = card();
    small_mode(&mut g, 3, 4);
    g.vram_mut()[0x1000 + 64 * 4 + 8..][..4].copy_from_slice(&[1, 2, 3, 0xff]);
    g.write(PCRTC_START, 0x1000);
    assert_eq!(screen(&mut g)[64 + 2], 0x03_02_01);
    small_mode(&mut g, 2, 2);
    g.write(PRAMDAC_GENERAL_CONTROL, GENERAL_565);
    g.write(PCRTC_START, 0x1000);
    g.vram_mut()[0x1000..][..2].copy_from_slice(&0x07e0u16.to_le_bytes());
    assert_eq!(screen(&mut g)[0], 0x00_ff_00);
}

#[test]
fn the_overlay_covers_the_key_color_from_the_next_vertical_blank_on() {
    const KEY: u32 = 0x10_0010;
    let mut g = card();
    small_mode(&mut g, 3, 4);
    // The key color on line 4 only, from pixel 8 to 13.
    for x in 8..14 {
        g.vram_mut()[(4 * 64 + x) * 4..][..4].copy_from_slice(&KEY.to_le_bytes());
    }
    // Two gray pixels, then red ones, as Y U Y V.
    g.vram_mut()[0x2_0000..][..8].copy_from_slice(&[16, 128, 235, 128, 81, 90, 81, 240]);
    let buffer1 = |reg: u32| reg + 4;
    for (reg, v) in [
        (PVIDEO_COLOR_KEY, KEY),
        (buffer1(PVIDEO_LUMINANCE), 0x1000),
        (buffer1(PVIDEO_CHROMINANCE), 0x1000),
        (buffer1(PVIDEO_OFFSET), 0x2_0000),
        (buffer1(PVIDEO_SIZE_IN), 1 << 16 | 4),
        (buffer1(PVIDEO_DS_DX), 1 << 19),
        (buffer1(PVIDEO_DT_DY), 1 << 19),
        (buffer1(PVIDEO_POINT_OUT), 4 << 16 | 8),
        (buffer1(PVIDEO_SIZE_OUT), 2 << 16 | 8),
        (buffer1(PVIDEO_FORMAT), 1 << 20 | 1 << 16 | 8),
        (PVIDEO_INTR_EN, 0x11),
        (PVIDEO_BUFFER, 0x10),
    ] {
        g.write(reg, v);
    }
    let line = |g: &mut GeForce| screen(g)[4 * 64 + 7..][..8].to_vec();
    assert_eq!(line(&mut g)[1], KEY);
    assert_eq!(g.read(PMC_INTR), 0);
    g.now_ns += FRAME_NS;
    assert_eq!(g.read(PMC_INTR), INTR_PVIDEO);
    let shown = line(&mut g);
    assert_eq!((shown[1], shown[3], shown[7]), (0, 0xff_ffff, 0));
    assert!((0x70..0x90).contains(&(shown[2] & 0xff)), "{:#x}", shown[2]);
    assert!(shown[5] >> 16 > 0xf0 && shown[5] & 0xffff < 0x0a0a, "{:#x}", shown[5]);
    g.write(PVIDEO_INTR, 0x10);
    assert_eq!((g.read(PMC_INTR), g.read(PVIDEO_BUFFER)), (0, 0));
    g.write(PVIDEO_STOP, 1);
    assert_eq!(line(&mut g)[1], KEY);
}

#[test]
fn an_inverting_pointer_shows_on_every_background() {
    let mut g = card();
    small_mode(&mut g, 3, 4);
    g.vram_mut()[..4].copy_from_slice(&0x00ff_ff00u32.to_le_bytes());
    let at = 0x8000u32;
    // The first pixel inverts, the second is solid red, the rest is transparent.
    g.vram_mut()[at as usize..][..4].copy_from_slice(&[0xff, 0x7f, 0x00, 0xfc]);
    g.set_crtc(cr::CURSOR_0, 0x80 | (at >> 17) as u8);
    g.set_crtc(cr::CURSOR_1, ((at >> 11 & 0x3f) << 2 | 1) as u8);
    g.write(PRAMDAC_CURSOR_POS, 0);
    let shown = screen(&mut g);
    assert_eq!(shown[..3], [0x00_00_ff, 0xff_00_00, 0]);
}

#[test]
fn a_driver_switches_the_pointer_through_registers_or_the_crtc() {
    let mut g = card();
    small_mode(&mut g, 3, 4);
    g.write(PRAMDAC_CURSOR_POS, 0);
    for (at, green) in [(0x8000, 0x03e0u16), (0x9000, 0x0200)] {
        g.vram_mut()[at..][..2].copy_from_slice(&(0x8000 | green).to_le_bytes());
    }
    let pixel = |g: &mut GeForce| screen(g)[0];
    g.write(PCRTC_CURSOR, 0x8000);
    g.write(PCRTC_CURSOR_CONFIG, CURSOR_IN_VRAM | CURSOR_ENABLE);
    assert_eq!(pixel(&mut g), 0x00_ff_00);
    g.write(PCRTC_CURSOR_CONFIG, CURSOR_IN_VRAM);
    assert_eq!(pixel(&mut g), 0);
    g.set_crtc(cr::CURSOR_0, 0x80);
    g.set_crtc(cr::CURSOR_1, 0x12 << 2 | 1);
    assert_eq!(pixel(&mut g), 0x00_84_00);
}

#[test]
fn the_vertical_blank_interrupts_once_per_frame() {
    let mut g = card();
    g.write(PMC_INTR_EN, 1);
    g.write(PCRTC_INTR_EN, 1);
    let level = |g: &GeForce| g.irq_inputs().level(g.now_ns);
    assert!(!level(&g));
    assert_eq!(g.irq_inputs().next(0), Some(FRAME_NS));
    g.now_ns = FRAME_NS;
    assert!(level(&g));
    assert_eq!(g.read(PMC_INTR), INTR_PCRTC);
    g.write(PCRTC_INTR, 1);
    assert!(!level(&g));
    assert_eq!(g.irq_inputs().next(g.now_ns), Some(2 * FRAME_NS));
}

#[test]
fn the_timer_counts_from_what_it_was_set_to_and_raises_its_alarm() {
    let mut g = card();
    g.write(PMC_INTR_EN, 1);
    g.write(PTIMER_INTR_EN, 1);
    g.write(PTIMER_TIME_HIGH, 5);
    g.write(PTIMER_TIME_LOW, 0x1000);
    g.write(PTIMER_ALARM, 0x3000);
    g.now_ns = 0x1000;
    assert_eq!((g.read(PTIMER_TIME_LOW), g.read(PTIMER_TIME_HIGH)), (0x2000, 5));
    assert!(!g.irq_inputs().level(g.now_ns));
    g.now_ns = 0x2000;
    assert!(g.irq_inputs().level(g.now_ns));
    g.write(PTIMER_INTR, 1);
    assert_eq!(g.read(PMC_INTR), 0);
}

#[test]
fn the_push_buffer_follows_jumps_and_calls() {
    let mut r = Rig::new();
    r.surface(ARGB, 256, 0, 0);
    r.object(1, RECT, SRCCOPY);
    r.send(1, 0x300, &[3]);
    let sub = 0x8000;
    for (i, v) in [1 << 18 | 1 << 13 | 0x3fc, 0x11, 2 << 18 | 1 << 13 | 0x400, 0, 1 << 16 | 1, 0x0002_0000].into_iter().enumerate() {
        r.ram.write(sub + i as u32 * 4, &(v as u32).to_le_bytes());
    }
    r.word(sub | 2);
    r.word(0x2000_0000 | 0x9000);
    r.put = 0x9000;
    r.fill(0x22, 1, 0, 1, 1);
    assert_eq!((r.pixel(0), r.pixel(4)), (0x11, 0x22));
    assert_eq!(r.g.read(USER + 0x44), r.put);
}

#[test]
fn an_unknown_object_stops_the_fifo_with_an_interrupt() {
    let mut r = Rig::new();
    r.g.write(PMC_INTR_EN, 1);
    r.g.write(PFIFO_INTR_EN, u32::MAX);
    r.send(3, 0, &[0xbad]);
    assert_eq!(r.g.read(PFIFO_INTR) & PFIFO_INTR_CACHE_ERROR, 1);
    assert_eq!(r.g.read(PMC_INTR), INTR_PFIFO);
    let at = r.g.read(CACHE1_GET) * 2;
    assert_eq!((r.g.read(CACHE1_METHOD + at), r.g.read(CACHE1_DATA + at)), (3 << 13, 0xbad));
    r.g.write(CACHE1_GET, r.g.reg(CACHE1_GET) + 4);
    r.g.write(PFIFO_INTR, 1);
    r.g.write(CACHE1_PULL0, 1);
    r.send(3, 0x50, &[77]);
    assert_eq!(r.g.read(USER + 0x48), 77, "the FIFO goes on after the driver skipped the command");
}

#[test]
fn channels_take_turns_and_keep_their_own_objects() {
    let mut r = Rig::new();
    r.g.write(PFIFO_MODE, 3);
    let bus = r.dma(0, (1 << 20) - 1, 2);
    r.context(1, bus, 0x4_0000);
    r.send(0, 0x50, &[5]);
    r.ram.write(0x4_0000, &(1u32 << 18 | 0x50).to_le_bytes());
    r.ram.write(0x4_0004, &9u32.to_le_bytes());
    r.g.write(USER + 0x1_0040, 0x4_0008);
    r.run();
    assert_eq!((r.g.read(USER + 0x1_0048), r.g.read(USER + 0x1_0044)), (9, 0x4_0008));
    r.send(0, 0x60, &[VRAM_DMA]);
    assert_eq!(r.g.read(USER + 0x48), 5, "channel 0 comes back with its reference count");
}

#[test]
fn a_context_in_instance_memory_outlasts_a_reset_of_the_engine() {
    let mut r = Rig::new();
    r.surface(ARGB, 256, 0, 0);
    r.object(1, RECT, SRCCOPY);
    r.send(1, 0x300, &[3]);
    let debug = r.g.read(PGRAPH_DEBUG_3);
    r.g.write(PGRAPH_CHANNEL_CTX_POINTER, 0x1800);
    r.g.write(PGRAPH_CHANNEL_CTX_TRIGGER, 2);
    r.g.write(PMC_ENABLE, !(1 << 12));
    r.g.write(PMC_ENABLE, u32::MAX);
    r.g.write(PGRAPH_DEBUG_3, debug);
    r.g.write(PGRAPH_CHANNEL_CTX_POINTER, 0x1800);
    r.g.write(PGRAPH_CHANNEL_CTX_TRIGGER, 1);
    r.g.write(PGRAPH_CTX_CONTROL, 0x1001_0100);
    r.fill(0x123, 0, 0, 1, 1);
    assert_eq!(r.pixel(0), 0x123);
}

#[test]
fn methods_wait_until_the_driver_has_finished_with_an_interrupt() {
    let mut r = Rig::new();
    r.g.write(PGRAPH_DEBUG_3, 0);
    r.g.write(PGRAPH_CTX_CONTROL, 0);
    r.g.write(PGRAPH_INTR_EN, PGRAPH_INTR_CONTEXT_SWITCH);
    r.surface(ARGB, 256, 0, 0);
    assert_eq!(r.g.read(PGRAPH_INTR), PGRAPH_INTR_CONTEXT_SWITCH);
    r.g.write(PGRAPH_INTR, PGRAPH_INTR_CONTEXT_SWITCH);
    r.run();
    assert_eq!((r.g.read(PGRAPH_INTR), r.g.read(PGRAPH_FIFO)), (0, 0));
    r.g.write(PGRAPH_CTX_CONTROL, 0x1001_0100);
    r.g.write(PGRAPH_FIFO, 1);
    r.run();
    r.object(1, RECT, SRCCOPY);
    r.send(1, 0x300, &[3]);
    r.fill(0x123, 0, 0, 1, 1);
    assert_eq!(r.pixel(0), 0x123);
}

#[test]
fn the_older_3d_class_draws_a_masked_picture() {
    const TARGET: u32 = 0x10000;
    let mut r = Rig::new();
    for (address, texels) in [(0x4000, 0x0011_2233), (0x4004, 0x0044_5566), (0x5000, 0x0000_ff00)] {
        r.put_pixel(address, texels);
    }
    r.object(1, 0x96, 0);
    r.send(1, 0x184, &[VRAM_DMA]);
    r.send(1, 0x194, &[VRAM_DMA]);
    r.send(1, 0x200, &[64 << 16, 64 << 16, 0x108, 0x0100_0100, TARGET]);
    r.send(1, 0x2c0, &[0x7ff_0800]);
    r.send(1, 0x2e0, &[0x7ff_0800]);
    r.send(1, 0x358, &[0x0101_0101]);
    r.send(1, 0x398, &[65536f32.to_bits()]);
    r.send(1, 0x6e8, &[(-2048f32).to_bits(), (-2048f32).to_bits()]);
    for i in 0..4 {
        r.send(1, 0x500 + 20 * i, &[1f32.to_bits()]);
    }
    let picture = 0x3300_1951;
    let mask = 0x3300_1dd1;
    r.send(1, 0x218, &[0x4000, 0x5000, picture, mask, 1 << 30, 1 << 30, 64 << 16, 64 << 16]);
    r.send(1, 0x240, &[2 << 16 | 1, 2 << 16 | 1, 0x1100_0000, 0x1100_0000]);
    r.send(1, 0x260, &[0x1819_0000, 0, 0x0819_0000, 0]);
    r.send(1, 0x278, &[0xc00, 0, 0xc00, 0x1800_0000, 0x300c_0000, 0x1c80]);
    r.send(1, 0xdfc, &[8]);
    for (x, y) in [(0u32, 0u32), (2, 0), (2, 1), (0, 1)] {
        r.send(1, 0xc98, &[y << 16 | x]);
        r.send(1, 0xcc0, &[y << 16 | x]);
        r.send(1, 0xc00, &[(x as f32 + 1.0).to_bits(), (y as f32).to_bits(), 0]);
    }
    r.send(1, 0xdfc, &[0]);
    r.run();
    assert_eq!([0, 4, 8, 12].map(|x| r.pixel(TARGET + x) & 0xff_ffff), [0, 0, 0x44_5566, 0]);
    assert_eq!(r.g.graph.unknown, 0);
}

#[test]
fn a_flip_reaches_a_channel_whose_context_is_put_away() {
    let mut r = Rig::new();
    r.object(1, 0x97, 0);
    r.send(1, 0x120, &[0, 0, 2]);
    r.send(1, 0x130, &[0]);
    r.g.write(PGRAPH_CHANNEL_CTX_POINTER, 0x1800);
    r.g.write(PGRAPH_CHANNEL_CTX_TRIGGER, 2);
    let surface = r.g.ramin_read(0x180b8);
    assert_eq!(surface, 2 << 28);
    r.g.ramin_write(0x180b8, surface | 1 << 24);
    r.g.write(PGRAPH_CHANNEL_CTX_TRIGGER, 1);
    r.send(1, 0x50, &[5]);
    assert_eq!((r.g.read(PGRAPH_SURFACE), r.g.read(CACHE1_REF)), (2 << 28 | 1 << 24, 5));
}

#[test]
fn a_semaphore_holds_a_channel_until_it_is_released() {
    let mut r = Rig::new();
    r.send(0, 0x60, &[VRAM_DMA, 0x100, 7]);
    r.send(0, 0x50, &[1]);
    assert_eq!(r.g.read(USER + 0x48), 0);
    assert!(r.g.fifo_waits());
    r.put_pixel(0x100, 7);
    r.run();
    assert_eq!(r.g.read(USER + 0x48), 1);
    r.send(0, 0x6c, &[8]);
    assert_eq!(r.pixel(0x100), 8);
}

#[test]
fn a_new_channel_starts_the_pusher() {
    let mut r = Rig::new();
    let bus = r.dma(0, u32::MAX, 2);
    r.context(1, bus, 0x8000);
    r.g.write(PFIFO_MODE, 3);
    r.g.write(CACHE1_DMA_PUSH, 0);
    r.ram.write(0x8000, &[1 << 18 | 0x50, 5].map(u32::to_le_bytes).concat());
    r.g.write(USER + 0x1_0040, 0x8008);
    r.run();
    assert_eq!(r.g.read(USER + 0x1_0048), 5);
}

#[test]
fn a_channel_that_waits_gives_way_and_keeps_its_queued_methods() {
    let mut r = Rig::new();
    let bus = r.dma(0, u32::MAX, 2);
    r.context(1, bus, 0x8000);
    r.g.write(PFIFO_MODE, 3);
    // The puller is off, as while the driver handles a software method, so that packets queue up.
    r.g.write(CACHE1_PULL0, 0);
    r.send(0, 0x60, &[VRAM_DMA, 0x100, 7]);
    r.send(0, 0x50, &[1]);
    r.send(0, 0x64, &[0x104]);
    r.send(0, 0x6c, &[9]);
    r.g.write(CACHE1_PULL0, 1);
    r.run();
    r.ram.write(0x8000, &[1 << 18 | 0x50, 5].map(u32::to_le_bytes).concat());
    r.g.write(USER + 0x1_0040, 0x8008);
    r.run();
    assert_eq!((r.g.read(USER + 0x48), r.g.read(USER + 0x1_0048)), (0, 5));
    r.put_pixel(0x100, 7);
    r.run();
    assert_eq!((r.g.read(USER + 0x48), r.pixel(0x104)), (1, 9));
}

#[test]
fn rectangles_take_the_clip_and_the_raster_operation_into_account() {
    let mut r = Rig::new();
    r.surface(ARGB, 256, 0, 0);
    r.object(1, RECT, SRCCOPY);
    r.send(1, 0x300, &[3]);
    r.fill(0x00ff_00ff, 0, 0, 4, 4);
    assert_eq!((r.pixel(12), r.pixel(16), r.pixel(3 * 256), r.pixel(4 * 256)), (0x00ff_00ff, 0, 0x00ff_00ff, 0));
    r.object(2, ROP, 0);
    r.send(2, 0x300, &[0x66]);
    r.object(3, CLIP, 0);
    r.send(3, 0x300, &[1 << 16 | 1, 8 << 16 | 8]);
    let (rop, clip) = (r.handle(2), r.handle(3));
    r.object(1, SOLID_RECT, ROP_AND);
    r.send(1, 0x184, &[clip]);
    r.send(1, 0x18c, &[rop]);
    r.send(1, 0x300, &[3]);
    r.send(1, 0x304, &[0x0000_0fff]);
    r.send(1, 0x400, &[0, 2 << 16 | 2]);
    assert_eq!((r.pixel(0), r.pixel(256 + 4)), (0x00ff_00ff, 0x00ff_0f00));
}

#[test]
fn a_glyph_can_mix_the_methods_of_the_other_text_formats() {
    let mut r = Rig::new();
    r.surface(ARGB, 256, 0, 0);
    r.object(1, RECT, SRCCOPY);
    r.send(1, 0x300, &[3, 2]);
    r.send(1, 0x5f4, &[0, 2 << 16 | 8]);
    r.send(1, 0x7f4, &[0xabc]);
    r.send(1, 0xbf4, &[2 << 16 | 8, 2 << 16 | 5, 1 << 16]);
    r.send(1, 0x800, &[0b1010_1000_u32.reverse_bits() >> 24 | 0xff00]);
    let row = |r: &Rig, y: u32| (0..6).map(|x| r.pixel(y * 256 + x * 4) & WHITE).collect::<Vec<_>>();
    assert_eq!(row(&r, 0), [0; 6]);
    assert_eq!(row(&r, 1), [0xabc, 0, 0xabc, 0, 0xabc, 0]);
    assert_eq!(row(&r, 2), [0; 6], "the clip rectangle ends above this row");
}

#[test]
fn a_glyph_of_nibbles_starts_with_the_high_one_and_its_rows_share_words() {
    let mut r = Rig::new();
    r.surface(ARGB, 256, 0, 0);
    for i in 0..16 {
        r.put_pixel(0x1_0000 + i * 4, 0x100 + i);
    }
    r.object(1, INDEXED_IFC, SRCCOPY);
    r.send(1, 0x184, &[VRAM_DMA]);
    r.send(1, 0x3e8, &[4, 1, 0x1_0000, 0, 2 << 16 | 5, 2 << 16 | 6]);
    r.send(1, 0x400, &[0x7856_3412, 0x0000_bc9a]);
    let row = |y: u32| (0..6).map(|x| r.pixel(y * 256 + x * 4) & WHITE).collect::<Vec<_>>();
    assert_eq!(row(0), [0x101, 0x102, 0x103, 0x104, 0x105, 0]);
    assert_eq!(row(1), [0x107, 0x108, 0x109, 0x10a, 0x10b, 0]);
}

#[test]
fn overlapping_blits_move_the_picture_unharmed() {
    let mut r = Rig::new();
    r.surface(ARGB, 256, 0, 0);
    for i in 0..16 {
        r.put_pixel(i * 4, 0x100 + i);
        r.put_pixel(256 + i * 4, 0x200 + i);
    }
    r.object(1, BLIT, SRCCOPY);
    r.send(1, 0x300, &[0, 1 << 16 | 1, 2 << 16 | 15]);
    let row = |r: &Rig, y: u32| (0..16).map(|x| r.pixel(y * 256 + x * 4)).collect::<Vec<_>>();
    assert_eq!(row(&r, 1)[1..], (0x100..0x10f).collect::<Vec<_>>());
    assert_eq!(row(&r, 2)[1..], (0x200..0x20f).collect::<Vec<_>>());
}

#[test]
fn an_image_from_the_cpu_is_converted_to_the_surface_and_cut_to_its_size() {
    let mut r = Rig::new();
    r.surface(RGB565, 128, 0, 0);
    r.object(1, IFC, SRCCOPY);
    r.send(1, 0x300, &[4]);
    r.send(1, 0x304, &[2 << 16 | 1, 2 << 16 | 1, 2 << 16 | 2]);
    r.send(1, 0x400, &[0x00ff_0000, 0x0000_ff00, 0x0000_00ff, 0x00ff_ffff]);
    let at = |x: usize, y: usize| u16::from_le_bytes(r.g.vram()[y * 128 + x * 2..][..2].try_into().unwrap());
    assert_eq!([at(1, 2), at(2, 2), at(1, 3), at(2, 3)], [0xf800, 0, 0x001f, 0]);
}

#[test]
fn an_unfinished_image_row_is_drawn_as_far_as_it_came() {
    let mut r = Rig::new();
    r.surface(Y32, 256, 0, 0);
    r.object(1, IFC, SRCCOPY);
    r.send(1, 0x300, &[4]);
    r.send(1, 0x304, &[0, 2 << 16 | 4, 2 << 16 | 4]);
    let words = |r: &Rig| [0, 4, 8, 12, 256, 260].map(|a| r.pixel(a));
    r.send(1, 0x400, &[1, 2, 3]);
    assert_eq!(words(&r), [1, 2, 3, 0, 0, 0]);
    r.send(1, 0x400, &[4, 5]);
    assert_eq!(words(&r), [1, 2, 3, 4, 5, 0]);
}

#[test]
fn a_scaled_image_doubles_its_source() {
    let mut r = Rig::new();
    r.surface(ARGB, 256, 0, 0);
    r.put_pixel(0x1_0000, 0xaa);
    r.put_pixel(0x1_0004, 0xbb);
    r.object(1, SIFM, SRCCOPY);
    r.send(1, 0x184, &[VRAM_DMA]);
    r.send(1, 0x300, &[4, 3, 0, 1 << 16 | 4, 0, 1 << 16 | 4, 1 << 19, 1 << 20]);
    r.send(1, 0x400, &[1 << 16 | 2, 1 << 16 | 8, 0x1_0000, 0]);
    assert_eq!([0, 4, 8, 12].map(|a| r.pixel(a) & WHITE), [0xaa, 0xaa, 0xbb, 0xbb]);
}

#[test]
fn a_scaled_image_of_the_same_size_is_a_plain_copy() {
    const CENTER: u32 = 1 << 16;
    const CORNER: u32 = 2 << 16;
    const BILINEAR: u32 = 1 << 24;
    // The ways nouveau and ForceWare ask for it.
    for (sampling, point) in [(CENTER, 0), (CORNER | BILINEAR, 0), (CORNER, 0x8_0008)] {
        let mut r = Rig::new();
        r.surface(ARGB, 256, 0, 0);
        let source = [[1, 2, 0], [3, 4, 0], [0, 0, 0]];
        for (i, value) in source.as_flattened().iter().enumerate() {
            r.put_pixel(0x1_0000 + 16 * (i as u32 / 3) + 4 * (i as u32 % 3), value * 16);
        }
        r.object(1, SIFM, SRCCOPY);
        r.send(1, 0x184, &[VRAM_DMA]);
        r.send(1, 0x300, &[4, 3, 0, 2 << 16 | 2, 0, 2 << 16 | 2, 1 << 20, 1 << 20]);
        r.send(1, 0x400, &[3 << 16 | 3, sampling | 16, 0x1_0000, point]);
        assert_eq!([0, 4, 0x100, 0x104].map(|a| r.pixel(a) & 0xff), [16, 32, 48, 64], "{sampling:#x}");
    }
}

#[test]
fn a_two_color_bitmap_skips_colors_without_alpha_only_in_the_and_operations() {
    const SRCCOPY_AND: u32 = 0;
    for (operation, shown) in [(SRCCOPY, [0x12, 0x34]), (SRCCOPY_AND, [0x55, 0x55])] {
        let mut r = Rig::new();
        r.surface(ARGB, 256, 0, 0);
        r.put_pixel(0, 0x55);
        r.put_pixel(4, 0x55);
        r.object(1, RECT, operation);
        r.send(1, 0x300, &[3]);
        r.send(1, 0x304, &[2]);
        r.send(1, 0xbe4, &[0, 1 << 16 | 32, 0x12, 0x34, 1 << 16 | 32, 1 << 16 | 32, 0]);
        r.send(1, 0xc00, &[0b10]);
        assert_eq!([0, 4].map(|a| r.pixel(a) & 0xff), shown, "operation {operation:#x}");
    }
}

#[test]
fn a_memory_copy_moves_lines_and_reports_when_it_is_done() {
    let mut r = Rig::new();
    let note = r.dma(0x5000, 0xff, 2);
    r.name(0x77, note, 0, 0);
    r.object(1, M2MF, 0);
    r.ram.write(0x6000, b"abcdefgh");
    r.g.now_ns = 0x40;
    r.send(1, 0x180, &[0x77, BUS_DMA, VRAM_DMA]);
    r.send(1, 0x104, &[0]);
    r.send(1, 0x30c, &[0x6000, 0x2000, 4, 256, 3, 2, 0x101, 0]);
    r.send(1, 0x100, &[0]);
    assert_eq!(r.g.read(PGRAPH_INTR), 0);
    assert_eq!((&r.g.vram()[0x2000..0x2004], &r.g.vram()[0x2100..0x2104]), (&b"abc\0"[..], &b"efg\0"[..]));
    let mut done = [0; 16];
    r.ram.read(0x5010, &mut done);
    assert_eq!((done[0], done[15]), (0x40, 0));
    r.send(1, 0x104, &[1]);
    r.send(1, 0x100, &[0]);
    assert_eq!((r.g.read(PGRAPH_INTR), r.g.read(PGRAPH_NSOURCE)), (PGRAPH_INTR_NOTIFY, NSOURCE_NOTIFICATION));
    assert_eq!((r.g.read(PGRAPH_NOTIFY), r.g.read(PGRAPH_TRAPPED_ADDR) & 0x1ffc), (NOTIFY_AWAKEN, 0x100));
    let object = r.g.read(0x40_0158) << 4;
    assert_eq!(r.g.ramin_read(object) & 0xff, M2MF);
    r.g.write(PGRAPH_INTR, PGRAPH_INTR_NOTIFY);
    assert_eq!((r.g.read(PGRAPH_INTR), r.g.read(PGRAPH_NSOURCE)), (0, 0));
}

#[test]
fn an_object_names_the_notifier_that_a_method_gave_it() {
    let mut r = Rig::new();
    let note = r.dma(0x5000, 0xff, 2);
    r.name(0x77, note, 0, 0);
    for class in [M2MF, 0x97] {
        r.object(1, class, 0);
        r.send(1, 0x180, &[0x77]);
        assert_eq!(r.g.read(0x40_0150) >> 16 << 4, note, "class {class:#x}");
    }
}

#[test]
fn the_driver_skips_a_software_method_in_the_last_cache_entry() {
    let mut r = Rig::new();
    r.g.write(CACHE1_PUT, 0x1fc);
    r.g.write(CACHE1_GET, 0x1fc);
    r.send(1, 0x308, &[7]);
    assert_eq!(r.g.read(PFIFO_INTR), PFIFO_INTR_CACHE_ERROR);
    r.g.write(CACHE1_GET, 0x200);
    r.g.write(PFIFO_INTR, PFIFO_INTR_CACHE_ERROR);
    r.g.write(CACHE1_PULL0, 1);
    r.send(1, 0x50, &[3]);
    assert_eq!((r.g.read(CACHE1_REF), r.g.read(PFIFO_INTR)), (3, 0));
}

#[test]
fn a_failed_method_names_the_engine_of_its_subchannel() {
    let mut r = Rig::new();
    r.object(2, RECT, SRCCOPY);
    r.send(1, 0x504, &[7]);
    assert_eq!((r.g.read(PFIFO_INTR), r.g.read(CACHE1_PULL1)), (PFIFO_INTR_CACHE_ERROR, 0));
    let mut r = Rig::new();
    r.object(2, RECT, SRCCOPY);
    r.send(2, 0x184, &[0xbad]);
    assert_eq!((r.g.read(PFIFO_INTR), r.g.read(CACHE1_PULL1)), (PFIFO_INTR_CACHE_ERROR, 1));
}

#[test]
fn only_a_flip_stall_waits_for_the_next_buffer() {
    const COUNT: u32 = 0x50;
    let mut r = Rig::new();
    r.object(1, 0x97, 0);
    // Two buffers: number 0 is shown and number 1 gets drawn.
    r.send(1, 0x120, &[0, 1, 2]);
    r.send(1, 0x12c, &[0]);
    r.send(1, COUNT, &[1]);
    assert_eq!(r.g.read(CACHE1_REF), 1);
    r.send(1, 0x130, &[0]);
    r.send(1, 0x100, &[0]);
    r.send(1, COUNT, &[2]);
    assert_eq!(r.g.read(CACHE1_REF), 1);
    r.g.write(PGRAPH_INCREMENT, INCREMENT_READ_3D);
    r.run();
    assert_eq!(r.g.read(CACHE1_REF), 2);
}

#[test]
fn a_state_saved_between_commands_goes_on_where_it_was() {
    let mut r = Rig::new();
    r.surface(ARGB, 256, 0, 0);
    r.object(1, RECT, SRCCOPY);
    r.send(1, 0x300, &[3]);
    let mut w = Writer::new();
    r.g.save(&mut w);
    let bytes = w.buf;
    let vram = r.g.vram().to_vec();
    r.g = GeForce::new(vec![0x55, 0xaa]);
    r.g.load(&mut Reader::new(&bytes)).unwrap();
    r.g.vram_mut().copy_from_slice(&vram);
    r.fill(0x77, 0, 0, 1, 1);
    assert_eq!(r.pixel(0), 0x77);
}

#[test]
fn the_worker_thread_runs_what_the_guest_submits() {
    struct Shared(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
    impl BusMemory for Shared {
        fn read(&mut self, addr: u32, buf: &mut [u8]) {
            buf.copy_from_slice(&self.0.lock().unwrap()[addr as usize..][..buf.len()]);
        }
        fn write(&mut self, _: u32, _: &[u8]) {}
    }
    let mut c = Card::new(Vec::new());
    let ram = std::sync::Arc::new(std::sync::Mutex::new(vec![0; 0x10000]));
    c.write(0x71_2000, 0x3d | 3 << 12 | 2 << 16);
    c.write(0x71_2004, 0xffff);
    c.write(0x71_2008, 3);
    for (reg, v) in [
        (PFIFO_RAMHT, 0x0300_0100),
        (PFIFO_RAMFC, 0x110),
        (PFIFO_MODE, 1),
        (CACHE1_PUSH1, 0x100),
        (CACHE1_DMA_INSTANCE, 0x1200),
        (CACHE1_DMA_PUSH, 1),
        (CACHE1_PUSH0, 1),
        (CACHE1_PULL0, 1),
        (PFIFO_CACHES, 1),
    ] {
        c.write(reg, v);
    }
    c.start_thread(Box::new(Shared(ram.clone())), Box::new(|| {}));
    for i in 0..1000u32 {
        let at = (i * 8) as usize;
        ram.lock().unwrap()[at..at + 8].copy_from_slice(&[(1u32 << 18 | 0x50).to_le_bytes(), i.to_le_bytes()].concat());
        c.write(USER + 0x40, at as u32 + 8);
    }
    c.finish(&mut NoBus);
    assert_eq!((c.mmio_read(USER + 0x44, 4), c.mmio_read(USER + 0x48, 4)), (8000, 999));
}

#[test]
fn the_push_buffer_address_becomes_valid_again_after_a_driver_invalidates_it() {
    let mut c = Card::new(Vec::new());
    c.write(CACHE1_DMA_CTL, 0x1234);
    assert_eq!(c.mmio_read(CACHE1_DMA_CTL, 4), 0x8000_1234);
}

const TARGET: u32 = 0x10_0000;

/// Has an object of class 0x97 on subchannel 1 draw 64 x 32 pixels of 32 bits at `TARGET`.
fn kelvin_surface(r: &mut Rig) {
    r.object(1, 0x97, 0);
    r.send(1, 0x194, &[VRAM_DMA, VRAM_DMA]);
    r.send(1, 0x200, &[64 << 16, 32 << 16, 0x128, 256 << 16 | 256, TARGET, TARGET + 0x1_0000]);
}

fn written_pages(r: &Rig) -> Vec<usize> {
    let mut pages = Vec::new();
    r.g.written.as_ref().unwrap().drain(|at| pages.push(at));
    pages
}

#[test]
fn the_nv2a_takes_commands_from_the_memory_it_draws_in_and_reports_the_pages() {
    let mut r = Rig::nv2a();
    kelvin_surface(&mut r);
    written_pages(&r);
    r.send(1, 0x1d90, &[0xff12_3456]);
    r.send(1, 0x1d98, &[63 << 16, 31 << 16]);
    r.send(1, 0x1d94, &[0xf0]);
    assert_eq!((r.pixel(TARGET), r.pixel(TARGET + 256 * 31 + 252)), (0xff12_3456, 0xff12_3456));
    assert_eq!(written_pages(&r)[..2], [TARGET as usize, TARGET as usize + 0x1000]);
}

#[test]
fn a_semaphore_of_the_nv2a_lands_in_the_machines_memory() {
    let mut r = Rig::nv2a();
    let at = r.dma(0x20_0000, 0xfff, 2);
    r.name(0x55, at, 0, 0);
    r.object(1, 0x97, 0);
    r.send(1, 0x1a4, &[0x55]);
    written_pages(&r);
    r.send(1, 0x1d6c, &[0x20, 0x600d]);
    assert_eq!(r.pixel(0x20_0020), 0x600d);
    assert_eq!(written_pages(&r), [0x20_0000]);
}

#[test]
fn the_nv2a_shows_the_pattern_color_that_direct3d_waits_for() {
    let mut r = Rig::nv2a();
    r.object(1, 0x44, 0);
    r.send(1, 0x310, &[0x1234_5674]);
    assert_eq!(r.g.read(0x40_0b10), 0x1234_5674);
}

#[test]
fn a_blit_of_the_nv2a_copies_between_two_places_in_memory() {
    let mut r = Rig::nv2a();
    r.put_pixel(TARGET + 4, 0xabcd);
    r.surface(ARGB, 256, TARGET, TARGET + 0x1_0000);
    r.object(1, BLIT, SRCCOPY);
    r.send(1, 0x19c, &[r.handle(0)]);
    r.send(1, 0x300, &[0, 1 << 16 | 2, 1 << 16 | 4]);
    assert_eq!(r.pixel(TARGET + 0x1_0000 + 256 + 12), 0xabcd);
    assert_eq!(r.g.graph.unknown, 0);
}

#[test]
fn instance_memory_of_the_nv2a_counts_down_from_the_end_of_memory() {
    let mut r = Rig::nv2a();
    let end = r.g.vram_size() as u32;
    r.g.write(PRAMIN + 0x14, 0x1234_5678);
    assert_eq!(r.pixel(end - 0x20 + 4), 0x1234_5678);
}

#[test]
fn the_timer_of_the_nv2a_runs_from_its_core_clock() {
    let mut r = Rig::nv2a();
    r.g.write(PRAMDAC_NVPLL, 0x0001_1c01);
    r.g.write(PTIMER_CLOCK_DIV, 112);
    r.g.write(PTIMER_CLOCK_MUL, 15);
    let start = r.g.read(PTIMER_TIME_LOW);
    r.g.now_ns = 1_000_000;
    let passed = r.g.read(PTIMER_TIME_LOW) - start;
    assert!((999_900..=1_000_000).contains(&passed), "233 MHz * 15 / 112 counts nanoseconds in steps of 32: {passed}");
    r.g.write(PTIMER_CLOCK_MUL, 30);
    assert!(r.g.read(PTIMER_TIME_LOW) - start - passed <= 32, "a new rate does not move the time");
}

#[test]
fn an_interlaced_mode_of_the_nv2a_has_the_lines_of_both_fields() {
    let mut r = Rig::nv2a();
    small_mode(&mut r.g, 0x83, 4);
    assert_eq!(r.g.mode().map(|m| (m.width, m.height, m.bits)), Some((64, 32, 32)));
    r.g.set_crtc(cr::INTERLACE, 0x3f);
    assert_eq!(r.g.mode().map(|m| (m.width, m.height)), Some((64, 64)));
}

#[test]
fn a_widescreen_mode_of_the_nv2a_shows_only_the_middle_of_its_lines() {
    let mut r = Rig::nv2a();
    small_mode(&mut r.g, 0x83, 40);
    r.g.set_crtc(1, (704_u32 / 8 - 1) as u8);
    for (reg, v) in [(PRAMDAC_FP_HDISPLAY_END, 719), (PRAMDAC_FP_HVALID_START, 32), (PRAMDAC_FP_HVALID_END, 685)] {
        r.g.write(reg, v);
    }
    assert_eq!(r.g.mode().map(|m| m.width), Some(704));
    r.g.write(PRAMDAC_FP_DEBUG_0, 0x2110_1100 | FP_XSCALE_ENABLE);
    assert_eq!(r.g.mode().map(|m| m.width), Some(640));
}

#[test]
fn vertex_constants_of_the_nv2a_can_be_read_and_written_through_registers() {
    let mut r = Rig::nv2a();
    r.object(1, 0x97, 0);
    r.send(1, 0x1ea4, &[5]);
    r.send(1, 0xb80, &[1, 2, 3, 4]);
    r.g.write(PGRAPH_RDI_INDEX, RDI_VERTEX_CONSTANTS_0 << 16 | 5 << 4);
    let row = [(); 4].map(|_| r.g.read(PGRAPH_RDI_DATA));
    let mut sorted = row;
    sorted.sort();
    assert_eq!(sorted, [1, 2, 3, 4]);
    r.g.write(PGRAPH_RDI_INDEX, RDI_VERTEX_CONSTANTS_0 << 16 | 6 << 4);
    row.iter().for_each(|&v| r.g.write(PGRAPH_RDI_DATA, v));
    r.g.write(PGRAPH_RDI_INDEX, RDI_VERTEX_CONSTANTS_0 << 16 | 6 << 4);
    assert_eq!([(); 4].map(|_| r.g.read(PGRAPH_RDI_DATA)), row);
}

#[test]
fn a_longer_frame_moves_the_next_vertical_blank() {
    let mut r = Rig::nv2a();
    r.g.write(PCRTC_INTR_EN, 1);
    r.g.write(PMC_INTR_EN, 1);
    r.g.set_frame_ns(20_000_000);
    assert_eq!(r.g.irq_inputs().next(0), Some(20_000_000));
}

#[test]
fn the_nv2a_takes_up_the_other_set_of_display_registers_at_once() {
    let mut r = Rig::nv2a();
    r.g.write(PRAMDAC_SET, 1);
    assert_eq!(r.g.read(PRAMDAC_SET), 0x11, "the Xbox's kernel waits for this before it changes the video mode");
    r.g.write(PRAMDAC_SET, 0);
    assert_eq!(r.g.read(PRAMDAC_SET), 0);
}
