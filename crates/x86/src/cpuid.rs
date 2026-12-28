//! CPUID and model-specific registers of the CPU models the guest can see.

use crate::isa::Isa;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Model {
    /// Pentium 4 "Northwood" 2.8 GHz (family 15, model 2, stepping 7).
    #[default]
    Pentium4,
    /// Pentium 4 "Northwood" 2.4 GHz on a 400 MT/s bus (24 x 100 MHz), for
    /// boards like the Intel 845 ones that only run that bus.
    Pentium4Fsb400,
    /// Pentium 4 "Northwood" 3.0C GHz on an 800 MT/s bus with Hyper-Threading (family 15, model 2, stepping 9).
    Pentium4Ht,
    /// Core 2 Duo E6700 "Conroe" (family 6, model 15, stepping 6) at 2.66 GHz,
    /// without long mode, XD, VMX or EIST.
    Core2,
    /// Core Duo T2600 "Yonah" 2.16 GHz on a 667 MT/s bus (family 6, model 14, stepping 8), for Socket M,
    /// without VMX.
    CoreDuo,
    /// Pentium II "Deschutes" 450 MHz on a 100 MHz bus (family 6, model 5, stepping 2).
    PentiumII,
    /// Pentium III "Coppermine" 1 GHz on a 100 MHz bus (family 6, model 8, stepping 6), for Slot 1.
    PentiumIII,
    /// Athlon "Thunderbird" 1.33 GHz on a 266 MT/s bus (family 6, model 4, stepping 4).
    Athlon,
    /// Athlon XP 1800+ "Palomino" 1.53 GHz on a 266 MT/s bus (family 6, model 6, stepping 2).
    AthlonXp,
    /// Athlon 64 3200+ "Newcastle" 2.2 GHz (family 15, model 12, stepping 0), for Socket 754.
    Athlon64,
    /// Sempron 2800+ "Palermo" 1.6 GHz (family 15, model 44, stepping 0), for Socket 754, without long mode.
    Sempron,
    /// Pentium III "Coppermine" 1 GHz on a 133 MHz bus (family 6, model 8, stepping 6), for Socket 370.
    PentiumIIIFsb133,
    /// The Xbox's 733 MHz "Coppermine" on a 133 MHz bus, with 128 KiB of level 2 cache (family 6, model 8, stepping 10).
    XboxPentiumIII,
    /// Celeron "Mendocino" 533 MHz on a 66 MHz bus (family 6, model 6, stepping 5), for Socket 370.
    Celeron,
}

impl Model {
    pub fn signature(self) -> u32 {
        match self {
            Model::Pentium4 | Model::Pentium4Fsb400 => 0x0000_0f27,
            Model::Pentium4Ht => 0x0000_0f29,
            Model::Core2 => 0x0000_06f6,
            Model::CoreDuo => 0x0000_06e8,
            Model::PentiumII => 0x0000_0652,
            Model::Celeron => 0x0000_0665,
            Model::PentiumIII | Model::PentiumIIIFsb133 => 0x0000_0686,
            Model::XboxPentiumIII => 0x0000_068a,
            Model::Athlon => 0x0000_0644,
            Model::AthlonXp => 0x0000_0662,
            Model::Sempron => 0x0002_0fc0,
            Model::Athlon64 => 0x0000_0fc0,
        }
    }

    pub fn tsc_hz(self) -> f64 {
        match self {
            Model::Pentium4 => 2.8e9,
            Model::Pentium4Fsb400 => 2.4e9,
            Model::Pentium4Ht => 3e9,
            Model::Core2 => CORE2_BUS_HZ * CORE2_RATIO as f64,
            Model::CoreDuo => CORE_DUO_RATIO as f64 * 500e6 / 3.0,
            Model::PentiumII => 450e6,
            Model::Celeron => 1.6e9 / 3.0,
            Model::PentiumIII | Model::PentiumIIIFsb133 => 1e9,
            Model::XboxPentiumIII => 2.2e9 / 3.0,
            Model::Athlon => 4.0e9 / 3.0,
            Model::AthlonXp => 4.6e9 / 3.0,
            Model::Sempron => 1.6e9,
            Model::Athlon64 => 2.2e9,
        }
    }

