// SPDX-FileCopyrightText: Copyright 2026 Alexander Orlov <info@lifub.com>

//! Built-in pure-Rust multi-threaded HTTP/1.1 keep-alive benchmark engine with
//! warmup + N measured rounds, microsecond percentile aggregation, and
//! baseline-vs-candidate JSON and Markdown comparison tables.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::runner::{connect_any_addr, parse_http_url, resolve_socket_addrs};

/// Configuration for a benchmark run against a single cleartext HTTP/1.1 endpoint.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchSpec {
    pub label: String,
    pub tier: String,
    pub url: String,
    pub host_header: Option<String>,
    pub extra_headers: Vec<String>,
    pub concurrency: u32,
    pub requests: Option<u64>,
    pub duration_secs: Option<u64>,
    pub warmup_duration_secs: Option<u64>,
    pub warmup_requests: Option<u64>,
    pub rounds: usize,
    pub connect_timeout_secs: u64,
    pub max_time_secs: u64,
    pub assert_status: Option<u16>,
}

impl Default for BenchSpec {
    fn default() -> Self {
        Self {
            label: "default".to_string(),
            tier: "gran".to_string(),
            url: "http://10.0.2.15:8080/health".to_string(),
            host_header: None,
            extra_headers: Vec::new(),
            concurrency: 16,
            requests: Some(5000),
            duration_secs: None,
            warmup_duration_secs: Some(2),
            warmup_requests: None,
            rounds: 3,
            connect_timeout_secs: 5,
            max_time_secs: 15,
            assert_status: Some(200),
        }
    }
}

/// Metrics collected from one measured HTTP/1.1 benchmark round.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoundMetrics {
    pub completed: u64,
    pub errors: u64,
    pub elapsed_ms: f64,
    pub rps: f64,
    pub mean_ms: Option<f64>,
    pub p50_ms: Option<f64>,
    pub p95_ms: Option<f64>,
    pub p99_ms: Option<f64>,
    pub status_2xx: u64,
    pub status_3xx: u64,
    pub status_4xx: u64,
    pub status_5xx: u64,
    pub status_other: u64,
    pub bytes: u64,
}

/// Aggregated statistics across all measured rounds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AggregateStats {
    pub rounds: usize,
    pub total_completed: u64,
    pub total_errors: u64,
    pub median_rps: f64,
    pub mean_rps: f64,
    pub median_mean_ms: Option<f64>,
    pub median_p50_ms: Option<f64>,
    pub median_p95_ms: Option<f64>,
    pub median_p99_ms: Option<f64>,
    pub mean_p50_ms: Option<f64>,
    pub mean_p95_ms: Option<f64>,
    pub mean_p99_ms: Option<f64>,
    pub status_2xx: u64,
    pub status_3xx: u64,
    pub status_4xx: u64,
    pub status_5xx: u64,
    pub status_other: u64,
    pub total_bytes: u64,
}

/// Full benchmark output serialized to JSON and used for tier comparisons.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchReport {
    pub spec: BenchSpec,
    pub rounds: Vec<RoundMetrics>,
    pub aggregate: AggregateStats,
}

/// Comparison row between a baseline (e.g. Linux VM) and a candidate (e.g. GranOS).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComparisonReport {
    pub label: String,
    pub baseline_tier: String,
    pub candidate_tier: String,
    pub baseline_median_rps: f64,
    pub candidate_median_rps: f64,
    pub rps_delta_pct: f64,
    pub baseline_p50_ms: Option<f64>,
    pub candidate_p50_ms: Option<f64>,
    pub p50_delta_pct: Option<f64>,
    pub baseline_p95_ms: Option<f64>,
    pub candidate_p95_ms: Option<f64>,
    pub p95_delta_pct: Option<f64>,
    pub baseline_p99_ms: Option<f64>,
    pub candidate_p99_ms: Option<f64>,
    pub p99_delta_pct: Option<f64>,
    pub baseline_errors: u64,
    pub candidate_errors: u64,
}

#[derive(Debug, Clone, Copy)]
enum RoundStop {
    Requests(u64),
    Duration(Duration),
}

#[derive(Debug, Default)]
struct WorkerStats {
    completed: u64,
    errors: u64,
    status_2xx: u64,
    status_3xx: u64,
    status_4xx: u64,
    status_5xx: u64,
    status_other: u64,
    bytes: u64,
    latencies_us: Vec<u64>,
}

