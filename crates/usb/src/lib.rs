//! USB 1.1: the UHCI (Intel and VIA) and OHCI (everyone else) host
//! controllers, and the devices plugged into their root ports.

mod control;
mod gamepad;
mod hub;
mod ir_receiver;
mod keyboard;
mod memory_unit;
pub mod ohci;
mod parallel_cable;
mod tablet;
mod uhci;
mod xbox_controller;

use std::any::Any;

pub use gamepad::{Control, Gamepad, GamepadState, button, pressure};
pub use hub::Hub;
pub use ir_receiver::IrReceiver;
pub use keyboard::Keyboard;
pub use memory_unit::MemoryUnit;
pub use ohci::Ohci;
pub use parallel_cable::ParallelCable;
pub use tablet::{MAX_COORD, Tablet};
pub use uhci::Uhci;
pub use xbox_controller::{SLOTS as XBOX_CONTROLLER_SLOTS, XboxController};

pub const PCI_VENDOR: u16 = 0x8086;
pub const PCI_DEVICE: u16 = 0x7020;
/// Serial bus controller, USB, UHCI.
pub const PCI_CLASS_CODE: u32 = 0x0c_03_00;

/// Guest physical memory as seen by the host controller's DMA engine.
pub trait DmaMemory {
    fn read_phys(&mut self, addr: u32, buf: &mut [u8]);
    fn write_phys(&mut self, addr: u32, buf: &[u8]);
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Pid {
    Setup,
    In,
    Out,
}

/// A device's handshake for one transaction.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Reply {
    /// The transaction succeeded. For IN, this many bytes of the buffer hold data.
    Ack(usize),
    Nak,
    Stall,
}

/// A device on a port of the host controller or of a hub.
pub trait UsbDevice: Any {
    /// USB bus reset: back to the Default state at address 0.
    fn reset(&mut self);

    fn address(&self) -> u8;

    /// Runs one transaction on endpoint `ep`. For SETUP and OUT, `buf` holds
    /// the data the host sent; for IN, the device writes up to `buf.len()`
    /// bytes into it.
    fn transact(&mut self, pid: Pid, ep: u8, buf: &mut [u8]) -> Reply;

    /// 1.5 Mbit/s instead of 12.
    fn low_speed(&self) -> bool {
        false
    }

    /// The device behind this one that answers to `addr`, if this is a hub.
    fn downstream(&mut self, _addr: u8) -> Option<&mut dyn UsbDevice> {
        None
    }

    /// Called at the start of every frame with the controller's frame count (1 ms each).
    fn start_frame(&mut self, _frame: u64) {}

    /// True once if the device wants to signal remote wakeup.
    fn take_wakeup(&mut self) -> bool {
        false
    }
}

/// `dev` or the device behind it that answers to `addr`.
fn at_address(dev: &mut dyn UsbDevice, addr: u8) -> Option<&mut dyn UsbDevice> {
    if dev.address() == addr { Some(dev) } else { dev.downstream(addr) }
}
