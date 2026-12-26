//! 认出文本文件是哪种编码。UTF-8 以外的老文件（GBK、Big5、Shift_JIS……）自己不写明，只能从字节里猜。
use crate::textutil::simplified;
use chardetng::{EncodingDetector, Iso2022JpDetection, Utf8Detection};
use encoding_rs::{BIG5, EUC_JP, EUC_KR, Encoding, GBK, SHIFT_JIS, UTF_8, UTF_16BE, UTF_16LE};
use std::{collections::HashSet, sync::LazyLock};

/// 只看开头这么多字节，文件再大也一样快。
const SAMPLE: usize = 200_000;
/// 比较哪种读法更像真的，看这么多字就够了。
const ENOUGH: u32 = 2000;

static COMMON: LazyLock<HashSet<char>> = LazyLock::new(|| {
    include_str!("common.txt")
        .lines()
        .filter(|line| !line.starts_with('#'))
        .flat_map(str::chars)
        .collect()
});

/// 解码文本文件，看起来是二进制时返回 None。认不出的个别字节换成“�”。
pub(super) fn decode(raw: &[u8]) -> Option<String> {
    if let Some(text) = marked(raw) {
        return Some(text);
    }
    if raw[..raw.len().min(SAMPLE)].contains(&0) {
        return None;
    }
    if let Ok(text) = std::str::from_utf8(raw) {
        return Some(text.into());
    }
    let encoding = if mostly_utf8(raw) {
        UTF_8
    } else {
        guess(sample(raw))
    };
    Some(encoding.decode_without_bom_handling(raw).0.into_owned())
}

/// 开头有标记（BOM）的，照标记读。UTF-32 的标记前两个字节和 UTF-16 一样，要先看。
fn marked(raw: &[u8]) -> Option<String> {
    let utf32 = |read: fn([u8; 4]) -> u32| {
        raw[4..]
            .chunks(4)
            .map(|c| c.try_into().ok().and_then(|c| char::from_u32(read(c))))
            .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect()
    };
    let plain = |encoding: &'static Encoding, skip: usize| {
        let (text, _) = encoding.decode_without_bom_handling(&raw[skip..]);
        text.into_owned()
    };
    match raw {
        [0xef, 0xbb, 0xbf, ..] => Some(plain(UTF_8, 3)),
        [0xff, 0xfe, 0, 0, ..] => Some(utf32(u32::from_le_bytes)),
        [0, 0, 0xfe, 0xff, ..] => Some(utf32(u32::from_be_bytes)),
        [0xff, 0xfe, ..] => Some(plain(UTF_16LE, 2)),
        [0xfe, 0xff, ..] => Some(plain(UTF_16BE, 2)),
        _ => None,
    }
}

/// UTF-8 文件里夹着几个坏字节，或者末尾断在半个字上。别的编码碰巧凑出这么多完整的 UTF-8 字是不可能的。
fn mostly_utf8(raw: &[u8]) -> bool {
    let (mut good, mut bad) = (0, 0);
    for chunk in raw.utf8_chunks() {
        good += chunk.valid().chars().filter(|c| !c.is_ascii()).count();
        bad += usize::from(!chunk.invalid().is_empty());
    }
    good > bad * 10
}

/// 截在换行处，别把一个双字节的字切成两半。
fn sample(raw: &[u8]) -> &[u8] {
    if raw.len() <= SAMPLE {
        return raw;
    }
    let head = &raw[..SAMPLE];
    let line = head.iter().rposition(|&b| b == b'\n');
    line.map_or(head, |end| &head[..=end])
}

