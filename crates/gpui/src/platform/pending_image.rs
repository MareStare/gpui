use anyhow::Result;
use image::RgbaImage;

/// An image of a scene that the GPU may still be drawing.
///
/// The renderer records and submits the draw on the thread that makes the
/// value. [`PendingImage::wait`] waits for the GPU and reads the pixels back.
/// It blocks, so call it off the UI thread. The pixels have straight alpha.
#[must_use = "the image is lost unless `wait` reads it"]
pub struct PendingImage(Box<dyn FnOnce() -> Result<RgbaImage> + Send>);

impl PendingImage {
    /// The longest time that a renderer waits for the GPU to draw an image.
    pub const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

    /// An image that `finish` reads once the GPU is done.
    pub fn new(finish: impl FnOnce() -> Result<RgbaImage> + Send + 'static) -> Self {
        Self(Box::new(finish))
    }

    /// An image that the renderer has already read.
    pub fn ready(image: RgbaImage) -> Self {
        Self::new(move || Ok(image))
    }

    /// Waits for the GPU and returns the image.
    pub fn wait(self) -> Result<RgbaImage> {
        (self.0)()
    }
}

/// Converts the pixels of a render target that the CPU read back to the pixels of an
/// [`RgbaImage`], in place. A render target holds premultiplied colors, in BGRA order
/// when `bgra` is true. An `RgbaImage` holds straight colors in RGBA order.
pub fn rgba_of_render_target(pixels: &mut [u8], bgra: bool) {
    for pixel in pixels.chunks_exact_mut(4) {
        if bgra {
            pixel.swap(0, 2);
        }
        let alpha = u32::from(pixel[3]);
        if alpha == 0 || alpha == 255 {
            continue;
        }
        for channel in &mut pixel[..3] {
            let straight = (u32::from(*channel) * 255 + alpha / 2) / alpha;
            *channel = straight.min(255) as u8;
        }
    }
}

impl std::fmt::Debug for PendingImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingImage").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::rgba_of_render_target;

    #[test]
    fn a_readback_gives_straight_rgba() {
        let mut pixels = [
            // Half-transparent red, premultiplied, in BGRA order.
            0, 0, 128, 128, //
            // Opaque blue.
            255, 0, 0, 255, //
            // Transparent.
            0, 0, 0, 0,
        ];
        rgba_of_render_target(&mut pixels, true);
        assert_eq!(pixels, [255, 0, 0, 128, 0, 0, 255, 255, 0, 0, 0, 0]);

        let mut pixels = [32, 64, 0, 64];
        rgba_of_render_target(&mut pixels, false);
        assert_eq!(pixels, [128, 255, 0, 64]);
    }
}