/// Execute warmup + N measured rounds using the built-in pure-Rust HTTP/1.1 engine.
pub fn execute_bench(spec: &BenchSpec) -> Result<BenchReport, String> {
    if spec.rounds == 0 {
        return Err("rounds must be at least 1".to_string());
    }
    if spec.concurrency == 0 {
        return Err("concurrency must be at least 1".to_string());
    }

    let parsed_url = parse_http_url(&spec.url).map_err(|e| {
        format!(
            "{e} (for HTTPS/HTTP2 targets, use an external load tool such as `oha` or `wrk` and feed reports into `gran compare`)"
        )
    })?;
    let addrs = Arc::new(resolve_socket_addrs(&parsed_url.host, parsed_url.port)?);

    let request_bytes = Arc::new(build_http1_request(
        &parsed_url.path,
        spec.host_header
            .as_deref()
            .unwrap_or(&parsed_url.default_host_header),
        &spec.extra_headers,
    )?);

    let connect_timeout = Duration::from_secs(spec.connect_timeout_secs.max(1));
    let io_timeout = Duration::from_secs(spec.max_time_secs.max(1));

    let warmup_stop = if let Some(reqs) = spec.warmup_requests.filter(|&n| n > 0) {
        Some(RoundStop::Requests(reqs))
    } else if spec.warmup_requests.is_none()
        && let Some(secs) = spec.warmup_duration_secs.filter(|&s| s > 0)
    {
        Some(RoundStop::Duration(Duration::from_secs(secs)))
    } else {
        None
    };

    if let Some(stop) = warmup_stop {
        let warmup = run_round(
            Arc::clone(&addrs),
            Arc::clone(&request_bytes),
            spec.concurrency,
            stop,
            connect_timeout,
            io_timeout,
            spec.assert_status,
        )?;
        if warmup.completed == 0 {
            return Err(format!(
                "warmup completed 0 requests ({} errors); aborting benchmark",
                warmup.errors
            ));
        }
    }

    let measured_stop = if let Some(secs) = spec.duration_secs {
        RoundStop::Duration(Duration::from_secs(secs.max(1)))
    } else {
        RoundStop::Requests(spec.requests.unwrap_or(5000).max(1))
    };

    let mut rounds = Vec::with_capacity(spec.rounds);
    for round_idx in 0..spec.rounds {
        let metrics = run_round(
            Arc::clone(&addrs),
            Arc::clone(&request_bytes),
            spec.concurrency,
            measured_stop,
            connect_timeout,
            io_timeout,
            spec.assert_status,
        )?;
        if metrics.completed == 0 && metrics.errors == 0 {
            return Err(format!(
                "round {} reported zero completed requests and zero errors",
                round_idx + 1
            ));
        }
        rounds.push(metrics);
    }

    let aggregate = aggregate_rounds(&rounds)?;
    Ok(BenchReport {
        spec: spec.clone(),
        rounds,
        aggregate,
    })
}

fn build_http1_request(
    path: &str,
    host_header: &str,
    extra_headers: &[String],
) -> Result<Vec<u8>, String> {
    if host_header.contains('\r') || host_header.contains('\n') {
        return Err("Host header cannot contain CR/LF".to_string());
    }
    let mut req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host_header}\r\nUser-Agent: gran-bench\r\nConnection: keep-alive\r\n"
    );
    for header in extra_headers {
        if header.contains('\r') || header.contains('\n') || !header.contains(':') {
            return Err(format!(
                "invalid HTTP header {header:?}; expected 'Name: Value' without CR/LF"
            ));
        }
        req.push_str(header.trim());
        req.push_str("\r\n");
    }
    req.push_str("\r\n");
    Ok(req.into_bytes())
}

