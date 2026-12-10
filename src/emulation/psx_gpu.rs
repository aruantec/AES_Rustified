//! Host-GPU backend for the embedded AruanPSX core — replays the
//! core's recorded `HwOp` stream on the app's wgpu device: native
//! VRAM lives in an R16Uint texture for texel reads, polygons
//! rasterize into an RGBA8 scaled render target, and a scanout pass
//! samples the display crop into the egui paint callback's rect.
//! This is the same split Beetle-PSX HW and DuckStation use — the
//! native domain for texture/CPU data, the scaled domain for
//! rendered output — ported from the crate's own `play_gpu`
//! frontend.
//!
//! The replay runs in `prepare` (encoded into egui's pre-pass
//! command encoder so it lands before the surface pass); `paint`
//! only scissors and draws the scanout triangle. Brightness,
//! saturation, tint and the session fade are folded into the
//! scanout uniform — feature parity with the CPU path's swizzle.

use std::sync::{Arc, Mutex};

use aruanpsx::gpu::{hw_flags as HF, HwOp, HwPrim};
use eframe::egui_wgpu::{self, wgpu};
use eframe::epaint::PaintCallbackInfo;

/// One emulated frame's GPU work — the op list plus a VRAM snapshot
/// (shared, only re-taken when an Upload/Resolve op appears) and the
/// display crop in native VRAM coords.
pub struct HwFrame {
    pub ops: Vec<HwOp>,
    pub vram: Arc<Vec<u16>>,
    /// `(x0, y0, x1, y1)` display window, native VRAM coords.
    pub crop: (u32, u32, u32, u32),
    /// Monotonic frame counter — dedups the replay across repaints.
    pub seq: u64,
    /// Display enable (GP1(03)). Off, the console outputs black — games
    /// blank the screen across loads (Rapid Reload: ~2.6 s while the
    /// stage executable initializes), and scanning out the frame buffer
    /// instead froze the last faded picture on screen.
    pub display_on: bool,
}

