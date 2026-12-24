//! 辅助进程的启动和收发。绝不继承应用密钥或第二份 Discord 登录。
use crate::discord::gateway::Event;
use serde_json::Value;
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::Command,
    sync::mpsc,
    time::timeout,
};

const MAX_LINE: usize = 1024 * 1024;

/// 就绪以后返回发送端。缺东西、启动不了时返回说给人听的原因。
pub(super) async fn launch(
    bot: u64,
    project: &Path,
    cache: &Path,
    events: mpsc::Sender<Event>,
) -> Result<mpsc::Sender<Value>, String> {
    let python = std::env::var_os("DSBOT_TEST_PYTHON").unwrap_or_else(|| "python".into());
    let absolute = |path: &Path| std::path::absolute(path).map_err(|_| "找不到项目目录".to_owned());
    let mut cmd = Command::new(python);
    cmd.args(["-I", "-B", "-X", "utf8", "-c", include_str!("worker.py")])
        .arg(bot.to_string())
        .arg(absolute(project)?)
        .arg(absolute(cache)?)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .env_clear()
        .env("LANG", "C.UTF-8")
        .kill_on_drop(true);
    for key in ["PATH", "SYSTEMROOT", "TMPDIR", "TEMP", "TMP"] {
        if let Some(v) = std::env::var_os(key) {
            cmd.env(key, v);
        }
    }
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
    let failed = || "辅助进程启动不了".to_owned();
    let mut child = cmd.spawn().map_err(|_| failed())?;
    let mut input = child.stdin.take().ok_or_else(failed)?;
    let mut lines = BufReader::new(child.stdout.take().ok_or_else(failed)?).lines();
    let first = timeout(Duration::from_secs(60), lines.next_line())
        .await
        .ok()
        .and_then(Result::ok)
        .flatten()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .ok_or_else(failed)?;
    if first["op"] != "ready" {
        return Err(first["reason"].as_str().map_or_else(failed, str::to_owned));
    }
    let (tx, mut rx) = mpsc::channel::<Value>(512);
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _=events.closed()=>break,
                v=rx.recv()=>{
                    let Some(v)=v else {break};
                    let mut data=v.to_string();
                    data.push('\n');
                    if !matches!(timeout(Duration::from_secs(5),input.write_all(data.as_bytes())).await,Ok(Ok(()))){break}
                }
                line=lines.next_line()=>{
                    let Ok(Some(line))=line else{break};
                    if line.len()>MAX_LINE{break}
                    let Ok(data)=serde_json::from_str(&line)else{continue};
                    if events.send(Event{kind:"VOICE_WORKER".into(),data}).await.is_err(){break}
                }
            }
        }
        drop(input);
        drop(rx);
        let _ = events
            .send(Event {
                kind: "VOICE_WORKER_EXIT".into(),
                data: Value::Null,
            })
            .await;
        if timeout(Duration::from_secs(4), child.wait()).await.is_err() {
            let _ = child.kill().await;
        }
    });
    Ok(tx)
}
