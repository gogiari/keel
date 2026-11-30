struct Uniforms {
    viewport: vec2<f32>,
    _pad: vec2<f32>,
}

struct GpuLayer {
    transform_opacity: vec4<f32>, // dx, dy, opacity, clip_enabled
    clip_rect: vec4<f32>,         // min_x, min_y, max_x, max_y (CSS px)
    clip_radii: vec4<f32>,        // tl, tr, br, bl (CSS px)
    affine: vec4<f32>,            // m00, m01, m10, m11
}

struct GpuGradient {
    params: vec4<f32>,                   // angle_rad, stop_count, flags (bit0=repeating, bit1=radial), opacity
    extra: vec4<f32>,                    // radial: [cx_from_center, cy_from_center, rx, ry]
    stop_colors: array<vec4<f32>, 8>,    // rgba 0..1
    stop_positions: array<vec4<f32>, 2>, // stops 0..3 in [0], stops 4..7 in [1]
}

@group(0) @binding(0)
var<uniform> u: Uniforms;
@group(0) @binding(1)
var<storage, read> layers: array<GpuLayer>;
@group(0) @binding(2)
var<storage, read> gradients: array<GpuGradient>;

struct QuadInstance {
    @location(0) bounds: vec4<f32>,       // x, y, w, h (CSS px)
    @location(1) bg_color: vec4<f32>,     // rgba 0..1 (or shadow rgba for quad_kind == 1)
    @location(2) border_colors: vec4<u32>,// packed RGBA8: top, right, bottom, left
    @location(3) radii: vec4<f32>,        // tl, tr, br, bl
    @location(4) border_width: vec4<f32>, // top, right, bottom, left (or [shw, shh, blur, 0] for shadow)
    @location(5) quad_info: vec4<u32>,    // [layer_id, gradient_id, quad_kind, flags]
}

struct VsOut {
    @builtin(position) clip_pos: vec4<f32>,
    @location(0) local_pos: vec2<f32>,
    @location(1) size: vec2<f32>,
    @location(2) bg_color: vec4<f32>,
    @location(3) @interpolate(flat) border_colors: vec4<u32>,
    @location(4) radii: vec4<f32>,
    @location(5) border_width: vec4<f32>,
    @location(6) world_pos: vec2<f32>,
    @location(7) @interpolate(flat) clip_rect: vec4<f32>,
    @location(8) @interpolate(flat) clip_radii: vec4<f32>,
    @location(9) @interpolate(flat) layer_info: vec2<f32>, // clip_enabled, layer_opacity
    @location(10) @interpolate(flat) quad_meta: vec3<u32>, // gradient_id, quad_kind, flags
}

const NO_GRADIENT: u32 = 0xffffffffu;
const QUAD_KIND_SHADOW: u32 = 1u;
const QUAD_KIND_INSET_SHADOW: u32 = 2u;
const QUAD_KIND_CHECKMARK: u32 = 3u;

@vertex
fn vs_main(@builtin(vertex_index) vid: u32, inst: QuadInstance) -> VsOut {
    var corners = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 1.0),
        vec2<f32>(0.0, 1.0),
    );
    let c = corners[vid];
    let max_idx = arrayLength(&layers) - 1u;
    let layer = layers[min(inst.quad_info.x, max_idx)];
    let size = inst.bounds.zw;
    let raw_pos = inst.bounds.xy + c * size;
    let pos = vec2<f32>(
        layer.affine.x * raw_pos.x + layer.affine.y * raw_pos.y + layer.transform_opacity.x,
        layer.affine.z * raw_pos.x + layer.affine.w * raw_pos.y + layer.transform_opacity.y,
    );
    let ndc = vec2<f32>(
        (pos.x / u.viewport.x) * 2.0 - 1.0,
        1.0 - (pos.y / u.viewport.y) * 2.0,
    );
    let layer_opacity = layer.transform_opacity.z;

    var out: VsOut;
    out.clip_pos = vec4<f32>(ndc, 0.0, 1.0);
    out.local_pos = c * size;
    out.size = size;
    out.bg_color = vec4<f32>(inst.bg_color.rgb, inst.bg_color.a * layer_opacity);
    out.border_colors = inst.border_colors;
    out.radii = inst.radii;
    out.border_width = inst.border_width;
    out.world_pos = pos;
    out.clip_rect = layer.clip_rect;
    out.clip_radii = layer.clip_radii;
    out.layer_info = vec2<f32>(layer.transform_opacity.w, layer_opacity);
    out.quad_meta = vec3<u32>(inst.quad_info.y, inst.quad_info.z, inst.quad_info.w);
    return out;
}

