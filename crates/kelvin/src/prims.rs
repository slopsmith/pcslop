//! How a run of vertices becomes triangles, lines and points.

use crate::methods::prim;

/// What a polygon or a primitive is drawn as.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub(crate) enum Fill {
    Point,
    Line,
    #[default]
    Solid,
}

impl Fill {
    pub fn from_gl(mode: u32) -> Fill {
        match mode {
            0x1b00 => Fill::Point,
            0x1b01 => Fill::Line,
            _ => Fill::Solid,
        }
    }
}

/// Triangles, with the vertex that gives the color first if shading is flat.
///
/// The chip cuts quads from the first to the third corner. Flat ones are cut
/// the other way, so that both halves have the last corner, whose color counts.
pub(crate) fn triangles(kind: u32, n: u32, flat: bool, first: bool, mut out: impl FnMut([u32; 3])) {
    let mut quad = |v: [u32; 4]| {
        let [a, b, c, d] = v;
        if flat {
            out([d, a, b]);
            out([d, b, c]);
        } else {
            out([a, b, c]);
            out([a, c, d]);
        }
    };
    match kind {
        prim::TRIANGLES => {
            for i in (0..n / 3).map(|i| 3 * i) {
                out(if first { [i, i + 1, i + 2] } else { [i + 2, i, i + 1] });
            }
        }
        prim::TRIANGLE_STRIP => {
            for i in 0..n.saturating_sub(2) {
                out(match (i & 1, first) {
                    (0, true) => [i, i + 1, i + 2],
                    (0, false) => [i + 2, i, i + 1],
                    (_, true) => [i, i + 2, i + 1],
                    (_, false) => [i + 2, i + 1, i],
                });
            }
        }
        prim::TRIANGLE_FAN => {
            for i in 1..n.saturating_sub(1) {
                out(if first { [i, i + 1, 0] } else { [i + 1, 0, i] });
            }
        }
        prim::POLYGON => {
            for i in 1..n.saturating_sub(1) {
                out([0, i, i + 1]);
            }
        }
        prim::QUADS => {
            for i in (0..n / 4).map(|i| 4 * i) {
                quad([i, i + 1, i + 2, i + 3]);
            }
        }
        prim::QUAD_STRIP => {
            for i in (0..(n / 2).saturating_sub(1)).map(|i| 2 * i) {
                quad([i + 2, i, i + 1, i + 3]);
            }
        }
        _ => {}
    }
}

/// A line's ends, or a point twice, with the flat color's vertex and the
/// polygon it belongs to, whose facing decides about culling.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Thin {
    pub ends: [u32; 2],
    pub flat: u32,
    pub polygon: [u32; 3],
}

const NO_POLYGON: [u32; 3] = [0; 3];

/// Lines and points: of those primitives, or of polygons drawn as such.
pub(crate) fn thin(kind: u32, n: u32, first: bool, fill: Fill, mut out: impl FnMut(Thin)) {
    let mut line = |a: u32, b: u32| out(Thin { ends: [a, b], flat: if first { a } else { b }, polygon: NO_POLYGON });
    match kind {
        prim::POINTS => (0..n).for_each(|i| line(i, i)),
        prim::LINES => (0..n / 2).for_each(|i| line(2 * i, 2 * i + 1)),
        prim::LINE_LOOP | prim::LINE_STRIP => {
            (1..n).for_each(|i| line(i - 1, i));
            if kind == prim::LINE_LOOP && n > 2 {
                line(n - 1, 0);
            }
        }
        prim::QUADS => (0..n / 4).for_each(|i| polygon(&[4 * i, 4 * i + 1, 4 * i + 2, 4 * i + 3], 4 * i + 3, fill, &mut out)),
        prim::QUAD_STRIP => (0..(n / 2).saturating_sub(1)).for_each(|i| {
            polygon(&[2 * i, 2 * i + 1, 2 * i + 3, 2 * i + 2], 2 * i + 3, fill, &mut out);
        }),
        prim::POLYGON if n > 2 => polygon(&(0..n).collect::<Vec<_>>(), 0, fill, &mut out),
        // The side between the first two corners comes last.
        _ => triangles(kind, n, true, first, |t| {
            let v = if first { [t[1], t[2], t[0]] } else { [t[2], t[0], t[1]] };
            polygon(&v, t[0], fill, &mut out)
        }),
    }
}

fn polygon(v: &[u32], flat: u32, fill: Fill, out: &mut impl FnMut(Thin)) {
    let polygon = [v[0], v[1], v[2]];
    for (i, &a) in v.iter().enumerate() {
        let b = if fill == Fill::Point { a } else { v[(i + 1) % v.len()] };
        out(Thin { ends: [a, b], flat, polygon });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(kind: u32, n: u32, first: bool) -> Vec<[u32; 3]> {
        let mut out = Vec::new();
        triangles(kind, n, true, first, |t| out.push(t));
        out
    }

    #[test]
    fn odd_strip_triangles_keep_the_winding() {
        assert_eq!(list(prim::TRIANGLE_STRIP, 4, true), [[0, 1, 2], [1, 3, 2]]);
        assert_eq!(list(prim::TRIANGLE_STRIP, 4, false), [[2, 0, 1], [3, 2, 1]]);
    }

    #[test]
    fn unfinished_primitives_are_dropped() {
        assert_eq!(list(prim::TRIANGLES, 5, true).len(), 1);
        assert_eq!(list(prim::QUADS, 7, true).len(), 2);
        assert_eq!(list(prim::QUAD_STRIP, 5, true).len(), 2);
        assert!(list(prim::TRIANGLE_STRIP, 2, true).is_empty());
    }

    #[test]
    fn a_quad_outline_has_no_diagonal() {
        let mut lines = Vec::new();
        thin(prim::QUADS, 4, false, Fill::Line, |t| lines.push(t.ends));
        assert_eq!(lines, [[0, 1], [1, 2], [2, 3], [3, 0]]);
    }
}
