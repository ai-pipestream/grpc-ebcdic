// SPDX-License-Identifier: Apache-2.0

//! A compiler for the flat subset of COBOL data descriptions that a record
//! copybook is made of.
//!
//! ## Why this exists, given `docs/design.md` says it should not
//!
//! `design.md` §2 lists "compiling arbitrary COBOL source" as a v1 non-goal
//! and expects the caller to send the already-normalized layout. That stays
//! true: this is not a COBOL compiler, it has no `PROCEDURE DIVISION`, no
//! copy-replacing, no `REDEFINES`, and no `OCCURS DEPENDING ON`. What it does
//! is turn the flat `level / name / PIC / USAGE` subset — the only part of a
//! copybook that describes bytes — into exactly the same normalized layout the
//! protobuf and JSON forms produce. Everything outside that subset is refused
//! with `UNIMPLEMENTED` and names the clause that did it, which is the whole
//! point: a caller finds out that their copybook needs hand-normalizing before
//! they ship it, not after a table of garbage arrives.
//!
//! ## Supported subset
//!
//! - Level numbers 01–49 and 77, kept on the field they came from. Level 88
//!   condition names describe values rather than storage, so they become the
//!   condition list of the item they follow; level 66 `RENAMES` is refused.
//! - Group items, nested to any depth, flattened to their leaf fields, each
//!   field keeping the dotted path of the groups it sits under.
//! - `PIC X`/`A` character items, `PIC 9` numeric items with optional leading
//!   `S`, a single `V` implied point and a `SIGN` clause.
//! - `USAGE DISPLAY` (the default), `COMP-3`/`COMPUTATIONAL-3`/
//!   `PACKED-DECIMAL`, and `COMP`/`COMP-4`/`COMPUTATIONAL`/`BINARY`.
//! - `OCCURS n [TIMES]` on an elementary item, expanded to `NAME(1)` …
//!   `NAME(n)`, each expansion keeping its one-based index and the name of the
//!   item it repeats rather than only the subscript baked into a string.
//! - `FILLER`, and anonymous items, which become `FIELD_TYPE_SKIP`.
//! - Clauses that do not change the bytes (`VALUE`, `JUSTIFIED`, `BLANK WHEN
//!   ZERO`, `GLOBAL`, `EXTERNAL`) are accepted and ignored.
//! - Both fixed-format (sequence area in columns 1–6, indicator in column 7,
//!   code through column 72) and free-format source.
//!
//! Anything else is `UNIMPLEMENTED`. Source that is not a data description at
//! all is `INVALID_ARGUMENT`.

use crate::error::ParseError;
use crate::layout::{
    ConditionName, ConditionValue, Declaration, FieldKind, GroupCondition, MAX_LAYOUT_FIELDS,
    MAX_RECORD_BYTES, RawField, RawLayout, RawRecord, Sign,
};

/// Largest `OCCURS` count the compiler will expand.
///
/// Each occurrence becomes a real field with a real name, so this bounds the
/// work a one-line copybook can ask for.
const MAX_OCCURS: u32 = 4096;

/// Most level-88 condition values the expanded record may carry in total.
///
/// A condition under an `OCCURS` item is copied onto every occurrence, so
/// this bounds the copies rather than the source.
const MAX_CONDITION_VALUES: u64 = 262_144;

/// Most bytes of level-88 names and literals the expanded record may carry in
/// total.
///
/// The value cap bounds how many copies an `OCCURS` makes; this bounds what
/// each copy weighs, because one long literal is one value. The literals are
/// written into the layout event twice over (flat and as ranges) and again
/// into a folded Document, so a copybook the size of a gRPC frame would
/// otherwise expand to gigabytes.
const MAX_CONDITION_BYTES: u64 = 4 * 1024 * 1024;

