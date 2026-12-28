//! Metal shaders for a draw's state: straight-line code from vertex programs,
//! texture shader stages, combiners and framebuffer state, around the parts
//! in msl/*.metal. The meaning is that of vp.rs, vs.rs, ps.rs and target.rs.

use std::fmt::Write;

use crate::context::ATTRIBUTES;
use crate::ps::{shares_target, PsState, Sampled, Stage, mode, reg};
use crate::target::{DITHER, RopState, WindowClip, Zeta};
use crate::texture::{Shape, Texel};
use crate::vertex::kind;
use crate::vp::{Bank, Dest, Ilu, Instr, Mac, Src};
use crate::vs::VsState;

const COMMON: &str = include_str!("msl/common.metal");
const VERTEX: &str = include_str!("msl/vertex.metal");
const PIXEL: &str = include_str!("msl/pixel.metal");

pub(crate) fn textures() -> String {
    format!("{COMMON}{}", include_str!("msl/textures.metal"))
}

pub(crate) fn kernels() -> String {
    format!("{COMMON}{}", include_str!("msl/kernels.metal"))
}

/// How one attribute is read. A size of 0 takes the current value.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub(crate) struct Input {
    pub kind: u8,
    pub size: u8,
    pub aligned: bool,
    /// From the arena instead of VRAM.
    pub arena: bool,
}

