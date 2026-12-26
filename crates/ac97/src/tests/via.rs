use super::{LATENCY, Ram, Sink};
use crate::codec::{self, VRA};
use crate::via::*;

const TABLE: u32 = 0x1000;
const LINK_UP: u8 = link::ENABLE | link::RESET_N | link::PCM;
const STEREO_16: u8 = kind::STEREO | kind::WIDE;

struct Rig {
    a: Via686,
    ram: Ram,
    sink: Sink,
    now: u64,
}

impl Rig {
    /// A controller whose codec plays at 0 dB, and a table of entries of
    /// `len` bytes each, the n-th filled with bytes of the value n + 1.
    fn new(entries: &[(u32, u32)]) -> Rig {
        let sink = Sink::default();
        sink.0.lock().unwrap().queued = LATENCY;
        let mut ram = Ram(vec![0; 0x20_0000]);
        for (n, &(len, bits)) in entries.iter().enumerate() {
            let addr = 0x2_0000 + n as u32 * 0x8000;
            let e = TABLE as usize + n * 8;
            ram.0[e..e + 4].copy_from_slice(&addr.to_le_bytes());
            ram.0[e + 4..e + 8].copy_from_slice(&(bits | len).to_le_bytes());
            ram.0[addr as usize..(addr + len) as usize].fill(n as u8 + 1);
        }
        let mut r = Rig { a: Via686::new(codec::Model::Vt1612a, Box::new(sink.clone())), ram, sink, now: 1_000_000_000 };
        r.a.set_link(LINK_UP);
        r.write_codec(codec::reg::MASTER_VOLUME, 0);
        r.write_codec(codec::reg::PCM_OUT_VOLUME, 0x0808);
        r
    }

    fn write(&mut self, off: u16, size: u8, v: u32) {
        self.a.write(off, size, v, &mut self.ram);
    }

    fn write_codec(&mut self, reg: u8, v: u16) {
        self.write(CODEC, 4, (reg as u32) << 16 | v as u32);
    }

    /// The codec register after a read command for `reg`.
    fn read_codec(&mut self, reg: u8) -> u32 {
        self.write(CODEC, 4, 1 << 25 | 1 << 23 | (reg as u32) << 16);
        self.a.read(CODEC, 4)
    }

    fn start(&mut self, stream: u16, kind: u8) {
        self.write(stream + reg::TABLE, 4, TABLE);
        self.write(stream + reg::TYPE, 1, kind as u32);
        self.write(stream + reg::CONTROL, 1, control::START as u32);
        self.a.run(self.now, &mut self.ram);
    }

    /// Lets the host play `frames` at 48 kHz and runs the controller after that.
    fn play(&mut self, frames: u64) {
        self.sink.drain(frames as usize);
        self.now += (frames * 1_000_000_000).div_ceil(48000);
        self.a.run(self.now, &mut self.ram);
    }

    fn status(&self, stream: u16) -> u8 {
        self.a.read(stream + reg::STATUS, 1) as u8
    }

    /// Entry after the current one, and the bytes left of the current one.
    fn position(&self, stream: u16) -> (u32, u32) {
        ((self.a.read(stream + reg::TABLE, 4) - TABLE) / 8, self.a.read(stream + reg::COUNT, 4))
    }
}

#[test]
fn codec_registers_are_reached_through_the_command_register() {
    let mut r = Rig::new(&[]);
    assert_eq!(r.read_codec(codec::reg::VENDOR_ID1), 0x02fc_5649);
    assert_eq!(r.read_codec(codec::reg::VENDOR_ID2) & 0xffff, 0x4161);
    r.write_codec(codec::reg::MASTER_VOLUME, 0x0102);
    assert_eq!(r.read_codec(codec::reg::MASTER_VOLUME) & 0xffff, 0x0102);
}

#[test]
fn a_codec_command_in_pieces_starts_with_its_index() {
    let mut r = Rig::new(&[]);
    r.write(CODEC, 2, 0x0304);
    assert_ne!(r.a.read(CODEC, 2), r.read_codec(codec::reg::MASTER_VOLUME) & 0xffff);
    r.write(CODEC, 2, 0x0304);
    r.write(CODEC + 2, 1, codec::reg::MASTER_VOLUME as u32);
    assert_eq!(r.read_codec(codec::reg::MASTER_VOLUME) & 0xffff, 0x0304);
}

