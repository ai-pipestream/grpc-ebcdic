// SPDX-License-Identifier: Apache-2.0

//! Where a table's row came from.

use crate::proto::document::v1 as doc;
use crate::proto::v1 as pb;

/// The record's own extent in the input and its number among all records. A
/// row of a mainframe extract has no page and no box, and this is the location
/// an auditor of one actually asks for.
pub(super) fn provenance(row: &pb::RecordRow) -> doc::ProvenanceItem {
    doc::ProvenanceItem {
        byte_range: Some(doc::ByteSpan {
            start: row.byte_offset,
            end: row.byte_offset.saturating_add(row.byte_length),
        }),
        record_index: Some(row.record_index),
        ..Default::default()
    }
}
