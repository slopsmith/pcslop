//! Model-specific registers that keep what is written to them, with nothing
//! acting on it: the MTRRs, machine check banks, performance counters, the
//! P6's L2 cache interface, the Pentium 4's thermal monitor and the K7's and
//! K8's configuration registers.

use crate::bus::{LegacyMemory, Routing};
use crate::cpuid::{self, Model};

const EBL_CR_POWERON: u32 = 0x2a;
/// The core ratio to take up on the next reset, next to EBC_FREQUENCY_ID.
const EBC_RATIO: u32 = 0x2d;
/// EBC_SOFT_POWERON: which checks the bus interface makes.
const EBC_SOFT_POWERON: u32 = 0x2b;
const MTRR_CAP: u32 = 0xfe;
/// Eight variable ranges, fixed ranges and write-combining.
const MTRR_CAP_VALUE: u64 = 0x508;
const BBL_CR_CTL: u32 = 0x119;
/// BBL_CR_CTL: the processor serial number is off until the next reset.
const PSN_OFF: u64 = 1 << 21;
const MCG_CAP: u32 = 0x179;
/// EBL_CR_POWERON on a P6: the bus ratio and frequency, which the board straps.
const STRAPS: u64 = 0x0bcc_0000;

/// First and last register of each block, by who has it.
const EVERY_MODEL: &[(u32, u32)] = &[(0x200, 0x20f), (0x250, 0x250), (0x258, 0x259), (0x268, 0x26f), (0x2ff, 0x2ff)];
const PENTIUM4: &[(u32, u32)] = &[(EBL_CR_POWERON, EBL_CR_POWERON), (EBC_RATIO, EBC_RATIO), (0x19a, 0x19d)];
/// The four machine check banks with IA32_MCG_STATUS, the state they save, and IA32_DS_AREA.
const PENTIUM4_HT: &[(u32, u32)] = &[
    (EBL_CR_POWERON, EBC_SOFT_POWERON),
    (EBC_RATIO, EBC_RATIO),
    (0x19a, 0x19d),
    (0x17a, 0x17a),
    (0x180, 0x18b),
    (0x400, 0x40f),
    (0x600, 0x600),
];
const P6: &[(u32, u32)] = &[
    (EBL_CR_POWERON, EBL_CR_POWERON),
    (0x88, 0x8a),
    (0xc1, 0xc2),
    (0x116, 0x11b),
    (0x11e, 0x11e),
    (0x17a, 0x17b),
    (0x186, 0x187),
    (0x1e0, 0x1e0),
    (0x400, 0x413),
];

const PERF_STATUS: u32 = 0x198;
const PERF_CTL: u32 = 0x199;
pub const MISC_ENABLE: u32 = 0x1a0;
const FSB_FREQ: u32 = 0xcd;
/// Its name and address are from coreboot's cpu/intel/model_6ex.
const PIC_SENS_CFG: u32 = 0x1aa;
/// SDM volume 4, "MSRs in Intel Core Solo and Intel Core Duo Processors". It
/// leaves 0x194 out, but the iMac4,1's firmware saves it for a wake-up.
const CORE_DUO: &[(u32, u32)] = &[
    (EBL_CR_POWERON, EBL_CR_POWERON),
    (0x3a, 0x3a),
    (0x40, 0x47),
    (0xaa, 0xaa),
    (0xc1, 0xc2),
    (0xe2, 0xe4),
    (0xe7, 0xe8),
    (0xee, 0xee),
    (0x119, 0x119),
    (0x11e, 0x11e),
    (0x17a, 0x17a),
    (0x186, 0x187),
    (0x194, 0x194),
    (PERF_CTL, 0x19d),
    (MISC_ENABLE, MISC_ENABLE),
    (PIC_SENS_CFG, PIC_SENS_CFG),
    (0x1c9, 0x1c9),
    (0x345, 0x345),
    (0x400, 0x417),
    (0x600, 0x600),
];

