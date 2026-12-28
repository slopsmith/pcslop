//! A UHCI or OHCI controller as a PCI function, with what is plugged into its ports.

use snapshot::{Error, Reader, Result, Snap, Writer};

use crate::core::{Core, RamDma};
use crate::device::{Claims, Device, Io, Mmio, floating};
use crate::pci::ConfigSpace;
use crate::pci_bus::PciBus;

const UHCI_BAR: usize = 4;
const OHCI_BAR: usize = 0;
const TABLET_PORT: usize = 0;
const KEYBOARD_PORT: usize = 1;
const IR_RECEIVER_PORT: usize = 0;
pub const GAMEPADS: usize = 4;
/// The ports behind the Xbox's controller ports 1 to 4, on the root hub or on the console's own hub.
const XBOX_PORTS: [usize; GAMEPADS] = [2, 3, 0, 1];
/// The root port with the hub that the first consoles have inside.
const CONSOLE_HUB_PORT: usize = 0;

/// The ICH's USB legacy support register, through which firmware takes the
/// controller's interrupts as SMIs.
mod legkey {
    pub const REG: usize = 0xc0;
    pub const SMI_ENABLE: u32 = 1 << 4;
    pub const BY_USB: u32 = 1 << 12;
    pub const PIRQ_ENABLE: u32 = 1 << 13;
    pub const WRITABLE: u32 = 0x20bf;
}

enum Controller {
    Uhci(usb::Uhci),
    Ohci(usb::Ohci),
}

/// Runs the same code on either controller.
macro_rules! either {
    ($c:expr, $h:ident => $e:expr) => {
        match $c {
            Controller::Uhci($h) => $e,
            Controller::Ohci($h) => $e,
        }
    };
}

pub(crate) struct UsbHost {
    controller: Controller,
    function: usize,
    /// The controller has the legacy support register.
    legacy_support: bool,
    /// Its interrupts reach INTx.
    pirq: bool,
    /// Where the parallel cable is plugged in.
    cable_port: Option<usize>,
    /// Where each Xbox controller is plugged in.
    gamepad_ports: [Option<usize>; GAMEPADS],
    /// Where they have to go, on a board with sockets for them.
    gamepad_sockets: Option<[usize; GAMEPADS]>,
    /// Those sockets are on a hub inside the console.
    console_hub: bool,
}

impl UsbHost {
    /// A UHCI controller with a tablet on its first port and, on request, a keyboard on its second.
    pub fn new(function: usize, keyboard: bool) -> UsbHost {
        UsbHost::with(Controller::Uhci(usb::Uhci::new()), function).plug_in(keyboard)
    }

    /// A UHCI controller with nothing plugged in.
    pub fn empty(function: usize) -> UsbHost {
        UsbHost::with(Controller::Uhci(usb::Uhci::new()), function)
    }

    /// The Xbox's second OHCI controller, whose two ports lead nowhere.
    pub fn xbox_unused(function: usize) -> UsbHost {
        UsbHost::with(Controller::Ohci(usb::Ohci::with_ports(2)), function)
    }

    /// Like `new`, with an OHCI controller.
    pub fn ohci(function: usize, keyboard: bool) -> UsbHost {
        UsbHost::with(Controller::Ohci(usb::Ohci::new()), function).plug_in(keyboard)
    }

    /// The OHCI controller behind the Xbox's four controller ports, with nothing plugged in.
    pub fn xbox(function: usize) -> UsbHost {
        let host = UsbHost::with(Controller::Ohci(usb::Ohci::with_ports(GAMEPADS)), function);
        UsbHost { gamepad_sockets: Some(XBOX_PORTS), ..host }
    }

    /// Like `xbox`, with the hub that hardware revision 1.0 has before the controller ports.
    pub fn xbox_with_hub(function: usize) -> UsbHost {
        let mut host = UsbHost { console_hub: true, ..UsbHost::xbox(function) };
        either!(&mut host.controller, c => c.attach(CONSOLE_HUB_PORT, Box::new(usb::Hub::in_console())));
        host
    }

