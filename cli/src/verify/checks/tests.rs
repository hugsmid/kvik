use super::*;

fn newer(clause: &'static str, what: &str) -> (&'static str, String) {
    let words = "written by a newer version of kvik; open it with that version or a later one";
    (clause, format!("{words} ({what})"))
}

/// `format.md` A.3: a version refusal under a clause of its own, never damage under the caller's.
#[test]
fn every_version_refusal_says_that_a_newer_version_wrote_the_file() {
    let field = Element::Field {
        entry_type: 1,
        field: 29,
    };
    assert_eq!(
        map_body_error(BodyError::Unsupported(field), "A.6"),
        newer("A.3", "field 29 of entry type 1")
    );
    assert_eq!(
        map_record_error(RecordError::Unsupported(field)),
        newer("A.3", "unsupported: field 29 of entry type 1")
    );
    let chunk = |offset, element| {
        map_chunk_file_error(ChunkFileError::Unsupported { offset, element }, "B.1")
    };
    assert_eq!(
        chunk(0, ChunkElement::FormatMajor(2)),
        newer("A.1", "unsupported element at offset 0: FormatMajor(2)")
    );
    let column = kvik_chunk::Element::Column(0x12);
    assert_eq!(
        chunk(128, ChunkElement::Data(column)),
        newer("A.3", "unsupported element at offset 128: Data(Column(18))")
    );
}
