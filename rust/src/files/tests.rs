//! 编码、文本和图片：直接测读法。子进程、超时和降权在 rust/tests/files_worker.rs 里测。
use super::{charset::decode, images, text};
use base64::{Engine, engine::general_purpose::STANDARD};
use encoding_rs::*;
use image::{
    DynamicImage, ExtendedColorType, ImageEncoder, ImageFormat, Rgb, RgbImage, Rgba, RgbaImage,
    codecs::{gif::GifEncoder, png::PngEncoder},
};
use jpeg_encoder::{ColorType, Encoder};
use serde_json::{Value, json};
use std::{
    io::Cursor,
    time::{Duration, Instant},
};

pub(super) const RED: Rgb<u8> = Rgb([200, 10, 10]);
const WHITE: Rgb<u8> = Rgb([255; 3]);

// ── 编码 ──

/// 用这种编码存，再读回来，应该一个字不差。
fn same(encoding: &'static Encoding, texts: &[&str]) {
    for text in texts {
        let (raw, _, unmappable) = encoding.encode(text);
        assert!(!unmappable, "{} 里没有这些字：{text}", encoding.name());
        let got = decode(&raw);
        assert_eq!(got.as_deref(), Some(*text), "{}", encoding.name());
    }
}

#[test]
fn chinese_files_in_old_encodings() {
    same(
        GBK,
        &[
            "简体中文：天下大势，分久必合，合久必分。",
            "姓名,金额\n张三,100\n李四,200\n",
            "日期,项目,花费\n10月1日,火锅,268\n",
            "商品,数量\n苹果,3\n香蕉,5\n",
            "名称,数量,单价\n苹果,3,5.5\n香蕉,12,2.8\n",
            "# 读取用户列表\nusers = load_users()\n",
            // 只有几个字，别当成日文、韩文或者俄文
            "你好",
            "测试",
            "备忘录\n买牛奶\n",
            "设置",
            "卢旺达",
            "立即备份",
            "当前 IP",
            "过滤器",
        ],
    );
    same(
        BIG5,
        &[
            "繁體中文：話說天下大勢，分久必合，合久必分。",
            "姓名,年齡,城市\n陳志明,29,台北\n林美玲,34,高雄\n黃建國,41,台中\n",
            "你好，今天的會議下午三點開始。\n請提前閱讀資料。\n",
            "1\n00:00:01,000 --> 00:00:03,000\n你要去哪裡？\n",
            "E417: 缺少參數: %s",
            "\n# 全域變數:\n",
            "火鍋店訂位。\n",
            "無法連線",
            "用戶端",
            "終端機",
            "東帝汶",
            "“停”",
            "Ｑ＆Ａ：",
        ],
    );
}

#[test]
fn japanese_and_korean_files_in_old_encodings() {
    // 半角片假名的表格，老的收银机常这样存
    let sales = "ｺｰﾄﾞ,ｼｮｳﾋﾝﾒｲ,ﾀﾝｶ,ｽｳﾘｮｳ\r\n".to_owned()
        + &(0..1500)
            .map(|i| format!("{i:04},ﾘﾝｺﾞ,{},{}\r\n", 100 + i % 50, i % 9 + 1))
            .collect::<String>();
    same(
        SHIFT_JIS,
        &[
            "こんにちは。今日の会議は午後三時から始まります。\n資料を事前に読んでおいてください。\n",
            "東京都千代田区丸の内一丁目\n大阪府大阪市北区梅田三丁目\n",
            "【主人公】「ここはどこだ……？」\n【少女】「やっと目が覚めたのね」\n",
            "（笑）",
            &sales,
        ],
    );
    same(
        EUC_JP,
        &[
            "[00:12.34]君と初めて会った日\n[00:18.90]空はとても青かった\n",
            "【主人公】「ここはどこだ……？」\n【少女】「やっと目が覚めたのね」\n",
            "登録中",
            "証明機関",
            "現在の状態",
            "お知らせ",
        ],
    );
    let statute =
        "大韓民國 憲法 第一條 大韓民國은 民主共和國이다. 第二條 國民의 要件은 法律로 定한다.\n";
    same(
        EUC_KR,
        &[
            "안녕하세요. 오늘 회의는 오후 세 시에 시작합니다.\n자료는 미리 읽어 주세요.\n",
            "대한민국(大韓民國)은 동아시아의 한반도 남부에 위치한 나라이다. 수도는 서울특별시이다.\n",
            "ㅋㅋㅋ 진짜 웃기다\n오늘 저녁 뭐 먹을래?\n치킨 ㄱㄱ\n",
            "연결 보여주기",
            "%s에서 계속",
            "\n--- 자동-명령 ---",
            "도움말",
            "이름별",
            "터미널",
            &statute.repeat(300),
        ],
    );
}