pub const EFER: u32 = 0xc000_0080;
/// EFER: SYSCALL and SYSRET work.
pub const SCE: u64 = 1;
/// EFER: page table entries can forbid execution.
pub const NXE: u64 = 1 << 11;
/// EFER: FXSAVE and FXRSTOR skip the XMM registers, in long mode only.
pub const FFXSE: u64 = 1 << 14;
/// EFER: long mode goes on with paging.
pub const LME: u64 = 1 << 8;
/// EFER: long mode is on. Read-only.
pub const LMA: u64 = 1 << 10;
pub const STAR: u32 = 0xc000_0081;
/// Where SYSCALL goes from 64-bit code.
pub const LSTAR: u32 = 0xc000_0082;
/// Where it goes from compatibility mode.
pub const CSTAR: u32 = 0xc000_0083;
/// The flags that SYSCALL clears in long mode.
pub const SFMASK: u32 = 0xc000_0084;
pub const FS_BASE: u32 = 0xc000_0100;
pub const GS_BASE: u32 = 0xc000_0101;
pub const KERNEL_GS_BASE: u32 = 0xc000_0102;
pub const SMM_BASE: u32 = 0xc001_0111;
const SMM_MASK: u32 = 0xc001_0113;
/// SMM_MASK: A0000-BFFFF is SMM's own memory.
const ASEG_VALID: u64 = 1 << 0;
const SYSCFG: u32 = 0xc001_0010;
/// SYSCFG: the fixed-range MTRRs' RdMem and WrMem bits have effect.
const FIXED_DRAM_ENABLE: u64 = 1 << 18;
/// SYSCFG: software sees and changes those bits.
const FIXED_DRAM_MODIFY: u64 = 1 << 19;
const MTRR_DEF_TYPE: u32 = 0x2ff;
/// MTRR_DEF_TYPE: the fixed ranges and all of the MTRRs have effect.
const FIXED_ON: u64 = 1 << 10;
const MTRRS_ON: u64 = 1 << 11;
const WRITE_BACK: u64 = 6;
/// In a variable MTRR's mask register.
const RANGE_ON: u64 = 1 << 11;
const FIXED_MTRRS: std::ops::RangeInclusive<u32> = 0x250..=0x26f;
/// Those two bits in each of a fixed-range MTRR's bytes.
const RD_MEM: u64 = 0x1010_1010_1010_1010;
const WR_MEM: u64 = 0x0808_0808_0808_0808;
/// The CPU's name in CPUID leaves 0x80000002 to 0x80000004, which the BIOS writes.
const NAME: u32 = 0xc001_0030;
/// Up to TOP_MEM2: event counters, SYSCFG, HWCR, the I/O ranges and the top of
/// memory. The last block holds the cache and bus units' configuration.
const K7: &[(u32, u32)] = &[
    (0x17a, 0x17b),
    (0x400, 0x40f),
    (EFER, STAR),
    (0xc001_0000, 0xc001_0007),
    (0xc001_0010, 0xc001_0010),
    (0xc001_0015, 0xc001_001d),
    (NAME, NAME + 5),
    (0xc001_0112, 0xc001_0113),
    (0xc001_1020, 0xc001_1023),
];
/// BIOS and Kernel Developer's Guide 26094, tables 81 and 82. It leaves the last block out.
const K8: &[(u32, u32)] = &[
    (0x17a, 0x17b),
    (0x400, 0x413),
    (EFER, STAR),
    (0xc001_0000, 0xc001_0007),
    (SYSCFG, SYSCFG),
    (0xc001_0015, 0xc001_001f),
    (NAME, NAME + 5),
    (FIDVID_CTL, FIDVID_CTL),
    (0xc001_0044, 0xc001_0048),
    (0xc001_0050, 0xc001_0055),
    (0xc001_0112, 0xc001_0113),
    (FEATURES, EXTENDED_FEATURES),
    (0xc001_100d, 0xc001_100d),
    (0xc001_1020, 0xc001_1023),
];
/// The same with the registers of 64-bit system calls.
const K8_LONG_MODE: &[(u32, u32)] = &[(LSTAR, SFMASK)];
/// What CPUID leaf 1 returns in EDX (low half) and ECX. The BIOS can change it.
const FEATURES: u32 = 0xc001_1004;
/// The same for leaf 0x80000001.
const EXTENDED_FEATURES: u32 = 0xc001_1005;
const FIDVID_CTL: u32 = 0xc001_0041;
const FIDVID_STATUS: u32 = 0xc001_0042;
/// Loads the microcode update whose address is written.
pub const PATCH_LOADER: u32 = 0xc001_0020;
const K7_NAME: &[u8; 48] = b"AMD Athlon(tm) Processor\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0";

