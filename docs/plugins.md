# Plugins

Run `atelier plugin` in a terminal to manage plugins for the selected
[main AI](configuration.md#main-ai). To manage the other CLI, specify
`--backend codex` or `--backend claude`. The choice applies to this command
only. No model session starts and Atelier runs no project hooks.

```sh
atelier plugin list
atelier plugin marketplace list
atelier plugin marketplace add ./team-tools
atelier plugin list --available
atelier plugin install formatter@team
atelier plugin marketplace update team
atelier plugin update formatter@team
atelier plugin remove formatter@team
atelier plugin marketplace remove team
```

Replace `formatter@team` with the plugin and marketplace from the listing.
Use a source the selected CLI understands, such as a local marketplace
directory or a GitHub repository. Install only plugins you trust. Plugins
can include hooks, executable code or servers. Restart the session to pick
up changes. Installing a host plugin does not provision it in an Azusa
[worker](workers.md).

## Codex and Claude Code

Atelier uses the installed CLI, including the usual `ATELIER_CODEX_BIN`
and `ATELIER_CLAUDE_BIN` overrides. Each CLI owns its plugin configuration
and cache. Its prompts, output and process exit code pass through. Atelier
never passes a flag to accept installation prompts automatically.

```sh
atelier plugin --backend codex list --available
atelier plugin --backend claude marketplace list --json
```

- `--available` requests a JSON listing including available plugins. Add
  `--json` to other commands for the selected CLI's own JSON format.
- Codex's `marketplace update` refreshes Git sources. Local directories
  are read directly. Both `install` and `update` use `codex plugin add` to
  install the version in the current catalog, even if the plugin is new.
- Claude operations use user scope. Removal preserves the plugin's data
  directory. Name a marketplace when using `marketplace update --json`.
- For CLI-specific options such as a different install scope or pinned Git
  ref, use `claude plugin --help` or `codex plugin --help` directly.

## Native plugins

Atelier manages its own user-level registry. Use `--backend atelier` to
select it independently of the main AI. Installation copies the selected
components into your configuration directory and runs no plugin code.

| Component in the plugin directory | Available |
|---|---|
| [Skills](skills.md) under `skills/<name>/SKILL.md` | On installation, including through Atelier's tool relay |
| [Prompt templates](commands.md) under `commands/` | On installation, except templates with shell substitutions |
| [Agent definitions](agents.md) under `agents/*.md` | On installation, where the native `task` tool is available |
| Commands with shell substitutions | After you enable code, subject to normal shell approvals |
| [Hooks](hooks.md) and [MCP servers](mcp.md) in `atelier.toml` | After you enable code and start a new session |
| Files in `scripts/` | Copied for use by installed components |

One supported component is enough. Project files, direct user
installations and built-ins win name collisions with plugin definitions.
Among plugins the first in plugin ID order wins. An agent's tool list
can restrict the tools available to it. The session's permissions still
apply and subagents cannot run `task` themselves.

### Installing a local bundle

A local marketplace can be an existing checkout. The index is the first
of `marketplace.json`, `.agents/plugins/marketplace.json` and
`.claude-plugin/marketplace.json` in the selected directory. A minimal
`team-tools/marketplace.json` looks like this.

```json
{
  "name": "team",
  "plugins": [
    {"name": "formatter", "source": "./plugins/formatter"}
  ]
}
```

Put each skill in a directory of its own under
`team-tools/plugins/formatter/skills/`, such as `format/SKILL.md`.
The local source form `{"source":"local","path":"./plugins/formatter"}`
also works. Remote and command sources are skipped. Names are up to 80
ASCII letters, digits, dots, dashes and underscores, with no initial dot.

```sh
atelier plugin --backend atelier marketplace add ./team-tools
atelier plugin --backend atelier list --available
atelier plugin --backend atelier install formatter@team
atelier plugin --backend atelier list --json
```

The JSON listing includes `details` keyed by plugin ID. Check the
installed `path`, the `components` and whether `code_enabled` is true.

### Enabling code

**Review the installed copy first.** Enabling hooks and servers lets them
run with your account's permissions across projects, including untrusted
checkouts. Hooks can read prompt and tool data and answer permission
requests. Stdio servers run on the host. Avoid commands that run code
from the current project.

```sh
atelier plugin --backend atelier enable formatter@team
atelier plugin --backend atelier disable formatter@team
```

These commands control executable components. Skills, plain templates and
agents remain available until removal. Restart active sessions after a
change. A successful update always disables code for the new copy.

For example, put this in `team-tools/plugins/formatter/atelier.toml`
with executable files `scripts/start` and `scripts/serve` beside it.

```toml
[[hooks]]
event = "session_start"
command = '"$ATELIER_PLUGIN_ROOT/scripts/start"'

[[mcp]]
name = "formatter"
command = "${ATELIER_PLUGIN_ROOT}/scripts/serve"
args = ["--stdio"]
```

The plugin settings file accepts only `[[hooks]]`, `[[mcp]]` and
`[[mcp_http]]`. Use Atelier's normal table formats. Plugin hooks run
after your own hooks and before project hooks. They receive the installed
directory as `ATELIER_PLUGIN_ROOT` in their environment. In MCP stdio
`command` and `args` Atelier replaces the literal `${ATELIER_PLUGIN_ROOT}`
in each argument before launching the program. A server entry in your
own settings takes precedence even when disabled. The plugin's settings
stay in its own copy.

### Updates and storage

The registry and installed copies live under
`$XDG_CONFIG_HOME/atelier/plugins/` or `~/.config/atelier/plugins/`.
`marketplace update` rereads the index from disk. Update the checkout
yourself first. `update formatter@team` copies the current components and
validates them before replacing the installed version. A failed update
keeps the last working copy and its code setting. Removing a marketplace
leaves installed plugins available until you remove them individually.

Atelier accepts regular files and directories inside a local source.
It rejects symlinks, paths escaping the marketplace, indexes over 4 MiB
and bundles over 16 MiB, 2,048 entries or 12 directory levels.
