use super::{Payload, billed_usage, estimate_usage, parse_completion};
use crate::{
    config::DeepSeekConfig,
    engine::{Failure, budget::Reservation},
    models::Completion,
    net::Http,
};
use serde_json::Value;
use std::time::Duration;

/// 端点只取自部署者的配置，不能由模型动作或消息内容指定。
pub struct DeepSeekClient<'a, H> {
    http: &'a H,
    key: &'a str,
    endpoint: String,
    timeout: f64,
    retries: usize,
}

fn rejected(status: Option<u16>) -> Failure {
    Failure::Rejected {
        status,
        usage: None,
    }
}

impl<'a, H: Http> DeepSeekClient<'a, H> {
    pub fn new(http: &'a H, cfg: &DeepSeekConfig, key: &'a str) -> Self {
        Self {
            http,
            key,
            endpoint: format!("{}/chat/completions", cfg.base_url.trim_end_matches('/')),
            timeout: cfg.timeout_seconds,
            retries: cfg.max_retries,
        }
    }
    pub async fn complete(
        &self,
        payload: &Payload<'_>,
        timeout_scale: f64,
    ) -> Result<Completion, Failure> {
        self.send(payload, timeout_scale, tokio::time::sleep, || true, None)
            .await
    }
    pub(crate) async fn complete_checked(
        &self,
        payload: &Payload<'_>,
        timeout_scale: f64,
        valid: impl Fn() -> bool,
        hold: &Reservation<'_>,
        clock: impl Fn() -> f64,
    ) -> Result<Completion, Failure> {
        self.send(
            payload,
            timeout_scale,
            tokio::time::sleep,
            valid,
            Some((hold, &clock)),
        )
        .await
    }
    async fn send<F: Future<Output = ()>>(
        &self,
        payload: &Payload<'_>,
        scale: f64,
        sleep: impl Fn(Duration) -> F,
        valid: impl Fn() -> bool,
        billing: Option<(&Reservation<'_>, &dyn Fn() -> f64)>,
    ) -> Result<Completion, Failure> {
        let timeout = self.timeout * scale.max(1.);
        if !timeout.is_finite() || timeout <= 0. || self.key.trim().is_empty() {
            return Err(rejected(None));
        }
        let body = serde_json::to_value(payload).map_err(|_| rejected(None))?;
        for attempt in 0..=self.retries {
            if attempt > 0 {
                sleep(Duration::from_secs((1_u64 << attempt.min(4)).min(10))).await;
            }
            // 等待限流或退避时，原消息和隐私授权都可能被撤回。
            if !valid() {
                return Err(Failure::Cancelled(None));
            }
            if let Some((hold, now)) = billing {
                hold.submitting(now()).map_err(Failure::Ledger)?;
            }
            let response = self
                .http
                .api("POST", &self.endpoint, Some(&body), Some(self.key), timeout)
                .await;
            // 必须先撤销明确未计费的估算，随后才能退避。超时或响应中断不能按未发送处理。
            if let Some((hold, _)) = billing {
                let unbilled = match &response {
                    Ok((status, _)) => *status != 200,
                    Err(err) => err.not_sent || err.status.is_some_and(|s| s != 200),
                };
                if unbilled {
                    hold.unbilled().map_err(Failure::Ledger)?;
                }
            }
            let status = match response {
                Ok((200, data)) => {
                    let mut result = parse_completion(&data);
                    // 回执和后续结算必须使用同一份用量，缺字段不影响正常回答。
                    let usage = match &mut result {
                        Ok(completion) if !completion.usage.estimated => completion.usage,
                        result => {
                            let usage = billed_usage(&data, payload.messages, payload.max_tokens);
                            if let Ok(completion) = result {
                                completion.usage = usage;
                            }
                            usage
                        }
                    };
                    if let Some((hold, now)) = billing {
                        hold.received(usage, now()).map_err(Failure::Ledger)?;
                    }
                    return result.map_err(|_| Failure::Rejected {
                        status: Some(200),
                        usage: Some(usage),
                    });
                }
                // 上下文太长也报 400。统一按 413 上报，上层据此压缩记录，不当成内容被拒。
                Ok((400, data)) if too_big(&data) => 413,
                Ok((code, _)) => code,
                Err(err) if err.not_sent => {
                    if err.transient && attempt < self.retries {
                        continue;
                    }
                    return Err(rejected(err.status));
                }
                Err(err) if err.status.is_some_and(|s| s != 200) => err.status.unwrap(),
                // 请求发出后超时或响应不完整可能已经计费。不重发，不在错误中回显正文。
                Err(err) if err.timeout => return Err(Failure::Timeout),
                Err(err) => {
                    return Err(Failure::Rejected {
                        status: err.status,
                        usage: Some(estimate_usage(payload.messages, payload.max_tokens)),
                    });
                }
            };
            if !matches!(status, 429 | 500 | 502 | 503 | 504) || attempt == self.retries {
                return Err(rejected(Some(status)));
            }
        }
        Err(rejected(None))
    }
}

/// max_tokens 填错之类的报错里也有 token 字样，不能误判。
fn too_big(data: &Value) -> bool {
    let text = data["error"]["message"]
        .as_str()
        .or_else(|| data.as_str())
        .unwrap_or_default()
        .to_lowercase();
    ["context", "too long", "too large", "maximum length"]
        .iter()
        .any(|word| text.contains(word))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::AppConfig,
        llm::{RequestOptions, Thinking, build_payload},
        models::{ChatMessage, Role},
        net::FetchError,
    };
    use serde_json::json;
    use std::{
        cell::{Cell, RefCell},
        collections::VecDeque,
    };
    struct Script {
        responses: RefCell<VecDeque<Result<(u16, Value), FetchError>>>,
        attempts: Cell<usize>,
    }
    impl Http for Script {
        async fn api(
            &self,
            method: &str,
            url: &str,
            body: Option<&Value>,
            key: Option<&str>,
            timeout: f64,
        ) -> Result<(u16, Value), FetchError> {
            assert_eq!(method, "POST");
            assert_eq!(url, "https://gateway.invalid/v1/chat/completions");
            assert_eq!(key, Some("dummy"));
            assert_eq!(timeout, 12.);
            let body = body.unwrap();
            assert_eq!(body["messages"][0]["content"], "提问");
            assert!(body.get("api_key").is_none());
            self.attempts.set(self.attempts.get() + 1);
            self.responses.borrow_mut().pop_front().unwrap()
        }
        async fn fetch(
            &self,
            _: &str,
            _: usize,
            _: Option<&[&str]>,
        ) -> Result<(Vec<u8>, String), FetchError> {
            unreachable!()
        }
        async fn redirect_target(&self, _: &str) -> Result<Option<String>, FetchError> {
            unreachable!()
        }
    }
    async fn run(script: Vec<Result<(u16, Value), FetchError>>) -> Result<Completion, Failure> {
        let n = script.len();
        let http = Script {
            responses: RefCell::new(script.into()),
            attempts: Cell::new(0),
        };
        let mut cfg = AppConfig::default();
        cfg.deepseek.base_url = "https://gateway.invalid/v1/".into();
        cfg.deepseek.timeout_seconds = 6.;
        cfg.deepseek.max_retries = 2;
        let client = DeepSeekClient::new(&http, &cfg.deepseek, "dummy");
        let opts = RequestOptions::for_chat(1, Thinking::Off, &cfg.engine);
        let msgs = [ChatMessage::new(Role::User, json!("提问"))];
        let r = client
            .send(
                &build_payload("m", &msgs, &opts),
                2.,
                |_| std::future::ready(()),
                || true,
                None,
            )
            .await;
        assert_eq!(http.attempts.get(), n);
        r
    }
    #[tokio::test]
    async fn revocation_during_backoff_prevents_another_attempt() {
        let http = Script {
            responses: RefCell::new(VecDeque::from([Ok((429, json!({})))])),
            attempts: Cell::new(0),
        };
        let mut cfg = AppConfig::default();
        cfg.deepseek.base_url = "https://gateway.invalid/v1/".into();
        cfg.deepseek.timeout_seconds = 6.;
        cfg.deepseek.max_retries = 1;
        let client = DeepSeekClient::new(&http, &cfg.deepseek, "dummy");
        let opts = RequestOptions::for_chat(1, Thinking::Off, &cfg.engine);
        let msgs = [ChatMessage::new(Role::User, json!("提问"))];
        let valid = Cell::new(true);
        let result = client
            .send(
                &build_payload("m", &msgs, &opts),
                2.,
                |_| {
                    valid.set(false);
                    std::future::ready(())
                },
                || valid.get(),
                None,
            )
            .await;
        assert!(matches!(result, Err(Failure::Cancelled(None))));
        assert_eq!(http.attempts.get(), 1);
    }

