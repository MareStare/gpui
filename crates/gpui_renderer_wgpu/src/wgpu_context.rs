#[cfg(not(target_family = "wasm"))]
use crate::adapter_policy::{AdapterPolicy, adapter_policy};
#[cfg(not(target_family = "wasm"))]
use crate::{WgpuRenderer, WgpuSurfaceConfig};
#[cfg(not(target_family = "wasm"))]
use anyhow::Context as _;
#[cfg(not(target_family = "wasm"))]
use gpui_util::ResultExt;
use parking_lot::Mutex;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use wgpu::TextureFormat;

#[derive(Clone)]
pub struct WgpuContext {
    pub instance: wgpu::Instance,
    pub adapter: wgpu::Adapter,
    pub device: Arc<wgpu::Device>,
    pub queue: Arc<wgpu::Queue>,
    backend: WgpuBackend,
    dual_source_blending: bool,
    color_texture_format: wgpu::TextureFormat,
    errors: Arc<DeviceErrorState>,
    device_generation: u64,
}

/// A number that no other device of the process has. wgpu compares devices by the
/// address of their state, so a new device can take the address of a dropped device and
/// compare equal to it:
/// <https://github.com/gfx-rs/wgpu/blob/c1581b33f57e9fa48a2fa9dcaa2f7d367abd4951/wgpu/src/backend/wgpu_core.rs#L720>.
/// No upstream issue is filed: wgpu gives a device no id that stays unique.
fn next_device_generation() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Errors reported by wgpu's device-wide callbacks.
///
/// A device has exactly one lost callback and one uncaptured-error callback, so this
/// state is installed once per device and shared by every renderer using it. Renderers
/// keep their own handle so they can keep observing a loss after the context that
/// produced it has been dropped for recovery.
#[derive(Default)]
pub struct DeviceErrorState {
    lost: AtomicBool,
    last_error: Mutex<(u64, Option<String>)>,
}

impl DeviceErrorState {
    fn install(device: &wgpu::Device) -> Arc<Self> {
        let errors = Arc::new(Self::default());
        device.set_device_lost_callback({
            let errors = Arc::clone(&errors);
            move |reason, message| {
                log::error!("wgpu device lost: reason={reason:?}, message={message}");
                if reason != wgpu::DeviceLostReason::Destroyed {
                    errors.lost.store(true, Ordering::Relaxed);
                }
            }
        });
        device.on_uncaptured_error(Arc::new({
            let errors = Arc::clone(&errors);
            move |error| errors.record(error.to_string())
        }));
        errors
    }

    /// Returns true if the GPU device was lost (e.g., due to driver crash, suspend/resume).
    pub fn device_lost(&self) -> bool {
        self.lost.load(Ordering::Relaxed)
    }

    fn record(&self, error: String) {
        let mut last_error = self.last_error.lock();
        last_error.0 = last_error.0.wrapping_add(1);
        last_error.1 = Some(error);
    }

    /// Returns the latest error once per observer, without consuming shared state.
    /// An observer that starts at zero sees the latest error of the device. Multiple
    /// errors between observations coalesce into the latest error; this is not an
    /// error queue.
    pub fn observe_error(&self, generation: &mut u64) -> Option<String> {
        let last_error = self.last_error.lock();
        if *generation == last_error.0 {
            return None;
        }
        *generation = last_error.0;
        last_error.1.clone()
    }

    /// A state of a lost device.
    #[cfg(test)]
    pub(crate) fn lost() -> Self {
        Self {
            lost: AtomicBool::new(true),
            ..Self::default()
        }
    }

    /// The generation an observer should start from to see only errors raised after
    /// this call, for a renderer joining a device other renderers already used.
    pub fn current_generation(&self) -> u64 {
        self.last_error.lock().0
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WgpuBackend {
    BrowserWebGpu,
    Gl,
    Native(wgpu::Backend),
}

#[cfg(target_family = "wasm")]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum WebBackendPreference {
    #[default]
    Auto,
    WebGpu,
    WebGl,
}

#[cfg(target_family = "wasm")]
pub struct PreparedWebGraphics {
    pub context: WgpuContext,
    pub surface: wgpu::Surface<'static>,
}

/// wgpu-core refuses to create a surface when neither the instance nor the surface
/// target carries a display handle, and `SurfaceTarget::Canvas` always passes `None`.
/// The WebGL2 backend never reads the handle (WebGPU bypasses wgpu-core entirely), so
/// a unit web display handle on the instance satisfies the check.
#[cfg(target_family = "wasm")]
#[derive(Debug)]
struct WebDisplaySource;

#[cfg(target_family = "wasm")]
impl raw_window_handle::HasDisplayHandle for WebDisplaySource {
    fn display_handle(
        &self,
    ) -> Result<raw_window_handle::DisplayHandle<'_>, raw_window_handle::HandleError> {
        Ok(raw_window_handle::DisplayHandle::web())
    }
}

#[derive(Clone, Copy)]
pub struct CompositorGpuHint {
    pub vendor_id: u32,
    pub device_id: u32,
}

impl WgpuContext {
    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn new(
        instance: wgpu::Instance,
        surface: &wgpu::Surface<'_>,
        config: &WgpuSurfaceConfig,
        compositor_gpu: Option<CompositorGpuHint>,
        reject_software: bool,
    ) -> Result<Self, ContextError> {
        let device_id_filter = Self::device_id_filter();
        let adapter_name = Self::adapter_name_filter();

        // Select an adapter by actually testing surface configuration with the real device.
        // This is the only reliable way to determine compatibility on hybrid GPU systems.
        let (adapter, device, queue, dual_source_blending, color_texture_format) =
            gpui::block_on(Self::select_adapter_and_device(
                &instance,
                adapter_name.as_deref(),
                device_id_filter,
                surface,
                config,
                compositor_gpu.as_ref(),
                reject_software,
            ))?;

        Ok(Self::from_native_adapter_and_device(
            instance,
            adapter,
            device,
            queue,
            dual_source_blending,
            color_texture_format,
        ))
    }

