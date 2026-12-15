#[cfg(not(target_family = "wasm"))]
use crate::adapter_choice::{AdapterChoice, AdapterKind};
#[cfg(not(target_family = "wasm"))]
use crate::backend_groups::BackendGroup;
#[cfg(not(target_family = "wasm"))]
use crate::device_retry::DeviceRetry;
use crate::frame_failures::{FrameCheck, FrameFailures};
use crate::startup_log::time_startup_stage;
#[cfg(not(target_family = "wasm"))]
use crate::startup_log::{StartedRenderer, time_window_renderer};
#[cfg(not(target_family = "wasm"))]
use crate::wgpu_context::ContextError;
use crate::wgpu_custom_surface::as_wgpu_surface;
use crate::{CompositorGpuHint, DeviceErrorState, WgpuAtlas, WgpuContext, WgpuSurfaceFrame};
use anyhow::{Context as _, Result};
use bytemuck::{Pod, Zeroable};
use gpui::{
    AtlasTextureId, Bounds, DevicePixels, GpuFailure, GpuSpecs, PaintedPath, PrimitiveBatch,
    ScaledPixels, Scene, Size, quad_depth, quad_depth_scale,
};
use gpui_util::collections::FxHashMap;
use itertools::Itertools as _;
#[cfg(not(target_family = "wasm"))]
use raw_window_handle::{HasDisplayHandle, HasWindowHandle};
use smallvec::SmallVec;
use std::cell::RefCell;
use std::num::NonZeroU64;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
#[cfg(not(target_family = "wasm"))]
use std::time::Instant;

#[cfg(not(target_family = "wasm"))]
mod offscreen;
mod text;
mod window_gpu;

#[cfg(not(target_family = "wasm"))]
use offscreen::OffscreenTarget;
pub use text::TextContrast;
use text::TextRendering;
use window_gpu::AlphaModes;
use window_gpu::{WindowGpu, surface_extent, surface_size};

const MAX_INSTANCE_BUFFER_SIZE: u64 = 256 * 1024 * 1024;

const INSTANCE_TEXTURE_TEXEL_SIZE: u64 = 16;

/// Shader variant for backends with storage buffer support.
const STORAGE_BUFFER_SHADERS: &str = concat!(
    include_str!("shaders.wgsl"),
    include_str!("shaders_storage.wgsl"),
);

/// Shader variant for adapters without storage buffers (WebGL2 and some OpenGL ES drivers).
const WEBGL_SHADERS: &str = concat!(
    include_str!("shaders.wgsl"),
    include_str!("shaders_webgl.wgsl"),
);

/// Subpixel text rendering requires dual-source blending, so it gets its own variants.
const SUBPIXEL_STORAGE_BUFFER_SHADERS: &str = concat!(
    "enable dual_source_blending;\n",
    include_str!("shaders.wgsl"),
    include_str!("shaders_storage.wgsl"),
    include_str!("shaders_subpixel.wgsl"),
);

const SUBPIXEL_WEBGL_SHADERS: &str = concat!(
    "enable dual_source_blending;\n",
    include_str!("shaders.wgsl"),
    include_str!("shaders_webgl.wgsl"),
    include_str!("shaders_subpixel.wgsl"),
);

fn least_common_multiple(left: u64, right: u64) -> u64 {
    let mut first = left;
    let mut second = right;
    while second != 0 {
        let remainder = first % second;
        first = second;
        second = remainder;
    }
    left / first * right
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct GlobalParams {
    viewport_size: [f32; 2],
    path_paint_base: u32,
    path_curve_base: u32,
    depth_scale: f32,
    quad_count: u32,
    premultiplied_alpha: u32,
    /// Whether the opaque pass draws the opaque rectangles, in place of the
    /// quad pass.
    opaque_pass: u32,
}

const DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth32Float;

struct DepthTexture {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct PodBounds {
    origin: [f32; 2],
    size: [f32; 2],
}

impl From<Bounds<ScaledPixels>> for PodBounds {
    fn from(bounds: Bounds<ScaledPixels>) -> Self {
        Self {
            origin: [bounds.origin.x.0, bounds.origin.y.0],
            size: [bounds.size.width.0, bounds.size.height.0],
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct SurfaceParams {
    bounds: PodBounds,
    content_mask: PodBounds,
}

/// The instances of the native views of the scene. A native view uses the bounds and
/// the content mask of a surface.
fn native_view_instances(scene: &Scene) -> Vec<SurfaceParams> {
    scene
        .native_views
        .iter()
        .map(|native_view| SurfaceParams {
            bounds: native_view.bounds.into(),
            content_mask: native_view.content_mask.bounds.into(),
        })
        .collect()
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct GammaParams {
    gamma_ratios: [f32; 4],
    grayscale_enhanced_contrast: f32,
    subpixel_enhanced_contrast: f32,
    is_bgr: u32,
    _pad: u32,
}

pub struct WgpuSurfaceConfig {
    pub size: Size<DevicePixels>,
    pub transparent: bool,
    /// Preferred presentation mode. When `Some`, the renderer will use this
    /// mode if supported by the surface, falling back to `Fifo`.
    /// When `None`, defaults to `Fifo` (VSync).
    ///
    /// Mobile platforms may prefer `Mailbox` (triple-buffering) to avoid
    /// blocking in `get_current_texture()` during lifecycle transitions.
    pub preferred_present_mode: Option<wgpu::PresentMode>,
}

struct WgpuPipelines {
    quads: wgpu::RenderPipeline,
    opaque_quads: wgpu::RenderPipeline,
    shadows: wgpu::RenderPipeline,
    path_tiles: wgpu::RenderPipeline,
    underlines: wgpu::RenderPipeline,
    mono_sprites: wgpu::RenderPipeline,
    subpixel_sprites: Option<wgpu::RenderPipeline>,
    poly_sprites: wgpu::RenderPipeline,
    native_views: wgpu::RenderPipeline,
    #[allow(dead_code)]
    surfaces: wgpu::RenderPipeline,
    premultiplied_alpha: bool,
}

/// The parts in which the render pipelines of the renderer differ.
#[derive(Clone, Copy)]
struct PipelineDesc<'a> {
    name: &'static str,
    vs_entry: &'static str,
    fs_entry: &'static str,
    data_layout: &'a wgpu::BindGroupLayout,
    texture_layout: Option<&'a wgpu::BindGroupLayout>,
    topology: wgpu::PrimitiveTopology,
    blend: Option<wgpu::BlendState>,
    write_mask: wgpu::ColorWrites,
    depth_write: bool,
    module: &'a wgpu::ShaderModule,
}

/// Runs each spawned closure on its own thread. A backend can compile the shaders of a
/// pipeline on the thread that creates it, e.g. DX12 runs naga and the HLSL compiler there.
#[cfg(not(target_family = "wasm"))]
mod parallel {
    pub(super) use std::thread::{ScopedJoinHandle as Handle, scope};
}

/// Runs each spawned closure at once: the web has no threads that share a device.
#[cfg(target_family = "wasm")]
mod parallel {
    use std::marker::PhantomData;

    pub(super) struct Scope;

    pub(super) struct Handle<'scope, T>(T, PhantomData<&'scope ()>);

    impl Scope {
        pub(super) fn spawn<'scope, T>(&'scope self, run: impl FnOnce() -> T) -> Handle<'scope, T> {
            Handle(run(), PhantomData)
        }
    }

    impl<T> Handle<'_, T> {
        pub(super) fn join(self) -> std::thread::Result<T> {
            Ok(self.0)
        }
    }

    pub(super) fn scope<R>(run: impl FnOnce(&Scope) -> R) -> R {
        run(&Scope)
    }
}

/// Waits for a spawned closure, and panics with its panic.
fn join<T>(handle: parallel::Handle<'_, T>) -> T {
    handle
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

/// One frame allocation of instance data, ready to bind.
struct InstanceBinding {
    bind_group: wgpu::BindGroup,
    /// Index of the allocation's first instance within the bound data. Always
    /// zero on the storage-buffer path, where the binding offset already
    /// positions the array; on the texture path the shader indexes the
    /// shared instance texture absolutely, so draws must offset their
    /// instance (or vertex) ranges by this value.
    first_instance: u32,
}

struct PathTileBinding {
    tiles: InstanceBinding,
    paint_base: u32,
    curve_base: u32,
}

/// Where one array of instance data was written this frame.
struct InstanceAllocation {
    offset: u64,
    size: u64,
    first_instance: u32,
}

struct InstanceBindings {
    quads: InstanceBinding,
    shadows: InstanceBinding,
    path_tiles: PathTileBinding,
    underlines: InstanceBinding,
    monochrome_sprites: InstanceBinding,
    subpixel_sprites: InstanceBinding,
    polychrome_sprites: InstanceBinding,
    native_views: InstanceBinding,
}

struct WgpuBindGroupLayouts {
    globals: wgpu::BindGroupLayout,
    instances: wgpu::BindGroupLayout,
    path_tiles: wgpu::BindGroupLayout,
    texture: wgpu::BindGroupLayout,
    surfaces: wgpu::BindGroupLayout,
}

/// Shared GPU context reference, used to coordinate device recovery across multiple windows.
pub type GpuContext = Rc<RefCell<Option<WgpuContext>>>;

enum InstanceData {
    Storage(wgpu::Buffer),
    // Used when storage buffers are unavailable. A uint texture keeps the records available to
    // both shader stages while preserving integer and floating-point bit patterns exactly.
    Texture {
        texture: wgpu::Texture,
        view: wgpu::TextureView,
        width: u32,
        height: u32,
    },
}

/// GPU resources that must be dropped together during device recovery.
struct WgpuResources {
    device: Arc<wgpu::Device>,
    device_generation: u64,
    queue: Arc<wgpu::Queue>,
    pipelines: WgpuPipelines,
    bind_group_layouts: WgpuBindGroupLayouts,
    atlas_sampler: wgpu::Sampler,
    atlas_texture_bind_groups: FxHashMap<AtlasTextureId, CachedTextureBindGroup>,
    globals_buffer: wgpu::Buffer,
    globals_bind_group: wgpu::BindGroup,
    instance_data: InstanceData,
}

struct CachedTextureBindGroup {
    texture_generation: u64,
    bind_group: wgpu::BindGroup,
}

struct WgpuRendererCore {
    resources: WgpuResources,
    atlas: Arc<WgpuAtlas>,
    gamma_offset: u64,
    instance_data_capacity: u64,
    max_instance_data_size: u64,
    instance_data_alignment: u64,
    uses_texture_instance_data: bool,
    dual_source_blending: bool,
    transient_attachments: bool,
    adapter_info: wgpu::AdapterInfo,

    /// `None` when the backend cannot tell the memory.
    #[cfg(not(target_family = "wasm"))]
    gpu_memory: Option<gpui::GpuMemoryReader>,

    depth_texture: Option<DepthTexture>,
    target_format: wgpu::TextureFormat,
    max_texture_size: u32,

    /// The target of the last render to an image, reused while its size stays the same.
    #[cfg(not(target_family = "wasm"))]
    offscreen_target: Option<OffscreenTarget>,

    /// The errors of the device, which each renderer of the device shares.
    errors: Arc<DeviceErrorState>,

    /// The generation of `errors` that the renderer saw last.
    observed_error_generation: u64,
}

/// GPU resources of a windowed renderer. A surface is only ever configured against the
/// device that owns `gpu`, so it cannot outlive it: there is no surface-only state.
enum RendererState {
    /// Frames can be drawn.
    Ready {
        surface: wgpu::Surface<'static>,
        gpu: WindowGpu,
    },
    /// The native surface is gone (Android `TerminateWindow`, browser context loss) but
    /// the device, pipelines, and atlas remain so `replace_surface` can resume without
    /// re-uploading cached textures.
    Unconfigured { gpu: WindowGpu },
    /// Dropped for a device recovery that has not succeeded yet.
    Lost,
    /// Released by `destroy`.
    Released,
}

pub struct WgpuRenderer {
    /// Shared GPU context for device recovery coordination (unused on WASM).
    #[allow(dead_code)]
    context: Option<GpuContext>,
    /// Compositor GPU hint for adapter selection (unused on WASM).
    #[allow(dead_code)]
    compositor_gpu: Option<CompositorGpuHint>,

    /// The surface that the window asks for. A recovery makes the surface of the new
    /// device from it.
    config: WgpuSurfaceConfig,
    color_space: wgpu::SurfaceColorSpace,
    text: TextRendering,
    atlas: Arc<WgpuAtlas>,
    state: RendererState,

    /// The failed frames, also across the recoveries of the device.
    frame_failures: FrameFailures,
    last_frame_error: Option<String>,

    /// The next frame must build the scene again, since the atlas is empty.
    force_render: bool,

    /// What the surfaces of the renderer come from. A recovery makes a surface from it.
    #[cfg(not(target_family = "wasm"))]
    source: Box<dyn SurfaceSource>,

    #[cfg(not(target_family = "wasm"))]
    device_retry: DeviceRetry,
}

impl WgpuRenderer {
    fn gpu(&self) -> Option<&WindowGpu> {
        match &self.state {
            RendererState::Ready { gpu, .. } | RendererState::Unconfigured { gpu } => Some(gpu),
            RendererState::Lost | RendererState::Released => None,
        }
    }

    fn gpu_mut(&mut self) -> Option<&mut WindowGpu> {
        match &mut self.state {
            RendererState::Ready { gpu, .. } | RendererState::Unconfigured { gpu } => Some(gpu),
            RendererState::Lost | RendererState::Released => None,
        }
    }

    fn core(&self) -> Option<&WgpuRendererCore> {
        self.gpu().map(|gpu| &gpu.core)
    }

    /// Creates a new WgpuRenderer from raw window handles.
    ///
    /// The `gpu_context` is a shared reference that coordinates GPU context across
    /// multiple windows. The first window to create a renderer will initialize the
    /// context; subsequent windows will share it.
    ///
    /// # Safety
    /// The caller must ensure that the window handle remains valid for the lifetime
    /// of the returned renderer.
    #[cfg(not(target_family = "wasm"))]
    pub fn new<W>(
        gpu_context: GpuContext,
        window: &W,
        config: WgpuSurfaceConfig,
        compositor_gpu: Option<CompositorGpuHint>,
    ) -> anyhow::Result<Self>
    where
        W: HasWindowHandle + HasDisplayHandle + std::fmt::Debug + Send + Sync + Clone + 'static,
    {
        let source = WindowSource(window.clone());
        time_window_renderer(
            || {
                Self::new_from_source(
                    gpu_context,
                    &source,
                    config,
                    wgpu::SurfaceColorSpace::Auto,
                    compositor_gpu,
                )
            },
            |renderer| StartedRenderer::Wgpu(renderer.backend_name()),
        )
    }

    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn new_from_source(
        gpu_context: GpuContext,
        source: &(impl SurfaceSource + ?Sized),
        config: WgpuSurfaceConfig,
        color_space: wgpu::SurfaceColorSpace,
        compositor_gpu: Option<CompositorGpuHint>,
    ) -> anyhow::Result<Self> {
        // The surface must come from the instance of the context that draws to it,
        // otherwise wgpu panics.
        let mut ctx_ref = gpu_context.borrow_mut();
        let surface_configured = ctx_ref.is_none();
        let (context, surface) = match ctx_ref.as_mut() {
            Some(context) => {
                let surface = source.create_surface(&context.instance)?;
                context.check_compatible_with_surface(&surface)?;
                (context, surface)
            }
            None => {
                let created = create_context_and_surface(source, compositor_gpu, &config, false);
                let (context, surface) = match created {
                    Ok(created) => created,
                    // A native renderer must not start for this error: it would hide
                    // the wrong GPU.
                    Err(error @ ContextError::NoAdapterNamed(_)) => return Err(error.into()),
                    Err(ContextError::Uncategorized(error)) => return Err(error),
                };
                (ctx_ref.insert(context), surface)
            }
        };

        let atlas = Arc::new(WgpuAtlas::from_context(context));

        Self::new_internal(
            Some(Rc::clone(&gpu_context)),
            context,
            surface,
            config,
            color_space,
            surface_configured,
            compositor_gpu,
            atlas,
            source.clone_box(),
        )
    }

    #[cfg(target_family = "wasm")]
    pub fn new_from_canvas(
        context: &WgpuContext,
        canvas: &web_sys::HtmlCanvasElement,
        config: WgpuSurfaceConfig,
    ) -> anyhow::Result<Self> {
        let surface = context
            .instance
            .create_surface(wgpu::SurfaceTarget::Canvas(canvas.clone()))
            .map_err(|e| anyhow::anyhow!("Failed to create surface: {e}"))?;
        Self::new_from_surface(context, surface, config)
    }

    #[cfg(target_family = "wasm")]
    #[allow(clippy::arc_with_non_send_sync)]
    pub fn new_from_surface(
        context: &WgpuContext,
        surface: wgpu::Surface<'static>,
        config: WgpuSurfaceConfig,
    ) -> anyhow::Result<Self> {
        let atlas = Arc::new(WgpuAtlas::from_context(context));
        Self::new_internal(
            None,
            context,
            surface,
            config,
            wgpu::SurfaceColorSpace::Auto,
            false,
            None,
            atlas,
        )
    }

    /// Returns the surface configuration for `config` and `color_space`, along with the
    /// transparent and opaque alpha modes that the surface supports.
    pub(crate) fn surface_configuration(
        surface: &wgpu::Surface<'_>,
        adapter: &wgpu::Adapter,
        device: &wgpu::Device,
        config: &WgpuSurfaceConfig,
        color_space: wgpu::SurfaceColorSpace,
    ) -> anyhow::Result<(wgpu::SurfaceConfiguration, AlphaModes)> {
        let surface_caps =
            time_startup_stage("wgpu-surface-caps", || surface.get_capabilities(adapter));
        let preferred_formats = [
            wgpu::TextureFormat::Bgra8Unorm,
            wgpu::TextureFormat::Rgba8Unorm,
        ];
        let surface_format = preferred_formats
            .iter()
            .find(|f| surface_caps.formats.contains(f))
            .copied()
            .or_else(|| {
                surface_caps
                    .formats
                    .iter()
                    .find(|format| !format.has_srgb_suffix())
                    .copied()
            })
            .or_else(|| surface_caps.formats.first().copied())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Surface reports no supported texture formats for adapter {:?}",
                    adapter.get_info().name
                )
            })?;

        let alpha_modes =
            AlphaModes::from_supported(&surface_caps.alpha_modes).ok_or_else(|| {
                anyhow::anyhow!(
                    "Surface reports no supported alpha modes for adapter {:?}",
                    adapter.get_info().name
                )
            })?;

        let (width, height) = surface_extent(config.size, device.limits().max_texture_dimension_2d);
        let surface_config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format: surface_format,
            color_space,
            width,
            height,
            present_mode: present_mode(&surface_caps.present_modes, config.preferred_present_mode),
            desired_maximum_frame_latency: 2,
            alpha_mode: alpha_modes.pick(config.transparent),
            view_formats: vec![],
        };

        Ok((surface_config, alpha_modes))
    }

    fn new_internal(
        gpu_context: Option<GpuContext>,
        context: &WgpuContext,
        surface: wgpu::Surface<'static>,
        config: WgpuSurfaceConfig,
        color_space: wgpu::SurfaceColorSpace,
        surface_configured: bool,
        compositor_gpu: Option<CompositorGpuHint>,
        atlas: Arc<WgpuAtlas>,
        #[cfg(not(target_family = "wasm"))] source: Box<dyn SurfaceSource>,
    ) -> anyhow::Result<Self> {
        let gpu = WindowGpu::new(
            context,
            &surface,
            &config,
            color_space,
            surface_configured,
            &atlas,
        )?;
        Ok(Self {
            context: gpu_context,
            compositor_gpu,
            config,
            color_space,
            text: TextRendering::from_env(),
            atlas,
            state: RendererState::Ready { surface, gpu },
            frame_failures: FrameFailures::default(),
            last_frame_error: None,
            force_render: false,
            #[cfg(not(target_family = "wasm"))]
            source,
            #[cfg(not(target_family = "wasm"))]
            device_retry: DeviceRetry::default(),
        })
    }
}

