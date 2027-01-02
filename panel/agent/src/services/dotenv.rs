//! Reading and changing one variable of a Docker Compose `.env` file.
//!
//! The rules are those of Compose itself (compose-go's `dotenv`), not those of
//! [`super::env_exec`], which follows systemd. Compose prints the offending
//! text of a file it cannot parse, and that text is somebody's password, so
//! this is deliberately stricter: what Compose might reject is refused here
//! first, by line number only.

use std::ops::Range;

pub struct Entry {
    pub key: String,
    /// Where the value is, without its quotes.
    value: Range<usize>,
}

fn is_blank(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r')
}

fn skip_blanks(text: &[u8], mut at: usize, end: usize) -> usize {
    while at < end && is_blank(text[at]) {
        at += 1;
    }
    at
}

fn line_end(text: &[u8], from: usize) -> usize {
    text[from..]
        .iter()
        .position(|b| *b == b'\n')
        .map_or(text.len(), |n| from + n)
}

/// Every `KEY=value` in the file, in order. Comments and bare names are left
/// out. The error is for the operator and never holds any of the text.
pub fn entries(text: &[u8]) -> Result<Vec<Entry>, String> {
    let bad = |at: usize| {
        let line = text[..at].iter().filter(|b| **b == b'\n').count() + 1;
        format!("Line {line} of the .env file is not a valid setting")
    };
    let mut out = Vec::new();
    let mut at = if text.starts_with(b"\xEF\xBB\xBF") { 3 } else { 0 };
    while at < text.len() {
        let start = at;
        let end = line_end(text, at);
        at = skip_blanks(text, at, end);
        if at == end || text[at] == b'#' {
            at = end + 1;
            continue;
        }
        if let Some(rest) = text[at..end].strip_prefix(b"export")
            && rest.first().is_some_and(|b| is_blank(*b))
        {
            at = skip_blanks(text, at + 6, end);
        }
        let separator = text[at..end].iter().position(|b| matches!(b, b'=' | b':'));
        let key = text[at..separator.map_or(end, |n| at + n)].trim_ascii();
        let valid = |b: &u8| b.is_ascii_alphanumeric() || b"_.-[]".contains(b);
        if key.is_empty() || !key.iter().all(valid) {
            return Err(bad(start));
        }
        let Some(separator) = separator else {
            at = end + 1;
            continue;
        };
        let key = String::from_utf8_lossy(key).into_owned();
        at = skip_blanks(text, at + separator + 1, end);

        if at < end && matches!(text[at], b'"' | b'\'') {
            let quote = text[at];
            let open = at + 1;
            at = open;
            while at < text.len() && text[at] != quote {
                at += if text[at] == b'\\' { 2 } else { 1 };
            }
            if at >= text.len() {
                return Err(bad(start));
            }
            let close = at;
            let end = line_end(text, close);
            let rest = skip_blanks(text, close + 1, end);
            if rest < end && text[rest] != b'#' {
                return Err(bad(close));
            }
            out.push(Entry { key, value: open..close });
            at = end + 1;
        } else {
            let line = &text[at..end];
            let comment = line.windows(2).position(|w| w == b" #");
            let length = line[..comment.unwrap_or(line.len())].trim_ascii_end().len();
            out.push(Entry { key, value: at..at + length });
            at = end + 1;
        }
    }
    Ok(out)
}

impl Entry {
    pub fn value<'a>(&self, text: &'a [u8]) -> std::borrow::Cow<'a, str> {
        String::from_utf8_lossy(&text[self.value.clone()])
    }

    /// The file with only this value changed.
    pub fn replaced(&self, text: &[u8], new: &str) -> Vec<u8> {
        [&text[..self.value.start], new.as_bytes(), &text[self.value.end..]].concat()
    }
}

/// The one entry called `key`. With two, Compose takes the last, and which one
/// the operator meant is not ours to guess.
pub fn single(text: &[u8], key: &str) -> Result<Entry, String> {
    let mut found = entries(text)?.into_iter().filter(|e| e.key == key);
    match (found.next(), found.next()) {
        (Some(entry), None) => Ok(entry),
        (None, _) => Err(format!("{key} is not in the .env file")),
        _ => Err(format!("{key} is in the .env file more than once")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(text: &str) -> (String, String) {
        let entry = single(text.as_bytes(), "TAG").unwrap();
        let new = entry.replaced(text.as_bytes(), "2.0");
        (entry.value(text.as_bytes()).into_owned(), String::from_utf8(new).unwrap())
    }

    #[test]
    fn only_the_value_changes() {
        for (text, old, new) in [
            ("TAG=1.0\n", "1.0", "TAG=2.0\n"),
            ("A=1\nTAG=1.0", "1.0", "A=1\nTAG=2.0"),
            ("A=1\r\nTAG=1.0\r\nB=2\r\n", "1.0", "A=1\r\nTAG=2.0\r\nB=2\r\n"),
            ("export TAG=1.0\n", "1.0", "export TAG=2.0\n"),
            ("TAG=\"1.0\" # note\n", "1.0", "TAG=\"2.0\" # note\n"),
            ("  TAG = '1.0'\n", "1.0", "  TAG = '2.0'\n"),
            ("TAG=1.0 # note\n", "1.0", "TAG=2.0 # note\n"),
            ("TAG: 1.0\n", "1.0", "TAG: 2.0\n"),
            ("TAG=\nB=x\n", "", "TAG=2.0\nB=x\n"),
            ("TAG=", "", "TAG=2.0"),
            ("\u{feff}TAG=1.0\n", "1.0", "\u{feff}TAG=2.0\n"),
            ("# TAG=0\n\nMY_TAG=5\nTAG=1.0\n", "1.0", "# TAG=0\n\nMY_TAG=5\nTAG=2.0\n"),
        ] {
            assert_eq!(set(text), (old.to_string(), new.to_string()), "{text:?}");
        }
    }

    #[test]
    fn a_line_inside_a_quoted_value_is_not_a_setting() {
        let text = "CERT=\"a\nTAG=9\n\\\" still\"\nTAG=1.0\n";
        assert_eq!(set(text), ("1.0".into(), text.replace("TAG=1.0", "TAG=2.0")));
    }

    #[test]
    fn bytes_that_are_not_text_survive() {
        let text = b"NAME=\xff\xfe\nTAG=1.0\n";
        let entry = single(text, "TAG").unwrap();
        assert_eq!(entry.replaced(text, "2.0"), b"NAME=\xff\xfe\nTAG=2.0\n");
    }

    #[test]
    fn absent_and_repeated_names_are_refused() {
        let refused = |text: &str| single(text.as_bytes(), "TAG").err().unwrap();
        assert!(refused("A=1\n").contains("not in the .env"));
        assert!(refused("#TAG=1\nTAG\n").contains("not in the .env"));
        assert!(refused("TAG=1\nexport TAG=2\n").contains("more than once"));
    }

    #[test]
    fn what_compose_would_quote_back_is_refused_without_its_text() {
        for text in ["A=1\nhunter!2=x\n", "A=1\nB=\"hunter2\n", "A=1\nB='x' hunter2\n", "A=1\n=hunter2\n", "A=1\nmy hunter2\n", "A=1\nB=\"x\\"] {
            let error = single(text.as_bytes(), "A").err().unwrap();
            assert_eq!(error, "Line 2 of the .env file is not a valid setting", "{text:?}");
        }
    }
}
