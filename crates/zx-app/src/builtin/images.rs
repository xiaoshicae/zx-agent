//! 在进入对话之前调整到符合模型 API 上限的图片（pi: image-resize-core.ts）。每边不超过 2000 像素、
//! base64 后不超过 4.5 MiB 的 PNG、JPEG、GIF 或 WebP 文件原样发送；
//! 更大的则缩放到符合上限并重新编码，先试 PNG，再试质量递减的 JPEG，仍不行就继续缩小，
//! 直到某种编码符合上限。每个文件都先解码，这样损坏的文件在这里就被拒绝，而不是之后被每次请求拒绝。
//! 工具、MCP 客户端与宿主的输入（ACP、`run`、IM）都在这里调整图片。

use std::io::Cursor;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, GenericImageView, ImageDecoder, ImageFormat, ImageReader, Limits};

use crate::builtin::ai::Image;

/// 模型 API 接受的格式。
const FORMATS: [ImageFormat; 4] = [ImageFormat::Png, ImageFormat::Jpeg, ImageFormat::Gif, ImageFormat::WebP];

/// 图片要符合的上限（pi: `maxWidth`、`maxHeight`、`maxBytes`）：每边 2000 像素，base64 后 4.5 MiB，
/// 低于 Anthropic Messages API 接受的 5 MB。
const LIMITS: Bounds = Bounds {
    side: 2000,
    base64_bytes: 4_718_592,
};

/// 重新编码图片时，在 PNG 之后依次尝试的 JPEG 质量（pi: `jpegQuality` 及其后的各级）。
const JPEG_QUALITIES: [u8; 5] = [80, 85, 70, 55, 40];

/// 解码一张图片最多可占用的内存：64 百万像素的 RGBA，比手机拍的照片还大。更大的图片直接拒绝，
/// 不解码。
const MAX_DECODED_BYTES: u64 = 256 * 1024 * 1024;

/// 图片最大能有多大。
#[derive(Clone, Copy)]
struct Bounds {
    /// 最长边，单位像素。
    side: u32,
    /// 其 base64 的最大字节数。
    base64_bytes: usize,
}

/// 调整到符合上限的图片，附带调整前后的像素尺寸。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fitted {
    pub image: Image,
    /// 原图的宽与高。
    pub original: (u32, u32),
    /// 发送时图片的宽与高：除非缩小过，否则与 `original` 相同。
    pub size: (u32, u32),
}

impl Fitted {
    /// 图片的读者（例如会指出所见位置的模型）需要知道的缩放信息；没有缩放时为 `None`（pi:
    /// `formatDimensionNote`）。
    pub fn scaling_note(&self) -> Option<String> {
        if self.size == self.original {
            return None;
        }
        let ((width, height), (shown_width, shown_height)) = (self.original, self.size);
        let scale = f64::from(width) / f64::from(shown_width);
        Some(format!(
            "[Image: original {width}x{height}, displayed at {shown_width}x{shown_height}. Multiply coordinates by \
             {scale:.2} to map to original image.]"
        ))
    }
}

/// `bytes` 的开头是否是模型 API 接受的格式的文件：PNG、JPEG、GIF 或 WebP。
pub fn is_image(bytes: &[u8]) -> bool {
    image::guess_format(bytes).is_ok_and(|format| FORMATS.contains(&format))
}

/// 把图片文件 `bytes` 调整到符合上限。以下情况失败，并向模型或发送图片的人说明原因：文件不是 PNG、
/// JPEG、GIF 或 WebP 图片，无法在允许的内存内解码，或者没有任何编码能让它符合上限。
/// 解码与编码需要一些时间，所以在 Tokio 的阻塞线程池上运行。
pub async fn fit(bytes: Vec<u8>) -> Result<Fitted, String> {
    tokio::task::spawn_blocking(move || fit_within(&bytes, LIMITS))
        .await
        .unwrap_or_else(|error| Err(format!("fitting the image failed: {error}")))
}

/// 对 base64 图片（MCP 服务器与 ACP 客户端就这样发送图片）做 [`fit`]。
pub async fn fit_base64(data: &str) -> Result<Fitted, String> {
    let bytes = STANDARD
        .decode(data.trim())
        .map_err(|error| format!("the image is not valid base64: {error}"))?;
    fit(bytes).await
}

