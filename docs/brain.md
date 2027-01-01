# Brainmaxxing

Atelier can share a personal Markdown vault across projects and machines
using Git. It follows [poteto/brainmaxxing](https://github.com/poteto/brainmaxxing)'s
`brain/` layout, Obsidian wikilinks and learning workflows. Atelier supplies
the tool, index and workflow prompts itself. No project files, Claude Code
hooks or extra software beyond Git are required.

## Connect a vault

1. Create a **private** Git repository that you can push to. An empty repo
   works. To start with the 16 upstream engineering principles, copy
   [the starter vault](https://github.com/poteto/brainmaxxing/tree/main/brain)
   into `brain/` in your private repo and include the upstream MIT license.
2. Configure Git for non-interactive access, for example with an SSH agent
   or a credential helper. Keep credentials out of the URL.
3. Add this table to **your** `~/.config/atelier/atelier.toml` (or
   `$XDG_CONFIG_HOME/atelier/atelier.toml`), substituting your repository.

```toml
[brain]
repo = "git@github.com:you/private-brain.git"
```

HTTPS, SSH URLs and absolute paths to local bare repositories work too.
A project's configuration cannot set or redirect this repository, even
after `/trust`. Restart the session and run `/brain sync` to check access.
After a useful correction, try `/brain reflect`. Run `/brain` to see the
vault directory and current index.

**What you share.** The agent can read the vault and automatically publish
notes to it from any coding project. Use a repository you control and
only store information suitable for every model and project you use.
The agent sees a bounded index of note paths before acting and reads
relevant notes on demand. The [memory secret check](memory.md#limits-and-guard-rails)
screens note content, but can miss credentials. Git history retains
deleted notes. Existing `memory` notes and session archives stay local.
Remove the setting and restart to turn the integration off. This leaves
your local copy and the remote intact.

## Commands

| Command | Effect |
|---|---|
| `/brain` | Show the managed vault path and its wikilinks |
| `/brain sync` | Pull now and retry any pending push outside plan mode |
| `/brain reflect` | Review this conversation and save durable lessons |
| `/brain meditate` | Audit notes, links and principles and propose cleanup |
| `/brain ruminate` | Look for patterns in recent prompts and propose updates |
| `/brain plan` | Plan a change in phases under `plans/` and stop before implementation |
| `/brain review` | Review a change or plan against the vault's principles |

Each workflow expands into a prompt under the current session permissions.
Append a focus, for example `/brain review the new retry logic`. The
`meditate` and `ruminate` prompts ask the model to wait for approval before
applying changes. The existing `/review` setting is independent.

Only `/brain ruminate` adds past prompt excerpts to the workflow request.
It sends the active model up to eight recent checkpoint previews per
conversation from the ten most recently updated Atelier sessions for this
project. Previews are at most 100 characters each. It skips previews
flagged by the secret check. It does not read vendor transcript stores.

## Files and synchronization

Atelier clones the default branch on first use under
`$XDG_DATA_HOME/atelier/brains/<id>/checkout/` (by default
`~/.local/share/atelier/brains/<id>/checkout/`). The repo contains
`brain/index.md`, `brain/principles.md`, `brain/principles/*.md`,
`brain/plans/index.md` and any other topics you add under `brain/`.
Empty repositories get their first files on the first save.
Use short lowercase hyphenated names for each path component.
Atelier generates the root index from tracked Markdown paths when it
saves or deletes a note. Reserve `brain/index.md` for that purpose.

The first prompt pulls. Later prompts refresh after five minutes.
A [`brain` tool](tools.md#brain) save or delete commits the note and
index together and syncs immediately. Local sessions share a lock.
Atelier creates unsigned commits as `Atelier <atelier@localhost>`, uses
non-interactive Git, disables Git hooks for these operations and never
force-pushes. In plan mode it can pull and read, and leaves
pending pushes for a writable session. Use `ask-edits` to review each
proposed save or deletion.

- **Offline** — After the initial clone, cached notes remain available.
  New commits wait for the next successful sync. Run `/brain sync` to retry.
- **Concurrent edits** — Independent changes merge automatically. Atelier
  regenerates the index and stops if notes conflict. It aborts the merge,
  preserving both histories. In the checkout shown by `/brain`, inspect
  `git status`, merge the indicated remote branch, resolve the notes and
  index, then commit and push the resolution. Run `/brain sync` again.
- **Editing by hand** — Use a separate clone for Obsidian or other editors.
  Commit and push there, then run `/brain sync`. Uncommitted changes or
  unfamiliar local commits in Atelier's checkout stop automatic sync.
