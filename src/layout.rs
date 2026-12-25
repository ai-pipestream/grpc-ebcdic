// SPDX-License-Identifier: Apache-2.0

//! The normalized layout: one internal shape that the protobuf message, the
//! Docling JSON, and the copybook compiler all reduce to before a single byte
//! of data is read.
//!
//! Validation happens here and only here, and it happens before the response
//! stream opens, so a layout that cannot describe the file fails with
//! `INVALID_ARGUMENT` instead of half a table followed by an error.

use std::collections::BTreeSet;

use serde::Deserialize;

use crate::decode::{MAX_BINARY_BYTES, MAX_PACKED_BYTES, MAX_ZONED_BYTES};
use crate::error::ParseError;
use crate::proto::v1 as pb;

/// Default schema name, matching Docling's `EbcdicRecordLayout.name` default.
const DEFAULT_RECORD_NAME: &str = "record";

/// Widest record body the server will assemble, in bytes.
///
/// A record is the unit that must be buffered whole before it can be decoded,
/// so this is the real memory bound of a parse. Sixteen mebibytes is far past
/// any copybook and small enough that a thousand concurrent streams still fit
/// in a container.
pub const MAX_RECORD_BYTES: u32 = 16 * 1024 * 1024;

/// Most fields one layout may declare, fillers included, across all of its
/// record schemas.
///
/// Every field is a column of every row, a `FieldSchema` in the layout event,
/// and a cell in the Document fold, so this is what keeps a small layout from
/// describing a gigantic one. Sixty-five thousand is far past any real
/// copybook.
pub const MAX_LAYOUT_FIELDS: usize = 65_536;

/// Largest footer the server will hold back, in bytes.
///
/// Footer bytes cannot be decoded until the input ends, so they are buffered
/// for the whole parse. Same reasoning and same number as [`MAX_RECORD_BYTES`].
pub const MAX_FOOTER_BYTES: u32 = 16 * 1024 * 1024;

/// How the bytes of one field are decoded. The internal mirror of
/// [`pb::FieldType`], with the "unspecified" case already resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldKind {
    /// `USAGE DISPLAY` character data.
    Text,
    /// Signed big-endian binary.
    Integer,
    /// Unsigned big-endian binary.
    UnsignedInteger,
    /// `COMP-3` packed decimal.
    PackedDecimal,
    /// Signed `USAGE DISPLAY` numeric.
    ZonedDecimal,
    /// Filler: bytes consumed, no cell emitted.
    Skip,
}

impl FieldKind {
    /// The protobuf value this kind reports as.
    #[must_use]
    pub const fn to_proto(self) -> pb::FieldType {
        match self {
            Self::Text => pb::FieldType::String,
            Self::Integer => pb::FieldType::Integer,
            Self::UnsignedInteger => pb::FieldType::UnsignedInteger,
            Self::PackedDecimal => pb::FieldType::PackedDecimal,
            Self::ZonedDecimal => pb::FieldType::ZonedDecimal,
            Self::Skip => pb::FieldType::Skip,
        }
    }

    /// Resolve a protobuf field type.
    ///
    /// An unset type is character data, which is Docling's default for a field
    /// that declares none.
    ///
    /// # Errors
    ///
    /// [`ParseError::Unsupported`] for a value this build does not know, which
    /// is how a newer client's field type surfaces.
    pub fn from_proto(value: i32) -> Result<Self, ParseError> {
        match pb::FieldType::try_from(value) {
            Ok(pb::FieldType::Unspecified | pb::FieldType::String) => Ok(Self::Text),
            Ok(pb::FieldType::Integer) => Ok(Self::Integer),
            Ok(pb::FieldType::UnsignedInteger) => Ok(Self::UnsignedInteger),
            Ok(pb::FieldType::PackedDecimal) => Ok(Self::PackedDecimal),
            Ok(pb::FieldType::ZonedDecimal) => Ok(Self::ZonedDecimal),
            Ok(pb::FieldType::Skip) => Ok(Self::Skip),
            Err(_) => Err(ParseError::unsupported(format!(
                "field type {value} is not one this build decodes"
            ))),
        }
    }

    /// Whether the kind produces a number rather than text.
    #[must_use]
    pub const fn is_numeric(self) -> bool {
        matches!(
            self,
            Self::Integer | Self::UnsignedInteger | Self::PackedDecimal | Self::ZonedDecimal
        )
    }
}