#[test]
fn no_codec_answers_as_the_second_one_or_while_the_link_is_down() {
    let mut r = Rig::new(&[]);
    r.write(CODEC, 4, 1 << 30 | 1 << 27 | 0xfc << 16);
    assert_eq!(r.a.read(CODEC, 4) >> 24 & 0x0a, 0);
    r.a.set_link(link::ENABLE);
    assert!(!r.a.codec_ready());
    assert_eq!(r.read_codec(codec::reg::VENDOR_ID1) >> 24, 0);
}

#[test]
fn holding_the_links_reset_resets_the_codec() {
    let mut r = Rig::new(&[]);
    r.a.set_link(0);
    r.a.set_link(LINK_UP);
    assert_eq!(r.read_codec(codec::reg::MASTER_VOLUME) & 0xffff, 0x8000);
}

#[test]
fn an_entry_with_flag_interrupts_and_waits_for_the_guest() {
    let mut r = Rig::new(&[(400, entry::FLAG), (400, entry::EOL)]);
    r.start(PLAYBACK, STEREO_16 | kind::INT_FLAG | kind::INT_EOL | kind::AUTO_START);
    r.play(99);
    assert!(!r.a.irq());
    r.play(50);
    assert_eq!(r.status(PLAYBACK), status::ACTIVE | status::FLAG);
    assert!(r.a.irq());
    assert_eq!((r.sink.take().len(), r.position(PLAYBACK)), (100, (1, 0)));
    r.write(PLAYBACK + reg::STATUS, 1, status::FLAG as u32);
    assert!(!r.a.irq());
    assert_eq!(r.position(PLAYBACK), (2, 400));
}

#[test]
fn playback_makes_up_for_the_time_it_waited() {
    let mut r = Rig::new(&[(400, entry::FLAG), (0x4000, entry::EOL)]);
    r.start(PLAYBACK, STEREO_16);
    r.play(150);
    r.play(150);
    r.write(PLAYBACK + reg::STATUS, 1, status::FLAG as u32);
    r.play(0);
    assert_eq!(r.sink.0.lock().unwrap().queued, LATENCY);
}

#[test]
fn the_end_of_the_table_stops_playback_unless_it_starts_over() {
    let table = [(400, 0), (400, entry::EOL)];
    let mut r = Rig::new(&table);
    r.start(PLAYBACK, STEREO_16 | kind::INT_EOL);
    r.play(250);
    assert_eq!((r.status(PLAYBACK), r.a.irq()), (status::EOL, true));
    assert_eq!(r.sink.take().len(), 200);

    let mut r = Rig::new(&table);
    r.start(PLAYBACK, STEREO_16 | kind::INT_EOL | kind::AUTO_START);
    r.play(250);
    assert_eq!((r.status(PLAYBACK), r.a.irq()), (status::ACTIVE | status::EOL, true));
    assert_eq!(r.position(PLAYBACK), (1, 200));
}

#[test]
fn a_start_while_playing_plays_the_table_once_more() {
    let mut r = Rig::new(&[(400, entry::EOL)]);
    r.start(PLAYBACK, STEREO_16);
    r.write(PLAYBACK + reg::CONTROL, 1, control::START as u32);
    assert_eq!(r.status(PLAYBACK), status::ACTIVE | status::QUEUED);
    r.play(300);
    assert_eq!(r.status(PLAYBACK), status::EOL);
    assert_eq!(r.sink.take().len(), 200);
}

#[test]
fn an_entry_with_stop_waits_without_an_interrupt() {
    let mut r = Rig::new(&[(400, entry::STOP), (400, entry::EOL)]);
    r.start(PLAYBACK, STEREO_16 | kind::INT_FLAG | kind::INT_EOL);
    r.play(150);
    assert_eq!((r.status(PLAYBACK), r.a.irq()), (status::ACTIVE | status::STOPPED, false));
    r.write(PLAYBACK + reg::STATUS, 1, status::STOPPED as u32);
    r.play(150);
    assert_eq!(r.status(PLAYBACK), status::EOL);
}

