// SPDX-License-Identifier: Apache-2.0

use super::{DecodeOptions, RecordStream};
use crate::codec::Codec;
use crate::error::ParseError;
use crate::layout;
use crate::proto::v1 as pb;

/// Default decoder settings for the tests: cp037, strip controls, no caps.
fn options() -> DecodeOptions {
    DecodeOptions {
        codec: Codec::resolve("cp037").unwrap(),
        strip_control_characters: true,
        max_records: 0,
        abort_on_error: false,
    }
}

/// A four-byte fixed record: two characters and a two-digit zoned number.
fn simple_layout() -> layout::Layout {
    layout::resolve(&pb::ParseOptions {
        layout_source: Some(pb::parse_options::LayoutSource::Copybook(
            "01 R.\n05 CODE PIC X(2).\n05 QTY PIC 9(2).\n".into(),
        )),
        ..Default::default()
    })
    .expect("the copybook compiles")
}

/// Encode one four-byte record.
fn record(code: &str, qty: &str) -> Vec<u8> {
    let codec = Codec::resolve("cp037").unwrap();
    let mut bytes = codec.encode(code).unwrap();
    bytes.extend(codec.encode(qty).unwrap());
    bytes
}

/// Drain every record the stream can produce right now.
fn drain(stream: &mut RecordStream) -> Vec<pb::RecordRow> {
    let mut rows = Vec::new();
    while let Some(row) = stream.next_record().expect("no decode failure") {
        rows.push(row);
    }
    rows
}

#[test]
fn a_record_is_emitted_the_moment_its_last_byte_arrives() {
    let mut stream = RecordStream::new(simple_layout(), options());
    let bytes = record("AB", "42");
    // Three of four bytes: nothing can be decoded yet.
    stream.push(&bytes[..3]);
    assert!(
        drain(&mut stream).is_empty(),
        "a partial record yields nothing"
    );
    // The fourth byte completes it, with no further input and no end of
    // stream. This is the property the whole service exists for.
    stream.push(&bytes[3..]);
    let rows = drain(&mut stream);
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].cells[0].value,
        Some(pb::cell::Value::Text("AB".into()))
    );
    assert_eq!(rows[0].cells[1].value, Some(pb::cell::Value::Integer(42)));
    assert_eq!(rows[0].byte_offset, 0);
}

#[test]
fn rows_carry_their_own_index_and_byte_extent() {
    let mut stream = RecordStream::new(simple_layout(), options());
    for (index, code) in ["AA", "BB", "CC"].iter().enumerate() {
        stream.push(&record(code, "01"));
        let rows = drain(&mut stream);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].record_index, index as u64);
        assert_eq!(rows[0].row_index, index as u64);
        assert_eq!(rows[0].byte_offset, index as u64 * 4);
        // Offset plus length is the record's extent in the input, which is
        // the only location an EBCDIC record has.
        assert_eq!(rows[0].byte_length, 4);
    }
}

#[test]
fn a_record_split_across_chunks_survives_the_consumed_prefix_being_dropped() {
    let mut stream = RecordStream::new(simple_layout(), options());
    let mut bytes = record("AB", "42");
    bytes.extend(record("CD", "07"));
    // One whole record and half of the next: the first is consumed, and
    // the next push drops it from the buffer before appending.
    stream.push(&bytes[..6]);
    let first = drain(&mut stream);
    assert_eq!(first.len(), 1);
    stream.push(&bytes[6..]);
    let second = drain(&mut stream);
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].byte_offset, 4);
    assert_eq!(
        second[0].cells[0].value,
        Some(pb::cell::Value::Text("CD".into()))
    );
    assert_eq!(second[0].cells[1].value, Some(pb::cell::Value::Integer(7)));
}

