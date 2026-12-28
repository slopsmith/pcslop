//! The guest's CPUs. CPU 0 runs in the emulation loop and each of the others
//! on a thread of its own. A CPU has the board to itself except while it runs
//! translated code. See docs/architecture.md, "Several CPUs".

use std::cell::UnsafeCell;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering, fence};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread::{JoinHandle, Thread};
use std::time::{Duration, Instant};

use jit::{Jit, RunExit, SharedVm};
use pc::Board;
use x86::bus::{ApicImage, Bus, LegacyMemory};
use x86::cpu::{Cpu, flags};
use x86::interp::{Exit, step};

/// How long a CPU that waits for others sleeps at most.
const IDLE: Duration = Duration::from_millis(100);

/// Instructions the interpreter runs before it looks whether another CPU
/// waits for the board: a wait of about a microsecond, as long as a port access.
pub const STEPS_TO_SHARE: u32 = 32;

/// How often a CPU waits for a device before it goes on holding the board:
/// another CPU can give the device more work each time.
const DEVICE_WAITS: u32 = 4;

/// How long a CPU waits for one that it started at most.
const START_LIMIT: Duration = Duration::from_millis(20);

/// Leaves the core to others for a few microseconds. A yield would take the
/// thread's priority away for 10 ms on macOS, and let any busy program go first.
fn nap() {
    std::thread::sleep(Duration::from_micros(5));
}

/// A lock that serves CPUs in the order they came, so that one which keeps
/// taking it cannot starve the rest.
struct BoardLock {
    next: AtomicU32,
    serving: AtomicU32,
    board: UnsafeCell<Board>,
}

impl BoardLock {
    fn acquire(&self) {
        let ticket = self.next.fetch_add(1, Ordering::Relaxed);
        let mut spins = 0u32;
        while self.serving.load(Ordering::Acquire) != ticket {
            spins += 1;
            if spins < 2000 { std::hint::spin_loop() } else { nap() }
        }
    }

    fn release(&self) {
        self.serving.fetch_add(1, Ordering::Release);
    }

    fn wanted(&self) -> bool {
        self.next.load(Ordering::Relaxed) != self.serving.load(Ordering::Relaxed).wrapping_add(1)
    }
}

/// A CPU other than the first.
#[derive(Clone)]
pub struct Another {
    pub cpu: Cpu,
    /// It does nothing until another CPU sends it a STARTUP message.
    pub waiting: bool,
}

#[derive(Default)]
struct Slot {
    /// Held while the CPU runs, and taken before the board.
    state: OnceLock<Mutex<Another>>,
    thread: OnceLock<Thread>,
    /// The guest's memory and page tables changed under the JIT.
    forget: AtomicBool,
    instructions: AtomicU64,
}

struct Shared {
    /// Dropped before the board, whose RAM it maps.
    vm: Option<Arc<SharedVm>>,
    lock: BoardLock,
    slots: Vec<Slot>,
    hold: AtomicBool,
    quit: AtomicBool,
    failed: AtomicBool,
}

// SAFETY: the board is only reached through `BoardLock`.
unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

/// The board as one CPU sees it.
pub struct CpuBus {
    shared: Arc<Shared>,
    n: usize,
    smp: bool,
    /// This CPU changed a device, which the first CPU keeps going.
    touched: bool,
    /// Has the display card's thread leave the card to this CPU's access.
    turn: Option<pc::CardTurn>,
}

impl Deref for CpuBus {
    type Target = Board;

    #[inline]
    fn deref(&self) -> &Board {
        // SAFETY: this CPU holds the lock except between `release` and
        // `acquire`, where it only runs the VM or sleeps.
        unsafe { &*self.shared.lock.board.get() }
    }
}

impl DerefMut for CpuBus {
    #[inline]
    fn deref_mut(&mut self) -> &mut Board {
        // SAFETY: as in `deref`.
        unsafe { &mut *self.shared.lock.board.get() }
    }
}

fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl CpuBus {
    fn new(shared: Arc<Shared>, n: usize) -> CpuBus {
        let smp = shared.slots.len() > 1;
        CpuBus { shared, n, smp, touched: false, turn: None }
    }

    fn wake(&self, cpus: u32) {
        for (n, slot) in self.shared.slots.iter().enumerate().filter(|(n, _)| cpus >> n & 1 != 0) {
            if let Some(vm) = &self.shared.vm {
                vm.interrupt(n);
            }
            if let Some(t) = slot.thread.get() {
                t.unpark();
            }
        }
    }

    /// Sleeps for up to `t`, or until the CPU's thread is unparked.
    pub fn sleep(&mut self, t: Duration) {
        self.release();
        std::thread::park_timeout(t);
        self.acquire();
    }

    /// Lets CPUs that wait for the board have it first.
    pub fn give_way(&mut self) {
        if self.smp && self.shared.lock.wanted() {
            self.release();
            self.acquire();
        }
    }

    /// Lets the others have the board while `port` holds this CPU up.
    fn wait_for_port(&mut self, port: u16) {
        if !self.smp {
            return;
        }
        if let Some(end) = self.delay_until(port) {
            let start = Instant::now();
            let left = Duration::from_nanos(end.saturating_sub(self.now_ns()));
            loop {
                self.release();
                while start.elapsed() < left {
                    std::hint::spin_loop();
                }
                self.acquire();
                // A thread of the Mac can take longer to wake up than firmware gives a CPU.
                if !self.others_starting() || start.elapsed() > START_LIMIT {
                    break;
                }
                nap();
            }
        }
    }

    /// Orders this access after the ones before it as x86 does, which a
    /// Mac's threads do not do by themselves.
    #[inline]
    fn before_write(&self) {
        if self.smp {
            fence(Ordering::Release);
        }
    }

    #[inline]
    fn after_read<T>(&self, v: T) -> T {
        if self.smp {
            fence(Ordering::Acquire);
        }
        v
    }
}

impl Bus for CpuBus {
    #[inline]
    fn read8(&mut self, addr: u32) -> u8 {
        let v = Bus::read8(&mut **self, addr);
        self.after_read(v)
    }

    #[inline]
    fn write8(&mut self, addr: u32, value: u8) {
        self.before_write();
        Bus::write8(&mut **self, addr, value)
    }

    #[inline]
    fn code_bytes(&mut self, addr: u32) -> Option<u128> {
        let v = Bus::code_bytes(&mut **self, addr);
        self.after_read(v)
    }

    #[inline]
    fn read16(&mut self, addr: u32) -> u16 {
        let v = Bus::read16(&mut **self, addr);
        self.after_read(v)
    }

    #[inline]
    fn read32(&mut self, addr: u32) -> u32 {
        let v = Bus::read32(&mut **self, addr);
        self.after_read(v)
    }

    #[inline]
    fn write16(&mut self, addr: u32, value: u16) {
        self.before_write();
        Bus::write16(&mut **self, addr, value)
    }

    #[inline]
    fn write32(&mut self, addr: u32, value: u32) {
        self.before_write();
        Bus::write32(&mut **self, addr, value)
    }

    fn io_read(&mut self, port: u16, size: u8) -> u32 {
        self.wait_for_port(port);
        Bus::io_read(&mut **self, port, size)
    }

    fn io_write(&mut self, port: u16, size: u8, value: u32) {
        self.touched = true;
        self.wait_for_port(port);
        self.before_write();
        Bus::io_write(&mut **self, port, size, value)
    }

    fn intr(&mut self) -> bool {
        Bus::intr(&mut **self)
    }

    fn inta(&mut self) -> u8 {
        Bus::inta(&mut **self)
    }

    fn rdmsr(&mut self, msr: u32) -> Option<u64> {
        Bus::rdmsr(&mut **self, msr)
    }

    fn wrmsr(&mut self, msr: u32, value: u64) -> bool {
        Bus::wrmsr(&mut **self, msr, value)
    }

    fn apic_present(&self) -> bool {
        Bus::apic_present(&**self)
    }

    fn apic_page(&self) -> Option<u32> {
        Bus::apic_page(&**self)
    }

    fn apic_tpr(&self) -> u8 {
        Bus::apic_tpr(&**self)
    }