/// 先听 chardetng（火狐浏览器用的那个）的。字太少时它分不清中日韩文，再看哪种读法里常用字最多。
fn guess(raw: &[u8]) -> &'static Encoding {
    let mut detector = EncodingDetector::new(Iso2022JpDetection::Deny);
    detector.feed(raw, true);
    let detected = detector.guess(None, Utf8Detection::Deny);

    let readings = [GBK, BIG5, EUC_KR, SHIFT_JIS, EUC_JP];
    let (best, reading) = readings
        .map(|encoding| (encoding, Reading::new(encoding, raw)))
        .into_iter()
        .max_by(|a, b| {
            let weight = |(encoding, reading): &(&'static Encoding, Reading)| {
                // 一样像的时候信检测器，再不然当中文：这里的人多半说中文
                let chinese = [GBK, BIG5].contains(encoding);
                reading.score
                    + f64::from(u8::from(*encoding == detected)) * 0.2
                    + f64::from(u8::from(chinese)) * 0.15
            };
            weight(a).total_cmp(&weight(b))
        })
        .expect("有五种读法");
    // 检测器说是西文、俄文、泰文这类一个字节一个字母的：除非按中日韩文读出来几乎都是常用字，不然听它的
    let enough = if reading.chars < 12 { 0.75 } else { 0.4 };
    if readings.contains(&detected) || reading.adjacent && reading.score >= enough {
        best
    } else {
        detected
    }
}

/// 按某种编码读出来像不像真的。
struct Reading {
    /// 平均每个字的分数，全是常用字是 1。
    score: f64,
    /// ASCII 以外的字数。
    chars: u32,
    /// 有没有挨在一起的字。西文里的重音字母大多夹在普通字母中间。
    adjacent: bool,
}

impl Reading {
    fn new(encoding: &'static Encoding, raw: &[u8]) -> Self {
        let (text, _) = encoding.decode_without_bom_handling(raw);
        let half_width = encoding == SHIFT_JIS && half_width_katakana(raw);
        let (mut total, mut chars, mut adjacent, mut last_wide) = (0., 0, false, false);
        for c in text.chars() {
            let wide = !c.is_ascii();
            adjacent |= wide && last_wide;
            last_wide = wide;
            if wide {
                total += match c {
                    '\u{ff61}'..='\u{ff9f}' if half_width => 0.6,
                    _ => familiarity(encoding, c),
                };
                chars += 1;
                if chars == ENOUGH {
                    break;
                }
            }
        }
        Self {
            score: total / f64::from(chars.max(1)),
            chars,
            adjacent,
        }
    }
}

/// 按这种编码读出来的一个字有多常见。
fn familiarity(encoding: &'static Encoding, c: char) -> f64 {
    let common = COMMON.contains(&simplified(c));
    let chinese = [GBK, BIG5].contains(&encoding);
    let japanese = [SHIFT_JIS, EUC_JP].contains(&encoding);
    match c {
        // 汉字，日文和韩文里也有
        '\u{3400}'..='\u{9fff}' | '\u{f900}'..='\u{faff}' => match (common, chinese) {
            (true, true) => 1.,
            (true, false) => 0.6,
            _ => -0.4,
        },
        '\u{ac00}'..='\u{d7a3}' if common => 1.,
        '\u{3041}'..='\u{30ff}' if japanese => 1.,
        // 标点
        '\u{3000}'..='\u{3020}' | '\u{ff01}'..='\u{ff5e}' => 0.5,
        '“' | '”' | '‘' | '’' | '…' | '—' | '·' => 0.5,
        // 解不出来的，和很少见的
        _ => -1.,
    }
}

/// 全是半角片假名的日文表格（老的收银机常这样写）。浊点只能跟在能加浊点的假名后面，靠这个认。
/// 俄文的老编码也落在这一段，不过它用不到前半截。
fn half_width_katakana(raw: &[u8]) -> bool {
    let (mut kana, mut early, mut voiced) = (0, 0, 0);
    let mut last = 0;
    for &b in raw {
        match b {
            0..=0x7f => (),
            0xde | 0xdf => {
                let takes =
                    matches!(last, 0xca..=0xce) || b == 0xde && matches!(last, 0xb3 | 0xb6..=0xc4);
                if !takes {
                    return false;
                }
                voiced += 1;
            }
            0xa1..=0xdd => {
                kana += 1;
                early += u32::from(b < 0xc0);
            }
            _ => return false,
        }
        last = b;
    }
    voiced > 0 && early * 4 >= kana
}
