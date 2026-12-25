// SPDX-License-Identifier: Apache-2.0

//! How a call ends in the counters, through the running service, and the page
//! that the binary serves them on.

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use grpc_ebcdic::proto::v1 as pb;
use grpc_ebcdic::{EbcdicGrpc, Metrics};
use pb::ebcdic_parse_service_client::EbcdicParseServiceClient;
use pb::parse_ebcdic_request::Frame;
use pb::parse_ebcdic_response::Event;
use prost::Message as _;
use tokio::sync::mpsc;
use tokio_stream::wrappers::{ReceiverStream, TcpListenerStream};
use tonic::codegen::http;
use tonic::transport::Server;
use tonic::{Code, Status};

/// Serve on a free port with this idle timeout.
async fn start(idle: Duration) -> (Arc<Metrics>, String) {
    let metrics = Metrics::new();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("an address");
    let service = EbcdicGrpc::new(Arc::clone(&metrics))
        .with_idle_timeout(idle)
        .into_service();
    tokio::spawn(
        Server::builder()
            .add_service(service)
            .serve_with_incoming(TcpListenerStream::new(listener)),
    );
    (metrics, format!("http://{addr}"))
}

const LONG: Duration = Duration::from_secs(60);

fn options(copybook: &str) -> pb::ParseEbcdicRequest {
    frame(Frame::Options(pb::ParseOptions {
        emit_document: true,
        layout_source: Some(pb::parse_options::LayoutSource::Copybook(
            copybook.to_owned(),
        )),
        ..Default::default()
    }))
}

fn frame(frame: Frame) -> pb::ParseEbcdicRequest {
    pb::ParseEbcdicRequest { frame: Some(frame) }
}

const TWO_LETTERS: &str = "01 R.\n05 TEXT PIC X(2).\n";

/// Send `frames` and end the upload; every event, or how the call failed.
async fn call(url: &str, frames: Vec<pb::ParseEbcdicRequest>) -> Result<Vec<Event>, Status> {
    let mut client = EbcdicParseServiceClient::connect(url.to_owned())
        .await
        .expect("connect")
        .max_decoding_message_size(usize::MAX);
    let mut stream = client
        .parse_ebcdic(tokio_stream::iter(frames))
        .await?
        .into_inner();
    let mut events = Vec::new();
    while let Some(response) = stream.message().await? {
        events.extend(response.event);
    }
    Ok(events)
}

fn read(counter: &AtomicU64) -> u64 {
    counter.load(Ordering::Relaxed)
}