/// What selects a vertex function.
#[derive(Clone, PartialEq, Eq, Hash, Debug, Default)]
pub(crate) struct VertexKey {
    pub state: VsState,
    /// A number for the program, 0 for the fixed function.
    pub program: u32,
    pub inputs: [Input; ATTRIBUTES],
    pub depth_clip: bool,
    /// Draws lines and points from a list.
    pub thin: Option<Thin>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub(crate) struct Thin {
    /// They are parts of polygons.
    pub polygons: bool,
    pub flat: bool,
    pub sprite: bool,
}

fn list(v: impl IntoIterator<Item = impl Into<u32>>) -> String {
    v.into_iter().map(|v| v.into().to_string()).collect::<Vec<_>>().join(", ")
}

/// The attributes vertex processing reads.
pub(crate) fn attributes_read(state: &VsState, program: &[Instr]) -> u16 {
    if !state.program {
        return 0xffff;
    }
    program.iter().flat_map(|i| [i.a, i.b, i.c]).fold(0, |all, s| if let Bank::V(n) = s.bank { all | 1 << n } else { all })
}

pub(crate) fn vertex(key: &VertexKey, instructions: &[Instr]) -> String {
    let s = &key.state;
    let ff = &s.ff;
    let thin = key.thin.unwrap_or_default();
    let mut out = String::from(COMMON);
    let mut flag = |name: &str, on: bool| writeln!(out, "constant bool {name} = {on};").unwrap();
    flag("SPECULAR", s.specular);
    flag("SEPARATE_SPECULAR", s.separate_specular);
    flag("SPECULAR_ALPHA", s.specular_alpha);
    flag("POINT_PARAMS", s.point_params);
    flag("TWO_SIDE", s.two_side);
    flag("LAST_WEIGHT", ff.last_weight);
    flag("NORMALIZE", ff.normalize);
    flag("LOCAL_EYE", ff.local_eye);
    flag("LIGHTING", ff.lighting);
    flag("INFINITE_VIEWER", ff.infinite_viewer);
    flag("POLYGONS", thin.polygons);
    flag("FLAT", thin.flat);
    flag("POINT_SPRITE", thin.sprite);
    write!(
        out,
        "constant uint MATRICES = {};
constant uint FOGGEN = {};
constant uint MATERIALS[8] = {{{}}};
constant uint LIGHTS[8] = {{{}}};
constant uint TEXGEN[16] = {{{}}};
constant bool TEXTURE_MATRIX[4] = {{{}}};
#define THIN {}
#define DEPTH_CLIP {}
",
        ff.matrices,
        ff.foggen,
        list(ff.materials),
        list(ff.lights),
        list(ff.texgen.into_iter().flatten()),
        list(ff.texture_matrix),
        key.thin.is_some() as u32,
        key.depth_clip as u32,
    )
    .unwrap();
    out.push_str(VERTEX);
    out.push_str("\nstatic Raw shade_vertex(thread const Vertices &in, uint index) {\n    float4 v[16];\n");
    let read = attributes_read(s, instructions);
    for (i, input) in key.inputs.iter().enumerate().filter(|(i, _)| read & 1 << i != 0) {
        if input.size == 0 {
            writeln!(out, "    v[{i}] = in.attrs[{i}];").unwrap();
            continue;
        }
        let kind = if input.kind > kind::CMP { kind::UB_D3D } else { input.kind };
        let memory = if input.arena { "arena" } else { "vram" };
        writeln!(out, "    v[{i}] = fetch<{kind}, {}, {}>(in.{memory}, in.u.arrays[{i}], index);", input.size, input.aligned).unwrap();
    }
    if s.program {
        program(&mut out, instructions);
    } else {
        out.push_str("    return fixed_function(in, v);\n");
    }
    out.push_str("}\n");
    out
}

const AXES: [char; 4] = ['x', 'y', 'z', 'w'];

fn axes(mask: u8) -> String {
    (0..4).filter(|i| mask & 1 << i != 0).map(|i| AXES[i]).collect()
}

fn source(s: &Src) -> String {
    let bank = match s.bank {
        Bank::R(n) => format!("r{}", n.min(12)),
        Bank::V(n) => format!("v[{n}]"),
        Bank::C(n, true) => format!("constant_at(c, {n} + a0)"),
        Bank::C(n, false) if (n as usize) < crate::context::CONSTANTS => format!("c[{n}]"),
        Bank::C(..) => "float4(0.0)".into(),
    };
    let swizzle: String = s.swizzle.iter().map(|&c| AXES[c as usize]).collect();
    format!("{}{bank}.{swizzle}", if s.negate { "-" } else { "" })
}

/// A program's body. The position is register 12, as it can be read back.
fn program(out: &mut String, program: &[Instr]) {
    let writes_constants = program.iter().any(|i| matches!(i.dest, Some((Dest::Constant(_), ..))));
    if writes_constants {
        out.push_str("    float4 c[192];\n    for (uint i = 0; i < 192; i++) c[i] = in.c[i];\n");
    } else {
        out.push_str("    constant float4 *c = in.c;\n");
    }
    for r in 0..12 {
        writeln!(out, "    float4 r{r} = 0.0;").unwrap();
    }
    out.push_str("    float4 r12 = float4(0.0, 0.0, 0.0, 1.0);\n");
    for o in 1..crate::vp::out::COUNT {
        writeln!(out, "    float4 o{o} = float4(0.0, 0.0, 0.0, 1.0);").unwrap();
    }
    out.push_str("    int a0 = 0;\n    float4 m = 0.0, n = 0.0;\n");
    for i in program {
        let (a, b, c) = (source(&i.a), source(&i.b), source(&i.c));
        let mac = match i.mac {
            Mac::Nop | Mac::Arl => None,
            Mac::Mov => Some(a.clone()),
            Mac::Mul => Some(format!("mul({a}, {b})")),
            Mac::Add => Some(format!("{a} + {c}")),
            Mac::Mad => Some(format!("mul({a}, {b}) + {c}")),
            Mac::Dp3 => Some(format!("float4(dot3({a}, {b}))")),
            Mac::Dph => Some(format!("float4(dot3({a}, {b}) + ({b}).w)")),
            Mac::Dp4 => Some(format!("float4(dot4({a}, {b}))")),
            Mac::Dst => Some(format!("float4(1.0, mul(({a}).y, ({b}).y), ({a}).z, ({b}).w)")),
            Mac::Min => Some(format!("select({b}, {a}, {a} < {b})")),
            Mac::Max => Some(format!("select({b}, {a}, {a} >= {b})")),
            Mac::Slt => Some(format!("float4({a} < {b})")),
            Mac::Sge => Some(format!("float4({a} >= {b})")),
        };
        let ilu = match i.ilu {
            Ilu::Nop => None,
            Ilu::Mov => Some(c),
            Ilu::Lit => Some(format!("ilu_lit({c})")),
            op => Some(format!(
                "ilu_{}(({c}).x)",
                match op {
                    Ilu::Rcp => "rcp",
                    Ilu::Rcc => "rcc",
                    Ilu::Rsq => "rsq",
                    Ilu::Exp => "exp",
                    _ => "log",
                }
            )),
        };
        for (to, value) in [("m", mac), ("n", ilu)] {
            if let Some(value) = value {
                writeln!(out, "    {to} = {value};").unwrap();
            }
        }
        if i.mac == Mac::Arl {
            writeln!(out, "    a0 = int(floor(({a}).x + 0.001));").unwrap();
        }
        for ((to, mask), from) in [(i.mac_temp, "m"), (i.ilu_temp, "n")] {
            if mask != 0 {
                let axes = axes(mask);
                writeln!(out, "    r{}.{axes} = {from}.{axes};", to.min(12)).unwrap();
            }
        }
        if let Some((dest, mask, from_ilu)) = i.dest {
            let from = if from_ilu { "n" } else { "m" };
            let axes = axes(mask);
            match dest {
                Dest::Constant(n) if (n as usize) < crate::context::CONSTANTS => writeln!(out, "    c[{n}].{axes} = {from}.{axes};"),
                Dest::Output(0) => writeln!(out, "    r12.{axes} = {from}.{axes};"),
                Dest::Output(5) => writeln!(out, "    o5 = float4({from}.{});", AXES[mask.trailing_zeros() as usize]),
                Dest::Output(n) if (n as usize) < crate::vp::out::COUNT => writeln!(out, "    o{n}.{axes} = {from}.{axes};"),
                _ => Ok(()),
            }
            .unwrap();
        }
    }
    out.push_str(
        "    Raw o;
    o.pos = float4(r12.xyz, away_from_zero(r12.w));
    o.d0 = o3;
    o.d1 = o4;
    o.b0 = o7;
    o.b1 = o8;
    o.fog = o5.x;
    o.point = o6.x;
    o.t[0] = o9;
    o.t[1] = o10;
    o.t[2] = o11;
    o.t[3] = o12;
    return o;
",
    );
}

/// How a fragment function reaches the framebuffer.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) enum Access {
    /// Color and zeta are attachments of the render pass.
    Tile,
    /// The shader reads and writes VRAM.
    Memory { swizzled: bool },
}

