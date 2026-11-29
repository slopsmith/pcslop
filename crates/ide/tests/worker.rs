mod common;

use std::io;
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use common::*;
use ide::{BlockBackend, Ide, SharedBlocks};

const PRD: u32 = 0x1000;
const BUF: usize = 0x10000;

/// A disk whose worker-side I/O waits until the test opens the gate.
struct Gated {
    data: Mutex<Vec<u8>>,
    open: Mutex<bool>,
    cv: Condvar,
}

impl Gated {
    fn new(sectors: u64) -> Arc<Gated> {
        let data = (0..sectors * 512).map(pattern).collect();
        Arc::new(Gated { data: Mutex::new(data), open: Mutex::new(false), cv: Condvar::new() })
    }

    fn release(&self) {
        *self.open.lock().unwrap() = true;
        self.cv.notify_all();
    }

    fn release_later(self: &Arc<Self>) {
        let g = self.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            g.release();
        });
    }

    fn wait_open(&self) {
        let mut open = self.open.lock().unwrap();
        while !*open {
            open = self.cv.wait(open).unwrap();
        }
    }

    fn bytes(&self, off: usize, len: usize) -> Vec<u8> {
        self.data.lock().unwrap()[off..off + len].to_vec()
    }
}

impl SharedBlocks for Gated {
    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        self.wait_open();
        let off = off as usize;
        buf.copy_from_slice(&self.data.lock().unwrap()[off..off + buf.len()]);
        Ok(())
    }
    fn write_at(&self, off: u64, buf: &[u8]) -> io::Result<()> {
        self.wait_open();
        let off = off as usize;
        self.data.lock().unwrap()[off..off + buf.len()].copy_from_slice(buf);
        Ok(())
    }
    fn flush(&self) -> io::Result<()> {
        self.wait_open();
        Ok(())
    }
}

struct GatedDisk(Arc<Gated>);

impl BlockBackend for GatedDisk {
    fn len(&self) -> u64 {
        self.0.data.lock().unwrap().len() as u64
    }
    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        let off = off as usize;
        buf.copy_from_slice(&self.0.data.lock().unwrap()[off..off + buf.len()]);
        Ok(())
    }
    fn write_at(&mut self, off: u64, buf: &[u8]) -> io::Result<()> {
        let off = off as usize;
        self.0.data.lock().unwrap()[off..off + buf.len()].copy_from_slice(buf);
        Ok(())
    }
    fn read_only(&self) -> bool {
        false
    }
    fn shared(&self) -> Option<Arc<dyn SharedBlocks>> {
        Some(self.0.clone())
    }
}

/// A machine whose primary master is a gated disk, with the worker running.
fn threaded_pc() -> (Pc, Arc<Gated>, Receiver<()>) {
    let mut pc = Pc::new();
    let disk = Gated::new(256);
    pc.ide.attach_disk(0, 0, Box::new(GatedDisk(disk.clone())));
    let (tx, rx) = channel();
    let tx = Mutex::new(tx);
    pc.ide.start_worker(Box::new(move || {
        let _ = tx.lock().unwrap().send(());
    }));
    (pc, disk, rx)
}

fn start_read(pc: &mut Pc, lba: u32, sectors: u8) {
    pc.write_prd(PRD, &[(BUF as u32, sectors as u32 * 512, true)]);
    pc.outl(BM + 4, PRD);
    pc.outb(BM, 0x08);
    pc.outb(BM + 2, 0x06);
    pc.lba28(PRI, 0, lba, sectors, 0xc8);
    pc.outb(BM, 0x09);
}

fn wait_and_poll(pc: &mut Pc, rx: &Receiver<()>) {
    rx.recv_timeout(Duration::from_secs(5)).expect("the worker never woke the board");
    assert!(pc.ide.poll(&mut pc.ram), "nothing to complete after the wakeup");
}

fn expected(lba: u64, sectors: u64) -> Vec<u8> {
    (lba * 512..(lba + sectors) * 512).map(pattern).collect()
}

#[test]
fn read_dma_shows_the_transfer_running_until_the_worker_finishes() {
    let (mut pc, disk, _rx) = threaded_pc();
    start_read(&mut pc, 8, 4);
    assert!(!pc.ide.poll(&mut pc.ram));
    assert!(!pc.ide.irq(0));
    assert_eq!(pc.inb(BM + 2) & 0x07, 0x01, "active, no interrupt yet");
    assert_eq!(pc.status(PRI), 0x58, "DRQ while the data moves");
    assert!(pc.ram.0[BUF..BUF + 2048].iter().all(|&b| b == 0), "guest memory untouched");
    disk.release();
}

#[test]
fn read_dma_completes_after_the_worker_finishes() {
    let (mut pc, disk, rx) = threaded_pc();
    start_read(&mut pc, 8, 4);
    disk.release();
    wait_and_poll(&mut pc, &rx);
    assert!(pc.ide.irq(0));
    assert_eq!(pc.inb(BM + 2) & 0x07, 0x04);
    assert_eq!(pc.status(PRI), 0x50);
    assert_eq!(&pc.ram.0[BUF..BUF + 2048], expected(8, 4).as_slice());
}

