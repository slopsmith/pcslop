use std::sync::{Arc, Mutex};

use super::codec::{param, verb};
use super::*;

struct Ram(Vec<u8>);

impl DmaMemory for Ram {
    fn read_phys(&mut self, addr: u32, buf: &mut [u8]) {
        buf.copy_from_slice(&self.0[addr as usize..addr as usize + buf.len()]);
    }

    fn write_phys(&mut self, addr: u32, buf: &[u8]) {
        self.0[addr as usize..addr as usize + buf.len()].copy_from_slice(buf);
    }
}

impl Ram {
    fn u32(&self, addr: u32) -> u32 {
        u32::from_le_bytes(self.0[addr as usize..addr as usize + 4].try_into().unwrap())
    }

    fn put32(&mut self, addr: u32, v: u32) {
        self.0[addr as usize..addr as usize + 4].copy_from_slice(&v.to_le_bytes());
    }
}

const LATENCY: usize = 1000;

#[derive(Default)]
struct Played {
    frames: Vec<[i16; 2]>,
    rate: u32,
    queued: usize,
}

#[derive(Clone, Default)]
struct Sink(Arc<Mutex<Played>>);

impl AudioOut for Sink {
    fn queued(&self) -> usize {
        self.0.lock().unwrap().queued
    }

    fn latency(&self, _rate: u32) -> usize {
        LATENCY
    }

    fn push(&mut self, rate: u32, frames: &[[i16; 2]]) {
        let mut s = self.0.lock().unwrap();
        s.queued += frames.len();
        s.frames.extend_from_slice(frames);
        s.rate = rate;
    }
}

impl Sink {
    fn drain(&self, frames: usize) {
        let mut s = self.0.lock().unwrap();
        s.queued = s.queued.saturating_sub(frames);
    }

    fn take(&self) -> Vec<[i16; 2]> {
        std::mem::take(&mut self.0.lock().unwrap().frames)
    }
}

const CORB: u32 = 0x1000;
const RIRB: u32 = 0x2000;
const BDL: u32 = 0x3000;
const POSBUF: u32 = 0x4000;
const BUFFERS: u32 = 0x1_0000;
const OUT0: usize = INPUT_STREAMS;
/// 48 kHz, 16-bit, stereo.
const FMT_48K_16_2: u16 = 0x0011;
const TAG: u32 = 1;

/// A controller out of reset with its rings running, its RAM, its output
/// and the host clock.
struct Rig {
    h: Hda,
    ram: Ram,
    sink: Sink,
    now: u64,
}

fn sd(i: usize, off: u32) -> u32 {
    reg::SD0 + i as u32 * reg::SD_LEN + off
}

impl Rig {
    fn new() -> Rig {
        let sink = Sink::default();
        sink.0.lock().unwrap().queued = LATENCY;
        let mut r = Rig { h: Hda::new(Box::new(sink.clone())), ram: Ram(vec![0; 0x10_0000]), sink, now: 1_000_000_000 };
        r.write(reg::GCTL, 4, GCTL_CRST);
        r.write(reg::CORBLBASE, 4, CORB);
        r.write(reg::RIRBLBASE, 4, RIRB);
        r.write(reg::RINTCNT, 2, 1);
        r.write(reg::CORBRP, 2, CORBRP_RST as u32);
        r.write(reg::CORBRP, 2, 0);
        r.write(reg::RIRBWP, 2, RIRBWP_RST as u32);
        r.write(reg::RIRBCTL, 1, (RIRBCTL_DMAEN | RIRBCTL_RINTCTL) as u32);
        r.write(reg::CORBCTL, 1, CORBCTL_RUN as u32);
        r
    }

    fn read(&mut self, off: u32, size: u8) -> u32 {
        self.h.mmio_read(off, size, self.now)
    }

    fn write(&mut self, off: u32, size: u8, v: u32) {
        self.h.mmio_write(off, size, v, &mut self.ram);
    }