    #[tokio::test]
    async fn retries_only_confirmed_unbilled_errors() {
        let success = json!({"choices":[{"message":{"content":"好"}}],"usage":{"prompt_tokens":10,"completion_tokens":4}});
        let r = run(vec![
            Err(FetchError {
                transient: true,
                not_sent: true,
                ..Default::default()
            }),
            Ok((429, Value::Null)),
            Ok((200, success)),
        ])
        .await;
        assert!(matches!(r,Ok(c) if c.content=="好"));
        let long =
            json!({"error":{"message":"This model's maximum context length is 131072 tokens."}});
        let other = json!({"error":{"message":"Invalid max_tokens value"}});
        for (body, code) in [(long, 413), (other, 400)] {
            assert!(matches!(
                run(vec![Ok((400, body))]).await,
                Err(Failure::Rejected { status: Some(s), usage: None }) if s == code
            ));
        }
        assert!(matches!(
            run(vec![Ok((401, Value::Null))]).await,
            Err(Failure::Rejected {
                status: Some(401),
                usage: None
            })
        ));
        assert!(matches!(
            run((0..3).map(|_| Ok((503, Value::Null))).collect()).await,
            Err(Failure::Rejected {
                status: Some(503),
                ..
            })
        ));
    }
    #[tokio::test]
    async fn malformed_and_cut_off_responses_are_charged_once() {
        let r = run(vec![Ok((
            200,
            json!({"usage":{"prompt_tokens":27,"completion_tokens":8}}),
        ))])
        .await;
        assert!(matches!(r,Err(Failure::Rejected{usage:Some(u),..}) if u.output==8));
        let r = run(vec![Err(FetchError {
            status: Some(200),
            transient: true,
            ..Default::default()
        })])
        .await;
        assert!(matches!(r,Err(Failure::Rejected{usage:Some(u),..}) if u.output>0));
        let r = run(vec![Err(FetchError {
            timeout: true,
            transient: true,
            ..Default::default()
        })])
        .await;
        assert!(matches!(r, Err(Failure::Timeout)));
    }
}
