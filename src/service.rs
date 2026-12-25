// SPDX-License-Identifier: Apache-2.0

//! The `EbcdicParseService` gRPC implementation.
//!
//! The whole file is one shape: read a frame, decode whatever records that
//! frame completed, send them, repeat. There is no collecting phase and no
//! place where a whole document exists, which is both the streaming contract
//! and the memory bound.
//!
//! The one exception is asked for explicitly: with `emit_document` set, every
//! outbound event also goes through a [`DocumentFold`], which does accumulate
//! — that is what a Document is — and is therefore off by default and capped
//! when on. See [`crate::document_fold`].

use std::collections::VecDeque;
use std::future::Future as _;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use prost::Message as _;
use tokio::sync::{Semaphore, mpsc};
use tokio::time::Sleep;
use tokio_stream::Stream;
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status, Streaming};

use crate::codec::{self, Codec};
use crate::document_fold::DocumentFold;
use crate::error::ParseError;
use crate::layout;
use crate::metrics::{Call, Metrics, Slot};
use crate::proto::v1 as pb;
use crate::proto::v1::ebcdic_parse_service_server::{EbcdicParseService, EbcdicParseServiceServer};
use crate::stream::{DecodeOptions, RecordStream};

/// Default byte cap on one parse: 512 MiB.
///
/// Not a limit on how much this service can decode — the walk is incremental
/// and a terabyte would stream fine — but a limit on how much one caller may
/// push through one stream before the operator has said it is expected.
pub const DEFAULT_MAX_DOCUMENT_MIB: u32 = 512;

/// Default number of parse streams admitted at once.
///
/// Each in-flight parse holds at most one inbound frame plus a partial record
/// and a footer, so the bound is about fairness and file descriptors more
/// than heap. Past it a call is
/// refused rather than queued: a queued parse that eventually runs is worse for
/// a live view than one that fails fast.
pub const DEFAULT_MAX_CONCURRENT_PARSES: usize = 64;

/// Default longest wait, in seconds, for the next inbound frame and for the
/// client to take the next outbound event.
///
/// A parse slot is held from admission to the trailer, so a client that opens
/// a stream and then sends nothing, or uploads and then never reads, would
/// otherwise hold one until a keepalive or its own deadline fires, and
/// sixty-four such clients refuse everyone else. Half a minute between frames
/// is far slower than any real upload or reader.
pub const DEFAULT_IDLE_TIMEOUT_SECONDS: u64 = 30;

/// Events buffered between the decoder and the wire.
///
/// Small on purpose. A deep queue would let the decoder run ahead of a slow
/// consumer and turn the row stream back into a batch held in server memory,
/// which is the failure mode this service is built to avoid.
const EVENT_CHANNEL_CAPACITY: usize = 32;

/// The service implementation.
pub struct EbcdicGrpc {
    /// Byte cap applied when the request does not set one, and the most a
    /// request may ask for.
    max_document_bytes: u64,
    /// Longest wait for the next inbound frame, or for the client to take the
    /// next event, before the parse is ended.
    idle_timeout: Duration,
    /// Admission control for concurrent parses.
    permits: Arc<Semaphore>,
    /// How many permits the semaphore was built with, for `GetServiceInfo`.
    max_concurrent_parses: usize,
    /// Process counters.
    metrics: Arc<Metrics>,
}

impl EbcdicGrpc {
    /// Build the service with the fleet defaults.
    #[must_use]
    pub fn new(metrics: Arc<Metrics>) -> Self {
        Self {
            max_document_bytes: u64::from(DEFAULT_MAX_DOCUMENT_MIB) << 20,
            idle_timeout: Duration::from_secs(DEFAULT_IDLE_TIMEOUT_SECONDS),
            permits: Arc::new(Semaphore::new(DEFAULT_MAX_CONCURRENT_PARSES)),
            max_concurrent_parses: DEFAULT_MAX_CONCURRENT_PARSES,
            metrics,
        }
    }

