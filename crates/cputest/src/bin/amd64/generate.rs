//! Random test cases: one instruction each, in a random CPU state that lets
//! most of them get through.

use crate::layout::{selector::*, *};

const TF: u64 = 0x100;

pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        // SplitMix64
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ z >> 30).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ z >> 27).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ z >> 31
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }

    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.below(from.len())]
    }

    /// Numbers near the ends of the operand sizes come up often.
    fn value(&mut self) -> u64 {
        let v = self.next();
        match self.below(6) {
            0 => self.pick(&[0, 1, 0x7f, 0x80, 0xff, 0x7fff, 0x8000, 0xffff, 0x7fff_ffff, 0x8000_0000, 0xffff_ffff, 1 << 63, !0 >> 1, !0]),
            1 => v & 0xff,
            2 => v as i32 as u64,
            3 => v & 0xffff_ffff,
            _ => v,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Imm {
    None,
    Byte,
    /// 16 or 32 bits.
    Z,
    /// As wide as the operand.
    V,
    Word,
    /// 16 bits and a byte.
    Enter,
    /// An address of the address size.
    Moffs,
}

/// The allowed values of ModRM's `reg` field, or `R` for a register.
const R: u8 = 0xff;
const NO_MODRM: u8 = 0;

#[derive(Clone, Copy)]
struct Form {
    op: &'static [u8],
    modrm: u8,
    imm: Imm,
    lock: bool,
}

const fn form(op: &'static [u8], modrm: u8, imm: Imm) -> Form {
    Form { op, modrm, imm, lock: false }
}

const fn locked(op: &'static [u8], modrm: u8, imm: Imm) -> Form {
    Form { op, modrm, imm, lock: true }
}

const INTEGER: &[Form] = &[
    locked(&[0x00], R, Imm::None),
    locked(&[0x01], R, Imm::None),
    form(&[0x02], R, Imm::None),
    form(&[0x03], R, Imm::None),
    form(&[0x04], NO_MODRM, Imm::Byte),
    form(&[0x05], NO_MODRM, Imm::Z),
    locked(&[0x09], R, Imm::None),
    form(&[0x0b], R, Imm::None),
    form(&[0x0d], NO_MODRM, Imm::Z),
    locked(&[0x10], R, Imm::None),
    locked(&[0x11], R, Imm::None),
    form(&[0x13], R, Imm::None),
    form(&[0x15], NO_MODRM, Imm::Z),
    locked(&[0x19], R, Imm::None),
    form(&[0x1b], R, Imm::None),
    form(&[0x1a], R, Imm::None),
    locked(&[0x21], R, Imm::None),
    form(&[0x23], R, Imm::None),
    locked(&[0x29], R, Imm::None),
    form(&[0x2a], R, Imm::None),
    form(&[0x2b], R, Imm::None),
    form(&[0x31], R, Imm::None),
    form(&[0x33], R, Imm::None),
    form(&[0x38], R, Imm::None),
    form(&[0x39], R, Imm::None),
    form(&[0x3b], R, Imm::None),
    form(&[0x3d], NO_MODRM, Imm::Z),
    form(&[0x50], NO_MODRM, Imm::None),
    form(&[0x53], NO_MODRM, Imm::None),
    form(&[0x54], NO_MODRM, Imm::None),
    form(&[0x59], NO_MODRM, Imm::None),
    form(&[0x5c], NO_MODRM, Imm::None),
    form(&[0x5f], NO_MODRM, Imm::None),
    form(&[0x63], R, Imm::None),
    form(&[0x68], NO_MODRM, Imm::Z),
    form(&[0x69], R, Imm::Z),
    form(&[0x6a], NO_MODRM, Imm::Byte),
    form(&[0x6b], R, Imm::Byte),
    locked(&[0x80], 0xff - 0x80, Imm::Byte),
    form(&[0x80], 0x80, Imm::Byte),
    locked(&[0x81], 0x7f, Imm::Z),
    form(&[0x81], 0x80, Imm::Z),
    locked(&[0x83], 0x7f, Imm::Byte),
    form(&[0x83], 0x80, Imm::Byte),
    form(&[0x84], R, Imm::None),
    form(&[0x85], R, Imm::None),
    locked(&[0x86], R, Imm::None),
    locked(&[0x87], R, Imm::None),
    form(&[0x88], R, Imm::None),
    form(&[0x89], R, Imm::None),
    form(&[0x8a], R, Imm::None),
    form(&[0x8b], R, Imm::None),
    form(&[0x8d], R, Imm::None),
    form(&[0x8f], 0x01, Imm::None),
    form(&[0x90], NO_MODRM, Imm::None),
    form(&[0x91], NO_MODRM, Imm::None),
    form(&[0x97], NO_MODRM, Imm::None),
    form(&[0x98], NO_MODRM, Imm::None),
    form(&[0x99], NO_MODRM, Imm::None),
    form(&[0x9c], NO_MODRM, Imm::None),
    form(&[0x9d], NO_MODRM, Imm::None),
    form(&[0x9e], NO_MODRM, Imm::None),
    form(&[0x9f], NO_MODRM, Imm::None),
    form(&[0xa0], NO_MODRM, Imm::Moffs),
    form(&[0xa1], NO_MODRM, Imm::Moffs),
    form(&[0xa2], NO_MODRM, Imm::Moffs),
    form(&[0xa3], NO_MODRM, Imm::Moffs),
    form(&[0xa8], NO_MODRM, Imm::Byte),
    form(&[0xa9], NO_MODRM, Imm::Z),
    form(&[0xb0], NO_MODRM, Imm::Byte),
    form(&[0xb4], NO_MODRM, Imm::Byte),
    form(&[0xb7], NO_MODRM, Imm::Byte),
    form(&[0xb8], NO_MODRM, Imm::V),
    form(&[0xbd], NO_MODRM, Imm::V),
    form(&[0xc0], R, Imm::Byte),
    form(&[0xc1], R, Imm::Byte),
    form(&[0xc6], 0x01, Imm::Byte),
    form(&[0xc7], 0x01, Imm::Z),
    form(&[0xc8], NO_MODRM, Imm::Enter),
    form(&[0xc9], NO_MODRM, Imm::None),
    form(&[0xd0], R, Imm::None),
    form(&[0xd1], R, Imm::None),
    form(&[0xd2], R, Imm::None),
    form(&[0xd3], R, Imm::None),
    form(&[0xd7], NO_MODRM, Imm::None),
    form(&[0xf5], NO_MODRM, Imm::None),
    form(&[0xf6], 0x03, Imm::Byte),
    locked(&[0xf6], 0x0c, Imm::None),
    form(&[0xf6], 0xf0, Imm::None),
    form(&[0xf7], 0x03, Imm::Z),
    locked(&[0xf7], 0x0c, Imm::None),
    form(&[0xf7], 0xf0, Imm::None),
    form(&[0xf7], 0xf0, Imm::None),
    form(&[0xfc], NO_MODRM, Imm::None),
    form(&[0xfd], NO_MODRM, Imm::None),
    locked(&[0xfe], 0x03, Imm::None),
    locked(&[0xff], 0x03, Imm::None),
    form(&[0xff], 0x40, Imm::None),
    form(&[0x0f, 0x1f], R, Imm::None),
    form(&[0x0f, 0x40], R, Imm::None),
    form(&[0x0f, 0x42], R, Imm::None),
    form(&[0x0f, 0x4d], R, Imm::None),
    form(&[0x0f, 0x4e], R, Imm::None),
    form(&[0x0f, 0x94], 0x01, Imm::None),
    form(&[0x0f, 0x9f], 0x01, Imm::None),
    form(&[0x0f, 0xa3], R, Imm::None),
    locked(&[0x0f, 0xab], R, Imm::None),
    locked(&[0x0f, 0xb3], R, Imm::None),
    locked(&[0x0f, 0xbb], R, Imm::None),
    form(&[0x0f, 0xa4], R, Imm::Byte),
    form(&[0x0f, 0xa5], R, Imm::None),
    form(&[0x0f, 0xac], R, Imm::Byte),
    form(&[0x0f, 0xad], R, Imm::None),
    form(&[0x0f, 0xaf], R, Imm::None),
    locked(&[0x0f, 0xb0], R, Imm::None),
    locked(&[0x0f, 0xb1], R, Imm::None),
    form(&[0x0f, 0xb6], R, Imm::None),
    form(&[0x0f, 0xb7], R, Imm::None),
    form(&[0x0f, 0xbe], R, Imm::None),
    form(&[0x0f, 0xbf], R, Imm::None),
    form(&[0x0f, 0xba], 0x10, Imm::Byte),
    locked(&[0x0f, 0xba], 0xe0, Imm::Byte),
    form(&[0x0f, 0xbc], R, Imm::None),
    form(&[0x0f, 0xbd], R, Imm::None),
    locked(&[0x0f, 0xc0], R, Imm::None),
    locked(&[0x0f, 0xc1], R, Imm::None),
    form(&[0x0f, 0xc3], R, Imm::None),
    locked(&[0x0f, 0xc7], 0x02, Imm::None),
    form(&[0x0f, 0xc8], NO_MODRM, Imm::None),
    form(&[0x0f, 0xcd], NO_MODRM, Imm::None),
    form(&[0xd9], 0x0f, Imm::None),
    form(&[0xdd], 0x0f, Imm::None),
    form(&[0xdb], 0x0d, Imm::None),
    form(&[0xdf], 0x2f, Imm::None),
];

const STRING: &[u8] = &[0xa4, 0xa5, 0xa6, 0xa7, 0xaa, 0xab, 0xac, 0xad, 0xae, 0xaf];

const BRANCH: &[Form] = &[
    form(&[0x70], NO_MODRM, Imm::Byte),
    form(&[0x72], NO_MODRM, Imm::Byte),
    form(&[0x75], NO_MODRM, Imm::Byte),
    form(&[0x7c], NO_MODRM, Imm::Byte),
    form(&[0xe0], NO_MODRM, Imm::Byte),
    form(&[0xe1], NO_MODRM, Imm::Byte),
    form(&[0xe2], NO_MODRM, Imm::Byte),
    form(&[0xe3], NO_MODRM, Imm::Byte),
    form(&[0xe8], NO_MODRM, Imm::Z),
    form(&[0xe9], NO_MODRM, Imm::Z),
    form(&[0xeb], NO_MODRM, Imm::Byte),
    form(&[0x0f, 0x84], NO_MODRM, Imm::Z),
    form(&[0x0f, 0x87], NO_MODRM, Imm::Z),
    form(&[0xc2], NO_MODRM, Imm::Word),
    form(&[0xc3], NO_MODRM, Imm::None),
    form(&[0xff], 0x14, Imm::None),
    form(&[0xff], 0x14, Imm::None),
];

/// SSE and SSE2 opcodes after 0F, apart from the approximations.
const SSE: &[u8] = &[
    0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x28, 0x29, 0x2a, 0x2b, 0x2c, 0x2d, 0x2e, 0x2f, 0x50, 0x51, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59,
    0x5a, 0x5b, 0x5c, 0x5d, 0x5e, 0x5f, 0x60, 0x61, 0x62, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6a, 0x6b, 0x6c, 0x6d, 0x6e, 0x6e, 0x6f, 0x6f,
    0x70, 0x71, 0x72, 0x73, 0x74, 0x75, 0x76, 0x7e, 0x7e, 0x7f, 0x7f, 0xc2, 0xc4, 0xc5, 0xc6, 0xd1, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9,
    0xda, 0xdb, 0xdc, 0xdd, 0xde, 0xdf, 0xe0, 0xe1, 0xe2, 0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xeb, 0xec, 0xed, 0xee, 0xef, 0xf1, 0xf2,
    0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8, 0xf9, 0xfa, 0xfb, 0xfc, 0xfd, 0xfe,
];

pub struct Case {
    pub kind: &'static str,
    pub gpr: [u64; 16],
    pub rip: u64,
    pub cs: u16,
    pub ss: u16,
    pub rflags: u64,
    /// DS, ES, FS and GS.
    pub segs: [u16; 4],
    /// FS, GS and the kernel's GS.
    pub bases: [u64; 3],
    pub xmm: [u128; 16],
    pub st: [u64; 8],
    pub mxcsr: u32,
    pub code: Vec<u8>,
    pub data: [u8; 64],
    pub stack: [u8; 64],
}

impl Case {
    fn new(rng: &mut Rng) -> Case {
        let user = rng.one_in(2);
        let mut c = Case {
            kind: "",
            gpr: std::array::from_fn(|_| rng.value()),
            rip: START,
            cs: if user { USER_CODE } else { KERNEL_CODE },
            ss: if user { USER_DATA } else { KERNEL_DATA },
            // CF, PF, AF, ZF, SF, OF and sometimes IF, DF and AC. Not RF, which QEMU forgets to clear.
            rflags: 2 | rng.next() & 0x8d5 | rng.next() & rng.next() & 0x4_0600,
            segs: std::array::from_fn(|_| rng.pick(&[0, USER_DATA, USER_DATA, KERNEL_DATA | 3])),
            bases: [DATA, DATA + 16, 0x1234_5678],
            xmm: [0; 16],
            st: std::array::from_fn(|_| rng.next()),
            mxcsr: 0x1f80 | (rng.below(4) as u32) << 13,
            code: Vec::new(),
            data: [0; 64],
            stack: [0; 64],
        };
        c.segs = c.segs.map(|s| if s == KERNEL_DATA | 3 { KERNEL_DATA } else { s });
        if user {
            c.segs = c.segs.map(|s| if s == KERNEL_DATA { USER_DATA } else { s });
        }
        c.gpr[4] = STACK + rng.below(2) as u64 * 8;
        for x in &mut c.xmm {
            *x = random_xmm(rng);
        }
        for part in c.data.chunks_mut(8).chain(c.stack.chunks_mut(8)) {
            part.copy_from_slice(&rng.value().to_le_bytes());
        }
        c
    }

    fn long(&self) -> bool {
        self.cs != USER_CODE32 && self.cs != USER_CODE16
    }

    /// Puts the case into compatibility mode.
    fn compat(&mut self, rng: &mut Rng) {
        self.cs = USER_CODE32;
        self.ss = USER_DATA;
        self.segs = [USER_DATA; 4];
        self.bases = [DATA, 0, rng.next() & 0xffff_ffff];
    }

    pub fn bytes(&self) -> [u8; CASE_SIZE] {
        let mut out = [0; CASE_SIZE];
        let mut put = |at: usize, b: &[u8]| out[at..at + b.len()].copy_from_slice(b);
        for (i, v) in self.gpr.iter().enumerate() {
            put(case::GPR + 8 * i, &v.to_le_bytes());
        }
        for (i, v) in [self.rip, self.cs as u64, self.rflags, self.gpr[4], self.ss as u64].iter().enumerate() {
            put(case::FRAME + 8 * i, &v.to_le_bytes());
        }
        for (i, v) in self.segs.iter().enumerate() {
            put(case::SEGS + 2 * i, &v.to_le_bytes());
        }
        for (i, v) in self.bases.iter().enumerate() {
            put(case::FS_BASE + 8 * i, &v.to_le_bytes());
        }
        // Half of the x87 stack is in use.
        put(case::FX, &[0x7f, 0x03, 0, 0, 0x0f]);
        put(case::FX + 24, &self.mxcsr.to_le_bytes());
        for (i, v) in self.st.iter().enumerate() {
            put(case::FX + 32 + 16 * i, &v.to_le_bytes());
            put(case::FX + 40 + 16 * i, &0xffffu16.to_le_bytes());
        }
        for (i, v) in self.xmm.iter().enumerate() {
            put(case::FX + 160 + 16 * i, &v.to_le_bytes());
        }
        let mut code = [0xcc; 64];
        code[..self.code.len()].copy_from_slice(&self.code);
        put(case::CODE, &code);
        put(case::DATA, &self.data);
        put(case::STACK, &self.stack);
        out
    }
}

fn random_xmm(rng: &mut Rng) -> u128 {
    let f64s = |rng: &mut Rng| match rng.below(8) {
        0 => rng.pick(&[0.0, -0.0, f64::INFINITY, f64::NAN, 1.0, 1e300, 5e-324, 2147483648.0, 9.3e18, 0.5]).to_bits(),
        1 => (rng.next() as i32 as f64 / 8.0).to_bits(),
        2 => (rng.next() as i64 as f64).to_bits(),
        _ => 0x3f00_0000_0000_0000 ^ rng.next() >> 7,
    };
    let f32s = |rng: &mut Rng| match rng.below(8) {
        0 => rng.pick(&[0.0, -0.0, f32::INFINITY, f32::NAN, 1.0, 1e38, 1e-45, 2147483648.0, 9.3e18, 0.5]).to_bits(),
        1 => (rng.next() as i16 as f32 / 8.0).to_bits(),
        _ => 0x3800_0000 ^ rng.next() as u32 >> 4,
    };
    match rng.below(3) {
        0 => (f64s(rng) as u128) << 64 | f64s(rng) as u128,
        1 => (0..4).fold(0, |v, _| v << 32 | f32s(rng) as u128),
        _ => (rng.next() as u128) << 64 | rng.next() as u128,
    }
}

/// Where memory operands point: nearly always into the case's data.
fn target(rng: &mut Rng, align: u64, long: bool) -> u64 {
    let base = match rng.below(40) {
        0 => READ_ONLY,
        1 => NOT_PRESENT,
        2 => SUPERVISOR,
        3 if long => return 0x0000_8000_0000_0000 + rng.below(16) as u64,
        4 if long => return 0x0000_7fff_ffff_fff8 + rng.below(8) as u64,
        5 if long => return 0xffff_7fff_ffff_fff8 + rng.below(16) as u64,
        6 if long => return rng.next(),
        _ => DATA + 8,
    };
    let at = (base + rng.below(40) as u64) & !(align - 1);
    if long && rng.one_in(4) { at + UPPER_HALF } else { at }
}

struct Encoder {
    prefixes: Vec<u8>,
    rex: Option<u8>,
    op: Vec<u8>,
    tail: Vec<u8>,
    op16: bool,
    addr32: bool,
    seg: Option<usize>,
}

impl Encoder {
    fn new(rng: &mut Rng, c: &Case) -> Encoder {
        let long = c.long();
        let mut e = Encoder { prefixes: Vec::new(), rex: None, op: Vec::new(), tail: Vec::new(), op16: false, addr32: !long, seg: None };
        if rng.one_in(5) {
            e.prefixes.push(0x66);
            e.op16 = true;
        }
        if long && rng.one_in(8) {
            e.prefixes.push(0x67);
            e.addr32 = true;
        }
        if rng.one_in(8) {
            let (prefix, seg) = rng.pick(&[(0x64, 2), (0x65, 3), (0x2e, 4), (0x3e, 0)]);
            e.prefixes.push(prefix);
            e.seg = Some(seg);
        }
        if long && !rng.one_in(4) {
            e.rex = Some(0x40 | rng.below(16) as u8);
        }
        e
    }

    fn rex(&self) -> usize {
        self.rex.unwrap_or(0) as usize
    }

    /// A ModRM byte with a register or memory operand. Memory operands change
    /// the registers they use so that they point at `target`.
    fn modrm(&mut self, rng: &mut Rng, c: &mut Case, reg: u8, target: Option<u64>, imm_len: usize) {
        let Some(target) = target else {
            self.tail.push(0xc0 | reg << 3 | rng.below(8) as u8);
            return;
        };
        let long = c.long();
        let base_of_seg = match self.seg {
            Some(2) => c.bases[0],
            Some(3) => c.bases[1],
            _ => 0,
        };
        let mut want = target.wrapping_sub(base_of_seg);
        if self.addr32 {
            want &= 0xffff_ffff;
        }
        let mask = if self.addr32 { 0xffff_ffff } else { !0 };
        // What a 32-bit address leaves above it in the register does not matter.
        let junk = if self.addr32 && long { rng.next() & !mask } else { 0 };
        let (b, x) = (self.rex() & 1, self.rex() >> 1 & 1);
        let form = rng.below(8);
        let disp = match form {
            0..=3 => rng.next() as i8 as i64,
            _ => rng.next() as i32 as i64,
        };
        let small = form < 4;
        let mode = if small { 0x40 } else { 0x80 };
        let push_disp = |tail: &mut Vec<u8>, d: i64, small: bool| if small { tail.push(d as u8) } else { tail.extend((d as i32).to_le_bytes()) };
        match form {
            // RIP-relative in 64-bit code, absolute in any other.
            7 if self.seg.is_none() => {
                let len = self.prefixes.len() + self.rex.is_some() as usize + self.op.len() + 5 + imm_len;
                let d = if long { want.wrapping_sub(START + len as u64) } else { want };
                self.tail.push(reg << 3 | 5);
                self.tail.extend((d as u32).to_le_bytes());
            }
            0 | 4 | 7 => {
                let rm = rng.pick(&[0, 1, 2, 3, 5, 6, 7]);
                let r = rm | b << 3;
                c.gpr[r] = want.wrapping_sub(disp as u64) & mask | junk;
                self.tail.push(mode | reg << 3 | rm as u8);
                push_disp(&mut self.tail, disp, small);
            }
            _ => {
                let (base, index, scale) = (rng.below(8), rng.below(8), rng.below(4));
                let (br, ir) = (base | b << 3, index | x << 3);
                self.tail.push(mode | reg << 3 | 4);
                self.tail.push((scale << 6 | index << 3 | base) as u8);
                push_disp(&mut self.tail, disp, small);
                let mut at = want.wrapping_sub(disp as u64);
                if br == ir {
                    // Leave the address to chance.
                } else if br == 4 {
                    // RSP stays; the index makes up for it as far as the scale lets it.
                    if ir != 4 {
                        c.gpr[ir] = (at.wrapping_sub(c.gpr[4]) & mask) >> scale | junk;
                    }
                } else {
                    if ir != 4 {
                        at = at.wrapping_sub(c.gpr[ir] << scale);
                    }
                    c.gpr[br] = at & mask | junk;
                }
            }
        }
    }

    fn finish(self, c: &mut Case) {
        c.code = self.prefixes;
        c.code.extend(self.rex);
        c.code.extend(self.op);
        c.code.extend(self.tail);
    }
}

fn from_form(rng: &mut Rng, c: &mut Case, f: Form, align: u64) {
    let mut e = Encoder::new(rng, c);
    let mut op = f.op.to_vec();
    let last = op.len() - 1;
    if f.modrm == NO_MODRM && matches!(op[last], 0x50..=0x5f | 0x90..=0x97 | 0xb0..=0xbf | 0xc8..=0xcf) && (op.len() == 2 || op[0] & 0xf0 != 0xc0) {
        op[last] = op[last] & 0xf8 | rng.below(8) as u8;
    }
    if f.op.len() == 2 && matches!(op[1], 0x40..=0x4f | 0x94..=0x9f) {
        op[1] = op[1] & 0xf0 | rng.below(16) as u8;
    }
    if !c.long() && matches!(op[0], 0xc8) {
        // ENTER with a nesting level reads through EBP.
        c.gpr[5] = DATA + 32;
    }
    e.op = op;
    let wide = e.rex() & 8 != 0;
    let imm: Vec<u8> = match f.imm {
        Imm::None => Vec::new(),
        Imm::Byte => vec![rng.value() as u8],
        Imm::Z if e.op16 && !wide => (rng.value() as u16).to_le_bytes().to_vec(),
        Imm::Z => (rng.value() as u32).to_le_bytes().to_vec(),
        Imm::V if wide => rng.value().to_le_bytes().to_vec(),
        Imm::V if e.op16 => (rng.value() as u16).to_le_bytes().to_vec(),
        Imm::V => (rng.value() as u32).to_le_bytes().to_vec(),
        Imm::Word => (rng.below(64) as u16).to_le_bytes().to_vec(),
        Imm::Enter => {
            let level = if rng.one_in(2) { 0 } else { rng.below(6) };
            c.gpr[5] = if rng.one_in(8) { rng.next() } else { DATA + 32 };
            vec![rng.below(64) as u8, 0, level as u8]
        }
        Imm::Moffs => {
            let long = c.long();
            let t = target(rng, 1, long);
            if e.addr32 { (t as u32).to_le_bytes().to_vec() } else { t.to_le_bytes().to_vec() }
        }
    };
    if f.modrm != NO_MODRM {
        let reg = loop {
            let r = rng.below(8) as u8;
            if f.modrm >> r & 1 != 0 {
                break r;
            }
        };
        let memory = !rng.one_in(3);
        let long = c.long();
        let t = memory.then(|| target(rng, align, long));
        e.modrm(rng, c, reg, t, imm.len());
        if memory && f.lock && rng.one_in(4) || rng.one_in(200) {
            e.prefixes.insert(0, 0xf0);
            if t.is_some() && c.long() && e.tail[0] & 0xc7 == 5 {
                // The prefix moves the RIP that the displacement starts from.
                let d = u32::from_le_bytes(e.tail[1..5].try_into().unwrap()).wrapping_sub(1);
                e.tail[1..5].copy_from_slice(&d.to_le_bytes());
            }
        }
    }
    if matches!(f.op, [0x0f, 0xa3 | 0xab | 0xb3 | 0xbb]) && e.tail[0] < 0xc0 {
        // Bits near the operand. The register may be part of the address, though.
        let r = (e.tail[0] >> 3 & 7) as usize | (e.rex() >> 2 & 1) << 3;
        if r != 4 {
            c.gpr[r] = (rng.next() as i8 as i64) as u64;
        }
    }
    e.tail.extend(imm);
    e.finish(c);
}

fn string(rng: &mut Rng, c: &mut Case) {
    let mut e = Encoder::new(rng, c);
    match rng.below(3) {
        0 => {}
        1 => e.prefixes.push(0xf3),
        _ => e.prefixes.push(0xf2),
    }
    e.op = vec![rng.pick(STRING)];
    let long = c.long();
    let junk = if e.addr32 && long { rng.next() << 32 } else { 0 };
    let base = match e.seg {
        Some(2) => c.bases[0],
        Some(3) => c.bases[1],
        _ => 0,
    };
    c.gpr[6] = target(rng, 1, long && !e.addr32).wrapping_sub(base);
    c.gpr[7] = target(rng, 1, long && !e.addr32);
    if e.addr32 {
        c.gpr[6] = c.gpr[6] & 0xffff_ffff | junk;
        c.gpr[7] = c.gpr[7] & 0xffff_ffff | junk;
    }
    c.gpr[1] = rng.below(7) as u64 | junk;
    e.finish(c);
}

fn branch(rng: &mut Rng, c: &mut Case) {
    let f = rng.pick(BRANCH);
    let near = match rng.below(12) {
        0 => rng.next(),
        1 => 0x0000_8000_0000_0000,
        2 => UPPER_HALF + CODE + 0x40,
        3 => DATA,
        _ => CODE + 0x200 + rng.below(0x400) as u64,
    };
    c.stack[..8].copy_from_slice(&near.to_le_bytes());
    c.stack[8..16].copy_from_slice(&near.to_le_bytes());
    if c.long() && rng.one_in(8) {
        c.rip += UPPER_HALF;
    }
    if f.op == [0xff] {
        // The target comes from a register, or from memory full of it.
        for part in c.data.chunks_mut(8) {
            part.copy_from_slice(&near.to_le_bytes());
        }
        from_form(rng, c, f, 8);
        if c.code[c.code.len() - 1] >= 0xc0 {
            let r = c.code[c.code.len() - 1] as usize & 7;
            let b = c.code.iter().rev().nth(2).filter(|&&p| p & 0xf0 == 0x40).map_or(0, |p| p & 1) as usize;
            c.gpr[r | b << 3] = near;
        }
        return;
    }
    if matches!(f.op[0], 0xe0..=0xe3) {
        c.gpr[1] = rng.pick(&[0, 1, 2, 1 << 32, 1 << 32 | 1, rng.0]);
    }
    from_form(rng, c, f, 1);
    if f.imm == Imm::Byte {
        // Not back into the instruction, which could be an endless loop.
        let d = c.code.last_mut().unwrap();
        *d = if *d > 0xe0 { *d & 0x7f } else { *d };
    }
    if f.imm == Imm::Z && !rng.one_in(8) {
        let n = c.code.len();
        let d = (rng.below(0x800) as i32).to_le_bytes();
        if n >= 5 && c.code[n - 5] == *f.op.last().unwrap() {
            c.code[n - 4..].copy_from_slice(&d);
        }
    }
}

fn sse(rng: &mut Rng, c: &mut Case) {
    let mut e = Encoder::new(rng, c);
    e.prefixes.retain(|&p| p != 0x66);
    e.op16 = false;
    let op = rng.pick(SSE);
    match rng.below(4) {
        0 => {}
        1 => e.prefixes.push(0x66),
        2 => e.prefixes.push(0xf3),
        _ => e.prefixes.push(0xf2),
    }
    e.op = vec![0x0f, op];
    let imm = matches!(op, 0x70..=0x73 | 0xc2 | 0xc4 | 0xc5 | 0xc6);
    let long = c.long();
    let align = if rng.one_in(12) { 1 } else { 16 };
    let t = rng.one_in(2).then(|| target(rng, align, long));
    if t.is_some() && rng.one_in(2) {
        let x = random_xmm(rng).to_le_bytes();
        for part in c.data.chunks_mut(16) {
            part.copy_from_slice(&x);
        }
    }
    let reg = rng.below(8) as u8;
    e.modrm(rng, c, reg, t, imm as usize);
    if imm {
        e.tail.push(rng.value() as u8 & if op == 0xc2 { 7 } else { 0xff });
    }
    e.finish(c);
}

/// Any opcode with any operand. In user mode, where it can do no harm.
fn anything(rng: &mut Rng, c: &mut Case) {
    c.cs = if c.long() { USER_CODE } else { c.cs };
    c.ss = USER_DATA;
    c.segs = c.segs.map(|s| if s == KERNEL_DATA { USER_DATA } else { s });
    // Only the first instruction runs.
    c.rflags |= TF;
    for _ in 0..rng.below(3) {
        c.code.push(rng.pick(&[0x66, 0x66, 0x67, 0xf2, 0xf3, 0x64, 0x65, 0x2e, 0x26, 0x36, 0x3e, 0xf0]));
    }
    if c.long() && rng.one_in(2) {
        c.code.push(0x40 | rng.below(16) as u8);
    }
    if rng.one_in(2) {
        c.code.push(0x0f);
    }
    for _ in 0..12 {
        c.code.push(rng.next() as u8);
    }
}

fn rand_selector(rng: &mut Rng) -> u16 {
    let index = rng.below(0xf8 / 8 + 1) as u16 * 8;
    match rng.below(12) {
        0 => rng.next() as u16,
        1 => rng.below(4) as u16,
        2 => (rng.below(3) as u16 * 8) | 4 | rng.below(4) as u16,
        _ => index | rng.pick(&[0, 3, 3, 1]),
    }
}

/// Instructions that touch segments, control registers and privilege levels.
fn system(rng: &mut Rng, c: &mut Case) {
    let sel = rand_selector(rng);
    let rex = |rng: &mut Rng, c: &Case| if c.long() && rng.one_in(2) { vec![0x40 | (rng.below(2) as u8) << 3] } else { vec![] };
    match rng.below(20) {
        // MOV and POP of a segment register, and reading it back
        0 | 1 => {
            c.gpr[0] = rng.next() << 16 | sel as u64;
            c.code = rex(rng, c);
            c.code.extend([0x8e, 0xc0 | rng.pick(&[0, 2, 2, 3, 4, 5, 1, 6]) << 3]);
        }
        2 => {
            c.code = if rng.one_in(3) { vec![0x66] } else { vec![] };
            c.code.extend(rex(rng, c));
            c.code.extend(if rng.one_in(2) { [0x8c, 0xc0 | (rng.below(6) as u8) << 3] } else { [0x0f, rng.pick(&[0xa0, 0xa8])] });
        }
        3 => {
            c.stack[..2].copy_from_slice(&sel.to_le_bytes());
            c.code = rex(rng, c);
            c.code.extend([0x0f, rng.pick(&[0xa1, 0xa9])]);
        }
        // LAR, LSL, VERR, VERW, SLDT, STR, SMSW
        4 | 5 => {
            c.gpr[0] = rng.next() << 16 | sel as u64;
            c.code = if rng.one_in(3) { vec![0x66] } else { vec![] };
            c.code.extend(rex(rng, c));
            c.code.extend(match rng.below(6) {
                0 => [0x0f, 0x02, 0xc8],
                1 => [0x0f, 0x03, 0xc8],
                2 => [0x0f, 0x00, 0xe0],
                3 => [0x0f, 0x00, 0xe8],
                // SLDT, STR and LLDT
                4 => [0x0f, 0x00, 0xc0 | (rng.below(3) as u8) << 3],
                _ => [0x0f, 0x01, 0xe0],
            });
        }
        // IRETQ and friends
        6..=8 => {
            let rip = rng.pick(&[CODE + 0x300, CODE + 0x300, CODE + 0x300, UPPER_HALF + CODE + 0x300, 1 << 47]);
            let cs = if rng.one_in(3) { sel } else { rng.pick(&[USER_CODE, USER_CODE32, KERNEL_CODE, USER_CODE16, 0x40]) };
            let ss = if rng.one_in(3) { rand_selector(rng) } else { rng.pick(&[USER_DATA, KERNEL_DATA, 0, 3]) };
            let flags = rng.next() & 0x3f_7fd5 & !0x3_0100 | (rng.below(8) as u64 / 7) << 17;
            let frame = [rip, cs as u64, flags, rng.pick(&[STACK, STACK + UPPER_HALF, 1 << 50]), ss as u64];
            let op = rng.pick(&[0, 1, 2, 2, 2]);
            let size = [2, 4, 8][op];
            for (i, v) in frame.iter().enumerate() {
                c.stack[i * size..(i + 1) * size].copy_from_slice(&v.to_le_bytes()[..size]);
            }
            c.gpr[4] = STACK;
            c.code = [vec![0x66, 0xcf], vec![0xcf], vec![0x48, 0xcf]][if c.long() { op } else { op.min(1) }].clone();
        }
        // Far RET
        9 | 10 => {
            let rip = rng.pick(&[CODE + 0x300, CODE + 0x300, UPPER_HALF + CODE + 0x300, 1 << 47]);
            let cs = if rng.one_in(2) { sel } else { rng.pick(&[USER_CODE, USER_CODE32, KERNEL_CODE, 0x50, 0x53]) };
            let ss = if rng.one_in(3) { rand_selector(rng) } else { rng.pick(&[USER_DATA, 0, 3]) };
            let op = rng.below(3);
            let size = [2, 4, 8][op];
            let extra = rng.one_in(3) as usize * 8;
            for (i, v) in [(0, rip), (1, cs as u64), (2, STACK + 64), (3, ss as u64)] {
                let at = i * size + if i > 1 { extra } else { 0 };
                c.stack[at..at + size].copy_from_slice(&v.to_le_bytes()[..size]);
            }
            c.gpr[4] = STACK;
            c.code = [vec![0x66], vec![], vec![0x48]][if c.long() { op } else { op.min(1) }].clone();
            c.code.extend(if extra != 0 { vec![0xca, 8, 0] } else { vec![0xcb] });
        }
        // Far CALL and JMP through memory
        11 | 12 => {
            let cs = if rng.one_in(3) { rng.pick(&[0x68, 0xa0, 0xb8, 0xc8]) | rng.pick(&[0, 3]) } else { sel };
            let op = rng.below(3);
            let at = 8;
            let offset = [2, 4, 4][op];
            c.data[at..at + 4].copy_from_slice(&(CODE as u32 + 0x300).to_le_bytes());
            c.data[at + offset..at + offset + 2].copy_from_slice(&cs.to_le_bytes());
            c.gpr[0] = DATA + 8;
            c.gpr[4] = STACK + 32;
            c.code = [vec![0x66], vec![], vec![0x48]][if c.long() { op } else { op.min(1) }].clone();
            c.code.extend([0xff, rng.pick(&[0x18, 0x28])]);
        }
        // INT
        13 | 14 => {
            c.code = match rng.below(6) {
                0 => vec![0xf1],
                1 => vec![0xcd, 0x80],
                _ => vec![0xcd, 0x40 + rng.below(13) as u8],
            };
            c.gpr[4] = STACK + rng.below(24) as u64;
        }
        // SYSCALL and SYSRET
        15 => c.code = vec![0x0f, 0x05],
        16 => {
            c.gpr[1] = rng.pick(&[CODE + 0x340, CODE + 0x340, UPPER_HALF + CODE + 0x340, 1 << 47]);
            c.gpr[11] = rng.next() & !0x1_0100;
            c.code = rex(rng, c);
            c.code.extend([0x0f, 0x07]);
        }
        // SWAPGS, CLTS, CR8 and reads of the other control registers
        17 => {
            c.code = match rng.below(7) {
                0 => vec![0x0f, 0x01, 0xf8],
                1 => vec![0x44, 0x0f, 0x22, 0xc0 | rng.below(8) as u8],
                2 => vec![0x44, 0x0f, 0x20, 0xc0 | rng.below(8) as u8],
                3 => vec![0x0f, 0x20, 0xc0 | rng.pick(&[0, 1, 2, 3, 4, 5]) << 3 | rng.below(8) as u8],
                4 => vec![0x0f, 0x06],
                5 => {
                    // Without PE, too, QEMU would take it instead of raising #GP.
                    c.gpr[0] = rng.pick(&[0x8001_0033, 0x8001_003b, 0x1_8001_0033, 0x8000_0033, 0xa001_0033]);
                    vec![0x0f, 0x22, 0xc0]
                }
                _ => vec![0x0f, 0x23, 0xd0 | rng.below(4) as u8],
            };
            if c.code[1] == 0x0f && c.code[2] == 0x22 {
                for g in [0, 1, 2, 3, 5, 6, 7] {
                    c.gpr[g] = rng.below(18) as u64;
                }
            }
        }
        // WRMSR
        18 => {
            c.gpr[1] = rng.pick(&[0xc000_0081, 0xc000_0082, 0xc000_0083, 0xc000_0084, 0xc000_0100, 0xc000_0101, 0xc000_0102]) | rng.next() << 32;
            let v = rng.pick(&[CODE + 0x800, UPPER_HALF + CODE, 1 << 47, rng.0]);
            c.gpr[0] = v & 0xffff_ffff | rng.next() << 32;
            c.gpr[2] = v >> 32 | rng.next() << 32;
            c.code = vec![0x0f, 0x30];
        }
        // LSS, LFS, LGS, LLDT, LTR
        _ => {
            let at = rng.pick(&[4, 2]);
            c.data[8 + at..10 + at].copy_from_slice(&sel.to_le_bytes());
            c.gpr[0] = DATA + 8;
            c.gpr[2] = sel as u64;
            c.code = match rng.below(5) {
                0..=2 => {
                    let mut v = if at == 2 { vec![0x66] } else { vec![] };
                    v.extend([0x0f, rng.pick(&[0xb2, 0xb4, 0xb5]), 0x08]);
                    v
                }
                3 => vec![0x0f, 0x00, 0xd2],
                // QEMU loads a null task register and then aborts.
                _ if sel & 0xfffc == 0 => vec![0x0f, 0x00, 0xd2],
                _ => vec![0x0f, 0x00, 0xda],
            };
        }
    }
}

/// Several instructions, of which only the first may need registers of its own.
fn sequence(rng: &mut Rng, c: &mut Case) {
    let mut code = Vec::new();
    for _ in 0..30 {
        let gpr = c.gpr;
        if rng.one_in(3) {
            sse(rng, c);
        } else {
            let f = rng.pick(INTEGER);
            from_form(rng, c, f, 1);
        }
        if (c.gpr != gpr && !code.is_empty()) || code.len() + c.code.len() > 60 {
            c.gpr = gpr;
            continue;
        }
        code.append(&mut c.code);
    }
    c.code = code;
}

pub fn case(rng: &mut Rng, only: Option<&str>) -> Case {
    let mut c = Case::new(rng);
    let kind = only.map_or_else(|| rng.pick(&["integer", "integer", "integer", "sse", "sse", "string", "branch", "system", "system", "anything"]).to_string(), str::to_string);
    if rng.one_in(5) {
        c.compat(rng);
    }
    match kind.as_str() {
        "integer" => {
            c.kind = "integer";
            let f = rng.pick(INTEGER);
            // PUSH and POP with 0x63 as ARPL and the like are all fine in compatibility mode.
            from_form(rng, &mut c, f, 1);
            if rng.one_in(50) {
                c.rflags |= TF;
            }
        }
        "sse" => {
            c.kind = "sse";
            sse(rng, &mut c);
        }
        "sequence" => {
            c.kind = "sequence";
            sequence(rng, &mut c);
        }
        "string" => {
            c.kind = "string";
            string(rng, &mut c);
        }
        "branch" => {
            c.kind = "branch";
            branch(rng, &mut c);
        }
        "system" => {
            c.kind = "system";
            system(rng, &mut c);
        }
        _ => {
            c.kind = "anything";
            anything(rng, &mut c);
        }
    }
    c
}
