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

## Native skill bundles

For OpenAI-compatible endpoints and local models, Atelier manages its own
user-level registry. Select it explicitly with `--backend atelier`. A
native plugin adds [skills](skills.md) to Atelier, including its tool
relay. Directly installed and project skills take precedence on a name
collision. Other plugin components such as hooks, MCP servers, commands
and agents stay inactive. Installation runs no plugin code.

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
```

The registry and installed copies live under
`$XDG_CONFIG_HOME/atelier/plugins/` or `~/.config/atelier/plugins/`.
`marketplace update` rereads the index from disk. Update the checkout
yourself first. `update formatter@team` copies the current skills and
validates them before replacing the installed version. A failed update
keeps the last working copy. Removing a marketplace leaves installed
plugins available until you remove them individually.

Atelier accepts regular files and directories inside a local source.
It rejects symlinks, paths escaping the marketplace, indexes over 4 MiB
and skill bundles over 16 MiB, 2,048 entries or 12 directory levels.
