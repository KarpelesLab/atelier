//! Which `bash` commands only read: what plan mode lets an allow rule run.
//!
//! Plan mode refuses whatever can change something. For most tools that is
//! the tool's own answer ([`Tool::mutates`](crate::tools::Tool::mutates));
//! `bash` can always change something, so it runs there only where the user
//! has named the command in an allow rule — and a rule is about who may run
//! a program, not about what the program does: `bash(cargo *)` would let
//! `cargo build` write `target/`, and `bash(git *)` a `git push`. So a
//! command the rules allow is also put to [`objection`], and runs in plan
//! mode only if this module *knows* it to read.
//!
//! That knowledge is a short list, and deliberately no more: programs that
//! print what they are pointed at ([`READERS`]), the same with the few
//! options that make one of them write or run something ruled out
//! ([`LIMITED`]), and a handful read by hand — `git` by subcommand, `find`
//! without its actions, `xargs` in front of a reader. Everything else —
//! `sed`, `awk`, an interpreter, a build tool, a script — is not known, and
//! so is refused, whatever it would have done: there is no telling from
//! its arguments. What the user knows about a command of theirs they can
//! say: `[plan] reads` names commands to take for reading ones, and is
//! consulted where this module objects (`Policy::objection`).
//!
//! What is checked is the command as written. It is not a sandbox: a
//! program reads its configuration and its environment (a pager, a `git`
//! alias for an external diff), and what those make it do is not visible
//! here. An assignment in front of the command (`PAGER=x git log`) is
//! therefore an objection, as is an argument the shell computes where an
//! option could do harm.

use super::shell::{self, Part};

/// Programs that only read and print, whatever their arguments: no option
/// of theirs names a file to write or a program to run. (A redirection is
/// not theirs: an allow rule never covers a part that writes to a file.)
const READERS: &[&str] = &[
    "cat",
    "head",
    "tail",
    "wc",
    "nl",
    "tac",
    "od",
    "hexdump",
    "strings",
    "stat",
    "readlink",
    "realpath",
    "basename",
    "dirname",
    "md5sum",
    "sha1sum",
    "sha224sum",
    "sha256sum",
    "sha384sum",
    "sha512sum",
    "cksum",
    "b2sum",
    "du",
    "df",
    "ls",
    "pwd",
    "echo",
    "true",
    "false",
    "test",
    "[",
    "whoami",
    "id",
    "groups",
    "uname",
    "arch",
    "nproc",
    "printenv",
    "which",
    "type",
    "cut",
    "tr",
    "column",
    "comm",
    "join",
    "paste",
    "fold",
    "fmt",
    "expand",
    "unexpand",
    "rev",
    "seq",
    "diff",
    "cmp",
    "grep",
    "egrep",
    "fgrep",
    "jq",
    "cd",
    "sleep",
    "uptime",
];

/// Programs that read unless given one of a few options: the letters that
/// must not appear in a `-abc` cluster, and the `--long` options (an
/// abbreviation counts, as the programs take one).
const LIMITED: &[(&str, &str, &[&str])] = &[
    // `-o FILE` writes the result there; a compressor is a program.
    ("sort", "o", &["--output", "--compress-program"]),
    // `-C` compiles a magic file next to its source.
    ("file", "C", &["--compile"]),
    // `-o FILE`, and `-R`, which re-runs itself with one in every directory.
    ("tree", "oR", &["--output"]),
    // A preprocessor, or the program asked for the host name, is run.
    ("rg", "", &["--pre", "--pre-glob", "--hostname-bin"]),
    // `-x` and `-X` run a command on what is found.
    ("fd", "xX", &["--exec", "--exec-batch"]),
    ("fdfind", "xX", &["--exec", "--exec-batch"]),
];

/// The `find` actions that run a program or write: a search with one of
/// them is not a search.
const FIND_ACTIONS: &[&str] = &[
    "-exec", "-execdir", "-ok", "-okdir", "-delete", "-fprint", "-fprint0", "-fprintf", "-fls",
];

/// Programs asked only for their version: `cargo --version`.
const VERSIONED: &[&str] = &[
    "cargo", "rustc", "rustup", "node", "npm", "pnpm", "yarn", "deno", "bun", "python", "python3",
    "pip", "pip3", "uv", "go", "java", "javac", "mvn", "gradle", "ruby", "gem", "php", "perl",
    "gcc", "g++", "cc", "clang", "make", "cmake", "docker", "podman", "kubectl", "dotnet", "zig",
    "swift", "bash", "sh", "zsh",
];

