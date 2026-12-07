use std::collections::VecDeque;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::header::HeaderMap;
use serde::Deserialize;
use tokio::sync::Mutex;

use crate::config::{DEFAULT_RPD_LIMIT, DEFAULT_RPM_LIMIT, DEFAULT_TPM_LIMIT};
use crate::types::{QuotaKind, QuotaPauseInfo};

/// Per-minute and per-day sliding-window pacing configuration (`0` disables a limit).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateLimitConfig {
    pub rpm: usize,
    pub tpm: u64,
    pub rpd: usize,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            rpm: DEFAULT_RPM_LIMIT,
            tpm: DEFAULT_TPM_LIMIT,
            rpd: DEFAULT_RPD_LIMIT,
        }
    }
}

impl RateLimitConfig {
    pub fn unlimited() -> Self {
        Self {
            rpm: 0,
            tpm: 0,
            rpd: 0,
        }
    }
}

/// Outcome of requesting a slot from [`RateLimiter::acquire`].
#[derive(Debug, Clone)]
pub enum AcquireResult {
    Granted(u64),
    Wait(QuotaPauseInfo),
}

#[derive(Debug, Clone)]
struct WindowEntry {
    id: u64,
    at_ms: i64,
    tokens: u64,
}

#[derive(Debug)]
struct LimiterState {
    next_id: u64,
    window: VecDeque<WindowEntry>,
    in_flight: usize,
    cooldown: Option<QuotaPauseInfo>,
    daily_date: String,
    daily_count: usize,
}

/// Thread-safe sliding-window rate limiter shared across concurrent embedding workers.
#[derive(Debug)]
pub struct RateLimiter {
    cfg: RateLimitConfig,
    state: Mutex<LimiterState>,
}

impl RateLimiter {
    pub fn new(cfg: RateLimitConfig, initial_pt_date: String, initial_daily_count: usize) -> Self {
        Self {
            cfg,
            state: Mutex::new(LimiterState {
                next_id: 1,
                window: VecDeque::new(),
                in_flight: 0,
                cooldown: None,
                daily_date: initial_pt_date,
                daily_count: initial_daily_count,
            }),
        }
    }

    pub fn config(&self) -> RateLimitConfig {
        self.cfg
    }

    pub async fn acquire(&self, estimated_tokens: u64) -> AcquireResult {
        let now_ms = unix_now_ms();
        let now_unix = now_ms / 1000;
        let mut st = self.state.lock().await;
        self.acquire_at_ms(&mut st, estimated_tokens, now_ms, now_unix)
    }

    fn acquire_at_ms(
        &self,
        st: &mut LimiterState,
        estimated_tokens: u64,
        now_ms: i64,
        now_unix: i64,
    ) -> AcquireResult {
        prune_and_rollover(st, now_ms, now_unix);

        if let Some(cd) = &st.cooldown {
            if now_unix < cd.resume_at_unix {
                let mut info = cd.clone();
                info.wait_secs = (cd.resume_at_unix - now_unix).max(1) as u64;
                return AcquireResult::Wait(info);
            }
            st.cooldown = None;
        }

        if self.cfg.rpd > 0 && st.daily_count + st.in_flight >= self.cfg.rpd {
            let resume = next_pacific_midnight_unix(now_unix);
            let wait_secs = (resume - now_unix).max(1) as u64;
            return AcquireResult::Wait(QuotaPauseInfo {
                kind: QuotaKind::Rpd,
                resume_at_unix: resume,
                wait_secs,
                reason: format!(
                    "local daily cap ({}/{}) reached; waiting until midnight PT",
                    st.daily_count, self.cfg.rpd
                ),
            });
        }

        if self.cfg.rpm > 0 && st.window.len() >= self.cfg.rpm {
            let oldest = st.window.front().map(|e| e.at_ms).unwrap_or(now_ms);
            let resume_ms = oldest + 61_000;
            let wait_secs = ((resume_ms - now_ms).max(1_000) + 999) as u64 / 1_000;
            return AcquireResult::Wait(QuotaPauseInfo {
                kind: QuotaKind::Rpm,
                resume_at_unix: now_unix + wait_secs as i64,
                wait_secs,
                reason: format!("pacing below {} RPM limit", self.cfg.rpm),
            });
        }

        let used_tokens: u64 = st.window.iter().map(|e| e.tokens).sum();
        if self.cfg.tpm > 0
            && !st.window.is_empty()
            && used_tokens.saturating_add(estimated_tokens) > self.cfg.tpm
        {
            let mut freed = 0u64;
            let mut release_at_ms = st.window.back().map(|e| e.at_ms).unwrap_or(now_ms) + 61_000;
            for entry in &st.window {
                freed = freed.saturating_add(entry.tokens);
                if used_tokens
                    .saturating_sub(freed)
                    .saturating_add(estimated_tokens)
                    <= self.cfg.tpm
                {
                    release_at_ms = entry.at_ms + 61_000;
                    break;
                }
            }
            let wait_secs = ((release_at_ms - now_ms).max(1_000) + 999) as u64 / 1_000;
            return AcquireResult::Wait(QuotaPauseInfo {
                kind: QuotaKind::Tpm,
                resume_at_unix: now_unix + wait_secs as i64,
                wait_secs,
                reason: format!("pacing below {} TPM limit", self.cfg.tpm),
            });
        }

        let id = st.next_id;
        st.next_id += 1;
        st.window.push_back(WindowEntry {
            id,
            at_ms: now_ms,
            tokens: estimated_tokens,
        });
        st.in_flight += 1;
        AcquireResult::Granted(id)
    }

