//! Parsing for HTTP retry/rate-limit headers, HTTP-dates, Go durations, and
//! RFC 3339 / Unix-epoch reset timestamps.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Upper bound applied when extracting retry delays from HTTP response headers
/// so hostile far-future dates or reset timestamps cannot produce unbounded
/// backoff metadata.
pub const MAX_HEADER_RETRY_DELAY: Duration = Duration::from_secs(86_400);

/// Parsed retry control, backoff delay, and request correlation metadata read
/// directly from a raw [`reqwest::header::HeaderMap`] (never comma-joined
/// redacted headers).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RetryHeaders {
    pub should_retry: Option<bool>,
    pub delay: Option<Duration>,
    pub request_id: Option<String>,
}

impl RetryHeaders {
    /// Extract retry directives, backoff delay (in strict precedence order),
    /// and request correlation id from raw HTTP headers.
    ///
    /// Duplicate `x-should-retry` headers fail closed: if any value is `false`
    /// (case-insensitive, trimmed), `should_retry` is `Some(false)`.
    pub fn from_header_map(headers: &reqwest::header::HeaderMap) -> Self {
        Self {
            should_retry: parse_should_retry(headers),
            delay: parse_retry_delay_from_headers(headers),
            request_id: parse_request_id(headers),
        }
    }
}

/// Parsed quota / rate-limit metadata extracted from standard provider HTTP
/// response headers (`x-ratelimit-*` and `anthropic-ratelimit-*`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RateLimitHeaders {
    pub remaining_requests: Option<u64>,
    pub limit_requests: Option<u64>,
    pub remaining_tokens: Option<u64>,
    pub limit_tokens: Option<u64>,
    pub reset_at_ms: Option<u64>,
    pub window_label: Option<String>,
}

impl RateLimitHeaders {
    /// Extract rate-limit quota fields from raw HTTP headers. Returns `None`
    /// when no recognized rate-limit header is present.
    pub fn from_header_map(headers: &reqwest::header::HeaderMap) -> Option<Self> {
        let remaining_requests = first_header_u64(
            headers,
            &[
                "x-ratelimit-remaining-requests",
                "anthropic-ratelimit-requests-remaining",
            ],
        );
        let limit_requests = first_header_u64(
            headers,
            &[
                "x-ratelimit-limit-requests",
                "anthropic-ratelimit-requests-limit",
            ],
        );
        let remaining_tokens = first_header_u64(
            headers,
            &[
                "x-ratelimit-remaining-tokens",
                "anthropic-ratelimit-tokens-remaining",
            ],
        );
        let limit_tokens = first_header_u64(
            headers,
            &[
                "x-ratelimit-limit-tokens",
                "anthropic-ratelimit-tokens-limit",
            ],
        );
        let reset_at_ms = parse_rate_limit_reset_ms(headers);
        let window_label = first_header_str(
            headers,
            &["anthropic-ratelimit-unified-representative-claim"],
        );
        let snapshot = Self {
            remaining_requests,
            limit_requests,
            remaining_tokens,
            limit_tokens,
            reset_at_ms,
            window_label,
        };
        if snapshot == Self::default() {
            None
        } else {
            Some(snapshot)
        }
    }
}

fn first_header_u64(headers: &reqwest::header::HeaderMap, names: &[&str]) -> Option<u64> {
    for name in names {
        for value in headers.get_all(*name) {
            if let Ok(text) = value.to_str()
                && let Ok(parsed) = text.trim().parse::<u64>()
            {
                return Some(parsed);
            }
        }
    }
    None
}