#[test]
fn a_large_chunk_of_short_records_drains_in_linear_time() {
    // Four MiB is the default gRPC frame. Dropping each record from the
    // front of the buffer as it is consumed memmoves the rest of the
    // chunk once per record, which for a million four-byte records is
    // terabytes of copying; consuming by cursor is one pass.
    let one = record("AB", "42");
    let chunk: Vec<u8> = one.iter().copied().cycle().take(4 * 1024 * 1024).collect();
    let mut stream = RecordStream::new(simple_layout(), options());
    let started = std::time::Instant::now();
    stream.push(&chunk);
    let mut rows = 0u64;
    // Checked inside the loop: a quadratic drain would otherwise hang
    // the test for hours instead of failing it.
    while stream.next_record().expect("no decode failure").is_some() {
        rows += 1;
        assert!(
            started.elapsed() < std::time::Duration::from_mins(1),
            "the drain is not linear: {rows} records after {:?}",
            started.elapsed()
        );
    }
    assert_eq!(rows, 1024 * 1024);
    stream.finish_input();
    let status = stream.status().unwrap();
    assert_eq!(status.bytes_consumed, 4 * 1024 * 1024);
    assert_eq!(status.trailing_bytes, 0);
}

#[test]
fn a_layout_heavy_with_conditions_decodes_a_record_in_time_proportional_to_its_bytes() {
    use std::fmt::Write as _;

    // The heaviest condition list the compiler accepts, from a copybook
    // under one kibibyte: one field repeated 4096 times with 63 values on
    // it, which is a quarter-million condition values on the record.
    // Decoding used to clone the whole record layout, conditions and all,
    // once per record, so each four-kibibyte record cost a quarter-million
    // string allocations and a stream crawled at a few records a second.
    let mut source = String::from("01 R.\n05 F PIC X OCCURS 4096.\n88 C VALUE");
    for value in 0..63 {
        write!(source, " '{value:02}'").unwrap();
    }
    source.push_str(".\n");
    assert!(source.len() < 1024, "{} bytes", source.len());
    let layout = layout::resolve(&pb::ParseOptions {
        layout_source: Some(pb::parse_options::LayoutSource::Copybook(source)),
        ..Default::default()
    })
    .expect("the copybook is within every cap");
    assert_eq!(layout.records[0].fields.len(), 4096);

    let records = 256usize;
    let mut stream = RecordStream::new(layout, options());
    stream.push(&vec![0xc1; 4096 * records]);
    let started = std::time::Instant::now();
    let mut rows = 0usize;
    // Checked inside the loop so a slow decode fails the test early
    // instead of running for minutes first.
    while let Some(row) = stream.next_record().expect("no decode failure") {
        rows += 1;
        assert_eq!(row.cells.len(), 4096);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "decoding is not proportional to the bytes: {rows} records after {:?}",
            started.elapsed()
        );
    }
    assert_eq!(rows, records);
}

#[test]
fn a_trailing_partial_record_warns_and_is_not_an_error() {
    let mut stream = RecordStream::new(simple_layout(), options());
    stream.push(&record("AB", "42"));
    stream.push(&record("CD", "07")[..2]);
    drain(&mut stream);
    stream.finish_input();
    let status = stream.status().expect("a short tail is recoverable");
    assert_eq!(status.records_kept, 1);
    assert_eq!(status.bytes_received, 6);
    assert_eq!(status.bytes_consumed, 4);
    assert_eq!(status.trailing_bytes, 2);
    assert_eq!(status.warnings.len(), 1);
    assert_eq!(
        status.warnings[0].code,
        pb::WarningCode::TrailingPartialRecord as i32
    );
}

#[test]
fn abort_on_error_turns_the_same_tail_into_invalid_argument() {
    let mut stream = RecordStream::new(
        simple_layout(),
        DecodeOptions {
            abort_on_error: true,
            ..options()
        },
    );
    stream.push(&record("AB", "42"));
    stream.push(&[0xc3, 0xc4]);
    drain(&mut stream);
    stream.finish_input();
    let err = stream.status().unwrap_err();
    assert!(matches!(err, ParseError::Invalid(_)), "got {err:?}");
}