/// What selects a fragment function.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub(crate) struct FragmentKey {
    pub ps: PsState,
    pub rop: RopState,
    pub access: Access,
    pub flat: bool,
    pub perspective: bool,
    /// The facing comes from the vertex function.
    pub thin: bool,
}

/// The texture functions a fragment function calls.
pub(crate) fn linked(ps: &PsState) -> Vec<&'static str> {
    let mut names: Vec<_> = ps.stages.iter().filter_map(|s| s.unit.as_ref()).map(texture_function).collect();
    names.sort();
    names.dedup();
    names
}

fn texture_function(u: &Sampled) -> &'static str {
    match (u.shape, u.border) {
        _ if u.depth => "tex_shadow",
        (Shape::Cube, _) => "tex_cube",
        (Shape::Volume, false) => "tex_volume",
        (Shape::Volume, true) => "tex_volume_border",
        _ if u.kernel != 0 => "tex_convolve",
        (Shape::Flat, false) => "tex_flat",
        (Shape::Flat, true) => "tex_flat_border",
    }
}

pub(crate) fn fragment(key: &FragmentKey) -> String {
    let (ps, rop) = (&key.ps, &key.rop);
    let mut out = String::from(COMMON);
    writeln!(out, "constant uint FOG = {};", ps.fog as u8).unwrap();
    let look = if key.perspective { "center_perspective" } else { "center_no_perspective" };
    writeln!(out, "#define LOOK {look}\n#define COLOR_LOOK {}", if key.flat { "flat" } else { look }).unwrap();
    out.push_str(PIXEL);
    if rop.dither {
        let rows = format!("{DITHER:?}").replace('[', "{").replace(']', "}");
        writeln!(out, "constant ushort DITHER[2][7][16] = {rows};").unwrap();
    }
    let color_bytes = rop.color_format.bytes();
    let zeta_bytes = rop.zeta_format.bytes();
    let writes_color = rop.color_mask != 0;
    let tile = matches!(key.access, Access::Tile);
    let whole = rop.color_format.write_mask(rop.color_mask) | rop.color_format.padding().0 == full(color_bytes);
    // An attachment keeps its value where stencil alone changes only if the
    // shader hands it back.
    let reads_color = writes_color && (rop.blend.is_some() || rop.logic.is_some() || !whole || tile && rop.stencil.is_some());
    let (color_in, zeta_in);
    match key.access {
        Access::Tile => {
            color_in = if reads_color { ", uint old_color [[color(0)]]" } else { "" };
            zeta_in = if rop.reads_zeta() { ", uint old_zeta [[color(1)]]" } else { "" };
            out.push_str("struct Out {\n");
            if writes_color {
                out.push_str("    uint color [[color(0)]];\n");
            }
            if rop.writes_zeta() {
                out.push_str("    uint zeta [[color(1)]];\n");
            }
            out.push_str("};\n");
        }
        Access::Memory { .. } => {
            color_in = ", device uchar *vram [[buffer(0), raster_order_group(0)]]";
            zeta_in = "";
        }
    }
    let returns = tile && (writes_color || rop.writes_zeta());
    writeln!(
        out,
        "fragment {} fs(Fragment in [[stage_in]], bool facing [[front_facing]]{color_in}{zeta_in},
        constant PsValues &p [[buffer(1)]], constant RopValues &rop [[buffer(2)]], constant PixelUniforms &u [[buffer(3)]],
        const device uchar *units [[buffer(4)]], device atomic_uint *passed [[buffer(5)]]) {{
    uint2 xy = uint2(in.pos.xy);",
        if returns { "Out" } else { "void" }
    )
    .unwrap();
    if returns {
        out.push_str("    Out o;\n");
        if writes_color {
            writeln!(out, "    o.color = {};", if reads_color { "old_color" } else { "0" }).unwrap();
        }
        if rop.writes_zeta() {
            out.push_str("    o.zeta = old_zeta;\n");
        }
    }
    let done = if returns { "return o;" } else { "return;" };
    writeln!(out, "    bool front = {};", if key.thin { "in.face > 0.5" } else { "facing" }).unwrap();
    out.push_str("    bool live = true;\n");
    if rop.window_clip != WindowClip::Open {
        writeln!(
            out,
            "    bool hit = false;
    for (uint i = 0; i < 8; i++) hit = hit || (all(xy >= rop.windows[i].xy) && all(xy < rop.windows[i].zw));
    live = hit == {};",
            rop.window_clip == WindowClip::Inside
        )
        .unwrap();
    }
    let [w, h] = rop.samples;
    if rop.stipple && !key.thin {
        writeln!(out, "    live = live && stippled(rop, xy / uint2({w}, {h}));").unwrap();
    }
    if rop.sample_mask || rop.alpha_coverage {
        writeln!(out, "    uint sample = xy.x % {w} + xy.y % {h} * {w}, block = (xy.x / {w} & 1) + (xy.y / {h} & 1) * 2;").unwrap();
    }
    if rop.sample_mask {
        out.push_str("    live = live && (rop.sample_mask >> (4 * block + sample) & 1) != 0;\n");
    }
    if let Access::Memory { swizzled } = key.access {
        if writes_color {
            writeln!(out, "    uint color_at = place<{color_bytes}, {swizzled}>(u.color, xy);\n    live = live && color_at != ~0u;").unwrap();
        }
        if rop.reads_zeta() {
            writeln!(out, "    uint zeta_at = place<{zeta_bytes}, {swizzled}>(u.zeta, xy);\n    live = live && zeta_at != ~0u;").unwrap();
            writeln!(out, "    uint old_zeta = live ? load<{zeta_bytes}>(vram, zeta_at) : 0;").unwrap();
        }
    }
    let early = ps.depth_stage().is_none();
    if !early {
        pixel(&mut out, ps);
    }
    depth(&mut out, rop, early);

    // Without a stencil operation nothing happens where depth fails, so a
    // block of four pixels that all fail need not be shaded.
    if rop.stencil.is_none() {
        writeln!(out, "    live = live && passes;\n    if (!quad_any(live)) {{ discard_fragment(); {done} }}").unwrap();
    }
    if early {
        pixel(&mut out, ps);
    }
    if rop.alpha_coverage {
        let n = w * h;
        writeln!(
            out,
            "    constexpr uint ranks[4] = {{0, 2, 3, 1}};
    live = live && uint(clamp(c.w, 0.0, 1.0) * {}.0 + 0.5) > ({} - sample) * 4 + ranks[block];",
            4 * n,
            n - 1
        )
        .unwrap();
    }
    if ps.yuv != 0 {
        writeln!(out, "    c.xyz = from_yuv(c.xyz, {});", ps.yuv == 1).unwrap();
    }
    if rop.alpha_opaque {
        out.push_str("    c.w = 1.0;\n");
    }
    writeln!(out, "    if (!live) {{ discard_fragment(); {done} }}").unwrap();

    let memory = !tile;
    if rop.writes_zeta() {
        let zeta = if rop.zeta_format == Zeta::Z16 { "new_z" } else { "new_z << 8 | new_s" };
        if memory {
            writeln!(out, "    store<{zeta_bytes}>(vram, zeta_at, {zeta});").unwrap();
        } else {
            writeln!(out, "    o.zeta = {zeta};").unwrap();
        }
    }
    if rop.stencil.is_some() {
        writeln!(out, "    if (!goes_on) {{ {done} }}").unwrap();
    }
    if rop.count {
        out.push_str("    atomic_fetch_add_explicit(passed, 1, memory_order_relaxed);\n");
    }
    if writes_color {
        if memory && reads_color {
            writeln!(out, "    uint old_color = load<{color_bytes}>(vram, color_at);").unwrap();
        }
        color_output(&mut out, rop, reads_color);
        if memory {
            writeln!(out, "    store<{color_bytes}>(vram, color_at, value);").unwrap();
        } else {
            out.push_str("    o.color = value;\n");
        }
    }
    writeln!(out, "    {done}\n}}").unwrap();
    out
}

fn full(bytes: usize) -> u32 {
    (!0u32) >> (32 - 8 * bytes)
}

/// `passes`, `goes_on`, `new_z` and `new_s` from the depth and stencil state.
fn depth(out: &mut String, rop: &RopState, interpolated: bool) {
    out.push_str(if !interpolated {
        "    float z = new_depth, slope_of = 0.0;\n"
    } else if rop.w_buffer {
        "    float z = 1.0 / in.pos.w, slope_of = in.pos.w;\n"
    } else {
        "    float z = in.pos.z * u.depth_scale, slope_of = z;\n"
    });
    out.push_str("    if (rop.offset_scale != 0.0 || rop.offset_bias != 0.0) {\n        float slope = max(abs(dfdx(slope_of)), abs(dfdy(slope_of)));\n");
    out.push_str(if rop.w_buffer {
        "        z += rop.offset_bias + rop.offset_scale * slope * z * z;\n    }\n"
    } else {
        "        z += rop.offset_bias + rop.offset_scale * slope;\n    }\n"
    });
    if rop.depth_clamp {
        out.push_str("    z = max(min(z, rop.clip_max), rop.clip_min);\n");
    } else {
        out.push_str("    live = live && z >= rop.clip_min && z <= rop.clip_max;\n");
    }
    out.push_str("    bool passes = true;\n");
    if !rop.reads_zeta() {
        return;
    }
    let (old_z, encoded) = match (rop.zeta_format, rop.depth_float) {
        (Zeta::Z16, false) => ("old_zeta", "uint(clamp(z, 0.0, 65535.0))"),
        (Zeta::Z16, true) => ("old_zeta", "encode_z16_float(z)"),
        (_, false) => ("old_zeta >> 8", "uint(clamp(z, 0.0, 16777215.0))"),
        (_, true) => ("old_zeta >> 8", "encode_z24_float(z)"),
    };
    writeln!(out, "    uint old_z = {old_z}, drawn_z = {encoded}, new_z = old_z;").unwrap();
    if let Some(f) = rop.depth_func {
        writeln!(out, "    passes = compare({f}, drawn_z, old_z);").unwrap();
    }
    out.push_str("    bool goes_on = passes;\n");
    if rop.zeta_format == Zeta::Z24s8 {
        out.push_str("    uint new_s = old_zeta & 255;\n");
    }
    if let Some(s) = &rop.stencil {
        writeln!(
            out,
            "    bool lets = compare({}, rop.reference & rop.stencil_mask, new_s & rop.stencil_mask);
    goes_on = goes_on && lets;
    uint changed = !lets ? apply_stencil({}, new_s, rop.reference)
        : !passes ? apply_stencil({}, new_s, rop.reference) : apply_stencil({}, new_s, rop.reference);
    new_s = (new_s & ~rop.stencil_write) | (changed & rop.stencil_write);",
            s.func, s.fail, s.zfail, s.zpass
        )
        .unwrap();
    }
    if rop.depth_write {
        out.push_str("    if (goes_on) new_z = drawn_z;\n");
    }
}

/// `value` from `c`, the fragment's color.
fn color_output(out: &mut String, rop: &RopState, reads: bool) {
    let format = rop.color_format;
    if let Some((s, d, equation)) = rop.blend {
        let unpacked = format.fields().map(|(at, n)| match n {
            0 => "1.0".to_string(),
            8 => format!("float(old_color >> {at} & 255) / 255.0"),
            n => format!("unpack_small<{n}>(old_color >> {at})"),
        });
        writeln!(out, "    c = clamp(c, 0.0, 1.0);\n    float4 dst = float4({});", unpacked.join(", ")).unwrap();
        let (a, b) = (format!("c * {}", factor(s)), format!("dst * {}", factor(d)));
        let blended = match equation {
            1 => format!("{a} - {b}"),
            2 => format!("{b} - {a}"),
            3 => "min(c, dst)".into(),
            4 => "max(c, dst)".into(),
            5 => "dst - signed_bytes(c)".into(),
            6 => "dst + signed_bytes(c)".into(),
            _ => format!("{a} + {b}"),
        };
        if rop.dither {
            let f = if equation < 3 { factor(s) } else { "1.0" };
            writeln!(out, "    float4 dithered = float4({f});").unwrap();
        }
        writeln!(out, "    c = {blended};").unwrap();
    }
    let mut parts = vec![format!("{}u", format.padding().1)];
    for (axis, (at, n)) in AXES.iter().zip(format.fields()) {
        match n {
            0 => {}
            _ if rop.dither => {
                let factor = if rop.blend.is_some() { format!("dithered.{axis}") } else { "1.0".into() };
                parts.push(format!("dither<{n}, {}>(c.{axis}, {factor}, xy, DITHER[{}]) << {at}", rop.blend.is_some(), (*axis == 'y') as u8));
            }
            _ => parts.push(format!("uint(clamp(c.{axis}, 0.0, 1.0) * 255.0 + 0.5) >> {} << {at}", 8 - n)),
        }
    }
    writeln!(out, "    uint value = {};", parts.join(" | ")).unwrap();
    if let Some(op) = rop.logic {
        let value = match op {
            0 => "0",
            1 => "value & old_color",
            2 => "value & ~old_color",
            3 => "value",
            4 => "~value & old_color",
            5 => "old_color",
            6 => "value ^ old_color",
            7 => "value | old_color",
            8 => "~(value | old_color)",
            9 => "~(value ^ old_color)",
            10 => "~old_color",
            11 => "value | ~old_color",
            12 => "~value",
            13 => "~value | old_color",
            14 => "~(value & old_color)",
            _ => "~0u",
        };
        let (padding, filling) = format.padding();
        writeln!(out, "    value = (({value}) & {}u) | {filling}u;", !padding).unwrap();
    }
    let mask = format.write_mask(rop.color_mask) | format.padding().0;
    if reads {
        writeln!(out, "    value = (old_color & {}u) | (value & {mask}u);", full(format.bytes()) & !mask).unwrap();
    }
}

fn factor(f: u8) -> &'static str {
    match f {
        0 => "0.0",
        2 => "c",
        3 => "(1.0 - c)",
        4 => "c.w",
        5 => "(1.0 - c.w)",
        6 => "dst.w",
        7 => "(1.0 - dst.w)",
        8 => "dst",
        9 => "(1.0 - dst)",
        10 => "float4(float3(min(c.w, 1.0 - dst.w)), 1.0)",
        11 => "rop.blend_color",
        12 => "(1.0 - rop.blend_color)",
        13 => "rop.blend_color.w",
        14 => "(1.0 - rop.blend_color.w)",
        _ => "1.0",
    }
}