/// Begins a render pass of the main pass. The depth buffer starts clear: only the
/// opaque pass writes it, and a frame that continues its main pass has no opaque pass.
fn begin_main_pass<'a>(
    encoder: &'a mut wgpu::CommandEncoder,
    frame_view: &wgpu::TextureView,
    depth_view: &wgpu::TextureView,
    load: wgpu::LoadOp<wgpu::Color>,
    globals: &wgpu::BindGroup,
    mut queries: Option<&mut (dyn FrameQueries + 'static)>,
) -> wgpu::RenderPass<'a> {
    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("main_pass"),
        timestamp_writes: queries
            .as_deref_mut()
            .and_then(|queries| queries.timestamp_writes()),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view: frame_view,
            resolve_target: None,
            ops: wgpu::Operations {
                load,
                store: wgpu::StoreOp::Store,
            },
            depth_slice: None,
        })],
        depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
            view: depth_view,
            depth_ops: Some(wgpu::Operations {
                load: wgpu::LoadOp::Clear(0.0),
                store: wgpu::StoreOp::Discard,
            }),
            stencil_ops: None,
        }),
        ..Default::default()
    });
    if let Some(queries) = queries {
        queries.pass_began(&mut pass);
    }
    pass.set_bind_group(0, globals, &[]);
    pass
}

fn end_main_pass(
    mut pass: wgpu::RenderPass<'_>,
    queries: Option<&mut (dyn FrameQueries + 'static)>,
) {
    if let Some(queries) = queries {
        queries.pass_ending(&mut pass);
    }
}

impl WgpuRendererCore {
    fn create_bind_group_layouts(
        device: &wgpu::Device,
        uses_texture_instance_data: bool,
    ) -> WgpuBindGroupLayouts {
        let globals =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("globals_layout"),
                entries: &[
                    wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Uniform,
                            has_dynamic_offset: false,
                            min_binding_size: NonZeroU64::new(
                                std::mem::size_of::<GlobalParams>() as u64
                            ),
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 1,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Uniform,
                            has_dynamic_offset: false,
                            min_binding_size: NonZeroU64::new(
                                std::mem::size_of::<GammaParams>() as u64
                            ),
                        },
                        count: None,
                    },
                ],
            });

        let instance_data_entry = wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
            ty: if uses_texture_instance_data {
                wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Uint,
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                }
            } else {
                wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: true },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                }
            },
            count: None,
        };

        let instances = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("instances_layout"),
            entries: &[instance_data_entry],
        });

        // Path tiles read their curves and paints too. The texture transport
        // reads all three from the one instance texture.
        let path_tiles = if uses_texture_instance_data {
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("path_tiles_layout"),
                entries: &[instance_data_entry],
            })
        } else {
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("path_tiles_layout"),
                entries: &[
                    instance_data_entry,
                    wgpu::BindGroupLayoutEntry {
                        binding: 1,
                        ..instance_data_entry
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 2,
                        ..instance_data_entry
                    },
                ],
            })
        };

        let texture = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("texture_layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });

        let surfaces = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("surfaces_layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: NonZeroU64::new(
                            std::mem::size_of::<SurfaceParams>() as u64
                        ),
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
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });

        WgpuBindGroupLayouts {
            globals,
            instances,
            path_tiles,
            texture,
            surfaces,
        }
    }

    fn create_instance_texture(
        device: &wgpu::Device,
        requested_capacity: u64,
        max_texture_dimension: u32,
    ) -> (InstanceData, u64) {
        let texel_count = requested_capacity.div_ceil(INSTANCE_TEXTURE_TEXEL_SIZE);
        let width = texel_count.min(u64::from(max_texture_dimension)).max(1) as u32;
        let height = texel_count
            .div_ceil(u64::from(width))
            .min(u64::from(max_texture_dimension))
            .max(1) as u32;
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("instance_texture"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba32Uint,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let capacity = u64::from(width) * u64::from(height) * INSTANCE_TEXTURE_TEXEL_SIZE;
        (
            InstanceData::Texture {
                texture,
                view,
                width,
                height,
            },
            capacity,
        )
    }

    fn create_pipelines(
        device: &wgpu::Device,
        layouts: &WgpuBindGroupLayouts,
        surface_format: wgpu::TextureFormat,
        alpha_mode: wgpu::CompositeAlphaMode,
        dual_source_blending: bool,
        uses_texture_instance_data: bool,
    ) -> WgpuPipelines {
        // Diagnostic guard: verify the device actually has
        // DUAL_SOURCE_BLENDING. We have a crash report (ZED-5G1) where a
        // feature mismatch caused a wgpu-hal abort, but we haven't
        // identified the code path that produces the mismatch. This
        // guard prevents the crash and logs more evidence.
        // Remove this check once:
        // a) We find and fix the root cause, or
        // b) There are no reports of this warning appearing for some time.
        let device_has_feature = device
            .features()
            .contains(wgpu::Features::DUAL_SOURCE_BLENDING);
        if dual_source_blending && !device_has_feature {
            log::error!(
                "BUG: dual_source_blending flag is true but device does not \
                 have DUAL_SOURCE_BLENDING enabled (device features: {:?}). \
                 Falling back to mono text rendering. Please report this at \
                 https://github.com/zed-industries/zed/issues",
                device.features(),
            );
        }
        let dual_source_blending = dual_source_blending && device_has_feature;

        let (shader_source, subpixel_shader_source) = if uses_texture_instance_data {
            (WEBGL_SHADERS, SUBPIXEL_WEBGL_SHADERS)
        } else {
            (STORAGE_BUFFER_SHADERS, SUBPIXEL_STORAGE_BUFFER_SHADERS)
        };
        let shader_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("gpui_shaders"),
            source: wgpu::ShaderSource::Wgsl(shader_source.into()),
        });

        let subpixel_shader_module = if dual_source_blending {
            Some(device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("gpui_subpixel_shaders"),
                source: wgpu::ShaderSource::Wgsl(subpixel_shader_source.into()),
            }))
        } else {
            None
        };

        let premultiplied_alpha = alpha_mode == wgpu::CompositeAlphaMode::PreMultiplied;
        let blend_mode = if premultiplied_alpha {
            wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING
        } else {
            wgpu::BlendState::ALPHA_BLENDING
        };

        let create_pipeline = |desc: &PipelineDesc<'_>| {
            let mut bind_group_layouts = vec![Some(&layouts.globals), Some(desc.data_layout)];
            bind_group_layouts.extend(desc.texture_layout.map(Some));
            let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some(&format!("{}_layout", desc.name)),
                bind_group_layouts: &bind_group_layouts,
                immediate_size: 0,
            });

            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(desc.name),
                layout: Some(&pipeline_layout),
                vertex: wgpu::VertexState {
                    module: desc.module,
                    entry_point: Some(desc.vs_entry),
                    buffers: &[],
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module: desc.module,
                    entry_point: Some(desc.fs_entry),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: surface_format,
                        blend: desc.blend,
                        write_mask: desc.write_mask,
                    })],
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                }),
                primitive: wgpu::PrimitiveState {
                    topology: desc.topology,
                    strip_index_format: None,
                    front_face: wgpu::FrontFace::Ccw,
                    cull_mode: None,
                    polygon_mode: wgpu::PolygonMode::Fill,
                    unclipped_depth: false,
                    conservative: false,
                },
                depth_stencil: Some(wgpu::DepthStencilState {
                    format: DEPTH_FORMAT,
                    depth_write_enabled: Some(desc.depth_write),
                    depth_compare: Some(wgpu::CompareFunction::Greater),
                    stencil: wgpu::StencilState::default(),
                    bias: wgpu::DepthBiasState::default(),
                }),
                multisample: wgpu::MultisampleState::default(),
                multiview_mask: None,
                cache: None,
            })
        };

        let desc = |name, vs_entry, fs_entry| PipelineDesc {
            name,
            vs_entry,
            fs_entry,
            data_layout: &layouts.instances,
            texture_layout: None,
            topology: wgpu::PrimitiveTopology::TriangleStrip,
            blend: Some(blend_mode),
            write_mask: wgpu::ColorWrites::ALL,
            depth_write: false,
            module: &shader_module,
        };
        let subpixel_blend = wgpu::BlendState {
            color: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::Src1,
                dst_factor: wgpu::BlendFactor::OneMinusSrc1,
                operation: wgpu::BlendOperation::Add,
            },
            alpha: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::One,
                dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
                operation: wgpu::BlendOperation::Add,
            },
        };

        // Each pipeline has its own entry points. On DX12 with FXC, two threads must not
        // create pipelines from the same shader stage at the same time:
        // https://github.com/gfx-rs/wgpu/issues/10547
        let entries = RefCell::new(Vec::new());
        let create_pipeline = &create_pipeline;
        parallel::scope(|scope| {
            let spawn = |desc| {
                // The pattern gives `desc` its type. A type annotation on the parameter
                // would make the closure generic over the lifetime of `desc`.
                let PipelineDesc {
                    vs_entry, fs_entry, ..
                } = desc;
                entries.borrow_mut().extend([vs_entry, fs_entry]);
                scope.spawn(move || create_pipeline(&desc))
            };
            let quads = spawn(desc("quads", "vs_quad", "fs_quad"));
            let opaque_quads = spawn(PipelineDesc {
                blend: None,
                depth_write: true,
                ..desc("opaque_quads", "vs_opaque_quad", "fs_opaque_quad")
            });
            let shadows = spawn(desc("shadows", "vs_shadow", "fs_shadow"));
            let path_tiles = spawn(PipelineDesc {
                data_layout: &layouts.path_tiles,
                ..desc("path_tiles", "vs_path_tile", "fs_path_tile")
            });
            let underlines = spawn(desc("underlines", "vs_underline", "fs_underline"));
            let mono_sprites = spawn(PipelineDesc {
                texture_layout: Some(&layouts.texture),
                ..desc("mono_sprites", "vs_mono_sprite", "fs_mono_sprite")
            });
            let subpixel_sprites = subpixel_shader_module.as_ref().map(|module| {
                spawn(PipelineDesc {
                    texture_layout: Some(&layouts.texture),
                    blend: Some(subpixel_blend),
                    write_mask: wgpu::ColorWrites::COLOR,
                    module,
                    ..desc(
                        "subpixel_sprites",
                        "vs_subpixel_sprite",
                        "fs_subpixel_sprite",
                    )
                })
            });
            let poly_sprites = spawn(PipelineDesc {
                texture_layout: Some(&layouts.texture),
                ..desc("poly_sprites", "vs_poly_sprite", "fs_poly_sprite")
            });
            let native_views = spawn(PipelineDesc {
                blend: None,
                ..desc("native_views", "vs_native_view", "fs_native_view")
            });
            let surfaces = spawn(PipelineDesc {
                data_layout: &layouts.surfaces,
                ..desc("surfaces", "vs_surface", "fs_surface")
            });
            debug_assert!(entries.borrow().iter().all_unique());

            WgpuPipelines {
                quads: join(quads),
                opaque_quads: join(opaque_quads),
                shadows: join(shadows),
                path_tiles: join(path_tiles),
                underlines: join(underlines),
                mono_sprites: join(mono_sprites),
                subpixel_sprites: subpixel_sprites.map(join),
                poly_sprites: join(poly_sprites),
                native_views: join(native_views),
                surfaces: join(surfaces),
                premultiplied_alpha,
            }
        })
    }
}

