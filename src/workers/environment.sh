# Sourced after checkout in Azusa. Never evaluate a manifest or run project
# install scripts here. The Azusa package store resolves signed tools on use.
# Without a mounted disk this is a normal directory in the disposable root.
cache=/atelier-cache
mkdir -p "$cache"

has_manifest() {
    [ -n "$(git ls-files -- "$@" | head -n 1)" ]
}

if has_manifest ':(glob)**/CMakeLists.txt' ':(glob)**/Makefile'; then
    export PATH="/pkg/main/dev-util.cmake.core/bin:/pkg/main/dev-util.ninja.core/bin:/pkg/main/sys-devel.make.core/bin:/pkg/main/dev-util.ccache.core/bin:$PATH"
    export CCACHE_DIR="$cache/ccache"
fi
if has_manifest ':(glob)**/Cargo.toml'; then
    export PATH="/pkg/main/dev-lang.rust.core/bin:$PATH"
    export CARGO_TARGET_DIR="$cache/target" CARGO_NET_OFFLINE=true
    # Keep Cargo's config and credentials on the volatile filesystem.
    export CARGO_HOME="$HOME/.cargo"
    mkdir -p "$CARGO_HOME" "$cache/registry"
    ln -s "$cache/registry" "$CARGO_HOME/registry"
fi
if has_manifest ':(glob)**/go.mod' ':(glob)**/go.work'; then
    # /usr/bin/go in Azusa is gccgo. Select the native Go toolchain.
    export PATH="/pkg/main/dev-lang.go.dev/bin:$PATH"
    export GOCACHE="$cache/go-build" GOMODCACHE="$cache/go-mod" GOPROXY=off
fi
if has_manifest ':(glob)**/package.json'; then
    export PATH="/pkg/main/net-libs.nodejs.core/bin:$PATH"
    export npm_config_cache="$cache/npm" npm_config_offline=true
fi
if has_manifest ':(glob)**/pyproject.toml' ':(glob)**/requirements*.txt' ':(glob)**/setup.py'; then
    export PATH="/pkg/main/dev-lang.python.core/bin:$PATH"
    export PIP_CACHE_DIR="$cache/pip" PIP_NO_INDEX=1 PYTHONPYCACHEPREFIX="$cache/pycache"
fi

# Only memories outlive the copied profile. The containing projects directory
# in Claude holds other session data and must remain disposable.
worker_memory() {
    mkdir -p "$cache/memory"
    if [ "$job" = codex ]; then
        ln -s "$cache/memory" "$1/memories"
    else
        # A nested session may use either its cwd or the Git root as key.
        for path in "$repo" "$project"; do
            key=$(printf '%s' "$path" | LC_ALL=C tr -c '[:alnum:]' '-')
            [ "${#key}" -le 255 ] || continue
            [ ! -L "$1/projects/$key/memory" ] || continue
            mkdir -p "$1/projects/$key"
            ln -s "$cache/memory" "$1/projects/$key/memory"
        done
    fi
}
