//! `clipboard.*` - system clipboard text and images.
//!
//! Images cross as PNG rather than as raw pixels. The clipboard itself holds
//! RGBA, but PNG is what a page can put straight into an `<img>`, hand to a
//! `Blob`, or write to disk - and converting once here is cheaper than making
//! every application do it.
//!
//! On Linux the clipboard is GTK's, the same one the windows are drawn with.
//! A library that talks X11 directly reaches a Wayland session only through
//! XWayland: it cannot see what native Wayland applications copied, and when
//! XWayland stops answering, its calls never return - on the main thread,
//! which freezes the application. GTK speaks whichever protocol the windows
//! use. macOS and Windows keep `arboard`.

use base64::Engine;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::error::{ApiError, ApiResult};
use crate::ipc::Request;
use crate::state::Runtime;

#[derive(Deserialize)]
struct TextParams {
    text: String,
}

#[derive(Deserialize)]
struct ImageParams {
    /// A PNG, base64 encoded, the same way binary file contents travel.
    data: String,
}

/// Pixels on their way to or from the clipboard: 8-bit RGBA, rows packed.
struct Rgba {
    width: usize,
    height: usize,
    bytes: Vec<u8>,
}

const BASE64: base64::engine::general_purpose::GeneralPurpose =
    base64::engine::general_purpose::STANDARD;

pub fn dispatch(rt: &Runtime, method: &str, params: Value) -> ApiResult {
    match method {
        "clipboard.readText" => {
            rt.permissions
                .require(rt.permissions.clipboard_read, method)?;
            // An empty clipboard is not an error; it is empty.
            Ok(Value::String(system::read_text()?.unwrap_or_default()))
        }

        "clipboard.writeText" => {
            rt.permissions
                .require(rt.permissions.clipboard_write, method)?;
            let TextParams { text } = Request::params(method, params)?;
            system::write_text(text)?;
            Ok(Value::Null)
        }

        "clipboard.clear" => {
            rt.permissions
                .require(rt.permissions.clipboard_write, method)?;
            system::clear()?;
            Ok(Value::Null)
        }

        "clipboard.hasText" => {
            rt.permissions
                .require(rt.permissions.clipboard_read, method)?;
            Ok(json!(system::has_text()?))
        }

        "clipboard.readImage" => {
            rt.permissions
                .require(rt.permissions.clipboard_read, method)?;
            // No image on the clipboard is an ordinary answer, not a
            // failure - the same way empty text is.
            Ok(match system::read_image()? {
                Some(image) => json!({
                    "width": image.width,
                    "height": image.height,
                    "data": BASE64.encode(image.png),
                }),
                None => Value::Null,
            })
        }

        "clipboard.writeImage" => {
            rt.permissions
                .require(rt.permissions.clipboard_write, method)?;
            let ImageParams { data } = Request::params(method, params)?;
            let bytes = BASE64
                .decode(data.as_bytes())
                .map_err(|e| ApiError::invalid_params(format!("`data` is not base64: {e}")))?;
            let image = decode_png(&bytes)?;
            system::write_image(image)?;
            Ok(Value::Null)
        }

        "clipboard.hasImage" => {
            rt.permissions
                .require(rt.permissions.clipboard_read, method)?;
            Ok(json!(system::has_image()?))
        }

        _ => Err(ApiError::unknown_method(method)),
    }
}

/// An image read off the clipboard, already a PNG.
struct ClipboardImage {
    width: usize,
    height: usize,
    png: Vec<u8>,
}

#[cfg(target_os = "linux")]
mod system {
    //! GTK's clipboard. Its `wait_for_*` calls spin the main loop until the
    //! owner answers, which is how every GTK application reads a clipboard.

    use gtk::gdk_pixbuf::{Colorspace, Pixbuf};
    use gtk::glib;

    use super::{ClipboardImage, Rgba};
    use crate::error::ApiError;

    fn clipboard() -> gtk::Clipboard {
        gtk::Clipboard::get(&gtk::gdk::SELECTION_CLIPBOARD)
    }

    pub fn read_text() -> Result<Option<String>, ApiError> {
        Ok(clipboard().wait_for_text().map(String::from))
    }

