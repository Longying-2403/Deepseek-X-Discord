//! 直接叫 Windows 做的几件事。
use std::{
    env,
    ffi::OsStr,
    io,
    os::windows::{ffi::OsStrExt, process::CommandExt},
    path::Path,
    process::{Command, Stdio},
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Globalization::{CP_OEMCP, MultiByteToWideChar},
    System::{
        Com::{COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize},
        Console::AllocConsole,
    },
    UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
};

const DETACHED_PROCESS: u32 = 0x0000_0008;
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 开一个显示日志的窗口。开不了也照样运行，日志文件里有。
pub fn open_console() {
    // SAFETY: 没有参数，随时可以调用。
    unsafe { AllocConsole() };
}

pub fn open(what: &str, folder: Option<&Path>) -> io::Result<()> {
    let wide = |text: &OsStr| -> Vec<u16> { text.encode_wide().chain([0]).collect() };
    let what = wide(what.as_ref());
    let folder = folder.map(|folder| wide(folder.as_ref()));
    let folder = folder.as_ref().map_or(null(), Vec::as_ptr);
    // SAFETY: what 和 folder 以 0 结尾，调用的时候一直在。其余的参数都可以是空的。
    // 有的程序要靠 COM 打开，所以先初始化，办完再还回去。
    let (result, error) = unsafe {
        let com = CoInitializeEx(
            null(),
            (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
        );
        let result = ShellExecuteW(
            null_mut(),
            null(),
            what.as_ptr(),
            null(),
            folder,
            SW_SHOWNORMAL,
        );
        let error = io::Error::last_os_error();
        if com >= 0 {
            CoUninitialize();
        }
        (result as usize, error)
    };
    // 大于 32 才是打开了
    if result > 32 { Ok(()) } else { Err(error) }
}

/// 和小程序脱开：关掉小程序，它开的程序还在。
pub fn on_its_own(command: &mut Command) {
    command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
}

/// 不加 /F，没保存的东西程序会先问。
pub fn close(process: &str) -> io::Result<(Option<i32>, String)> {
    let system = env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    let done = Command::new(Path::new(&system).join(r"System32\taskkill.exe"))
        .args(["/IM", process])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .output()?;
    let said = match done.stderr.as_slice() {
        [] => &done.stdout,
        said => said,
    };
    Ok((done.status.code(), decoded(said)))
}

/// 命令行程序说的话用的是系统的老编码，比如 GBK。
fn decoded(text: &[u8]) -> String {
    let length = text.len().min(4096) as i32;
    let mut wide = [0; 4096];
    // SAFETY: 两边的长度都照实写，写不下时返回 0。
    let written = unsafe {
        let (from, to) = (text.as_ptr(), wide.as_mut_ptr());
        MultiByteToWideChar(CP_OEMCP, 0, from, length, to, wide.len() as i32)
    };
    String::from_utf16_lossy(&wide[..written as usize])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actions::{Computer, Pc};
    use std::{thread::sleep, time::Duration};

    const WINDOW: &str = "dsbot-test-window.exe";

    /// 真的打开一个测试用的小窗口（examples 里的），再请它关掉。
    #[test]
    fn a_real_window_is_opened_and_closed() {
        let program = env::current_exe().unwrap();
        let program = program
            .ancestors()
            .map(|folder| folder.join("examples").join(WINDOW))
            .find(|path| path.is_file())
            .expect("先编译 examples");
        let program = program.to_str().unwrap();
        let answer = || Pc.close(WINDOW).unwrap().0;
        assert_eq!(answer(), Some(128), "本来就没开");
        for args in [vec![], vec!["a b".to_owned()]] {
            match args.as_slice() {
                [] => Pc.open(program).unwrap(),
                args => Pc.start(program, args).unwrap(),
            }
            // 窗口出来以前关不掉
            let closed = (0..100).any(|_| {
                sleep(Duration::from_millis(100));
                answer() == Some(0)
            });
            assert!(closed);
            let gone = (0..100).any(|_| {
                sleep(Duration::from_millis(100));
                answer() == Some(128)
            });
            assert!(gone);
        }
    }

    #[test]
    fn a_missing_program_is_reported_in_words() {
        let error = open(r"C:\没有这个文件夹\没有.exe", None).unwrap_err();
        assert!(matches!(error.raw_os_error(), Some(2 | 3)), "{error}");
        let (code, why) = close("没有这个程序.exe").unwrap();
        assert!(code == Some(128) && why.contains(".exe"), "{why}");
        assert_eq!(decoded(b""), "");
        assert_eq!(decoded(b"ERROR: no\r\n"), "ERROR: no\r\n");
    }
}
