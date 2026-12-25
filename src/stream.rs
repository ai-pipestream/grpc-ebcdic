// SPDX-License-Identifier: Apache-2.0

//! The incremental record walker.
//!
//! This is where "the live stream is the product" is actually implemented, and
//! it is a state machine rather than a loop over a buffer so that it can be
//! true: [`RecordStream::push`] appends whatever bytes have arrived and
//! [`RecordStream::next_record`] hands back one record at a time, as soon as
//! that record's last byte is present and never later. The caller awaits the
//! send of each row before asking for the next, so a slow consumer applies
//! backpressure to the parse instead of building a queue.
//!
//! Nothing here is async and nothing here touches the network, which is what
//! makes the streaming contract testable without a socket.

use std::collections::BTreeMap;

use crate::codec::Codec;
use crate::decode::{
    FieldValue, decode_binary, decode_packed, decode_text, decode_zoned, is_blank, render_decimal,
};
use crate::error::ParseError;
use crate::layout::{Field, FieldKind, Framing, Layout, RecordLayout};
use crate::proto::v1 as pb;
use framing::{Blocks, DESCRIPTOR_BYTES, Next};

mod framing;

/// Decoder settings that do not come from the layout.
#[derive(Debug, Clone, Copy)]
pub struct DecodeOptions {
    /// Code page character data is decoded with.
    pub codec: Codec,
    /// Whether to drop Unicode control characters from character data.
    pub strip_control_characters: bool,
    /// Stop after this many records; zero reads them all.
    pub max_records: u64,
    /// Fail the stream on a trailing partial record instead of warning.
    pub abort_on_error: bool,
}

/// An incremental walk over an EBCDIC byte stream.
pub struct RecordStream {
    /// The validated layout.
    layout: Layout,
    /// Decoder settings.
    options: DecodeOptions,
    /// Bytes received, of which everything from `start` on is not yet
    /// consumed.
    buffer: Vec<u8>,
    /// Index of the first unconsumed byte in `buffer`. Consuming a record
    /// only moves this cursor; the consumed prefix is dropped once per
    /// [`Self::push`], so a chunk of many short records is not memmoved once
    /// per record.
    start: usize,
    /// Absolute offset of `buffer[start]` within the input.
    buffer_base: u64,
    /// Total bytes received so far.
    received: u64,
    /// Header bytes still to skip.
    header_left: u64,
    /// The current block of a file whose records come in blocks.
    blocks: Blocks,
    /// Records emitted so far.
    records_kept: u64,
    /// Bytes of kept records that lay past the end of their schema.
    undecoded_bytes: u64,
    /// Records kept that had any such bytes.
    records_with_undecoded_bytes: u64,
    /// Rows emitted per schema name.
    rows_per_type: BTreeMap<String, u64>,
    /// Whether `max_records` has been reached. More input may still follow.
    limit_reached: bool,
    /// Whether the client's half of the stream has ended.
    input_finished: bool,
}

impl RecordStream {
    /// Start a walk over a validated layout.
    #[must_use]
    pub fn new(layout: Layout, options: DecodeOptions) -> Self {
        let rows_per_type = layout
            .records
            .iter()
            .map(|record| (record.name.clone(), 0))
            .collect();
        let header_left = u64::from(layout.header_size);
        Self {
            layout,
            options,
            buffer: Vec::new(),
            start: 0,
            buffer_base: 0,
            received: 0,
            header_left,
            blocks: Blocks::default(),
            records_kept: 0,
            undecoded_bytes: 0,
            records_with_undecoded_bytes: 0,
            rows_per_type,
            limit_reached: false,
            input_finished: false,
        }
    }

    /// Append a chunk of input.
    ///
    /// Once `max_records` has been reached the bytes are only counted: the
    /// parse is over, and holding the rest of a ten-gigabyte extract to report
    /// a byte count would be absurd. `buffer_base` stays where decoding ended.
    pub fn push(&mut self, chunk: &[u8]) {
        self.received += chunk.len() as u64;
        if self.limit_reached {
            self.buffer.clear();
            self.start = 0;
            return;
        }
        // One compaction per chunk rather than one per record.
        self.buffer.drain(..self.start);
        self.start = 0;
        self.buffer.extend_from_slice(chunk);
    }

    /// Note that the client will send no more bytes.
    pub const fn finish_input(&mut self) {
        self.input_finished = true;
    }

    /// Total bytes received so far.
    #[must_use]
    pub const fn received(&self) -> u64 {
        self.received
    }

    /// The absolute offset one past the last byte that is certainly *not* part
    /// of the trailing footer.
    ///
    /// Correct at every point in the stream, not only at the end: the footer is
    /// the last `footer_size` bytes of the input, so any byte more than
    /// `footer_size` from the high-water mark is definitely data. That is what
    /// lets a layout with a footer still stream instead of buffering the file.
    fn decodable_end(&self) -> u64 {
        self.received
            .saturating_sub(u64::from(self.layout.footer_size))
    }

