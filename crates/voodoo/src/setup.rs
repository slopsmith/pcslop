//! The triangle setup unit: turns floating point vertices into start values
//! and gradients.
//!
//! Ported from MAME's `voodoo_2.cpp`, by Aaron Giles (BSD-3-Clause).

use snapshot::{Reader, Result, Snap, Writer};

use crate::engine::Engine;
use crate::regs::*;

pub(crate) mod field {
    pub const X: usize = 0;
    pub const Y: usize = 1;
    pub const R: usize = 2;
    pub const G: usize = 3;
    pub const B: usize = 4;
    pub const A: usize = 5;
    pub const Z: usize = 6;
    pub const WB: usize = 7;
    pub const W0: usize = 8;
    pub const S0: usize = 9;
    pub const T0: usize = 10;
    pub const W1: usize = 11;
    pub const S1: usize = 12;
    pub const T1: usize = 13;
}
use field::*;

pub(crate) const FIELDS: usize = 14;
pub(crate) type Vertex = [f32; FIELDS];

#[derive(Default)]
pub(crate) struct Setup {
    vertices: [Vertex; 3],
    /// Vertices since the strip or fan began.
    count: u32,
}

impl Snap for Setup {
    const SCHEMA: u64 = snapshot::fnv(b"voodoo setup unit");
    fn save(&self, w: &mut Writer) {
        w.put(&self.vertices.map(|v| v.map(f32::to_bits)));
        w.put(&self.count);
    }
    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        let mut bits = [[0u32; FIELDS]; 3];
        r.get(&mut bits)?;
        self.vertices = bits.map(|v| v.map(f32::from_bits));
        r.get(&mut self.count)
    }
}

impl Engine {
    fn register_vertex(&self) -> Vertex {
        std::array::from_fn(|n| f32::from_bits(self.regs[if n < R { S_VX + n } else { S_RED + n - R }]))
    }

    pub(crate) fn setup_begin(&mut self) {
        self.first_vertex(self.register_vertex());
    }

    pub(crate) fn setup_draw(&mut self) {
        self.next_vertex(self.register_vertex());
    }

    /// Starts a strip or fan.
    pub(crate) fn first_vertex(&mut self, v: Vertex) {
        self.setup.vertices = [v; 3];
        self.setup.count = 1;
    }

    /// Adds a vertex, and draws the triangle it completes.
    pub(crate) fn next_vertex(&mut self, v: Vertex) {
        let s = &mut self.setup;
        if !bit(self.regs[S_SETUP_MODE], 16) {
            s.vertices[0] = s.vertices[1];
        }
        s.vertices[1] = s.vertices[2];
        s.vertices[2] = v;
        s.count = s.count.wrapping_add(1);
        if s.count >= 3 {
            self.setup_triangle();
        }
    }

    fn setup_triangle(&mut self) {
        let mode = self.regs[S_SETUP_MODE];
        let snap = |v: f32| (v * 16.0) as i32 as f32 / 16.0;
        let v = self.setup.vertices.map(|mut v| {
            (v[X], v[Y]) = (snap(v[X]), snap(v[Y]));
            v
        });
        let (ab, ac) = (|f: usize| v[0][f] - v[1][f], |f: usize| v[0][f] - v[2][f]);
        let area = ab(X) * ac(Y) - ac(X) * ab(Y);
        if area == 0.0 {
            return;
        }
        if bit(mode, 17) {
            let strip = !bit(mode, 16) && !bit(mode, 19);
            let flipped = strip && (self.setup.count - 3) & 1 != 0;
            if (area < 0.0) == (bit(mode, 18) != flipped) {
                return;
            }
        }
        for (n, v) in v.iter().enumerate() {
            self.regs[VERTEX_AX + n * 2] = (v[X] * 16.0) as i32 as u32;
            self.regs[VERTEX_AY + n * 2] = (v[Y] * 16.0) as i32 as u32;
        }

        let gradient = |f: usize, scale: f32| {
            let k = scale / area;
            [v[0][f] * scale, (ab(f) * ac(Y) - ac(f) * ab(Y)) * k, (ac(f) * ab(X) - ab(f) * ac(X)) * k]
        };
        for (on, field, reg) in [(0, R, START_R), (0, G, START_G), (0, B, START_B), (1, A, START_A), (2, Z, START_Z)] {
            if bit(mode, on) {
                for (n, v) in gradient(field, 4096.0).into_iter().enumerate() {
                    self.regs[reg + n * (DR_DX - START_R)] = v as i32 as u32;
                }
            }
        }
        const TMUS: u32 = CHIP_TMU0 | CHIP_TMU1;
        for (on, chips, field, axis) in [
            (3, CHIP_FBI | TMUS, WB, 2),
            (4, TMUS, W0, 2),
            (5, TMUS, S0, 0),
            (5, TMUS, T0, 1),
            (6, CHIP_TMU1, W1, 2),
            (7, CHIP_TMU1, S1, 0),
            (7, CHIP_TMU1, T1, 1),
        ] {
            if bit(mode, on) {
                for (n, v) in gradient(field, 65536.0 * 65536.0).into_iter().enumerate() {
                    self.set_coord(chips, axis, n, v as i64);
                }
            }
        }
        self.triangle();
    }
}
