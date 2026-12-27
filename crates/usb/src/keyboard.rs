//! A USB HID keyboard that speaks the boot protocol (HID 1.11, appendix B.1),
//! for guests without a PS/2 driver such as Mac OS X. Keys arrive as PC
//! scan code set 1 codes, as the PS/2 controller takes them, and leave as
//! HID usages (HID Usage Tables 1.12, section 10).

use std::collections::VecDeque;

use crate::control::{ControlHandler, ControlPipe, Setup, put, string_descriptor};
use crate::{Pid, Reply, UsbDevice};

const QUEUE_LEN: usize = 32;
/// The guest counts as using the keyboard if it polled within this many frames.
const IN_USE_FRAMES: u64 = 100;
/// HID 1.11, 7.2.4: a boot keyboard repeats its report every 500 ms by default.
const DEFAULT_IDLE: u8 = 125;
const ROLLOVER: u8 = 0x01;

const STR_MANUFACTURER: u8 = 1;
const STR_PRODUCT: u8 = 2;
const STR_SERIAL: u8 = 3;
const STR_CONFIG: u8 = 4;

#[rustfmt::skip]
const DEVICE_DESCRIPTOR: [u8; 18] = [
    18, 0x01,
    0x10, 0x01,         // bcdUSB 1.1
    0x00, 0x00, 0x00,   // class, subclass and protocol come from the interface
    8,                  // bMaxPacketSize0
    0x27, 0x06,         // idVendor and idProduct: QEMU's usb-kbd
    0x01, 0x00,
    0x00, 0x00,         // bcdDevice
    STR_MANUFACTURER, STR_PRODUCT, STR_SERIAL,
    1,                  // bNumConfigurations
];

#[rustfmt::skip]
const HID_DESCRIPTOR: [u8; 9] = [
    9, 0x21,
    0x11, 0x01,         // bcdHID 1.11
    0x00,               // bCountryCode
    1,
    0x22, REPORT_DESCRIPTOR.len() as u8, 0,
];

const CONFIG_LEN: usize = 9 + 9 + 9 + 7;

#[rustfmt::skip]
const CONFIG_DESCRIPTOR: [u8; CONFIG_LEN] = {
    let mut d = [
        // configuration
        9, 0x02, CONFIG_LEN as u8, 0,
        1,                  // bNumInterfaces
        1,                  // bConfigurationValue
        STR_CONFIG,
        0xa0,               // bus powered, remote wakeup
        50,                 // 100 mA
        // interface 0: HID, boot interface, keyboard
        9, 0x04, 0, 0, 1, 0x03, 0x01, 0x01, 0,
        // HID descriptor, filled in below
        0, 0, 0, 0, 0, 0, 0, 0, 0,
        // endpoint 1 IN, interrupt, 8 bytes, every 10 ms
        7, 0x05, 0x81, 0x03, 8, 0, 10,
    ];
    let mut i = 0;
    while i < HID_DESCRIPTOR.len() {
        d[18 + i] = HID_DESCRIPTOR[i];
        i += 1;
    }
    d
};

/// The boot keyboard report descriptor from HID 1.11, appendix E.6.
#[rustfmt::skip]
const REPORT_DESCRIPTOR: [u8; 63] = [
    0x05, 0x01,         // Usage Page (Generic Desktop)
    0x09, 0x06,         // Usage (Keyboard)
    0xa1, 0x01,         // Collection (Application)
    0x05, 0x07,         //   Usage Page (Key Codes)
    0x19, 0xe0,         //   Usage Minimum (224)
    0x29, 0xe7,         //   Usage Maximum (231)
    0x15, 0x00,         //   Logical Minimum (0)
    0x25, 0x01,         //   Logical Maximum (1)
    0x75, 0x01,         //   Report Size (1)
    0x95, 0x08,         //   Report Count (8)
    0x81, 0x02,         //   Input (Data, Variable, Absolute): modifiers
    0x95, 0x01,         //   Report Count (1)
    0x75, 0x08,         //   Report Size (8)
    0x81, 0x01,         //   Input (Constant): reserved
    0x95, 0x05,         //   Report Count (5)
    0x75, 0x01,         //   Report Size (1)
    0x05, 0x08,         //   Usage Page (LEDs)
    0x19, 0x01,         //   Usage Minimum (1)
    0x29, 0x05,         //   Usage Maximum (5)
    0x91, 0x02,         //   Output (Data, Variable, Absolute): LEDs
    0x95, 0x01,         //   Report Count (1)
    0x75, 0x03,         //   Report Size (3)
    0x91, 0x01,         //   Output (Constant): padding
    0x95, 0x06,         //   Report Count (6)
    0x75, 0x08,         //   Report Size (8)
    0x15, 0x00,         //   Logical Minimum (0)
    0x25, 0xff,         //   Logical Maximum (255)
    0x05, 0x07,         //   Usage Page (Key Codes)
    0x19, 0x00,         //   Usage Minimum (0)
    0x29, 0xff,         //   Usage Maximum (255)
    0x81, 0x00,         //   Input (Data, Array): keys
    0xc0,               // End Collection
];

