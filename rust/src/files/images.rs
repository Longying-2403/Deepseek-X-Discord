//! 图片：缩小成给模型看的 JPEG，以及要发出去的那一份。只在子进程里运行。
use super::classify::sniff_mime;
use base64::{Engine, engine::general_purpose::STANDARD};
use fast_image_resize::{
    FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer,
    images::{Image, ImageRef},
};
use image::{
    AnimationDecoder, DynamicImage, ImageDecoder, ImageFormat, ImageReader, RgbImage,
    codecs::{gif::GifDecoder, png::PngDecoder, webp::WebPDecoder},
};
use jpeg_encoder::{ColorType, Encoder, SamplingFactor};
use std::io::Cursor;

/// 解码前先看尺寸，超大图跳过，防止占满内存。
pub(super) const MAX_PIXELS: u64 = 40_000_000;
/// PNG、WebP 这类多半带透明通道，更占内存。要发出去的图也用这个上限。
pub(super) const DEEP_MAX_PIXELS: u64 = 16_000_000;

/// 网上找来、可能要发出去的图。
pub(super) struct Picture {
    /// 给模型看的缩小版。
    pub uri: String,
    pub mime: &'static str,
    pub data: Vec<u8>,
}

/// 透明的地方平时铺白底。
const WHITE: u8 = 255;
/// 服务器表情多半是透明底的，有的只有白线条，有的只有黑线条，铺中间的灰色都看得清。
const GREY: u8 = 128;
/// 服务器表情最大只有 128，图里的小字放大到这么大认得最准，不另外收钱。
const EMOJI_SIDE: u32 = 384;

/// 给模型看的缩小版。
pub(super) fn preview(raw: &[u8], side: u32) -> Option<String> {
    let (image, _) = flatten(open(raw, MAX_PIXELS)?, WHITE);
    Some(data_uri(&jpeg(&image, side, 80)?))
}

/// 给模型看的服务器表情，放大过。
pub(super) fn emoji(raw: &[u8]) -> Option<String> {
    let (image, _) = flatten(open(raw, MAX_PIXELS)?, GREY);
    Some(data_uri(&scaled(&image, EMOJI_SIDE, 85)?))
}

/// 缩小版，和真的要发的那一份。动图不要，模型只看得到第一帧。
pub(super) fn picture(raw: &[u8], max_bytes: usize, side: u32) -> Option<Picture> {
    let (image, changed) = flatten(open(raw, DEEP_MAX_PIXELS)?, WHITE);
    if animated(raw) {
        return None;
    }
    let (data, mime) = match sniff_mime(raw) {
        // 一般原样发
        Some(mime) if raw.len() <= max_bytes && !changed => (raw.to_vec(), mime),
        // 透明的铺了白底，太大的缩小，存成 JPEG，和它审核时看到的一样
        _ => (fitting(&image, max_bytes)?, "image/jpeg"),
    };
    let uri = data_uri(&jpeg(&image, side, 80)?);
    Some(Picture { uri, mime, data })
}

pub(super) fn too_big(format: ImageFormat, (width, height): (u32, u32), max_pixels: u64) -> bool {
    let limit = match format {
        ImageFormat::Jpeg => max_pixels,
        _ => max_pixels.min(DEEP_MAX_PIXELS),
    };
    u64::from(width) * u64::from(height) > limit
}

/// 解码第一帧。手机竖着拍的照片会带着“要转多少度”的记号，照着转正。
fn open(raw: &[u8], max_pixels: u64) -> Option<DynamicImage> {
    let format = image::guess_format(raw).ok()?;
    let mut decoder = ImageReader::with_format(Cursor::new(raw), format)
        .into_decoder()
        .ok()?;
    if too_big(format, decoder.dimensions(), max_pixels) {
        return None;
    }
    let orientation = decoder.orientation().ok();
    let mut image = DynamicImage::from_decoder(decoder).ok()?;
    if let Some(orientation) = orientation {
        image.apply_orientation(orientation);
    }
    Some(image)
}

