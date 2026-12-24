//! 只看附件元数据，提前跳过不支持或超过大小上限的文件。
use crate::models::{FileAttachment, FileText};

pub const SNIFF_MAX_BYTES: usize = 2 * 1024 * 1024;
const TEXT_EXTS: &str = "
    .txt .text .md .markdown .rst .log .csv .tsv .json .jsonl .ndjson .geojson .yaml .yml .toml .ini .cfg .conf
    .properties .env .xml .svg .html .htm .xhtml .css .scss .sass .less .js .mjs .cjs .ts .tsx .jsx .vue .svelte
    .py .pyw .pyi .ipynb .java .kt .kts .scala .groovy .gradle .go .rs .c .h .cpp .cc .cxx .hpp .hh .hxx .cs .fs
    .fsx .swift .m .mm .rb .php .pl .pm .lua .r .sql .sh .bash .zsh .fish .ps1 .psm1 .bat .cmd .dart .ex .exs
    .erl .hrl .hs .clj .cljs .edn .lisp .el .scm .vim .proto .graphql .gql .sol .asm .s .v .sv .vhd .vhdl .nim
    .zig .jl .ml .mli .tf .hcl .nix .cmake .mk .dockerfile .diff .patch .srt .ass .ssa .vtt .lrc .tex .bib .sty
    .cls .lock .gitignore .gitattributes .editorconfig .htaccess .reg .nfo
";
const TEXT_NAMES: &[&str] = &[
    "dockerfile",
    "makefile",
    "readme",
    "license",
    "changelog",
    "procfile",
    "gemfile",
    "rakefile",
    "jenkinsfile",
];
const TEXT_TYPES: &[&str] = &[
    "application/json",
    "application/ld+json",
    "application/x-ndjson",
    "application/xml",
    "application/javascript",
    "application/x-javascript",
    "application/x-sh",
    "application/x-python",
    "application/x-python-code",
    "application/sql",
    "application/x-yaml",
    "application/yaml",
    "application/toml",
    "application/x-httpd-php",
    "application/csv",
];
const UNSUPPORTED: &[(&str, &str)] = &[
    (
        "老版 Word 格式（.doc），另存为 .docx 或 PDF 再发",
        ".doc .dot .wps",
    ),
    (
        "老版 Excel 格式（.xls），另存为 .xlsx 或 CSV 再发",
        ".xls .xlt .et",
    ),
    (
        "老版 PPT 格式（.ppt），另存为 .pptx 或 PDF 再发",
        ".ppt .pot .dps",
    ),
    ("RTF 格式读不好，另存为 .docx 或 PDF 再发", ".rtf"),
    (
        "压缩包，不会解压",
        ".zip .rar .7z .tar .gz .tgz .bz2 .xz .zst .lz .cab",
    ),
    (
        "音频，听不了",
        ".mp3 .wav .flac .m4a .aac .ogg .oga .opus .wma .amr .mid .midi",
    ),
    (
        "视频，看不了",
        ".mp4 .mov .mkv .avi .webm .flv .wmv .m4v .3gp .m2ts",
    ),
    (
        "程序或安装包",
        ".exe .msi .apk .ipa .dmg .pkg .deb .rpm .iso .img .bin .dll .so .dylib .jar .class .pyc .o",
    ),
    (
        "这种图片格式看不了，发 PNG 或 JPG 就行",
        ".heic .heif .avif .bmp .tif .tiff .psd .ai .raw .cr2 .nef .arw .dng .eps .xcf",
    ),
    (
        "这种格式读不了",
        ".pages .numbers .key .odt .ods .odp .epub .mobi .azw3 .xps .djvu .sqlite .db .ttf .otf .woff .woff2",
    ),
];

pub fn classify(filename: &str, content_type: Option<&str>) -> (&'static str, &'static str) {
    let base = filename
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_lowercase();
    // Python 的 splitext 不把开头的一串点视为扩展名分隔符。
    let ext = match base.rfind('.') {
        Some(i) if !base[..i].trim_matches('.').is_empty() => &base[i..],
        Some(_) => &base,
        None => "",
    };
    let ctype = content_type
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    let ctype = ctype.as_str();
    if ext == ".pdf" || ctype == "application/pdf" {
        return ("pdf", "");
    }
    if matches!(ext, ".docx" | ".docm" | ".dotx")
        || ctype == "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
    {
        return ("docx", "");
    }
    if matches!(ext, ".xlsx" | ".xlsm" | ".xltx")
        || ctype == "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
    {
        return ("xlsx", "");
    }
    if matches!(ext, ".pptx" | ".pptm" | ".ppsx" | ".potx")
        || ctype == "application/vnd.openxmlformats-officedocument.presentationml.presentation"
    {
        return ("pptx", "");
    }
    for &(why, exts) in UNSUPPORTED {
        if exts.split_ascii_whitespace().any(|v| v == ext) {
            return ("unsupported", why);
        }
    }
    if TEXT_EXTS.split_ascii_whitespace().any(|v| v == ext)
        || TEXT_NAMES.contains(&base.as_str())
        || ctype.starts_with("text/")
        || TEXT_TYPES.contains(&ctype)
    {
        return ("text", "");
    }
    match ctype.split_once('/').map(|pair| pair.0) {
        Some("audio") => ("unsupported", "音频，听不了"),
        Some("video") => ("unsupported", "视频，看不了"),
        Some("image") => ("unsupported", "这种图片格式看不了，发 PNG 或 JPG 就行"),
        _ => ("sniff", ""),
    }
}

pub fn max_bytes_for(kind: &str, limit: usize) -> usize {
    if kind == "sniff" {
        limit.min(SNIFF_MAX_BYTES)
    } else {
        limit
    }
}

fn size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / 1048576.)
    } else {
        format!("{} KB", (bytes / 1024).max(1))
    }
}

pub(super) fn error(reason: &str, transient: bool) -> FileText {
    FileText {
        error: reason.into(),
        transient,
        ..Default::default()
    }
}
pub(super) fn too_large(bytes: u64, limit: usize) -> Option<FileText> {
    (bytes > limit as u64).then(|| {
        error(
            &format!("文件太大（{}），最多读 {}", size(bytes), size(limit as u64)),
            false,
        )
    })
}

pub fn precheck(file: &FileAttachment, max_bytes: usize) -> Option<FileText> {
    let (kind, reason) = classify(&file.filename, file.content_type.as_deref());
    if kind == "unsupported" {
        Some(error(reason, false))
    } else {
        too_large(file.size, max_bytes_for(kind, max_bytes))
    }
}

pub fn sniff_mime(raw: &[u8]) -> Option<&'static str> {
    if raw.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if raw.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if raw.starts_with(b"GIF87a") || raw.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if raw.starts_with(b"RIFF") && raw.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else {
        None
    }
}