/// `c`, the color after texture shaders and combiners; clears `live` where
/// the pixel is killed.
fn pixel(out: &mut String, ps: &PsState) {
    let side = if ps.two_side { ["front ? in.d0 : in.b0", "front ? in.d1 : in.b1"] } else { ["in.d0", "in.d1"] };
    writeln!(out, "    float4 v0 = {}, v1 = {};", side[0], side[1]).unwrap();
    for (i, s) in ps.stages.iter().enumerate() {
        stage(out, ps, i, s);
    }
    combiners(out, ps);
    if ps.alpha_func != 7 {
        writeln!(out, "    live = live && compare({}, rint(clamp(c.w, 0.0, 1.0) * 255.0), p.alpha_ref);", ps.alpha_func).unwrap();
    }
}

fn is_dot(mode: u8) -> bool {
    matches!(mode, mode::DOT_ST..=mode::DOT_STR_CUBE | mode::DOT_PRODUCT | mode::DOT_REFLECT_CONST)
}

fn stage(out: &mut String, ps: &PsState, i: usize, s: &Stage) {
    let raw = |n: usize| if ps.stages[n].unit.is_some_and(|u| u.signed != 0) { format!("raw{n}") } else { format!("t{n}") };
    let from = raw(s.input as usize);
    if is_dot(s.mode) {
        writeln!(out, "    float dot{i} = dot(in.t{i}.xyz, map_dot({}, {from}));", s.mapping).unwrap();
    }
    let dots = |n: usize| if is_dot(ps.stages[n].mode) { format!("dot{n}") } else { "0.0".into() };
    let at = match s.mode {
        mode::NONE => return writeln!(out, "    float4 t{i} = float4(0.0, 0.0, 0.0, 1.0);").unwrap(),
        mode::PASS_THROUGH => return writeln!(out, "    float4 t{i} = clamp(in.t{i}, 0.0, 1.0);").unwrap(),
        mode::CLIP_PLANE => {
            for (n, axis) in AXES.iter().enumerate() {
                let kills = if s.compare & 1 << n != 0 { ">=" } else { "<" };
                writeln!(out, "    live = live && !(in.t{i}.{axis} {kills} 0.0);").unwrap();
            }
            return writeln!(out, "    float4 t{i} = 0.0;").unwrap();
        }
        mode::PROJECT_2D => format!("float3(in.t{i}.xy / in.t{i}.w, 0.0)"),
        mode::PROJECT_3D => format!("in.t{i}.xyz / in.t{i}.w"),
        mode::CUBE => format!("in.t{i}.xyz"),
        mode::BUMP | mode::BUMP_LUMINANCE => {
            writeln!(out, "    float2 bump{i} = sign3({from}.xyz).zy;").unwrap();
            format!("float3(in.t{i}.xy + p.bump[{i}].xy * bump{i}.x + p.bump[{i}].zw * bump{i}.y, in.t{i}.z)")
        }
        mode::DOT_ST if i > 0 => format!("float3({}, {}, 0.0)", dots(i - 1), dots(i)),
        mode::DOT_REFLECT_DIFFUSE if i == 2 => {
            let next = &ps.stages[3];
            let texel = if next.input == 2 { "float4(0.0, 0.0, 0.0, 1.0)".into() } else { raw(next.input as usize) };
            format!("float3({}, {}, dot(in.t3.xyz, map_dot({}, {texel})))", dots(1), dots(2), next.mapping)
        }
        mode::DOT_STR_3D | mode::DOT_STR_CUBE if i == 3 => format!("float3({}, {}, {})", dots(1), dots(2), dots(3)),
        mode::DOT_REFLECT_SPECULAR | mode::DOT_REFLECT_CONST if i == 3 => {
            let eye = if s.mode == mode::DOT_REFLECT_CONST { "p.eye.xyz" } else { "float3(in.t1.w, in.t2.w, in.t3.w)" };
            writeln!(out, "    float3 n3 = float3({}, {}, {}), e3 = {eye};", dots(1), dots(2), dots(3)).unwrap();
            "2.0 * dot(n3, e3) / dot(n3, n3) * n3 - e3".into()
        }
        mode::DEPENDENT_AR => format!("float3({from}.wx, 0.0)"),
        mode::DEPENDENT_GB => format!("float3({from}.yz, 0.0)"),
        mode::DOT_ZW if i > 0 => {
            return writeln!(out, "    float4 t{i} = 0.0;\n    float new_depth = divided_depth({} / {});", dots(i - 1), dots(i)).unwrap();
        }
        _ => return writeln!(out, "    float4 t{i} = 0.0;").unwrap(),
    };
    let Some(u) = &s.unit else {
        return writeln!(out, "    float4 t{i} = float4(0.0, 0.0, 0.0, 1.0);").unwrap();
    };
    let signs = std::array::from_fn::<_, 4, _>(|n| (u.signed >> n & 1).to_string()).join(", ");
    writeln!(out, "    float3 at{i} = {at};").unwrap();
    if u.depth && s.mode == mode::PROJECT_3D {
        writeln!(out, "    float z{i} = clamp(at{i}.z, 0.0, p.luminance[{i}].z);").unwrap();
    } else if u.depth {
        writeln!(out, "    float z{i} = 0.0;").unwrap();
    }
    let wants_cube = matches!(
        s.mode,
        mode::CUBE | mode::DOT_REFLECT_DIFFUSE | mode::DOT_REFLECT_SPECULAR | mode::DOT_REFLECT_CONST | mode::DOT_STR_CUBE
    );
    if u.shape == Shape::Cube {
        if !wants_cube {
            writeln!(out, "    at{i} = float3(1.0, at{i}.y, -at{i}.x);").unwrap();
        }
        if u.bordered {
            writeln!(out, "    at{i} = inside_border(at{i}, p.inside[{i}].xy, p.texel[{i}].xy);").unwrap();
        }
    } else {
        if wants_cube {
            writeln!(out, "    at{i} = cube_to_flat(at{i});").unwrap();
        }
        if u.shape != Shape::Volume || s.mode == mode::PROJECT_2D {
            writeln!(out, "    at{i}.z = 0.0;").unwrap();
        }
        if u.rect {
            writeln!(out, "    at{i} *= p.texel[{i}].xyz;").unwrap();
        } else if u.bordered {
            writeln!(out, "    at{i} = (at{i} * p.inside[{i}].xyz + 4.0) * p.texel[{i}].xyz;").unwrap();
        }
    }
    let name = texture_function(u);
    let unit = format!("units + {i} * UNIT_BYTES");
    if u.depth {
        writeln!(out, "    float4 t{i} = {name}({unit}, at{i}, z{i}, {}, {});", ps.shadow_func, u.smooth_depth).unwrap();
    } else {
        let kernel = match u.kernel {
            0 => "",
            1 => ", true",
            _ => ", false",
        };
        let place = if u.signed != 0 { "raw" } else { "t" };
        let bytes = match u.wide {
            None if u.signed == 0 => format!("rint({name}({unit}, at{i}{kernel}) * 255.0) / 255.0"),
            None => format!("raw_bytes({name}({unit}, at{i}{kernel}), bool4({signs}))"),
            Some(texel) => format!("raw_words({name}({unit}, at{i}{kernel}), bool4({signs}), {})", texel == Texel::Y16),
        };
        writeln!(out, "    float4 {place}{i} = {bytes};").unwrap();
        if u.signed != 0 {
            writeln!(out, "    float4 t{i} = with_signs(raw{i}, bool4({signs}));").unwrap();
        }
    }
    if s.mode == mode::BUMP_LUMINANCE {
        writeln!(out, "    float light{i} = p.luminance[{i}].x * {from}.x + p.luminance[{i}].y;\n    t{i}.xyz *= light{i};").unwrap();
        if u.signed != 0 && !u.depth {
            writeln!(out, "    raw{i}.xyz *= light{i};").unwrap();
        }
    }
    if u.alpha_kill {
        writeln!(out, "    live = live && t{i}.w != 0.0;").unwrap();
    }
    if u.color_key != 0 {
        let hit = match u.color_key {
            1 => format!("t{i}.w = 0.0"),
            2 => format!("t{i} = 0.0"),
            _ => "live = false".into(),
        };
        writeln!(out, "    if (((color_bytes({}) ^ p.key[{i}]) & p.key_mask[{i}]) == 0) {hit};", raw(i)).unwrap();
    }
}

