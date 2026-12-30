//! 子进程里跑的那一半：再开一个自己，先限制资源，再从管道接收附件，把结果写回去。
//! 坏文件最多让这一次读取失败，也读不到 bot 的密钥：主程序清空了环境变量，以 root 运行时还会换成 nobody 用户。
use super::{images, office, pdf, text};
use serde_json::{Value, json};
use std::{
    io::{self, BufRead, Read, Write},
    process::ExitCode,
};

/// 主程序用这个参数再开一个自己。
pub const DECODE: &str = "--decode";
/// 准备好了才写这一行，主程序靠它分清是进程起不来，还是文件读不了。
pub(super) const READY: &[u8] = b"dsbot-child-ready\n";
/// 第一行是要做什么，后面全是附件的内容。
pub(super) const MAX_HEADER: usize = 32768;

pub fn serve() -> ExitCode {
    match work() {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

fn work() -> io::Result<()> {
    let limits = restrict()?;
    let mut out = io::stdout().lock();
    out.write_all(READY)?;
    out.flush()?;

    let mut input = io::stdin().lock();
    let mut line = Vec::new();
    let mut header = input.by_ref().take(MAX_HEADER as u64);
    header.read_until(b'\n', &mut line)?;
    let args: Value = serde_json::from_slice(&line)?;
    let mut raw = Vec::new();
    input.read_to_end(&mut raw)?;

    let number = |name: &str| args[name].as_u64().unwrap_or_default();
    let side = number("side") as u32;
    match args["op"].as_str().unwrap_or_default() {
        "probe" => write!(out, "{limits}")?,
        "text" => {
            let notebook = args["notebook"] == true;
            let result = text::read(&raw, notebook, number("max_chars") as usize);
            write!(out, "{result}")?;
        }
        kind @ ("docx" | "xlsx" | "pptx") => {
            let result = office::read(&raw, kind, number("max_chars") as usize);
            write!(out, "{result}")?;
        }
        "pdf" => write!(out, "{}", pdf::read(raw, number("max_chars") as usize))?,
        // 图片处理不了时什么都不写
        "image" => {
            if let Some(uri) = images::preview(&raw, side) {
                out.write_all(uri.as_bytes())?;
            }
        }
        "emoji" => {
            if let Some(uri) = images::emoji(&raw) {
                out.write_all(uri.as_bytes())?;
            }
        }
        // 第一行是说明，后面是要发的图，原样传回，不用再转一次 base64
        "picture" => {
            if let Some(p) = images::picture(&raw, number("max_bytes") as usize, side) {
                writeln!(out, "{}", json!({"mime":p.mime,"uri":p.uri}))?;
                out.write_all(&p.data)?;
            }
        }
        _ => return Err(io::ErrorKind::InvalidInput.into()),
    }
    out.flush()
}

/// 限内存、限 CPU，不留崩溃转储。返回实际的身份和上限。做不到就直接结束，绝不带着更高的权限继续。
#[cfg(unix)]
fn restrict() -> io::Result<Value> {
    use rustix::process::{Resource, Rlimit, getegid, geteuid, getgroups, getrlimit, setrlimit};
    let uid = geteuid();
    if uid.is_root() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let limit = |resource, cap: u64| {
        // 不提高宿主已经设置的上限
        let now = getrlimit(resource);
        let set = [now.current, now.maximum].into_iter().flatten();
        let cap = set.fold(cap, u64::min);
        let limit = Rlimit {
            current: Some(cap),
            maximum: Some(cap),
        };
        setrlimit(resource, limit).map(|()| cap)
    };
    let groups: Vec<_> = getgroups()?.iter().map(|g| g.as_raw()).collect();
    let mut secrets = ["DISCORD_TOKEN", "DEEPSEEK_API_KEY"].iter();
    let clean_env = secrets.all(|name| std::env::var_os(name).is_none());
    Ok(json!({
        "memory_bytes": limit(Resource::As, 1 << 30)?,
        "cpu_seconds": limit(Resource::Cpu, 60)?,
        "core_bytes": limit(Resource::Core, 0)?,
        "uid": uid.as_raw(),
        "gid": getegid().as_raw(),
        "groups": groups,
        "clean_env": clean_env,
    }))
}

#[cfg(not(unix))]
fn restrict() -> io::Result<Value> {
    Ok(json!({}))
}
