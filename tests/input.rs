//! The input line of the terminal interface (`src/tui/line.rs`,
//! `docs/keys.md`): the history of what was entered, drafts of several
//! lines, what is pasted, completion and the editing keys — each in both
//! of the interface's forms, the one that runs the session itself
//! (`--foreground`) and the one attached to a session in the background
//! (plain `atelier`).
//!
//! Real processes on pseudo-terminals, typed to key by key, against a
//! scripted stand-in for the model's server. A test reads what a person
//! would see ([`pty::Screen`], a small terminal emulator) and what the
//! model was sent, which is where a draft ends up. Nothing sleeps to let
//! something happen, and no session outlives its test: the background ones
//! are ended with `/stop`.

#![cfg(all(target_os = "linux", feature = "tui"))]
#![allow(dead_code)]

#[path = "support/pty.rs"]
mod pty;
#[path = "support/sessions.rs"]
mod sessions;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use pty::{Reflow, Screen, Term};
use sessions::{
    Mock, Project, after_tool, agent_dir, alive, answer, atelier, ateliers_in, gated_bash,
    last_user, owner_status, record, tool_call, wait_until,
};

const UP: &[u8] = b"\x1b[A";
const DOWN: &[u8] = b"\x1b[B";
const LEFT: &[u8] = b"\x1b[D";
const CTRL_LEFT: &[u8] = b"\x1b[1;5D";
const CTRL_RIGHT: &[u8] = b"\x1b[1;5C";
const ALT_B: &[u8] = b"\x1bb";
const ALT_F: &[u8] = b"\x1bf";
const ALT_BACKSPACE: &[u8] = b"\x1b\x7f";
const ALT_ENTER: &[u8] = b"\x1b\r";
/// Shift-Enter, from a terminal that tells it from Enter.
const SHIFT_ENTER: &[u8] = b"\x1b[13;2u";
const SHIFT_TAB: &[u8] = b"\x1b[Z";
const ESC: &[u8] = b"\x1b";
const CTRL_A: &[u8] = b"\x01";
const CTRL_C: &[u8] = b"\x03";
const CTRL_E: &[u8] = b"\x05";
const CTRL_J: &[u8] = b"\n";
const CTRL_K: &[u8] = b"\x0b";
const CTRL_L: &[u8] = b"\x0c";
const CTRL_R: &[u8] = b"\x12";
const CTRL_T: &[u8] = b"\x14";
const CTRL_U: &[u8] = b"\x15";
const CTRL_W: &[u8] = b"\x17";
const CTRL_Y: &[u8] = b"\x19";
/// What gives the keyboard back from a running command.
const CTRL_RIGHT_BRACKET: &[u8] = b"\x1d";

/// Which of the two terminal front ends a test is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Front {
    /// The interface that runs the session in its own process.
    Own,
    /// The one attached to a session in the background.
    Remote,
}

impl Front {
    fn tag(self) -> &'static str {
        match self {
            Front::Own => "o",
            Front::Remote => "r",
        }
    }

    fn other(self) -> Front {
        match self {
            Front::Own => Front::Remote,
            Front::Remote => Front::Own,
        }
    }
}

/// Each case, at both front ends.
macro_rules! both {
    ($($case:ident),* $(,)?) => {$(
        mod $case {
            use super::Front;
            #[test]
            fn where_the_session_runs() {
                super::$case(Front::Own);
            }
            #[test]
            fn at_a_remote() {
                super::$case(Front::Remote);
            }
        }
    )*};
}

both!(
    history,
    several_lines,
    pasted_text,
    a_large_paste,
    completion,
    editing_keys,
    a_narrower_window_that_wraps,
    a_narrower_window_that_cuts,
    prompts_keep_to_themselves,
    screens_and_commands,
);

/// A project directory of a test's own, in the system's directory for
/// temporary files. Removed when the test ends, passed or not, with the
/// directories beside it that stand for the user's — once what ran there
/// has ended, which is [`Project`]'s doing.
struct Place {
    project: Option<Project>,
    path: PathBuf,
}

impl std::ops::Deref for Place {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.path
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        // (A test that failed leaves its directories, as far as `Project`
        // goes: its sessions and its coordinator are ended all the same.)
        drop(self.project.take());
        let _ = std::fs::remove_dir_all(&self.path);
        for beside in ["run", "state", "data", "home", "config"] {
            let _ = std::fs::remove_dir_all(self.path.with_extension(beside));
        }
    }
}

fn project(name: &str) -> Place {
    let project = sessions::project(name);
    Place {
        path: project.to_path_buf(),
        project: Some(project),
    }
}

/// What the user typed for the request `body`: the last thing said, less
/// what atelier tells the model about the project in front of it.
fn typed(body: &str) -> String {
    let said = last_user(body);
    match said.split_once("</context>\n\n") {
        Some((_, typed)) if said.starts_with("<context>") => typed.to_string(),
        _ => said,
    }
}

/// A model that says back what it was told — and, asked in so many words,
/// holds the turn on a command, asks a question, or runs a command that
/// needs an approval.
fn model() -> Mock {
    Mock::scripted(|n, body| {
        let said = typed(body);
        let id = format!("call_{n}");
        if after_tool(body) {
            return answer("finished");
        }
        if said.starts_with("hold") {
            return gated_bash(&id);
        }
        if said.starts_with("ask me") {
            let question =
                json!({"question": "Which database?", "options": ["SQLite", "Postgres"]});
            return tool_call(&id, "ask", question);
        }
        if said.starts_with("run it") {
            return tool_call(&id, "bash", json!({"command": "echo ran > ran.txt"}));
        }
        // (The first line of it, and not all of a long one: what the
        // model says is printed, and a test reads what was typed.)
        let first: String = said.lines().next().unwrap_or("").chars().take(60).collect();
        answer(&format!("re: {first}"))
    })
}

/// What the user said in each turn so far: the prompts, as the model got
/// them.
fn prompts(mock: &Mock) -> Vec<String> {
    let bodies = mock.bodies();
    let first = bodies.iter().filter(|body| !after_tool(body));
    first.map(|body| typed(body)).collect()
}