    #[cfg(any(test, headless_renderer))]
    pub(crate) fn new_headless() -> anyhow::Result<(Self, wgpu::TextureFormat)> {
        // Creating a device takes tens of milliseconds, and benchmarks create a headless
        // renderer for every window they open, so the process shares one device until it
        // is lost. A static rather than a thread-local: the cached device is never dropped,
        // because wgpu's queue reads its own thread-locals on drop and would panic if
        // dropped while a thread's thread-locals are being destroyed.
        static HEADLESS: Mutex<Option<(WgpuContext, wgpu::TextureFormat)>> = Mutex::new(None);
        let mut headless = HEADLESS.lock();
        if let Some((context, format)) = headless.as_ref()
            && !context.device_lost()
        {
            return Ok((context.clone(), *format));
        }
        let created = Self::create_headless()?;
        *headless = Some(created.clone());
        Ok(created)
    }

    /// The instance of all headless devices of the process. It has each backend, so that a
    /// headless device can draw on macOS and Windows too. `WGPU_BACKEND` overrides the
    /// backends.
    ///
    /// A second instance can crash the Vulkan loader. The loader changes the driver
    /// list of an instance as it creates the instance and as it first lists its physical
    /// devices. It does this without the lock under which a call on any device reads the
    /// driver lists of all instances.
    /// <https://github.com/KhronosGroup/Vulkan-Loader/blob/32fcb949e253cbeb40cda7ea76122b492db579ae/loader/loader.c#L7022-L7088>
    /// <https://github.com/KhronosGroup/Vulkan-Loader/blob/32fcb949e253cbeb40cda7ea76122b492db579ae/loader/loader.c#L1628-L1650>
    #[cfg(any(test, headless_renderer))]
    pub(crate) fn headless_instance() -> wgpu::Instance {
        static INSTANCE: std::sync::LazyLock<wgpu::Instance> = std::sync::LazyLock::new(|| {
            let backends = wgpu::Backends::from_env().unwrap_or(wgpu::Backends::all());
            WgpuContext::instance(None, backends)
        });
        INSTANCE.clone()
    }

    #[cfg(any(test, headless_renderer))]
    pub(crate) fn create_headless() -> anyhow::Result<(Self, wgpu::TextureFormat)> {
        let instance = Self::headless_instance();
        let device_id_filter = Self::device_id_filter();
        let adapter_name = Self::adapter_name_filter();
        // The GL adapters of one instance share one EGL context. wgpu makes that context
        // current when it drops an adapter, without the lock of the context. So two threads
        // that drop the adapters they did not pick fail with `EGL_BAD_ACCESS`. No wgpu issue
        // is filed for it.
        static ADAPTER_LIST: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
        let adapter_list = ADAPTER_LIST.lock();
        let (adapter, device, queue, dual_source_blending, color_texture_format, target_format) =
            gpui::block_on(async {
                let mut adapters = instance.enumerate_adapters(wgpu::Backends::all()).await;
                Self::sort_adapters(
                    &mut adapters,
                    adapter_name.as_deref(),
                    device_id_filter,
                    None,
                    None,
                )?;

                for adapter in adapters {
                    let adapter_info = adapter.get_info();
                    let Some(target_format) = Self::headless_target_format(&adapter) else {
                        log::warn!(
                            "Adapter {:?} has no supported headless render target format",
                            adapter_info.name
                        );
                        continue;
                    };

                    match Self::create_device(&adapter).await {
                        Ok((device, queue, dual_source_blending, color_texture_format)) => {
                            #[cfg(feature = "bench-support")]
                            if adapter_info.device_type == wgpu::DeviceType::Cpu {
                                log::error!(
                                    "Headless renderer selected software adapter {:?}; \
                                     benchmark results measure CPU software rendering, not hardware GPU rendering",
                                    adapter_info.name
                                );
                            }
                            return Ok((
                                adapter,
                                device,
                                queue,
                                dual_source_blending,
                                color_texture_format,
                                target_format,
                            ));
                        }
                        Err(error) => {
                            log::warn!(
                                "Failed to create a headless device for adapter {:?}: {error:#}",
                                adapter_info.name
                            );
                        }
                    }
                }

                anyhow::bail!("No usable headless GPU adapter found")
            })?;
        drop(adapter_list);

        Ok((
            Self::from_native_adapter_and_device(
                instance,
                adapter,
                device,
                queue,
                dual_source_blending,
                color_texture_format,
            ),
            target_format,
        ))
    }

    #[cfg(any(test, headless_renderer))]
    /// Both candidates are 8-bit RGBA-ordered or BGRA-ordered formats: headless readback
    /// copies rows as 4 bytes per pixel and only swizzles, so no other formats may be added
    /// here without updating it.
    fn headless_target_format(adapter: &wgpu::Adapter) -> Option<wgpu::TextureFormat> {
        let required_usages =
            wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC;
        [
            wgpu::TextureFormat::Rgba8Unorm,
            wgpu::TextureFormat::Bgra8Unorm,
        ]
        .into_iter()
        .find(|format| {
            adapter
                .get_texture_format_features(*format)
                .allowed_usages
                .contains(required_usages)
        })
    }

