// SPDX-License-Identifier: Apache-2.0

//! A Document says itself what is missing from it, and what a trailer says of
//! a parse that was cut short does not depend on how the upload was chunked.

use grpc_ebcdic::codec::Codec;
use grpc_ebcdic::document_fold::integrity_errors;
use grpc_ebcdic::proto::document::v1 as doc;
use grpc_ebcdic::proto::v1 as pb;
use grpc_ebcdic::stream::DecodeOptions;
use grpc_ebcdic::{DocumentFold, RecordStream, layout};
use pb::parse_ebcdic_response::Event;

const HEADER: &str = "HH";

/// Records of three bytes behind a header of two: a type and a value.
fn options(footer_size: u32) -> pb::ParseOptions {
    let field = |name: &str, size| pb::EbcdicField {
        name: name.into(),
        size,
        r#type: pb::FieldType::String as i32,
        ..Default::default()
    };
    let record = |name: &str, selector: &str| pb::EbcdicRecordLayout {
        name: name.into(),
        selector: Some(selector.into()),
        fields: vec![field("VALUE", 2)],
    };
    pb::ParseOptions {
        layout_source: Some(pb::parse_options::LayoutSource::Layout(pb::EbcdicLayout {
            record_type_field: Some(field("KIND", 1)),
            header_size: 2,
            footer_size,
            records: vec![
                record("UNUSED", "U"),
                record("CARD", "C"),
                record("ITEM", "I"),
            ],
            ..Default::default()
        })),
        ..Default::default()
    }
}

/// Parses `text`, sent in chunks of `chunk` bytes, as the service does.
fn parse(
    text: &str,
    chunk: usize,
    max_records: u64,
    fold: DocumentFold,
) -> (pb::ParseStatus, doc::Document) {
    parse_with_footer(text, 0, chunk, max_records, fold)
}

/// The same, for an input whose last `footer` bytes are no records.
fn parse_with_footer(
    text: &str,
    footer: u32,
    chunk: usize,
    max_records: u64,
    mut fold: DocumentFold,
) -> (pb::ParseStatus, doc::Document) {
    let layout = layout::resolve(&options(footer)).expect("the layout resolves");
    let codec = Codec::resolve("cp037").expect("a code page");
    let input = codec.encode(text).expect("the text encodes");
    fold.consume(&Event::LayoutInfo(layout.to_layout_info("cp037")));
    let mut walk = RecordStream::new(
        layout,
        DecodeOptions {
            codec,
            strip_control_characters: true,
            max_records,
            abort_on_error: false,
        },
    );
    for part in input.chunks(chunk) {
        walk.push(part);
        while let Some(row) = walk.next_record().expect("the records decode") {
            fold.consume(&Event::Record(row));
        }
    }
    walk.finish_input();
    let mut status = walk.status().expect("the walk ends cleanly");
    status.warnings.extend(fold.truncation_warnings());
    fold.consume(&Event::Status(status.clone()));
    let document = fold.take();
    assert_eq!(integrity_errors(&document), Vec::<String>::new());
    (status, document)
}

fn fold() -> DocumentFold {
    DocumentFold::new("9.9.9-test")
}

#[test]
fn a_parse_cut_by_max_records_says_so_in_the_document() {
    let text = format!("{HEADER}C01I02C03I04C05");
    for chunk in 1..=text.len() {
        let (status, document) = parse(&text, chunk, 2, fold());
        assert!(status.truncated);
        assert_eq!(status.records_kept, 2);
        assert_eq!(
            (status.bytes_consumed, status.bytes_received),
            (8, 17),
            "in chunks of {chunk}"
        );
        assert_eq!(status.warnings[0].byte_offset, 8, "in chunks of {chunk}");
        assert_eq!(status.trailing_bytes, 0, "in chunks of {chunk}");
        assert_eq!(
            document.warnings,
            [doc::CollectorWarning {
                source: Some(doc::CollectorSource {
                    collector: "ebcdic".into(),
                    model: Some("proto".into()),
                    version: Some("9.9.9-test".into()),
                    ..Default::default()
                }),
                message: "stopped after 2 records; 9 bytes of input were not decoded".into(),
                code: doc::WarningCode::SourceContentTruncated as i32,
                bytes_kept: Some(8),
                bytes_total: Some(17),
                ..Default::default()
            }],
            "in chunks of {chunk}"
        );
    }
}

