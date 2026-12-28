//! Registers of the NV20 and the NV2A, as byte offsets into BAR0.
//!
//! Names and meanings follow envytools' register database and documentation
//! (Marcelina Kościelnicka and the Nouveau project). Those that only the NV2A has
//! here follow xemu's nv2a_regs.h and nxdk's pbkit.

pub const PMC_BOOT_0: u32 = 0x00_0000;
pub const PMC_INTR: u32 = 0x00_0100;
pub const PMC_INTR_EN: u32 = 0x00_0140;
pub const PMC_INTR_READ: u32 = 0x00_0160;
pub const PMC_ENABLE: u32 = 0x00_0200;

pub const INTR_PFIFO: u32 = 1 << 8;
pub const INTR_PGRAPH: u32 = 1 << 12;
pub const INTR_PVIDEO: u32 = 1 << 16;
pub const INTR_PTIMER: u32 = 1 << 20;
pub const INTR_PCRTC: u32 = 1 << 24;
pub const INTR_SOFTWARE: u32 = 1 << 31;
pub const INTR_EN_HARDWARE: u32 = 1 << 0;
pub const INTR_EN_SOFTWARE: u32 = 1 << 1;

pub const ENABLE_PFIFO: u32 = 1 << 8;
pub const ENABLE_PGRAPH: u32 = 1 << 12;

/// The PCI configuration space, mirrored by PBUS.
pub const PBUS_CONFIG: u32 = 0x00_1800;

pub const PFIFO: u32 = 0x00_2000;
pub const PFIFO_DMA_TIMESLICE: u32 = 0x00_2044;
pub const PFIFO_INTR: u32 = 0x00_2100;
pub const PFIFO_INTR_EN: u32 = 0x00_2140;
pub const PFIFO_RAMHT: u32 = 0x00_2210;
pub const PFIFO_RAMFC: u32 = 0x00_2214;
pub const PFIFO_RAMRO: u32 = 0x00_2218;
pub const PFIFO_RUNOUT_STATUS: u32 = 0x00_2400;
pub const PFIFO_RUNOUT_PUT: u32 = 0x00_2410;
pub const PFIFO_RUNOUT_GET: u32 = 0x00_2420;
pub const PFIFO_CACHES: u32 = 0x00_2500;
pub const PFIFO_MODE: u32 = 0x00_2504;
pub const PFIFO_DMA_PENDING: u32 = 0x00_2508;
pub const PFIFO_CACHE0_STATUS: u32 = 0x00_3014;
pub const CACHE1_PUSH0: u32 = 0x00_3200;
pub const CACHE1_PUSH1: u32 = 0x00_3204;
pub const CACHE1_PUT: u32 = 0x00_3210;
pub const CACHE1_STATUS: u32 = 0x00_3214;
pub const CACHE1_DMA_PUSH: u32 = 0x00_3220;
pub const CACHE1_DMA_FETCH: u32 = 0x00_3224;
pub const CACHE1_DMA_STATE: u32 = 0x00_3228;
pub const CACHE1_DMA_INSTANCE: u32 = 0x00_322c;
/// Bit 31 says that the push buffer object's address is loaded. envytools does not name the
/// register; NVIDIA's XP driver clears the bit and waits until the card sets it again.
pub const CACHE1_DMA_CTL: u32 = 0x00_3230;
pub const CACHE1_DMA_PUT: u32 = 0x00_3240;
pub const CACHE1_DMA_GET: u32 = 0x00_3244;
pub const CACHE1_REF: u32 = 0x00_3248;
pub const CACHE1_DMA_SUBROUTINE: u32 = 0x00_324c;
pub const CACHE1_PULL0: u32 = 0x00_3250;
pub const CACHE1_PULL1: u32 = 0x00_3254;
pub const CACHE1_HASH: u32 = 0x00_3258;
pub const CACHE1_ACQUIRE_TIMEOUT: u32 = 0x00_3260;
pub const CACHE1_ACQUIRE_TIMESTAMP: u32 = 0x00_3264;
pub const CACHE1_ACQUIRE_VALUE: u32 = 0x00_3268;
pub const CACHE1_SEMAPHORE: u32 = 0x00_326c;
pub const CACHE1_GET: u32 = 0x00_3270;
pub const CACHE1_ENGINE: u32 = 0x00_3280;
pub const CACHE1_DMA_DCOUNT: u32 = 0x00_32a0;
pub const CACHE1_DMA_GET_JMP_SHADOW: u32 = 0x00_32a4;
pub const CACHE1_DMA_RSVD_SHADOW: u32 = 0x00_32a8;
pub const CACHE1_DMA_DATA_SHADOW: u32 = 0x00_32ac;
pub const CACHE1_METHOD: u32 = 0x00_3800;
pub const CACHE1_DATA: u32 = 0x00_3804;