fn sdf_rounded_rect(p: vec2<f32>, half_size: vec2<f32>, radii: vec4<f32>) -> f32 {
    let r = select(
        select(radii.x, radii.w, p.y > 0.0),
        select(radii.y, radii.z, p.y > 0.0),
        p.x > 0.0
    );
    let clamped_r = min(r, min(half_size.x, half_size.y));
    let q = abs(p) - half_size + vec2<f32>(clamped_r, clamped_r);
    return min(max(q.x, q.y), 0.0) + length(max(q, vec2<f32>(0.0, 0.0))) - clamped_r;
}

// Signed distance to the inner (padding-box) rounded rect with exact per-corner elliptical radii
// derived from outer radii minus adjacent horizontal/vertical border widths (CSS Backgrounds §5.3).
fn sdf_inner_rounded_rect(
    p_inner: vec2<f32>,
    inner_half: vec2<f32>,
    outer_half: vec2<f32>,
    outer_radii: vec4<f32>,
    bw: vec4<f32>, // top, right, bottom, left
) -> f32 {
    let r_out = select(
        select(outer_radii.x, outer_radii.w, p_inner.y > 0.0),
        select(outer_radii.y, outer_radii.z, p_inner.y > 0.0),
        p_inner.x > 0.0
    );
    let clamped_out = min(r_out, min(outer_half.x, outer_half.y));
    let bw_h = select(bw.w, bw.y, p_inner.x > 0.0);
    let bw_v = select(bw.x, bw.z, p_inner.y > 0.0);
    let rx = min(max(clamped_out - bw_h, 0.0), inner_half.x);
    let ry = min(max(clamped_out - bw_v, 0.0), inner_half.y);

    let ap = abs(p_inner);
    let q = ap - inner_half + vec2<f32>(rx, ry);
    if q.x <= 0.0 || q.y <= 0.0 {
        let d = ap - inner_half;
        return max(d.x, d.y);
    }
    if rx <= 0.001 || ry <= 0.001 {
        return length(max(ap - inner_half, vec2<f32>(0.0, 0.0)));
    }
    let k0 = length(q / vec2<f32>(rx, ry));
    if k0 < 0.001 {
        return -min(rx, ry);
    }
    let k1 = length(q / vec2<f32>(rx * rx, ry * ry));
    return k0 * (k0 - 1.0) / max(k1, 1e-6);
}

fn stop_pos(p0: vec4<f32>, p1: vec4<f32>, idx: u32) -> f32 {
    switch idx {
        case 0u: { return p0.x; }
        case 1u: { return p0.y; }
        case 2u: { return p0.z; }
        case 3u: { return p0.w; }
        case 4u: { return p1.x; }
        case 5u: { return p1.y; }
        case 6u: { return p1.z; }
        default: { return p1.w; }
    }
}

