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

@group(0) @binding(0)
var<uniform> u: Uniforms;
@group(0) @binding(1)
var<storage, read> layers: array<GpuLayer>;

@group(1) @binding(0)
var src_tex: texture_2d<f32>;
@group(1) @binding(1)
var src_sampler: sampler;

struct TexturedQuadInstance {
    @location(0) bounds: vec4<f32>,    // dest quad x, y, w, h (CSS px)
    @location(1) uv: vec4<f32>,        // u0, v0, u1, v1
    @location(2) clip_box: vec4<f32>,  // element rounded-corner box x, y, w, h (CSS px)
    @location(3) radii: vec4<f32>,     // tl, tr, br, bl (CSS px)
    @location(4) params: vec4<f32>,    // [opacity, 0.0, 0.0, 0.0]
    @location(5) tex_info: vec4<u32>,  // [layer_id, flags (bit0=premultiplied), 0, 0]
}

struct VsOut {
    @builtin(position) clip_pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) local_pos: vec2<f32>,
    @location(2) clip_box_size: vec2<f32>,
    @location(3) radii: vec4<f32>,
    @location(4) world_pos: vec2<f32>,
    @location(5) @interpolate(flat) clip_rect: vec4<f32>,
    @location(6) @interpolate(flat) clip_radii: vec4<f32>,
    @location(7) @interpolate(flat) layer_info: vec2<f32>, // [clip_enabled, combined_opacity]
    @location(8) @interpolate(flat) flags: u32,
}

const TEXTURE_FLAG_PREMULTIPLIED: u32 = 1u;

@vertex
fn vs_main(@builtin(vertex_index) vid: u32, inst: TexturedQuadInstance) -> VsOut {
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
    let layer = layers[min(inst.tex_info.x, max_idx)];
    let raw_pos = inst.bounds.xy + c * inst.bounds.zw;
    let pos = vec2<f32>(
        layer.affine.x * raw_pos.x + layer.affine.y * raw_pos.y + layer.transform_opacity.x,
        layer.affine.z * raw_pos.x + layer.affine.w * raw_pos.y + layer.transform_opacity.y,
    );
    let ndc = vec2<f32>(
        (pos.x / u.viewport.x) * 2.0 - 1.0,
        1.0 - (pos.y / u.viewport.y) * 2.0,
    );

    var out: VsOut;
    out.clip_pos = vec4<f32>(ndc, 0.0, 1.0);
    out.uv = mix(inst.uv.xy, inst.uv.zw, c);
    out.local_pos = raw_pos - inst.clip_box.xy;
    out.clip_box_size = inst.clip_box.zw;
    out.radii = inst.radii;
    out.world_pos = pos;
    out.clip_rect = layer.clip_rect;
    out.clip_radii = layer.clip_radii;
    out.layer_info = vec2<f32>(
        layer.transform_opacity.w,
        inst.params.x * layer.transform_opacity.z,
    );
    out.flags = inst.tex_info.y;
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
    // Sample texture and derivatives in uniform control flow before any non-uniform discard.
    let tex = textureSample(src_tex, src_sampler, in.uv);
    let aa_world = max(max(fwidth(in.world_pos.x), fwidth(in.world_pos.y)), 0.5);
    let aa_local = max(max(fwidth(in.local_pos.x), fwidth(in.local_pos.y)), 0.25);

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

    var outer_alpha = 1.0;
    let max_r = max(max(in.radii.x, in.radii.y), max(in.radii.z, in.radii.w));
    if max_r > 0.001 && in.clip_box_size.x > 0.0 && in.clip_box_size.y > 0.0 {
        let half_size = in.clip_box_size * 0.5;
        let dist = sdf_rounded_rect(in.local_pos - half_size, half_size, in.radii);
        outer_alpha = 1.0 - smoothstep(-aa_local * 0.5, aa_local * 0.5, dist);
        if outer_alpha <= 0.001 {
            discard;
        }
    }

    let mask = in.layer_info.y * outer_alpha * clip_alpha;
    let out_a = tex.a * mask;
    if out_a <= 0.001 {
        discard;
    }

    // Pipeline uses PREMULTIPLIED_ALPHA_BLENDING so both premultiplied (`resvg`) and
    // straight RGBA8 (`image`, Canvas 2D `SurfaceBitmap`) composite accurately without fringes.
    if (in.flags & TEXTURE_FLAG_PREMULTIPLIED) != 0u {
        return vec4<f32>(tex.rgb * mask, out_a);
    } else {
        return vec4<f32>(tex.rgb * out_a, out_a);
    }
}
