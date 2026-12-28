//! Microsoft's Xbox Controller S (045e:0289): a gamepad that speaks XID, the
//! Xbox's relative of HID without report descriptors.
//!
//! Requests and reports follow xemu's hw/xbox/xid.c and xid-gamepad.c
//! (Copyright (c) 2013 espes, (c) 2017 Jannik Vogel, (c) 2018-2021 Matt
//! Borgerson, LGPL-2.0-or-later), the descriptors and the rest
//! https://xboxdevwiki.net/Xbox_Input_Devices.

use crate::control::{ControlHandler, ControlPipe, Setup, put};
use crate::{Pid, Reply, UsbDevice};

const IN_ENDPOINT: u8 = 1;
const OUT_ENDPOINT: u8 = 2;

#[rustfmt::skip]
const DEVICE_DESCRIPTOR: [u8; 18] = [
    18, 0x01,
    0x10, 0x01,         // bcdUSB 1.10
    0, 0, 0,            // class, subclass and protocol: per interface
    8,                  // bMaxPacketSize0
    0x5e, 0x04,         // idVendor: Microsoft
    0x89, 0x02,         // idProduct: Xbox Controller S
    0x21, 0x01,         // bcdDevice 1.21
    0, 0, 0,            // no strings
    1,                  // bNumConfigurations
];

#[rustfmt::skip]
const CONFIG_DESCRIPTOR: [u8; 32] = [
    9, 0x02, 32, 0, 1, 1, 0, 0x80, 50,          // bus powered, 100 mA
    9, 0x04, 0, 0, 2, 0x58, 0x42, 0, 0,         // XID
    7, 0x05, 0x80 | IN_ENDPOINT, 0x03, 32, 0, 4,
    7, 0x05, OUT_ENDPOINT, 0x03, 32, 0, 4,
];

#[rustfmt::skip]
const XID_DESCRIPTOR: [u8; 16] = [
    16, 0x42,
    0x00, 0x01,         // bcdXid 1.00
    1, 2,               // gamepad, Controller S
    INPUT_LEN as u8, OUTPUT_LEN as u8,
    0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
];

const INPUT_LEN: usize = 20;
const OUTPUT_LEN: usize = 6;

/// Everything a player can move on a gamepad.
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug, snapshot::Snap)]
pub struct GamepadState {
    /// Buttons that are either up or down, as `button` bits.
    pub buttons: u16,
    /// How far each of the `pressure` buttons and triggers is down.
    pub pressures: [u8; 8],
    /// Left X and Y, then right X and Y. Right and up are positive.
    pub sticks: [i16; 4],
}

pub mod button {
    pub const UP: u16 = 1 << 0;
    pub const DOWN: u16 = 1 << 1;
    pub const LEFT: u16 = 1 << 2;
    pub const RIGHT: u16 = 1 << 3;
    pub const START: u16 = 1 << 4;
    pub const BACK: u16 = 1 << 5;
    pub const LEFT_STICK: u16 = 1 << 6;
    pub const RIGHT_STICK: u16 = 1 << 7;
}

pub mod pressure {
    pub const A: usize = 0;
    pub const B: usize = 1;
    pub const X: usize = 2;
    pub const Y: usize = 3;
    pub const BLACK: usize = 4;
    pub const WHITE: usize = 5;
    pub const LEFT_TRIGGER: usize = 6;
    pub const RIGHT_TRIGGER: usize = 7;
}

/// One thing on a gamepad that moves.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Control {
    Button(u16),
    Pressure(usize),
    Stick(usize),
}

impl Control {
    pub const NAMES: [(&str, Control); 20] = [
        ("up", Control::Button(button::UP)),
        ("down", Control::Button(button::DOWN)),
        ("left", Control::Button(button::LEFT)),
        ("right", Control::Button(button::RIGHT)),
        ("start", Control::Button(button::START)),
        ("back", Control::Button(button::BACK)),
        ("ls", Control::Button(button::LEFT_STICK)),
        ("rs", Control::Button(button::RIGHT_STICK)),
        ("a", Control::Pressure(pressure::A)),
        ("b", Control::Pressure(pressure::B)),
        ("x", Control::Pressure(pressure::X)),
        ("y", Control::Pressure(pressure::Y)),
        ("black", Control::Pressure(pressure::BLACK)),
        ("white", Control::Pressure(pressure::WHITE)),
        ("lt", Control::Pressure(pressure::LEFT_TRIGGER)),
        ("rt", Control::Pressure(pressure::RIGHT_TRIGGER)),
        ("lx", Control::Stick(0)),
        ("ly", Control::Stick(1)),
        ("rx", Control::Stick(2)),
        ("ry", Control::Stick(3)),
    ];