/// The name of a combiner register.
fn register(n: u32) -> Option<&'static str> {
    Some(match n as u8 {
        reg::C0 => "k0",
        reg::C1 => "k1",
        reg::FOG => "fog",
        reg::V0 => "v0",
        reg::V1 => "v1",
        8 => "t0",
        9 => "t1",
        10 => "t2",
        11 => "t3",
        reg::R0 => "r0",
        reg::R1 => "r1",
        reg::SUM => "sum",
        reg::PRODUCT => "product",
        _ => return None,
    })
}

/// A combiner input as an expression: a float for alpha portions, otherwise
/// a float3.
fn input(byte: u32, alpha: bool) -> String {
    let part = match (alpha, byte & 0x10 != 0) {
        (true, true) => ".w",
        (true, false) => ".z",
        (false, true) => ".www",
        _ => ".xyz",
    };
    let x = match register(byte & 15) {
        Some(name) => format!("{name}{part}"),
        None if alpha => "0.0f".into(),
        None => "float3(0.0)".into(),
    };
    match byte >> 5 & 7 {
        0 => format!("max({x}, 0.0)"),
        1 => format!("(1.0 - clamp({x}, 0.0, 1.0))"),
        2 => format!("(2.0 * max({x}, 0.0) - 1.0)"),
        3 => format!("(1.0 - 2.0 * max({x}, 0.0))"),
        4 => format!("(max({x}, 0.0) - 0.5)"),
        5 => format!("(0.5 - max({x}, 0.0))"),
        6 => x,
        _ => format!("(-{x})"),
    }
}

