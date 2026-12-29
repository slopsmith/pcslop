use snapshot::{Reader, Writer};
use x86::bus::Bus;

use crate::interrupts::{IRQ0_PIN, PIRQ_PIN};
use crate::*;

fn board() -> Board {
    Board::new(Config {
        memory: vec![1],
        bios: vec![0; 0x2_0000],
        boot_rom: None,
        vgabios: None,
        cpus: 1,
        apic: true,
        board: BoardModel::VirtualI440fx,
        cpu: x86::cpuid::Model::Pentium4,
        ide: IdeModel::Piix3,
        gpu: Gpu::StdVga,
        power: battery::Power::default(),
        hpet: false,
        smc_osk: None,
        usb_keyboard: false,
        cdrom_drive: true,
    }).unwrap()
}

#[test]
fn a_disk_attached_as_the_primary_slave_answers_identify() {
    let path = std::env::temp_dir().join(format!("pcslop-hdb-{}.img", std::process::id()));
    std::fs::write(&path, vec![0u8; 1 << 20]).unwrap();
    let mut b = board();
    b.attach_disk_at(path.to_str().unwrap(), 1).unwrap();
    b.io_write(0x1f6, 1, 0xb0);
    b.io_write(0x1f7, 1, 0xec);
    let status = b.io_read(0x1f7, 1);
    std::fs::remove_file(&path).unwrap();
    assert_eq!(status & 0x09, 0x08, "the slave must hand over IDENTIFY data, or the guest never sees the second disk: status {status:#x}");
}

#[test]
fn a_drives_data_can_be_taken_ahead_up_to_the_end_of_the_block() {
    let path = std::env::temp_dir().join(format!("pcslop-ahead-{}.img", std::process::id()));
    std::fs::write(&path, vec![0u8; 1 << 20]).unwrap();
    let mut b = board();
    b.attach_disk_at(path.to_str().unwrap(), 0).unwrap();
    let mut identify = |ahead: bool| {
        let mut data = vec![0u8; 512];
        b.io_write(0x1f6, 1, 0xa0);
        b.io_write(0x1f7, 1, 0xec);
        let mut at = 0;
        if ahead {
            assert_eq!(b.port_data(0x1f0, 2, &mut data), 510, "the last word ends the block, so the drive has to see it");
            at = 300;
            data[at..].fill(0);
            b.port_data_taken(0x1f0, 2, at);
        }
        for w in data[at..].chunks_mut(2) {
            w.copy_from_slice(&(b.io_read(0x1f0, 2) as u16).to_le_bytes());
        }
        assert_eq!(b.io_read(0x1f7, 1) & 0x08, 0, "the drive offers data past the end");
        assert_eq!(b.port_data(0x1f0, 2, &mut [0; 512]), 0);
        data
    };
    let (plain, ahead) = (identify(false), identify(true));
    std::fs::remove_file(&path).unwrap();
    assert!(plain.iter().any(|&b| b != 0) && plain == ahead, "a part of the data was skipped or came twice");
}

#[test]
fn a_timer_that_runs_out_during_a_delay_loop_interrupts_at_its_end() {
    let mut b = board();
    b.io_write(0x43, 1, 0x30);
    b.io_write(0x40, 1, 8);
    b.io_write(0x40, 1, 0);
    let mut cpu = x86::cpu::Cpu::new();
    cpu.segs[x86::cpu::CS].base = 0;
    cpu.eip = 0x5000;
    cpu.regs[x86::cpu::ECX] = 0x1000;
    b.write16(0x5000, 0xfee2);
    assert_eq!(b.pic().registers()[0].0 & 1, 0);
    x86::interp::step(&mut cpu, &mut b);
    assert_eq!((cpu.eip, b.pic().registers()[0].0 & 1), (0x5002, 1));
}

#[test]
fn the_cmos_tells_seabios_each_disks_translation() {
    let dir = std::env::temp_dir();
    let (a, b_) = (dir.join(format!("pcslop-tr0-{}.img", std::process::id())), dir.join(format!("pcslop-tr1-{}.img", std::process::id())));
    let mut big = vec![0u8; 512];
    big.resize(1 << 20, 0);
    std::fs::write(&a, &big).unwrap();
    std::fs::File::create(&b_).unwrap().set_len(4 << 30).unwrap();
    let mut b = board();
    b.attach_disk_at(a.to_str().unwrap(), 0).unwrap();
    b.attach_disk_at(b_.to_str().unwrap(), 1).unwrap();
    std::fs::remove_file(&a).unwrap();
    std::fs::remove_file(&b_).unwrap();
    assert_eq!(b.devices.get(b.parts.rtc).ram[0x39], seabios::TRANSLATION_LBA << 2);
}

#[test]
fn the_pm_timer_reads_the_formula_translated_code_uses_at_3_58_mhz() {
    let mut b = board();
    assert_eq!(b.pm_timer(), None);
    enable_pm_io(&mut b);
    let (port, mul, add, mask) = b.pm_timer().unwrap();
    assert_eq!(port, acpi::PM_BASE + pm::reg::PM_TMR);
    let formula = || (((x86::cpu::host_ticks() as u128 * mul as u128) >> 64) as u64).wrapping_add(add) & u64::from(mask);
    let (before, read, after) = (formula(), b.io_read(port, 4) as u64, formula());
    assert!((read.wrapping_sub(before) & 0xff_ffff) <= (after.wrapping_sub(before) & 0xff_ffff));
    let t = std::time::Instant::now();
    let first = b.io_read(port, 4);
    std::thread::sleep(std::time::Duration::from_millis(20));
    let ticks = (b.io_read(port, 4).wrapping_sub(first) & 0xff_ffff) as f64;
    let hz = ticks / t.elapsed().as_secs_f64();
    assert!((3.4e6..3.7e6).contains(&hz), "XP takes the PM timer to tick at 3.579545 MHz, not {hz} Hz");
}

#[test]
fn the_pm_timer_has_flipped_bit_23_by_the_time_its_interrupt_comes() {
    const HALF: u32 = 1 << 23;
    let mut b = board();
    enable_pm_io(&mut b);
    let sts = acpi::PM_BASE + pm::reg::PM1_STS;
    b.io_write(acpi::PM_BASE + pm::reg::PM1_EN, 2, pm::pm1::TMR.into());
    b.core.clock.rebase((HALF as u128 * 1_000_000_000 / pm::PM_TIMER_HZ) as u64 - 1_000_000);
    // As if the host had paused this thread between reading its two clocks.
    b.core.clock.start_ticks += 10_000;
    b.io_write(sts, 2, pm::pm1::TMR.into());
    while !b.core.irq.sci {
        b.tick();
    }
    assert_ne!(b.core.clock.pm_timer() & HALF, 0, "XP's performance counter jumps 4.7 s ahead");
}

#[test]
fn a_battery_change_raises_the_sci_through_gpe0_and_shows_in_the_window() {
    let mut b = board();
    enable_pm_io(&mut b);
    let gpe0_en = acpi::PM_BASE + pm::reg::GPE0_EN;
    b.io_write(gpe0_en, 1, 1 << pm::GPE_BATTERY);
    b.set_power(battery::Power { ac_online: false, battery: Some(battery::Battery::fake(42, false)) });
    assert!(b.core.irq.sci);
    let window = |r| battery::BASE + r;
    assert_eq!(b.io_read(window(battery::reg::STATUS), 4), battery::status::BATTERY_PRESENT);
    assert_eq!(b.io_read(window(battery::reg::EVENTS), 4), battery::event::AC | battery::event::BATTERY_STATUS | battery::event::BATTERY_INFO);
}

#[test]
fn timer_through_io_apic_is_not_held_back_by_an_unreachable_pic() {
    let mut b = board();
    for (port, v) in [(0x20, 0x11), (0x21, 0x08), (0x21, 0x04), (0x21, 0x01), (0x21, 0x00)] {
        b.io_write(port, 1, v);
    }
    b.write32(apic::DEFAULT_BASE + apic::reg::SVR, 0x1ff);
    b.write32(ioapic::BASE, 0x10 + 2 * IRQ0_PIN as u32);
    b.write32(ioapic::BASE + 0x10, 0x30);
    b.core.irq.pulse_irq(0);
    assert!(b.core.irq.irq0_waiting());
    assert!(b.intr());
    assert_eq!(b.inta(), 0x30);
    assert!(b.pic().requested(0), "the 8259 latched IRQ 0 but LINT0 is masked");
    assert!(!b.core.irq.irq0_waiting());
}

#[test]
fn pic_reaches_the_cpu_through_lint0_as_extint() {
    let mut b = board();
    for (port, v) in [(0x20, 0x11), (0x21, 0x08), (0x21, 0x04), (0x21, 0x01), (0x21, 0x00)] {
        b.io_write(port, 1, v);
    }
    b.core.irq.pulse_irq(1);
    assert!(!b.intr());
    b.write32(apic::DEFAULT_BASE + apic::reg::SVR, 0x1ff);
    b.write32(apic::DEFAULT_BASE + apic::reg::LVT_LINT0, 0x8700);
    assert!(b.intr());
    assert_eq!(b.inta(), 0x09);
}

/// Has the PM function decode its I/O space, as SeaBIOS does.
fn enable_pm_io(b: &mut Board) {
    const PM: u32 = 1 << 11 | 3 << 8;
    b.io_write(0xcf8, 4, 0x8000_0000 | PM | pm::PMBA as u32);
    b.io_write(0xcfc, 4, acpi::PM_BASE as u32 | 1);
    b.io_write(0xcf8, 4, 0x8000_0000 | PM | pm::PMREGMISC as u32);
    b.io_write(0xcfc, 1, 1);
}

fn pci_write(b: &mut Board, dev: u32, off: u32, v: u32) {
    b.io_write(0xcf8, 4, 0x8000_0000 | dev << 11 | off);
    b.io_write(0xcfc, 4, v);
}