pub const PFIFO_INTR_CACHE_ERROR: u32 = 1 << 0;
pub const PFIFO_INTR_RUNOUT: u32 = 1 << 4;
pub const PFIFO_INTR_RUNOUT_OVERFLOW: u32 = 1 << 8;
pub const PFIFO_INTR_DMA_PUSHER: u32 = 1 << 12;
pub const PFIFO_INTR_SEMAPHORE: u32 = 1 << 20;

pub const DMA_PUSH_ACCESS: u32 = 1 << 0;
pub const DMA_PUSH_BUSY: u32 = 1 << 4;
pub const DMA_PUSH_EMPTY: u32 = 1 << 8;
pub const DMA_PUSH_SUSPENDED: u32 = 1 << 12;
pub const PULL0_ACCESS: u32 = 1 << 0;
pub const PULL0_HASH_FAILED: u32 = 1 << 4;
pub const PULL0_SOFTWARE: u32 = 1 << 8;
pub const PUSH1_DMA: u32 = 1 << 8;

pub const PTIMER_INTR: u32 = 0x00_9100;
pub const PTIMER_INTR_EN: u32 = 0x00_9140;
/// The timer counts the core clock times MUL over DIV.
pub const PTIMER_CLOCK_DIV: u32 = 0x00_9200;
pub const PTIMER_CLOCK_MUL: u32 = 0x00_9210;
pub const PTIMER_TIME_LOW: u32 = 0x00_9400;
pub const PTIMER_TIME_HIGH: u32 = 0x00_9410;
pub const PTIMER_ALARM: u32 = 0x00_9420;

pub const PFB_CFG0: u32 = 0x10_0200;
pub const PFB_CFG1: u32 = 0x10_0204;
/// Bytes of VRAM in bits 31:24.
pub const PFB_MEM_AMOUNT: u32 = 0x10_020c;
pub const PFB_TILE: u32 = 0x10_0240;
/// Bit 16 flushes the write-back cache, and reads as one until that is done.
pub const PFB_WBC: u32 = 0x10_0410;

pub const PSTRAPS: u32 = 0x10_1000;
pub const STRAPS_OVERRIDE: u32 = 1 << 31;

pub const PGRAPH: u32 = 0x40_0000;
pub const PGRAPH_DEBUG_3: u32 = 0x40_008c;
pub const PGRAPH_INTR: u32 = 0x40_0100;
pub const PGRAPH_NSTATUS: u32 = 0x40_0104;
pub const PGRAPH_NSOURCE: u32 = 0x40_0108;
pub const PGRAPH_INTR_EN: u32 = 0x40_0140;
pub const PGRAPH_CTX_CONTROL: u32 = 0x40_0144;
pub const PGRAPH_CTX_USER: u32 = 0x40_0148;
/// The five words of the object in use.
pub const PGRAPH_CTX_SWITCH: u32 = 0x40_014c;
/// The same words for each subchannel, 0x20 bytes from one word to the next.
pub const PGRAPH_CTX_CACHE: u32 = 0x40_0160;
pub const PGRAPH_ROP: u32 = 0x40_0604;
pub const PGRAPH_STATUS: u32 = 0x40_0700;
pub const PGRAPH_TRAPPED_ADDR: u32 = 0x40_0704;
pub const PGRAPH_TRAPPED_DATA: u32 = 0x40_0708;
pub const PGRAPH_SURFACE: u32 = 0x40_0710;
/// Whether the last notification asked for an interrupt, too.
pub const PGRAPH_NOTIFY: u32 = 0x40_0718;
pub const PGRAPH_INCREMENT: u32 = 0x40_071c;
pub const PGRAPH_FIFO: u32 = 0x40_0720;
/// Selects a word of PGRAPH's internal memories for PGRAPH_RDI_DATA.
pub const PGRAPH_RDI_INDEX: u32 = 0x40_0750;
pub const PGRAPH_RDI_DATA: u32 = 0x40_0754;
pub const PGRAPH_CHANNEL_CTX_TABLE: u32 = 0x40_0780;
pub const PGRAPH_CHANNEL_CTX_POINTER: u32 = 0x40_0784;
pub const PGRAPH_CHANNEL_CTX_TRIGGER: u32 = 0x40_0788;

