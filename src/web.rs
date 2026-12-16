//! Webhooks that wake a train, and a read-only status panel for Forgejo pages.
use crate::config::ForgeKind;
use crate::http::Http;
use crate::service::{emit, Live};
use crate::util::{other, Result};
use hmac::{Hmac, Mac};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::Read;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tiny_http::{Header, Method, Request, Response, Server};

const PANEL: &str = include_str!("panel.js");
const BODY_LIMIT: u64 = 1 << 20;
/// How long a viewer's access answer is reused, and so how late a revocation takes effect.
const ACCESS_TTL: Duration = Duration::from_secs(30);
const ACCESS_ENTRIES: usize = 1024;

struct Web {
    lives: Arc<Vec<Arc<Live>>>,
    stale: Duration,
    http: Http,
    access: Mutex<HashMap<[u8; 32], (bool, Instant)>>,
}

fn header<'a>(request: &'a Request, name: &'static str) -> Option<&'a str> {
    request.headers().iter().find(|h| h.field.equiv(name)).map(|h| h.value.as_str())
}

/// HMAC comparison is constant time, which also serves for GitLab's plain shared token.
fn signed(secret: &[u8], message: &[u8], tag: &[u8]) -> bool {
    Hmac::<Sha256>::new_from_slice(secret).is_ok_and(|mut mac| {
        mac.update(message);
        mac.verify_slice(tag).is_ok()
    })
}

pub fn authentic(secret: &[u8], forge: ForgeKind, signature: Option<&str>, body: &[u8]) -> bool {
    let Some(signature) = signature else { return false };
    match forge {
        ForgeKind::Forgejo => hex::decode(signature).is_ok_and(|tag| signed(secret, body, &tag)),
        ForgeKind::GitLab => {
            let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret) else { return false };
            mac.update(signature.as_bytes());
            signed(secret, secret, &mac.finalize().into_bytes())
        }
    }
}

impl Web {
    fn hook(&self, request: &mut Request, name: &str) -> u16 {
        let Some(live) = self.lives.iter().find(|l| l.train.name == name) else { return 404 };
        let Some(Ok(secret)) = live.train.webhook_secret_file.as_ref().map(std::fs::read) else { return 404 };
        let secret = secret.trim_ascii();
        if secret.len() < 16 {
            return 404;
        }
        let forge = live.train.cfg.forge;
        let signature = match forge {
            ForgeKind::Forgejo => {
                header(request, "X-Forgejo-Signature").or_else(|| header(request, "X-Gitea-Signature"))
            }
            ForgeKind::GitLab => header(request, "X-Gitlab-Token"),
        }
        .map(str::to_owned);
        let mut body = vec![];
        if request.as_reader().take(BODY_LIMIT + 1).read_to_end(&mut body).is_err() {
            return 400;
        }
        if body.len() as u64 > BODY_LIMIT {
            return 413;
        }
        if !authentic(secret, forge, signature.as_deref(), &body) {
            return 401;
        }
        // Nothing in the payload is trusted or stored: the tick re-reads the forge. A full channel
        // means a pass is already pending.
        let _ = live.wake.try_send(());
        202
    }

    /// The viewer must be signed in to Forgejo and able to see the repository's pull requests.
    fn can_read(&self, url: &str, repository: &str, cookie: &str) -> bool {
        let key: [u8; 32] = Sha256::digest(format!("{url}\n{repository}\n{cookie}")).into();
        if let Some((allowed, at)) = self.access.lock().ok().and_then(|a| a.get(&key).copied()) {
            if at.elapsed() < ACCESS_TTL {
                return allowed;
            }
        }
        let allowed = ["user/settings".to_owned(), format!("{repository}/pulls")].iter().all(|path| {
            let reply = self.http.send("GET", &format!("{url}/{path}"), &[("Cookie", cookie)], None);
            matches!(reply, Ok((200, _)))
        });
        if let Ok(mut access) = self.access.lock() {
            if access.len() >= ACCESS_ENTRIES {
                access.clear();
            }
            access.insert(key, (allowed, Instant::now()));
        }
        allowed
    }