    fn hub(&self) -> Option<&usb::Hub> {
        self.console_hub.then(|| self.device(CONSOLE_HUB_PORT))?
    }

    fn hub_mut(&mut self) -> Option<&mut usb::Hub> {
        self.console_hub.then(|| self.device_mut(CONSOLE_HUB_PORT))?
    }

    fn with(controller: Controller, function: usize) -> UsbHost {
        UsbHost {
            controller,
            function,
            legacy_support: false,
            pirq: true,
            cable_port: None,
            gamepad_ports: [None; GAMEPADS],
            gamepad_sockets: None,
            console_hub: false,
        }
    }

    fn plug_in(mut self, keyboard: bool) -> UsbHost {
        either!(&mut self.controller, c => {
            c.attach(TABLET_PORT, Box::new(usb::Tablet::new()));
            if keyboard {
                c.attach(KEYBOARD_PORT, Box::new(usb::Keyboard::new()));
            }
        });
        self
    }

    pub fn with_ir_receiver(mut self) -> UsbHost {
        either!(&mut self.controller, c => c.attach(IR_RECEIVER_PORT, Box::new(usb::IrReceiver::default())));
        self
    }

    /// Connects `peripheral` through a USB to parallel cable. Returns false if every port is taken.
    pub fn plug_parallel(&mut self, peripheral: Box<dyn parallel::Peripheral>) -> bool {
        let Some(port) = either!(&self.controller, c => c.free_port()) else { return false };
        either!(&mut self.controller, c => c.attach(port, Box::new(usb::ParallelCable::new(peripheral))));
        self.cable_port = Some(port);
        true
    }

    fn cable(&mut self) -> Option<&mut usb::ParallelCable> {
        self.device_mut(self.cable_port?)
    }

    /// Plugs in Xbox controller `n` (0-based). Returns false if every port is taken.
    pub fn plug_gamepad(&mut self, n: usize, core: &mut Core) -> bool {
        if self.gamepad_ports[n].is_some() {
            return true;
        }
        let port = match self.gamepad_sockets {
            Some(sockets) => Some(sockets[n]),
            None => either!(&self.controller, c => c.free_port()),
        };
        let Some(port) = port else { return false };
        self.put_gamepad(n, Some(port));
        self.route_irq(core);
        true
    }

    pub fn unplug_gamepad(&mut self, n: usize, core: &mut Core) {
        self.put_gamepad(n, None);
        self.route_irq(core);
    }

    fn put_gamepad(&mut self, n: usize, port: Option<usize>) {
        let old = std::mem::replace(&mut self.gamepad_ports[n], port);
        if let Some(hub) = self.hub_mut() {
            old.into_iter().for_each(|p| hub.detach(p));
            port.into_iter().for_each(|p| hub.attach(p, Box::new(usb::XboxController::default())));
            return;
        }
        either!(&mut self.controller, c => {
            if let Some(p) = old {
                c.unplug(p);
            }
            if let Some(p) = port {
                c.plug(p, Box::new(usb::XboxController::default()));
            }
        });
    }

    pub fn gamepad(&self, n: usize) -> Option<&usb::XboxController> {
        let port = (*self.gamepad_ports.get(n)?)?;
        if self.console_hub { self.hub()?.device(port) } else { self.device(port) }
    }

    pub fn gamepad_mut(&mut self, n: usize) -> Option<&mut usb::XboxController> {
        let port = (*self.gamepad_ports.get(n)?)?;
        if self.console_hub { self.hub_mut()?.device_mut(port) } else { self.device_mut(port) }
    }

    pub fn has_keyboard(&self) -> bool {
        self.device::<usb::Keyboard>(KEYBOARD_PORT).is_some()
    }

    fn irq(&self) -> bool {
        either!(&self.controller, c => c.irq())
    }

    fn running(&self) -> bool {
        either!(&self.controller, c => c.running())
    }