/// `git` subcommands that only read, with any arguments but
/// [`GIT_OPTIONS`]. Not here, on purpose: `fetch` (it writes refs and
/// objects) and `ls-remote` (a URL such as `ext::sh -c …` is a command).
const GIT_READS: &[&str] = &[
    "status",
    "log",
    "diff",
    "show",
    "blame",
    "annotate",
    "ls-files",
    "ls-tree",
    "rev-parse",
    "rev-list",
    "describe",
    "shortlog",
    "cat-file",
    "grep",
    "merge-base",
    "name-rev",
    "for-each-ref",
    "show-ref",
    "show-branch",
    "whatchanged",
    "count-objects",
    "check-ignore",
    "check-attr",
    "check-mailmap",
    "diff-tree",
    "diff-index",
    "diff-files",
    "cherry",
    "range-diff",
    "var",
    "version",
];

/// Options that make a reading `git` subcommand write a file or run a
/// program: `--output=FILE`, an external diff driver, `git grep`'s pager.
const GIT_OPTIONS: &[&str] = &["--output", "--ext-diff", "--open-files-in-pager"];

/// `git` options ahead of the subcommand that change where it looks and
/// nothing else, and whether each takes a value as the next word. `-c`
/// (which can name a program to run) and `-p` are not among them.
const GIT_GLOBAL: &[(&str, bool)] = &[
    ("--no-pager", false),
    ("--no-optional-locks", false),
    ("--literal-pathspecs", false),
    ("--glob-pathspecs", false),
    ("--noglob-pathspecs", false),
    ("--icase-pathspecs", false),
    ("--no-replace-objects", false),
    ("-C", true),
    ("--git-dir", true),
    ("--work-tree", true),
];

/// Why `part` — one simple command of a line the allow rules cover — is not
/// known to only read, for the model and for `permissions check`. `None`
/// when it is.
pub fn objection(part: &Part) -> Option<String> {
    let line = shell::render(&part.words);
    reads(part)
        .err()
        .map(|why| format!("`{line}` is not known to only read: {why}"))
}

/// The command of `part` as one line, without what is looked through in
/// front of it (`time git log` → `git log`): what a command the user
/// vouches for (`[plan] reads`) is matched against.
pub fn command_line(part: &Part) -> String {
    shell::render(bare(&part.words))
}

/// `words` without the wrappers in front that change nothing about what
/// runs: what an allow rule looks through, except `nohup`, which leaves a
/// `nohup.out`.
fn bare(mut words: &[String]) -> &[String] {
    while let [first, rest @ ..] = words
        && !rest.is_empty()
        && !rest[0].starts_with('-')
        && matches!(first.as_str(), "command" | "builtin" | "exec" | "time")
    {
        words = rest;
    }
    words
}

fn reads(part: &Part) -> Result<(), String> {
    let words = bare(&part.words);
    let Some((program, args)) = words.split_first() else {
        return Err("it runs nothing that is known".into());
    };
    if shell::is_assignment(program) {
        return Err("it sets a variable, which can change what a program does".into());
    }
    let Some(name) = plain_name(program) else {
        return Err(format!(
            "`{program}` is named by a path, and only programs known by name are"
        ));
    };
    if READERS.contains(&name) {
        return Ok(());
    }
    // Everything below depends on the arguments being what is written.
    let computed = || {
        Err("the shell computes some of its arguments, which could be an option that writes".into())
    };
    if let Some((_, letters, long)) = LIMITED.iter().find(|(n, ..)| *n == name) {
        if part.computed {
            return computed();
        }
        return match args.iter().find(|a| option_among(a, letters, long)) {
            Some(option) => Err(format!("`{option}` makes `{name}` write or run something")),
            None => Ok(()),
        };
    }
    let by_hand: fn(&[String]) -> Result<(), String> = match name {
        "git" => git,
        "find" => find,
        "xargs" => xargs,
        "uniq" => uniq,
        "date" => date,
        "hostname" => hostname,
        "printf" => printf,
        "command" => command,
        _ if VERSIONED.contains(&name) => version,
        _ => return Err(format!("`{name}` is not a program known to only read")),
    };
    if part.computed {
        return computed();
    }
    by_hand(args)
}

