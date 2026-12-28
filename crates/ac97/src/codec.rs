//! An AC'97 2.1 codec with variable-rate audio: a SigmaTel STAC9700, whose
//! reset values and write masks follow QEMU's hw/audio/ac97.c (InnoTek
//! Systemberatung GmbH, from VirtualBox OSE), which XP and Linux drivers are
//! known to accept, or a Crystal CS4299 or VIA VT1612A as its datasheet
//! (DS319, and revision 1.0) has it.

pub mod reg {
    pub const RESET: u8 = 0x00;
    pub const MASTER_VOLUME: u8 = 0x02;
    pub const HEADPHONE_VOLUME: u8 = 0x04;
    pub const MONO_VOLUME: u8 = 0x06;
    pub const PCM_OUT_VOLUME: u8 = 0x18;
    pub const RECORD_SELECT: u8 = 0x1a;
    pub const RECORD_GAIN: u8 = 0x1c;
    pub const POWERDOWN: u8 = 0x26;
    pub const EXT_AUDIO_ID: u8 = 0x28;
    pub const EXT_AUDIO_CTRL: u8 = 0x2a;
    pub const FRONT_DAC_RATE: u8 = 0x2c;
    pub const SURROUND_DAC_RATE: u8 = 0x2e;
    pub const LFE_DAC_RATE: u8 = 0x30;
    pub const LR_ADC_RATE: u8 = 0x32;
    pub const MIC_ADC_RATE: u8 = 0x34;
    pub const VENDOR_ID1: u8 = 0x7c;
    pub const VENDOR_ID2: u8 = 0x7e;
}

/// Variable rate audio for PCM out and PCM in (EXT_AUDIO_CTRL bit 0).
pub const VRA: u16 = 1;
/// Variable rate audio for the mic input (EXT_AUDIO_CTRL bit 3).
pub const VRM: u16 = 8;
const MUTE: u16 = 0x8000;
const FIXED_RATE: u16 = 48000;

/// Registers the codec does not implement; writes to them are dropped.
const READ_ONLY: &[u8] = &[
    reg::HEADPHONE_VOLUME,
    reg::MONO_VOLUME,
    0x08,
    0x0a,
    0x0c,
    0x0e,
    0x10,
    0x12,
    0x14,
    0x16,
    0x1e,
    0x20,
    0x22,
    reg::EXT_AUDIO_ID,
    0x6c,
    0x6e,
    reg::VENDOR_ID1,
    reg::VENDOR_ID2,
];

/// The registers of the CS4299 that take writes, with the bits they keep.
const CS4299_WRITABLE: &[(u8, u16)] = &[
    (reg::MASTER_VOLUME, 0xbf3f),
    (reg::HEADPHONE_VOLUME, 0x9f1f),
    (reg::MONO_VOLUME, 0x801f),
    (0x0a, 0x801e),
    (0x0c, 0x801f),
    (0x0e, 0x805f),
    (0x10, 0x9f1f),
    (0x12, 0x9f1f),
    (0x14, 0x9f1f),
    (0x16, 0x9f1f),
    (reg::PCM_OUT_VOLUME, 0x9f1f),
    (reg::RECORD_SELECT, 0x0707),
    (reg::RECORD_GAIN, 0x8f0f),
    (0x20, 0x2380),
    (0x22, 0x000f),
    (0x5e, 0x01b0),
    (0x60, 0x0fff),
    (0x68, 0xdfff),
];

/// The same for the VT1612A. Its S/PDIF pin is not connected, which hides those registers.
const VT1612A_WRITABLE: &[(u8, u16)] = &[
    (reg::MASTER_VOLUME, 0x9f1f),
    (reg::HEADPHONE_VOLUME, 0x9f1f),
    (reg::MONO_VOLUME, 0x801f),
    (0x0a, 0x801e),
    (0x0c, 0x801f),
    (0x0e, 0x805f),
    (0x10, 0x9f1f),
    (0x12, 0x9f1f),
    (0x14, 0x9f1f),
    (0x16, 0x9f1f),
    (reg::PCM_OUT_VOLUME, 0x9f1f),
    (reg::RECORD_SELECT, 0x0707),
    (reg::RECORD_GAIN, 0x8f0f),
    (0x20, 0x2380),
    (0x22, 0x000f),
    (0x5a, 0x040c),
    (0x5c, 0x003d),
];