fn first_header_str(headers: &reqwest::header::HeaderMap, names: &[&str]) -> Option<String> {
    for name in names {
        for value in headers.get_all(*name) {
            if let Ok(text) = value.to_str() {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }
    }
    None
}

fn parse_rate_limit_reset_ms(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    for name in [
        "anthropic-ratelimit-requests-reset",
        "anthropic-ratelimit-tokens-reset",
    ] {
        for value in headers.get_all(name) {
            if let Ok(text) = value.to_str()
                && let Some(secs) = parse_rfc3339_timestamp(text)
                && secs >= 0
            {
                return Some((secs as u64).saturating_mul(1000));
            }
        }
    }
    for value in headers.get_all("anthropic-ratelimit-unified-reset") {
        if let Ok(text) = value.to_str()
            && let Ok(secs) = text.trim().parse::<i64>()
            && secs >= 0
        {
            return Some((secs as u64).saturating_mul(1000));
        }
    }
    for name in ["x-ratelimit-reset-requests", "x-ratelimit-reset-tokens"] {
        if let Some(delay) = first_header_delay(headers, name, parse_go_duration) {
            let now_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .ok()
                .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))?;
            let delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX);
            return Some(now_ms.saturating_add(delay_ms));
        }
    }
    None
}

fn parse_should_retry(headers: &reqwest::header::HeaderMap) -> Option<bool> {
    let mut saw_true = false;
    for value in headers.get_all("x-should-retry") {
        let Ok(text) = value.to_str() else {
            continue;
        };
        for part in text.split(',') {
            let trimmed = part.trim();
            if trimmed.eq_ignore_ascii_case("false") {
                return Some(false);
            }
            if trimmed.eq_ignore_ascii_case("true") {
                saw_true = true;
            }
        }
    }
    saw_true.then_some(true)
}

fn parse_request_id(headers: &reqwest::header::HeaderMap) -> Option<String> {
    for name in ["x-request-id", "request-id"] {
        for value in headers.get_all(name) {
            if let Ok(text) = value.to_str() {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }
    }
    None
}

fn first_header_delay<F>(
    headers: &reqwest::header::HeaderMap,
    name: &str,
    parser: F,
) -> Option<Duration>
where
    F: Fn(&str) -> Option<Duration>,
{
    for value in headers.get_all(name) {
        if let Ok(text) = value.to_str()
            && let Some(delay) = parser(text)
        {
            return Some(delay.min(MAX_HEADER_RETRY_DELAY));
        }
    }
    None
}

fn parse_retry_delay_from_headers(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    if let Some(d) = first_header_delay(headers, "retry-after-ms", parse_retry_after_ms) {
        return Some(d);
    }
    if let Some(d) = first_header_delay(headers, "retry-after", parse_retry_after) {
        return Some(d);
    }
    for name in ["x-ratelimit-reset-requests", "x-ratelimit-reset-tokens"] {
        if let Some(d) = first_header_delay(headers, name, parse_go_duration) {
            return Some(d);
        }
    }
    for name in [
        "anthropic-ratelimit-requests-reset",
        "anthropic-ratelimit-tokens-reset",
    ] {
        if let Some(d) = first_header_delay(headers, name, parse_rfc3339_delay) {
            return Some(d);
        }
    }
    first_header_delay(
        headers,
        "anthropic-ratelimit-unified-reset",
        parse_unix_epoch_delay,
    )
}

/// Parses a `retry-after-ms` header value as a finite non-negative integer
/// count of milliseconds.
pub fn parse_retry_after_ms(value: &str) -> Option<Duration> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    let ms = trimmed.parse::<u64>().ok()?;
    Some(Duration::from_millis(ms))
}

/// Parses an OpenAI-style Go duration string such as `6m0s`, `20ms`, `1.5s`,
/// `1h2m3.4s`, `500us`, `500µs`, `100ns`, or `0`.
pub fn parse_go_duration(value: &str) -> Option<Duration> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed == "0" {
        return Some(Duration::ZERO);
    }
    let bytes = trimmed.as_bytes();
    let mut i = 0usize;
    let mut total = Duration::ZERO;
    let mut saw_part = false;
    while i < bytes.len() {
        let start = i;
        let mut saw_digit = false;
        let mut saw_dot = false;
        while i < bytes.len() {
            let b = bytes[i];
            if b.is_ascii_digit() {
                saw_digit = true;
                i += 1;
            } else if b == b'.' && !saw_dot {
                saw_dot = true;
                i += 1;
            } else {
                break;
            }
        }
        if !saw_digit {
            return None;
        }
        let num_str = &trimmed[start..i];
        let num: f64 = num_str.parse().ok()?;
        if !num.is_finite() || num < 0.0 {
            return None;
        }
        let rest = &trimmed[i..];
        let (unit_len, scale_secs) = if rest.starts_with("ms") {
            (2, 1e-3)
        } else if rest.starts_with("us") {
            (2, 1e-6)
        } else if rest.starts_with("µs") {
            ("µs".len(), 1e-6)
        } else if rest.starts_with("μs") {
            ("μs".len(), 1e-6)
        } else if rest.starts_with("ns") {
            (2, 1e-9)
        } else if rest.starts_with('h') {
            (1, 3600.0)
        } else if rest.starts_with('m') {
            (1, 60.0)
        } else if rest.starts_with('s') {
            (1, 1.0)
        } else {
            return None;
        };
        i += unit_len;
        let part_secs = num * scale_secs;
        if !part_secs.is_finite() || part_secs < 0.0 {
            return None;
        }
        let part = Duration::try_from_secs_f64(part_secs).ok()?;
        total = total.checked_add(part)?;
        saw_part = true;
    }
    saw_part.then_some(total)
}