/// A parse that ends where the records do has cut nothing off, although it
/// reached `max_records`. A footer is not a record that was left out.
#[test]
fn exactly_max_records_is_a_whole_document() {
    for (text, footer) in [("HHC01I02", 0), ("HHC01I02FFF", 3)] {
        for chunk in 1..=text.len() {
            let (status, document) = parse_with_footer(text, footer, chunk, 2, fold());
            let of = format!("{text} in chunks of {chunk}");
            assert_eq!((status.records_kept, status.bytes_consumed), (2, 8), "{of}");
            assert_eq!(
                (status.truncated, status.trailing_bytes),
                (false, 0),
                "{of}"
            );
            assert_eq!(
                (status.warnings, document.warnings),
                (vec![], vec![]),
                "{of}"
            );
        }
    }
}

/// One byte more is input that was not decoded, and the footer is not part of
/// what the warning counts.
#[test]
fn one_byte_past_max_records_is_a_cut() {
    for chunk in 1..=12 {
        let (status, document) = parse_with_footer("HHC01I02CFFF", 3, chunk, 2, fold());
        assert!(status.truncated, "in chunks of {chunk}");
        assert_eq!(status.trailing_bytes, 0, "in chunks of {chunk}");
        let [warning] = &document.warnings[..] else {
            panic!("one warning: {:?}", document.warnings);
        };
        assert_eq!(warning.code(), doc::WarningCode::SourceContentTruncated);
        assert_eq!(
            warning.message,
            "stopped after 2 records; 1 bytes of input were not decoded"
        );
    }
}

#[test]
fn an_input_that_ends_too_early_says_so_in_the_document() {
    let (_, document) = parse("HHC01I0", 64, 0, fold());
    let [warning] = &document.warnings[..] else {
        panic!("one warning: {:?}", document.warnings);
    };
    assert_eq!(warning.code(), doc::WarningCode::SourceInputIncomplete);
    assert_eq!(
        (warning.bytes_kept, warning.bytes_total),
        (Some(5), Some(7))
    );

    let (_, document) = parse("H", 64, 0, fold());
    let [warning] = &document.warnings[..] else {
        panic!("one warning: {:?}", document.warnings);
    };
    assert_eq!(warning.code(), doc::WarningCode::SourceInputIncomplete);
    assert_eq!((warning.bytes_kept, warning.bytes_total), (None, None));
}

/// Each shortened table is named, past those that are whole or left out.
#[test]
fn rows_dropped_from_a_table_are_a_warning_about_that_table() {
    let (status, document) = parse("HHC01I02I03I04I0", 64, 0, fold().with_row_cap(1));
    let of = |warning: &doc::CollectorWarning| (warning.code(), warning.item_ref.clone());
    assert_eq!(
        document.warnings.iter().map(of).collect::<Vec<_>>(),
        [
            (doc::WarningCode::SourceInputIncomplete, None),
            (
                doc::WarningCode::SourceContentTruncated,
                Some("#/tables/1".into())
            ),
        ]
    );
    let messages: Vec<_> = document.warnings.iter().map(|w| &w.message).collect();
    let trailer: Vec<_> = status.warnings.iter().map(|w| &w.message).collect();
    assert_eq!(messages, trailer);

    let (_, document) = parse("HHC01I02I03C04", 64, 0, fold().with_row_cap(1));
    let refs: Vec<_> = document
        .warnings
        .iter()
        .map(doc::CollectorWarning::item_ref)
        .collect();
    assert_eq!(refs, ["#/tables/0", "#/tables/1"]);
}

#[test]
fn a_whole_document_has_no_warnings() {
    let (status, document) = parse("HHC01I02", 1, 0, fold());
    assert_eq!((status.warnings, document.warnings), (vec![], vec![]));
}

/// The number a record has in the file, whichever table its row went to and
/// however many rows a table lost.
#[test]
fn a_row_keeps_the_number_of_its_record() {
    let numbers = |text, max_records, fold| -> Vec<Vec<Option<u64>>> {
        let (_, document) = parse(text, 64, max_records, fold);
        let tables = document.tables.iter();
        tables
            .map(|table| {
                let data = table.data.as_ref().expect("a table has data");
                data.row_prov.iter().map(|row| row.record_index).collect()
            })
            .collect()
    };
    // The first entry is the header row, which is no record.
    assert_eq!(
        numbers("HHC01I02C03I04", 0, fold()),
        [vec![None, Some(0), Some(2)], vec![None, Some(1), Some(3)]]
    );
    assert_eq!(
        numbers("HHI01I02C03I04", 0, fold().with_row_cap(1)),
        [vec![None, Some(2)], vec![None, Some(0)]]
    );
    assert_eq!(
        numbers("HHI01I02C03I04", 3, fold()),
        [vec![None, Some(2)], vec![None, Some(0), Some(1)]]
    );
}
