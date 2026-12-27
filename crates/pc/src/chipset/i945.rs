//! The Intel 945GT memory controller hub (Mobile Intel 945 Express datasheet
//! 309219) with its PCI Express x16 root port. The internal graphics are
//! left out, as if firmware had switched them off.

use std::ops::Range;

use snapshot::{Reader, Result, Writer};

use crate::core::{Core, Smram, shadow_from_pam};
use crate::device::{Claims, Device, Mmio, bytes_le};
use crate::pci::{self, Bdf, CAP_MSI, CAP_PCI_EXPRESS, CAP_PM, CAP_SUBSYSTEM, CAP_VENDOR, ConfigSpace, INTERRUPT_PIN};
use crate::pci_bus::{EXTENDED_LEN, PciBus};

pub(crate) const ROOT_PORT: Bdf = Bdf::new(0, 1, 0);

const PCIEXBAR: usize = 0x48;
const DEVEN: usize = 0x54;
/// DEVEN: the root port answers.
const D1EN: u8 = 1 << 1;
const PAM0: usize = 0x90;
const PAM_REGISTERS: usize = 7;
const SMRAM: usize = 0x9d;
const D_OPEN: u8 = 1 << 6;
const G_SMRAME: u8 = 1 << 3;
const ESMRAMC: usize = 0x9e;
const T_EN: u8 = 1;
/// Graphics control: how much memory the built-in graphics take off the top.
const GGC: usize = 0x52;
const TOLUD: usize = 0x9c;
const CAPID: usize = 0xe0;

/// The host bridge, 8086:27A0.
fn host_bridge() -> ConfigSpace {
    let mut c = ConfigSpace::new(0x8086, 0x27a0, 0x06_00_00, REVISION, 0x00);
    c.set16(0x04, 0x0006);
    c.set16(0x06, 0x0090);
    c.writable[0x2c..0x30].fill(0xff);
    for w in WINDOWS {
        c.set_mask32(w.bar, !(w.len - 1) | 1);
    }
    c.set32(PCIEXBAR, 0xe000_0000);
    c.set_mask32(PCIEXBAR, 0xfc00_0007);
    c.set16(GGC, 1 << 1);
    c.data[DEVEN] = D1EN | 1;
    c.writable[DEVEN] = D1EN;
    c.data[TOLUD] = 0x08;
    c.data[SMRAM] = 0x02;
    c.writable[SMRAM] = 0x78;
    c.data[ESMRAMC] = 0x38;
    c.writable[ESMRAMC] = 0x87;
    c.add_capability(CAPID, CAP_VENDOR);
    c.set16(CAPID + 2, 0x0109);
    c.data[CAPID + 7] = 0x50;
    c.lock(CAPID, 9);
    c
}

const REVISION: u8 = 0x03;

/// The x16 root port, 8086:27A1, with a card on its link.
pub(crate) fn root_port() -> ConfigSpace {
    let mut c = pci::express_bridge(0x27a1, REVISION);
    c.data[INTERRUPT_PIN] = 1;
    let e = c.add_capability(0xa0, CAP_PCI_EXPRESS);
    c.set16(e + 2, 0x0141);
    c.set32(e + 0xc, 0x0201_4d01);
    c.set16(e + 0x12, 0x1101);
    c.set16(e + 0x18, 0x01c0);
    c.set16(e + 0x1a, 0x0040);
    c.lock(e + 0x12, 2);
    let msi = c.add_capability(0x90, CAP_MSI);
    c.lock(msi, 2);
    let pm = c.add_capability(0x80, CAP_PM);
    c.set16(pm + 2, 0xc802);
    c.lock(pm, 4);
    c.add_capability(0x88, CAP_SUBSYSTEM);
    c.set32(0x8c, 0x0000_8086);
    c.set32(0xf0, 0x0001_0000);
    c
}

/// PEGSTS: the state of the link in bits 19:16.
const LINK_UP: u32 = 7 << 16;

