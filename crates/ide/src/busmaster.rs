//! SFF-8038i bus master IDE registers and the PRD table walker.

use std::sync::Arc;

use crate::DmaMemory;
use crate::backend::SharedBlocks;
use crate::channel::{Channel, DmaReq, Kind, Pending, Stream};
use crate::worker::{Done, Job, Op};

const CMD_START: u8 = 0x01;
const CMD_TO_MEMORY: u8 = 0x08;

const ST_ACTIVE: u8 = 0x01;
const ST_ERROR: u8 = 0x02;
const ST_INTR: u8 = 0x04;
const ST_DRIVE_CAPS: u8 = 0x60;

const PRD_EOT: u32 = 1 << 31;

#[derive(Default, snapshot::Snap)]
pub struct BusMaster {
    cmd: u8,
    status: u8,
    prd: u32,
}

impl BusMaster {
    pub fn started(&self) -> bool {
        self.cmd & CMD_START != 0
    }

    /// The interrupt bit latches on a rising edge of the channel's INTRQ.
    pub fn irq_edge(&mut self) {
        self.status |= ST_INTR;
    }
}

/// The memory side of a transfer, read from the PRD table when it starts.
pub struct Plan {
    segs: Vec<(u32, usize)>,
    /// Bytes the table has room for, at most the request's length.
    pub len: usize,
    /// The table ended before the request did.
    short: bool,
    /// The last entry the transfer used was the one marked end of table,
    /// and the transfer filled it.
    table_used_up: bool,
}

impl Plan {
    fn walk(mut prd: u32, total: usize, mem: &mut dyn DmaMemory) -> Plan {
        let mut plan = Plan { segs: Vec::new(), len: 0, short: false, table_used_up: false };
        while plan.len < total {
            let mut entry = [0u8; 8];
            mem.read_phys(prd, &mut entry);
            let addr = u32::from_le_bytes(entry[0..4].try_into().unwrap()) & !1;
            let flags = u32::from_le_bytes(entry[4..8].try_into().unwrap());
            let len = match flags & 0xfffe {
                0 => 0x1_0000,
                n => n as usize,
            };
            let n = len.min(total - plan.len);
            plan.segs.push((addr, n));
            plan.len += n;
            if flags & PRD_EOT != 0 {
                plan.table_used_up = n == len;
                plan.short = plan.len < total;
                break;
            }
            prd = prd.wrapping_add(8);
        }
        plan
    }

    fn gather(&self, mem: &mut dyn DmaMemory, buf: &mut [u8]) {
        let mut pos = 0;
        for &(addr, n) in &self.segs {
            mem.read_phys(addr, &mut buf[pos..pos + n]);
            pos += n;
        }
    }

    fn scatter(&self, mem: &mut dyn DmaMemory, buf: &[u8]) {
        let mut pos = 0;
        for &(addr, n) in &self.segs {
            mem.write_phys(addr, &buf[pos..pos + n]);
            pos += n;
        }
    }
}

pub enum DmaOutcome {
    Done,
    /// The PRD table ended before the device transferred everything.
    ShortTable,
    Io,
}

impl Channel {
    pub fn bm_read(&self, off: usize) -> u8 {
        match off {
            0 => self.bm.cmd,
            2 => self.bm.status,
            4..=7 => (self.bm.prd >> (8 * (off - 4))) as u8,
            _ => 0,
        }
    }

    pub fn bm_write(&mut self, off: usize, v: u8, mem: &mut dyn DmaMemory) {
        match off {
            0 => {
                let was = self.bm.cmd;
                self.bm.cmd = v & (CMD_START | CMD_TO_MEMORY);
                if v & CMD_START == 0 {
                    self.bm.status &= !ST_ACTIVE;
                } else if was & CMD_START == 0 {
                    self.bm.status |= ST_ACTIVE;
                    if self.dma.is_some() {
                        self.run_dma(mem);
                    }
                }
            }
            2 => {
                self.bm.status &= !(v & (ST_ERROR | ST_INTR));
                self.bm.status = (self.bm.status & !ST_DRIVE_CAPS) | (v & ST_DRIVE_CAPS);
            }
            4..=7 => {
                let shift = 8 * (off - 4);
                self.bm.prd = (self.bm.prd & !(0xff << shift)) | ((v as u32) << shift);
                self.bm.prd &= !3;
            }
            _ => {}
        }
    }

