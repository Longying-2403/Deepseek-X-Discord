//! 真的开子进程读附件。文本、图片和扫描件用不着 Python，读 PDF 和 Office 文档的几个用例要设置 DSBOT_PYTHON，
//! 指向装有运行依赖的解释器，不设就跳过。
use base64::{Engine, engine::general_purpose::STANDARD};
use dsbot::{
    files::{
        MAX_RAW_BYTES, Parser, SNIFF_MAX_BYTES, classify, max_bytes_for, precheck, sniff_mime,
    },
    models::{FileAttachment, ImageAttachment},
};
use image::{Frame, Rgba, RgbaImage, codecs::gif::GifEncoder, codecs::png::PngEncoder};
use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::{Duration, Instant},
};

const PROGRAM: &str = env!("CARGO_BIN_EXE_dsbot");
/// 一页的 PDF，没有文字，只有一张铺满的图，左边红、右边蓝。
const SCAN: &str = "%PDF-1.4
1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj
2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj
3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 200 100]/Resources<</XObject<</I 5 0 R>>>>/Contents 4 0 R>>endobj
4 0 obj<</Length 29>>stream
q 200 0 0 100 0 0 cm /I Do Q
endstream endobj
5 0 obj<</Type/XObject/Subtype/Image/Width 2/Height 1/ColorSpace/DeviceRGB/BitsPerComponent 8/Filter/ASCIIHexDecode/Length 13>>stream
C80A0A0A0AC8>
endstream endobj
trailer<</Size 6/Root 1 0 R>>
startxref
0
%%EOF
";

fn project() -> PathBuf {
    std::env::var_os("DSBOT_TEST_PROJECT")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join(".."))
}
fn python() -> Option<PathBuf> {
    std::env::var_os("DSBOT_PYTHON").map(PathBuf::from)
}
fn parser() -> Parser {
    let python = python().unwrap_or("python".into());
    Parser::new(PROGRAM, python, project(), Duration::from_secs(30))
}
fn fixture(code: &str) -> Vec<u8> {
    let result = Command::new(python().unwrap())
        .args(["-I", "-B", "-X", "utf8", "-c", code])
        .current_dir(project())
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(!result.stdout.is_empty());
    result.stdout
}

#[test]
fn file_type_precedence_and_sniff_limits() {
    for (name, mime, want) in [
        ("d/README", None, "text"),
        (".env", None, "text"),
        ("from.BIN", Some("text/plain"), "unsupported"),
        ("data.PDF", Some("text/plain"), "pdf"),
        ("data.zip", Some("application/pdf"), "pdf"),
        ("what", Some("Application/JSON; charset=utf-8"), "text"),
        ("b.xlsm", None, "xlsx"),
        ("p.PPSX", None, "pptx"),
        ("file.dotx", None, "docx"),
        ("d.otf", None, "unsupported"),
        ("x", Some("audio/wav"), "unsupported"),
        ("d.unknown", None, "sniff"),
        // TypeScript，不是视频
        ("main.ts", None, "text"),
        ("Dockerfile", None, "text"),
        ("notes", Some("text/plain; charset=utf-8"), "text"),
        ("old.doc", None, "unsupported"),
        ("photo.heic", None, "unsupported"),
        ("x", Some("video/quicktime"), "unsupported"),
    ] {
        assert_eq!(classify(name, mime).0, want, "{name}");
    }
    assert!(
        classify("old.doc", None).1.contains(".docx"),
        "告诉对方怎么办"
    );
    assert_eq!(max_bytes_for("sniff", 30_000_000), SNIFF_MAX_BYTES);
    assert_eq!(max_bytes_for("sniff", 90), 90);
    assert_eq!(max_bytes_for("pdf", 30_000_000), 30_000_000);
    let a = FileAttachment {
        filename: "blob".into(),
        size: SNIFF_MAX_BYTES as u64 + 1,
        ..Default::default()
    };
    assert!(
        precheck(&a, 20_000_000)
            .unwrap()
            .error
            .contains("最多读 2.0 MB")
    );
    assert_eq!(sniff_mime(b"RIFF1234WEBP"), Some("image/webp"));
    assert_eq!(sniff_mime(b"RIFF"), None);
}

