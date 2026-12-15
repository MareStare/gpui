//! The renderer of a native window, for the platforms that also have a native
//! renderer. The default is wgpu. `GPUI_RENDERER` can pick the native renderer, and
//! a window whose wgpu renderer fails to start uses the native renderer too. The wgpu
//! renderers of a thread share one device. It drops with the last of them.

use std::cell::RefCell;
use std::rc::{Rc, Weak};
use std::sync::Arc;

use anyhow::{Context as _, Result};
use gpui::{DevicePixels, GpuFailure, GpuMemoryReader, GpuSpecs, PlatformAtlas, Scene, Size};
use raw_window_handle::{HasDisplayHandle, HasWindowHandle};

use crate::renderer_choice::wgpu_requested;
use crate::startup_log::{StartedRenderer, time_window_renderer};
use crate::wgpu_context::ContextError;
use crate::wgpu_renderer::{SurfaceSource, WindowSource};
use crate::{GpuContext, WgpuContext, WgpuRenderer, WgpuSurfaceConfig};

/// The native renderer of a platform.
pub trait NativeRenderer {
    /// The value of `GPUI_RENDERER` that picks the renderer. The startup log names the
    /// renderer `native:<NAME>`.
    const NAME: &'static str;

    /// What the wgpu renderer of the platform draws to. It lives as long as the wgpu
    /// renderer.
    type WgpuTarget;

    fn sprite_atlas(&self) -> Arc<dyn PlatformAtlas>;

    fn draw(&mut self, scene: &Scene);

    /// Submits a render of the scene to an image of the size of the window.
    fn render_to_pending_image(&mut self, scene: &Scene) -> Result<gpui::PendingImage>;

    /// Resizes the drawable of the window.
    fn resize(&mut self, size: Size<DevicePixels>);

    /// Sets whether the window shows what is behind it.
    fn update_transparency(&mut self, transparent: bool);

    /// Reads the memory of the process on the GPU of the renderer. `None` when the
    /// renderer cannot tell it.
    fn gpu_memory_reader(&self) -> Option<GpuMemoryReader>;

    /// The GPU of the renderer. `None` when the renderer cannot tell it.
    fn gpu_specs(&self) -> Option<GpuSpecs>;
}

/// The renderer of a window: wgpu, or the native renderer of the platform.
pub enum WindowRenderer<N: NativeRenderer> {
    Wgpu {
        renderer: WgpuWindowRenderer,

        /// Drops after `renderer`.
        target: N::WgpuTarget,
    },
    Native(N),
}

impl<N: NativeRenderer> WindowRenderer<N> {
    /// Whether windows start with the wgpu renderer, unless it fails.
    pub fn wgpu_requested() -> bool {
        wgpu_requested(N::NAME)
    }

    /// Starts the renderer of a window, and logs the time of the start. It starts the
    /// wgpu renderer with `new_wgpu`, unless `GPUI_RENDERER` picks the native renderer.
    /// It starts the native renderer with `new_native` in that case, and when the wgpu
    /// renderer fails to start for another reason than a missing adapter of
    /// `WGPU_ADAPTER_NAME`.
    pub fn start(
        new_wgpu: impl FnOnce() -> Result<(WgpuWindowRenderer, N::WgpuTarget)>,
        new_native: impl FnOnce() -> Result<N>,
    ) -> Result<Self> {
        time_window_renderer(
            || {
                if Self::wgpu_requested() {
                    match new_wgpu() {
                        Ok((renderer, target)) => return Ok(Self::Wgpu { renderer, target }),
                        Err(error)
                            if matches!(
                                error.downcast_ref(),
                                Some(ContextError::NoAdapterNamed(_))
                            ) =>
                        {
                            return Err(error);
                        }
                        Err(error) => log::error!("Using the {} renderer: {error:#}", N::NAME),
                    }
                }
                new_native().map(Self::Native)
            },
            |renderer| match renderer {
                Self::Wgpu { renderer, .. } => {
                    StartedRenderer::Wgpu(renderer.renderer().backend_name())
                }
                Self::Native(_) => StartedRenderer::Native(N::NAME),
            },
        )
    }

    pub fn native_mut(&mut self) -> Option<&mut N> {
        match self {
            Self::Wgpu { .. } => None,
            Self::Native(renderer) => Some(renderer),
        }
    }

    /// Whether the renderer draws the custom surfaces of the scene.
    pub fn draws_custom_surfaces(&self) -> bool {
        matches!(self, Self::Wgpu { .. })
    }

