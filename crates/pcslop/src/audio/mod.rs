//! Host sound output for the guest's sound card and PC speaker: a ring of guest-rate frames
//! that a player drains in real time, so the guest's DMA follows the host's
//! audio clock instead of its own instruction count. A recording taps the
//! player, so it has a gap wherever the speaker would. The player adds the PC speaker.

mod coreaudio;
mod wav;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use sound::speaker::{Speaker, SpeakerPlayer, speaker};

/// How much audio to keep queued ahead of the speaker by default. It has
/// to cover the player's buffer and the sound card thread's wakeups.
pub const LATENCY_MS: u32 = 60;
const RING_FRAMES: usize = 1 << 14;

/// Single-producer, single-consumer queue of stereo frames at `rate` Hz.
pub struct Ring {
    buf: Box<[AtomicU32]>,
    head: AtomicUsize,
    tail: AtomicUsize,
    rate: AtomicU32,
    /// Frames the player wanted while the ring was empty, after it first had some.
    starved: AtomicU64,
    /// How many times the ring ran dry.
    dry_spells: AtomicU64,
    was_dry: AtomicBool,
}

impl Ring {
    fn new() -> Self {
        Ring {
            buf: (0..RING_FRAMES).map(|_| AtomicU32::new(0)).collect(),
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
            rate: AtomicU32::new(48000),
            starved: AtomicU64::new(0),
            dry_spells: AtomicU64::new(0),
            was_dry: AtomicBool::new(true),
        }
    }

    fn len(&self) -> usize {
        self.head.load(Ordering::Acquire).wrapping_sub(self.tail.load(Ordering::Acquire))
    }

    fn push(&self, frames: &[[i16; 2]]) {
        let head = self.head.load(Ordering::Relaxed);
        let n = frames.len().min(RING_FRAMES - self.len());
        for (i, f) in frames[..n].iter().enumerate() {
            let v = f[0] as u16 as u32 | (f[1] as u16 as u32) << 16;
            self.buf[head.wrapping_add(i) % RING_FRAMES].store(v, Ordering::Relaxed);
        }
        self.head.store(head.wrapping_add(n), Ordering::Release);
    }

    /// The next frame, or silence if the ring is empty.
    fn pop(&self) -> [i16; 2] {
        let tail = self.tail.load(Ordering::Relaxed);
        if tail == self.head.load(Ordering::Acquire) {
            if !self.was_dry.swap(true, Ordering::Relaxed) {
                self.dry_spells.fetch_add(1, Ordering::Relaxed);
            }
            if self.dry_spells.load(Ordering::Relaxed) > 0 {
                self.starved.fetch_add(1, Ordering::Relaxed);
            }
            return [0; 2];
        }
        let v = self.buf[tail % RING_FRAMES].load(Ordering::Relaxed);
        self.tail.store(tail.wrapping_add(1), Ordering::Release);
        self.was_dry.store(false, Ordering::Relaxed);
        [v as i16, (v >> 16) as i16]
    }

    fn describe(&self) -> String {
        format!(
            "host ring {} frames at {} Hz, ran dry {} times, {} frames of silence",
            self.len(),
            self.rate(),
            self.dry_spells.load(Ordering::Relaxed),
            self.starved.load(Ordering::Relaxed)
        )
    }

    fn latency(&self, rate: u32, ms: u32) -> usize {
        ((rate as u64 * ms as u64 / 1000) as usize).clamp(1, RING_FRAMES / 2)
    }

    pub fn rate(&self) -> u32 {
        self.rate.load(Ordering::Relaxed)
    }
}

/// Linear interpolation from one sample rate to another, fed one input frame at a time.
#[derive(Default)]
pub struct Resampler {
    pos: f64,
    prev: [f32; 2],
}

impl Resampler {
    /// Feeds one input frame; `step` is input frames per output frame.
    /// Calls `out` for each output frame that falls before this input frame.
    pub fn feed(&mut self, step: f64, frame: [f32; 2], mut out: impl FnMut([f32; 2])) {
        while self.pos < 1.0 {
            let t = self.pos as f32;
            out([0, 1].map(|c| self.prev[c] + (frame[c] - self.prev[c]) * t));
            self.pos += step;
        }
        self.pos -= 1.0;
        self.prev = frame;
    }
}

/// A ring as it is heard at the player's rate.
struct Stream {
    ring: Arc<Ring>,
    pos: f64,
    prev: [f32; 2],
    cur: [f32; 2],
}

impl Stream {
    fn new(ring: Arc<Ring>) -> Stream {
        Stream { ring, pos: 1.0, prev: [0.0; 2], cur: [0.0; 2] }
    }