/// What the root port has beyond the first 256 bytes.
fn root_port_extended() -> Vec<u8> {
    let mut e = vec![0; EXTENDED_LEN];
    for (off, v) in [(0x000, 0x1401_0002u32), (0x004, 1), (0x014, 0x8000_00ff), (0x040, 0x0001_0005), (0x044, 0x0200_0100), (0x114, LINK_UP), (0xd80, 0x0808_0488)] {
        e[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }
    e
}

/// A block of memory-mapped registers and the base address register that places it.
struct Window {
    bar: usize,
    len: u32,
    after_reset: &'static [(usize, u32)],
}

const WINDOWS: [Window; 3] = [
    // The egress port.
    Window {
        bar: 0x40,
        len: 0x1000,
        after_reset: &[
            (0x04, 0x0000_0401),
            (0x08, 0x0000_0001),
            (0x10, 0x0000_0001),
            (0x14, 0x8000_00ff),
            (0x1c, 0x1000_8010),
            (0x20, 0x0108_0000),
            (0x28, 0x0405_0609),
            (0x44, 0x0000_0201),
            (0x50, 0x0100_0000),
            (0x60, 0x0200_0002),
            (0x68, 0x0000_8000),
        ],
    },
    // The memory controller, whose channels are 80h apart.
    Window {
        bar: 0x44,
        len: 0x4000,
        after_reset: &[
            (0x048, 0x8080_0000),
            (0x090, 0x0000_5055),
            (0x110, 0xb960_38f8),
            (0x114, 0x0260_7122),
            (0x118, 0x8000_03ff),
            (0x120, 0x4000_0802),
            (0x164, 0x0000_0020),
            (0x190, 0xb960_38f8),
            (0x194, 0x0260_7122),
            (0x198, 0x8000_03ff),
            (0x1a0, 0x4000_0802),
            (0x1e4, 0x0000_0020),
            (0x218, 0xa400_0000),
            (0x220, 0x0000_0264),
            (0x230, 0x3402_0000),
            (0x2a0, 0x0000_0008),
            (0x2f4, 0x0000_0007),
            (0x2f8, 0x0000_070f),
            (0x36c, 0x0000_00ff),
            (0x3ec, 0x0000_009f),
            (0xc00, FSB_667),
        ],
    },
    // The link to the south bridge, up at four lanes.
    Window {
        bar: 0x4c,
        len: 0x1000,
        after_reset: &[
            (0x00, 0x0401_0002),
            (0x04, 0x0000_0001),
            (0x10, 0x0000_0001),
            (0x14, 0x8000_00ff),
            (0x1c, 0x0000_8001),
            (0x20, 0x0100_0000),
            (0x44, 0x0100_0202),
            (0x84, 0x0001_2c41),
            (0x88, 0x0041_0000),
        ],
    },
];
/// CLKCFG: the front side bus runs at 667 MT/s.
const FSB_667: u32 = 3;

const MEMORY: usize = 1;
/// The channels' registers for timing, and for the fine delay of the receive enable signal.
const DRT1: [usize; 2] = [0x114, 0x194];
const FINE_DELAY: [usize; 2] = [0x340, 0x3c0];
/// The medium delays of both channels, and what the strobes looked like at the end of the delay.
const RCVENMT: usize = 0x2f8;
/// A quarter of a memory clock, in steps of the fine delay.
const QUARTER: i32 = 0x80;
const CLOCK: i32 = 4 * QUARTER;

/// How the data strobes look when the receive enable signal samples them: bit 1 for high, bit 0 for low.
fn strobes(delay: i32, cas_clocks: i32) -> u32 {
    const HIGH: u32 = 2;
    const LOW: u32 = 1;
    /// How far the signals travel after the module starts to answer.
    const FLIGHT: i32 = QUARTER / 2;
    let since_first_edge = delay - cas_clocks * CLOCK - FLIGHT;
    match since_first_edge {
        // The preamble, one clock long.
        t if (-CLOCK..0).contains(&t) => LOW,
        t if t >= 0 => if t % CLOCK < CLOCK / 2 { HIGH } else { LOW },
        _ => 0,
    }
}

pub(crate) struct Mch {
    function: usize,
    root_port: usize,
    windows: [Vec<u8>; 3],
}

impl Mch {
    /// The host bridge's configuration, and what makes its device once the bus gave it an index.
    pub fn new(root_port: usize) -> (ConfigSpace, impl FnOnce(usize) -> Mch) {
        (host_bridge(), move |function| Mch::at(function, root_port))
    }

    fn at(function: usize, root_port: usize) -> Mch {
        let windows = WINDOWS.map(|w| {
            let mut regs = vec![0; w.len as usize];
            for &(off, v) in w.after_reset {
                regs[off..off + 4].copy_from_slice(&v.to_le_bytes());
            }
            regs
        });
        Mch { function, root_port, windows }
    }

    fn memory(&self, off: usize) -> u32 {
        u32::from_le_bytes(self.windows[MEMORY][off..off + 4].try_into().unwrap())
    }

    /// The answer of both channels in RCVENMT's bits 19:16, which firmware
    /// searches for the edges that its reads have to line up with.
    fn sample_strobes(&self) -> u32 {
        let medium = self.memory(RCVENMT);
        let sample = |ch: usize| {
            let timing = self.memory(DRT1[ch]);
            let quarters = (timing >> 24 & 0xf) << 2 | medium >> (2 - 2 * ch) & 3;
            let cas = 5 - (timing >> 8 & 3) as i32;
            strobes(quarters as i32 * QUARTER + self.windows[MEMORY][FINE_DELAY[ch]] as i32, cas)
        };
        sample(0) << 16 | sample(1) << 18
    }

    fn follow_registers(&self, core: &mut Core) {
        let host = core.pci.cfg(self.function);
        let shadow = shadow_from_pam(&host.data[PAM0..PAM0 + PAM_REGISTERS]);
        let smram = Smram { enabled: host.data[SMRAM] & G_SMRAME != 0, open: host.data[SMRAM] & D_OPEN != 0 };
        let window = host.read(PCIEXBAR, 4);
        let len = 0x1000_0000u32 >> (window >> 1 & 3).min(2);
        let shown = host.data[DEVEN] & D1EN != 0;
        let tseg = tseg(host, core.mem.ram.len() as u32);
        core.pci.window = (window & 1 != 0).then_some((window & !(len - 1), len));
        core.pci.set_hidden(ROOT_PORT, !shown);
        core.set_shadow(shadow);
        core.set_smram(smram, tseg);
    }
}

/// The RAM below the built-in graphics' that ESMRAMC reserves for system management mode.
fn tseg(host: &ConfigSpace, ram: u32) -> Range<u32> {
    if host.data[SMRAM] & G_SMRAME == 0 || host.data[ESMRAMC] & T_EN == 0 {
        return 0..0;
    }
    let stolen = [0u32, 1, 4, 8, 16, 32, 48, 64][(host.data[GGC] >> 4 & 7) as usize] << 20;
    let size = [1u32, 2, 8, 1][(host.data[ESMRAMC] >> 1 & 3) as usize] << 20;
    let end = ((host.data[TOLUD] as u32 & 0xf8) << 24).saturating_sub(stolen);
    if end > ram || end < size { 0..0 } else { end - size..end }
}

/// `PCSLOP_MCH_TRACE` logs accesses to the memory-mapped registers.
fn trace(what: &str, at: Mmio, v: u32) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *ON.get_or_init(|| std::env::var_os("PCSLOP_MCH_TRACE").is_some_and(|v| !v.is_empty())) {
        eprintln!("mch: {what} {} {:03x}.{} {v:08x}", ["ep", "mch", "dmi"][at.region as usize], at.off, at.size);
    }
}

