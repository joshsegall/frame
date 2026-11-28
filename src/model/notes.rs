//! The bucket rule for external notes: which file a task's note lives in.
//!
//! A note's file is computed from the task ID alone — nothing stores a pointer
//! to it. In the external layout the notes for `BAC-b230` and every subtask of
//! it live in `notes/BAC/b-0200.md` at width 50:
//!
//! - **folder**: the ID's prefix as written, not the track ID, so renaming a
//!   track never touches notes;
//! - **key segment**: the ID's *first* segment, so a subtask's note shares its
//!   top-level task's bucket whichever actor minted it;
//! - **file prefix**: the key segment's token followed by `-`, or nothing for
//!   the null namespace;
//! - **file number**: the key segment's number rounded down to a multiple of
//!   the width, zero-padded to at least four digits.
//!
//! See `doc/format.md`, "External notes".

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use crate::model::task_id::{Segment, TaskId};

/// The directory under `frame/` that holds every bucket.
pub const NOTES_DIR: &str = "notes";

/// Where a bucket lives, relative to `frame/`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BucketKey {
    /// The ID prefix, which names the folder.
    pub prefix: String,
    /// The key segment's token, `None` for the null namespace.
    pub token: Option<String>,
    /// The first number the bucket holds: a multiple of the width.
    pub start: u32,
}

impl BucketKey {
    /// The bucket a task ID's note belongs in at `width`, or `None` for an ID
    /// outside the grammar (a `Raw` ID), which has no bucket.
    pub fn for_id(id: &TaskId, width: u32) -> Option<BucketKey> {
        let (prefix, segments) = id.segments()?;
        let first = segments.first()?;
        let width = width.max(1);
        Some(BucketKey {
            prefix: prefix.to_string(),
            token: first.token.as_ref().map(|t| t.as_str().to_string()),
            start: first.number - first.number % width,
        })
    }

    /// The bucket's file name, without the folder: `b-0200.md`, `0050.md`.
    pub fn file_name(&self) -> String {
        match &self.token {
            Some(t) => format!("{}-{:04}.md", t, self.start),
            None => format!("{:04}.md", self.start),
        }
    }

    /// The bucket's path relative to `frame/`: `notes/BAC/b-0200.md`.
    pub fn rel_path(&self) -> String {
        format!("{}/{}/{}", NOTES_DIR, self.prefix, self.file_name())
    }

    /// Read a bucket key back from a folder and file name, checking that the
    /// name is exactly what [`BucketKey::file_name`] would write at `width`.
    /// `None` for a file that does not fit the bucket rule.
    pub fn from_file(prefix: &str, file_name: &str, width: u32) -> Option<BucketKey> {
        if prefix.is_empty() || !prefix.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return None;
        }
        let stem = file_name.strip_suffix(".md")?;
        let (token, digits) = match stem.split_once('-') {
            Some((t, d)) => {
                if t.is_empty() || !t.bytes().all(|b| b.is_ascii_lowercase()) {
                    return None;
                }
                (Some(t.to_string()), d)
            }
            None => (None, stem),
        };
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let start: u32 = digits.parse().ok()?;
        let key = BucketKey {
            prefix: prefix.to_string(),
            token,
            start,
        };
        (start.is_multiple_of(width.max(1)) && key.file_name() == file_name).then_some(key)
    }
}

/// What a track or archive file's notes looked like on disk when it was loaded,
/// in the external layout: the ancestor a save merges against.
///
/// Carried on the [`Track`](crate::model::track::Track) or
/// [`Archive`](crate::model::archive::Archive) it describes, so it travels from
/// the read to the write with no caller involvement. A file loaded without its
/// notes attached carries `None`, and a save of it then leaves every existing
/// section alone — it cannot tell a cleared note from one it never read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NotesBase {
    /// The bucket section for each ID the file held, as loaded.
    pub notes: BTreeMap<String, String>,
    /// IDs whose note could not be settled on load — an inline note in the
    /// file that diverges from its bucket section, or a task with two notes.
    /// A save leaves both copies exactly where they are for `fr check` to
    /// report and a person to decide.
    pub blocked: BTreeSet<String>,
}