#[test]
fn ich2_ac97_model_reports_the_ich2_id() {
    let mut b = board();
    b.add_ac97(Some(Ac97Model::Ich2), Box::new(ac97::NullOut)).unwrap();
    b.io_write(0xcf8, 4, 0x8000_0000 | 4 << 11);
    assert_eq!(b.io_read(0xcfc, 4), 0x2445_8086);
}

/// AC'97 playing a two-frame buffer that interrupts on PIRQD (IRQ 11);
/// it finishes on the first tick after a millisecond.
fn ac97_playing_short_buffer() -> Board {
    let mut b = board();
    b.add_ac97(Some(Ac97Model::Ich), Box::new(ac97::NullOut)).unwrap();
    pci_write(&mut b, 4, 0x10, 0xc000);
    pci_write(&mut b, 4, 0x14, 0xc100);
    pci_write(&mut b, 4, 0x04, 5);
    b.io_write(0xcf8, 4, 0x8000_0000 | 1 << 11 | pci::PIRQRC as u32);
    b.io_write(0xcfc + 3, 1, 11);
    b.write32(0x1000, 0x2000);
    b.write32(0x1004, ac97::BD_IOC | 4);
    b.io_write(0xc000 + ac97::codec::reg::MASTER_VOLUME as u16, 2, 0);
    b.io_write(0xc100 + ac97::PCM_OUT + ac97::bm::BDBAR, 4, 0x1000);
    b.io_write(0xc100 + ac97::PCM_OUT + ac97::bm::CR, 1, (ac97::cr::RPBM | ac97::cr::IOCE) as u32);
    b.tick();
    std::thread::sleep(std::time::Duration::from_millis(1));
    b
}

#[test]
fn ac97_interrupt_reaches_the_8259_through_its_pirq() {
    let mut b = ac97_playing_short_buffer();
    let slave_irr = |b: &Board| b.pic().registers()[1].0;
    assert_eq!(slave_irr(&b), 0);
    b.tick();
    assert_eq!(slave_irr(&b), 1 << (11 - 8));
}

#[test]
fn ac97_interrupt_reaches_the_io_apic_on_pirqd() {
    let mut b = ac97_playing_short_buffer();
    b.write32(apic::DEFAULT_BASE + apic::reg::SVR, 0x1ff);
    b.write32(ioapic::BASE, 0x10 + 2 * (PIRQ_PIN as u32 + 3));
    b.write32(ioapic::BASE + 0x10, 0x8000 | 0x45);
    b.tick();
    assert_eq!(b.inta(), 0x45);
}

#[test]
fn the_sound_card_thread_raises_the_interrupt_and_wakes_the_cpu_without_ticks() {
    let mut b = ac97_playing_short_buffer();
    let (tx, rx) = std::sync::mpsc::channel();
    let tx = std::sync::Mutex::new(tx);
    b.start_audio_thread(Box::new(move || {
        let _ = tx.lock().unwrap().send(());
    }));
    rx.recv_timeout(std::time::Duration::from_secs(5)).expect("no wakeup");
    let slave_irr = |b: &Board| b.pic().registers()[1].0;
    assert_eq!(slave_irr(&b), 0, "the PIC hears of it on the next tick");
    b.tick();
    assert_eq!(slave_irr(&b), 1 << (11 - 8));
}

#[test]
fn a_snapshot_taken_while_the_sound_card_thread_runs_restores() {
    let mut b = ac97_playing_short_buffer();
    b.start_audio_thread(Box::new(|| {}));
    std::thread::sleep(std::time::Duration::from_millis(5));
    let mut w = snapshot::Writer::new();
    b.save_devices(&mut w);
    let saved = w.buf;
    let mut c = ac97_playing_short_buffer();
    c.start_audio_thread(Box::new(|| {}));
    c.load_devices(&mut snapshot::Reader::new(&saved)).unwrap();
    c.tick();
    assert_eq!(c.pic().registers()[1].0, 1 << (11 - 8), "the finished buffer's interrupt comes back");
}

#[test]
fn board_has_no_sound_card_unless_one_is_added() {
    let mut b = board();
    b.io_write(0xcf8, 4, 0x8000_0000 | 4 << 11);
    assert_eq!(b.io_read(0xcfc, 4), u32::MAX);
    b.add_ac97(Some(Ac97Model::Ich), Box::new(ac97::NullOut)).unwrap();
    assert_eq!(b.io_read(0xcfc, 4), 0x2415_8086);
}

#[test]
fn a_sound_blaster_live_has_its_ports_a_game_port_and_an_interrupt() {
    let mut b = board();
    b.attach_live(1, Box::new(sound::NullOut)).unwrap();
    assert!(b.attach_nic(1, nic::Model::Rtl8139, [2; 6], Box::new(net::Unplugged)).is_err(), "the slot is taken");
    let at = b.core.pci.functions().iter().find(|f| f.cfg.read(0, 4) == 0x0002_1102).unwrap().at;
    let config = |func: u32, off: u32| 0x8000_0000 | (at.dev as u32) << 11 | func << 8 | off;
    for (func, port, id) in [(0, 0xc000, 0x0002_1102), (1, 0xc100, 0x7002_1102)] {
        b.io_write(0xcf8, 4, config(func, 0));
        assert_eq!(b.io_read(0xcfc, 4), id);
        b.io_write(0xcf8, 4, config(func, 0x10));
        b.io_write(0xcfc, 4, port);
        b.io_write(0xcf8, 4, config(func, 4));
        b.io_write(0xcfc, 2, 5);
    }
    assert_eq!(b.io_read(0xc101, 1), 0xff, "no joystick");
    let quiet = b.describe_pci_interrupts();
    b.io_write(0xc00c, 4, 0x0010_0000);
    assert_ne!(b.describe_pci_interrupts(), quiet);
}

const HDA_BAR: u32 = 0xfebf_0000;

/// A board whose HD Audio controller is playing a two-frame buffer
/// marked for an interrupt, with PIRQD routed to IRQ 11. It finishes on
/// the first tick after a millisecond.
fn hda_playing_short_buffer() -> Board {
    let mut b = board();
    b.add_hda(Box::new(sound::NullOut)).unwrap();
    pci_write(&mut b, 4, 0x10, HDA_BAR);
    pci_write(&mut b, 4, 0x04, 6);
    b.io_write(0xcf8, 4, 0x8000_0000 | 1 << 11 | pci::PIRQRC as u32);
    b.io_write(0xcfc + 3, 1, 11);
    let sd4 = HDA_BAR + hda::reg::SD0 + 4 * hda::reg::SD_LEN;
    b.write32(HDA_BAR + hda::reg::GCTL, hda::GCTL_CRST);
    b.write32(HDA_BAR + hda::reg::INTCTL, hda::INT_GIE | 1 << 4);
    b.write32(HDA_BAR + hda::reg::ICOI, 0x02 << 20 | hda::codec::verb::SET_CONVERTER_STREAM << 8 | 1 << 4);
    b.write32(HDA_BAR + hda::reg::ICIS, hda::ICIS_ICB as u32);
    b.write32(0x1000, 0x2000);
    b.write32(0x1008, 8);
    b.write32(0x100c, hda::BD_IOC);
    b.write32(sd4 + hda::sd::BDPL, 0x1000);
    b.write32(sd4 + hda::sd::CBL, 8);
    b.write32(sd4 + hda::sd::FIFOS, 0x0011 << 16);
    b.write32(sd4 + hda::sd::CTL, 1 << hda::ctl::STRM_SHIFT | hda::ctl::IOCE | hda::ctl::RUN);
    b.tick();
    std::thread::sleep(std::time::Duration::from_millis(1));
    b
}

#[test]
fn hda_sits_in_the_sound_slot_as_an_audio_device_with_a_memory_bar() {
    let mut b = board();
    b.add_hda(Box::new(sound::NullOut)).unwrap();
    assert_eq!(pci_read(&mut b, 4, 0), 0x27d8_8086);
    assert_eq!(pci_read(&mut b, 4, 0x08) >> 8, 0x04_03_00);
    pci_write(&mut b, 4, 0x10, u32::MAX);
    assert_eq!(pci_read(&mut b, 4, 0x10), !(hda::MMIO_LEN - 1));
}

#[test]
fn hda_registers_answer_through_the_memory_bar() {
    let mut b = hda_playing_short_buffer();
    assert_eq!(b.read32(HDA_BAR + hda::reg::GCAP) & 0xffff, 0x4401);
    assert_eq!(b.read32(HDA_BAR + hda::reg::IRII), 0, "the converter verb answered");
}

#[test]
fn hda_interrupt_reaches_the_8259_through_its_pirq() {
    let mut b = hda_playing_short_buffer();
    let slave_irr = |b: &Board| b.pic().registers()[1].0;
    assert_eq!(slave_irr(&b), 0);
    b.tick();
    assert_eq!(slave_irr(&b), 1 << (11 - 8));
}

#[test]
fn an_hda_snapshot_restores_the_finished_buffer() {
    let mut b = hda_playing_short_buffer();
    b.tick();
    let mut w = snapshot::Writer::new();
    b.save_devices(&mut w);
    let saved = w.buf;
    let mut c = hda_playing_short_buffer();
    c.load_devices(&mut snapshot::Reader::new(&saved)).unwrap();
    c.tick();
    assert_eq!(c.pic().registers()[1].0, 1 << (11 - 8));
}

#[test]
fn an_ac97_snapshot_does_not_load_into_an_hda_board() {
    let mut b = ac97_playing_short_buffer();
    let mut w = snapshot::Writer::new();
    b.save_devices(&mut w);
    let saved = w.buf;
    let mut c = hda_playing_short_buffer();
    assert!(c.load_devices(&mut snapshot::Reader::new(&saved)).is_err());
}

struct Silent;

impl net::Backend for Silent {
    fn send(&mut self, _frame: &[u8]) {}
    fn recv(&mut self) -> Option<Vec<u8>> {
        None
    }
}

fn pci_write_sized(b: &mut Board, dev: u32, reg: u32, size: u8, v: u32) {
    b.io_write(0xcf8, 4, 0x8000_0000 | dev << 11 | (reg & !3));
    b.io_write(0xcfc + (reg & 3) as u16, size, v);
}

