//! The note bucket file: parse/serialize pair for `frame/notes/<PREFIX>/*.md`.
//!
//! ```text
//! <!-- Managed by fr. Change notes with `fr note`. Do not add, remove or rename headings. -->
//!
//! ## BAC-b230
//!
//! Note body, as plain markdown.
//!
//! ## BAC-b230.c1
//!
//! A subtask's note.
//! ```
//!
//! A **delimiter** is a line that is `## ` followed by text with the shape of a
//! structured task ID and nothing else. A body line of that shape is escaped by
//! one leading backslash on write and unescaped on read, at any depth, so a
//! note can hold `\## BAC-1` and `## BAC-1` alike. The rule works line by line
//! and applies inside code fences too, so the parser never tracks fences.
//!
//! A body never ends with a blank line — the task parser trims those from note
//! values, and the serializer drops them — so the single blank line before the
//! next heading is unambiguous. A body may *begin* with one.
//!
//! **This pair is pure and keeps everything.** Text before the first section
//! that is not the header is carried in [`Bucket::preamble`], so `fr check`
//! can report it and a rewrite can refuse rather than drop it.

use crate::model::notes::section_order;
use crate::model::task_id::TaskId;
use crate::parse::LineEnding;

/// The line every bucket starts with, repeating the editing rule where anyone
/// opening the file will see it.
pub const BUCKET_HEADER: &str =
    "<!-- Managed by fr. Change notes with `fr note`. Do not add, remove or rename headings. -->";

/// One `## ID` section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    /// The ID exactly as the heading wrote it.
    pub id: String,
    /// The note's value: lines joined with `\n`, unescaped, never ending blank.
    pub body: String,
}

/// A parsed bucket file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bucket {
    /// Whether the file began with [`BUCKET_HEADER`].
    pub has_header: bool,
    /// Non-blank text before the first section other than the header, verbatim.
    pub preamble: Vec<String>,
    /// Sections in file order.
    pub sections: Vec<Section>,
    /// The line ending the file used.
    pub eol: LineEnding,
}

/// Whether `line` is a section delimiter, returning the ID it names.
pub fn delimiter_id(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("## ")?;
    is_id_shape(rest).then_some(rest)
}

/// Text with the shape of a structured task ID. The parser does not need the
/// project to recognise one.
fn is_id_shape(text: &str) -> bool {
    TaskId::parse(text).is_structured()
}

/// Whether a body line has the shape `\*## <ID shape>` — a delimiter preceded
/// by zero or more backslashes — and so needs one more backslash on write.
fn needs_escape(line: &str) -> bool {
    delimiter_id(line.trim_start_matches('\\')).is_some()
}

/// Parse a bucket. Never fails: anything it cannot place is kept in
/// [`Bucket::preamble`] or in a section body.
pub fn parse_bucket(source: &str) -> Bucket {
    let lines: Vec<&str> = source.lines().collect();
    let mut idx = 0;
    let has_header = lines.first().is_some_and(|l| *l == BUCKET_HEADER);
    if has_header {
        idx = 1;
    }

    let mut preamble = Vec::new();
    while idx < lines.len() && delimiter_id(lines[idx]).is_none() {
        if !lines[idx].trim().is_empty() {
            preamble.push(lines[idx].to_string());
        }
        idx += 1;
    }

    let mut sections = Vec::new();
    while idx < lines.len() {
        let id = delimiter_id(lines[idx])
            .expect("loop only stops on a delimiter")
            .to_string();
        idx += 1;
        // The single blank line under the heading.
        if idx < lines.len() && lines[idx].is_empty() {
            idx += 1;
        }
        let start = idx;
        while idx < lines.len() && delimiter_id(lines[idx]).is_none() {
            idx += 1;
        }
        let mut body: &[&str] = &lines[start..idx];
        // A body never ends blank, so every trailing blank belongs to the gap
        // before the next heading or the end of the file.
        while let Some((last, rest)) = body.split_last() {
            if last.trim().is_empty() {
                body = rest;
            } else {
                break;
            }
        }
        let body: Vec<String> = body.iter().map(|l| unescape(l)).collect();
        sections.push(Section {
            id,
            body: body.join("\n"),
        });
    }

    Bucket {
        has_header,
        preamble,
        sections,
        eol: LineEnding::detect(source),
    }
}

fn unescape(line: &str) -> String {
    if line.starts_with('\\') && needs_escape(line) {
        line[1..].to_string()
    } else {
        line.to_string()
    }
}

fn escape(line: &str) -> String {
    if needs_escape(line) {
        format!("\\{}", line)
    } else {
        line.to_string()
    }
}

/// The canonical bytes for a set of `(id, note)` pairs: header, then sections
/// sorted by [`section_order`], empty notes dropped. `None` when nothing is left
/// to write — a bucket with no notes does not exist.
///
/// For the same notes this always returns the same bytes; a bucket on disk that
/// parses but differs from this was written by something other than `fr`.
pub fn serialize_bucket(notes: &[(String, String)], eol: LineEnding) -> Option<String> {
    let mut sorted: Vec<(TaskId, &str)> = notes
        .iter()
        .filter(|(_, body)| !is_empty_note(body))
        .map(|(id, body)| (TaskId::parse(id), body.as_str()))
        .collect();
    if sorted.is_empty() {
        return None;
    }
    sorted.sort_by(|a, b| section_order(&a.0, &b.0));

    let mut out = String::new();
    out.push_str(BUCKET_HEADER);
    out.push('\n');
    for (id, body) in sorted {
        out.push('\n');
        out.push_str("## ");
        out.push_str(id.as_str());
        out.push_str("\n\n");
        for line in body_lines(body) {
            out.push_str(&escape(line));
            out.push('\n');
        }
    }
    Some(eol.apply(out))
}