    /// Override the default byte cap, in mebibytes.
    #[must_use]
    pub fn with_max_document_mib(mut self, mib: u32) -> Self {
        self.max_document_bytes = u64::from(mib.max(1)) << 20;
        self
    }

    /// Override how long the server waits for the next inbound frame or for
    /// the client to take the next event. Zero is raised to one millisecond:
    /// an idle stream is always bounded.
    #[must_use]
    pub fn with_idle_timeout(mut self, timeout: Duration) -> Self {
        self.idle_timeout = timeout.max(Duration::from_millis(1));
        self
    }

    /// Override how many parses may run at once.
    #[must_use]
    pub fn with_max_concurrent_parses(mut self, parses: usize) -> Self {
        self.max_concurrent_parses = parses.max(1);
        self.permits = Arc::new(Semaphore::new(self.max_concurrent_parses));
        self
    }

    /// Wrap the implementation in its generated tonic server.
    #[must_use]
    pub fn into_service(self) -> EbcdicParseServiceServer<Self> {
        EbcdicParseServiceServer::new(self)
    }

    /// Resolve the byte cap for one request.
    ///
    /// A request may lower the operator's cap but never raise it: the cap is
    /// the operator's bound on one caller, not the caller's to lift.
    fn byte_cap(&self, options: &pb::ParseOptions) -> u64 {
        if options.max_document_mib == 0 {
            self.max_document_bytes
        } else {
            (u64::from(options.max_document_mib) << 20).min(self.max_document_bytes)
        }
    }

    /// Read the options frame and start the parse behind it, which holds `slot`
    /// until it ends.
    async fn open(
        &self,
        mut inbound: Streaming<pb::ParseEbcdicRequest>,
        mut slot: Slot,
        call: &Arc<Call>,
    ) -> Result<EventStream, NotOpened> {
        // The options frame is read before the response stream opens, so a bad
        // layout is a plain unary error with no half-open stream behind it.
        let idle_timeout = self.idle_timeout;
        let first = next_frame(&mut inbound, idle_timeout)
            .await
            .map_err(|error| match error {
                NextFrame::ClientGone(status) => NotOpened::ClientGone(status),
                // The client's own stream error, passed through as it was.
                NextFrame::Stream(status) => NotOpened::Refused(status),
                NextFrame::Idle(error) => error.into(),
            })?;
        let Some(first) = first else {
            // tonic ends the request stream like this for a client that
            // cancelled, too. hyper looks for the cancellation whenever the
            // call has to wait, and drops it then.
            tokio::task::yield_now().await;
            return Err(Status::invalid_argument(
                "the request stream ended before its options frame",
            )
            .into());
        };
        let options = match first.frame {
            Some(pb::parse_ebcdic_request::Frame::Options(options)) => options,
            Some(pb::parse_ebcdic_request::Frame::Chunk(_)) => {
                return Err(Status::invalid_argument(
                    "the first frame must carry options, not data: the server cannot decode bytes \
                     before it has the layout",
                )
                .into());
            }
            None => return Err(Status::invalid_argument("the first frame is empty").into()),
        };

        let codec = Codec::resolve(&options.encoding).map_err(ParseError::from)?;
        let layout = layout::resolve(&options)?;
        let decode_options = DecodeOptions {
            codec,
            strip_control_characters: options.strip_control_characters.unwrap_or(true),
            max_records: options.max_records,
            abort_on_error: options.abort_on_error,
        };
        let layout_info = layout.to_layout_info(codec.name());
        let byte_cap = self.byte_cap(&options);
        // Built here or not at all: with `emit_document` unset there is no
        // fold, so the row path costs exactly what it cost before.
        let fold = options
            .emit_document
            .then(|| DocumentFold::new(env!("CARGO_PKG_VERSION")));

        let call = Arc::clone(call);
        let (tx, rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);

        let events = TrailerGuard::new(ReceiverStream::new(rx), Arc::clone(&call));

        tokio::spawn(async move {
            // Boxed: the parse future carries the layout and fold state across
            // every await, so it is far too large to keep on the task's stack.
            let outcome = Box::pin(run_parse(
                &mut inbound,
                RecordStream::new(layout, decode_options),
                layout_info,
                Limits {
                    byte_cap,
                    idle_timeout,
                },
                EventSink {
                    tx: &tx,
                    fold,
                    idle_timeout,
                },
                &mut slot,
            ))
            .await;
            let error = match outcome {
                // It is completed when its trailer goes out.
                Ok(()) => return,
                Err(Stop::ClientGone(error)) => error,
                Err(Stop::Failed(error)) => {
                    call.failed(error.code());
                    if error.code() == tonic::Code::ResourceExhausted {
                        Metrics::bump(&slot.metrics().byte_cap_hits);
                    }
                    error
                }
            };
            // Held until the parse is decided, so the slot is released when the
            // parse ends, however it ends, and not when a stalled client
            // finally reads the error.
            drop(slot);
            // Bounded like every other send. If the client is gone or still
            // not reading, the error is not delivered and the stream ends
            // without a trailer, which `TrailerGuard` reports as an error
            // rather than a bare OK.
            let _ = tokio::time::timeout(idle_timeout, tx.send(Err(Status::from(error)))).await;
        });

        Ok(Box::pin(events))
    }
}

