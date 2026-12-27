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

const TX_RING: u32 = 0x1000;
const RX_RING: u32 = 0x2000;
const STATUS_RING: u32 = 0x3000;
const LAST: u32 = 15;
const TX_DATA: u32 = 0x1_0000;
const RX_DATA: u32 = 0x4_0000;
const ALL_IRQS: u32 = irq::STATUS | irq::SOFTWARE | irq::TIMER | irq::PHY;
const HW_OWNER: u8 = 0x80;

struct Rig {
    nic: Yukon2,
    ram: Ram,
    wire: FakeBackend,
    now: u64,
    tx_put: u32,
    rx_put: u32,
}

impl Rig {
    fn new() -> Rig {
        let wire = FakeBackend::default();
        Rig { nic: Yukon2::new(DEFAULT_MAC, Box::new(wire.clone())), ram: Ram(vec![0; 1 << 20]), wire, now: 0, tx_put: 0, rx_put: 0 }
    }

    /// Sets the chip up as a driver does, and waits for the link.
    fn running() -> Rig {
        let mut r = Rig::new();
        r.w(reg::CTST, RESET_CLEAR);
        r.w(reg::STAT_CTRL, RESET_CLEAR);
        r.w(reg::STAT_LIST_LO, STATUS_RING);
        r.w(reg::STAT_LAST_IDX, LAST);
        r.w(reg::STAT_CTRL, OP_ON);
        r.w(reg::IMSK, ALL_IRQS);
        for (q, ring) in [(queue::TX, TX_RING), (queue::RX, RX_RING)] {
            r.w(q + queue::CSR, RESET_CLEAR | OP_ON);
            r.w(q + queue::PREFETCH_CTRL, RESET_CLEAR);
            r.w(q + queue::LAST_IDX, LAST);
            r.w(q + queue::ADDR_LO, ring);
            r.w(q + queue::PREFETCH_CTRL, OP_ON);
        }
        for (i, half) in DEFAULT_MAC.chunks(2).enumerate() {
            r.w(reg::SRC_ADDRS[1] + 4 * i, u16::from_le_bytes([half[0], half[1]]) as u32);
        }
        r.w(reg::RX_CTRL, RX_UNICAST_FILTER | RX_MULTICAST_FILTER | RX_STRIP_CRC);
        r.w(reg::GP_CTRL, GP_TX_ENABLE | GP_RX_ENABLE);
        r.link_up();
        r
    }

    fn link_up(&mut self) {
        self.poll();
        self.now += LINK_UP_NS;
        self.poll();
    }

    fn poll(&mut self) {
        self.nic.poll(self.now, &mut self.ram);
    }

    fn r(&mut self, at: usize) -> u32 {
        self.nic.read(at as u16, 4, self.now)
    }

    fn w(&mut self, at: usize, v: u32) {
        self.nic.write(at as u16, 4, v, self.now, &mut self.ram);
    }

    fn phy(&mut self, r: usize) -> u16 {
        self.w(reg::SMI_CTRL, (r as u32) << 6 | SMI_READ);
        assert_ne!(self.r(reg::SMI_CTRL) & SMI_READ_VALID, 0);
        self.r(reg::SMI_DATA) as u16
    }

    fn write_phy(&mut self, r: usize, v: u16) {
        self.w(reg::SMI_DATA, v as u32);
        self.w(reg::SMI_CTRL, (r as u32) << 6);
    }

    fn element(&mut self, ring: u32, index: u32, addr: u32, len: u16, ctrl: u8, op: u8) {
        let at = (ring + 8 * index) as usize;
        let [l, m] = len.to_le_bytes();
        self.ram.0[at..at + 4].copy_from_slice(&addr.to_le_bytes());
        self.ram.0[at + 4..at + 8].copy_from_slice(&[l, m, ctrl, op | HW_OWNER]);
    }

