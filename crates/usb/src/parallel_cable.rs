//! A USB to parallel cable around WCH's CH340S, which drivers see as a printer
//! class device (USB Device Class Definition for Printing Devices 1.1).
//!
//! The descriptors are those that lsusb printed for a real cable in
//! https://bugs.launchpad.net/ubuntu/+source/cups/+bug/910272/comments/35.

use parallel::Peripheral;
use snapshot::{Error, Reader, Result, Snap, Writer};

use crate::control::{ControlHandler, ControlPipe, Setup, put, string_descriptor};
use crate::{Pid, Reply, UsbDevice};

#[rustfmt::skip]
const DEVICE_DESCRIPTOR: [u8; 18] = [
    18, 0x01,
    0x10, 0x01,         // bcdUSB 1.10
    0, 0, 0,            // class, subclass and protocol: per interface
    8,                  // bMaxPacketSize0
    0x86, 0x1a,         // idVendor: QinHeng Electronics (WCH)
    0x84, 0x75,         // idProduct: CH340S
    0x54, 0x02,         // bcdDevice 2.54
    0, 2, 0,            // manufacturer, product and serial number strings
    1,                  // bNumConfigurations
];

const MAX_PACKET: usize = 32;

/// Mac OS X 10.5 never finds a second printer setting: it compares the protocol of the one before.
#[rustfmt::skip]
const CONFIG_DESCRIPTOR: [u8; 32] = [
    9, 0x02, 32, 0, 1, 1, 0, 0x80, 48,
    9, 0x04, 0, 0, 2, 0x07, 0x01, 0x02, 0,      // printer, bidirectional
    7, 0x05, 0x82, 0x02, MAX_PACKET as u8, 0, 0,
    7, 0x05, 0x02, 0x02, MAX_PACKET as u8, 0, 0,
];

fn string(index: u8) -> Option<&'static str> {
    (index == 2).then_some("USB2.0-Print")
}

const PAPER_EMPTY: u8 = 1 << 5;
const SELECTED: u8 = 1 << 4;
const NO_ERROR: u8 = 1 << 3;

#[derive(Default, Snap)]
struct State {
    address: u8,
    config: u8,
    /// Data from the host that the peripheral has not taken yet.
    held: Vec<u8>,
    /// The last packet to the host was a full one, so an empty one has to end the transfer.
    full: bool,
}

struct Handler<'a> {
    st: &'a mut State,
    peripheral: &'a mut dyn Peripheral,
}

impl Handler<'_> {
    fn device_id(&self, data: &mut [u8]) -> Option<usize> {
        let id = self.peripheral.device_id().as_bytes();
        let mut answer = (id.len() as u16 + 2).to_be_bytes().to_vec();
        answer.extend(id);
        put(data, &answer)
    }

    fn port_status(&self) -> u8 {
        let s = self.peripheral.status();
        let bit = |on, bit| if on { bit } else { 0 };
        bit(s.paper_out, PAPER_EMPTY) | bit(s.selected, SELECTED) | bit(!s.error, NO_ERROR)
    }
}

impl ControlHandler for Handler<'_> {
    fn control(&mut self, s: &Setup, data: &mut [u8]) -> Option<usize> {
        let [index, kind] = s.value.to_le_bytes();
        match (s.request_type, s.request) {
            (0x80, 0x06) => match kind {
                0x01 => put(data, &DEVICE_DESCRIPTOR),
                0x02 if index == 0 => put(data, &CONFIG_DESCRIPTOR),
                0x03 => string_descriptor(index, string, data),
                _ => None,
            },
            (0x00, 0x05) => {
                self.st.address = (s.value & 0x7f) as u8;
                Some(0)
            }
            (0x80, 0x08) => put(data, &[self.st.config]),
            (0x00, 0x09) if s.value <= 1 => {
                self.st.config = s.value as u8;
                Some(0)
            }
            (0x80..=0x82, 0x00) => put(data, &[0, 0]),
            // The endpoints never halt.
            (0x02, 0x01 | 0x03) if s.value == 0 => Some(0),
            (0x81, 0x0a) if s.index == 0 => put(data, &[0]),
            (0x01, 0x0b) if s.index == 0 && s.value == 0 => Some(0),
            (0xa1, 0x00) => self.device_id(data),
            (0xa1, 0x01) => put(data, &[self.port_status()]),
            // SOFT_RESET. Version 1.0 of the class definition has it as 0x23, and some drivers follow it.
            (0x21 | 0x23, 0x02) => {
                self.st.held.clear();
                self.peripheral.reset();
                Some(0)
            }
            _ => None,
        }
    }
}

pub struct ParallelCable {
    pipe: ControlPipe,
    st: State,
    peripheral: Box<dyn Peripheral>,
}