/// Compile copybook source into the raw layout shape.
///
/// # Errors
///
/// [`ParseError::Invalid`] when the source is not a parseable data
/// description; [`ParseError::Unsupported`] when it uses a clause outside the
/// documented subset.
pub(crate) fn compile(source: &str) -> Result<RawLayout, ParseError> {
    let statements = statements(source)?;
    if statements.is_empty() {
        return Err(ParseError::invalid(
            "the copybook has no data descriptions; a copybook is a list of level-numbered items \
             such as `01 REC.  05 NAME PIC X(20).`",
        ));
    }

    let mut items: Vec<Item> = Vec::new();
    for statement in statements {
        match parse_item(&statement)? {
            Parsed::Item(item) => items.push(item),
            // A level-88 entry declares no storage of its own: it names values
            // of the item it follows, which is the item it is attached to
            // here. One under a group item stays on the group, and `flatten`
            // reports it beside the fields, since a group is not a column.
            Parsed::Condition(condition) => {
                let Some(item) = items.last_mut() else {
                    return Err(ParseError::invalid(format!(
                        "condition name {:?} comes before any data item to qualify",
                        condition.name
                    )));
                };
                item.conditions.push(condition);
            }
        }
    }
    if items.is_empty() {
        return Err(ParseError::invalid(
            "the copybook declares no storage: every item in it is a level-88 condition name",
        ));
    }

    let roots = items
        .iter()
        .filter(|item| item.level == 1 || item.level == 77)
        .count();
    if roots == 0 {
        return Err(ParseError::invalid(
            "the copybook has no 01-level record description",
        ));
    }
    if roots > 1 {
        return Err(ParseError::unsupported(
            "the copybook describes more than one 01-level record. Multi-schema files need a \
             record_type_field and per-schema selectors, which a copybook cannot express; send \
             ParseOptions.layout instead",
        ));
    }
    if items[0].level != 1 && items[0].level != 77 {
        return Err(ParseError::invalid(format!(
            "the copybook starts at level {:02} rather than 01",
            items[0].level
        )));
    }

    let record_name = items[0]
        .name
        .clone()
        .unwrap_or_else(|| "record".to_string());
    let mut fields = Vec::new();
    let mut group_conditions = Vec::new();
    flatten(&items, &mut fields, &mut group_conditions)?;
    if fields.is_empty() {
        return Err(ParseError::invalid(format!(
            "record {record_name:?} has no elementary fields"
        )));
    }

    Ok(RawLayout {
        records: vec![RawRecord {
            name: record_name,
            fields,
            selector: None,
            group_conditions,
        }],
        description: String::new(),
        header_size: 0,
        footer_size: 0,
        record_length_field: None,
        record_type_field: None,
    })
}

/// One data-description statement, already split into tokens.
type Statement = Vec<String>;

/// Split copybook source into period-terminated statements of tokens.
///
/// Handles the fixed-format card layout (sequence area, indicator column,
/// identification area) and quoted literals, because a `VALUE 'A.B'` clause
/// would otherwise end a statement in the middle of a string.
fn statements(source: &str) -> Result<Vec<Statement>, ParseError> {
    let mut out = Vec::new();
    let mut current: Statement = Vec::new();
    for raw_line in source.lines() {
        let Some(line) = strip_card_columns(raw_line) else {
            continue;
        };
        let mut chars = line.chars().peekable();
        let mut token = String::new();
        while let Some(ch) = chars.next() {
            match ch {
                '\'' | '"' => {
                    // A literal is one token, quotes included, so a period
                    // inside it cannot terminate the statement.
                    token.push(ch);
                    let mut closed = false;
                    for inner in chars.by_ref() {
                        token.push(inner);
                        if inner == ch {
                            closed = true;
                            break;
                        }
                    }
                    if !closed {
                        return Err(ParseError::invalid(format!(
                            "unterminated literal in copybook line {line:?}"
                        )));
                    }
                }
                // COBOL's own disambiguation rule: a period ends a sentence
                // only when a space or the end of the line follows it.
                // Anywhere else it is part of the token, which is what keeps
                // the decimal point of `PIC ZZ9.99` attached to its picture
                // instead of splitting it into a bogus `99` level number.
                '.' if chars.peek().is_none_or(|next| next.is_whitespace()) => {
                    if !token.is_empty() {
                        current.push(std::mem::take(&mut token));
                    }
                    if !current.is_empty() {
                        out.push(std::mem::take(&mut current));
                    }
                }
                c if c.is_whitespace() => {
                    if !token.is_empty() {
                        current.push(std::mem::take(&mut token));
                    }
                }
                c => token.push(c),
            }
        }
        if !token.is_empty() {
            current.push(token);
        }
    }
    if !current.is_empty() {
        return Err(ParseError::invalid(format!(
            "the copybook ends without a period after {:?}",
            current.join(" ")
        )));
    }
    Ok(out)
}

/// Strip the fixed-format card columns from one line, or drop it if it is a
/// comment.
///
/// Fixed format is detected rather than assumed: columns 1–6 must be digits or
/// blanks and column 7 must be one of the indicator characters. A free-format
/// line, which most modern copybooks are, falls through untouched.
fn strip_card_columns(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    if trimmed.starts_with('*') || trimmed.starts_with('/') {
        return None;
    }
    let bytes = line.as_bytes();
    let fixed_format = bytes.len() >= 7
        && bytes[..6].iter().all(|b| b.is_ascii_digit() || *b == b' ')
        && matches!(bytes[6], b' ' | b'-' | b'*' | b'/' | b'D' | b'd');
    if !fixed_format {
        return Some(line);
    }
    if matches!(bytes[6], b'*' | b'/') {
        return None;
    }
    // Columns 73-80 are the identification area and are not code. Columns
    // are characters, not bytes: a national literal or comment near the
    // margin must not put the cut inside a multi-byte character. The first
    // seven columns were checked to be ASCII above, so byte 6 is a boundary.
    let end = line
        .char_indices()
        .nth(72)
        .map_or(line.len(), |(index, _)| index);
    Some(&line[6..end])
}