impl WgpuRenderer {
    /// Records the new drawable size and reconfigures the surface when one is present.
    /// The size is kept even without GPU resources so that recovery restores it.
    pub fn update_drawable_size(&mut self, size: Size<DevicePixels>) {
        self.config.size = size;
        self.change_gpu(|gpu| gpu.set_size(size));
    }

    pub fn set_subpixel_layout(&mut self, is_bgr: bool) {
        self.text.is_bgr = is_bgr;
    }

    pub fn set_text_contrast(&mut self, contrast: TextContrast) {
        self.text.set_contrast(contrast);
    }

    pub fn update_transparency(&mut self, transparent: bool) {
        self.config.transparent = transparent;
        self.change_gpu(|gpu| gpu.set_alpha_mode(transparent));
    }

    /// Changes the GPU objects with `change`, and configures the surface when `change`
    /// returns true.
    fn change_gpu(&mut self, change: impl FnOnce(&mut WindowGpu) -> bool) {
        match &mut self.state {
            RendererState::Ready { surface, gpu } => {
                if change(gpu) {
                    surface.configure(&gpu.core.resources.device, &gpu.surface_config);
                }
            }
            RendererState::Unconfigured { gpu } => {
                change(gpu);
            }
            RendererState::Lost | RendererState::Released => {}
        }
    }

    #[allow(dead_code)]
    pub fn viewport_size(&self) -> Size<DevicePixels> {
        self.gpu()
            .map_or(self.config.size, |gpu| surface_size(&gpu.surface_config))
    }

    pub fn sprite_atlas(&self) -> &Arc<WgpuAtlas> {
        &self.atlas
    }

    pub fn supports_dual_source_blending(&self) -> bool {
        self.core().is_some_and(|core| core.dual_source_blending)
    }

    /// Returns `None` once GPU resources have been released by `destroy` or a pending
    /// device recovery.
    pub fn gpu_specs(&self) -> Option<GpuSpecs> {
        Some(crate::gpu_specs::of_adapter(&self.core()?.adapter_info))
    }

    /// Reads the memory of the process on the GPU of the renderer. `None` when the backend
    /// cannot tell it, and once GPU resources are released.
    #[cfg(not(target_family = "wasm"))]
    pub fn gpu_memory_reader(&self) -> Option<gpui::GpuMemoryReader> {
        self.core()?.gpu_memory.clone()
    }

    /// The name of the wgpu backend, e.g. `vulkan`. It is `released` once its GPU resources
    /// are released.
    pub fn backend_name(&self) -> &'static str {
        self.core()
            .map_or("released", |core| core.adapter_info.backend.to_str())
    }

    /// The largest side of a texture that the device holds. It is `None` once GPU
    /// resources are released.
    pub fn max_texture_size(&self) -> Option<u32> {
        self.core().map(|core| core.max_texture_size)
    }

    /// Draws the scene, and tells whether it presented a frame. After a lost device, it
    /// makes a new device when a try is due, and draws nothing: see `take_force_render`.
    pub fn draw(&mut self, scene: &Scene) -> bool {
        #[cfg(not(target_family = "wasm"))]
        if self.device_lost() {
            self.recover();
            return false;
        }
        #[cfg(target_family = "wasm")]
        if self.device_lost() {
            if matches!(self.state, RendererState::Ready { .. }) {
                log::error!(
                    "Browser graphics context was lost; rendering has stopped. Reload the page to recover."
                );
                self.unconfigure_surface();
            }
            return false;
        }

        // Bail out early if the surface has been unconfigured (e.g. during
        // Android background/rotation transitions).  Attempting to acquire
        // a texture from an unconfigured surface can block indefinitely on
        // some drivers (Adreno).
        let RendererState::Ready { surface, gpu } = &mut self.state else {
            return false;
        };
        let WindowGpu {
            core,
            surface_config,
            ..
        } = gpu;

        let error = self
            .last_frame_error
            .take()
            .or_else(|| core.observe_error());
        if self.frame_failures.check(error) == FrameCheck::Recover {
            self.atlas.clear();
            self.force_render = true;
            return false;
        }

        let frame = match surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(frame) => frame,
            wgpu::CurrentSurfaceTexture::Suboptimal(frame) => {
                // Textures must be destroyed before the surface can be reconfigured.
                drop(frame);
                surface.configure(&core.resources.device, surface_config);
                return false;
            }
            wgpu::CurrentSurfaceTexture::Lost | wgpu::CurrentSurfaceTexture::Outdated => {
                surface.configure(&core.resources.device, surface_config);
                return false;
            }
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => {
                return false;
            }
            wgpu::CurrentSurfaceTexture::Validation => {
                self.last_frame_error = Some("Surface texture validation error".to_string());
                return false;
            }
        };

        // The acquired texture is the authority on frame dimensions; the surface
        // configuration is only a request.
        let size = Size {
            width: DevicePixels(frame.texture.width() as i32),
            height: DevicePixels(frame.texture.height() as i32),
        };
        let frame_view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        if let Err(error) = core.render_frame(
            scene,
            &self.text,
            &frame_view,
            size,
            wgpu::Color::TRANSPARENT,
            None,
            |_| {},
        ) {
            self.last_frame_error = Some(format!("{error:#}"));
            return false;
        }
        self.frame_failures.submit();

        core.resources.queue.present(frame);
        #[cfg(not(target_family = "wasm"))]
        if core.atlas.take_dropped_textures() {
            core.atlas.schedule_reclaim_poll();
        }
        true
    }
}

#[cfg(not(target_family = "wasm"))]
impl WgpuRenderer {
    /// Submits a render of the scene to an image of the size of the surface, as `draw`
    /// renders it to the surface. The image holds premultiplied colors when the compositor
    /// reads premultiplied colors from the surface. It presents nothing.
    pub fn render_to_pending_image(&mut self, scene: &Scene) -> Result<gpui::PendingImage> {
        anyhow::ensure!(!self.device_lost(), "The GPU device is lost");
        let text = self.text;
        let gpu = self
            .gpu_mut()
            .context("The renderer released its GPU resources")?;
        let size = surface_size(&gpu.surface_config);
        gpu.core
            .render_to_pending_image(scene, &text, size, wgpu::Color::TRANSPARENT)
    }
}

