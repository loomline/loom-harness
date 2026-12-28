use std::time::Duration;

use loom_providers::{parse_http_date, parse_retry_after};

#[test]
fn parse_retry_after_handles_delta_seconds_and_invalid_values() {
    assert_eq!(parse_retry_after("3"), Some(Duration::from_secs(3)));
    assert_eq!(
        parse_retry_after(" 1.5 "),
        Some(Duration::from_millis(1500))
    );
    assert_eq!(parse_retry_after("0"), Some(Duration::ZERO));
    assert_eq!(parse_retry_after("-1"), None);
    assert_eq!(parse_retry_after(""), None);
    assert_eq!(parse_retry_after("   "), None);
    assert_eq!(parse_retry_after("soon"), None);
    assert_eq!(parse_retry_after("NaN"), None);
    assert_eq!(parse_retry_after("inf"), None);
    // A finite float too large for `Duration` must not panic.
    assert_eq!(parse_retry_after("1e300"), None);
    assert_eq!(parse_retry_after("99999999999999999999999999"), None);
}

#[test]
fn parse_http_date_supports_standard_formats() {
    assert_eq!(
        parse_http_date("Sun, 06 Nov 1994 08:49:37 GMT"),
        Some(784_111_777)
    );
    assert_eq!(
        parse_http_date("Sunday, 06-Nov-94 08:49:37 GMT"),
        Some(784_111_777)
    );
    assert_eq!(
        parse_http_date("Sun Nov  6 08:49:37 1994"),
        Some(784_111_777)
    );
    assert_eq!(parse_http_date("Sun, 06 Nov 1994 08:49:37 UTC"), None);
    assert_eq!(parse_http_date("Sun, 06 Foo 1994 08:49:37 GMT"), None);
    assert_eq!(parse_http_date("Sun, 06 Nov 1994 25:49:37 GMT"), None);
    assert_eq!(parse_http_date("Sun, 06 Nov 1994 -1:49:37 GMT"), None);
    assert_eq!(parse_http_date("garbage"), None);
    // Out-of-range years must be rejected instead of overflowing.
    assert_eq!(
        parse_http_date("Fri, 01 Jan 999999999999999999 00:00:00 GMT"),
        None
    );
    assert_eq!(parse_http_date("Fri, 01 Jan 999999 00:00:00 GMT"), None);
    // Impossible calendar dates must be rejected rather than rolled over.
    assert_eq!(parse_http_date("Sun, 31 Feb 2030 00:00:00 GMT"), None);
    assert_eq!(parse_http_date("Sun, 31 Apr 2030 00:00:00 GMT"), None);
    assert_eq!(parse_http_date("Thu, 29 Feb 2030 00:00:00 GMT"), None);
    assert!(parse_http_date("Thu, 29 Feb 2028 00:00:00 GMT").is_some());
    assert_eq!(parse_retry_after("Sun, 31 Feb 2030 00:00:00 GMT"), None);

    // Past HTTP-dates saturate to zero; far-future dates yield a large delay.
    assert_eq!(
        parse_retry_after("Sun, 06 Nov 1994 08:49:37 GMT"),
        Some(Duration::ZERO)
    );
    let future = parse_retry_after("Fri, 01 Jan 2999 00:00:00 GMT").unwrap();
    assert!(future > Duration::from_secs(86_400));
}