    /// The next frame at `rate` Hz, from -1 to 1.
    fn next(&mut self, rate: f64) -> [f32; 2] {
        while self.pos >= 1.0 {
            self.prev = self.cur;
            self.cur = self.ring.pop().map(|s| s as f32 / 32768.0);
            self.pos -= 1.0;
        }
        let t = self.pos as f32;
        self.pos += self.ring.rate() as f64 / rate;
        [0, 1].map(|c| self.prev[c] + (self.cur[c] - self.prev[c]) * t)
    }
}

enum Player {
    CoreAudio {
        _output: coreaudio::Output,
        _recorder: Arc<AtomicBool>,
    },
    /// Drains the ring by the wall clock, for when nothing should be heard.
    Clock(Arc<AtomicBool>),
    Idle,
}

impl Drop for Player {
    fn drop(&mut self) {
        if let Player::Clock(stop) | Player::CoreAudio { _recorder: stop, .. } = self {
            stop.store(true, Ordering::Relaxed);
        }
    }
}

pub struct HostAudio {
    ring: Arc<Ring>,
    /// More sound cards, mixed with the one that plays into `ring`.
    others: Vec<Arc<Ring>>,
    player: Player,
    speaker: Option<SpeakerPlayer>,
    play: bool,
    wav: Option<wav::Writer>,
    latency_ms: u32,
}

impl HostAudio {
    /// Output for the guest's sound card, `latency_ms` ahead of the speaker.
    /// With `play` false nothing is heard, but playback still runs at
    /// real-time speed. `wav` records what the speaker gets.
    pub fn new(play: bool, wav: Option<&Path>, latency_ms: u32) -> std::io::Result<Self> {
        let wav = wav.map(wav::Writer::create).transpose()?;
        Ok(HostAudio { ring: Arc::new(Ring::new()), others: Vec::new(), player: Player::Idle, speaker: None, play, wav, latency_ms })
    }

    /// Adds a PC speaker and starts playing, so that a beep during the boot is not cut short.
    pub fn start_with_speaker(&mut self) -> Speaker {
        let (speaker, player) = speaker(self.latency_ms);
        self.speaker = Some(player);
        self.start();
        speaker
    }

    /// Output for another sound card, heard together with this one. Call
    /// it before the player starts, and [`HostAudio::start`] if nothing else does.
    pub fn add_input(&mut self) -> Box<dyn ac97::AudioOut> {
        let ring = Arc::new(Ring::new());
        self.others.push(ring.clone());
        Box::new(Input { ring, latency_ms: self.latency_ms })
    }

    pub fn start(&mut self) {
        if !matches!(self.player, Player::Idle) {
            return;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let tap = self.wav.take().map(|w| {
            let tap = Arc::new(Ring::new());
            let (t, done) = (tap.clone(), stop.clone());
            std::thread::spawn(move || record(&t, w, &done));
            tap
        });
        let mut speaker = self.speaker.take();
        if self.play {
            let rings = [&self.ring].into_iter().chain(&self.others).cloned().collect();
            match coreaudio::Output::start(rings, tap.clone(), &mut speaker) {
                Ok(o) => {
                    eprintln!("audio: playing on the default output device at {} Hz", o.device_rate());
                    self.player = Player::CoreAudio { _output: o, _recorder: stop };
                    return;
                }
                Err(e) => eprintln!("audio: cannot open the default output device ({e}); playing silently"),
            }
        }
        let (ring, others, done) = (self.ring.clone(), self.others.iter().cloned().map(Stream::new).collect(), stop.clone());
        std::thread::spawn(move || drain_by_clock(&ring, others, speaker, tap.as_deref(), &done));
        self.player = Player::Clock(stop);
    }

    /// The ring's fill level and how often the player found it empty.
    pub fn describe(&self) -> String {
        self.ring.describe()
    }
}

fn drain_by_clock(ring: &Ring, mut others: Vec<Stream>, mut speaker: Option<SpeakerPlayer>, tap: Option<&Ring>, stop: &AtomicBool) {
    let start = Instant::now();
    let mut drained = 0u64;
    let mut rate = ring.rate();
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(5));
        if ring.rate() != rate {
            rate = ring.rate();
            drained = start.elapsed().as_nanos() as u64 * rate as u64 / 1_000_000_000;
        }
        let due = start.elapsed().as_nanos() as u64 * rate as u64 / 1_000_000_000;
        if let Some(s) = &mut speaker {
            s.begin(rate as f64);
        }
        while drained < due {
            let mut f = ring.pop();
            for o in &mut others {
                let add = o.next(rate as f64);
                f = [0, 1].map(|c| f[c].saturating_add((add[c] * 32767.0) as i16));
            }
            if let Some(s) = &mut speaker {
                let add = (s.sample() * 32767.0) as i16;
                f = f.map(|v| v.saturating_add(add));
            }
            if let Some(t) = tap {
                t.rate.store(rate, Ordering::Relaxed);
                t.push(&[f]);
            }
            drained += 1;
        }
    }
}