/// Where a zoned decimal keeps its sign. The internal mirror of
/// [`pb::SignPosition`]; a field that declares none has no `Sign`, and is read
/// as [`Sign::TrailingOverpunch`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Sign {
    /// In the zone nibble of the last digit, COBOL's default.
    TrailingOverpunch,
    /// In the zone nibble of the first digit.
    LeadingOverpunch,
    /// A `+` or `-` in front of the digits.
    LeadingSeparate,
    /// A `+` or `-` after the digits.
    TrailingSeparate,
}

impl Sign {
    /// The protobuf value this sign reports as.
    #[must_use]
    pub const fn to_proto(self) -> pb::SignPosition {
        match self {
            Self::TrailingOverpunch => pb::SignPosition::TrailingOverpunch,
            Self::LeadingOverpunch => pb::SignPosition::LeadingOverpunch,
            Self::LeadingSeparate => pb::SignPosition::LeadingSeparate,
            Self::TrailingSeparate => pb::SignPosition::TrailingSeparate,
        }
    }

    /// Resolve a protobuf sign position, `None` when none was declared.
    ///
    /// # Errors
    ///
    /// [`ParseError::Unsupported`] for a value this build does not know.
    pub fn from_proto(value: i32) -> Result<Option<Self>, ParseError> {
        match pb::SignPosition::try_from(value) {
            Ok(pb::SignPosition::Unspecified) => Ok(None),
            Ok(pb::SignPosition::TrailingOverpunch) => Ok(Some(Self::TrailingOverpunch)),
            Ok(pb::SignPosition::LeadingOverpunch) => Ok(Some(Self::LeadingOverpunch)),
            Ok(pb::SignPosition::LeadingSeparate) => Ok(Some(Self::LeadingSeparate)),
            Ok(pb::SignPosition::TrailingSeparate) => Ok(Some(Self::TrailingSeparate)),
            Err(_) => Err(ParseError::unsupported(format!(
                "sign position {value} is not one this build decodes"
            ))),
        }
    }

    /// Bytes the sign takes beside the digits.
    #[must_use]
    pub const fn width(self) -> u32 {
        match self {
            Self::TrailingOverpunch | Self::LeadingOverpunch => 0,
            Self::LeadingSeparate | Self::TrailingSeparate => 1,
        }
    }
}

/// One literal or one inclusive range of a level-88 `VALUE` clause.
///
/// The bounds stay the copybook's own literals, quotes stripped and nothing
/// else done to them. Coercing `PIC 9` bounds to numbers would make the type
/// of a condition depend on the field it qualifies, and a `PIC X` bound has no
/// number to be coerced to at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConditionValue {
    /// The literal, or the low bound of a `THRU` range.
    pub low: String,
    /// The high bound, set only for a `VALUE low THRU high` range.
    pub high: Option<String>,
}

impl ConditionValue {
    /// One bare literal.
    #[must_use]
    pub const fn literal(low: String) -> Self {
        Self { low, high: None }
    }

    /// The flat string this value has always been written as on the wire.
    ///
    /// A range joins its bounds with ` THRU `, which is the form
    /// `ConditionName.values` carries and the reason that field cannot be
    /// parsed back: a literal is allowed to contain the word itself.
    #[must_use]
    pub fn to_flat(&self) -> String {
        self.high.as_ref().map_or_else(
            || self.low.clone(),
            |high| format!("{} THRU {high}", self.low),
        )
    }

    /// The protobuf view of this value.
    #[must_use]
    pub fn to_proto(&self) -> pb::ConditionValue {
        pb::ConditionValue {
            low: self.low.clone(),
            high: self.high.clone(),
        }
    }
}

/// One COBOL level-88 condition name and the values that make it true.
///
/// A copybook has no other way to declare which values of a field are legal,
/// so this is the closest thing to an enumeration the layout can carry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConditionName {
    /// The condition name as it was declared.
    pub name: String,
    /// Values of the parent field the condition is true for.
    pub values: Vec<ConditionValue>,
}

