//! Renders to a texture in place of a surface and reads the pixels back on any thread.

#[cfg(any(test, feature = "bench-support", feature = "test-support"))]
use super::FrameQueries;
use super::{TextRendering, WgpuRendererCore};
use crate::DeviceErrorState;
use anyhow::{Context as _, Result};
use gpui::{DevicePixels, Scene, Size};
use parking_lot::Mutex;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError};

/// A texture that a frame renders to in place of a surface, and that copies back to the CPU.
pub(super) struct OffscreenTarget {
    pub(super) texture: wgpu::Texture,
    view: wgpu::TextureView,

    /// A readback buffer that no image uses. The first copy to a new buffer costs the CPU
    /// some milliseconds on some drivers, as the driver commits its memory.
    pub(super) spare_buffer: Arc<Mutex<Option<wgpu::Buffer>>>,
}

impl OffscreenTarget {
    pub(super) fn new(core: &WgpuRendererCore, size: Size<DevicePixels>) -> Result<Self> {
        core.check_target_size(size)?;
        let texture = core
            .resources
            .device
            .create_texture(&wgpu::TextureDescriptor {
                label: Some("offscreen_render_target"),
                size: wgpu::Extent3d {
                    width: size.width.0 as u32,
                    height: size.height.0 as u32,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: core.target_format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
                texture_binding_view_dimension: None,
            });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        Ok(Self {
            texture,
            view,
            spare_buffer: Arc::default(),
        })
    }

    pub(super) fn size(&self) -> Size<DevicePixels> {
        Size {
            width: DevicePixels(self.texture.width() as i32),
            height: DevicePixels(self.texture.height() as i32),
        }
    }

    /// Renders the scene to the target. The arguments after `scene` are as for
    /// `WgpuRendererCore::render_frame`.
    #[cfg(any(test, feature = "bench-support", feature = "test-support"))]
    pub(super) fn render(
        &self,
        core: &mut WgpuRendererCore,
        scene: &Scene,
        text: &TextRendering,
        clear_color: wgpu::Color,
        queries: Option<&mut (dyn FrameQueries + 'static)>,
    ) -> Result<()> {
        core.render_frame(
            scene,
            text,
            &self.view,
            self.size(),
            clear_color,
            queries,
            |_| {},
        )?;
        Ok(())
    }

    /// Renders the scene to the target and copies the target to a buffer that the CPU
    /// reads, in one submission: on some drivers a second submission waits until the GPU
    /// is done with the first. It fails on a GPU error of this render. The errors of other
    /// work on the device do not count. The image waits for the GPU and fails when the
    /// device is lost.
    pub(super) fn render_to_image(
        &self,
        core: &mut WgpuRendererCore,
        scene: &Scene,
        text: &TextRendering,
        clear_color: wgpu::Color,
    ) -> Result<gpui::PendingImage> {
        let readback = Readback::new(core, self)?;
        let device = Arc::clone(&core.resources.device);
        // The error scopes of wgpu are thread-local. They see only the calls of this
        // render.
        let scopes = [
            wgpu::ErrorFilter::Validation,
            wgpu::ErrorFilter::OutOfMemory,
            wgpu::ErrorFilter::Internal,
        ]
        .map(|filter| device.push_error_scope(filter));
        let rendered = core.render_frame(
            scene,
            text,
            &self.view,
            self.size(),
            clear_color,
            None,
            |encoder| readback.record_copy(encoder),
        );
        // A scope pops after each scope that was pushed after it.
        let mut error = None;
        for scope in scopes.into_iter().rev() {
            error = gpui::block_on(scope.pop()).or(error);
        }
        rendered?;
        if let Some(error) = error {
            anyhow::bail!("GPU error while rendering to an image: {error}");
        }
        Ok(readback.finish())
    }
}

/// A copy of a texture in a buffer that the CPU maps once the GPU is done.
struct Readback {
    device: Arc<wgpu::Device>,
    texture: wgpu::Texture,
    buffer: wgpu::Buffer,

    /// Gets `buffer` back after the read, for the next copy of `texture`.
    spare_buffer: Arc<Mutex<Option<wgpu::Buffer>>>,
    bytes_per_row: u32,

    /// The size of a row in `buffer`, which wgpu aligns.
    padded_bytes_per_row: u32,
    swap_red_blue: bool,
    errors: Arc<DeviceErrorState>,
}

impl Readback {
    /// The time between two polls of the device.
    const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(1);

    /// Takes a buffer for a copy of all of `target`.
    fn new(core: &WgpuRendererCore, target: &OffscreenTarget) -> Result<Self> {
        let device = &core.resources.device;
        let texture = &target.texture;
        let swap_red_blue = match texture.format() {
            wgpu::TextureFormat::Rgba8Unorm | wgpu::TextureFormat::Rgba8UnormSrgb => false,
            wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Bgra8UnormSrgb => true,
            format => anyhow::bail!("Cannot read back a render target of format {format:?}"),
        };
        let bytes_per_row = texture
            .width()
            .checked_mul(4)
            .context("Render target row size overflowed")?;
        let padded_bytes_per_row = bytes_per_row
            .checked_next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
            .context("Padded row size overflowed")?;
        let buffer_size = u64::from(padded_bytes_per_row)
            .checked_mul(u64::from(texture.height()))
            .context("Readback buffer size overflowed")?;
        anyhow::ensure!(
            buffer_size <= device.limits().max_buffer_size,
            "Readback buffer size {buffer_size} exceeds maximum buffer size {}",
            device.limits().max_buffer_size
        );
        let spare_buffer = target.spare_buffer.lock().take();
        let buffer = spare_buffer.unwrap_or_else(|| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("offscreen_readback_buffer"),
                size: buffer_size,
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            })
        });
        Ok(Self {
            device: Arc::clone(device),
            texture: texture.clone(),
            buffer,
            spare_buffer: Arc::clone(&target.spare_buffer),
            bytes_per_row,
            padded_bytes_per_row,
            swap_red_blue,
            errors: Arc::clone(&core.errors),
        })
    }

    fn record_copy(&self, encoder: &mut wgpu::CommandEncoder) {
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &self.texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &self.buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(self.padded_bytes_per_row),
                    rows_per_image: Some(self.texture.height()),
                },
            },
            self.texture.size(),
        );
    }

    /// Maps the buffer after the submission of the copy.
    fn finish(self) -> gpui::PendingImage {
        let (sender, mapped) = std::sync::mpsc::channel();
        self.buffer
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| {
                // The image can be dropped before the GPU is done.
                sender.send(result).ok();
            });
        gpui::PendingImage::new(move || self.read(&mapped))
    }

    /// Waits for the mapping and copies the pixels to an image.
    fn read(
        self,
        mapped: &Receiver<Result<(), wgpu::BufferAsyncError>>,
    ) -> Result<image::RgbaImage> {
        let Self {
            device,
            texture,
            buffer,
            spare_buffer,
            bytes_per_row,
            padded_bytes_per_row,
            swap_red_blue,
            errors,
        } = self;
        Self::wait_for_mapping(&device, &errors, mapped)?;
        let (width, height) = (texture.width(), texture.height());
        let mapped_data = buffer.slice(..).get_mapped_range()?;
        let pixel_capacity = usize::try_from(u64::from(bytes_per_row) * u64::from(height))
            .map_err(|_| anyhow::anyhow!("Image size exceeds addressable memory"))?;
        let mut pixels = Vec::with_capacity(pixel_capacity);
        for row in mapped_data
            .chunks_exact(padded_bytes_per_row as usize)
            .take(height as usize)
        {
            pixels.extend_from_slice(&row[..bytes_per_row as usize]);
        }
        drop(mapped_data);
        buffer.unmap();
        *spare_buffer.lock() = Some(buffer);

        gpui::rgba_of_render_target(&mut pixels, swap_red_blue);
        image::RgbaImage::from_raw(width, height, pixels)
            .context("Failed to create an image from the pixel data")
    }

    /// Polls the device until `receiver` gets the result of the mapping. Fails at once
    /// when the device is lost: wgpu does not fail a pending mapping then.
    ///
    /// A poll that waits holds a lock of the device until the GPU is done, and a frame that
    /// presents on another thread waits for that lock. A poll that does not wait releases it
    /// at once. A poll or a submission on another thread can also deliver the result.
    fn wait_for_mapping(
        device: &wgpu::Device,
        errors: &DeviceErrorState,
        receiver: &Receiver<Result<(), wgpu::BufferAsyncError>>,
    ) -> Result<()> {
        let deadline = std::time::Instant::now() + gpui::PendingImage::TIMEOUT;
        loop {
            device
                .poll(wgpu::PollType::Poll)
                .map_err(|error| anyhow::anyhow!("Failed to poll the GPU device: {error}"))?;
            match receiver.recv_timeout(Self::POLL_INTERVAL) {
                Ok(result) => {
                    return result.map_err(|error| {
                        anyhow::anyhow!("Failed to map the readback buffer: {error}")
                    });
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    anyhow::bail!("The GPU dropped the mapping of the readback buffer");
                }
            }
            anyhow::ensure!(
                !errors.device_lost(),
                "The GPU device was lost before the render finished"
            );
            anyhow::ensure!(
                std::time::Instant::now() < deadline,
                "The GPU did not finish the render in {:?}",
                gpui::PendingImage::TIMEOUT
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Readback;
    use crate::{DeviceErrorState, WgpuContext};
    use std::time::{Duration, Instant};

    #[test]
    fn the_wait_for_an_image_fails_at_once_on_a_lost_device() -> anyhow::Result<()> {
        let (context, _) = WgpuContext::new_headless()?;
        // The sender stays, as a mapping that the GPU never finishes.
        let (_sender, mapped) = std::sync::mpsc::channel();
        let start = Instant::now();
        let waited =
            Readback::wait_for_mapping(&context.device, &DeviceErrorState::lost(), &mapped);
        let error = waited.expect_err("the wait ends with no mapping");
        assert!(format!("{error:#}").contains("lost"), "{error:#}");
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "{:?}",
            start.elapsed()
        );
        Ok(())
    }
}