/// The first color of the pattern, which the Xbox's Direct3D library uses as a fence.
pub const PGRAPH_PATTERN_COLOR_0: u32 = 0x40_0b10;
/// Two of the 3D object's methods, which pass parameters to the driver's interrupt handler.
pub const PGRAPH_PARAMETER_A: u32 = 0x40_1a88;
pub const PGRAPH_PARAMETER_B: u32 = 0x40_186c;

pub const RDI_VERTEX_CONSTANTS_0: u32 = 0x17;
pub const RDI_VERTEX_CONSTANTS_1: u32 = 0xcc;
/// The channel has a 3D context.
pub const CTX_USER_3D: u32 = 1;
pub const DEBUG_3_HW_CONTEXT_SWITCH: u32 = 1 << 2;
pub const PGRAPH_INTR_NOTIFY: u32 = 1 << 0;
pub const PGRAPH_INTR_CONTEXT_SWITCH: u32 = 1 << 12;
pub const PGRAPH_INTR_BUFFER_NOTIFY: u32 = 1 << 16;
pub const PGRAPH_INTR_ERROR: u32 = 1 << 20;
pub const NOTIFY_BUFFER_AWAKEN: u32 = 1 << 8;
pub const NOTIFY_AWAKEN: u32 = 1 << 20;
pub const NSOURCE_NOTIFICATION: u32 = 1;
pub const NSOURCE_ILLEGAL_MTHD: u32 = 1 << 6;
pub const CTX_CONTROL_CHID_VALID: u32 = 1 << 16;
pub const INCREMENT_READ_2D: u32 = 1 << 0;
pub const INCREMENT_READ_3D: u32 = 1 << 1;

pub const PVIDEO: u32 = 0x00_8000;
pub const PVIDEO_INTR: u32 = 0x00_8100;
pub const PVIDEO_INTR_EN: u32 = 0x00_8140;
pub const PVIDEO_BUFFER: u32 = 0x00_8700;
pub const PVIDEO_STOP: u32 = 0x00_8704;
/// Two each from here on, for the two buffers.
pub const PVIDEO_BASE: u32 = 0x00_8900;
pub const PVIDEO_LUMINANCE: u32 = 0x00_8910;
pub const PVIDEO_CHROMINANCE: u32 = 0x00_8918;
pub const PVIDEO_OFFSET: u32 = 0x00_8920;
pub const PVIDEO_SIZE_IN: u32 = 0x00_8928;
pub const PVIDEO_POINT_IN: u32 = 0x00_8930;
pub const PVIDEO_DS_DX: u32 = 0x00_8938;
pub const PVIDEO_DT_DY: u32 = 0x00_8940;
pub const PVIDEO_POINT_OUT: u32 = 0x00_8948;
pub const PVIDEO_SIZE_OUT: u32 = 0x00_8950;
pub const PVIDEO_FORMAT: u32 = 0x00_8958;
pub const PVIDEO_COLOR_KEY: u32 = 0x00_8b00;