    pub fn by_name(name: &str) -> Option<Control> {
        Control::NAMES.iter().find(|(n, _)| *n == name).map(|(_, c)| *c)
    }

    /// The value of this control when it is as far down, right or up as it goes.
    pub fn full(self) -> i32 {
        match self {
            Control::Button(_) => 1,
            Control::Pressure(_) => u8::MAX as i32,
            Control::Stick(_) => i16::MAX as i32,
        }
    }
}

impl GamepadState {
    /// Moves one control. Values past its range go to the end of it.
    pub fn set(&mut self, control: Control, v: i32) {
        match control {
            Control::Button(bit) if v != 0 => self.buttons |= bit,
            Control::Button(bit) => self.buttons &= !bit,
            Control::Pressure(n) => self.pressures[n] = v.clamp(0, u8::MAX as i32) as u8,
            Control::Stick(n) => self.sticks[n] = v.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
        }
    }

    /// Both states as if one player held both gamepads.
    pub fn merge(&self, other: &GamepadState) -> GamepadState {
        GamepadState {
            buttons: self.buttons | other.buttons,
            pressures: std::array::from_fn(|n| self.pressures[n].max(other.pressures[n])),
            sticks: std::array::from_fn(|n| self.sticks[n].saturating_add(other.sticks[n])),
        }
    }

    fn report(&self) -> [u8; INPUT_LEN] {
        let mut r = [0; INPUT_LEN];
        r[1] = INPUT_LEN as u8;
        r[2] = self.buttons as u8;
        r[4..12].copy_from_slice(&self.pressures);
        for (to, v) in r[12..].chunks_mut(2).zip(self.sticks) {
            to.copy_from_slice(&v.to_le_bytes());
        }
        r
    }
}

#[derive(Default, snapshot::Snap)]
struct State {
    address: u8,
    config: u8,
    input: GamepadState,
    /// What the interrupt endpoint reported last.
    reported: Option<GamepadState>,
    rumble: [u16; 2],
}

impl State {
    fn output(&mut self, report: &[u8]) {
        if let [_, len, l0, l1, r0, r1] = *report
            && len as usize == OUTPUT_LEN
        {
            self.rumble = [u16::from_le_bytes([l0, l1]), u16::from_le_bytes([r0, r1])];
        }
    }
}

impl ControlHandler for State {
    fn control(&mut self, s: &Setup, data: &mut [u8]) -> Option<usize> {
        const INPUT: u16 = 0x0100;
        const OUTPUT: u16 = 0x0200;
        let [index, kind] = s.value.to_le_bytes();
        if s.request_type & 0x1f == 1 && s.index != 0 {
            return None;
        }
        match (s.request_type, s.request) {
            (0x80, 0x06) => match kind {
                0x01 => put(data, &DEVICE_DESCRIPTOR),
                0x02 if index == 0 => put(data, &CONFIG_DESCRIPTOR),
                _ => None,
            },
            (0x00, 0x05) => {
                self.address = (s.value & 0x7f) as u8;
                Some(0)
            }
            (0x80, 0x08) => put(data, &[self.config]),
            (0x00, 0x09) if s.value <= 1 => {
                self.config = s.value as u8;
                self.reported = None;
                Some(0)
            }
            (0x80..=0x82, 0x00) => put(data, &[0, 0]),
            // The endpoints never halt.
            (0x02, 0x01 | 0x03) if s.value == 0 => Some(0),
            (0x81, 0x0a) => put(data, &[0]),
            (0x01, 0x0b) if s.value == 0 => Some(0),
            (0xc1, 0x06) if s.value == 0x4200 => put(data, &XID_DESCRIPTOR),
            (0xc1, 0x01) => {
                let mut every_bit = [0xff; INPUT_LEN];
                every_bit[0] = 0;
                every_bit[3] = 0;
                match s.value {
                    INPUT => {
                        every_bit[1] = INPUT_LEN as u8;
                        put(data, &every_bit)
                    }
                    OUTPUT => put(data, &[0, OUTPUT_LEN as u8, 0xff, 0xff, 0xff, 0xff]),
                    _ => None,
                }
            }
            (0xa1, 0x01) if s.value == INPUT && data.len() <= INPUT_LEN => put(data, &self.input.report()),
            (0x21, 0x09) if s.value == OUTPUT => {
                self.output(data);
                Some(0)
            }
            _ => None,
        }
    }
}

#[derive(Default, snapshot::Snap)]
pub struct Gamepad {
    pipe: ControlPipe,
    st: State,
}

impl Gamepad {
    pub fn state(&self) -> GamepadState {
        self.st.input
    }