    pub async fn record_success(&self, id: u64, actual_tokens: u64) {
        let now_unix = unix_now_secs();
        let mut st = self.state.lock().await;
        st.in_flight = st.in_flight.saturating_sub(1);
        let pt_today = pacific_date_string(now_unix);
        if st.daily_date != pt_today {
            st.daily_date = pt_today;
            st.daily_count = 0;
        }
        st.daily_count += 1;
        if actual_tokens > 0
            && let Some(entry) = st.window.iter_mut().find(|e| e.id == id)
        {
            entry.tokens = actual_tokens;
        }
    }

    pub async fn record_429(&self, id: u64, pause: QuotaPauseInfo) {
        let _ = id;
        let mut st = self.state.lock().await;
        st.in_flight = st.in_flight.saturating_sub(1);
        let replace = st
            .cooldown
            .as_ref()
            .is_none_or(|c| pause.resume_at_unix > c.resume_at_unix);
        if replace {
            st.cooldown = Some(pause);
        }
    }

    pub async fn record_failure(&self, id: u64) {
        let _ = id;
        let mut st = self.state.lock().await;
        st.in_flight = st.in_flight.saturating_sub(1);
    }

    pub async fn daily_snapshot(&self) -> (String, usize) {
        let now_unix = unix_now_secs();
        let mut st = self.state.lock().await;
        let pt_today = pacific_date_string(now_unix);
        if st.daily_date != pt_today {
            st.daily_date = pt_today;
            st.daily_count = 0;
        }
        (st.daily_date.clone(), st.daily_count)
    }
}

fn prune_and_rollover(st: &mut LimiterState, now_ms: i64, now_unix: i64) {
    while let Some(front) = st.window.front() {
        if now_ms.saturating_sub(front.at_ms) >= 60_500 {
            st.window.pop_front();
        } else {
            break;
        }
    }
    let pt_today = pacific_date_string(now_unix);
    if st.daily_date != pt_today {
        st.daily_date = pt_today;
        st.daily_count = 0;
    }
}

/// Sleeps until wall-clock `resume_at_unix` (safe across system suspend/resume),
/// returning `true` if `should_stop()` signals an early exit.
pub async fn sleep_until_unix<F>(resume_at_unix: i64, mut should_stop: F) -> bool
where
    F: FnMut() -> bool,
{
    loop {
        if should_stop() {
            return true;
        }
        let now = unix_now_secs();
        if now >= resume_at_unix {
            return false;
        }
        let remaining = (resume_at_unix - now) as u64;
        let step = if remaining <= 10 {
            Duration::from_millis(500)
        } else {
            Duration::from_secs(2)
        };
        tokio::time::sleep(step).await;
    }
}

/// Parsed Gemini HTTP 429 quota classification and retry schedule.
#[derive(Debug, Clone)]
pub struct ParsedQuotaError {
    pub kind: QuotaKind,
    pub retry_after_secs: u64,
    pub resume_at_unix: i64,
    pub message: String,
}

#[derive(Deserialize)]
struct ErrorEnvelope {
    error: Option<ErrorBody>,
}