/// One parsed data-description item, before the tree is flattened.
struct Item {
    /// Level number.
    level: u8,
    /// Item name, absent for anonymous items.
    name: Option<String>,
    /// Picture clause, absent for group items.
    picture: Option<String>,
    /// Usage the item itself declares, absent when it names none and so
    /// takes its group's, or `DISPLAY` when no group above it names one.
    usage: Option<Usage>,
    /// `SIGN` clause, absent when the item takes its group's or the default.
    sign: Option<Sign>,
    /// `OCCURS` count, absent when the item is not a table.
    occurs: Option<u32>,
    /// Level-88 condition names declared under this item, in source order.
    conditions: Vec<ConditionName>,
}

/// What one data-description statement turned out to be.
enum Parsed {
    /// An item that describes storage.
    Item(Item),
    /// A level-88 condition name, which qualifies the item before it.
    Condition(ConditionName),
}

/// The storage usages the compiler recognizes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Usage {
    /// `USAGE DISPLAY`, the default.
    Display,
    /// `COMP-3` / `PACKED-DECIMAL`.
    Packed,
    /// `COMP` / `COMP-4` / `BINARY`.
    Binary,
}

impl Usage {
    /// The clause as a copybook writes it, for error messages.
    fn clause(self) -> &'static str {
        match self {
            Self::Display => "DISPLAY",
            Self::Packed => "COMP-3",
            Self::Binary => "COMP",
        }
    }
}

/// Clause keywords that introduce a usage.
fn usage_of(token: &str) -> Option<Usage> {
    match token {
        "COMP" | "COMPUTATIONAL" | "COMP-4" | "COMPUTATIONAL-4" | "BINARY" => Some(Usage::Binary),
        "COMP-3" | "COMPUTATIONAL-3" | "PACKED-DECIMAL" => Some(Usage::Packed),
        "DISPLAY" => Some(Usage::Display),
        _ => None,
    }
}

/// Clauses the compiler refuses, with the reason it refuses them.
fn refused(token: &str) -> Option<&'static str> {
    match token {
        "REDEFINES" => Some(
            "REDEFINES gives one run of bytes two layouts; send the layout you \
                             actually want as ParseOptions.layout",
        ),
        "RENAMES" => Some("level-66 RENAMES regroups fields that are already described"),
        "COMP-1" | "COMPUTATIONAL-1" | "COMP-2" | "COMPUTATIONAL-2" => Some(
            "COMP-1 and COMP-2 are hexadecimal floating point, which this build does not \
                  decode",
        ),
        "COMP-5" | "COMPUTATIONAL-5" => Some(
            "COMP-5 is native-endian binary, so its bytes depend on the machine that wrote \
                  them; declare the field as COMP if it is big-endian",
        ),
        "SYNCHRONIZED" | "SYNC" => Some(
            "SYNCHRONIZED inserts compiler-chosen slack bytes, so the offsets in the \
                  copybook are no longer the offsets in the file",
        ),
        "DEPENDING" => Some(
            "OCCURS DEPENDING ON makes the record variable-length in a way the \
                             layout cannot describe",
        ),
        "POINTER" | "INDEX" | "PROCEDURE-POINTER" | "FUNCTION-POINTER" => {
            Some("pointer and index items hold machine addresses, not data")
        }
        _ => None,
    }
}

/// Clauses that describe something other than the bytes, and are ignored.
fn ignorable(token: &str) -> bool {
    matches!(
        token,
        "VALUE"
            | "VALUES"
            | "JUSTIFIED"
            | "JUST"
            | "RIGHT"
            | "LEFT"
            | "GLOBAL"
            | "EXTERNAL"
            | "BLANK"
            | "WHEN"
            | "ZERO"
            | "ZEROS"
            | "ZEROES"
            | "IS"
            | "ARE"
            | "TIMES"
            | "CHARACTERS"
    )
}

