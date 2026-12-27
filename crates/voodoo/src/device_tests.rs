use super::*;

const MS: u64 = 1_000_000;
const LFB: u32 = 0x40_0000;

fn reg(n: usize) -> u32 {
    n as u32 * 4
}

/// A card in 640x480 that drives the monitor.
fn card() -> Voodoo {
    let mut v = Voodoo::new();
    v.set_init_enable(1);
    for (r, x) in [
        (FBI_INIT1, 10 << 4),
        (FBI_INIT2, 150 << 11),
        (VIDEO_DIMENSIONS, 639 | 480 << 16),
        (FBI_INIT0, 1),
        (LFB_MODE, 0),
    ] {
        v.write(reg(r), 4, x, 0);
    }
    v
}

fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
    let start = Instant::now();
    while !ready() {
        assert!(start.elapsed() < Duration::from_secs(5), "{what}");
        thread::yield_now();
    }
}

#[test]
fn reads_see_all_writes_before_them() {
    let mut v = card();
    for n in 0..1000 {
        v.write(LFB, 4, n, 0);
        assert_eq!(v.read(LFB, 4, 0), n);
    }
    assert_eq!(v.read(LFB + 2, 2, 0), 0);
}

#[test]
fn init_registers_need_the_enable_bit() {
    let mut v = Voodoo::new();
    let before = v.read(reg(FBI_INIT1), 4, 0);
    v.write(reg(FBI_INIT1), 4, !before, 0);
    assert_eq!(v.read(reg(FBI_INIT1), 4, 0), before);
}

#[test]
fn the_retrace_bit_is_clear_in_the_vertical_blank() {
    let mut v = card();
    let t = v.front.timing;
    let shown = |v: &mut Voodoo, ns| v.read(reg(STATUS), 4, ns) >> 6 & 1;
    assert_eq!(shown(&mut v, t.visible_ns() / 2), 1);
    assert_eq!(shown(&mut v, t.visible_ns() + 1000), 0);
    assert_eq!(shown(&mut v, t.frame_ns + 1000), 1);
}

#[test]
fn a_synced_swap_counts_as_pending_until_its_vertical_blank() {
    let mut v = card();
    let pending = |v: &mut Voodoo, ns| v.read(reg(STATUS), 4, ns) >> 28 & 7;
    v.write(reg(SWAPBUFFER_CMD), 4, 1, 0);
    assert_eq!(pending(&mut v, MS), 1);
    let at = v.next_event_ns().unwrap();
    wait_for("the queue is read", || v.shared.head.load(Acquire) == v.shared.tail.load(Acquire));
    v.tick(at);
    wait_for("the swap finishes", || pending(&mut v, at) == 0);
    assert_eq!(v.read(reg(STATUS), 4, at) >> 10 & 3, 1);
}

#[test]
fn a_read_behind_a_synced_swap_gets_through() {
    let mut v = card();
    for _ in 0..3 {
        v.write(reg(SWAPBUFFER_CMD), 4, 1, 0);
    }
    v.write(LFB, 4, 0x1234, 0);
    assert_eq!(v.read(LFB, 4, 0), 0x1234);
}

#[test]
fn drawing_on_the_shown_buffer_reaches_the_monitor() {
    let mut v = card();
    let (mut seen, mut out) = (0, Vec::new());
    v.write(LFB, 4, 0xffff_ffff, 0);
    let mut now = 0;
    wait_for("the picture shows it", || {
        now += MS;
        v.tick(now);
        v.new_picture(&mut seen, &mut out);
        out.first() == Some(&0xff_ffff)
    });
    assert_eq!(out.len(), 640 * 480);
}

#[test]
fn a_user_interrupt_raises_the_pin_with_its_tag() {
    let mut v = card();
    v.set_init_enable(1 | 1 << INIT_INTERRUPT);
    v.write(reg(INTR_CTRL), 4, 1 << INTR_USER, 0);
    v.write(reg(USER_INTR_CMD), 4, 0x55 << 2, 0);
    wait_for("the interrupt arrives", || {
        v.tick(0);
        v.interrupt()
    });
    assert_eq!(v.read(reg(INTR_CTRL), 4, 0) >> 12 & 0xff, 0x55);
    v.write(reg(INTR_CTRL), 4, 1 << 31, 0);
    assert!(!v.interrupt());
}

