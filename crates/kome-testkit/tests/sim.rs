//! 決定的シミュレーションの property test。
//!
//! 失敗したバイト列は proptest が縮めて `tests/sim.proptest-regressions` に残す。
//! それを消さずにコミットすると、以後は毎回最初に再生される。
#![cfg(test)]

use std::collections::BTreeSet;

use kome::Effect;
use kome_testkit::{drive, noise};
use proptest::prelude::*;

fn name(effect: &Effect) -> &'static str {
    match effect {
        Effect::Interrupt { .. } => "Interrupt",
        Effect::WaitDone { .. } => "WaitDone",
        Effect::ThreadExited { .. } => "ThreadExited",
        Effect::ProcessExited { .. } => "ProcessExited",
        Effect::ProcessReclaimed { .. } => "ProcessReclaimed",
        Effect::ObjectReclaimed { .. } => "ObjectReclaimed",
        Effect::BackingReclaimed { .. } => "BackingReclaimed",
        Effect::IoSubmit { .. } => "IoSubmit",
        Effect::IoCancel { .. } => "IoCancel",
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 3000, ..ProptestConfig::default() })]

    #[test]
    fn every_property_holds_for_any_operation_sequence(bytes in proptest::collection::vec(any::<u8>(), 0..700)) {
        if let Err(failure) = drive(&bytes) {
            prop_assert!(false, "操作 {}: {}", failure.step, failure.message);
        }
    }

    #[test]
    fn the_same_inputs_give_the_same_state_and_effects(bytes in proptest::collection::vec(any::<u8>(), 0..400)) {
        let first = drive(&bytes);
        let second = drive(&bytes);
        prop_assert!(first.is_ok(), "{first:?}");
        prop_assert_eq!(first, second);
    }
}

#[test]
fn long_runs_hold_every_property() {
    for seed in 0..300 {
        if let Err(failure) = drive(&noise(seed, 6000)) {
            panic!("seed {seed} 操作 {}: {}", failure.step, failure.message);
        }
    }
}

/// 生成する操作列が空回りしていないこと: すべての種類の `Effect` が出て、操作の多くが受理される。
#[test]
fn the_generator_reaches_every_effect() {
    let mut seen = BTreeSet::new();
    let (mut accepted, mut refused, mut restores, mut after_restore) = (0usize, 0usize, 0u64, 0usize);
    for seed in 0..200 {
        let summary = drive(&noise(seed, 3000)).unwrap();
        seen.extend(summary.effects.iter().map(name));
        accepted += summary.accepted;
        refused += summary.refused;
        restores += summary.restores;
        if summary.restores > 0 {
            // 復元した状態が動き続けていること: 乗り換えた後の状態も資源を持っている。
            after_restore += usize::try_from(summary.kernel.census().threads()).unwrap();
            assert_eq!(summary.kernel.instance().get(), 99 + summary.restores);
        }
    }
    let all = [
        "Interrupt",
        "WaitDone",
        "ThreadExited",
        "ProcessExited",
        "ProcessReclaimed",
        "ObjectReclaimed",
        "BackingReclaimed",
        "IoSubmit",
        "IoCancel",
    ];
    assert_eq!(seen, BTreeSet::from(all));
    assert!(restores > 200 && after_restore > 0, "復元 {restores} 回: 写しからの復元にほとんど到達していない");
    assert!(accepted * 2 > refused, "受理 {accepted}、拒否 {refused}: 操作列が拒否ばかりになっている");
}

/// 通信路の操作が空回りしていないこと: 送信と受信のすべての種類の結果、資源の受け渡し、
/// 中身ごとの破棄、回収に到達する。
#[test]
fn the_generator_reaches_every_channel_outcome() {
    let mut reached = BTreeSet::new();
    for seed in 0..200 {
        reached.extend(drive(&noise(seed, 3000)).unwrap().reached.into_iter().filter(|tag| !tag.contains(':')));
    }
    let all = [
        "sent",
        "sent-part",
        "sent-object",
        "sent-backing",
        "full",
        "no-receiver",
        "too-long",
        "received",
        "received-object",
        "received-backing",
        "empty",
        "ended",
        "too-small",
        "dropped-parcel",
        "reclaimed",
        "notice-outlived",
    ];
    assert_eq!(reached, BTreeSet::from(all));
}

