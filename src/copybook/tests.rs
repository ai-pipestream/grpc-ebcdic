use super::compile;
use crate::error::ParseError;
use crate::layout::{ConditionName, ConditionValue, FieldKind, GroupCondition, Sign};

/// The worked example from the README, in fixed-format columns.
const CUSTOMER: &str = "\
      * Customer master record.
       01  CUSTOMER-RECORD.
           05  CUST-ID              PIC 9(6).
           05  CUST-NAME            PIC X(20).
           05  CUST-BALANCE         PIC S9(7)V99 COMP-3.
           05  CUST-ORDER-COUNT     PIC S9(4) COMP.
           05  FILLER               PIC X(4).
";

#[test]
fn the_worked_example_compiles_to_the_expected_bytes() {
    let layout = compile(CUSTOMER).expect("the example compiles");
    assert_eq!(layout.records.len(), 1);
    let record = &layout.records[0];
    assert_eq!(record.name, "CUSTOMER-RECORD");
    let shape: Vec<_> = record
        .fields
        .iter()
        .map(|f| (f.name.as_str(), f.size, f.kind, f.scale))
        .collect();
    assert_eq!(
        shape,
        vec![
            ("CUST-ID", 6, FieldKind::ZonedDecimal, 0),
            ("CUST-NAME", 20, FieldKind::Text, 0),
            ("CUST-BALANCE", 5, FieldKind::PackedDecimal, 2),
            ("CUST-ORDER-COUNT", 2, FieldKind::Integer, 0),
            ("", 4, FieldKind::Skip, 0),
        ]
    );
    assert_eq!(record.fields.iter().map(|f| f.size).sum::<u32>(), 37);
}

#[test]
fn free_format_source_compiles_the_same_way() {
    let free = "01 CUSTOMER-RECORD.\n\
                    05 CUST-ID PIC 9(6).\n\
                    05 CUST-NAME PIC X(20).\n\
                    05 CUST-BALANCE PIC S9(7)V99 COMP-3.\n\
                    05 CUST-ORDER-COUNT PIC S9(4) COMP.\n\
                    05 FILLER PIC X(4).\n";
    assert_eq!(
        compile(free).unwrap().records[0]
            .fields
            .iter()
            .map(|f| (f.name.clone(), f.size))
            .collect::<Vec<_>>(),
        compile(CUSTOMER).unwrap().records[0]
            .fields
            .iter()
            .map(|f| (f.name.clone(), f.size))
            .collect::<Vec<_>>()
    );
}

#[test]
fn group_items_are_flattened_and_contribute_no_bytes_of_their_own() {
    let source = "01 REC.\n\
                      05 ADDRESS.\n\
                      10 STREET PIC X(20).\n\
                      10 CITY PIC X(10).\n\
                      05 ZIP PIC 9(5).\n";
    let record = &compile(source).unwrap().records[0];
    assert_eq!(
        record
            .fields
            .iter()
            .map(|f| (f.name.as_str(), f.size))
            .collect::<Vec<_>>(),
        vec![("STREET", 20), ("CITY", 10), ("ZIP", 5)]
    );
}

#[test]
fn a_usage_on_a_group_item_applies_to_the_items_under_it() {
    let source = "01 REC.\n\
                      05 AMOUNTS COMP-3.\n\
                      10 A PIC S9(5).\n\
                      10 B PIC S9(7)V99 COMP-3.\n\
                      05 COUNTS USAGE IS BINARY.\n\
                      10 INNER.\n\
                      15 N PIC S9(4).\n\
                      05 Z PIC 9(2).\n";
    let record = &compile(source).unwrap().records[0];
    assert_eq!(
        record
            .fields
            .iter()
            .map(|f| (f.name.as_str(), f.size, f.kind))
            .collect::<Vec<_>>(),
        vec![
            // Three packed bytes, not five zoned ones.
            ("A", 3, FieldKind::PackedDecimal),
            ("B", 5, FieldKind::PackedDecimal),
            // Inherited through a nested group that names no usage.
            ("N", 2, FieldKind::Integer),
            // The group has closed, so the default is back.
            ("Z", 2, FieldKind::ZonedDecimal),
        ]
    );
}