    /// How many logical CPUs one of it has.
    pub fn threads(self) -> usize {
        if matches!(self, Model::Pentium4Ht | Model::CoreDuo) { 2 } else { 1 }
    }

    /// Whether AMD made it.
    pub fn amd(self) -> bool {
        matches!(self, Model::Athlon | Model::AthlonXp) || self.k8()
    }

    /// Whether it has the K8's core and its built-in northbridge.
    pub fn k8(self) -> bool {
        matches!(self, Model::Sempron | Model::Athlon64)
    }

    /// Whether it runs 64-bit code.
    pub fn long_mode(self) -> bool {
        self.isa().runs(Isa::LongMode)
    }

    /// Whether it is an Intel part from the Pentium 4 on.
    pub fn netburst_or_later(self) -> bool {
        matches!(self, Model::Pentium4 | Model::Pentium4Fsb400 | Model::Pentium4Ht | Model::Core2)
    }

    /// Whether it is an Intel family 6 part from before the Pentium 4.
    pub fn p6(self) -> bool {
        matches!(self, Model::Celeron | Model::PentiumII | Model::PentiumIII | Model::PentiumIIIFsb133 | Model::XboxPentiumIII)
    }

    /// The instruction set extensions it has.
    pub fn isa(self) -> Isa {
        const P3: Isa = Isa::Mmx.or(Isa::Sse);
        const P4: Isa = P3.or(Isa::Sse2);
        const K7: Isa = Isa::Mmx.or(Isa::MmxExt).or(Isa::ThreeDNow).or(Isa::ThreeDNowExt).or(Isa::Syscall);
        match self {
            Model::Celeron | Model::PentiumII => Isa::Mmx,
            Model::PentiumIII | Model::PentiumIIIFsb133 | Model::XboxPentiumIII => P3,
            Model::Pentium4 | Model::Pentium4Fsb400 | Model::Pentium4Ht => P4,
            Model::Core2 => P4.or(Isa::Sse3).or(Isa::Ssse3).or(Isa::Cx16).or(Isa::Lahf64),
            Model::CoreDuo => P4.or(Isa::Sse3),
            Model::Athlon => K7,
            Model::AthlonXp => K7.or(Isa::Sse),
            Model::Sempron => K7.or(P4).or(Isa::Sse3),
            Model::Athlon64 => K7.or(P4).or(Isa::LongMode),
        }
    }

    /// The multiplier and bus frequency in MSR_EBL_CR_POWERON on a P6: bits 27
    /// and 25:22 encode the ratio, bits 19:18 hold 0 for a 66 MHz bus, 2 for 100 MHz and 1 for 133 MHz (the
    /// ratio codes are the ones in Linux's speedstep-lib.c, by Dominik
    /// Brodowski).
    pub fn bus_straps(self) -> u64 {
        const BUS_100: u64 = 2 << 18;
        const BUS_133: u64 = 1 << 18;
        match self {
            Model::Celeron => 0x0a << 22,
            Model::PentiumII => 0x06 << 22 | BUS_100,
            Model::PentiumIII => 0x2b << 22 | BUS_100,
            Model::PentiumIIIFsb133 => 0x0d << 22 | BUS_133,
            Model::XboxPentiumIII => 0x04 << 22 | BUS_133,
            _ => 0,
        }
    }

    /// IA32_MCG_CAP: the P6 and the K8 have five machine check banks and MCG_CTL, the K7 four. The Pentium 4 has four
    /// without MCG_CTL, and twelve registers with its state at the check.
    pub fn mcg_cap(self) -> u64 {
        match self {
            Model::Celeron | Model::PentiumII | Model::PentiumIII | Model::PentiumIIIFsb133 | Model::XboxPentiumIII | Model::Sempron | Model::Athlon64 => 0x105,
            Model::Athlon | Model::AthlonXp => 0x104,
            Model::Pentium4Ht => 0x0c_0204,
            Model::CoreDuo => 0x806,
            _ => 0,
        }
    }

    /// How many bits a physical address has.
    pub fn physical_bits(self) -> u32 {
        match cpuid(self, 0x8000_0008, 0)[0] & 0xff {
            _ if self.features_edx() & edx::PAE == 0 => 32,
            0 => 36,
            n => n,
        }
    }

