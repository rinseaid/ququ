//! One partial clone of the project, used to rebase and to push exact commits.
//!
//! Credentials go through GIT_CONFIG_* environment entries, never argv or .git/config. Pushes name
//! the expected old value of every ref they move (--force-with-lease=<ref>:<sha>), so a branch that
//! moved since it was read is refused rather than overwritten.
use crate::config::Config;
use crate::util::{clip, other, Result};
use base64::Engine;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub struct Git {
    dir: String,
    url: String,
    env: Vec<(String, String)>,
}

struct Output {
    ok: bool,
    stdout: String,
    stderr: String,
}

fn exec(mut command: Command, timeout: Duration) -> Result<Output> {
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn()?;
    let drain = |mut pipe: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut raw = vec![];
            let _ = pipe.read_to_end(&mut raw);
            String::from_utf8_lossy(&raw).into_owned()
        })
    };
    let stdout = drain(Box::new(child.stdout.take().ok_or_else(|| other("no stdout"))?));
    let stderr = drain(Box::new(child.stderr.take().ok_or_else(|| other("no stderr"))?));
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if started.elapsed() > timeout {
            let _ = child.kill();
            let _ = child.wait();
            return Err(other("git timed out"));
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    Ok(Output {
        ok: status.success(),
        stdout: stdout.join().unwrap_or_default(),
        stderr: stderr.join().unwrap_or_default(),
    })
}

impl Git {
    pub fn new(cfg: &Config, token: &str) -> Git {
        let home = Path::new(cfg.workdir.trim_end_matches('/')).parent().and_then(Path::to_str);
        // The author as well as the committer: the retrigger's empty commit is new, and the
        // container has no git identity of its own to fall back on.
        let mut env: Vec<(String, String)> = [
            ("GIT_TERMINAL_PROMPT", "0"),
            ("GIT_COMMITTER_NAME", &cfg.train_user),
            ("GIT_COMMITTER_EMAIL", &cfg.committer_email),
            ("GIT_AUTHOR_NAME", &cfg.train_user),
            ("GIT_AUTHOR_EMAIL", &cfg.committer_email),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("HOME", home.filter(|h| !h.is_empty()).unwrap_or("/tmp")),
        ]
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .into();
        let basic = base64::engine::general_purpose::STANDARD.encode(format!("{}:{token}", cfg.train_user));
        let entries = [
            ("commit.gpgSign", "false".to_owned()),
            ("advice.detachedHead", "false".to_owned()),
            ("rebase.autoSquash", "false".to_owned()),
            ("rebase.updateRefs", "false".to_owned()),
            ("http.extraHeader", format!("Authorization: Basic {basic}")),
        ];
        env.push(("GIT_CONFIG_COUNT".to_owned(), entries.len().to_string()));
        for (i, (key, value)) in entries.into_iter().enumerate() {
            env.push((format!("GIT_CONFIG_KEY_{i}"), key.to_owned()));
            env.push((format!("GIT_CONFIG_VALUE_{i}"), value));
        }
        Git { dir: cfg.workdir.clone(), url: cfg.git_url.clone(), env }
    }

    fn command(&self) -> Command {
        let mut command = Command::new("git");
        command.envs(self.env.iter().map(|(k, v)| (k, v)));
        command
    }

    fn raw(&self, args: &[&str]) -> Result<Output> {
        let mut command = self.command();
        command.arg("-C").arg(&self.dir).args(args);
        exec(command, Duration::from_secs(600))
    }

    pub fn run(&self, args: &[&str]) -> Result<String> {
        let out = self.raw(args)?;
        if !out.ok {
            let message = if out.stderr.is_empty() { &out.stdout } else { &out.stderr };
            return Err(other(format!("git {} failed: {}", args[0], clip(message.trim(), 400))));
        }
        Ok(out.stdout.trim().to_owned())
    }

    pub fn ensure(&self) -> Result<()> {
        let dir = Path::new(&self.dir);
        if !dir.join(".git").is_dir() {
            let _ = std::fs::remove_dir_all(dir);
            if let Some(parent) = dir.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut clone = self.command();
            clone.args(["clone", "--filter=blob:none", "--no-checkout", "--quiet", &self.url, &self.dir]);
            let out = exec(clone, Duration::from_secs(1800))?;
            if !out.ok {
                let _ = std::fs::remove_dir_all(dir);
                return Err(other(format!("git clone failed: {}", clip(out.stderr.trim(), 400))));
            }
        }
        // A crash mid-rebase leaves one in progress; nothing in this clone is worth keeping.
        if dir.join(".git/rebase-merge").is_dir() || dir.join(".git/rebase-apply").is_dir() {
            self.raw(&["rebase", "--abort"])?;
        }
        Ok(())
    }

    pub fn fetch(&self, refspecs: &[&str]) -> Result<()> {
        let mut args = vec!["fetch", "--quiet", "--no-tags", "origin"];
        args.extend_from_slice(refspecs);
        self.run(&args).map(drop)
    }

    fn lookup(&self, args: &[&str]) -> Result<Option<String>> {
        let out = self.raw(args)?;
        Ok(out.ok.then(|| out.stdout.trim().to_owned()))
    }

    pub fn rev(&self, name: &str) -> Result<Option<String>> {
        self.lookup(&["rev-parse", "--verify", "--quiet", &format!("{name}^{{commit}}")])
    }

    pub fn merge_base(&self, a: &str, b: &str) -> Result<Option<String>> {
        self.lookup(&["merge-base", a, b])
    }

    /// `head`'s commits after `upstream`, replayed onto `onto`; None on conflict. A head already
    /// descending from `onto` is returned unchanged, so it keeps its commit ids.
    pub fn rebase(&self, head: &str, onto: &str, upstream: &str) -> Result<Option<String>> {
        if self.raw(&["merge-base", "--is-ancestor", onto, head])?.ok {
            return Ok(Some(head.to_owned()));
        }
        self.run(&["checkout", "--quiet", "--detach", "--force", head])?;
        if !self.raw(&["rebase", "--quiet", "--onto", onto, upstream])?.ok {
            self.raw(&["rebase", "--abort"])?;
            return Ok(None);
        }
        self.rev("HEAD")
    }

    /// Move `name` to `src` only if it is at `expect` ("" = must not exist). (ok, message).
    pub fn push(&self, src: &str, name: &str, expect: &str, options: &[&str]) -> Result<(bool, String)> {
        let lease = format!("--force-with-lease={name}:{expect}");
        let refspec = format!("{src}:{name}");
        let mut args = vec!["push", "--porcelain", &lease];
        for option in options {
            args.extend(["-o", option]);
        }
        args.extend(["origin", &refspec]);
        let out = self.raw(&args)?;
        Ok((out.ok, clip(format!("{}{}", out.stderr, out.stdout).trim(), 600)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_token_reaches_git_only_through_the_environment() {
        let cfg = Config::test("repos/fixture");
        let git = Git::new(&cfg, "s3cret");
        assert!(git
            .env
            .iter()
            .any(|(k, v)| k.starts_with("GIT_CONFIG_VALUE") && v.starts_with("Authorization: Basic")));
        assert!(git.env.iter().all(|(_, v)| !v.contains("s3cret")));
        assert!(!git.url.contains("s3cret"));
    }
}