fn run_round(
    addrs: Arc<Vec<SocketAddr>>,
    request_bytes: Arc<Vec<u8>>,
    concurrency: u32,
    stop: RoundStop,
    connect_timeout: Duration,
    io_timeout: Duration,
    assert_status: Option<u16>,
) -> Result<RoundMetrics, String> {
    let start = Instant::now();
    let deadline = match stop {
        RoundStop::Duration(d) => Some(start + d),
        RoundStop::Requests(_) => None,
    };
    let issued = Arc::new(AtomicU64::new(0));
    let worker_count = concurrency as usize;
    let mut handles = Vec::with_capacity(worker_count);

    for _ in 0..worker_count {
        let addrs_w = Arc::clone(&addrs);
        let req = Arc::clone(&request_bytes);
        let counter = Arc::clone(&issued);
        handles.push(thread::spawn(move || {
            run_worker(
                &addrs_w,
                &req,
                stop,
                deadline,
                &counter,
                connect_timeout,
                io_timeout,
                assert_status,
            )
        }));
    }

    let mut total_completed = 0u64;
    let mut total_errors = 0u64;
    let mut status_2xx = 0u64;
    let mut status_3xx = 0u64;
    let mut status_4xx = 0u64;
    let mut status_5xx = 0u64;
    let mut status_other = 0u64;
    let mut total_bytes = 0u64;
    let mut all_latencies_us: Vec<u64> = Vec::new();
    let mut panicked_workers = 0usize;

    for handle in handles {
        match handle.join() {
            Ok(w) => {
                total_completed += w.completed;
                total_errors += w.errors;
                status_2xx += w.status_2xx;
                status_3xx += w.status_3xx;
                status_4xx += w.status_4xx;
                status_5xx += w.status_5xx;
                status_other += w.status_other;
                total_bytes += w.bytes;
                all_latencies_us.extend_from_slice(&w.latencies_us);
            }
            Err(_) => {
                panicked_workers += 1;
            }
        }
    }
    if panicked_workers > 0 {
        return Err(format!(
            "{panicked_workers} benchmark worker thread(s) panicked"
        ));
    }

    let elapsed_secs = start.elapsed().as_secs_f64().max(1e-6);
    let elapsed_ms = elapsed_secs * 1000.0;
    let rps = total_completed as f64 / elapsed_secs;

    let (mean_ms, p50_ms, p95_ms, p99_ms) = compute_latency_summary(&mut all_latencies_us);

    Ok(RoundMetrics {
        completed: total_completed,
        errors: total_errors,
        elapsed_ms,
        rps,
        mean_ms,
        p50_ms,
        p95_ms,
        p99_ms,
        status_2xx,
        status_3xx,
        status_4xx,
        status_5xx,
        status_other,
        bytes: total_bytes,
    })
}

#[allow(clippy::too_many_arguments)]
fn run_worker(
    addrs: &[SocketAddr],
    request_bytes: &[u8],
    stop: RoundStop,
    deadline: Option<Instant>,
    issued: &AtomicU64,
    connect_timeout: Duration,
    io_timeout: Duration,
    assert_status: Option<u16>,
) -> WorkerStats {
    let mut stats = WorkerStats::default();
    let mut conn: Option<BufReader<TcpStream>> = None;
    let mut applied_io_timeout: Option<Duration> = None;

    loop {
        match stop {
            RoundStop::Requests(limit) => {
                if issued.fetch_add(1, Ordering::Relaxed) >= limit {
                    break;
                }
            }
            RoundStop::Duration(_) => {
                if deadline.is_some_and(|d| Instant::now() >= d) {
                    break;
                }
            }
        }

        let req_start = Instant::now();
        let outcome = send_and_read_keepalive(
            &mut conn,
            &mut applied_io_timeout,
            addrs,
            request_bytes,
            deadline,
            connect_timeout,
            io_timeout,
        );
        match outcome {
            Ok((status, body_bytes, keep_alive)) => {
                let elapsed_us = u64::try_from(req_start.elapsed().as_micros()).unwrap_or(u64::MAX);
                stats.completed += 1;
                stats.bytes += body_bytes;
                stats.latencies_us.push(elapsed_us);
                match status {
                    200..=299 => stats.status_2xx += 1,
                    300..=399 => stats.status_3xx += 1,
                    400..=499 => stats.status_4xx += 1,
                    500..=599 => stats.status_5xx += 1,
                    _ => stats.status_other += 1,
                }
                if let Some(expected) = assert_status
                    && status != expected
                {
                    stats.errors += 1;
                }
                if !keep_alive {
                    conn = None;
                    applied_io_timeout = None;
                }
            }
            Err(_) => {
                stats.errors += 1;
                conn = None;
                applied_io_timeout = None;
            }
        }
    }

    stats
}