fn combiners(out: &mut String, ps: &PsState) {
    out.push_str(
        "    float4 fog = float4(p.fog_color.xyz, fog_factor(in.fog, p.fog));
    float4 r0 = float4(0.0, 0.0, 0.0, t0.w), r1 = 0.0, k0 = 0.0, k1 = 0.0, sum = 0.0, product = 0.0;
",
    );
    for (n, c) in ps.combiners.iter().enumerate() {
        let k = ps.unique.map(|unique| if unique { n } else { 0 });
        writeln!(out, "    k0 = p.c0[{}];\n    k1 = p.c1[{}];", k[0], k[1]).unwrap();
        let second = if ps.mux_msb { "r0.w >= 0.5" } else { "(uint(max(r0.w, 0.0) * 255.0 + 0.5) & 1) != 0" };
        writeln!(out, "    {{\n        bool second = {second};").unwrap();
        let rgb = portion(out, c.rgb_in, c.rgb_out, false);
        let alpha = portion(out, c.alpha_in, c.alpha_out, true);
        out.push_str(&rgb);
        out.push_str(&alpha);
        out.push_str("    }\n");
    }

    let (w0, w1) = (ps.final0, ps.final1);
    if w0 | w1 == 0 {
        out.push_str("    float4 c = r0;\n");
        return;
    }
    out.push_str("    k0 = p.c0[8];\n    k1 = p.c1[8];\n");
    let flip = |name: &str, on: bool| if on { format!("(1.0 - max({name}.xyz, 0.0))") } else { format!("max({name}.xyz, 0.0)") };
    let sum = format!("{} + {}", flip("v1", w1 & 0x40 != 0), flip("r0", w1 & 0x20 != 0));
    let sum = if w1 & 0x80 != 0 { format!("clamp({sum}, 0.0, 1.0)") } else { sum };
    writeln!(out, "    sum = float4({sum}, 0.0);").unwrap();
    writeln!(out, "    product = float4({} * {}, 0.0);", input(w1 >> 24, false), input(w1 >> 16, false)).unwrap();
    let [a, b, c, d] = [24, 16, 8, 0].map(|s| input(w0 >> s, false));
    writeln!(out, "    float3 mixing = {a};").unwrap();
    writeln!(out, "    float4 c = float4({d} + {c} * (1.0 - mixing) + {b} * mixing, {});", input(w1 >> 8, true)).unwrap();
}