impl WgpuRendererCore {
    fn new(
        context: &WgpuContext,
        atlas: Arc<WgpuAtlas>,
        target_format: wgpu::TextureFormat,
        alpha_mode: wgpu::CompositeAlphaMode,
    ) -> Self {
        let device = Arc::clone(&context.device);
        let queue = Arc::clone(&context.queue);
        // The device can be shared with earlier renderers. Observe only the errors raised
        // from here on, also the errors while this renderer builds its pipelines.
        let observed_error_generation = context.errors().current_generation();
        let uses_texture_instance_data = context.uses_texture_instance_data();
        let dual_source_blending = context.supports_dual_source_blending();
        let bind_group_layouts =
            Self::create_bind_group_layouts(&device, uses_texture_instance_data);
        let pipelines = Self::create_pipelines(
            &device,
            &bind_group_layouts,
            target_format,
            alpha_mode,
            dual_source_blending,
            uses_texture_instance_data,
        );
        let atlas_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("atlas_sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let uniform_alignment = device.limits().min_uniform_buffer_offset_alignment as u64;
        let globals_size = std::mem::size_of::<GlobalParams>() as u64;
        let gamma_size = std::mem::size_of::<GammaParams>() as u64;
        let gamma_offset = globals_size.next_multiple_of(uniform_alignment);
        let globals_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("globals_buffer"),
            size: gamma_offset + gamma_size,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let (
            instance_data,
            instance_data_capacity,
            max_instance_data_size,
            instance_data_alignment,
        ) = if uses_texture_instance_data {
            let max_texture_dimension = device.limits().max_texture_dimension_2d;
            let max_instance_data_size = (u64::from(max_texture_dimension).pow(2)
                * INSTANCE_TEXTURE_TEXEL_SIZE)
                .min(MAX_INSTANCE_BUFFER_SIZE);
            let initial_capacity = (2 * 1024 * 1024).min(max_instance_data_size);
            let (instance_data, capacity) =
                Self::create_instance_texture(&device, initial_capacity, max_texture_dimension);
            (
                instance_data,
                capacity,
                max_instance_data_size,
                INSTANCE_TEXTURE_TEXEL_SIZE,
            )
        } else {
            let max_buffer_size = device
                .limits()
                .max_buffer_size
                .min(device.limits().max_storage_buffer_binding_size)
                .min(MAX_INSTANCE_BUFFER_SIZE);
            let initial_capacity = (2 * 1024 * 1024).min(max_buffer_size);
            let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("instance_buffer"),
                size: initial_capacity,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            (
                InstanceData::Storage(buffer),
                initial_capacity,
                max_buffer_size,
                device.limits().min_storage_buffer_offset_alignment as u64,
            )
        };
        let globals_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("globals_bind_group"),
            layout: &bind_group_layouts.globals,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: &globals_buffer,
                        offset: 0,
                        size: NonZeroU64::new(globals_size),
                    }),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: &globals_buffer,
                        offset: gamma_offset,
                        size: NonZeroU64::new(gamma_size),
                    }),
                },
            ],
        });
        let max_texture_size = device.limits().max_texture_dimension_2d;
        #[cfg(not(target_family = "wasm"))]
        let gpu_memory = crate::gpu_memory::wgpu_reader(&context.adapter, &device);

        Self {
            resources: WgpuResources {
                device,
                device_generation: context.device_generation(),
                queue,
                pipelines,
                bind_group_layouts,
                atlas_sampler,
                atlas_texture_bind_groups: FxHashMap::default(),
                globals_buffer,
                globals_bind_group,
                instance_data,
            },
            atlas,
            gamma_offset,
            instance_data_capacity,
            max_instance_data_size,
            instance_data_alignment,
            uses_texture_instance_data,
            dual_source_blending,
            transient_attachments: context.supports_transient_attachments(),
            adapter_info: context.adapter.get_info(),
            #[cfg(not(target_family = "wasm"))]
            gpu_memory,
            depth_texture: None,
            target_format,
            max_texture_size,
            #[cfg(not(target_family = "wasm"))]
            offscreen_target: None,
            errors: Arc::clone(context.errors()),
            observed_error_generation,
        }
    }

    /// Returns the last error of the device that this renderer has not seen yet.
    fn observe_error(&mut self) -> Option<String> {
        self.errors
            .observe_error(&mut self.observed_error_generation)
    }

    fn resources(&self) -> &WgpuResources {
        &self.resources
    }

    fn rebuild_pipelines(
        &mut self,
        surface_format: wgpu::TextureFormat,
        alpha_mode: wgpu::CompositeAlphaMode,
    ) {
        self.resources.pipelines = Self::create_pipelines(
            &self.resources.device,
            &self.resources.bind_group_layouts,
            surface_format,
            alpha_mode,
            self.dual_source_blending,
            self.uses_texture_instance_data,
        );
    }

    fn resources_mut(&mut self) -> &mut WgpuResources {
        &mut self.resources
    }

    /// Runs `render` on an offscreen target of `size`, reused while the size stays the same.
    #[cfg(not(target_family = "wasm"))]
    fn with_offscreen_target<R>(
        &mut self,
        size: Size<DevicePixels>,
        render: impl FnOnce(&mut Self, &OffscreenTarget) -> Result<R>,
    ) -> Result<R> {
        let target = match self.offscreen_target.take() {
            Some(target) if target.size() == size => target,
            _ => OffscreenTarget::new(self, size)?,
        };
        let result = render(self, &target);
        self.offscreen_target = Some(target);
        result
    }

    /// Submits a render of the scene to an image of `size`. It fails on a GPU error of this
    /// render. The image waits for the GPU and fails when the device is lost.
    #[cfg(not(target_family = "wasm"))]
    fn render_to_pending_image(
        &mut self,
        scene: &Scene,
        text: &TextRendering,
        size: Size<DevicePixels>,
        clear_color: wgpu::Color,
    ) -> Result<gpui::PendingImage> {
        self.with_offscreen_target(size, |core, target| {
            target.render_to_image(core, scene, text, clear_color)
        })
    }

    fn check_target_size(&self, size: Size<DevicePixels>) -> Result<()> {
        anyhow::ensure!(
            size.width.0 > 0 && size.height.0 > 0,
            "invalid render target size: {size:?}"
        );
        anyhow::ensure!(
            size.width.0 as u32 <= self.max_texture_size
                && size.height.0 as u32 <= self.max_texture_size,
            "render target size {size:?} exceeds maximum texture dimension {}",
            self.max_texture_size
        );
        Ok(())
    }

    /// Renders the scene to the target. `record_after` records commands that run after the
    /// frame, in the same submission.
    fn render_frame(
        &mut self,
        scene: &Scene,
        text: &TextRendering,
        target_view: &wgpu::TextureView,
        size: Size<DevicePixels>,
        clear_color: wgpu::Color,
        queries: Option<&mut (dyn FrameQueries + 'static)>,
        record_after: impl FnOnce(&mut wgpu::CommandEncoder),
    ) -> Result<()> {
        self.check_target_size(size)?;

        self.atlas.before_frame();

        let gamma_params = text.gamma_params();
        self.resources.queue.write_buffer(
            &self.resources.globals_buffer,
            self.gamma_offset,
            bytemuck::bytes_of(&gamma_params),
        );

        self.record_frame(scene, target_view, size, clear_color, queries, record_after)
            .inspect_err(|_| {
                // Queue writes are staged before encoding; flush them even if the frame fails.
                self.resources.queue.submit(std::iter::empty());
            })
    }

    fn record_frame(
        &mut self,
        scene: &Scene,
        frame_view: &wgpu::TextureView,
        size: Size<DevicePixels>,
        clear_color: wgpu::Color,
        mut queries: Option<&mut (dyn FrameQueries + 'static)>,
        record_after: impl FnOnce(&mut wgpu::CommandEncoder),
    ) -> Result<()> {
        let mut instance_offset = 0;
        let instance_bindings = self
            .write_instances(scene, &mut instance_offset)
            .with_context(|| {
                format!(
                    "scene too large: {} paths, {} shadows, {} quads, {} underlines, {} monochrome sprites, {} subpixel sprites, {} polychrome sprites",
                    scene.paths.len(),
                    scene.shadows.len(),
                    scene.quads.len(),
                    scene.underlines.len(),
                    scene.monochrome_sprites.len(),
                    scene.subpixel_sprites.len(),
                    scene.polychrome_sprites.len(),
                )
            })?;
        let depth_scale = quad_depth_scale(scene.quads.len());
        // Custom surfaces draw outside the main pass with no depth test, so
        // the quads above them must draw after them, in the order of the
        // scene.
        let opaque_pass = !scene
            .surfaces
            .iter()
            .any(|surface| as_wgpu_surface(surface).is_some());
        let globals = GlobalParams {
            viewport_size: [size.width.0 as f32, size.height.0 as f32],
            path_paint_base: instance_bindings.path_tiles.paint_base,
            path_curve_base: instance_bindings.path_tiles.curve_base,
            depth_scale,
            quad_count: scene.quads.len() as u32,
            premultiplied_alpha: self.resources().pipelines.premultiplied_alpha as u32,
            opaque_pass: opaque_pass as u32,
        };
        self.resources().queue.write_buffer(
            &self.resources().globals_buffer,
            0,
            bytemuck::bytes_of(&globals),
        );
        self.prepare_texture_bind_groups(scene);
        self.ensure_depth_texture(size);
        let depth_view = &self
            .depth_texture
            .as_ref()
            .context("depth texture missing")?
            .view;
        // Quads are written first, so their instance indices are their
        // indices in `scene.quads` on both transports, which the quad depths
        // rely on.
        debug_assert_eq!(instance_bindings.quads.first_instance, 0);

        let mut encoder =
            self.resources()
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("main_encoder"),
                });

        {
            let mut pass = begin_main_pass(
                &mut encoder,
                frame_view,
                depth_view,
                wgpu::LoadOp::Clear(clear_color),
                &self.resources().globals_bind_group,
                queries.as_deref_mut(),
            );

            if opaque_pass {
                self.draw_instances(
                    &instance_bindings.quads,
                    &self.resources().pipelines.opaque_quads,
                    instance_range(0..scene.quads.len()),
                    &mut pass,
                );
            }

            let viewport_width = size.width.0 as f32;
            let viewport_height = size.height.0 as f32;
            let mut quad_cursor: u32 = 0;
            let mut path_tile_cursor = 0;
            for batch in scene.batches() {
                // Quad shaders assign each quad its own depth.
                // In every other batch type, the depth is fixed to the position of the quad cursor.
                let (minimum_depth, maximum_depth) = if matches!(&batch, PrimitiveBatch::Quads(_)) {
                    (0.0, 1.0)
                } else {
                    let depth = quad_depth(quad_cursor, depth_scale);
                    (depth, depth)
                };
                pass.set_viewport(
                    0.0,
                    0.0,
                    viewport_width,
                    viewport_height,
                    minimum_depth,
                    maximum_depth,
                );

                match batch {
                    PrimitiveBatch::Quads(range) => {
                        quad_cursor += range.len() as u32;
                        self.draw_instances(
                            &instance_bindings.quads,
                            &self.resources().pipelines.quads,
                            instance_range(range),
                            &mut pass,
                        )
                    }
                    PrimitiveBatch::Shadows(range) => self.draw_instances(
                        &instance_bindings.shadows,
                        &self.resources().pipelines.shadows,
                        instance_range(range),
                        &mut pass,
                    ),
                    PrimitiveBatch::Paths(range) => {
                        let tiles_start = path_tile_cursor;
                        path_tile_cursor += scene.paths[range]
                            .iter()
                            .map(PaintedPath::tile_count)
                            .sum::<usize>();
                        self.draw_instances(
                            &instance_bindings.path_tiles.tiles,
                            &self.resources().pipelines.path_tiles,
                            instance_range(tiles_start..path_tile_cursor),
                            &mut pass,
                        )
                    }
                    PrimitiveBatch::Underlines(range) => self.draw_instances(
                        &instance_bindings.underlines,
                        &self.resources().pipelines.underlines,
                        instance_range(range),
                        &mut pass,
                    ),
                    PrimitiveBatch::MonochromeSprites { texture_id, range } => {
                        self.draw_sprites(
                            &instance_bindings.monochrome_sprites,
                            texture_id,
                            &self.resources().pipelines.mono_sprites,
                            instance_range(range),
                            &mut pass,
                        )?;
                    }
                    PrimitiveBatch::SubpixelSprites { texture_id, range } => {
                        let resources = self.resources();
                        self.draw_sprites(
                            &instance_bindings.subpixel_sprites,
                            texture_id,
                            resources
                                .pipelines
                                .subpixel_sprites
                                .as_ref()
                                .unwrap_or(&resources.pipelines.mono_sprites),
                            instance_range(range),
                            &mut pass,
                        )?;
                    }
                    PrimitiveBatch::PolychromeSprites { texture_id, range } => {
                        self.draw_sprites(
                            &instance_bindings.polychrome_sprites,
                            texture_id,
                            &self.resources().pipelines.poly_sprites,
                            instance_range(range),
                            &mut pass,
                        )?;
                    }
                    PrimitiveBatch::Surfaces(range) => {
                        let custom = scene.surfaces[range]
                            .iter()
                            .filter_map(|surface| Some((surface, as_wgpu_surface(surface)?)));
                        let mut custom = custom.peekable();
                        if custom.peek().is_none() {
                            continue;
                        }
                        end_main_pass(pass, queries.as_deref_mut());
                        for (surface, content) in custom {
                            let resources = self.resources();
                            content.draw(WgpuSurfaceFrame {
                                device: &resources.device,
                                device_generation: resources.device_generation,
                                queue: &resources.queue,
                                encoder: &mut encoder,
                                target: frame_view,
                                target_format: self.target_format,
                                target_size: size,
                                bounds: surface.bounds,
                                content_mask: surface.content_mask.bounds,
                            });
                        }
                        pass = begin_main_pass(
                            &mut encoder,
                            frame_view,
                            depth_view,
                            wgpu::LoadOp::Load,
                            &self.resources().globals_bind_group,
                            queries.as_deref_mut(),
                        );
                    }
                    PrimitiveBatch::NativeViews(range) => self.draw_instances(
                        &instance_bindings.native_views,
                        &self.resources().pipelines.native_views,
                        instance_range(range),
                        &mut pass,
                    ),
                }
            }
            end_main_pass(pass, queries);
        }

        record_after(&mut encoder);
        self.resources()
            .queue
            .submit(std::iter::once(encoder.finish()));
        Ok(())
    }

    fn ensure_depth_texture(&mut self, size: Size<DevicePixels>) {
        let width = size.width.0 as u32;
        let height = size.height.0 as u32;
        if let Some(depth_texture) = &self.depth_texture
            && depth_texture.texture.width() == width
            && depth_texture.texture.height() == height
        {
            return;
        }
        let usage = if self.transient_attachments {
            wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TRANSIENT_ATTACHMENT
        } else {
            wgpu::TextureUsages::RENDER_ATTACHMENT
        };
        let texture = self
            .resources()
            .device
            .create_texture(&wgpu::TextureDescriptor {
                label: Some("depth_texture"),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: DEPTH_FORMAT,
                usage,
                view_formats: &[],
                texture_binding_view_dimension: None,
            });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        self.depth_texture = Some(DepthTexture { texture, view });
    }

    fn write_instances(
        &mut self,
        scene: &Scene,
        instance_offset: &mut u64,
    ) -> Result<InstanceBindings> {
        Ok(InstanceBindings {
            quads: self.write_instance_binding(
                "quads_bind_group",
                instance_offset,
                &scene.quads,
            )?,
            shadows: self.write_instance_binding(
                "shadows_bind_group",
                instance_offset,
                &scene.shadows,
            )?,
            path_tiles: self.write_path_tiles(scene, instance_offset)?,
            underlines: self.write_instance_binding(
                "underlines_bind_group",
                instance_offset,
                &scene.underlines,
            )?,
            monochrome_sprites: self.write_instance_binding(
                "monochrome_sprites_bind_group",
                instance_offset,
                &scene.monochrome_sprites,
            )?,
            subpixel_sprites: self.write_instance_binding(
                "subpixel_sprites_bind_group",
                instance_offset,
                &scene.subpixel_sprites,
            )?,
            polychrome_sprites: self.write_instance_binding(
                "polychrome_sprites_bind_group",
                instance_offset,
                &scene.polychrome_sprites,
            )?,
            native_views: self.write_instance_binding(
                "native_views_bind_group",
                instance_offset,
                &native_view_instances(scene),
            )?,
        })
    }

    fn create_texture_bind_group(
        &self,
        label: &str,
        texture_view: &wgpu::TextureView,
    ) -> wgpu::BindGroup {
        let resources = self.resources();
        resources
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some(label),
                layout: &resources.bind_group_layouts.texture,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(texture_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(&resources.atlas_sampler),
                    },
                ],
            })
    }

    fn prepare_texture_bind_groups(&mut self, scene: &Scene) {
        let mut texture_ids = SmallVec::<[AtlasTextureId; 8]>::new();
        for batch in scene.batches() {
            let texture_id = match batch {
                PrimitiveBatch::MonochromeSprites { texture_id, .. }
                | PrimitiveBatch::SubpixelSprites { texture_id, .. }
                | PrimitiveBatch::PolychromeSprites { texture_id, .. } => texture_id,
                _ => continue,
            };
            if !texture_ids.contains(&texture_id) {
                texture_ids.push(texture_id);
            }
        }

        self.resources_mut()
            .atlas_texture_bind_groups
            .retain(|texture_id, _| texture_ids.contains(texture_id));

        for texture_id in texture_ids {
            let Some(texture_info) = self.atlas.get_texture_info(texture_id) else {
                self.resources_mut()
                    .atlas_texture_bind_groups
                    .remove(&texture_id);
                continue;
            };
            let is_current = self
                .resources()
                .atlas_texture_bind_groups
                .get(&texture_id)
                .is_some_and(|cached| cached.texture_generation == texture_info.generation);
            if is_current {
                continue;
            }

            let bind_group =
                self.create_texture_bind_group("atlas_texture_bind_group", &texture_info.view);
            self.resources_mut().atlas_texture_bind_groups.insert(
                texture_id,
                CachedTextureBindGroup {
                    texture_generation: texture_info.generation,
                    bind_group,
                },
            );
        }
    }

    fn draw_instances(
        &self,
        instances: &InstanceBinding,
        pipeline: &wgpu::RenderPipeline,
        range: Range<u32>,
        pass: &mut wgpu::RenderPass<'_>,
    ) {
        if range.is_empty() {
            return;
        }
        pass.set_pipeline(pipeline);
        pass.set_bind_group(1, &instances.bind_group, &[]);
        pass.draw(
            0..4,
            instances.first_instance + range.start..instances.first_instance + range.end,
        );
    }

    fn draw_sprites(
        &self,
        sprite_instances: &InstanceBinding,
        texture_id: AtlasTextureId,
        pipeline: &wgpu::RenderPipeline,
        range: Range<u32>,
        pass: &mut wgpu::RenderPass<'_>,
    ) -> Result<()> {
        if range.is_empty() {
            return Ok(());
        }
        let resources = self.resources();
        // The atlas has released this texture; the batch belongs to a stale
        // paint that will be replaced once its view re-renders.
        let Some(texture) = resources.atlas_texture_bind_groups.get(&texture_id) else {
            return Ok(());
        };
        pass.set_pipeline(pipeline);
        pass.set_bind_group(1, &sprite_instances.bind_group, &[]);
        pass.set_bind_group(2, &texture.bind_group, &[]);
        pass.draw(
            0..4,
            sprite_instances.first_instance + range.start
                ..sprite_instances.first_instance + range.end,
        );
        Ok(())
    }

    unsafe fn instance_bytes<T>(instances: &[T]) -> &[u8] {
        unsafe {
            std::slice::from_raw_parts(
                instances.as_ptr() as *const u8,
                std::mem::size_of_val(instances),
            )
        }
    }

    /// The alignment of an allocation of `byte_len` bytes of `stride`-sized
    /// records, and the bytes it takes up from that aligned offset.
    fn instance_allocation_layout(&self, stride: u64, byte_len: u64) -> (u64, u64) {
        // wgpu rejects zero-sized bindings, so empty primitive arrays still
        // reserve the 16-byte minimum.
        let size = byte_len.max(16);
        if self.uses_texture_instance_data {
            // The texture transport has no binding offset: the shader indexes
            // the instance texture absolutely, so each allocation must start on
            // a whole instance (a stride multiple) and a whole texel, and must
            // end on a texel boundary so the zero padding of its final partial
            // texel cannot overlap the next allocation.
            (
                least_common_multiple(self.instance_data_alignment, stride),
                size.next_multiple_of(INSTANCE_TEXTURE_TEXEL_SIZE),
            )
        } else {
            (self.instance_data_alignment.max(1), size)
        }
    }

    /// The most space `instances` can take up, including alignment padding.
    fn instance_allocation_bound<T>(&self, instances: &[T]) -> u64 {
        let stride = (std::mem::size_of::<T>() as u64).max(1);
        let (alignment, allocation_size) =
            self.instance_allocation_layout(stride, std::mem::size_of_val(instances) as u64);
        alignment + allocation_size
    }

    /// Grows the instance data up front if `size` more bytes won't fit, so the
    /// allocations that follow land in the same buffer or texture.
    fn reserve_instance_data(&mut self, instance_offset: &mut u64, size: u64) -> Result<()> {
        if *instance_offset + size > self.instance_data_capacity {
            self.grow_instance_data(size)?;
            *instance_offset = 0;
        }
        Ok(())
    }

    fn write_instance_data<T>(
        &mut self,
        instance_offset: &mut u64,
        instances: &[T],
    ) -> Result<InstanceAllocation> {
        let data = unsafe { Self::instance_bytes(instances) };
        let stride = (std::mem::size_of::<T>() as u64).max(1);
        let (alignment, allocation_size) =
            self.instance_allocation_layout(stride, data.len() as u64);
        let mut offset = (*instance_offset).next_multiple_of(alignment);
        if offset + allocation_size > self.instance_data_capacity {
            self.grow_instance_data(allocation_size)?;
            offset = 0;
        }
        *instance_offset = offset + allocation_size;

        let first_instance = if self.uses_texture_instance_data {
            u32::try_from(offset / stride).context("instance index exceeds u32 range")?
        } else {
            0
        };

        let resources = self.resources();
        if !data.is_empty() {
            match &resources.instance_data {
                InstanceData::Storage(buffer) => resources.queue.write_buffer(buffer, offset, data),
                InstanceData::Texture { .. } => {
                    Self::write_instance_texture(resources, offset, data)
                }
            }
        }
        Ok(InstanceAllocation {
            offset,
            size: (data.len() as u64).max(16),
            first_instance,
        })
    }

    fn instance_binding_resource(
        &self,
        allocation: &InstanceAllocation,
    ) -> wgpu::BindingResource<'_> {
        match &self.resources().instance_data {
            InstanceData::Storage(buffer) => wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                buffer,
                offset: allocation.offset,
                size: NonZeroU64::new(allocation.size),
            }),
            InstanceData::Texture { view, .. } => wgpu::BindingResource::TextureView(view),
        }
    }

    fn write_instance_binding<T>(
        &mut self,
        label: &str,
        instance_offset: &mut u64,
        instances: &[T],
    ) -> Result<InstanceBinding> {
        let allocation = self.write_instance_data(instance_offset, instances)?;
        let resources = self.resources();
        let bind_group = resources
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some(label),
                layout: &resources.bind_group_layouts.instances,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: self.instance_binding_resource(&allocation),
                }],
            });
        Ok(InstanceBinding {
            bind_group,
            first_instance: allocation.first_instance,
        })
    }

    fn write_path_tiles(
        &mut self,
        scene: &Scene,
        instance_offset: &mut u64,
    ) -> Result<PathTileBinding> {
        let mut paint_data = Vec::with_capacity(scene.paths.len());
        let mut curve_data = Vec::new();
        let mut tile_data = Vec::new();
        for path in &scene.paths {
            path.append_to(&mut paint_data, &mut curve_data, &mut tile_data);
        }

        // All three arrays are bound together, so they must not be split by a
        // grow partway through.
        let reserved = self.instance_allocation_bound(&paint_data)
            + self.instance_allocation_bound(&curve_data)
            + self.instance_allocation_bound(&tile_data);
        self.reserve_instance_data(instance_offset, reserved)?;

        let paints = self.write_instance_data(instance_offset, &paint_data)?;
        let curves = self.write_instance_data(instance_offset, &curve_data)?;
        let tiles = self.write_instance_data(instance_offset, &tile_data)?;

        let resources = self.resources();
        let bind_group = if self.uses_texture_instance_data {
            resources
                .device
                .create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("path_tiles_bind_group"),
                    layout: &resources.bind_group_layouts.path_tiles,
                    entries: &[wgpu::BindGroupEntry {
                        binding: 0,
                        resource: self.instance_binding_resource(&tiles),
                    }],
                })
        } else {
            resources
                .device
                .create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("path_tiles_bind_group"),
                    layout: &resources.bind_group_layouts.path_tiles,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: self.instance_binding_resource(&tiles),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: self.instance_binding_resource(&curves),
                        },
                        wgpu::BindGroupEntry {
                            binding: 2,
                            resource: self.instance_binding_resource(&paints),
                        },
                    ],
                })
        };
        Ok(PathTileBinding {
            tiles: InstanceBinding {
                bind_group,
                first_instance: tiles.first_instance,
            },
            paint_base: paints.first_instance,
            curve_base: curves.first_instance,
        })
    }

    fn write_instance_texture(resources: &WgpuResources, offset: u64, data: &[u8]) {
        let InstanceData::Texture {
            texture,
            width,
            height,
            ..
        } = &resources.instance_data
        else {
            return;
        };
        let mut byte_offset = 0usize;
        let mut texel_offset = offset / INSTANCE_TEXTURE_TEXEL_SIZE;
        while byte_offset < data.len() {
            let x = (texel_offset % u64::from(*width)) as u32;
            let y = (texel_offset / u64::from(*width)) as u32;
            if y >= *height {
                // The capacity check in write_instance_binding should make this
                // unreachable. Truncating silently would leave stale bytes in the
                // texture and draw garbage for the remaining instances.
                debug_assert!(
                    false,
                    "instance texture write out of bounds: row {y} >= height {}",
                    *height
                );
                log::error!(
                    "instance texture write out of bounds; dropping {} bytes of instance data",
                    data.len() - byte_offset
                );
                return;
            }
            let available_texels = u64::from(*width - x);
            let remaining_bytes = data.len() - byte_offset;
            let complete_texels = remaining_bytes as u64 / INSTANCE_TEXTURE_TEXEL_SIZE;
            let texels = complete_texels.min(available_texels);
            if texels > 0 {
                let byte_count = (texels * INSTANCE_TEXTURE_TEXEL_SIZE) as usize;
                resources.queue.write_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture,
                        mip_level: 0,
                        origin: wgpu::Origin3d { x, y, z: 0 },
                        aspect: wgpu::TextureAspect::All,
                    },
                    &data[byte_offset..byte_offset + byte_count],
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(byte_count as u32),
                        rows_per_image: None,
                    },
                    wgpu::Extent3d {
                        width: texels as u32,
                        height: 1,
                        depth_or_array_layers: 1,
                    },
                );
                byte_offset += byte_count;
                texel_offset += texels;
                continue;
            }

            let mut final_texel = [0; INSTANCE_TEXTURE_TEXEL_SIZE as usize];
            final_texel[..remaining_bytes].copy_from_slice(&data[byte_offset..]);
            resources.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d { x, y, z: 0 },
                    aspect: wgpu::TextureAspect::All,
                },
                &final_texel,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(INSTANCE_TEXTURE_TEXEL_SIZE as u32),
                    rows_per_image: None,
                },
                wgpu::Extent3d {
                    width: 1,
                    height: 1,
                    depth_or_array_layers: 1,
                },
            );
            break;
        }
    }

    fn grow_instance_data(&mut self, required: u64) -> Result<()> {
        let capacity = (self.instance_data_capacity * 2)
            .max(required.next_power_of_two())
            .min(self.max_instance_data_size);
        anyhow::ensure!(
            capacity >= required,
            "instance data needs {required} bytes, above the maximum of {}",
            self.max_instance_data_size
        );
        anyhow::ensure!(
            capacity > self.instance_data_capacity,
            "frame instance data exceeds the {}-byte maximum",
            self.max_instance_data_size
        );
        log::debug!(
            "instance data grown from {} to {capacity}",
            self.instance_data_capacity
        );
        // Bind groups created earlier in the frame keep the previous buffer or
        // texture alive, so allocations written before the grow remain valid;
        // only subsequent writes land in the new allocation.
        let uses_texture_instance_data = self.uses_texture_instance_data;
        let resources = self.resources_mut();
        if uses_texture_instance_data {
            let max_texture_dimension = resources.device.limits().max_texture_dimension_2d;
            let (instance_data, actual_capacity) =
                Self::create_instance_texture(&resources.device, capacity, max_texture_dimension);
            resources.instance_data = instance_data;
            self.instance_data_capacity = actual_capacity;
        } else {
            resources.instance_data =
                InstanceData::Storage(resources.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("instance_buffer"),
                    size: capacity,
                    usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                }));
            self.instance_data_capacity = capacity;
        }
        Ok(())
    }
}

