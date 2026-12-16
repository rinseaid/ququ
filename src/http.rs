//! HTTP through `curl`, as the train already works through `git`: TLS and the trust store belong to
//! the system. Everything, tokens included, goes to curl on stdin, never argv. HTTP error statuses
//! are data, not errors.
use crate::util::{clip, other, Result};
use serde_json::Value;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

#[derive(Clone, Default)]
pub struct Http {
    /// Follow a GET's redirects on the same host. Off for the session check, where a redirect to
    /// the login page means "no".
    pub follow: bool,
    /// Replaces the system roots (the in-cluster API server).
    pub ca: Option<PathBuf>,
}

/// One `name = "value"` line of a curl config file.
fn option(config: &mut String, name: &str, value: &str) -> Result<()> {
    if value.contains(['\n', '\r', '\0']) {
        return Err(other(format!("line break in HTTP {name}")));
    }
    let value = value.replace('\\', "\\\\").replace('"', "\\\"");
    config.push_str(&format!("{name} = \"{value}\"\n"));
    Ok(())
}

impl Http {
    fn config(&self, method: &str, url: &str, headers: &[(&str, &str)], body: Option<&str>) -> Result<String> {
        let mut config = String::from("silent\nshow-error\ngloboff\nmax-time = 30\nmax-filesize = 33554432\n");
        option(&mut config, "proto", "=http,https")?;
        option(&mut config, "user-agent", concat!("ququ/", env!("CARGO_PKG_VERSION")))?;
        option(&mut config, "request", method)?;
        option(&mut config, "url", url)?;
        option(&mut config, "write-out", "\\n%{http_code} %{redirect_url}")?;
        if let Some(ca) = &self.ca {
            option(&mut config, "cacert", &ca.to_string_lossy())?;
        }
        for (name, value) in headers {
            option(&mut config, "header", &format!("{name}: {value}"))?;
        }
        match body {
            Some(body) => option(&mut config, "data-raw", body)?,
            None if method == "POST" => option(&mut config, "header", "Content-Length: 0")?,
            None => {}
        }
        Ok(config)
    }

    pub fn send(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&str>,
    ) -> Result<(u16, Vec<u8>)> {
        let mut url = url.to_owned();
        for _ in 0..5 {
            let (status, out, next) = self.once(method, &url, headers, body)?;
            // A token never travels to another host.
            if !(self.follow && method == "GET" && (300..400).contains(&status) && same_host(&url, &next)) {
                return Ok((status, out));
            }
            url = next;
        }
        Err(other(format!("{method} {url}: too many redirects")))
    }

    fn once(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&str>,
    ) -> Result<(u16, Vec<u8>, String)> {
        let config = self.config(method, url, headers, body)?;
        // -q first: no ~/.curlrc.
        let mut command = Command::new("curl");
        // curl reads only the lower-case name for plain HTTP proxies.
        if let (None, Some(proxy)) = (std::env::var_os("http_proxy"), std::env::var_os("HTTP_PROXY")) {
            command.env("http_proxy", proxy);
        }
        let mut curl = command
            .args(["-q", "--config", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        curl.stdin.take().ok_or_else(|| other("no stdin"))?.write_all(config.as_bytes())?;
        let mut out = curl.wait_with_output()?;
        if !out.status.success() {
            let why = String::from_utf8_lossy(&out.stderr);
            return Err(other(format!("{method} {url}: {}", clip(why.trim(), 300))));
        }
        // write-out appends a last line: the status and, for a redirect, where to.
        let split = out.stdout.iter().rposition(|b| *b == b'\n').ok_or_else(|| other("curl reported no status"))?;
        let tail = String::from_utf8_lossy(&out.stdout.split_off(split)).into_owned();
        let (status, next) = tail.trim().split_once(' ').unwrap_or((tail.trim(), ""));
        Ok((status.parse()?, out.stdout, next.to_owned()))
    }

    /// Sends and reads JSON. A body that is not JSON comes back as a clipped string.
    pub fn json(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&Value>,
    ) -> Result<(u16, Value)> {
        let mut headers = headers.to_vec();
        headers.push(("Accept", "application/json"));
        let body = body.map(Value::to_string);
        if body.is_some() {
            headers.push(("Content-Type", "application/json"));
        }
        let (status, raw) = self.send(method, url, &headers, body.as_deref())?;
        let value = if raw.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&raw).unwrap_or_else(|_| Value::String(clip(&String::from_utf8_lossy(&raw), 500)))
        };
        Ok((status, value))
    }
}

/// Same host and port, allowing an upgrade from http to https.
fn same_host(from: &str, to: &str) -> bool {
    let split = |url: &str| {
        let (scheme, rest) = url.split_once("://")?;
        Some((scheme.to_owned(), rest.split(['/', '?']).next()?.to_owned()))
    };
    match (split(from), split(to)) {
        (Some((a, host)), Some((b, next))) => host == next && (a == b || b == "https"),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A throwaway server; `reply` sees the path followed by the request body.
    fn server(reply: impl Fn(&str) -> String + Send + 'static) -> String {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.server_addr());
        std::thread::spawn(move || {
            for mut request in server.incoming_requests() {
                let mut seen = request.url().to_owned();
                request.as_reader().read_to_string(&mut seen).unwrap();
                let answer = reply(&seen);
                let _ = match answer.strip_prefix("redirect ") {
                    Some(to) => {
                        let location = tiny_http::Header::from_bytes(&b"Location"[..], to.as_bytes()).unwrap();
                        request.respond(tiny_http::Response::empty(301).with_header(location))
                    }
                    None => request.respond(tiny_http::Response::from_string(answer)),
                };
            }
        });
        url
    }

    #[test]
    fn a_large_awkward_body_arrives_byte_for_byte() {
        // Bigger than the largest ConfigMap, with everything the config quoting has to escape.
        let body = serde_json::json!({"state": "q\"uote \\ back\n\ttab é \u{1f682} @file".repeat(60_000)}).to_string();
        assert!(body.len() > 2 << 20);
        let url = server(|seen| seen[1..].to_owned());
        let (status, echoed) = Http::default().send("PUT", &url, &[], Some(&body)).unwrap();
        assert_eq!((status, echoed.len()), (200, body.len()));
        assert!(echoed == body.as_bytes());
    }

    #[test]
    fn redirects_are_followed_on_the_same_host_only() {
        let elsewhere = server(|_| "leaked".into());
        let url = server(move |path| match path {
            "/moved" => "redirect /here".into(),
            "/away" => format!("redirect {elsewhere}/x"),
            _ => "arrived".into(),
        });
        let follow = Http { follow: true, ca: None };
        assert_eq!(follow.send("GET", &format!("{url}/moved"), &[], None).unwrap(), (200, b"arrived".to_vec()));
        assert_eq!(follow.send("GET", &format!("{url}/away"), &[], None).unwrap().0, 301);
        assert_eq!(Http::default().send("GET", &format!("{url}/moved"), &[], None).unwrap().0, 301);
    }

    #[test]
    fn a_header_cannot_smuggle_in_another_curl_option() {
        let http = Http::default();
        assert!(http.config("GET", "http://f", &[("Cookie", "a\nurl = x")], None).is_err());
        let config = http.config("GET", "http://f", &[("Cookie", r#"a" url = "x\"#)], None).unwrap();
        assert!(config.contains(r#"header = "Cookie: a\" url = \"x\\""#), "{config}");
    }
}
