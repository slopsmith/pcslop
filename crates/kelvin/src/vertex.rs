//! Vertex arrays: where attributes are in memory and how they become floats.

use crate::context::{ATTRIBUTES, Assembly, Context, Source, attr};
use crate::methods::*;
use crate::{Dma, Memory, Target};

/// Number formats of SET_VERTEX_DATA_ARRAY_FORMAT.
pub(crate) mod kind {
    /// Bytes / 255, in the order B, G, R, A.
    pub const UB_D3D: u8 = 0;
    /// Shorts / 32767.
    pub const S1: u8 = 1;
    pub const F: u8 = 2;
    /// Bytes / 255, in the order R, G, B, A.
    #[cfg(test)]
    pub const UB_OGL: u8 = 4;
    /// Shorts as they are.
    pub const S32K: u8 = 5;
    /// Signed 11, 11 and 10 bits.
    pub const CMP: u8 = 6;
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub(crate) struct Array {
    pub kind: u8,
    /// Components, 0 if the array is off. 7 is x, y and w.
    pub size: u8,
    pub stride: u16,
    /// The second of the two vertex DMA objects.
    pub second: bool,
    pub offset: u32,
}

impl Array {
    /// Bytes one vertex takes.
    pub fn bytes(&self) -> usize {
        let n = if self.size == 7 { 3 } else { self.size as usize };
        match self.kind {
            _ if n == 0 => 0,
            kind::F => 4 * n,
            kind::S1 | kind::S32K => 2 * n,
            kind::CMP => 4,
            _ => 4,
        }
    }
}

pub(crate) fn arrays(ctx: &Context) -> [Array; ATTRIBUTES] {
    std::array::from_fn(|i| {
        let format = ctx.reg(SET_VERTEX_DATA_ARRAY_FORMAT + 4 * i as u32);
        let offset = ctx.reg(SET_VERTEX_DATA_ARRAY_OFFSET + 4 * i as u32);
        Array {
            kind: (format & 15) as u8,
            size: match format >> 4 & 15 {
                n @ (0..=4 | 7) => n as u8,
                _ => 4,
            },
            stride: (format >> 8) as u16,
            second: offset >> 31 != 0,
            offset: offset & 0x7fff_ffff,
        }
    })
}

/// Words of one INLINE_ARRAY vertex: the enabled attributes, packed.
pub(crate) fn inline_words(arrays: &[Array; ATTRIBUTES]) -> usize {
    arrays.iter().map(|a| a.bytes().div_ceil(4)).sum()
}

pub(crate) fn decode(kind: u8, size: u8, b: &[u8; 16]) -> [f32; 4] {
    let mut v = [0.0, 0.0, 0.0, 1.0];
    let n = if size == 7 { 3 } else { size as usize };
    match kind {
        kind::F => {
            for (i, v) in v.iter_mut().enumerate().take(n) {
                *v = f32::from_le_bytes(b[4 * i..4 * i + 4].try_into().unwrap());
            }
        }
        kind::S1 | kind::S32K => {
            for (i, v) in v.iter_mut().enumerate().take(n) {
                let s = i16::from_le_bytes([b[2 * i], b[2 * i + 1]]) as f32;
                *v = if kind == kind::S1 { (s / 32767.0).max(-1.0) } else { s };
            }
        }
        kind::CMP => {
            let w = i32::from_le_bytes(b[..4].try_into().unwrap());
            v[0] = (w << 21 >> 21) as f32 / 1023.0;
            v[1] = (w << 10 >> 21) as f32 / 1023.0;
            v[2] = (w >> 22) as f32 / 511.0;
        }
        _ => {
            for (i, v) in v.iter_mut().enumerate().take(n) {
                *v = b[i] as f32 / 255.0;
            }
            if kind == kind::UB_D3D {
                v.swap(0, 2);
            }
        }
    }
    if size == 7 {
        v = [v[0], v[1], 0.0, v[2]];
    }
    v
}

/// Reads from a DMA object, zeros beyond its end.
pub(crate) fn read(mem: &mut dyn Memory, dma: &Dma, offset: u32, buf: &mut [u8]) {
    buf.fill(0);
    let n = (dma.limit as u64 + 1).saturating_sub(offset as u64).min(buf.len() as u64) as usize;
    if n == 0 {
        return;
    }
    match dma.target {
        Target::System => mem.read(dma, offset, &mut buf[..n]),
        Target::Vram => {
            let vram = mem.vram();
            let from = (dma.base as usize + offset as usize).min(vram.len());
            let n = n.min(vram.len() - from);
            buf[..n].copy_from_slice(&vram[from..from + n]);
        }
    }
}

pub(crate) type Attributes = [[f32; 4]; ATTRIBUTES];

/// One vertex of INLINE_ARRAY words.
fn unpack(arrays: &[Array; ATTRIBUTES], words: &[u32], v: &mut Attributes) {
    let mut at = 0;
    for (i, array) in arrays.iter().enumerate().filter(|a| a.1.size != 0) {
        let n = array.bytes().div_ceil(4);
        let mut b = [0; 16];
        for (b, w) in b.as_chunks_mut().0.iter_mut().zip(&words[at..at + n]) {
            *b = w.to_le_bytes();
        }
        v[i] = decode(array.kind, array.size, &b);
        at += n;
    }
}

/// One vertex of the arrays in memory.
fn fetch(arrays: &[Array; ATTRIBUTES], dmas: &[Option<Dma>; 2], index: u32, mem: &mut dyn Memory, v: &mut Attributes) {
    for (i, array) in arrays.iter().enumerate().filter(|a| a.1.size != 0) {
        let mut b = [0; 16];
        if let Some(dma) = &dmas[array.second as usize] {
            let at = array.offset as u64 + index as u64 * array.stride as u64;
            read(mem, dma, at.min(u32::MAX as u64) as u32, &mut b[..array.bytes()]);
        }
        v[i] = decode(array.kind, array.size, &b);
    }
}

fn vertex_dmas(ctx: &Context, mem: &mut dyn Memory) -> [Option<Dma>; 2] {
    [SET_CONTEXT_DMA_VERTEX_A, SET_CONTEXT_DMA_VERTEX_B].map(|m| mem.dma(ctx.reg(m)))
}

/// Attributes from arrays keep the value of the last vertex drawn, for later
/// draws without those arrays.
pub(crate) fn carry(ctx: &mut Context, mem: &mut dyn Memory) {
    let a = &ctx.assembly;
    let last = match a.source {
        Source::None | Source::Immediate => return,
        Source::Inline => None,
        _ => match (a.words.last(), a.runs.last()) {
            (Some(&index), _) => Some(index),
            (_, Some(&(start, count))) => Some(start + count - 1),
            _ => return,
        },
    };
    let arrays = arrays(ctx);
    let mut v: Attributes = ctx.attrs.map(|a| a.map(f32::from_bits));
    if let Some(index) = last {
        fetch(&arrays, &vertex_dmas(ctx, mem), index, mem, &mut v);
    } else {
        let stride = inline_words(&arrays);
        let Some(words) = a.words.chunks_exact(stride.max(1)).last() else { return };
        unpack(&arrays, words, &mut v);
    }
    ctx.attrs = v.map(|a| a.map(f32::to_bits));
}

/// The attributes of all vertices of a primitive.
pub(crate) fn assemble(ctx: &Context, mem: &mut dyn Memory, limit: usize) -> Vec<Attributes> {
    let arrays = arrays(ctx);
    let mut current: Attributes = ctx.attrs.map(|a| a.map(f32::from_bits));
    // An element without a position array would never become a vertex.
    current[attr::POSITION][3] = 1.0;
    let a: &Assembly = &ctx.assembly;
    let mut out = Vec::new();
    match a.source {
        Source::None => {}
        Source::Immediate => {
            let stride = 4 * a.touched.count_ones() as usize;
            for words in a.words.chunks_exact(stride).take(limit) {
                let mut v = current;
                let touched = (0..ATTRIBUTES).filter(|i| a.touched & 1 << i != 0);
                for (i, w) in touched.zip(words.as_chunks().0) {
                    v[i] = w.map(f32::from_bits);
                }
                out.push(v);
            }
        }
        Source::Inline => {
            let stride = inline_words(&arrays);
            for words in a.words.chunks_exact(stride.max(1)).take(limit) {
                let mut v = current;
                unpack(&arrays, words, &mut v);
                out.push(v);
            }
        }
        Source::Arrays | Source::Elements => {
            let dmas = vertex_dmas(ctx, mem);
            let runs = a.runs.iter().flat_map(|&(start, count)| start..start + count);
            for index in runs.chain(a.words.iter().copied()).take(limit) {
                let mut v = current;
                fetch(&arrays, &dmas, index, mem, &mut v);
                out.push(v);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_normals_are_eleven_eleven_and_ten_signed_bits() {
        let word = 1023u32 | (0x400 << 11) | (0x1ff << 22);
        let mut b = [0; 16];
        b[..4].copy_from_slice(&word.to_le_bytes());
        let v = decode(kind::CMP, 1, &b);
        assert_eq!(v, [1.0, -1024.0 / 1023.0, 1.0, 1.0]);
    }

    #[test]
    fn d3d_colors_are_blue_first() {
        let mut b = [0; 16];
        b[..4].copy_from_slice(&0x80ff_0033u32.to_le_bytes());
        assert_eq!(decode(kind::UB_D3D, 4, &b), [1.0, 0.0, 0.2, 128.0 / 255.0]);
        assert_eq!(decode(kind::UB_OGL, 4, &b), [0.2, 0.0, 1.0, 128.0 / 255.0]);
    }

    #[test]
    fn missing_components_are_zero_and_w_is_one() {
        let mut b = [0; 16];
        b[..4].copy_from_slice(&2f32.to_le_bytes());
        assert_eq!(decode(kind::F, 1, &b), [2.0, 0.0, 0.0, 1.0]);
    }
}
