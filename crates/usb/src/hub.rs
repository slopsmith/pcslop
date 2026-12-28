//! A full-speed USB hub (USB 1.1, chapter 11) with three ports, as it is inside
//! an Xbox controller, or with four, as inside the first Xbox consoles. The
//! ports always have power.
//!
//! The port state changes follow QEMU's hw/usb/dev-hub.c (Copyright (c) 2005
//! Fabrice Bellard, MIT license). The controller's descriptors are those of USB\VID_045E&PID_0288.

use snapshot::{Reader, Result, Snap, Writer};

use crate::control::{ControlHandler, ControlPipe, Setup, put};
use crate::{Pid, Reply, UsbDevice};

pub const PORTS: usize = 3;
/// Ports of the hub inside a console.
pub const CONSOLE_PORTS: usize = 4;
const STATUS_ENDPOINT: u8 = 1;

#[rustfmt::skip]
const DEVICE_DESCRIPTOR: [u8; 18] = [
    18, 0x01,
    0x10, 0x01,         // bcdUSB 1.10
    0x09, 0, 0,         // hub
    8,                  // bMaxPacketSize0
    0x5e, 0x04,         // idVendor: Microsoft
    0x88, 0x02,         // idProduct: Xbox Controller S hub
    0x20, 0x01,         // bcdDevice 1.20
    0, 0, 0,            // no strings
    1,                  // bNumConfigurations
];

#[rustfmt::skip]
const CONFIG_DESCRIPTOR: [u8; 25] = [
    9, 0x02, 25, 0, 1, 1, 0, 0xa0, 50,          // bus powered, remote wakeup, 100 mA
    9, 0x04, 0, 0, 1, 0x09, 0, 0, 0,            // hub
    7, 0x05, 0x80 | STATUS_ENDPOINT, 0x03, 1, 0, 255,
];

#[rustfmt::skip]
const HUB_DESCRIPTOR: [u8; 9] = [
    9, 0x29,
    PORTS as u8,
    0x0e, 0x00,         // no power switching, compound device, overcurrent by port
    1,                  // bPwrOn2PwrGood: 2 ms
    64,                 // bHubContrCurrent
    0x02,               // the device on port 1 is not removable
    0xff,
];

const COMPOUND: u8 = 0x04;
/// Atmel's AT43301, a plain four-port hub.
const CONSOLE_IDS: [u8; 4] = [0xeb, 0x03, 0x01, 0x33];

mod port {
    pub const CONNECTED: u16 = 1 << 0;
    pub const ENABLED: u16 = 1 << 1;
    pub const SUSPENDED: u16 = 1 << 2;
    pub const RESET: u16 = 1 << 4;
    pub const POWER: u16 = 1 << 8;
    pub const LOW_SPEED: u16 = 1 << 9;
}

mod feature {
    pub const ENABLE: u16 = 1;
    pub const SUSPEND: u16 = 2;
    pub const RESET: u16 = 4;
    pub const POWER: u16 = 8;
    /// The first of the change bits, in the order of the status bits.
    pub const CHANGES: std::ops::RangeInclusive<u16> = 16..=20;
}

#[derive(Default)]
struct Port {
    status: u16,
    change: u16,
    dev: Option<Box<dyn UsbDevice>>,
}

impl Port {
    fn connect(&mut self) {
        if let Some(d) = &self.dev {
            self.status |= port::CONNECTED | if d.low_speed() { port::LOW_SPEED } else { 0 };
            self.change |= port::CONNECTED;
        }
    }

    fn resume(&mut self) -> bool {
        let suspended = self.status & port::SUSPENDED != 0;
        if suspended {
            self.status &= !port::SUSPENDED;
            self.change |= port::SUSPENDED;
        }
        suspended
    }
}

struct State {
    address: u8,
    config: u8,
    remote_wakeup: bool,
    /// A port changed since the host last looked for a wakeup.
    woken: bool,
    ports: Vec<Port>,
}

impl State {
    fn new(ports: Vec<Port>) -> State {
        State { address: 0, config: 0, remote_wakeup: false, woken: false, ports }
    }

    fn in_console(&self) -> bool {
        self.ports.len() == CONSOLE_PORTS
    }