fn open_connection(
    addrs: &[SocketAddr],
    connect_timeout: Duration,
    io_timeout: Duration,
) -> io::Result<BufReader<TcpStream>> {
    let (stream, _) = connect_any_addr(addrs, connect_timeout)?;
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(io_timeout));
    let _ = stream.set_write_timeout(Some(io_timeout));
    Ok(BufReader::with_capacity(16 * 1024, stream))
}

fn clamp_timeouts_for_deadline(
    deadline: Option<Instant>,
    connect_timeout: Duration,
    io_timeout: Duration,
) -> io::Result<(Duration, Duration)> {
    match deadline {
        Some(d) => {
            let remaining = d.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "round deadline reached",
                ));
            }
            let min_step = Duration::from_millis(1);
            Ok((
                connect_timeout.min(remaining).max(min_step),
                io_timeout.min(remaining).max(min_step),
            ))
        }
        None => Ok((connect_timeout, io_timeout)),
    }
}

fn send_and_read_keepalive(
    conn: &mut Option<BufReader<TcpStream>>,
    applied_io_timeout: &mut Option<Duration>,
    addrs: &[SocketAddr],
    request_bytes: &[u8],
    deadline: Option<Instant>,
    connect_timeout: Duration,
    io_timeout: Duration,
) -> io::Result<(u16, u64, bool)> {
    // Allow one transparent reconnect if an idle keep-alive socket was closed by peer.
    for attempt in 0..2 {
        let (eff_connect, eff_io) =
            clamp_timeouts_for_deadline(deadline, connect_timeout, io_timeout)?;
        let was_reused = conn.is_some();
        if conn.is_none() {
            *conn = Some(open_connection(addrs, eff_connect, eff_io)?);
            *applied_io_timeout = Some(eff_io);
        } else if deadline.is_some()
            && (eff_io <= Duration::from_millis(250)
                || applied_io_timeout
                    .is_none_or(|prev| prev.saturating_sub(eff_io) >= Duration::from_millis(100)))
        {
            if let Some(reader) = conn.as_ref() {
                let _ = reader.get_ref().set_read_timeout(Some(eff_io));
                let _ = reader.get_ref().set_write_timeout(Some(eff_io));
            }
            *applied_io_timeout = Some(eff_io);
        }
        let reader = conn.as_mut().expect("connection initialized");
        let write_res = reader.get_mut().write_all(request_bytes);
        if let Err(err) = write_res {
            *conn = None;
            *applied_io_timeout = None;
            if was_reused && attempt == 0 && deadline.is_none_or(|d| Instant::now() < d) {
                continue;
            }
            return Err(err);
        }
        match read_http1_response(reader) {
            Ok(resp) => return Ok(resp),
            Err(err) => {
                *conn = None;
                *applied_io_timeout = None;
                if was_reused
                    && attempt == 0
                    && deadline.is_none_or(|d| Instant::now() < d)
                    && matches!(
                        err.kind(),
                        io::ErrorKind::UnexpectedEof
                            | io::ErrorKind::ConnectionReset
                            | io::ErrorKind::BrokenPipe
                    )
                {
                    continue;
                }
                return Err(err);
            }
        }
    }
    Err(io::Error::other("unreachable keep-alive retry state"))
}

fn read_http1_response<R: BufRead>(reader: &mut R) -> io::Result<(u16, u64, bool)> {
    let mut status_line = String::new();
    let n = reader.read_line(&mut status_line)?;
    if n == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "peer closed connection before status line",
        ));
    }
    let mut parts = status_line.split_whitespace();
    let version = parts
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing HTTP version"))?;
    let status = parts
        .next()
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid HTTP status code"))?;

    let mut content_length: Option<u64> = None;
    let mut chunked = false;
    let mut keep_alive = version != "HTTP/1.0";

    let mut line = String::new();
    loop {
        line.clear();
        let read = reader.read_line(&mut line)?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "EOF while reading HTTP headers",
            ));
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, val)) = trimmed.split_once(':') {
            let value = val.trim();
            if name.eq_ignore_ascii_case("content-length") {
                if let Ok(len) = value.parse::<u64>() {
                    content_length = Some(len);
                }
            } else if name.eq_ignore_ascii_case("transfer-encoding") {
                if value.to_ascii_lowercase().contains("chunked") {
                    chunked = true;
                }
            } else if name.eq_ignore_ascii_case("connection") {
                let lower = value.to_ascii_lowercase();
                if lower.contains("close") {
                    keep_alive = false;
                } else if lower.contains("keep-alive") {
                    keep_alive = true;
                }
            }
        }
    }

    let body_bytes = if matches!(status, 100..=199 | 204 | 304) {
        0
    } else if chunked {
        read_chunked_body(reader)?
    } else if let Some(len) = content_length {
        discard_exact(reader, len)?
    } else {
        // Without framing headers, body runs until EOF; cannot reuse connection.
        keep_alive = false;
        let mut total = 0u64;
        let mut sink = [0u8; 8192];
        loop {
            let r = reader.read(&mut sink)?;
            if r == 0 {
                break;
            }
            total += r as u64;
        }
        total
    };

    Ok((status, body_bytes, keep_alive))
}

