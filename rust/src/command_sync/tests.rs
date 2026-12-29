use super::*;
use serde_json::json;
use std::{cell::RefCell, collections::VecDeque, rc::Rc};

type Reply = std::result::Result<Value, DiscordError>;

#[derive(Clone, Default)]
struct ApiMock {
    replies: Rc<RefCell<VecDeque<Reply>>>,
    calls: Rc<RefCell<Vec<(String, String)>>>,
}

impl ApiMock {
    fn script(replies: impl IntoIterator<Item = Reply>) -> Self {
        let api = Self::default();
        api.replies.borrow_mut().extend(replies);
        api
    }
}

impl Api for ApiMock {
    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> Reply {
        if method == "PUT" {
            let is_control = path.contains("/guilds/");
            assert_eq!(
                body,
                Some(if is_control {
                    commands::control()
                } else {
                    commands::global()
                })
            );
        } else {
            assert_eq!(method, "GET");
            assert!(body.is_none());
        }
        self.calls.borrow_mut().push((method.into(), path.into()));
        self.replies
            .borrow_mut()
            .pop_front()
            .expect("额外的命令请求")
    }
    async fn upload(&self, _: &str, _: Value, _: &str, _: Vec<u8>) -> Reply {
        unreachable!()
    }
}

fn fail(status: u16) -> Reply {
    Err(DiscordError {
        status: Some(status),
        code: None,
    })
}

const PATH: &str = "/applications/999/guilds/1/commands";

async fn run(api: &ApiMock, mode: Mode) -> Result<Verified> {
    group(api, mode, PATH, &commands::control(), 999, Some(1)).await
}

