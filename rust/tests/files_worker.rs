//! 基础用例无需 Python。设置 DSBOT_TEST_PYTHON 为装有运行依赖的解释器绝对路径后运行真实进程测试。
use dsbot::{
    files::{
        MAX_RAW_BYTES, Parser, SNIFF_MAX_BYTES, classify, max_bytes_for, precheck, sniff_mime,
    },
    models::{FileAttachment, ImageAttachment},
};
use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::{Duration, Instant},
};

fn project() -> PathBuf {
    std::env::var_os("DSBOT_TEST_PROJECT")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join(".."))
}
fn python() -> Option<PathBuf> {
    std::env::var_os("DSBOT_TEST_PYTHON").map(PathBuf::from)
}
fn parser() -> Option<Parser> {
    Some(Parser::new(python()?, project(), Duration::from_secs(30)))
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
    ] {
        assert_eq!(classify(name, mime).0, want);
    }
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

#[test]
fn extension_and_mime_tables_match_python_precheck() {
    if python().is_none() {
        return;
    }
    let cases = fixture(
        r#"import json,sys,os
sys.path.insert(0,os.getcwd())
from dsbot import files
names = {"sample" + ext for ext in files.TEXT_EXTS.union(files.UNSUPPORTED_EXTS)}
names.update(files.TEXT_NAMES)
types = files.TEXT_TYPES | files.DOCX_TYPES | files.XLSX_TYPES | files.PPTX_TYPES
cases = [(name.upper(), None) for name in sorted(names)]
cases.extend(("unknown", mime + ";charset=utf-8") for mime in sorted(types))
print(json.dumps([[name, mime, *files.classify(name, mime)] for name, mime in cases]))"#,
    );
    for (name, mime, kind, why) in
        serde_json::from_slice::<Vec<(String, Option<String>, String, String)>>(&cases).unwrap()
    {
        assert_eq!(
            classify(&name, mime.as_deref()),
            (kind.as_str(), why.as_str()),
            "{name} {mime:?}"
        );
    }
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

#[test]
fn no_fallback_to_parent_even_for_text() {
    let parser = Parser::new(
        project().join("no-such-interpreter"),
        project(),
        Duration::from_secs(5),
    );
    let text = parser.read_file(b"must not parse", "text.py", None, 1000);
    assert!(text.transient && text.text.is_empty());
    assert!(parser.to_data_uri(b"not an image", 256).is_none());
    assert!(
        !parser
            .read_file(b"ignored", "movie.mp4", None, 100)
            .transient
    );
}

#[test]
fn root_is_dropped_and_worker_can_import_parsers() {
    let must_drop = std::env::var_os("DSBOT_TEST_ROOT").is_some();
    let Some(p) = parser() else {
        assert!(!must_drop);
        return;
    };
    let probe = p.probe().expect("解析进程需要读取项目及运行依赖");
    assert_eq!(probe["isolated"], true);
    assert_eq!(probe["clean_env"], true);
    if cfg!(target_os = "linux") {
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
    let text = p.read_file("子进程里读的".as_bytes(), "text.txt", None, 4096);
    assert_eq!(text.text, "子进程里读的");
}

#[tokio::test(flavor = "current_thread")]
async fn real_worker_text_large_pipe_and_async_attachment() {
    let Some(p) = parser() else {
        return;
    };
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
}

#[test]
fn real_worker_timeout_covers_blocked_pipe_and_reaps_child() {
    let Some(python) = python() else {
        return;
    };
    let timed = Parser::new(python, project(), Duration::from_millis(1));
    let start = Instant::now();
    let got = timed.read_file(&vec![b'a'; 4 * 1024 * 1024], "big.txt", None, 999);
    assert!(got.error.contains("读了太久") && !got.transient);
    assert!(start.elapsed() < Duration::from_secs(10));
}

#[test]
fn real_worker_word_pdf_and_malformed_files() {
    let Some(p) = parser() else {
        return;
    };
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
    assert!(blank.error.contains("1 页") && !blank.transient);
    for name in ["broken.docx", "broken.xlsx", "broken.pptx", "broken.pdf"] {
        let result = p.read_file(b"not a document", name, None, 1000);
        assert!(!result.error.is_empty() && !result.transient);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn real_worker_transparency_animation_and_web_picture() {
    let Some(p) = parser() else {
        return;
    };
    let png = fixture(
        r#"from PIL import Image
import sys
Image.new("RGBA",(20,10),(5,7,11,0)).save(sys.stdout.buffer,"PNG")"#,
    );
    let animation = fixture(
        r#"from PIL import Image
import sys
frames=[Image.new("RGB",(6,6),c) for c in ["red","blue"]]
frames[0].save(sys.stdout.buffer,"GIF",save_all=True,append_images=frames[1:])"#,
    );
    let picture = p
        .picture_bytes(png.clone(), MAX_RAW_BYTES, 8)
        .await
        .unwrap();
    assert_eq!(picture.mime, "image/jpeg");
    let expected = fixture(
        r#"from PIL import Image
import sys,io,base64
out=io.BytesIO()
Image.new("RGB",(8,4),"white").save(out,"JPEG",quality=80,optimize=True)
sys.stdout.buffer.write(b"data:image/jpeg;base64,"+base64.b64encode(out.getvalue()))"#,
    );
    assert_eq!(picture.uri.as_bytes(), expected);
    let (bytes, mime) = p.upload_ready(&png, MAX_RAW_BYTES).unwrap();
    assert_eq!(picture.data, bytes);
    assert_eq!(mime, picture.mime);
    assert!(p.upload_ready(&png, 50).is_none());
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
