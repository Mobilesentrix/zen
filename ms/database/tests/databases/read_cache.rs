//! The opt-in read cache end to end: kept across evaluations, reported in the trace, flushed.

use crate::support::*;
use serde_json::{json, Value};

const QUERY: &str = "SELECT sku FROM products WHERE site = {{site}} ORDER BY entity_id";

fn cache_status(result: &Value, node: &str) -> Value {
    result["trace"][node]["traceData"]["cache"]["status"].clone()
}

#[test]
#[ignore = "needs ms-test containers (MS_TEST_MYSQL_URL / MS_TEST_PG_URL)"]
fn kept_rows_answer_later_evaluations_and_the_trace_says_so() {
    let _ = NEEDS_DB;
    let dbs = databases(json!({}));
    let engine = engine_with(
        dbs.clone(),
        vec![(
            "d",
            graph(vec![
                db_node(
                    "cached",
                    json!({"query": QUERY, "outputPath": "cached", "cache": {"ttlSeconds": 10}}),
                ),
                db_node("plain", json!({"query": QUERY, "outputPath": "plain"})),
            ]),
        )],
    );

    let first = eval(&engine, "d", json!({"site": "us"})).unwrap();
    assert_eq!(cache_status(&first, "cached"), json!("miss"), "{first}");
    assert_eq!(
        first["trace"]["cached"]["traceData"]["cache"]["kept"],
        json!(true)
    );
    assert_eq!(
        first["trace"]["cached"]["traceData"]["cache"]["ttlSeconds"],
        json!(30),
        "a TTL under 30 s is raised to 30: {first}"
    );
    assert!(
        first["trace"]["plain"]["traceData"].get("cache").is_none(),
        "a step that did not opt in keeps today's trace: {first}"
    );
    assert!(
        first["result"]["cached"].get("cache").is_none(),
        "the cache outcome is trace only: {first}"
    );

    let second = eval(&engine, "d", json!({"site": "us"})).unwrap();
    assert_eq!(cache_status(&second, "cached"), json!("hit"), "{second}");
    assert_eq!(
        second["trace"]["cached"]["traceData"]["cache"]["scope"],
        json!("engine")
    );
    assert_eq!(second["result"]["cached"], first["result"]["cached"]);

    let other_site = eval(&engine, "d", json!({"site": "ca"})).unwrap();
    assert_eq!(cache_status(&other_site, "cached"), json!("miss"));

    let stats = dbs.read_cache_stats();
    assert_eq!(
        (stats.hits, stats.misses, stats.entries),
        (1, 2, 2),
        "{stats:?}"
    );
    assert_eq!(stats.bypasses, 3);

    // flushed by an alias of the connection
    assert_eq!(dbs.flush_read_cache(Some("starrocks")).unwrap(), 2);
    let after_flush = eval(&engine, "d", json!({"site": "us"})).unwrap();
    assert_eq!(cache_status(&after_flush, "cached"), json!("miss"));
    assert!(dbs.flush_read_cache(Some("no-such-instance")).is_err());
}

#[test]
#[ignore = "needs ms-test containers (MS_TEST_MYSQL_URL / MS_TEST_PG_URL)"]
fn writes_and_a_cache_turned_off_by_the_engine_bypass() {
    let _ = NEEDS_DB;
    let dbs = databases(json!({"readCache": {"maxBytes": 0}}));
    let engine = engine_with(
        dbs.clone(),
        vec![(
            "d",
            graph(vec![db_node(
                "cached",
                json!({"query": QUERY, "outputPath": "cached", "cache": {"ttlSeconds": 60}}),
            )]),
        )],
    );
    for _ in 0..2 {
        let r = eval(&engine, "d", json!({"site": "us"})).unwrap();
        assert_eq!(cache_status(&r, "cached"), json!("bypass"), "{r}");
    }
    assert_eq!(dbs.read_cache_stats().entries, 0);
}
