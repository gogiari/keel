//! Direct `navigator.gpu` (WebGPU) -> `wgpu 30` Native Bridge (`globalThis.__keelGpu`).
//!
//! Architecture:
//! - Shares a single `Arc<wgpu::Device>` + `Arc<wgpu::Queue>` + `ExternalTextureRegistry`
//!   with `keel-render`'s `GpuRenderer` so WebGPU `<canvas>` render targets composite
//!   zero-copy GPU-to-GPU into the HTML/CSS DOM on Metal/Vulkan/DX12.
//! - Direct V8 object / TypedArray / ArrayBuffer backing-store bindings (zero JSON on
//!   the hot path).
//! - Snapshot-safe: `install_webgpu_bindings` registers only `FunctionTemplate`s without
//!   touching `HostSlot` or acquiring a GPU device during V8 snapshot creation.

use crate::HostSlot;
use keel_dom::NodeId;
use std::collections::HashMap;
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};
use v8::{ExternalReference, MapFnTo};

// ============================================================================
// Shared WebGpuBackend (Engine Thread <-> Main/Offscreen Compositor Thread)
// ============================================================================

#[derive(Default)]
struct ExternalTextureRegistry {
    views: HashMap<u64, wgpu::TextureView>,
    generation: u64,
}

struct WebGpuBackendInner {
    #[allow(dead_code)]
    instance: Option<Arc<wgpu::Instance>>,
    adapter: Arc<wgpu::Adapter>,
    device: Arc<wgpu::Device>,
    queue: Arc<wgpu::Queue>,
    preferred_format: wgpu::TextureFormat,
    external_textures: Mutex<ExternalTextureRegistry>,
}

/// Thread-safe shared `wgpu 30` backend bridge connecting `V8Runtime`'s WebGPU API
/// with `keel-render`'s `GpuRenderer` on the exact same `wgpu::Device` & `wgpu::Queue`.
#[derive(Clone)]
pub struct WebGpuBackend {
    inner: Arc<WebGpuBackendInner>,
}

impl WebGpuBackend {
    /// Returns the safe set of `wgpu::Features` recommended for WebGPU apps (including
    /// `three/webgpu` `WebGPURenderer`) intersected with what `adapter` actually supports.
    pub fn recommended_features(adapter: &wgpu::Adapter) -> wgpu::Features {
        let desired = wgpu::Features::DEPTH_CLIP_CONTROL
            | wgpu::Features::DEPTH32FLOAT_STENCIL8
            | wgpu::Features::FLOAT32_FILTERABLE
            | wgpu::Features::FLOAT32_BLENDABLE
            | wgpu::Features::BGRA8UNORM_STORAGE
            | wgpu::Features::RG11B10UFLOAT_RENDERABLE
            | wgpu::Features::INDIRECT_FIRST_INSTANCE
            | wgpu::Features::SHADER_F16
            | wgpu::Features::TEXTURE_COMPRESSION_BC
            | wgpu::Features::TEXTURE_COMPRESSION_ETC2
            | wgpu::Features::TEXTURE_COMPRESSION_ASTC
            | wgpu::Features::CLIP_DISTANCES
            | wgpu::Features::DUAL_SOURCE_BLENDING;
        adapter.features() & desired
    }

    /// Creates a `WebGpuBackend` sharing an existing `wgpu` adapter, device, and queue
    /// (used by `keel-shell` in both windowed and `--offscreen` modes so `GpuRenderer`
    /// can composite WebGPU canvas textures zero-copy).
    pub fn new_from_shared(
        adapter: Arc<wgpu::Adapter>,
        device: Arc<wgpu::Device>,
        queue: Arc<wgpu::Queue>,
        preferred_format: wgpu::TextureFormat,
    ) -> Self {
        Self::install_error_handler(&device);
        Self {
            inner: Arc::new(WebGpuBackendInner {
                instance: None,
                adapter,
                device,
                queue,
                preferred_format,
                external_textures: Mutex::new(ExternalTextureRegistry::default()),
            }),
        }
    }

    /// Creates a standalone headless `wgpu 30` Metal/Vulkan/DX12 adapter + device + queue
    /// (used when `V8Runtime` runs in unit tests or headless mode without an injected backend).
    pub fn new_headless() -> Result<Self, String> {
        let instance = Arc::new(wgpu::Instance::default());
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: None,
            force_fallback_adapter: false,
            ..Default::default()
        }))
        .map_err(|e| format!("failed to acquire wgpu adapter: {e}"))?;

        let features = Self::recommended_features(&adapter);
        let limits = adapter.limits();
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("keel-webgpu-headless"),
            required_features: features,
            required_limits: limits,
            ..Default::default()
        }))
        .map_err(|e| format!("failed to create wgpu device: {e}"))?;

        Self::install_error_handler(&device);

        Ok(Self {
            inner: Arc::new(WebGpuBackendInner {
                instance: Some(instance),
                adapter: Arc::new(adapter),
                device: Arc::new(device),
                queue: Arc::new(queue),
                preferred_format: wgpu::TextureFormat::Bgra8Unorm,
                external_textures: Mutex::new(ExternalTextureRegistry::default()),
            }),
        })
    }

    fn install_error_handler(device: &wgpu::Device) {
        device.on_uncaptured_error(Arc::new(|err| {
            eprintln!("[keel-webgpu] uncaptured GPU error: {err}");
        }));
    }

    pub fn adapter(&self) -> &wgpu::Adapter {
        &self.inner.adapter
    }

    pub fn device(&self) -> &wgpu::Device {
        &self.inner.device
    }

    pub fn queue(&self) -> &wgpu::Queue {
        &self.inner.queue
    }

    pub fn preferred_format(&self) -> wgpu::TextureFormat {
        self.inner.preferred_format
    }

    pub fn register_external_texture(&self, handle_id: u64, view: wgpu::TextureView) {
        let mut reg = self
            .inner
            .external_textures
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        reg.views.insert(handle_id, view);
        reg.generation = reg.generation.wrapping_add(1);
    }

    pub fn unregister_external_texture(&self, handle_id: u64) {
        let mut reg = self
            .inner
            .external_textures
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if reg.views.remove(&handle_id).is_some() {
            reg.generation = reg.generation.wrapping_add(1);
        }
    }

    /// Returns `(generation, Vec<(handle_id, wgpu::TextureView)>)` so `keel-shell` can sync
    /// every registered WebGPU canvas view into `GpuRenderer::register_external_texture`.
    pub fn external_textures_snapshot(&self) -> (u64, Vec<(u64, wgpu::TextureView)>) {
        let reg = self
            .inner
            .external_textures
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let list = reg.views.iter().map(|(&k, v)| (k, v.clone())).collect();
        (reg.generation, list)
    }

    pub fn external_textures_generation(&self) -> u64 {
        self.inner
            .external_textures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generation
    }
}

// ============================================================================
// Per-Isolate WebGPU Resource State (held in `HostSlot`)
// ============================================================================

#[derive(Clone, Copy, PartialEq, Eq)]
enum BufferMapState {
    Unmapped,
    MappedWrite,
    MappedRead,
}

struct BufferEntry {
    buffer: wgpu::Buffer,
    size: u64,
    #[allow(dead_code)]
    usage: u32,
    map_state: BufferMapState,
    mapped_ranges: Vec<(u64, u64, v8::Global<v8::ArrayBuffer>)>,
}

struct TextureEntry {
    texture: wgpu::Texture,
    #[allow(dead_code)]
    width: u32,
    #[allow(dead_code)]
    height: u32,
    #[allow(dead_code)]
    depth_or_array_layers: u32,
    #[allow(dead_code)]
    mip_level_count: u32,
    #[allow(dead_code)]
    sample_count: u32,
    #[allow(dead_code)]
    dimension: wgpu::TextureDimension,
    #[allow(dead_code)]
    format: wgpu::TextureFormat,
    usage: u32,
}

struct CanvasContextEntry {
    canvas_node_id: NodeId,
    external_handle_id: u64,
    format: wgpu::TextureFormat,
    usage: u32,
    texture_id: Option<u32>,
    width: u32,
    height: u32,
}

#[derive(Clone)]
struct RecordedColorAttachment {
    view: wgpu::TextureView,
    depth_slice: Option<u32>,
    resolve_target: Option<wgpu::TextureView>,
    load_op: wgpu::LoadOp<wgpu::Color>,
    store_op: wgpu::StoreOp,
}

#[derive(Clone)]
struct RecordedDepthStencilAttachment {
    view: wgpu::TextureView,
    depth_ops: Option<wgpu::Operations<f32>>,
    stencil_ops: Option<wgpu::Operations<u32>>,
}

#[derive(Clone)]
enum RenderPassCmd {
    SetPipeline(wgpu::RenderPipeline),
    SetBindGroup {
        index: u32,
        bind_group: Option<wgpu::BindGroup>,
        dynamic_offsets: Vec<u32>,
    },
    SetVertexBuffer {
        slot: u32,
        buffer: Option<wgpu::Buffer>,
        offset: u64,
        size: Option<u64>,
    },
    SetIndexBuffer {
        buffer: wgpu::Buffer,
        format: wgpu::IndexFormat,
        offset: u64,
        size: Option<u64>,
    },
    SetViewport {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        min_depth: f32,
        max_depth: f32,
    },
    SetScissorRect {
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    },
    SetBlendConstant(wgpu::Color),
    SetStencilReference(u32),
    Draw {
        vertex_count: u32,
        instance_count: u32,
        first_vertex: u32,
        first_instance: u32,
    },
    DrawIndexed {
        index_count: u32,
        instance_count: u32,
        first_index: u32,
        base_vertex: i32,
        first_instance: u32,
    },
    DrawIndirect {
        buffer: wgpu::Buffer,
        offset: u64,
    },
    DrawIndexedIndirect {
        buffer: wgpu::Buffer,
        offset: u64,
    },
    ExecuteBundles(Vec<wgpu::RenderBundle>),
    BeginOcclusionQuery(u32),
    EndOcclusionQuery,
}

enum ParsedRenderCmd {
    SetPipeline(u32),
    SetBindGroup {
        index: u32,
        bind_group_id: Option<u32>,
        dynamic_offsets: Vec<u32>,
    },
    SetVertexBuffer {
        slot: u32,
        buffer_id: Option<u32>,
        offset: u64,
        size: Option<u64>,
    },
    SetIndexBuffer {
        buffer_id: u32,
        format: wgpu::IndexFormat,
        offset: u64,
        size: Option<u64>,
    },
    SetViewport {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        min_depth: f32,
        max_depth: f32,
    },
    SetScissorRect {
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    },
    SetBlendConstant(wgpu::Color),
    SetStencilReference(u32),
    Draw {
        vertex_count: u32,
        instance_count: u32,
        first_vertex: u32,
        first_instance: u32,
    },
    DrawIndexed {
        index_count: u32,
        instance_count: u32,
        first_index: u32,
        base_vertex: i32,
        first_instance: u32,
    },
    DrawIndirect {
        buffer_id: u32,
        offset: u64,
    },
    DrawIndexedIndirect {
        buffer_id: u32,
        offset: u64,
    },
    ExecuteBundles(Vec<u32>),
    BeginOcclusionQuery(u32),
    EndOcclusionQuery,
}

#[derive(Clone)]
enum ComputePassCmd {
    SetPipeline(wgpu::ComputePipeline),
    SetBindGroup {
        index: u32,
        bind_group: Option<wgpu::BindGroup>,
        dynamic_offsets: Vec<u32>,
    },
    DispatchWorkgroups {
        x: u32,
        y: u32,
        z: u32,
    },
    DispatchWorkgroupsIndirect {
        buffer: wgpu::Buffer,
        offset: u64,
    },
}

enum ParsedComputeCmd {
    SetPipeline(u32),
    SetBindGroup {
        index: u32,
        bind_group_id: Option<u32>,
        dynamic_offsets: Vec<u32>,
    },
    DispatchWorkgroups {
        x: u32,
        y: u32,
        z: u32,
    },
    DispatchWorkgroupsIndirect {
        buffer_id: u32,
        offset: u64,
    },
}

struct RecordedRenderPass {
    label: Option<String>,
    color_attachments: Vec<Option<RecordedColorAttachment>>,
    depth_stencil_attachment: Option<RecordedDepthStencilAttachment>,
    occlusion_query_set: Option<wgpu::QuerySet>,
    commands: Vec<RenderPassCmd>,
}

struct RecordedComputePass {
    label: Option<String>,
    commands: Vec<ComputePassCmd>,
}

struct ParsedTexelCopyTexture {
    tex_id: u32,
    mip_level: u32,
    origin: wgpu::Origin3d,
    aspect: wgpu::TextureAspect,
}

struct ParsedTexelCopyBuffer {
    buf_id: u32,
    offset: u64,
    bytes_per_row: Option<u32>,
    rows_per_image: Option<u32>,
}

#[derive(Clone)]
struct RecordedTexelCopyTexture {
    texture: wgpu::Texture,
    mip_level: u32,
    origin: wgpu::Origin3d,
    aspect: wgpu::TextureAspect,
}

#[derive(Clone)]
struct RecordedTexelCopyBuffer {
    buffer: wgpu::Buffer,
    offset: u64,
    bytes_per_row: Option<u32>,
    rows_per_image: Option<u32>,
}

enum EncodedCommand {
    RenderPass(RecordedRenderPass),
    ComputePass(RecordedComputePass),
    CopyBufferToBuffer {
        src: wgpu::Buffer,
        src_offset: u64,
        dst: wgpu::Buffer,
        dst_offset: u64,
        size: u64,
    },
    CopyBufferToTexture {
        src: RecordedTexelCopyBuffer,
        dst: RecordedTexelCopyTexture,
        size: wgpu::Extent3d,
    },
    CopyTextureToBuffer {
        src: RecordedTexelCopyTexture,
        dst: RecordedTexelCopyBuffer,
        size: wgpu::Extent3d,
    },
    CopyTextureToTexture {
        src: RecordedTexelCopyTexture,
        dst: RecordedTexelCopyTexture,
        size: wgpu::Extent3d,
    },
    ClearBuffer {
        buffer: wgpu::Buffer,
        offset: u64,
        size: Option<u64>,
    },
    ResolveQuerySet {
        query_set: wgpu::QuerySet,
        first_query: u32,
        query_count: u32,
        destination: wgpu::Buffer,
        destination_offset: u64,
    },
}

struct RecordedCommandEncoder {
    label: Option<String>,
    commands: Vec<EncodedCommand>,
}

struct RecordedRenderBundleEncoder {
    label: Option<String>,
    color_formats: Vec<Option<wgpu::TextureFormat>>,
    depth_stencil: Option<wgpu::RenderBundleDepthStencil>,
    sample_count: u32,
    multiview: Option<NonZeroU32>,
    commands: Vec<RenderPassCmd>,
}

pub(crate) struct WebGpuState {
    backend: Option<WebGpuBackend>,
    next_id: u32,
    error_scopes: Vec<wgpu::ErrorScopeGuard>,
    buffers: HashMap<u32, BufferEntry>,
    textures: HashMap<u32, TextureEntry>,
    texture_views: HashMap<u32, wgpu::TextureView>,
    samplers: HashMap<u32, wgpu::Sampler>,
    shader_modules: HashMap<u32, wgpu::ShaderModule>,
    bind_group_layouts: HashMap<u32, wgpu::BindGroupLayout>,
    bind_groups: HashMap<u32, wgpu::BindGroup>,
    pipeline_layouts: HashMap<u32, wgpu::PipelineLayout>,
    render_pipelines: HashMap<u32, wgpu::RenderPipeline>,
    compute_pipelines: HashMap<u32, wgpu::ComputePipeline>,
    query_sets: HashMap<u32, wgpu::QuerySet>,
    render_bundles: HashMap<u32, wgpu::RenderBundle>,
    render_bundle_encoders: HashMap<u32, RecordedRenderBundleEncoder>,
    command_encoders: HashMap<u32, RecordedCommandEncoder>,
    active_render_passes: HashMap<u32, (u32, usize)>,
    active_compute_passes: HashMap<u32, (u32, usize)>,
    command_buffers: HashMap<u32, wgpu::CommandBuffer>,
    canvas_contexts: HashMap<u32, CanvasContextEntry>,
}

impl Default for WebGpuState {
    fn default() -> Self {
        Self::new()
    }
}

impl WebGpuState {
    pub(crate) fn new() -> Self {
        Self {
            backend: None,
            next_id: 1,
            error_scopes: Vec::new(),
            buffers: HashMap::new(),
            textures: HashMap::new(),
            texture_views: HashMap::new(),
            samplers: HashMap::new(),
            shader_modules: HashMap::new(),
            bind_group_layouts: HashMap::new(),
            bind_groups: HashMap::new(),
            pipeline_layouts: HashMap::new(),
            render_pipelines: HashMap::new(),
            compute_pipelines: HashMap::new(),
            query_sets: HashMap::new(),
            render_bundles: HashMap::new(),
            render_bundle_encoders: HashMap::new(),
            command_encoders: HashMap::new(),
            active_render_passes: HashMap::new(),
            active_compute_passes: HashMap::new(),
            command_buffers: HashMap::new(),
            canvas_contexts: HashMap::new(),
        }
    }

    pub(crate) fn set_backend(&mut self, backend: WebGpuBackend) {
        self.backend = Some(backend);
    }

    pub(crate) fn backend(&self) -> Option<WebGpuBackend> {
        self.backend.clone()
    }

    fn alloc_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        id
    }

    fn ensure_backend(&mut self) -> Result<WebGpuBackend, String> {
        if let Some(ref b) = self.backend {
            return Ok(b.clone());
        }
        let b = WebGpuBackend::new_headless()?;
        self.backend = Some(b.clone());
        Ok(b)
    }

    /// Releases V8 globals (`Global<ArrayBuffer>`) before the V8 Isolate is disposed.
    pub(crate) fn clear_v8_globals(&mut self) {
        for entry in self.buffers.values_mut() {
            entry.mapped_ranges.clear();
        }
        self.error_scopes.clear();
    }

    fn resolve_render_cmd(&self, parsed: ParsedRenderCmd) -> Option<RenderPassCmd> {
        Some(match parsed {
            ParsedRenderCmd::SetPipeline(id) => {
                RenderPassCmd::SetPipeline(self.render_pipelines.get(&id)?.clone())
            }
            ParsedRenderCmd::SetBindGroup {
                index,
                bind_group_id,
                dynamic_offsets,
            } => RenderPassCmd::SetBindGroup {
                index,
                bind_group: bind_group_id.and_then(|id| self.bind_groups.get(&id).cloned()),
                dynamic_offsets,
            },
            ParsedRenderCmd::SetVertexBuffer {
                slot,
                buffer_id,
                offset,
                size,
            } => RenderPassCmd::SetVertexBuffer {
                slot,
                buffer: buffer_id.and_then(|id| self.buffers.get(&id).map(|b| b.buffer.clone())),
                offset,
                size,
            },
            ParsedRenderCmd::SetIndexBuffer {
                buffer_id,
                format,
                offset,
                size,
            } => RenderPassCmd::SetIndexBuffer {
                buffer: self.buffers.get(&buffer_id)?.buffer.clone(),
                format,
                offset,
                size,
            },
            ParsedRenderCmd::SetViewport {
                x,
                y,
                w,
                h,
                min_depth,
                max_depth,
            } => RenderPassCmd::SetViewport {
                x,
                y,
                w,
                h,
                min_depth,
                max_depth,
            },
            ParsedRenderCmd::SetScissorRect { x, y, w, h } => {
                RenderPassCmd::SetScissorRect { x, y, w, h }
            }
            ParsedRenderCmd::SetBlendConstant(c) => RenderPassCmd::SetBlendConstant(c),
            ParsedRenderCmd::SetStencilReference(r) => RenderPassCmd::SetStencilReference(r),
            ParsedRenderCmd::Draw {
                vertex_count,
                instance_count,
                first_vertex,
                first_instance,
            } => RenderPassCmd::Draw {
                vertex_count,
                instance_count,
                first_vertex,
                first_instance,
            },
            ParsedRenderCmd::DrawIndexed {
                index_count,
                instance_count,
                first_index,
                base_vertex,
                first_instance,
            } => RenderPassCmd::DrawIndexed {
                index_count,
                instance_count,
                first_index,
                base_vertex,
                first_instance,
            },
            ParsedRenderCmd::DrawIndirect { buffer_id, offset } => RenderPassCmd::DrawIndirect {
                buffer: self.buffers.get(&buffer_id)?.buffer.clone(),
                offset,
            },
            ParsedRenderCmd::DrawIndexedIndirect { buffer_id, offset } => {
                RenderPassCmd::DrawIndexedIndirect {
                    buffer: self.buffers.get(&buffer_id)?.buffer.clone(),
                    offset,
                }
            }
            ParsedRenderCmd::ExecuteBundles(ids) => {
                let bundles = ids
                    .into_iter()
                    .filter_map(|id| self.render_bundles.get(&id).cloned())
                    .collect();
                RenderPassCmd::ExecuteBundles(bundles)
            }
            ParsedRenderCmd::BeginOcclusionQuery(i) => RenderPassCmd::BeginOcclusionQuery(i),
            ParsedRenderCmd::EndOcclusionQuery => RenderPassCmd::EndOcclusionQuery,
        })
    }

    fn resolve_texel_texture(&self, p: ParsedTexelCopyTexture) -> Option<RecordedTexelCopyTexture> {
        Some(RecordedTexelCopyTexture {
            texture: self.textures.get(&p.tex_id)?.texture.clone(),
            mip_level: p.mip_level,
            origin: p.origin,
            aspect: p.aspect,
        })
    }

    fn resolve_texel_buffer(&self, p: ParsedTexelCopyBuffer) -> Option<RecordedTexelCopyBuffer> {
        Some(RecordedTexelCopyBuffer {
            buffer: self.buffers.get(&p.buf_id)?.buffer.clone(),
            offset: p.offset,
            bytes_per_row: p.bytes_per_row,
            rows_per_image: p.rows_per_image,
        })
    }
}

// ============================================================================
// Snapshot-safe ExternalReference & Binding Installation
// ============================================================================

pub(crate) fn push_webgpu_external_references(v: &mut Vec<ExternalReference>) {
    macro_rules! push_cb {
        ($cb:ident) => {
            v.push(ExternalReference {
                function: $cb.map_fn_to(),
            });
        };
    }

    push_cb!(cb_gpu_get_preferred_canvas_format);
    push_cb!(cb_gpu_request_adapter);
    push_cb!(cb_gpu_request_device);
    push_cb!(cb_gpu_device_destroy);
    push_cb!(cb_gpu_device_push_error_scope);
    push_cb!(cb_gpu_device_pop_error_scope);
    push_cb!(cb_gpu_create_buffer);
    push_cb!(cb_gpu_buffer_get_mapped_range);
    push_cb!(cb_gpu_buffer_map_async);
    push_cb!(cb_gpu_buffer_unmap);
    push_cb!(cb_gpu_buffer_destroy);
    push_cb!(cb_gpu_create_texture);
    push_cb!(cb_gpu_texture_create_view);
    push_cb!(cb_gpu_texture_destroy);
    push_cb!(cb_gpu_create_sampler);
    push_cb!(cb_gpu_create_shader_module);
    push_cb!(cb_gpu_create_bind_group_layout);
    push_cb!(cb_gpu_create_bind_group);
    push_cb!(cb_gpu_create_pipeline_layout);
    push_cb!(cb_gpu_create_render_pipeline);
    push_cb!(cb_gpu_render_pipeline_get_bind_group_layout);
    push_cb!(cb_gpu_create_compute_pipeline);
    push_cb!(cb_gpu_compute_pipeline_get_bind_group_layout);
    push_cb!(cb_gpu_create_query_set);
    push_cb!(cb_gpu_query_set_destroy);
    push_cb!(cb_gpu_create_render_bundle_encoder);
    push_cb!(cb_gpu_render_bundle_encoder_cmd);
    push_cb!(cb_gpu_render_bundle_encoder_finish);
    push_cb!(cb_gpu_create_command_encoder);
    push_cb!(cb_gpu_command_encoder_begin_render_pass);
    push_cb!(cb_gpu_render_pass_cmd);
    push_cb!(cb_gpu_command_encoder_begin_compute_pass);
    push_cb!(cb_gpu_compute_pass_cmd);
    push_cb!(cb_gpu_command_encoder_copy_buffer_to_buffer);
    push_cb!(cb_gpu_command_encoder_copy_buffer_to_texture);
    push_cb!(cb_gpu_command_encoder_copy_texture_to_buffer);
    push_cb!(cb_gpu_command_encoder_copy_texture_to_texture);
    push_cb!(cb_gpu_command_encoder_clear_buffer);
    push_cb!(cb_gpu_command_encoder_resolve_query_set);
    push_cb!(cb_gpu_command_encoder_finish);
    push_cb!(cb_gpu_queue_write_buffer);
    push_cb!(cb_gpu_queue_write_texture);
    push_cb!(cb_gpu_queue_copy_external_image_to_texture);
    push_cb!(cb_gpu_queue_submit);
    push_cb!(cb_gpu_queue_on_submitted_work_done);
    push_cb!(cb_gpu_canvas_configure);
    push_cb!(cb_gpu_canvas_unconfigure);
    push_cb!(cb_gpu_canvas_get_current_texture);
}

