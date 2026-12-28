//! PIIX3 IDE function (PCI 8086:7010): two legacy-mode channels with ATA
//! hard disks and ATAPI CD-ROMs, plus SFF-8038i bus master DMA.

mod ata;
mod atapi;
mod backend;
mod busmaster;
mod channel;
mod security;
mod vhd;
mod worker;
pub mod xbox;

pub use backend::{BlockBackend, FileBackend, MemBackend, SharedBlocks, open_disk};

use channel::Channel;

pub const PCI_VENDOR: u16 = 0x8086;
pub const PCI_DEVICE: u16 = 0x7010;
/// The ICH7's parallel ATA function, register-compatible for what is modelled here.
pub const ICH7_PCI_DEVICE: u16 = 0x27df;
pub const PCI_CLASS: u8 = 0x01;
pub const PCI_SUBCLASS: u8 = 0x01;
/// Both channels in legacy mode, bus master capable.
pub const PCI_PROG_IF: u8 = 0x80;
/// Class code as `(class << 16) | (subclass << 8) | prog_if`.
pub const PCI_CLASS_CODE: u32 = (PCI_CLASS as u32) << 16 | (PCI_SUBCLASS as u32) << 8 | PCI_PROG_IF as u32;

/// Guest physical memory as seen by the bus master engine.
pub trait DmaMemory {
    fn read_phys(&mut self, addr: u32, buf: &mut [u8]);
    fn write_phys(&mut self, addr: u32, buf: &[u8]);
}

const CMD_BASE: [u16; 2] = [0x1f0, 0x170];
const CTL_PORT: [u16; 2] = [0x3f6, 0x376];

#[derive(snapshot::Snap)]
pub struct Ide {
    ch: [Channel; 2],
    bm_base: Option<u16>,
    /// Data port accesses, for the status report.
    #[snap(skip)]
    pio_accesses: u64,
    #[snap(skip)]
    worker: Option<worker::Worker>,
}

impl Default for Ide {
    fn default() -> Self {
        Self::new()
    }
}

impl Ide {
    pub fn new() -> Self {
        Ide { ch: [Channel::new(), Channel::new()], bm_base: None, pio_accesses: 0, worker: None }
    }

    /// Moves backend I/O of bus master transfers and FLUSH CACHE onto a
    /// thread, for drives whose backend can be shared. A transfer then ends
    /// in a later [`Ide::poll`]; `wake` is called when one can.
    pub fn start_worker(&mut self, wake: Box<dyn Fn() + Send + Sync>) {
        for ch in &mut self.ch {
            ch.cancel();
        }
        let w = worker::Worker::spawn(wake);
        for (i, ch) in self.ch.iter_mut().enumerate() {
            ch.link = Some(w.link(i));
        }
        self.worker = Some(w);
    }

    /// Completes the transfers the worker has finished. True if any did,
    /// so the interrupt lines may have changed.
    pub fn poll(&mut self, mem: &mut dyn DmaMemory) -> bool {
        let a = self.ch[0].poll(mem);
        let b = self.ch[1].poll(mem);
        a || b
    }

    /// Waits for the worker and completes what it was doing, for a
    /// snapshot or a medium change.
    pub fn finish(&mut self, mem: &mut dyn DmaMemory) {
        for ch in &mut self.ch {
            ch.settle(mem);
        }
    }

    /// Waits for the worker and forgets what it was doing, before the
    /// whole state is replaced.
    pub fn cancel(&mut self) {
        for ch in &mut self.ch {
            ch.cancel();
        }
    }

    pub fn attach_disk(&mut self, channel: usize, slot: usize, b: Box<dyn BlockBackend>) {
        self.ch[channel].attach_disk(slot, b);
    }

    /// Gives the disk in the slot a password, which it wants after every power-on. Any password is right.
    pub fn lock_disk(&mut self, channel: usize, slot: usize) {
        if let channel::Kind::Disk(d) = &mut self.ch[channel].dev[slot].kind {
            d.security = security::Security::with_password();
        }
    }

    /// Whether the slot has a drive.
    pub fn attached(&self, channel: usize, slot: usize) -> bool {
        self.ch[channel].dev[slot].present()
    }

    /// Leaves the slot without a drive.
    pub fn detach(&mut self, channel: usize, slot: usize) {
        self.ch[channel].detach(slot);
    }

    /// Attaches a CD-ROM drive, or changes the medium if the slot already
    /// holds one (`None` ejects it). A medium change raises a unit attention.
    pub fn attach_cdrom(&mut self, channel: usize, slot: usize, b: Option<Box<dyn BlockBackend>>) {
        self.ch[channel].attach_cdrom(slot, b);
    }

    /// Attaches the Xbox's DVD drive, or changes its medium. `disc` is None for one that is not an Xbox disc.
    pub fn attach_xbox_drive(&mut self, channel: usize, slot: usize, b: Option<Box<dyn BlockBackend>>, disc: Option<xbox::Disc>) {
        self.ch[channel].attach_xbox_drive(slot, b, disc);
    }

    /// Writes buffered data of every disk to its backend's storage. Call
    /// [`Ide::finish`] first, or a transfer on the worker may still be going.
    pub fn flush(&mut self) -> std::io::Result<()> {
        for ch in &mut self.ch {
            for d in &mut ch.dev {
                if let channel::Kind::Disk(disk) = &mut d.kind {
                    disk.backend.flush()?;
                }
            }
        }
        Ok(())
    }