fn discard_exact<R: Read>(reader: &mut R, mut remaining: u64) -> io::Result<u64> {
    let mut total = 0u64;
    let mut buf = [0u8; 8192];
    while remaining > 0 {
        let to_read = usize::try_from(remaining)
            .unwrap_or(buf.len())
            .min(buf.len());
        let n = reader.read(&mut buf[..to_read])?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated HTTP response body",
            ));
        }
        remaining -= n as u64;
        total += n as u64;
    }
    Ok(total)
}

fn read_chunked_body<R: BufRead>(reader: &mut R) -> io::Result<u64> {
    let mut total = 0u64;
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "EOF reading chunk size",
            ));
        }
        let size_hex = line.trim().split(';').next().unwrap_or("").trim();
        let chunk_len = u64::from_str_radix(size_hex, 16)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid chunk size"))?;
        if chunk_len == 0 {
            // Drain trailer lines up to the empty terminating line.
            loop {
                line.clear();
                let t = reader.read_line(&mut line)?;
                if t == 0 || line.trim_end_matches(['\r', '\n']).is_empty() {
                    break;
                }
            }
            break;
        }
        total += discard_exact(reader, chunk_len)?;
        // Consume CRLF after chunk data.
        line.clear();
        let _ = reader.read_line(&mut line)?;
    }
    Ok(total)
}

fn compute_latency_summary(
    samples_us: &mut [u64],
) -> (Option<f64>, Option<f64>, Option<f64>, Option<f64>) {
    if samples_us.is_empty() {
        return (None, None, None, None);
    }
    samples_us.sort_unstable();
    let sum: u128 = samples_us.iter().map(|&v| u128::from(v)).sum();
    let mean_ms = (sum as f64 / samples_us.len() as f64) / 1000.0;
    let pct = |q: f64| -> f64 {
        let idx = ((samples_us.len() as f64) * q).ceil().max(1.0) as usize - 1;
        samples_us[idx.min(samples_us.len() - 1)] as f64 / 1000.0
    };
    (
        Some(mean_ms),
        Some(pct(0.50)),
        Some(pct(0.95)),
        Some(pct(0.99)),
    )
}

pub fn aggregate_rounds(rounds: &[RoundMetrics]) -> Result<AggregateStats, String> {
    if rounds.is_empty() {
        return Err("cannot aggregate zero benchmark rounds".to_string());
    }

    let rps_values: Vec<f64> = rounds.iter().map(|r| r.rps).collect();
    let mean_values: Vec<f64> = rounds.iter().filter_map(|r| r.mean_ms).collect();
    let p50_values: Vec<f64> = rounds.iter().filter_map(|r| r.p50_ms).collect();
    let p95_values: Vec<f64> = rounds.iter().filter_map(|r| r.p95_ms).collect();
    let p99_values: Vec<f64> = rounds.iter().filter_map(|r| r.p99_ms).collect();

    Ok(AggregateStats {
        rounds: rounds.len(),
        total_completed: rounds.iter().map(|r| r.completed).sum(),
        total_errors: rounds.iter().map(|r| r.errors).sum(),
        median_rps: median_f64(&rps_values).unwrap_or(0.0),
        mean_rps: mean_f64(&rps_values).unwrap_or(0.0),
        median_mean_ms: median_f64(&mean_values),
        median_p50_ms: median_f64(&p50_values),
        median_p95_ms: median_f64(&p95_values),
        median_p99_ms: median_f64(&p99_values),
        mean_p50_ms: mean_f64(&p50_values),
        mean_p95_ms: mean_f64(&p95_values),
        mean_p99_ms: mean_f64(&p99_values),
        status_2xx: rounds.iter().map(|r| r.status_2xx).sum(),
        status_3xx: rounds.iter().map(|r| r.status_3xx).sum(),
        status_4xx: rounds.iter().map(|r| r.status_4xx).sum(),
        status_5xx: rounds.iter().map(|r| r.status_5xx).sum(),
        status_other: rounds.iter().map(|r| r.status_other).sum(),
        total_bytes: rounds.iter().map(|r| r.bytes).sum(),
    })
}