impl ConditionName {
    /// The protobuf view of this condition name.
    ///
    /// Both views of the same values: `ranges` keeps the bounds apart, and
    /// `values` keeps the flat spelling for one more release.
    #[must_use]
    pub fn to_proto(&self) -> pb::ConditionName {
        pb::ConditionName {
            name: self.name.clone(),
            values: self.values.iter().map(ConditionValue::to_flat).collect(),
            ranges: self.values.iter().map(ConditionValue::to_proto).collect(),
        }
    }
}

/// What a copybook says about a field beyond the bytes it occupies: where it
/// sits in the level tree, which occurrence of a repeating item it is, and the
/// condition names declared under it.
///
/// Empty for the protobuf and JSON layout forms, which describe a flat field
/// list with no hierarchy: those set only [`Declaration::path`], to the field
/// name, so a consumer never has to special-case the flat forms.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Declaration {
    /// COBOL level number of the item, when the source had levels.
    pub level: Option<u32>,
    /// Dotted qualification path, record name first.
    pub path: String,
    /// One-based occurrence index of an `OCCURS` expansion.
    pub occurs_index: Option<u32>,
    /// Unsubscripted name of the repeating item.
    pub occurs_group: Option<String>,
    /// Level-88 condition names declared under the field.
    pub conditions: Vec<ConditionName>,
}

/// A level-88 condition name declared under a group item.
///
/// A group is not a column, so the condition has no field to sit on; it is
/// kept beside the fields so the schema still reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupCondition {
    /// Dotted qualification path of the group item, record name first.
    pub path: String,
    /// The condition name and its values.
    pub condition: ConditionName,
}

impl GroupCondition {
    /// The protobuf view of this condition.
    #[must_use]
    pub fn to_proto(&self) -> pb::GroupCondition {
        pb::GroupCondition {
            group_path: self.path.clone(),
            condition: Some(self.condition.to_proto()),
        }
    }
}

/// One fixed-width field, with its offset already resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Field {
    /// Column name of the decoded field.
    pub name: String,
    /// Byte offset within the record body (or within the prefix).
    pub offset: u32,
    /// Field width in bytes.
    pub size: u32,
    /// How the bytes are decoded.
    pub kind: FieldKind,
    /// Implied decimal digits.
    pub scale: u32,
    /// Where a zoned decimal keeps its sign, when the layout says.
    pub sign: Option<Sign>,
    /// Original COBOL picture clause, for diagnostics.
    pub picture: String,
    /// What the source declaration said beyond the bytes.
    pub declaration: Declaration,
}

impl Field {
    /// Where a zoned decimal keeps its sign, COBOL's default unless declared.
    #[must_use]
    pub fn sign(&self) -> Sign {
        self.sign.unwrap_or(Sign::TrailingOverpunch)
    }

    /// The protobuf schema view of this field.
    #[must_use]
    pub fn to_schema(&self) -> pb::FieldSchema {
        pb::FieldSchema {
            name: self.name.clone(),
            offset: self.offset,
            size: self.size,
            r#type: self.kind.to_proto() as i32,
            scale: self.scale,
            picture: self.picture.clone(),
            level: self.declaration.level,
            path: self.declaration.path.clone(),
            occurs_index: self.declaration.occurs_index,
            occurs_group: self.declaration.occurs_group.clone(),
            conditions: self
                .declaration
                .conditions
                .iter()
                .map(ConditionName::to_proto)
                .collect(),
            sign: self
                .sign
                .map_or(pb::SignPosition::Unspecified, Sign::to_proto) as i32,
        }
    }
}

/// One record schema.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordLayout {
    /// Name of the schema.
    pub name: String,
    /// Fields in physical order, fillers included.
    pub fields: Vec<Field>,
    /// Total body length in bytes.
    pub size: u32,
    /// Record-type prefix value that selects this schema.
    pub selector: Option<String>,
    /// Level-88 condition names declared under group items, in source order.
    pub group_conditions: Vec<GroupCondition>,
}

impl RecordLayout {
    /// The protobuf schema view of this record.
    #[must_use]
    pub fn to_schema(&self) -> pb::RecordSchema {
        pb::RecordSchema {
            name: self.name.clone(),
            record_length: self.size,
            fields: self.fields.iter().map(Field::to_schema).collect(),
            selector: self.selector.clone(),
            group_conditions: self
                .group_conditions
                .iter()
                .map(GroupCondition::to_proto)
                .collect(),
        }
    }
}