type Report = [u8; 8];

fn string(index: u8) -> Option<&'static str> {
    Some(match index {
        STR_MANUFACTURER => "pcslop",
        STR_PRODUCT => "pcslop USB Keyboard",
        STR_SERIAL => "1",
        STR_CONFIG => "HID Keyboard",
        _ => return None,
    })
}

/// The HID usage of a set 1 scan code; extended keys carry 0xE0 in the high byte.
fn usage(code: u16) -> Option<u8> {
    Some(match code {
        0x01 => 0x29,
        0x02..=0x0a => 0x1e + (code - 0x02) as u8,
        0x0b => 0x27,
        0x0c => 0x2d,
        0x0d => 0x2e,
        0x0e => 0x2a,
        0x0f => 0x2b,
        0x10 => 0x14,
        0x11 => 0x1a,
        0x12 => 0x08,
        0x13 => 0x15,
        0x14 => 0x17,
        0x15 => 0x1c,
        0x16 => 0x18,
        0x17 => 0x0c,
        0x18 => 0x12,
        0x19 => 0x13,
        0x1a => 0x2f,
        0x1b => 0x30,
        0x1c => 0x28,
        0x1d => 0xe0,
        0x1e => 0x04,
        0x1f => 0x16,
        0x20 => 0x07,
        0x21 => 0x09,
        0x22 => 0x0a,
        0x23 => 0x0b,
        0x24 => 0x0d,
        0x25 => 0x0e,
        0x26 => 0x0f,
        0x27 => 0x33,
        0x28 => 0x34,
        0x29 => 0x35,
        0x2a => 0xe1,
        0x2b => 0x31,
        0x2c => 0x1d,
        0x2d => 0x1b,
        0x2e => 0x06,
        0x2f => 0x19,
        0x30 => 0x05,
        0x31 => 0x11,
        0x32 => 0x10,
        0x33 => 0x36,
        0x34 => 0x37,
        0x35 => 0x38,
        0x36 => 0xe5,
        0x37 => 0x55,
        0x38 => 0xe2,
        0x39 => 0x2c,
        0x3a => 0x39,
        0x3b..=0x44 => 0x3a + (code - 0x3b) as u8,
        0x45 => 0x53,
        0x46 => 0x47,
        0x47 => 0x5f,
        0x48 => 0x60,
        0x49 => 0x61,
        0x4a => 0x56,
        0x4b => 0x5c,
        0x4c => 0x5d,
        0x4d => 0x5e,
        0x4e => 0x57,
        0x4f => 0x59,
        0x50 => 0x5a,
        0x51 => 0x5b,
        0x52 => 0x62,
        0x53 => 0x63,
        0x56 => 0x64,
        0x57 => 0x44,
        0x58 => 0x45,
        0x59 => 0x67,
        0x70 => 0x88,
        0x73 => 0x87,
        0x79 => 0x8a,
        0x7b => 0x8b,
        0x7d => 0x89,
        0xe01c => 0x58,
        0xe01d => 0xe4,
        0xe020 => 0x7f,
        0xe02e => 0x81,
        0xe030 => 0x80,
        0xe035 => 0x54,
        0xe037 => 0x46,
        0xe038 => 0xe6,
        0xe047 => 0x4a,
        0xe048 => 0x52,
        0xe049 => 0x4b,
        0xe04b => 0x50,
        0xe04d => 0x4f,
        0xe04f => 0x4d,
        0xe050 => 0x51,
        0xe051 => 0x4e,
        0xe052 => 0x49,
        0xe053 => 0x4c,
        0xe05b => 0xe3,
        0xe05c => 0xe7,
        0xe05d => 0x65,
        0xe05e => 0x66,
        _ => return None,
    })
}