#[test]
fn max_records_stops_the_walk_and_stops_buffering() {
    let mut stream = RecordStream::new(
        simple_layout(),
        DecodeOptions {
            max_records: 2,
            ..options()
        },
    );
    for code in ["AA", "BB", "CC", "DD"] {
        stream.push(&record(code, "01"));
    }
    let rows = drain(&mut stream);
    assert_eq!(rows.len(), 2);
    stream.finish_input();
    let status = stream.status().unwrap();
    assert!(status.truncated);
    assert_eq!(status.records_kept, 2);
    assert_eq!(status.bytes_received, 16);
    assert_eq!(
        status.warnings[0].code,
        pb::WarningCode::MaxRecordsReached as i32
    );
}

#[test]
fn headers_and_footers_are_skipped_without_buffering_the_file() {
    let mut layout = simple_layout();
    layout.header_size = 3;
    layout.footer_size = 5;
    let mut stream = RecordStream::new(layout, options());
    stream.push(b"HDR");
    stream.push(&record("AB", "42"));
    // The footer's bytes are indistinguishable from data until the input
    // ends, so they must not be decoded early.
    stream.push(b"TRAIL");
    let rows = drain(&mut stream);
    assert_eq!(rows.len(), 1, "the footer is held back, not decoded");
    assert_eq!(
        rows[0].cells[0].value,
        Some(pb::cell::Value::Text("AB".into()))
    );
    stream.finish_input();
    let status = stream.status().unwrap();
    assert_eq!(status.records_kept, 1);
    assert!(status.warnings.is_empty(), "{:?}", status.warnings);
    assert_eq!(status.trailing_bytes, 0);
}

#[test]
fn an_input_shorter_than_its_own_boundaries_warns_rather_than_failing() {
    let mut layout = simple_layout();
    layout.header_size = 8;
    layout.footer_size = 8;
    let mut stream = RecordStream::new(layout, options());
    stream.push(b"tiny");
    drain(&mut stream);
    stream.finish_input();
    let status = stream.status().unwrap();
    assert_eq!(status.records_kept, 0);
    assert_eq!(
        status.warnings[0].code,
        pb::WarningCode::InputShorterThanBoundaries as i32
    );
}

#[test]
fn a_bad_packed_nibble_fails_the_stream_with_invalid_argument() {
    let layout = layout::resolve(&pb::ParseOptions {
        layout_source: Some(pb::parse_options::LayoutSource::Copybook(
            "01 R.\n05 AMOUNT PIC S9(5)V99 COMP-3.\n".into(),
        )),
        ..Default::default()
    })
    .unwrap();
    let mut stream = RecordStream::new(layout, options());
    // 0xa in a digit position rather than the sign position.
    stream.push(&[0x1a, 0x23, 0x45, 0x6c]);
    let err = stream.next_record().unwrap_err();
    let ParseError::Invalid(message) = &err else {
        panic!("got {err:?}")
    };
    assert!(message.contains("AMOUNT"), "the field is named: {message}");
    assert!(message.contains("nibble"), "{message}");
}

#[test]
fn a_blank_zoned_field_is_flagged_and_text_in_one_fails_the_stream() {
    let zoned = || {
        layout::resolve(&pb::ParseOptions {
            layout_source: Some(pb::parse_options::LayoutSource::Copybook(
                "01 R.\n05 NAME PIC X(2).\n05 QTY PIC 9(3).\n".into(),
            )),
            ..Default::default()
        })
        .unwrap()
    };
    let mut stream = RecordStream::new(zoned(), options());
    // "AB" then a blank quantity, then "CD" with a written zero.
    stream.push(&[0xc1, 0xc2, 0x40, 0x40, 0x40]);
    stream.push(&[0xc3, 0xc4, 0xf0, 0xf0, 0xf0]);
    let blank = stream.next_record().unwrap().unwrap();
    let zero = stream.next_record().unwrap().unwrap();
    for row in [&blank, &zero] {
        assert_eq!(row.cells[1].value, Some(pb::cell::Value::Integer(0)));
        assert!(!row.cells[0].blank, "the flag is for zoned numerics only");
    }
    assert!(blank.cells[1].blank, "an unwritten field says so");
    assert!(!zero.cells[1].blank, "a written zero is not blank");

    // The same layout laid over text: "ABCDE" has digit low nibbles all
    // the way through, and is still not a number.
    let mut stream = RecordStream::new(zoned(), options());
    stream.push(&[0xc1, 0xc2, 0xc3, 0xc4, 0xc5]);
    let err = stream.next_record().unwrap_err();
    let ParseError::Invalid(message) = &err else {
        panic!("got {err:?}")
    };
    assert!(message.contains("QTY"), "the field is named: {message}");
    assert!(message.contains("zone"), "{message}");
}