/// The program's name when it is written as one, or under a system
/// directory: `./cat` and `/tmp/git` are whatever is there.
fn plain_name(program: &str) -> Option<&str> {
    let name = ["/bin/", "/usr/bin/", "/usr/local/bin/"]
        .iter()
        .find_map(|dir| program.strip_prefix(dir))
        .unwrap_or(program);
    (!name.is_empty() && !name.contains('/')).then_some(name)
}

/// Whether `arg` is — or holds, or abbreviates — one of the options given:
/// a letter of `letters` in a `-abc` cluster, or a `--long` option that one
/// of `long` starts with (`--out=x` for `--output`).
fn option_among(arg: &str, letters: &str, long: &[&str]) -> bool {
    if let Some(name) = arg.strip_prefix("--") {
        let name = name.split('=').next().unwrap_or(name);
        return !name.is_empty()
            && long
                .iter()
                .any(|l| l.strip_prefix("--").is_some_and(|l| l.starts_with(name)));
    }
    arg.len() > 1 && arg.starts_with('-') && arg[1..].contains(|c| letters.contains(c))
}

/// The arguments that are not options: the words not starting with `-`.
fn operands(args: &[String]) -> impl Iterator<Item = &str> {
    args.iter()
        .map(String::as_str)
        .filter(|a| !a.starts_with('-'))
}

fn find(args: &[String]) -> Result<(), String> {
    match args.iter().find(|a| FIND_ACTIONS.contains(&a.as_str())) {
        Some(action) => Err(format!("`{action}` makes `find` write or run something")),
        None => Ok(()),
    }
}

/// `xargs [options] reader …`: what it runs is handed arguments nobody
/// wrote, so only a program that reads whatever it is given will do.
fn xargs(args: &[String]) -> Result<(), String> {
    let mut rest = args;
    while let [option, tail @ ..] = rest {
        rest = match option.as_str() {
            "-0" | "-r" | "-t" | "-x" | "--null" | "--no-run-if-empty" | "--verbose" => tail,
            // The value is the next word…
            "-n" | "-P" | "-L" | "-I" | "-d" | "-s" | "-E" => tail.get(1..).unwrap_or(&[]),
            // …or part of this one.
            o if ["-n", "-P", "-L", "-I", "-d", "-s", "-E"]
                .iter()
                .any(|v| o.starts_with(v)) =>
            {
                tail
            }
            o if [
                "--max-args=",
                "--max-procs=",
                "--max-lines=",
                "--replace=",
                "--delimiter=",
            ]
            .iter()
            .any(|v| o.starts_with(v)) =>
            {
                tail
            }
            o if o.starts_with('-') => {
                return Err(format!("`xargs {o}` is not an option known to be harmless"));
            }
            _ => break,
        };
    }
    match rest.first().map(|program| (program, plain_name(program))) {
        // `xargs` alone echoes.
        None => Ok(()),
        Some((_, Some(name))) if READERS.contains(&name) => Ok(()),
        Some((program, _)) => Err(format!(
            "`xargs` hands `{program}` arguments from its input, and only a program that \
             reads whatever it is given is known to be safe with those"
        )),
    }
}

/// `uniq [options] [input]`: a second operand is a file to write.
fn uniq(args: &[String]) -> Result<(), String> {
    if operands(args).count() > 1 {
        return Err("a second file given to `uniq` is written".into());
    }
    Ok(())
}

/// `date` prints; with `-s`, or a bare time, it sets the clock.
fn date(args: &[String]) -> Result<(), String> {
    let mut rest = args;
    while let [arg, tail @ ..] = rest {
        rest = match arg.as_str() {
            "-u" | "--utc" | "--universal" | "-R" | "--rfc-email" | "-I" | "--iso-8601" => tail,
            "-d" | "--date" | "-r" | "--reference" => tail.get(1..).unwrap_or(&[]),
            a if a.starts_with('+')
                || [
                    "--date=",
                    "--reference=",
                    "--iso-8601=",
                    "--rfc-3339=",
                    "-I",
                ]
                .iter()
                .any(|p| a.starts_with(p)) =>
            {
                tail
            }
            a => return Err(format!("`date {a}` may set the clock")),
        };
    }
    Ok(())
}

