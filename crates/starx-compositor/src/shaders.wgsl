// Starx render graph — all four passes.
//
// Tokens here mirror DESIGN.md. Change them there first, then here.
//
// Colour note: the surface is deliberately NON-sRGB, so values written here are
// displayed as-is. DESIGN.md hex values drop straight in (0x06 -> 6/255) with no
// conversion. Writing them to an sRGB surface would gamma-encode them a second
// time and wash the whole palette out.

struct Uniforms {
    resolution: vec2<f32>,
    cursor:     vec2<f32>,
    panel:      vec4<f32>,   // x, y, w, h in pixels
    direction:  vec2<f32>,   // blur axis: (1,0) horizontal, (0,1) vertical
    _pad:       vec2<f32>,
};

@group(0) @binding(0) var<uniform> u: Uniforms;

const AQUA   = vec3<f32>(0.310, 0.890, 0.757);   // #4FE3C1
const BLUE   = vec3<f32>(0.239, 0.608, 0.914);   // #3D9BE9
const DEEP_T = vec3<f32>(0.024, 0.180, 0.169);   // #062E2B
const DEEP_B = vec3<f32>(0.039, 0.122, 0.239);   // #0A1F3D

// ---------------------------------------------------------------- helpers

// Signed distance to a rounded rectangle. Negative inside, positive outside —
// antialiased corners and shadow falloff both come out of this one function.
fn sd_round_rect(p: vec2<f32>, half_size: vec2<f32>, r: f32) -> f32 {
    let q = abs(p) - half_size + vec2<f32>(r);
    return length(max(q, vec2<f32>(0.0))) + min(max(q.x, q.y), 0.0) - r;
}

// Rec. 709 luma-preserving saturation. The step most glass imitations skip —
// real glass concentrates colour rather than just fogging it.
fn saturate_color(c: vec3<f32>, amount: f32) -> vec3<f32> {
    let luma = dot(c, vec3<f32>(0.2126, 0.7152, 0.0722));
    return mix(vec3<f32>(luma), c, amount);
}

// shadow.cast + shadow.contact. Two falloffs: one wide and offset downward,
// one tight at the edge. A single shadow reads as pasted-on.
fn shadow_at(p: vec2<f32>, center: vec2<f32>, half_size: vec2<f32>, r: f32) -> f32 {
    // `cast` is a reserved word in WGSL — hence `wide`.
    let wide = sd_round_rect(p - center - vec2<f32>(0.0, 18.0), half_size, r);
    let contact = sd_round_rect(p - center - vec2<f32>(0.0, 2.0), half_size, r);
    return (1.0 - smoothstep(-24.0, 52.0, wide)) * 0.55
         + (1.0 - smoothstep(-2.0, 10.0, contact)) * 0.22;
}

// edge.specular fading to edge.hairline down the sides.
fn edge_light(d: f32, y_frac: f32) -> f32 {
    let edge = 1.0 - smoothstep(0.0, 1.8, abs(d));
    return edge * mix(0.10, 0.26, 1.0 - smoothstep(0.0, 0.85, y_frac));
}

// ---------------------------------------------------------------- vertex

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

// Fullscreen triangle, no vertex buffer — cheaper than a quad and no diagonal
// seam where two triangles would meet.
@vertex
fn vs_fullscreen(@builtin(vertex_index) i: u32) -> VsOut {
    var out: VsOut;
    let x = f32((i << 1u) & 2u);
    let y = f32(i & 2u);
    out.uv = vec2<f32>(x, y);
    out.pos = vec4<f32>(x * 2.0 - 1.0, 1.0 - y * 2.0, 0.0, 1.0);
    return out;
}

// ----------------------------------------------------------------- scene
//
// Wallpaper plus the desktop furniture: one window and the dock. These live in
// the scene pass on purpose — the glass panel refracts them, and glass over an
// empty gradient is invisible no matter how correct the maths is.

