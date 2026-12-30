//! 每个请求预估一个输出 token，单价设为 1 美元，便于直接核对限额边界。

use dsbot::{
    config::AppConfig,
    engine::budget::{Budget, Call, Limits},
    llm::estimate_usage,
    models::{ChatMessage, Role, Usage},
    settings::{Context, Scope, Settings},
    store::{Store, usage::UsageRecord},
};
use serde_json::json;
use std::{future::pending, task::Waker};

type Test = Result<(), Box<dyn std::error::Error>>;

const LIMITS: Limits = Limits {
    guild: 10.,
    global: 10.,
    dm: 1.,
};
const CALL: Call<'static> = Call {
    guild_id: 42,
    channel_id: 7,
    kind: "mention",
    private: false,
    owner: false,
    hard: None,
};

fn config() -> AppConfig {
    let mut cfg = AppConfig::default();
    cfg.pricing.output = 1_000_000.;
    cfg.pricing.cache_hit = 0.;
    cfg.pricing.cache_miss = 0.;
    cfg.pricing.offpeak_factor = 1.;
    cfg
}

#[test]
fn global_limit_ignores_channel_and_guild_overrides() -> Test {
    let cfg = config();
    let mut settings = Settings::new(&cfg.defaults);
    settings.set(Scope::Global, "global_daily_budget_usd", &json!(1.5))?;
    settings.set(Scope::Guild(42), "global_daily_budget_usd", &json!(500))?;
    settings.set(Scope::Channel(7), "global_daily_budget_usd", &json!(900))?;
    settings.set(Scope::Guild(42), "daily_budget_usd", &json!(5))?;
    settings.set(Scope::Channel(7), "dm_daily_budget_usd", &json!(1))?;
    let limits = Limits::from_settings(
        &settings,
        Context {
            guild_id: Some(42),
            channel_id: Some(7),
            ..Default::default()
        },
    )?;
    assert_eq!(
        limits,
        Limits {
            guild: 5.,
            global: 1.5,
            dm: 1.
        }
    );
    Ok(())
}

#[test]
fn concurrent_mentions_share_guild_and_global_reservations() -> Test {
    for (same_guild, guild, global, expected) in [
        (true, 0.75, 10., 1),
        (false, 10., 0.75, 1),
        (true, 10., 10., 5),
    ] {
        let db = Store::in_memory()?;
        let cfg = config();
        let budget = Budget::new(&db, &cfg)?;
        let limits = Limits {
            guild,
            global,
            ..LIMITS
        };
        let mut holds = vec![];
        for i in 0..5 {
            let call = Call {
                guild_id: if same_guild { 42 } else { 42 + i },
                channel_id: 7 + i,
                ..CALL
            };
            if let Some(hold) = budget.clone().reserve(call, limits, &[], Some(2), 0.)? {
                holds.push(hold);
            }
        }
        assert_eq!(holds.len(), expected);
        assert!(db.spend_by_guild(&budget.day(0.)?)?.is_empty());
        for hold in holds {
            let paid = hold.settle(
                Usage {
                    output: 1,
                    ..Default::default()
                },
                "pending",
                1.,
            )?;
            db.set_outcome(paid.row, "reply")?;
        }
        let stats = db.day_stats(&budget.day(1.)?, None, None)?;
        assert_eq!(stats.cost, expected as f64);
        assert_eq!(stats.outcomes["reply"], expected as u64);
    }
    Ok(())
}

#[test]
fn cancellation_and_unbilled_error_free_the_reservation() -> Test {
    let db = Store::in_memory()?;
    let cfg = config();
    let budget = Budget::new(&db, &cfg)?;
    let limits = Limits {
        guild: 0.5,
        ..LIMITS
    };
    let reserve = || budget.reserve(CALL, limits, &[], Some(2), 0.);
    let hold = reserve()?.unwrap();
    let mut future = Box::pin(async move {
        pending::<()>().await;
        hold.timeout(1.)
    });
    let mut cx = std::task::Context::from_waker(Waker::noop());
    assert!(future.as_mut().poll(&mut cx).is_pending());
    assert!(reserve()?.is_none());
    drop(future);
    assert_eq!(db.day_stats(&budget.day(0.)?, None, None)?.calls, 0);
    let failed = reserve()?.unwrap().fail(None, 1.)?;
    assert_eq!(failed.cost, 0.);
    assert!(reserve()?.is_some());
    let stats = db.day_stats(&budget.day(1.)?, None, None)?;
    assert_eq!(
        (stats.calls, stats.cost, stats.outcomes["error"]),
        (1, 0., 1)
    );
    Ok(())
}

