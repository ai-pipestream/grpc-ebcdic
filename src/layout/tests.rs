use super::{FieldKind, resolve};
use crate::error::ParseError;
use crate::proto::v1 as pb;

/// A three-field layout: text, packed, filler.
fn sample_layout() -> pb::EbcdicLayout {
    pb::EbcdicLayout {
        records: vec![pb::EbcdicRecordLayout {
            name: "CUSTOMER".into(),
            selector: None,
            fields: vec![
                pb::EbcdicField {
                    name: "NAME".into(),
                    size: 8,
                    r#type: pb::FieldType::String as i32,
                    ..Default::default()
                },
                pb::EbcdicField {
                    name: "BALANCE".into(),
                    size: 5,
                    r#type: pb::FieldType::PackedDecimal as i32,
                    scale: 2,
                    ..Default::default()
                },
                pb::EbcdicField {
                    name: String::new(),
                    size: 3,
                    r#type: pb::FieldType::Skip as i32,
                    ..Default::default()
                },
            ],
        }],
        ..Default::default()
    }
}

/// Wrap a layout in the options message.
fn options(layout: pb::EbcdicLayout) -> pb::ParseOptions {
    pb::ParseOptions {
        layout_source: Some(pb::parse_options::LayoutSource::Layout(layout)),
        ..Default::default()
    }
}

#[test]
fn offsets_are_the_running_sum_of_the_sizes() {
    let layout = resolve(&options(sample_layout())).expect("valid layout");
    let record = &layout.records[0];
    assert_eq!(record.size, 16);
    assert_eq!(
        record
            .fields
            .iter()
            .map(|f| (f.offset, f.size))
            .collect::<Vec<_>>(),
        vec![(0, 8), (8, 5), (13, 3)]
    );
    assert_eq!(record.fields[2].kind, FieldKind::Skip);
}

#[test]
fn a_flat_layout_form_still_gives_every_field_a_path() {
    // The protobuf and JSON forms have no groups and no levels, so a
    // consumer of the schema reads `path` unconditionally and gets the
    // field name when that is all there is.
    let layout = resolve(&options(sample_layout())).expect("valid layout");
    let record = &layout.records[0];
    assert_eq!(
        record
            .fields
            .iter()
            .map(|f| f.declaration.path.as_str())
            .collect::<Vec<_>>(),
        vec!["NAME", "BALANCE", ""]
    );
    assert!(
        record.fields.iter().all(|f| f.declaration.level.is_none()
            && f.declaration.occurs_index.is_none()
            && f.declaration.conditions.is_empty()),
        "a flat form declares no hierarchy and must not invent one"
    );
}

#[test]
fn a_missing_layout_is_invalid_argument_and_says_why() {
    let err = resolve(&pb::ParseOptions::default()).unwrap_err();
    let ParseError::Invalid(message) = &err else {
        panic!("got {err:?}")
    };
    assert!(message.contains("copybook"), "{message}");
    assert!(message.contains("layout_json"), "{message}");
}

#[test]
fn an_explicit_offset_may_leave_a_gap_but_never_overlap() {
    let mut layout = sample_layout();
    layout.records[0].fields[1].offset = Some(10);
    let resolved = resolve(&options(layout.clone())).expect("a gap is a legal skip");
    assert_eq!(resolved.records[0].fields[1].offset, 10);
    assert_eq!(resolved.records[0].size, 18);

    layout.records[0].fields[1].offset = Some(4);
    let err = resolve(&options(layout)).unwrap_err();
    let ParseError::Invalid(message) = &err else {
        panic!("got {err:?}")
    };
    assert!(message.contains("overlap"), "{message}");
}

#[test]
fn several_schemas_need_a_record_type_field_and_unique_selectors() {
    let mut layout = sample_layout();
    let mut second = layout.records[0].clone();
    second.name = "ORDER".into();
    layout.records.push(second);

    let err = resolve(&options(layout.clone())).unwrap_err();
    assert!(
        matches!(&err, ParseError::Invalid(m) if m.contains("record_type_field")),
        "got {err:?}"
    );

    layout.record_type_field = Some(pb::EbcdicField {
        name: "RECTYPE".into(),
        size: 1,
        r#type: pb::FieldType::String as i32,
        ..Default::default()
    });
    let err = resolve(&options(layout.clone())).unwrap_err();
    assert!(
        matches!(&err, ParseError::Invalid(m) if m.contains("selector")),
        "got {err:?}"
    );

    layout.records[0].selector = Some("C".into());
    layout.records[1].selector = Some("C".into());
    let err = resolve(&options(layout.clone())).unwrap_err();
    assert!(
        matches!(&err, ParseError::Invalid(m) if m.contains("matches two schemas")),
        "got {err:?}"
    );

    layout.records[1].selector = Some("O".into());
    let resolved = resolve(&options(layout)).expect("distinct selectors resolve");
    assert_eq!(resolved.prefix_size, 1);
    assert_eq!(
        resolved.select(Some("O")).map(|r| r.name.as_str()),
        Some("ORDER")
    );
    assert!(resolved.select(Some("Z")).is_none());
}