fn fit_within(bytes: &[u8], bounds: Bounds) -> Result<Fitted, String> {
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|error| format!("cannot read the image: {error}"))?;
    let format = reader
        .format()
        .filter(|format| FORMATS.contains(format))
        .ok_or("not a PNG, JPEG, GIF or WebP image")?;
    let mut limits = Limits::default();
    limits.max_alloc = Some(MAX_DECODED_BYTES);
    reader.limits(limits);
    let undecodable = |error: image::ImageError| format!("cannot decode the image: {error}");
    let mut decoder = reader.into_decoder().map_err(undecodable)?;
    let orientation = decoder.orientation().map_err(undecodable)?;
    let mut picture = DynamicImage::from_decoder(decoder).map_err(undecodable)?;
    let stored = picture.dimensions();
    if fits(stored, bounds) && base64_len(bytes.len()) <= bounds.base64_bytes {
        let image = Image {
            mime_type: format.to_mime_type().to_string(),
            data: STANDARD.encode(bytes),
        };
        return Ok(Fitted {
            image,
            original: stored,
            size: stored,
        });
    }
    // 文件会说明显示时哪边朝上；这里写出的编码不带这项信息。
    picture.apply_orientation(orientation);
    let original = picture.dimensions();
    let mut size = scaled_into(original, bounds.side);
    loop {
        let scaled = picture.resize_exact(size.0, size.1, FilterType::Lanczos3);
        if let Some(image) = first_encoding_within(&scaled, bounds.base64_bytes)? {
            return Ok(Fitted { image, original, size });
        }
        // 与 pi 相同：每次缩到四分之三，最小到一个像素。
        let smaller = (shrunk(size.0), shrunk(size.1));
        if smaller == size {
            return Err("no encoding of the image is small enough".to_string());
        }
        size = smaller;
    }
}

/// `picture` 编码为 PNG，否则编码为 base64 不超过 `base64_bytes` 的第一个质量的 JPEG；都不行时为
/// `None`。只有前面的编码都太大时才做下一种编码。
fn first_encoding_within(picture: &DynamicImage, base64_bytes: usize) -> Result<Option<Image>, String> {
    let png = encoded(picture, ImageFormat::Png, |buffer| {
        picture.write_to(Cursor::new(buffer), ImageFormat::Png)
    })?;
    if png.data.len() <= base64_bytes {
        return Ok(Some(png));
    }
    // JPEG 没有透明度：只用颜色通道。
    let opaque = DynamicImage::ImageRgb8(picture.to_rgb8());
    for quality in JPEG_QUALITIES {
        let jpeg = encoded(picture, ImageFormat::Jpeg, |buffer| {
            opaque.write_with_encoder(JpegEncoder::new_with_quality(buffer, quality))
        })?;
        if jpeg.data.len() <= base64_bytes {
            return Ok(Some(jpeg));
        }
    }
    Ok(None)
}

/// `write` 以 `format` 编码出的图片。
fn encoded(
    picture: &DynamicImage,
    format: ImageFormat,
    write: impl FnOnce(&mut Vec<u8>) -> image::ImageResult<()>,
) -> Result<Image, String> {
    let mut buffer = Vec::new();
    write(&mut buffer).map_err(|error| {
        let (width, height) = picture.dimensions();
        format!("cannot encode the image at {width}x{height} as {format:?}: {error}")
    })?;
    Ok(Image {
        mime_type: format.to_mime_type().to_string(),
        data: STANDARD.encode(buffer),
    })
}

/// 尺寸为 `size` 的图片是否没有一边超出 `bounds` 的允许。
fn fits((width, height): (u32, u32), bounds: Bounds) -> bool {
    width <= bounds.side && height <= bounds.side
}

/// 保持比例缩小 `size`，直到没有一边长于 `side`。
fn scaled_into((width, height): (u32, u32), side: u32) -> (u32, u32) {
    let longest = width.max(height);
    if longest <= side {
        return (width, height);
    }
    let scale = |length: u32| {
        let scaled = (u64::from(length) * u64::from(side) + u64::from(longest) / 2) / u64::from(longest);
        // 不超过 `side`，所以放得进 u32；至少一个像素。
        u32::try_from(scaled).unwrap_or(side).max(1)
    };
    (scale(width), scale(height))
}

/// `length` 的四分之三，最小到一个像素。
fn shrunk(length: u32) -> u32 {
    (length / 4 * 3 + length % 4 * 3 / 4).max(1)
}

/// `bytes` 字节编码为 base64 后的长度，含填充。
fn base64_len(bytes: usize) -> usize {
    bytes.div_ceil(3).saturating_mul(4)
}

#[cfg(test)]
mod tests;