/// Writes one half of a combiner stage and returns its assignments, which
/// must come after both halves have read their inputs.
fn portion(out: &mut String, inputs: u32, word: u32, alpha: bool) -> String {
    let flags = word >> 12;
    let targets = [(word >> 4 & 15, "ab", flags & 0x80 != 0), (word & 15, "cd", flags & 0x40 != 0), (word >> 8 & 15, if shares_target(word) { "cd" } else { "ms" }, false)];
    let writable = |to: u32| matches!(to as u8, reg::V0 | reg::V1 | reg::T0..=reg::R1);
    if !targets.iter().any(|t| writable(t.0)) {
        return String::new();
    }
    let (ty, prefix, part) = if alpha { ("float", "a_", "w") } else { ("float3", "c_", "xyz") };
    let [a, b, c, d] = [24, 16, 8, 0].map(|s| input(inputs >> s, alpha));
    let product = |x: &str, y: &str, dots: bool| if dots && !alpha { format!("float3(dot({x}, {y}))") } else { format!("{x} * {y}") };
    writeln!(out, "        {ty} {prefix}ab = {}, {prefix}cd = {};", product(&a, &b, flags & 2 != 0), product(&c, &d, flags & 1 != 0)).unwrap();
    let sum = if flags & 4 != 0 { format!("second ? {prefix}cd : {prefix}ab") } else { format!("{prefix}ab + {prefix}cd") };
    writeln!(out, "        {ty} {prefix}ms = {sum};").unwrap();
    let mut assign = String::new();
    for (to, name, blue_to_alpha) in targets {
        let Some(register) = register(to).filter(|_| writable(to)) else { continue };
        let x = format!("{prefix}{name}");
        let x = match flags >> 3 & 7 {
            1 => format!("{x} - 0.5"),
            2 => format!("{x} * 2.0"),
            3 => format!("({x} - 0.5) * 2.0"),
            4 => format!("{x} * 4.0"),
            6 => format!("{x} / 2.0"),
            _ => x,
        };
        writeln!(assign, "        {register}.{part} = clamp({x}, -1.0, 1.0);").unwrap();
        if blue_to_alpha && !alpha {
            writeln!(assign, "        {register}.w = {register}.z;").unwrap();
        }
    }
    assign
}

