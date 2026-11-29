#!/usr/bin/env bash
# kome の試験を、usize が 32 ビットの Wasm (wasm32-wasip1) の上で Node の WASI を使って動かす。
#
# 64 ビットの機械では、ゲストの 64 ビットの番地から usize へ移しても何も失わない。Wasm32 では
# 32 ビットを超える桁が落ちるので、同じ式でも結果が変わりうる。ソフト TLB の項目の位置が、
# 変換したコードの使う公開した式と一致することを、ここで実際の Wasm32 の上で確かめる。
set -euo pipefail
cd "$(dirname "$0")/../.."

log="$(mktemp)"
trap 'rm -f "$log"' EXIT
# wasm32-wasip1 にはスレッドが無いので、試験は一つずつ走らせる。
export RUST_TEST_THREADS=1
# Node 22 は、WASI の fd_write を V8 の速い API 呼び出しで受けている最中に GC が走ると落ちる
# (gdb: IterateTurbofanOptimizedFrame で SIGSEGV)。速い API 呼び出しを止めて普通の呼び出しにする。
export CARGO_TARGET_WASM32_WASIP1_RUNNER="node --no-warnings --no-turbo-fast-api-calls $PWD/scripts/ci/wasi-run.mjs"
node --version
cargo test -p kome --lib --locked --target wasm32-wasip1 2>&1 | tee "$log"
for name in fast::tests::the_slot_is_the_published_formula_even_above_four_gigabytes fast::tests::a_filled_page_is_hit_with_the_position_of_the_reference_path; do
    if ! grep -q "^test $name ... ok$" "$log"; then
        echo "wasm32: $name が走っていない" >&2
        exit 1
    fi
done
grep -q "^test result: ok\. [0-9]* passed; 0 failed; 0 ignored" "$log"
