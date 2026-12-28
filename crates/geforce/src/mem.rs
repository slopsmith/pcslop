//! What the card reaches: VRAM, instance memory at its end, and guest memory
//! by bus mastering through DMA objects. The NV2A's VRAM is the guest's memory.

use crate::GeForce;

/// Guest physical memory as the card's bus master reaches it. The chipset
/// translates its own AGP aperture.
pub trait BusMemory {
    fn read(&mut self, addr: u32, buf: &mut [u8]);
    fn write(&mut self, addr: u32, buf: &[u8]);
}

/// The bus while the guest keeps bus mastering off.
pub struct NoBus;

impl BusMemory for NoBus {
    fn read(&mut self, _addr: u32, buf: &mut [u8]) {
        buf.fill(0xff);
    }

    fn write(&mut self, _addr: u32, _buf: &[u8]) {}
}

/// Bytes of instance memory that PRAMIN shows.
pub const RAMIN_SIZE: u32 = 1 << 20;

const PAGE: u32 = 0x1000;

/// Offset in `size` bytes of VRAM of a 32-bit word of instance memory, which
/// grows down from the end of VRAM in blocks of 16 bytes.
pub(crate) fn ramin_to_vram(size: usize, addr: u32) -> usize {
    let a = (addr & (RAMIN_SIZE - 1)) as usize;
    size - 16 - (a & !15) + (a & 15)
}

/// A DMA object: a stretch of VRAM or of the bus that methods address by offset.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, snapshot::Snap)]
pub(crate) struct DmaObject {
    pub class: u32,
    pub vram: bool,
    /// Bus addresses follow each other; otherwise there is an entry for each page.
    linear: bool,
    /// Instance memory address of the first page's entry.
    table: u32,
    adjust: u32,
    frame: u32,
    /// Offset of the last byte.
    pub limit: u32,
}

/// A 32-bit word of instance memory.
pub(crate) fn ramin_word(vram: &[u8], addr: u32) -> u32 {
    let at = ramin_to_vram(vram.len(), addr & !3);
    u32::from_le_bytes(vram[at..at + 4].try_into().unwrap())
}

impl DmaObject {
    /// The object at instance memory address `at`. With `unified` memory every target is VRAM.
    pub fn load(vram: &[u8], at: u32, unified: bool) -> Self {
        let flags = ramin_word(vram, at);
        DmaObject {
            class: flags & 0xfff,
            vram: unified || flags >> 16 & 3 == 0,
            linear: flags & 1 << 13 != 0,
            table: at + 8,
            adjust: flags >> 20,
            frame: ramin_word(vram, at + 8) & !0xfff,
            limit: ramin_word(vram, at + 4),
        }
    }

    /// VRAM offset of the object's first byte.
    pub fn base(&self) -> u32 {
        self.frame.wrapping_add(self.adjust)
    }

    /// Bus address of byte `off` of an object outside VRAM.
    fn bus_address(&self, vram: &[u8], off: u32) -> u32 {
        let at = off.wrapping_add(self.adjust);
        if self.linear {
            return self.frame.wrapping_add(at);
        }
        let entry = ramin_word(vram, self.table.wrapping_add(at / PAGE * 4));
        (entry & !0xfff) | (at % PAGE)
    }

    /// Bytes of an access of `len` at `off` that the object covers.
    fn covered(&self, off: u32, len: usize) -> usize {
        (self.limit as u64 + 1).saturating_sub(off as u64).min(len as u64) as usize
    }

    /// Reads from byte `off` on. Bytes past the object's end are zero.
    pub fn read(&self, vram: &[u8], bus: &mut dyn BusMemory, off: u32, buf: &mut [u8]) {
        let (buf, past) = buf.split_at_mut(self.covered(off, buf.len()));
        past.fill(0);
        let mut done = 0;
        while done < buf.len() {
            let o = off + done as u32;
            let n;
            if self.vram {
                let at = self.base().wrapping_add(o) as usize % vram.len();
                n = (vram.len() - at).min(buf.len() - done);
                buf[done..done + n].copy_from_slice(&vram[at..at + n]);
            } else {
                let a = self.bus_address(vram, o);
                n = ((PAGE - a % PAGE) as usize).min(buf.len() - done);
                bus.read(a, &mut buf[done..done + n]);
            }
            done += n;
        }
    }

    /// Writes from byte `off` on. Bytes past the object's end are dropped.
    pub fn write(&self, vram: &mut [u8], bus: &mut dyn BusMemory, off: u32, data: &[u8]) {
        let data = &data[..self.covered(off, data.len())];
        let mut done = 0;
        while done < data.len() {
            let o = off + done as u32;
            let n;
            if self.vram {
                let at = self.base().wrapping_add(o) as usize % vram.len();
                n = (vram.len() - at).min(data.len() - done);
                vram[at..at + n].copy_from_slice(&data[done..done + n]);
            } else {
                let a = self.bus_address(vram, o);
                n = ((PAGE - a % PAGE) as usize).min(data.len() - done);
                bus.write(a, &data[done..done + n]);
            }
            done += n;
        }
    }
}

impl GeForce {
    pub(crate) fn ramin_read(&self, addr: u32) -> u32 {
        ramin_word(self.vram(), addr)
    }

    pub(crate) fn ramin_write(&mut self, addr: u32, v: u32) {
        let at = ramin_to_vram(self.vram().len(), addr & !3);
        self.note_written(at, 4);
        self.vram_mut()[at..at + 4].copy_from_slice(&v.to_le_bytes());
    }

    pub(crate) fn dma_object(&self, at: u32) -> DmaObject {
        DmaObject::load(self.vram(), at, self.is_nv2a())
    }

    /// Writes through a DMA object what no drawing has to be kept in order with.
    pub(crate) fn dma_write(&mut self, dma: &DmaObject, bus: &mut dyn BusMemory, off: u32, data: &[u8]) {
        if dma.vram {
            self.note_written(dma.base().wrapping_add(off) as usize % self.vram().len(), data.len());
        }
        dma.write(self.vga.vram_mut(), bus, off, data);
    }

    fn note_written(&self, at: usize, len: usize) {
        if let Some(pages) = &self.written {
            pages.mark(at, at + len);
        }
    }
}