    /// Moves the queued DMA request's data through the PRD table, on the
    /// worker thread when there is one and the backend can be shared.
    pub fn run_dma(&mut self, mem: &mut dyn DmaMemory) {
        let Some((slot, req)) = self.dma.take() else { return };
        let plan = Plan::walk(self.bm.prd, req.len(), mem);
        let mut buf = std::mem::take(&mut self.dma_buf);
        buf.clear();
        buf.resize(plan.len, 0);
        if !req.to_memory() {
            plan.gather(mem, &mut buf);
        }
        if let Some((io, op)) = self.shared_io(slot, &req) {
            self.link.as_ref().unwrap().submit(Job { io, op, buf });
            self.pending = Some(Pending::Dma { slot, req, plan });
            return;
        }
        let res = if req.to_memory() { self.dma_source(slot, &req, &mut buf) } else { self.dma_sink(slot, &req, &buf) };
        self.finish_dma(slot, req, plan, Done { buf, res }, mem);
    }

    /// The worker's view of the device's storage and what to do there, if
    /// the request can run on the worker.
    fn shared_io(&mut self, slot: usize, req: &DmaReq) -> Option<(Arc<dyn SharedBlocks>, Op)> {
        self.link.as_ref()?;
        let op = match req {
            DmaReq::AtaRead { lba, .. } => Op::Read(lba * 512),
            DmaReq::AtaWrite { lba, .. } => Op::Write(lba * 512),
            DmaReq::AtapiIn { stream: Stream::Linear(base), .. } => Op::Read(*base),
            _ => return None,
        };
        Some((self.dev[slot].backend()?.shared()?, op))
    }

    pub fn finish_dma(&mut self, slot: usize, req: DmaReq, plan: Plan, done: Done, mem: &mut dyn DmaMemory) {
        let (moved, outcome) = match done.res {
            Err(_) => (0, DmaOutcome::Io),
            Ok(()) => {
                if req.to_memory() {
                    plan.scatter(mem, &done.buf);
                }
                (plan.len, if plan.short { DmaOutcome::ShortTable } else { DmaOutcome::Done })
            }
        };
        self.dma_buf = done.buf;
        match outcome {
            DmaOutcome::Done if !plan.table_used_up => {}
            DmaOutcome::Done => self.bm.status &= !ST_ACTIVE,
            _ => self.bm.status = (self.bm.status & !ST_ACTIVE) | ST_ERROR,
        }
        self.dma_bytes += moved as u64;
        let saved = self.sel;
        self.sel = slot;
        self.dma_finished(req, moved, outcome);
        self.sel = saved;
    }

    fn dma_source(&mut self, slot: usize, req: &DmaReq, out: &mut [u8]) -> std::io::Result<()> {
        let d = &mut self.dev[slot];
        match req {
            DmaReq::AtaRead { lba, .. } => {
                let b = d.backend().ok_or(std::io::ErrorKind::NotFound)?;
                b.read_at(lba * 512, out)
            }
            DmaReq::AtapiIn { stream, .. } => d.read_stream(stream, 0, out),
            _ => unreachable!(),
        }
    }

    fn dma_sink(&mut self, slot: usize, req: &DmaReq, data: &[u8]) -> std::io::Result<()> {
        match req {
            DmaReq::AtaWrite { lba, .. } => {
                let b = self.dev[slot].backend().ok_or(std::io::ErrorKind::NotFound)?;
                b.write_at(lba * 512, data)
            }
            DmaReq::AtapiOut { .. } => {
                if let Kind::Cdrom(c) = &mut self.dev[slot].kind {
                    c.xbox.select(data);
                }
                Ok(())
            }
            _ => unreachable!(),
        }
    }

    fn dma_finished(&mut self, req: DmaReq, done: usize, outcome: DmaOutcome) {
        match req {
            DmaReq::AtaRead { lba, .. } | DmaReq::AtaWrite { lba, .. } => self.ata_dma_finished(lba, done, outcome),
            DmaReq::AtapiIn { .. } | DmaReq::AtapiOut { .. } => self.atapi_dma_finished(outcome),
        }
    }
}