/// The server-streaming half of `ParseEbcdic`.
type EventStream =
    Pin<Box<dyn tokio_stream::Stream<Item = Result<pb::ParseEbcdicResponse, Status>> + Send>>;

#[tonic::async_trait]
impl EbcdicParseService for EbcdicGrpc {
    type ParseEbcdicStream = EventStream;

    async fn parse_ebcdic(
        &self,
        request: Request<Streaming<pb::ParseEbcdicRequest>>,
    ) -> Result<Response<Self::ParseEbcdicStream>, Status> {
        // Admission first: refusing before any work is what makes the cap
        // meaningful, and `try_acquire_owned` never queues.
        let permit = Arc::clone(&self.permits).try_acquire_owned().map_err(|_| {
            Metrics::bump(&self.metrics.parses_rejected);
            Status::resource_exhausted(format!(
                "{} parses are already running; retry when one finishes",
                self.max_concurrent_parses
            ))
        })?;
        let slot = Slot::new(permit, &self.metrics);
        let call = Call::start(&self.metrics);
        // A call dropped in here, because its client is gone, counts as
        // cancelled.
        match self.open(request.into_inner(), slot, &call).await {
            Ok(events) => Ok(Response::new(events)),
            Err(NotOpened::ClientGone(status)) => Err(status),
            Err(NotOpened::Refused(status)) => {
                call.failed(status.code());
                Err(status)
            }
        }
    }

    async fn get_service_info(
        &self,
        _request: Request<pb::GetServiceInfoRequest>,
    ) -> Result<Response<pb::GetServiceInfoResponse>, Status> {
        Ok(Response::new(pb::GetServiceInfoResponse {
            service: "grpc-ebcdic".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            encodings: codec::supported_encodings()
                .into_iter()
                .map(String::from)
                .collect(),
            default_encoding: codec::DEFAULT_ENCODING.to_string(),
            default_max_document_mib: u32::try_from(self.max_document_bytes >> 20)
                .unwrap_or(u32::MAX),
            max_concurrent_parses: u32::try_from(self.max_concurrent_parses).unwrap_or(u32::MAX),
            supported_field_types: vec![
                pb::FieldType::String as i32,
                pb::FieldType::Integer as i32,
                pb::FieldType::UnsignedInteger as i32,
                pb::FieldType::PackedDecimal as i32,
                pb::FieldType::ZonedDecimal as i32,
                pb::FieldType::Skip as i32,
            ],
            copybook_compiler: true,
            ui: Some(pb::UiInfo {
                title: "EBCDIC".to_string(),
                path: "/ui/ebcdic".to_string(),
                description: "EBCDIC fixed-width mainframe data to the document data plane"
                    .to_string(),
            }),
        }))
    }
}