/// A validated, fully resolved layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    /// Record schemas in layout order.
    pub records: Vec<RecordLayout>,
    /// Free-text description.
    pub description: String,
    /// Bytes skipped at the start of the input.
    pub header_size: u32,
    /// Bytes held back and skipped at the end of the input.
    pub footer_size: u32,
    /// Prefix field holding the total record length, prefix included.
    pub record_length_field: Option<Field>,
    /// Prefix field selecting the record schema.
    pub record_type_field: Option<Field>,
    /// Total prefix width, the sum of the prefix fields present.
    pub prefix_size: u32,
    /// Which request form the layout came from.
    pub source: pb::LayoutSource,
}

impl Layout {
    /// Resolve the schema a record-type value selects.
    ///
    /// With no record-type field there is exactly one schema and it matches
    /// everything, which is Docling's `EbcdicLayout.select` behaviour.
    #[must_use]
    pub fn select(&self, record_type: Option<&str>) -> Option<&RecordLayout> {
        self.select_index(record_type)
            .map(|index| &self.records[index])
    }

    /// Resolve the position in [`Self::records`] of the schema a record-type
    /// value selects.
    ///
    /// The index rather than the schema, so a walk can name the schema it
    /// chose without borrowing or copying it while it still reads the input.
    #[must_use]
    pub fn select_index(&self, record_type: Option<&str>) -> Option<usize> {
        match (self.record_type_field.as_ref(), record_type) {
            (None, _) => (!self.records.is_empty()).then_some(0),
            (Some(_), value) => self
                .records
                .iter()
                .position(|record| record.selector.as_deref() == value),
        }
    }

    /// The `LayoutInfo` event this layout produces, sent before any input byte
    /// is read.
    #[must_use]
    pub fn to_layout_info(&self, encoding: &str) -> pb::LayoutInfo {
        pb::LayoutInfo {
            encoding: encoding.to_string(),
            records: self.records.iter().map(RecordLayout::to_schema).collect(),
            description: self.description.clone(),
            header_size: self.header_size,
            footer_size: self.footer_size,
            prefix_size: self.prefix_size,
            source: self.source as i32,
        }
    }
}

/// A field as it arrives, before offsets are resolved and bounds are checked.
///
/// Shared with [`crate::copybook`], which is the third producer of this shape
/// alongside the protobuf message and the Docling JSON.
#[derive(Debug)]
pub(crate) struct RawField {
    /// Column name.
    pub(crate) name: String,
    /// Declared width in bytes.
    pub(crate) size: u32,
    /// Declared type.
    pub(crate) kind: FieldKind,
    /// Declared scale.
    pub(crate) scale: u32,
    /// Declared sign position.
    pub(crate) sign: Option<Sign>,
    /// Picture clause, when the source carried one.
    pub(crate) picture: String,
    /// Explicit offset, when the source carried one.
    pub(crate) offset: Option<u32>,
    /// Levels, paths, occurrences and conditions, when the source had them.
    pub(crate) declaration: Declaration,
}

/// A record as it arrives.
#[derive(Debug)]
pub(crate) struct RawRecord {
    /// Schema name, empty for the default.
    pub(crate) name: String,
    /// Fields in physical order.
    pub(crate) fields: Vec<RawField>,
    /// Record-type selector.
    pub(crate) selector: Option<String>,
    /// Level-88 condition names declared under group items. Only a copybook
    /// has groups, so the flat forms leave this empty.
    pub(crate) group_conditions: Vec<GroupCondition>,
}

/// A whole layout as it arrives.
#[derive(Debug)]
pub(crate) struct RawLayout {
    /// Record schemas.
    pub(crate) records: Vec<RawRecord>,
    /// Free-text description.
    pub(crate) description: String,
    /// Leading bytes to skip.
    pub(crate) header_size: u32,
    /// Trailing bytes to skip.
    pub(crate) footer_size: u32,
    /// Record-length prefix field.
    pub(crate) record_length_field: Option<RawField>,
    /// Record-type prefix field.
    pub(crate) record_type_field: Option<RawField>,
}

