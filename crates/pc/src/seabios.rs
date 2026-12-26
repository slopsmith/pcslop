//! What SeaBIOS learns about the board from QEMU's fw_cfg interface and from CMOS.

use crate::acpi;
use crate::core::Core;
use crate::device::{Devices, Handle};
use crate::fdc;
use crate::fw_cfg::{self, FwCfg};
use crate::rtc::Rtc;

/// A drive SeaBIOS may boot from.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BootDevice {
    /// Floppy drive A: (0) or B: (1).
    Floppy(u8),
    /// The primary master (0) or slave (1) hard disk.
    Disk(u8),
    Cdrom,
}

/// SMBIOS strings by (structure type, field offset within the structure).
const SMBIOS: &[(u8, u16, &str)] = &[
    (0, 4, "pcslop"),
    (0, 5, "SeaBIOS on Hypervisor.framework"),
    (0, 8, "11/17/2026"),
    (1, 4, "pcslop"),
    (1, 5, "Slop Station 86"),
    (1, 6, "Apple Silicon Edition"),
    (1, 26, "Totally Real PC"),
    (3, 4, "pcslop"),
    (4, 7, "pcslop"),
];

pub(crate) struct SeaBios {
    fw_cfg: Handle<FwCfg>,
    layout: acpi::Layout,
}

impl SeaBios {
    /// Describes a board to SeaBIOS through `fw_cfg` and `rtc`.
    pub fn new(fw_cfg: Handle<FwCfg>, rtc: Handle<Rtc>, layout: acpi::Layout, devices: &mut Devices, core: &Core) -> SeaBios {
        let ram = core.mem.ram.len() as u32;
        describe_ram(devices.get_mut(rtc), ram);
        devices.get_mut(rtc).ram[0x5f] = core.irq.lapics.len().saturating_sub(1) as u8;
        let f = devices.get_mut(fw_cfg);
        f.set(fw_cfg::key::RAM_SIZE, (ram as u64).to_le_bytes().to_vec());
        f.add_file("etc/e820", fw_cfg::e820(&[(0, ram as u64, 1)]));
        f.set(fw_cfg::key::SMBIOS_ENTRIES, fw_cfg::smbios_fields(SMBIOS));
        let cpus = core.irq.lapics.len().max(1) as u16;
        f.set(fw_cfg::key::NB_CPUS, cpus.to_le_bytes().to_vec());
        f.set(fw_cfg::key::MAX_CPUS, cpus.to_le_bytes().to_vec());
        if !core.irq.lapics.is_empty() {
            f.add_file("etc/irq0-override", 1u32.to_le_bytes().to_vec());
        }
        let mut s = SeaBios { fw_cfg, layout };
        s.change_layout(devices, core, |_| {});
        s
    }

    /// Rebuilds the ACPI tables for a changed board.
    pub fn change_layout(&mut self, devices: &mut Devices, core: &Core, f: impl FnOnce(&mut acpi::Layout)) {
        f(&mut self.layout);
        let acpi = acpi::build(core.mem.ram.len() as u32, core.irq.lapics.len(), self.layout);
        let f = devices.get_mut(self.fw_cfg);
        f.add_file(acpi::TABLES_FILE, acpi.tables);
        f.add_file(acpi::RSDP_FILE, acpi.rsdp);
        f.add_file(acpi::LOADER_FILE, acpi.loader);
    }

    pub fn set_boot_order(&self, devices: &mut Devices, order: &[BootDevice]) {
        let piix = self.layout.piix;
        let mut list = String::new();
        for dev in order {
            let path = match *dev {
                BootDevice::Floppy(n) => format!("/pci@i0cf8/isa@{piix:x}/fdc@03f0/floppy@{n}"),
                BootDevice::Disk(n) => format!("/pci@i0cf8/*@{piix:x},1/drive@0/disk@{n}"),
                BootDevice::Cdrom => format!("/pci@i0cf8/*@{piix:x},1/drive@1/disk@0"),
            };
            list += &path;
            list.push('\n');
        }
        devices.get_mut(self.fw_cfg).add_file("bootorder", list.into_bytes());
    }

    pub fn enable_boot_menu(&self, devices: &mut Devices, wait_ms: u16) {
        let f = devices.get_mut(self.fw_cfg);
        f.set(fw_cfg::key::BOOT_MENU, 1u16.to_le_bytes().to_vec());
        f.add_file("etc/boot-menu-wait", wait_ms.to_le_bytes().to_vec());
    }
}

