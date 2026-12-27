//! The rasterizer's instructions (RS_INST and RS_IP), which lay out the
//! interpolated colours and texture coordinates in the fragment shader's
//! registers. The R500 packs them differently from the R300 and can also
//! hand over the pixel's position and which face it is on. Fields as in
//! AMD's R3xx 3D register reference and R5xx Acceleration guide.

/// One component of a texture coordinate set.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Coord {
    /// This entry of the vertex's packed texture components.
    Ptr(usize),
    Zero,
    One,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Colour {
    /// Interpolated colour `ptr`, with COL_FMT's constants filled in.
    Interp { ptr: usize, fmt: u32 },
    /// The pixel's window x and y.
    Position,
    /// Red is 1 on back faces.
    Face,
    /// The register keeps its colour, and these components of it become
    /// negative on back faces and positive on front faces.
    Signed(u32),
}

/// The components COL_FMT `fmt` takes from the vertices' colour.
pub(crate) fn interpolated(fmt: u32) -> u32 {
    match fmt {
        0 => 0xf,
        1 | 2 => 0x7,
        4 | 8 => 0x8,
        _ => 0,
    }
}

/// What one instruction writes, each with its register.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Inst {
    pub tex: Option<(usize, [Coord; 4])>,
    pub colour: Option<(usize, Colour)>,
}

/// A draw's rasterizer program.
#[derive(Clone, Default)]
pub(crate) struct Rs {
    pub insts: Vec<Inst>,
    /// The registers it came from, to key pipelines with.
    pub raw: Vec<u32>,
    /// SU_PERF's mode that puts the face in the sign of every colour, from
    /// which Catalyst reads Direct3D's vFace.
    pub face_sign: bool,
}

impl Rs {
    pub fn r300(insts: &[u32], ips: &[u32; 8]) -> Self {
        let decode = |&i: &u32| {
            let ip = ips[(i & 7) as usize];
            let coords = [0, 1, 2, 3].map(|c| match (ip >> (13 + 3 * c)) & 7 {
                s @ 0..=3 => Coord::Ptr((ip & 63) as usize + s as usize),
                5 => Coord::One,
                _ => Coord::Zero,
            });
            let col = ips[((i >> 11) & 7) as usize];
            let colour = Colour::Interp { ptr: ((col >> 6) & 7).min(3) as usize, fmt: (col >> 9) & 15 };
            Inst {
                tex: ((i >> 3) & 7 != 0).then_some((((i >> 6) & 31) as usize, coords)),
                colour: ((i >> 14) & 7 != 0).then_some((((i >> 17) & 31) as usize, colour)),
            }
        };
        Rs { insts: insts.iter().map(decode).collect(), raw: insts.iter().chain(ips).copied().collect(), face_sign: false }
    }

    pub fn r500(insts: &[u32], ips: &[u32; 16], face_sign: bool) -> Self {
        let decode = |&i: &u32| {
            let ip = ips[(i & 15) as usize];
            let coords = [0, 6, 12, 18].map(|s| match (ip >> s) & 63 {
                62 => Coord::Zero,
                63 => Coord::One,
                p => Coord::Ptr(p as usize),
            });
            let col = ips[((i >> 12) & 15) as usize];
            let colour = match (i >> 16) & 3 {
                0 => None,
                1 => Some(Colour::Interp { ptr: ((col >> 24) & 7).min(3) as usize, fmt: (col >> 27) & 15 }),
                2 => Some(Colour::Position),
                _ => Some(Colour::Face),
            };
            Inst { tex: (i & (1 << 4) != 0).then_some((((i >> 5) & 127) as usize, coords)), colour: colour.map(|c| (((i >> 18) & 127) as usize, c)) }
        };
        Rs { insts: insts.iter().map(decode).collect(), raw: insts.iter().chain(ips).copied().collect(), face_sign }
    }

    /// The registers interpolated values end up in, in order.
    pub fn slots(&self) -> Vec<usize> {
        let mut slots: Vec<usize> = Vec::new();
        for i in &self.insts {
            slots.extend(i.tex.map(|t| t.0));
            match i.colour {
                Some((s, Colour::Interp { .. })) => slots.push(s),
                Some((s, _)) => slots.retain(|&x| x != s),
                None => {}
            }
        }
        slots.sort_unstable();
        slots.dedup();
        slots
    }

    /// The registers that depend on the pixel's position or face.
    pub fn specials(&self) -> Vec<(usize, Colour)> {
        let special = |(slot, c)| match c {
            Colour::Interp { fmt, .. } => self.face_sign.then_some((slot, Colour::Signed(interpolated(fmt)))),
            c => Some((slot, c)),
        };
        self.insts.iter().filter_map(|i| i.colour).filter_map(special).collect()
    }
}
