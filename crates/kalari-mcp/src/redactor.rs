//! Replaces known secret values in upstream `stderr` and error responses.

use serde_json::Value;
use std::ops::Range;

const PLACEHOLDER: &str = "[REDACTED]";
/// Shorter values would blank out ordinary text.
const MIN_SECRET_CHARS: usize = 4;
/// Longest unterminated `stderr` line buffered before it is emitted in parts.
pub const MAX_LINE_BYTES: usize = 8 * 1024;

#[derive(Clone, Default)]
pub struct Redactor {
    patterns: Vec<Vec<u8>>,
}

impl Redactor {
    pub fn new(secrets: &[String]) -> Self {
        let mut patterns = Vec::new();
        for secret in secrets {
            // A server may log the token without its scheme or `NAME=` prefix.
            let assigned = secret.split_once('=').filter(|(name, _)| {
                name.bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
            });
            for (_, part) in secret.split_once("Bearer ").into_iter().chain(assigned) {
                if part.chars().count() >= MIN_SECRET_CHARS {
                    patterns.push(part.as_bytes().to_vec());
                }
            }
            let escaped = Value::from(secret.as_str()).to_string();
            let escaped = &escaped[1..escaped.len() - 1];
            // `stderr` is read line by line, so a multi-line secret is matched per line.
            for candidate in [secret.as_str(), escaped]
                .into_iter()
                .chain(secret.lines().map(str::trim))
            {
                if candidate.chars().count() >= MIN_SECRET_CHARS {
                    patterns.push(candidate.as_bytes().to_vec());
                }
            }
        }
        patterns.sort();
        patterns.dedup();
        Self { patterns }
    }

    pub fn redact(&self, text: &str) -> String {
        String::from_utf8_lossy(&self.redact_bytes(text.as_bytes())).into_owned()
    }

    pub fn redact_value(&self, value: &mut Value) {
        match value {
            Value::String(text) => *text = self.redact(text),
            Value::Array(items) => items.iter_mut().for_each(|item| self.redact_value(item)),
            Value::Object(map) => {
                *map = std::mem::take(map)
                    .into_iter()
                    .map(|(key, mut item)| {
                        self.redact_value(&mut item);
                        (self.redact(&key), item)
                    })
                    .collect();
            }
            Value::Null | Value::Bool(_) | Value::Number(_) => {}
        }
    }

    fn redact_bytes(&self, input: &[u8]) -> Vec<u8> {
        let mut output = Vec::with_capacity(input.len());
        let mut copied = 0;
        for found in self.matches(input) {
            output.extend_from_slice(&input[copied..found.start]);
            output.extend_from_slice(PLACEHOLDER.as_bytes());
            copied = found.end;
        }
        output.extend_from_slice(&input[copied..]);
        output
    }

    /// Byte ranges covered by any secret, with overlapping ranges merged.
    fn matches(&self, input: &[u8]) -> Vec<Range<usize>> {
        let mut found: Vec<Range<usize>> = Vec::new();
        for pattern in &self.patterns {
            for (start, window) in input.windows(pattern.len()).enumerate() {
                if window == pattern.as_slice() {
                    found.push(start..start + pattern.len());
                }
            }
        }
        found.sort_by_key(|range| range.start);
        let mut merged: Vec<Range<usize>> = Vec::new();
        for range in found {
            match merged.last_mut() {
                Some(last) if range.start < last.end => last.end = last.end.max(range.end),
                _ => merged.push(range),
            }
        }
        merged
    }

    fn longest_pattern(&self) -> usize {
        self.patterns.iter().map(Vec::len).max().unwrap_or(0)
    }
}

/// Turns a `stderr` byte stream into redacted lines.
pub struct LineRedactor {
    redactor: Redactor,
    buffer: Vec<u8>,
}

impl LineRedactor {
    pub fn new(redactor: Redactor) -> Self {
        Self {
            redactor,
            buffer: Vec::new(),
        }
    }