    /// Bytes available for decoding right now, starting at `buffer_base`.
    fn available(&self) -> usize {
        let end = self.decodable_end().saturating_sub(self.buffer_base);
        // The buffer never holds more than what has been received, so the
        // clamp only matters while the footer reserve is still filling.
        usize::try_from(end)
            .unwrap_or(usize::MAX)
            .min(self.pending().len())
    }

    /// The unconsumed bytes, starting at `buffer_base`.
    fn pending(&self) -> &[u8] {
        &self.buffer[self.start..]
    }

    /// Mark `count` bytes at the front of the unconsumed input as consumed.
    fn consume(&mut self, count: usize) {
        self.start += count;
        self.buffer_base += count as u64;
    }

    /// Decode the next record, if all of its bytes have arrived.
    ///
    /// Returns `Ok(None)` when more input is needed, when the input is over, or
    /// when `max_records` has been reached. Call it in a loop after every
    /// [`Self::push`] until it yields `None`.
    ///
    /// # Errors
    ///
    /// [`ParseError::Invalid`] for an undecodable field, a record type no
    /// schema claims, a record length shorter than its own prefix, or a
    /// descriptor word that is not one; [`ParseError::Unsupported`] for a
    /// segment of a spanned record.
    pub fn next_record(&mut self) -> Result<Option<pb::RecordRow>, ParseError> {
        if self.limit_reached {
            return Ok(None);
        }
        if self.header_left > 0 {
            let available = self.available() as u64;
            let skip = self.header_left.min(available);
            self.consume(usize::try_from(skip).unwrap_or(usize::MAX));
            self.header_left -= skip;
            if self.header_left > 0 {
                return Ok(None);
            }
        }

        let blocked = self.layout.framing == Framing::BlockAndRecord;
        if blocked && !self.find_record_in_block()? {
            return Ok(None);
        }
        let prefix_size = self.layout.prefix_size as usize;
        if blocked {
            self.blocks.check_prefix(prefix_size, self.buffer_base)?;
        }
        if self.available() < prefix_size {
            return Ok(None);
        }
        // An input that ends exactly on a record boundary has nothing left,
        // and a zero-length prefix must not be mistaken for one more record.
        if prefix_size == 0 && self.available() == 0 {
            return Ok(None);
        }

        let (record_index, body_size) = self.read_prefix()?;
        let total = prefix_size + body_size;
        if blocked {
            self.blocks.check_record(total, self.buffer_base)?;
        }
        if self.available() < total {
            return Ok(None);
        }

        let byte_offset = self.buffer_base;
        // Borrowed, not cloned: a layout at the field cap with its conditions
        // is megabytes, and copying it once per record made the cost of a
        // record proportional to the layout instead of to its bytes.
        let record = &self.layout.records[record_index];
        let body = &self.pending()[prefix_size..total];
        let cells = decode_cells(record, body, &self.options)?;
        // A length prefix may declare more bytes than the schema describes.
        // They are stepped over, and counted, so a layout that is missing
        // trailing fields does not look like one that covered the record.
        let undecoded_bytes = (body_size as u64).saturating_sub(u64::from(record.size));
        let record_type = record.name.clone();
        let row_index = self
            .rows_per_type
            .get(&record_type)
            .copied()
            .unwrap_or_default();
        let row = pb::RecordRow {
            record_type: record_type.clone(),
            row_index,
            record_index: self.records_kept,
            byte_offset,
            // The walk knows exactly how many bytes this record cost, prefix
            // included, and it is the only place that does: for a
            // length-prefixed record the schema alone cannot say.
            byte_length: total as u64,
            cells,
            undecoded_bytes,
        };
        self.consume(total);
        if blocked {
            self.blocks.read_record(total);
        }
        self.records_kept += 1;
        if undecoded_bytes > 0 {
            self.undecoded_bytes += undecoded_bytes;
            self.records_with_undecoded_bytes += 1;
        }
        *self.rows_per_type.entry(record_type).or_default() += 1;
        if self.options.max_records != 0 && self.records_kept >= self.options.max_records {
            self.limit_reached = true;
            self.buffer.clear();
            self.start = 0;
        }
        Ok(Some(row))
    }

    /// Step over block descriptor words and padding to the next record of a
    /// blocked file. False when more input is needed first.
    fn find_record_in_block(&mut self) -> Result<bool, ParseError> {
        loop {
            let pending = &self.buffer[self.start..][..self.available()];
            match self.blocks.next(pending, self.buffer_base)? {
                Next::Record => return Ok(true),
                Next::Skip(count) => self.consume(count),
                Next::Wait => return Ok(false),
            }
        }
    }