#[test]
fn selectors_route_records_to_their_own_schema() {
    let layout = layout::resolve(&pb::ParseOptions {
        layout_source: Some(pb::parse_options::LayoutSource::Layout(pb::EbcdicLayout {
            record_type_field: Some(pb::EbcdicField {
                name: "RECTYPE".into(),
                size: 1,
                r#type: pb::FieldType::String as i32,
                ..Default::default()
            }),
            records: vec![
                pb::EbcdicRecordLayout {
                    name: "CUSTOMER".into(),
                    selector: Some("C".into()),
                    fields: vec![pb::EbcdicField {
                        name: "NAME".into(),
                        size: 4,
                        r#type: pb::FieldType::String as i32,
                        ..Default::default()
                    }],
                },
                pb::EbcdicRecordLayout {
                    name: "ORDER".into(),
                    selector: Some("O".into()),
                    fields: vec![pb::EbcdicField {
                        name: "QTY".into(),
                        size: 2,
                        r#type: pb::FieldType::ZonedDecimal as i32,
                        ..Default::default()
                    }],
                },
            ],
            ..Default::default()
        })),
        ..Default::default()
    })
    .unwrap();
    let codec = Codec::resolve("cp037").unwrap();
    let mut stream = RecordStream::new(layout, options());
    stream.push(&codec.encode("CJane").unwrap());
    stream.push(&codec.encode("O12").unwrap());
    stream.push(&codec.encode("CBob!").unwrap());
    let rows = drain(&mut stream);
    assert_eq!(
        rows.iter()
            .map(|r| (r.record_type.as_str(), r.row_index))
            .collect::<Vec<_>>(),
        vec![("CUSTOMER", 0), ("ORDER", 0), ("CUSTOMER", 1)]
    );
    stream.finish_input();
    let status = stream.status().unwrap();
    assert_eq!(status.rows_per_record_type["CUSTOMER"], 2);
    assert_eq!(status.rows_per_record_type["ORDER"], 1);
}

#[test]
fn an_unmatched_selector_is_invalid_argument_because_the_length_is_unknown() {
    let layout = layout::resolve(&pb::ParseOptions {
        layout_source: Some(pb::parse_options::LayoutSource::Layout(pb::EbcdicLayout {
            record_type_field: Some(pb::EbcdicField {
                name: "RECTYPE".into(),
                size: 1,
                r#type: pb::FieldType::String as i32,
                ..Default::default()
            }),
            records: vec![pb::EbcdicRecordLayout {
                name: "CUSTOMER".into(),
                selector: Some("C".into()),
                fields: vec![pb::EbcdicField {
                    name: "NAME".into(),
                    size: 4,
                    r#type: pb::FieldType::String as i32,
                    ..Default::default()
                }],
            }],
            ..Default::default()
        })),
        ..Default::default()
    })
    .unwrap();
    let codec = Codec::resolve("cp037").unwrap();
    let mut stream = RecordStream::new(layout, options());
    stream.push(&codec.encode("XJane").unwrap());
    let err = stream.next_record().unwrap_err();
    assert!(
        matches!(&err, ParseError::Invalid(m) if m.contains("selector")),
        "got {err:?}"
    );
}

