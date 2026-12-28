use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use super::*;
use crate::DEFAULT_MAC;

#[derive(Default)]
struct Wire {
    sent: Vec<Vec<u8>>,
    incoming: VecDeque<Vec<u8>>,
}

#[derive(Clone, Default)]
struct FakeBackend(Arc<Mutex<Wire>>);

impl Backend for FakeBackend {
    fn send(&mut self, frame: &[u8]) {
        self.0.lock().unwrap().sent.push(frame.to_vec());
    }

    fn recv(&mut self) -> Option<Vec<u8>> {
        self.0.lock().unwrap().incoming.pop_front()
    }
}

struct Ram(Vec<u8>);

impl DmaMemory for Ram {
    fn read_phys(&mut self, addr: u64, buf: &mut [u8]) {
        let a = addr as usize;
        buf.copy_from_slice(&self.0[a..a + buf.len()]);
    }

    fn write_phys(&mut self, addr: u64, buf: &[u8]) {
        let a = addr as usize;
        self.0[a..a + buf.len()].copy_from_slice(buf);
    }
}

const RINGS: [u32; 2] = [0x1000, 0x2000];
const RX_BUFFERS: u32 = 0x8000;
const ALL_IRQS: u32 = irq::RX | irq::RX_NO_BUFFER | irq::TX | irq::TIMER | irq::MII;

struct Rig {
    nic: Nvnet,
    ram: Ram,
    wire: FakeBackend,
}

impl Rig {
    /// Set up as a driver does, with rings of two descriptors and the link up.
    fn running() -> Rig {
        let wire = FakeBackend::default();
        let mut r = Rig { nic: Nvnet::new(DEFAULT_MAC, Box::new(wire.clone())), ram: Ram(vec![0; 1 << 16]), wire };
        r.w(reg::DMA_CONTROL, DMA_STOP | DMA_RESET);
        r.w(reg::DMA_CONTROL, 0);
        r.w(reg::TX_RING, RINGS[0]);
        r.w(reg::RX_RING, RINGS[1]);
        r.w(reg::RING_SIZE, 1 << 16 | 1);
        r.w(reg::MAC[0], u32::from_le_bytes([0x52, 0x54, 0x00, 0x12]));
        r.w(reg::MAC[1], u32::from_le_bytes([0x34, 0x56, 0, 0]));
        r.w(reg::MULTICAST[0], 1);
        r.w(reg::MULTICAST_MASK[0], u32::MAX);
        r.w(reg::MULTICAST_MASK[1], 0xffff);
        r.w(reg::PACKET_FILTER, FILTER_MY_ADDRESS);
        r.w(reg::TX_CONTROL, START);
        r.w(reg::RX_CONTROL, START);
        r.poll(0);
        r.poll(LINK_UP_NS);
        r.ack();
        r.w(reg::IRQ_MASK, ALL_IRQS);
        r
    }

    fn w(&mut self, r: usize, v: u32) {
        self.nic.write(r as u16, 4, v, 0, &mut self.ram);
    }

    fn r(&mut self, r: usize) -> u32 {
        self.nic.read(r as u16, 4, 0)
    }

    fn poll(&mut self, now: u64) {
        self.nic.poll(now, &mut self.ram);
    }

    /// The interrupts since the last time.
    fn ack(&mut self) -> u32 {
        let v = self.r(reg::IRQ_STATUS);
        self.w(reg::IRQ_STATUS, v);
        v
    }

    fn descriptor(&mut self, at: u32, buffer: u32, len: u16, flags: u16) {
        let d = [&buffer.to_le_bytes()[..], &len.to_le_bytes(), &flags.to_le_bytes()].concat();
        self.ram.write_phys(at as u64, &d);
    }

    fn give_rx_buffer(&mut self, n: u32) {
        self.descriptor(RINGS[1] + 8 * n, RX_BUFFERS + 0x800 * n, 0x7ff, RX_AVAILABLE);
    }

    fn arrive(&mut self, frame: Vec<u8>) {
        self.wire.0.lock().unwrap().incoming.push_back(frame);
        self.poll(LINK_UP_NS);
    }

    fn mdio(&mut self, address: u32, r: usize) -> u32 {
        self.w(reg::MDIO_ADDR, address << 5 | r as u32);
        self.r(reg::MDIO_DATA)
    }
}

fn frame_to(to: [u8; 6]) -> Vec<u8> {
    let mut f = to.to_vec();
    f.resize(80, 0x5a);
    f
}

