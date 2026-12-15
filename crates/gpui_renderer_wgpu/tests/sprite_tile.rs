//! An image sprite reads only the texels of its own tile, also where the atlas packs
//! another image next to it, and keeps its thin lines when drawn smaller.

use std::borrow::Cow;

use gpui::{
    AtlasKey, AtlasTile, Bounds, ContentMask, Corners, DevicePixels, ImageId,
    PlatformHeadlessRenderer, Point, PolychromeSprite, RenderImageParams, Scene, Size,
};
use gpui_renderer_wgpu::WgpuHeadlessRenderer;

const STRIP_WIDTH: i32 = 8;

/// Inserts an image of `width` by `height` BGRA pixels into the atlas.
fn insert_image(
    renderer: &WgpuHeadlessRenderer,
    id: usize,
    width: i32,
    height: i32,
    bgra: Vec<u8>,
) -> anyhow::Result<AtlasTile> {
    let key = AtlasKey::Image(RenderImageParams {
        image_id: ImageId(id),
        frame_index: 0,
    });
    let size = Size {
        width: DevicePixels(width),
        height: DevicePixels(height),
    };
    renderer
        .sprite_atlas()
        .get_or_insert_with(key, &mut || Ok(Some((size, Cow::Owned(bgra.clone())))))?
        .ok_or_else(|| anyhow::anyhow!("the atlas made no tile"))
}

fn insert_strip(
    renderer: &WgpuHeadlessRenderer,
    id: usize,
    bgra: [u8; 4],
) -> anyhow::Result<AtlasTile> {
    insert_image(
        renderer,
        id,
        STRIP_WIDTH,
        1,
        bgra.repeat(STRIP_WIDTH as usize),
    )
}

fn headless_renderer() -> Option<WgpuHeadlessRenderer> {
    match WgpuHeadlessRenderer::new() {
        Ok(renderer) => Some(renderer),
        Err(error) => {
            eprintln!("The host has no headless renderer ({error}). The test checks nothing.");
            None
        }
    }
}

/// Renders `tile` as a sprite that fills an image of `width` by `height` pixels.
fn render_sprite(
    renderer: &mut WgpuHeadlessRenderer,
    tile: AtlasTile,
    width: i32,
    height: i32,
) -> anyhow::Result<image::RgbaImage> {
    let bounds = Bounds {
        origin: Point::default(),
        size: Size {
            width: (width as f32).into(),
            height: (height as f32).into(),
        },
    };
    let mut scene = Scene::default();
    scene.insert_primitive(PolychromeSprite {
        order: 0,
        pad: 0,
        grayscale: false.into(),
        opacity: 1.0,
        bounds,
        content_mask: ContentMask { bounds },
        corner_radii: Corners::default(),
        tile,
    });
    scene.finish();
    renderer.render_scene_to_image(
        &scene,
        Size {
            width: DevicePixels(width),
            height: DevicePixels(height),
        },
    )
}

#[test]
fn a_stretched_image_shows_no_texels_of_its_neighbor() -> anyhow::Result<()> {
    let Some(mut renderer) = headless_renderer() else {
        return Ok(());
    };
    let red = insert_strip(&renderer, 1, [0, 0, 255, 255])?;
    let blue = insert_strip(&renderer, 2, [255, 0, 0, 255])?;
    assert_eq!(red.texture_id, blue.texture_id);

    // Most rows of the 10 px tall sprite sample near an edge of its 1 px tall tile.
    let (width, height) = (32, 10);
    let image = render_sprite(&mut renderer, red, width, height)?;
    for (x, y, pixel) in image.enumerate_pixels() {
        assert!(
            pixel
                .0
                .iter()
                .zip([255, 0, 0, 255])
                .all(|(actual, expected)| actual.abs_diff(expected) <= 3),
            "pixel ({x}, {y}) of the red sprite was {:?}",
            pixel.0
        );
    }
    Ok(())
}

/// Each pixel of an image drawn at 1 / r of its size covers r by r texels. One
/// bilinear sample at the center of the pixel reads only the two middle columns, so
/// it misses a line in the other columns. The line stays at each column of the
/// pixel and at each size.
#[test]
fn a_thin_line_stays_in_an_image_drawn_smaller() -> anyhow::Result<()> {
    let Some(mut renderer) = headless_renderer() else {
        return Ok(());
    };
    const PIXELS: i32 = 16;
    const LINE_PIXEL: i32 = 5;
    let mut id = 0;
    for shrink in [3, 4, 8, 16] {
        let size = PIXELS * shrink;
        for line_x in LINE_PIXEL * shrink..(LINE_PIXEL + 1) * shrink {
            let bgra = (0..size * size)
                .flat_map(|i| {
                    if i % size == line_x {
                        [0, 0, 0, 255]
                    } else {
                        [255, 255, 255, 255]
                    }
                })
                .collect();
            id += 1;
            let tile = insert_image(&renderer, id, size, size, bgra)?;

            let image = render_sprite(&mut renderer, tile, PIXELS, PIXELS)?;
            let red = |x: i32| i32::from(image.get_pixel(x as u32, PIXELS as u32 / 2).0[0]);
            // A box filter gives the line pixel a red of 255 * (1 - 1 / r). The line
            // must darken it by at least half of that.
            let max_line_red = 255 - 255 / (2 * shrink);
            assert!(
                red(LINE_PIXEL) <= max_line_red,
                "the line at texel {line_x} of a {size} px image drawn at {PIXELS} px \
                 is gone: pixel {LINE_PIXEL} has red {}",
                red(LINE_PIXEL)
            );
            for x in (0..PIXELS).filter(|&x| x != LINE_PIXEL) {
                assert!(
                    red(x) >= 250,
                    "the line at texel {line_x} of a {size} px image drawn at {PIXELS} px \
                     spreads to pixel {x}: red {}",
                    red(x)
                );
            }
        }
    }
    Ok(())
}
