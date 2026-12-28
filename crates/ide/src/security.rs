//! The security feature set of ATA disks: a password that the disk wants
//! after power-on, before it gives out its contents.

use crate::channel::{Channel, Kind, Pio, ST_DSC};

const SUPPORTED: u16 = 1 << 0;
const ENABLED: u16 = 1 << 1;
const LOCKED: u16 = 1 << 2;
const FROZEN: u16 = 1 << 3;

#[derive(Clone, Copy, Default, PartialEq, snapshot::Snap)]
pub struct Security {
    enabled: bool,
    locked: bool,
    frozen: bool,
}

impl Security {
    /// The state of a disk with a password after power-on.
    pub fn with_password() -> Security {
        Security { enabled: true, locked: true, frozen: false }
    }

    pub fn power_on(&mut self) {
        *self = Security { enabled: self.enabled, locked: self.enabled, frozen: false };
    }

    /// Word 128 of IDENTIFY DEVICE.
    pub fn identify_word(self) -> u16 {
        [(true, SUPPORTED), (self.enabled, ENABLED), (self.locked, LOCKED), (self.frozen, FROZEN)].iter().map(|&(on, bit)| if on { bit } else { 0 }).sum()
    }

    pub fn enabled(self) -> bool {
        self.enabled
    }

    /// Whether the disk refuses `command` until it gets its password.
    pub fn refuses(self, command: u8) -> bool {
        self.locked && matches!(command, 0x20..=0x42 | 0xc4 | 0xc5 | 0xc8..=0xcb | 0xe7 | 0xea | SET_PASSWORD | DISABLE_PASSWORD | FREEZE)
    }
}

pub const SET_PASSWORD: u8 = 0xf1;
pub const UNLOCK: u8 = 0xf2;
pub const FREEZE: u8 = 0xf5;
pub const DISABLE_PASSWORD: u8 = 0xf6;

impl Channel {
    fn security(&mut self) -> &mut Security {
        match &mut self.dev[self.sel].kind {
            Kind::Disk(d) => &mut d.security,
            _ => unreachable!(),
        }
    }

    pub fn ata_freeze(&mut self) {
        self.security().frozen = true;
        self.complete(ST_DSC);
    }

    pub fn ata_take_password(&mut self, command: u8) {
        if self.security().frozen {
            return self.abort();
        }
        self.dev[self.sel].pio = Pio::Password { command };
        self.start_pio(512, false);
    }

    /// Any password is the right one: the user owns the disk image.
    pub fn ata_password(&mut self, command: u8) {
        let s = self.security();
        match command {
            SET_PASSWORD => s.enabled = true,
            DISABLE_PASSWORD => s.enabled = false,
            _ => s.locked = false,
        }
        self.complete(ST_DSC);
    }
}
