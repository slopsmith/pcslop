//! PC boards: chipsets, legacy devices and expansion cards, wired together
//! by the definitions in `boards`.

pub mod acpi;
mod address_map;
mod agp;
pub mod apic;
mod audio;
pub mod battery;
mod board;
mod boards;
mod chipset;
mod core;
mod device;
mod display;
pub mod dma;
mod ehci;
mod embedded_controller;
pub mod fdc;
mod firewire;
mod flash;
pub mod fw_cfg;
pub mod hpet;
mod hpt366;
pub mod i8042;
mod interrupts;
pub mod ioapic;
mod legacy;
pub mod nic;
mod nonvolatile;
pub mod pci;
mod pci_bus;
pub mod pic;
pub mod pit;
pub mod pm;
pub mod ram;
pub mod roms;
pub mod rtc;
mod seabios;
mod super_io;
mod smbus;
pub mod smc;
mod spi_flash;
mod state;
mod storage;
#[cfg(test)]
mod tests;
pub mod uart;
mod usb_host;
mod voodoo;
mod xbox_eeprom;

pub use board::{Ac97Model, Board};
pub use boards::{BoardModel, Config, IdeModel, MemorySlots, Slot, SlotKind, Spec};
pub use display::{CardTurn, Gpu, GpuModel, VideoCard};
pub use radeon::Presenter;
pub use interrupts::Signals;
pub use seabios::BootDevice;
pub use state::Machine;