/// The same for the ALC850, by what AC'97 2.3 and Linux's driver have for its
/// outputs. The surround, center and bass ones are not mixed in.
const ALC850_WRITABLE: &[(u8, u16)] = &[
    (reg::MASTER_VOLUME, 0x9f1f),
    (reg::HEADPHONE_VOLUME, 0x9f1f),
    (reg::MONO_VOLUME, 0x801f),
    (0x0a, 0x801e),
    (0x0c, 0x801f),
    (0x0e, 0x805f),
    (0x10, 0x9f1f),
    (0x12, 0x9f1f),
    (0x14, 0x9f1f),
    (0x16, 0x9f1f),
    (reg::PCM_OUT_VOLUME, 0x9f1f),
    (reg::RECORD_SELECT, 0x0707),
    (reg::RECORD_GAIN, 0x8f0f),
    (0x20, 0x2380),
    (0x36, 0x9f9f),
    (0x38, 0x9f9f),
    (0x64, 0x9f1f),
    (0x66, 0x9f1f),
    (0x6a, 0xffff),
    (0x7a, 0xffff),
];

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Model {
    #[default]
    Stac9700,
    Cs4299,
    Vt1612a,
    Alc850,
    /// The Xbox's Wolfson codec, which only has its ID in registers and plays at full volume.
    Wm9709,
}

impl Model {
    fn reset_values(self) -> &'static [(u8, u16)] {
        match self {
            Model::Stac9700 => &[
                (reg::MASTER_VOLUME, MUTE),
                (reg::PCM_OUT_VOLUME, 0x8808),
                (reg::RECORD_GAIN, 0x8808),
                (reg::POWERDOWN, 0x000f),
                (reg::VENDOR_ID1, 0x8384),
                (reg::VENDOR_ID2, 0x7600),
                (reg::EXT_AUDIO_ID, 0x0809),
                (reg::EXT_AUDIO_CTRL, 0x0009),
                (reg::FRONT_DAC_RATE, FIXED_RATE),
                (reg::SURROUND_DAC_RATE, FIXED_RATE),
                (reg::LFE_DAC_RATE, FIXED_RATE),
                (reg::LR_ADC_RATE, FIXED_RATE),
                (reg::MIC_ADC_RATE, FIXED_RATE),
            ],
            Model::Cs4299 => &[
                (reg::RESET, 0x1990),
                (reg::MASTER_VOLUME, MUTE),
                (reg::HEADPHONE_VOLUME, MUTE),
                (reg::MONO_VOLUME, MUTE),
                (0x0c, 0x8008),
                (0x0e, 0x8008),
                (0x10, 0x8808),
                (0x12, 0x8808),
                (0x14, 0x8808),
                (0x16, 0x8808),
                (reg::PCM_OUT_VOLUME, 0x8808),
                (reg::RECORD_GAIN, MUTE),
                (reg::POWERDOWN, 0x000f),
                (reg::EXT_AUDIO_ID, 0x0201),
                (reg::FRONT_DAC_RATE, FIXED_RATE),
                (reg::LR_ADC_RATE, FIXED_RATE),
                (0x5e, 0x0080),
                (0x60, 0x0023),
                (reg::VENDOR_ID1, 0x4352),
                (reg::VENDOR_ID2, 0x5931),
            ],
            Model::Alc850 => &[
                (reg::MASTER_VOLUME, MUTE),
                (reg::HEADPHONE_VOLUME, MUTE),
                (reg::MONO_VOLUME, MUTE),
                (0x0a, MUTE),
                (0x0c, 0x8008),
                (0x0e, 0x8008),
                (0x10, 0x8808),
                (0x12, 0x8808),
                (0x14, 0x8808),
                (0x16, 0x8808),
                (reg::PCM_OUT_VOLUME, 0x8808),
                (reg::RECORD_GAIN, MUTE),
                (reg::POWERDOWN, 0x000f),
                (reg::EXT_AUDIO_ID, 0x0801),
                (reg::FRONT_DAC_RATE, FIXED_RATE),
                (reg::LR_ADC_RATE, FIXED_RATE),
                (0x36, 0x8080),
                (0x38, 0x8080),
                (0x64, 0x8808),
                (0x66, 0x8808),
                (reg::VENDOR_ID1, 0x414c),
                (reg::VENDOR_ID2, 0x4790),
            ],
            Model::Wm9709 => &[
                (reg::PCM_OUT_VOLUME, 0x0808),
                (reg::POWERDOWN, 0x000f),
                (reg::FRONT_DAC_RATE, FIXED_RATE),
                (reg::LR_ADC_RATE, FIXED_RATE),
                (reg::VENDOR_ID1, 0x574d),
                (reg::VENDOR_ID2, 0x4c09),
            ],
            Model::Vt1612a => &[
                (reg::RESET, 0x6d50),
                (reg::MASTER_VOLUME, MUTE),
                (reg::HEADPHONE_VOLUME, MUTE),
                (reg::MONO_VOLUME, MUTE),
                (0x0a, MUTE),
                (0x0c, 0x8008),
                (0x0e, 0x8008),
                (0x10, 0x8808),
                (0x12, 0x8808),
                (0x14, 0x8808),
                (0x16, 0x8808),
                (reg::PCM_OUT_VOLUME, 0x8808),
                (reg::RECORD_GAIN, MUTE),
                (reg::POWERDOWN, 0x000f),
                (reg::EXT_AUDIO_ID, 0x0201),
                (reg::FRONT_DAC_RATE, FIXED_RATE),
                (reg::LR_ADC_RATE, FIXED_RATE),
                (0x5a, 0x8200),
                (0x5c, 0x0018),
                (reg::VENDOR_ID1, 0x5649),
                (reg::VENDOR_ID2, 0x4161),
            ],
        }
    }
}