    fn device<T: usb::UsbDevice>(&self, port: usize) -> Option<&T> {
        either!(&self.controller, c => c.device(port))
    }

    fn device_mut<T: usb::UsbDevice>(&mut self, port: usize) -> Option<&mut T> {
        either!(&mut self.controller, c => c.device_mut(port))
    }

    fn request_smi(&self, on: bool, core: &mut Core) {
        let bit = 1 << self.function;
        core.usb_smi = core.usb_smi & !bit | if on { bit } else { 0 };
    }

    pub fn with_legacy_support(mut self) -> UsbHost {
        self.legacy_support = true;
        self
    }

    pub fn add_legacy_support(c: &mut ConfigSpace) {
        c.set16(legkey::REG, legkey::PIRQ_ENABLE as u16);
        c.set_mask32(legkey::REG, legkey::WRITABLE);
    }

    /// Sends the interrupt where the legacy support register says.
    fn route_irq(&mut self, core: &mut Core) {
        core.irq.pci_changed = true;
        if let Controller::Ohci(c) = &self.controller {
            return self.request_smi(c.smi(), core);
        }
        if !self.legacy_support {
            return;
        }
        let irq = self.irq();
        let c = core.pci.cfg_mut(self.function);
        let v = c.read(legkey::REG, 2);
        self.pirq = v & legkey::PIRQ_ENABLE != 0;
        c.set16(legkey::REG, (if irq { v | legkey::BY_USB } else { v & !legkey::BY_USB }) as u16);
        self.request_smi(irq && v & legkey::SMI_ENABLE != 0, core);
    }

    /// Presses or releases a key on the USB keyboard if the guest polls it or it is
    /// the `only` keyboard, and returns whether it took the key.
    pub fn key(&mut self, code: u16, pressed: bool, only: bool) -> bool {
        let running = self.running();
        let Some(k) = self.device_mut::<usb::Keyboard>(KEYBOARD_PORT) else { return false };
        let takes = only || running && k.in_use();
        if takes || !pressed {
            k.key(code, pressed);
        }
        takes
    }

    pub fn tablet(&mut self, x: u16, y: u16, buttons: u8, wheel: i32) {
        if let Some(t) = self.device_mut::<usb::Tablet>(TABLET_PORT) {
            t.input(x, y, buttons, wheel);
        }
    }

    pub fn tablet_in_use(&self) -> bool {
        self.running() && self.device::<usb::Tablet>(TABLET_PORT).is_some_and(|t| t.in_use())
    }
}

fn save_plugged<T: Snap>(w: &mut Writer, dev: Option<&T>) {
    w.put(&dev.is_some());
    if let Some(d) = dev {
        w.put(d);
    }
}

fn load_plugged<T: Snap>(r: &mut Reader<'_>, dev: Option<&mut T>, what: &str) -> Result<()> {
    let mut saved = false;
    r.get(&mut saved)?;
    match dev {
        Some(d) if saved => r.get(d),
        None if !saved => Ok(()),
        _ => Err(Error::new(format!("the snapshot and this machine do not both have a {what}"))),
    }
}

