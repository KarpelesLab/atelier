# Executed only by Azusa's sh. /work is a disposable exchange directory.
set -eu
umask 077
export HOME="$1"
repo=$2
project=$3
head=$4
start=$5
job=$6
mkdir -p "$HOME" "$repo"
cd "$repo"
export GIT_TERMINAL_PROMPT=0 GIT_ALLOW_PROTOCOL='' GIT_CONFIG_NOSYSTEM=1
export GIT_AUTHOR_NAME='Atelier worker' GIT_AUTHOR_EMAIL='worker@atelier.invalid'
export GIT_COMMITTER_NAME="$GIT_AUTHOR_NAME" GIT_COMMITTER_EMAIL="$GIT_AUTHOR_EMAIL"
format=sha1
if [ "${#head}" = 64 ]; then format=sha256; fi
git init -q -b worker --object-format="$format"
git config protocol.allow never
git bundle unbundle /work/input.bundle >/dev/null
git checkout -q -B worker "$start"
base=$start
[ "$job" = rebase ] || . /work/environment.sh
case "$job" in
    test)
        cd "$project"
        exec sh /work/task
        ;;
    rebase)
        git rebase "$head"
        base=$head
        ;;
    codex|claude)
        cd "$project"
        if [ "$job" = codex ]; then
            export CODEX_HOME="$HOME/.codex"
            cp -R /work/config "$CODEX_HOME"
            worker_memory "$CODEX_HOME"
            /work/codex exec --ephemeral --json --dangerously-bypass-approvals-and-sandbox - </work/task
        else
            export CLAUDE_CONFIG_DIR="$HOME/.claude"
            cp -R /work/config "$CLAUDE_CONFIG_DIR"
            worker_memory "$CLAUDE_CONFIG_DIR"
            export DISABLE_AUTOUPDATER=1 CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1
            # Azusa runs as guest root. Tell Claude it is inside the sandbox.
            if [ "${7-}" = meter ]; then
                set -- --output-format stream-json --verbose --include-partial-messages
            else
                set -- --output-format json
            fi
            IS_SANDBOX=1 /work/claude -p --no-session-persistence "$@" \
                --dangerously-skip-permissions </work/task
        fi
        cd "$repo"
        # Keep an otherwise successful agent's unfinished tracked/untracked edits.
        git add -A
        if ! git diff --cached --quiet; then
            git commit -qm 'Checkpoint uncommitted worker edits'
        fi
        ;;
    *) exit 2 ;;
esac
if [ "$(git rev-parse HEAD)" = "$base" ]; then
    echo "No changes from $base."
    : >/work/unchanged
else
    git bundle create /work/result.bundle HEAD "^$base"
fi
