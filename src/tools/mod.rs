//! Built-in tools and the tool registry.
//!
//! # Contract (stable — implementers must not change these signatures)
//!
//! A tool implements [`Tool`]: it advertises a [`ToolSpec`] (name, description,
//! JSON-Schema parameters) and runs via [`Tool::call`], receiving parsed
//! arguments and a [`ToolCtx`]. [`builtin_registry`] assembles the default set.
//!
//! Every filesystem/exec tool is sandboxed to the project root
//! ([`ToolCtx::resolve`]) and records reads through [`FileState`] so `Edit` can
//! reject writes against a stale read.
//!
//! ## For the implementer (owns `src/tools/`)
//!
//! Implement [`builtin_registry`] and add one module per tool
//! (`read`, `write`, `edit`, `bash`, `grep`, `glob`, `ls`). Register each in
//! `builtin_registry`. Do not edit files outside `src/tools/`.

// Contract surface is consumed by the tools implementation (in progress) and by
// the agent loop; drop this once every item is wired up.
#![allow(dead_code)]

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Result, bail};
use serde_json::Value;

use crate::permissions::screen::Screen;
pub use crate::provider::ToolSpec;

pub mod apply_patch;
pub mod ask;
pub mod bash;
pub mod change;
mod edit;
pub mod files;
pub mod filter;
mod glob;
mod grep;
mod ls;
mod memory;
mod multiedit;
mod notebook;
pub(crate) mod pty;
mod read;
pub(crate) use read::MAX_IMAGE_BYTES;
pub(crate) mod skill;
pub mod spill;
mod symbols;
pub mod task;
pub mod terminal;
mod todo;
mod tree;
mod web_fetch;
mod web_search;
mod write;

/// Execution context handed to every tool call.
pub struct ToolCtx<'a> {
    /// Absolute project root. All tool file access stays within it.
    pub project_root: &'a Path,
    /// Read-state tracker, shared across a session.
    pub fstate: &'a mut FileState,
    /// This call went through approval (the user said yes, or policy allows
    /// it). A tool whose [`Tool::requires_approval_in`] asks for approval only
    /// in some cases — `read` outside the project — checks this before doing
    /// the unconfined thing, so calling it directly can't skip the prompt.
    pub approved: bool,
}

impl ToolCtx<'_> {
    /// Resolve a (possibly relative) path against the project root and reject
    /// anything that escapes it. Use this in every tool that touches the fs.
    pub fn resolve(&self, path: &str) -> Result<PathBuf> {
        confine(self.project_root, path)
    }
}

/// Resolve `path` against `root` and reject anything that escapes it. The shared
/// confinement check behind [`ToolCtx::resolve`] — also used by the mediated
/// `fs` of the `node` tool so scripts stay inside the project.
pub fn confine(root: &Path, path: &str) -> Result<PathBuf> {
    let p = Path::new(path);
    let joined = if p.is_absolute() {
        p.to_path_buf()
    } else {
        root.join(p)
    };
    let normalized = normalize(&joined);
    if !normalized.starts_with(root) {
        bail!("path {path:?} escapes the project root");
    }
    Ok(normalized)
}

/// The `path` argument, also accepting the names Claude models are used to
/// (`file_path`, `notebook_path`) so a habitual call still lands.
pub fn path_arg(args: &Value) -> Result<&str> {
    ["path", "file_path", "notebook_path"]
        .iter()
        .find_map(|k| args.get(*k).and_then(Value::as_str))
        .ok_or_else(|| anyhow::anyhow!("missing required argument 'path'"))
}

