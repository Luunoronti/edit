//! Building and running the project of the active document.
//!
//! "Build" runs `dotnet build` in the background and collects the errors and warnings it
//! prints. They're shown in a dialog from which one can jump to their location.
//!
//! "Run" needs the terminal for the program, and so the editor steps aside for as long as it
//! runs: It leaves the alternate screen, lets `dotnet run` take over, and comes back after.
//! That part lives in `main.rs`, because it involves the terminal setup. See `run_project`.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::{fs, thread};

use edit::arena::arena_format;
use edit::framebuffer::IndexedColor;
use edit::helpers::*;
use edit::tui::*;

use crate::apperr;
use crate::language_helper::Update;
use crate::localization::*;
use crate::state::*;

/// An error or warning printed by the build.
#[derive(Debug, PartialEq, Eq)]
pub struct BuildProblem {
    /// The file it's about, which is the project file if it isn't about any source file.
    pub path: PathBuf,
    /// 1-based, or 0 if unknown.
    pub line: CoordType,
    pub column: CoordType,
    pub is_error: bool,
    /// The diagnostic ID and text, e.g. "CS0103: The name 'x' does not exist".
    pub message: String,
}

pub struct BuildResults {
    pub succeeded: bool,
    pub problems: Vec<BuildProblem>,
    /// The last lines of the build output, for failures that we couldn't make sense of.
    pub output_tail: Vec<String>,
}

pub struct BuildJob {
    results: Receiver<BuildResults>,
}

/// Finds the project that `path` belongs to: The closest
/// `.csproj` in its directory or any of the parent directories.
pub fn find_project(path: &Path) -> Option<PathBuf> {
    let mut dir = path.parent();
    while let Some(d) = dir {
        let mut projects: Vec<PathBuf> = fs::read_dir(d)
            .ok()?
            .flatten()
            .map(|entry| entry.path())
            .filter(|p| p.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("csproj")))
            .collect();
        projects.sort();
        if let Some(project) = projects.into_iter().next() {
            return Some(project);
        }
        dir = d.parent();
    }
    None
}

/// The project of the active document. Building and running both work on what's on disk,
/// and so this also saves all modified documents, like Visual Studio does.
pub fn prepare_project(state: &mut State) -> apperr::Result<PathBuf> {
    let project = state
        .documents
        .active()
        .and_then(|doc| doc.path.as_deref())
        .and_then(find_project)
        .ok_or_else(|| apperr::Error::Formatter(loc(LocId::ErrorNoProject).to_string()))?;

    for doc in state.documents.iter_mut() {
        if doc.path.is_some() && doc.buffer.borrow().is_dirty() {
            doc.save(None)?;
        }
    }

    Ok(project)
}

/// Runs the project in the terminal, which must have been handed over to us for that.
pub fn run_in_terminal(project: &Path) -> Result<ExitStatus, String> {
    let mut command = Command::new("dotnet");
    command.arg("run").arg("--project").arg(project);
    if let Some(dir) = project.parent() {
        command.current_dir(dir);
    }
    command.status().map_err(|err| format!("dotnet: {err}"))
}

/// The breakpoints of all open documents, as (file name, 1-based line) pairs.
///
/// It's just the file name, because that's all the debugger accepts on Windows: It
/// trips over the colon of a drive letter. It matches files by the end of their path.
pub fn collect_breakpoints(state: &State) -> Vec<(String, CoordType)> {
    let mut breakpoints = Vec::new();
    for doc in state.documents.iter() {
        if doc.path.is_some() {
            for &line in doc.buffer.borrow().breakpoints() {
                breakpoints.push((doc.filename.clone(), line + 1));
            }
        }
    }
    breakpoints
}

