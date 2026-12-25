// SPDX-License-Identifier: Apache-2.0

//! Process counters and the interval line they are printed on.
//!
//! One line on stdout every N seconds, which a container's log collector can
//! already read. [`crate::metrics_http`] serves the same numbers to Prometheus
//! where an operator asks for it.
//!
//! Relaxed ordering throughout: these are read by a printer and by tests, and
//! order nothing between the parses that bump them.

use std::fmt::Write as _;
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use tokio::sync::OwnedSemaphorePermit;
use tonic::Code;

/// The status codes a failed call is counted under. One that the service has
/// no reason of its own for is counted under the last.
const FAILURE_CODES: [(Code, &str); 6] = [
    (Code::InvalidArgument, "InvalidArgument"),
    (Code::Unimplemented, "Unimplemented"),
    (Code::ResourceExhausted, "ResourceExhausted"),
    (Code::DeadlineExceeded, "DeadlineExceeded"),
    (Code::Internal, "Internal"),
    (Code::Unknown, "Other"),
];

/// Upper bounds of the [`Metrics::parse_micros`] buckets, five milliseconds to
/// five minutes, with the seconds Prometheus is told.
const DURATION_BOUNDS: [(u64, &str); 8] = [
    (5_000, "0.005"),
    (25_000, "0.025"),
    (100_000, "0.1"),
    (500_000, "0.5"),
    (2_500_000, "2.5"),
    (10_000_000, "10"),
    (60_000_000, "60"),
    (300_000_000, "300"),
];

/// Upper bounds of the [`Metrics::records_per_parse`] buckets.
const RECORD_BOUNDS: [(u64, &str); 8] = [
    (0, "0"),
    (10, "10"),
    (100, "100"),
    (1_000, "1000"),
    (10_000, "10000"),
    (100_000, "100000"),
    (1_000_000, "1000000"),
    (10_000_000, "10000000"),
];

/// Counters shared by every in-flight parse.
///
/// Every call that is given a parse slot counts as started, and ends as
/// exactly one of completed, failed and cancelled.
#[derive(Debug, Default)]
pub struct Metrics {
    /// Calls that were given a parse slot.
    pub parses_started: AtomicU64,
    /// Calls whose trailer went out.
    pub parses_completed: AtomicU64,
    /// Calls that ended with a gRPC error, by [`FAILURE_CODES`].
    parses_failed: [AtomicU64; FAILURE_CODES.len()],
    /// Calls whose client hung up before the trailer went out.
    pub parses_cancelled: AtomicU64,
    /// Calls refused before starting, by the concurrency cap.
    pub parses_rejected: AtomicU64,
    /// Calls that hold a parse slot now.
    pub parses_in_flight: AtomicU64,
    /// Records emitted as rows.
    pub records_emitted: AtomicU64,
    /// Input bytes received across all parses.
    pub bytes_received: AtomicU64,
    /// Parses stopped by the byte cap.
    pub byte_cap_hits: AtomicU64,
    /// Rows that a Document was too small for.
    pub fold_rows_dropped: AtomicU64,
    /// Microseconds each call held its parse slot.
    parse_micros: Histogram<{ DURATION_BOUNDS.len() }>,
    /// Records each call emitted.
    records_per_parse: Histogram<{ RECORD_BOUNDS.len() }>,
}

/// How often a value fell under each of `N` bounds, and the sum of all.
#[derive(Debug)]
struct Histogram<const N: usize> {
    /// Values above the bound before and up to this one. Not a running total.
    buckets: [AtomicU64; N],
    /// Values above the last bound.
    above: AtomicU64,
    /// All values together.
    sum: AtomicU64,
}

impl<const N: usize> Default for Histogram<N> {
    fn default() -> Self {
        Self {
            buckets: std::array::from_fn(|_| AtomicU64::default()),
            above: AtomicU64::default(),
            sum: AtomicU64::default(),
        }
    }
}

impl<const N: usize> Histogram<N> {
    fn observe(&self, bounds: &[(u64, &str); N], value: u64) {
        let bucket = bounds.iter().position(|(bound, _)| value <= *bound);
        Metrics::bump(bucket.map_or(&self.above, |bucket| &self.buckets[bucket]));
        Metrics::add(&self.sum, value);
    }