/// What a register holds after a reset.
fn reset_value(model: Model, msr: u32) -> u64 {
    match msr {
        NAME..=0xc001_0035 => {
            let at = (msr - NAME) as usize * 8;
            u64::from_le_bytes(K7_NAME[at..at + 8].try_into().unwrap())
        }
        FEATURES | EXTENDED_FEATURES => {
            let leaf = if msr == FEATURES { 1 } else { 0x8000_0001 };
            let [_, _, c, d] = cpuid::cpuid(model, leaf, 0);
            (c as u64) << 32 | (d | cpuid::edx::APIC) as u64
        }
        PERF_CTL => cpuid::CORE_DUO_FASTEST,
        MISC_ENABLE => cpuid::CORE_DUO_MISC_ENABLE,
        _ => 0,
    }
}

const STORED: usize = 112;

fn slot(model: Model, msr: u32) -> Option<usize> {
    let own = match model {
        Model::Pentium4 | Model::Pentium4Fsb400 => PENTIUM4,
        Model::Pentium4Ht => PENTIUM4_HT,
        Model::Celeron | Model::PentiumII | Model::PentiumIII | Model::PentiumIIIFsb133 | Model::XboxPentiumIII => P6,
        Model::Core2 => &[],
        Model::CoreDuo => CORE_DUO,
        Model::Athlon | Model::AthlonXp => K7,
        Model::Sempron | Model::Athlon64 => K8,
    };
    let long_mode = if model.long_mode() { K8_LONG_MODE } else { &[] };
    let mut at = 0;
    for &(first, last) in EVERY_MODEL.iter().chain(own).chain(long_mode) {
        if (first..=last).contains(&msr) {
            return Some(at + (msr - first) as usize);
        }
        at += (last - first + 1) as usize;
    }
    None
}

/// The pages from C0000 to FFFFF that a K8's BIOS uses as RAM before there is
/// any: write-back ones, which live in the cache alone.
fn cache_as_ram(value: impl Fn(u32) -> u64) -> Option<Routing> {
    let on = value(MTRR_DEF_TYPE);
    if on & MTRRS_ON == 0 {
        return None;
    }
    let mut pages = 0u128;
    if on & FIXED_ON != 0 {
        for (i, kind) in (0x268..=0x26f).flat_map(|msr| value(msr).to_le_bytes()).enumerate() {
            pages |= ((kind & 7 == WRITE_BACK as u8) as u128) << (0x20 + i);
        }
        return (pages != 0).then_some(Routing { read_ram: pages, write_ram: pages });
    }
    for (base, mask) in (0x200..0x210).step_by(2).map(|msr| (value(msr), value(msr + 1))) {
        if mask & RANGE_ON == 0 || base & 0xff != WRITE_BACK || !(0xc_0000..0x10_0000).contains(&(base & !0xfff)) {
            continue;
        }
        for page in 0x20..0x60 {
            let address = 0xa_0000 + (page << 12);
            pages |= ((address & mask == base & mask & !0xfff) as u128) << page;
        }
    }
    (pages != 0).then_some(Routing { read_ram: pages, write_ram: pages })
}

fn routing(value: impl Fn(u32) -> u64) -> Routing {
    let mut r = Routing::default();
    // 0x259 has a byte for each 16 KiB from A0000 on, and 0x268 on one for each 4 KiB from C0000 on.
    let sixteen = value(0x259).to_le_bytes().into_iter().flat_map(|b| [b; 4]);
    let four = (0x268..=0x26f).flat_map(|msr| value(msr).to_le_bytes());
    for (page, bits) in sixteen.chain(four).enumerate() {
        r.read_ram |= (bits as u128 >> 4 & 1) << page;
        r.write_ram |= (bits as u128 >> 3 & 1) << page;
    }
    r
}

/// The registers' distance from their reset values, by XOR.
#[derive(Clone, Debug, snapshot::Snap)]
pub struct Msrs([u64; STORED]);

impl Default for Msrs {
    fn default() -> Msrs {
        Msrs([0; STORED])
    }
}

impl Msrs {
    pub fn read(&self, model: Model, msr: u32) -> Option<u64> {
        match msr {
            MTRR_CAP => Some(MTRR_CAP_VALUE),
            MCG_CAP => Some(model.mcg_cap()),
            FSB_FREQ if model == Model::CoreDuo => Some(cpuid::CORE_DUO_FSB_FREQ),
            FIDVID_STATUS if model == Model::Sempron => Some(cpuid::SEMPRON_FIDVID_STATUS),
            FIDVID_STATUS if model == Model::Athlon64 => Some(cpuid::ATHLON64_FIDVID_STATUS),
            PERF_STATUS if model == Model::CoreDuo => Some(cpuid::CORE_DUO_PERF_STATUS | self.stored(model, PERF_CTL)? & 0xffff),
            EBL_CR_POWERON if model == Model::CoreDuo => Some(self.stored(model, msr)? | cpuid::CORE_DUO_EBL_CR_POWERON),
            _ => {
                let v = self.stored(model, msr)?;
                let v = if model.amd() && FIXED_MTRRS.contains(&msr) && !self.routing_shown(model) { v & !(RD_MEM | WR_MEM) } else { v };
                Some(if msr == EBL_CR_POWERON { v & !STRAPS | model.bus_straps() } else { v })
            }
        }
    }