impl Device for UsbHost {
    fn name(&self) -> &'static str {
        match self.controller {
            Controller::Uhci(_) => "UHCI",
            Controller::Ohci(_) => "OHCI",
        }
    }

    fn claims(&self, pci: &PciBus, c: &mut Claims) {
        match self.controller {
            Controller::Uhci(_) => c.io_bar(pci, self.function, UHCI_BAR),
            Controller::Ohci(_) => c.mem_bar(pci, self.function, OHCI_BAR),
        }
    }

    fn io_read(&mut self, at: Io, _core: &mut Core) -> Option<u32> {
        match &self.controller {
            Controller::Uhci(c) => Some(c.read(at.off, at.size)),
            Controller::Ohci(_) => None,
        }
    }

    fn io_write(&mut self, at: Io, v: u32, core: &mut Core) -> bool {
        if let Controller::Uhci(c) = &mut self.controller {
            c.write(at.off, at.size, v, core.now_ns());
        }
        self.route_irq(core);
        true
    }

    fn mmio_read(&mut self, at: Mmio, core: &mut Core) -> u32 {
        match &self.controller {
            Controller::Uhci(_) => floating(at.size),
            Controller::Ohci(c) => c.read(at.off & !3, core.now_ns()) >> (8 * (at.off & 3)) & floating(at.size),
        }
    }

    fn mmio_write(&mut self, at: Mmio, v: u32, core: &mut Core) {
        if let Controller::Ohci(c) = &mut self.controller
            && at.size == 4
        {
            c.write(at.off, v, core.now_ns());
        }
        self.route_irq(core);
    }

    fn intx(&self) -> bool {
        self.pirq && self.irq()
    }

    fn config_written(&mut self, core: &mut Core) {
        self.route_irq(core);
    }

    fn loaded(&mut self, core: &mut Core) {
        self.route_irq(core);
    }

    fn ticks(&self) -> bool {
        true
    }

    fn tick(&mut self, now: u64, core: &mut Core) {
        if let Some(c) = self.cable() {
            c.tick(now);
        }
        if core.pci.cfg(self.function).bus_master() {
            let irq = self.irq();
            either!(&mut self.controller, c => c.run(now, &mut RamDma(&mut core.mem)));
            let routed = self.legacy_support || matches!(self.controller, Controller::Ohci(_));
            if routed && self.irq() != irq {
                self.route_irq(core);
            }
        }
    }

    fn next_event_ns(&self, now: u64, _core: &Core) -> Option<u64> {
        either!(&self.controller, c => c.next_frame_ns()).map(|t| t.saturating_sub(now))
    }

    fn reset(&mut self, _core: &mut Core) {
        either!(&mut self.controller, c => c.reset());
        self.pirq = true;
    }

    fn schema(&self) -> u64 {
        let host = match self.controller {
            Controller::Uhci(_) => usb::Uhci::SCHEMA,
            Controller::Ohci(_) => usb::Ohci::SCHEMA,
        };
        snapshot::mix(host, &[usb::Tablet::SCHEMA, usb::Keyboard::SCHEMA, usb::IrReceiver::SCHEMA, usb::ParallelCable::SCHEMA, usb::Hub::SCHEMA, usb::XboxController::SCHEMA])
    }

    fn save(&mut self, w: &mut Writer) {
        w.put(&self.gamepad_ports);
        either!(&self.controller, c => w.put(c));
        save_plugged(w, self.device::<usb::Tablet>(TABLET_PORT));
        save_plugged(w, self.device::<usb::Keyboard>(KEYBOARD_PORT));
        save_plugged(w, self.device::<usb::IrReceiver>(IR_RECEIVER_PORT));
        save_plugged(w, self.cable().as_deref());
        save_plugged(w, self.hub());
        for n in 0..GAMEPADS {
            save_plugged(w, self.gamepad(n));
        }
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        let mut ports = [None; GAMEPADS];
        r.get(&mut ports)?;
        for n in 0..GAMEPADS {
            self.put_gamepad(n, None);
        }
        for (n, port) in ports.into_iter().enumerate() {
            self.put_gamepad(n, port);
        }
        either!(&mut self.controller, c => r.get(c))?;
        load_plugged(r, self.device_mut::<usb::Tablet>(TABLET_PORT), "USB tablet")?;
        load_plugged(r, self.device_mut::<usb::Keyboard>(KEYBOARD_PORT), "USB keyboard")?;
        load_plugged(r, self.device_mut::<usb::IrReceiver>(IR_RECEIVER_PORT), "infrared receiver")?;
        load_plugged(r, self.cable(), "USB printer")?;
        load_plugged(r, self.hub_mut(), "hub in the console")?;
        for n in 0..GAMEPADS {
            load_plugged(r, self.gamepad_mut(n), "gamepad")?;
        }
        Ok(())
    }
}