/// Why a call ended before its response opened.
enum NotOpened {
    /// It is refused with this status.
    Refused(Status),
    /// Its client hung up.
    ClientGone(Status),
}

impl From<Status> for NotOpened {
    fn from(status: Status) -> Self {
        Self::Refused(status)
    }
}

impl From<ParseError> for NotOpened {
    fn from(error: ParseError) -> Self {
        Self::Refused(error.into())
    }
}

/// Why a parse ended before its trailer.
enum Stop {
    /// The parse failed.
    Failed(ParseError),
    /// Its client hung up. The error is for a client that is still there after
    /// all.
    ClientGone(ParseError),
}

impl From<ParseError> for Stop {
    fn from(error: ParseError) -> Self {
        Self::Failed(error)
    }
}

/// The outbound half of one parse: the channel, and the fold when the request
/// asked for a Document.
///
/// Every event goes out through here, which is what makes "the fold sees
/// exactly what the client sees" a property of the code rather than of a
/// convention someone has to remember.
struct EventSink<'a> {
    /// Where events go.
    tx: &'a mpsc::Sender<Result<pb::ParseEbcdicResponse, Status>>,
    /// The Document fold, when `emit_document` was set.
    fold: Option<DocumentFold>,
    /// Longest wait for the client to make room for the next event.
    idle_timeout: Duration,
}

impl EventSink<'_> {
    /// Fold one event and send it, treating a closed channel as a cancelled
    /// call and a client that takes nothing for the idle timeout as a stalled
    /// one, so neither holds the parse slot.
    async fn send(&mut self, event: pb::parse_ebcdic_response::Event) -> Result<(), Stop> {
        if let Some(fold) = self.fold.as_mut() {
            fold.consume(&event);
        }
        let sent = self
            .tx
            .send(Ok(pb::ParseEbcdicResponse { event: Some(event) }));
        match tokio::time::timeout(self.idle_timeout, sent).await {
            Ok(result) => result.map_err(|_| {
                Stop::ClientGone(ParseError::internal(
                    "the client stopped reading the event stream",
                ))
            }),
            Err(_) => Err(ParseError::timed_out(format!(
                "the client took no event for {} ms; a stalled stream may not hold a parse slot",
                self.idle_timeout.as_millis()
            ))
            .into()),
        }
    }

    /// Send the trailer, preceded by the Document when one was asked for.
    ///
    /// The order is the contract: the fold's own truncation warnings are
    /// merged into the trailer *before* the fold sees it, the document event
    /// goes out immediately before the trailer, and the trailer stays last.
    async fn finish(&mut self, mut status: pb::ParseStatus, metrics: &Metrics) -> Result<(), Stop> {
        let Some(mut fold) = self.fold.take() else {
            return Box::pin(self.send(pb::parse_ebcdic_response::Event::Status(status))).await;
        };
        status.warnings.extend(fold.truncation_warnings());
        Metrics::add(&metrics.fold_rows_dropped, fold.rows_dropped());
        let status = pb::parse_ebcdic_response::Event::Status(status);
        fold.consume(&status);
        Box::pin(self.send(pb::parse_ebcdic_response::Event::Document(fold.take()))).await?;
        Box::pin(self.send(status)).await
    }
}

/// Encoded event bytes a batch gathers before the transport gets it.
///
/// tonic packs the messages that are ready together into one HTTP/2 DATA
/// frame, and h2 (0.4.18 and later) charges every DATA frame under 256 bytes
/// against a per-connection budget that refills only as the application reads.
/// A client that sends its upload before it reads the rows would otherwise get
/// one small frame per row and close the connection with GOAWAY
/// `too_many_data_frames` after about a hundred of them.
const BATCH_BYTES: usize = 256;

/// The longest a small batch waits for more events, so a sparse stream still
/// reaches the client while the upload continues.
const BATCH_WAIT: Duration = Duration::from_millis(2);