/// Build the normalized layout from a `ParseOptions` message.
///
/// # Errors
///
/// [`ParseError::Invalid`] when no layout form is set, when the JSON does not
/// parse, or when the layout fails validation; [`ParseError::Unsupported`] for
/// a field type or copybook feature this build does not implement.
pub fn resolve(options: &pb::ParseOptions) -> Result<Layout, ParseError> {
    let Some(source) = options.layout_source.as_ref() else {
        return Err(ParseError::invalid(
            "an EBCDIC file is an opaque code page without its copybook: set exactly one of \
             ParseOptions.layout, ParseOptions.layout_json, or ParseOptions.copybook",
        ));
    };
    match source {
        pb::parse_options::LayoutSource::Layout(layout) => {
            validate(from_proto(layout)?, pb::LayoutSource::Proto)
        }
        pb::parse_options::LayoutSource::LayoutJson(bytes) => {
            validate(from_json(bytes)?, pb::LayoutSource::Json)
        }
        pb::parse_options::LayoutSource::Copybook(source) => validate(
            crate::copybook::compile(source)?,
            pb::LayoutSource::Copybook,
        ),
    }
}

/// Lift a protobuf layout into the raw shape.
///
/// # Errors
///
/// [`ParseError::Unsupported`] for a field type value this build does not
/// know, which is how a newer client's type arrives. Decoding such a field as
/// text would hand back code-page gibberish for what is really binary.
fn from_proto(layout: &pb::EbcdicLayout) -> Result<RawLayout, ParseError> {
    /// Lift one protobuf field.
    fn field(field: &pb::EbcdicField) -> Result<RawField, ParseError> {
        let kind = FieldKind::from_proto(field.r#type)
            .map_err(|err| ParseError::unsupported(format!("field {:?}: {err}", field.name)))?;
        let sign = Sign::from_proto(field.sign)
            .map_err(|err| ParseError::unsupported(format!("field {:?}: {err}", field.name)))?;
        Ok(RawField {
            name: field.name.clone(),
            size: field.size,
            kind,
            scale: field.scale,
            sign,
            picture: field.picture.clone(),
            offset: field.offset,
            // A protobuf layout is a flat field list: no levels, no groups, no
            // OCCURS. Validation fills the path in from the name.
            declaration: Declaration::default(),
        })
    }
    Ok(RawLayout {
        records: layout
            .records
            .iter()
            .map(|record| {
                Ok(RawRecord {
                    name: record.name.clone(),
                    fields: record.fields.iter().map(field).collect::<Result<_, _>>()?,
                    selector: record.selector.clone(),
                    group_conditions: Vec::new(),
                })
            })
            .collect::<Result<_, ParseError>>()?,
        description: layout.description.clone(),
        header_size: layout.header_size,
        footer_size: layout.footer_size,
        record_length_field: layout.record_length_field.as_ref().map(field).transpose()?,
        record_type_field: layout.record_type_field.as_ref().map(field).transpose()?,
    })
}

/// Docling's `EbcdicFieldType`, as it appears in a serialized layout.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum JsonFieldType {
    /// `USAGE DISPLAY` character data. Docling's default.
    #[default]
    String,
    /// Signed binary.
    Integer,
    /// Unsigned binary.
    UnsignedInteger,
    /// `COMP-3`.
    PackedDecimal,
    /// Signed display numeric.
    ZonedDecimal,
    /// Filler.
    Skip,
}

impl From<JsonFieldType> for FieldKind {
    fn from(value: JsonFieldType) -> Self {
        match value {
            JsonFieldType::String => Self::Text,
            JsonFieldType::Integer => Self::Integer,
            JsonFieldType::UnsignedInteger => Self::UnsignedInteger,
            JsonFieldType::PackedDecimal => Self::PackedDecimal,
            JsonFieldType::ZonedDecimal => Self::ZonedDecimal,
            JsonFieldType::Skip => Self::Skip,
        }
    }
}

/// Docling's `EbcdicField`, as it appears in a serialized layout.
///
/// Unknown keys are rejected. Every key here but `name` and `size` has a
/// default, so a misspelled `scael` or `typ` would otherwise load as scale 0
/// or character data, and every amount would come back a hundred times too
/// large or as text with nothing to say why.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct JsonField {
    /// Column name.
    name: String,
    /// Width in bytes.
    size: u32,
    /// Storage type; absent means character data.
    #[serde(default)]
    r#type: JsonFieldType,
    /// Implied decimal digits.
    #[serde(default)]
    scale: u32,
    /// Sign position. Not part of Docling's model, whose zoned fields all have
    /// the trailing overpunch.
    #[serde(default)]
    sign: Option<Sign>,
    /// Byte offset. Not part of Docling's model; accepted as the same optional
    /// cross-check the protobuf form offers.
    #[serde(default)]
    offset: Option<u32>,
    /// Picture clause. Not part of Docling's model; carried for diagnostics
    /// when a producer supplies one.
    #[serde(default)]
    picture: Option<String>,
}