/// Parse one statement into an item, a condition name, or nothing.
///
/// One long match rather than a clause table: every arm either sets a field or
/// refuses, and splitting it would scatter the refusals away from the clauses
/// they refuse.
#[allow(clippy::too_many_lines)]
fn parse_item(statement: &Statement) -> Result<Parsed, ParseError> {
    let tokens: Vec<String> = statement.iter().map(|token| token.to_uppercase()).collect();
    let level: u8 = tokens[0].parse().map_err(|_| {
        ParseError::invalid(format!(
            "expected a level number at the start of {:?}, found {:?}",
            statement.join(" "),
            statement[0]
        ))
    })?;
    match level {
        88 => return condition_name(statement, &tokens).map(Parsed::Condition),
        66 => {
            return Err(ParseError::unsupported(
                "level-66 RENAMES regroups fields that are already described",
            ));
        }
        1..=49 | 77 => {}
        other => {
            return Err(ParseError::invalid(format!(
                "level {other} is not a data-description level number"
            )));
        }
    }

    let mut index = 1;
    let mut name = None;
    if let Some(token) = tokens.get(index)
        && !is_clause_keyword(token)
    {
        if token != "FILLER" {
            name = Some(statement[index].clone());
        }
        index += 1;
    }

    let mut picture = None;
    let mut usage = None;
    let mut sign = None;
    let mut occurs = None;
    while index < tokens.len() {
        let token = tokens[index].as_str();
        if let Some(reason) = refused(token) {
            return Err(ParseError::unsupported(format!(
                "copybook item {:?} uses {token}: {reason}",
                name.as_deref().unwrap_or("FILLER")
            )));
        }
        match token {
            "PIC" | "PICTURE" => {
                index += 1;
                if tokens.get(index).map(String::as_str) == Some("IS") {
                    index += 1;
                }
                let Some(clause) = tokens.get(index) else {
                    return Err(ParseError::invalid(format!(
                        "PICTURE clause of {:?} has no picture string",
                        name.as_deref().unwrap_or("FILLER")
                    )));
                };
                picture = Some(clause.clone());
                index += 1;
            }
            "USAGE" => {
                index += 1;
                if tokens.get(index).map(String::as_str) == Some("IS") {
                    index += 1;
                }
                let Some(clause) = tokens.get(index) else {
                    return Err(ParseError::invalid(format!(
                        "USAGE clause of {:?} names no usage",
                        name.as_deref().unwrap_or("FILLER")
                    )));
                };
                if let Some(reason) = refused(clause) {
                    return Err(ParseError::unsupported(format!(
                        "copybook item {:?} uses {clause}: {reason}",
                        name.as_deref().unwrap_or("FILLER")
                    )));
                }
                usage = Some(usage_of(clause).ok_or_else(|| {
                    ParseError::unsupported(format!(
                        "USAGE {clause} is not a usage this build \
                                                     decodes"
                    ))
                })?);
                index += 1;
            }
            "OCCURS" => {
                index += 1;
                let Some(count) = tokens.get(index).and_then(|t| t.parse::<u32>().ok()) else {
                    return Err(ParseError::invalid(format!(
                        "OCCURS clause of {:?} has no repeat count",
                        name.as_deref().unwrap_or("FILLER")
                    )));
                };
                if count == 0 || count > MAX_OCCURS {
                    return Err(ParseError::invalid(format!(
                        "OCCURS {count} is outside the supported range 1..={MAX_OCCURS}"
                    )));
                }
                occurs = Some(count);
                index += 1;
            }
            "SIGN" | "LEADING" | "TRAILING" => {
                (sign, index) = sign_clause(&tokens, index, name.as_deref())?;
            }
            other if usage_of(other).is_some() => {
                usage = usage_of(other);
                index += 1;
            }
            // `VALUE` takes exactly one literal, and COBOL lets the clauses
            // of an item come in any order, so `USAGE` and `OCCURS` may
            // follow it. Only the literal is stepped over: what comes after
            // still describes the bytes, and is applied or refused like any
            // other clause.
            "VALUE" | "VALUES" => {
                index = value_literal_end(&tokens, index + 1, name.as_deref())?;
            }
            other if ignorable(other) => index += 1,
            other => {
                return Err(ParseError::invalid(format!(
                    "unrecognized clause {other:?} in copybook item {:?}",
                    name.as_deref().unwrap_or("FILLER")
                )));
            }
        }
    }

    Ok(Parsed::Item(Item {
        level,
        name,
        picture,
        usage,
        sign,
        occurs,
        conditions: Vec::new(),
    }))
}

/// Read `[SIGN [IS]] LEADING|TRAILING [SEPARATE [CHARACTER]]` and return it
/// with the index of the token after it.
fn sign_clause(
    tokens: &[String],
    start: usize,
    name: Option<&str>,
) -> Result<(Option<Sign>, usize), ParseError> {
    let at = |index: usize| tokens.get(index).map(String::as_str);
    let mut index = start;
    if at(index) == Some("SIGN") {
        index += 1;
        if at(index) == Some("IS") {
            index += 1;
        }
    }
    let leading = match at(index) {
        Some("LEADING") => true,
        Some("TRAILING") => false,
        _ => {
            return Err(ParseError::invalid(format!(
                "SIGN clause of {:?} says neither LEADING nor TRAILING",
                name.unwrap_or("FILLER")
            )));
        }
    };
    index += 1;
    let separate = at(index) == Some("SEPARATE");
    if separate {
        index += 1;
        if at(index) == Some("CHARACTER") {
            index += 1;
        }
    }
    let sign = match (leading, separate) {
        (true, true) => Sign::LeadingSeparate,
        (true, false) => Sign::LeadingOverpunch,
        (false, true) => Sign::TrailingSeparate,
        (false, false) => Sign::TrailingOverpunch,
    };
    Ok((Some(sign), index))
}