#[test]
fn a_usage_that_contradicts_its_group_is_invalid_argument() {
    for source in [
        "01 REC.\n05 G COMP-3.\n10 A PIC S9(5) COMP.\n",
        "01 REC.\n05 G COMP.\n10 H COMP-3.\n15 A PIC S9(5).\n",
        "01 REC.\n05 G COMP-3.\n10 A PIC S9(5) USAGE DISPLAY.\n",
        // A character item cannot be computational, by inheritance either.
        "01 REC.\n05 G COMP-3.\n10 A PIC X(4).\n",
    ] {
        let err = compile(source).unwrap_err();
        assert!(
            matches!(&err, ParseError::Invalid(_)),
            "{source:?} should be INVALID_ARGUMENT, got {err:?}"
        );
    }
    let err = compile("01 REC.\n05 G COMP-3.\n10 A PIC S9(5) COMP.\n").unwrap_err();
    let ParseError::Invalid(message) = &err else {
        panic!("got {err:?}")
    };
    assert!(message.contains("\"A\""), "the item is named: {message}");
    assert!(message.contains("\"G\""), "the group is named: {message}");
}

#[test]
fn occurs_expansion_is_bounded_before_it_allocates() {
    use std::fmt::Write as _;

    // Two thousand lines of OCCURS 4096 is a 60 KB copybook describing
    // over eight million one-byte fields. It used to be accepted.
    let mut source = String::from("01 REC.\n");
    for index in 0..2000 {
        writeln!(source, "05 A{index} PIC X OCCURS 4096.").unwrap();
    }
    let started = std::time::Instant::now();
    let err = compile(&source).unwrap_err();
    assert!(
        matches!(&err, ParseError::Unsupported(m) if m.contains("fields")),
        "got {err:?}"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "refused only after {:?}",
        started.elapsed()
    );

    // Wide occurrences hit the record byte limit the same way.
    let source = "01 REC.\n05 A PIC X(4096) OCCURS 4096.\n05 B PIC X(4096) OCCURS 4096.\n";
    let err = compile(source).unwrap_err();
    assert!(
        matches!(&err, ParseError::Unsupported(m) if m.contains("bytes")),
        "got {err:?}"
    );

    // Level-88 conditions are copied onto every occurrence, so their
    // copies are bounded as well.
    let mut source = String::from("01 REC.\n05 A PIC X OCCURS 4096.\n");
    for index in 0..100 {
        writeln!(source, "88 C{index} VALUE 'X'.").unwrap();
    }
    let err = compile(&source).unwrap_err();
    assert!(
        matches!(&err, ParseError::Unsupported(m) if m.contains("level-88")),
        "got {err:?}"
    );
}

#[test]
fn condition_literal_bytes_are_bounded_across_occurrences() {
    // One level-88 literal of two kibibytes under OCCURS 4096: a copybook
    // of about two kibibytes whose conditions expand to eight mebibytes,
    // written into the layout event twice over. The value cap counts
    // values, and a long literal is one value, so this used to compile and
    // a four-mebibyte copybook reached tens of gigabytes.
    let source = format!(
        "01 REC.\n05 A PIC X OCCURS 4096.\n88 C VALUE '{}'.\n",
        "A".repeat(2048)
    );
    let err = compile(&source).unwrap_err();
    assert!(
        matches!(&err, ParseError::Unsupported(m) if m.contains("level-88") && m.contains("bytes")),
        "got {err:?}"
    );

    // A quarter kibibyte per occurrence is an ordinary table and still
    // compiles, into a layout event of a few mebibytes.
    let source = format!(
        "01 REC.\n05 A PIC X OCCURS 4096.\n88 C VALUE '{}'.\n",
        "A".repeat(256)
    );
    let layout = crate::layout::resolve(&crate::proto::v1::ParseOptions {
        layout_source: Some(crate::proto::v1::parse_options::LayoutSource::Copybook(
            source,
        )),
        ..Default::default()
    })
    .expect("a kibibyte of conditions per occurrence is ordinary");
    let encoded = prost::Message::encoded_len(&layout.to_layout_info("cp037"));
    assert!(
        encoded <= 16 * 1024 * 1024,
        "the layout event is {encoded} bytes"
    );
}