/// Wait for the model to have been sent `n` prompts, and give the last.
fn prompt(mock: &Mock, n: usize) -> String {
    wait_until(&format!("prompt {n} to reach the model"), || {
        prompts(mock).len() >= n
    });
    prompts(mock)[n - 1].clone()
}

/// The front end `front` on a terminal of `cols` by `rows`, up.
fn start_in(
    front: Front,
    mut cmd: std::process::Command,
    dir: &Path,
    (cols, rows): (u16, u16),
    reflow: Reflow,
) -> Term {
    if front == Front::Own {
        cmd.arg("--foreground");
    }
    let term = Term::spawn(cmd, cols, rows, reflow);
    match front {
        Front::Own => wait_until("the terminal to own its session", || {
            record(dir, dir).is_some_and(|owner| owner["pid"] == term.pid())
        }),
        Front::Remote => {
            term.wait_for("remote control of the session of");
            wait_until("a background session to own the directory", || {
                record(dir, dir).is_some_and(|owner| owner["kind"] == "managed")
            });
        }
    }
    term.wait_for("/help for commands");
    at_rest(&term, dir);
    term
}

fn start(front: Front, mock: &Mock, dir: &Path) -> Term {
    start_in(
        front,
        atelier(mock, dir, dir, &[]),
        dir,
        (100, 30),
        Reflow::Wraps,
    )
}

/// Wait until the session does nothing and the terminal has drawn all it
/// had to: what is typed next is typed between turns.
fn at_rest(term: &Term, dir: &Path) {
    wait_until("the session to be idle", || {
        record(dir, dir)
            .and_then(|owner| owner_status(&owner))
            .is_some_and(|status| status["busy"] == false)
    });
    term.settle();
}

/// Enter `line` and wait for the turn it starts to be over.
fn say(term: &mut Term, dir: &Path, line: &str, reply: &str) {
    term.line(line);
    term.wait_for(reply);
    at_rest(term, dir);
}

/// Leave: the terminal is given back as it was found, and no process is
/// left — the background session, where there is one, is ended.
fn end(front: Front, mut term: Term, dir: &Path) {
    let owner = record(dir, dir).expect("a session to end");
    let host = owner["pid"].as_u64().unwrap() as u32;
    term.line(match front {
        Front::Own => "/quit",
        Front::Remote => "/stop",
    });
    assert_eq!(term.exit(), 0, "{}", term.screen().all());
    wait_until("the session's process to be gone", || !alive(host));
    let screen = term.screen();
    assert!(!screen.paste_marks, "pastes are still marked after leaving");
    assert!(screen.cursor_shown);
    assert!(!screen.alternate());
}

/// Where atelier keeps what it writes for the directory `dir`, in the
/// state of the test whose project is `home`.
fn state_dir(home: &Path, dir: &Path) -> PathBuf {
    let base = home.with_extension("state").join("atelier");
    let base = base.canonicalize().unwrap_or(base);
    let dir = dir.canonicalize().unwrap_or(dir.to_path_buf());
    base.join("projects")
        .join(dir.to_string_lossy().replace('/', "-"))
}

/// The lines of the input history kept for the sessions in `dir`, oldest
/// first.
fn history_of(home: &Path, dir: &Path) -> Vec<String> {
    let text = std::fs::read_to_string(state_dir(home, dir).join("input-history.jsonl"));
    let lines = text.unwrap_or_default();
    lines
        .lines()
        .map(|line| {
            let entry: Value = serde_json::from_str(line).expect("a JSON line");
            entry["text"].as_str().expect("its text").to_string()
        })
        .collect()
}

/// The lines of the project's input history, oldest first.
fn history_file(dir: &Path) -> Vec<String> {
    history_of(dir, dir)
}

/// The rows of the draft as the screen shows them: from the row of the
/// prompt down to the status strip under it, without the two columns in
/// front.
fn draft(screen: &Screen) -> Vec<String> {
    let mut lines = screen.lines();
    // (A row with nothing on it yet is one, if the cursor is there.)
    while lines.len() <= screen.cursor().0 {
        lines.push(String::new());
    }
    let first = lines.iter().rposition(|line| line.starts_with('›'));
    let first = first.expect("a prompt on the screen");
    let end = screen.strip_row().filter(|strip| *strip > first);
    lines[first..end.unwrap_or(lines.len())]
        .iter()
        .map(|line| line.chars().skip(2).collect())
        .collect()
}

/// The cursor's row up to the cursor, without the two columns in front:
/// what the row holds of the draft, when the cursor is at its end.
fn typed_so_far(screen: &Screen) -> String {
    screen.before_cursor().chars().skip(2).collect()
}

/// The first row of the draft: the last row of the screen that starts
/// with the prompt.
fn input_row(screen: &Screen) -> String {
    let lines = screen.lines();
    let row = lines.iter().rfind(|line| line.starts_with('›'));
    row.cloned().unwrap_or_default()
}

/// Press `keys` until the terminal has written `needle`: for a key that
/// does something only once the front end knows what the session is doing.
fn press_until(term: &mut Term, keys: &[u8], needle: &str) {
    wait_until(&format!("{needle:?} on the terminal"), || {
        if term.text().contains(needle) {
            return true;
        }
        term.keys(keys);
        let tried = Instant::now();
        while tried.elapsed() < Duration::from_millis(500) && !term.text().contains(needle) {
            std::thread::sleep(Duration::from_millis(10));
        }
        term.text().contains(needle)
    });
}

/// Wait until the rows of the draft are `rows`.
fn wait_draft(term: &Term, rows: &[&str]) -> Screen {
    term.wait_screen(&format!("the draft {rows:?}"), |screen| {
        screen.find("›").is_some() && draft(screen) == rows
    })
}

// ------------------------------------------------------------ the cases