/// Step over the literal of a data item's `VALUE` clause, returning the index
/// of the token after it.
///
/// The literal is `[IS] [ALL] literal`: a quoted string with or without a
/// type prefix (`X'F1'`), a number, or a figurative constant. Anything else
/// in that position is refused rather than skipped, because skipping a token
/// that is really a clause is how `VALUE ZERO COMP-3` once compiled as a
/// zoned field.
fn value_literal_end(
    tokens: &[String],
    start: usize,
    name: Option<&str>,
) -> Result<usize, ParseError> {
    let mut index = start;
    if matches!(tokens.get(index).map(String::as_str), Some("IS" | "ARE")) {
        index += 1;
    }
    if tokens.get(index).map(String::as_str) == Some("ALL") {
        index += 1;
    }
    let name = name.unwrap_or("FILLER");
    match tokens.get(index) {
        Some(token) if is_value_literal(token) => Ok(index + 1),
        Some(token) => Err(ParseError::invalid(format!(
            "VALUE clause of {name:?} is followed by {token:?}, which is not a literal"
        ))),
        None => Err(ParseError::invalid(format!(
            "VALUE clause of {name:?} has no literal"
        ))),
    }
}

/// Whether an upper-cased token can be the literal of a `VALUE` clause.
fn is_value_literal(token: &str) -> bool {
    // A quoted literal is one token, quotes included, and may carry a type
    // prefix such as `X`, `N` or `G` in front of the opening quote.
    if token.ends_with(['\'', '"']) {
        return true;
    }
    // A numeric literal: digits with an optional sign, decimal point and
    // exponent. A lone sign or point is not one.
    if token.bytes().any(|byte| byte.is_ascii_digit())
        && token
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'+' | b'-' | b'.' | b'E'))
    {
        return true;
    }
    matches!(
        token,
        "ZERO"
            | "ZEROS"
            | "ZEROES"
            | "SPACE"
            | "SPACES"
            | "HIGH-VALUE"
            | "HIGH-VALUES"
            | "LOW-VALUE"
            | "LOW-VALUES"
            | "QUOTE"
            | "QUOTES"
            | "NULL"
            | "NULLS"
    )
}

/// Parse one level-88 entry into the condition name it declares.
///
/// The values are the literals of its `VALUE` clause with the quotes taken
/// off, in declaration order, and a `THRU` range is one value carrying both
/// bounds so that nothing about the declaration is invented, lost, or left to
/// be recovered from a joined string.
fn condition_name(statement: &Statement, tokens: &[String]) -> Result<ConditionName, ParseError> {
    let Some(name) = statement.get(1) else {
        return Err(ParseError::invalid(
            "a level-88 entry declares no condition name",
        ));
    };
    if is_clause_keyword(&tokens[1]) {
        return Err(ParseError::invalid(format!(
            "the level-88 entry {:?} starts with a clause where its name should be",
            statement.join(" ")
        )));
    }
    let Some(start) = tokens
        .iter()
        .position(|token| token == "VALUE" || token == "VALUES")
    else {
        return Err(ParseError::invalid(format!(
            "condition name {name:?} has no VALUE clause, so it names no values"
        )));
    };

    let mut values: Vec<ConditionValue> = Vec::new();
    let mut range = false;
    for (index, token) in tokens.iter().enumerate().skip(start + 1) {
        match token.as_str() {
            "IS" | "ARE" => {}
            "THRU" | "THROUGH" => {
                if values.is_empty() {
                    return Err(ParseError::invalid(format!(
                        "condition name {name:?} starts a THRU range with no value before it"
                    )));
                }
                range = true;
            }
            _ => {
                let literal = unquote(&statement[index]);
                if range {
                    // The bound before the THRU becomes the low end of the
                    // range it opened, rather than a value of its own.
                    if let Some(open) = values.last_mut() {
                        open.high = Some(literal);
                    }
                    range = false;
                } else {
                    values.push(ConditionValue::literal(literal));
                }
            }
        }
    }
    if range || values.is_empty() {
        return Err(ParseError::invalid(format!(
            "the VALUE clause of condition name {name:?} is incomplete"
        )));
    }
    Ok(ConditionName {
        name: name.clone(),
        values,
    })
}

/// Strip the quotes from a COBOL literal, leaving anything else alone.
fn unquote(literal: &str) -> String {
    let bytes = literal.as_bytes();
    let quoted =
        bytes.len() >= 2 && matches!(bytes[0], b'\'' | b'"') && bytes[bytes.len() - 1] == bytes[0];
    if quoted {
        literal[1..literal.len() - 1].to_string()
    } else {
        literal.to_string()
    }
}

/// Whether a token in the name position is really the start of a clause.
fn is_clause_keyword(token: &str) -> bool {
    matches!(
        token,
        "PIC" | "PICTURE" | "USAGE" | "OCCURS" | "REDEFINES" | "SIGN" | "LEADING" | "TRAILING"
    ) || usage_of(token).is_some()
        || ignorable(token)
        || refused(token).is_some()
}

/// The usage that applies to an item: its own, or the one its group declares.
///
/// A `USAGE` clause on a group item applies to every elementary item under
/// it. An item may restate it, and may not contradict it.
fn usage_in_force(
    item: &Item,
    groups: &[(u8, String, Option<Usage>, Option<Sign>)],
) -> Result<Option<Usage>, ParseError> {
    let inherited = groups
        .iter()
        .rev()
        .find_map(|(_, group, usage, _)| usage.map(|usage| (group.as_str(), usage)));
    if let (Some(own), Some((group, usage))) = (item.usage, inherited)
        && own != usage
    {
        return Err(ParseError::invalid(format!(
            "item {:?} declares USAGE {} inside the group {group:?}, which declares USAGE {}",
            item.name.as_deref().unwrap_or("FILLER"),
            own.clause(),
            usage.clause()
        )));
    }
    Ok(item.usage.or(inherited.map(|(_, usage)| usage)))
}

