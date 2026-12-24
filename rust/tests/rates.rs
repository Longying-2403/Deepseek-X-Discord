use dsbot::models::Usage;
use dsbot::pricing::Pricing;
use dsbot::quota::SlidingWindow;
use serde::Deserialize;

#[test]
fn peak_and_offpeak() {
    let pricing = Pricing::default();
    let tuesday = 1_791_253_800.0; // 2026-10-06 02:30 UTC
    let sunday = tuesday + 5.0 * 86_400.0;
    assert!(pricing.is_peak(tuesday));
    assert!(!pricing.is_peak(tuesday + 3.0 * 3600.0));
    assert!(!pricing.is_peak(sunday));
    assert!(pricing.is_peak(-86400.0 + 3600.0)); // 1969-12-31 01:00 UTC
    let usage = Usage {
        prompt_tokens: 30000,
        hit: 28500,
        miss: 1500,
        output: 300,
        ..Usage::default()
    };
    let peak = (28500.0 * 0.006 + 1500.0 * 0.30 + 300.0 * 1.20) / 1e6;
    assert_eq!(pricing.cost(&usage, tuesday), peak);
    assert_eq!(pricing.cost(&usage, sunday), peak / 2.0);
    assert_eq!(pricing.search_cost(-1), 0.0);
    assert_eq!(pricing.fetch_cost(1000_u64), 0.75);
}

#[derive(Deserialize)]
struct RateCases {
    overrides: Pricing,
    usage: Usage,
    tokens: Vec<(f64, bool, f64)>,
    tools: Vec<(i64, f64, f64)>,
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Step {
    Allow {
        key: u64,
        limit: usize,
        window: f64,
        now: f64,
        allowed: bool,
    },
    Prune {
        window: f64,
        now: f64,
    },
}

#[derive(Deserialize)]
struct Cases {
    prices: Vec<RateCases>,
    events: Vec<Step>,
}

#[test]
fn compare_with_python() {
    let Some(path) = std::env::var_os("DSBOT_RATES_CASES") else {
        return;
    };
    let data = std::fs::read_to_string(path).unwrap();
    let cases: Cases = serde_json::from_str(&data).unwrap();
    assert!(!cases.prices.is_empty() && !cases.events.is_empty());
    let mut checked = cases.events.len();
    for case in cases.prices {
        let p = case.overrides;
        assert!(!case.tokens.is_empty() && !case.tools.is_empty());
        checked += case.tokens.len() + case.tools.len();
        for (ts, peak, cost) in case.tokens {
            assert_eq!(p.is_peak(ts), peak, "时间 {ts}");
            assert_eq!(p.cost(&case.usage, ts), cost, "时间 {ts}");
        }
        for (calls, search, fetch) in case.tools {
            assert_eq!(p.search_cost(calls), search);
            assert_eq!(p.fetch_cost(calls), fetch);
        }
    }
    let mut limiter = SlidingWindow::default();
    for step in cases.events {
        match step {
            Step::Allow {
                key,
                limit,
                window,
                now,
                allowed,
            } => {
                assert_eq!(
                    limiter.allow(key, limit, window, now),
                    allowed,
                    "用户 {key} 时间 {now}"
                );
            }
            Step::Prune { window, now } => limiter.prune(window, now),
        }
    }
    println!("{checked} 条限速及计价样例一致");
}