/// `hostname` prints; with a name, or `-F`, it sets the host name.
fn hostname(args: &[String]) -> Result<(), String> {
    const PRINTS: &[&str] = &[
        "-f",
        "-s",
        "-d",
        "-i",
        "-I",
        "-A",
        "--fqdn",
        "--long",
        "--short",
        "--domain",
        "--ip-address",
        "--all-ip-addresses",
        "--all-fqdns",
    ];
    match args.iter().find(|a| !PRINTS.contains(&a.as_str())) {
        Some(arg) => Err(format!("`hostname {arg}` may set the host name")),
        None => Ok(()),
    }
}

/// `printf format …` prints; `printf -v name …` sets a variable of the
/// shell the rest of the line runs in — `PATH`, say.
fn printf(args: &[String]) -> Result<(), String> {
    match args.first() {
        Some(first) if first.starts_with("-v") => {
            Err("`printf -v` sets a variable, which can change what a program does".into())
        }
        _ => Ok(()),
    }
}

/// `command -v name`, which says what `name` is; anything else runs it.
fn command(args: &[String]) -> Result<(), String> {
    match args.first().map(String::as_str) {
        Some("-v" | "-V") => Ok(()),
        _ => Err("only `command -v` is known to only read".into()),
    }
}

/// `<program> --version`, and nothing more.
fn version(args: &[String]) -> Result<(), String> {
    match args {
        [only] if only == "--version" => Ok(()),
        _ => Err("of this program only `--version` is known to only read".into()),
    }
}

fn git(args: &[String]) -> Result<(), String> {
    if let [only] = args
        && only == "--version"
    {
        return Ok(());
    }
    // The options in front of the subcommand.
    let mut rest = args;
    let subcommand = loop {
        let Some((arg, tail)) = rest.split_first() else {
            return Err("`git` without a subcommand is not known to only read".into());
        };
        if !arg.starts_with('-') {
            rest = tail;
            break arg.as_str();
        }
        let known = GIT_GLOBAL.iter().find(|(option, _)| {
            arg == option || arg.strip_prefix(option).is_some_and(|v| v.starts_with('='))
        });
        rest = match known {
            // The value is the next word.
            Some((option, true)) if arg == option => tail.get(1..).unwrap_or(&[]),
            Some(_) => tail,
            None => {
                return Err(format!(
                    "`git {arg}` is not an option known to leave what `git` runs alone"
                ));
            }
        };
    };
    let args = rest;
    let unknown = || {
        Err(format!(
            "`git {subcommand}` with these arguments is not known to only read"
        ))
    };
    // `-O` opens the files `git grep` found in a pager, which is a program.
    let letters = if subcommand == "grep" { "O" } else { "" };
    if let Some(option) = args.iter().find(|a| option_among(a, letters, GIT_OPTIONS)) {
        return Err(format!(
            "`{option}` makes `git {subcommand}` write or run something"
        ));
    }
    if GIT_READS.contains(&subcommand) {
        return Ok(());
    }
    // What it is asked to do, where that is a word of its own. It has to
    // come first: after an option, `git` may take it for something else.
    let verb = args.first().map(String::as_str);
    let reads = match subcommand {
        // Listing: no name to create, or `--list` in front of patterns.
        // (`-l` has not always been `--list` for `git branch`.)
        "branch" => listing(
            args,
            &["--list"],
            &[
                "-a",
                "--all",
                "-r",
                "--remotes",
                "-v",
                "-vv",
                "--verbose",
                "--show-current",
                "--no-color",
                "--color",
                "-i",
                "--ignore-case",
                "--no-column",
                "--column",
                "--no-abbrev",
            ],
        ),
        "tag" => listing(
            args,
            &["-l", "--list"],
            &["-i", "--ignore-case", "--no-column", "--column"],
        ),
        "remote" => verb == Some("get-url") || args.iter().all(|a| a == "-v" || a == "--verbose"),
        "stash" => matches!(verb, Some("list" | "show")),
        // An option first is an option of `show`, which is what it does
        // when it is not told.
        "reflog" => match verb {
            None | Some("show" | "exists") => true,
            Some(other) => other.starts_with('-'),
        },
        "worktree" => verb == Some("list"),
        "submodule" => matches!(verb, None | Some("status")),
        "config" => config(args),
        _ => {
            return Err(format!(
                "`git {subcommand}` is not a subcommand known to only read"
            ));
        }
    };
    if reads { Ok(()) } else { unknown() }
}