fn set_gpu_fn(
    scope: &mut v8::PinScope<'_, '_>,
    obj: v8::Local<'_, v8::Object>,
    name: &str,
    cb: impl v8::MapFnTo<v8::FunctionCallback>,
) {
    let key = v8::String::new(scope, name).unwrap();
    let tmpl = v8::FunctionTemplate::builder(cb).build(scope);
    let func = tmpl.get_function(scope).unwrap();
    obj.set(scope, key.into(), func.into());
}

/// Installs all snapshot-safe `__keelGpu` host bindings onto `globalThis.__keelGpu`.
pub(crate) fn install_webgpu_bindings(scope: &mut v8::PinScope<'_, '_>) {
    let gpu = v8::Object::new(scope);

    set_gpu_fn(scope, gpu, "getPreferredCanvasFormat", cb_gpu_get_preferred_canvas_format);
    set_gpu_fn(scope, gpu, "requestAdapter", cb_gpu_request_adapter);
    set_gpu_fn(scope, gpu, "requestDevice", cb_gpu_request_device);
    set_gpu_fn(scope, gpu, "deviceDestroy", cb_gpu_device_destroy);
    set_gpu_fn(scope, gpu, "devicePushErrorScope", cb_gpu_device_push_error_scope);
    set_gpu_fn(scope, gpu, "devicePopErrorScope", cb_gpu_device_pop_error_scope);
    set_gpu_fn(scope, gpu, "createBuffer", cb_gpu_create_buffer);
    set_gpu_fn(scope, gpu, "bufferGetMappedRange", cb_gpu_buffer_get_mapped_range);
    set_gpu_fn(scope, gpu, "bufferMapAsync", cb_gpu_buffer_map_async);
    set_gpu_fn(scope, gpu, "bufferUnmap", cb_gpu_buffer_unmap);
    set_gpu_fn(scope, gpu, "bufferDestroy", cb_gpu_buffer_destroy);
    set_gpu_fn(scope, gpu, "createTexture", cb_gpu_create_texture);
    set_gpu_fn(scope, gpu, "textureCreateView", cb_gpu_texture_create_view);
    set_gpu_fn(scope, gpu, "textureDestroy", cb_gpu_texture_destroy);
    set_gpu_fn(scope, gpu, "createSampler", cb_gpu_create_sampler);
    set_gpu_fn(scope, gpu, "createShaderModule", cb_gpu_create_shader_module);
    set_gpu_fn(scope, gpu, "createBindGroupLayout", cb_gpu_create_bind_group_layout);
    set_gpu_fn(scope, gpu, "createBindGroup", cb_gpu_create_bind_group);
    set_gpu_fn(scope, gpu, "createPipelineLayout", cb_gpu_create_pipeline_layout);
    set_gpu_fn(scope, gpu, "createRenderPipeline", cb_gpu_create_render_pipeline);
    set_gpu_fn(
        scope,
        gpu,
        "renderPipelineGetBindGroupLayout",
        cb_gpu_render_pipeline_get_bind_group_layout,
    );
    set_gpu_fn(scope, gpu, "createComputePipeline", cb_gpu_create_compute_pipeline);
    set_gpu_fn(
        scope,
        gpu,
        "computePipelineGetBindGroupLayout",
        cb_gpu_compute_pipeline_get_bind_group_layout,
    );
    set_gpu_fn(scope, gpu, "createQuerySet", cb_gpu_create_query_set);
    set_gpu_fn(scope, gpu, "querySetDestroy", cb_gpu_query_set_destroy);
    set_gpu_fn(
        scope,
        gpu,
        "createRenderBundleEncoder",
        cb_gpu_create_render_bundle_encoder,
    );
    set_gpu_fn(scope, gpu, "renderBundleEncoderCmd", cb_gpu_render_bundle_encoder_cmd);
    set_gpu_fn(
        scope,
        gpu,
        "renderBundleEncoderFinish",
        cb_gpu_render_bundle_encoder_finish,
    );
    set_gpu_fn(scope, gpu, "createCommandEncoder", cb_gpu_create_command_encoder);
    set_gpu_fn(
        scope,
        gpu,
        "commandEncoderBeginRenderPass",
        cb_gpu_command_encoder_begin_render_pass,
    );
    set_gpu_fn(scope, gpu, "renderPassCmd", cb_gpu_render_pass_cmd);
    set_gpu_fn(
        scope,
        gpu,
        "commandEncoderBeginComputePass",
        cb_gpu_command_encoder_begin_compute_pass,
    );
    set_gpu_fn(scope, gpu, "computePassCmd", cb_gpu_compute_pass_cmd);
    set_gpu_fn(
        scope,
        gpu,
        "commandEncoderCopyBufferToBuffer",
        cb_gpu_command_encoder_copy_buffer_to_buffer,
    );
    set_gpu_fn(
        scope,
        gpu,
        "commandEncoderCopyBufferToTexture",
        cb_gpu_command_encoder_copy_buffer_to_texture,
    );
    set_gpu_fn(
        scope,
        gpu,
        "commandEncoderCopyTextureToBuffer",
        cb_gpu_command_encoder_copy_texture_to_buffer,
    );
    set_gpu_fn(
        scope,
        gpu,
        "commandEncoderCopyTextureToTexture",
        cb_gpu_command_encoder_copy_texture_to_texture,
    );
    set_gpu_fn(
        scope,
        gpu,
        "commandEncoderClearBuffer",
        cb_gpu_command_encoder_clear_buffer,
    );
    set_gpu_fn(
        scope,
        gpu,
        "commandEncoderResolveQuerySet",
        cb_gpu_command_encoder_resolve_query_set,
    );
    set_gpu_fn(scope, gpu, "commandEncoderFinish", cb_gpu_command_encoder_finish);
    set_gpu_fn(scope, gpu, "queueWriteBuffer", cb_gpu_queue_write_buffer);
    set_gpu_fn(scope, gpu, "queueWriteTexture", cb_gpu_queue_write_texture);
    set_gpu_fn(
        scope,
        gpu,
        "queueCopyExternalImageToTexture",
        cb_gpu_queue_copy_external_image_to_texture,
    );
    set_gpu_fn(scope, gpu, "queueSubmit", cb_gpu_queue_submit);
    set_gpu_fn(scope, gpu, "queueOnSubmittedWorkDone", cb_gpu_queue_on_submitted_work_done);
    set_gpu_fn(scope, gpu, "canvasConfigure", cb_gpu_canvas_configure);
    set_gpu_fn(scope, gpu, "canvasUnconfigure", cb_gpu_canvas_unconfigure);
    set_gpu_fn(scope, gpu, "canvasGetCurrentTexture", cb_gpu_canvas_get_current_texture);

    let global = scope.get_current_context().global(scope);
    let key = v8::String::new(scope, "__keelGpu").unwrap();
    global.set(scope, key.into(), gpu.into());
}

// ============================================================================
// V8 Property & Buffer Extraction Helpers (Zero JSON)
// ============================================================================

fn throw_error(scope: &mut v8::PinScope<'_, '_>, msg: &str) {
    let s = v8::String::new(scope, msg).unwrap();
    let err = v8::Exception::error(scope, s);
    scope.throw_exception(err);
}

fn obj_get<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    obj: v8::Local<'_, v8::Object>,
    name: &str,
) -> Option<v8::Local<'s, v8::Value>> {
    let key = v8::String::new(scope, name)?;
    let val = obj.get(scope, key.into())?;
    if val.is_undefined() || val.is_null() {
        None
    } else {
        Some(val)
    }
}

fn obj_get_str(
    scope: &mut v8::PinScope<'_, '_>,
    obj: v8::Local<'_, v8::Object>,
    name: &str,
) -> Option<String> {
    let v = obj_get(scope, obj, name)?;
    Some(v.to_rust_string_lossy(scope))
}

fn obj_get_u32(
    scope: &mut v8::PinScope<'_, '_>,
    obj: v8::Local<'_, v8::Object>,
    name: &str,
) -> Option<u32> {
    let v = obj_get(scope, obj, name)?;
    v.uint32_value(scope)
}

fn obj_get_i32(
    scope: &mut v8::PinScope<'_, '_>,
    obj: v8::Local<'_, v8::Object>,
    name: &str,
) -> Option<i32> {
    let v = obj_get(scope, obj, name)?;
    v.int32_value(scope)
}

fn obj_get_u64(
    scope: &mut v8::PinScope<'_, '_>,
    obj: v8::Local<'_, v8::Object>,
    name: &str,
) -> Option<u64> {
    let v = obj_get(scope, obj, name)?;
    v.number_value(scope).map(|n| n.max(0.0) as u64)
}

fn obj_get_f64(
    scope: &mut v8::PinScope<'_, '_>,
    obj: v8::Local<'_, v8::Object>,
    name: &str,
) -> Option<f64> {
    let v = obj_get(scope, obj, name)?;
    v.number_value(scope)
}

fn obj_get_f32(
    scope: &mut v8::PinScope<'_, '_>,
    obj: v8::Local<'_, v8::Object>,
    name: &str,
) -> Option<f32> {
    obj_get_f64(scope, obj, name).map(|n| n as f32)
}

fn obj_get_bool(
    scope: &mut v8::PinScope<'_, '_>,
    obj: v8::Local<'_, v8::Object>,
    name: &str,
) -> Option<bool> {
    let v = obj_get(scope, obj, name)?;
    Some(v.boolean_value(scope))
}

fn obj_get_obj<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    obj: v8::Local<'_, v8::Object>,
    name: &str,
) -> Option<v8::Local<'s, v8::Object>> {
    let v = obj_get(scope, obj, name)?;
    v8::Local::<v8::Object>::try_from(v).ok()
}

fn obj_get_array<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    obj: v8::Local<'_, v8::Object>,
    name: &str,
) -> Option<v8::Local<'s, v8::Array>> {
    let v = obj_get(scope, obj, name)?;
    v8::Local::<v8::Array>::try_from(v).ok()
}

fn extract_handle_id(scope: &mut v8::PinScope<'_, '_>, val: v8::Local<'_, v8::Value>) -> Option<u32> {
    if val.is_undefined() || val.is_null() {
        return None;
    }
    if val.is_number() {
        return val.uint32_value(scope);
    }
    if let Ok(obj) = v8::Local::<v8::Object>::try_from(val) {
        return obj_get_u32(scope, obj, "_id");
    }
    None
}

fn obj_get_handle(
    scope: &mut v8::PinScope<'_, '_>,
    obj: v8::Local<'_, v8::Object>,
    name: &str,
) -> Option<u32> {
    let v = obj_get(scope, obj, name)?;
    extract_handle_id(scope, v)
}

fn set_prop_num(
    scope: &mut v8::PinScope<'_, '_>,
    obj: v8::Local<'_, v8::Object>,
    name: &str,
    v: f64,
) {
    let k = v8::String::new(scope, name).unwrap();
    let val = v8::Number::new(scope, v);
    obj.set(scope, k.into(), val.into());
}

fn set_prop_str(
    scope: &mut v8::PinScope<'_, '_>,
    obj: v8::Local<'_, v8::Object>,
    name: &str,
    v: &str,
) {
    let k = v8::String::new(scope, name).unwrap();
    let val = v8::String::new(scope, v).unwrap();
    obj.set(scope, k.into(), val.into());
}

/// Extracts a raw byte slice copy from a JS `ArrayBuffer` or `ArrayBufferView`
/// (`TypedArray` / `DataView`), respecting WebGPU element-vs-byte semantics for `writeBuffer`.
fn extract_buffer_bytes(
    scope: &mut v8::PinScope<'_, '_>,
    val: v8::Local<'_, v8::Value>,
    data_offset: Option<u64>,
    size: Option<u64>,
    is_write_buffer: bool,
) -> Result<Vec<u8>, String> {
    if let Ok(view) = v8::Local::<v8::ArrayBufferView>::try_from(val) {
        let view_offset = view.byte_offset();
        let view_len = view.byte_length();
        let elem_size: usize = if is_write_buffer && !view.is_data_view() {
            let bpe_key = v8::String::new(scope, "BYTES_PER_ELEMENT").unwrap();
            let obj: v8::Local<v8::Object> = view.into();
            obj.get(scope, bpe_key.into())
                .and_then(|v| v.uint32_value(scope))
                .unwrap_or(1) as usize
        } else {
            1
        };

        let start_rel = (data_offset.unwrap_or(0) as usize).saturating_mul(elem_size);
        let len = match size {
            Some(s) => (s as usize).saturating_mul(elem_size),
            None => view_len.saturating_sub(start_rel),
        };
        if start_rel.saturating_add(len) > view_len {
            return Err(format!(
                "buffer slice out of range: start={start_rel}, len={len}, view_len={view_len}"
            ));
        }

        let Some(ab) = view.buffer(scope) else {
            return Err("ArrayBufferView has no backing ArrayBuffer".into());
        };
        let store = ab.get_backing_store();
        let slice_start = view_offset + start_rel;
        let slice_end = slice_start + len;
        let Some(data_ptr) = store.data() else {
            return Ok(Vec::new());
        };
        if slice_end > store.byte_length() {
            return Err("backing store too small".into());
        }
        // SAFETY: V8 backing store pointer is valid for `store.byte_length()` bytes on this thread.
        let bytes = unsafe {
            std::slice::from_raw_parts((data_ptr.as_ptr() as *const u8).add(slice_start), len)
        };
        return Ok(bytes.to_vec());
    }

    if let Ok(ab) = v8::Local::<v8::ArrayBuffer>::try_from(val) {
        let store = ab.get_backing_store();
        let total = store.byte_length();
        let start = data_offset.unwrap_or(0) as usize;
        let len = match size {
            Some(s) => s as usize,
            None => total.saturating_sub(start),
        };
        if start.saturating_add(len) > total {
            return Err(format!(
                "ArrayBuffer slice out of range: start={start}, len={len}, total={total}"
            ));
        }
        let Some(data_ptr) = store.data() else {
            return Ok(Vec::new());
        };
        // SAFETY: V8 backing store pointer is valid for `total` bytes on this thread.
        let bytes = unsafe {
            std::slice::from_raw_parts((data_ptr.as_ptr() as *const u8).add(start), len)
        };
        return Ok(bytes.to_vec());
    }

    Err("expected ArrayBuffer or TypedArray/DataView".into())
}

// ============================================================================
// WebGPU <-> wgpu 30 Enum & Descriptor Parsers
// ============================================================================

fn format_to_str(fmt: wgpu::TextureFormat) -> &'static str {
    match fmt {
        wgpu::TextureFormat::R8Unorm => "r8unorm",
        wgpu::TextureFormat::R8Snorm => "r8snorm",
        wgpu::TextureFormat::R8Uint => "r8uint",
        wgpu::TextureFormat::R8Sint => "r8sint",
        wgpu::TextureFormat::R16Uint => "r16uint",
        wgpu::TextureFormat::R16Sint => "r16sint",
        wgpu::TextureFormat::R16Float => "r16float",
        wgpu::TextureFormat::Rg8Unorm => "rg8unorm",
        wgpu::TextureFormat::Rg8Snorm => "rg8snorm",
        wgpu::TextureFormat::Rg8Uint => "rg8uint",
        wgpu::TextureFormat::Rg8Sint => "rg8sint",
        wgpu::TextureFormat::R32Uint => "r32uint",
        wgpu::TextureFormat::R32Sint => "r32sint",
        wgpu::TextureFormat::R32Float => "r32float",
        wgpu::TextureFormat::Rg16Uint => "rg16uint",
        wgpu::TextureFormat::Rg16Sint => "rg16sint",
        wgpu::TextureFormat::Rg16Float => "rg16float",
        wgpu::TextureFormat::Rgba8Unorm => "rgba8unorm",
        wgpu::TextureFormat::Rgba8UnormSrgb => "rgba8unorm-srgb",
        wgpu::TextureFormat::Rgba8Snorm => "rgba8snorm",
        wgpu::TextureFormat::Rgba8Uint => "rgba8uint",
        wgpu::TextureFormat::Rgba8Sint => "rgba8sint",
        wgpu::TextureFormat::Bgra8Unorm => "bgra8unorm",
        wgpu::TextureFormat::Bgra8UnormSrgb => "bgra8unorm-srgb",
        wgpu::TextureFormat::Rgb9e5Ufloat => "rgb9e5ufloat",
        wgpu::TextureFormat::Rgb10a2Uint => "rgb10a2uint",
        wgpu::TextureFormat::Rgb10a2Unorm => "rgb10a2unorm",
        wgpu::TextureFormat::Rg11b10Ufloat => "rg11b10ufloat",
        wgpu::TextureFormat::Rg32Uint => "rg32uint",
        wgpu::TextureFormat::Rg32Sint => "rg32sint",
        wgpu::TextureFormat::Rg32Float => "rg32float",
        wgpu::TextureFormat::Rgba16Uint => "rgba16uint",
        wgpu::TextureFormat::Rgba16Sint => "rgba16sint",
        wgpu::TextureFormat::Rgba16Float => "rgba16float",
        wgpu::TextureFormat::Rgba32Uint => "rgba32uint",
        wgpu::TextureFormat::Rgba32Sint => "rgba32sint",
        wgpu::TextureFormat::Rgba32Float => "rgba32float",
        wgpu::TextureFormat::Stencil8 => "stencil8",
        wgpu::TextureFormat::Depth16Unorm => "depth16unorm",
        wgpu::TextureFormat::Depth24Plus => "depth24plus",
        wgpu::TextureFormat::Depth24PlusStencil8 => "depth24plus-stencil8",
        wgpu::TextureFormat::Depth32Float => "depth32float",
        wgpu::TextureFormat::Depth32FloatStencil8 => "depth32float-stencil8",
        _ => "bgra8unorm",
    }
}

fn parse_texture_format(s: &str) -> Result<wgpu::TextureFormat, String> {
    use wgpu::TextureFormat as F;
    Ok(match s {
        "r8unorm" => F::R8Unorm,
        "r8snorm" => F::R8Snorm,
        "r8uint" => F::R8Uint,
        "r8sint" => F::R8Sint,
        "r16uint" => F::R16Uint,
        "r16sint" => F::R16Sint,
        "r16float" => F::R16Float,
        "rg8unorm" => F::Rg8Unorm,
        "rg8snorm" => F::Rg8Snorm,
        "rg8uint" => F::Rg8Uint,
        "rg8sint" => F::Rg8Sint,
        "r32uint" => F::R32Uint,
        "r32sint" => F::R32Sint,
        "r32float" => F::R32Float,
        "rg16uint" => F::Rg16Uint,
        "rg16sint" => F::Rg16Sint,
        "rg16float" => F::Rg16Float,
        "rgba8unorm" => F::Rgba8Unorm,
        "rgba8unorm-srgb" => F::Rgba8UnormSrgb,
        "rgba8snorm" => F::Rgba8Snorm,
        "rgba8uint" => F::Rgba8Uint,
        "rgba8sint" => F::Rgba8Sint,
        "bgra8unorm" => F::Bgra8Unorm,
        "bgra8unorm-srgb" => F::Bgra8UnormSrgb,
        "rgb9e5ufloat" => F::Rgb9e5Ufloat,
        "rgb10a2uint" => F::Rgb10a2Uint,
        "rgb10a2unorm" => F::Rgb10a2Unorm,
        "rg11b10ufloat" => F::Rg11b10Ufloat,
        "rg32uint" => F::Rg32Uint,
        "rg32sint" => F::Rg32Sint,
        "rg32float" => F::Rg32Float,
        "rgba16uint" => F::Rgba16Uint,
        "rgba16sint" => F::Rgba16Sint,
        "rgba16float" => F::Rgba16Float,
        "rgba32uint" => F::Rgba32Uint,
        "rgba32sint" => F::Rgba32Sint,
        "rgba32float" => F::Rgba32Float,
        "stencil8" => F::Stencil8,
        "depth16unorm" => F::Depth16Unorm,
        "depth24plus" => F::Depth24Plus,
        "depth24plus-stencil8" => F::Depth24PlusStencil8,
        "depth32float" => F::Depth32Float,
        "depth32float-stencil8" => F::Depth32FloatStencil8,
        "bc1-rgba-unorm" => F::Bc1RgbaUnorm,
        "bc1-rgba-unorm-srgb" => F::Bc1RgbaUnormSrgb,
        "bc2-rgba-unorm" => F::Bc2RgbaUnorm,
        "bc2-rgba-unorm-srgb" => F::Bc2RgbaUnormSrgb,
        "bc3-rgba-unorm" => F::Bc3RgbaUnorm,
        "bc3-rgba-unorm-srgb" => F::Bc3RgbaUnormSrgb,
        "bc4-r-unorm" => F::Bc4RUnorm,
        "bc4-r-snorm" => F::Bc4RSnorm,
        "bc5-rg-unorm" => F::Bc5RgUnorm,
        "bc5-rg-snorm" => F::Bc5RgSnorm,
        "bc6h-rgb-ufloat" => F::Bc6hRgbUfloat,
        "bc6h-rgb-float" => F::Bc6hRgbFloat,
        "bc7-rgba-unorm" => F::Bc7RgbaUnorm,
        "bc7-rgba-unorm-srgb" => F::Bc7RgbaUnormSrgb,
        "etc2-rgb8unorm" => F::Etc2Rgb8Unorm,
        "etc2-rgb8unorm-srgb" => F::Etc2Rgb8UnormSrgb,
        "etc2-rgb8a1unorm" => F::Etc2Rgb8A1Unorm,
        "etc2-rgb8a1unorm-srgb" => F::Etc2Rgb8A1UnormSrgb,
        "etc2-rgba8unorm" => F::Etc2Rgba8Unorm,
        "etc2-rgba8unorm-srgb" => F::Etc2Rgba8UnormSrgb,
        "eac-r11unorm" => F::EacR11Unorm,
        "eac-r11snorm" => F::EacR11Snorm,
        "eac-rg11unorm" => F::EacRg11Unorm,
        "eac-rg11snorm" => F::EacRg11Snorm,
        "astc-4x4-unorm" => F::Astc {
            block: wgpu::AstcBlock::B4x4,
            channel: wgpu::AstcChannel::Unorm,
        },
        "astc-4x4-unorm-srgb" => F::Astc {
            block: wgpu::AstcBlock::B4x4,
            channel: wgpu::AstcChannel::UnormSrgb,
        },
        other => return Err(format!("unsupported GPUTextureFormat: {other}")),
    })
}

fn parse_texture_dimension(s: Option<&str>) -> wgpu::TextureDimension {
    match s {
        Some("1d") => wgpu::TextureDimension::D1,
        Some("3d") => wgpu::TextureDimension::D3,
        _ => wgpu::TextureDimension::D2,
    }
}

fn parse_texture_view_dimension(s: &str) -> wgpu::TextureViewDimension {
    match s {
        "1d" => wgpu::TextureViewDimension::D1,
        "2d" => wgpu::TextureViewDimension::D2,
        "2d-array" => wgpu::TextureViewDimension::D2Array,
        "cube" => wgpu::TextureViewDimension::Cube,
        "cube-array" => wgpu::TextureViewDimension::CubeArray,
        "3d" => wgpu::TextureViewDimension::D3,
        _ => wgpu::TextureViewDimension::D2,
    }
}

fn parse_texture_aspect(s: Option<&str>) -> wgpu::TextureAspect {
    match s {
        Some("stencil-only") => wgpu::TextureAspect::StencilOnly,
        Some("depth-only") => wgpu::TextureAspect::DepthOnly,
        _ => wgpu::TextureAspect::All,
    }
}

fn parse_address_mode(s: Option<&str>) -> wgpu::AddressMode {
    match s {
        Some("repeat") => wgpu::AddressMode::Repeat,
        Some("mirror-repeat") => wgpu::AddressMode::MirrorRepeat,
        _ => wgpu::AddressMode::ClampToEdge,
    }
}

fn parse_filter_mode(s: Option<&str>) -> wgpu::FilterMode {
    match s {
        Some("linear") => wgpu::FilterMode::Linear,
        _ => wgpu::FilterMode::Nearest,
    }
}

fn parse_mipmap_filter_mode(s: Option<&str>) -> wgpu::MipmapFilterMode {
    match s {
        Some("linear") => wgpu::MipmapFilterMode::Linear,
        _ => wgpu::MipmapFilterMode::Nearest,
    }
}

fn parse_compare_fn(s: &str) -> Option<wgpu::CompareFunction> {
    Some(match s {
        "never" => wgpu::CompareFunction::Never,
        "less" => wgpu::CompareFunction::Less,
        "equal" => wgpu::CompareFunction::Equal,
        "less-equal" => wgpu::CompareFunction::LessEqual,
        "greater" => wgpu::CompareFunction::Greater,
        "not-equal" => wgpu::CompareFunction::NotEqual,
        "greater-equal" => wgpu::CompareFunction::GreaterEqual,
        "always" => wgpu::CompareFunction::Always,
        _ => return None,
    })
}

fn parse_stencil_op(s: Option<&str>) -> wgpu::StencilOperation {
    match s {
        Some("zero") => wgpu::StencilOperation::Zero,
        Some("replace") => wgpu::StencilOperation::Replace,
        Some("invert") => wgpu::StencilOperation::Invert,
        Some("increment-clamp") => wgpu::StencilOperation::IncrementClamp,
        Some("decrement-clamp") => wgpu::StencilOperation::DecrementClamp,
        Some("increment-wrap") => wgpu::StencilOperation::IncrementWrap,
        Some("decrement-wrap") => wgpu::StencilOperation::DecrementWrap,
        _ => wgpu::StencilOperation::Keep,
    }
}