#[derive(Deserialize)]
struct ErrorBody {
    message: Option<String>,
    #[serde(default)]
    details: Vec<serde_json::Value>,
}

/// Classifies a Gemini HTTP 429 response into RPM/TPM/RPD and extracts retry delay.
pub fn classify_quota_error(
    headers: &HeaderMap,
    raw_body: &str,
    api_key: &str,
) -> ParsedQuotaError {
    classify_quota_error_at(headers, raw_body, api_key, unix_now_secs())
}

pub fn classify_quota_error_at(
    headers: &HeaderMap,
    raw_body: &str,
    api_key: &str,
    now_unix: i64,
) -> ParsedQuotaError {
    let parsed = serde_json::from_str::<ErrorEnvelope>(raw_body)
        .ok()
        .and_then(|e| e.error);

    let raw_message = parsed
        .as_ref()
        .and_then(|b| b.message.clone())
        .unwrap_or_else(|| {
            let trimmed = raw_body.trim();
            if trimmed.is_empty() {
                "rate limit exceeded".to_string()
            } else {
                trimmed.chars().take(500).collect()
            }
        });
    let message = if api_key.is_empty() {
        raw_message
    } else {
        raw_message.replace(api_key, "[REDACTED]")
    };

    let mut retry_info_secs: Option<u64> = None;
    let mut quota_signals = vec![message.to_ascii_lowercase()];

    if let Some(body) = &parsed {
        for detail in &body.details {
            let type_str = detail
                .get("@type")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            if type_str.ends_with("RetryInfo")
                && let Some(delay) = detail.get("retryDelay").and_then(|v| v.as_str())
                && retry_info_secs.is_none()
            {
                retry_info_secs = parse_duration_str(delay);
            }
            if let Some(violations) = detail.get("violations").and_then(|v| v.as_array()) {
                for v in violations {
                    for key in ["quotaMetric", "quotaId", "description"] {
                        if let Some(s) = v.get(key).and_then(|x| x.as_str()) {
                            quota_signals.push(s.to_ascii_lowercase());
                        }
                    }
                }
            }
        }
    }

    let header_retry = headers
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(parse_duration_str);

    let msg_retry = extract_please_retry_in(&message);
    let parsed_delay = retry_info_secs
        .or(header_retry)
        .or(msg_retry)
        .map(|s| s.saturating_add(2));

    let combined = quota_signals.join(" ");
    let kind = detect_quota_kind(&combined, parsed_delay);

    let (wait_secs, resume_at_unix) = match kind {
        QuotaKind::Rpd => match parsed_delay {
            Some(d) if d >= 300 => (d, now_unix + d as i64),
            _ => {
                let next_mid = next_pacific_midnight_unix(now_unix);
                let w = (next_mid - now_unix).max(60) as u64;
                (w, next_mid)
            }
        },
        QuotaKind::Rpm | QuotaKind::Tpm => {
            let d = parsed_delay.unwrap_or(25).max(3);
            (d, now_unix + d as i64)
        }
    };

    ParsedQuotaError {
        kind,
        retry_after_secs: wait_secs,
        resume_at_unix,
        message,
    }
}

fn detect_quota_kind(lower_signals: &str, parsed_delay: Option<u64>) -> QuotaKind {
    if contains_any(
        lower_signals,
        &[
            "per_day",
            "perday",
            "requests per day",
            "daily",
            "_rpd",
            " rpd",
        ],
    ) {
        return QuotaKind::Rpd;
    }
    if contains_any(
        lower_signals,
        &[
            "tokens_per_minute",
            "tokensperminute",
            "tokens per minute",
            "token_count",
            "input_token",
            " tpm",
            "_tpm",
        ],
    ) {
        return QuotaKind::Tpm;
    }
    if contains_any(
        lower_signals,
        &[
            "requests_per_minute",
            "requestsperminute",
            "requests per minute",
            "embed_content_free_tier_requests",
            " rpm",
            "_rpm",
        ],
    ) {
        return QuotaKind::Rpm;
    }
    if parsed_delay.is_some_and(|d| d >= 3_600) {
        QuotaKind::Rpd
    } else {
        QuotaKind::Rpm
    }
}

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| haystack.contains(n))
}

