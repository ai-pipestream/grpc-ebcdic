// SPDX-License-Identifier: Apache-2.0

//! The trailer's warnings as the Document's own.
//!
//! A Document is kept and read long after the stream it came from is over, so
//! what is missing from it has to be written in it: a parse that `max_records`
//! cut short, an input that ended inside a record, a table past the fold's cap.

use crate::proto::document::v1 as doc;
use crate::proto::v1 as pb;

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