/// Builds the project and runs it under the debugger (netcoredbg) in the terminal, which
/// must have been handed over to us for that. The debugger is used via its own command
/// line: We only tell it where the breakpoints are and to start the program.
pub fn debug_in_terminal(
    project: &Path,
    breakpoints: &[(String, CoordType)],
) -> Result<ExitStatus, String> {
    let dir = project.parent().unwrap_or(Path::new("."));

    // The debugger needs the program to exist. This also shows build errors to the user.
    let status = Command::new("dotnet")
        .arg("build")
        .arg(project)
        .arg("--nologo")
        .current_dir(dir)
        .status()
        .map_err(|err| format!("dotnet: {err}"))?;
    if !status.success() {
        return Err(loc(LocId::BuildStatusFailed).to_string());
    }

    // Ask MSBuild where it has put the program.
    let output = Command::new("dotnet")
        .arg("msbuild")
        .arg(project)
        .arg("-getProperty:TargetPath")
        .current_dir(dir)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|err| format!("dotnet: {err}"))?;
    let target = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if target.is_empty() {
        return Err("dotnet msbuild: TargetPath is empty".to_string());
    }

    edit::sys::write_stdout(&format!("\r\n{}\r\n\r\n", loc(LocId::DebugHint)));

    let mut command = Command::new(find_debugger());
    command.arg("--interpreter=cli");
    for (file, line) in breakpoints {
        command.arg("-ex").arg(format!("break {file}:{line}"));
    }
    command.args(["-ex", "run", "--", "dotnet"]).arg(target).current_dir(dir);
    command.status().map_err(|err| format!("netcoredbg: {err}"))
}

/// The debugger is expected next to our own executable, either directly
/// or in a directory of its own, and otherwise in the `PATH`.
fn find_debugger() -> PathBuf {
    // Mostly for development: Use a debugger that lives somewhere else.
    if let Some(path) = std::env::var_os("EDIT_NETCOREDBG") {
        return PathBuf::from(path);
    }

    let name = if cfg!(windows) { "netcoredbg.exe" } else { "netcoredbg" };

    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        for candidate in [dir.join("netcoredbg").join(name), dir.join(name)] {
            if candidate.is_file() {
                return candidate;
            }
        }
    }

    PathBuf::from("netcoredbg")
}

/// Starts building the project of the active document, unless a build is already running.
pub fn start(state: &mut State) -> apperr::Result<()> {
    if state.build_job.is_some() {
        return Ok(());
    }

    let project = prepare_project(state)?;
    let name = project.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let (tx, results) = mpsc::channel();

    thread::spawn(move || {
        let _ = tx.send(build(&project));
    });

    state.build_job = Some(BuildJob { results });
    state.build_status = format!("{} {name}…", loc(LocId::BuildStatusBuilding));
    Ok(())
}