    /// Tells whether the next frame must build the scene again, and clears the flag.
    pub fn take_force_render(&mut self) -> bool {
        match self {
            Self::Wgpu { renderer, .. } => renderer.take_force_render(),
            Self::Native(_) => false,
        }
    }

    /// The GPU error that stays after the wgpu renderer dropped its GPU caches to
    /// recover. A native renderer has none.
    pub fn gpu_failure(&self) -> Option<GpuFailure> {
        match self {
            Self::Wgpu { renderer, .. } => renderer.renderer().gpu_failure(),
            Self::Native(_) => None,
        }
    }

    /// Reads the memory of the process on the GPU of the renderer.
    pub fn gpu_memory_reader(&self) -> Option<GpuMemoryReader> {
        match self {
            Self::Wgpu { renderer, .. } => renderer.renderer().gpu_memory_reader(),
            Self::Native(renderer) => renderer.gpu_memory_reader(),
        }
    }

    /// The GPU of the renderer. `None` once the wgpu renderer released its GPU
    /// resources.
    pub fn gpu_specs(&self) -> Option<GpuSpecs> {
        match self {
            Self::Wgpu { renderer, .. } => renderer.renderer().gpu_specs(),
            Self::Native(renderer) => renderer.gpu_specs(),
        }
    }

    pub fn sprite_atlas(&self) -> Arc<dyn PlatformAtlas> {
        match self {
            Self::Wgpu { renderer, .. } => renderer.renderer().sprite_atlas().clone(),
            Self::Native(renderer) => renderer.sprite_atlas(),
        }
    }

    /// Draws the scene. The wgpu renderer recovers from a lost device here: see
    /// `take_force_render`.
    pub fn draw(&mut self, scene: &Scene) {
        match self {
            Self::Wgpu { renderer, .. } => renderer.draw(scene),
            Self::Native(renderer) => renderer.draw(scene),
        }
    }

    /// Submits a render of the scene to an image of the size of the window.
    pub fn render_to_pending_image(&mut self, scene: &Scene) -> Result<gpui::PendingImage> {
        match self {
            Self::Wgpu { renderer, .. } => renderer.render_to_pending_image(scene),
            Self::Native(renderer) => renderer.render_to_pending_image(scene),
        }
    }

    /// Releases the GPU resources of the wgpu renderer before the window goes. A native
    /// renderer releases its resources when it drops.
    pub fn destroy(&mut self) {
        if let Self::Wgpu { renderer, .. } = self {
            renderer.renderer_mut().destroy();
        }
    }

    pub fn resize(&mut self, size: Size<DevicePixels>) {
        match self {
            Self::Wgpu { renderer, .. } => renderer.renderer_mut().update_drawable_size(size),
            Self::Native(renderer) => renderer.resize(size),
        }
    }

    /// Sets whether the window shows what is behind it. The wgpu renderer sets the alpha
    /// mode of the surface. A surface that offers only an opaque alpha mode stays opaque.
    pub fn update_transparency(&mut self, transparent: bool) {
        match self {
            Self::Wgpu { renderer, .. } => renderer.renderer_mut().update_transparency(transparent),
            Self::Native(renderer) => renderer.update_transparency(transparent),
        }
    }
}

thread_local! {
    /// The renderers hold the context. A thread local that held it would drop it at the
    /// end of the thread, possibly after the thread locals of wgpu, and that drop aborts.
    static WINDOW_CONTEXT: RefCell<Weak<RefCell<Option<WgpuContext>>>> = RefCell::default();
}

/// The context of the wgpu renderers of the thread. It is empty when no renderer holds
/// it.
fn window_context() -> GpuContext {
    WINDOW_CONTEXT.with(|shared| {
        let held = shared.borrow().upgrade();
        held.unwrap_or_else(|| {
            let context = GpuContext::default();
            shared.replace(Rc::downgrade(&context));
            context
        })
    })
}

/// The wgpu renderer of a native window. The wgpu window renderers of a thread share
/// one device.
pub struct WgpuWindowRenderer {
    renderer: WgpuRenderer,
}

impl WgpuWindowRenderer {
    /// Creates the renderer of a window. `size` can be a size that the window does
    /// not have yet, e.g. a default size of the system. The first resize gives the
    /// real size.
    pub fn new<W>(window: W, size: Size<DevicePixels>, transparent: bool) -> Result<Self>
    where
        W: HasWindowHandle + HasDisplayHandle + std::fmt::Debug + Send + Sync + Clone + 'static,
    {
        Self::from_source(
            Box::new(WindowSource(window)),
            size,
            transparent,
            wgpu::SurfaceColorSpace::Auto,
        )
    }