#[test]
fn pause_holds_the_position_and_terminate_ends_playback() {
    let mut r = Rig::new(&[(4000, entry::EOL)]);
    r.start(PLAYBACK, STEREO_16);
    r.play(100);
    r.write(PLAYBACK + reg::CONTROL, 1, control::PAUSE as u32);
    r.play(100);
    assert_eq!(r.position(PLAYBACK), (1, 3600));
    assert_eq!(r.status(PLAYBACK), status::ACTIVE | status::PAUSED);
    assert_eq!(r.a.read(PLAYBACK + reg::CONTROL, 1), control::PAUSE as u32);
    r.write(PLAYBACK + reg::CONTROL, 1, control::TERMINATE as u32);
    assert_eq!(r.status(PLAYBACK), 0);
}

#[test]
fn every_sample_format_plays_as_16_bit_stereo() {
    for (kind, frames, sample) in [
        (0, 400, [(1 ^ 0x80u8) as i8 as i16 * 256; 2]),
        (kind::STEREO, 200, [(1 ^ 0x80u8) as i8 as i16 * 256; 2]),
        (kind::WIDE, 200, [0x0101; 2]),
        (STEREO_16, 100, [0x0101; 2]),
    ] {
        let mut r = Rig::new(&[(400, entry::EOL)]);
        r.start(PLAYBACK, kind);
        r.play(500);
        assert_eq!(r.sink.take(), vec![sample; frames], "type {kind:#x}");
    }
}

#[test]
fn the_codecs_rate_counts_only_while_the_link_lets_it_vary() {
    let mut r = Rig::new(&[(0x4000, entry::EOL)]);
    r.write_codec(codec::reg::EXT_AUDIO_CTRL, VRA);
    r.write_codec(codec::reg::FRONT_DAC_RATE, 22050);
    r.start(PLAYBACK, STEREO_16);
    r.play(100);
    assert_eq!(r.sink.0.lock().unwrap().rate, 48000);
    r.a.set_link(LINK_UP | link::VARIABLE_RATE);
    r.play(100);
    assert_eq!(r.sink.0.lock().unwrap().rate, 22050);
}

#[test]
fn capture_records_silence_in_its_format_at_the_codecs_rate() {
    for (kind, byte, left) in [(0, 0x80, 300), (STEREO_16, 0, 0)] {
        let mut r = Rig::new(&[(400, entry::EOL)]);
        r.start(CAPTURE, kind);
        r.play(100);
        assert_eq!(r.position(CAPTURE).1, left);
        assert_eq!(r.ram.0[0x2_0000], byte);
    }
}

#[test]
fn the_shadow_register_gathers_the_streams_status() {
    let mut r = Rig::new(&[(400, entry::FLAG), (400, entry::EOL)]);
    r.start(PLAYBACK, STEREO_16);
    r.play(150);
    r.write(FM + reg::TABLE, 4, TABLE);
    r.write(FM + reg::CONTROL, 1, control::START as u32);
    assert_eq!(r.a.read(SHADOW, 4), 1 << 0 | 1 << 12 | 1 << 14);
}

#[test]
fn a_table_of_empty_entries_does_not_hang_the_controller() {
    let mut r = Rig::new(&[(0, entry::EOL)]);
    r.start(PLAYBACK, STEREO_16 | kind::AUTO_START);
    r.play(100);
    assert_eq!(r.status(PLAYBACK) & status::ACTIVE, status::ACTIVE);
}

#[test]
fn a_reset_stops_every_stream_and_drops_the_link() {
    let mut r = Rig::new(&[(400, entry::FLAG)]);
    r.start(PLAYBACK, STEREO_16 | kind::INT_FLAG);
    r.play(150);
    r.a.reset();
    assert!(!r.a.irq() && !r.a.codec_ready());
    assert!((0..REGS_LEN).all(|off| r.a.read(off, 1) == 0));
}

#[test]
fn a_restored_stream_goes_on_where_it_was() {
    let mut r = Rig::new(&[(400, 0), (400, entry::EOL)]);
    r.start(PLAYBACK, STEREO_16);
    r.play(150);
    let mut w = snapshot::Writer::new();
    w.put(&r.a);
    let mut s = Rig::new(&[(400, 0), (400, entry::EOL)]);
    snapshot::Reader::new(&w.buf).get(&mut s.a).unwrap();
    assert_eq!(s.position(PLAYBACK), (2, 200));
}