    fn device_descriptor(&self) -> [u8; 18] {
        let mut d = DEVICE_DESCRIPTOR;
        if self.in_console() {
            d[8..12].copy_from_slice(&CONSOLE_IDS);
        }
        d
    }

    fn hub_descriptor(&self) -> [u8; 9] {
        let mut d = HUB_DESCRIPTOR;
        if self.in_console() {
            d[2] = CONSOLE_PORTS as u8;
            d[3] &= !COMPOUND;
            d[7] = 0;
        }
        d
    }
}

impl State {
    fn port(&mut self, s: &Setup) -> Option<&mut Port> {
        self.ports.get_mut((s.index as usize).checked_sub(1)?)
    }

    fn set_port_feature(&mut self, s: &Setup) -> Option<usize> {
        let p = self.port(s)?;
        match s.value {
            feature::SUSPEND if p.status & port::ENABLED != 0 => p.status |= port::SUSPENDED,
            feature::SUSPEND | feature::POWER => {}
            feature::RESET => {
                if let Some(d) = &mut p.dev {
                    d.reset();
                    p.status = p.status & !port::SUSPENDED | port::ENABLED;
                    p.change |= port::RESET;
                }
            }
            _ => return None,
        }
        Some(0)
    }

    fn clear_port_feature(&mut self, s: &Setup) -> Option<usize> {
        let p = self.port(s)?;
        match s.value {
            feature::ENABLE => p.status &= !port::ENABLED,
            feature::SUSPEND => drop(p.resume()),
            feature::POWER => {}
            v if feature::CHANGES.contains(&v) => p.change &= !(1 << (v - feature::CHANGES.start())),
            _ => return None,
        }
        Some(0)
    }

    /// A bit for each port with a change, from bit 1 on.
    fn changed_ports(&self) -> u8 {
        (1..).zip(&self.ports).filter(|(_, p)| p.change != 0).map(|(n, _)| 1 << n).sum()
    }
}

impl ControlHandler for State {
    fn control(&mut self, s: &Setup, data: &mut [u8]) -> Option<usize> {
        let [index, kind] = s.value.to_le_bytes();
        match (s.request_type, s.request) {
            (0x80, 0x06) => match kind {
                0x01 => put(data, &self.device_descriptor()),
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
                Some(0)
            }
            (0x80, 0x00) => put(data, &[(self.remote_wakeup as u8) << 1, 0]),
            (0x81 | 0x82, 0x00) => put(data, &[0, 0]),
            (0x00, 0x01 | 0x03) if s.value == 1 => {
                self.remote_wakeup = s.request == 0x03;
                Some(0)
            }
            // The status endpoint never halts.
            (0x02, 0x01 | 0x03) if s.value == 0 => Some(0),
            (0x81, 0x0a) => put(data, &[0]),
            (0x01, 0x0b) if s.value == 0 => Some(0),
            // Hub class requests (USB 1.1, 11.16.2).
            (0xa0, 0x06) => put(data, &self.hub_descriptor()),
            (0xa0, 0x00) => put(data, &[0; 4]),
            (0xa3, 0x00) => {
                let p = self.port(s)?;
                put(data, &((p.change as u32) << 16 | p.status as u32).to_le_bytes())
            }
            (0x20, 0x01 | 0x03) if s.value <= 1 => Some(0),
            (0x23, 0x01) => self.clear_port_feature(s),
            (0x23, 0x03) => self.set_port_feature(s),
            _ => None,
        }
    }
}

pub struct Hub {
    pipe: ControlPipe,
    st: State,
}

impl Default for Hub {
    fn default() -> Hub {
        Hub::with_ports(PORTS)
    }
}

impl Hub {
    /// The hub between the first consoles and their controllers.
    pub fn in_console() -> Hub {
        Hub::with_ports(CONSOLE_PORTS)
    }

    fn with_ports(count: usize) -> Hub {
        let ports = std::iter::repeat_with(Port::default).take(count).collect();
        let mut hub = Hub { pipe: ControlPipe::default(), st: State::new(ports) };
        hub.reset();
        hub
    }

    /// Plugs `dev` into port `port` (0-based).
    pub fn attach(&mut self, port: usize, dev: Box<dyn UsbDevice>) {
        self.detach(port);
        let p = &mut self.st.ports[port];
        p.dev = Some(dev);
        p.connect();
        self.st.woken = true;
    }