#[test]
fn occurs_expands_to_indexed_names() {
    let record = &compile("01 REC.\n05 MONTH-TOTAL PIC S9(5) COMP-3 OCCURS 3 TIMES.\n")
        .unwrap()
        .records[0];
    assert_eq!(
        record
            .fields
            .iter()
            .map(|f| f.name.as_str())
            .collect::<Vec<_>>(),
        vec!["MONTH-TOTAL(1)", "MONTH-TOTAL(2)", "MONTH-TOTAL(3)"]
    );
    assert!(record.fields.iter().all(|f| f.size == 3));
}

#[test]
fn an_occurrence_keeps_its_index_and_the_name_it_repeats() {
    // The subscript in the column name is a rendering; the index is a
    // number and the group is a name, and both survive the flattening.
    let record = &compile("01 REC.\n05 TOTALS.\n10 MONTH PIC S9(3) COMP-3 OCCURS 2.\n")
        .unwrap()
        .records[0];
    assert_eq!(
        record
            .fields
            .iter()
            .map(|f| (
                f.declaration.path.as_str(),
                f.declaration.occurs_group.as_deref(),
                f.declaration.occurs_index,
            ))
            .collect::<Vec<_>>(),
        vec![
            ("REC.TOTALS.MONTH(1)", Some("MONTH"), Some(1)),
            ("REC.TOTALS.MONTH(2)", Some("MONTH"), Some(2)),
        ]
    );
}

#[test]
fn a_field_that_does_not_repeat_says_so_by_omission() {
    let record = &compile("01 REC.\n05 CODE PIC X(2).\n").unwrap().records[0];
    assert_eq!(record.fields[0].declaration.occurs_index, None);
    assert_eq!(record.fields[0].declaration.occurs_group, None);
    assert_eq!(record.fields[0].declaration.level, Some(5));
}

#[test]
fn every_field_carries_its_level_and_its_qualification_path() {
    let source = "01 CUSTOMER-RECORD.\n\
                      05 ADDRESS.\n\
                      10 STREET PIC X(20).\n\
                      10 CITY PIC X(10).\n\
                      05 ZIP PIC 9(5).\n\
                      05 FILLER PIC X(3).\n";
    let record = &compile(source).unwrap().records[0];
    assert_eq!(
        record
            .fields
            .iter()
            .map(|f| (f.declaration.level, f.declaration.path.as_str()))
            .collect::<Vec<_>>(),
        vec![
            (Some(10), "CUSTOMER-RECORD.ADDRESS.STREET"),
            (Some(10), "CUSTOMER-RECORD.ADDRESS.CITY"),
            (Some(5), "CUSTOMER-RECORD.ZIP"),
            // A filler cannot be referred to, so it is given no path to
            // refer to it by; its width is declared all the same.
            (Some(5), ""),
        ]
    );
}

#[test]
fn a_group_closes_when_a_level_at_or_above_it_arrives() {
    let source = "01 REC.\n\
                      05 A.\n\
                      10 B.\n\
                      15 C PIC X.\n\
                      10 D PIC X.\n\
                      05 E PIC X.\n";
    let record = &compile(source).unwrap().records[0];
    assert_eq!(
        record
            .fields
            .iter()
            .map(|f| f.declaration.path.as_str())
            .collect::<Vec<_>>(),
        vec!["REC.A.B.C", "REC.A.D", "REC.E"]
    );
}

#[test]
fn binary_widths_follow_the_digit_count() {
    let record = &compile(
        "01 REC.\n\
             05 A PIC S9(4) COMP.\n\
             05 B PIC 9(9) COMP.\n\
             05 C PIC S9(18) BINARY.\n",
    )
    .unwrap()
    .records[0];
    assert_eq!(
        record
            .fields
            .iter()
            .map(|f| (f.size, f.kind))
            .collect::<Vec<_>>(),
        vec![
            (2, FieldKind::Integer),
            (4, FieldKind::UnsignedInteger),
            (8, FieldKind::Integer),
        ]
    );
}