    /// Creates a renderer that draws to a `CAMetalLayer`, e.g. the backing layer of
    /// an AppKit view. `size` is as for `new`. wgpu sets `color_space` on the layer.
    ///
    /// # Safety
    /// `layer` must point to a `CAMetalLayer` that lives as long as the renderer.
    #[cfg(target_vendor = "apple")]
    pub unsafe fn new_metal_layer(
        layer: std::ptr::NonNull<std::ffi::c_void>,
        size: Size<DevicePixels>,
        transparent: bool,
        color_space: wgpu::SurfaceColorSpace,
    ) -> Result<Self> {
        let source = crate::wgpu_renderer::MetalLayerSource(layer);
        Self::from_source(Box::new(source), size, transparent, color_space)
    }

    fn from_source(
        source: Box<dyn SurfaceSource>,
        size: Size<DevicePixels>,
        transparent: bool,
        color_space: wgpu::SurfaceColorSpace,
    ) -> Result<Self> {
        let config = surface_config(size, transparent);
        let context = window_context();
        let renderer = WgpuRenderer::new_from_source(context, &*source, config, color_space, None)
            .context("Creating wgpu renderer")?;
        Ok(Self { renderer })
    }

    pub fn renderer(&self) -> &WgpuRenderer {
        &self.renderer
    }

    pub fn renderer_mut(&mut self) -> &mut WgpuRenderer {
        &mut self.renderer
    }

    /// Draws the scene. After a lost device, it makes a new device when a try is due:
    /// see `take_force_render`.
    pub fn draw(&mut self, scene: &Scene) {
        self.renderer.draw(scene);
    }

    /// Tells whether the next frame must build the scene again, and clears the flag.
    pub fn take_force_render(&mut self) -> bool {
        self.renderer.take_force_render()
    }

    pub fn render_to_pending_image(&mut self, scene: &Scene) -> Result<gpui::PendingImage> {
        self.renderer.render_to_pending_image(scene)
    }
}

fn surface_config(size: Size<DevicePixels>, transparent: bool) -> WgpuSurfaceConfig {
    WgpuSurfaceConfig {
        size,
        transparent,
        // The platform paces the frames of the window at the refresh of the display.
        // A present that also waits for a vertical blank makes a frame take two
        // refreshes. Mailbox does not wait. A surface with no Mailbox, such as Metal,
        // falls back to Fifo.
        preferred_present_mode: Some(wgpu::PresentMode::Mailbox),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wgpu_renderer::present_mode;

    /// A native renderer that no test starts.
    struct NoNative;

    impl NativeRenderer for NoNative {
        const NAME: &'static str = "test";
        type WgpuTarget = ();

        fn sprite_atlas(&self) -> Arc<dyn PlatformAtlas> {
            unreachable!()
        }

        fn draw(&mut self, _: &Scene) {}

        fn render_to_pending_image(&mut self, _: &Scene) -> Result<gpui::PendingImage> {
            unreachable!()
        }

        fn resize(&mut self, _: Size<DevicePixels>) {}

        fn update_transparency(&mut self, _: bool) {}

        fn gpu_memory_reader(&self) -> Option<GpuMemoryReader> {
            None
        }

        fn gpu_specs(&self) -> Option<GpuSpecs> {
            None
        }
    }

    #[test]
    fn a_missing_adapter_name_fails_the_start_with_no_native_renderer() {
        let missing = || {
            let error = ContextError::NoAdapterNamed("Missing GPU".to_owned());
            Err(anyhow::Error::new(error).context("Creating wgpu renderer"))
        };
        let started =
            WindowRenderer::<NoNative>::start(missing, || panic!("the native renderer started"));
        let error = started.err().expect("the start fails");
        assert!(format!("{error:#}").contains("Missing GPU"), "{error:#}");

        let started =
            WindowRenderer::<NoNative>::start(|| Err(anyhow::anyhow!("no GPU")), || Ok(NoNative));
        assert!(matches!(started, Ok(WindowRenderer::Native(NoNative))));
    }

    #[test]
    fn a_window_presents_with_no_wait_for_a_vertical_blank() {
        let config = surface_config(Size::default(), false);
        let modes = [wgpu::PresentMode::Fifo, wgpu::PresentMode::Mailbox];
        assert_eq!(
            present_mode(&modes, config.preferred_present_mode),
            wgpu::PresentMode::Mailbox
        );
        assert_eq!(
            present_mode(&[wgpu::PresentMode::Fifo], config.preferred_present_mode),
            wgpu::PresentMode::Fifo
        );
    }
}
