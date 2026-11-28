//! A SigmaTel STAC9221 A1 codec as Apple fitted it to the Core Duo Mac mini:
//! vendor ID 0x83847680, the ID Mac OS X's AppleHDA matches, with that
//! machine's widget graph and pin configuration. The graph is copied from
//! the codec dump stac9221-mac-mini-core-duo in hda-emu's codecs directory
//! (Takashi Iwai, https://github.com/tiwai/hda-emu), which ALSA's
//! snd-hda-intel produced on the real machine.
//!
//! Verbs and parameters follow the Intel High Definition Audio
//! Specification 1.0a, section 7.3.

pub mod verb {
    pub const GET_PARAMETER: u32 = 0xf00;
    pub const GET_CONNECTION_SELECT: u32 = 0xf01;
    pub const SET_CONNECTION_SELECT: u32 = 0x701;
    pub const GET_CONNECTION_LIST: u32 = 0xf02;
    pub const GET_PROCESSING_STATE: u32 = 0xf03;
    pub const SET_PROCESSING_STATE: u32 = 0x703;
    pub const GET_SDI_SELECT: u32 = 0xf04;
    pub const SET_SDI_SELECT: u32 = 0x704;
    pub const GET_POWER_STATE: u32 = 0xf05;
    pub const SET_POWER_STATE: u32 = 0x705;
    pub const GET_CONVERTER_STREAM: u32 = 0xf06;
    pub const SET_CONVERTER_STREAM: u32 = 0x706;
    pub const GET_PIN_CONTROL: u32 = 0xf07;
    pub const SET_PIN_CONTROL: u32 = 0x707;
    pub const GET_UNSOLICITED: u32 = 0xf08;
    pub const SET_UNSOLICITED: u32 = 0x708;
    pub const GET_PIN_SENSE: u32 = 0xf09;
    pub const SET_PIN_SENSE: u32 = 0x709;
    pub const GET_BEEP: u32 = 0xf0a;
    pub const SET_BEEP: u32 = 0x70a;
    pub const GET_EAPD: u32 = 0xf0c;
    pub const SET_EAPD: u32 = 0x70c;
    pub const GET_DIGITAL: u32 = 0xf0d;
    pub const SET_DIGITAL_1: u32 = 0x70d;
    pub const SET_DIGITAL_2: u32 = 0x70e;
    pub const GET_VOLUME_KNOB: u32 = 0xf0f;
    pub const SET_VOLUME_KNOB: u32 = 0x70f;
    pub const GET_GPIO_DATA: u32 = 0xf15;
    pub const SET_GPIO_DATA: u32 = 0x715;
    pub const GET_GPIO_MASK: u32 = 0xf16;
    pub const SET_GPIO_MASK: u32 = 0x716;
    pub const GET_GPIO_DIRECTION: u32 = 0xf17;
    pub const SET_GPIO_DIRECTION: u32 = 0x717;
    pub const GET_GPIO_WAKE: u32 = 0xf18;
    pub const SET_GPIO_WAKE: u32 = 0x718;
    pub const GET_GPIO_UNSOLICITED: u32 = 0xf19;
    pub const SET_GPIO_UNSOLICITED: u32 = 0x719;
    pub const GET_GPIO_STICKY: u32 = 0xf1a;
    pub const SET_GPIO_STICKY: u32 = 0x71a;
    pub const GET_CONFIG_DEFAULT: u32 = 0xf1c;
    pub const SET_CONFIG_DEFAULT_0: u32 = 0x71c;
    pub const GET_SUBSYSTEM_ID: u32 = 0xf20;
    pub const SET_SUBSYSTEM_ID_0: u32 = 0x720;
    pub const FUNCTION_RESET: u32 = 0x7ff;
    /// Verbs with a 4-bit ID and a 16-bit payload.
    pub const SET_FORMAT: u32 = 0x2;
    pub const SET_AMP: u32 = 0x3;
    pub const GET_FORMAT: u32 = 0xa;
    pub const GET_AMP: u32 = 0xb;
}

pub mod param {
    pub const VENDOR_ID: u8 = 0x00;
    pub const REVISION_ID: u8 = 0x02;
    pub const NODE_COUNT: u8 = 0x04;
    pub const FUNCTION_GROUP_TYPE: u8 = 0x05;
    pub const AFG_CAPS: u8 = 0x08;
    pub const WIDGET_CAPS: u8 = 0x09;
    pub const PCM: u8 = 0x0a;
    pub const STREAM_FORMATS: u8 = 0x0b;
    pub const PIN_CAPS: u8 = 0x0c;
    pub const AMP_IN_CAPS: u8 = 0x0d;
    pub const CONNECTION_LIST_LENGTH: u8 = 0x0e;
    pub const POWER_STATES: u8 = 0x0f;
    pub const PROCESSING_CAPS: u8 = 0x10;
    pub const GPIO_COUNT: u8 = 0x11;
    pub const AMP_OUT_CAPS: u8 = 0x12;
    pub const VOLUME_KNOB_CAPS: u8 = 0x13;
}

