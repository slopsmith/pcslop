//! The Xbox's GPU on its board. It has no memory of its own: BAR1 shows the
//! machine's RAM.
//!
//! The configuration space follows xemu's hw/xbox/nv2a/nv2a.c (espes, Jannik
//! Vogel and Matt Borgerson).

use std::io::Write;

use crate::core::Core;
use crate::display::Display;
use crate::pci::{BarKind, ConfigSpace, INTERRUPT_PIN};

/// The NV2A of the board with `core` and its configuration space. `trace` gets
/// its register accesses and commands. With `metal`, 3D is drawn through Metal
/// if the Mac supports it, and on the CPU otherwise.
///
/// The device belongs in `Parts::display`, on bus 1.
pub(crate) fn nv2a(core: &mut Core, trace: Option<Box<dyn Write + Send>>, metal: bool) -> (ConfigSpace, impl FnOnce(usize) -> Display + use<>) {
    let mut cfg = ConfigSpace::new(geforce::PCI_VENDOR, geforce::NV2A_PCI_DEVICE, geforce::PCI_CLASS, geforce::NV2A_PCI_REVISION, 0);
    cfg.data[INTERRUPT_PIN] = 1;
    cfg.add_bar(0, BarKind::Mem, geforce::MMIO_SIZE);
    cfg.add_bar(1, BarKind::MemPrefetch, geforce::NV2A_VRAM_BAR);
    let ram = &mut core.mem.ram;
    // SAFETY: the board drops its devices before its RAM, which never moves.
    let mut card = unsafe { geforce::Card::nv2a(ram.as_mut_ptr(), ram.len()) };
    card.set_config(cfg.data);
    if let Some(t) = trace {
        card.set_trace(t);
    }
    if metal && !card.use_metal() {
        eprintln!("nv2a: Metal is not available; the 3D engine draws on the CPU");
    }
    (cfg, |function| Display::with_geforce(card, function))
}

#[cfg(test)]
mod tests {
    use x86::bus::Bus;

    use super::*;
    use crate::pci::Bdf;
    use crate::{Board, BoardModel, Config, Gpu, IdeModel, battery};

    const REGS: u32 = 0xfd00_0000;
    const ALIAS: u32 = 0xf000_0000;
    const MIB: u32 = 1 << 20;

    fn config(b: &mut Board, reg: u32, v: u32) {
        b.io_write(0xcf8, 4, 0x8001_0000 | reg);
        b.io_write(0xcfc, 4, v);
    }

    /// An NV2A behind the AGP bridge of a PC.
    fn board_with(metal: bool) -> Board {
        let mut b = Board::new(Config {
            memory: vec![64],
            bios: vec![0; 0x2_0000],
            boot_rom: None,
            vgabios: None,
            cpus: 1,
            apic: true,
            board: BoardModel::VirtualI440bx,
            cpu: x86::cpuid::Model::PentiumIII,
            ide: IdeModel::Piix3,
            gpu: Gpu::StdVga,
            power: battery::Power::default(),
            hpet: false,
            smc_osk: None,
            usb_keyboard: false,
            cdrom_drive: true,
        })
        .unwrap();
        let (cfg, make) = nv2a(&mut b.core, None, metal);
        let display = b.devices.add_pci(&mut b.core, Bdf::new(1, 0, 0), cfg, make);
        b.parts.display = display;
        b.remap();
        decode(&mut b);
        b
    }

    fn decode(b: &mut Board) {
        b.io_write(0xcf8, 4, 0x8000_0818);
        b.io_write(0xcfc, 4, 0x0001_0100);
        config(b, 0x10, REGS);
        config(b, 0x14, ALIAS);
        config(b, 0x04, 0x0006);
    }

    fn board() -> Board {
        board_with(false)
    }

    /// A 32 x 2 screen of 32 bits per pixel at 3 MiB, with 128 bytes per line.
    fn small_screen(b: &mut Board) {
        let crtc = |b: &mut Board, i: u32, v: u32| {
            b.write8(REGS + 0x60_13d4, i as u8);
            b.write8(REGS + 0x60_13d5, v as u8);
        };
        for (i, v) in [(0x11, 0), (1, 3), (0x12, 1), (0x13, 16), (0x28, 0x83)] {
            crtc(b, i, v);
        }
        b.write32(REGS + 0x68_0600, 0x0010_0100);
        b.write32(REGS + 0x60_0800, 3 * MIB);
        b.write8(REGS + 0x60_13c0, 0x20);
        b.write8(REGS + 0x0c_03c4, 1);
        b.write8(REGS + 0x0c_03c5, 0);
    }

