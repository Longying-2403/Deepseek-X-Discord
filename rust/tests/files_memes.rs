use dsbot::files::{MemeLibrary, clean_name, name_key};
use std::{fs, io, thread};
use tempfile::tempdir;

const PNG: &[u8] = b"\x89PNG\r\n\x1a\nsample";
const GIF: &[u8] = b"GIF89asample";

#[test]
fn names_sanitize_paths_unicode_casefold_and_length() {
    assert_eq!(clean_name("a/b\\c:d*e?f\"g<h>i|j"), "a b c d e f g h i j");
    assert_eq!(clean_name("..隐藏.."), "隐藏");
    assert_eq!(clean_name(&"长".repeat(100)).chars().count(), 40);
    assert_eq!(clean_name("./../\n??"), "");
    assert_eq!(name_key(" Straße  "), name_key("STRASSE"));
}

#[test]
fn overrides_do_not_change_shared_files_or_other_guilds() -> io::Result<()> {
    let tmp = tempdir()?;
    let shared = tmp.path().join("通用");
    let lib = MemeLibrary::new(&shared, tmp.path().join("服务器"), 1024);
    assert!(lib.names(1).is_empty());
    assert_eq!(lib.counts(1), (0, 0));
    fs::create_dir(&shared)?;
    fs::write(shared.join("Doge.png"), PNG)?;
    fs::write(shared.join("熊猫头-无语.png"), PNG)?;
    fs::write(shared.join(".隐藏.gif"), GIF)?;
    fs::write(shared.join("未复制完.png"), [])?;
    fs::write(shared.join("坏类型.exe"), PNG)?;
    fs::write(shared.join("超限.png"), vec![0; 1025])?;
    assert_eq!(lib.names(1), ["Doge", "熊猫头-无语"]);
    let own = lib.add(1, " ..d O g E. ", GIF)?;
    assert!(!own.shared);
    assert_eq!(lib.counts(1), (1, 2));
    assert_eq!(lib.names(1), ["d O g E", "熊猫头-无语"]);
    assert_eq!(
        lib.load(&lib.find(1, "doge").unwrap()),
        Some((GIF.to_vec(), "meme.gif".into()))
    );
    assert_eq!(
        lib.load(&lib.find(2, "doge").unwrap()),
        Some((PNG.to_vec(), "meme.png".into()))
    );
    assert_eq!(lib.remove(1, "DOGE")?, "removed");
    assert!(lib.load(&own).is_none());
    assert!(lib.find(1, "doge").unwrap().shared);
    assert_eq!(lib.remove(1, "doge")?, "shared");
    assert_eq!(fs::read(shared.join("Doge.png"))?, PNG);
    assert_eq!(lib.remove(1, "其他")?, "missing");
    Ok(())
}

#[test]
fn concurrent_same_name_uploads_and_late_size_check() -> io::Result<()> {
    let tmp = tempdir()?;
    let lib = MemeLibrary::new(tmp.path().join("s"), tmp.path().join("own"), 128);
    assert!(lib.add(1, "../", PNG).is_err());
    assert!(lib.add(1, "损坏", b"not an image").is_err());
    assert!(lib.add(1, "超限", &[PNG, &[0; 129]].concat()).is_err());
    let a = lib.clone();
    let b = lib.clone();
    let first = thread::spawn(move || a.add(1, "hello", PNG));
    let second = thread::spawn(move || b.add(1, "H E L L O", GIF));
    let results = [first.join().unwrap(), second.join().unwrap()];
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
    let meme = lib.find(1, "hello").unwrap();
    assert_eq!(
        meme.path().parent().unwrap(),
        tmp.path().join("own").join("1")
    );
    fs::write(meme.path(), [0; 129])?;
    assert!(lib.load(&meme).is_none());
    fs::write(meme.path(), b"not an image")?;
    assert!(lib.load(&meme).is_none());
    Ok(())
}

#[test]
fn cap_is_per_server() -> io::Result<()> {
    let tmp = tempdir()?;
    let root = tmp.path().join("own");
    let lib = MemeLibrary::new(tmp.path().join("s"), &root, 128);
    fs::create_dir_all(root.join("1"))?;
    for i in 0..300 {
        fs::write(root.join("1").join(format!("{i}.gif")), GIF)?;
    }
    assert!(lib.add(1, "新图", PNG).is_err());
    assert!(lib.add(2, "新图", PNG).is_ok());
    Ok(())
}

#[cfg(unix)]
#[test]
fn nas_permissions_symlinks_and_non_utf8_names() -> io::Result<()> {
    use std::os::unix::{
        ffi::OsStrExt,
        fs::{PermissionsExt, symlink},
    };
    let tmp = tempdir()?;
    let shared = tmp.path().join("s");
    let own = tmp.path().join("own");
    let lib = MemeLibrary::new(&shared, &own, 128);
    let meme = lib.add(1, "hello", PNG)?;
    assert_eq!(meme.path().metadata()?.permissions().mode() & 0o777, 0o644);
    assert_eq!(
        meme.path()
            .parent()
            .unwrap()
            .metadata()?
            .permissions()
            .mode()
            & 0o777,
        0o755
    );
    fs::create_dir_all(&shared)?;
    fs::write(shared.join(std::ffi::OsStr::from_bytes(b"\xFF.png")), PNG)?;
    symlink(meme.path(), shared.join("linked.png"))?;
    symlink(own.join("1"), own.join("2"))?;
    assert!(lib.names(2).is_empty());
    assert!(lib.add(2, "fresh", PNG).is_err());
    assert_eq!(lib.remove(2, "hello")?, "missing");
    assert!(meme.path().exists());
    Ok(())
}