    pub fn input(&mut self, state: GamepadState) {
        self.st.input = state;
    }

    /// How hard the guest wants the left (low frequency) and right motors to run.
    pub fn rumble(&self) -> [u16; 2] {
        self.st.rumble
    }
}

impl UsbDevice for Gamepad {
    fn reset(&mut self) {
        self.pipe.reset();
        self.st = State { input: self.st.input, ..State::default() };
    }

    fn address(&self) -> u8 {
        self.st.address
    }

    fn transact(&mut self, pid: Pid, ep: u8, buf: &mut [u8]) -> Reply {
        match (ep, pid) {
            (0, _) => self.pipe.transact(&mut self.st, pid, buf),
            _ if self.st.config == 0 => Reply::Stall,
            (IN_ENDPOINT, Pid::In) if self.st.reported == Some(self.st.input) => Reply::Nak,
            (IN_ENDPOINT, Pid::In) => {
                self.st.reported = Some(self.st.input);
                Reply::Ack(put(buf, &self.st.input.report()).unwrap_or(0))
            }
            (OUT_ENDPOINT, Pid::Out) => {
                self.st.output(buf);
                Reply::Ack(buf.len())
            }
            _ => Reply::Stall,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::request;

    fn configured() -> Gamepad {
        let mut g = Gamepad::default();
        request(&mut g, 0x00, 9, 1, 0, &mut []).unwrap();
        g
    }

    #[test]
    fn a_report_comes_only_after_something_moved() {
        let mut g = configured();
        let mut r = [0; 32];
        assert_eq!(g.transact(Pid::In, IN_ENDPOINT, &mut r), Reply::Ack(20), "the first one tells where everything is");
        assert_eq!(g.transact(Pid::In, IN_ENDPOINT, &mut r), Reply::Nak);
        let mut s = GamepadState::default();
        for (control, v) in [("start", 1), ("a", 255), ("rt", 0x80), ("ly", -2)] {
            s.set(Control::by_name(control).unwrap(), v);
        }
        g.input(s);
        assert_eq!(g.transact(Pid::In, IN_ENDPOINT, &mut r), Reply::Ack(20));
        assert_eq!(r[..20], [0, 20, 0x10, 0, 255, 0, 0, 0, 0, 0, 0, 0x80, 0, 0, 0xfe, 0xff, 0, 0, 0, 0]);
        let mut same = [0; 20];
        assert_eq!(request(&mut g, 0xa1, 1, 0x100, 0, &mut same), Some(20));
        assert_eq!(same, r[..20]);
        assert_eq!(request(&mut g, 0xa1, 1, 0x100, 0, &mut r), None, "longer than the report");
    }

    #[test]
    fn both_ways_of_sending_a_report_run_the_motors() {
        let mut g = configured();
        assert_eq!(g.transact(Pid::Out, OUT_ENDPOINT, &mut [0, 6, 0x34, 0x12, 0x78, 0x56]), Reply::Ack(6));
        assert_eq!(g.rumble(), [0x1234, 0x5678]);
        request(&mut g, 0x21, 9, 0x200, 0, &mut [0, 6, 1, 0, 2, 0]).unwrap();
        assert_eq!(g.rumble(), [1, 2]);
        g.transact(Pid::Out, OUT_ENDPOINT, &mut [0, 5, 9, 9, 9, 9]);
        assert_eq!(g.rumble(), [1, 2], "a real one ignores a report with another length");
    }

    #[test]
    fn a_driver_finds_a_controller_s_whose_descriptors_agree() {
        let mut g = Gamepad::default();
        let mut d = [0; 255];
        assert_eq!(request(&mut g, 0x80, 6, 0x200, 0, &mut d), Some(32));
        assert_eq!((d[2], d[14], d[15]), (32, 0x58, 0x42));
        assert_eq!(request(&mut g, 0xc1, 6, 0x4200, 0, &mut d), Some(16));
        assert_eq!(d[4..8], [1, 2, 20, 6]);
        for (kind, len) in [(0x100, 20), (0x200, 6)] {
            assert_eq!(request(&mut g, 0xc1, 1, kind, 0, &mut d), Some(len));
            assert_eq!(d[1] as usize, len);
        }
    }

    #[test]
    fn controls_stop_at_the_ends_of_their_range() {
        let mut s = GamepadState::default();
        s.set(Control::Stick(0), 40_000);
        s.set(Control::Stick(1), -40_000);
        s.set(Control::Pressure(pressure::B), 300);
        assert_eq!((s.sticks[0], s.sticks[1], s.pressures[pressure::B]), (i16::MAX, i16::MIN, 255));
        let twice = s.merge(&s);
        assert_eq!(twice, s);
    }
}
