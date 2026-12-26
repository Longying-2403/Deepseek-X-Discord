//! 几份用 reportlab 做的 PDF，加上现场拼的。
use super::{pages, read};
use crate::files::{
    images,
    tests::{RED, near, open, solid},
};
use hayro::hayro_syntax::Pdf;
use image::Rgb;
use serde_json::{Value, json};

const RGB8: &str = "/ColorSpace/DeviceRGB/BitsPerComponent 8";
/// F1 是普通的英文字体，F2 是中文字体，F3 不写每个编号是什么字。
const FONTS: &str = "/Font<</F1<</Type/Font/Subtype/Type1/BaseFont/Helvetica/Encoding/WinAnsiEncoding>>\
    /F2<</Type/Font/Subtype/Type0/BaseFont/STSong-Light/Encoding/UniGB-UCS2-H/DescendantFonts[\
    <</Type/Font/Subtype/CIDFontType0/BaseFont/STSong-Light/DW 1000\
    /CIDSystemInfo<</Registry(Adobe)/Ordering(GB1)/Supplement 2>>>>]>>\
    /F3<</Type/Font/Subtype/Type0/BaseFont/Secret/Encoding/Identity-H/DescendantFonts[\
    <</Type/Font/Subtype/CIDFontType2/BaseFont/Secret/DW 1000\
    /CIDSystemInfo<</Registry(Adobe)/Ordering(Identity)/Supplement 0>>>>]>>>>";

/// 拼一个 PDF。每页是 (宽, 高, 转多少度, 画什么)，后面是图：(宽, 高, 存法, 内容)。
fn pdf(pages: &[(u32, u32, u32, &str)], pictures: &[(u32, u32, &str, Vec<u8>)]) -> Vec<u8> {
    let first_picture = 3 + 2 * pages.len();
    let names: String = (0..pictures.len())
        .map(|i| format!("/I{i} {} 0 R ", first_picture + i))
        .collect();
    let kids: String = (0..pages.len())
        .map(|i| format!("{} 0 R ", 3 + 2 * i))
        .collect();
    let mut objects = vec![
        b"<</Type/Catalog/Pages 2 0 R>>".to_vec(),
        format!("<</Type/Pages/Kids[{kids}]/Count {}>>", pages.len()).into_bytes(),
    ];
    for (i, (width, height, turn, draw)) in pages.iter().enumerate() {
        objects.push(
            format!(
                "<</Type/Page/Parent 2 0 R/MediaBox[0 0 {width} {height}]/Rotate {turn}\
                 /Resources<<{FONTS}/XObject<<{names}>>>>/Contents {} 0 R>>",
                4 + 2 * i
            )
            .into_bytes(),
        );
        let length = draw.len();
        objects.push(format!("<</Length {length}>>stream\n{draw}\nendstream").into_bytes());
    }
    for (width, height, how, data) in pictures {
        let head = format!(
            "<</Type/XObject/Subtype/Image/Width {width}/Height {height}{how}/Length {}>>stream\n",
            data.len()
        );
        objects.push([head.as_bytes(), data, b"\nendstream"].concat());
    }
    let mut out = b"%PDF-1.7\n".to_vec();
    let mut table = String::from("0000000000 65535 f \n");
    for (i, object) in objects.iter().enumerate() {
        table += &format!("{:010} 00000 n \n", out.len());
        out.extend(format!("{} 0 obj\n", i + 1).into_bytes());
        out.extend(object);
        out.extend(b"\nendobj\n");
    }
    let (start, size) = (out.len(), objects.len() + 1);
    out.extend(
        format!(
            "xref\n0 {size}\n{table}trailer<</Size {size}/Root 1 0 R>>\n\
             startxref\n{start}\n%%EOF\n"
        )
        .into_bytes(),
    );
    out
}

/// 一页里读出来的文字，不带页码。
fn text(draw: &str) -> String {
    let got = read(pdf(&[(600, 800, 0, draw)], &[]), 20_000);
    let text = got["text"].as_str().unwrap_or_else(|| panic!("{got}"));
    text.strip_prefix("[第 1 页]\n").unwrap_or_default().into()
}

