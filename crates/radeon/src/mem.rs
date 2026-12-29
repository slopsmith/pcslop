//! The memory controller's address space as the command processor sees it:
//! VRAM at MC_FB_LOCATION, the PCI Express GART (`pcie`), the AGP aperture at
//! MC_AGP_LOCATION, the PCI GART between AIC_LO_ADDR and AIC_HI_ADDR, and the
//! system bus everywhere else.

use crate::regs::*;
use crate::{Chip, Radeon};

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

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Place {
    Vram(usize),
    Bus(u32),
}

const PAGE: u32 = 0x1000;

/// Start and inclusive end of a MC_*_LOCATION range, in 64 KiB units.
pub(crate) fn location(v: u32) -> (u32, u32) {
    ((v & 0xffff) << 16, (v & 0xffff_0000) | 0xffff)
}

impl Radeon {
    /// Where the memory controller sends `addr`.
    pub(crate) fn mc_place(&self, mem: &mut dyn BusMemory, addr: u32) -> Place {
        let (fb, fb_end) = location(self.fb_location());
        if (fb..=fb_end).contains(&addr) {
            return Place::Vram((addr - fb) as usize % self.vram_size());
        }
        if let Some(p) = self.gart_place(addr) {
            return p;
        }
        let (range, base) = self.agp();
        let (agp, agp_end) = location(range);
        if (agp..=agp_end).contains(&addr) {
            return Place::Bus(base.wrapping_add(addr - agp));
        }
        if let Some(pages) = self.pci_gart()
            && pages.contains(&addr)
        {
            let entry_addr = (self.reg(AIC_PT_BASE) & !0xfff).wrapping_add((addr - pages.start()) / PAGE * 4);
            let mut entry = [0; 4];
            mem.read(entry_addr, &mut entry);
            return Place::Bus((u32::from_le_bytes(entry) & !0xfff) | (addr & 0xfff));
        }
        Place::Bus(addr)
    }

    /// The addresses that the PCI GART of the older cards translates.
    fn pci_gart(&self) -> Option<std::ops::RangeInclusive<u32>> {
        let on = self.chip != Chip::Rv530 && self.reg(AIC_CNTL) & PCIGART_TRANSLATE_EN != 0;
        on.then(|| self.reg(AIC_LO_ADDR)..=self.reg(AIC_HI_ADDR))
    }

    /// The AGP aperture's range, and where on the bus it starts.
    fn agp(&self) -> (u32, u32) {
        match self.chip {
            Chip::R300 | Chip::Rv370 => (self.reg(MC_AGP_LOCATION), self.reg(AGP_BASE)),
            Chip::Rv530 => self.rv530_agp(),
        }
    }

    /// Reads what the draws and blits queued so far leave at `addr`.
    pub(crate) fn mc_read(&mut self, mem: &mut dyn BusMemory, addr: u32, buf: &mut [u8]) {
        if self.metal.as_ref().is_some_and(|m| m.busy())
            && let Place::Vram(off) = self.mc_place(mem, addr)
        {
            self.settle(None, Some((off, off + buf.len())));
        }
        self.mc_fetch(mem, addr, buf);
    }

    /// Waits for Metal if queued work writes one of these ranges of VRAM or reads the one in `write`.
    fn settle(&mut self, write: Option<(usize, usize)>, read: Option<(usize, usize)>) {
        if self.metal.as_mut().is_some_and(|m| m.conflicts(write, read)) {
            self.gpu_sync();
        }
    }

    /// `mc_read` without waiting for queued work.
    pub(crate) fn mc_fetch(&self, mem: &mut dyn BusMemory, addr: u32, buf: &mut [u8]) {
        let mut done = 0;
        while done < buf.len() {
            let a = addr.wrapping_add(done as u32);
            let n = ((PAGE - a % PAGE) as usize).min(buf.len() - done);
            let chunk = &mut buf[done..done + n];
            match self.mc_place(mem, a) {
                Place::Vram(off) => {
                    let vram = self.vram();
                    for (i, b) in chunk.iter_mut().enumerate() {
                        *b = vram[(off + i) % vram.len()];
                    }
                }
                Place::Bus(p) => mem.read(p, chunk),
            }
            done += n;
        }
    }

    pub(crate) fn mc_write(&mut self, mem: &mut dyn BusMemory, addr: u32, buf: &[u8]) {
        let mut done = 0;
        while done < buf.len() {
            let a = addr.wrapping_add(done as u32);
            let n = ((PAGE - a % PAGE) as usize).min(buf.len() - done);
            let chunk = &buf[done..done + n];
            match self.mc_place(mem, a) {
                Place::Vram(off) => {
                    self.settle(Some((off, off + n)), None);
                    self.vram_written();
                    let vram = self.guest_vram();
                    for (i, &b) in chunk.iter().enumerate() {
                        vram[(off + i) % vram.len()] = b;
                    }
                }
                Place::Bus(p) => mem.write(p, chunk),
            }
            done += n;
        }
    }

    pub(crate) fn mc_read_dwords(&mut self, mem: &mut dyn BusMemory, addr: u32, count: usize) -> Vec<u32> {
        let mut bytes = vec![0; count * 4];
        self.mc_read(mem, addr, &mut bytes);
        bytes.as_chunks::<4>().0.iter().map(|c| u32::from_le_bytes(*c)).collect()
    }

    pub(crate) fn mc_write_dword(&mut self, mem: &mut dyn BusMemory, addr: u32, v: u32) {
        self.mc_write(mem, addr, &v.to_le_bytes());
    }

    /// VRAM offset of a surface at `mc`, or None if the memory controller
    /// sends it to system memory through the AGP aperture or a GART.
    pub(crate) fn surface_vram(&self, mc: u32) -> Option<usize> {
        let within = |v: u32| {
            let (start, end) = location(v);
            (start..=end).contains(&mc)
        };
        let gart = [self.gart_range(), self.pci_gart()].into_iter().flatten().any(|r| r.contains(&mc));
        (within(self.fb_location()) || !(within(self.agp().0) || gart)).then(|| self.vram_of(mc))
    }

    /// Where VRAM sits in the memory controller's space.
    pub(crate) fn fb_location(&self) -> u32 {
        match self.chip {
            Chip::R300 | Chip::Rv370 => self.reg(MC_FB_LOCATION),
            Chip::Rv530 => self.rv530_fb_location(),
        }
    }

    /// VRAM offset of a surface the 2D engine addresses in the memory controller's space.
    pub(crate) fn vram_of(&self, mc: u32) -> usize {
        let (fb, _) = location(self.fb_location());
        mc.wrapping_sub(fb) as usize % self.vram_size()
    }
}