fn parse_blend_factor(s: Option<&str>, default: wgpu::BlendFactor) -> wgpu::BlendFactor {
    use wgpu::BlendFactor as B;
    match s {
        Some("zero") => B::Zero,
        Some("one") => B::One,
        Some("src") => B::Src,
        Some("one-minus-src") => B::OneMinusSrc,
        Some("src-alpha") => B::SrcAlpha,
        Some("one-minus-src-alpha") => B::OneMinusSrcAlpha,
        Some("dst") => B::Dst,
        Some("one-minus-dst") => B::OneMinusDst,
        Some("dst-alpha") => B::DstAlpha,
        Some("one-minus-dst-alpha") => B::OneMinusDstAlpha,
        Some("src-alpha-saturated") => B::SrcAlphaSaturated,
        Some("constant") => B::Constant,
        Some("one-minus-constant") => B::OneMinusConstant,
        Some("src1") => B::Src1,
        Some("one-minus-src1") => B::OneMinusSrc1,
        Some("src1-alpha") => B::Src1Alpha,
        Some("one-minus-src1-alpha") => B::OneMinusSrc1Alpha,
        _ => default,
    }
}

fn parse_blend_op(s: Option<&str>) -> wgpu::BlendOperation {
    match s {
        Some("subtract") => wgpu::BlendOperation::Subtract,
        Some("reverse-subtract") => wgpu::BlendOperation::ReverseSubtract,
        Some("min") => wgpu::BlendOperation::Min,
        Some("max") => wgpu::BlendOperation::Max,
        _ => wgpu::BlendOperation::Add,
    }
}

fn parse_blend_component(
    scope: &mut v8::PinScope<'_, '_>,
    b_obj: v8::Local<'_, v8::Object>,
    key: &str,
) -> wgpu::BlendComponent {
    if let Some(c) = obj_get_obj(scope, b_obj, key) {
        wgpu::BlendComponent {
            src_factor: parse_blend_factor(
                obj_get_str(scope, c, "srcFactor").as_deref(),
                wgpu::BlendFactor::One,
            ),
            dst_factor: parse_blend_factor(
                obj_get_str(scope, c, "dstFactor").as_deref(),
                wgpu::BlendFactor::Zero,
            ),
            operation: parse_blend_op(obj_get_str(scope, c, "operation").as_deref()),
        }
    } else {
        wgpu::BlendComponent::REPLACE
    }
}

fn parse_stencil_face(
    scope: &mut v8::PinScope<'_, '_>,
    ds_obj: v8::Local<'_, v8::Object>,
    key: &str,
) -> wgpu::StencilFaceState {
    if let Some(f_obj) = obj_get_obj(scope, ds_obj, key) {
        wgpu::StencilFaceState {
            compare: obj_get_str(scope, f_obj, "compare")
                .and_then(|s| parse_compare_fn(&s))
                .unwrap_or(wgpu::CompareFunction::Always),
            fail_op: parse_stencil_op(obj_get_str(scope, f_obj, "failOp").as_deref()),
            depth_fail_op: parse_stencil_op(obj_get_str(scope, f_obj, "depthFailOp").as_deref()),
            pass_op: parse_stencil_op(obj_get_str(scope, f_obj, "passOp").as_deref()),
        }
    } else {
        wgpu::StencilFaceState::IGNORE
    }
}

fn parse_vertex_format(s: &str) -> Result<wgpu::VertexFormat, String> {
    use wgpu::VertexFormat as V;
    Ok(match s {
        "uint8" => V::Uint8,
        "uint8x2" => V::Uint8x2,
        "uint8x4" => V::Uint8x4,
        "sint8" => V::Sint8,
        "sint8x2" => V::Sint8x2,
        "sint8x4" => V::Sint8x4,
        "unorm8" => V::Unorm8,
        "unorm8x2" => V::Unorm8x2,
        "unorm8x4" => V::Unorm8x4,
        "snorm8" => V::Snorm8,
        "snorm8x2" => V::Snorm8x2,
        "snorm8x4" => V::Snorm8x4,
        "uint16" => V::Uint16,
        "uint16x2" => V::Uint16x2,
        "uint16x4" => V::Uint16x4,
        "sint16" => V::Sint16,
        "sint16x2" => V::Sint16x2,
        "sint16x4" => V::Sint16x4,
        "unorm16" => V::Unorm16,
        "unorm16x2" => V::Unorm16x2,
        "unorm16x4" => V::Unorm16x4,
        "snorm16" => V::Snorm16,
        "snorm16x2" => V::Snorm16x2,
        "snorm16x4" => V::Snorm16x4,
        "float16" => V::Float16,
        "float16x2" => V::Float16x2,
        "float16x4" => V::Float16x4,
        "float32" => V::Float32,
        "float32x2" => V::Float32x2,
        "float32x3" => V::Float32x3,
        "float32x4" => V::Float32x4,
        "uint32" => V::Uint32,
        "uint32x2" => V::Uint32x2,
        "uint32x3" => V::Uint32x3,
        "uint32x4" => V::Uint32x4,
        "sint32" => V::Sint32,
        "sint32x2" => V::Sint32x2,
        "sint32x3" => V::Sint32x3,
        "sint32x4" => V::Sint32x4,
        "unorm10-10-10-2" => V::Unorm10_10_10_2,
        "unorm8x4-bgra" => V::Unorm8x4Bgra,
        other => return Err(format!("unsupported GPUVertexFormat: {other}")),
    })
}

fn parse_topology(s: Option<&str>) -> wgpu::PrimitiveTopology {
    match s {
        Some("point-list") => wgpu::PrimitiveTopology::PointList,
        Some("line-list") => wgpu::PrimitiveTopology::LineList,
        Some("line-strip") => wgpu::PrimitiveTopology::LineStrip,
        Some("triangle-strip") => wgpu::PrimitiveTopology::TriangleStrip,
        _ => wgpu::PrimitiveTopology::TriangleList,
    }
}

fn parse_index_format(s: &str) -> wgpu::IndexFormat {
    match s {
        "uint32" => wgpu::IndexFormat::Uint32,
        _ => wgpu::IndexFormat::Uint16,
    }
}

fn parse_front_face(s: Option<&str>) -> wgpu::FrontFace {
    match s {
        Some("cw") => wgpu::FrontFace::Cw,
        _ => wgpu::FrontFace::Ccw,
    }
}

fn parse_cull_mode(s: Option<&str>) -> Option<wgpu::Face> {
    match s {
        Some("front") => Some(wgpu::Face::Front),
        Some("back") => Some(wgpu::Face::Back),
        _ => None,
    }
}

fn parse_extent3d(scope: &mut v8::PinScope<'_, '_>, val: v8::Local<'_, v8::Value>) -> wgpu::Extent3d {
    if let Ok(arr) = v8::Local::<v8::Array>::try_from(val) {
        let w = arr
            .get_index(scope, 0)
            .and_then(|v| v.uint32_value(scope))
            .unwrap_or(1);
        let h = arr
            .get_index(scope, 1)
            .and_then(|v| v.uint32_value(scope))
            .unwrap_or(1);
        let d = arr
            .get_index(scope, 2)
            .and_then(|v| v.uint32_value(scope))
            .unwrap_or(1);
        return wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: d,
        };
    }
    if let Ok(obj) = v8::Local::<v8::Object>::try_from(val) {
        return wgpu::Extent3d {
            width: obj_get_u32(scope, obj, "width").unwrap_or(1),
            height: obj_get_u32(scope, obj, "height").unwrap_or(1),
            depth_or_array_layers: obj_get_u32(scope, obj, "depthOrArrayLayers").unwrap_or(1),
        };
    }
    wgpu::Extent3d {
        width: 1,
        height: 1,
        depth_or_array_layers: 1,
    }
}

fn parse_origin3d(
    scope: &mut v8::PinScope<'_, '_>,
    val: Option<v8::Local<'_, v8::Value>>,
) -> wgpu::Origin3d {
    let Some(val) = val else {
        return wgpu::Origin3d::ZERO;
    };
    if let Ok(arr) = v8::Local::<v8::Array>::try_from(val) {
        return wgpu::Origin3d {
            x: arr.get_index(scope, 0).and_then(|v| v.uint32_value(scope)).unwrap_or(0),
            y: arr.get_index(scope, 1).and_then(|v| v.uint32_value(scope)).unwrap_or(0),
            z: arr.get_index(scope, 2).and_then(|v| v.uint32_value(scope)).unwrap_or(0),
        };
    }
    if let Ok(obj) = v8::Local::<v8::Object>::try_from(val) {
        return wgpu::Origin3d {
            x: obj_get_u32(scope, obj, "x").unwrap_or(0),
            y: obj_get_u32(scope, obj, "y").unwrap_or(0),
            z: obj_get_u32(scope, obj, "z").unwrap_or(0),
        };
    }
    wgpu::Origin3d::ZERO
}

fn parse_color(
    scope: &mut v8::PinScope<'_, '_>,
    val: Option<v8::Local<'_, v8::Value>>,
) -> wgpu::Color {
    let Some(val) = val else {
        return wgpu::Color::TRANSPARENT;
    };
    if let Ok(arr) = v8::Local::<v8::Array>::try_from(val) {
        return wgpu::Color {
            r: arr.get_index(scope, 0).and_then(|v| v.number_value(scope)).unwrap_or(0.0),
            g: arr.get_index(scope, 1).and_then(|v| v.number_value(scope)).unwrap_or(0.0),
            b: arr.get_index(scope, 2).and_then(|v| v.number_value(scope)).unwrap_or(0.0),
            a: arr.get_index(scope, 3).and_then(|v| v.number_value(scope)).unwrap_or(0.0),
        };
    }
    if let Ok(obj) = v8::Local::<v8::Object>::try_from(val) {
        return wgpu::Color {
            r: obj_get_f64(scope, obj, "r").unwrap_or(0.0),
            g: obj_get_f64(scope, obj, "g").unwrap_or(0.0),
            b: obj_get_f64(scope, obj, "b").unwrap_or(0.0),
            a: obj_get_f64(scope, obj, "a").unwrap_or(0.0),
        };
    }
    wgpu::Color::TRANSPARENT
}

fn buffer_usages_from_bits(bits: u32) -> wgpu::BufferUsages {
    let mut u = wgpu::BufferUsages::empty();
    if bits & 0x0001 != 0 { u |= wgpu::BufferUsages::MAP_READ; }
    if bits & 0x0002 != 0 { u |= wgpu::BufferUsages::MAP_WRITE; }
    if bits & 0x0004 != 0 { u |= wgpu::BufferUsages::COPY_SRC; }
    if bits & 0x0008 != 0 { u |= wgpu::BufferUsages::COPY_DST; }
    if bits & 0x0010 != 0 { u |= wgpu::BufferUsages::INDEX; }
    if bits & 0x0020 != 0 { u |= wgpu::BufferUsages::VERTEX; }
    if bits & 0x0040 != 0 { u |= wgpu::BufferUsages::UNIFORM; }
    if bits & 0x0080 != 0 { u |= wgpu::BufferUsages::STORAGE; }
    if bits & 0x0100 != 0 { u |= wgpu::BufferUsages::INDIRECT; }
    if bits & 0x0200 != 0 { u |= wgpu::BufferUsages::QUERY_RESOLVE; }
    u
}

fn texture_usages_from_bits(bits: u32) -> wgpu::TextureUsages {
    let mut u = wgpu::TextureUsages::empty();
    if bits & 0x01 != 0 { u |= wgpu::TextureUsages::COPY_SRC; }
    if bits & 0x02 != 0 { u |= wgpu::TextureUsages::COPY_DST; }
    if bits & 0x04 != 0 { u |= wgpu::TextureUsages::TEXTURE_BINDING; }
    if bits & 0x08 != 0 { u |= wgpu::TextureUsages::STORAGE_BINDING; }
    if bits & 0x10 != 0 { u |= wgpu::TextureUsages::RENDER_ATTACHMENT; }
    u
}

fn shader_stages_from_bits(bits: u32) -> wgpu::ShaderStages {
    let mut s = wgpu::ShaderStages::empty();
    if bits & 0x1 != 0 { s |= wgpu::ShaderStages::VERTEX; }
    if bits & 0x2 != 0 { s |= wgpu::ShaderStages::FRAGMENT; }
    if bits & 0x4 != 0 { s |= wgpu::ShaderStages::COMPUTE; }
    s
}

fn color_writes_from_bits(bits: u32) -> wgpu::ColorWrites {
    let mut w = wgpu::ColorWrites::empty();
    if bits & 0x1 != 0 { w |= wgpu::ColorWrites::RED; }
    if bits & 0x2 != 0 { w |= wgpu::ColorWrites::GREEN; }
    if bits & 0x4 != 0 { w |= wgpu::ColorWrites::BLUE; }
    if bits & 0x8 != 0 { w |= wgpu::ColorWrites::ALPHA; }
    w
}

fn features_to_js_array<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    features: wgpu::Features,
) -> v8::Local<'s, v8::Array> {
    let mut names: Vec<&'static str> = vec!["core-features-and-limits"];
    if features.contains(wgpu::Features::DEPTH_CLIP_CONTROL) {
        names.push("depth-clip-control");
    }
    if features.contains(wgpu::Features::DEPTH32FLOAT_STENCIL8) {
        names.push("depth32float-stencil8");
    }
    if features.contains(wgpu::Features::TEXTURE_COMPRESSION_BC) {
        names.push("texture-compression-bc");
    }
    if features.contains(wgpu::Features::TEXTURE_COMPRESSION_ETC2) {
        names.push("texture-compression-etc2");
    }
    if features.contains(wgpu::Features::TEXTURE_COMPRESSION_ASTC) {
        names.push("texture-compression-astc");
    }
    if features.contains(wgpu::Features::TIMESTAMP_QUERY) {
        names.push("timestamp-query");
    }
    if features.contains(wgpu::Features::INDIRECT_FIRST_INSTANCE) {
        names.push("indirect-first-instance");
    }
    if features.contains(wgpu::Features::SHADER_F16) {
        names.push("shader-f16");
    }
    if features.contains(wgpu::Features::RG11B10UFLOAT_RENDERABLE) {
        names.push("rg11b10ufloat-renderable");
    }
    if features.contains(wgpu::Features::BGRA8UNORM_STORAGE) {
        names.push("bgra8unorm-storage");
    }
    if features.contains(wgpu::Features::FLOAT32_FILTERABLE) {
        names.push("float32-filterable");
    }
    if features.contains(wgpu::Features::FLOAT32_BLENDABLE) {
        names.push("float32-blendable");
    }
    if features.contains(wgpu::Features::CLIP_DISTANCES) {
        names.push("clip-distances");
    }
    if features.contains(wgpu::Features::DUAL_SOURCE_BLENDING) {
        names.push("dual-source-blending");
    }

    let arr = v8::Array::new(scope, names.len() as i32);
    for (i, name) in names.iter().enumerate() {
        let s = v8::String::new(scope, name).unwrap();
        arr.set_index(scope, i as u32, s.into());
    }
    arr
}

fn limits_to_js_object<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    l: &wgpu::Limits,
) -> v8::Local<'s, v8::Object> {
    let obj = v8::Object::new(scope);
    set_prop_num(scope, obj, "maxTextureDimension1D", l.max_texture_dimension_1d as f64);
    set_prop_num(scope, obj, "maxTextureDimension2D", l.max_texture_dimension_2d as f64);
    set_prop_num(scope, obj, "maxTextureDimension3D", l.max_texture_dimension_3d as f64);
    set_prop_num(scope, obj, "maxTextureArrayLayers", l.max_texture_array_layers as f64);
    set_prop_num(scope, obj, "maxBindGroups", l.max_bind_groups as f64);
    set_prop_num(
        scope,
        obj,
        "maxBindGroupsPlusVertexBuffers",
        (l.max_bind_groups + l.max_vertex_buffers).max(24) as f64,
    );
    set_prop_num(scope, obj, "maxBindingsPerBindGroup", l.max_bindings_per_bind_group as f64);
    set_prop_num(
        scope,
        obj,
        "maxDynamicUniformBuffersPerPipelineLayout",
        l.max_dynamic_uniform_buffers_per_pipeline_layout as f64,
    );
    set_prop_num(
        scope,
        obj,
        "maxDynamicStorageBuffersPerPipelineLayout",
        l.max_dynamic_storage_buffers_per_pipeline_layout as f64,
    );
    set_prop_num(
        scope,
        obj,
        "maxSampledTexturesPerShaderStage",
        l.max_sampled_textures_per_shader_stage as f64,
    );
    set_prop_num(
        scope,
        obj,
        "maxSamplersPerShaderStage",
        l.max_samplers_per_shader_stage as f64,
    );
    set_prop_num(
        scope,
        obj,
        "maxStorageBuffersPerShaderStage",
        l.max_storage_buffers_per_shader_stage as f64,
    );
    set_prop_num(
        scope,
        obj,
        "maxStorageTexturesPerShaderStage",
        l.max_storage_textures_per_shader_stage as f64,
    );
    set_prop_num(
        scope,
        obj,
        "maxUniformBuffersPerShaderStage",
        l.max_uniform_buffers_per_shader_stage as f64,
    );
    set_prop_num(
        scope,
        obj,
        "maxUniformBufferBindingSize",
        l.max_uniform_buffer_binding_size as f64,
    );
    set_prop_num(
        scope,
        obj,
        "maxStorageBufferBindingSize",
        l.max_storage_buffer_binding_size as f64,
    );
    set_prop_num(
        scope,
        obj,
        "minUniformBufferOffsetAlignment",
        l.min_uniform_buffer_offset_alignment as f64,
    );
    set_prop_num(
        scope,
        obj,
        "minStorageBufferOffsetAlignment",
        l.min_storage_buffer_offset_alignment as f64,
    );
    set_prop_num(scope, obj, "maxVertexBuffers", l.max_vertex_buffers as f64);
    set_prop_num(scope, obj, "maxBufferSize", l.max_buffer_size as f64);
    set_prop_num(scope, obj, "maxVertexAttributes", l.max_vertex_attributes as f64);
    set_prop_num(
        scope,
        obj,
        "maxVertexBufferArrayStride",
        l.max_vertex_buffer_array_stride as f64,
    );
    set_prop_num(
        scope,
        obj,
        "maxInterStageShaderVariables",
        l.max_inter_stage_shader_variables.max(16) as f64,
    );
    set_prop_num(
        scope,
        obj,
        "maxInterStageShaderComponents",
        (l.max_inter_stage_shader_variables.max(16) * 4) as f64,
    );
    set_prop_num(scope, obj, "maxColorAttachments", l.max_color_attachments as f64);
    set_prop_num(
        scope,
        obj,
        "maxColorAttachmentBytesPerSample",
        l.max_color_attachment_bytes_per_sample as f64,
    );
    set_prop_num(
        scope,
        obj,
        "maxComputeWorkgroupStorageSize",
        l.max_compute_workgroup_storage_size as f64,
    );
    set_prop_num(
        scope,
        obj,
        "maxComputeInvocationsPerWorkgroup",
        l.max_compute_invocations_per_workgroup as f64,
    );
    set_prop_num(
        scope,
        obj,
        "maxComputeWorkgroupSizeX",
        l.max_compute_workgroup_size_x as f64,
    );
    set_prop_num(
        scope,
        obj,
        "maxComputeWorkgroupSizeY",
        l.max_compute_workgroup_size_y as f64,
    );
    set_prop_num(
        scope,
        obj,
        "maxComputeWorkgroupSizeZ",
        l.max_compute_workgroup_size_z as f64,
    );
    set_prop_num(
        scope,
        obj,
        "maxComputeWorkgroupsPerDimension",
        l.max_compute_workgroups_per_dimension as f64,
    );
    obj
}

fn parse_pipeline_constants(
    scope: &mut v8::PinScope<'_, '_>,
    stage_obj: v8::Local<'_, v8::Object>,
) -> Vec<(String, f64)> {
    let mut out = Vec::new();
    let Some(constants_obj) = obj_get_obj(scope, stage_obj, "constants") else {
        return out;
    };
    let Some(keys) = constants_obj.get_own_property_names(scope, Default::default()) else {
        return out;
    };
    for i in 0..keys.length() {
        let Some(k_val) = keys.get_index(scope, i) else { continue };
        let k_str = k_val.to_rust_string_lossy(scope);
        if let Some(v) = constants_obj.get(scope, k_val) {
            let num = if v.is_boolean() {
                if v.boolean_value(scope) { 1.0 } else { 0.0 }
            } else {
                v.number_value(scope).unwrap_or(0.0)
            };
            out.push((k_str, num));
        }
    }
    out
}

fn parse_dynamic_offsets(
    scope: &mut v8::PinScope<'_, '_>,
    val: v8::Local<'_, v8::Value>,
    start_arg: v8::Local<'_, v8::Value>,
    len_arg: v8::Local<'_, v8::Value>,
) -> Vec<u32> {
    if val.is_undefined() || val.is_null() {
        return Vec::new();
    }
    if let Ok(u32_arr) = v8::Local::<v8::Uint32Array>::try_from(val) {
        let total = u32_arr.length();
        let start = start_arg.uint32_value(scope).unwrap_or(0) as usize;
        let len = if len_arg.is_undefined() || len_arg.is_null() {
            total.saturating_sub(start)
        } else {
            len_arg.uint32_value(scope).unwrap_or(0) as usize
        };
        let mut out = Vec::with_capacity(len);
        for i in start..(start + len).min(total) {
            if let Some(v) = u32_arr
                .get_index(scope, i as u32)
                .and_then(|v| v.uint32_value(scope))
            {
                out.push(v);
            }
        }
        return out;
    }
    if let Ok(arr) = v8::Local::<v8::Array>::try_from(val) {
        let len = arr.length();
        let mut out = Vec::with_capacity(len as usize);
        for i in 0..len {
            if let Some(v) = arr.get_index(scope, i).and_then(|v| v.uint32_value(scope)) {
                out.push(v);
            }
        }
        return out;
    }
    Vec::new()
}

fn parse_texel_copy_texture_args(
    scope: &mut v8::PinScope<'_, '_>,
    val: v8::Local<'_, v8::Value>,
) -> Option<ParsedTexelCopyTexture> {
    let obj = v8::Local::<v8::Object>::try_from(val).ok()?;
    let tex_id = obj_get_handle(scope, obj, "texture")?;
    let mip_level = obj_get_u32(scope, obj, "mipLevel").unwrap_or(0);
    let origin_val = obj_get(scope, obj, "origin");
    let origin = parse_origin3d(scope, origin_val);
    let aspect = parse_texture_aspect(obj_get_str(scope, obj, "aspect").as_deref());
    Some(ParsedTexelCopyTexture {
        tex_id,
        mip_level,
        origin,
        aspect,
    })
}

fn parse_texel_copy_buffer_args(
    scope: &mut v8::PinScope<'_, '_>,
    val: v8::Local<'_, v8::Value>,
) -> Option<ParsedTexelCopyBuffer> {
    let obj = v8::Local::<v8::Object>::try_from(val).ok()?;
    let buf_id = obj_get_handle(scope, obj, "buffer")?;
    let offset = obj_get_u64(scope, obj, "offset").unwrap_or(0);
    let bytes_per_row = obj_get_u32(scope, obj, "bytesPerRow");
    let rows_per_image = obj_get_u32(scope, obj, "rowsPerImage");
    Some(ParsedTexelCopyBuffer {
        buf_id,
        offset,
        bytes_per_row,
        rows_per_image,
    })
}