    /// The channels that wait for the guest or for a transfer.
    pub fn describe(&self) -> String {
        self.ch.iter().enumerate().filter_map(|(c, ch)| Some(format!(" ch{c} {}", ch.describe()?))).collect()
    }

    /// Data port accesses and bytes moved by DMA since power-on.
    pub fn transfer_counts(&self) -> (u64, u64) {
        (self.pio_accesses, self.ch.iter().map(|c| c.dma_bytes).sum())
    }

    pub fn set_bus_master_base(&mut self, base: Option<u16>) {
        self.bm_base = base.map(|b| b & !0xf);
    }

    /// Mirrors the IDE Decode Enable bit of a channel's IDETIM register
    /// (config 0x41 bit 7 / 0x43 bit 7). Channels decode by default.
    pub fn set_channel_enabled(&mut self, channel: usize, enabled: bool) {
        self.ch[channel].enabled = enabled;
    }

    /// None if the port is not ours.
    pub fn io_read(&mut self, port: u16, size: u8) -> Option<u32> {
        for (c, ch) in self.ch.iter_mut().enumerate() {
            if !ch.enabled {
                continue;
            }
            let base = CMD_BASE[c];
            if port == base {
                self.pio_accesses += 1;
                return Some(ch.read_data(size));
            }
            if (base + 1..base + 8).contains(&port) {
                let mut v = 0;
                for i in 0..size.min(4) as u16 {
                    let p = port + i;
                    let b = if p < base + 8 { ch.read_reg(p - base) } else { 0xff };
                    v |= (b as u32) << (8 * i);
                }
                return Some(v);
            }
            if port == CTL_PORT[c] {
                return Some(ch.read_alt_status() as u32 | (u32::MAX << 8) & size_mask(size));
            }
        }
        let bm = self.bm_base?;
        if (bm..bm + 16).contains(&port) {
            let mut v = 0;
            for i in 0..size.min(4) as u16 {
                let off = (port - bm + i) as usize;
                let b = if off < 16 { self.ch[off / 8].bm_read(off % 8) } else { 0xff };
                v |= (b as u32) << (8 * i);
            }
            return Some(v);
        }
        None
    }

    fn data_channel(&self, port: u16) -> Option<usize> {
        (0..2).find(|&c| self.ch[c].enabled && CMD_BASE[c] == port)
    }

    /// Copies what the next `size`-byte reads of data port `port` give into
    /// `out`, without the one that ends the data block, and returns the length.
    pub fn data_ahead(&self, port: u16, size: u8, out: &mut [u8]) -> usize {
        self.data_channel(port).map_or(0, |c| self.ch[c].data_ahead(size as usize, out))
    }

    /// Moves past `bytes` that `data_ahead` gave.
    pub fn skip_data(&mut self, port: u16, size: u8, bytes: usize) {
        self.pio_accesses += (bytes / size as usize) as u64;
        if let Some(c) = self.data_channel(port) {
            self.ch[c].skip_data(bytes);
        }
    }

    /// false if the port is not ours. DMA may run during this call, and a
    /// write to a channel waits for its transfer on the worker first.
    pub fn io_write(&mut self, port: u16, size: u8, value: u32, mem: &mut dyn DmaMemory) -> bool {
        for (c, ch) in self.ch.iter_mut().enumerate() {
            if !ch.enabled {
                continue;
            }
            let base = CMD_BASE[c];
            if port >= base && port < base + 8 || port == CTL_PORT[c] {
                ch.settle(mem);
            }
            if port == base {
                self.pio_accesses += 1;
                ch.write_data(size, value, mem);
                return true;
            }
            if (base + 1..base + 8).contains(&port) {
                for i in 0..size.min(4) as u16 {
                    if port + i < base + 8 {
                        ch.write_reg(port + i - base, (value >> (8 * i)) as u8, mem);
                    }
                }
                return true;
            }
            if port == CTL_PORT[c] {
                ch.write_devctl(value as u8);
                return true;
            }
        }
        let Some(bm) = self.bm_base else { return false };
        if (bm..bm + 16).contains(&port) {
            for i in 0..size.min(4) as u16 {
                let off = (port - bm + i) as usize;
                if off < 16 {
                    self.ch[off / 8].settle(mem);
                    self.ch[off / 8].bm_write(off % 8, (value >> (8 * i)) as u8, mem);
                }
            }
            return true;
        }
        false
    }

    /// Current level of IRQ14 (channel 0) / IRQ15 (channel 1).
    pub fn irq(&self, channel: usize) -> bool {
        self.ch[channel].irq()
    }

    /// True once after IRQ14 (channel 0) / IRQ15 (channel 1) went low, even
    /// when it is high again by now.
    pub fn take_irq_drop(&mut self, channel: usize) -> bool {
        self.ch[channel].take_dropped()
    }

    pub fn reset(&mut self) {
        for ch in &mut self.ch {
            ch.hard_reset();
        }
    }
}

fn size_mask(size: u8) -> u32 {
    match size {
        1 => 0xff,
        2 => 0xffff,
        _ => u32::MAX,
    }
}

/// `PCSLOP_IDE_TRACE` logs ATAPI packets and failed commands.
pub(crate) fn trace() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("PCSLOP_IDE_TRACE").is_some_and(|v| !v.is_empty()))
}
