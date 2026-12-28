//! The PC/AT devices as parts of a board: their ports, interrupts and timers.

use std::io::Write;

use snapshot::{Reader, Result, Snap, Writer};
use sound::speaker::{Line, Speaker};

use crate::core::{Core, RamDma};
use crate::device::{Claims, Device, Io, Mmio};
use crate::fdc::{self, Fdc};
use crate::hpet::{self, Hpet};
use crate::i8042::I8042;
use crate::pci_bus::PciBus;
use crate::pit::{self, Pit};
use crate::rtc::{self, Rtc};
use crate::uart::{self, Uart};

/// The PIT and its interrupt.
#[derive(Default, Snap)]
pub(crate) struct SystemTimer {
    pit: Pit,
    /// Timer interrupts owed to the guest: Windows counts them to keep time,
    /// so ticks that arrive while one is still pending are delivered later.
    backlog: u32,
    /// When the guest can take the next one. Handlers that let interrupts in
    /// before they return would nest without end if they came back to back.
    ready_ns: u64,
    #[snap(skip)]
    speaker: Option<Speaker>,
    /// What the speaker was last told.
    #[snap(skip)]
    speaker_line: Option<Line>,
    #[snap(skip)]
    delay_port: Option<u16>,
    /// When the speaker was last on at a write to `delay_port`.
    #[snap(skip)]
    sounded_ns: Option<u64>,
}

/// A write to a port that nothing answers takes about this long on the bus.
const DELAY_NS: u64 = 1000;
/// The pauses between an Award BIOS's beeps are shorter than this.
const BEEP_GAP_NS: u64 = 100_000_000;

fn wait_until(core: &Core, ns: u64) {
    while core.now_ns() < ns {
        std::hint::spin_loop();
    }
}

impl SystemTimer {
    /// A timer for a board whose BIOS times its beeps by writing to `port`,
    /// where nothing answers. Those writes take their real time around a beep
    /// and none otherwise, so that the rest of the BIOS's waits stay short.
    pub fn with_delay_port(port: u16) -> SystemTimer {
        SystemTimer { delay_port: Some(port), ..SystemTimer::default() }
    }

    pub fn with_clock(hz: u64) -> SystemTimer {
        SystemTimer { pit: Pit::with_clock(hz), ..SystemTimer::default() }
    }

    /// How long an access to `port` lasts for a CPU that shares the board with busy ones, which
    /// must get to run meanwhile. A BIOS that starts one gives it time through these.
    pub fn delay_until(&self, port: u16, now: u64) -> Option<u64> {
        if self.delay_port == Some(port) { Some(now + DELAY_NS) } else { (port == 0x61).then(|| self.pit.port61_ready_ns()) }
    }

    pub fn period_ns(&self) -> u64 {
        self.pit.irq0_period_ns()
    }

    fn delay(&mut self, core: &Core) {
        let now = core.now_ns();
        if self.pit.speaker() != Line::Held(false) {
            self.sounded_ns = Some(now);
        }
        if self.sounded_ns.is_some_and(|t| now.saturating_sub(t) < BEEP_GAP_NS) {
            wait_until(core, now + DELAY_NS);
        }
    }

    pub fn plug_speaker(&mut self, speaker: Speaker) {
        self.speaker = Some(speaker);
    }

    fn drive_speaker(&mut self, now_ns: u64) {
        let line = self.pit.speaker();
        if let Some(s) = &self.speaker
            && self.speaker_line != Some(line)
        {
            s.drive(pit::ticks_at(now_ns), now_ns, line);
            self.speaker_line = Some(line);
        }
    }

    pub fn backlog(&self) -> u32 {
        self.backlog
    }
}