/// 実行権の貸し借りが空回りしていないこと: 止まる理由の全て、状況と合わない理由の拒否、
/// 優先度が待ち順を追い越す貸し出し、名指しの貸し出し、譲らせる要求、前の実行への中断の求めが
/// 置き場に残ったままの worker への次の貸し出し (同じスレッドの次の実行と、別のスレッド) に到達する。
#[test]
fn the_generator_reaches_every_scheduling_outcome() {
    let mut reached = BTreeSet::new();
    for seed in 0..200 {
        reached.extend(drive(&noise(seed, 3000)).unwrap().reached.into_iter().filter(|tag| tag.starts_with("run:")));
    }
    let all = [
        "run:trap",
        "run:yielded",
        "run:budget",
        "run:interrupted",
        "run:fault",
        "run:exited",
        "run:abandoned",
        "run:budget-remains",
        "run:not-interrupted",
        "run:outranked",
        "run:named",
        "run:preempted",
        "run:again-after-interrupt",
        "run:other-thread-after-interrupt",
    ];
    assert_eq!(reached, BTreeSet::from(all));
}

/// プロセスへの割り当てが空回りしていないこと: 割り当てのそれぞれで、超える操作の拒否に到達する。
/// 拒否と受理が割り当てどおりであることは、操作のたびに確かめている。
#[test]
fn the_generator_reaches_every_quota() {
    let mut reached = BTreeSet::new();
    for seed in 0..200 {
        reached.extend(drive(&noise(seed, 3000)).unwrap().reached.into_iter().filter(|tag| tag.starts_with("quota:")));
    }
    let all = [
        "quota:threads",
        "quota:ios",
        "quota:mapped",
        "quota:mappings",
        "quota:mappings-kept",
        "quota:whole-protect",
        "quota:timers",
        "quota:backing-bytes",
        "quota:channel-bytes",
        "quota:holdings",
        "quota:holdings-kept-send",
        "quota:holdings-kept-receive",
    ];
    assert_eq!(reached, BTreeSet::from(all));
}

/// 保持していない資源を名指す操作 (待機、数の変更、タイマと I/O の通知先、マッピング) が、
/// 実際に生成され、`NotHeld` で拒まれるところまで届いていること。
#[test]
fn the_generator_names_resources_the_process_does_not_hold() {
    let reached = (0..200).any(|seed| drive(&noise(seed, 3000)).unwrap().reached.contains("auth:not-held"));
    assert!(reached, "保持していない資源を名指す操作に届かない");
}

/// 読むだけの口を、保持しているプロセスと保持していないプロセス、送る端だけを持つプロセスの全てについて
/// 比べるところまで届いていること (自前レビュー e1d5472 §S2)。
#[test]
fn the_generator_reads_resources_with_and_without_a_hold() {
    let mut reached = BTreeSet::new();
    for seed in 0..60 {
        reached.extend(drive(&noise(seed, 3000)).unwrap().reached.into_iter().filter(|tag| tag.starts_with("read:")));
    }
    assert_eq!(reached, BTreeSet::from(["read:held", "read:not-held", "read:send-end-only"]));
}

/// ゲストのアドレスでの読み書きが空回りしていないこと: 書き込み、読み出し、ページの境界をまたぐ
/// 読み出し、先頭での失敗、範囲の途中での失敗、backend が途中のバイトで失敗する書き込みに到達する。
/// 権限の変更の後、範囲の外に分かれたまま続いている組が残る形 (範囲の外をまとめない確かめが効く形) にも届く。
#[test]
fn the_generator_reaches_every_guest_access() {
    let mut reached = BTreeSet::new();
    for seed in 0..200 {
        reached.extend(drive(&noise(seed, 3000)).unwrap().reached.into_iter().filter(|tag| tag.starts_with("mem:")));
    }
    assert_eq!(reached, BTreeSet::from(["mem:written", "mem:read", "mem:read-across", "mem:fault", "mem:fault-inside", "mem:privatized", "mem:write-broke", "mem:untouched-beyond"]));
}

/// 書き込みの監視が空回りしていないこと: コードを見せていない実体への書き込み、書き込み先そのものが
/// コード、別の範囲や別のプロセスが同じ実体をコードとして見せている (別名)、途中で失敗した
/// 書き込みの後にコードを捨てさせる、の全てに到達する。捨てさせた範囲がモデルと同じことは、操作のたびに確かめている。
#[test]
fn the_generator_reaches_every_watched_write() {
    let mut reached = BTreeSet::new();
    for seed in 0..200 {
        reached.extend(drive(&noise(seed, 3000)).unwrap().reached.into_iter().filter(|tag| tag.starts_with("code:")));
    }
    let all = ["code:kept", "code:dropped", "code:dropped-alias", "code:dropped-after-failure"];
    assert_eq!(reached, BTreeSet::from(all));
}

#[test]
fn a_failure_reports_the_step() {
    // 空の入力は何もしない。
    let summary = drive(&[]).unwrap();
    assert_eq!((summary.steps, summary.accepted, summary.refused), (0, 0, 0));
    // 何も無い状態での操作は選ぶ相手が無く、受理も拒否もされない。
    let summary = drive(&[3, 0]).unwrap();
    assert_eq!((summary.steps, summary.accepted), (1, 0));
}