#[test]
fn a_length_prefix_makes_records_variable_length() {
    let layout = layout::resolve(&pb::ParseOptions {
        layout_source: Some(pb::parse_options::LayoutSource::Layout(pb::EbcdicLayout {
            record_length_field: Some(pb::EbcdicField {
                name: "RECLEN".into(),
                size: 2,
                r#type: pb::FieldType::ZonedDecimal as i32,
                ..Default::default()
            }),
            records: vec![pb::EbcdicRecordLayout {
                name: "NOTE".into(),
                selector: None,
                fields: vec![pb::EbcdicField {
                    name: "TEXT".into(),
                    size: 4,
                    r#type: pb::FieldType::String as i32,
                    ..Default::default()
                }],
            }],
            ..Default::default()
        })),
        ..Default::default()
    })
    .unwrap();
    let codec = Codec::resolve("cp037").unwrap();
    let mut stream = RecordStream::new(layout, options());
    // Length 06 = a 2-byte prefix plus the schema's 4 bytes exactly.
    stream.push(&codec.encode("06ABCD").unwrap());
    // Length 09 = the same 4 bytes plus 3 bytes of inter-record slack,
    // which the prefix exists to let the walk step over.
    stream.push(&codec.encode("09WXYZ...").unwrap());
    stream.push(&codec.encode("06LAST").unwrap());
    let rows = drain(&mut stream);
    assert_eq!(
        rows.iter()
            .map(|r| r.cells[0].value.clone().unwrap())
            .collect::<Vec<_>>(),
        vec![
            pb::cell::Value::Text("ABCD".into()),
            pb::cell::Value::Text("WXYZ".into()),
            pb::cell::Value::Text("LAST".into()),
        ]
    );
    assert_eq!(
        rows.iter().map(|r| r.byte_offset).collect::<Vec<_>>(),
        vec![0, 6, 15]
    );
    // The declared length is the extent, slack bytes included: the schema
    // alone cannot say how wide a length-prefixed record was.
    assert_eq!(
        rows.iter().map(|r| r.byte_length).collect::<Vec<_>>(),
        vec![6, 9, 6]
    );
    // The slack is stepped over, not decoded, and each row says how much
    // of it there was, so a schema missing trailing fields is visible.
    assert_eq!(
        rows.iter().map(|r| r.undecoded_bytes).collect::<Vec<_>>(),
        vec![0, 3, 0]
    );
    stream.finish_input();
    let status = stream.status().unwrap();
    assert_eq!(status.undecoded_bytes, 3);
    assert_eq!(status.records_with_undecoded_bytes, 1);
}

#[test]
fn a_declared_length_shorter_than_the_schema_is_invalid_argument() {
    // Docling slices the short body with Python's forgiving indexing and
    // decodes whatever is there. Truncating a field silently is how a
    // balance comes back off by three digits, so this build refuses.
    let layout = layout::resolve(&pb::ParseOptions {
        layout_source: Some(pb::parse_options::LayoutSource::Layout(pb::EbcdicLayout {
            record_length_field: Some(pb::EbcdicField {
                name: "RECLEN".into(),
                size: 2,
                r#type: pb::FieldType::ZonedDecimal as i32,
                ..Default::default()
            }),
            records: vec![pb::EbcdicRecordLayout {
                name: "NOTE".into(),
                selector: None,
                fields: vec![pb::EbcdicField {
                    name: "TEXT".into(),
                    size: 8,
                    r#type: pb::FieldType::String as i32,
                    ..Default::default()
                }],
            }],
            ..Default::default()
        })),
        ..Default::default()
    })
    .unwrap();
    let codec = Codec::resolve("cp037").unwrap();
    let mut stream = RecordStream::new(layout, options());
    stream.push(&codec.encode("05ABC").unwrap());
    let err = stream.next_record().unwrap_err();
    assert!(
        matches!(&err, ParseError::Invalid(m) if m.contains("TEXT")),
        "got {err:?}"
    );
}

#[test]
fn a_length_shorter_than_the_prefix_is_invalid_argument() {
    let layout = layout::resolve(&pb::ParseOptions {
        layout_source: Some(pb::parse_options::LayoutSource::Layout(pb::EbcdicLayout {
            record_length_field: Some(pb::EbcdicField {
                name: "RECLEN".into(),
                size: 2,
                r#type: pb::FieldType::ZonedDecimal as i32,
                ..Default::default()
            }),
            records: vec![pb::EbcdicRecordLayout {
                name: "NOTE".into(),
                selector: None,
                fields: vec![pb::EbcdicField {
                    name: "TEXT".into(),
                    size: 4,
                    r#type: pb::FieldType::String as i32,
                    ..Default::default()
                }],
            }],
            ..Default::default()
        })),
        ..Default::default()
    })
    .unwrap();
    let codec = Codec::resolve("cp037").unwrap();
    let mut stream = RecordStream::new(layout, options());
    stream.push(&codec.encode("01ABCD").unwrap());
    let err = stream.next_record().unwrap_err();
    assert!(
        matches!(&err, ParseError::Invalid(m) if m.contains("shorter than its own")),
        "got {err:?}"
    );
}