/// What a running call has of the session that runs it, beyond its
/// [`ToolCtx`]: the things a tool can neither know nor do alone. The
/// session lends one to each call it runs ([`Tool::call_escorted`]); a tool
/// called without one ([`Tool::call`]) gets the defaults, which are the
/// careful answers.
pub trait Escort {
    /// Whether the user asked to stop the turn.
    fn stopped(&mut self) -> bool {
        false
    }
    /// What the permission rules keep out of this call, when it is a
    /// directory tool's and some rule names a path (see
    /// [`crate::permissions::screen`]).
    fn screen(&mut self) -> Option<Arc<Screen>> {
        None
    }
    /// Have a further step of the running call decided, which its approval
    /// did not cover: a call of `tool` with `arguments` that the step
    /// amounts to — a `web_fetch` of the address a redirect names (see
    /// [`crate::permissions::redirect`]). It is decided as a call of the
    /// model's would be, by whoever decides those: hooks, the permission
    /// rules and the mode, the approval reviewer, the user at the prompt,
    /// a subagent's parent.
    fn onward(&mut self, _tool: &str, _arguments: &str) -> Decided {
        None
    }
}

/// What came of putting a further step of a running call to whoever decides
/// ([`Escort::onward`]). `Some(Ok)` holds the arguments to go on with — the
/// ones given, or what a hook made of them; `Some(Err)` the refusal, worded
/// as the result of a refused call. `None` when there is nobody to put it
/// to: the tool then stops short of the step.
pub type Decided = Option<Result<String, String>>;

/// A `filter_entry` predicate for a directory tool's walk of the project:
/// what [`spill::keep_in_walk`] keeps, less what `screen` hides. The walk's
/// own starting point is never filtered: the rules decided the call on it.
pub(crate) fn walk_filter(
    project_root: &Path,
    screen: Option<Arc<Screen>>,
) -> impl Fn(&ignore::DirEntry) -> bool + Send + Sync + 'static {
    let keep = spill::keep_in_walk(project_root);
    move |entry| {
        keep(entry)
            && (entry.depth() == 0 || screen.as_ref().is_none_or(|s| !s.hides(entry.path())))
    }
}

thread_local! {
    /// What the permission rules keep from the call this thread is
    /// running ([`lend`]): `None` while nobody said, `Some(None)` for a
    /// call the rules keep nothing from.
    static LENT: std::cell::RefCell<Option<Option<Arc<Screen>>>> =
        const { std::cell::RefCell::new(None) };
}

/// A screen lent to this thread ([`lend`]), until it is dropped.
pub(crate) struct Lend {
    before: Option<Option<Arc<Screen>>>,
}

impl Drop for Lend {
    fn drop(&mut self) {
        LENT.with(|lent| *lent.borrow_mut() = self.before.take());
    }
}

/// Lend `screen` to whatever this thread runs until the guard is dropped:
/// what the permission rules keep from the call it is about to run. A tool
/// that picks the files it reads asks for it there ([`kept`]) — deep in
/// code that knows a path and nothing of the call, a script's `fs` for
/// one. A call inside the call (a script calling a tool) lends its own and
/// gives this one back.
pub(crate) fn lend(screen: Option<Arc<Screen>>) -> Lend {
    Lend {
        before: LENT.with(|lent| lent.replace(Some(screen))),
    }
}

/// What `read`'s rules keep from a tool that picks the files it reads in
/// the project at `root`: the screen of the call this thread is running
/// ([`lend`]), and for a tool run with no session to lend it one, the
/// rules as they are on disk
/// ([`ambient`](crate::permissions::screen::ambient)).
pub(crate) fn kept(root: &Path) -> Option<Arc<Screen>> {
    let lent = LENT.with(|lent| lent.borrow().clone());
    lent.unwrap_or_else(|| crate::permissions::screen::ambient(root).map(Arc::new))
}

/// The screen lent to this thread, when there is one.
pub(crate) fn lent() -> Option<Arc<Screen>> {
    LENT.with(|lent| lent.borrow().clone()).flatten()
}

/// `text` with what `screen` left out of the walk said after it.
pub(crate) fn with_left_out(mut text: String, screen: Option<&Screen>) -> String {
    if let Some(note) = screen.and_then(Screen::note) {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&note);
    }
    text
}

/// What a tool call produced: text for the model, plus any images it should
/// see (e.g. `read` on a picture).
#[derive(Debug, Default)]
pub struct ToolOutput {
    pub text: String,
    pub images: Vec<ToolImage>,
}

