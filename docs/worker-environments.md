# Azusa worker environments

[Azusa workers](workers.md) always start from a fresh Git checkout. Atelier
looks for tracked manifests throughout that checkout, including in nested
packages. It uses the revision selected by `from` when you continue a worker
or test its result. Nothing in your uncommitted changes affects tool selection.

| Tracked files | Tools selected from Azusa | Persistent data |
| --- | --- | --- |
| `Cargo.toml` | Rust and Cargo | Cargo registry and `CARGO_TARGET_DIR` |
| `go.mod`, `go.work` | Go from `dev-lang.go.dev` | Go modules and build cache |
| `package.json` | Node.js and npm | npm cache |
| `pyproject.toml`, `requirements*.txt`, `setup.py` | Python | pip and bytecode caches |
| `CMakeLists.txt`, `Makefile` | CMake, Ninja, Make and ccache | ccache when used by the build |

The guest adds the matching package directories to `PATH`. Multiple toolchains
can be active together. nixvm can fetch signed Azusa packages on the host on
first access. Package versions depend on Azusa. For example, the tested Rust
package was 1.89, below Atelier's own minimum Rust version of 1.95. Check
versions with `vm_test` before relying on a particular toolchain.

Atelier does not run install scripts or copy host package caches. Cargo and
npm start in offline mode, Go has its module proxy disabled and pip skips
indexes. Dependencies must be available offline, for example through vendored
sources in Git. The coding guest can still reach its model service. Tests and
rebases run with `--no-network`.

## What persists

Atelier mounts one sparse ext4 disk at `/atelier-cache` per job. The file
lives under `<project state>/azusa/<path hash>/`, outside the host checkout
and the guest's shared directory. Its virtual size grows on demand up to 8 GiB.
Keep the disk and its adjacent journal together after an interrupted run.

- Each checkout path gets independent storage. Codex, Claude and offline
  tests have separate disks. A rebase uses none.
- A job uses the first free disk for its role. Up to four parallel jobs of
  that role have their own persistent disks. Further jobs use temporary
  storage. A job can reuse a disk after its previous owner exits. Simultaneous
  changes to caches and memories are never synchronized between disks.
- Codex's `memories` directory and Claude's per-project `memory` directory
  point into the coding guest's disk. Your host profile is never mounted.
  Credentials and session state are copied or created in the disposable guest.
  The CLI decides whether to write memories in its headless mode.

**Treat the disk as private project data.** Guest commands can write anything
they can read into it, including copied credentials. Future jobs using that
disk can read its files and use its build outputs. For a clean run, start
Atelier with `ATELIER_WORKER_CACHE=0`. This keeps the same tooling but uses
only temporary storage for caches and memory. To clear existing disks,
stop workers for the project before removing its `azusa` state directory.