/// 转成 RGB，返回图和“看起来是不是和原图不一样了”。要发出去的图，透明的地方铺白底：深色主题里，
/// 透明底上的白字之类就会是模型没看到的样子。带透明通道、其实全不透明的（截图常这样存）原样转。
fn flatten(image: DynamicImage, backdrop: u8) -> (RgbImage, bool) {
    if !image.color().has_alpha() {
        return (image.into_rgb8(), false);
    }
    let image = image.into_rgba8();
    let over = |c: u8, a: u8| {
        let (c, a, back) = (u32::from(c), u32::from(a), u32::from(backdrop));
        ((c * a + back * (255 - a) + 127) / 255) as u8
    };
    let mut clear = false;
    let mut rgb = RgbImage::new(image.width(), image.height());
    for (to, from) in rgb.pixels_mut().zip(image.pixels()) {
        let [r, g, b, a] = from.0;
        clear |= a < 255;
        to.0 = [r, g, b].map(|c| over(c, a));
    }
    (rgb, clear)
}

/// 存成 JPEG，最长边超过 side 的先缩小。边长超过 65535 的存不了，返回 None。
pub(in crate::files) fn jpeg(image: &RgbImage, side: u32, quality: u8) -> Option<Vec<u8>> {
    let (width, height) = image.dimensions();
    if width.max(height) <= side {
        return encode(image.as_raw(), width, height, quality);
    }
    scaled(image, side, quality)
}

/// 最长边正好是 side，小的放大。
fn scaled(image: &RgbImage, side: u32, quality: u8) -> Option<Vec<u8>> {
    let (width, height) = image.dimensions();
    let scale = f64::from(side) / f64::from(width.max(height));
    let fit = |v: u32| ((f64::from(v) * scale).round() as u32).max(1);
    let (w, h) = (fit(width), fit(height));
    let source = ImageRef::new(width, height, image.as_raw(), PixelType::U8x3).ok()?;
    let mut small = Image::new(w, h, PixelType::U8x3);
    let options = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::CatmullRom));
    Resizer::new().resize(&source, &mut small, &options).ok()?;
    encode(small.buffer(), w, h, quality)
}

fn encode(rgb: &[u8], width: u32, height: u32, quality: u8) -> Option<Vec<u8>> {
    let (width, height) = (width.try_into().ok()?, height.try_into().ok()?);
    let mut out = Vec::new();
    let mut encoder = Encoder::new(&mut out, quality);
    encoder.set_sampling_factor(SamplingFactor::F_2_2);
    encoder.set_optimized_huffman_tables(true);
    encoder.encode(rgb, width, height, ColorType::Rgb).ok()?;
    Some(out)
}

pub(in crate::files) fn data_uri(jpeg: &[u8]) -> String {
    format!("data:image/jpeg;base64,{}", STANDARD.encode(jpeg))
}

/// 存成不超过 max_bytes 的 JPEG，放不下就缩小。
fn fitting(image: &RgbImage, max_bytes: usize) -> Option<Vec<u8>> {
    let longest = image.width().max(image.height());
    let smaller = [2048, 1280].into_iter().filter(|&side| side < longest);
    [longest]
        .into_iter()
        .chain(smaller)
        // 超长条的图，原尺寸存不了 JPEG，缩小了还能存
        .filter_map(|side| jpeg(image, side, 90))
        .find(|data| data.len() <= max_bytes)
}

/// 是不是动图。拿不准时按动图算。
fn animated(raw: &[u8]) -> bool {
    let source = Cursor::new(raw);
    match image::guess_format(raw) {
        // 几张 JPEG 存在一起的（立体照片、HDR 增益图）看第一张，不是动图
        Ok(ImageFormat::Jpeg) => false,
        Ok(ImageFormat::Gif) => {
            let more = |gif: GifDecoder<_>| gif.into_frames().flatten().nth(1).is_some();
            GifDecoder::new(source).map_or(true, more)
        }
        Ok(ImageFormat::WebP) => WebPDecoder::new(source).map_or(true, |w| w.has_animation()),
        Ok(ImageFormat::Png) => PngDecoder::new(source)
            .and_then(|png| png.is_apng())
            .unwrap_or(true),
        _ => true,
    }
}