impl WgpuRenderer {
    /// Mark the surface as unconfigured so rendering is skipped until a new
    /// surface is provided via [`replace_surface`](Self::replace_surface).
    ///
    /// This does **not** drop the renderer — the device, queue, atlas, and
    /// pipelines stay alive.  Use this when the native window is destroyed
    /// (e.g. Android `TerminateWindow`) but you intend to re-create the
    /// surface later without losing cached atlas textures.
    pub fn unconfigure_surface(&mut self) {
        self.state = match std::mem::replace(&mut self.state, RendererState::Released) {
            RendererState::Ready { gpu, surface } => {
                drop(surface);
                RendererState::Unconfigured { gpu }
            }
            state @ (RendererState::Unconfigured { .. }
            | RendererState::Lost
            | RendererState::Released) => state,
        };
    }

    /// Replace the wgpu surface with a new one (e.g. after Android destroys
    /// and recreates the native window).  Keeps the device, queue, atlas, and
    /// all pipelines intact so cached `AtlasTextureId`s remain valid.
    ///
    /// The `instance` **must** be the same [`wgpu::Instance`] that was used to
    /// create the adapter and device (i.e. from the [`WgpuContext`]).  Using a
    /// different instance will cause a "Device does not exist" panic because
    /// the wgpu device is bound to its originating instance.
    #[cfg(not(target_family = "wasm"))]
    pub fn replace_surface<W>(
        &mut self,
        window: &W,
        mut config: WgpuSurfaceConfig,
        instance: &wgpu::Instance,
    ) -> anyhow::Result<()>
    where
        W: HasWindowHandle + HasDisplayHandle + std::fmt::Debug + Send + Sync + Clone + 'static,
    {
        // The surface keeps its present mode when the config asks for none.
        config.preferred_present_mode = config
            .preferred_present_mode
            .or(self.config.preferred_present_mode);
        // A recovery makes the surface from the config and the window, so they stay also
        // when the GPU is lost.
        self.config = config;
        self.source = Box::new(WindowSource(window.clone()));
        let surface = self.source.create_surface(instance)?;
        let present_modes = {
            let gpu_context = self.context.as_ref().map(|context| context.borrow());
            let Some(context) = gpu_context.as_ref().and_then(|context| context.as_ref()) else {
                anyhow::bail!("Cannot replace the surface: the renderer has no GPU context")
            };
            surface.get_capabilities(&context.adapter).present_modes
        };

        let mut gpu = match std::mem::replace(&mut self.state, RendererState::Released) {
            RendererState::Ready {
                gpu,
                surface: old_surface,
            } => {
                drop(old_surface);
                gpu
            }
            RendererState::Unconfigured { gpu } => gpu,
            state @ (RendererState::Lost | RendererState::Released) => {
                self.state = state;
                anyhow::bail!("Cannot replace the surface: GPU resources have been released")
            }
        };
        gpu.set_size(self.config.size);
        gpu.set_alpha_mode(self.config.transparent);
        gpu.surface_config.present_mode =
            present_mode(&present_modes, self.config.preferred_present_mode);
        surface.configure(&gpu.core.resources.device, &gpu.surface_config);
        self.set_ready(surface, gpu);

        Ok(())
    }

    pub fn destroy(&mut self) {
        // Release surface-bound GPU resources eagerly so the underlying native
        // window can be destroyed before the renderer itself is dropped.
        self.state = RendererState::Released;
    }

    /// Returns true if the GPU device was lost and recovery is needed.
    pub fn device_lost(&self) -> bool {
        match &self.state {
            RendererState::Ready { gpu, .. } | RendererState::Unconfigured { gpu } => {
                gpu.core.errors.device_lost()
            }
            RendererState::Lost => true,
            RendererState::Released => false,
        }
    }

    /// The GPU error that stays after the renderer dropped its GPU caches to recover.
    /// The errors of the device that the renderer shares with other windows count.
    pub fn gpu_failure(&self) -> Option<GpuFailure> {
        self.frame_failures.failure()
    }

    /// Tells whether the next frame must build the scene again, and clears the flag.
    pub fn take_force_render(&mut self) -> bool {
        std::mem::take(&mut self.force_render)
    }

    /// Makes the GPU objects of the renderer for a new device, when a try is due. A
    /// window adopts the device that another window made. A try that fails counts as a
    /// failed frame.
    #[cfg(not(target_family = "wasm"))]
    fn recover(&mut self) {
        self.force_render = true;
        // Drop the old resources to release the device and its GPU memory.
        self.state = RendererState::Lost;
        let gpu_context = Rc::clone(self.context.as_ref().expect("recover requires gpu_context"));
        let needs_new_context = gpu_context
            .borrow()
            .as_ref()
            .is_none_or(|ctx| ctx.device_lost());
        let now = Instant::now();
        if needs_new_context && !self.device_retry.due(now) {
            return;
        }
        match self.recreate(&gpu_context, needs_new_context) {
            Ok(()) => {
                self.device_retry = DeviceRetry::default();
                log::info!("GPU recovery complete");
            }
            Err(error) => {
                self.device_retry.failed(now);
                log::warn!("GPU recovery failed, will retry: {error:#}");
                let error = format!("GPU recovery failed: {error:#}");
                self.frame_failures.check(Some(error));
            }
        }
    }