/// What was entered comes back with Up, the line being written is kept
/// meanwhile, Ctrl-R searches — and it is the project's: kept in its state
/// directory, for the next session there, at either front end.
fn history(front: Front) {
    let mock = model();
    let dir = project(&format!("in-hist-{}", front.tag()));
    let mut term = start(front, &mock, &dir);
    say(&mut term, &dir, "say one", "re: say one");
    say(&mut term, &dir, "say two", "re: say two");

    // Up goes back, and stops at the oldest; Down comes forward, to the
    // line that was being written.
    term.type_text("a draft");
    term.wait_line("› a draft");
    term.keys(UP);
    term.wait_line("› say two");
    term.keys(UP);
    term.wait_line("› say one");
    term.keys(UP);
    term.settle();
    assert_eq!(term.screen().cursor_line(), "› say one");
    term.keys(DOWN);
    term.wait_line("› say two");
    term.keys(DOWN);
    term.wait_line("› a draft");
    // A line brought back is edited and entered as any other.
    term.keys(UP);
    term.wait_line("› say two");
    say(&mut term, &dir, " again", "re: say two again");
    assert_eq!(prompt(&mock, 3), "say two again");

    // Ctrl-R looks for what is typed, newest first; again, further back.
    term.keys(CTRL_R);
    term.wait_screen("the search", |screen| {
        screen.cursor_line().starts_with("  search:")
    });
    term.type_text("say");
    let screen = term.wait_screen("the newest line with it", |screen| {
        input_row(screen) == "› say two again"
    });
    assert_eq!(screen.before_cursor(), "  search: say");
    term.keys(CTRL_R);
    term.wait_screen("the one before", |screen| input_row(screen) == "› say two");
    term.type_text(" o");
    term.wait_screen("the line with all of it", |screen| {
        input_row(screen) == "› say one"
    });
    // Enter takes the line, and does not enter it.
    term.keys(b"\r");
    term.wait_line("› say one");
    term.settle();
    assert_eq!(prompts(&mock).len(), 3);
    assert_eq!(term.screen().count("search:"), 0);
    term.keys(b"\r");
    assert_eq!(prompt(&mock, 4), "say one");
    at_rest(&term, &dir);

    // Kept with the project's state, for nobody else to read.
    assert_eq!(
        history_file(&dir),
        ["say one", "say two", "say two again", "say one"]
    );
    let file = state_dir(&dir, &dir).join("input-history.jsonl");
    let mode = std::fs::metadata(&file).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    end(front, term, &dir);

    // The next session of the project has it, at the other front end.
    // (The line that ended the last one is a line like any other.)
    let other = front.other();
    let mut term = start(other, &mock, &dir);
    term.keys(UP);
    term.wait_screen("the last line entered", |screen| {
        ["› /quit", "› /stop"].contains(&screen.cursor_line().as_str())
    });
    term.keys(UP);
    term.wait_line("› say one");
    term.keys(UP);
    term.wait_line("› say two again");
    term.keys(CTRL_C);
    term.wait_line("›");
    end(other, term, &dir);
    let all = history_file(&dir);
    assert_eq!(all.len(), 6, "{all:?}");
}

/// A draft of several lines: started with Ctrl-J, Alt-Enter, Shift-Enter
/// or a backslash before Enter, shown a line a row, moved in with Up and
/// Down, and entered whole.
fn several_lines(front: Front) {
    let mock = model();
    let dir = project(&format!("in-lines-{}", front.tag()));
    let mut term = start(front, &mock, &dir);
    say(&mut term, &dir, "earlier", "re: earlier");

    term.type_text("first");
    term.keys(CTRL_J);
    term.type_text("second");
    term.keys(ALT_ENTER);
    term.type_text("third\\");
    term.keys(b"\r");
    term.type_text("fourth");
    term.keys(SHIFT_ENTER);
    term.type_text("5");
    let screen = wait_draft(&term, &["first", "second", "third", "fourth", "5"]);
    // The prompt marks the first row only: that one, and the line that
    // was entered before.
    assert_eq!(screen.count("›"), 2, "{}", screen.text());
    assert_eq!(screen.before_cursor(), "  5");
    assert_eq!(prompts(&mock).len(), 1);

    // Up and Down move in the draft, keeping to the column; only from its
    // first row does Up go to what was entered before.
    term.keys(UP);
    term.keys(UP);
    term.keys(UP);
    term.type_text("X");
    wait_draft(&term, &["first", "sXecond", "third", "fourth", "5"]);
    term.keys(DOWN);
    term.type_text("Y");
    wait_draft(&term, &["first", "sXecond", "thYird", "fourth", "5"]);
    term.keys(UP);
    term.keys(UP);
    term.keys(UP);
    term.wait_line("› earlier");
    term.keys(DOWN);
    wait_draft(&term, &["first", "sXecond", "thYird", "fourth", "5"]);

    term.keys(b"\r");
    let whole = "first\nsXecond\nthYird\nfourth\n5";
    assert_eq!(prompt(&mock, 2), whole);
    term.wait_for("re: first");
    at_rest(&term, &dir);
    // Echoed above as it was written, the lines under the first.
    let screen = term.screen();
    let all = screen.all();
    assert!(
        all.contains("› first\n  sXecond\n  thYird\n  fourth\n  5\n"),
        "{all}"
    );
    // And one entry of the history.
    term.keys(UP);
    wait_draft(&term, &["first", "sXecond", "thYird", "fourth", "5"]);
    term.keys(CTRL_C);
    term.wait_line("›");

    // Characters two columns wide wrap whole, and the cursor follows.
    let wide = "日本語のテキスト".repeat(14);
    term.type_text(&wide);
    let screen = term.wait_screen("the wide draft", |screen| {
        screen.find("›").is_some() && draft(screen).concat() == wide
    });
    let rows = draft(&screen);
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert_eq!(typed_so_far(&screen), rows[2]);
    term.keys(b"\r");
    assert_eq!(prompt(&mock, 3), wide);
    term.wait_for("re: 日本語");
    at_rest(&term, &dir);
    end(front, term, &dir);
}

