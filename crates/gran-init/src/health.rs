// SPDX-FileCopyrightText: Copyright 2026 Alexander Orlov <info@lifub.com>

//! Pure-`std` HTTP/1.1 health polling and in-guest smoke checks.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::thread;
use std::time::{Duration, Instant};

/// Minimal HTTP/1.1 response returned by [`http_get`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status_code: u16,
    pub body: String,
}

/// Issue a single cleartext HTTP/1.1 GET request over raw `TcpStream`.
pub fn http_get(
    addr: SocketAddr,
    host_header: &str,
    path: &str,
    timeout: Duration,
) -> Result<HttpResponse, String> {
    let mut stream =
        TcpStream::connect_timeout(&addr, timeout).map_err(|e| format!("connect {addr}: {e}"))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));

    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {host_header}\r\nUser-Agent: gran-init\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|e| format!("write {addr}{path}: {e}"))?;
    stream
        .flush()
        .map_err(|e| format!("flush {addr}{path}: {e}"))?;

    let mut raw = Vec::with_capacity(1024);
    let mut buf = [0u8; 4096];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&buf[..n]);
                // Health responses are tiny; bound memory cleanly.
                if raw.len() >= 64 * 1024 {
                    break;
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) && !raw.is_empty() =>
            {
                break;
            }
            Err(e) => return Err(format!("read {addr}{path}: {e}")),
        }
    }

    parse_http_response(&raw)
}

/// Parse an HTTP/1.x status code and body from raw wire bytes.
pub fn parse_http_response(raw: &[u8]) -> Result<HttpResponse, String> {
    let text = String::from_utf8_lossy(raw);
    let first_line = text
        .lines()
        .next()
        .ok_or_else(|| "empty HTTP response".to_string())?;
    let mut parts = first_line.split_whitespace();
    let version = parts
        .next()
        .ok_or_else(|| format!("malformed HTTP status line: {first_line:?}"))?;
    if !version.starts_with("HTTP/1.") {
        return Err(format!("unexpected HTTP version in {first_line:?}"));
    }
    let code_str = parts
        .next()
        .ok_or_else(|| format!("missing HTTP status code in {first_line:?}"))?;
    let status_code = code_str
        .parse::<u16>()
        .map_err(|e| format!("invalid HTTP status code {code_str:?}: {e}"))?;

    let body = if let Some((_, b)) = text.split_once("\r\n\r\n") {
        b.to_string()
    } else if let Some((_, b)) = text.split_once("\n\n") {
        b.to_string()
    } else {
        String::new()
    };

    Ok(HttpResponse { status_code, body })
}

/// Compute the stepped readiness-poll backoff in milliseconds for a 1-indexed
/// retry attempt: `1 -> 2 -> 5 -> 10 -> 25 ms`.
pub fn poll_backoff_ms(attempt: u32) -> u64 {
    match attempt {
        0..=10 => 1,
        11..=20 => 2,
        21..=35 => 5,
        36..=55 => 10,
        _ => 25,
    }
}

/// Format a timeout duration without truncating sub-second budgets to `0s`.
fn format_timeout_duration(timeout: Duration) -> String {
    if timeout < Duration::from_secs(1) {
        format!("{}ms", timeout.as_millis())
    } else if timeout.subsec_millis() == 0 {
        format!("{}s", timeout.as_secs())
    } else {
        format!("{:.2}s", timeout.as_secs_f64())
    }
}