    /// Queues transmit elements and tells the chip about them together.
    fn tx(&mut self, elements: &[(u32, u16, u8, u8)]) {
        for &(addr, len, ctrl, op) in elements {
            self.element(TX_RING, self.tx_put, addr, len, ctrl, op);
            self.tx_put = (self.tx_put + 1) % (LAST + 1);
        }
        self.w(queue::TX + queue::PUT_IDX, self.tx_put);
    }

    fn rx(&mut self, elements: &[(u32, u16, u8)]) {
        for &(addr, len, op) in elements {
            self.element(RX_RING, self.rx_put, addr, len, 0, op);
            self.rx_put = (self.rx_put + 1) % (LAST + 1);
        }
        self.w(queue::RX + queue::PUT_IDX, self.rx_put);
    }

    fn put_tx_data(&mut self, data: &[u8]) {
        self.ram.0[TX_DATA as usize..][..data.len()].copy_from_slice(data);
    }

    fn arrive(&mut self, frame: &[u8]) {
        self.wire.0.lock().unwrap().incoming.push_back(frame.to_vec());
        self.poll();
    }

    fn sent(&self) -> Vec<Vec<u8>> {
        std::mem::take(&mut self.wire.0.lock().unwrap().sent)
    }

    /// Status, length and opcode of status element `n`.
    fn status(&self, n: u32) -> (u32, u16, u8) {
        let e = &self.ram.0[(STATUS_RING + 8 * n) as usize..][..8];
        (u32::from_le_bytes(e[..4].try_into().unwrap()), u16::from_le_bytes([e[4], e[5]]), e[7])
    }

    fn received(&self, len: usize) -> &[u8] {
        &self.ram.0[RX_DATA as usize..][..len]
    }
}

fn frame(to: [u8; 6], len: usize) -> Vec<u8> {
    let mut f = [&to[..], &[2, 0, 0, 0, 0, 1], &[0x08, 0x00]].concat();
    f.extend((0..len - 14).map(|i| i as u8));
    f
}

const fn status_op(op: u8) -> u8 {
    op | HW_OWNER
}

#[test]
fn identifies_as_a_yukon_ec_with_its_own_address() {
    let mut r = Rig::new();
    assert_eq!(r.r(reg::CONN_TYP) >> 16, 0xb620);
    let mac: Vec<u8> = (0..6).map(|i| r.nic.read(reg::MACS[0] as u16 + i, 1, 0) as u8).collect();
    assert_eq!(mac, DEFAULT_MAC);
    assert_eq!([r.phy(phy::ID0), r.phy(phy::ID1)], PHY_ID);
}

#[test]
fn an_address_the_driver_writes_lasts_until_the_board_is_reset() {
    let mut r = Rig::new();
    let own = r.r(reg::MACS[0]);
    r.w(reg::MACS[0], 0x1234_5678);
    r.w(reg::CTST, RESET_SET);
    assert_eq!(r.r(reg::MACS[0]), 0x1234_5678);
    r.nic.reset();
    assert_eq!(r.r(reg::MACS[0]), own);
}

#[test]
fn the_io_ports_reach_every_register_through_a_window() {
    let mut r = Rig::new();
    assert_eq!(r.nic.io_register(0x04), 0x04);
    r.w(reg::RAP, 0x02);
    assert_eq!(r.nic.io_register(0x9b), 0x011b);
}

#[test]
fn the_link_comes_up_after_a_while_and_raises_the_phy_interrupt() {
    let mut r = Rig::new();
    r.w(reg::IMSK, irq::PHY);
    r.write_phy(phy::INT_MASK, phy::INT_LINK);
    r.write_phy(phy::CTRL, phy::AUTONEGOTIATE | phy::RESTART);
    r.poll();
    assert_eq!((r.phy(phy::STAT) & 4, r.nic.irq()), (0, false));
    r.link_up();
    assert_eq!((r.phy(phy::STAT) & 4, r.nic.irq()), (4, true));
    assert_eq!(r.phy(phy::SPECIFIC_STAT) >> 14, 2);
    r.phy(phy::INT_STAT);
    assert!(!r.nic.irq());
}