impl Device for Mch {
    fn name(&self) -> &'static str {
        "945GT MCH"
    }

    fn claims(&self, pci: &PciBus, c: &mut Claims) {
        for (region, w) in WINDOWS.iter().enumerate() {
            let base = pci.cfg(self.function).read(w.bar, 4);
            if base & 1 != 0 {
                c.mem(region as u8, base & !1, w.len);
            }
        }
    }

    fn mmio_read(&mut self, at: Mmio, _core: &mut Core) -> u32 {
        if at.region as usize == MEMORY && (RCVENMT..RCVENMT + 4).contains(&(at.off as usize)) {
            let v = self.memory(RCVENMT) & !(0xf << 16) | self.sample_strobes();
            self.windows[MEMORY][RCVENMT..RCVENMT + 4].copy_from_slice(&v.to_le_bytes());
        }
        let regs = &self.windows[at.region as usize];
        let v = bytes_le(at.size, |i| regs.get(at.off as usize + i).copied().unwrap_or(0));
        trace("read", at, v);
        v
    }

    fn mmio_write(&mut self, at: Mmio, v: u32, _core: &mut Core) {
        trace("write", at, v);
        let regs = &mut self.windows[at.region as usize];
        for (i, r) in regs[at.off as usize..].iter_mut().take(at.size as usize).enumerate() {
            *r = (v >> (8 * i)) as u8;
        }
    }

    fn config_written(&mut self, core: &mut Core) {
        self.follow_registers(core);
    }

    fn reset(&mut self, core: &mut Core) {
        *core.pci.cfg_mut(self.function) = host_bridge();
        *core.pci.cfg_mut(self.root_port) = root_port();
        core.pci.functions_mut()[self.root_port].extended = root_port_extended();
        *self = Mch::at(self.function, self.root_port);
        self.follow_registers(core);
    }

    fn loaded(&mut self, core: &mut Core) {
        self.follow_registers(core);
    }

    fn schema(&self) -> u64 {
        snapshot::fnv(b"945GT MCH")
    }

    fn save(&mut self, w: &mut Writer) {
        for regs in &self.windows {
            w.blob(regs);
        }
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        for regs in &mut self.windows {
            regs.copy_from_slice(r.blob()?);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tseg_ends_where_the_built_in_graphics_start() {
        let mut c = host_bridge();
        c.data[TOLUD] = 0x20;
        c.data[SMRAM] |= G_SMRAME;
        assert_eq!(tseg(&c, 512 << 20), 0..0);
        c.data[ESMRAMC] |= T_EN;
        assert_eq!(tseg(&c, 512 << 20), 0x1ff0_0000..0x2000_0000);
        c.set16(GGC, 3 << 4);
        c.data[ESMRAMC] |= 1 << 1;
        assert_eq!(tseg(&c, 512 << 20), 0x1f60_0000..0x1f80_0000);
    }

    #[test]
    fn the_strobes_start_with_a_low_preamble_and_then_toggle_every_half_clock() {
        let at = |quarters: i32| strobes(quarters * QUARTER + QUARTER / 2, 5);
        assert_eq!([15, 16, 19, 20, 21, 22, 23, 24].map(at), [0, 1, 1, 2, 2, 1, 1, 2]);
    }

    #[test]
    fn each_channel_reads_its_own_delay() {
        let mut m = Mch::at(0, 1);
        let mut set = |off: usize, v: u32| m.windows[MEMORY][off..off + 4].copy_from_slice(&v.to_le_bytes());
        set(DRT1[0], 5 << 24);
        set(DRT1[1], 5 << 24 | 1 << 8);
        set(RCVENMT, 3 << 2);
        set(FINE_DELAY[1], 0x40);
        assert_eq!(m.sample_strobes() >> 16, 0b1001);
    }
}