pub const VENDOR_ID: u32 = 0x8384_7680;
const REVISION_ID: u32 = 0x0010_3401;
const SUBSYSTEM_ID: u32 = 0x106b_0800;
pub const AFG: u8 = 0x01;
const FIRST_WIDGET: u8 = 0x02;

const AFG_PCM: u32 = 0x000e_07e0;
const AFG_FORMATS: u32 = 0x1;
const AFG_AMP_IN: u32 = 0x8005_0e00;
const AFG_AMP_OUT: u32 = 0x8002_7f7f;
const POWER_STATES: u32 = 0x9;
const GPIO_COUNT: u32 = 0xc000_0004;

/// Widget capability bits.
mod wcap {
    pub const AMP_OVERRIDE: u32 = 1 << 3;
    pub const FORMAT_OVERRIDE: u32 = 1 << 4;
    pub const TYPE_SHIFT: u32 = 20;
}

const AMP_MUTE: u8 = 0x80;
const MAX_INPUTS: usize = 8;

/// What one widget is, as the codec dump shows it.
struct Def {
    nid: u8,
    caps: u32,
    pin_caps: u32,
    config: u32,
    conn: &'static [u8],
    /// Own amplifier and format parameters, for widgets that override the
    /// function group's; zero otherwise.
    amp_in: u32,
    amp_out: u32,
    pcm: u32,
    formats: u32,
    knob: u32,
}

const fn w(nid: u8, caps: u32, conn: &'static [u8]) -> Def {
    Def { nid, caps, pin_caps: 0, config: 0, conn, amp_in: 0, amp_out: 0, pcm: 0, formats: 0, knob: 0 }
}

const fn pin(nid: u8, caps: u32, pin_caps: u32, config: u32, conn: &'static [u8]) -> Def {
    Def { pin_caps, config, ..w(nid, caps, conn) }
}

const DAC: u32 = 0x000d_0c05;
const ADC: u32 = 0x001d_0541;
const PIN: u32 = 0x0040_0181;
const MUX: u32 = 0x0030_010d;
const MUX_INPUTS: &[u8] = &[0x0e, 0x15, 0x0f, 0x0b, 0x0c, 0x0d, 0x0a];
const MUX_AMP: u32 = 0x0027_0400;
const CAPTURE_AMP: u32 = 0x0030_0903;
const SPDIF_PCM: u32 = 0x000e_07e0;
const SPDIF_IN_PCM: u32 = 0x000e_0160;
const SPDIF_FORMATS: u32 = 0x5;

const WIDGETS: &[Def] = &[
    w(0x02, DAC, &[]),
    w(0x03, DAC, &[]),
    w(0x04, DAC, &[]),
    w(0x05, DAC, &[]),
    w(0x06, ADC, &[0x17]),
    w(0x07, ADC, &[0x18]),
    Def { pcm: SPDIF_PCM, formats: SPDIF_FORMATS, ..w(0x08, 0x0004_0211, &[]) },
    Def { pcm: SPDIF_IN_PCM, formats: SPDIF_FORMATS, ..w(0x09, 0x0014_0311, &[0x11]) },
    pin(0x0a, PIN, 0x0000_173f, 0x0121_e21f, &[0x02]),
    pin(0x0b, PIN, 0x0000_1737, 0x4000_00ff, &[0x04]),
    pin(0x0c, PIN, 0x0000_1737, 0x9017_e110, &[0x03]),
    pin(0x0d, PIN, 0x0000_173f, 0x4000_00fd, &[0x02]),
    pin(0x0e, 0x0040_0081, 0x0000_0024, 0x4000_00fe, &[]),
    pin(0x0f, PIN, 0x0000_0037, 0x0181_e020, &[0x05]),
    pin(0x10, 0x0040_0301, 0x0000_0010, 0x1145_e030, &[0x08, 0x17, 0x19]),
    pin(0x11, 0x0043_0681, 0x0001_0024, 0x11c5_e240, &[]),
    Def { amp_out: MUX_AMP, ..w(0x12, MUX, MUX_INPUTS) },
    Def { amp_out: MUX_AMP, ..w(0x13, MUX, MUX_INPUTS) },
    Def { amp_out: 0x0017_0303, ..w(0x14, 0x0070_000c, &[]) },
    pin(0x15, 0x0040_0001, 0x0000_0020, 0x4000_00fc, &[]),
    Def { knob: 0xff, ..w(0x16, 0x0060_0000, &[0x02, 0x03, 0x04, 0x05]) },
    w(0x17, CAPTURE_AMP, &[0x12]),
    w(0x18, CAPTURE_AMP, &[0x13]),
    w(0x19, 0x00f3_0201, &[]),
    w(0x1a, 0x0003_0201, &[]),
    pin(0x1b, 0x0040_0301, 0x0000_0010, 0x4000_00fb, &[0x1a]),
];