#[test]
fn duplicate_field_names_are_rejected_but_fillers_may_repeat() {
    let mut layout = sample_layout();
    layout.records[0].fields[1].name = "NAME".into();
    let err = resolve(&options(layout)).unwrap_err();
    assert!(
        matches!(&err, ParseError::Invalid(m) if m.contains("two fields named")),
        "got {err:?}"
    );

    let mut layout = sample_layout();
    let filler = layout.records[0].fields[2].clone();
    layout.records[0].fields.push(filler);
    resolve(&options(layout)).expect("two anonymous fillers are fine");
}

#[test]
fn an_unknown_field_type_is_unimplemented_not_text() {
    // A newer client's type, such as a float or native binary, must not
    // be decoded as character data.
    let mut layout = sample_layout();
    layout.records[0].fields[1].r#type = 99;
    let err = resolve(&options(layout)).unwrap_err();
    assert!(
        matches!(&err, ParseError::Unsupported(m) if m.contains("99") && m.contains("BALANCE")),
        "got {err:?}"
    );

    // The prefix fields go through the same path.
    let mut layout = sample_layout();
    layout.record_type_field = Some(pb::EbcdicField {
        name: "KIND".into(),
        size: 1,
        r#type: 42,
        ..Default::default()
    });
    let err = resolve(&options(layout)).unwrap_err();
    assert!(matches!(err, ParseError::Unsupported(_)), "got {err:?}");
}

#[test]
fn a_filler_with_an_implied_decimal_still_resolves() {
    // FILLER keeps its picture's scale but is skipped, never rendered.
    let copybook = "       01 REC.\n\
                        \x20          05 A PIC X.\n\
                        \x20          05 FILLER PIC S9(3)V99 COMP-3.\n";
    resolve(&pb::ParseOptions {
        layout_source: Some(pb::parse_options::LayoutSource::Copybook(copybook.into())),
        ..Default::default()
    })
    .expect("a scaled filler is an ordinary copybook");
}

#[test]
fn a_scale_past_the_digits_a_field_holds_is_invalid_argument() {
    // Each rendered cell is padded to `scale` digits, so an unbounded
    // scale is an allocation per cell of whatever the caller asked for.
    for (kind, size, most) in [
        (pb::FieldType::PackedDecimal, 5, 9),
        (pb::FieldType::ZonedDecimal, 5, 5),
        (pb::FieldType::Integer, 4, 39),
    ] {
        let mut layout = sample_layout();
        layout.records[0].fields[1].r#type = kind as i32;
        layout.records[0].fields[1].size = size;
        layout.records[0].fields[1].scale = most;
        resolve(&options(layout.clone())).expect("a scale the field can hold");
        layout.records[0].fields[1].scale = most + 1;
        let err = resolve(&options(layout)).unwrap_err();
        assert!(
            matches!(&err, ParseError::Invalid(m) if m.contains("BALANCE")),
            "{kind:?}: got {err:?}"
        );
    }

    // The JSON form, and the prefix fields, are held to the same bound.
    let json = br#"{"records":[{"fields":[
            {"name":"N","size":1,"type":"packed_decimal","scale":4000000000}]}]}"#;
    let err = resolve(&pb::ParseOptions {
        layout_source: Some(pb::parse_options::LayoutSource::LayoutJson(json.to_vec())),
        ..Default::default()
    })
    .unwrap_err();
    assert!(matches!(err, ParseError::Invalid(_)), "got {err:?}");
    let mut layout = sample_layout();
    layout.record_type_field = Some(pb::EbcdicField {
        name: "KIND".into(),
        size: 1,
        r#type: pb::FieldType::PackedDecimal as i32,
        scale: 200_000_000,
        ..Default::default()
    });
    layout.records[0].selector = Some("1".into());
    let err = resolve(&options(layout)).unwrap_err();
    assert!(matches!(err, ParseError::Invalid(_)), "got {err:?}");
}

#[test]
fn a_layout_with_too_many_fields_is_unimplemented() {
    let mut layout = sample_layout();
    layout.records[0].fields = (0..=super::MAX_LAYOUT_FIELDS)
        .map(|index| pb::EbcdicField {
            name: format!("F{index}"),
            size: 1,
            ..Default::default()
        })
        .collect();
    let err = resolve(&options(layout)).unwrap_err();
    assert!(
        matches!(&err, ParseError::Unsupported(m) if m.contains("fields")),
        "got {err:?}"
    );
}