pub const PCRTC_INTR: u32 = 0x60_0100;
pub const PCRTC_INTR_EN: u32 = 0x60_0140;
pub const PCRTC_START: u32 = 0x60_0800;
pub const PCRTC_CONFIG: u32 = 0x60_0804;
pub const PCRTC_RASTER: u32 = 0x60_0808;
pub const PCRTC_CURSOR: u32 = 0x60_080c;
pub const PCRTC_CURSOR_CONFIG: u32 = 0x60_0810;
pub const RASTER_VBLANK: u32 = 1 << 16;

pub const CURSOR_ENABLE: u32 = 1;
pub const CURSOR_DOUBLE_SCAN: u32 = 1 << 4;
pub const CURSOR_IN_VRAM: u32 = 1 << 8;
pub const CURSOR_32BPP: u32 = 1 << 12;
pub const CURSOR_64_PIXELS: u32 = 1 << 16;
pub const CURSOR_64_LINES: u32 = 4 << 24;
/// The cursor's colors are not multiplied by its alpha yet.
pub const CURSOR_ALPHA_BLEND: u32 = 1 << 28;

pub const PRAMDAC_CURSOR_POS: u32 = 0x68_0300;
pub const PRAMDAC_NVPLL: u32 = 0x68_0500;
pub const PRAMDAC_MPLL: u32 = 0x68_0504;
pub const PRAMDAC_VPLL: u32 = 0x68_0508;
pub const PRAMDAC_PLL_TEST: u32 = 0x68_0514;
pub const PRAMDAC_GENERAL_CONTROL: u32 = 0x68_0600;
pub const PRAMDAC_TEST_CONTROL: u32 = 0x68_0608;
/// Bit 0 picks one of two sets of registers on the NV2A, bit 4 is the set in use.
pub const PRAMDAC_SET: u32 = 0x68_06a0;

/// The last pixel of a line on the digital output, and the first and last that are shown.
pub const PRAMDAC_FP_HDISPLAY_END: u32 = 0x68_0820;
pub const PRAMDAC_FP_HVALID_START: u32 = 0x68_0834;
pub const PRAMDAC_FP_HVALID_END: u32 = 0x68_0838;
pub const PRAMDAC_FP_DEBUG_0: u32 = 0x68_0880;
pub const FP_XSCALE_ENABLE: u32 = 1 << 0;

/// Colors go through the palette in 15, 16 and 32 bit modes, too.
pub const GENERAL_DIRECT_COLOR: u32 = 3 << 4;
/// 16 bit modes have six bits of green.
pub const GENERAL_565: u32 = 1 << 12;
pub const GENERAL_DAC_8BIT: u32 = 1 << 20;
/// All three DAC outputs see a monitor's load.
pub const TEST_SENSE: u32 = 1 << 28;

/// Extended CRTC registers.
pub mod cr {
    pub const START_HIGH: u8 = 0x0c;
    pub const START_LOW: u8 = 0x0d;
    pub const REPAINT_0: u8 = 0x19;
    pub const WRITE_BANK: u8 = 0x1d;
    pub const READ_BANK: u8 = 0x1e;
    pub const LOCK: u8 = 0x1f;
    pub const EXTRA_VERTICAL: u8 = 0x25;
    pub const PIXEL: u8 = 0x28;
    pub const EXTRA_HORIZONTAL: u8 = 0x2d;
    pub const CURSOR_2: u8 = 0x2f;
    pub const CURSOR_0: u8 = 0x30;
    pub const CURSOR_1: u8 = 0x31;
    pub const DDC0_STATUS: u8 = 0x36;
    pub const DDC0_WRITE: u8 = 0x37;
    pub const RMA: u8 = 0x38;
    /// Where the second field of an interlaced frame starts within a line.
    pub const INTERLACE: u8 = 0x39;
    pub const NOT_INTERLACED: u8 = 0xff;
    pub const DDC1_STATUS: u8 = 0x3e;
    pub const DDC1_WRITE: u8 = 0x3f;
    pub const EXTRA_VERTICAL_11: u8 = 0x41;

    pub const UNLOCK: u8 = 0x57;
}
