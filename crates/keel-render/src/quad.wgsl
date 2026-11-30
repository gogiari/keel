struct Uniforms {
    viewport: vec2<f32>,
    _pad: vec2<f32>,
}

struct GpuLayer {
    transform_opacity: vec4<f32>, // dx, dy, opacity, clip_enabled
    clip_rect: vec4<f32>,         // min_x, min_y, max_x, max_y (CSS px)
}

@group(0) @binding(0)
var<uniform> u: Uniforms;
@group(0) @binding(1)
var<storage, read> layers: array<GpuLayer>;

struct QuadInstance {
    @location(0) bounds: vec4<f32>,      // x, y, w, h (CSS px)
    @location(1) bg_color: vec4<f32>,    // rgba 0..1
    @location(2) border_color: vec4<f32>,// rgba 0..1
    @location(3) radii: vec4<f32>,       // tl, tr, br, bl
    @location(4) border_width: vec4<f32>,// top, right, bottom, left
    @location(5) layer_id: u32,
}

struct VsOut {
    @builtin(position) clip_pos: vec4<f32>,
    @location(0) local_pos: vec2<f32>,
    @location(1) size: vec2<f32>,
    @location(2) bg_color: vec4<f32>,
    @location(3) border_color: vec4<f32>,
    @location(4) radii: vec4<f32>,
    @location(5) border_w: f32,
    @location(6) world_pos: vec2<f32>,
    @location(7) @interpolate(flat) clip_rect: vec4<f32>,
    @location(8) @interpolate(flat) clip_enabled: f32,
}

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
    let layer = layers[min(inst.layer_id, max_idx)];
    let size = inst.bounds.zw;
    let pos = inst.bounds.xy + layer.transform_opacity.xy + c * size;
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
    out.border_color = vec4<f32>(inst.border_color.rgb, inst.border_color.a * layer_opacity);
    out.radii = inst.radii;
    out.border_w = max(max(inst.border_width.x, inst.border_width.y), max(inst.border_width.z, inst.border_width.w));
    out.world_pos = pos;
    out.clip_rect = layer.clip_rect;
    out.clip_enabled = layer.transform_opacity.w;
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

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let half_size = in.size * 0.5;
    let p = in.local_pos - half_size;
    let dist = sdf_rounded_rect(p, half_size, in.radii);
    // Compute screen-space derivative in uniform control flow before clip discard.
    let aa = max(fwidth(dist), 0.75);

    if in.clip_enabled > 0.5 {
        if in.world_pos.x < in.clip_rect.x
            || in.world_pos.y < in.clip_rect.y
            || in.world_pos.x > in.clip_rect.z
            || in.world_pos.y > in.clip_rect.w
        {
            discard;
        }
    }

    let outer_alpha = 1.0 - smoothstep(-aa * 0.5, aa * 0.5, dist);
    if outer_alpha <= 0.001 {
        discard;
    }

    var color = in.bg_color;
    if in.border_w > 0.0 && in.border_color.a > 0.001 {
        let inner_dist = dist + in.border_w;
        let border_mix = smoothstep(-aa * 0.5, aa * 0.5, inner_dist);
        let premul_bg = vec4<f32>(in.bg_color.rgb * in.bg_color.a, in.bg_color.a);
        let premul_bd = vec4<f32>(in.border_color.rgb * in.border_color.a, in.border_color.a);
        let mixed = mix(premul_bg, premul_bd, border_mix);
        if mixed.a <= 0.001 {
            discard;
        }
        return vec4<f32>(mixed.rgb / mixed.a, mixed.a * outer_alpha);
    }

    if color.a <= 0.001 {
        discard;
    }
    return vec4<f32>(color.rgb, color.a * outer_alpha);
}