    /// Makes the GPU objects of the renderer, and a new context first when
    /// `needs_new_context`. The settings of the renderer and its count of failed frames
    /// stay.
    #[cfg(not(target_family = "wasm"))]
    fn recreate(
        &mut self,
        gpu_context: &GpuContext,
        needs_new_context: bool,
    ) -> anyhow::Result<()> {
        let surface = if needs_new_context {
            log::warn!("GPU device lost, recreating context...");
            *gpu_context.borrow_mut() = None;
            let reject_software = !self.device_retry.admits_software();
            let (new_context, surface) = create_context_and_surface(
                &*self.source,
                self.compositor_gpu,
                &self.config,
                reject_software,
            )?;
            *gpu_context.borrow_mut() = Some(new_context);
            surface
        } else {
            let ctx_ref = gpu_context.borrow();
            let instance = &ctx_ref.as_ref().expect("context should exist").instance;
            self.source.create_surface(instance)?
        };

        let ctx_ref = gpu_context.borrow();
        let context = ctx_ref.as_ref().expect("context should exist");
        self.atlas.handle_device_lost(context);
        let gpu = WindowGpu::new(
            context,
            &surface,
            &self.config,
            self.color_space,
            needs_new_context,
            &self.atlas,
        )?;
        self.set_ready(surface, gpu);
        Ok(())
    }

    /// Draws to a new surface. An error of the frames on the old surface is dropped.
    #[cfg(not(target_family = "wasm"))]
    fn set_ready(&mut self, surface: wgpu::Surface<'static>, gpu: WindowGpu) {
        self.state = RendererState::Ready { surface, gpu };
        self.last_frame_error = None;
    }
}

#[cfg(any(test, headless_renderer))]
pub struct WgpuHeadlessRenderer {
    core: WgpuRendererCore,
    text: TextRendering,
    /// `None` when the device supports neither timestamp nor pipeline statistics queries.
    #[cfg(feature = "bench-support")]
    gpu_frame_profiler: Option<GpuFrameProfiler>,
}

/// Measures frames submitted by `render_scene` with GPU queries: a start and end
/// timestamp and the vertex and fragment shader invocations of each render pass,
/// summed per frame.
///
/// Query sets are added as frames are submitted, so rendering never waits on the
/// GPU; all pending queries are resolved and read back when stats are taken.
#[cfg(all(not(target_family = "wasm"), feature = "bench-support"))]
struct GpuFrameProfiler {
    device: wgpu::Device,
    nanoseconds_per_tick: f64,
    /// `None` when the device doesn't support timestamp queries.
    timestamps: Option<QueryPool>,
    /// `None` when the device doesn't support pipeline statistics queries.
    pass_statistics: Option<QueryPool>,
    /// How many render passes each pending frame recorded.
    passes_per_frame: Vec<u32>,
}

#[cfg(all(not(target_family = "wasm"), feature = "bench-support"))]
impl GpuFrameProfiler {
    /// Results are written in flag declaration order: vertex, then fragment.
    const PASS_STATISTICS: wgpu::PipelineStatisticsTypes =
        wgpu::PipelineStatisticsTypes::VERTEX_SHADER_INVOCATIONS
            .union(wgpu::PipelineStatisticsTypes::FRAGMENT_SHADER_INVOCATIONS);

    fn new(device: &wgpu::Device, queue: &wgpu::Queue) -> Option<Self> {
        let features = device.features();
        let nanoseconds_per_tick = f64::from(queue.get_timestamp_period());
        let timestamps = (features.contains(wgpu::Features::TIMESTAMP_QUERY)
            && nanoseconds_per_tick > 0.0
            && nanoseconds_per_tick.is_finite())
        .then(|| QueryPool::new(wgpu::QueryType::Timestamp));
        let pass_statistics = features
            .contains(wgpu::Features::PIPELINE_STATISTICS_QUERY)
            .then(|| QueryPool::new(wgpu::QueryType::PipelineStatistics(Self::PASS_STATISTICS)));
        if timestamps.is_none() && pass_statistics.is_none() {
            return None;
        }
        Some(Self {
            device: device.clone(),
            nanoseconds_per_tick,
            timestamps,
            pass_statistics,
            passes_per_frame: Vec::new(),
        })
    }

    fn take_stats(&mut self, queue: &wgpu::Queue) -> anyhow::Result<gpui::GpuStats> {
        let mut stats = gpui::GpuStats::default();
        let passes_per_frame = std::mem::take(&mut self.passes_per_frame);
        if let Some(timestamps) = &mut self.timestamps {
            let values = timestamps.read(&self.device, queue)?;
            let mut passes = values.chunks_exact(2);
            for pass_count in &passes_per_frame {
                let ticks: u64 = passes
                    .by_ref()
                    .take(*pass_count as usize)
                    .map(|pass| pass[1].saturating_sub(pass[0]))
                    .sum();
                stats.frame_times.push(std::time::Duration::from_nanos(
                    (ticks as f64 * self.nanoseconds_per_tick) as u64,
                ));
            }
        }
        if let Some(pass_statistics) = &mut self.pass_statistics {
            let values = pass_statistics.read(&self.device, queue)?;
            let mut passes = values.chunks_exact(2);
            for pass_count in &passes_per_frame {
                let (vertex, fragment) = passes
                    .by_ref()
                    .take(*pass_count as usize)
                    .fold((0, 0), |(vertex, fragment), pass| {
                        (vertex + pass[0], fragment + pass[1])
                    });
                stats.vertex_shader_invocations.push(vertex);
                stats.fragment_shader_invocations.push(fragment);
            }
        }
        Ok(stats)
    }
}

#[cfg(all(not(target_family = "wasm"), feature = "bench-support"))]
impl FrameQueries for GpuFrameProfiler {
    fn timestamp_writes(&mut self) -> Option<wgpu::RenderPassTimestampWrites<'_>> {
        if let Some(passes) = self.passes_per_frame.last_mut() {
            *passes += 1;
        }
        let timestamps = self.timestamps.as_mut()?;
        let (query_set, start_index) = timestamps.reserve(&self.device, 2);
        Some(wgpu::RenderPassTimestampWrites {
            query_set,
            beginning_of_pass_write_index: Some(start_index),
            end_of_pass_write_index: Some(start_index + 1),
        })
    }

    fn pass_began(&mut self, pass: &mut wgpu::RenderPass<'_>) {
        if let Some(pass_statistics) = &mut self.pass_statistics {
            let (query_set, query_index) = pass_statistics.reserve(&self.device, 1);
            pass.begin_pipeline_statistics_query(query_set, query_index);
        }
    }

    fn pass_ending(&mut self, pass: &mut wgpu::RenderPass<'_>) {
        if self.pass_statistics.is_some() {
            pass.end_pipeline_statistics_query();
        }
    }
}

/// Query sets of one type, filled in order and read back all at once.
#[cfg(all(not(target_family = "wasm"), feature = "bench-support"))]
struct QueryPool {
    ty: wgpu::QueryType,
    sets: Vec<wgpu::QuerySet>,
    reserved: u32,
}

#[cfg(all(not(target_family = "wasm"), feature = "bench-support"))]
impl QueryPool {
    const QUERIES_PER_SET: u32 = wgpu::QUERY_SET_MAX_QUERIES;

    fn new(ty: wgpu::QueryType) -> Self {
        Self {
            ty,
            sets: Vec::new(),
            reserved: 0,
        }
    }

    /// Reserves `count` consecutive queries in one query set, returning the set and
    /// the first query's index. `count` must divide `QUERIES_PER_SET`.
    fn reserve(&mut self, device: &wgpu::Device, count: u32) -> (&wgpu::QuerySet, u32) {
        debug_assert_eq!(Self::QUERIES_PER_SET % count, 0);
        let set_index = (self.reserved / Self::QUERIES_PER_SET) as usize;
        if set_index == self.sets.len() {
            self.sets
                .push(device.create_query_set(&wgpu::QuerySetDescriptor {
                    label: Some("gpu_frame_profiler_queries"),
                    ty: self.ty,
                    count: Self::QUERIES_PER_SET,
                }));
        }
        let query_index = self.reserved % Self::QUERIES_PER_SET;
        self.reserved += count;
        (&self.sets[set_index], query_index)
    }

    /// Waits for every query reserved since the last call and returns their
    /// values in reservation order.
    fn read(&mut self, device: &wgpu::Device, queue: &wgpu::Queue) -> anyhow::Result<Vec<u64>> {
        let reserved = std::mem::take(&mut self.reserved);
        if reserved == 0 {
            return Ok(Vec::new());
        }
        let values_per_query = match self.ty {
            wgpu::QueryType::PipelineStatistics(types) => types.bits().count_ones(),
            _ => 1,
        };
        let bytes_per_query = u64::from(values_per_query) * std::mem::size_of::<u64>() as u64;
        let size = u64::from(reserved) * bytes_per_query;
        let resolve_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("gpu_frame_profiler_resolve"),
            size,
            usage: wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let readback_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("gpu_frame_profiler_readback"),
            size,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("gpu_frame_profiler_encoder"),
        });
        let mut remaining = reserved;
        for (index, query_set) in self.sets.iter().enumerate() {
            if remaining == 0 {
                break;
            }
            let queries = remaining.min(Self::QUERIES_PER_SET);
            let offset = index as u64 * u64::from(Self::QUERIES_PER_SET) * bytes_per_query;
            encoder.resolve_query_set(query_set, 0..queries, &resolve_buffer, offset);
            remaining -= queries;
        }
        encoder.copy_buffer_to_buffer(&resolve_buffer, 0, &readback_buffer, 0, size);
        let submission = queue
            .submit(std::iter::once(encoder.finish()))
            .context("GPU frame query submission did not start")?;
        let (sender, receiver) = std::sync::mpsc::channel();
        readback_buffer
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| {
                sender.send(result).ok();
            });
        device
            .poll(wgpu::PollType::Wait {
                submission_index: Some(submission),
                timeout: Some(std::time::Duration::from_secs(30)),
            })
            .context("waiting for GPU frame queries")?;
        receiver
            .recv_timeout(std::time::Duration::from_secs(30))
            .context("receiving GPU frame queries")?
            .context("mapping GPU frame queries")?;
        let mapped = readback_buffer.slice(..).get_mapped_range()?;
        Ok(bytemuck::cast_slice(&mapped).to_vec())
    }
}

#[cfg(any(test, headless_renderer))]
impl WgpuHeadlessRenderer {
    const CLEAR_COLOR: wgpu::Color = wgpu::Color::BLACK;

    pub fn new() -> anyhow::Result<Self> {
        Self::with_context(WgpuContext::new_headless()?)
    }

    /// A renderer with a device of its own. Its GPU errors reach no other renderer.
    #[cfg(all(test, target_os = "linux"))]
    fn with_own_device() -> anyhow::Result<Self> {
        Self::with_context(WgpuContext::create_headless()?)
    }

    fn with_context(
        (context, target_format): (WgpuContext, wgpu::TextureFormat),
    ) -> anyhow::Result<Self> {
        #[cfg(feature = "bench-support")]
        let gpu_frame_profiler = GpuFrameProfiler::new(&context.device, &context.queue);
        let atlas = Arc::new(WgpuAtlas::from_context(&context));
        let core = WgpuRendererCore::new(
            &context,
            atlas,
            target_format,
            wgpu::CompositeAlphaMode::Opaque,
        );

        Ok(Self {
            core,
            text: TextRendering::from_env(),
            #[cfg(feature = "bench-support")]
            gpu_frame_profiler,
        })
    }

    fn check_gpu_errors(&mut self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.core.errors.device_lost(),
            "GPU device was lost during headless rendering"
        );
        if let Some(error) = self.core.observe_error() {
            anyhow::bail!("GPU error during headless rendering: {error}");
        }
        Ok(())
    }

    /// Renders to the offscreen target of `size`. `time_on_gpu` records the frame for
    /// `take_gpu_stats`.
    fn render(
        &mut self,
        scene: &Scene,
        size: Size<DevicePixels>,
        time_on_gpu: bool,
    ) -> anyhow::Result<()> {
        self.check_gpu_errors()?;
        #[cfg(feature = "bench-support")]
        let profiler = self.gpu_frame_profiler.as_mut().filter(|_| time_on_gpu);
        #[cfg(feature = "bench-support")]
        let recorded_frame = profiler.is_some();
        #[cfg(feature = "bench-support")]
        let queries = profiler.map(|profiler| {
            profiler.passes_per_frame.push(0);
            profiler as &mut (dyn FrameQueries + 'static)
        });
        #[cfg(not(feature = "bench-support"))]
        let queries = {
            _ = time_on_gpu;
            None
        };
        let text = &self.text;
        let result = self.core.with_offscreen_target(size, |core, target| {
            target.render(core, scene, text, Self::CLEAR_COLOR, queries)
        });
        #[cfg(feature = "bench-support")]
        if result.is_err() && recorded_frame {
            if let Some(profiler) = &mut self.gpu_frame_profiler {
                profiler.passes_per_frame.pop();
            }
        }
        result
    }
}

#[cfg(any(test, headless_renderer))]
impl gpui::PlatformHeadlessRenderer for WgpuHeadlessRenderer {
    fn render_scene_to_pending_image(
        &mut self,
        scene: &Scene,
        size: Size<DevicePixels>,
    ) -> anyhow::Result<gpui::PendingImage> {
        self.check_gpu_errors()?;
        self.core
            .render_to_pending_image(scene, &self.text, size, Self::CLEAR_COLOR)
    }

    fn draws_custom_surfaces(&self) -> bool {
        true
    }

    fn gpu_memory_reader(&self) -> Option<gpui::GpuMemoryReader> {
        self.core.gpu_memory.clone()
    }

    fn gpu_specs(&self) -> Option<GpuSpecs> {
        Some(crate::gpu_specs::of_adapter(&self.core.adapter_info))
    }

    fn render_scene(&mut self, scene: &Scene, size: Size<DevicePixels>) -> anyhow::Result<()> {
        self.render(scene, size, true)
    }

    fn sprite_atlas(&self) -> Arc<dyn gpui::PlatformAtlas> {
        self.core.atlas.clone()
    }