#[test]
fn other_languages_are_not_taken_for_chinese() {
    same(
        WINDOWS_1252,
        &[
            "Größe: 12 cm, Länge: 30 cm, für Anfänger geeignet\n",
            "Où est la bibliothèque ? Elle est fermée l'été.\n",
            "¿Cuántos años tienes? Mañana será otro día.\n",
            "Smörgåsbord på fredag, och räksmörgås på lördag\n",
            "Préfixe",
            "Mål:",
        ],
    );
    same(WINDOWS_1250, &["Příliš žluťoučký kůň úpěl ďábelské ódy\n"]);
    same(
        ISO_8859_2,
        &["Zażółć gęślą jaźń. Proszę wpisać nazwę użytkownika.\n"],
    );
    let russian = "Привет! Встреча сегодня в три часа дня. Прочитайте материалы заранее.\n";
    same(WINDOWS_1251, &[russian]);
    same(KOI8_R, &[russian]);
    same(IBM866, &[russian]);
    same(
        WINDOWS_874,
        &["สวัสดีครับ วันนี้ประชุมตอนบ่ายสามโมง กรุณาอ่านเอกสารล่วงหน้า\n"],
    );
    same(
        WINDOWS_1254,
        &["Lütfen kullanıcı adınızı ve şifrenizi giriniz\n"],
    );
}

#[test]
fn unicode_marks_and_binary_files() {
    let utf16 = |swap: bool, text: &str| -> Vec<u8> {
        let units = "\u{feff}".encode_utf16().chain(text.encode_utf16());
        units
            .flat_map(|u| {
                if swap {
                    u.to_be_bytes()
                } else {
                    u.to_le_bytes()
                }
            })
            .collect()
    };
    let utf32 = |swap: bool, text: &str| -> Vec<u8> {
        let units = "\u{feff}".chars().chain(text.chars()).map(u32::from);
        units
            .flat_map(|u| {
                if swap {
                    u.to_be_bytes()
                } else {
                    u.to_le_bytes()
                }
            })
            .collect()
    };
    let text = "带标记的文本🐟";
    for swap in [false, true] {
        assert_eq!(decode(&utf16(swap, text)).as_deref(), Some(text));
        assert_eq!(decode(&utf32(swap, text)).as_deref(), Some(text));
    }
    assert_eq!(decode("\u{feff}带 BOM".as_bytes()).unwrap(), "带 BOM");
    assert_eq!(
        decode("普通的 UTF-8 🐟".as_bytes()).unwrap(),
        "普通的 UTF-8 🐟"
    );
    // 断在半个字上的 UTF-32：读得出的照读
    let mut half = utf32(false, "半截");
    half.pop();
    assert_eq!(decode(&half).unwrap(), "半\u{fffd}");

    assert_eq!(decode(&(0..=255).collect::<Vec<u8>>()), None);
    let late = [vec![b'a'; 10_000], vec![0, b'b']].concat();
    assert_eq!(decode(&late), None, "开头 8 KB 之后才有 NUL");
}

