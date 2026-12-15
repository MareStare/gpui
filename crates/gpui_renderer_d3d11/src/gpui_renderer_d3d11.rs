#![cfg(target_os = "windows")]

mod directx_atlas;
mod directx_devices;
mod directx_renderer;

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use anyhow::{Context, Result};
use parking_lot::Mutex;
use windows::Win32::Foundation::HWND;

use directx_devices::{DirectXDevices, try_to_recover_from_device_lost};
pub use directx_renderer::D3D11Renderer;

/// Text rendering preferences used by the D3D11 glyph shaders.
#[derive(Clone, Copy)]
pub struct FontRenderingParams {
    pub gamma_ratios: [f32; 4],
    pub grayscale_enhanced_contrast: f32,
    pub subpixel_enhanced_contrast: f32,
    pub is_bgr: bool,
}

/// Shared D3D11 devices for windows in one graphics session.
#[derive(Clone)]
pub struct D3D11Session {
    /// The devices of the windows. The first renderer creates them, so a session
    /// whose windows draw with another renderer creates no device. The snapshots
    /// of a session share them.
    devices: Arc<Mutex<Option<DirectXDevices>>>,
    disable_direct_composition: bool,
    invalidate_devices: Arc<AtomicBool>,
}

impl D3D11Session {
    /// Creates the session of the windows of a platform instance. It creates no
    /// device.
    pub fn new(disable_direct_composition: bool) -> Result<Self> {
        Ok(Self {
            devices: Arc::default(),
            disable_direct_composition,
            invalidate_devices: Arc::new(AtomicBool::new(false)),
        })
    }

    /// The devices of the session. It creates them when there are none yet.
    fn devices(&self) -> Result<DirectXDevices> {
        let mut devices = self.devices.lock();
        if let Some(devices) = &*devices {
            return Ok(devices.clone());
        }
        let created = DirectXDevices::new().context("Creating DirectX devices")?;
        *devices = Some(created.clone());
        Ok(created)
    }

    /// Whether windows need a DirectComposition presentation target.
    pub fn uses_direct_composition(&self) -> bool {
        !self.disable_direct_composition
    }

    /// Creates the renderer for a window with the platform's font preferences.
    pub fn create_renderer(
        &self,
        hwnd: HWND,
        font_params: FontRenderingParams,
    ) -> Result<D3D11Renderer> {
        D3D11Renderer::new(
            hwnd,
            &self.devices()?,
            self.disable_direct_composition,
            font_params,
            self.invalidate_devices.clone(),
        )
        .context("Creating DirectX renderer")
    }

    /// Rebuilds one window's resources using the recovered session's devices.
    pub fn recover_renderer(&self, renderer: &mut D3D11Renderer) -> Result<()> {
        renderer.handle_device_lost(&self.devices()?)
    }

    /// True for snapshots of the same session, including after device replacement.
    pub fn same_session(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.invalidate_devices, &other.invalidate_devices)
    }

    /// Returns a check for the frame thread. On device loss the callback receives
    /// the replacement session snapshot to install before drawing again. It checks
    /// nothing while the session has no devices.
    pub fn device_monitor(
        &self,
        on_recovered: impl Fn(&D3D11Session) + Send + 'static,
    ) -> impl FnMut() -> Result<()> + Send + 'static {
        let graphics = self.clone();
        move || {
            let Some(device) = graphics
                .devices
                .lock()
                .as_ref()
                .map(|devices| devices.device.clone())
            else {
                return Ok(());
            };
            let device_lost = unsafe { device.GetDeviceRemovedReason() };
            if let Err(error) = device_lost {
                log::error!("DirectX device lost detected: {error:?}");
            } else if !graphics.invalidate_devices.swap(false, Ordering::Acquire) {
                return Ok(());
            }

            // Recreating the device too soon after loss can leave windows blank.
            std::thread::sleep(Duration::from_millis(350));
            let devices = try_to_recover_from_device_lost(|| {
                DirectXDevices::new()
                    .context("Failed to recreate new DirectX devices after device lost")
            })?;
            *graphics.devices.lock() = Some(devices);
            log::info!("DirectX devices successfully recreated.");

            on_recovered(&graphics);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::D3D11Session;

    #[test]
    fn a_session_creates_its_devices_for_its_first_renderer() {
        let session = D3D11Session::new(false).unwrap();
        let mut monitor = session.device_monitor(|_| panic!("the session recovered"));
        monitor().unwrap();
        assert!(session.devices.lock().is_none());

        session.devices().unwrap();
        let snapshot = session.clone();
        assert!(snapshot.devices.lock().is_some());
        monitor().unwrap();
    }
}