fn pci_read(b: &mut Board, dev: u32, reg: u32) -> u32 {
    b.io_write(0xcf8, 4, 0x8000_0000 | dev << 11 | reg);
    b.io_read(0xcfc, 4)
}

/// A board with the card's BARs at I/O 0xc100 and 0xfebf1000, as SeaBIOS
/// would place them, and PIRQC routed to IRQ 11.
fn board_with_nic() -> Board {
    let mut b = board();
    b.attach_nic(0, nic::Model::Rtl8139, net::DEFAULT_MAC, Box::new(Silent)).unwrap();
    pci_write_sized(&mut b, 3, 0x10, 4, 0xc100);
    pci_write_sized(&mut b, 3, 0x14, 4, 0xfebf_1000);
    pci_write_sized(&mut b, 3, 0x04, 2, 0x07);
    pci_write_sized(&mut b, 1, pci::PIRQRC as u32 + 2, 1, 11);
    b
}

#[test]
fn nic_is_absent_unless_attached() {
    let mut b = board();
    assert_eq!(pci_read(&mut b, 3, 0), 0xffff_ffff);
}

#[test]
fn nic_sits_at_slot_3_with_an_io_and_a_memory_bar() {
    let mut b = board();
    b.attach_nic(0, nic::Model::Rtl8139, net::DEFAULT_MAC, Box::new(Silent)).unwrap();
    assert_eq!(pci_read(&mut b, 3, 0), 0x8139_10ec);
    assert_eq!(pci_read(&mut b, 3, 0x08), 0x0200_0020);
    assert_eq!(pci_read(&mut b, 3, 0x3c) >> 8 & 0xff, 1, "INTA#");
    pci_write_sized(&mut b, 3, 0x10, 4, 0xffff_ffff);
    pci_write_sized(&mut b, 3, 0x14, 4, 0xffff_ffff);
    assert_eq!(pci_read(&mut b, 3, 0x10), 0xffff_ff01);
    assert_eq!(pci_read(&mut b, 3, 0x14), 0xffff_ff00);
}

#[test]
fn added_serial_ports_answer_at_com2_and_com3_only() {
    let mut b = board();
    b.add_serial_port(Box::new(std::io::sink())).unwrap();
    b.add_serial_port(Box::new(std::io::sink())).unwrap();
    for (base, present) in [(0x3f8, true), (0x2f8, true), (0x3e8, true), (0x2e8, false)] {
        b.io_write(base + 7, 1, 0x5a);
        assert_eq!(b.io_read(base + 7, 1) == 0x5a, present, "scratch register at {base:#x}");
    }
    b.add_serial_port(Box::new(std::io::sink())).unwrap();
    assert!(b.add_serial_port(Box::new(std::io::sink())).is_err());
}

#[test]
fn com3_input_raises_irq_4() {
    let mut b = board();
    b.add_serial_port(Box::new(std::io::sink())).unwrap();
    b.add_serial_port(Box::new(std::io::sink())).unwrap();
    b.io_write(0x3e8 + 1, 1, 0x01);
    b.io_write(0x3e8 + 4, 1, 0x08);
    b.serial_input(2, b"x");
    assert!(b.pic().registers()[0].0 & 1 << 4 != 0);
    assert_eq!(b.io_read(0x3e8, 1), u32::from(b'x'));
}

#[test]
fn each_pci_slot_has_its_own_address_and_holds_one_card() {
    let mut b = board();
    for slot in [0, 2] {
        b.attach_nic(slot, nic::Model::Rtl8139, net::DEFAULT_MAC, Box::new(Silent)).unwrap();
    }
    for (dev, id) in [(3, 0x8139_10ec), (4, 0xffff_ffff), (5, 0xffff_ffff), (6, 0x8139_10ec)] {
        assert_eq!(pci_read(&mut b, dev, 0), id, "device {dev}");
    }
    for slot in [2, 8] {
        assert!(b.attach_nic(slot, nic::Model::Rtl8139, net::DEFAULT_MAC, Box::new(Silent)).is_err());
    }
}

#[test]
fn each_nic_answers_at_its_own_bar() {
    let mut b = board_with_nic();
    b.attach_nic(1, nic::Model::Rtl8139, [2, 0, 0, 0, 0, 9], Box::new(Silent)).unwrap();
    pci_write_sized(&mut b, 5, 0x10, 4, 0xc200);
    pci_write_sized(&mut b, 5, 0x04, 2, 0x07);
    assert_eq!(b.io_read(0xc100, 1), 0x52);
    assert_eq!(b.io_read(0xc200, 1), 0x02);
}

#[test]
fn nic_registers_answer_through_both_bars() {
    let mut b = board_with_nic();
    assert_eq!(b.io_read(0xc100, 4), u32::from_le_bytes([0x52, 0x54, 0x00, 0x12]));
    assert_eq!(b.read16(0xfebf_1004), 0x5634);
    b.write32(0xfebf_1030, 0x0012_3400);
    assert_eq!(b.io_read(0xc130, 4), 0x0012_3400, "a 32-bit MMIO write reaches RxBuf whole");
}

#[test]
fn nic_interrupt_reaches_irq_11_through_pirqc() {
    let mut b = board_with_nic();
    for (port, v) in [
        (0x20, 0x11),
        (0x21, 0x08),
        (0x21, 0x04),
        (0x21, 0x01),
        (0x21, 0x00),
        (0xa0, 0x11),
        (0xa1, 0x70),
        (0xa1, 0x02),
        (0xa1, 0x01),
        (0xa1, 0x00),
    ] {
        b.io_write(port, 1, v);
    }
    b.io_write(0x4d1, 1, 0x08);
    b.write32(apic::DEFAULT_BASE + apic::reg::SVR, 0x1ff);
    b.write32(apic::DEFAULT_BASE + apic::reg::LVT_LINT0, 0x8700);
    b.io_write(0xc137, 1, 0x0c);
    b.io_write(0xc13c, 2, 0x0004);
    b.io_write(0xc120, 4, 0x2000);
    b.io_write(0xc110, 4, 60);
    let irr11 = |b: &Board| b.pic().registers()[1].0 & 1 << 3 != 0;
    assert!(irr11(&b));
    assert_eq!(b.inta(), 0x73);
    b.io_write(0xc13e, 2, 0x0004);
    assert!(!irr11(&b));
}

#[test]
fn nic_interrupt_reaches_io_apic_input_18() {
    let mut b = board_with_nic();
    b.write32(apic::DEFAULT_BASE + apic::reg::SVR, 0x1ff);
    b.write32(ioapic::BASE, 0x10 + 2 * (PIRQ_PIN as u32 + 2));
    b.write32(ioapic::BASE + 0x10, 0x8000 | 0x42);
    b.io_write(0xc137, 1, 0x0c);
    b.io_write(0xc13c, 2, 0x0004);
    b.io_write(0xc120, 4, 0x2000);
    b.io_write(0xc110, 4, 60);
    assert!(b.intr());
    assert_eq!(b.inta(), 0x42);
    b.io_write(0xc13e, 2, 0x0004);
    b.write32(apic::DEFAULT_BASE + apic::reg::EOI, 0);
    assert!(!b.intr());
}

#[test]
fn level_triggered_pci_interrupt_repeats_after_eoi_while_asserted() {
    let mut b = board();
    b.write32(apic::DEFAULT_BASE + apic::reg::SVR, 0x1ff);
    b.write32(ioapic::BASE, 0x10 + 2 * 11);
    b.write32(ioapic::BASE + 0x10, 0x8000 | 0x41);
    b.set_irq(11, true);
    assert_eq!(b.inta(), 0x41);
    assert!(!b.intr());
    b.write32(apic::DEFAULT_BASE + apic::reg::EOI, 0);
    assert_eq!(b.inta(), 0x41);
    b.set_irq(11, false);
    b.write32(apic::DEFAULT_BASE + apic::reg::EOI, 0);
    assert!(!b.intr());
}

#[test]
fn reset_keeps_apic_access_counters_running() {
    let mut b = board();
    b.write32(apic::DEFAULT_BASE + apic::reg::TPR, 0x20);
    b.reset();
    b.write32(apic::DEFAULT_BASE + apic::reg::TPR, 0x20);
    assert_eq!(b.lapic().unwrap().stats.tpr_writes, 2);
}

fn bx_board() -> Board {
    Board::new(Config {
        memory: vec![64],
        bios: vec![0; 0x2_0000],
        boot_rom: None,
        vgabios: None,
        cpus: 1,
        apic: true,
        power: battery::Power::default(),
        board: BoardModel::VirtualI440bx,
        cpu: x86::cpuid::Model::Pentium4,
        ide: IdeModel::Piix3,
        gpu: Gpu::Card(crate::VideoCard { model: crate::GpuModel::Radeon9700, rom: vec![0x55, 0xaa], trace: None, metal: false }),
        hpet: false,
        smc_osk: None,
        usb_keyboard: false,
        cdrom_drive: true,
    }).unwrap()
}

#[test]
fn ich7_ide_model_reports_its_id_with_both_channels_decoding() {
    let mut b = Board::new(Config {
        memory: vec![1],
        bios: vec![0; 0x2_0000],
        boot_rom: None,
        vgabios: None,
        cpus: 1,
        apic: true,
        board: BoardModel::VirtualI440fx,
        cpu: x86::cpuid::Model::Pentium4,
        ide: IdeModel::Ich7,
        gpu: Gpu::StdVga,
        power: battery::Power::default(),
        hpet: false,
        smc_osk: None,
        usb_keyboard: false,
        cdrom_drive: true,
    }).unwrap();
    let mut read = |off: u32| {
        b.io_write(0xcf8, 4, 0x8000_0000 | 1 << 11 | 1 << 8 | off);
        b.io_read(0xcfc, 4)
    };
    assert_eq!(read(0), 0x27df_8086);
    assert_eq!(read(0x40), 0x8000_8000, "IDETIM decode enable on both channels");
    assert_eq!(read(8) >> 8, 0x01_01_80, "IDE class, legacy channels, bus master capable");
}