/// Poll `GET <path>` on `addr` until HTTP 200 is observed or `timeout` expires.
/// `abort_check` lets the supervisor stop early if a child exits prematurely.
pub fn wait_for_http_200<F>(
    addr: SocketAddr,
    host_header: &str,
    path: &str,
    timeout: Duration,
    mut abort_check: F,
) -> Result<HttpResponse, String>
where
    F: FnMut() -> Result<(), String>,
{
    let deadline = Instant::now() + timeout;
    let max_per_attempt = Duration::from_secs(2);
    let mut attempt: u32 = 0;

    loop {
        abort_check()?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(format!(
                "timed out after {} waiting for HTTP 200 from {addr}{path}: readiness budget exhausted",
                format_timeout_duration(timeout)
            ));
        }
        let per_attempt = remaining.min(max_per_attempt);
        let last_err = match http_get(addr, host_header, path, per_attempt) {
            Ok(resp) if resp.status_code == 200 => return Ok(resp),
            Ok(resp) => format!("HTTP {} from {addr}{path}", resp.status_code),
            Err(err) => err,
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(format!(
                "timed out after {} waiting for HTTP 200 from {addr}{path}: {last_err}",
                format_timeout_duration(timeout)
            ));
        }
        attempt = attempt.saturating_add(1);
        let sleep_for = Duration::from_millis(poll_backoff_ms(attempt)).min(remaining);
        thread::sleep(sleep_for);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn parses_valid_and_rejects_malformed_http_responses() {
        let resp = parse_http_response(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\n\r\nok",
        )
        .unwrap();
        assert_eq!(resp.status_code, 200);
        assert_eq!(resp.body, "ok");

        let resp_lf = parse_http_response(b"HTTP/1.0 503 Service Unavailable\n\nwait").unwrap();
        assert_eq!(resp_lf.status_code, 503);
        assert_eq!(resp_lf.body, "wait");

        assert!(parse_http_response(b"").is_err());
        assert!(parse_http_response(b"NOT_HTTP 200 OK\r\n\r\n").is_err());
    }

    #[test]
    fn wait_for_http_200_succeeds_after_initial_503() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server = thread::spawn(move || {
            for (idx, stream) in listener.incoming().take(2).enumerate() {
                let mut stream = stream.unwrap();
                let mut req_buf = [0u8; 512];
                let _ = stream.read(&mut req_buf);
                let reply = if idx == 0 {
                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 4\r\n\r\nbusy".as_slice()
                } else {
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".as_slice()
                };
                stream.write_all(reply).unwrap();
            }
        });

        let resp = wait_for_http_200(addr, "127.0.0.1", "/health", Duration::from_secs(5), || {
            Ok(())
        })
        .unwrap();
        assert_eq!(resp.status_code, 200);
        assert_eq!(resp.body, "ok");
        server.join().unwrap();
    }

    #[test]
    fn poll_backoff_ladder_steps_1_2_5_10_25_ms() {
        assert_eq!(poll_backoff_ms(1), 1);
        assert_eq!(poll_backoff_ms(10), 1);
        assert_eq!(poll_backoff_ms(11), 2);
        assert_eq!(poll_backoff_ms(20), 2);
        assert_eq!(poll_backoff_ms(21), 5);
        assert_eq!(poll_backoff_ms(35), 5);
        assert_eq!(poll_backoff_ms(36), 10);
        assert_eq!(poll_backoff_ms(55), 10);
        assert_eq!(poll_backoff_ms(56), 25);
        assert_eq!(poll_backoff_ms(u32::MAX), 25);
    }

    #[test]
    fn wait_for_http_200_aborts_immediately_when_child_dies() {
        let addr: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let err = wait_for_http_200(addr, "127.0.0.1", "/health", Duration::from_secs(5), || {
            Err("child exited early".to_string())
        })
        .unwrap_err();
        assert!(err.contains("child exited early"));
    }

    #[test]
    fn wait_for_http_200_clamps_attempt_timeout_and_formats_subsecond_budgets() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let start = Instant::now();
        let err =
            wait_for_http_200(addr, "127.0.0.1", "/health", Duration::ZERO, || Ok(())).unwrap_err();
        assert!(start.elapsed() < Duration::from_millis(200));
        assert!(err.contains("after 0ms"));

        let silent = TcpListener::bind("127.0.0.1:0").unwrap();
        let silent_addr = silent.local_addr().unwrap();
        let server = thread::spawn(move || {
            let _accepted = silent.accept();
            thread::sleep(Duration::from_millis(400));
        });

        let start = Instant::now();
        let err = wait_for_http_200(
            silent_addr,
            "127.0.0.1",
            "/health",
            Duration::from_millis(120),
            || Ok(()),
        )
        .unwrap_err();
        assert!(
            start.elapsed() < Duration::from_millis(600),
            "sub-second timeout overran budget: {:?}",
            start.elapsed()
        );
        assert!(
            err.contains("after 120ms"),
            "expected ms formatting, got: {err}"
        );
        server.join().unwrap();
    }
}