impl ParallelCable {
    pub fn new(peripheral: Box<dyn Peripheral>) -> ParallelCable {
        ParallelCable { pipe: ControlPipe::default(), st: State::default(), peripheral }
    }

    pub fn tick(&mut self, now_ns: u64) {
        self.drain();
        self.peripheral.tick(now_ns);
    }

    /// Passes held data on and returns whether all of it went.
    fn drain(&mut self) -> bool {
        if !self.st.held.is_empty() {
            let n = self.peripheral.write(&self.st.held);
            self.st.held.drain(..n);
        }
        self.st.held.is_empty()
    }

    fn bulk_out(&mut self, data: &[u8]) -> Reply {
        if !self.drain() {
            return Reply::Nak;
        }
        let n = self.peripheral.write(data);
        if n == 0 && !data.is_empty() {
            return Reply::Nak;
        }
        self.st.held.extend(&data[n..]);
        Reply::Ack(data.len())
    }

    fn bulk_in(&mut self, buf: &mut [u8]) -> Reply {
        if !self.peripheral.has_data() && !self.st.full {
            return Reply::Nak;
        }
        let n = self.peripheral.read(buf);
        self.st.full = n == MAX_PACKET;
        Reply::Ack(n)
    }
}

impl UsbDevice for ParallelCable {
    fn reset(&mut self) {
        self.pipe.reset();
        let held = std::mem::take(&mut self.st.held);
        self.st = State { held, ..State::default() };
    }

    fn address(&self) -> u8 {
        self.st.address
    }

    fn transact(&mut self, pid: Pid, ep: u8, buf: &mut [u8]) -> Reply {
        match (ep, pid) {
            (0, _) => self.pipe.transact(&mut Handler { st: &mut self.st, peripheral: &mut *self.peripheral }, pid, buf),
            _ if self.st.config == 0 => Reply::Stall,
            (2, Pid::Out) => self.bulk_out(buf),
            (2, Pid::In) => self.bulk_in(buf),
            _ => Reply::Stall,
        }
    }
}

impl Snap for ParallelCable {
    const SCHEMA: u64 = snapshot::mix(snapshot::fnv(b"parallel cable"), &[ControlPipe::SCHEMA, State::SCHEMA]);

