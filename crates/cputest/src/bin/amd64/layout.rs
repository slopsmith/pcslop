//! Addresses and record layouts, as harness.asm has them.

pub const LOAD: usize = 0x10_0000;
pub const HARNESS_SIZE: usize = 0x8000;
/// The number of cases, in the last bytes of the harness.
pub const COUNT: usize = LOAD + HARNESS_SIZE - 4;
pub const CASES: usize = 0x100_0000;
pub const RESULTS: usize = 0x400_0000;
pub const CASE_SIZE: usize = 1024;
pub const RESULT_SIZE: usize = 1536;
pub const MAX_CASES: usize = (RESULTS - CASES) / CASE_SIZE;
pub const RAM_SIZE: usize = RESULTS + MAX_CASES * RESULT_SIZE + 0x10_0000;
pub const DONE_PORT: u16 = 0xf4;

pub const CODE: u64 = 0x40_0000;
/// Where a case's code goes in the page of INT3 instructions at `CODE`.
pub const START: u64 = CODE + 0x100;
/// The `data` of a case.
pub const DATA: u64 = 0x41_0800;
pub const READ_ONLY: u64 = 0x41_2800;
pub const NOT_PRESENT: u64 = 0x41_4800;
pub const SUPERVISOR: u64 = 0x41_5800;
/// The `stack` of a case, and its stack pointer.
pub const STACK: u64 = 0x41_6800;
/// All mapped memory is also here.
pub const UPPER_HALF: u64 = 0xffff_8000_0000_0000;

pub mod selector {
    pub const KERNEL_CODE: u16 = 0x08;
    pub const KERNEL_DATA: u16 = 0x10;
    pub const USER_CODE32: u16 = 0x1b;
    pub const USER_DATA: u16 = 0x23;
    pub const USER_CODE: u16 = 0x2b;
    pub const USER_CODE16: u16 = 0x4b;
}

pub mod case {
    pub const GPR: usize = 0;
    pub const FRAME: usize = 128;
    pub const SEGS: usize = 168;
    pub const FS_BASE: usize = 176;
    pub const FX: usize = 256;
    pub const CODE: usize = 768;
    pub const DATA: usize = 832;
    pub const STACK: usize = 896;
}

pub mod result {
    pub const VECTOR: usize = 128;
    pub const RIP: usize = 144;
    pub const RFLAGS: usize = 160;
    pub const CR2: usize = 184;
    pub const FX: usize = 256;
    pub const XMM: usize = FX + 160;
    pub const DATA: usize = 768;
    pub const STACK: usize = 896;

    /// The values of eight bytes before `FX` and after `STACK`.
    pub const NAMES: [(usize, &str); 38] = [
        (0, "rax"),
        (8, "rcx"),
        (16, "rdx"),
        (24, "rbx"),
        (32, "rsp"),
        (40, "rbp"),
        (48, "rsi"),
        (56, "rdi"),
        (64, "r8"),
        (72, "r9"),
        (80, "r10"),
        (88, "r11"),
        (96, "r12"),
        (104, "r13"),
        (112, "r14"),
        (120, "r15"),
        (VECTOR, "vector"),
        (136, "error"),
        (RIP, "rip"),
        (152, "cs"),
        (RFLAGS, "rflags"),
        (176, "ss"),
        (CR2, "cr2"),
        (192, "ds es fs gs"),
        (200, "fs base"),
        (208, "gs base"),
        (216, "kernel gs base"),
        (224, "cr8"),
        (232, "cr0"),
        (240, "handler rsp"),
        (248, "star"),
        (1024, "lstar"),
        (1032, "cstar"),
        (1040, "sfmask"),
        (1048, "cr4"),
        (1056, "efer"),
        (FX, "fcw fsw ftw fop"),
        (FX + 24, "mxcsr"),
    ];
}