    pub fn write_text(text: String) -> Result<(), ApiError> {
        clipboard().set_text(&text);
        Ok(())
    }

    pub fn clear() -> Result<(), ApiError> {
        // GTK only gives up contents it owns. Taking ownership first means
        // this also empties what another application copied.
        let clipboard = clipboard();
        clipboard.set_text("");
        clipboard.clear();
        Ok(())
    }

    pub fn has_text() -> Result<bool, ApiError> {
        Ok(clipboard().wait_is_text_available())
    }

    pub fn read_image() -> Result<Option<ClipboardImage>, ApiError> {
        let Some(pixbuf) = clipboard().wait_for_image() else {
            return Ok(None);
        };
        let png = pixbuf
            .save_to_bufferv("png", &[])
            .map_err(|e| ApiError::internal(format!("Could not encode the image: {e}")))?;
        Ok(Some(ClipboardImage {
            width: pixbuf.width() as usize,
            height: pixbuf.height() as usize,
            png,
        }))
    }

    pub fn write_image(image: Rgba) -> Result<(), ApiError> {
        let too_big = || ApiError::invalid_params("The image is too large for the clipboard");
        let width = i32::try_from(image.width).map_err(|_| too_big())?;
        let height = i32::try_from(image.height).map_err(|_| too_big())?;
        let stride = width.checked_mul(4).ok_or_else(too_big)?;

        let pixbuf = Pixbuf::from_bytes(
            &glib::Bytes::from_owned(image.bytes),
            Colorspace::Rgb,
            true,
            8,
            width,
            height,
            stride,
        );
        clipboard().set_image(&pixbuf);
        Ok(())
    }

    pub fn has_image() -> Result<bool, ApiError> {
        Ok(clipboard().wait_is_image_available())
    }
}

#[cfg(not(target_os = "linux"))]
mod system {
    use std::cell::RefCell;

    use super::{encode_png, ClipboardImage, Rgba};
    use crate::error::ApiError;

    thread_local! {
        /// Held open for the life of the thread. On some platforms the
        /// clipboard connection has to outlive the write for the data to
        /// stick around.
        static CLIPBOARD: RefCell<Option<arboard::Clipboard>> = const { RefCell::new(None) };
    }

    fn with_clipboard<T>(
        action: impl FnOnce(&mut arboard::Clipboard) -> Result<T, ApiError>,
    ) -> Result<T, ApiError> {
        CLIPBOARD.with(|cell| {
            let mut slot = cell.borrow_mut();
            if slot.is_none() {
                *slot = Some(arboard::Clipboard::new().map_err(|e| {
                    ApiError::unsupported(format!("The clipboard is unavailable: {e}"))
                })?);
            }
            action(slot.as_mut().expect("clipboard was just initialised"))
        })
    }

    pub fn read_text() -> Result<Option<String>, ApiError> {
        with_clipboard(|clipboard| Ok(clipboard.get_text().ok()))
    }

    pub fn write_text(text: String) -> Result<(), ApiError> {
        with_clipboard(move |clipboard| {
            clipboard
                .set_text(text)
                .map_err(|e| ApiError::internal(format!("Could not write the clipboard: {e}")))
        })
    }

    pub fn clear() -> Result<(), ApiError> {
        with_clipboard(|clipboard| {
            clipboard
                .clear()
                .map_err(|e| ApiError::internal(format!("Could not clear the clipboard: {e}")))
        })
    }

    pub fn has_text() -> Result<bool, ApiError> {
        with_clipboard(|clipboard| Ok(clipboard.get_text().is_ok()))
    }

    pub fn read_image() -> Result<Option<ClipboardImage>, ApiError> {
        with_clipboard(|clipboard| {
            let Ok(image) = clipboard.get_image() else {
                return Ok(None);
            };
            let pixels = Rgba {
                width: image.width,
                height: image.height,
                bytes: image.bytes.into_owned(),
            };
            Ok(Some(ClipboardImage {
                width: pixels.width,
                height: pixels.height,
                png: encode_png(&pixels)?,
            }))
        })
    }