/// What is pasted is text: its newlines start lines and enter nothing, and
/// what it holds besides text is left out.
fn pasted_text(front: Front) {
    let mock = model();
    let dir = project(&format!("in-paste-{}", front.tag()));
    let mut term = start(front, &mock, &dir);
    assert!(term.screen().paste_marks);

    term.type_text("see: ");
    term.paste("one\ntwo\n");
    wait_draft(&term, &["see: one", "two", ""]);
    term.settle();
    assert_eq!(prompts(&mock).len(), 0);
    term.type_text("end");
    term.keys(b"\r");
    assert_eq!(prompt(&mock, 1), "see: one\ntwo\nend");
    term.wait_for("re: see: one");
    at_rest(&term, &dir);

    // Escape sequences and control characters are not text: neither the
    // terminal nor the session is told anything by them.
    term.paste("a\x1b[31mb\x07c\x03d\x04e\x00f\tg");
    wait_draft(&term, &["a[31mbcdef    g"]);
    term.keys(b"\r");
    assert_eq!(prompt(&mock, 2), "a[31mbcdef\tg");
    term.wait_for("re: a[31mbcdef");
    at_rest(&term, &dir);
    // A paste that ends on a newline still waits for Enter.
    term.paste("waits\n");
    wait_draft(&term, &["waits", ""]);
    term.settle();
    assert_eq!(prompts(&mock).len(), 2);
    term.keys(CTRL_C);
    term.wait_line("›");
    end(front, term, &dir);
}

/// A paste too long to read on an input line is shown as what it is, in
/// one row, at once — and entered whole.
fn a_large_paste(front: Front) {
    let mock = model();
    let dir = project(&format!("in-large-{}", front.tag()));
    let mut term = start(front, &mock, &dir);
    let lines: Vec<String> = (1..=4000)
        .map(|n| format!("line {n} of a log that somebody pasted"))
        .collect();
    let text = lines.join("\n");
    assert!(text.len() > 150_000);

    let started = Instant::now();
    term.type_text("what failed? ");
    term.paste(&text);
    let screen = wait_draft(
        &term,
        &["what failed? [pasted 4000 lines: line 1 of a log that som…]"],
    );
    let took = started.elapsed();
    assert!(took < Duration::from_secs(20), "the paste took {took:?}");
    assert_eq!(screen.count("of a log"), 1);
    // It is one piece of the draft: typed around, and cut whole.
    term.type_text(" ok");
    wait_draft(
        &term,
        &["what failed? [pasted 4000 lines: line 1 of a log that som…] ok"],
    );
    for _ in 0..4 {
        term.keys(b"\x7f");
    }
    wait_draft(&term, &["what failed?"]);
    term.paste(&text);
    wait_draft(
        &term,
        &["what failed? [pasted 4000 lines: line 1 of a log that som…]"],
    );
    term.type_text(" tail");
    term.settle();
    term.keys(b"\r");
    assert_eq!(prompt(&mock, 1), format!("what failed? {text} tail"));
    term.wait_for("re: what failed?");
    at_rest(&term, &dir);
    // What it left above is the start and the end of it, with how much
    // is not shown; and from the history it comes back folded.
    let screen = term.screen();
    let all = screen.all();
    assert!(all.contains("› what failed? line 1 of a log"), "{all}");
    assert!(all.contains("more lines …"), "{all}");
    assert!(
        all.contains("  line 4000 of a log that somebody pasted tail"),
        "{all}"
    );
    let echoed = all.lines().filter(|line| line.contains("of a log")).count();
    assert!(echoed < 60, "{echoed} lines of the paste were printed");
    term.keys(UP);
    wait_draft(
        &term,
        &["what failed? [pasted 4000 lines: line 1 of a log that som…] tail"],
    );
    term.keys(CTRL_C);
    term.wait_line("›");
    end(front, term, &dir);
}

