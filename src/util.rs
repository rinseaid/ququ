use std::fmt;

/// Why a step did not complete.
#[derive(Debug)]
pub enum Error {
    /// The train must not act this tick (wrong identity, wrong project settings).
    Halt(String),
    /// Another writer changed the train state since it was read. Act on nothing.
    Conflict(String),
    /// A failed read or write: nothing was decided, try again.
    Other(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Halt(m) | Error::Conflict(m) | Error::Other(m) => f.write_str(m),
        }
    }
}

impl<E: std::error::Error> From<E> for Error {
    fn from(e: E) -> Self {
        Error::Other(e.to_string())
    }
}

pub fn other(message: impl Into<String>) -> Error {
    Error::Other(message.into())
}

/// The first `n` characters, never splitting one.
pub fn clip(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

pub fn short(sha: &str) -> String {
    clip(sha, 12)
}

/// Percent-encodes one URL component. `keep_slash` for wildcard path segments.
pub fn encode(s: &str, keep_slash: bool) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) || (keep_slash && b == b'/') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Seconds since the epoch. `QUQU_NOW` pins the clock for the conformance suite.
pub fn now() -> i64 {
    if let Some(fixed) = std::env::var("QUQU_NOW").ok().and_then(|v| v.parse().ok()) {
        return fixed;
    }
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_branch_names() {
        assert_eq!(encode("merge-train/main/4", false), "merge-train%2Fmain%2F4");
        assert_eq!(encode("feat/a b", true), "feat/a%20b");
    }

    #[test]
    fn clipping_never_splits_a_character() {
        assert_eq!(clip("héllo", 2), "hé");
    }
}