impl Device for SystemTimer {
    fn name(&self) -> &'static str {
        "PIT"
    }

    fn claims(&self, _pci: &PciBus, c: &mut Claims) {
        c.ports(0, 0x40..0x44);
        c.ports(0, 0x61..0x62);
        if let Some(p) = self.delay_port {
            c.ports(0, p..p + 1);
        }
    }

    fn io_read8(&mut self, at: Io, core: &mut Core) -> u8 {
        if self.delay_port == Some(at.port) {
            return 0xff;
        }
        if at.port == 0x61 {
            wait_until(core, self.pit.port61_ready_ns());
        }
        self.pit.read(at.port, core.now_ns())
    }

    fn io_write8(&mut self, at: Io, v: u8, core: &mut Core) {
        if self.delay_port == Some(at.port) {
            return self.delay(core);
        }
        let now = core.now_ns();
        self.pit.write(at.port, v, now);
        self.drive_speaker(now);
    }

    fn ticks(&self) -> bool {
        true
    }

    fn tick(&mut self, now: u64, core: &mut Core) {
        self.drive_speaker(now);
        let ticks = self.pit.poll_irq0(now);
        self.backlog = if core.irq.timers_replaced { 0 } else { (self.backlog + ticks).min(pit::MAX_BACKLOG) };
        if self.backlog > 0 && now >= self.ready_ns && !core.irq.irq0_waiting() {
            self.backlog -= 1;
            self.ready_ns = now + self.pit.irq0_period_ns() / 4;
            core.irq.pulse_irq(0);
        }
    }

    fn next_event_ns(&self, now: u64, core: &Core) -> Option<u64> {
        if self.backlog > 0 && !core.irq.irq0_waiting() {
            return Some(self.ready_ns.saturating_sub(now));
        }
        self.pit.next_irq0_ns(now)
    }

    fn reset(&mut self, _core: &mut Core) {
        *self = SystemTimer { pit: self.pit.restarted(), speaker: self.speaker.take(), delay_port: self.delay_port, ..SystemTimer::default() };
    }

    fn schema(&self) -> u64 {
        Self::SCHEMA
    }

    fn save(&mut self, w: &mut Writer) {
        w.put(self)
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        r.get(self)
    }
}

impl Device for Rtc {
    fn name(&self) -> &'static str {
        "RTC"
    }

    fn claims(&self, _pci: &PciBus, c: &mut Claims) {
        c.ports(0, 0x70..match self.kind() {
            rtc::Kind::Ich => 0x78,
            rtc::Kind::Mcpx => 0x74,
            rtc::Kind::Virtual => 0x72,
        });
    }

    fn nonvolatile(&self) -> Option<(&'static str, Vec<u8>)> {
        (self.kind() != rtc::Kind::Virtual).then(|| ("cmos.bin", self.cmos()))
    }

    fn restore_nonvolatile(&mut self, data: &[u8]) {
        self.set_cmos(data);
    }

    fn io_read8(&mut self, at: Io, _core: &mut Core) -> u8 {
        self.read(at.port)
    }

    fn io_write8(&mut self, at: Io, v: u8, _core: &mut Core) {
        self.write(at.port, v)
    }

    fn ticks(&self) -> bool {
        true
    }

    fn tick(&mut self, now: u64, core: &mut Core) {
        if self.poll(now) && !core.irq.timers_replaced {
            core.irq.pulse_irq(8);
        }
    }

    fn next_event_ns(&self, now: u64, _core: &Core) -> Option<u64> {
        Rtc::next_event_ns(self, now)
    }

    fn schema(&self) -> u64 {
        Self::SCHEMA
    }

    fn save(&mut self, w: &mut Writer) {
        w.put(self)
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        r.get(self)
    }
}

fn drive_hpet(core: &mut Core, route: hpet::Route, level: bool) {
    match route {
        hpet::Route::Isa(irq) => core.irq.set_irq(irq, level),
        hpet::Route::Gsi(pin) => core.irq.set_gsi(pin, level),
    }
}