    fn set_apic_tpr(&mut self, tpr: u8) {
        Bus::set_apic_tpr(&mut **self, tpr)
    }

    fn tpr_threshold(&self) -> u8 {
        Bus::tpr_threshold(&**self)
    }

    fn apic_image(&self, image: &mut ApicImage) {
        Bus::apic_image(&**self, image)
    }

    fn apic_eoi(&mut self) {
        Bus::apic_eoi(&mut **self)
    }

    fn apic_timer(&mut self, count: u32, at: u64) {
        Bus::apic_timer(&mut **self, count, at)
    }

    fn watch_code_page(&mut self, addr: u32) {
        Bus::watch_code_page(&mut **self, addr)
    }

    fn take_written_code_pages(&mut self) -> Vec<u32> {
        Bus::take_written_code_pages(&mut **self)
    }

    fn aperture_page(&mut self, addr: u32) -> Option<u32> {
        Bus::aperture_page(&mut **self, addr)
    }

    fn aperture_epoch(&self) -> u64 {
        Bus::aperture_epoch(&**self)
    }

    fn port_data(&mut self, port: u16, size: u8, out: &mut [u8]) -> usize {
        Bus::port_data(&mut **self, port, size, out)
    }

    fn port_data_taken(&mut self, port: u16, size: u8, bytes: usize) {
        Bus::port_data_taken(&mut **self, port, size, bytes)
    }

    fn time_passed(&mut self) {
        Bus::time_passed(&mut **self)
    }

    fn smi_due(&self) -> bool {
        Bus::smi_due(&**self)
    }

    fn take_smi(&mut self) -> bool {
        Bus::take_smi(&mut **self)
    }

    fn set_smm(&mut self, smm: bool) {
        Bus::set_smm(&mut **self, smm)
    }

    fn set_legacy_memory(&mut self, m: LegacyMemory) {
        Bus::set_legacy_memory(&mut **self, m)
    }

    fn remapped(&self) -> bool {
        Bus::remapped(&**self)
    }

    fn take_remapped(&mut self) -> bool {
        Bus::take_remapped(&mut **self)
    }

    fn ram_in_place(&self) -> bool {
        Bus::ram_in_place(&**self)
    }

    fn a20(&self) -> bool {
        Bus::a20(&**self)
    }

    fn wait_for_device(&mut self, addr: u32, write: bool) {
        for _ in 0..DEVICE_WAITS {
            let Some(wait) = self.card_wait(addr, write).filter(|_| self.smp) else { return };
            self.release();
            self.turn = Some(wait.wait());
            self.shared.lock.acquire();
            let n = self.n;
            self.select_cpu(n);
        }
        self.turn = None;
    }

    fn release(&mut self) {
        self.turn = None;
        if !self.smp {
            return;
        }
        let mut wakes = self.take_wakes();
        if std::mem::take(&mut self.touched) && self.n != 0 {
            wakes |= 1;
        }
        self.wake(wakes);
        self.shared.lock.release();
    }

    fn acquire(&mut self) {
        if self.smp {
            self.shared.lock.acquire();
            let n = self.n;
            self.select_cpu(n);
        }
    }

    fn lock(&mut self) {
        if let Some(vm) = self.shared.vm.as_ref().filter(|_| self.smp) {
            vm.stop_others(self.n);
        }
    }

    fn replace32(&mut self, addr: u32, old: u32, new: u32) -> bool {
        if !self.smp {
            Bus::write32(&mut **self, addr, new);
            return true;
        }
        Board::replace32(self, addr, old, new)
    }
}

/// The CPUs besides the first, as the emulation loop controls them.
pub struct OtherCpus {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}