#[derive(snapshot::Snap)]
struct State {
    address: u8,
    config: u8,
    remote_wakeup: bool,
    /// 0 for the boot protocol, 1 for the report protocol; the report is the same.
    protocol: u8,
    /// HID idle rate in units of 4 ms; 0 reports only on change.
    idle: u8,
    leds: u8,
    next_idle: u64,
    frame: u64,
    last_poll: Option<u64>,
    modifiers: u8,
    /// Usages of the non-modifier keys held, in the order they went down.
    keys: Vec<u8>,
    /// Reports not yet sent, oldest first.
    queue: VecDeque<Report>,
    wakeup: bool,
}

impl Default for State {
    fn default() -> Self {
        State {
            address: 0,
            config: 0,
            remote_wakeup: false,
            protocol: 1,
            idle: DEFAULT_IDLE,
            leds: 0,
            next_idle: 0,
            frame: 0,
            last_poll: None,
            modifiers: 0,
            keys: Vec::new(),
            queue: VecDeque::new(),
            wakeup: false,
        }
    }
}

impl State {
    fn report(&self) -> Report {
        let mut r = [0; 8];
        r[0] = self.modifiers;
        if self.keys.len() > 6 {
            r[2..].fill(ROLLOVER);
        } else {
            r[2..2 + self.keys.len()].copy_from_slice(&self.keys);
        }
        r
    }

    fn report_now(&mut self) -> Report {
        self.queue.pop_front().unwrap_or_else(|| self.report())
    }
}

impl ControlHandler for State {
    fn control(&mut self, s: &Setup, data: &mut [u8]) -> Option<usize> {
        let [index, kind] = s.value.to_le_bytes();
        if s.request_type & 0x1f == 1 && s.index != 0 {
            return None;
        }
        match (s.request_type, s.request) {
            (0x80, 0x06) => match kind {
                0x01 => put(data, &DEVICE_DESCRIPTOR),
                0x02 if index == 0 => put(data, &CONFIG_DESCRIPTOR),
                0x03 => string_descriptor(index, string, data),
                _ => None,
            },
            (0x81, 0x06) => match kind {
                0x21 => put(data, &HID_DESCRIPTOR),
                0x22 => put(data, &REPORT_DESCRIPTOR),
                _ => None,
            },
            (0x00, 0x05) => {
                self.address = (s.value & 0x7f) as u8;
                Some(0)
            }
            (0x80, 0x08) => put(data, &[self.config]),
            (0x00, 0x09) if s.value <= 1 => {
                self.config = s.value as u8;
                self.queue.clear();
                if self.modifiers != 0 || !self.keys.is_empty() {
                    self.queue.push_back(self.report());
                }
                Some(0)
            }
            (0x80, 0x00) => put(data, &[(self.remote_wakeup as u8) << 1, 0]),
            (0x81 | 0x82, 0x00) => put(data, &[0, 0]),
            (0x00, 0x01 | 0x03) if s.value == 1 => {
                self.remote_wakeup = s.request == 0x03;
                Some(0)
            }
            (0x02, 0x01 | 0x03) if s.value == 0 => Some(0),
            (0x81, 0x0a) => put(data, &[0]),
            (0x01, 0x0b) if s.value == 0 => Some(0),
            // HID class requests (HID 1.11, 7.2).
            (0xa1, 0x01) => {
                let r = self.report_now();
                put(data, &r)
            }
            (0x21, 0x09) => {
                self.leds = data.first().copied().unwrap_or(0) & 0x1f;
                Some(0)
            }
            (0xa1, 0x02) => put(data, &[self.idle]),
            (0x21, 0x0a) => {
                self.idle = (s.value >> 8) as u8;
                self.next_idle = self.frame + 4 * self.idle as u64;
                Some(0)
            }
            (0xa1, 0x03) => put(data, &[self.protocol]),
            (0x21, 0x0b) if s.value <= 1 => {
                self.protocol = s.value as u8;
                Some(0)
            }
            _ => None,
        }
    }
}

#[derive(Default, snapshot::Snap)]
pub struct Keyboard {
    pipe: ControlPipe,
    st: State,
}

impl Keyboard {
    pub fn new() -> Self {
        Self::default()
    }

