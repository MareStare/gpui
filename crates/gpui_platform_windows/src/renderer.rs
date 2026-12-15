//! The renderer of a window. The default is the wgpu renderer.
//! `GPUI_RENDERER=dx11` picks the Direct3D 11 renderer. A window whose wgpu
//! renderer fails to start uses the Direct3D 11 renderer too.

use std::{num::NonZeroIsize, sync::Arc};

use anyhow::{Context as _, Result};
use gpui::{
    DevicePixels, GpuMemoryReader, GpuSpecs, PlatformAtlas, Scene, Size, WindowBackgroundAppearance,
};
use gpui_renderer_wgpu::{NativeRenderer, TextContrast, WgpuWindowRenderer, WindowRenderer};
use raw_window_handle as rwh;

use crate::{
    HWND,
    graphics::{GraphicsRenderer, GraphicsSession},
    system_font_rendering_params,
};

pub(crate) type Renderer = WindowRenderer<Direct3D11>;

/// The Direct3D 11 renderer of a window.
pub(crate) struct Direct3D11(pub(crate) GraphicsRenderer);

impl NativeRenderer for Direct3D11 {
    const NAME: &'static str = "dx11";

    /// The wgpu renderer draws to the window itself.
    type WgpuTarget = ();

    fn sprite_atlas(&self) -> Arc<dyn PlatformAtlas> {
        self.0.sprite_atlas()
    }

    fn resize(&mut self, size: Size<DevicePixels>) {
        self.0.resize(size);
    }

    fn gpu_memory_reader(&self) -> Option<GpuMemoryReader> {
        self.0.dxgi_adapter().map(gpui_renderer_wgpu::dxgi_reader)
    }
}

pub(crate) fn new_renderer(
    hwnd: HWND,
    graphics: &GraphicsSession,
    size: Size<DevicePixels>,
) -> Result<Renderer> {
    Renderer::start(
        || Ok((new_wgpu(hwnd, size)?, ())),
        || {
            let font_params = system_font_rendering_params();
            #[cfg(feature = "d3d11")]
            let font_params = font_params.into();
            graphics.create_renderer(hwnd, font_params).map(Direct3D11)
        },
    )
}

fn new_wgpu(hwnd: HWND, size: Size<DevicePixels>) -> Result<WgpuWindowRenderer> {
    // The window can be created with the default size of the system,
    // which is no real size. The first resize gives the real size.
    let mut window = WgpuWindowRenderer::new(RawWindow::new(hwnd), size, false)?;
    let renderer = window.renderer_mut();
    let font_info = system_font_rendering_params();
    renderer.set_text_contrast(TextContrast {
        gamma: font_info.gamma,
        grayscale_enhanced_contrast: font_info.grayscale_enhanced_contrast,
        subpixel_enhanced_contrast: font_info.subpixel_enhanced_contrast,
    });
    renderer.set_subpixel_layout(font_info.is_bgr);
    Ok(window)
}

/// The operations of a window renderer that only Windows has.
pub(crate) trait WindowRendererExt {
    fn draw(
        &mut self,
        scene: &Scene,
        background_appearance: WindowBackgroundAppearance,
    ) -> Result<()>;
    fn render_to_pending_image(
        &mut self,
        scene: &Scene,
        background_appearance: WindowBackgroundAppearance,
    ) -> Result<gpui::PendingImage>;
    fn gpu_specs(&self) -> Result<GpuSpecs>;
}

impl WindowRendererExt for Renderer {
    fn draw(
        &mut self,
        scene: &Scene,
        background_appearance: WindowBackgroundAppearance,
    ) -> Result<()> {
        match self {
            Self::Wgpu { renderer, .. } => {
                renderer.draw(scene);
                Ok(())
            }
            Self::Native(renderer) => renderer.0.draw(scene, background_appearance),
        }
    }

    fn render_to_pending_image(
        &mut self,
        scene: &Scene,
        background_appearance: WindowBackgroundAppearance,
    ) -> Result<gpui::PendingImage> {
        match self {
            Self::Wgpu { renderer, .. } => renderer.render_to_pending_image(scene),
            Self::Native(renderer) => renderer
                .0
                .render_to_image(scene, background_appearance)
                .map(gpui::PendingImage::ready),
        }
    }

    fn gpu_specs(&self) -> Result<GpuSpecs> {
        match self {
            Self::Wgpu { renderer, .. } => renderer
                .renderer()
                .gpu_specs()
                .context("GPU resources released"),
            Self::Native(renderer) => renderer.0.gpu_specs(),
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