fn evaluate_gradient(grad_idx: u32, p: vec2<f32>, size: vec2<f32>) -> vec4<f32> {
    let safe_idx = min(grad_idx, arrayLength(&gradients) - 1u);
    let params = gradients[safe_idx].params;
    let count = u32(clamp(params.y, 1.0, 8.0));
    let flags_u = u32(max(params.z, 0.0) + 0.5);
    let repeating = (flags_u & 1u) != 0u;
    let is_radial = (flags_u & 2u) != 0u;
    let grad_opacity = params.w;

    var t: f32;
    if is_radial {
        let extra = gradients[safe_idx].extra;
        let center = extra.xy;
        let radii = max(extra.zw, vec2<f32>(1e-5, 1e-5));
        t = length((p - center) / radii);
    } else {
        let angle = params.x;
        let sin_a = sin(angle);
        let cos_a = cos(angle);
        let grad_len = abs(size.x * sin_a) + abs(size.y * cos_a);
        let dir = vec2<f32>(sin_a, -cos_a);
        t = dot(p, dir) / max(grad_len, 1e-5) + 0.5;
    }

    let p0 = gradients[safe_idx].stop_positions[0];
    let p1 = gradients[safe_idx].stop_positions[1];
    let first_p = stop_pos(p0, p1, 0u);
    let last_p = stop_pos(p0, p1, count - 1u);

    if repeating && last_p > first_p + 1e-5 {
        let span = last_p - first_p;
        t = first_p + fract((t - first_p) / span) * span;
    }

    if t <= first_p || count == 1u {
        let c = gradients[safe_idx].stop_colors[0];
        return vec4<f32>(c.rgb, c.a * grad_opacity);
    }
    if t >= last_p {
        let c = gradients[safe_idx].stop_colors[count - 1u];
        return vec4<f32>(c.rgb, c.a * grad_opacity);
    }

    var prev_pos = first_p;
    var prev_col = gradients[safe_idx].stop_colors[0];
    for (var i = 1u; i < count; i = i + 1u) {
        let cur_pos = stop_pos(p0, p1, i);
        let cur_col = gradients[safe_idx].stop_colors[i];
        if t <= cur_pos {
            let seg = max(cur_pos - prev_pos, 1e-6);
            let f = clamp((t - prev_pos) / seg, 0.0, 1.0);
            let pm0 = vec4<f32>(prev_col.rgb * prev_col.a, prev_col.a);
            let pm1 = vec4<f32>(cur_col.rgb * cur_col.a, cur_col.a);
            let pm = mix(pm0, pm1, f);
            let rgb = select(vec3<f32>(0.0), pm.rgb / pm.a, pm.a > 1e-5);
            return vec4<f32>(rgb, pm.a * grad_opacity);
        }
        prev_pos = cur_pos;
        prev_col = cur_col;
    }

    let c = gradients[safe_idx].stop_colors[count - 1u];
    return vec4<f32>(c.rgb, c.a * grad_opacity);
}

fn sdf_segment(p: vec2<f32>, a: vec2<f32>, b: vec2<f32>) -> f32 {
    let pa = p - a;
    let ba = b - a;
    let h = clamp(dot(pa, ba) / max(dot(ba, ba), 1e-6), 0.0, 1.0);
    return length(pa - ba * h);
}

fn unpack_u8_radii(packed: u32) -> vec4<f32> {
    return vec4<f32>(
        f32(packed & 0xffu),
        f32((packed >> 8u) & 0xffu),
        f32((packed >> 16u) & 0xffu),
        f32((packed >> 24u) & 0xffu),
    );
}

// Fast Abramowitz & Stegun error function approximation (Evan Wallace / GPUI shadow shader).
fn erf_approx(x: vec2<f32>) -> vec2<f32> {
    let s = sign(x);
    let a = abs(x);
    let t = 1.0 + (0.278393 + (0.230389 + 0.078108 * (a * a)) * a) * a;
    let t2 = t * t;
    return s - s / (t2 * t2);
}

