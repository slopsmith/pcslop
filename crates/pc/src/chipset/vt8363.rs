//! The VIA VT8363A (KT133A) north bridge for Socket A, with its AGP bridge.
//! Register offsets follow its datasheet, preliminary revision 0.1.

use crate::agp::Aperture;
use crate::core::{Core, Rank, Shadow, Smram};
use crate::device::Device;
use crate::smbus::ranks;
use crate::pci::{self, BarKind, CAP_AGP, CAP_PM, ConfigSpace};

/// The first of six bank boundaries, in 16 MiB units.
const BANK_ENDS: usize = 0x5a;
const SHADOW: usize = 0x61;
const SHADOW_CONTROL_3: usize = 0x63;
/// SHADOW_CONTROL_3: A0000-BFFFF reaches RAM.
const SMRAM_OPEN: u8 = 1 << 0;
/// SHADOW_CONTROL_3: not even in SMM.
const SMRAM_OFF: u8 = 1 << 1;
const GART_CONTROL: usize = 0x80;
/// GART_CONTROL: Flush Page TLB.
const FLUSH: u32 = 1 << 7;
const TRANSLATE_CPU: u32 = 1 << 1;
const APERTURE_SIZE: usize = 0x84;
const GATT: usize = 0x88;
const GATT_ENABLE: u32 = 1 << 1;
const AGP: usize = 0xa0;
const AGP_STATUS: usize = 0xa4;
const AGP_COMMAND: usize = 0xa8;
const AGP_CONTROL: usize = 0xac;
const AGP_MISC: usize = 0xae;
const STRAPS: usize = 0xb3;
const POWER: usize = 0xc0;

/// The host bridge, 1106:0305. `straps` is the CPU's clock multiplier as its pins encode it.
pub(crate) fn host_bridge(straps: u8) -> ConfigSpace {
    let mut c = ConfigSpace::new(0x1106, 0x0305, 0x06_00_00, 0x03, 0x00);
    c.set16(0x04, 0x0006);
    c.set16(0x06, 0x0210);
    c.writable[0x2c..0x30].fill(0xff);
    c.add_bar(0, BarKind::MemPrefetch, 1 << 20);
    c.data[0x52] = 0x70;
    c.data[0x58] = 0x40;
    c.data[BANK_ENDS..BANK_ENDS + 6].fill(0x01);
    c.data[0x64..0x67].fill(0xec);
    c.data[0x6b] = 0x01;
    c.data[AGP_CONTROL + 1] = 0x02;
    c.data[0xb0] = 0x80;
    c.data[0xb1] = 0x63;
    c.data[STRAPS] = straps << 3;
    c.lock(STRAPS, 1);
    c.add_capability(POWER, CAP_PM);
    c.data[POWER + 2] = 0x02;
    c.lock(POWER, 8);
    let agp = c.add_capability(AGP, CAP_AGP);
    c.data[agp + 2] = 0x20;
    c.lock(AGP, 8);
    c.set_mask32(AGP_COMMAND, 0x0000_0337);
    update(&mut c);
    c
}

/// The PCI-to-AGP bridge, 1106:8305.
pub(crate) fn agp_bridge() -> ConfigSpace {
    let mut c = pci::i440bx_agp_bridge();
    c.set32(0x00, 0x8305_1106);
    c.data[0x08] = 0;
    c.set16(0x04, 0x0007);
    c.set16(0x06, 0x0230);
    c.set16(0x1e, 0);
    c.data[pci::BRIDGE_CONTROL] = 0;
    c.writable[pci::BRIDGE_CONTROL] = 0x0c;
    c.data[0x45] = 0x72;
    c.writable[0x40..0x48].fill(0xff);
    c.data[0x80] = CAP_PM;
    c.data[0x34] = 0x80;
    c.data[0x82] = 0x02;
    c
}

/// Has the aperture base and the AGP status follow the registers that shape them.
fn update(c: &mut ConfigSpace) {
    let mask = 0xf000_0000 | (c.data[APERTURE_SIZE] as u32) << 20;
    c.set_mask32(0x10, mask);
    let v = c.read(0x10, 4);
    c.set32(0x10, v & mask | 8);
    let double_rate = (c.data[AGP_CONTROL] >> 3 & 1) << 1;
    let quad_rate_and_fast_writes = c.data[AGP_MISC] & 0x34;
    c.set32(AGP_STATUS, 0x1f00_0201 | (double_rate | quad_rate_and_fast_writes) as u32);
}

/// Each register has two bits for each of four 16 KiB chunks from C0000 on, then for the 64 KiB at E0000 and F0000.
fn shadow(regs: &[u8]) -> [Shadow; 16] {
    std::array::from_fn(|chunk| {
        let bits = match chunk {
            0..=7 => regs[chunk / 4] >> (2 * (chunk % 4)),
            8..=11 => regs[2] >> 6,
            _ => regs[2] >> 4,
        };
        Shadow { read_ram: bits & 2 != 0, write_ram: bits & 1 != 0 }
    })
}

