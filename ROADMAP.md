# Atelier roadmap

Open work only. See the [guides](README.md) for current behavior and
[release notes](CHANGELOG.md) for shipped changes.

## Sandbox and workers

- Preserve guest user and group ownership in [persistent package layers](docs/sandbox.md#project-packages). Verify that a package installed by an ordinary host user can run under its guest service account after a restart.
- Adopt a nixvm builder that accepts a custom root filesystem when the library exposes one. Remove the dependency on a second mount at `/` winning over the first. Exercise read-only paths and both package layers with the new builder.
- Improve [ARM64 guest performance](docs/sandbox.md#speed) when nixvm offers Linux hardware acceleration. Measure a clean build and a test run on native hardware.
- Verify that the signed [Azusa toolchains](docs/worker-environments.md) can build Atelier on both Linux architectures. The tested Rust package was 1.89 and Atelier requires 1.95. Run the build and tests in an offline worker with dependencies available.

## Live verification

| Area | What still needs checking |
|---|---|
| [ChatGPT sign-in](docs/chatgpt.md) | Complete a browser login, refresh the session and run a tool call with an available model. |
| [MCP](docs/mcp.md) and [web search](docs/tools.md) | Verify OAuth authorization and refresh with a real server. Check Brave and Tavily results and error handling with live accounts. |
| [Claude](docs/claude.md) and [Codex](docs/codex.md) | Exercise Claude's built-in permission rules, hooks and approval reviewer with the installed CLI. Check both CLIs through `serve`, ACP and a detached [Manager](docs/manager.md) session. |
| [Azusa workers](docs/workers.md#testing-the-installed-clis) | Run the opt-in edit, test and rebase exercise with each signed-in CLI. Check the resulting commit and the unchanged host checkout. |
| [Editor integration](docs/acp.md) | In an ACP editor, inspect streaming output, permission prompts, cancellation and session resumption. |
| [GitHub Action](docs/github-action.md#what-is-not-verified-yet) | Verify review and comment posting in a test repository, fork permissions, log masking and installation from published assets on an ARM64 runner. |
| [Releases](.github/workflows/release-binaries.yml) | On the next release, verify both fullrust binaries, their sandbox probes and checksums on the hosted runner. Test updating from the previous release. |
| [Local inference](docs/local.md) | Measure peak memory and tool-call reliability for the 27B variants, especially the 3-bit estimate. Validate model release and crash recovery with a current oxinfer server. |
| [Interactive commands](docs/tools.md#a-command-you-can-type-to) | On macOS, verify keyboard handoff, Ctrl-C, timeouts and terminal restoration on the host and in an embedded guest. |