#[test]
fn packed_width_is_half_the_digits_plus_the_sign_nibble() {
    for (digits, bytes) in [
        (1u32, 1u32),
        (2, 2),
        (3, 2),
        (4, 3),
        (7, 4),
        (9, 5),
        (18, 10),
    ] {
        let source = format!("01 REC.\n05 N PIC S9({digits}) COMP-3.\n");
        assert_eq!(
            compile(&source).unwrap().records[0].fields[0].size,
            bytes,
            "{digits}"
        );
    }
}

#[test]
fn level_88_condition_names_declare_no_storage() {
    let record = &compile(
        "01 REC.\n\
             05 STATUS-CODE PIC X.\n\
             88 STATUS-OPEN VALUE 'O'.\n\
             88 STATUS-CLOSED VALUE 'C'.\n\
             05 REST PIC X(4).\n",
    )
    .unwrap()
    .records[0];
    assert_eq!(
        record
            .fields
            .iter()
            .map(|f| f.name.as_str())
            .collect::<Vec<_>>(),
        ["STATUS-CODE", "REST"]
    );
}

#[test]
fn a_condition_name_under_a_group_item_is_kept_with_the_group_path() {
    let source = "01 REC.\n\
                      05 FLAGS.\n\
                      88 NO-FLAGS VALUE SPACES.\n\
                      10 A PIC X.\n\
                      10 B PIC X.\n\
                      88 B-YES VALUE 'Y'.\n";
    let record = &compile(source).unwrap().records[0];
    assert_eq!(
        record.group_conditions,
        vec![GroupCondition {
            path: "REC.FLAGS".to_string(),
            condition: ConditionName {
                name: "NO-FLAGS".to_string(),
                values: vec![ConditionValue::literal("SPACES".to_string())],
            },
        }]
    );
    // The condition under an elementary item still sits on its field.
    assert_eq!(record.fields[1].declaration.conditions[0].name, "B-YES");
    assert_eq!(
        record.fields[0].declaration.conditions,
        Vec::<ConditionName>::new()
    );
}

#[test]
fn condition_names_qualify_the_field_they_follow() {
    let record = &compile(
        "01 REC.\n\
             05 STATUS-CODE PIC X.\n\
             88 STATUS-OPEN VALUE 'O'.\n\
             88 STATUS-CLOSED VALUES ARE 'C' 'X'.\n\
             05 GRADE PIC 9.\n\
             88 PASSING VALUE 1 THRU 3.\n\
             05 REST PIC X(4).\n",
    )
    .unwrap()
    .records[0];
    let conditions: Vec<_> = record
        .fields
        .iter()
        .map(|f| {
            f.declaration
                .conditions
                .iter()
                .map(|c| (c.name.as_str(), c.values.clone()))
                .collect::<Vec<_>>()
        })
        .collect();
    let literal = |low: &str| ConditionValue::literal(low.to_string());
    let range = |low: &str, high: &str| ConditionValue {
        low: low.to_string(),
        high: Some(high.to_string()),
    };
    assert_eq!(
        conditions,
        vec![
            vec![
                ("STATUS-OPEN", vec![literal("O")]),
                ("STATUS-CLOSED", vec![literal("C"), literal("X")]),
            ],
            // The bounds stay apart and stay the copybook's own literals:
            // the field is `PIC 9` but `1` and `3` are not turned into
            // numbers, because the condition on the `PIC X` field above
            // has no numbers to be turned into.
            vec![("PASSING", vec![range("1", "3")])],
            vec![],
        ]
    );
}

#[test]
fn a_condition_still_goes_out_flat_beside_its_typed_bounds() {
    let record = &compile(
        "01 REC.\n\
             05 GRADE PIC 9.\n\
             88 PASSING VALUE 1 THRU 3.\n\
             88 EXACT VALUES ARE 5 7.\n",
    )
    .unwrap()
    .records[0];
    let conditions: Vec<_> = record.fields[0]
        .declaration
        .conditions
        .iter()
        .map(ConditionName::to_proto)
        .collect();
    // `ConditionName.values` is the duplicate kept for one release. Delete
    // it from the wire and this fails, which is the point.
    assert_eq!(conditions[0].values, vec!["1 THRU 3".to_string()]);
    assert_eq!(conditions[1].values, vec!["5".to_string(), "7".to_string()]);
    assert_eq!(conditions[0].ranges.len(), 1);
    assert_eq!(conditions[0].ranges[0].low, "1");
    assert_eq!(conditions[0].ranges[0].high.as_deref(), Some("3"));
    assert_eq!(conditions[1].ranges.len(), 2);
    assert_eq!(conditions[1].ranges[1].high, None);
}