    /// Presses or releases the key with set 1 scan code `code` (0xE0xx for
    /// extended keys). Keys with no HID usage are ignored.
    pub fn key(&mut self, code: u16, pressed: bool) {
        let Some(u) = usage(code) else { return };
        let st = &mut self.st;
        let changed = if (0xe0..=0xe7).contains(&u) {
            let bit = 1 << (u - 0xe0);
            let old = st.modifiers;
            st.modifiers = if pressed { old | bit } else { old & !bit };
            old != st.modifiers
        } else if pressed {
            !st.keys.contains(&u) && {
                st.keys.push(u);
                true
            }
        } else {
            let before = st.keys.len();
            st.keys.retain(|&k| k != u);
            before != st.keys.len()
        };
        if !changed || st.config == 0 {
            return;
        }
        let r = st.report();
        if st.queue.len() >= QUEUE_LEN {
            st.queue.pop_front();
        }
        st.queue.push_back(r);
        if st.remote_wakeup {
            st.wakeup = true;
        }
    }

    /// The LEDs the guest last set: bit 0 Num Lock, 1 Caps Lock, 2 Scroll Lock.
    pub fn leds(&self) -> u8 {
        self.st.leds
    }

    /// Whether the guest has configured the keyboard and is polling it.
    pub fn in_use(&self) -> bool {
        self.st.config != 0 && self.st.last_poll.is_some_and(|f| self.st.frame - f < IN_USE_FRAMES)
    }

    fn interrupt_in(&mut self, buf: &mut [u8]) -> Reply {
        let st = &mut self.st;
        st.last_poll = Some(st.frame);
        let idle_due = st.idle != 0 && st.frame >= st.next_idle;
        if st.queue.is_empty() && !idle_due {
            return Reply::Nak;
        }
        st.next_idle = st.frame + 4 * st.idle as u64;
        let r = st.report_now();
        let n = r.len().min(buf.len());
        buf[..n].copy_from_slice(&r[..n]);
        Reply::Ack(n)
    }
}

impl UsbDevice for Keyboard {
    fn reset(&mut self) {
        self.pipe.reset();
        let State { frame, modifiers, ref mut keys, .. } = self.st;
        let keys = std::mem::take(keys);
        self.st = State { frame, modifiers, keys, ..State::default() };
    }

    fn address(&self) -> u8 {
        self.st.address
    }

    fn transact(&mut self, pid: Pid, ep: u8, buf: &mut [u8]) -> Reply {
        match (ep, pid) {
            (0, _) => self.pipe.transact(&mut self.st, pid, buf),
            (1, Pid::In) => self.interrupt_in(buf),
            _ => Reply::Stall,
        }
    }

    fn start_frame(&mut self, frame: u64) {
        self.st.frame = frame;
    }