    fn status(&self, request: &Request, repository: &str) -> Option<String> {
        let cookie = header(request, "Cookie").filter(|c| !c.is_empty())?;
        let matching: Vec<_> = self
            .lives
            .iter()
            .filter(|l| l.train.cfg.forge == ForgeKind::Forgejo && l.train.cfg.project_path == repository)
            .collect();
        let url = &matching.first()?.train.cfg.url;
        // The same owner/repo on two instances is ambiguous: one instance's cookie must not be sent
        // to, or unlock, the other.
        if matching.iter().any(|l| &l.train.cfg.url != url) || !self.can_read(url, repository, cookie) {
            return None;
        }
        let trains: Vec<_> = matching.iter().filter_map(|l| l.view.lock().ok().map(|v| v.clone())).collect();
        Some(json!({ "trains": trains }).to_string())
    }

    fn healthy(&self) -> bool {
        self.lives.iter().all(|l| l.ticked.lock().is_ok_and(|t| t.elapsed() < self.stale))
    }

    fn handle(&self, mut request: Request) {
        let url = request.url().split('?').next().unwrap_or("").to_owned();
        let get = *request.method() == Method::Get;
        let reply = |status: u16, kind: &str, body: String| {
            let mut response = Response::from_string(body).with_status_code(status);
            for (name, value) in [("Content-Type", kind), ("Cache-Control", "no-store")] {
                if let Ok(h) = Header::from_bytes(name.as_bytes(), value.as_bytes()) {
                    response.add_header(h);
                }
            }
            response
        };
        let response = if let Some(name) = url.strip_prefix("/ququ/hooks/") {
            let status = if *request.method() == Method::Post { self.hook(&mut request, name) } else { 405 };
            reply(status, "text/plain", String::new())
        } else if let Some(repository) = url.strip_prefix("/ququ/api/").filter(|_| get) {
            match self.status(&request, repository) {
                Some(body) => reply(200, "application/json", body),
                None => reply(404, "text/plain", "unavailable".into()),
            }
        } else if url == "/ququ/panel.js" && get {
            reply(200, "text/javascript; charset=utf-8", PANEL.into())
        } else if url == "/healthz" && get {
            let ok = self.healthy();
            reply(if ok { 200 } else { 503 }, "text/plain", if ok { "ok" } else { "stale" }.into())
        } else {
            reply(404, "text/plain", "not found".into())
        };
        let _ = request.respond(response);
    }
}

pub fn serve(listen: &str, lives: Arc<Vec<Arc<Live>>>, stale: Duration) -> Result<()> {
    let server = Arc::new(Server::http(listen).map_err(|e| other(format!("listen {listen}: {e}")))?);
    let web = Arc::new(Web { lives, stale, http: Http::default(), access: Mutex::default() });
    emit("listening", json!({"address": server.server_addr().to_string()}));
    for _ in 0..8 {
        let (server, web) = (server.clone(), web.clone());
        std::thread::spawn(move || {
            for request in server.incoming_requests() {
                web.handle(request);
            }
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_correct_signature_or_token_is_accepted() {
        let secret = b"a long enough secret";
        let mut mac = Hmac::<Sha256>::new_from_slice(secret).unwrap();
        mac.update(b"body");
        let good = hex::encode(mac.finalize().into_bytes());
        assert!(authentic(secret, ForgeKind::Forgejo, Some(&good), b"body"));
        assert!(!authentic(secret, ForgeKind::Forgejo, Some(&good), b"other"));
        assert!(!authentic(secret, ForgeKind::Forgejo, None, b"body"));
        assert!(authentic(secret, ForgeKind::GitLab, Some("a long enough secret"), b"body"));
        assert!(!authentic(secret, ForgeKind::GitLab, Some("a long enough secreT"), b"body"));
    }
}