fn build(project: &Path) -> BuildResults {
    let mut command = Command::new("dotnet");
    command
        .arg("build")
        .arg(project)
        // One line per problem, no summary that repeats them, and no fancy terminal output.
        .args(["--nologo", "-v:m", "-clp:NoSummary", "-tl:off"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(dir) = project.parent() {
        command.current_dir(dir);
    }

    // The build and the processes it leaves behind must not get to write to our terminal.
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        command.creation_flags(CREATE_NO_WINDOW);
    }

    match command.output() {
        Ok(output) => {
            let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
            text.push_str(&String::from_utf8_lossy(&output.stderr));

            let problems = parse_problems(&text, project);
            let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
            let output_tail =
                lines[lines.len().saturating_sub(20)..].iter().map(|l| l.to_string()).collect();

            BuildResults { succeeded: output.status.success(), problems, output_tail }
        }
        Err(err) => BuildResults {
            succeeded: false,
            problems: Vec::new(),
            output_tail: vec![format!("dotnet: {err}")],
        },
    }
}

/// Extracts the errors and warnings from the output of MSBuild. They look like this:
///
/// ```text
/// C:\dir\File.cs(12,34): error CS0103: The name 'x' does not exist [C:\dir\App.csproj]
/// C:\dir\App.csproj : warning NU1701: Package 'Foo' was restored using ... [C:\dir\App.csproj]
/// ```
fn parse_problems(output: &str, project: &Path) -> Vec<BuildProblem> {
    let mut problems: Vec<BuildProblem> = Vec::new();

    for line in output.lines() {
        let line = line.trim();

        let (location, is_error, rest) = if let Some((l, r)) = line.split_once(": error ") {
            (l, true, r)
        } else if let Some((l, r)) = line.split_once(": warning ") {
            (l, false, r)
        } else {
            continue;
        };

        // Strip the " [project]" suffix.
        let message = match rest.rfind(" [") {
            Some(idx) if rest.ends_with(']') => &rest[..idx],
            _ => rest,
        };

        // Split "path(line,column)" up. Some tools add an end position, which we ignore.
        let location = location.trim();
        let (path, line_no, column) = match location.rfind('(') {
            Some(idx) if location.ends_with(')') => {
                let mut numbers =
                    location[idx + 1..location.len() - 1].split(',').map(|n| n.trim().parse());
                match (numbers.next(), numbers.next()) {
                    (Some(Ok(l)), Some(Ok(c))) => (&location[..idx], l, c),
                    (Some(Ok(l)), None) => (&location[..idx], l, 0),
                    _ => (location, 0, 0),
                }
            }
            _ => (location, 0, 0),
        };

        // Problems that aren't about a file ("MSBUILD : error ...") are pinned on the project.
        let path = Path::new(path.trim());
        let path = if path.extension().is_none() {
            project.to_path_buf()
        } else if path.is_absolute() {
            path.to_path_buf()
        } else {
            project.parent().unwrap_or(Path::new("")).join(path)
        };

        let problem = BuildProblem {
            path,
            line: line_no,
            column,
            is_error,
            message: message.trim().to_string(),
        };
        // Multi-targeting and the like can report the same problem more than once.
        if !problems.contains(&problem) {
            problems.push(problem);
        }
    }

    // Errors first, as they're what makes the build fail.
    problems.sort_by_key(|p| !p.is_error);
    problems
}

/// Checks whether the running build has finished. Meant to be polled by the main loop.
pub fn update(state: &mut State) -> Update {
    let Some(job) = &state.build_job else {
        return Update::Idle;
    };

    let results = match job.results.try_recv() {
        Ok(results) => results,
        Err(TryRecvError::Empty) => return Update::Waiting,
        Err(TryRecvError::Disconnected) => {
            BuildResults { succeeded: false, problems: Vec::new(), output_tail: Vec::new() }
        }
    };

    let errors = results.problems.iter().filter(|p| p.is_error).count();
    let warnings = results.problems.len() - errors;

    state.build_job = None;
    state.build_status = if results.succeeded {
        format!("{} (W:{warnings})", loc(LocId::BuildStatusSucceeded))
    } else {
        format!("{} (E:{errors} W:{warnings})", loc(LocId::BuildStatusFailed))
    };
    // If there's anything to look at, show it right away.
    state.wants_build_results = !results.succeeded || !results.problems.is_empty();
    state.build_results = Some(results);
    Update::Changed
}

/// The dialog listing the problems of the last build. Enter jumps to the selected one.
pub fn draw_build_results(ctx: &mut Context, state: &mut State) {
    let width = (ctx.size().width - 20).max(10);
    let height = (ctx.size().height - 10).max(10);
    let mut activated = None;
    let mut done = false;

    ctx.modal_begin("build-results", loc(LocId::BuildResults));
    {
        ctx.scrollarea_begin("scrollarea", Size { width, height });
        ctx.attr_background_rgba(ctx.indexed_alpha(IndexedColor::Black, 1, 4));
        ctx.inherit_focus();
        {
            ctx.list_begin("problems");
            ctx.inherit_focus();

            if let Some(results) = &state.build_results {
                for (idx, problem) in results.problems.iter().enumerate() {
                    let file = problem.path.file_name().unwrap_or_default().to_string_lossy();
                    let text = if problem.line > 0 {
                        arena_format!(
                            ctx.arena(),
                            "{} {}({},{}): {}",
                            if problem.is_error { "E" } else { "W" },
                            file,
                            problem.line,
                            problem.column,
                            problem.message
                        )
                    } else {
                        arena_format!(
                            ctx.arena(),
                            "{} {}: {}",
                            if problem.is_error { "E" } else { "W" },
                            file,
                            problem.message
                        )
                    };

                    if ctx.list_item(false, &text) == ListSelection::Activated {
                        activated = Some(idx);
                    }
                    ctx.attr_overflow(Overflow::TruncateTail);
                }

                // A failure without any problems we recognized: Show what the build said.
                if results.problems.is_empty() {
                    for line in &results.output_tail {
                        ctx.list_item(false, line);
                        ctx.attr_overflow(Overflow::TruncateTail);
                    }
                }
            }

            ctx.list_end();
        }
        ctx.scrollarea_end();
    }
    if ctx.modal_end() {
        done = true;
    }

    if let Some(idx) = activated
        && let Some(problem) = state.build_results.as_ref().and_then(|r| r.problems.get(idx))
    {
        let (path, line, column) = (problem.path.clone(), problem.line, problem.column);
        match state.documents.add_file_path(&path) {
            Ok(doc) => {
                if line > 0 {
                    doc.cursor_move_to_goto(Point { x: column.max(1), y: line });
                    doc.buffer.borrow_mut().make_cursor_visible();
                }
                done = true;
            }
            Err(err) => error_log_add(ctx, state, err),
        }
    }

    if done {
        state.wants_build_results = false;
        ctx.needs_rerender();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_problems() {
        let project =
            Path::new(if cfg!(windows) { r"C:\dir\App.csproj" } else { "/dir/App.csproj" });
        let dir = project.parent().unwrap();
        let file = dir.join("File.cs");
        let file = file.to_string_lossy();
        let proj = project.to_string_lossy();

        let output = format!(
            "  Determining projects to restore...\n\
             {file}(7,31): error CS1002: ; expected [{proj}]\n\
             {file}(6,13): warning CS0219: The variable 'unused' is assigned but its value is never used [{proj}]\n\
             {file}(7,31): error CS1002: ; expected [{proj}]\n\
             Sub\\Other.cs(3,1,3,5): warning CS8602: Dereference of a possibly null reference. [{proj}]\n\
             {proj} : error NU1101: Unable to find package Foo. [{proj}]\n\
             MSBUILD : error MSB1009: Project file does not exist.\n\
             Build FAILED.\n"
        );

        let problems = parse_problems(&output, project);
        let summary: Vec<_> = problems
            .iter()
            .map(|p| (p.path.clone(), p.line, p.column, p.is_error, p.message.as_str()))
            .collect();

        assert_eq!(
            summary,
            [
                (dir.join("File.cs"), 7, 31, true, "CS1002: ; expected"),
                (project.to_path_buf(), 0, 0, true, "NU1101: Unable to find package Foo."),
                (project.to_path_buf(), 0, 0, true, "MSB1009: Project file does not exist."),
                (
                    dir.join("File.cs"),
                    6,
                    13,
                    false,
                    "CS0219: The variable 'unused' is assigned but its value is never used"
                ),
                (
                    dir.join("Sub\\Other.cs"),
                    3,
                    1,
                    false,
                    "CS8602: Dereference of a possibly null reference."
                ),
            ]
        );
    }

    // Builds a real project, which needs the .NET SDK:
    //   EDIT_BUILD_TEST_PROJECT=<path to a .csproj> cargo test -p edit --bin edit -- --ignored test_build_real
    #[test]
    #[ignore = "needs the .NET SDK and a project"]
    fn test_build_real() {
        let project = std::env::var_os("EDIT_BUILD_TEST_PROJECT")
            .expect("EDIT_BUILD_TEST_PROJECT is not set");
        let results = build(Path::new(&project));
        eprintln!("succeeded: {}", results.succeeded);
        for p in &results.problems {
            eprintln!(
                "  {} {}({},{}): {}",
                if p.is_error { "E" } else { "W" },
                p.path.display(),
                p.line,
                p.column,
                p.message
            );
        }
        if results.problems.is_empty() {
            eprintln!("  output: {:?}", results.output_tail);
        }
    }

    // Runs a real project under the real debugger, with stdin closed so that it quits on its own:
    //   EDIT_NETCOREDBG=<path to netcoredbg> EDIT_BUILD_TEST_PROJECT=<path to a .csproj>
    //   cargo test -p edit --bin edit -- --ignored --nocapture test_debug_real < NUL
    #[test]
    #[ignore = "needs the .NET SDK, netcoredbg and a project"]
    fn test_debug_real() {
        let project = std::env::var_os("EDIT_BUILD_TEST_PROJECT")
            .expect("EDIT_BUILD_TEST_PROJECT is not set");
        let breakpoints = [("Program.cs".to_string(), 5)];
        let status = debug_in_terminal(Path::new(&project), &breakpoints).unwrap();
        eprintln!("debugger exited with {status}");
    }

    #[test]
    fn test_find_project() {
        let root = std::env::temp_dir().join(format!("edit-build-test-{}", std::process::id()));
        let sub = root.join("src").join("deep");
        fs::create_dir_all(&sub).unwrap();
        fs::write(root.join("src").join("App.csproj"), "").unwrap();

        assert_eq!(find_project(&sub.join("File.cs")), Some(root.join("src").join("App.csproj")));
        assert_eq!(
            find_project(&root.join("src").join("File.cs")),
            Some(root.join("src").join("App.csproj"))
        );

        fs::remove_dir_all(&root).unwrap();
    }
}
