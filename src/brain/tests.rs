use super::*;
use crate::tools::FileState;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn remote() -> PathBuf {
    let dir = crate::testdir::dir("brain").join("personal notes.git");
    let result = Command::new("git")
        .args(["init", "--bare", "-q", "-b", "main"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    dir
}

fn checkout(remote: &Path) -> Repo {
    let repo = Repo::new(remote.to_str().unwrap(), &crate::testdir::dir("user")).unwrap();
    let _lock = repo.lock().unwrap();
    repo.sync(true).unwrap();
    repo
}

fn save(repo: &Repo, name: &str, content: &str) {
    let result = repo
        .edit(name, Some(content), &mut FileState::new())
        .unwrap();
    assert!(result.contains("pushed"), "{result}");
}

#[test]
fn a_remote_is_the_users_choice_alone() {
    let user: Settings =
        tomlproc::serde::from_str("[brain]\nrepo = 'git@example.org:me/brain.git'").unwrap();
    let project: Settings = tomlproc::serde::from_str("[brain]\nrepo = '/elsewhere'").unwrap();
    assert_eq!(
        Settings::layered(&user, &project).brain.repo,
        user.brain.repo
    );
    assert!(
        Settings::layered(&Settings::default(), &project)
            .brain
            .repo
            .is_none()
    );
    let encoded = tomlproc::serde::to_string_pretty(&user).unwrap();
    assert!(encoded.contains("[brain]"));
    assert!(
        !tomlproc::serde::to_string_pretty(&Settings::default())
            .unwrap()
            .contains("[brain]")
    );
    let data = crate::testdir::dir("data");
    for bad in [
        "",
        "relative/path",
        "-u",
        "ext::command",
        "https://x\nother",
    ] {
        assert!(Repo::new(bad, &data).is_err(), "{bad}");
    }
    for ok in [
        "git@example.org:me/brain",
        "ssh://git@example.org/me/brain.git",
        "https://example.org/brain.git",
        "/tmp/test.git",
    ] {
        assert!(Repo::new(ok, &data).is_ok());
    }
}

#[test]
fn a_note_round_trips_with_its_index_and_deletion() {
    let remote = remote();
    let repo = checkout(&remote);
    let name = "codebase/one";
    save(&repo, name, "# Private body");
    let other = checkout(&remote);
    let index = fs::read_to_string(other.dir.join("brain/index.md")).unwrap();
    assert_eq!(index, "# Brain\n\n## Codebase\n- [[codebase/one]]\n");
    let item = other.gather(&remote).unwrap();
    assert!(item.standing && item.body.contains("[[codebase/one]]"));
    assert!(!item.body.contains("Private body"));
    let mut state = FileState::new();
    assert!(other.edit(name, None, &mut state).is_err());
    assert_eq!(other.read(name, &mut state).unwrap(), "# Private body");
    assert!(
        other
            .edit(name, Some("# Private body"), &mut state)
            .unwrap()
            .contains("unchanged")
    );
    assert!(
        other
            .edit(name, None, &mut state)
            .unwrap()
            .contains("pushed")
    );
    repo.sync(true).unwrap();
    assert_eq!(repo.index().unwrap(), "# Brain\n");
    assert!(!repo.dir.join("brain/codebase/one.md").exists());
}

#[test]
fn independent_edits_merge_and_conflicting_notes_stay_on_their_own_branches() {
    let remote = remote();
    let one = checkout(&remote);
    save(&one, "principles/base", "original");
    let two = checkout(&remote);
    save(&one, "principles/a", "one");
    save(&two, "principles/b", "two");
    one.sync(true).unwrap();
    let index = fs::read_to_string(one.dir.join("brain/index.md")).unwrap();
    assert!(index.contains("[[principles/a]]") && index.contains("[[principles/b]]"));
    let mut state = FileState::new();
    one.read("principles/base", &mut state).unwrap();
    two.read("principles/base", &mut state).unwrap();
    one.edit("principles/base", Some("first"), &mut state)
        .unwrap();
    let result = two
        .edit("principles/base", Some("second"), &mut state)
        .unwrap();
    assert!(result.contains("conflicting brain notes"), "{result}");
    two.check().unwrap();
    assert_eq!(two.read("principles/base", &mut state).unwrap(), "second");
    assert_eq!(
        checkout(&remote)
            .read("principles/base", &mut state)
            .unwrap(),
        "first"
    );
}

#[test]
fn offline_commits_survive_and_a_later_sync_pushes_them() {
    let remote = remote();
    let repo = checkout(&remote);
    let offline = remote.with_extension("offline");
    fs::rename(&remote, &offline).unwrap();
    let result = repo
        .edit("plans/index", Some("# Plans"), &mut FileState::new())
        .unwrap();
    assert!(result.contains("committed locally"), "{result}");
    fs::rename(offline, &remote).unwrap();
    assert!(repo.sync(false).is_err()); // no retries that push in plan mode
    assert_eq!(checkout(&remote).index().unwrap(), "# Brain\n");
    repo.sync(true).unwrap();
    assert!(
        checkout(&remote)
            .index()
            .unwrap()
            .contains("[[plans/index]]")
    );
    // A lost acknowledgement mustn't turn into another push later.
    repo.mark_pending().unwrap();
    repo.sync(true).unwrap();
    assert!(
        repo.git(&["for-each-ref", "refs/atelier/"])
            .unwrap()
            .is_empty()
    );
}

#[test]
fn paths_secrets_stale_edits_and_unrelated_files_are_guarded() {
    let repo = checkout(&remote());
    let mut state = FileState::new();
    for bad in [
        "index",
        "",
        "a//x",
        "../x",
        "/etc/passwd",
        ".git/config",
        "plans/../x",
        "a\\b",
        "note.txt",
    ] {
        assert!(repo.edit(bad, Some("x"), &mut state).is_err(), "{bad}");
    }
    for bad in ["", "token=should-not-leak", &"x".repeat(8193)] {
        assert!(repo.edit("topic", Some(bad), &mut state).is_err());
    }
    assert!(!repo.dir.join("brain").exists());
    save(&repo, "topic", "first");
    repo.read("topic", &mut state).unwrap();
    let mut someone_else = FileState::new();
    repo.read("topic", &mut someone_else).unwrap();
    repo.edit("topic", Some("second"), &mut someone_else)
        .unwrap();
    assert!(repo.edit("topic", Some("third"), &mut state).is_err());
    fs::write(repo.dir.join("unrelated"), "private").unwrap();
    repo.git(&["add", "unrelated"]).unwrap();
    assert!(repo.edit("new", Some("hello"), &mut state).is_err());
    assert_eq!(
        repo.git(&["diff", "--cached", "--name-only"]).unwrap(),
        "unrelated"
    );
    repo.git(&["commit", "-qm", "manual work"]).unwrap();
    assert!(repo.sync(true).is_err());
    assert!(repo.edit("new", Some("hello"), &mut state).is_err());
    assert!(
        repo.git(&["ls-tree", "origin/main", "unrelated"])
            .unwrap()
            .is_empty()
    );
}

#[cfg(unix)]
#[test]
fn a_remote_symlink_never_redirects_a_note_or_the_index() {
    let remote = remote();
    let one = checkout(&remote);
    let outside = crate::testdir::dir("outside");
    fs::write(outside.join("note.md"), "private").unwrap();
    fs::create_dir_all(one.dir.join("brain")).unwrap();
    std::os::unix::fs::symlink(&outside, one.dir.join("brain/linked")).unwrap();
    std::os::unix::fs::symlink(outside.join("note.md"), one.dir.join("brain/index.md")).unwrap();
    one.git(&["add", "brain"]).unwrap();
    one.git(&["commit", "-qm", "links"]).unwrap();
    one.git(&["push", "origin", "HEAD"]).unwrap();
    let two = checkout(&remote);
    let mut state = FileState::new();
    assert!(two.read("linked/note", &mut state).is_err());
    assert!(two.edit("linked/new", Some("no"), &mut state).is_err());
    assert!(two.edit("other", Some("no"), &mut state).is_err());
    assert_eq!(
        fs::read_to_string(outside.join("note.md")).unwrap(),
        "private"
    );
    assert!(!outside.join("new.md").exists());
}

#[test]
fn workflow_focus_is_verbatim_and_only_ruminate_uses_past_prompts() {
    use crate::session::archive::{Archive, Book, Checkpoint};
    let root = crate::testdir::dir("workflows");
    let mut book = Book::new("codex", "example");
    for prompt in ["prefer smaller patches", "password=not-for-the-model"] {
        book.points.push(Checkpoint {
            prompt: prompt.into(),
            before: Default::default(),
            edits: vec![],
            incomplete: false,
            partial: false,
        });
    }
    Archive::at(&root).unwrap().save(&mut book).unwrap();
    for command in ["reflect", "meditate", "plan", "review", "ruminate"] {
        let prompt = workflows::prompt(&root, &format!("{command} the user's   focus")).unwrap();
        assert!(prompt.contains("the user's   focus"));
        assert!(!prompt.contains("not-for-the-model"));
        assert_eq!(
            prompt.contains("prefer smaller patches"),
            command == "ruminate"
        );
    }
}

#[test]
fn the_origin_cannot_be_redirected() {
    let one = remote();
    let repo = checkout(&one);
    let two = remote();
    repo.git(&[
        "remote",
        "set-url",
        "--push",
        "origin",
        two.to_str().unwrap(),
    ])
    .unwrap();
    assert!(repo.lock().is_err());
    repo.git(&["remote", "set-url", "origin", two.to_str().unwrap()])
        .unwrap();
    assert!(repo.lock().is_err());
}