fn config_read(b: &mut Board, bus: u32, dev: u32, off: u32) -> u32 {
    b.io_write(0xcf8, 4, 0x8000_0000 | bus << 16 | dev << 11 | off);
    b.io_read(0xcfc, 4)
}

fn config_write(b: &mut Board, bus: u32, dev: u32, off: u32, v: u32) {
    b.io_write(0xcf8, 4, 0x8000_0000 | bus << 16 | dev << 11 | off);
    b.io_write(0xcfc, 4, v);
}

#[test]
fn the_cdrom_drive_is_there_without_a_disc_and_takes_one_later() {
    let mut b = board();
    b.io_write(0x176, 1, 0xa0);
    assert_eq!((b.io_read(0x174, 1), b.io_read(0x175, 1)), (0x14, 0xeb), "guests only look for a drive at boot");
    assert_eq!(b.cdrom(), None);
    let iso = std::env::temp_dir().join(format!("pcslop-cdrom-test-{}.iso", std::process::id()));
    std::fs::write(&iso, vec![0u8; 2048 * 16]).unwrap();
    let path = iso.to_str().unwrap();
    b.change_cdrom(Some(path)).unwrap();
    assert_eq!(b.cdrom(), Some(path));
    b.change_cdrom(None).unwrap();
    assert_eq!(b.cdrom(), None);
    assert!(b.change_cdrom(Some("/nonexistent/disc.iso")).is_err());
    std::fs::remove_file(iso).unwrap();
}

/// The sense data the CD-ROM drive has after a TEST UNIT READY.
fn cdrom_sense(b: &mut Board) -> (u8, u8) {
    b.io_write(0x376, 1, 2);
    let mut packet = |cdb: [u16; 6]| {
        b.io_write(0x176, 1, 0xa0);
        b.io_write(0x174, 1, 18);
        b.io_write(0x175, 1, 0);
        b.io_write(0x177, 1, 0xa0);
        cdb.iter().for_each(|w| b.io_write(0x170, 2, *w as u32));
    };
    packet([0; 6]);
    packet([0x03, 0, 18, 0, 0, 0]);
    let data: Vec<u8> = (0..9).flat_map(|_| (b.io_read(0x170, 2) as u16).to_le_bytes()).collect();
    (data[2], data[12])
}

#[test]
fn a_disc_from_before_the_start_or_a_reset_is_no_medium_change() {
    let mut b = board();
    let iso = std::env::temp_dir().join(format!("pcslop-cdrom-start-{}.iso", std::process::id()));
    std::fs::write(&iso, vec![0u8; 2048 * 16]).unwrap();
    let path = iso.to_str().unwrap();
    b.attach_cdrom(path).unwrap();
    assert_eq!(cdrom_sense(&mut b), (6, 0x29));
    assert_eq!(cdrom_sense(&mut b), (0, 0));
    b.change_cdrom(Some(path)).unwrap();
    assert_eq!(cdrom_sense(&mut b), (2, 0x3a));
    b.change_cdrom(Some(path)).unwrap();
    b.reset();
    assert_eq!(cdrom_sense(&mut b), (6, 0x29));
    std::fs::remove_file(iso).unwrap();
}

#[test]
fn agp_bus_answers_at_the_bridge_secondary_number() {
    let mut b = bx_board();
    assert_eq!(config_read(&mut b, 0, 0, 0), 0x7190_8086);
    assert_eq!(config_read(&mut b, 0, 1, 0), 0x7191_8086);
    assert_eq!(config_read(&mut b, 0, 7, 0), 0x7000_8086);
    assert_eq!(config_read(&mut b, 1, 0, 0), u32::MAX);
    config_write(&mut b, 0, 1, 0x18, 0x0002_0200);
    assert_eq!(config_read(&mut b, 2, 0, 0), 0x4e44_1002);
    assert_eq!(config_read(&mut b, 1, 0, 0), u32::MAX);
}

#[test]
fn firmware_leaves_agp_enabled_on_the_radeon_after_each_reset() {
    let mut b = bx_board();
    config_write(&mut b, 0, 1, 0x18, 0x0001_0100);
    let cmd = pci::RADEON_AGP as u32 + 8;
    assert_ne!(config_read(&mut b, 1, 0, cmd) & pci::agp::ENABLE, 0, "AGP must be on at power-on");
    config_write(&mut b, 1, 0, cmd, 0);
    b.reset();
    assert_ne!(config_read(&mut b, 1, 0, cmd) & pci::agp::ENABLE, 0, "a reboot must enable AGP again");
}

#[test]
fn radeon_mmio_takes_whole_dwords() {
    let mut b = bx_board();
    config_write(&mut b, 0, 1, 0x18, 0x0001_0100);
    config_write(&mut b, 1, 0, 0x10, 0xe000_0000);
    config_write(&mut b, 1, 0, 0x18, 0xfe00_0000);
    config_write(&mut b, 1, 0, 0x04, 0x0003);
    b.write32(0xfe00_0010, 0x1234_5678);
    assert_eq!(b.read32(0xfe00_0010), 0x1234_5678);
    assert_eq!(b.read32(0xfe00_0100), 0xe000_0000);
    assert_eq!(b.read16(0xfe00_0f02), 0x4e44);
    b.write32(0xe000_1000, 0xcafe_f00d);
    assert_eq!(b.read8(0xe000_1001), 0xf0);
}

#[test]
fn gart_aperture_maps_pages_through_attbase() {
    let mut b = bx_board();
    config_write(&mut b, 0, 0, 0x10, 0xe000_0000);
    config_write(&mut b, 0, 0, pci::bx::ATTBASE as u32, 0x0010_0000);
    b.write32(0x0010_0004, 0x0020_0001);
    assert_eq!(b.read32(0xe000_1010), u32::MAX);
    config_write(&mut b, 0, 0, pci::bx::NBXCFG as u32, pci::bx::APERTURE_ENABLE);
    b.write32(0x0020_0010, 0xabcd_ef01);
    assert_eq!(b.read32(0xe000_1010), 0xabcd_ef01);
    b.write16(0xe000_1012, 0x5555);
    assert_eq!(b.read32(0x0020_0010), 0x5555_ef01);
    assert_eq!(b.read32(0xe000_2000), u32::MAX);
}

#[test]
fn aperture_pages_are_cacheable_only_while_the_gtlb_is_on() {
    let mut b = bx_board();
    config_write(&mut b, 0, 0, 0x10, 0xe000_0000);
    config_write(&mut b, 0, 0, pci::bx::ATTBASE as u32, 0x0010_0000);
    config_write(&mut b, 0, 0, pci::bx::NBXCFG as u32, pci::bx::APERTURE_ENABLE);
    b.write32(0x0010_0004, 0x0020_0001);
    assert_eq!(b.aperture_page(0xe000_1234), None, "the GTLB is off, so every access reads the GATT");
    let before = b.aperture_epoch();
    config_write(&mut b, 0, 0, pci::bx::AGPCTRL as u32, pci::bx::GTLB_ENABLE);
    assert_ne!(b.aperture_epoch(), before);
    assert_eq!(b.aperture_page(0xe000_1234), Some(0x0020_0000));
    assert_eq!(b.aperture_page(0xe000_2000), None, "invalid GATT entry");
    assert_eq!(b.aperture_page(0xd000_0000), None, "outside the aperture");
    b.write32(0x0010_0008, 0x000a_0001);
    assert_eq!(b.aperture_page(0xe000_2000), None, "legacy VGA hole");
    b.write32(0x0010_0004, 0x0021_0001);
    let before = b.aperture_epoch();
    config_write(&mut b, 0, 0, pci::bx::AGPCTRL as u32, 0);
    config_write(&mut b, 0, 0, pci::bx::AGPCTRL as u32, pci::bx::GTLB_ENABLE);
    assert_ne!(b.aperture_epoch(), before, "a GTLB flush must invalidate cached translations");
    assert_eq!(b.aperture_page(0xe000_1000), Some(0x0021_0000));
}

#[test]
fn radeon_scratch_writeback_reaches_ram_through_the_aperture() {
    let mut b = bx_board();
    config_write(&mut b, 0, 0, 0x10, 0xd000_0000);
    config_write(&mut b, 0, 0, pci::bx::ATTBASE as u32, 0x0010_0000);
    config_write(&mut b, 0, 0, pci::bx::NBXCFG as u32, pci::bx::APERTURE_ENABLE);
    b.write32(0x0010_0000, 0x0030_0001);
    config_write(&mut b, 0, 1, 0x18, 0x0001_0100);
    config_write(&mut b, 1, 0, 0x18, 0xfe00_0000);
    config_write(&mut b, 1, 0, 0x04, 0x0002);
    b.write32(0xfe00_0000 + radeon::regs::MC_AGP_LOCATION, 0xf87f_f800);
    b.write32(0xfe00_0000 + radeon::regs::AGP_BASE, 0xd000_0000);
    b.write32(0xfe00_0000 + radeon::regs::SCRATCH_ADDR, 0xf800_0100);
    b.write32(0xfe00_0000 + radeon::regs::SCRATCH_UMSK, 1);
    b.write32(0xfe00_0000 + radeon::regs::SCRATCH_REG0, 0xdead_beef);
    assert_eq!(b.read32(0x0030_0100), 0, "bus mastering is off");
    config_write(&mut b, 1, 0, 0x04, 0x0006);
    b.write32(0xfe00_0000 + radeon::regs::SCRATCH_REG0, 0xdead_beef);
    assert_eq!(b.read32(0x0030_0100), 0xdead_beef);
}

fn p4b_config() -> Config {
    Config {
        memory: vec![64],
        bios: vec![0xff; 0x4_0000],
        vgabios: None,
        boot_rom: None,
        cpus: 1,
        apic: true,
        board: BoardModel::AsusP4b,
        cpu: x86::cpuid::Model::Pentium4Fsb400,
        ide: IdeModel::default(),
        gpu: Gpu::StdVga,
        power: battery::Power::default(),
        hpet: false,
        smc_osk: None,
        usb_keyboard: false,
        cdrom_drive: true,
    }
}