fn parse_render_cmd_args(
    scope: &mut v8::PinScope<'_, '_>,
    args: &v8::FunctionCallbackArguments,
) -> Option<ParsedRenderCmd> {
    let op = args.get(1).to_rust_string_lossy(scope);
    match op.as_str() {
        "setPipeline" => Some(ParsedRenderCmd::SetPipeline(extract_handle_id(scope, args.get(2))?)),
        "setBindGroup" => {
            let index = args.get(2).uint32_value(scope).unwrap_or(0);
            let bind_group_id = extract_handle_id(scope, args.get(3));
            let dynamic_offsets =
                parse_dynamic_offsets(scope, args.get(4), args.get(5), args.get(6));
            Some(ParsedRenderCmd::SetBindGroup {
                index,
                bind_group_id,
                dynamic_offsets,
            })
        }
        "setVertexBuffer" => {
            let slot = args.get(2).uint32_value(scope).unwrap_or(0);
            let buffer_id = extract_handle_id(scope, args.get(3));
            let offset = args.get(4).number_value(scope).map(|n| n.max(0.0) as u64).unwrap_or(0);
            let size = if args.get(5).is_undefined() || args.get(5).is_null() {
                None
            } else {
                args.get(5).number_value(scope).map(|n| n.max(0.0) as u64)
            };
            Some(ParsedRenderCmd::SetVertexBuffer {
                slot,
                buffer_id,
                offset,
                size,
            })
        }
        "setIndexBuffer" => {
            let buffer_id = extract_handle_id(scope, args.get(2))?;
            let format = parse_index_format(&args.get(3).to_rust_string_lossy(scope));
            let offset = args.get(4).number_value(scope).map(|n| n.max(0.0) as u64).unwrap_or(0);
            let size = if args.get(5).is_undefined() || args.get(5).is_null() {
                None
            } else {
                args.get(5).number_value(scope).map(|n| n.max(0.0) as u64)
            };
            Some(ParsedRenderCmd::SetIndexBuffer {
                buffer_id,
                format,
                offset,
                size,
            })
        }
        "setViewport" => Some(ParsedRenderCmd::SetViewport {
            x: args.get(2).number_value(scope).unwrap_or(0.0) as f32,
            y: args.get(3).number_value(scope).unwrap_or(0.0) as f32,
            w: args.get(4).number_value(scope).unwrap_or(1.0) as f32,
            h: args.get(5).number_value(scope).unwrap_or(1.0) as f32,
            min_depth: args.get(6).number_value(scope).unwrap_or(0.0) as f32,
            max_depth: args.get(7).number_value(scope).unwrap_or(1.0) as f32,
        }),
        "setScissorRect" => Some(ParsedRenderCmd::SetScissorRect {
            x: args.get(2).uint32_value(scope).unwrap_or(0),
            y: args.get(3).uint32_value(scope).unwrap_or(0),
            w: args.get(4).uint32_value(scope).unwrap_or(0),
            h: args.get(5).uint32_value(scope).unwrap_or(0),
        }),
        "setBlendConstant" => {
            let color = parse_color(scope, Some(args.get(2)));
            Some(ParsedRenderCmd::SetBlendConstant(color))
        }
        "setStencilReference" => {
            Some(ParsedRenderCmd::SetStencilReference(args.get(2).uint32_value(scope).unwrap_or(0)))
        }
        "draw" => Some(ParsedRenderCmd::Draw {
            vertex_count: args.get(2).uint32_value(scope).unwrap_or(0),
            instance_count: if args.get(3).is_undefined() {
                1
            } else {
                args.get(3).uint32_value(scope).unwrap_or(1)
            },
            first_vertex: args.get(4).uint32_value(scope).unwrap_or(0),
            first_instance: args.get(5).uint32_value(scope).unwrap_or(0),
        }),
        "drawIndexed" => Some(ParsedRenderCmd::DrawIndexed {
            index_count: args.get(2).uint32_value(scope).unwrap_or(0),
            instance_count: if args.get(3).is_undefined() {
                1
            } else {
                args.get(3).uint32_value(scope).unwrap_or(1)
            },
            first_index: args.get(4).uint32_value(scope).unwrap_or(0),
            base_vertex: args.get(5).int32_value(scope).unwrap_or(0),
            first_instance: args.get(6).uint32_value(scope).unwrap_or(0),
        }),
        "drawIndirect" => Some(ParsedRenderCmd::DrawIndirect {
            buffer_id: extract_handle_id(scope, args.get(2))?,
            offset: args.get(3).number_value(scope).map(|n| n.max(0.0) as u64).unwrap_or(0),
        }),
        "drawIndexedIndirect" => Some(ParsedRenderCmd::DrawIndexedIndirect {
            buffer_id: extract_handle_id(scope, args.get(2))?,
            offset: args.get(3).number_value(scope).map(|n| n.max(0.0) as u64).unwrap_or(0),
        }),
        "executeBundles" => {
            let Ok(arr) = v8::Local::<v8::Array>::try_from(args.get(2)) else {
                return None;
            };
            let mut ids = Vec::with_capacity(arr.length() as usize);
            for i in 0..arr.length() {
                if let Some(v) = arr.get_index(scope, i)
                    && let Some(id) = extract_handle_id(scope, v)
                {
                    ids.push(id);
                }
            }
            Some(ParsedRenderCmd::ExecuteBundles(ids))
        }
        "beginOcclusionQuery" => Some(ParsedRenderCmd::BeginOcclusionQuery(
            args.get(2).uint32_value(scope).unwrap_or(0),
        )),
        "endOcclusionQuery" => Some(ParsedRenderCmd::EndOcclusionQuery),
        _ => None,
    }
}

// ============================================================================
// V8 Callbacks — Adapter / Device
// ============================================================================

pub(crate) fn cb_gpu_get_preferred_canvas_format(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let fmt = scope
        .get_slot::<HostSlot>()
        .and_then(|slot| slot.webgpu.borrow().backend())
        .map(|b| format_to_str(b.preferred_format()))
        .unwrap_or("bgra8unorm");
    rv.set(v8::String::new(scope, fmt).unwrap().into());
}

pub(crate) fn cb_gpu_request_adapter(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let backend = {
        let slot = scope.get_slot::<HostSlot>().unwrap();
        let mut state = slot.webgpu.borrow_mut();
        match state.ensure_backend() {
            Ok(b) => b,
            Err(e) => {
                eprintln!("[keel-webgpu] requestAdapter failed: {e}");
                rv.set_null();
                return;
            }
        }
    };

    let info = backend.adapter().get_info();
    let features = features_to_js_array(scope, backend.device().features());
    let limits = limits_to_js_object(scope, &backend.device().limits());

    let info_obj = v8::Object::new(scope);
    set_prop_str(scope, info_obj, "vendor", &format!("0x{:x}", info.vendor));
    set_prop_str(scope, info_obj, "architecture", &format!("{:?}", info.backend));
    set_prop_str(scope, info_obj, "device", &info.name);
    set_prop_str(scope, info_obj, "description", &info.driver_info);

    let out = v8::Object::new(scope);
    let k_features = v8::String::new(scope, "features").unwrap();
    out.set(scope, k_features.into(), features.into());
    let k_limits = v8::String::new(scope, "limits").unwrap();
    out.set(scope, k_limits.into(), limits.into());
    let k_info = v8::String::new(scope, "info").unwrap();
    out.set(scope, k_info.into(), info_obj.into());
    let k_fallback = v8::String::new(scope, "isFallbackAdapter").unwrap();
    let is_fallback = v8::Boolean::new(scope, info.device_type == wgpu::DeviceType::Cpu);
    out.set(scope, k_fallback.into(), is_fallback.into());

    rv.set(out.into());
}

pub(crate) fn cb_gpu_request_device(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let backend = {
        let slot = scope.get_slot::<HostSlot>().unwrap();
        let mut state = slot.webgpu.borrow_mut();
        state.ensure_backend()
    };
    let backend = match backend {
        Ok(b) => b,
        Err(e) => {
            throw_error(scope, &e);
            return;
        }
    };

    let features = features_to_js_array(scope, backend.device().features());
    let limits = limits_to_js_object(scope, &backend.device().limits());

    let out = v8::Object::new(scope);
    let k_features = v8::String::new(scope, "features").unwrap();
    out.set(scope, k_features.into(), features.into());
    let k_limits = v8::String::new(scope, "limits").unwrap();
    out.set(scope, k_limits.into(), limits.into());
    rv.set(out.into());
}

pub(crate) fn cb_gpu_device_destroy(
    _scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    // Shared wgpu::Device is owned by WebGpuBackend / GpuRenderer; keep alive for compositor.
}

pub(crate) fn cb_gpu_device_push_error_scope(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let filter_str = args.get(0).to_rust_string_lossy(scope);
    let filter = match filter_str.as_str() {
        "out-of-memory" => wgpu::ErrorFilter::OutOfMemory,
        "internal" => wgpu::ErrorFilter::Internal,
        _ => wgpu::ErrorFilter::Validation,
    };
    let slot = scope.get_slot::<HostSlot>().unwrap();
    let mut state = slot.webgpu.borrow_mut();
    if let Ok(b) = state.ensure_backend() {
        let guard = b.device().push_error_scope(filter);
        state.error_scopes.push(guard);
    }
}

pub(crate) fn cb_gpu_device_pop_error_scope(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let guard = {
        let slot = scope.get_slot::<HostSlot>().unwrap();
        let mut state = slot.webgpu.borrow_mut();
        state.error_scopes.pop()
    };
    let Some(guard) = guard else {
        rv.set_null();
        return;
    };
    match pollster::block_on(guard.pop()) {
        Some(err) => {
            let obj = v8::Object::new(scope);
            let kind = match &err {
                wgpu::Error::OutOfMemory { .. } => "out-of-memory",
                wgpu::Error::Validation { .. } => "validation",
                wgpu::Error::Internal { .. } => "internal",
            };
            set_prop_str(scope, obj, "type", kind);
            set_prop_str(scope, obj, "message", &err.to_string());
            rv.set(obj.into());
        }
        None => rv.set_null(),
    }
}

// ============================================================================
// V8 Callbacks — GPUBuffer
// ============================================================================

pub(crate) fn cb_gpu_create_buffer(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let Ok(desc) = v8::Local::<v8::Object>::try_from(args.get(0)) else {
        throw_error(scope, "createBuffer requires a descriptor object");
        return;
    };
    let size = obj_get_u64(scope, desc, "size").unwrap_or(0);
    let usage_bits = obj_get_u32(scope, desc, "usage").unwrap_or(0);
    let mapped_at_creation = obj_get_bool(scope, desc, "mappedAtCreation").unwrap_or(false);
    let label = obj_get_str(scope, desc, "label");

    let res: Result<u32, String> = {
        let slot = scope.get_slot::<HostSlot>().unwrap();
        let mut state = slot.webgpu.borrow_mut();
        state.ensure_backend().map(|backend| {
            let alloc_size = if mapped_at_creation {
                size.max(4).div_ceil(4) * 4
            } else {
                size.max(4)
            };
            let buffer = backend.device().create_buffer(&wgpu::BufferDescriptor {
                label: label.as_deref(),
                size: alloc_size,
                usage: buffer_usages_from_bits(usage_bits),
                mapped_at_creation,
            });
            let id = state.alloc_id();
            state.buffers.insert(
                id,
                BufferEntry {
                    buffer,
                    size,
                    usage: usage_bits,
                    map_state: if mapped_at_creation {
                        BufferMapState::MappedWrite
                    } else {
                        BufferMapState::Unmapped
                    },
                    mapped_ranges: Vec::new(),
                },
            );
            id
        })
    };

    match res {
        Ok(id) => rv.set_uint32(id),
        Err(e) => throw_error(scope, &e),
    }
}

pub(crate) fn cb_gpu_buffer_get_mapped_range(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0);
    let offset = args.get(1).number_value(scope).map(|n| n.max(0.0) as u64).unwrap_or(0);
    let size_opt = if args.get(2).is_undefined() || args.get(2).is_null() {
        None
    } else {
        args.get(2).number_value(scope).map(|n| n.max(0.0) as u64)
    };

    let res: Result<(u64, Vec<u8>), String> = {
        let slot = scope.get_slot::<HostSlot>().unwrap();
        let state = slot.webgpu.borrow();
        match state.buffers.get(&id) {
            None => Err("GPUBuffer not found".into()),
            Some(entry) if entry.map_state == BufferMapState::Unmapped => {
                Err("GPUBuffer is not mapped".into())
            }
            Some(entry) => {
                let len = size_opt.unwrap_or_else(|| entry.size.saturating_sub(offset));
                let slice = entry.buffer.slice(offset..(offset + len));
                slice
                    .get_mapped_range()
                    .map(|view| (len, view.to_vec()))
                    .map_err(|e| format!("getMappedRange failed: {e:?}"))
            }
        }
    };

    let (len, init_bytes) = match res {
        Ok(v) => v,
        Err(e) => {
            throw_error(scope, &e);
            return;
        }
    };

    let ab = v8::ArrayBuffer::new(scope, len as usize);
    if !init_bytes.is_empty()
        && let Some(data_ptr) = ab.get_backing_store().data()
    {
        // SAFETY: `ab` was just allocated with `len` bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(
                init_bytes.as_ptr(),
                data_ptr.as_ptr() as *mut u8,
                init_bytes.len().min(len as usize),
            );
        }
    }

    let global_ab = v8::Global::new(scope, ab);
    {
        let slot = scope.get_slot::<HostSlot>().unwrap();
        let mut state = slot.webgpu.borrow_mut();
        if let Some(entry) = state.buffers.get_mut(&id) {
            entry.mapped_ranges.push((offset, len, global_ab));
        }
    }
    rv.set(ab.into());
}

pub(crate) fn cb_gpu_buffer_map_async(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0);
    let mode_bits = args.get(1).uint32_value(scope).unwrap_or(1);
    let offset = args.get(2).number_value(scope).map(|n| n.max(0.0) as u64).unwrap_or(0);
    let size_opt = if args.get(3).is_undefined() || args.get(3).is_null() {
        None
    } else {
        args.get(3).number_value(scope).map(|n| n.max(0.0) as u64)
    };

    let map_mode = if mode_bits & 0x2 != 0 {
        wgpu::MapMode::Write
    } else {
        wgpu::MapMode::Read
    };

    let res: Result<(), String> = {
        let slot = scope.get_slot::<HostSlot>().unwrap();
        let mut state = slot.webgpu.borrow_mut();
        match state.ensure_backend() {
            Err(e) => Err(e),
            Ok(backend) => match state.buffers.get_mut(&id) {
                None => Err("GPUBuffer not found".into()),
                Some(entry) => {
                    let end = match size_opt {
                        Some(s) => offset + s,
                        None => entry.size,
                    };
                    let slice = entry.buffer.slice(offset..end);
                    let (tx, rx) = std::sync::mpsc::channel();
                    slice.map_async(map_mode, move |r| {
                        let _ = tx.send(r);
                    });
                    let _ = backend.device().poll(wgpu::PollType::Wait {
                        submission_index: None,
                        timeout: None,
                    });
                    match rx.recv() {
                        Ok(Ok(())) => {
                            entry.map_state = if map_mode == wgpu::MapMode::Write {
                                BufferMapState::MappedWrite
                            } else {
                                BufferMapState::MappedRead
                            };
                            Ok(())
                        }
                        Ok(Err(e)) => Err(format!("buffer mapAsync failed: {e:?}")),
                        Err(e) => Err(format!("buffer mapAsync channel failed: {e}")),
                    }
                }
            },
        }
    };

    match res {
        Ok(()) => rv.set_bool(true),
        Err(e) => throw_error(scope, &e),
    }
}

pub(crate) fn cb_gpu_buffer_unmap(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0);
    let (map_state, ranges) = {
        let slot = scope.get_slot::<HostSlot>().unwrap();
        let mut state = slot.webgpu.borrow_mut();
        let Some(entry) = state.buffers.get_mut(&id) else {
            return;
        };
        let ms = entry.map_state;
        let rs = std::mem::take(&mut entry.mapped_ranges);
        (ms, rs)
    };

    let mut pending_writes: Vec<(u64, Vec<u8>)> = Vec::new();
    if map_state == BufferMapState::MappedWrite {
        for (offset, len, global_ab) in &ranges {
            let local_ab = v8::Local::new(scope, global_ab);
            let store = local_ab.get_backing_store();
            let copy_len = (*len as usize).min(store.byte_length());
            if copy_len > 0
                && let Some(ptr) = store.data()
            {
                // SAFETY: Backing store valid for `store.byte_length()` bytes.
                let bytes =
                    unsafe { std::slice::from_raw_parts(ptr.as_ptr() as *const u8, copy_len) };
                pending_writes.push((*offset, bytes.to_vec()));
            }
        }
    }
    drop(ranges);

    let slot = scope.get_slot::<HostSlot>().unwrap();
    let mut state = slot.webgpu.borrow_mut();
    if let Some(entry) = state.buffers.get_mut(&id) {
        if map_state == BufferMapState::MappedWrite {
            for (offset, bytes) in pending_writes {
                let slice = entry.buffer.slice(offset..(offset + bytes.len() as u64));
                if let Ok(mut mapped) = slice.get_mapped_range_mut() {
                    mapped.copy_from_slice(&bytes);
                }
            }
        }
        if entry.map_state != BufferMapState::Unmapped {
            entry.buffer.unmap();
            entry.map_state = BufferMapState::Unmapped;
        }
    }
}

pub(crate) fn cb_gpu_buffer_destroy(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0);
    let slot = scope.get_slot::<HostSlot>().unwrap();
    let mut state = slot.webgpu.borrow_mut();
    if let Some(entry) = state.buffers.remove(&id) {
        entry.buffer.destroy();
    }
}

// ============================================================================
// V8 Callbacks — GPUTexture & GPUTextureView & GPUSampler
// ============================================================================

pub(crate) fn cb_gpu_create_texture(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let Ok(desc) = v8::Local::<v8::Object>::try_from(args.get(0)) else {
        throw_error(scope, "createTexture requires a descriptor object");
        return;
    };
    let size = obj_get(scope, desc, "size")
        .map(|v| parse_extent3d(scope, v))
        .unwrap_or(wgpu::Extent3d {
            width: 1,
            height: 1,
            depth_or_array_layers: 1,
        });
    let mip_level_count = obj_get_u32(scope, desc, "mipLevelCount").unwrap_or(1).max(1);
    let sample_count = obj_get_u32(scope, desc, "sampleCount").unwrap_or(1).max(1);
    let dim_str = obj_get_str(scope, desc, "dimension");
    let dimension = parse_texture_dimension(dim_str.as_deref());
    let fmt_str = obj_get_str(scope, desc, "format").unwrap_or_else(|| "rgba8unorm".into());
    let format = match parse_texture_format(&fmt_str) {
        Ok(f) => f,
        Err(e) => {
            throw_error(scope, &e);
            return;
        }
    };
    let usage_bits = obj_get_u32(scope, desc, "usage").unwrap_or(0);
    let label = obj_get_str(scope, desc, "label");

    let mut view_formats = Vec::new();
    if let Some(vf_arr) = obj_get_array(scope, desc, "viewFormats") {
        for i in 0..vf_arr.length() {
            if let Some(v) = vf_arr.get_index(scope, i)
                && let Ok(f) = parse_texture_format(&v.to_rust_string_lossy(scope))
            {
                view_formats.push(f);
            }
        }
    }

    let res: Result<u32, String> = {
        let slot = scope.get_slot::<HostSlot>().unwrap();
        let mut state = slot.webgpu.borrow_mut();
        state.ensure_backend().map(|backend| {
            let texture = backend.device().create_texture(&wgpu::TextureDescriptor {
                label: label.as_deref(),
                size: wgpu::Extent3d {
                    width: size.width.max(1),
                    height: size.height.max(1),
                    depth_or_array_layers: size.depth_or_array_layers.max(1),
                },
                mip_level_count,
                sample_count,
                dimension,
                format,
                usage: texture_usages_from_bits(usage_bits),
                view_formats: &view_formats,
            });
            let id = state.alloc_id();
            state.textures.insert(
                id,
                TextureEntry {
                    texture,
                    width: size.width.max(1),
                    height: size.height.max(1),
                    depth_or_array_layers: size.depth_or_array_layers.max(1),
                    mip_level_count,
                    sample_count,
                    dimension,
                    format,
                    usage: usage_bits,
                },
            );
            id
        })
    };

    match res {
        Ok(id) => rv.set_uint32(id),
        Err(e) => throw_error(scope, &e),
    }
}

pub(crate) fn cb_gpu_texture_create_view(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let tex_id = args.get(0).uint32_value(scope).unwrap_or(0);
    let desc_obj = v8::Local::<v8::Object>::try_from(args.get(1)).ok();

    let (label, format, dimension, aspect, base_mip_level, mip_level_count, base_array_layer, array_layer_count, usage) =
        if let Some(d) = desc_obj {
            (
                obj_get_str(scope, d, "label"),
                obj_get_str(scope, d, "format").and_then(|s| parse_texture_format(&s).ok()),
                obj_get_str(scope, d, "dimension").map(|s| parse_texture_view_dimension(&s)),
                parse_texture_aspect(obj_get_str(scope, d, "aspect").as_deref()),
                obj_get_u32(scope, d, "baseMipLevel").unwrap_or(0),
                obj_get_u32(scope, d, "mipLevelCount"),
                obj_get_u32(scope, d, "baseArrayLayer").unwrap_or(0),
                obj_get_u32(scope, d, "arrayLayerCount"),
                obj_get_u32(scope, d, "usage").map(texture_usages_from_bits),
            )
        } else {
            (None, None, None, wgpu::TextureAspect::All, 0, None, 0, None, None)
        };

    let res: Result<u32, String> = {
        let slot = scope.get_slot::<HostSlot>().unwrap();
        let mut state = slot.webgpu.borrow_mut();
        match state.textures.get(&tex_id) {
            None => Err("GPUTexture not found".into()),
            Some(entry) => {
                let view = entry.texture.create_view(&wgpu::TextureViewDescriptor {
                    label: label.as_deref(),
                    format,
                    dimension,
                    usage,
                    aspect,
                    base_mip_level,
                    mip_level_count,
                    base_array_layer,
                    array_layer_count,
                });
                let view_id = state.alloc_id();
                state.texture_views.insert(view_id, view);
                Ok(view_id)
            }
        }
    };

    match res {
        Ok(id) => rv.set_uint32(id),
        Err(e) => throw_error(scope, &e),
    }
}

pub(crate) fn cb_gpu_texture_destroy(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0);
    let slot = scope.get_slot::<HostSlot>().unwrap();
    let mut state = slot.webgpu.borrow_mut();
    if let Some(entry) = state.textures.remove(&id) {
        entry.texture.destroy();
    }
}

pub(crate) fn cb_gpu_create_sampler(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let desc_obj = v8::Local::<v8::Object>::try_from(args.get(0)).ok();
    let (label, addr_u, addr_v, addr_w, mag, min, mip, lod_min, lod_max, compare, max_aniso) =
        if let Some(d) = desc_obj {
            (
                obj_get_str(scope, d, "label"),
                parse_address_mode(obj_get_str(scope, d, "addressModeU").as_deref()),
                parse_address_mode(obj_get_str(scope, d, "addressModeV").as_deref()),
                parse_address_mode(obj_get_str(scope, d, "addressModeW").as_deref()),
                parse_filter_mode(obj_get_str(scope, d, "magFilter").as_deref()),
                parse_filter_mode(obj_get_str(scope, d, "minFilter").as_deref()),
                parse_mipmap_filter_mode(obj_get_str(scope, d, "mipmapFilter").as_deref()),
                obj_get_f32(scope, d, "lodMinClamp").unwrap_or(0.0),
                obj_get_f32(scope, d, "lodMaxClamp").unwrap_or(32.0),
                obj_get_str(scope, d, "compare").and_then(|s| parse_compare_fn(&s)),
                obj_get_u32(scope, d, "maxAnisotropy").unwrap_or(1).clamp(1, 16) as u16,
            )
        } else {
            (
                None,
                wgpu::AddressMode::ClampToEdge,
                wgpu::AddressMode::ClampToEdge,
                wgpu::AddressMode::ClampToEdge,
                wgpu::FilterMode::Nearest,
                wgpu::FilterMode::Nearest,
                wgpu::MipmapFilterMode::Nearest,
                0.0,
                32.0,
                None,
                1,
            )
        };

    let anisotropy_clamp = if mag == wgpu::FilterMode::Linear
        && min == wgpu::FilterMode::Linear
        && mip == wgpu::MipmapFilterMode::Linear
    {
        max_aniso
    } else {
        1
    };

    let res: Result<u32, String> = {
        let slot = scope.get_slot::<HostSlot>().unwrap();
        let mut state = slot.webgpu.borrow_mut();
        state.ensure_backend().map(|backend| {
            let sampler = backend.device().create_sampler(&wgpu::SamplerDescriptor {
                label: label.as_deref(),
                address_mode_u: addr_u,
                address_mode_v: addr_v,
                address_mode_w: addr_w,
                mag_filter: mag,
                min_filter: min,
                mipmap_filter: mip,
                lod_min_clamp: lod_min,
                lod_max_clamp: lod_max,
                compare,
                anisotropy_clamp,
                border_color: None,
            });
            let id = state.alloc_id();
            state.samplers.insert(id, sampler);
            id
        })
    };

    match res {
        Ok(id) => rv.set_uint32(id),
        Err(e) => throw_error(scope, &e),
    }
}

// ============================================================================
// V8 Callbacks — Shaders, BindGroups, Pipelines
// ============================================================================

pub(crate) fn cb_gpu_create_shader_module(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let Ok(desc) = v8::Local::<v8::Object>::try_from(args.get(0)) else {
        throw_error(scope, "createShaderModule requires a descriptor object");
        return;
    };
    let code = obj_get_str(scope, desc, "code").unwrap_or_default();
    let label = obj_get_str(scope, desc, "label");

    let res: Result<u32, String> = {
        let slot = scope.get_slot::<HostSlot>().unwrap();
        let mut state = slot.webgpu.borrow_mut();
        state.ensure_backend().map(|backend| {
            let module = backend
                .device()
                .create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: label.as_deref(),
                    source: wgpu::ShaderSource::Wgsl(code.into()),
                });
            let id = state.alloc_id();
            state.shader_modules.insert(id, module);
            id
        })
    };

    match res {
        Ok(id) => rv.set_uint32(id),
        Err(e) => throw_error(scope, &e),
    }
}