#[test]
fn write_dma_reaches_the_disk_before_the_interrupt() {
    let (mut pc, disk, rx) = threaded_pc();
    let payload: Vec<u8> = (0..1024u32).map(|i| (i * 31 + 5) as u8).collect();
    pc.ram.0[BUF..BUF + 1024].copy_from_slice(&payload);
    pc.write_prd(PRD, &[(BUF as u32, 1024, true)]);
    pc.outl(BM + 4, PRD);
    pc.outb(BM, 0x00);
    pc.outb(BM + 2, 0x06);
    pc.lba28(PRI, 0, 30, 2, 0xca);
    pc.outb(BM, 0x01);
    assert!(!pc.ide.irq(0));
    disk.release();
    wait_and_poll(&mut pc, &rx);
    assert!(pc.ide.irq(0));
    assert_eq!(disk.bytes(30 * 512, 1024), payload);
}

#[test]
fn guest_memory_changed_after_the_start_is_not_written() {
    let (mut pc, disk, rx) = threaded_pc();
    pc.ram.0[BUF..BUF + 512].fill(0xaa);
    pc.write_prd(PRD, &[(BUF as u32, 512, true)]);
    pc.outl(BM + 4, PRD);
    pc.outb(BM, 0x00);
    pc.lba28(PRI, 0, 3, 1, 0xca);
    pc.outb(BM, 0x01);
    pc.ram.0[BUF..BUF + 512].fill(0x55);
    disk.release();
    wait_and_poll(&mut pc, &rx);
    assert_eq!(disk.bytes(3 * 512, 512), vec![0xaa; 512]);
}

#[test]
fn stopping_the_engine_waits_for_the_transfer() {
    let (mut pc, disk, _rx) = threaded_pc();
    start_read(&mut pc, 0, 1);
    disk.release_later();
    pc.outb(BM, 0x08);
    assert!(pc.ide.irq(0));
    assert_eq!(pc.inb(BM + 2) & 0x07, 0x04);
    assert_eq!(&pc.ram.0[BUF..BUF + 512], expected(0, 1).as_slice());
}

#[test]
fn flush_cache_is_busy_until_the_worker_finishes() {
    let (mut pc, disk, rx) = threaded_pc();
    pc.outb(PRI + 6, 0xa0);
    pc.outb(PRI + 7, 0xe7);
    assert_eq!(pc.status(PRI) & 0x88, 0x80, "BSY during the flush");
    assert!(!pc.ide.irq(0));
    disk.release();
    wait_and_poll(&mut pc, &rx);
    assert!(pc.ide.irq(0));
    assert_eq!(pc.status(PRI), 0x50);
}

#[test]
fn a_snapshot_after_finish_holds_the_completed_transfer() {
    let (mut pc, disk, _rx) = threaded_pc();
    start_read(&mut pc, 5, 2);
    disk.release_later();
    pc.ide.finish(&mut pc.ram);
    assert_eq!(&pc.ram.0[BUF..BUF + 1024], expected(5, 2).as_slice());
    let mut w = snapshot::Writer::new();
    w.put(&pc.ide);

    let mut restored = Ide::new();
    restored.set_bus_master_base(Some(BM));
    restored.attach_disk(0, 0, pattern_disk(256));
    snapshot::Reader::new(&w.buf).get(&mut restored).unwrap();
    assert!(restored.irq(0));
    assert_eq!(restored.io_read(BM + 2, 1), Some(0x04));
    assert_eq!(restored.io_read(PRI + 7, 1), Some(0x50));
}

#[test]
fn cancel_drops_the_transfer_in_flight() {
    let (mut pc, disk, _rx) = threaded_pc();
    start_read(&mut pc, 0, 1);
    disk.release_later();
    pc.ide.cancel();
    assert!(!pc.ide.poll(&mut pc.ram));
    assert!(!pc.ide.irq(0));
    assert!(pc.ram.0[BUF..BUF + 512].iter().all(|&b| b == 0));
}

#[test]
fn atapi_read10_over_dma_completes_after_the_worker_finishes() {
    let mut pc = Pc::new();
    let cd = Arc::new(Gated { data: Mutex::new(vec![0x5a; 16 * 2048]), open: Mutex::new(false), cv: Condvar::new() });
    pc.ide.attach_cdrom(1, 0, Some(Box::new(GatedDisk(cd.clone()))));
    let (tx, rx) = channel();
    let tx = Mutex::new(tx);
    pc.ide.start_worker(Box::new(move || {
        let _ = tx.lock().unwrap().send(());
    }));
    pc.select(SEC, false);
    pc.clear_ua(SEC);
    pc.write_prd(PRD, &[(BUF as u32, 2048, true)]);
    pc.outl(BM + 8 + 4, PRD);
    pc.outb(BM + 8, 0x08);
    pc.outb(BM + 8 + 2, 0x06);
    pc.outb(SEC + 1, 0x01);
    pc.outb(SEC + 7, 0xa0);
    pc.write_pio(SEC, &[0x28, 0, 0, 0, 0, 3, 0, 0, 1, 0, 0, 0], 2);
    pc.outb(BM + 8, 0x09);
    assert!(!pc.ide.irq(1));
    assert_eq!(pc.inb(BM + 8 + 2) & 0x07, 0x01);
    cd.release();
    rx.recv_timeout(Duration::from_secs(5)).expect("the worker never woke the board");
    assert!(pc.ide.poll(&mut pc.ram));
    assert!(pc.ide.irq(1));
    assert_eq!(pc.status(SEC), 0x50);
    assert_eq!(&pc.ram.0[BUF..BUF + 2048], &[0x5a; 2048][..]);
}