/// The sample rate that the CS4299 picks for the one asked for.
fn cs4299_rate(v: u16) -> u16 {
    match v >> 12 {
        0 | 1 => 8000,
        2 => 11025,
        3 => 16000,
        4 | 5 => 22050,
        6 | 7 => 32000,
        8..=10 => 44100,
        _ => 48000,
    }
}

/// Outputs with five volume bits turn a sixth one into the most attenuation they have.
fn five_bit_volume(v: u16) -> u16 {
    [0, 8].into_iter().fold(v, |v, shift| if v & 0x20 << shift != 0 { v | 0x1f << shift } else { v })
}

#[derive(snapshot::Snap)]
pub struct Codec {
    #[snap(skip)]
    model: Model,
    regs: [u16; 64],
}

impl Codec {
    pub fn new(model: Model) -> Codec {
        let mut c = Codec { model, regs: [0; 64] };
        c.reset();
        c
    }

    pub fn reset(&mut self) {
        self.regs = [0; 64];
        for &(r, v) in self.model.reset_values() {
            self.store(r, v);
        }
    }

    fn store(&mut self, r: u8, v: u16) {
        self.regs[(r as usize >> 1) & 63] = v;
    }

    pub fn read(&self, r: u8) -> u16 {
        self.regs[(r as usize >> 1) & 63]
    }

    pub fn write(&mut self, r: u8, v: u16) {
        match self.model {
            Model::Stac9700 => self.write_stac9700(r & !1, v),
            Model::Cs4299 => self.write_masked(r & !1, v, CS4299_WRITABLE, reg::HEADPHONE_VOLUME, cs4299_rate),
            Model::Alc850 => self.write_masked(r & !1, v, ALC850_WRITABLE, reg::MASTER_VOLUME, |v| v.clamp(8000, FIXED_RATE)),
            Model::Wm9709 => {}
            Model::Vt1612a => self.write_masked(r & !1, v, VT1612A_WRITABLE, reg::MASTER_VOLUME, |v| v.clamp(8000, FIXED_RATE)),
        }
    }

    /// Writes a register of a codec that keeps the bits in `writable`. The
    /// output volumes from `five_bit` on have five bits, and `rate` picks a sample rate.
    fn write_masked(&mut self, r: u8, v: u16, writable: &[(u8, u16)], five_bit: u8, rate: fn(u16) -> u16) {
        match r {
            reg::RESET => self.reset(),
            reg::POWERDOWN => self.store(r, v & 0xff00 | self.read(r) & 0xf),
            reg::EXT_AUDIO_CTRL => {
                if v & VRA == 0 {
                    self.store(reg::FRONT_DAC_RATE, FIXED_RATE);
                    self.store(reg::LR_ADC_RATE, FIXED_RATE);
                }
                self.store(r, v & VRA);
            }
            reg::FRONT_DAC_RATE | reg::LR_ADC_RATE if self.read(reg::EXT_AUDIO_CTRL) & VRA != 0 => self.store(r, rate(v)),
            _ => {
                let Some(&(_, bits)) = writable.iter().find(|w| w.0 == r) else { return };
                let v = if (five_bit..=reg::MONO_VOLUME).contains(&r) { five_bit_volume(v) } else { v };
                self.store(r, v & bits);
            }
        }
    }