pub(crate) fn cb_gpu_create_bind_group_layout(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let Ok(desc) = v8::Local::<v8::Object>::try_from(args.get(0)) else {
        throw_error(scope, "createBindGroupLayout requires a descriptor object");
        return;
    };
    let label = obj_get_str(scope, desc, "label");
    let mut entries = Vec::new();
    if let Some(arr) = obj_get_array(scope, desc, "entries") {
        for i in 0..arr.length() {
            let Some(v) = arr.get_index(scope, i) else { continue };
            let Ok(e) = v8::Local::<v8::Object>::try_from(v) else { continue };
            let binding = obj_get_u32(scope, e, "binding").unwrap_or(0);
            let visibility = shader_stages_from_bits(obj_get_u32(scope, e, "visibility").unwrap_or(0));

            let ty = if let Some(buf) = obj_get_obj(scope, e, "buffer") {
                let bty = match obj_get_str(scope, buf, "type").as_deref() {
                    Some("storage") => wgpu::BufferBindingType::Storage { read_only: false },
                    Some("read-only-storage") => wgpu::BufferBindingType::Storage { read_only: true },
                    _ => wgpu::BufferBindingType::Uniform,
                };
                let has_dynamic_offset = obj_get_bool(scope, buf, "hasDynamicOffset").unwrap_or(false);
                let min_binding_size =
                    obj_get_u64(scope, buf, "minBindingSize").and_then(std::num::NonZeroU64::new);
                wgpu::BindingType::Buffer {
                    ty: bty,
                    has_dynamic_offset,
                    min_binding_size,
                }
            } else if let Some(samp) = obj_get_obj(scope, e, "sampler") {
                let sty = match obj_get_str(scope, samp, "type").as_deref() {
                    Some("non-filtering") => wgpu::SamplerBindingType::NonFiltering,
                    Some("comparison") => wgpu::SamplerBindingType::Comparison,
                    _ => wgpu::SamplerBindingType::Filtering,
                };
                wgpu::BindingType::Sampler(sty)
            } else if let Some(tex) = obj_get_obj(scope, e, "texture") {
                let sample_type = match obj_get_str(scope, tex, "sampleType").as_deref() {
                    Some("unfilterable-float") => {
                        wgpu::TextureSampleType::Float { filterable: false }
                    }
                    Some("depth") => wgpu::TextureSampleType::Depth,
                    Some("sint") => wgpu::TextureSampleType::Sint,
                    Some("uint") => wgpu::TextureSampleType::Uint,
                    _ => wgpu::TextureSampleType::Float { filterable: true },
                };
                let view_dimension = obj_get_str(scope, tex, "viewDimension")
                    .map(|s| parse_texture_view_dimension(&s))
                    .unwrap_or(wgpu::TextureViewDimension::D2);
                let multisampled = obj_get_bool(scope, tex, "multisampled").unwrap_or(false);
                wgpu::BindingType::Texture {
                    sample_type,
                    view_dimension,
                    multisampled,
                }
            } else if let Some(stex) = obj_get_obj(scope, e, "storageTexture") {
                let access = match obj_get_str(scope, stex, "access").as_deref() {
                    Some("read-only") => wgpu::StorageTextureAccess::ReadOnly,
                    Some("read-write") => wgpu::StorageTextureAccess::ReadWrite,
                    _ => wgpu::StorageTextureAccess::WriteOnly,
                };
                let fmt_str = obj_get_str(scope, stex, "format").unwrap_or_else(|| "rgba8unorm".into());
                let format = match parse_texture_format(&fmt_str) {
                    Ok(f) => f,
                    Err(err) => {
                        throw_error(scope, &err);
                        return;
                    }
                };
                let view_dimension = obj_get_str(scope, stex, "viewDimension")
                    .map(|s| parse_texture_view_dimension(&s))
                    .unwrap_or(wgpu::TextureViewDimension::D2);
                wgpu::BindingType::StorageTexture {
                    access,
                    format,
                    view_dimension,
                }
            } else {
                continue;
            };

            entries.push(wgpu::BindGroupLayoutEntry {
                binding,
                visibility,
                ty,
                count: None,
            });
        }
    }

    let res: Result<u32, String> = {
        let slot = scope.get_slot::<HostSlot>().unwrap();
        let mut state = slot.webgpu.borrow_mut();
        state.ensure_backend().map(|backend| {
            let bgl = backend
                .device()
                .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: label.as_deref(),
                    entries: &entries,
                });
            let id = state.alloc_id();
            state.bind_group_layouts.insert(id, bgl);
            id
        })
    };

    match res {
        Ok(id) => rv.set_uint32(id),
        Err(e) => throw_error(scope, &e),
    }
}

enum OwnedBindResource {
    Buffer {
        buffer: wgpu::Buffer,
        offset: u64,
        size: Option<std::num::NonZeroU64>,
    },
    Sampler(wgpu::Sampler),
    TextureView(wgpu::TextureView),
}

pub(crate) fn cb_gpu_create_bind_group(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let Ok(desc) = v8::Local::<v8::Object>::try_from(args.get(0)) else {
        throw_error(scope, "createBindGroup requires a descriptor object");
        return;
    };
    let label = obj_get_str(scope, desc, "label");
    let Some(layout_id) = obj_get_handle(scope, desc, "layout") else {
        throw_error(scope, "createBindGroup missing layout");
        return;
    };

    enum ParsedRes {
        Buffer { id: u32, offset: u64, size: Option<u64> },
        Sampler(u32),
        TextureView(u32),
    }
    let mut parsed = Vec::new();
    if let Some(arr) = obj_get_array(scope, desc, "entries") {
        for i in 0..arr.length() {
            let Some(v) = arr.get_index(scope, i) else { continue };
            let Ok(e) = v8::Local::<v8::Object>::try_from(v) else { continue };
            let binding = obj_get_u32(scope, e, "binding").unwrap_or(0);
            let Some(res_val) = obj_get(scope, e, "resource") else { continue };
            let Ok(res_obj) = v8::Local::<v8::Object>::try_from(res_val) else { continue };

            if let Some(buf_id) = obj_get_handle(scope, res_obj, "buffer") {
                let offset = obj_get_u64(scope, res_obj, "offset").unwrap_or(0);
                let size = obj_get_u64(scope, res_obj, "size");
                parsed.push((binding, ParsedRes::Buffer { id: buf_id, offset, size }));
            } else if let Some(kind) = obj_get_str(scope, res_obj, "_kind") {
                let handle_id = obj_get_u32(scope, res_obj, "_id").unwrap_or(0);
                match kind.as_str() {
                    "sampler" => parsed.push((binding, ParsedRes::Sampler(handle_id))),
                    "textureView" => parsed.push((binding, ParsedRes::TextureView(handle_id))),
                    _ => {}
                }
            }
        }
    }

    let res: Result<u32, String> = {
        let slot = scope.get_slot::<HostSlot>().unwrap();
        let mut state = slot.webgpu.borrow_mut();
        let build = || -> Result<u32, String> {
            let backend = state.ensure_backend()?;
            let layout = state
                .bind_group_layouts
                .get(&layout_id)
                .cloned()
                .ok_or_else(|| "GPUBindGroupLayout not found".to_string())?;

            let mut owned_resources: Vec<(u32, OwnedBindResource)> =
                Vec::with_capacity(parsed.len());
            for (binding, p) in parsed {
                match p {
                    ParsedRes::Buffer { id, offset, size } => {
                        let buf_entry = state
                            .buffers
                            .get(&id)
                            .ok_or_else(|| "GPUBuffer not found in bindGroup".to_string())?;
                        owned_resources.push((
                            binding,
                            OwnedBindResource::Buffer {
                                buffer: buf_entry.buffer.clone(),
                                offset,
                                size: size.and_then(std::num::NonZeroU64::new),
                            },
                        ));
                    }
                    ParsedRes::Sampler(id) => {
                        let s = state
                            .samplers
                            .get(&id)
                            .cloned()
                            .ok_or_else(|| "GPUSampler not found in bindGroup".to_string())?;
                        owned_resources.push((binding, OwnedBindResource::Sampler(s)));
                    }
                    ParsedRes::TextureView(id) => {
                        let tv = state
                            .texture_views
                            .get(&id)
                            .cloned()
                            .ok_or_else(|| "GPUTextureView not found in bindGroup".to_string())?;
                        owned_resources.push((binding, OwnedBindResource::TextureView(tv)));
                    }
                }
            }

            let entries: Vec<wgpu::BindGroupEntry<'_>> = owned_resources
                .iter()
                .map(|(binding, r)| wgpu::BindGroupEntry {
                    binding: *binding,
                    resource: match r {
                        OwnedBindResource::Buffer { buffer, offset, size } => {
                            wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                                buffer,
                                offset: *offset,
                                size: *size,
                            })
                        }
                        OwnedBindResource::Sampler(s) => wgpu::BindingResource::Sampler(s),
                        OwnedBindResource::TextureView(tv) => {
                            wgpu::BindingResource::TextureView(tv)
                        }
                    },
                })
                .collect();

            let bg = backend.device().create_bind_group(&wgpu::BindGroupDescriptor {
                label: label.as_deref(),
                layout: &layout,
                entries: &entries,
            });
            let id = state.alloc_id();
            state.bind_groups.insert(id, bg);
            Ok(id)
        };
        build()
    };

    match res {
        Ok(id) => rv.set_uint32(id),
        Err(e) => throw_error(scope, &e),
    }
}

pub(crate) fn cb_gpu_create_pipeline_layout(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let Ok(desc) = v8::Local::<v8::Object>::try_from(args.get(0)) else {
        throw_error(scope, "createPipelineLayout requires a descriptor object");
        return;
    };
    let label = obj_get_str(scope, desc, "label");
    let mut bgl_ids: Vec<Option<u32>> = Vec::new();
    if let Some(arr) = obj_get_array(scope, desc, "bindGroupLayouts") {
        for i in 0..arr.length() {
            let v = arr.get_index(scope, i);
            bgl_ids.push(v.and_then(|val| extract_handle_id(scope, val)));
        }
    }

    let res: Result<u32, String> = {
        let slot = scope.get_slot::<HostSlot>().unwrap();
        let mut state = slot.webgpu.borrow_mut();
        state.ensure_backend().map(|backend| {
            let owned_bgls: Vec<Option<wgpu::BindGroupLayout>> = bgl_ids
                .into_iter()
                .map(|opt_id| opt_id.and_then(|id| state.bind_group_layouts.get(&id).cloned()))
                .collect();
            let bgl_refs: Vec<Option<&wgpu::BindGroupLayout>> =
                owned_bgls.iter().map(|o| o.as_ref()).collect();
            let pl = backend
                .device()
                .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: label.as_deref(),
                    bind_group_layouts: &bgl_refs,
                    immediate_size: 0,
                });
            let id = state.alloc_id();
            state.pipeline_layouts.insert(id, pl);
            id
        })
    };

    match res {
        Ok(id) => rv.set_uint32(id),
        Err(e) => throw_error(scope, &e),
    }
}

struct OwnedVertexBufferLayout {
    array_stride: u64,
    step_mode: wgpu::VertexStepMode,
    attributes: Vec<wgpu::VertexAttribute>,
}

pub(crate) fn cb_gpu_create_render_pipeline(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let Ok(desc) = v8::Local::<v8::Object>::try_from(args.get(0)) else {
        throw_error(scope, "createRenderPipeline requires a descriptor object");
        return;
    };
    let label = obj_get_str(scope, desc, "label");

    let layout_id = obj_get(scope, desc, "layout").and_then(|v| {
        if v.is_string() { None } else { extract_handle_id(scope, v) }
    });

    let Some(vertex_obj) = obj_get_obj(scope, desc, "vertex") else {
        throw_error(scope, "createRenderPipeline missing vertex state");
        return;
    };
    let Some(v_mod_id) = obj_get_handle(scope, vertex_obj, "module") else {
        throw_error(scope, "createRenderPipeline missing vertex.module");
        return;
    };
    let v_entry = obj_get_str(scope, vertex_obj, "entryPoint");
    let v_constants = parse_pipeline_constants(scope, vertex_obj);

    let mut owned_vb_layouts: Vec<Option<OwnedVertexBufferLayout>> = Vec::new();
    if let Some(buffers_arr) = obj_get_array(scope, vertex_obj, "buffers") {
        for i in 0..buffers_arr.length() {
            let Some(v) = buffers_arr.get_index(scope, i) else {
                owned_vb_layouts.push(None);
                continue;
            };
            if v.is_null() || v.is_undefined() {
                owned_vb_layouts.push(None);
                continue;
            }
            let Ok(b_obj) = v8::Local::<v8::Object>::try_from(v) else {
                owned_vb_layouts.push(None);
                continue;
            };
            let array_stride = obj_get_u64(scope, b_obj, "arrayStride").unwrap_or(0);
            let step_mode = match obj_get_str(scope, b_obj, "stepMode").as_deref() {
                Some("instance") => wgpu::VertexStepMode::Instance,
                _ => wgpu::VertexStepMode::Vertex,
            };
            let mut attributes = Vec::new();
            if let Some(attr_arr) = obj_get_array(scope, b_obj, "attributes") {
                for j in 0..attr_arr.length() {
                    let Some(av) = attr_arr.get_index(scope, j) else { continue };
                    let Ok(a_obj) = v8::Local::<v8::Object>::try_from(av) else { continue };
                    let fmt_str =
                        obj_get_str(scope, a_obj, "format").unwrap_or_else(|| "float32x3".into());
                    let format = match parse_vertex_format(&fmt_str) {
                        Ok(f) => f,
                        Err(e) => {
                            throw_error(scope, &e);
                            return;
                        }
                    };
                    let offset = obj_get_u64(scope, a_obj, "offset").unwrap_or(0);
                    let shader_location = obj_get_u32(scope, a_obj, "shaderLocation").unwrap_or(0);
                    attributes.push(wgpu::VertexAttribute {
                        format,
                        offset,
                        shader_location,
                    });
                }
            }
            owned_vb_layouts.push(Some(OwnedVertexBufferLayout {
                array_stride,
                step_mode,
                attributes,
            }));
        }
    }

    let frag_parsed = if let Some(frag_obj) = obj_get_obj(scope, desc, "fragment") {
        let Some(f_mod_id) = obj_get_handle(scope, frag_obj, "module") else {
            throw_error(scope, "createRenderPipeline missing fragment.module");
            return;
        };
        let f_entry = obj_get_str(scope, frag_obj, "entryPoint");
        let f_constants = parse_pipeline_constants(scope, frag_obj);
        let mut targets: Vec<Option<wgpu::ColorTargetState>> = Vec::new();
        if let Some(t_arr) = obj_get_array(scope, frag_obj, "targets") {
            for i in 0..t_arr.length() {
                let Some(tv) = t_arr.get_index(scope, i) else {
                    targets.push(None);
                    continue;
                };
                if tv.is_null() || tv.is_undefined() {
                    targets.push(None);
                    continue;
                }
                let Ok(t_obj) = v8::Local::<v8::Object>::try_from(tv) else {
                    targets.push(None);
                    continue;
                };
                let fmt_str =
                    obj_get_str(scope, t_obj, "format").unwrap_or_else(|| "bgra8unorm".into());
                let format = match parse_texture_format(&fmt_str) {
                    Ok(f) => f,
                    Err(e) => {
                        throw_error(scope, &e);
                        return;
                    }
                };
                let write_mask = obj_get_u32(scope, t_obj, "writeMask")
                    .map(color_writes_from_bits)
                    .unwrap_or(wgpu::ColorWrites::ALL);
                let blend = obj_get_obj(scope, t_obj, "blend").map(|b_obj| wgpu::BlendState {
                    color: parse_blend_component(scope, b_obj, "color"),
                    alpha: parse_blend_component(scope, b_obj, "alpha"),
                });
                targets.push(Some(wgpu::ColorTargetState {
                    format,
                    blend,
                    write_mask,
                }));
            }
        }
        Some((f_mod_id, f_entry, f_constants, targets))
    } else {
        None
    };

    let primitive = if let Some(p_obj) = obj_get_obj(scope, desc, "primitive") {
        wgpu::PrimitiveState {
            topology: parse_topology(obj_get_str(scope, p_obj, "topology").as_deref()),
            strip_index_format: obj_get_str(scope, p_obj, "stripIndexFormat")
                .map(|s| parse_index_format(&s)),
            front_face: parse_front_face(obj_get_str(scope, p_obj, "frontFace").as_deref()),
            cull_mode: parse_cull_mode(obj_get_str(scope, p_obj, "cullMode").as_deref()),
            unclipped_depth: obj_get_bool(scope, p_obj, "unclippedDepth").unwrap_or(false),
            polygon_mode: wgpu::PolygonMode::Fill,
            conservative: false,
        }
    } else {
        wgpu::PrimitiveState::default()
    };

    let depth_stencil = if let Some(ds_obj) = obj_get_obj(scope, desc, "depthStencil") {
        let fmt_str = obj_get_str(scope, ds_obj, "format").unwrap_or_else(|| "depth24plus".into());
        let format = match parse_texture_format(&fmt_str) {
            Ok(f) => f,
            Err(e) => {
                throw_error(scope, &e);
                return;
            }
        };
        let depth_write_enabled = obj_get_bool(scope, ds_obj, "depthWriteEnabled").unwrap_or(false);
        let depth_compare = obj_get_str(scope, ds_obj, "depthCompare")
            .and_then(|s| parse_compare_fn(&s))
            .unwrap_or(wgpu::CompareFunction::Always);

        let front = parse_stencil_face(scope, ds_obj, "stencilFront");
        let back = parse_stencil_face(scope, ds_obj, "stencilBack");
        let read_mask = obj_get_u32(scope, ds_obj, "stencilReadMask").unwrap_or(0xFFFF_FFFF);
        let write_mask = obj_get_u32(scope, ds_obj, "stencilWriteMask").unwrap_or(0xFFFF_FFFF);

        Some(wgpu::DepthStencilState {
            format,
            depth_write_enabled: Some(depth_write_enabled),
            depth_compare: Some(depth_compare),
            stencil: wgpu::StencilState {
                front,
                back,
                read_mask,
                write_mask,
            },
            bias: wgpu::DepthBiasState {
                constant: obj_get_i32(scope, ds_obj, "depthBias").unwrap_or(0),
                slope_scale: obj_get_f32(scope, ds_obj, "depthBiasSlopeScale").unwrap_or(0.0),
                clamp: obj_get_f32(scope, ds_obj, "depthBiasClamp").unwrap_or(0.0),
            },
        })
    } else {
        None
    };

    let multisample = if let Some(ms_obj) = obj_get_obj(scope, desc, "multisample") {
        wgpu::MultisampleState {
            count: obj_get_u32(scope, ms_obj, "count").unwrap_or(1).max(1),
            mask: obj_get_u64(scope, ms_obj, "mask").unwrap_or(0xFFFF_FFFF),
            alpha_to_coverage_enabled: obj_get_bool(scope, ms_obj, "alphaToCoverageEnabled")
                .unwrap_or(false),
        }
    } else {
        wgpu::MultisampleState::default()
    };

    let res: Result<u32, String> = {
        let slot = scope.get_slot::<HostSlot>().unwrap();
        let mut state = slot.webgpu.borrow_mut();
        let build = || -> Result<u32, String> {
            let backend = state.ensure_backend()?;
            let layout = layout_id.and_then(|id| state.pipeline_layouts.get(&id).cloned());
            let v_mod = state
                .shader_modules
                .get(&v_mod_id)
                .cloned()
                .ok_or_else(|| "vertex GPUShaderModule not found".to_string())?;
            let f_mod = if let Some((f_mod_id, _, _, _)) = &frag_parsed {
                Some(
                    state
                        .shader_modules
                        .get(f_mod_id)
                        .cloned()
                        .ok_or_else(|| "fragment GPUShaderModule not found".to_string())?,
                )
            } else {
                None
            };

            let vb_layouts: Vec<Option<wgpu::VertexBufferLayout<'_>>> = owned_vb_layouts
                .iter()
                .map(|o| {
                    o.as_ref().map(|l| wgpu::VertexBufferLayout {
                        array_stride: l.array_stride,
                        step_mode: l.step_mode,
                        attributes: &l.attributes,
                    })
                })
                .collect();

            let v_const_refs: Vec<(&str, f64)> =
                v_constants.iter().map(|(k, v)| (k.as_str(), *v)).collect();
            let f_const_refs: Vec<(&str, f64)> = frag_parsed
                .as_ref()
                .map(|(_, _, c, _)| c.iter().map(|(k, v)| (k.as_str(), *v)).collect())
                .unwrap_or_default();

            let fragment = match (&frag_parsed, &f_mod) {
                (Some((_, f_entry, _, targets)), Some(fm)) => Some(wgpu::FragmentState {
                    module: fm,
                    entry_point: f_entry.as_deref(),
                    targets,
                    compilation_options: wgpu::PipelineCompilationOptions {
                        constants: &f_const_refs,
                        ..Default::default()
                    },
                }),
                _ => None,
            };

            let pipeline =
                backend
                    .device()
                    .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                        label: label.as_deref(),
                        layout: layout.as_ref(),
                        vertex: wgpu::VertexState {
                            module: &v_mod,
                            entry_point: v_entry.as_deref(),
                            buffers: &vb_layouts,
                            compilation_options: wgpu::PipelineCompilationOptions {
                                constants: &v_const_refs,
                                ..Default::default()
                            },
                        },
                        fragment,
                        primitive,
                        depth_stencil,
                        multisample,
                        multiview_mask: None,
                        cache: None,
                    });

            let id = state.alloc_id();
            state.render_pipelines.insert(id, pipeline);
            Ok(id)
        };
        build()
    };

    match res {
        Ok(id) => rv.set_uint32(id),
        Err(e) => throw_error(scope, &e),
    }
}

pub(crate) fn cb_gpu_render_pipeline_get_bind_group_layout(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let pipe_id = args.get(0).uint32_value(scope).unwrap_or(0);
    let index = args.get(1).uint32_value(scope).unwrap_or(0);
    let res: Result<u32, String> = {
        let slot = scope.get_slot::<HostSlot>().unwrap();
        let mut state = slot.webgpu.borrow_mut();
        match state.render_pipelines.get(&pipe_id) {
            None => Err("GPURenderPipeline not found".into()),
            Some(pipe) => {
                let bgl = pipe.get_bind_group_layout(index);
                let id = state.alloc_id();
                state.bind_group_layouts.insert(id, bgl);
                Ok(id)
            }
        }
    };
    match res {
        Ok(id) => rv.set_uint32(id),
        Err(e) => throw_error(scope, &e),
    }
}

pub(crate) fn cb_gpu_create_compute_pipeline(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let Ok(desc) = v8::Local::<v8::Object>::try_from(args.get(0)) else {
        throw_error(scope, "createComputePipeline requires a descriptor object");
        return;
    };
    let label = obj_get_str(scope, desc, "label");
    let layout_id = obj_get(scope, desc, "layout").and_then(|v| {
        if v.is_string() { None } else { extract_handle_id(scope, v) }
    });
    let Some(comp_obj) = obj_get_obj(scope, desc, "compute") else {
        throw_error(scope, "createComputePipeline missing compute stage");
        return;
    };
    let Some(mod_id) = obj_get_handle(scope, comp_obj, "module") else {
        throw_error(scope, "createComputePipeline missing compute.module");
        return;
    };
    let entry_point = obj_get_str(scope, comp_obj, "entryPoint");
    let constants = parse_pipeline_constants(scope, comp_obj);

    let res: Result<u32, String> = {
        let slot = scope.get_slot::<HostSlot>().unwrap();
        let mut state = slot.webgpu.borrow_mut();
        let mut build = || -> Result<u32, String> {
            let backend = state.ensure_backend()?;
            let layout = layout_id.and_then(|id| state.pipeline_layouts.get(&id).cloned());
            let module = state
                .shader_modules
                .get(&mod_id)
                .cloned()
                .ok_or_else(|| "compute GPUShaderModule not found".to_string())?;
            let const_refs: Vec<(&str, f64)> =
                constants.iter().map(|(k, v)| (k.as_str(), *v)).collect();

            let pipeline =
                backend
                    .device()
                    .create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                        label: label.as_deref(),
                        layout: layout.as_ref(),
                        module: &module,
                        entry_point: entry_point.as_deref(),
                        compilation_options: wgpu::PipelineCompilationOptions {
                            constants: &const_refs,
                            ..Default::default()
                        },
                        cache: None,
                    });
            let id = state.alloc_id();
            state.compute_pipelines.insert(id, pipeline);
            Ok(id)
        };
        build()
    };

    match res {
        Ok(id) => rv.set_uint32(id),
        Err(e) => throw_error(scope, &e),
    }
}

pub(crate) fn cb_gpu_compute_pipeline_get_bind_group_layout(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let pipe_id = args.get(0).uint32_value(scope).unwrap_or(0);
    let index = args.get(1).uint32_value(scope).unwrap_or(0);
    let res: Result<u32, String> = {
        let slot = scope.get_slot::<HostSlot>().unwrap();
        let mut state = slot.webgpu.borrow_mut();
        match state.compute_pipelines.get(&pipe_id) {
            None => Err("GPUComputePipeline not found".into()),
            Some(pipe) => {
                let bgl = pipe.get_bind_group_layout(index);
                let id = state.alloc_id();
                state.bind_group_layouts.insert(id, bgl);
                Ok(id)
            }
        }
    };
    match res {
        Ok(id) => rv.set_uint32(id),
        Err(e) => throw_error(scope, &e),
    }
}

// ============================================================================
// V8 Callbacks — QuerySet & RenderBundleEncoder
// ============================================================================

