// SPDX-License-Identifier: Apache-2.0

//! The JSON form of a layout: Docling's `EbcdicLayout` as pydantic writes it.

use serde::Deserialize;

use super::{Declaration, FieldKind, RawField, RawLayout, RawRecord, Sign};
use crate::error::ParseError;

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
pub(super) fn from_json(bytes: &[u8]) -> Result<RawLayout, ParseError> {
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
