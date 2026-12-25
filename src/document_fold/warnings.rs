// SPDX-License-Identifier: Apache-2.0

//! The trailer's warnings as the Document's own.
//!
//! A Document is kept and read long after the stream it came from is over, so
//! what is missing from it has to be written in it: a parse that `max_records`
//! cut short, an input that ended inside a record, a table past the fold's cap.

use crate::proto::document::v1 as doc;
use crate::proto::v1 as pb;

use super::DocumentFold;

impl DocumentFold {
    /// Warnings for every schema whose rows did not all fit.
    ///
    /// Call before [`take`](DocumentFold::take) and merge the result into the trailer:
    /// a cap that shortens a table without saying so is the silent-truncation
    /// failure this whole channel exists to avoid.
    #[must_use]
    pub fn truncation_warnings(&self) -> Vec<pb::ParseWarning> {
        self.tables
            .iter()
            .filter(|state| state.dropped > 0)
            .map(|state| pb::ParseWarning {
                code: pb::WarningCode::DocumentRowsTruncated as i32,
                message: format!(
                    "record schema {:?} produced {} rows past the Document fold cap ({} rows \
                     per schema, about {} bytes per Document); its table holds the first {} and \
                     {} were dropped. Every row was sent as a `record` event, so re-run with a \
                     smaller max_records for a whole Document.",
                    state.name,
                    state.dropped,
                    self.row_cap,
                    self.byte_cap,
                    state.rows,
                    state.dropped
                ),
                byte_offset: state.first_dropped_offset,
            })
            .collect()
    }

    /// Rows left out of the Document so far because it was full.
    #[must_use]
    pub fn rows_dropped(&self) -> u64 {
        self.tables.iter().map(|state| state.dropped).sum()
    }
}

/// `status`'s warnings, in its order, each raised by `source`.
///
/// `tables` are the document's finished tables. A warning about dropped rows
/// names its table: the fold raises one per shortened table, in table order.
pub(super) fn collector_warnings(
    status: &pb::ParseStatus,
    source: &doc::CollectorSource,
    tables: &[doc::TableItem],
) -> Vec<doc::CollectorWarning> {
    let mut shortened = tables.iter().filter(|table| {
        table
            .data
            .as_ref()
            .and_then(|data| data.record_layout.as_ref())
            .is_some_and(|layout| layout.rows_truncated() > 0)
    });
    status
        .warnings
        .iter()
        .map(|warning| {
            let mut out = doc::CollectorWarning {
                source: Some(source.clone()),
                message: warning.message.clone(),
                ..Default::default()
            };
            let code = match warning.code() {
                pb::WarningCode::DocumentRowsTruncated => {
                    out.item_ref = shortened.next().map(|table| table.self_ref.clone());
                    doc::WarningCode::SourceContentTruncated
                }
                pb::WarningCode::MaxRecordsReached => {
                    keep_and_total(&mut out, status);
                    doc::WarningCode::SourceContentTruncated
                }
                pb::WarningCode::TrailingPartialRecord => {
                    keep_and_total(&mut out, status);
                    doc::WarningCode::SourceInputIncomplete
                }
                pb::WarningCode::InputShorterThanBoundaries => {
                    doc::WarningCode::SourceInputIncomplete
                }
                pb::WarningCode::Unspecified => doc::WarningCode::Unspecified,
            };
            out.set_code(code);
            out
        })
        .collect()
}

/// How far into the input the records in the document reach, and how long the
/// input is.
const fn keep_and_total(warning: &mut doc::CollectorWarning, status: &pb::ParseStatus) {
    warning.bytes_kept = Some(status.bytes_consumed);
    warning.bytes_total = Some(status.bytes_received);
}