pub(crate) fn cb_gpu_create_query_set(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let Ok(desc) = v8::Local::<v8::Object>::try_from(args.get(0)) else {
        throw_error(scope, "createQuerySet requires a descriptor object");
        return;
    };
    let label = obj_get_str(scope, desc, "label");
    let ty = match obj_get_str(scope, desc, "type").as_deref() {
        Some("timestamp") => wgpu::QueryType::Timestamp,
        _ => wgpu::QueryType::Occlusion,
    };
    let count = obj_get_u32(scope, desc, "count").unwrap_or(1).max(1);

    let res: Result<u32, String> = {
        let slot = scope.get_slot::<HostSlot>().unwrap();
        let mut state = slot.webgpu.borrow_mut();
        state.ensure_backend().map(|backend| {
            let qs = backend.device().create_query_set(&wgpu::QuerySetDescriptor {
                label: label.as_deref(),
                ty,
                count,
            });
            let id = state.alloc_id();
            state.query_sets.insert(id, qs);
            id
        })
    };

    match res {
        Ok(id) => rv.set_uint32(id),
        Err(e) => throw_error(scope, &e),
    }
}

pub(crate) fn cb_gpu_query_set_destroy(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let id = args.get(0).uint32_value(scope).unwrap_or(0);
    let slot = scope.get_slot::<HostSlot>().unwrap();
    slot.webgpu.borrow_mut().query_sets.remove(&id);
}

pub(crate) fn cb_gpu_create_render_bundle_encoder(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let Ok(desc) = v8::Local::<v8::Object>::try_from(args.get(0)) else {
        throw_error(scope, "createRenderBundleEncoder requires a descriptor object");
        return;
    };
    let label = obj_get_str(scope, desc, "label");
    let mut color_formats = Vec::new();
    if let Some(arr) = obj_get_array(scope, desc, "colorFormats") {
        for i in 0..arr.length() {
            let v = arr.get_index(scope, i);
            let fmt = v.and_then(|val| {
                if val.is_null() || val.is_undefined() {
                    None
                } else {
                    parse_texture_format(&val.to_rust_string_lossy(scope)).ok()
                }
            });
            color_formats.push(fmt);
        }
    }
    let depth_stencil = obj_get_str(scope, desc, "depthStencilFormat")
        .and_then(|s| parse_texture_format(&s).ok())
        .map(|format| wgpu::RenderBundleDepthStencil {
            format,
            depth_read_only: obj_get_bool(scope, desc, "depthReadOnly").unwrap_or(false),
            stencil_read_only: obj_get_bool(scope, desc, "stencilReadOnly").unwrap_or(false),
        });
    let sample_count = obj_get_u32(scope, desc, "sampleCount").unwrap_or(1).max(1);

    let slot = scope.get_slot::<HostSlot>().unwrap();
    let mut state = slot.webgpu.borrow_mut();
    let id = state.alloc_id();
    state.render_bundle_encoders.insert(
        id,
        RecordedRenderBundleEncoder {
            label,
            color_formats,
            depth_stencil,
            sample_count,
            multiview: None,
            commands: Vec::new(),
        },
    );
    rv.set_uint32(id);
}

pub(crate) fn cb_gpu_render_bundle_encoder_cmd(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let enc_id = args.get(0).uint32_value(scope).unwrap_or(0);
    let Some(parsed) = parse_render_cmd_args(scope, &args) else {
        return;
    };
    let slot = scope.get_slot::<HostSlot>().unwrap();
    let mut state = slot.webgpu.borrow_mut();
    let Some(cmd) = state.resolve_render_cmd(parsed) else {
        return;
    };
    if let Some(enc) = state.render_bundle_encoders.get_mut(&enc_id) {
        enc.commands.push(cmd);
    }
}

pub(crate) fn cb_gpu_render_bundle_encoder_finish(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let enc_id = args.get(0).uint32_value(scope).unwrap_or(0);
    let finish_label = v8::Local::<v8::Object>::try_from(args.get(1))
        .ok()
        .and_then(|o| obj_get_str(scope, o, "label"));

    let res: Result<u32, String> = {
        let slot = scope.get_slot::<HostSlot>().unwrap();
        let mut state = slot.webgpu.borrow_mut();
        let mut build = || -> Result<u32, String> {
            let backend = state.ensure_backend()?;
            let rec = state
                .render_bundle_encoders
                .remove(&enc_id)
                .ok_or_else(|| "GPURenderBundleEncoder not found".to_string())?;

            let mut enc = backend
                .device()
                .create_render_bundle_encoder(&wgpu::RenderBundleEncoderDescriptor {
                    label: rec.label.as_deref(),
                    color_formats: &rec.color_formats,
                    depth_stencil: rec.depth_stencil,
                    sample_count: rec.sample_count,
                    multiview: rec.multiview,
                });

            for cmd in &rec.commands {
                match cmd {
                    RenderPassCmd::SetPipeline(p) => enc.set_pipeline(p),
                    RenderPassCmd::SetBindGroup {
                        index,
                        bind_group,
                        dynamic_offsets,
                    } => enc.set_bind_group(*index, bind_group.as_ref(), dynamic_offsets),
                    RenderPassCmd::SetVertexBuffer {
                        slot,
                        buffer,
                        offset,
                        size,
                    } => {
                        if let Some(buf) = buffer {
                            let slice = match size {
                                Some(s) => buf.slice(*offset..(*offset + *s)),
                                None => buf.slice(*offset..),
                            };
                            enc.set_vertex_buffer(*slot, slice);
                        }
                    }
                    RenderPassCmd::SetIndexBuffer {
                        buffer,
                        format,
                        offset,
                        size,
                    } => {
                        let slice = match size {
                            Some(s) => buffer.slice(*offset..(*offset + *s)),
                            None => buffer.slice(*offset..),
                        };
                        enc.set_index_buffer(slice, *format);
                    }
                    RenderPassCmd::Draw {
                        vertex_count,
                        instance_count,
                        first_vertex,
                        first_instance,
                    } => enc.draw(
                        *first_vertex..(*first_vertex + *vertex_count),
                        *first_instance..(*first_instance + *instance_count),
                    ),
                    RenderPassCmd::DrawIndexed {
                        index_count,
                        instance_count,
                        first_index,
                        base_vertex,
                        first_instance,
                    } => enc.draw_indexed(
                        *first_index..(*first_index + *index_count),
                        *base_vertex,
                        *first_instance..(*first_instance + *instance_count),
                    ),
                    RenderPassCmd::DrawIndirect { buffer, offset } => {
                        enc.draw_indirect(buffer, *offset);
                    }
                    RenderPassCmd::DrawIndexedIndirect { buffer, offset } => {
                        enc.draw_indexed_indirect(buffer, *offset);
                    }
                    _ => {}
                }
            }

            let bundle = enc.finish(&wgpu::RenderBundleDescriptor {
                label: finish_label.as_deref(),
            });
            let id = state.alloc_id();
            state.render_bundles.insert(id, bundle);
            Ok(id)
        };
        build()
    };

    match res {
        Ok(id) => rv.set_uint32(id),
        Err(e) => throw_error(scope, &e),
    }
}

// ============================================================================
// V8 Callbacks — CommandEncoder, RenderPassEncoder, ComputePassEncoder
// ============================================================================

pub(crate) fn cb_gpu_create_command_encoder(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let label = v8::Local::<v8::Object>::try_from(args.get(0))
        .ok()
        .and_then(|o| obj_get_str(scope, o, "label"));

    let slot = scope.get_slot::<HostSlot>().unwrap();
    let mut state = slot.webgpu.borrow_mut();
    let id = state.alloc_id();
    state.command_encoders.insert(
        id,
        RecordedCommandEncoder {
            label,
            commands: Vec::new(),
        },
    );
    rv.set_uint32(id);
}

pub(crate) fn cb_gpu_command_encoder_begin_render_pass(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let enc_id = args.get(0).uint32_value(scope).unwrap_or(0);
    let Ok(desc) = v8::Local::<v8::Object>::try_from(args.get(1)) else {
        throw_error(scope, "beginRenderPass requires a descriptor object");
        return;
    };
    let label = obj_get_str(scope, desc, "label");

    struct ParsedColorAtt {
        view_id: u32,
        depth_slice: Option<u32>,
        resolve_id: Option<u32>,
        load_op: wgpu::LoadOp<wgpu::Color>,
        store_op: wgpu::StoreOp,
    }
    let mut parsed_colors: Vec<Option<ParsedColorAtt>> = Vec::new();
    if let Some(arr) = obj_get_array(scope, desc, "colorAttachments") {
        for i in 0..arr.length() {
            let Some(v) = arr.get_index(scope, i) else {
                parsed_colors.push(None);
                continue;
            };
            if v.is_null() || v.is_undefined() {
                parsed_colors.push(None);
                continue;
            }
            let Ok(att) = v8::Local::<v8::Object>::try_from(v) else {
                parsed_colors.push(None);
                continue;
            };
            let Some(view_id) = obj_get_handle(scope, att, "view") else {
                parsed_colors.push(None);
                continue;
            };
            let depth_slice = obj_get_u32(scope, att, "depthSlice");
            let resolve_id = obj_get_handle(scope, att, "resolveTarget");
            let load_op = match obj_get_str(scope, att, "loadOp").as_deref() {
                Some("load") => wgpu::LoadOp::Load,
                _ => {
                    let cv = obj_get(scope, att, "clearValue");
                    let c = parse_color(scope, cv);
                    wgpu::LoadOp::Clear(c)
                }
            };
            let store_op = match obj_get_str(scope, att, "storeOp").as_deref() {
                Some("discard") => wgpu::StoreOp::Discard,
                _ => wgpu::StoreOp::Store,
            };
            parsed_colors.push(Some(ParsedColorAtt {
                view_id,
                depth_slice,
                resolve_id,
                load_op,
                store_op,
            }));
        }
    }

    let parsed_ds = if let Some(ds) = obj_get_obj(scope, desc, "depthStencilAttachment") {
        obj_get_handle(scope, ds, "view").map(|view_id| {
            let depth_read_only = obj_get_bool(scope, ds, "depthReadOnly").unwrap_or(false);
            let depth_ops = if !depth_read_only
                && (obj_get(scope, ds, "depthLoadOp").is_some()
                    || obj_get(scope, ds, "depthStoreOp").is_some())
            {
                let load = match obj_get_str(scope, ds, "depthLoadOp").as_deref() {
                    Some("load") => wgpu::LoadOp::Load,
                    _ => wgpu::LoadOp::Clear(obj_get_f32(scope, ds, "depthClearValue").unwrap_or(1.0)),
                };
                let store = match obj_get_str(scope, ds, "depthStoreOp").as_deref() {
                    Some("discard") => wgpu::StoreOp::Discard,
                    _ => wgpu::StoreOp::Store,
                };
                Some(wgpu::Operations { load, store })
            } else {
                None
            };

            let stencil_read_only = obj_get_bool(scope, ds, "stencilReadOnly").unwrap_or(false);
            let stencil_ops = if !stencil_read_only
                && (obj_get(scope, ds, "stencilLoadOp").is_some()
                    || obj_get(scope, ds, "stencilStoreOp").is_some())
            {
                let load = match obj_get_str(scope, ds, "stencilLoadOp").as_deref() {
                    Some("load") => wgpu::LoadOp::Load,
                    _ => {
                        wgpu::LoadOp::Clear(obj_get_u32(scope, ds, "stencilClearValue").unwrap_or(0))
                    }
                };
                let store = match obj_get_str(scope, ds, "stencilStoreOp").as_deref() {
                    Some("discard") => wgpu::StoreOp::Discard,
                    _ => wgpu::StoreOp::Store,
                };
                Some(wgpu::Operations { load, store })
            } else {
                None
            };

            (view_id, depth_ops, stencil_ops)
        })
    } else {
        None
    };

    let occlusion_qs_id = obj_get_handle(scope, desc, "occlusionQuerySet");

    let res: Result<u32, String> = {
        let slot = scope.get_slot::<HostSlot>().unwrap();
        let mut state = slot.webgpu.borrow_mut();
        let build = || -> Result<u32, String> {
            let mut color_attachments = Vec::with_capacity(parsed_colors.len());
            for opt in parsed_colors {
                match opt {
                    None => color_attachments.push(None),
                    Some(p) => {
                        let view = state
                            .texture_views
                            .get(&p.view_id)
                            .cloned()
                            .ok_or_else(|| "colorAttachment view not found".to_string())?;
                        let resolve_target = p
                            .resolve_id
                            .and_then(|rid| state.texture_views.get(&rid).cloned());
                        color_attachments.push(Some(RecordedColorAttachment {
                            view,
                            depth_slice: p.depth_slice,
                            resolve_target,
                            load_op: p.load_op,
                            store_op: p.store_op,
                        }));
                    }
                }
            }

            let depth_stencil_attachment =
                if let Some((view_id, depth_ops, stencil_ops)) = parsed_ds {
                    let view = state
                        .texture_views
                        .get(&view_id)
                        .cloned()
                        .ok_or_else(|| "depthStencilAttachment view not found".to_string())?;
                    Some(RecordedDepthStencilAttachment {
                        view,
                        depth_ops,
                        stencil_ops,
                    })
                } else {
                    None
                };

            let occlusion_query_set =
                occlusion_qs_id.and_then(|id| state.query_sets.get(&id).cloned());

            let pass_id = state.alloc_id();
            let enc = state
                .command_encoders
                .get_mut(&enc_id)
                .ok_or_else(|| "GPUCommandEncoder not found".to_string())?;
            let cmd_idx = enc.commands.len();
            enc.commands.push(EncodedCommand::RenderPass(RecordedRenderPass {
                label,
                color_attachments,
                depth_stencil_attachment,
                occlusion_query_set,
                commands: Vec::new(),
            }));
            state.active_render_passes.insert(pass_id, (enc_id, cmd_idx));
            Ok(pass_id)
        };
        build()
    };

    match res {
        Ok(id) => rv.set_uint32(id),
        Err(e) => throw_error(scope, &e),
    }
}

pub(crate) fn cb_gpu_render_pass_cmd(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let pass_id = args.get(0).uint32_value(scope).unwrap_or(0);
    let op = args.get(1).to_rust_string_lossy(scope);
    if op == "end" {
        let slot = scope.get_slot::<HostSlot>().unwrap();
        slot.webgpu.borrow_mut().active_render_passes.remove(&pass_id);
        return;
    }

    let Some(parsed) = parse_render_cmd_args(scope, &args) else {
        return;
    };
    let slot = scope.get_slot::<HostSlot>().unwrap();
    let mut state = slot.webgpu.borrow_mut();
    let Some(&(enc_id, cmd_idx)) = state.active_render_passes.get(&pass_id) else {
        return;
    };
    let Some(cmd) = state.resolve_render_cmd(parsed) else {
        return;
    };
    if let Some(enc) = state.command_encoders.get_mut(&enc_id)
        && let Some(EncodedCommand::RenderPass(pass)) = enc.commands.get_mut(cmd_idx)
    {
        pass.commands.push(cmd);
    }
}

pub(crate) fn cb_gpu_command_encoder_begin_compute_pass(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let enc_id = args.get(0).uint32_value(scope).unwrap_or(0);
    let label = v8::Local::<v8::Object>::try_from(args.get(1))
        .ok()
        .and_then(|o| obj_get_str(scope, o, "label"));

    let res: Result<u32, String> = {
        let slot = scope.get_slot::<HostSlot>().unwrap();
        let mut state = slot.webgpu.borrow_mut();
        let pass_id = state.alloc_id();
        match state.command_encoders.get_mut(&enc_id) {
            None => Err("GPUCommandEncoder not found".into()),
            Some(enc) => {
                let cmd_idx = enc.commands.len();
                enc.commands.push(EncodedCommand::ComputePass(RecordedComputePass {
                    label,
                    commands: Vec::new(),
                }));
                state.active_compute_passes.insert(pass_id, (enc_id, cmd_idx));
                Ok(pass_id)
            }
        }
    };

    match res {
        Ok(id) => rv.set_uint32(id),
        Err(e) => throw_error(scope, &e),
    }
}

pub(crate) fn cb_gpu_compute_pass_cmd(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let pass_id = args.get(0).uint32_value(scope).unwrap_or(0);
    let op = args.get(1).to_rust_string_lossy(scope);
    if op == "end" {
        let slot = scope.get_slot::<HostSlot>().unwrap();
        slot.webgpu.borrow_mut().active_compute_passes.remove(&pass_id);
        return;
    }

    let parsed = match op.as_str() {
        "setPipeline" => extract_handle_id(scope, args.get(2)).map(ParsedComputeCmd::SetPipeline),
        "setBindGroup" => {
            let index = args.get(2).uint32_value(scope).unwrap_or(0);
            let bind_group_id = extract_handle_id(scope, args.get(3));
            let dynamic_offsets =
                parse_dynamic_offsets(scope, args.get(4), args.get(5), args.get(6));
            Some(ParsedComputeCmd::SetBindGroup {
                index,
                bind_group_id,
                dynamic_offsets,
            })
        }
        "dispatchWorkgroups" => Some(ParsedComputeCmd::DispatchWorkgroups {
            x: args.get(2).uint32_value(scope).unwrap_or(1),
            y: if args.get(3).is_undefined() {
                1
            } else {
                args.get(3).uint32_value(scope).unwrap_or(1)
            },
            z: if args.get(4).is_undefined() {
                1
            } else {
                args.get(4).uint32_value(scope).unwrap_or(1)
            },
        }),
        "dispatchWorkgroupsIndirect" => {
            extract_handle_id(scope, args.get(2)).map(|buffer_id| {
                let offset = args.get(3).number_value(scope).map(|n| n.max(0.0) as u64).unwrap_or(0);
                ParsedComputeCmd::DispatchWorkgroupsIndirect { buffer_id, offset }
            })
        }
        _ => None,
    };
    let Some(parsed) = parsed else { return };

    let slot = scope.get_slot::<HostSlot>().unwrap();
    let mut state = slot.webgpu.borrow_mut();
    let Some(&(enc_id, cmd_idx)) = state.active_compute_passes.get(&pass_id) else {
        return;
    };

    let cmd = match parsed {
        ParsedComputeCmd::SetPipeline(id) => {
            let Some(pipe) = state.compute_pipelines.get(&id).cloned() else { return };
            ComputePassCmd::SetPipeline(pipe)
        }
        ParsedComputeCmd::SetBindGroup {
            index,
            bind_group_id,
            dynamic_offsets,
        } => ComputePassCmd::SetBindGroup {
            index,
            bind_group: bind_group_id.and_then(|id| state.bind_groups.get(&id).cloned()),
            dynamic_offsets,
        },
        ParsedComputeCmd::DispatchWorkgroups { x, y, z } => {
            ComputePassCmd::DispatchWorkgroups { x, y, z }
        }
        ParsedComputeCmd::DispatchWorkgroupsIndirect { buffer_id, offset } => {
            let Some(buffer) = state.buffers.get(&buffer_id).map(|b| b.buffer.clone()) else {
                return;
            };
            ComputePassCmd::DispatchWorkgroupsIndirect { buffer, offset }
        }
    };

    if let Some(enc) = state.command_encoders.get_mut(&enc_id)
        && let Some(EncodedCommand::ComputePass(pass)) = enc.commands.get_mut(cmd_idx)
    {
        pass.commands.push(cmd);
    }
}

pub(crate) fn cb_gpu_command_encoder_copy_buffer_to_buffer(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let enc_id = args.get(0).uint32_value(scope).unwrap_or(0);
    let Some(src_id) = extract_handle_id(scope, args.get(1)) else { return };
    let src_offset = args.get(2).number_value(scope).map(|n| n.max(0.0) as u64).unwrap_or(0);
    let Some(dst_id) = extract_handle_id(scope, args.get(3)) else { return };
    let dst_offset = args.get(4).number_value(scope).map(|n| n.max(0.0) as u64).unwrap_or(0);
    let size = args.get(5).number_value(scope).map(|n| n.max(0.0) as u64).unwrap_or(0);

    let slot = scope.get_slot::<HostSlot>().unwrap();
    let mut state = slot.webgpu.borrow_mut();
    let (Some(src), Some(dst)) = (
        state.buffers.get(&src_id).map(|b| b.buffer.clone()),
        state.buffers.get(&dst_id).map(|b| b.buffer.clone()),
    ) else {
        return;
    };
    if let Some(enc) = state.command_encoders.get_mut(&enc_id) {
        enc.commands.push(EncodedCommand::CopyBufferToBuffer {
            src,
            src_offset,
            dst,
            dst_offset,
            size,
        });
    }
}

pub(crate) fn cb_gpu_command_encoder_copy_buffer_to_texture(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let enc_id = args.get(0).uint32_value(scope).unwrap_or(0);
    let Some(p_src) = parse_texel_copy_buffer_args(scope, args.get(1)) else { return };
    let Some(p_dst) = parse_texel_copy_texture_args(scope, args.get(2)) else { return };
    let size = parse_extent3d(scope, args.get(3));

    let slot = scope.get_slot::<HostSlot>().unwrap();
    let mut state = slot.webgpu.borrow_mut();
    let Some(src) = state.resolve_texel_buffer(p_src) else { return };
    let Some(dst) = state.resolve_texel_texture(p_dst) else { return };
    if let Some(enc) = state.command_encoders.get_mut(&enc_id) {
        enc.commands.push(EncodedCommand::CopyBufferToTexture { src, dst, size });
    }
}

pub(crate) fn cb_gpu_command_encoder_copy_texture_to_buffer(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let enc_id = args.get(0).uint32_value(scope).unwrap_or(0);
    let Some(p_src) = parse_texel_copy_texture_args(scope, args.get(1)) else { return };
    let Some(p_dst) = parse_texel_copy_buffer_args(scope, args.get(2)) else { return };
    let size = parse_extent3d(scope, args.get(3));

    let slot = scope.get_slot::<HostSlot>().unwrap();
    let mut state = slot.webgpu.borrow_mut();
    let Some(src) = state.resolve_texel_texture(p_src) else { return };
    let Some(dst) = state.resolve_texel_buffer(p_dst) else { return };
    if let Some(enc) = state.command_encoders.get_mut(&enc_id) {
        enc.commands.push(EncodedCommand::CopyTextureToBuffer { src, dst, size });
    }
}

pub(crate) fn cb_gpu_command_encoder_copy_texture_to_texture(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let enc_id = args.get(0).uint32_value(scope).unwrap_or(0);
    let Some(p_src) = parse_texel_copy_texture_args(scope, args.get(1)) else { return };
    let Some(p_dst) = parse_texel_copy_texture_args(scope, args.get(2)) else { return };
    let size = parse_extent3d(scope, args.get(3));

    let slot = scope.get_slot::<HostSlot>().unwrap();
    let mut state = slot.webgpu.borrow_mut();
    let Some(src) = state.resolve_texel_texture(p_src) else { return };
    let Some(dst) = state.resolve_texel_texture(p_dst) else { return };
    if let Some(enc) = state.command_encoders.get_mut(&enc_id) {
        enc.commands.push(EncodedCommand::CopyTextureToTexture { src, dst, size });
    }
}

pub(crate) fn cb_gpu_command_encoder_clear_buffer(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let enc_id = args.get(0).uint32_value(scope).unwrap_or(0);
    let Some(buf_id) = extract_handle_id(scope, args.get(1)) else { return };
    let offset = args.get(2).number_value(scope).map(|n| n.max(0.0) as u64).unwrap_or(0);
    let size = if args.get(3).is_undefined() || args.get(3).is_null() {
        None
    } else {
        args.get(3).number_value(scope).map(|n| n.max(0.0) as u64)
    };
    let slot = scope.get_slot::<HostSlot>().unwrap();
    let mut state = slot.webgpu.borrow_mut();
    let Some(buffer) = state.buffers.get(&buf_id).map(|b| b.buffer.clone()) else { return };
    if let Some(enc) = state.command_encoders.get_mut(&enc_id) {
        enc.commands.push(EncodedCommand::ClearBuffer {
            buffer,
            offset,
            size,
        });
    }
}

pub(crate) fn cb_gpu_command_encoder_resolve_query_set(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let enc_id = args.get(0).uint32_value(scope).unwrap_or(0);
    let Some(qs_id) = extract_handle_id(scope, args.get(1)) else { return };
    let first_query = args.get(2).uint32_value(scope).unwrap_or(0);
    let query_count = args.get(3).uint32_value(scope).unwrap_or(0);
    let Some(dst_id) = extract_handle_id(scope, args.get(4)) else { return };
    let destination_offset = args.get(5).number_value(scope).map(|n| n.max(0.0) as u64).unwrap_or(0);

    let slot = scope.get_slot::<HostSlot>().unwrap();
    let mut state = slot.webgpu.borrow_mut();
    let (Some(query_set), Some(destination)) = (
        state.query_sets.get(&qs_id).cloned(),
        state.buffers.get(&dst_id).map(|b| b.buffer.clone()),
    ) else {
        return;
    };
    if let Some(enc) = state.command_encoders.get_mut(&enc_id) {
        enc.commands.push(EncodedCommand::ResolveQuerySet {
            query_set,
            first_query,
            query_count,
            destination,
            destination_offset,
        });
    }
}