    pub fn detach(&mut self, port: usize) {
        if self.st.ports[port].dev.is_some() {
            self.pull(port);
        }
    }

    /// Empties `port` and tells the host that it changed, even if it was empty.
    pub(crate) fn pull(&mut self, port: usize) {
        let p = &mut self.st.ports[port];
        *p = Port { status: port::POWER, change: p.change | port::CONNECTED, dev: None };
        self.st.woken = true;
    }

    pub fn device<T: UsbDevice>(&self, port: usize) -> Option<&T> {
        let dev: &dyn std::any::Any = self.st.ports[port].dev.as_deref()?;
        dev.downcast_ref()
    }

    pub fn device_mut<T: UsbDevice>(&mut self, port: usize) -> Option<&mut T> {
        let dev: &mut dyn std::any::Any = self.st.ports[port].dev.as_deref_mut()?;
        dev.downcast_mut()
    }
}

impl UsbDevice for Hub {
    fn reset(&mut self) {
        self.pipe.reset();
        let mut ports = std::mem::take(&mut self.st.ports);
        for p in &mut ports {
            p.status = port::POWER;
            p.change = 0;
            p.connect();
        }
        self.st = State::new(ports);
    }

    fn address(&self) -> u8 {
        self.st.address
    }

    fn transact(&mut self, pid: Pid, ep: u8, buf: &mut [u8]) -> Reply {
        match (ep, pid) {
            (0, _) => self.pipe.transact(&mut self.st, pid, buf),
            _ if self.st.config == 0 => Reply::Stall,
            (STATUS_ENDPOINT, Pid::In) => match (self.st.changed_ports(), buf.first_mut()) {
                (0, _) | (_, None) => Reply::Nak,
                (ports, Some(b)) => {
                    *b = ports;
                    Reply::Ack(1)
                }
            },
            _ => Reply::Stall,
        }
    }

    fn downstream(&mut self, addr: u8) -> Option<&mut dyn UsbDevice> {
        let enabled = self.st.ports.iter_mut().filter(|p| p.status & (port::ENABLED | port::SUSPENDED) == port::ENABLED);
        enabled.filter_map(|p| p.dev.as_deref_mut()).find_map(|d| crate::at_address(d, addr))
    }

    fn start_frame(&mut self, frame: u64) {
        self.st.ports.iter_mut().filter_map(|p| p.dev.as_mut()).for_each(|d| d.start_frame(frame));
    }

    fn take_wakeup(&mut self) -> bool {
        let mut woken = std::mem::take(&mut self.st.woken);
        for p in &mut self.st.ports {
            woken |= p.dev.as_mut().is_some_and(|d| d.take_wakeup()) && p.resume();
        }
        woken && self.st.remote_wakeup
    }
}

/// The devices on the ports belong to whoever plugged them in, who saves them too.
impl Snap for Hub {
    const SCHEMA: u64 = snapshot::mix(snapshot::fnv(b"usb hub"), &[ControlPipe::SCHEMA, CONSOLE_PORTS as u64]);

