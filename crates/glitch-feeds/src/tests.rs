use super::*;
use crate::coverage::{ArchiveEvidence, date};

pub(crate) const REGISTRY: &str = r#"
[[feeds]]
id = "base"
source = "fixture"
venue = "test"
instrument = "BTC"
dataset = "candles"
interval_minutes = 5
timezone = "UTC"
start = "2024-01-01"
session = [{ weekdays = [4], open_minute = 0, close_minute = 20 }]
archive = "base.json"
format = "timestamp_rows"
fetcher = "noop"

[[feeds]]
id = "derived"
source = "fixture"
venue = "test"
instrument = "BTC"
dataset = "candles"
interval_minutes = 10
timezone = "UTC"
start = "2024-01-01"
session = [{ weekdays = [4], open_minute = 0, close_minute = 20 }]
parent = "base"
"#;

const CALENDAR: &str = r#"
[calendars.venue-hours]
start = "2024-03-08"
end_exclusive = "2024-03-13"
sessions = [
    { open = "2024-03-08T14:30:00Z", close = "2024-03-08T14:50:00Z" },
    { open = "2024-03-11T13:30:00Z", close = "2024-03-11T13:45:00Z" },
]
"#;

fn calendar_registry() -> String {
    format!(
        "{CALENDAR}{}",
        REGISTRY.replace("2024-01-01", "2024-03-08").replace(
            "session = [{ weekdays = [4], open_minute = 0, close_minute = 20 }]",
            r#"calendar = "venue-hours""#
        )
    )
}

#[test]
fn calendar_coverage_uses_dated_sessions() -> Result<()> {
    let registry = Registry::parse(&calendar_registry())?;
    let friday = date("2024-03-08")? + 14 * 60 + 30;
    let monday = date("2024-03-11")? + 13 * 60 + 30;
    let root = tempfile::tempdir()?;
    let api = Api {
        registry,
        root: root.path().to_path_buf(),
        queue: Queue::new(Connection::open_in_memory()?)?,
        min_free_bytes: 0,
        markets: None,
        live_sources: None,
        news: None,
    };
    let get = |id, period| {
        api.respond(
            &format!("GET /api/feeds/{id}?period={period} HTTP/1.1\r\nHost: 127.0.0.1:8080"),
            b"",
            "127.0.0.1:8080",
        )
    };
    let period = "2024-03-08..2024-03-12";
    let (status, base) = get("base", period);
    assert_eq!(status, 200);
    let expected = serde_json::json!([
        friday,
        friday + 5,
        friday + 10,
        friday + 15,
        monday,
        monday + 5,
        monday + 10
    ]);
    assert_eq!(base.pointer("/buckets/expected"), Some(&expected));
    assert_eq!(base.pointer("/buckets/gaps"), Some(&expected));
    let (status, derived) = get("derived", period);
    assert_eq!(status, 200);
    assert_eq!(
        derived.pointer("/buckets/expected"),
        Some(&serde_json::json!([friday, friday + 10, monday]))
    );
    let (status, expired) = get("base", "2024-03-12..2024-03-13");
    assert_eq!(status, 200);
    assert_eq!(expired.get("status"), Some(&serde_json::json!("failed")));
    assert!(expired.get("expected_count").is_none());

    let feed = api.registry.0.get("base").ok_or("missing base feed")?;
    assert!(feed.scheduled_bucket((monday + 15) * 60_000)?.is_some());
    assert!(
        feed.scheduled_bucket(date("2024-03-12")? * 60_000 + 60 * 60_000)?
            .is_none()
    );
    Ok(())
}