    #[cfg(feature = "bench-support")]
    fn take_gpu_stats(&mut self) -> anyhow::Result<gpui::GpuStats> {
        let Some(profiler) = &mut self.gpu_frame_profiler else {
            return Err(gpui::GpuStatsUnsupported.into());
        };
        let stats = profiler.take_stats(&self.core.resources.queue)?;
        self.check_gpu_errors()?;
        Ok(stats)
    }
}

/// GPU queries a benchmark records around each render pass of a frame.
trait FrameQueries {
    /// Called before each render pass begins, for the pass's timestamp writes.
    fn timestamp_writes(&mut self) -> Option<wgpu::RenderPassTimestampWrites<'_>>;

    /// Called right after each of the frame's render passes begins.
    fn pass_began(&mut self, pass: &mut wgpu::RenderPass<'_>);

    /// Called right before each of the frame's render passes ends.
    fn pass_ending(&mut self, pass: &mut wgpu::RenderPass<'_>);
}

fn instance_range(range: Range<usize>) -> Range<u32> {
    range.start as u32..range.end as u32
}

/// A native target that the renderer makes surfaces for.
#[cfg(not(target_family = "wasm"))]
pub(crate) trait SurfaceSource {
    /// The display handle for the instances that draw to the target.
    fn display(&self) -> Option<Box<dyn wgpu::wgt::WgpuHasDisplayHandle>>;

    fn create_surface(&self, instance: &wgpu::Instance) -> anyhow::Result<wgpu::Surface<'static>>;

    /// A copy for a renderer to keep, to make the surface of a new device.
    fn clone_box(&self) -> Box<dyn SurfaceSource>;
}

#[cfg(not(target_family = "wasm"))]
pub(crate) struct WindowSource<W>(pub(crate) W);

#[cfg(not(target_family = "wasm"))]
impl<W> SurfaceSource for WindowSource<W>
where
    W: HasWindowHandle + HasDisplayHandle + std::fmt::Debug + Send + Sync + Clone + 'static,
{
    fn display(&self) -> Option<Box<dyn wgpu::wgt::WgpuHasDisplayHandle>> {
        Some(Box::new(self.0.clone()))
    }

    fn create_surface(&self, instance: &wgpu::Instance) -> anyhow::Result<wgpu::Surface<'static>> {
        let window_handle = self
            .0
            .window_handle()
            .map_err(|e| anyhow::anyhow!("Failed to get window handle: {e}"))?;
        create_surface(instance, window_handle.as_raw())
    }

    fn clone_box(&self) -> Box<dyn SurfaceSource> {
        Box::new(Self(self.0.clone()))
    }
}

/// A `CAMetalLayer` that lives as long as the renderer. Each surface retains it.
#[cfg(target_vendor = "apple")]
#[derive(Clone, Copy)]
pub(crate) struct MetalLayerSource(pub(crate) std::ptr::NonNull<std::ffi::c_void>);

#[cfg(target_vendor = "apple")]
impl SurfaceSource for MetalLayerSource {
    fn display(&self) -> Option<Box<dyn wgpu::wgt::WgpuHasDisplayHandle>> {
        // A Metal surface needs no display handle.
        None
    }

    fn create_surface(&self, instance: &wgpu::Instance) -> anyhow::Result<wgpu::Surface<'static>> {
        let target = wgpu::SurfaceTargetUnsafe::CoreAnimationLayer(self.0.as_ptr());
        // SAFETY: the field is a live `CAMetalLayer`.
        unsafe { instance.create_surface_unsafe(target) }
            .map_err(|e| anyhow::anyhow!("Failed to create surface: {e}"))
    }

    fn clone_box(&self) -> Box<dyn SurfaceSource> {
        Box::new(*self)
    }
}

/// The preferred present mode when the surface supports it, or else `Fifo`, which every
/// surface supports.
pub(crate) fn present_mode(
    supported: &[wgpu::PresentMode],
    preferred: Option<wgpu::PresentMode>,
) -> wgpu::PresentMode {
    preferred
        .filter(|mode| supported.contains(mode))
        .unwrap_or(wgpu::PresentMode::Fifo)
}

/// Creates the context on the first group of backends with an adapter that can draw
/// to the window. The adapter that the user picks goes first, then the other GPUs,
/// then the software adapters, each kind across all groups. A DX12 adapter without
/// shader model 6.0 shows only in the group that compiles with FXC, and the group with
/// DXC before it shows the other GPUs and the software adapter of DX12. A pass tries
/// each adapter in the first group that lists it. It fails with
/// the error of a missing name only when no group has the adapter that
/// `WGPU_ADAPTER_NAME` names.
#[cfg(not(target_family = "wasm"))]
fn create_context_and_surface(
    source: &(impl SurfaceSource + ?Sized),
    compositor_gpu: Option<CompositorGpuHint>,
    config: &WgpuSurfaceConfig,
    reject_software: bool,
) -> Result<(WgpuContext, wgpu::Surface<'static>), ContextError> {
    let choice = AdapterChoice::of_window(compositor_gpu);
    let picked = choice.picks_any().then_some(AdapterKind::Picked);
    let software = (!reject_software).then_some(AdapterKind::Software);
    let kinds = [picked, Some(AdapterKind::Hardware), software];
    let mut missing_name = None;
    let mut last_error = None;
    for kind in kinds.into_iter().flatten() {
        let mut listed = std::collections::HashSet::new();
        for group in BackendGroup::of_windows() {
            let instance = WgpuContext::instance(source.display(), &group);
            let created = match source.create_surface(&instance) {
                Ok(surface) => time_startup_stage("wgpu-context", || {
                    WgpuContext::new(
                        instance,
                        &surface,
                        config,
                        compositor_gpu,
                        kind,
                        &mut listed,
                    )
                })
                .map(|context| (context, surface)),
                Err(error) => Err(choice.no_adapter_error(error)),
            };
            let error = match created {
                Ok(created) => return Ok(created),
                Err(error) => error,
            };
            log::info!("No {kind:?} adapter on {group} can draw to the window: {error}");
            match error {
                ContextError::NoAdapterNamed(name) => missing_name = Some(name),
                ContextError::Uncategorized(error) => last_error = Some(error),
            }
        }
    }
    Err(match (last_error, missing_name) {
        (Some(error), _) => ContextError::Uncategorized(error),
        (None, Some(name)) => ContextError::NoAdapterNamed(name),
        (None, None) => anyhow::anyhow!("No wgpu backends to try").into(),
    })
}