/// Mailbox merge — GPU frames accumulate ops while unconsumed (the
/// view can lag several emulated frames; the PSX's own display
/// timing makes late ops still correct for the newest crop/vram).
pub fn merge_frame(slot: &mut Option<HwFrame>, frame: HwFrame) {
    match slot {
        Some(old) => {
            old.ops.extend(frame.ops);
            old.vram = frame.vram;
            old.crop = frame.crop;
            old.seq = frame.seq;
            old.display_on = frame.display_on;
        }
        slot => *slot = Some(frame),
    }
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct GpuVert {
    pos: [f32; 2],
    uv: [f32; 2],
    col: [f32; 4],
    p0: u32, // tpage | clut<<16
    p1: u32, // texwin (20 bits)
    p2: u32, // prim color
    flags: u32,
    p3: u32, // signed uv min/max
    p4: u32, // signed vv min/max
}

/// One in-order slice of a frame: texture/CLUT copies, then the draws
/// that follow them. A rewrite of VRAM mid-frame starts a new segment,
/// so earlier draws keep sampling the data the game had at that time.
#[derive(Default)]
struct HwSeg {
    /// (x, y, w, h, staging byte offset, padded row stride)
    copies: Vec<(u32, u32, u32, u32, u64, u32)>,
    draws: std::ops::Range<usize>,
}

struct HwDraw {
    pipe: usize,
    scissor: [u32; 4],
    first_index: u32,
    index_count: u32,
}

const PIPE_OPAQUE: usize = 0;
const PIPE_OPAQUE_MC: usize = 1;
const PIPE_ST0: usize = 2;
const PIPE_ST1: usize = 3;
const PIPE_ST2: usize = 4;
const PIPE_ST3: usize = 5;
const PIPE_ST1_MC: usize = 6;
const PIPE_ST2_MC: usize = 7;
const PIPES: usize = 8;

const RESOLVE_F: u32 = 1 << 13; // frontend-internal flag

const HW_SHADER: &str = r#"
const F_TEX: u32 = 1u;
const F_RAW: u32 = 8u;
const F_MASK_SET: u32 = 16u;
const F_DITHER: u32 = 64u;
const F_ONLY_OPAQUE: u32 = 2048u;
const F_ONLY_SEMI: u32 = 4096u;
const F_RESOLVE: u32 = 8192u;

struct U { scale: f32, tw: f32, th: f32, tex_filter: f32, true_color: f32, pad0: f32, pad1: f32, pad2: f32 }
@group(0) @binding(0) var<uniform> uni: U;
@group(0) @binding(1) var vram_tex: texture_2d<u32>;

struct Vin {
    @location(0) pos: vec2<f32>,
    @location(1) uv: vec2<f32>,
    @location(2) col: vec4<f32>,
    @location(3) p0: u32,
    @location(4) p1: u32,
    @location(5) p2: u32,
    @location(6) flags: u32,
    @location(7) p3: u32,
    @location(8) p4: u32,
};
struct Vout {
    @builtin(position) pos: vec4<f32>,
    @location(0) @interpolate(linear) uv: vec2<f32>,
    @location(1) @interpolate(linear) col: vec4<f32>,
    @location(2) @interpolate(flat) p0: u32,
    @location(3) @interpolate(flat) p1: u32,
    @location(4) @interpolate(flat) p2: u32,
    @location(5) @interpolate(flat) flags: u32,
    @location(6) @interpolate(flat) p3: u32,
    @location(7) @interpolate(flat) p4: u32,
};

@vertex fn vs(v: Vin) -> Vout {
    var o: Vout;
    let p = v.pos * uni.scale;
    o.pos = vec4<f32>(p.x / uni.tw * 2.0 - 1.0, 1.0 - p.y / uni.th * 2.0, 0.0, 1.0);
    o.uv = v.uv;
    o.col = v.col;
    o.p0 = v.p0;
    o.p1 = v.p1;
    o.p2 = v.p2;
    o.flags = v.flags;
    o.p3 = v.p3;
    o.p4 = v.p4;
    return o;
}

const DT = array<array<i32, 4>, 4>(
    array<i32, 4>(-4, 0, -3, 1),
    array<i32, 4>(2, -2, 3, -1),
    array<i32, 4>(-3, 1, -4, 0),
    array<i32, 4>(3, -1, 2, -2),
);

fn vram_px(x: i32, y: i32) -> u32 {
    return textureLoad(vram_tex, vec2<i32>(x & 1023, y & 511), 0).r;
}

// Returns (15-bit color, semitransparency bit).
fn texel(u_in: i32, v_in: i32, tpage: u32, clut: u32, texwin: u32) -> vec2<u32> {
    let wx = i32(texwin & 31u);
    let wy = i32((texwin >> 5u) & 31u);
    let ox = i32((texwin >> 10u) & 31u);
    let oy = i32((texwin >> 15u) & 31u);
    let u = (u_in & ~(wx * 8)) | ((ox & wx) * 8);
    let v = (v_in & ~(wy * 8)) | ((oy & wy) * 8);
    let tx = i32((tpage & 15u) * 64u);
    let ty = select(0, 256, (tpage & 16u) != 0u);
    let ud = u & 255;
    let vd = v & 255;
    let depth = (tpage >> 7u) & 3u;
    var c: u32;
    if depth <= 1u {
        let shift = u32(select((ud & 1) * 8, (ud & 3) * 4, depth == 0u));
        let cx = i32(clut & 63u) * 16;
        let cy = i32((clut >> 6u) & 511u);
        let w = vram_px(tx + ud / select(2, 4, depth == 0u), ty + vd);
        let idx = (w >> shift) & select(0xFFu, 0xFu, depth == 0u);
        c = vram_px(cx + i32(idx), cy);
    } else {
        c = vram_px(tx + ud, ty + vd);
    }
    return vec2<u32>(c & 0x7FFFu, c >> 15u);
}

fn lo16(v: u32) -> i32 { return bitcast<i32>(v << 16u) >> 16; }
fn hi16(v: u32) -> i32 { return bitcast<i32>(v) >> 16; }

// JINC2 radial weight — jinc-windowed jinc, radius 2. J1 has no
// WGSL builtin; the |x| < 8 range uses the standard published
// rational approximation (our args stay under 2*PI).
const J1_Z: f32 = 3.83170597;

fn bessel_j1(x: f32) -> f32 {
    let xx = x * x;
    let num = x * (72362614232.0 + xx * (-7895059235.0 + xx * (242396853.1 +
        xx * (-2972611.439 + xx * (15704.48260 + xx * -30.16036606)))));
    let den = 144725228442.0 + xx * (2300535178.0 + xx * (18583304.74 +
        xx * (99447.43394 + xx * (376.9991397 + xx))));
    return num / den;
}

// 2*J1(x)/x normalized to 1 at x = 0 — series near 0 to avoid 0/0.
fn jinc(x: f32) -> f32 {
    if x < 0.05 {
        return 1.0 - x * x * 0.125 + x * x * x * x * 0.0052083333;
    }
    return 2.0 * bessel_j1(x) / x;
}

// Main lobe scaled to the pixel grid, windowed by a second jinc
// whose first zero lands exactly at the radius.
fn jinc_w(d: f32) -> f32 {
    return jinc(d * 3.14159265359) * jinc(d * J1_Z * 0.5);
}

// Optional filtering is applied after CLUT decode, bounded to the
// primitive's own UV rectangle so adjacent VRAM textures never bleed.
// Transparent palette entries are omitted and remaining weights
// renormalized. tex_filter: 0 nearest, 1 bilinear, 2 jinc2, 3 clean
// (jinc2 for 3D, sharp-bilinear for screen-aligned sprites/text —
// `sharp` is the output pixels per texel there, 0 elsewhere).
fn filtered_texel(
    sharp: f32,
    uv: vec2<f32>,
    tpage: u32,
    clut: u32,
    texwin: u32,
    bounds: vec4<i32>,
) -> vec4<f32> {
    if uni.tex_filter < 0.5 {
        let t = texel(i32(floor(uv.x)), i32(floor(uv.y)), tpage, clut, texwin);
        if t.x == 0u && t.y == 0u { return vec4<f32>(0.0, 0.0, 0.0, -1.0); }
        return vec4<f32>(
            f32(t.x & 31u),
            f32((t.x >> 5u) & 31u),
            f32((t.x >> 10u) & 31u),
            f32(t.y),
        );
    }
    // Texel k owns uv in [k, k+1) — its center sits at k+0.5, so the
    // kernel centers there; weighting by fract(uv) directly mixes 50%
    // of the right/bottom neighbor into every texel center (blurry
    // text, sprites bleeding into adjacent atlas cells).
    let fc = uv - vec2<f32>(0.5);
    let base = vec2<i32>(floor(fc));
    var rgb = vec3<f32>(0.0);
    var semi_weight = 0.0;
    var total = 0.0;
    // Anti-ringing bound: jinc's negative side lobes can push the
    // result outside the source range, and with mostly-transparent
    // windows `total` shrinks so rgb/total amplifies far beyond any
    // texel (saturated specks on silhouette edges). Clamping to the
    // 4 nearest texels' range removes the specks without softening.
    var range_lo = vec3<f32>(0.0);
    var range_hi = vec3<f32>(31.0);
    let use_jinc = uni.tex_filter > 1.5 && !(uni.tex_filter > 2.5 && sharp > 0.0);
    // Semi-transparency is per-texel blend state, voted with positive
    // (bilinear) weights only. jinc's negative lobes made the weighted
    // vote flip at decal edges where transparent taps drop out — semi
    // texels then drew in the OPAQUE pass with their raw dark colour
    // (black outlines on Silent Hill's blood decals in jinc2/clean).
    var vote_semi = 0.0;
    var vote_total = 0.0;
    if use_jinc {
        let fb = fract(fc);
        let bw = array<f32, 4>(
            (1.0 - fb.x) * (1.0 - fb.y),
            fb.x * (1.0 - fb.y),
            (1.0 - fb.x) * fb.y,
            fb.x * fb.y,
        );
        var found = false;
        let near = array<vec2<i32>, 4>(
            base,
            base + vec2<i32>(1, 0),
            base + vec2<i32>(0, 1),
            base + vec2<i32>(1, 1),
        );
        for (var i = 0u; i < 4u; i += 1u) {
            let p = clamp(near[i], bounds.xy, bounds.zw);
            let t = texel(p.x, p.y, tpage, clut, texwin);
            if t.x != 0u || t.y != 0u {
                vote_total += bw[i];
                vote_semi += bw[i] * f32(t.y);
                let c = vec3<f32>(
                    f32(t.x & 31u),
                    f32((t.x >> 5u) & 31u),
                    f32((t.x >> 10u) & 31u),
                );
                if !found {
                    range_lo = c;
                    range_hi = c;
                    found = true;
                } else {
                    range_lo = min(range_lo, c);
                    range_hi = max(range_hi, c);
                }
            }
        }
        // Fully-transparent footprint: the nearest sample would
        // discard, so no amount of radius-2 spill is a real pixel —
        // and with no valid taps nearby total≈0 makes rgb/total
        // amplify residue into specks.
        if !found { return vec4<f32>(0.0, 0.0, 0.0, -1.0); }
        // Radial 4x4 gather — the negative side lobes keep edge
        // contrast (readable text) where bilinear's tent smears it.
        for (var j = -1i; j <= 2i; j += 1i) {
            for (var i = -1i; i <= 2i; i += 1i) {
                let c = base + vec2<i32>(i, j);
                let d = length(fc - vec2<f32>(c) - vec2<f32>(0.5));
                if d >= 2.0 { continue; }
                let p = clamp(c, bounds.xy, bounds.zw);
                let t = texel(p.x, p.y, tpage, clut, texwin);
                if t.x != 0u || t.y != 0u {
                    let w = jinc_w(d);
                    rgb += vec3<f32>(
                        f32(t.x & 31u),
                        f32((t.x >> 5u) & 31u),
                        f32((t.x >> 10u) & 31u),
                    ) * w;
                    total += w;
                    semi_weight += w * f32(t.y);
                }
            }
        }
    } else {
        var f = fract(fc);
        if sharp > 0.0 {
            // Sharp bilinear: the blend ramp spans ~1 output pixel, so a
            // 1:1 sprite keeps crisp texel edges with clean AA.
            f = clamp((f - vec2<f32>(0.5)) * sharp + vec2<f32>(0.5), vec2<f32>(0.0), vec2<f32>(1.0));
        }
        let coords = array<vec2<i32>, 4>(
            base,
            base + vec2<i32>(1, 0),
            base + vec2<i32>(0, 1),
            base + vec2<i32>(1, 1),
        );
        let weights = array<f32, 4>(
            (1.0 - f.x) * (1.0 - f.y),
            f.x * (1.0 - f.y),
            (1.0 - f.x) * f.y,
            f.x * f.y,
        );
        for (var i = 0u; i < 4u; i += 1u) {
            let p = clamp(coords[i], bounds.xy, bounds.zw);
            let t = texel(p.x, p.y, tpage, clut, texwin);
            if t.x != 0u || t.y != 0u {
                let weight = weights[i];
                rgb += vec3<f32>(
                    f32(t.x & 31u),
                    f32((t.x >> 5u) & 31u),
                    f32((t.x >> 10u) & 31u),
                ) * weight;
                total += weight;
                semi_weight += weight * f32(t.y);
            }
        }
    }
    if abs(total) < 0.0001 { return vec4<f32>(0.0, 0.0, 0.0, -1.0); }
    let c = clamp(rgb / total, range_lo, range_hi);
    if !use_jinc {
        vote_semi = semi_weight;
        vote_total = total;
    }
    return vec4<f32>(c, select(0.0, 1.0, vote_semi >= vote_total * 0.5));
}

@fragment fn fs(in: Vout) -> @location(0) vec4<f32> {
    // Derivatives must run in uniform control flow, before any discard.
    let ddx = dpdx(in.uv);
    let ddy = dpdy(in.uv);
    let main_d = abs(ddx.x) + abs(ddy.y);
    var sharp = 0.0;
    if uni.tex_filter > 2.5 && main_d > 0.0 && abs(ddx.y) + abs(ddy.x) < 0.06 * main_d {
        // Output px per texel; only ~1:1 mappings are UI/text.
        // Magnified axis-aligned 3D surfaces (top-down floors, crates)
        // stay on the smooth path.
        let px_per_texel = 2.0 / main_d;
        if px_per_texel >= 0.45 * uni.scale && px_per_texel <= 1.3 * uni.scale {
            sharp = max(px_per_texel, 1.0);
        }
    }
    let tpage = in.p0 & 0xFFFFu;
    let clut = in.p0 >> 16u;
    let texwin = in.p1 & 0xFFFFFu;
    let flags = in.flags;
    let isc = i32(uni.scale);
    if (flags & F_RESOLVE) != 0u {
        // Native-space position of this scaled fragment's center.
        let np = in.pos.xy / uni.scale;
        let cc = vram_px(i32(np.x), i32(np.y));
        // The mask bit is per-pixel state — never filtered.
        let mask = f32(cc >> 15u);
        if uni.tex_filter < 0.5 {
            let c5 = vec3<i32>(i32(cc & 31u), i32((cc >> 5u) & 31u), i32((cc >> 10u) & 31u));
            let e = (c5 << vec3<u32>(3u)) | (c5 >> vec3<u32>(2u));
            return vec4<f32>(vec3<f32>(e) / 255.0, mask);
        }
        // Filtered magnify of the resolved native pixels — the same
        // ladder as textured prims: bilinear tent (1), jinc2 (2),
        // sharp bilinear (3). Taps clamp to the resolve rect (p3/p4)
        // so the edge never bleeds neighbouring VRAM in.
        let lo = vec2<i32>(lo16(in.p3), lo16(in.p4));
        let hi = vec2<i32>(hi16(in.p3), hi16(in.p4));
        let fc = np - vec2<f32>(0.5);
        let base = vec2<i32>(floor(fc));
        var f = fract(fc);
        var rgb = vec3<f32>(0.0);
        var total = 0.0;
        var range_lo = vec3<f32>(0.0);
        var range_hi = vec3<f32>(31.0);
        if uni.tex_filter > 1.5 && uni.tex_filter < 2.5 {
            // JINC2 over the native grid — range-clamped like the
            // prim path so edges keep contrast without specks.
            var found = false;
            let near = array<vec2<i32>, 4>(
                base,
                base + vec2<i32>(1, 0),
                base + vec2<i32>(0, 1),
                base + vec2<i32>(1, 1),
            );
            for (var i = 0u; i < 4u; i += 1u) {
                let p = clamp(near[i], lo, hi);
                let c = vram_px(p.x, p.y);
                let cv = vec3<f32>(f32(c & 31u), f32((c >> 5u) & 31u), f32((c >> 10u) & 31u));
                if !found {
                    range_lo = cv;
                    range_hi = cv;
                    found = true;
                } else {
                    range_lo = min(range_lo, cv);
                    range_hi = max(range_hi, cv);
                }
            }
            for (var j = -1i; j <= 2i; j += 1i) {
                for (var i = -1i; i <= 2i; i += 1i) {
                    let c = base + vec2<i32>(i, j);
                    let d = length(fc - vec2<f32>(c) - vec2<f32>(0.5));
                    if d >= 2.0 { continue; }
                    let p = clamp(c, lo, hi);
                    let t = vram_px(p.x, p.y);
                    let w = jinc_w(d);
                    rgb += vec3<f32>(f32(t & 31u), f32((t >> 5u) & 31u), f32((t >> 10u) & 31u)) * w;
                    total += w;
                }
            }
        } else {
            if uni.tex_filter > 2.5 {
                // A resolve blit is always a 1:1 mapping — the ramp
                // spans ~1 output pixel.
                f = clamp(
                    (f - vec2<f32>(0.5)) * uni.scale + vec2<f32>(0.5),
                    vec2<f32>(0.0),
                    vec2<f32>(1.0),
                );
            }
            for (var j = 0i; j < 2i; j += 1i) {
                for (var i = 0i; i < 2i; i += 1i) {
                    let p = clamp(base + vec2<i32>(i, j), lo, hi);
                    let c = vram_px(p.x, p.y);
                    let w = select(1.0 - f.x, f.x, i == 1i)
                        * select(1.0 - f.y, f.y, j == 1i);
                    rgb += vec3<f32>(f32(c & 31u), f32((c >> 5u) & 31u), f32((c >> 10u) & 31u)) * w;
                    total += w;
                }
            }
        }
        let e5 = clamp(rgb / max(total, 0.0001), range_lo, range_hi);
        let e8 = vec3<i32>(e5 * (255.0 / 31.0) + vec3<f32>(0.5));
        return vec4<f32>(vec3<f32>(e8) / 255.0, mask);
    }
    var rgb8: vec3<i32>;
    var semi = 0u;
    if (flags & F_TEX) != 0u {
        let bounds = vec4<f32>(
            f32(lo16(in.p3)),
            f32(lo16(in.p4)),
            f32(hi16(in.p3)),
            f32(hi16(in.p4)),
        );
        let uv = clamp(in.uv, bounds.xy, bounds.zw);
        let t = filtered_texel(sharp, uv, tpage, clut, texwin, vec4<i32>(bounds));
        if t.a < 0.0 { discard; }
        if (flags & F_ONLY_OPAQUE) != 0u && t.a > 0.5 { discard; }
        if (flags & F_ONLY_SEMI) != 0u && t.a <= 0.5 { discard; }
        semi = u32(t.a > 0.5);
        let t5 = vec3<i32>(t.rgb);
        if (flags & F_RAW) != 0u {
            rgb8 = (t5 << vec3<u32>(3u)) | (t5 >> vec3<u32>(2u));
        } else {
            let mc = vec3<i32>(i32(in.col.r), i32(in.col.g), i32(in.col.b));
            rgb8 = min(t5 * mc / 16, vec3<i32>(255));
        }
    } else {
        rgb8 = vec3<i32>(i32(in.col.r), i32(in.col.g), i32(in.col.b));
    }
    var out8: vec3<i32>;
    if uni.true_color < 0.5 {
        // Native path: ordered dither, then quantize to the
        // framebuffer's 5 bits per channel.
        if (flags & F_DITHER) != 0u {
            let nx = i32(in.pos.x) & 3;
            let ny = i32(in.pos.y) & 3;
            rgb8 += vec3<i32>(DT[ny][nx]);
        }
        let q = clamp(rgb8, vec3<i32>(0), vec3<i32>(255)) >> vec3<u32>(3u);
        out8 = (q << vec3<u32>(3u)) | (q >> vec3<u32>(2u));
    } else {
        // True-color path (DuckStation's "True Color" equivalent):
        // keep the full 8-bit result — kills the 5-bit banding on
        // gouraud gradients; dither only exists to hide that
        // quantization so it stays off here.
        out8 = clamp(rgb8, vec3<i32>(0), vec3<i32>(255));
    }
    let mask = f32((flags & F_MASK_SET) != 0u || semi != 0u);
    return vec4<f32>(vec3<f32>(out8) / 255.0, mask);
}
"#;

/// Scanout — the display crop of the scaled target into the egui
/// surface. Same uniforms-plus-triangle shape as the capture-shader
/// blit; `tint`/`bright`/`sat`/`fade` fold the view's render
/// adjustments into the sample so the hw path matches the CPU
/// swizzle's behavior (incl. the session-end fade).
const SCANOUT_SHADER: &str = r#"
struct SU {
    crop: vec4<f32>,   // ox, oy, cw, ch — display crop in scaled-target px
    adj: vec4<f32>,    // brightness, saturation, output_srgb, fade
    tint: vec4<f32>,
};
@group(0) @binding(0) var<uniform> su: SU;
@group(0) @binding(1) var img: texture_2d<f32>;
@group(0) @binding(2) var smp: sampler;
struct Out { @builtin(position) pos: vec4<f32>, @location(0) uv: vec2<f32> };
// egui-wgpu sets the render-pass viewport to the callback rect before
// paint() — the fullscreen triangle lands exactly on the frame's dest.
@vertex fn vs(@builtin(vertex_index) i: u32) -> Out {
    var p = array<vec2<f32>, 3>(vec2<f32>(-1.0, 1.0), vec2<f32>(3.0, 1.0), vec2<f32>(-1.0, -3.0));
    var uv = array<vec2<f32>, 3>(vec2<f32>(0.0, 0.0), vec2<f32>(2.0, 0.0), vec2<f32>(0.0, 2.0));
    var o: Out;
    o.pos = vec4<f32>(p[i], 0.0, 1.0);
    o.uv = uv[i];
    return o;
}
@fragment fn fs(in: Out) -> @location(0) vec4<f32> {
    let dims = vec2<f32>(textureDimensions(img));
    let tuv = (su.crop.xy + in.uv * su.crop.zw) / dims;
    let sample = textureSample(img, smp, tuv);
    let luma = dot(sample.rgb, vec3<f32>(0.299, 0.587, 0.114));
    var color = clamp(
        (vec3<f32>(luma) + (sample.rgb - vec3<f32>(luma)) * su.adj.y) * su.adj.x * su.tint.rgb,
        vec3<f32>(0.0), vec3<f32>(1.0));
    if su.adj.z > 0.5 {
        let lo = color / 12.92;
        let hi = pow((color + vec3<f32>(0.055)) / 1.055, vec3<f32>(2.4));
        color = select(hi, lo, color <= vec3<f32>(0.04045));
    }
    return vec4<f32>(color, su.adj.w);
}
"#;

/// The PSX gives a span's first pixel the vertex UV and steps from
/// there — texcoords are evaluated at the pixel's top-left corner. A
/// host GPU evaluates at fragment centers, so on a FLIPPED axis
/// (texcoord decreasing as position increases — mirrored 2D sprites)
/// every upscaled fragment lands one texel short: the sprite slides a
/// texel and its far column reads the atlas neighbour (the vertical
/// garbage lines on MvSH's mirrored Wolverine). For screen-aligned
/// quads whose u depends only on x and v only on y, shift a flipped
/// axis by +1 (DuckStation's HandleFlippedQuadTextureCoordinates), then
/// bound sampling to the texels the PSX actually reads: [min, max-1].
fn sprite_quad_uv_fix(xy: [(i16, i16); 4], uv: &mut [(f32, f32); 4], bounds: &mut [i16; 4]) {
    let (xmin, xmax) = (xy.iter().map(|p| p.0).min().unwrap(), xy.iter().map(|p| p.0).max().unwrap());
    let (ymin, ymax) = (xy.iter().map(|p| p.1).min().unwrap(), xy.iter().map(|p| p.1).max().unwrap());
    if xmin == xmax || ymin == ymax {
        return;
    }
    // Exactly the four corners of an axis-aligned rectangle.
    for (cx, cy) in [(xmin, ymin), (xmax, ymin), (xmin, ymax), (xmax, ymax)] {
        if xy.iter().filter(|&&p| p == (cx, cy)).count() != 1 {
            return;
        }
    }
    let at = |x: i16, y: i16| uv[xy.iter().position(|&p| p == (x, y)).unwrap()];
    let (tl, tr, bl, br) = (at(xmin, ymin), at(xmax, ymin), at(xmin, ymax), at(xmax, ymax));
    // u must be a function of x alone, v of y alone (no rotated mapping).
    if tl.0 != bl.0 || tr.0 != br.0 || tl.1 != tr.1 || bl.1 != br.1 {
        return;
    }
    let du = if tr.0 < tl.0 { 1.0 } else { 0.0 };
    let dv = if bl.1 < tl.1 { 1.0 } else { 0.0 };
    for t in uv.iter_mut() {
        t.0 += du;
        t.1 += dv;
    }
    let span = |a: f32, b: f32| {
        let (lo, hi) = (a.min(b) as i16, a.max(b) as i16);
        (lo, if hi > lo { hi - 1 } else { lo })
    };
    let (u0, u1) = span(tl.0 + du, tr.0 + du);
    let (v0, v1) = span(tl.1 + dv, bl.1 + dv);
    *bounds = [u0, v0, u1, v1];
}

/// GPU resources for the op-stream replay — VRAM texture, scaled
/// target, the 8 blend pipelines, and the scanout. Recreated when
/// the internal scale changes (the target is `1024*s × 512*s`).
pub struct HwRenderer {
    scale: u32,
    output_srgb: bool,
    vram_tex: wgpu::Texture,
    #[allow(dead_code)]
    vram_view: wgpu::TextureView,
    #[allow(dead_code)]
    target: wgpu::Texture,
    target_view: wgpu::TextureView,
    uniform: wgpu::Buffer,
    vram_bind: wgpu::BindGroup,
    pipes: Vec<wgpu::RenderPipeline>,
    vbuf: wgpu::Buffer,
    ibuf: wgpu::Buffer,
    verts: Vec<GpuVert>,
    indices: Vec<u32>,
    draws: Vec<HwDraw>,
    scratch: Vec<u16>,
    device: wgpu::Device,
    stage: wgpu::Buffer,
    stage_cap: u64,
    stage_bytes: Vec<u8>,
    /// First draw index of the current replay segment - draws never
    /// batch across a VRAM rewrite.
    seg_start: usize,
    vram_uploaded: bool,
    scanout: Arc<wgpu::RenderPipeline>,
    scanout_uniform: wgpu::Buffer,
    bind_linear: Arc<wgpu::BindGroup>,
    bind_nearest: Arc<wgpu::BindGroup>,
    /// Last replayed frame seq — repaints of an unchanged frame skip
    /// the whole op pass and only re-scanout.
    rendered_seq: u64,
    surface_format: wgpu::TextureFormat,
    /// Overlay-shader input: the display crop alone, opaque, at
    /// `crop * scale` px — `(w, h, texture, view)`. See `display_view`.
    display: Option<(u32, u32, wgpu::Texture, wgpu::TextureView)>,
}

impl HwRenderer {
    pub fn new(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        scale: u32,
        surface_format: wgpu::TextureFormat,
    ) -> Self {
        let (tw, th) = (1024 * scale, 512 * scale);
        let output_srgb = surface_format.is_srgb();
        let vram_tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("PSX native VRAM"),
            size: wgpu::Extent3d {
                width: 1024,
                height: 512,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::R16Uint,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let vram_view = vram_tex.create_view(&Default::default());
        let target = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("PSX scaled render target"),
            size: wgpu::Extent3d {
                width: tw,
                height: th,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let target_view = target.create_view(&Default::default());
        let uniform = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("PSX hw uniforms"),
            size: 32,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        queue.write_buffer(
            &uniform,
            0,
            bytemuck::cast_slice(&[scale as f32, tw as f32, th as f32, 0.0, 0.0]),
        );
        let bind_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("PSX hw layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Uint,
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
            ],
        });
        let vram_bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("PSX hw bind"),
            layout: &bind_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: uniform.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&vram_view),
                },
            ],
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("PSX hw shader"),
            source: wgpu::ShaderSource::Wgsl(HW_SHADER.into()),
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("PSX hw pipeline layout"),
            bind_group_layouts: &[Some(&bind_layout)],
            immediate_size: 0,
        });
        let vtx_attrs: &[wgpu::VertexAttribute] = &[
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Float32x2,
                offset: 0,
                shader_location: 0,
            },
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Float32x2,
                offset: 8,
                shader_location: 1,
            },
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Float32x4,
                offset: 16,
                shader_location: 2,
            },
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Uint32,
                offset: 32,
                shader_location: 3,
            },
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Uint32,
                offset: 36,
                shader_location: 4,
            },
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Uint32,
                offset: 40,
                shader_location: 5,
            },
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Uint32,
                offset: 44,
                shader_location: 6,
            },
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Uint32,
                offset: 48,
                shader_location: 7,
            },
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Uint32,
                offset: 52,
                shader_location: 8,
            },
        ];
        use wgpu::BlendFactor as a;
        let o = wgpu::BlendOperation::Add;
        let rev = wgpu::BlendOperation::ReverseSubtract;
        // alpha write-through where no mask logic applies
        let alpha_replace = wgpu::BlendComponent {
            src_factor: a::One,
            dst_factor: a::Zero,
            operation: o,
        };
        let keep_mask = wgpu::BlendComponent {
            src_factor: a::OneMinusDstAlpha,
            dst_factor: a::DstAlpha,
            operation: o,
        };
        let with_alpha = |color: wgpu::BlendComponent, alpha| wgpu::BlendState { color, alpha };
        let blends: [Option<wgpu::BlendState>; PIPES] = [
            Some(with_alpha(wgpu::BlendComponent::REPLACE, alpha_replace)),
            Some(with_alpha(
                wgpu::BlendComponent {
                    src_factor: a::OneMinusDstAlpha,
                    dst_factor: a::DstAlpha,
                    operation: o,
                },
                keep_mask,
            )),
            // ST0: dst*0.5 + src*0.5 via blend constant 0.5
            Some(with_alpha(
                wgpu::BlendComponent {
                    src_factor: a::Constant,
                    dst_factor: a::Constant,
                    operation: o,
                },
                alpha_replace,
            )),
            Some(with_alpha(
                wgpu::BlendComponent {
                    src_factor: a::One,
                    dst_factor: a::One,
                    operation: o,
                },
                alpha_replace,
            )),
            Some(with_alpha(
                wgpu::BlendComponent {
                    src_factor: a::One,
                    dst_factor: a::One,
                    operation: rev,
                },
                alpha_replace,
            )),
            Some(with_alpha(
                wgpu::BlendComponent {
                    src_factor: a::Constant,
                    dst_factor: a::One,
                    operation: o,
                },
                alpha_replace,
            )),
            Some(with_alpha(
                wgpu::BlendComponent {
                    src_factor: a::OneMinusDstAlpha,
                    dst_factor: a::One,
                    operation: o,
                },
                keep_mask,
            )),
            Some(with_alpha(
                wgpu::BlendComponent {
                    src_factor: a::OneMinusDstAlpha,
                    dst_factor: a::One,
                    operation: rev,
                },
                keep_mask,
            )),
        ];
        let pipes = blends
            .iter()
            .map(|blend| {
                device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some("PSX hw pipeline"),
                    layout: Some(&layout),
                    vertex: wgpu::VertexState {
                        module: &shader,
                        entry_point: Some("vs"),
                        compilation_options: Default::default(),
                        buffers: &[Some(wgpu::VertexBufferLayout {
                            array_stride: std::mem::size_of::<GpuVert>() as u64,
                            step_mode: wgpu::VertexStepMode::Vertex,
                            attributes: vtx_attrs,
                        })],
                    },
                    primitive: wgpu::PrimitiveState::default(),
                    depth_stencil: None,
                    multisample: wgpu::MultisampleState::default(),
                    fragment: Some(wgpu::FragmentState {
                        module: &shader,
                        entry_point: Some("fs"),
                        compilation_options: Default::default(),
                        targets: &[Some(wgpu::ColorTargetState {
                            format: wgpu::TextureFormat::Rgba8Unorm,
                            blend: *blend,
                            write_mask: wgpu::ColorWrites::ALL,
                        })],
                    }),
                    multiview_mask: None,
                    cache: None,
                })
            })
            .collect();
        let vbuf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("PSX hw verts"),
            size: 8 << 20,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let ibuf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("PSX hw indices"),
            size: 4 << 20,
            usage: wgpu::BufferUsages::INDEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        // Scanout — samples the display crop of the scaled target.
        // ALPHA_BLENDING carries the session-end fade (uniform's
        // fade factor is the source alpha).
        let scanout_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("PSX scanout layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let scanout_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("PSX scanout shader"),
            source: wgpu::ShaderSource::Wgsl(SCANOUT_SHADER.into()),
        });
        let scanout_layout_pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("PSX scanout pipeline layout"),
            bind_group_layouts: &[Some(&scanout_layout)],
            immediate_size: 0,
        });
        let scanout_uniform = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("PSX scanout uniform"),
            size: 48,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let sampler = |filter| {
            device.create_sampler(&wgpu::SamplerDescriptor {
                mag_filter: filter,
                min_filter: filter,
                ..Default::default()
            })
        };
        let mk_bind = |s: &wgpu::Sampler| {
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("PSX scanout bind"),
                layout: &scanout_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: scanout_uniform.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(&target_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::Sampler(s),
                    },
                ],
            })
        };
        let bind_linear = Arc::new(mk_bind(&sampler(wgpu::FilterMode::Linear)));
        let bind_nearest = Arc::new(mk_bind(&sampler(wgpu::FilterMode::Nearest)));
        Self {
            scale,
            output_srgb,
            vram_tex,
            vram_view,
            target,
            target_view,
            uniform,
            vram_bind,
            pipes,
            vbuf,
            ibuf,
            verts: Vec::new(),
            indices: Vec::new(),
            draws: Vec::new(),
            scratch: Vec::new(),
            device: device.clone(),
            stage: device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("PSX hw staging"),
                size: 4 << 20,
                usage: wgpu::BufferUsages::COPY_SRC | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }),
            stage_cap: 4 << 20,
            stage_bytes: Vec::new(),
            seg_start: 0,
            vram_uploaded: false,
            scanout: Arc::new(device.create_render_pipeline(
                &wgpu::RenderPipelineDescriptor {
                    label: Some("PSX scanout pipeline"),
                    layout: Some(&scanout_layout_pl),
                    vertex: wgpu::VertexState {
                        module: &scanout_shader,
                        entry_point: Some("vs"),
                        compilation_options: Default::default(),
                        buffers: &[],
                    },
                    primitive: wgpu::PrimitiveState::default(),
                    depth_stencil: None,
                    multisample: wgpu::MultisampleState::default(),
                    fragment: Some(wgpu::FragmentState {
                        module: &scanout_shader,
                        entry_point: Some("fs"),
                        compilation_options: Default::default(),
                        targets: &[Some(wgpu::ColorTargetState {
                            format: surface_format,
                            blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                            write_mask: wgpu::ColorWrites::ALL,
                        })],
                    }),
                    multiview_mask: None,
                    cache: None,
                },
            )),
            scanout_uniform,
            bind_linear,
            bind_nearest,
            rendered_seq: 0,
            surface_format,
            display: None,
        }
    }

    pub fn scale(&self) -> u32 {
        self.scale
    }


    /// The overlay-shader input for a `cw x ch` (native px) display
    /// crop — a texture holding ONLY the crop, opaque, filled by
    /// `blit_display` each prepare. The capture shaders assume their
    /// 0..1 coords span the whole image: fed the full VRAM target
    /// through a uv window, curvature/vignette/scanline math sat off
    /// center, taps bled into the other display buffer and texture
    /// pages, and the PSX's per-frame buffer flip (y 0 ↔ 240) moved
    /// that window every frame (flicker). The target's alpha is the
    /// mask bit, not opacity — the blit forces it to 1.
    pub fn display_view(&mut self, cw: u32, ch: u32) -> wgpu::TextureView {
        let (w, h) = ((cw * self.scale).max(1), (ch * self.scale).max(1));
        match &self.display {
            Some((dw, dh, _, view)) if (*dw, *dh) == (w, h) => view.clone(),
            _ => {
                let tex = self.device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("PSX display crop"),
                    size: wgpu::Extent3d {
                        width: w,
                        height: h,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: self.surface_format,
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                        | wgpu::TextureUsages::TEXTURE_BINDING
                        | wgpu::TextureUsages::COPY_SRC,
                    view_formats: &[],
                });
                let view = tex.create_view(&Default::default());
                self.display = Some((w, h, tex, view.clone()));
                view
            }
        }
    }

    /// Copy the display crop into the `display_view` texture through
    /// the scanout pipeline — identity adjustments (the overlay shader
    /// applies brightness/saturation/tint itself), fade 1, cleared
    /// first so the result is fully opaque. Same color encoding as the
    /// direct scanout, so shader-on/off match.
    fn blit_display(
        &self,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        crop: (u32, u32, u32, u32),
    ) {
        let Some((_, _, _, view)) = &self.display else {
            return;
        };
        let (x0, y0, x1, y1) = crop;
        let sc = self.scale;
        queue.write_buffer(
            &self.scanout_uniform,
            0,
            bytemuck::cast_slice(&[
                (x0 * sc) as f32,
                (y0 * sc) as f32,
                (x1.saturating_sub(x0) * sc) as f32,
                (y1.saturating_sub(y0) * sc) as f32,
                1.0,
                1.0,
                self.output_srgb as u8 as f32,
                1.0,
                1.0,
                1.0,
                1.0,
                0.0,
            ]),
        );
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("PSX display crop blit"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
        // Same pixel grid (crop*scale) — nearest is an exact copy.
        pass.set_pipeline(&self.scanout);
        pass.set_bind_group(0, &*self.bind_nearest, &[]);
        pass.draw(0..3, 0..1);
    }

    /// Queue the native-VRAM upload of a rect from the CPU mirror.
    fn upload_rect(
        &mut self,
        queue: &wgpu::Queue,
        vram: &[u16],
        x0: u32,
        y0: u32,
        x1: u32,
        y1: u32,
    ) {
        let (w, h) = (x1 - x0, y1 - y0);
        if w == 0 || h == 0 {
            return;
        }
        self.scratch.clear();
        self.scratch.reserve((w * h) as usize);
        for y in y0..y1 {
            let row = (y as usize) * 1024 + x0 as usize;
            self.scratch.extend_from_slice(&vram[row..row + w as usize]);
        }
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.vram_tex,
                mip_level: 0,
                origin: wgpu::Origin3d { x: x0, y: y0, z: 0 },
                aspect: wgpu::TextureAspect::All,
            },
            bytemuck::cast_slice(&self.scratch),
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(w * 2),
                rows_per_image: Some(h),
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
    }

    /// Emit vertices + draw entries for one primitive.
    fn emit_prim(&mut self, p: &HwPrim) {
        let flags = p.flags as u32;
        let p0 = p.tpage as u32 | ((p.clut as u32) << 16);
        let p1 = p.texwin & 0xF_FFFF;
        let p2 = p.col & 0xFF_FFFF;
        let mut quad_uv = [(0.0f32, 0.0f32); 4];
        for (q, v) in quad_uv.iter_mut().zip(&p.verts) {
            *q = (v.u as f32, v.v as f32);
        }
        let mut uv_bounds = p.uv_bounds;
        if p.n == 4 && p.flags & (HF::LINE | HF::RECT) == 0 && p.flags & HF::TEXTURED != 0 {
            sprite_quad_uv_fix(p.verts.map(|v| (v.x, v.y)), &mut quad_uv, &mut uv_bounds);
        }
        let pack_bounds = |lo: i16, hi: i16| lo as u16 as u32 | ((hi as u16 as u32) << 16);
        let p3 = pack_bounds(uv_bounds[0], uv_bounds[2]);
        let p4 = pack_bounds(uv_bounds[1], uv_bounds[3]);
        let mk = |x: f32, y: f32, u: f32, v: f32, c: [f32; 4], flags: u32| GpuVert {
            pos: [x, y],
            uv: [u, v],
            col: c,
            p0,
            p1,
            p2,
            flags,
            p3,
            p4,
        };
        let col_of = |v: &aruanpsx::gpu::HwVert| [v.r as f32, v.g as f32, v.b as f32, 255.0];
        // expanded vertex list for the prim
        let mut out: Vec<GpuVert> = Vec::with_capacity(4);
        if p.flags & HF::LINE != 0 {
            let (a, b) = (&p.verts[0], &p.verts[1]);
            let (dx, dy) = (b.xf - a.xf, b.yf - a.yf);
            let len = (dx * dx + dy * dy).sqrt().max(1e-6);
            let (px, py) = (-dy / len * 0.5, dx / len * 0.5);
            let (ax, ay, bx, by) = (a.xf, a.yf, b.xf, b.yf);
            let (ca, cb) = (col_of(a), col_of(b));
            out.push(mk(ax - px, ay - py, 0.0, 0.0, ca, flags));
            out.push(mk(bx - px, by - py, 0.0, 0.0, cb, flags));
            out.push(mk(ax + px, ay + py, 0.0, 0.0, ca, flags));
            out.push(mk(bx + px, by + py, 0.0, 0.0, cb, flags));
        } else {
            // Rect vertices carry texel-boundary corners (u0 at x0,
            // u0+w at x0+w), so floor(uv) at any fragment center is
            // already the texel the PSX reads — no half-texel shift
            // (one slid every sprite half a native pixel).
            for (v, &(u, vv)) in p.verts[..p.n as usize].iter().zip(&quad_uv) {
                out.push(mk(v.xf, v.yf, u, vv, col_of(v), flags));
            }
        }
        let idx: &[u32] = if p.flags & HF::LINE != 0 || p.n == 4 {
            &[0, 1, 2, 1, 2, 3]
        } else {
            &[0, 1, 2]
        };
        let sc = self.scale;
        let scissor = [
            (p.clip[0] as u32 * sc).min(1024 * sc),
            (p.clip[1] as u32 * sc).min(512 * sc),
            ((p.clip[2] - p.clip[0]).max(0) as u32 * sc).min(1024 * sc),
            ((p.clip[3] - p.clip[1]).max(0) as u32 * sc).min(512 * sc),
        ];
        let semi_mode = ((p.tpage >> 5) & 3) as usize;
        let mc = p.flags & HF::MASK_CHECK != 0;
        let st_pipe = |mode: usize, mc: bool| -> usize {
            match (mode, mc) {
                (1, true) => PIPE_ST1_MC,
                (2, true) => PIPE_ST2_MC,
                // avg/quarter + mask-check can't fold the constant into
                // the alpha trick; approximate by ignoring mask-check
                (m, _) => [PIPE_ST0, PIPE_ST1, PIPE_ST2, PIPE_ST3][m],
            }
        };
        let opaque_pipe = if mc { PIPE_OPAQUE_MC } else { PIPE_OPAQUE };
        // (pipeline, extra shader flags) per draw pass
        let passes: &[(usize, u32)] = if p.flags & HF::TEXTURED != 0 && p.flags & HF::SEMITRANS != 0
        {
            &[
                (opaque_pipe, HF::DRAW_OPAQUE_TEXELS as u32),
                (st_pipe(semi_mode, mc), HF::DRAW_SEMI_TEXELS as u32),
            ]
        } else if p.flags & HF::SEMITRANS != 0 {
            &[(st_pipe(semi_mode, mc), 0)]
        } else {
            &[(opaque_pipe, 0)]
        };
        for &(pipe, extra) in passes {
            let pass_base = self.verts.len() as u32;
            for v in &out {
                let mut v = *v;
                v.flags = flags | extra;
                self.verts.push(v);
            }
            let first_index = self.indices.len() as u32;
            for &i in idx {
                self.indices.push(pass_base + i);
            }
            let count = idx.len() as u32;
            let floor = self.seg_start;
            let can_merge = self.draws.len() > floor;
            if let Some(last) = self.draws.last_mut().filter(|_| can_merge) {
                if last.pipe == pipe && last.scissor == scissor {
                    last.index_count += count;
                    continue;
                }
            }
            self.draws.push(HwDraw {
                pipe,
                scissor,
                first_index,
                index_count: count,
            });
        }
    }

    /// Emit a resolve quad: samples the native VRAM texture per native
    /// pixel and writes it into the scaled target.
    fn emit_resolve(&mut self, x0: u32, y0: u32, x1: u32, y1: u32) {
        let base = self.verts.len() as u32;
        let flags = RESOLVE_F;
        // Filter taps clamp to the resolve rect — packing matches
        // emit_prim's uv_bounds (lo16 | hi16<<16, inclusive).
        let p3 = x0 | ((x1 - 1) << 16);
        let p4 = y0 | ((y1 - 1) << 16);
        let mk = |x: f32, y: f32| GpuVert {
            pos: [x, y],
            uv: [0.0; 2],
            col: [0.0; 4],
            p0: 0,
            p1: 0,
            p2: 0,
            flags,
            p3,
            p4,
        };
        let (fx0, fy0, fx1, fy1) = (x0 as f32, y0 as f32, x1 as f32, y1 as f32);
        self.verts
            .extend_from_slice(&[mk(fx0, fy0), mk(fx1, fy0), mk(fx0, fy1), mk(fx1, fy1)]);
        let first_index = self.indices.len() as u32;
        for &i in &[0u32, 1, 2, 1, 2, 3] {
            self.indices.push(base + i);
        }
        let sc = self.scale;
        self.draws.push(HwDraw {
            pipe: PIPE_OPAQUE,
            scissor: [x0 * sc, y0 * sc, (x1 - x0) * sc, (y1 - y0) * sc],
            first_index,
            index_count: 6,
        });
    }

    /// Replay one frame of ops into `encoder` (egui's pre-pass encoder
    /// — the submit lands before the surface pass that samples the
    /// target). Uploads first, then the draw list.
    fn replay(
        &mut self,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        ops: &[HwOp],
        vram: &[u16],
        texture_filter: u8,
        true_color: bool,
    ) {
        let (tw, th) = (1024 * self.scale, 512 * self.scale);
        queue.write_buffer(
            &self.uniform,
            0,
            bytemuck::cast_slice(&[
                self.scale as f32,
                tw as f32,
                th as f32,
                texture_filter as f32,
                true_color as u8 as f32,
            ]),
        );
        if !self.vram_uploaded {
            self.upload_rect(queue, vram, 0, 0, 1024, 512);
            self.vram_uploaded = true;
        }
        self.verts.clear();
        self.indices.clear();
        self.draws.clear();
        self.stage_bytes.clear();
        self.seg_start = 0;
        let mut segs = vec![HwSeg::default()];
        for op in ops {
            match op {
                HwOp::Upload { x0, y0, x1, y1, data } | HwOp::Resolve { x0, y0, x1, y1, data } => {
                    let (x0, y0) = (*x0 as u32, *y0 as u32);
                    let (x1, y1) = ((*x1 as u32).min(1024), (*y1 as u32).min(512));
                    if x1 <= x0 || y1 <= y0 {
                        continue;
                    }
                    let (w, h) = (x1 - x0, y1 - y0);
                    if data.len() != (w * h) as usize {
                        continue;
                    }
                    if !segs.last().unwrap().draws.is_empty() {
                        let n = self.draws.len();
                        self.seg_start = n;
                        segs.push(HwSeg {
                            copies: Vec::new(),
                            draws: n..n,
                        });
                    }
                    // copy_buffer_to_texture rows are 256-byte aligned.
                    let stride = (w * 2).div_ceil(256) * 256;
                    let off = self.stage_bytes.len() as u64;
                    self.stage_bytes.resize((off as usize) + (stride * h) as usize, 0);
                    for row in 0..h as usize {
                        let dst = off as usize + row * stride as usize;
                        let src = &data[row * w as usize..(row + 1) * w as usize];
                        self.stage_bytes[dst..dst + w as usize * 2]
                            .copy_from_slice(bytemuck::cast_slice(src));
                    }
                    segs.last_mut().unwrap().copies.push((x0, y0, w, h, off, stride));
                    if matches!(op, HwOp::Resolve { .. }) {
                        self.emit_resolve(x0, y0, x1, y1);
                    }
                }
                HwOp::Prim(p) => self.emit_prim(p),
            }
            segs.last_mut().unwrap().draws.end = self.draws.len();
        }
        if !self.stage_bytes.is_empty() {
            let need = self.stage_bytes.len() as u64;
            if need > self.stage_cap {
                self.stage_cap = need.next_power_of_two();
                self.stage = self.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("PSX hw staging"),
                    size: self.stage_cap,
                    usage: wgpu::BufferUsages::COPY_SRC | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                });
            }
            queue.write_buffer(&self.stage, 0, &self.stage_bytes);
        }
        if !self.verts.is_empty() {
            // A replay batch is one emulated frame — or several merged
            // in the mailbox while the view lagged — so the draw buffers
            // grow on demand like the staging buffer (a fixed size made
            // wgpu reject the whole replay once a batch outgrew it).
            let vbytes = (self.verts.len() * std::mem::size_of::<GpuVert>()) as u64;
            if vbytes > self.vbuf.size() {
                self.vbuf = self.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("PSX hw verts"),
                    size: vbytes.next_power_of_two(),
                    usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                });
            }
            let ibytes = (self.indices.len() * 4) as u64;
            if ibytes > self.ibuf.size() {
                self.ibuf = self.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("PSX hw indices"),
                    size: ibytes.next_power_of_two(),
                    usage: wgpu::BufferUsages::INDEX | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                });
            }
            queue.write_buffer(&self.vbuf, 0, bytemuck::cast_slice(&self.verts));
            queue.write_buffer(&self.ibuf, 0, bytemuck::cast_slice(&self.indices));
        }
        for seg in &segs {
            for &(x, y, w, h, off, stride) in &seg.copies {
                encoder.copy_buffer_to_texture(
                    wgpu::TexelCopyBufferInfo {
                        buffer: &self.stage,
                        layout: wgpu::TexelCopyBufferLayout {
                            offset: off,
                            bytes_per_row: Some(stride),
                            rows_per_image: Some(h),
                        },
                    },
                    wgpu::TexelCopyTextureInfo {
                        texture: &self.vram_tex,
                        mip_level: 0,
                        origin: wgpu::Origin3d { x, y, z: 0 },
                        aspect: wgpu::TextureAspect::All,
                    },
                    wgpu::Extent3d {
                        width: w,
                        height: h,
                        depth_or_array_layers: 1,
                    },
                );
            }
            if seg.draws.is_empty() {
                continue;
            }
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("PSX hw pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &self.target_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            pass.set_vertex_buffer(0, self.vbuf.slice(..));
            pass.set_index_buffer(self.ibuf.slice(..), wgpu::IndexFormat::Uint32);
            pass.set_bind_group(0, &self.vram_bind, &[]);
            for d in &self.draws[seg.draws.clone()] {
                pass.set_scissor_rect(d.scissor[0], d.scissor[1], d.scissor[2], d.scissor[3]);
                pass.set_blend_constant(match d.pipe {
                    PIPE_ST0 => wgpu::Color {
                        r: 0.5,
                        g: 0.5,
                        b: 0.5,
                        a: 0.5,
                    },
                    PIPE_ST3 => wgpu::Color {
                        r: 0.25,
                        g: 0.25,
                        b: 0.25,
                        a: 0.25,
                    },
                    _ => wgpu::Color::WHITE,
                });
                pass.set_pipeline(&self.pipes[d.pipe]);
                pass.draw_indexed(d.first_index..d.first_index + d.index_count, 0, 0..1);
            }
        }
    }

    /// The scanout handles the callback needs — the pipeline plus the
    /// sampler-selected bind group (fresh clones are free: Arcs).
    fn scanout_parts(&self, smooth: bool) -> (Arc<wgpu::RenderPipeline>, Arc<wgpu::BindGroup>) {
        (
            self.scanout.clone(),
            if smooth {
                self.bind_linear.clone()
            } else {
                self.bind_nearest.clone()
            },
        )
    }
}

