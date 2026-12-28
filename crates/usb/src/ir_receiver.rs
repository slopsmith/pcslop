//! Apple's infrared receiver for the Apple Remote, a USB HID device built into
//! early Intel Macs. Nobody points a remote at it here.
//!
//! The descriptors are those of a real one, as `lsusb -v` printed them for
//! James Henstridge (https://lkml.iu.edu/hypermail/linux/kernel/1311.0/02887.html).

use crate::control::{ControlHandler, ControlPipe, Setup, put, string_descriptor};
use crate::{Pid, Reply, UsbDevice};

const STR_MANUFACTURER: u8 = 1;
const STR_PRODUCT: u8 = 2;
const ENDPOINT: u8 = 3;

#[rustfmt::skip]
const DEVICE_DESCRIPTOR: [u8; 18] = [
    18, 0x01,
    0x00, 0x02,         // bcdUSB 2.0
    0x00, 0x00, 0x00,   // class, subclass and protocol come from the interface
    8,                  // bMaxPacketSize0
    0xac, 0x05,         // idVendor: Apple
    0x40, 0x82,         // idProduct
    0x10, 0x01,         // bcdDevice
    STR_MANUFACTURER, STR_PRODUCT, 0,
    1,                  // bNumConfigurations
];

const CONFIG_LEN: usize = 9 + 9 + HID_LEN + 7;
const HID_AT: usize = 9 + 9;
const HID_LEN: usize = 9;

#[rustfmt::skip]
const CONFIG_DESCRIPTOR: [u8; CONFIG_LEN] = [
    // configuration 1: bus powered, remote wakeup, 100 mA
    9, 0x02, CONFIG_LEN as u8, 0, 1, 1, 0, 0xa0, 50,
    // interface 0: HID, no boot protocol
    9, 0x04, 0, 0, 1, 0x03, 0x00, 0x00, 0,
    // HID 1.11
    HID_LEN as u8, 0x21, 0x11, 0x01, 0, 1, 0x22, REPORT_DESCRIPTOR.len() as u8, 0,
    // endpoint 3 IN, interrupt, 64 bytes, every 10 ms
    7, 0x05, 0x80 | ENDPOINT, 0x03, 64, 0, 10,
];

#[rustfmt::skip]
const REPORT_DESCRIPTOR: [u8; 41] = [
    0x06, 0x00, 0xff,   // Usage Page (Vendor Defined)
    0xa1, 0x01,         // Collection (Application)
    0x15, 0x00,         //   Logical Minimum (0)
    0x26, 0xff, 0x00,   //   Logical Maximum (255)
    0x75, 0x08,         //   Report Size (8)
    0x95, 0x04,         //   Report Count (4)
    0x85, 0x24,         //   Report ID (0x24)
    0x09, 0x00,         //   Usage (0)
    0x81, 0x22,         //   Input (Data, Variable, Absolute, No Preferred State)
    0x75, 0x08,         //   Report Size (8)
    0x95, 0x04,         //   Report Count (4)
    0x85, 0x25,         //   Report ID (0x25)
    0x09, 0x00,         //   Usage (0)
    0x81, 0x22,         //   Input (Data, Variable, Absolute, No Preferred State)
    0x75, 0x08,         //   Report Size (8)
    0x95, 0x04,         //   Report Count (4)
    0x85, 0x26,         //   Report ID (0x26)
    0x09, 0x00,         //   Usage (0)
    0x81, 0x22,         //   Input (Data, Variable, Absolute, No Preferred State)
    0xc0,               // End Collection
];

fn string(index: u8) -> Option<&'static str> {
    match index {
        STR_MANUFACTURER => Some("Apple Computer, Inc."),
        STR_PRODUCT => Some("IR Receiver"),
        _ => None,
    }
}

#[derive(Default, snapshot::Snap)]
struct State {
    address: u8,
    config: u8,
    remote_wakeup: bool,
    idle: u8,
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
                0x21 => put(data, &CONFIG_DESCRIPTOR[HID_AT..HID_AT + HID_LEN]),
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
                Some(0)
            }
            (0x80, 0x00) => put(data, &[(self.remote_wakeup as u8) << 1, 0]),
            (0x81 | 0x82, 0x00) => put(data, &[0, 0]),
            (0x00, 0x01 | 0x03) if s.value == 1 => {
                self.remote_wakeup = s.request == 0x03;
                Some(0)
            }
            // The interrupt endpoint never halts.
            (0x02, 0x01 | 0x03) if s.value == 0 => Some(0),
            (0x81, 0x0a) => put(data, &[0]),
            (0x01, 0x0b) if s.value == 0 => Some(0),
            (0xa1, 0x02) => put(data, &[self.idle]),
            (0x21, 0x0a) => {
                self.idle = (s.value >> 8) as u8;
                Some(0)
            }
            _ => None,
        }
    }
}

#[derive(Default, snapshot::Snap)]
pub struct IrReceiver {
    pipe: ControlPipe,
    st: State,
}

impl UsbDevice for IrReceiver {
    fn reset(&mut self) {
        self.pipe.reset();
        self.st = State::default();
    }

    fn address(&self) -> u8 {
        self.st.address
    }

    fn transact(&mut self, pid: Pid, ep: u8, buf: &mut [u8]) -> Reply {
        match (ep, pid) {
            (0, _) => self.pipe.transact(&mut self.st, pid, buf),
            (ENDPOINT, Pid::In) => Reply::Nak,
            _ => Reply::Stall,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(r: &mut IrReceiver, request_type: u8, value: u16, len: u16) -> Vec<u8> {
        let ([v0, v1], [l0, l1]) = (value.to_le_bytes(), len.to_le_bytes());
        assert_eq!(r.transact(Pid::Setup, 0, &mut [request_type, 6, v0, v1, 0, 0, l0, l1]), Reply::Ack(8));
        let mut out = Vec::new();
        loop {
            let mut packet = [0; 8];
            let Reply::Ack(n) = r.transact(Pid::In, 0, &mut packet) else { panic!("no answer to {value:#x}") };
            out.extend(&packet[..n]);
            if n < 8 || out.len() >= len as usize {
                return out;
            }
        }
    }

    #[test]
    fn drivers_find_a_hid_device_whose_descriptors_agree() {
        let mut r = IrReceiver::default();
        let device = read(&mut r, 0x80, 0x100, 18);
        assert_eq!(device[8..12], [0xac, 0x05, 0x40, 0x82]);
        let config = read(&mut r, 0x80, 0x200, 255);
        assert_eq!(config.len(), config[2] as usize);
        let hid = read(&mut r, 0x81, 0x2100, 9);
        assert_eq!(config[18..27], hid);
        assert_eq!(read(&mut r, 0x81, 0x2200, 255).len(), hid[7] as usize);
    }

    #[test]
    fn no_remote_ever_sends_anything() {
        let mut r = IrReceiver::default();
        assert_eq!(r.transact(Pid::In, 3, &mut [0; 64]), Reply::Nak);
        assert_eq!(r.transact(Pid::In, 1, &mut [0; 64]), Reply::Stall);
    }
}