pub(crate) fn cb_gpu_command_encoder_finish(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let enc_id = args.get(0).uint32_value(scope).unwrap_or(0);

    let res: Result<u32, String> = {
        let slot = scope.get_slot::<HostSlot>().unwrap();
        let mut state = slot.webgpu.borrow_mut();
        let mut build = || -> Result<u32, String> {
            let backend = state.ensure_backend()?;
            let recorded = state
                .command_encoders
                .remove(&enc_id)
                .ok_or_else(|| "GPUCommandEncoder not found".to_string())?;

            let mut encoder = backend
                .device()
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: recorded.label.as_deref(),
                });

            for cmd in &recorded.commands {
                match cmd {
                    EncodedCommand::RenderPass(rp) => {
                        let color_atts: Vec<Option<wgpu::RenderPassColorAttachment<'_>>> = rp
                            .color_attachments
                            .iter()
                            .map(|opt| {
                                opt.as_ref().map(|a| wgpu::RenderPassColorAttachment {
                                    view: &a.view,
                                    depth_slice: a.depth_slice,
                                    resolve_target: a.resolve_target.as_ref(),
                                    ops: wgpu::Operations {
                                        load: a.load_op,
                                        store: a.store_op,
                                    },
                                })
                            })
                            .collect();

                        let ds_att = rp.depth_stencil_attachment.as_ref().map(|ds| {
                            wgpu::RenderPassDepthStencilAttachment {
                                view: &ds.view,
                                depth_ops: ds.depth_ops,
                                stencil_ops: ds.stencil_ops,
                            }
                        });

                        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                            label: rp.label.as_deref(),
                            color_attachments: &color_atts,
                            depth_stencil_attachment: ds_att,
                            timestamp_writes: None,
                            occlusion_query_set: rp.occlusion_query_set.as_ref(),
                            multiview_mask: None,
                        });

                        for pcmd in &rp.commands {
                            match pcmd {
                                RenderPassCmd::SetPipeline(p) => pass.set_pipeline(p),
                                RenderPassCmd::SetBindGroup {
                                    index,
                                    bind_group,
                                    dynamic_offsets,
                                } => pass.set_bind_group(
                                    *index,
                                    bind_group.as_ref(),
                                    dynamic_offsets,
                                ),
                                RenderPassCmd::SetVertexBuffer {
                                    slot,
                                    buffer,
                                    offset,
                                    size,
                                } => {
                                    if let Some(buf) = buffer {
                                        let slice = match size {
                                            Some(s) => buf.slice(*offset..(*offset + *s)),
                                            None => buf.slice(*offset..),
                                        };
                                        pass.set_vertex_buffer(*slot, slice);
                                    }
                                }
                                RenderPassCmd::SetIndexBuffer {
                                    buffer,
                                    format,
                                    offset,
                                    size,
                                } => {
                                    let slice = match size {
                                        Some(s) => buffer.slice(*offset..(*offset + *s)),
                                        None => buffer.slice(*offset..),
                                    };
                                    pass.set_index_buffer(slice, *format);
                                }
                                RenderPassCmd::SetViewport {
                                    x,
                                    y,
                                    w,
                                    h,
                                    min_depth,
                                    max_depth,
                                } => {
                                    if *w > 0.0 && *h > 0.0 {
                                        pass.set_viewport(*x, *y, *w, *h, *min_depth, *max_depth);
                                    }
                                }
                                RenderPassCmd::SetScissorRect { x, y, w, h } => {
                                    pass.set_scissor_rect(*x, *y, *w, *h);
                                }
                                RenderPassCmd::SetBlendConstant(c) => pass.set_blend_constant(*c),
                                RenderPassCmd::SetStencilReference(r) => {
                                    pass.set_stencil_reference(*r);
                                }
                                RenderPassCmd::Draw {
                                    vertex_count,
                                    instance_count,
                                    first_vertex,
                                    first_instance,
                                } => pass.draw(
                                    *first_vertex..(*first_vertex + *vertex_count),
                                    *first_instance..(*first_instance + *instance_count),
                                ),
                                RenderPassCmd::DrawIndexed {
                                    index_count,
                                    instance_count,
                                    first_index,
                                    base_vertex,
                                    first_instance,
                                } => pass.draw_indexed(
                                    *first_index..(*first_index + *index_count),
                                    *base_vertex,
                                    *first_instance..(*first_instance + *instance_count),
                                ),
                                RenderPassCmd::DrawIndirect { buffer, offset } => {
                                    pass.draw_indirect(buffer, *offset);
                                }
                                RenderPassCmd::DrawIndexedIndirect { buffer, offset } => {
                                    pass.draw_indexed_indirect(buffer, *offset);
                                }
                                RenderPassCmd::ExecuteBundles(bundles) => {
                                    pass.execute_bundles(bundles.iter());
                                }
                                RenderPassCmd::BeginOcclusionQuery(idx) => {
                                    pass.begin_occlusion_query(*idx);
                                }
                                RenderPassCmd::EndOcclusionQuery => {
                                    pass.end_occlusion_query();
                                }
                            }
                        }
                    }
                    EncodedCommand::ComputePass(cp) => {
                        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                            label: cp.label.as_deref(),
                            timestamp_writes: None,
                        });
                        for ccmd in &cp.commands {
                            match ccmd {
                                ComputePassCmd::SetPipeline(p) => pass.set_pipeline(p),
                                ComputePassCmd::SetBindGroup {
                                    index,
                                    bind_group,
                                    dynamic_offsets,
                                } => pass.set_bind_group(
                                    *index,
                                    bind_group.as_ref(),
                                    dynamic_offsets,
                                ),
                                ComputePassCmd::DispatchWorkgroups { x, y, z } => {
                                    pass.dispatch_workgroups(*x, *y, *z);
                                }
                                ComputePassCmd::DispatchWorkgroupsIndirect { buffer, offset } => {
                                    pass.dispatch_workgroups_indirect(buffer, *offset);
                                }
                            }
                        }
                    }
                    EncodedCommand::CopyBufferToBuffer {
                        src,
                        src_offset,
                        dst,
                        dst_offset,
                        size,
                    } => {
                        encoder.copy_buffer_to_buffer(src, *src_offset, dst, *dst_offset, *size);
                    }
                    EncodedCommand::CopyBufferToTexture { src, dst, size } => {
                        encoder.copy_buffer_to_texture(
                            wgpu::TexelCopyBufferInfo {
                                buffer: &src.buffer,
                                layout: wgpu::TexelCopyBufferLayout {
                                    offset: src.offset,
                                    bytes_per_row: src.bytes_per_row,
                                    rows_per_image: src.rows_per_image,
                                },
                            },
                            wgpu::TexelCopyTextureInfo {
                                texture: &dst.texture,
                                mip_level: dst.mip_level,
                                origin: dst.origin,
                                aspect: dst.aspect,
                            },
                            *size,
                        );
                    }
                    EncodedCommand::CopyTextureToBuffer { src, dst, size } => {
                        encoder.copy_texture_to_buffer(
                            wgpu::TexelCopyTextureInfo {
                                texture: &src.texture,
                                mip_level: src.mip_level,
                                origin: src.origin,
                                aspect: src.aspect,
                            },
                            wgpu::TexelCopyBufferInfo {
                                buffer: &dst.buffer,
                                layout: wgpu::TexelCopyBufferLayout {
                                    offset: dst.offset,
                                    bytes_per_row: dst.bytes_per_row,
                                    rows_per_image: dst.rows_per_image,
                                },
                            },
                            *size,
                        );
                    }
                    EncodedCommand::CopyTextureToTexture { src, dst, size } => {
                        encoder.copy_texture_to_texture(
                            wgpu::TexelCopyTextureInfo {
                                texture: &src.texture,
                                mip_level: src.mip_level,
                                origin: src.origin,
                                aspect: src.aspect,
                            },
                            wgpu::TexelCopyTextureInfo {
                                texture: &dst.texture,
                                mip_level: dst.mip_level,
                                origin: dst.origin,
                                aspect: dst.aspect,
                            },
                            *size,
                        );
                    }
                    EncodedCommand::ClearBuffer {
                        buffer,
                        offset,
                        size,
                    } => {
                        encoder.clear_buffer(buffer, *offset, *size);
                    }
                    EncodedCommand::ResolveQuerySet {
                        query_set,
                        first_query,
                        query_count,
                        destination,
                        destination_offset,
                    } => {
                        encoder.resolve_query_set(
                            query_set,
                            *first_query..(*first_query + *query_count),
                            destination,
                            *destination_offset,
                        );
                    }
                }
            }

            let cmd_buf = encoder.finish();
            let cb_id = state.alloc_id();
            state.command_buffers.insert(cb_id, cmd_buf);
            Ok(cb_id)
        };
        build()
    };

    match res {
        Ok(id) => rv.set_uint32(id),
        Err(e) => throw_error(scope, &e),
    }
}

// ============================================================================
// V8 Callbacks — GPUQueue
// ============================================================================

pub(crate) fn cb_gpu_queue_write_buffer(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let Some(buf_id) = extract_handle_id(scope, args.get(0)) else {
        throw_error(scope, "writeBuffer missing GPUBuffer");
        return;
    };
    let buffer_offset = args.get(1).number_value(scope).map(|n| n.max(0.0) as u64).unwrap_or(0);
    let data_offset = if args.get(3).is_undefined() || args.get(3).is_null() {
        None
    } else {
        args.get(3).number_value(scope).map(|n| n.max(0.0) as u64)
    };
    let size = if args.get(4).is_undefined() || args.get(4).is_null() {
        None
    } else {
        args.get(4).number_value(scope).map(|n| n.max(0.0) as u64)
    };

    let mut bytes = match extract_buffer_bytes(scope, args.get(2), data_offset, size, true) {
        Ok(b) => b,
        Err(e) => {
            throw_error(scope, &e);
            return;
        }
    };
    if bytes.is_empty() {
        return;
    }
    let rem = bytes.len() % 4;
    if rem != 0 {
        bytes.resize(bytes.len() + (4 - rem), 0);
    }

    let res: Result<(), String> = {
        let slot = scope.get_slot::<HostSlot>().unwrap();
        let mut state = slot.webgpu.borrow_mut();
        match state.ensure_backend() {
            Err(e) => Err(e),
            Ok(backend) => match state.buffers.get(&buf_id) {
                None => Err("GPUBuffer not found in writeBuffer".into()),
                Some(entry) => {
                    backend.queue().write_buffer(&entry.buffer, buffer_offset, &bytes);
                    Ok(())
                }
            },
        }
    };

    if let Err(e) = res {
        throw_error(scope, &e);
    }
}

pub(crate) fn cb_gpu_queue_write_texture(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let Some(p_dest) = parse_texel_copy_texture_args(scope, args.get(0)) else {
        throw_error(scope, "writeTexture invalid destination");
        return;
    };
    let bytes = match extract_buffer_bytes(scope, args.get(1), None, None, false) {
        Ok(b) => b,
        Err(e) => {
            throw_error(scope, &e);
            return;
        }
    };
    let layout = if let Ok(l_obj) = v8::Local::<v8::Object>::try_from(args.get(2)) {
        wgpu::TexelCopyBufferLayout {
            offset: obj_get_u64(scope, l_obj, "offset").unwrap_or(0),
            bytes_per_row: obj_get_u32(scope, l_obj, "bytesPerRow"),
            rows_per_image: obj_get_u32(scope, l_obj, "rowsPerImage"),
        }
    } else {
        wgpu::TexelCopyBufferLayout::default()
    };
    let size = parse_extent3d(scope, args.get(3));

    let res: Result<(), String> = {
        let slot = scope.get_slot::<HostSlot>().unwrap();
        let mut state = slot.webgpu.borrow_mut();
        match state.ensure_backend() {
            Err(e) => Err(e),
            Ok(backend) => match state.resolve_texel_texture(p_dest) {
                None => Err("writeTexture destination texture not found".into()),
                Some(dest) => {
                    backend.queue().write_texture(
                        wgpu::TexelCopyTextureInfo {
                            texture: &dest.texture,
                            mip_level: dest.mip_level,
                            origin: dest.origin,
                            aspect: dest.aspect,
                        },
                        &bytes,
                        layout,
                        size,
                    );
                    Ok(())
                }
            },
        }
    };

    if let Err(e) = res {
        throw_error(scope, &e);
    }
}

/// Extracts a `(copy_w x copy_h)` sub-rectangle from a premultiplied RGBA8 `tiny_skia::Pixmap`,
/// applying `origin`, `flip_y`, `premultiplied_alpha`, and optional R/B swizzle for BGRA textures.
fn extract_premul_pixmap_for_webgpu(
    pm: &tiny_skia::Pixmap,
    origin_x: u32,
    origin_y: u32,
    copy_w: u32,
    copy_h: u32,
    flip_y: bool,
    premultiplied_alpha: bool,
    swap_rb: bool,
) -> Vec<u8> {
    let pw = pm.width() as i64;
    let ph = pm.height() as i64;
    let src = pm.data();
    let mut out = vec![0u8; (copy_w as usize) * (copy_h as usize) * 4];
    for row in 0..copy_h {
        let sy = origin_y as i64
            + if flip_y {
                (copy_h - 1 - row) as i64
            } else {
                row as i64
            };
        if sy < 0 || sy >= ph {
            continue;
        }
        let row_dst_base = (row as usize) * (copy_w as usize) * 4;
        let row_src_base = (sy as usize) * (pw as usize) * 4;
        for col in 0..copy_w {
            let sx = origin_x as i64 + col as i64;
            if sx < 0 || sx >= pw {
                continue;
            }
            let s_idx = row_src_base + (sx as usize) * 4;
            let d_idx = row_dst_base + (col as usize) * 4;
            let pr = src[s_idx];
            let pg = src[s_idx + 1];
            let pb = src[s_idx + 2];
            let a = src[s_idx + 3];
            let (r, g, b) = if premultiplied_alpha || a == 0 || a == 255 {
                (pr, pg, pb)
            } else {
                let a32 = a as u32;
                let half = a32 / 2;
                (
                    (((pr as u32) * 255 + half) / a32).min(255) as u8,
                    (((pg as u32) * 255 + half) / a32).min(255) as u8,
                    (((pb as u32) * 255 + half) / a32).min(255) as u8,
                )
            };
            if swap_rb {
                out[d_idx] = b;
                out[d_idx + 1] = g;
                out[d_idx + 2] = r;
                out[d_idx + 3] = a;
            } else {
                out[d_idx] = r;
                out[d_idx + 1] = g;
                out[d_idx + 2] = b;
                out[d_idx + 3] = a;
            }
        }
    }
    out
}

/// Extracts a `(copy_w x copy_h)` sub-rectangle from a straight RGBA8 buffer (`ImageData`),
/// applying `origin`, `flip_y`, `premultiplied_alpha`, and optional R/B swizzle for BGRA textures.
fn extract_straight_rgba_for_webgpu(
    raw: &[u8],
    src_w: u32,
    src_h: u32,
    origin_x: u32,
    origin_y: u32,
    copy_w: u32,
    copy_h: u32,
    flip_y: bool,
    premultiplied_alpha: bool,
    swap_rb: bool,
) -> Vec<u8> {
    let mut out = vec![0u8; (copy_w as usize) * (copy_h as usize) * 4];
    let sw = src_w as i64;
    let sh = src_h as i64;
    for row in 0..copy_h {
        let sy = origin_y as i64
            + if flip_y {
                (copy_h - 1 - row) as i64
            } else {
                row as i64
            };
        if sy < 0 || sy >= sh {
            continue;
        }
        let row_dst_base = (row as usize) * (copy_w as usize) * 4;
        let row_src_base = (sy as usize) * (src_w as usize) * 4;
        for col in 0..copy_w {
            let sx = origin_x as i64 + col as i64;
            if sx < 0 || sx >= sw {
                continue;
            }
            let s_idx = row_src_base + (sx as usize) * 4;
            if s_idx + 4 > raw.len() {
                continue;
            }
            let d_idx = row_dst_base + (col as usize) * 4;
            let sr = raw[s_idx];
            let sg = raw[s_idx + 1];
            let sb = raw[s_idx + 2];
            let a = raw[s_idx + 3];
            let (r, g, b) = if premultiplied_alpha && a < 255 {
                let a32 = a as u32;
                (
                    (((sr as u32) * a32 + 127) / 255) as u8,
                    (((sg as u32) * a32 + 127) / 255) as u8,
                    (((sb as u32) * a32 + 127) / 255) as u8,
                )
            } else {
                (sr, sg, sb)
            };
            if swap_rb {
                out[d_idx] = b;
                out[d_idx + 1] = g;
                out[d_idx + 2] = r;
                out[d_idx + 3] = a;
            } else {
                out[d_idx] = r;
                out[d_idx + 1] = g;
                out[d_idx + 2] = b;
                out[d_idx + 3] = a;
            }
        }
    }
    out
}

/// Native zero-JS-copy implementation of `GPUQueue.prototype.copyExternalImageToTexture`
/// supporting `HTMLCanvasElement` (kind=0), `HTMLImageElement` src string (kind=1),
/// encoded image bytes e.g. `blob:` URL (kind=2), and straight RGBA8 `ImageData` (kind=3).
pub(crate) fn cb_gpu_queue_copy_external_image_to_texture(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let kind = args.get(0).uint32_value(scope).unwrap_or(u32::MAX);
    let src_val = args.get(1);
    let src_w = args.get(2).uint32_value(scope).unwrap_or(0);
    let src_h = args.get(3).uint32_value(scope).unwrap_or(0);
    let origin_x = args.get(4).uint32_value(scope).unwrap_or(0);
    let origin_y = args.get(5).uint32_value(scope).unwrap_or(0);
    let flip_y = args.get(6).boolean_value(scope);
    let premultiplied_alpha = args.get(7).boolean_value(scope);
    let Some(p_dest) = parse_texel_copy_texture_args(scope, args.get(8)) else {
        throw_error(scope, "copyExternalImageToTexture invalid destination");
        return;
    };
    let copy_w = args.get(9).uint32_value(scope).unwrap_or(0);
    let copy_h = args.get(10).uint32_value(scope).unwrap_or(0);
    if copy_w == 0 || copy_h == 0 {
        return;
    }

    // Resolve destination texture format first (dropping webgpu borrow before reading canvas2d).
    let dest_resolved = {
        let slot = scope.get_slot::<HostSlot>().unwrap();
        let state = slot.webgpu.borrow();
        state.resolve_texel_texture(p_dest)
    };
    let Some(dest) = dest_resolved else {
        throw_error(
            scope,
            "copyExternalImageToTexture destination texture not found",
        );
        return;
    };
    let swap_rb = matches!(
        dest.texture.format(),
        wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Bgra8UnormSrgb
    );

    let pixels_opt: Option<Vec<u8>> = match kind {
        0 => {
            // HTMLCanvasElement: read Canvas2D surface pixmap directly in Rust.
            let node_id = src_val.uint32_value(scope).unwrap_or(0) as usize;
            let pm = {
                let slot = scope.get_slot::<HostSlot>().unwrap();
                let mut c2d = slot.canvas2d.borrow_mut();
                slot.with_dom(|dom| c2d.canvas_pixmap_copy(dom, node_id))
            };
            pm.map(|p| {
                extract_premul_pixmap_for_webgpu(
                    &p,
                    origin_x,
                    origin_y,
                    copy_w,
                    copy_h,
                    flip_y,
                    premultiplied_alpha,
                    swap_rb,
                )
            })
        }
        1 => {
            // HTMLImageElement: decode data URI / local file via Canvas2D image cache.
            let src_str = src_val.to_rust_string_lossy(scope);
            let pm = {
                let slot = scope.get_slot::<HostSlot>().unwrap();
                let mut c2d = slot.canvas2d.borrow_mut();
                c2d.image_src_pixmap_copy(&src_str)
            };
            pm.map(|p| {
                extract_premul_pixmap_for_webgpu(
                    &p,
                    origin_x,
                    origin_y,
                    copy_w,
                    copy_h,
                    flip_y,
                    premultiplied_alpha,
                    swap_rb,
                )
            })
        }
        2 => {
            // Encoded image bytes (e.g. from blob: URL)
            let raw_encoded = match extract_buffer_bytes(scope, src_val, None, None, false) {
                Ok(b) => b,
                Err(_) => return,
            };
            crate::canvas2d::decode_bytes_to_pixmap(&raw_encoded).map(|p| {
                extract_premul_pixmap_for_webgpu(
                    &p,
                    origin_x,
                    origin_y,
                    copy_w,
                    copy_h,
                    flip_y,
                    premultiplied_alpha,
                    swap_rb,
                )
            })
        }
        3 => {
            // ImageData / raw straight RGBA8 buffer
            let raw = match extract_buffer_bytes(scope, src_val, None, None, false) {
                Ok(b) => b,
                Err(e) => {
                    throw_error(scope, &e);
                    return;
                }
            };
            let w_src = if src_w > 0 { src_w } else { copy_w };
            let h_src = if src_h > 0 { src_h } else { copy_h };
            Some(extract_straight_rgba_for_webgpu(
                &raw,
                w_src,
                h_src,
                origin_x,
                origin_y,
                copy_w,
                copy_h,
                flip_y,
                premultiplied_alpha,
                swap_rb,
            ))
        }
        _ => None,
    };

    let Some(pixels) = pixels_opt else {
        return;
    };

    let res: Result<(), String> = {
        let slot = scope.get_slot::<HostSlot>().unwrap();
        let mut state = slot.webgpu.borrow_mut();
        state.ensure_backend().map(|backend| {
            backend.queue().write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &dest.texture,
                    mip_level: dest.mip_level,
                    origin: dest.origin,
                    aspect: dest.aspect,
                },
                &pixels,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(copy_w * 4),
                    rows_per_image: Some(copy_h),
                },
                wgpu::Extent3d {
                    width: copy_w,
                    height: copy_h,
                    depth_or_array_layers: 1,
                },
            );
        })
    };

    if let Err(e) = res {
        throw_error(scope, &e);
    }
}

pub(crate) fn cb_gpu_queue_submit(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let mut ids = Vec::new();
    if let Ok(arr) = v8::Local::<v8::Array>::try_from(args.get(0)) {
        for i in 0..arr.length() {
            if let Some(v) = arr.get_index(scope, i)
                && let Some(id) = extract_handle_id(scope, v)
            {
                ids.push(id);
            }
        }
    }

    let res: Result<bool, String> = {
        let slot = scope.get_slot::<HostSlot>().unwrap();
        let mut state = slot.webgpu.borrow_mut();
        state.ensure_backend().map(|backend| {
            let mut bufs = Vec::with_capacity(ids.len());
            for id in ids {
                if let Some(cb) = state.command_buffers.remove(&id) {
                    bufs.push(cb);
                }
            }
            backend.queue().submit(bufs);
            !state.canvas_contexts.is_empty()
        })
    };

    match res {
        Err(e) => throw_error(scope, &e),
        Ok(has_canvases) => {
            if has_canvases {
                let slot = scope.get_slot::<HostSlot>().unwrap();
                if !slot.dom.get().is_null() {
                    slot.with_dom(|dom| {
                        dom.generation = dom.generation.wrapping_add(1);
                    });
                }
            }
        }
    }
}

pub(crate) fn cb_gpu_queue_on_submitted_work_done(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let backend = {
        let slot = scope.get_slot::<HostSlot>().unwrap();
        slot.webgpu.borrow().backend()
    };
    if let Some(b) = backend {
        let _ = b.device().poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: None,
        });
    }
}

// ============================================================================
// V8 Callbacks — GPUCanvasContext (Zero-Copy External Texture Bridge)
// ============================================================================

#[inline]
fn webgpu_canvas_external_handle(canvas_node_id: NodeId) -> u64 {
    0x5747_5055_0000_0000u64 | (canvas_node_id as u64 & 0xFFFF_FFFF)
}

fn ensure_canvas_texture(
    state: &mut WebGpuState,
    canvas_id: u32,
    req_w: u32,
    req_h: u32,
) -> Result<(u32, u64, u32, u32, wgpu::TextureFormat, u32), String> {
    let backend = state.ensure_backend()?;
    let w = req_w.max(1);
    let h = req_h.max(1);

    let (needs_realloc, format, usage, old_tex_id, external_handle_id) = {
        let ctx = state
            .canvas_contexts
            .get(&canvas_id)
            .ok_or_else(|| "GPUCanvasContext is not configured".to_string())?;
        let realloc = ctx.texture_id.is_none() || ctx.width != w || ctx.height != h;
        (realloc, ctx.format, ctx.usage, ctx.texture_id, ctx.external_handle_id)
    };

    if needs_realloc {
        if let Some(old_id) = old_tex_id
            && let Some(old_tex) = state.textures.remove(&old_id)
        {
            old_tex.texture.destroy();
        }

        // Always include RENDER_ATTACHMENT | TEXTURE_BINDING | COPY_SRC | COPY_DST so both
        // WebGPU render passes and `keel-render`'s `texture.wgsl` sampler can use it zero-copy!
        let required_bits = 0x01 | 0x02 | 0x04 | 0x10;
        let effective_usage_bits = usage | required_bits;

        let texture = backend.device().create_texture(&wgpu::TextureDescriptor {
            label: Some("keel-webgpu-canvas"),
            size: wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: texture_usages_from_bits(effective_usage_bits),
            view_formats: &[],
        });

        let compositor_view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        backend.register_external_texture(external_handle_id, compositor_view);

        let tex_id = state.alloc_id();
        state.textures.insert(
            tex_id,
            TextureEntry {
                texture,
                width: w,
                height: h,
                depth_or_array_layers: 1,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: effective_usage_bits,
            },
        );

        if let Some(ctx) = state.canvas_contexts.get_mut(&canvas_id) {
            ctx.texture_id = Some(tex_id);
            ctx.width = w;
            ctx.height = h;
        }

        Ok((tex_id, external_handle_id, w, h, format, effective_usage_bits))
    } else {
        let ctx = state.canvas_contexts.get(&canvas_id).unwrap();
        let tex_id = ctx.texture_id.unwrap();
        let eff_usage = state
            .textures
            .get(&tex_id)
            .map(|t| t.usage)
            .unwrap_or(ctx.usage | 0x17);
        Ok((tex_id, external_handle_id, w, h, format, eff_usage))
    }
}