/// Display disabled → black: zero brightness through the plain scanout
/// (keeps the view fade) and no overlay shader (it would re-light it).
fn displayed_adjust<S>(
    display_on: bool,
    adjust: (f32, f32, [f32; 4], f32),
    shader: Option<S>,
) -> ((f32, f32, [f32; 4], f32), Option<S>) {
    if display_on {
        (adjust, shader)
    } else {
        ((0.0, adjust.1, adjust.2, adjust.3), None)
    }
}

/// The paint callback queued per frame — `prepare` replays the op
/// stream into the scaled target (once per published seq; repaints
/// of an unchanged frame cost only the scanout) and writes the
/// crop/adjust uniform; `paint` draws the crop into the dest rect.
pub struct PsxGpuCallback {
    renderer: Arc<Mutex<HwRenderer>>,
    frame: Arc<HwFrame>,
    scanout: Arc<wgpu::RenderPipeline>,
    bind: Arc<wgpu::BindGroup>,
    texture_filter: u8,
    true_color: bool,
    /// brightness, saturation, tint rgb (0..1), fade (view alpha) —
    /// the same `render_adjust` tuple the capture shaders get.
    adjust: (f32, f32, [f32; 4], f32),
    /// Selected overlay shader: draws the scaled target through the
    /// named capture-shader pipeline instead of the built-in scanout.
    /// `None` keeps the plain blit.
    shader: Option<crate::emulation::cap_shader::CapCallback>,
}