    /// CR4 bits a MOV to CR4 may set.
    pub fn cr4_bits(self) -> u32 {
        use crate::cpu::cr4;
        let base = cr4::VME | cr4::PVI | cr4::TSD | cr4::DE | cr4::PSE | cr4::PGE | cr4::PCE | cr4::OSFXSR | cr4::OSXMMEXCPT;
        match self {
            Model::Pentium4 | Model::Pentium4Fsb400 => base,
            Model::Pentium4Ht | Model::Core2 | Model::CoreDuo | Model::PentiumIII | Model::PentiumIIIFsb133 | Model::XboxPentiumIII | Model::AthlonXp | Model::Sempron | Model::Athlon64 => base | cr4::MCE | cr4::PAE,
            Model::Celeron | Model::PentiumII | Model::Athlon => (base | cr4::MCE | cr4::PAE) & !cr4::OSXMMEXCPT,
        }
    }

    fn features_edx(self) -> u32 {
        match self {
            Model::Pentium4 | Model::Pentium4Fsb400 => FEATURES_EDX,
            Model::Pentium4Ht => PENTIUM4_FEATURES_EDX,
            Model::Core2 => FEATURES_EDX | edx::MCE | edx::PAE,
            Model::CoreDuo => PENTIUM4_FEATURES_EDX & !edx::PSE36,
            Model::Celeron | Model::PentiumII | Model::Athlon => P6_FEATURES_EDX,
            Model::AthlonXp | Model::XboxPentiumIII => P6_FEATURES_EDX | edx::SSE,
            Model::Sempron | Model::Athlon64 => P6_FEATURES_EDX | edx::CLFSH | edx::SSE | edx::SSE2,
            Model::PentiumIII | Model::PentiumIIIFsb133 => P6_FEATURES_EDX | edx::PSN | edx::SSE,
        }
    }

    fn features_ecx(self) -> u32 {
        match self {
            Model::Pentium4Ht => ecx::CNXT_ID | ecx::XTPR,
            Model::Sempron => ecx::SSE3,
            Model::Core2 => ecx::SSE3 | ecx::MONITOR | ecx::SSSE3,
            Model::CoreDuo => ecx::SSE3 | ecx::MONITOR | ecx::EST | ecx::TM2 | ecx::XTPR | ecx::PDCM,
            _ => 0,
        }
    }
}

pub mod ecx {
    pub const SSE3: u32 = 1 << 0;
    pub const MONITOR: u32 = 1 << 3;
    /// Clock ratio and voltage changes.
    pub const EST: u32 = 1 << 7;
    pub const TM2: u32 = 1 << 8;
    pub const SSSE3: u32 = 1 << 9;
    /// The L1 cache's context ID.
    pub const CNXT_ID: u32 = 1 << 10;
    /// xTPR messages can be turned off.
    pub const XTPR: u32 = 1 << 14;
    /// IA32_PERF_CAPABILITIES exists.
    pub const PDCM: u32 = 1 << 15;
}

pub mod edx {
    pub const FPU: u32 = 1 << 0;
    pub const VME: u32 = 1 << 1;
    pub const DE: u32 = 1 << 2;
    pub const PSE: u32 = 1 << 3;
    pub const TSC: u32 = 1 << 4;
    pub const MSR: u32 = 1 << 5;
    pub const PAE: u32 = 1 << 6;
    /// In leaf 0x80000001.
    pub const XD: u32 = 1 << 20;
    pub const MCE: u32 = 1 << 7;
    pub const CX8: u32 = 1 << 8;
    pub const APIC: u32 = 1 << 9;
    pub const SEP: u32 = 1 << 11;
    pub const MTRR: u32 = 1 << 12;
    pub const PGE: u32 = 1 << 13;
    pub const MCA: u32 = 1 << 14;
    pub const CMOV: u32 = 1 << 15;
    pub const PAT: u32 = 1 << 16;
    pub const PSE36: u32 = 1 << 17;
    pub const PSN: u32 = 1 << 18;
    pub const CLFSH: u32 = 1 << 19;
    /// The debug store.
    pub const DS: u32 = 1 << 21;
    /// Thermal monitor and clock modulation registers.
    pub const ACPI: u32 = 1 << 22;
    pub const MMX: u32 = 1 << 23;
    pub const FXSR: u32 = 1 << 24;
    pub const SSE: u32 = 1 << 25;
    pub const SSE2: u32 = 1 << 26;
    /// Self-snooping caches.
    pub const SS: u32 = 1 << 27;
    pub const HTT: u32 = 1 << 28;
    /// The automatic thermal control circuit.
    pub const TM: u32 = 1 << 29;
    pub const PBE: u32 = 1 << 31;
}

