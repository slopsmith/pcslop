//! The Intel 82865PE memory controller hub (datasheet 252523). Its host
//! bridge and AGP bridge work like the 82845's, but the row boundaries are
//! memory-mapped registers of a function that starts out hidden.

use snapshot::{Reader, Result, Writer};

use crate::chipset::i845;
use crate::core::Core;
use crate::device::{Claims, Device, Mmio, bytes_le};
use crate::pci::{BarKind, Bdf, CAP_VENDOR, ConfigSpace, bx};
use crate::pci_bus::PciBus;

pub(crate) const OVERFLOW_DEVICE: u8 = 6;

const FPLLCONT: usize = 0x60;
const TOUD: usize = 0xc4;
const MCHCFG: usize = 0xc6;
const CAPREG: usize = 0xe4;
/// Shows the function with the memory-mapped registers. The datasheet leaves
/// it out; Linux's i82875p_edac.c, by Thayne Harbaugh, sets it.
const SHOW: usize = 0xf4;
const SHOW_OVERFLOW: u8 = 1 << 1;

/// The front side bus as the CPU's BSEL pins strap it, in MCHCFG bits 1:0.
#[derive(Clone, Copy)]
pub(crate) enum Fsb {
    Mt400 = 0,
    Mt533 = 1,
    Mt800 = 2,
}

fn host_bridge(ram_bytes: u32, fsb: Fsb) -> ConfigSpace {
    const AGP: u8 = 1 << 3;
    const IOQ_12_DEEP: u8 = 1 << 2;
    let mut c = i845::config_space(ram_bytes);
    c.set16(0x02, 0x2570);
    c.data[0x08] = 0x02;
    c.set32(FPLLCONT, 0);
    c.data[bx::ACAPID + 2] = 0x30;
    c.set16(TOUD, 0x0400);
    c.data[MCHCFG] = AGP | IOQ_12_DEEP | fsb as u8;
    c.writable[MCHCFG] = 1 << 5;
    c.writable[0xc8..0xca].fill(0);
    c.add_capability(CAPREG, CAP_VENDOR);
    c.data[CAPREG + 2..CAPREG + 6].copy_from_slice(&[0x06, 0x01, 0x00, 0x00]);
    c.lock(CAPREG, 6);
    c
}

/// The PCI-to-AGP bridge, 8086:2571.
pub(crate) fn agp_bridge() -> ConfigSpace {
    let mut c = i845::agp_bridge();
    c.set16(0x02, 0x2571);
    c.data[0x08] = 0x02;
    c.data[0x06] = 0xa0;
    c
}

pub(crate) struct Mch {
    function: usize,
    agp_bridge: usize,
    fsb: Fsb,
}

impl Mch {
    /// The host bridge at index `function`, and its configuration.
    pub fn new(ram_bytes: u32, fsb: Fsb, agp_bridge: usize) -> (ConfigSpace, impl FnOnce(usize) -> Mch) {
        (host_bridge(ram_bytes, fsb), move |function| Mch { function, agp_bridge, fsb })
    }

    fn follow_registers(&self, core: &mut Core) {
        i845::follow_registers(self.function, core);
        let shown = core.pci.cfg(self.function).data[SHOW] & SHOW_OVERFLOW != 0;
        core.pci.set_hidden(Bdf::new(0, OVERFLOW_DEVICE, 0), !shown);
    }
}

impl Device for Mch {
    fn name(&self) -> &'static str {
        "82865PE MCH"
    }

    fn config_written(&mut self, core: &mut Core) {
        self.follow_registers(core);
    }

    fn reset(&mut self, core: &mut Core) {
        *core.pci.cfg_mut(self.function) = host_bridge(core.mem.ram.len() as u32, self.fsb);
        *core.pci.cfg_mut(self.agp_bridge) = agp_bridge();
        self.follow_registers(core);
    }

    fn loaded(&mut self, core: &mut Core) {
        self.follow_registers(core);
    }
}

const DRAM_LEN: usize = 0x1000;
const ROWS: usize = 8;
const DRC: usize = 0x68;
/// The overflow function's own registers from 0x40 on are undocumented.
/// ASUS's BIOS changes a strap at 0xC1, sets and clears this bit, and halts
/// until the CPU comes out of reset with the strap in effect.
const CPU_RESET: usize = 0x42;
const RESET_CPU: u8 = 1 << 7;

/// The overflow function, 8086:2576, with the DRAM controller's registers.
pub(crate) fn overflow() -> ConfigSpace {
    let mut c = ConfigSpace::new(0x8086, 0x2576, 0x08_80_00, 0x02, 0x00);
    c.set16(0x06, 0x0080);
    c.writable[0x2c..0x30].fill(0xff);
    c.add_bar(0, BarKind::Mem, DRAM_LEN as u32);
    c
}

/// The DRAM controller's registers. The memory answers however firmware sets them.
pub(crate) struct DramController {
    function: usize,
    regs: Vec<u8>,
}

impl DramController {
    pub fn new(function: usize) -> DramController {
        let mut regs = vec![0; DRAM_LEN];
        regs[..ROWS].fill(1);
        regs[DRC] = 1;
        regs[DRC + 2] = 1;
        DramController { function, regs }
    }
}

impl Device for DramController {
    fn name(&self) -> &'static str {
        "82865PE DRAM controller"
    }

    fn config_written(&mut self, core: &mut Core) {
        core.cpu_reset_armed |= core.pci.cfg(self.function).data[CPU_RESET] & RESET_CPU != 0;
    }

    fn claims(&self, pci: &PciBus, c: &mut Claims) {
        c.mem_bar(pci, self.function, 0);
    }

    fn mmio_read(&mut self, at: Mmio, _core: &mut Core) -> u32 {
        bytes_le(at.size, |i| self.regs.get(at.off as usize + i).copied().unwrap_or(0))
    }

    fn mmio_write(&mut self, at: Mmio, v: u32, _core: &mut Core) {
        for (i, r) in self.regs[at.off as usize..].iter_mut().take(at.size as usize).enumerate() {
            *r = (v >> (8 * i)) as u8;
        }
    }

    fn reset(&mut self, core: &mut Core) {
        *core.pci.cfg_mut(self.function) = overflow();
        *self = DramController::new(self.function);
    }

    fn schema(&self) -> u64 {
        snapshot::fnv(b"82865PE DRAM controller")
    }

    fn save(&mut self, w: &mut Writer) {
        w.blob(&self.regs);
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        self.regs.copy_from_slice(r.blob()?);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_host_bridge_lists_its_capabilities_and_shows_the_strapped_bus() {
        let c = host_bridge(256 << 20, Fsb::Mt533);
        assert_eq!((c.data[0x34], c.data[CAPREG], c.data[CAPREG + 1]), (0xe4, 0x09, 0xa0));
        assert_eq!(c.data[bx::ACAPID + 1], 0);
        assert_eq!(c.data[MCHCFG] & 3, 1);
        assert_eq!([Fsb::Mt400, Fsb::Mt800].map(|f| host_bridge(256 << 20, f).data[MCHCFG] & 3), [0, 2]);
    }
}