/// Tab completes the name of a command — built in, or a command file —
/// and a path, lists the candidates under the input line when there are
/// several, and leaves nothing of the list behind.
fn completion(front: Front) {
    let mock = model();
    let dir = project(&format!("in-tab-{}", front.tag()));
    std::fs::create_dir_all(dir.join(".atelier/commands")).unwrap();
    let command = "---\ndescription: Fix what is broken\n---\nFix it.\n";
    std::fs::write(dir.join(".atelier/commands/fixit.md"), command).unwrap();
    std::fs::create_dir_all(dir.join("shots")).unwrap();
    for file in ["shots/login.png", "shots/logout.png", "notes.txt"] {
        std::fs::write(dir.join(file), "").unwrap();
    }
    let mut term = start(front, &mock, &dir);
    say(&mut term, &dir, "say one", "re: say one");
    let before = term.screen().all();

    // One candidate: completed, with the space that follows a name.
    term.type_text("/he");
    term.keys(b"\t");
    let screen = term.wait_line("› /help");
    assert_eq!(screen.before_cursor(), "› /help ");
    term.keys(CTRL_C);
    term.wait_line("›");
    // A command file is a command.
    term.type_text("/fix");
    term.keys(b"\t");
    let screen = term.wait_line("› /fixit");
    assert_eq!(screen.before_cursor(), "› /fixit ");
    term.keys(CTRL_C);
    term.wait_line("›");

    // Several: as far as they agree, and the list under the line.
    term.type_text("/mod");
    term.keys(b"\t");
    let screen = term.wait_screen("the candidates", |screen| {
        screen.find("  /models").is_some()
    });
    assert_eq!(screen.cursor_line(), "› /mode");
    let listed = screen.lines();
    let at = screen.find("› /mode").unwrap();
    // (Under them, last, the status strip.)
    let strip = screen.strip_row().unwrap();
    assert_eq!(strip, listed.len() - 1, "{listed:?}");
    let names: Vec<&str> = listed[at + 1..strip]
        .iter()
        .map(|row| row.split_whitespace().next().unwrap_or(""))
        .collect();
    assert_eq!(names, ["/mode", "/model", "/models"], "{listed:?}");
    assert!(screen.reversed().iter().all(|text| !text.starts_with('/')));
    // Tab goes through them, the one it is on standing out; Shift-Tab
    // goes back.
    let chosen = |screen: &Screen| -> String {
        let all = screen.reversed();
        let name = all.iter().find(|text| text.starts_with('/'));
        name.and_then(|text| text.split_whitespace().next())
            .unwrap_or("")
            .to_string()
    };
    term.keys(b"\t");
    term.wait_screen("the first candidate", |screen| chosen(screen) == "/mode");
    term.keys(b"\t");
    term.keys(b"\t");
    let screen = term.wait_screen("the third", |screen| chosen(screen) == "/models");
    assert_eq!(screen.cursor_line(), "› /models");
    term.keys(SHIFT_TAB);
    let screen = term.wait_screen("the second again", |screen| chosen(screen) == "/model");
    assert_eq!(screen.cursor_line(), "› /model");
    // Enter takes the candidate, and enters nothing.
    term.keys(b"\t");
    term.wait_line("› /models");
    term.keys(b"\r");
    let screen = term.wait_screen("the list to be gone", |screen| screen.count("/mode") == 1);
    assert_eq!(screen.before_cursor(), "› /models ");
    term.keys(CTRL_C);
    term.wait_line("›");
    // Esc gives the list up: the word is as it was typed.
    term.type_text("/mod");
    term.keys(b"\t");
    term.wait_screen("the candidates", |screen| {
        screen.find("  /models").is_some()
    });
    term.keys(b"\t");
    term.keys(b"\t");
    term.wait_screen("the second candidate", |screen| chosen(screen) == "/model");
    term.keys(ESC);
    term.wait_screen("the list to be gone", |screen| {
        screen.cursor_line() == "› /mod" && screen.count("/mode") == 0
    });
    term.keys(CTRL_C);
    term.wait_line("›");

    // A path, for the command that takes one.
    term.type_text("/image sh");
    term.keys(b"\t");
    term.wait_line("› /image shots/");
    term.type_text("l");
    term.keys(b"\t");
    let screen = term.wait_screen("the files", |screen| screen.find("  login.png").is_some());
    assert_eq!(screen.cursor_line(), "› /image shots/log");
    let at = screen.find("› /image").unwrap();
    assert_eq!(screen.lines()[at + 1], "  login.png   logout.png");
    term.type_text("i");
    term.keys(b"\t");
    let screen = term.wait_screen("the one file", |screen| {
        screen.cursor_line() == "› /image shots/login.png" && screen.count("logout") == 0
    });
    assert_eq!(screen.before_cursor(), "› /image shots/login.png ");
    term.keys(CTRL_C);
    term.wait_line("›");
    // And a path in a prompt; a word that names nothing stays as it is.
    term.type_text("look at no");
    term.keys(b"\t");
    term.wait_line("› look at notes.txt");
    term.type_text("and hello");
    term.keys(b"\t");
    term.settle();
    assert_eq!(term.screen().cursor_line(), "› look at notes.txt and hello");
    term.keys(CTRL_C);
    term.wait_line("›");
    term.settle();

    // Nothing of all that is left on the screen or above it.
    assert_eq!(term.screen().all(), before);
    assert_eq!(prompts(&mock).len(), 1);
    end(front, term, &dir);
}

/// The keys that move and cut by more than a character, and the one that
/// puts back what was cut.
fn editing_keys(front: Front) {
    let mock = model();
    let dir = project(&format!("in-keys-{}", front.tag()));
    let mut term = start(front, &mock, &dir);
    say(&mut term, &dir, "say one", "re: say one");

    term.type_text("alpha beta gamma");
    term.wait_line("› alpha beta gamma");
    // Back a word (Alt-B), cut the word before the cursor (Ctrl-W).
    term.keys(ALT_B);
    term.keys(CTRL_W);
    let screen = term.wait_line("› alpha gamma");
    assert_eq!(screen.before_cursor(), "› alpha ");
    // Put it back (Ctrl-Y).
    term.keys(CTRL_Y);
    let screen = term.wait_line("› alpha beta gamma");
    assert_eq!(screen.before_cursor(), "› alpha beta ");
    // Ctrl-Left and Ctrl-Right move by words; Alt-Backspace cuts one.
    term.keys(CTRL_LEFT);
    term.keys(CTRL_LEFT);
    term.keys(CTRL_RIGHT);
    term.keys(ALT_BACKSPACE);
    let screen = term.wait_line("›  beta gamma");
    assert_eq!(screen.before_cursor(), "› ");
    // Forward a word (Alt-F), cut to the end of the line (Ctrl-K).
    term.keys(ALT_F);
    term.keys(CTRL_K);
    let screen = term.wait_line("›  beta");
    assert_eq!(screen.before_cursor(), "›  beta");
    // Home (Ctrl-A), put back at the start, and to the end (Ctrl-E).
    term.keys(CTRL_A);
    term.keys(CTRL_Y);
    let screen = term.wait_line("›  gamma beta");
    assert_eq!(screen.before_cursor(), "›  gamma");
    term.keys(CTRL_E);
    term.type_text("!");
    term.wait_line("›  gamma beta!");
    // Cut to the start of the line (Ctrl-U); Ctrl-C clears, and what it
    // cleared is not lost either.
    term.keys(LEFT);
    term.keys(CTRL_U);
    term.wait_line("› !");
    term.keys(CTRL_C);
    term.wait_line("›");
    term.keys(CTRL_Y);
    term.wait_line("› !");
    term.keys(CTRL_U);
    term.keys(CTRL_Y);
    term.type_text(" done");
    term.wait_line("› ! done");

    // Ctrl-L: a clean screen, the draft as it was at its top with the
    // status strip under it, and what was on the screen above it, where
    // the terminal keeps what scrolled away.
    term.settle();
    let before = term.screen();
    assert!(before.find("re: say one").is_some());
    term.keys(CTRL_L);
    let screen = term.wait_screen("a clean screen", |screen| {
        screen.lines().len() == 2 && screen.cursor_line() == "› ! done"
    });
    assert_eq!(screen.cursor(), (0, 8));
    assert_eq!(screen.strip_row(), Some(1));
    assert_eq!(screen.reversed().len(), 1, "{:?}", screen.reversed());
    assert!(screen.scrolled().iter().any(|line| line == "re: say one"));
    assert_eq!(
        screen
            .scrolled()
            .iter()
            .filter(|line| line.contains("re: say one"))
            .count(),
        1
    );
    term.keys(b"\r");
    assert_eq!(prompt(&mock, 2), "! done");
    term.wait_for("re: ! done");
    at_rest(&term, &dir);
    end(front, term, &dir);
}

