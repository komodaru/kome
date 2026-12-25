//! 規則と、それぞれが検出しなければならない壊し方。

use std::collections::BTreeSet;

use crate::frames::FRAME_RS;
use crate::scan::{Scan, scan};
use crate::{Keep, Repo, Report, Rule, contract, cover, dup};

/// holders-name の自己試験が書き換える確かめの行 (タイマの通知先、運ぶ資源、数の変更)。
const TIMER_NOTIFIES: &str = "        self.can_notify(process, object, 1)?;\n";
const IPC_PINS: &str = "                self.can_pin(process, object, 1)?;\n";
const SIGNAL_REQUIRES: &str = "        self.processes.find(process, &self.lineage)?.objects.require(object)?;\n        entry.pins";
const KOME_SRC: &str = "crates/kome/src/";
const KOME_MANIFEST: &str = "crates/kome/Cargo.toml";
const KERNEL_RS: &str = "crates/kome/src/kernel.rs";
const TIMER_RS: &str = "crates/kome/src/timer.rs";
/// 時刻を進める中身は crate の中だけに開く (規則 keeper-only)。
const KEEPER_ADVANCE: &str = "    pub(crate) fn advance(&mut self, to: Instant) -> Result<Advanced, Error> {";
/// 時刻を進める権利は複製できない (規則 keeper-only)。
const KEEPER_DERIVE: &str = "#[derive(Debug, PartialEq, Eq)]\npub struct Timekeeper {";
/// 時刻を進める権利は crate の中だけが作る (規則 keeper-only)。
const KEEPER_NEW: &str = "    pub(crate) const fn new(instance: InstanceId) -> Timekeeper {";
const SIM_RS: &str = "crates/kome-testkit/src/sim.rs";
const MEMORY_MD: &str = "docs/memory.md";
const ARCHITECTURE_MD: &str = "docs/architecture.md";
const PROOFS_TSV: &str = "docs/proofs.tsv";
/// 参照ホストと、記録と再生の Kani の証明。kome の不変条件ではないので、台帳ではなく、その crate の関数の
/// 契約 (@kani) が挙げる。組は (証明のファイル、契約を探す置き場)。
pub(crate) const OTHER_PROOFS: [(&str, &str); 2] =
    [("crates/kome-host-std/src/proofs.rs", "crates/kome-host-std/src"), ("crates/kome-trace/src/proofs.rs", "crates/kome-trace/src")];
const LEDGER: &str = "docs/invariants.toml";
const CI: &str = ".github/workflows/ci.yml";
const EXPECT: &str = "tla/expect.tsv";
const COMPILE_FAIL: &str = "docs/compile-fail.tsv";
const TESTS_RS: &str = "crates/kome/src/tests.rs";
const CONTRACTS_MD: &str = "docs/contracts.md";
const PAGES_RS: &str = "crates/kome-testkit/src/pages.rs";
const PIPES_RS: &str = "crates/kome-testkit/src/pipes.rs";
/// 参照モデルとの比較 (レビュー 3c0c986 §2) と、そのモデル。
const REFERENCE_RS: &str = "crates/kome-testkit/tests/reference.rs";
const REFERENCE_MODELS_RS: &str = "crates/kome-testkit/tests/reference_models/mod.rs";
const IPC_RS: &str = "crates/kome/src/ipc.rs";
const AUDIT_RS: &str = "crates/kome/src/audit.rs";
const OBJECT_RS: &str = "crates/kome/src/object.rs";
const PROCESS_RS: &str = "crates/kome/src/process.rs";
const WAIT_RS: &str = "crates/kome/src/wait.rs";
const BACKEND_RS: &str = "crates/kome/src/backend.rs";
const HOST_RS: &str = "crates/kome-host-std/src/lib.rs";
const STAGE_RS: &str = "crates/kome-host-std/src/stage.rs";
const CAUGHT_RS: &str = "crates/kome-host-std/src/caught.rs";
const LOOM_RS: &str = "crates/kome-host-std/tests/loom.rs";
const LOOM_SH: &str = "scripts/ci/loom.sh";
const SHUTTLE_RS: &str = "crates/kome-host-std/tests/shuttle.rs";
const SHUTTLE_SH: &str = "scripts/ci/shuttle.sh";
const TESTS_RAN_SH: &str = "scripts/ci/tests-ran.sh";
const BENCH_RS: &str = "crates/kome-bench/benches/kernel.rs";
const BENCH_MD: &str = "docs/bench.md";
const INPUT_RS: &str = "crates/kome/src/input.rs";
const IO_RS: &str = "crates/kome/src/io.rs";
const FRESH_OPERATION: &str = "impl Kernel {\n    /// 新しい操作。\n    pub fn fresh_operation(&mut self) {}\n}";
const NOTIFY_CHECKED: &str = "通知先にする資源を can_notify で確かめていない (通信路の通知の資源は通知先にできない)";
const FINISHED_HOST_TEST: &str = "fn a_host_finished_from_the_start_lets_its_workers_go()";
const PANICKING_EXECUTOR_TEST: &str = "fn a_panicking_executor_fails_the_host_and_gives_the_run_back()";
const LATE_INTERRUPT_TEST: &str = "fn an_interrupt_for_one_run_never_stops_the_next_thread_on_the_same_worker()";
const SHADOW_CHECKED: &str = "self.space_changed(process, ";
const STALE_OR_FOREIGN: &str = "if self.includes(id.issuer) { Error::Stale(K::TAG) } else { Error::Foreign }";
const FOREIGN_REPLY: &str = "assert_eq!(own.k.apply(input), Err(Error::Foreign), \"{at}: {shown}\");";
/// 規則 `dup` の自己試験が足す関数。壊し方は、これと、これを写したものを足す。
const DUP_FN: &str = "fn dup_first(first: &[u64], second: &[u64]) -> u64 {\n    let mut total = 0u64;\n    for entry in first.iter().chain(second.iter()) {\n        if *entry > 16 && *entry < 4096 {\n            total = total.saturating_add(entry.saturating_mul(3)).saturating_sub(1);\n        }\n    }\n    if total > 65536 {\n        total = total.saturating_sub(first.len().try_into().unwrap_or(u64::MAX));\n    }\n    total\n}\n";
const DUP_TABLE: &str = "const DUP_ONE: [u32; 24] = [3, 5, 7, 11, 13, 17, 19, 23, 29, 31, 37, 41, 43, 47, 53, 59, 61, 67, 71, 73, 79, 83, 89, 97];\nconst DUP_TWO: [u32; 24] = [3, 5, 7, 11, 13, 17, 19, 23, 29, 31, 37, 41, 43, 47, 53, 59, 61, 67, 71, 73, 79, 83, 89, 97];";
const COVER_SH: &str = "scripts/ci/cover.sh";
const COVER_RS: &str = "crates/kome-lint/src/cover.rs";
const ISSUER_GUARD: &str = "if slot.generation != id.generation || slot.issuer != id.issuer {";
const BACKING_UNCHARGED: &str = "maker.charged.backing_bytes = maker.charged.backing_bytes.checked_sub(len)";
const CHARGED_AUDITED: &str = "ensure(process.charged == self.charged_of(id), Invariant::ProcessTree,";
/// 割り当ての比べ方 (レビュー 3d324ba §1): 規則 process-quota が場所を確かめ、自己試験が消す行。
const QUOTA_THREADS: &str = "self.ceiling(process, Metered::Threads).admit(count, count.saturating_add(1), Resource::ProcessThreads)?;";
const QUOTA_TIMERS_BEFORE: &str = "        let before = self.alive(process)?.charged.timers;\n";
const QUOTA_BACKING_BYTES: &str = "self.ceiling(process, Metered::BackingBytes).admit(before, charged, Resource::BackingBytes)?;";
const QUOTA_CHANNEL_BYTES: &str = "self.ceiling(process, Metered::ChannelBytes).admit(before, charged, Resource::ChannelBytes)?;";
/// 新しい種類を入れる場所の検査 (種類数と運ばれている数の和で比べる)。
const ROOM_FOR_NEW: &str = "        let before = self.used();\n        ceiling.admit(before, before.saturating_add(1), Resource::Holdings)?;\n";
const BENCH_GATE: &str = "docs/bench-gate.tsv";
const BENCH_LIB: &str = "crates/kome-bench/src/lib.rs";
const BENCH_SH: &str = "scripts/ci/bench-gate.sh";
const BENCH_COUNTS: &str = "docs/bench-counts.tsv";
const NOALLOC_LIB: &str = "checks/noalloc/src/lib.rs";
const FAILING_RS: &str = "checks/noalloc/tests/failing.rs";
/// 確保を数え、失敗させるなら null を返す所。確保と再確保の二か所にある。
const COUNTED_ALLOC: &str = "        if !note() {\n            return std::ptr::null_mut();\n        }\n";
const BENCH_COUNTS_RS: &str = "crates/kome-bench/src/counts.rs";
const HOST_TESTS_RS: &str = "crates/kome-host-std/tests/host.rs";
const HOST_TESTS_RS_INNER: &str = "crates/kome-host-std/src/tests.rs";
const FAST_RS: &str = "crates/kome/src/fast.rs";
const CODE_SEEN_DIFFERS: &str = "        let stale = self.code_seen != Some(now);";
const CODE_SEEN_FOLLOWS: &str = "        if added && self.code_seen == Some(before) {";
const WASM32_SH: &str = "scripts/ci/wasm32.sh";
const FAST_MODEL_RS: &str = "crates/kome-testkit/src/fast.rs";
const LEAN_LAKEFILE: &str = "lean/lakefile.toml";
const LEAN_TOOLCHAIN: &str = "lean/lean-toolchain";
const LEAN_SH: &str = "scripts/ci/lean.sh";
const LEAN_INSTALL_SH: &str = "scripts/ci/lean-install.sh";
const LEAN_TESTS_RS: &str = "crates/kome-testkit/tests/lean.rs";
const LEAN_TLB: &str = "lean/Kome/Tlb.lean";
const LEAN_MIRROR: &str = "lean/Mirror.lean";
const LEAN_IO: &str = "lean/Kome/Io.lean";
const LEAN_TSV: &str = "docs/lean.tsv";
const LEAN_MD: &str = "docs/lean.md";
/// 証明を検査から外す語。`sorry` と `admit` は穴、`axiom` は証明なしの主張、残りは Lean の核の外で
/// 計算した結果を信じさせるか、定義の中身を検査から隠す。
const LEAN_ESCAPES: [&str; 11] =
    ["sorry", "admit", "axiom", "native_decide", "bv_decide", "ofReduceBool", "implemented_by", "extern", "unsafe", "partial", "opaque"];
const SIM_TESTS_RS: &str = "crates/kome-testkit/tests/sim.rs";
const EXEC_RS: &str = "crates/kome/src/exec.rs";
const VERUS_TSV: &str = "docs/verus.tsv";
const VERUS_SH: &str = "scripts/ci/verus.sh";
const LOOKUP_RS: &str = "crates/kome/src/lookup.rs";
const MEM_RS: &str = "crates/kome/src/mem.rs";
const FLUX_TSV: &str = "docs/flux.tsv";
const FLUX_SH: &str = "scripts/ci/flux.sh";
/// Flux が全てのファイルを確かめる crate: 名前、マニフェスト、src、わざと誤った定義の cfg。
const FLUX_CRATES: [(&str, &str, &str, &str); 3] = [
    ("kome", KOME_MANIFEST, KOME_SRC, "flux_broken"),
    ("kome-host-std", "crates/kome-host-std/Cargo.toml", "crates/kome-host-std/src/", "flux_host_broken"),
    ("kome-trace", "crates/kome-trace/Cargo.toml", "crates/kome-trace/src/", "flux_trace_broken"),
];
const ADDR_RS: &str = "crates/kome/src/addr.rs";
const EFFECT_RS: &str = "crates/kome/src/effect.rs";
const ID_RS: &str = "crates/kome/src/id.rs";
const SCHED_RS: &str = "crates/kome/src/sched.rs";
const RUNQ_RS: &str = "crates/kome/src/runq.rs";
const HEAP_RS: &str = "crates/kome/src/heap.rs";
const DUE_RS: &str = "crates/kome/src/due.rs";
const TRACE_RS: &str = "crates/kome-trace/src/lib.rs";
const TRACE_WORDS_RS: &str = "crates/kome-trace/src/words.rs";
const TRACE_TESTS_RS: &str = "crates/kome-trace/tests/cases/mod.rs";
const TRACE_DIFF_RS: &str = "crates/kome-trace-diff/src/lib.rs";
const CONFORM_RS: &str = "crates/kome/src/conform.rs";
const CONFORM_MD: &str = "docs/tla-conformance.md";
const TLA_SH: &str = "scripts/ci/tla.sh";
const CAPACITY: &str = "docs/capacity.tsv";
const STORE_RS: &str = "crates/kome/src/store.rs";
const KANI_SET: &str = "docs/kani-set.tsv";
const PROOFS_RS: &str = "crates/kome/src/proofs.rs";
/// 書き換えるメソッド (`&mut self`) の全てを Kani の集合に入れる型。席の勘定と Effect のキュー (台帳 FX-1)。
const KANI_OWNERS: [&str; 2] = ["Seats", "Effects"];
/// Kani の集合の大きさの下限。集合から関数を外すには、この値を下げる変更が要る (黙って外せない)。
const KANI_SET_FLOOR: usize = 68;
const WORDS: &str = "crates/kome-lint/src/escape-words.txt";

/// すべての規則。
pub const RULES: &[Rule] = &[
    Rule {
        id: "no-deps",
        about: "kome は依存クレート・機能フラグ・ビルドスクリプトを持たない",
        check: no_deps,
        keeps: &[],
        breaks: &[
            |repo| repo.edit(KOME_MANIFEST, |text| text.replace("[dependencies]\n", "[dependencies]\nlibc = \"1\"\n")),
            |repo| repo.append(KOME_MANIFEST, "[build-dependencies]\ncc = \"1\""),
            |repo| repo.append("crates/kome/build.rs", "fn main() {}"),
            |repo| repo.append(KOME_MANIFEST, "[features]\nstd = []"),
        ],
    },
    Rule {
        id: "no-build-artifacts",
        about: "ビルドの成果物 (cargo の target ディレクトリの中身) をリポジトリに置かない。.gitignore は target で始まる全てのディレクトリを外す",
        check: no_build_artifacts,
        keeps: &[Keep { path: ".gitignore", needle: "/target*/\n", why: "target で始まる名前のディレクトリ (target-old など) を git が拾わない", broken: "target/\n" }],
        breaks: &[
            |repo| repo.append("target-old/release/.fingerprint/kome-0/lib-kome.json", "{}"),
            |repo| repo.append("target-old/CACHEDIR.TAG", "Signature: 8a477f597d28d172789f06886806bc55"),
            |repo| repo.append("crates/kome/out/kome.d", "kome.rlib: src/lib.rs"),
        ],
    },
    Rule {
        id: "locks-agree",
        about: "ワークスペースの外のクレート (checks/noalloc、fuzz) の Cargo.lock は、ワークスペースのクレートの依存を、根の Cargo.lock と同じに持つ",
        check: locks_agree,
        keeps: &[],
        breaks: &[
            |repo| repo.edit("checks/noalloc/Cargo.lock", |text| text.replace(" \"shuttle\",\n", "")),
            |repo| repo.edit("fuzz/Cargo.lock", |text| text.replace(" \"shuttle\",\n", "")),
        ],
    },
    Rule {
        id: "no-std",
        about: "kome は no_std + alloc で、std を名指ししない",
        check: no_std,
        keeps: &[],
        breaks: &[
            |repo| repo.edit("crates/kome/src/lib.rs", |text| text.replace("#![cfg_attr(not(test), no_std)]", "")),
            |repo| repo.append(KERNEL_RS, "fn now() -> std::time::Instant { std::time::Instant::now() }"),
        ],
    },
    Rule {
        id: "required-lints",
        about: "コンパイラと clippy の禁止事項を緩めない",
        check: required_lints,
        keeps: &[],
        breaks: &[
            |repo| repo.edit(KOME_MANIFEST, |text| text.replace("arithmetic_side_effects = \"deny\"", "arithmetic_side_effects = \"warn\"")),
            |repo| repo.edit(KOME_MANIFEST, |text| text.replace("unsafe_code = \"forbid\"\n", "")),
            |repo| repo.edit("Cargo.toml", |text| text.replace("unwrap_used = \"deny\"\n", "")),
            |repo| repo.edit("crates/kome-testkit/Cargo.toml", |text| text.replace("[lints]\nworkspace = true", "")),
            |repo| repo.append("clippy.toml", "too-many-arguments-threshold = 99"),
        ],
    },
    Rule {
        id: "no-local-allow",
        about: "その場で lint を黙らせない (allow / expect / warn 属性を書かない)",
        check: no_local_allow,
        keeps: &[],
        breaks: &[
            |repo| repo.append(KERNEL_RS, "#[allow(dead_code)]\nfn unused() {}"),
            |repo| repo.edit("crates/kome-testkit/src/lib.rs", |text| format!("#![allow(clippy::all)]\n{text}")),
            |repo| repo.append(KERNEL_RS, "#[cfg_attr(test, expect(dead_code))]\nfn unused() {}"),
            |repo| repo.append(KERNEL_RS, "macro_rules! quiet { () => { #[allow(dead_code)] fn unused() {} }; }"),
        ],
    },
    Rule {
        id: "host-vocabulary",
        about: "kome は特定の OS・ホスト・実行基盤の語彙を持たない",
        check: host_vocabulary,
        keeps: &[],
        breaks: &[
            |repo| repo.append("crates/kome/src/error.rs", "/// 状態。\npub struct NtStatus(u32);"),
            |repo| repo.append(KERNEL_RS, "fn hwnd_of(window: u32) -> u32 { window }"),
            |repo| repo.append(KERNEL_RS, "fn grow(wasm_pages: u32) -> u32 { wasm_pages }"),
        ],
    },
    Rule {
        id: "no-globals",
        about: "kome は大域状態と内部可変性を持たない (状態は Kernel の値だけ)",
        check: no_globals,
        keeps: &[],
        breaks: &[
            |repo| repo.append(KERNEL_RS, "static COUNT: u32 = 0;"),
            |repo| repo.append(KERNEL_RS, "#[cfg(any(test, target_pointer_width = \"64\"))]\npub static COUNT: u32 = 0;"),
            |repo| repo.append(KERNEL_RS, "#[cfg(not(all(test, kani)))]\nmod counters {\n    static COUNT: u32 = 0;\n}"),
            |repo| repo.append(KERNEL_RS, "fn shared(value: &core::cell::RefCell<u8>) -> u8 { *value.borrow() }"),
            |repo| repo.append(KERNEL_RS, "fn counted(value: &core::sync::atomic::AtomicU32) -> u32 { value.load(core::sync::atomic::Ordering::Relaxed) }"),
        ],
    },
    Rule {
        id: "raw-collections",
        about: "確保に失敗しうる入れ物は store.rs の包みだけを使う",
        check: raw_collections,
        keeps: &[],
        breaks: &[
            |repo| repo.append(KERNEL_RS, "fn grow() -> alloc::vec::Vec<u8> { alloc::vec::Vec::new() }"),
            |repo| repo.append(KERNEL_RS, "fn name(id: u32) -> usize { alloc::format!(\"{id}\").len() }"),
        ],
    },
    Rule {
        id: "short-moves",
        about: "store.rs の列のずらしは、一度の写しを MOVE_BYTES (1 KiB) までにする。標準の入れ物の insert / remove / drain は、ずらす要素を一度の memmove で写す。距離の短い大きな前向きの写しは、glibc が rep movsb で行い、CPU によって十倍遅い (2026-12-04、GitHub の Intel Xeon 6975P-C で、先頭のマッピングを置いて外すのが 53.7 µs。CI の時間の判定が、その機械に当たったときだけ落ちた)",
        check: short_moves,
        keeps: &[
            Keep { path: STORE_RS, needle: "    within_window::<T>(capacity) || within_window::<T>(near)\n", why: "標準の入れ物の一度の写しを使うのは、容量か近い端の側のどちらかが窓に収まるときだけ", broken: "    within_window::<T>(capacity) || near < 4096\n" },
            Keep { path: STORE_RS, needle: "pub(crate) const MOVE_BYTES: usize = 1024;", why: "一度に写す量の上限が、測ったどの CPU の rep movsb の閾値 (2112 バイト以上) より小さい", broken: "pub(crate) const MOVE_BYTES: usize = 1 << 20;" },
            Keep { path: STORE_RS, needle: "    fn shifting_in_windows_matches_one_rotation() {", why: "窓ごとに回すのが一度に回すのと同じ並びになることの試験", broken: "    fn shifting() {" },
            Keep { path: STORE_RS, needle: "    fn a_queue_closes_gaps_and_removes_across_windows_and_the_wrap() {", why: "窓より長い待機列で、環状の端をまたいで区間や要素を外す試験", broken: "    fn queue_gaps() {" },
        ],
        breaks: &[
            |repo| repo.edit(STORE_RS, |text| text.replacen("        let value = self.items.swap_remove(at);\n        rotate_one_left(tail_from(&mut self.items, at));\n        Some(value)", "        Some(self.items.remove(at))", 1)),
            |repo| repo.edit(STORE_RS, |text| text.replacen("        if fits_one_copy::<T>(self.items.capacity(), after.min(from)) {", "        if after.min(from) < 4096 {", 1)),
            |repo| repo.edit(STORE_RS, |text| text.replacen("            self.items.drain(..gone);", "            self.items.drain(0..gone);", 1)),
            |repo| repo.append(STORE_RS, "fn turn<T>(slice: &mut [T]) {\n    slice.rotate_left(1);\n}"),
        ],
    },
    Rule {
        id: "no-pub-fields",
        about: "kome の構造体はフィールドを公開しない (不変条件を作る関数だけが値を作る)",
        check: no_pub_fields,
        keeps: &[],
        breaks: &[|repo| repo.append(KERNEL_RS, "/// 開いた型。\npub struct Open {\n    /// 値。\n    pub value: u32,\n}")],
    },
    Rule {
        id: "no-mixable-params",
        about: "kome の公開された関数は、同じ素の型 (整数、真偽値) の引数を二つ以上とらない (取り違えがコンパイルで止まるように)",
        check: no_mixable_params,
        keeps: &[],
        breaks: &[
            |repo| repo.append(KERNEL_RS, "/// 二つの数。\npub fn pair(first: u64, second: u64) -> u64 { first ^ second }"),
            |repo| repo.edit("crates/kome/src/object.rs", |text| text.replace("pub const fn new(mode: SignalMode, max: u64) -> SignalSpec {", "pub const fn new(mode: SignalMode, floor: u64, max: u64) -> SignalSpec {")),
            |repo| repo.edit("crates/kome/src/addr.rs", |text| text.replace("    const fn new(read: bool, write: bool, execute: bool) -> Prot {", "    pub const fn new(read: bool, write: bool, execute: bool) -> Prot {")),
        ],
    },
    Rule {
        id: "no-catch-all",
        about: "kome の match は `_` の腕で残りをまとめない",
        check: no_catch_all,
        keeps: &[],
        breaks: &[|repo| repo.append(KERNEL_RS, "fn kind(value: u8) -> u8 { match value { 0 => 1, _ => 2 } }")],
    },
    Rule {
        id: "no-open-range",
        about: "kome は終わりの無い範囲を数え上げない (端で桁あふれして止まる)",
        check: no_open_range,
        keeps: &[],
        breaks: &[|repo| repo.append(KERNEL_RS, "fn numbered(items: &[u8]) -> usize { (0u32..).zip(items).count() }")],
    },
    Rule {
        id: "mask-before-narrow",
        about: "kome は狭い整数 (`usize` など) へ移してからマスク・剰余をかけない。広い型のままマスクして、収まる値を移す (Wasm32 の `usize` は 32 ビット)",
        check: mask_before_narrow,
        keeps: &[
            Keep { path: CI, needle: "        run: scripts/ci/wasm32.sh\n", why: "CI が kome の試験を Wasm32 の上で動かしていない (64 ビットの機械では usize へ移しても桁を失わない)", broken: "        run: true\n" },
            Keep { path: WASM32_SH, needle: "fast::tests::the_slot_is_the_published_formula_even_above_four_gigabytes", why: "Wasm32 の実行で、ソフト TLB の項目の位置が公開した式と一致する試験が走ったことを確かめていない", broken: "fast::tests::the_slot" },
            Keep { path: WASM32_SH, needle: "cargo test -p kome --lib --locked --target wasm32-wasip1", why: "kome の試験を wasm32-wasip1 で動かしていない", broken: "cargo test -p kome --lib --locked" },
        ],
        breaks: &[
            |repo| repo.edit(FAST_RS, |text| text.replace("        usize::try_from(number & mask).ok()", "        Some(usize::try_from(number).unwrap_or(usize::MAX) & usize::try_from(mask).ok()?)")),
            |repo| repo.append(KERNEL_RS, "fn bucket(hash: u64) -> usize { usize::try_from(hash).unwrap_or(0) % 16 }"),
            |repo| repo.append(KERNEL_RS, "fn low(hash: u64) -> Option<u32> { Some(u32::try_from(hash).ok()? & 0xFF) }"),
        ],
    },
    Rule {
        id: "escape-comments",
        about: "コメントに書いて実装を省かない",
        check: escape_comments,
        keeps: &[],
        breaks: &[
            |repo| repo.append(KERNEL_RS, &format!("// {}: 後で直す", first_word())),
            |repo| repo.append("scripts/ci/tla.sh", &format!("# {}", first_word().to_uppercase())),
            |repo| repo.append("tla/WaitRace.tla", &format!("\\* {}", first_word())),
            |repo| repo.append(KERNEL_RS, &format!("{} 期限は{}ませる。\nfn unused() {{}}", "/".repeat(3), native_word())),
        ],
    },
    Rule {
        id: "keeper-only",
        about: "時刻を進める口は、Kernel と一緒に一つだけ渡す権利 (Timekeeper) にだけある。Kernel::advance は crate の外へ開けず、権利は複製も外での作成もできない。不正な操作は実行時に拒むより先に書けなくする (原則「不正な操作を記述できない API」)",
        check: keeper_only,
        keeps: &[
            Keep { path: ARCHITECTURE_MD, needle: "## 不正な操作を記述できない API\n", why: "設計の原則として、誤った使い方を書けない形にすることを書く", broken: "## 使い方\n" },
            Keep { path: TIMER_RS, needle: "/// ```compile_fail,E0599\n/// // `Kernel` を借りただけでは時刻を進められない", why: "Kernel を借りただけで時刻を進める書き方が、コンパイルできないことを確かめる", broken: "/// ```\n/// // `Kernel` を借りただけでは時刻を進められない" },
            Keep { path: TIMER_RS, needle: "/// ```compile_fail,E0599\n/// // 権利は複製できない。", why: "権利を複製する書き方が、コンパイルできないことを確かめる", broken: "/// ```ignore\n/// // 権利は複製できない。" },
            Keep { path: TESTS_RS, needle: "fn only_the_keeper_of_a_kernel_moves_its_time() {", why: "別の Kernel の権利と、復元した写しの権利を、Foreign で拒む試験", broken: "fn keeper() {" },
        ],
        breaks: &[
            |repo| repo.edit(TIMER_RS, |text| text.replacen(KEEPER_ADVANCE, "    pub fn advance(&mut self, to: Instant) -> Result<Advanced, Error> {", 1)),
            |repo| repo.edit(TIMER_RS, |text| text.replacen(KEEPER_DERIVE, "#[derive(Clone, Debug, PartialEq, Eq)]\npub struct Timekeeper {", 1)),
            |repo| repo.edit(TIMER_RS, |text| text.replacen(KEEPER_NEW, "    pub const fn new(instance: InstanceId) -> Timekeeper {", 1)),
            |repo| repo.append(TIMER_RS, "impl Kernel {\n    pub fn tick(&mut self, to: Instant) -> Result<Advanced, Error> { self.advance(to) }\n}\n"),
        ],
    },
    Rule {
        id: "compile-fail-kept",
        about: "型で防いだ誤りの compile_fail 試験を減らさない",
        check: compile_fail_kept,
        keeps: &[],
        breaks: &[
            |repo| repo.edit("crates/kome/src/sched.rs", |text| text.replacen("```compile_fail", "```ignore", 1)),
            |repo| repo.edit("crates/kome/src/id.rs", |text| text.replacen("```compile_fail", "```", 1)),
            // 手で進める時計の針をホストの外へ出しても止まることの試験を外す (レビュー e1a4c2c §2.6)。
            |repo| repo.edit(HOST_RS, |text| text.replacen("/// ```compile_fail\n/// let (_clock, _hand)", "/// ```\n/// let (_clock, _hand)", 1)),
            |repo| repo.remove(COMPILE_FAIL),
        ],
    },
    Rule {
        id: "no-skipped-tests",
        about: "試験を無視・条件つきで外さない (走らない試験は合格に数えない)",
        check: no_skipped_tests,
        keeps: &[],
        breaks: &[
            |repo| repo.edit("crates/kome/src/tests.rs", |text| text.replacen("#[test]\n", &format!("#[test]\n#[{}]\n", skip_word()), 1)),
            |repo| repo.edit("crates/kome-testkit/tests/sim.rs", |text| text.replacen("    #[test]\n", &format!("    #[test]\n    #[{} = \"遅い\"]\n", skip_word()), 1)),
            |repo| repo.edit("crates/kome-testkit/tests/headless.rs", |text| text.replacen("#[test]\n", &format!("#[cfg_attr(miri, {})]\n#[test]\n", skip_word()), 1)),
        ],
    },
    Rule {
        id: "ledger",
        about: "不変条件の台帳・実装・試験・証明・モデルが食い違わない",
        check: ledger,
        keeps: &[],
        breaks: &[
            |repo| repo.edit(LEDGER, |text| text.replacen("id = \"RUN-1\"", "id = \"RUN-9\"", 1)),
            |repo| repo.edit(LEDGER, |text| text.replacen("::audit_detects_two_permits_for_one_thread", "::gone", 1)),
            |repo| repo.edit(LEDGER, |text| text.replacen("a_removed_id_never_resolves_again", "a_proof_that_is_gone", 1)),
            |repo| repo.edit(LEDGER, |text| text.replacen("WaitRace:OneOutcome", "WaitRace:Nothing", 1)),
            |repo| repo.edit(LEDGER, |text| text.replacen("audit = \"audit_runs\"", "audit = \"audit_nothing\"", 1)),
            |repo| repo.edit("crates/kome/src/error.rs", |text| text.replacen("=> \"MEM-3\"", "=> \"MEM-4\"", 1)),
            |repo| repo.edit("crates/kome/src/proofs.rs", |text| text.replacen("#[kani::proof]\n", "", 1)),
            |repo| repo.edit(PROOFS_TSV, |text| text.replace("instant_add_never_wraps\t-\t", "instant_add_never_overflows\t-\t")),
            |repo| repo.edit("crates/kome/src/proofs.rs", |text| text.replace("#[kani::unwind(4)]", "#[kani::unwind(9)]")),
            |repo| repo.edit(PROOFS_TSV, |text| text.replace("an_exhausted_slot_is_retired\t3\t小", "an_exhausted_slot_is_retired\t3\t \n# 小")),
            |repo| repo.edit(PROOFS_TSV, |text| text.replace("an_exhausted_slot_is_retired\t3\t小さな上限での証明。前提: ", "an_exhausted_slot_is_retired\t3\t")),
            |repo| repo.edit(LEDGER, |text| text.replace("proved = \"時刻の加算", "remark = \"時刻の加算")),
            |repo| repo.edit(LEDGER, |text| text.replace("proved = \"表を使う小さな上限での証明。前提: ", "proved = \"全ての値について示す。")),
            |repo| repo.edit(LEDGER, |text| text.replace("tied = \"受理する遷移の表 IoTable は", "tied = \"受理する遷移の表は")),
            |repo| repo.edit(LEDGER, |text| text.replace("tested = \"同じ資源を待つ待機を", "remark = \"同じ資源を待つ待機を")),
            |repo| repo.edit(LEDGER, |text| text.replacen("id = \"ERR-1\"", "id = \"ERR-1\"\nmodelled = \"誤りの全ての組\"", 1)),
            |repo| repo.remove(PROOFS_TSV),
        ],
    },
    Rule {
        id: "tla-listed",
        about: "TLA+ のモデルは全て実行され、実装から生成した表を使い、誤りの変種で反例が出る",
        check: tla_listed,
        keeps: &[],
        breaks: &[
            |repo| repo.edit(EXPECT, |text| text.replace("IoLifecycleDuplicate.cfg\tIoLifecycle\tSettlesOnce\n", "")),
            |repo| repo.edit("tla/IoLifecycle.tla", |text| text.replace("EXTENDS IoTable, ", "EXTENDS ")),
            |repo| repo.edit(EXPECT, |text| text.lines().filter(|line| line.ends_with("\tok") || line.starts_with("IoLifecycle")).map(|line| format!("{line}\n")).collect()),
            |repo| repo.append("tla/WaitRace.tla", "WaitDecide == <<>>"),
            |repo| repo.edit("tla/ProcessExit.tla", |text| text.replace("EXTENDS ExitTable, ", "EXTENDS ")),
            |repo| repo.append("tla/ProcessExit.tla", "ExitFinish == <<>>"),
            |repo| repo.edit(EXPECT, |text| text.replace("ProcessExitKeepHandles.cfg\tProcessExit\tReleasedAtExit\n", "")),
            |repo| repo.edit(EXPECT, |text| text.replace("RunPermitsLifo.cfg\tRunPermits\tNoOvertake\n", "")),
            |repo| repo.edit(EXPECT, |text| text.replace("MemBarrierFreeAtOnce.cfg\tMemBarrier\tNoFreeInUse\n", "")),
            |repo| repo.edit(EXPECT, |text| text.replace("ObjectLifeReclaimPinned.cfg\tObjectLife\tNoReclaimInUse\n", "")),
        ],
    },
    Rule {
        id: "operations-covered",
        about: "Kernel の操作は全て Input にあり、決定的シミュレーションが呼ぶ",
        check: operations_covered,
        keeps: &[],
        breaks: &[
            |repo| repo.append(KERNEL_RS, FRESH_OPERATION),
            |repo| repo.edit("crates/kome-testkit/src/sim.rs", |text| text.replace("snapshot.restore(", "snapshot.instance_of(")),
        ],
    },
    Rule {
        id: "quiet-operations",
        about: "確保しないと約束した操作は、文書・確保を数える検査・決定的シミュレーションで同じ一覧になる",
        check: quiet_operations,
        keeps: &[],
        breaks: &[
            |repo| repo.edit(SIM_RS, |text| text.replace("self.quiet(\"exit_process\", |k| k.exit_process(", "self.loud(\"exit_process\", |k| k.exit_process(")),
            |repo| repo.edit(SIM_RS, |text| text.replace("self.loud(\"create_thread\", |k| k.create_thread(", "self.quiet(\"create_thread\", |k| k.create_thread(")),
            |repo| repo.edit(MEMORY_MD, |text| text.replace("`signal`、`interrupt_wait`、`advance`", "`signal`、`interrupt_wait`")),
            |repo| repo.edit(MEMORY_MD, |text| text.replace("| `arm_timer` | 期限の列 |", "| `arm_timer`、`advance` | 期限の列 |")),
            |repo| repo.append(KERNEL_RS, FRESH_OPERATION),
            |repo| repo.edit("checks/noalloc/tests/noalloc.rs", |text| text.replace("assert_eq!(count(), before, \"seed", "assert!(count() >= before, \"seed")),
            |repo| repo.edit(NOALLOC_LIB, |text| text.replacen(COUNTED_ALLOC, "", 1)),
        ],
    },
    Rule {
        id: "alloc-failure-sweep",
        about: "変える範囲を照合する全ての操作 (FRAMES) と、メモリの操作、写しと復元で、確保の失敗を前から順に起こし、Exhausted(HostMemory) を返して何も変えないことを確かめる (自前レビュー 538391c §T1)",
        check: alloc_failure_sweep,
        keeps: &[
            Keep { path: FAILING_RS, needle: "        fail_after(allowed);\n        let result = op(&mut w);\n        let failed = stop_failing();\n", why: "操作の間だけ確保を失敗させる", broken: "        let result = op(&mut w);\n        let failed = stop_failing();\n" },
            Keep { path: FAILING_RS, needle: "            Err(Error::Exhausted(Resource::HostMemory)) if !same => {", why: "確保の失敗を返した呼び出しが状態を変えていないことを、写しと比べる", broken: "            Err(Error::Exhausted(Resource::HostMemory)) if false => {" },
            Keep { path: FAILING_RS, needle: "        if let Err(violation) = w.k.audit() {", why: "確保の失敗の後に監査が通る", broken: "        if let Err(violation) = Ok::<(), ()>(()) {" },
            Keep { path: FAILING_RS, needle: "            Alloc::Never if injected > 0 =>", why: "確保しないと分けた操作が確保したら落ちる", broken: "            Alloc::Never if false =>" },
            Keep { path: FAILING_RS, needle: "fn the_allocator_fails_exactly_after_the_allowed_count() {", why: "失敗させるアロケータが、許した回数の後の確保と再確保を失敗させることを確かめる", broken: "fn allocator() {" },
        ],
        breaks: &[
            |repo| repo.edit(FAILING_RS, |text| text.replace("    (\"cancel_io\", Alloc::Never, |w| w.k.cancel_io(w.issued).map(|_| ())),\n", "")),
            |repo| repo.edit(FAILING_RS, |text| text.replace("    (\"snapshot\", ", "    (\"copy\", ")),
            |repo| repo.edit(FRAME_RS, |text| text.replace("    Frame { op: \"wait\",", "    Frame { op: \"wait\", changes: &[] },\n    Frame { op: \"wait_more\",")),
        ],
    },
    Rule {
        id: "sim-bounds",
        about: "決定的シミュレーションが、操作のたびに割り当てと上限が効いていること (保持の種類数に運んでいる資源を数える、状態全体の量が上限以下) をモデルから数えて確かめ、その縛りに届く (自前レビュー 538391c §T2)",
        check: |_, _| {},
        keeps: &[
            Keep { path: SIM_RS, needle: "        self.check_bounds(&bounded)?;\n", why: "操作のたびに割り当てと上限を確かめる", broken: "" },
            Keep { path: SIM_RS, needle: "        let bounded = self.bounded()?;\n", why: "操作の前の量と比べる (下げた割り当ての下で増やしていない)", broken: "        let bounded = BTreeMap::new();\n" },
            Keep { path: SIM_RS, needle: ".filter(|(parcel, sender)| *sender == process && kind(parcel)).count()", why: "送り手の保持の種類数に、運ばれている資源を数える (S2)", broken: ".filter(|(parcel, sender)| false && kind(parcel)).count()" },
            Keep { path: SIM_RS, needle: "            if used > bound && *used > had {", why: "割り当てを超えて増やしたら落ちる", broken: "            if false && *used > had {" },
            Keep { path: SIM_RS, needle: "            if used > limit {", why: "状態全体の量が上限を超えたら落ちる", broken: "            if false {" },
            Keep { path: SIM_TESTS_RS, needle: "    let all = [\"bound:channel-bytes-full\", \"bound:holdings-carried\", \"bound:holdings-full\"];", why: "縛りに届くことを確かめる (届かなければ検査が空回りする)", broken: "    let all = [\"bound:holdings-full\"];" },
        ],
        breaks: &[],
    },
    Rule {
        id: "capacity-audited",
        about: "確保なしで追加する入れ物は、容量を誰が確保するかが表にあり、検査が容量を確かめる",
        check: capacity_audited,
        keeps: &[],
        breaks: &[
            |repo| repo.edit(CAPACITY, |text| text.lines().filter(|line| !line.starts_with("running\t")).map(|line| format!("{line}\n")).collect()),
            |repo| repo.edit("crates/kome/src/audit.rs", |text| text.replace("\"実行待ちの列が、スレッドの数ぶんの容量を持っていない\"", "\"実行待ちの列が短い\"")),
            |repo| repo.append(KERNEL_RS, "fn late(kernel: &mut Kernel, entry: DueEntry) -> bool { kernel.due.push_within(entry).is_ok() }"),
            |repo| repo.edit("crates/kome/src/mem.rs", |text| text.replace("owner.space.limbo.reserve(", "owner.space.maps.reserve(")),
            |repo| repo.append(CAPACITY, "waiters\twait\tsignal\t同じ操作"),
            |repo| repo.edit(CAPACITY, |text| text.lines().filter(|line| !line.starts_with("bytes\t")).map(|line| format!("{line}\n")).collect()),
        ],
    },
    Rule {
        id: "rustdoc-clean",
        about: "CI が rustdoc を警告なしで作る。公開の説明が非公開の項目や無い項目へ繋ぐと、利用者の読む文書で繋ぎ先が消える (v1 前の自前レビュー: 9 か所あった)",
        check: |_, _| {},
        keeps: &[
            Keep { path: CI, needle: "        run: RUSTDOCFLAGS=\"-D warnings\" cargo doc --workspace --no-deps --locked\n", why: "rustdoc の警告で CI を落とす", broken: "" },
        ],
        breaks: &[],
    },
    Rule {
        id: "reference-independent",
        about: "参照モデルとの比較 (protect の境界と最終個数、運ばれる保持の数、期限を一つずつ処理する列) は、kome の名前を一つも使わないモデルから期待値を作る。製品の更新の手順と同じ誤りを検査の側が共有しない (レビュー 3c0c986 §2)",
        check: reference_independent,
        keeps: &[
            Keep { path: REFERENCE_RS, needle: "\nmod reference_models;\n", why: "比較はモデルの module から期待値を作る", broken: "\n" },
            Keep { path: REFERENCE_RS, needle: "fn protect_matches_a_model_of_page_labels_and_boundaries() {", why: "権限の変更の後の境界と最終個数を、頁の札と境界の印のモデルと比べる", broken: "fn protect() {" },
            Keep { path: REFERENCE_RS, needle: "fn carried_holds_match_a_model_that_tracks_them_apart() {", why: "運ばれる保持の数を、別に追跡するモデルと比べる", broken: "fn carried() {" },
            Keep { path: REFERENCE_RS, needle: "fn deadlines_match_a_model_that_fires_one_at_a_time() {", why: "期限を、一つずつ処理するモデルと比べる", broken: "fn deadlines() {" },
            Keep { path: REFERENCE_RS, needle: "assert_eq!(read_back(&k, p, &backings, base), expected, \"{shown}\");", why: "変更の後の配置を、モデルの答えと比べる (読み戻しどうしで比べない)", broken: "assert_eq!(read_back(&k, p, &backings, base), read_back(&k, p, &backings, base), \"{shown}\");" },
            Keep { path: REFERENCE_RS, needle: "assert_eq!(held, model.held(who, at), \"{shown}: プロセス {who} の資源 {at} の保持\");", why: "保持の数を kome に問い合わせた値でなく、モデルの数と比べる", broken: "assert_eq!(held, held, \"{shown}: プロセス {who} の資源 {at} の保持\");" },
            Keep { path: REFERENCE_RS, needle: "assert_eq!(woke, model.take_woken(), \"{shown}: 起きた順\");", why: "起きた順を、一つずつ処理するモデルの順と比べる", broken: "let _ = model.take_woken();" },
        ],
        breaks: &[
            |repo| repo.append(REFERENCE_MODELS_RS, "pub fn judged(k: &kome::Kernel) -> u64 { k.now().nanos() }"),
            |repo| repo.edit(REFERENCE_MODELS_RS, |text| text.replacen("use std::collections::VecDeque;", "use std::collections::VecDeque;\nuse kome::Prot;", 1)),
            |repo| repo.remove(REFERENCE_MODELS_RS),
        ],
    },
    Rule {
        id: "independent-model",
        about: "独立したモデルは kome の判定を呼ばず (借りるのは実体の ID だけ)、決定的シミュレーションが見え方と項目のまとまりをモデルと比べる",
        check: independent_model,
        keeps: &[
            Keep { path: SIM_RS, needle: "let expected = model.expect(page, within, touch);", why: "決定的シミュレーションが、メモリの見え方をモデルの判定 (Pages::expect) と比べていない", broken: "let expected = actual;" },
        ],
        breaks: &[
            |repo| repo.edit(PAGES_RS, |text| text.replace("use kome::BackingId;", "use kome::{BackingId, Prot};")),
            |repo| repo.append(PAGES_RS, "fn judged(prot: kome::Prot) -> bool { prot.allows(kome::Access::Write) }"),
            |repo| repo.edit(SIM_RS, |text| text.replace("self.check_merged(process, first, count)?;", "")),
            |repo| repo.edit(SIM_RS, |text| text.replace("&& model.continues(page, PAGE)", "&& false")),
        ],
    },
    Rule {
        id: "driven-exits",
        about: "終了の通知は kome が数を決める資源として作る。外から数を変えられる資源 (driven: false) を作るのは Object::guest だけで、それを呼ぶのは create_object だけ",
        check: driven_exits,
        keeps: &[
        ],
        breaks: &[
            |repo| repo.edit("crates/kome/src/thread.rs", |text| text.replace("self.objects.insert_reserved(Object::driven(false))?", "self.objects.insert_reserved(Object::guest(SignalSpec::new(SignalMode::Keep, 1)))?")),
            |repo| repo.edit("crates/kome/src/process.rs", |text| text.replace("Object::driven(false)", "Object::guest(SignalSpec::new(SignalMode::Keep, 1))")),
            |repo| repo.append(OBJECT_RS, "impl Object {\n    pub(crate) const fn exit() -> Object {\n        Object { mode: SignalMode::Keep, count: 0, max: 1, handles: 0, pins: 1, driven: false, waiters: List::new() }\n    }\n}"),
            |repo| repo.append(OBJECT_RS, "fn quiet() -> Object {\n    Object { driven: false, ..Object::driven(false) }\n}"),
        ],
    },
    Rule {
        id: "channel-model",
        about: "通信路のモデルは kome を使わず、決定的シミュレーションが結果・中身・通知をモデルと比べる。通知の数を変えられるのは通信路だけ",
        check: channel_model,
        keeps: &[
            Keep { path: TIMER_RS, needle: "self.can_notify(", why: NOTIFY_CHECKED, broken: "self.can_pin(" },
            Keep { path: IO_RS, needle: "self.can_notify(", why: NOTIFY_CHECKED, broken: "self.can_pin(" },
            Keep { path: SIM_RS, needle: "if got != put {", why: "送信の結果をモデルと比べる", broken: "if false {" },
            Keep { path: SIM_RS, needle: "if filled != want.as_slice() || parcel != carried.map(|(parcel, _)| parcel) {", why: "受け取ったバイト列と資源をモデルと比べる", broken: "if parcel != carried.map(|(parcel, _)| parcel) {" },
            Keep { path: SIM_RS, needle: "if levels != (Ok(u64::from(pipe.readable())), Ok(u64::from(pipe.writable()))) {", why: "読める・書けるの通知をモデルと比べる", broken: "if false {" },
            Keep { path: SIM_RS, needle: "if queued != Ok(wide(pipe.queued())?) || self.k.observe().next_message_len(*channel) != Ok(next) {", why: "中身の量と次の長さをモデルと比べる", broken: "if false {" },
            Keep { path: SIM_RS, needle: "if let Some(low) = chosen.iter().find(|target| self.level(**target) == Some(false)) {", why: "確定した待機の対象が、モデルで成立していたことを確かめる (最後の状態ではなく結果を見る)", broken: "if let Some(low) = None::<&ObjectId> {" },
            Keep { path: SIM_RS, needle: "        self.check_waits()?;\n", why: "操作のたびに、成立している待機が残っていないことを確かめる", broken: "" },
            Keep { path: SIM_RS, needle: "            if self.k.observe().signal_count(*object) != Ok(1) {", why: "回収した通信路の残った通知が終端の状態 (1) であることを比べる", broken: "            if false {" },
        ],
        breaks: &[
            |repo| repo.append(PIPES_RS, "fn sized(spec: kome::ChannelSpec) -> kome::ChannelSpec { spec }"),
            |repo| repo.edit(OBJECT_RS, |text| text.replacen("        if entry.driven {\n            return Err(Error::Refused(Refusal::DrivenObject));\n        }\n", "", 1)),
            |repo| repo.append(KERNEL_RS, "fn forced(kernel: &mut Kernel, object: crate::id::ObjectId) {\n    if let Some(entry) = kernel.objects.get_mut(object) {\n        entry.driven = false;\n    }\n}"),
        ],
    },
    Rule {
        id: "channel-footprint",
        about: "通信路の上限と割り当ては、中身のバイトだけでなくメッセージ一通ごとの記録も数える (レビュー 538391c §S1)",
        check: channel_footprint,
        keeps: &[
            Keep { path: IPC_RS, needle: "let records = u64::from(count).checked_mul(ChannelSpec::FRAME_BYTES)?;", why: "メッセージの列の記憶域に、数の上限ぶんの記録を足す", broken: "let records = 0u64;" },
            Keep { path: IPC_RS, needle: "const _: () = assert!(core::mem::size_of::<Frame>() == 48 && ChannelSpec::FRAME_BYTES == 48);", why: "数える記録の大きさが、実際の記録の型の大きさと一致する", broken: "" },
            Keep { path: AUDIT_RS, needle: "ensure(channel.footprint == channel.capacity.saturating_add(records), Invariant::ChannelKept,", why: "監査が、通信路の記憶域を中身と記録から数え直す", broken: "ensure(true, Invariant::ChannelKept," },
            Keep { path: TESTS_RS, needle: "fn the_frame_records_of_a_channel_count_against_its_limits() {", why: "長さ 0 のメッセージの列が、割り当て 0 のプロセスで作れない", broken: "fn frame_records() {" },
            Keep { path: "crates/kome/src/proofs.rs", needle: "    assert!(spec.sizes().is_some() == if framed { count != 0 && fits } else { bytes != 0 });", why: "Kani の証明が、中身と記録の合計が u64 に収まらない形を作れないことを前提に含める (含めないと証明が落ちる。2026-12-03 の CI)", broken: "    assert!(spec.sizes().is_some() == if framed { count != 0 } else { bytes != 0 });" },
        ],
        breaks: &[
            |repo| repo.edit(IPC_RS, |text| text.replacen(".checked_add(footprint)", ".checked_add(capacity)", 1)),
            |repo| repo.edit(IPC_RS, |text| text.replace("let charged = before.checked_add(footprint)", "let charged = before.checked_add(capacity)")),
            |repo| repo.edit(AUDIT_RS, |text| text.replace("bytes.saturating_add(channel.footprint)", "bytes.saturating_add(channel.capacity)")),
        ],
    },
    Rule {
        id: "carried-holdings",
        about: "通信路が運んでいる資源は、届くか捨てられるまで送ったプロセスの保持の上限に数える (自前レビュー 538391c §S2)",
        check: carried_holdings,
        keeps: &[
            Keep { path: PROCESS_RS, needle: ROOM_FOR_NEW, why: "新しい種類を入れる場所の検査が、運ばれている数を足した量で比べる", broken: "        let before = 0;\n        ceiling.admit(before, before.saturating_add(1), Resource::Holdings)?;\n" },
            Keep { path: IPC_RS, needle: "            let frame = Frame { len: take, carried: parcel.map(|parcel| Carried { parcel, sender: process }) };", why: "運ぶ記録が送ったプロセスを持つ (届いたときに、その数を減らす)", broken: "            let frame = Frame { len: take, carried: None };" },
            Keep { path: IPC_RS, needle: "        self.parcel_landed(carried)?;\n        match carried.parcel {", why: "捨てた中身も、送ったプロセスの運ばれている数から外す", broken: "        match carried.parcel {" },
            Keep { path: AUDIT_RS, needle: "process.objects.carried() == objects && process.backings.carried() == backings,", why: "監査が、運ばれている数を通信路の中身から数え直す", broken: "true," },
            Keep { path: TESTS_RS, needle: "fn a_carried_resource_counts_against_the_holdings_of_its_sender() {", why: "保持の割り当て 4 のプロセスが、通信路に 4 つより多くの資源を置けない", broken: "fn carried_resource() {" },
        ],
        breaks: &[
            |repo| repo.edit(IPC_RS, |text| text.replace("owner.objects.depart(object)", "owner.objects.sub(object)")),
            |repo| repo.edit(IPC_RS, |text| text.replace("owner.backings.depart(backing)", "owner.backings.sub(backing)")),
            |repo| repo.edit(PROCESS_RS, |text| text.replace(ROOM_FOR_NEW, "        let before = wide(self.list.len());\n        ceiling.admit(before, before.saturating_add(1), Resource::Holdings)?;\n")),
            |repo| repo.edit(IPC_RS, |text| text.replace("                owner.objects.can_depart(object, ceiling)", "                owner.objects.require(object)")),
        ],
    },
    Rule {
        id: "due-heap",
        about: "期限の列はヒープで、持ち主が位置を覚える。どの待機も起こさないタイマの過ぎた周期は、位相や周期が違っても、起きる待機のありうる最初の期限の手前までまとめて進める。列の項目をその場で書き換えるのは coast_all だけで、最後に列の全体を並べ直す (自前レビュー 538391c §P1 §S4、レビュー 3d324ba §4、自前レビュー e1d5472 §P1)",
        check: due_heap,
        keeps: &[
            Keep { path: "tla/Timers.tla", needle: "                        ELSE at + per[who]\n", why: "TLA+ の Timers は、次回を期限の時刻から数え、期限を一つずつ処理する (まとめて進める実装の独立した基準)", broken: "                        ELSE base.clock + per[who]\n" },
            Keep { path: CONFORM_RS, needle: "        assert_eq!(split, whole, \"advance を区切ると結果が変わった: {path:?}\");", why: "タイマのモデルとの突き合わせは、仕事の目安が 1 の Kernel と既定の Kernel の両方で同じ結果になることを確かめる", broken: "" },
            Keep { path: EXPECT, needle: "TimersSkipPeriods.cfg\tTimers\tCountExact", why: "遅れた周期を間引く誤りの変種で反例が出ることを確かめる", broken: "" },
            Keep { path: AUDIT_RS, needle: "ensure(booking.is_some_and(|booking| booking.place == place), Invariant::TimeOrder,", why: "監査が、持ち主の覚えている位置と列の実際の位置を突き合わせる", broken: "ensure(true, Invariant::TimeOrder," },
            Keep { path: TIMER_RS, needle: "            if let Some(Coasted { work, periods, at }) = self.coast(entry, to)? {", why: "advance が、期限を一つ取り出す前に、どの待機も起こさないタイマをまとめて進める (過ぎた周期の数に比例する手数を掛けない)", broken: "            if let Some(Coasted { work, periods, at }) = None::<Coasted> {" },
            Keep { path: TIMER_RS, needle: "        Ok(object.count() != 0 || object.waiters.is_empty())", why: "まとめて進めてよいのは、通知がどの待機も起こさないタイマだけ (数が 0 で待つスレッドのいる資源への通知は、一つずつ処理して待機を起こす)", broken: "        Ok(object.count() != 0 || !object.waiters.is_empty())" },
            Keep { path: TIMER_RS, needle: "            Some(stop) => Bound::Before(stop.at),", why: "まとめて足す周期は、起きる待機のありうる最初の期限の時刻より前まで (その時刻の周期は、その期限の後に登録し直した期限として来る)", broken: "            Some(stop) => Bound::UpTo(stop.at)," },
            Keep { path: TIMER_RS, needle: "            return self.coast_head(first, head, Bound::Before(second.at)).map(Some);", why: "先頭だけを進めるときも、次の期限の時刻より前まで", broken: "            return self.coast_head(first, head, Bound::UpTo(second.at)).map(Some);" },
            Keep { path: TIMER_RS, needle: "        due.tail_mut(split).sort_unstable_by_key(|entry| coast_key(timers, limit, *entry));", why: "次回の登録順を、一周期ずつ処理したときに最後の周期を処理する順にする (同じ時刻に重なる期限の順序が変わると、後の起床の順序が変わる)", broken: "        due.tail_mut(split).sort_unstable_by_key(|entry| entry.seq);" },
            Keep { path: TIMER_RS, needle: "        (Some(period), Some((extra, last))) if extra != 0 => (last, true, Reverse(period.get().nanos()), Reverse(entry.at), entry.seq),", why: "並べ替えの鍵: 最後の周期の時刻、登録し直した期限か、周期の長い順、初めの期限の遅い順、元の登録順。追加の周期が無い周期タイマは登録し直していないので、元の登録順だけで並ぶ (自前レビュー 282563c §R3-2: この区別を消すと TLA+ Timers の突き合わせが食い違う)", broken: "        (Some(period), Some((_, last))) => (last, true, Reverse(period.get().nanos()), Reverse(entry.at), entry.seq)," },
            Keep { path: TIMER_RS, needle: "        let work = len.saturating_sub(split).saturating_add(len / COAST_SCAN);", why: "列の全体を見た仕事を advance の目安に数える (数えないと、一度の呼び出しの仕事が区切られない)", broken: "        let work = len.saturating_sub(split);" },
            Keep { path: TESTS_RS, needle: "fn coasting_matches_one_deadline_at_a_time_in_any_small_world() {", why: "まとめて進めた結果が、まとめない経路だけを通る一つずつの処理と同じになる (全数と乱数)", broken: "fn coasting_matches() {" },
            Keep { path: TESTS_RS, needle: "    if !at_once {\n        while let Some(next) = k.next_deadline().filter(|next| *next <= to) {\n            assert!(!ok!(k, k.advance(next)).more());\n        }\n    }", why: "差分試験の基準は、期限の時刻そのものへ一つずつ進める (進める先に周期の残りが無いので、まとめて進める経路を通らず、独立した基準になる)", broken: "    if !at_once {\n        assert!(!ok!(k, k.advance(to)).more());\n    }" },
            Keep { path: TESTS_RS, needle: "fn coasted_timers_meet_at_an_instant_in_the_order_of_their_last_periods() {", why: "同じ時刻に重なる次回の期限の順序を、手で数えた順と比べる", broken: "fn coasted_order() {" },
            Keep { path: TESTS_RS, needle: "fn a_timer_coasts_only_while_its_notice_wakes_no_one() {", why: "待つスレッドのいる数 0 の資源への通知は一つずつ処理し、いなくなればまとめて足す", broken: "fn a_timer_coasts() {" },
            Keep { path: TESTS_RS, needle: "fn out_of_phase_timers_catch_up_in_one_step() {", why: "位相のずれたタイマが並んでも、取り出す数が過ぎた周期の数によらない", broken: "fn out_of_phase() {" },
            Keep { path: TESTS_RS, needle: "fn timers_sharing_an_instant_and_a_period_catch_up_as_one_period_at_a_time() {", why: "同じ時刻・同じ周期のタイマの追いつきが、一周期ずつの処理と同じ結果になる", broken: "fn timers_shared() {" },
            Keep { path: TESTS_RS, needle: "fn timers_sharing_a_period_catch_up_in_one_step() {", why: "同じ周期のタイマが並んでも、遠い時刻へ一度の取り出しで追いつく", broken: "fn timers_one_step() {" },
            Keep { path: TESTS_RS, needle: "fn catching_up_many_periods_matches_one_period_at_a_time() {", why: "まとめた処理が一周期ずつの処理と同じ結果になる", broken: "fn catching_up() {" },
            Keep { path: TESTS_RS, needle: "fn the_deadline_heap_keeps_every_booking_at_its_place() {", why: "出し入れを混ぜても、ヒープの順序と位置の記録が保たれる", broken: "fn heap() {" },
            Keep { path: BENCH_RS, needle: "\"位相のずれた周期タイマ 2 つを百万周期先まで一度に進める\"", why: "位相のずれた周期タイマの追いつきの手数を測り、過ぎた周期の数に比例する退行を判定で捕まえる", broken: "\"位相のずれた周期タイマを進める\"" },
        ],
        breaks: &[
            |repo| repo.edit(TIMER_RS, |text| text.replace("if self.due_pop()? != Some(entry) {", "if self.due.remove(0) != Some(entry) {")),
            |repo| repo.append(TIMER_RS, "fn late(kernel: &mut Kernel, at: usize, entry: DueEntry) { let _ = kernel.due.insert(at, entry, Invariant::TimeOrder); }"),
            |repo| repo.append(WAIT_RS, "fn gone(kernel: &mut Kernel, thread: ThreadId) { let _ = kernel.due.remove_first(|entry| entry.what == Due::Wait(thread)); }"),
            |repo| repo.append(WAIT_RS, "fn flip(kernel: &mut Kernel) { let _ = kernel.due.swap(0, 1); }"),
            |repo| repo.append(TIMER_RS, "fn cut(kernel: &mut Kernel) { kernel.due.truncate(0); }"),
            |repo| repo.edit(TIMER_RS, |text| text.replace(DUE_REBUILD, "")),
            |repo| repo.edit(TIMER_RS, |text| text.replace("        self.due.truncate(kept);\n        self.due_rebuild()?;\n", "        self.due_rebuild()?;\n        self.due.truncate(kept);\n")),
        ],
    },
    Rule {
        id: "mutants-test-modules",
        about: "試験のモジュールは `#[cfg(test)]` を単独で持つ。cargo-mutants は `cfg(all(test, ..))` の項目を試験と見分けず、試験の補助関数まで変異させて生き残りに数える (自前レビュー 282563c §R4-1)",
        check: mutants_test_modules,
        keeps: &[],
        breaks: &[
            |repo| repo.edit(HOST_RS, |text| text.replace("#[cfg(test)]\n#[cfg(not(any(loom, shuttle)))]\nmod tests;", "#[cfg(all(test, not(any(loom, shuttle))))]\nmod tests;")),
            |repo| repo.append(KERNEL_RS, "#[cfg(any(test, kani))]\nfn helper() {}"),
        ],
    },
    Rule {
        id: "mutants-cfg-only",
        about: "変異試験は、検証器だけがコンパイルする関数 (cfg(kani)・cfg(flux_broken)・cfg(verus_broken)) と、docs/mutants-equivalent.tsv に理由と両方の道を通す試験を書いた結果を変えない変異だけを外す。.cargo/mutants.toml の exclude_re は、そのどちらかとちょうど対応する (自前レビュー 282563c の週次の変異試験)",
        check: mutants_cfg_only,
        keeps: &[],
        breaks: &[
            |repo| repo.edit(MUTANTS_TOML, |text| text.replace("    'CodePages::of ',\n", "")),
            |repo| repo.edit(MUTANTS_TOML, |text| text.replace("    'flux_broken_',\n", "    'flux_broken_',\n    'Kernel::protect',\n")),
            |repo| repo.edit(MUTANTS_TOML, |text| text.replace("    'verus_broken_',\n", "    'verus.*',\n")),
            |repo| repo.edit(MUTANTS_TOML, |text| text.replace("    'replace <= with > in Queue<T>::close_gap',\n", "    'replace <= with > in Queue<T>::close_gap',\n    'replace > with >= in Kernel::protect',\n")),
            |repo| repo.edit(MUTANTS_EQUIVALENT, |text| text.replace("\ta_queue_closes_gaps_and_removes_across_windows_and_the_wrap\n", "\tno_such_test\n")),
            |repo| repo.edit(MUTANTS_EQUIVALENT, |text| text.replacen("replace <= with > in rotate_one_left\t", "replace <= with > in rotate_one_up\t", 1)),
            |repo| repo.append(OBJECT_RS, "impl Kernel {\n    #[cfg(kani)]\n    pub(crate) fn any_object(&self) -> usize {\n        self.objects.len()\n    }\n}"),
        ],
    },
    Rule {
        id: "mapping-count-planned",
        about: "マッピングの割り当ては、変更が残す数で判定する。権限の変更は計画 (plan_protect) で数えた数で判定し、確定の結合は計画が数えた組 (範囲の直後の項目との組) までで止める。試験が、計画の数と確定の後の数を比べる (自前レビュー 282563c §R2-1)",
        check: |_, _| {},
        keeps: &[
            Keep { path: MEM_RS, needle: "            if beyond.is_some_and(|beyond| next.start > beyond) {\n                break;", why: "確定の結合は、範囲の直後の番地から始まる項目との組までで止める (その先の続いた項目までまとめると、残る数が判定に使った数より少なくなる)", broken: "            if current.start > last {\n                break;" },
            Keep { path: MEM_RS, needle: "        let plan = match self.plan_protect(process, range, prot)? {", why: "protect は計画の数で割り当てを判定し、計画の値だけで確定する", broken: "        let plan = match self.plan_protect(process, range, Prot::NONE)? {" },
            Keep { path: MEM_RS, needle: "        let extra = ProtectPlan::splits(middle.as_ref(), right.as_ref());\n        // 計画は `self` を借りたまま作った。確定までに変わったものは無く、前の数と世代はそのまま読める。\n        let generation = self.next_generation_within(process, count)?;", why: "権限の変更の割り当ては、計画の前後の数で判定する", broken: "        let extra = ProtectPlan::splits(middle.as_ref(), right.as_ref());\n        // 計画は `self` を借りたまま作った。確定までに変わったものは無く、前の数と世代はそのまま読める。\n        let generation = self.next_generation_within(process, 0)?;" },
            Keep { path: MEM_RS, needle: "        let plan = self.plan_privatize(process, range, backing, offset)?;\n        let generation = self.next_generation_within(process, plan.count)?;", why: "書き込み時の複製の差し替えの割り当ては、計画が数えた差し替えの後の数で判定する (tla/Mappings.tla の変種 PrivatizeNoSplit)", broken: "        let plan = self.plan_privatize(process, range, backing, offset)?;\n        let generation = self.next_generation_within(process, plan.count.saturating_sub(usize::from(plan.split)))?;" },
            Keep { path: BACKEND_RS, needle: "    kernel.prepare_privatize(process, range, backing, offset).map_err(PrivatizeError::Kernel)?;\n", why: "内容を写す前に差し替えを準備する (割り当ても席も先に確かめ、拒まれる差し替えのために新しい実体へ書かない)", broken: "" },
            Keep { path: MEM_RS, needle: "        self.ceiling(process, Metered::Mappings).admit(wide(space.maps.len()), wide(count), Resource::Mappings)?;\n        space.generation.checked_add(1)", why: "割り当ては、変更の前の数と後の数で判定する", broken: "        self.ceiling(process, Metered::Mappings).admit(wide(space.maps.len()), wide(space.maps.len()), Resource::Mappings)?;\n        space.generation.checked_add(1)" },
            Keep { path: MEM_RS, needle: "        let count = space.maps.len().saturating_add(usize::from(split));", why: "外す変更で増えるのは、一つのマッピングの内側を外して分けるときだけ (そのとき外れる項目は無い)", broken: "        let count = space.maps.len();" },
            Keep { path: TESTS_RS, needle: "fn the_mapping_quota_is_judged_by_the_count_the_change_leaves() {", why: "乱数と手で選んだ取り合わせの変更について、割り当ての境目で受け付けと拒否を確かめ、計画の数と残った数を比べる", broken: "fn the_mapping_quota() {" },
            Keep { path: TESTS_RS, needle: "                assert_eq!(planned, after, ", why: "計画の数と、確定の後に残った数が一致する", broken: "                assert_eq!(planned, planned, " },
            Keep { path: SIM_RS, needle: "                    self.check_untouched_beyond(process, first, count, &starts_before)?;", why: "決定的シミュレーションが、権限の変更のたびに範囲の外の項目の境目が動いていないことを確かめる (自前レビュー 282563c §R3-1: §R2-1 を戻してもシミュレーションは気づかなかった)", broken: "                    let _ = &starts_before;" },
            Keep { path: SIM_RS, needle: "        if kept != now {\n            return Err(", why: "範囲の外の境目が一つでも変われば誤りとする", broken: "        if kept.len() > now.len() + 9 {\n            return Err(" },
            Keep { path: SIM_RS, needle: "                    Some(Page::Backed { backing, offset, prot }) if byte & 8 != 0 => (Some((backing, offset.saturating_add(PAGE))), prot),", why: "生成器が、すぐ前のページの続きを別の項目として置き、分かれたまま続いている組を作る (範囲の外をまとめない確かめが効く形)", broken: "                    Some(Page::Backed { backing, offset: _, prot: _ }) if byte & 8 != 0 => (Some((backing, 0)), Perm::NONE)," },
            Keep { path: "crates/kome-testkit/tests/sim.rs", needle: "\"mem:write-broke\", \"mem:untouched-beyond\"]", why: "範囲の外に分かれたまま続いている組が残る形へ、生成器が届く", broken: "\"mem:write-broke\"]" },
        ],
        breaks: &[],
    },
    Rule {
        id: "unset-targets",
        about: "「すべて」の待機は、数が 0 の対象の数を持ち、通知のたびに対象を全て見直さない。資源の数は Object の外から書けず、書くのは Kernel::set_count だけで、数が 0 と 0 でないの間を移ったときに待機列をたどって直す。資源が数える「すべて」の待機の数を書くのは、待機の登録と取り外し、保存を読み込んだときの数え直し (Kernel::recount) だけ (自前レビュー e1d5472 §P2)",
        check: unset_targets,
        keeps: &[
            Keep { path: OBJECT_RS, needle: "    count: u64,\n", why: "資源の数のフィールドは Object の外から見えない (書き換えを set_count に限る)", broken: "    pub(crate) count: u64,\n" },
            Keep { path: OBJECT_RS, needle: "        if moved && entry.all_waiters != 0 {\n            return self.recount_unset(object, next != 0);", why: "数が 0 と 0 でないの間を移ったら、「すべて」の待機の数が 0 の対象の数を直す", broken: "        if false {\n            return self.recount_unset(object, next != 0);" },
            Keep { path: WAIT_RS, needle: "        if wait.mode == WaitMode::All && wait.unset != 0 {\n            return Ok(None);", why: "数が 0 の対象が残る「すべて」の待機は、対象を見ずに成立しないと決める (通知のたびの手数が対象の数に比例しない)", broken: "        if false {\n            return Ok(None);" },
            Keep { path: WAIT_RS, needle: "        if wait.mode == WaitMode::All && outcome.is_none() {\n            return Err(Error::Broken(Invariant::WaitNoLostWake));", why: "数が 0 の対象が無いと数えた「すべて」の待機が成立していなければ、内部の食い違いとして止める", broken: "        if false {\n            return Err(Error::Broken(Invariant::WaitNoLostWake));" },
            Keep { path: AUDIT_RS, needle: "ensure(u64::from(wait.unset) == unset, Invariant::WaitNoLostWake,", why: "監査が、待機の持つ数が 0 の対象の数を、対象の今の数から数え直して比べる", broken: "ensure(true, Invariant::WaitNoLostWake," },
            Keep { path: AUDIT_RS, needle: "ensure(u64::from(object.all_waiters) == all, Invariant::WaitOnce,", why: "監査が、資源の数える「すべて」の待機の数を、待機列から数え直して比べる", broken: "ensure(true, Invariant::WaitOnce," },
            Keep { path: TESTS_RS, needle: "fn counted_rechecks_wake_exactly_like_full_rechecks() {", why: "数を追う確かめ直しが、毎回全ての対象を見る素朴なモデルと同じ待機を同じ順に起こす (乱数の差分試験)", broken: "fn counted_rechecks() {" },
            Keep { path: TESTS_RS, needle: "fn a_waiter_for_all_counts_its_unset_targets() {", why: "数が移るたびに数が 0 の対象の数と資源の数える待機の数が手で数えた値になる", broken: "fn a_waiter_for_all() {" },
            Keep { path: BENCH_RS, needle: "\"「すべて」で 64 個を待つ 255 本がいる資源の数を 1 にして 0 に戻す\"", why: "待機者の数と対象の数の積に比例する退行を、数と時間の判定で捕まえる", broken: "\"「すべて」の待機\"" },
        ],
        breaks: &[
            |repo| repo.append(OBJECT_RS, "impl Object {\n    fn reset(&mut self) {\n        self.count = 0;\n    }\n}"),
            |repo| repo.append(WAIT_RS, "fn forget(kernel: &mut Kernel, object: ObjectId) { if let Some(entry) = kernel.objects.get_mut(object) { entry.all_waiters = 0; } }"),
            |repo| repo.append(IPC_RS, "fn bump(object: &mut Object) { object.all_waiters += 1; }"),
        ],
    },
    Rule {
        id: "weekly-mutants",
        about: "週次の変異試験は、変異を分けて並べて動かす。一つのジョブでは上限の時間に収まらず、打ち切られて、最後まで動いたことが無かった (自前レビュー e1d5472 §T1)",
        check: weekly_mutants,
        keeps: &[
            Keep { path: WEEKLY, needle: "cargo mutants -p kome -p kome-host-std -p kome-trace ", why: "変異試験は kome だけでなく、参照ホストと記録と再生の crate にも掛ける (初めて掛けた回に生き残りが 9 件あった。自前レビュー 282563c §R4)", broken: "cargo mutants -p kome " },
            Keep { path: WEEKLY, needle: "          if [[ \"$status\" != 0 && \"$status\" != 3 ]]; then\n            exit \"$status\"", why: "生き残り (2) と変異の前の試験の失敗 (4) だけで失敗させる。時間切れだけの回 (3) は検出した扱いで、毎週の失敗に本当の生き残りが埋もれない (自前レビュー 282563c §R3-3)", broken: "          if [[ \"$status\" != 0 && \"$status\" != 3 && \"$status\" != 2 ]]; then\n            exit \"$status\"" },
            Keep { path: WEEKLY, needle: "      - name: 生き残った変異と時間切れの変異を残す\n        if: ${{ always() }}", why: "時間切れの一覧は、失敗しない回も残す", broken: "      - name: 生き残った変異と時間切れの変異を残す\n        if: ${{ failure() }}" },
            Keep { path: WEEKLY, needle: "        run: scripts/ci/mutants-summary.sh mutants.out \"shard ${{ matrix.shard }}\"\n", why: "時間切れは成功にしても検出とは別に数えて見せる (レビュー 3c0c986 §5)", broken: "" },
            Keep { path: WEEKLY, needle: "    needs: mutants\n    if: ${{ always() }}", why: "分けた回の数を合わせた表は、生き残りで失敗した回も作る", broken: "    needs: mutants\n" },
            Keep { path: WEEKLY, needle: "          scripts/ci/mutants-summary.sh all \"全体\"\n", why: "6 つの回の分類ごとの数を合わせて見せる", broken: "" },
            Keep { path: "scripts/ci/mutants-summary.sh", needle: "if [ \"$timeout\" -ne 0 ]; then\n    echo \"::warning ", why: "時間切れがあれば警告の注記を出す (成功の回に埋もれない)", broken: "if false; then\n    echo \"::warning " },
            Keep { path: "scripts/ci/mutants-summary.sh", needle: "| 時間切れ (timeout。検出とは数えない) | $timeout |", why: "時間切れを検出と別の行に数える", broken: "" },
        ],
        breaks: &[
            |repo| repo.edit(WEEKLY, |text| text.replace(" --shard ${{ matrix.shard }}/6", "")),
            |repo| repo.edit(WEEKLY, |text| text.replace("shard: [0, 1, 2, 3, 4, 5]", "shard: [0, 1, 2, 3, 4]")),
            |repo| repo.edit(WEEKLY, |text| text.replace("--shard ${{ matrix.shard }}/6", "--shard 0/6")),
            |repo| repo.edit(WEEKLY, |text| text.replace("      fail-fast: false\n", "")),
            |repo| repo.edit(WEEKLY, |text| text.replace("name: mutants-${{ matrix.shard }}", "name: mutants")),
        ],
    },
    Rule {
        id: "tlb-edits",
        about: "速い経路の表の項目を変える関数は、変えた回数 (SoftTlb::edits) も変える。表の写しを持つ実行器 (sake の wasmi) は回数が同じなら写し直さないので、数え忘れると古い項目で実行する",
        check: tlb_edits,
        keeps: &[
            Keep { path: FAST_RS, needle: "fn a_table_counts_every_edit_of_its_entries() {", why: "操作ごとに、項目を変えたときだけ回数が進むことを確かめる", broken: "fn edits_counted() {" },
            Keep { path: FAST_MODEL_RS, needle: "        self.edits_agree();", why: "参照モデルとの照合が、回数が同じなら項目も同じことを比べるたびに確かめる", broken: "" },
        ],
        breaks: &[
            |repo| repo.edit(FAST_RS, |text| text.replacen("/// - 変える: self.entries, self.edits, self.origins\n", "/// - 変える: self.entries, self.origins\n", 1)),
        ],
    },
    Rule {
        id: "code-changes",
        about: "表はコードの頁の変更の番号を覚え、合わせるときと埋めるときに番号が違えば書き込みの側を空ける。bar_writes の呼び忘れで変換済みのコードの頁へ書かせない (自前レビュー 538391c §S5)",
        check: code_changes,
        keeps: &[
            Keep { path: FAST_RS, needle: "    pub fn sync(&mut self, kernel: &Kernel, code: &CodePages) -> Synced {", why: "合わせる口がコードの頁の集まりを引数に取る (渡し忘れがコンパイルエラーになる)", broken: "    pub fn sync(&mut self, kernel: &Kernel) -> Synced {" },
            Keep { path: FAST_RS, needle: "        let barred = self.align_code(code);\n        match (flushed, barred) {\n            (true, _) => Synced::Flushed,\n            (false, true) => Synced::WritesBarred,\n            (false, false) => Synced::Unchanged,", why: "書き込みの側を空けた合わせを Unchanged と答えない (表の写しを持つ実行器が古い写しを使い続ける)", broken: "        let barred = self.align_code(code);\n        match (flushed, barred) {\n            (true, _) => Synced::Flushed,\n            (false, true) => Synced::Unchanged,\n            (false, false) => Synced::Unchanged," },
            Keep { path: FAST_RS, needle: "        self.align(Some((kernel.instance(), generation)));\n        self.align_code(code);", why: "埋める操作も、コードの頁の変更の番号に合わせてから埋める", broken: "        self.align(Some((kernel.instance(), generation)));" },
            Keep { path: FAST_RS, needle: "        if added {\n            self.changes = changes;\n        }", why: "頁を新しく加えたら変更の番号を進める", broken: "        let _ = changes;" },
            Keep { path: FAST_RS, needle: "fn a_table_notices_code_pages_added_through_another_table() {", why: "別の表を通して加えたコードの頁へ、bar_writes を呼ばない表からも書けない", broken: "fn code_pages_added() {" },
            Keep { path: FAST_RS, needle: "        let now = (code.set, code.changes());", why: "表は集まりの識別と変更の番号の組で比べる。番号だけでは、同じ番号の別の集まりへの差し替えに気づかない (レビュー 3d324ba §2)", broken: "        let now = (self.code_seen.map_or(code.set, |seen| seen.0), code.changes());" },
            Keep { path: FAST_RS, needle: "        let before = (code.set, code.changes());", why: "コードを変換した表が番号を進めてよいのは、同じ集まりの直前の番号に合っていたときだけ", broken: "        let before = (self.code_seen.map_or(code.set, |seen| seen.0), code.changes());" },
            Keep { path: FAST_RS, needle: "    pub fn code_pages(&mut self, granule: PageSize) -> Result<CodePages, Error> {", why: "コードの頁の集まりはカーネルだけが発行し、二つの集まりが同じ識別を持たない", broken: "    pub fn code_pages(granule: PageSize) -> CodePages {" },
            Keep { path: FAST_RS, needle: "    pub fn clear(&mut self) {\n        self.pages.clear();\n    }", why: "全てのコードを捨てるときは作り直さずに空にし、識別と番号を続ける", broken: "    pub fn clear(&mut self) {\n        self.pages.clear();\n        self.changes = 0;\n    }" },
            Keep { path: FAST_RS, needle: "        if kernel.running_count() > own {\n            return Err(NotFast::Kernel(Error::Refused(Refusal::CodeWritersRunning)));\n        }\n        let one = GuestRange::new(addr, 1).ok_or(NotFast::Slow)?;", why: "変換する実行のほかに worker が実行している間は、コードの頁を守らない。その worker の表から、守る前の頁へ書ける (自前レビュー e1d5472 §S1)", broken: "        let one = GuestRange::new(addr, 1).ok_or(NotFast::Slow)?;" },
            Keep { path: FAST_RS, needle: "            Translator::Run(permit) => {\n                kernel.lent(permit).map_err(NotFast::Kernel)?;\n                if permit.process() != self.process {\n                    return Err(NotFast::Kernel(Error::Refused(Refusal::RunOfAnotherProcess)));\n                }\n                1\n            }\n            Translator::Idle => 0,", why: "呼ぶ側の実行は、示した実行権で数える。実行権の数だけでは、実行の外から呼んだときにほかの worker の実行を呼ぶ側と取り違える (自前レビュー 282563c §N1)", broken: "            Translator::Run(_) | Translator::Idle => 1," },
            Keep { path: FAST_RS, needle: "    pub(crate) fn protect(&mut self, page: BackingPage) -> Result<bool, Error> {", why: "コードの頁を加える口は外へ出さない。外からは実行を確かめる protect_code だけを通す (自前レビュー 282563c §N1)", broken: "    pub fn protect(&mut self, page: BackingPage) -> Result<bool, Error> {" },
            Keep { path: FAST_RS, needle: "fn code_is_not_protected_while_another_worker_runs() {", why: "実行権を二つ以上貸している間は拒み、返れば守れる試験", broken: "fn code_while_running() {" },
            Keep { path: FAST_RS, needle: "fn code_is_protected_only_from_inside_the_one_run_of_its_process() {", why: "実行の外からは一つも貸していないときだけ、他のプロセスの実行・返した実行権・別のインスタンスの実行権では守れない試験", broken: "fn code_from_a_run() {" },
            Keep { path: "crates/kome-testkit/src/fast.rs", needle: "                Err(NotFast::Kernel(Error::Refused(got))) if got == refusal && (self.code.len(), self.code.changes()) == before => Ok(false),", why: "決定的シミュレーションのモデルも、他の実行がある間と他のプロセスの実行の中のコードの変換が、モデルの理由で拒まれ、集まりが変わらないことを確かめる", broken: "                Err(_) => Ok(false)," },
            Keep { path: "crates/kome-testkit/src/fast.rs", needle: "        let own = usize::from(by.is_some());", why: "モデルは呼ぶ側の実行を、示した実行権から自分で数える (実装の数え方を借りない)", broken: "        let own = 1;" },
            Keep { path: "crates/kome-testkit/tests/sim.rs", needle: "        \"fast:code-idle-while-running\",", why: "シミュレーションの入力が、実行の外からほかの実行がある間の変換に届く", broken: "" },
            Keep { path: "crates/kome-testkit/tests/sim.rs", needle: "        \"fast:code-run-of-another-process\",", why: "シミュレーションの入力が、他のプロセスの実行の中からの変換に届く", broken: "" },
            Keep { path: "crates/kome-testkit/tests/sim.rs", needle: "        \"fast:code-translated-in-run\",", why: "シミュレーションの入力が、実行の中からの変換の成功に届く", broken: "" },
            Keep { path: "crates/kome-testkit/tests/sim.rs", needle: "        \"fast:code-writers-running\",", why: "シミュレーションの入力が、他の実行がある間のコードの変換に届く", broken: "" },
            Keep { path: FAST_RS, needle: "fn a_table_notices_a_code_set_swapped_for_another_with_the_same_change_number() {", why: "同じ番号の別の集まりへ差し替えても、知らせ忘れた表から書けない", broken: "fn code_set_swapped() {" },
            Keep { path: "lean/Kome/Tlb.lean", needle: "  if s.seen p = some (s.set, s.changes) then s", why: "Lean のモデルも、集まりと回数の組で合っているかを決める (実装と照合する)", broken: "  if (s.seen p).map Prod.snd = some s.changes then s" },
            Keep { path: "lean/Kome/Tlb.lean", needle: "  | .replaceCode => { s with code := fun _ => false, set := s.set + 1, changes := 0 }", why: "Lean のモデルが、回数を 0 から数え直す新しい集まりへの差し替えを持つ", broken: "  | .replaceCode => { s with code := fun _ => false }" },
            Keep { path: "crates/kome-testkit/tests/lean.rs", needle: "                self.code = self.kernel.code_pages(page_size()).unwrap();", why: "実装との照合が、集まりの差し替えを操作の列に含む", broken: "                self.code.clear();" },
            Keep { path: "lean/Kome/Tlb.lean", needle: "  | .fill p page write => fill slots (alignCode s p) p page write", why: "Lean のモデルも、埋める前に表をコードの頁を加えた回数に合わせる (実装と照合する。2026-12-03 の CI で、合わせないモデルが実装と食い違った)", broken: "  | .fill p page write => fill slots s p page write" },
            Keep { path: "lean/Kome/Tlb.lean", needle: "        changes := if s.code v.spot = false then s.changes + 1 else s.changes", why: "Lean のモデルが、新しく加えたコードの頁で回数を進める", broken: "        changes := s.changes" },
        ],
        breaks: &[
            |repo| repo.edit(FAST_RS, |text| text.replace(CODE_SEEN_DIFFERS, "        let stale = self.code_seen.is_none();")),
            |repo| repo.edit(FAST_RS, |text| text.replace(CODE_SEEN_FOLLOWS, "        if added {")),
        ],
    },
    Rule {
        id: "clock-follows-kernel",
        about: "参照ホストの時計は Kernel の時刻より遅れない。写しから復元した Kernel を載せても期限が止まらない (自前レビュー 538391c §H1)",
        check: clock_follows_kernel,
        keeps: &[
            Keep { path: HOST_RS, needle: "        self.with(|_| {\n            nanos.fetch_max(to.nanos(), Ordering::SeqCst);\n        })", why: "手で時計を進めるのは錠の中で、起こすのは Host::with の wake に任せる (進めた時刻までの期限を処理し、変わったときだけ眠っている worker を起こす。自前レビュー 282563c §R4-1)", broken: "        nanos.fetch_max(to.nanos(), Ordering::SeqCst);\n        self.with(|_| {\n        })" },
            Keep { path: CAUGHT_RS, needle: "        let now = self.inner.clock.at_least(behind.state.kernel.now());", why: "期限を処理する時刻は、時計を Kernel の時刻まで追いつかせてから読む", broken: "        let now = self.inner.clock.now();" },
            Keep { path: HOST_TESTS_RS, needle: "fn a_restored_kernel_keeps_its_deadlines_under_the_real_clock() {", why: "1 時間動いた Kernel の写しを実時間の時計で動かしても、10 ms のタイマが来る", broken: "fn restored_real() {" },
            Keep { path: HOST_TESTS_RS, needle: "fn a_restored_kernel_keeps_its_deadlines_under_a_manual_clock() {", why: "手で進める時計でも同じ", broken: "fn restored_manual() {" },
        ],
        breaks: &[
            |repo| repo.edit(CAUGHT_RS, |text| text.replace("        let advanced = behind.keeper.advance(&mut behind.state.kernel, now)?;\n", "        if now < behind.state.kernel.now() { return Ok(Fired { fired: false, more: false }); }\n        let advanced = behind.keeper.advance(&mut behind.state.kernel, now)?;\n")),
        ],
    },
    Rule {
        id: "detectors",
        about: "誤りの種類ごとに、それを見つける層 (lint・audit・独立モデル・bench) と証拠を docs/detectors.tsv に対応づけ、証拠が実在することを確かめる (レビュー 3d324ba §7 の 4)",
        check: detectors,
        keeps: &[],
        breaks: &[
            |repo| repo.append(DETECTORS_TSV, "試験の無い誤り\tmodel\ttest:a_test_nobody_wrote\tなし\n"),
            |repo| repo.append(DETECTORS_TSV, "規則の無い誤り\tlint\tlint:no-such-rule\tなし\n"),
            |repo| repo.append(DETECTORS_TSV, "層と証拠が食い違う誤り\tlint\ttest:long_runs_hold_every_property\tなし\n"),
            |repo| repo.append(DETECTORS_TSV, "監査に無い文\taudit\taudit:誰も書いていない監査の文\tなし\n"),
            |repo| repo.append(DETECTORS_TSV, "記録に無い測定\tbench\tbench:誰も測っていない操作\tなし\n"),
            |repo| repo.append(DETECTORS_TSV, "定理の無い誤り\tmodel\tlean:no_such_theorem\tなし\n"),
            |repo| repo.append(DETECTORS_TSV, "欄の足りない行\tmodel\n"),
            |repo| repo.edit(DETECTORS_TSV, |text| text.lines().filter(|line| line.starts_with('#') || line.contains("\tlint\t")).map(|line| format!("{line}\n")).collect()),
        ],
    },
    Rule {
        id: "host-turns",
        about: "参照ホストの期限の処理は kome の advance を一度ずつ呼び、kome が区切って返ったら (more が真)、錠を譲って取り直してから続ける。錠を取る所は全て入口を数える (レビュー 3d324ba §4。目安は上限ではない: 規則 claims-match)",
        check: host_turns,
        keeps: &[
            Keep { path: CAUGHT_RS, needle: "                return Ok(Settled { changed, more: true });", why: "settle は区切って返った期限が残れば、錠の中で続けずに返る", broken: "                continue;" },
            Keep { path: CAUGHT_RS, needle: "                    if !more {\n                        return Ok(Turned::Caught(Caught { guard }, changed));\n                    }", why: "追いついた錠 (Caught) を渡すのは、今の時刻までの期限が残っていないときだけ (区切りの途中の状態を、入口の act・done と Personality が書き換えない。sake のレビュー ada52fb7 §1 P1 と同じ形の競合)", broken: "                    if true {\n                        return Ok(Turned::Caught(Caught { guard }, changed));\n                    }" },
            Keep { path: HOST_RS, needle: "        while self.queued.load(Ordering::SeqCst) != 0 && self.entries.load(Ordering::SeqCst) == seen {", why: "錠を放したとき待っていた者がいれば、誰かが取るまで取り直さない (標準の錠は順番を守らないので、すぐ取り直すと待っている者が入れない)", broken: "        while false {" },
            Keep { path: HOST_RS, needle: "    queued: TurnAtomic,\n    /// 錠を取った回数。\n    entries: TurnAtomic,", why: "錠の入口の数えは、Loom の下で分かれ目にならない原子変数で持つ (Loom の原子変数にすると筋書きが試し切れず、Loom のジョブが上限を超える)", broken: "    queued: AtomicU64,\n    /// 錠を取った回数。\n    entries: AtomicU64," },
            Keep { path: "crates/kome-host-std/src/sync.rs", needle: "#[cfg(loom)]\npub(crate) use std::sync::atomic::AtomicU64 as TurnAtomic;", why: "Loom の下の入口の数えは標準の原子変数", broken: "#[cfg(loom)]\npub(crate) use loom::sync::atomic::AtomicU64 as TurnAtomic;" },
            Keep { path: HOST_TESTS_RS_INNER, needle: "fn one_settle_fires_at_most_one_batch_of_deadlines() {", why: "一度の settle が目安の分だけを処理する", broken: "fn one_settle() {" },
            Keep { path: HOST_TESTS_RS_INNER, needle: "fn an_entry_between_batches_acts_only_after_every_due_deadline() {", why: "区切りの間に別の入口が錠を取れ、その入口は今の時刻までの期限を全て処理した後の状態にだけ触れる", broken: "fn turns() {" },
            Keep { path: HOST_RS, needle: "            held = state.still();", why: "実行を返して追いついた後、Personality が何も残さなければ追いつき直さない (一度の譲りで settle を二度呼ぶと、422b015 で参照ホストの譲りが 1.26 倍遅くなった)", broken: "            held = Still::Behind(state.release());" },
            Keep { path: CAUGHT_RS, needle: "        if due || finished || state.kernel.pending_effects() != 0 {\n            return Still::Behind(self.guard);", why: "追いついたまま使ってよいのは、頼まれた仕事も今の kome の時刻以前の期限も無く、Personality が終わっていないときだけ", broken: "        if due || finished {\n            return Still::Behind(self.guard);" },
            Keep { path: HOST_TESTS_RS_INNER, needle: "fn a_personality_that_leaves_work_is_caught_up_again() {", why: "Caught::still の三つの理由と、今の時刻ちょうどの境目を確かめる", broken: "fn still() {" },
        ],
        breaks: &[
            |repo| repo.edit(CAUGHT_RS, |text| text.replace("        let advanced = behind.keeper.advance(&mut behind.state.kernel, now)?;\n        Ok(Fired {", "        let mut advanced = behind.keeper.advance(&mut behind.state.kernel, now)?;\n        while advanced.more() { advanced = behind.keeper.advance(&mut behind.state.kernel, now)?; }\n        Ok(Fired {")),
            |repo| repo.edit(CAUGHT_RS, |text| text.replace("            guard = self.hand_over(guard)?;\n        }\n    }", "            drop(guard);\n            guard = self.admit(self.lock(self.arrive()))?;\n        }\n    }")),
            // 追いついた錠を、catch_up の外で作る。
            |repo| repo.append(CAUGHT_RS, "impl<'a, C, P> Caught<'a, C, P> {\n    pub(crate) fn assume(guard: Guard<'a, C, P>) -> Caught<'a, C, P> { Caught { guard } }\n}"),
            // 入口が追いつかずに settle を一度だけ呼んで、途中の状態に触れる。
            |repo| repo.edit(HOST_RS, |text| text.replacen("        let before = guard.next_deadline();\n        // 区切りの途中で錠を取ったなら", "        let mut guard = guard;\n        let _ = self.settle(&mut guard);\n        let before = guard.next_deadline();\n        // 区切りの途中で錠を取ったなら", 1)),
            |repo| repo.edit(HOST_RS, |text| text.replacen("let mut guard = self.admit(self.lock(self.arrive()))?;", "let mut guard = self.lock(self.arrive())?;", 1)),
            // 巻き戻しの見張りが、入口を数えずに錠を待つ (レビュー 3c0c986 §4)。
            |repo| repo.edit(HOST_RS, |text| text.replacen("if let Ok(mut guard) = self.host.admit(self.host.lock(self.host.arrive())) {", "if let Ok(mut guard) = self.host.inner.state.lock() {", 1)),
        ],
    },
    Rule {
        id: "formal-cover",
        about: "公開された関数と、関数を持つモジュールの全てを、何かしらの形式検証 (Kani・TLA+ の突き合わせ・Lean の突き合わせ・Loom・Shuttle・Verus・Flux) が覆い、台帳 docs/formal.tsv の証拠が実在してその項目を実際に動かす。覆っていない項目は増やさず、覆った項目は減らさない",
        check: crate::formal::formal_cover,
        keeps: &[],
        breaks: &[
            // 覆っていない公開の関数を足す。
            |repo| repo.append("crates/kome/src/time.rs", "\n/// 誰も確かめない関数。\n///\n/// # 契約\n/// - 後: 0 @test(a_period_moves_the_deadline_forward)\n#[must_use]\npub const fn nobody_checks_this() -> u64 {\n    0\n}\n"),
            // 実在しない証明を挙げる。
            |repo| repo.edit(crate::formal::FORMAL_TSV, |text| text.replacen("\tkani\t", "\tkani\tno_such_proof_", 1)),
            // 項目を呼ばない証明を挙げる。
            |repo| repo.append(crate::formal::FORMAL_TSV, "crates/kome/src/kernel.rs#Kernel::census\tkani\trange_new_never_wraps\n"),
            // 実在しない項目の行。
            |repo| repo.append(crate::formal::FORMAL_TSV, "crates/kome/src/kernel.rs#Kernel::no_such_fn\tkani\trange_new_never_wraps\n"),
            // 突き合わせの試験の無いモデルを挙げる。
            |repo| repo.edit("crates/kome/src/conform.rs", |text| text.replacen("    conform::<Mappings>();", "", 1)),
            // 行を消す (覆った項目が減る)。
            |repo| repo.edit(crate::formal::FORMAL_TSV, |text| { let mut lines: Vec<&str> = text.lines().collect(); let at = lines.iter().rposition(|line| !line.starts_with('#')).unwrap_or(0); lines.remove(at); lines.join("\n") + "\n" }),
            // 同じ名前のメソッドが他の型にもあるのに、型を書かずに `.error(` だけで覆ったことにする。
            |repo| {
                repo.append("crates/kome/src/proofs.rs", "\n#[kani::proof]\nfn calls_error_without_its_type() {\n    let refused = make();\n    let _ = refused.error();\n}\n");
                repo.append(crate::formal::FORMAL_TSV, "crates/kome/src/sched.rs#NotRelinquished::error\tkani\tcalls_error_without_its_type\n");
            },
            // 動かす証拠があるのに none の行にしておく。
            |repo| repo.edit(crate::formal::FORMAL_TSV, |text| text.replace("crates/kome/src/ipc.rs#Messages::each_up_to\tkani\tan_admitted_send_fits_the_channel", "crates/kome/src/ipc.rs#Messages::each_up_to\tnone\t-")),
            // 型のメソッドを辿って覆ったものを、型のメソッドを辿らないと覆えない形にする (Lean の突き合わせの World::fresh)。
            |repo| repo.edit("crates/kome-testkit/tests/lean.rs", |text| text.replace("impl World {", "impl Unused {")),
            // 篩型の仕様の無い項目を flux で覆ったことにする。
            |repo| repo.append(crate::formal::FORMAL_TSV, "crates/kome/src/kernel.rs#Kernel::census\tflux\tspec\n"),
        ],
    },
    Rule {
        id: "claims-match",
        about: "文書とコメントが実装の保証より強いことを書かない: 錠を持つ時間の上限は保証しない、周期のまとめ処理一回は O(D + T log T)、錠を放した後に期限が残らないのは処理を終えた時点だけ (レビュー 3c0c986 §1)",
        check: crate::claims::claims_match,
        keeps: &[
            Keep { path: HOST_TESTS_RS_INNER, needle: "fn one_settle_fires_every_deadline_of_one_instant_past_the_batch() {", why: "同じ時刻の期限で、一度の settle が目安を超えることを示す", broken: "fn one_instant() {" },
            Keep { path: HOST_TESTS_RS_INNER, needle: "fn effects_that_set_deadlines_keep_one_settle_going_past_the_batch() {", why: "頼まれた仕事が足す期限で、一度の settle が目安を超えることを示す", broken: "fn chain() {" },
            Keep { path: ARCHITECTURE_MD, needle: "- 処理を終えて戻る時点 (", why: "参照ホストの説明が、処理を終えた時点の状態を書く", broken: "- 戻る時点 (" },
            Keep { path: ARCHITECTURE_MD, needle: "- 続けるために錠を譲る途中 (", why: "参照ホストの説明が、区切りの間に見える途中の状態を書く", broken: "- 途中 (" },
        ],
        breaks: &[
            // 以前の Host::settle の説明 (錠を持つ時間が期限の数によらない)。
            |repo| repo.edit(CAUGHT_RS, |text| text.replacen("錠を持つ時間の上限は保証しない", "錠を持つ時間は期限の数や過ぎた周期の数によらない", 1)),
            // 行をまたいだ文も見る。
            |repo| repo.append(HOST_RS, "/// 一度に錠を持つ時間は\n/// 目安の分の仕事で抑えられる。\nfn held() {}"),
            |repo| repo.append(BENCH_MD, "参照ホストが錠を持つ時間は、\n目安の分の仕事で抑えられる。"),
            // 以前のタイマの概要 (列の長さに比例)。
            |repo| repo.append(TIMER_RS, "//! まとめて進める一回の仕事は、先頭のタイマだけなら列の長さの対数、そうでなければ\n//! 列の長さに比例する。"),
            // 以前のアーキテクチャ文書 (錠を放した後に期限が残らない)。
            |repo| repo.append(ARCHITECTURE_MD, "区切って残った期限は同じ錠の中で処理し終える。錠を放した後に今の時刻までの期限が\n残らないことは、Shuttle の筋書きが確かめる。"),
        ],
    },
    Rule {
        id: "bench-at-scale",
        about: "上限の近くまで使ったときの測定 (期限 4096 個、マッピング 4096 個、監視つきの書き込み) を測り、記録と比べる。小さな表だけを測ると、大きさに比例して遅くなる退行が判定に掛からない (自前レビュー 538391c §T4)",
        check: bench_at_scale,
        keeps: &[],
        breaks: &[
            |repo| repo.edit(BENCH_RS, |text| text.replace("    crowded_timers(&bench);\n", "")),
            |repo| repo.edit(BENCH_RS, |text| text.replace("(実行できる見え方なし、マッピング 4096 個)", "(マッピング 4096 個)")),
            |repo| repo.edit(BENCH_GATE, |text| text.replace("(先頭へ、マッピング 4096 個)\t", "(先頭へ)\t")),
            |repo| repo.edit(BENCH_COUNTS, |text| text.replace("別名 1 個、マッピング 4097 個)\t", "別名 1 個)\t")),
        ],
    },
    Rule {
        id: "miri-rounds",
        about: "kome のライブラリの試験 (CI の miri ジョブが Miri の下で全て動かす) で、千回以上の繰り返し (入れ子なら Miri の下の回数の積、自前レビュー 282563c §R3-4) は rounds / rounds_or か cfg!(miri) で Miri の下の回数を決める。Miri の一歩は千倍ほど遅く、決めていない繰り返しはジョブの上限 (90 分) を超えて、残りの試験が動かないまま打ち切られる (自前レビュー 538391c の直しの CI)",
        check: miri_rounds,
        keeps: &[
            Keep { path: TESTS_RS, needle: "pub(crate) fn rounds_or(full: usize, miri: usize) -> usize {\n    if cfg!(miri) { full.min(miri) } else { full }\n}", why: "Miri の下の回数を決める関数が、Miri の下で回数を減らしている", broken: "pub(crate) fn rounds_or(full: usize, miri: usize) -> usize {\n    if cfg!(miri) { full.max(miri) } else { full }\n}" },
        ],
        breaks: &[
            |repo| repo.edit(FAST_RS, |text| text.replace("for _ in 0..crate::tests::rounds_or(4000, 600) {", "for _ in 0..4000 {")),
            |repo| repo.edit(TESTS_RS, |text| text.replace("for round in 0..rounds_or(2_000, 200) {", "for round in 0..2_000u64 {")),
            |repo| repo.edit(TESTS_RS, |text| text.replace("    for _ in 0..rounds_or(40, 4) {", "    for _ in 0..rounds(40) {").replace("        for _ in 0..rounds_or(200, 50) {", "        for _ in 0..200 {")),
        ],
    },
    Rule {
        id: "watched-write-cost",
        about: "監視つきの書き込みは範囲を二度だけ歩き、実行できる写しの無い実体ではマッピングを見ない (自前レビュー 538391c §P3)",
        check: watched_write_cost,
        keeps: &[
            Keep { path: MEM_RS, needle: "        if self.backings.find(backing, &self.lineage)?.executable == 0 {\n            return Ok(());\n        }", why: "実行できる写しの無い実体では、全てのプロセスのマッピングを見ない", broken: "        self.backings.find(backing, &self.lineage)?;" },
            Keep { path: AUDIT_RS, needle: "ensure(u64::from(backing.executable) == executable, Invariant::MemBackingAlive,", why: "監査が、実行できる写しの数をマッピングから数え直す", broken: "ensure(true, Invariant::MemBackingAlive," },
            Keep { path: MEM_RS, needle: "                if shown != backing || !mapping.prot.shows_code() {", why: "コードを持ちうる写しは見張りの有無によらず実行の許可だけで決まり、マッピングごとに一つの印だけを見る", broken: "                if shown != backing || !mapping.prot.allows(Access::Execute) {" },
            Keep { path: TESTS_RS, needle: "fn a_backing_counts_the_mappings_that_may_run_it() {", why: "分割・まとめ・権限の変更・外す・終了で、実行できる写しの数が合う", broken: "fn backing_counts() {" },
        ],
        breaks: &[
            |repo| repo.edit(BACKEND_RS, |text| text.replace("    let mut failed = None;\n    let mut written = Ok(());\n", "    walk(kernel, process, addr, data.len(), Access::Write, |_, _, _| Ok(()))?;\n    let mut failed = None;\n    let mut written = Ok(());\n")),
            |repo| repo.edit(MEM_RS, |text| text.replace("            one_map_reprotected(&mut self.backings, backing, mapping.prot, prot)?;\n", "")),
        ],
    },
    Rule {
        id: "executor-contract",
        about: "止まった理由は一か所で判定し、文書の表と一致する。貸し出しは一つの入口を通り、決定的シミュレーションが貸す順序を自分の記録と比べる。実行器は、貸されている実行権でだけ実行を始め、拒否した実行権を呼び出した側へ返す",
        check: executor_contract,
        keeps: &[
            Keep { path: SIM_RS, needle: "Err(kome::NotStarted::Rejected { permit, error: Error::Foreign }) => permit,", why: "決定的シミュレーションが、別の実行インスタンスの実行権で実行を始めないことを確かめていない", broken: "Err(kome::NotStarted::Rejected { permit, .. }) => permit," },
            Keep { path: TESTS_RS, needle: "fn a_permit_of_another_kernel_never_runs_and_comes_back_whole()", why: "別の Kernel の実行権が実行器を動かさずに返る試験が無い", broken: "fn a_permit_of_another_kernel()" },
            Keep { path: TESTS_RS, needle: "fn after_any_finished_or_refused_run_a_context_remains_exactly_while_its_thread_lives()", why: "止まった理由と終了の要求の全ての組で、文脈が生きているスレッドにだけ残ることを数え上げる試験が無い", broken: "fn after_any_finished_run()" },
            Keep { path: EXEC_RS, needle: "        Err(NotRelinquished::Rejected(..)) => Error::Broken(Invariant::RunOnePermit),", why: "hand_back が、lent を通った実行権の拒否を内部の障害として報告していない", broken: "        Err(NotRelinquished::Rejected(_, error)) => error," },
            Keep { path: EXEC_RS, needle: "#[must_use = \"拒否された実行権は into_permit で取り戻す\"]\n#[derive(Debug, PartialEq, Eq)]\npub enum NotStarted {", why: "始める前の拒否の値 (NotStarted) を捨てても警告が出ない", broken: "#[derive(Debug, PartialEq, Eq)]\npub enum NotStarted {" },
            Keep { path: EXEC_RS, needle: "    pub(crate) fn save(&mut self, loaded: Loaded<C>) -> Result<(), Error> {", why: "文脈を戻すのは finish_run だけ (置き場の実行インスタンスを確かめてから戻す)", broken: "    pub fn save(&mut self, loaded: Loaded<C>) -> Result<(), Error> {" },
            Keep { path: "crates/kome-testkit/tests/contexts.rs", needle: "fn contexts_follow_the_independent_model(", why: "置き場と実行の組み合わせを、kome を使わないモデルと比べる property test", broken: "fn contexts_follow(" },
            Keep { path: EXEC_RS, needle: "    let mut run = load_lent(kernel, permit, contexts)?;\n    let (permit, context) = run.parts();\n    let stopped = executor.run(permit, context);\n    save_lent(kernel, run, stopped, contexts).map(Some)\n}", why: "run_once が、確かめ終えた実行権の共通の後半 (load_lent / save_lent) を通っていない。拒否の値に実行権が残る下位 API (start_run / finish_run) を通すと、失敗なら返却済みという契約を守れない (レビュー d39ef85 §1.2)", broken: "    let mut run = load_lent(kernel, permit, contexts)?;\n    let (permit, context) = run.parts();\n    let stopped = executor.run(permit, context);\n    finish_run(kernel, run, stopped, contexts).map(Some).map_err(|refused| refused.error())\n}" },
            Keep { path: TESTS_RS, needle: "fn run_once_refuses_foreign_contexts_before_it_borrows()", why: "run_once の全ての失敗で貸している実行権が残らないことを確かめる試験が無い (レビュー d39ef85 §1.2)", broken: "fn run_once_refuses()" },
            Keep { path: "crates/kome-testkit/tests/contexts.rs", needle: "        if self.kernels[kernel].running_count() != running {", why: "property test が、run_once の後に貸している実行権の数が変わらないことを比べていない (レビュー d39ef85 §1.2)", broken: "        if false {" },
            Keep { path: TESTS_RS, needle: "fn two_started_runs_finish_with_their_own_contexts()", why: "同時に始めた二つの実行が、それぞれの文脈で終わる試験が無い (レビュー K4)", broken: "fn two_started_runs()" },
            Keep { path: SIM_RS, needle: "if self.rank(*other) > self.rank(picked) {", why: "優先度の高いスレッドを飛ばしていないこと", broken: "if false {" },
            Keep { path: SIM_RS, needle: "if self.rank(*other) == self.rank(picked) && *theirs < mine {", why: "同じ優先度の中で、先に実行待ちになったスレッドを飛ばしていないこと", broken: "if false {" },
            Keep { path: SIM_RS, needle: "if let Some(idle) = self.since.keys().find(|thread| self.open(**thread)) {", why: "貸せるスレッドがあるのに貸さないことが無いこと", broken: "if let Some(idle) = None::<&ThreadId> {" },
        ],
        breaks: &[
            |repo| repo.edit(SCHED_RS, |text| text.replace("    /// ゲストが実行を譲った。スレッドは実行待ちの末尾へ戻る。\n    Yielded,", "    /// ゲストが実行を譲った。スレッドは実行待ちの末尾へ戻る。\n    Yielded,\n    /// 寝た。\n    Slept,")),
            |repo| repo.edit(ARCHITECTURE_MD, |text| text.replace("| `Stop::Fault` |", "| `Stop::Trap` |")),
            |repo| repo.edit(SCHED_RS, |text| text.replace("        self.lend(worker, at).map(Some)", "        self.ready.remove(at);\n        Ok(None)")),
            |repo| repo.edit("crates/kome/src/exec.rs", |text| text.replace("#[must_use = \"取り出した文脈は Contexts::save で戻さなければならない\"]\n#[derive(Debug)]", "#[derive(Debug, Clone)]")),
            |repo| repo.edit(EXEC_RS, |text| text.replace("        return Err(hand_back(kernel, contexts, permit, stopped.consumed, error));\n    }", "        return Err(error);\n    }")),
            |repo| repo.edit(EXEC_RS, |text| text.replacen("    if let Err(error) = kernel.lent(&permit) {\n", "    if let Err(error) = Ok::<(), Error>(()) {\n", 1)),
            |repo| repo.edit(EXEC_RS, |text| text.replace("        return Err(NotFinished::Rejected { run, error });", "        return Err(NotFinished::Failed(error));")),
            |repo| repo.edit(EXEC_RS, |text| text.replace("    /// 受け取らなかった実行を、実行権と文脈の組のまま取り戻す。", "    /// 実行権だけを取り戻す。\n    #[must_use]\n    pub fn into_permit(self) -> Option<RunPermit> {\n        self.into_run().map(|run| run.permit)\n    }\n\n    /// 受け取らなかった実行を、実行権と文脈の組のまま取り戻す。")),
        ],
    },
    Rule {
        id: "holders-name",
        about: "資源を名指す操作 (待機、数の変更、タイマと I/O の通知先・対象、マッピング、運ぶ) は、名指したプロセスの保持を確かめてから行う。固定を足す関数は can_pin か can_notify を通し、確かめの結果を `?` か戻り値で伝える (捨てた結果は確かめていないとみなす、レビュー 40582d5 §6)。確かめと固定の順序と対象の一致は見ない (試験・シミュレーション・TLA+ が見る)",
        check: holders_name,
        keeps: &[
            Keep { path: TESTS_RS, needle: "fn only_a_holder_may_name_a_resource() {", why: "保持していない資源を名指す操作の試験が無い", broken: "fn only_holders() {" },
            Keep { path: SIM_RS, needle: "self.named(process, &[], source.map(|(backing, _)| backing), result.is_ok(), result.as_ref().err())?;", why: "決定的シミュレーションが、マッピングの結果を実体の保持と比べていない", broken: "" },
            Keep { path: SIM_TESTS_RS, needle: "reached.contains(\"auth:not-held\")", why: "決定的シミュレーションが、保持していない資源を名指して拒まれるところへ届くことを確かめていない", broken: "reached.contains(\"auth\")" },
            Keep { path: "tla/ObjectLife.tla", needle: "    /\\ alive[p] /\\ (holds[p] > 0 \\/ NameUnheld)", why: "TLA+ のモデルが、名指す操作に保持を求めていない", broken: "    /\\ alive[p]" },
            Keep { path: EXPECT, needle: "ObjectLifeNameUnheld.cfg\tObjectLife\tOnlyHoldersName", why: "保持の確かめを外した変種で反例が出ることを確かめていない", broken: "" },
        ],
        breaks: &[
            |repo| repo.edit(OBJECT_RS, |text| text.replacen(SIGNAL_REQUIRES, "        entry.pins", 1)),
            |repo| repo.edit(OBJECT_RS, |text| text.replacen("        self.processes.find(process, &self.lineage)?.objects.require(object)?;\n        if entry.driven {", "        self.processes.find(process, &self.lineage)?;\n        if entry.driven {", 1)),
            |repo| repo.edit(TIMER_RS, |text| text.replacen(TIMER_NOTIFIES, "", 1)),
            |repo| repo.edit(TIMER_RS, |text| text.replacen(TIMER_NOTIFIES, "        let _ = self.can_notify(process, object, 1);\n", 1)),
            |repo| repo.edit(IPC_RS, |text| text.replacen(IPC_PINS, "                let _checked = self.can_pin(process, object, 1).is_ok();\n", 1)),
            |repo| repo.edit(OBJECT_RS, |text| text.replacen(SIGNAL_REQUIRES, "        let _ = self.processes.find(process, &self.lineage)?.objects.require(object);\n        entry.pins", 1)),
            |repo| repo.edit(OBJECT_RS, |text| text.replacen("        self.can_pin(process, object, extra)\n    }", "        let _ = self.can_pin(process, object, extra);\n        Ok(())\n    }", 1)),
            |repo| repo.edit(IPC_RS, |text| text.replacen(IPC_PINS, "", 1)),
            |repo| repo.append(IO_RS, "impl Kernel {\n    pub(crate) fn hold_for_host(&mut self, object: ObjectId) -> Result<(), Error> {\n        self.pin(object)\n    }\n}"),
            |repo| repo.append(IO_RS, "impl Kernel {\n    pub(crate) fn hold_quietly(&mut self, object: ObjectId) -> Result<(), Error> {\n        self.objects.get_mut(object).ok_or(Error::Broken(Invariant::ObjectRefs))?.add_pin()\n    }\n}"),
            |repo| repo.edit(OBJECT_RS, |text| text.replacen("        let entry = self.objects.find(object, &self.lineage)?;\n        self.processes.find(process, &self.lineage)?.objects.require(object)?;\n        Ok(entry.count)", "        let entry = self.objects.find(object, &self.lineage)?;\n        self.processes.find(process, &self.lineage)?;\n        Ok(entry.count)", 1)),
            |repo| repo.edit(IPC_RS, |text| text.replacen("?.receivers.require(channel)?;", "?;", 1)),
            |repo| repo.append(OBJECT_RS, "impl Kernel {\n    /// 上限。\n    pub fn signal_max(&self, object: ObjectId) -> Result<u64, Error> {\n        Ok(self.objects.find(object, &self.lineage)?.max)\n    }\n}"),
            |repo| repo.append(MEM_RS, "impl Kernel {\n    /// 実体を見せているか。\n    pub fn backing_shown(&self, backings: &[BackingId]) -> bool {\n        backings.is_empty()\n    }\n}"),
        ],
    },
    Rule {
        id: "observe-only-in-tests",
        about: "保持を確かめない読み出し (Kernel::observe) は試験とモデルの照合だけが使う。呼ぶのは kome の試験と kome-testkit だけ (自前レビュー e1d5472 §S2)。kome は機能フラグを持たない (no-deps) ので、口は常にあり、使う場所をこの規則と sake-lint kome-observe が縛る",
        check: observe_only_in_tests,
        keeps: &[
            Keep { path: "crates/kome/src/observe.rs", needle: "pub struct Observe<'a> {\n    kernel: &'a Kernel,\n}", why: "保持を確かめない読み出しは、名前で選ぶ別の型 (Observe) にだけある。Kernel の読む口は保持を確かめる", broken: "pub struct Observe<'a> {\n    pub kernel: &'a Kernel,\n}" },
            Keep { path: TESTS_RS, needle: "fn reading_a_resource_needs_a_hold_like_naming_it() {", why: "読むだけの口が保持していないプロセスに答えない試験", broken: "fn reading() {" },
            Keep { path: SIM_RS, needle: "        self.check_reads()?;", why: "決定的シミュレーションが、全てのプロセスと資源の組で読むだけの口を比べる", broken: "" },
            Keep { path: SIM_TESTS_RS, needle: "fn the_generator_reads_resources_with_and_without_a_hold() {", why: "決定的シミュレーションが、保持している・していない・送る端だけの読み出しへ届く", broken: "fn reads() {" },
        ],
        breaks: &[
            |repo| repo.append("crates/kome-trace/src/lib.rs", "fn peek(kernel: &kome::Kernel, channel: kome::ChannelId) -> Option<u64> {\n    kernel\n        .observe().channel_queued(channel).ok()\n}"),
            |repo| repo.append("crates/kome-host-std/src/lib.rs", "fn peek(kernel: &kome::Kernel, object: kome::ObjectId) -> Option<u64> {\n    kernel.observe().signal_count(object).ok()\n}"),
            |repo| repo.append("crates/kome/src/kernel.rs", "fn peek(kernel: &Kernel, object: crate::ObjectId) -> Option<u64> {\n    kernel.observe().signal_count(object).ok()\n}"),
        ],
    },
    Rule {
        id: "contract-texts",
        about: "契約の文を実装に合わせる: 検査が知る証拠の印は全て docs/contracts.md の表にある。直した古い言い方 (中断の席を貸すときに予約、使わなかった席を返す、容量 0 を拒む、全ての Effect をちょうど一度返す、@test・@kani で戻しを示す) を戻さない (レビュー 40582d5 §7)",
        check: contract_texts,
        keeps: &[
            Keep { path: TESTS_RS, needle: "fn a_channel_of_empty_messages_holds_only_their_count() {", why: "長さの上限が 0 のメッセージの列を受け付けることの試験が無い", broken: "fn empty_messages() {" },
            Keep { path: KERNEL_RS, needle: "`Effect::Interrupt` は出した順の位置で一度だけ返るか、取り出す前にその実行が終われば (返す、取り戻す、手放す) キューから外れて返らない", why: "poll_effect の契約が、取り下げられうる中断の要求を区別していない", broken: "`Effect` は出した順にちょうど一度ずつ返る" },
        ],
        breaks: &[
            |repo| repo.edit("crates/kome/src/sched.rs", |text| text.replacen("中断の席はスレッドを作るときに予約してあり、スレッドが終わるまで持つ (貸すときには確保しない)", "中断の席は貸すときに予約してある", 1)),
            |repo| repo.edit("crates/kome/src/thread.rs", |text| text.replacen("中断の `Effect` の席はスレッドを作るときに予約してあり、スレッドが終わるまで持つ @caller", "中断の `Effect` の席は実行権を貸すときに予約してある @caller", 1)),
            |repo| repo.edit(IPC_RS, |text| text.replacen("メッセージの数が 0 か、流れのバイト数が 0 なら `Refused(BadChannelSpec)`", "形の数か容量が 0 なら `Refused(BadChannelSpec)`", 1)),
            |repo| repo.edit(CONTRACTS_MD, |text| text.replacen("| `@rollback(名前)` |", "| `@rolled(名前)` |", 1)),
            |repo| repo.append(CONTRACTS_MD, "書き込んだ後で戻す作りなら、戻すことを確かめる試験 (`@test`)・証明 (`@kani`) を添える。\n"),
        ],
    },
    Rule {
        id: "foreign-match",
        about: "外の crate の列挙 (syn) への `match` で、区別する形が三つ以下なのに残りの形を全て並べない。`if let` で書く (並べても `| _` が新しい形を受けるので網羅の保証は増えない、レビュー 40582d5 §8)",
        check: foreign_match,
        keeps: &[],
        breaks: &[
            |repo| repo.append("crates/kome-contract/src/expr.rs", "pub(super) fn is_try(expr: &syn::Expr) -> bool {\n    match expr {\n        syn::Expr::Try(_) => true,\n        syn::Expr::Array(_) | syn::Expr::Assign(_) | syn::Expr::Async(_) | syn::Expr::Await(_) | syn::Expr::Binary(_)\n            | syn::Expr::Block(_) | syn::Expr::Break(_) | syn::Expr::Call(_) | syn::Expr::Cast(_) | _ => false,\n    }\n}\n"),
            |repo| repo.append("crates/kome-lint/src/holders.rs", "fn is_ref(ty: &syn::Type) -> bool {\n    match ty {\n        syn::Type::Reference(_) | syn::Type::Ptr(_) => true,\n        syn::Type::Array(_) | syn::Type::BareFn(_) | syn::Type::Group(_) | syn::Type::ImplTrait(_) | syn::Type::Infer(_)\n            | syn::Type::Macro(_) | syn::Type::Never(_) | syn::Type::Paren(_) | syn::Type::Path(_) | _ => false,\n    }\n}\n"),
        ],
    },
    Rule {
        id: "flux-shapes",
        about: "Flux が確かめる crate (kome、kome-host-std、kome-trace) で、Flux の推論が内部エラーで止まる書き方 (`fold` の閉包で組を分解する、閉包で可変の参照を返して Option<&mut _> を作る) をしない (2026-12-01 と 2026-12-03 の CI の flux)",
        check: flux_shapes,
        keeps: &[],
        breaks: &[
            |repo| repo.append("crates/kome/src/audit.rs", "fn flux_folded(items: &[(u32, u64)]) -> u64 {\n    items.iter().fold(0u64, |total, (_, item)| total.saturating_add(*item))\n}"),
            |repo| repo.append(HOST_RS, "fn flux_folded(items: &[(u32, u64)]) -> u64 {\n    items.iter().fold(0u64, |total, &(_, item): &(u32, u64)| total.saturating_add(item))\n}"),
            |repo| repo.append("crates/kome/src/due.rs", "fn flux_projected(slot: &mut Option<(u32, u64)>) {\n    if let Some(second) = slot.as_mut().map(|pair| &mut pair.1) {\n        *second = 0;\n    }\n}"),
            |repo| repo.append("crates/kome/src/due.rs", "fn flux_projected(slot: &mut Option<(u32, u64)>) {\n    if let Some(second) = slot.as_mut().map(|pair| { let inner = pair; &mut inner.1 }) {\n        *second = 0;\n    }\n}"),
        ],
    },
    Rule {
        id: "hot-paths",
        about: "よく通る道の手数を、大きさに比例させない・要素ごとに回さない: 待機列は両端キューで先頭から外し、待機の確定は待機列を一度だけ走査して跡をまとめて閉じる (レビュー 40582d5 §4)。通信路の中身は切れ目ごとに一括で写す。割り当ての確認はプロセスの記録で行う (レビュー 38ccff8 §P3-§P6)",
        check: hot_paths,
        keeps: &[
            Keep { path: "crates/kome/src/store.rs", needle: "        if self.items.front().is_some_and(&matches) {\n            return self.items.pop_front();\n        }", why: "両端キューの先頭を外す安い道が無い", broken: "" },
            Keep { path: "crates/kome/src/wait.rs", needle: "self.finish_wait_except(thread, outcome, Leave::Later { settling: object, swept: &mut swept })?;", why: "待機を確定する道が、確定した待機を走査中の待機列から一本ずつ外している (成立しない待機が先頭に残ると二乗の手数、レビュー 40582d5 §4)", broken: "self.finish_wait(thread, outcome)?;" },
            Keep { path: "crates/kome/src/wait.rs", needle: "                for target in wait.targets.iter().filter(|target| **target != settling) {\n                    self.mark_stale(*target, swept)?;\n                }", why: "確定した待機を、他の対象の待機列から一本ずつ探して外している (その列の先頭に成立しない待機が残ると二乗の手数、レビュー 3d324ba §3)", broken: "                for target in wait.targets.iter().filter(|target| **target != settling) {\n                    self.leave_wait(*target, thread)?;\n                }" },
            Keep { path: "crates/kome/src/wait.rs", needle: "        self.sweep_stale(swept)?;\n", why: "他の対象の待機列に残した跡を、settle の最後に詰めていない", broken: "" },
            Keep { path: "crates/kome/src/wait.rs", needle: "let removed = entry.waiters.retain(", why: "跡を、資源ごとに一度の走査で詰めていない", broken: "let removed = entry.waiters.remove_first(" },
            Keep { path: "crates/kome/src/audit.rs", needle: "ensure(object.sweep.is_none(), Invariant::WaitOnce,", why: "操作の後に詰め残した跡の印を監査が見つけない", broken: "ensure(true, Invariant::WaitOnce," },
            Keep { path: "crates/kome/src/tests.rs", needle: "fn waking_many_waits_that_share_another_target_compacts_that_queue_once() {", why: "他の資源も待つ待機をまとめて起こす試験が無い", broken: "fn shared_wake() {" },
            Keep { path: "crates/kome/src/wait.rs", needle: "entry.waiters.close_gap(kept, read, Invariant::WaitOnce)?;", why: "確定した待機の跡を、走査の後でまとめて閉じていない", broken: "" },
            Keep { path: "crates/kome/src/wait.rs", needle: "self.objects.get_mut(object).ok_or(Error::Broken(Invariant::WaitOnce))?.waiters.swap(kept, read, Invariant::WaitOnce)?;", why: "成立しない待機を、登録順のまま前へ寄せていない (入れ替えで寄せ、同じスレッドを二度並べない)", broken: "" },
            Keep { path: EFFECT_RS, needle: "        if self.interrupts == 0 {\n            return;\n        }\n        let removed = self.queue.remove_first(", why: "キューに中断の要求が無いのに、中断された実行が戻るたびに Effect のキューを全部探している (自前レビュー e1d5472 §P3)", broken: "        let removed = self.queue.remove_first(" },
            Keep { path: "crates/kome/src/store.rs", needle: "        self.items.extend(values);\n", why: "通信路へ足す中身を、要素ごとの反復で写している", broken: "        self.items.extend(values.iter().copied());\n" },
            Keep { path: "crates/kome/src/store.rs", needle: "    fn draining_copies_the_front_in_order_even_across_the_wrap() {", why: "環状の端をまたぐ取り出しの試験が無い", broken: "    fn drain_wrap() {" },
            Keep { path: BENCH_RS, needle: "\"待機者 1024 本を通知一回で起こす\"", why: "多くの待機者を一度に起こす手数を測り、二乗に戻る退行を判定で捕まえる", broken: "\"待機者を起こす\"" },
            Keep { path: BENCH_RS, needle: "\"待機者 2048 本の前半が成立しないまま、同じ資源も待つ後半を通知一回で起こす\"", why: "成立しない WaitAll が他の資源の待機列の先頭に残るとき、後ろを起こす手数を測り、二乗に戻る退行を判定で捕まえる (レビュー 3d324ba §3)", broken: "\"共有の待機\"" },
            Keep { path: BENCH_RS, needle: "\"待機者 2048 本の前半が成立しないまま後半を通知一回で起こす\"", why: "成立しない WaitAll が先頭に残る待機列で後ろの WaitAny を起こす手数を測り、二乗に戻る退行を判定で捕まえる (レビュー 40582d5 §4)", broken: "\"混ざった待機\"" },
        ],
        breaks: &[
            |repo| repo.edit("crates/kome/src/store.rs", |text| text.replacen("        let moved = out.len().min(self.items.len());\n", "        let moved = out.len().min(self.items.len());\n        out.iter_mut().zip(self.items.iter()).for_each(|(to, from)| *to = *from);\n", 1)),
            |repo| repo.edit("crates/kome/src/wait.rs", |text| text.replacen("                Some(outcome) => {\n", "                Some(outcome) => {\n                    let _seen = self.objects.get(object).is_some_and(|o| o.waiters.iter().any(|w| *w == thread));\n", 1)),
            |repo| repo.edit("crates/kome/src/wait.rs", |text| text.replacen("                Some(outcome) => {\n", "                Some(outcome) => {\n                    let _gone = self.objects.get_mut(object).and_then(|o| o.waiters.remove_first(|w| *w == thread));\n", 1)),
            |repo| repo.edit("crates/kome/src/wait.rs", |text| text.replacen("                    released = released.checked_add(1)", "                    self.leave_wait(object, thread)?;\n                    released = released.checked_add(1)", 1)),
        ],
    },
    Rule {
        id: "process-quota",
        about: "プロセスごとの上限を見る箇所は、プロセスへの割り当て (Quota) も見る。割り当ては Kernel::ceiling を通してだけ読み、比べ方は公開操作の前後を比べる Ceiling::refuses の一つだけにする (レビュー 3d324ba §1)",
        check: process_quota,
        keeps: &[
            Keep { path: SIM_RS, needle: "Ok(()) if after > quota => Err(", why: "決定的シミュレーションが、割り当てを超える受理を検出しない", broken: "Ok(()) if false => Err(" },
            Keep { path: TIMER_RS, needle: "            let found = self.timers.iter_from(slot).find(|(_, timer)| timer.process == process).map(|(id, _)| id);\n            let Some(timer) = found else { return Ok(()) };\n            slot = timer.slot().saturating_add(1);\n", why: "終了するプロセスのタイマは、前に見つけたスロットの次から探す (毎回先頭から探すとタイマの数の二乗。レビュー 38ccff8 §P4)", broken: "            let found = self.timers.iter().find(|(_, timer)| timer.process == process).map(|(id, _)| id);\n            let Some(timer) = found else { return Ok(()) };\n" },
            Keep { path: SIM_RS, needle: "            Err(Error::Exhausted(resource)) if resource == over && after <= quota && total <= limit => {\n", why: "決定的シミュレーションが、割り当てにも全体の上限にも収まるのに拒んだタイマ・実体・通信路の作成を検出する (レビュー 38ccff8 §S1)", broken: "            Err(Error::Exhausted(resource)) if false => {\n" },
            Keep { path: SIM_TESTS_RS, needle: "        \"quota:timers\",\n        \"quota:backing-bytes\",\n        \"quota:channel-bytes\",\n", why: "決定的シミュレーションが、タイマ・実体の長さ・通信路の容量の割り当ての拒否に到達する", broken: "" },
            Keep { path: PROCESS_RS, needle: "pub(crate) struct Ceiling(u64);", why: "上限の中の数は読めず、操作の前後の数でしか比べられない (後の数だけと比べて、下げた割り当てで増やさない操作を拒む誤りを書けない。レビュー cfdfa0a §1.3)", broken: "pub(crate) struct Ceiling(pub(crate) u64);" },
            Keep { path: PROCESS_RS, needle: "        after > before && after > self.0\n", why: "上限は増やす操作にだけ当てる (後の数だけと比べない)", broken: "        after > self.0\n" },
            Keep { path: PROCESS_RS, needle: "    /// 割り当て。読むのは [`Kernel::ceiling`] だけで、比べ方は [`Ceiling::refuses`] の一つになる (レビュー 3d324ba §1)。\n    quota: Quota,\n", why: "割り当てはプロセスの記録の外から触れられない (Kernel::ceiling を通さない比べ方を書けない)", broken: "    pub(crate) quota: Quota,\n" },
            Keep { path: PROCESS_RS, needle: "        ceiling.admit(self.used(), wide(kinds).saturating_add(u64::from(carried)), Resource::Holdings)\n", why: "送り出しは、送る操作の全体の前後の和で判定する (最後の一つを送れば増えない。レビュー 3d324ba §1)", broken: "        ceiling.admit(0, wide(kinds).saturating_add(u64::from(carried)), Resource::Holdings)\n" },
            Keep { path: PROCESS_RS, needle: "            Sender::Myself => self.carried.checked_sub(1).ok_or(Error::Broken(Invariant::ChannelKept))?,\n", why: "自分が送ったものの受け取りは、運ばれている数を減らすのと保持を増やすのを一つの判定で行う (レビュー 3d324ba §1)", broken: "            Sender::Myself => self.carried,\n" },
            Keep { path: IPC_RS, needle: "        let sender = if carried.sender == process { Sender::Myself } else { Sender::Other };\n", why: "受け手が送り手自身なら、受け取りの判定に運ばれている一つ分を含める", broken: "        let sender = Sender::Other;\n" },
            Keep { path: SIM_RS, needle: "                    (Err(error), Some(put)) if matches!(admit, None | Some(Admit::Accept { .. })) => {\n", why: "決定的シミュレーションが、受理条件を満たす資源つきの送信の拒否を検出する (レビュー 3d324ba §1)", broken: "                    (Err(error), Some(put)) if admit.is_none() => {\n" },
            Keep { path: SIM_RS, needle: "                    (Err(error), Some(Got::Data(_, Some(_)))) if matches!(admit, Some(Admit::Accept { .. })) => {\n", why: "決定的シミュレーションが、受理条件を満たす資源つきの受信の拒否を検出する (レビュー 3d324ba §1)", broken: "                    (Err(error), Some(Got::Data(_, Some(_)))) if false => {\n" },
            Keep { path: SIM_RS, needle: "        Ok(if after > used && after > bound { Admit::Quota } else { Admit::Accept { over: used > bound } })\n", why: "受理条件のモデルは、操作の全体の前後の和で判定する", broken: "        Ok(if after > bound { Admit::Quota } else { Admit::Accept { over: used > bound } })\n" },
            Keep { path: SIM_TESTS_RS, needle: "        \"quota:holdings\",\n        \"quota:holdings-kept-send\",\n        \"quota:holdings-kept-receive\",\n", why: "決定的シミュレーションが、下げた保持の割り当ての下で、増やさない送り出し・自分が送ったものの受け取りと、増やす受け取りの拒否に到達する", broken: "" },
            Keep { path: TESTS_RS, needle: "fn a_lowered_quota_refuses_only_operations_that_grow_the_count() {", why: "レビュー 3d324ba §1 の 16 通り (資源の種類・送り出しと受け取り・復元・割り当て 0 と 1)", broken: "fn lowered_quota() {" },
            Keep { path: SIM_RS, needle: "                        if after <= before || wide(after) <= quota {\n", why: "決定的シミュレーションが、割り当てを外せば増やさずに通る操作を Mappings で拒んだことを検出する", broken: "                        if false {\n" },
            Keep { path: SIM_RS, needle: "                            if let Outcome::Refused(Error::Exhausted(Resource::Mappings)) = self.protect_step(process, first, count, perm)? {\n", why: "決定的シミュレーションが、下げた割り当ての下でマッピング全体の権限を変える", broken: "                            if false {\n" },
            Keep { path: "crates/kome/src/tests.rs", needle: "fn a_lowered_mapping_quota_refuses_only_growth() {", why: "割り当てを下げた後の、増やさない・減らす・増やす操作", broken: "fn a_lowered_quota()" },
        ],
        breaks: &[
            |repo| repo.edit(OBJECT_RS, |text| text.replacen("let ceiling = self.ceiling(process, Metered::Holdings);", "let ceiling = Ceiling(self.limits.holdings());", 1)),
            |repo| repo.edit(MEM_RS, |text| text.replacen("self.ceiling(process, Metered::Mappings).admit(", "Ceiling(self.limits.mappings()).admit(", 1)),
            |repo| repo.edit("crates/kome/src/thread.rs", |text| text.replace(QUOTA_THREADS, "")),
            |repo| repo.edit(IO_RS, |text| text.replace("self.ceiling(process, Metered::Ios).admit(", "Ok::<(), Error>(()).and(")),
            |repo| repo.edit(MEM_RS, |text| text.replace("self.ceiling(process, Metered::MappedBytes).admit(", "Ok::<(), Error>(()).and(")),
            |repo| repo.edit(TIMER_RS, |text| text.replace(QUOTA_TIMERS_BEFORE, "        let before = self.alive(process)?.quota.timers();\n")),
            |repo| repo.edit(PROCESS_RS, |text| text.replace("            Metered::Ios => u64::from(quota.ios),\n", "            Metered::Ios => u64::MAX,\n")),
            |repo| repo.edit("crates/kome/src/audit.rs", |text| text.replace("space.backed == space.count_mapped_bytes()", "space.backed == space.backed")),
            |repo| repo.edit(PROCESS_RS, |text| text.replace("self.limits.holdings().min(quota.holdings)", "self.limits.holdings()")),
            |repo| repo.edit(MEM_RS, |text| text.replace(QUOTA_BACKING_BYTES, "")),
            |repo| repo.edit(IPC_RS, |text| text.replace(QUOTA_CHANNEL_BYTES, "")),
            |repo| repo.edit(TIMER_RS, |text| text.replace("self.ceiling(process, Metered::Timers).admit(", "Ok::<(), Error>(()).and(")),
            |repo| repo.edit("crates/kome/src/mem.rs", |text| text.replace(BACKING_UNCHARGED, "maker.charged.backing_bytes = maker.charged.backing_bytes.checked_sub(0)")),
            |repo| repo.edit("crates/kome/src/audit.rs", |text| text.replace(CHARGED_AUDITED, "ensure(process.charged == process.charged, Invariant::ProcessTree,")),
        ],
    },
    Rule {
        id: "trace-complete",
        about: "記録と再生 (kome-trace) は Input と Reply の全ての項目を扱い、返答の行に状態のあらましを入れ、行ごとに照合値を確かめる",
        check: trace_complete,
        keeps: &[
            Keep { path: TRACE_RS, needle: "        if sum != format!(\"{expected:016x}\") {", why: "行ごとに照合値を、書いたときの綴りのまま比べる (数として読むと大文字や符号の書き換えが通る)", broken: "        if sum.len() != 16 || u64::from_str_radix(sum, 16).ok() != Some(expected) {" },
            Keep { path: TRACE_RS, needle: "        \"< effects={} ready={} running={} now={} alive={}/{}/{}/{}/{}/{}/{} {result:?}\",", why: "返答の行に、状態のあらましと返答を入れる", broken: "        \"< effects={} ready={} running={} now={} alive={}/{}/{}/{}/{}/{}/{}\"," },
            Keep { path: TRACE_TESTS_RS, needle: "    fn arbitrary_sealed_input_lines_never_panic(", why: "照合値の通った任意の入力の行を読んでも再生が落ちない (自前レビュー 282563c §R7)", broken: "    fn sealed_lines(" },
            Keep { path: TRACE_RS, needle: "            None => self.out.line(&format!(\"? {input:?}\")),", why: "再生できない入力も、記録には残す", broken: "            None => {}" },
            Keep { path: TRACE_DIFF_RS, needle: "    let old = kome_trace::contents(left).ok_or(Unreadable::Left)?;\n    let new = kome_trace::contents(right).ok_or(Unreadable::Right)?;", why: "二つの記録は照合値を外した内容で揃える (照合値は一度分かれると後の全ての行で違う)", broken: "    let old: Vec<&str> = left.lines().collect();\n    let new = kome_trace::contents(right).ok_or(Unreadable::Right)?;" },
        ],
        breaks: &[
            |repo| repo.edit(TRACE_WORDS_RS, |text| text.replace("        \"DropTimer\" => {", "        \"DropTimers\" => {")),
            |repo| repo.edit(TRACE_TESTS_RS, |text| text.replace("\"DisarmTimer\", \"DropTimer\", \"Advance\",", "\"DisarmTimer\", \"Advance\",")),
            |repo| repo.edit(INPUT_RS, |text| text.replace("    /// [`Kernel::poll_effect`]\n    PollEffect,", "    /// [`Kernel::poll_effect`]\n    PollEffect,\n    /// 何もしない。\n    Idle,")),
            |repo| repo.edit(INPUT_RS, |text| text.replace("    /// 受信の結果。\n    Received(Received),", "    /// 受信の結果。\n    Received(Received),\n    /// 何も無い。\n    Nothing,")),
            |repo| repo.edit(TRACE_RS, |text| text.replace("        if recorded != replayed {", "        if recorded.len() != replayed.len() {")),
            |repo| repo.edit("crates/kome-trace/Cargo.toml", |text| text.replace("[dependencies]\nkome = { path = \"../kome\" }\n", "[dependencies]\nkome = { path = \"../kome\" }\nserde = \"1\"\n")),
            |repo| repo.remove("crates/kome-trace/tests/golden/basic.trace"),
        ],
    },
    Rule {
        id: "run-identity",
        about: "実行の番号は Kernel の中で一意で、worker への中断の求めは一回の実行だけを名指しする。仕事が終わったホストの worker は眠らない",
        check: run_identity,
        keeps: &[
            Keep { path: LOOM_RS, needle: FINISHED_HOST_TEST, why: "Loom: 仕事が最初から終わっているホスト", broken: "fn a_finished_host()" },
            Keep { path: LOOM_RS, needle: LATE_INTERRUPT_TEST, why: "Loom: 前の実行への中断の求めが次のスレッドを止めない", broken: "fn an_interrupt()" },
            Keep { path: HOST_TESTS_RS, needle: FINISHED_HOST_TEST, why: "実スレッド: 仕事が最初から終わっているホスト", broken: "fn a_finished_host()" },
            Keep { path: HOST_TESTS_RS, needle: LATE_INTERRUPT_TEST, why: "実スレッド: 前の実行への中断の求めが次のスレッドを止めない", broken: "fn an_interrupt()" },
            Keep { path: HOST_TESTS_RS, needle: "fn every_entry_refuses_a_worker_the_host_does_not_have() {", why: "実スレッド: work と interrupt が、無い worker の番号を同じく拒む", broken: "fn every_entry()" },
            Keep { path: HOST_TESTS_RS, needle: "fn a_deadline_set_by_an_effect_at_the_current_time_fires_before_the_host_returns() {", why: "実スレッド: Effect の処理の中で設定した今の時刻のタイマも、with が戻る前に処理する", broken: "fn a_deadline_from_effect()" },
            Keep { path: HOST_TESTS_RS, needle: "fn deadlines_set_by_effects_never_outlive_the_call() {", why: "実スレッド: Effect が設定する今の時刻と後の時刻のタイマの全ての組み合わせ", broken: "fn deadlines_from_effects()" },
            Keep { path: SHUTTLE_RS, needle: "                    kernel.arm_timer(self.bell, kernel.now(), None)?;\n                    self.seen.insert(\"effect:ring\");\n", why: "Shuttle: Effect の処理の中から今の時刻のタイマを設定する", broken: "" },
            Keep { path: SHUTTLE_RS, needle: "        \"effect:ring\",\n", why: "Shuttle: Effect の処理が今の時刻のタイマを設定する出来事を通る", broken: "" },
            Keep { path: SIM_RS, needle: "        self.check_interrupts()?;\n", why: "決定的シミュレーション: 操作のたびに、参照ホストの表現で中断の求めを確かめる", broken: "" },
            Keep { path: SIM_RS, needle: "            if seen != held.interrupted {", why: "決定的シミュレーション: 求めが見えることと、Kernel がその実行へ要求したことが一致する", broken: "            if seen && !held.interrupted && false {" },
            Keep { path: SIM_RS, needle: "?.ask(run);", why: "決定的シミュレーション: 参照ホストと同じ置き場 (InterruptSlot) へ求めを立てる", broken: "?.ask(held.permit.run());" },
            Keep { path: TESTS_RS, needle: "fn a_run_number_names_one_run_of_one_thread()", why: "実行の番号がスレッドをまたいで重ならない試験", broken: "fn a_run_number()" },
        ],
        breaks: &[
            |repo| repo.edit(SIM_TESTS_RS, |text| text.replace("        \"run:other-thread-after-interrupt\",\n", "")),
        ],
    },
    Rule {
        id: "lost-runs",
        about: "実行器が実行権を失っても (落とす、panic で巻き戻す)、貸した側が worker と実行の番号で実行を取り戻せる (Kernel::abandon_run)。参照ホストは実行器の panic を捕まえて取り戻し、Failed に確定する。モデル (RunPermits の Lose / Abandon) と突き合わせる (レビュー e1a4c2c §2.1)",
        check: lost_runs,
        keeps: &[
            Keep { path: LOOM_SH, needle: "if RUSTFLAGS=\"--cfg loom --cfg host_keep_lost_run\" cargo test -p kome-host-std --test loom --release --locked a_panicking_executor_fails_the_host_and_gives_the_run_back >\"$log\" 2>&1; then\n", why: "Loom が、panic した実行を取り戻さない誤りを見つけることを確かめる", broken: "if false; then\n" },
            Keep { path: LOOM_SH, needle: "if ! grep -q \"panic した実行の実行権が戻っていない\" \"$log\"; then\n", why: "見つかった理由が、戻らない実行権であることを確かめる", broken: "if false; then\n" },
            Keep { path: LOOM_RS, needle: PANICKING_EXECUTOR_TEST, why: "Loom: panic した実行器の実行を取り戻し、別の worker が残りを実行する", broken: "fn a_panicking_executor()" },
            Keep { path: HOST_TESTS_RS, needle: PANICKING_EXECUTOR_TEST, why: "実スレッド: panic した実行器の実行を取り戻し、Failed に確定する", broken: "fn a_panicking_executor()" },
            Keep { path: TESTS_RS, needle: "fn an_abandoned_run_frees_its_thread_and_its_worker() {", why: "取り戻した実行のスレッドと worker が空く試験", broken: "fn an_abandoned_run() {" },
            Keep { path: SCHED_RS, needle: "    /// - 前: `worker` の実行器は実行 `run` のゲストの命令とメモリへのアクセスを止めていて、再開しない @caller\n", why: "取り戻してよいのは実行器が二度と動かないときだけ (動いている実行の保留を外すと使用中の実体を回収する。レビュー 38ccff8 §A1)", broken: "" },
            Keep { path: SIM_TESTS_RS, needle: "        \"run:abandoned\",\n", why: "決定的シミュレーション: 実行を取り戻す道に到達したことを確かめる", broken: "" },
            Keep { path: "tla/RunPermits.tla", needle: "LostReclaimable == \\A t \\in Threads : lost[t] => ENABLED Abandon(t)\n", why: "モデル: 失った実行権の実行は、貸した側がいつでも取り戻せる", broken: "LostReclaimable == TRUE\n" },
            Keep { path: EXPECT, needle: "RunPermitsNoAbandon.cfg\tRunPermits\tLostReclaimable\n", why: "モデル: 取り戻す手段が無い形で LostReclaimable の反例が出ることを確かめる", broken: "" },
            Keep { path: CONFORM_RS, needle: "                PermitOp::Abandon(at) => lost[at].take().is_some_and(|(worker, run)| {\n", why: "モデルの Abandon を、実装の abandon_run と突き合わせる", broken: "                PermitOp::Abandon(at) => lost[at].is_some_and(|(worker, run)| {\n" },
        ],
        breaks: &[
            |repo| repo.edit(HOST_RS, |text| text.replace("match catch_unwind(AssertUnwindSafe(|| executor.run(permit, context))) {", "match Ok::<Stopped, ()>(executor.run(permit, context)) {")),
            |repo| repo.append(HOST_RS, "fn again<E: Executor>(executor: &mut E, permit: &RunPermit, context: &mut E::Context) -> Stopped { executor.run(permit, context) }"),
            |repo| repo.append(HOST_RS, "fn give_back<C, P>(state: &mut State<C, P>, worker: WorkerId, lent: RunGen) -> Result<ThreadFate, Error> { state.kernel.abandon_run(worker, lent) }"),
        ],
    },
    Rule {
        id: "interrupt-seats",
        about: "中断の要求 (Effect::Interrupt) の席はスレッドを作るときに予約し、スレッドが終わるまで持つ。貸し出しは席を取らないので、資源を作って席が尽きても grant は失敗しない。中断の要求は専用の入口 emit_interrupt からだけ出し、終わった実行への要求は take_back が外す (レビュー e1a4c2c §2.5)",
        check: interrupt_seats,
        keeps: &[
            Keep { path: TESTS_RS, needle: "fn creating_objects_until_the_seats_run_out_never_stops_a_grant() {", why: "資源で席が尽きても grant が失敗しない試験", broken: "fn creating_objects() {" },
            Keep { path: SIM_RS, needle: "            } else if !matches!(old, Effect::Interrupt { .. }) {\n                return Err(format!(\"FX-1: 取り出していない Effect が列から消えた: {old:?}\"));\n            }", why: "決定的シミュレーションは、前に見た列と今の列を並べて照合する。列から消えてよいのは終わった実行への中断の要求だけ (レビュー 38ccff8 §F: 位置だけで新しい Effect を数えると、要求が外れた分だけ見落とす)", broken: "            }" },
            Keep { path: SIM_RS, needle: "        let first = self.fresh_from(seen)?;\n", why: "新しく出た Effect を、照合した位置から数える", broken: "        let first = seen.len();\n" },
            Keep { path: TESTS_RS, needle: "fn a_peeked_interrupt_is_withdrawn_when_its_run_ends() {", why: "見た中断の要求が実行の終わりに外れる試験 (peek_effect の契約)", broken: "fn withdrawn() {" },
        ],
        breaks: &[
            |repo| repo.edit(SCHED_RS, |text| text.replacen("        let run_gen = self.seq;\n", "        self.effects.promise(1)?;\n        let run_gen = self.seq;\n", 1)),
            |repo| repo.append("crates/kome/src/thread.rs", "fn shout(k: &mut Kernel, worker: WorkerId, thread: ThreadId) -> Result<(), Error> { k.effects.emit(Effect::Interrupt { worker, thread, run: RunGen::new(0) }) }"),
            |repo| repo.append("crates/kome/src/mem.rs", "fn shout(k: &mut Kernel, worker: WorkerId, thread: ThreadId) -> Result<(), Error> { k.effects.emit_interrupt(worker, thread, RunGen::new(0)) }"),
        ],
    },
    Rule {
        id: "host-entries",
        about: "ホストの入口は、ホストと関係の無い誤りを閉じずに拒む: worker の数は Kernel の上限から取り (別に渡さない)、同じ番号の worker の二人目は WorkerBusy。文脈の表は、同じ Kernel の生きているスレッドの文脈だけを受け取る (レビュー e1a4c2c §2.2-2.4)",
        check: host_entries,
        keeps: &[
            Keep { path: HOST_TESTS_RS, needle: "fn a_worker_number_works_once_at_a_time() {", why: "実スレッド: 同じ番号の二人目を、ホストを閉じずに拒む", broken: "fn a_worker_number() {" },
            Keep { path: HOST_TESTS_RS, needle: "fn the_host_has_as_many_workers_as_the_kernel_allows() {", why: "実スレッド: 上限より大きい番号の worker を拒む", broken: "fn the_host_has() {" },
            Keep { path: TESTS_RS, needle: "fn contexts_accept_only_live_threads_of_their_own_kernel() {", why: "別の Kernel と終わったスレッドの文脈を拒む試験", broken: "fn contexts_accept() {" },
        ],
        breaks: &[
            |repo| repo.edit(HOST_RS, |text| text.replacen("    pub fn new(kernel: Kernel, keeper: kome::Timekeeper, personality: P, clock: Clock) -> Host<C, P> {", "    pub fn new(kernel: Kernel, keeper: kome::Timekeeper, personality: P, workers: u32, clock: Clock) -> Host<C, P> {", 1)),
            |repo| repo.edit(EXEC_RS, |text| text.replacen("    pub fn insert(&mut self, kernel: &Kernel, thread: ThreadId, context: C)", "    pub fn insert(&mut self, thread: ThreadId, context: C)", 1)),
            |repo| repo.edit(HOST_RS, |text| text.replacen("        let _seat = self.take_seat(worker)?;\n", "        self.seat(worker)?;\n", 1)),
        ],
    },
    Rule {
        id: "tla-conform",
        about: "TLA+ のモデルの状態グラフの全体を、実際の Kernel の動きと突き合わせる。モデルの変数は、どれも実装の値との対応を持つ",
        check: tla_conform,
        keeps: &[
            Keep { path: CONFORM_RS, needle: "            if !model.edges.contains(&(from, to)) {", why: "実装の遷移がモデルにあることを確かめる", broken: "            if false {" },
            Keep { path: CONFORM_RS, needle: "    never_taken(&model, &taken).unwrap_or_else(|why| panic!(\"{}: {why}\", D::NAME));\n", why: "モデルの遷移を実装が全て行うことを確かめる", broken: "" },
            Keep { path: TLA_SH, needle: "        dump=(-dump dot \"$graphs/$module.dot\")\n", why: "正しい設定の状態グラフを書き出す", broken: "" },
            Keep { path: "tla/Mappings.tla", needle: "    /\\ done' = <<3, s, l, p, 0>>\n    /\\ UNCHANGED quota", why: "Mappings は最後の操作を状態に持ち、同じ行き先へ進む別の protect が、拒んだ正しい protect の遷移を埋めないようにする (自前レビュー 282563c §R8)", broken: "    /\\ done' = <<3, 0, 0, 0, 0>>\n    /\\ UNCHANGED quota" },
        ],
        breaks: &[
            |repo| repo.edit(CONFORM_RS, |text| text.replace("const NAME: &'static str = \"WaitRace\";", "const NAME: &'static str = \"WaitRaces\";")),
            |repo| repo.edit(CONFORM_RS, |text| text.replace("format!(\"woken = {}\"", "format!(\"awake = {}\"")),
            |repo| repo.edit(TLA_SH, |text| text.replace("--lib conform:: --", "--lib conform::the_io --")),
            |repo| repo.edit(TLA_SH, |text| text.replace("        failed=1\n    fi\ndone\nexit", "    fi\ndone\nexit")),
            |repo| repo.edit(CONFORM_MD, |text| text.replace("| `lateGrant` |", "| `late` |")),
            |repo| repo.edit("tla/ProcessExit.tla", |text| text.replace("    drained    \\* ", "    extra,\n    drained    \\* ")),
            |repo| repo.edit(CONFORM_MD, |text| text.replace("### IoLifecycle", "### I/O")),
            |repo| repo.edit(CONFORM_RS, |text| text.replace("format!(\"overtaken = {}\"", "format!(\"passed = {}\"")),
            |repo| repo.edit(CONFORM_RS, |text| text.replace("format!(\"limbo = {}\"", "format!(\"kept = {}\"")),
            |repo| repo.edit(CONFORM_RS, |text| text.replace("format!(\"pins = {}\"", "format!(\"fixed = {}\"")),
            |repo| repo.edit(CONFORM_MD, |text| text.replace("| `queue` | `Kernel::ready`", "| `seats` | `Kernel::ready`")),
        ],
    },
    Rule {
        id: "run-queue-kept",
        about: "実行権を貸す相手は実行待ちの列の先頭から一手で選び、列の中の位置は runq.rs だけが書く。スレッドを全て見て選ぶ形へ戻さない",
        check: run_queue_kept,
        keeps: &[
            Keep { path: SCHED_RS, needle: "        let at = entry.queued.ok_or(Error::Refused(Refusal::Barrier))?;", why: "名指しの貸し出しは、スレッドが持つ位置で引く", broken: "        let at = self.ready.position(|waiting| waiting.thread == thread).ok_or(Error::Refused(Refusal::Barrier))?;" },
            Keep { path: BENCH_RS, needle: "for waiting in [16u64, 1024] {", why: "実行待ちが少ないときと多いときの貸し出しを測る", broken: "for waiting in [16u64] {" },
            Keep { path: TESTS_RS, needle: "fn the_run_queue_lends_in_the_same_order_as_a_scan_of_every_thread() {", why: "全てのスレッドを見て選ぶ手本と、貸す順序を比べる試験", broken: "fn the_run_queue_lends() {" },
        ],
        breaks: &[
            |repo| repo.edit(SCHED_RS, |text| text.replace("        let at = 0;\n        if self.ready.is_empty() {", "        let at = self.ready.iter().count().saturating_sub(1);\n        if self.ready.is_empty() {")),
            |repo| repo.append("crates/kome/src/thread.rs", "fn forget(kernel: &mut Kernel, thread: ThreadId) {\n    if let Some(entry) = kernel.threads.get_mut(thread) {\n        entry.queued = None;\n    }\n}"),
            |repo| repo.append(SCHED_RS, "fn jump(kernel: &mut Kernel, thread: ThreadId) {\n    if let Some(entry) = kernel.threads.get_mut(thread) {\n        entry.turn = 0;\n    }\n}"),
            |repo| repo.append(MEM_RS, "fn shove(kernel: &mut Kernel, waiting: crate::runq::Waiting) {\n    let _ = kernel.ready.push(waiting);\n}"),
            |repo| repo.edit(MEM_RS, |text| text.replace("            self.hold_back(process)?;\n", "")),
            |repo| repo.edit(SCHED_RS, |text| text.replace("                self.let_in(process)?;\n", "")),
            |repo| repo.edit(HEAP_RS, |text| text.replacen("    for _ in 0..usize::BITS {", "    loop {", 1)),
            // 列の手順を runq.rs へ書き戻す (二つの列が別々の手順を持つ形へ戻す)。
            |repo| repo.append(RUNQ_RS, "fn sink(ready: &mut crate::store::List<Waiting>, at: usize) {\n    let _ = ready.swap(at, at.saturating_mul(2).saturating_add(1));\n}"),
            |repo| repo.append(DUE_RS, "fn rise(due: &mut crate::store::List<DueEntry>, at: usize) {\n    let _ = due.swap(at, at.saturating_sub(1) >> 1);\n}"),
        ],
    },
    Rule {
        id: "host-failed-final",
        about: "参照ホストは、kome か Personality の失敗を見つけたのと同じ錠の中で Failed に確定し、Failed の後は Personality を呼ばない (呼び口は Live だけで、Live は Failed では作れない)。Failed の後もホストの内側の後始末 (実行権の返却、文脈の回収、割り込み) は続け、残りの頼まれた仕事は unhandled に残す (レビュー d39ef85 §1.1)",
        check: host_failed_final,
        keeps: &[
            Keep { path: HOST_TESTS_RS_INNER, needle: "fn a_failed_personality_is_never_called_again() {", why: "実スレッド: 眠っていた worker の起床と with の後に、失敗した Personality を呼ばない", broken: "fn a_failed_personality() {" },
            Keep { path: HOST_TESTS_RS_INNER, needle: "fn a_failed_host_still_returns_permits_drops_contexts_and_delivers_interrupts() {", why: "実スレッド: 失敗する前から実行中だった worker は実行権を返し、stopped を呼ばない。割り込みと文脈の回収は続く", broken: "fn a_failed_host() {" },
            Keep { path: HOST_TESTS_RS_INNER, needle: "fn a_failing_stopped_is_final_for_every_worker() {", why: "実スレッド: stopped の失敗の後に、ほかの worker が Personality を呼ばない", broken: "fn a_failing_stopped() {" },
            Keep { path: LOOM_RS, needle: "fn a_failed_personality_is_never_called_again_by_another_worker() {", why: "Loom: 失敗した Personality を別の worker が呼び直す進み方が無い", broken: "fn a_failed_personality() {" },
            Keep { path: LOOM_SH, needle: "if RUSTFLAGS=\"--cfg loom --cfg host_fail_late\" cargo test -p kome-host-std --test loom --release --locked a_failed_personality_is_never_called_again_by_another_worker >\"$log\" 2>&1; then\n", why: "Loom が、失敗を錠を放した後に確定する誤りを見つけることを確かめる", broken: "if false; then\n" },
            Keep { path: SHUTTLE_RS, needle: "fn a_failed_personality_is_never_called_again_in_any_schedule() {", why: "Shuttle: 種から決まる回で失敗する Personality を、どの進み方でも呼び直さない", broken: "fn a_failed_personality() {" },
            Keep { path: SHUTTLE_SH, needle: "if RUSTFLAGS=\"--cfg shuttle --cfg host_fail_late\" \"${broken[@]}\" a_failed_personality_is_never_called_again_in_any_schedule >\"$log\" 2>&1; then\n", why: "Shuttle が、失敗を錠を放した後に確定する誤りを見つけることを確かめる", broken: "if false; then\n" },
            Keep { path: CAUGHT_RS, needle: "        let finished = finish_run(&mut state.kernel, run, stopped, &mut state.contexts);\n        state.checked(finished)\n", why: "実行権を返す失敗は、同じ錠の中で確定してから返す (worker の一周が `back.finish(..)?` で抜けてよいのはこのため)", broken: "        finish_run(&mut state.kernel, run, stopped, &mut state.contexts).map_err(HostFault::Kernel)\n" },
            Keep { path: CAUGHT_RS, needle: "                Err(fault) => return Ok(Turned::Failed(guard, fault)),\n", why: "追いつく途中の settle の失敗は Turned::Failed で返す (settle が確定済み。worker の一周が `self.catch_up(..)?` で抜けるのは錠が壊れたときだけ)", broken: "                Err(fault) => return Err(fault),\n" },
            Keep { path: CAUGHT_RS, needle: "        let settled = self.settle_phase(behind);\n        behind.state.checked(settled)\n", why: "settle の失敗は、返す前に同じ錠の中で確定する", broken: "        self.settle_phase(behind)\n" },
        ],
        breaks: &[
            |repo| repo.edit(HOST_RS, |text| text.replacen("                None => Ok(()),\n            };\n            state.checked(told)?;", "                None => state.personality.stopped(&mut state.kernel, &mut state.contexts, &ran),\n            };\n            state.checked(told)?;", 1)),
            |repo| repo.edit(HOST_RS, |text| text.replacen("            let permit = state.checked(granted)?;", "            let permit = granted?;", 1)),
            |repo| repo.edit(STAGE_RS, |text| text.replacen("    phase: Phase,\n", "    phase: Phase,\n    closed: bool,\n", 1)),
            |repo| repo.append(HOST_RS, "fn told<C, P: Personality<C>>(state: &mut State<C, P>, effect: Effect) -> Result<(), Error> { Personality::effect(&mut state.personality, &mut state.kernel, effect) }"),
            // 型の引数の関連関数の形 (`<P as Personality<C>>::effect`) で、Live を通さずに呼ぶ。
            |repo| repo.append(HOST_RS, "fn hand<C, P: Personality<C>>(p: &mut P, kernel: &mut Kernel, effect: Effect) -> Result<(), Error> { <P as Personality<C>>::effect(p, kernel, effect) }"),
            // 読むだけの口 (`personality()`) から、段階を確かめずに呼ぶ。
            |repo| repo.edit(CAUGHT_RS, |text| text.replacen("        let finished = finish_run(", "        let _ = state.personality().finished();\n        let finished = finish_run(", 1)),
            // `stage.live()` を呼び口を作る関数の外で使う。
            |repo| repo.append(HOST_RS, "impl<C, P> State<C, P> {\n    fn bypass(&mut self) -> bool { self.stage.live().is_some() }\n}"),
            // Live を State::live の外で作る。
            |repo| repo.append(HOST_RS, "fn gate<'a, C, P>(kernel: &'a mut Kernel, contexts: &'a mut Contexts<C>, personality: &'a mut P) -> Live<'a, C, P> { Live { kernel, contexts, personality } }"),
            // Stage の欄を外へ開ける。
            |repo| repo.edit(STAGE_RS, |text| text.replacen("    phase: Phase,\n    personality: P,\n}", "    phase: Phase,\n    pub(crate) personality: P,\n}", 1)),
            // Failed でも Personality を貸す。
            |repo| repo.edit(STAGE_RS, |text| text.replacen("            Phase::Failed(_) => None,\n", "            Phase::Failed(_) => Some(&mut self.personality),\n", 1)),
            // live の他に、Personality への書き換えられる参照を返す関数を足す。
            |repo| repo.edit(STAGE_RS, |text| text.replacen("    /// 終わるよう求める。", "    /// 書き換える。\n    pub(crate) fn personality_mut(&mut self) -> &mut P {\n        &mut self.personality\n    }\n\n    /// 終わるよう求める。", 1)),
            // 状態に終わりの真偽値を足す。
            |repo| repo.edit(HOST_RS, |text| text.replacen("    idle: u32,\n", "    idle: u32,\n    done: bool,\n", 1)),
            |repo| repo.edit(CAUGHT_RS, |text| text.replacen("        let finished = finish_run(", "        state.personality.finished();\n        let finished = finish_run(", 1)),
        ],
    },
    Rule {
        id: "host-single-writer",
        about: "参照ホストは錠の外でだけゲストを実行し、同期の部品を Loom と Shuttle に差し替えられる形で使い、Loom が小さな筋書きの進み方を全て、Shuttle が大きな筋書きを種から決まる進み方で試す",
        check: host_single_writer,
        keeps: &[
            Keep { path: HOST_RS, needle: "        let _waker = WakeOnUnwind { host: self };\n        // 番号の誤りと同じ番号の二人目は", why: "work は巻き戻しの見張りを置く (Personality の panic で、ホストを閉じて全員を起こす)", broken: "        // 番号の誤りと同じ番号の二人目は" },
            Keep { path: "crates/kome-host-std/tests/host.rs", needle: "fn a_panic_wakes_those_already_asleep_in_every_entry() {\n    use support::PanicAt;\n    for at in [PanicAt::Callback, PanicAt::Done, PanicAt::Effect, PanicAt::Executor, PanicAt::Stopped] {", why: "眠ってから panic させる順序で、全ての panic の場所を試す", broken: "fn a_panic_wakes_those_already_asleep_in_every_entry() {\n    use support::PanicAt;\n    for at in [PanicAt::Callback] {" },
            Keep { path: TESTS_RAN_SH, needle: "    if ! grep -q \"^test $name ... ok$\" \"$log\"; then\n", why: "書いてある検査が全て走ったことを照合する", broken: "    if false; then\n" },
            Keep { path: LOOM_SH, needle: "scripts/ci/tests-ran.sh crates/kome-host-std/tests/loom.rs \"$log\"\n", why: "Loom の検査が全て走ったことを照合する", broken: "" },
            Keep { path: SHUTTLE_SH, needle: "scripts/ci/tests-ran.sh crates/kome-host-std/tests/shuttle.rs \"$log\"\n", why: "Shuttle の検査が全て走ったことを照合する", broken: "" },
            Keep { path: SHUTTLE_SH, needle: "if RUSTFLAGS=\"--cfg shuttle --cfg loom_broken\" \"${broken[@]}\" any_schedule >\"$log\" 2>&1; then\n", why: "Shuttle が、知らせない誤りを見つけることを確かめる", broken: "if false; then\n" },
            Keep { path: SHUTTLE_SH, needle: "if KOME_SHUTTLE_SEED=\"$seed\" RUSTFLAGS=\"--cfg shuttle --cfg loom_broken\" \"${broken[@]}\" a_failing_seed_replays >\"$log\" 2>&1; then\n", why: "落ちた回を、種から再現できることを確かめる", broken: "if false; then\n" },
            Keep { path: HOST_RS, needle: "                    if changed {\n                        self.wake(state.behind(), before);\n                    }\n", why: "wait_until は、追いつく間に何か変わったときだけ起こす (何も変えずに起こすと、他の入口の知らせ忘れを代わりに知らせ、Shuttle の loom_broken が行き詰まらなくなる)", broken: "                    self.wake(state.behind(), before);\n" },
            Keep { path: SHUTTLE_RS, needle: "const SCHEDULES: usize = 50_000;\n", why: "試す進み方の数", broken: "const SCHEDULES: usize = 50;\n" },
            Keep { path: SHUTTLE_RS, needle: "        assert_eq!(first, again, \"種 {seed} の二度の実行で、記録が違う\");\n", why: "同じ種が同じ進み方を選ぶことを確かめる", broken: "" },
            Keep { path: SHUTTLE_RS, needle: "    assert_eq!(seen.into_iter().collect::<Vec<_>>(), all);\n", why: "筋書きが、確かめたい出来事の全てを通ることを確かめる", broken: "" },
            Keep { path: SHUTTLE_RS, needle: "                assert!(*code == whole || *code == KILLED,", why: "スレッドが台本を飛ばさず、繰り返さずに終わることを確かめる", broken: "                assert!(*code != 0," },
            Keep { path: SHUTTLE_RS, needle: "            state.kernel.audit().unwrap();\n", why: "筋書きの後に、Kernel の検査を通す", broken: "" },
            Keep { path: HOST_TESTS_RS, needle: "fn a_deadline_set_by_a_returning_worker_wakes_a_sleeping_one() {", why: "実スレッド: 実行権を返した worker が作った期限で、眠っている worker が起きる", broken: "fn a_deadline()" },
            Keep { path: HOST_TESTS_RS, needle: "fn a_deadline_at_the_current_time_fires_once_without_the_clock_moving() {", why: "実スレッド: 時計と kome の時刻が同じでも、今の時刻の期限と区切って残った期限を一度ずつ処理する", broken: "fn a_deadline_now()" },
            Keep { path: SHUTTLE_RS, needle: "        assert!(due.is_none_or(|due| due > now), ", why: "Shuttle: 錠を放した後に、今の時刻までの期限が残っていないことを確かめる", broken: "" },
            Keep { path: SHUTTLE_RS, needle: "                kernel.arm_timer(self.bell, kernel.now(), None)?;\n", why: "Shuttle: 台本が今の時刻にタイマを設定する", broken: "" },
            Keep { path: SHUTTLE_RS, needle: "        \"call:ring\",\n", why: "Shuttle: 今の時刻のタイマを設定する出来事を通る", broken: "" },
        ],
        breaks: &[
            |repo| repo.edit(HOST_RS, |text| text.replace("            drop(state);\n            let lent = run.permit().run();\n", "            let lent = run.permit().run();\n")),
            |repo| repo.append(HOST_RS, "fn other() -> std::sync::Mutex<u8> { std::sync::Mutex::new(0) }"),
            // 同期の部品を通した、二つ目の錠。
            |repo| repo.append(CAUGHT_RS, "pub(crate) struct Second { lock: crate::sync::Mutex<u8> }"),
            |repo| repo.append("crates/kome-host-std/src/store.rs", "use std::sync::atomic::AtomicBool;"),
            |repo| repo.append(HOST_RS, "fn back(kernel: &mut Kernel, permit: RunPermit) { let _ = kernel.relinquish(permit, kome::Stop::Trap, kome::Budget::new(0)); }"),
            |repo| repo.edit(LOOM_RS, |text| text.replace("    explore(2, 2, 0, Some(7));", "    explore(1, 2, 0, Some(7));")),
            |repo| repo.edit(LOOM_RS, |text| text.replace("    explore(2, 1, 1, Some(7));", "    explore(2, 1, 1, Some(5));")),
            |repo| repo.edit(LOOM_RS, |text| text.replace("        host.with(|state| state.kernel.unsuspend_thread(guest)).unwrap().unwrap();\n        host.wait_until", "        host.wait_until")),
            |repo| repo.edit(LOOM_RS, |text| text.replace("        support::check(&host, &made, yields);\n", "")),
            |repo| repo.edit(LOOM_SH, |text| text.replace("--cfg loom_broken", "")),
            |repo| repo.edit(LOOM_SH, |text| text.replace("if ! grep -q \"deadlock\" \"$log\"; then", "if false; then")),
            |repo| repo.edit("crates/kome-host-std/src/sync.rs", |text| text.replace("#[cfg(loom)]\n", "#[cfg(any())]\n")),
            |repo| repo.edit("crates/kome-host-std/src/sync.rs", |text| text.replace("#[cfg(shuttle)]\n", "#[cfg(any())]\n")),
            |repo| repo.edit(SHUTTLE_SH, |text| text.replace("if ! grep -q \"^deadlock! blocked tasks\" \"$log\"; then", "if false; then")),
            |repo| repo.edit(SHUTTLE_RS, |text| text.replace("    // 誰もホストを閉じない。", "    host.close().unwrap();\n    // 誰もホストを閉じない。")),
        ],
    },
    Rule {
        id: "bench-listed",
        about: "測定する操作は全て実行され、文書の表に載っている。記録と一つ前のコミットより遅くなっていないことを、基準の仕事との比で判定する",
        check: bench_listed,
        keeps: &[
            Keep { path: CI, needle: "          fetch-depth: 2\n", why: "test ジョブが、一つ前のコミットを取っていない (性能の判定が比べる相手)", broken: "" },
            Keep { path: BENCH_LIB, needle: "pub const LIMIT: f64 = 2.0;", why: "記録との比較の幅", broken: "pub const LIMIT: f64 = 200.0;" },
            Keep { path: BENCH_LIB, needle: "if ratio <= recorded * limit {", why: "記録の比の幅を超えたら、遅くなったと判定する (測れなかった値は収まったと見なさない)", broken: "if ratio <= recorded * limit || ratio.is_nan() {" },
            Keep { path: BENCH_LIB, needle: "pub const AGAINST_LIMIT: f64 = 1.15;", why: "一つ前のコミットとの比較の幅", broken: "pub const AGAINST_LIMIT: f64 = 9.0;" },
            Keep { path: BENCH_SH, needle: "cargo bench -p kome-bench --bench kernel --locked -- --gate docs/bench-gate.tsv\n", why: "記録と比べる", broken: "" },
            Keep { path: BENCH_SH, needle: "    if cargo bench -p kome-bench --bench kernel --locked -- --record \"$work/head.tsv\" --against \"$work/base.tsv\"; then", why: "今のコミットの最小値を足し込み、一つ前のコミットと比べる", broken: "    if true; then" },
            Keep { path: BENCH_SH, needle: "echo \"bench-gate: 六回ぶんの最小値でも、一つ前のコミット $base より遅い\" >&2\nexit 1\n", why: "測り足しても遅ければ失敗する", broken: "" },
            Keep { path: BENCH_LIB, needle: "if *least < *kept || kept.is_nan() { *least } else { *kept }", why: "測り足すときは、操作ごとに小さい方を残す", broken: "*least" },
            Keep { path: BENCH_SH, needle: "base=\"$(git rev-parse --verify 'HEAD^')\"\n", why: "一つ前のコミットが無ければ失敗する", broken: "base=\"$(git rev-parse --verify 'HEAD^')\" || exit 0\n" },
            Keep { path: BENCH_LIB, needle: "            None => Verdict::NotMeasured,", why: "記録にある操作を測っていなければ、失敗にする", broken: "            None => Verdict::Within(0.0, recorded)," },
            Keep { path: BENCH_LIB, needle: "        if gate_before.iter().any(|(known, before)| *known == name && now > before * AGAINST_LIMIT) {", why: "時間の記録の比を幅より大きく引き上げた操作だけを、一つ前のコミットとの比較から外す", broken: "        if gate_before.iter().any(|(known, before)| *known == name && now != *before) {" },
            Keep { path: BENCH_LIB, needle: "        let raised = counts_before.iter().any(|before| before.name == now.name && now.instructions > before.instructions * counts::COUNT_LIMIT);", why: "命令の数の記録を幅より大きく引き上げた操作 (受け入れた退行) を、一つ前のコミットとの時間の比較から外す", broken: "        let raised = false;" },
            Keep { path: BENCH_LIB, needle: "    fn an_operation_whose_instruction_record_was_raised_is_not_compared_with_the_previous_commit() {", why: "命令の数の記録で退行を受け入れたことを読む試験が無い (a9b01d6 のタイマの形)", broken: "    fn accepted_rows() {" },
            Keep { path: "crates/kome-bench/Cargo.toml", needle: "[[bin]]\nname = \"bench-accepted\"\npath = \"src/bin/bench-accepted.rs\"\nbench = false\n", why: "`cargo bench -- --smoke` などの引数が、測定でない実行ファイル (bench-accepted) にも渡って失敗する", broken: "" },
            Keep { path: BENCH_COUNTS_RS, needle: "pub const COUNT_LIMIT: f64 = 1.05;", why: "命令の数の記録との比較の幅", broken: "pub const COUNT_LIMIT: f64 = 5.0;" },
            Keep { path: BENCH_COUNTS_RS, needle: "Some(now) if now.allocations > record.allocations + 0.0005 => Counted::MoreAllocations(now.allocations, record.allocations),", why: "確保の数が少しでも増えたら、失敗にする", broken: "Some(now) if now.allocations > record.allocations + 1.0 => Counted::MoreAllocations(now.allocations, record.allocations)," },
            Keep { path: BENCH_COUNTS_RS, needle: "Some(now) if now.instructions <= record.instructions * limit => Counted::Within(now.instructions, record.instructions),", why: "命令の数が幅を超えたら、失敗にする (読めなかった数は収まったと見なさない)", broken: "Some(now) if now.instructions <= record.instructions * limit || now.instructions.is_nan() => Counted::Within(now.instructions, record.instructions)," },
            Keep { path: BENCH_COUNTS_RS, needle: "        verdicts.push((now.name.clone(), Counted::NotRecorded));\n", why: "記録に無い操作を測ったら、失敗にする (新しい測定は同じコミットで記録する)", broken: "" },
            Keep { path: BENCH_COUNTS_RS, needle: "\"--I1=32768,8,64\", \"--D1=32768,8,64\", \"--LL=8388608,16,64\"", why: "キャッシュの大きさを固定して、数が機械に左右されないようにする", broken: "\"--cache-sim=yes\"" },
            Keep { path: BENCH_LIB, needle: "            if !word.starts_with(\"ok\") {\n                failed = failed.saturating_add(1);\n            }\n", why: "数の判定で収まらなかった操作を数える", broken: "" },
            Keep { path: BENCH_RS, needle: "#[global_allocator]\nstatic COUNTING: kome_noalloc::Counting = kome_noalloc::Counting;\n", why: "測定の実行ファイルが、確保を数えるアロケータを使う", broken: "" },
        ],
        breaks: &[
            |repo| repo.edit(BENCH_RS, |text| text.replace("    timers(&bench);\n", "")),
            |repo| repo.edit(BENCH_MD, |text| text.replace("| 待機を始めて通知で起こす |", "| 待機 |")),
            |repo| repo.edit(BENCH_RS, |text| text.replace("\"64 バイトのメッセージを送って受け取る\"", "\"メッセージの往復\"")),
            |repo| repo.edit("crates/kome-bench/Cargo.toml", |text| text.replace("harness = false", "harness = true")),
            |repo| repo.edit(BENCH_GATE, |text| text.replace("タイマを仕掛けて期限まで進める\t", "タイマ\t")),
            |repo| repo.edit(BENCH_GATE, |text| text.replace("アドレスを引く (マッピング 128 個)\t", "# アドレスを引く (マッピング 128 個)\t")),
            |repo| repo.remove(BENCH_GATE),
            |repo| repo.remove(BENCH_COUNTS),
            |repo| repo.edit(BENCH_COUNTS, |text| text.replace("タイマを仕掛けて期限まで進める\t", "タイマ\t")),
            |repo| repo.edit(BENCH_COUNTS, |text| text.replace("\n基準の仕事\t", "\n# 基準の仕事\t")),
            |repo| repo.edit(BENCH_LIB, |text| text.replace("&least, reference, AGAINST_LIMIT, false)", "&least, reference, LIMIT, false)")),
            |repo| repo.edit(BENCH_SH, |text| text.replace(" docs/bench-gate.tsv \"$work/counts-before.tsv\" docs/bench-counts.tsv >", " docs/bench-gate.tsv \"$work/counts-before.tsv\" \"$work/counts-before.tsv\" >")),
            |repo| repo.edit(BENCH_RS, |text| text.replace("    if let Err(why) = bench.finish() {", "    if let Err(why) = Ok::<(), String>(()) {")),
        ],
    },
    Rule {
        id: "verus-kept",
        about: "Verus の証明を減らさず、確かめずに信じる定義を増やさず、証明した関数を実際に使う",
        check: verus_kept,
        keeps: &[
            Keep { path: MEM_RS, needle: "        lookup::containing(self.maps.as_slice(), addr).and_then(|at| self.maps.get(at))", why: "アドレスを引く経路が、証明した関数を使っていない", broken: "        self.maps.iter().find(|mapping| mapping.start <= addr && addr <= mapping.last)" },
            Keep { path: MEM_RS, needle: "        if !lookup::free_at(space.maps.as_slice(), place, last) {", why: "map が、入れられるかどうかを証明した関数で決めていない", broken: "        if space.maps.get(place).is_some_and(|next| next.start <= last) {" },
            Keep { path: MEM_RS, needle: "        lookup::first_ending_at_or_after(self.maps.as_slice(), addr)", why: "アドレスを引く経路が、証明した関数を使っていない", broken: "        self.maps.as_slice().partition_point(|mapping| mapping.last < addr)" },
            Keep { path: VERUS_SH, needle: "if [ -z \"$listed\" ] || [ \"$(proved \"$out/clean.json\")\" != \"$listed\" ]; then", why: "証明した関数が一覧とちょうど同じであることを確かめる", broken: "if false; then" },
        ],
        breaks: &[
            |repo| repo.edit(LOOKUP_RS, |text| {
                // `containing` の仕様を丸ごと取り除く。
                let (before, rest) = text.split_once("/// - 後: `addr` を含むマッピングの位置 @verus(containing)\n#[cfg_attr(verus_keep_ghost, verus_spec(found =>").unwrap_or((text, ""));
                let (_, after) = rest.split_once("))]\n").unwrap_or(("", ""));
                format!("{before}{after}")
            }),
            |repo| repo.edit(VERUS_TSV, |text| text.replace("kome::lookup::containing\tverified", "kome::lookup::contains\tverified")),
            |repo| repo.edit(VERUS_TSV, |text| text.replace("kome::lookup::joining_keeps_the_order\tlemma", "kome::lookup::joining_keeps_the_order\tverified")),
            |repo| repo.edit(LOOKUP_RS, |text| text.replace("pub proof fn removing_keeps_the_order(", "pub proof fn removing_is_fine(")),
            |repo| repo.edit(VERUS_SH, |text| text.replace(" || $2 == \"lemma\"", "")),
            |repo| repo.append(LOOKUP_RS, "#[cfg_attr(verus_keep_ghost, verus_verify(external_body), verus_spec(r => ensures r == 0))]\nfn zero() -> u64 { 0 }"),
            |repo| repo.append(LOOKUP_RS, "#[cfg(verus_keep_ghost)]\nverus! { proof fn anything() ensures false { assume(false); } }"),
            |repo| repo.append(LOOKUP_RS, &format!("#[cfg(verus_keep_ghost)]\nverus! {{ proof fn anything() ensures false {{ {}(); }} }}", ["ad", "mit"].concat())),
            |repo| repo.edit(LOOKUP_RS, |text| text.replace("pub(crate) fn verus_broken_lookup(", "pub(crate) fn lookup_twice(")),
            |repo| repo.edit(VERUS_SH, |text| text.replace(" --cfg verus_broken ", " ")),
            |repo| repo.remove(VERUS_TSV),
        ],
    },
    Rule {
        id: "kani-set",
        about: "Kani が確かめる関数の集合 (契約に @kani を持つ関数) は docs/kani-set.tsv とちょうど同じで、減らさず、席の勘定と Effect のキューの書き換えるメソッドは全て入る",
        check: kani_set,
        keeps: &[
            Keep { path: "scripts/ci/kani.sh", needle: "proof_files=(\"kome crates/kome/src/proofs.rs\" \"kome-host-std crates/kome-host-std/src/proofs.rs\" \"kome-trace crates/kome-trace/src/proofs.rs\")", why: "kani.sh が kome・参照ホスト・記録と再生の proofs.rs の全ての証明を動かす (集合の関数が挙げる証明は全て動く)", broken: "proof_files=(\"kome /dev/null\")" },
            Keep { path: "scripts/ci/kani.sh", needle: "mapfile -t found < <(grep -A3 '^#\\[kani::proof\\]' \"$file\"", why: "kani.sh が証明のファイルの全ての証明を数える", broken: "mapfile -t found < <(grep -A3 '^#\\[kani::proof\\]' /dev/null" },
        ],
        breaks: &[
            // 中断の要求を外す関数を、証明を残したまま集合から外す (レビュー e1a4c2c §2.5 の後に起きたこと)。
            unkani_cancel,
            // 一覧からも一緒に外す。下限が止める。
            |repo| {
                unkani_cancel(repo);
                repo.edit(KANI_SET, |text| text.lines().filter(|line| !line.starts_with("Effects::cancel_interrupt\t")).map(|line| format!("{line}\n")).collect());
            },
            // 一覧に無い関数に @kani を書く。
            kani_queued,
            // 挙げる証明を一覧と食い違わせる。
            |repo| repo.edit(KANI_SET, |text| text.replace("\tcancelling_an_interrupt_drops_only_that_request,", "\tpolling_an_interrupt_keeps_its_seat,")),
            // 席の勘定を書き換えるメソッドを、証明なしで足す。
            |repo| repo.edit(EFFECT_RS, |text| text.replacen("impl Effects {\n", "impl Effects {\n    /// 予約を捨てる。\n    ///\n    /// # 契約\n    /// - 後: 予約が 0\n    /// - 変える: self.seats\n    pub(crate) fn drop_promises(&mut self) {\n        self.seats = Seats::new(self.seats.limit());\n    }\n\n", 1)),
            // 集合を増やしたのに下限を上げない (次に外したとき止まらなくなる)。
            |repo| {
                kani_queued(repo);
                repo.edit(KANI_SET, |text| format!("{text}Effects::queued\tcrates/kome/src/effect.rs\tpolling_an_interrupt_keeps_its_seat\n"));
            },
            // 一覧が無い。
            |repo| repo.remove(KANI_SET),
        ],
    },
    Rule {
        id: "refinements-kept",
        about: "篩型 (Flux) の仕様を減らさず、書いた仕様は必ず確かめ、確かめずに信じる定義を増やさない",
        check: refinements_kept,
        keeps: &[
            Keep { path: "crates/kome/src/lib.rs", needle: "#[cfg(flux)]\nextern crate flux_core;", why: "Flux で確かめるときに flux_core を読み込まないと、checked_add などの結果が分からず仕様が通らない", broken: "" },
            Keep { path: FLUX_SH, needle: "export PATH=\"$sysroot/bin:$PATH\"\n", why: "cargo-flux を sysroot から探す (CI がキャッシュから戻すのは sysroot だけ)", broken: "" },
        ],
        breaks: &[
            |repo| repo.edit(ADDR_RS, |text| text.replacen("    #[cfg_attr(flux, flux::spec(fn(GuestRange[@range], GuestRange[@other]) -> bool[range.start <= other.last && other.start <= range.last]))]\n", "", 1)),
            |repo| repo.edit(ID_RS, |text| text.replacen("#[cfg_attr(flux, flux::spec(", "#[cfg_attr(flux, flux::trusted)]\n    #[cfg_attr(flux, flux::spec(", 1)),
            |repo| repo.append("crates/kome/src/time.rs", "#[cfg_attr(flux, flux::spec(fn(a: u64) -> u64[a]))]\nfn same(a: u64) -> u64 { a }"),
            |repo| repo.append(TIMER_RS, &format!("#[cfg_attr(flux, flux::{}nore)]\nfn unseen() {{}}", "ig")),
            |repo| repo.edit(KOME_MANIFEST, |text| text.replace("include = [\"src/**/*.rs\"]", "include = [\"src/addr.rs\"]")),
            |repo| repo.edit("crates/kome-host-std/Cargo.toml", |text| text.replace("[package.metadata.flux]\nenabled = true", "[package.metadata.flux]\nenabled = false")),
            |repo| repo.edit("crates/kome-trace/src/lib.rs", |text| text.replace("fn flux_broken_trace(", "fn trace_twice(")),
            |repo| repo.edit("crates/kome-host-std/src/store.rs", |text| text.replacen("    pub const fn new() -> FlatStore {", &format!("    #[cfg_attr(flux, flux::{}nore)]\n    pub const fn new() -> FlatStore {{", "ig"), 1)),
            |repo| repo.edit(FLUX_SH, |text| text.replace("broken flux_trace_broken kome-trace crates/kome-trace/src\n", "")),
            |repo| repo.edit(KOME_MANIFEST, |text| text.replace("check-overflow = \"strict\"\n", "")),
            |repo| repo.edit(KOME_MANIFEST, |text| text.replace("[package.metadata.flux]\nenabled = true", "[package.metadata.flux]\nenabled = false")),
            |repo| repo.edit(EFFECT_RS, |text| text.replace("    fn flux_broken_room(", "    fn room_twice(")),
            |repo| repo.edit(FLUX_SH, |text| text.replace(" --cfg $1\"", "\"")),
            |repo| repo.edit(FLUX_SH, |text| text.replace("        exit 1\n", "")),
            |repo| repo.remove(FLUX_TSV),
        ],
    },
    Rule {
        id: "backend-boundary",
        about: "backend との境界は公開の問い合わせだけで書き、決定的シミュレーションは通知とアクセスの結果をモデルと比べる",
        check: backend_boundary,
        keeps: &[
            Keep { path: SIM_RS, needle: "        self.check_space(process)?;\n        self.check_shadow(process)\n    }", why: "アドレス空間を変えた後の確認が、通知の結果 (check_shadow) まで見ていない", broken: "        self.check_space(process)\n    }" },
            Keep { path: BACKEND_RS, needle: "    walk(kernel, process, addr, data.len(), Access::Write, |_, _, _| Ok(()))?;\n", why: "書き込みは、範囲の全体が書けることを先に確かめる", broken: "" },
            Keep { path: SIM_RS, needle: "if dropped.bytes != code || dropped.forgotten != 0 {", why: "捨てさせたコードの範囲を、モデルのページから引いたものと比べる", broken: "if dropped.forgotten != 0 {" },
            Keep { path: SIM_RS, needle: "        if seen != *model {", why: "通知から組み立てたアドレス空間をモデルと比べる", broken: "        if false {" },
            Keep { path: SIM_RS, needle: "if fault.addr() == GuestAddr::new(addr) && fault.kind() == kind =>", why: "アクセスの失敗の位置と種類をモデルと比べる", broken: "if fault.kind() == kind =>" },
            Keep { path: SIM_RS, needle: "} else if read.get(at).copied() != Some(self.content.byte(*backing, *offset)) {", why: "読んだ内容をモデルと比べる", broken: "} else if false {" },
        ],
        breaks: &[
            |repo| repo.append(BACKEND_RS, "fn peek(kernel: &Kernel) -> u64 { kernel.backing_bytes }"),
            |repo| repo.edit(BACKEND_RS, |text| text.replace("|shown_in, range| code.invalidate(shown_in, range));", "|shown_in, range| if shown_in == process { code.invalidate(shown_in, range) });")),
            |repo| repo.edit(BACKEND_RS, |text| text.replace("    let mut written = Ok(());\n    walk(", "    let mut written = Ok(());\n    written.map_err(AccessError::Host)?;\n    walk(")),
            |repo| repo.edit(SIM_TESTS_RS, |text| text.replace("\"code:dropped-alias\", ", "")),
            |repo| repo.edit(SIM_RS, |text| text.replacen("self.space_changed(process, false)?;", "self.check_space(process)?;", 1)),
        ],
    },
    Rule {
        id: "fast-path",
        about: "速い経路の表は、項目の並びを決め、列を動かさず、変更の通知で消す。決定的シミュレーションが、表に当たるアドレスをモデルと比べる",
        check: fast_path,
        keeps: &[
            Keep { path: FAST_RS, needle: "#[repr(C)]\n#[derive(Clone, Copy, Debug, PartialEq, Eq)]\npub struct TlbEntry<W> {\n    read: W,\n    write: W,\n    addend: W,\n}", why: "項目の並び (read、write、addend) は、変換したコードが直接読むので決まっている", broken: "#[derive(Clone, Copy, Debug, PartialEq, Eq)]\npub struct TlbEntry<W> {\n    read: W,\n    write: W,\n    addend: W,\n}" },
            Keep { path: FAST_RS, needle: "const _: () = assert!(core::mem::offset_of!(TlbEntry<u32>, write) == 4 && core::mem::offset_of!(TlbEntry<u32>, addend) == 8);", why: "32 ビットの項目の並びを、コンパイル時に確かめる", broken: "" },
            Keep { path: FAST_MODEL_RS, needle: "            if !self.writable.get(&process).is_some_and(|pages| pages.contains(&spot)) {", why: "速い経路で書ける頁が、書かれた頁に入っていることを確かめる", broken: "            if false {" },
            Keep { path: FAST_MODEL_RS, needle: "        if count != seen.len() || seen != writable || !wrote.is_subset(&seen) {", why: "取り出した書かれた頁を、モデルと比べる", broken: "        if false {" },
            Keep { path: SIM_RS, needle: "        self.fast.check(&self.spaces, PAGES.saturating_add(4))?;\n", why: "操作のたびに、全ての表の全ての頁をモデルと比べる", broken: "" },
            Keep { path: SIM_RS, needle: "                self.fast.restored();\n", why: "復元の後に、表を空にする", broken: "" },
            Keep { path: SIM_TESTS_RS, needle: "        \"fast:code-not-written\",\n", why: "決定的シミュレーションが、変換したコードの頁への書き込みに到達することを確かめる", broken: "" },
            Keep { path: MEMORY_MD, needle: "検査: lint `fast-path`。", why: "速い経路の約束と検査の対応が文書にある", broken: "" },
            Keep { path: FAST_RS, needle: "    fn code_pages_refuse_a_page_of_another_granule() {", why: "粒度の違う頁の受け渡しの試験", broken: "    fn other_granule() {" },
            Keep { path: FAST_MODEL_RS, needle: "        if self.wide.contains(&process) {\n            return Err(format!(\"MEM-4: 粒度の違う", why: "粒度の違う表に当たる項目が無いことを確かめる", broken: "        if false {\n            return Err(format!(\"MEM-4: 粒度の違う" },
            Keep { path: SIM_TESTS_RS, needle: "        \"fast:wide-table\",\n", why: "決定的シミュレーションが、粒度の違う表へのアクセスに到達することを確かめる", broken: "" },
            Keep { path: FAST_RS, needle: "        let at = self.by_backing.as_slice().binary_search_by(|placed| placed.backing.cmp(&backing)).ok()?;\n        self.by_backing.get(at)\n", why: "表を埋めるたびに引く実体の置き場所は、ID の索引の二分探索で引く (台帳の全てを見ると実体の数に比例する。レビュー 38ccff8 §P1)", broken: "        self.placed.iter().find(|placed| placed.backing == backing)\n" },
            Keep { path: FAST_RS, needle: "    fn the_layout_finds_every_backing_by_its_id_after_any_order_of_changes() {", why: "索引と位置の台帳が食い違わない試験", broken: "    fn layout_index() {" },
            Keep { path: BENCH_RS, needle: "\"表の項目を埋める (台帳に実体 1024 個)\"", why: "台帳に実体が多いときの埋める手数を測り、実体の数に比例する退行を判定で捕まえる", broken: "\"表の項目を埋める\"" },
            Keep { path: FAST_RS, needle: "    fn a_table_that_missed_a_change_empties_itself_before_it_is_used() {", why: "取りこぼした変更で表が空になる試験 (レビュー 38ccff8 §B)", broken: "    fn missed() {" },
            Keep { path: SIM_RS, needle: "                        Reached::At(..) => return Err(format!(\"MEM-4: 変換したコードの頁 {start:#x} への書き込みが速い経路に載った\")),", why: "決定的シミュレーションが、変換した直後のコードの頁への書き込みを試す", broken: "                        Reached::At(..) => {}" },
        ],
        breaks: &[
            |repo| repo.append(FAST_RS, "impl<W: TlbWord> SoftTlb<W> {\n    fn grow(&mut self) {\n        self.entries.reserve(1).ok();\n    }\n}"),
            |repo| repo.edit(FAST_RS, |text| text.replace("        for entry in self.entries.iter_mut() {\n            entry.write = W::NEVER;\n        }", "        self.entries = List::new();")),
        ],
    },
    Rule {
        id: "fault-kinds",
        about: "権限によるアクセスの失敗の種類 (権限なし、見張り、書き込み時の複製) は fault_of だけが決め、基準の経路と速い経路の引き当てがそれを使う。速い経路の表は、見張りと書き込み時の複製の頁に当てない",
        check: fault_kinds,
        keeps: &[
            Keep { path: MEM_RS, needle: "        let MapSource::Backing { backing, offset } = mapping.source else { return fault(MemFaultKind::Reserved) };\n        if let Some(kind) = fault_of(mapping.prot, access) {", why: "基準の経路 (translate) は、権限による失敗を fault_of で決める", broken: "        let MapSource::Backing { backing, offset } = mapping.source else { return fault(MemFaultKind::Reserved) };\n        if let Some(kind) = (!mapping.prot.allows(access)).then_some(MemFaultKind::Unmapped) {" },
            Keep { path: MEM_RS, needle: "            return fault(MemFaultKind::Reserved);\n        }\n        if let Some(kind) = fault_of(mapping.prot, access) {", why: "速い経路の引き当て (fast_lookup) は、基準の経路と同じ fault_of で決める", broken: "            return fault(MemFaultKind::Reserved);\n        }\n        if let Some(kind) = (!mapping.prot.allows(access)).then_some(MemFaultKind::Unmapped) {" },
            Keep { path: MEM_RS, needle: "        if reaches_behind_guard(prot, access) { Some(MemFaultKind::Guarded) } else { Some(MemFaultKind::Denied) }", why: "見張りは下の権限が許すアクセスだけを止め、許さないアクセスは権限なしにする (Windows の PAGE_GUARD)", broken: "        if true { Some(MemFaultKind::Guarded) } else { Some(MemFaultKind::Denied) }" },
            Keep { path: FAST_RS, needle: "readable: prot.allows(Access::Read), writable: prot.allows(Access::Write) };", why: "速い経路の表は、許すアクセスにだけ当てる (見張りの頁と、書き込み時の複製への書き込みは基準の経路へ落ちる)", broken: "readable: true, writable: !prot.is_copy_on_write() };" },
            Keep { path: ADDR_RS, needle: "            Access::Write => Prot { write: true, copy: false, ..self },", why: "書き込みを足すと、書き込み時の複製の印は外れる (二つが同時に立たない)", broken: "            Access::Write => Prot { write: true, ..self }," },
            Keep { path: TESTS_RS, needle: "fn guarded_and_copy_on_write_pages_fault_with_their_own_kinds() {", why: "見張りと書き込み時の複製の失敗の種類を、実際のマッピングで確かめる", broken: "fn guarded_pages() {" },
        ],
        breaks: &[
            |repo| repo.edit(MEM_RS, |text| text.replace("        let Some(mapping) = space.at(addr.get()) else { return fault(MemFaultKind::Unmapped) };\n        let MapSource::Backing", "        let Some(mapping) = space.at(addr.get()) else { return fault(MemFaultKind::Denied) };\n        let MapSource::Backing")),
            |repo| repo.edit(FAST_RS, |text| text.replacen("use crate::store::List;\n", "use crate::store::List;\nconst JUDGED: MemFaultKind = MemFaultKind::CopyOnWrite;\n", 1)),
        ],
    },
    Rule {
        id: "lean-kept",
        about: "Lean の証明は抜け道を使わず、一覧の定理が実在し、モデルを実行して実装と比べる",
        check: lean_kept,
        keeps: &[
            Keep { path: LEAN_LAKEFILE, needle: "[leanOptions]\nwarningAsError = true\n", why: "Lean の警告 (証明の穴を含む) を失敗にする", broken: "" },
            Keep { path: LEAN_SH, needle: "        echo \"#print axioms Kome.$module.$name\" >>\"$audit\"\n", why: "全ての定理について、頼っている公理を Lean に出させる", broken: "" },
            Keep { path: LEAN_SH, needle: "if [ -n \"$other\" ]; then\n", why: "標準の公理以外に頼る定理があれば失敗する", broken: "if [ -z \"$other\" ]; then\n" },
            Keep { path: LEAN_SH, needle: "if ! grep -q '^lean: .*Lean のモデルと実装の動きを照合した$' <<<\"$out\"; then\n", why: "モデルと実装を照合した行が出たことまで見る", broken: "if false; then\n" },
            Keep { path: LEAN_TESTS_RS, needle: "        if model != real {\n", why: "モデルの出力と実装の動きを、一行ずつ比べる", broken: "        if false {\n" },
            Keep { path: LEAN_TESTS_RS, needle: "    assert_eq!(got.len(), expected.len(), \"行の数が違う\");\n", why: "モデルが全ての操作に答えたことを確かめる", broken: "" },
            Keep { path: LEAN_TESTS_RS, needle: "    let all = [\"mapped\", \"overlap\", \"done\", \"protected\", \"uncovered\", \"filled\", \"fault\", \"slow\", \"translated\", \"dirty\", \"dirty+\"];\n", why: "突き合わせが、全ての種類の結果を通ることを確かめる", broken: "    let all: [&str; 0] = [];\n" },
            Keep { path: LEAN_TLB, needle: "theorem a_hit_is_allowed_after_any_operations (slots : Nat) (ops : List Op) (p page : Nat) (write : Bool)\n", why: "表に当たるアクセスが許されていることを、全ての操作の列について言う", broken: "theorem a_hit_is_allowed_after_some_operations (slots : Nat) (ops : List Op) (p page : Nat) (write : Bool)\n" },
            Keep { path: IO_RS, needle: "        crate::tests::golden(\"lean/Kome/IoTable.lean\", &lean_table());\n", why: "Lean が使う I/O の表が、io_step から書き出したものと一致することを確かめる", broken: "" },
            Keep { path: LEAN_IO, needle: "theorem an_io_settles_at_most_once (s : IoState) (es : List IoEvent) : count settles s es ≤ 1 :=\n", why: "終端が多くて一度であることを、全ての出来事の列について言う", broken: "theorem an_io_settles_at_most_once (s : IoState) (es : List IoEvent) : count settles s es ≤ 2 :=\n" },
            Keep { path: LEAN_IO, needle: "import Kome.IoTable\n", why: "証明が、実装から生成した表を使う", broken: "" },
            Keep { path: LEAN_MD, needle: "lint `lean-kept`", why: "Lean の使い方と検査の対応が文書にある", broken: "lint" },
        ],
        breaks: &[
            |repo| repo.append(LEAN_TLB, "theorem hole : False := by\n  sorry\n"),
            |repo| repo.append(LEAN_TLB, "axiom handy : ∀ s : State, Ok s\n"),
            |repo| repo.append(LEAN_MIRROR, "theorem quick : 2 + 2 = 4 := by native_decide\n"),
            |repo| repo.edit(LEAN_TLB, |text| text.replace("namespace Kome.Tlb", "namespace Kome.Table")),
            |repo| repo.edit(LEAN_TSV, |text| text.replace("Kome.Tlb.ok_run\t", "Kome.Tlb.ok_walk\t")),
            |repo| repo.edit(LEAN_TSV, |text| text.replace("Kome.Tlb.ok_run\tMEM-4\t", "Kome.Tlb.ok_run\tMEM-9\t")),
            |repo| repo.edit(LEAN_TSV, |text| text.replace("Kome.Io.an_io_never_goes_back\t", "Kome.Io.an_io_goes_forward\t")),
            |repo| repo.edit(LEAN_TOOLCHAIN, |_| "leanprover/lean4:v4.35.0\n".to_owned()),
            |repo| repo.remove(LEAN_TSV),
        ],
    },
    Rule {
        id: "permit-returned",
        about: "実行権を値で受け取る公開の操作は、受理しなかった実行権を返す",
        check: permit_returned,
        keeps: &[
        ],
        breaks: &[
            |repo| repo.edit("crates/kome/src/sched.rs", |text| text.replace(") -> Result<ThreadFate, NotRelinquished> {", ") -> Result<ThreadFate, Error> {")),
            |repo| repo.append(KERNEL_RS, "impl Kernel {\n    /// 捨てる。\n    pub fn discard(&mut self, permit: crate::sched::RunPermit) -> Result<(), Error> {\n        drop(permit);\n        Ok(())\n    }\n}"),
        ],
    },
    Rule {
        id: "stale-at-lookup",
        about: "古い ID と別インスタンスの ID の区別は、表を引く一か所 (id.rs) だけが行う",
        check: stale_at_lookup,
        keeps: &[],
        breaks: &[
            |repo| repo.append(KERNEL_RS, "fn looked(kernel: &Kernel, thread: ThreadId) -> Result<(), Error> {\n    kernel.threads.get(thread).map(|_| ()).ok_or(Error::Stale(crate::id::Tag::Thread))\n}"),
            |repo| repo.edit("crates/kome/src/id.rs", |text| text.replace(STALE_OR_FOREIGN, "Error::Stale(K::TAG)")),
            |repo| repo.edit("crates/kome/src/id.rs", |text| text.replace("slot.generation == id.generation && slot.issuer == id.issuer", "slot.generation == id.generation")),
            |repo| repo.edit("crates/kome/src/id.rs", |text| text.replacen(ISSUER_GUARD, "if slot.generation != id.generation {", 1)),
        ],
    },
    Rule {
        id: "foreign-ids-tested",
        about: "ID を受け取る全ての操作と問い合わせの全ての引数に、別インスタンスの ID を渡す試験がある",
        check: foreign_ids_tested,
        keeps: &[],
        breaks: &[
            |repo| repo.edit(TESTS_RS, |text| text.replace("        Input::RetainObject(p, fo),\n", "")),
            |repo| repo.edit(TESTS_RS, |text| text.replace("        Input::PrepareIo(p, IoLinks::NONE.with_notify(fo)),\n", "")),
            |repo| repo.edit(TESTS_RS, |text| text.replace("    assert_eq!(k.io_outcome(fio), Err(Error::Foreign));\n", "")),
            |repo| repo.edit(INPUT_RS, |text| text.replace("    PollEffect,\n}", "    PollEffect,\n    /// 新しい操作。\n    Fresh(ObjectId),\n}")),
            |repo| repo.append(KERNEL_RS, "impl Kernel {\n    /// 新しい問い合わせ。\n    pub fn weight(&self, object: crate::id::ObjectId) -> Result<u64, Error> {\n        self.signal_count(object)\n    }\n}"),
            |repo| repo.edit(TESTS_RS, |text| text.replace(FOREIGN_REPLY, "let _ = own.k.apply(input);")),
        ],
    },
    Rule {
        id: "checked-insert",
        about: "試験の道具は、重複を拒否する前に既存の値を置き換えない",
        check: checked_insert,
        keeps: &[],
        breaks: &[
            |repo| repo.edit("crates/kome-testkit/src/host.rs", |text| text.replace("match self.memory.entry(backing) {", "match self.memory.insert(backing, vec![0; len]) {")),
            |repo| repo.edit(SIM_RS, |text| text.replace("self.blocked.insert(thread, Waiting { targets, mode, deadline });", "if self.blocked.insert(thread, Waiting { targets, mode, deadline }).is_some() { return Err(String::new()); }")),
        ],
    },
    Rule {
        id: "advance-bounded",
        about: "一度の advance の仕事には目安があり、呼び出し側は残りが無くなるまで呼び直す",
        check: advance_bounded,
        keeps: &[
            Keep { path: TIMER_RS, needle: "#[must_use = \"more() が真なら", why: "Advanced を捨てても警告が出ない (#[must_use] が無い)", broken: "#[doc = \"more() が真なら" },
            Keep { path: SIM_RS, needle: "        .with_advance_batch(NonZeroU32::MIN.saturating_add(1))\n", why: "決定的シミュレーションが、advance が区切って返る経路を通らない (目安を小さくする)", broken: "" },
        ],
        breaks: &[
            |repo| repo.edit(TIMER_RS, |text| text.replace("if taken >= batch && last != Some(entry.at) {", "if false {")),
            |repo| repo.edit(TIMER_RS, |text| text.replace("if taken >= batch && last != Some(entry.at) {", "if taken >= batch {")),
            |repo| repo.edit("crates/kome-testkit/tests/headless.rs", |text| text.replace("while self.keeper.advance(&mut self.k, to).unwrap().more() {}", "let _ = self.keeper.advance(&mut self.k, to).unwrap();")),
            |repo| repo.edit(SIM_RS, |text| text.replace("if !advanced.more() {", "if true {")),
        ],
    },
    Rule {
        id: "docs-current",
        about: "文書が名指しする不変条件・規則・ファイルが実在し、台帳の全項目が責務の表にある",
        check: docs_current,
        keeps: &[],
        breaks: &[
            |repo| repo.edit(ARCHITECTURE_MD, |text| text.replace("| TIME-1 |", "| |")),
            |repo| repo.edit(ARCHITECTURE_MD, |text| text.replace("lint `no-globals`", "lint `no-statics`")),
            |repo| repo.edit(ARCHITECTURE_MD, |text| text.replace("`wait.rs`", "`waiting.rs`")),
            |repo| repo.edit(ARCHITECTURE_MD, |text| text.replace("| IO-1 |", "| IO-7 |")),
            |repo| repo.remove(MEMORY_MD),
        ],
    },
    Rule {
        id: "lines-covered",
        about: "kome の全ての行を試験が通る。通らない行は、代わりに確かめているものを docs/uncovered.tsv に載せたものだけ",
        check: lines_covered,
        keeps: &[
            Keep { path: COVER_SH, needle: "export RUSTFLAGS=\"-C instrument-coverage\"\n", why: "通った行を数える", broken: "" },
            Keep { path: COVER_SH, needle: "cargo test --workspace --locked\n", why: "全ての試験を走らせて測る", broken: "cargo test -p kome --lib --locked\n" },
            Keep { path: COVER_SH, needle: "--sources \"$PWD/crates/kome/src\"", why: "kome の全てのファイルを測る", broken: "--sources \"$PWD/crates/kome/src/addr.rs\"" },
            Keep { path: COVER_SH, needle: "cargo run -q --locked -p kome-lint -- cover \"$out/kome.lcov\"\n", why: "測った結果を一覧と照合する", broken: "" },
            Keep { path: COVER_RS, needle: "if *count != 0 || *number >= until {", why: "一度も通らなかった行を一つずつ調べる", broken: "if *count != 0 || *number >= until || true {" },
            Keep { path: COVER_RS, needle: "if !used.contains(&entry.line) {", why: "通るようになった行を一覧に残さない", broken: "if false {" },
            Keep { path: COVER_RS, needle: "if why.chars().count() < 12 {", why: "代わりに確かめているものを書かせる", broken: "if false {" },
        ],
        breaks: &[
            |repo| repo.remove(cover::UNCOVERED),
            |repo| repo.append(cover::UNCOVERED, "crates/kome/src/backend.rs\tNone => Ok(()),"),
            |repo| repo.append(cover::UNCOVERED, "crates/kome/src/none.rs\tlet x = 1;\t# 無いファイルの行を載せても、何も確かめていない"),
            |repo| repo.append(cover::UNCOVERED, "crates/kome/src/backend.rs\tlet nothing = here;\t# 無い行を載せても、何も確かめていない"),
            |repo| repo.append(cover::UNCOVERED, "crates/kome/src/wait.rs\treturn Err(Error::Broken(Invariant::WaitOnce));\t# 不変条件が破れたときの返事は、載せなくてよい"),
        ],
    },
    Rule {
        id: "dup",
        about: "同じコードを二度書かない (意図した写しは docs/dup-known.tsv に理由つきで載せる)",
        check: dup_free,
        keeps: &[],
        breaks: &[
            // 関数をそのまま写す。
            |repo| repo.append(TIMER_RS, &format!("{DUP_FN}{}", DUP_FN.replace("dup_first", "dup_second"))),
            // 局所の名前だけを変えて写す。
            |repo| repo.append(TIMER_RS, &format!("{DUP_FN}{}", DUP_FN.replace("dup_first", "dup_second").replace("total", "sum").replace("entry", "each"))),
            // 続いた文を、別の関数の中へ写す。
            |repo| repo.append(TIMER_RS, &format!("{DUP_FN}{}", DUP_FN.replace("dup_first(", "dup_longer(third: u64, ").replace("    total\n}", "    total.saturating_add(third)\n}"))),
            // 同じ表を二つ持つ。
            |repo| repo.append(TIMER_RS, DUP_TABLE),
            // 同じ文字列を二度書く。
            |repo| repo.append(TIMER_RS, "fn dup_said() -> &'static str {\n    \"同じ説明の文を二か所に書くと、片方だけが直される日が来る。そうなる前に、名前を付けた定数にして一か所へ置く\"\n}\nfn dup_said_again() -> &'static str {\n    \"同じ説明の文を二か所に書くと、片方だけが直される日が来る。そうなる前に、名前を付けた定数にして一か所へ置く\"\n}"),
            // スクリプトの行を写す。
            |repo| repo.edit(TEST_SH, |text| format!("{text}\n{text}")),
            // CI の手順を、共通の Action を使わずにジョブへ書く。
            |repo| repo.edit(CI, |text| text.replace("      - uses: ./.github/actions/rust\n        with:\n          key: lint\n", "      - run: rustup show active-toolchain\n      - run: cargo --version\n      - run: rustc --version\n      - run: uname -a\n").replace("      - uses: ./.github/actions/rust\n        with:\n          key: loom\n", "      - run: rustup show active-toolchain\n      - run: cargo --version\n      - run: rustc --version\n      - run: uname -a\n")),
            // 一覧に、もう無い写しが残る。
            |repo| repo.append(dup::KNOWN, "exact\tcrates/kome/src/timer.rs#gone\tcrates/kome/src/io.rs#gone\t# 試験が実装と独立に持つ答えなので二つ持つ"),
            // 一覧に理由が無い。
            |repo| repo.edit(dup::KNOWN, |text| text.lines().map(|line| line.split("\t# ").next().unwrap_or(line)).collect::<Vec<_>>().join("\n")),
            // 一覧から行を消す。
            |repo| repo.edit(dup::KNOWN, |text| text.lines().filter(|line| line.starts_with('#')).collect::<Vec<_>>().join("\n")),
        ],
    },
    Rule {
        id: "ci-required",
        about: "CI は全ての検証を実行し、失敗を見逃さない",
        check: ci_required,
        keeps: &[],
        breaks: &[
            |repo| repo.edit(CI, |text| text.replace("scripts/ci/kani.sh", "true")),
            |repo| repo.edit(CI, |text| text.replace("--manifest-path checks/noalloc/Cargo.toml", "-p kome")),
            |repo| repo.edit(CI, |text| text.replace("scripts/ci/test.sh", "cargo test -p kome")),
            |repo| repo.edit(TEST_SH, |text| text.replace("cargo run -q --locked -p kome-lint -- ran \"$log\"\n", "")),
            |repo| repo.edit(TEST_SH, |text| text.replace("cargo test --workspace --locked", "cargo test -p kome --locked")),
            |repo| repo.edit(TEST_SH, |text| text.replace("set -euo pipefail", "set -eu")),
            |repo| repo.edit(CI, |text| text.replace("--target wasm32v1-none", "")),
            |repo| repo.edit(CI, |text| text.replacen("timeout-minutes:", "continue-on-error: true\n    timeout-minutes:", 1)),
            |repo| repo.edit(CI, |text| text.replace("cancel-in-progress: false", "cancel-in-progress: true")),
            |repo| repo.edit(CI, |text| text.replacen("actions/checkout@", "actions/checkout@v4 # ", 1)),
            |repo| repo.append("scripts/ci/tla.sh", "cargo fmt --all"),
            |repo| repo.append("scripts/ci/kani.sh", "echo \"$out\" | grep -q ok"),
            |repo| repo.append(".github/workflows/extra.yml", "jobs:\n  a:\n    steps:\n      - run: npm install"),
            |repo| repo.edit(CI, |text| text.replace("run: scripts/ci/test.sh", "run: echo scripts/ci/test.sh")),
            |repo| repo.edit(CI, |text| text.replace("run: cargo test --locked --manifest-path", "run: echo cargo test --locked --manifest-path")),
            |repo| repo.edit(CI, |text| text.replace("      - name: kome-lint\n", "      - name: kome-lint\n        if: false\n")),
            |repo| repo.edit(CI, |text| text.replace("      - name: kani\n        run:", "      - name: kani\n        shell: echo {0}\n        run:")),
            |repo| repo.edit(CI, |text| text.replace("    name: tla\n", "    name: tla\n    if: github.event_name == 'schedule'\n")),
            |repo| repo.append(CI, "defaults:\n  run:\n    shell: echo {0}"),
            |repo| repo.edit(CI, |text| text.replace("  push:\n    branches: [main]\n", "")),
            |repo| repo.edit(CI, |text| text.replace("      - name: miri\n        run: cargo miri test -p kome --locked --lib", "      - name: miri\n        env:\n          CARGO: echo\n        run: cargo miri test -p kome --locked --lib")),
            |repo| repo.edit(CI, |text| text.replace("  kani:\n    name: kani\n", "  kani:\n    name: kani\n    env:\n      PATH: /nowhere\n")),
            |repo| repo.edit(CI, |text| {
                let moved = text.replace("      - name: kani\n        run: scripts/ci/kani.sh\n", "");
                moved.replace("      - name: tla\n        run: scripts/ci/tla.sh", "      - name: tla\n        run: scripts/ci/tla.sh\n      - name: kani\n        run: scripts/ci/kani.sh")
            }),
            |repo| repo.edit(CI, |text| text.replace("runs-on: ubuntu-latest\n    timeout-minutes: 30", "runs-on: self-hosted\n    timeout-minutes: 30")),
        ],
    },
    Rule {
        id: "frames-agree",
        about: "シミュレーションが操作ごとに照合する変える範囲 (kome-testkit の FRAMES) が、操作の契約の「変える」と一致し、全ての操作を照合つきで呼ぶ",
        check: crate::frames::frames_agree,
        keeps: &[],
        breaks: &[
            // 表の欄が契約より狭い (契約の「変える」の欄を一つ落とす)。
            |repo| repo.edit(crate::frames::FRAME_RS, |text| text.replacen("Frame { op: \"arm_timer\", changes: &[\"timers\", \"due\", \"threads\", \"seq\"] },", "Frame { op: \"arm_timer\", changes: &[\"timers\", \"due\", \"threads\"] },", 1)),
            // Kernel に無い欄。
            |repo| repo.edit(crate::frames::FRAME_RS, |text| text.replacen("Frame { op: \"set_quota\", changes: &[\"processes\"] },", "Frame { op: \"set_quota\", changes: &[\"processes\", \"quotas\"] },", 1)),
            // 契約の「変える」が変わったのに表が古い。
            |repo| repo.edit("crates/kome/src/timer.rs", |text| text.replacen("    /// - 変える: self.timers, self.due, self.threads\n", "    /// - 変える: self.timers, self.due, self.threads, self.seq\n", 1)),
            // 名前と違う操作を呼ぶ。
            |repo| repo.edit(crate::frames::SIM_RS, |text| text.replacen("self.quiet(\"set_quota\", |k| k.set_quota(", "self.quiet(\"set_priority\", |k| k.set_quota(", 1)),
            // 表に無い操作を照合つきで呼ぶ、照合しない操作が表にある。
            |repo| repo.edit(crate::frames::FRAME_RS, |text| text.replacen("    Frame { op: \"drop_timer\", changes: &[\"timers\", \"due\", \"threads\", \"objects\", \"effects\", \"processes\"] },\n", "", 1)),
        ],
    },
    Rule {
        id: "contracts",
        about: "全ての関数 (公開・非公開) が契約 (前・拒む・後・変える・失敗・順序・不変) を持ち、契約が本体と証拠に食い違わない",
        check: contracts,
        keeps: &[],
        breaks: &[
            // 本体の無い trait の宣言の「変える」に、引数でない場所を挙げる。場所の確かめ (check_places) と、実装の
            // 書き込みが宣言の「変える」に収まるかの照合の両方が見つける (自前レビュー 282563c §R5)。
            |repo| repo.edit(BACKEND_RS, |text| text.replacen("    /// - 変える: out\n", "    /// - 変える: elsewhere\n", 1)),
            // 篩型の仕様が無い関数に @flux を付ける (自前レビュー 282563c §R5: 検査器の変異試験で、この確かめを外しても壊し方が無かった)。
            |repo| mark_the_snapshot_clause(repo, "@flux"),
            // @caller を「前」以外に付ける (自前レビュー 282563c §R5: 検査器の変異試験で、この確かめを外しても壊し方が無かった)。
            |repo| mark_the_snapshot_clause(repo, "@caller"),
            // @type を「前」以外に付ける (自前レビュー 282563c §R5: 検査器の変異試験で、この確かめを外しても壊し方が無かった)。
            |repo| mark_the_snapshot_clause(repo, "@type"),
            // 無い Kani の証明を指す (自前レビュー 282563c §R5: 検査器の変異試験で、この確かめを外しても壊し方が無かった)。
            |repo| mark_the_snapshot_clause(repo, "@kani(no_such_proof)"),
            // 無い Verus の関数を指す (自前レビュー 282563c §R5: 検査器の変異試験で、この確かめを外しても壊し方が無かった)。
            |repo| mark_the_snapshot_clause(repo, "@verus(no_such_lemma)"),
            // 無い Lean の定理を指す (自前レビュー 282563c §R5: 検査器の変異試験で、この確かめを外しても壊し方が無かった)。
            |repo| mark_the_snapshot_clause(repo, "@lean(no_such_theorem)"),
            // 無い TLA+ の定義を指す (自前レビュー 282563c §R5: 検査器の変異試験で、この確かめを外しても壊し方が無かった)。
            |repo| mark_the_snapshot_clause(repo, "@tla(Nowhere:Nothing)"),
            // 無い不変条件を指す (自前レビュー 282563c §R5: 検査器の変異試験で、この確かめを外しても壊し方が無かった)。
            |repo| mark_the_snapshot_clause(repo, "@inv(NONE-1)"),
            // 知らない証拠の種類 (自前レビュー 282563c §R5: 検査器の変異試験で、この確かめを外しても壊し方が無かった)。
            |repo| mark_the_snapshot_clause(repo, "@guess"),
            // @frame を操作ごとの変える範囲の検査に無い関数に付ける (自前レビュー 282563c §R5: 検査器の変異試験で、この確かめを外しても壊し方が無かった)。
            |repo| mark_the_snapshot_clause(repo, "@frame"),
            // 二つある名前の試験を、名前だけで指す (どちらが確かめるか決まらない)。
            |repo| repo.edit(HOST_RS, |text| text.replacen("@test(kome-host-std::host a_host_finished_from_the_start_lets_its_workers_go) @test(kome-host-std::loom a_host_finished_from_the_start_lets_its_workers_go)", "@test(a_host_finished_from_the_start_lets_its_workers_go)", 1)),
            // 無い試験の識別で指す (binary が違う)。
            |repo| repo.edit(HOST_RS, |text| text.replacen("@test(kome-host-std::host a_host_finished_from_the_start_lets_its_workers_go)", "@test(kome-host-std::shuttle a_host_finished_from_the_start_lets_its_workers_go)", 1)),
            // 契約が無い。
            |repo| repo.edit(KERNEL_RS, |text| text.replacen("    /// # 契約\n    /// - 後: この状態の実行インスタンス", "    /// - 後: この状態の実行インスタンス", 1)),
            // 条項が足りない。
            |repo| repo.edit(KERNEL_RS, |text| text.replacen("    /// - 後: この状態の実行インスタンス (復元した状態なら復元先) @test(a_snapshot_is_restored_only_as_another_instance_with_nothing_lent)\n", "", 1)),
            // 変える場所が「変える」に無い。
            |repo| repo.edit(STORE_RS, |text| text.replacen("    /// - 後: 要素が無い。容量は残る\n    /// - 変える: self.items\n", "    /// - 後: 要素が無い。容量は残る\n    /// - 変える: なし\n", 1)),
            // 変えない場所を「変える」に挙げる (契約が古い)。
            |repo| repo.edit(STORE_RS, |text| text.replacen("    /// - 後: 確保済みの容量 (長さ以上)\n", "    /// - 後: 確保済みの容量 (長さ以上)\n    /// - 変える: self.items\n", 1)),
            // 「何も変えない」のに、書き込んでから失敗で抜ける。
            |repo| repo.edit(STORE_RS, |text| text.replacen("        let extra = total.saturating_sub(self.items.len());\n", "        self.items.clear();\n        let extra = total.saturating_sub(self.items.len());\n", 1)),
            // 呼んだ関数の「変える」が、呼んだ側の「変える」に無い。
            |repo| repo.edit(STORE_RS, |text| text.replacen("    pub(crate) fn len(&self) -> usize {\n        self.items.len()\n    }\n\n    /// 合計", "    pub(crate) fn len(&self) -> usize {\n        self.items.len()\n    }\n\n    /// # 契約\n    /// - 後: 空\n    /// - 変える: なし\n    pub(crate) fn emptied(&mut self) {\n        self.clear();\n    }\n\n    /// 合計", 1)),
            // 失敗で抜けるのに「拒む: なし」。
            |repo| repo.edit(STORE_RS, |text| text.replacen("    /// - 拒む: 確保に失敗したら `Exhausted(HostMemory)`\n    /// - 後: あと `extra` 個", "    /// - 拒む: なし\n    /// - 後: あと `extra` 個", 1)),
            // 実在しない試験を証拠にする。
            |repo| repo.edit(KERNEL_RS, |text| text.replacen("@test(accessors_return_what_was_stored)", "@test(accessors_are_never_tested)", 1)),
            // シミュレーションが照合しない関数に @frame。
            |repo| repo.edit(STORE_RS, |text| text.replacen("    /// - 失敗: 何も変えない @test(list_keeps_order_and_refuses_bad_insert)\n", "    /// - 失敗: 何も変えない @test(list_keeps_order_and_refuses_bad_insert) @frame\n", 1)),
            // 知らない証拠の種類。
            |repo| repo.edit(KERNEL_RS, |text| text.replacen("@test(accessors_return_what_was_stored)", "@review(accessors_return_what_was_stored)", 1)),
            // 公開の関数の「後」に証拠が無い。
            |repo| repo.edit(KERNEL_RS, |text| text.replacen(" (復元した状態なら復元先) @test(a_snapshot_is_restored_only_as_another_instance_with_nothing_lent)", " (復元した状態なら復元先)", 1)),
            // 台帳に無い不変条件を指す。
            |repo| repo.edit(KERNEL_RS, |text| text.replacen("@inv(TIME-1)", "@inv(TIME-9)", 1)),
            // 契約を外したファイルを、書き終えていないファイルの一覧へ戻す (一覧は読まないので、契約の無い関数として咎める)。
            |repo| {
                repo.edit(TIMER_RS, |text| text.replacen("/// # 契約\n", "", 1));
                repo.append("docs/contracts-pending.txt", TIMER_RS);
            },
            // 知らない条項。
            |repo| repo.edit(STORE_RS, |text| text.replacen("    /// - 後: 要素の数\n", "    /// - 後: 要素の数\n    /// - 備考: 速い\n", 1)),
            // 貸す関数 (`&mut` を返す) が、それ自身でも書き込む。
            |repo| repo.edit(STORE_RS, |text| text.replacen("        self.items.get_mut(at)\n", "        self.items.truncate(at.saturating_add(1));\n        self.items.get_mut(at)\n", 1)),
            // `get_mut(..).ok_or(..)?.欄 = ..` の書き込みを「変える」から落とす。
            |repo| repo.edit("crates/kome/src/timer.rs", |text| text.replacen("    /// - 変える: self.timers, self.due, self.seq, self.threads\n", "    /// - 変える: self.due, self.seq, self.threads\n", 1)),
            // `match` の枝が貸した引数 (`buffer.get_mut(..)`) への書き込みを「変える」から落とす。
            |repo| repo.edit("crates/kome/src/ipc.rs", |text| text.replacen("    /// - 変える: buffer, self.channels,", "    /// - 変える: self.channels,", 1)),
            // 試験の中の補助の関数 (`#[test]` の無い関数) を証拠にする。
            |repo| repo.edit("crates/kome/src/object.rs", |text| text.replacen("最初の数の新しい資源を返す @test(a_satisfied_wait_does_not_register)", "最初の数の新しい資源を返す @test(semaphore)", 1)),
            // 渡すだけのメソッドと同じ名前の kome のメソッド (`kernel.map(..)`) の書き込みを「変える」から落とす。
            |repo| repo.edit("crates/kome/src/backend.rs", |text| text.replacen("/// - 変える: kernel.processes, kernel.backings, observer\n", "/// - 変える: observer\n", 1)),
            // 関数として渡した `Option::take` の書き込み (`self.seat(..).and_then(Option::take)`) を「変える」から落とす。
            |repo| repo.edit("crates/kome/src/exec.rs", |text| text.replacen("@test(a_context_taken_for_an_earlier_run_is_not_put_back_over_a_later_one)\n    /// - 変える: self.slots, self.held\n", "@test(a_context_taken_for_an_earlier_run_is_not_put_back_over_a_later_one)\n    /// - 変える: self.held\n", 1)),
            // 閉包が貸すもの (`Some(range).and_then(|range| self.bytes.get_mut(range))`) への書き込みを「変える」から落とす。
            |repo| repo.edit("crates/kome/src/fast.rs", |text| text.replacen("    /// - 変える: self.bytes\n    /// - 失敗: 何も変えない @test(linear_contents_read_and_write_inside_the_backing_only)\n", "    /// - 変える: なし\n", 1).replacen("        self.bytes.get_mut(range).ok_or(Self::OUTSIDE)?.fill(0);\n", "        let to = Some(range).and_then(|range| self.bytes.get_mut(range)).ok_or(Self::OUTSIDE)?;\n        to.fill(0);\n", 1)),
            // `&self` のままで中身を変える `fetch_max` (`Host::advance_clock`) の書き込みを「変える」から落とす。
            |repo| repo.edit("crates/kome-host-std/src/lib.rs", |text| text.replacen("    /// - 変える: self.inner\n    /// - 失敗: 変えうる self.inner — 時計は進み", "    /// - 変える: なし\n    /// - 失敗: 何も変えない — 時計は進み", 1)),
            // 受け手の `?` が `Broken` で抜けても、外の呼び出し (`List::push`) の `Exhausted` は書き込みの後の失敗である
            // (受け手と外の失敗を一つの字句として読むと見落とす)。
            |repo| repo.edit("crates/kome/src/wait.rs", |text| text.replacen(".waiters.push_reserved(thread, Invariant::WaitOnce)?;", ".waiters.push(thread)?;", 1)),
            // 型を書いた束縛 (`let mut list: List<ObjectId>`) の上の `push` は `List::push` (`Exhausted` で失敗する)。
            |repo| repo.edit("crates/kome/src/wait.rs", |text| text.replacen("list.push_reserved(*target, Invariant::WaitOnce)?;", "list.push(*target)?;", 1)),
            // 確保だけの関数 (`@capacity`) の印を外すと、その後の失敗は書き込みの後の失敗になる (`create_thread` の予約の並び)。
            |repo| repo.edit(STORE_RS, |text| text.replacen("    /// - 後: あと `extra` 個を確保なしで追加できる。要素は変わらない\n    /// - 変える: self.items @capacity\n", "    /// - 後: あと `extra` 個を確保なしで追加できる。要素は変わらない\n    /// - 変える: self.items\n", 1)),
            // `@capacity` の関数が容量の他 (要素) を書く。
            |repo| repo.edit(STORE_RS, |text| text.replacen("        self.items.try_reserve(extra).map_err(|_| Error::Exhausted(Resource::HostMemory))\n", "        self.items.truncate(extra);\n        self.items.try_reserve(extra).map_err(|_| Error::Exhausted(Resource::HostMemory))\n", 1)),
            // 取り出してから戻す作りの「拒む」に、戻すことを確かめる試験 (@rollback) が無い。
            |repo| repo.edit("crates/kome/src/id.rs", |text| text.replacen(" @rollback(a_refused_remove_puts_back_what_it_took_out)", "", 1)),
            // 「失敗」に @test があっても、書き込みの後の失敗は免れない (取り出してから戻す作りに戻す)。
            |repo| repo.edit("crates/kome/src/exec.rs", |text| text.replacen("        if matches!(slot.seat, Seat::Loaded(_)) {\n            return Err(Error::Refused(Refusal::ContextBusy));\n        }\n        let Seat::Parked(context) = core::mem::replace(&mut slot.seat, Seat::Loaded(ticket)) else {\n            return Err(Error::Broken(Invariant::RunOnePermit));\n        };\n", "        let Seat::Parked(context) = core::mem::replace(&mut slot.seat, Seat::Loaded(ticket)) else {\n            return Err(Error::Refused(Refusal::ContextBusy));\n        };\n", 1)),
            // `@rollback` は「失敗」か「拒む」にだけ添える。
            |repo| repo.edit("crates/kome/src/id.rs", |text| text.replacen(" @rollback(a_refused_remove_puts_back_what_it_took_out)\n", "\n", 1).replacen("    /// - 変える: self.slots, self.free, self.live\n    /// - 不変: 解放済みの ID", "    /// - 変える: self.slots, self.free, self.live @rollback(a_refused_remove_puts_back_what_it_took_out)\n    /// - 不変: 解放済みの ID", 1)),
            // マクロの中で宣言した型 (`Quota`) に `&mut self` のメソッドが加わると、そのメソッドは受け手を変えうる
            // (加わらなければ、同じ呼び出しは書き込みに数えない。この壊し方の後半だけでは検出しない)。
            |repo| {
                repo.edit(PROCESS_RS, |text| {
                    text.replacen("            /// 全ての割り当ての名前と値。\n", "            /// 使い切る。\n            pub fn spend(&mut self) {}\n\n            /// 全ての割り当ての名前と値。\n", 1).replacen(
                        "        let entry = self.processes.find_mut(process, &self.lineage)?;\n        Ok(core::mem::replace(&mut entry.quota, quota))\n",
                        "        let entry = self.processes.find_mut(process, &self.lineage)?;\n        entry.quota.spend();\n        self.alive(process)?;\n        Ok(core::mem::replace(&mut entry.quota, quota))\n",
                        1,
                    )
                })
            },
            // 別名 (`let maps = &mut owner.space.maps;`) を通した書き込みの後の失敗。
            |repo| repo.edit("crates/kome/src/mem.rs", |text| text.replacen("        let maps = &mut owner.space.maps;\n        maps.reserve(extra)?;\n", "        let maps = &mut owner.space.maps;\n        maps.clear();\n        maps.reserve(extra)?;\n", 1)),
            // `&mut` の引数で渡した先が、失敗の前に変えうる関数なら、その後の失敗は書き込みの後である。
            |repo| repo.edit("crates/kome/src/fast.rs", |text| text.replacen("/// - 変える: list.items\n/// - 失敗: 何も変えない\nfn insert_sorted(", "/// - 変える: list.items\n/// - 失敗: 変えうる list.items — 試験のための誤り\nfn insert_sorted(", 1)),
            // 別名 (`let owner = self.alive_mut(..)?`) の型から呼んだ関数を見つけ、その失敗の約束を使う。
            |repo| repo.edit("crates/kome/src/process.rs", |text| text.replacen("    /// - 失敗: 何も変えない @test(holdings_limit_counts_kinds_not_references)\n", "    /// - 失敗: 変えうる self.list — 試験のための誤り\n", 1)),
            // 返す値の欄へ `&mut` の引数を入れる (`LinearContents { bytes, .. }`) のは貸すこと: 「変える」から落とす。
            |repo| repo.edit("crates/kome/src/fast.rs", |text| text.replacen("を通して書く) @test(linear_contents_read_and_write_inside_the_backing_only)\n    /// - 変える: bytes\n", "を通して書く) @test(linear_contents_read_and_write_inside_the_backing_only)\n    /// - 変える: なし\n", 1)),
            // 範囲の中の trait の実装が自分の契約を書いたなら、それも確かめる (`Result` を返すのに「拒む」が無い)。
            |repo| repo.edit("crates/kome/src/process.rs", |text| text.replacen("    /// - 拒む: なし\n    /// - 後: 等しい写し\n", "    /// - 後: 等しい写し\n", 1)),
            // 範囲の中の型の `remove` (`List::remove`) は、その契約で失敗の前に何も変えないかを決める。
            |repo| repo.edit(STORE_RS, |text| text.replacen("    /// - 拒む: `at` が長さ以上なら `None` で、何も変えない\n", "    /// - 拒む: `at` が長さ以上なら `None`\n", 1)),
            // 空きなら入れる `get_or_insert` は、貸す関数の外では書き込みである。
            |repo| repo.append(STORE_RS, "struct Lazy { slot: Option<u32> }\nimpl Lazy {\n    /// 埋める。\n    ///\n    /// # 契約\n    /// - 後: 埋まる\n    /// - 変える: なし\n    fn fill(&mut self) { self.slot.get_or_insert(0); }\n}"),
            // 共有の参照の欄 (`&'a Outside`) の上のメソッドは書かない (「変える」に挙げると古い)。
            |repo| repo.append(STORE_RS, "struct Peek<'a> { names: &'a Outside, at: usize }\nimpl Peek<'_> {\n    /// 進める。\n    ///\n    /// # 契約\n    /// - 後: 一つ進む\n    /// - 変える: self.at, self.names\n    fn step(&mut self) { self.names.look(); self.at = self.at.wrapping_add(1); }\n}"),
            // 書き換えられる参照を返す自由関数 (`slot_of(slots)`) を通した書き込みを「変える」から落とす。
            |repo| repo.append(STORE_RS, "/// 先頭。\n///\n/// # 契約\n/// - 拒む: 空なら `None`\n/// - 後: 先頭を書き換えられる形で返す\n/// - 変える: slots\nfn slot_of(slots: &mut [u32]) -> Option<&mut u32> { slots.first_mut() }\n/// 立てる。\n///\n/// # 契約\n/// - 後: 先頭が 1\n/// - 変える: なし\nfn raise(slots: &mut [u32]) { if let Some(slot) = slot_of(slots) { *slot = 1; } }"),
            // 開いたファイル (`File::create`) へ書くのに、「変える」に `外のファイル` を挙げない。
            |repo| repo.append("crates/kome-host-std/src/lib.rs", "/// 残す。\n///\n/// # 契約\n/// - 後: 書いた\n/// - 変える: なし\nfn keep() { if let Ok(mut file) = std::fs::File::create(\"x\") { let _ = file.write_all(b\"x\"); } }"),
            // 必ず `return` で抜けるのではない枝の書き込みは、その後の失敗の経路へ続く。
            |repo| repo.append(STORE_RS, "struct Gate { open: bool }\nimpl Gate {\n    /// 通す。\n    ///\n    /// # 契約\n    /// - 拒む: 閉じていれば `None`\n    /// - 後: 通した\n    /// - 変える: self.open\n    /// - 失敗: 何も変えない\n    fn pass(&mut self, now: bool) -> Option<()> { if now { self.open = true; } if !self.open { return None; } Some(()) }\n}"),
            // 錠の guard (`self.value.lock()`) を通して書くのに「変える: なし」(レビュー 21f94c7 §3)。
            // 共有の参照を返すメソッドで受け手の中の原子変数を取り出し、それを通して書き換える (レビュー e1a4c2c §2.7)。
            |repo| repo.append(HOST_RS, "struct Flagged { flag: AtomicBool }\nimpl Flagged {\n    /// 旗の場所。\n    ///\n    /// # 契約\n    /// - 後: 旗\n    fn place(&self) -> &AtomicBool {\n        &self.flag\n    }\n\n    /// 旗を立てる。\n    ///\n    /// # 契約\n    /// - 後: 旗が立つ\n    /// - 変える: なし\n    fn raise(&self) {\n        let flag = self.place();\n        flag.store(true, Ordering::SeqCst);\n    }\n}"),
            |repo| repo.append(HOST_RS, "struct Locked { value: Mutex<u32> }\nimpl Locked {\n    /// 断る。\n    ///\n    /// # 契約\n    /// - 拒む: いつも `Err`\n    /// - 後: 断った\n    /// - 変える: なし\n    /// - 失敗: 何も変えない\n    fn reject(&self) -> Result<(), &'static str> {\n        let mut guard = self.value.lock().map_err(|_| \"poisoned\")?;\n        *guard = 2;\n        Err(\"rejected\")\n    }\n}"),
            // guard を通して書いた後に失敗で抜けるのに「失敗: 何も変えない」。
            |repo| repo.append(HOST_RS, "struct Locked { value: Mutex<u32> }\nimpl Locked {\n    /// 断る。\n    ///\n    /// # 契約\n    /// - 拒む: いつも `Err`\n    /// - 後: 断った\n    /// - 変える: self.value\n    /// - 失敗: 何も変えない\n    fn reject(&self) -> Result<(), &'static str> {\n        let mut guard = self.value.lock().map_err(|_| \"poisoned\")?;\n        *guard = 2;\n        Err(\"rejected\")\n    }\n}"),
            // ホストの錠の中身 (`self.lock()?.closed = true`) を変えるのに「変える」から落とす。
            |repo| repo.edit(HOST_RS, |text| text.replacen("    /// - 変える: self.inner\n    /// - 失敗: 変えうる self.inner — 錠の入口の数えだけが進み、段階は変えない @test(a_poisoned_host_refuses_every_entry)\n    pub fn close(", "    pub fn close(", 1)),
            // `pop_if` の述語は要素を `&mut` で受け取り、取り出さずに (`None` で) 書き換えられる (レビュー 21f94c7 §3)。
            |repo| repo.append(STORE_RS, "struct Stack { items: alloc::vec::Vec<u32> }\nimpl Stack {\n    /// 取り出す。\n    ///\n    /// # 契約\n    /// - 拒む: 取り出せなければ `None` で、何も変えない\n    /// - 後: 取り出した値\n    /// - 変える: self.items\n    fn take(&mut self) -> Option<u32> {\n        let value = self.items.pop_if(|value| {\n            *value = 2;\n            false\n        })?;\n        Some(value)\n    }\n}"),
            // `iter_mut()` から取り出した要素 (`find`) を通して、入れ物の欄を書く。
            |repo| repo.append(STORE_RS, "struct Marks { items: Vec<u32> }\nimpl Marks {\n    /// 消す。\n    ///\n    /// # 契約\n    /// - 後: 最初の 1 を 0 にする\n    /// - 変える: なし\n    fn clear_one(&mut self) { if let Some(item) = self.items.iter_mut().find(|item| **item == 1) { *item = 0; } }\n}"),
        ],
    },
    crate::license::RULE,
];

/// 契約を求める範囲: カーネルと、それを動かす参照ホストと、記録・再生。試験・検査・計測の crate は外す。
const CONTRACT_SCOPE: [&str; 3] = ["crates/kome/src/", "crates/kome-host-std/src/", "crates/kome-trace/src/"];

pub(crate) fn contract_files(repo: &Repo) -> Vec<(&str, &str)> {
    CONTRACT_SCOPE
        .iter()
        .flat_map(|prefix| repo.under(prefix, ".rs"))
        .filter(|(path, _)| !path.ends_with("/tests.rs") && !path.ends_with("/conform.rs") && !path.ends_with("/proofs.rs"))
        .collect()
}

fn contracts(repo: &Repo, report: &mut Report) {
    let demands = contract::Demands { invariant_owners: &["Kernel"], ordered_owners: &["Kernel"] };
    let frames = crate::frames::framed_ops(repo);
    let setting = contract::Setting { ledger: LEDGER, verus: VERUS_TSV, tests: "", demands, frames: contract::Frames { owners: &["Kernel", "Timekeeper"], methods: &frames }, library: &[] };
    contract::check_all(repo, &contract_files(repo), &setting, report);
}

fn kernel_files(repo: &Repo) -> impl Iterator<Item = (&str, &str)> {
    repo.under(KOME_SRC, ".rs").filter(|(path, _)| !path.ends_with("/tests.rs") && !path.ends_with("/conform.rs") && !path.ends_with("/proofs.rs"))
}

fn scanned(report: &mut Report, path: &str, text: &str, skip_tests: bool) -> Option<Scan> {
    match scan(text, skip_tests) {
        Ok(found) => Some(found),
        Err(error) => {
            report.add(path, 1, format!("構文を読めない: {error}"));
            None
        }
    }
}

fn table(report: &mut Report, repo: &Repo, path: &str) -> toml::Table {
    match repo.text(path).parse::<toml::Table>() {
        Ok(table) if repo.has(path) => table,
        Ok(_) => {
            report.add(path, 1, "ファイルが無い");
            toml::Table::new()
        }
        Err(error) => {
            report.add(path, 1, format!("TOML として読めない: {error}"));
            toml::Table::new()
        }
    }
}

/// cargo がビルドで作るものだけが持つ印 (名前の一部)。
const BUILD_MARKS: [&str; 6] = ["CACHEDIR.TAG", ".rustc_info.json", ".cargo-lock", "/.fingerprint/", "/fingerprint/", "/incremental/"];

fn no_build_artifacts(repo: &Repo, report: &mut Report) {
    for (path, _) in repo.all() {
        let top = path.split('/').next().unwrap_or_default();
        let generated = path.ends_with(".d") && (path.contains("/out/") || path.contains("/deps/"));
        if top.starts_with("target") || BUILD_MARKS.iter().any(|mark| path.contains(mark)) || generated {
            report.add(path, 1, "ビルドの成果物はリポジトリに置かない (消して、.gitignore の /target*/ で外す)");
        }
    }
}

/// 通信路の上限と割り当てに、中身のバイト数 (`capacity`) だけを足し引きしている箇所。
fn channel_footprint(repo: &Repo, report: &mut Report) {
    for (path, wrong) in [
        (IPC_RS, ".checked_add(capacity)"),
        (IPC_RS, ".checked_sub(capacity)"),
        (AUDIT_RS, ".saturating_add(channel.capacity)"),
    ] {
        if repo.text(path).contains(wrong) {
            report.add_at(repo, path, wrong, "通信路の上限と割り当てには、中身とメッセージの記録を合わせた記憶域 (footprint) を数える");
        }
    }
}

fn carried_holdings(repo: &Repo, report: &mut Report) {
    for (path, wrong) in [
        (IPC_RS, "owner.objects.sub(object).map_err(|_| Error::Broken(Invariant::ChannelKept))"),
        (IPC_RS, "owner.backings.sub(backing).map_err(|_| Error::Broken(Invariant::ChannelKept))"),
        (PROCESS_RS, "let before = wide(self.list.len());"),
    ] {
        if repo.text(path).contains(wrong) {
            report.add_at(repo, path, wrong, "送った資源は Holdings::depart で運ばれている数へ移し、上限は種類数と運ばれている数の和 (used) で比べる");
        }
    }
    let text = repo.text(IPC_RS);
    let sendable = text.split("fn parcel_sendable(").nth(1).and_then(|rest| rest.split("\n    }\n").next()).unwrap_or_default();
    if sendable.matches(".can_depart(").count() != 2 {
        report.add_at(repo, IPC_RS, "fn parcel_sendable(", "送れるかの検査は、資源と実体のどちらも Holdings::can_depart で上限を確かめる");
    }
}

fn due_heap(repo: &Repo, report: &mut Report) {
    // 期限の列を順に並べた列として扱う呼び出し (詰め直しと線形の探索)。ヒープの出し入れは due.rs だけが行う。
    const LINEAR: [&str; 5] = ["due.insert(", "due.remove(", "due.remove_first(", "due.as_slice().partition_point(", "due.push_within("];
    // 列の項目をその場で書き換える呼び出し。ヒープの順序と位置の記録を崩すので、due.rs の外では、タイマをまとめて
    // 進める coast_all だけが使い、最後に必ず列の全体を並べ直す (due_rebuild)。
    const RAW: [&str; 4] = ["due.swap(", "due.get_mut(", "due.truncate(", "due.tail_mut("];
    for (path, text) in repo.under(KOME_SRC, ".rs") {
        if path.ends_with("/due.rs") || path.ends_with("/tests.rs") {
            continue;
        }
        for wrong in LINEAR {
            if text.contains(wrong) {
                report.add_at(repo, path, wrong, "期限の列はヒープ。出し入れは due_insert / due_remove / due_pop を通す (位置の記録を保つ)");
            }
        }
        // coast_all の本体 (次のメソッドの文書の手前まで) を除いた残りに、その場の書き換えが無いこと。
        let (outside, inside) = match text.split_once(COAST_ALL_FN) {
            Some((head, rest)) if path == TIMER_RS => match rest.split_once("\n    }\n") {
                Some((body, tail)) => (format!("{head}{tail}"), body.to_owned()),
                None => (text.to_owned(), String::new()),
            },
            Some(_) | None => (text.to_owned(), String::new()),
        };
        for wrong in RAW {
            if outside.contains(wrong) {
                report.add_at(repo, path, wrong, "期限の列の項目をその場で書き換えない。ヒープの順序と位置の記録が崩れる (due.rs の口を通す)");
            }
        }
        if path == TIMER_RS {
            let last_write = RAW.iter().filter_map(|raw| inside.rfind(raw)).max();
            let rebuilt = inside.rfind(DUE_REBUILD);
            if last_write.is_none() || rebuilt.is_none() || rebuilt < last_write {
                report.add_at(repo, path, COAST_ALL_FN, "coast_all は、列の項目を書き換えた後で、必ず列の全体をヒープの順序へ並べ直す (due_rebuild)");
            }
        }
    }
}

const COAST_ALL_FN: &str = "    fn coast_all(&mut self, head: DueEntry, to: Instant) -> Result<Coasted, Error> {";
const DUE_REBUILD: &str = "        self.due_rebuild()?;";

const WEEKLY: &str = ".github/workflows/weekly.yml";

const MUTANTS_TOML: &str = ".cargo/mutants.toml";

/// 検証器だけがコンパイルする関数 (`impl` の中なら `型::名前 `、外なら `名前 `) の一覧。
fn cfg_only_functions(repo: &Repo) -> Vec<(String, String)> {
    const ONLY: [&str; 3] = ["#[cfg(kani)]", "#[cfg(flux_broken)]", "#[cfg(verus_broken)]"];
    let mut found = Vec::new();
    for (path, text) in kernel_files(repo) {
        let lines: Vec<&str> = text.lines().collect();
        let mut owner: Option<String> = None;
        for (at, line) in lines.iter().enumerate() {
            if let Some(rest) = line.strip_prefix("impl") {
                // `impl<K, T> Arena<K, T> {` や `impl Ceiling {` の型の名前 (総称の引数を除く)。
                let rest = rest.trim_start();
                let rest = if rest.starts_with('<') { rest.split_once("> ").map_or("", |(_, after)| after) } else { rest };
                owner = rest.split(|c: char| !(c.is_alphanumeric() || c == '_')).next().filter(|name| !name.is_empty()).map(str::to_owned);
            } else if line.starts_with('}') {
                owner = None;
            }
            if !ONLY.contains(&line.trim()) {
                continue;
            }
            // 続く属性 (複数行のものも) と文書の行を飛ばして、関数の名前を読む。
            let declares = |line: &&str| ["fn ", "pub fn ", "pub(crate) fn ", "const fn ", "pub(crate) const fn ", "pub const fn "].iter().any(|start| line.starts_with(start));
            let name = lines.iter().skip(at.saturating_add(1)).map(|line| line.trim()).find(declares)
                .and_then(|line| line.split("fn ").nth(1)).and_then(|rest| rest.split(|c: char| !(c.is_alphanumeric() || c == '_')).next());
            if let Some(name) = name {
                let label = match &owner {
                    Some(owner) if line.starts_with("    ") => format!("{owner}::{name} "),
                    Some(_) | None => format!("{name} "),
                };
                found.push((path.to_owned(), label));
            }
        }
    }
    found
}

const MUTANTS_EQUIVALENT: &str = "docs/mutants-equivalent.tsv";

/// .cargo/mutants.toml の exclude_re の行 (一行に一つ、引用符の中身)。
fn mutants_excluded(text: &str) -> Vec<&str> {
    text.lines()
        .skip_while(|line| !line.starts_with("exclude_re = ["))
        .skip(1)
        .take_while(|line| !line.starts_with(']'))
        .map(|line| line.trim().trim_end_matches(',').trim_matches(|c| c == '\'' || c == '"'))
        .collect()
}

/// .cargo/mutants.toml の exclude_re が、検証器だけがコンパイルする関数と、docs/mutants-equivalent.tsv に理由と
/// 試験を書いた結果を変えない変異とをちょうど外し、それ以外を外さない。
/// 契約の壊し方: `Kernel::instance` の「後」の条項の末尾に、証拠の印 `mark` を足す。
fn mark_the_snapshot_clause(repo: &mut Repo, mark: &str) {
    const CLAUSE: &str = "(復元した状態なら復元先) @test(a_snapshot_is_restored_only_as_another_instance_with_nothing_lent)\n";
    repo.edit(KERNEL_RS, |text| text.replacen(CLAUSE, &CLAUSE.replace('\n', &format!(" {mark}\n")), 1));
}

fn mutants_test_modules(repo: &Repo, report: &mut Report) {
    for (path, text) in repo.all() {
        if !(path.starts_with("crates/") && path.contains("/src/") && path.ends_with(".rs")) || path.starts_with("crates/kome-lint/") {
            continue;
        }
        for (at, line) in text.lines().enumerate() {
            let code = line.split("//").next().unwrap_or_default();
            if code.contains("cfg(all(test") || code.contains("cfg(any(test") {
                report.add(path, at.saturating_add(1), "試験の項目は `#[cfg(test)]` を単独で持つ (他の条件は別の `#[cfg(..)]` に分ける)。変異試験が試験の補助関数を変異させないように");
            }
        }
    }
}

fn mutants_cfg_only(repo: &Repo, report: &mut Report) {
    let entries = mutants_excluded(repo.text(MUTANTS_TOML));
    if entries.is_empty() {
        report.add_at(repo, MUTANTS_TOML, "exclude_re", "exclude_re が一行に一つの形で書かれていない");
    }
    let ledger: Vec<Vec<&str>> = repo.text(MUTANTS_EQUIVALENT).lines().filter(|line| !line.starts_with('#') && !line.trim().is_empty()).map(|line| line.split('\t').collect()).collect();
    let only = cfg_only_functions(repo);
    for (path, label) in &only {
        if !entries.iter().any(|entry| label.contains(entry)) {
            report.add_at(repo, path, label.trim_end().rsplit("::").next().unwrap_or_default(), format!("検証器だけがコンパイルする {} を、変異試験の exclude_re で外していない (変異が必ず生き残る)", label.trim_end()));
        }
    }
    let tests = [STORE_RS, TESTS_RS, HOST_TESTS_RS, HOST_TESTS_RS_INNER, "crates/kome-host-std/tests/loom.rs"].map(|path| repo.text(path)).concat();
    for entry in &entries {
        if let Some(described) = entry.strip_prefix("replace ") {
            // 結果を変えない変異: 理由と試験の行がちょうど一つあり、変異させる関数が実在する。
            let rows: Vec<&Vec<&str>> = ledger.iter().filter(|row| row.first() == Some(entry)).collect();
            match rows.as_slice() {
                [row] if row.len() == 3 && row.get(1).is_some_and(|why| why.chars().count() >= 12) => {
                    let test = row.get(2).copied().unwrap_or_default();
                    if !tests.contains(&format!("fn {test}() {{")) {
                        report.add_at(repo, MUTANTS_EQUIVALENT, entry, format!("`{entry}` の試験 {test} が無い"));
                    }
                }
                _ => report.add_at(repo, MUTANTS_TOML, entry, format!("exclude_re の `{entry}` に、docs/mutants-equivalent.tsv の理由と試験の行がちょうど一つ無い")),
            }
            // 「replace 演算 with 演算 in 関数」か「replace 関数 -> 型 with 値」。
            let owner = match described.split_once(" in ") {
                Some((_, owner)) => owner,
                None => described.split_whitespace().next().unwrap_or_default(),
            };
            let function = owner.rsplit("::").next().unwrap_or_default();
            let declared = |text: &str| text.contains(&format!("fn {function}"));
            if function.is_empty() || !(kernel_files(repo).any(|(_, text)| declared(text)) || declared(repo.text(HOST_RS))) {
                report.add_at(repo, MUTANTS_TOML, entry, format!("exclude_re の `{entry}` の関数が kome にも kome-host-std にも無い"));
            }
        } else if entry.is_empty() || !entry.chars().all(|c| c.is_alphanumeric() || c == '_' || c == ':' || c == ' ') {
            // 名前の行は正規表現の記号を使わない (外す範囲が名前の字面より広がらない)。
            report.add_at(repo, MUTANTS_TOML, "exclude_re", format!("exclude_re の `{entry}` が名前の字面でない"));
        } else if !only.iter().any(|(_, label)| label.contains(entry)) {
            report.add_at(repo, MUTANTS_TOML, "exclude_re", format!("exclude_re の `{entry}` が、検証器だけがコンパイルする関数を指していない (試験が確かめる関数の変異を隠す)"));
        }
    }
    for row in &ledger {
        if let Some(pattern) = row.first()
            && !entries.contains(pattern)
        {
            report.add_at(repo, MUTANTS_EQUIVALENT, pattern, format!("`{pattern}` が exclude_re に無い (理由だけが残っている)"));
        }
    }
}

/// 資源の数を書くのは set_count (と試験のための corrupt_count) だけ、資源の数える「すべて」の待機の数を書くのは
/// 待機の登録と取り外し (wait.rs の 2 か所) だけ。
fn unset_targets(repo: &Repo, report: &mut Report) {
    const ALLOWED_COUNT: [&str; 2] = ["        entry.count = next;\n", "        self.count = count;\n"];
    const ALLOWED_ALL: [&str; 2] = [
        "                object.all_waiters = object.all_waiters.checked_add(1).ok_or(Error::Broken(Invariant::WaitOnce))?;\n",
        "                object.all_waiters = object.all_waiters.checked_sub(1).ok_or(Error::Broken(Invariant::WaitOnce))?;\n",
    ];
    const RECOUNT_ALL: &str = "            object.all_waiters = narrow(all)?;\n";
    let object = repo.text(OBJECT_RS);
    let writes = object.matches(".count = ").count().saturating_add(object.matches(".count += ").count()).saturating_add(object.matches(".count -= ").count());
    if writes != ALLOWED_COUNT.len() || ALLOWED_COUNT.iter().any(|allowed| !object.contains(allowed)) {
        report.add_at(repo, OBJECT_RS, ".count", "資源の数を set_count の外で書いている (数が 0 と 0 でないの間を移ったときに、「すべて」の待機の数が 0 の対象の数が直らない)");
    }
    for (path, text) in kernel_files(repo) {
        let writes = ["all_waiters = ", "all_waiters += ", "all_waiters -= "].iter().map(|write| text.matches(write).count()).fold(0usize, usize::saturating_add);
        let allowed = if path == WAIT_RS {
            ALLOWED_ALL.iter().filter(|allowed| text.contains(*allowed)).count()
        } else {
            usize::from(path == AUDIT_RS && text.contains(RECOUNT_ALL))
        };
        if writes != allowed || (path == WAIT_RS && allowed != ALLOWED_ALL.len()) {
            report.add_at(repo, path, "all_waiters", "資源の数える「すべて」の待機の数を、待機の登録と取り外しの外で書いている");
        }
    }
}

fn weekly_mutants(repo: &Repo, report: &mut Report) {
    const SHARD: &str = "--shard ${{ matrix.shard }}/";
    let text = repo.text(WEEKLY);
    let run = text.lines().find(|line| line.trim_start().starts_with("cargo mutants ") || line.trim_start().starts_with("run: cargo mutants ")).unwrap_or_default();
    // 分けた数 (`--shard k/n` の n)。
    let parts = run.split_once(SHARD).and_then(|(_, rest)| rest.split_whitespace().next()).and_then(|count| count.parse::<usize>().ok());
    let Some(parts) = parts.filter(|parts| *parts > 1) else {
        report.add_at(repo, WEEKLY, "cargo mutants", format!("変異試験を分けて動かしていない (`{SHARD}n`)。一つのジョブでは上限の時間に収まらない"));
        return;
    };
    // matrix が 0 から n-1 までの全ての分け前を挙げていること (一つでも欠けると、その分の変異を確かめない)。
    let listed = text.lines().find_map(|line| line.trim().strip_prefix("shard: [")).and_then(|rest| rest.strip_suffix(']'));
    let listed: Vec<Option<usize>> = listed.map(|list| list.split(',').map(|shard| shard.trim().parse::<usize>().ok()).collect()).unwrap_or_default();
    if listed != (0..parts).map(Some).collect::<Vec<Option<usize>>>() {
        report.add_at(repo, WEEKLY, "cargo mutants", format!("matrix の shard が 0 から {} までを一つずつ挙げていない", parts.saturating_sub(1)));
    }
    // 一つの分け前に生き残りがあっても、他の分け前を最後まで動かす。生き残りの一覧は分け前ごとに残す。
    if !text.contains("      fail-fast: false\n") {
        report.add_at(repo, WEEKLY, "cargo mutants", "mutants の matrix に fail-fast: false が無い (一つの分け前の失敗で、他の分け前が打ち切られる)");
    }
    if !text.contains("name: mutants-${{ matrix.shard }}\n") {
        report.add_at(repo, WEEKLY, "cargo mutants", "生き残った変異の一覧を、分け前ごとの名前で残していない (同じ名前では上書きの衝突で失敗する)");
    }
}

fn tlb_edits(repo: &Repo, report: &mut Report) {
    // 「変える」に項目がある契約は回数も挙げる。挙げた回数を本体が変えることは契約の検査 (contracts) が確かめる。
    for (at, line) in repo.text(FAST_RS).lines().enumerate() {
        if line.trim_start().starts_with("/// - 変える:") && line.contains("self.entries") && !line.contains("self.edits") {
            report.add(FAST_RS, at.saturating_add(1), "表の項目を変える関数は、変えた回数 self.edits も変える (SoftTlb::edited)");
        }
    }
}

fn code_changes(repo: &Repo, report: &mut Report) {
    let text = repo.text(FAST_RS);
    // 番号の違いは「違う」で比べる (覚えていないときも空ける)。
    if !text.contains(CODE_SEEN_DIFFERS) {
        report.add_at(repo, FAST_RS, "fn align_code(", "表は、覚えたコードの頁の変更の番号が今と違えば (覚えていなければ) 書き込みの側を全て空ける");
    }
    // 自分の表で加えた頁だけを空けたまま番号を進めてよいのは、直前の番号に合っていたときだけ。
    if !text.contains(CODE_SEEN_FOLLOWS) {
        report.add_at(repo, FAST_RS, "pub fn protect_code(", "protect_code が番号を進めてよいのは、表が直前の番号に合っていたときだけ (間に他の表が加えた頁を空けていない)");
    }
}

/// 誤りの種類と、それを見つける層の対応 (レビュー 3d324ba §7 の 4)。
const DETECTORS_TSV: &str = "docs/detectors.tsv";

fn detectors(repo: &Repo, report: &mut Report) {
    let table = repo.text(DETECTORS_TSV);
    let audit = repo.text(AUDIT_RS);
    let gate = repo.text("docs/bench-gate.tsv");
    let mut layers = BTreeSet::new();
    for (at, line) in table.lines().enumerate() {
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        let row = at.saturating_add(1);
        let fields: Vec<&str> = line.split('\t').collect();
        let [_, layer, evidence, _] = fields.as_slice() else {
            report.add(DETECTORS_TSV, row, "欄は 誤り・層・証拠・見つけないもの の四つ");
            continue;
        };
        let Some((kind, name)) = evidence.split_once(':') else {
            report.add(DETECTORS_TSV, row, "証拠は 種類:名前 で書く");
            continue;
        };
        let fits = matches!((*layer, kind), ("lint", "lint") | ("audit", "audit") | ("bench", "bench") | ("model", "test" | "lean"));
        if !fits {
            report.add(DETECTORS_TSV, row, format!("層 {layer} の証拠に {kind} は使えない (lint→lint、audit→audit、bench→bench、model→test か lean)"));
            continue;
        }
        layers.insert(*layer);
        let real = match kind {
            "lint" => RULES.iter().any(|rule| rule.id == name),
            "audit" => audit.contains(&format!("\"{name}\"")),
            "bench" => gate.lines().any(|line| line.split('\t').next() == Some(name)),
            "test" => repo.under("crates/", ".rs").any(|(_, text)| text.contains(&format!("fn {name}("))),
            _ => repo.under("lean/", ".lean").any(|(_, text)| text.contains(&format!("theorem {name} "))),
        };
        if !real {
            report.add(DETECTORS_TSV, row, format!("証拠 {evidence} が見つからない"));
        }
    }
    for layer in ["lint", "audit", "model", "bench"] {
        if !layers.contains(layer) {
            report.add(DETECTORS_TSV, 1, format!("層 {layer} が受け持つ誤りが一つも無い"));
        }
    }
}

/// 参照ホストの関数 `name` の本体 (次の、字下げ 4 の閉じ括弧まで)。
fn host_fn<'a>(text: &'a str, name: &str) -> &'a str {
    text.split(name).nth(1).and_then(|rest| rest.split("\n    }\n").next()).unwrap_or_default()
}

fn host_turns(repo: &Repo, report: &mut Report) {
    let text = repo.text(HOST_RS);
    let caught = repo.text(CAUGHT_RS);
    // 期限の処理は kome の advance を一度だけ呼ぶ。繰り返すと、錠を持つ時間が期限の数に比例する。
    let fire = host_fn(caught, "fn fire_due(");
    if fire.matches(".advance(").count() != 1 || fire.contains("loop {") || fire.contains("while ") {
        report.add_at(repo, CAUGHT_RS, "fn fire_due(", "fire_due は kome の advance を一度だけ呼ぶ (錠の中で繰り返すと、錠を持つ時間が期限の数に比例する)");
    }
    // 追いついた錠 (Caught) を作るのは catch_up の一か所だけ。他で作ると、区切りの途中の状態を入口と Personality が
    // 書き換えられる (欄は非公開なので caught.rs の外では作れない)。
    let up = host_fn(caught, "fn catch_up<");
    if caught.matches("Caught { guard }").count() != 1 || !up.contains("Caught { guard }") {
        report.add_at(repo, CAUGHT_RS, "Caught { guard }", "追いついた錠 (Caught) を catch_up の外で作っている (区切りの途中の状態を書き換えられる)");
    }
    // 期限を区切って処理する settle を呼ぶのは catch_up だけ (と、一度の settle の量を確かめる試験)。入口が settle を
    // 直に呼ぶと、区切りの途中の状態で錠を持つ。
    for (path, body) in repo.under("crates/kome-host-std/src/", ".rs") {
        if path == CAUGHT_RS || path == HOST_TESTS_RS_INNER {
            continue;
        }
        if body.contains("self.settle(") || body.contains(".settle(&mut") {
            report.add_at(repo, path, ".settle(", "settle を catch_up の外で呼んでいる (区切りの途中の状態に触れる)。self.catch_up(..) を通す");
        }
    }
    // 錠を取る所は全て、入口の数えを前後で進める (`self.admit(self.lock(self.arrive()))`)。数えない入口は、
    // 譲る側から見えず、いつまでも入れない。
    for (at, line) in text.lines().enumerate() {
        let calls = line.matches("self.lock(").count();
        if calls != 0 && !line.trim_start().starts_with("//") && line.matches("self.admit(self.lock(self.arrive()))").count() != calls {
            report.add(HOST_RS, at.saturating_add(1), "錠を取る所が、入口の数えを前後で進めていない (self.admit(self.lock(self.arrive())) で取る。譲る側から見えない入口は、区切りの間に入れない)");
        }
    }
    // 錠そのものに触れるのは Host::lock だけ (他の所は、入口を数えずに錠を待つことになる)。`host_fail_late` は
    // 変異の見本 (cfg) で、製品には入らない。
    let lock_body = host_fn(text, "fn lock(&self");
    for (at, line) in text.lines().enumerate() {
        if line.contains("inner.state.lock()") && !lock_body.contains(line) && !line.contains("cfg!(host_fail_late)") {
            report.add(HOST_RS, at.saturating_add(1), "錠を Host::lock の外で直に取っている (入口を数えずに待つと、区切りで錠を譲る側から見えない)。self.admit(self.lock(self.arrive())) で取る");
        }
    }
    // 錠を区切る所 (settle を続きから呼ぶ所) は、放して取り直すのではなく譲る。
    if !up.contains("guard = self.hand_over(guard)?;") {
        report.add_at(repo, CAUGHT_RS, "fn catch_up<", "期限を区切って処理する所が、錠を譲らずに取り直している (待っている者が入れない)");
    }
}

fn clock_follows_kernel(repo: &Repo, report: &mut Report) {
    // 時計が Kernel より遅れていたら何もしない、という分岐は、復元した Kernel の期限を止める。
    let text = repo.text(CAUGHT_RS);
    let fire = host_fn(text, "fn fire_due(");
    if fire.contains("state.kernel.now()") {
        report.add_at(repo, CAUGHT_RS, "fn fire_due(", "期限の処理は、時計が Kernel より遅れているかで分けない (時計は Clock::at_least で追いついている)");
    }
}

/// 上限の近くまで使ったときの測定の名前 (自前レビュー 538391c §T4)。
const AT_SCALE: &[(&str, &str)] = &[
    ("crowded_timers(&bench);", "期限まで進める (遠い期限 4096 個)"),
    ("crowded_timers(&bench);", "仕掛け直す (遠い期限 4096 個)"),
    ("crowded_timers(&bench);", "追いつかせる (遠い期限 4096 個)"),
    ("crowded_memory(&bench);", "外す (先頭へ、マッピング 4096 個)"),
    ("crowded_memory(&bench);", "(実行できる見え方なし、マッピング 4096 個)"),
    ("crowded_memory(&bench);", "(実行できる別名 1 個、マッピング 4097 個)"),
    ("waiting_for_all(&bench);", "「すべて」で 64 個を待つ 255 本"),
];

fn bench_at_scale(repo: &Repo, report: &mut Report) {
    let bench = repo.text(BENCH_RS);
    let main = bench.split("fn main() {").nth(1).unwrap_or_default();
    for (call, name) in AT_SCALE {
        if !main.contains(call) {
            report.add_at(repo, BENCH_RS, "fn main() {", format!("上限の近くまで使ったときの測定 {call} を main で呼んでいない"));
        }
        if !bench.lines().any(|line| line.contains("bench.measure(") && line.contains(name)) {
            report.add_at(repo, BENCH_RS, "fn main() {", format!("名前に「{name}」を含む測定が無い"));
        }
        for record in [BENCH_GATE, BENCH_COUNTS] {
            if !repo.text(record).lines().any(|line| line.split('\t').next().is_some_and(|measured| measured.contains(name))) {
                report.add(record, 1, format!("上限の近くまで使ったときの測定「{name}」の記録が無い"));
            }
        }
    }
}

/// Miri の下で回数を決めなくてよい繰り返しの上限。
const MIRI_FREE_ROUNDS: u64 = 1000;

fn miri_rounds(repo: &Repo, report: &mut Report) {
    for (path, text) in repo.all() {
        if !path.starts_with("crates/kome/src/") || !path.ends_with(".rs") {
            continue;
        }
        // 入れ子の繰り返しは、Miri の下の回数の積で数える (自前レビュー 282563c §R3-4: rounds(40) の中の 200 回の
        // 繰り返しは、どちらも千回に届かないので見逃され、積の 8000 回の監査で Miri の CI ジョブが打ち切られた)。
        // 外側の `for` の字下げと Miri の下の回数を積んでおき、字下げがそれ以下の行で外す。
        let mut outer: Vec<(usize, u64)> = Vec::new();
        for (at, line) in text.lines().enumerate() {
            let indent = line.len().saturating_sub(line.trim_start().len());
            if !line.trim().is_empty() {
                while outer.last().is_some_and(|(open, _)| *open >= indent) {
                    outer.pop();
                }
            }
            let enclosing = outer.iter().fold(1u64, |product, (_, count)| product.saturating_mul(*count));
            let mut here = 1u64;
            for (start, _) in line.match_indices("in 0..") {
                let rest = &line[start.saturating_add(6)..];
                let count = miri_count(rest);
                if !line.contains("rounds") && !line.contains("cfg!(miri)") && count.is_some_and(|count| count >= MIRI_FREE_ROUNDS) {
                    report.add(path, at.saturating_add(1), format!("{} 回の繰り返しは、rounds_or などで Miri の下の回数を決める (Miri の CI ジョブの 90 分に収める)", count.unwrap_or_default()));
                    continue;
                }
                let count = count.unwrap_or(1);
                if enclosing.saturating_mul(count) >= MIRI_FREE_ROUNDS && !line.contains("cfg!(miri)") && enclosing > 1 {
                    report.add(path, at.saturating_add(1), format!("外側の繰り返しとの積で Miri の下で {} 回になる。内側か外側を rounds_or で絞る (Miri の CI ジョブの 90 分に収める)", enclosing.saturating_mul(count)));
                }
                here = here.saturating_mul(count);
            }
            if line.trim_start().starts_with("for ") && line.trim_end().ends_with('{') {
                outer.push((indent, here));
            }
        }
    }
}

/// `in 0..` に続く式の、Miri の下の回数。数字なら数、`rounds(n)` なら n と 48 の小さい方、`rounds_or(n, m)` なら
/// n と m の小さい方。それ以外 (変数など) は分からない。
fn miri_count(rest: &str) -> Option<u64> {
    let number = |text: &str| -> Option<u64> {
        let digits: String = text.trim().chars().take_while(|c| c.is_ascii_digit() || *c == '_').filter(|c| *c != '_').collect();
        digits.parse::<u64>().ok()
    };
    let rest = rest.trim_start_matches("u64::try_from(").trim_start_matches("crate::tests::");
    if let Some(args) = rest.strip_prefix("rounds_or(") {
        let (full, miri) = args.split_once(',')?;
        return Some(number(full)?.min(number(miri)?));
    }
    if let Some(args) = rest.strip_prefix("rounds(") {
        return Some(number(args)?.min(48));
    }
    number(rest)
}

fn watched_write_cost(repo: &Repo, report: &mut Report) {
    let text = repo.text(BACKEND_RS);
    let watched = text.split("pub fn guest_write_watched<").nth(1).and_then(|rest| rest.split("\n}\n").next()).unwrap_or_default();
    let walks = watched.matches("walk(kernel, process, addr, data.len(), Access::Write,").count();
    if walks != 2 {
        report.add_at(repo, BACKEND_RS, "pub fn guest_write_watched<", format!("監視つきの書き込みは範囲を二度だけ歩く (確かめる一度と、捨てさせて書く一度)。今は {walks} 度"));
    }
    // 権限を変える所は、実行できる写しの数も合わせる。
    let mem = repo.text(MEM_RS);
    let protect = mem.split("pub fn protect(&mut self, process: ProcessId").nth(1).and_then(|rest| rest.split("\n    }\n").next()).unwrap_or_default();
    if protect.contains("mapping.prot = prot;") && !protect.contains("one_map_reprotected(") {
        report.add_at(repo, MEM_RS, "pub fn protect(&mut self, process: ProcessId", "権限を変えるときは one_map_reprotected で実行できる写しの数を合わせる");
    }
}

fn no_deps(repo: &Repo, report: &mut Report) {
    let manifest = table(report, repo, KOME_MANIFEST);
    for key in ["dependencies", "dev-dependencies", "build-dependencies", "target", "features"] {
        let empty = manifest.get(key).is_none_or(|value| value.as_table().is_some_and(toml::Table::is_empty));
        if !empty {
            report.add_at(repo, KOME_MANIFEST, key, format!("kome は [{key}] を持たない。必要な機能は kome の外 (Personality・Host) に置く"));
        }
    }
    if repo.has("crates/kome/build.rs") {
        report.add("crates/kome/build.rs", 1, "kome はビルドスクリプトを持たない");
    }
    let lock = table(report, repo, "Cargo.lock");
    let packages = lock.get("package").and_then(toml::Value::as_array).map_or(&[][..], Vec::as_slice);
    for package in packages {
        let is_kome = package.get("name").and_then(toml::Value::as_str) == Some("kome");
        if is_kome && package.get("dependencies").is_some() {
            report.add_at(repo, "Cargo.lock", "name = \"kome\"", "Cargo.lock で kome が依存を持っている");
        }
    }
}

/// マニフェストが、試験のため以外に求める依存の名前 ([dependencies] と、[target.…dependencies])。
fn wanted_dependencies(manifest: &toml::Table) -> Vec<String> {
    let names = |table: Option<&toml::Value>| -> Vec<String> { table.and_then(toml::Value::as_table).map_or_else(Vec::new, |deps| deps.keys().cloned().collect()) };
    let mut wanted = names(manifest.get("dependencies"));
    let targets = manifest.get("target").and_then(toml::Value::as_table);
    for target in targets.into_iter().flat_map(toml::Table::values) {
        wanted.extend(names(target.get("dependencies")));
    }
    wanted
}

/// ワークスペースのクレートに依存を足したら、それを使う外のクレートの Cargo.lock も同じコミットで更新する
/// (CI はどちらも `--locked` で組み立てるので、古いままだと外のクレートだけが失敗する)。
fn locks_agree(repo: &Repo, report: &mut Report) {
    for path in ["checks/noalloc/Cargo.lock", "fuzz/Cargo.lock"] {
        let lock = table(report, repo, path);
        let packages = lock.get("package").and_then(toml::Value::as_array).map_or(&[][..], Vec::as_slice);
        for package in packages.iter().filter(|package| package.get("source").is_none()) {
            let Some(name) = package.get("name").and_then(toml::Value::as_str) else { continue };
            let manifest = format!("crates/{name}/Cargo.toml");
            if !repo.has(&manifest) {
                continue;
            }
            let locked: Vec<&str> = package.get("dependencies").and_then(toml::Value::as_array).map_or(&[][..], Vec::as_slice).iter().filter_map(toml::Value::as_str).collect();
            for wanted in wanted_dependencies(&table(report, repo, &manifest)) {
                if !locked.contains(&wanted.as_str()) {
                    report.add_at(repo, path, &format!("name = \"{name}\""), format!("{name} の依存 {wanted} が無い。`cargo metadata --manifest-path` でこの Cargo.lock を更新する"));
                }
            }
        }
    }
}

fn no_std(repo: &Repo, report: &mut Report) {
    let lib = "crates/kome/src/lib.rs";
    if !repo.text(lib).lines().any(|line| line == "#![cfg_attr(not(test), no_std)]") {
        report.add(lib, 1, "`#![cfg_attr(not(test), no_std)]` が無い");
    }
    for (path, text) in kernel_files(repo) {
        let Some(found) = scanned(report, path, text, true) else { continue };
        for (name, line) in &found.idents {
            if name == "std" {
                report.add(path, *line, "kome は std を使わない。core か alloc を使う");
            }
        }
    }
}

const KOME_RUST: [(&str, &str); 3] = [("unsafe_code", "forbid"), ("missing_docs", "deny"), ("unused_must_use", "deny")];
const WORKSPACE_RUST: [(&str, &str); 1] = [("unsafe_code", "forbid")];
const WORKSPACE_CLIPPY: [&str; 9] = [
    "all",
    "unwrap_used",
    "expect_used",
    "as_conversions",
    "wildcard_enum_match_arm",
    "match_wildcard_for_single_variants",
    "todo",
    "unimplemented",
    "dbg_macro",
];
const KOME_CLIPPY: [&str; 7] = [
    "panic",
    "unreachable",
    "indexing_slicing",
    "arithmetic_side_effects",
    "std_instead_of_core",
    "std_instead_of_alloc",
    "alloc_instead_of_core",
];
const CLIPPY_TOML: [&str; 4] =
    ["allow-unwrap-in-tests", "allow-expect-in-tests", "allow-indexing-slicing-in-tests", "allow-panic-in-tests"];

fn level<'a>(lints: Option<&'a toml::Value>, group: &str, name: &str) -> Option<&'a str> {
    let value = lints?.get(group)?.get(name)?;
    value.as_str().or_else(|| value.get("level").and_then(toml::Value::as_str))
}

fn required_lints(repo: &Repo, report: &mut Report) {
    let kome = table(report, repo, KOME_MANIFEST);
    let root = table(report, repo, "Cargo.toml");
    let kome_lints = kome.get("lints");
    let root_lints = root.get("workspace").and_then(|workspace| workspace.get("lints"));
    let mut need = |path: &str, lints: Option<&toml::Value>, group: &str, name: &str, want: &str| {
        if level(lints, group, name) != Some(want) {
            report.add_at(repo, path, name, format!("{group} の {name} は \"{want}\" でなければならない"));
        }
    };
    for (name, want) in KOME_RUST {
        need(KOME_MANIFEST, kome_lints, "rust", name, want);
    }
    for (name, want) in WORKSPACE_RUST {
        need("Cargo.toml", root_lints, "rust", name, want);
    }
    for name in WORKSPACE_CLIPPY {
        need("Cargo.toml", root_lints, "clippy", name, "deny");
        need(KOME_MANIFEST, kome_lints, "clippy", name, "deny");
    }
    for name in KOME_CLIPPY {
        need(KOME_MANIFEST, kome_lints, "clippy", name, "deny");
    }
    for (path, text) in repo.under("", "Cargo.toml") {
        // fuzz と checks/noalloc はワークスペースの外にある。libFuzzer の入口と、確保を数える
        // アロケータは unsafe を要るので、unsafe を禁止するワークスペースの設定を継承できない。
        let outside = ["fuzz/Cargo.toml", "checks/noalloc/Cargo.toml"];
        let member = path != "Cargo.toml" && path != KOME_MANIFEST && !outside.contains(&path);
        let inherits = text
            .parse::<toml::Table>()
            .ok()
            .and_then(|manifest| manifest.get("lints")?.get("workspace")?.as_bool())
            .unwrap_or(false);
        if member && !inherits {
            report.add(path, 1, "`[lints] workspace = true` でワークスペースの禁止事項を継承する");
        }
    }
    let clippy = table(report, repo, "clippy.toml");
    for key in clippy.keys() {
        if !CLIPPY_TOML.contains(&key.as_str()) {
            report.add_at(repo, "clippy.toml", key, format!("clippy.toml で {key} を変えない (試験の中の unwrap などを許す設定だけを置く)"));
        }
    }
}

fn no_local_allow(repo: &Repo, report: &mut Report) {
    for (path, text) in repo.under("", ".rs") {
        let Some(found) = scanned(report, path, text, false) else { continue };
        for (name, line) in &found.lint_attrs {
            report.add(path, *line, format!("`{name}` 属性で lint を黙らせない。指摘された箇所を直す"));
        }
    }
}

const HOST_WORDS: [&str; 34] = [
    "nt", "ntstatus", "hresult", "win", "win32", "win64", "windows", "winapi", "dword", "hwnd", "hmodule", "peb", "teb",
    "apc", "iocp", "overlapped", "registry", "dll", "wine", "linux", "posix", "unix", "errno", "epoll", "syscall", "wasm",
    "js", "browser", "webgpu", "opfs", "worklet", "jit", "x86", "x64",
];

/// 識別子を小文字の語に分ける (`NtStatus` と `nt_status` はどちらも `nt`, `status`)。
fn words(ident: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    for c in ident.chars() {
        if c == '_' || (c.is_uppercase() && current.chars().last().is_some_and(char::is_lowercase)) {
            out.push(std::mem::take(&mut current));
        }
        if c != '_' {
            current.extend(c.to_lowercase());
        }
    }
    out.push(current);
    out.retain(|word| !word.is_empty());
    out
}

fn host_vocabulary(repo: &Repo, report: &mut Report) {
    for (path, text) in kernel_files(repo) {
        let Some(found) = scanned(report, path, text, true) else { continue };
        for (name, line) in &found.idents {
            // 呼び出すだけのメソッドの名前 (標準ライブラリの `windows` など) は kome の語彙ではない。
            if found.calls.contains(name) && !found.fns.iter().any(|(defined, _)| defined == name) {
                continue;
            }
            if let Some(word) = words(name).iter().find(|word| HOST_WORDS.contains(&word.as_str())) {
                report.add(path, *line, format!("`{name}` の `{word}` は特定の OS・ホストの語彙。kome の外 (Personality・Host) に置く"));
            }
        }
    }
}

const SHARED_STATE: [&str; 13] = [
    "Cell", "RefCell", "UnsafeCell", "OnceCell", "LazyCell", "Mutex", "RwLock", "Condvar", "OnceLock", "LazyLock", "Rc",
    "Arc", "Weak",
];

fn no_globals(repo: &Repo, report: &mut Report) {
    for (path, text) in kernel_files(repo) {
        let Some(found) = scanned(report, path, text, true) else { continue };
        for line in &found.statics {
            report.add(path, *line, "kome は static を持たない。状態は Kernel の値に置く");
        }
        for (name, line) in &found.macros {
            if name == "thread_local" || name == "lazy_static" {
                report.add(path, *line, format!("`{name}!` で大域状態を作らない"));
            }
        }
        for (name, line) in &found.idents {
            if SHARED_STATE.contains(&name.as_str()) || name.starts_with("Atomic") {
                report.add(path, *line, format!("`{name}` (共有・内部可変性) を使わない。`&mut Kernel` を通して変える"));
            }
        }
    }
}

const RAW_COLLECTIONS: [&str; 12] = [
    "Vec", "VecDeque", "Box", "BTreeMap", "BTreeSet", "HashMap", "HashSet", "BinaryHeap", "LinkedList", "String",
    "ToString", "ToOwned",
];

fn raw_collections(repo: &Repo, report: &mut Report) {
    for (path, text) in kernel_files(repo) {
        if path.ends_with("/store.rs") {
            continue;
        }
        let Some(found) = scanned(report, path, text, true) else { continue };
        for (name, line) in &found.idents {
            if RAW_COLLECTIONS.contains(&name.as_str()) {
                report.add(path, *line, format!("`{name}` を直接使わない。確保の失敗を返す store::List / store::Queue を使う"));
            }
        }
        for (name, line) in &found.macros {
            if name == "vec" || name == "format" {
                report.add(path, *line, format!("`{name}!` は確保に失敗すると止まる。store の包みを使う"));
            }
        }
    }
}

/// 写しの大きさを窓で抑える関数 (ずらす量に比例する写しを、ここでだけ行う)。
const MOVERS: [&str; 4] = ["rotate_one_left", "rotate_one_right", "move_toward_front", "move_toward_back"];

fn short_moves(repo: &Repo, report: &mut Report) {
    let text = repo.text(STORE_RS);
    let file = match syn::parse_file(text) {
        Ok(file) => file,
        Err(error) => {
            report.add(STORE_RS, 1, format!("読めない: {error}"));
            return;
        }
    };
    let mut moves = Moves { found: Vec::new(), func: String::new(), guarded: 0 };
    for item in &file.items {
        if let syn::Item::Fn(func) = item && !cfg_test(&func.attrs) {
            moves.func = func.sig.ident.to_string();
            syn::visit::Visit::visit_block(&mut moves, &func.block);
        }
        if let syn::Item::Impl(block) = item && !cfg_test(&block.attrs) {
            for inner in &block.items {
                if let syn::ImplItem::Fn(func) = inner && !cfg_test(&func.attrs) {
                    moves.func = func.sig.ident.to_string();
                    syn::visit::Visit::visit_block(&mut moves, &func.block);
                }
            }
        }
    }
    for (line, message) in moves.found {
        report.add(STORE_RS, line, message);
    }
    for mover in MOVERS {
        let body = text.split(&format!("fn {mover}<")).nth(1).and_then(|rest| rest.split("\n}\n").next()).unwrap_or_default();
        if !body.contains("move_window::<T>()") {
            report.add_at(repo, STORE_RS, &format!("fn {mover}<"), format!("{mover} が、一度に写す数を move_window で抑えていない"));
        }
    }
}

/// `#[cfg(test)]` の付いた項目か。
fn cfg_test(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| attr.path().is_ident("cfg") && attr.parse_args::<syn::Ident>().is_ok_and(|name| name == "test"))
}

/// store.rs の本体で、写しの大きさを抑えずに要素をずらす呼び出しを集める。
struct Moves {
    found: Vec<(usize, String)>,
    func: String,
    /// `within_window` か `fits_one_copy` を条件とする `if` の、真の側の中にいる深さ。
    guarded: usize,
}

impl<'ast> syn::visit::Visit<'ast> for Moves {
    fn visit_expr_if(&mut self, node: &'ast syn::ExprIf) {
        let cond = quote::ToTokens::to_token_stream(&node.cond).to_string().replace(' ', "");
        let checked = cond.contains("within_window::<T>(") || cond.contains("fits_one_copy::<T>(");
        self.visit_expr(&node.cond);
        if checked {
            self.guarded = self.guarded.saturating_add(1);
        }
        self.visit_block(&node.then_branch);
        if checked {
            self.guarded = self.guarded.saturating_sub(1);
        }
        if let Some((_, otherwise)) = &node.else_branch {
            self.visit_expr(otherwise);
        }
    }

    fn visit_expr_method_call(&mut self, node: &'ast syn::ExprMethodCall) {
        let method = node.method.to_string();
        let line = node.method.span().start().line;
        let receiver = quote::ToTokens::to_token_stream(&node.receiver).to_string().replace(' ', "");
        let prefix_drain = method == "drain" && matches!(node.args.first(), Some(syn::Expr::Range(range)) if range.start.is_none());
        if receiver == "self.items" && ["insert", "remove", "drain", "splice"].contains(&method.as_str()) && !prefix_drain && self.guarded == 0 {
            self.found.push((line, format!("`self.items.{method}` は、ずらす要素を一度の memmove で写す。within_window::<T>(..) が真の側でだけ使うか、窓ごとに回す (rotate_one_left / rotate_one_right / move_toward_front / move_toward_back)")));
        }
        if ["rotate_left", "rotate_right", "copy_within"].contains(&method.as_str()) && !MOVERS.contains(&self.func.as_str()) {
            self.found.push((line, format!("`{method}` は {} の外で使わない (写す量が並びの長さに比例し、一度の大きな写しになる)", MOVERS.join(" / "))));
        }
        syn::visit::visit_expr_method_call(self, node);
    }
}

fn no_pub_fields(repo: &Repo, report: &mut Report) {
    for (path, text) in kernel_files(repo) {
        let Some(found) = scanned(report, path, text, true) else { continue };
        for (name, line) in &found.pub_fields {
            report.add(path, *line, format!("`{name}` のフィールドを公開しない。検査する関数で作り、読み出しはメソッドにする"));
        }
    }
}

fn no_mixable_params(repo: &Repo, report: &mut Report) {
    for (path, text) in kernel_files(repo) {
        let Some(found) = scanned(report, path, text, true) else { continue };
        for (name, plain, line) in &found.mixable {
            report.add(path, *line, format!("公開された関数 `{name}` が `{plain}` の引数を二つ以上とる。意味ごとの型にするか、一つずつ渡す形にする"));
        }
    }
}

fn no_catch_all(repo: &Repo, report: &mut Report) {
    for (path, text) in kernel_files(repo) {
        let Some(found) = scanned(report, path, text, true) else { continue };
        for line in &found.wild_arms {
            report.add(path, *line, "`_` の腕で残りをまとめない。場合を全て書く (増えたときにコンパイルが止まるように)");
        }
    }
}

fn no_open_range(repo: &Repo, report: &mut Report) {
    for (path, text) in kernel_files(repo) {
        let Some(found) = scanned(report, path, text, true) else { continue };
        for line in &found.open_ranges {
            report.add(path, *line, "`a..` は最後の値の次へ進むときに桁あふれする。`a..=最大値` と書く");
        }
    }
}

fn mask_before_narrow(repo: &Repo, report: &mut Report) {
    for (path, text) in kernel_files(repo) {
        let Some(found) = scanned(report, path, text, true) else { continue };
        for line in &found.narrowed_masks {
            report.add(path, *line, "狭い整数へ移してからマスクすると、32 ビットの対象で上位の桁と一緒に下位も失う。広い型のままマスクしてから移す");
        }
    }
}

fn escape_words() -> impl Iterator<Item = &'static str> {
    include_str!("escape-words.txt").lines().filter(|line| !line.is_empty())
}

fn native_word() -> &'static str {
    escape_words().find(|word| !word.is_ascii()).unwrap_or("")
}

fn first_word() -> &'static str {
    escape_words().next().unwrap_or("")
}

/// ファイルのコメント部分を行ごとに返す。文書 (md) は全体をコメントとして扱う。
fn comments(path: &str, text: &str) -> Vec<(usize, String)> {
    let extension = path.rsplit('.').next().unwrap_or("");
    let (line_marks, block): (&[&str], Option<(&str, &str)>) = match extension {
        "rs" => (&["//"], Some(("/*", "*/"))),
        "tla" => (&["\\*"], Some(("(*", "*)"))),
        "cfg" => (&["\\*"], None),
        "toml" | "sh" | "yml" | "yaml" | "tsv" => (&["#"], None),
        "md" => (&[""], None),
        _ => (&[], None),
    };
    let mut out = Vec::new();
    let mut in_block = false;
    for (at, line) in text.lines().enumerate() {
        let number = at.saturating_add(1);
        if in_block {
            out.push((number, line.to_owned()));
            in_block = block.is_some_and(|(_, close)| !line.contains(close));
            continue;
        }
        if let Some(start) = line_marks.iter().filter_map(|mark| line.find(mark)).min() {
            out.push((number, line.get(start..).unwrap_or("").to_owned()));
        } else if let Some((open, close)) = block
            && let Some(start) = line.find(open)
        {
            let rest = line.get(start..).unwrap_or("");
            out.push((number, rest.to_owned()));
            in_block = !rest.contains(close);
        }
    }
    out
}

fn mentions(comment: &str, word: &str) -> bool {
    if !word.is_ascii() {
        return comment.contains(word);
    }
    let lower = comment.to_lowercase();
    lower.match_indices(word).any(|(at, _)| {
        let before = lower.get(..at).and_then(|head| head.chars().last());
        let after = lower.get(at.saturating_add(word.len())..).and_then(|tail| tail.chars().next());
        !before.is_some_and(|c| c.is_ascii_alphanumeric()) && !after.is_some_and(|c| c.is_ascii_alphanumeric())
    })
}

fn escape_comments(repo: &Repo, report: &mut Report) {
    for (path, text) in repo.under("", "") {
        if path == WORDS || path == "Cargo.lock" {
            continue;
        }
        for (line, comment) in comments(path, text) {
            for word in escape_words() {
                if mentions(&comment, word) {
                    report.add(path, line, format!("コメントの「{word}」: 書いて済ませず、正しい動作を最後まで実装する"));
                }
            }
        }
    }
}

/// 規則 keeper-only。時刻を進める口を公開で持つのは `Timekeeper` だけで、権利は crate の中でしか作れず、複製できない。
fn keeper_only(repo: &Repo, report: &mut Report) {
    // `Kernel` の公開のメソッドは、`advance` (時刻を進める中身) を呼ばない。呼べば、Kernel を借りただけの者が
    // その口から時刻を進められる。
    for (path, text) in kernel_files(repo) {
        let Ok(file) = syn::parse_file(text) else { continue };
        for item in &file.items {
            let syn::Item::Impl(block) = item else { continue };
            let kernel = matches!(&*block.self_ty, syn::Type::Path(ty) if ty.path.is_ident("Kernel"));
            if !kernel || block.trait_.is_some() {
                continue;
            }
            for item in &block.items {
                let syn::ImplItem::Fn(method) = item else { continue };
                let public = matches!(method.vis, syn::Visibility::Public(_));
                let body = quote::ToTokens::to_token_stream(&method.block).to_string();
                if public && (method.sig.ident == "advance" || body.contains(". advance (")) {
                    report.add(path, method.sig.ident.span().start().line, format!("Kernel::{} は公開の口から時刻を進める。時刻を進めるのは Timekeeper::advance だけ (Kernel を借りただけの者に進めさせない)", method.sig.ident));
                }
            }
        }
    }
    let timer = repo.text(TIMER_RS);
    if !timer.contains(KEEPER_ADVANCE) {
        report.add(TIMER_RS, 1, "Kernel::advance は crate の外へ開けない (時刻を進めるのは Timekeeper::advance だけ)");
    }
    if !timer.contains(KEEPER_DERIVE) {
        report.add(TIMER_RS, 1, "Timekeeper の derive は Debug, PartialEq, Eq だけ (複製できる権利は、二人が時刻を進められる)");
    }
    if !timer.contains(KEEPER_NEW) {
        report.add(TIMER_RS, 1, "Timekeeper を作るのは crate の中 (Kernel::new と Snapshot::restore) だけ");
    }
}

fn compile_fail_kept(repo: &Repo, report: &mut Report) {
    if !repo.has(COMPILE_FAIL) {
        report.add(COMPILE_FAIL, 1, "compile_fail 試験の一覧が無い");
    }
    let listed: Vec<(&str, usize)> = repo
        .text(COMPILE_FAIL)
        .lines()
        .filter(|line| !line.starts_with('#') && !line.is_empty())
        .filter_map(|line| line.split_once('\t'))
        .filter_map(|(path, count)| Some((path, count.parse().ok()?)))
        .collect();
    for (path, text) in repo.under(KOME_SRC, ".rs").chain(repo.under("crates/kome-host-std/src/", ".rs")) {
        let count = text.matches("```compile_fail").count();
        let want = listed.iter().find(|(listed, _)| *listed == path).map_or(0, |(_, count)| *count);
        if count != want {
            report.add(path, 1, format!("compile_fail 試験が {count} 個 ({COMPILE_FAIL} では {want} 個)。減らさない。増やしたら一覧を直す"));
        }
        for fence in ["```ignore", "```no_run", "```should_panic", "```text"] {
            if let Some(at) = text.lines().position(|line| line.contains(fence)) {
                report.add(path, at.saturating_add(1), format!("`{fence}` の例は確かめられない。動く例か compile_fail にする"));
            }
        }
    }
    for (path, _) in &listed {
        if !repo.has(path) {
            report.add(COMPILE_FAIL, 1, format!("{path} が無い"));
        }
    }
}

/// 試験を外す属性の名前 (この規則のファイル自身に、その属性の形を書かないために組み立てる)。
fn skip_word() -> String {
    ["ig", "nore"].concat()
}

fn no_skipped_tests(repo: &Repo, report: &mut Report) {
    let word = skip_word();
    let files = repo.under("crates/", ".rs").chain(repo.under("fuzz/", ".rs")).chain(repo.under("checks/", ".rs"));
    for (path, text) in files {
        for (at, line) in text.lines().enumerate() {
            // 属性の中にこの語があれば、マクロの中 (proptest!) でも cfg_attr 越しでも見つける。
            let attribute = line.split_once("#[").or_else(|| line.split_once("#![")).map(|(_, rest)| rest);
            let skips = attribute.is_some_and(|rest| {
                rest.split(|c: char| !c.is_alphanumeric() && c != '_').any(|part| part == word)
            });
            if skips && !line.trim_start().starts_with("//") {
                report.add(path, at.saturating_add(1), "試験を外す属性は書かない。走らせられない試験は、走る形に直すか消す");
            }
        }
    }
}

fn has_fn(repo: &Repo, path: &str, name: &str) -> bool {
    repo.text(path).contains(&format!("fn {name}("))
}

fn strings(entry: &toml::Value, key: &str) -> Vec<String> {
    entry
        .get(key)
        .and_then(toml::Value::as_array)
        .map(|items| items.iter().filter_map(toml::Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default()
}

fn expectations(repo: &Repo) -> Vec<(&str, &str, &str)> {
    repo.text(EXPECT)
        .lines()
        .filter(|line| !line.starts_with('#') && !line.is_empty())
        .filter_map(|line| {
            let mut cells = line.split('\t');
            Some((cells.next()?, cells.next()?, cells.next()?))
        })
        .collect()
}

fn ledger(repo: &Repo, report: &mut Report) {
    let error_rs = "crates/kome/src/error.rs";
    let proofs_rs = "crates/kome/src/proofs.rs";
    let audit_rs = "crates/kome/src/audit.rs";
    let in_code: BTreeSet<(String, String)> = scanned(report, error_rs, repo.text(error_rs), true)
        .map(|found| found.string_arms.into_iter().collect())
        .unwrap_or_default();
    let proofs: Vec<(String, Vec<String>)> =
        scanned(report, proofs_rs, repo.text(proofs_rs), false).map(|found| found.fns).unwrap_or_default();
    let proven = |name: &str| proofs.iter().any(|(found, attrs)| found == name && attrs.iter().any(|attr| attr == "kani::proof"));
    let ledger = table(report, repo, LEDGER);
    let entries = ledger.get("invariant").and_then(toml::Value::as_array).map_or(&[][..], Vec::as_slice);
    let mut in_ledger = BTreeSet::new();
    let mut cited_proofs = BTreeSet::new();
    let expect = expectations(repo);
    let mut unwinds: Vec<(String, String)> = Vec::new();
    let mut pending: Option<String> = None;
    for line in std::iter::once(proofs_rs).chain(OTHER_PROOFS.map(|(path, _)| path)).flat_map(|path| repo.text(path).lines()) {
        if line == "#[kani::proof]" {
            pending = Some("-".to_owned());
        } else if let Some(count) = line.strip_prefix("#[kani::unwind(").and_then(|rest| rest.strip_suffix(")]")) {
            pending = pending.map(|_| count.to_owned());
        } else if let Some(name) = line.strip_prefix("fn ").and_then(|rest| rest.split('(').next())
            && let Some(unwind) = pending.take()
        {
            unwinds.push((name.to_owned(), unwind));
        }
    }
    for entry in entries {
        let field = |key: &str| entry.get(key).and_then(toml::Value::as_str).unwrap_or("");
        let id = field("id");
        let needle = format!("id = \"{id}\"");
        let mut bad = |message: String| report.add_at(repo, LEDGER, &needle, format!("{id}: {message}"));
        if !in_ledger.insert((field("variant").to_owned(), id.to_owned())) {
            bad("同じ項目が二つある".to_owned());
        }
        for key in ["statement", "scope"] {
            if field(key).trim().is_empty() {
                bad(format!("{key} が空"));
            }
        }
        if !repo.has(field("owner")) {
            bad(format!("owner のファイル {} が無い", field("owner")));
        }
        if entry.get("audit").is_some() {
            let audit = field("audit");
            let mentions_variant = repo.text(audit_rs).contains(&format!("Invariant::{}", field("variant")));
            if !has_fn(repo, audit_rs, audit) || !mentions_variant {
                bad(format!("audit.rs の {audit} がこの不変条件を数え直していない"));
            }
        }
        let mut tests = strings(entry, "tests");
        if tests.is_empty() {
            bad("tests が空".to_owned());
        }
        tests.push(field("caught").to_owned());
        for test in &tests {
            let found = test.split_once("::").is_some_and(|(path, name)| has_fn(repo, path, name));
            if !found {
                bad(format!("試験 {test} が無い"));
            }
        }
        for proof in strings(entry, "proofs") {
            if !proven(&proof) {
                bad(format!("proofs.rs に #[kani::proof] の {proof} が無い"));
            }
            cited_proofs.insert(proof);
        }
        // 証明とモデルが何を示し、何を示していないかを、項目ごとに書く。
        let cited = strings(entry, "proofs");
        if cited.is_empty() != field("proved").trim().is_empty() {
            bad("proved は、proofs があるときにだけ書く (何を示したか、前提、示していないこと)".to_owned());
        }
        let bounded = cited.iter().any(|proof| unwinds.iter().any(|(name, unwind)| name == proof && unwind != "-"));
        if bounded && !(field("proved").contains("小さな上限") && field("proved").contains("前提:")) {
            bad("ループ展開の上限を持つ証明を挙げているのに、proved に「小さな上限」と「前提:」が無い".to_owned());
        }
        let modules: BTreeSet<String> =
            strings(entry, "models").iter().filter_map(|model| model.split_once(':')).map(|(module, _)| module.to_owned()).collect();
        for key in ["modelled", "tied", "tested"] {
            if modules.is_empty() != field(key).trim().is_empty() {
                bad(format!("{key} は、models があるときにだけ書く (モデルが調べること、生成した表が結ぶ範囲、試験が見る範囲)"));
            }
        }
        for (module, table, _) in GENERATED {
            if modules.contains(module) && !field("tied").contains(table) {
                bad(format!("tied が、{module} と実装を結ぶ表 {table} に触れていない"));
            }
        }
        for model in strings(entry, "models") {
            let Some((module, property)) = model.split_once(':') else {
                bad(format!("models の {model} は「モジュール:性質」と書く"));
                continue;
            };
            let defined = repo.text(&format!("tla/{module}.tla")).lines().any(|line| line.starts_with(&format!("{property} ==")));
            let checked = expect.iter().any(|(cfg, of, want)| {
                *of == module
                    && *want == "ok"
                    && repo.text(&format!("tla/{cfg}")).lines().any(|line| line.trim() == property)
            });
            let bites = expect.iter().any(|(_, of, want)| *of == module && *want == property);
            if !defined || !checked || !bites {
                bad(format!("{model}: モデルに定義があり、正しい設定で検査し、誤りの変種で破れる性質だけを書く"));
            }
        }
    }
    for (variant, id) in in_code.symmetric_difference(&in_ledger) {
        report.add_at(repo, LEDGER, &format!("id = \"{id}\""), format!("{id} ({variant}) が、台帳と error.rs の Invariant::code の片方にしか無い"));
    }
    for (name, attrs) in &proofs {
        if attrs.iter().any(|attr| attr == "kani::proof") && !cited_proofs.contains(name) {
            report.add_at(repo, proofs_rs, &format!("fn {name}("), format!("証明 {name} が台帳のどの不変条件にも載っていない"));
        }
    }
    // 参照ホストと記録と再生の証明は kome の不変条件ではないので、台帳ではなく、その crate の関数の契約 (@kani) が挙げる。
    for (file, home) in OTHER_PROOFS {
        let found: Vec<(String, Vec<String>)> = scanned(report, file, repo.text(file), false).map(|found| found.fns).unwrap_or_default();
        for (name, attrs) in &found {
            let cited = repo.under(home, ".rs").any(|(path, text)| path != file && text.contains(&format!("@kani({name})")));
            if attrs.iter().any(|attr| attr == "kani::proof") && !cited {
                report.add_at(repo, file, &format!("fn {name}("), format!("証明 {name} を {home} のどの関数の契約 (@kani) も挙げていない"));
            }
        }
    }
    // 証明ごとの検証条件と範囲 (docs/proofs.tsv)。ループ展開の上限は proofs.rs の属性と同じ値を書く。
    let bounds: Vec<(&str, &str, &str)> = repo
        .text(PROOFS_TSV)
        .lines()
        .filter(|line| !line.starts_with('#') && !line.is_empty())
        .filter_map(|line| {
            let mut cells = line.split('\t');
            Some((cells.next()?, cells.next()?, cells.next()?))
        })
        .collect();
    for (name, unwind) in &unwinds {
        let row = bounds.iter().find(|(listed, _, _)| listed == name);
        match row {
            None => report.add(PROOFS_TSV, 1, format!("証明 {name} の検証条件と範囲が無い")),
            Some((_, listed, _)) if listed != unwind => {
                report.add_at(repo, PROOFS_TSV, name, format!("{name}: ループ展開の上限は {unwind} (表では {listed})"));
            }
            Some((_, _, range)) if range.trim().is_empty() => {
                report.add_at(repo, PROOFS_TSV, name, format!("{name}: 範囲が空"));
            }
            Some((_, _, range)) if unwind != "-" && !range.starts_with("小さな上限での証明。前提: ") => {
                report.add_at(repo, PROOFS_TSV, name, format!("{name}: ループ展開の上限を持つ証明の範囲は「小さな上限での証明。前提: 」で始める"));
            }
            Some(_) => {}
        }
    }
    for (listed, _, _) in &bounds {
        if !unwinds.iter().any(|(name, _)| name == listed) {
            report.add_at(repo, PROOFS_TSV, listed, format!("証明 {listed} は proofs.rs に無い"));
        }
    }
    let harness_like = proofs.iter().filter(|(_, attrs)| attrs.is_empty()).filter(|(name, _)| {
        // 補助関数 (any_* / some_* / outcome_of) 以外で属性の無い関数は、証明の付け忘れ。
        !name.starts_with("any_") && !name.starts_with("some_") && name != "outcome_of"
    });
    for (name, _) in harness_like {
        report.add_at(repo, proofs_rs, &format!("fn {name}("), format!("{name} に #[kani::proof] が無い"));
    }
}

/// モデルの `VARIABLES` の名前。
fn model_variables(text: &str) -> Vec<&str> {
    let Some((_, rest)) = text.split_once("\nVARIABLES\n") else { return Vec::new() };
    rest.lines()
        .take_while(|line| !line.trim().is_empty())
        .filter_map(|line| line.trim().split(|c: char| !(c.is_alphanumeric() || c == '_')).next())
        .filter(|name| !name.is_empty())
        .collect()
}

fn tla_conform(repo: &Repo, report: &mut Report) {
    let (conform, doc, script) = (repo.text(CONFORM_RS), repo.text(CONFORM_MD), repo.text(TLA_SH));
    let expect = expectations(repo);
    let modules: BTreeSet<&str> = expect.iter().filter(|(_, _, want)| *want == "ok").map(|(_, module, _)| *module).collect();
    for module in modules {
        if !conform.contains(&format!("const NAME: &'static str = \"{module}\";")) {
            report.add(CONFORM_RS, 1, format!("{module} を実装と突き合わせる試験が無い"));
        }
        let section = doc.split_once(&format!("\n### {module} ")).map_or("", |(_, rest)| rest.split("\n### ").next().unwrap_or(""));
        if section.is_empty() {
            report.add(CONFORM_MD, 1, format!("{module} の、変数と実装の対応の節が無い"));
        }
        let model = format!("tla/{module}.tla");
        let variables = model_variables(repo.text(&model));
        if variables.is_empty() {
            report.add(&model, 1, "VARIABLES を読めない");
        }
        for name in variables {
            let listed = section.contains(&format!("`{name}`")) || section.contains(&format!("`{name}["));
            if !listed {
                report.add_at(repo, &model, name, format!("変数 {name} と実装の値の対応を {CONFORM_MD} に書く"));
            }
            if !conform.contains(&format!("format!(\"{name} = ")) && !conform.contains(&format!("\"{name} = ")) {
                report.add_at(repo, &model, name, format!("変数 {name} を、実装の状態から作っていない ({CONFORM_RS})"));
            }
        }
    }
    let kept = [
        (CONFORM_RS, conform, "    assert!(explore::<D>(&fewer).is_err(), ", "モデルから遷移を抜くと一致しなくなることを確かめる"),
        (CONFORM_RS, conform, "    assert!(never_taken(&more, &taken).is_err(), ", "モデルに遷移を足すと一致しなくなることを確かめる"),
        (TLA_SH, script, "out=\"$(KOME_TLA_DUMPS=\"$graphs\" cargo test --release --locked -p kome --lib conform:: -- --nocapture 2>&1)\" || {", "突き合わせの試験を全て走らせる"),
        (TLA_SH, script, "    if line=\"$(echo \"$out\" | grep -o \"conform $module: .*\")\"; then", "モデルごとに、突き合わせが走ったことを見る"),
        (TLA_SH, script, "        failed=1\n    fi\ndone\nexit \"$failed\"\n", "突き合わせが走らなければ失敗にする"),
    ];
    for (path, text, needed, what) in kept {
        if !text.contains(needed) {
            report.add(path, 1, format!("モデルと実装の突き合わせが崩れている: {what}"));
        }
    }
}

/// モデル、実装から生成した表、その表が定める関係。
const GENERATED: [(&str, &str, &str); 6] = [
    ("IoLifecycle", "IoTable", "IoStep"),
    ("WaitRace", "WaitTable", "WaitDecide"),
    ("ProcessExit", "IoTable", "IoStep"),
    ("ProcessExit", "ExitTable", "ExitThread"),
    ("ProcessExit", "ExitTable", "ExitFinish"),
    ("ProcessExit", "ExitTable", "ExitComplete"),
];

fn tla_listed(repo: &Repo, report: &mut Report) {
    let expect = expectations(repo);
    for (path, _) in repo.under("tla/", ".cfg") {
        let name = path.trim_start_matches("tla/");
        if !expect.iter().any(|(cfg, _, _)| *cfg == name) {
            report.add(path, 1, format!("{EXPECT} に載っていない設定は実行されない"));
        }
    }
    let mut modules = BTreeSet::new();
    for (cfg, module, _) in &expect {
        modules.insert(*module);
        for file in [format!("tla/{cfg}"), format!("tla/{module}.tla")] {
            if !repo.has(&file) {
                report.add_at(repo, EXPECT, cfg, format!("{file} が無い"));
            }
        }
    }
    for (path, _) in repo.under("tla/", ".tla") {
        let module = path.trim_start_matches("tla/").trim_end_matches(".tla");
        let generated = module.ends_with("Table");
        if !generated && !modules.contains(module) {
            report.add(path, 1, format!("{EXPECT} に載っていないモデルは実行されない"));
        }
    }
    for module in &modules {
        let rows = || expect.iter().filter(|(_, of, _)| of == module);
        if !rows().any(|(_, _, want)| *want == "ok") || !rows().any(|(_, _, want)| *want != "ok") {
            report.add_at(repo, EXPECT, module, format!("{module}: 違反なしの設定と、反例の出る変種の両方が要る"));
        }
    }
    for (model, table, relation) in GENERATED {
        let path = format!("tla/{model}.tla");
        let text = repo.text(&path);
        let extends = text.lines().any(|line| line.starts_with("EXTENDS") && line.contains(table));
        let redefines = text.lines().any(|line| line.starts_with(&format!("{relation} ==")));
        if !extends || redefines {
            report.add_at(repo, &path, "EXTENDS", format!("{model} は {relation} を自分で書かず、実装から生成した {table} を使う"));
        }
        if !repo.text(&format!("tla/{table}.tla")).contains("手で書き換えない") {
            report.add(&format!("tla/{table}.tla"), 1, "実装から生成した表でなければならない");
        }
    }
}

fn camel(name: &str) -> String {
    name.split('_')
        .map(|part| {
            let mut chars = part.chars();
            chars.next().map_or_else(String::new, |first| first.to_uppercase().chain(chars).collect())
        })
        .collect()
}

fn operations_covered(repo: &Repo, report: &mut Report) {
    let sim = "crates/kome-testkit/src/sim.rs";
    let input = INPUT_RS;
    let calls: BTreeSet<String> =
        scanned(report, sim, repo.text(sim), true).map(|found| found.calls.into_iter().collect()).unwrap_or_default();
    let variants: BTreeSet<String> = scanned(report, input, repo.text(input), true)
        .map(|found| found.variants.into_iter().filter(|(of, _)| of == "Input").map(|(_, name)| name).collect())
        .unwrap_or_default();
    let mut operations = BTreeSet::new();
    for (path, text) in kernel_files(repo) {
        let Some(found) = scanned(report, path, text, true) else { continue };
        for (name, line) in &found.kernel_ops {
            operations.insert(camel(name));
            // `apply` は Input の入口で、Input の変種ではない。出力の取り出し (`poll_effect`) は、
            // 後の操作の結果を変えるので、入力として記録する。
            if name != "apply" && !variants.contains(&camel(name)) {
                report.add(path, *line, format!("操作 {name} に対応する Input::{} が無い", camel(name)));
            }
            if name != "apply" && !calls.contains(name) {
                report.add(path, *line, format!("操作 {name} を決定的シミュレーション ({sim}) が呼んでいない"));
            }
        }
    }
    // 写しと復元は状態を変えない操作 (`&self`) なので上の一覧に入らない。名指しで求める。
    for name in ["snapshot", "restore", "peek_effect"] {
        if !calls.contains(name) {
            report.add(sim, 1, format!("決定的シミュレーションが {name} を呼んでいない"));
        }
    }
    for variant in &variants {
        if !operations.contains(variant) {
            report.add_at(repo, input, &format!("{variant}("), format!("Input::{variant} に対応する Kernel の操作が無い"));
        }
    }
}

/// 確保しないと約束した操作 (docs/memory.md の二つ目の表)。
/// 容量の中でだけ追加する呼び出しの、入れ物の名前 (`self.space.limbo.push_within(..)` なら `limbo`)。
fn within_receivers(text: &str) -> Vec<(String, usize)> {
    let mut found = Vec::new();
    for (at, line) in text.lines().enumerate() {
        if line.trim_start().starts_with("//") {
            continue;
        }
        for call in [".push_within(", ".push_back_within(", ".extend_within("] {
            for (place, _) in line.match_indices(call) {
                let before = line.get(..place).unwrap_or("");
                let name: String = before.chars().rev().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
                found.push((name.chars().rev().collect(), at.saturating_add(1)));
            }
        }
    }
    found
}

fn capacity_audited(repo: &Repo, report: &mut Report) {
    let audit_rs = "crates/kome/src/audit.rs";
    let rows: Vec<Vec<&str>> = repo
        .text(CAPACITY)
        .lines()
        .filter(|line| !line.starts_with('#') && !line.trim().is_empty())
        .map(|line| line.split('\t').collect())
        .collect();
    if rows.is_empty() {
        report.add(CAPACITY, 1, "容量の表が無い、または空である");
    }
    let mut used = BTreeSet::new();
    for (path, text) in kernel_files(repo).filter(|(path, _)| !path.ends_with("/store.rs")) {
        for (name, line) in within_receivers(text) {
            let Some(row) = rows.iter().find(|row| row.first() == Some(&name.as_str())) else {
                report.add(path, line, format!("`{name}` へ確保なしで追加しているが、{CAPACITY} に容量を確保する操作が書かれていない"));
                continue;
            };
            used.insert(name.clone());
            if row.get(3) == Some(&"同じ操作") && !text.contains(&format!("{name}.reserve(")) {
                report.add(path, line, format!("`{name}` は「同じ操作」が確保すると書かれているが、このファイルに `{name}.reserve(` が無い"));
            }
        }
    }
    for row in &rows {
        let [name, reserves, uses, check] = row.as_slice() else {
            report.add_at(repo, CAPACITY, row.first().copied().unwrap_or(""), "列は 4 つ (入れ物、確保する操作、使う操作、確かめ方)");
            continue;
        };
        if reserves.trim().is_empty() || uses.trim().is_empty() {
            report.add_at(repo, CAPACITY, name, "確保する操作と使う操作を書く");
        }
        if !used.contains(*name) {
            report.add_at(repo, CAPACITY, name, format!("`{name}` へ確保なしで追加する呼び出しが kome に無い (表が古い)"));
        }
        if *check != "同じ操作" && !repo.text(audit_rs).contains(&format!("\"{check}\"")) {
            report.add_at(repo, CAPACITY, name, format!("audit.rs が「{check}」を報告しない (容量を検査していない)"));
        }
    }
}

fn checked_insert(repo: &Repo, report: &mut Report) {
    for (path, text) in repo.under("crates/kome-testkit/src/", ".rs") {
        for (at, line) in text.lines().enumerate() {
            let code = line.trim();
            // 対応表の insert は値を置き換えて古い値を返す。その返り値で重複を判定すると、
            // 拒否するときには既に置き換わっている。
            let judged = code.starts_with("match ") || code.contains(").is_some()") || code.contains(").is_none()");
            if !code.starts_with("//") && code.contains(".insert(") && code.contains(", ") && judged {
                report.add(path, at.saturating_add(1), "置き換えてから重複を判定している。entry() か contains_key() で先に確かめる");
            }
        }
    }
}

fn stale_at_lookup(repo: &Repo, report: &mut Report) {
    let id_rs = "crates/kome/src/id.rs";
    // error.rs は変種を定義するだけで、作らない。
    for (path, text) in kernel_files(repo).filter(|(path, _)| *path != id_rs && !path.ends_with("/error.rs")) {
        let Some(found) = scanned(report, path, text, true) else { continue };
        for (name, line) in &found.idents {
            if name == "Stale" {
                report.add(path, *line, "`Error::Stale` を直接作っている。公開の操作が受け取った ID は Arena::find / find_mut / take で引く (別インスタンスの ID を Foreign にする)");
            }
        }
    }
    for needed in [
        STALE_OR_FOREIGN,
        "(slot.generation == id.generation && slot.issuer == id.issuer).then_some(slot)",
    ] {
        if !repo.text(id_rs).contains(needed) {
            report.add(id_rs, 1, format!("表を引く処理が ID の発行元を照合していない (`{needed}`)"));
        }
    }
    // 書き換える口 (get_mut) と取り除く口 (remove) は、同じ照合をそれぞれ持つ。
    if repo.text(id_rs).matches(ISSUER_GUARD).count() != 2 {
        report.add(id_rs, 1, format!("書き換える口と取り除く口の両方が ID の発行元を照合していない (`{ISSUER_GUARD}`)"));
    }
}

/// 型の中の ID の数。`IoLinks` は通知先を二つ、`MapSource` は実体を一つ、`Completion` は I/O を一つ持つ。
fn ids_in(ty: &syn::Type) -> usize {
    let mut names = Vec::new();
    crate::scan::idents_of(ty, &mut names);
    names
        .iter()
        .map(|name| match name.as_str() {
            "IoLinks" => 2,
            "MapSource" | "Completion" => 1,
            // 実行インスタンスと worker の識別は、kome が発行する資源の ID ではない。
            "InstanceId" | "WorkerId" => 0,
            other => usize::from(other.ends_with("Id")),
        })
        .sum()
}

fn foreign_ids_tested(repo: &Repo, report: &mut Report) {
    let input = INPUT_RS;
    let test = "fn a_foreign_id_is_refused_in_every_position()";
    let body = repo.text(TESTS_RS).split_once(test).and_then(|(_, rest)| rest.split_once("\n}\n")).map_or("", |(body, _)| body);
    if body.is_empty() {
        report.add(TESTS_RS, 1, format!("試験 `{test}` が無い"));
    }
    for needed in [FOREIGN_REPLY, "assert_eq!(own.k, before, \"{at}: {shown} が状態を変えた\");"] {
        if !body.contains(needed) {
            report.add_at(repo, TESTS_RS, test, format!("試験が、拒否の理由と状態が変わらないことを確かめていない (`{needed}`)"));
        }
    }
    match syn::parse_file(repo.text(input)) {
        Ok(file) => {
            for item in &file.items {
                let syn::Item::Enum(found) = item else { continue };
                if found.ident != "Input" {
                    continue;
                }
                for variant in &found.variants {
                    let ids: usize = variant.fields.iter().map(|field| ids_in(&field.ty)).sum();
                    let tried = body.matches(&format!("Input::{}(", variant.ident)).count();
                    if tried < ids {
                        report.add_at(repo, input, &format!("{}(", variant.ident), format!("Input::{} は ID を {ids} 個受け取るが、別インスタンスの ID を渡す試験は {tried} 個 ({TESTS_RS} の `{test}`)", variant.ident));
                    }
                }
            }
        }
        Err(error) => report.add(input, 1, format!("構文を読めない: {error}")),
    }
    for (path, text) in kernel_files(repo) {
        let Ok(file) = syn::parse_file(text) else { continue };
        for item in &file.items {
            let syn::Item::Impl(block) = item else { continue };
            let is_kernel = matches!(&*block.self_ty, syn::Type::Path(path) if path.path.is_ident("Kernel"));
            for member in &block.items {
                let syn::ImplItem::Fn(method) = member else { continue };
                let reads = method.sig.receiver().is_some_and(|receiver| receiver.mutability.is_none());
                let ids: usize = method.sig.inputs.iter().map(|input| match input {
                    syn::FnArg::Typed(typed) => ids_in(&typed.ty),
                    syn::FnArg::Receiver(_) => 0,
                }).sum();
                let public = matches!(method.vis, syn::Visibility::Public(_));
                if is_kernel && public && reads && ids > 0 && !body.contains(&format!("k.{}(", method.sig.ident)) {
                    let line = method.sig.ident.span().start().line;
                    report.add(path, line, format!("問い合わせ `{}` に、別インスタンスの ID を渡す試験が無い ({TESTS_RS} の `{test}`)", method.sig.ident));
                }
            }
        }
    }
}

fn permit_returned(repo: &Repo, report: &mut Report) {
    for (path, text) in kernel_files(repo) {
        let Ok(file) = syn::parse_file(text) else {
            report.add(path, 1, "構文を読めない");
            continue;
        };
        for item in &file.items {
            let syn::Item::Impl(block) = item else { continue };
            for member in &block.items {
                let syn::ImplItem::Fn(method) = member else { continue };
                if !matches!(method.vis, syn::Visibility::Public(_)) {
                    continue;
                }
                let takes_permit = method.sig.inputs.iter().any(|input| match input {
                    syn::FnArg::Typed(typed) => {
                        matches!(&*typed.ty, syn::Type::Path(path) if path.path.segments.last().is_some_and(|last| last.ident == "RunPermit"))
                    }
                    syn::FnArg::Receiver(_) => false,
                });
                let mut output = Vec::new();
                if let syn::ReturnType::Type(_, ty) = &method.sig.output {
                    crate::scan::idents_of(ty, &mut output);
                }
                if takes_permit && !output.iter().any(|name| name == "NotRelinquished") {
                    let line = method.sig.ident.span().start().line;
                    report.add(path, line, format!("`{}` は実行権を値で受け取るが、拒否したときに返さない (失敗の型を NotRelinquished にする)", method.sig.ident));
                }
            }
        }
    }
}

/// 関数の本体の行の範囲を集める。
#[derive(Default)]
struct Bodies(Vec<(String, usize, usize)>);

impl Bodies {
    fn push(&mut self, name: &syn::Ident, block: &syn::Block) {
        let span = block.brace_token.span;
        self.0.push((name.to_string(), span.open().start().line, span.close().end().line));
    }
}

impl<'ast> syn::visit::Visit<'ast> for Bodies {
    fn visit_item_fn(&mut self, node: &'ast syn::ItemFn) {
        self.push(&node.sig.ident, &node.block);
        syn::visit::visit_item_fn(self, node);
    }

    fn visit_impl_item_fn(&mut self, node: &'ast syn::ImplItemFn) {
        self.push(&node.sig.ident, &node.block);
        syn::visit::visit_impl_item_fn(self, node);
    }
}

fn advance_bounded(repo: &Repo, report: &mut Report) {
    let timer = repo.text(TIMER_RS);
    // 区切るのは、目安に達していて、次の期限の時刻が直前に処理した期限と違うときだけ。
    if !timer.contains("if taken >= batch && last != Some(entry.at) {") || !timer.contains("let batch = self.limits.advance_batch().get();") {
        report.add_at(repo, TIMER_RS, "pub fn advance(", "advance が、目安の数を処理したところ (同じ時刻の期限を処理し終えたところ) で返っていない");
    }
    // kome の外で advance を呼ぶ関数は、残りがあるかを見る。
    for (path, text) in repo.under("", ".rs") {
        if path.starts_with(KOME_SRC) || path.starts_with("crates/kome-lint/") {
            continue;
        }
        let Ok(file) = syn::parse_file(text) else { continue };
        let mut bodies = Bodies::default();
        syn::visit::Visit::visit_file(&mut bodies, &file);
        let lines: Vec<&str> = text.lines().collect();
        for (name, first, last) in &bodies.0 {
            let body = lines.get(first.saturating_sub(1)..*last).unwrap_or(&[]);
            let calls = body.iter().any(|line| line.contains(".advance("));
            if calls && !body.iter().any(|line| line.contains(".more()")) {
                report.add(path, *first, format!("`{name}` は advance を呼ぶが、残りがあるか (Advanced::more) を見ていない"));
            }
        }
    }
}

fn independent_model(repo: &Repo, report: &mut Report) {
    let Some(found) = scanned(report, PAGES_RS, repo.text(PAGES_RS), true) else { return };
    let mut after_kome = false;
    for (name, line) in &found.idents {
        // `kome::` の次に来てよい名前は BackingId だけ。kome の型と判定の名前は、どこにも書かない。
        let borrowed = after_kome && name != "BackingId";
        let judged = matches!(name.as_str(), "Prot" | "Access" | "allows" | "covers" | "Kernel" | "translate");
        if borrowed || judged {
            report.add(PAGES_RS, *line, format!("モデルが kome の `{name}` を使っている。モデルは自分の表現で判定する"));
        }
        after_kome = name == "kome";
    }
    for needed in ["self.check_merged(process, first, count)?;", "&& model.continues(page, PAGE)"] {
        if !repo.text(SIM_RS).contains(needed) {
            report.add(SIM_RS, 1, format!("決定的シミュレーションが、権限の変更の後に項目がまとまったことをモデルと比べていない (`{needed}`)"));
        }
    }
}

fn reference_independent(repo: &Repo, report: &mut Report) {
    if !repo.has(REFERENCE_MODELS_RS) {
        report.add(REFERENCE_MODELS_RS, 1, "参照モデルの module が無い");
        return;
    }
    let Some(found) = scanned(report, REFERENCE_MODELS_RS, repo.text(REFERENCE_MODELS_RS), true) else { return };
    // コメントの外に `kome` が一度でも出れば、モデルが kome の型か判定を借りている。
    for (name, line) in &found.idents {
        if name == "kome" {
            report.add(REFERENCE_MODELS_RS, *line, "参照モデルが kome の名前を使っている。モデルは自分の表現だけで期待値を作る");
        }
    }
}

fn trace_complete(repo: &Repo, report: &mut Report) {
    let input = INPUT_RS;
    let variants = scanned(report, input, repo.text(input), true).map(|found| found.variants).unwrap_or_default();
    let (lib, words, tests) = (repo.text(TRACE_RS), repo.text(TRACE_WORDS_RS), repo.text(TRACE_TESTS_RS));
    let mut inputs = 0usize;
    for (of, name) in &variants {
        if of == "Input" {
            inputs = inputs.saturating_add(1);
            // 書く側は Input の全ての項目を並べるので、足りなければコンパイルできない。読む側と試験は名前で分ける。
            for (path, text, needed, what) in [
                (TRACE_WORDS_RS, words, format!("        \"{name}\" => {{"), "記録を読む側 (apply_input) に無い"),
                (TRACE_WORDS_RS, words, format!("Input::{name}"), "記録を書く側 (write_input) に無い"),
                (TRACE_TESTS_RS, tests, format!("\"{name}\","), "全ての操作を記録して再生する試験の一覧に無い"),
                (TRACE_TESTS_RS, tests, format!("Input::{name}"), "試験が作る操作に無い"),
            ] {
                if !text.contains(&needed) {
                    report.add(path, 1, format!("Input::{name} が、{what}"));
                }
            }
        }
        // 返答が返した ID と実行権は、番号の表に入れる。新しい返答は、入れるものが無いことも書く。
        if of == "Reply" && lib.matches(&format!("Reply::{name}")).count() < 2 {
            report.add(TRACE_RS, 1, format!("Reply::{name} を、番号の表 (learn) と実行権の保持 (keep) の両方で扱う"));
        }
    }
    if !tests.contains(&format!("const KINDS: u64 = {inputs};")) {
        report.add(TRACE_TESTS_RS, 1, format!("試験が作る操作の種類の数を、Input の項目の数 ({inputs}) に合わせる"));
    }
    let kept = [
        (TRACE_RS, "        if recorded != replayed {\n            return Err(Stopped::Mismatch {", "返答が記録と違ったら、その行で止まる"),
        (TRACE_RS, "            return Err(Stopped::NotReplayable { line: at, input: input.to_owned() });", "再生できない入力で止まる"),
        (TRACE_TESTS_RS, "fn the_saved_recording_still_replays() {", "保存してある記録を再生する試験"),
        (TRACE_TESTS_RS, "fn any_damage_to_the_text_stops_the_replay(", "記録を壊すと再生が止まる試験"),
        (TRACE_TESTS_RS, "fn a_missing_input_stops_the_replay(", "入力を抜くと再生が止まる試験"),
        (TRACE_TESTS_RS, "fn a_changed_reply_is_a_mismatch_at_that_line(", "返答を変えると不一致になる試験"),
    ];
    for (path, needed, what) in kept {
        if !repo.text(path).contains(needed) {
            report.add(path, 1, format!("記録と再生の約束が崩れている: {what}"));
        }
    }
    if !repo.has("crates/kome-trace/tests/golden/basic.trace") {
        report.add(TRACE_TESTS_RS, 1, "保存してある記録 (tests/golden/basic.trace) が無い");
    }
    // 記録の形式は、kome と標準ライブラリだけで読み書きする。
    let manifest = repo.text("crates/kome-trace/Cargo.toml");
    let deps = manifest.split_once("[dependencies]\n").map_or("", |(_, rest)| rest.split("\n[").next().unwrap_or(""));
    if deps.lines().filter(|line| !line.trim().is_empty()).collect::<Vec<_>>() != ["kome = { path = \"../kome\" }"] {
        report.add("crates/kome-trace/Cargo.toml", 1, "kome-trace が依存するのは kome だけにする");
    }
}

fn run_queue_kept(repo: &Repo, report: &mut Report) {
    // 列とその中の位置を書くのは runq.rs だけ。ほかの場所が書くと、位置と席がずれる。
    let writes = [
        ("self.ready.push", "列へ入れる"),
        ("kernel.ready.push", "列へ入れる"),
        ("self.ready.pop", "列から取り出す"),
        ("self.ready.swap", "列を並べ替える"),
        ("self.ready.remove", "列から取り出す"),
        ("self.ready.get_mut", "列の席を書き換える"),
        (".queued = ", "列の中の位置を書く"),
        (".turn = ", "実行待ちになった順番を書く"),
    ];
    // 列を全て見るのは、検査 (audit.rs) だけ。貸す相手を選ぶために全て見ると、スレッドの数に比例して遅くなる。
    let scans = ["self.ready.iter()", "self.ready.position(", "self.ready.as_slice()"];
    for (path, text) in repo.under(KOME_SRC, ".rs") {
        if path == RUNQ_RS || path == TESTS_RS {
            continue;
        }
        for (at, line) in text.lines().enumerate() {
            for (write, what) in writes {
                if line.contains(write) {
                    report.add(path, at.saturating_add(1), format!("{what}のは {RUNQ_RS} だけにする"));
                }
            }
            if path != "crates/kome/src/audit.rs" && scans.iter().any(|scan| line.contains(scan)) {
                report.add(path, at.saturating_add(1), "実行待ちの列を全て見ない。貸す相手は列の先頭、名指しはスレッドが持つ位置で引く");
            }
        }
    }
    let kept = [
        (SCHED_RS, "        let at = 0;\n        if self.ready.is_empty() {\n            return Ok(None);\n        }\n        self.lend(worker, at).map(Some)", "grant は列の先頭を貸す"),
        (SCHED_RS, "                self.flush_limbo(process)?;\n                self.let_in(process)?;\n", "古い世代の実行が無くなったら、外していたスレッドを列へ戻す"),
        (MEM_RS, "        if barred {\n            // 残っている間は、このプロセスのスレッドへ実行権を貸さない (台帳 MEM-3)。\n            self.hold_back(process)?;\n", "古い世代の実行が残る間、そのプロセスのスレッドを列から外す"),
        (RUNQ_RS, "pub(crate) const fn lent_before(a: (Priority, u64), b: (Priority, u64)) -> bool {", "貸す順序は整数だけの関数で決め、Kani が全ての値で示す"),
        ("crates/kome/src/proofs.rs", "fn the_lending_order_is_a_strict_total_order() {", "貸す順序が必ず付くことを Kani が示す"),
        ("crates/kome/src/audit.rs", "parent.is_none_or(|parent| !waiting.ahead_of(parent)),", "検査が、列の先頭が最も先に貸す席であることを確かめる"),
    ];
    for (path, needed, what) in kept {
        if !repo.text(path).contains(needed) {
            report.add(path, 1, format!("実行待ちの列の約束が崩れている: {what}"));
        }
    }
    // 並べ替えの繰り返しは、木の深さで必ず止まる形にする。手順は heap.rs の一つだけで、実行待ちの列と期限の列が
    // 共に使う (Kani が a_heap_keeps_its_order_and_every_seat で示すのはこの手順。自前レビュー 282563c §R9)。
    let heap = repo.text(HEAP_RS);
    if heap.matches("    for _ in 0..usize::BITS {").count() != 2 || heap.contains("loop {") {
        report.add(HEAP_RS, 1, "席を上下へ動かす繰り返しは、回数に上限のある形 (`for _ in 0..usize::BITS`) で書く");
    }
    for path in [RUNQ_RS, DUE_RS] {
        let text = repo.text(path);
        let own = [".swap(", "fn rise(", "fn sink("].iter().any(|needle| text.contains(needle));
        if own || !text.contains("heap::place(") {
            report.add(path, 1, "列の並べ替えは heap.rs の手順 (heap::place・heap::detach・heap::rebuild) だけで行う。列ごとの手順を持たない");
        }
    }
}

fn host_failed_final(repo: &Repo, report: &mut Report) {
    // 呼び出しの式と、それがどの impl のどの関数にあるかを構文で見る (文字列の数え上げではない。レビュー e1a4c2c §2.8)。
    let files: Vec<(&str, &str)> = repo.under("crates/kome-host-std/src/", ".rs").filter(|(path, _)| !path.ends_with("/tests.rs")).collect();
    for (path, line, message) in crate::host_shape::check((HOST_RS, repo.text(HOST_RS)), (STAGE_RS, repo.text(STAGE_RS)), &files) {
        report.add(&path, line, message);
    }
}

fn host_single_writer(repo: &Repo, report: &mut Report) {
    let host = repo.text(HOST_RS);
    // 同期の部品は sync.rs だけが選ぶ。ほかの場所が標準のものを直接使うと、Loom から見えない。
    let sync_rs = "crates/kome-host-std/src/sync.rs";
    // src/tests.rs は、Loom と Shuttle では組まない実スレッドの試験 (錠の中身に触れる) だけを持つ。
    let real_threads = "crates/kome-host-std/src/tests.rs";
    for (path, text) in repo.under("crates/kome-host-std/src/", ".rs") {
        if path == sync_rs || path == real_threads {
            continue;
        }
        for (at, line) in text.lines().enumerate() {
            if line.contains("std::sync") || line.contains("std::thread") || line.contains("loom::") || line.contains("shuttle::") {
                report.add(path, at.saturating_add(1), format!("同期の部品は {sync_rs} を通して使う (Loom と Shuttle が差し替えられるように)"));
            }
        }
    }
    // 錠は一つだけ (錠の中から別の錠を取らないので、錠の順序を取り違える相手が無い。docs/architecture.md の
    // 「不正な操作を記述できない API」)。二つ目の錠を足すなら、順序を型で決めてから。
    let locks: usize = repo
        .under("crates/kome-host-std/src/", ".rs")
        .filter(|(path, _)| *path != sync_rs && *path != real_threads)
        .map(|(_, text)| text.lines().filter(|line| !line.trim_start().starts_with("//")).map(|line| line.matches("Mutex<").count() + line.matches("RwLock<").count()).sum::<usize>())
        .sum();
    if locks != 1 {
        report.add(HOST_RS, 1, format!("参照ホストの錠が {locks} 個ある。錠は一つ (Mutex<Behind>) だけにする (二つあると取る順序の取り違えで行き詰まる)"));
    }
    let sync = repo.text(sync_rs);
    for needed in [
        "#[cfg(loom)]\npub(crate) use loom::sync::{Arc, Condvar, Mutex, MutexGuard, atomic::AtomicBool, atomic::AtomicU64, atomic::Ordering};",
        "#[cfg(shuttle)]\npub(crate) use shuttle::sync::{Arc, Condvar, Mutex, MutexGuard, atomic::AtomicBool, atomic::AtomicU64, atomic::Ordering};",
        "#[cfg(not(any(loom, shuttle)))]\npub(crate) use std::sync::{Arc, Condvar, Mutex, MutexGuard, atomic::AtomicBool, atomic::AtomicU64, atomic::Ordering};",
    ] {
        if !sync.contains(needed) {
            report.add(sync_rs, 1, "同期の部品を、Loom のもの、Shuttle のもの、標準のものの同じ組で差し替える");
        }
    }
    let kept = [
        (HOST_RS, "            drop(state);\n            let lent = run.permit().run();\n            let (permit, context) = run.parts();\n            let stopped = match catch_unwind(AssertUnwindSafe(|| executor.run(permit, context))) {\n                Ok(stopped) => stopped,\n                Err(_panic) => return Err(self.give_up(worker, lent, run)),\n            };\n            let mut back = self.admit(self.lock(self.arrive()))?;\n", "ゲストは錠を放してから実行し、戻ったら取り直す。実行器の panic は捕まえて、実行を kome から取り戻す"),
        (HOST_RS, "                start_run(&mut inner.kernel, permit, &mut inner.contexts)\n            };\n            let mut run = state.checked(started)?;", "文脈は start_run で取り出す"),
        (CAUGHT_RS, "        let finished = finish_run(&mut state.kernel, run, stopped, &mut state.contexts);\n        state.checked(finished)", "実行権は finish_run で返す"),
    ];
    for (path, needed, what) in kept {
        if !repo.text(path).contains(needed) {
            report.add(path, 1, format!("参照ホストの約束が崩れている: {what}"));
        }
    }
    if host.matches("executor.run(").count() != 1 {
        report.add_at(repo, HOST_RS, "executor.run(", "ゲストを実行する場所は一つだけにする");
    }
    // 実行権の貸し借りは kome の入口 (start_run / finish_run) に任せ、自分で返さない。
    if let Some(at) = host.lines().position(|line| line.contains(".relinquish(")) {
        report.add(HOST_RS, at.saturating_add(1), "参照ホストが実行権を自分で返している。finish_run を使う");
    }
    let loom = repo.text(LOOM_RS);
    for needed in [
        "    explore(1, 1, 1, None);",
        "    explore(2, 1, 1, Some(7));",
        "    explore(2, 2, 0, Some(7));",
        "        host.with(|state| state.kernel.unsuspend_thread(guest)).unwrap().unwrap();",
        "        let host = support::finished_host(2, Clock::manual(Instant::from_nanos(0)));",
        "        support::interrupt_names_one_run(Clock::manual(Instant::from_nanos(0)), thread::yield_now, |work| {",
        "        host.wait_until(|state| state.personality().process_exited).unwrap();",
        "            assert_eq!(worker.join().unwrap(), Ok(()));",
        "        support::check(&host, &made, yields);\n",
    ] {
        if !loom.contains(needed) {
            report.add(LOOM_RS, 1, format!("Loom の検査が足りない (`{}`)", needed.trim()));
        }
    }
    let script = repo.text(LOOM_SH);
    for (needed, why) in [
        ("RUSTFLAGS=\"--cfg loom\" cargo test -p kome-host-std --test loom --release --locked 2>&1 | tee \"$log\"\n", "進み方を試す"),
        ("if RUSTFLAGS=\"--cfg loom --cfg loom_broken\" cargo test -p kome-host-std --test loom --release --locked >\"$log\" 2>&1; then\n", "通知を抜いた誤りが見つかることを確かめる"),
        ("if ! grep -q \"deadlock\" \"$log\"; then\n", "見つかった理由が行き詰まりであることを確かめる"),
    ] {
        if !script.contains(needed) {
            report.add(LOOM_SH, 1, format!("Loom のスクリプトが足りない: {why}"));
        }
    }
    let shuttle = repo.text(SHUTTLE_SH);
    for (needed, why) in [
        ("RUSTFLAGS=\"--cfg shuttle\" cargo test -p kome-host-std --test shuttle --release --locked 2>&1 | tee \"$log\"\n", "筋書きを走らせる"),
        ("if ! grep -q \"^deadlock! blocked tasks\" \"$log\"; then\n", "見つかった理由が行き詰まりであることを確かめる"),
    ] {
        if !shuttle.contains(needed) {
            report.add(SHUTTLE_SH, 1, format!("Shuttle のスクリプトが足りない: {why}"));
        }
    }
    // 筋書きの中では、誰もホストを閉じない (仕事が終わったホストが自分で閉じ、worker が自分で戻ることを見る)。
    if let Some(at) = repo.text(SHUTTLE_RS).lines().position(|line| line.contains(".close()")) {
        report.add(SHUTTLE_RS, at.saturating_add(1), "Shuttle の筋書きがホストを閉じている。閉じるのはホスト自身に任せる");
    }
}

fn lost_runs(repo: &Repo, report: &mut Report) {
    let host = repo.text(HOST_RS);
    // ゲストを実行する場所は一つで、そこは panic を捕まえる。捕まえなければ実行権は巻き戻しで失われ、
    // スレッドは実行中のまま、worker も空かない。
    let caught = "catch_unwind(AssertUnwindSafe(|| executor.run(permit, context)))";
    if host.matches("executor.run(").count() != 1 || !host.contains(caught) {
        report.add_at(repo, HOST_RS, "executor.run(", format!("実行器は一か所で、panic を捕まえて呼ぶ (`{caught}`)"));
    }
    // 実行を取り戻すのは、panic を捕まえて実行器が二度と動かないと分かった一か所だけ。動いている実行器の
    // 実行を取り戻すと、古い世代の保留が外れて使用中の実体を回収しうる (レビュー 38ccff8 §A1)。
    let abandons: usize = repo.under("crates/kome-host-std/src/", ".rs").filter(|(path, _)| *path != HOST_TESTS_RS_INNER).map(|(_, text)| text.matches("abandon_run(").count()).sum();
    if abandons != 1 || !host_fn(host, "fn give_up(").contains(".abandon(worker, lent)") {
        report.add_at(repo, HOST_RS, "fn give_up(", "実行の取り戻し (abandon_run) は、panic を捕まえた後の一か所 (give_up から Behind::abandon) だけで呼ぶ");
    }
}

fn interrupt_seats(repo: &Repo, report: &mut Report) {
    // 貸し出しは席を取らない。取れば、資源で席が尽きたときに貸せなくなる。
    let sched = repo.text(SCHED_RS);
    if let Some(at) = sched.lines().position(|line| line.contains(".promise(")) {
        report.add(SCHED_RS, at.saturating_add(1), "実行権の貸し借りが Effect の席を予約している。中断の席はスレッドを作るときに予約する");
    }
    // 中断の要求は emit_interrupt だけが出し、それを呼ぶのは中断を求める一か所 (Kernel::interrupt) だけ。
    for (path, text) in kernel_files(repo) {
        let callers = text.matches("emit_interrupt(").count();
        let allowed = match path {
            "crates/kome/src/thread.rs" => 1,
            EFFECT_RS => usize::MAX,
            _ => 0,
        };
        if callers > allowed || text.contains("emit(Effect::Interrupt") {
            report.add_at(repo, path, "Effect::Interrupt", "中断の要求を Kernel::interrupt の外から出している (席の数え方が崩れる)");
        }
    }
    if !repo.text("crates/kome/src/thread.rs").contains("self.effects.emit_interrupt(worker, thread, run)") {
        report.add("crates/kome/src/thread.rs", 1, "Kernel::interrupt が emit_interrupt を通していない");
    }
}

fn host_entries(repo: &Repo, report: &mut Report) {
    let host = repo.text(HOST_RS);
    // worker の数を Kernel と別に渡す入口があると、上限より多い席を作れる。
    if host.lines().any(|line| line.contains("pub fn new(") && line.contains("workers")) {
        report.add_at(repo, HOST_RS, "pub fn new(", "Host::new が worker の数を受け取っている。Kernel の上限 (limits().workers()) から取る");
    }
    if !host.contains("        let _seat = self.take_seat(worker)?;\n") {
        report.add_at(repo, HOST_RS, "pub fn work<", "work が入口で worker の席を取っていない (同じ番号の二人目を拒めない)");
    }
    let exec = repo.text(EXEC_RS);
    if !exec.lines().any(|line| line.contains("pub fn insert(&mut self, kernel: &Kernel,")) {
        report.add_at(repo, EXEC_RS, "pub fn insert(", "Contexts::insert が Kernel を受け取っていない (別の Kernel や終わったスレッドの文脈を拒めない)");
    }
}

fn run_identity(repo: &Repo, report: &mut Report) {
    let kept = [
        (SIM_TESTS_RS, "        \"run:again-after-interrupt\",\n        \"run:other-thread-after-interrupt\",\n", "決定的シミュレーション: 求めが残った worker への次の貸し出しに到達する"),
    ];
    for (path, needed, what) in kept {
        if !repo.text(path).contains(needed) {
            report.add(path, 1, format!("実行の識別の約束が崩れている: {what} (`{}`)", needed.trim()));
        }
    }
}

fn bench_listed(repo: &Repo, report: &mut Report) {
    let bench = repo.text(BENCH_RS);
    let doc = repo.text(BENCH_MD);
    // 測定をまとめた関数 (`fn 名前(bench: &Bench)`) は、全て main から呼ぶ。
    for (at, line) in bench.lines().enumerate() {
        let Some(name) = line.strip_prefix("fn ").and_then(|rest| rest.strip_suffix("(bench: &Bench) {")) else { continue };
        if !bench.contains(&format!("    {name}(&bench);\n")) {
            report.add(BENCH_RS, at.saturating_add(1), format!("測定 `{name}` が main から呼ばれていない"));
        }
    }
    // 測定の名前 (かっこの前まで) は、文書の表に載せる。
    let mut names = 0usize;
    for (at, line) in bench.lines().enumerate() {
        let Some((_, rest)) = line.split_once("measure(\"").or_else(|| line.split_once("format!(\"")) else { continue };
        let name = rest.split(['"', '(']).next().unwrap_or("").trim();
        names = names.saturating_add(1);
        if name.is_empty() || !doc.lines().any(|row| row.starts_with(&format!("| {name}"))) {
            report.add(BENCH_RS, at.saturating_add(1), format!("測定「{name}」が {BENCH_MD} の表に無い"));
        }
    }
    if names == 0 {
        report.add(BENCH_RS, 1, "測定が一つも無い");
    }
    if !repo.text("crates/kome-bench/Cargo.toml").contains("[[bench]]\nname = \"kernel\"\nharness = false") {
        report.add("crates/kome-bench/Cargo.toml", 1, "測定は自前の計測器で動かす (`--smoke` を受け取れるように)");
    }
    // 遅くなっていないことの判定。記録の行は文書の表の操作で、表の操作は (錠を奪い合う測定を除いて) 全て記録にある。
    if !repo.has(BENCH_GATE) {
        report.add(BENCH_GATE, 1, "判定に使う記録が無い (`cargo bench -p kome-bench -- --baseline docs/bench-gate.tsv`)");
        return;
    }
    let gate = repo.text(BENCH_GATE);
    let recorded: Vec<&str> = gate.lines().filter(|line| !line.starts_with('#')).filter_map(|line| line.split_once('\t')).map(|(name, _)| name).collect();
    for (at, line) in gate.lines().enumerate() {
        let Some((name, _)) = line.split_once('\t').filter(|_| !line.starts_with('#')) else { continue };
        if !doc.contains(&format!("| {name} |")) {
            report.add(BENCH_GATE, at.saturating_add(1), format!("記録の操作「{name}」が {BENCH_MD} の表に無い"));
        }
    }
    for (at, row) in doc.lines().enumerate() {
        let Some(name) = row.strip_prefix("| ").and_then(|rest| rest.split(" | ").next()) else { continue };
        let measured = row.split(" | ").nth(1).is_some_and(|cell| cell.trim().parse::<f64>().is_ok());
        if measured && !name.contains("worker 4 個") && !recorded.contains(&name) {
            report.add(BENCH_MD, at.saturating_add(1), format!("操作「{name}」が、判定に使う記録 ({BENCH_GATE}) に無い"));
        }
    }
    // 数の記録の行は、判定に使う時間の記録の操作と、基準の仕事である (同じ操作を、時間と数の両方で見る)。
    if !repo.has(BENCH_COUNTS) {
        report.add(BENCH_COUNTS, 1, "数の記録が無い (`cargo bench -p kome-bench -- --counts-baseline docs/bench-counts.tsv`)");
        return;
    }
    let counted: Vec<&str> = repo.text(BENCH_COUNTS).lines().filter(|line| !line.starts_with('#')).filter_map(|line| line.split_once('\t')).map(|(name, _)| name).collect();
    for name in recorded.iter().filter(|name| !name.contains("参照ホスト")).chain(&["基準の仕事"]) {
        if !counted.contains(name) {
            report.add(BENCH_COUNTS, 1, format!("操作「{name}」が、数の記録に無い"));
        }
    }
    for (at, name) in counted.iter().enumerate() {
        if *name != "基準の仕事" && !recorded.contains(name) {
            report.add(BENCH_COUNTS, at.saturating_add(3), format!("数の記録の操作「{name}」が、時間の記録 ({BENCH_GATE}) に無い"));
        }
    }
    let lib = repo.text(BENCH_LIB);
    let kept = [
        ("                Bench::decide(&baseline, &least, reference, LIMIT, true)", "記録との比較は、記録の幅で、測っていない操作も失敗にする"),
        ("                Bench::decide(&theirs, &least, reference, AGAINST_LIMIT, false)", "一つ前のコミットとの比較は、狭い幅で行う"),
        ("fn the_gate_fails_an_operation_past_the_limit_and_one_that_was_not_measured()", "判定の規則の試験"),
    ];
    for (needed, what) in kept {
        if !lib.contains(needed) {
            report.add(BENCH_LIB, 1, format!("遅くなっていないことの判定が崩れている: {what} (`{needed}`)"));
        }
    }
    if !bench.contains("    if let Err(why) = bench.finish() {\n        eprintln!(\"kome-bench: {why}\");\n        std::process::exit(1);") {
        report.add_at(repo, BENCH_RS, "fn main()", "測定の後に判定していない、または判定の失敗で終了コードを変えていない");
    }
    // CI のスクリプトは、記録との比較と、一つ前のコミットとの比較の両方を行う。一つ前のコミットを
    // 取れないときに、黙って通さない。
    let script = repo.text(BENCH_SH);
    let steps = [
        ("cargo bench -p kome-bench --bench kernel --locked -- --record \"$work/all.tsv\")", "一つ前のコミットを、同じ機械で測って最小値を足し込む"),
        (
            "cargo run -q -p kome-bench --locked --bin bench-accepted -- \"$work/before.tsv\" docs/bench-gate.tsv \"$work/counts-before.tsv\" docs/bench-counts.tsv >\"$work/accepted.txt\"\n",
            "比較から外すのは、時間か命令の数の記録を幅より大きく引き上げた操作だけ (kome_bench::accepted)",
        ),
    ];
    for (needed, what) in steps {
        if !script.contains(needed) {
            report.add(BENCH_SH, 1, format!("性能の判定のスクリプトが足りない: {what} (`{}`)", needed.trim()));
        }
    }
}

fn verus_kept(repo: &Repo, report: &mut Report) {
    if !repo.has(VERUS_TSV) {
        report.add(VERUS_TSV, 1, "Verus が扱う関数の一覧が無い");
    }
    let listed: Vec<(&str, &str)> = repo
        .text(VERUS_TSV)
        .lines()
        .filter(|line| !line.starts_with('#') && !line.is_empty())
        .filter_map(|line| {
            let mut columns = line.split('\t');
            Some((columns.next()?, columns.next()?))
        })
        .collect();
    let (mut specs, mut trusted, mut loops, mut broken, mut lemmas) = (0usize, 0usize, 0usize, 0usize, 0usize);
    for (path, text) in repo.under(KOME_SRC, ".rs") {
        specs = specs.saturating_add(text.matches("verus_spec(").count());
        trusted = trusted.saturating_add(text.matches("verus_verify(external_body)").count());
        loops = loops.saturating_add(text.matches("verus_spec(\n        invariant\n").count());
        broken = broken.saturating_add(text.matches("fn verus_broken_").count());
        lemmas = lemmas.saturating_add(text.matches("\npub proof fn ").count());
        // 証明を飛ばす語は、どの形でも置かない。Mapping を中身の見えない型として渡す一か所だけを除く。
        let skip = ["ad", "mit()"].concat();
        for (at, line) in text.lines().enumerate() {
            let opaque = path == LOOKUP_RS && (line == "#[verifier::external_type_specification]" || line == "#[verifier::external_body]");
            let assumed = line.contains("assume(") && !line.contains("kani::assume(");
            let skips = assumed || line.contains(&skip) || line.contains("verifier::external") || line.contains("verus_verify(external)");
            if skips && !opaque {
                report.add(path, at.saturating_add(1), "Verus の証明を飛ばす指定を置かない");
            }
        }
    }
    let want = |kind: &str| listed.iter().filter(|(_, listed)| *listed == kind).count();
    if trusted != want("trusted") {
        report.add(VERUS_TSV, 1, format!("本体を確かめずに信じる定義が {trusted} 個 (一覧では {} 個)。増やさない", want("trusted")));
    }
    let functions = specs.saturating_sub(loops).saturating_sub(broken);
    if lemmas != want("lemma") {
        report.add(VERUS_TSV, 1, format!("Verus の補題 (pub proof fn) が {lemmas} 個 (一覧では {} 個)。減らさない。増やしたら一覧を直す", want("lemma")));
    }
    if functions.saturating_add(lemmas) != listed.len() || want("verified") == 0 {
        report.add(VERUS_TSV, 1, format!("Verus の仕様つきの関数が {functions} 個 (一覧では {} 個)。減らさない。増やしたら一覧を直す", listed.len()));
    }
    if broken != 1 {
        report.add(LOOKUP_RS, 1, "Verus が確かめていることを示す、わざと誤った定義 (`fn verus_broken_..`) が一つ要る");
    }
    // 一覧の関数は、その名前で、仕様つきで、あるべきファイルにある。
    for (function, kind) in &listed {
        let mut parts = function.split("::").skip(1);
        let module = parts.next().unwrap_or("");
        let name = function.rsplit("::").next().unwrap_or("");
        let text = repo.text(&format!("{KOME_SRC}{module}.rs"));
        let lemma = *kind == "lemma" && text.contains(&format!("\npub proof fn {name}("));
        let defined = lemma || text.match_indices(&format!("fn {name}(")).any(|(at, _)| {
            let before = text.get(..at).unwrap_or("");
            let attribute = before.rfind("#[cfg_attr(verus_keep_ghost, ").map_or("", |from| before.get(from..).unwrap_or(""));
            let own = !attribute.is_empty() && !attribute.contains("\n}\n");
            let body_trusted = attribute.contains("verus_verify(external_body)");
            own && attribute.contains("verus_spec(") && (body_trusted == (*kind == "trusted"))
        });
        if !defined || (*kind != "verified" && *kind != "trusted" && *kind != "lemma") {
            report.add(VERUS_TSV, 1, format!("{function} ({kind}) に当たる、Verus の仕様つきの関数が無い"));
        }
    }
    let mem = repo.text(MEM_RS);
    if let Some(at) = mem.lines().position(|line| line.contains("partition_point") || line.contains("binary_search")) {
        report.add(MEM_RS, at.saturating_add(1), "マッピングの表は lookup.rs の証明した探索で引く");
    }
    let script = repo.text(VERUS_SH);
    for (needed, why) in [
        ("\"${check[@]}\" >\"$out/clean.json\"\n", "証明を走らせる"),
        ("if ! grep -q '\"errors\": 0,' \"$out/clean.json\"; then\n", "証明できない関数が無いことを確かめる"),
        ("if \"${check[@]}\" --cfg verus_broken >\"$out/broken.json\" 2>\"$out/broken.log\"; then\n", "わざと誤った定義が拒まれることを確かめる"),
        ("if [ \"$refused\" != \"$broken\" ] ||", "拒まれた定義が、わざと誤った定義とちょうど同じであることを確かめる"),
        ("awk -F '\\t' '$2 == \"verified\" || $2 == \"lemma\" { print $1 }'", "補題も、証明した一覧と照合する"),
    ] {
        if !script.contains(needed) {
            report.add(VERUS_SH, 1, format!("Verus のスクリプトが足りない: {why}"));
        }
    }
}

fn refinements_kept(repo: &Repo, report: &mut Report) {
    if !repo.has(FLUX_TSV) {
        report.add(FLUX_TSV, 1, "篩型の仕様の一覧が無い");
    }
    let listed: Vec<(&str, usize, usize)> = repo
        .text(FLUX_TSV)
        .lines()
        .filter(|line| !line.starts_with('#') && !line.is_empty())
        .filter_map(|line| {
            let mut columns = line.split('\t');
            Some((columns.next()?, columns.next()?.parse().ok()?, columns.next()?.parse().ok()?))
        })
        .collect();
    // Flux は crate の全てのファイルを確かめる。crate ごとに、わざと誤った定義を一つ置き、その cfg で
    // 拒まれることを flux.sh が確かめる。
    for (crate_name, manifest_path, src, broken) in FLUX_CRATES {
        let manifest = repo.text(manifest_path);
        let table = manifest.split_once("[package.metadata.flux]\n").map_or("", |(_, rest)| rest.split("\n[").next().unwrap_or(""));
        for (needed, why) in [
            ("enabled = true", "Flux が crate を確かめない"),
            ("include = [\"src/**/*.rs\"]", "Flux が crate の全てのファイルを確かめない"),
            ("check-overflow = \"strict\"", "あふれを確かめないと、Flux は整数の上限を知らず、容量の式を証明できない"),
        ] {
            if !table.lines().any(|line| line == needed) {
                report.add(manifest_path, 1, format!("[package.metadata.flux] に `{needed}` が無い: {why}"));
            }
        }
        let defined: usize = repo.under(src, ".rs").map(|(_, text)| text.matches(&format!("#[cfg({broken})]\nfn flux_broken_")).count()).sum();
        let named: usize = repo.under(src, ".rs").map(|(_, text)| text.matches("fn flux_broken_").count()).sum();
        if crate_name != "kome" && (defined != 1 || named != 1) {
            report.add(manifest_path, 1, format!("Flux が {crate_name} を確かめていることを示す、`#[cfg({broken})]` のわざと誤った定義 (`fn flux_broken_..`) が一つ要る"));
        }
        let skip = ["flux::", "ig", "nore"].concat();
        for (path, text) in repo.under(src, ".rs") {
            if crate_name != "kome" && let Some(at) = text.lines().position(|line| line.contains(&skip)) {
                report.add(path, at.saturating_add(1), "Flux に無視させない。確かめられない定義は仕様を書かない");
            }
        }
        let script = repo.text(FLUX_SH);
        if !script.contains(&format!("\nbroken {broken} {crate_name} {src}\n").replace("/\n", "\n")) {
            report.add(FLUX_SH, 1, format!("Flux のスクリプトが、{crate_name} のわざと誤った定義が拒まれることを確かめない"));
        }
    }
    for (path, text) in repo.under(KOME_SRC, ".rs") {
        let specs = text.matches("flux::spec(").count();
        let trusted = text.matches("flux::trusted").count();
        let (want_specs, want_trusted) =
            listed.iter().find(|(listed, _, _)| *listed == path).map_or((0, 0), |(_, specs, trusted)| (*specs, *trusted));
        if specs != want_specs {
            report.add(path, 1, format!("篩型の仕様が {specs} 個 ({FLUX_TSV} では {want_specs} 個)。減らさない。増やしたら一覧を直す"));
        }
        if trusted != want_trusted {
            report.add(path, 1, format!("確かめずに信じる定義が {trusted} 個 ({FLUX_TSV} では {want_trusted} 個)。増やさない"));
        }
        // 無視の指定は、仕様を書いたまま確かめない抜け道になる。
        let skip = ["flux::", "ig", "nore"].concat();
        if let Some(at) = text.lines().position(|line| line.contains(&skip)) {
            report.add(path, at.saturating_add(1), "Flux に無視させない。確かめられない定義は仕様を書かない");
        }
        if specs == 0 {
            continue;
        }
        // わざと誤った定義がこのファイルで拒まれることを、flux.sh が確かめる。
        if text.matches("#[cfg(flux_broken)]\n").count() != 1 || text.matches("fn flux_broken_").count() != 1 {
            report.add(path, 1, "Flux がこのファイルを確かめていることを示す、わざと誤った定義 (`fn flux_broken_..`) が一つ要る");
        }
    }
    for (path, _, _) in &listed {
        if !repo.has(path) {
            report.add(FLUX_TSV, 1, format!("{path} が無い"));
        }
    }
    let script = repo.text(FLUX_SH);
    for (needed, why) in [
        ("RUSTFLAGS=\"-L $sysroot/lib\" cargo flux -p kome -p kome-host-std -p kome-trace\n", "全ての crate を確かめる"),
        ("    if RUSTFLAGS=\"-L $sysroot/lib --cfg $1\" cargo flux -p \"$2\" >\"$log\" 2>&1; then\n", "わざと誤った定義が拒まれることを確かめる"),
        ("if [ \"$(echo \"$refused\" | sed 's/.*:://' | sort -u)\" != \"$expected\" ]; then\n", "拒まれた定義が、わざと誤った定義とちょうど同じであることを確かめる"),
    ] {
        if !script.contains(needed) {
            report.add(FLUX_SH, 1, format!("Flux のスクリプトが足りない: {why}"));
        }
    }
    if script.matches("        exit 1\n").count() != 2 {
        report.add(FLUX_SH, 1, "わざと誤った定義が通ったとき、または拒まれた定義が合わないときは失敗させる");
    }
}

/// Lean の証明: 抜け道の語が無く、ファイルの名前空間が決まった形で、一覧の定理が実在する。
fn lean_kept(repo: &Repo, report: &mut Report) {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    for (path, text) in repo.under("lean/", ".lean") {
        for (at, line) in text.lines().enumerate() {
            for escape in LEAN_ESCAPES {
                let used = line.match_indices(escape).any(|(place, found)| {
                    let before = line.get(..place).and_then(|head| head.chars().next_back());
                    let after = line.get(place.saturating_add(found.len())..).and_then(|tail| tail.chars().next());
                    !before.is_some_and(word) && !after.is_some_and(word)
                });
                if used {
                    report.add(path, at.saturating_add(1), format!("Lean の証明を検査から外す語 `{escape}` を使っている"));
                }
            }
        }
        if let Some(module) = path.strip_prefix("lean/Kome/").and_then(|name| name.strip_suffix(".lean")) {
            let namespace = format!("namespace Kome.{module}\n");
            if !text.contains(&namespace) {
                report.add(path, 1, format!("定理の名前を一覧と照合できない: `{}` が無い", namespace.trim_end()));
            }
        }
    }
    let version = repo.text(LEAN_TOOLCHAIN).trim().strip_prefix("leanprover/lean4:v").unwrap_or("");
    if version.is_empty() || !repo.text(LEAN_INSTALL_SH).contains(&format!("\nversion={version}\n")) {
        report.add(LEAN_TOOLCHAIN, 1, format!("lean-toolchain の版が、{LEAN_INSTALL_SH} が入れる版と違う"));
    }
    if !repo.has(LEAN_TSV) {
        report.add(LEAN_TSV, 1, "Lean の定理の一覧が無い");
        return;
    }
    let ledger = repo.text(LEDGER);
    let mut listed = 0usize;
    for (at, line) in repo.text(LEAN_TSV).lines().enumerate().filter(|(_, line)| !line.starts_with('#') && !line.is_empty()) {
        let number = at.saturating_add(1);
        listed = listed.saturating_add(1);
        let cells: Vec<&str> = line.split('\t').collect();
        let [name, invariant, says, omits] = cells.as_slice() else {
            report.add(LEAN_TSV, number, "行の形が違う (定理、台帳、言っていること、言っていないこと)");
            continue;
        };
        if says.trim().is_empty() || omits.trim().is_empty() {
            report.add(LEAN_TSV, number, format!("{name}: 言っていることと、言っていないことの両方を書く"));
        }
        if !ledger.contains(&format!("id = \"{invariant}\"\n")) {
            report.add(LEAN_TSV, number, format!("{name}: 台帳に {invariant} が無い"));
        }
        let found = name.strip_prefix("Kome.").and_then(|rest| rest.split_once('.')).is_some_and(|(module, theorem)| {
            let text = repo.text(&format!("lean/Kome/{module}.lean"));
            text.lines().any(|line| line.strip_prefix("theorem ").is_some_and(|rest| rest.split([' ', ':', '(']).next() == Some(theorem)))
        });
        if !found {
            report.add(LEAN_TSV, number, format!("{name} という定理が lean/ に無い"));
        }
    }
    if listed == 0 {
        report.add(LEAN_TSV, 1, "Lean の定理の一覧が空である");
    }
}

/// 速い経路の表: 項目の列は、作った後に数を変えない (変換したコードが、列の番地を埋め込んでいる)。
fn fast_path(repo: &Repo, report: &mut Report) {
    let moving = ["push(", "insert(", "remove(", "pop(", "reserve(", "truncate(", "clear(", "swap_remove("];
    for (at, line) in repo.text(FAST_RS).lines().enumerate() {
        let assigned = line.contains("self.entries = ");
        let resized = line.match_indices("self.entries.").any(|(place, found)| {
            let rest = line.get(place.saturating_add(found.len())..).unwrap_or("");
            moving.iter().any(|call| rest.starts_with(call))
        });
        if assigned || resized {
            report.add(FAST_RS, at.saturating_add(1), "表の項目の列を、作った後に動かしている。列の番地は変換したコードが埋め込んでいる".to_owned());
        }
    }
}

/// 権限による失敗の種類を作るのは `fault_of` だけ (試験の外の kome の全てのファイル)。
fn fault_kinds(repo: &Repo, report: &mut Report) {
    let kinds = ["MemFaultKind::Denied", "MemFaultKind::Guarded", "MemFaultKind::CopyOnWrite"];
    for (path, text) in kernel_files(repo) {
        let body = text.split("\n#[cfg(test)]\nmod tests").next().unwrap_or(text);
        let mut judging = false;
        for (at, line) in body.lines().enumerate() {
            if line.starts_with("pub(crate) const fn fault_of(") {
                judging = true;
                continue;
            }
            if judging {
                judging = line != "}";
                continue;
            }
            let code = line.trim_start();
            if code.starts_with("//") {
                continue;
            }
            for kind in kinds {
                if code.contains(kind) {
                    report.add(path, at.saturating_add(1), format!("`{kind}` を fault_of の外で作っている。権限による失敗の種類は fault_of だけが決める (基準の経路と速い経路が同じ答えを出すため)"));
                }
            }
        }
    }
}

fn backend_boundary(repo: &Repo, report: &mut Report) {
    let backend = repo.text(BACKEND_RS);
    // 境界は、ホストが呼べる公開の操作と問い合わせだけで書く。状態の中身には触れない。
    let allowed = ["translate", "next_mapping", "map_generation", "map", "unmap", "protect", "prepare_privatize", "privatize", "executable_views"];
    for (at, line) in backend.lines().enumerate() {
        if line.trim_start().starts_with("//") {
            continue;
        }
        for (place, _) in line.match_indices("kernel.") {
            let name: String = line.get(place.saturating_add(7)..).unwrap_or("").chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
            let called = line.get(place.saturating_add(7).saturating_add(name.len())..).is_some_and(|rest| rest.starts_with('('));
            if !called || !allowed.contains(&name.as_str()) {
                report.add(BACKEND_RS, at.saturating_add(1), format!("境界が Kernel の `{name}` に触れている。使えるのは {allowed:?} の呼び出しだけ"));
            }
        }
    }
    let kept = [
        ("    walk(kernel, process, addr, out.len(), Access::Read, |_, _, _| Ok(()))?;\n", "読み出しは、範囲の全体が読めることを先に確かめる"),
        ("    if generation != before {\n        observer.changed(", "権限が変わったときだけ知らせる"),
        ("        let seen = kernel.executable_views(span.backing(), span.offset(), len, |shown_in, range| code.invalidate(shown_in, range));", "監視つきの書き込みは、書いた実体を実行できる権限で見せている全ての場所 (別名) のコードを捨てさせる"),
    ];
    // backend が途中で失敗しても、失敗を返す前にコードを捨てさせる。
    let after_write = backend.split_once("    let mut written = Ok(());\n").map_or("", |(_, rest)| rest);
    if !after_write.split_once("    written.map_err(AccessError::Host)?;\n").is_some_and(|(before, _)| before.contains("kernel.executable_views(")) {
        report.add_at(repo, BACKEND_RS, "pub fn guest_write_watched", "監視つきの書き込みが、backend の失敗を返す前にコードを捨てさせていない");
    }
    for (needed, what) in kept {
        if !backend.contains(needed) {
            report.add(BACKEND_RS, 1, format!("backend との境界の約束が崩れている: {what}"));
        }
    }
    let sim = repo.text(SIM_RS);
    let compared = [
        ("guest_write_watched(&self.k, &mut flaky, &mut dropped, process, GuestAddr::new(start), &data)", "書き込みを監視つきの経路で行う"),
    ];
    let reached = "let all = [\"code:kept\", \"code:dropped\", \"code:dropped-alias\", \"code:dropped-after-failure\"];";
    if !repo.text(SIM_TESTS_RS).contains(reached) {
        report.add(SIM_TESTS_RS, 1, format!("決定的シミュレーションが、別名と途中の失敗でコードを捨てさせる書き込みに到達することを確かめていない (`{reached}`)"));
    }
    for (needed, what) in compared {
        if !sim.contains(needed) {
            report.add(SIM_RS, 1, format!("決定的シミュレーションが backend との境界を確かめていない: {what} (`{needed}`)"));
        }
    }
    if sim.matches(SHADOW_CHECKED).count() != 4 {
        report.add(SIM_RS, 1, "決定的シミュレーションが、アドレス空間を変える四つの操作 (map/unmap/protect/privatize) の全てで通知の結果を確かめていない");
    }
}

fn hot_paths(repo: &Repo, report: &mut Report) {
    // 待機を確定する道 (settle) と通信路の取り出し (drain_into) は、列の全体や要素ごとの反復をしない。
    for (path, function, banned, why) in [
        ("crates/kome/src/wait.rs", "    pub(crate) fn settle(", ".waiters.iter()", "待機を確定する道が待機列の全体を見ている (一度に起きる待機者の数の二乗になる)"),
        ("crates/kome/src/wait.rs", "    pub(crate) fn settle(", ".remove_first(", "待機を確定する道が、待機列から一本ずつ探して外している (成立しない待機が先頭に残ると二乗になる)"),
        ("crates/kome/src/wait.rs", "    pub(crate) fn settle(", "self.leave_wait(", "待機を確定する道が、走査中の待機列から一本ずつ外している (成立しない待機が先頭に残ると二乗になる)"),
        ("crates/kome/src/wait.rs", "    fn mark_stale(", ".remove_first(", "跡を数える道が、待機列から一本ずつ探して外している (レビュー 3d324ba §3)"),
        ("crates/kome/src/wait.rs", "    fn mark_stale(", ".waiters.", "跡を数える道が待機列に触れている (詰めるのは sweep_stale が一度だけ)"),
        ("crates/kome/src/wait.rs", "    pub(crate) fn settle(", "self.finish_wait(", "待機を確定する道が、走査中の待機列からも外す finish_wait を呼んでいる (finish_wait_except で走査中の列を除く)"),
        ("crates/kome/src/store.rs", "    pub(crate) fn drain_into(", "self.items.iter()", "通信路の中身を、両端キューを一つずつたどって写している (要素ごとの分岐になる)"),
    ] {
        let text = repo.text(path);
        let Some(start) = text.find(function) else {
            report.add(path, 1, format!("`{}` が見つからない", function.trim()));
            continue;
        };
        let body = text.get(start..).and_then(|rest| rest.find("\n    }\n").and_then(|end| rest.get(..end))).unwrap_or("");
        if body.contains(banned) {
            report.add_at(repo, path, function, why);
        }
    }
}

const SEATS_AT_CREATE: &str = "中断の席はスレッドを作るときに予約し、スレッドが終わるまで持つ";
const EMPTY_MESSAGES: &str = "メッセージの長さの上限が 0 の列は受け付ける。拒むのはメッセージの数が 0 か、流れのバイト数が 0";
/// 直した契約の言い方のうち、戻してはならないもの (レビュー 40582d5 §7)。
const STALE_CONTRACT_TEXTS: [(&str, &str); 6] = [
    ("中断の席は貸すときに予約", SEATS_AT_CREATE),
    ("実行権を貸すときに予約してある", SEATS_AT_CREATE),
    ("使わなかった中断の席を返し", "実行の終わりに外すのはキューに残った中断の要求で、席はスレッドの予約に残る"),
    ("形の数か容量が 0 なら", EMPTY_MESSAGES),
    ("数か容量が 0 か、", EMPTY_MESSAGES),
    ("試験 (`@test`)・証明 (`@kani`) を添える", "書き込みの後の失敗を許すのは @rollback だけ"),
];

fn contract_texts(repo: &Repo, report: &mut Report) {
    let files = kernel_files(repo).chain(std::iter::once((CONTRACTS_MD, repo.text(CONTRACTS_MD))));
    for (path, text) in files {
        for (at, line) in text.lines().enumerate() {
            for (stale, now) in STALE_CONTRACT_TEXTS {
                if line.contains(stale) {
                    report.add(path, at.saturating_add(1), format!("実装に合わない古い契約の言い方 `{stale}`。今の実装: {now}"));
                }
            }
        }
    }
    // 契約の検査 (kome-contract の check.rs) が受け付ける印は、全て docs/contracts.md の印の表にある。
    let check = repo.text("crates/kome-contract/src/check.rs");
    let docs = repo.text(CONTRACTS_MD);
    let Some(start) = check.find("    pub(super) fn check(&self, kind: &str") else {
        report.add("crates/kome-contract/src/check.rs", 1, "証拠の印を確かめる `check` が見つからない");
        return;
    };
    let body = check.get(start..).and_then(|rest| rest.find("\n    }\n").and_then(|end| rest.get(..end))).unwrap_or("");
    let kinds = body.lines().filter_map(|line| line.trim_start().strip_prefix('"')?.split('"').next()).filter(|kind| kind.chars().all(|c| c.is_ascii_lowercase()));
    for kind in kinds {
        let row = format!("| `@{kind}");
        let shared = format!("/ `@{kind}`");
        if !docs.contains(&row) && !docs.contains(&shared) {
            report.add(CONTRACTS_MD, 1, format!("契約の検査が受け付ける印 `@{kind}` が、印の表に無い"));
        }
    }
}

fn foreign_match(repo: &Repo, report: &mut Report) {
    let files: Vec<(&str, &str)> = ["crates/kome-contract/src/", "crates/kome-lint/src/"].into_iter().flat_map(|src| repo.under(src, ".rs")).collect();
    for (path, line, message) in crate::foreign_match::check(&files) {
        report.add(&path, line, message);
    }
}

fn flux_shapes(repo: &Repo, report: &mut Report) {
    // Flux が確かめるのは各 crate の src/**/*.rs (`[package.metadata.flux]` の include) である。
    let files: Vec<(&str, &str)> =
        ["crates/kome/src/", "crates/kome-host-std/src/", "crates/kome-trace/src/"].into_iter().flat_map(|src| repo.under(src, ".rs")).collect();
    for (path, line, message) in crate::flux_shapes::check(&files) {
        report.add(&path, line, message);
    }
}

fn holders_name(repo: &Repo, report: &mut Report) {
    let files: Vec<(&str, &str)> = kernel_files(repo).collect();
    for (path, line, message) in crate::holders::check(&files) {
        report.add(&path, line, message);
    }
}

fn observe_only_in_tests(repo: &Repo, report: &mut Report) {
    // 呼んでよいのは kome の試験と、kome-testkit だけ (kome-lint は規則の文と壊し方に書くだけ)。
    let allowed = |path: &str| path == TESTS_RS || path == "crates/kome/src/conform.rs" || path.starts_with("crates/kome-testkit/") || path.starts_with("crates/kome-lint/");
    for (path, text) in repo.all().filter(|(path, _)| path.ends_with(".rs") && path.starts_with("crates/")) {
        if allowed(path) {
            continue;
        }
        for (at, line) in text.lines().enumerate() {
            if (line.contains(".observe()") || line.trim_start().starts_with(".observe()")) && !line.trim_start().starts_with("//") {
                report.add(path, at.saturating_add(1), "保持を確かめない読み出し (`observe()`) を使っている。Personality とホストは、保持しているプロセスを名指す口を使う");
            }
        }
    }
}

fn process_quota(repo: &Repo, report: &mut Report) {
    // 割り当てと、プロセスごとに数える状態全体の上限は、Kernel::ceiling を通してだけ読む。比べ方は Ceiling の
    // 一つだけになる (レビュー 3d324ba §1)。
    for (path, text) in kernel_files(repo) {
        if path == PROCESS_RS || path.ends_with("/audit.rs") {
            continue;
        }
        for (at, line) in text.lines().enumerate() {
            for direct in ["self.limits.holdings()", "self.limits.mappings()", ".quota.", "Ceiling("] {
                if line.contains(direct) {
                    report.add(path, at.saturating_add(1), format!("`{direct}` を直接読んでいる。割り当ても見る `self.ceiling(process, Metered::..)` の上限と、その `admit` で比べる"));
                }
            }
        }
    }
    let process = repo.text(PROCESS_RS);
    for needed in ["self.limits.holdings().min(quota.holdings)", "self.limits.mappings().min(quota.mappings)"] {
        if !process.contains(needed) {
            report.add_at(repo, PROCESS_RS, "pub(crate) fn ceiling", format!("上限と割り当ての小さい方を取っていない (`{needed}`)"));
        }
    }
    // Metered の全ての変種は、割り当ての対応する項目を読む (上限なしに置き換えると落ちる)。
    for (variant, field) in [
        ("Threads", "u64::from(quota.threads)"),
        ("Ios", "u64::from(quota.ios)"),
        ("MappedBytes", "quota.mapped_bytes"),
        ("Timers", "u64::from(quota.timers)"),
        ("BackingBytes", "quota.backing_bytes"),
        ("ChannelBytes", "quota.channel_bytes"),
    ] {
        if !process.contains(&format!("            Metered::{variant} => {field},\n")) {
            report.add_at(repo, PROCESS_RS, "pub(crate) fn ceiling", format!("Metered::{variant} が割り当ての `{field}` を読んでいない"));
        }
    }
    let sites = [
        ("crates/kome/src/thread.rs", QUOTA_THREADS, "create_thread が、スレッドの数の割り当てを見ていない"),
        (IO_RS, "self.ceiling(process, Metered::Ios).admit(u64::from(owner.ios), u64::from(ios), crate::error::Resource::ProcessIos)?;", "prepare_io が、I/O 要求の数の割り当てを見ていない"),
        (MEM_RS, "self.ceiling(process, Metered::MappedBytes).admit(space.mapped_bytes(), total, Resource::MappedBytes)?;", "map が、実体つきのバイト数の割り当てを見ていない"),
        (TIMER_RS, QUOTA_TIMERS_BEFORE, "create_timer が、タイマの数の割り当てを、プロセスの記録で見ていない (レビュー 38ccff8 §S1)"),
        (TIMER_RS, "self.ceiling(process, Metered::Timers).admit(u64::from(before), u64::from(charged), Resource::Timers)?;", "create_timer が、タイマの数の割り当てを見ていない (レビュー 38ccff8 §S1)"),
        (MEM_RS, QUOTA_BACKING_BYTES, "create_backing が、作った実体の長さの割り当てを、プロセスの記録で見ていない (レビュー 38ccff8 §P3)"),
        (IPC_RS, QUOTA_CHANNEL_BYTES, "create_channel が、作った通信路の容量の割り当てを、プロセスの記録で見ていない (レビュー 38ccff8 §P3)"),
        (TIMER_RS, "maker.charged.timers = maker.charged.timers.checked_sub(1)", "タイマを消すときに、作ったプロセスの記録から引いていない"),
        (MEM_RS, BACKING_UNCHARGED, "実体を回収するときに、作ったプロセスの記録から引いていない"),
        (IPC_RS, "maker.charged.channel_bytes = maker.charged.channel_bytes.checked_sub(footprint)", "通信路を回収するときに、作ったプロセスの記録から引いていない"),
        ("crates/kome/src/audit.rs", CHARGED_AUDITED, "監査が、プロセスが作った資源の量の記録を、表から数え直した値と比べていない"),
        (TESTS_RS, "fn a_quota_bounds_the_timers_and_bytes_a_process_creates() {", "タイマ・実体の長さ・通信路の容量の割り当ての試験が無い"),
        ("crates/kome/src/audit.rs", "space.backed == space.count_mapped_bytes()", "監査が、空間の持つ実体つきのバイト数を、表から数え直した値と比べていない"),
    ];
    for (path, needed, message) in sites {
        if !repo.text(path).contains(needed) {
            report.add(path, 1, message);
        }
    }
}

fn executor_contract(repo: &Repo, report: &mut Report) {
    let sched = repo.text(SCHED_RS);
    // 返却は、受理の前に理由を確かめ、受理した後の行き先を終了要求つきで決める。どちらも Kani が示した関数を通る。
    // 止まる理由の変種は、どれも文書の表に行がある。
    let architecture = repo.text(ARCHITECTURE_MD);
    let variants = sched.split("pub enum Stop {").nth(1).and_then(|rest| rest.split("\n}").next()).unwrap_or("");
    let mut count = 0usize;
    for line in variants.lines().map(str::trim).filter(|line| !line.starts_with("//") && !line.is_empty()) {
        let name: String = line.chars().take_while(|c| c.is_alphanumeric()).collect();
        count = count.saturating_add(1);
        if architecture.matches(&format!("| `Stop::{name}` |")).count() != 1 {
            report.add_at(repo, SCHED_RS, &format!("    {name}"), format!("止まる理由 {name} の行が、{ARCHITECTURE_MD} の表にちょうど一つ無い"));
        }
    }
    if count == 0 {
        report.add_at(repo, SCHED_RS, "pub enum Stop", "止まる理由の列挙を読めない");
    }
    // 貸す相手を選ぶ入口は二つで、どちらも同じ貸し出しを通る。
    if !sched.contains("        self.lend(worker, at).map(Some)") || sched.matches("self.lend(worker, at)").count() != 2 {
        report.add_at(repo, SCHED_RS, "pub fn grant(", "grant と grant_thread が、同じ貸し出し (lend) を通っていない");
    }
    // 取り出した文脈は複製できず、捨てると警告が出る。失敗しても実行権は返す。
    let exec = repo.text("crates/kome/src/exec.rs");
    if !exec.contains("#[must_use = \"取り出した文脈は Contexts::save で戻さなければならない\"]\n#[derive(Debug)]\npub struct Loaded<C> {") {
        report.add_at(repo, "crates/kome/src/exec.rs", "pub struct Loaded", "取り出した文脈 (Loaded) が複製できる、または捨てても警告が出ない");
    }
    if exec.matches("(hand_back(kernel, contexts, permit, ").count() != 3 {
        report.add_at(repo, EXEC_RS, "pub fn run_permit", "run_permit が、失敗を返す前に実行権を返していない経路がある");
    }
    // 実行を始める前と終える前に、実行権がこの Kernel の貸しているものかを確かめる。拒否した実行権と
    // 取り出していた文脈は、失わずに呼び出した側へ返す。
    let whole = [
        ("    if let Err(error) = kernel.lent(&permit) {\n        return Err(NotStarted::Rejected { permit, error });\n    }\n    if contexts.instance != permit.instance() {\n        return Err(NotStarted::Rejected { permit, error: Error::Foreign });\n    }\n    load_lent(kernel, permit, contexts).map_err(NotStarted::Failed)\n}", "start_run が、文脈を取り出す前に実行権の所属と置き場の実行インスタンスを確かめていない (レビュー e7323e7 §2.2)"),
        ("    if let Err(error) = kernel.lent(&run.permit) {\n        return Err(NotFinished::Rejected { run, error });\n    }\n    if contexts.instance != run.permit.instance() {\n        return Err(NotFinished::Rejected { run, error: Error::Foreign });\n    }\n    save_lent(kernel, run, stopped, contexts).map_err(NotFinished::Failed)\n}", "finish_run が、文脈を戻す前に実行権の所属と置き場の実行インスタンスを確かめていない、または拒否した実行を組のまま返していない (レビュー e7323e7 §2.2)"),
    ];
    for (needed, what) in whole {
        if !exec.contains(needed) {
            report.add_at(repo, EXEC_RS, "pub fn start_run", what);
        }
    }
    // 終える前の拒否から実行権だけを取り出す口を作らない (文脈を失う。レビュー K3)。
    let finished = exec.split("impl<C> NotFinished<C> {").nth(1).and_then(|rest| rest.split("\n}\n").next()).unwrap_or("");
    if finished.is_empty() || finished.contains("-> Option<RunPermit>") || finished.contains("-> RunPermit") {
        report.add_at(repo, EXEC_RS, "pub enum NotFinished", "NotFinished から実行権だけを取り出す口がある (文脈を失う)。into_run で組のまま返す");
    }
}

/// 一覧そのものの検査。測った結果との照合は `kome-lint cover` が CI で行う。
fn lines_covered(repo: &Repo, report: &mut Report) {
    if !repo.has(cover::UNCOVERED) {
        report.add(cover::UNCOVERED, 1, "通らなくてよい行の一覧が無い");
        return;
    }
    let list = match cover::excused(repo.text(cover::UNCOVERED)) {
        Ok(list) => list,
        Err((line, why)) => {
            report.add(cover::UNCOVERED, line, format!("一覧の行が決まりに合わない: {why}"));
            return;
        }
    };
    for entry in &list {
        if !repo.text(&entry.path).lines().any(|line| line.trim() == entry.code) {
            report.add(cover::UNCOVERED, entry.line, format!("{} に、この内容の行が無い (`{}`)", entry.path, entry.code));
        }
        if cover::replies_broken(&entry.code) {
            report.add(cover::UNCOVERED, entry.line, "不変条件が破れたときの返事 (Error::Broken) の行は、一覧に載せない");
        }
    }
}

fn dup_free(repo: &Repo, report: &mut Report) {
    let known = match dup::known(repo.text(dup::KNOWN)) {
        Ok(known) => known,
        Err((line, why)) => {
            report.add(dup::KNOWN, line, format!("写しの一覧の行が決まりに合わない: {why}"));
            return;
        }
    };
    let found = dup::find(repo.all());
    for group in &found {
        if known.iter().any(|entry| dup::listed(group, entry)) {
            continue;
        }
        let Some(first) = group.members.first() else { continue };
        let others: Vec<String> = group.members.iter().skip(1).map(|member| format!("{}:{} {}", member.file, member.first, member.name)).collect();
        report.add(
            &first.file,
            first.first,
            format!(
                "同じコードが {} か所にある ({}、大きさ {}): `{}` と {}。一か所にまとめる。意図して持つなら {} に `{}` と書く",
                group.members.len(),
                group.kind.id(),
                group.size,
                first.name,
                others.join("、"),
                dup::KNOWN,
                dup::entry_line(group),
            ),
        );
    }
    for entry in &known {
        if !found.iter().any(|group| dup::listed(group, entry)) {
            report.add(dup::KNOWN, entry.line, "一覧にあるが、もう写しではない。行を消す");
        }
    }
}

/// 外から数を変えられる資源 (`driven: false`) の作り方を一か所に閉じる (レビュー 38ccff8 §E1)。
fn driven_exits(repo: &Repo, report: &mut Report) {
    use syn::visit::Visit;
    /// 関数ごとに、`Object::guest` の呼び出しと、`driven` に `false` を書く `Object { .. }` の行を集める。
    struct Finder {
        within: Vec<String>,
        guest_calls: Vec<(String, usize)>,
        quiet_literals: Vec<(String, usize)>,
    }
    impl Finder {
        fn here(&self) -> String {
            self.within.last().cloned().unwrap_or_default()
        }
    }
    impl<'ast> Visit<'ast> for Finder {
        fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
            self.within.push(item.sig.ident.to_string());
            syn::visit::visit_item_fn(self, item);
            self.within.pop();
        }
        fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
            self.within.push(item.sig.ident.to_string());
            syn::visit::visit_impl_item_fn(self, item);
            self.within.pop();
        }
        fn visit_expr_path(&mut self, expr: &'ast syn::ExprPath) {
            let names: Vec<String> = expr.path.segments.iter().map(|segment| segment.ident.to_string()).collect();
            if names.ends_with(&["Object".to_owned(), "guest".to_owned()]) {
                let line = expr.path.segments.first().map_or(1, |segment| segment.ident.span().start().line);
                self.guest_calls.push((self.here(), line));
            }
            syn::visit::visit_expr_path(self, expr);
        }
        fn visit_expr_struct(&mut self, expr: &'ast syn::ExprStruct) {
            if expr.path.is_ident("Object") {
                for field in &expr.fields {
                    let named = matches!(&field.member, syn::Member::Named(name) if name == "driven");
                    let quiet = matches!(&field.expr, syn::Expr::Lit(lit) if matches!(&lit.lit, syn::Lit::Bool(value) if !value.value));
                    // `driven` を値で決める書き方 (`driven: on`) も、`false` と同じく外から変えられる資源を作りうる。
                    // 写しが元の値を写す (`driven: *driven`) のは入口を増やさない。
                    let copied = matches!(&field.expr, syn::Expr::Unary(unary) if matches!(unary.op, syn::UnOp::Deref(_)) && matches!(&*unary.expr, syn::Expr::Path(path) if path.path.is_ident("driven")));
                    let unknown = !matches!(&field.expr, syn::Expr::Lit(_)) && !copied;
                    if named && (quiet || unknown) {
                        self.quiet_literals.push((self.here(), expr.path.segments.first().map_or(1, |segment| segment.ident.span().start().line)));
                    }
                }
            }
            syn::visit::visit_expr_struct(self, expr);
        }
    }
    for (path, text) in kernel_files(repo) {
        let Ok(file) = syn::parse_file(text) else {
            report.add(path, 1, "構文を読めない");
            continue;
        };
        let mut finder = Finder { within: Vec::new(), guest_calls: Vec::new(), quiet_literals: Vec::new() };
        finder.visit_file(&file);
        for (function, line) in finder.guest_calls {
            if !(path == OBJECT_RS && function == "create_object") {
                report.add(path, line, "外から数を変えられる資源 (Object::guest) を create_object の外で作っている。kome が数を決める資源 (終了の通知など) は Object::driven で作る");
            }
        }
        for (function, line) in finder.quiet_literals {
            if !(path == OBJECT_RS && function == "guest") {
                report.add(path, line, "driven: false の Object を Object::guest の外で組み立てている (外から数を変えられる資源の入口を増やさない)");
            }
        }
    }
}

fn channel_model(repo: &Repo, report: &mut Report) {
    // モデルは kome の名前を一つも使わない。端を持つ者と運ぶ資源は、型引数で受け取る。
    if let Some(found) = scanned(report, PIPES_RS, repo.text(PIPES_RS), true) {
        for (name, line) in &found.idents {
            if name == "kome" {
                report.add(PIPES_RS, *line, "通信路のモデルが kome を使っている。モデルは標準の入れ物と自分の判定だけで書く");
            }
        }
    }
    // 通知の資源の数は中身から決まる。外からの signal、タイマ、I/O の通知では変えられない。
    let refusals = repo.text(OBJECT_RS).matches("return Err(Error::Refused(Refusal::DrivenObject));").count();
    if refusals < 2 {
        report.add_at(repo, OBJECT_RS, "pub fn signal(", "通信路の通知の資源を、signal か通知先の指定で変えられる (DrivenObject で拒否する)");
    }
    // `driven` を決めるのは Object を作る所だけ。後から書き換えない。
    for (path, text) in kernel_files(repo) {
        for (at, line) in text.lines().enumerate() {
            if line.contains(".driven = ") && !path.ends_with("/tests.rs") {
                report.add(path, at.saturating_add(1), "通知の資源かどうか (driven) を後から書き換えている");
            }
        }
    }
}

const QUIET_OPS: [&str; 28] = [
    "grant",
    "code_pages",
    "set_quota",
    "grant_thread",
    "preempt_thread",
    "set_priority",
    "relinquish",
    "abandon_run",
    "continue_thread",
    "suspend_thread",
    "unsuspend_thread",
    "signal",
    "interrupt_wait",
    "advance",
    "issue_io",
    "cancel_io",
    "complete",
    "publish_io",
    "release_object",
    "release_backing",
    "release_io",
    "release_channel",
    "send",
    "disarm_timer",
    "drop_timer",
    "terminate_thread",
    "exit_process",
    "poll_effect",
];

/// `text` の中の、バッククォートで囲んだ語と、その直前の文字列。
fn quoted(text: &str) -> Vec<(&str, &str)> {
    let mut found = Vec::new();
    let mut parts = text.split('`');
    let mut before = parts.next().unwrap_or("");
    while let Some(word) = parts.next() {
        found.push((before, word));
        before = parts.next().unwrap_or("");
    }
    found
}

fn docs_current(repo: &Repo, report: &mut Report) {
    let ledger = table(report, repo, LEDGER);
    let entries = ledger.get("invariant").and_then(toml::Value::as_array).map_or(&[][..], Vec::as_slice);
    let ids: BTreeSet<&str> = entries.iter().filter_map(|entry| entry.get("id")?.as_str()).collect();
    let architecture = repo.text(ARCHITECTURE_MD);
    for id in &ids {
        if !architecture.contains(id) {
            report.add(ARCHITECTURE_MD, 1, format!("台帳の {id} が責務の表に無い"));
        }
    }
    for path in [ARCHITECTURE_MD, MEMORY_MD, "README.md"] {
        if !repo.has(path) {
            report.add(path, 1, "文書が無い");
        }
        for (at, line) in repo.text(path).lines().enumerate() {
            let number = at.saturating_add(1);
            let lists_rules = line.contains("lint `");
            for (_, word) in quoted(line) {
                // 規則の名前の形 (小文字とハイフン)。クレートの名前 (kome-...) は規則ではない。
                let rule_like = word.contains('-')
                    && word.chars().all(|c| c.is_ascii_lowercase() || c == '-')
                    && !word.starts_with("kome-");
                if lists_rules && rule_like && !RULES.iter().any(|rule| rule.id == word) {
                    report.add(path, number, format!("規則 {word} は無い"));
                }
                let is_source = word.ends_with(".rs") && !word.contains('/');
                if is_source && !repo.has(&format!("{KOME_SRC}{word}")) {
                    report.add(path, number, format!("{KOME_SRC}{word} が無い"));
                }
            }
            // 「英大文字-数字」の形は台帳の識別子として読む。
            for token in line.split(|c: char| !c.is_ascii_alphanumeric() && c != '-') {
                let looks_like_id = token.split_once('-').is_some_and(|(head, tail)| {
                    !head.is_empty()
                        && head.chars().all(|c| c.is_ascii_uppercase())
                        && !tail.is_empty()
                        && tail.chars().all(|c| c.is_ascii_digit())
                });
                if looks_like_id && !ids.contains(token) {
                    report.add(path, number, format!("{token} は台帳に無い"));
                }
            }
        }
    }
}

/// FRAMES のほかに、確保の失敗を起こして確かめる操作。
const SWEPT_TOO: [&str; 5] = ["map", "unmap", "protect", "snapshot", "restore"];

fn alloc_failure_sweep(repo: &Repo, report: &mut Report) {
    let sweep = repo.text(FAILING_RS);
    let frames = repo.text(FRAME_RS);
    let ops = frames.split("Frame { op: \"").skip(1).filter_map(|rest| rest.split('"').next());
    for op in ops.chain(SWEPT_TOO) {
        let listed = [format!("    (\"{op}\", Alloc::"), format!("    (\"{op} (")].iter().any(|start| sweep.contains(start.as_str()));
        if !listed {
            report.add(FAILING_RS, 1, format!("操作 {op} の確保の失敗を試していない (OPS に並べる)"));
        }
    }
}

fn quiet_operations(repo: &Repo, report: &mut Report) {
    let sim = repo.text(SIM_RS);
    let doc = repo.text(MEMORY_MD);
    let Some((may_allocate, never_allocate)) = doc.split_once("次の操作は確保しない。") else {
        report.add(MEMORY_MD, 1, "「次の操作は確保しない。」の表が無い");
        return;
    };
    let mut operations = BTreeSet::new();
    for (path, text) in kernel_files(repo) {
        let Some(found) = scanned(report, path, text, true) else { continue };
        operations.extend(found.kernel_ops.into_iter().map(|(name, _)| name));
    }
    for name in QUIET_OPS {
        if !operations.contains(name) {
            report.add(MEMORY_MD, 1, format!("確保しない操作の一覧にある {name} が Kernel に無い"));
        }
    }
    for name in &operations {
        // `apply` は他の操作への入口で、確保するかどうかは呼び出す操作で決まる。
        if name == "apply" {
            continue;
        }
        let quoted = format!("`{name}`");
        let quiet = QUIET_OPS.contains(&name.as_str());
        let (home, other, kind) =
            if quiet { (never_allocate, may_allocate, "確保しない") } else { (may_allocate, never_allocate, "確保しうる") };
        if !home.contains(&quoted) || other.contains(&quoted) {
            report.add(MEMORY_MD, 1, format!("操作 {name} は「{kind}操作」の表にだけ載せる"));
        }
        let marked = sim.contains(&format!("self.quiet(\"{name}\", |k| k.{name}(")) || sim.contains(&format!("self.quiet(\"{name}\", |k| keeper.{name}(k, "));
        let bare = sim.contains(&format!("self.k.{name}("));
        if quiet && (!marked || bare) {
            report.add(SIM_RS, 1, format!("確保しない操作 {name} は self.quiet で挟んで呼ぶ (確保を数える印が付く)"));
        }
        if !quiet && marked {
            report.add(SIM_RS, 1, format!("確保しうる操作 {name} を self.quiet で挟まない"));
        }
    }
    let check = repo.text("checks/noalloc/tests/noalloc.rs");
    let counted = check.matches("assert_eq!(count(), before, ").count();
    if counted < 2 || !check.contains("static ALLOCATOR: Counting = Counting;") {
        report.add("checks/noalloc/tests/noalloc.rs", 1, "確保を数える検査が、印の間の確保が 0 であることを確かめていない");
    }
    if repo.text(NOALLOC_LIB).matches(COUNTED_ALLOC).count() != 2 {
        report.add(NOALLOC_LIB, 1, "確保と再確保の両方を数え、失敗させるときは両方を失敗させる");
    }
}

/// CI が必ず実行するコマンドと、それを置くジョブ。ステップの `run` は、この文字列ちょうどである。
const CI_RUNS: [(&str, &str); 23] = [
    ("cover", "scripts/ci/cover.sh"),
    ("lint", "cargo run -q --locked -p kome-lint"),
    ("lint", "cargo clippy --workspace --all-targets --locked -- -D warnings"),
    ("test", "scripts/ci/test.sh"),
    ("test", "git diff --exit-code -- tla"),
    ("test", "cargo test --locked --manifest-path checks/noalloc/Cargo.toml"),
    ("test", "cargo bench -p kome-bench --bench kernel --locked -- --smoke"),
    ("test", "scripts/ci/bench-gate.sh"),
    ("test", "scripts/ci/valgrind-install.sh"),
    ("test", "cargo bench -p kome-bench --bench kernel --locked -- --counts docs/bench-counts.tsv"),
    ("no-std", "cargo build -p kome --locked --target wasm32v1-none"),
    ("no-std", "cargo build -p kome --locked --target thumbv7em-none-eabi"),
    ("miri", "cargo miri test -p kome --locked --lib"),
    ("kani", "scripts/ci/kani.sh"),
    ("tla", "scripts/ci/tla.sh"),
    ("flux", "scripts/ci/flux-install.sh"),
    ("flux", "scripts/ci/flux.sh"),
    ("loom", "scripts/ci/loom.sh"),
    ("shuttle", "scripts/ci/shuttle.sh"),
    ("lean", "scripts/ci/lean-install.sh"),
    ("lean", "scripts/ci/lean.sh"),
    ("verus", "scripts/ci/verus-install.sh"),
    ("verus", "scripts/ci/verus.sh"),
];
/// ワークフロー、ジョブ、ステップに書いてよいキー。実行の条件や殻を変えるキー (`if`、
/// `continue-on-error`、`shell`、`defaults`、`working-directory`、ステップの `env`) は無い。
const CI_TOP_KEYS: [&str; 6] = ["name", "on", "permissions", "concurrency", "env", "jobs"];
const CI_JOB_KEYS: [&str; 5] = ["name", "runs-on", "timeout-minutes", "env", "steps"];
const CI_STEP_KEYS: [&str; 4] = ["name", "run", "uses", "with"];
/// ワークフローとジョブの `env` に置いてよい変数 (コマンドの意味を変えないもの)。
const CI_ENV: [&str; 4] = ["CARGO_TERM_COLOR", "CARGO_INCREMENTAL", "RUSTUP_TOOLCHAIN", "MIRIFLAGS"];
/// 試験のスクリプトが必ず行うこと: 全クレートの試験と、走った試験の照合。
const TEST_SH: &str = "scripts/ci/test.sh";
const TEST_STEPS: [&str; 2] = ["cargo test --workspace --locked 2>&1 | tee \"$log\"", "cargo run -q --locked -p kome-lint -- ran \"$log\""];
const CI_BANNED: [(&str, &str); 7] = [
    ("| grep -q", "grep -q は一致したところで読むのをやめ、書く側が SIGPIPE で失敗する (pipefail のもとで、出力が長いときだけ落ちる)。`grep -q … <<<\"$out\"` と書く"),
    ("continue-on-error", "失敗を見逃す設定を置かない"),
    ("|| true", "失敗を握りつぶさない"),
    ("cancel-in-progress: true", "main への push が続くと実行が終わらなくなる。取り消さない"),
    ("npm ", "npm は使わない"),
    ("npx ", "npm は使わない"),
    ("cargo fmt", "cargo fmt は使わない"),
];

fn yaml_keys(node: &yaml_rust2::Yaml) -> Vec<&str> {
    node.as_hash().map(|hash| hash.keys().filter_map(yaml_rust2::Yaml::as_str).collect()).unwrap_or_default()
}

/// CI の構造: 必須のコマンドが、決まったジョブの、条件の付かないステップの `run` そのものであること。
fn ci_structure(repo: &Repo, report: &mut Report) {
    let docs = match yaml_rust2::YamlLoader::load_from_str(repo.text(CI)) {
        Ok(docs) => docs,
        Err(error) => {
            report.add(CI, 1, format!("YAML として読めない: {error}"));
            return;
        }
    };
    let Some(doc) = docs.first() else {
        report.add(CI, 1, "CI の定義が無い");
        return;
    };
    for key in yaml_keys(doc) {
        if !CI_TOP_KEYS.contains(&key) {
            report.add_at(repo, CI, key, format!("ワークフローに `{key}` を置かない (実行のしかたを変えるキー)"));
        }
    }
    let on_main = doc["on"]["push"]["branches"].as_vec().is_some_and(|branches| branches.iter().any(|b| b.as_str() == Some("main")));
    if !on_main || !yaml_keys(&doc["on"]).contains(&"pull_request") {
        report.add_at(repo, CI, "on:", "CI は main への push と pull request で動く");
    }
    if doc["concurrency"]["cancel-in-progress"].as_bool() != Some(false) {
        report.add_at(repo, CI, "concurrency:", "`cancel-in-progress: false` にする (main への push が続くと実行が終わらなくなる)");
    }
    let env_ok = |node: &yaml_rust2::Yaml| yaml_keys(node).into_iter().all(|key| CI_ENV.contains(&key));
    if !env_ok(&doc["env"]) {
        report.add_at(repo, CI, "env:", "ワークフローの env に、決めた変数以外を置かない");
    }
    let jobs = &doc["jobs"];
    for (id, job) in jobs.as_hash().into_iter().flatten() {
        let id = id.as_str().unwrap_or("");
        let at = format!("  {id}:");
        for key in yaml_keys(job) {
            if !CI_JOB_KEYS.contains(&key) {
                report.add_at(repo, CI, &at, format!("ジョブ {id} に `{key}` を置かない (実行の条件や失敗の扱いを変えるキー)"));
            }
        }
        if job["runs-on"].as_str() != Some("ubuntu-latest") || job["timeout-minutes"].as_i64().is_none() {
            report.add_at(repo, CI, &at, format!("ジョブ {id} は GitHub の ubuntu-latest で動かし、制限時間を持つ"));
        }
        if !env_ok(&job["env"]) {
            report.add_at(repo, CI, &at, format!("ジョブ {id} の env に、決めた変数以外を置かない"));
        }
        for step in job["steps"].as_vec().into_iter().flatten() {
            for key in yaml_keys(step) {
                if !CI_STEP_KEYS.contains(&key) {
                    report.add_at(repo, CI, &at, format!("ジョブ {id} のステップに `{key}` を置かない (実行の条件や殻を変えるキー)"));
                }
            }
        }
    }
    for (id, command) in CI_RUNS {
        let steps = jobs[id]["steps"].as_vec().map_or(&[][..], Vec::as_slice);
        if !steps.iter().any(|step| step["run"].as_str().map(str::trim) == Some(command)) {
            report.add(CI, 1, format!("CI のジョブ {id} に、`run` がちょうど `{command}` のステップが無い"));
        }
    }
}

fn ci_required(repo: &Repo, report: &mut Report) {
    ci_structure(repo, report);
    for step in TEST_STEPS {
        if !repo.text(TEST_SH).lines().any(|line| line.trim() == step) {
            report.add(TEST_SH, 1, format!("試験のスクリプトが `{step}` を実行していない"));
        }
    }
    if !repo.text(TEST_SH).lines().any(|line| line.trim() == "set -euo pipefail") {
        report.add(TEST_SH, 1, "`set -euo pipefail` が無いと、試験の失敗が照合の前で消える");
    }
    let scripts = repo.under(".github/", "").chain(repo.under("scripts/", ""));
    for (path, text) in scripts {
        for (at, line) in text.lines().enumerate() {
            let number = at.saturating_add(1);
            let code = line.trim();
            if code.starts_with('#') {
                continue;
            }
            // scripts/ci の検査は、期待どおりの失敗 (反例) を自分で判定するために出力を取る。
            let captures = path.starts_with("scripts/") && code.contains("=\"$(") && code.ends_with("|| true)\"");
            for (banned, why) in CI_BANNED {
                if code.contains(banned) && !(banned == "|| true" && captures) {
                    report.add(path, number, format!("`{banned}`: {why}"));
                }
            }
            if let Some((_, action)) = code.split_once("uses: ") {
                let pinned = action.split_once('@').is_some_and(|(_, rest)| {
                    let revision = rest.split_whitespace().next().unwrap_or("");
                    revision.len() == 40 && revision.chars().all(|c| c.is_ascii_hexdigit())
                });
                // リポジトリの中の Action (`./…`) は、同じコミットの一部である。
                if !pinned && !action.starts_with("./") {
                    report.add(path, number, "Action はコミットのハッシュで固定する");
                }
            }
        }
    }
}

/// 規則 kani-set の自己試験: 中断の要求を外す関数の契約から、Kani の証明を外す。
fn unkani_cancel(repo: &mut Repo) {
    repo.edit(EFFECT_RS, |text| text.replace(" @kani(cancelling_an_interrupt_drops_only_that_request) @kani(a_queue_removes_only_the_first_match)", ""));
}

/// 規則 kani-set の自己試験: キューの数を返す関数の契約に、Kani の証明を足す。
fn kani_queued(repo: &mut Repo) {
    repo.edit(EFFECT_RS, |text| text.replacen("    /// - 後: キューの中の数\n", "    /// - 後: キューの中の数 @kani(polling_an_interrupt_keeps_its_seat)\n", 1));
}

/// Kani の集合: 契約のどれかの条項に `@kani(..)` を持つ関数 (表示名から、挙げる証明の名前の並び)。
fn kani_set(repo: &Repo, report: &mut Report) {
    if !repo.has(KANI_SET) {
        report.add(KANI_SET, 1, "Kani が確かめる関数の一覧が無い");
    }
    let files = contract_files(repo);
    let funcs = contract::Funcs::read(files.iter().copied(), report);
    let mut in_code: std::collections::BTreeMap<String, (String, usize, BTreeSet<String>)> = std::collections::BTreeMap::new();
    for func in &funcs.funcs {
        let proofs: BTreeSet<String> = func
            .contract
            .iter()
            .flat_map(|contract| contract.clauses.iter())
            .flat_map(contract::Clause::evidence)
            .filter(|(kind, _)| kind == "kani")
            .map(|(_, name)| name)
            .collect();
        let owner = match &func.owner {
            contract::Owner::Inherent(name) | contract::Owner::TraitImpl(_, name) | contract::Owner::TraitDecl(name) => Some(name.as_str()),
            contract::Owner::Free => None,
        };
        let shown = owner.map_or_else(|| func.name.clone(), |owner| format!("{owner}::{}", func.name));
        let scoped = owner.is_some_and(|owner| KANI_OWNERS.contains(&owner)) && func.receiver == contract::Receiver::Unique;
        if scoped && proofs.is_empty() {
            report.add(&func.path, func.line, format!("{shown} は席の勘定か Effect のキューを書き換えるのに、契約が Kani の証明 (@kani) を挙げていない"));
        }
        if !proofs.is_empty() {
            in_code.insert(shown, (func.path.clone(), func.line, proofs));
        }
    }
    let listed: Vec<(&str, &str, BTreeSet<String>)> = repo
        .text(KANI_SET)
        .lines()
        .filter(|line| !line.starts_with('#') && !line.is_empty())
        .filter_map(|line| {
            let mut cells = line.split('\t');
            let (name, path, proofs) = (cells.next()?, cells.next()?, cells.next()?);
            Some((name, path, proofs.split(',').map(str::trim).filter(|proof| !proof.is_empty()).map(str::to_owned).collect()))
        })
        .collect();
    let harnesses: Vec<(String, Vec<String>)> = std::iter::once(PROOFS_RS)
        .chain(OTHER_PROOFS.map(|(path, _)| path))
        .flat_map(|path| scanned(report, path, repo.text(path), false).map(|found| found.fns).unwrap_or_default())
        .collect();
    let proven = |proof: &str| harnesses.iter().any(|(found, attrs)| found == proof && attrs.iter().any(|attr| attr == "kani::proof"));
    for (name, path, proofs) in &listed {
        match in_code.get(*name) {
            None => report.add_at(repo, KANI_SET, name, format!("{name} は一覧にあるのに、{path} の契約が Kani の証明を挙げていない。集合から外さない")),
            Some((found, _, _)) if found != path => report.add_at(repo, KANI_SET, name, format!("{name} は {found} にある (一覧では {path})")),
            Some((_, _, cited)) if cited != proofs => {
                report.add_at(repo, KANI_SET, name, format!("{name} の契約が挙げる証明 {cited:?} が一覧 {proofs:?} と違う"));
            }
            Some(_) => {}
        }
        for proof in proofs {
            if !proven(proof) {
                report.add_at(repo, KANI_SET, name, format!("{name} が挙げる証明 {proof} が {PROOFS_RS} にも {OTHER_PROOFS:?} の証明のファイルにも無い"));
            }
        }
    }
    for (name, (path, line, _)) in &in_code {
        if !listed.iter().any(|(listed, _, _)| listed == name) {
            report.add(path, *line, format!("{name} の契約は Kani の証明を挙げるのに、{KANI_SET} に無い"));
        }
    }
    // 下限は集合の大きさと同じに保つ (増やしたら下限も上げる)。外すには下限を下げる変更が要り、黙って外せない。
    if listed.len() < KANI_SET_FLOOR {
        report.add(KANI_SET, 1, format!("Kani の集合が {} 個に減った (下限 {KANI_SET_FLOOR})。集合から関数を外さない", listed.len()));
    } else if listed.len() > KANI_SET_FLOOR {
        report.add(KANI_SET, 1, format!("Kani の集合が {} 個に増えた。kome-lint の KANI_SET_FLOOR を同じ数に上げる", listed.len()));
    }
}