#[test]
fn the_link_is_down_without_a_cable_or_power() {
    let mut r = Rig::running();
    r.write_phy(phy::CTRL, phy::POWER_DOWN);
    r.link_up();
    assert_eq!(r.phy(phy::STAT) & 4, 0);
    r.write_phy(phy::CTRL, phy::AUTONEGOTIATE);
    r.link_up();
    assert_eq!(r.phy(phy::STAT) & 4, 4);
    r.nic.set_backend(Box::new(crate::Unplugged));
    r.link_up();
    assert_eq!(r.phy(phy::STAT) & 4, 0);
}

#[test]
fn without_gigabit_in_the_offer_the_link_runs_at_100() {
    let mut r = Rig::running();
    r.write_phy(phy::CTRL_1000, 0);
    r.write_phy(phy::CTRL, phy::AUTONEGOTIATE | phy::RESTART);
    r.link_up();
    assert_eq!(r.phy(phy::SPECIFIC_STAT) >> 14, 1);
}

#[test]
fn sends_a_frame_made_of_several_buffers_and_reports_it() {
    let mut r = Rig::running();
    let f = frame([0xff; 6], 100);
    r.put_tx_data(&f);
    r.tx(&[(TX_DATA, 40, 0, op::PACKET), (TX_DATA + 40, 60, END_OF_PACKET, op::BUFFER)]);
    assert_eq!(r.sent(), [f]);
    assert_eq!(r.status(0), (2, 0, status_op(op::TX_INDEX)));
    assert!(r.nic.irq());
}

#[test]
fn the_transmit_ring_wraps_after_its_last_element() {
    let mut r = Rig::running();
    r.put_tx_data(&frame([0xff; 6], 60));
    for _ in 0..LAST + 3 {
        r.tx(&[(TX_DATA, 60, END_OF_PACKET, op::PACKET)]);
    }
    assert_eq!(r.sent().len() as u32, LAST + 3);
    assert_eq!(r.r(queue::TX + queue::GET_IDX), 2);
}

#[test]
fn queued_frames_wait_for_the_transmitter() {
    let mut r = Rig::running();
    r.w(reg::GP_CTRL, GP_RX_ENABLE);
    r.put_tx_data(&frame([0xff; 6], 60));
    r.tx(&[(TX_DATA, 60, END_OF_PACKET, op::PACKET)]);
    assert!(r.sent().is_empty());
    r.w(reg::GP_CTRL, GP_RX_ENABLE | GP_TX_ENABLE);
    assert_eq!(r.sent().len(), 1);
}

#[test]
fn sent_frames_are_reported_together_when_the_timer_runs() {
    let mut r = Rig::running();
    r.w(reg::STAT_TX_IDX_TH, 3);
    r.w(reg::STAT_TX_TIMER_INI, 1000);
    r.w(reg::STAT_TX_TIMER_CTRL, TIMER_START);
    r.put_tx_data(&frame([0xff; 6], 60));
    let one = (TX_DATA, 60, END_OF_PACKET, op::PACKET);
    r.tx(&[one]);
    assert!(!r.nic.irq());
    r.now = r.nic.next_event_ns().unwrap();
    r.poll();
    assert_eq!(r.status(0).0, 1);
    r.tx(&[one, one, one]);
    assert_eq!(r.status(1).0, 4);
}

#[test]
fn fills_in_the_checksum_where_the_driver_says() {
    let mut r = Rig::running();
    let f = frame([0xff; 6], 80);
    r.put_tx_data(&f);
    r.tx(&[(34 << 16 | 50, 0, 1, 0x1f), (TX_DATA, 80, END_OF_PACKET | CALCULATE_SUM, op::PACKET)]);
    let sent = r.sent().remove(0);
    assert_eq!(sent[50..52], ip_checksum(&f[34..]));
    assert_eq!((&sent[..50], &sent[52..]), (&f[..50], &f[52..]));
}