impl Device for Hpet {
    fn name(&self) -> &'static str {
        "HPET"
    }

    fn claims(&self, _pci: &PciBus, c: &mut Claims) {
        c.mem(0, hpet::BASE, hpet::SIZE);
    }

    fn mmio_read(&mut self, at: Mmio, core: &mut Core) -> u32 {
        self.read(at.off, at.size, core.now_ns())
    }

    fn mmio_write(&mut self, at: Mmio, v: u32, core: &mut Core) {
        let before: [_; 3] = std::array::from_fn(|t| (self.route(t), self.line(t)));
        self.write(at.off, at.size, v, core.now_ns());
        core.irq.timers_replaced = self.legacy();
        for (t, (route, was)) in before.into_iter().enumerate() {
            if was && (!self.line(t) || self.route(t) != route) {
                drive_hpet(core, route, false);
            }
        }
    }

    fn ticks(&self) -> bool {
        true
    }

    fn tick(&mut self, now: u64, core: &mut Core) {
        let fired = self.poll(now);
        for t in (0..3).filter(|t| fired & 1 << t != 0) {
            let route = self.route(t);
            drive_hpet(core, route, true);
            if !self.level_triggered(t) {
                drive_hpet(core, route, false);
            }
        }
    }

    fn next_event_ns(&self, now: u64, _core: &Core) -> Option<u64> {
        Hpet::next_event_ns(self, now)
    }

    fn reset(&mut self, core: &mut Core) {
        *self = Hpet::default();
        core.irq.timers_replaced = self.legacy();
    }

    fn schema(&self) -> u64 {
        Self::SCHEMA
    }

    fn save(&mut self, w: &mut Writer) {
        w.put(self)
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        r.get(self)
    }

    fn loaded(&mut self, core: &mut Core) {
        core.irq.timers_replaced = self.legacy();
    }
}

const FLOPPY_IRQ: u8 = 6;

/// The floppy controller and the images in its drives.
#[derive(Default)]
pub(crate) struct Floppies {
    pub fdc: Fdc,
    pub images: [Option<String>; fdc::DRIVES],
}

impl Device for Floppies {
    fn name(&self) -> &'static str {
        "floppy controller"
    }

    fn claims(&self, _pci: &PciBus, c: &mut Claims) {
        c.ports(0, 0x3f0..0x3f6);
        c.ports(0, 0x3f7..0x3f8);
    }

    fn io_read8(&mut self, at: Io, core: &mut Core) -> u8 {
        let v = self.fdc.read(at.port);
        core.irq.set_irq(FLOPPY_IRQ, self.fdc.irq());
        v
    }

    fn io_write8(&mut self, at: Io, v: u8, core: &mut Core) {
        self.fdc.write(at.port, v, &mut core.dma, &mut RamDma(&mut core.mem));
        core.irq.set_irq(FLOPPY_IRQ, self.fdc.irq());
    }

    fn reset(&mut self, _core: &mut Core) {
        self.fdc.power_on();
    }

    fn schema(&self) -> u64 {
        snapshot::mix(Fdc::SCHEMA, &[fdc::State::SCHEMA])
    }

    fn save(&mut self, w: &mut Writer) {
        w.put(&self.fdc);
        w.put(self.fdc.state_mut());
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        r.get(&mut self.fdc)?;
        r.get(self.fdc.state_mut())
    }
}

impl I8042 {
    /// Passes the controller's outputs on to the lines they drive.
    pub(crate) fn drive_lines(&mut self, core: &mut Core) {
        let (kbd, aux) = self.irqs();
        core.irq.set_irq(1, kbd);
        core.irq.set_irq(12, aux);
        core.a20.set_keyboard(self.a20());
        core.reset_requested |= std::mem::take(&mut self.reset_requested);
    }
}