/// The window gets narrower and wider under a draft of several rows:
/// drawn again as it is, once, with nothing of the old drawing left and
/// nothing of what is above it lost.
fn resized(front: Front, reflow: Reflow, name: &str) {
    let mock = model();
    let dir = project(&format!("in-{name}-{}", front.tag()));
    let cmd = atelier(&mock, &dir, &dir, &[]);
    let mut term = start_in(front, cmd, &dir, (60, 40), reflow);
    say(&mut term, &dir, "say one", "re: say one");

    let words: Vec<String> = (1..=30).map(|n| format!("word{n}")).collect();
    let text = words.join(" ");
    // (A row that ends on a space shows none.)
    let same =
        |rows: &[String], text: &str| rows.concat().replace(' ', "") == text.replace(' ', "");
    let check = |term: &Term, cols: usize, what: &str| -> Screen {
        let screen = term.wait_screen(what, |screen| {
            screen.cols == cols
                && screen.find("›").is_some()
                && same(&draft(screen), &text)
                && screen.strips() == [cols]
        });
        let all = screen.all();
        let lines: Vec<&str> = all.lines().collect();
        // What was said is above, once; then the draft, each row within
        // the window; then the strip, once, and nothing after it.
        assert_eq!(all.matches("re: say one").count(), 1, "{what}:\n{all}");
        assert_eq!(all.matches("› say one").count(), 1, "{what}:\n{all}");
        assert_eq!(all.matches("word1 ").count(), 1, "{what}:\n{all}");
        assert_eq!(all.matches("word30").count(), 1, "{what}:\n{all}");
        let first = lines.iter().position(|line| line.starts_with("› word1 "));
        let first = first.unwrap_or_else(|| panic!("{what}: no draft in\n{all}"));
        let rows = draft(&screen);
        assert_eq!(lines.len(), first + rows.len() + 1, "{what}:\n{all}");
        let strip = screen.strip_row().map(|row| screen.scrolled().len() + row);
        assert_eq!(strip, Some(lines.len() - 1), "{what}:\n{all}");
        assert_eq!(
            rows.len(),
            text.len().div_ceil(cols - 3),
            "{what}: {rows:?}"
        );
        // The cursor is where typing goes on: after the last word.
        assert_eq!(typed_so_far(&screen), rows[rows.len() - 1]);
        screen
    };
    term.type_text(&text);
    let before = check(&term, 60, "the draft as typed");
    term.resize(34, 40);
    check(&term, 34, "a narrower window");
    term.resize(20, 40);
    check(&term, 20, "a much narrower one");
    term.resize(90, 40);
    check(&term, 90, "a wider one");
    term.resize(60, 40);
    let after = check(&term, 60, "the window as it was");
    // Nothing above the draft was lost on the way, and nothing added: a
    // terminal that cuts its lines has cut them, and that is all.
    let (before, after) = (before.all(), after.all());
    match reflow {
        Reflow::Wraps => assert_eq!(after, before),
        Reflow::Cuts => {
            let cut = |all: &str| -> Vec<String> {
                let lines = all
                    .lines()
                    .map(|line| line.chars().take(20).collect::<String>());
                lines.map(|line| line.trim_end().to_string()).collect()
            };
            let (before, after) = (cut(&before), cut(&after));
            assert_eq!(after.len(), before.len(), "{after:?}\n{before:?}");
            // (The draft's rows are the draft's again, whole.)
            let above = before
                .iter()
                .position(|line| line.starts_with("› word1"))
                .unwrap();
            assert_eq!(after[..above], before[..above]);
        }
    }

    // Wide characters, in a window whose width they do not divide.
    term.keys(CTRL_C);
    term.wait_line("›");
    let wide = "日本語のテキスト".repeat(9);
    term.type_text(&wide);
    term.wait_screen("the wide draft", |screen| draft(screen).concat() == wide);
    term.resize(33, 40);
    let screen = term.wait_screen("the wide draft, narrower", |screen| {
        screen.cols == 33
            && screen.find("›").is_some()
            && draft(screen).concat() == wide
            && screen.strips() == [33]
    });
    let rows = draft(&screen);
    assert_eq!(rows.len(), 5, "{rows:?}");
    assert_eq!(typed_so_far(&screen), rows[rows.len() - 1]);
    term.resize(60, 40);
    term.wait_screen("the wide draft, as it was", |screen| {
        draft(screen).concat() == wide && draft(screen).len() == 3 && screen.strips() == [60]
    });
    term.keys(b"\r");
    assert_eq!(prompt(&mock, 2), wide);
    term.wait_for("re: 日本語");
    at_rest(&term, &dir);

    // A window too small for the draft shows the rows around the cursor,
    // in half of what the strip leaves, and says that there is more.
    // The strip is under them.
    term.type_text(&text);
    term.wait_screen("the draft again", |screen| same(&draft(screen), &text));
    term.resize(30, 8);
    let screen = term.wait_screen("a small window", |screen| {
        screen.cols == 30 && screen.strips() == [30] && screen.find("↑ ").is_some()
    });
    let lines = screen.lines();
    let top = lines.len() - 4;
    assert_eq!(screen.strip_row(), Some(top + 3), "{lines:?}");
    assert!(lines[top].starts_with("↑ "), "{lines:?}");
    assert!(lines[top + 2].ends_with("word30"), "{lines:?}");
    assert_eq!(screen.cursor_line(), lines[top + 2]);
    term.keys(b"\r");
    assert_eq!(prompt(&mock, 3), text);
    term.wait_for("re: word1");
    at_rest(&term, &dir);
    end(front, term, &dir);
}