    fn save(&self, w: &mut Writer) {
        w.put(&self.pipe);
        w.put(&self.st.address);
        w.put(&self.st.config);
        w.put(&self.st.remote_wakeup);
        w.put(&self.st.woken);
        for p in &self.st.ports {
            w.put(&p.status);
            w.put(&p.change);
        }
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        r.get(&mut self.pipe)?;
        r.get(&mut self.st.address)?;
        r.get(&mut self.st.config)?;
        r.get(&mut self.st.remote_wakeup)?;
        r.get(&mut self.st.woken)?;
        for p in &mut self.st.ports {
            r.get(&mut p.status)?;
            r.get(&mut p.change)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Tablet;
    use crate::at_address;
    use crate::control::request;

    struct Slow(Tablet);

    impl UsbDevice for Slow {
        fn reset(&mut self) {
            self.0.reset();
        }
        fn address(&self) -> u8 {
            self.0.address()
        }
        fn transact(&mut self, pid: Pid, ep: u8, buf: &mut [u8]) -> Reply {
            self.0.transact(pid, ep, buf)
        }
        fn low_speed(&self) -> bool {
            true
        }
    }

    fn configured() -> Hub {
        let mut h = Hub::default();
        request(&mut h, 0x00, 5, 9, 0, &mut [0; 0]).unwrap();
        request(&mut h, 0x00, 9, 1, 0, &mut [0; 0]).unwrap();
        h
    }

    fn port_status(h: &mut Hub, port: u16) -> (u16, u16) {
        let mut d = [0; 4];
        assert_eq!(request(h, 0xa3, 0, 0, port, &mut d), Some(4));
        (u16::from_le_bytes([d[0], d[1]]), u16::from_le_bytes([d[2], d[3]]))
    }

    fn changes(h: &mut Hub) -> Option<u8> {
        let mut b = [0];
        match h.transact(Pid::In, STATUS_ENDPOINT, &mut b) {
            Reply::Ack(1) => Some(b[0]),
            _ => None,
        }
    }

    #[test]
    fn a_device_is_reached_at_its_own_address_once_its_port_was_reset() {
        let mut h = configured();
        h.attach(1, Box::new(Tablet::new()));
        assert!(at_address(&mut h, 0).is_none(), "the port is not enabled yet");
        request(&mut h, 0x23, 3, feature::RESET, 2, &mut []).unwrap();
        assert_eq!(port_status(&mut h, 2), (port::POWER | port::CONNECTED | port::ENABLED, port::CONNECTED | port::RESET));
        request(at_address(&mut h, 0).unwrap(), 0x00, 5, 7, 0, &mut []).unwrap();
        assert_eq!((at_address(&mut h, 7).unwrap().address(), at_address(&mut h, 9).unwrap().address()), (7, 9));
        request(&mut h, 0x23, 3, feature::SUSPEND, 2, &mut []).unwrap();
        assert!(at_address(&mut h, 7).is_none(), "a suspended port passes nothing on");
    }

    #[test]
    fn the_status_endpoint_names_the_ports_until_their_changes_are_cleared() {
        let mut h = configured();
        assert_eq!(changes(&mut h), None);
        h.attach(2, Box::new(Tablet::new()));
        assert_eq!(changes(&mut h), Some(1 << 3));
        request(&mut h, 0x23, 1, 16, 3, &mut []).unwrap();
        assert_eq!(changes(&mut h), None);
        h.detach(2);
        assert_eq!(changes(&mut h), Some(1 << 3));
        assert_eq!(port_status(&mut h, 3), (port::POWER, port::CONNECTED));
    }

    #[test]
    fn a_port_tells_the_speed_of_its_device() {
        let mut h = configured();
        h.attach(0, Box::new(Slow(Tablet::new())));
        h.attach(1, Box::new(Tablet::new()));
        assert_eq!([1, 2].map(|n| port_status(&mut h, n).0 & port::LOW_SPEED != 0), [true, false]);
    }

    #[test]
    fn requests_for_ports_it_does_not_have_stall() {
        let mut h = configured();
        for port in [0, PORTS as u16 + 1] {
            assert_eq!(request(&mut h, 0xa3, 0, 0, port, &mut [0; 4]), None);
            assert_eq!(request(&mut h, 0x23, 3, feature::RESET, port, &mut []), None);
        }
    }

    #[test]
    fn plugging_something_in_wakes_a_host_that_asked_for_it() {
        let mut h = configured();
        h.attach(1, Box::new(Tablet::new()));
        assert!(!h.take_wakeup());
        request(&mut h, 0x00, 3, 1, 0, &mut []).unwrap();
        h.detach(1);
        assert_eq!((h.take_wakeup(), h.take_wakeup()), (true, false));
    }

    #[test]
    fn the_hub_in_a_console_has_four_ports_and_lets_go_of_what_is_on_them() {
        let mut h = Hub::in_console();
        let mut d = [0; 9];
        assert_eq!(h.st.control(&Setup { request_type: 0xa0, request: 0x06, value: 0x2900, index: 0, length: 9 }, &mut d), Some(9));
        assert_eq!((d[2], d[3] & COMPOUND, d[7]), (4, 0, 0));
        h.attach(3, Box::new(Tablet::new()));
        assert!(h.device::<Tablet>(3).is_some());
    }
}