/// The analog DACs, whose stream the speaker and headphones play.
const DACS: [u8; 4] = [0x02, 0x03, 0x04, 0x05];
const SPDIF_OUT: u8 = 0x08;

/// Digital converter control bits (SET_DIGITAL_1).
mod dig {
    pub const ENABLE: u16 = 1 << 0;
    pub const NON_AUDIO: u16 = 1 << 5;
}

#[derive(Clone, Default, snapshot::Snap)]
struct Widget {
    select: u8,
    amp_out: [u8; 2],
    amp_in: [[u8; 2]; MAX_INPUTS],
    format: u16,
    stream: u8,
    pin_control: u8,
    unsolicited: u8,
    power: u8,
    eapd: u8,
    digital: u16,
    processing: u8,
    sdi: u8,
    knob: u8,
    beep: u8,
    config: u32,
}

#[derive(Clone, Default, snapshot::Snap)]
struct Group {
    power: u8,
    unsolicited: u8,
    gpio: [u8; 6],
    subsystem: u32,
}

#[derive(snapshot::Snap)]
pub struct Codec {
    group: Group,
    widgets: Vec<Widget>,
}

impl Default for Codec {
    fn default() -> Self {
        let mut c = Codec { group: Group::default(), widgets: Vec::new() };
        c.reset();
        c
    }
}

fn def(nid: u8) -> Option<&'static Def> {
    WIDGETS.get(nid.checked_sub(FIRST_WIDGET)? as usize).filter(|d| d.nid == nid)
}

/// Linear gain of an output amplifier setting with the function group's
/// default caps: 0x7f is 0 dB, each step 0.75 dB.
fn out_gain(amp: u8) -> f32 {
    if amp & AMP_MUTE != 0 {
        return 0.0;
    }
    let steps = (AFG_AMP_OUT >> 8 & 0x7f) as f32;
    let step_db = ((AFG_AMP_OUT >> 16 & 0x7f) + 1) as f32 * 0.25;
    10f32.powf(((amp & 0x7f) as f32 - steps) * step_db / 20.0)
}

impl Codec {
    pub fn reset(&mut self) {
        self.group = Group { subsystem: SUBSYSTEM_ID, ..Group::default() };
        self.widgets = WIDGETS
            .iter()
            .map(|d| Widget {
                amp_out: [0x7f; 2],
                select: if d.conn == MUX_INPUTS { 2 } else { 0 },
                config: d.config,
                knob: 0x7f,
                ..Widget::default()
            })
            .collect();
    }

    /// Runs `verb`, the low 20 bits of a command, on node `nid` and returns the response.
    pub fn command(&mut self, nid: u8, verb: u32) -> u32 {
        let (id, payload) = match verb >> 16 {
            v @ (verb::SET_FORMAT | verb::SET_AMP | verb::GET_FORMAT | verb::GET_AMP) => (v, verb & 0xffff),
            _ => (verb >> 8, verb & 0xff),
        };
        match nid {
            0 => self.root(id, payload),
            AFG => self.group(id, payload),
            _ => match def(nid) {
                Some(d) => self.widget(d, id, payload),
                None => 0,
            },
        }
    }

    fn root(&self, id: u32, payload: u32) -> u32 {
        match (id, payload as u8) {
            (verb::GET_PARAMETER, param::VENDOR_ID) => VENDOR_ID,
            (verb::GET_PARAMETER, param::REVISION_ID) => REVISION_ID,
            (verb::GET_PARAMETER, param::NODE_COUNT) => (AFG as u32) << 16 | 1,
            _ => 0,
        }
    }