impl From<JsonField> for RawField {
    fn from(field: JsonField) -> Self {
        Self {
            name: field.name,
            size: field.size,
            kind: field.r#type.into(),
            scale: field.scale,
            sign: field.sign,
            picture: field.picture.unwrap_or_default(),
            offset: field.offset,
            // Same flat shape as the protobuf form.
            declaration: Declaration::default(),
        }
    }
}

/// Docling's `EbcdicRecordLayout`. Unknown keys are rejected, as for a field.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct JsonRecord {
    /// Fields in physical record order.
    fields: Vec<JsonField>,
    /// Schema name.
    #[serde(default)]
    name: Option<String>,
    /// Record-type selector.
    #[serde(default)]
    selector: Option<String>,
}

/// Docling's `EbcdicLayout`. Unknown keys are rejected, as for a field.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct JsonLayout {
    /// Record schemas.
    records: Vec<JsonRecord>,
    /// Free-text description.
    #[serde(default)]
    description: String,
    /// Leading bytes to skip.
    #[serde(default)]
    header_size: u32,
    /// Trailing bytes to skip.
    #[serde(default)]
    footer_size: u32,
    /// Record-length prefix field.
    #[serde(default)]
    record_length_field: Option<JsonField>,
    /// Record-type prefix field.
    #[serde(default)]
    record_type_field: Option<JsonField>,
}

/// Parse Docling's JSON layout shape.
fn from_json(bytes: &[u8]) -> Result<RawLayout, ParseError> {
    let parsed: JsonLayout = serde_json::from_slice(bytes).map_err(|err| {
        ParseError::invalid(format!("layout_json is not a Docling EbcdicLayout: {err}"))
    })?;
    Ok(RawLayout {
        records: parsed
            .records
            .into_iter()
            .map(|record| RawRecord {
                name: record.name.unwrap_or_default(),
                fields: record.fields.into_iter().map(RawField::from).collect(),
                selector: record.selector,
                group_conditions: Vec::new(),
            })
            .collect(),
        description: parsed.description,
        header_size: parsed.header_size,
        footer_size: parsed.footer_size,
        record_length_field: parsed.record_length_field.map(RawField::from),
        record_type_field: parsed.record_type_field.map(RawField::from),
    })
}

/// Check the widths a decoder can actually handle.
fn check_width(field: &RawField, context: &str) -> Result<(), ParseError> {
    let limit = match field.kind {
        FieldKind::PackedDecimal => MAX_PACKED_BYTES,
        FieldKind::ZonedDecimal => MAX_ZONED_BYTES + sign_width(field),
        FieldKind::Integer | FieldKind::UnsignedInteger => MAX_BINARY_BYTES,
        FieldKind::Text | FieldKind::Skip => MAX_RECORD_BYTES,
    };
    if field.size > limit {
        return Err(ParseError::unsupported(format!(
            "{context} field {:?} is {} bytes; this build decodes at most {limit}",
            field.name, field.size
        )));
    }
    Ok(())
}

/// Bytes of a field that hold its sign and no digit.
fn sign_width(field: &RawField) -> u32 {
    field.sign.map_or(0, Sign::width)
}

/// Check that a declared sign is on a field that has one, with room for a digit
/// beside it.
fn check_sign(field: &RawField, context: &str) -> Result<(), ParseError> {
    if field.sign.is_some() && field.kind != FieldKind::ZonedDecimal {
        return Err(ParseError::invalid(format!(
            "{context} field {:?} declares a sign position but is not a zoned decimal, the only \
             type whose sign can be somewhere else",
            field.name
        )));
    }
    if field.size <= sign_width(field) {
        return Err(ParseError::invalid(format!(
            "{context} field {:?} is {} byte wide, which leaves no digit beside its separate sign",
            field.name, field.size
        )));
    }
    Ok(())
}

/// Most digits a binary field can hold: `u128::MAX` has thirty-nine.
const MAX_BINARY_DIGITS: u32 = 39;

