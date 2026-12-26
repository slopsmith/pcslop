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
pub mod fdc;
pub mod fw_cfg;
pub mod hpet;
pub mod i8042;
mod interrupts;
pub mod ioapic;
mod legacy;
pub mod nic;
pub mod pci;
mod pci_bus;
pub mod pic;
pub mod pit;
pub mod pm;
pub mod ram;
pub mod rtc;
mod seabios;
pub mod smc;
mod state;
mod storage;
#[cfg(test)]
mod tests;
pub mod uart;
mod usb_host;

pub use board::{Ac97Model, Board};
pub use boards::virtual_i440::{Chipset, Config, IdeModel, NIC_SLOTS};
pub use display::Gpu;
pub use seabios::BootDevice;
pub use state::Machine;
