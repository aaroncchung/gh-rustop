//! The one redaction filter for everything gh-rustop writes or shows (§8.2):
//! log lines, Git output in error dialogs, diagnostics and crash reports.

const TOKEN_PREFIXES: &[&str] = &["github_pat_", "ghp_", "gho_", "ghu_", "ghs_", "ghr_", "sk-", "AIza", "AQ."];

pub fn redact(input: &str) -> String {
    let mut s = redact_tokens(input);
    s = redact_userinfo(&s);
    redact_auth_headers(&s)
}

fn is_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn redact_tokens(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    let bytes = input.as_bytes();
    'outer: while i < input.len() {
        for p in TOKEN_PREFIXES {
            if input[i..].starts_with(p) {
                let prev_ok = i == 0 || !is_token_char(input[..i].chars().next_back().unwrap_or(' '));
                let tail = &input[i + p.len()..];
                let ai_key = matches!(*p, "sk-" | "AIza" | "AQ.");
                let n = tail.chars().take_while(|c| is_token_char(*c) || ai_key && *c == '-').count();
                if prev_ok && n >= if ai_key { 16 } else { 8 } {
                    out.push_str(p);
                    out.push_str("[REDACTED]");
                    i += p.len() + n;
                    continue 'outer;
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
        let _ = bytes;
    }
    out
}

/// `scheme://user:secret@host` → `scheme://[REDACTED]@host`.
fn redact_userinfo(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(i) = rest.find("://") {
        let (head, tail) = rest.split_at(i + 3);
        out.push_str(head);
        let end = tail.find(|c: char| c.is_whitespace() || c == '/').unwrap_or(tail.len());
        let segment = &tail[..end];
        let qf = segment.find(['?', '#']).unwrap_or(segment.len());
        let before_qf = &segment[..qf];
        let at = if let Some(at) = before_qf.rfind('@') {
            Some(at)
        } else if before_qf.contains(':') {
            // Password itself may contain raw `?` or `#` before the `@host`.
            segment.rfind('@')
        } else {
            None
        };
        if let Some(at) = at {
            out.push_str("[REDACTED]@");
            out.push_str(&segment[at + 1..]);
        } else {
            out.push_str(segment);
        }
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

fn redact_auth_headers(input: &str) -> String {
    input
        .split_inclusive('\n')
        .map(|line| {
            let lower = line.to_ascii_lowercase();
            if let Some(i) = lower.find("authorization:") {
                let nl = if line.ends_with('\n') { "\n" } else { "" };
                format!("{}Authorization: [REDACTED]{nl}", &line[..i])
            } else {
                line.to_string()
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_everything() {
        assert_eq!(redact("token ghp_abcdefghijklmnop1234 ok"), "token ghp_[REDACTED] ok");
        assert_eq!(redact("github_pat_11ABCDEFG_xyz123456789"), "github_pat_[REDACTED]");
        assert_eq!(
            redact("fatal: unable to access 'https://user:s3cret@github.com/o/r.git/'"),
            "fatal: unable to access 'https://[REDACTED]@github.com/o/r.git/'"
        );
        assert_eq!(redact("Authorization: Bearer abc\nnext"), "Authorization: [REDACTED]\nnext");
        assert_eq!(redact("https://github.com/o/r"), "https://github.com/o/r");
        assert_eq!(redact("ghp_short"), "ghp_short");
        for prefix in ["sk-", "AIza", "AQ."] {
            let example = format!("{prefix}{}", "abc-_".repeat(5));
            assert_eq!(redact(&example), format!("{prefix}[REDACTED]"));
        }
    }

    #[test]
    fn redacts_userinfo_with_quote() {
        let out = redact("Cloning into 'r'... https://u:pa'ss@host.example/r.git");
        assert_eq!(out, "Cloning into 'r'... https://[REDACTED]@host.example/r.git");
        assert_eq!(redact(r#"https://u:pa"ss@host/r"#), "https://[REDACTED]@host/r");
        assert_eq!(redact("https://u:p@ss'word@host/r"), "https://[REDACTED]@host/r");
        assert_eq!(redact("'https://u:pa'ss@host'"), "'https://[REDACTED]@host'");
    }

    #[test]
    fn leaves_at_signs_in_the_query_and_fragment() {
        assert_eq!(redact("https://host?q=me@host"), "https://host?q=me@host");
        assert_eq!(redact("https://u:p@host#me@host"), "https://[REDACTED]@host#me@host");
    }

    #[test]
    fn redacts_passwords_containing_hash_or_question_mark() {
        assert_eq!(redact("https://u:p#ss@host/r"), "https://[REDACTED]@host/r");
        assert_eq!(redact("https://u:p?ss@host/r"), "https://[REDACTED]@host/r");
        assert_eq!(redact("fatal: unable to access 'https://tok:x#y@github.com/o/r/'"), "fatal: unable to access 'https://[REDACTED]@github.com/o/r/'");
    }
}