#[test]
fn calendar_configuration_rejects_ambiguous_or_invalid_sessions() {
    let registry = calendar_registry();
    let unknown = registry.replace(r#"calendar = "venue-hours""#, r#"calendar = "missing""#);
    assert!(
        Registry::parse(&unknown)
            .err()
            .is_some_and(|error| error.to_string().contains("missing"))
    );
    assert!(Registry::parse(&registry.replacen(r#"calendar = "venue-hours""#, "", 1)).is_err());
    let conflicting = registry.replacen(
        "archive =",
        "session = [{ weekdays = [1], open_minute = 0, close_minute = 20 }]\narchive =",
        1,
    );
    assert!(Registry::parse(&conflicting).is_err());
    let overlap = registry.replace("2024-03-11T13:30:00Z", "2024-03-08T14:35:00Z");
    assert!(Registry::parse(&overlap).is_err());
    let out_of_bounds = registry.replace("2024-03-08T14:30:00Z", "2024-03-07T14:30:00Z");
    assert!(Registry::parse(&out_of_bounds).is_err());
    let off_minute = registry.replace("14:30:00Z", "14:30:01Z");
    assert!(Registry::parse(&off_minute).is_err());
}

#[test]
fn month_edges_sessions_and_derived_gaps() -> Result<()> {
    let registry = Registry::parse(REGISTRY)?;
    let period = Period::parse("2024-02")?;
    let (start, end) = period.bounds();
    let buckets = registry
        .coverage("base", period, i64::MAX, |_| {
            Ok(ArchiveEvidence {
                buckets: [start - 5, start, start + 5, start + 10, end].into(),
                latest_timestamp_ms: None,
            })
        })?
        .buckets;
    assert_eq!(buckets.expected.len(), 20);
    assert_eq!(buckets.covered, [start, start + 5, start + 10]);
    assert_eq!(buckets.gaps.first(), Some(&(start + 15)));
    let derived = registry
        .coverage("derived", period, i64::MAX, |_| {
            Ok(ArchiveEvidence {
                buckets: [start, start + 5, start + 10].into(),
                latest_timestamp_ms: None,
            })
        })?
        .buckets;
    assert_eq!(derived.expected.len(), 10);
    assert_eq!(derived.covered, [start]);
    assert_eq!(derived.gaps.first(), Some(&(start + 10)));
    assert_eq!(date("2024-03-01")? - start, 29 * 1440);
    assert!(date("2023-02-29").is_err());
    Ok(())
}

#[test]
fn jobs_enforce_transitions_and_deduplicate() -> Result<()> {
    let queue = Queue::new(Connection::open_in_memory()?)?;
    let period = Period::parse("2024-02")?;
    let first = queue.enqueue("base", period, 2)?;
    assert_eq!(queue.enqueue("base", period, 2)?, first);
    assert!(queue.progress(first, 1).is_err());
    assert_eq!(queue.claim()?.map(|job| job.id), Some(first));
    assert_eq!(queue.enqueue("base", period, 2)?, first);
    queue.progress(first, 1)?;
    assert!(queue.progress(first, 0).is_err());
    assert!(queue.progress(first, 3).is_err());
    queue.finish(first, Some("fixture failure"), false)?;
    let job = queue.list()?.pop().ok_or("missing job")?;
    assert_eq!(
        (job.state.as_str(), job.buckets_done, job.error.as_deref()),
        ("failed", 1, Some("fixture failure"))
    );
    assert_ne!(queue.enqueue("base", period, 2)?, first);
    Ok(())
}

#[test]
fn requests_reject_cross_origin_and_unknown_fields() -> Result<()> {
    let registry = Registry::parse(REGISTRY)?;
    let queue = Queue::new(Connection::open_in_memory()?)?;
    let api = Api {
        registry,
        root: PathBuf::new(),
        queue,
        min_free_bytes: 0,
        markets: None,
        live_sources: None,
        news: None,
    };
    let request = |origin: &str, body: &str| {
        let header = format!(
            "POST /api/feeds/base/sync HTTP/1.1\r\nHost: 127.0.0.1:8080\r\nOrigin: {origin}\r\nContent-Type: application/json\r\nContent-Length: {}",
            body.len()
        );
        api.respond(&header, body.as_bytes(), "127.0.0.1:8080").0
    };
    assert_eq!(
        request("http://attacker.example", r#"{"period":"2024-02"}"#),
        403
    );
    assert_eq!(
        request(
            "http://127.0.0.1:8080",
            r#"{"period":"2024-02","path":"bad"}"#
        ),
        400
    );
    let body = br#"{"period":"2024-02"}"#;
    let valid = format!(
        "HTTP/1.1\r\nHost: 127.0.0.1:8080\r\nOrigin: http://127.0.0.1:8080\r\nContent-Type: application/json\r\nContent-Length: {}",
        body.len()
    );
    let sync = |id: &str, headers: &str| {
        let header = format!("POST /api/feeds/{id}/sync {headers}");
        api.respond(&header, body, "127.0.0.1:8080").0
    };
    assert_eq!(sync("unknown", &valid), 404);
    assert_eq!(sync("derived", &valid), 409);
    assert_eq!(
        sync(
            "base",
            &valid.replacen("Host: 127.0.0.1:8080", "Host: attacker.example", 1)
        ),
        403
    );
    assert_eq!(
        sync("base", &format!("{valid}\r\nhost: attacker.example")),
        400
    );
    assert_eq!(
        sync("base", &format!("{valid}\r\nTransfer-Encoding: chunked")),
        400
    );
    assert!(api.queue.list()?.is_empty());
    assert_eq!(
        request("http://127.0.0.1:8080", r#"{"period":"2024-02"}"#),
        202
    );
    assert_eq!(
        request("http://127.0.0.1:8080", r#"{"period":"2024-02"}"#),
        202
    );
    assert_eq!(api.queue.list()?.len(), 1);
    Ok(())
}

#[test]
fn api_reads_archive_and_noop_cannot_create_coverage() -> Result<()> {
    let registry = Registry::parse(REGISTRY)?;
    let queue = Queue::new(Connection::open_in_memory()?)?;
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures");
    let api = Api {
        registry,
        root,
        queue,
        min_free_bytes: 0,
        markets: None,
        live_sources: None,
        news: None,
    };
    let get = |path| {
        api.respond(
            &format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:8080"),
            b"",
            "127.0.0.1:8080",
        )
    };
    let detail = "/api/feeds/derived?period=2024-02";
    let (code, before) = get(detail);
    assert_eq!(code, 200);
    assert_eq!(before.get("covered_count"), Some(&serde_json::json!(1)));
    let (code, filtered) = get("/api/feeds?venue=other&period=2024-02");
    assert_eq!(code, 200);
    assert_eq!(filtered.get("feeds"), Some(&serde_json::json!([])));
    assert_eq!(get("/api/feeds?period=2024-02&period=2024-03").0, 400);

    let period = Period::parse("2024-02")?;
    let id = api.queue.enqueue("base", period, 20)?;
    assert!(api.run_next()?);
    let first = api.queue.list()?.pop().ok_or("missing job")?;
    assert_eq!(
        (first.id, first.state.as_str(), first.buckets_done),
        (id, "done", 20)
    );
    let after = get(detail).1;
    assert_eq!(after.get("buckets"), before.get("buckets"));
    assert_eq!(after.get("last_bucket_end"), before.get("last_bucket_end"));
    let (code, health) = get("/api/health");
    assert_eq!((code, health), (200, serde_json::json!({"feeds": []})));
    assert_eq!(before.get("follow_state"), Some(&serde_json::json!("n/a")));
    assert_eq!(
        before.get("last_bucket_end"),
        Some(&serde_json::json!(1706746200000i64))
    );
    assert_eq!(
        before.get("ingest_latency_p95_ms"),
        Some(&serde_json::Value::Null)
    );
    Ok(())
}

#[test]
fn committed_registry_parses() -> Result<()> {
    let registry = Registry::parse(include_str!("../../../config/data-feeds.toml"))?;
    for feed in registry.0.values() {
        let expected = if feed.id.starts_with("hl-xyz-") {
            "rwa"
        } else {
            "crypto"
        };
        assert_eq!(
            serde_json::json!(feed)
                .get("class")
                .and_then(serde_json::Value::as_str),
            Some(expected),
            "{}",
            feed.id
        );
    }
    let invalid = include_str!("../../../config/data-feeds.toml")
        .replace("class = \"rwa\"", "class = \"other\"");
    assert!(Registry::parse(&invalid).is_err());
    assert!(registry.0.contains_key("hl-btc-1h"));
    Ok(())
}

#[test]
fn fetched_window_metrics_are_durable_and_report_measured_values() -> Result<()> {
    use crate::freshness::FetchedWindow;

    let registry = Registry::parse(REGISTRY)?;
    let queue = Queue::new(Connection::open_in_memory()?)?;
    let period = Period::parse("2024-02")?;
    let (start, _) = period.bounds();
    queue.enqueue("base", period, 20)?;
    let job = queue.claim()?.ok_or("missing job")?;
    let end = start + 5;
    let window = FetchedWindow {
        start,
        end,
        retrieved_at_ms: end * 60_000 + 2200,
        source_rtt_ms: 77,
        last_candle_end_ms: None,
    };
    queue.record_window(&job, 5, window)?;
    queue.progress(job.id, 20)?;
    queue.finish(job.id, None, false)?;
    assert!(queue.record_window(&job, 5, window).is_err());
    let api = Api {
        registry,
        root: PathBuf::new(),
        queue,
        min_free_bytes: 0,
        markets: None,
        live_sources: None,
        news: None,
    };
    let (code, body) = api.respond(
        "GET /api/feeds/base?period=2024-02 HTTP/1.1\r\nHost: 127.0.0.1:8080",
        b"",
        "127.0.0.1:8080",
    );
    assert_eq!(code, 200);
    assert_eq!(
        body.get("follow_state"),
        Some(&serde_json::json!("not following"))
    );
    assert_eq!(
        body.get("last_bucket_end"),
        Some(&serde_json::json!(end * 60_000))
    );
    assert_eq!(
        body.get("ingest_latency_p50_ms"),
        Some(&serde_json::json!(2200))
    );
    assert_eq!(body.get("source_rtt_ms"), Some(&serde_json::json!(77)));
    Ok(())
}

#[test]
fn feed_detail_exposes_measured_history_independent_of_coverage_period() -> Result<()> {
    use crate::freshness::FetchedWindow;
    use std::time::{SystemTime, UNIX_EPOCH};

    let registry = Registry::parse(REGISTRY)?;
    let queue = Queue::new(Connection::open_in_memory()?)?;
    let period = Period::parse("2024-02")?;
    let (start, _) = period.bounds();
    queue.enqueue("base", period, 1)?;
    let job = queue.claim()?.ok_or("missing job")?;
    let retrieved_at_ms =
        i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis())? - 60_000;
    queue.record_window(
        &job,
        5,
        FetchedWindow {
            start,
            end: start + 5,
            retrieved_at_ms,
            source_rtt_ms: 77,
            last_candle_end_ms: None,
        },
    )?;
    let api = Api {
        registry,
        root: PathBuf::new(),
        queue,
        min_free_bytes: 0,
        markets: None,
        live_sources: None,
        news: None,
    };
    let get = |path| {
        api.respond(
            &format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:8080"),
            b"",
            "127.0.0.1:8080",
        )
    };
    let (code, body) = get("/api/feeds/base?period=2024-03");
    assert_eq!(code, 200);
    let Some([retrieval, response]) = body
        .get("history")
        .and_then(serde_json::Value::as_array)
        .map(Vec::as_slice)
    else {
        return Err("expected one retrieval and one age-only history sample".into());
    };
    assert_eq!(
        retrieval,
        &serde_json::json!({
            "at_ms": retrieved_at_ms,
            "ingest_latency_ms": retrieved_at_ms - (start + 5) * 60_000,
            "data_age_seconds": (retrieved_at_ms - (start + 5) * 60_000) / 1000,
        })
    );
    assert_eq!(
        response.get("ingest_latency_ms"),
        Some(&serde_json::Value::Null)
    );
    let (code, list) = get("/api/feeds?period=2024-03");
    assert_eq!(code, 200);
    let feeds = list
        .get("feeds")
        .and_then(serde_json::Value::as_array)
        .ok_or("missing feeds")?;
    assert!(!feeds.is_empty());
    assert!(feeds.iter().all(|feed| feed.get("history").is_none()));
    Ok(())
}

#[test]
fn serve_options_require_numeric_loopback_or_tailnet() -> Result<()> {
    use crate::ServeOptions;
    for bind in [
        "127.0.0.1:8080",
        "[::1]:8080",
        "100.64.0.1:8080",
        "100.127.255.255:8080",
        "[fd7a:115c:a1e0::1]:8080",
    ] {
        assert!(ServeOptions::parse([bind.into()]).is_ok(), "{bind}");
    }
    for bind in [
        "localhost:8080",
        "100.63.255.255:8080",
        "100.128.0.0:8080",
        "[fd7a:115c:a1e1::1]:8080",
        "192.168.1.1:8080",
        "0.0.0.0:8080",
        "[::]:8080",
    ] {
        assert!(ServeOptions::parse([bind.into()]).is_err(), "{bind}");
    }
    let wildcard = [
        "0.0.0.0:8080",
        "--allow-wildcard",
        "--allowed-host",
        "glitch.droak.sh",
    ];
    assert!(ServeOptions::parse(wildcard.map(str::to_owned)).is_err());

    let directory = tempfile::tempdir()?;
    let token_path = directory.path().join("proxy-token");
    let with_token = || {
        ServeOptions::parse(wildcard.map(str::to_owned).into_iter().chain([
            "--proxy-token-file".into(),
            token_path.display().to_string(),
        ]))
    };
    assert!(with_token().is_err());
    fs::write(&token_path, "invalid")?;
    assert!(with_token().is_err());
    fs::write(&token_path, format!("{}\n", "a".repeat(64)))?;
    assert!(with_token().is_ok());
    assert!(
        ServeOptions::parse(["--allowed-host".into(), "https://glitch.droak.sh".into()]).is_err()
    );
    Ok(())
}

const COINBASE_REGISTRY: &str = r#"
[[feeds]]
id = "cb-test"
venue = "coinbase"
source = "coinbase-exchange"
instrument = "BTC-USD"
dataset = "candles"
interval_minutes = 1
timezone = "UTC"
start = "2024-02-29"
fetcher = "coinbase_candles"
byte_budget = 4194304
"#;

#[test]
fn coinbase_runner_resumes_and_counts_empty_windows_without_inventing_candles() -> Result<()> {
    use glitch_collect::{Error, coinbase::PageResponse};

    let root = tempfile::tempdir()?;
    let registry = Registry::parse(COINBASE_REGISTRY)?;
    let api = Api {
        registry,
        root: root.path().into(),
        queue: Queue::new(Connection::open_in_memory()?)?,
        min_free_bytes: 0,
        markets: None,
        live_sources: None,
        news: None,
    };
    let period = Period::parse("2024-02")?;
    let empty = include_bytes!("../../glitch-collect/tests/fixtures/coinbase/empty.json");
    let archived_end = u64::try_from(period.bounds().1)? * 60_000;
    let mut attempts = 0;
    let body = br#"{"period":"2024-02"}"#;
    let (status_code, _) = api.respond(
        &format!("POST /api/feeds/cb-test/sync HTTP/1.1\r\nHost: localhost\r\nOrigin: http://localhost\r\nContent-Type: application/json\r\nContent-Length: {}", body.len()),
        body,
        "localhost",
    );
    assert_eq!(status_code, 202);
    api.run_next_with(|_| {
        attempts += 1;
        if attempts == 2 {
            return Err(Error::RateLimited);
        }
        Ok(PageResponse {
            received_ms: archived_end + 5_000,
            round_trip_ms: 17,
            bytes: empty.to_vec(),
        })
    })?;
    assert_eq!(attempts, 2);
    let status = || {
        api.respond(
            "GET /api/feeds/cb-test?period=2024-02 HTTP/1.1\r\nHost: localhost",
            b"",
            "localhost",
        )
        .1
    };
    let first = status();
    assert_eq!(first.get("status"), Some(&serde_json::json!("failed")));
    assert_eq!(first.get("covered_count"), Some(&serde_json::json!(300)));
    assert_eq!(first.get("last_bucket_end"), Some(&serde_json::json!(null)));
    assert_eq!(
        first.pointer("/jobs/0/buckets_done"),
        Some(&serde_json::json!(300))
    );

    api.queue.enqueue("cb-test", period, 1440)?;
    attempts = 0;
    api.run_next_with(|_| {
        attempts += 1;
        Ok(PageResponse {
            received_ms: archived_end + 5_000,
            round_trip_ms: 17,
            bytes: empty.to_vec(),
        })
    })?;
    assert_eq!(attempts, 4);
    let done = status();
    assert_eq!(done.get("status"), Some(&serde_json::json!("complete")));
    assert_eq!(done.get("covered_count"), Some(&serde_json::json!(1440)));
    assert_eq!(done.get("last_bucket_end"), Some(&serde_json::json!(null)));
    assert_eq!(done.get("source_rtt_ms"), Some(&serde_json::json!(17)));

    api.queue.enqueue("cb-test", period, 1440)?;
    api.run_next_with(|_| Err(Error::BudgetExhausted))?;
    assert_eq!(
        status().pointer("/jobs/0/state"),
        Some(&serde_json::json!("done"))
    );
    assert_eq!(api.queue.windows("cb-test")?.len(), 5);
    Ok(())
}

#[test]
fn coinbase_runner_rejects_bad_rows_and_enforces_storage_limits() -> Result<()> {
    use glitch_collect::coinbase::PageResponse;

    for (floor, budget, fixture, expected_error) in [
        (u64::MAX, 4194304, "[]", "below the declared floor"),
        (0, 1, "[]", "remaining archive byte budget"),
        (
            0,
            4194304,
            include_str!("../../glitch-collect/tests/fixtures/coinbase/malformed.json"),
            "was quarantined",
        ),
    ] {
        let root = tempfile::tempdir()?;
        let registry = Registry::parse(&COINBASE_REGISTRY.replace("4194304", &budget.to_string()))?;
        let database = root.path().join("jobs.sqlite3");
        let api = Api {
            registry,
            root: root.path().into(),
            queue: Queue::new(Connection::open(&database)?)?,
            min_free_bytes: floor,
            markets: None,
            live_sources: None,
            news: None,
        };
        let period = Period::parse("2024-02")?;
        api.queue.enqueue("cb-test", period, 1440)?;
        let mut requests = 0;
        api.run_next_with(|page| {
            requests += 1;
            Ok(PageResponse {
                received_ms: page.window().end * 1_000,
                round_trip_ms: 20,
                bytes: fixture.as_bytes().to_vec(),
            })
        })?;
        let job = api.queue.list()?.pop().ok_or("missing job")?;
        assert_eq!(job.state, "failed");
        assert_eq!(job.buckets_done, 0);
        assert!(
            job.error
                .as_deref()
                .is_some_and(|error| error.contains(expected_error))
        );
        let api = Api {
            queue: Queue::new(Connection::open(&database)?)?,
            ..api
        };
        let detail = |month| {
            api.respond(
                &format!("GET /api/feeds/cb-test?period={month} HTTP/1.1\r\nHost: localhost"),
                b"",
                "localhost",
            )
            .1
        };
        let matching = detail("2024-02");
        let reasons = matching
            .get("quarantine_reasons")
            .and_then(serde_json::Value::as_array)
            .ok_or("missing quarantine reasons")?;
        if expected_error == "was quarantined" {
            assert_eq!(reasons, &[serde_json::json!(job.error)]);
        } else {
            assert!(reasons.is_empty());
        }
        assert_eq!(
            detail("2024-02-01..2024-02-29").get("quarantine_reasons"),
            matching.get("quarantine_reasons"),
        );
        assert_eq!(
            detail("2024-03").get("quarantine_reasons"),
            Some(&serde_json::json!([]))
        );
        assert!(api.queue.windows("cb-test")?.is_empty());
        assert_eq!(requests, usize::from(floor == 0));
    }
    Ok(())
}

#[test]
fn same_feed_months_do_not_run_concurrently() -> Result<()> {
    let queue = Queue::new(Connection::open_in_memory()?)?;
    let january = Period::parse("2024-01")?;
    let february = Period::parse("2024-02")?;
    let first = queue.enqueue("coinbase", january, 1)?;
    let second = queue.enqueue("coinbase", february, 1)?;
    let other = queue.enqueue("other", january, 1)?;
    assert_eq!(queue.claim()?.map(|job| job.id), Some(first));
    assert_eq!(queue.claim()?.map(|job| job.id), Some(other));
    assert!(queue.claim()?.is_none());
    queue.finish(first, Some("interrupted"), false)?;
    assert_eq!(queue.claim()?.map(|job| job.id), Some(second));
    Ok(())
}

#[test]
fn coinbase_stale_uses_the_most_recent_completed_day() {
    use crate::{coinbase::stale, coverage::DAY, freshness::MINUTE_MS};

    let completed_day_end = 10 * DAY * MINUTE_MS;
    let now = completed_day_end + 300 * MINUTE_MS;
    assert!(stale(now, None));
    assert!(stale(now, Some(completed_day_end - DAY * MINUTE_MS)));
    assert!(!stale(now, Some(completed_day_end - MINUTE_MS)));
}

fn scheduled_registry() -> String {
    REGISTRY.replace(
        "fetcher = \"noop\"",
        "fetcher = \"noop\"\nkeep_fresh = { interval_minutes = 5, poll_offset_ms = 2000 }",
    )
}

#[test]
fn schedule_caps_and_offset_validation() -> Result<()> {
    let raw = scheduled_registry();
    assert!(Registry::parse(&raw).is_ok());
    assert!(
        Registry::parse(&raw.replace("poll_offset_ms = 2000", "poll_offset_ms = 300000")).is_err()
    );
    assert!(
        Registry::parse(&raw.replace(
            "interval_minutes = 5, poll_offset",
            "interval_minutes = 1, poll_offset"
        ))
        .is_err()
    );
    let base = raw
        .split("[[feeds]]")
        .nth(1)
        .ok_or("missing base declaration")?;
    let many: String = (0..17)
        .map(|index| {
            format!(
                "[[feeds]]{}",
                base.replace("id = \"base\"", &format!("id = \"base-{index}\""))
            )
        })
        .collect();
    assert!(Registry::parse(&many).is_err());
    Ok(())
}

#[test]
fn scheduled_jobs_respect_offset_disk_and_session_and_list_metadata() -> Result<()> {
    let api = Api {
        registry: Registry::parse(&scheduled_registry())?,
        root: PathBuf::new(),
        queue: Queue::new(Connection::open_in_memory()?)?,
        min_free_bytes: 0,
        markets: None,
        live_sources: None,
        news: None,
    };
    let close = (date("2024-02-01")? + 5) * 60_000;
    api.run_scheduled(close + 1999, || Ok(true))?;
    api.run_scheduled(close + 2000, || Ok(false))?;
    assert!(api.queue.list()?.is_empty());
    api.run_scheduled(close + 2200, || Ok(true))?;
    api.run_scheduled(close + 3000, || Ok(true))?;
    api.run_scheduled(close + 86_400_000 + 2200, || Ok(true))?;
    assert_eq!(api.queue.list()?.len(), 1);
    let get = |path| api.respond(&format!("GET {path} HTTP/1.1\r\nHost: local"), b"", "local");
    let (code, jobs) = get("/api/jobs");
    assert_eq!(code, 200);
    assert_eq!(
        jobs.pointer("/schedules/0/poll_offset_ms"),
        Some(&serde_json::json!(2000))
    );
    assert_eq!(
        jobs.pointer("/jobs/0/scheduled_bucket_end_ms"),
        Some(&serde_json::json!(close))
    );
    assert_eq!(
        api.queue.last_scheduled_success("base", close + 3000)?,
        None
    );
    assert_eq!(
        get("/api/health"),
        (
            200,
            serde_json::json!({"feeds": [
                {"id": "base", "follow_state": "stalled", "data_age_seconds": null}
            ]})
        )
    );
    Ok(())
}

#[test]
fn only_completed_scheduled_target_evidence_can_refresh_follow_state() -> Result<()> {
    use crate::freshness::FetchedWindow;

    let period = Period::parse("2024-02")?;
    let (start, _) = period.bounds();
    let end = start + 5;
    let close = end * 60_000;
    let due = close + 2000;
    let queue = Queue::new(Connection::open_in_memory()?)?;
    let window = FetchedWindow {
        start,
        end,
        retrieved_at_ms: due + 200,
        source_rtt_ms: 12,
        last_candle_end_ms: None,
    };

    let manual_id = queue.enqueue("base", period, 1)?;
    let manual = queue.claim()?.ok_or("missing manual job")?;
    queue.record_window(&manual, 5, window)?;
    queue.progress(manual_id, 1)?;
    queue.finish(manual_id, None, false)?;
    assert_eq!(queue.last_scheduled_success("base", due + 300)?, None);

    let scheduled = queue
        .claim_scheduled("base", period, close, due)?
        .ok_or("missing scheduled job")?;
    queue.record_window(&scheduled, 5, window)?;
    assert_eq!(queue.last_scheduled_success("base", due + 300)?, None);
    queue.progress(scheduled.id, 1)?;
    queue.finish(scheduled.id, None, false)?;
    assert_eq!(queue.last_scheduled_success("base", due + 100)?, None);
    assert_eq!(
        queue.last_scheduled_success("base", due + 300)?,
        Some(due + 200)
    );
    assert!(queue.claim_scheduled("base", period, close, due)?.is_none());
    assert!(
        queue
            .claim_scheduled(
                "base",
                Period::parse("2024-01")?,
                close - 300_000,
                due - 300_000
            )?
            .is_none()
    );
    Ok(())
}

#[test]
fn disk_guard_reads_actual_available_space_and_fails_closed() -> Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    assert!(disk_available(root, 1)?);
    assert!(!disk_available(root, u64::MAX)?);
    assert!(disk_available(&root.join("nonexistent-volume-path"), 1).is_err());
    Ok(())
}

#[test]
fn midnight_close_is_attributed_to_the_previous_month() -> Result<()> {
    let registry = Registry::parse(&scheduled_registry())?;
    let feed = registry.0.get("base").ok_or("missing feed")?;
    let close = date("2024-02-01")? * 60_000;
    assert!(feed.scheduled_bucket(close)?.is_none());
    let registry = Registry::parse(
        &scheduled_registry()
            .replace("weekdays = [4]", "weekdays = [3]")
            .replace(
                "open_minute = 0, close_minute = 20",
                "open_minute = 1420, close_minute = 1440",
            ),
    )?;
    let feed = registry.0.get("base").ok_or("missing feed")?;
    assert_eq!(
        feed.scheduled_bucket(close)?
            .map(|period| period.to_string()),
        Some(String::from("2024-01"))
    );
    Ok(())
}

#[test]
fn archive_flags_future_tick_within_current_minute() -> Result<()> {
    let registry = Registry::parse(
        &REGISTRY
            .replace("dataset = \"candles\"", "dataset = \"ticks\"")
            .replace("archive = \"base.json\"", "archive = \"subminute.json\""),
    )?;
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures");
    let now = 1706745900500;
    let archive = registry.coverage("base", Period::parse("2024-02")?, now, |feed| {
        feed.read(&root)
    })?;
    assert!(archive.clock_skew);
    assert_eq!(archive.latest, Some(1706745900000));
    Ok(())
}

#[test]
fn registered_candle_schedule_fetches_due_bucket_and_pauses_on_rate_limit() -> Result<()> {
    use crate::freshness::MINUTE_MS;

    let scheduled = format!(
        "{COINBASE_REGISTRY}keep_fresh = {{ interval_minutes = 1, poll_offset_ms = 2000 }}\n"
    );
    let root = tempfile::tempdir()?;
    let database = root.path().join("jobs.sqlite3");
    let api = Api {
        registry: Registry::parse(&scheduled)?,
        root: root.path().into(),
        queue: Queue::new(Connection::open(&database)?)?,
        min_free_bytes: 0,
        markets: None,
        live_sources: None,
        news: None,
    };
    let close = (date("2024-02-29")? + 20) * MINUTE_MS;
    let due = close + 2000;
    let received_ms = u64::try_from(due)?;
    let mut attempts = 0;
    let mut fetch = |_| {
        attempts += 1;
        if attempts > 1 {
            return Err(CollectError::RateLimited);
        }
        let start = (close - MINUTE_MS) / 1000;
        Ok(PageResponse {
            received_ms,
            round_trip_ms: 17,
            bytes: format!("[[{start},1,2,1,2,3]]").into_bytes(),
        })
    };
    api.run_scheduled_with(due, || Ok(true), &mut fetch)?;
    let windows = api.queue.windows("cb-test")?;
    let [window] = windows.as_slice() else {
        return Err("expected one fetched window".into());
    };
    assert_eq!(window.start, close / MINUTE_MS - 1);
    assert_eq!(window.end, close / MINUTE_MS);
    assert_eq!(window.last_candle_end_ms, Some(close));
    assert_eq!(api.queue.last_scheduled_success("cb-test", due)?, Some(due));

    api.run_scheduled_with(due + MINUTE_MS, || Ok(true), &mut fetch)?;
    api.run_scheduled_with(due + 2 * MINUTE_MS, || Ok(true), &mut fetch)?;
    assert_eq!(attempts, 2);
    let jobs = api.queue.list()?;
    let [limited, completed] = jobs.as_slice() else {
        return Err("expected one successful job and one rate-limited job".into());
    };
    assert_eq!(limited.state, "failed");
    assert_eq!(limited.error, Some(CollectError::RateLimited.to_string()));
    assert_eq!(completed.state, "done");
    let reopened = Queue::new(Connection::open(&database)?)?;
    assert!(!reopened.following("cb-test")?);
    Ok(())
}

#[test]
fn user_feed_lifecycle_preserves_sync_evidence() -> Result<()> {
    use serde_json::json;

    let temp = tempfile::tempdir()?;
    let database = temp.path().join("jobs.sqlite3");
    let api = Api {
        registry: Registry::parse(&scheduled_registry())?,
        root: temp.path().into(),
        queue: Queue::new(Connection::open(&database)?)?,
        min_free_bytes: 0,
        markets: None,
        live_sources: None,
        news: None,
    };
    let request = |method: &str, path: &str, origin: &str, body: &[u8]| {
        api.respond(
            &format!("{method} {path} HTTP/1.1\r\nHost: localhost{origin}\r\nContent-Type: application/json\r\nContent-Length: {}", body.len()),
            body,
            "localhost",
        )
    };
    let origin = "\r\nOrigin: http://localhost";
    let feeds = "/api/feeds";
    let item = "/api/feeds/user-fixture";
    let sync = "/api/feeds/user-fixture/sync";
    let detail = "/api/feeds/user-fixture?period=2024-02";
    let period = br#"{"period":"2024-02"}"#;
    let disable = br#"{"enabled":false}"#;
    let enable = br#"{"enabled":true}"#;
    let mut definition = json!({
        "id": "user-fixture", "connector": "coinbase_candles", "instrument": "ETH-USD",
        "interval_minutes": 60, "start": "2024-02-29"
    })
    .as_object()
    .cloned()
    .ok_or("expected definition object")?;
    let descriptor = request("GET", "/api/connectors", "", b"");
    assert_eq!(descriptor.0, 200);
    assert_eq!(
        descriptor.1.pointer("/connectors/0/kind"),
        Some(&json!("coinbase_candles"))
    );
    for (field, invalid) in [
        ("connector", json!("generic_rest_candles")),
        ("id", json!("base")),
        ("instrument", json!("SOL-USD")),
        ("interval_minutes", json!(5)),
        ("start", json!("2023-02-29")),
        ("endpoint", json!("https://localhost")),
    ] {
        let mut bad = definition.clone();
        drop(bad.insert(field.into(), invalid));
        assert_eq!(
            request(
                "POST",
                feeds,
                origin,
                serde_json::to_string(&bad)?.as_bytes()
            )
            .0,
            400
        );
    }
    let body = serde_json::to_string(&definition)?;
    assert_eq!(request("POST", feeds, "", body.as_bytes()).0, 403);
    assert_eq!(request("POST", feeds, origin, body.as_bytes()).0, 201);
    assert_eq!(
        request("GET", detail, "", b"").1.get("builtin"),
        Some(&json!(false))
    );
    assert_eq!(request("PATCH", item, "", disable).0, 403);
    assert_eq!(
        request("DELETE", item, "\r\nOrigin: https://other.example", b"").0,
        403
    );
    assert_eq!(request("DELETE", "/api/feeds/base", origin, b"").0, 409);

    assert_eq!(request("POST", sync, origin, period).0, 202);
    let running = api.queue.claim()?.ok_or("missing job")?;
    assert_eq!(request("DELETE", item, origin, b"").0, 409);
    api.queue
        .finish(running.id, Some("fixture failure"), false)?;
    assert_eq!(request("POST", sync, origin, period).0, 202);
    assert_eq!(request("PATCH", item, origin, disable).0, 200);
    assert_eq!(
        api.queue.list()?.first().map(|job| job.state.as_str()),
        Some("cancelled")
    );
    assert_eq!(request("POST", sync, origin, period).0, 409);
    assert_eq!(
        request("GET", detail, "", b"").1.get("enabled"),
        Some(&json!(false))
    );
    assert_eq!(request("PATCH", item, origin, enable).0, 200);
    assert_eq!(request("POST", sync, origin, period).0, 202);

    let received_ms = u64::try_from(date("2024-03-01")? * 60_000)?;
    assert!(api.run_next_with(|_| {
        Ok(PageResponse {
            received_ms,
            round_trip_ms: 11,
            bytes: b"[]".to_vec(),
        })
    })?);
    let completed = request("GET", detail, "", b"").1;
    assert_eq!(completed.get("covered_count"), Some(&json!(24)));
    assert_eq!(completed.get("source_rtt_ms"), Some(&json!(11)));
    assert_eq!(request("POST", sync, origin, period).0, 202);
    let mut replay_requests = 0;
    assert!(api.run_next_with(|_| {
        replay_requests += 1;
        Err(CollectError::InvalidCoinbaseRequest)
    })?);
    assert_eq!(replay_requests, 0);
    for month in ["2024-03", "2024-04"] {
        assert_eq!(
            request(
                "POST",
                sync,
                origin,
                json!({"period": month}).to_string().as_bytes()
            )
            .0,
            202
        );
    }
    let mut attempts = 0;
    assert!(api.run_next_with(|_| {
        attempts += 1;
        Err(CollectError::RateLimited)
    })?);
    assert_eq!(attempts, 1);
    assert_eq!(
        api.queue.list()?.first().map(|job| job.state.as_str()),
        Some("cancelled")
    );
    assert_eq!(
        request("GET", detail, "", b"").1.get("follow_state"),
        Some(&json!("stalled"))
    );
    assert_eq!(
        request("GET", item, "", b"").1.get("follow_state"),
        Some(&json!("stalled"))
    );
    assert_eq!(request("PATCH", item, origin, disable).0, 200);
    for path in [item, detail] {
        let (status, response) = request("GET", path, "", b"");
        assert_eq!(status, 200);
        assert_eq!(response.get("enabled"), Some(&json!(false)));
        assert_ne!(response.get("follow_state"), Some(&json!("stalled")));
    }
    assert_eq!(request("PATCH", item, origin, enable).0, 200);
    assert_eq!(
        request(
            "PATCH",
            "/api/feeds/base/follow",
            origin,
            br#"{"following":false}"#
        )
        .0,
        200
    );
    for (feed, error) in [
        ("user-fixture", CollectError::GeoBlocked),
        ("base", CollectError::RateLimited),
    ] {
        let id = api.queue.enqueue(feed, Period::parse("2024-05")?, 1)?;
        assert_eq!(api.queue.claim()?.ok_or("missing job")?.id, id);
        api.queue.finish(id, Some(&error.to_string()), false)?;
        for query in ["", "?period=2024-02"] {
            let path = format!("/api/feeds/{feed}{query}");
            let (status, response) = request("GET", &path, "", b"");
            assert_eq!(status, 200);
            assert_eq!(response.get("follow_state"), Some(&json!("not following")));
        }
    }
    assert_eq!(request("DELETE", item, origin, b"").0, 200);
    assert_eq!(request("GET", detail, "", b"").0, 404);
    assert_eq!(request("GET", item, "", b"").0, 404);
    let archived = request("GET", "/api/datasets/user-fixture?period=2024-02", "", b"");
    assert_eq!(archived.0, 200);
    assert_eq!(archived.1.get("covered_count"), Some(&json!(24)));
    assert_eq!(request("POST", feeds, origin, body.as_bytes()).0, 409);
    assert!(
        temp.path()
            .join("feeds/coinbase/user-fixture")
            .read_dir()?
            .next()
            .is_some()
    );

    drop(definition.insert("id".into(), json!("user-retained")));
    assert_eq!(
        request(
            "POST",
            feeds,
            origin,
            serde_json::to_string(&definition)?.as_bytes()
        )
        .0,
        201
    );
    drop(api);
    let reopened = Queue::new(Connection::open(database)?)?;
    assert_eq!(
        reopened
            .user_feeds()?
            .first()
            .map(|user| user.feed.id.as_str()),
        Some("user-retained")
    );
    assert_eq!(reopened.list()?.len(), 8);
    assert_eq!(reopened.windows("user-fixture")?.len(), 1);
    Ok(())
}

#[test]
fn binance_registry_migrates_and_preserves_sync_evidence() -> Result<()> {
    use serde_json::json;
    let temp = tempfile::tempdir()?;
    let db = Connection::open_in_memory()?;
    db.execute_batch("
        CREATE TABLE user_feeds (
            id TEXT PRIMARY KEY NOT NULL, connector TEXT NOT NULL CHECK(connector='coinbase_candles'),
            instrument TEXT NOT NULL, interval_minutes INTEGER NOT NULL, start TEXT NOT NULL,
            enabled INTEGER NOT NULL, deleted INTEGER NOT NULL
        ) STRICT;
        INSERT INTO user_feeds VALUES ('user-legacy','coinbase_candles','ETH-USD',60,'2024-01-01',0,0);
        INSERT INTO user_feeds VALUES ('user-deleted','coinbase_candles','BTC-USD',1,'2024-01-01',0,1);
    ")?;
    let api = Api {
        registry: Registry::parse("feeds = []")?,
        root: temp.path().to_path_buf(),
        queue: Queue::new(db)?,
        min_free_bytes: 0,
        markets: None,
        live_sources: None,
        news: None,
    };
    let legacy = api.queue.user_feeds()?;
    assert_eq!(legacy.len(), 1);
    let legacy = legacy.first().ok_or("missing legacy feed")?;
    assert!(!legacy.enabled);
    assert_eq!(legacy.feed.instrument, "ETH-USD");

    let request = |method: &str, path: &str, body: &[u8]| {
        api.respond(
            &format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nOrigin: http://localhost\r\nContent-Type: application/json\r\nContent-Length: {}", body.len()),
            body,
            "localhost",
        )
    };
    let descriptor = request("GET", "/api/connectors", b"").1;
    let version = descriptor
        .pointer("/connectors/1/terms_notice/version")
        .ok_or("missing terms")?;
    let create = |id, instrument, terms: Option<&serde_json::Value>| -> Result<u16> {
        let mut definition = serde_json::Map::from_iter([
            ("id".into(), json!(id)),
            ("connector".into(), json!("binance_klines")),
            ("instrument".into(), json!(instrument)),
            ("interval_minutes".into(), json!(60)),
            ("start".into(), json!("2025-01-31")),
        ]);
        if let Some(terms) = terms {
            drop(definition.insert("terms_acceptance".into(), terms.clone()));
        }
        Ok(request("POST", "/api/feeds", &serde_json::to_vec(&definition)?).0)
    };
    assert_eq!(
        descriptor.pointer("/connectors/1/params_schema/properties/instrument/pattern"),
        Some(&json!("^[A-Z0-9]{2,32}$"))
    );
    assert_eq!(create("user-spot", "ETHUSDT", None)?, 400);
    assert_eq!(create("user-spot", "ETHUSDT", Some(&json!("stale")))?, 400);
    for invalid in [
        "BTC-USD",
        "ethusdt",
        "../BTCUSDT",
        "BTCUSDT&limit=1",
        "ÉTHUSDT",
    ] {
        assert_eq!(create("user-spot", invalid, Some(version))?, 400);
    }
    assert_eq!(create("user-spot", "ETHUSDT", Some(version))?, 201);
    assert_eq!(create("user-deleted", "BTCUSDT", Some(version))?, 409);

    let item = "/api/feeds/user-spot";
    let sync = "/api/feeds/user-spot/sync";
    let period = br#"{"period":"2025-01"}"#;
    assert_eq!(request("POST", sync, period).0, 202);
    let start_ms = u64::try_from(date("2025-01-31")? * 60_000)?;
    let end_ms = start_ms + 86_400_000;
    assert!(api.run_next_checked(
        |_| Err(CollectError::InvalidCoinbaseRequest),
        |unit, _, allow_rest| {
            assert_eq!(unit.period(), "2025-01-31");
            assert!(allow_rest);
            Ok(vec![CandleWindow {
                from_rest: false,
                start_ms,
                end_ms,
                retrieved_at_ms: end_ms + 5_000,
                source_rtt_ms: 37,
            }])
        },
        Remote::unavailable("test transport is offline"),
        || Ok(()),
    )?);
    let detail = "/api/feeds/user-spot?period=2025-01";
    let summary = request("GET", detail, b"").1;
    assert_eq!(summary.pointer("/feed/instrument"), Some(&json!("ETHUSDT")));
    assert_eq!(summary.get("covered_count"), Some(&json!(24)));
    assert_eq!(summary.get("source_rtt_ms"), Some(&json!(37)));

    assert_eq!(request("POST", sync, period).0, 202);
    assert_eq!(request("POST", sync, br#"{"period":"2025-02"}"#).0, 202);
    let mut requests = 0;
    assert!(api.run_next_checked(
        |_| Err(CollectError::InvalidCoinbaseRequest),
        |_, _, _| {
            requests += 1;
            Err(CollectError::RateLimited.into())
        },
        Remote::unavailable("test transport is offline"),
        || Ok(()),
    )?);
    assert_eq!(requests, 1);
    assert_eq!(
        api.queue.list()?.first().map(|job| job.state.as_str()),
        Some("cancelled")
    );
    assert_eq!(
        request("GET", detail, b"").1.get("follow_state"),
        Some(&json!("stalled"))
    );
    assert_eq!(request("DELETE", item, b"").0, 200);
    assert_eq!(request("GET", detail, b"").0, 404);
    assert_eq!(api.queue.windows("user-spot")?.len(), 1);
    Ok(())
}

#[test]
fn cancel_api_stops_queued_jobs_and_requests_running_cancellation() -> Result<()> {
    let api = Api {
        registry: Registry::parse(REGISTRY)?,
        root: PathBuf::new(),
        queue: Queue::new(Connection::open_in_memory()?)?,
        min_free_bytes: 0,
        markets: None,
        live_sources: None,
        news: None,
    };
    let period = Period::parse("2024-02")?;
    let running = api.queue.enqueue("base", period, 2)?;
    assert_eq!(api.queue.claim()?.map(|job| job.id), Some(running));
    let queued = api.queue.enqueue("base", Period::parse("2024-03")?, 2)?;
    let cancel = |id, origin| {
        api.respond(
            &format!("POST /api/jobs/{id}/cancel HTTP/1.1\r\nHost: localhost\r\nOrigin: {origin}"),
            &[],
            "localhost",
        )
    };
    assert_eq!(cancel(queued, "http://other").0, 403);
    api.queue.progress(running, 1)?;
    assert_eq!(cancel(running, "http://localhost").0, 202);
    assert_eq!(cancel(running, "http://localhost").0, 202);
    assert!(api.queue.check_cancel(running).is_err());
    assert!(api.queue.claim()?.is_none());
    assert!(
        api.queue
            .list()?
            .iter()
            .any(|job| job.id == running && job.cancel_requested)
    );
    assert_eq!(cancel(999, "http://localhost").0, 404);
    assert_eq!(
        cancel(queued, "http://localhost"),
        (200, serde_json::json!({"cancelled": true}))
    );
    assert_eq!(cancel(queued, "http://localhost").0, 200);
    let jobs = api.queue.list()?;
    assert!(
        jobs.iter()
            .any(|job| job.id == queued && job.state == "cancelled")
    );
    api.queue.finish(running, None, false)?;
    assert!(api.queue.list()?.iter().any(|job| job.id == running
        && job.state == "cancelled"
        && job.buckets_done == 1
        && job.error.is_none()));
    assert!(api.queue.claim()?.is_none());

    let retry = api.queue.enqueue("base", Period::parse("2024-03")?, 2)?;
    assert_ne!(queued, retry);
    assert_eq!(api.queue.claim()?.map(|job| job.id), Some(retry));
    assert_eq!(cancel(retry, "http://localhost").0, 202);
    api.queue.finish(retry, Some("invalid candle"), true)?;
    assert!(api.queue.list()?.iter().any(|job| job.id == retry
        && job.state == "cancelled"
        && job.quarantined
        && job.error.as_deref() == Some("invalid candle")));
    Ok(())
}

#[test]
fn binance_symbol_migration_retains_existing_terms_and_tombstones() -> Result<()> {
    let mut db = Connection::open_in_memory()?;
    db.execute_batch(
        "
        CREATE TABLE user_feeds (
            id TEXT PRIMARY KEY NOT NULL, connector TEXT NOT NULL, instrument TEXT NOT NULL,
            interval_minutes INTEGER NOT NULL, start TEXT NOT NULL, enabled INTEGER NOT NULL,
            deleted INTEGER NOT NULL, terms_acceptance TEXT,
            CHECK(connector='binance_klines' AND instrument='BTCUSDT')
        ) STRICT;
        INSERT INTO user_feeds VALUES
            ('user-active','binance_klines','BTCUSDT',60,'2024-01-01',1,0,'binance-vision-v1'),
            ('user-tombstone','binance_klines','BTCUSDT',60,'2024-01-01',0,1,'binance-vision-v1');
    ",
    )?;
    crate::user_feeds::migrate(&mut db)?;
    crate::user_feeds::migrate(&mut db)?;
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM user_feeds WHERE terms_acceptance='binance-vision-v1'",
            [],
            |row| row.get::<_, i64>(0)
        )?,
        2
    );
    let queue = Queue::new(db)?;
    let feeds = queue.user_feeds()?;
    assert_eq!(feeds.len(), 1);
    let active = feeds.first().ok_or("missing migrated Binance feed")?;
    assert_eq!(active.feed.id, "user-active");
    assert!(active.enabled);
    Ok(())
}

#[test]
fn migration_refuses_feeds_from_removed_connectors() -> Result<()> {
    let mut db = Connection::open_in_memory()?;
    db.execute_batch(
        "
        PRAGMA user_version=2;
        CREATE TABLE user_feeds (
            id TEXT PRIMARY KEY NOT NULL, connector TEXT NOT NULL, instrument TEXT NOT NULL,
            interval_minutes INTEGER NOT NULL, start TEXT NOT NULL, enabled INTEGER NOT NULL,
            deleted INTEGER NOT NULL, terms_acceptance TEXT, endpoint TEXT
        ) STRICT;
        INSERT INTO user_feeds VALUES
            ('user-rest','rest_candles','BTC-USD',
             60,'2024-01-01',0,1,NULL,'https://provider.example/candles');
        ",
    )?;
    assert!(crate::user_feeds::migrate(&mut db).is_err());
    let version: i64 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
    assert_eq!(version, 2);
    Ok(())
}

#[test]
fn managed_migration_preserves_v4_through_v8_settings_and_tombstones() -> Result<()> {
    for version in [4, 5, 6, 7, 8] {
        assert_managed_migration(version)?;
    }
    Ok(())
}

fn assert_managed_migration(version: i64) -> Result<()> {
    let db = Connection::open_in_memory()?;
    db.pragma_update(None, "user_version", version)?;
    db.execute_batch(
        "
        CREATE TABLE user_feeds (
            id TEXT PRIMARY KEY NOT NULL, connector TEXT NOT NULL, instrument TEXT NOT NULL,
            interval_minutes INTEGER NOT NULL, start TEXT NOT NULL, enabled INTEGER NOT NULL DEFAULT 1,
            deleted INTEGER NOT NULL DEFAULT 0, terms_acceptance TEXT, endpoint TEXT
        ) STRICT;
        INSERT INTO user_feeds VALUES
            ('user-removed','binance_usd_m_klines','BTCUSDT',60,'2024-01-01',0,1,
             'binance-vision-v1',NULL);
        ",
    )?;
    if version >= 6 {
        db.execute_batch(
            "CREATE TABLE rest_candle_settings (feed TEXT PRIMARY KEY NOT NULL, settings TEXT NOT NULL) STRICT;",
        )?;
    }
    if version == 8 {
        db.execute_batch(
            "ALTER TABLE user_feeds ADD COLUMN keep_fresh INTEGER NOT NULL DEFAULT 0",
        )?;
    }
    let queue = Queue::new(db)?;
    let migrated: i64 = queue
        .db()?
        .pragma_query_value(None, "user_version", |row| row.get(0))?;
    assert_eq!(migrated, 9);
    assert!(queue.user_feeds()?.is_empty());
    let futures: user_feeds::Create = serde_json::from_value(serde_json::json!({
        "id": "user-futures", "connector": "binance_usd_m_klines",
        "instrument": "ETHUSDT", "interval_minutes": 60, "start": "2024-01-01",
        "terms_acceptance": "binance-vision-v1"
    }))?;
    assert!(futures.valid());
    assert!(matches!(
        queue.create_user_feeds(&[futures])?,
        Some(user_feeds::Mutation::Applied)
    ));
    let deleted: (bool, String) = queue.db()?.query_row(
        "SELECT deleted, terms_acceptance FROM user_feeds WHERE id='user-removed'",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert_eq!(deleted, (true, "binance-vision-v1".into()));
    assert_eq!(queue.user_feeds()?.len(), 1);
    Ok(())
}

#[test]
fn running_cancellation_keeps_completed_page_and_prevents_next_fetch() -> Result<()> {
    let root = tempfile::tempdir()?;
    let api = Api {
        registry: Registry::parse(COINBASE_REGISTRY)?,
        root: root.path().into(),
        queue: Queue::new(Connection::open_in_memory()?)?,
        min_free_bytes: 0,
        markets: None,
        live_sources: None,
        news: None,
    };
    let id = api
        .queue
        .enqueue("cb-test", Period::parse("2024-02")?, 1440)?;
    let mut attempts = 0;
    api.run_next_with(|request| {
        attempts += 1;
        assert!(matches!(api.queue.cancel(id), Ok(queue::Cancel::Requested)));
        Ok(glitch_collect::coinbase::PageResponse {
            received_ms: request.window().end * 1_000 + 37,
            round_trip_ms: 21,
            bytes: b"[]".to_vec(),
        })
    })?;
    assert_eq!(attempts, 1);
    let jobs = api.queue.list()?;
    let job = jobs.first().ok_or("missing cancelled job")?;
    assert_eq!(job.state, "cancelled");
    assert_eq!(job.buckets_done, 300);
    assert_eq!(api.queue.windows("cb-test")?.len(), 1);
    Ok(())
}

#[test]
fn live_and_archive_routes_keep_following_and_backfills_independent() -> Result<()> {
    use serde_json::json;
    let api = Api {
        registry: Registry::parse(&scheduled_registry())?,
        root: PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures"),
        queue: Queue::new(Connection::open_in_memory()?)?,
        min_free_bytes: 0,
        markets: None,
        live_sources: None,
        news: None,
    };
    let get = |path| api.respond(&format!("GET {path} HTTP/1.1\r\nHost: local"), b"", "local");
    let write = |method, path, origin, body: &[u8]| {
        api.respond(
            &format!(
                "{method} {path} HTTP/1.1\r\nHost: local\r\nOrigin: {origin}\r\nContent-Type: application/json\r\nContent-Length: {}",
                body.len()
            ),
            body,
            "local",
        )
    };
    let follow = "/api/feeds/base/follow";
    let pause = br#"{"following":false}"#;
    assert_eq!(
        get("/api/feeds").1.pointer("/feeds/0/feed/id"),
        Some(&json!("base"))
    );
    assert_eq!(get("/api/feeds").1.pointer("/feeds/0/period"), None);
    assert_eq!(get("/api/feeds/derived").0, 404);
    assert_eq!(write("PATCH", follow, "http://other", pause).0, 403);
    assert_eq!(write("PATCH", follow, "http://local", pause).0, 200);
    assert_eq!(
        get("/api/feeds/base").1.get("follow_state"),
        Some(&json!("not following"))
    );
    assert_eq!(get("/api/health").1.get("feeds"), Some(&json!([])));

    let close = (date("2024-02-01")? + 5) * 60_000;
    api.run_scheduled(close + 2200, || Ok(true))?;
    assert!(api.queue.list()?.is_empty());
    let archive = get("/api/datasets/base?period=2024-02");
    assert_eq!(archive.0, 200);
    assert_eq!(archive.1.get("dataset_id"), Some(&json!("base")));
    let request = br#"{"dataset_id":"base","period":"2024-02"}"#;
    assert_eq!(
        write("POST", "/api/backfills", "http://other", request).0,
        403
    );
    let queued = write("POST", "/api/backfills", "http://local", request);
    assert_eq!(queued.0, 202);
    assert_eq!(
        get("/api/backfills").1.pointer("/jobs/0/id"),
        queued.1.get("job_id")
    );
    assert!(api.run_next()?);

    assert_eq!(
        write("PATCH", follow, "http://local", br#"{"following":true}"#).0,
        200
    );
    api.run_scheduled(close + 2200, || Ok(true))?;
    assert_eq!(
        get("/api/jobs")
            .1
            .pointer("/jobs/0/scheduled_bucket_end_ms"),
        Some(&json!(close))
    );
    assert_eq!(
        get("/api/backfills").1.pointer("/jobs/0/id"),
        queued.1.get("job_id")
    );
    assert_eq!(get("/api/backfills").1.pointer("/jobs/1"), None);
    let dataset = "/api/datasets/base";
    let label = br#"{"label":" February source "}"#;
    assert_eq!(write("PATCH", dataset, "http://other", label).0, 403);
    assert_eq!(
        write("PATCH", dataset, "http://local", br#"{"label":" "}"#).0,
        400
    );
    assert_eq!(write("PATCH", dataset, "http://local", label).0, 200);
    let labeled = get("/api/datasets/base?period=2024-02");
    assert_eq!(labeled.1.get("label"), Some(&json!("February source")));
    assert_eq!(labeled.1.get("dataset_id"), Some(&json!("base")));
    let (status, datasets) = get("/api/datasets?period=2024-02");
    assert_eq!(status, 200);
    let base = datasets
        .get("datasets")
        .and_then(serde_json::Value::as_array)
        .and_then(|rows| {
            rows.iter()
                .find(|row| row.get("dataset_id") == labeled.1.get("dataset_id"))
        })
        .ok_or("missing base dataset")?;
    assert_eq!(base.get("label"), labeled.1.get("label"));
    let jobs = get("/api/jobs");
    let windows = api.queue.windows("base")?.len();
    assert_eq!(write("DELETE", dataset, "http://other", b"").0, 403);
    assert_eq!(write("DELETE", dataset, "http://local", b"").0, 200);
    assert_eq!(write("PATCH", dataset, "http://local", label).0, 404);
    assert_eq!(get("/api/datasets/base?period=2024-02").0, 404);
    assert!(
        get("/api/datasets?period=2024-02")
            .1
            .get("datasets")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|rows| rows
                .iter()
                .all(|row| row.get("dataset_id") != Some(&json!("base"))))
    );
    assert_eq!(get("/api/feeds/base").0, 200);
    assert_eq!(get("/api/feeds/base?period=2024-02").0, 200);
    assert_eq!(get("/api/jobs"), jobs);
    assert_eq!(api.queue.windows("base")?.len(), windows);
    Ok(())
}

#[test]
fn create_feed_batch_rolls_back_invalid_conflicting_and_over_capacity_requests() -> Result<()> {
    use serde_json::json;

    let temp = tempfile::tempdir()?;
    let api = Api {
        registry: Registry::parse(REGISTRY)?,
        root: temp.path().into(),
        queue: Queue::new(Connection::open(temp.path().join("jobs.sqlite3"))?)?,
        min_free_bytes: 0,
        markets: None,
        live_sources: None,
        news: None,
    };
    let create = |body: serde_json::Value| -> Result<u16> {
        let bytes = serde_json::to_vec(&body)?;
        Ok(api.respond(
            &format!("POST /api/feeds HTTP/1.1\r\nHost: localhost\r\nOrigin: http://localhost\r\nContent-Type: application/json\r\nContent-Length: {}", bytes.len()),
            &bytes,
            "localhost",
        ).0)
    };
    let feed = |id: &str, instrument: &str, interval| {
        json!({
            "id": id, "connector": "coinbase_candles", "instrument": instrument,
            "interval_minutes": interval, "start": "2024-01-01"
        })
    };
    let btc = feed("user-btc", "BTC-USD", 1);
    let eth = feed("user-eth", "ETH-USD", 60);
    assert_eq!(create(json!({"feeds": []}))?, 400);
    assert_eq!(
        create(json!({"feeds": [btc, feed("user-bad", "ETH-USD", 5)]}))?,
        400
    );
    assert_eq!(create(json!({"feeds": [btc, btc]}))?, 409);
    assert!(api.queue.user_feeds()?.is_empty());
    assert_eq!(create(json!({"feeds": [btc, eth]}))?, 201);
    assert_eq!(
        create(json!({"feeds": [feed("user-new", "BTC-USD", 60), eth]}))?,
        409
    );

    let more = (0..15)
        .map(|i| feed(&format!("user-extra-{i}"), "ETH-USD", 1))
        .collect::<Vec<_>>();
    assert_eq!(create(json!({"feeds": more}))?, 409);
    let saved = api.queue.user_feeds()?;
    let series = saved
        .iter()
        .map(|user| {
            (
                user.feed.id.as_str(),
                user.feed.instrument.as_str(),
                user.feed.interval_minutes,
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        series,
        [("user-btc", "BTC-USD", 1), ("user-eth", "ETH-USD", 60)]
    );
    let within_capacity = more.get(..14).ok_or("missing feed definitions")?;
    assert!(serde_json::to_vec(&json!({"feeds": within_capacity}))?.len() > 1024);
    assert_eq!(create(json!({"feeds": within_capacity}))?, 201);
    assert_eq!(api.queue.user_feeds()?.len(), 16);
    Ok(())
}

#[test]
fn managed_binance_mark_and_funding_feeds_validate_through_dashboard() -> Result<()> {
    use serde_json::json;

    let root = tempfile::tempdir()?;
    let api = Api {
        registry: Registry::parse("feeds = []")?,
        root: root.path().into(),
        queue: Queue::new(Connection::open_in_memory()?)?,
        min_free_bytes: 0,
        markets: None,
        live_sources: None,
        news: None,
    };
    let request = |method: &str, path: &str, data: serde_json::Value| -> Result<_> {
        let body = if data.is_null() {
            Vec::new()
        } else {
            serde_json::to_vec(&data)?
        };
        Ok(api.respond(
            &format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nOrigin: http://localhost\r\nContent-Type: application/json\r\nContent-Length: {}", body.len()),
            &body,
            "localhost",
        ))
    };

    for (id, connector, period) in [
        (
            "user-mark",
            "binance_usd_m_mark_price_klines",
            "2024-02-01..2024-02-01",
        ),
        ("user-settlements", "binance_usd_m_funding", "2024-02"),
    ] {
        let mut feed = json!({
            "id": id, "connector": connector, "instrument": "BTCUSDT",
            "interval_minutes": 60, "start": "2024-02-01"
        });
        assert_eq!(request("POST", "/api/feeds", feed.clone())?.0, 400);
        drop(
            feed.as_object_mut()
                .ok_or("expected feed object")?
                .insert("terms_acceptance".into(), json!("binance-vision-v1")),
        );
        assert_eq!(request("POST", "/api/feeds", feed)?.0, 201);
        let sync = format!("/api/feeds/{id}/sync");
        if connector == "binance_usd_m_funding" {
            assert_eq!(
                request("POST", &sync, json!({"period":"2024-02-01..2024-02-02"}))?.0,
                409
            );
        }
        let queued = request("POST", &sync, json!({"period":period}))?;
        assert_eq!(queued.0, 202, "{queued:?}");
    }
    let removed = json!({
        "id":"user-follow", "connector":"rest_candles", "instrument":"BTC-USD",
        "interval_minutes":60, "start":"2024-02-01", "endpoint":"https://provider.example.org"
    });
    assert_eq!(request("POST", "/api/feeds", removed)?.0, 400);
    Ok(())
}