fn rounded_box_shadow_x(x: f32, y: f32, sigma: f32, corner: f32, half_size: vec2<f32>) -> f32 {
    let delta = min(half_size.y - corner - abs(y), 0.0);
    let curved = half_size.x - corner + sqrt(max(0.0, corner * corner - delta * delta));
    let integral = 0.5 + 0.5 * erf_approx(vec2<f32>(x + curved, x - curved) * (0.70710678118 / sigma));
    return integral.x - integral.y;
}

fn rounded_box_shadow(p: vec2<f32>, half_size: vec2<f32>, sigma: f32, corner: f32) -> f32 {
    let low = p.y - half_size.y;
    let high = p.y + half_size.y;
    let start = clamp(-3.0 * sigma, low, high);
    let end = clamp(3.0 * sigma, low, high);
    let span = end - start;
    if span <= 1e-5 {
        return 0.0;
    }
    let step = span * 0.25;
    var y = start + step * 0.5;
    var value = 0.0;
    for (var i = 0; i < 4; i = i + 1) {
        value += rounded_box_shadow_x(p.x, p.y - y, sigma, corner, half_size)
            * exp(-0.5 * (y * y) / (sigma * sigma));
        y += step;
    }
    return clamp(value * (step / (2.50662827463 * sigma)), 0.0, 1.0);
}