#[cfg(not(target_family = "wasm"))]
fn create_surface(
    instance: &wgpu::Instance,
    raw_window_handle: raw_window_handle::RawWindowHandle,
) -> anyhow::Result<wgpu::Surface<'static>> {
    // SAFETY: the window of the handle outlives the surface. The renderer holds the
    // surface, and the code that gives the renderer a window keeps the window alive as
    // long as the renderer.
    unsafe {
        instance
            .create_surface_unsafe(wgpu::SurfaceTargetUnsafe::RawHandle {
                // Fall back to the display handle already provided via InstanceDescriptor::display.
                raw_display_handle: None,
                raw_window_handle,
            })
            .map_err(|e| anyhow::anyhow!("Failed to create surface: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{
        BorderStyle, ColorSpace, ContentMask, Corners, Edges, Hsla, MonochromeSprite, PathCurve,
        PathPaint, PathTile, Point, PolychromeSprite, Quad, Shadow, Size, SubpixelSprite,
        Underline, linear_color_stop, linear_gradient,
    };
    #[cfg(target_os = "linux")]
    use gpui::{DevicePixels, PlatformHeadlessRenderer, Scene};

    #[cfg(target_os = "linux")]
    fn device_size(width: i32, height: i32) -> Size<DevicePixels> {
        Size {
            width: DevicePixels(width),
            height: DevicePixels(height),
        }
    }

    #[cfg(target_os = "linux")]
    fn solid_quad(x: f32, y: f32, width: f32, height: f32, color: Hsla) -> Quad {
        let bounds = Bounds {
            origin: Point {
                x: x.into(),
                y: y.into(),
            },
            size: Size {
                width: width.into(),
                height: height.into(),
            },
        };
        Quad {
            order: 0,
            border_style: BorderStyle::Solid,
            bounds,
            content_mask: ContentMask { bounds },
            background: color.into(),
            border_color: color,
            corner_radii: Corners::default(),
            border_widths: Edges::default(),
        }
    }

    /// Channels are compared with a small tolerance so the assertions hold across
    /// drivers without pinning exact rasterizer output.
    #[cfg(target_os = "linux")]
    fn assert_pixel(image: &image::RgbaImage, x: u32, y: u32, expected: [u8; 4]) {
        let actual = image.get_pixel(x, y).0;
        assert!(
            actual
                .iter()
                .zip(expected)
                .all(|(actual, expected)| actual.abs_diff(expected) <= 3),
            "pixel ({x}, {y}) was {actual:?}, expected {expected:?}"
        );
    }

    #[cfg(target_os = "linux")]
    const RED: [u8; 4] = [255, 0, 0, 255];
    #[cfg(target_os = "linux")]
    const BLUE: [u8; 4] = [0, 0, 255, 255];
    #[cfg(target_os = "linux")]
    const BLACK: [u8; 4] = [0, 0, 0, 255];

    #[test]
    fn headless_renderer_tells_its_gpu_and_its_memory() -> anyhow::Result<()> {
        use gpui::PlatformHeadlessRenderer as _;
        let mut renderer = WgpuHeadlessRenderer::new()?;
        let size = Size {
            width: gpui::DevicePixels(64),
            height: gpui::DevicePixels(64),
        };
        renderer.render_scene_to_image(&gpui::Scene::default(), size)?;
        let specs = renderer.gpu_specs().expect("the renderer has a GPU");
        assert!(!specs.device_name.is_empty(), "{specs:?}");
        assert!(specs.api.is_some(), "{specs:?}");
        let Some(reader) = renderer.gpu_memory_reader() else {
            // Dx12 and Metal tell the memory of each adapter. On Linux, Vulkan tells the
            // memory of each adapter on a PCI bus.
            let info = &renderer.core.adapter_info;
            let tells_memory = match info.backend {
                wgpu::Backend::Dx12 | wgpu::Backend::Metal => true,
                wgpu::Backend::Vulkan => {
                    cfg!(target_os = "linux") && !info.device_pci_bus_id.is_empty()
                }
                _ => false,
            };
            assert!(!tells_memory, "{info:?}");
            return Ok(());
        };
        let memory = reader.read().expect("the driver tells the memory");
        assert!(memory.used > 0, "{memory:?}");
        assert!(
            memory.budget.is_none_or(|budget| budget >= memory.used),
            "{memory:?}"
        );
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn headless_renderer_draws_quads_with_distinct_colors() -> anyhow::Result<()> {
        let mut renderer = WgpuHeadlessRenderer::new()?;
        let mut scene = Scene::default();
        scene.insert_primitive(solid_quad(0.0, 0.0, 32.0, 32.0, gpui::red()));
        scene.insert_primitive(solid_quad(32.0, 0.0, 32.0, 32.0, gpui::blue()));
        scene.finish();

        let image = renderer.render_scene_to_image(&scene, device_size(64, 32))?;
        assert_eq!(image.dimensions(), (64, 32));
        assert_pixel(&image, 8, 16, RED);
        assert_pixel(&image, 24, 16, RED);
        assert_pixel(&image, 40, 16, BLUE);
        assert_pixel(&image, 56, 16, BLUE);
        Ok(())
    }

    /// A native view erases what the scene drew beneath it, and what the scene draws
    /// after it covers it.
    #[cfg(all(target_os = "linux", feature = "test-support"))]
    #[test]
    fn a_native_view_erases_what_is_beneath_it() -> anyhow::Result<()> {
        let mut renderer = WgpuHeadlessRenderer::new()?;
        let view_bounds = Bounds {
            origin: gpui::point(ScaledPixels(4.), ScaledPixels(4.)),
            size: gpui::size(ScaledPixels(8.), ScaledPixels(8.)),
        };
        let mut scene = Scene::default();
        scene.insert_primitive(solid_quad(0.0, 0.0, 16.0, 16.0, gpui::red()));
        scene.insert_primitive(gpui::PaintNativeView {
            order: 0,
            id: gpui::NativeViewId::for_test(1),
            hitbox_id: gpui::HitboxId::placeholder(),
            bounds: view_bounds,
            content_mask: ContentMask {
                bounds: view_bounds,
            },
            background: Hsla::default(),
        });
        scene.insert_primitive(solid_quad(8.0, 8.0, 8.0, 8.0, gpui::blue()));
        scene.finish();

        let image = renderer.render_scene_to_image(&scene, device_size(16, 16))?;
        assert_pixel(&image, 2, 2, RED);
        assert_pixel(&image, 6, 6, [0, 0, 0, 0]);
        assert_pixel(&image, 10, 10, BLUE);
        assert_pixel(&image, 14, 2, RED);
        Ok(())
    }

    #[cfg(all(target_os = "linux", feature = "bench-support"))]
    #[test]
    fn headless_renderer_measures_each_rendered_frame_on_the_gpu() -> anyhow::Result<()> {
        let mut renderer = WgpuHeadlessRenderer::new()?;
        let Some(profiler) = &renderer.gpu_frame_profiler else {
            assert!(renderer.take_gpu_stats().is_err());
            return Ok(());
        };
        let has_timestamps = profiler.timestamps.is_some();
        let has_pass_statistics = profiler.pass_statistics.is_some();

        let mut quad_scene = Scene::default();
        quad_scene.insert_primitive(solid_quad(0.0, 0.0, 32.0, 32.0, gpui::red()));
        quad_scene.finish();

        let mut builder = gpui::PathBuilder::fill();
        builder.move_to(gpui::point(gpui::px(0.), gpui::px(0.)));
        builder.line_to(gpui::point(gpui::px(16.), gpui::px(0.)));
        builder.line_to(gpui::point(gpui::px(16.), gpui::px(16.)));
        builder.close();
        let path = builder.build()?;
        let content_mask = ContentMask {
            bounds: gpui::Bounds {
                origin: gpui::point(gpui::px(0.), gpui::px(0.)),
                size: gpui::size(gpui::px(32.), gpui::px(32.)),
            },
        };
        let mut path_scene = Scene::default();
        path_scene.insert_primitive(solid_quad(0.0, 0.0, 32.0, 32.0, gpui::red()));
        path_scene.insert_primitive(PaintedPath::new(
            path,
            1.,
            content_mask,
            gpui::blue().into(),
        ));
        path_scene.finish();

        // More frames than one query set holds, to cover adding query sets.
        let frame_count = QueryPool::QUERIES_PER_SET as usize + 3;
        for frame in 0..frame_count {
            let scene = if frame % 2 == 0 {
                &quad_scene
            } else {
                &path_scene
            };
            renderer.render_scene(scene, device_size(32, 32))?;
        }
        // A custom surface splits the main pass in two. The frame counts both.
        struct EmptySurface;
        impl crate::WgpuSurface for EmptySurface {
            fn draw(&self, _: crate::WgpuSurfaceFrame<'_>) {}
        }
        let mut surface_scene = Scene::default();
        surface_scene.insert_primitive(solid_quad(0.0, 0.0, 32.0, 32.0, gpui::red()));
        surface_scene.insert_primitive(gpui::PaintSurface {
            order: 0,
            bounds: Bounds {
                origin: gpui::point(gpui::ScaledPixels(0.), gpui::ScaledPixels(0.)),
                size: gpui::size(gpui::ScaledPixels(32.), gpui::ScaledPixels(32.)),
            },
            content_mask: ContentMask {
                bounds: Bounds {
                    origin: gpui::point(gpui::ScaledPixels(0.), gpui::ScaledPixels(0.)),
                    size: gpui::size(gpui::ScaledPixels(32.), gpui::ScaledPixels(32.)),
                },
            },
            content: gpui::SurfaceContent::Custom(crate::wgpu_custom_surface(Rc::new(
                EmptySurface,
            ))),
        });
        surface_scene.insert_primitive(solid_quad(0.0, 0.0, 32.0, 32.0, gpui::blue()));
        surface_scene.finish();
        renderer.render_scene(&surface_scene, device_size(32, 32))?;

        let stats = renderer.take_gpu_stats()?;
        let expected_frames = |supported: bool| if supported { frame_count + 1 } else { 0 };
        assert_eq!(stats.frame_times.len(), expected_frames(has_timestamps));
        assert_eq!(
            stats.fragment_shader_invocations.len(),
            expected_frames(has_pass_statistics)
        );
        if let Some((surface_frame, frames)) = stats.fragment_shader_invocations.split_last() {
            // Invocations are deterministic, and adding a path draws more fragments.
            for (frame, invocations) in frames.iter().enumerate() {
                assert_eq!(invocations, &frames[frame % 2]);
            }
            let (quad_frame, path_frame) = (frames[0], frames[1]);
            assert!(path_frame > quad_frame && quad_frame > 0);
            // The quad after the surface draws in the second pass.
            assert!(*surface_frame >= 2 * 32 * 32, "{surface_frame}");
        }

        assert!(renderer.take_gpu_stats()?.frame_times.is_empty());
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn headless_renderer_captures_each_requested_size() -> anyhow::Result<()> {
        let mut renderer = WgpuHeadlessRenderer::new()?;
        let mut scene = Scene::default();
        scene.insert_primitive(solid_quad(2.0, 2.0, 4.0, 3.0, gpui::red()));
        scene.finish();

        // 13 px rows are 52 bytes, forcing readback to strip copy-row padding.
        let image = renderer.render_scene_to_image(&scene, device_size(13, 7))?;
        assert_eq!(image.dimensions(), (13, 7));
        assert_pixel(&image, 0, 0, BLACK);
        assert_pixel(&image, 3, 3, RED);
        assert_pixel(&image, 12, 6, BLACK);

        let image = renderer.render_scene_to_image(&scene, device_size(17, 9))?;
        assert_eq!(image.dimensions(), (17, 9));
        assert_pixel(&image, 3, 3, RED);
        assert_pixel(&image, 16, 8, BLACK);

        let image = renderer.render_scene_to_image(&Scene::default(), device_size(13, 7))?;
        assert_eq!(image.dimensions(), (13, 7));
        assert!(image.pixels().all(|pixel| pixel.0 == BLACK));
        Ok(())
    }

    /// A window renders on a transparent target, which holds premultiplied colors. Its
    /// image has straight alpha.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_image_of_a_transparent_target_has_straight_alpha() -> anyhow::Result<()> {
        let mut renderer = WgpuHeadlessRenderer::new()?;
        let mut scene = Scene::default();
        let half_red = gpui::red().opacity(0.5);
        scene.insert_primitive(solid_quad(0.0, 0.0, 16.0, 16.0, half_red));
        scene.finish();
        let image = renderer
            .core
            .render_to_pending_image(
                &scene,
                &renderer.text,
                device_size(16, 16),
                wgpu::Color::TRANSPARENT,
            )?
            .wait()?;
        assert_pixel(&image, 8, 8, [255, 0, 0, 128]);
        Ok(())
    }

    /// An image fails only on the GPU errors of its own render.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_image_ignores_the_gpu_errors_of_other_work() -> anyhow::Result<()> {
        let mut renderer = WgpuHeadlessRenderer::with_own_device()?;
        let image = renderer.render_scene_to_pending_image(&Scene::default(), device_size(4, 4))?;
        // A buffer cannot be mapped both for reads and for writes.
        let _invalid = renderer
            .core
            .resources
            .device
            .create_buffer(&wgpu::BufferDescriptor {
                label: None,
                size: 4,
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::MAP_WRITE,
                mapped_at_creation: false,
            });
        assert!(
            renderer.core.observe_error().is_some(),
            "the other work raised no GPU error"
        );
        image.wait()?;
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn headless_renderer_reuses_target_and_readback_buffer_for_same_size() -> anyhow::Result<()> {
        let mut renderer = WgpuHeadlessRenderer::new()?;
        let target_texture = |renderer: &WgpuHeadlessRenderer| {
            renderer
                .core
                .offscreen_target
                .as_ref()
                .map(|target| target.texture.clone())
        };

        renderer.render_scene(&Scene::default(), device_size(16, 16))?;
        let first = target_texture(&renderer);
        assert!(first.is_some());

        renderer.render_scene(&Scene::default(), device_size(16, 16))?;
        assert_eq!(target_texture(&renderer), first);

        renderer.render_scene(&Scene::default(), device_size(16, 17))?;
        assert_ne!(target_texture(&renderer), first);

        let spare_buffer = |renderer: &WgpuHeadlessRenderer| {
            renderer
                .core
                .offscreen_target
                .as_ref()
                .and_then(|target| target.spare_buffer.lock().clone())
        };
        renderer.render_scene_to_image(&Scene::default(), device_size(16, 17))?;
        let buffer = spare_buffer(&renderer);
        assert!(buffer.is_some());
        renderer.render_scene_to_image(&Scene::default(), device_size(16, 17))?;
        assert_eq!(spare_buffer(&renderer), buffer);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn headless_renderer_rejects_invalid_sizes() -> anyhow::Result<()> {
        let mut renderer = WgpuHeadlessRenderer::new()?;
        let too_large = renderer.core.max_texture_size as i32 + 1;

        for size in [
            device_size(0, 8),
            device_size(8, 0),
            device_size(-1, 8),
            device_size(too_large, 8),
        ] {
            assert!(
                renderer.render_scene(&Scene::default(), size).is_err(),
                "{size:?} should be rejected"
            );
            assert!(
                renderer
                    .render_scene_to_image(&Scene::default(), size)
                    .is_err(),
                "{size:?} should be rejected"
            );
        }

        // Rejection must leave the renderer usable.
        let image = renderer.render_scene_to_image(&Scene::default(), device_size(4, 4))?;
        assert_eq!(image.dimensions(), (4, 4));
        Ok(())
    }

    #[test]
    fn webgl_shader_is_valid_wgsl_without_storage_buffers() {
        assert!(!WEBGL_SHADERS.contains("var<storage"));
        validate_wgsl(WEBGL_SHADERS, naga::valid::Capabilities::empty());
    }

    #[test]
    fn storage_buffer_shader_is_valid_wgsl() {
        validate_wgsl(STORAGE_BUFFER_SHADERS, naga::valid::Capabilities::empty());
    }

    #[test]
    fn subpixel_storage_buffer_shader_is_valid_wgsl() {
        validate_wgsl(
            SUBPIXEL_STORAGE_BUFFER_SHADERS,
            naga::valid::Capabilities::DUAL_SOURCE_BLENDING,
        );
    }

    #[test]
    fn subpixel_webgl_shader_is_valid_wgsl_without_storage_buffers() {
        assert!(!SUBPIXEL_WEBGL_SHADERS.contains("var<storage"));
        validate_wgsl(
            SUBPIXEL_WEBGL_SHADERS,
            naga::valid::Capabilities::DUAL_SOURCE_BLENDING,
        );
    }

    fn validate_wgsl(source: &str, capabilities: naga::valid::Capabilities) {
        let module = naga::front::wgsl::parse_str(source).expect("shader should parse");
        let info = naga::valid::Validator::new(naga::valid::ValidationFlags::all(), capabilities)
            .validate(&module)
            .expect("shader should validate");
        assert_eq!(float_constant_selects(&module, &info), Vec::<String>::new());
    }

    /// The functions with a `select` between two float constants. The HLSL of naga
    /// writes float literals with no suffix, so DXC makes such a `select` a double.
    /// DXIL has no double overload of a built-in function such as `dot`, so DXC rejects
    /// the shader. Other double math needs a GPU with 64-bit floats:
    /// <https://github.com/gfx-rs/wgpu/issues/10925>.
    fn float_constant_selects(
        module: &naga::Module,
        info: &naga::valid::ModuleInfo,
    ) -> Vec<String> {
        let functions = module.functions.iter().map(|(handle, function)| {
            let name = function.name.clone().unwrap_or_default();
            (name, function, &info[handle])
        });
        let entries = module
            .entry_points
            .iter()
            .enumerate()
            .map(|(index, entry)| {
                (
                    entry.name.clone(),
                    &entry.function,
                    info.get_entry_point(index),
                )
            });
        functions
            .chain(entries)
            .filter(|(_, function, info)| {
                let kinds = naga::proc::ExpressionKindTracker::from_arena(&function.expressions);
                function.expressions.iter().any(|(handle, expression)| {
                    let float = info[handle].ty.inner_with(&module.types).scalar_kind()
                        == Some(naga::ScalarKind::Float);
                    matches!(*expression, naga::Expression::Select { accept, reject, .. }
                        if float && kinds.is_const(accept) && kinds.is_const(reject))
                })
            })
            .map(|(name, ..)| name)
            .collect()
    }

    #[test]
    fn webgl_record_sizes_match_shader_word_strides() {
        assert_eq!(std::mem::size_of::<Quad>(), 40 * 4);
        assert_eq!(std::mem::size_of::<Shadow>(), 28 * 4);
        assert_eq!(std::mem::size_of::<PathTile>(), 14 * 4);
        assert_eq!(std::mem::size_of::<PathCurve>(), 10 * 4);
        assert_eq!(std::mem::size_of::<PathPaint>(), 28 * 4);
        assert_eq!(std::mem::size_of::<Underline>(), 16 * 4);
        assert_eq!(std::mem::size_of::<MonochromeSprite>(), 28 * 4);
        assert_eq!(std::mem::size_of::<SubpixelSprite>(), 28 * 4);
        assert_eq!(std::mem::size_of::<PolychromeSprite>(), 24 * 4);
        assert_eq!(std::mem::size_of::<SurfaceParams>(), 8 * 4);
    }

    #[test]
    fn webgl_quad_layout_matches_fixed_decoder() {
        let quad = Quad {
            order: 41,
            border_style: BorderStyle::Dashed,
            bounds: Bounds {
                origin: Point {
                    x: 1.0.into(),
                    y: 2.0.into(),
                },
                size: Size {
                    width: 3.0.into(),
                    height: 4.0.into(),
                },
            },
            content_mask: ContentMask {
                bounds: Bounds {
                    origin: Point {
                        x: 5.0.into(),
                        y: 6.0.into(),
                    },
                    size: Size {
                        width: 7.0.into(),
                        height: 8.0.into(),
                    },
                },
            },
            background: linear_gradient(
                11.0,
                linear_color_stop(
                    Hsla {
                        h: 12.0,
                        s: 13.0,
                        l: 14.0,
                        a: 15.0,
                    },
                    16.0,
                ),
                linear_color_stop(
                    Hsla {
                        h: 17.0,
                        s: 18.0,
                        l: 19.0,
                        a: 20.0,
                    },
                    21.0,
                ),
            )
            .color_space(ColorSpace::Oklab),
            border_color: Hsla {
                h: 22.0,
                s: 23.0,
                l: 24.0,
                a: 25.0,
            },
            corner_radii: Corners {
                top_left: 26.0.into(),
                top_right: 27.0.into(),
                bottom_right: 28.0.into(),
                bottom_left: 29.0.into(),
            },
            border_widths: Edges {
                top: 30.0.into(),
                right: 31.0.into(),
                bottom: 32.0.into(),
                left: 33.0.into(),
            },
        };

        let bytes = unsafe { WgpuRendererCore::instance_bytes(std::slice::from_ref(&quad)) };
        let words: &[u32] = bytemuck::cast_slice(bytes);
        assert_eq!(
            words,
            &[
                41,
                1,
                1.0_f32.to_bits(),
                2.0_f32.to_bits(),
                3.0_f32.to_bits(),
                4.0_f32.to_bits(),
                5.0_f32.to_bits(),
                6.0_f32.to_bits(),
                7.0_f32.to_bits(),
                8.0_f32.to_bits(),
                1,
                1,
                0,
                0,
                0,
                0,
                11.0_f32.to_bits(),
                12.0_f32.to_bits(),
                13.0_f32.to_bits(),
                14.0_f32.to_bits(),
                15.0_f32.to_bits(),
                16.0_f32.to_bits(),
                17.0_f32.to_bits(),
                18.0_f32.to_bits(),
                19.0_f32.to_bits(),
                20.0_f32.to_bits(),
                21.0_f32.to_bits(),
                0,
                22.0_f32.to_bits(),
                23.0_f32.to_bits(),
                24.0_f32.to_bits(),
                25.0_f32.to_bits(),
                26.0_f32.to_bits(),
                27.0_f32.to_bits(),
                28.0_f32.to_bits(),
                29.0_f32.to_bits(),
                30.0_f32.to_bits(),
                31.0_f32.to_bits(),
                32.0_f32.to_bits(),
                33.0_f32.to_bits(),
            ]
        );
    }
}
