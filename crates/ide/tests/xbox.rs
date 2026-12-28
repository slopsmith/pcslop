//! The dialogue in which an Xbox's kernel unlocks a disc.

mod common;

use common::{Pc, SEC};
use ide::xbox::{Disc, STRUCTURE_LEN, Security, rc4};
use ide::{BlockBackend, MemBackend};
use sha1::{Digest, Sha1};

const VIDEO_SECTORS: u32 = 6992;
const SECURITY_REQUEST: [u8; 12] = [0xad, 0, 0xff, 0x02, 0xfd, 0xff, 0xfe, 0, 6, 0x64, 0, 0xc0];
const RIGHT: (u8, u32, u32) = (0x51, 0x1122_3344, 0x5566_7788);

/// A security sector with one challenge, as it is on a disc.
fn sector() -> Vec<u8> {
    let mut s = vec![0; 2048];
    s[0] = 0xd1;
    (s[768], s[769]) = (1, 1);
    s[0x49e] = 1;
    s[1183..1227].fill(0x5a);
    s[770..781].copy_from_slice(&[&[1, RIGHT.0][..], &RIGHT.1.to_le_bytes(), &[0], &RIGHT.2.to_le_bytes()].concat());
    let key = Sha1::digest(&s[1183..1227]);
    rc4(&key[..7], &mut s[770..1023]);
    let hash = Sha1::new().chain_update(1227u32.to_le_bytes()).chain_update(&s[..1227]).finalize();
    s[1227..1247].copy_from_slice(&hash);
    s
}

/// The image of a game partition with 8000 sectors.
fn image() -> Box<dyn BlockBackend> {
    let mut data = vec![0; 8000 * 2048];
    data[0x10000..0x10014].copy_from_slice(b"MICROSOFT*XBOX*MEDIA");
    Box::new(MemBackend::new(data, true))
}

/// The image of a whole disc, empty but for the mark of its game partition.
struct WholeDisc;

impl BlockBackend for WholeDisc {
    fn len(&self) -> u64 {
        0x1_d26a_8000
    }
    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> std::io::Result<()> {
        buf.fill(0);
        if off == 0x1831_0000 {
            buf[..20].copy_from_slice(b"MICROSOFT*XBOX*MEDIA");
        }
        Ok(())
    }
    fn write_at(&mut self, _: u64, _: &[u8]) -> std::io::Result<()> {
        Err(std::io::ErrorKind::ReadOnlyFilesystem.into())
    }
    fn read_only(&self) -> bool {
        true
    }
}

fn pc(security: Option<Security>) -> Pc {
    let mut pc = Pc::new();
    let mut image = image();
    let disc = Disc::new(image.as_mut(), security).unwrap();
    assert!(disc.is_some());
    pc.ide.attach_xbox_drive(1, 0, Some(image), disc);
    pc.clear_ua(SEC);
    pc
}

fn capacity(pc: &mut Pc) -> u32 {
    let last = pc.packet_data(SEC, &[0x25], 8);
    u32::from_be_bytes(last[..4].try_into().unwrap()) + 1
}

fn sense(pc: &mut Pc) -> Vec<u8> {
    pc.packet_data(SEC, &[0x5a, 0, 0x3e, 0, 0, 0, 0, 0, 28, 0], 28)[8..].to_vec()
}

fn challenge(pc: &mut Pc, id: u8, value: u32, game: bool) -> Vec<u8> {
    let mut page = vec![0, 26, 0, 0, 0, 0, 0, 0, 0x3e, 18, game as u8, 1, 0, 0xd1, 2, id];
    page.extend(value.to_le_bytes());
    page.resize(28, 0);
    pc.outb(SEC + 4, 0xfe);
    pc.outb(SEC + 5, 0xff);
    pc.outb(SEC + 7, 0xa0);
    pc.write_pio(SEC, &[0x55, 0x10, 0, 0, 0, 0, 0, 0, 28, 0, 0, 0], 2);
    pc.write_pio(SEC, &page, 2);
    sense(pc)
}