fn extract_please_retry_in(message: &str) -> Option<u64> {
    let lower = message.to_ascii_lowercase();
    let idx = lower.find("please retry in ")?;
    let rest = message[idx + "please retry in ".len()..].trim_start();
    let end = rest.find('\n').unwrap_or(rest.len());
    let slice = rest[..end].trim();
    let cleaned = slice.trim_end_matches(['.', ',', ';', ')']);
    parse_duration_str(cleaned)
}

/// Parses duration strings like `"25.286127631s"`, `"1m30.5s"`, `"2h15m"`, `"500ms"`, or `"30"`.
pub fn parse_duration_str(raw: &str) -> Option<u64> {
    let s = raw.trim().trim_end_matches('.');
    if s.is_empty() {
        return None;
    }

    let bytes = s.as_bytes();
    let mut i = 0usize;
    let mut total_secs = 0.0f64;
    let mut parsed_any = false;

    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let num_start = i;
        let mut saw_dot = false;
        while i < bytes.len()
            && (bytes[i].is_ascii_digit() || (!saw_dot && bytes[i] == b'.'))
        {
            if bytes[i] == b'.' {
                saw_dot = true;
            }
            i += 1;
        }
        if i == num_start {
            break;
        }
        let num: f64 = s[num_start..i].parse().ok()?;
        let unit_start = i;
        while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
            i += 1;
        }
        let unit = &s[unit_start..i].to_ascii_lowercase();
        let mult = match unit.as_str() {
            "ms" => 0.001,
            "" | "s" | "sec" | "secs" => 1.0,
            "m" | "min" | "mins" => 60.0,
            "h" | "hr" | "hrs" => 3600.0,
            _ => return None,
        };
        total_secs += num * mult;
        parsed_any = true;
    }

    if !parsed_any || total_secs <= 0.0 {
        return None;
    }
    Some(total_secs.ceil().max(1.0) as u64)
}

pub fn unix_now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs().min(i64::MAX as u64) as i64)
        .unwrap_or(0)
}

pub fn unix_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

/// Converts days since 1970-01-01 into `(year, month, day)` (Howard Hinnant algorithm).
pub fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year as i32, m as u32, d as u32)
}

/// Converts `(year, month, day)` into days since 1970-01-01.
pub fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
    let y = i64::from(y) - i64::from(m <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = u64::from(m);
    let d = u64::from(d);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}

fn weekday_from_days(days: i64) -> u32 {
    (days + 4).rem_euclid(7) as u32
}

fn nth_sunday_of_month(year: i32, month: u32, nth: u32) -> u32 {
    let first_wd = weekday_from_days(days_from_civil(year, month, 1));
    let first_sun = 1 + (7 - first_wd) % 7;
    first_sun + (nth - 1) * 7
}

/// Returns `true` when `unix_secs` falls within US Pacific Daylight Time (PDT).
pub fn is_pacific_dst(unix_secs: i64) -> bool {
    let (year, _, _) = civil_from_days(unix_secs.div_euclid(86_400));
    let dst_start_day = nth_sunday_of_month(year, 3, 2);
    let dst_end_day = nth_sunday_of_month(year, 11, 1);
    let start_unix = days_from_civil(year, 3, dst_start_day) * 86_400 + 10 * 3600;
    let end_unix = days_from_civil(year, 11, dst_end_day) * 86_400 + 9 * 3600;
    unix_secs >= start_unix && unix_secs < end_unix
}

pub fn pacific_offset_secs(unix_secs: i64) -> i64 {
    if is_pacific_dst(unix_secs) {
        -7 * 3600
    } else {
        -8 * 3600
    }
}

/// Returns `"YYYY-MM-DD"` in `America/Los_Angeles` time (used for Gemini RPD quota day tracking).
pub fn pacific_date_string(unix_secs: i64) -> String {
    let local_secs = unix_secs + pacific_offset_secs(unix_secs);
    let (y, m, d) = civil_from_days(local_secs.div_euclid(86_400));
    format!("{y:04}-{m:02}-{d:02}")
}

/// Returns the next Pacific Time midnight (`00:00:00`) + 120s safety buffer as a UNIX timestamp.
pub fn next_pacific_midnight_unix(now_unix: i64) -> i64 {
    let local_secs = now_unix + pacific_offset_secs(now_unix);
    let next_local_day = local_secs.div_euclid(86_400) + 1;
    let offset_at_midnight = pacific_offset_secs(next_local_day * 86_400 + 7 * 3600);
    next_local_day * 86_400 - offset_at_midnight + 120
}

