//! Privacy guards: wisker never learns, stores or sends things that look like secrets.

use regex::{Regex, RegexSet};
use std::sync::OnceLock;

const SECRET_PATTERNS: &[&str] = &[
    // key=value / key: value style credentials
    r#"(?i)\b(password|passwd|pwd|secret|token|api[_-]?key|access[_-]?key|private[_-]?key|client[_-]?secret)\b\s*[=:]\s*["']?[^\s"']{4,}"#,
    // --password foo / --token=foo
    r"(?i)--(password|passwd|token|secret|api-key|apikey|access-key|client-secret)(=|\s+)\S+",
    r"\bAKIA[0-9A-Z]{16}\b",                         // AWS access key id
    r"\bgh[pousr]_[A-Za-z0-9]{30,}\b",               // GitHub tokens
    r"\bgithub_pat_[A-Za-z0-9_]{30,}\b",
    r"\bsk-(ant-|proj-)?[A-Za-z0-9_\-]{20,}\b",      // OpenAI / Anthropic style keys
    r"\bxox[abprs]-[A-Za-z0-9\-]{10,}\b",            // Slack
    r"\bAIza[0-9A-Za-z_\-]{35}\b",                   // Google API key
    r"\beyJ[A-Za-z0-9_\-]{10,}\.[A-Za-z0-9_\-]{10,}\.[A-Za-z0-9_\-]{10,}\b", // JWT
    r"-----BEGIN [A-Z ]*PRIVATE KEY-----",
    r"(?i)authorization:\s*(bearer|basic)\s+\S+",
    r"(?i)\b(mysql|mysqladmin)\b.*\s-p\S+",          // mysql -pPASSWORD
    r"(?i)://[^/\s:@]+:[^/\s@]+@",                   // credentials in URLs
];

fn set() -> &'static RegexSet {
    static SET: OnceLock<RegexSet> = OnceLock::new();
    SET.get_or_init(|| RegexSet::new(SECRET_PATTERNS).expect("valid secret patterns"))
}

fn redactors() -> &'static [Regex] {
    static RES: OnceLock<Vec<Regex>> = OnceLock::new();
    RES.get_or_init(|| SECRET_PATTERNS.iter().map(|p| Regex::new(p).expect("valid secret pattern")).collect())
}

/// True if the text appears to contain a credential.
pub fn looks_sensitive(text: &str) -> bool {
    set().is_match(text)
}

/// Replace anything that looks like a credential with `[REDACTED]`.
pub fn redact(text: &str) -> std::borrow::Cow<'_, str> {
    let matches = set().matches(text);
    if !matches.matched_any() {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out = text.to_string();
    for i in matches.iter() {
        out = redactors()[i].replace_all(&out, "[REDACTED]").into_owned();
    }
    std::borrow::Cow::Owned(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_common_secrets() {
        assert!(looks_sensitive("export API_KEY=abcd1234efgh"));
        assert!(looks_sensitive("curl -H 'Authorization: Bearer abc.def'"));
        assert!(looks_sensitive("git clone https://user:hunter2@github.com/x/y"));
        assert!(looks_sensitive("aws configure set aws_access_key_id AKIAABCDEFGHIJKLMNOP"));
        assert!(looks_sensitive("mysql -u root -phunter2"));
        assert!(!looks_sensitive("git commit -m 'update token handling'"));
        assert!(!looks_sensitive("cargo test -p wisker-core"));
    }

    #[test]
    fn redacts() {
        let r = redact("token=supersecretvalue rest");
        assert!(!r.contains("supersecretvalue"));
        assert!(r.contains("rest"));
        assert_eq!(redact("plain text"), "plain text");
    }
}