    /// The samples Prometheus expects, the sum as `sum` writes it.
    fn samples(
        &self,
        bounds: &[(u64, &'static str); N],
        sum: impl Fn(u64) -> String,
    ) -> Vec<Sample> {
        let mut count = 0;
        let mut samples = Vec::with_capacity(N + 3);
        for ((_, bound), bucket) in bounds.iter().zip(&self.buckets) {
            count += read(bucket);
            samples.push(Sample::new("_bucket", Some(("le", bound)), count));
        }
        count += read(&self.above);
        samples.push(Sample::new("_bucket", Some(("le", "+Inf")), count));
        samples.push(Sample {
            value: sum(read(&self.sum)),
            ..Sample::new("_sum", None, 0)
        });
        samples.push(Sample::new("_count", None, count));
        samples
    }
}

/// One metric as Prometheus is told of it.
#[derive(Debug)]
pub(crate) struct Metric {
    /// Its name, without the service in front.
    pub name: &'static str,
    /// `counter`, `gauge` or `histogram`.
    pub kind: &'static str,
    /// What it says, in one sentence.
    pub help: &'static str,
    /// Its values.
    pub samples: Vec<Sample>,
}

/// One value of a [`Metric`].
#[derive(Debug)]
pub(crate) struct Sample {
    /// What a histogram puts behind the name.
    pub suffix: &'static str,
    /// The one label it may have.
    pub label: Option<(&'static str, &'static str)>,
    /// The value as it is written.
    pub value: String,
}

impl Sample {
    fn new(suffix: &'static str, label: Option<(&'static str, &'static str)>, value: u64) -> Self {
        Self {
            suffix,
            label,
            value: value.to_string(),
        }
    }
}

fn read(counter: &AtomicU64) -> u64 {
    counter.load(Ordering::Relaxed)
}

impl Metrics {
    /// A fresh, zeroed counter set.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Add to a counter.
    pub fn add(counter: &AtomicU64, amount: u64) {
        counter.fetch_add(amount, Ordering::Relaxed);
    }

    /// Bump a counter by one.
    pub fn bump(counter: &AtomicU64) {
        Self::add(counter, 1);
    }

    /// The counter of the calls that failed with `code`.
    fn failures(&self, code: Code) -> &AtomicU64 {
        let last = FAILURE_CODES.len() - 1;
        let known = FAILURE_CODES.iter().position(|(known, _)| *known == code);
        &self.parses_failed[known.unwrap_or(last)]
    }

    /// Calls that ended with a gRPC error.
    #[must_use]
    pub fn failed(&self) -> u64 {
        self.parses_failed.iter().map(read).sum()
    }

    /// Calls that ended with this gRPC error.
    #[must_use]
    pub fn failed_with(&self, code: Code) -> u64 {
        read(self.failures(code))
    }

    /// Calls that failed because their client sent nothing, or took nothing,
    /// for the idle timeout. The service has no other deadline.
    #[must_use]
    pub fn timed_out(&self) -> u64 {
        self.failed_with(Code::DeadlineExceeded)
    }

    /// The one-line snapshot printed on the interval.
    #[must_use]
    pub fn line(&self) -> String {
        let mut line = format!(
            "grpc-ebcdic metrics: parses{{started={},completed={},failed={},rejected={},\
             cancelled={},timed_out={},in_flight={}}} records={} bytes={} byte_cap_hits={} \
             fold_rows_dropped={} failed{{",
            read(&self.parses_started),
            read(&self.parses_completed),
            self.failed(),
            read(&self.parses_rejected),
            read(&self.parses_cancelled),
            self.timed_out(),
            read(&self.parses_in_flight),
            read(&self.records_emitted),
            read(&self.bytes_received),
            read(&self.byte_cap_hits),
            read(&self.fold_rows_dropped),
        );
        for (at, ((_, name), count)) in FAILURE_CODES.iter().zip(&self.parses_failed).enumerate() {
            let comma = if at == 0 { "" } else { "," };
            // Writing to a String cannot fail.
            let _ = write!(line, "{comma}{name}={}", read(count));
        }
        line.push('}');
        line
    }

    /// Every number for Prometheus, in the order in which it is reported.
    pub(crate) fn all(&self) -> Vec<Metric> {
        let one = |name, kind, help, value| Metric {
            name,
            kind,
            help,
            samples: vec![Sample::new("", None, value)],
        };
        let counter = |name, help, value: &AtomicU64| one(name, "counter", help, read(value));
        vec![
            counter(
                "parses_started_total",
                "Calls that were given a parse slot.",
                &self.parses_started,
            ),
            counter(
                "parses_completed_total",
                "Calls whose trailer went out.",
                &self.parses_completed,
            ),
            Metric {
                name: "parses_failed_total",
                kind: "counter",
                help: "Calls that ended with a gRPC error, by its status code.",
                samples: FAILURE_CODES
                    .iter()
                    .zip(&self.parses_failed)
                    .map(|((_, code), count)| Sample::new("", Some(("code", code)), read(count)))
                    .collect(),
            },
            counter(
                "parses_cancelled_total",
                "Calls whose client hung up before the trailer went out.",
                &self.parses_cancelled,
            ),
            one(
                "parses_timed_out_total",
                "counter",
                "Of the failed calls, those whose client sent or took nothing for the idle timeout.",
                self.timed_out(),
            ),
            counter(
                "parses_rejected_total",
                "Calls refused before they started, by the concurrency cap.",
                &self.parses_rejected,
            ),
            one(
                "parses_in_flight",
                "gauge",
                "Calls that hold a parse slot now.",
                read(&self.parses_in_flight),
            ),
            counter(
                "records_emitted_total",
                "Records emitted as rows.",
                &self.records_emitted,
            ),
            counter(
                "bytes_received_total",
                "Input bytes received.",
                &self.bytes_received,
            ),
            counter(
                "byte_cap_hits_total",
                "Parses stopped by the byte cap.",
                &self.byte_cap_hits,
            ),
            counter(
                "fold_rows_dropped_total",
                "Rows left out of a Document that was full. They were sent as record events.",
                &self.fold_rows_dropped,
            ),
            Metric {
                name: "parse_duration_seconds",
                kind: "histogram",
                help: "Time each call held its parse slot, waiting for its client included.",
                samples: self.parse_micros.samples(&DURATION_BOUNDS, |micros| {
                    format!("{}.{:06}", micros / 1_000_000, micros % 1_000_000)
                }),
            },
            Metric {
                name: "records_per_parse",
                kind: "histogram",
                help: "Records each call emitted.",
                samples: self
                    .records_per_parse
                    .samples(&RECORD_BOUNDS, |sum| sum.to_string()),
            },
        ]
    }

    /// Print [`Self::line`] every `interval` until the process exits.
    ///
    /// A zero interval disables the reporter, which is what a container that
    /// scrapes nothing wants.
    ///
    /// # Errors
    ///
    /// When the operating system gives it no thread.
    pub fn spawn_reporter(self: &Arc<Self>, interval: Duration) -> std::io::Result<()> {
        if interval.is_zero() {
            return Ok(());
        }
        self.report_to(std::io::stdout(), interval)
    }

    /// Write the line to `out`, on a thread of its own: writing stops for as
    /// long as nobody reads the log, and on a thread of the runtime that would
    /// stop calls and the shutdown too.
    fn report_to(
        self: &Arc<Self>,
        mut out: impl Write + Send + 'static,
        interval: Duration,
    ) -> std::io::Result<()> {
        let metrics = Arc::clone(self);
        thread::Builder::new()
            .name("metrics".to_owned())
            .spawn(move || {
                loop {
                    thread::sleep(interval);
                    if let Err(error) = writeln!(out, "{}", metrics.line()) {
                        eprintln!("grpc-ebcdic metrics: no more lines, stdout failed: {error}");
                        return;
                    }
                }
            })
            .map(drop)
    }
}

/// A call from the moment it got its parse slot: what it counts, and how it
/// ends. It counts once, by whoever ends it first; a call that nobody ended
/// is one whose client is gone.
#[derive(Debug)]
pub(crate) struct Call {
    metrics: Arc<Metrics>,
    /// Whether its end was counted.
    ended: AtomicBool,
}

impl Call {
    /// Count a call that was given a parse slot.
    pub fn start(metrics: &Arc<Metrics>) -> Arc<Self> {
        Metrics::bump(&metrics.parses_started);
        Arc::new(Self {
            metrics: Arc::clone(metrics),
            ended: AtomicBool::new(false),
        })
    }

    fn end(&self, counter: &AtomicU64) {
        if !self.ended.swap(true, Ordering::Relaxed) {
            Metrics::bump(counter);
        }
    }

    /// Its trailer goes out.
    pub fn completed(&self) {
        self.end(&self.metrics.parses_completed);
    }

    /// It ends with this gRPC error.
    pub fn failed(&self, code: Code) {
        self.end(self.metrics.failures(code));
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        self.end(&self.metrics.parses_cancelled);
    }
}

/// A held parse slot. Dropping it frees the slot and counts what the call did
/// with it.
#[derive(Debug)]
pub(crate) struct Slot {
    metrics: Arc<Metrics>,
    since: Instant,
    records: u64,
    _permit: OwnedSemaphorePermit,
}

impl Slot {
    /// Hold `permit`.
    pub fn new(permit: OwnedSemaphorePermit, metrics: &Arc<Metrics>) -> Self {
        Metrics::bump(&metrics.parses_in_flight);
        Self {
            metrics: Arc::clone(metrics),
            since: Instant::now(),
            records: 0,
            _permit: permit,
        }
    }

    /// The counters of the process.
    pub fn metrics(&self) -> &Metrics {
        &self.metrics
    }

    /// Count a record that is emitted.
    pub fn record(&mut self) {
        self.records += 1;
        Metrics::bump(&self.metrics.records_emitted);
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let metrics = &self.metrics;
        let micros = u64::try_from(self.since.elapsed().as_micros()).unwrap_or(u64::MAX);
        metrics.parse_micros.observe(&DURATION_BOUNDS, micros);
        metrics
            .records_per_parse
            .observe(&RECORD_BOUNDS, self.records);
        metrics.parses_in_flight.fetch_sub(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests;
