//! Manifests and derived files.

use super::*;

pub(super) fn verify_manifest(
    fs: &dyn Fs,
    store: &Path,
    rel: &str,
    row: &mut VerifyRow,
    summary: &mut StoreSummary,
) {
    let bytes = match kvik_log::manifest::read_path(fs, &store.join(rel)) {
        Ok(b) => b,
        Err(e) => {
            row.fail(
                ResultKind::Error,
                "A.14",
                format!("cannot read MANIFEST: {e}"),
            );
            return;
        }
    };
    let hdr = match check_header(&bytes, hdr_kind::MANIFEST, summary.store_id, None, None) {
        Ok(h) => h,
        Err((clause, detail)) => {
            row.fail(ResultKind::Error, clause, detail);
            return;
        }
    };

    let mut cat = Catalogue::new();
    let mut record_blocks = BTreeMap::new();

    match read_manifest(&bytes, &hdr.store_id) {
        Ok(img) => {
            if let Some(span) = img.corrupt.first() {
                let (clause, detail) = diagnose_raw_block(&bytes, span.offset, "A.14");
                row.fail(ResultKind::Error, clause, detail);
            } else if img.torn {
                // Q-7726: a tear cannot leave a block whose CRC holds; such a last record is an error.
                if check_raw_block(&bytes, img.valid_end).is_ok() {
                    row.fail(
                        ResultKind::Error,
                        "A.14",
                        "last MANIFEST record passes its block CRC but does not decode",
                    );
                } else {
                    row.fail(
                        ResultKind::Warning,
                        "A.14",
                        "MANIFEST ends with a torn trailing record",
                    );
                }
            }

            for p in &img.records {
                if let Err((clause, detail)) = check_raw_block(&bytes, p.offset) {
                    row.fail(ResultKind::Error, clause, detail);
                    break;
                }
                if p.end <= bytes.len() as u64 {
                    record_blocks.insert(
                        p.record.epoch,
                        (p.end, crc32c(&bytes[p.offset as usize..p.end as usize])),
                    );
                }
                match p.record.body.record_type() {
                    record_type::TIER_MOVE => {
                        if let Some(Err(e)) = CopyVerified::from_body(&p.record.body) {
                            let (c, d) = map_record_error(e);
                            row.fail(ResultKind::Error, c, d);
                            break;
                        }
                    }
                    record_type::RESTORE => {
                        if let Some(Err(e)) = PartRecord::from_body(&p.record.body) {
                            let (c, d) = map_record_error(e);
                            row.fail(ResultKind::Error, c, d);
                            break;
                        }
                    }
                    record_type::QUARANTINE => {
                        if let Some(Err(e)) = Quarantine::from_body(&p.record.body) {
                            let (c, d) = map_record_error(e);
                            row.fail(ResultKind::Error, c, d);
                            break;
                        }
                    }
                    _ => {}
                }
                if let Err(e) = cat.apply(&p.record) {
                    row.fail(
                        ResultKind::Error,
                        "A.14",
                        format!("manifest replay error: {e}"),
                    );
                    break;
                }
            }
            if cat.restore_unfinished() {
                row.fail(
                    ResultKind::Error,
                    "A.14",
                    "MANIFEST ends inside a restore record in parts",
                );
            }
        }
        Err(e) => {
            let (clause, detail) = map_manifest_error(e);
            row.fail(ResultKind::Error, clause, detail);
        }
    }

    summary.manifest = Some(ManifestInfo {
        catalogue: cat,
        record_blocks,
        byte_len: bytes.len() as u64,
    });
}

pub(super) fn verify_derived(
    fs: &dyn Fs,
    store: &Path,
    rel: &str,
    fam: Family,
    file_id: u64,
    row: &mut VerifyRow,
    summary: &mut StoreSummary,
) {
    let bytes = match read_file(fs, &store.join(rel), MAX_BLOCK_FILE) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            row.gone = true;
            return;
        }
        Err(e) => {
            row.fail(ResultKind::Error, "A.18", format!("cannot read {rel}: {e}"));
            return;
        }
    };
    let hdr = match check_header(&bytes, fam.kind(), summary.store_id, None, Some(file_id)) {
        Ok(h) => h,
        Err((clause, detail)) => {
            row.fail(ResultKind::Error, clause, detail);
            return;
        }
    };
    if let Err((clause, detail)) = check_raw_block(&bytes, HEADER_LEN as u64) {
        row.fail(ResultKind::Error, clause, detail);
        return;
    }
    match fam {
        Family::Root => match LogDirRoot::decode(&bytes, &hdr.store_id) {
            Ok((frame, root)) => {
                summary
                    .derived_logdir_roots
                    .push((rel.to_owned(), frame, root));
            }
            Err(e) => {
                let (clause, detail) = map_derived_error(e);
                row.fail(ResultKind::Error, clause, detail);
            }
        },
        Family::Group(num) => match LogDirGroup::decode(&bytes, &hdr.store_id) {
            Ok((frame, (group, body_crc))) => {
                if group.number != num {
                    row.fail(
                        ResultKind::Error,
                        "A.18",
                        format!(
                            "group body number {} disagrees with filename ({num})",
                            group.number
                        ),
                    );
                } else {
                    summary
                        .derived_logdir_groups
                        .push((rel.to_owned(), frame, group, body_crc));
                }
            }
            Err(e) => {
                let (clause, detail) = map_derived_error(e);
                row.fail(ResultKind::Error, clause, detail);
            }
        },
        Family::Series => match SeriesDirectory::decode(&bytes, &hdr.store_id) {
            Ok((frame, sd)) => {
                summary.derived_series.push((rel.to_owned(), frame, sd));
            }
            Err(e) => {
                let (clause, detail) = map_derived_error(e);
                row.fail(ResultKind::Error, clause, detail);
            }
        },
        Family::Status => match StatusFile::decode(&bytes, &hdr.store_id) {
            Ok((frame, st)) => {
                summary.derived_status.push((rel.to_owned(), frame, st));
            }
            Err(e) => {
                let (clause, detail) = map_derived_error(e);
                row.fail(ResultKind::Error, clause, detail);
            }
        },
    }
}

pub(super) fn map_manifest_error(e: ManifestReadError) -> (&'static str, String) {
    match e {
        ManifestReadError::Header => ("A.1", "invalid MANIFEST A.1 header".to_owned()),
        ManifestReadError::Unsupported(f) => map_format_error(f, "A.14"),
    }
}

pub(super) fn map_record_error(e: RecordError) -> (&'static str, String) {
    match e {
        RecordError::Unsupported(_) => ("A.3", format!("{NEWER_VERSION} ({e})")),
        RecordError::Invalid(_) => ("A.14", format!("{e}")),
    }
}

pub(super) fn map_derived_error(e: DerivedError) -> (&'static str, String) {
    match e {
        DerivedError::Unsupported(f) => map_format_error(f, "A.18"),
        DerivedError::Invalid(s) => ("A.18", format!("invalid derived file: {s}")),
    }
}