    #[cfg(not(target_family = "wasm"))]
    fn from_native_adapter_and_device(
        instance: wgpu::Instance,
        adapter: wgpu::Adapter,
        device: wgpu::Device,
        queue: wgpu::Queue,
        dual_source_blending: bool,
        color_texture_format: TextureFormat,
    ) -> Self {
        let errors = DeviceErrorState::install(&device);

        log::info!(
            "Selected GPU adapter: {:?} ({:?})",
            adapter.get_info().name,
            adapter.get_info().backend
        );
        let backend = WgpuBackend::Native(adapter.get_info().backend);

        Self {
            instance,
            adapter,
            device: Arc::new(device),
            queue: Arc::new(queue),
            backend,
            dual_source_blending,
            color_texture_format,
            errors,
            device_generation: next_device_generation(),
        }
    }

    #[cfg(not(target_family = "wasm"))]
    fn device_id_filter() -> Option<u32> {
        match std::env::var("GPUI_DEVICE_ID") {
            Ok(value) => parse_pci_id(&value)
                .context("Failed to parse device ID from `GPUI_DEVICE_ID` environment variable")
                .log_err(),
            Err(std::env::VarError::NotPresent) => None,
            error => {
                error
                    .context("Failed to read value of `GPUI_DEVICE_ID` environment variable")
                    .log_err();
                None
            }
        }
    }

    pub fn supports_transient_attachments(&self) -> bool {
        #[cfg(target_family = "wasm")]
        if self.backend == WgpuBackend::BrowserWebGpu {
            // wgpu passes usage bits straight to the browser without knowing
            // whether it recognizes this one.
            return js_sys::Reflect::get(&js_sys::global(), &"GPUTextureUsage".into())
                .and_then(|usage| js_sys::Reflect::has(&usage, &"TRANSIENT_ATTACHMENT".into()))
                .unwrap_or(false);
        }
        true
    }

    #[cfg(not(target_family = "wasm"))]
    fn adapter_name_filter() -> Option<String> {
        std::env::var("WGPU_ADAPTER_NAME").ok()
    }

    #[cfg(target_family = "wasm")]
    pub async fn new_web(
        canvas: &web_sys::HtmlCanvasElement,
        preference: WebBackendPreference,
    ) -> anyhow::Result<PreparedWebGraphics> {
        Self::new_web_with_backend(canvas, preference).await
    }

