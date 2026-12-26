//! CPUID and model-specific registers of the CPU models the guest can see,
//! each with a single core and thread.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Model {
    /// Pentium 4 "Northwood" 2.8 GHz (family 15, model 2, stepping 7).
    #[default]
    Pentium4,
    /// Pentium 4 "Northwood" 2.4 GHz on a 400 MT/s bus (24 x 100 MHz), for
    /// boards like the Intel 845 ones that only run that bus.
    Pentium4Fsb400,
    /// Core 2 Duo E6700 "Conroe" (family 6, model 15, stepping 6) at 2.66 GHz,
    /// without long mode, XD, VMX or EIST.
    Core2,
}

impl Model {
    pub fn signature(self) -> u32 {
        match self {
            Model::Pentium4 | Model::Pentium4Fsb400 => 0x0000_0f27,
            Model::Core2 => 0x0000_06f6,
        }
    }

    pub fn tsc_hz(self) -> f64 {
        match self {
            Model::Pentium4 => 2.8e9,
            Model::Pentium4Fsb400 => 2.4e9,
            Model::Core2 => CORE2_BUS_HZ * CORE2_RATIO as f64,
        }
    }

    /// CR4 bits a MOV to CR4 may set.
    pub fn cr4_bits(self) -> u32 {
        use crate::cpu::cr4;
        let base = cr4::VME | cr4::PVI | cr4::TSD | cr4::DE | cr4::PSE | cr4::PGE | cr4::PCE | cr4::OSFXSR | cr4::OSXMMEXCPT;
        match self {
            Model::Pentium4 | Model::Pentium4Fsb400 => base,
            Model::Core2 => base | cr4::MCE | cr4::PAE,
        }
    }

    fn features_edx(self) -> u32 {
        match self {
            Model::Pentium4 | Model::Pentium4Fsb400 => FEATURES_EDX,
            Model::Core2 => FEATURES_EDX | edx::MCE | edx::PAE,
        }
    }

    fn features_ecx(self) -> u32 {
        match self {
            Model::Pentium4 | Model::Pentium4Fsb400 => 0,
            Model::Core2 => ecx::SSE3 | ecx::MONITOR | ecx::SSSE3,
        }
    }
}

pub mod ecx {
    pub const SSE3: u32 = 1 << 0;
    pub const MONITOR: u32 = 1 << 3;
    pub const SSSE3: u32 = 1 << 9;
}

pub mod edx {
    pub const FPU: u32 = 1 << 0;
    pub const VME: u32 = 1 << 1;
    pub const DE: u32 = 1 << 2;
    pub const PSE: u32 = 1 << 3;
    pub const TSC: u32 = 1 << 4;
    pub const MSR: u32 = 1 << 5;
    pub const PAE: u32 = 1 << 6;
    pub const MCE: u32 = 1 << 7;
    pub const CX8: u32 = 1 << 8;
    pub const APIC: u32 = 1 << 9;
    pub const SEP: u32 = 1 << 11;
    pub const MTRR: u32 = 1 << 12;
    pub const PGE: u32 = 1 << 13;
    pub const CMOV: u32 = 1 << 15;
    pub const PAT: u32 = 1 << 16;
    pub const CLFSH: u32 = 1 << 19;
    pub const MMX: u32 = 1 << 23;
    pub const FXSR: u32 = 1 << 24;
    pub const SSE: u32 = 1 << 25;
    pub const SSE2: u32 = 1 << 26;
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

impl Model {
    /// IA32_PLATFORM_ID: bits 52:50 say which socket the part is for, and so
    /// which microcode updates it takes.
    pub fn platform_id(self) -> u64 {
        match self {
            Model::Pentium4Fsb400 => 2 << 50,
            _ => 0,
        }
    }

    /// MSR_EBC_FREQUENCY_ID (0x2C): the core ratio in bits 31:24 and the bus
    /// in bits 18:16, 0 for 100 MHz and 1 for 133 MHz. XP's intelppm.sys
    /// reads it on every family 15 CPU, board firmware to pick the bus speed.
    pub fn ebc_frequency_id(self) -> u64 {
        match self {
            Model::Pentium4Fsb400 => 24 << 24,
            _ => 21 << 24 | 1 << 16,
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

fn brand(model: Model) -> &'static [u8; 48] {
    match model {
        Model::Pentium4 => b"              Intel(R) Pentium(R) 4 CPU 2.80GHz\0",
        Model::Pentium4Fsb400 => b"              Intel(R) Pentium(R) 4 CPU 2.40GHz\0",
        Model::Core2 => b"Intel(R) Core(TM)2 CPU          6700  @ 2.66GHz\0",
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
        Model::Pentium4 | Model::Pentium4Fsb400 => match leaf {
            0 => [2, vendor[0], vendor[1], vendor[2]],
            1 => [model.signature(), 8 << 8 | 1 << 16, model.features_ecx(), model.features_edx()],
            2 => [0x665b_5001, 0, 0, 0x007a_7040],
            0x8000_0000 => [0x8000_0004, 0, 0, 0],
            0x8000_0002..=0x8000_0004 => brand_regs(model, (leaf - 0x8000_0002) as usize),
            0x4000_0000..=0x7fff_ffff => [0; 4],
            _ if leaf < 0x8000_0000 => cpuid(model, 2, 0),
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
