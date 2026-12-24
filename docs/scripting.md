# Scripting: the `node` tool

`node` runs a JavaScript snippet on an embedded, pure-Rust interpreter
([kataan](https://github.com/KarpelesLab/kataan)) with host APIs atelier
implements and mediates itself — a safer alternative to `bash` for logic
that's awkward as a shell one-liner (loops, parsing, small transforms).
Because the engine core is sans-I/O, every effect (`fs`, network) is a
Rust-implemented global that checks the project boundary on every call —
and the call says up front, in its arguments, anything it needs beyond it.

## Parameters

| Param        | Type    | Required | Meaning |
|--------------|---------|----------|---------|
| `code`       | string  | yes      | JavaScript source to run |
| `network`    | boolean | no       | Install `fetch`/`httpGet`/`httpRequest` (default false). Setting this `true` makes the call require approval |
| `tools`      | boolean | no       | Install the [`tools`](#tools--calling-other-tools-code-mode) object, to call other tools from the script (default false) |
| `allow_read` | string[] | no      | Paths [outside the project](#outside-the-project-allow_read-and-allow_write) `fs` may read. Naming one makes the call require approval |
| `allow_write` | string[] | no     | Paths outside the project `fs` may read and write. Same approval |
| `timeout_ms` | integer | no       | Wall-clock budget in ms (default **5000**, clamped to at most 600000) |

The tool result is the script's captured `console` output; if nothing was
logged, it falls back to the display form of the script's final expression
value (or is empty for `undefined`). Output past 10KB comes back as its start and its end, with all of it
saved to a file ([spilled output](tools.md#long-output-goes-to-a-file)). A thrown
error is appended as `Uncaught <message>` (a syntax error is reported the
same way, without running anything). A thrown error reads
`Uncaught TypeError: <message>`.

## No modules, but `require` for the built-ins

There is no module loading: `import` is unavailable and nothing is read
from `node_modules`. `fs`, `path`, `os` and `console` are plain globals
already in scope. For scripts written the Node way, `require` returns the
built-ins — `require("fs")`, `require("fs/promises")` (that is
`fs.promises`), `require("path")`, `require("os")`, each also with the
`node:` prefix — and throws `Cannot find module` for any other name.

```js
const fsp = require("node:fs/promises");
const path = require("path");
```

## Top-level `await`

A script may `await` at the top level. kataan's scripts don't allow that
themselves, so a program that doesn't parse as a script but does as the
body of an async function is run as one. Everything else is the same, but
for two things: there is no final-expression fallback for the result (use
`console.log`), and top-level declarations are the function's locals. An
awaited rejection that nothing catches ends the script as a throw would:
`Uncaught Error: <message>` after the output so far.

Promise reactions run before the script's result is read, `await`ed or not.
A rejection that is never awaited or caught is dropped silently, though —
there is no unhandled-rejection report — so `await` or `.catch` what can
fail.

## `fs` — project-confined

The methods are synchronous and return their result directly;
[`fs.promises`](#fspromises) has the same ones returning promises. For
scripts written the Node way, each is also there as `<name>Sync`
(`fs.readFileSync`, `fs.existsSync`, …), and a call whose last argument is a
function is Node's callback form: it calls back with `(err, result)` —
`exists` with just the boolean — once the script's synchronous code has run.
A callback that throws prints `Uncaught …` on stderr rather than vanishing. Every path argument is resolved against the project root the same
way built-in file tools are (`tools::confine`): relative paths are joined to
the root, `.`/`..` are normalized, and anything that still doesn't stay
under the root throws a catchable JS error instead of touching the
filesystem — unless the call [granted](#outside-the-project-allow_read-and-allow_write)
that path.

With the [sandbox](sandbox.md#what-the-guest-sees) enabled, `fs` keeps the
same project paths read-only as a guest command, including `atelier.toml`,
Git hooks and Git configuration. A script can still read those files. It
cannot create, overwrite, remove or rename them, or rename an enclosing
directory. This applies in both script modes, even with `allow_write` or
when the requested sandbox is unavailable. The checks run on the host.

| Method | Signature | Behavior |
|--------|-----------|----------|
| `fs.readFile` | `(path) -> string` | Reads a UTF-8 text file |
| `fs.writeFile` | `(path, content)` | Writes (creating parent directories as needed); no return value |
| `fs.readdir` | `(path) -> string[]` | Directory entry names |
| `fs.exists` | `(path) -> boolean` | Whether the path exists |
| `fs.mkdir` | `(path)` | Creates the directory (and parents); no return value |
| `fs.stat` | `(path) -> {isFile, isDirectory, size, mtimeMs}` | File metadata (follows symlinks) |
| `fs.appendFile` | `(path, content)` | Appends text, creating the file/parents if needed |
| `fs.rm` | `(path)` | Removes a file (throws on a directory) |
| `fs.rmdir` | `(path)` | Removes an empty directory (non-recursive) |
| `fs.rename` | `(from, to)` | Renames/moves within the project root |
| `fs.readFileBytes` | `(path) -> Uint8Array` | Reads a file as raw bytes |
| `fs.writeFileBytes` | `(path, data)` | Writes a `Uint8Array` or plain byte array |
| `fs.glob` | `(pattern) -> string[]` | Project files matching a glob (respects .gitignore; the project only, whatever is granted) |
| `fs.copyFile` | `(src, dst)` | Copy a file (src read, dst written; creates dst dirs) |

```js
fs.writeFile("notes/todo.txt", "buy milk\n");
var text = fs.readFile("notes/todo.txt");
console.log("wrote and read back:", text);
```

```js
try {
  fs.readFile("../../etc/passwd");
} catch (e) {
  console.log("blocked:", e.message);
}
```

### Files the permission rules keep back

A script reads whatever path it works out, so its `fs` is held to the
[rules of `read`](permissions.md#what-a-read-rule-covers): a file a `deny`
rule of `read` names is not opened for the script, by any path to it.

| Method | For a file such a rule names |
|--------|------------------------------|
| `fs.readFile`, `fs.readFileBytes` | throws |
| `fs.copyFile` | throws when the file is the source |
| `fs.rename` | throws when it moves the file, or a directory that holds one (the error names the first such file) — under another name it would be nobody's rule's |
| `fs.readdir`, `fs.glob`, `fs.exists`, `fs.stat` | as ever: they show a name, a size and a time, not what the file holds |
| `fs.writeFile`, `fs.appendFile`, `fs.rm`, and the rest | as ever: they do not show the file. Rules of `write` are for these |

```js
try {
  fs.readFile(".env");
} catch (e) {
  console.log(e.message);
  // path ".env" is left out by the permission rule `read(.env*)` (project,
  // /work/proj/atelier.toml). The user has ruled it out: do not go after it
  // another way.
}
```

The same holds for `fs.promises`, the `…Sync` names and the callback form,
for a script in either mode (`tools: true` or not), and for a script a
[subagent](agents.md) runs. The check follows symlinks, so a link to the
file, or a path through a linked directory, is refused like the file.

An `ask` rule of `read` keeps its files from a script the same way, with an
error that says so: a script asks nobody as it runs. Name the file in
`allow_read` and the call asks first; your yes opens that path for that
call. In `yolo` mode, where an ask rule is a yes, the script reads it.

A call that names in `allow_read` or `allow_write` a path a `deny` rule of
`read` names is refused before the script runs.

What a script can do besides `fs` is judged where it is done:
`tools.call("read", …)` and every other tool call go through the rules of
the tool called, an MCP tool's included.

### `fs.promises`

The same methods, each returning a promise of what the synchronous one
returns — so `fs.promises.readFile(path)` is a promise of a string, and a
refused path or a failed operation is a rejection instead of a throw. The
names are Node's; the signatures and results are this `fs`'s (`stat` gives
`{isFile, isDirectory, …}` booleans, `exists` is there, there are no options
objects).

```js
const fsp = require("fs/promises");
const names = await fsp.readdir("src");
const sizes = await Promise.all(names.map(async (n) => (await fsp.stat("src/" + n)).size));
console.log(sizes.reduce((a, b) => a + b, 0));
```

Each operation runs when it is called (the interpreter is single-threaded),
so `Promise.all` orders them but doesn't overlap them; the promise settles
with the result on the next turn of the job queue. They are checked exactly
as the synchronous methods are.

### Outside the project: `allow_read` and `allow_write`

A path outside the project throws — unless the call names it. `allow_read`
lists paths the script may read, `allow_write` paths it may read and write
(write, append, mkdir, rm, rmdir, rename, the destination of copyFile).
Each entry is absolute, `~/…` (the home directory), or relative to the
project root, and covers itself and everything under it.

```json
{ "code": "console.log(fs.readFile('/etc/hosts'))", "allow_read": ["/etc/hosts"] }
```

- **Naming an outside path makes the call require approval**, like
  `network: true`. The prompt says what the script asks for, one line per
  kind: `⚠ reads outside the project: /etc/hosts`,
  `⚠ writes outside the project: ~/notes`. Entries inside the project ask
  for nothing (the script has those already) and need no approval.
- **The grant is exactly what was declared.** The mediated `fs` allows those
  prefixes, by whole path components (`/data/ref` covers `/data/ref/x`, not
  `/data/reference`), after `.`/`..` are folded; a write under a read-only
  entry, and every other outside path, still throws.
- **It lasts one call.** Answering "always" runs the call but saves no rule:
  a rule for `node` would let every later script reach whatever it names.
  An `allow` rule written by hand for `node` covers these calls like any
  other.
- A call that was not approved — the tool called directly, without the
  session's approval — is refused outright rather than run with the paths.
- Project and grant checks are lexical, so a link inside a granted directory
  reaches where it points. The sandbox's additional read-only check resolves
  symlinks before writing, and refuses a write through a dangling link.
  [What `read`'s rules keep back](#files-the-permission-rules-keep-back) is
  checked with symlinks resolved, whatever was granted.

## `console`

`console.log(...)` and `console.error(...)` stringify and space-join their
arguments and append a line to the captured output buffer (`console.error`
lines are prefixed `error: `). That's the entire API — no `console.warn`,
`console.table`, etc.

```js
console.log("sum:", 2 + 3);
```

## `path` and `os`

Two more always-available globals (pure, no I/O — not gated by `network`):

- **`path`** — POSIX path helpers: `path.join(...parts)`, `path.dirname(p)`,
  `path.basename(p[, ext])`, `path.extname(p)`, `path.normalize(p)`,
  `path.isAbsolute(p)`, and `path.sep` (`"/"`).
- **`os`** — host facts (Node naming): `os.platform()` (e.g. `"darwin"`,
  `"linux"`, `"win32"`), `os.arch()`, `os.type()` (e.g. `"Darwin"`), and
  `os.EOL` (`"\n"`).

```js
console.log(path.join("a", "b", "..", "c.txt")); // a/c.txt
console.log(os.platform(), os.arch());
```

## `encoding` and `hash`

Pure, always-available (not gated by `network`):

- **`encoding`** — `base64Encode(str)`, `base64Decode(b64)`, `hexEncode(str)`,
  `hexDecode(hex)` (operate on the string's UTF-8 bytes; decode throws on
  invalid input).
- **`hash`** — `hash.sha256(str)` → lowercase hex digest.

```js
console.log(encoding.base64Encode("hi"), hash.sha256("abc"));
```

## `tools` — calling other tools (code mode)

With `tools: true` a script can call the session's other tools and work on
what they return. Only what the script prints goes back to the model, so the
intermediate results never enter the conversation:

```js
const issues = tools.call("mcp__tracker__search", { query: "label:bug" });
const files = issues.json.items.map(i => tools.call("read", { path: i.file }).text);
console.log(files.filter(f => f.includes("TODO")).length);
```

That is one tool result of one line, where the same work done call by call
would have put the search result and every file into the context. It is the
thing to reach for when a task takes many calls whose results only feed the
next step, or when a large result is to be filtered, joined or counted.

| Function | Signature | Behavior |
|----------|-----------|----------|
| `tools.call` | `(name[, args]) -> {ok, text, json?}` | Runs the tool and returns its result. `text` is the result the model would have been given. `json` is present when that text is a JSON object or array (what MCP tools commonly return), parsed. `args` defaults to `{}` |
| `tools.list` | `() -> [{name, description}]` | The tools a script can call |
| `tools.schema` | `(name) -> object` | A tool's input schema (JSON Schema); throws for a name `tools.list()` does not have |

All three are synchronous, like `fs`.

### Every call is checked as if the model had made it

`tools.call` does not run anything itself. The script's thread sends the
name and the arguments to the session, which treats them as a call of that
tool by the model and takes it through the same steps, in the same order:
`pre_tool` [hooks](hooks.md) (matched on and told the real tool name),
the [permission rules](permissions.md) and the mode, the approval prompt
when one is due, the tool, `post_tool` hooks. So:

- a `deny` rule on a tool refuses it from a script too, and an `allow` rule
  lets it run unasked;
- a tool that asks (`bash`, `web_fetch`, an MCP tool) asks — the prompt names
  the real tool and its arguments, after a line saying a script is asking,
  and "always" saves the usual rule for that tool;
- plan mode refuses the calls that change something, `ask-edits` asks
  before a `write`; (`node` itself is not available in plan mode, as its own
  `fs` can write);
- with the [sandbox](sandbox.md#what-runs-where) on, a script's `bash` call
  runs in the guest, unasked, like the model's; `sandbox: false` asks. A
  script starts no process any other way;
- the tool's own limits apply: `read` pages a long file, `bash` output past
  its cap is [spilled](tools.md#long-output-goes-to-a-file), and files a
  script reads are tracked for `edit` like any other read.

`node` with `tools: true` is approved exactly as `node` without it — it
gives a script nothing a call would not have had.

A call that is refused — by a rule, a hook, the mode or the user — or that
fails **does not throw**: it returns `{ok: false, text: "<why>"}`, and the
script goes on. Check `ok` where it matters.

```js
var r = tools.call("bash", { command: "cargo metadata --format-version 1" });
if (!r.ok) { console.log("could not run cargo:", r.text); }
else { console.log(r.json.packages.map(function (p) { return p.name; }).join("\n")); }
```

### What can be called

Every tool the session has, by its real name — MCP tools as
`mcp__<server>__<tool>`, including [deferred](mcp.md#deferred-tools) ones,
which need no `mcp_search`/`mcp_call` from a script. Not callable: `node`
(no scripts starting scripts), `ask` and `task` (they need the interface and
the agent loop), and `mcp_search`/`mcp_call`. In a subagent, a script can
call the tools that agent was given.

### Limits

- **50 tool calls per script.** The calls past that are not run and return
  `{ok: false}` with a message saying so.
- **Results are text.** An image a tool returns (`read` on a picture) is
  left out, with a note in `text`.
- **The timeout covers the script, not the tools** — see below.
- Each inner call is shown as a dim line under the `node` call
  (`⤷ read src/x.rs`); its result is not.

With the [Claude backend](claude.md), `tools: true` works the same way for
the tools atelier offers `claude` (the MCP servers there are connected by
`claude` itself, so their tools are not among them).

## Timeouts and interruption

A script gets `timeout_ms` (default 5000ms, hard ceiling 600000ms) of
wall-clock time on a dedicated worker thread. On timeout, atelier trips a
cooperative interrupt flag the interpreter checks on every loop back-edge, so
a runaway `while (true) {}` is actually halted (not just abandoned) and the
worker thread is reaped. A pathological script with no loop back-edge to
observe the flag is abandoned after a short grace period rather than
blocking the harness. The tool result for a timeout is a plain notice:
`node: script exceeded the <N>ms time limit and was aborted`.

With `tools: true` the budget is the script's own running time: the clock
runs while atelier waits for the script — to make its next tool call or to
finish — and is stopped while a call is being served, which is when the
user may be reading an approval prompt and the tool runs (under its own
timeout, if it has one). A script that makes one slow `bash` call is not
timed out by it; a script that spins between calls still is. Stopping the
turn (Ctrl-C) also stops such a script: no further call is run and the
result is `node: the script was stopped by the user`.

## Network (opt-in, requires approval)

By default there is no network access at all (`typeof fetch ===
"undefined"`). Passing `network: true` installs three synchronous globals
backed by the same HTTP client (`rsurl`) the provider uses, and **flips the
call to require user approval** — network is the one thing `node` can do
that isn't confined to the project.

| Function | Signature | Behavior |
|----------|-----------|----------|
| `fetch` | `(url[, {method, headers, body}]) -> {status, ok, body, headers}` | `options.method` defaults to `GET` |
| `httpRequest` | `({method, url, headers, body}) -> {status, ok, body, headers}` (also accepts a bare URL string) | Lower-level form `fetch` is built on |
| `httpGet` | `(url) -> string` | Shorthand for `httpRequest({url}).body` |

All three are synchronous — no promises, no `await`. `ok` is `true` for
2xx status codes.

```js
var res = fetch("https://api.example.com/data", {
  method: "POST",
  headers: { "content-type": "application/json" },
  body: JSON.stringify({ q: 1 }),
});
console.log(res.status, res.body);
```

```js
console.log(httpGet("https://example.com/robots.txt"));
```

## Regular expressions

Regular expressions are the engine's own: literals (`/…/flags`), `RegExp`,
and the string methods that take one — `match`, `matchAll`, `replace`,
`replaceAll`, `search`, `split`.

```js
const m = "2026-12-24".match(/(?<y>\d+)-(?<m>\d+)-(?<d>\d+)/);
console.log(m.groups.y, "a1b22".match(/\d+/g), "a, b;c".split(/[,;]\s*/));
console.log("John Smith".replace(/(\w+)\s(\w+)/, "$2, $1"));
```

Every flag is there (`d` `g` `i` `m` `s` `u` `v` `y`), with capturing and
named groups, backreferences (`\1`, `\k<name>`), lookahead and lookbehind,
lazy quantifiers, `lastIndex`, `RegExp.escape`, the `v` flag's set
operations, and the replacement patterns (`$1`, `$<name>`, `$&`, a
function). A pattern that is not one is a `SyntaxError` the script can
catch. Patterns that make a backtracking engine run for minutes
(`/^(a+)+$/` on a long run of `a` that does not match) answer at once here.

What is missing is part of **`\p{…}`** (Unicode property escapes, under `u`
or `v`). The engine is built without its Unicode tables, so a property
that needs them is accepted and matches nothing:

| | |
|---|---|
| Work | `\p{L}` `\p{Lu}` `\p{Ll}` `\p{Lo}` `\p{N}` `\p{Z}` `\p{Zs}` `\p{Cc}`; `Alphabetic`, `Uppercase`, `Lowercase`, `White_Space`, `ASCII`, `Any`, `ID_Start`, `ID_Continue`; the emoji properties (`Emoji`, `Emoji_Presentation`, `Extended_Pictographic`, `RGI_Emoji` under `v`, …) |
| ASCII only | `\p{P}` (punctuation), `\p{Nd}` (digits), `\p{Hex_Digit}`; `\p{C}` is the control characters only |
| Match nothing | Scripts: `\p{Script=Greek}`, `\p{sc=…}`, `\p{Script_Extensions=…}`, `\p{scx=…}`. `\p{M}`, `\p{S}`, and every two-letter category not in the first row (`\p{Sc}`, `\p{Sm}`, `\p{Pd}`, `\p{Mn}`, `\p{Lt}`, `\p{Lm}`, `\p{Nl}`, …). `Assigned`, `Cased`, `Dash`, `Math`, `Diacritic`, `Quotation_Mark`, `Bidi_Mirrored`, `Default_Ignorable_Code_Point`, `XID_Start`, `XID_Continue`, the `Changes_When_…` family |

Where one of those is needed, write the range: `/[\u0370-\u03FF]/` for
Greek, `/[$€£¥]/` for the currency signs a file can hold. A name that is no
property at all (`\p{Nope}`) is a `SyntaxError`, as everywhere.

## What's not there yet

Request and response bodies are strings. The runtime does not support
binary bodies or report unhandled promise rejections. In a regular
expression, [part of `\p{…}`](#regular-expressions) matches nothing.
