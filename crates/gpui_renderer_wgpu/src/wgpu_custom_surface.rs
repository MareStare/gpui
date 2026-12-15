//! Custom surfaces: code outside the renderer draws into the frame at the
//! place of a surface in the scene.

use std::rc::Rc;

use gpui::{Bounds, CustomSurface, DevicePixels, PaintSurface, ScaledPixels, Size, SurfaceContent};

/// Draws a custom surface into the frame of the wgpu renderer.
pub trait WgpuSurface: 'static {
    /// Records the commands that draw the surface. The target holds the
    /// frame up to the surface. No render pass is open.
    fn draw(&self, frame: WgpuSurfaceFrame<'_>);
}

/// The frame that a custom surface draws into.
pub struct WgpuSurfaceFrame<'a> {
    pub device: &'a wgpu::Device,

    /// Changes when the renderer makes a new device, e.g. after a lost device.
    /// Compare it in place of `device`: wgpu can compare a new device as equal
    /// to the lost one.
    pub device_generation: u64,

    pub queue: &'a wgpu::Queue,
    pub encoder: &'a mut wgpu::CommandEncoder,
    pub target: &'a wgpu::TextureView,
    pub target_format: wgpu::TextureFormat,
    pub target_size: Size<DevicePixels>,

    /// The bounds of the surface in device pixels.
    pub bounds: Bounds<ScaledPixels>,

    /// The visible part of the window in device pixels.
    pub content_mask: Bounds<ScaledPixels>,
}

/// The content of a custom surface that the wgpu renderer draws.
pub fn wgpu_custom_surface(surface: Rc<dyn WgpuSurface>) -> CustomSurface {
    Rc::new(surface)
}

/// The content of a surface that this renderer draws with code outside it.
pub(crate) fn as_wgpu_surface(surface: &PaintSurface) -> Option<&Rc<dyn WgpuSurface>> {
    match &surface.content {
        SurfaceContent::Custom(content) => content.downcast_ref(),
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        SurfaceContent::ImageBuffer(_) => None,
    }
}
