//! Minimal SQL syntax highlighter producing an egui `LayoutJob`.
//!
//! A hand-written tokenizer is plenty for previewing generated DDL and keeps
//! the binary free of `syntect` and its regex engine.

use egui::text::{LayoutJob, TextFormat};
use egui::{Color32, FontId};

const KEYWORDS: &[&str] = &[
    "ACCESS",
    "ADD",
    "ALL",
    "ALTER",
    "ALWAYS",
    "AND",
    "AS",
    "ASC",
    "BEGIN",
    "BY",
    "CACHE",
    "CASCADE",
    "CASE",
    "CHECK",
    "CLUSTER",
    "COLLATE",
    "COLUMN",
    "COMMENT",
    "COMMIT",
    "COMPRESSION",
    "CONSTRAINT",
    "CREATE",
    "CYCLE",
    "DATA",
    "DECLARE",
    "DEFAULT",
    "DEFERRABLE",
    "DELETE",
    "DESC",
    "DISABLE",
    "DISTINCT",
    "DO",
    "DROP",
    "EACH",
    "ELSE",
    "ENABLE",
    "END",
    "EXCEPTION",
    "EXCLUDE",
    "EXCLUSIVE",
    "EXECUTE",
    "EXISTS",
    "EXTERNAL",
    "FALSE",
    "FOR",
    "FORCE",
    "FOREIGN",
    "FROM",
    "FULL",
    "FUNCTION",
    "GENERATED",
    "GRANT",
    "GROUP",
    "HAVING",
    "IDENTITY",
    "IF",
    "IN",
    "INCLUDE",
    "INCREMENT",
    "INDEX",
    "INHERIT",
    "INSERT",
    "INTO",
    "IS",
    "JOIN",
    "KEY",
    "LEFT",
    "LEVEL",
    "LIMIT",
    "LOCK",
    "MAIN",
    "MATERIALIZED",
    "MAXVALUE",
    "MINVALUE",
    "MODE",
    "NAME",
    "NO",
    "NOT",
    "NOTHING",
    "NULL",
    "OF",
    "ON",
    "ONLY",
    "OPTION",
    "OR",
    "ORDER",
    "OVERRIDING",
    "OWNED",
    "OWNER",
    "PERMISSIVE",
    "PLAIN",
    "POLICY",
    "PRIMARY",
    "PUBLIC",
    "PUBLICATION",
    "RAISE",
    "REFERENCES",
    "RENAME",
    "REPLICA",
    "RESTRICT",
    "RESTRICTIVE",
    "RETURN",
    "ROLLBACK",
    "ROW",
    "RULE",
    "SECURITY",
    "SELECT",
    "SEQUENCE",
    "SET",
    "START",
    "STATISTICS",
    "STORAGE",
    "STORED",
    "SYSTEM",
    "TABLE",
    "TABLESPACE",
    "THEN",
    "TO",
    "TRIGGER",
    "TRUE",
    "UNIQUE",
    "UNLOGGED",
    "UPDATE",
    "USING",
    "VALID",
    "VALUE",
    "VALUES",
    "VIEW",
    "VIRTUAL",
    "WHEN",
    "WHERE",
    "WITH",
];

struct Palette {
    text: Color32,
    keyword: Color32,
    string: Color32,
    comment: Color32,
    identifier: Color32,
    number: Color32,
}

impl Palette {
    fn new(dark: bool) -> Self {
        if dark {
            Self {
                text: Color32::from_rgb(0xd4, 0xd4, 0xd4),
                keyword: Color32::from_rgb(0x56, 0x9c, 0xd6),
                string: Color32::from_rgb(0xce, 0x91, 0x78),
                comment: Color32::from_rgb(0x6a, 0x99, 0x55),
                identifier: Color32::from_rgb(0x9c, 0xdc, 0xfe),
                number: Color32::from_rgb(0xb5, 0xce, 0xa8),
            }
        } else {
            Self {
                text: Color32::from_rgb(0x1f, 0x1f, 0x1f),
                keyword: Color32::from_rgb(0x00, 0x00, 0xc0),
                string: Color32::from_rgb(0xa3, 0x15, 0x15),
                comment: Color32::from_rgb(0x00, 0x80, 0x00),
                identifier: Color32::from_rgb(0x00, 0x5a, 0x9e),
                number: Color32::from_rgb(0x09, 0x86, 0x58),
            }
        }
    }
}