fn a_narrower_window_that_wraps(front: Front) {
    resized(front, Reflow::Wraps, "wrap");
}

fn a_narrower_window_that_cuts(front: Front) {
    resized(front, Reflow::Cuts, "cut");
}

/// An approval and a question are answered on the same keys, and are not
/// the prompt's business: no history is offered or kept there, nothing is
/// completed, and what is pasted answers no approval.
fn prompts_keep_to_themselves(front: Front) {
    let mock = model();
    let dir = project(&format!("in-ask-{}", front.tag()));
    let mut cmd = atelier(&mock, &dir, &dir, &[]);
    cmd.env_remove("ATELIER_APPROVE");
    let mut term = start_in(front, cmd, &dir, (100, 30), Reflow::Wraps);
    say(&mut term, &dir, "say one", "re: say one");

    // An approval: only its keys answer it. What is pasted denies
    // nothing, and the keys of the prompt do nothing.
    term.line("run it");
    term.wait_for("allow tool 'bash'?");
    term.wait_screen("the approval in the strip", |screen| {
        screen
            .reversed()
            .iter()
            .any(|text| text.contains("approval needed"))
    });
    term.paste("n");
    term.paste("n\n");
    term.keys(UP);
    term.keys(b"\t");
    term.keys(CTRL_R);
    term.keys(b"y");
    wait_until("the command to have run", || dir.join("ran.txt").exists());
    wait_until("the turn to go on", || mock.requests() == 3);
    at_rest(&term, &dir);
    let screen = term.screen();
    assert_eq!(screen.cursor_line(), "›", "{}", screen.text());
    assert_eq!(screen.count("search:"), 0, "{}", screen.text());

    // A question: the line is the answer's. Up brings nothing back, Tab
    // completes nothing, Ctrl-R searches nothing — and a paste is part of
    // the answer.
    term.line("ask me");
    term.wait_for("? Which database?");
    term.wait_screen("the question in the strip", |screen| {
        screen
            .reversed()
            .iter()
            .any(|text| text.contains("waiting for your answer"))
    });
    term.keys(UP);
    term.type_text("/he");
    term.keys(b"\t");
    term.keys(CTRL_R);
    term.type_text("z");
    let screen = term.wait_line("› /hez");
    assert_eq!(screen.count("search:"), 0, "{}", screen.text());
    term.keys(CTRL_U);
    term.wait_line("›");
    term.paste("MariaDB, as before");
    term.wait_line("› MariaDB, as before");
    let turns = mock.requests();
    term.keys(b"\r");
    wait_until("the answer to reach the model", || mock.requests() > turns);
    let told = mock.bodies().last().cloned().unwrap();
    assert!(told.contains("MariaDB, as before"), "{told}");
    at_rest(&term, &dir);

    // What was typed to them is not what Up brings back.
    assert_eq!(history_file(&dir), ["say one", "run it", "ask me"]);
    term.keys(UP);
    term.wait_line("› ask me");
    term.keys(CTRL_C);
    term.wait_line("›");
    end(front, term, &dir);
}

/// Pastes are marked for as long as the keys are atelier's: not while a
/// running command has the keyboard, whose input is its own — and on a
/// full-screen screen what is pasted presses none of its keys.
fn screens_and_commands(front: Front) {
    let mock = model();
    let dir = project(&format!("in-keyb-{}", front.tag()));
    let mut term = start(front, &mock, &dir);
    say(&mut term, &dir, "say one", "re: say one");

    // The settings screen: `q` and `s` leave it, typed — not pasted.
    term.line("/config");
    term.wait_screen("the settings screen", |screen| {
        screen.alternate() && screen.find("atelier · settings").is_some()
    });
    assert!(term.screen().paste_marks);
    term.settle();
    let shown = term.screen().text();
    term.paste("qs\n");
    term.paste("q");
    term.settle();
    let screen = term.screen();
    assert!(screen.alternate(), "a paste left the settings screen");
    assert_eq!(screen.text(), shown);
    term.keys(b"q");
    term.wait_screen("the screen to be down", |screen| !screen.alternate());
    at_rest(&term, &dir);
    assert!(term.screen().paste_marks);

    // A command that runs: with Ctrl-T the keys are its own, as typed.
    term.line("hold");
    wait_until("the command to start", || dir.join("started").exists());
    term.wait_screen("the command to be known here", |screen| {
        screen.all().contains("⚙ bash")
    });
    press_until(&mut term, CTRL_T, "your keys now go to the command");
    term.wait_screen("pastes not to be marked", |screen| !screen.paste_marks);
    term.type_text("typed to the command\r");
    term.keys(CTRL_RIGHT_BRACKET);
    term.wait_for("back to atelier");
    term.wait_screen("pastes to be marked again", |screen| screen.paste_marks);
    std::fs::write(dir.join("go"), "").unwrap();
    term.wait_for("finished");
    at_rest(&term, &dir);
    assert_eq!(term.screen().cursor_line(), "›");
    // What the command was typed is no line of the history.
    assert_eq!(history_file(&dir), ["say one", "/config", "hold"]);
    end(front, term, &dir);
}