    pub fn push(&mut self, chunk: &[u8]) -> Vec<String> {
        let mut lines = Vec::new();
        self.buffer.extend_from_slice(chunk);
        while let Some(end) = self.buffer.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.buffer.drain(..=end).collect();
            lines.push(self.render(&line));
        }
        let limit = MAX_LINE_BYTES.max(2 * self.redactor.longest_pattern());
        if self.buffer.len() > limit {
            lines.push(self.split_long_line());
        }
        lines
    }

    pub fn finish(&mut self) -> Option<String> {
        let rest = std::mem::take(&mut self.buffer);
        (!rest.is_empty()).then(|| self.render(&rest))
    }

    /// Emit most of an unterminated line, holding back a tail long enough that
    /// a secret still arriving cannot be cut in two.
    fn split_long_line(&mut self) -> String {
        let keep = self.redactor.longest_pattern().saturating_sub(1);
        let mut cut = self.buffer.len() - keep;
        if let Some(spanning) = self
            .redactor
            .matches(&self.buffer)
            .into_iter()
            .find(|found| found.start < cut && cut < found.end)
        {
            // Cutting before a match that starts the buffer would emit nothing,
            // so cut after it instead.
            cut = if spanning.start == 0 {
                spanning.end
            } else {
                spanning.start
            };
        }
        let head: Vec<u8> = self.buffer.drain(..cut).collect();
        self.render(&head)
    }

    fn render(&self, bytes: &[u8]) -> String {
        String::from_utf8_lossy(&self.redactor.redact_bytes(bytes))
            .trim_end_matches(['\r', '\n'])
            .to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_the_secret_part_of_a_scheme_or_assignment_on_its_own() {
        let redactor = Redactor::new(&[
            "Bearer tok-12345".to_string(),
            "GITHUB_TOKEN=abc123".to_string(),
        ]);
        assert!(!redactor.redact("got tok-12345 and abc123").contains("123"));
    }
    use serde_json::json;

    fn redactor(secrets: &[&str]) -> Redactor {
        let owned: Vec<String> = secrets.iter().map(|s| (*s).to_string()).collect();
        Redactor::new(&owned)
    }

    #[test]
    fn replaces_every_occurrence_of_secrets_of_four_or_more_chars() {
        let r = redactor(&["hunter22", "abc"]);
        assert_eq!(
            r.redact("hunter22 and hunter22, abc"),
            "[REDACTED] and [REDACTED], abc"
        );
        assert_eq!(redactor(&["wxyz"]).redact("a wxyz b"), "a [REDACTED] b");
    }

    #[test]
    fn overlapping_secrets_leave_no_fragment_behind() {
        assert_eq!(
            redactor(&["abcd", "cdef"]).redact("<abcdef>"),
            "<[REDACTED]>"
        );
        assert_eq!(
            redactor(&["token", "token-long"]).redact("token-long"),
            "[REDACTED]"
        );
    }

    #[test]
    fn redacts_each_line_of_a_multiline_secret_and_its_json_escaped_form() {
        let r = redactor(&["-----KEY-----\r\nQUJDREVG\n-----END-----"]);
        assert_eq!(r.redact("got QUJDREVG here"), "got [REDACTED] here");

        let quoted = redactor(&["pa\"ss\\word"]);
        assert_eq!(
            quoted.redact(r#"{"k":"pa\"ss\\word"}"#),
            r#"{"k":"[REDACTED]"}"#
        );
    }

    #[test]
    fn redacts_strings_and_keys_throughout_a_json_value() {
        let mut value = json!({ "canary99": ["x canary99", { "n": 1 }] });
        redactor(&["canary99"]).redact_value(&mut value);
        assert_eq!(value, json!({ "[REDACTED]": ["x [REDACTED]", { "n": 1 }] }));
    }

    #[test]
    fn line_redactor_catches_a_secret_split_across_chunks() {
        let mut lines = LineRedactor::new(redactor(&["canary-value"]));
        assert!(lines.push(b"token=cana").is_empty());
        assert_eq!(lines.push(b"ry-value\r\nnext"), ["token=[REDACTED]"]);
        assert_eq!(lines.finish().as_deref(), Some("next"));
        assert_eq!(lines.finish(), None);
    }

    #[test]
    fn line_redactor_bounds_an_endless_line_without_leaking_across_the_cut() {
        let secret = "canary-value";
        let mut lines = LineRedactor::new(redactor(&[secret]));
        let mut out = String::new();
        // Every padding length moves the forced cut to a different place in the secret.
        for pad in 0..secret.len() + 1 {
            let mut input = vec![b'x'; MAX_LINE_BYTES - pad];
            input.extend_from_slice(secret.as_bytes());
            for chunk in input.chunks(5) {
                for line in lines.push(chunk) {
                    assert!(line.len() <= MAX_LINE_BYTES + 64);
                    out.push_str(&line);
                }
            }
            out.push_str(&lines.finish().unwrap_or_default());
        }
        assert!(!out.contains(secret));
        assert!(!out.contains("canary"));
        assert!(!out.contains("value"));
        assert!(out.contains("[REDACTED]"));
    }

    #[test]
    fn line_redactor_holds_back_what_follows_a_match_straddling_the_cut() {
        let mut lines = LineRedactor::new(redactor(&["canary-value"]));
        let mut input = vec![b'x'; MAX_LINE_BYTES];
        input.extend_from_slice(b"canary-valuecana");

        let mut out = lines.push(&input).concat();
        out.push_str(&lines.push(b"ry-value").concat());
        out.push_str(&lines.finish().unwrap_or_default());

        assert!(!out.contains("cana") && !out.contains("value"));
        assert_eq!(out.matches("[REDACTED]").count(), 2);
    }

    #[test]
    fn line_redactor_cuts_at_the_straddling_match_not_an_earlier_one() {
        let mut lines = LineRedactor::new(redactor(&["canary-value"]));
        let mut input = b"canary-value".to_vec();
        input.extend(vec![b'x'; MAX_LINE_BYTES]);
        input.extend_from_slice(b"canary-valueyyyy");

        let head = lines.push(&input).concat();

        // Everything before the straddling match is emitted, the first match included.
        assert_eq!(head.len(), "[REDACTED]".len() + MAX_LINE_BYTES);
        assert_eq!(lines.finish().as_deref(), Some("[REDACTED]yyyy"));
    }

    #[test]
    fn line_redactor_keeps_the_tail_after_a_match_that_starts_the_buffer() {
        let mut lines = LineRedactor::new(redactor(&["aaaa", "canary-value"]));
        let mut input = vec![b'a'; MAX_LINE_BYTES + 100];
        input.extend_from_slice(b"cana");

        let mut out = lines.push(&input).concat();
        out.push_str(&lines.push(b"ry-value").concat());
        out.push_str(&lines.finish().unwrap_or_default());

        assert_eq!(out, "[REDACTED][REDACTED]");
    }
}