pub(crate) fn cb_gpu_canvas_configure(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let canvas_id = args.get(0).uint32_value(scope).unwrap_or(0);
    let width = args.get(1).uint32_value(scope).unwrap_or(300).max(1);
    let height = args.get(2).uint32_value(scope).unwrap_or(150).max(1);
    let config_obj = v8::Local::<v8::Object>::try_from(args.get(3)).ok();

    let fmt_str = config_obj
        .and_then(|c| obj_get_str(scope, c, "format"))
        .unwrap_or_else(|| "bgra8unorm".into());
    let format = match parse_texture_format(&fmt_str) {
        Ok(f) => f,
        Err(e) => {
            throw_error(scope, &e);
            return;
        }
    };
    let usage = config_obj
        .and_then(|c| obj_get_u32(scope, c, "usage"))
        .unwrap_or(0x10);

    let node_id = canvas_id as NodeId;
    let external_handle_id = webgpu_canvas_external_handle(node_id);

    let res = {
        let slot = scope.get_slot::<HostSlot>().unwrap();
        let mut state = slot.webgpu.borrow_mut();
        if let Some(old) = state.canvas_contexts.remove(&canvas_id)
            && let Some(old_tex_id) = old.texture_id
            && let Some(old_tex) = state.textures.remove(&old_tex_id)
        {
            old_tex.texture.destroy();
        }
        state.canvas_contexts.insert(
            canvas_id,
            CanvasContextEntry {
                canvas_node_id: node_id,
                external_handle_id,
                format,
                usage,
                texture_id: None,
                width: 0,
                height: 0,
            },
        );
        ensure_canvas_texture(&mut state, canvas_id, width, height)
    };

    match res {
        Ok((_, handle_id, _, _, _, _)) => {
            let slot = scope.get_slot::<HostSlot>().unwrap();
            if !slot.dom.get().is_null() {
                slot.with_dom(|dom| {
                    dom.surfaces.set_external_texture(node_id, handle_id);
                    dom.generation = dom.generation.wrapping_add(1);
                });
            }
        }
        Err(e) => throw_error(scope, &e),
    }
}

pub(crate) fn cb_gpu_canvas_unconfigure(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let canvas_id = args.get(0).uint32_value(scope).unwrap_or(0);
    let removed = {
        let slot = scope.get_slot::<HostSlot>().unwrap();
        let mut state = slot.webgpu.borrow_mut();
        if let Some(ctx) = state.canvas_contexts.remove(&canvas_id) {
            if let Some(tex_id) = ctx.texture_id
                && let Some(tex) = state.textures.remove(&tex_id)
            {
                tex.texture.destroy();
            }
            if let Some(b) = state.backend() {
                b.unregister_external_texture(ctx.external_handle_id);
            }
            Some(ctx.canvas_node_id)
        } else {
            None
        }
    };

    if let Some(node_id) = removed {
        let slot = scope.get_slot::<HostSlot>().unwrap();
        if !slot.dom.get().is_null() {
            slot.with_dom(|dom| {
                dom.surfaces.remove_external_texture(node_id);
                dom.generation = dom.generation.wrapping_add(1);
            });
        }
    }
}

pub(crate) fn cb_gpu_canvas_get_current_texture(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let canvas_id = args.get(0).uint32_value(scope).unwrap_or(0);
    let width = args.get(1).uint32_value(scope).unwrap_or(300).max(1);
    let height = args.get(2).uint32_value(scope).unwrap_or(150).max(1);

    let res = {
        let slot = scope.get_slot::<HostSlot>().unwrap();
        let mut state = slot.webgpu.borrow_mut();
        ensure_canvas_texture(&mut state, canvas_id, width, height)
    };

    let (tex_id, handle_id, w, h, format, usage) = match res {
        Ok(t) => t,
        Err(e) => {
            throw_error(scope, &e);
            return;
        }
    };

    let slot = scope.get_slot::<HostSlot>().unwrap();
    if !slot.dom.get().is_null() {
        slot.with_dom(|dom| {
            dom.surfaces.set_external_texture(canvas_id as NodeId, handle_id);
            dom.generation = dom.generation.wrapping_add(1);
        });
    }

    let out = v8::Object::new(scope);
    set_prop_num(scope, out, "textureId", tex_id as f64);
    set_prop_num(scope, out, "width", w as f64);
    set_prop_num(scope, out, "height", h as f64);
    set_prop_str(scope, out, "format", format_to_str(format));
    set_prop_num(scope, out, "usage", usage as f64);
    rv.set(out.into());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{JsRuntime, V8Runtime};
    use keel_dom::Dom;

    const TRIANGLE_JS: &str = r#"
      globalThis.__wgpuResult = null;
      (async () => {
        const requiredGlobals = [
          'GPUBufferUsage', 'GPUTextureUsage', 'GPUShaderStage', 'GPUMapMode', 'GPUColorWrite',
          'GPUAdapter', 'GPUDevice', 'GPUQueue', 'GPUBuffer', 'GPUTexture', 'GPUTextureView',
          'GPUSampler', 'GPUShaderModule', 'GPUBindGroupLayout', 'GPUBindGroup',
          'GPUPipelineLayout', 'GPURenderPipeline', 'GPUComputePipeline',
          'GPUCommandEncoder', 'GPURenderPassEncoder', 'GPUComputePassEncoder',
          'GPUCommandBuffer', 'GPUCanvasContext'
        ];
        const missing = requiredGlobals.filter((k) => typeof globalThis[k] === 'undefined');
        if (missing.length > 0) {
          throw new Error('Missing WebGPU globals: ' + missing.join(','));
        }
        if (!navigator.gpu || navigator.gpu.getPreferredCanvasFormat() !== 'bgra8unorm') {
          throw new Error('Unexpected preferred format: ' + navigator.gpu?.getPreferredCanvasFormat());
        }

        const adapter = await navigator.gpu.requestAdapter();
        if (!adapter || !adapter.features.has('core-features-and-limits')) {
          throw new Error('Adapter missing core-features-and-limits');
        }
        const device = await adapter.requestDevice();
        if (!device || !device.queue || !device.limits.maxTextureDimension2D) {
          throw new Error('Invalid GPUDevice');
        }

        const canvas = document.createElement('canvas');
        canvas.width = 64;
        canvas.height = 64;
        document.body.appendChild(canvas);
        globalThis.__canvasId = canvas._id;

        const ctx = canvas.getContext('webgpu');
        if (!(ctx instanceof GPUCanvasContext)) {
          throw new Error('canvas.getContext("webgpu") did not return GPUCanvasContext');
        }
        const format = navigator.gpu.getPreferredCanvasFormat();
        ctx.configure({
          device,
          format,
          usage: GPUTextureUsage.RENDER_ATTACHMENT | GPUTextureUsage.COPY_SRC,
          alphaMode: 'opaque',
        });

        const shader = device.createShaderModule({
          code: `
            @vertex
            fn vs_main(@builtin(vertex_index) vid: u32) -> @builtin(position) vec4<f32> {
              var pos = array<vec2<f32>, 3>(
                vec2<f32>(0.0, 0.8),
                vec2<f32>(-0.8, -0.8),
                vec2<f32>(0.8, -0.8),
              );
              return vec4<f32>(pos[vid], 0.0, 1.0);
            }
            @fragment
            fn fs_main() -> @location(0) vec4<f32> {
              return vec4<f32>(1.0, 0.25, 0.0, 1.0);
            }
          `,
        });

        const pipeline = device.createRenderPipeline({
          layout: 'auto',
          vertex: { module: shader, entryPoint: 'vs_main' },
          fragment: { module: shader, entryPoint: 'fs_main', targets: [{ format }] },
          primitive: { topology: 'triangle-list' },
        });

        const tex = ctx.getCurrentTexture();
        const encoder = device.createCommandEncoder();
        const pass = encoder.beginRenderPass({
          colorAttachments: [{
            view: tex.createView(),
            clearValue: { r: 0.0, g: 0.0, b: 0.5, a: 1.0 },
            loadOp: 'clear',
            storeOp: 'store',
          }],
        });
        pass.setPipeline(pipeline);
        pass.draw(3);
        pass.end();

        const bytesPerRow = 256;
        const readback = device.createBuffer({
          size: bytesPerRow * 64,
          usage: GPUBufferUsage.COPY_DST | GPUBufferUsage.MAP_READ,
        });
        encoder.copyTextureToBuffer(
          { texture: tex },
          { buffer: readback, bytesPerRow, rowsPerImage: 64 },
          { width: 64, height: 64, depthOrArrayLayers: 1 },
        );
        device.queue.submit([encoder.finish()]);
        await device.queue.onSubmittedWorkDone();

        await readback.mapAsync(GPUMapMode.READ);
        const pixels = new Uint8Array(readback.getMappedRange());
        // Corner (1, 1) -> clear dark blue in BGRA8: B~128, G~0, R~0, A=255
        const cornerOff = 1 * bytesPerRow + 1 * 4;
        const corner = [pixels[cornerOff], pixels[cornerOff + 1], pixels[cornerOff + 2], pixels[cornerOff + 3]];
        // Center (32, 32) -> triangle orange-red in BGRA8: B~0, G~64, R~255, A=255
        const centerOff = 32 * bytesPerRow + 32 * 4;
        const center = [pixels[centerOff], pixels[centerOff + 1], pixels[centerOff + 2], pixels[centerOff + 3]];
        readback.unmap();
        readback.destroy();

        globalThis.__wgpuResult = JSON.stringify({ ok: true, corner, center, canvasId: canvas._id });
      })().catch((e) => {
        globalThis.__wgpuResult = JSON.stringify({ ok: false, error: String(e && e.stack || e) });
      });
    "#;

    #[test]
    fn webgpu_wgsl_triangle_fresh_boot_renders_expected_pixels_and_registers_external_texture() {
        let mut dom = Dom::new();
        let mut rt = V8Runtime::new(&mut dom, 400.0, 300.0, 1.0).expect("V8Runtime::new");
        rt.eval(&mut dom, TRIANGLE_JS, "test-webgpu-triangle.js")
            .expect("eval triangle");
        rt.tick(&mut dom).expect("tick");

        let json_str = rt
            .eval_string(&mut dom, "String(globalThis.__wgpuResult)", "read-res.js")
            .expect("read result");
        let parsed: serde_json::Value =
            serde_json::from_str(&json_str).expect("valid JSON result");
        assert_eq!(parsed["ok"], true, "WebGPU triangle failed: {json_str}");

        let corner = parsed["corner"].as_array().unwrap();
        let center = parsed["center"].as_array().unwrap();
        // Corner is BGRA8 dark blue: B~128, G=0, R=0, A=255
        assert!(corner[0].as_u64().unwrap() >= 120, "corner B: {corner:?}");
        assert!(corner[1].as_u64().unwrap() <= 5, "corner G: {corner:?}");
        assert!(corner[2].as_u64().unwrap() <= 5, "corner R: {corner:?}");
        assert_eq!(corner[3].as_u64().unwrap(), 255, "corner A: {corner:?}");

        // Center is BGRA8 orange-red: B=0, G~64, R=255, A=255
        assert!(center[0].as_u64().unwrap() <= 5, "center B: {center:?}");
        let center_g = center[1].as_u64().unwrap();
        assert!((55..=75).contains(&center_g), "center G: {center:?}");
        assert!(center[2].as_u64().unwrap() >= 245, "center R: {center:?}");
        assert_eq!(center[3].as_u64().unwrap(), 255, "center A: {center:?}");

        // Verify zero-copy external texture registration in DOM + WebGpuBackend
        let canvas_id = parsed["canvasId"].as_u64().unwrap() as NodeId;
        let handle = dom
            .surfaces
            .get_external_texture(canvas_id)
            .expect("canvas external texture handle registered in Dom::surfaces");
        let backend = rt.webgpu_backend().expect("WebGpuBackend initialized");
        let (_, views) = backend.external_textures_snapshot();
        assert!(
            views.iter().any(|(h, _)| *h == handle),
            "WebGpuBackend external_textures must contain handle {handle}"
        );
    }

    #[test]
    fn webgpu_wgsl_triangle_and_compute_work_from_v8_snapshot_boot() {
        let snap = V8Runtime::create_snapshot("").expect("create base V8 snapshot");
        let mut dom = Dom::new();
        let mut rt = V8Runtime::from_snapshot_owned(snap, &mut dom, 400.0, 300.0, 1.0)
            .expect("V8Runtime::from_snapshot_owned");

        let compute_and_triangle_js = format!(
            r#"
            {TRIANGLE_JS}
            globalThis.__computeResult = null;
            (async () => {{
              const adapter = await navigator.gpu.requestAdapter();
              const device = await adapter.requestDevice();
              const input = device.createBuffer({{
                size: 16,
                usage: GPUBufferUsage.STORAGE | GPUBufferUsage.COPY_SRC,
                mappedAtCreation: true,
              }});
              new Float32Array(input.getMappedRange()).set([2, 4, 6, 8]);
              input.unmap();

              const staging = device.createBuffer({{
                size: 16,
                usage: GPUBufferUsage.COPY_DST | GPUBufferUsage.MAP_READ,
              }});

              const mod = device.createShaderModule({{
                code: `
                  @group(0) @binding(0) var<storage, read_write> data: array<f32>;
                  @compute @workgroup_size(4)
                  fn main(@builtin(global_invocation_id) id: vec3<u32>) {{
                    data[id.x] = data[id.x] * 3.0;
                  }}
                `,
              }});
              const pipe = device.createComputePipeline({{
                layout: 'auto',
                compute: {{ module: mod, entryPoint: 'main' }},
              }});
              const bg = device.createBindGroup({{
                layout: pipe.getBindGroupLayout(0),
                entries: [{{ binding: 0, resource: {{ buffer: input }} }}],
              }});
              const enc = device.createCommandEncoder();
              const cp = enc.beginComputePass();
              cp.setPipeline(pipe);
              cp.setBindGroup(0, bg);
              cp.dispatchWorkgroups(1);
              cp.end();
              enc.copyBufferToBuffer(input, 0, staging, 0, 16);
              device.queue.submit([enc.finish()]);

              await staging.mapAsync(GPUMapMode.READ);
              const out = Array.from(new Float32Array(staging.getMappedRange()));
              staging.unmap();
              globalThis.__computeResult = JSON.stringify({{ ok: true, out }});
            }})().catch((e) => {{
              globalThis.__computeResult = JSON.stringify({{ ok: false, error: String(e) }});
            }});
            "#
        );

        rt.eval(&mut dom, &compute_and_triangle_js, "test-webgpu-snapshot.js")
            .expect("eval snapshot webgpu");
        rt.tick(&mut dom).expect("tick");

        let tri_str = rt
            .eval_string(&mut dom, "String(globalThis.__wgpuResult)", "tri.js")
            .expect("read tri");
        let tri: serde_json::Value = serde_json::from_str(&tri_str).expect("tri json");
        assert_eq!(tri["ok"], true, "snapshot triangle failed: {tri_str}");
        let center = tri["center"].as_array().unwrap();
        assert!(center[2].as_u64().unwrap() >= 245, "snapshot center R: {center:?}");

        let comp_str = rt
            .eval_string(&mut dom, "String(globalThis.__computeResult)", "comp.js")
            .expect("read comp");
        let comp: serde_json::Value = serde_json::from_str(&comp_str).expect("comp json");
        assert_eq!(comp["ok"], true, "snapshot compute failed: {comp_str}");
        assert_eq!(comp["out"], serde_json::json!([6, 12, 18, 24]));
    }

    fn run_copy_external_image_suite(from_snapshot: bool) {
        use base64::Engine as _;
        // Build a real 2x2 PNG data URI:
        // (0,0)=Red [255,0,0,255], (1,0)=Green [0,255,0,255],
        // (0,1)=Blue [0,0,255,255], (1,1)=Yellow [255,255,0,255]
        let mut png_img = image::RgbaImage::new(2, 2);
        png_img.put_pixel(0, 0, image::Rgba([255, 0, 0, 255]));
        png_img.put_pixel(1, 0, image::Rgba([0, 255, 0, 255]));
        png_img.put_pixel(0, 1, image::Rgba([0, 0, 255, 255]));
        png_img.put_pixel(1, 1, image::Rgba([255, 255, 0, 255]));
        let mut png_bytes = Vec::new();
        {
            let mut cursor = std::io::Cursor::new(&mut png_bytes);
            image::DynamicImage::ImageRgba8(png_img)
                .write_to(&mut cursor, image::ImageFormat::Png)
                .expect("encode 2x2 png");
        }
        let data_uri = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&png_bytes)
        );

        let mut dom = Dom::new();
        let mut rt = if from_snapshot {
            let snap = V8Runtime::create_snapshot("").expect("create base snapshot");
            V8Runtime::from_snapshot_owned(snap, &mut dom, 400.0, 300.0, 1.0)
                .expect("from_snapshot_owned")
        } else {
            V8Runtime::new(&mut dom, 400.0, 300.0, 1.0).expect("V8Runtime::new")
        };

        let script = format!(
            r#"
            globalThis.__copyExtResult = null;
            (async () => {{
              const adapter = await navigator.gpu.requestAdapter();
              const device = await adapter.requestDevice();

              async function readTex(tex, w, h) {{
                const bpr = Math.ceil((w * 4) / 256) * 256;
                const staging = device.createBuffer({{
                  size: bpr * h,
                  usage: GPUBufferUsage.COPY_DST | GPUBufferUsage.MAP_READ,
                }});
                const enc = device.createCommandEncoder();
                enc.copyTextureToBuffer(
                  {{ texture: tex }},
                  {{ buffer: staging, bytesPerRow: bpr, rowsPerImage: h }},
                  {{ width: w, height: h, depthOrArrayLayers: 1 }},
                );
                device.queue.submit([enc.finish()]);
                await staging.mapAsync(GPUMapMode.READ);
                const mapped = new Uint8Array(staging.getMappedRange());
                const pixels = [];
                for (let y = 0; y < h; y++) {{
                  for (let x = 0; x < w; x++) {{
                    const o = y * bpr + x * 4;
                    pixels.push([mapped[o], mapped[o + 1], mapped[o + 2], mapped[o + 3]]);
                  }}
                }}
                staging.unmap();
                staging.destroy();
                return pixels;
              }}

              // 1. HTMLCanvasElement (4x4 with 4 colored 2x2 quadrants)
              const canvas = document.createElement('canvas');
              canvas.width = 4;
              canvas.height = 4;
              const ctx = canvas.getContext('2d');
              ctx.fillStyle = 'rgb(255, 0, 0)'; ctx.fillRect(0, 0, 2, 2);     // TL red
              ctx.fillStyle = 'rgb(0, 255, 0)'; ctx.fillRect(2, 0, 2, 2);     // TR green
              ctx.fillStyle = 'rgb(0, 0, 255)'; ctx.fillRect(0, 2, 2, 2);     // BL blue
              ctx.fillStyle = 'rgb(255, 255, 0)'; ctx.fillRect(2, 2, 2, 2);   // BR yellow

              const texCanvas = device.createTexture({{
                size: [4, 4, 1],
                format: 'rgba8unorm',
                usage: GPUTextureUsage.COPY_DST | GPUTextureUsage.COPY_SRC | GPUTextureUsage.RENDER_ATTACHMENT,
              }});
              device.queue.copyExternalImageToTexture({{ source: canvas }}, {{ texture: texCanvas }}, [4, 4]);
              const canvasPixels = await readTex(texCanvas, 4, 4);

              // 2. HTMLCanvasElement sub-rect with origin + flipY into BGRA texture
              const texSubFlip = device.createTexture({{
                size: [2, 4, 1],
                format: 'bgra8unorm',
                usage: GPUTextureUsage.COPY_DST | GPUTextureUsage.COPY_SRC | GPUTextureUsage.RENDER_ATTACHMENT,
              }});
              device.queue.copyExternalImageToTexture(
                {{ source: canvas, origin: [2, 0], flipY: true }},
                {{ texture: texSubFlip }},
                {{ width: 2, height: 4 }},
              );
              const subFlipPixels = await readTex(texSubFlip, 2, 4);

              // 3. HTMLImageElement (2x2 PNG data URI, normal + flipY)
              const img = new Image();
              img.src = "{data_uri}";
              const texImg = device.createTexture({{
                size: [2, 2, 1],
                format: 'rgba8unorm',
                usage: GPUTextureUsage.COPY_DST | GPUTextureUsage.COPY_SRC | GPUTextureUsage.RENDER_ATTACHMENT,
              }});
              device.queue.copyExternalImageToTexture({{ source: img }}, {{ texture: texImg }}, [2, 2]);
              const imgPixels = await readTex(texImg, 2, 2);

              const texImgFlip = device.createTexture({{
                size: [2, 2, 1],
                format: 'rgba8unorm',
                usage: GPUTextureUsage.COPY_DST | GPUTextureUsage.COPY_SRC | GPUTextureUsage.RENDER_ATTACHMENT,
              }});
              device.queue.copyExternalImageToTexture({{ source: img, flipY: true }}, {{ texture: texImgFlip }}, [2, 2]);
              const imgFlipPixels = await readTex(texImgFlip, 2, 2);

              // 4. ImageData with premultipliedAlpha + origin + flipY
              const idata = new ImageData(new Uint8ClampedArray([
                200, 100, 0, 128,   10, 20, 30, 255,
                40,  50,  60, 255,  100, 200, 50, 128,
              ]), 2, 2);
              const texId = device.createTexture({{
                size: [1, 2, 1],
                format: 'rgba8unorm',
                usage: GPUTextureUsage.COPY_DST | GPUTextureUsage.COPY_SRC | GPUTextureUsage.RENDER_ATTACHMENT,
              }});
              device.queue.copyExternalImageToTexture(
                {{ source: idata, origin: {{ x: 0, y: 0 }}, flipY: true }},
                {{ texture: texId, premultipliedAlpha: true }},
                [1, 2],
              );
              const idataPixels = await readTex(texId, 1, 2);

              globalThis.__copyExtResult = JSON.stringify({{
                ok: true,
                canvasTL: canvasPixels[0],
                canvasTR: canvasPixels[3],
                canvasBL: canvasPixels[12],
                canvasBR: canvasPixels[15],
                subFlipTop: subFlipPixels[0],
                subFlipBot: subFlipPixels[6],
                imgPixels,
                imgFlipPixels,
                idataPixels,
              }});
            }})().catch((e) => {{
              globalThis.__copyExtResult = JSON.stringify({{ ok: false, error: String(e && e.stack || e) }});
            }});
            "#
        );

        rt.eval(&mut dom, &script, "test-copy-ext.js")
            .expect("eval copyExternalImageToTexture test");
        rt.tick(&mut dom).expect("tick");

        let res_str = rt
            .eval_string(&mut dom, "String(globalThis.__copyExtResult)", "read-copy-ext.js")
            .expect("read copyExtResult");
        let parsed: serde_json::Value =
            serde_json::from_str(&res_str).expect("valid JSON copyExtResult");
        assert_eq!(parsed["ok"], true, "copyExternalImageToTexture failed: {res_str}");

        // 1. Canvas quadrants (RGBA8)
        assert_eq!(parsed["canvasTL"], serde_json::json!([255, 0, 0, 255]));
        assert_eq!(parsed["canvasTR"], serde_json::json!([0, 255, 0, 255]));
        assert_eq!(parsed["canvasBL"], serde_json::json!([0, 0, 255, 255]));
        assert_eq!(parsed["canvasBR"], serde_json::json!([255, 255, 0, 255]));

        // 2. Canvas right half (x=2..4) flipped vertically into BGRA8:
        // top row came from BR yellow (RGBA [255,255,0,255] -> BGRA [0,255,255,255])
        // bottom row came from TR green (RGBA [0,255,0,255] -> BGRA [0,255,0,255])
        assert_eq!(parsed["subFlipTop"], serde_json::json!([0, 255, 255, 255]));
        assert_eq!(parsed["subFlipBot"], serde_json::json!([0, 255, 0, 255]));

        // 3. HTMLImageElement 2x2 PNG (normal and flipY)
        assert_eq!(
            parsed["imgPixels"],
            serde_json::json!([
                [255, 0, 0, 255],
                [0, 255, 0, 255],
                [0, 0, 255, 255],
                [255, 255, 0, 255],
            ])
        );
        assert_eq!(
            parsed["imgFlipPixels"],
            serde_json::json!([
                [0, 0, 255, 255],
                [255, 255, 0, 255],
                [255, 0, 0, 255],
                [0, 255, 0, 255],
            ])
        );

        // 4. ImageData col 0 flipped + premultiplied:
        // top = (0,1) [40,50,60,255], bottom = (0,0) [200,100,0,128] premul -> [100,50,0,128]
        assert_eq!(
            parsed["idataPixels"],
            serde_json::json!([[40, 50, 60, 255], [100, 50, 0, 128]])
        );
    }

    #[test]
    fn webgpu_copy_external_image_to_texture_works_fresh_and_snapshot() {
        run_copy_external_image_suite(false);
        run_copy_external_image_suite(true);
    }
}