    /// Queues `verbs` in the CORB at once and returns the RIRB entries they produced.
    fn send(&mut self, verbs: &[u32]) -> Vec<(u32, u32)> {
        let start = self.read(reg::RIRBWP, 2);
        let mut wp = self.read(reg::CORBWP, 2);
        for &v in verbs {
            wp = (wp + 1) % 256;
            self.ram.put32(CORB + 4 * wp, v);
        }
        self.write(reg::CORBWP, 2, wp);
        let end = self.read(reg::RIRBWP, 2);
        (1..=(end + 256 - start) % 256).map(|i| (start + i) % 256).map(|e| (self.ram.u32(RIRB + 8 * e), self.ram.u32(RIRB + 8 * e + 4))).collect()
    }

    fn ask(&mut self, nid: u32, verb: u32, payload: u32) -> u32 {
        let r = self.send(&[nid << 20 | verb << 8 | payload]);
        assert_eq!(r.len(), 1);
        self.write(reg::RIRBSTS, 1, RIRBSTS_RINTFL as u32);
        r[0].0
    }

    /// Sends a verb with a 4-bit ID and a 16-bit payload.
    fn ask16(&mut self, nid: u32, verb: u32, payload: u32) -> u32 {
        self.ask(nid, verb << 8 | payload >> 8, payload & 0xff)
    }

    fn param(&mut self, nid: u32, p: u8) -> u32 {
        self.ask(nid, verb::GET_PARAMETER, p as u32)
    }

    fn run(&mut self) {
        self.h.run(self.now, &mut self.ram);
    }

    /// Plays `frames` at 48 kHz from the output queue and runs the
    /// controller after that much host time.
    fn play(&mut self, frames: u64) {
        self.sink.drain(frames as usize);
        self.now += (frames * 1_000_000_000).div_ceil(48_000);
        self.run();
    }

    /// Fills buffer descriptor `n` with `bytes` of 16-bit samples of value
    /// n + 1 and the given flags.
    fn buffer(&mut self, n: u32, bytes: u32, flags: u32) {
        let addr = BUFFERS + n * 0x1_0000;
        self.ram.put32(BDL + 16 * n, addr);
        self.ram.put32(BDL + 16 * n + 4, 0);
        self.ram.put32(BDL + 16 * n + 8, bytes);
        self.ram.put32(BDL + 16 * n + 12, flags);
        for i in (0..bytes).step_by(2) {
            let at = (addr + i) as usize;
            self.ram.0[at..at + 2].copy_from_slice(&(n as i16 + 1).to_le_bytes());
        }
    }

    /// Programs stream `i` over the buffers set up so far and starts it.
    fn start(&mut self, i: usize, cbl: u32, lvi: u32, fmt: u16, ioce: bool) {
        self.write(sd(i, sd::BDPL), 4, BDL);
        self.write(sd(i, sd::CBL), 4, cbl);
        self.write(sd(i, sd::LVI), 2, lvi);
        self.write(sd(i, sd::FMT), 2, fmt as u32);
        let ioce = if ioce { ctl::IOCE } else { 0 };
        self.write(sd(i, sd::CTL), 4, TAG << ctl::STRM_SHIFT | ioce | ctl::RUN);
        self.run();
    }

    /// Points DAC 0x02 at stream `TAG`.
    fn bind_dac(&mut self) {
        self.ask(0x02, verb::SET_CONVERTER_STREAM, TAG << 4);
    }

    fn lpib(&mut self, i: usize) -> u32 {
        self.read(sd(i, sd::LPIB), 4)
    }

    fn sts(&mut self, i: usize) -> u8 {
        self.read(sd(i, sd::STS), 1) as u8
    }
}

#[test]
fn power_on_leaves_the_controller_in_reset_with_the_codec_present() {
    let mut h = Hda::new(Box::new(sound::NullOut));
    assert_eq!(h.mmio_read(reg::GCAP, 2, 0), 0x4401);
    assert_eq!(h.mmio_read(reg::VMAJ, 1, 0), 1);
    assert_eq!(h.mmio_read(reg::GCTL, 4, 0), 0);
    assert_eq!(h.mmio_read(reg::STATESTS, 2, 0), 1);
    assert!(!h.irq());
}

