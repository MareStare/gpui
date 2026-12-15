//! The renderer of a window. The default is the wgpu renderer.
//! `GPUI_RENDERER=dx11` picks the Direct3D 11 renderer. A window whose wgpu
//! renderer fails to start uses the Direct3D 11 renderer too.

use std::{num::NonZeroIsize, rc::Rc, sync::Arc};

use anyhow::{Context as _, Result};
use gpui::{DevicePixels, GpuSpecs, PlatformAtlas, Scene, Size, WindowBackgroundAppearance};
use gpui_renderer_wgpu::{
    GpuContext, TextContrast, WgpuRenderer, WgpuSurfaceConfig, wgpu_requested,
};
use raw_window_handle as rwh;

use crate::{
    HWND,
    graphics::{GraphicsRenderer, GraphicsSession},
    system_font_rendering_params,
};

pub(crate) enum WindowRenderer {
    DirectX(GraphicsRenderer),
    Wgpu(WgpuRenderer),
}

thread_local! {
    /// The windows of the thread share one wgpu device.
    static WGPU_CONTEXT: GpuContext = Rc::default();
}

impl WindowRenderer {
    pub(crate) fn new(
        hwnd: HWND,
        graphics: &GraphicsSession,
        size: Size<DevicePixels>,
    ) -> Result<Self> {
        if wgpu_requested("dx11") {
            match Self::new_wgpu(hwnd, size) {
                Ok(renderer) => return Ok(renderer),
                Err(error) => log::error!("{error:#}: falling back to Direct3D 11"),
            }
        }
        let font_params = system_font_rendering_params();
        #[cfg(feature = "d3d11")]
        let font_params = font_params.into();
        Ok(Self::DirectX(graphics.create_renderer(hwnd, font_params)?))
    }

    fn new_wgpu(hwnd: HWND, size: Size<DevicePixels>) -> Result<Self> {
        // The window can be created with the default size of the system,
        // which is no real size. The first resize gives the real size.
        let valid = |side: DevicePixels| (1..=16384).contains(&side.0);
        let size = if valid(size.width) && valid(size.height) {
            size
        } else {
            Size::new(DevicePixels(1), DevicePixels(1))
        };
        let config = WgpuSurfaceConfig {
            size,
            transparent: false,
            preferred_present_mode: None,
        };
        let context = WGPU_CONTEXT.with(Rc::clone);
        let mut renderer = WgpuRenderer::new(context, &RawWindow::new(hwnd), config, None)
            .context("Creating wgpu renderer")?;
        let font_info = system_font_rendering_params();
        renderer.set_text_contrast(TextContrast {
            gamma: font_info.gamma,
            grayscale_enhanced_contrast: font_info.grayscale_enhanced_contrast,
            subpixel_enhanced_contrast: font_info.subpixel_enhanced_contrast,
        });
        renderer.set_subpixel_layout(font_info.is_bgr);
        Ok(Self::Wgpu(renderer))
    }

    /// Whether the renderer draws the custom surfaces of the scene.
    pub(crate) const fn draws_custom_surfaces(&self) -> bool {
        matches!(self, Self::Wgpu(_))
    }

    pub(crate) fn draw(
        &mut self,
        scene: &Scene,
        background_appearance: WindowBackgroundAppearance,
    ) -> Result<()> {
        match self {
            Self::DirectX(renderer) => renderer.draw(scene, background_appearance),
            Self::Wgpu(renderer) => {
                renderer.draw(scene);
                Ok(())
            }
        }
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn render_to_image(
        &mut self,
        scene: &Scene,
        background_appearance: WindowBackgroundAppearance,
    ) -> Result<image::RgbaImage> {
        match self {
            Self::DirectX(renderer) => renderer.render_to_image(scene, background_appearance),
            Self::Wgpu(_) => anyhow::bail!("The wgpu renderer renders to no image"),
        }
    }

    pub(crate) fn sprite_atlas(&self) -> Arc<dyn PlatformAtlas> {
        match self {
            Self::DirectX(renderer) => renderer.sprite_atlas(),
            Self::Wgpu(renderer) => renderer.sprite_atlas().clone(),
        }
    }

    pub(crate) fn gpu_specs(&self) -> Result<GpuSpecs> {
        match self {
            Self::DirectX(renderer) => renderer.gpu_specs(),
            Self::Wgpu(renderer) => renderer.gpu_specs().context("GPU resources released"),
        }
    }

    pub(crate) fn resize(&mut self, size: Size<DevicePixels>) {
        match self {
            Self::DirectX(renderer) => renderer.resize(size),
            Self::Wgpu(renderer) => renderer.update_drawable_size(size),
        }
    }

    pub(crate) fn handle_device_lost(&mut self, graphics: &GraphicsSession) -> Result<()> {
        match self {
            Self::DirectX(renderer) => graphics.recover_renderer(renderer),
            // The wgpu renderer has its own device.
            Self::Wgpu(_) => Ok(()),
        }
    }

    pub(crate) fn mark_drawable(&mut self) {
        match self {
            Self::DirectX(renderer) => renderer.mark_drawable(),
            Self::Wgpu(_) => {}
        }
    }
}

/// The window handle that the wgpu surface keeps.
#[derive(Clone, Copy, Debug)]
struct RawWindow {
    hwnd: isize,
    hinstance: isize,
}

impl RawWindow {
    fn new(hwnd: HWND) -> Self {
        Self {
            hwnd: hwnd.0 as isize,
            hinstance: crate::get_module_handle().0 as isize,
        }
    }
}

impl rwh::HasWindowHandle for RawWindow {
    fn window_handle(&self) -> Result<rwh::WindowHandle<'_>, rwh::HandleError> {
        let hwnd = NonZeroIsize::new(self.hwnd).ok_or(rwh::HandleError::Unavailable)?;
        let mut handle = rwh::Win32WindowHandle::new(hwnd);
        // Vulkan needs the module of the window.
        handle.hinstance = NonZeroIsize::new(self.hinstance);
        let raw = handle.into();
        // SAFETY: the window outlives its renderer.
        Ok(unsafe { rwh::WindowHandle::borrow_raw(raw) })
    }
}

impl rwh::HasDisplayHandle for RawWindow {
    fn display_handle(&self) -> Result<rwh::DisplayHandle<'_>, rwh::HandleError> {
        Ok(rwh::DisplayHandle::windows())
    }
}