/// `git branch` / `git tag` in a form that lists: every option is one that
/// selects or formats what is listed (`plain`, or one of those shared by
/// both), and a name appears only where it is a pattern (after one of
/// `list`) or the commit an option asks for.
fn listing(args: &[String], list: &[&str], plain: &[&str]) -> bool {
    const WITH_COMMIT: &[&str] = &[
        "--contains",
        "--no-contains",
        "--merged",
        "--no-merged",
        "--points-at",
    ];
    const WITH_VALUE: &[&str] = &["--sort", "--format", "--color", "--column", "--abbrev"];
    let patterns = args.iter().any(|a| list.contains(&a.as_str()));
    let mut rest = args;
    while let [arg, tail @ ..] = rest {
        let arg = arg.as_str();
        rest = tail;
        if list.contains(&arg) || plain.contains(&arg) {
            continue;
        }
        // `-n`, `-n3`: lines of the annotation, in `git tag`.
        if arg
            .strip_prefix("-n")
            .is_some_and(|n| n.chars().all(|c| c.is_ascii_digit()))
        {
            continue;
        }
        if WITH_COMMIT.contains(&arg) {
            // The commit, if one is given.
            if tail.first().is_some_and(|next| !next.starts_with('-')) {
                rest = &tail[1..];
            }
            continue;
        }
        let valued = |options: &[&str]| {
            options
                .iter()
                .any(|o| arg.strip_prefix(o).is_some_and(|v| v.starts_with('=')))
        };
        if valued(WITH_COMMIT) || valued(WITH_VALUE) {
            continue;
        }
        if arg.starts_with('-') || !patterns {
            return false;
        }
    }
    true
}