/// The response stream: the parse's events, then an error if the parse ended
/// without its trailer.
///
/// The trailer is the contract's last word. When it could not be delivered (an
/// error the stalled client was not reading for), the channel simply closes,
/// and passing that through would end the call OK with the rows cut short.
///
/// Events go out in batches of at least [`BATCH_BYTES`], after [`BATCH_WAIT`],
/// or at once when the stream is ending, so the transport writes a few full
/// DATA frames rather than one per row. A batch stops taking events once it
/// holds [`BATCH_BYTES`], so it adds at most one event to what the channel
/// already buffers, and a client that stops reading still stops the parse.
struct TrailerGuard {
    /// The events the parse task sent.
    events: ReceiverStream<Result<pb::ParseEbcdicResponse, Status>>,
    /// The call, which is completed when its trailer goes out.
    call: Arc<Call>,
    /// Set once a trailer or an error has gone out.
    finished: bool,
    /// Events taken from the channel and not yet handed to the transport.
    batch: VecDeque<Result<pb::ParseEbcdicResponse, Status>>,
    /// The encoded bytes of the events in `batch`.
    batch_bytes: usize,
    /// The batch holds the last event of the stream.
    batch_final: bool,
    /// The batch is going out: every event in it is handed over before the
    /// stream gathers again.
    releasing: bool,
    /// Runs while a small batch waits for more events.
    wait: Option<Pin<Box<Sleep>>>,
}

impl TrailerGuard {
    /// Guard the events arriving on `events`.
    fn new(
        events: ReceiverStream<Result<pb::ParseEbcdicResponse, Status>>,
        call: Arc<Call>,
    ) -> Self {
        Self {
            events,
            call,
            finished: false,
            batch: VecDeque::new(),
            batch_bytes: 0,
            batch_final: false,
            releasing: false,
            wait: None,
        }
    }
}

impl Stream for TrailerGuard {
    type Item = Result<pb::ParseEbcdicResponse, Status>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = &mut *self;
        if this.finished {
            return Poll::Ready(None);
        }
        if !this.releasing {
            while !this.batch_final && this.batch_bytes < BATCH_BYTES {
                match Pin::new(&mut this.events).poll_next(cx) {
                    Poll::Pending => break,
                    Poll::Ready(Some(item)) => {
                        this.batch_final = match &item {
                            Err(_) => true,
                            Ok(response) => matches!(
                                response.event,
                                Some(pb::parse_ebcdic_response::Event::Status(_))
                            ),
                        };
                        if let Ok(response) = &item {
                            this.batch_bytes += response.encoded_len();
                        }
                        this.batch.push_back(item);
                    }
                    Poll::Ready(None) => {
                        this.batch_final = true;
                        this.call.failed(tonic::Code::Internal);
                        this.batch.push_back(Err(Status::internal(
                            "the parse ended without a ParseStatus trailer",
                        )));
                    }
                }
            }
            if this.batch.is_empty() {
                return Poll::Pending;
            }
            if !this.batch_final && this.batch_bytes < BATCH_BYTES {
                let wait = this
                    .wait
                    .get_or_insert_with(|| Box::pin(tokio::time::sleep(BATCH_WAIT)));
                if wait.as_mut().poll(cx).is_pending() {
                    return Poll::Pending;
                }
            }
            this.releasing = true;
            this.wait = None;
        }
        let Some(item) = this.batch.pop_front() else {
            return Poll::Pending;
        };
        if this.batch.is_empty() {
            this.releasing = false;
            this.batch_bytes = 0;
            this.finished = this.batch_final;
            if this.finished && item.is_ok() {
                this.call.completed();
            }
        }
        Poll::Ready(Some(item))
    }
}

/// The per-stream bounds `run_parse` enforces.
struct Limits {
    /// Most bytes the stream may send.
    byte_cap: u64,
    /// Longest wait for the next inbound frame.
    idle_timeout: Duration,
}

