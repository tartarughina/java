//! DAP relay for the IntelliJ server's debugger.
//!
//! `start_debug_server` returns a port where intellij-server speaks the Debug
//! Adapter Protocol. Its `Source.path` values are URIs
//! (`file:///…/App.java`, `jar:///…/src.zip!/…/String.java`), which VS Code
//! tolerates but Zed does not: Zed needs an absolute file path to show the
//! current line, and without a usable frame it never asks for scopes or
//! variables. The proxy therefore answers `start_debug_server` with the port
//! of this relay, which forwards the session and rewrites source paths:
//!
//! - adapter → editor: `file://` URIs become paths; `jar:` library URIs are
//!   extracted through [`library_sources`] and become the cached file's path;
//! - editor → adapter: paths inside the library cache become their `jar:` URI
//!   again (e.g. breakpoints set in an extracted library source).
//!
//! Messages without a `source` are forwarded byte for byte.

use std::{
    io::{self, Write},
    net::{Shutdown, TcpListener, TcpStream},
    path::Path,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

use proxy_common::{contains_subslice, encode_lsp, file_uri_to_path, parse_lsp_content, LspReader};
use serde_json::Value;

use crate::{json_walk, library_sources, lsp_warn, tcp};

/// How long the relay waits for the editor to connect, first and again after
/// the last session ended (Zed restarts a session by reconnecting).
const ACCEPT_TIMEOUT: Duration = Duration::from_secs(30);

/// Start a relay to the debug adapter on `adapter_port`; returns the port the
/// editor should connect to.
///
/// The first connection goes to `adapter_port`. Zed restarts a session by
/// reconnecting to the same (relay) port, so the relay keeps listening and
/// gets a fresh adapter from `reopen` (a new `start_debug_server`) for every
/// later connection, as the VS Code client does per session.
pub fn start(
    adapter_port: u16,
    reopen: impl FnMut() -> io::Result<u16> + Send + 'static,
) -> io::Result<u16> {
    let listener = tcp::bind_loopback()?;
    let port = listener.local_addr()?.port();
    thread::Builder::new()
        .name("intellij-dap-relay".into())
        .spawn(move || {
            if let Err(error) = serve(listener, adapter_port, reopen, ACCEPT_TIMEOUT) {
                lsp_warn!("IntelliJ debug relay ended: {error}");
            }
        })?;
    Ok(port)
}

fn serve(
    listener: TcpListener,
    adapter_port: u16,
    mut reopen: impl FnMut() -> io::Result<u16>,
    idle_timeout: Duration,
) -> io::Result<()> {
    let sessions = Arc::new(Sessions::new());
    let keep_listening = || sessions.keep_listening(idle_timeout);
    let Some(first) = tcp::accept_while(&listener, keep_listening)? else {
        return Ok(());
    };
    spawn_session(first, adapter_port, &sessions)?;
    while let Some(editor) = tcp::accept_while(&listener, keep_listening)? {
        match reopen() {
            Ok(port) => spawn_session(editor, port, &sessions)?,
            Err(error) => {
                lsp_warn!("IntelliJ debug relay cannot restart the session: {error}");
                let _ = editor.shutdown(Shutdown::Both);
            }
        }
    }
    Ok(())
}

/// Running relay sessions. The relay keeps listening for restarts while one
/// runs, and for [`ACCEPT_TIMEOUT`] after the last one ended.
struct Sessions {
    active: AtomicUsize,
    idle_since: Mutex<Instant>,
}

impl Sessions {
    fn new() -> Self {
        Self {
            active: AtomicUsize::new(0),
            idle_since: Mutex::new(Instant::now()),
        }
    }

    fn keep_listening(&self, idle_timeout: Duration) -> bool {
        self.active.load(Ordering::Acquire) > 0
            || self.idle_since.lock().unwrap().elapsed() < idle_timeout
    }

    fn begin(&self) {
        self.active.fetch_add(1, Ordering::AcqRel);
    }

    fn end(&self) {
        *self.idle_since.lock().unwrap() = Instant::now();
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

fn spawn_session(editor: TcpStream, adapter_port: u16, sessions: &Arc<Sessions>) -> io::Result<()> {
    let sessions = Arc::clone(sessions);
    sessions.begin();
    let spawned = thread::Builder::new()
        .name("intellij-dap-session".into())
        .spawn({
            let sessions = Arc::clone(&sessions);
            move || {
                if let Err(error) = relay_session(editor, adapter_port) {
                    lsp_warn!("IntelliJ debug session relay ended: {error}");
                }
                sessions.end();
            }
        });
    if spawned.is_err() {
        sessions.end();
    }
    spawned.map(|_| ())
}

fn relay_session(editor: TcpStream, adapter_port: u16) -> io::Result<()> {
    editor.set_nonblocking(false)?;
    let adapter = TcpStream::connect(("localhost", adapter_port))?;
    tcp::relay(
        &editor,
        &adapter,
        || pump(&editor, &adapter, Direction::ToAdapter),
        || pump(&adapter, &editor, Direction::ToEditor),
    )
}

#[derive(Clone, Copy)]
enum Direction {
    ToAdapter,
    ToEditor,
}

fn pump(from: &TcpStream, mut to: &TcpStream, direction: Direction) -> io::Result<()> {
    let mut reader = LspReader::new(io::BufReader::new(from));
    while let Some(raw) = reader.read_message()? {
        let out = rewrite_message(raw, direction);
        to.write_all(&out)?;
        to.flush()?;
    }
    Ok(())
}

/// Rewrites a `Source.path`, given the library cache root.
type PathRewrite = fn(&str, Option<&Path>) -> Option<String>;

fn rewrite_message(raw: Vec<u8>, direction: Direction) -> Vec<u8> {
    let root = library_sources::cache_root();
    let (marker, rewrite): (&[u8], PathRewrite) = match direction {
        Direction::ToEditor => (b"\"source", editor_path),
        Direction::ToAdapter => (
            proxy_common::contract::LIBRARY_SOURCES_DIR.as_bytes(),
            adapter_path,
        ),
    };
    if !contains_subslice(&raw, marker) {
        return raw;
    }
    let Some(mut message) = parse_lsp_content(&raw) else {
        return raw;
    };
    if rewrite_sources(&mut message, &mut |path| rewrite(path, root)) {
        encode_lsp(&message).into_bytes()
    } else {
        raw
    }
}

/// Apply `rewrite` to the `path` of every DAP `Source` object: values under
/// a `source` key and elements of a `sources` array.
fn rewrite_sources(value: &mut Value, rewrite: &mut impl FnMut(&str) -> Option<String>) -> bool {
    let mut changed = false;
    match value {
        Value::Object(map) => {
            for (key, child) in map.iter_mut() {
                match (key.as_str(), &mut *child) {
                    ("source", Value::Object(_)) => changed |= rewrite_path(child, rewrite),
                    ("sources", Value::Array(sources)) => {
                        for source in sources.iter_mut() {
                            changed |= rewrite_path(source, rewrite);
                        }
                    }
                    _ => {}
                }
                changed |= rewrite_sources(child, rewrite);
            }
        }
        Value::Array(values) => {
            for value in values {
                changed |= rewrite_sources(value, rewrite);
            }
        }
        _ => {}
    }
    changed
}

fn rewrite_path(source: &mut Value, rewrite: &mut impl FnMut(&str) -> Option<String>) -> bool {
    match source.get_mut("path") {
        Some(Value::String(path)) => json_walk::replace_string(path, rewrite),
        _ => false,
    }
}

/// Adapter → editor: a URI becomes an absolute file path.
fn editor_path(path: &str, root: Option<&Path>) -> Option<String> {
    let file_uri = if path.starts_with("file://") {
        path.to_string()
    } else if path.starts_with("jar:") {
        library_sources::materialize_uri(path, root?)?
    } else {
        return None;
    };
    file_uri_to_path(&file_uri).map(|path| path.to_string_lossy().into_owned())
}

/// Editor → adapter: an extracted library file becomes its `jar:` URI.
fn adapter_path(path: &str, root: Option<&Path>) -> Option<String> {
    library_sources::jar_uri_for_cached(Path::new(path), root?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rewrite_to_editor(mut message: Value) -> Value {
        rewrite_sources(&mut message, &mut |path| editor_path(path, None));
        message
    }

    #[test]
    fn file_uris_in_stack_frames_become_paths() {
        let message = rewrite_to_editor(json!({
            "type": "response", "command": "stackTrace",
            "body": { "stackFrames": [
                { "id": 7, "name": "main", "line": 7, "column": 1,
                  "source": { "name": "App.java", "path": "file:///Users/me/p/src/App%20One.java" } },
                { "id": 8, "name": "run", "line": 1, "column": 1,
                  "source": { "name": "Native.java", "sourceReference": 3 } }
            ]}
        }));
        assert_eq!(
            message["body"]["stackFrames"][0]["source"]["path"],
            json!("/Users/me/p/src/App One.java")
        );
        assert_eq!(
            message["body"]["stackFrames"][1]["source"].get("path"),
            None
        );
    }

    #[test]
    fn loaded_sources_and_breakpoint_events_are_rewritten() {
        let message = rewrite_to_editor(json!({
            "type": "response", "command": "loadedSources",
            "body": { "sources": [{ "name": "A.java", "path": "file:///p/A.java" }] }
        }));
        assert_eq!(message["body"]["sources"][0]["path"], json!("/p/A.java"));

        let message = rewrite_to_editor(json!({
            "type": "event", "event": "breakpoint",
            "body": { "breakpoint": { "verified": true, "source": { "path": "file:///p/B.java" } } }
        }));
        assert_eq!(
            message["body"]["breakpoint"]["source"]["path"],
            json!("/p/B.java")
        );
    }

    #[test]
    fn plain_paths_and_other_strings_are_untouched() {
        let original = json!({
            "type": "event", "event": "output",
            "body": { "output": "see file:///p/A.java", "source": { "path": "/p/A.java" } }
        });
        assert_eq!(rewrite_to_editor(original.clone()), original);
    }

    #[test]
    fn relays_a_session_end_to_end() {
        use std::io::BufReader;

        let adapter = TcpListener::bind("127.0.0.1:0").unwrap();
        let adapter_port = adapter.local_addr().unwrap().port();
        let fake_adapter = thread::spawn(move || {
            let (stream, _) = adapter.accept().unwrap();
            let mut reader = LspReader::new(BufReader::new(&stream));
            let request = parse_lsp_content(&reader.read_message().unwrap().unwrap()).unwrap();
            assert_eq!(request["command"], json!("stackTrace"));
            let response = json!({
                "type": "response", "request_seq": request["seq"], "command": "stackTrace",
                "body": { "stackFrames": [{ "id": 1, "line": 3, "column": 1,
                    "source": { "path": "file:///p/App.java" } }] }
            });
            (&stream)
                .write_all(encode_lsp(&response).as_bytes())
                .unwrap();
        });

        let relay_port = start(adapter_port, || Err(io::Error::other("no restart"))).unwrap();
        let editor = TcpStream::connect(("127.0.0.1", relay_port)).unwrap();
        let request = json!({ "seq": 1, "type": "request", "command": "stackTrace" });
        (&editor)
            .write_all(encode_lsp(&request).as_bytes())
            .unwrap();
        let mut reader = LspReader::new(BufReader::new(&editor));
        let response = parse_lsp_content(&reader.read_message().unwrap().unwrap()).unwrap();
        assert_eq!(
            response["body"]["stackFrames"][0]["source"]["path"],
            json!("/p/App.java")
        );
        fake_adapter.join().unwrap();
    }

    #[test]
    fn reconnects_get_a_fresh_adapter() {
        use std::sync::mpsc;

        // Each fake adapter accepts one session and reports it.
        let (sessions, received) = mpsc::channel();
        let fake_adapter = move |label: &'static str| {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let sessions = sessions.clone();
            thread::spawn(move || {
                let (stream, _) = listener.accept().unwrap();
                sessions.send(label).unwrap();
                let _ = stream.shutdown(Shutdown::Both);
            });
            port
        };
        let first = fake_adapter("first");
        let mut second = Some(fake_adapter("second"));
        let relay_port =
            start(first, move || second.take().ok_or(io::Error::other("once"))).unwrap();

        for expected in ["first", "second"] {
            let editor = TcpStream::connect(("127.0.0.1", relay_port)).unwrap();
            assert_eq!(
                received.recv_timeout(Duration::from_secs(5)).unwrap(),
                expected
            );
            drop(editor);
        }
    }

    #[test]
    fn stops_listening_once_idle() {
        let adapter = TcpListener::bind("127.0.0.1:0").unwrap();
        let adapter_port = adapter.local_addr().unwrap().port();
        let fake_adapter = thread::spawn(move || {
            let (stream, _) = adapter.accept().unwrap();
            let _ = stream.shutdown(Shutdown::Both);
        });
        let listener = tcp::bind_loopback().unwrap();
        let relay_port = listener.local_addr().unwrap().port();
        let relay = thread::spawn(move || {
            serve(
                listener,
                adapter_port,
                || Err(io::Error::other("no restart")),
                Duration::from_millis(200),
            )
        });

        let editor = TcpStream::connect(("127.0.0.1", relay_port)).unwrap();
        fake_adapter.join().unwrap();
        drop(editor);

        let deadline = Instant::now() + Duration::from_secs(5);
        while !relay.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(relay.is_finished(), "relay kept listening after going idle");
        relay.join().unwrap().unwrap();
        assert!(TcpStream::connect(("127.0.0.1", relay_port)).is_err());
    }

    #[test]
    fn unchanged_messages_are_forwarded_byte_for_byte() {
        let raw =
            encode_lsp(&json!({ "type": "event", "event": "stopped", "body": {} })).into_bytes();
        assert_eq!(rewrite_message(raw.clone(), Direction::ToEditor), raw);
    }
}
