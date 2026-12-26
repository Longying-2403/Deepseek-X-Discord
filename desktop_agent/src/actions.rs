//! 真正动手的地方。只开关登记过的程序，只打开 http、https 网址。
use crate::{config::App, log};
use std::{
    collections::BTreeMap,
    io,
    path::Path,
    process::{Command, Stdio},
};

/// 电脑上能办的三件事。测试时换成假的。
pub trait Computer: Send + Sync + 'static {
    /// 和双击一样：程序、快捷方式、steam:// 这类链接、网址都行。
    fn open(&self, what: &str) -> io::Result<()>;
    /// 带着参数运行，参数原样传过去，不经过命令行解释。
    fn start(&self, program: &str, args: &[String]) -> io::Result<()>;
    /// 请叫这个名字的程序正常关掉，像点了右上角的叉。返回代码和说明。
    fn close(&self, process: &str) -> io::Result<(Option<i32>, String)>;
}

/// 和双击一样，在程序自己的文件夹里运行，有的程序要靠它找文件。只写了名字的和链接没有。
fn folder(what: &str) -> Option<&Path> {
    let path = Path::new(what);
    path.parent().filter(|_| path.is_absolute())
}

/// 这台电脑。
pub struct Pc;

impl Computer for Pc {
    #[cfg(windows)]
    fn open(&self, what: &str) -> io::Result<()> {
        crate::windows::open(what, folder(what))
    }
    #[cfg(not(windows))]
    fn open(&self, _: &str) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
    fn start(&self, program: &str, args: &[String]) -> io::Result<()> {
        let mut command = Command::new(program);
        command.args(args);
        if let Some(folder) = folder(program) {
            command.current_dir(folder);
        }
        #[cfg(windows)]
        crate::windows::on_its_own(&mut command);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(drop)
    }
    #[cfg(windows)]
    fn close(&self, process: &str) -> io::Result<(Option<i32>, String)> {
        crate::windows::close(process)
    }
    #[cfg(not(windows))]
    fn close(&self, _: &str) -> io::Result<(Option<i32>, String)> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

pub struct Actions<C> {
    pub apps: BTreeMap<String, App>,
    pub computer: C,
}

impl<C: Computer> Actions<C> {
    /// 办一件事，返回办成了没有和怎么跟主人说。
    pub fn run(&self, op: &str, target: &str) -> (bool, String) {
        let done = match op {
            "url" => self.visit(target),
            "open" | "close" => match self.apps.get(target) {
                None => Err(format!("白名单里没有「{target}」")),
                Some(app) if op == "open" => self.open(app),
                Some(app) => self.close(app),
            },
            _ => Err("不认识的操作".into()),
        };
        let (ok, text) = match done {
            Ok(text) => (true, text),
            Err(text) => (false, text),
        };
        log::write(&match op {
            "url" => format!("{text}：{target}"),
            _ => text.clone(),
        });
        (ok, text)
    }

    fn open(&self, app: &App) -> Result<String, String> {
        let done = match app.open.as_str() {
            "" => return Err(format!("「{}」没登记怎么打开", app.name)),
            what if app.args.is_empty() => self.computer.open(what),
            what => self.computer.start(what, &app.args),
        };
        done.map(|()| format!("打开了「{}」", app.name))
            .map_err(|e| format!("「{}」没打开（{e}）", app.name))
    }

    fn close(&self, app: &App) -> Result<String, String> {
        let name = &app.name;
        if app.process.is_empty() {
            return Err(format!("「{name}」没登记进程名，不能关"));
        }
        match self.computer.close(&app.process) {
            Ok((Some(0), _)) => Ok(format!("让「{name}」关掉了（有没保存的东西它会先问）")),
            Ok((Some(128), _)) => Ok(format!("「{name}」本来就没开")),
            Ok((_, why)) => Err(format!("「{name}」没关掉（{}）", why.trim())),
            Err(e) => Err(format!("「{name}」没关掉（{e}）")),
        }
    }

