struct Uniforms {
    viewport: vec2<f32>,
    atlas_size: vec2<f32>,
    color_atlas_size: vec2<f32>,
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
var atlas_tex: texture_2d<f32>;
@group(0) @binding(2)
var atlas_sampler: sampler;
@group(0) @binding(3)
var<storage, read> layers: array<GpuLayer>;
@group(0) @binding(4)
var color_atlas_tex: texture_2d<f32>;

const GLYPH_FLAG_COLOR: u32 = 0x80000000u;
const GLYPH_LAYER_MASK: u32 = 0x7FFFFFFFu;

struct GlyphInstance {
    @location(0) bounds: vec4<f32>, // x, y, w, h (CSS px)
    @location(1) uv: vec4<f32>,     // u0, v0, u1, v1 (texel coords)
    @location(2) color: vec4<f32>,  // rgba 0..1 (or [1,1,1,opacity] for color glyphs)
    @location(3) layer_id: u32,     // low 31 bits = layer index, bit 31 = color glyph flag
}

struct VsOut {
    @builtin(position) clip_pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) color: vec4<f32>,
    @location(2) world_pos: vec2<f32>,
    @location(3) @interpolate(flat) clip_rect: vec4<f32>,
    @location(4) @interpolate(flat) clip_radii: vec4<f32>,
    @location(5) @interpolate(flat) clip_enabled: f32,
    @location(6) @interpolate(flat) is_color: u32,
}

@vertex
fn vs_main(@builtin(vertex_index) vid: u32, inst: GlyphInstance) -> VsOut {
    var corners = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 1.0),
        vec2<f32>(0.0, 1.0),
    );
    let c = corners[vid];
    let is_color = select(0u, 1u, (inst.layer_id & GLYPH_FLAG_COLOR) != 0u);
    let raw_layer_id = inst.layer_id & GLYPH_LAYER_MASK;
    let max_idx = arrayLength(&layers) - 1u;
    let layer = layers[min(raw_layer_id, max_idx)];
    let raw_pos = inst.bounds.xy + c * inst.bounds.zw;
    let pos = vec2<f32>(
        layer.affine.x * raw_pos.x + layer.affine.y * raw_pos.y + layer.transform_opacity.x,
        layer.affine.z * raw_pos.x + layer.affine.w * raw_pos.y + layer.transform_opacity.y,
    );
    let ndc = vec2<f32>(
        (pos.x / u.viewport.x) * 2.0 - 1.0,
        1.0 - (pos.y / u.viewport.y) * 2.0,
    );

    let active_atlas_size = select(u.atlas_size, u.color_atlas_size, is_color != 0u);

    var out: VsOut;
    out.clip_pos = vec4<f32>(ndc, 0.0, 1.0);
    out.uv = mix(inst.uv.xy, inst.uv.zw, c) / active_atlas_size;
    out.color = vec4<f32>(inst.color.rgb, inst.color.a * layer.transform_opacity.z);
    out.world_pos = pos;
    out.clip_rect = layer.clip_rect;
    out.clip_radii = layer.clip_radii;
    out.clip_enabled = layer.transform_opacity.w;
    out.is_color = is_color;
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
    // Compute screen-space derivative in uniform control flow before non-uniform clip discard.
    let aa = max(max(fwidth(in.world_pos.x), fwidth(in.world_pos.y)), 0.5);

    var clip_alpha = 1.0;
    if in.clip_enabled > 0.5 {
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
            clip_alpha = 1.0 - smoothstep(-aa * 0.5, aa * 0.5, clip_dist);
            if clip_alpha <= 0.001 {
                discard;
            }
        }
    }

    if in.is_color != 0u {
        let tex = textureSampleLevel(color_atlas_tex, atlas_sampler, in.uv, 0.0);
        let alpha = tex.a * in.color.a * clip_alpha;
        if alpha <= 0.002 {
            discard;
        }
        return vec4<f32>(tex.rgb, alpha);
    }

    let cov = textureSampleLevel(atlas_tex, atlas_sampler, in.uv, 0.0).r;
    let alpha = cov * in.color.a * clip_alpha;
    if alpha <= 0.002 {
        discard;
    }
    return vec4<f32>(in.color.rgb, alpha);
}
