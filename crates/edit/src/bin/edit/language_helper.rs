//! Semantic syntax highlighting via an external language helper.
//!
//! The built-in highlighter only knows the syntax of a language. For C# we can do better
//! by asking `edit-csls` (see `tools/edit-csls`), which loads the project a file belongs to
//! and tells us what every identifier refers to, like Visual Studio does.
//!
//! The helper is started when the first C# document is shown and then kept running.
//! Whenever the active document changes, its contents are sent to the helper, and the
//! answer is applied once it arrives. Until then, and if there is no helper, the built-in
//! highlighter is used. There's at most one request in flight at any time.
//!
//! Two threads move the bytes to and from the helper, so that neither a slow helper
//! nor a large document can block the UI. [`update`] is polled by the main loop.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::{env, thread};

use edit::buffer::{Diagnostic, DiagnosticSeverity, SemanticKind, SemanticSpan};
use edit::helpers::CoordType;

use crate::settings::Settings;
use crate::state::State;

/// The language ID and helper program we support.
const LANGUAGE: &str = "csharp";
const PROGRAM: &str = "edit-csls";

/// What [`update`] found out.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Update {
    /// Nothing to do.
    Idle,
    /// A request is in flight. Call `update` again soon.
    Waiting,
    /// Something visible changed. The UI should be redrawn.
    Changed,
}

enum Message {
    Status(String),
    Result {
        key: usize,
        version: u64,
        spans: Vec<(CoordType, SemanticSpan)>,
    },
    /// Always follows a `Result` and concludes the answer to a request.
    Diagnostics {
        key: usize,
        version: u64,
        diagnostics: Vec<(CoordType, Diagnostic)>,
    },
    /// The helper couldn't answer the request.
    Failed,
}

pub struct LanguageHelper {
    child: Child,
    requests: Sender<Vec<u8>>,
    messages: Receiver<Message>,
    /// Whether we're waiting for the answer to the last request.
    in_flight: bool,
    /// The document and its version that the last request was for.
    last_request: (usize, u64),
}

impl Drop for LanguageHelper {
    fn drop(&mut self) {
        // It would exit by itself once its stdin is closed, but not while it's busy.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl LanguageHelper {
    fn spawn() -> Option<Self> {
        let mut command = Command::new(find_program());
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());

        // The helper and the processes it starts must not get to write to our terminal.
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x08000000;
            command.creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = command.spawn().ok()?;
        let mut stdin = child.stdin.take()?;
        let stdout = child.stdout.take()?;

        let (requests, requests_rx) = mpsc::channel::<Vec<u8>>();
        let (messages_tx, messages) = mpsc::channel();

        thread::spawn(move || {
            for request in requests_rx {
                if stdin.write_all(&request).and_then(|_| stdin.flush()).is_err() {
                    break;
                }
            }
        });
        thread::spawn(move || {
            // If the helper dies, the channel closes, which tells the main thread about it.
            let _ = read_messages(BufReader::new(stdout), messages_tx);
        });

        Some(Self { child, requests, messages, in_flight: false, last_request: (0, 0) })
    }
}

/// The helper is expected next to our own executable, either directly or in a
/// directory of its own (it consists of many files), and otherwise in the `PATH`.
fn find_program() -> PathBuf {
    // Mostly for development: Use a helper that lives somewhere else.
    if let Some(path) = env::var_os("EDIT_CSLS") {
        return PathBuf::from(path);
    }

    let name = if cfg!(windows) { format!("{PROGRAM}.exe") } else { PROGRAM.to_string() };

    if let Ok(exe) = env::current_exe()
        && let Some(dir) = exe.parent()
    {
        for candidate in [dir.join(PROGRAM).join(&name), dir.join(&name)] {
            if candidate.is_file() {
                return candidate;
            }
        }
    }

    PathBuf::from(PROGRAM)
}