/// 有几个坏字节也别整个换一种编码读。
#[test]
fn damaged_files_are_read_as_far_as_possible() {
    let log = "日志：服务启动了，一切正常。";
    let cut = &log.as_bytes()[..log.len() - 1];
    assert_eq!(decode(cut).unwrap(), "日志：服务启动了，一切正常\u{fffd}");
    let stray = [log.as_bytes(), &[0xff], log.as_bytes()].concat();
    assert_eq!(decode(&stray).unwrap(), format!("{log}\u{fffd}{log}"));

    // Big5 里的造字，标准的表里没有
    let table = "學號,姓名,班級\n110301,陳冠宇,三年一班\n110302,劉怡君,三年一班\n".repeat(20);
    let mut raw = BIG5.encode(&table).0.into_owned();
    let name = BIG5.encode("怡").0;
    let at = raw.windows(2).position(|w| w == &name[..]).unwrap();
    raw[at..at + 2].copy_from_slice(&[0x8f, 0xfe]);
    let got = decode(&raw).unwrap();
    assert!(
        got.starts_with("學號,姓名,班級\n110301,陳冠宇"),
        "{got:.40}"
    );
    assert!(got.ends_with("110302,劉怡君,三年一班\n"));

    // 断在半个字上
    let gbk = GBK.encode("今天下午三点开会，请提前看一下资料。").0;
    let got = decode(&gbk[..gbk.len() - 1]).unwrap();
    assert!(got.starts_with("今天下午三点开会，请提前看一下资料"));
}

#[test]
fn only_the_start_is_used_to_guess() {
    let line = "繁體中文的舊檔案，話說天下大勢，分久必合，合久必分。\n";
    // 不管 20 万字节切在一个字的哪一半，都要对
    for pad in 0..2 {
        let text = "x".repeat(pad) + &line.repeat(4500);
        let raw = BIG5.encode(&text).0;
        assert!(raw.len() > 200_000);
        assert!(decode(&raw).unwrap() == text, "{pad}");
    }
    // 一行都没有换行
    let text = line.trim_end().repeat(4500);
    assert!(decode(&BIG5.encode(&text).0).unwrap() == text);
    // 满是生僻字的，切在半个字上就认不出来了，要截在换行处
    let line = "饕餮纹觚、夔龙纹罍、蟠虺纹簋，黼黻华章\n";
    for pad in 0..2 {
        let text = "x".repeat(pad) + &line.repeat(6000);
        assert!(decode(&GBK.encode(&text).0).unwrap() == text, "{pad}");
    }
}

// ── 文本 ──

fn read(raw: impl AsRef<[u8]>, max_chars: usize) -> Value {
    text::read(raw.as_ref(), false, max_chars)
}

#[test]
fn long_text_is_cut_at_a_line_end() {
    let long: String = (0..2000)
        .map(|i| format!("第 {i} 行：{}\n", "内容".repeat(20)))
        .collect();
    let got = read(&long, 5000);
    let body = got["text"].as_str().unwrap();
    let n = body.chars().count();
    assert!((4500..=5000).contains(&n) && body.ends_with("内容"));
    assert!(long.starts_with(&format!("{body}\n")), "正好到一行的末尾");
    let total = long.chars().count();
    assert_eq!(
        got["detail"],
        format!("只读了前 {n} 字（全文约 {total} 字）")
    );
    assert_eq!(got["truncated"], true);

    // 一行到底的，截在正中间
    let got = read("字".repeat(3000), 1000);
    assert_eq!(got["text"], "字".repeat(1000));
    assert_eq!(got["detail"], "只读了前 1000 字（全文约 3000 字）");
    // 换行在很前面的也是，不能为了截在换行处只剩个标题
    let got = read("标题\n".to_owned() + &"字".repeat(3000), 1000);
    assert_eq!(got["text"], "标题\n".to_owned() + &"字".repeat(997));
    assert_eq!(
        read("短", 1000),
        json!({"kind":"文本","text":"短","detail":"","truncated":false})
    );
}

