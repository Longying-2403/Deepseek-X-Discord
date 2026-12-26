//! 放在 bot 主人电脑上的小程序，让 bot 替主人开关程序、打开网址。
//! 它主动连到 bot，电脑不用开端口。只办 agent.toml 里登记过的事，不跑别的命令，不碰文件。
#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")] // 有没有窗口由自己决定
mod actions;
mod config;
mod link;
mod log;
#[path = "../../rust/src/desktop/signing.rs"]
mod signing;
#[cfg(windows)]
mod windows;

use std::{convert::Infallible, env, ffi::OsString, path::PathBuf, process::ExitCode, sync::Arc};

/// 不开窗口，在后台运行。放进“启动”文件夹时用。
const BACKGROUND: &str = "--background";

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let background = args.iter().any(|arg| arg == BACKGROUND);
    #[cfg(windows)]
    if !background {
        windows::open_console();
    }
    let Err(why) = run(&args);
    log::write(&why);
    if !background {
        log::close(); // 这个窗口还开着，也能改好设置再打开一次
        log::write("按回车关闭这个窗口");
        let _ = std::io::stdin().read_line(&mut String::new());
    }
    ExitCode::FAILURE
}

/// 一直运行到窗口关掉或者进程结束。返回的是办不下去的原因。
fn run(args: &[OsString]) -> Result<Infallible, String> {
    let mut path = None;
    for arg in args.iter().filter(|arg| *arg != BACKGROUND) {
        if arg.to_string_lossy().starts_with('-') {
            return Err(format!("不认识「{}」，只有 {BACKGROUND}", arg.display()));
        }
        path = Some(PathBuf::from(arg));
    }
    // 设置和日志放在程序旁边
    let path = match path {
        Some(path) => path,
        None => env::current_exe()
            .map_err(|e| format!("找不到自己在哪个文件夹：{e}"))?
            .with_file_name("agent.toml"),
    };
    log::open(&path.with_file_name("agent.log"))?;
    log::write(&format!("桌面小程序 {} 启动", env!("CARGO_PKG_VERSION")));
    let config = config::load(&path)?;
    let names: Vec<_> = config.apps.values().map(|app| app.name.as_str()).collect();
    log::write(&match names.as_slice() {
        [] => "还没有登记程序，只能打开网址".into(),
        names => format!("能开关 {} 个程序：{}", names.len(), names.join("、")),
    });
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("启动不了：{e}"))?;
    let actions = Arc::new(actions::Actions {
        apps: config.apps.clone(),
        computer: actions::Pc,
    });
    runtime.block_on(link::serve(&config, actions))
}
