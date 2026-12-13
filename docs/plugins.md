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