/// Parses the output of the helper. See `tools/edit-csls/Program.cs` for the protocol.
fn read_messages(mut reader: impl BufRead, messages: Sender<Message>) -> Option<()> {
    let mut line = String::new();

    loop {
        line.clear();
        if reader.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let text = line.trim_end_matches(['\r', '\n']);

        let message = if let Some(status) = text.strip_prefix("status") {
            Message::Status(status.trim_start().to_string())
        } else if text.starts_with("failed") {
            Message::Failed
        } else if let Some(args) = text.strip_prefix("result ") {
            let mut args = args.split(' ');
            let key = args.next()?.parse().ok()?;
            let version = args.next()?.parse().ok()?;
            let count: usize = args.next()?.parse().ok()?;

            let mut spans = Vec::with_capacity(count);
            for _ in 0..count {
                line.clear();
                if reader.read_line(&mut line).ok()? == 0 {
                    return None;
                }

                let mut fields = line.split_ascii_whitespace();
                let y = fields.next()?.parse().ok()?;
                let start = fields.next()?.parse().ok()?;
                let end = fields.next()?.parse().ok()?;
                let kind: u8 = fields.next()?.parse().ok()?;

                // Kinds we don't know (yet) are drawn as plain text.
                if let Some(kind) = SemanticKind::from_u8(kind) {
                    spans.push((y, SemanticSpan { start, end, kind }));
                }
            }

            Message::Result { key, version, spans }
        } else if let Some(args) = text.strip_prefix("diagnostics ") {
            let mut args = args.split(' ');
            let key = args.next()?.parse().ok()?;
            let version = args.next()?.parse().ok()?;
            let count: usize = args.next()?.parse().ok()?;

            let mut diagnostics = Vec::with_capacity(count);
            for _ in 0..count {
                line.clear();
                if reader.read_line(&mut line).ok()? == 0 {
                    return None;
                }

                // The message is the rest of the line and may contain spaces.
                let mut fields = line.trim_end_matches(['\r', '\n']).splitn(5, ' ');
                let y = fields.next()?.parse().ok()?;
                let start = fields.next()?.parse().ok()?;
                let end = fields.next()?.parse().ok()?;
                let severity = match fields.next()? {
                    "2" => DiagnosticSeverity::Error,
                    _ => DiagnosticSeverity::Warning,
                };
                let message = fields.next().unwrap_or("").to_string();

                diagnostics.push((y, Diagnostic { start, end, severity, message }));
            }

            Message::Diagnostics { key, version, diagnostics }
        } else {
            continue;
        };

        messages.send(message).ok()?;
    }
}

fn encode_request(key: usize, version: u64, path: &str, text_len: usize) -> Vec<u8> {
    let mut request = Vec::with_capacity(64 + path.len() + text_len);
    let _ = writeln!(request, "classify {key} {version} {} {text_len}", path.len());
    request.extend_from_slice(path.as_bytes());
    request
}

