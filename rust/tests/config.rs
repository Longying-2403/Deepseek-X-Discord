use dsbot::config::{
    AppConfig, SPECS, builtin_defaults, check_range, format_value, load_config, load_secrets,
    parse_guild_ids, parse_value, spec, unknown_note,
};
use dsbot::settings::{Context, OverrideStore, Scope, Settings};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::Path};

mod reference;

#[test]
fn file_defaults_unknown_and_retired_options() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../config.toml");
    let config = load_config(Some(&path)).unwrap();
    assert!(unknown_note(&config).is_none());
    assert_eq!(config.defaults.len(), SPECS.len());
    let cfg = AppConfig::from_toml(
        "[defaults]\nquota_capacity=12\nnew_key=2\n[bot]\nshared_cards='关'\n[other]",
    )
    .unwrap();
    assert_eq!(cfg.unknown, ["[defaults] new_key", "[other]"]);
    assert!(!cfg.bot.shared_cards);
    assert!(AppConfig::from_toml("[bot]\nshared_cards='未知'").is_err());
    assert!(AppConfig::from_toml("[defaults]\ncheck_minutes=0").is_err());
    assert!(AppConfig::from_toml("[defaults]\ndaily_budget_usd=inf").is_err());
    let message = AppConfig::from_toml("[defaults]\npersona = '未闭合")
        .err()
        .unwrap();
    assert!(!message.contains("未闭合"));
}

#[test]
fn static_fields_reject_unsafe_ranges_and_redact_raw_values() {
    for (section, key, value) in [
        ("engine", "file_timeout_seconds", "-1.0"),
        ("engine", "file_timeout_seconds", "0"),
        ("engine", "file_timeout_seconds", "1e-30"),
        ("engine", "typing_min_seconds", "1e300"),
        ("engine", "typing_max_seconds", "-inf"),
        ("engine", "typing_chars_per_second", "0"),
        ("engine", "hard_stop_multiplier", "nan"),
        ("engine", "bubble_from_hour", "24"),
        ("engine", "bubble_until_hour", "-1"),
        ("engine", "bubble_greet_share", "1.1"),
        ("engine", "reach_search_share", "-0.1"),
        ("engine", "pending_max_age_seconds", "-1"),
        ("engine", "file_max_bytes", "9223372036854775807"),
        ("engine", "max_images_per_round", "9999999"),
        ("engine", "max_pending_messages", "0"),
        ("engine", "memory_prompt_chars", "9223372036854775807"),
        ("engine", "max_output_tokens", "999999999"),
        ("deepseek", "timeout_seconds", "inf"),
        ("deepseek", "model", "nan"),
        ("deepseek", "max_retries", "123456789"),
        ("bot", "tick_seconds", "nan"),
        ("bot", "timezone", "'private-example'"),
        ("bot", "shared_cards", "'private-example'"),
        ("bot", "desktop_port", "65536"),
        ("pricing", "peak_hours_utc", "[[23,25]]"),
        ("pricing", "peak_hours_utc", "[[1.2,3]]"),
        ("pricing", "peak_hours_utc", "[[1,1]]"),
        ("pricing", "peak_hours_utc", "[['private-example',3]]"),
        ("pricing", "offpeak_factor", "-0.5"),
        ("pricing", "search_per_1000", "nan"),
        ("pricing", "cache_hit", "-1"),
    ] {
        let src = format!("[{section}]\n{key} = {value}");
        let msg = AppConfig::from_toml(&src).err().expect("无效配置被接受");
        assert!(msg.contains(&format!("[{section}] {key}")), "{src} {msg}");
        assert!(!msg.contains("private-example"), "{msg}");
    }
    // Python 能用的写法照样能用，换过来不会启动不了。
    let cfg = AppConfig::from_toml(
        "[bot]\nmusic='off'\n[engine]\ntyping_min_seconds=11\ntyping_max_seconds=9\nbubble_until_hour=24",
    )
    .unwrap();
    assert!(!cfg.bot.music);
    assert_eq!(cfg.engine.bubble_until_hour, 24);
    assert_eq!(
        dsbot::textutil::typing_delay_with_factor("你好", 8., 11., 9., 1.),
        11.
    );
}

