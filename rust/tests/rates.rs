use dsbot::models::Usage;
use dsbot::pricing::Pricing;
use dsbot::quota::SlidingWindow;
use serde_json::json;

mod reference;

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

#[test]
fn rates_match_the_reference() {
    let data = reference::load("rates");
    let prices = reference::recompute(&data["prices"], |case| {
        let p: Pricing = serde_json::from_value(case["overrides"].clone()).unwrap();
        let usage: Usage = serde_json::from_value(case["usage"].clone()).unwrap();
        let tokens = reference::recompute(&case["tokens"], |row| {
            let ts = row[0].as_f64().unwrap();
            json!([ts, p.is_peak(ts), p.cost(&usage, ts)])
        });
        let tools = reference::recompute(&case["tools"], |row| {
            let calls = row[0].as_i64().unwrap();
            json!([calls, p.search_cost(calls), p.fetch_cost(calls)])
        });
        json!({"overrides": case["overrides"], "usage": usage, "tokens": tokens, "tools": tools})
    });
    let mut limiter = SlidingWindow::default();
    let events = reference::recompute(&data["events"], |step| {
        let (window, now) = (step["window"].as_f64(), step["now"].as_f64());
        let (window, now) = (window.unwrap(), now.unwrap());
        let Some(key) = step["key"].as_u64() else {
            limiter.prune(window, now);
            return step.clone();
        };
        let limit = step["limit"].as_u64().unwrap() as usize;
        let mut step = step.clone();
        step["allowed"] = json!(limiter.allow(key, limit, window, now));
        step
    });
    reference::settle("rates", json!({"prices": prices, "events": events}));
}