    #[test]
    fn the_nv2a_answers_with_its_ids_and_the_size_of_the_memory() {
        let mut b = board();
        b.io_write(0xcf8, 4, 0x8001_0000);
        assert_eq!(b.io_read(0xcfc, 4), 0x02a0_10de);
        assert_eq!(b.read32(REGS) >> 16, 0x02a0);
        assert_eq!(b.read32(REGS + 0x10_020c), 64 * MIB);
    }

    #[test]
    fn the_second_bar_is_the_machines_memory_and_can_be_mapped() {
        let mut b = board();
        b.write32(ALIAS + 2 * MIB, 0xcafe_f00d);
        assert_eq!(b.read32(2 * MIB), 0xcafe_f00d);
        assert_eq!(b.aperture_page(ALIAS + 2 * MIB + 0x123), Some(2 * MIB));
        assert_eq!(b.aperture_page(ALIAS + 64 * MIB), None, "there is no memory");
        assert_eq!(b.framebuffer(), None);
        let epoch = b.aperture_epoch();
        config(&mut b, 0x14, 0xe000_0000);
        assert_ne!(b.aperture_epoch(), epoch);
        assert_eq!((b.aperture_page(ALIAS), b.aperture_page(0xe020_0000)), (None, Some(2 * MIB)));
        config(&mut b, 0x04, 0);
        assert_eq!(b.aperture_page(0xe020_0000), None);
    }

    #[test]
    fn a_reset_takes_the_memory_out_of_the_second_bar() {
        let mut b = board();
        b.reset();
        assert_eq!(b.aperture_page(ALIAS), None);
        decode(&mut b);
        assert_eq!(b.aperture_page(ALIAS), Some(0));
    }

    #[test]
    fn code_written_through_the_second_bar_is_noticed() {
        let mut b = board();
        b.watch_code_page(2 * MIB);
        b.write8(ALIAS + 2 * MIB + 5, 0x90);
        assert_eq!(b.take_written_code_pages(), [(2 * MIB) >> 12]);
    }

    #[test]
    fn code_that_the_gpu_overwrites_is_noticed() {
        let mut b = board();
        b.watch_code_page(64 * MIB - 0x1000);
        b.write32(REGS + 0x70_0000, 0x1234_5678);
        b.tick();
        assert_eq!(b.read32(64 * MIB - 16), 0x1234_5678);
        assert!(b.take_written_code_pages().contains(&((64 * MIB - 1) >> 12)));
    }

    #[test]
    fn the_picture_follows_what_the_cpu_writes_to_memory() {
        let mut b = board();
        small_screen(&mut b);
        let mut picture = Vec::new();
        assert_eq!(b.render_live(&mut picture), Some((32, 2)));
        assert_eq!(b.render_live(&mut picture), None, "nothing changed");
        b.ram_mut()[3 * MIB as usize..][..4].copy_from_slice(&[0x56, 0x34, 0x12, 0]);
        assert_eq!(b.render_live(&mut picture), Some((32, 2)));
        assert_eq!(picture[0], 0x12_3456);
        assert_eq!(b.render_live(&mut picture), None);
    }

    #[test]
    fn the_vertical_blank_raises_the_interrupt_line() {
        let mut b = board();
        b.write32(REGS + 0x60_0140, 1);
        b.write32(REGS + 0x140, 1);
        std::thread::sleep(std::time::Duration::from_millis(40));
        b.tick();
        assert!(b.describe_pci_interrupts().contains("01:00"), "{}", b.describe_pci_interrupts());
        b.write32(REGS + 0x60_0100, 1);
        b.tick();
        assert!(!b.describe_pci_interrupts().contains("01:00"), "{}", b.describe_pci_interrupts());
    }

    #[test]
    fn a_saved_machine_keeps_its_memory_only_once() {
        assert_eq!(board().vram_mut(), None);
    }
}
