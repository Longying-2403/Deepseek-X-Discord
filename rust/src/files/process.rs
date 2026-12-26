use super::{
    Parser,
    worker::{DECODE, MAX_HEADER, READY},
};
use serde_json::Value;
use std::{
    io::{Read, Write},
    process::{Child, Command, Stdio},
    sync::atomic::Ordering,
    thread,
    time::{Duration, Instant},
};

// 三张 PDF 预览图或一个下载图片及其预览，再留出文档正文的 UTF-8 转义空间。
const MAX_RESPONSE: u64 = 48 * 1024 * 1024;

/// 谁来读这个附件。
#[derive(Clone, Copy)]
pub(super) enum Reader {
    /// 再开一个自己：文本、图片和扫描件。
    Own,
    /// Python：PDF 和 Office 文档里的文字。
    Python,
}

pub(super) enum Failure {
    Unavailable,
    Timeout,
    Damaged,
}

struct Running(Child);
impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Parser {
    /// 子进程拿不到环境变量里的密钥。主程序是 root 时，它从启动起就是 nobody 用户。
    fn command(&self, reader: Reader) -> Command {
        let mut command = match reader {
            Reader::Own => Command::new(&self.program),
            Reader::Python => Command::new(&self.python),
        };
        match reader {
            Reader::Own => command.arg(DECODE),
            Reader::Python => command
                .args(["-I", "-B", "-X", "utf8", "-c", include_str!("worker.py")])
                .current_dir(&self.project),
        };
        command
            .env_clear()
            .env("LANG", "C.UTF-8")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for name in ["SYSTEMROOT", "TEMP", "TMP", "TMPDIR", "PATH"] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        #[cfg(unix)]
        if rustix::process::geteuid().is_root() {
            use std::os::unix::process::CommandExt;
            command.uid(65534).gid(65534); // 附加的组也会一起清空
        }
        command
    }

    /// 用独立进程解析。超时同时覆盖启动、写入和读回，不把附件名、正文或凭据放在命令行上。
    pub(super) fn run(
        &self,
        reader: Reader,
        header: Value,
        raw: &[u8],
    ) -> Result<Vec<u8>, Failure> {
        let mut line = serde_json::to_vec(&header).map_err(|_| Failure::Damaged)?;
        line.push(b'\n');
        if line.len() > MAX_HEADER {
            return Err(Failure::Damaged);
        }
        if self.timeout.is_zero() || self.cancelled.load(Ordering::Relaxed) {
            return Err(Failure::Timeout);
        }
        let start = Instant::now();
        let mut command = self.command(reader);
        let mut child = Running(command.spawn().map_err(|_| Failure::Unavailable)?);
        let mut input = child.0.stdin.take().ok_or(Failure::Unavailable)?;
        let output = child.0.stdout.take().ok_or(Failure::Unavailable)?;
        thread::scope(|scope| {
            // 文件超过管道缓冲区时，写入不能阻塞超时检查。提前返回也要先关闭进程再 join。
            let mut child = child;
            let send = thread::Builder::new()
                .spawn_scoped(scope, move || {
                    input.write_all(&line)?;
                    input.write_all(raw)
                })
                .map_err(|_| Failure::Unavailable)?;
            let receive = thread::Builder::new()
                .spawn_scoped(scope, move || {
                    let mut data = Vec::new();
                    output.take(MAX_RESPONSE + 1).read_to_end(&mut data)?;
                    std::io::Result::Ok(data)
                })
                .map_err(|_| Failure::Unavailable)?;
            let status = loop {
                if let Some(s) = child.0.try_wait().map_err(|_| Failure::Unavailable)? {
                    break s;
                }
                let left = self.timeout.saturating_sub(start.elapsed());
                if left.is_zero() || self.cancelled.load(Ordering::Relaxed) {
                    return Err(Failure::Timeout);
                }
                thread::sleep(left.min(Duration::from_millis(10)));
            };
            let mut data = receive
                .join()
                .ok()
                .and_then(Result::ok)
                .ok_or(Failure::Damaged)?;
            if !data.starts_with(READY) {
                return Err(Failure::Unavailable);
            }
            if !status.success()
                || data.len() as u64 > MAX_RESPONSE
                || !matches!(send.join(), Ok(Ok(())))
            {
                return Err(Failure::Damaged);
            }
            data.drain(..READY.len());
            Ok(data)
        })
    }
}