impl Device for I8042 {
    fn name(&self) -> &'static str {
        "keyboard controller"
    }

    fn claims(&self, _pci: &PciBus, c: &mut Claims) {
        c.ports(0, 0x60..0x61);
        c.ports(0, 0x64..0x65);
    }

    fn io_read8(&mut self, at: Io, core: &mut Core) -> u8 {
        I8042::tick(self, core.now_ns());
        let v = self.read(at.port);
        if at.port == 0x60 {
            // Reading the output buffer drops IRQ 1/12; dropping them here gives the
            // PIC an edge for the next byte even when it is loaded straight away.
            core.irq.set_irq(1, false);
            core.irq.set_irq(12, false);
        }
        self.drive_lines(core);
        v
    }

    fn io_write8(&mut self, at: Io, v: u8, core: &mut Core) {
        I8042::tick(self, core.now_ns());
        self.write(at.port, v);
        self.drive_lines(core);
    }

    fn ticks(&self) -> bool {
        true
    }

    fn tick(&mut self, now: u64, core: &mut Core) {
        I8042::tick(self, now);
        self.drive_lines(core);
    }

    fn next_event_ns(&self, now: u64, _core: &Core) -> Option<u64> {
        I8042::next_event_ns(self, now)
    }

    fn reset(&mut self, core: &mut Core) {
        self.power_on();
        core.a20.set_keyboard(self.a20());
    }

    fn schema(&self) -> u64 {
        Self::SCHEMA
    }

    fn save(&mut self, w: &mut Writer) {
        w.put(self)
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        r.get(self)
    }

    fn loaded(&mut self, core: &mut Core) {
        core.a20.set_keyboard(self.a20());
    }
}

/// COM1 and up. COM1 and COM3 share IRQ 4, COM2 and COM4 IRQ 3.
pub(crate) struct SerialPorts(pub Vec<Uart>);

impl SerialPorts {
    fn answers(port: usize, core: &Core) -> bool {
        core.isa_ports.serial.get(port).copied().unwrap_or(true)
    }

    fn drive_irq(&self, port: usize, core: &mut Core) {
        let irq = uart::PORTS[port].1;
        let level = self.0.iter().zip(uart::PORTS).any(|(u, (_, i))| i == irq && u.irq());
        core.irq.set_irq(irq, level);
    }

    /// Feeds bytes to the guest.
    pub fn input(&mut self, port: usize, bytes: &[u8], core: &mut Core) {
        if let Some(u) = self.0.get_mut(port) {
            u.send(bytes);
            self.drive_irq(port, core);
        }
    }
}

impl Device for SerialPorts {
    fn name(&self) -> &'static str {
        "serial ports"
    }

    fn claims(&self, _pci: &PciBus, c: &mut Claims) {
        for (n, (base, _)) in uart::PORTS.into_iter().take(self.0.len()).enumerate() {
            c.ports(n as u8, base..base + 8);
        }
    }

    fn io_read8(&mut self, at: Io, core: &mut Core) -> u8 {
        let port = at.region as usize;
        if !Self::answers(port, core) {
            return 0xff;
        }
        let v = self.0[port].read(at.off);
        self.drive_irq(port, core);
        v
    }

    fn io_write8(&mut self, at: Io, v: u8, core: &mut Core) {
        let port = at.region as usize;
        if Self::answers(port, core) {
            self.0[port].write(at.off, v);
            self.drive_irq(port, core);
        }
    }

    fn reset(&mut self, _core: &mut Core) {
        for u in &mut self.0 {
            u.reset();
        }
    }

    fn schema(&self) -> u64 {
        Uart::SCHEMA
    }

    fn save(&mut self, w: &mut Writer) {
        w.u32(self.0.len() as u32);
        for u in &self.0 {
            w.put(u);
        }
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        if r.u32()? != self.0.len() as u32 {
            return Err(snapshot::Error::new("the snapshot has a different number of serial ports"));
        }
        self.0.iter_mut().try_for_each(|u| r.get(u))
    }
}

/// The port SeaBIOS writes its debug messages to.
pub(crate) struct DebugPort(pub Box<dyn Write + Send>);

impl Device for DebugPort {
    fn name(&self) -> &'static str {
        "debug port"
    }

    fn claims(&self, _pci: &PciBus, c: &mut Claims) {
        c.ports(0, 0x402..0x403);
    }

    fn io_read8(&mut self, _at: Io, _core: &mut Core) -> u8 {
        0xe9
    }

    fn io_write8(&mut self, _at: Io, v: u8, _core: &mut Core) {
        let _ = self.0.write_all(&[v]);
        if v == b'\n' {
            let _ = self.0.flush();
        }
    }
}