fn describe_ram(rtc: &mut Rtc, ram: u32) {
    let r = &mut rtc.ram;
    let ext_kb = ((ram.saturating_sub(0x10_0000)) / 1024).min(0xfc00);
    r[0x15] = 0x80;
    r[0x16] = 0x02;
    r[0x17] = ext_kb as u8;
    r[0x18] = (ext_kb >> 8) as u8;
    r[0x30] = ext_kb as u8;
    r[0x31] = (ext_kb >> 8) as u8;
    let above16 = (ram.saturating_sub(0x100_0000) / 0x1_0000).min(0xffff);
    r[0x34] = above16 as u8;
    r[0x35] = (above16 >> 8) as u8;
    r[0x3d] = 0x02 | 0x03 << 4;
    r[0x38] = 0x01;
}

/// Sets the CMOS type of floppy drive `n`, and with it the number of drives.
pub(crate) fn describe_floppy(rtc: &mut Rtc, n: usize, geometry: Option<fdc::Geometry>) {
    let drive_type = geometry.map_or(fdc::DEFAULT_DRIVE_TYPE, |g| g.drive_type);
    let r = &mut rtc.ram;
    let shift = if n == 0 { 4 } else { 0 };
    r[0x10] = r[0x10] & !(0xf << shift) | drive_type << shift;
    let drives = (r[0x10] >> 4 != 0) as u8 + (r[0x10] & 0xf != 0) as u8;
    r[0x14] = r[0x14] & 0x3e | (drives - 1) << 6 | 1;
}

/// Sets the BIOS geometry translation of the primary channel's disk in `slot`.
pub(crate) fn describe_disk(rtc: &mut Rtc, slot: usize, mbr: &[u8; 512], len: u64) {
    let shift = 2 * slot;
    rtc.ram[0x39] = rtc.ram[0x39] & !(3 << shift) | disk_translation(mbr, len) << shift;
}

pub(crate) const TRANSLATION_NONE: u8 = 0;
pub(crate) const TRANSLATION_LBA: u8 = 1;

// After QEMU's hd_geometry_guess (hw/block/hd-geometry.c, Fabrice Bellard, Markus
// Armbruster), minus its 16383-cylinder cap: 16-head tables on 8 GB disks stay untranslated.
fn disk_translation(mbr: &[u8; 512], len: u64) -> u8 {
    let sectors = len / 512;
    if mbr[510..] == [0x55, 0xaa] {
        for p in mbr[446..510].chunks(16) {
            let (end_head, end_sector) = (p[5] as u64, (p[6] & 63) as u64);
            let size = u32::from_le_bytes(p[12..16].try_into().unwrap());
            if size == 0 || end_head == 0 || end_sector == 0 {
                continue;
            }
            if sectors >= (end_head + 1) * end_sector {
                return if end_head >= 16 { TRANSLATION_LBA } else { TRANSLATION_NONE };
            }
        }
    }
    if sectors > 1024 * 16 * 63 { TRANSLATION_LBA } else { TRANSLATION_NONE }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mbr_ending_on_head(end_head: u8) -> [u8; 512] {
        let mut mbr = [0u8; 512];
        mbr[446 + 4] = 0x07;
        mbr[446 + 5] = end_head;
        mbr[446 + 6] = 0xff;
        mbr[446 + 7] = 0xff;
        mbr[446 + 12..446 + 16].copy_from_slice(&1_000_000u32.to_le_bytes());
        mbr[510] = 0x55;
        mbr[511] = 0xaa;
        mbr
    }

    #[test]
    fn disk_translation_follows_the_partition_table_or_the_disk_size() {
        const GIB4: u64 = 4 << 30;
        assert_eq!(disk_translation(&[0; 512], GIB4), TRANSLATION_LBA, "a blank disk past 504 MB");
        assert_eq!(disk_translation(&[0; 512], 100 << 20), TRANSLATION_NONE, "a blank disk within 1024 cylinders");
        assert_eq!(disk_translation(&mbr_ending_on_head(15), GIB4), TRANSLATION_NONE, "partitioned with 16 heads");
        assert_eq!(disk_translation(&mbr_ending_on_head(254), GIB4), TRANSLATION_LBA, "partitioned with 255 heads");
        assert_eq!(disk_translation(&mbr_ending_on_head(15), 8 << 30), TRANSLATION_NONE, "16 heads past 16383 cylinders");
    }
}