impl OtherCpus {
    /// Puts `board` in the hands of `cpus` CPUs, and returns it as the first
    /// one sees it. The others start with `start`.
    pub fn new(mut board: Board, vm: Option<Arc<SharedVm>>, cpus: usize) -> (OtherCpus, CpuBus) {
        if let Some(vm) = vm.clone().filter(|_| cpus > 1) {
            board.on_code_written(Box::new(move |page| vm.code_written(page)));
        }
        let lock = BoardLock { next: AtomicU32::new(0), serving: AtomicU32::new(0), board: UnsafeCell::new(board) };
        let slots: Vec<Slot> = (0..cpus).map(|_| Slot::default()).collect();
        let _ = slots[0].thread.set(std::thread::current());
        let shared = Arc::new(Shared { vm, lock, slots, hold: false.into(), quit: false.into(), failed: false.into() });
        let mut bus = CpuBus::new(shared.clone(), 0);
        bus.acquire();
        (OtherCpus { shared, threads: Vec::new() }, bus)
    }

    /// Makes the others like `first`, waiting to be started.
    pub fn reset(&self, bus: &mut CpuBus, first: &Cpu) {
        self.with(bus, |_, others| {
            for o in others.iter_mut() {
                o.cpu.reset();
                (o.cpu.tsc, o.cpu.tsc_origin) = (first.tsc, first.tsc_origin);
                o.waiting = true;
            }
        });
    }

    pub fn start(&mut self, first: &Cpu) {
        for (n, slot) in self.shared.slots.iter().enumerate().skip(1) {
            slot.state.get_or_init(|| Mutex::new(another(first, n)));
            let shared = self.shared.clone();
            let t = std::thread::Builder::new().name(format!("cpu {n}")).spawn(move || run(shared, n)).expect("cannot start a thread");
            let _ = slot.thread.set(t.thread().clone());
            self.threads.push(t);
        }
    }