#[test]
fn documents_from_other_programs() {
    let two = json!(
        "[第 1 页]\n第一页：今天下午三点开会，请提前看一下这份资料。\nHello PDF\n\n\
        [第 2 页]\n第二页：会后把意见发给我，周五之前汇总。"
    );
    let open = include_bytes!("../../../tests/fixtures/text.pdf");
    let got = read(open.to_vec(), 20_000);
    assert_eq!(
        got,
        json!({"kind":"PDF","text":two,"detail":"共 2 页","images":[],"truncated":false})
    );
    // 只限制了打印的，用空密码就能打开。真有密码的说清楚
    let limited = include_bytes!("../../../tests/fixtures/no-print.pdf");
    assert_eq!(read(limited.to_vec(), 20_000)["text"], two);
    let locked = include_bytes!("../../../tests/fixtures/locked.pdf");
    let locked = read(locked.to_vec(), 20_000);
    assert_eq!(locked, json!({"error":"PDF 有打开密码，读不了"}));
    // 填在表单里的也要读
    let form = include_bytes!("../../../tests/fixtures/form.pdf");
    let form = read(form.to_vec(), 20_000);
    assert!(form["text"].as_str().unwrap().ends_with("Ada Lovelace"));
}

/// PDF 里没有空格和换行，靠位置认。
#[test]
fn letters_are_joined_into_words_and_lines() {
    for (draw, want) in [
        (
            "BT /F1 12 Tf 72 700 Td (Hello) Tj 40 0 Td (World) Tj ET",
            "Hello World",
        ),
        // 微调字距不是空格，空得大了才是
        (
            "BT /F1 12 Tf 72 700 Td [(W) 80 (or) -20 (ld)] TJ ET",
            "World",
        ),
        ("BT /F1 12 Tf 72 700 Td [(one) -400 (two)] TJ ET", "one two"),
        // 本来就有空格的，不再加一个
        (
            "BT /F1 12 Tf 72 700 Td [(one ) -400 (two)] TJ ET",
            "one two",
        ),
        // 汉字之间本来就松一些
        ("BT /F2 12 Tf 72 700 Td [<4F60> -300 <597D>] TJ ET", "你好"),
        (
            "BT /F2 12 Tf 72 700 Td [<59D3540D> -2000 <91D1989D>] TJ ET",
            "姓名 金额",
        ),
        // 上标还在这一行
        (
            "BT /F1 12 Tf 72 700 Td (x) Tj 5 Ts /F1 8 Tf (2) Tj 0 Ts /F1 12 Tf ( + 1) Tj ET",
            "x2 + 1",
        ),
        (
            "BT /F1 12 Tf 14 TL 72 700 Td (first) Tj T* (second) Tj ET",
            "first\nsecond",
        ),
        // 先写右边一栏、再写左边一栏
        (
            "BT /F1 12 Tf 300 700 Td (right) Tj -228 0 Td (left) Tj ET",
            "right\nleft",
        ),
        // 竖着转了 90 度的字，自己是一行
        (
            "BT /F1 12 Tf 72 700 Td (flat) Tj 0 1 -1 0 300 400 Tm (upright) Tj ET",
            "flat\nupright",
        ),
        // 看不见的字：扫描件识别出来的文字这样存
        (
            "BT 3 Tr /F1 12 Tf 72 700 Td (hidden layer) Tj ET",
            "hidden layer",
        ),
    ] {
        assert_eq!(text(draw), want, "{draw}");
    }
    // 横着存、标明要转 90 度的一页，转正以后照样一行一行读
    let draw =
        "BT /F1 12 Tf 0 1 -1 0 100 100 Tm (first line) Tj 0 1 -1 0 120 100 Tm (second line) Tj ET";
    let got = read(pdf(&[(600, 800, 90, draw)], &[]), 20_000);
    assert_eq!(got["text"], "[第 1 页]\nfirst line\nsecond line");
}

#[test]
fn long_and_broken_files_say_so() {
    let line = |i: usize| {
        let words = "some words that fill the page ".repeat(8);
        format!("BT /F1 8 Tf 20 700 Td (page {i} {words}) Tj ET")
    };
    let draws: Vec<_> = (1..=10).map(line).collect();
    let mut all: Vec<_> = draws.iter().map(|d| (600, 800, 0, d.as_str())).collect();
    let got = read(pdf(&all, &[]), 700);
    assert_eq!(got["detail"], "共 10 页，文字只读到第 3 页");
    assert_eq!(got["truncated"], true);
    assert!(got["text"].as_str().unwrap().chars().count() <= 700);
    // 最后一页是空白的，不能说成没读到
    all.truncate(2);
    all.push((600, 800, 0, ""));
    let got = read(pdf(&all, &[]), 20_000);
    assert_eq!(
        (&got["detail"], &got["truncated"]),
        (&json!("共 3 页"), &json!(false))
    );

    let broken = json!({"error":"PDF 损坏了，打不开"});
    assert_eq!(read(b"%PDF-1.4 junk".repeat(20), 1000), broken);
    let blank = json!({"error":"PDF（共 2 页）里没有能读的文字"});
    assert_eq!(read(pdf(&[(100, 100, 0, ""); 2], &[]), 1000), blank);
}