    fn group(&mut self, id: u32, payload: u32) -> u32 {
        let g = &mut self.group;
        let gpio = |v: u32| (v - verb::GET_GPIO_DATA) as usize;
        match id {
            verb::GET_PARAMETER => match payload as u8 {
                param::NODE_COUNT => (FIRST_WIDGET as u32) << 16 | WIDGETS.len() as u32,
                param::FUNCTION_GROUP_TYPE => 0x101,
                param::AFG_CAPS => 0x0001_0d0d,
                param::PCM => AFG_PCM,
                param::STREAM_FORMATS => AFG_FORMATS,
                param::AMP_IN_CAPS => AFG_AMP_IN,
                param::AMP_OUT_CAPS => AFG_AMP_OUT,
                param::POWER_STATES => POWER_STATES,
                param::GPIO_COUNT => GPIO_COUNT,
                _ => 0,
            },
            verb::GET_POWER_STATE => (g.power as u32) << 4 | g.power as u32,
            verb::SET_POWER_STATE => {
                g.power = payload as u8 & 3;
                0
            }
            verb::GET_UNSOLICITED => g.unsolicited as u32,
            verb::SET_UNSOLICITED => {
                g.unsolicited = payload as u8 & 0xbf;
                0
            }
            verb::GET_GPIO_DATA..=verb::GET_GPIO_STICKY => g.gpio[gpio(id)] as u32,
            verb::SET_GPIO_DATA..=verb::SET_GPIO_STICKY => {
                g.gpio[gpio(id | 0x800)] = payload as u8 & 0xf;
                0
            }
            verb::GET_SUBSYSTEM_ID => g.subsystem,
            v @ verb::SET_SUBSYSTEM_ID_0..=0x723 => {
                let shift = 8 * (v - verb::SET_SUBSYSTEM_ID_0);
                g.subsystem = g.subsystem & !(0xff << shift) | payload << shift;
                0
            }
            verb::FUNCTION_RESET => {
                let subsystem = g.subsystem;
                self.reset();
                self.group.subsystem = subsystem;
                0
            }
            _ => 0,
        }
    }

    fn widget(&mut self, d: &Def, id: u32, payload: u32) -> u32 {
        let w = &mut self.widgets[(d.nid - FIRST_WIDGET) as usize];
        match id {
            verb::GET_PARAMETER => widget_param(d, payload as u8),
            verb::GET_CONNECTION_SELECT => w.select as u32,
            verb::SET_CONNECTION_SELECT => {
                if (payload as usize) < d.conn.len() {
                    w.select = payload as u8;
                }
                0
            }
            verb::GET_CONNECTION_LIST => {
                let at = payload as usize & !3;
                (0..4).fold(0, |r, i| r | (d.conn.get(at + i).copied().unwrap_or(0) as u32) << (8 * i))
            }
            verb::GET_PROCESSING_STATE => w.processing as u32,
            verb::SET_PROCESSING_STATE => set(&mut w.processing, payload),
            verb::GET_SDI_SELECT => w.sdi as u32,
            verb::SET_SDI_SELECT => set(&mut w.sdi, payload & 0xf),
            verb::GET_POWER_STATE => (w.power as u32) << 4 | w.power as u32,
            verb::SET_POWER_STATE => set(&mut w.power, payload & 3),
            verb::GET_CONVERTER_STREAM => w.stream as u32,
            verb::SET_CONVERTER_STREAM => set(&mut w.stream, payload),
            verb::GET_PIN_CONTROL => w.pin_control as u32,
            verb::SET_PIN_CONTROL => set(&mut w.pin_control, payload),
            verb::GET_UNSOLICITED => w.unsolicited as u32,
            verb::SET_UNSOLICITED => set(&mut w.unsolicited, payload & 0xbf),
            verb::GET_PIN_SENSE | verb::SET_PIN_SENSE => 0,
            verb::GET_BEEP => w.beep as u32,
            verb::SET_BEEP => set(&mut w.beep, payload),
            verb::GET_EAPD => w.eapd as u32,
            verb::SET_EAPD => set(&mut w.eapd, payload & 7),
            verb::GET_DIGITAL => w.digital as u32,
            verb::SET_DIGITAL_1 => {
                w.digital = w.digital & 0xff00 | payload as u16;
                0
            }
            verb::SET_DIGITAL_2 => {
                w.digital = w.digital & 0xff | (payload as u16) << 8;
                0
            }
            verb::GET_VOLUME_KNOB => w.knob as u32,
            verb::SET_VOLUME_KNOB => set(&mut w.knob, payload),
            verb::GET_CONFIG_DEFAULT => w.config,
            v @ verb::SET_CONFIG_DEFAULT_0..=0x71f => {
                let shift = 8 * (v - verb::SET_CONFIG_DEFAULT_0);
                w.config = w.config & !(0xff << shift) | payload << shift;
                0
            }
            verb::GET_FORMAT => w.format as u32,
            verb::SET_FORMAT => {
                w.format = payload as u16;
                0
            }
            verb::GET_AMP => {
                let side = if payload & 1 << 13 != 0 { 0 } else { 1 };
                if payload & 1 << 15 != 0 { w.amp_out[side] as u32 } else { w.amp_in.get(payload as usize & 0xf).map_or(0, |a| a[side] as u32) }
            }
            verb::SET_AMP => {
                let v = payload as u8;
                let index = (payload >> 8 & 0xf) as usize;
                for (side, bit) in [(0, 13), (1, 12)] {
                    if payload & 1 << bit == 0 {
                        continue;
                    }
                    if payload & 1 << 15 != 0 {
                        w.amp_out[side] = v;
                    }
                    if payload & 1 << 14 != 0
                        && let Some(a) = w.amp_in.get_mut(index)
                    {
                        a[side] = v;
                    }
                }
                0
            }
            _ => 0,
        }
    }