/// Bits of leaf 0x80000001 EDX that only AMD has.
mod amd_edx {
    const SYSCALL: u32 = 1 << 11;
    const MMXEXT: u32 = 1 << 22;
    pub const LM: u32 = 1 << 29;
    /// FXSAVE and FXRSTOR can skip the XMM registers, in long mode only.
    pub const FFXSR: u32 = 1 << 25;
    const THREE_D_NOW_EXT: u32 = 1 << 30;
    const THREE_D_NOW: u32 = 1 << 31;
    pub const K7: u32 = SYSCALL | MMXEXT | THREE_D_NOW_EXT | THREE_D_NOW;
}

pub const FEATURES_EDX: u32 = edx::FPU
    | edx::VME
    | edx::DE
    | edx::PSE
    | edx::TSC
    | edx::MSR
    | edx::CX8
    | edx::SEP
    | edx::PGE
    | edx::CMOV
    | edx::PAT
    | edx::CLFSH
    | edx::MMX
    | edx::FXSR
    | edx::SSE
    | edx::SSE2;

const PENTIUM4_FEATURES_EDX: u32 = P6_FEATURES_EDX
    | edx::CLFSH
    | edx::DS
    | edx::ACPI
    | edx::SSE
    | edx::SSE2
    | edx::SS
    | edx::HTT
    | edx::TM
    | edx::PBE;

const P6_FEATURES_EDX: u32 = edx::FPU
    | edx::VME
    | edx::DE
    | edx::PSE
    | edx::TSC
    | edx::MSR
    | edx::PAE
    | edx::MCE
    | edx::CX8
    | edx::SEP
    | edx::MTRR
    | edx::PGE
    | edx::MCA
    | edx::CMOV
    | edx::PAT
    | edx::PSE36
    | edx::MMX
    | edx::FXSR;

impl Model {
    /// IA32_PLATFORM_ID: bits 52:50 say which socket the part is for, and so
    /// which microcode updates it takes. Bit 28 marks a mobile part.
    pub fn platform_id(self) -> u64 {
        match self {
            Model::Pentium4 | Model::Pentium4Fsb400 | Model::Pentium4Ht => 2 << 50,
            Model::PentiumIIIFsb133 => 4 << 50,
            Model::CoreDuo => 5 << 50 | 1 << 28,
            _ => 0,
        }
    }

    /// MSR_EBC_FREQUENCY_ID (0x2C): the core ratio in bits 31:24 and the bus
    /// in bits 18:16, 0 for 100 MHz, 1 for 133 MHz and 2 for 200 MHz. XP's intelppm.sys
    /// reads it on every family 15 CPU, board firmware to pick the bus speed.
    /// Bit 20 says that the ratio is locked, by how ASUS's P4P800 BIOS treats it.
    pub fn ebc_frequency_id(self) -> u64 {
        const LOCKED: u64 = 1 << 20;
        match self {
            Model::Pentium4Fsb400 => 24 << 24 | LOCKED,
            Model::Pentium4Ht => 15 << 24 | LOCKED | 2 << 16,
            _ => 21 << 24 | LOCKED | 1 << 16,
        }
    }
}

/// IA32_PAT's power-on value: WB, WT, UC-, UC in both halves (SDM vol. 3, 13.12.4).
pub const PAT_RESET: u64 = 0x0007_0406_0007_0406;

/// IA32_MISC_ENABLE (0x1A0): fast strings on, branch trace and PEBS unavailable.
/// Vista's winload reads it; writes are ignored.
pub const MISC_ENABLE: u64 = 1 | 1 << 11 | 1 << 12;

const CORE2_BUS_HZ: f64 = 266.666_667e6;
const CORE2_RATIO: u64 = 10;

/// MSR_FSB_FREQ (0xCD): 0 is a 266 MHz bus.
pub const CORE2_FSB_FREQ: u64 = 0;