    #[cfg(target_family = "wasm")]
    #[allow(clippy::arc_with_non_send_sync)]
    async fn new_web_with_backend(
        canvas: &web_sys::HtmlCanvasElement,
        preference: WebBackendPreference,
    ) -> anyhow::Result<PreparedWebGraphics> {
        let backends = match preference {
            WebBackendPreference::Auto => wgpu::Backends::BROWSER_WEBGPU | wgpu::Backends::GL,
            WebBackendPreference::WebGpu => wgpu::Backends::BROWSER_WEBGPU,
            WebBackendPreference::WebGl => wgpu::Backends::GL,
        };
        let descriptor = wgpu::InstanceDescriptor {
            backends,
            flags: wgpu::InstanceFlags::default(),
            backend_options: wgpu::BackendOptions::default(),
            memory_budget_thresholds: wgpu::MemoryBudgetThresholds::default(),
            display: Some(Box::new(WebDisplaySource)),
        };
        let instance = if preference == WebBackendPreference::Auto {
            wgpu::util::new_instance_with_webgpu_detection(descriptor).await
        } else {
            wgpu::Instance::new(descriptor)
        };
        let surface = instance
            .create_surface(wgpu::SurfaceTarget::Canvas(canvas.clone()))
            .map_err(|error| {
                anyhow::anyhow!("Failed to create browser graphics surface: {error}")
            })?;

        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                compatible_surface: Some(&surface),
                force_fallback_adapter: false,
                apply_limit_buckets: false,
            })
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "Failed to request a {preference:?} adapter compatible with the canvas: {error}"
                )
            })?;
        let adapter_info = adapter.get_info();
        let backend = match adapter_info.backend {
            wgpu::Backend::BrowserWebGpu => WgpuBackend::BrowserWebGpu,
            wgpu::Backend::Gl => WgpuBackend::Gl,
            backend => {
                anyhow::bail!(
                    "Browser graphics initialization selected unexpected backend {backend:?}"
                )
            }
        };

        let (device, queue, dual_source_blending, color_texture_format) =
            Self::create_device(&adapter).await?;
        let errors = DeviceErrorState::install(&device);
        log::info!(
            "Browser graphics initialized: requested={preference:?}, selected={backend:?}, \
             adapter={:?}, limits={:?}, dual_source_blending={dual_source_blending}",
            adapter_info.name,
            device.limits(),
        );

        let context = Self {
            instance,
            adapter,
            device: Arc::new(device),
            queue: Arc::new(queue),
            backend,
            dual_source_blending,
            color_texture_format,
            errors,
            device_generation: next_device_generation(),
        };
        Ok(PreparedWebGraphics { context, surface })
    }

    /// Requests the device that the windows use on `adapter`, with the features and the
    /// limits of the renderer. It also gives whether the device blends with two sources,
    /// and the format of the color atlas. An app can test an adapter in a child process
    /// with it, as a window would use the adapter.
    pub async fn create_device(
        adapter: &wgpu::Adapter,
    ) -> anyhow::Result<(wgpu::Device, wgpu::Queue, bool, TextureFormat)> {
        let dual_source_blending = adapter
            .features()
            .contains(wgpu::Features::DUAL_SOURCE_BLENDING);

        let mut required_features = wgpu::Features::empty();
        // Lets benchmarks measure frames on the GPU when the adapter supports it.
        #[cfg(feature = "bench-support")]
        {
            required_features |= adapter.features()
                & (wgpu::Features::TIMESTAMP_QUERY | wgpu::Features::PIPELINE_STATISTICS_QUERY);
        }
        if dual_source_blending {
            required_features |= wgpu::Features::DUAL_SOURCE_BLENDING;
        } else {
            log::warn!(
                "Dual-source blending not available on this GPU. \
                Subpixel text antialiasing will be disabled."
            );
        }

        let color_atlas_texture_format = Self::select_color_texture_format(adapter)?;
        let base_limits = if Self::requires_texture_instance_data(adapter) {
            wgpu::Limits::downlevel_webgl2_defaults()
        } else {
            wgpu::Limits::downlevel_defaults()
        };
        let required_limits = base_limits
            .using_resolution(adapter.limits())
            .using_alignment(adapter.limits());

        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                label: Some("gpui_device"),
                required_features,
                required_limits,
                memory_hints: wgpu::MemoryHints::MemoryUsage,
                trace: wgpu::Trace::Off,
                experimental_features: wgpu::ExperimentalFeatures::disabled(),
                default_queue: wgpu::QueueDescriptor::default(),
            })
            .await
            .map_err(|e| anyhow::anyhow!("Failed to create wgpu device: {e}"))?;

        Ok((
            device,
            queue,
            dual_source_blending,
            color_atlas_texture_format,
        ))
    }

    /// The groups of backends to try in turn. `WGPU_BACKEND` overrides the backends, e.g.
    /// `dx12` or `vulkan`. Apple platforms have Metal only.
    ///
    /// On Windows, each backend gets an instance of its own, also the backends of
    /// `WGPU_BACKEND`. The NVIDIA driver can crash the process when an instance with the
    /// Vulkan and DX12 backends drops after it made a device: a driver thread that starts
    /// late jumps through freed state. DX12 comes before Vulkan. The window manager of
    /// Windows composes DXGI swapchains, and Vulkan drivers present to a window on their
    /// own path. On a display of an NVIDIA GPU, that path shows black frames while the
    /// window moves. A DX12 start costs 200 to 400 ms more on an integrated GPU.
    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn backend_groups() -> Vec<wgpu::Backends> {
        let from_env = wgpu::Backends::from_env();
        if cfg!(windows) {
            one_backend_each(from_env.unwrap_or(wgpu::Backends::DX12 | wgpu::Backends::VULKAN))
        } else if cfg!(target_vendor = "apple") {
            vec![from_env.unwrap_or(wgpu::Backends::METAL)]
        } else {
            vec![from_env.unwrap_or(wgpu::Backends::VULKAN | wgpu::Backends::GL)]
        }
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn instance(
        display: Option<Box<dyn wgpu::wgt::WgpuHasDisplayHandle>>,
        backends: wgpu::Backends,
    ) -> wgpu::Instance {
        // The renderer makes no indirect draws. Indirect call validation costs a compute
        // pipeline at device creation and, on DX12, three command signatures for each
        // pipeline layout: about 190 ms for each layout on an integrated GPU.
        // `WGPU_VALIDATION_INDIRECT_CALL=1` turns it on for a custom surface that draws
        // indirectly.
        let flags = wgpu::InstanceFlags::default()
            .difference(wgpu::InstanceFlags::VALIDATION_INDIRECT_CALL)
            .with_env();
        wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends,
            flags,
            backend_options: wgpu::BackendOptions::from_env_or_default(),
            memory_budget_thresholds: wgpu::MemoryBudgetThresholds::default(),
            display,
        })
    }

    pub fn check_compatible_with_surface(&self, surface: &wgpu::Surface<'_>) -> anyhow::Result<()> {
        let caps = surface.get_capabilities(&self.adapter);
        if caps.formats.is_empty() {
            let info = self.adapter.get_info();
            anyhow::bail!(
                "Adapter {:?} (backend={:?}, device={:#06x}) is not compatible with the \
                 display surface for this window.",
                info.name,
                info.backend,
                info.device,
            );
        }
        Ok(())
    }

    /// Select an adapter and create a device, testing that the surface can actually be configured.
    /// This is the only reliable way to determine compatibility on hybrid GPU systems, where
    /// adapters may report surface compatibility via get_capabilities() but fail when actually
    /// configuring (e.g., NVIDIA reporting Vulkan Wayland support but failing because the
    /// Wayland compositor runs on the Intel GPU).
    #[cfg(not(target_family = "wasm"))]
    async fn select_adapter_and_device(
        instance: &wgpu::Instance,
        adapter_name: Option<&str>,
        device_id_filter: Option<u32>,
        surface: &wgpu::Surface<'_>,
        config: &WgpuSurfaceConfig,
        compositor_gpu: Option<&CompositorGpuHint>,
        reject_software: bool,
    ) -> Result<
        (
            wgpu::Adapter,
            wgpu::Device,
            wgpu::Queue,
            bool,
            TextureFormat,
        ),
        ContextError,
    > {
        let mut adapters: Vec<_> = instance.enumerate_adapters(wgpu::Backends::all()).await;

        if adapters.is_empty() {
            return Err(anyhow::anyhow!("No GPU adapters found").into());
        }

        if let Some(device_id) = device_id_filter {
            log::info!("GPUI_DEVICE_ID filter: {:#06x}", device_id);
        }

        let policy = adapter_policy();
        Self::sort_adapters(
            &mut adapters,
            adapter_name,
            device_id_filter,
            compositor_gpu,
            policy,
        )?;
        if let Some(policy) = policy {
            let infos: Vec<_> = adapters.iter().map(wgpu::Adapter::get_info).collect();
            policy.listed(&infos);
        }

        // Log all available adapters (in sorted order)
        log::info!("Found {} GPU adapter(s):", adapters.len());
        for adapter in &adapters {
            let info = adapter.get_info();
            log::info!(
                "  - {} (vendor={:#06x}, device={:#06x}, backend={:?}, type={:?})",
                info.name,
                info.vendor,
                info.device,
                info.backend,
                info.device_type,
            );
        }

        // Test each adapter by creating a device and configuring the surface
        for adapter in adapters {
            let info = adapter.get_info();

            let named = adapter_name.is_some_and(|name| adapter_name_matches(&info.name, name));
            if !admitted(&info, named, reject_software, policy) {
                continue;
            }

            log::info!("Testing adapter: {} ({:?})...", info.name, info.backend);

            match Self::try_adapter_with_surface(&adapter, surface, config).await {
                Ok((device, queue, dual_source_blending, color_atlas_texture_format)) => {
                    log::info!(
                        "Selected GPU (passed configuration test): {} ({:?})",
                        info.name,
                        info.backend
                    );
                    return Ok((
                        adapter,
                        device,
                        queue,
                        dual_source_blending,
                        color_atlas_texture_format,
                    ));
                }
                Err(e) => {
                    log::info!(
                        "  Adapter {} ({:?}) failed: {}, trying next...",
                        info.name,
                        info.backend,
                        e
                    );
                    if let Some(policy) = policy {
                        policy.failed(&info);
                    }
                }
            }
        }

        Err(anyhow::anyhow!("No GPU adapter found that can configure the display surface").into())
    }

    /// Sort adapters into a single priority order. Tiers (from highest to lowest):
    ///
    /// 1. WGPU_ADAPTER_NAME match: the name contains the value, case-insensitive
    /// 2. GPUI_DEVICE_ID match — explicit user override
    /// 3. The adapter that the app policy prefers
    /// 4. Compositor GPU match — the GPU the display server is rendering on
    /// 5. Device type: see `device_type_priority`.
    /// 6. Backend — prefer Vulkan/Metal/Dx12 over GL/etc.
    ///
    /// Fails when `adapter_name` matches no adapter.
    #[cfg(not(target_family = "wasm"))]
    fn sort_adapters(
        adapters: &mut [wgpu::Adapter],
        adapter_name: Option<&str>,
        device_id_filter: Option<u32>,
        compositor_gpu: Option<&CompositorGpuHint>,
        policy: Option<&dyn AdapterPolicy>,
    ) -> Result<(), ContextError> {
        if let Some(name) = adapter_name {
            log::info!("WGPU_ADAPTER_NAME filter: {name:?}");
            if !adapters
                .iter()
                .any(|adapter| adapter_name_matches(&adapter.get_info().name, name))
            {
                return Err(ContextError::NoAdapterNamed(name.to_owned()));
            }
        }
        adapters.sort_by_key(|adapter| {
            adapter_rank(
                &adapter.get_info(),
                adapter_name,
                device_id_filter,
                compositor_gpu,
                policy,
                cfg!(target_vendor = "apple"),
            )
        });
        Ok(())
    }

    /// Try to use an adapter with a surface by creating a device and testing configuration.
    /// Returns the device and queue if successful, allowing them to be reused.
    #[cfg(not(target_family = "wasm"))]
    async fn try_adapter_with_surface(
        adapter: &wgpu::Adapter,
        surface: &wgpu::Surface<'_>,
        config: &WgpuSurfaceConfig,
    ) -> anyhow::Result<(wgpu::Device, wgpu::Queue, bool, TextureFormat)> {
        let caps = surface.get_capabilities(adapter);
        if caps.formats.is_empty() {
            anyhow::bail!("no compatible surface formats");
        }
        if caps.alpha_modes.is_empty() {
            anyhow::bail!("no compatible alpha modes");
        }

        let (device, queue, dual_source_blending, color_atlas_texture_format) =
            Self::create_device(adapter).await?;
        // Test with the configuration the renderer will use, so that it doesn't need to
        // configure the surface a second time.
        let (surface_config, _) = WgpuRenderer::surface_configuration(
            surface,
            adapter,
            &device,
            config,
            wgpu::SurfaceColorSpace::Auto,
        )?;
        let error_scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let out_of_memory_scope = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);

        surface.configure(&device, &surface_config);

        let out_of_memory_error = out_of_memory_scope.pop().await;
        let error = error_scope.pop().await.or(out_of_memory_error);
        if let Some(e) = error {
            anyhow::bail!("surface configuration failed: {e}");
        }

        Ok((
            device,
            queue,
            dual_source_blending,
            color_atlas_texture_format,
        ))
    }

    fn select_color_texture_format(adapter: &wgpu::Adapter) -> anyhow::Result<wgpu::TextureFormat> {
        let required_usages = wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST;
        let bgra_features = adapter.get_texture_format_features(wgpu::TextureFormat::Bgra8Unorm);
        let rgba_features = adapter.get_texture_format_features(wgpu::TextureFormat::Rgba8Unorm);
        #[cfg(target_family = "wasm")]
        if adapter.get_info().backend == wgpu::Backend::Gl
            && rgba_features.allowed_usages.contains(required_usages)
        {
            return Ok(wgpu::TextureFormat::Rgba8Unorm);
        }
        if bgra_features.allowed_usages.contains(required_usages) {
            return Ok(wgpu::TextureFormat::Bgra8Unorm);
        }
        if rgba_features.allowed_usages.contains(required_usages) {
            let info = adapter.get_info();
            log::warn!(
                "Adapter {} ({:?}) does not support Bgra8Unorm atlas textures with usages {:?}; \
                 falling back to Rgba8Unorm atlas textures.",
                info.name,
                info.backend,
                required_usages,
            );
            return Ok(wgpu::TextureFormat::Rgba8Unorm);
        }

        let info = adapter.get_info();
        Err(anyhow::anyhow!(
            "Adapter {} ({:?}, device={:#06x}) does not support a usable color atlas texture \
             format with usages {:?}. Bgra8Unorm allowed usages: {:?}; \
             Rgba8Unorm allowed usages: {:?}.",
            info.name,
            info.backend,
            info.device,
            required_usages,
            bgra_features.allowed_usages,
            rgba_features.allowed_usages,
        ))
    }
    pub fn backend(&self) -> WgpuBackend {
        self.backend
    }

    pub fn uses_texture_instance_data(&self) -> bool {
        Self::requires_texture_instance_data(&self.adapter)
    }

    fn requires_texture_instance_data(adapter: &wgpu::Adapter) -> bool {
        if adapter.get_info().backend != wgpu::Backend::Gl {
            return false;
        }
        !adapter
            .get_downlevel_capabilities()
            .flags
            .contains(wgpu::DownlevelFlags::VERTEX_STORAGE | wgpu::DownlevelFlags::FRAGMENT_STORAGE)
    }

    pub fn supports_dual_source_blending(&self) -> bool {
        self.dual_source_blending
    }

    pub fn color_texture_format(&self) -> wgpu::TextureFormat {
        self.color_texture_format
    }

    /// Returns true if the GPU device was lost (e.g., due to driver crash, suspend/resume).
    /// When this returns true, the context should be recreated.
    pub fn device_lost(&self) -> bool {
        self.errors.device_lost()
    }

    /// Tells the device apart from each other device of the process. Compare it in
    /// place of the device: see `next_device_generation`.
    pub fn device_generation(&self) -> u64 {
        self.device_generation
    }

    /// The device-wide error state, shared with renderers on this device.
    pub fn errors(&self) -> &Arc<DeviceErrorState> {
        &self.errors
    }
}