    /// The widgets the driver has set up: pin controls, converter streams,
    /// selected inputs and digital converter settings, for debugging.
    pub fn describe(&self) -> String {
        let mut parts = Vec::new();
        for (d, w) in WIDGETS.iter().zip(&self.widgets) {
            let mut s = Vec::new();
            if w.pin_control != 0 {
                s.push(format!("pin {:#x}", w.pin_control));
            }
            if w.stream != 0 {
                s.push(format!("stream {:#x} fmt {:#x}", w.stream, w.format));
            }
            if w.digital != 0 {
                s.push(format!("dig {:#x}", w.digital));
            }
            if d.conn.len() > 1 && w.select != 0 {
                s.push(format!("sel {}", w.select));
            }
            if w.amp_out != [0x7f; 2] {
                s.push(format!("amp {:02x}/{:02x}", w.amp_out[0], w.amp_out[1]));
            }
            if !s.is_empty() {
                parts.push(format!("{:02x}: {}", d.nid, s.join(" ")));
            }
        }
        parts.join(", ")
    }

    /// Per-channel gain of the converters that carry stream `tag`, or None
    /// when none plays it. The analog DACs apply their amplifiers; the S/PDIF
    /// output plays PCM at full scale. With several, the loudest wins.
    pub fn output_gain(&self, tag: u8) -> Option<[f32; 2]> {
        if tag == 0 {
            return None;
        }
        let widget = |nid: u8| &self.widgets[(nid - FIRST_WIDGET) as usize];
        let analog = DACS.iter().map(|&nid| widget(nid)).filter(|w| w.stream >> 4 == tag).map(|w| [out_gain(w.amp_out[0]), out_gain(w.amp_out[1])]);
        let spdif = widget(SPDIF_OUT);
        let digital = (spdif.stream >> 4 == tag && spdif.digital & (dig::ENABLE | dig::NON_AUDIO) == dig::ENABLE).then_some([1.0; 2]);
        analog.chain(digital).reduce(|a, b| [a[0].max(b[0]), a[1].max(b[1])])
    }
}

fn set(field: &mut u8, payload: u32) -> u32 {
    *field = payload as u8;
    0
}

fn widget_param(d: &Def, p: u8) -> u32 {
    let converter = d.caps >> wcap::TYPE_SHIFT & 0xf <= 1;
    let own = |v: u32, bit: u32| if d.caps & bit != 0 && v != 0 { Some(v) } else { None };
    match p {
        param::WIDGET_CAPS => d.caps,
        param::PCM if converter => own(d.pcm, wcap::FORMAT_OVERRIDE).unwrap_or(AFG_PCM),
        param::STREAM_FORMATS if converter => own(d.formats, wcap::FORMAT_OVERRIDE).unwrap_or(AFG_FORMATS),
        param::PIN_CAPS => d.pin_caps,
        param::AMP_IN_CAPS => own(d.amp_in, wcap::AMP_OVERRIDE).unwrap_or(AFG_AMP_IN),
        param::AMP_OUT_CAPS => own(d.amp_out, wcap::AMP_OVERRIDE).unwrap_or(AFG_AMP_OUT),
        param::CONNECTION_LIST_LENGTH => d.conn.len() as u32,
        param::POWER_STATES if d.caps & 1 << 10 != 0 => POWER_STATES,
        param::VOLUME_KNOB_CAPS => d.knob,
        _ => 0,
    }
}