/// Where an item keeps its sign: its own `SIGN` clause, or the one of the
/// innermost group that has one.
///
/// A clause on a group is for the signed `DISPLAY` numerics under it and says
/// nothing of the other items. On an item that is none it is a mistake.
fn sign_in_force(
    item: &Item,
    groups: &[(u8, String, Option<Usage>, Option<Sign>)],
    described: &Described,
) -> Result<Option<Sign>, ParseError> {
    if described.signed_display {
        let inherited = groups.iter().rev().find_map(|(_, _, _, sign)| *sign);
        return Ok(item.sign.or(inherited));
    }
    if item.sign.is_some() {
        return Err(ParseError::invalid(format!(
            "item {:?} has a SIGN clause but is not a signed DISPLAY numeric: its picture needs \
             an S, and its usage has to be DISPLAY",
            item.name.as_deref().unwrap_or("FILLER")
        )));
    }
    Ok(None)
}

/// The dotted path of `leaf` under the open group items, outermost first.
fn qualified(groups: &[(u8, String, Option<Usage>, Option<Sign>)], leaf: &str) -> String {
    let mut path = String::new();
    for (_, group, _, _) in groups {
        path.push_str(group);
        path.push('.');
    }
    path.push_str(leaf);
    path
}

/// Walk the level tree and emit the elementary fields in physical order.
///
/// The tree is flattened because the record is flat, but nothing about it is
/// thrown away: every field keeps its level number and the dotted path of the
/// group items it sits under, which is how a mainframe consumer names it.
fn flatten(
    items: &[Item],
    out: &mut Vec<RawField>,
    group_conditions: &mut Vec<GroupCondition>,
) -> Result<(), ParseError> {
    // The group items currently open, innermost last, as (level, name,
    // usage, sign). A group's usage is the one in force under it: its own, or the
    // one it inherited.
    let mut groups: Vec<(u8, String, Option<Usage>, Option<Sign>)> = Vec::new();
    // The record so far, checked before each expansion rather than after the
    // whole record, so a copybook of OCCURS items cannot allocate millions of
    // fields before validation gets to see their sum.
    let mut record_bytes: u64 = 0;
    let mut conditions = ConditionWeight::default();
    for (index, item) in items.iter().enumerate() {
        groups.retain(|(level, _, _, _)| *level < item.level);
        let usage = usage_in_force(item, &groups)?;
        let label = item.name.clone().unwrap_or_else(|| "FILLER".to_string());
        let is_group = items
            .get(index + 1)
            .is_some_and(|next| next.level > item.level && item.level != 77);
        if is_group {
            if item.picture.is_some() {
                return Err(ParseError::invalid(format!(
                    "item {:?} has both a PICTURE clause and subordinate items",
                    item.name.as_deref().unwrap_or("FILLER")
                )));
            }
            if item.occurs.is_some() {
                return Err(ParseError::unsupported(format!(
                    "OCCURS on the group item {:?} is not supported; put it on the elementary \
                     items instead",
                    item.name.as_deref().unwrap_or("FILLER")
                )));
            }
            // A condition name under a group tests the group as a whole. The
            // group is not a column, so there is no field to carry it; it is
            // reported with the group's path instead of being dropped.
            if !item.conditions.is_empty() {
                conditions.charge(&item.conditions, 1, &label)?;
                let path = qualified(&groups, &label);
                group_conditions.extend(item.conditions.iter().map(|condition| GroupCondition {
                    path: path.clone(),
                    condition: condition.clone(),
                }));
            }
            // Children are emitted by their own iteration; a group contributes
            // no bytes of its own, only a segment of their path.
            groups.push((item.level, label, usage, item.sign));
            continue;
        }
        let Some(picture) = item.picture.as_deref() else {
            return Err(ParseError::invalid(format!(
                "elementary item {:?} has no PICTURE clause",
                item.name.as_deref().unwrap_or("FILLER")
            )));
        };
        let described = describe(
            picture,
            usage.unwrap_or(Usage::Display),
            item.name.as_deref(),
        )?;
        let sign = sign_in_force(item, &groups, &described)?;
        let size = described.size + sign.map_or(0, Sign::width);
        // A filler takes the room of its sign, and has no other use for it.
        let (kind, sign) = if item.name.is_none() {
            (FieldKind::Skip, None)
        } else {
            (described.kind, sign)
        };
        // A filler has no name to qualify and cannot be referred to, so it has
        // no path either; its width is still declared, and the gap it leaves
        // between the offsets of its neighbours is how a consumer sees it.
        let qualify = |leaf: &str| {
            if item.name.is_none() {
                return String::new();
            }
            qualified(&groups, leaf)
        };
        // One occurrence per expansion, each with the COBOL subscript that
        // names it and the unsubscripted name of the item it repeats: the
        // index is a number again rather than something to parse back out of
        // a column name.
        let occurrences = item.occurs.unwrap_or(1);
        record_bytes += u64::from(size) * u64::from(occurrences);
        if record_bytes > u64::from(MAX_RECORD_BYTES) {
            return Err(ParseError::unsupported(format!(
                "the record reaches {record_bytes} bytes at {label:?}; this build decodes \
                 records up to {MAX_RECORD_BYTES} bytes"
            )));
        }
        if out.len() + occurrences as usize > MAX_LAYOUT_FIELDS {
            return Err(ParseError::unsupported(format!(
                "the record expands to more than {MAX_LAYOUT_FIELDS} fields at {label:?}; this \
                 build accepts at most {MAX_LAYOUT_FIELDS}"
            )));
        }
        conditions.charge(&item.conditions, occurrences, &label)?;
        for occurrence in 1..=occurrences {
            let leaf = match item.name.as_ref() {
                None => String::new(),
                Some(name) if item.occurs.is_some() => format!("{name}({occurrence})"),
                Some(name) => name.clone(),
            };
            out.push(RawField {
                size,
                kind,
                scale: described.scale,
                sign,
                picture: picture.to_string(),
                offset: None,
                declaration: Declaration {
                    level: Some(u32::from(item.level)),
                    path: qualify(&leaf),
                    occurs_index: item.occurs.map(|_| occurrence),
                    occurs_group: item.occurs.and(item.name.clone()),
                    conditions: item.conditions.clone(),
                },
                name: leaf,
            });
        }
    }
    Ok(())
}