fn p3bf_config() -> Config {
    Config { board: BoardModel::AsusP3bF, cpu: x86::cpuid::Model::PentiumII, apic: false, ..p4b_config() }
}

fn a7v133_config() -> Config {
    Config { board: BoardModel::AsusA7V133, cpu: x86::cpuid::Model::AthlonXp, memory: vec![64, 128], ..p4b_config() }
}

fn p4p800_config() -> Config {
    Config { board: BoardModel::AsusP4P800, cpu: x86::cpuid::Model::Pentium4, memory: vec![128, 128], bios: vec![0xff; 0x8_0000], ..p4b_config() }
}

fn rx360ds_config() -> Config {
    Config { board: BoardModel::SonyPcvRx360ds, cpu: x86::cpuid::Model::PentiumIIIFsb133, memory: vec![128, 256], ..p4b_config() }
}

fn bp6_config() -> Config {
    Config { board: BoardModel::AbitBp6, cpu: x86::cpuid::Model::Celeron, cpus: 2, ..p4b_config() }
}

fn i945gtm_config() -> Config {
    Config {
        board: BoardModel::AopenI945GTmVhl,
        cpu: x86::cpuid::Model::CoreDuo,
        cpus: 2,
        memory: vec![256, 256],
        bios: vec![0xff; 0x8_0000],
        ..p4b_config()
    }
}

fn x1600() -> Gpu {
    Gpu::Card(crate::VideoCard { model: crate::GpuModel::RadeonX1600, rom: Vec::new(), trace: None, metal: false })
}

fn imac_config() -> Config {
    Config { board: BoardModel::AppleImac41, bios: vec![0xff; 0x20_0000], gpu: x1600(), ..i945gtm_config() }
}

fn function_config(b: &mut Board, func: u32, off: u32, v: u32) {
    b.io_write(0xcf8, 4, 0x8000_0000 | 0x1f << 11 | func << 8 | off & 0xfc);
    b.io_write(0xcfc, 4, v);
}

#[test]
fn a_real_board_takes_only_parts_that_fit() {
    assert!(Board::new(p4b_config()).is_ok());
    for misfit in [
        Config { hpet: true, ..p4b_config() },
        Config { ide: IdeModel::Ich7, ..p4b_config() },
        Config { smc_osk: Some([0; smc::OSK_LEN]), ..p4b_config() },
        Config { memory: vec![32], ..p4b_config() },
    ] {
        assert!(Board::new(misfit).is_err());
    }
    let mut b = Board::new(p4b_config()).unwrap();
    assert!(b.add_hda(Box::new(sound::NullOut)).is_err());
    assert!(b.add_ac97(Some(Ac97Model::Ich), Box::new(ac97::NullOut)).is_err());
    assert!(b.add_ac97(None, Box::new(ac97::NullOut)).is_ok());
    assert!(b.add_serial_port(Box::new(std::io::sink())).is_ok());
    assert!(b.add_serial_port(Box::new(std::io::sink())).is_err(), "it has two serial ports");
    assert!(!b.set_boot_order(&[BootDevice::Cdrom]));
}

#[test]
fn the_p3b_f_has_isa_era_parts_and_no_sound() {
    let gpu = Gpu::Card(crate::VideoCard { model: crate::GpuModel::Radeon9700, rom: vec![0x55, 0xaa], trace: None, metal: false });
    assert!(Board::new(Config { gpu, ..p3bf_config() }).is_ok());
    assert!(Board::new(Config { memory: vec![512], ..p3bf_config() }).is_err(), "the 440BX takes 256 MiB a module");
    let mut b = Board::new(p3bf_config()).unwrap();
    assert!(b.add_ac97(Some(Ac97Model::Ich), Box::new(ac97::NullOut)).is_err());
    for v in [0x87, 0x87, 0x20] {
        b.io_write(0x3f0, 1, v);
    }
    assert_eq!(b.io_read(0x3f1, 1), 0x52, "the W83977EF's ID");
}

#[test]
fn the_bp6_takes_two_celerons_and_has_a_second_ide_controller() {
    for misfit in [
        Config { cpus: 3, ..bp6_config() },
        Config { memory: vec![64; 4], ..bp6_config() },
        Config { memory: vec![512], ..bp6_config() },
    ] {
        assert!(Board::new(misfit).is_err());
    }
    let mut b = Board::new(bp6_config()).unwrap();
    for func in 0..2 {
        assert_eq!(config_read(&mut b, 0, 0x13, func << 8), 0x0004_1103);
    }
    config_write(&mut b, 0, 0x13, 0x10, 0xd000);
    config_write(&mut b, 0, 0x13, 0x04, 1);
    assert_eq!(b.io_read(0xd007, 1), 0x7f, "a channel without drives is not busy");
    assert!(!b.reset_requested());
    b.io_write(0xd90, 1, 0);
    assert!(b.reset_requested());
}

#[test]
fn flash_commands_below_1_mib_reach_the_chip() {
    let mut b = Board::new(bp6_config()).unwrap();
    assert_eq!(b.read8(0xfffc_0000), 0xff);
    for (addr, v) in [(0xe_5555, 0xaa), (0xe_2aaa, 0x55), (0xe_5555, 0x90)] {
        b.write8(addr, v);
    }
    assert_eq!(b.read8(0xfffc_0000), 0xda, "Winbond's maker ID");
}

#[test]
fn the_a7v133_leaves_the_local_apic_off_across_resets() {
    let gpu = Gpu::Card(crate::VideoCard { model: crate::GpuModel::Radeon9700, rom: vec![0x55, 0xaa], trace: None, metal: false });
    assert!(Board::new(Config { gpu, ..a7v133_config() }).is_ok());
    let mut b = Board::new(a7v133_config()).unwrap();
    assert!(!b.apic_present());
    b.wrmsr(apic::msr::APIC_BASE, 0xfee0_0800);
    assert!(b.apic_present());
    b.reset();
    assert!(!b.apic_present());
}

/// Reads or writes a register of the A7V133's south bridge.
fn via_config(b: &mut Board, func: u32, off: u32) -> u16 {
    b.io_write(0xcf8, 4, 0x8000_0000 | 4 << 11 | func << 8 | off & 0xfc);
    0xcfc + (off & 3) as u16
}

fn via_sound(b: &mut Board) {
    for (off, size, v) in [(0x10, 4, 0xd800), (0x04, 1, 1), (0x41, 1, 0xcc)] {
        let port = via_config(b, 5, off);
        b.io_write(port, size, v);
    }
}

#[test]
fn the_a7v133s_sound_can_be_switched_off_in_the_south_bridge() {
    let mut b = Board::new(a7v133_config()).unwrap();
    let id = |b: &mut Board| {
        let port = via_config(b, 5, 0);
        b.io_read(port, 4)
    };
    assert_eq!(id(&mut b), 0x3058_1106);
    let port = via_config(&mut b, 0, 0x85);
    b.io_write(port, 1, 0x04);
    assert_eq!(id(&mut b), u32::MAX);
    b.reset();
    assert_eq!(id(&mut b), 0x3058_1106);
}

#[test]
fn the_a7v133s_codec_shows_up_once_the_link_runs() {
    let mut b = Board::new(a7v133_config()).unwrap();
    let ready = |b: &mut Board| {
        let port = via_config(b, 5, 0x40);
        b.io_read(port, 1)
    };
    assert_eq!(ready(&mut b), 0);
    via_sound(&mut b);
    assert_eq!(ready(&mut b), 1);
    b.io_write(0xd880, 4, 0x80 << 16 | 0x7c << 16);
    assert_eq!(b.io_read(0xd880, 2), 0x5649);
}

#[test]
fn the_a7v133s_subsystem_ids_open_for_writing_on_request() {
    let mut b = Board::new(a7v133_config()).unwrap();
    let mut set = |v: u32| {
        let port = via_config(&mut b, 5, 0x2c);
        b.io_write(port, 4, v);
        let read = b.io_read(port, 4);
        let port = via_config(&mut b, 5, 0x42);
        b.io_write(port, 1, 0x20);
        read
    };
    assert_eq!(set(0x1234_1043), 0);
    assert_eq!(set(0x1234_1043), 0x1234_1043);
}

#[test]
fn the_a7v133s_sound_interrupts_on_pirqc_without_a_bus_master_bit() {
    let mut b = Board::new(a7v133_config()).unwrap();
    via_sound(&mut b);
    let port = via_config(&mut b, 0, 0x56);
    b.io_write(port, 1, 0xb0);
    b.write32(0x1000, 0x2000);
    b.write32(0x1004, ac97::via::entry::EOL | 8);
    b.io_write(0xd804, 4, 0x1000);
    b.io_write(0xd802, 1, 0x32);
    b.io_write(0xd801, 1, ac97::via::control::START as u32);
    b.tick();
    std::thread::sleep(std::time::Duration::from_millis(1));
    b.tick();
    assert_eq!(b.pic().registers()[1].0, 1 << (11 - 8));
}

#[test]
fn the_vt8363a_decodes_each_rank_where_its_bank_registers_put_it() {
    let mut b = Board::new(a7v133_config()).unwrap();
    let banks = |b: &mut Board, ends: [u8; 6]| {
        for (i, end) in ends.into_iter().enumerate() {
            let reg = 0x5a + i as u32;
            b.io_write(0xcf8, 4, 0x8000_0000 | reg & 0xfc);
            b.io_write(0xcfc + (reg & 3) as u16, 1, end as u32);
        }
    };
    b.write32(0x10_0000, 0x1111_1111);
    b.write32(0x400_0000, 0x2222_2222);
    banks(&mut b, [0x20, 0x40, 0x60, 0x80, 0xa0, 0xc0]);
    assert!(!b.ram_in_place());
    assert_eq!(b.read32(0x10_0000), 0x1111_1111);
    assert_eq!(b.read32(0x4000_0000), 0x2222_2222, "the second module");
    assert_eq!(b.read32(0x2000_0000), 0xffff_ffff, "the first module has one side");
    banks(&mut b, [4, 4, 12, 12, 12, 12]);
    assert!(b.ram_in_place());
    assert_eq!(b.read32(0x400_0000), 0x2222_2222);
}

