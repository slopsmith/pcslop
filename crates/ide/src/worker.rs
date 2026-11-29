//! A thread that runs the drives' backend I/O, so the emulation thread does
//! not wait for the host disk during a bus master transfer or a cache flush.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

use crate::backend::SharedBlocks;

pub enum Op {
    /// Fills the job's buffer from this byte offset.
    Read(u64),
    /// Writes the job's buffer at this byte offset.
    Write(u64),
    Flush,
}

pub struct Job {
    pub io: Arc<dyn SharedBlocks>,
    pub op: Op,
    pub buf: Vec<u8>,
}

pub struct Done {
    pub buf: Vec<u8>,
    pub res: io::Result<()>,
}

impl Job {
    fn run(mut self) -> Done {
        let res = match self.op {
            Op::Read(off) => self.io.read_at(off, &mut self.buf),
            Op::Write(off) => self.io.write_at(off, &self.buf),
            Op::Flush => self.io.flush(),
        };
        Done { buf: self.buf, res }
    }
}

#[derive(Default)]
struct State {
    jobs: [Option<Job>; 2],
    done: [Option<Done>; 2],
    quit: bool,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    cv: Condvar,
    ready: [AtomicBool; 2],
}

pub struct Worker {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    /// `wake` runs after each job finishes, from the worker thread.
    pub fn spawn(wake: Box<dyn Fn() + Send + Sync>) -> Worker {
        let shared = Arc::new(Shared::default());
        let s = shared.clone();
        let thread = std::thread::Builder::new()
            .name("ide".into())
            .spawn(move || {
                let mut st = s.state.lock().unwrap();
                loop {
                    if let Some(i) = st.jobs.iter().position(Option::is_some) {
                        let job = st.jobs[i].take().unwrap();
                        drop(st);
                        let done = job.run();
                        st = s.state.lock().unwrap();
                        st.done[i] = Some(done);
                        s.ready[i].store(true, Ordering::Release);
                        s.cv.notify_all();
                        drop(st);
                        wake();
                        st = s.state.lock().unwrap();
                    } else if st.quit {
                        return;
                    } else {
                        st = s.cv.wait(st).unwrap();
                    }
                }
            })
            .expect("cannot start the IDE thread");
        Worker { shared, thread: Some(thread) }
    }

    pub fn link(&self, channel: usize) -> Link {
        Link { shared: self.shared.clone(), ch: channel }
    }
}

/// Finishes the job in progress before the thread exits.
impl Drop for Worker {
    fn drop(&mut self) {
        self.shared.state.lock().unwrap().quit = true;
        self.shared.cv.notify_all();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// One channel's queue on the worker: at most one job at a time.
pub struct Link {
    shared: Arc<Shared>,
    ch: usize,
}

impl Link {
    pub fn submit(&self, job: Job) {
        let mut st = self.shared.state.lock().unwrap();
        debug_assert!(st.jobs[self.ch].is_none() && st.done[self.ch].is_none());
        st.jobs[self.ch] = Some(job);
        self.shared.cv.notify_all();
    }

    /// The submitted job's result if it has finished.
    pub fn try_take(&self) -> Option<Done> {
        if !self.shared.ready[self.ch].load(Ordering::Acquire) {
            return None;
        }
        self.take_locked(&mut self.shared.state.lock().unwrap())
    }

    /// Waits for the submitted job to finish.
    pub fn wait(&self) -> Done {
        let mut st = self.shared.state.lock().unwrap();
        loop {
            if let Some(d) = self.take_locked(&mut st) {
                return d;
            }
            st = self.shared.cv.wait(st).unwrap();
        }
    }

    fn take_locked(&self, st: &mut State) -> Option<Done> {
        let d = st.done[self.ch].take()?;
        self.shared.ready[self.ch].store(false, Ordering::Relaxed);
        Some(d)
    }
}
