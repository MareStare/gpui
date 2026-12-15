//! Cursors made from images, through the RENDER extension, as x11rb makes
//! the cursors of a theme (`create_render_cursor` of `x11rb::cursor`,
//! <https://github.com/psychon/x11rb/blob/main/x11rb/src/cursor/mod.rs>).
//!
//! The protocol: <https://www.x.org/releases/current/doc/renderproto/renderproto.txt>

use anyhow::{Context as _, Result, anyhow};
use gpui::{CursorImage, CursorImageCache};
use gpui_util::ResultExt as _;
use std::rc::Rc;
use std::sync::Arc;
use x11rb::connection::{Connection as _, RequestConnection as _};
use x11rb::protocol::render::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{self, ConnectionExt as _};
use x11rb::xcb_ffi::XCBConnection;

/// The cursors of the images, by image.
#[derive(Default)]
pub(crate) struct ImageCursors {
    /// None for an image that has no cursor.
    cursors: CursorImageCache<Option<ImageCursor>>,

    /// The ARGB32 picture format of the server, once a cursor found it.
    format: Option<render::Pictformat>,
}

impl ImageCursors {
    /// The cursor of the image on the screen of `root`. It lives at least
    /// as long as the image.
    pub fn cursor(
        &mut self,
        connection: &Rc<XCBConnection>,
        root: xproto::Window,
        image: &Arc<CursorImage>,
    ) -> Option<xproto::Cursor> {
        let Self { cursors, format } = self;
        cursors
            .get_or_insert_with(image, |image| {
                create(connection, root, format, image).log_err()
            })
            .as_ref()
            .map(ImageCursor::cursor)
    }
}

/// A cursor made from an image. Drop frees it. The server keeps it while
/// a window uses it.
pub(crate) struct ImageCursor {
    connection: Rc<XCBConnection>,
    cursor: xproto::Cursor,
}

impl ImageCursor {
    pub fn cursor(&self) -> xproto::Cursor {
        self.cursor
    }
}

impl Drop for ImageCursor {
    fn drop(&mut self) {
        self.connection.free_cursor(self.cursor).log_err();
    }
}

/// Makes a cursor of the image on the screen of `root`. Looks up the
/// ARGB32 picture `format` when it is None.
fn create(
    connection: &Rc<XCBConnection>,
    root: xproto::Window,
    format: &mut Option<render::Pictformat>,
    image: &CursorImage,
) -> Result<ImageCursor> {
    let size = image.size();
    let width = u16::try_from(size.width.0).context("X11: a cursor image is too wide")?;
    let height = u16::try_from(size.height.0).context("X11: a cursor image is too high")?;
    let format = match *format {
        Some(format) => format,
        None => *format.insert(argb32_format(connection)?),
    };
    let mut pixels = image.premultiplied_bgra();
    // The pixels are 32-bit ARGB values in the byte order of the server.
    if connection.setup().image_byte_order == xproto::ImageOrder::MSB_FIRST {
        for pixel in pixels.chunks_exact_mut(4) {
            pixel.reverse();
        }
    }

    let pixmap = connection.generate_id()?;
    connection.create_pixmap(32, pixmap, root, width, height)?;
    let cursor = draw_pixmap(connection, pixmap, width, height, &pixels).and_then(|()| {
        // The hotspot is inside the image, so it fits in its sides.
        let hotspot = image.hotspot();
        cursor_of_pixmap(
            connection,
            pixmap,
            format,
            hotspot.x.0 as u16,
            hotspot.y.0 as u16,
        )
    });
    // The cursor keeps its own copy of the pixels.
    connection.free_pixmap(pixmap).log_err();
    Ok(ImageCursor {
        connection: connection.clone(),
        cursor: cursor?,
    })
}