    /// Read the record prefix and resolve the schema, as its position in the
    /// layout, plus the body length.
    ///
    /// Does not consume: the caller may still be short of the body, in which
    /// case the prefix has to be re-read after the next chunk.
    fn read_prefix(&self) -> Result<(usize, usize), ParseError> {
        let mut cursor = 0usize;
        let mut declared_length: Option<i128> = None;
        if self.layout.framing != Framing::None
            && let Some(word) = self.pending().first_chunk::<DESCRIPTOR_BYTES>()
        {
            declared_length = Some(framing::record_length(*word, self.buffer_base)? as i128);
            cursor += DESCRIPTOR_BYTES;
        }
        if let Some(field) = self.layout.record_length_field.as_ref() {
            let bytes = &self.pending()[cursor..cursor + field.size as usize];
            let value = self.decode_prefix_field(field, bytes)?;
            declared_length = Some(match value {
                FieldValue::Number { unscaled, .. } => unscaled,
                FieldValue::Text(text) => text.trim().parse::<i128>().map_err(|_| {
                    ParseError::invalid(format!(
                        "record length field {:?} holds {text:?} at byte {}, which is not a number",
                        field.name, self.buffer_base
                    ))
                })?,
            });
            cursor += field.size as usize;
        }
        let mut record_type: Option<String> = None;
        if let Some(field) = self.layout.record_type_field.as_ref() {
            let bytes = &self.pending()[cursor..cursor + field.size as usize];
            record_type = Some(self.decode_prefix_field(field, bytes)?.to_display_string());
        }

        let Some(record_index) = self.layout.select_index(record_type.as_deref()) else {
            return Err(ParseError::invalid(format!(
                "no record schema has selector {:?} (record at byte {})",
                record_type.unwrap_or_default(),
                self.buffer_base
            )));
        };
        let record = &self.layout.records[record_index];

        let body_size = match declared_length {
            None => i128::from(record.size),
            Some(length) => length - i128::from(self.layout.prefix_size),
        };
        if body_size < 0 {
            return Err(ParseError::invalid(format!(
                "record at byte {} declares length {}, shorter than its own {}-byte prefix",
                self.buffer_base,
                declared_length.unwrap_or_default(),
                self.layout.prefix_size
            )));
        }
        let body_size = usize::try_from(body_size).map_err(|_| {
            ParseError::invalid(format!(
                "record at byte {} declares an unusable length {body_size}",
                self.buffer_base
            ))
        })?;
        if body_size > crate::layout::MAX_RECORD_BYTES as usize {
            return Err(ParseError::unsupported(format!(
                "record at byte {} declares a {body_size}-byte body; this build decodes records \
                 up to {} bytes",
                self.buffer_base,
                crate::layout::MAX_RECORD_BYTES
            )));
        }
        Ok((record_index, body_size))
    }

    /// Decode a field of the record prefix; an error says which one it was.
    fn decode_prefix_field(&self, field: &Field, bytes: &[u8]) -> Result<FieldValue, ParseError> {
        decode_field(field, bytes, &self.options).map_err(|err| match err {
            ParseError::Invalid(message) => ParseError::Invalid(format!(
                "prefix field {:?} of the record at byte {}: {message}",
                field.name, self.buffer_base
            )),
            other => other,
        })
    }

    /// Build the trailer once the input is over and no record is left.
    ///
    /// # Errors
    ///
    /// [`ParseError::Invalid`] when `abort_on_error` is set and the input did
    /// not divide evenly into records.
    pub fn status(&self) -> Result<pb::ParseStatus, ParseError> {
        debug_assert!(
            self.input_finished,
            "the trailer is only meaningful after the input ends"
        );
        let leftover = self.decodable_end().saturating_sub(self.buffer_base);
        let truncated = self.limit_reached && leftover > 0;
        let mut warnings = Vec::new();

        if self.received < u64::from(self.layout.header_size) + u64::from(self.layout.footer_size) {
            warnings.push(pb::ParseWarning {
                code: pb::WarningCode::InputShorterThanBoundaries as i32,
                message: format!(
                    "the input is {} bytes, shorter than the {}-byte header plus {}-byte footer \
                     the layout declares",
                    self.received, self.layout.header_size, self.layout.footer_size
                ),
                byte_offset: self.received,
            });
        } else if truncated {
            warnings.push(pb::ParseWarning {
                code: pb::WarningCode::MaxRecordsReached as i32,
                message: format!(
                    "stopped after {} records; {leftover} bytes of input were not decoded",
                    self.records_kept
                ),
                byte_offset: self.buffer_base,
            });
        } else if leftover > 0 || (self.blocks.left() > 0 && !self.limit_reached) {
            let message = if leftover > 0 {
                format!(
                    "the input ends inside a record: {leftover} bytes after the last whole record \
                     at byte {}",
                    self.buffer_base
                )
            } else {
                format!(
                    "the input ends inside a block: {} of the block's bytes are missing at byte {}",
                    self.blocks.left(),
                    self.buffer_base
                )
            };
            if self.options.abort_on_error {
                return Err(ParseError::invalid(message));
            }
            warnings.push(pb::ParseWarning {
                code: pb::WarningCode::TrailingPartialRecord as i32,
                message,
                byte_offset: self.buffer_base,
            });
        }

        Ok(pb::ParseStatus {
            records_kept: self.records_kept,
            bytes_received: self.received,
            bytes_consumed: self.buffer_base,
            // Bytes that `max_records` left undecoded are not a remainder.
            trailing_bytes: if truncated { 0 } else { leftover },
            truncated,
            warnings,
            rows_per_record_type: self
                .rows_per_type
                .iter()
                .map(|(k, v)| (k.clone(), *v))
                .collect(),
            undecoded_bytes: self.undecoded_bytes,
            records_with_undecoded_bytes: self.records_with_undecoded_bytes,
        })
    }
}