#[test]
fn the_cpu_can_route_low_memory_itself() {
    use x86::bus::{LegacyMemory, Routing};
    let mut b = Board::new(a7v133_config()).unwrap();
    let rom = b.read8(0xf_0000);
    let route = |read: u128, write: u128| Some(Routing { read_ram: read << 80, write_ram: write << 80 });
    b.set_legacy_memory(LegacyMemory { routing: route(0, 0xffff), smram: false });
    assert!(b.take_remapped() && !b.take_remapped());
    b.write8(0xf_0000, !rom);
    assert_eq!(b.read8(0xf_0000), rom);
    b.set_legacy_memory(LegacyMemory { routing: route(0xf1, 0xff), smram: false });
    assert_eq!(b.read8(0xf_0000), !rom);
    assert_eq!(b.shadowed_rom()[12..], [None, Some(true), None, None], "only whole 16 KiB can be mapped");
    b.reset();
    assert_eq!(b.read8(0xf_0000), rom);
}

#[test]
fn a_hyper_threading_cpu_on_the_p4p800_is_two_cpus() {
    use x86::cpuid::Model;
    let config = |cpus| Config { cpu: Model::Pentium4Ht, cpus, ..p4p800_config() };
    assert!(Board::new(config(1)).is_err());
    assert!(Board::new(config(4)).is_err());
    let mut b = Board::new(config(2)).unwrap();
    b.core.smi = true;
    assert_eq!(b.take_wakes(), 0b10);
    assert_eq!(b.core.irq.smi, 0b11, "SMI# reaches both threads");
}

#[test]
fn the_i945gtm_has_one_dual_core_cpu_and_no_agp() {
    let gpu = Gpu::Card(crate::VideoCard { model: crate::GpuModel::Radeon9700, rom: vec![0x55, 0xaa], trace: None, metal: false });
    for misfit in [Config { cpus: 1, ..i945gtm_config() }, Config { cpus: 4, ..i945gtm_config() }, Config { gpu, ..i945gtm_config() }] {
        assert!(Board::new(misfit).is_err());
    }
}

#[test]
fn the_imac_has_its_own_graphics_and_takes_an_smc_key() {
    assert!(Board::new(imac_config()).is_ok());
    assert!(Board::new(Config { smc_osk: Some([0; smc::OSK_LEN]), ..imac_config() }).is_ok());
    assert!(Board::new(Config { gpu: Gpu::StdVga, ..imac_config() }).is_err());
}

/// An iMac whose Ethernet chip has its registers at 0x9000_0000 and ports at 0x3000.
fn imac_with_ethernet() -> Board {
    let mut b = Board::new(imac_config()).unwrap();
    b.attach_nic(0, nic::Model::Yukon2, net::DEFAULT_MAC, Box::new(Silent)).unwrap();
    imac_config_write(&mut b, 0, 0x1c, 0x18, 0x0002_0200);
    for (reg, v) in [(0x10, 0x9000_0000), (0x14, 0), (0x18, 0x3000), (0x04, 0x07)] {
        imac_config_write(&mut b, 2, 0, reg, v);
    }
    b
}

fn imac_config_write(b: &mut Board, bus: u32, dev: u32, reg: u32, v: u32) {
    b.io_write(0xcf8, 4, 0x8000_0000 | bus << 16 | dev << 11 | reg);
    b.io_write(0xcfc, 4, v);
}

fn imac_config_read(b: &mut Board, bus: u32, dev: u32, reg: u32) -> u32 {
    b.io_write(0xcf8, 4, 0x8000_0000 | bus << 16 | dev << 11 | reg);
    b.io_read(0xcfc, 4)
}

#[test]
fn the_imac_has_an_ethernet_chip_behind_its_first_root_port() {
    let mut b = Board::new(imac_config()).unwrap();
    imac_config_write(&mut b, 0, 0x1c, 0x18, 0x0002_0200);
    assert_eq!(imac_config_read(&mut b, 2, 0, 0), 0x4362_11ab);
    assert_ne!(imac_config_read(&mut b, 0, 0x1c, 0x58) & 1 << 22, 0, "the port sees it");
    assert!(b.nic_stats().is_empty(), "no cable");
    assert!(b.attach_nic(0, nic::Model::Rtl8139, [2; 6], Box::new(Silent)).is_err());
    b.attach_nic(0, nic::Model::Yukon2, [2; 6], Box::new(Silent)).unwrap();
    assert!(b.attach_nic(1, nic::Model::Rtl8139, [2; 6], Box::new(Silent)).is_err());
}

#[test]
fn the_ethernet_chip_answers_in_memory_and_through_its_ports() {
    let mut b = imac_with_ethernet();
    assert_eq!(b.read32(0x9000_0118) >> 24, 0xb6);
    b.io_write(0x3000, 1, 2);
    assert_eq!(b.io_read(0x309b, 1), 0xb6);
}

#[test]
fn the_ethernet_chip_interrupts_on_pin_16_wherever_the_root_ports_do() {
    const ROOT_COMPLEX: u32 = 0xfed1_c000;
    const SOFTWARE_INTERRUPT: u32 = 1 << 7;
    let mut b = imac_with_ethernet();
    imac_config_write(&mut b, 0, 0x1f, 0xf0, ROOT_COMPLEX | 1);
    b.write16(ROOT_COMPLEX + 0x3146, 0x3201);
    b.write32(apic::DEFAULT_BASE + apic::reg::SVR, 0x1ff);
    b.write32(ioapic::BASE, 0x10 + 2 * PIRQ_PIN as u32);
    b.write32(ioapic::BASE + 0x10, 0xa000 | 0x42);
    b.write32(0x9000_0004, 0b10);
    b.write32(0x9000_000c, 1 << 25);
    assert!(!b.intr());
    b.write32(0x9000_0004, SOFTWARE_INTERRUPT);
    assert!(b.intr());
}

#[test]
fn the_ethernet_registers_reach_the_configuration_space_once_unlocked() {
    const TEST_CONTROL: u32 = 0x9000_0158;
    const POWER_REGISTER: u32 = 0x40;
    let mut b = imac_with_ethernet();
    assert_eq!(b.read32(0x9000_1c00), 0x4362_11ab);
    b.write32(0x9000_1c00 + POWER_REGISTER, 0x1234);
    assert_eq!(imac_config_read(&mut b, 2, 0, POWER_REGISTER), 0);
    b.write32(TEST_CONTROL, 2);
    b.write32(0x9000_1c00 + POWER_REGISTER, 0x1234);
    assert_eq!(imac_config_read(&mut b, 2, 0, POWER_REGISTER), 0x1234);
}

#[test]
fn each_new_imac_has_a_uuid_of_its_own() {
    let uuid = || {
        let b = Board::new(imac_config()).unwrap();
        let name: Vec<u8> = "platform-uuid\0".encode_utf16().flat_map(u16::to_le_bytes).collect();
        let at = b.core.rom.windows(name.len()).position(|w| w == name).expect("no variable in the flash chip") + name.len();
        b.core.rom[at..at + 16].to_vec()
    };
    assert_ne!(uuid(), uuid(), "Mac OS X takes two machines for one");
    let used = Config { bios: vec![0; 0x20_0000], ..imac_config() };
    assert!(Board::new(used).unwrap().core.rom.iter().all(|&b| b == 0), "variables that are there already stay");
}

#[test]
fn the_tablets_corners_stay_inside_mac_os_xs_bounds() {
    use crate::board::inside_apples_bounds;
    let on_screen = |v: u16| (v as f64 - 0.075 * usb::MAX_COORD as f64) / 0.85;
    for v in [0, 1000, usb::MAX_COORD / 2, usb::MAX_COORD] {
        assert!((on_screen(inside_apples_bounds(v)) - v as f64).abs() < 3.0, "{v}");
    }
}

#[test]
fn the_ich7s_disk_channels_answer_where_their_registers_put_them() {
    const SIGNATURE: (u32, u32) = (0x14, 0xeb);
    let mut b = Board::new(i945gtm_config()).unwrap();
    let ide = 1 << 8;
    let cylinder = |b: &mut Board, base: u16| {
        b.io_write(base + 6, 1, 0xa0);
        (b.io_read(base + 4, 1), b.io_read(base + 5, 1))
    };
    assert_ne!(cylinder(&mut b, 0x1f0), SIGNATURE);
    config_write(&mut b, 0, 0x1f, ide | 0x40, 0x8000);
    config_write(&mut b, 0, 0x1f, ide | 0x04, 1);
    assert_eq!(cylinder(&mut b, 0x1f0), SIGNATURE);
    config_write(&mut b, 0, 0x1f, ide | 0x10, 0xe000);
    config_write(&mut b, 0, 0x1f, ide | 0x08, 0x0100);
    assert_eq!(cylinder(&mut b, 0xe000), SIGNATURE);
    assert_ne!(cylinder(&mut b, 0x1f0), SIGNATURE);
}

#[test]
fn the_i945gtms_hd_audio_is_there_without_a_sound_card() {
    let mut b = Board::new(i945gtm_config()).unwrap();
    assert_eq!(config_read(&mut b, 0, 0x1b, 0), 0x27d8_8086);
    assert!(b.add_ac97(None, Box::new(ac97::NullOut)).is_err());
    assert!(b.add_hda(Box::new(sound::NullOut)).is_ok());
}

#[test]
fn the_ich7_switches_its_hpet_on_and_picks_the_address() {
    let mut b = Board::new(i945gtm_config()).unwrap();
    config_write(&mut b, 0, 0x1f, 0xf0, 0xfed1_c001);
    assert_eq!(b.read32(0xfed0_0000), u32::MAX);
    b.write32(0xfed1_f404, 0x81);
    assert_eq!(b.read32(0xfed0_0000), u32::MAX);
    assert_eq!(b.read32(0xfed0_1000) >> 16, 0x8086);
}