/// IA32_PERF_STATUS (0x198): the maximum bus ratio in bits 44:40 and the current one in bits 15:8.
pub const CORE2_PERF_STATUS: u64 = CORE2_RATIO << 40 | CORE2_RATIO << 8;

/// MSR_EBL_CR_POWERON (0x2A): bus ratio 10 in bits 26:22.
pub const CORE2_EBL_CR_POWERON: u64 = CORE2_RATIO << 22;

const CORE_DUO_RATIO: u64 = 13;

/// MSR_FSB_FREQ (0xCD): 3 is a 166 MHz bus.
pub const CORE_DUO_FSB_FREQ: u64 = 3;

/// The clock ratio in bits 15:8 and the voltage in bits 7:0, as IA32_PERF_CTL takes them.
pub const CORE_DUO_FASTEST: u64 = CORE_DUO_RATIO << 8 | 0x2b;
const CORE_DUO_SLOWEST: u64 = 6 << 8 | 0x13;

/// IA32_PERF_STATUS (0x198) without the current state: the fastest one in the upper half, the slowest one in bits 31:16.
pub const CORE_DUO_PERF_STATUS: u64 = CORE_DUO_FASTEST << 32 | CORE_DUO_SLOWEST << 16;

/// IA32_MISC_ENABLE of a Core Duo after a reset: fast strings, performance monitoring and no PEBS.
pub const CORE_DUO_MISC_ENABLE: u64 = 1 | 1 << 7 | 1 << 12;
/// IA32_MISC_ENABLE: hides XD, which many BIOSes have an option for.
pub const XD_DISABLE: u64 = 1 << 34;

/// MSR_EBL_CR_POWERON (0x2A): the bus ratio in bits 26:22.
pub const CORE_DUO_EBL_CR_POWERON: u64 = CORE_DUO_RATIO << 22;

/// FIDVID_STATUS (MSR C001_0042): the multiplier 8 as the current, first and highest one, and 1.40 V for each.
pub const SEMPRON_FIDVID_STATUS: u64 = {
    const TIMES_8: u64 = 0x08;
    const VOLTS_1_40: u64 = 0x06;
    VOLTS_1_40 << 48 | VOLTS_1_40 << 40 | VOLTS_1_40 << 32 | TIMES_8 << 16 | TIMES_8 << 8 | TIMES_8
};
/// The same for the multiplier 11 and 1.50 V.
pub const ATHLON64_FIDVID_STATUS: u64 = {
    const TIMES_11: u64 = 0x0e;
    const VOLTS_1_50: u64 = 0x02;
    VOLTS_1_50 << 48 | VOLTS_1_50 << 40 | VOLTS_1_50 << 32 | TIMES_11 << 16 | TIMES_11 << 8 | TIMES_11
};
/// CPUID leaf 0x80000001's EBX, which a BIOS makes the name of the CPU from.
const SEMPRON_BRAND: u32 = {
    /// "AMD Sempron(tm) Processor XX00+", with 24 more than the lower six bits for XX.
    const NAME: u32 = 0x22;
    NAME << 6 | (28 - 24)
};

const ATHLON64_BRAND: u32 = {
    /// "AMD Athlon(tm) 64 Processor XX00+", with 22 more than the lower six bits for XX.
    const NAME: u32 = 0x04;
    NAME << 6 | (32 - 22)
};

/// What leaf 3 returns, the lower half of the processor serial number.
const SERIAL_NUMBER: u64 = 0x0000_8086_0000_0686;

fn brand(model: Model) -> &'static [u8; 48] {
    match model {
        Model::Pentium4 => b"              Intel(R) Pentium(R) 4 CPU 2.80GHz\0",
        Model::Pentium4Fsb400 => b"              Intel(R) Pentium(R) 4 CPU 2.40GHz\0",
        Model::Pentium4Ht => b"              Intel(R) Pentium(R) 4 CPU 3.00GHz\0",
        Model::Core2 => b"Intel(R) Core(TM)2 CPU          6700  @ 2.66GHz\0",
        Model::CoreDuo => b"Genuine Intel(R) CPU           T2600  @ 2.16GHz\0",
        _ => unreachable!("a P6 has no brand string and AMD's CPUs keep theirs in MSRs"),
    }
}

