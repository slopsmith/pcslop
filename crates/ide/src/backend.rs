//! Block storage behind the emulated drives.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::Arc;

use crate::vhd::VhdBackend;

/// Byte-addressed storage for a disk or CD image.
pub trait BlockBackend: Send {
    fn len(&self) -> u64;
    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> io::Result<()>;
    fn write_at(&mut self, off: u64, buf: &[u8]) -> io::Result<()>;
    fn read_only(&self) -> bool;
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// The same storage for another thread, which reads and writes it only
    /// while the owner leaves it alone. None keeps all I/O on the owner.
    fn shared(&self) -> Option<Arc<dyn SharedBlocks>> {
        None
    }
}

/// Storage that a worker thread can reach through a shared reference.
pub trait SharedBlocks: Send + Sync {
    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<()>;
    fn write_at(&self, off: u64, buf: &[u8]) -> io::Result<()>;
    fn flush(&self) -> io::Result<()>;
}

/// A raw image file.
pub struct FileBackend {
    io: Arc<FileIo>,
    len: u64,
}

struct FileIo {
    file: File,
    read_only: bool,
}

/// Makes sure that no later write reaches the disk before the earlier ones do.
/// After a power cut the image may miss the newest writes but is consistent.
/// `sync_data` also empties the disk's own cache, which takes milliseconds.
#[cfg(target_os = "macos")]
pub(crate) fn write_barrier(file: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    // Not every file system has it.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_BARRIERFSYNC) } == 0 { Ok(()) } else { file.sync_data() }
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn write_barrier(file: &File) -> io::Result<()> {
    file.sync_data()
}

impl FileBackend {
    pub fn open(path: impl AsRef<Path>, read_only: bool) -> io::Result<Self> {
        Self::from_file(OpenOptions::new().read(true).write(!read_only).open(path)?, read_only)
    }

    fn from_file(file: File, read_only: bool) -> io::Result<Self> {
        let len = file.metadata()?.len();
        Ok(FileBackend { io: Arc::new(FileIo { file, read_only }), len })
    }
}

impl SharedBlocks for FileIo {
    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        self.file.read_exact_at(buf, off)
    }

    fn write_at(&self, off: u64, buf: &[u8]) -> io::Result<()> {
        if self.read_only {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "read-only image"));
        }
        self.file.write_all_at(buf, off)
    }

    fn flush(&self) -> io::Result<()> {
        if self.read_only { Ok(()) } else { write_barrier(&self.file) }
    }
}

impl BlockBackend for FileBackend {
    fn len(&self) -> u64 {
        self.len
    }

    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        self.io.read_at(off, buf)
    }

    fn write_at(&mut self, off: u64, buf: &[u8]) -> io::Result<()> {
        self.io.write_at(off, buf)?;
        self.len = self.len.max(off + buf.len() as u64);
        Ok(())
    }

    fn read_only(&self) -> bool {
        self.io.read_only
    }

    fn flush(&mut self) -> io::Result<()> {
        self.io.flush()
    }

    fn shared(&self) -> Option<Arc<dyn SharedBlocks>> {
        Some(self.io.clone())
    }
}

/// Opens a hard disk image: raw, or a VHD, which it knows by its contents.
pub fn open_disk(path: impl AsRef<Path>, read_only: bool) -> io::Result<Box<dyn BlockBackend>> {
    let file = OpenOptions::new().read(true).write(!read_only).open(path)?;
    let file = match VhdBackend::probe(file, read_only)? {
        Ok(vhd) => return Ok(Box::new(vhd)),
        Err(file) => file,
    };
    if let Some(format) = foreign_format(&file) {
        let hint = format!("{format} images are not supported; convert it with qemu-img convert -O raw");
        return Err(io::Error::new(io::ErrorKind::Unsupported, hint));
    }
    Ok(Box::new(FileBackend::from_file(file, read_only)?))
}

/// The name of a format that must not be used as a raw disk, which would ruin it.
fn foreign_format(file: &File) -> Option<&'static str> {
    let mut start = [0; 0x44];
    file.read_exact_at(&mut start, 0).ok()?;
    match &start {
        s if s.starts_with(b"QFI\xfb") => Some("qcow2"),
        s if s.starts_with(b"KDMV") || s.starts_with(b"# Disk DescriptorFile") => Some("VMDK"),
        s if s.starts_with(b"vhdxfile") => Some("VHDX"),
        s if s[0x40..] == 0xbeda_107fu32.to_le_bytes() => Some("VDI"),
        _ => None,
    }
}

/// An image held in memory.
pub struct MemBackend {
    pub data: Vec<u8>,
    pub read_only: bool,
}

impl MemBackend {
    pub fn new(data: Vec<u8>, read_only: bool) -> Self {
        MemBackend { data, read_only }
    }
}

impl BlockBackend for MemBackend {
    fn len(&self) -> u64 {
        self.data.len() as u64
    }

    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        let start = usize::try_from(off).map_err(|_| io::ErrorKind::UnexpectedEof)?;
        let src = self.data.get(start..start + buf.len()).ok_or(io::ErrorKind::UnexpectedEof)?;
        buf.copy_from_slice(src);
        Ok(())
    }

    fn write_at(&mut self, off: u64, buf: &[u8]) -> io::Result<()> {
        if self.read_only {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "read-only image"));
        }
        let start = usize::try_from(off).map_err(|_| io::ErrorKind::UnexpectedEof)?;
        let dst = self.data.get_mut(start..start + buf.len()).ok_or(io::ErrorKind::UnexpectedEof)?;
        dst.copy_from_slice(buf);
        Ok(())
    }

    fn read_only(&self) -> bool {
        self.read_only
    }
}