#[test]
fn saved_state_comes_back() {
    let mut v = card();
    v.write(LFB, 4, 0xabcd, 0);
    v.write(reg(SWAPBUFFER_CMD), 4, 1, 0);
    v.settle(MS);
    let mut w = Writer::new();
    v.save(&mut w);
    let mut back = Voodoo::new();
    back.load(&mut Reader::new(&w.buf), 0).unwrap();
    assert!(back.showing());
    assert_eq!(back.read(reg(STATUS), 4, MS) >> 10 & 3, 1);
    back.write(reg(LFB_MODE), 4, 1 << 6, MS);
    assert_eq!(back.read(LFB, 4, MS), 0xabcd);
}

/// A card whose command FIFO takes the megabyte from 3 MB on.
fn card_with_fifo() -> Voodoo {
    let mut v = card();
    for (r, x) in [
        (CMDFIFO_BASE_ADDR, 0x300 | 0x3ff << 16),
        (CMDFIFO_RD_PTR, 0x30_0000),
        (CMDFIFO_DEPTH, 0),
        (CMDFIFO_HOLES, 0),
        (FBI_INIT7, 1 << 8),
    ] {
        v.write(reg(r), 4, x, 0);
    }
    v
}

/// Packet 1: `n` values for `reg` and what follows it.
fn set_registers(reg: usize, n: u32) -> u32 {
    1 | (reg as u32) << 3 | 1 << 15 | n << 16
}

fn store(v: &Voodoo, at: usize, words: &[u32]) {
    let (memory, _) = v.fifo_window().unwrap();
    for (n, w) in words.iter().enumerate() {
        unsafe { memory.cast::<u32>().add(at + n).write_volatile(*w) };
    }
}

#[test]
fn packets_written_straight_to_the_fifos_memory_are_executed() {
    let mut v = card_with_fifo();
    store(&v, 0, &[set_registers(COLOR0, 2), 0x1234, 0x5678]);
    assert_eq!((v.read(reg(COLOR0), 4, 0), v.read(reg(COLOR1), 4, 0)), (0x1234, 0x5678));
    assert_eq!(v.read(reg(CMDFIFO_RD_PTR), 4, 0), 0x30_000c);
    store(&v, 3, &[3 << 3 | (0x30_0000 / 4) << 6]);
    store(&v, 0, &[set_registers(COLOR0, 1), 0x9999]);
    assert_eq!(v.read(reg(COLOR0), 4, 0), 0x9999, "the stream goes on where a jump leads");
}

#[test]
fn any_value_gets_through_the_fifos_memory() {
    let mut v = card_with_fifo();
    let unwritten = unsafe { v.fifo_window().unwrap().0.cast::<u32>().read_volatile() };
    store(&v, 0, &[set_registers(COLOR0, 2), unwritten, unwritten]);
    wait_for("the card gets idle", || v.read(reg(STATUS), 4, 0) >> 7 & 7 == 0);
    assert_eq!((v.read(reg(COLOR0), 4, 0), v.read(reg(COLOR1), 4, 0)), (unwritten, unwritten));
}

#[test]
fn frame_buffer_writes_keep_their_place_between_fifo_packets() {
    let mut v = card_with_fifo();
    let fill = |v: &mut Voodoo, at: usize, colour: u32| {
        let clip = [set_registers(CLIP_LEFT_RIGHT, 2), 640, 480];
        let draw = [set_registers(FBZ_MODE, 1), 1 << 9, set_registers(COLOR1, 1), colour, set_registers(FASTFILL_CMD, 1), 0];
        store(v, at, &[&clip[..], &draw].concat());
    };
    for n in 0..200 {
        fill(&mut v, n * 18, 0xff_ffff);
        v.write(LFB, 4, 0x1111_1111, 0);
        assert_eq!(v.read(LFB, 4, 0), 0x1111_1111, "a fill from before the write came after it");
        fill(&mut v, n * 18 + 9, 0);
        assert_eq!(v.read(LFB, 4, 0), 0, "the second fill came too early");
    }
}