#[test]
fn clearing_crst_resets_the_registers_and_setting_it_reports_the_codec_again() {
    let mut r = Rig::new();
    r.write(reg::INTCTL, 4, INT_GIE | INT_CIE);
    r.write(reg::STATESTS, 2, 1);
    r.write(reg::GCTL, 4, 0);
    assert_eq!(r.read(reg::GCTL, 4), 0);
    assert_eq!(r.read(reg::INTCTL, 4), 0);
    assert_eq!(r.read(reg::CORBLBASE, 4), 0);
    assert_eq!(r.read(reg::STATESTS, 2), 0);
    r.write(reg::GCTL, 4, GCTL_CRST);
    assert_eq!(r.read(reg::GCTL, 4) & GCTL_CRST, GCTL_CRST);
    assert_eq!(r.read(reg::STATESTS, 2), 1);
}

#[test]
fn a_codec_state_change_interrupts_when_wake_is_enabled_until_cleared() {
    let mut r = Rig::new();
    r.write(reg::INTCTL, 4, INT_GIE | INT_CIE);
    assert!(!r.h.irq());
    r.write(reg::WAKEEN, 2, 1);
    assert!(r.h.irq());
    assert_eq!(r.read(reg::INTSTS, 4), INT_GIE | INT_CIE);
    r.write(reg::STATESTS, 2, 1);
    assert!(!r.h.irq());
}

#[test]
fn corb_verbs_are_answered_in_the_rirb_with_a_response_interrupt() {
    let mut r = Rig::new();
    r.write(reg::INTCTL, 4, INT_GIE | INT_CIE);
    let responses = r.send(&[verb::GET_PARAMETER << 8 | param::VENDOR_ID as u32, verb::GET_PARAMETER << 8 | param::NODE_COUNT as u32]);
    assert_eq!(responses, vec![(codec::VENDOR_ID, 0), (0x0001_0001, 0)]);
    assert_eq!(r.read(reg::CORBRP, 2), 2);
    assert_eq!(r.read(reg::RIRBSTS, 1) as u8 & RIRBSTS_RINTFL, RIRBSTS_RINTFL);
    assert!(r.h.irq());
    r.write(reg::RIRBSTS, 1, RIRBSTS_RINTFL as u32);
    assert!(!r.h.irq());
}

#[test]
fn verbs_to_an_absent_codec_get_no_response() {
    let mut r = Rig::new();
    assert!(r.send(&[1 << 28 | verb::GET_PARAMETER << 8]).is_empty());
    assert_eq!(r.read(reg::CORBRP, 2), 1);
}

#[test]
fn the_corb_read_pointer_reset_reads_back_until_released() {
    let mut r = Rig::new();
    r.send(&[verb::GET_PARAMETER << 8]);
    r.write(reg::CORBRP, 2, CORBRP_RST as u32);
    assert_eq!(r.read(reg::CORBRP, 2), CORBRP_RST as u32);
    r.write(reg::CORBRP, 2, 0);
    assert_eq!(r.read(reg::CORBRP, 2), 0);
}

#[test]
fn the_immediate_command_interface_answers_without_the_rings() {
    let mut r = Rig::new();
    r.write(reg::ICOI, 4, verb::GET_PARAMETER << 8 | param::VENDOR_ID as u32);
    r.write(reg::ICIS, 2, ICIS_ICB as u32);
    assert_eq!(r.read(reg::ICIS, 2) as u16 & (ICIS_ICB | ICIS_IRV), ICIS_IRV);
    assert_eq!(r.read(reg::IRII, 4), codec::VENDOR_ID);
    r.write(reg::ICIS, 2, ICIS_IRV as u32);
    assert_eq!(r.read(reg::ICIS, 2), 0);
}