/// A clear as a rectangle over attachments: the bits in the masks take the
/// values given in a buffer.
pub(crate) fn clear(color: bool, zeta: bool) -> String {
    let mut out = String::from(COMMON);
    out.push_str(
        "struct Clear { float4 rect; uint color, color_mask, zeta, zeta_mask; };
vertex float4 vs(uint id [[vertex_id]], constant Clear &c [[buffer(0)]]) {
    float2 at = float2(id & 1 ? c.rect.z : c.rect.x, id & 2 ? c.rect.w : c.rect.y);
    return float4(at.x / 2048.0 - 1.0, 1.0 - at.y / 2048.0, 0.0, 1.0);
}
struct Out {
",
    );
    let planes = [("color", 0, color), ("zeta", 1, zeta)];
    for (name, n, _) in planes.iter().filter(|p| p.2) {
        writeln!(out, "    uint {name} [[color({n})]];").unwrap();
    }
    out.push_str("};\nfragment Out fs(Out old, constant Clear &c [[buffer(0)]]) {\n");
    for (name, ..) in planes.iter().filter(|p| p.2) {
        writeln!(out, "    old.{name} = (old.{name} & ~c.{name}_mask) | (c.{name} & c.{name}_mask);").unwrap();
    }
    out.push_str("    return old;\n}\n");
    out
}
