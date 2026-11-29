//! Secrets firewall. A snapshot checks every new file content before storing it; content
//! that looks like a secret never enters the store (objects are immutable and travel with
//! history, so stopping them at the door is the only real fix). The file stays on disk,
//! "quarantined": listed by `status`, kept out of commits, and `commit` refuses until it's dealt with.
//!
//! High-confidence rules only: known token formats, private keys, key files. False positives
//! are allowed per path in `.filsecrets` (versioned, and flagged by `fil review`).

use crate::store::Store;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Blocked {
    pub path: String,
    pub rule: String,
    /// 1-based; 0 when the file name itself is the reason.
    pub line: usize,
}

/// `commit` refused because files hold secrets (exit code 5).
#[derive(Debug)]
pub struct SecretsFound(pub String);

impl std::fmt::Display for SecretsFound {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SecretsFound {}

#[derive(Clone, Copy)]
enum Chars {
    UpperDigit,
    Alnum,
    /// Letters, digits, '-' and '_'.
    Token,
}

impl Chars {
    fn has(self, b: u8) -> bool {
        match self {
            Chars::UpperDigit => b.is_ascii_uppercase() || b.is_ascii_digit(),
            Chars::Alnum => b.is_ascii_alphanumeric(),
            Chars::Token => b.is_ascii_alphanumeric() || b == b'-' || b == b'_',
        }
    }
}

/// (rule, prefix, characters after it, min length, max length) of the part after the prefix.
const TOKENS: &[(&str, &str, Chars, usize, usize)] = &[
    ("aws-access-key", "AKIA", Chars::UpperDigit, 16, 16),
    ("aws-access-key", "ASIA", Chars::UpperDigit, 16, 16),
    ("github-token", "ghp_", Chars::Alnum, 36, 36),
    ("github-token", "gho_", Chars::Alnum, 36, 36),
    ("github-token", "ghu_", Chars::Alnum, 36, 36),
    ("github-token", "ghs_", Chars::Alnum, 36, 36),
    ("github-token", "ghr_", Chars::Alnum, 36, 36),
    ("github-token", "github_pat_", Chars::Token, 70, 100),
    ("gitlab-token", "glpat-", Chars::Token, 20, 20),
    ("anthropic-key", "sk-ant-", Chars::Token, 40, 200),
    ("openai-key", "sk-proj-", Chars::Token, 40, 300),
    ("stripe-live-key", "sk_live_", Chars::Alnum, 20, 200),
    ("stripe-live-key", "rk_live_", Chars::Alnum, 20, 200),
    ("slack-token", "xoxb-", Chars::Token, 20, 200),
    ("slack-token", "xoxp-", Chars::Token, 20, 200),
    ("slack-token", "xoxa-", Chars::Token, 20, 200),
    ("google-api-key", "AIza", Chars::Token, 35, 35),
    ("npm-token", "npm_", Chars::Alnum, 36, 36),
    ("hub-token", "fil_", Chars::Alnum, 40, 40),
];

/// Why this content must not be stored, if it must not.
pub fn check(path: &str, data: &[u8]) -> Option<Blocked> {
    let found = |rule: &str, line| Some(Blocked { path: path.into(), rule: rule.into(), line });
    let name = path.rsplit('/').next().unwrap_or(path);
    let env_template = [".example", ".sample", ".template", ".dist"].iter().any(|s| name.ends_with(s));
    if (name == ".env" || name.starts_with(".env.")) && !env_template {
        return found("env-file", 0);
    }
    if ["id_rsa", "id_dsa", "id_ecdsa", "id_ed25519"].contains(&name) {
        return found("ssh-private-key-file", 0);
    }
    if [".p12", ".pfx", ".jks", ".keystore"].iter().any(|e| name.ends_with(e)) {
        return found("keystore-file", 0);
    }
    let line_of = |i: usize| data[..i].iter().filter(|&&b| b == b'\n').count() + 1;
    let mut from = 0;
    while let Some(i) = find(data, b"-----BEGIN ", from) {
        from = i + 1;
        let end = data[i..].iter().position(|&b| b == b'\n').map_or(data.len(), |n| i + n);
        let head = &data[i..end]; // the BEGIN line only
        if head.windows(16).any(|w| w == b"PRIVATE KEY-----") {
            return found("private-key", line_of(i));
        }
    }
    for &(rule, prefix, chars, min, max) in TOKENS {
        let mut from = 0;
        while let Some(i) = find(data, prefix.as_bytes(), from) {
            from = i + 1;
            if i > 0 && Chars::Token.has(data[i - 1]) {
                continue; // inside a longer word
            }
            let run = data[i + prefix.len()..].iter().take_while(|&&b| chars.has(b)).count();
            let body = &data[i + prefix.len()..i + prefix.len() + run];
            // Placeholders like sk-ant-xxxx… or AKIA0000… have few distinct characters.
            let distinct = body.iter().collect::<std::collections::HashSet<_>>().len();
            if (min..=max).contains(&run) && distinct >= 10 {
                return found(rule, line_of(i));
            }
        }
    }
    None
}

fn find(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    hay.get(from..)?.windows(needle.len()).position(|w| w == needle).map(|i| i + from)
}

/// Path prefixes from `.filsecrets` at the workspace root.
pub fn allowlist(dir: &Path) -> Vec<String> {
    fs::read_to_string(dir.join(".filsecrets"))
        .unwrap_or_default()
        .lines()
        .map(|l| l.trim().trim_end_matches('/').to_string())
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect()
}

pub fn allowed(list: &[String], path: &str) -> bool {
    list.iter().any(|p| crate::claims::covers(p, path))
}

fn quarantine_file(s: &Store, ws: &str) -> std::path::PathBuf {
    s.root().join("quarantine").join(ws)
}

/// Files of `ws` held back by the last snapshot.
pub fn quarantined(s: &Store, ws: &str) -> Result<Vec<Blocked>> {
    match fs::read(quarantine_file(s, ws)) {
        Ok(raw) => Ok(serde_json::from_slice(&raw)?),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(vec![]),
        Err(e) => Err(e.into()),
    }
}

pub fn save_quarantine(s: &Store, ws: &str, blocked: &[Blocked]) -> Result<()> {
    if quarantined(s, ws)? == blocked {
        return Ok(());
    }
    let f = quarantine_file(s, ws);
    if blocked.is_empty() {
        return Ok(fs::remove_file(f)?);
    }
    fs::create_dir_all(f.parent().unwrap())?;
    s.write_atomic(&f, &serde_json::to_vec(blocked)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Built at run time so this source file doesn't trip the firewall itself.
    fn key(prefix: &str, body: &str) -> String {
        format!("{prefix}{body}")
    }

    #[test]
    fn finds_real_looking_secrets() {
        let aws = key("AKIA", "Z7Q3K9VX2MB4NR8T");
        let hit = check("config.py", format!("x = 1\nkey = \"{aws}\"\n").as_bytes()).unwrap();
        assert_eq!((hit.rule.as_str(), hit.line), ("aws-access-key", 2));
        let gh = key("ghp_", "aB3dE5fG7hJ9kL1mN3pQ5rS7tU9vW1xY3z5A");
        assert_eq!(check("ci.yml", gh.as_bytes()).unwrap().rule, "github-token");
        let ant = key("sk-ant-", "api03-Xk29Vb_7qLm4Rt8Wz1Np6Hs3Jd5Fg0Ac2Ey9Uo");
        assert_eq!(check("a.ts", ant.as_bytes()).unwrap().rule, "anthropic-key");
        let pem = key("-----BEGIN OPENSSH ", "PRIVATE KEY-----\nabc\n");
        assert_eq!(check("deploy_key", pem.as_bytes()).unwrap().rule, "private-key");
        assert_eq!(check("app/.env", b"A=1").unwrap().rule, "env-file");
        assert_eq!(check("home/id_ed25519", b"").unwrap().rule, "ssh-private-key-file");
    }

    #[test]
    fn ignores_placeholders_and_lookalikes() {
        assert!(check(".env.example", b"KEY=").is_none());
        assert!(check("id_ed25519.pub", b"ssh-ed25519 AAAA").is_none());
        assert!(check("doc.md", key("sk-ant-", "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx").as_bytes()).is_none());
        assert!(check("a.rs", key("AKIA", "SHORT").as_bytes()).is_none());
        assert!(check("a.rs", key("XAKIA", "Z7Q3K9VX2MB4NR8T").as_bytes()).is_none(), "inside a word");
        assert!(check("cert.pem", key("-----BEGIN ", "CERTIFICATE-----").as_bytes()).is_none());
        let both = format!("{}\n{}\n", key("-----BEGIN ", "CERTIFICATE-----"), key("-----BEGIN RSA ", "PRIVATE KEY-----"));
        assert_eq!(check("bundle.pem", both.as_bytes()).unwrap().line, 2, "a key after a certificate is found");
        assert!(allowed(&["tests/fixtures".into()], "tests/fixtures/keys.txt"));
    }
}