/// Parses an RFC 3339 timestamp into Unix seconds (UTC, truncating fractional
/// seconds toward zero).
pub fn parse_rfc3339_timestamp(value: &str) -> Option<i64> {
    let trimmed = value.trim();
    let sep = trimmed.find(['T', 't', ' '])?;
    let date_part = &trimmed[..sep];
    let rest = &trimmed[sep + 1..];
    let mut date_parts = date_part.split('-');
    let year_s = date_parts.next()?;
    let month_s = date_parts.next()?;
    let day_s = date_parts.next()?;
    if date_parts.next().is_some() || year_s.len() != 4 || month_s.len() != 2 || day_s.len() != 2 {
        return None;
    }
    let year: i64 = year_s.parse().ok()?;
    let month: i64 = month_s.parse().ok()?;
    let day: i64 = day_s.parse().ok()?;
    if !(1970..=9999).contains(&year)
        || !(1..=12).contains(&month)
        || !(1..=days_in_month(year, month)).contains(&day)
    {
        return None;
    }

    let (time_and_frac, offset_secs) = if let Some(stripped) = rest.strip_suffix(['Z', 'z']) {
        (stripped, 0i64)
    } else {
        let pos = rest.rfind(['+', '-'])?;
        let sign = if rest.as_bytes()[pos] == b'+' {
            1i64
        } else {
            -1i64
        };
        let tz = &rest[pos + 1..];
        let (hh_s, mm_s) = tz.split_once(':')?;
        if hh_s.len() != 2 || mm_s.len() != 2 {
            return None;
        }
        let hh: i64 = hh_s.parse().ok()?;
        let mm: i64 = mm_s.parse().ok()?;
        if !(0..=23).contains(&hh) || !(0..=59).contains(&mm) {
            return None;
        }
        (&rest[..pos], sign * (hh * 3600 + mm * 60))
    };

    let hms = match time_and_frac.split_once('.') {
        Some((hms, frac)) => {
            if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            hms
        }
        None => time_and_frac,
    };
    let secs_of_day = parse_time_of_day(hms)?;
    let local_unix = days_from_civil(year, month, day) * 86_400 + secs_of_day;
    Some(local_unix - offset_secs)
}

fn parse_rfc3339_delay(value: &str) -> Option<Duration> {
    let target = parse_rfc3339_timestamp(value)?;
    let now = now_unix_secs()?;
    let delta = target.saturating_sub(now);
    Some(if delta > 0 {
        Duration::from_secs(delta as u64)
    } else {
        Duration::ZERO
    })
}

/// Parses a Unix epoch timestamp in seconds into a delay relative to the
/// current wall clock, saturating at zero for timestamps in the past.
pub fn parse_unix_epoch_delay(value: &str) -> Option<Duration> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    let target: i64 = trimmed.parse().ok()?;
    if target < 0 {
        return None;
    }
    let now = now_unix_secs()?;
    let delta = target.saturating_sub(now);
    Some(if delta > 0 {
        Duration::from_secs(delta as u64)
    } else {
        Duration::ZERO
    })
}

fn now_unix_secs() -> Option<i64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs() as i64)
}

