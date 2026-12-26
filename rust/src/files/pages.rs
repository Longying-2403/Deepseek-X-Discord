//! 扫描件没有文字，把前几页画成图给模型看。只在子进程里运行。
use super::images;
use hayro::{
    PixmapSettings, RenderCache, RenderSettings, hayro_interpret::InterpreterSettings,
    hayro_syntax::Pdf, hayro_syntax::page::Page, render, vello_cpu::color::palette::css::WHITE,
};
use image::RgbImage;
use std::panic::{AssertUnwindSafe, catch_unwind};

/// 一页最多放大到 288 dpi（PDF 的一点是 1/72 英寸）。名片那样的小页面，再放大也不会更清楚。
const MAX_SCALE: f32 = 4.;

/// 前几页的图，画不出来的和空白的不算。
pub(super) fn previews(raw: Vec<u8>, count: usize, side: u32) -> Vec<String> {
    let Ok(pdf) = Pdf::new(raw) else {
        return Vec::new();
    };
    let cache = RenderCache::new();
    let pages = pdf.pages().iter().take(count);
    pages
        .filter_map(|page| {
            // 有一页坏了，别的页照样看
            catch_unwind(AssertUnwindSafe(|| draw(page, &cache, side)))
                .ok()
                .flatten()
        })
        .collect()
}

fn draw<'a>(page: &'a Page<'a>, cache: &RenderCache<'a>, side: u32) -> Option<String> {
    let (width, height) = page.render_dimensions();
    let scale = (side as f32 / width.max(height)).min(MAX_SCALE);
    let drawn = render(
        page,
        cache,
        &InterpreterSettings::default(),
        &RenderSettings::default(),
        &PixmapSettings {
            x_scale: scale,
            y_scale: scale,
            bg_color: WHITE,
        },
    );
    let pixels = drawn.data().iter().flat_map(|p| [p.r, p.g, p.b]).collect();
    let image = RgbImage::from_raw(drawn.width().into(), drawn.height().into(), pixels)?;
    let mut pixels = image.pixels();
    let first = pixels.next()?;
    if pixels.all(|p| p == first) {
        return None;
    }
    Some(images::data_uri(&images::jpeg(&image, side, 80)?))
}
