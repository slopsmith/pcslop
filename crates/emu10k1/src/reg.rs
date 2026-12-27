//! Register numbers and bits, named as in Linux's emu10k1.h.

/// I/O ports, as offsets into BAR 0.
pub mod io {
    pub const PTR: u16 = 0x00;
    pub const DATA: u16 = 0x04;
    pub const IPR: u16 = 0x08;
    pub const INTE: u16 = 0x0c;
    pub const WC: u16 = 0x10;
    pub const HCFG: u16 = 0x14;
    /// MPU-401 data and command/status bytes and the interval timer.
    pub const MUDATA: u16 = 0x18;
    pub const AC97DATA: u16 = 0x1c;
}

pub mod ipr {
    pub const FXDSP: u32 = 0x0080_0000;
    pub const PCIERROR: u32 = 0x0020_0000;
    pub const VOLUME_KEYS: u32 = 0x001c_0000;
    pub const MIC: u32 = 0x0003_0000;
    pub const ADC: u32 = 0x0000_c000;
    pub const EFX: u32 = 0x0000_3000;
    pub const GPSPDIF: u32 = 0x0000_0800;
    pub const CDROM: u32 = 0x0000_0400;
    pub const INTERVALTIMER: u32 = 0x0000_0200;
    pub const MIDITX: u32 = 0x0000_0100;
    pub const MIDIRX: u32 = 0x0000_0080;
    pub const CHANNELLOOP: u32 = 0x0000_0040;
    pub const CHANNELNUMBER: u32 = 0x0000_003f;
}

/// Bits of INTE and the interrupts in IPR that each of them enables.
pub const INTE_IPR: [(u32, u32); 11] = [
    (0x0000_1000, ipr::FXDSP),
    (0x0000_0800, ipr::PCIERROR),
    (0x0000_0700, ipr::VOLUME_KEYS),
    (0x0000_0080, ipr::MIC),
    (0x0000_0040, ipr::ADC),
    (0x0000_0020, ipr::EFX),
    (0x0000_0010, ipr::GPSPDIF),
    (0x0000_0008, ipr::CDROM),
    (0x0000_0004, ipr::INTERVALTIMER),
    (0x0000_0002, ipr::MIDITX),
    (0x0000_0001, ipr::MIDIRX),
];
pub const INTE_TIMER: u32 = 0x0000_0004;
pub const INTE_FORCEINT: u32 = 0x0010_0000;

pub mod hcfg {
    pub const LEGACYINT: u32 = 0x0020_0000;
    /// Page table entries hold whole addresses with a 12-bit index, not half ones with 13 bits.
    pub const EXPANDED_MEM: u32 = 0x0004_0000;
    pub const LOCKTANKCACHE: u32 = 0x0000_0004;
    pub const AUDIOENABLE: u32 = 0x0000_0001;
}

/// Indirect registers of each channel.
pub const CPF: usize = 0x00;
pub const PTRX: usize = 0x01;
pub const CVCF: usize = 0x02;
pub const VTFT: usize = 0x03;
pub const Z2: usize = 0x04;
pub const Z1: usize = 0x05;
pub const PSST: usize = 0x06;
pub const DSL: usize = 0x07;
pub const CCCA: usize = 0x08;
pub const CCR: usize = 0x09;
pub const FXRT: usize = 0x0b;
pub const ENVVOL: usize = 0x10;
pub const ATKHLDV: usize = 0x11;
pub const DCYSUSV: usize = 0x12;
pub const LFOVAL1: usize = 0x13;
pub const ENVVAL: usize = 0x14;
pub const ATKHLDM: usize = 0x15;
pub const DCYSUSM: usize = 0x16;
pub const LFOVAL2: usize = 0x17;
pub const IP: usize = 0x18;
pub const IFATN: usize = 0x19;
pub const PEFE: usize = 0x1a;
pub const FMMOD: usize = 0x1b;
pub const TREMFRQ: usize = 0x1c;
pub const FM2FRQ2: usize = 0x1d;
/// First of the 32 cache registers of a channel.
pub const CD0: usize = 0x20;

/// Indirect registers of the whole chip.
pub const PTB: usize = 0x40;
pub const ADCCR: usize = 0x42;
pub const FXWC: usize = 0x43;
pub const TCB: usize = 0x41;
pub const TCBS: usize = 0x44;
pub const MICBA: usize = 0x45;
pub const ADCBA: usize = 0x46;
pub const FXBA: usize = 0x47;
pub const MICBS: usize = 0x49;
pub const ADCBS: usize = 0x4a;
pub const FXBS: usize = 0x4b;
pub const CDCS: usize = 0x50;
pub const GPSCS: usize = 0x51;
pub const DBG: usize = 0x52;
pub const CLIEL: usize = 0x58;
pub const CLIEH: usize = 0x59;
pub const CLIPL: usize = 0x5a;
pub const CLIPH: usize = 0x5b;
pub const SOLEL: usize = 0x5c;
pub const SOLEH: usize = 0x5d;
pub const CDSRCS: usize = 0x60;
pub const GPSRCS: usize = 0x61;
pub const ZVSRCS: usize = 0x62;
pub const MICIDX: usize = 0x63;
pub const ADCIDX: usize = 0x64;
pub const FXIDX: usize = 0x65;
pub const HLIEL: usize = 0x66;
pub const HLIEH: usize = 0x67;
pub const HLIPL: usize = 0x68;
pub const HLIPH: usize = 0x69;
/// The first of the DSP's registers. Its microcode ends the space.
pub const FXGPR: usize = 0x100;

pub const CPF_STEREO: u32 = 0x8000;
pub const CPF_STOP: u32 = 0x4000;
pub const CPF_FRACTION: u32 = 0x3fff;
pub const CCCA_8BIT: u32 = 0x0100_0000;
pub const ADDRESS: u32 = 0x00ff_ffff;
pub const DBG_ZC: u32 = 0x8000_0000;
/// Stops the DSP, as its single step mode without a step does.
pub const DBG_SINGLE_STEP: u32 = 0x0000_8000;
/// An envelope control's release phase, and the volume one's engine enable.
pub const RELEASE: u32 = 0x8000;
pub const ENGINE_ON: u32 = 0x80;
