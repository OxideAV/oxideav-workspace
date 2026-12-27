//! A loopback HTTP/1.1 server over a directory of fixtures, for tests
//! that read media through the real `oxideav-http` driver. `std::net`
//! only; one thread per connection, one response per connection.
//!
//! The same file is served in several ways, by the first segment of
//! the path:
//!
//! - `/plain/<file>` — what a program that generates its answers does:
//!   `GET` returns the whole file with `200` whatever `Range` says,
//!   and `HEAD` is refused with `405`.
//! - `/ranged/<file>` — a static file host: `HEAD` reports the length
//!   and `Accept-Ranges: bytes`, a `GET` with `Range` is answered with
//!   `206`.
//! - `/moved/<file>` — `302` to `/plain/<file>`.
//! - `/play` — no file name at all: `HEAD` refused, `GET` redirected
//!   to whatever [`FixtureServer::set_entry`] named.
//!
//! [`FixtureServer::set_versions`] replaces one path by a list of
//! bodies handed out one request after the other (a live playlist).
//!
//! Included by path from `oxideav-cli`'s tests too.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// One request the server saw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Seen {
    pub method: String,
    pub path: String,
    /// The value of its `Range` field, if it had one.
    pub range: Option<String>,
}

#[derive(Default)]
struct State {
    seen: Vec<Seen>,
    entry: String,
    /// Path → the bodies to serve, and how many were served.
    versions: HashMap<String, (Vec<Vec<u8>>, usize)>,
}

/// The server. It stops accepting when the test process ends.
pub struct FixtureServer {
    port: u16,
    state: Arc<Mutex<State>>,
}

impl FixtureServer {
    /// Serve the files under `root` on a free port of 127.0.0.1.
    pub fn start(root: PathBuf) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let state = Arc::new(Mutex::new(State::default()));
        let shared = state.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (root, state) = (root.clone(), shared.clone());
                std::thread::spawn(move || serve(stream, &root, &state));
            }
        });
        Self { port, state }
    }

    /// `http://127.0.0.1:<port>` + `path` (which starts with `/`).
    pub fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    /// Where `GET /play` redirects to (a path of this server).
    pub fn set_entry(&self, path: &str) {
        self.state.lock().unwrap().entry = path.to_owned();
    }

    /// Serve `bodies` at `path` (as under `/plain/`), the next one at
    /// each `GET`; the last one stays.
    pub fn set_versions(&self, path: &str, bodies: Vec<Vec<u8>>) {
        assert!(!bodies.is_empty());
        self.state
            .lock()
            .unwrap()
            .versions
            .insert(path.to_owned(), (bodies, 0));
    }

    /// Every request so far, in the order they arrived.
    pub fn seen(&self) -> Vec<Seen> {
        self.state.lock().unwrap().seen.clone()
    }

    /// Forget the requests seen so far.
    pub fn clear_seen(&self) {
        self.state.lock().unwrap().seen.clear();
    }
}

fn respond(stream: &mut TcpStream, status: &str, fields: &[(&str, String)], body: &[u8]) {
    let mut head = format!("HTTP/1.1 {status}\r\nConnection: close\r\n");
    for (name, value) in fields {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

/// `bytes=a-b` or `bytes=a-` within a body of `len` bytes.
fn parse_range(value: &str, len: usize) -> Option<(usize, usize)> {
    let (first, last) = value.strip_prefix("bytes=")?.split_once('-')?;
    let first: usize = first.parse().ok()?;
    let last = match last {
        "" => len.checked_sub(1)?,
        l => l.parse::<usize>().ok()?.min(len.checked_sub(1)?),
    };
    (first <= last).then_some((first, last))
}

fn serve(mut stream: TcpStream, root: &std::path::Path, state: &Mutex<State>) {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        match stream.read(&mut byte) {
            Ok(1) if head.len() < 16 << 10 => head.push(byte[0]),
            _ => return,
        }
    }
    let head = String::from_utf8_lossy(&head).into_owned();
    let mut lines = head.split("\r\n");
    let mut request = lines.next().unwrap_or("").split(' ');
    let method = request.next().unwrap_or("").to_owned();
    let target = request.next().unwrap_or("").to_owned();
    let range = lines.find_map(|l| {
        let (name, value) = l.split_once(':')?;
        name.eq_ignore_ascii_case("range")
            .then(|| value.trim().to_owned())
    });
    let path = target.split('?').next().unwrap_or("").to_owned();
    let (versioned, entry) = {
        let mut state = state.lock().unwrap();
        state.seen.push(Seen {
            method: method.clone(),
            path: path.clone(),
            range: range.clone(),
        });
        let versioned = match state.versions.get_mut(&path) {
            Some((bodies, served)) if method == "GET" => {
                let body = bodies[(*served).min(bodies.len() - 1)].clone();
                *served += 1;
                Some(body)
            }
            _ => None,
        };
        (versioned, state.entry.clone())
    };
    let no_fields: &[(&str, String)] = &[];
    if method != "GET" && method != "HEAD" {
        return respond(&mut stream, "501 Not Implemented", no_fields, b"");
    }
    if let Some(body) = versioned {
        let fields = [("Content-Length", body.len().to_string())];
        return respond(&mut stream, "200 OK", &fields, &body);
    }
    if path == "/play" {
        if method == "HEAD" {
            return respond(&mut stream, "405 Method Not Allowed", no_fields, b"");
        }
        let fields = [("Location", entry), ("Content-Length", "0".to_owned())];
        return respond(&mut stream, "302 Found", &fields, b"");
    }
    let Some((mode, file)) = path.get(1..).and_then(|p| p.split_once('/')) else {
        return respond(&mut stream, "404 Not Found", no_fields, b"");
    };
    if mode == "moved" {
        let fields = [
            ("Location", format!("/plain/{file}")),
            ("Content-Length", "0".to_owned()),
        ];
        return respond(&mut stream, "302 Found", &fields, b"");
    }
    let body = match std::fs::read(root.join(file)) {
        Ok(body) if !file.contains("..") => body,
        _ => {
            let fields = [("Content-Length", "0".to_owned())];
            return respond(&mut stream, "404 Not Found", &fields, b"");
        }
    };
    let length = ("Content-Length", body.len().to_string());
    match (mode, method.as_str()) {
        ("plain", "GET") => respond(&mut stream, "200 OK", &[length], &body),
        ("plain", _) => respond(&mut stream, "405 Method Not Allowed", no_fields, b""),
        ("ranged", "HEAD") => {
            let fields = [length, ("Accept-Ranges", "bytes".to_owned())];
            respond(&mut stream, "200 OK", &fields, b"");
        }
        ("ranged", _) => match range.as_deref().map(|r| parse_range(r, body.len())) {
            None => respond(&mut stream, "200 OK", &[length], &body),
            Some(Some((first, last))) => {
                let part = &body[first..=last];
                let fields = [
                    ("Content-Length", part.len().to_string()),
                    (
                        "Content-Range",
                        format!("bytes {first}-{last}/{}", body.len()),
                    ),
                ];
                respond(&mut stream, "206 Partial Content", &fields, part);
            }
            Some(None) => {
                let fields = [
                    ("Content-Range", format!("bytes */{}", body.len())),
                    ("Content-Length", "0".to_owned()),
                ];
                respond(&mut stream, "416 Range Not Satisfiable", &fields, b"");
            }
        },
        _ => respond(&mut stream, "404 Not Found", no_fields, b""),
    }
}