@fragment
fn fs_scene(in: VsOut) -> @location(0) vec4<f32> {
    let res = u.resolution;
    let p = in.uv * res;

    // --- wallpaper -------------------------------------------------------
    var col = mix(DEEP_T, DEEP_B, clamp(in.uv.x * 0.45 + in.uv.y * 0.75, 0.0, 1.0));

    let aspect = res.x / max(res.y, 1.0);
    var q = in.uv; q.x = q.x * aspect;
    let da = 1.0 - smoothstep(0.0, 0.60, distance(q, vec2<f32>(0.72 * aspect, 0.18)));
    let db = 1.0 - smoothstep(0.0, 0.55, distance(q, vec2<f32>(0.22 * aspect, 0.82)));
    col += AQUA * da * da * 0.10;
    col += BLUE * db * db * 0.09;

    // --- window ----------------------------------------------------------
    let win_c = vec2<f32>(res.x * 0.40, res.y * 0.44);
    let win_h = vec2<f32>(min(res.x * 0.22, 300.0), min(res.y * 0.26, 210.0));
    let win_d = sd_round_rect(p - win_c, win_h, 18.0);   // radius.window

    col = mix(col, vec3<f32>(0.0), shadow_at(p, win_c, win_h, 18.0) * step(0.0, win_d));

    let in_win = 1.0 - smoothstep(-1.0, 1.0, win_d);
    if (in_win > 0.001) {
        let local = p - (win_c - win_h);           // 0,0 at window top-left
        var w = mix(col, vec3<f32>(1.0), 0.09) + vec3<f32>(0.012, 0.030, 0.028);

        // title bar: a hairline divider and three dots, the leftmost live
        if (local.y < 42.0) {
            w += vec3<f32>(0.018);
            for (var i = 0; i < 3; i = i + 1) {
                let dot_c = vec2<f32>(20.0 + f32(i) * 16.0, 21.0);
                let dd = distance(local, dot_c) - 5.0;
                let m = 1.0 - smoothstep(-1.0, 1.0, dd);
                let tint = select(vec3<f32>(0.62), AQUA, i == 0);
                w = mix(w, tint, m * 0.85);
            }
        }
        if (abs(local.y - 42.0) < 0.6) { w += vec3<f32>(0.05); }

        // content: a heading block and three text lines
        let head = sd_round_rect(local - vec2<f32>(20.0 + 96.0, 74.0), vec2<f32>(96.0, 9.0), 4.0);
        w = mix(w, mix(AQUA, vec3<f32>(1.0), 0.35), (1.0 - smoothstep(-1.0, 1.0, head)) * 0.75);

        for (var i = 0; i < 3; i = i + 1) {
            let wdt = 130.0 - f32(i) * 28.0;
            let bar = sd_round_rect(local - vec2<f32>(20.0 + wdt, 112.0 + f32(i) * 18.0),
                                    vec2<f32>(wdt, 3.5), 2.0);
            w = mix(w, vec3<f32>(0.75), (1.0 - smoothstep(-1.0, 1.0, bar)) * 0.30);
        }

        w += vec3<f32>(edge_light(win_d, local.y / (win_h.y * 2.0)));
        col = mix(col, w, in_win);
    }

    // --- dock ------------------------------------------------------------
    let n_apps = 5;
    let slot = 52.0;
    let dock_h = vec2<f32>(f32(n_apps) * slot * 0.5 + 9.0, 33.0);
    let dock_c = vec2<f32>(res.x * 0.5, res.y - 24.0 - dock_h.y);   // gap.edge
    let dock_d = sd_round_rect(p - dock_c, dock_h, 17.0);           // radius.panel

    col = mix(col, vec3<f32>(0.0), shadow_at(p, dock_c, dock_h, 17.0) * step(0.0, dock_d));

    let in_dock = 1.0 - smoothstep(-1.0, 1.0, dock_d);
    if (in_dock > 0.001) {
        var d = mix(col, vec3<f32>(1.0), 0.10) + vec3<f32>(0.014, 0.034, 0.032);

        let first = dock_c.x - dock_h.x + 9.0 + slot * 0.5;
        for (var i = 0; i < n_apps; i = i + 1) {
            let c = vec2<f32>(first + f32(i) * slot, dock_c.y);
            let ad = sd_round_rect(p - c, vec2<f32>(21.0), 10.0);   // radius.control
            let m = 1.0 - smoothstep(-1.0, 1.0, ad);
            var tint = vec3<f32>(0.30, 0.42, 0.44);
            if (i == 0) { tint = AQUA; }
            if (i == 1) { tint = BLUE; }
            d = mix(d, tint * 0.85, m * 0.80);
        }

        d += vec3<f32>(edge_light(dock_d, (p.y - (dock_c.y - dock_h.y)) / (dock_h.y * 2.0)));
        col = mix(col, d, in_dock);
    }

    return vec4<f32>(col, 1.0);
}

// ------------------------------------------------------------------ blur

// Separable Gaussian, 9 taps, run twice. Two 1D passes cost O(2n) samples where
// a single 2D kernel costs O(n*n) — at 28px that is the difference between
// viable and not.
@group(0) @binding(1) var src_tex: texture_2d<f32>;
@group(0) @binding(2) var src_smp: sampler;

@fragment
fn fs_blur(in: VsOut) -> @location(0) vec4<f32> {
    let step_px = u.direction / u.resolution * 28.0;   // glass.blur
    let w = array<f32, 5>(0.2270270, 0.1945946, 0.1216216, 0.0540541, 0.0162162);

    var acc = textureSample(src_tex, src_smp, in.uv).rgb * w[0];
    for (var i = 1; i < 5; i = i + 1) {
        let o = step_px * f32(i) * 0.55;
        acc += textureSample(src_tex, src_smp, in.uv + o).rgb * w[i];
        acc += textureSample(src_tex, src_smp, in.uv - o).rgb * w[i];
    }
    return vec4<f32>(acc, 1.0);
}

// ------------------------------------------------------------- composite

@group(0) @binding(3) var sharp_tex: texture_2d<f32>;

@fragment
fn fs_composite(in: VsOut) -> @location(0) vec4<f32> {
    let p = in.uv * u.resolution;
    var col = textureSample(sharp_tex, src_smp, in.uv).rgb;

    let center = u.panel.xy + u.panel.zw * 0.5;
    let half_size = u.panel.zw * 0.5;
    let d = sd_round_rect(p - center, half_size, 16.0);   // radius.panel

    col = mix(col, vec3<f32>(0.0), shadow_at(p, center, half_size, 16.0) * step(0.0, d));

    let inside = 1.0 - smoothstep(-1.0, 1.0, d);
    if (inside > 0.001) {
        var g = textureSample(src_tex, src_smp, in.uv).rgb;
        g = saturate_color(g, 1.80);                       // glass.saturate
        g = mix(g, vec3<f32>(1.0), 0.07);                  // glass.tint
        g += vec3<f32>(edge_light(d, (p.y - (center.y - half_size.y)) / (half_size.y * 2.0)));
        col = mix(col, g, inside);
    }

    return vec4<f32>(col, 1.0);
}