#[test]
fn wide_packed_values_stay_exact_as_decimals_rather_than_integers() {
    let layout = layout::resolve(&pb::ParseOptions {
        layout_source: Some(pb::parse_options::LayoutSource::Layout(pb::EbcdicLayout {
            records: vec![pb::EbcdicRecordLayout {
                name: "BIG".into(),
                selector: None,
                fields: vec![pb::EbcdicField {
                    name: "HUGE".into(),
                    size: 12,
                    r#type: pb::FieldType::PackedDecimal as i32,
                    ..Default::default()
                }],
            }],
            ..Default::default()
        })),
        ..Default::default()
    })
    .unwrap();
    let mut stream = RecordStream::new(layout, options());
    // 23 digits of 9 with a positive sign: past i64 by five orders.
    let mut bytes = vec![0x99; 11];
    bytes.push(0x9c);
    stream.push(&bytes);
    let row = stream.next_record().unwrap().unwrap();
    let Some(pb::cell::Value::Decimal(decimal)) = &row.cells[0].value else {
        panic!(
            "a 23-digit number cannot be an int64 cell: {:?}",
            row.cells[0].value
        );
    };
    assert_eq!(decimal.text, "9".repeat(23));
    assert_eq!(decimal.scale, 0);
    assert!(decimal.unscaled.is_none(), "no lossy int64 is offered");
}

/// `body` behind the descriptor word that belongs to it.
fn with_word(body: &[u8]) -> Vec<u8> {
    let length = u16::try_from(body.len() + 4).unwrap();
    let mut out = length.to_be_bytes().to_vec();
    out.extend([0, 0]);
    out.extend(body);
    out
}

/// A copybook of one five-byte record, read with these descriptor words.
fn framed_layout(framing: pb::RecordFraming) -> layout::Layout {
    layout::resolve(&pb::ParseOptions {
        layout_source: Some(pb::parse_options::LayoutSource::Copybook(
            "01 R.\n05 CODE PIC X(3).\n05 QTY PIC 9(2).\n".into(),
        )),
        record_framing: framing as i32,
        ..Default::default()
    })
    .expect("the copybook compiles")
}

/// EBCDIC bytes of `text`.
fn ebcdic(text: &str) -> Vec<u8> {
    Codec::resolve("cp037").unwrap().encode(text).unwrap()
}

/// Two blocks with three records, the second with more bytes than its schema,
/// and zeros at the end of the first block.
fn blocked_file() -> Vec<u8> {
    let mut first = with_word(&ebcdic("ABC01"));
    first.extend(with_word(&ebcdic("DEF02MORE")));
    first.extend([0; 6]);
    let mut file = with_word(&first);
    file.extend(with_word(&with_word(&ebcdic("GHI03"))));
    file
}

#[test]
fn a_blocked_file_reads_the_same_however_it_is_cut_into_chunks() {
    let file = blocked_file();
    for chunk in 1..=file.len() {
        let mut stream = RecordStream::new(framed_layout(pb::RecordFraming::BdwRdw), options());
        let mut rows = Vec::new();
        for piece in file.chunks(chunk) {
            stream.push(piece);
            rows.extend(drain(&mut stream));
        }
        stream.finish_input();
        assert_eq!(
            rows.iter()
                .map(|row| {
                    let pb::cell::Value::Text(code) = row.cells[0].value.clone().unwrap() else {
                        panic!("CODE is text");
                    };
                    (code, row.cells[1].value.clone().unwrap())
                })
                .collect::<Vec<_>>(),
            [("ABC", 1), ("DEF", 2), ("GHI", 3)]
                .map(|(code, qty)| (code.to_string(), pb::cell::Value::Integer(qty)))
        );
        // A record's extent begins at its own word, behind the block's.
        assert_eq!(
            rows.iter()
                .map(|row| (row.byte_offset, row.byte_length, row.undecoded_bytes))
                .collect::<Vec<_>>(),
            [(4, 9, 0), (13, 13, 4), (36, 9, 0)]
        );
        let status = stream.status().unwrap();
        assert_eq!(status.bytes_consumed, file.len() as u64);
        assert_eq!(status.trailing_bytes, 0);
        assert!(status.warnings.is_empty(), "{:?}", status.warnings);
    }
}

