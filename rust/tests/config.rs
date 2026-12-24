use dsbot::config::{
    AppConfig, BUBBLE_LEVELS, Interval, Level, PRESETS, REACH_LEVELS, SPECS, builtin_defaults,
    check_range, format_value, load_config, load_secrets, parse_guild_ids, parse_value, spec,
    unknown_note,
};
use dsbot::settings::{Context, OverrideStore, Scope, Settings};
use serde_json::{Value, json};
use std::path::Path;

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
fn version_matches_the_python_package() {
    let python = include_str!("../../dsbot/__init__.py");
    assert!(python.contains(&format!("__version__ = \"{}\"", dsbot::VERSION)));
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
    fs::write(root.join("dsbot/hanzi.py"), "").unwrap();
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
            .env("DSBOT_TEST_PYTHON", root.join("missing-python"));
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

fn check_inputs(data: &Value) {
    for row in data["configs"].as_array().unwrap() {
        match AppConfig::from_toml(row["toml"].as_str().unwrap()) {
            Ok(cfg) => {
                assert_eq!(json!(cfg), row["config"]);
                assert_eq!(json!(unknown_note(&cfg)), row["note"]);
            }
            // 旧版会在此错误中回显配置原文。部署日志只保留相同字段及修正提示。
            Err(msg) if row["toml"] == "[bot]\nshared_cards='未知'" => {
                assert_eq!(
                    row["error"],
                    "config.toml 里 [bot] shared_cards 只能填 true 或 false（现在是 '未知'）"
                );
                assert_eq!(
                    msg,
                    "config.toml 里 [bot] shared_cards 只能填 true 或 false"
                );
            }
            Err(msg) => assert_eq!(msg, row["error"]),
        }
    }
    for row in data["values"].as_array().unwrap() {
        let s = spec(row[0].as_str().unwrap()).unwrap();
        match parse_value(s, &row[1]) {
            Ok(value) => {
                assert_eq!(value, row[2], "{row}");
                assert_eq!(format_value(s, &value), row[3], "{row}");
            }
            Err(msg) => assert_eq!(msg, row[4], "{row}"),
        }
    }
    for row in data["envs"].as_array().unwrap() {
        let env = serde_json::from_value(row[0].clone()).unwrap();
        match load_secrets(Some(&env)) {
            Ok(secrets) => {
                assert!(secrets.discord_token == row[1]["discord_token"]);
                assert!(secrets.deepseek_api_key == row[1]["deepseek_api_key"]);
                assert_eq!(secrets.owner_id, row[1]["owner_id"]);
                assert_eq!(
                    json!(secrets.control_guild_ids),
                    row[1]["control_guild_ids"]
                );
                assert!(json!(secrets.discord_proxy) == row[1]["discord_proxy"]);
                assert!(json!(secrets.tavily_api_key) == row[1]["tavily_api_key"]);
                assert!(json!(secrets.desktop_token) == row[1]["desktop_token"]);
            }
            Err(msg) => assert_eq!(msg, row[2]),
        }
    }
}

fn check_steps(data: &Value) {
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
    for step in data["steps"].as_array().unwrap() {
        let name = step["scope"].as_str().unwrap();
        let scope = Scope::from_parts(name, step["id"].as_u64().unwrap()).unwrap();
        if step["raw"].is_null() {
            settings.unset(scope, key).unwrap();
        } else {
            settings.set(scope, key, &step["raw"]).unwrap();
        }
        let view = settings.view(ctx);
        assert_eq!(view.get(key), Some(&step["value"]));
        assert_eq!(view.source(key), step["source"]);
        assert_eq!(json!(view.origin(key).map(Scope::parts)), step["origin"]);
        assert_eq!(settings.get(key, other), Some(&step["other_server"]));
        assert_eq!(json!(settings.overrides(scope)), step["overrides"]);
        assert_eq!(json!(settings.scoped(name, key)), step["scoped"]);
    }
}

#[test]
fn python_reference() {
    let Some(path) = std::env::var_os("DSBOT_CONFIG_CASES") else {
        return;
    };
    let data: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    check_inputs(&data);
    check_steps(&data);
    let specs: Vec<_> = SPECS
        .iter()
        .map(|s| {
            let level = match s.level {
                Level::Admin => "admin",
                Level::Owner => "owner",
            };
            json!([s.key, s.label, level, s.help])
        })
        .collect();
    assert_eq!(json!(specs), data["specs"]);
    assert_eq!(json!(PRESETS), data["presets"]);
    assert_eq!(json!([1, 3, 5, 10, 720].map(check_range)), data["ranges"]);
    for (name, levels) in [
        ("bubble_levels", BUBBLE_LEVELS),
        ("reach_levels", REACH_LEVELS),
    ] {
        let expected: Vec<(String, Interval)> = serde_json::from_value(data[name].clone()).unwrap();
        assert_eq!(levels.len(), expected.len());
        for (actual, (key, interval)) in levels.iter().zip(expected) {
            assert_eq!(*actual, (key.as_str(), interval));
        }
    }
    let count: usize = data
        .as_object()
        .unwrap()
        .values()
        .map(|v| v.as_array().unwrap().len())
        .sum();
    println!("{count} 组配置、环境和设置对照一致");
}