#[test]
fn the_first_element_decides_about_the_checksum_of_the_whole_frame() {
    let mut r = Rig::running();
    let f = frame([0xff; 6], 80);
    r.put_tx_data(&f);
    r.tx(&[
        (34 << 16 | 50, 0, 1, 0x1f),
        (TX_DATA, 54, CALCULATE_SUM, op::PACKET),
        (TX_DATA + 54, 26, END_OF_PACKET, op::BUFFER),
    ]);
    assert_eq!(r.sent()[0][50..52], ip_checksum(&f[34..]));
}

fn tcp_frame(payload: usize) -> Vec<u8> {
    let mut f = frame([0xff; 6], 54 + payload);
    f[14..34].copy_from_slice(&[0x45, 0, 0, 0, 0, 7, 0x40, 0, 64, 6, 0, 0, 10, 0, 2, 15, 10, 0, 2, 2]);
    f[34..54].copy_from_slice(&[0, 80, 0, 90, 0, 0, 1, 0, 0, 0, 0, 0, 0x50, 0x18, 0x10, 0, 0, 0, 0, 0]);
    f
}

#[test]
fn cuts_a_large_send_into_frames_with_headers_of_their_own() {
    let mut r = Rig::running();
    let f = tcp_frame(2500);
    r.put_tx_data(&f);
    r.tx(&[(1054, 0, 0, 0x24), (TX_DATA, f.len() as u16, END_OF_PACKET, op::LARGE_SEND)]);
    let sent = r.sent();
    assert_eq!(sent.iter().map(Vec::len).collect::<Vec<_>>(), [1054, 1054, 554]);
    assert_eq!(sent.iter().flat_map(|s| &s[54..]).copied().collect::<Vec<_>>(), f[54..]);
    let half = |f: &[u8], at: usize| u16::from_be_bytes([f[at], f[at + 1]]);
    assert_eq!(sent.iter().map(|s| (half(s, 16), half(s, 18), half(s, 40))).collect::<Vec<_>>(), [(1040, 7, 256), (1040, 8, 1256), (540, 9, 2256)]);
    assert_eq!(sent.iter().map(|s| s[47]).collect::<Vec<_>>(), [0x10, 0x10, 0x18]);
    for s in &sent {
        let pseudo = [&s[26..34], &[0, 6], &((s.len() - 34) as u16).to_be_bytes()].concat();
        assert_eq!((sum(&s[14..34], 0), sum(&s[34..], sum(&pseudo, 0))), (0xffff, 0xffff));
    }
}

#[test]
fn sends_a_broken_large_send_as_it_is() {
    let mut r = Rig::running();
    let f = tcp_frame(100);
    r.put_tx_data(&f);
    r.tx(&[(20, 0, 0, 0x24), (TX_DATA, f.len() as u16, END_OF_PACKET, op::LARGE_SEND)]);
    assert_eq!(r.sent(), [f]);
}

#[test]
fn receives_a_frame_into_the_next_buffers() {
    let mut r = Rig::running();
    r.rx(&[(RX_DATA, 64, op::PACKET), (RX_DATA + 64, 64, op::BUFFER), (RX_DATA + 0x1000, 64, op::PACKET)]);
    let f = frame(DEFAULT_MAC, 100);
    r.arrive(&f);
    assert_eq!(r.received(100), f);
    assert_eq!(r.status(0), (100 << 16 | FRAME_OK, 100, status_op(op::RX_STATUS)));
    assert_eq!(r.r(queue::RX + queue::GET_IDX), 2);
    assert!(r.nic.irq());
}

#[test]
fn pads_short_frames_and_adds_the_crc_when_asked() {
    let mut r = Rig::running();
    r.w(reg::RX_CTRL, 0);
    r.rx(&[(RX_DATA, 1536, op::PACKET)]);
    let mut f = frame(DEFAULT_MAC, 42);
    r.arrive(&f);
    f.resize(60, 0);
    f.extend(crc32fast::hash(&f).to_le_bytes());
    assert_eq!(r.received(64), f);
    assert_eq!(r.status(0).1, 64);
}