#[test]
fn the_codec_enumerates_as_an_audio_function_group_with_the_mac_mini_widgets() {
    let mut r = Rig::new();
    let afg = codec::AFG as u32;
    assert_eq!(r.param(afg, param::FUNCTION_GROUP_TYPE) & 0xff, 1);
    assert_eq!(r.param(afg, param::NODE_COUNT), 0x0002_001a);
    assert_eq!(r.ask(afg, verb::GET_SUBSYSTEM_ID, 0), 0x106b_0800);
    assert_eq!(r.param(0x02, param::WIDGET_CAPS) >> 20 & 0xf, 0, "DAC");
    assert_eq!(r.param(0x06, param::WIDGET_CAPS) >> 20 & 0xf, 1, "ADC");
    assert_eq!(r.param(0x0c, param::WIDGET_CAPS) >> 20 & 0xf, 4, "pin");
    assert_eq!(r.ask(0x0c, verb::GET_CONFIG_DEFAULT, 0), 0x9017_e110, "internal speaker");
    assert_eq!(r.ask(0x0a, verb::GET_CONFIG_DEFAULT, 0), 0x0121_e21f, "headphones");
    assert_eq!(r.param(0x0a, param::PIN_CAPS), 0x173f);
}

#[test]
fn nodes_past_the_last_widget_answer_zero() {
    let mut r = Rig::new();
    assert_eq!(r.param(0x1c, param::WIDGET_CAPS), 0);
    assert_eq!(r.param(0x7f, param::WIDGET_CAPS), 0);
}

#[test]
fn connection_lists_come_four_entries_per_response() {
    let mut r = Rig::new();
    assert_eq!(r.param(0x12, param::CONNECTION_LIST_LENGTH), 7);
    assert_eq!(r.ask(0x12, verb::GET_CONNECTION_LIST, 0), 0x0b0f_150e);
    assert_eq!(r.ask(0x12, verb::GET_CONNECTION_LIST, 4), 0x000a_0d0c);
    assert_eq!(r.ask(0x0c, verb::GET_CONNECTION_LIST, 0), 0x03);
}

#[test]
fn widgets_without_their_own_amp_caps_report_the_function_groups() {
    let mut r = Rig::new();
    let afg = r.param(codec::AFG as u32, param::AMP_OUT_CAPS);
    assert_eq!(afg, 0x8002_7f7f);
    assert_eq!(r.param(0x02, param::AMP_OUT_CAPS), afg);
    assert_eq!(r.param(0x12, param::AMP_OUT_CAPS), 0x0027_0400);
}

#[test]
fn amp_gain_reads_back_per_side() {
    let mut r = Rig::new();
    r.ask16(0x02, verb::SET_AMP, 0xa000 | 0x40);
    r.ask16(0x02, verb::SET_AMP, 0x9000 | 0x90);
    assert_eq!(r.ask16(0x02, verb::GET_AMP, 0xa000), 0x40);
    assert_eq!(r.ask16(0x02, verb::GET_AMP, 0x8000), 0x90);
}

#[test]
fn converter_format_reads_back() {
    let mut r = Rig::new();
    r.ask16(0x02, verb::SET_FORMAT, 0x4011);
    assert_eq!(r.ask16(0x02, verb::GET_FORMAT, 0), 0x4011);
}

#[test]
fn a_stream_bound_to_a_dac_plays_its_buffers_into_the_host_output() {
    let mut r = Rig::new();
    r.bind_dac();
    r.buffer(0, 400, 0);
    r.buffer(1, 400, 0);
    r.start(OUT0, 800, 1, FMT_48K_16_2, false);
    r.play(200);
    let played = r.sink.take();
    assert_eq!(played.len(), 200);
    assert_eq!(&played[..100], &[[1, 1]; 100]);
    assert_eq!(&played[100..], &[[2, 2]; 100]);
    assert_eq!(r.sink.0.lock().unwrap().rate, 48_000);
}