    fn save(&self, w: &mut Writer) {
        w.put(&self.pipe);
        w.put(&self.st);
        w.u64(self.peripheral.schema());
        self.peripheral.save(w);
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        r.get(&mut self.pipe)?;
        r.get(&mut self.st)?;
        if r.u64()? != self.peripheral.schema() {
            return Err(Error::new("the snapshot has another device on the parallel cable"));
        }
        self.peripheral.load(r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use parallel::Status;

    /// Keeps what it gets, up to `room` bytes, and hands it back reversed.
    #[derive(Default, Snap)]
    struct Echo {
        got: Vec<u8>,
        back: Vec<u8>,
        room: usize,
        resets: u32,
    }

    impl Peripheral for Echo {
        fn write(&mut self, data: &[u8]) -> usize {
            let n = data.len().min(self.room);
            self.room -= n;
            self.got.extend(&data[..n]);
            self.back.splice(0..0, data[..n].iter().rev().copied());
            n
        }
        fn read(&mut self, buf: &mut [u8]) -> usize {
            let n = buf.len().min(self.back.len());
            buf[..n].copy_from_slice(&self.back[..n]);
            self.back.drain(..n);
            n
        }
        fn has_data(&self) -> bool {
            !self.back.is_empty()
        }
        fn status(&self) -> Status {
            Status { paper_out: false, selected: true, error: false, busy: self.room == 0 }
        }
        fn device_id(&self) -> &str {
            "MFG:Test;MDL:Echo;"
        }
        fn reset(&mut self) {
            *self = Echo { room: self.room, resets: self.resets + 1, ..Echo::default() };
        }
        // Tests make room by letting time pass.
        fn tick(&mut self, now_ns: u64) {
            self.room += now_ns as usize;
        }
        fn schema(&self) -> u64 {
            Self::SCHEMA
        }
        fn save(&self, w: &mut Writer) {
            w.put(self);
        }
        fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
            r.get(self)
        }
    }

    fn cable(room: usize) -> ParallelCable {
        ParallelCable::new(Box::new(Echo { room, ..Echo::default() }))
    }

    fn request(c: &mut ParallelCable, request_type: u8, request: u8, value: u16, index: u16, len: u16) -> Option<Vec<u8>> {
        let ([v0, v1], [i0, i1], [l0, l1]) = (value.to_le_bytes(), index.to_le_bytes(), len.to_le_bytes());
        if c.transact(Pid::Setup, 0, &mut [request_type, request, v0, v1, i0, i1, l0, l1]) != Reply::Ack(8) {
            return None;
        }
        let mut out = Vec::new();
        loop {
            let mut packet = [0; 8];
            let Reply::Ack(n) = c.transact(Pid::In, 0, &mut packet) else { return None };
            out.extend(&packet[..n]);
            if n < 8 || out.len() >= len as usize {
                return Some(out);
            }
        }
    }

    fn configured(room: usize) -> ParallelCable {
        let mut c = cable(room);
        request(&mut c, 0x00, 0x09, 1, 0, 0).unwrap();
        c
    }

    fn send(c: &mut ParallelCable, data: &[u8]) -> Reply {
        c.transact(Pid::Out, 2, &mut data.to_vec())
    }

    fn receive(c: &mut ParallelCable) -> Option<Vec<u8>> {
        let mut buf = [0; MAX_PACKET];
        match c.transact(Pid::In, 2, &mut buf) {
            Reply::Ack(n) => Some(buf[..n].to_vec()),
            _ => None,
        }
    }

    #[test]
    fn a_reply_of_whole_packets_ends_with_an_empty_one() {
        let mut c = configured(1000);
        send(&mut c, &[1; MAX_PACKET]);
        assert_eq!(receive(&mut c).unwrap().len(), MAX_PACKET);
        assert_eq!(receive(&mut c), Some(vec![]));
        assert_eq!(receive(&mut c), None);
    }

    #[test]
    fn the_only_setting_works_in_both_directions() {
        let mut c = cable(0);
        assert_eq!(request(&mut c, 0x80, 6, 0x100, 0, 18).unwrap()[8..12], [0x86, 0x1a, 0x84, 0x75]);
        let config = request(&mut c, 0x80, 6, 0x200, 0, 255).unwrap();
        assert_eq!(config.len(), config[2] as usize);
        let mut at = 0;
        let mut interfaces = Vec::new();
        while at < config.len() {
            if config[at + 1] == 4 {
                interfaces.push((config[at + 5], config[at + 6], config[at + 7]));
            }
            at += config[at] as usize;
        }
        assert_eq!(interfaces, [(7, 1, 2)], "Mac OS X 10.5 would print without reading answers, and hang");
    }

    #[test]
    fn class_requests_ask_the_peripheral() {
        let mut c = configured(0);
        assert_eq!(request(&mut c, 0xa1, 0, 0, 0, 1023).unwrap(), b"\x00\x14MFG:Test;MDL:Echo;");
        assert_eq!(request(&mut c, 0xa1, 0, 0, 0, 2).unwrap(), [0, 20], "drivers read the length first");
        assert_eq!(request(&mut c, 0xa1, 1, 0, 0, 1).unwrap(), [0x18]);
        assert_eq!(request(&mut c, 0xa1, 9, 0, 0, 1), None);
    }

    #[test]
    fn data_goes_both_ways_once_configured() {
        let mut c = configured(100);
        assert_eq!(receive(&mut c), None);
        assert_eq!(send(&mut c, b"abc"), Reply::Ack(3));
        assert_eq!(receive(&mut c).unwrap(), b"cba");
        assert_eq!(cable(100).transact(Pid::Out, 2, &mut [1]), Reply::Stall, "not configured yet");
    }

    #[test]
    fn a_busy_peripheral_holds_the_host_back_without_losing_bytes() {
        let mut c = configured(2);
        assert_eq!(send(&mut c, b"abc"), Reply::Ack(3));
        assert_eq!(send(&mut c, b"de"), Reply::Nak);
        c.tick(1);
        assert_eq!(send(&mut c, b"de"), Reply::Nak);
        c.tick(10);
        assert_eq!(send(&mut c, b"de"), Reply::Ack(2));
        assert_eq!(receive(&mut c).unwrap(), b"edcba");
    }

    #[test]
    fn soft_reset_reaches_the_peripheral_and_a_bus_reset_does_not() {
        for request_type in [0x21, 0x23] {
            let mut c = configured(100);
            send(&mut c, b"abc");
            request(&mut c, request_type, 2, 0, 0, 0).unwrap();
            assert_eq!(receive(&mut c), None);
        }
        let mut c = configured(100);
        send(&mut c, b"abc");
        c.reset();
        assert_eq!(c.transact(Pid::In, 2, &mut [0; 64]), Reply::Stall);
        request(&mut c, 0x00, 0x09, 1, 0, 0).unwrap();
        assert_eq!(receive(&mut c).unwrap(), b"cba");
    }

    #[test]
    fn a_save_state_keeps_the_data_on_its_way() {
        let mut c = configured(2);
        send(&mut c, b"abc");
        let mut w = Writer::new();
        c.save(&mut w);
        let mut copy = cable(0);
        copy.load(&mut Reader::new(&w.buf)).unwrap();
        copy.tick(10);
        copy.tick(0);
        assert_eq!(receive(&mut copy).unwrap(), b"cba");
    }
}