/// Tells whether a window tries the adapter. A software adapter passes only when
/// `WGPU_ADAPTER_NAME` names it or software is allowed. The policy sees only the
/// adapters that pass that rule.
#[cfg(not(target_family = "wasm"))]
fn admitted(
    info: &wgpu::AdapterInfo,
    named: bool,
    reject_software: bool,
    policy: Option<&dyn AdapterPolicy>,
) -> bool {
    if reject_software && info.device_type == wgpu::DeviceType::Cpu && !named {
        log::info!(
            "Skipping software renderer: {} ({:?})",
            info.name,
            info.backend
        );
        return false;
    }
    if policy.is_some_and(|policy| !policy.admit(info, named)) {
        log::info!(
            "Skipping adapter that the app refused: {} ({:?})",
            info.name,
            info.backend
        );
        return false;
    }
    true
}

/// The sort key of an adapter: a lower key goes first.
#[cfg(not(target_family = "wasm"))]
fn adapter_rank(
    info: &wgpu::AdapterInfo,
    adapter_name: Option<&str>,
    device_id_filter: Option<u32>,
    compositor_gpu: Option<&CompositorGpuHint>,
    policy: Option<&dyn AdapterPolicy>,
    prefer_integrated: bool,
) -> (u8, u8, u8, u8, u8, u8) {
    let name_match =
        u8::from(!adapter_name.is_some_and(|name| adapter_name_matches(&info.name, name)));
    // Backends like OpenGL report device=0 for all adapters, so
    // device-based matching is only meaningful when non-zero.
    let device_known = info.device != 0;
    let user_override: u8 = match device_id_filter {
        Some(id) if device_known && info.device == id => 0,
        _ => 1,
    };
    let preferred = u8::from(!policy.is_some_and(|policy| policy.prefers(info)));
    let compositor_match: u8 = match compositor_gpu {
        Some(hint)
            if device_known && info.vendor == hint.vendor_id && info.device == hint.device_id =>
        {
            0
        }
        _ => 1,
    };
    let type_priority = device_type_priority(info.device_type, prefer_integrated);
    let backend_priority: u8 = match info.backend {
        wgpu::Backend::Vulkan | wgpu::Backend::Metal | wgpu::Backend::Dx12 => 0,
        _ => 1,
    };

    (
        name_match,
        user_override,
        preferred,
        compositor_match,
        type_priority,
        backend_priority,
    )
}