#[test]
fn text_is_tidied_and_empty_or_binary_files_say_so() {
    let got = read("\r\n\n  标题  \r\n\r\n\r\n\r\n正文\t \r第二行\n", 100);
    assert_eq!(got["text"], "标题\n\n正文\n第二行");
    let empty = json!({"kind":"文本","detail":"是空文件"});
    assert_eq!(read("", 100), empty);
    assert_eq!(read("  \n ", 100), empty);
    let binary = json!({"error":"不是文本文件，这种格式读不了"});
    assert_eq!(read(b"\x00\x01\x02".repeat(100), 1000), binary);

    // 一长串空格不能越读越慢
    let start = Instant::now();
    let got = read((" ".repeat(400_000) + "x\n").repeat(3), 1200);
    assert!(start.elapsed() < Duration::from_secs(5));
    assert!(got["detail"].as_str().unwrap().contains("只读了前"));
}

#[test]
fn notebooks_keep_cells_and_drop_outputs() {
    let read = |book: &str| text::read(book.as_bytes(), true, 20_000)["text"].clone();
    let book = json!({"cells":[
        {"cell_type":"markdown","source":"# 标题"},
        {"cell_type":"code","source":["x = 1\n","print(x)\n"],
         "outputs":[{"data":{"image/png":"QUFB".repeat(5000)}}]},
        "坏掉的单元格",
    ]});
    assert_eq!(
        read(&book.to_string()),
        "[markdown]\n# 标题\n\n[code]\nx = 1\nprint(x)"
    );
    // 不像笔记本的，当普通文本读
    for odd in [r#"{"cells": 5}"#, "[1, 2]", "print(1)"] {
        assert_eq!(read(odd), odd);
    }
}

// ── 图片 ──

/// 8 × 8 的小图，用 Pillow 存的，这边的库存不出来。
const APNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAgAAAAICAIAAABLbSncAAAACGFjVEwAAAACAAAAAPONk3AAAAAaZmNUTAAAAAAAAAAIAAAACAAAAAAAAAAAAAAAAQAAw3t8MwAAABJJREFUeJxj/M+AHTDhEB+kEgDNQQEP6EHibwAAABpmY1RMAAAAAQAAAAgAAAAIAAAAAAAAAAAAAAABAABYCJbnAAAAGGZkQVQAAAACeJxjZGD4z4ANMGEVHbQSAMtDAQ+LnnysAAAAAElFTkSuQmCC";
const ANIMATED_WEBP: &str = "UklGRoQAAABXRUJQVlA4WAoAAAACAAAABwAABwAAQU5JTQYAAAAAAAAAAABBTk1GKAAAAAAAAAAAAAcAAAcAAAAAAAJWUDhMDwAAAC8HwAEABxD9j/4HIqL/AQBBTk1GKAAAAAAAAAAAAAcAAAcAAAAAAABWUDhMDwAAAC8HwAEABxDR//4HIqL/AQA=";
const LOSSY_WEBP: &str =
    "UklGRjwAAABXRUJQVlA4IDAAAADQAQCdASoIAAgAAUAmJaACdLoB+AADsAD+8ut//NgVzXPv9//S4P0uD9Lg/9KQAAA=";
/// 整张都是 (9, 9, 9)，又指定了这个颜色透明。
const COLOR_KEY: &str = "iVBORw0KGgoAAAANSUhEUgAAAAgAAAAICAIAAABLbSncAAAABnRSTlMACQAJAAkVu+bLAAAAFElEQVR4nGPk5ORkwAaYsIoOWgkAG+oAK1vdaFEAAAAASUVORK5CYII=";
/// 指定了透明色，但没用到。
const UNUSED_KEY: &str = "iVBORw0KGgoAAAANSUhEUgAAAAgAAAAIAQMAAAD+wSzIAAAABlBMVEXIAAAAyABb/3hQAAAAAnRSTlP/AOW3MEoAAAALSURBVHicY2BABQAAEAABOb2PZQAAAABJRU5ErkJggg==";