#[test]
fn timeout_on_empty_retry_is_estimated_once_and_stops_new_requests() -> Test {
    let db = Store::in_memory()?;
    let mut cfg = config();
    cfg.pricing.cache_hit = 0.875;
    cfg.pricing.cache_miss = 1.25;
    let budget = Budget::new(&db, &cfg)?;
    let messages = [
        ChatMessage::new(Role::System, "系统"),
        ChatMessage::new(Role::User, "提问"),
        ChatMessage::new(Role::Assistant, "原文"),
        ChatMessage::new(Role::User, "下一轮"),
    ];
    let limits = Limits {
        guild: 1.1,
        ..LIMITS
    };
    let reserve = || budget.reserve(CALL, limits, &messages, Some(2), 0.);
    let empty = reserve()?.unwrap().settle(
        Usage {
            output: 1,
            ..Default::default()
        },
        "pending",
        1.,
    )?;
    db.set_outcome(empty.row, "empty")?;
    let failed = reserve()?.unwrap().timeout(2.)?;
    let guess = estimate_usage(&messages, Some(2));
    assert_eq!(failed.cost, cfg.pricing.cost(&guess, 2.));
    assert!(guess.hit > 0 && guess.miss > 0);
    let stats = db.day_stats(&budget.day(2.)?, None, None)?;
    assert_eq!(
        (
            stats.calls,
            stats.cost,
            stats.outcomes["error"],
            stats.outcomes["empty"]
        ),
        (2, empty.cost + failed.cost, 1, 1)
    );
    assert_eq!(stats.hit_rate, None);
    assert!(reserve()?.is_none());
    assert_eq!(db.count_usage(&budget.day(2.)?, 42, "mention")?, 2);
    Ok(())
}

#[test]
fn private_allowance_and_owner_exemption_are_scoped_to_the_correct_calls() -> Test {
    let cfg = config();
    let db = Store::in_memory()?;
    let budget = Budget::new(&db, &cfg)?;
    let dm = Call {
        private: true,
        ..CALL
    };
    let owner = Call { owner: true, ..dm };
    let reserve = |call| budget.reserve(call, LIMITS, &[], Some(2), 0.);
    let held = reserve(dm)?.unwrap();
    assert!(reserve(dm)?.is_none());
    assert!(
        reserve(Call {
            channel_id: 8,
            ..dm
        })?
        .is_some()
    );
    let billed = held.fail(
        Some(Usage {
            output: 1,
            ..Default::default()
        }),
        1.,
    )?;
    assert_eq!(billed.cost, 1.);
    assert!(budget.dm_over(dm.channel_id, LIMITS, 1.)?);
    assert!(reserve(dm)?.is_none());
    assert!(reserve(owner)?.is_some());
    assert!(
        reserve(Call {
            kind: "proactive",
            ..owner
        })?
        .is_none()
    );
    assert!(
        reserve(Call {
            kind: "bubble",
            ..owner
        })?
        .is_none()
    );
    // 陌生人连发没见过的表情，也算他自己的私信额度。
    for (kind, owner, fits) in [
        ("emoji", false, false),
        ("emoji", true, true),
        ("review", false, true),
    ] {
        let call = Call { kind, owner, ..dm };
        assert_eq!(reserve(call)?.is_some(), fits, "{kind} {owner}");
    }
    let limits = Limits {
        guild: 1.,
        dm: 5.,
        ..LIMITS
    };
    let reserve = |call| budget.reserve(call, limits, &[], Some(2), 1.);
    assert_eq!(budget.over(42, limits, 1.)?, (true, false));
    assert!(reserve(dm)?.is_none());
    assert!(
        reserve(Call {
            hard: Some(false),
            ..owner
        })?
        .is_none()
    );
    assert!(reserve(CALL)?.is_some());
    assert!(
        reserve(Call {
            kind: "summary",
            hard: Some(true),
            ..CALL
        })?
        .is_some()
    );
    reserve(owner)?.unwrap().timeout(2.)?;
    assert_eq!(budget.over(42, limits, 2.)?, (true, true));
    assert!(reserve(owner)?.is_none());
    assert!(reserve(CALL)?.is_none());
    Ok(())
}