/// Writes what the player played to `wav` until `stop`.
fn record(tap: &Ring, mut wav: wav::Writer, stop: &AtomicBool) {
    let mut frames = Vec::new();
    loop {
        let done = stop.load(Ordering::Relaxed);
        frames.clear();
        while tap.len() > 0 {
            frames.push(tap.pop());
        }
        if !frames.is_empty()
            && let Err(e) = wav.write(tap.rate(), &frames)
        {
            eprintln!("audio: cannot write the recording: {e}");
            return;
        }
        if done {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

struct Input {
    ring: Arc<Ring>,
    latency_ms: u32,
}

impl ac97::AudioOut for Input {
    fn queued(&self) -> usize {
        self.ring.len()
    }

    fn latency(&self, rate: u32) -> usize {
        self.ring.latency(rate, self.latency_ms)
    }

    fn push(&mut self, rate: u32, frames: &[[i16; 2]]) {
        self.ring.rate.store(rate, Ordering::Relaxed);
        self.ring.push(frames);
    }

    fn describe(&self) -> String {
        self.ring.describe()
    }
}

impl ac97::AudioOut for HostAudio {
    fn queued(&self) -> usize {
        self.ring.len()
    }

    fn latency(&self, rate: u32) -> usize {
        self.ring.latency(rate, self.latency_ms)
    }

    fn push(&mut self, rate: u32, frames: &[[i16; 2]]) {
        if let Player::Idle = self.player {
            self.start();
        }
        self.ring.rate.store(rate, Ordering::Relaxed);
        self.ring.push(frames);
    }

    fn describe(&self) -> String {
        HostAudio::describe(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_returns_frames_in_order_and_then_runs_dry() {
        let r = Ring::new();
        r.push(&[[16384, -16384], [0, 32767]]);
        assert_eq!(r.pop(), [16384, -16384]);
        assert_eq!(r.pop(), [0, 32767]);
        assert_eq!(r.pop(), [0, 0]);
    }

    #[test]
    fn ring_counts_the_frames_it_was_empty_for_after_it_first_had_some() {
        let r = Ring::new();
        r.pop();
        assert_eq!(r.starved.load(Ordering::Relaxed), 0, "empty before playback starts");
        r.push(&[[1, 1]]);
        r.pop();
        r.pop();
        r.pop();
        r.push(&[[1, 1]]);
        r.pop();
        r.pop();
        assert_eq!(r.starved.load(Ordering::Relaxed), 3);
        assert_eq!(r.dry_spells.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn a_second_card_is_heard_with_the_first_at_its_own_rate() {
        let (first, second) = (Ring::new(), Arc::new(Ring::new()));
        let (tap, stop) = (Ring::new(), AtomicBool::new(false));
        first.push(&[[1000, 0]; 4000]);
        second.rate.store(24000, Ordering::Relaxed);
        second.push(&[[0, 2000]; 2000]);
        std::thread::scope(|s| {
            s.spawn(|| drain_by_clock(&first, vec![Stream::new(second.clone())], None, Some(&tap), &stop));
            std::thread::sleep(Duration::from_millis(40));
            stop.store(true, Ordering::Relaxed);
        });
        let heard: Vec<_> = (0..tap.len()).map(|_| tap.pop()).take(3000).skip(4).collect();
        assert!(heard.len() > 500);
        assert!(heard.iter().all(|f| f[0] == 1000 && (1998..=2000).contains(&f[1])), "{heard:?}");
        assert!((first.len() as i64 - 2 * second.len() as i64).abs() < 8);
    }

    #[test]
    fn ring_drops_frames_that_do_not_fit() {
        let r = Ring::new();
        r.push(&vec![[1, 1]; RING_FRAMES + 10]);
        assert_eq!(r.len(), RING_FRAMES);
    }

    #[test]
    fn resampler_doubles_the_frames_when_upsampling_by_two() {
        let mut r = Resampler::default();
        let mut out = Vec::new();
        for x in [1.0, 1.0, 1.0] {
            r.feed(0.5, [x, -x], |f| out.push(f));
        }
        assert_eq!(out.len(), 6);
        assert_eq!(out[3], [1.0, -1.0]);
    }

    #[test]
    fn resampler_keeps_the_frame_count_ratio_for_44100_to_48000() {
        let mut r = Resampler::default();
        let mut n = 0;
        for _ in 0..44100 {
            r.feed(44100.0 / 48000.0, [0.0; 2], |_| n += 1);
        }
        assert!((47999..=48001).contains(&n), "{n}");
    }
}
