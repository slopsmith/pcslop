//! The fragment program of a draw, for either generation's shader unit.

use super::us::{self, Output, Quad};
use super::us500;
use super::{V4, msl, us500_msl};

pub(crate) enum Shader {
    R300(us::Program),
    R500(us500::Program),
}

impl Shader {
    pub fn run(&self, q: &mut Quad<'_>, cover: [bool; 4], log: Option<(usize, &mut Vec<String>)>) -> Output {
        match self {
            Shader::R300(p) => p.run(q, false, log),
            Shader::R500(p) => p.run(q, cover, log),
        }
    }

    /// The render targets the program writes, one bit each.
    pub fn targets(&self) -> u32 {
        match self {
            Shader::R300(p) => p.targets(),
            Shader::R500(p) => p.targets(),
        }
    }

    /// The words that tell its Metal code apart from any other program's.
    pub fn key(&self) -> Vec<u32> {
        match self {
            Shader::R300(p) => p.key(),
            Shader::R500(p) => p.key(),
        }
    }

    /// Declares the registers the Metal code uses, zeroed.
    pub fn msl_temps(&self, slots: usize) -> String {
        let n = match self {
            Shader::R300(_) => 32,
            Shader::R500(p) => p.temps_used().max(slots),
        };
        format!("    float4 t[{n}];\n    for (uint i = 0; i < {n}; i++) t[i] = float4(0);\n")
    }

    pub fn msl(&self) -> String {
        match self {
            Shader::R300(p) => msl::body(p),
            Shader::R500(p) => us500_msl::body(p),
        }
    }

    /// The vectors the Metal code reads from its constant buffer.
    pub fn msl_consts(&self) -> Vec<V4> {
        match self {
            Shader::R300(_) => Vec::new(),
            Shader::R500(p) => us500_msl::consts(p),
        }
    }
}
