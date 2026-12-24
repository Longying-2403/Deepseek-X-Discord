use super::*;
use dsbot::discord::rest::DiscordError;
use serde_json::{Value, json};
use std::{
    future::ready,
    io::{Error, ErrorKind},
};

#[tokio::test(flavor = "current_thread")]
async fn occupied_port_disables_only_after_one_retry_and_skips_when_disabled() -> Result<()> {
    let mut attempts = 0;
    let listener = optional("桌面入口", true, || {
        attempts += 1;
        ready(Err::<(), _>(Error::from(ErrorKind::AddrInUse)))
    })
    .await?;
    assert!(listener.is_none());
    assert_eq!(attempts, 2);
    let mut cfg = AppConfig::default();
    cfg.bot.desktop_port = 1234;
    let secrets = Secrets {
        discord_token: String::new(),
        deepseek_api_key: String::new(),
        owner_id: 1,
        control_guild_ids: vec![],
        discord_proxy: None,
        tavily_api_key: None,
        desktop_token: Some("short".into()),
    };
    assert!(desktop(&cfg, &secrets, false, true).await?.is_none());
    assert!(desktop(&cfg, &secrets, true, true).await.is_err());
    cfg.bot.desktop_port = 0;
    assert!(desktop(&cfg, &secrets, true, true).await?.is_none());
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn recoverable_start_and_explicit_failure() -> Result<()> {
    let mut attempts = 0;
    let init = || {
        attempts += 1;
        ready(if attempts == 1 { Err("故障") } else { Ok(()) })
    };
    assert_eq!(optional("可选组件", true, init).await?, Some(()));
    assert_eq!(attempts, 2);
    let mut attempts = 0;
    assert!(
        optional("可选组件", false, || {
            attempts += 1;
            ready(Err::<(), _>("故障"))
        })
        .await
        .is_err()
    );
    assert_eq!(attempts, 1);
    Ok(())
}

#[derive(Clone)]
struct Room(u64);
impl Api for Room {
    async fn call(
        &self,
        method: &str,
        path: &str,
        _: Option<Value>,
    ) -> std::result::Result<Value, DiscordError> {
        assert_eq!((method, path), ("GET", "/channels/4"));
        Ok(json!({"id":"4","guild_id":self.0.to_string(),"type":2}))
    }
    async fn upload(
        &self,
        _: &str,
        _: Value,
        _: &str,
        _: Vec<u8>,
    ) -> std::result::Result<Value, DiscordError> {
        unreachable!()
    }
}

#[tokio::test(flavor = "current_thread")]
async fn voice_check_only_accepts_a_voice_channel_of_the_test_guild() -> Result<()> {
    assert!(voice_channel(&Room(9), 2, 4).await.is_err());
    assert!(voice_channel(&Room(2), 2, 4).await.is_ok());
    Ok(())
}