/// Byte length of the quoted token starting at `start` (which holds `quote`),
/// honouring doubled quotes. Unterminated tokens run to the end.
fn quoted_len(bytes: &[u8], start: usize, quote: u8) -> usize {
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == quote {
            if bytes.get(i + 1) == Some(&quote) {
                i += 2;
                continue;
            }
            return i + 1 - start;
        }
        i += 1;
    }
    bytes.len() - start
}

/// `$tag$ ... $tag$` dollar-quoted block starting at `start`, if any.
fn dollar_quoted_len(text: &str, start: usize) -> Option<usize> {
    let rest = &text[start..];
    let tag_end = rest[1..].find('$')? + 2;
    let tag = &rest[..tag_end];
    if !tag[1..tag.len() - 1]
        .chars()
        .all(|c| c.is_alphanumeric() || c == '_')
    {
        return None;
    }
    let close = rest[tag_end..].find(tag)?;
    Some(tag_end + close + tag.len())
}

pub fn highlight_sql(text: &str, font: FontId, dark_mode: bool) -> LayoutJob {
    let p = Palette::new(dark_mode);
    let mut job = LayoutJob::default();
    let bytes = text.as_bytes();
    let mut i = 0;

    let push = |job: &mut LayoutJob, s: &str, color: Color32| {
        job.append(s, 0.0, TextFormat::simple(font.clone(), color));
    };

    while i < bytes.len() {
        let b = bytes[i];
        let (len, color) = if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
            let len = text[i..].find('\n').unwrap_or(text.len() - i);
            (len, p.comment)
        } else if b == b'\'' {
            (quoted_len(bytes, i, b'\''), p.string)
        } else if (b == b'E' || b == b'e') && bytes.get(i + 1) == Some(&b'\'') {
            (1 + quoted_len(bytes, i + 1, b'\''), p.string)
        } else if b == b'"' {
            (quoted_len(bytes, i, b'"'), p.identifier)
        } else if b == b'$' {
            match dollar_quoted_len(text, i) {
                Some(len) => (len, p.string),
                None => (1, p.text),
            }
        } else if b.is_ascii_digit() {
            let len = bytes[i..]
                .iter()
                .take_while(|c| c.is_ascii_digit() || **c == b'.')
                .count();
            (len, p.number)
        } else if b.is_ascii_alphabetic() || b == b'_' || b >= 0x80 {
            // Identifier / keyword (multi-byte UTF-8 continues the word).
            let len = text[i..]
                .char_indices()
                .find(|(_, c)| !(c.is_alphanumeric() || *c == '_' || *c == '$'))
                .map_or(text.len() - i, |(n, _)| n);
            let word = &text[i..i + len];
            let upper = word.to_ascii_uppercase();
            let color = if KEYWORDS.binary_search(&upper.as_str()).is_ok() {
                p.keyword
            } else {
                p.text
            };
            (len, color)
        } else {
            // Run of punctuation / whitespace up to the next interesting byte.
            let len = text[i..]
                .char_indices()
                .skip(1)
                .find(|(_, c)| c.is_alphanumeric() || matches!(c, '\'' | '"' | '$' | '-' | '_'))
                .map_or(text.len() - i, |(n, _)| n);
            (len, p.text)
        };
        let len = len.max(1);
        // Never split a UTF-8 sequence.
        let mut end = (i + len).min(text.len());
        while !text.is_char_boundary(end) {
            end += 1;
        }
        push(&mut job, &text[i..end], color);
        i = end;
    }
    job
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keywords_are_sorted_for_binary_search() {
        let mut sorted = KEYWORDS.to_vec();
        sorted.sort_unstable();
        assert_eq!(sorted, KEYWORDS);
    }

    #[test]
    fn highlighting_covers_all_text() {
        let sql = "-- c\nSELECT 'it''s', \"Weird\"\"Id\", 42, ünï FROM t; DO $x$ body $x$; E'a\\b'";
        let job = highlight_sql(sql, FontId::monospace(12.0), true);
        assert_eq!(job.text, sql);
    }

    #[test]
    fn unterminated_tokens_dont_panic() {
        for sql in ["'open", "\"open", "$tag$ open", "$", "E'", "--"] {
            let job = highlight_sql(sql, FontId::monospace(12.0), false);
            assert_eq!(job.text, sql);
        }
    }
}