fn sample(base64: &str) -> Vec<u8> {
    STANDARD.decode(base64).unwrap()
}
fn save(image: impl Into<DynamicImage>, format: ImageFormat) -> Vec<u8> {
    let mut out = Cursor::new(Vec::new());
    image.into().write_to(&mut out, format).unwrap();
    out.into_inner()
}
pub(super) fn solid(width: u32, height: u32, color: Rgb<u8>) -> RgbImage {
    RgbImage::from_pixel(width, height, color)
}
fn animation() -> Vec<u8> {
    let mut out = Vec::new();
    let mut gif = GifEncoder::new(&mut out);
    for color in [[255, 0, 0, 255], [0, 0, 255, 255]] {
        let frame = RgbaImage::from_pixel(6, 6, Rgba(color));
        gif.encode_frame(image::Frame::new(frame)).unwrap();
    }
    drop(gif);
    out
}
/// 解开给模型看的那一份。
pub(super) fn open(uri: &str) -> RgbImage {
    let data = uri.strip_prefix("data:image/jpeg;base64,").unwrap();
    image::load_from_memory(&sample(data)).unwrap().into_rgb8()
}
pub(super) fn near(got: Rgb<u8>, want: Rgb<u8>) -> bool {
    got.0.iter().zip(want.0).all(|(a, b)| a.abs_diff(b) < 12)
}

#[test]
fn previews_are_small_opaque_jpegs() {
    let clear = RgbaImage::from_pixel(1200, 600, Rgba([255, 0, 0, 0]));
    let half = RgbaImage::from_pixel(8, 8, Rgba([0, 0, 0, 128]));
    let wide = solid(1000, 750, RED);
    let gray = Rgb([127; 3]);
    for (raw, size, color) in [
        (save(clear, ImageFormat::Png), (300, 150), WHITE),
        (save(half, ImageFormat::Png), (8, 8), gray),
        (save(wide.clone(), ImageFormat::Gif), (300, 225), RED),
        (images::jpeg(&wide, 1000, 90).unwrap(), (300, 225), RED),
        // 本来就小的不放大
        (save(solid(20, 10, RED), ImageFormat::WebP), (20, 10), RED),
        (sample(LOSSY_WEBP), (8, 8), Rgb([255, 0, 0])),
        // 动图看第一帧
        (animation(), (6, 6), Rgb([255, 0, 0])),
        (sample(APNG), (8, 8), Rgb([255, 0, 0])),
        (sample(ANIMATED_WEBP), (8, 8), Rgb([255, 0, 0])),
        // 细长的缩小以后，至少留一个像素
        (save(solid(2000, 2, RED), ImageFormat::Png), (300, 1), RED),
    ] {
        let image = open(&images::preview(&raw, 300).unwrap());
        assert_eq!(image.dimensions(), size);
        let middle = *image.get_pixel(size.0 / 2, size.1 / 2);
        assert!(near(middle, color), "{size:?} {middle:?} {color:?}");
    }
    let png = save(solid(8, 8, RED), ImageFormat::Png);
    for broken in [
        &b""[..],
        b"not an image",
        b"\x89PNG\r\n\x1a\nbroken",
        &png[..30],
    ] {
        assert!(images::preview(broken, 300).is_none());
    }
}

/// 白线条和黑线条的透明表情，铺了灰底都分得清。
#[test]
fn drawings_on_a_clear_background_stay_visible_on_grey() {
    for line in [0, 255] {
        let mut image = RgbaImage::from_pixel(16, 16, Rgba([line, line, line, 0]));
        for x in 0..16 {
            for y in 0..8 {
                image.put_pixel(x, y, Rgba([line, line, line, 255]));
            }
        }
        let raw = save(image, ImageFormat::Png);
        // 表情本来很小，放大了给它看。
        let shown = open(&images::emoji(&raw).unwrap());
        assert_eq!(shown.dimensions(), (384, 384));
        assert!(near(*shown.get_pixel(192, 72), Rgb([line; 3])));
        assert!(near(*shown.get_pixel(192, 288), Rgb([128; 3])));
    }
    let wide = save(RgbaImage::new(128, 32), ImageFormat::Png);
    let shown = open(&images::emoji(&wide).unwrap());
    assert_eq!(shown.dimensions(), (384, 96));
}

