//! Virtual PC's VHD images, fixed and growing, from Microsoft's
//! "Virtual Hard Disk Image Format Specification" 1.0.

use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::sync::{Arc, Mutex};

use crate::backend::{BlockBackend, SharedBlocks, write_barrier};

const SECTOR: u64 = 512;
const FOOTER: usize = 512;
const HEADER: usize = 1024;
const UNALLOCATED: u32 = !0;
const FIXED: u32 = 2;
const DYNAMIC: u32 = 3;
const DIFFERENCING: u32 = 4;

fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(b[at..at + 4].try_into().unwrap())
}

fn be64(b: &[u8], at: usize) -> u64 {
    u64::from_be_bytes(b[at..at + 8].try_into().unwrap())
}

fn bad(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("broken VHD image: {what}"))
}

/// The one's complement of the sum of all bytes but those of the checksum at `at`.
fn checksum(b: &[u8], at: usize) -> u32 {
    !b.iter().enumerate().filter(|(i, _)| !(at..at + 4).contains(i)).fold(0u32, |sum, (_, &v)| sum.wrapping_add(v as u32))
}

fn is_footer(b: &[u8; FOOTER]) -> bool {
    b.starts_with(b"conectix") && be32(b, 64) == checksum(b, 64)
}

struct Growing {
    /// The first sector of each block, whose bitmap comes before its data.
    blocks: Vec<u32>,
    /// Blocks whose bitmap says that every sector is in use.
    full: Vec<bool>,
    /// Where the next block goes, over the footer at the end of the file.
    end: u64,
}

struct Layout {
    footer: [u8; FOOTER],
    table: u64,
    block: u64,
    bitmap: u64,
    growing: Mutex<Growing>,
}

struct VhdIo {
    file: File,
    read_only: bool,
    len: u64,
    /// None for a fixed image, which is a raw one with a footer.
    layout: Option<Layout>,
}

/// A VHD image that is fixed or grows with what the guest writes.
pub struct VhdBackend(Arc<VhdIo>);

impl VhdBackend {
    /// Opens `file` if it is a VHD, and gives it back if it is not.
    pub(crate) fn probe(file: File, read_only: bool) -> io::Result<Result<Self, File>> {
        let size = file.metadata()?.len();
        if size < FOOTER as u64 {
            return Ok(Err(file));
        }
        let (mut first, mut last) = ([0; FOOTER], [0; FOOTER]);
        file.read_exact_at(&mut first, 0)?;
        file.read_exact_at(&mut last, size - FOOTER as u64)?;
        let has_end = is_footer(&last);
        // A growing image has a copy in front, in case the end gets lost.
        let footer = match (has_end, is_footer(&first)) {
            (true, _) => last,
            (_, true) => first,
            _ => return Ok(Err(file)),
        };
        let len = be64(&footer, 48);
        let layout = match be32(&footer, 60) {
            FIXED if len == size - FOOTER as u64 => None,
            // Not a fixed image, so its last sector is the guest's data.
            FIXED => return Ok(Err(file)),
            DYNAMIC => Some(Layout::read(&file, footer, size, has_end, len)?),
            DIFFERENCING => {
                return Err(io::Error::new(io::ErrorKind::Unsupported, "this VHD image holds only the changes to another one; merge the two first"));
            }
            _ => return Err(bad("unknown disk type")),
        };
        Ok(Ok(VhdBackend(Arc::new(VhdIo { file, read_only, len, layout }))))
    }
}

impl Layout {
    fn read(file: &File, footer: [u8; FOOTER], size: u64, has_end: bool, len: u64) -> io::Result<Self> {
        let mut header = [0; HEADER];
        file.read_exact_at(&mut header, be64(&footer, 16))?;
        if !header.starts_with(b"cxsparse") || be32(&header, 36) != checksum(&header, 36) {
            return Err(bad("no header"));
        }
        let (table, entries, block) = (be64(&header, 16), be32(&header, 28) as usize, be32(&header, 32) as u64);
        if !block.is_power_of_two() || block < SECTOR {
            return Err(bad("block size"));
        }
        if len.div_ceil(block) > entries as u64 || entries as u64 * 4 > size {
            return Err(bad("block table size"));
        }
        let mut raw = vec![0; entries * 4];
        file.read_exact_at(&mut raw, table)?;
        let blocks: Vec<u32> = raw.as_chunks().0.iter().map(|&b| u32::from_be_bytes(b)).collect();
        let bitmap = (block / SECTOR / 8).next_multiple_of(SECTOR);
        let end = if has_end { size - FOOTER as u64 } else { size }.next_multiple_of(SECTOR);
        if blocks.iter().any(|&b| b != UNALLOCATED && b as u64 * SECTOR + bitmap + block > end) {
            return Err(bad("a block lies past the end of the file"));
        }
        let growing = Mutex::new(Growing { full: vec![false; entries], blocks, end });
        Ok(Layout { footer, table, block, bitmap, growing })
    }

