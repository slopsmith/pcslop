//! The command FIFO's address range as plain memory, so that a guest can
//! fill the FIFO without leaving its VM.
//!
//! Each word holds [`EMPTY`] until the guest writes it. The drawing thread
//! looks at the one word that comes next and puts `EMPTY` back once it has
//! taken it.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering::*, fence};
use std::time::{Duration, Instant};

use crate::cmdfifo::WINDOW_WORDS;
use crate::engine::Engine;

/// No packet header, and as a float a NaN that no compiler emits.
const EMPTY: u32 = 0xffb5_e94f;
/// Words taken at a time.
const BATCH: usize = 256;
/// How long a word may look unwritten before it counts as one whose value is `EMPTY`.
const PATIENCE: Duration = Duration::from_millis(1);

/// Apple's page size, which the hypervisor maps memory by.
#[repr(C, align(16384))]
struct Words([AtomicU32; WINDOW_WORDS]);

pub(crate) struct Window {
    words: Box<Words>,
    /// Whether the guest's writes arrive through this memory at all.
    on: AtomicBool,
    /// The word that comes next.
    next: AtomicUsize,
    /// Counts changes of `next`, and is odd during one.
    version: AtomicUsize,
    /// The version whose words are all executed and drawn.
    done: AtomicUsize,
}

/// How long the drawing thread has waited for the same word.
#[derive(Default)]
pub(crate) struct Stall(Option<(usize, Instant)>);

impl Window {
    pub fn new() -> Window {
        // Too large to build on the stack first.
        let words = unsafe { Box::<Words>::new_zeroed().assume_init() };
        let w = Window { words, on: AtomicBool::new(false), next: AtomicUsize::new(0), version: AtomicUsize::new(0), done: AtomicUsize::new(0) };
        w.clear();
        w
    }

    fn clear(&self) {
        self.words.0.iter().for_each(|w| w.store(EMPTY, Relaxed));
    }

    /// Forgets unread words, and uses the window from now on or not.
    pub fn restart(&self, on: bool) {
        self.clear();
        self.on.store(on, SeqCst);
    }

    pub fn is_on(&self) -> bool {
        self.on.load(Acquire)
    }

    /// The memory for the guest to write to.
    pub fn memory(&self) -> Option<(*mut u8, usize)> {
        self.is_on().then_some((self.words.0.as_ptr() as *mut u8, size_of::<Words>()))
    }

    pub fn write(&self, at: usize, v: u32) {
        self.words.0[at % WINDOW_WORDS].store(v, SeqCst);
    }

    /// Whether the drawing thread has taken every word, and with `drawn`
    /// also finished with them.
    pub fn drained(&self, drawn: bool) -> bool {
        if !self.is_on() {
            return true;
        }
        let version = self.version.load(SeqCst);
        version.is_multiple_of(2)
            && self.words.0[self.next.load(Acquire)].load(SeqCst) == EMPTY
            && (!drawn || self.done.load(Acquire) == version)
            && self.version.load(SeqCst) == version
    }

    /// Feeds new words to the engine and returns how many there were. When
    /// `overtaken` says that something else came in meanwhile, which the
    /// guest wrote before these words, they stay for the next time.
    pub fn take(&self, e: &mut Engine, stall: &mut Stall, hurry: bool, overtaken: impl Fn() -> bool) -> usize {
        if !self.is_on() {
            return 0;
        }
        let at = e.fifo.next_word();
        let words = &self.words.0[at..];
        let mut batch = [0; BATCH];
        let mut n = 0;
        for (to, word) in batch.iter_mut().zip(words) {
            *to = word.load(Acquire);
            if *to == EMPTY {
                break;
            }
            n += 1;
        }
        if n == 0 && self.value_is_empty(e, stall, at, hurry) {
            n = 1;
        }
        if n == 0 || overtaken() {
            return 0;
        }
        *stall = Stall::default();
        self.version.fetch_add(1, SeqCst);
        let used = e.fifo_append(&batch[..n]);
        words[..used].iter().for_each(|w| w.store(EMPTY, Relaxed));
        fence(SeqCst);
        self.next.store(e.fifo.next_word(), Release);
        self.version.fetch_add(1, SeqCst);
        used
    }

    /// Whether the guest really wrote the value `EMPTY` at `at`: it went on
    /// after that word, or waits for a packet that lacks it.
    fn value_is_empty(&self, e: &Engine, stall: &mut Stall, at: usize, hurry: bool) -> bool {
        let went_on = self.words.0[at..].iter().take(16).any(|w| w.load(Relaxed) != EMPTY);
        if !went_on && !(hurry && e.fifo.cut_short()) {
            *stall = Stall::default();
            return false;
        }
        match stall.0 {
            Some((word, since)) if word == at => since.elapsed() >= PATIENCE,
            _ => {
                stall.0 = Some((at, Instant::now()));
                false
            }
        }
    }

    /// Follows a position that changed otherwise than by [`Window::take`].
    pub fn follow(&self, e: &Engine) {
        if self.next.load(Relaxed) != e.fifo.next_word() {
            self.version.fetch_add(1, SeqCst);
            self.next.store(e.fifo.next_word(), Release);
            self.version.fetch_add(1, SeqCst);
        }
    }

    pub fn finish(&self) {
        self.done.store(self.version.load(SeqCst), Release);
    }

    pub fn finished(&self) -> bool {
        self.done.load(Relaxed) == self.version.load(Relaxed)
    }
}