    fn visit(&self, url: &str) -> Result<String, String> {
        // bot 那边查过一次，这里不靠它
        let web = url.split_once("://").is_some_and(|(scheme, rest)| {
            ["http", "https"]
                .iter()
                .any(|s| scheme.eq_ignore_ascii_case(s))
                && !rest.is_empty()
        });
        if !web || url.contains(|c: char| c.is_whitespace() || c.is_control() || "\"\\".contains(c))
        {
            return Err("只打开 http / https 网址".into());
        }
        self.computer
            .open(url)
            .map(|()| "用浏览器打开了".into())
            .map_err(|_| "系统浏览器未能打开这个网址".into())
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::sync::Mutex;

    /// 只记下来要做什么，不动真的程序。
    #[derive(Default)]
    pub struct Fake {
        pub done: Mutex<Vec<String>>,
        pub code: i32,
        pub broken: bool,
    }
    impl Fake {
        fn note(&self, what: String) -> io::Result<()> {
            self.done.lock().unwrap().push(what);
            match self.broken {
                true => Err(io::ErrorKind::NotFound.into()),
                false => Ok(()),
            }
        }
    }
    impl Computer for Fake {
        fn open(&self, what: &str) -> io::Result<()> {
            self.note(format!("open {what}"))
        }
        fn start(&self, program: &str, args: &[String]) -> io::Result<()> {
            self.note(format!("start {program} {args:?}"))
        }
        fn close(&self, process: &str) -> io::Result<(Option<i32>, String)> {
            self.note(format!("close {process}"))?;
            Ok((Some(self.code), "拒绝访问。\r\n".into()))
        }
    }

    pub fn actions(computer: Fake) -> Actions<Fake> {
        let steam = App {
            name: "Steam".into(),
            open: "steam://open/main".into(),
            process: "steam.exe".into(),
            ..Default::default()
        };
        let tool = App {
            name: "工具".into(),
            open: "C:/tools/tool.exe".into(),
            args: vec!["--quiet".into(), "a b".into()],
            ..Default::default()
        };
        let blank = App {
            name: "空的".into(),
            ..Default::default()
        };
        let apps = [("steam", steam), ("tool", tool), ("blank", blank)];
        Actions {
            apps: apps.map(|(key, app)| (key.to_owned(), app)).into(),
            computer,
        }
    }

    #[test]
    fn only_listed_programs_are_opened_and_closed() {
        let all = actions(Fake::default());
        let said = |ok: bool, text: &str| (ok, text.to_owned());
        assert_eq!(all.run("open", "steam"), said(true, "打开了「Steam」"));
        assert_eq!(all.run("open", "tool"), said(true, "打开了「工具」"));
        assert!(all.run("close", "steam").0);
        let no_process = said(false, "「工具」没登记进程名，不能关");
        assert_eq!(all.run("close", "tool"), no_process);
        assert_eq!(
            all.run("open", "blank"),
            said(false, "「空的」没登记怎么打开")
        );
        for target in ["cmd", "Steam", "C:/Windows/System32/cmd.exe", ""] {
            for op in ["open", "close"] {
                let unknown = said(false, &format!("白名单里没有「{target}」"));
                assert_eq!(all.run(op, target), unknown);
            }
        }
        assert_eq!(all.run("format", "steam"), said(false, "不认识的操作"));
        let done = all.computer.done.into_inner().unwrap();
        let expected = [
            "open steam://open/main",
            r#"start C:/tools/tool.exe ["--quiet", "a b"]"#,
            "close steam.exe",
        ];
        assert_eq!(done, expected);
    }

    #[test]
    fn what_went_wrong_is_told() {
        let with = |code| {
            actions(Fake {
                code,
                ..Default::default()
            })
        };
        let not_running = (true, "「Steam」本来就没开".to_owned());
        assert_eq!(with(128).run("close", "steam"), not_running);
        let refused = (false, "「Steam」没关掉（拒绝访问。）".to_owned());
        assert_eq!(with(1).run("close", "steam"), refused);
        let broken = actions(Fake {
            broken: true,
            ..Default::default()
        });
        for (op, target, start) in [
            ("open", "steam", "「Steam」没打开（"),
            ("open", "tool", "「工具」没打开（"),
            ("close", "steam", "「Steam」没关掉（"),
            ("url", "https://example.com", "系统浏览器未能打开这个网址"),
        ] {
            let (ok, text) = broken.run(op, target);
            assert!(!ok && text.starts_with(start), "{text}");
        }
    }

    #[test]
    fn programs_run_in_their_own_folder() {
        let (program, home) = match cfg!(windows) {
            true => (r"C:\tools\my tool.exe", r"C:\tools"),
            false => ("/opt/tools/my tool", "/opt/tools"),
        };
        assert_eq!(folder(program), Some(Path::new(home)));
        for other in [
            "notepad.exe",
            "steam://open/main",
            "https://example.com/a",
            "",
        ] {
            assert_eq!(folder(other), None);
        }
    }

    #[test]
    fn only_web_addresses_are_opened() {
        let all = actions(Fake::default());
        for bad in [
            "file:///C:/Windows/win.ini",
            "javascript:alert(1)",
            "ms-settings:",
            "steam://open/main",
            "https://",
            "example.com",
            "https://example.com/a b",
            "http://x\nshutdown",
            "http://x\\y",
            "https://x/\" --run",
        ] {
            assert!(!all.run("url", bad).0, "{bad}");
        }
        for good in ["https://example.com/a?b=1&c=中", "HTTP://192.168.1.1:80"] {
            assert_eq!(all.run("url", good), (true, "用浏览器打开了".into()));
        }
        assert_eq!(all.computer.done.into_inner().unwrap().len(), 2);
    }
}