    /// Runs `f` on each part of `off..off + len` that lies in one block:
    /// the block, the offset in it and the range of the buffer.
    fn parts(&self, off: u64, len: usize, mut f: impl FnMut(usize, u64, std::ops::Range<usize>) -> io::Result<()>) -> io::Result<()> {
        let mut done = 0;
        while done < len {
            let at = off + done as u64;
            let inside = at % self.block;
            let n = (len - done).min((self.block - inside) as usize);
            f((at / self.block) as usize, inside, done..done + n)?;
            done += n;
        }
        Ok(())
    }

    fn read_at(&self, file: &File, off: u64, buf: &mut [u8]) -> io::Result<()> {
        let g = self.growing.lock().unwrap();
        self.parts(off, buf.len(), |block, inside, range| match g.blocks[block] {
            UNALLOCATED => {
                buf[range].fill(0);
                Ok(())
            }
            b => file.read_exact_at(&mut buf[range], b as u64 * SECTOR + self.bitmap + inside),
        })
    }

    fn write_at(&self, file: &File, off: u64, buf: &[u8]) -> io::Result<()> {
        let mut g = self.growing.lock().unwrap();
        self.parts(off, buf.len(), |block, inside, range| {
            let data = &buf[range];
            if g.blocks[block] == UNALLOCATED {
                if data.iter().all(|&b| b == 0) {
                    return Ok(());
                }
                self.allocate(file, &mut g, block)?;
            }
            let start = g.blocks[block] as u64 * SECTOR;
            if !g.full[block] {
                self.fill_bitmap(file, start)?;
                g.full[block] = true;
            }
            file.write_all_at(data, start + self.bitmap + inside)
        })
    }

    /// Marks every sector of a block as written. The unwritten ones hold zeros anyway.
    fn fill_bitmap(&self, file: &File, start: u64) -> io::Result<()> {
        file.write_all_at(&vec![0xff; self.bitmap as usize], start)
    }

    /// Adds a block of zeros. The table names it last, so that a crash on the way only wastes its space.
    fn allocate(&self, file: &File, g: &mut Growing, block: usize) -> io::Result<()> {
        let start = g.end;
        let end = start + self.bitmap + self.block;
        let sector = u32::try_from(start / SECTOR).ok().filter(|&s| s != UNALLOCATED);
        let sector = sector.ok_or_else(|| io::Error::new(io::ErrorKind::StorageFull, "the VHD image cannot grow past 2 TB"))?;
        file.set_len(end + FOOTER as u64)?;
        file.write_all_at(&self.footer, end)?;
        self.fill_bitmap(file, start)?;
        write_barrier(file)?;
        file.write_all_at(&sector.to_be_bytes(), self.table + block as u64 * 4)?;
        g.blocks[block] = sector;
        g.full[block] = true;
        g.end = end;
        Ok(())
    }
}

impl VhdIo {
    fn check(&self, off: u64, len: usize) -> io::Result<()> {
        let inside = off.checked_add(len as u64).is_some_and(|end| end <= self.len);
        if inside { Ok(()) } else { Err(io::ErrorKind::UnexpectedEof.into()) }
    }
}

impl SharedBlocks for VhdIo {
    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        self.check(off, buf.len())?;
        match &self.layout {
            None => self.file.read_exact_at(buf, off),
            Some(l) => l.read_at(&self.file, off, buf),
        }
    }

    fn write_at(&self, off: u64, buf: &[u8]) -> io::Result<()> {
        if self.read_only {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "read-only image"));
        }
        self.check(off, buf.len())?;
        match &self.layout {
            None => self.file.write_all_at(buf, off),
            Some(l) => l.write_at(&self.file, off, buf),
        }
    }

    fn flush(&self) -> io::Result<()> {
        if self.read_only { Ok(()) } else { write_barrier(&self.file) }
    }
}

impl BlockBackend for VhdBackend {
    fn len(&self) -> u64 {
        self.0.len
    }

    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        self.0.read_at(off, buf)
    }

    fn write_at(&mut self, off: u64, buf: &[u8]) -> io::Result<()> {
        self.0.write_at(off, buf)
    }

    fn read_only(&self) -> bool {
        self.0.read_only
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }

    fn shared(&self) -> Option<Arc<dyn SharedBlocks>> {
        Some(self.0.clone())
    }
}