/// The error of a context that did not start.
#[cfg(not(target_family = "wasm"))]
#[derive(Debug)]
pub(crate) enum ContextError {
    /// No adapter has a name that contains `WGPU_ADAPTER_NAME`, the value of the field.
    NoAdapterNamed(String),
    Uncategorized(anyhow::Error),
}

#[cfg(not(target_family = "wasm"))]
impl From<anyhow::Error> for ContextError {
    fn from(error: anyhow::Error) -> Self {
        Self::Uncategorized(error)
    }
}

#[cfg(not(target_family = "wasm"))]
impl std::fmt::Display for ContextError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoAdapterNamed(name) => write!(
                f,
                "No GPU adapter has a name that contains WGPU_ADAPTER_NAME={name:?}"
            ),
            Self::Uncategorized(error) => write!(f, "{error:#}"),
        }
    }
}

#[cfg(not(target_family = "wasm"))]
impl std::error::Error for ContextError {}

/// Tells whether `adapter` contains `name`, case-insensitive.
#[cfg(not(target_family = "wasm"))]
fn adapter_name_matches(adapter: &str, name: &str) -> bool {
    adapter.to_lowercase().contains(&name.to_lowercase())
}

/// The rank of an adapter of the given type. A lower rank is tried first.
///
/// With `prefer_integrated`, the integrated GPU comes first. The Metal backend
/// reports a GPU with unified memory as integrated, and the other GPUs, e.g. the
/// discrete GPU of an Intel Mac or an eGPU, as discrete. The integrated GPU uses
/// less power, and it cannot be unplugged. Elsewhere the discrete GPU comes
/// first. "Other" ranks above "Virtual" because OpenGL seems to count as "Other".
#[cfg(not(target_family = "wasm"))]
fn device_type_priority(device_type: wgpu::DeviceType, prefer_integrated: bool) -> u8 {
    match device_type {
        wgpu::DeviceType::DiscreteGpu => u8::from(prefer_integrated),
        wgpu::DeviceType::IntegratedGpu => u8::from(!prefer_integrated),
        wgpu::DeviceType::Other => 2,
        wgpu::DeviceType::VirtualGpu => 3,
        wgpu::DeviceType::Cpu => 4,
    }
}