#[tokio::test(flavor = "current_thread")]
async fn failed_download_and_oversized_attachments_are_not_parsed() {
    let p = Parser::default();
    let mut file = FileAttachment {
        filename: "file.exe".into(),
        fetch: Some(Arc::new(|| panic!("不应下载"))),
        ..Default::default()
    };
    assert!(p.attachment(&file, 20, 400).await.error.contains("程序"));
    file.filename = "file.txt".into();
    file.size = 21;
    assert!(p.attachment(&file, 20, 400).await.error.contains("太大"));
    let image = ImageAttachment {
        file: file.clone(),
        ..Default::default()
    };
    assert!(p.image(&image, 20, 64).await.is_none());
    file.size = 0;
    file.fetch = Some(Arc::new(|| Box::pin(async { Ok(vec![0; 21]) })));
    assert!(p.attachment(&file, 20, 400).await.error.contains("太大"));
    file.fetch = Some(Arc::new(|| Box::pin(async { Err("temporary".into()) })));
    let err = p.attachment(&file, 20, 400).await;
    assert!(err.transient && err.error.contains("下载失败"));
    file.fetch = None;
    assert_eq!(p.attachment(&file, 20, 400).await.error, "拿不到这个文件");
}

/// 子进程起不来时不在主程序里读，也说得出该检查什么。
#[test]
fn no_fallback_to_parent_even_for_text() {
    let missing = project().join("no-such-program");
    let limit = Duration::from_secs(20);
    let parser = Parser::new(&missing, &missing, project(), limit);
    for name in ["text.py", "file.docx"] {
        let got = parser.read_file(b"must not parse", name, None, 1000);
        assert!(got.transient && got.text.is_empty(), "{name}");
    }
    assert!(parser.to_data_uri(b"not an image", 256).is_none());
    assert!(
        !parser
            .read_file(b"ignored", "movie.mp4", None, 100)
            .transient
    );
    assert!(parser.probe().unwrap_err().contains("dsbot 程序的权限"));
    let parser = Parser::new(PROGRAM, &missing, project(), limit);
    assert!(parser.probe().unwrap_err().contains("DSBOT_PYTHON"));
}