#[test]
fn pages_without_readable_text_are_shown_as_pictures() {
    let picture = [(2, 1, RGB8, vec![200, 10, 10, 10, 10, 200])];
    let scan = "q 200 0 0 100 0 0 cm /I0 Do Q";
    let got = read(pdf(&[(200, 100, 0, scan); 4], &picture), 1000);
    let shown = |got: &Value| got["images"].as_array().unwrap().len();
    assert_eq!((shown(&got), &got["text"]), (3, &json!("")));
    assert_eq!(
        got["detail"],
        "共 4 页，文字很少（可能是扫描件），附上前 3 页的图"
    );
    // 只有一两个字的也看图，字照样留着
    let few = format!("{scan} BT /F1 12 Tf 10 50 Td (No. 7) Tj ET");
    let got = read(pdf(&[(200, 100, 0, &few)], &picture), 1000);
    assert_eq!((shown(&got), &got["text"]), (1, &json!("[第 1 页]\nNo. 7")));
    // 大半的字不知道是什么：别悄悄少读一大截
    let known = "BT /F1 8 Tf 10 80 Td (only this one line of the page can be read) Tj ET";
    let secret = format!(
        "{scan} {known} BT /F3 8 Tf 10 50 Td <{}> Tj ET",
        "0102".repeat(60)
    );
    let got = read(pdf(&[(200, 100, 0, &secret)], &picture), 1000);
    assert_eq!(shown(&got), 1);
    assert_eq!(got["detail"], "共 1 页，有很多字认不出来，附上前 1 页的图");
    assert!(got["text"].as_str().unwrap().ends_with("can be read"));
}

#[test]
fn scanned_pages_are_drawn_whole_and_upright() {
    let blue = Rgb([10, 10, 200]);
    let photo = |color| images::jpeg(&solid(40, 20, color), 40, 90).unwrap();
    let jpeg = format!("{RGB8}/Filter/DCTDecode");
    let palette = "/ColorSpace[/Indexed/DeviceRGB 1<0A0AC8C80A0A>]/BitsPerComponent 1";
    let (above, below) = (
        "q 200 0 0 50 0 50 cm /I0 Do Q",
        "q 200 0 0 50 0 0 cm /I1 Do Q",
    );
    let (left, right) = (
        "q 100 0 0 100 0 0 cm /I0 Do Q",
        "q 100 0 0 100 100 0 cm /I1 Do Q",
    );
    let (strips, turned) = (format!("{above} {below}"), format!("{left} {right}"));
    let raw = pdf(
        &[
            // 上下两条拼成一页，有的扫描仪这样存
            (200, 100, 0, &strips),
            // 横着存、标明要转 90 度：左边转到上面
            (200, 100, 90, &turned),
            // 只有两种颜色的调色板图
            (100, 200, 0, "q 100 0 0 200 0 0 cm /I2 Do Q"),
        ],
        &[
            (40, 20, &jpeg, photo(RED)),
            (40, 20, &jpeg, photo(blue)),
            // 每行 8 个像素占一个字节，上面两行红，下面两行蓝
            (8, 4, palette, vec![0xff, 0xff, 0, 0]),
        ],
    );
    let images = pages::previews(&Pdf::new(raw).unwrap(), 3, 100);
    assert_eq!(images.len(), 3);
    for (uri, size) in images.iter().zip([(100, 50), (50, 100), (50, 100)]) {
        let image = open(uri);
        assert_eq!(image.dimensions(), size);
        let (x, y) = (size.0 / 2, size.1 / 4);
        let (top, bottom) = (*image.get_pixel(x, y), *image.get_pixel(x, 3 * y));
        assert!(near(top, RED) && near(bottom, blue), "{top:?} {bottom:?}");
    }
}

#[test]
fn blank_and_tiny_pages() {
    let picture = [(2, 1, RGB8, vec![200, 10, 10, 10, 10, 200])];
    let draw = "q 30 0 0 30 0 0 cm /I0 Do Q";
    let raw = pdf(&[(30, 30, 0, ""), (30, 30, 0, draw)], &picture);
    let images = pages::previews(&Pdf::new(raw).unwrap(), 3, 1400);
    assert_eq!(images.len(), 1, "空白页不算");
    // 很小的页面不会放大到 1400
    assert_eq!(open(&images[0]).dimensions(), (120, 120));
    let empty = read(pdf(&[(0, 0, 0, draw)], &picture), 1000);
    assert!(empty.is_object());
}