/// An image in a tool result.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolImage {
    /// e.g. `image/png`.
    pub mime: String,
    /// Base64 (standard alphabet, padded).
    pub data: String,
}

impl ToolOutput {
    pub fn text(text: String) -> Self {
        Self {
            text,
            images: Vec::new(),
        }
    }
}

/// Standard base64 (padded, no line breaks).
pub fn base64_encode(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            T[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// A callable tool.
pub trait Tool: Send + Sync {
    /// Unique tool name (what the model calls).
    fn name(&self) -> &str;
    /// The advertised schema (name, description, JSON-Schema parameters).
    fn spec(&self) -> ToolSpec;
    /// Whether this tool must be approved by the user before running.
    ///
    /// Defaults to `true` — the safe default, so unknown/MCP tools and anything
    /// that can run arbitrary code (`bash`) require confirmation. Tools that are
    /// *confined to the project directory* (all file tools, sandboxed via
    /// [`ToolCtx::resolve`]) override to `false`: operating inside the project
    /// is automatic and never prompts.
    fn requires_approval(&self, _args: &Value) -> bool {
        true
    }
    /// [`requires_approval`](Tool::requires_approval) with the project root
    /// known, for tools whose answer depends on where a path points. This is
    /// what the agent consults; the default defers to `requires_approval`.
    fn requires_approval_in(&self, args: &Value, _root: &Path) -> bool {
        self.requires_approval(args)
    }
    /// Whether this call can modify something — files, processes, anything
    /// beyond the conversation. Plan mode refuses the calls that can, and
    /// `ask-edits` asks before them (see [`crate::permissions`]).
    ///
    /// Defaults to `true` — the safe default for unknown and MCP tools; the
    /// tools that only read override it. This is a separate question from
    /// [`requires_approval`](Tool::requires_approval), which is about
    /// confinement: `write` is confined yet modifies, `web_fetch` leaves the
    /// machine yet modifies nothing.
    fn mutates(&self, _args: &Value) -> bool {
        true
    }
    /// Execute with parsed JSON `args`. The returned string is fed back to the
    /// model as the tool result; return `Err` for a failure the model should
    /// see (it is rendered as an error result, not a crash).
    fn call(&self, ctx: &mut ToolCtx, args: Value) -> Result<String>;
    /// Long-running tools may poll for cancellation on the UI thread.
    fn call_interruptible(
        &self,
        ctx: &mut ToolCtx,
        args: Value,
        _stop: &mut dyn FnMut() -> bool,
    ) -> Result<ToolOutput> {
        self.call_output(ctx, args)
    }
    /// [`call`](Tool::call), for tools that can also return images. The
    /// default wraps `call`'s text.
    fn call_output(&self, ctx: &mut ToolCtx, args: Value) -> Result<ToolOutput> {
        self.call(ctx, args).map(ToolOutput::text)
    }
    /// The call as a session runs it: with an [`Escort`] to turn to. The
    /// agent uses this; the default needs nothing of the escort but to know
    /// when to stop — and, for a tool the rules keep files from, what they
    /// keep, which it finds lent to its thread ([`kept`]).
    fn call_escorted(
        &self,
        ctx: &mut ToolCtx,
        args: Value,
        escort: &mut dyn Escort,
    ) -> Result<ToolOutput> {
        let _lent = crate::permissions::screen::applies(self.name()).then(|| lend(escort.screen()));
        self.call_interruptible(ctx, args, &mut || escort.stopped())
    }
}

/// The set of tools available to a session.
///
/// Tools are shared (`Arc`) rather than owned so a subagent's session can be
/// given a subset of its parent's ([`ToolRegistry::filtered`]) — the same
/// tool objects, so an MCP server's connection is used by both, not opened
/// twice.
#[derive(Default)]
pub struct ToolRegistry {
    tools: Vec<Arc<dyn Tool>>,
    /// Registered tools that are not advertised (see
    /// [`set_hidden`](Self::set_hidden)).
    hidden: HashSet<String>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn register(&mut self, tool: Box<dyn Tool>) {
        self.tools.push(Arc::from(tool));
    }
    /// A registry of the tools whose name `keep` accepts, sharing them with
    /// this one.
    pub fn filtered(&self, keep: impl Fn(&str) -> bool) -> Self {
        Self {
            tools: self
                .tools
                .iter()
                .filter(|t| keep(t.name()))
                .cloned()
                .collect(),
            // Deferred tools stay deferred in a subagent's view.
            hidden: self.hidden.clone(),
        }
    }
    /// Specs for every registered tool that isn't hidden, to advertise to
    /// the provider.
    ///
    /// In registration order, and the same from one call to the next: the
    /// tool list is part of every request, in front of the conversation on
    /// many servers, so a list that reordered itself would throw away the
    /// server's prompt cache (see `agent::prompt`). It changes only when a
    /// tool is registered or removed (an MCP server added mid-session).
    pub fn specs(&self) -> Vec<ToolSpec> {
        let advertised = self.tools.iter().filter(|t| !self.is_hidden(t.name()));
        advertised.map(|t| t.spec()).collect()
    }
    /// Every registered tool, hidden ones included, in registration order.
    pub fn all(&self) -> impl Iterator<Item = &dyn Tool> {
        self.tools.iter().map(|t| t.as_ref())
    }
    /// Make exactly the tools named in `names` *hidden*: still registered,
    /// so [`get`](Self::get) finds them and they can run, but left out of
    /// [`specs`](Self::specs). This is how deferred MCP tools are kept (see
    /// [`crate::mcp::deferred`]).
    pub fn set_hidden(&mut self, names: HashSet<String>) {
        self.hidden = names;
    }
    /// Whether `name` is a registered tool that is not advertised.
    pub fn is_hidden(&self, name: &str) -> bool {
        self.hidden.contains(name) && self.get(name).is_some()
    }
    /// The names of the hidden tools, in registration order.
    pub fn hidden_names(&self) -> Vec<String> {
        let hidden = self.tools.iter().filter(|t| self.hidden.contains(t.name()));
        hidden.map(|t| t.name().to_string()).collect()
    }
    /// Look up a tool by name.
    pub fn get(&self, name: &str) -> Option<&dyn Tool> {
        self.tools
            .iter()
            .find(|t| t.name() == name)
            .map(|t| t.as_ref())
    }
    /// Add those of `other`'s tools this registry has none of by that name,
    /// after its own: for a set that comes late (oxinfer's, once the local
    /// server is in use), which may be here already. Returns how many.
    pub fn absorb(&mut self, other: ToolRegistry) -> usize {
        let before = self.tools.len();
        for tool in other.tools {
            if self.get(tool.name()).is_none() {
                self.tools.push(tool);
            }
        }
        self.tools.len() - before
    }
    /// Drop every tool whose name starts with `prefix` (e.g. when an MCP
    /// server is removed, its `mcp__<server>__*` tools). Returns how many.
    pub fn remove_prefix(&mut self, prefix: &str) -> usize {
        let before = self.tools.len();
        self.tools.retain(|t| !t.name().starts_with(prefix));
        before - self.tools.len()
    }
    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }
    pub fn len(&self) -> usize {
        self.tools.len()
    }
}

/// Assemble the default built-in tools.
pub fn builtin_registry() -> ToolRegistry {
    let mut reg = ToolRegistry::new();
    reg.register(Box::new(read::ReadTool));
    reg.register(Box::new(write::WriteTool));
    reg.register(Box::new(edit::EditTool));
    reg.register(Box::new(multiedit::MultiEditTool));
    reg.register(Box::new(apply_patch::ApplyPatchTool));
    reg.register(Box::new(bash::BashTool));
    reg.register(Box::new(bash::BashOutputTool));
    reg.register(Box::new(bash::BashKillTool));
    reg.register(Box::new(notebook::NotebookEditTool));
    reg.register(Box::new(web_fetch::WebFetchTool));
    reg.register(Box::new(web_search::WebSearchTool));
    reg.register(Box::new(grep::GrepTool));
    reg.register(Box::new(glob::GlobTool));
    reg.register(Box::new(ls::LsTool));
    reg.register(Box::new(todo::TodoTool));
    reg.register(Box::new(memory::MemoryTool::new(
        crate::memory::global_dir(),
    )));
    reg.register(Box::new(
        skill::SkillTool::new(crate::skills::global_dirs()),
    ));
    reg.register(Box::new(tree::TreeTool));
    reg.register(Box::new(symbols::SymbolsTool::new()));
    reg.register(Box::new(ask::AskTool));
    reg.register(Box::new(crate::js::NodeTool));
    reg
}

/// Tracks the content the agent has read, so an [`Edit`] can detect that a file
/// changed underneath it since it was last read — and which directories it has
/// worked in, so the agent loop can hand over a directory's own instruction
/// file the first time the agent gets there.
#[derive(Default)]
pub struct FileState {
    /// path -> hash of the content last read/written by the agent.
    seen: HashMap<PathBuf, u64>,
    /// Every directory above a recorded path.
    dirs: HashSet<PathBuf>,
    /// Those of `dirs` not yet handed out by [`take_new_dirs`](Self::take_new_dirs).
    new_dirs: Vec<PathBuf>,
    /// The files written since the last [`take_changes`](Self::take_changes),
    /// in the order they were written (see [`change`]).
    changes: Vec<change::FileChange>,
    /// Only active during a saved top-level prompt.
    pub(crate) checkpoint: Option<crate::session::archive::worktree::Trace>,
}

impl FileState {
    pub fn new() -> Self {
        Self::default()
    }
    /// Record the content the agent has now observed for `path`.
    pub fn record(&mut self, path: &Path, content: &str) {
        self.seen.insert(path.to_path_buf(), hash(content));
        // All ancestors, not just the parent: the first file touched may sit
        // several levels below a directory that has instructions. Walking up
        // stops at the first known one — its own ancestors went in with it.
        for dir in path.ancestors().skip(1) {
            if !self.dirs.insert(dir.to_path_buf()) {
                break;
            }
            self.new_dirs.push(dir.to_path_buf());
        }
    }
    /// Note that a tool wrote, created or deleted the file at `path` — after
    /// the fact, so only what happened is noted — with what it held before
    /// and holds now. A write that left the text as it was is not a change.
    pub fn changed(&mut self, path: &Path, before: change::Side, after: change::Side) {
        let change = change::FileChange {
            path: path.to_path_buf(),
            before,
            after,
        };
        if !change.is_noop() {
            self.changes.push(change);
        }
    }
    /// The files written since the last call, for the interface to be told
    /// (see [`change`]).
    pub fn take_changes(&mut self) -> Vec<change::FileChange> {
        if let Some(trace) = &mut self.checkpoint {
            trace.changes.extend_from_slice(&self.changes);
        }
        std::mem::take(&mut self.changes)
    }
    /// The directories first read or written under since the last call. Each
    /// is reported once per session (or once more after
    /// [`forget_dirs`](Self::forget_dirs)).
    pub fn take_new_dirs(&mut self) -> Vec<PathBuf> {
        std::mem::take(&mut self.new_dirs)
    }
    /// Take in what `other` recorded, as if its reads had been recorded here
    /// one after the other: its content hashes replace this tracker's for
    /// the same paths, and the directories it entered that are new here are
    /// queued for [`take_new_dirs`](Self::take_new_dirs).
    ///
    /// This is how tool calls that ran at the same time (see `agent::batch`)
    /// share one tracker without a lock: each records into an empty one of
    /// its own, and the loop merges them in call order afterwards — so a
    /// directory two of them entered is new exactly once, for the first.
    pub fn merge(&mut self, other: FileState) {
        self.seen.extend(other.seen);
        self.changes.extend(other.changes);
        // `other` started empty, so `new_dirs` is every directory it knows,
        // in the order `record` met them.
        for dir in other.new_dirs {
            if self.dirs.insert(dir.clone()) {
                self.new_dirs.push(dir);
            }
        }
    }
    /// Report every directory afresh from here on — for when the conversation
    /// that was told about them is gone.
    pub fn forget_dirs(&mut self) {
        self.dirs.clear();
        self.new_dirs.clear();
    }
    /// Whether the agent has read `path` at all this session.
    pub fn was_read(&self, path: &Path) -> bool {
        self.seen.contains_key(path)
    }
    /// True if `current` differs from what the agent last observed — i.e. the
    /// file changed on disk since it was read (or was never read).
    pub fn is_stale(&self, path: &Path, current: &str) -> bool {
        match self.seen.get(path) {
            Some(h) => *h != hash(current),
            None => true,
        }
    }
}

fn hash(s: &str) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

/// Lexically normalize a path (resolve `.`/`..`) without touching the fs.
pub fn normalize(p: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A late set adds what is missing, after what is there, and nothing
    /// twice.
    #[test]
    fn absorb_adds_only_the_missing_tools() {
        let mut reg = ToolRegistry::new();
        reg.register(Box::new(read::ReadTool));
        let mut late = ToolRegistry::new();
        late.register(Box::new(read::ReadTool));
        late.register(Box::new(write::WriteTool));
        assert_eq!(reg.absorb(late), 1);
        let names: Vec<String> = reg.specs().into_iter().map(|s| s.name).collect();
        assert_eq!(names, ["read", "write"]);
    }

    /// The advertised tool list is byte-stable: same order, same schemas,
    /// whichever registry instance or call produced it.
    #[test]
    fn specs_are_identical_from_one_call_to_the_next() {
        let render = |registry: &ToolRegistry| -> Vec<String> {
            registry
                .specs()
                .iter()
                .map(|s| format!("{} | {} | {}", s.name, s.description, s.parameters))
                .collect()
        };
        let registry = builtin_registry();
        let first = render(&registry);
        assert!(!first.is_empty());
        assert_eq!(first, render(&registry));
        assert_eq!(first, render(&builtin_registry()));
    }

    #[test]
    fn each_directory_is_reported_once() {
        let mut fstate = FileState::new();
        fstate.record(Path::new("/p/web/ui/a.ts"), "a");
        let mut dirs = fstate.take_new_dirs();
        dirs.sort();
        let expected: Vec<PathBuf> = ["/", "/p", "/p/web", "/p/web/ui"]
            .iter()
            .map(PathBuf::from)
            .collect();
        assert_eq!(dirs, expected);

        // A sibling file, the same file again: nothing new. A new directory
        // under known ones: only that directory.
        fstate.record(Path::new("/p/web/ui/b.ts"), "b");
        fstate.record(Path::new("/p/web/ui/a.ts"), "a2");
        assert!(fstate.take_new_dirs().is_empty());
        fstate.record(Path::new("/p/web/api/c.ts"), "c");
        assert_eq!(fstate.take_new_dirs(), vec![PathBuf::from("/p/web/api")]);

        // Two trackers that each entered the same new directory: merged in
        // turn, it is new once, and both reads count.
        let (mut one, mut two) = (FileState::new(), FileState::new());
        one.record(Path::new("/p/web/db/d.ts"), "d");
        two.record(Path::new("/p/web/db/e.ts"), "e");
        two.record(Path::new("/p/web/ui/a.ts"), "a3");
        fstate.merge(one);
        assert_eq!(fstate.take_new_dirs(), vec![PathBuf::from("/p/web/db")]);
        fstate.merge(two);
        assert!(fstate.take_new_dirs().is_empty());
        assert!(fstate.was_read(Path::new("/p/web/db/e.ts")));
        assert!(!fstate.is_stale(Path::new("/p/web/ui/a.ts"), "a3"));

        // Forgetting directories reports them again, and leaves reads alone.
        fstate.forget_dirs();
        assert!(fstate.was_read(Path::new("/p/web/ui/a.ts")));
        fstate.record(Path::new("/p/web/api/c.ts"), "c");
        assert_eq!(fstate.take_new_dirs().len(), 4);
    }
}