#[test]
fn the_changelog_starts_with_this_version() {
    let log = include_str!("../../CHANGELOG.md");
    let latest = log
        .lines()
        .find_map(|line| line.strip_prefix("## ["))
        .unwrap();
    assert!(
        latest.starts_with(&format!("{}]", dsbot::VERSION)),
        "{latest}"
    );
}

#[test]
fn zero_disables_optional_features_and_hours_allow_a_complete_day() {
    AppConfig::from_toml(
        r#"
        [engine]
        max_files_per_round=0
        max_images_per_round=0
        max_searches_per_round=0
        typing_min_seconds=0
        typing_max_seconds=0.0
        reach_search_share=0
        bubble_greet_share=1
        bubble_from_hour=0
        bubble_until_hour=0
        [deepseek]
        max_retries=0
        [bot]
        desktop_port=0
        [pricing]
        peak_hours_utc=[["0",24]]
        cache_hit=0.0
    "#,
    )
    .unwrap();
}

#[test]
fn check_rejects_bad_config_before_starting_parser_or_touching_data() {
    use std::{fs, process::Command};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("dsbot")).unwrap();
    fs::write(root.join("dsbot/files.py"), "").unwrap();
    for (toml, field) in [
        (
            "[engine]\nfile_timeout_seconds=-1.0",
            "file_timeout_seconds",
        ),
        (
            "[bot]\ndatabase='data/private-example'\ncards_database='data/private-example'\nmemory_database='data/private-example'",
            "database",
        ),
        (
            "[bot]\nmemory_database='data/dsbot.sqlite3-wal'",
            "memory_database",
        ),
        (
            "[bot]\nserver_meme_dir='data/cards.sqlite3/sub'",
            "server_meme_dir",
        ),
        ("[bot]\ndatabase='../private-example'", "database"),
    ] {
        fs::write(root.join("config.toml"), toml).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_dsbot"));
        command
            .current_dir(root)
            .env_clear()
            .env("DSBOT_PYTHON", root.join("missing-python"));
        for key in ["SYSTEMROOT", "TEMP", "TMP", "TMPDIR", "PATH"] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        let out = command.arg("--check").output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{err}");
        assert!(
            err.contains(field) && !err.contains("private-example"),
            "{err}"
        );
        assert!(!root.join("data").exists());
        assert!(!root.join("test-data").exists());
    }
}

#[test]
fn credentials_are_explicit_and_ids_deduplicated() {
    let synthetic = [
        ("DISCORD_TOKEN".into(), " sensitive-example ".into()),
        ("DEEPSEEK_API_KEY".into(), "  ".into()),
        ("OWNER_ID".into(), "42".into()),
    ]
    .into_iter()
    .collect();
    let message = load_secrets(Some(&synthetic)).err().unwrap();
    assert!(!message.contains("sensitive-example"));
    assert!(message.contains("DEEPSEEK_API_KEY"));
    assert_eq!(
        parse_guild_ids("１１，11、 0; 12；13").unwrap(),
        [11, 12, 13]
    );
    assert!(parse_guild_ids("1,-2").is_err());
}

#[test]
fn parent_and_category_precedence_preserves_false() {
    let mut settings = Settings::new(&builtin_defaults());
    let ctx = Context {
        guild_id: Some(1),
        category_id: Some(2),
        parent_id: Some(3),
        channel_id: Some(4),
    };
    settings
        .set(Scope::Category(2), "enabled", &json!("开"))
        .unwrap();
    settings
        .set(Scope::Channel(3), "enabled", &json!("关"))
        .unwrap();
    assert_eq!(settings.view(ctx).get("enabled"), Some(&json!(false)));
    assert_eq!(settings.view(ctx).source("enabled"), "所在频道");
    assert!(
        settings
            .set(Scope::Channel(3), "enabled", &json!("???"))
            .is_err()
    );
    assert_eq!(
        settings.view(ctx).origin("enabled"),
        Some(Scope::Channel(3))
    );
    settings.unset(Scope::Channel(3), "enabled").unwrap();
    assert_eq!(settings.get("enabled", ctx), Some(&json!(true)));
    assert_eq!(settings.source("enabled", ctx), "所在类别");
}

