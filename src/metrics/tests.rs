// SPDX-License-Identifier: Apache-2.0

use std::sync::mpsc;

use tokio::sync::Semaphore;

use super::*;
use crate::metrics_http::exposition;

/// A slot of a semaphore with room for one.
fn slot(metrics: &Arc<Metrics>) -> Slot {
    let permits = Arc::new(Semaphore::new(1));
    Slot::new(permits.try_acquire_owned().expect("a permit"), metrics)
}

/// Every number has a value of its own, so that two that were mixed up show.
fn distinct() -> Arc<Metrics> {
    let metrics = Metrics::new();
    for (counter, value) in [
        (&metrics.parses_started, 2),
        (&metrics.parses_completed, 3),
        (&metrics.parses_cancelled, 4),
        (&metrics.parses_rejected, 5),
        (&metrics.parses_in_flight, 6),
        (&metrics.records_emitted, 7),
        (&metrics.bytes_received, 8),
        (&metrics.byte_cap_hits, 9),
        (&metrics.fold_rows_dropped, 10),
    ] {
        Metrics::add(counter, value);
    }
    for (value, (code, _)) in (11..).zip(FAILURE_CODES) {
        Metrics::add(metrics.failures(code), value);
    }
    metrics
}

#[test]
fn the_line_carries_every_counter() {
    assert_eq!(
        distinct().line(),
        "grpc-ebcdic metrics: parses{started=2,completed=3,failed=81,rejected=5,cancelled=4,\
         timed_out=14,in_flight=6} records=7 bytes=8 byte_cap_hits=9 fold_rows_dropped=10 \
         failed{InvalidArgument=11,Unimplemented=12,ResourceExhausted=13,DeadlineExceeded=14,\
         Internal=15,Other=16}"
    );
}

#[test]
fn prometheus_gets_every_number_with_its_type() {
    let metrics = distinct();
    metrics.parse_micros.observe(&DURATION_BOUNDS, 5_000);
    metrics.parse_micros.observe(&DURATION_BOUNDS, 5_001);
    metrics.parse_micros.observe(&DURATION_BOUNDS, 400_000_000);
    metrics.records_per_parse.observe(&RECORD_BOUNDS, 0);
    metrics.records_per_parse.observe(&RECORD_BOUNDS, 70);
    let text = exposition(&metrics);
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.starts_with("# HELP "))
        .collect();
    assert_eq!(
        lines,
        [
            "# TYPE grpc_ebcdic_parses_started_total counter",
            "grpc_ebcdic_parses_started_total 2",
            "# TYPE grpc_ebcdic_parses_completed_total counter",
            "grpc_ebcdic_parses_completed_total 3",
            "# TYPE grpc_ebcdic_parses_failed_total counter",
            "grpc_ebcdic_parses_failed_total{code=\"InvalidArgument\"} 11",
            "grpc_ebcdic_parses_failed_total{code=\"Unimplemented\"} 12",
            "grpc_ebcdic_parses_failed_total{code=\"ResourceExhausted\"} 13",
            "grpc_ebcdic_parses_failed_total{code=\"DeadlineExceeded\"} 14",
            "grpc_ebcdic_parses_failed_total{code=\"Internal\"} 15",
            "grpc_ebcdic_parses_failed_total{code=\"Other\"} 16",
            "# TYPE grpc_ebcdic_parses_cancelled_total counter",
            "grpc_ebcdic_parses_cancelled_total 4",
            "# TYPE grpc_ebcdic_parses_timed_out_total counter",
            "grpc_ebcdic_parses_timed_out_total 14",
            "# TYPE grpc_ebcdic_parses_rejected_total counter",
            "grpc_ebcdic_parses_rejected_total 5",
            "# TYPE grpc_ebcdic_parses_in_flight gauge",
            "grpc_ebcdic_parses_in_flight 6",
            "# TYPE grpc_ebcdic_records_emitted_total counter",
            "grpc_ebcdic_records_emitted_total 7",
            "# TYPE grpc_ebcdic_bytes_received_total counter",
            "grpc_ebcdic_bytes_received_total 8",
            "# TYPE grpc_ebcdic_byte_cap_hits_total counter",
            "grpc_ebcdic_byte_cap_hits_total 9",
            "# TYPE grpc_ebcdic_fold_rows_dropped_total counter",
            "grpc_ebcdic_fold_rows_dropped_total 10",
            "# TYPE grpc_ebcdic_parse_duration_seconds histogram",
            "grpc_ebcdic_parse_duration_seconds_bucket{le=\"0.005\"} 1",
            "grpc_ebcdic_parse_duration_seconds_bucket{le=\"0.025\"} 2",
            "grpc_ebcdic_parse_duration_seconds_bucket{le=\"0.1\"} 2",
            "grpc_ebcdic_parse_duration_seconds_bucket{le=\"0.5\"} 2",
            "grpc_ebcdic_parse_duration_seconds_bucket{le=\"2.5\"} 2",
            "grpc_ebcdic_parse_duration_seconds_bucket{le=\"10\"} 2",
            "grpc_ebcdic_parse_duration_seconds_bucket{le=\"60\"} 2",
            "grpc_ebcdic_parse_duration_seconds_bucket{le=\"300\"} 2",
            "grpc_ebcdic_parse_duration_seconds_bucket{le=\"+Inf\"} 3",
            "grpc_ebcdic_parse_duration_seconds_sum 400.010001",
            "grpc_ebcdic_parse_duration_seconds_count 3",
            "# TYPE grpc_ebcdic_records_per_parse histogram",
            "grpc_ebcdic_records_per_parse_bucket{le=\"0\"} 1",
            "grpc_ebcdic_records_per_parse_bucket{le=\"10\"} 1",
            "grpc_ebcdic_records_per_parse_bucket{le=\"100\"} 2",
            "grpc_ebcdic_records_per_parse_bucket{le=\"1000\"} 2",
            "grpc_ebcdic_records_per_parse_bucket{le=\"10000\"} 2",
            "grpc_ebcdic_records_per_parse_bucket{le=\"100000\"} 2",
            "grpc_ebcdic_records_per_parse_bucket{le=\"1000000\"} 2",
            "grpc_ebcdic_records_per_parse_bucket{le=\"10000000\"} 2",
            "grpc_ebcdic_records_per_parse_bucket{le=\"+Inf\"} 2",
            "grpc_ebcdic_records_per_parse_sum 70",
            "grpc_ebcdic_records_per_parse_count 2",
        ]
    );
    assert_eq!(
        text.lines().filter(|l| l.starts_with("# HELP ")).count(),
        13
    );
}