/// Wait until no call holds a slot and every one of `calls` has ended, and
/// check that each ended once.
async fn settled(metrics: &Metrics, calls: u64) {
    let ended =
        || read(&metrics.parses_completed) + metrics.failed() + read(&metrics.parses_cancelled);
    let all = async {
        while read(&metrics.parses_started) < calls
            || ended() < calls
            || read(&metrics.parses_in_flight) > 0
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    if tokio::time::timeout(Duration::from_secs(20), all)
        .await
        .is_err()
    {
        panic!("the calls did not end: {}", metrics.line());
    }
    assert_eq!(ended(), calls, "{}", metrics.line());
}

#[tokio::test]
async fn a_whole_call_is_completed_and_a_refused_layout_failed_with_its_code() {
    let (metrics, url) = start(LONG).await;
    let data = frame(Frame::Chunk(vec![0xc1; 8]));
    let events = call(&url, vec![options(TWO_LETTERS), data])
        .await
        .expect("events");
    // The layout, four records, the document and the trailer.
    assert_eq!(events.len(), 7);
    settled(&metrics, 1).await;
    assert_eq!(read(&metrics.parses_completed), 1);

    let refused = "01 R.\n05 A PIC X(2).\n66 B RENAMES A.\n";
    let status = call(&url, vec![options(refused)]).await.unwrap_err();
    assert_eq!(status.code(), Code::Unimplemented, "{status}");
    settled(&metrics, 2).await;
    assert_eq!(metrics.failed_with(Code::Unimplemented), 1);

    let bad = frame(Frame::Chunk(vec![0xc1; 3]));
    let status = call(&url, vec![bad]).await.unwrap_err();
    assert_eq!(status.code(), Code::InvalidArgument, "{status}");
    settled(&metrics, 3).await;
    assert_eq!(metrics.failed_with(Code::InvalidArgument), 1);
    assert_eq!(read(&metrics.parses_cancelled), 0);
}

/// Open a call, read the head of its response and cancel it, with its upload
/// still open.
async fn cancel_in_the_upload(url: &str) {
    let addr = url.strip_prefix("http://").expect("an address");
    let socket = tokio::net::TcpStream::connect(addr).await.expect("connect");
    let (client, connection) = h2::client::handshake(socket).await.expect("handshake");
    tokio::spawn(connection);
    let request = http::Request::post(format!(
        "{url}/ai.pipestream.ebcdic.v1.EbcdicParseService/ParseEbcdic"
    ))
    .header("content-type", "application/grpc")
    .header("te", "trailers")
    .body(())
    .expect("a request");
    let mut client = client.ready().await.expect("room for a call");
    let (response, mut upload) = client.send_request(request, false).expect("sent");
    let message = options(TWO_LETTERS).encode_to_vec();
    let length = u32::try_from(message.len()).expect("short");
    let framed = [&[0][..], &length.to_be_bytes(), &message].concat();
    upload.send_data(framed.into(), false).expect("sent");
    let response = response.await.expect("the call opens");
    assert_eq!(response.status(), 200);
    upload.send_reset(h2::Reason::CANCEL);
}

/// Three ways to go: before the options, in the middle of the upload, and with
/// the whole connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_client_that_hangs_up_is_cancelled_and_not_failed() {
    let (metrics, url) = start(LONG).await;
    let mut client = EbcdicParseServiceClient::connect(url.clone())
        .await
        .expect("connect");

    let (silent, none) = mpsc::channel::<pb::ParseEbcdicRequest>(1);
    let opening = client.parse_ebcdic(ReceiverStream::new(none));
    let gave_up = tokio::time::timeout(Duration::from_millis(300), opening).await;
    assert!(gave_up.is_err(), "no options, no response");
    settled(&metrics, 1).await;
    assert_eq!(read(&metrics.parses_cancelled), 1, "{}", metrics.line());

    cancel_in_the_upload(&url).await;
    settled(&metrics, 2).await;
    assert_eq!(read(&metrics.parses_cancelled), 2, "{}", metrics.line());

    // A runtime of its own, so that its sockets close without a goodbye.
    let (opened, open) = std::sync::mpsc::channel();
    let (_never, never) = mpsc::channel::<()>(1);
    let mut never = never;
    let lost = std::thread::spawn(move || {
        let runtime = tokio::runtime::Runtime::new().expect("a runtime");
        runtime.spawn(async move {
            let mut client = EbcdicParseServiceClient::connect(url)
                .await
                .expect("connect");
            let (frames, upload) = mpsc::channel(4);
            frames.send(options(TWO_LETTERS)).await.expect("queued");
            let mut stream = client
                .parse_ebcdic(ReceiverStream::new(upload))
                .await
                .expect("opened")
                .into_inner();
            stream
                .message()
                .await
                .expect("an event")
                .expect("the layout");
            opened.send(()).expect("the test waits");
            never.recv().await;
            drop((frames, stream));
        });
        open.recv().expect("the call opened");
        runtime.shutdown_background();
    });
    lost.join().expect("the client is gone");
    settled(&metrics, 3).await;
    assert_eq!(read(&metrics.parses_cancelled), 3, "{}", metrics.line());
    assert_eq!(metrics.failed(), 0);
    drop(silent);
}

#[tokio::test]
async fn an_idle_upload_is_timed_out() {
    let (metrics, url) = start(Duration::from_millis(200)).await;
    let mut client = EbcdicParseServiceClient::connect(url)
        .await
        .expect("connect");
    // With and without the options sent.
    for (calls, first) in [(1, None), (2, Some(options(TWO_LETTERS)))] {
        let (frames, upload) = mpsc::channel(4);
        if let Some(first) = first {
            frames.send(first).await.expect("queued");
        }
        let status = match client.parse_ebcdic(ReceiverStream::new(upload)).await {
            Err(status) => status,
            Ok(response) => {
                let mut stream = response.into_inner();
                loop {
                    if let Err(status) = stream.message().await {
                        break status;
                    }
                }
            }
        };
        assert_eq!(status.code(), Code::DeadlineExceeded, "{status}");
        settled(&metrics, calls).await;
        assert_eq!(metrics.timed_out(), calls);
    }
}