/// Check that a field's implied decimal digits are ones it can actually hold.
///
/// The scale is how many zeros a rendered value may be padded with, so an
/// unchecked one lets a one-byte field allocate gigabytes per cell. No field
/// can carry more fractional digits than it has digits at all: a packed field
/// holds two per byte less the sign nibble, a zoned field one per byte that is
/// not a separate sign, and a binary field at most [`MAX_BINARY_DIGITS`].
fn check_scale(field: &RawField, context: &str) -> Result<(), ParseError> {
    // A filler keeps its picture's scale but is never rendered, so the scale
    // allocates nothing; `05 FILLER PIC S9(3)V99 COMP-3` is ordinary.
    if field.scale == 0 || field.kind == FieldKind::Skip {
        return Ok(());
    }
    if !field.kind.is_numeric() {
        return Err(ParseError::invalid(format!(
            "{context} field {:?} has scale {} but is not a numeric field",
            field.name, field.scale
        )));
    }
    let digits = match field.kind {
        FieldKind::PackedDecimal => field.size.saturating_mul(2).saturating_sub(1),
        FieldKind::ZonedDecimal => field.size - sign_width(field),
        _ => MAX_BINARY_DIGITS,
    };
    if field.scale > digits {
        return Err(ParseError::invalid(format!(
            "{context} field {:?} has scale {} but holds at most {digits} digits",
            field.name, field.scale
        )));
    }
    Ok(())
}

/// Validate a prefix field: it is read ahead of every record, so it has to be
/// something a length or a selector can be made of.
fn prefix_field(raw: RawField, role: &str) -> Result<Field, ParseError> {
    if raw.size == 0 {
        return Err(ParseError::invalid(format!(
            "the {role} field must be at least one byte"
        )));
    }
    if raw.kind == FieldKind::Skip {
        return Err(ParseError::invalid(format!(
            "the {role} field cannot be a filler: its value is what it is there for"
        )));
    }
    check_width(&raw, role)?;
    check_sign(&raw, role)?;
    check_scale(&raw, role)?;
    let name = if raw.name.is_empty() {
        role.to_string()
    } else {
        raw.name
    };
    Ok(Field {
        offset: 0,
        size: raw.size,
        kind: raw.kind,
        scale: raw.scale,
        sign: raw.sign,
        picture: raw.picture,
        declaration: Declaration {
            path: name.clone(),
            ..raw.declaration
        },
        name,
    })
}

