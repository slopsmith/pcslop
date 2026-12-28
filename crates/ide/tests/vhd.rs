use std::io::ErrorKind;
use std::path::PathBuf;

use ide::open_disk;

const BLOCK: u64 = 0x20_0000;
const END: [u8; 4] = *b"end!";

struct Image(PathBuf);

impl Image {
    fn new(name: &str, bytes: &[u8]) -> Self {
        let path = std::env::temp_dir().join(format!("pcslop-{}-{name}", std::process::id()));
        std::fs::write(&path, bytes).unwrap();
        Image(path)
    }

    fn size(&self) -> u64 {
        std::fs::metadata(&self.0).unwrap().len()
    }
}

impl Drop for Image {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn seal(b: &mut [u8], at: usize) {
    let sum = b.iter().fold(0u32, |sum, &v| sum + v as u32);
    b[at..at + 4].copy_from_slice(&(!sum).to_be_bytes());
}

fn footer(kind: u32, len: u64) -> [u8; 512] {
    let mut f = [0; 512];
    f[..8].copy_from_slice(b"conectix");
    f[12..16].copy_from_slice(&0x1_0000u32.to_be_bytes());
    f[16..24].copy_from_slice(&if kind == 2 { !0 } else { 512u64 }.to_be_bytes());
    f[48..56].copy_from_slice(&len.to_be_bytes());
    f[60..64].copy_from_slice(&kind.to_be_bytes());
    seal(&mut f, 64);
    f
}

/// An empty growing image: footer copy, header, block table, footer.
fn growing(kind: u32, len: u64) -> Vec<u8> {
    let blocks = len.div_ceil(BLOCK) as u32;
    let mut header = [0; 1024];
    header[..8].copy_from_slice(b"cxsparse");
    header[16..24].copy_from_slice(&1536u64.to_be_bytes());
    header[28..32].copy_from_slice(&blocks.to_be_bytes());
    header[32..36].copy_from_slice(&(BLOCK as u32).to_be_bytes());
    seal(&mut header, 36);
    let table = vec![0xff; (blocks as usize * 4).next_multiple_of(512)];
    [&footer(kind, len)[..], &header, &table, &footer(kind, len)].concat()
}

#[test]
fn a_growing_image_takes_space_only_for_blocks_with_data() {
    let image = Image::new("grow", &growing(3, 100 * BLOCK));
    let empty = image.size();
    let mut disk = open_disk(&image.0, false).unwrap();
    assert_eq!(disk.len(), 100 * BLOCK);
    let mut buf = [1; 512];
    disk.read_at(50 * BLOCK, &mut buf).unwrap();
    assert_eq!(buf, [0; 512], "a block that was never written reads as zeros");
    disk.write_at(7 * BLOCK, &[0; 4096]).unwrap();
    assert_eq!(image.size(), empty, "zeros need no block");
    disk.write_at(9 * BLOCK - 2, &END).unwrap();
    assert_eq!(image.size(), empty + 2 * (BLOCK + 512));
    drop(disk);

    let mut disk = open_disk(&image.0, true).unwrap();
    let mut got = [0; 8];
    disk.read_at(9 * BLOCK - 4, &mut got).unwrap();
    assert_eq!(&got, b"\0\0end!\0\0");
    let bytes = std::fs::read(&image.0).unwrap();
    assert_eq!(bytes[bytes.len() - 512..], footer(3, 100 * BLOCK), "other programs look for the footer at the end");
}

#[test]
fn a_growing_image_opens_without_its_last_sector() {
    let image = Image::new("cut", &growing(3, 4 * BLOCK));
    open_disk(&image.0, false).unwrap().write_at(BLOCK, &END).unwrap();
    let bytes = std::fs::read(&image.0).unwrap();
    std::fs::write(&image.0, &bytes[..bytes.len() - 512]).unwrap();
    let mut disk = open_disk(&image.0, false).unwrap();
    disk.write_at(0, &END).unwrap();
    let mut got = [0; 4];
    for at in [0, BLOCK] {
        disk.read_at(at, &mut got).unwrap();
        assert_eq!(got, END);
    }
}

#[test]
fn a_fixed_image_hides_its_footer() {
    let image = Image::new("fixed", &[&[7; 4096][..], &footer(2, 4096)].concat());
    let mut disk = open_disk(&image.0, false).unwrap();
    assert_eq!(disk.len(), 4096);
    disk.write_at(4092, &END).unwrap();
    assert_eq!(disk.write_at(4094, &END).unwrap_err().kind(), ErrorKind::UnexpectedEof);
    assert_eq!(std::fs::read(&image.0).unwrap()[4092..], [&END[..], &footer(2, 4096)].concat());
}

#[test]
fn images_that_cannot_be_used_as_a_raw_disk_are_refused() {
    let mut broken = growing(3, 4 * BLOCK);
    broken[1536..1540].copy_from_slice(&3u32.to_be_bytes());
    for (name, bytes, kind) in [
        ("differencing", growing(4, 4 * BLOCK), ErrorKind::Unsupported),
        ("broken", broken, ErrorKind::InvalidData),
        ("qcow2", [&b"QFI\xfb"[..], &[0; 1024]].concat(), ErrorKind::Unsupported),
    ] {
        let image = Image::new(name, &bytes);
        assert_eq!(open_disk(&image.0, false).err().map(|e| e.kind()), Some(kind), "{name}");
    }
}

#[test]
fn a_raw_disk_that_holds_a_footer_somewhere_stays_raw() {
    let image = Image::new("raw", &[&[7; 4096][..], &footer(2, 512)].concat());
    assert_eq!(open_disk(&image.0, false).unwrap().len(), 4608);
}