#[test]
fn records_with_descriptor_words_and_no_blocks() {
    let mut stream = RecordStream::new(framed_layout(pb::RecordFraming::Rdw), options());
    stream.push(&with_word(&ebcdic("ABC01")));
    stream.push(&with_word(&ebcdic("DEF02..")));
    let rows = drain(&mut stream);
    assert_eq!(
        rows.iter()
            .map(|row| (row.byte_offset, row.byte_length, row.undecoded_bytes))
            .collect::<Vec<_>>(),
        [(0, 9, 0), (9, 11, 2)]
    );
    // Zeros are padding only at the end of a block.
    stream.push(&[0; 4]);
    let err = stream.next_record().unwrap_err();
    assert!(
        matches!(&err, ParseError::Invalid(m) if m.contains("byte 20")),
        "got {err:?}"
    );
}

/// Blocked records of one of two schemas, told apart by a letter behind the
/// record's word.
fn typed_layout() -> layout::Layout {
    let record = |name: &str, selector: &str, size| pb::EbcdicRecordLayout {
        name: name.into(),
        selector: Some(selector.into()),
        fields: vec![pb::EbcdicField {
            name: "TEXT".into(),
            size,
            r#type: pb::FieldType::String as i32,
            ..Default::default()
        }],
    };
    layout::resolve(&pb::ParseOptions {
        layout_source: Some(pb::parse_options::LayoutSource::Layout(pb::EbcdicLayout {
            record_type_field: Some(pb::EbcdicField {
                name: "KIND".into(),
                size: 1,
                r#type: pb::FieldType::String as i32,
                ..Default::default()
            }),
            records: vec![record("HEAD", "H", 2), record("LINE", "L", 6)],
            ..Default::default()
        })),
        record_framing: pb::RecordFraming::BdwRdw as i32,
        ..Default::default()
    })
    .unwrap()
}

#[test]
fn a_record_type_is_read_behind_the_descriptor_word() {
    let mut block = with_word(&ebcdic("HAB"));
    block.extend(with_word(&ebcdic("Labcdef")));
    let mut stream = RecordStream::new(typed_layout(), options());
    stream.push(&with_word(&block));
    let rows = drain(&mut stream);
    assert_eq!(
        rows.iter()
            .map(|row| (
                row.record_type.as_str(),
                row.cells[0].value.clone().unwrap()
            ))
            .collect::<Vec<_>>(),
        [
            ("HEAD", pb::cell::Value::Text("AB".into())),
            ("LINE", pb::cell::Value::Text("abcdef".into()))
        ]
    );
}

#[test]
fn a_block_too_short_for_the_record_type_does_not_take_it_from_the_next() {
    let mut file = with_word(&with_word(&[]));
    file.extend(with_word(&with_word(&ebcdic("HAB"))));
    let mut stream = RecordStream::new(typed_layout(), options());
    stream.push(&file);
    let err = stream.next_record().unwrap_err();
    assert!(
        matches!(&err, ParseError::Invalid(m) if m.contains("byte 4") && m.contains("4 left")),
        "got {err:?}"
    );
}