/// 手机竖着拍的照片，像素是横着存的，另外记着要转多少度。
#[test]
fn phone_photos_are_turned_upright() {
    // 左红右蓝，记号 6 是顺时针转 90 度，转完上红下蓝
    let mut photo = solid(160, 80, RED);
    for (x, _, pixel) in photo.enumerate_pixels_mut() {
        if x >= 80 {
            *pixel = Rgb([10, 10, 200]);
        }
    }
    let mut raw = Vec::new();
    let mut encoder = Encoder::new(&mut raw, 90);
    let exif = b"Exif\0\0MM\0*\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0";
    encoder.add_app_segment(1, exif.to_vec()).unwrap();
    encoder.encode(&photo, 160, 80, ColorType::Rgb).unwrap();
    let image = open(&images::preview(&raw, 100).unwrap());
    assert_eq!(image.dimensions(), (50, 100));
    assert!(near(*image.get_pixel(25, 20), RED));
    assert!(near(*image.get_pixel(25, 80), Rgb([10, 10, 200])));
    // 要发出去的还是原来那份，Discord 会照着记号转
    let picture = images::picture(&raw, 1_000_000, 100).unwrap();
    assert!(picture.data == raw && picture.mime == "image/jpeg");
}

#[test]
fn unusual_jpegs_and_deep_pngs() {
    // 印刷用的四色 JPEG
    let mut cmyk = Vec::new();
    Encoder::new(&mut cmyk, 95)
        .encode(&[0, 255, 255, 0].repeat(64), 8, 8, ColorType::Cmyk)
        .unwrap();
    let color = *open(&images::preview(&cmyk, 64).unwrap()).get_pixel(4, 4);
    let [r, g, b] = color.0;
    assert!(r > 180 && g < 90 && b < 90, "应是红色 {color:?}");

    // 几张 JPEG 存在一起的（立体照片、HDR 增益图）：看第一张，不是动图
    let jpeg = |color| images::jpeg(&solid(8, 8, color), 8, 90).unwrap();
    let raw = [jpeg(RED), jpeg(WHITE)].concat();
    let picture = images::picture(&raw, 1_000_000, 64).unwrap();
    assert!(near(*open(&picture.uri).get_pixel(4, 4), RED));
    assert!(picture.data == raw);

    // 16 位灰度，0x4000 应是深灰，不能变成全白
    let mut deep = Vec::new();
    PngEncoder::new(&mut deep)
        .write_image(
            &0x4000_u16.to_ne_bytes().repeat(64),
            8,
            8,
            ExtendedColorType::L16,
        )
        .unwrap();
    let picture = images::picture(&deep, 1_000_000, 64).unwrap();
    assert!(near(*open(&picture.uri).get_pixel(4, 4), Rgb([64; 3])));
    assert!(picture.data == deep && picture.mime == "image/png");
}

/// 要发出去的图：模型看到的和群友看到的要一样，也不能超过上传上限。
#[test]
fn pictures_to_send_match_their_preview() {
    // 一般原样发。带透明通道、其实全不透明的（截图常这样存）也是
    let opaque = RgbaImage::from_pixel(8, 8, Rgba([10, 20, 30, 255]));
    for raw in [
        save(solid(8, 8, RED), ImageFormat::Png),
        save(opaque, ImageFormat::Png),
        sample(UNUSED_KEY),
        sample(LOSSY_WEBP),
        save(solid(8, 8, RED), ImageFormat::Gif),
    ] {
        let picture = images::picture(&raw, 1_000_000, 64).unwrap();
        assert_eq!(Some(picture.mime), super::sniff_mime(&raw));
        assert!(picture.data == raw);
    }
    // 透明的地方铺白底：深色主题里，透明底上的白字之类是模型没看到的样子
    let clear = RgbaImage::from_pixel(8, 8, Rgba([0, 0, 0, 0]));
    for raw in [save(clear, ImageFormat::Png), sample(COLOR_KEY)] {
        let picture = images::picture(&raw, 1_000_000, 64).unwrap();
        assert_eq!(picture.mime, "image/jpeg");
        let sent = image::load_from_memory(&picture.data).unwrap().into_rgb8();
        assert_eq!(*sent.get_pixel(4, 4), WHITE);
        assert_eq!(*open(&picture.uri).get_pixel(4, 4), WHITE);
    }
    for moving in [animation(), sample(APNG), sample(ANIMATED_WEBP)] {
        assert!(images::picture(&moving, 1_000_000, 64).is_none());
    }
    assert!(images::picture(b"not an image", 1_000_000, 64).is_none());
}