#[test]
fn midnight_retains_pending_and_prices_by_completion_time() -> Test {
    let mut cfg = config();
    cfg.bot.timezone = "Asia/Taipei".into();
    cfg.pricing.offpeak_factor = 0.5;
    let db = Store::in_memory()?;
    let budget = Budget::new(&db, &cfg)?;
    // UTC 周四 15:59 预留，周五 01:00 结算。台北日期已更换，价格进入高峰。
    let start = 16. * 3600. - 1.;
    let finish = 25. * 3600.;
    assert_eq!(budget.day(start)?, "1970-01-01");
    assert_eq!(budget.day(finish)?, "1970-01-02");
    let limits = Limits {
        global: 0.5,
        ..LIMITS
    };
    let held = budget.reserve(CALL, limits, &[], Some(2), start)?.unwrap();
    let other = Call {
        guild_id: 9,
        ..CALL
    };
    assert!(
        budget
            .reserve(other, limits, &[], Some(2), finish)?
            .is_none()
    );
    assert_eq!(budget.over(42, limits, finish)?, (false, false));
    let receipt = held.timeout(finish)?;
    assert_eq!(receipt.cost, 1.);
    assert_eq!(db.day_stats("1970-01-01", None, None)?.calls, 0);
    assert_eq!(db.day_stats("1970-01-02", None, None)?.cost, 1.);
    assert_eq!(budget.over(9, limits, finish)?, (true, true));
    let more = Limits {
        global: 0.75,
        ..LIMITS
    };
    assert_eq!(budget.over(42, more, finish)?, (true, false));
    assert_eq!(
        Budget::new(&db, &cfg)?.over(42, more, finish)?,
        (true, false)
    );
    Ok(())
}

#[test]
fn new_ledger_restores_spend_and_rechecks_tool_charges() -> Test {
    let cfg = config();
    let db = Store::in_memory()?;
    let record = UsageRecord {
        guild_id: 42,
        channel_id: 7,
        day: "1970-01-01",
        kind: "link",
        outcome: "ok",
        cost: 1.,
        ..Default::default()
    };
    db.record_usage(&record)?;
    let budget = Budget::new(&db, &cfg)?;
    let limits = Limits {
        guild: 1.,
        ..LIMITS
    };
    assert_eq!(budget.over(42, limits, 0.)?, (true, false));
    db.record_usage(&record)?;
    assert_eq!(budget.over(42, limits, 0.)?, (true, true));
    assert!(budget.reserve(CALL, limits, &[], Some(2), 0.)?.is_none());
    assert_eq!(budget.over(42, limits, 86400.)?, (false, false));
    Ok(())
}

#[test]
fn failed_insert_leaves_no_phantom_reservation_or_duplicate_bill() -> Test {
    let cfg = config();
    let db = Store::in_memory()?;
    let budget = Budget::new(&db, &cfg)?;
    let reserve = || {
        budget.reserve(
            CALL,
            Limits {
                guild: 0.5,
                ..LIMITS
            },
            &[],
            Some(2),
            0.,
        )
    };
    db.connection().execute_batch(
        "CREATE TRIGGER fail_charge BEFORE INSERT ON usage BEGIN SELECT RAISE(ABORT,'test'); END",
    )?;
    assert!(reserve()?.unwrap().timeout(0.).is_err());
    db.connection().execute_batch("DROP TRIGGER fail_charge")?;
    reserve()?.unwrap().timeout(0.)?;
    assert_eq!(db.day_stats(&budget.day(0.)?, None, None)?.calls, 1);
    Ok(())
}