#[test]
fn a_record_that_ends_inside_its_filler_is_shorter_than_its_schema() {
    let layout = |framing: pb::RecordFraming| {
        layout::resolve(&pb::ParseOptions {
            layout_source: Some(pb::parse_options::LayoutSource::Copybook(
                "01 R.\n05 CODE PIC X(3).\n05 FILLER PIC X(4).\n".into(),
            )),
            record_framing: framing as i32,
            ..Default::default()
        })
        .unwrap()
    };
    let mut whole = RecordStream::new(layout(pb::RecordFraming::Rdw), options());
    whole.push(&with_word(&ebcdic("ABC1234")));
    assert_eq!(drain(&mut whole).len(), 1);

    let mut short = RecordStream::new(layout(pb::RecordFraming::Rdw), options());
    short.push(&with_word(&ebcdic("ABC123")));
    let err = short.next_record().unwrap_err();
    assert!(
        matches!(&err, ParseError::Invalid(m) if m.contains("is 6 bytes but its filler needs bytes 3..7")),
        "got {err:?}"
    );
}

#[test]
fn a_record_that_passes_the_end_of_its_block_is_invalid_before_it_is_complete() {
    let mut stream = RecordStream::new(framed_layout(pb::RecordFraming::BdwRdw), options());
    // The block has room for five bytes, the record says it has nine.
    let mut file = vec![0, 9, 0, 0];
    file.extend(with_word(&ebcdic("ABC01")).iter().take(5));
    stream.push(&file);
    let err = stream.next_record().unwrap_err();
    assert!(
        matches!(&err, ParseError::Invalid(m) if m.contains("byte 4") && m.contains("5 left")),
        "got {err:?}"
    );
}

#[test]
fn an_input_that_ends_inside_a_block_says_so() {
    let file = blocked_file();
    // The first block has 32 bytes: its word, records of 9 and 13 bytes, and
    // 6 zeros. The input ends behind the first of those records.
    let end = 4 + 9;
    let missing = 32 - end;
    let mut stream = RecordStream::new(framed_layout(pb::RecordFraming::BdwRdw), options());
    stream.push(&file[..end]);
    assert_eq!(drain(&mut stream).len(), 1);
    stream.finish_input();
    let status = stream.status().unwrap();
    assert_eq!(status.warnings.len(), 1);
    assert_eq!(
        status.warnings[0].code,
        pb::WarningCode::TrailingPartialRecord as i32
    );
    assert!(
        status.warnings[0]
            .message
            .contains(&format!("{missing} of the block's bytes are missing")),
        "{}",
        status.warnings[0].message
    );

    let strict = DecodeOptions {
        abort_on_error: true,
        ..options()
    };
    let mut stream = RecordStream::new(framed_layout(pb::RecordFraming::BdwRdw), strict);
    stream.push(&file[..end]);
    drain(&mut stream);
    stream.finish_input();
    assert!(matches!(stream.status(), Err(ParseError::Invalid(_))));

    // A parse the client asked to stop there is not cut short.
    let first_only = DecodeOptions {
        max_records: 1,
        ..options()
    };
    let mut stream = RecordStream::new(framed_layout(pb::RecordFraming::BdwRdw), first_only);
    stream.push(&file[..end]);
    drain(&mut stream);
    stream.finish_input();
    assert_eq!(stream.status().unwrap().warnings, vec![]);
}

#[test]
fn a_bad_prefix_field_is_named() {
    let layout = layout::resolve(&pb::ParseOptions {
        layout_source: Some(pb::parse_options::LayoutSource::Layout(pb::EbcdicLayout {
            record_length_field: Some(pb::EbcdicField {
                name: "LEN".into(),
                size: 3,
                r#type: pb::FieldType::ZonedDecimal as i32,
                sign: pb::SignPosition::LeadingSeparate as i32,
                ..Default::default()
            }),
            records: vec![pb::EbcdicRecordLayout {
                name: "NOTE".into(),
                selector: None,
                fields: vec![pb::EbcdicField {
                    name: "TEXT".into(),
                    size: 3,
                    r#type: pb::FieldType::String as i32,
                    ..Default::default()
                }],
            }],
            ..Default::default()
        })),
        ..Default::default()
    })
    .unwrap();
    let mut stream = RecordStream::new(layout, options());
    stream.push(&[0xf0, 0xf0, 0xf6, 0xc1, 0xc2, 0xc3]);
    let err = stream.next_record().unwrap_err();
    assert!(
        matches!(&err, ParseError::Invalid(m) if m.contains("\"LEN\"") && m.contains("byte 0")),
        "got {err:?}"
    );
}