/// The client is still there, and sent a frame that is too large to be read.
#[tokio::test]
async fn a_frame_that_cannot_be_read_is_a_failure() {
    let (metrics, url) = start(LONG).await;
    let large = frame(Frame::Chunk(vec![0xc1; 5 << 20]));
    let status = call(&url, vec![options(TWO_LETTERS), large.clone()])
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::Internal, "{status}");
    settled(&metrics, 1).await;
    assert_eq!(metrics.failed_with(Code::Internal), 1, "{}", metrics.line());

    call(&url, vec![large]).await.expect_err("no options");
    settled(&metrics, 2).await;
    assert_eq!(metrics.failed(), 2, "{}", metrics.line());
}

#[tokio::test]
async fn rows_that_a_document_has_no_room_for_are_counted() {
    const ROWS: usize = 120_000;
    let (metrics, url) = start(LONG).await;
    let mut frames = vec![options(TWO_LETTERS)];
    frames.push(frame(Frame::Chunk(vec![0xc1; ROWS * 2])));
    let events = call(&url, frames).await.expect("events");
    let Some(Event::Status(status)) = events.last() else {
        panic!("the trailer is last");
    };
    assert_eq!(status.warnings.len(), 1, "{:?}", status.warnings);
    settled(&metrics, 1).await;
    let dropped = read(&metrics.fold_rows_dropped);
    assert!(dropped > 0);
    assert!(
        status.warnings[0]
            .message
            .contains(&format!("and {dropped} were dropped")),
        "{dropped}: {}",
        status.warnings[0].message
    );
    assert_eq!(read(&metrics.records_emitted), ROWS as u64);
}

/// The binary, stopped when the test ends.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        // It may have stopped by itself; the test has said what it saw.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Start the binary, and what it says up to the line that it listens.
fn binary(metrics_addr: Option<&str>) -> (Running, Vec<String>) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_grpc-ebcdic"));
    command
        .env("GRPC_EBCDIC_ADDR", "127.0.0.1:0")
        .env_remove("GRPC_EBCDIC_METRICS_ADDR")
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    if let Some(addr) = metrics_addr {
        command.env("GRPC_EBCDIC_METRICS_ADDR", addr);
    }
    let mut child = command.spawn().expect("the binary starts");
    let said = BufReader::new(child.stderr.take().expect("stderr"));
    let running = Running(child);
    let mut lines = Vec::new();
    for line in said.lines() {
        let line = line.expect("text");
        let listening = line.contains(" listening on ");
        lines.push(line);
        if listening {
            break;
        }
    }
    (running, lines)
}

#[test]
fn the_binary_serves_the_page_only_where_it_is_told_to() {
    let (_running, said) = binary(Some("127.0.0.1:0"));
    let addr = said[0]
        .strip_prefix("grpc-ebcdic metrics at http://")
        .and_then(|rest| rest.strip_suffix("/metrics"))
        .unwrap_or_else(|| panic!("where the page is: {said:?}"));
    let mut connection = std::net::TcpStream::connect(addr).expect("something listens");
    connection
        .write_all(b"GET /metrics HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .expect("sent");
    let mut page = String::new();
    connection.read_to_string(&mut page).expect("a page");
    assert!(page.starts_with("HTTP/1.1 200 OK\r\n"), "{page}");
    assert!(
        page.contains("\ngrpc_ebcdic_parses_in_flight 0\n"),
        "{page}"
    );

    let (_running, said) = binary(None);
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].contains(" listening on "), "{said:?}");

    let (_running, said) = binary(Some("nowhere"));
    assert!(
        said.iter()
            .any(|line| line.contains("GRPC_EBCDIC_METRICS_ADDR=nowhere")),
        "{said:?}"
    );
}