#[test]
fn a_field_wider_than_its_decoder_is_unimplemented() {
    let mut layout = sample_layout();
    layout.records[0].fields[1].size = 64;
    let err = resolve(&options(layout)).unwrap_err();
    assert!(matches!(err, ParseError::Unsupported(_)), "got {err:?}");
}

#[test]
fn the_docling_json_shape_loads_and_matches_the_protobuf_one() {
    let json = br#"{
            "records": [{
                "name": "CUSTOMER",
                "fields": [
                    {"name": "NAME", "size": 8, "type": "string"},
                    {"name": "BALANCE", "size": 5, "type": "packed_decimal", "scale": 2},
                    {"name": "", "size": 3, "type": "skip"}
                ]
            }]
        }"#;
    let from_json = resolve(&pb::ParseOptions {
        layout_source: Some(pb::parse_options::LayoutSource::LayoutJson(json.to_vec())),
        ..Default::default()
    })
    .expect("Docling JSON loads");
    let from_proto = resolve(&options(sample_layout())).unwrap();
    assert_eq!(from_json.records, from_proto.records);
    assert_eq!(from_json.source, pb::LayoutSource::Json);
    assert_eq!(from_proto.source, pb::LayoutSource::Proto);
}

#[test]
fn a_json_field_without_a_type_defaults_to_character_data() {
    let json = br#"{"records": [{"fields": [{"name": "F", "size": 4}]}]}"#;
    let layout = resolve(&pb::ParseOptions {
        layout_source: Some(pb::parse_options::LayoutSource::LayoutJson(json.to_vec())),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(layout.records[0].name, "record");
    assert_eq!(layout.records[0].fields[0].kind, FieldKind::Text);
}

#[test]
fn a_misspelled_json_key_is_invalid_argument_and_is_named() {
    // Each of these used to load: the key was ignored and its default
    // applied, so `scael` meant scale 0 and `typ` meant character data.
    for (json, key) in [
            (
                &br#"{"records": [{"fields": [{"name": "F", "size": 5, "type": "packed_decimal", "scael": 2}]}]}"#[..],
                "scael",
            ),
            (
                br#"{"records": [{"fields": [{"name": "F", "size": 5, "typ": "packed_decimal"}]}]}"#,
                "typ",
            ),
            (
                br#"{"records": [{"fields": [{"name": "F", "size": 4}], "selectr": "C"}]}"#,
                "selectr",
            ),
            (
                br#"{"records": [{"fields": [{"name": "F", "size": 4}]}], "header_sise": 80}"#,
                "header_sise",
            ),
        ] {
            let err = resolve(&pb::ParseOptions {
                layout_source: Some(pb::parse_options::LayoutSource::LayoutJson(json.to_vec())),
                ..Default::default()
            })
            .unwrap_err();
            assert!(
                matches!(&err, ParseError::Invalid(m) if m.contains(key)),
                "the unknown key {key:?} should be named, got {err:?}"
            );
        }
}

#[test]
fn malformed_json_is_invalid_argument_not_a_panic() {
    let err = resolve(&pb::ParseOptions {
        layout_source: Some(pb::parse_options::LayoutSource::LayoutJson(b"{".to_vec())),
        ..Default::default()
    })
    .unwrap_err();
    assert!(matches!(err, ParseError::Invalid(_)), "got {err:?}");
}

/// A layout of one field.
fn one_field(field: pb::EbcdicField) -> pb::ParseOptions {
    pb::ParseOptions {
        layout_source: Some(pb::parse_options::LayoutSource::Layout(pb::EbcdicLayout {
            records: vec![pb::EbcdicRecordLayout {
                fields: vec![field],
                ..Default::default()
            }],
            ..Default::default()
        })),
        ..Default::default()
    }
}

#[test]
fn a_sign_position_is_read_from_both_flat_forms_and_echoed() {
    for (sign, json) in [
        (pb::SignPosition::TrailingOverpunch, "trailing_overpunch"),
        (pb::SignPosition::LeadingOverpunch, "leading_overpunch"),
        (pb::SignPosition::LeadingSeparate, "leading_separate"),
        (pb::SignPosition::TrailingSeparate, "trailing_separate"),
    ] {
        let from_proto = resolve(&one_field(pb::EbcdicField {
            name: "A".into(),
            size: 6,
            r#type: pb::FieldType::ZonedDecimal as i32,
            sign: sign as i32,
            ..Default::default()
        }))
        .expect("the protobuf form resolves");
        let json = format!(
            r#"{{"records":[{{"fields":[
                {{"name":"A","size":6,"type":"zoned_decimal","sign":"{json}"}}]}}]}}"#
        );
        let from_json = resolve(&pb::ParseOptions {
            layout_source: Some(pb::parse_options::LayoutSource::LayoutJson(
                json.into_bytes(),
            )),
            ..Default::default()
        })
        .expect("the JSON form resolves");
        assert_eq!(from_proto.records, from_json.records);
        let info = from_proto.to_layout_info("cp037");
        assert_eq!(info.records[0].fields[0].sign(), sign);
    }
}

