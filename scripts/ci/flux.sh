#!/usr/bin/env bash
# Flux (篩型) で、kome、kome-host-std、kome-trace の全てのファイルを確かめる
# (各 Cargo.toml の [package.metadata.flux] の include は src/**/*.rs)。
# kome は flux-rs に依存しない。標準ライブラリの篩型 (flux_core) は Flux の sysroot から読む。
#
# 一回目は全て通ること。続けて crate ごとに、その crate の cfg (`flux_broken`、`flux_host_broken`、
# `flux_trace_broken`) でわざと誤った定義を有効にし、その定義だけが全て拒まれること (Flux が何も
# 確かめずに通っていないことの確認)。cfg を分けるのは、依存先の誤った定義で依存元の検査が
# 始まらないようにするためである。
set -euo pipefail
cd "$(dirname "$0")/../.."
sysroot="${FLUX_SYSROOT:-$HOME/.flux/sysroot}"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-target}/flux"
# cargo-flux は sysroot の中にある。CI がキャッシュから戻すのは sysroot だけなので、そこから探す。
export PATH="$sysroot/bin:$PATH"

RUSTFLAGS="-L $sysroot/lib" cargo flux -p kome -p kome-host-std -p kome-trace

log="$(mktemp)"
trap 'rm -f "$log"' EXIT
# 引数: cfg、crate、その crate の src。
broken() {
    if RUSTFLAGS="-L $sysroot/lib --cfg $1" cargo flux -p "$2" >"$log" 2>&1; then
        echo "flux: $2 のわざと誤った定義が通った" >&2
        exit 1
    fi
    refused="$(grep -o "only-check='def:[^']*'" "$log" | sort -u | sed "s/only-check='def://; s/'$//")"
    expected="$(grep -rhoE 'fn flux_broken_[a-z_]+' "$3" | sed 's/^fn //' | sort -u)"
    if [ "$(echo "$refused" | sed 's/.*:://' | sort -u)" != "$expected" ]; then
        echo "flux: $2 で拒まれた定義が、わざと誤った定義と一致しない" >&2
        echo "拒まれた: $refused" >&2
        echo "期待: $expected" >&2
        cut -c1-300 "$log" | tail -40 >&2
        exit 1
    fi
    echo "flux: $2 のわざと誤った定義 $(echo "$expected" | wc -l) 個は全て拒まれた"
}
broken flux_broken kome crates/kome/src
broken flux_host_broken kome-host-std crates/kome-host-std/src
broken flux_trace_broken kome-trace crates/kome-trace/src