/// Puts the ARGB `pixels` into `pixmap`, in strips of rows that each fit in
/// one request.
fn draw_pixmap(
    connection: &XCBConnection,
    pixmap: xproto::Pixmap,
    width: u16,
    height: u16,
    pixels: &[u8],
) -> Result<()> {
    let gc = connection.generate_id()?;
    connection.create_gc(gc, pixmap, &Default::default())?;
    let row_bytes = usize::from(width) * 4;
    let drawn = strips(height, row_bytes, connection.maximum_request_bytes()).try_for_each(
        |(top, rows)| {
            let start = usize::from(top) * row_bytes;
            let end = start + usize::from(rows) * row_bytes;
            connection.put_image(
                xproto::ImageFormat::Z_PIXMAP,
                pixmap,
                gc,
                width,
                rows,
                0,
                i16::try_from(top).context("X11: a cursor image is too high")?,
                0,
                32,
                &pixels[start..end],
            )?;
            Ok(())
        },
    );
    connection.free_gc(gc).log_err();
    drawn
}

/// The fixed part of a `PutImage` request, in bytes.
const PUT_IMAGE_HEADER: usize = 24;

/// The first row and the row count of each strip of an image of `height`
/// rows of `row_bytes`, so that each strip fits in a request of `max_bytes`.
/// A row that does not fit makes strips of one row, which the server
/// refuses.
fn strips(height: u16, row_bytes: usize, max_bytes: usize) -> impl Iterator<Item = (u16, u16)> {
    let fit = max_bytes.saturating_sub(PUT_IMAGE_HEADER) / row_bytes.max(1);
    let rows = u16::try_from(fit).unwrap_or(u16::MAX).max(1);
    (0..height)
        .step_by(usize::from(rows))
        .map(move |top| (top, rows.min(height - top)))
}

/// Makes a cursor of the image in `pixmap`.
fn cursor_of_pixmap(
    connection: &XCBConnection,
    pixmap: xproto::Pixmap,
    format: render::Pictformat,
    hotspot_x: u16,
    hotspot_y: u16,
) -> Result<xproto::Cursor> {
    let picture = connection.generate_id()?;
    let cursor = connection.generate_id()?;
    connection.render_create_picture(picture, pixmap, format, &Default::default())?;
    let created = connection
        .render_create_cursor(cursor, picture, hotspot_x, hotspot_y)
        .map(|cookie| cookie.check());
    connection.render_free_picture(picture).log_err();
    created?.context("X11: cannot make a cursor of an image")?;
    Ok(cursor)
}

/// The standard picture format of 32-bit ARGB.
fn argb32_format(connection: &XCBConnection) -> Result<render::Pictformat> {
    let formats = connection.render_query_pict_formats()?.reply()?;
    formats
        .formats
        .iter()
        .find(|format| {
            let direct = &format.direct;
            format.type_ == render::PictType::DIRECT
                && format.depth == 32
                && (direct.alpha_shift, direct.alpha_mask) == (24, 0xff)
                && (direct.red_shift, direct.red_mask) == (16, 0xff)
                && (direct.green_shift, direct.green_mask) == (8, 0xff)
                && (direct.blue_shift, direct.blue_mask) == (0, 0xff)
        })
        .map(|format| format.id)
        .ok_or_else(|| anyhow!("X11: the server has no ARGB32 picture format"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_strips_of_an_image_fit_in_a_request() {
        let strips =
            |height, row_bytes, max_bytes| strips(height, row_bytes, max_bytes).collect::<Vec<_>>();
        // 64 rows of 1024 bytes in requests of 16 KiB: 15 rows each.
        assert_eq!(
            strips(64, 1024, 16 * 1024),
            [(0, 15), (15, 15), (30, 15), (45, 15), (60, 4)]
        );
        assert_eq!(strips(2, 16, 1 << 20), [(0, 2)]);
        assert_eq!(strips(0, 16, 1 << 20), []);
        assert_eq!(strips(2, 4096, 100), [(0, 1), (1, 1)]);
    }
}
