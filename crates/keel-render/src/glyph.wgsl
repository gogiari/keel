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
var atlas_tex: texture_2d<f32>;
@group(0) @binding(2)
var atlas_sampler: sampler;
@group(0) @binding(3)
var<storage, read> layers: array<GpuLayer>;

struct GlyphInstance {
    @location(0) bounds: vec4<f32>, // x, y, w, h (CSS px)
    @location(1) uv: vec4<f32>,     // u0, v0, u1, v1
    @location(2) color: vec4<f32>,  // rgba 0..1
    @location(3) layer_id: u32,
}

struct VsOut {
    @builtin(position) clip_pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) color: vec4<f32>,
    @location(2) world_pos: vec2<f32>,
    @location(3) @interpolate(flat) clip_rect: vec4<f32>,
    @location(4) @interpolate(flat) clip_enabled: f32,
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
    let max_idx = arrayLength(&layers) - 1u;
    let layer = layers[min(inst.layer_id, max_idx)];
    let pos = inst.bounds.xy + layer.transform_opacity.xy + c * inst.bounds.zw;
    let ndc = vec2<f32>(
        (pos.x / u.viewport.x) * 2.0 - 1.0,
        1.0 - (pos.y / u.viewport.y) * 2.0,
    );

    var out: VsOut;
    out.clip_pos = vec4<f32>(ndc, 0.0, 1.0);
    out.uv = mix(inst.uv.xy, inst.uv.zw, c);
    out.color = vec4<f32>(inst.color.rgb, inst.color.a * layer.transform_opacity.z);
    out.world_pos = pos;
    out.clip_rect = layer.clip_rect;
    out.clip_enabled = layer.transform_opacity.w;
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    // Sample atlas in uniform control flow before non-uniform clip discard.
    let cov = textureSample(atlas_tex, atlas_sampler, in.uv).r;

    if in.clip_enabled > 0.5 {
        if in.world_pos.x < in.clip_rect.x
            || in.world_pos.y < in.clip_rect.y
            || in.world_pos.x > in.clip_rect.z
            || in.world_pos.y > in.clip_rect.w
        {
            discard;
        }
    }

    let alpha = cov * in.color.a;
    if alpha <= 0.002 {
        discard;
    }
    return vec4<f32>(in.color.rgb, alpha);
}