    /// Stops the others while `f` runs.
    pub fn with<R>(&self, bus: &mut CpuBus, f: impl FnOnce(&mut Board, &mut [MutexGuard<'_, Another>]) -> R) -> R {
        if self.shared.slots.len() == 1 {
            return f(bus, &mut []);
        }
        let held = self.shared.hold.swap(true, Ordering::SeqCst);
        bus.release();
        if let Some(vm) = &self.shared.vm {
            vm.kick_all();
        }
        let mut others: Vec<_> = self.shared.slots.iter().filter_map(|s| s.state.get()).map(locked).collect();
        bus.acquire();
        let r = f(bus, &mut others);
        drop(others);
        self.shared.hold.store(held, Ordering::SeqCst);
        self.unpark();
        r
    }

    /// Stops the others until it is called with false.
    pub fn hold(&self, bus: &mut CpuBus, on: bool) {
        if self.shared.hold.load(Ordering::Relaxed) == on || self.shared.slots.len() == 1 {
            return;
        }
        self.with(bus, |_, _| ());
        self.shared.hold.store(on, Ordering::SeqCst);
        self.unpark();
    }

    fn unpark(&self) {
        self.shared.slots.iter().skip(1).filter_map(|s| s.thread.get()).for_each(Thread::unpark);
    }

    /// Has the others drop all their translations, once a snapshot replaced the guest.
    pub fn forget_guest(&self) {
        self.shared.slots.iter().for_each(|s| s.forget.store(true, Ordering::Release));
    }

    pub fn instructions(&self) -> u64 {
        self.shared.slots.iter().map(|s| s.instructions.load(Ordering::Relaxed)).sum()
    }

    /// What each of the others is doing, a line for each.
    pub fn describe(&self, bus: &mut CpuBus) -> String {
        let line = |(n, a): (usize, &MutexGuard<'_, Another>)| {
            let c = &a.cpu;
            format!(
                "\ncpu {}: eip={:08x} esp={:08x} eflags={:08x} cs={:04x} cr0={:08x} cr3={:08x} halted {} waiting {}",
                n + 1,
                c.eip,
                c.regs[4],
                c.eflags,
                c.segs[1].selector,
                c.cr0,
                c.cr3,
                c.halted,
                a.waiting
            )
        };
        self.with(bus, |_, others| others.iter().enumerate().map(line).collect())
    }

    /// Whether one of the others met something the emulator cannot do.
    pub fn failed(&self) -> bool {
        self.shared.failed.load(Ordering::Relaxed)
    }

    pub fn stop(&mut self, bus: &mut CpuBus) {
        self.shared.quit.store(true, Ordering::SeqCst);
        bus.release();
        if let Some(vm) = &self.shared.vm {
            vm.kick_all();
        }
        self.unpark();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
        bus.acquire();
    }
}

fn another(first: &Cpu, n: usize) -> Another {
    let mut cpu = first.clone();
    cpu.init();
    cpu.apic_id = n as u8;
    Another { cpu, waiting: true }
}

fn run(shared: Arc<Shared>, n: usize) {
    crate::prioritize_cpu_thread();
    let slot = &shared.slots[n];
    let state = slot.state.get().expect("`start` set the CPU up");
    let mut jit = match shared.vm.clone().map(|vm| Jit::for_cpu(vm, n)).transpose() {
        Ok(j) => j,
        Err(e) => {
            eprintln!("cannot start CPU {n}: {e}");
            shared.failed.store(true, Ordering::Relaxed);
            return;
        }
    };
    let mut bus = CpuBus::new(shared.clone(), n);
    let mut interpreted = 0;
    while !shared.quit.load(Ordering::SeqCst) {
        if shared.hold.load(Ordering::SeqCst) {
            std::thread::park_timeout(IDLE);
            continue;
        }
        let mut another = locked(state);
        bus.acquire();
        if let Some(j) = jit.as_mut().filter(|_| slot.forget.swap(false, Ordering::AcqRel)) {
            j.forget_guest();
        }
        let idle = match run_slice(&mut another, &mut jit, &mut bus, &mut interpreted) {
            Ok(idle) => idle,
            Err(e) => {
                eprintln!("CPU {n}: {e}");
                shared.failed.store(true, Ordering::Relaxed);
                Some(IDLE)
            }
        };
        bus.set_busy(idle.is_none());
        bus.release();
        drop(another);
        slot.instructions.store(interpreted + jit.as_mut().map_or(0, |j| j.instructions()), Ordering::Relaxed);
        if let Some(t) = idle {
            std::thread::park_timeout(t);
        }
    }
}

/// Runs a CPU for a while. Some(time) if it then has nothing to do for that long.
fn run_slice(a: &mut Another, jit: &mut Option<Jit>, bus: &mut CpuBus, interpreted: &mut u64) -> Result<Option<Duration>, String> {
    let signals = bus.take_signals();
    let cpu = &mut a.cpu;
    if signals.init {
        cpu.init();
        a.waiting = true;
    }
    if let Some(base) = signals.startup.filter(|_| a.waiting) {
        cpu.start_at(base);
        // SMIs do not reach a CPU that waits for its STARTUP.
        bus.take_smi();
        a.waiting = false;
    }
    if a.waiting {
        return Ok(Some(IDLE));
    }
    bus.tick_cpu();
    let irq_due = cpu.flag(flags::IF) && bus.intr() || !cpu.smm && bus.smi_due();
    let mut outcome = Exit::Continue;
    if let Some(j) = jit.as_mut()
        && jit::supported(cpu)
        && !cpu.halted
        && !irq_due
    {
        j.set_pm_timer(bus.pm_timer());
        if let RunExit::Interp(e) = j.run(cpu, bus).map_err(|e| format!("VM error: {e}"))? {
            outcome = e;
        }
    } else {
        for n in 1..=1024 {
            if n % STEPS_TO_SHARE == 0 {
                bus.give_way();
            }
            outcome = step(cpu, bus);
            if outcome != Exit::Continue {
                break;
            }
            *interpreted += 1;
            if jit.is_some() && jit::supported(cpu) {
                break;
            }
        }
    }
    match outcome {
        Exit::Continue => Ok(None),
        Exit::Halted => Ok(Some(Duration::from_nanos(bus.next_event_ns()).min(IDLE).min(cpu.monitor_wait()))),
        Exit::Shutdown => {
            eprintln!("triple fault on CPU {}; resetting", cpu.apic_id);
            crate::dump(cpu);
            bus.request_reset();
            a.waiting = true;
            Ok(Some(IDLE))
        }
        Exit::Unimplemented { eip, what } => {
            crate::dump(cpu);
            Err(format!("unimplemented at {eip:#x}: {what}"))
        }
    }
}