#[cfg(not(target_family = "wasm"))]
fn parse_pci_id(id: &str) -> anyhow::Result<u32> {
    let mut id = id.trim();

    if id.starts_with("0x") || id.starts_with("0X") {
        id = &id[2..];
    }
    let is_hex_string = id.chars().all(|c| c.is_ascii_hexdigit());
    let is_4_chars = id.len() == 4;
    anyhow::ensure!(
        is_4_chars && is_hex_string,
        "Expected a 4 digit PCI ID in hexadecimal format"
    );

    u32::from_str_radix(id, 16).context("parsing PCI ID as hex")
}

/// Each backend of `backends` as a group of its own: DX12, Vulkan and GL first, then the
/// others.
#[cfg(not(target_family = "wasm"))]
fn one_backend_each(backends: wgpu::Backends) -> Vec<wgpu::Backends> {
    const PREFERRED: [wgpu::Backends; 3] = [
        wgpu::Backends::DX12,
        wgpu::Backends::VULKAN,
        wgpu::Backends::GL,
    ];
    let mut groups: Vec<_> = backends.iter().collect();
    groups.sort_by_key(|group| {
        PREFERRED
            .iter()
            .position(|preferred| preferred == group)
            .unwrap_or(PREFERRED.len())
    });
    groups
}

#[cfg(test)]
mod tests {
    use super::{
        CompositorGpuHint, DeviceErrorState, adapter_name_matches, adapter_rank, admitted,
        device_type_priority, one_backend_each, parse_pci_id,
    };
    use crate::AdapterPolicy;
    use parking_lot::Mutex;

    /// A policy that refuses the adapters with one name, prefers the adapters with
    /// another, and keeps the names it saw.
    struct NamePolicy {
        refused: &'static str,
        preferred: &'static str,
        seen: Mutex<Vec<(String, bool)>>,
    }

    impl NamePolicy {
        fn new(refused: &'static str, preferred: &'static str) -> Self {
            Self {
                refused,
                preferred,
                seen: Mutex::new(Vec::new()),
            }
        }
    }

    impl AdapterPolicy for NamePolicy {
        fn admit(&self, info: &wgpu::AdapterInfo, named: bool) -> bool {
            self.seen.lock().push((info.name.clone(), named));
            info.name != self.refused
        }

        fn failed(&self, _: &wgpu::AdapterInfo) {}

        fn prefers(&self, info: &wgpu::AdapterInfo) -> bool {
            info.name == self.preferred
        }
    }

    #[test]
    fn the_policy_sees_each_adapter_that_passes_the_software_rule() {
        let adapter = |name: &str, device_type| wgpu::AdapterInfo {
            name: name.to_owned(),
            ..wgpu::AdapterInfo::new(device_type, wgpu::Backend::Vulkan)
        };
        let gpu = adapter("GPU", wgpu::DeviceType::DiscreteGpu);
        let crashing = adapter("Crashing GPU", wgpu::DeviceType::IntegratedGpu);
        let software = adapter("llvmpipe", wgpu::DeviceType::Cpu);
        let policy = NamePolicy::new("Crashing GPU", "");

        assert!(admitted(&gpu, false, true, Some(&policy)));
        assert!(!admitted(&crashing, false, true, Some(&policy)));
        assert!(!admitted(&software, false, true, Some(&policy)));
        assert!(admitted(&software, true, true, Some(&policy)));
        assert!(admitted(&crashing, false, true, None));
        assert_eq!(
            *policy.seen.lock(),
            [
                ("GPU".to_owned(), false),
                ("Crashing GPU".to_owned(), false),
                ("llvmpipe".to_owned(), true),
            ]
        );
    }