/// The order sections are written in within a bucket: segment by segment, by
/// number and then by token, a parent before its children. IDs outside the
/// grammar sort after every structured one, by text — they never reach a bucket
/// through `fr`, but a hand-written one must still sort deterministically.
pub fn section_order(a: &TaskId, b: &TaskId) -> Ordering {
    match (a.segments(), b.segments()) {
        (Some((pa, sa)), Some((pb, sb))) => pa
            .cmp(pb)
            .then_with(|| compare_segments(sa, sb))
            .then_with(|| a.as_str().cmp(b.as_str())),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => a.as_str().cmp(b.as_str()),
    }
}

fn compare_segments(a: &[Segment], b: &[Segment]) -> Ordering {
    for (x, y) in a.iter().zip(b.iter()) {
        let ord = x.number.cmp(&y.number).then_with(|| {
            x.token
                .as_ref()
                .map(|t| t.as_str())
                .cmp(&y.token.as_ref().map(|t| t.as_str()))
        });
        if ord != Ordering::Equal {
            return ord;
        }
    }
    a.len().cmp(&b.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(id: &str, width: u32) -> Option<String> {
        BucketKey::for_id(&TaskId::parse(id), width).map(|k| k.rel_path())
    }

    #[test]
    fn a_null_token_id_buckets_by_number() {
        assert_eq!(key("BAC-7", 50).as_deref(), Some("notes/BAC/0000.md"));
        assert_eq!(key("BAC-049", 50).as_deref(), Some("notes/BAC/0000.md"));
        assert_eq!(key("BAC-50", 50).as_deref(), Some("notes/BAC/0050.md"));
    }

    #[test]
    fn a_tokened_id_carries_its_token_in_the_file_name() {
        assert_eq!(key("BAC-b230", 50).as_deref(), Some("notes/BAC/b-0200.md"));
        assert_eq!(key("BAC-c0", 50).as_deref(), Some("notes/BAC/c-0000.md"));
    }

    #[test]
    fn a_subtask_shares_its_top_level_tasks_bucket_whoever_minted_it() {
        assert_eq!(
            key("BAC-b230.c1", 50).as_deref(),
            Some("notes/BAC/b-0200.md")
        );
        assert_eq!(key("BAC-b230.4.2", 50), key("BAC-b230", 50));
    }

    #[test]
    fn numbers_past_four_digits_use_their_natural_width() {
        assert_eq!(key("BAC-12345", 50).as_deref(), Some("notes/BAC/12300.md"));
        assert_eq!(
            key("BAC-x10000", 100).as_deref(),
            Some("notes/BAC/x-10000.md")
        );
    }

    #[test]
    fn a_raw_id_has_no_bucket() {
        assert_eq!(key("not an id", 50), None);
        assert_eq!(key("BAC-", 50), None);
    }

    #[test]
    fn a_file_name_reads_back_only_when_it_fits_the_rule() {
        let k = BucketKey::from_file("BAC", "b-0200.md", 50).unwrap();
        assert_eq!(k.token.as_deref(), Some("b"));
        assert_eq!(k.start, 200);
        assert!(BucketKey::from_file("BAC", "0050.md", 50).is_some());
        assert!(BucketKey::from_file("BAC", "12300.md", 50).is_some());
        // Not a multiple of the width.
        assert!(BucketKey::from_file("BAC", "0025.md", 50).is_none());
        // Not padded the way frame writes it.
        assert!(BucketKey::from_file("BAC", "050.md", 50).is_none());
        assert!(BucketKey::from_file("BAC", "00050.md", 50).is_none());
        // Not a bucket at all.
        assert!(BucketKey::from_file("BAC", "README.md", 50).is_none());
        assert!(BucketKey::from_file("BAC", "B-0200.md", 50).is_none());
        assert!(BucketKey::from_file("BAC", "0050.txt", 50).is_none());
        assert!(BucketKey::from_file("B-C", "0050.md", 50).is_none());
    }

    #[test]
    fn sections_sort_by_number_not_by_text() {
        let mut ids: Vec<TaskId> = [
            "BAC-b230.10",
            "BAC-b230.c1",
            "BAC-b230",
            "BAC-b230.2",
            "BAC-b201",
        ]
        .iter()
        .map(|s| TaskId::parse(s))
        .collect();
        ids.sort_by(section_order);
        let got: Vec<&str> = ids.iter().map(|i| i.as_str()).collect();
        assert_eq!(
            got,
            vec![
                "BAC-b201",
                "BAC-b230",
                "BAC-b230.c1",
                "BAC-b230.2",
                "BAC-b230.10"
            ]
        );
    }
}