fn select_border_color(
    local_pos: vec2<f32>,
    size: vec2<f32>,
    bw: vec4<f32>,
    border_colors: vec4<u32>,
    layer_opacity: f32,
) -> vec4<f32> {
    let big = 1e9;
    let t_top = select(big, local_pos.y / bw.x, bw.x > 0.001);
    let t_right = select(big, (size.x - local_pos.x) / bw.y, bw.y > 0.001);
    let t_bottom = select(big, (size.y - local_pos.y) / bw.z, bw.z > 0.001);
    let t_left = select(big, local_pos.x / bw.w, bw.w > 0.001);

    var best_t = t_top;
    var packed = border_colors.x;
    if t_right < best_t {
        best_t = t_right;
        packed = border_colors.y;
    }
    if t_bottom < best_t {
        best_t = t_bottom;
        packed = border_colors.z;
    }
    if t_left < best_t {
        packed = border_colors.w;
    }
    let c = unpack4x8unorm(packed);
    return vec4<f32>(c.rgb, c.a * layer_opacity);
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let half_size = in.size * 0.5;
    let p = in.local_pos - half_size;
    // Compute screen-space derivatives in uniform control flow before any clip/kind discard.
    let aa_world = max(max(fwidth(in.world_pos.x), fwidth(in.world_pos.y)), 0.5);
    let aa = max(max(fwidth(in.local_pos.x), fwidth(in.local_pos.y)), 0.25);

    var clip_alpha = 1.0;
    if in.layer_info.x > 0.5 {
        if in.world_pos.x < in.clip_rect.x
            || in.world_pos.y < in.clip_rect.y
            || in.world_pos.x > in.clip_rect.z
            || in.world_pos.y > in.clip_rect.w
        {
            discard;
        }
        let max_cr = max(max(in.clip_radii.x, in.clip_radii.y), max(in.clip_radii.z, in.clip_radii.w));
        if max_cr > 0.001 {
            let clip_half = (in.clip_rect.zw - in.clip_rect.xy) * 0.5;
            let clip_center = (in.clip_rect.xy + in.clip_rect.zw) * 0.5;
            let clip_dist = sdf_rounded_rect(in.world_pos - clip_center, clip_half, in.clip_radii);
            clip_alpha = 1.0 - smoothstep(-aa_world * 0.5, aa_world * 0.5, clip_dist);
            if clip_alpha <= 0.001 {
                discard;
            }
        }
    }

    // Analytic Gaussian-blurred rounded-rect outer box-shadow quad (masked outside element's own border-box).
    if in.quad_meta.y == QUAD_KIND_SHADOW {
        let shadow_half = in.border_width.xy;
        let blur_radius = in.border_width.z;
        let spread = in.border_width.w;
        var shadow_cov: f32;
        if blur_radius <= 0.5 {
            let d = sdf_rounded_rect(p, shadow_half, in.radii);
            shadow_cov = 1.0 - smoothstep(-aa * 0.5, aa * 0.5, d);
        } else {
            let sigma = blur_radius * 0.5;
            let corner_r = select(
                select(in.radii.x, in.radii.w, p.y > 0.0),
                select(in.radii.y, in.radii.z, p.y > 0.0),
                p.x > 0.0
            );
            let clamped_r = min(corner_r, min(shadow_half.x, shadow_half.y));
            shadow_cov = rounded_box_shadow(p, shadow_half, sigma, clamped_r);
        }
        // Mask out interior of the element's own rounded border-box (CSS Backgrounds §7.1).
        let box_off = vec2<f32>(bitcast<f32>(in.border_colors.x), bitcast<f32>(in.border_colors.y));
        let box_half = vec2<f32>(bitcast<f32>(in.border_colors.z), bitcast<f32>(in.border_colors.w));
        if box_half.x > 0.0 && box_half.y > 0.0 {
            var elem_radii: vec4<f32>;
            if spread < 0.0 {
                elem_radii = unpack_u8_radii(in.quad_meta.z);
            } else {
                elem_radii = vec4<f32>(
                    select(0.0, max(in.radii.x - spread, 0.0), in.radii.x > 0.001),
                    select(0.0, max(in.radii.y - spread, 0.0), in.radii.y > 0.001),
                    select(0.0, max(in.radii.z - spread, 0.0), in.radii.z > 0.001),
                    select(0.0, max(in.radii.w - spread, 0.0), in.radii.w > 0.001),
                );
            }
            let d_box = sdf_rounded_rect(p - box_off, box_half, elem_radii);
            let outside_mask = smoothstep(-aa * 0.5, aa * 0.5, d_box);
            shadow_cov *= outside_mask;
        }
        let out_a = in.bg_color.a * shadow_cov * clip_alpha;
        if out_a <= 0.001 {
            discard;
        }
        return vec4<f32>(in.bg_color.rgb, out_a);
    }

    // Analytic Gaussian-blurred rounded-rect inset box-shadow quad (clipped inside padding-box).
    if in.quad_meta.y == QUAD_KIND_INSET_SHADOW {
        let pad_half = in.border_width.xy;
        let blur_radius = in.border_width.z;
        let spread = in.border_width.w;
        let d_pad = sdf_rounded_rect(p, pad_half, in.radii);
        let inside_pad = 1.0 - smoothstep(-aa * 0.5, aa * 0.5, d_pad);
        if inside_pad <= 0.001 {
            discard;
        }
        let offset = vec2<f32>(bitcast<f32>(in.border_colors.x), bitcast<f32>(in.border_colors.y));
        let cutout_half = vec2<f32>(bitcast<f32>(in.border_colors.z), bitcast<f32>(in.border_colors.w));
        let p_cut = p - offset;
        let cutout_radii = vec4<f32>(
            select(0.0, max(in.radii.x - spread, 0.0), in.radii.x > 0.001),
            select(0.0, max(in.radii.y - spread, 0.0), in.radii.y > 0.001),
            select(0.0, max(in.radii.z - spread, 0.0), in.radii.z > 0.001),
            select(0.0, max(in.radii.w - spread, 0.0), in.radii.w > 0.001),
        );
        var shadow_cov: f32;
        if cutout_half.x <= 0.0 || cutout_half.y <= 0.0 {
            shadow_cov = 1.0;
        } else if blur_radius <= 0.5 {
            let d_cut = sdf_rounded_rect(p_cut, cutout_half, cutout_radii);
            shadow_cov = smoothstep(-aa * 0.5, aa * 0.5, d_cut);
        } else {
            let sigma = blur_radius * 0.5;
            let corner_r = select(
                select(cutout_radii.x, cutout_radii.w, p_cut.y > 0.0),
                select(cutout_radii.y, cutout_radii.z, p_cut.y > 0.0),
                p_cut.x > 0.0
            );
            let clamped_r = min(corner_r, min(cutout_half.x, cutout_half.y));
            shadow_cov = 1.0 - rounded_box_shadow(p_cut, cutout_half, sigma, clamped_r);
        }
        let out_a = in.bg_color.a * shadow_cov * inside_pad * clip_alpha;
        if out_a <= 0.001 {
            discard;
        }
        return vec4<f32>(in.bg_color.rgb, out_a);
    }

    // Crisp anti-aliased checkmark SDF for native checked `<input type="checkbox">`.
    if in.quad_meta.y == QUAD_KIND_CHECKMARK {
        let min_dim = max(min(in.size.x, in.size.y), 1.0);
        let a = in.size * vec2<f32>(0.22, 0.53);
        let b = in.size * vec2<f32>(0.42, 0.73);
        let c_pt = in.size * vec2<f32>(0.78, 0.29);
        let d = min(sdf_segment(in.local_pos, a, b), sdf_segment(in.local_pos, b, c_pt));
        let half_stroke = max(min_dim * 0.09, 0.9);
        let cov = 1.0 - smoothstep(half_stroke - aa * 0.6, half_stroke + aa * 0.6, d);
        let out_a = in.bg_color.a * cov * clip_alpha;
        if out_a <= 0.001 {
            discard;
        }
        return vec4<f32>(in.bg_color.rgb, out_a);
    }

    let dist = sdf_rounded_rect(p, half_size, in.radii);
    let outer_alpha = 1.0 - smoothstep(-aa * 0.5, aa * 0.5, dist);
    if outer_alpha <= 0.001 {
        discard;
    }

    // Background fill: solid bg_color, optionally with a linear or radial gradient composited over it.
    var bg_premul = vec4<f32>(in.bg_color.rgb * in.bg_color.a, in.bg_color.a);
    if in.quad_meta.x != NO_GRADIENT {
        let g = evaluate_gradient(in.quad_meta.x, p, in.size);
        let g_a = g.a * in.layer_info.y;
        let g_premul = vec4<f32>(g.rgb * g_a, g_a);
        bg_premul = g_premul + bg_premul * (1.0 - g_a);
    }

    let max_bw = max(max(in.border_width.x, in.border_width.y), max(in.border_width.z, in.border_width.w));
    if max_bw > 0.001 {
        let bw = in.border_width;
        let inner_size = in.size - vec2<f32>(bw.w + bw.y, bw.x + bw.z);
        var inner_dist: f32;
        if inner_size.x <= 0.0 || inner_size.y <= 0.0 {
            inner_dist = 1000.0;
        } else {
            let inner_half = inner_size * 0.5;
            let inner_center = vec2<f32>(bw.w, bw.x) + inner_half;
            inner_dist = sdf_inner_rounded_rect(
                in.local_pos - inner_center,
                inner_half,
                half_size,
                in.radii,
                bw,
            );
        }
        let border_mix = smoothstep(-aa * 0.5, aa * 0.5, inner_dist);
        if border_mix > 0.001 {
            let bd = select_border_color(in.local_pos, in.size, bw, in.border_colors, in.layer_info.y);
            let bd_premul = vec4<f32>(bd.rgb * bd.a, bd.a) * border_mix;
            let out_premul = bd_premul + bg_premul * (1.0 - bd_premul.a);
            let final_a = out_premul.a * outer_alpha * clip_alpha;
            if final_a <= 0.001 {
                discard;
            }
            return vec4<f32>(out_premul.rgb / max(out_premul.a, 1e-6), final_a);
        }
    }

    let final_a = bg_premul.a * outer_alpha * clip_alpha;
    if final_a <= 0.001 {
        discard;
    }
    return vec4<f32>(bg_premul.rgb / max(bg_premul.a, 1e-6), final_a);
}
