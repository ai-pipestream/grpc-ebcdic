// SPDX-License-Identifier: Apache-2.0

//! What a client is told about its code page, and what the Document says about
//! an input that is cut short, both through the running service.

use grpc_ebcdic::proto::v1 as pb;
use grpc_ebcdic::{EbcdicGrpc, Metrics};
use pb::ebcdic_parse_service_client::EbcdicParseServiceClient;
use pb::parse_ebcdic_request::Frame;
use pb::parse_ebcdic_response::Event;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::Code;
use tonic::transport::{Channel, Server};

type Client = EbcdicParseServiceClient<Channel>;

async fn client() -> Client {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("an address");
    tokio::spawn(async move {
        Server::builder()
            .add_service(EbcdicGrpc::new(Metrics::new()).into_service())
            .serve_with_incoming(TcpListenerStream::new(listener))
            .await
            .expect("server runs");
    });
    EbcdicParseServiceClient::connect(format!("http://{addr}"))
        .await
        .expect("connect")
}

/// Every event for records of five characters.
async fn parse(
    client: &mut Client,
    encoding: &str,
    data: &[u8],
) -> Result<Vec<Event>, tonic::Status> {
    parse_as(client, encoding, "01 R.\n05 TEXT PIC X(5).\n", data).await
}

/// Every event for the records of `copybook`.
async fn parse_as(
    client: &mut Client,
    encoding: &str,
    copybook: &str,
    data: &[u8],
) -> Result<Vec<Event>, tonic::Status> {
    let options = pb::ParseOptions {
        encoding: encoding.to_owned(),
        emit_document: true,
        layout_source: Some(pb::parse_options::LayoutSource::Copybook(
            copybook.to_owned(),
        )),
        ..Default::default()
    };
    parse_with(client, options, data).await
}

/// Every event for these options.
async fn parse_with(
    client: &mut Client,
    options: pb::ParseOptions,
    data: &[u8],
) -> Result<Vec<Event>, tonic::Status> {
    let frames = [Frame::Options(options), Frame::Chunk(data.to_vec())]
        .map(|frame| pb::ParseEbcdicRequest { frame: Some(frame) });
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

fn texts(events: &[Event]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::Record(row) => Some(&row.cells[0]),
            _ => None,
        })
        .map(|cell| match &cell.value {
            Some(pb::cell::Value::Text(text)) => text.as_str(),
            other => panic!("not a text: {other:?}"),
        })
        .collect()
}

#[tokio::test]
async fn the_same_bytes_under_the_code_page_they_were_written_in() {
    let mut client = client().await;
    let data = [0x5b, 0xad, 0xbd, 0x9f, 0xf1];
    for (encoding, name, text) in [
        ("cp037", "cp037", "$\u{dd}\u{a8}\u{a4}1"),
        ("cp1047", "cp1047", "$[]\u{a4}1"),
        ("ebcdic-cp-gb", "cp285", "\u{a3}\u{dd}\u{a8}\u{a4}1"),
        ("IBM01146", "cp1146", "\u{a3}\u{dd}\u{a8}\u{20ac}1"),
    ] {
        let events = parse(&mut client, encoding, &data).await.expect(encoding);
        assert_eq!(texts(&events), [text], "{encoding}");
        assert!(
            matches!(&events[0], Event::LayoutInfo(layout) if layout.encoding == name),
            "{encoding}"
        );
    }
}

#[tokio::test]
async fn a_code_page_that_is_not_there_is_refused_by_name() {
    let mut client = client().await;
    for (encoding, code) in [
        ("cp939", Code::Unimplemented),
        ("cp274", Code::Unimplemented),
        ("cp300", Code::Unimplemented),
        ("cp1133", Code::InvalidArgument),
        ("utf-8", Code::InvalidArgument),
    ] {
        let status = parse(&mut client, encoding, &[0xc1; 5])
            .await
            .expect_err(encoding);
        assert_eq!(status.code(), code, "{status:?}");
        assert!(status.message().contains(encoding), "{status:?}");
        assert!(status.message().contains("cp1047"), "{status:?}");
    }
}

#[tokio::test]
async fn service_info_lists_the_code_pages_that_resolve() {
    let mut client = client().await;
    let info = client
        .get_service_info(pb::GetServiceInfoRequest {})
        .await
        .expect("service info")
        .into_inner();
    assert_eq!(info.encodings.len(), 37);
    for encoding in &info.encodings {
        let events = parse(&mut client, encoding, &[0xc1; 5])
            .await
            .expect(encoding);
        assert_eq!(texts(&events), ["AAAAA"], "{encoding}");
    }
}