/// Formats a UNIX timestamp in UTC (`YYYY-MM-DD HH:MM:SSZ`) for log lines.
pub fn format_utc_timestamp(unix_secs: i64) -> String {
    let days = unix_secs.div_euclid(86_400);
    let secs_of_day = unix_secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    let hh = secs_of_day / 3600;
    let mm = (secs_of_day % 3600) / 60;
    let ss = secs_of_day % 60;
    format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}:{ss:02}Z")
}

/// Formats seconds cleanly for human status/progress notices.
pub fn format_duration_human(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        let m = secs / 60;
        let s = secs % 60;
        if s == 0 {
            format!("{m}m")
        } else {
            format!("{m}m {s}s")
        }
    } else {
        let h = secs / 3600;
        let m = (secs % 3600) / 60;
        format!("{h}h {m}m")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_gemini_429_rpm_message() {
        let body = r#"{
            "error": {
                "code": 429,
                "message": "You exceeded your current quota, please check your plan and billing details.\n* Quota exceeded for metric: generativelanguage.googleapis.com/embed_content_free_tier_requests, limit: 100, model: gemini-embedding-2, description: Embed content requests per minute limit exceeded on Free Tier.\nPlease retry in 25.286127631s."
            }
        }"#;
        let parsed = classify_quota_error_at(&HeaderMap::new(), body, "", 1_700_000_000);
        assert_eq!(parsed.kind, QuotaKind::Rpm);
        assert_eq!(parsed.retry_after_secs, 28);
        assert_eq!(parsed.resume_at_unix, 1_700_000_028);
    }

    #[test]
    fn parses_retry_info_and_quota_failure_tpm_and_rpd() {
        let tpm_body = r#"{
            "error": {
                "code": 429,
                "message": "Resource exhausted",
                "details": [
                    {
                        "@type": "type.googleapis.com/google.rpc.QuotaFailure",
                        "violations": [
                            { "quotaMetric": "generativelanguage.googleapis.com/embed_content_free_tier_input_token_count", "quotaId": "EmbedContentInputTokensPerMinutePerProjectPerModel-FreeTier" }
                        ]
                    },
                    {
                        "@type": "type.googleapis.com/google.rpc.RetryInfo",
                        "retryDelay": "12.4s"
                    }
                ]
            }
        }"#;
        let p1 = classify_quota_error_at(&HeaderMap::new(), tpm_body, "", 1_700_000_000);
        assert_eq!(p1.kind, QuotaKind::Tpm);
        assert_eq!(p1.retry_after_secs, 15);

        let rpd_body = r#"{
            "error": {
                "code": 429,
                "message": "Quota exceeded for requests per day",
                "details": [
                    {
                        "@type": "type.googleapis.com/google.rpc.QuotaFailure",
                        "violations": [
                            { "quotaId": "GenerateRequestsPerDayPerProjectPerModel-FreeTier" }
                        ]
                    }
                ]
            }
        }"#;
        let now = days_from_civil(2026, 12, 7) * 86_400 + 8 * 3600;
        let p2 = classify_quota_error_at(&HeaderMap::new(), rpd_body, "", now);
        assert_eq!(p2.kind, QuotaKind::Rpd);
        assert_eq!(p2.resume_at_unix, next_pacific_midnight_unix(now));
        assert!(p2.retry_after_secs > 3600);
    }

    #[test]
    fn parses_various_duration_strings() {
        assert_eq!(parse_duration_str("25.286127631s"), Some(26));
        assert_eq!(parse_duration_str("1m30.5s"), Some(91));
        assert_eq!(parse_duration_str("2h15m"), Some(8100));
        assert_eq!(parse_duration_str("500ms"), Some(1));
    }

    #[test]
    fn pacific_dst_and_midnight_calculations() {
        // Dec 7, 2026 12:00 UTC -> PST (-8h) = Dec 7 04:00
        let dec = days_from_civil(2026, 12, 7) * 86_400 + 12 * 3600;
        assert!(!is_pacific_dst(dec));
        assert_eq!(pacific_date_string(dec), "2026-12-07");
        // Next PT midnight is Dec 8 00:00 PST = Dec 8 08:00 UTC + 120s
        assert_eq!(
            next_pacific_midnight_unix(dec),
            days_from_civil(2026, 12, 8) * 86_400 + 8 * 3600 + 120
        );

        // Jul 15, 2026 12:00 UTC -> PDT (-7h) = Jul 15 05:00
        let jul = days_from_civil(2026, 7, 15) * 86_400 + 12 * 3600;
        assert!(is_pacific_dst(jul));
        assert_eq!(pacific_date_string(jul), "2026-07-15");
        assert_eq!(
            next_pacific_midnight_unix(jul),
            days_from_civil(2026, 7, 16) * 86_400 + 7 * 3600 + 120
        );

        // 2026 DST starts Mar 8 10:00 UTC, ends Nov 1 09:00 UTC
        let before_mar = days_from_civil(2026, 3, 8) * 86_400 + 9 * 3600 + 59;
        let at_mar = days_from_civil(2026, 3, 8) * 86_400 + 10 * 3600;
        assert!(!is_pacific_dst(before_mar));
        assert!(is_pacific_dst(at_mar));

        let before_nov = days_from_civil(2026, 11, 1) * 86_400 + 8 * 3600 + 59;
        let at_nov = days_from_civil(2026, 11, 1) * 86_400 + 9 * 3600;
        assert!(is_pacific_dst(before_nov));
        assert!(!is_pacific_dst(at_nov));
    }

    #[tokio::test]
    async fn limiter_enforces_rpm_tpm_rpd_cooldown_and_no_oversized_deadlock() {
        let limiter = RateLimiter::new(
            RateLimitConfig {
                rpm: 2,
                tpm: 100,
                rpd: 3,
            },
            "2026-12-07".to_string(),
            0,
        );
        let base_ms = days_from_civil(2026, 12, 7) * 86_400 * 1000 + 12 * 3600 * 1000;
        let base_s = base_ms / 1000;

        let mut st = limiter.state.lock().await;
        // Single chunk > TPM succeeds when window is empty (no deadlock)
        let r1 = limiter.acquire_at_ms(&mut st, 250, base_ms, base_s);
        let AcquireResult::Granted(id1) = r1 else {
            panic!("expected grant on empty window");
        };
        // Next chunk blocked by TPM because window has 250 > 100
        let r2 = limiter.acquire_at_ms(&mut st, 10, base_ms + 500, base_s);
        assert!(matches!(
            r2,
            AcquireResult::Wait(QuotaPauseInfo {
                kind: QuotaKind::Tpm,
                ..
            })
        ));
        drop(st);

        // Reconcile tokens down to actual=20, freeing TPM headroom
        limiter.record_success(id1, 20).await;

        let mut st = limiter.state.lock().await;
        let r3 = limiter.acquire_at_ms(&mut st, 50, base_ms + 1_000, base_s + 1);
        let AcquireResult::Granted(id2) = r3 else {
            panic!("expected grant after token reconciliation");
        };
        // RPM=2 now exhausted
        let r4 = limiter.acquire_at_ms(&mut st, 10, base_ms + 2_000, base_s + 2);
        assert!(matches!(
            r4,
            AcquireResult::Wait(QuotaPauseInfo {
                kind: QuotaKind::Rpm,
                ..
            })
        ));
        drop(st);

        // Shared 429 cooldown blocks callers until resume_at
        limiter
            .record_429(
                id2,
                QuotaPauseInfo {
                    kind: QuotaKind::Rpm,
                    resume_at_unix: base_s + 40,
                    wait_secs: 38,
                    reason: "429".into(),
                },
            )
            .await;

        let mut st = limiter.state.lock().await;
        let r5 = limiter.acquire_at_ms(&mut st, 10, base_ms + 65_000, base_s + 65);
        // After 65s, window expired AND cooldown expired -> Granted
        assert!(matches!(r5, AcquireResult::Granted(_)));

        // Rollover resets daily count on next PT day
        st.daily_count = 3;
        let r_rpd = limiter.acquire_at_ms(&mut st, 10, base_ms + 66_000, base_s + 66);
        assert!(matches!(
            r_rpd,
            AcquireResult::Wait(QuotaPauseInfo {
                kind: QuotaKind::Rpd,
                ..
            })
        ));

        let next_day_s = next_pacific_midnight_unix(base_s);
        let r_next_day =
            limiter.acquire_at_ms(&mut st, 10, next_day_s * 1000, next_day_s);
        assert!(matches!(r_next_day, AcquireResult::Granted(_)));
        assert_eq!(st.daily_count, 0);
    }
}