#[test]
fn a_condition_name_needs_a_field_and_a_value_clause() {
    for source in [
        "88 ORPHAN VALUE 'O'.\n",
        "01 REC.\n05 A PIC X.\n88 NOVALUE.\n",
        "01 REC.\n05 A PIC X.\n88 OPEN VALUE 'A' THRU.\n",
    ] {
        let err = compile(source).unwrap_err();
        assert!(
            matches!(err, ParseError::Invalid(_)),
            "{source:?} should be INVALID_ARGUMENT, got {err:?}"
        );
    }
}

#[test]
fn a_value_literal_containing_a_period_does_not_end_the_statement() {
    let record = &compile("01 REC.\n05 F PIC X(4) VALUE 'A.B '.\n05 G PIC X(2).\n")
        .unwrap()
        .records[0];
    assert_eq!(record.fields.len(), 2);
}

#[test]
fn clauses_written_after_value_still_apply() {
    // VALUE may come before USAGE or OCCURS; the literal is one token (or
    // ALL plus one token), and what follows it is still the item's own.
    let record = &compile(
        "01 REC.\n\
             05 AMT PIC S9(7)V99 VALUE ZERO COMP-3.\n\
             05 CNT PIC S9(4) VALUE IS -12 COMP.\n\
             05 TAG PIC X(2) VALUE ALL '*' OCCURS 3 TIMES.\n\
             05 HEX PIC X(2) VALUE X'F1F2'.\n\
             05 RATE PIC 9V99 VALUE 1.25.\n\
             05 PAD PIC X(4) VALUE SPACES.\n",
    )
    .unwrap()
    .records[0];
    let shape: Vec<_> = record
        .fields
        .iter()
        .map(|f| (f.name.as_str(), f.size, f.kind))
        .collect();
    assert_eq!(
        shape,
        vec![
            ("AMT", 5, FieldKind::PackedDecimal),
            ("CNT", 2, FieldKind::Integer),
            ("TAG(1)", 2, FieldKind::Text),
            ("TAG(2)", 2, FieldKind::Text),
            ("TAG(3)", 2, FieldKind::Text),
            ("HEX", 2, FieldKind::Text),
            ("RATE", 3, FieldKind::ZonedDecimal),
            ("PAD", 4, FieldKind::Text),
        ]
    );
}

#[test]
fn a_refused_clause_after_value_is_still_refused() {
    for (source, needle) in [
        ("01 REC.\n05 A PIC S9(4) VALUE 0 COMP-5.\n", "COMP-5"),
        (
            "01 REC.\n05 A PIC S9(4) COMP VALUE ZERO SYNC.\n",
            "SYNCHRONIZED",
        ),
        (
            "01 REC.\n05 N PIC 9(3).\n05 T PIC X(2) VALUE SPACES OCCURS 3 DEPENDING ON N.\n",
            "DEPENDING",
        ),
    ] {
        let err = compile(source).unwrap_err();
        assert!(
            matches!(&err, ParseError::Unsupported(m) if m.contains(needle)),
            "{source:?} should be UNIMPLEMENTED mentioning {needle}, got {err:?}"
        );
    }
}

#[test]
fn a_value_clause_without_a_literal_is_invalid_argument() {
    for source in [
        "01 REC.\n05 A PIC X(2) VALUE.\n",
        "01 REC.\n05 A PIC X(2) VALUE IS.\n",
        "01 REC.\n05 A PIC S9(4) VALUE COMP-3.\n",
        "01 REC.\n05 A PIC X(2) VALUE ALL.\n",
    ] {
        let err = compile(source).unwrap_err();
        assert!(
            matches!(&err, ParseError::Invalid(m) if m.contains("VALUE")),
            "{source:?} should be INVALID_ARGUMENT naming VALUE, got {err:?}"
        );
    }
}