    /// False for a register the model does not have, or one that cannot be written.
    pub fn write(&mut self, model: Model, msr: u32, v: u64) -> bool {
        let Some(i) = slot(model, msr) else { return false };
        let mut v = v;
        if model.amd() && FIXED_MTRRS.contains(&msr) && !self.routing_shown(model) {
            v = v & !(RD_MEM | WR_MEM) | self.0[i] & (RD_MEM | WR_MEM);
        }
        self.0[i] = v ^ reset_value(model, msr);
        true
    }

    fn stored(&self, model: Model, msr: u32) -> Option<u64> {
        Some(self.0[slot(model, msr)?] ^ reset_value(model, msr))
    }

    fn routing_shown(&self, model: Model) -> bool {
        self.stored(model, SYSCFG).is_some_and(|v| v & FIXED_DRAM_MODIFY != 0)
    }

    /// What AMD's registers say about memory below 1 MiB. The other models leave that to the chipset.
    pub fn legacy_memory(&self, model: Model) -> LegacyMemory {
        if !model.amd() {
            return LegacyMemory::default();
        }
        let value = |msr| self.stored(model, msr).unwrap_or(0);
        let on = value(SYSCFG) & FIXED_DRAM_ENABLE != 0;
        let (memory, cache) = (on.then(|| routing(value)), if model.k8() { cache_as_ram(value) } else { None });
        let either = |a: Routing, b: Routing| Routing { read_ram: a.read_ram | b.read_ram, write_ram: a.write_ram | b.write_ram };
        let routing = match (memory, cache) {
            (Some(memory), Some(cache)) => Some(either(memory, cache)),
            (memory, cache) => memory.or(cache),
        };
        LegacyMemory { routing, smram: value(SMM_MASK) & ASEG_VALID != 0 }
    }

    /// The part of an AMD CPU's name that CPUID leaf 0x80000002 + `part` returns.
    pub fn brand(&self, model: Model, part: u32) -> [u32; 4] {
        let half = |i| self.read(model, NAME + 2 * part + i).unwrap_or(0);
        let (a, b) = (half(0), half(1));
        [a as u32, (a >> 32) as u32, b as u32, (b >> 32) as u32]
    }

    /// ECX and EDX of CPUID leaf 1 or 0x80000001, for a CPU whose BIOS can change them.
    pub fn features(&self, model: Model, leaf: u32) -> Option<(u32, u32)> {
        let msr = match leaf {
            1 => FEATURES,
            0x8000_0001 => EXTENDED_FEATURES,
            _ => return None,
        };
        self.stored(model, msr).map(|v| ((v >> 32) as u32, v as u32))
    }