#[test]
fn a_frame_waits_for_a_buffer() {
    let mut r = Rig::running();
    let f = frame(DEFAULT_MAC, 60);
    r.arrive(&f);
    assert!(!r.nic.irq());
    r.rx(&[(RX_DATA, 1536, op::PACKET)]);
    assert_eq!(r.received(60), f);
}

#[test]
fn marks_a_frame_that_does_not_fit() {
    let mut r = Rig::running();
    r.rx(&[(RX_DATA, 64, op::PACKET)]);
    r.arrive(&frame(DEFAULT_MAC, 100));
    assert_eq!(r.status(0).0 & (FRAME_OK | FRAME_TOO_LONG), FRAME_TOO_LONG);
}

#[test]
fn only_frames_that_pass_the_filters_arrive() {
    const GROUP: [u8; 6] = [0x01, 0, 0x5e, 0, 0, 0xfb];
    let hash = multicast_hash(&GROUP);
    let mut r = Rig::running();
    r.w(reg::MC_HASH + 4 * (hash / 16), 1 << (hash % 16));
    r.rx(&[(RX_DATA, 1536, op::PACKET); 8]);
    for to in [[2, 0, 0, 0, 0, 9], [0x01, 0, 0x5e, 0, 0, 1], DEFAULT_MAC, [0xff; 6], GROUP] {
        r.arrive(&frame(to, 60));
    }
    let kinds = [0, 1, 2].map(|n| r.status(n).0 & 0x700);
    assert_eq!(kinds, [FRAME_OK, FRAME_OK | FRAME_BROADCAST, FRAME_OK | FRAME_MULTICAST]);
    assert_eq!(r.r(reg::STAT_PUT_IDX), 3);
    r.w(reg::RX_CTRL, RX_STRIP_CRC);
    r.arrive(&frame([2, 0, 0, 0, 0, 9], 60));
    assert_eq!(r.r(reg::STAT_PUT_IDX), 4);
}

#[test]
fn reports_checksums_from_both_starting_points() {
    let mut r = Rig::running();
    r.w(queue::RX + queue::CSR, QUEUE_RX_CHECKSUM);
    r.rx(&[(34 << 16 | 14, 0, 0x12), (RX_DATA, 1536, op::PACKET)]);
    let f = frame(DEFAULT_MAC, 99);
    r.arrive(&f);
    let expected = (sum(&f[34..], 0) as u32) << 16 | sum(&f[14..], 0) as u32;
    assert_eq!(r.status(0), (expected, 0, status_op(op::RX_CHECKSUMS)));
    assert_eq!(r.status(1).2, status_op(op::RX_STATUS));
}

#[test]
fn moves_vlan_tags_between_frames_and_elements() {
    let mut r = Rig::running();
    r.w(reg::RX_GMF_CTRL, VLAN_ON);
    r.w(reg::TX_GMF_CTRL, VLAN_ON);
    let plain = frame(DEFAULT_MAC, 70);
    let mut tagged = plain.clone();
    insert_vlan(&mut tagged, [0x20, 0x05]);
    r.rx(&[(RX_DATA, 1536, op::PACKET)]);
    r.arrive(&tagged);
    assert_eq!(r.received(70), plain);
    assert_eq!(r.status(0), (0, 0x0520, status_op(op::RX_VLAN)));
    assert_eq!(r.status(1), (74 << 16 | FRAME_VLAN | FRAME_OK, 70, status_op(op::RX_STATUS)));

    r.put_tx_data(&plain);
    r.tx(&[(0, 0x0520, 0, 0x22), (TX_DATA, 70, END_OF_PACKET | INSERT_VLAN, op::PACKET)]);
    assert_eq!(r.sent(), [tagged]);
}

#[test]
fn reading_the_source_masks_the_interrupt_until_the_driver_leaves() {
    for leave in [reg::SP_LISR, reg::SP_ICR] {
        let mut r = Rig::running();
        r.w(reg::CTST, SET_SW_IRQ);
        assert!(r.nic.irq());
        assert_eq!(r.r(reg::SP_ISRC2), irq::SOFTWARE);
        assert!(!r.nic.irq());
        if leave == reg::SP_LISR {
            r.r(leave);
        } else {
            r.w(leave, 2);
        }
        assert!(r.nic.irq());
        r.w(reg::CTST, CLEAR_SW_IRQ);
        assert!(!r.nic.irq());
    }
}