#[test]
fn unsupported_clauses_are_unimplemented_and_name_themselves() {
    for (source, needle) in [
        (
            "01 REC.\n05 A PIC X(4).\n05 B REDEFINES A PIC 9(4).\n",
            "REDEFINES",
        ),
        ("01 REC.\n05 A COMP-1.\n", "COMP-1"),
        ("01 REC.\n05 A PIC S9(4) COMP-5.\n", "COMP-5"),
        ("01 REC.\n05 A PIC S9(4) COMP SYNC.\n", "SYNCHRONIZED"),
        (
            "01 REC.\n05 N PIC 9(3).\n05 T PIC X(2) OCCURS 3 DEPENDING ON N.\n",
            "DEPENDING",
        ),
        ("01 REC.\n05 A PIC ZZ9.99.\n", "edited picture"),
        ("01 REC.\n05 A PIC XXBXX.\n", "editing symbol"),
        ("01 REC.\n05 A PIC 9(3)PPP.\n", "symbol 'P'"),
        ("66 A RENAMES B.\n", "RENAMES"),
    ] {
        let err = compile(source).unwrap_err();
        assert!(
            matches!(&err, ParseError::Unsupported(m) if m.contains(needle)),
            "{source:?} should be UNIMPLEMENTED mentioning {needle}, got {err:?}"
        );
    }
}

#[test]
fn malformed_source_is_invalid_argument() {
    for source in [
        "",
        "this is not a copybook",
        "01 REC.\n05 A PIC.\n",
        "01 REC.\n05 A PIC X(.\n",
        "01 REC.\n05 A PIC X(4)\n",
        "01 REC.\n05 A PIC S9(4)V9V9.\n",
        "05 A PIC X(4).\n",
        "01 REC.\n05 A PIC XV9.\n",
        "01 REC.\n05 A.\n",
    ] {
        let err = compile(source).unwrap_err();
        assert!(
            matches!(err, ParseError::Invalid(_)),
            "{source:?} should be INVALID_ARGUMENT, got {err:?}"
        );
    }
}

#[test]
fn two_record_descriptions_need_the_layout_message_instead() {
    let err = compile("01 A.\n05 F PIC X(2).\n01 B.\n05 G PIC X(2).\n").unwrap_err();
    assert!(
        matches!(&err, ParseError::Unsupported(m) if m.contains("record_type_field")),
        "got {err:?}"
    );
}

#[test]
fn a_multi_byte_character_at_column_72_is_cut_by_character_not_byte() {
    // A national literal that ends at the margin: columns 68-70 are
    // two-byte letters, so byte 72 falls inside the third of them while
    // the closing quote and period still sit in columns 71 and 72. Cutting
    // at byte 72 used to panic the handler.
    let condition = format!("{:<66}'ééé'.", "           88  ACCENT VALUE");
    assert_eq!(condition.chars().count(), 72);
    assert!(!condition.is_char_boundary(72));
    let source = format!(
        "{:<72}\n{:<72}\n{condition}IDENT\n",
        "       01  REC.", "           05  F  PIC X(3)."
    );
    let record = &compile(&source).unwrap().records[0];
    assert_eq!(record.fields.len(), 1);
    let conditions = &record.fields[0].declaration.conditions;
    assert_eq!(conditions.len(), 1);
    assert_eq!(conditions[0].values[0].low, "ééé");
}

#[test]
fn the_identification_area_past_column_72_is_not_code() {
    // Columns 73-80 carry a program name on real punched-card source.
    let padded = format!("{:<72}{}", "       01  REC.", "IGNOREME");
    let line = format!("{padded}\n{:<72}\n", "           05  F  PIC X(3).");
    let record = &compile(&line).unwrap().records[0];
    assert_eq!(record.name, "REC");
    assert_eq!(record.fields.len(), 1);
}