fn median_f64(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        Some(sorted[mid])
    } else {
        Some((sorted[mid - 1] + sorted[mid]) / 2.0)
    }
}

fn mean_f64(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    Some(values.iter().sum::<f64>() / values.len() as f64)
}

fn pct_delta(baseline: f64, candidate: f64) -> f64 {
    if baseline == 0.0 {
        0.0
    } else {
        ((candidate - baseline) / baseline) * 100.0
    }
}

fn opt_pct_delta(baseline: Option<f64>, candidate: Option<f64>) -> Option<f64> {
    match (baseline, candidate) {
        (Some(b), Some(c)) if b > 0.0 => Some(pct_delta(b, c)),
        _ => None,
    }
}

/// Compare a baseline report (e.g. Linux VM) against a candidate (e.g. GranOS).
pub fn compare_reports(baseline: &BenchReport, candidate: &BenchReport) -> ComparisonReport {
    ComparisonReport {
        label: candidate.spec.label.clone(),
        baseline_tier: baseline.spec.tier.clone(),
        candidate_tier: candidate.spec.tier.clone(),
        baseline_median_rps: baseline.aggregate.median_rps,
        candidate_median_rps: candidate.aggregate.median_rps,
        rps_delta_pct: pct_delta(
            baseline.aggregate.median_rps,
            candidate.aggregate.median_rps,
        ),
        baseline_p50_ms: baseline.aggregate.median_p50_ms,
        candidate_p50_ms: candidate.aggregate.median_p50_ms,
        p50_delta_pct: opt_pct_delta(
            baseline.aggregate.median_p50_ms,
            candidate.aggregate.median_p50_ms,
        ),
        baseline_p95_ms: baseline.aggregate.median_p95_ms,
        candidate_p95_ms: candidate.aggregate.median_p95_ms,
        p95_delta_pct: opt_pct_delta(
            baseline.aggregate.median_p95_ms,
            candidate.aggregate.median_p95_ms,
        ),
        baseline_p99_ms: baseline.aggregate.median_p99_ms,
        candidate_p99_ms: candidate.aggregate.median_p99_ms,
        p99_delta_pct: opt_pct_delta(
            baseline.aggregate.median_p99_ms,
            candidate.aggregate.median_p99_ms,
        ),
        baseline_errors: baseline.aggregate.total_errors,
        candidate_errors: candidate.aggregate.total_errors,
    }
}

/// Render a single benchmark report as a Markdown summary table.
pub fn render_bench_markdown(report: &BenchReport) -> String {
    let agg = &report.aggregate;
    format!(
        "| Tier | Label | Rounds | Median RPS | Mean RPS | p50 (ms) | p95 (ms) | p99 (ms) | Errors | 2xx |\n\
         | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |\n\
         | {} | {} | {} | {:.1} | {:.1} | {} | {} | {} | {} | {} |\n",
        report.spec.tier,
        report.spec.label,
        agg.rounds,
        agg.median_rps,
        agg.mean_rps,
        fmt_opt_ms(agg.median_p50_ms),
        fmt_opt_ms(agg.median_p95_ms),
        fmt_opt_ms(agg.median_p99_ms),
        agg.total_errors,
        agg.status_2xx,
    )
}

