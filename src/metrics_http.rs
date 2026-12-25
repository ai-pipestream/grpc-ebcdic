// SPDX-License-Identifier: Apache-2.0

//! The counters for Prometheus, over HTTP.
//!
//! Off unless `GRPC_EBCDIC_METRICS_ADDR` names an address. It answers one kind
//! of request, `GET /metrics`, one request to a connection, so it needs no web
//! framework: the head of a request is read up to a small bound, and whoever
//! is slower than [`REQUEST_TIMEOUT`] is cut off.

use std::fmt::Write as _;
use std::sync::{Arc, Weak};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;

use crate::metrics::Metrics;

/// Longest a connection may take, from its first byte to its last.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// Largest request head that is read.
const MAX_HEAD: usize = 8 * 1024;

/// Connections served at once. More wait in the queue of the listener.
const MAX_CONNECTIONS: usize = 16;

/// How long to wait after a connection could not be accepted, which happens
/// when the process is out of file descriptors.
const ACCEPT_PAUSE: Duration = Duration::from_millis(500);

/// What Prometheus calls its text format.
const TEXT_FORMAT: &str = "text/plain; version=0.0.4; charset=utf-8";

/// Serve the counters on `listener` until they are gone.
pub async fn serve(listener: TcpListener, metrics: Weak<Metrics>) {
    let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    loop {
        let Ok(slot) = Arc::clone(&slots).acquire_owned().await else {
            return;
        };
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(error) => {
                eprintln!("grpc-ebcdic metrics: no connection accepted: {error}");
                tokio::time::sleep(ACCEPT_PAUSE).await;
                continue;
            }
        };
        let Some(metrics) = metrics.upgrade() else {
            return;
        };
        tokio::spawn(async move {
            // A scraper that has gone or is too slow gets nothing, and there
            // is nobody else to tell.
            let _ = tokio::time::timeout(REQUEST_TIMEOUT, answer(stream, &metrics)).await;
            drop(slot);
        });
    }
}

/// Read one request and answer it.
async fn answer(mut stream: TcpStream, metrics: &Metrics) -> std::io::Result<()> {
    let head = read_head(&mut stream).await?;
    let response = respond(head.as_deref(), metrics);
    stream.write_all(response.as_bytes()).await?;
    stream.shutdown().await
}

/// The head of a request, up to its blank line. `None` when it is longer than
/// [`MAX_HEAD`] or ends before that.
async fn read_head(stream: &mut TcpStream) -> std::io::Result<Option<Vec<u8>>> {
    let mut head = Vec::new();
    let mut chunk = [0; 1024];
    while head.len() < MAX_HEAD {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Ok(None);
        }
        // The blank line may lie across two reads.
        let from = head.len().saturating_sub(3);
        head.extend_from_slice(&chunk[..read]);
        if head[from..].windows(4).any(|end| end == b"\r\n\r\n") {
            return Ok(Some(head));
        }
    }
    Ok(None)
}

/// The whole response to a request with this head.
fn respond(head: Option<&[u8]>, metrics: &Metrics) -> String {
    let line = head.and_then(|head| {
        let line = head.split(|byte| *byte == b'\r').next()?;
        let mut words = std::str::from_utf8(line).ok()?.split(' ');
        let request = (words.next()?, words.next()?);
        let version = words.next()?;
        (version.starts_with("HTTP/1.") && words.next().is_none()).then_some(request)
    });
    let Some((method, target)) = line else {
        return response("400 Bad Request", "", "not an HTTP request\n");
    };
    let path = target.split('?').next().unwrap_or(target);
    if path != "/metrics" {
        return response("404 Not Found", "", "the counters are at /metrics\n");
    }
    if method != "GET" {
        return response("405 Method Not Allowed", "Allow: GET\r\n", "use GET\n");
    }
    response("200 OK", "", &exposition(metrics))
}

fn response(status: &str, headers: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: {TEXT_FORMAT}\r\nContent-Length: {}\r\n{headers}\
         Connection: close\r\n\r\n{body}",
        body.len()
    )
}

/// Every number in the text format of Prometheus, each as `grpc_ebcdic_<name>`.
#[must_use]
pub fn exposition(metrics: &Metrics) -> String {
    let mut text = String::new();
    for metric in metrics.all() {
        let name = metric.name;
        // Writing to a String cannot fail.
        let _ = writeln!(
            text,
            "# HELP grpc_ebcdic_{name} {}\n# TYPE grpc_ebcdic_{name} {}",
            metric.help, metric.kind
        );
        for sample in metric.samples {
            let _ = write!(text, "grpc_ebcdic_{name}{}", sample.suffix);
            if let Some((label, value)) = sample.label {
                let _ = write!(text, "{{{label}=\"{value}\"}}");
            }
            let _ = writeln!(text, " {}", sample.value);
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status_line(request: &[u8]) -> String {
        let response = respond(Some(request), &Metrics::default());
        response.split("\r\n").next().unwrap_or_default().to_owned()
    }

    #[test]
    fn only_a_get_of_the_metrics_is_answered_with_them() {
        for (request, status) in [
            ("GET /metrics HTTP/1.1\r\n\r\n", "200 OK"),
            ("GET /metrics?x=1 HTTP/1.0\r\n\r\n", "200 OK"),
            ("POST /metrics HTTP/1.1\r\n\r\n", "405 Method Not Allowed"),
            ("GET / HTTP/1.1\r\n\r\n", "404 Not Found"),
            ("GET /metrics\r\n\r\n", "400 Bad Request"),
            ("GET /metrics HTTP/2.0\r\n\r\n", "400 Bad Request"),
            ("\r\n\r\n", "400 Bad Request"),
        ] {
            let line = status_line(request.as_bytes());
            assert_eq!(line, format!("HTTP/1.1 {status}"), "{request:?}");
        }
        assert_eq!(
            status_line(b"GET /\xff HTTP/1.1\r\n\r\n"),
            "HTTP/1.1 400 Bad Request"
        );
        assert!(respond(None, &Metrics::default()).starts_with("HTTP/1.1 400"));
    }

    #[test]
    fn the_length_is_the_length_of_the_body() {
        let response = respond(Some(b"GET /metrics HTTP/1.1\r\n\r\n"), &Metrics::default());
        let (head, body) = response.split_once("\r\n\r\n").expect("a blank line");
        let length = format!("\r\nContent-Length: {}\r\n", body.len());
        assert!(head.contains(&length), "{head}");
    }
}