/// Running weight of the level-88 conditions the expanded record carries, in
/// values and in bytes, checked before each expansion rather than after it.
#[derive(Debug, Default)]
struct ConditionWeight {
    /// Condition names plus their values so far.
    values: u64,
    /// Bytes of condition names and literals so far.
    bytes: u64,
}

impl ConditionWeight {
    /// Add the conditions of one item, copied onto each of its occurrences,
    /// and refuse once either cap is passed.
    fn charge(
        &mut self,
        conditions: &[ConditionName],
        occurrences: u32,
        label: &str,
    ) -> Result<(), ParseError> {
        let values: u64 = conditions
            .iter()
            .map(|condition| 1 + condition.values.len() as u64)
            .sum();
        let bytes: u64 = conditions
            .iter()
            .map(|condition| {
                let literals: usize = condition
                    .values
                    .iter()
                    .map(|value| value.low.len() + value.high.as_ref().map_or(0, String::len))
                    .sum();
                (condition.name.len() + literals) as u64
            })
            .sum();
        self.values += values * u64::from(occurrences);
        self.bytes += bytes * u64::from(occurrences);
        if self.values > MAX_CONDITION_VALUES {
            return Err(ParseError::unsupported(format!(
                "the record's level-88 conditions expand to more than {MAX_CONDITION_VALUES} \
                 values at {label:?}; this build accepts at most {MAX_CONDITION_VALUES}"
            )));
        }
        if self.bytes > MAX_CONDITION_BYTES {
            return Err(ParseError::unsupported(format!(
                "the record's level-88 conditions expand to more than {MAX_CONDITION_BYTES} \
                 bytes of names and literals at {label:?}; this build accepts at most \
                 {MAX_CONDITION_BYTES}"
            )));
        }
        Ok(())
    }
}

/// What a picture clause and a usage together say about the bytes.
struct Described {
    /// Decoded type.
    kind: FieldKind,
    /// Width in bytes.
    size: u32,
    /// Implied decimal digits.
    scale: u32,
    /// Whether it is a signed `DISPLAY` numeric, the kind a `SIGN` clause is
    /// for.
    signed_display: bool,
}

/// Expand a picture clause into its symbol run, resolving `(n)` repeats.
fn expand(picture: &str, name: &str) -> Result<Vec<char>, ParseError> {
    let mut out = Vec::new();
    let mut chars = picture.chars().peekable();
    while let Some(symbol) = chars.next() {
        if symbol == '(' {
            return Err(ParseError::invalid(format!(
                "picture {picture:?} of {name:?} starts a repeat count with nothing to repeat"
            )));
        }
        let mut count = 1usize;
        if chars.peek() == Some(&'(') {
            chars.next();
            let mut digits = String::new();
            let mut closed = false;
            for inner in chars.by_ref() {
                if inner == ')' {
                    closed = true;
                    break;
                }
                digits.push(inner);
            }
            if !closed || digits.is_empty() {
                return Err(ParseError::invalid(format!(
                    "picture {picture:?} of {name:?} has an unterminated repeat count"
                )));
            }
            count = digits.parse().map_err(|_| {
                ParseError::invalid(format!(
                    "picture {picture:?} of {name:?} has a non-numeric repeat count {digits:?}"
                ))
            })?;
            if count == 0 || count > MAX_RECORD_SYMBOLS {
                return Err(ParseError::invalid(format!(
                    "picture {picture:?} of {name:?} repeats {count} times, outside \
                     1..={MAX_RECORD_SYMBOLS}"
                )));
            }
        }
        out.extend(std::iter::repeat_n(symbol, count));
        if out.len() > MAX_RECORD_SYMBOLS {
            return Err(ParseError::invalid(format!(
                "picture {picture:?} of {name:?} describes more than {MAX_RECORD_SYMBOLS} \
                 character positions"
            )));
        }
    }
    Ok(out)
}

