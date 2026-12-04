//! "Format Document": Pipes the document through an external formatter.
//!
//! The formatter receives the document on stdin and returns the formatted version on stdout.
//! Which program that is depends on the language of the document. See [`Settings::formatters`].

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};
use std::{env, thread};

use crate::apperr;
use crate::localization::*;
use crate::settings::Settings;
use crate::state::State;

/// In the command line of a formatter, this is replaced with the path of the document.
/// Arguments containing it are dropped if the document has no path yet.
const FILE_PLACEHOLDER: &str = "${file}";

/// Formatters run synchronously. If one hangs, we don't want to hang with it forever.
const TIMEOUT: Duration = Duration::from_secs(15);

/// The formatters that work without any configuration, as long as the program can be found.
/// `edit-csfmt` lives in `tools/edit-csfmt` and is expected next to our own executable.
const DEFAULT_FORMATTERS: &[(&str, &[&str])] = &[("csharp", &["edit-csfmt", FILE_PLACEHOLDER])];

/// Formats the active document. Does nothing if there's no document.
pub fn format_document(state: &mut State) -> apperr::Result<()> {
    let Some(doc) = state.documents.active() else {
        return Ok(());
    };

    let language = doc.buffer.borrow().language().map_or("", |lang| lang.id);
    let Some(command_line) = find_formatter(language) else {
        return Err(apperr::Error::Formatter(loc(LocId::ErrorNoFormatter).to_string()));
    };

    let mut command = Command::new(resolve_program(&command_line[0]));
    for arg in &command_line[1..] {
        if !arg.contains(FILE_PLACEHOLDER) {
            command.arg(arg);
        } else if let Some(path) = &doc.path {
            command.arg(arg.replace(FILE_PLACEHOLDER, &path.to_string_lossy()));
        }
    }
    // Formatters often look for their configuration relative to the working directory.
    if let Some(dir) = doc.path.as_deref().and_then(Path::parent) {
        command.current_dir(dir);
    }

    let input = {
        let tb = doc.buffer.borrow();
        let mut input = Vec::with_capacity(tb.text_length());
        while let chunk = tb.read_forward(input.len())
            && !chunk.is_empty()
        {
            input.extend_from_slice(chunk);
        }
        input
    };
    let input_was_empty = input.iter().all(u8::is_ascii_whitespace);

    let program = &command_line[0];
    let fail = |msg: &str| apperr::Error::Formatter(format!("{program}: {msg}"));

    let (status, stdout, stderr) = run(command, input).map_err(|err| fail(&err.to_string()))?;

    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr);
        let stderr = stderr.trim();
        return Err(if stderr.is_empty() { fail(&status.to_string()) } else { fail(stderr) });
    }
    // A formatter that returns nothing for something is broken. Don't let it wipe the document.
    if !input_was_empty && stdout.iter().all(u8::is_ascii_whitespace) {
        return Err(fail("no output"));
    }
    if str::from_utf8(&stdout).is_err() {
        return Err(fail("output is not UTF-8"));
    }

    doc.buffer.borrow_mut().replace_contents(&stdout);
    Ok(())
}

fn find_formatter(language: &str) -> Option<Vec<String>> {
    if language.is_empty() {
        return None;
    }

    let settings = Settings::borrow();
    if let Some((_, command_line)) = settings.formatters.iter().find(|(id, _)| id == language) {
        return Some(command_line.clone());
    }

    DEFAULT_FORMATTERS
        .iter()
        .find(|(id, _)| *id == language)
        .map(|(_, command_line)| command_line.iter().map(|s| s.to_string()).collect())
}

/// A bare program name is first looked up next to our own executable and otherwise
/// left as is, which makes the OS search the `PATH`. Paths are taken as they are.
fn resolve_program(program: &str) -> PathBuf {
    if !program.contains(['/', '\\'])
        && let Ok(exe) = env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let mut candidate = dir.join(program);
        if cfg!(windows) && candidate.extension().is_none() {
            candidate.set_extension("exe");
        }
        if candidate.is_file() {
            return candidate;
        }
    }

    PathBuf::from(program)
}

/// Runs `command`, feeds it `input` and returns its exit status, stdout and stderr.
fn run(mut command: Command, input: Vec<u8>) -> io::Result<(ExitStatus, Vec<u8>, Vec<u8>)> {
    let mut child =
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;

    // All 3 pipes need to be serviced at the same time, or we may end up in a deadlock where
    // the child waits for us to read its output, while we wait for it to read our input.
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();

    let writer = thread::spawn(move || {
        // If the child exits early this fails. Its exit status will tell why.
        let _ = stdin.write_all(&input);
    });
    let stdout = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let stderr = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf);
        buf
    });

    let deadline = Instant::now() + TIMEOUT;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break Ok(status);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break Err(io::Error::new(io::ErrorKind::TimedOut, "timed out"));
        }
        thread::sleep(Duration::from_millis(2));
    };

    // The child is gone at this point, so the pipes are closed and the threads finish.
    let _ = writer.join();
    let stdout = stdout.join().unwrap_or_default();
    let stderr = stderr.join().unwrap_or_default();

    Ok((status?, stdout, stderr))
}

#[cfg(test)]
mod tests {
    use super::*;

    // `sort` exists on all platforms we care about, reads stdin and writes stdout.
    #[test]
    fn test_run_pipes_input_and_output() {
        // Large enough to fill up the pipe buffers, which is where deadlocks would show up.
        let mut input = Vec::new();
        for i in (0..50_000).rev() {
            input.extend_from_slice(format!("{i:05}\n").as_bytes());
        }

        let (status, stdout, _) = run(Command::new("sort"), input).unwrap();
        assert!(status.success());

        let stdout = String::from_utf8(stdout).unwrap();
        let mut lines = stdout.lines();
        assert_eq!(lines.next(), Some("00000"));
        assert_eq!(lines.next_back(), Some("49999"));
        assert_eq!(stdout.lines().count(), 50_000);
    }

    #[test]
    fn test_run_missing_program() {
        let err = run(Command::new("edit-this-program-does-not-exist"), Vec::new()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn test_resolve_program() {
        // Paths are left alone, and so are names that aren't next to our executable.
        assert_eq!(resolve_program("some/dir/tool"), PathBuf::from("some/dir/tool"));
        assert_eq!(resolve_program("edit-nope"), PathBuf::from("edit-nope"));
    }
}
