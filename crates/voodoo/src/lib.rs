//! 3dfx Voodoo 2: the pixel chip (FBI) with 4 MB of frame buffer and two
//! texture chips (TMU) with 4 MB each.
//!
//! [`Voodoo`] is the side the guest talks to. It queues drawing for a worker
//! thread that owns the [`engine`], so a guest only waits when it reads
//! something that depends on finished drawing.
//!
//! The register layout, the pixel pipeline, the texture unit, the command
//! FIFO and the triangle setup are ported from MAME
//! (`src/devices/video/voodoo*.cpp`, `voodoo_regs.h`), by Aaron Giles, under
//! the BSD-3-Clause license; see `LICENSE.mame` in this crate. The 2D engine,
//! the clock chip and trilinear blending follow 86Box
//! (`src/video/vid_voodoo*.c`), by Sarah Walker, GPL-2.0-or-later.

mod blit;
mod cmdfifo;
mod dac;
mod device;
pub mod engine;
mod lfb;
mod pool;
mod raster;
mod regs;
mod setup;
mod texture;
mod window;

pub use device::{FIFO_WINDOW, Presenter, Voodoo};
pub use raster::Raster;