/// 待機の結果の判定が空回りしていないこと: 通信路の通知を含む「すべて」の待機が成立する所へ到達する。
/// 通信路の二つの通知を別々に更新していたときは、ここで使う種 289 が、成立していない待機の確定を
/// 見つけた (`Sim::consumed`)。
#[test]
fn the_generator_reaches_a_wait_for_all_on_a_channel() {
    let reached = (0..300).any(|seed| drive(&noise(seed, 6000)).unwrap().reached.contains("wait:all-on-channel"));
    assert!(reached, "通信路の通知を含む「すべて」の待機が、一度も成立していない");
}

/// 保存してある入力 (fuzz や property test が見つけたもの、種) を毎回再生する。
#[test]
fn saved_inputs_still_pass() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/regressions");
    let mut replayed = 0;
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let bytes = std::fs::read(&path).unwrap();
        if let Err(failure) = drive(&bytes) {
            panic!("{}: 操作 {}: {}", path.display(), failure.step, failure.message);
        }
        replayed += 1;
    }
    assert!(replayed > 0, "{dir} に入力が無い");
}

/// 速い経路の確認が空回りしていないこと: 表に当たる読み出しと書き込み、基準の経路と同じ失敗、
/// 速い経路に載せない読み出しと書き込み (置けなかった実体)、変換したコードの頁への書き込み、実体を置けた場合と
/// 置けなかった場合、コードの変換とその失敗と破棄、書かれた頁の取り出し (ある、無い) の全てに到達する。
#[test]
fn the_generator_reaches_every_fast_path_outcome() {
    let mut reached = BTreeSet::new();
    // コードの変換は、実行できる頁への成功したアクセスに重ねた手入れだけが行うので、変換したコードを外す形に届く列は
    // 少ない (200 本では 1 本)。印 (見張り、書き込み時の複製) を足して列が変わっても届くよう、本数を倍にする。
    for seed in 0..400 {
        reached.extend(drive(&noise(seed, 3000)).unwrap().reached.into_iter().filter(|tag| tag.starts_with("fast:")));
    }
    let all = [
        "fast:read",
        "fast:written",
        "fast:fault",
        "fast:slow-read",
        "fast:slow-write",
        "fast:placed",
        "fast:not-placed",
        "fast:code-translated",
        "fast:code-untold",
        "fast:code-cleared",
        "fast:code-replaced",
        "fast:code-fault",
        "fast:code-writers-running",
        "fast:code-idle-while-running",
        "fast:code-run-of-another-process",
        "fast:code-translated-in-run",
        "fast:code-released",
        "fast:code-not-written",
        "fast:dirty-taken",
        "fast:dirty-none",
        "fast:wide-table",
    ];
    assert_eq!(reached, BTreeSet::from(all));
}

/// 変える範囲の照合が、契約に無い欄の変化と、拒否した操作の変化を見つける。
#[test]
fn the_frame_check_rejects_a_field_outside_the_contract() {
    use kome::{AddrWidth, Kernel, PageSize};
    use kome_testkit::frame::{FRAMES, check};

    let (mut k, _) = Kernel::new(kome::InstanceId::new(1), kome_testkit::sim::limits()).unwrap();
    let before = k.snapshot().unwrap();
    k.create_process(AddrWidth::Bits32, PageSize::new(0x1000).unwrap()).unwrap();
    assert_eq!(check("create_process", false, &before, &k), Ok(()));
    // set_quota の契約は processes だけを変える。objects と effects の変化は範囲の外。
    let narrow = check("set_quota", false, &before, &k).unwrap_err();
    assert!(narrow.contains("objects") && narrow.contains("effects"), "{narrow}");
    // 拒否した操作は何も変えてはならない。
    assert!(check("create_process", true, &before, &k).is_err());
    assert!(check("no_such_operation", false, &before, &k).is_err());
    assert!(FRAMES.windows(2).all(|pair| pair[0].op < pair[1].op), "FRAMES は名前の順");
}

/// 割り当てと上限の検査 (レビュー 538391c §T2) が空回りしていないこと: 保持の種類数が上限に届き、送った資源を
/// 運んでいる間に届き、状態全体の通信路の容量が上限に届く。超えないことは操作のたびに確かめている。
#[test]
fn the_generator_reaches_every_bound() {
    let mut reached = BTreeSet::new();
    for seed in 0..200 {
        reached.extend(drive(&noise(seed, 3000)).unwrap().reached.into_iter().filter(|tag| tag.starts_with("bound:")));
    }
    let all = ["bound:channel-bytes-full", "bound:holdings-carried", "bound:holdings-full"];
    assert_eq!(reached, BTreeSet::from(all));
}