#[test]
fn lpib_wraps_at_the_cyclic_buffer_length_and_the_list_at_lvi() {
    let mut r = Rig::new();
    r.bind_dac();
    r.buffer(0, 400, 0);
    r.buffer(1, 400, 0);
    r.start(OUT0, 800, 1, FMT_48K_16_2, false);
    r.play(150);
    assert_eq!(r.lpib(OUT0), 600);
    r.play(100);
    assert_eq!(r.lpib(OUT0), 200);
    let played = r.sink.take();
    assert_eq!(played[249], [1, 1], "back at the first buffer");
}

#[test]
fn a_completed_buffer_with_ioc_interrupts_through_its_stream_bit() {
    let mut r = Rig::new();
    r.write(reg::INTCTL, 4, INT_GIE | 1 << OUT0);
    r.bind_dac();
    r.buffer(0, 400, BD_IOC);
    r.buffer(1, 400, 0);
    r.start(OUT0, 800, 1, FMT_48K_16_2, true);
    r.play(50);
    assert!(!r.h.irq());
    r.play(50);
    assert_eq!(r.sts(OUT0) & sts::BCIS, sts::BCIS);
    assert_eq!(r.read(reg::INTSTS, 4), INT_GIE | 1 << OUT0);
    assert!(r.h.irq());
    r.write(sd(OUT0, sd::STS), 1, sts::BCIS as u32);
    assert!(!r.h.irq());
}

#[test]
fn ioc_without_ioce_sets_status_but_does_not_interrupt() {
    let mut r = Rig::new();
    r.write(reg::INTCTL, 4, INT_GIE | 0xff);
    r.bind_dac();
    r.buffer(0, 400, BD_IOC);
    r.start(OUT0, 400, 0, FMT_48K_16_2, false);
    r.play(100);
    assert_eq!(r.sts(OUT0) & sts::BCIS, sts::BCIS);
    assert!(!r.h.irq());
}

#[test]
fn a_byte_write_to_the_control_register_keeps_the_status() {
    let mut r = Rig::new();
    r.bind_dac();
    r.buffer(0, 400, BD_IOC);
    r.start(OUT0, 400, 0, FMT_48K_16_2, true);
    r.play(100);
    let ctl = r.read(sd(OUT0, sd::CTL), 1);
    r.write(sd(OUT0, sd::CTL), 1, ctl);
    assert_eq!(r.sts(OUT0) & sts::BCIS, sts::BCIS);
}

#[test]
fn stream_reset_reads_back_and_clears_the_position_and_status() {
    let mut r = Rig::new();
    r.bind_dac();
    r.buffer(0, 400, BD_IOC);
    r.start(OUT0, 400, 0, FMT_48K_16_2, true);
    r.play(150);
    r.write(sd(OUT0, sd::CTL), 4, ctl::SRST);
    assert_eq!(r.read(sd(OUT0, sd::CTL), 4) & 0xff_ffff, ctl::SRST);
    assert_eq!(r.sts(OUT0) & sts::BCIS, 0);
    assert_eq!(r.lpib(OUT0), 0);
    r.write(sd(OUT0, sd::CTL), 4, 0);
    assert_eq!(r.read(sd(OUT0, sd::CTL), 4) & ctl::SRST, 0);
}

#[test]
fn an_unbound_output_stream_advances_but_plays_nothing() {
    let mut r = Rig::new();
    r.buffer(0, 4000, 0);
    r.start(OUT0, 4000, 0, FMT_48K_16_2, false);
    r.play(480);
    assert!(r.sink.take().is_empty());
    assert_eq!(r.lpib(OUT0), 480 * 4);
}