/// The Manager's dashboard acts on single keys: what is pasted there
/// presses none of them. On its prompt line a paste is text for the line,
/// newlines and all, and the line is edited with the keys of a session's
/// prompt.
#[test]
fn a_paste_presses_no_key_of_the_dashboard() {
    let mock = model();
    let dir = project("in-manager");
    let _guard = sessions::Managed(&dir);
    let cmd = atelier(&mock, &dir, &dir, &["manager"]);
    let mut term = Term::spawn(cmd, 100, 30, Reflow::Wraps);
    term.wait_for("Atelier Manager");
    term.wait_for("o order");
    assert!(term.screen().paste_marks);
    // `n` then Enter starts a session there, `o` starts an order, `q`
    // leaves. Pasted, they do nothing: the dashboard is still up, and as
    // it was, for the `o` that is typed.
    term.paste("q");
    term.paste("n\n");
    term.paste("o");
    term.keys(b"o");
    term.wait_for("Order for the Manager agent");
    let prompt_line = |screen: &Screen| -> String {
        let lines = screen.lines();
        let line = lines.iter().rfind(|line| line.starts_with(" ›"));
        line.cloned().unwrap_or_default()
    };
    let screen = term.wait_screen("the order's line", |screen| prompt_line(screen) == " ›");
    assert!(
        !screen.text().contains("Project directory"),
        "{}",
        screen.text()
    );

    // A paste goes into the line, and gives no order by its newline.
    term.type_text("tell them: ");
    term.paste("stop q\nand wait");
    let screen = term.wait_screen("the pasted order", |screen| {
        prompt_line(screen) == " › tell them: stop q⏎and wait"
    });
    assert_eq!(screen.before_cursor(), " › tell them: stop q⏎and wait");
    // Cut the last word and put it back; cut to the start of the line and
    // to its end; move by words.
    term.keys(CTRL_W);
    term.wait_screen("a word less", |screen| {
        prompt_line(screen) == " › tell them: stop q⏎and"
    });
    term.keys(CTRL_Y);
    term.wait_screen("the word again", |screen| {
        prompt_line(screen) == " › tell them: stop q⏎and wait"
    });
    term.keys(ALT_B);
    term.keys(CTRL_K);
    term.wait_screen("cut to the end", |screen| {
        prompt_line(screen) == " › tell them: stop q⏎and"
    });
    term.keys(CTRL_LEFT);
    term.keys(ALT_BACKSPACE);
    term.keys(CTRL_U);
    let screen = term.wait_screen("cut to the start", |screen| prompt_line(screen) == " › and");
    assert_eq!(screen.before_cursor(), " › ");
    // Keys that are the prompt's alone do nothing here: no line is
    // started, nothing is completed, and no history is gone through.
    term.keys(CTRL_J);
    term.keys(b"\t");
    term.keys(UP);
    term.keys(CTRL_R);
    term.type_text("!");
    term.wait_screen("the line as it was", |screen| {
        prompt_line(screen) == " › !and"
    });
    // Esc gives the order up: nothing was given, nothing started.
    term.keys(ESC);
    term.wait_screen("the dashboard's keys again", |screen| {
        prompt_line(screen).is_empty() && screen.text().contains("o order")
    });
    term.keys(b"q");
    assert_eq!(term.exit(), 0);
    assert!(!term.screen().paste_marks);
    let text = term.text();
    assert!(!text.contains("Background session ready"), "{text}");
    assert!(!text.contains("Starting"), "{text}");
    assert!(record(&dir, &dir).is_none(), "a pasted n started a session");
    assert!(
        record(&dir, &agent_dir(&dir)).is_none(),
        "an order was given"
    );
    assert!(ateliers_in(&dir).is_empty());
    assert!(ateliers_in(&agent_dir(&dir)).is_empty());
}

/// The Manager agent's conversation, opened from the dashboard, is a
/// session's like any other: what is entered there is its own history,
/// kept with its own state — not the history of a project, and not what
/// was typed on the dashboard's prompt line, which keeps none.
#[test]
fn the_manager_agent_s_conversation_has_a_history_of_its_own() {
    let mock = model();
    let dir = project("in-agent");
    // A project with a history.
    let mut term = start(Front::Own, &mock, &dir);
    say(&mut term, &dir, "for the project", "re: for the project");
    end(Front::Own, term, &dir);
    assert_eq!(history_file(&dir), ["for the project", "/quit"]);

    let agent = agent_dir(&dir);
    let cmd = atelier(&mock, &dir, &dir, &["manager"]);
    let mut term = Term::spawn(cmd, 100, 30, Reflow::Wraps);
    term.wait_for("o order");
    term.keys(b"o");
    term.wait_for("Order for the Manager agent");
    term.paste("an order\nof two lines");
    term.wait_screen("the order on the line", |screen| {
        screen.text().contains(" › an order⏎of two lines")
    });
    term.keys(b"\r");
    term.wait_for("Order given to the Manager agent");
    assert_eq!(prompt(&mock, 2), "an order\nof two lines");
    let idle = || {
        wait_until("the Manager agent to be idle", || {
            record(&dir, &agent)
                .and_then(|owner| owner_status(&owner))
                .is_some_and(|status| status["busy"] == false)
        });
    };
    idle();
    let host = record(&dir, &agent).unwrap()["pid"].as_u64().unwrap() as u32;

    // Its conversation: Enter on its row.
    term.keys(UP);
    term.wait_for("directs your sessions");
    term.keys(b"\r");
    term.wait_for("remote control of the session");
    term.wait_screen("its prompt", |screen| {
        !screen.alternate() && screen.cursor_line() == "›"
    });
    term.line("to the agent");
    assert_eq!(prompt(&mock, 3), "to the agent");
    term.wait_for("re: to the agent");
    idle();
    // Up brings back what was entered here, and nothing else.
    term.keys(UP);
    term.wait_line("› to the agent");
    term.keys(UP);
    term.type_text("!");
    term.wait_line("› to the agent!");
    term.keys(CTRL_C);
    term.wait_line("›");
    assert_eq!(history_of(&dir, &agent), ["to the agent"]);
    assert_eq!(history_file(&dir), ["for the project", "/quit"]);

    // Back on the dashboard, where the agent is closed.
    term.keys(b"\x04");
    term.wait_for("Back in Manager");
    term.keys(b"xy");
    term.wait_for("Closing background session");
    wait_until("the Manager agent to be gone", || {
        record(&dir, &agent).is_none() && !alive(host)
    });
    term.keys(b"q");
    assert_eq!(term.exit(), 0);
    assert!(!term.screen().paste_marks);
    assert!(ateliers_in(&dir).is_empty());
    assert!(ateliers_in(&agent).is_empty());
}