#[test]
fn root_is_dropped_and_workers_can_read() {
    let must_drop = std::env::var_os("DSBOT_TEST_ROOT").is_some();
    let p = parser();
    let text = p.read_file("子进程里读的".as_bytes(), "text.txt", None, 4096);
    assert_eq!(text.text, "子进程里读的");
    if python().is_none() {
        assert!(!must_drop);
        return;
    }
    let probes = p.probe().expect("两种子进程都要读得到代码和依赖");
    assert_eq!(probes[1]["isolated"], true);
    for probe in probes {
        if cfg!(not(target_os = "linux")) {
            continue;
        }
        assert_eq!(probe["clean_env"], true);
        assert_ne!(probe["uid"], 0);
        assert!(probe["memory_bytes"].as_u64().unwrap() <= 1024 * 1024 * 1024);
        assert!(probe["cpu_seconds"].as_u64().unwrap() <= 60);
        assert_eq!(probe["core_bytes"], 0);
        if must_drop {
            assert_eq!(probe["uid"], 65534);
            assert_eq!(probe["gid"], 65534);
            assert_eq!(probe["groups"], serde_json::json!([]));
        }
    }
    let scan = p.read_file(SCAN.as_bytes(), "scan.pdf", None, 4096);
    assert_eq!(scan.images.len(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn large_text_and_odd_names_go_through_the_pipe() {
    let p = parser();
    let f = FileAttachment {
        filename: "带有 空格和引号\"的文件.txt".into(),
        fetch: Some(Arc::new(|| {
            Box::pin(async { Ok("输入🐟".repeat(120_000).into_bytes()) })
        })),
        ..Default::default()
    };
    let got = p.attachment(&f, 2_000_000, 62_000).await;
    assert_eq!(got.text.chars().count(), 62_000);
    assert!(got.truncated && got.text.starts_with("输入🐟"));
    let data = p.read_file(b"dsbot-child-ready\nnot protocol", "--file.txt", None, 300);
    assert_eq!(data.text, "dsbot-child-ready\nnot protocol");
    let book = br#"{"cells":[{"cell_type":"code","source":"x = 1","outputs":["no"]}]}"#;
    let cells = p.read_file(book, "笔记.IPYNB", None, 300);
    assert_eq!(cells.text, "[code]\nx = 1");
}

#[test]
fn timeout_covers_a_blocked_pipe_and_reaps_the_child() {
    let python = python().unwrap_or("python".into());
    let timed = Parser::new(PROGRAM, python, project(), Duration::from_millis(1));
    for name in ["big.txt", "big.pdf"] {
        let start = Instant::now();
        let got = timed.read_file(&vec![b'a'; 4 * 1024 * 1024], name, None, 999);
        // 没装 Python 时，读 PDF 的进程根本起不来
        assert!(got.error.contains("读了太久") || got.transient, "{name}");
        assert!(start.elapsed() < Duration::from_secs(10));
    }
}

#[test]
fn word_pdf_scans_and_malformed_files() {
    if python().is_none() {
        return;
    }
    let p = parser();
    let word = fixture(
        r#"import sys,io,zipfile
s=io.BytesIO()
with zipfile.ZipFile(s,'w') as z:
    z.writestr('word/document.xml','<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>子进程正文</w:t></w:r></w:p></w:body></w:document>')
sys.stdout.buffer.write(s.getvalue())"#,
    );
    let got = p.read_file(&word, "test.docx", None, 300);
    assert_eq!(got.kind, "Word 文档");
    assert_eq!(got.text, "子进程正文");

    // 扫描件没有文字：附上页面的图
    let scan = p.read_file(SCAN.as_bytes(), "scan.pdf", None, 300);
    assert_eq!((scan.kind.as_str(), scan.text.as_str()), ("PDF", ""));
    assert_eq!(
        scan.detail,
        "共 1 页，文字很少（可能是扫描件），附上前 1 页的图"
    );
    let page = scan.images[0].strip_prefix("data:image/jpeg;base64,");
    let page = image::load_from_memory(&STANDARD.decode(page.unwrap()).unwrap()).unwrap();
    let page = page.into_rgb8();
    let [left, right] = [200, 600].map(|x| page.get_pixel(x, 200).0);
    assert!(left[0] > 150 && left[2] < 60 && right[0] < 60 && right[2] > 150);

    let pdf = fixture(
        r#"import io,sys
from pypdf import PdfWriter
w=PdfWriter()
w.add_blank_page(100,100)
s=io.BytesIO()
w.write(s)
sys.stdout.buffer.write(s.getvalue())"#,
    );
    let blank = p.read_file(&pdf, "blank.pdf", None, 300);
    assert_eq!(blank.error, "PDF（共 1 页）里没有能读的文字");
    assert!(!blank.transient);
    for name in ["broken.docx", "broken.xlsx", "broken.pptx", "broken.pdf"] {
        let result = p.read_file(b"not a document", name, None, 1000);
        assert!(!result.error.is_empty() && !result.transient);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn transparency_animation_and_web_pictures() {
    let p = parser();
    let clear = RgbaImage::from_pixel(20, 10, Rgba([5, 7, 11, 0]));
    let mut png = Vec::new();
    clear.write_with_encoder(PngEncoder::new(&mut png)).unwrap();
    let mut animation = Vec::new();
    let mut gif = GifEncoder::new(&mut animation);
    for color in [[255, 0, 0, 255], [0, 0, 255, 255]] {
        let frame = RgbaImage::from_pixel(6, 6, Rgba(color));
        gif.encode_frame(Frame::new(frame)).unwrap();
    }
    drop(gif);

    let picture = p
        .picture_bytes(png.clone(), MAX_RAW_BYTES, 8)
        .await
        .unwrap();
    assert_eq!(picture.mime, "image/jpeg");
    assert_eq!(sniff_mime(&picture.data), Some("image/jpeg"));
    assert_eq!(p.to_data_uri(&png, 8), Some(picture.uri));
    assert!(p.picture(&png, png.len() - 1, 8).is_none());
    assert!(p.picture(&animation, MAX_RAW_BYTES, 8).is_none());
    let gif = ImageAttachment {
        file: FileAttachment {
            fetch: Some(Arc::new(move || {
                let data = animation.clone();
                Box::pin(async move { Ok(data) })
            })),
            ..Default::default()
        },
        ..Default::default()
    };
    assert!(p.image(&gif, MAX_RAW_BYTES, 8).await.is_some());
    assert!(
        p.picture(b"\x89PNG\r\n\x1a\nbroken", MAX_RAW_BYTES, 8)
            .is_none()
    );
    assert!(p.to_data_uri(&vec![1; MAX_RAW_BYTES + 1], 4).is_none());
}