/// The size of each of the six ranks. A DIMM slot has two.
fn rank_sizes(memory: &[u32]) -> [u32; 6] {
    std::array::from_fn(|rank| {
        let (size, count) = memory.get(rank / 2).map_or((0, 0), |&mib| ranks(mib));
        if rank % 2 < count as usize { size } else { 0 }
    })
}

/// Where the ranks are, unless they follow each other without gaps.
fn apart(ends: &[u8], sizes: &[u32; 6]) -> Option<Vec<Rank>> {
    let (mut start, mut ram) = (0, 0);
    let mut found = Vec::new();
    for (&end, &size) in ends.iter().zip(sizes) {
        let end = (end as u32) << 24;
        if size != 0 && end > start {
            found.push(Rank { start, end, ram, size });
        }
        start = start.max(end);
        ram += size;
    }
    found.iter().any(|r| r.start != r.ram).then_some(found)
}

pub(crate) struct NorthBridge {
    ranks: [u32; 6],
    function: usize,
    agp_bridge: usize,
    straps: u8,
}

impl NorthBridge {
    pub fn new(function: usize, agp_bridge: usize, straps: u8, memory: &[u32]) -> NorthBridge {
        NorthBridge { ranks: rank_sizes(memory), function, agp_bridge, straps }
    }

    fn follow_registers(&self, core: &mut Core) {
        let host = core.pci.cfg(self.function);
        let shadow = shadow(&host.data[SHADOW..SHADOW + 3]);
        let control = host.data[SHADOW_CONTROL_3];
        let smram = Smram { enabled: control & SMRAM_OFF == 0, open: control & SMRAM_OPEN != 0 };
        let gart = host.read(GART_CONTROL, 4);
        let gatt = host.read(GATT, 4);
        let size = (0x100 - host.data[APERTURE_SIZE] as u32) << 20;
        let on = gatt & GATT_ENABLE != 0 && gart & TRANSLATE_CPU != 0;
        // A GATT entry is a bare page address.
        let aperture = host.mem_bar(0).filter(|_| on).map(|base| Aperture { base, size, attbase: gatt & !0xfff, valid: 0 });
        core.ranks = apart(&core.pci.cfg(self.function).data[BANK_ENDS..BANK_ENDS + 6], &self.ranks);
        core.set_shadow(shadow);
        core.smram = smram;
        core.aperture = aperture;
        core.gtlb = gart & FLUSH == 0;
        core.gtlb_epoch += 1;
    }
}

impl Device for NorthBridge {
    fn name(&self) -> &'static str {
        "VT8363A"
    }

    fn config_written(&mut self, core: &mut Core) {
        update(core.pci.cfg_mut(self.function));
        self.follow_registers(core);
    }

    fn reset(&mut self, core: &mut Core) {
        *core.pci.cfg_mut(self.function) = host_bridge(self.straps);
        *core.pci.cfg_mut(self.agp_bridge) = agp_bridge();
        self.follow_registers(core);
    }

    fn loaded(&mut self, core: &mut Core) {
        update(core.pci.cfg_mut(self.function));
        self.follow_registers(core);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranks_are_apart_only_while_the_bios_sizes_them() {
        const M: u32 = 1 << 20;
        let sizes = rank_sizes(&[128, 512]);
        assert_eq!(sizes, [128 * M, 0, 256 * M, 256 * M, 0, 0]);
        assert_eq!(apart(&[1; 6], &sizes), None);
        assert_eq!(apart(&[8, 8, 24, 40, 40, 40], &sizes), None);
        let probing = apart(&[0x20, 0x40, 0x60, 0x80, 0xa0, 0xc0], &sizes).unwrap();
        assert_eq!(probing[1], Rank { start: 1024 * M, end: 1536 * M, ram: 128 * M, size: 256 * M });
        assert_eq!(probing.len(), 3);
    }

    #[test]
    fn shadow_bits_cover_16_kib_below_e0000_and_64_kib_above() {
        let s = shadow(&[0b10, 0b01 << 6, 0b11 << 4]);
        let ram = |c: usize| (s[c].read_ram, s[c].write_ram);
        assert_eq!((ram(0), ram(1), ram(7)), ((true, false), (false, false), (false, true)));
        assert_eq!((ram(8), ram(11), ram(12), ram(15)), ((false, false), (false, false), (true, true), (true, true)));
    }

    #[test]
    fn the_aperture_size_shapes_its_base_register() {
        let mut c = host_bridge(0);
        c.data[APERTURE_SIZE] = 0xc0;
        update(&mut c);
        c.write(0x10, 4, 0xffff_ffff);
        assert_eq!(c.read(0x10, 4), 0xfc00_0008);
    }

    #[test]
    fn agp_4x_shows_once_the_bios_allows_it() {
        let mut c = host_bridge(0);
        assert_eq!(c.read(AGP_STATUS, 4), 0x1f00_0201);
        c.write(AGP_CONTROL, 1, 0x08);
        c.write(AGP_MISC, 1, 0x14);
        update(&mut c);
        assert_eq!(c.read(AGP_STATUS, 4), 0x1f00_0217);
        assert_eq!((c.capability(CAP_AGP), c.capability(CAP_PM)), (Some(AGP), Some(POWER)));
    }
}