/// Turn a raw layout into a validated one, or say exactly why it cannot be.
#[allow(clippy::too_many_lines)]
fn validate(raw: RawLayout, source: pb::LayoutSource) -> Result<Layout, ParseError> {
    if raw.records.is_empty() {
        return Err(ParseError::invalid(
            "a layout needs at least one record schema",
        ));
    }
    if raw.footer_size > MAX_FOOTER_BYTES {
        return Err(ParseError::unsupported(format!(
            "footer_size {} exceeds the {MAX_FOOTER_BYTES}-byte limit; footer bytes are held \
             in memory for the whole parse",
            raw.footer_size
        )));
    }

    let record_length_field = raw
        .record_length_field
        .map(|field| prefix_field(field, "record_length"))
        .transpose()?;
    if let Some(field) = record_length_field.as_ref()
        && field.scale != 0
    {
        return Err(ParseError::invalid(
            "the record_length field must have scale 0: a record cannot be a fraction of a byte \
             long",
        ));
    }
    let mut record_type_field = raw
        .record_type_field
        .map(|field| prefix_field(field, "record_type"))
        .transpose()?;
    let prefix_size = record_length_field.as_ref().map_or(0, |field| field.size)
        + record_type_field.as_ref().map_or(0, |field| field.size);
    // The type field sits after the length field, so its offset within the
    // prefix is whatever the length field occupies.
    if let Some(field) = record_type_field.as_mut() {
        field.offset = record_length_field.as_ref().map_or(0, |length| length.size);
    }

    if raw.records.len() > 1 && record_type_field.is_none() {
        return Err(ParseError::invalid(
            "a layout with more than one record schema needs a record_type_field to choose \
             between them",
        ));
    }

    let declared: usize = raw.records.iter().map(|record| record.fields.len()).sum();
    if declared > MAX_LAYOUT_FIELDS {
        return Err(ParseError::unsupported(format!(
            "the layout declares {declared} fields; this build accepts at most \
             {MAX_LAYOUT_FIELDS}"
        )));
    }

    let mut names = BTreeSet::new();
    let mut selectors = BTreeSet::new();
    let mut records = Vec::with_capacity(raw.records.len());
    for (index, raw_record) in raw.records.into_iter().enumerate() {
        let name = if raw_record.name.is_empty() {
            DEFAULT_RECORD_NAME.to_string()
        } else {
            raw_record.name
        };
        if !names.insert(name.clone()) {
            return Err(ParseError::invalid(format!(
                "two record schemas are both named {name:?}; schema names identify the rows they \
                 produce and must be unique"
            )));
        }
        if record_type_field.is_some() {
            let Some(selector) = raw_record.selector.clone() else {
                return Err(ParseError::invalid(format!(
                    "record schema {name:?} needs a selector: the layout has a record_type_field \
                     and every schema must say which value picks it"
                )));
            };
            if !selectors.insert(selector.clone()) {
                return Err(ParseError::invalid(format!(
                    "record selector {selector:?} matches two schemas; a record must resolve to \
                     exactly one layout"
                )));
            }
        }
        if raw_record.fields.is_empty() {
            return Err(ParseError::invalid(format!(
                "record schema {name:?} has no fields"
            )));
        }

        let mut cursor: u32 = 0;
        let mut fields = Vec::with_capacity(raw_record.fields.len());
        let mut field_names = BTreeSet::new();
        for raw_field in raw_record.fields {
            if raw_field.size == 0 {
                return Err(ParseError::invalid(format!(
                    "field {:?} of record {name:?} has zero width",
                    raw_field.name
                )));
            }
            check_width(&raw_field, &format!("record {name:?}"))?;
            check_sign(&raw_field, &format!("record {name:?}"))?;
            let offset = match raw_field.offset {
                None => cursor,
                Some(declared) if declared >= cursor => declared,
                Some(declared) => {
                    return Err(ParseError::invalid(format!(
                        "field {:?} of record {name:?} declares offset {declared} but the fields \
                         before it already reach {cursor}; fields may not overlap",
                        raw_field.name
                    )));
                }
            };
            cursor = offset.checked_add(raw_field.size).ok_or_else(|| {
                ParseError::invalid(format!("record {name:?} overflows a 32-bit record length"))
            })?;
            if cursor > MAX_RECORD_BYTES {
                return Err(ParseError::unsupported(format!(
                    "record {name:?} is at least {cursor} bytes; this build decodes records up \
                     to {MAX_RECORD_BYTES} bytes"
                )));
            }
            if raw_field.kind != FieldKind::Skip && !field_names.insert(raw_field.name.clone()) {
                return Err(ParseError::invalid(format!(
                    "record {name:?} has two fields named {:?}; cells are addressed by name, so \
                     qualify one of them or mark it as a filler",
                    raw_field.name
                )));
            }
            if raw_field.kind != FieldKind::Skip && raw_field.name.is_empty() {
                return Err(ParseError::invalid(format!(
                    "a field of record {name:?} has no name; only fillers may be anonymous"
                )));
            }
            check_scale(&raw_field, &format!("record {name:?}"))?;
            // A flat layout form declares no path, so the field name is the
            // whole of it: a consumer reads `path` without asking which form
            // the layout arrived in.
            let mut declaration = raw_field.declaration;
            if declaration.path.is_empty() {
                declaration.path.clone_from(&raw_field.name);
            }
            fields.push(Field {
                name: raw_field.name,
                offset,
                size: raw_field.size,
                kind: raw_field.kind,
                scale: raw_field.scale,
                sign: raw_field.sign,
                picture: raw_field.picture,
                declaration,
            });
        }
        debug_assert!(!fields.is_empty(), "checked above");
        let _ = index;
        records.push(RecordLayout {
            name,
            fields,
            size: cursor,
            selector: raw_record.selector,
            group_conditions: raw_record.group_conditions,
        });
    }

    Ok(Layout {
        records,
        description: raw.description,
        header_size: raw.header_size,
        footer_size: raw.footer_size,
        record_length_field,
        record_type_field,
        prefix_size,
        source,
    })
}

#[cfg(test)]
mod tests;