#[test]
fn a_kick_sends_every_frame_that_is_ready() {
    let mut r = Rig::running();
    r.ram.0[0x4000..0x4006].copy_from_slice(b"abcdef");
    r.descriptor(RINGS[0], 0x4000, 3, TX_VALID);
    r.descriptor(RINGS[0] + 8, 0x4004, 1, TX_VALID | TX_LAST);
    r.w(reg::DMA_CONTROL, DMA_KICK);
    r.descriptor(RINGS[0], 0x4002, 0, TX_VALID | TX_LAST);
    r.w(reg::DMA_CONTROL, DMA_KICK);
    assert_eq!(r.wire.0.lock().unwrap().sent, [b"abcdef".to_vec(), b"c".to_vec()], "the ring starts over after its last");
    assert_eq!(r.ram.0[RINGS[0] as usize + 15] & 0x80, 0, "the driver has its descriptor back");
    assert!(r.nic.irq());
    assert_eq!((r.ack(), r.nic.irq()), (irq::TX, false));
}

#[test]
fn a_frame_lands_in_the_next_buffer_with_its_length() {
    let mut r = Rig::running();
    r.give_rx_buffer(0);
    r.arrive(frame_to(DEFAULT_MAC));
    assert_eq!(r.ram.0[RX_BUFFERS as usize..][..80], frame_to(DEFAULT_MAC));
    let d = Descriptor::read(RINGS[1], &mut r.ram);
    assert_eq!((d.len, d.flags), (80, RX_OK));
    assert_eq!(r.ack(), irq::RX);
}

#[test]
fn a_frame_without_a_buffer_waits_for_one() {
    let mut r = Rig::running();
    r.arrive(frame_to(DEFAULT_MAC));
    assert_eq!(r.ack(), irq::RX_NO_BUFFER);
    assert!(r.nic.next_event_ns().is_some());
    r.poll(LINK_UP_NS + RETRY_NS);
    assert_eq!(r.ack(), 0, "it tells only once");
    r.give_rx_buffer(0);
    r.w(reg::DMA_CONTROL, DMA_KICK_RX);
    assert_eq!((r.ack(), r.nic.stats.rx_frames), (irq::RX, 1));
}

#[test]
fn the_filters_pass_what_is_meant_for_the_guest() {
    const GROUP: [u8; 6] = [0x01, 0x00, 0x5e, 0, 0, 0xfb];
    const OTHER: [u8; 6] = [0x52, 0x54, 0, 0, 0, 1];
    let mut r = Rig::running();
    let passes = |r: &Rig| [DEFAULT_MAC, [0xff; 6], GROUP, OTHER].map(|to| r.nic.accepts(&frame_to(to)));
    assert_eq!(passes(&r), [true, true, false, false]);
    r.w(reg::MULTICAST[0], u32::from_le_bytes([1, 0, 0x5e, 0]));
    r.w(reg::MULTICAST[1], 0);
    r.w(reg::MULTICAST_MASK[1], 0x00ff);
    assert_eq!(passes(&r), [true, true, true, false]);
    r.w(reg::PACKET_FILTER, FILTER_MY_ADDRESS | FILTER_PROMISCUOUS);
    assert_eq!(passes(&r), [true; 4]);
}

#[test]
fn a_driver_finds_the_phy_and_sees_its_link() {
    let mut r = Rig::running();
    assert_eq!([phy::ID0, phy::ID1].map(|n| r.mdio(phy::ADDRESS, n)), [0x0015, 0xf441]);
    assert_eq!(r.mdio(phy::ADDRESS, phy::STAT) & 0x24, 0x24);
    assert_ne!(r.r(reg::ADAPTER_CONTROL) & ADAPTER_LINK_UP, 0);
    assert_eq!(r.mdio(2, phy::ID0), 0xffff);
    assert_ne!(r.r(reg::MII_STATUS) & MII_ERROR, 0);
    r.w(reg::MII_STATUS, MII_ERROR | MII_LINK_CHANGE);
    r.w(reg::MII_MASK, MII_LINK_CHANGE);
    r.nic.set_backend(Box::new(crate::Unplugged));
    r.poll(LINK_UP_NS);
    assert_eq!((r.mdio(phy::ADDRESS, phy::STAT) & 4, r.r(reg::MII_STATUS)), (0, MII_LINK_CHANGE));
    assert_eq!(r.ack(), irq::MII);
}

#[test]
fn the_timer_interrupts_a_hundred_times_a_second_at_forcedeths_970() {
    let mut r = Rig::running();
    r.w(reg::TIMER_INTERVAL, 970);
    r.w(reg::TIMER_CONTROL, TIMER_ON);
    assert_eq!(r.nic.next_event_ns(), Some(10_000_000));
    r.poll(10_000_000);
    assert_eq!((r.ack(), r.nic.next_event_ns()), (irq::TIMER, Some(20_000_000)));
}

#[test]
fn before_a_driver_the_address_registers_hold_the_address_back_to_front() {
    let mut nic = Nvnet::new([1, 2, 3, 4, 5, 6], Box::new(crate::Unplugged));
    assert_eq!([0, 4].map(|n| nic.read(reg::MAC[0] as u16 + n, 4, 0)), [0x0304_0506, 0x0000_0102]);
    assert_eq!(nic.read(reg::MAC[0] as u16 + 1, 1, 0), 5);
}