#[tokio::test(flavor = "current_thread")]
async fn failed_control_write_with_safe_existing_commands_keeps_other_scopes_running() -> Result<()>
{
    let global = commands::global();
    let mut old = commands::control();
    old[0]["default_member_permissions"] = json!("32");
    old[0]["description"] = "此前的描述".into();
    old[0]["application_id"] = "999".into();
    old[0]["guild_id"] = "1".into();
    let api = ApiMock::script([
        Ok(global.clone()),
        Ok(global),
        fail(403),
        Ok(old),
        Ok(commands::control()),
        Ok(commands::control()),
    ]);
    let policy = Restrictions {
        application: 999,
        owner: 11,
        controls: vec![1, 2, 3],
        guilds: vec![1, 3],
        channels: vec![],
        direct_messages: true,
    };
    sync(&api, &policy, Mode::Startup).await?;
    let calls = api.calls.borrow();
    assert_eq!(calls.len(), 6);
    assert_eq!(calls[2].1, PATH);
    assert_eq!(calls[5].1, "/applications/999/guilds/3/commands");
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn explicit_sync_fails_on_write_readback_and_partial_results() {
    let c = commands::control();
    let api = ApiMock::script([fail(503)]);
    assert!(run(&api, Mode::Explicit).await.is_err());
    for read in [fail(503), Ok(json!([]))] {
        let api = ApiMock::script([Ok(c.clone()), read]);
        assert!(run(&api, Mode::Explicit).await.is_err());
    }
}

#[tokio::test(flavor = "current_thread")]
async fn readback_retries_once_without_another_write_and_requires_evidence() -> Result<()> {
    let api = ApiMock::script([Ok(commands::control()), fail(503), fail(503)]);
    assert_eq!(run(&api, Mode::Startup).await?, Verified::WriteReceipt);
    assert_eq!(
        api.calls
            .borrow()
            .iter()
            .filter(|(m, _)| m == "PUT")
            .count(),
        1
    );
    let api = ApiMock::script([Ok(Value::Null), fail(503), fail(503)]);
    assert!(run(&api, Mode::Startup).await.is_err());
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn transient_write_failure_retries_once_and_unauthorized_fails_immediately() -> Result<()> {
    let api = ApiMock::script([fail(503), Ok(commands::control()), Ok(commands::control())]);
    assert_eq!(run(&api, Mode::Startup).await?, Verified::ReadBack);
    assert_eq!(api.calls.borrow().len(), 3);
    assert!(
        run(&ApiMock::script([fail(401)]), Mode::Startup)
            .await
            .is_err()
    );
    assert!(
        run(
            &ApiMock::script([Ok(commands::control()), fail(401)]),
            Mode::Startup
        )
        .await
        .is_err()
    );
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn denied_write_is_not_replayed_while_retrying_readback() -> Result<()> {
    let api = ApiMock::script([fail(403), fail(503), Ok(commands::control())]);
    assert_eq!(run(&api, Mode::Startup).await?, Verified::Existing);
    assert_eq!(api.calls.borrow()[1].0, "GET");
    assert_eq!(api.calls.borrow()[2].0, "GET");
    let denied = ApiMock::script([fail(403), fail(403)]);
    assert!(run(&denied, Mode::Startup).await.is_err());
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn startup_allows_a_known_subset_but_not_ambiguous_scope() -> Result<()> {
    let global = commands::global();
    let path = "/applications/999/commands";
    let mut subset = json!([global[0]]);
    subset[0]["contexts"] = json!([0]);
    subset[0].as_object_mut().unwrap().remove("dm_permission");
    let api = ApiMock::script([fail(403), Ok(subset.clone())]);
    assert_eq!(
        group(&api, Mode::Startup, path, &global, 999, None).await?,
        Verified::Existing
    );
    let api = ApiMock::script([Ok(global.clone()), Ok(subset.clone())]);
    assert!(
        group(&api, Mode::Explicit, path, &global, 999, None)
            .await
            .is_err()
    );
    let duplicated = json!([subset[0], subset[0]]);
    assert!(!compatible(&duplicated, &global, 999, None));
    subset[0]["contexts"] = Value::Null;
    assert!(!compatible(&subset, &global, 999, None));
    let mut wrong_receipt = commands::control();
    wrong_receipt[0]["guild_id"] = json!("2");
    assert!(
        run(&ApiMock::script([Ok(wrong_receipt)]), Mode::Startup)
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn missing_dm_context_can_only_be_used_as_a_verified_subset() -> Result<()> {
    let global = commands::global();
    let path = "/applications/999/commands";
    let mut actual = global.clone();
    let index = actual
        .as_array()
        .unwrap()
        .iter()
        .position(|v| v["name"] == "ds")
        .unwrap();
    actual[index]["contexts"] = json!([0]);
    actual[index]
        .as_object_mut()
        .unwrap()
        .remove("dm_permission");
    let api = || ApiMock::script([Ok(global.clone()), Ok(actual.clone())]);
    assert!(
        group(&api(), Mode::Explicit, path, &global, 999, None)
            .await
            .is_err()
    );
    assert_eq!(
        group(&api(), Mode::Startup, path, &global, 999, None).await?,
        Verified::Existing
    );
    actual[index]["contexts"] = json!([0, 0]);
    assert!(!compatible(&actual, &global, 999, None));
    actual[index]["contexts"] = json!([1, 0]);
    assert!(compatible(&actual, &global, 999, None) && complete(&actual, &global));
    Ok(())
}

/// 应用在后台允许“装给个人”时，Discord 给没写范围的命令补上 [0, 1]，不能因此启动不了。
#[tokio::test(flavor = "current_thread")]
async fn commands_of_an_app_that_users_may_install_are_accepted() {
    let mut actual = commands::control();
    actual[0]["integration_types"] = json!([0, 1]);
    let api = ApiMock::script([Ok(commands::control()), Ok(actual)]);
    assert!(run(&api, Mode::Startup).await.is_ok());
}

#[tokio::test(flavor = "current_thread")]
async fn stale_permissions_wrong_scope_and_changed_arguments_never_fall_back() {
    for (key, value) in [
        ("default_member_permissions", Value::Null),
        ("guild_id", json!("2")),
        ("application_id", json!("987")),
        ("contexts", json!([0, 1])),
        ("dm_permission", json!(true)),
        ("options", json!([{"name":"值","type":3}])),
        ("integration_types", json!([1])),
    ] {
        let mut actual = commands::control();
        actual[0][key] = value;
        let api = ApiMock::script([Ok(commands::control()), Ok(actual)]);
        assert!(run(&api, Mode::Startup).await.is_err(), "{key}");
    }
    let mut global = commands::global();
    global[0] = commands::control()[0].clone();
    assert!(!compatible(&global, &commands::global(), 999, None));
    let wanted = commands::global();
    for (key, value) in [("type", json!(99)), ("name", json!("值"))] {
        let mut changed = wanted.clone();
        let songs = changed.as_array_mut().unwrap().last_mut().unwrap();
        assert_eq!(songs["options"][0]["name"], "歌");
        songs["options"][0][key] = value;
        assert!(!compatible(&changed, &wanted, 999, None), "{key}");
    }
}