    fn write_stac9700(&mut self, r: u8, v: u16) {
        let vra = self.read(reg::EXT_AUDIO_CTRL) & VRA != 0;
        let vrm = self.read(reg::EXT_AUDIO_CTRL) & VRM != 0;
        match r {
            reg::RESET => self.reset(),
            reg::POWERDOWN => self.store(r, (v & !0x800f) | (self.read(r) & 0xf)),
            reg::MASTER_VOLUME => self.store(r, v & 0xbf3f),
            reg::PCM_OUT_VOLUME => self.store(r, v & 0x9f1f),
            reg::RECORD_GAIN => self.store(r, v & 0x8f0f),
            reg::RECORD_SELECT => self.store(r, v & 0x0707),
            reg::EXT_AUDIO_CTRL => {
                if v & VRA == 0 {
                    self.store(reg::FRONT_DAC_RATE, FIXED_RATE);
                    self.store(reg::LR_ADC_RATE, FIXED_RATE);
                }
                if v & VRM == 0 {
                    self.store(reg::MIC_ADC_RATE, FIXED_RATE);
                }
                self.store(r, v);
            }
            reg::FRONT_DAC_RATE | reg::LR_ADC_RATE if vra => self.store(r, v),
            reg::MIC_ADC_RATE if vrm => self.store(r, v),
            reg::FRONT_DAC_RATE | reg::LR_ADC_RATE | reg::MIC_ADC_RATE => {}
            _ if READ_ONLY.contains(&r) => {}
            _ => self.store(r, v),
        }
    }

    /// PCM out sample rate in Hz; 0 means the guest set no usable rate.
    pub fn dac_rate(&self) -> u32 {
        self.read(reg::FRONT_DAC_RATE) as u32
    }

    pub fn adc_rate(&self) -> u32 {
        self.read(reg::LR_ADC_RATE) as u32
    }

    pub fn mic_rate(&self) -> u32 {
        match self.model {
            Model::Stac9700 => self.read(reg::MIC_ADC_RATE) as u32,
            Model::Cs4299 | Model::Vt1612a | Model::Alc850 | Model::Wm9709 => FIXED_RATE as u32,
        }
    }