/// Parses a `Retry-After` header value: delta-seconds (integer or fractional)
/// or an HTTP-date (IMF-fixdate, RFC 850, or asctime). HTTP-dates are converted
/// to a duration relative to the current wall clock, saturating at zero for
/// dates in the past.
pub fn parse_retry_after(value: &str) -> Option<Duration> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(secs) = trimmed.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    if let Ok(secs) = trimmed.parse::<f64>() {
        if secs.is_finite() && secs >= 0.0 {
            // Untrusted headers can carry floats far beyond `Duration`'s
            // representable range; treat overflow as an invalid value rather
            // than panicking inside `Duration::from_secs_f64`.
            return Duration::try_from_secs_f64(secs).ok();
        }
        return None;
    }
    let target = parse_http_date(trimmed)?;
    let now = now_unix_secs()?;
    let delta = target - now;
    Some(if delta > 0 {
        Duration::from_secs(delta as u64)
    } else {
        Duration::ZERO
    })
}

fn month_number(token: &str) -> Option<i64> {
    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    MONTHS
        .iter()
        .position(|m| token.eq_ignore_ascii_case(m))
        .map(|i| i as i64 + 1)
}

fn parse_time_of_day(token: &str) -> Option<i64> {
    let mut parts = token.split(':');
    let hours: i64 = parts.next()?.parse().ok()?;
    let minutes: i64 = parts.next()?.parse().ok()?;
    let seconds: i64 = parts.next()?.parse().ok()?;
    if parts.next().is_some()
        || !(0..=23).contains(&hours)
        || !(0..=59).contains(&minutes)
        || !(0..=60).contains(&seconds)
    {
        return None;
    }
    Some(hours * 3600 + minutes * 60 + seconds)
}

/// Days since the Unix epoch for a proleptic Gregorian civil date
/// (Howard Hinnant's algorithm).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let yoe = year - era * 400;
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

fn civil_to_unix(year: i64, month: i64, day: i64, time: &str) -> Option<i64> {
    // Bound the year to the four-digit range HTTP dates use so the civil-date
    // arithmetic below cannot overflow on hostile input, and reject days that
    // do not exist in the given month instead of rolling into the next month.
    if !(1..=12).contains(&month)
        || !(1..=days_in_month(year, month)).contains(&day)
        || !(1970..=9999).contains(&year)
    {
        return None;
    }
    let secs = parse_time_of_day(time)?;
    Some(days_from_civil(year, month, day) * 86_400 + secs)
}

/// Parses an HTTP-date into Unix seconds (UTC). Supports the three formats
/// servers actually send: IMF-fixdate, obsolete RFC 850, and asctime.
pub fn parse_http_date(value: &str) -> Option<i64> {
    let trimmed = value.trim();
    if let Some((_dow, rest)) = trimmed.split_once(',') {
        let parts: Vec<&str> = rest.split_whitespace().collect();
        // IMF-fixdate: "06 Nov 1994 08:49:37 GMT"
        if parts.len() == 5 && parts[4].eq_ignore_ascii_case("GMT") {
            let day: i64 = parts[0].parse().ok()?;
            let month = month_number(parts[1])?;
            let year: i64 = parts[2].parse().ok()?;
            return civil_to_unix(year, month, day, parts[3]);
        }
        // RFC 850: "06-Nov-94 08:49:37 GMT"
        if parts.len() == 3 && parts[2].eq_ignore_ascii_case("GMT") {
            let mut date = parts[0].split('-');
            let day: i64 = date.next()?.parse().ok()?;
            let month = month_number(date.next()?)?;
            let short_year: i64 = date.next()?.parse().ok()?;
            if date.next().is_some() {
                return None;
            }
            let year = if short_year < 70 {
                2000 + short_year
            } else {
                1900 + short_year
            };
            return civil_to_unix(year, month, day, parts[1]);
        }
        return None;
    }
    // asctime: "Sun Nov  6 08:49:37 1994" (dow has no comma)
    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    if parts.len() == 5 {
        let month = month_number(parts[1])?;
        let day: i64 = parts[2].parse().ok()?;
        let year: i64 = parts[4].parse().ok()?;
        return civil_to_unix(year, month, day, parts[3]);
    }
    None
}