    fn take_wakeup(&mut self) -> bool {
        std::mem::take(&mut self.st.wakeup)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: u16 = 0x1e;
    const B: u16 = 0x30;
    const LSHIFT: u16 = 0x2a;
    const LALT: u16 = 0x38;
    const UP: u16 = 0xe048;

    /// Runs a whole control transfer with 8-byte packets, as a host would.
    fn control(k: &mut Keyboard, setup: [u8; 8], out: &[u8]) -> Result<Vec<u8>, ()> {
        let mut s = setup;
        if k.transact(Pid::Setup, 0, &mut s) != Reply::Ack(8) {
            return Err(());
        }
        let mut data = Vec::new();
        if setup[0] & 0x80 != 0 {
            loop {
                let mut buf = [0u8; 8];
                match k.transact(Pid::In, 0, &mut buf) {
                    Reply::Ack(n) => data.extend_from_slice(&buf[..n]),
                    _ => return Err(()),
                }
                if data.len() >= u16::from_le_bytes([setup[6], setup[7]]) as usize || data.len() % 8 != 0 {
                    break;
                }
            }
            k.transact(Pid::Out, 0, &mut []);
        } else {
            for chunk in out.chunks(8) {
                let mut buf = chunk.to_vec();
                if k.transact(Pid::Out, 0, &mut buf) != Reply::Ack(chunk.len()) {
                    return Err(());
                }
            }
            if k.transact(Pid::In, 0, &mut []) != Reply::Ack(0) {
                return Err(());
            }
        }
        Ok(data)
    }

    fn configured() -> Keyboard {
        let mut k = Keyboard::new();
        control(&mut k, [0x00, 0x09, 1, 0, 0, 0, 0, 0], &[]).unwrap();
        k
    }

    fn poll(k: &mut Keyboard) -> Option<Report> {
        let mut buf = [0; 8];
        match k.transact(Pid::In, 1, &mut buf) {
            Reply::Ack(8) => Some(buf),
            _ => None,
        }
    }

    #[test]
    fn interface_is_a_boot_keyboard() {
        let mut k = Keyboard::new();
        let cfg = control(&mut k, [0x80, 0x06, 0, 2, 0, 0, CONFIG_LEN as u8, 0], &[]).unwrap();
        assert_eq!(&cfg[9 + 5..9 + 8], [0x03, 0x01, 0x01], "class HID, boot subclass, keyboard protocol");
    }

    #[test]
    fn key_press_and_release_come_as_two_reports() {
        let mut k = configured();
        k.key(A, true);
        k.key(A, false);
        assert_eq!(poll(&mut k), Some([0, 0, 0x04, 0, 0, 0, 0, 0]));
        assert_eq!(poll(&mut k), Some([0, 0, 0, 0, 0, 0, 0, 0]));
    }

    #[test]
    fn keys_held_through_a_reset_are_reported_once_configured() {
        let mut k = Keyboard::new();
        k.key(LALT, true);
        k.key(A, true);
        k.key(A, false);
        k.reset();
        control(&mut k, [0x00, 0x09, 1, 0, 0, 0, 0, 0], &[]).unwrap();
        control(&mut k, [0x21, 0x0a, 0, 0, 0, 0, 0, 0], &[]).unwrap();
        assert_eq!(poll(&mut k), Some([0x04, 0, 0, 0, 0, 0, 0, 0]), "a Mac would not see Option held at its start");
        assert_eq!(poll(&mut k), None);
    }

    #[test]
    fn nothing_new_is_a_nak() {
        let mut k = configured();
        control(&mut k, [0x21, 0x0a, 0, 0, 0, 0, 0, 0], &[]).unwrap();
        assert_eq!(poll(&mut k), None);
    }

    #[test]
    fn modifiers_go_in_the_first_byte() {
        let mut k = configured();
        k.key(LSHIFT, true);
        k.key(B, true);
        poll(&mut k);
        assert_eq!(poll(&mut k), Some([0x02, 0, 0x05, 0, 0, 0, 0, 0]));
    }

    #[test]
    fn extended_keys_map_to_their_own_usages() {
        let mut k = configured();
        k.key(UP, true);
        assert_eq!(poll(&mut k).unwrap()[2], 0x52);
    }

    #[test]
    fn seventh_key_reports_rollover() {
        let mut k = configured();
        for code in 0x10..0x17 {
            k.key(code, true);
        }
        let last = std::iter::from_fn(|| poll(&mut k)).take(7).last().unwrap();
        assert_eq!(last[2..], [ROLLOVER; 6]);
    }

    #[test]
    fn repeated_press_of_a_held_key_adds_no_report() {
        let mut k = configured();
        control(&mut k, [0x21, 0x0a, 0, 0, 0, 0, 0, 0], &[]).unwrap();
        k.key(A, true);
        k.key(A, true);
        poll(&mut k);
        assert_eq!(poll(&mut k), None);
    }

    #[test]
    fn unmapped_scan_code_is_ignored() {
        let mut k = configured();
        control(&mut k, [0x21, 0x0a, 0, 0, 0, 0, 0, 0], &[]).unwrap();
        k.key(0x7f, true);
        assert_eq!(poll(&mut k), None);
    }

    #[test]
    fn set_report_sets_the_leds() {
        let mut k = configured();
        control(&mut k, [0x21, 0x09, 0, 2, 0, 0, 1, 0], &[0b010]).unwrap();
        assert_eq!(k.leds(), 0b010);
    }

    #[test]
    fn boot_protocol_can_be_selected_and_read_back() {
        let mut k = configured();
        control(&mut k, [0x21, 0x0b, 0, 0, 0, 0, 0, 0], &[]).unwrap();
        assert_eq!(control(&mut k, [0xa1, 0x03, 0, 0, 0, 0, 1, 0], &[]).unwrap(), [0]);
    }

    #[test]
    fn idle_rate_repeats_the_current_state() {
        let mut k = configured();
        k.key(A, true);
        poll(&mut k);
        k.start_frame(DEFAULT_IDLE as u64 * 4);
        assert_eq!(poll(&mut k), Some([0, 0, 0x04, 0, 0, 0, 0, 0]));
    }

    #[test]
    fn in_use_needs_configuration_and_recent_polling() {
        let mut k = Keyboard::new();
        poll(&mut k);
        assert!(!k.in_use());
        let mut k = configured();
        poll(&mut k);
        assert!(k.in_use());
        k.start_frame(IN_USE_FRAMES + 1);
        assert!(!k.in_use());
    }
}