#[test]
fn a_sign_position_that_cannot_be_is_refused_by_name() {
    let field = |kind: pb::FieldType, size, scale, sign| pb::EbcdicField {
        name: "AMOUNT".into(),
        size,
        r#type: kind as i32,
        scale,
        sign,
        ..Default::default()
    };
    let separate = pb::SignPosition::LeadingSeparate as i32;
    for kind in [
        pb::FieldType::String,
        pb::FieldType::PackedDecimal,
        pb::FieldType::Integer,
        pb::FieldType::Skip,
    ] {
        let err = resolve(&one_field(field(kind, 4, 0, separate))).unwrap_err();
        assert!(
            matches!(&err, ParseError::Invalid(m) if m.contains("AMOUNT") && m.contains("zoned")),
            "{kind:?}: {err:?}"
        );
    }
    let zoned = pb::FieldType::ZonedDecimal;
    // One byte is the sign, so the other three are all the digits there are.
    assert!(resolve(&one_field(field(zoned, 4, 3, separate))).is_ok());
    for (size, scale, needle) in [(4, 4, "at most 3 digits"), (1, 0, "no digit")] {
        let err = resolve(&one_field(field(zoned, size, scale, separate))).unwrap_err();
        assert!(
            matches!(&err, ParseError::Invalid(m) if m.contains("AMOUNT") && m.contains(needle)),
            "{size} {scale}: {err:?}"
        );
    }
    // The widest number, and one digit more.
    assert!(resolve(&one_field(field(zoned, 38, 0, separate))).is_ok());
    for (size, sign) in [(39, separate), (38, 0), (4, 99)] {
        let err = resolve(&one_field(field(zoned, size, 0, sign))).unwrap_err();
        assert!(
            matches!(&err, ParseError::Unsupported(m) if m.contains("AMOUNT")),
            "{size} {sign}: {err:?}"
        );
    }
}

#[test]
fn descriptor_words_count_in_the_prefix_of_every_layout_form() {
    let json = br#"{"records": [{"name": "R", "fields": [{"name": "A", "size": 2}]}]}"#;
    let sources = [
        pb::parse_options::LayoutSource::LayoutJson(json.to_vec()),
        pb::parse_options::LayoutSource::Copybook("01 R.\n05 A PIC X(2).\n".into()),
    ];
    for source in sources {
        for (framing, prefix) in [
            (pb::RecordFraming::Unspecified, 0),
            (pb::RecordFraming::Rdw, 4),
            (pb::RecordFraming::BdwRdw, 4),
        ] {
            let info = resolve(&pb::ParseOptions {
                layout_source: Some(source.clone()),
                record_framing: framing as i32,
                ..Default::default()
            })
            .unwrap()
            .to_layout_info("cp037");
            assert_eq!(info.prefix_size, prefix);
            assert_eq!(info.record_framing, framing as i32);
        }
    }
}

#[test]
fn a_length_field_and_a_descriptor_word_are_one_too_many() {
    let mut options = one_field(pb::EbcdicField {
        name: "A".into(),
        size: 2,
        r#type: pb::FieldType::String as i32,
        ..Default::default()
    });
    options.record_framing = pb::RecordFraming::Rdw as i32;
    assert!(resolve(&options).is_ok());
    let Some(pb::parse_options::LayoutSource::Layout(layout)) = options.layout_source.as_mut()
    else {
        panic!("the layout is a message");
    };
    layout.record_length_field = Some(pb::EbcdicField {
        name: "LEN".into(),
        size: 2,
        r#type: pb::FieldType::UnsignedInteger as i32,
        ..Default::default()
    });
    let err = resolve(&options).unwrap_err();
    assert!(
        matches!(&err, ParseError::Invalid(m) if m.contains("record_length_field")),
        "got {err:?}"
    );
}

#[test]
fn an_unknown_framing_is_not_implemented() {
    let mut options = one_field(pb::EbcdicField {
        name: "A".into(),
        size: 2,
        r#type: pb::FieldType::String as i32,
        ..Default::default()
    });
    options.record_framing = 9;
    assert!(matches!(resolve(&options), Err(ParseError::Unsupported(_))));
}
