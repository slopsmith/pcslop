//! The AGP aperture, and guest memory as an AGP card's bus master sees it
//! through the aperture.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use crate::core::{CodeWatch, Memory};

/// An AGP aperture and the GATT that maps it onto RAM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Aperture {
    pub base: u32,
    pub size: u32,
    pub attbase: u32,
    /// Bits a GATT entry needs for its page to be mapped.
    pub valid: u32,
}

/// Bit 0, on Intel's chipsets.
pub(crate) const INTEL_VALID: u32 = 1;

impl Aperture {
    pub fn translate(&self, ram: &[u8], addr: u32) -> Option<u32> {
        let off = addr.wrapping_sub(self.base);
        if off >= self.size {
            return None;
        }
        let entry_addr = self.attbase as usize + (off >> 12) as usize * 4;
        let entry = u32::from_le_bytes(ram.get(entry_addr..entry_addr + 4)?.try_into().unwrap());
        (entry & self.valid == self.valid).then_some((entry & !0xfff) | (off & 0xfff))
    }
}

/// What a card's bus master may reach.
#[derive(Clone, Copy)]
pub(crate) struct Reach {
    pub aperture: Option<Aperture>,
    pub master: bool,
}

impl Reach {
    /// RAM offset that the card's bus address `addr` reaches.
    fn ram_addr(&self, ram: &[u8], addr: u32) -> Option<usize> {
        let phys = self.aperture.and_then(|a| a.translate(ram, addr)).unwrap_or(addr) as usize;
        (phys < ram.len() && self.master).then_some(phys)
    }

    fn read(&self, ram: &[u8], addr: u32, buf: &mut [u8]) {
        let mut done = 0;
        while done < buf.len() {
            let a = addr.wrapping_add(done as u32);
            let n = (0x1000 - (a & 0xfff) as usize).min(buf.len() - done);
            match self.ram_addr(ram, a) {
                Some(p) if p + n <= ram.len() => buf[done..done + n].copy_from_slice(&ram[p..p + n]),
                _ => buf[done..done + n].fill(0xff),
            }
            done += n;
        }
    }

    fn write(&self, ram: &mut [u8], addr: u32, buf: &[u8], mut note: impl FnMut(u32)) {
        let mut done = 0;
        while done < buf.len() {
            let a = addr.wrapping_add(done as u32);
            let n = (0x1000 - (a & 0xfff) as usize).min(buf.len() - done);
            if let Some(p) = self.ram_addr(ram, a).filter(|p| p + n <= ram.len()) {
                note(p as u32);
                ram[p..p + n].copy_from_slice(&buf[done..done + n]);
            }
            done += n;
        }
    }
}

/// Guest memory for a card that runs on the board's thread.
pub(crate) struct CardBus<'a> {
    pub mem: &'a mut Memory,
    pub reach: Reach,
}

impl CardBus<'_> {
    fn read(&mut self, addr: u32, buf: &mut [u8]) {
        self.reach.read(&self.mem.ram, addr, buf);
    }

    fn write(&mut self, addr: u32, buf: &[u8]) {
        let Memory { ram, watch } = &mut *self.mem;
        self.reach.write(ram, addr, buf, |p| watch.note_write(p));
    }
}

macro_rules! bus_memory {
    ($bus:ty: $($card:ident),*) => {$(
        impl $card::BusMemory for $bus {
            fn read(&mut self, addr: u32, buf: &mut [u8]) {
                <$bus>::read(self, addr, buf);
            }

            fn write(&mut self, addr: u32, buf: &[u8]) {
                <$bus>::write(self, addr, buf);
            }
        }
    )*};
}

bus_memory!(CardBus<'_>: radeon, geforce);
bus_memory!(ThreadBus: radeon, geforce);

/// What the board tells a card's worker thread about the bus, and the
/// pages the worker wrote, which the board passes on to the JIT.
#[derive(Default)]
pub(crate) struct ThreadBusState {
    aperture: [AtomicU32; 4],
    has_aperture: AtomicBool,
    master: AtomicBool,
    written: Mutex<Vec<u32>>,
    any_written: AtomicBool,
}

impl ThreadBusState {
    pub fn set(&self, reach: Reach) {
        if let Some(a) = reach.aperture {
            for (slot, v) in self.aperture.iter().zip([a.base, a.size, a.attbase, a.valid]) {
                slot.store(v, Ordering::Relaxed);
            }
        }
        self.has_aperture.store(reach.aperture.is_some(), Ordering::Relaxed);
        self.master.store(reach.master, Ordering::Release);
    }

    fn get(&self) -> Reach {
        let master = self.master.load(Ordering::Acquire);
        let [base, size, attbase, valid] = self.aperture.each_ref().map(|a| a.load(Ordering::Relaxed));
        Reach { aperture: self.has_aperture.load(Ordering::Relaxed).then_some(Aperture { base, size, attbase, valid }), master }
    }

    pub fn any_written(&self) -> bool {
        self.any_written.load(Ordering::Acquire)
    }

    pub fn drain_written(&self, watch: &mut CodeWatch) {
        if self.any_written.swap(false, Ordering::Acquire) {
            for page in self.written.lock().unwrap().drain(..) {
                watch.note_write(page);
            }
        }
    }
}

/// Guest memory as a card's worker thread reaches it. Guest RAM is plain
/// host memory, so another thread may read and write it.
pub(crate) struct ThreadBus {
    ram: *mut u8,
    len: usize,
    st: Arc<ThreadBusState>,
}

// `ram` stays valid: a board drops its devices, which stop their workers, before its RAM.
unsafe impl Send for ThreadBus {}

impl ThreadBus {
    pub fn new(mem: &mut Memory, st: Arc<ThreadBusState>) -> ThreadBus {
        ThreadBus { ram: mem.ram.as_mut_ptr(), len: mem.ram.len(), st }
    }

    fn ram(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.ram, self.len) }
    }

    fn read(&mut self, addr: u32, buf: &mut [u8]) {
        let reach = self.st.get();
        reach.read(self.ram(), addr, buf);
    }

    fn write(&mut self, addr: u32, buf: &[u8]) {
        let reach = self.st.get();
        let mut pages = Vec::new();
        reach.write(self.ram(), addr, buf, |p| pages.push(p & !0xfff));
        if !pages.is_empty() {
            let mut w = self.st.written.lock().unwrap();
            for p in pages {
                if w.last() != Some(&p) {
                    w.push(p);
                }
            }
            self.st.any_written.store(true, Ordering::Release);
        }
    }
}