/// The trailer says it too, but whoever stores the Document has only this.
#[tokio::test]
async fn the_document_of_an_input_cut_short_says_so() {
    let mut client = client().await;
    for (size, warned) in [(10, false), (12, true)] {
        let events = parse(&mut client, "", &vec![0xc1; size])
            .await
            .expect("two whole records");
        assert_eq!(texts(&events), ["AAAAA", "AAAAA"]);
        let document = events
            .iter()
            .find_map(|event| match event {
                Event::Document(document) => Some(document),
                _ => None,
            })
            .expect("a Document");
        assert_eq!(!document.warnings.is_empty(), warned, "{size} bytes");
    }
}

/// A copybook whose amounts have the sign in front, in a character of its own.
#[tokio::test]
async fn a_separate_sign_is_read_and_a_wrong_one_names_the_field() {
    let mut client = client().await;
    let copybook = "01 R.\n05 ID PIC 9(2).\n\
                    05 BALANCE PIC S9(3)V99 SIGN IS LEADING SEPARATE CHARACTER.\n";
    // 07-12345 and 08+00050.
    let mut data = vec![0xf0, 0xf7, 0x60, 0xf1, 0xf2, 0xf3, 0xf4, 0xf5];
    data.extend([0xf0, 0xf8, 0x4e, 0xf0, 0xf0, 0xf0, 0xf5, 0xf0]);
    let events = parse_as(&mut client, "cp037", copybook, &data)
        .await
        .expect("parses");
    let Event::LayoutInfo(layout) = &events[0] else {
        panic!("the layout comes first: {:?}", events[0])
    };
    let field = &layout.records[0].fields[1];
    assert_eq!(
        (field.size, field.sign()),
        (6, pb::SignPosition::LeadingSeparate)
    );
    let balances: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            Event::Record(row) => row.cells[1].value.clone(),
            _ => None,
        })
        .map(|value| match value {
            pb::cell::Value::Decimal(decimal) => (decimal.text, decimal.unscaled),
            other => panic!("not a decimal: {other:?}"),
        })
        .collect();
    assert_eq!(
        balances,
        [
            ("-123.45".to_string(), Some(-12_345)),
            ("0.50".to_string(), Some(50))
        ]
    );

    // A digit where the sign belongs.
    data[2] = 0xf0;
    let status = parse_as(&mut client, "cp037", copybook, &data)
        .await
        .expect_err("no sign");
    assert_eq!(status.code(), Code::InvalidArgument, "{status:?}");
    assert!(status.message().contains("BALANCE"), "{status:?}");
}

/// A file with RECFM=VB as a transfer leaves it, read with a copybook.
#[tokio::test]
async fn a_blocked_file_with_its_descriptor_words_is_read_with_a_copybook() {
    let mut client = client().await;
    let options = pb::ParseOptions {
        emit_document: true,
        layout_source: Some(pb::parse_options::LayoutSource::Copybook(
            "01 R.\n05 TEXT PIC X(2).\n".to_owned(),
        )),
        record_framing: pb::RecordFraming::BdwRdw as i32,
        ..Default::default()
    };
    // A block of two records, and one of a single, longer record.
    let mut data = vec![0, 16, 0, 0];
    data.extend([0, 6, 0, 0, 0xc1, 0xc1, 0, 6, 0, 0, 0xc2, 0xc2]);
    data.extend([0, 11, 0, 0, 0, 7, 0, 0, 0xc3, 0xc3, 0xc4]);
    let events = parse_with(&mut client, options.clone(), &data)
        .await
        .expect("parses");
    assert_eq!(texts(&events), ["AA", "BB", "CC"]);
    assert!(
        matches!(&events[0], Event::LayoutInfo(layout)
            if layout.record_framing() == pb::RecordFraming::BdwRdw && layout.prefix_size == 4),
        "{:?}",
        events[0]
    );
    assert!(
        matches!(events.last(), Some(Event::Status(status))
            if status.bytes_consumed == 27 && status.undecoded_bytes == 1
                && status.warnings.is_empty()),
        "{:?}",
        events.last()
    );

    // The first segment of a spanned record.
    data[6] = 1;
    let status = parse_with(&mut client, options, &data)
        .await
        .expect_err("a spanned record");
    assert_eq!(status.code(), Code::Unimplemented, "{status:?}");
    assert!(status.message().contains("spanned"), "{status:?}");
}