#[test]
fn too_big_pictures_are_shrunk_or_dropped() {
    let size = |data: &[u8]| {
        let image = image::load_from_memory(data).unwrap();
        (image.width(), image.height())
    };
    // 满是杂点的图压不小
    let mut seed = 1_u32;
    let mut noise = RgbImage::new(1500, 100);
    for byte in noise.iter_mut() {
        seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
        *byte = (seed >> 16) as u8;
    }
    let raw = save(noise, ImageFormat::Png);
    let full = images::picture(&raw, raw.len() - 1, 64).unwrap();
    assert_eq!((full.mime, size(&full.data)), ("image/jpeg", (1500, 100)));
    let less = images::picture(&raw, full.data.len() - 1, 64).unwrap();
    assert_eq!(size(&less.data), (1280, 85));
    assert!(less.data.len() < full.data.len());
    assert!(images::picture(&raw, 1000, 64).is_none(), "怎么缩都放不下");

    // JPEG 最宽 65535 像素，更宽的缩小了还能存
    let strip = RgbaImage::from_pixel(66_000, 20, Rgba([0; 4]));
    let strip = save(strip, ImageFormat::Png);
    let picture = images::picture(&strip, 1_000_000, 64).unwrap();
    assert_eq!(size(&picture.data), (2048, 1));
}

/// 解码前就按尺寸挡掉，不用真的占那么多内存。
#[test]
fn huge_pictures_are_skipped_by_their_header() {
    use images::{DEEP_MAX_PIXELS, MAX_PIXELS, too_big};
    for (format, size, limit, big) in [
        (ImageFormat::Jpeg, (8000, 5000), MAX_PIXELS, false),
        (ImageFormat::Jpeg, (8000, 5001), MAX_PIXELS, true),
        // 别的格式多半带透明通道，更占内存，上限低一些
        (ImageFormat::Png, (4000, 4000), MAX_PIXELS, false),
        (ImageFormat::Png, (4000, 4001), MAX_PIXELS, true),
        (ImageFormat::WebP, (4000, 4001), MAX_PIXELS, true),
        // 要发出去的图不管什么格式都用低的
        (ImageFormat::Jpeg, (4000, 4001), DEEP_MAX_PIXELS, true),
        (ImageFormat::Png, (u32::MAX, u32::MAX), MAX_PIXELS, true),
    ] {
        assert_eq!(too_big(format, size, limit), big, "{format:?} {size:?}");
    }

    // 只改了图头的 JPEG，缺的部分留空，没挡住的话照样解得开
    let jpeg = |width: u16, height: u16| {
        let mut raw = images::jpeg(&solid(8, 8, RED), 8, 90).unwrap();
        let at = raw.windows(2).position(|w| w == [0xff, 0xc0]).unwrap();
        raw[at + 5..at + 7].copy_from_slice(&height.to_be_bytes());
        raw[at + 7..at + 9].copy_from_slice(&width.to_be_bytes());
        raw
    };
    assert!(images::preview(&jpeg(600, 400), 64).is_some());
    assert!(images::preview(&jpeg(8000, 5001), 64).is_none());
    assert!(images::picture(&jpeg(4001, 4000), 1_000_000, 64).is_none());
}