#[test]
fn the_game_partition_appears_after_the_right_challenge() {
    let mut pc = pc(Some(Security::new(&sector()).unwrap()));
    assert_eq!(pc.packet_data(SEC, &SECURITY_REQUEST, STRUCTURE_LEN as u16)[4..1231], sector()[..1227]);
    assert_eq!(sense(&mut pc)[..8], [0x3e, 18, 0, 1, 0, 0xd1, 2, 0]);
    assert_eq!(capacity(&mut pc), VIDEO_SECTORS);
    let read_descriptor = [0x28, 0, 0, 0, 0, 32, 0, 0, 1, 0];
    assert_eq!(pc.packet_data(SEC, &read_descriptor, 2048), [0; 2048]);

    let answer = challenge(&mut pc, RIGHT.0, RIGHT.1, false);
    assert_eq!((answer[4], &answer[12..16]), (1, &RIGHT.2.to_le_bytes()[..]));
    assert_eq!(capacity(&mut pc), VIDEO_SECTORS);
    assert_eq!(challenge(&mut pc, RIGHT.0, RIGHT.1, true)[2], 1);
    assert_eq!(capacity(&mut pc), 8000);
    assert_eq!(pc.packet_data(SEC, &read_descriptor, 2048)[..9], *b"MICROSOFT");

    pc.ide.reset();
    pc.clear_ua(SEC);
    assert_eq!(sense(&mut pc)[2..5], [1, 1, 1], "a game starts with a reset, and the kernel does not ask again");
}

#[test]
fn a_wrong_challenge_or_a_new_disc_locks_the_game_partition() {
    let mut pc = pc(Some(Security::new(&sector()).unwrap()));
    challenge(&mut pc, RIGHT.0, RIGHT.1, true);
    assert_eq!(challenge(&mut pc, RIGHT.0, RIGHT.1 + 1, true)[2..5], [0, 1, 0]);
    assert_eq!(capacity(&mut pc), VIDEO_SECTORS);
    challenge(&mut pc, RIGHT.0, RIGHT.1, true);
    pc.packet(SEC, &[0x1b, 0, 0, 0, 2], 0);
    pc.packet(SEC, &[0x1b, 0, 0, 0, 3], 0);
    assert_eq!(sense(&mut pc)[2..5], [0, 1, 0]);
}

#[test]
fn a_game_partition_without_its_security_sector_is_an_ordinary_disc() {
    let mut pc = pc(None);
    assert_eq!(capacity(&mut pc), 8000);
    assert_eq!(pc.packet_data(SEC, &[0x28, 0, 0, 0, 0, 32, 0, 0, 1, 0], 2048)[..9], *b"MICROSOFT");
    let (_, status) = pc.packet(SEC, &SECURITY_REQUEST, STRUCTURE_LEN as u16);
    assert_eq!(status & 1, 1);
    assert_eq!(challenge(&mut pc, 0, 0, true)[2..5], [0; 3]);
}

#[test]
fn a_whole_disc_without_its_security_sector_stays_locked() {
    let mut image = WholeDisc;
    let disc = Disc::new(&mut image, None).unwrap();
    let mut pc = Pc::new();
    pc.ide.attach_xbox_drive(1, 0, Some(Box::new(image)), disc);
    pc.clear_ua(SEC);
    challenge(&mut pc, RIGHT.0, RIGHT.1, true);
    assert_eq!(capacity(&mut pc), VIDEO_SECTORS);
}

#[test]
fn a_security_sector_is_taken_in_every_form_and_checked() {
    let good = sector();
    let answer: Vec<u8> = [&[6, 0x62, 0, 0][..], &good[..1632]].concat();
    let mut with_filler = good.clone();
    with_filler[720] = 9;
    assert!(Security::new(&answer).is_ok() && Security::new(&with_filler).is_ok());
    let mut damaged = good.clone();
    damaged[800] ^= 1;
    assert!(Security::new(&damaged).is_err() && Security::new(&good[..100]).is_err());
}

#[test]
fn the_security_sector_with_the_name_of_the_image_wins() {
    let folder = std::env::temp_dir().join(format!("pcslop-ss-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let game = folder.join("Game.iso");
    assert!(Security::beside(&game).unwrap().is_none());
    std::fs::write(folder.join("SS.bin"), [0; 2048]).unwrap();
    assert!(Security::beside(&game).is_err());
    std::fs::write(folder.join("game.ss.bin"), sector()).unwrap();
    assert!(Security::beside(&game).unwrap().is_some());
    std::fs::remove_dir_all(&folder).unwrap();
}

#[test]
fn an_inserted_disc_is_there_at_the_first_look() {
    let mut pc = Pc::new();
    pc.ide.attach_xbox_drive(1, 0, None, None);
    pc.packet(SEC, &[0; 12], 0);
    let mut image = image();
    let disc = Disc::new(image.as_mut(), None).unwrap();
    pc.ide.attach_xbox_drive(1, 0, Some(image), disc);
    assert_eq!(pc.packet(SEC, &[0; 12], 0).1 & 1, 1);
    assert_eq!(pc.request_sense(SEC).0, 6);
    assert_eq!(pc.packet(SEC, &[0; 12], 0).1 & 1, 0);
}