    /// Linear gain for the left and right PCM out channels, from the master
    /// and PCM out volume registers. Each step is 1.5 dB, master volume
    /// attenuates from 0 dB and PCM out volume is 0 dB at 0x08.
    pub fn out_gain(&self) -> [f32; 2] {
        let master = self.read(reg::MASTER_VOLUME);
        let pcm = self.read(reg::PCM_OUT_VOLUME);
        if (master | pcm) & MUTE != 0 {
            return [0.0; 2];
        }
        [8, 0].map(|shift| {
            let db = -1.5 * ((master >> shift) & 0x3f) as f32 + 1.5 * (8 - ((pcm >> shift) & 0x1f) as i32) as f32;
            10f32.powf(db / 20.0)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reset_values_identify_a_stac9700_with_variable_rate() {
        let c = Codec::new(Model::Stac9700);
        assert_eq!((c.read(reg::VENDOR_ID1), c.read(reg::VENDOR_ID2)), (0x8384, 0x7600));
        assert_eq!(c.read(reg::EXT_AUDIO_ID) & (VRA | VRM), VRA | VRM);
        assert_eq!(c.read(reg::POWERDOWN) & 0xf, 0xf, "ADC, DAC, analog and reference ready");
        assert_eq!(c.read(reg::MASTER_VOLUME), 0x8000);
        assert_eq!(c.read(reg::PCM_OUT_VOLUME), 0x8808);
        assert_eq!(c.dac_rate(), 48000);
    }

    #[test]
    fn writing_the_reset_register_restores_defaults() {
        let mut c = Codec::new(Model::Stac9700);
        c.write(reg::MASTER_VOLUME, 0x0505);
        c.write(reg::FRONT_DAC_RATE, 22050);
        c.write(reg::RESET, 0);
        assert_eq!(c.read(reg::MASTER_VOLUME), 0x8000);
        assert_eq!(c.dac_rate(), 48000);
    }

    #[test]
    fn dac_rate_follows_the_guest_only_while_vra_is_on() {
        let mut c = Codec::new(Model::Stac9700);
        c.write(reg::FRONT_DAC_RATE, 44100);
        assert_eq!(c.dac_rate(), 44100);
        c.write(reg::EXT_AUDIO_CTRL, 0);
        assert_eq!(c.dac_rate(), 48000);
        c.write(reg::FRONT_DAC_RATE, 22050);
        assert_eq!(c.dac_rate(), 48000);
        c.write(reg::EXT_AUDIO_CTRL, VRA);
        c.write(reg::FRONT_DAC_RATE, 22050);
        assert_eq!(c.dac_rate(), 22050);
    }

    #[test]
    fn identification_registers_ignore_writes() {
        let mut c = Codec::new(Model::Stac9700);
        c.write(reg::VENDOR_ID1, 0);
        c.write(reg::EXT_AUDIO_ID, 0);
        assert_eq!(c.read(reg::VENDOR_ID1), 0x8384);
        assert_eq!(c.read(reg::EXT_AUDIO_ID), 0x0809);
    }

    #[test]
    fn master_volume_keeps_six_bits_so_drivers_detect_its_range() {
        let mut c = Codec::new(Model::Stac9700);
        c.write(reg::MASTER_VOLUME, 0xffff);
        assert_eq!(c.read(reg::MASTER_VOLUME), 0xbf3f);
        c.write(reg::PCM_OUT_VOLUME, 0xffff);
        assert_eq!(c.read(reg::PCM_OUT_VOLUME), 0x9f1f);
    }

    #[test]
    fn output_is_silent_until_unmuted() {
        let mut c = Codec::new(Model::Stac9700);
        assert_eq!(c.out_gain(), [0.0, 0.0]);
        c.write(reg::MASTER_VOLUME, 0);
        assert_eq!(c.out_gain(), [0.0, 0.0], "PCM out is still muted");
        c.write(reg::PCM_OUT_VOLUME, 0x0808);
        assert_eq!(c.out_gain(), [1.0, 1.0]);
    }

    #[test]
    fn volume_steps_are_one_and_a_half_decibels_per_channel() {
        let mut c = Codec::new(Model::Stac9700);
        c.write(reg::PCM_OUT_VOLUME, 0x0808);
        c.write(reg::MASTER_VOLUME, 0x0400);
        let [l, r] = c.out_gain();
        assert!((20.0 * l.log10() + 6.0).abs() < 1e-3, "left {l}");
        assert_eq!(r, 1.0);
    }

    #[test]
    fn a_cs4299_identifies_itself_and_ignores_registers_it_lacks() {
        let mut c = Codec::new(Model::Cs4299);
        assert_eq!([reg::RESET, reg::VENDOR_ID1, reg::VENDOR_ID2, reg::EXT_AUDIO_ID].map(|r| c.read(r)), [0x1990, 0x4352, 0x5931, 0x0201]);
        for r in [reg::VENDOR_ID1, reg::MIC_ADC_RATE, 0x24, 0x5a] {
            let before = c.read(r);
            c.write(r, 0x1234);
            assert_eq!(c.read(r), before, "{r:x}");
        }
    }

    #[test]
    fn a_cs4299_picks_the_nearest_rate_it_has_once_vra_is_on() {
        let mut c = Codec::new(Model::Cs4299);
        c.write(reg::FRONT_DAC_RATE, 22050);
        assert_eq!(c.dac_rate(), 48000);
        c.write(reg::EXT_AUDIO_CTRL, 0xffff);
        assert_eq!(c.read(reg::EXT_AUDIO_CTRL), VRA);
        for (asked, given) in [(4000, 8000), (11025, 11025), (22050, 22050), (44100, 44100), (47000, 48000)] {
            c.write(reg::FRONT_DAC_RATE, asked);
            assert_eq!(c.dac_rate(), given);
        }
    }

    #[test]
    fn a_vt1612a_identifies_itself_and_has_five_bit_volumes_and_any_rate() {
        let mut c = Codec::new(Model::Vt1612a);
        assert_eq!([reg::RESET, reg::VENDOR_ID1, reg::VENDOR_ID2, reg::EXT_AUDIO_ID].map(|r| c.read(r)), [0x6d50, 0x5649, 0x4161, 0x0201]);
        c.write(reg::MASTER_VOLUME, 0x2003);
        assert_eq!(c.read(reg::MASTER_VOLUME), 0x1f03);
        c.write(reg::EXT_AUDIO_CTRL, 0xffff);
        assert_eq!(c.read(reg::EXT_AUDIO_CTRL), VRA, "it has no S/PDIF output");
        for (asked, given) in [(4000, 8000), (22050, 22050), (50000, 48000)] {
            c.write(reg::FRONT_DAC_RATE, asked);
            assert_eq!(c.dac_rate(), given);
        }
    }

    #[test]
    fn an_alc850_identifies_itself() {
        let c = Codec::new(Model::Alc850);
        assert_eq!([reg::VENDOR_ID1, reg::VENDOR_ID2].map(|r| c.read(r)), [0x414c, 0x4790]);
    }

    #[test]
    fn a_cs4299s_headphone_volume_ends_at_five_bits() {
        let mut c = Codec::new(Model::Cs4299);
        c.write(reg::HEADPHONE_VOLUME, 0x2003);
        assert_eq!(c.read(reg::HEADPHONE_VOLUME), 0x1f03);
    }
}
