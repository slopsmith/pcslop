//! Threads that share the rows of a batch of drawing.

use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};

type Part = dyn Fn(usize) + Sync + 'static;

#[derive(Clone, Copy)]
struct Job(*const Part, usize);

// SAFETY: `Pool::run` keeps what it points to alive until no thread uses it.
unsafe impl Send for Job {}

#[derive(Default)]
struct State {
    job: Option<Job>,
    number: u64,
    busy: usize,
    stop: bool,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    wake: Condvar,
    done: Condvar,
    next: AtomicUsize,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn work(&self, f: &(dyn Fn(usize) + Sync), parts: usize) {
        loop {
            let i = self.next.fetch_add(1, Relaxed);
            if i >= parts {
                return;
            }
            f(i);
        }
    }

    fn help(&self) {
        crate::device::interactive_qos();
        let mut seen = 0;
        let mut st = self.lock();
        while !st.stop {
            let Some(Job(f, parts)) = st.job.filter(|_| st.number != seen) else {
                st = self.wake.wait(st).unwrap_or_else(PoisonError::into_inner);
                continue;
            };
            seen = st.number;
            st.busy += 1;
            drop(st);
            // SAFETY: `run` does not return while `busy` counts this thread.
            self.work(unsafe { &*f }, parts);
            st = self.lock();
            st.busy -= 1;
            if st.busy == 0 {
                self.done.notify_one();
            }
        }
    }
}

pub struct Pool {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}

impl Default for Pool {
    fn default() -> Self {
        let shared = Arc::new(Shared::default());
        let helpers = thread::available_parallelism().map_or(1, |n| n.get()).clamp(1, 6) - 1;
        let threads = (0..helpers)
            .filter_map(|n| {
                let shared = shared.clone();
                thread::Builder::new().name(format!("voodoo raster {n}")).spawn(move || shared.help()).ok()
            })
            .collect();
        Pool { shared, threads }
    }
}

impl Pool {
    /// Calls `f` once for each number below `parts`, on several threads, and
    /// returns when all calls have.
    pub fn run(&self, parts: usize, f: &(dyn Fn(usize) + Sync)) {
        // SAFETY: only the lifetime changes; see `Job`.
        let erased: *const Part = unsafe { std::mem::transmute::<&(dyn Fn(usize) + Sync), &'static Part>(f) };
        {
            let mut st = self.shared.lock();
            self.shared.next.store(0, Relaxed);
            st.job = Some(Job(erased, parts));
            st.number += 1;
        }
        self.shared.wake.notify_all();
        self.shared.work(f, parts);
        let mut st = self.shared.lock();
        st.job = None;
        while st.busy > 0 {
            st = self.shared.done.wait(st).unwrap_or_else(PoisonError::into_inner);
        }
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.shared.lock().stop = true;
        self.shared.wake.notify_all();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_part_runs_once_in_each_batch() {
        let pool = Pool::default();
        for parts in [1, 7, 100] {
            let hits: Vec<_> = (0..parts).map(|_| AtomicUsize::new(0)).collect();
            pool.run(parts, &|i| {
                hits[i].fetch_add(1, Relaxed);
            });
            assert!(hits.iter().all(|h| h.load(Relaxed) == 1));
        }
    }
}