#[test]
fn reading_the_source_with_nothing_pending_masks_nothing() {
    let mut r = Rig::running();
    assert_eq!(r.r(reg::SP_ISRC2), 0);
    r.w(reg::CTST, SET_SW_IRQ);
    assert!(r.nic.irq());
}

#[test]
fn an_acknowledged_status_interrupt_returns_for_elements_the_driver_has_not_seen() {
    let mut r = Rig::running();
    r.rx(&[(RX_DATA, 1536, op::PACKET); 3]);
    let f = frame(DEFAULT_MAC, 60);
    r.arrive(&f);
    r.r(reg::SP_ISRC2);
    r.arrive(&f);
    r.w(reg::STAT_CTRL, STAT_CLEAR_IRQ);
    r.w(reg::SP_ICR, 2);
    assert!(!r.nic.irq());
    assert_eq!(r.nic.next_event_ns(), Some(0));
    r.poll();
    assert!(r.nic.irq());
    r.r(reg::SP_ISRC2);
    r.w(reg::STAT_CTRL, STAT_CLEAR_IRQ);
    r.w(reg::SP_ICR, 2);
    r.poll();
    assert!(!r.nic.irq());
}

#[test]
fn the_timer_interrupts_until_it_is_cleared() {
    let mut r = Rig::new();
    r.w(reg::IMSK, irq::TIMER);
    r.w(reg::TI_INI, 125);
    r.w(reg::TI_CTRL, TIMER_START);
    r.now += 999;
    r.poll();
    assert!(!r.nic.irq());
    r.now += 1;
    r.poll();
    assert!(r.nic.irq());
    r.w(reg::TI_CTRL, TIMER_CLEAR_IRQ | 1 << 1);
    r.now += 10_000;
    r.poll();
    assert!(!r.nic.irq());
}

#[test]
fn counts_frames_and_octets_until_the_driver_clears_them() {
    let mut r = Rig::running();
    r.put_tx_data(&frame([0xff; 6], 60));
    r.tx(&[(TX_DATA, 60, END_OF_PACKET, op::PACKET)]);
    let read = |r: &mut Rig| (r.r(reg::MIB + mib::TX_FRAMES + 8), r.r(reg::MIB + mib::TX_OCTETS));
    assert_eq!(read(&mut r), (1, 64));
    r.w(reg::PHY_ADDR, PHY_CLEAR_MIB);
    assert_eq!(read(&mut r), (0, 0));
}

#[test]
fn a_restored_chip_goes_on_where_the_saved_one_stopped() {
    let mut r = Rig::running();
    r.rx(&[(RX_DATA, 1536, op::PACKET)]);
    r.put_tx_data(&frame([0xff; 6], 60));
    r.tx(&[(TX_DATA, 30, 0, op::PACKET)]);
    let mut w = snapshot::Writer::new();
    w.put(&r.nic);
    r.nic = Yukon2::new([2, 0, 0, 0, 0, 7], Box::new(r.wire.clone()));
    let mut reader = snapshot::Reader::new(&w.buf);
    reader.get(&mut r.nic).unwrap();
    r.tx(&[(TX_DATA + 30, 30, END_OF_PACKET, op::BUFFER)]);
    r.arrive(&frame(DEFAULT_MAC, 60));
    assert_eq!(r.sent(), [frame([0xff; 6], 60)]);
    assert_eq!(r.received(60), frame(DEFAULT_MAC, 60));
}

#[test]
fn a_put_index_past_the_ring_does_not_hang_the_chip() {
    let mut r = Rig::running();
    r.w(queue::TX + queue::PUT_IDX, 0xffff);
    r.w(queue::RX + queue::PUT_IDX, 0xffff);
    r.arrive(&frame(DEFAULT_MAC, 60));
}
