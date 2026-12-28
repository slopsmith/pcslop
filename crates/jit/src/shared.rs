//! What the CPUs of one guest share: the VM with its RAM, and which physical
//! pages hold code that some CPU translated. See docs/architecture.md, "Several CPUs".

use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};

use hvf::{VcpuKicker, Vm, mem};

use crate::runtime::Board;
use crate::{HashMap, LEGACY_HOLE, layout};

/// Something a CPU has to do because of what another did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Request {
    /// Another CPU translates this physical page: writes to it must fault.
    /// Has to be done before the CPU runs on.
    Protect(u32),
    /// This physical page was written: drop its translations.
    Drop(u32),
    /// RAM and ROM traded places below 1 MiB.
    DropLegacy,
}

pub(crate) struct Framebuffer {
    ipa: u64,
    host: usize,
    len: usize,
    /// Mapped writable after a write fault, until the renderer takes it.
    written: bool,
}

struct Slot {
    in_vm: AtomicBool,
    kicker: OnceLock<VcpuKicker>,
    /// `State::pending` of the CPU while it has a JIT.
    pending: AtomicPtr<AtomicU32>,
    requests: Mutex<Vec<Request>>,
    has_requests: AtomicBool,
}

struct Inner {
    /// The linear framebuffer and the VGA window.
    fbs: [Option<Framebuffer>; 2],
    shadowed_rom: [Option<bool>; 16],
    hidden_ram: Range<u32>,
    /// Where the ROM starts, and its memory.
    rom: Option<(u32, usize)>,
    /// The CPUs that translated code on each physical page, a bit for each.
    /// The page is mapped read-only on every CPU.
    code_pages: HashMap<u32, u32>,
}

/// More than this never gave a guest anything in measurements.
pub const MAX_CODE_CACHE: usize = 512 << 20;

/// What `cpus` CPUs keep each: enough for a web browser and its pages, and
/// less for more CPUs, since each translates for itself.
pub fn default_code_cache(cpus: usize) -> usize {
    ((512 << 20) / cpus).clamp(96 << 20, 256 << 20)
}

pub struct SharedVm {
    vm: Vm,
    ram: usize,
    ram_len: usize,
    /// Translated code leaves `LEGACY_HOLE` to the bus.
    hole: bool,
    cpus: Vec<Slot>,
    /// Bytes of translated code each CPU keeps.
    code_cache: usize,
    inner: Mutex<Inner>,
}

impl SharedVm {
    /// Creates the VM for `cpus` CPUs with `ram` (the board's RAM, at guest physical 0) mapped in.
    ///
    /// # Safety
    /// `ram` must stay valid for `ram_len` bytes for the lifetime of the `SharedVm`.
    pub unsafe fn new(ram: *mut u8, ram_len: usize, cpus: usize) -> hvf::Result<SharedVm> {
        assert!((1..=layout::MAX_CPUS).contains(&cpus), "the VM has room for {} CPUs", layout::MAX_CPUS);
        let vm = Vm::new(layout::IPA_BITS)?;
        let (low, high) = (LEGACY_HOLE.start as usize, LEGACY_HOLE.end as usize);
        unsafe {
            vm.map(ram, 0, low, mem::READ | mem::WRITE)?;
            vm.map(ram.add(high), high as u64, ram_len - high, mem::READ | mem::WRITE)?;
        }
        let slot = || Slot {
            in_vm: AtomicBool::new(false),
            kicker: OnceLock::new(),
            pending: AtomicPtr::default(),
            requests: Mutex::default(),
            has_requests: AtomicBool::new(false),
        };
        Ok(SharedVm {
            vm,
            ram: ram as usize,
            ram_len,
            hole: true,
            cpus: (0..cpus).map(|_| slot()).collect(),
            code_cache: default_code_cache(cpus),
            inner: Mutex::new(Inner { fbs: [None, None], shadowed_rom: [None; 16], hidden_ram: 0..0, rom: None, code_pages: HashMap::default() }),
        })
    }

    /// Has the CPUs keep `bytes` of translated code each.
    pub fn with_code_cache(self, bytes: usize) -> SharedVm {
        assert!(bytes <= MAX_CODE_CACHE, "a code cache has at most {MAX_CODE_CACHE} bytes");
        SharedVm { code_cache: bytes, ..self }
    }

    /// Has translated code use the RAM from 0xA0000 to 0xFFFFF directly, on a board without a hole there.
    pub fn with_flat_ram(self) -> hvf::Result<SharedVm> {
        let (start, len) = (LEGACY_HOLE.start as usize, LEGACY_HOLE.len());
        // SAFETY: `new` got the same memory.
        unsafe { self.vm.map((self.ram + start) as *mut u8, start as u64, len, mem::READ | mem::WRITE)? };
        Ok(SharedVm { hole: false, ..self })
    }

    pub(crate) fn board(&self) -> Board {
        Board { smp: self.smp(), hole: self.hole }
    }

    pub(crate) fn code_cache(&self) -> usize {
        self.code_cache
    }

    pub(crate) fn vm(&self) -> &Vm {
        &self.vm
    }

