//! The APU and the AC'97 controller behind it, in step with each other: the
//! APU writes its output into a ring in guest memory, from which the
//! controller plays, so neither may run ahead of the other.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::{Apu, FRAME, Progress};
use ac97::{Ac97, NVIDIA_NABM_LEN};
use snapshot::Snap;
use sound::{AudioOut, Clocked, DmaMemory};

/// The two PCI functions.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Part {
    Apu,
    Ac97,
}

/// Levels of the two functions' interrupt lines as of the last access.
pub type Lines = Arc<[AtomicBool; 2]>;

const RATE: u32 = 48_000;
/// Frames that a run makes up for at most, 50 ms.
const MOST_OWED: u64 = 2400;

/// Where the codec's registers and the bus masters' are in the AC'97 controller's BAR.
const MIXER_LEN: u32 = 0x100;
const MASTERS: std::ops::Range<u32> = MIXER_LEN..MIXER_LEN + NVIDIA_NABM_LEN as u32;

#[derive(Snap)]
pub struct Card {
    pub apu: Apu,
    pub ac97: Ac97,
    /// Frames that the APU has made and the AC'97 controller has not played.
    ahead: u32,
    #[snap(skip)]
    masters: [bool; 2],
    #[snap(skip)]
    clock: Clocked,
    #[snap(skip)]
    lines: Lines,
}

impl Default for Card {
    fn default() -> Self {
        Card::new(Box::new(sound::NullOut))
    }
}

impl Card {
    /// The Xbox's sound, which plays into `out`.
    pub fn new(out: Box<dyn AudioOut>) -> Card {
        Card {
            apu: Apu::new(),
            ac97: Ac97::xbox(out),
            ahead: 0,
            masters: [false; 2],
            clock: Clocked::default(),
            lines: Lines::default(),
        }
    }

    pub fn lines(&self) -> Lines {
        self.lines.clone()
    }

    /// Lets one of the functions master the bus, or stops it.
    pub fn set_master(&mut self, part: Part, on: bool) {
        self.masters[part as usize] = on;
    }

    pub fn reset(&mut self, part: Part) {
        match part {
            Part::Apu => self.apu = Apu::new(),
            Part::Ac97 => self.ac97.reset(),
        }
        self.ahead = 0;
        self.resync();
    }

    /// Starts over with the time, as after a restore.
    pub fn resync(&mut self) {
        self.ac97.resync();
        self.clock.restart();
    }

    pub fn describe(&self) -> String {
        format!("apu: {} | {}", self.apu.describe(), self.ac97.describe())
    }

    /// Reads the AC'97 controller's memory BAR.
    pub fn ac97_read(&mut self, offset: u32, size: u8) -> u32 {
        match offset {
            0..MIXER_LEN => self.ac97.nam_read(offset as u16, size),
            _ if MASTERS.contains(&offset) => self.ac97.nabm_read((offset - MIXER_LEN) as u16, size),
            _ => 0,
        }
    }

    pub fn ac97_write(&mut self, offset: u32, size: u8, value: u32, mem: &mut dyn DmaMemory) {
        match offset {
            0..MIXER_LEN => self.ac97.nam_write(offset as u16, size, value),
            _ if MASTERS.contains(&offset) => {
                let played = self.ac97.playing();
                self.ac97.nabm_write((offset - MIXER_LEN) as u16, size, value, mem);
                if !played && self.ac97.playing() {
                    self.ahead = 0;
                }
            }
            _ => {}
        }
    }

    /// Frames of 48 kHz that are due: what the host output needs while it
    /// plays, and otherwise what the clock says.
    fn due(&mut self, now_ns: u64) -> u32 {
        if self.masters[Part::Ac97 as usize] && self.ac97.playing() {
            self.clock.restart();
            self.ac97.output_due(now_ns)
        } else {
            self.clock.due(now_ns, RATE).min(MOST_OWED) as u32
        }
    }
}

impl sound::Card for Card {
    fn run(&mut self, now_ns: u64, mem: &mut dyn DmaMemory) {
        let [apu, ac97] = self.masters;
        let mut due = self.due(now_ns);
        while due > 0 {
            if self.ahead == 0 {
                if apu && self.apu.frame(mem) == Progress::Waiting {
                    break;
                }
                self.ahead = FRAME as u32;
            }
            let frames = due.min(self.ahead);
            if ac97 {
                self.ac97.play(frames, mem);
            }
            self.ahead -= frames;
            due -= frames;
        }
        if ac97 {
            self.ac97.run_unheard(now_ns, mem);
        }
    }

    fn irq(&self) -> bool {
        let lines = [self.apu.irq(), self.ac97.irq()];
        for (line, level) in self.lines.iter().zip(lines) {
            line.store(level, Ordering::Release);
        }
        lines.contains(&true)
    }
}