/// Largest number of character positions one picture clause may describe.
const MAX_RECORD_SYMBOLS: usize = 65_536;

/// Resolve a picture clause and a usage into a field description.
fn describe(picture: &str, usage: Usage, name: Option<&str>) -> Result<Described, ParseError> {
    let label = name.unwrap_or("FILLER");
    let symbols = expand(picture, label)?;
    if symbols.is_empty() {
        return Err(ParseError::invalid(format!(
            "picture clause of {label:?} is empty"
        )));
    }

    // One `X` or `A` anywhere makes the whole item character data, however
    // many `9`s it also contains.
    if symbols.iter().any(|c| matches!(c, 'X' | 'A')) {
        return describe_character(&symbols, picture, usage, label);
    }
    describe_numeric(&symbols, picture, usage, label)
}

/// Resolve a character picture clause.
fn describe_character(
    symbols: &[char],
    picture: &str,
    usage: Usage,
    label: &str,
) -> Result<Described, ParseError> {
    if symbols.iter().any(|c| matches!(c, 'S' | 'V' | 'P')) {
        return Err(ParseError::invalid(format!(
            "picture {picture:?} of {label:?} mixes character symbols with the numeric \
             symbols S, V or P"
        )));
    }
    if let Some(bad) = symbols.iter().find(|c| !matches!(c, 'X' | 'A' | '9')) {
        return Err(ParseError::unsupported(format!(
            "picture {picture:?} of {label:?} uses the editing symbol {bad:?}; \
             numeric-edited and alphanumeric-edited items are not decoded"
        )));
    }
    if usage != Usage::Display {
        return Err(ParseError::invalid(format!(
            "{label:?} is a character item, so it cannot have a computational usage"
        )));
    }
    Ok(Described {
        kind: FieldKind::Text,
        size: u32::try_from(symbols.len()).unwrap_or(u32::MAX),
        scale: 0,
        signed_display: false,
    })
}

/// Resolve a numeric picture clause together with its usage.
///
/// Only `S`, `9` and `V` describe stored digits; every other symbol belongs to
/// an edited picture, which describes how a number is *printed* rather than how
/// it is stored, and is therefore refused rather than guessed at.
fn describe_numeric(
    symbols: &[char],
    picture: &str,
    usage: Usage,
    label: &str,
) -> Result<Described, ParseError> {
    let mut digits: u32 = 0;
    let mut scale: u32 = 0;
    let mut seen_point = false;
    let mut signed = false;
    for (position, symbol) in symbols.iter().enumerate() {
        match symbol {
            'S' => {
                if position != 0 {
                    return Err(ParseError::invalid(format!(
                        "picture {picture:?} of {label:?} puts S somewhere other than the front"
                    )));
                }
                signed = true;
            }
            'V' => {
                if seen_point {
                    return Err(ParseError::invalid(format!(
                        "picture {picture:?} of {label:?} has more than one implied decimal point"
                    )));
                }
                seen_point = true;
            }
            '9' => {
                digits += 1;
                if seen_point {
                    scale += 1;
                }
            }
            other => {
                return Err(ParseError::unsupported(format!(
                    "picture {picture:?} of {label:?} uses the symbol {other:?}; only S, 9 and V \
                     describe stored digits, everything else is an edited picture this build does \
                     not decode"
                )));
            }
        }
    }
    if digits == 0 {
        return Err(ParseError::invalid(format!(
            "picture {picture:?} of {label:?} declares no digit positions"
        )));
    }

    match usage {
        Usage::Display => Ok(Described {
            kind: FieldKind::ZonedDecimal,
            size: digits,
            scale,
            signed_display: signed,
        }),
        Usage::Packed => Ok(Described {
            kind: FieldKind::PackedDecimal,
            size: digits / 2 + 1,
            scale,
            signed_display: false,
        }),
        Usage::Binary => {
            let size = match digits {
                1..=4 => 2,
                5..=9 => 4,
                10..=18 => 8,
                other => {
                    return Err(ParseError::unsupported(format!(
                        "{label:?} is a binary item of {other} digits; COBOL binary stops at 18"
                    )));
                }
            };
            let kind = if signed {
                FieldKind::Integer
            } else {
                FieldKind::UnsignedInteger
            };
            Ok(Described {
                kind,
                size,
                scale,
                signed_display: false,
            })
        }
    }
}

#[cfg(test)]
mod tests;