    pub fn write_image(image: Rgba) -> Result<(), ApiError> {
        with_clipboard(move |clipboard| {
            clipboard
                .set_image(arboard::ImageData {
                    width: image.width,
                    height: image.height,
                    bytes: image.bytes.into(),
                })
                .map_err(|e| ApiError::internal(format!("Could not write the image: {e}")))
        })
    }

    pub fn has_image() -> Result<bool, ApiError> {
        with_clipboard(|clipboard| Ok(clipboard.get_image().is_ok()))
    }
}

/// Clipboard RGBA -> PNG.
#[cfg_attr(target_os = "linux", allow(dead_code))]
fn encode_png(image: &Rgba) -> Result<Vec<u8>, ApiError> {
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, image.width as u32, image.height as u32);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);

    let mut writer = encoder
        .write_header()
        .map_err(|e| ApiError::internal(format!("Could not encode the image: {e}")))?;
    writer
        .write_image_data(&image.bytes)
        .map_err(|e| ApiError::internal(format!("Could not encode the image: {e}")))?;
    writer
        .finish()
        .map_err(|e| ApiError::internal(format!("Could not encode the image: {e}")))?;

    Ok(out)
}

/// PNG -> clipboard RGBA.
///
/// The clipboard takes one shape only, so anything the encoder produced in
/// another - greyscale, a palette, 16 bits a channel - is converted rather
/// than refused.
fn decode_png(bytes: &[u8]) -> Result<Rgba, ApiError> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(
        png::Transformations::normalize_to_color8() | png::Transformations::ALPHA,
    );

    let mut reader = decoder
        .read_info()
        .map_err(|e| ApiError::invalid_params(format!("That is not a PNG: {e}")))?;

    let mut buffer = vec![0; reader.output_buffer_size().unwrap_or(0)];
    let info = reader
        .next_frame(&mut buffer)
        .map_err(|e| ApiError::invalid_params(format!("Could not read the PNG: {e}")))?;

    if info.color_type != png::ColorType::Rgba {
        return Err(ApiError::invalid_params(format!(
            "The clipboard needs RGBA, and this PNG is {:?} even after conversion",
            info.color_type
        )));
    }

    buffer.truncate(info.buffer_size());
    Ok(Rgba {
        width: info.width as usize,
        height: info.height as usize,
        bytes: buffer,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(width: usize, height: usize) -> Rgba {
        let mut bytes = Vec::with_capacity(width * height * 4);
        for y in 0..height {
            for x in 0..width {
                // Something with structure, so a transposed or shifted image
                // does not still compare equal.
                bytes.extend_from_slice(&[(x * 8) as u8, (y * 8) as u8, 0x40, 0xff]);
            }
        }
        Rgba {
            width,
            height,
            bytes,
        }
    }

    #[test]
    fn an_image_survives_the_trip_to_png_and_back() {
        let original = sample(9, 5);
        let png = encode_png(&original).expect("encode");

        assert_eq!(&png[1..4], b"PNG", "not a PNG");

        let restored = decode_png(&png).expect("decode");
        assert_eq!(restored.width, original.width);
        assert_eq!(restored.height, original.height);
        assert_eq!(restored.bytes, original.bytes, "the pixels changed");
    }

    #[test]
    fn a_png_without_an_alpha_channel_still_reaches_the_clipboard() {
        // Most screenshots and exports are RGB, and the clipboard only takes
        // RGBA - so the conversion has to happen rather than be refused.
        let mut out = Vec::new();
        let mut encoder = png::Encoder::new(&mut out, 2, 2);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().expect("header");
        writer
            .write_image_data(&[255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 0])
            .expect("data");
        writer.finish().expect("finish");

        let image = decode_png(&out).expect("an RGB png should convert");
        assert_eq!(image.width, 2);
        assert_eq!(image.height, 2);
        assert_eq!(image.bytes.len(), 2 * 2 * 4, "should be RGBA now");
        assert_eq!(&image.bytes[0..4], &[255, 0, 0, 255], "first pixel");
    }

    #[test]
    fn something_that_is_not_a_png_is_rejected_as_bad_input() {
        let Err(error) = decode_png(b"definitely not a png") else {
            panic!("should refuse");
        };
        assert_eq!(error.code, crate::error::code::INVALID_PARAMS);
    }
}