/// Name, size, type and sign position of every field.
fn signs(source: &str) -> Vec<(String, u32, FieldKind, Option<Sign>)> {
    compile(source).expect("compiles").records[0]
        .fields
        .iter()
        .map(|f| (f.name.clone(), f.size, f.kind, f.sign))
        .collect()
}

#[test]
fn a_sign_clause_says_where_the_sign_is_and_how_wide_the_field() {
    for (clause, size, sign) in [
        (
            "SIGN IS LEADING SEPARATE CHARACTER",
            6,
            Sign::LeadingSeparate,
        ),
        ("SIGN LEADING SEPARATE", 6, Sign::LeadingSeparate),
        ("LEADING SEPARATE", 6, Sign::LeadingSeparate),
        ("SIGN IS TRAILING SEPARATE", 6, Sign::TrailingSeparate),
        ("SIGN LEADING", 5, Sign::LeadingOverpunch),
        ("SIGN IS TRAILING", 5, Sign::TrailingOverpunch),
        ("TRAILING", 5, Sign::TrailingOverpunch),
    ] {
        // Before and after the picture, and with other clauses around it.
        for source in [
            format!("01 REC.\n05 A PIC S9(3)V99 {clause}.\n"),
            format!("01 REC.\n05 A {clause} PIC S9(3)V99.\n"),
            format!("01 REC.\n05 A VALUE ZERO {clause} USAGE DISPLAY PIC S9(3)V99.\n"),
        ] {
            assert_eq!(
                signs(&source),
                [("A".to_string(), size, FieldKind::ZonedDecimal, Some(sign))],
                "{source}"
            );
        }
    }
}

#[test]
fn a_sign_clause_on_a_group_is_for_the_signed_display_items_under_it() {
    let source = "01 REC SIGN LEADING SEPARATE.\n\
                  05 A PIC S9(4).\n\
                  05 NAME PIC X(4).\n\
                  05 COUNT-U PIC 9(4).\n\
                  05 PACKED PIC S9(5) COMP-3.\n\
                  05 INNER SIGN TRAILING.\n\
                  10 B PIC S9(4).\n\
                  10 C PIC S9(4) SIGN TRAILING SEPARATE.\n\
                  05 D PIC S9(2) OCCURS 2.\n\
                  05 FILLER PIC S9(4).\n";
    let zoned = FieldKind::ZonedDecimal;
    let expected = [
        ("A", 5, zoned, Some(Sign::LeadingSeparate)),
        ("NAME", 4, FieldKind::Text, None),
        ("COUNT-U", 4, zoned, None),
        ("PACKED", 3, FieldKind::PackedDecimal, None),
        ("B", 4, zoned, Some(Sign::TrailingOverpunch)),
        ("C", 5, zoned, Some(Sign::TrailingSeparate)),
        ("D(1)", 3, zoned, Some(Sign::LeadingSeparate)),
        ("D(2)", 3, zoned, Some(Sign::LeadingSeparate)),
        // Skipped, sign and all.
        ("", 5, FieldKind::Skip, None),
    ]
    .map(|(name, size, kind, sign)| (name.to_string(), size, kind, sign));
    assert_eq!(signs(source), expected);
}

#[test]
fn a_sign_clause_where_there_is_no_such_sign_is_invalid() {
    for (item, needle) in [
        ("PIC S9(4) COMP-3 SIGN LEADING", "not a signed DISPLAY"),
        (
            "PIC S9(4) COMP SIGN TRAILING SEPARATE",
            "not a signed DISPLAY",
        ),
        ("PIC 9(4) SIGN LEADING SEPARATE", "not a signed DISPLAY"),
        ("PIC X(4) SIGN LEADING", "not a signed DISPLAY"),
        ("PIC S9(4) SIGN", "neither LEADING nor TRAILING"),
        ("PIC S9(4) SIGN IS SEPARATE", "neither LEADING nor TRAILING"),
        ("PIC S9(4) SEPARATE", "unrecognized clause"),
    ] {
        let source = format!("01 REC.\n05 A {item}.\n");
        let err = compile(&source).unwrap_err();
        assert!(
            matches!(&err, ParseError::Invalid(m) if m.contains(needle)),
            "{source}: {err:?}"
        );
    }
}