struct ReadOnly;
impl OverrideStore for ReadOnly {
    fn load_overrides(&self) -> Result<Vec<(Scope, String, Value)>, String> {
        Ok(vec![
            (Scope::Global, "enabled".into(), json!(false)),
            (Scope::Global, "retired".into(), json!(1)),
        ])
    }
    fn set_override(&mut self, _: Scope, _: &str, _: &Value) -> Result<(), String> {
        Err("写入失败".into())
    }
    fn delete_override(&mut self, _: Scope, _: &str) -> Result<(), String> {
        Err("删除失败".into())
    }
}

#[test]
fn failed_writes_preserve_the_last_durable_state() {
    let mut settings = Settings::with_store(&builtin_defaults(), ReadOnly).unwrap();
    assert!(
        settings
            .set(Scope::Global, "enabled", &json!(true))
            .is_err()
    );
    assert!(settings.unset(Scope::Global, "enabled").is_err());
    assert_eq!(
        json!(settings.overrides(Scope::Global)),
        json!({"enabled":false})
    );
}

/// 同一个参数在各级先后改动，每一步之后读到的值、来源和存下的内容。
fn replay(steps: &Value) -> Value {
    let mut settings = Settings::new(&builtin_defaults());
    let ctx = Context {
        guild_id: Some(1),
        category_id: Some(2),
        parent_id: Some(3),
        channel_id: Some(4),
    };
    let other = Context {
        guild_id: Some(9),
        ..Context::default()
    };
    let key = "check_minutes";
    reference::recompute(steps, |step| {
        let name = step["scope"].as_str().unwrap();
        let scope = Scope::from_parts(name, step["id"].as_u64().unwrap()).unwrap();
        if step["raw"].is_null() {
            settings.unset(scope, key).unwrap();
        } else {
            settings.set(scope, key, &step["raw"]).unwrap();
        }
        let view = settings.view(ctx);
        json!({
            "scope": name,
            "id": step["id"],
            "raw": step["raw"],
            "value": view.get(key),
            "source": view.source(key),
            "origin": view.origin(key).map(Scope::parts),
            "other_server": settings.get(key, other),
            "overrides": settings.overrides(scope),
            "scoped": settings.scoped(name, key).into_iter().collect::<BTreeMap<_, _>>(),
        })
    })
}

#[test]
fn settings_match_the_reference() {
    let data = reference::load("config");
    let configs = reference::recompute(&data["configs"], |row| {
        let toml = row["toml"].as_str().unwrap();
        match AppConfig::from_toml(toml) {
            Ok(cfg) => json!({"toml": toml, "config": cfg, "note": unknown_note(&cfg)}),
            Err(why) => json!({"toml": toml, "error": why}),
        }
    });
    let values = reference::recompute(&data["values"], |row| {
        let s = spec(row[0].as_str().unwrap()).unwrap();
        match parse_value(s, &row[1]) {
            Ok(value) => json!([s.key, row[1], value, format_value(s, &value), null]),
            Err(why) => json!([s.key, row[1], null, null, why]),
        }
    });
    let envs = reference::recompute(&data["envs"], |row| {
        let env = serde_json::from_value(row[0].clone()).unwrap();
        match load_secrets(Some(&env)) {
            Ok(s) => json!([row[0], {
                "discord_token": s.discord_token,
                "deepseek_api_key": s.deepseek_api_key,
                "owner_id": s.owner_id,
                "control_guild_ids": s.control_guild_ids,
                "discord_proxy": s.discord_proxy,
                "tavily_api_key": s.tavily_api_key,
                "desktop_token": s.desktop_token,
            }, null]),
            Err(why) => json!([row[0], null, why]),
        }
    });
    let ranges = reference::recompute(&data["ranges"], |row| {
        json!(check_range(row[0].as_u64().unwrap() as usize))
    });
    let steps = replay(&data["steps"]);
    reference::settle(
        "config",
        json!({"configs": configs, "values": values, "envs": envs, "steps": steps, "ranges": ranges}),
    );
}
