use super::Parser;
use serde_json::Value;
use std::{
    io::{Read, Write},
    process::{Child, Command, Stdio},
    sync::atomic::Ordering,
    thread,
    time::{Duration, Instant},
};

const READY: &[u8] = b"dsbot-child-ready\n";
// 三张 PDF 预览图或一个下载图片及其预览，再留出文档正文的 UTF-8 转义空间。
const MAX_RESPONSE: u64 = 48 * 1024 * 1024;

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
    /// 用独立进程解析。超时同时覆盖启动、写入和读回，不把附件名、正文或凭据放在命令行上。
    pub(super) fn run(&self, header: Value, raw: &[u8]) -> Result<Vec<u8>, Failure> {
        let mut line = serde_json::to_vec(&header).map_err(|_| Failure::Damaged)?;
        line.push(b'\n');
        if line.len() > 32768 {
            return Err(Failure::Damaged);
        }
        if self.timeout.is_zero() || self.cancelled.load(Ordering::Relaxed) {
            return Err(Failure::Timeout);
        }
        let start = Instant::now();
        let mut command = Command::new(&self.python);
        command
            .args(["-I", "-B", "-X", "utf8", "-c", include_str!("worker.py")])
            .current_dir(&self.project)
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