fn brand_regs(model: Model, part: usize) -> [u32; 4] {
    let b = brand(model);
    let mut out = [0; 4];
    for (i, word) in out.iter_mut().enumerate() {
        let at = part * 16 + i * 4;
        *word = u32::from_le_bytes(b[at..at + 4].try_into().unwrap());
    }
    out
}

/// Returns `[eax, ebx, ecx, edx]` for the given leaf.
pub fn cpuid(model: Model, leaf: u32, subleaf: u32) -> [u32; 4] {
    let vendor = [u32::from_le_bytes(*b"Genu"), u32::from_le_bytes(*b"ntel"), u32::from_le_bytes(*b"ineI")];
    match model {
        Model::Pentium4 | Model::Pentium4Fsb400 | Model::Pentium4Ht => match leaf {
            0 => [2, vendor[0], vendor[1], vendor[2]],
            1 => [model.signature(), 8 << 8 | (model.threads() as u32) << 16, model.features_ecx(), model.features_edx()],
            2 => [0x665b_5001, 0, 0, 0x007b_7040],
            0x8000_0000 => [0x8000_0004, 0, 0, 0],
            0x8000_0002..=0x8000_0004 => brand_regs(model, (leaf - 0x8000_0002) as usize),
            0x4000_0000..=0x7fff_ffff => [0; 4],
            _ if leaf < 0x8000_0000 => cpuid(model, 2, 0),
            _ => [0; 4],
        },
        // Leaves above the highest one, the extended ones too, return the
        // highest one's data. The cache descriptors are AP-485's for the part.
        Model::Celeron | Model::PentiumII => match leaf {
            0 => [2, vendor[0], vendor[1], vendor[2]],
            1 => [model.signature(), 0, 0, model.features_edx()],
            _ => [0x0302_0101, 0, 0, if model == Model::Celeron { 0x0c04_0841 } else { 0x0c04_0843 }],
        },
        Model::XboxPentiumIII => match leaf {
            0 => [2, vendor[0], vendor[1], vendor[2]],
            1 => [model.signature(), 0, 0, model.features_edx()],
            _ => [0x0302_0101, 0, 0, 0x0c04_0841],
        },
        Model::PentiumIII | Model::PentiumIIIFsb133 => match leaf {
            0 => [3, vendor[0], vendor[1], vendor[2]],
            1 => [model.signature(), 2, 0, model.features_edx()],
            2 => [0x0302_0101, 0, 0, 0x0c04_0882],
            _ => [0, 0, SERIAL_NUMBER as u32, (SERIAL_NUMBER >> 32) as u32],
        },
        Model::Athlon | Model::AthlonXp => match leaf {
            0 | 0x8000_0000 => {
                let last = match (leaf, model) {
                    (0, _) => 1,
                    (_, Model::Athlon) => 0x8000_0006,
                    _ => 0x8000_0008,
                };
                [last, u32::from_le_bytes(*b"Auth"), u32::from_le_bytes(*b"cAMD"), u32::from_le_bytes(*b"enti")]
            }
            1 => [model.signature(), 0, 0, model.features_edx()],
            0x8000_0001 => [model.signature() + 0x100, 0, 0, P6_FEATURES_EDX & !edx::SEP | amd_edx::K7],
            // L1: 64 KiB each, 2-way, 64-byte lines, and its TLBs.
            0x8000_0005 => [0x0408_ff08, 0xff20_ff10, 0x4002_0140, 0x4002_0140],
            // L2: 256 KiB, 16-way, and its TLBs.
            0x8000_0006 => [0, 0x4100_4100, 0x0100_8140, 0],
            // A thermal diode.
            0x8000_0007 if model == Model::AthlonXp => [0, 0, 0, 1],
            0x8000_0008 if model == Model::AthlonXp => [0x2022, 0, 0, 0],
            _ => [0; 4],
        },
        Model::Sempron | Model::Athlon64 => match leaf {
            0 | 0x8000_0000 => {
                let last = if leaf == 0 { 1 } else { 0x8000_0018 };
                [last, u32::from_le_bytes(*b"Auth"), u32::from_le_bytes(*b"cAMD"), u32::from_le_bytes(*b"enti")]
            }
            1 => [model.signature(), 8 << 8, model.features_ecx(), model.features_edx()],
            0x8000_0001 => {
                let (brand, own) = if model == Model::Sempron { (SEMPRON_BRAND, amd_edx::FFXSR) } else { (ATHLON64_BRAND, amd_edx::LM) };
                [model.signature(), brand, 0, P6_FEATURES_EDX & !edx::SEP | edx::XD | own | amd_edx::K7]
            }
            // L1: 64 KiB each, 2-way, 64-byte lines, and its TLBs.
            0x8000_0005 => [0xff08_ff08, 0xff20_ff20, 0x4002_0140, 0x4002_0140],
            // L2: 256 or 512 KiB, 16-way, and its TLBs.
            0x8000_0006 => [0, 0x4200_4200, if model == Model::Sempron { 0x0100_8140 } else { 0x0200_8140 }, 0],
            // A temperature sensor and THERMTRIP#, but no changes of the clock.
            0x8000_0007 => [0, 0, 0, 1 << 3 | 1],
            0x8000_0008 => [if model.long_mode() { 0x3028 } else { 0x2028 }, 0, 0, 0],
            _ => [0; 4],
        },
        Model::CoreDuo => match leaf {
            0 => [0xa, vendor[0], vendor[1], vendor[2]],
            1 => [model.signature(), 8 << 8 | (model.threads() as u32) << 16, model.features_ecx(), model.features_edx()],
            2 => [0x02b3_b001, 0xf0, 0, 0x2c04_307d],
            // L1d and L1i 32 KiB 8-way for each of the two cores, and one L2 of 2 MiB 8-way for both.
            4 => match subleaf {
                0 => [0x0400_0121, 0x01c0_003f, 0x3f, 1],
                1 => [0x0400_0122, 0x01c0_003f, 0x3f, 1],
                2 => [0x0400_4143, 0x01c0_003f, 0xfff, 1],
                _ => [0; 4],
            },
            5 => [0x40, 0x40, 3, 0x2_2220],
            // A digital thermal sensor.
            6 => [1, 2, 1, 0],
            0xa => [0x0728_0201, 0, 0, 0],
            0x8000_0000 => [0x8000_0008, 0, 0, 0],
            0x8000_0001 => [0, 0, 0, edx::XD],
            0x8000_0002..=0x8000_0004 => brand_regs(model, (leaf - 0x8000_0002) as usize),
            0x8000_0006 => [0, 0, 0x0800_6040, 0],
            0x8000_0008 => [0x2020, 0, 0, 0],
            _ => [0; 4],
        },
        Model::Core2 => match leaf {
            0 => [0xa, vendor[0], vendor[1], vendor[2]],
            1 => [model.signature(), 8 << 8 | 1 << 16, model.features_ecx(), model.features_edx()],
            2 => [0x05b0_b101, 0x0056_57f0, 0, 0x2cb4_3049],
            // Deterministic cache parameters: L1d and L1i 32 KiB 8-way, L2 4 MiB 16-way,
            // 64-byte lines, each used by one core.
            4 => match subleaf {
                0 => [0x0000_0121, 0x01c0_003f, 0x3f, 1],
                1 => [0x0000_0122, 0x01c0_003f, 0x3f, 0],
                2 => [0x0000_0143, 0x03c0_003f, 0xfff, 1],
                _ => [0; 4],
            },
            // MONITOR/MWAIT: 64-byte lines, interrupts break MWAIT, two C1 and two C2 sub-states.
            5 => [0x40, 0x40, 3, 0x220],
            0x8000_0000 => [0x8000_0008, 0, 0, 0],
            0x8000_0002..=0x8000_0004 => brand_regs(model, (leaf - 0x8000_0002) as usize),
            0x8000_0006 => [0, 0, 0x1000_8040, 0],
            0x8000_0008 => [0x2020, 0, 0, 0],
            0x4000_0000..=0x7fff_ffff => [0; 4],
            _ if leaf < 0x8000_0000 => [0; 4],
            _ => [0; 4],
        },
    }
}

/// `cpuid` on a CPU whose serial number has been switched off.
pub fn cpuid_without_serial_number(model: Model, leaf: u32, subleaf: u32) -> [u32; 4] {
    let mut out = cpuid(model, if model == Model::PentiumIII && leaf > 2 { 2 } else { leaf }, subleaf);
    match leaf {
        0 if model == Model::PentiumIII => out[0] = 2,
        1 => out[3] &= !edx::PSN,
        _ => {}
    }
    out
}