/// The iMac's firmware waits in its SMI handler for these bits to clear.
#[test]
fn the_ich7s_io_trap_status_clears_by_writing_ones() {
    let mut b = Board::new(i945gtm_config()).unwrap();
    config_write(&mut b, 0, 0x1f, 0xf0, 0xfed1_c001);
    b.write32(0xfed1_de00, 0xf);
    assert_eq!(b.read32(0xfed1_de00), 0);
}

#[test]
fn tseg_is_only_there_in_system_management_mode() {
    let mut b = Board::new(i945gtm_config()).unwrap();
    b.write32(0x1ff0_0000, 0x1234_5678);
    config_write(&mut b, 0, 0, 0x9c, 0x0001_0a20);
    assert_eq!(b.hidden_ram(), 0x1ff0_0000..0x2000_0000);
    assert_eq!(b.read32(0x1ff0_0000), u32::MAX);
    b.set_smm(true);
    assert_eq!(b.read32(0x1ff0_0000), 0x1234_5678);
}

#[test]
fn the_p4p800_resets_only_the_cpu_when_the_firmware_arms_it() {
    let mut b = Board::new(p4p800_config()).unwrap();
    let config = |b: &mut Board, dev: u32, off: u32| b.io_write(0xcf8, 4, 0x8000_0000 | dev << 11 | off & 0xfc);
    config(&mut b, 0, 0xf4);
    b.io_write(0xcfc, 1, 2);
    config(&mut b, 6, 0x40);
    assert_eq!(b.io_read(0xcfc, 2), 0, "the register is writable");
    b.write32(0x2000, 0x1234_5678);
    b.io_write(0xcfe, 1, 0x80);
    assert!(b.halted_for_good());
    assert_eq!(b.read32(0x2000), 0x1234_5678);
    assert!(!b.halted_for_good(), "without it, the watchdog resets the board");
}

#[test]
fn the_vaio_has_a_network_chip_with_or_without_a_cable() {
    let mut b = Board::new(rx360ds_config()).unwrap();
    let config = |b: &mut Board, bus: u32, dev: u32, off: u32| b.io_write(0xcf8, 4, 0x8000_0000 | bus << 16 | dev << 11 | off);
    config(&mut b, 0, 0x1e, 0x18);
    b.io_write(0xcfc, 4, 0x0002_0200);
    config(&mut b, 2, 14, 0);
    assert_eq!(b.io_read(0xcfc, 4), 0x8139_10ec);
    assert!(b.nic_stats().is_empty());

    let unplugged = || Box::new(net::Unplugged);
    assert!(b.attach_nic(0, nic::Model::Ne2kPci, [2; 6], unplugged()).is_err());
    b.attach_nic(0, nic::Model::Rtl8139, [2; 6], unplugged()).unwrap();
    b.attach_nic(3, nic::Model::Ne2kPci, [4; 6], unplugged()).unwrap();
    assert!(b.attach_nic(4, nic::Model::Ne2kPci, [6; 6], unplugged()).is_err());
    assert_eq!(b.nic_stats().len(), 2);
}

#[test]
fn an_ich2_keeps_the_cpu_clock_straps_over_a_reset() {
    let mut b = Board::new(rx360ds_config()).unwrap();
    function_config(&mut b, 0, 0xd4, 0x0000_0700);
    b.reset();
    b.io_write(0xcf8, 4, 0x8000_f8d4);
    assert_eq!(b.io_read(0xcfd, 1), 0x07);
}

#[test]
fn agp_cards_need_an_agp_slot() {
    for model in [crate::GpuModel::Radeon9700, crate::GpuModel::GeForce3] {
        let gpu = || Gpu::Card(crate::VideoCard { model, rom: vec![0x55, 0xaa], trace: None, metal: false });
        assert!(Board::new(Config { board: BoardModel::VirtualI440fx, gpu: gpu(), ..p4b_config() }).is_err());
        assert!(Board::new(Config { gpu: gpu(), ..i945gtm_config() }).is_err());
        assert!(Board::new(Config { gpu: gpu(), ..p4b_config() }).is_ok());
    }
}

fn geforce_board() -> Board {
    let mut rom = vec![0u8; 0x200];
    rom[0x54..0x58].copy_from_slice(&[0x45, 0x15, 0x1b, 0x00]);
    let gpu = Gpu::Card(crate::VideoCard { model: crate::GpuModel::GeForce3, rom, trace: None, metal: false });
    let mut b = Board::new(Config { board: BoardModel::VirtualI440bx, gpu, ..p4b_config() }).unwrap();
    config_write(&mut b, 0, 1, 0x18, 0x0001_0100);
    config_write(&mut b, 1, 0, 0x10, 0xfd00_0000);
    config_write(&mut b, 1, 0, 0x14, 0xe000_0000);
    config_write(&mut b, 1, 0, 0x04, 0x0006);
    b
}

#[test]
fn the_geforce_shows_its_registers_and_frame_buffer_and_the_makers_ids() {
    let mut b = geforce_board();
    assert_eq!(config_read(&mut b, 1, 0, 0x00), 0x0200_10de);
    assert_eq!(config_read(&mut b, 1, 0, 0x2c), 0x001b_1545);
    config_write(&mut b, 1, 0, 0x40, 0x1234_5678);
    assert_eq!(config_read(&mut b, 1, 0, 0x2c), 0x1234_5678);
    assert_ne!(config_read(&mut b, 1, 0, 0x4c) & pci::agp::ENABLE, 0, "the firmware enables AGP");
    b.write32(0xe3ff_fff0, 0xcafe_f00d);
    assert_eq!(b.read32(0xfd70_0000), 0xcafe_f00d, "instance memory is the end of VRAM");
    assert_eq!(b.framebuffer().map(|(base, _, size)| (base, size)), Some((0xe000_0000, 64 << 20)));
}

#[test]
fn the_geforces_bank_at_a0000_is_offered_for_mapping_until_it_moves_or_smram_covers_it() {
    let mut b = geforce_board();
    let crtc = |b: &mut Board, index: u8, v: u8| b.io_write(0x3d4, 2, (v as u32) << 8 | index as u32);
    b.io_write(0x3c2, 1, 1);
    assert_eq!(b.vga_window(), None, "a text mode has planes there");
    b.take_remapped();
    for (index, v) in [(0x1f, 0x57), (0x28, 3), (0x1d, 4), (0x1e, 4)] {
        crtc(&mut b, index, v);
    }
    assert!(b.take_remapped());
    let window = b.vga_window().unwrap();
    b.write8(0xa_0010, 0x5a);
    assert_eq!((unsafe { *window.add(0x10) }, b.read8(0xe002_0010)), (0x5a, 0x5a));
    assert!(!b.take_remapped());
    crtc(&mut b, 0x1e, 6);
    assert!(b.take_remapped());
    assert_eq!(b.vga_window(), None, "reads and writes reach different banks");
    crtc(&mut b, 0x1e, 4);
    assert!(b.vga_window().is_some());
    b.set_smm(true);
    assert!(b.take_remapped());
}

#[test]
fn the_geforce_can_move_its_frame_buffer_through_its_own_registers() {
    let mut b = geforce_board();
    b.write32(0xe000_0000, 0xcafe_f00d);
    b.write32(0xfd00_1814, 0xc000_0000);
    assert_eq!(config_read(&mut b, 1, 0, 0x14), 0xc000_0008);
    assert_eq!((b.read32(0xc000_0000), b.read32(0xe000_0000)), (0xcafe_f00d, u32::MAX));
}

#[test]
fn the_geforce_runs_a_push_buffer_from_the_agp_aperture() {
    let mut b = geforce_board();
    config_write(&mut b, 0, 0, 0x10, 0xd000_0000);
    config_write(&mut b, 0, 0, pci::bx::ATTBASE as u32, 0x0010_0000);
    config_write(&mut b, 0, 0, pci::bx::NBXCFG as u32, pci::bx::APERTURE_ENABLE);
    b.write32(0x0010_0000, 0x0030_0001);
    b.write32(0x0030_0000, 1 << 18 | 0x50);
    b.write32(0x0030_0004, 0x5555);
    let regs = 0xfd00_0000;
    for (reg, v) in [
        (0x71_2000, 0x3d | 3 << 12 | 3 << 16),
        (0x71_2004, 0xffff),
        (0x71_2008, 0xd000_0003),
        (0x2210, 0x0300_0100),
        (0x2504, 1),
        (0x3204, 0x100),
        (0x322c, 0x1200),
        (0x3220, 1),
        (0x3200, 1),
        (0x3250, 1),
        (0x2500, 1),
        (0x80_0040, 8),
    ] {
        b.write32(regs + reg, v);
    }
    assert_eq!(b.read32(regs + 0x80_0048), 0x5555);
}

#[test]
fn the_x1600_needs_a_pci_express_slot_and_takes_its_id_from_its_rom() {
    let mut rom = vec![0u8; 0x200];
    rom[..2].copy_from_slice(&[0x55, 0xaa]);
    rom[0x18] = 0x40;
    rom[0x40..0x48].copy_from_slice(&[b'P', b'C', b'I', b'R', 0x02, 0x10, 0xc5, 0x71]);
    let gpu = || Gpu::Card(crate::VideoCard { model: crate::GpuModel::RadeonX1600, rom: rom.clone(), trace: None, metal: false });
    assert!(Board::new(Config { gpu: gpu(), ..p4b_config() }).is_err());
    assert!(Board::new(Config { gpu: gpu(), ..i945gtm_config() }).is_ok());
    let id = |rom: &[u8]| u16::from_le_bytes(pci::radeon_express(radeon::Chip::Rv530, rom).data[2..4].try_into().unwrap());
    assert_eq!(id(&rom), 0x71c5);
    assert_eq!(id(&[0x55, 0xaa]), radeon::PCI_DEVICE_X1600);
}