#[test]
fn the_spdif_output_plays_pcm_but_not_compressed_audio() {
    for (digital, plays) in [(0x15, true), (0x35, false), (0x14, false)] {
        let mut r = Rig::new();
        r.ask(0x08, verb::SET_CONVERTER_STREAM, TAG << 4);
        r.ask(0x08, verb::SET_DIGITAL_1, digital);
        r.buffer(0, 400, 0);
        r.start(OUT0, 400, 0, FMT_48K_16_2, false);
        r.play(100);
        let played = r.sink.take();
        assert_eq!(!played.is_empty(), plays, "digital control {digital:#x}");
        if plays {
            assert_eq!(&played[..100], &[[1, 1]; 100]);
        }
    }
}

#[test]
fn a_muted_dac_plays_silence() {
    let mut r = Rig::new();
    r.bind_dac();
    r.ask16(0x02, verb::SET_AMP, 0xb000 | 0x80);
    r.buffer(0, 400, 0);
    r.start(OUT0, 400, 0, FMT_48K_16_2, false);
    r.play(100);
    assert_eq!(r.sink.take(), vec![[0, 0]; 100]);
}

#[test]
fn wide_samples_play_their_top_16_bits_and_mono_plays_on_both_sides() {
    let mut r = Rig::new();
    r.bind_dac();
    r.buffer(0, 400, 0);
    let addr = BUFFERS as usize;
    r.ram.0[addr..addr + 4].copy_from_slice(&0x1234_5678u32.to_le_bytes());
    r.start(OUT0, 400, 0, 0x0030, false);
    r.play(1);
    assert_eq!(r.sink.take()[0], [0x1234, 0x1234]);
}

#[test]
fn an_input_stream_fills_its_buffers_with_silence_in_real_time() {
    let mut r = Rig::new();
    r.buffer(0, 400, 0);
    r.start(0, 400, 0, FMT_48K_16_2, false);
    r.play(50);
    assert_eq!(r.lpib(0), 200);
    assert_eq!(&r.ram.0[BUFFERS as usize..BUFFERS as usize + 200], &[0; 200]);
    assert_eq!(r.ram.0[BUFFERS as usize + 200], 1);
}

#[test]
fn the_dma_position_buffer_follows_lpib() {
    let mut r = Rig::new();
    r.write(reg::DPLBASE, 4, POSBUF | DPLBASE_ENABLE);
    r.bind_dac();
    r.buffer(0, 4000, 0);
    r.start(OUT0, 4000, 0, FMT_48K_16_2, false);
    r.play(100);
    let lpib = r.lpib(OUT0);
    assert_ne!(lpib, 0);
    assert_eq!(r.ram.u32(POSBUF + 8 * OUT0 as u32), lpib);
}

#[test]
fn walclk_counts_at_24_mhz() {
    let mut r = Rig::new();
    let a = r.read(reg::WALCLK, 4);
    r.now += 1_000_000;
    assert_eq!(r.read(reg::WALCLK, 4).wrapping_sub(a), 24_000);
    assert_eq!(r.read(reg::ALIAS + reg::WALCLK, 4), r.read(reg::WALCLK, 4));
}

#[test]
fn stream_formats_decode_rate_size_and_channels() {
    assert_eq!(Format::decode(0x4011), Format { rate: 44_100, bytes: 2, channels: 2 });
    assert_eq!(Format::decode(0x0831), Format { rate: 96_000, bytes: 4, channels: 2 });
    assert_eq!(Format::decode(0x0500), Format { rate: 8_000, bytes: 1, channels: 1 });
}

#[test]
fn a_snapshot_restores_a_running_stream() {
    let mut r = Rig::new();
    r.bind_dac();
    r.buffer(0, 4000, 0);
    r.start(OUT0, 4000, 0, FMT_48K_16_2, false);
    r.play(100);
    let mut w = snapshot::Writer::new();
    w.put(&r.h);
    let mut h = Hda::new(Box::new(sound::NullOut));
    snapshot::Reader::new(&w.buf).get(&mut h).unwrap();
    assert_eq!(h.mmio_read(sd(OUT0, sd::LPIB), 4, 0), r.lpib(OUT0));
    assert_eq!(h.codec.output_gain(TAG as u8), r.h.codec.output_gain(TAG as u8));
}