    pub(crate) fn ram(&self) -> (usize, usize) {
        (self.ram, self.ram_len)
    }

    pub(crate) fn smp(&self) -> bool {
        self.cpus.len() > 1
    }

    fn inner(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Lets others reach CPU `cpu`, whose `State::pending` is at `pending`.
    pub(crate) fn plug_in(&self, cpu: usize, kicker: VcpuKicker, pending: *mut u32) {
        let s = &self.cpus[cpu];
        s.kicker.set(kicker).expect("a CPU gets one JIT");
        s.pending.store(pending as *mut AtomicU32, Ordering::Release);
    }

    pub(crate) fn unplug(&self, cpu: usize) {
        self.cpus[cpu].pending.store(std::ptr::null_mut(), Ordering::Release);
    }

    /// Makes CPU `cpu` leave translated code within a block or so, before it
    /// can act on anything the caller writes to guest memory afterwards.
    pub fn interrupt(&self, cpu: usize) {
        let p = self.cpus[cpu].pending.load(Ordering::Acquire);
        // SAFETY: a JIT unplugs itself before it frees its state, on a CPU
        // thread that the others outlive.
        if let Some(p) = unsafe { p.as_ref() } {
            p.store(1, Ordering::SeqCst);
        }
    }

    /// Makes every CPU leave the VM for a moment.
    pub fn kick_all(&self) {
        for k in self.cpus.iter().filter_map(|c| c.kicker.get()) {
            k.kick();
        }
    }

    /// Makes every CPU but `cpu` leave the VM. They stay out until the caller
    /// lets go of the board, which it must hold.
    pub fn stop_others(&self, cpu: usize) {
        for (_, c) in self.cpus.iter().enumerate().filter(|(n, _)| *n != cpu) {
            let mut spins = 0u32;
            while c.in_vm.load(Ordering::Acquire) {
                if spins.is_multiple_of(4096)
                    && let Some(k) = c.kicker.get()
                {
                    k.kick();
                }
                spins += 1;
                std::hint::spin_loop();
            }
        }
    }

    /// Marks CPU `cpu` as about to enter the VM, while it still holds the board.
    pub(crate) fn enter(&self, cpu: usize) {
        self.cpus[cpu].in_vm.store(true, Ordering::Release);
    }

    pub(crate) fn leave(&self, cpu: usize) {
        self.cpus[cpu].in_vm.store(false, Ordering::Release);
    }

    fn request(&self, cpu: usize, r: Request) {
        let s = &self.cpus[cpu];
        s.requests.lock().unwrap_or_else(|e| e.into_inner()).push(r);
        s.has_requests.store(true, Ordering::Release);
    }

    pub(crate) fn take_requests(&self, cpu: usize) -> Vec<Request> {
        let s = &self.cpus[cpu];
        if !s.has_requests.swap(false, Ordering::AcqRel) {
            return Vec::new();
        }
        std::mem::take(&mut *s.requests.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Drops the translations of physical page number `page` on every CPU,
    /// before the caller writes to it.
    pub fn code_written(&self, page: u32) {
        let Some(users) = self.inner().code_pages.remove(&(page << 12)) else { return };
        for n in (0..self.cpus.len()).filter(|n| users >> n & 1 != 0) {
            self.request(n, Request::Drop(page << 12));
            self.interrupt(n);
        }
    }

    pub(crate) fn is_code(&self, page: u32) -> bool {
        self.inner().code_pages.contains_key(&page)
    }

    /// Notes that CPU `cpu` is about to translate code on `page`, which no
    /// CPU can write from here on without `code_written`.
    pub(crate) fn claim(&self, cpu: usize, page: u32) {
        let old = {
            let mut inner = self.inner();
            let users = inner.code_pages.entry(page).or_default();
            std::mem::replace(users, *users | 1 << cpu)
        };
        if old != 0 {
            return;
        }
        for n in (0..self.cpus.len()).filter(|&n| n != cpu) {
            self.request(n, Request::Protect(page));
        }
        self.stop_others(cpu);
    }

    /// CPU `cpu` has no code from `page` any more. False when another CPU does.
    pub(crate) fn release(&self, cpu: usize, page: u32) -> bool {
        let mut inner = self.inner();
        let Some(users) = inner.code_pages.get_mut(&page) else { return true };
        *users &= !(1 << cpu);
        let free = *users == 0;
        if free {
            inner.code_pages.remove(&page);
        }
        free
    }

    pub(crate) fn release_all(&self, cpu: usize) {
        self.inner().code_pages.retain(|_, users| {
            *users &= !(1 << cpu);
            *users != 0
        });
    }

    /// Has every other CPU drop its code below 1 MiB.
    pub(crate) fn drop_legacy_code(&self, cpu: usize) {
        for n in (0..self.cpus.len()).filter(|&n| n != cpu) {
            self.request(n, Request::DropLegacy);
            self.interrupt(n);
        }
    }

    /// Maps a display's framebuffer (guest physical base, host memory, size)
    /// so translated code accesses it without exits, or unmaps it with `None`.
    /// The first write after each `take_framebuffer_written` faults once to
    /// record it.
    ///
    /// # Safety
    /// The host memory must stay valid and 16 KiB aligned while mapped.
    pub unsafe fn set_framebuffer(&self, fb: Option<(u32, *mut u8, usize)>) -> hvf::Result<()> {
        unsafe { self.set_fb(0, fb) }
    }

    /// Maps the VRAM behind 0xA0000..0xB0000 like `set_framebuffer`, or leaves that range to the bus.
    ///
    /// # Safety
    /// As for `set_framebuffer`.
    pub unsafe fn set_vga_window(&self, host: Option<*mut u8>) -> hvf::Result<()> {
        unsafe { self.set_fb(1, host.map(|h| (0xa_0000, h, 0x1_0000))) }
    }

    unsafe fn set_fb(&self, which: usize, fb: Option<(u32, *mut u8, usize)>) -> hvf::Result<()> {
        let want = fb.map(|(ipa, host, len)| (ipa as u64, host as usize, len));
        let mut inner = self.inner();
        let fb = &mut inner.fbs[which];
        if fb.as_ref().map(|f| (f.ipa, f.host, f.len)) == want {
            return Ok(());
        }
        if let Some(f) = fb.take() {
            self.vm.unmap(f.ipa, f.len)?;
        }
        if let Some((ipa, host, len)) = want {
            unsafe { self.vm.map(host as *mut u8, ipa, len, mem::READ)? };
            *fb = Some(Framebuffer { ipa, host, len, written: false });
        }
        Ok(())
    }

    /// Lets the write to `ipa` through that just faulted, if the framebuffer is there.
    pub(crate) fn framebuffer_fault(&self, ipa: u64) -> hvf::Result<bool> {
        let mut inner = self.inner();
        let Some(f) = inner.fbs.iter_mut().flatten().find(|f| (f.ipa..f.ipa + f.len as u64).contains(&ipa)) else { return Ok(false) };
        self.vm.protect(f.ipa, f.len, mem::READ | mem::WRITE)?;
        f.written = true;
        Ok(true)
    }

    /// True if translated code wrote the framebuffer since the last call.
    pub fn take_framebuffer_written(&self) -> hvf::Result<bool> {
        let mut inner = self.inner();
        let mut any = false;
        for f in inner.fbs.iter_mut().flatten().filter(|f| f.written) {
            self.vm.protect(f.ipa, f.len, mem::READ)?;
            f.written = false;
            any = true;
        }
        Ok(any)
    }

    /// Maps the 16 KiB chunks of 0xC0000..0x100000 that read from RAM, as
    /// `Board::shadowed_rom` reports them, so translated code reads shadowed
    /// ROMs without exits; writes exit unless the chunk is writable.
    pub fn set_shadowed_rom(&self, chunks: [Option<bool>; 16]) -> hvf::Result<()> {
        let mut inner = self.inner();
        for (i, &want) in chunks.iter().enumerate() {
            if want == inner.shadowed_rom[i] {
                continue;
            }
            let ipa = 0xc_0000 + i * 0x4000;
            if inner.shadowed_rom[i].is_some() {
                self.vm.unmap(ipa as u64, 0x4000)?;
            }
            if let Some(writable) = want {
                let flags = if writable { mem::READ | mem::WRITE } else { mem::READ };
                unsafe { self.vm.map((self.ram + ipa) as *mut u8, ipa as u64, 0x4000, flags)? };
            }
            inner.shadowed_rom[i] = want;
        }
        Ok(())
    }

    /// Has translated code read the ROM directly, which repeats from the address up to 4 GiB.
    ///
    /// # Safety
    /// The host memory must stay valid and 16 KiB aligned while mapped.
    pub unsafe fn set_rom(&self, rom: Option<(u32, &mut [u8])>) -> hvf::Result<()> {
        let mut inner = self.inner();
        let Some((base, bytes)) = rom else { return Ok(()) };
        let want = (base, bytes.as_mut_ptr() as usize);
        if inner.rom == Some(want) {
            return Ok(());
        }
        assert!(inner.rom.is_none(), "the ROM stays where it is");
        for ipa in (u64::from(base)..1 << 32).step_by(bytes.len()) {
            unsafe { self.vm.map(bytes.as_mut_ptr(), ipa, bytes.len(), mem::READ)? };
        }
        inner.rom = Some(want);
        Ok(())
    }

    /// Leaves accesses to the RAM in `hide`, which a chipset keeps for system
    /// management mode, to the bus. `hide` has to be aligned to 16 KiB and
    /// replaces what the last call hid.
    pub fn set_hidden_ram(&self, hide: Range<u32>) -> hvf::Result<()> {
        let mut inner = self.inner();
        if hide == inner.hidden_ram {
            return Ok(());
        }
        let old = std::mem::replace(&mut inner.hidden_ram, hide.clone());
        if !old.is_empty() {
            unsafe { self.vm.map((self.ram + old.start as usize) as *mut u8, old.start as u64, old.len(), mem::READ | mem::WRITE)? };
        }
        if !hide.is_empty() {
            self.vm.unmap(hide.start as u64, hide.len())?;
        }
        Ok(())
    }
}