/// Render one or more baseline-vs-candidate comparisons as a Markdown table.
pub fn render_comparison_markdown(comparisons: &[ComparisonReport]) -> String {
    let mut out = String::from(
        "| Label | Baseline | Candidate | Base RPS | Cand RPS | RPS Delta | Base p50 | Cand p50 | Base p95 | Cand p95 | Base p99 | Cand p99 | Errors (B/C) |\n\
         | --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |\n",
    );
    for c in comparisons {
        out.push_str(&format!(
            "| {} | {} | {} | {:.1} | {:.1} | {:+.1}% | {} | {} | {} | {} | {} | {} | {}/{} |\n",
            c.label,
            c.baseline_tier,
            c.candidate_tier,
            c.baseline_median_rps,
            c.candidate_median_rps,
            c.rps_delta_pct,
            fmt_opt_ms(c.baseline_p50_ms),
            fmt_opt_ms(c.candidate_p50_ms),
            fmt_opt_ms(c.baseline_p95_ms),
            fmt_opt_ms(c.candidate_p95_ms),
            fmt_opt_ms(c.baseline_p99_ms),
            fmt_opt_ms(c.candidate_p99_ms),
            c.baseline_errors,
            c.candidate_errors,
        ));
    }
    out
}

fn fmt_opt_ms(v: Option<f64>) -> String {
    match v {
        Some(ms) => format!("{ms:.2}"),
        None => "-".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::net::TcpListener;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn parses_content_length_and_chunked_http1_responses() {
        let raw_cl = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello";
        let mut cursor = Cursor::new(raw_cl.as_slice());
        let (status, bytes, ka) = read_http1_response(&mut cursor).unwrap();
        assert_eq!((status, bytes, ka), (200, 5, true));

        let raw_chunked =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n4\r\ngran\r\n2\r\nos\r\n0\r\n\r\n";
        let mut cursor2 = Cursor::new(raw_chunked.as_slice());
        let (status2, bytes2, ka2) = read_http1_response(&mut cursor2).unwrap();
        assert_eq!((status2, bytes2, ka2), (200, 6, false));
    }

    #[test]
    fn executes_keepalive_benchmark_against_local_http_server() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);

        let server = thread::spawn(move || {
            let mut handlers = Vec::new();
            while !stop_srv.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_nodelay(true);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        handlers.push(thread::spawn(move || {
                            let mut reader = BufReader::new(stream);
                            let mut line = String::new();
                            loop {
                                line.clear();
                                match reader.read_line(&mut line) {
                                    Ok(0) | Err(_) => break,
                                    Ok(_) => {}
                                }
                                // Drain request headers.
                                loop {
                                    line.clear();
                                    match reader.read_line(&mut line) {
                                        Ok(0) | Err(_) => return,
                                        Ok(_) if line == "\r\n" || line == "\n" => break,
                                        Ok(_) => {}
                                    }
                                }
                                let reply = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: keep-alive\r\n\r\nok";
                                if reader.get_mut().write_all(reply).is_err() {
                                    break;
                                }
                            }
                        }));
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
            for h in handlers {
                let _ = h.join();
            }
        });

        let spec = BenchSpec {
            label: "local-health".to_string(),
            tier: "local".to_string(),
            url: format!("http://{addr}/health"),
            host_header: Some("bench.local".to_string()),
            extra_headers: vec!["X-Test: 1".to_string()],
            concurrency: 4,
            requests: Some(80),
            duration_secs: None,
            warmup_duration_secs: None,
            warmup_requests: Some(10),
            rounds: 2,
            connect_timeout_secs: 2,
            max_time_secs: 5,
            assert_status: Some(200),
        };

        let report = execute_bench(&spec).unwrap();
        assert_eq!(report.rounds.len(), 2);
        assert_eq!(report.aggregate.total_completed, 160);
        assert_eq!(report.aggregate.status_2xx, 160);
        assert_eq!(report.aggregate.total_errors, 0);
        assert_eq!(report.aggregate.total_bytes, 320);
        assert!(report.aggregate.median_rps > 0.0);
        assert!(report.aggregate.median_p50_ms.is_some());
        assert!(report.aggregate.median_p99_ms.is_some());

        // Mismatched assert_status accounts every mismatch as an error.
        let bad_status_spec = BenchSpec {
            assert_status: Some(204),
            requests: Some(12),
            warmup_requests: Some(0),
            warmup_duration_secs: None,
            rounds: 1,
            ..spec
        };
        let bad_report = execute_bench(&bad_status_spec).unwrap();
        assert_eq!(bad_report.aggregate.total_completed, 12);
        assert_eq!(bad_report.aggregate.total_errors, 12);

        stop.store(true, Ordering::Relaxed);
        server.join().unwrap();
    }

    #[test]
    fn aggregates_and_compares_tiers_into_markdown() {
        let mk_round = |rps: f64, p50: f64, p95: f64, p99: f64| RoundMetrics {
            completed: 5000,
            errors: 0,
            elapsed_ms: 1000.0,
            rps,
            mean_ms: Some(p50 * 0.9),
            p50_ms: Some(p50),
            p95_ms: Some(p95),
            p99_ms: Some(p99),
            status_2xx: 5000,
            status_3xx: 0,
            status_4xx: 0,
            status_5xx: 0,
            status_other: 0,
            bytes: 100_000,
        };

        let base_rounds = vec![
            mk_round(4000.0, 2.0, 5.0, 10.0),
            mk_round(4200.0, 1.9, 4.8, 9.5),
            mk_round(4100.0, 2.1, 5.1, 10.2),
        ];
        let cand_rounds = vec![
            mk_round(3600.0, 2.4, 6.0, 12.0),
            mk_round(3800.0, 2.3, 5.8, 11.5),
            mk_round(3690.0, 2.5, 6.2, 12.5),
        ];

        let base = BenchReport {
            spec: BenchSpec {
                label: "http-health".to_string(),
                tier: "linux-kvm".to_string(),
                ..BenchSpec::default()
            },
            aggregate: aggregate_rounds(&base_rounds).unwrap(),
            rounds: base_rounds,
        };
        let cand = BenchReport {
            spec: BenchSpec {
                label: "http-health".to_string(),
                tier: "gran-kvm".to_string(),
                ..BenchSpec::default()
            },
            aggregate: aggregate_rounds(&cand_rounds).unwrap(),
            rounds: cand_rounds,
        };

        assert!((base.aggregate.median_rps - 4100.0).abs() < 0.01);
        assert!((cand.aggregate.median_rps - 3690.0).abs() < 0.01);

        let cmp = compare_reports(&base, &cand);
        assert!((cmp.rps_delta_pct - (-10.0)).abs() < 0.01);

        let md = render_comparison_markdown(&[cmp]);
        assert!(md.contains("| http-health | linux-kvm | gran-kvm | 4100.0 | 3690.0 | -10.0% |"));
        let single_md = render_bench_markdown(&cand);
        assert!(single_md.contains("| gran-kvm | http-health | 3 | 3690.0 |"));
    }

    #[test]
    fn duration_round_clamps_io_timeout_to_remaining_deadline() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let _accepted = listener.accept();
            // Hold open far longer than the round duration.
            thread::sleep(Duration::from_millis(1200));
        });

        let req = Arc::new(build_http1_request("/health", "127.0.0.1", &[]).unwrap());
        let start = Instant::now();
        let metrics = run_round(
            Arc::new(vec![addr]),
            req,
            1,
            RoundStop::Duration(Duration::from_millis(150)),
            Duration::from_secs(5),
            Duration::from_secs(15),
            Some(200),
        )
        .unwrap();
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_millis(750),
            "duration round overran deadline due to unclamped io_timeout: {elapsed:?}"
        );
        assert!(metrics.errors >= 1);
        server.join().unwrap();
    }

    #[test]
    fn bench_connects_via_localhost_to_ipv4_only_listener() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            for _ in 0..4 {
                line.clear();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                loop {
                    line.clear();
                    let n = reader.read_line(&mut line).unwrap_or(0);
                    if n == 0 || line == "\r\n" || line == "\n" {
                        break;
                    }
                }
                let reply =
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: keep-alive\r\n\r\nok";
                if reader.get_mut().write_all(reply).is_err() {
                    break;
                }
            }
        });

        let spec = BenchSpec {
            label: "localhost-v4".to_string(),
            tier: "local".to_string(),
            url: format!("http://localhost:{port}/health"),
            concurrency: 1,
            requests: Some(4),
            duration_secs: None,
            warmup_duration_secs: Some(0),
            warmup_requests: None,
            rounds: 1,
            connect_timeout_secs: 2,
            max_time_secs: 5,
            assert_status: Some(200),
            ..BenchSpec::default()
        };
        let report = execute_bench(&spec).unwrap();
        assert_eq!(report.aggregate.total_completed, 4);
        assert_eq!(report.aggregate.total_errors, 0);
        server.join().unwrap();
    }
}