impl PsxGpuCallback {
    /// Pull the live frame's replay state out of the shared renderer.
    /// `None` when the renderer can't service the frame (scale
    /// mismatch — the caller recreates it before reaching here).
    pub fn new(
        renderer: Arc<Mutex<HwRenderer>>,
        frame: Arc<HwFrame>,
        texture_filter: u8,
        true_color: bool,
        smooth: bool,
        adjust: (f32, f32, [f32; 4], f32),
        shader: Option<crate::emulation::cap_shader::CapCallback>,
    ) -> Option<Self> {
        let (adjust, shader) = displayed_adjust(frame.display_on, adjust, shader);
        let (scanout, bind) = renderer
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .scanout_parts(smooth);
        Some(Self {
            renderer,
            frame,
            scanout,
            bind,
            texture_filter,
            true_color,
            adjust,
            shader,
        })
    }
}

impl egui_wgpu::CallbackTrait for PsxGpuCallback {
    fn prepare(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        screen_descriptor: &egui_wgpu::ScreenDescriptor,
        egui_encoder: &mut wgpu::CommandEncoder,
        callback_resources: &mut egui_wgpu::CallbackResources,
    ) -> Vec<wgpu::CommandBuffer> {
        let mut r = self.renderer.lock().unwrap_or_else(|p| p.into_inner());
        if r.rendered_seq != self.frame.seq {
            r.replay(
                queue,
                egui_encoder,
                &self.frame.ops,
                &self.frame.vram,
                self.texture_filter,
                self.true_color,
            );
            r.rendered_seq = self.frame.seq;
        }
        // The overlay-shader draw samples the crop-only display
        // texture (see `display_view`) and needs its own uniforms.
        if let Some(s) = &self.shader {
            r.blit_display(queue, egui_encoder, self.frame.crop);
            return s.prepare(device, queue, screen_descriptor, egui_encoder, callback_resources);
        }
        let (x0, y0, x1, y1) = self.frame.crop;
        let sc = r.scale;
        let (bright, sat, tint, fade) = self.adjust;
        queue.write_buffer(
            &r.scanout_uniform,
            0,
            bytemuck::cast_slice(&[
                (x0 * sc) as f32,
                (y0 * sc) as f32,
                ((x1 - x0) * sc) as f32,
                ((y1 - y0) * sc) as f32,
                bright,
                sat,
                r.output_srgb as u8 as f32,
                fade,
                tint[0],
                tint[1],
                tint[2],
                0.0,
            ]),
        );
        Vec::new()
    }