    pub fn serial_number_off(&self, model: Model) -> bool {
        self.read(model, BBL_CR_CTL).is_some_and(|v| v & PSN_OFF != 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_k7_routes_low_memory_by_its_fixed_mtrrs() {
        let mut m = Msrs::default();
        let k7 = Model::Athlon;
        assert_eq!(m.legacy_memory(k7), LegacyMemory::default());
        m.write(k7, SYSCFG, FIXED_DRAM_ENABLE | FIXED_DRAM_MODIFY);
        m.write(k7, 0x259, 0x18 << 8);
        m.write(k7, 0x26f, 0x15 << 56);
        m.write(k7, SMM_MASK, ASEG_VALID);
        let on = Routing { read_ram: 0xf0 | 1 << 95, write_ram: 0xf0 };
        assert_eq!(m.legacy_memory(k7), LegacyMemory { routing: Some(on), smram: true });
        m.write(k7, SYSCFG, FIXED_DRAM_ENABLE);
        assert_eq!(m.read(k7, 0x26f), Some(0x05 << 56));
        m.write(k7, 0x26f, 0);
        assert_eq!(m.legacy_memory(k7).routing, Some(on), "software cannot change what it does not see");
    }

    #[test]
    fn every_register_of_every_model_has_its_own_place() {
        for model in [Model::Pentium4, Model::Pentium4Fsb400, Model::Pentium4Ht, Model::PentiumII, Model::PentiumIII, Model::PentiumIIIFsb133, Model::XboxPentiumIII, Model::Celeron, Model::Core2, Model::CoreDuo, Model::Athlon, Model::AthlonXp, Model::Sempron, Model::Athlon64] {
            let slots: Vec<usize> = (0..0x1000).chain(0xc000_0000..0xc000_1000).chain(0xc001_0000..0xc001_2000).filter_map(|m| slot(model, m)).collect();
            let mut unique = slots.clone();
            unique.sort_unstable();
            unique.dedup();
            assert_eq!(unique.len(), slots.len());
            assert!(unique.last().is_some_and(|&s| s < STORED), "{model:?}");
        }
    }

    #[test]
    fn the_k8s_cache_stands_in_for_ram() {
        let mut m = Msrs::default();
        let k8 = Model::Sempron;
        m.write(k8, 0x20a, 0xd_c000 | WRITE_BACK);
        m.write(k8, 0x20b, 0xf_ffff_e000 | RANGE_ON);
        m.write(k8, 0x20c, 0xf_0000 | 5);
        m.write(k8, 0x20d, 0xf_ffff_0000 | RANGE_ON);
        assert_eq!(m.legacy_memory(k8).routing, None);
        m.write(k8, MTRR_DEF_TYPE, MTRRS_ON);
        let pages = 0b11 << 0x3c;
        assert_eq!(m.legacy_memory(k8).routing, Some(Routing { read_ram: pages, write_ram: pages }));
        m.write(k8, MTRR_DEF_TYPE, MTRRS_ON | FIXED_ON);
        assert_eq!(m.legacy_memory(k8).routing, None);
        m.write(k8, 0x269, 6 << 8);
        let page = 1 << 0x29;
        let cached = Some(Routing { read_ram: page, write_ram: page });
        assert_eq!(m.legacy_memory(k8).routing, cached);
        m.write(k8, SYSCFG, FIXED_DRAM_ENABLE);
        assert_eq!(m.legacy_memory(k8).routing, cached, "the cache still has the page");
    }

    #[test]
    fn the_k8s_bios_changes_what_cpuid_says() {
        let mut m = Msrs::default();
        let k8 = Model::Sempron;
        let [_, _, c, d] = cpuid::cpuid(k8, 1, 0);
        assert_eq!(m.features(k8, 1), Some((c, d | cpuid::edx::APIC)));
        let lahf_in_long_mode = m.read(k8, EXTENDED_FEATURES).unwrap() | 1 << 32;
        assert!(m.write(k8, EXTENDED_FEATURES, lahf_in_long_mode));
        assert_eq!(m.features(k8, 0x8000_0001).unwrap().0, 1);
        assert_eq!(m.features(Model::Athlon, 1), None);
    }

    #[test]
    fn the_strapped_bus_ratio_survives_writes() {
        let mut m = Msrs::default();
        assert!(m.write(Model::PentiumIII, EBL_CR_POWERON, u64::MAX));
        let v = m.read(Model::PentiumIII, EBL_CR_POWERON).unwrap();
        assert_eq!(v & STRAPS, Model::PentiumIII.bus_straps());
        assert_ne!(v & !STRAPS, 0);
    }

    #[test]
    fn a_model_has_only_its_own_registers() {
        let mut m = Msrs::default();
        assert!(!m.write(Model::Pentium4, 0x11e, 0));
        assert_eq!(m.read(Model::PentiumII, 0x19a), None);
        assert!(m.write(Model::Pentium4, 0x200, 6));
        assert_eq!(m.read(Model::Pentium4, 0x200), Some(6));
    }

    #[test]
    fn the_bios_names_a_k7() {
        let mut m = Msrs::default();
        let name = |m: &Msrs| (0..3).flat_map(|p| m.brand(Model::AthlonXp, p)).flat_map(u32::to_le_bytes).collect::<Vec<u8>>();
        assert!(name(&m).starts_with(b"AMD Athlon(tm) Processor\0"));
        assert!(m.write(Model::AthlonXp, NAME + 1, u64::from_le_bytes(*b"n(tm) XP")));
        assert_eq!(name(&m)[8..16], *b"n(tm) XP");
    }
}