    /// A hybrid laptop: the integrated GPU drives the display, the discrete GPU
    /// is idle.
    #[test]
    fn a_hybrid_laptop_ranks_its_gpus() {
        let adapter = |name: &str, vendor, device, device_type| wgpu::AdapterInfo {
            name: name.to_owned(),
            vendor,
            device,
            ..wgpu::AdapterInfo::new(device_type, wgpu::Backend::Vulkan)
        };
        let intel = adapter(
            "Intel(R) UHD Graphics",
            0x8086,
            0xa7a0,
            wgpu::DeviceType::IntegratedGpu,
        );
        let nvidia = adapter(
            "NVIDIA GeForce RTX 4070 Laptop GPU",
            0x10de,
            0x28e0,
            wgpu::DeviceType::DiscreteGpu,
        );
        let ranked = |name, device_id_filter, hint, policy: Option<&dyn AdapterPolicy>| {
            [&intel, &nvidia]
                .into_iter()
                .min_by_key(|info| adapter_rank(info, name, device_id_filter, hint, policy, false))
                .unwrap()
                .device
        };
        let first = |name, device_id_filter, hint| ranked(name, device_id_filter, hint, None);
        let display = CompositorGpuHint {
            vendor_id: 0x8086,
            device_id: 0xa7a0,
        };

        assert_eq!(first(None, None, None), nvidia.device);
        assert_eq!(first(None, None, Some(&display)), intel.device);
        assert_eq!(first(None, Some(0x28e0), Some(&display)), nvidia.device);
        assert_eq!(first(Some("rtx"), None, Some(&display)), nvidia.device);
        assert_eq!(first(Some("uhd"), Some(0x28e0), None), intel.device);
        assert_eq!(first(Some("radeon"), None, None), nvidia.device);
        let prefers_intel = NamePolicy::new("", "Intel(R) UHD Graphics");
        let prefers_intel = Some(&prefers_intel as &dyn AdapterPolicy);
        assert_eq!(ranked(None, None, None, prefers_intel), intel.device);
        let prefers_nvidia = NamePolicy::new("", "NVIDIA GeForce RTX 4070 Laptop GPU");
        let prefers_nvidia = Some(&prefers_nvidia as &dyn AdapterPolicy);
        assert_eq!(
            ranked(None, None, Some(&display), prefers_nvidia),
            nvidia.device,
            "the preference of the app goes before the display GPU"
        );
        assert_eq!(
            ranked(None, Some(0x28e0), None, prefers_intel),
            nvidia.device,
            "ZED_DEVICE_ID goes before the preference of the app"
        );
        assert!(adapter_name_matches(&intel.name, "intel(r) uhd"));
        assert!(!adapter_name_matches(&intel.name, "radeon"));
    }

    #[test]
    fn each_backend_gets_an_instance_of_its_own() {
        use wgpu::Backends;
        assert_eq!(
            one_backend_each(Backends::DX12 | Backends::VULKAN),
            [Backends::DX12, Backends::VULKAN]
        );
        assert_eq!(
            one_backend_each(Backends::all()),
            [
                Backends::DX12,
                Backends::VULKAN,
                Backends::GL,
                Backends::NOOP,
                Backends::METAL,
                Backends::BROWSER_WEBGPU,
            ]
        );
        assert_eq!(one_backend_each(Backends::DX12), [Backends::DX12]);
        assert!(one_backend_each(Backends::empty()).is_empty());
    }

    #[test]
    fn apple_tries_the_integrated_gpu_first() {
        let order = |prefer_integrated| {
            let mut types = [
                wgpu::DeviceType::Cpu,
                wgpu::DeviceType::DiscreteGpu,
                wgpu::DeviceType::IntegratedGpu,
            ];
            types.sort_by_key(|&device_type| device_type_priority(device_type, prefer_integrated));
            types
        };
        assert_eq!(
            order(true),
            [
                wgpu::DeviceType::IntegratedGpu,
                wgpu::DeviceType::DiscreteGpu,
                wgpu::DeviceType::Cpu
            ]
        );
        assert_eq!(
            order(false),
            [
                wgpu::DeviceType::DiscreteGpu,
                wgpu::DeviceType::IntegratedGpu,
                wgpu::DeviceType::Cpu
            ]
        );
    }

    #[test]
    fn device_errors_are_observed_independently() {
        let errors = DeviceErrorState::default();
        let mut first = 0;
        let mut second = 0;
        assert_eq!(errors.observe_error(&mut first), None);
        errors.record("first".into());
        assert_eq!(errors.observe_error(&mut first).as_deref(), Some("first"));
        assert_eq!(errors.observe_error(&mut first), None);
        assert_eq!(errors.observe_error(&mut second).as_deref(), Some("first"));
        assert_eq!(errors.observe_error(&mut second), None);

        errors.record("second".into());
        assert_eq!(errors.observe_error(&mut second).as_deref(), Some("second"));
        assert_eq!(errors.observe_error(&mut first).as_deref(), Some("second"));
        assert_eq!(errors.observe_error(&mut first), None);
        assert_eq!(errors.observe_error(&mut second), None);
    }

    #[test]
    fn device_errors_coalesce_and_new_observers_see_latest() {
        let errors = DeviceErrorState::default();
        errors.record("older".into());
        errors.record("latest".into());
        let mut generation = 0;
        assert_eq!(
            errors.observe_error(&mut generation).as_deref(),
            Some("latest")
        );
        assert_eq!(errors.observe_error(&mut generation), None);

        let replacement = DeviceErrorState::default();
        replacement.record("replacement".into());
        generation = 0;
        assert_eq!(
            replacement.observe_error(&mut generation).as_deref(),
            Some("replacement")
        );
        assert_eq!(replacement.observe_error(&mut generation), None);
    }

    #[test]
    fn test_parse_device_id() {
        assert!(parse_pci_id("0xABCD").is_ok());
        assert!(parse_pci_id("ABCD").is_ok());
        assert!(parse_pci_id("abcd").is_ok());
        assert!(parse_pci_id("1234").is_ok());
        assert!(parse_pci_id("123").is_err());
        assert_eq!(
            parse_pci_id(&format!("{:x}", 0x1234)).unwrap(),
            parse_pci_id(&format!("{:X}", 0x1234)).unwrap(),
        );

        assert_eq!(
            parse_pci_id(&format!("{:#x}", 0x1234)).unwrap(),
            parse_pci_id(&format!("{:#X}", 0x1234)).unwrap(),
        );
    }
}