#[test]
fn parse_retry_after_ms_and_go_duration_and_rfc3339() {
    use loom_providers::{
        MAX_HEADER_RETRY_DELAY, RetryHeaders, parse_go_duration, parse_retry_after_ms,
        parse_rfc3339_timestamp, parse_unix_epoch_delay,
    };

    assert_eq!(
        parse_retry_after_ms("250"),
        Some(Duration::from_millis(250))
    );
    assert_eq!(parse_retry_after_ms("0"), Some(Duration::ZERO));
    assert_eq!(parse_retry_after_ms("-5"), None);
    assert_eq!(parse_retry_after_ms("1.5"), None);
    assert_eq!(parse_retry_after_ms("NaN"), None);
    assert_eq!(parse_retry_after_ms("inf"), None);

    assert_eq!(parse_go_duration("6m0s"), Some(Duration::from_secs(360)));
    assert_eq!(parse_go_duration("20ms"), Some(Duration::from_millis(20)));
    assert_eq!(parse_go_duration("1.5s"), Some(Duration::from_millis(1500)));
    assert_eq!(
        parse_go_duration("1h2m3s"),
        Some(Duration::from_secs(3600 + 120 + 3))
    );
    assert_eq!(parse_go_duration("500us"), Some(Duration::from_micros(500)));
    assert_eq!(parse_go_duration("500µs"), Some(Duration::from_micros(500)));
    assert_eq!(parse_go_duration("0"), Some(Duration::ZERO));
    assert_eq!(parse_go_duration("-1s"), None);
    assert_eq!(parse_go_duration("10x"), None);
    assert_eq!(parse_go_duration(""), None);

    assert_eq!(
        parse_rfc3339_timestamp("2026-12-27T00:00:00Z"),
        Some(1_798_329_600)
    );
    assert_eq!(
        parse_rfc3339_timestamp("2026-12-27T02:00:00+02:00"),
        Some(1_798_329_600)
    );
    assert_eq!(parse_rfc3339_timestamp("2026-02-30T00:00:00Z"), None);
    assert_eq!(parse_rfc3339_timestamp("not-a-timestamp"), None);

    assert_eq!(parse_unix_epoch_delay("0"), Some(Duration::ZERO));
    assert_eq!(parse_unix_epoch_delay("-10"), None);
    assert_eq!(parse_unix_epoch_delay("abc"), None);

    // Hostile far-future header timestamps are clamped to MAX_HEADER_RETRY_DELAY.
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        "retry-after",
        "Fri, 01 Jan 2999 00:00:00 GMT".parse().unwrap(),
    );
    let parsed = RetryHeaders::from_header_map(&headers);
    assert_eq!(parsed.delay, Some(MAX_HEADER_RETRY_DELAY));
}

#[test]
fn retry_headers_respect_precedence_and_duplicate_should_retry_fails_closed() {
    use loom_providers::RetryHeaders;
    use reqwest::header::{HeaderMap, HeaderName, HeaderValue};

    // Full precedence: retry-after-ms > retry-after > openai reset > anthropic rfc3339 > unified epoch.
    let mut headers = HeaderMap::new();
    headers.insert("retry-after-ms", HeaderValue::from_static("125"));
    headers.insert("retry-after", HeaderValue::from_static("9"));
    headers.insert(
        "x-ratelimit-reset-requests",
        HeaderValue::from_static("6m0s"),
    );
    headers.insert(
        "anthropic-ratelimit-requests-reset",
        HeaderValue::from_static("2999-01-01T00:00:00Z"),
    );
    headers.insert(
        "anthropic-ratelimit-unified-reset",
        HeaderValue::from_static("4000000000"),
    );
    headers.insert("request-id", HeaderValue::from_static("req-fallback"));
    headers.insert("x-request-id", HeaderValue::from_static("req-primary"));
    let parsed = RetryHeaders::from_header_map(&headers);
    assert_eq!(parsed.delay, Some(Duration::from_millis(125)));
    assert_eq!(parsed.request_id.as_deref(), Some("req-primary"));

    headers.remove("retry-after-ms");
    assert_eq!(
        RetryHeaders::from_header_map(&headers).delay,
        Some(Duration::from_secs(9))
    );

    headers.remove("retry-after");
    assert_eq!(
        RetryHeaders::from_header_map(&headers).delay,
        Some(Duration::from_secs(360))
    );

    headers.remove("x-ratelimit-reset-requests");
    headers.insert("x-ratelimit-reset-tokens", HeaderValue::from_static("1.5s"));
    assert_eq!(
        RetryHeaders::from_header_map(&headers).delay,
        Some(Duration::from_millis(1500))
    );

    // Request id falls back to `request-id`.
    headers.remove("x-request-id");
    assert_eq!(
        RetryHeaders::from_header_map(&headers)
            .request_id
            .as_deref(),
        Some("req-fallback")
    );

    // Duplicate `x-should-retry` headers fail closed if ANY value is false.
    let mut dup = HeaderMap::new();
    dup.append(
        HeaderName::from_static("x-should-retry"),
        HeaderValue::from_static("true"),
    );
    dup.append(
        HeaderName::from_static("x-should-retry"),
        HeaderValue::from_static(" False "),
    );
    assert_eq!(
        RetryHeaders::from_header_map(&dup).should_retry,
        Some(false)
    );

    // Proxy-folded comma-separated `x-should-retry` values also fail closed.
    let mut folded = HeaderMap::new();
    folded.insert("x-should-retry", HeaderValue::from_static("true, false"));
    assert_eq!(
        RetryHeaders::from_header_map(&folded).should_retry,
        Some(false)
    );
    folded.insert("x-should-retry", HeaderValue::from_static(" FALSE , TRUE "));
    assert_eq!(
        RetryHeaders::from_header_map(&folded).should_retry,
        Some(false)
    );
    folded.insert("x-should-retry", HeaderValue::from_static("true, true"));
    assert_eq!(
        RetryHeaders::from_header_map(&folded).should_retry,
        Some(true)
    );
}