/// A note with nothing to write: no section. Only blank lines count as
/// nothing — the body is written without its trailing blanks, which the
/// parser would trim anyway.
pub fn is_empty_note(body: &str) -> bool {
    body.trim().is_empty()
}

/// A note value's lines as a bucket body holds them: trailing blank lines
/// dropped, since the parser could not tell them from the gap before the next
/// heading.
fn body_lines(body: &str) -> Vec<&str> {
    let mut lines: Vec<&str> = body.lines().collect();
    while lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }
    lines
}

/// The note value a body round-trips to: what [`parse_bucket`] gives back for
/// what [`serialize_bucket`] wrote. Lines are kept, trailing blank lines and
/// `\r` are not.
pub fn normalize_note(body: &str) -> String {
    body_lines(body).join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pairs(v: &[(&str, &str)]) -> Vec<(String, String)> {
        v.iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    }

    fn round_trip(v: &[(&str, &str)]) -> Vec<(String, String)> {
        let text = serialize_bucket(&pairs(v), LineEnding::Lf).unwrap();
        parse_bucket(&text)
            .sections
            .into_iter()
            .map(|s| (s.id, s.body))
            .collect()
    }

    #[test]
    fn writes_the_documented_shape() {
        let text = serialize_bucket(
            &pairs(&[
                ("BAC-b231", "Next note body."),
                ("BAC-b230.c1", "A subtask's note."),
                ("BAC-b230", "Note body,\nas plain markdown."),
            ]),
            LineEnding::Lf,
        )
        .unwrap();
        assert_eq!(
            text,
            format!(
                "{BUCKET_HEADER}\n\n## BAC-b230\n\nNote body,\nas plain markdown.\n\n\
                 ## BAC-b230.c1\n\nA subtask's note.\n\n## BAC-b231\n\nNext note body.\n"
            )
        );
        let back = parse_bucket(&text);
        assert!(back.has_header);
        assert!(back.preamble.is_empty());
        assert_eq!(back.sections.len(), 3);
        assert_eq!(back.sections[0].body, "Note body,\nas plain markdown.");
    }

    #[test]
    fn a_body_holding_delimiter_shaped_lines_survives_at_any_depth() {
        let body =
            "## BAC-1\n\\## BAC-2\n\\\\## BAC-3\n## not an id\n### BAC-4\n```\n## BAC-5\n```";
        let got = round_trip(&[("BAC-9", body)]);
        assert_eq!(got, pairs(&[("BAC-9", body)]));
        let text = serialize_bucket(&pairs(&[("BAC-9", body)]), LineEnding::Lf).unwrap();
        assert!(text.contains("\n\\## BAC-1\n"));
        assert!(text.contains("\n\\\\## BAC-2\n"));
        assert!(text.contains("\n\\\\\\## BAC-3\n"));
        assert!(text.contains("\n## not an id\n"));
    }

    #[test]
    fn a_body_may_begin_blank_and_hold_blank_lines() {
        let body = "\nfirst\n\n\nsecond";
        assert_eq!(
            round_trip(&[("BAC-1", body), ("BAC-2", "x")]),
            pairs(&[("BAC-1", body), ("BAC-2", "x")])
        );
    }

    #[test]
    fn trailing_blank_lines_and_empty_notes_are_not_written() {
        let text = serialize_bucket(
            &pairs(&[("BAC-1", "x\n\n"), ("BAC-2", "  \n")]),
            LineEnding::Lf,
        )
        .unwrap();
        assert_eq!(text, format!("{BUCKET_HEADER}\n\n## BAC-1\n\nx\n"));
        assert_eq!(
            serialize_bucket(&pairs(&[("BAC-2", "")]), LineEnding::Lf),
            None
        );
    }

    #[test]
    fn crlf_is_kept() {
        let text = serialize_bucket(&pairs(&[("BAC-1", "a\nb")]), LineEnding::Crlf).unwrap();
        assert!(text.contains("\r\n## BAC-1\r\n\r\na\r\nb\r\n"));
        let back = parse_bucket(&text);
        assert_eq!(back.eol, LineEnding::Crlf);
        assert_eq!(back.sections[0].body, "a\nb");
    }

    #[test]
    fn text_before_the_first_section_is_kept_as_preamble() {
        let back = parse_bucket("stray words\n\n## BAC-1\n\nbody\n");
        assert!(!back.has_header);
        assert_eq!(back.preamble, vec!["stray words".to_string()]);
        assert_eq!(back.sections[0].body, "body");
    }

    #[test]
    fn a_heading_with_no_body_parses_as_an_empty_note() {
        let back = parse_bucket(&format!("{BUCKET_HEADER}\n\n## BAC-1\n\n## BAC-2\n\nx\n"));
        assert_eq!(back.sections[0].body, "");
        assert_eq!(back.sections[1].body, "x");
    }
}
