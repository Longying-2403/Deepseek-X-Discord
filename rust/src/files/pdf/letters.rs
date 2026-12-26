//! PDF 里只写着哪个字画在哪里，没有行和空格。按画的顺序，看位置把字连成行。
use hayro::{
    hayro_interpret::{
        BlendMode, ClipPath, Context, Device, DrawMode, DrawProps, Image, ImageDrawProps,
        InterpreterCache, InterpreterSettings, SoftMask, TransformExt,
        font::{Glyph, GlyphRun},
        hayro_cmap::{BfString, WritingMode},
        interpret_page,
    },
    hayro_syntax::page::Page,
    kurbo::{Affine, BezPath, Point, Rect, Vec2},
};
use skrifa::{FontRef, MetadataProvider};
use std::collections::HashMap;

/// 逐页读文字。同一个文件里的字体只查一次。
#[derive(Default)]
pub(super) struct Reader<'a> {
    cache: InterpreterCache<'a>,
    settings: InterpreterSettings,
    /// 字体文件自带的对照表：第几个字形是哪个字。
    fonts: HashMap<u128, HashMap<u32, char>>,
    /// 画出来了、却不知道是什么字的有多少。
    pub unknown: usize,
}

impl<'a> Reader<'a> {
    pub fn page(&mut self, page: &Page<'a>) -> String {
        let (width, height) = page.render_dimensions();
        let area = Rect::new(0., 0., width.into(), height.into());
        let upright = page.initial_transform(true).to_kurbo();
        let settings = self.settings.clone();
        let mut context = Context::new(upright, area, &self.cache, page.xref(), settings);
        let mut lines = Lines {
            fonts: &mut self.fonts,
            text: String::new(),
            last: None,
            unknown: 0,
        };
        interpret_page(page, &mut context, &mut lines);
        self.unknown += lines.unknown;
        lines.text
    }
}

struct Lines<'r> {
    fonts: &'r mut HashMap<u128, HashMap<u32, char>>,
    text: String,
    last: Option<Letter>,
    unknown: usize,
}

/// 上一个字。
struct Letter {
    start: Point,
    end: Point,
    /// 往哪个方向写，长度是 1。
    along: Vec2,
    size: f64,
    /// 汉字、假名这类一个占一格的字。
    square: bool,
}

impl Lines<'_> {
    /// 这个字形是什么字。
    fn meaning(&mut self, glyph: &Glyph) -> Option<String> {
        let text = match glyph.as_unicode() {
            Some(BfString::Char(c)) => c.to_string(),
            Some(BfString::String(text)) => text,
            None => match glyph {
                // 老的 TeX 文档用点阵字体，不写是什么字，不过编号多半就是 ASCII
                Glyph::Type3(glyph) => u8::try_from(glyph.char_code()).ok().map(char::from)?.into(),
                Glyph::Outline(glyph) => {
                    let font = glyph.font_data()?;
                    let known = self.fonts.entry(font.cache_key).or_insert_with(|| {
                        let font = FontRef::new(font.data.as_ref().as_ref());
                        let table = font.iter().flat_map(|f| f.charmap().mappings());
                        table
                            .filter_map(|(code, id)| Some((id.to_u32(), char::from_u32(code)?)))
                            .collect()
                    });
                    known.get(&glyph.glyph_id().to_u32())?.to_string()
                }
            },
        };
        // Word 的项目符号用的是符号字体里自己编的号
        if matches!(
            text.as_str(),
            "\u{f0b7}" | "\u{f0a7}" | "\u{f0d8}" | "\u{f06c}"
        ) {
            return Some("•".into());
        }
        let odd = |c: char| c.is_control() && !c.is_whitespace() || private(c);
        (!text.contains(odd)).then_some(text)
    }

    /// at 把字的坐标（一个字高 1000）换成页面上的。width 是写完这个字要往前走多少。
    fn put(&mut self, text: &str, at: Affine, width: f64, vertical: bool) {
        let step = if vertical {
            Vec2::new(0., -width.abs().max(1.))
        } else {
            Vec2::new(width, 0.)
        };
        let start = at * Point::ZERO;
        let end = at * step.to_point();
        let up = at * Point::new(0., 1000.) - start;
        let ahead =
            at * (if vertical {
                Point::new(0., -1000.)
            } else {
                Point::new(1000., 0.)
            }) - start;
        let (size, length) = (up.hypot(), ahead.hypot());
        if !(size.is_finite() && size > 0. && length > 0.) {
            return;
        }
        let letter = Letter {
            start,
            end,
            along: ahead / length,
            size: size.min(length * 2.),
            square: text.chars().any(square),
        };
        if let Some(gap) = self.last.as_ref().and_then(|last| last.gap(&letter)) {
            let blank = text.starts_with(char::is_whitespace);
            if gap == '\n' || !blank && !self.text.ends_with(char::is_whitespace) {
                self.text.push(gap);
            }
        }
        self.text.push_str(text);
        self.last = Some(letter);
    }
}

impl Letter {
    /// 和下一个字之间要不要换行或者空一格。
    fn gap(&self, next: &Self) -> Option<char> {
        let size = self.size.max(next.size);
        let turned = self.along.dot(next.along) < 0.9;
        let ahead = (next.start - self.end).dot(self.along);
        let aside = (next.start - self.end).cross(self.along).abs();
        // 上标、下标离得不远，还算同一行。往回跳的是另起一行，或者另一栏
        if turned || aside > size * 0.6 || ahead < -size * 1.5 {
            return Some('\n');
        }
        // 汉字之间本来就松一些，空得明显才算
        let space = if self.square && next.square {
            0.7
        } else {
            0.17
        };
        (ahead > size * space).then_some(' ')
    }
}

/// 没有公认意思的字：各家自己编的，和表示“认不出”的。
fn private(c: char) -> bool {
    matches!(c, '\u{e000}'..='\u{f8ff}' | '\u{fff0}'..='\u{ffff}' | '\u{f0000}'..)
}

fn square(c: char) -> bool {
    matches!(c, '\u{2e80}'..='\u{9fff}' | '\u{ac00}'..='\u{d7a3}' | '\u{f900}'..='\u{faff}' | '\u{ff00}'..='\u{ff60}')
}

impl<'a> Device<'a> for Lines<'_> {
    fn draw_glyph_run(&mut self, run: &GlyphRun<'_, 'a>, props: DrawProps<'a>, _: &DrawMode) {
        let vertical = matches!(run.writing_mode(), WritingMode::Vertical);
        for glyph in run.glyphs() {
            let width = match &**glyph {
                Glyph::Outline(glyph) => glyph.advance_width(),
                Glyph::Type3(glyph) => glyph.advance_width(),
            };
            let Some(text) = self.meaning(glyph) else {
                self.unknown += 1;
                continue;
            };
            let at = props.transform * glyph.transform();
            self.put(&text, at, width.unwrap_or(500.).into(), vertical);
        }
    }

    // 只要文字，别的都不画
    fn draw_path(&mut self, _: &BezPath, _: DrawProps<'a>, _: &DrawMode) {}
    fn push_clip_path(&mut self, _: &ClipPath) {}
    fn push_transparency_group(
        &mut self,
        _: f32,
        _: Option<SoftMask<'a>>,
        _: BlendMode,
        _: bool,
        _: bool,
    ) {
    }
    fn draw_image(&mut self, _: Image<'a, '_>, _: ImageDrawProps<'a>) {}
    fn pop_clip(&mut self) {}
    fn pop_transparency_group(&mut self) {}
}
