//! Turns SIGTERM and Ctrl+C into a proper stop, so that devices finish their work.

use std::ffi::c_void;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::Duration;

const SIGINT: i32 = 2;
const SIGTERM: i32 = 15;
const SIG_DFL: usize = 0;
const SIG_IGN: usize = 1;
/// A machine that hangs does not stop by itself.
const PATIENCE: Duration = Duration::from_secs(5);

unsafe extern "C" {
    fn signal(number: i32, handler: usize) -> usize;
    fn write(fd: i32, data: *const c_void, len: usize) -> isize;
}

static WAKE: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_signal(number: i32) {
    let byte = number as u8;
    // SAFETY: write is allowed in a signal handler, and the byte outlives the call.
    unsafe { write(WAKE.load(Ordering::Relaxed), (&raw const byte).cast(), 1) };
}

/// Calls `stop` at the first signal. A second one ends the process at once.
pub fn watch(stop: impl FnOnce() + Send + 'static) {
    let Ok((ours, mut theirs)) = UnixStream::pair() else { return };
    WAKE.store(ours.as_raw_fd(), Ordering::Relaxed);
    let set = |handler: usize| {
        for number in [SIGINT, SIGTERM] {
            // SAFETY: the handlers are the constants or `on_signal`, which has the right type.
            unsafe {
                // Shells start background programs with Ctrl+C ignored.
                if signal(number, handler) == SIG_IGN {
                    signal(number, SIG_IGN);
                }
            }
        }
    };
    set(on_signal as extern "C" fn(i32) as usize);
    std::thread::spawn(move || {
        let _ours = ours;
        let mut number = [0];
        if theirs.read_exact(&mut number).is_ok() {
            eprintln!("stopping because of signal {}", number[0]);
            set(SIG_DFL);
            stop();
            std::thread::sleep(PATIENCE);
            eprintln!("the machine does not stop; giving up");
            std::process::exit(1);
        }
    });
}
