//! 只有语音握手、DAVE 和音频编码在子进程中运行。绝不继承应用密钥或第二份 Discord 登录。
use crate::discord::gateway::Event;
use serde_json::Value;
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::Command,
    sync::mpsc,
    time::timeout,
};

pub(super) async fn launch(
    bot: u64,
    root: Option<&Path>,
    events: mpsc::Sender<Event>,
) -> Result<mpsc::Sender<Value>, &'static str> {
    let python = std::env::var_os("DSBOT_TEST_PYTHON").unwrap_or_else(|| "python".into());
    let mut cmd = Command::new(python);
    cmd.args(["-I", "-B", "-X", "utf8", "-c", include_str!("worker.py")])
        .arg(bot.to_string())
        .arg(root.unwrap_or_else(|| Path::new("")))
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
    let mut child = cmd.spawn().map_err(|_| "语音子进程无法启动")?;
    let mut input = child.stdin.take().ok_or("无法向语音子进程写入")?;
    let mut lines = BufReader::new(child.stdout.take().ok_or("无法读取语音子进程")?).lines();
    let line = timeout(Duration::from_secs(15), lines.next_line())
        .await
        .ok()
        .and_then(Result::ok)
        .flatten();
    if line
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .is_none_or(|v| v["op"] != "ready")
    {
        return Err("语音依赖或曲库不可用，请检查 discord.py[voice]、FFmpeg 和曲库目录");
    }
    let (tx, mut rx) = mpsc::channel::<Value>(128);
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
                    if line.len()>4096{break}
                    let Ok(data)=serde_json::from_str(&line)else{break};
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
