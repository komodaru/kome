#!/usr/bin/env bash
# 参照ホスト (kome-host-std) の worker の進み方を Loom で試す。
#
# 三回走らせる。一回目は全て通ること。二回目は `--cfg loom_broken` で、ゲストが止まった後の
# 通知を抜いた誤りを有効にし、Loom がそれを行き詰まりとして見つけること
# (Loom が進み方を試さずに通っていないことの確認)。三回目は `--cfg host_fail_late` で、
# Personality の失敗を錠を放した後に確定する誤り (レビュー d39ef85 §1.1 の前の形) を有効にし、
# 失敗した Personality を別の worker が呼び直す進み方を Loom が見つけること。四回目は
# `--cfg host_keep_lost_run` で、panic した実行器の実行を kome から取り戻さない誤り (レビュー e1a4c2c
# §2.1 の前の形) を有効にし、Loom がそれを戻らない実行権として見つけること。
set -euo pipefail
cd "$(dirname "$0")/../.."
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-target}/loom"

log="$(mktemp)"
trap 'rm -f "$log"' EXIT
RUSTFLAGS="--cfg loom" cargo test -p kome-host-std --test loom --release --locked 2>&1 | tee "$log"
scripts/ci/tests-ran.sh crates/kome-host-std/tests/loom.rs "$log"

if RUSTFLAGS="--cfg loom --cfg loom_broken" cargo test -p kome-host-std --test loom --release --locked >"$log" 2>&1; then
    echo "loom: 通知を抜いた誤りが通った" >&2
    exit 1
fi
if ! grep -q "deadlock" "$log"; then
    echo "loom: 通知を抜いた誤りが、行き詰まり以外の理由で落ちた" >&2
    cut -c1-300 "$log" | tail -40 >&2
    exit 1
fi
echo "loom: 通知を抜いた誤りは行き詰まりとして見つかった"

if RUSTFLAGS="--cfg loom --cfg host_fail_late" cargo test -p kome-host-std --test loom --release --locked a_failed_personality_is_never_called_again_by_another_worker >"$log" 2>&1; then
    echo "loom: 失敗を後で確定する誤りが通った" >&2
    exit 1
fi
if ! grep -q "失敗した Personality の .* を呼び直した" "$log"; then
    echo "loom: 失敗を後で確定する誤りが、呼び直し以外の理由で落ちた" >&2
    cut -c1-300 "$log" | tail -40 >&2
    exit 1
fi
echo "loom: 失敗を後で確定する誤りは、失敗した Personality の呼び直しとして見つかった"

if RUSTFLAGS="--cfg loom --cfg host_keep_lost_run" cargo test -p kome-host-std --test loom --release --locked a_panicking_executor_fails_the_host_and_gives_the_run_back >"$log" 2>&1; then
    echo "loom: panic した実行を取り戻さない誤りが通った" >&2
    exit 1
fi
if ! grep -q "panic した実行の実行権が戻っていない" "$log"; then
    echo "loom: panic した実行を取り戻さない誤りが、戻らない実行権以外の理由で落ちた" >&2
    cut -c1-300 "$log" | tail -40 >&2
    exit 1
fi
echo "loom: panic した実行を取り戻さない誤りは、戻らない実行権として見つかった"