/// Decode one field's bytes into a value.
fn decode_field(
    field: &Field,
    bytes: &[u8],
    options: &DecodeOptions,
) -> Result<FieldValue, ParseError> {
    let number = |unscaled| {
        Ok(FieldValue::Number {
            unscaled,
            scale: field.scale,
        })
    };
    match field.kind {
        FieldKind::Text => Ok(FieldValue::Text(decode_text(
            options.codec,
            bytes,
            options.strip_control_characters,
        )?)),
        FieldKind::Integer => number(decode_binary(bytes, true)?),
        FieldKind::UnsignedInteger => number(decode_binary(bytes, false)?),
        FieldKind::PackedDecimal => number(decode_packed(bytes)?),
        FieldKind::ZonedDecimal => number(decode_zoned(bytes, field.sign())?),
        FieldKind::Skip => Ok(FieldValue::Text(String::new())),
    }
}

/// Decode every non-filler field of one record body into a wire cell.
fn decode_cells(
    record: &RecordLayout,
    body: &[u8],
    options: &DecodeOptions,
) -> Result<Vec<pb::Cell>, ParseError> {
    let mut cells = Vec::with_capacity(record.fields.len());
    for field in &record.fields {
        let start = field.offset as usize;
        let end = start + field.size as usize;
        let Some(bytes) = body.get(start..end) else {
            // Only reachable with a record whose declared length is shorter
            // than the schema it selected.
            let field = match field.kind {
                FieldKind::Skip => "its filler".to_owned(),
                _ => format!("field {:?}", field.name),
            };
            return Err(ParseError::invalid(format!(
                "record {:?} is {} bytes but {field} needs bytes {start}..{end}",
                record.name,
                body.len(),
            )));
        };
        // Filler is no cell, but a record has to be long enough for it.
        if field.kind == FieldKind::Skip {
            continue;
        }
        let value = decode_field(field, bytes, options).map_err(|err| match err {
            ParseError::Invalid(message) => ParseError::Invalid(format!(
                "field {:?} of record {:?}: {message}",
                field.name, record.name
            )),
            other => other,
        })?;
        cells.push(pb::Cell {
            name: field.name.clone(),
            r#type: field.kind.to_proto() as i32,
            value: Some(to_cell_value(value, field.scale)),
            blank: field.kind == FieldKind::ZonedDecimal && is_blank(bytes),
        });
    }
    Ok(cells)
}

/// Shape a decoded value into the wire cell's oneof.
///
/// A scale of zero yields an `integer` when it fits in 64 bits. Everything else
/// is an exact [`pb::Decimal`], never a float: a `PIC S9(18)V99 COMP-3` has
/// twenty significant digits and an IEEE double has fifteen.
fn to_cell_value(value: FieldValue, scale: u32) -> pb::cell::Value {
    match value {
        FieldValue::Text(text) => pb::cell::Value::Text(text),
        FieldValue::Number { unscaled, scale: _ } if scale == 0 => match i64::try_from(unscaled) {
            Ok(fits) => pb::cell::Value::Integer(fits),
            Err(_) => pb::cell::Value::Decimal(pb::Decimal {
                text: render_decimal(unscaled, 0),
                scale: 0,
                unscaled: None,
            }),
        },
        FieldValue::Number { unscaled, scale } => pb::cell::Value::Decimal(pb::Decimal {
            text: render_decimal(unscaled, scale),
            scale,
            unscaled: i64::try_from(unscaled).ok(),
        }),
    }
}

#[cfg(test)]
mod tests;
