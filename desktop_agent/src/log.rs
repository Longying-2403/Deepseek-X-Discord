//! 日志写进 agent.log，有窗口时也显示出来。
use std::{
    fs::{File, OpenOptions},
    io::Write,
    path::Path,
    sync::{
        LazyLock, Mutex,
        mpsc::{Sender, channel},
    },
    thread,
    time::Duration,
};

static FILE: Mutex<Option<File>> = Mutex::new(None);

/// 显示交给另一个线程：在窗口里选中文字时，Windows 会让正在显示的程序停下来等。
static SCREEN: LazyLock<Sender<String>> = LazyLock::new(|| {
    let (lines, inbox) = channel::<String>();
    thread::spawn(move || {
        for line in inbox {
            let _ = std::io::stdout().write_all(line.as_bytes());
        }
    });
    lines
});

/// 日志同一时间只让一个小程序写。两个一起开着，会轮流把对方挤下线。
pub fn open(path: &Path) -> Result<(), String> {
    let mut options = OpenOptions::new();
    options.append(true).create(true);
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::share_mode(&mut options, 1); // 别人只能读
    for _ in 0..7 {
        match options.open(path) {
            Ok(file) => {
                *FILE.lock().unwrap() = Some(file);
                return Ok(());
            }
            // 32：别的程序占着。可能只是杀毒、备份看一眼，等几秒再说
            Err(e) if cfg!(windows) && e.raw_os_error() == Some(32) => {
                thread::sleep(Duration::from_millis(500));
            }
            Err(e) => {
                write(&format!("写不了日志 {}：{e}", path.display()));
                return Ok(());
            }
        }
    }
    Err("已经有一个小程序在运行了，可能在后台。要停掉它，在任务管理器里结束 dsbot-desktop（旧的 Python 版是 pythonw）".into())
}

/// 不再占着文件，别的小程序可以写了。
pub fn close() {
    FILE.lock().unwrap().take();
}

pub fn write(text: &str) {
    let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
    let line = format!("{now} {text}\n");
    if let Some(file) = FILE.lock().unwrap().as_mut() {
        let _ = file.write_all(line.as_bytes());
    }
    if !cfg!(test) {
        let _ = SCREEN.send(line);
    }
}

#[cfg(all(test, windows))]
mod tests {
    #[test]
    fn only_one_helper_writes_the_log() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("agent.log");
        super::open(&path).unwrap();
        assert!(super::open(&path).unwrap_err().contains("已经有一个"));
        super::close();
        super::open(&path).unwrap();
        super::close();
    }
}
