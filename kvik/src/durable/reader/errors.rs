//! The errors of a durable reader: from the log reader's, and copies of one that several calls report.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use kvik_log::reader::ReaderError;

use crate::error::{OpenError, QueryError};

pub(crate) fn open_error(dir: &Path, e: ReaderError) -> OpenError {
    match e {
        ReaderError::Store(e) => crate::durable::store_error(dir, e),
        ReaderError::MarkUnreadable => OpenError::MarkUnreadable,
        ReaderError::Unsupported { path, error } => OpenError::unsupported(path, &error),
        ReaderError::Manifest(kvik_log::manifest::ManifestError::Unsupported(error)) => {
            OpenError::unsupported(dir.join(kvik_log::store::MANIFEST), &error)
        }
        ReaderError::Io { path, source } => OpenError::Io { path, source },
        // Restored between the reads of an open: the next open reads its record.
        ReaderError::OtherGeneration { .. } => OpenError::MarkUnreadable,
        other => OpenError::Corrupt {
            file: PathBuf::from(format!("{}: {other}", dir.display())),
        },
    }
}

/// A copy of an error that several calls report: the error of a refresh one call led and others followed.
pub(crate) fn copy(e: &QueryError) -> QueryError {
    use QueryError as Q;
    match e {
        Q::UnknownSeries => Q::UnknownSeries,
        Q::DetailNotLocal { local_from } => Q::DetailNotLocal {
            local_from: *local_from,
        },
        Q::AggregateRefused { reason } => Q::AggregateRefused {
            reason: reason.clone(),
        },
        Q::UnknownZone => Q::UnknownZone,
        Q::NotAvailable { reason } => Q::NotAvailable {
            reason: reason.clone(),
        },
        Q::LostRange { id } => Q::LostRange { id: *id },
        Q::MarkUnreadable => Q::MarkUnreadable,
        Q::NotLive { shape, how } => Q::NotLive { shape, how },
        Q::WindowTooLarge { readings, bytes } => Q::WindowTooLarge {
            readings: *readings,
            bytes: *bytes,
        },
        Q::UnsupportedFormat {
            file,
            found,
            supported,
            offset,
            detail,
        } => Q::UnsupportedFormat {
            file: file.clone(),
            found: *found,
            supported: *supported,
            offset: *offset,
            detail: detail.clone(),
        },
        Q::Misnamed { file, detail } => Q::Misnamed {
            file: file.clone(),
            detail: detail.clone(),
        },
        Q::Corrupt { file } => Q::Corrupt { file: file.clone() },
        Q::Io { path, source } => Q::Io {
            path: path.clone(),
            source: match source.raw_os_error() {
                Some(code) => std::io::Error::from_raw_os_error(code),
                None => std::io::Error::new(source.kind(), source.to_string()),
            },
        },
        Q::Invalid { reason } => Q::Invalid {
            reason: reason.clone(),
        },
        Q::Closed => Q::Closed,
        Q::CutExpired => Q::CutExpired,
        Q::Busy {
            running,
            retry_after,
        } => Q::Busy {
            running: *running,
            retry_after: *retry_after,
        },
        Q::DirectoryUnavailable { through, bytes } => Q::DirectoryUnavailable {
            through: *through,
            bytes: *bytes,
        },
        Q::TooLarge { facts } => Q::TooLarge { facts: *facts },
        Q::Idle => Q::Idle,
        Q::UnknownPoint => Q::UnknownPoint,
    }
}

pub(super) fn unshare(e: Arc<QueryError>) -> QueryError {
    Arc::try_unwrap(e).unwrap_or_else(|e| copy(&e))
}

pub(crate) fn query_error(dir: &Path, e: ReaderError) -> QueryError {
    match e {
        ReaderError::MarkUnreadable => QueryError::MarkUnreadable,
        ReaderError::Unsupported { path, error } => QueryError::unsupported(path, &error),
        ReaderError::Store(kvik_log::store::StoreError::Unsupported { file, error }) => {
            QueryError::unsupported(dir.join(file), &error)
        }
        ReaderError::Store(
            ref e @ kvik_log::store::StoreError::SegmentMisnamed { ref file, .. },
        ) => QueryError::Misnamed {
            file: dir.join(kvik_log::store::LOG_DIR).join(file),
            detail: e.to_string(),
        },
        ReaderError::Content { path, .. } | ReaderError::TooLong { path, .. } => {
            QueryError::Corrupt { file: path }
        }
        ReaderError::Manifest(kvik_log::manifest::ManifestError::Unsupported(error)) => {
            QueryError::unsupported(dir.join(kvik_log::store::MANIFEST), &error)
        }
        ReaderError::Io { path, source } => QueryError::Io { path, source },
        // The next refresh takes the restored store ([`super::adopt`]).
        ReaderError::CutEnded(_) | ReaderError::Unsettled | ReaderError::OtherGeneration { .. } => {
            QueryError::CutExpired
        }
        ReaderError::Uncovered { through, bytes } => QueryError::DirectoryUnavailable {
            through: through.map(crate::durable::index::pos),
            bytes,
        },
        ReaderError::Released { file_id, .. } => QueryError::NotAvailable {
            reason: format!("segment {file_id} was released"),
        },
        ReaderError::SegmentMissing { file_id } => QueryError::NotAvailable {
            reason: format!("segment {file_id} is missing"),
        },
        other => QueryError::Corrupt {
            file: PathBuf::from(format!("{}: {other}", dir.display())),
        },
    }
}

/// [`query_error`] for a call under a view at `epoch`: `Released` under a view older than its record is
/// `CutExpired` (reader cuts 3.5, Q-7090).
pub(crate) fn query_error_at(dir: &Path, e: ReaderError, epoch: u64) -> QueryError {
    match e {
        ReaderError::Released { record, .. } if epoch < record => QueryError::CutExpired,
        e => query_error(dir, e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn released(record: u64) -> ReaderError {
        ReaderError::Released {
            file_id: 1,
            through: Some(kvik_log::writer::Position {
                generation: 0,
                sequence: 4,
            }),
            record,
        }
    }

    #[test]
    fn released_is_cut_expired_only_under_a_view_older_than_its_record() {
        let dir = Path::new("store");
        assert!(matches!(
            query_error_at(dir, released(7), 6),
            QueryError::CutExpired
        ));
        assert!(matches!(
            query_error_at(dir, released(7), 7),
            QueryError::NotAvailable { .. }
        ));
        assert!(matches!(
            query_error_at(dir, released(7), 8),
            QueryError::NotAvailable { .. }
        ));
    }
    #[test]
    fn a_misnamed_segment_keeps_its_file_and_detail_through_the_query_error_and_its_copies() {
        let e = ReaderError::Store(kvik_log::store::StoreError::SegmentMisnamed {
            file: "a.kvl".into(),
            detail: "file_id is 2 in the header, 1 in the name".into(),
        });
        let e = query_error(Path::new("store"), e);
        for e in [copy(&e), e] {
            let QueryError::Misnamed { file, detail } = &e else {
                panic!("{e:?}");
            };
            assert_eq!(*file, Path::new("store").join("log").join("a.kvl"));
            assert!(detail.contains("file_id is 2 in the header, 1 in the name"));
        }
    }
}