#[test]
fn rate_limit_headers_parse_openai_anthropic_and_return_none_when_absent() {
    use loom_providers::RateLimitHeaders;
    use reqwest::header::{HeaderMap, HeaderValue};

    assert_eq!(RateLimitHeaders::from_header_map(&HeaderMap::new()), None);

    let mut openai = HeaderMap::new();
    openai.insert(
        "x-ratelimit-remaining-requests",
        HeaderValue::from_static("42"),
    );
    openai.insert(
        "x-ratelimit-limit-requests",
        HeaderValue::from_static("100"),
    );
    openai.insert(
        "x-ratelimit-remaining-tokens",
        HeaderValue::from_static("9000"),
    );
    openai.insert(
        "x-ratelimit-limit-tokens",
        HeaderValue::from_static("50000"),
    );
    openai.insert("x-ratelimit-reset-requests", HeaderValue::from_static("5s"));
    let parsed = RateLimitHeaders::from_header_map(&openai).expect("openai rate limits");
    assert_eq!(parsed.remaining_requests, Some(42));
    assert_eq!(parsed.limit_requests, Some(100));
    assert_eq!(parsed.remaining_tokens, Some(9000));
    assert_eq!(parsed.limit_tokens, Some(50000));
    assert!(parsed.reset_at_ms.is_some());
    assert_eq!(parsed.window_label, None);

    let mut anthropic = HeaderMap::new();
    anthropic.insert(
        "anthropic-ratelimit-requests-remaining",
        HeaderValue::from_static("7"),
    );
    anthropic.insert(
        "anthropic-ratelimit-requests-limit",
        HeaderValue::from_static("50"),
    );
    anthropic.insert(
        "anthropic-ratelimit-requests-reset",
        HeaderValue::from_static("2026-01-01T00:00:00Z"),
    );
    anthropic.insert(
        "anthropic-ratelimit-unified-representative-claim",
        HeaderValue::from_static("five_hour"),
    );
    let parsed = RateLimitHeaders::from_header_map(&anthropic).expect("anthropic rate limits");
    assert_eq!(parsed.remaining_requests, Some(7));
    assert_eq!(parsed.limit_requests, Some(50));
    assert_eq!(parsed.reset_at_ms, Some(1_767_225_600_000));
    assert_eq!(parsed.window_label.as_deref(), Some("five_hour"));
}