    fn paint(
        &self,
        info: PaintCallbackInfo,
        render_pass: &mut wgpu::RenderPass<'static>,
        callback_resources: &egui_wgpu::CallbackResources,
    ) {
        if let Some(s) = &self.shader {
            s.paint(info, render_pass, callback_resources);
            return;
        }
        // Scissor to the callback rect ∩ egui clip — same math the
        // capture-shader callback uses.
        let vp = info.viewport_in_pixels();
        let clip = info.clip_rect_in_pixels();
        let [sw, sh] = info.screen_size_px;
        let x0 = vp.left_px.max(clip.left_px).clamp(0, sw as i32);
        let y0 = vp.top_px.max(clip.top_px).clamp(0, sh as i32);
        let x1 = vp
            .left_px
            .saturating_add(vp.width_px)
            .min(clip.left_px.saturating_add(clip.width_px))
            .clamp(0, sw as i32);
        let y1 = vp
            .top_px
            .saturating_add(vp.height_px)
            .min(clip.top_px.saturating_add(clip.height_px))
            .clamp(0, sh as i32);
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        let (x0, y0, x1, y1) = (x0 as u32, y0 as u32, x1 as u32, y1 as u32);
        render_pass.set_scissor_rect(x0, y0, x1 - x0, y1 - y0);
        render_pass.set_pipeline(&self.scanout);
        render_pass.set_bind_group(0, &*self.bind, &[]);
        render_pass.draw(0..3, 0..1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(ops: usize, seq: u64) -> HwFrame {
        HwFrame {
            ops: vec![
                HwOp::Resolve {
                    x0: 0,
                    y0: 0,
                    x1: 1,
                    y1: 1,
                    data: Arc::new(vec![0]),
                };
                ops
            ],
            vram: Arc::new(vec![0u16; 4]),
            crop: (0, 0, 640, 240),
            seq,
            display_on: true,
        }
    }

    /// MvSH title: Wolverine is x-mirrored quads (x 160→240 maps
    /// u 83→3). Center-sampled, the right column floored to u=3 — the
    /// atlas neighbour's texel — drawing vertical garbage lines.
    #[test]
    fn flipped_sprite_quad_samples_like_psx() {
        let xy = [(240, 72), (160, 72), (240, 104), (160, 104)];
        let mut uv = [(3.0, 1.0), (83.0, 1.0), (3.0, 33.0), (83.0, 33.0)];
        let mut b = [3, 1, 83, 33];
        sprite_quad_uv_fix(xy, &mut uv, &mut b);
        // u(x) along the top edge, as the GPU interpolates it.
        let u_at = |x: f32| uv[1].0 + (x - 160.0) * (uv[0].0 - uv[1].0) / 80.0;
        for px in [160i32, 200, 239] {
            for f in [0.0625f32, 0.5, 0.9375] {
                let got = u_at(px as f32 + f).clamp(b[0] as f32, b[2] as f32).floor() as i32;
                // PSX: pixel px reads u = 83 - (px - 160).
                assert_eq!(got, 83 - (px - 160), "px {px} sub {f}");
            }
        }
        assert_eq!(b, [4, 1, 83, 32], "bounds = texels the PSX reads");
        // Non-flipped quads keep their UVs; only the bound tightens.
        let xy = [(0, 0), (16, 0), (0, 16), (16, 16)];
        let mut uv = [(0.0, 0.0), (16.0, 0.0), (0.0, 16.0), (16.0, 16.0)];
        let mut b = [0, 0, 16, 16];
        sprite_quad_uv_fix(xy, &mut uv, &mut b);
        assert_eq!(uv[3], (16.0, 16.0));
        assert_eq!(b, [0, 0, 15, 15]);
        // Rotated/skewed mappings are left alone.
        let xy = [(0, 0), (16, 0), (0, 16), (16, 16)];
        let mut uv = [(0.0, 0.0), (0.0, 16.0), (16.0, 0.0), (16.0, 16.0)];
        let mut b = [0, 0, 16, 16];
        sprite_quad_uv_fix(xy, &mut uv, &mut b);
        assert_eq!(b, [0, 0, 16, 16]);
    }

    /// Overlay shaders sample `display_view`: it must hold exactly the
    /// display crop (here the SECOND buffer, y 240..) at uv 0..1 and be
    /// opaque even where the target's alpha (= PSX mask bit) is 0 —
    /// the uv-window-into-VRAM input flickered with every buffer flip
    /// and showed translucent patches.
    #[test]
    fn display_blit_isolates_crop_and_is_opaque() {
        let _gpu_guard = crate::emulation::wgc::GPU_TEST_LOCK.lock().unwrap();
        let inst =
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter = block_on(inst.request_adapter(&wgpu::RequestAdapterOptions::default()))
            .expect("no wgpu adapter");
        let (device, queue) =
            block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
                .expect("no wgpu device");
        let mut r = HwRenderer::new(&device, &queue, 2, wgpu::TextureFormat::Rgba8Unorm);
        let vram = Arc::new(vec![0u16; 1024 * 512]);
        // Buffer A (y 0..8) green, buffer B (y 240..248) red; mask 0.
        let ops = vec![
            HwOp::Resolve { x0: 0, y0: 0, x1: 16, y1: 8, data: Arc::new(vec![0x03E0u16; 128]) },
            HwOp::Resolve { x0: 0, y0: 240, x1: 16, y1: 248, data: Arc::new(vec![0x001Fu16; 128]) },
        ];
        let crop = (0, 240, 16, 248);
        let _ = r.display_view(16, 8);
        let mut enc = device.create_command_encoder(&Default::default());
        r.replay(&queue, &mut enc, &ops, &vram, 0, false);
        r.blit_display(&queue, &mut enc, crop);
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: 256 * 16,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let tex = &r.display.as_ref().unwrap().2;
        assert_eq!((tex.width(), tex.height()), (32, 16), "crop * scale");
        enc.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: tex,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(256),
                    rows_per_image: Some(16),
                },
            },
            wgpu::Extent3d { width: 32, height: 16, depth_or_array_layers: 1 },
        );
        queue.submit([enc.finish()]);
        let (tx, rx) = std::sync::mpsc::channel();
        readback.map_async(wgpu::MapMode::Read, .., move |res| {
            let _ = tx.send(res);
        });
        let _ = device.poll(wgpu::PollType::wait_indefinitely());
        rx.recv().unwrap().expect("map failed");
        let data = readback.get_mapped_range(..).unwrap();
        for (x, y) in [(0usize, 0usize), (31, 0), (0, 15), (31, 15), (16, 8)] {
            let px = &data[y * 256 + x * 4..y * 256 + x * 4 + 4];
            assert!(
                px[0] > 200 && px[1] < 10 && px[2] < 10 && px[3] == 255,
                "({x},{y}) must be buffer B's opaque red, got {px:?}"
            );
        }
    }

    /// Rapid Reload switches the display off for ~2.6 s while its stage
    /// executable initializes; the hw path kept showing the stale faded
    /// frame (looked frozen) where a console shows black.
    #[test]
    fn display_off_scans_out_black() {
        let adj = (1.2, 0.9, [1.0, 0.5, 0.5, 1.0], 0.75);
        let (on, shader) = displayed_adjust(true, adj, Some(7u8));
        assert_eq!((on, shader), (adj, Some(7)));
        let (off, shader) = displayed_adjust(false, adj, Some(7u8));
        assert_eq!(off.0, 0.0, "brightness zero → black");
        assert_eq!(off.3, 0.75, "view fade kept");
        assert_eq!(shader, None, "overlay shader skipped");
        // The flag travels with the newest frame through the mailbox.
        let mut slot = Some(frame(1, 1));
        let mut f2 = frame(1, 2);
        f2.display_on = false;
        merge_frame(&mut slot, f2);
        assert!(!slot.unwrap().display_on);
    }

    /// A batch larger than the initial 8 MiB vertex buffer (frames
    /// merged while the view lagged) must still replay — the fixed
    /// buffer made wgpu reject the whole replay.
    #[test]
    fn replay_grows_draw_buffers_for_large_batches() {
        let _gpu_guard = crate::emulation::wgc::GPU_TEST_LOCK.lock().unwrap();
        let inst =
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter = block_on(inst.request_adapter(&wgpu::RequestAdapterOptions::default()))
            .expect("no wgpu adapter");
        let (device, queue) =
            block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
                .expect("no wgpu device");
        let mut r = HwRenderer::new(&device, &queue, 1, wgpu::TextureFormat::Rgba8Unorm);
        let v = |x: i16, y: i16| aruanpsx::gpu::HwVert {
            x,
            y,
            xf: x as f32,
            yf: y as f32,
            r: 255,
            ..Default::default()
        };
        let tri = HwPrim {
            verts: [v(0, 0), v(8, 0), v(0, 8), aruanpsx::gpu::HwVert::default()],
            n: 3,
            clip: [0, 0, 64, 64],
            ..Default::default()
        };
        let ops: Vec<HwOp> = (0..70_000).map(|_| HwOp::Prim(tri)).collect();
        let before = r.vbuf.size();
        let mut enc = device.create_command_encoder(&Default::default());
        r.replay(&queue, &mut enc, &ops, &Arc::new(vec![0u16; 1024 * 512]), 0, false);
        queue.submit([enc.finish()]);
        let _ = device.poll(wgpu::PollType::wait_indefinitely());
        assert!(
            r.vbuf.size() > before && r.vbuf.size() >= (r.verts.len() * std::mem::size_of::<GpuVert>()) as u64,
            "vertex buffer must grow to fit the batch"
        );
        assert!(r.ibuf.size() >= (r.indices.len() * 4) as u64);
    }

    #[test]
    fn hw_mailbox_merges_unconsumed_frames() {
        // The view lagging a frame must accumulate ops — dropping the
        // stale half of a frame's draws tears the image.
        let mut slot = None;
        merge_frame(&mut slot, frame(3, 1));
        merge_frame(&mut slot, frame(2, 2));
        let f = slot.unwrap();
        assert_eq!(f.ops.len(), 5);
        assert_eq!(f.seq, 2);
    }

    #[test]
    fn hw_mailbox_replace_after_consume() {
        let mut slot = None;
        merge_frame(&mut slot, frame(3, 1));
        let consumed = slot.take();
        assert_eq!(consumed.unwrap().ops.len(), 3);
        merge_frame(&mut slot, frame(1, 2));
        assert_eq!(slot.unwrap().ops.len(), 1);
    }

    /// Minimal spin block_on — same helper shape as cap_shader's.
    fn block_on<F: std::future::Future>(mut fut: F) -> F::Output {
        use std::task::*;
        fn clone(_: *const ()) -> RawWaker {
            RawWaker::new(std::ptr::null(), &VTABLE)
        }
        fn noop(_: *const ()) {}
        static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, noop, noop, noop);
        let waker = unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) };
        let mut cx = Context::from_waker(&waker);
        let mut fut = unsafe { std::pin::Pin::new_unchecked(&mut fut) };
        loop {
            if let Poll::Ready(v) = fut.as_mut().poll(&mut cx) {
                return v;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    /// End-to-end on the real GPU: a VRAM upload + a resolve op and
    /// a flat red triangle must land in the scaled target — this is
    /// the exact "black picture at 2x+" failure mode it guards
    /// (broken WGSL, dead pipeline, lost upload).
    #[test]
    fn hw_replay_draws_into_scaled_target() {
        let _gpu_guard = crate::emulation::wgc::GPU_TEST_LOCK.lock().unwrap();
        let inst =
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter = block_on(inst.request_adapter(&wgpu::RequestAdapterOptions::default()))
            .expect("no wgpu adapter");
        let (device, queue) =
            block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
                .expect("no wgpu device");
        let mut r = HwRenderer::new(&device, &queue, 2, wgpu::TextureFormat::Bgra8UnormSrgb);

        // VRAM: pure green 15-bit (0x03E0) everywhere.
        let vram = Arc::new(vec![0x03E0u16; 1024 * 512]);
        let tri = HwPrim {
            verts: [
                aruanpsx::gpu::HwVert {
                    x: 10,
                    y: 10,
                    xf: 10.0,
                    yf: 10.0,
                    u: 0,
                    v: 0,
                    r: 255,
                    g: 0,
                    b: 0,
                    pad: 0,
                },
                aruanpsx::gpu::HwVert {
                    x: 26,
                    y: 10,
                    xf: 26.0,
                    yf: 10.0,
                    u: 0,
                    v: 0,
                    r: 255,
                    g: 0,
                    b: 0,
                    pad: 0,
                },
                aruanpsx::gpu::HwVert {
                    x: 10,
                    y: 26,
                    xf: 10.0,
                    yf: 26.0,
                    u: 0,
                    v: 0,
                    r: 255,
                    g: 0,
                    b: 0,
                    pad: 0,
                },
                aruanpsx::gpu::HwVert::default(),
            ],
            n: 3,
            pad: 0,
            tpage: 0,
            clut: 0,
            texwin: 0,
            col: 0,
            flags: 0,
            pad2: 0,
            clip: [0, 0, 512, 256],
            uv_bounds: [0; 4],
        };
        let ops = vec![
            HwOp::Resolve {
                x0: 0,
                y0: 0,
                x1: 8,
                y1: 8,
                data: Arc::new(vec![0x03E0u16; 64]),
            },
            HwOp::Prim(tri),
        ];
        let mut enc = device.create_command_encoder(&Default::default());
        r.replay(&queue, &mut enc, &ops, &vram, 0, false);
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: (256 * 64) as u64,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        enc.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &r.target,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(256),
                    rows_per_image: Some(64),
                },
            },
            wgpu::Extent3d {
                width: 64,
                height: 64,
                depth_or_array_layers: 1,
            },
        );
        queue.submit([enc.finish()]);
        let (tx, rx) = std::sync::mpsc::channel();
        readback.map_async(wgpu::MapMode::Read, .., move |res| {
            let _ = tx.send(res);
        });
        let _ = device.poll(wgpu::PollType::wait_indefinitely());
        rx.recv().unwrap().expect("map failed");
        let data = readback.get_mapped_range(..).unwrap();
        // Resolve wrote the native green pixel → scaled target 2x.
        let px = &data[4..8];
        assert!(
            px[1] > 200 && px[0] < 10 && px[2] < 10,
            "resolve pixel should be green, got {px:?}"
        );
        // The flat tri at native (10..26) → scaled (20..52): red.
        let row = 30 * 256;
        let px = &data[row + 24 * 4..row + 24 * 4 + 4];
        assert!(
            px[0] > 200 && px[1] < 10 && px[2] < 10,
            "prim pixel should be red, got {px:?}"
        );
    }

    /// The 4x4 dither must tile at the output resolution. Indexing it
    /// by native pixels (position / internal scale) replicates the
    /// pattern per source pixel — every 1x pixel becomes a block of
    /// identical dithered sub-pixels, visible as speckle on gradients
    /// at 2x+ (DuckStation's "scaled dithering" behavior).
    #[test]
    fn dither_tiles_at_output_resolution() {
        assert!(HW_SHADER.contains("let nx = i32(in.pos.x) & 3;"));
        assert!(HW_SHADER.contains("let ny = i32(in.pos.y) & 3;"));
    }

    /// The filter kernel must center on texel footprints — texel k
    /// owns uv in [k, k+1), so its center is k+0.5. Weighting by
    /// fract(uv) directly puts a 50% right/bottom-neighbor mix at
    /// every texel center: blurry text and sprites bleeding into
    /// adjacent atlas cells.
    #[test]
    fn filtered_texel_centers_on_texel_footprints() {
        assert!(HW_SHADER.contains("let fc = uv - vec2<f32>(0.5);"));
        assert!(!HW_SHADER.contains("let f = fract(uv);"));
    }

    /// Filter mode 2 selects the JINC2 radial kernel — jinc-windowed
    /// jinc keeps edge contrast (readable text) where bilinear's tent
    /// smears it.
    #[test]
    fn jinc2_mode_selects_radial_kernel() {
        assert!(HW_SHADER.contains("uni.tex_filter > 1.5"));
        assert!(HW_SHADER.contains("fn bessel_j1"));
        assert!(HW_SHADER.contains("fn jinc_w"));
    }

    /// True-color mode must skip the 5-bit quantization that bands
    /// gouraud gradients — and the dither that exists only to hide it.
    #[test]
    fn true_color_skips_quantization_and_dither() {
        assert!(HW_SHADER.contains("uni.true_color < 0.5"));
        // The native branch owns both the dither term and the >>3
        // quantize+expand; the else branch keeps the raw 8-bit value.
        assert!(HW_SHADER.contains(">> vec3<u32>(3u)"));
    }

    /// JINC2 fireflies: a fragment whose gather window is mostly
    /// transparent texels ends up with total≈0, and rgb/total
    /// amplifies residue into saturated specks (the "red pixels on
    /// silhouettes" bug in MGS dock). Rule: all-transparent nearest-4
    /// ⇒ discard (native nearest would too), else clamp to the
    /// nearest-4 range.
    #[test]
    fn jinc2_sparse_window_produces_no_firefly() {
        let _gpu_guard = crate::emulation::wgc::GPU_TEST_LOCK.lock().unwrap();
        let inst =
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter = block_on(inst.request_adapter(&wgpu::RequestAdapterOptions::default()))
            .expect("no wgpu adapter");
        let (device, queue) =
            block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
                .expect("no wgpu device");
        let mut r = HwRenderer::new(&device, &queue, 8, wgpu::TextureFormat::Bgra8UnormSrgb);

        // 16bpp texture page at (0,0): transparent except two reddish
        // texels at (2,4) and (2,5).
        let mut vram = vec![0u16; 1024 * 512];
        let reddish = 28u16 | (4 << 5) | (4 << 10);
        vram[4 * 1024 + 2] = reddish;
        vram[5 * 1024 + 2] = reddish;
        let vram = Arc::new(vram);

        let v = |x: i16, y: i16, u: i16, w: i16| aruanpsx::gpu::HwVert {
            x,
            y,
            xf: x as f32,
            yf: y as f32,
            u,
            v: w,
            r: 128,
            g: 128,
            b: 128,
            pad: 0,
        };
        let prim = HwPrim {
            verts: [v(0, 0, 0, 0), v(8, 0, 8, 0), v(0, 8, 0, 8), v(8, 8, 8, 8)],
            n: 4,
            pad: 0,
            tpage: 0x0100,
            clut: 0,
            texwin: 0,
            col: 0,
            flags: 1 | 8, // TEXTURED | RAW
            pad2: 0,
            clip: [0, 0, 320, 240],
            uv_bounds: [0, 0, 8, 8],
        };
        let ops = vec![HwOp::Prim(prim)];
        let mut enc = device.create_command_encoder(&Default::default());
        r.replay(&queue, &mut enc, &ops, &vram, 2, true);
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: (256 * 64) as u64,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        enc.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &r.target,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(256),
                    rows_per_image: Some(64),
                },
            },
            wgpu::Extent3d {
                width: 64,
                height: 64,
                depth_or_array_layers: 1,
            },
        );
        queue.submit([enc.finish()]);
        let (tx, rx) = std::sync::mpsc::channel();
        readback.map_async(wgpu::MapMode::Read, .., move |res| {
            let _ = tx.send(res);
        });
        let _ = device.poll(wgpu::PollType::wait_indefinitely());
        rx.recv().unwrap().expect("map failed");
        let data = readback.get_mapped_range(..).unwrap();
        let px = |x: usize, y: usize| &data[y * 256 + x * 4..y * 256 + x * 4 + 4];
        // Control: a fragment whose nearest-4 contains the texels
        // must draw them (proves the prim actually sampled).
        let drawn = px(18, 42);
        assert!(
            drawn[0] > 150,
            "expected the valid texels to draw red-ish, got {drawn:?}"
        );
        // The sparse-window fragment must NOT amplify into a speck —
        // it should have been discarded (black target behind).
        let speck = px(32, 40);
        assert!(
            speck[0] < 100 && speck[1] < 100 && speck[2] < 100,
            "sparse jinc window amplified into a firefly: {speck:?}"
        );
    }

    /// Silent Hill's blood decals: semi-transparent texels ringed by
    /// transparent ones, drawn additively. jinc's negative lobes made
    /// the weighted semi vote flip at the decal edge, so edge texels
    /// drew in the OPAQUE pass with their raw dark colour — black
    /// outlines in jinc2/clean. Additive can only brighten, so nothing
    /// may come out darker than the background.
    #[test]
    fn jinc_semi_edges_never_draw_opaque() {
        let _gpu_guard = crate::emulation::wgc::GPU_TEST_LOCK.lock().unwrap();
        let inst =
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter = block_on(inst.request_adapter(&wgpu::RequestAdapterOptions::default()))
            .expect("no wgpu adapter");
        let (device, queue) =
            block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
                .expect("no wgpu device");
        let mut r = HwRenderer::new(&device, &queue, 8, wgpu::TextureFormat::Rgba8Unorm);
        // 15bpp page at x=640: a 4x4 blob of dark-red SEMI texels (STP
        // set) at u,v 2..5, transparent (0x0000) everywhere else.
        let mut vram = vec![0u16; 1024 * 512];
        for v in 2..6 {
            for u in 2..6 {
                vram[v * 1024 + 640 + u] = 0x8000 | 2;
            }
        }
        let grey = 16u16 | (16 << 5) | (16 << 10);
        let v = |x: i16, y: i16, u: i16, w: i16| aruanpsx::gpu::HwVert {
            x,
            y,
            xf: x as f32,
            yf: y as f32,
            u,
            v: w,
            r: 128,
            g: 128,
            b: 128,
            pad: 0,
        };
        let semi_add_page = 10 | (1 << 5) | (2 << 7);
        let prim = HwPrim {
            verts: [v(0, 0, 0, 0), v(8, 0, 8, 0), v(0, 8, 0, 8), v(8, 8, 8, 8)],
            n: 4,
            tpage: semi_add_page,
            flags: 1 | 4 | 8, // TEXTURED | SEMITRANS | RAW
            clip: [0, 0, 320, 240],
            uv_bounds: [0, 0, 8, 8],
            ..Default::default()
        };
        let ops = vec![
            HwOp::Resolve { x0: 0, y0: 0, x1: 16, y1: 16, data: Arc::new(vec![grey; 256]) },
            HwOp::Prim(prim),
        ];
        let mut enc = device.create_command_encoder(&Default::default());
        r.replay(&queue, &mut enc, &ops, &Arc::new(vram), 2, true);
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: (256 * 64) as u64,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        enc.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &r.target,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(256),
                    rows_per_image: Some(64),
                },
            },
            wgpu::Extent3d {
                width: 64,
                height: 64,
                depth_or_array_layers: 1,
            },
        );
        queue.submit([enc.finish()]);
        let (tx, rx) = std::sync::mpsc::channel();
        readback.map_async(wgpu::MapMode::Read, .., move |res| {
            let _ = tx.send(res);
        });
        let _ = device.poll(wgpu::PollType::wait_indefinitely());
        rx.recv().unwrap().expect("map failed");
        let data = readback.get_mapped_range(..).unwrap();
        let mut brightened = false;
        for y in 0..64 {
            for x in 0..64 {
                let p = &data[y * 256 + x * 4..y * 256 + x * 4 + 3];
                assert!(
                    p.iter().all(|&c| c >= 120),
                    "({x},{y}) darker than the background — semi texel drew opaque: {p:?}"
                );
                brightened |= p[0] > 140;
            }
        }
        assert!(brightened, "the additive blob must actually draw");
    }

    /// A game rewriting a texture/CLUT between two draws must not
    /// change the first draw: ops replay in order, each Upload carrying
    /// its own pixels. (Uploads used to be applied from one end-of-frame
    /// snapshot before every draw, so animated CLUTs / streamed textures
    /// leaked backwards into earlier draws.)
    #[test]
    fn mid_frame_upload_does_not_leak_into_earlier_draws() {
        let _gpu_guard = crate::emulation::wgc::GPU_TEST_LOCK.lock().unwrap();
        let inst =
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter = block_on(inst.request_adapter(&wgpu::RequestAdapterOptions::default()))
            .expect("no wgpu adapter");
        let (device, queue) =
            block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
                .expect("no wgpu device");
        let mut r = HwRenderer::new(&device, &queue, 2, wgpu::TextureFormat::Bgra8UnormSrgb);

        let red = 0x001Fu16 | 0x8000;
        let green = 0x03E0u16 | 0x8000;
        let vram = Arc::new(vec![0u16; 1024 * 512]);
        let upload = |c: u16| HwOp::Upload {
            x0: 0,
            y0: 0,
            x1: 8,
            y1: 8,
            data: Arc::new(vec![c; 64]),
        };
        let v = |x: i16, u: i16, w: i16, y: i16| aruanpsx::gpu::HwVert {
            x,
            y,
            xf: x as f32,
            yf: y as f32,
            u,
            v: w,
            r: 128,
            g: 128,
            b: 128,
            pad: 0,
        };
        let quad = |x: i16| HwPrim {
            verts: [v(x, 0, 0, 0), v(x + 8, 7, 0, 0), v(x, 0, 7, 8), v(x + 8, 7, 7, 8)],
            n: 4,
            pad: 0,
            tpage: 0x0100,
            clut: 0,
            texwin: 0,
            col: 0,
            flags: 1 | 8,
            pad2: 0,
            clip: [0, 0, 320, 240],
            uv_bounds: [0, 0, 7, 7],
        };
        let ops = vec![
            upload(red),
            HwOp::Prim(quad(0)),
            upload(green),
            HwOp::Prim(quad(16)),
        ];
        let mut enc = device.create_command_encoder(&Default::default());
        r.replay(&queue, &mut enc, &ops, &vram, 0, true);
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: (256 * 64) as u64,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        enc.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &r.target,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(256),
                    rows_per_image: Some(64),
                },
            },
            wgpu::Extent3d {
                width: 64,
                height: 64,
                depth_or_array_layers: 1,
            },
        );
        queue.submit([enc.finish()]);
        let (tx, rx) = std::sync::mpsc::channel();
        readback.map_async(wgpu::MapMode::Read, .., move |res| {
            let _ = tx.send(res);
        });
        let _ = device.poll(wgpu::PollType::wait_indefinitely());
        rx.recv().unwrap().expect("map failed");
        let data = readback.get_mapped_range(..).unwrap();
        let px = |x: usize, y: usize| &data[y * 256 + x * 4..y * 256 + x * 4 + 4];
        let a = px(8, 8);
        assert!(a[0] > 150 && a[1] < 60, "first draw must stay red, got {a:?}");
        let b = px(40, 8);
        assert!(b[1] > 150 && b[0] < 60, "second draw must be green, got {b:?}");
    }

    /// Resolve ops blit the CPU-rasterized framebuffer 1:1 — for
    /// blit-heavy games (2D fighters) they carry the whole visible
    /// frame, so the texture filter must reach them or the combobox
    /// does nothing on exactly those games. Filtered taps clamp to
    /// the resolve rect (no bleeding neighbouring VRAM) and the
    /// bit-15 mask stays nearest-sampled.
    #[test]
    fn resolve_blit_honors_texture_filter() {
        let _gpu_guard = crate::emulation::wgc::GPU_TEST_LOCK.lock().unwrap();
        let inst =
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter = block_on(inst.request_adapter(&wgpu::RequestAdapterOptions::default()))
            .expect("no wgpu adapter");
        let (device, queue) =
            block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
                .expect("no wgpu device");
        let mut r = HwRenderer::new(&device, &queue, 8, wgpu::TextureFormat::Bgra8UnormSrgb);

        // Resolve rect (0,0)-(4,2): black, masked-green, white, red
        // columns (15-bit BGR); a blue sentinel just outside the
        // rect at x=4.
        let cols = [0x0000u16, 0x83E0, 0x7FFF, 0x001F];
        let mut vram = vec![0u16; 1024 * 512];
        for y in 0..2usize {
            for x in 0..4usize {
                vram[y * 1024 + x] = cols[x];
            }
        }
        vram[4] = 0x7C00;
        let vram = Arc::new(vram);
        let mut rect_px = Vec::new();
        for _y in 0..2usize {
            rect_px.extend_from_slice(&cols);
        }
        let ops = vec![HwOp::Resolve {
            x0: 0,
            y0: 0,
            x1: 4,
            y1: 2,
            data: Arc::new(rect_px),
        }];

        let render = |r: &mut HwRenderer, filter: u8| -> Vec<u8> {
            let mut enc = device.create_command_encoder(&Default::default());
            r.replay(&queue, &mut enc, &ops, &vram, filter, false);
            let readback = device.create_buffer(&wgpu::BufferDescriptor {
                label: None,
                size: (256 * 64) as u64,
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            enc.copy_texture_to_buffer(
                wgpu::TexelCopyTextureInfo {
                    texture: &r.target,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyBufferInfo {
                    buffer: &readback,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(256),
                        rows_per_image: Some(64),
                    },
                },
                wgpu::Extent3d {
                    width: 64,
                    height: 64,
                    depth_or_array_layers: 1,
                },
            );
            queue.submit([enc.finish()]);
            let (tx, rx) = std::sync::mpsc::channel();
            readback.map_async(wgpu::MapMode::Read, .., move |res| {
                let _ = tx.send(res);
            });
            let _ = device.poll(wgpu::PollType::wait_indefinitely());
            rx.recv().unwrap().expect("map failed");
            readback.get_mapped_range(..).unwrap().to_vec()
        };
        let px = |d: &[u8], x: usize, y: usize| -> [u8; 4] {
            d[y * 256 + x * 4..y * 256 + x * 4 + 4].try_into().unwrap()
        };

        // Nearest keeps every output px of a native column identical.
        let nearest = render(&mut r, 0);
        assert_eq!(px(&nearest, 4, 8), px(&nearest, 7, 8));
        let filtered = render(&mut r, 1);
        let mid = px(&filtered, 12, 8);
        assert!(mid[1] > 200, "green column must stay green: {mid:?}");
        // The last px of the black column blends toward green.
        let edge = px(&filtered, 7, 8);
        assert!(
            edge[1] > 40 && edge[1] < 220,
            "bilinear must blend the column edge: {edge:?}"
        );
        // Right edge: taps clamp to the rect — the outside blue
        // sentinel must not bleed into the red column.
        let edge_r = px(&filtered, 31, 8);
        assert!(
            edge_r[0] > 200 && edge_r[2] < 40,
            "edge tap must clamp to the resolve rect: {edge_r:?}"
        );
        // Mask bit stays a nearest fetch — binary across the boundary.
        assert_eq!(px(&filtered, 7, 8)[3], 0);
        assert_eq!(px(&filtered, 8, 8)[3], 255);
    }

    /// "Clean" filter: a screen-aligned 1:1 sprite (text, HUD) must keep
    /// crisp texel edges - the blend ramp is ~1 output pixel wide - while
    /// plain bilinear smears the same edge across the whole texel.
    #[test]
    fn clean_filter_keeps_sprite_edges_crisp() {
        let _gpu_guard = crate::emulation::wgc::GPU_TEST_LOCK.lock().unwrap();
        let inst =
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter = block_on(inst.request_adapter(&wgpu::RequestAdapterOptions::default()))
            .expect("no wgpu adapter");
        let (device, queue) =
            block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
                .expect("no wgpu device");

        let red = 0x001Fu16 | 0x8000;
        let green = 0x03E0u16 | 0x8000;
        let mut vram = vec![0u16; 1024 * 512];
        for y in 0..8 {
            for x in 0..8 {
                vram[y * 1024 + x] = if x < 4 { red } else { green };
            }
        }
        let vram = Arc::new(vram);
        let v = |x: i16, u: i16, w: i16, y: i16| aruanpsx::gpu::HwVert {
            x,
            y,
            xf: x as f32,
            yf: y as f32,
            u,
            v: w,
            r: 128,
            g: 128,
            b: 128,
            pad: 0,
        };
        let prim = HwPrim {
            verts: [v(0, 0, 0, 0), v(8, 8, 0, 0), v(0, 0, 8, 8), v(8, 8, 8, 8)],
            n: 4,
            pad: 0,
            tpage: 0x0100,
            clut: 0,
            texwin: 0,
            col: 0,
            flags: 1 | 8,
            pad2: 0,
            clip: [0, 0, 320, 240],
            uv_bounds: [0, 0, 7, 7],
        };
        let render = |mode: u8| -> Vec<u8> {
            let mut r =
                HwRenderer::new(&device, &queue, 4, wgpu::TextureFormat::Bgra8UnormSrgb);
            let mut enc = device.create_command_encoder(&Default::default());
            r.replay(&queue, &mut enc, &[HwOp::Prim(prim)], &vram, mode, true);
            let readback = device.create_buffer(&wgpu::BufferDescriptor {
                label: None,
                size: (256 * 64) as u64,
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            enc.copy_texture_to_buffer(
                wgpu::TexelCopyTextureInfo {
                    texture: &r.target,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyBufferInfo {
                    buffer: &readback,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(256),
                        rows_per_image: Some(64),
                    },
                },
                wgpu::Extent3d {
                    width: 64,
                    height: 64,
                    depth_or_array_layers: 1,
                },
            );
            queue.submit([enc.finish()]);
            let (tx, rx) = std::sync::mpsc::channel();
            readback.map_async(wgpu::MapMode::Read, .., move |res| {
                let _ = tx.send(res);
            });
            let _ = device.poll(wgpu::PollType::wait_indefinitely());
            rx.recv().unwrap().expect("map failed");
            let d = readback.get_mapped_range(..).unwrap().to_vec();
            d
        };
        // x = 15 sits 1 output px left of the red/green boundary (x=16).
        let at = |d: &Vec<u8>, x: usize| d[16 * 256 + x * 4..16 * 256 + x * 4 + 4].to_vec();
        let bilinear = at(&render(1), 15);
        assert!(bilinear[1] > 20, "bilinear should blend here: {bilinear:?}");
        let clean = at(&render(3), 15);
        assert!(
            clean[1] < 12 && clean[0] > 200,
            "clean must keep the sprite texel pure: {clean:?}"
        );
    }

    /// Live-session harness: runs the app's real `psx::Session` (worker
    /// thread, pacing, savestate load, pad path) and replays each
    /// published hw frame through `HwRenderer` the way the view's paint
    /// callback does, saving the rendered crop once per second. Run:
    ///   PSX_LIVE_BIOS=<bin> PSX_LIVE_GAME=<cue> PSX_LIVE_OUT=<prefix>
    ///   [PSX_LIVE_SLOT=n] [PSX_LIVE_SECS=s] [PSX_LIVE_START_AT=s]
    ///   cargo test --release live_session_probe -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live_session_probe() {
        use crate::emulation::psx::{Session, StateReq};
        let (Some(bios), Some(game)) =
            (std::env::var_os("PSX_LIVE_BIOS"), std::env::var_os("PSX_LIVE_GAME"))
        else {
            return;
        };
        let out = std::env::var("PSX_LIVE_OUT").unwrap_or_else(|_| "live".into());
        let env_f = |k: &str| std::env::var(k).ok().and_then(|v| v.parse::<f64>().ok());
        let secs = env_f("PSX_LIVE_SECS").unwrap_or(20.0);
        let start_at = env_f("PSX_LIVE_START_AT");
        let slot = std::env::var("PSX_LIVE_SLOT").ok().and_then(|v| v.parse::<u8>().ok());
        let _gpu_guard = crate::emulation::wgc::GPU_TEST_LOCK.lock().unwrap();
        let inst =
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter = block_on(inst.request_adapter(&wgpu::RequestAdapterOptions::default()))
            .expect("no wgpu adapter");
        let (device, queue) =
            block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
                .expect("no wgpu device");
        let scale = 2u32;
        let mut r = HwRenderer::new(&device, &queue, scale, wgpu::TextureFormat::Bgra8UnormSrgb);
        let s = Session::start(&crate::emulation::psx::Bios::File(std::path::PathBuf::from(&bios)), std::path::Path::new(&game))
            .expect("session start");
        s.set_hw_scale(scale);
        let t0 = std::time::Instant::now();
        let mut loaded = slot.is_none();
        let mut load_t = 0.0f64;
        let mut next_shot = 0.0f64;
        let (mut frames, mut ops_total, mut last_seq, mut max_ops) = (0u64, 0usize, 0u64, 0usize);
        let mut crop = (0u32, 0u32, 320u32, 240u32);
        while t0.elapsed().as_secs_f64() < secs {
            let t = t0.elapsed().as_secs_f64();
            if !loaded && t > 1.0 {
                s.request_state(StateReq::Load(slot.unwrap()));
                loaded = true;
                load_t = t;
            }
            if let Some(m) = s.take_state_msg() {
                println!("[{t:6.2}] state: {m}");
            }
            let press = start_at.is_some_and(|a| loaded && t - load_t >= a && t - load_t < a + 0.15);
            s.set_pad_bits(if press { aruanpsx::buttons::START } else { 0 });
            if let Some(f) = s.take_hw_frame() {
                frames += 1;
                ops_total += f.ops.len();
                max_ops = max_ops.max(f.ops.len());
                last_seq = f.seq;
                crop = f.crop;
                if r.rendered_seq != f.seq {
                    let mut enc = device.create_command_encoder(&Default::default());
                    r.replay(&queue, &mut enc, &f.ops, &f.vram, 0, false);
                    r.rendered_seq = f.seq;
                    queue.submit([enc.finish()]);
                }
            }
            if t >= next_shot {
                next_shot += 1.0;
                println!(
                    "[{t:6.2}] status={:?} hw={} frames={frames} seq={last_seq} ops={ops_total} max_ops={max_ops} crop={crop:?}",
                    s.status(),
                    s.hw_active()
                );
                let bpr = 1024 * scale * 4;
                let readback = device.create_buffer(&wgpu::BufferDescriptor {
                    label: None,
                    size: (bpr * 512 * scale) as u64,
                    usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                });
                let mut enc = device.create_command_encoder(&Default::default());
                enc.copy_texture_to_buffer(
                    wgpu::TexelCopyTextureInfo {
                        texture: &r.target,
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    wgpu::TexelCopyBufferInfo {
                        buffer: &readback,
                        layout: wgpu::TexelCopyBufferLayout {
                            offset: 0,
                            bytes_per_row: Some(bpr),
                            rows_per_image: Some(512 * scale),
                        },
                    },
                    wgpu::Extent3d {
                        width: 1024 * scale,
                        height: 512 * scale,
                        depth_or_array_layers: 1,
                    },
                );
                queue.submit([enc.finish()]);
                let (tx, rx) = std::sync::mpsc::channel();
                readback.map_async(wgpu::MapMode::Read, .., move |res| {
                    let _ = tx.send(res);
                });
                let _ = device.poll(wgpu::PollType::wait_indefinitely());
                rx.recv().unwrap().expect("map failed");
                let data = readback.get_mapped_range(..).unwrap();
                let (cx, cy, cw, ch) = (
                    crop.0 * scale,
                    crop.1 * scale,
                    crop.2.saturating_sub(crop.0) * scale,
                    crop.3.saturating_sub(crop.1) * scale,
                );
                if cw > 0 && ch > 0 {
                    let mut img = Vec::with_capacity((cw * ch * 4) as usize);
                    for y in cy..cy + ch {
                        let row = (y * bpr + cx * 4) as usize;
                        img.extend_from_slice(&data[row..row + (cw * 4) as usize]);
                    }
                    for p in img.chunks_exact_mut(4) {
                        p[3] = 255; // alpha is the mask bit, not opacity
                    }
                    let _ = image::save_buffer(
                        format!("{out}_{:03}.png", t as u32),
                        &img,
                        cw,
                        ch,
                        image::ColorType::Rgba8,
                    );
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(16));
        }
        s.stop();
    }

    /// Offline visual harness — replays a `--hw-dump` capture from
    /// AruanPSX's headless runner through the real renderer at 8x and
    /// writes one PNG per (filter, depth) combo. Run:
    ///   PSX_HW_SHOT=<dump prefix> PSX_HW_OUT=<out prefix>
    ///   cargo test --release hw_shot_render -- --ignored
    #[test]
    #[ignore]
    fn hw_shot_render() {
        use aruanpsx::gpu::{HwOp, HwPrim, HwVert};
        let Some(prefix) = std::env::var_os("PSX_HW_SHOT") else {
            return;
        };
        let prefix = prefix.to_string_lossy().into_owned();
        let out = std::env::var("PSX_HW_OUT").unwrap_or_else(|_| format!("{prefix}_hw"));
        let opbytes = std::fs::read(format!("{prefix}_ops.bin")).expect("ops dump");
        let vram_bytes = std::fs::read(format!("{prefix}_vram.bin")).expect("vram dump");
        let crop: Vec<u32> = std::fs::read_to_string(format!("{prefix}_crop.txt"))
            .expect("crop dump")
            .split_whitespace()
            .map(|s| s.parse().unwrap())
            .collect();
        let vram: Vec<u16> = vram_bytes
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        // Decoder mirrors headless.rs::dump_hw.
        let mut ops = Vec::new();
        let mut i = 0usize;
        let take_u16 = |b: &[u8], i: &mut usize| {
            let v = u16::from_le_bytes([b[*i], b[*i + 1]]);
            *i += 2;
            v
        };
        let take_i16 = |b: &[u8], i: &mut usize| take_u16(b, i) as i16;
        let take_u32 = |b: &[u8], i: &mut usize| {
            let v = u32::from_le_bytes([b[*i], b[*i + 1], b[*i + 2], b[*i + 3]]);
            *i += 4;
            v
        };
        let take_f32 = |b: &[u8], i: &mut usize| f32::from_bits(take_u32(b, i));
        while i < opbytes.len() {
            let tag = opbytes[i];
            i += 1;
            match tag {
                0 | 1 => {
                    let (x0, y0, x1, y1) = (
                        take_u16(&opbytes, &mut i),
                        take_u16(&opbytes, &mut i),
                        take_u16(&opbytes, &mut i),
                        take_u16(&opbytes, &mut i),
                    );
                    let n = ((x1 as usize).min(1024).saturating_sub(x0 as usize))
                        * ((y1 as usize).min(512).saturating_sub(y0 as usize));
                    let data = Arc::new((0..n).map(|_| take_u16(&opbytes, &mut i)).collect::<Vec<_>>());
                    ops.push(if tag == 0 {
                        HwOp::Resolve { x0, y0, x1, y1, data }
                    } else {
                        HwOp::Upload { x0, y0, x1, y1, data }
                    });
                }
                2 => {
                    let mut verts = [HwVert::default(); 4];
                    for v in &mut verts {
                        v.x = take_i16(&opbytes, &mut i);
                        v.y = take_i16(&opbytes, &mut i);
                        v.xf = take_f32(&opbytes, &mut i);
                        v.yf = take_f32(&opbytes, &mut i);
                        v.u = take_i16(&opbytes, &mut i);
                        v.v = take_i16(&opbytes, &mut i);
                        v.r = opbytes[i];
                        v.g = opbytes[i + 1];
                        v.b = opbytes[i + 2];
                        v.pad = opbytes[i + 3];
                        i += 4;
                    }
                    let n = opbytes[i];
                    let pad = opbytes[i + 1];
                    i += 2;
                    let tpage = take_u16(&opbytes, &mut i);
                    let clut = take_u16(&opbytes, &mut i);
                    let texwin = take_u32(&opbytes, &mut i);
                    let col = take_u32(&opbytes, &mut i);
                    let flags = take_u16(&opbytes, &mut i);
                    let pad2 = take_u16(&opbytes, &mut i);
                    let mut clip = [0i16; 4];
                    let mut uv_bounds = [0i16; 4];
                    for c in &mut clip {
                        *c = take_i16(&opbytes, &mut i);
                    }
                    for c in &mut uv_bounds {
                        *c = take_i16(&opbytes, &mut i);
                    }
                    ops.push(HwOp::Prim(HwPrim {
                        verts,
                        n,
                        pad,
                        tpage,
                        clut,
                        texwin,
                        col,
                        flags,
                        pad2,
                        clip,
                        uv_bounds,
                    }));
                }
                t => panic!("bad op tag {t}"),
            }
        }
        let _gpu_guard = crate::emulation::wgc::GPU_TEST_LOCK.lock().unwrap();
        let inst =
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter = block_on(inst.request_adapter(&wgpu::RequestAdapterOptions::default()))
            .expect("no wgpu adapter");
        let (device, queue) =
            block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
                .expect("no wgpu device");
        // PSX_HW_PARITY=1 renders only the native-path mode at 1x so the
        // result can be diffed against the core's own framebuffer.
        let parity = std::env::var_os("PSX_HW_PARITY").is_some();
        let scale = if parity { 1u32 } else { 8u32 };
        let mut r = HwRenderer::new(&device, &queue, scale, wgpu::TextureFormat::Bgra8UnormSrgb);
        let vram = Arc::new(vram);
        let bpr = 1024 * scale * 4;
        // Optional op-range slice (bisect which draw produces an
        // artifact): PSX_HW_OPS=START:END (indices into the dump).
        let range = std::env::var("PSX_HW_OPS").ok().and_then(|s| {
            let (a, b) = s.split_once(':')?;
            Some(a.parse::<usize>().unwrap()..b.parse::<usize>().unwrap())
        });
        let ops: Vec<HwOp> = match &range {
            Some(r) => ops[r.clone()].to_vec(),
            None => ops,
        };
        let modes: &[(u8, bool)] = if parity {
            &[(0, false)]
        } else {
            &[(0, false), (1, false), (2, false), (2, true), (3, true)]
        };
        for &(mode, tc) in modes {
            let mut enc = device.create_command_encoder(&Default::default());
            r.replay(&queue, &mut enc, &ops, &vram, mode, tc);
            let readback = device.create_buffer(&wgpu::BufferDescriptor {
                label: None,
                size: (bpr * 512 * scale) as u64,
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            enc.copy_texture_to_buffer(
                wgpu::TexelCopyTextureInfo {
                    texture: &r.target,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyBufferInfo {
                    buffer: &readback,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(bpr),
                        rows_per_image: Some(512 * scale),
                    },
                },
                wgpu::Extent3d {
                    width: 1024 * scale,
                    height: 512 * scale,
                    depth_or_array_layers: 1,
                },
            );
            queue.submit([enc.finish()]);
            let (tx, rx) = std::sync::mpsc::channel();
            readback.map_async(wgpu::MapMode::Read, .., move |res| {
                let _ = tx.send(res);
            });
            let _ = device.poll(wgpu::PollType::wait_indefinitely());
            rx.recv().unwrap().expect("map failed");
            let data = readback.get_mapped_range(..).unwrap();
            // Save only the display crop (native coords → scaled px).
            let (cx, cy, cw, ch) = (
                crop[0] * scale,
                crop[1] * scale,
                (crop[2] - crop[0]) * scale,
                (crop[3] - crop[1]) * scale,
            );
            // Target alpha carries the PSX mask bit, not display alpha —
            // force opaque so the PNG shows the real RGB everywhere.
            let mut img = Vec::with_capacity((cw * ch * 4) as usize);
            for y in cy..cy + ch {
                let row = (y * bpr + cx * 4) as usize;
                img.extend_from_slice(&data[row..row + (cw * 4) as usize]);
            }
            for p in img.chunks_exact_mut(4) {
                p[3] = 255;
            }
            let path = format!("{out}_m{mode}_tc{}.png", tc as u8);
            image::save_buffer(
                &path,
                &img,
                cw,
                ch,
                image::ColorType::Rgba8,
            )
            .expect("png write");
            println!("wrote {path} ({} ops, {}x{})", ops.len(), cw, ch);
        }
    }
}