/// Applies answers of the helper and sends it the active document if that has changed.
pub fn update(state: &mut State) -> Update {
    let mut update = Update::Idle;

    // Apply whatever the helper has sent us since the last time.
    if let Some(helper) = &mut state.language_helper {
        loop {
            match helper.messages.try_recv() {
                Ok(Message::Status(status)) => {
                    state.language_helper_status = status;
                    update = Update::Changed;
                }
                Ok(Message::Failed) => helper.in_flight = false,
                Ok(Message::Diagnostics { key, version, diagnostics }) => {
                    helper.in_flight = false;

                    let doc =
                        state.documents.iter().find(|doc| Rc::as_ptr(&doc.buffer) as usize == key);
                    if let Some(doc) = doc
                        && doc.buffer.borrow_mut().set_diagnostics(version, &diagnostics)
                    {
                        update = Update::Changed;
                    }
                }
                Ok(Message::Result { key, version, spans }) => {
                    // The request is only done once the diagnostics have arrived as well.
                    let doc =
                        state.documents.iter().find(|doc| Rc::as_ptr(&doc.buffer) as usize == key);
                    if let Some(doc) = doc
                        && doc.buffer.borrow_mut().set_semantic_highlights(version, &spans)
                    {
                        update = Update::Changed;
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    // The helper is gone. We don't try again, as it'd likely just repeat.
                    state.language_helper = None;
                    state.language_helper_unavailable = true;
                    state.language_helper_status.clear();
                    return Update::Changed;
                }
            }
        }
    }

    if state.language_helper_unavailable || !Settings::borrow().semantic_highlighting {
        return update;
    }

    let Some(doc) = state.documents.active() else {
        return update;
    };

    let request = {
        let tb = doc.buffer.borrow();
        if tb.language().is_none_or(|lang| lang.id != LANGUAGE) {
            return update;
        }

        let id = (Rc::as_ptr(&doc.buffer) as usize, tb.content_version());
        match &state.language_helper {
            Some(helper) if helper.in_flight => return Update::Waiting.max_with(update),
            Some(helper) if helper.last_request == id => return update,
            _ => {}
        }

        let path = doc.path.as_ref().map(|p| p.to_string_lossy()).unwrap_or_default();
        let mut request = encode_request(id.0, id.1, &path, tb.text_length());
        let header_len = request.len();
        while let chunk = tb.read_forward(request.len() - header_len)
            && !chunk.is_empty()
        {
            request.extend_from_slice(chunk);
        }
        (id, request)
    };

    if state.language_helper.is_none() {
        state.language_helper = LanguageHelper::spawn();
    }
    let Some(helper) = &mut state.language_helper else {
        state.language_helper_unavailable = true;
        return update;
    };

    let (id, request) = request;
    if helper.requests.send(request).is_ok() {
        helper.in_flight = true;
        helper.last_request = id;
        return Update::Waiting.max_with(update);
    }

    update
}

impl Update {
    /// Combines what two sources have to say: A redraw is needed if either
    /// of them needs one, and otherwise we wait if either of them waits.
    pub fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Update::Changed, _) | (_, Update::Changed) => Update::Changed,
            (Update::Waiting, _) | (_, Update::Waiting) => Update::Waiting,
            _ => Update::Idle,
        }
    }

    /// `Changed` wins over everything, because it's the only one that asks for a redraw.
    fn max_with(self, other: Self) -> Self {
        if other == Update::Changed { other } else { self }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_read_messages() {
        let input = "status C#: loading x.csproj…\n\
                     result 42 7 3\n0 0 5 1\n0 6 9 8\n2 4 8 200\n\
                     garbage\n\
                     failed 42 8\n\
                     status\n\
                     diagnostics 42 7 2\n3 4 9 2 CS0103: The name 'x' does not exist\n5 0 1 1 CS0219\n";
        let (tx, rx) = mpsc::channel();
        assert!(read_messages(input.as_bytes(), tx).is_none());

        let messages: Vec<Message> = rx.try_iter().collect();
        assert_eq!(messages.len(), 5);

        let Message::Diagnostics { key, version, diagnostics } = &messages[4] else {
            panic!("expected diagnostics");
        };
        assert_eq!((*key, *version), (42, 7));
        assert_eq!(
            diagnostics,
            &[
                (
                    3,
                    Diagnostic {
                        start: 4,
                        end: 9,
                        severity: DiagnosticSeverity::Error,
                        message: "CS0103: The name 'x' does not exist".to_string(),
                    }
                ),
                (
                    5,
                    Diagnostic {
                        start: 0,
                        end: 1,
                        severity: DiagnosticSeverity::Warning,
                        message: "CS0219".to_string(),
                    }
                ),
            ]
        );

        assert!(matches!(&messages[0], Message::Status(s) if s == "C#: loading x.csproj…"));
        let Message::Result { key, version, spans } = &messages[1] else {
            panic!("expected a result");
        };
        assert_eq!((*key, *version), (42, 7));
        // The span with the unknown kind 200 is dropped.
        assert_eq!(
            spans,
            &[
                (0, SemanticSpan { start: 0, end: 5, kind: SemanticKind::Keyword }),
                (0, SemanticSpan { start: 6, end: 9, kind: SemanticKind::Class }),
            ]
        );
        assert!(matches!(&messages[2], Message::Failed));
        assert!(matches!(&messages[3], Message::Status(s) if s.is_empty()));
    }

    // The whole round trip with the real helper, which must have been built for this:
    //   EDIT_CSLS=<path to edit-csls> EDIT_CSLS_TEST_FILE=<path to a .cs file>
    //   cargo test -p edit --bin edit -- --ignored test_round_trip
    #[test]
    #[ignore = "needs a built edit-csls"]
    fn test_round_trip() {
        let file = env::var_os("EDIT_CSLS_TEST_FILE").expect("EDIT_CSLS_TEST_FILE is not set");
        let mut state = State::new().unwrap();
        state.documents.add_file_path(std::path::Path::new(&file)).unwrap();

        let start = std::time::Instant::now();
        let mut changes = 0;
        while !state.documents.active().unwrap().buffer.borrow().has_semantic_highlights() {
            assert!(
                start.elapsed().as_secs() < 120,
                "timed out; status: {:?}",
                state.language_helper_status
            );
            assert!(!state.language_helper_unavailable, "the helper couldn't be started or died");
            if update(&mut state) == Update::Changed {
                changes += 1;
            }
            thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(changes > 0);
        eprintln!(
            "highlights after {:?}; status: {:?}",
            start.elapsed(),
            state.language_helper_status
        );

        // The diagnostics follow the highlights. This file has none.
        while update(&mut state) != Update::Idle {
            assert!(start.elapsed().as_secs() < 120, "timed out waiting for the diagnostics");
            thread::sleep(std::time::Duration::from_millis(5));
        }
        let doc = state.documents.active().unwrap();
        assert_eq!(doc.buffer.borrow().diagnostic_counts(), (0, 0));

        // Once it's answered, there's nothing left to do until the document changes...
        assert!(update(&mut state) == Update::Idle);

        // ...which results in another request, and eventually in another answer.
        // This time with an error and a warning in it.
        let doc = state.documents.active().unwrap();
        let y = {
            let mut tb = doc.buffer.borrow_mut();
            tb.cursor_move_to_logical(edit::helpers::Point::MAX);
            tb.write_raw(b"\nint unused = 5; var z = undefinedName;\n");
            tb.cursor_logical_pos().y - 1
        };
        assert!(update(&mut state) == Update::Waiting);

        let start = std::time::Instant::now();
        while update(&mut state) != Update::Idle {
            assert!(start.elapsed().as_secs() < 30, "timed out waiting for the second answer");
            thread::sleep(std::time::Duration::from_millis(5));
        }
        eprintln!("second answer after {:?}", start.elapsed());

        let doc = state.documents.active().unwrap();
        let mut tb = doc.buffer.borrow_mut();
        assert_eq!(tb.diagnostic_counts(), (1, 1));

        // On the name that doesn't exist, the error about it is what's reported.
        tb.cursor_move_to_logical(edit::helpers::Point { x: 26, y });
        let diagnostic = tb.diagnostic_at_cursor().unwrap();
        assert_eq!(diagnostic.severity, DiagnosticSeverity::Error);
        assert!(diagnostic.message.starts_with("CS0103"), "{}", diagnostic.message);
        eprintln!("diagnostic at cursor: {}", diagnostic.message);

        // Lines without diagnostics have nothing to report.
        tb.cursor_move_to_logical(edit::helpers::Point { x: 0, y: 0 });
        assert!(tb.diagnostic_at_cursor().is_none());
    }

    #[test]
    fn test_encode_request() {
        let request = encode_request(42, 7, "C:\\a.cs", 100);
        assert_eq!(request, b"classify 42 7 7 100\nC:\\a.cs");
    }
}