#[test]
fn the_x300_needs_a_pci_express_slot_and_sends_messages() {
    let gpu = || Gpu::Card(crate::VideoCard { model: crate::GpuModel::RadeonX300, rom: vec![0x55, 0xaa], trace: None, metal: false });
    assert!(Board::new(Config { gpu: gpu(), ..p4b_config() }).is_err());
    assert!(Board::new(Config { gpu: gpu(), ..i945gtm_config() }).is_ok());
    let c = pci::radeon_express(radeon::Chip::Rv370, &[0x55, 0xaa]);
    assert_eq!(c.data[2..4], radeon::PCI_DEVICE_X300.to_le_bytes());
    assert_eq!([0x50, 0x58, 0x80].map(|at: usize| c.data[at]), [0x01, 0x10, 0x05], "power management, PCI Express and MSI");
}

#[test]
fn cmos_and_flash_last_over_restarts_and_belong_to_one_bios_version() {
    const HIGH_ROM: u32 = 0xfffc_0000;
    let dir = std::env::temp_dir().join(format!("pcslop-nvram-{}", std::process::id()));
    let start = |bios_byte: u8| {
        let mut b = Board::new(Config { bios: vec![bios_byte; 0x4_0000], ..p4b_config() }).unwrap();
        b.keep_nonvolatile(&dir).unwrap();
        b
    };
    let mut b = start(0xff);
    b.io_write(0x72, 1, 0x20);
    b.io_write(0x73, 1, 0x5a);
    for (off, v) in [(0x5555, 0xaa), (0x2aaa, 0x55), (0x5555, 0xa0), (0x100, 0x12)] {
        b.write8(HIGH_ROM + off, v);
    }
    assert_eq!(b.read8(HIGH_ROM + 0x100), 0x12);
    b.save_nonvolatile().unwrap();

    let mut b = start(0xff);
    b.io_write(0x72, 1, 0x20);
    assert_eq!((b.io_read(0x73, 1), b.read8(HIGH_ROM + 0x100)), (0x5a, 0x12));
    let mut other_version = start(0xfe);
    assert_eq!(other_version.read8(HIGH_ROM + 0x100), 0xfe);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_port_that_the_super_io_switches_off_does_not_answer() {
    let mut b = Board::new(p3bf_config()).unwrap();
    let scratch = |b: &mut Board, port: u16| {
        b.io_write(port, 1, 0x5a);
        b.io_read(port, 1)
    };
    let activate = |b: &mut Board, device: u32, on: u32| {
        for (port, v) in [(0x3f0, 0x87), (0x3f0, 0x87), (0x3f0, 7), (0x3f1, device), (0x3f0, 0x30), (0x3f1, on), (0x3f0, 0xaa)] {
            b.io_write(port, 1, v);
        }
    };
    for (device, port) in [(1, 0x378), (2, 0x3ff), (3, 0x2ff)] {
        assert_eq!(scratch(&mut b, port), 0x5a);
        activate(&mut b, device, 0);
        assert_eq!(scratch(&mut b, port), 0xff);
        activate(&mut b, device, 1);
        assert_eq!(scratch(&mut b, port), 0x5a);
    }
    activate(&mut b, 1, 0);
    b.reset();
    assert_eq!(scratch(&mut b, 0x378), 0x5a);
}

#[test]
fn the_super_io_answers_only_while_its_registers_are_open() {
    let mut b = Board::new(p4b_config()).unwrap();
    let read = |b: &mut Board, reg: u32| {
        b.io_write(0x2e, 1, reg);
        b.io_read(0x2f, 1)
    };
    assert_eq!(read(&mut b, 0x07), 0xff);
    b.io_write(0x2e, 1, 0x87);
    b.io_write(0x2e, 1, 0x87);
    b.io_write(0x2e, 1, 0x07);
    b.io_write(0x2f, 1, 1);
    assert_eq!((read(&mut b, 0x60), read(&mut b, 0x61)), (0x03, 0xf8), "COM1's address");
    b.io_write(0x2e, 1, 0x02);
    b.io_write(0x2f, 1, 2);
    assert_eq!(read(&mut b, 0x60), 0xff);
}

#[test]
fn usb_legacy_support_turns_the_controllers_interrupt_into_an_smi() {
    const USB1: u32 = 2;
    const BASE: u32 = 0x1000;
    const PMBASE: u32 = 0x4000;
    let mut b = Board::new(p4b_config()).unwrap();
    function_config(&mut b, 0, 0x40, PMBASE);
    function_config(&mut b, 0, 0x44, 0x10);
    b.io_write(PMBASE as u16 + 0x30, 4, 1 << 3 | 1);
    function_config(&mut b, USB1, 0x20, BASE);
    function_config(&mut b, USB1, 0x04, 5);
    // A frame list whose only TD is active, asks for an interrupt and goes to an empty address.
    b.write32(0x2000, 0x3000);
    b.write32(0x3000, 1);
    b.write32(0x3004, 1 << 24 | 1 << 23);
    b.write32(0x3008, 0x7f << 8 | 0x69);
    b.io_write(BASE as u16 + 8, 4, 0x2000);
    b.io_write(BASE as u16 + 4, 2, 0xf);
    b.io_write(BASE as u16, 2, 1);
    let interrupts = |b: &mut Board| {
        std::thread::sleep(std::time::Duration::from_millis(3));
        b.tick();
        (b.core.irq.pci_irqs, b.core.usb_smi != 0)
    };
    function_config(&mut b, 0, 0x60, 0x0a00_0000);
    assert_eq!(interrupts(&mut b), (1 << 10, false));
    function_config(&mut b, USB1, 0xc0, 1 << 4);
    assert_eq!(interrupts(&mut b), (0, true));
    assert!(b.take_smi());
}

const VOODOO: u32 = 0xe000_0000;

/// A board whose guest has mapped a Voodoo 2 and may write its init registers.
fn voodoo_board() -> Board {
    let mut b = board();
    b.attach_voodoo(1).unwrap();
    let device = 0x8000_0000 | (b.core.pci.functions().last().unwrap().at.dev as u32) << 11;
    for (off, v) in [(0x10, VOODOO), (0x04, 2), (0x40, 1)] {
        b.io_write(0xcf8, 4, device | off);
        b.io_write(0xcfc, 4, v);
    }
    b
}

/// Has the Voodoo take the monitor at 640x480, or give it back.
fn drive_monitor(b: &mut Board, on: bool) {
    b.write32(VOODOO + 0x20c, 480 << 16 | 639);
    b.write32(VOODOO + 0x210, 0x1c10 | on as u32);
}

#[test]
fn the_voodoo_2_takes_the_monitor_from_the_main_card_and_gives_it_back() {
    let mut b = voodoo_board();
    let mut out = Vec::new();
    b.io_write(0x3c0, 1, 0x20);
    for (index, v) in [(1, 800), (2, 600), (3, 32), (4, 0x41)] {
        b.io_write(0x1ce, 2, index);
        b.io_write(0x1cf, 2, v);
    }
    assert_eq!(b.render(&mut out), Some((800, 600)));
    drive_monitor(&mut b, true);
    assert_eq!(b.render(&mut out), Some((640, 480)));
    b.render_live(&mut out);
    drive_monitor(&mut b, false);
    assert_eq!(b.render_live(&mut out), Some((800, 600)), "the main card's picture must return although it did not change");
}

#[test]
fn a_snapshot_keeps_the_voodoo_2_on_the_monitor() {
    let mut b = voodoo_board();
    drive_monitor(&mut b, true);
    let mut w = snapshot::Writer::new();
    b.save_devices(&mut w);
    let mut restored = board();
    restored.attach_voodoo(1).unwrap();
    restored.load_devices(&mut snapshot::Reader::new(&w.buf)).unwrap();
    assert_eq!(restored.render(&mut Vec::new()), Some((640, 480)));
}

#[test]
fn a_taken_pci_slot_refuses_the_voodoo_2() {
    let mut b = board();
    b.attach_nic(1, nic::Model::Rtl8139, net::DEFAULT_MAC, Box::new(net::Unplugged)).unwrap();
    assert!(b.attach_voodoo(1).is_err());
    assert!(b.attach_voodoo(2).is_ok());
}

struct PrinterStub;

impl parallel::Peripheral for PrinterStub {
    fn write(&mut self, data: &[u8]) -> usize {
        data.len()
    }
    fn read(&mut self, _buf: &mut [u8]) -> usize {
        0
    }
    fn has_data(&self) -> bool {
        false
    }
    fn status(&self) -> parallel::Status {
        parallel::Status { paper_out: false, selected: true, error: false, busy: false }
    }
    fn device_id(&self) -> &str {
        ""
    }
    fn reset(&mut self) {}
    fn tick(&mut self, _now_ns: u64) {}
    fn schema(&self) -> u64 {
        0
    }
    fn save(&self, _w: &mut Writer) {}
    fn load(&mut self, _r: &mut Reader<'_>) -> snapshot::Result<()> {
        Ok(())
    }
}

#[test]
fn a_snapshot_brings_its_gamepads_with_it() {
    let mut b = board();
    b.plug_gamepad(1).unwrap();
    let held = usb::GamepadState { buttons: usb::button::START, ..Default::default() };
    b.gamepad_mut(1).unwrap().gamepad_mut().input(held);
    let mut w = Writer::new();
    b.save_devices(&mut w);
    b.unplug_gamepad(1);
    b.plug_gamepad(0).unwrap();
    b.load_devices(&mut Reader::new(&w.buf)).unwrap();
    assert_eq!(b.gamepad(1).map(|g| g.gamepad().state()), Some(held));
    assert!(b.gamepad(0).is_none());
}

#[test]
fn a_usb_printer_takes_the_last_port_and_belongs_to_the_snapshot() {
    let printer = || Box::new(PrinterStub);
    let mut b = board();
    assert_eq!(b.model.spec().free_usb_ports, 1);
    b.plug_usb_printer(printer()).unwrap();
    assert!(b.plug_usb_printer(printer()).is_err());
    let mut w = Writer::new();
    b.save_devices(&mut w);
    let mut same = board();
    same.plug_usb_printer(printer()).unwrap();
    same.load_devices(&mut Reader::new(&w.buf)).unwrap();
    assert!(board().load_devices(&mut Reader::new(&w.buf)).is_err(), "no printer here");
}