/// Why no frame was read.
enum NextFrame {
    /// The client hung up or cancelled.
    ClientGone(Status),
    /// What the client sent is not a request stream, a frame past the size
    /// limit for one.
    Stream(Status),
    /// Nothing arrived within the idle timeout.
    Idle(ParseError),
}

/// Read the next inbound frame, giving up after `idle_timeout`.
async fn next_frame(
    inbound: &mut Streaming<pb::ParseEbcdicRequest>,
    idle_timeout: Duration,
) -> Result<Option<pb::ParseEbcdicRequest>, NextFrame> {
    match tokio::time::timeout(idle_timeout, inbound.message()).await {
        Ok(result) => result.map_err(|status| {
            // tonic keeps the transport's error behind a status it made from
            // one, and has none for a message it refused itself.
            if std::error::Error::source(&status).is_some() {
                NextFrame::ClientGone(status)
            } else {
                NextFrame::Stream(status)
            }
        }),
        Err(_) => Err(NextFrame::Idle(ParseError::timed_out(format!(
            "no request frame arrived for {} ms; an idle stream may not hold a parse slot",
            idle_timeout.as_millis()
        )))),
    }
}

/// The error for a request stream that failed with `status`.
fn stream_failed(status: &Status) -> ParseError {
    ParseError::internal(format!("request stream failed: {status}"))
}

/// Drive one parse from the first data frame to the trailer.
///
/// Every row is awaited onto the channel before the next is decoded, so a
/// consumer that stops reading stops the parse rather than filling the server
/// with rows it has not asked for.
async fn run_parse(
    inbound: &mut Streaming<pb::ParseEbcdicRequest>,
    mut walk: RecordStream,
    layout_info: pb::LayoutInfo,
    limits: Limits,
    mut sink: EventSink<'_>,
    slot: &mut Slot,
) -> Result<(), Stop> {
    Box::pin(sink.send(pb::parse_ebcdic_response::Event::LayoutInfo(layout_info))).await?;

    loop {
        let frame = match next_frame(inbound, limits.idle_timeout).await {
            Ok(Some(frame)) => frame,
            Ok(None) => break,
            Err(NextFrame::ClientGone(status)) => {
                return Err(Stop::ClientGone(stream_failed(&status)));
            }
            Err(NextFrame::Stream(status)) => return Err(stream_failed(&status).into()),
            Err(NextFrame::Idle(error)) => return Err(error.into()),
        };
        let chunk = match frame.frame {
            Some(pb::parse_ebcdic_request::Frame::Chunk(chunk)) => chunk,
            Some(pb::parse_ebcdic_request::Frame::Options(_)) => {
                return Err(ParseError::invalid(
                    "options may only appear in the first frame of a parse stream",
                )
                .into());
            }
            None => continue,
        };
        if walk.received() + chunk.len() as u64 > limits.byte_cap {
            return Err(ParseError::exhausted(format!(
                "the input exceeds the {}-byte cap for this stream",
                limits.byte_cap
            ))
            .into());
        }
        Metrics::add(&slot.metrics().bytes_received, chunk.len() as u64);
        walk.push(&chunk);
        Box::pin(drain(&mut walk, &mut sink, slot)).await?;
    }

    walk.finish_input();
    Box::pin(drain(&mut walk, &mut sink, slot)).await?;
    let status = walk.status()?;
    // Boxed: the trailer future holds the status and document messages across
    // two sends, which makes it too large to inline into this frame.
    Box::pin(sink.finish(status, slot.metrics())).await
}

/// Emit every record the walk can produce right now.
async fn drain(
    walk: &mut RecordStream,
    sink: &mut EventSink<'_>,
    slot: &mut Slot,
) -> Result<(), Stop> {
    while let Some(row) = walk.next_record()? {
        slot.record();
        Box::pin(sink.send(pb::parse_ebcdic_response::Event::Record(row))).await?;
    }
    Ok(())
}