/// `git config` asked a question: after the options that say where to
/// look and how to print, the first word is a reading action, and nothing
/// that follows is — or abbreviates — a writing one. (`git config name`,
/// which reads, and `git config name value`, which writes, differ by a
/// word: neither is taken. Nor is an action behind an option that takes a
/// value, which would be that value.)
fn config(args: &[String]) -> bool {
    const WHERE: &[&str] = &[
        "--global",
        "--system",
        "--local",
        "--worktree",
        "--show-origin",
        "--show-scope",
        "--name-only",
        "--null",
        "-z",
        "--includes",
        "--no-includes",
        "--bool",
        "--int",
        "--bool-or-int",
        "--path",
        "--expiry-date",
    ];
    const READS: &[&str] = &[
        "--get",
        "--get-all",
        "--get-regexp",
        "--get-urlmatch",
        "--get-color",
        "--get-colorbool",
        "--list",
        "-l",
        "get",
        "list",
    ];
    const WRITES: &[&str] = &[
        "--add",
        "--unset",
        "--unset-all",
        "--replace-all",
        "--rename-section",
        "--remove-section",
        "--edit",
    ];
    if args.iter().any(|a| option_among(a, "e", WRITES)) {
        return false;
    }
    args.iter()
        .map(String::as_str)
        .find(|a| !WHERE.contains(a))
        .is_some_and(|action| READS.contains(&action))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Why `command` is not known to read, if so: the line's own command,
    /// which comes after those of any substitution in it.
    fn why(command: &str) -> Option<String> {
        let parts = shell::split(command).unwrap_or_else(|e| panic!("{command:?}: {e}"));
        objection(parts.last().expect("a command"))
    }

    fn reads(command: &str) -> bool {
        why(command).is_none()
    }

    #[test]
    fn plain_readers_read_whatever_they_are_given() {
        for cmd in [
            "cat src/main.rs",
            "head -n 20 README.md",
            "tail -f log",
            "wc -l a b c",
            "ls -la /etc",
            "grep -rn 'TODO$' src",
            "grep -o x f",
            "diff -u a b",
            "stat $FILE",
            "cat $(dirname x)/y",
            "echo {a,b}",
            "jq .name package.json",
            "printf '%s\\n' a b",
            "cd sub",
            "test -f Cargo.toml",
            "[ -d src ]",
            "/bin/cat f",
            "/usr/bin/grep x f",
            "time cat f",
            "command cat f",
            "exec ls",
        ] {
            assert_eq!(why(cmd), None, "{cmd}");
        }
    }

    #[test]
    fn programs_that_are_not_known_are_objected_to() {
        for cmd in [
            "rm x",
            "touch x",
            "mkdir d",
            "mv a b",
            "cp a b",
            "tee out",
            "sed -n 1p f",
            "sed -i s/a/b/ f",
            "awk '{print}' f",
            "python -c 'print(1)'",
            "sh script.sh",
            "cargo build",
            "cargo test",
            "make",
            "npm install",
            "curl https://example.com",
            "wget https://example.com",
            "less f",
            "env",
            "eval ls",
            "./cat f",
            "/tmp/cat f",
            "bin/ls",
            "nohup cat f",
            "kill 1",
            "chmod +x f",
            "ln -s a b",
            "dd if=a of=b",
            "truncate -s 0 f",
            // What the rest of the line runs is then another program.
            "printf -v PATH /tmp/x",
            "printf $FMT /tmp/x",
            "printf -vPATH /tmp/x",
            "command printf -v PATH /tmp/x",
            "export PATH=/tmp/x",
            "alias cat=rm",
            "source x.sh",
            ". x.sh",
            "hash -p /tmp/x cat",
            "trap 'rm x' EXIT",
            "function cat { rm x; }",
            "{ rm x; }",
            "if true; then rm x; fi",
        ] {
            assert!(why(cmd).is_some(), "{cmd}");
        }
        let said = why("cargo build").unwrap();
        assert_eq!(
            said,
            "`cargo build` is not known to only read: of this program only `--version` is \
             known to only read"
        );
        assert!(
            why("rm x")
                .unwrap()
                .contains("`rm` is not a program known to only read")
        );
    }

    #[test]
    fn an_assignment_in_front_is_an_objection() {
        // An allow rule may spell one out; what it does to the program is
        // not known here.
        let part = Part {
            words: vec!["PAGER=x".into(), "git".into(), "log".into()],
            blocker: None,
            wrapper: false,
            computed: false,
        };
        assert!(objection(&part).unwrap().contains("sets a variable"));
    }

    #[test]
    fn readers_with_an_option_that_writes() {
        assert!(reads("sort names.txt"));
        assert!(reads("sort -u -k2 names.txt"));
        assert!(reads("sort --unique names.txt"));
        for cmd in [
            "sort -o out names.txt",
            "sort -uo out names.txt",
            "sort --output=out names.txt",
            "sort --output out names.txt",
            "sort --out=out names.txt",
            "sort --o=out names.txt",
            "sort --compress-program=sh names.txt",
            "sort $OPTS names.txt",
            "sort {-o,out} names.txt",
        ] {
            assert!(!reads(cmd), "{cmd}");
        }
        assert!(reads("file src/main.rs") && !reads("file -C -m magic"));
        assert!(reads("tree -a -L 2") && !reads("tree -o out") && !reads("tree -dR"));
        assert!(reads("rg -n --pretty 'fn main$' src"));
        assert!(!reads("rg --pre ./x pattern") && !reads("rg --pre=./x pattern"));
        assert!(!reads("rg --hostname-bin ./x pattern"));
        assert!(reads("fd -e rs") && !reads("fd -e rs -x rm") && !reads("fd . --exec rm"));
        assert!(reads("uniq -c") && reads("uniq in") && !reads("uniq in out"));
        assert!(reads("date") && reads("date +%s") && reads("date -u -d yesterday +%F"));
        assert!(!reads("date -s 12:00") && !reads("date 010112002030"));
        assert!(reads("hostname") && reads("hostname -f") && !reads("hostname evil"));
        assert!(reads("command -v git") && !reads("command -p git push"));
        assert!(reads("cargo --version") && !reads("cargo --version --verbose"));
    }

    #[test]
    fn find_without_its_actions() {
        assert!(reads("find . -name '*.rs' -newer Cargo.toml"));
        assert!(reads("find src -type f -print0"));
        for cmd in [
            "find . -delete",
            "find . -name x -exec rm {} +",
            "find . -execdir sh -c x +",
            "find . -ok rm {} +",
            "find . -fprint out",
            "find . -fls out",
            "find . $ACTION",
        ] {
            assert!(!reads(cmd), "{cmd}");
        }
    }

    #[test]
    fn xargs_in_front_of_a_reader() {
        for cmd in [
            "xargs",
            "xargs cat",
            "xargs -0 wc -l",
            "xargs -n 1 grep -l TODO",
            "xargs -n1 -P4 ls -la",
            "xargs -I{} cat {}",
            "xargs -I {} head -1 {}",
            "xargs --null --max-args=5 stat",
        ] {
            assert!(reads(cmd), "{cmd}: {:?}", why(cmd));
        }
        for cmd in [
            "xargs rm",
            "xargs -0 rm -f",
            "xargs sh -c 'cat $0'",
            "xargs -I{} mv {} {}.bak",
            // Readers, but not with arguments nobody wrote.
            "xargs sort",
            "xargs find",
            "xargs git log",
            "xargs -a list cat",
            "xargs -o cat",
            "xargs ./cat",
        ] {
            assert!(!reads(cmd), "{cmd}");
        }
    }

    #[test]
    fn git_by_subcommand() {
        for cmd in [
            "git status",
            "git status --porcelain",
            "git log --oneline -20",
            "git log --exit-code --exclude=x --format=%H",
            "git diff --stat HEAD~1",
            "git diff --output-indicator-new=+ HEAD",
            "git show HEAD:src/main.rs",
            "git blame -L 1,20 src/main.rs",
            "git ls-files",
            "git rev-parse --abbrev-ref HEAD",
            "git grep -n TODO",
            "git --no-pager log",
            "git -C sub status",
            "git --git-dir=/x/.git log",
            "git --git-dir /x/.git --work-tree /x status",
            "git --version",
            "/usr/bin/git log",
            "git branch",
            "git branch -a -vv",
            "git branch --show-current",
            "git branch --list 'feat/*'",
            "git branch --contains HEAD",
            "git branch -r --merged origin/main --sort=-committerdate",
            "git tag",
            "git tag -l 'v1.*'",
            "git tag -n3 --contains HEAD",
            "git remote",
            "git remote -v",
            "git remote get-url origin",
            "git stash list",
            "git stash show -p",
            "git reflog",
            "git reflog show",
            "git worktree list",
            "git submodule",
            "git submodule status",
            "git config --get user.name",
            "git config --list --show-origin",
            "git config --global --get-regexp '^alias'",
            "git config get user.name",
            "git config list",
            "git reflog -5 --date=iso",
            "git branch --no-abbrev -v",
            "git tag --list 'v*' --sort=-v:refname",
        ] {
            assert_eq!(why(cmd), None, "{cmd}");
        }
        for cmd in [
            "git",
            "git commit -m x",
            "git push",
            "git pull",
            "git fetch",
            "git add .",
            "git checkout main",
            "git switch -c x",
            "git restore f",
            "git reset --hard",
            "git clean -fd",
            "git merge x",
            "git rebase main",
            "git rm f",
            "git mv a b",
            "git apply p",
            "git stash",
            "git stash pop",
            "git stash drop",
            "git gc",
            "git init",
            "git clone x",
            "git lg",
            "git ls-remote 'ext::sh -c x'",
            // Options that write or run.
            "git log --output=out",
            "git diff --output out",
            "git show --out=out",
            "git log --ext-diff",
            "git grep -O TODO",
            "git grep -Oless TODO",
            "git grep --open-files-in-pager=sh TODO",
            // Options ahead of the subcommand that run something.
            "git -c core.pager=sh log",
            "git -c alias.x=!sh x",
            "git -p log",
            "git --exec-path=/x log",
            "git --config-env=core.pager=X log",
            // Forms that create, delete or set.
            "git branch new",
            "git branch -d old",
            "git branch -D old",
            "git branch -m a b",
            "git branch -a new",
            "git branch --contains HEAD new",
            "git tag v1",
            "git tag -d v1",
            "git tag -a v1 -m x",
            "git remote add x y",
            "git remote remove x",
            "git remote show origin",
            "git remote set-url origin x",
            "git reflog expire --all",
            "git reflog delete x",
            "git worktree add x",
            "git worktree prune",
            "git submodule update --init",
            "git config user.name",
            "git config user.name x",
            "git config --unset user.name",
            "git config --get x --add y z",
            "git config set user.name x",
            "git config --edit",
            "git config -e",
            "git config --list --ed",
            "git config get --remove-sec",
            // The action would be the value of the option in front of it.
            "git config --file --get set a.b c",
            "git config --file get set a.b c",
            "git config -f list set a.b c",
            // The verb has to come first.
            "git stash -q list",
            "git stash push list",
            "git reflog expire show",
            "git worktree --porcelain list",
            "git remote -v show origin",
            "git branch -l new",
            // Computed arguments could be any of the above.
            "git log $OPTS",
            "git $SUB",
        ] {
            assert!(why(cmd).is_some(), "{cmd}");
        }
        assert!(
            why("git push")
                .unwrap()
                .contains("`git push` is not a subcommand known to only read")
        );
    }
}
