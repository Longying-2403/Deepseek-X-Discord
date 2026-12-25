use dsbot::{
    actions::parse_response,
    config::AppConfig,
    llm::{
        RequestOptions, ResponseError, billed_usage, build_messages, build_payload, estimate_usage,
        parse_completion,
    },
    models::{ChatMessage, IncomingMessage, Role, Usage},
    prompts::{SystemPrompt, build_system_prompt},
    render::{RoundOptions, neutralize_record, render_round},
    settings::{Context, Scope, Settings},
};
use serde::Deserialize;
use serde_json::{Value, json};

#[test]
fn append_preserves_multimodal_history_and_raw_assistant() {
    let image = json!([{"type":"image_url","image_url":{"url":"data:image/png;base64,AA=="}}]);
    let mut first = build_messages("角色", [], image.clone());
    let raw = " { \"actions\": [] } \n";
    first.push(ChatMessage::new(Role::Assistant, raw));
    let second = build_messages("角色", first.iter().skip(1).cloned(), json!("下一轮"));
    assert!(second.starts_with(&first));
    assert_eq!(second[1].content, image);
    assert_eq!(second[2].content, raw);
    let payload = json!(build_payload("demo", &second, &RequestOptions::default()));
    assert_eq!(
        payload,
        json!({"model":"demo","messages":second,"thinking":{"type":"disabled"}})
    );
}

#[test]
fn invalid_responses_do_not_expose_content_or_discard_billing() {
    let data = json!({
        "choices":[{"message":{"content":["私信正文"]}}],
        "usage":{"prompt_tokens":10, "prompt_tokens_details":{"cached_tokens":3}}
    });
    let error = parse_completion(&data).err().unwrap();
    assert_eq!(error, ResponseError::Message);
    assert!(!error.to_string().contains("私信正文"));
    let messages = build_messages("角色", [], json!("问题"));
    assert_eq!(
        billed_usage(&data, &messages, None),
        Usage {
            prompt_tokens: 10,
            hit: 3,
            miss: 7,
            output: dsbot::llm::DEFAULT_MAX_TOKENS as u64 / 2,
            estimated: true,
            ..Default::default()
        }
    );
    let fallback = billed_usage(
        &json!({"usage":{"prompt_tokens":"?"}}),
        &messages,
        Some(101),
    );
    assert_eq!(fallback, estimate_usage(&messages, Some(101)));
    assert_eq!((fallback.hit, fallback.output), (0, 50));
    assert!(fallback.miss > 0);
}

#[derive(Deserialize)]
struct Cases {
    requests: Vec<(RequestOptions, Value, Usage)>,
    messages: Vec<ChatMessage>,
    responses: Vec<(Value, Option<Value>, Usage)>,
    config: String,
    assistant: String,
    preference: String,
    dialogues: [[Value; 2]; 2],
}

fn check_dialogue(cases: &Cases, private: bool) {
    let cfg = AppConfig::from_toml(&cases.config).unwrap();
    let mut settings = Settings::new(&cfg.defaults);
    settings
        .set(Scope::Guild(42), "persona", &json!("服务器人设"))
        .unwrap();
    settings
        .set(Scope::Channel(7), "persona", &json!("频道人设"))
        .unwrap();
    settings
        .set(Scope::Channel(7), "mention_thinking", &json!("high"))
        .unwrap();
    let view = settings.view(Context {
        guild_id: Some(42),
        channel_id: (!private).then_some(7),
        ..Default::default()
    });
    let system = build_system_prompt(&SystemPrompt {
        guild: "茶会".into(),
        channel: "闲聊".into(),
        name: "小D".into(),
        persona: view.get("persona").unwrap().as_str().unwrap().to_owned(),
        dm_with: private.then(|| "甲".into()),
        dm_prompt: neutralize_record(&cases.preference),
        ..Default::default()
    });
    assert_eq!(system.contains("测试偏好"), private);
    let thinking = serde_json::from_value(view.get("mention_thinking").unwrap().clone()).unwrap();
    let options = RequestOptions::for_chat(42, thinking, &cfg.engine);
    let expected = &cases.dialogues[usize::from(private)];
    let mut history = Vec::new();
    for (index, text) in ["早上好", "刚才说了什么？"].into_iter().enumerate() {
        let sid = index as i32 + 1;
        let message = IncomingMessage {
            message_id: sid as u64,
            channel_id: 7,
            guild_id: 42,
            author_id: 11,
            author_name: "甲".into(),
            text: text.into(),
            mentions_bot: true,
            private,
            ..Default::default()
        };
        let content = render_round(
            &[(sid, message)],
            &RoundOptions {
                targets: vec![sid],
                now: 1_700_000_000. + f64::from(sid) * 3600.,
                tz: cfg.bot.timezone.clone(),
                max_chars: cfg.engine.max_chars_per_message,
                ..Default::default()
            },
        )
        .unwrap();
        let messages = build_messages(&system, history.iter().cloned(), content);
        let request = json!(build_payload(&cfg.deepseek.model, &messages, &options));
        assert!(
            request == expected[index],
            "第 {sid} 轮完整请求不一致，私信={private}"
        );
        if sid == 1 {
            history.push(messages.into_iter().last().unwrap());
            let raw = parse_response(&cases.assistant).1.unwrap();
            history.push(ChatMessage::new(Role::Assistant, raw.into_owned()));
        }
    }
}

#[test]
fn python_reference() {
    let Some(path) = std::env::var_os("DSBOT_LLM_CASES") else {
        return;
    };
    let cases: Cases = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    for (options, expected, usage) in &cases.requests {
        let n = expected["messages"].as_array().unwrap().len();
        let messages = &cases.messages[..n];
        assert_eq!(json!(build_payload("test", messages, options)), *expected);
        assert_eq!(estimate_usage(messages, options.max_tokens), *usage);
    }
    for (data, expected, usage) in &cases.responses {
        let actual = parse_completion(data).ok().map(|c| json!({
            "content":c.content, "reasoning":c.reasoning, "finish_reason":c.finish_reason, "usage":c.usage
        }));
        assert_eq!(&actual, expected);
        assert_eq!(billed_usage(data, &cases.messages, Some(123)), *usage);
    }
    check_dialogue(&cases, false);
    check_dialogue(&cases, true);
    let count = cases.requests.len() + cases.responses.len() + cases.dialogues.len();
    println!("{count} 组请求、响应、用量与连续两轮对话一致");
}