#[test]
fn a_call_ends_once_and_an_unended_one_is_cancelled() {
    let metrics = Metrics::new();
    let ends = |end: &dyn Fn(&Call)| end(&Call::start(&metrics));
    ends(&|call| {
        call.failed(Code::Unimplemented);
        call.failed(Code::Internal);
        call.completed();
    });
    ends(&|call| {
        call.completed();
        call.failed(Code::Internal);
    });
    ends(&|call| call.failed(Code::OutOfRange));
    ends(&|_| {});
    let counted = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
    assert_eq!(counted(&metrics.parses_started), 4);
    assert_eq!(counted(&metrics.parses_completed), 1);
    assert_eq!(counted(&metrics.parses_cancelled), 1);
    assert_eq!(metrics.failed(), 2);
    assert_eq!(metrics.failed_with(Code::Unimplemented), 1);
    // A code without a counter of its own is under the last one.
    assert_eq!(metrics.failed_with(Code::Unknown), 1);
}

#[test]
fn a_slot_counts_what_its_call_did() {
    let metrics = Metrics::new();
    let mut held = slot(&metrics);
    assert_eq!(read(&metrics.parses_in_flight), 1);
    held.record();
    held.record();
    assert_eq!(read(&metrics.records_emitted), 2);
    assert_eq!(read(&metrics.records_per_parse.sum), 0);
    drop(held);
    assert_eq!(read(&metrics.parses_in_flight), 0);
    assert_eq!(read(&metrics.records_per_parse.sum), 2);
    assert_eq!(read(&metrics.records_per_parse.buckets[1]), 1);
}

/// A log that takes one line and then stops, until its other end is dropped.
struct Stuck {
    lines: mpsc::Sender<()>,
    release: mpsc::Receiver<()>,
}

impl Write for Stuck {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.lines.send(()).map_err(std::io::Error::other)?;
        self.release.recv().map_err(std::io::Error::other)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The runtime has one thread. A reporter that waited for its log on it would
/// stop everything else there, the shutdown too.
#[test]
fn a_log_that_nobody_reads_stops_only_the_reporter() {
    let (lines, printed) = mpsc::channel();
    let (_unread, release) = mpsc::channel();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("a runtime");
    let (done, finished) = mpsc::channel();
    thread::spawn(move || {
        runtime.block_on(async {
            Metrics::new()
                .report_to(Stuck { lines, release }, Duration::from_millis(1))
                .expect("a thread");
            tokio::time::sleep(Duration::from_millis(100)).await;
        });
        drop(runtime);
        done.send(()).expect("the test waits");
    });
    printed
        .recv_timeout(Duration::from_secs(10))
        .expect("a line was begun");
    finished
        .recv_timeout(Duration::from_secs(10))
        .expect("the runtime goes on and ends");
}
