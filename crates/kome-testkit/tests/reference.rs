//! 製品の更新の手順を使わない参照モデルとの比較 (レビュー 3c0c986 §2)。
//!
//! 期待値は、ここに書いた別の表現 (頁ごとの札と境界の印、保持の数の表と荷物の列、期限を一つずつ選ぶ列) から
//! 計算する。kome の内部の型や判定 (マッピングの列・結合の手順、Ceiling、期限のヒープ、まとめ処理) は使わず、
//! kome には公開の操作と読み出しだけで触れる。製品の更新の手順と同じ誤りを検査の側が共有しないためである
//! (kome-lint `reference-independent` が、モデルの側の module が kome の名前を使わないことを確かめる)。
#![cfg(test)]

mod reference_models;

use kome::{
    AddrWidth, BackingId, BackingOffset, Budget, ChannelSpec, Deadline, Duration, Effect, End, Error, GuestAddr,
    GuestRange, InstanceId, Instant, Interruptible, Kernel, Limits, MapSource, ObjectId, PageSize, Parcel, Period,
    ProcessId, Prot, Quota, Received, Resource, Sent, SignalMode, SignalOp, SignalSpec, Start, Stop, ThreadFate,
    ThreadId, ThreadPhase, TimerId, WaitMode, WaitOutcome, WaitStart, WorkerId,
};
use reference_models::{Holdings, Label, Layout, Perm, ReceiveOutcome, SendOutcome, Timeline, Waiting, Wake};

const PAGE: u64 = 0x1000;

fn wide(count: usize) -> u64 {
    u64::try_from(count).unwrap()
}

fn narrow(count: u64) -> usize {
    usize::try_from(count).unwrap()
}

/// 決定的な擬似乱数 (xorshift)。
struct Rng(u64);

impl Rng {
    fn below(&mut self, bound: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % bound
    }
}

fn prot_of(perm: Perm) -> Prot {
    match perm {
        Perm::None => Prot::NONE,
        Perm::Read => Prot::READ,
        Perm::ReadWrite => Prot::READ_WRITE,
    }
}

fn perm_of(prot: Prot) -> Perm {
    [Perm::None, Perm::Read, Perm::ReadWrite].into_iter().find(|perm| prot_of(*perm) == prot).unwrap()
}

/// 四頁の空間を、`layout` のとおりにマッピングした kome。二つ目の値はプロセス、三つ目は二つの実体。
fn mapped(layout: &Layout, base: u64) -> (Kernel, ProcessId, [BackingId; 2]) {
    let limits = Limits::DEFAULT.with_processes(1).with_backings(2).with_mappings(8).with_workers(1);
    let (mut k, _) = Kernel::new(InstanceId::new(1), limits).unwrap();
    let (p, _) = k.create_process(AddrWidth::Bits64, PageSize::new(PAGE).unwrap()).unwrap();
    let backings = [k.create_backing(p, 16 * PAGE).unwrap(), k.create_backing(p, 16 * PAGE).unwrap()];
    for (first, pages) in layout.pieces() {
        let label = layout.pages[first];
        let range = GuestRange::new(GuestAddr::new(base + wide(first) * PAGE), wide(pages) * PAGE).unwrap();
        let source = MapSource::Backing { backing: backings[label.backing], offset: BackingOffset::new(label.page * PAGE) };
        k.map(p, range, source, prot_of(label.perm)).unwrap();
    }
    (k, p, backings)
}

/// kome のマッピングを、モデルと同じ表現 (頁ごとの札と境界の印) へ読み戻す。公開の読み出しだけを使う。
fn read_back(k: &Kernel, p: ProcessId, backings: &[BackingId; 2], base: u64) -> Layout {
    let info = |page: u64| k.mapping_at(p, GuestAddr::new(base + page * PAGE)).unwrap().unwrap();
    let label = |page: u64| {
        let found = info(page);
        let MapSource::Backing { backing, offset } = found.source() else { panic!("予約だけの頁 {page}") };
        let into = (base + page * PAGE - found.range().start().get()) / PAGE;
        Label { backing: backings.iter().position(|b| *b == backing).unwrap(), page: offset.get() / PAGE + into, perm: perm_of(found.prot()) }
    };
    let starts = |page: u64| info(page).range().start();
    Layout {
        pages: [label(0), label(1), label(2), label(3)],
        cuts: [starts(0) != starts(1), starts(1) != starts(2), starts(2) != starts(3)],
    }
}

/// 権限の変更の後の境界・頁の札・マッピングの数・世代・割り当ての判定を、四頁の札と三つの境界の印だけで
/// 作ったモデルと比べる。全ての分け方 (境界の印 8 通り)、区切りごとの札 (実体・位置・権限の 4 通り)、変える
/// 範囲 (10 通り)、権限 (3 通り)、アドレス (0 の付近と u64 の上端)、割り当て (無し・後の数の一つ下・前と後の
/// 小さい方の一つ下) を組み合わせる。毎回、初めから作り直す。
#[test]
fn protect_matches_a_model_of_page_labels_and_boundaries() {
    let bases = [0, u64::MAX - 4 * PAGE + 1];
    let (mut compared, mut refused, mut unchanged, mut kept_above) = (0usize, 0usize, 0usize, 0usize);
    let layouts = Layout::every();
    for layout in &layouts {
        for base in bases {
            for (from, to) in (0..4).flat_map(|from| (from + 1..=4).map(move |to| (from, to))) {
                for perm in [Perm::None, Perm::Read, Perm::ReadWrite] {
                    let after = layout.protect(from, to, perm);
                    let before_count = layout.count();
                    let after_count = after.map_or(before_count, |after| after.count());
                    let quotas = [None, after_count.checked_sub(1), before_count.min(after_count).checked_sub(1)];
                    for quota in quotas.into_iter().enumerate().filter_map(|(at, quota)| (at == 0 || quota.is_some()).then_some(quota)) {
                        let (mut k, p, backings) = mapped(layout, base);
                        assert_eq!(read_back(&k, p, &backings, base), *layout, "作った配置がモデルと違う");
                        if let Some(quota) = quota {
                            k.set_quota(p, Quota::UNLIMITED.with_mappings(u32::try_from(quota).unwrap())).unwrap();
                        }
                        let generation = k.map_generation(p).unwrap();
                        let range = GuestRange::new(GuestAddr::new(base + wide(from) * PAGE), wide(to - from) * PAGE).unwrap();
                        let result = k.protect(p, range, prot_of(perm));
                        let shown = format!("{layout:?} 0x{base:x} {from}..{to} {perm:?} 割り当て {quota:?}");
                        // 割り当ては、数が増えて上限を超えるときだけ拒む (前と後で比べる)。
                        let admitted = quota.is_none_or(|quota| after_count <= before_count || after_count <= quota);
                        // 受理した変更ならモデルの後の配置、そうでなければ前の配置が残る。
                        let left = after.filter(|_| admitted).unwrap_or(*layout);
                        match (after, admitted) {
                            (None, _) => {
                                assert_eq!(result, Ok(generation), "{shown}");
                                assert_eq!(read_back(&k, p, &backings, base), *layout, "{shown}");
                                unchanged += 1;
                            }
                            (Some(expected), true) => {
                                assert_eq!(result.map(|g| g.get()), Ok(generation.get() + 1), "{shown}");
                                assert_eq!(read_back(&k, p, &backings, base), expected, "{shown}");
                                kept_above += usize::from(quota.is_some_and(|quota| after_count > quota));
                            }
                            (Some(_), false) => {
                                assert_eq!(result, Err(Error::Exhausted(Resource::Mappings)), "{shown}");
                                assert_eq!(read_back(&k, p, &backings, base), *layout, "{shown}");
                                assert_eq!(k.map_generation(p), Ok(generation), "{shown}");
                                refused += 1;
                            }
                        }
                        assert_eq!(wide(k.mapping_count(p).unwrap()), left.count(), "{shown}: マッピングの数");
                        k.audit().unwrap();
                        compared += 1;
                    }
                }
            }
        }
    }
    // 割り当てで拒む、何も変えない、上限より多いまま減らす (または増やさない) 変更を、どれも通った。
    assert!(refused > 0 && unchanged > 0 && kept_above > 0, "{compared} {refused} {unchanged} {kept_above}");
}

/// 保持の数と荷物を別に追跡するモデルと、資源を運ぶ送受信を比べる (レビュー 3c0c986 §2)。二つのプロセス
/// (0 が通信路を作り、1 は受ける端と送る端を足す) と、0 が作った待機可能な資源三つを使う。受理・拒否、各プロセスの
/// 資源ごとの保持の数、受け取った内容と荷物、拒んだときの出力のバイト列を、操作のたびに比べる。
#[test]
fn carried_holds_match_a_model_that_tracks_them_apart() {
    const RESOURCES: usize = 3;
    // 割り当てで拒んだ送信と受信、割り当てを使用量以下へ下げた後に受理した資源つきの送受信、自分が送った資源の受信。
    let (mut send_refused, mut receive_refused, mut kept_low, mut own) = (0usize, 0usize, 0usize, 0usize);
    for series in 0..24 {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15 ^ (wide(series) + 1));
        let limits = Limits::DEFAULT.with_processes(3).with_objects(16).with_channels(1).with_workers(1);
        let (mut k, _) = Kernel::new(InstanceId::new(1), limits).unwrap();
        let p = [k.create_process(AddrWidth::Bits32, PageSize::new(PAGE).unwrap()).unwrap().0, k.create_process(AddrWidth::Bits32, PageSize::new(PAGE).unwrap()).unwrap().0];
        let channel = k.create_channel(p[0], ChannelSpec::messages(4).each_up_to(8)).unwrap().channel();
        k.retain_channel(p[1], channel, End::Receive).unwrap();
        k.retain_channel(p[1], channel, End::Send).unwrap();
        let objects: Vec<ObjectId> = (0..RESOURCES).map(|_| k.create_object(p[0], SignalSpec::new(SignalMode::Keep, 1)).unwrap()).collect();
        // ID を生かしたまま課金の規則を確かめるため、三つ目のプロセスが資源を一つずつ持ち続ける (回収と ID の再利用は
        // 寿命の試験が受け持つ)。
        let keeper = k.create_process(AddrWidth::Bits32, PageSize::new(PAGE).unwrap()).unwrap().0;
        for object in &objects {
            k.retain_object(keeper, *object).unwrap();
            // 0 は二つずつ持つ (最後の一つでない保持を送ると、和が増える)。
            k.retain_object(p[0], *object).unwrap();
        }
        let mut model = Holdings::new(2, RESOURCES, 4);
        for at in 0..RESOURCES {
            model.hold(0, at);
            model.hold(0, at);
        }
        for step in 0..320 {
            let who = narrow(rng.below(2));
            let what = narrow(rng.below(wide(RESOURCES)));
            let shown = format!("系列 {series} 手 {step}: プロセス {who} 資源 {what}");
            match rng.below(6) {
                0 | 1 => {
                    let carries = rng.below(3) != 0;
                    let payload = [u8::try_from(step % 251).unwrap(); 3];
                    let low = model.at_or_over(who);
                    let expected = model.send(who, carries.then_some(what), payload[0]);
                    kept_low += usize::from(low && carries && expected == SendOutcome::Accepted);
                    send_refused += usize::from(expected == SendOutcome::Quota);
                    let got = k.send(p[who], channel, &payload, carries.then(|| Parcel::Object(objects[what])));
                    match expected {
                        SendOutcome::Accepted => assert_eq!(got, Ok(Sent::Accepted(3)), "{shown}"),
                        SendOutcome::Full => assert_eq!(got, Ok(Sent::Full), "{shown}"),
                        SendOutcome::NotHeld => assert_eq!(got, Err(Error::Refused(kome::Refusal::NotHeld)), "{shown}"),
                        SendOutcome::Quota => assert_eq!(got, Err(Error::Exhausted(Resource::Holdings)), "{shown}"),
                    }
                }
                2 | 3 => {
                    let mut buffer = [0xeeu8; 8];
                    let (low, from) = (model.at_or_over(who), model.next_sender());
                    let expected = model.receive(who);
                    receive_refused += usize::from(expected == ReceiveOutcome::Quota);
                    let carried = matches!(expected, ReceiveOutcome::Data { parcel: Some(_), .. });
                    kept_low += usize::from(low && carried);
                    own += usize::from(carried && from == Some(who));
                    let got = k.receive(p[who], channel, &mut buffer);
                    match expected {
                        ReceiveOutcome::Empty => assert_eq!(got, Ok(Received::Empty), "{shown}"),
                        ReceiveOutcome::Data { byte, parcel } => {
                            assert_eq!(got, Ok(Received::Data { bytes: 3, parcel: parcel.map(|at| Parcel::Object(objects[at])) }), "{shown}");
                            assert_eq!(buffer, [byte, byte, byte, 0xee, 0xee, 0xee, 0xee, 0xee], "{shown}");
                        }
                        ReceiveOutcome::Quota => {
                            assert_eq!(got, Err(Error::Exhausted(Resource::Holdings)), "{shown}");
                            assert_eq!(buffer, [0xee; 8], "拒んだ受信が出力を書いた: {shown}");
                        }
                    }
                }
                4 => {
                    let expected = model.release(who, what);
                    let got = k.release_object(p[who], objects[what]);
                    assert_eq!(got.is_ok(), expected, "{shown}: {got:?}");
                }
                _ => {
                    // 割り当てを使用量の前後へ動かす (使用量より下げても、既にあるものは取り上げない)。
                    let quota = rng.below(7);
                    model.set_quota(who, quota);
                    k.set_quota(p[who], Quota::UNLIMITED.with_holdings(u32::try_from(quota).unwrap())).unwrap();
                }
            }
            for (who, process) in p.iter().enumerate() {
                for (at, object) in objects.iter().enumerate() {
                    let held = k.object_holds(*process, *object).unwrap_or(0);
                    assert_eq!(held, model.held(who, at), "{shown}: プロセス {who} の資源 {at} の保持");
                }
            }
            assert_eq!(k.channel_queued(p[0], channel), Ok(model.queued() * 3), "{shown}");
            k.audit().unwrap();
        }
    }
    assert!((send_refused > 0 && receive_refused > 0 && kept_low > 0 && own > 0), "{send_refused} {receive_refused} {kept_low} {own}");
}

/// 期限の列を毎回走査して最も早いものを選び、周期を一つずつ発火させ、待機の成立を対象の数から毎回決める
/// 参照モデルと比べる (レビュー 3c0c986 §2)。ヒープ、まとめ処理、待機の列の圧縮を共有しない。目安 1・3・64、
/// 0 の付近と u64 の上端の付近の時刻、一度きりと周期のタイマ、設定し直し、止める、期限つきと無しの待機、
/// 外からの通知を混ぜる。`Effect` の順、資源の数、スレッドの状態、時刻、次の期限を操作のたびに比べる。
#[test]
fn deadlines_match_a_model_that_fires_one_at_a_time() {
    const THREADS: usize = 3;
    const OBJECTS: usize = 3;
    const TIMERS: usize = 3;
    let starts = [0u64, u64::MAX - 400];
    // advance が区切って返った回、時刻の上端で止まった周期タイマ、期限で起きた待機、通知で起きた待機。
    let (mut split, mut stopped, mut timed_out, mut signaled) = (0usize, 0usize, 0usize, 0usize);
    for series in 0..120 {
        let batch = [1u32, 3, 64][series % 3];
        let origin = starts[(series / 3) % 2];
        let mut rng = Rng(0x2545_f491_4f6c_dd1d ^ (wide(series) + 1));
        let limits = Limits::DEFAULT
            .with_workers(1)
            .with_min_period(Period::MIN)
            .with_advance_batch(core::num::NonZeroU32::new(batch).unwrap());
        let (mut k, mut keeper) = Kernel::new(InstanceId::new(1), limits).unwrap();
        let (p, _) = k.create_process(AddrWidth::Bits32, PageSize::new(PAGE).unwrap()).unwrap();
        let modes = [SignalMode::Consume, SignalMode::Keep, SignalMode::Consume];
        let objects: Vec<ObjectId> = (0..OBJECTS).map(|at| k.create_object(p, SignalSpec::new(modes[at], 3)).unwrap()).collect();
        let timers: Vec<TimerId> = (0..TIMERS).map(|at| k.create_timer(p, objects[at % OBJECTS]).unwrap()).collect();
        let threads: Vec<ThreadId> = (0..THREADS).map(|_| k.create_thread(p, Start::Ready).unwrap().0).collect();
        for _ in 0..THREADS {
            let permit = k.grant(WorkerId::new(0)).unwrap().unwrap();
            assert_eq!(k.relinquish(permit, Stop::Trap, Budget::new(1)).unwrap(), ThreadFate::Servicing);
        }
        keeper.advance(&mut k, Instant::from_nanos(origin)).unwrap().more().then(|| panic!("期限の無い列で残りがある"));
        while k.poll_effect().is_some() {}
        let mut model = Timeline::new(origin, modes.map(|mode| mode == SignalMode::Keep).to_vec(), 3, TIMERS, THREADS);
        for step in 0..400 {
            let shown = format!("系列 {series} (目安 {batch}、始め {origin}) 手 {step}");
            let now = model.now();
            match rng.below(10) {
                0 | 1 => {
                    let timer = narrow(rng.below(wide(TIMERS)));
                    let at = now.saturating_sub(2).saturating_add(rng.below(12));
                    let period = match rng.below(3) {
                        0 => None,
                        _ => Some(1 + rng.below(5)),
                    };
                    model.arm(timer, at, period);
                    k.arm_timer(timers[timer], Instant::from_nanos(at), period.map(|period| Period::new(Duration::from_nanos(period)).unwrap())).unwrap();
                }
                2 => {
                    let timer = narrow(rng.below(wide(TIMERS)));
                    assert_eq!(k.disarm_timer(timers[timer]), Ok(model.disarm(timer)), "{shown}");
                }
                3 | 4 => {
                    let thread = narrow(rng.below(wide(THREADS)));
                    if model.waiting(thread) {
                        continue;
                    }
                    let object = narrow(rng.below(wide(OBJECTS)));
                    let deadline = match rng.below(3) {
                        0 => None,
                        _ => Some(now.saturating_sub(1).saturating_add(rng.below(10))),
                    };
                    let expected = model.wait(thread, object, deadline);
                    let got = k.wait(threads[thread], &[objects[object]], WaitMode::Any, deadline.map_or(Deadline::Never, |at| Deadline::At(Instant::from_nanos(at))), Interruptible::No).unwrap();
                    let expected = match expected {
                        Waiting::Blocked => WaitStart::Blocked,
                        Waiting::Signaled => WaitStart::Done(WaitOutcome::Signaled { index: 0 }),
                        Waiting::TimedOut => WaitStart::Done(WaitOutcome::TimedOut),
                    };
                    assert_eq!(got, expected, "{shown}");
                }
                5 => {
                    let object = narrow(rng.below(wide(OBJECTS)));
                    let accepted = model.signal(object);
                    assert_eq!(k.signal(p, objects[object], SignalOp::Add(1)).is_ok(), accepted, "{shown}");
                }
                6 | 7 => {
                    // 全ての数を 0 に戻し、待っていないスレッド i を資源 i で待たせる。まとめて進めたタイマが同じ時刻に
                    // 来たとき、どの順に処理したかが起床の順に出る。
                    for (at, object) in objects.iter().enumerate() {
                        model.clear(at);
                        k.signal(p, *object, SignalOp::Set(0)).unwrap();
                    }
                    let idle: Vec<usize> = (0..THREADS).filter(|thread| !model.waiting(*thread)).collect();
                    for thread in idle {
                        let object = thread % OBJECTS;
                        assert_eq!(model.wait(thread, object, None), Waiting::Blocked, "{shown}");
                        let got = k.wait(threads[thread], &[objects[object]], WaitMode::Any, Deadline::Never, Interruptible::No);
                        assert_eq!(got, Ok(WaitStart::Blocked), "{shown}");
                    }
                }
                _ => {
                    let far = rng.below(4) == 0;
                    let to = now.saturating_add(rng.below(if far { 300 } else { 12 }));
                    stopped += model.advance(to);
                    let mut calls = 0u32;
                    while keeper.advance(&mut k, Instant::from_nanos(to)).unwrap().more() {
                        calls += 1;
                        assert!(calls < 100_000, "{shown}: advance が終わらない");
                    }
                    split += usize::from(calls > 0);
                }
            }
            // 起きた順。
            let mut woke: Vec<Wake> = Vec::new();
            while let Some(effect) = k.poll_effect() {
                match effect {
                    Effect::WaitDone { thread, outcome } => {
                        let at = threads.iter().position(|t| *t == thread).unwrap();
                        woke.push(match outcome {
                            WaitOutcome::Signaled { index: 0 } => Wake::Signaled(at),
                            WaitOutcome::TimedOut => Wake::TimedOut(at),
                            other @ (WaitOutcome::Signaled { .. } | WaitOutcome::AllSignaled | WaitOutcome::Interrupted) => panic!("{shown}: {other:?}"),
                        });
                    }
                    other @ (Effect::Interrupt { .. }
                    | Effect::ThreadExited { .. }
                    | Effect::ProcessExited { .. }
                    | Effect::ProcessReclaimed { .. }
                    | Effect::ObjectReclaimed { .. }
                    | Effect::BackingReclaimed { .. }
                    | Effect::IoSubmit { .. }
                    | Effect::IoCancel { .. }) => panic!("{shown}: 思いがけない {other:?}"),
                }
            }
            timed_out += woke.iter().filter(|wake| matches!(wake, Wake::TimedOut(_))).count();
            signaled += woke.iter().filter(|wake| matches!(wake, Wake::Signaled(_))).count();
            assert_eq!(woke, model.take_woken(), "{shown}: 起きた順");
            assert_eq!(k.now(), Instant::from_nanos(model.now()), "{shown}");
            assert_eq!(k.next_deadline(), model.next_deadline().map(Instant::from_nanos), "{shown}: 次の期限");
            for (at, object) in objects.iter().enumerate() {
                assert_eq!(k.signal_count(p, *object), Ok(model.count(at)), "{shown}: 資源 {at} の数");
            }
            for (at, thread) in threads.iter().enumerate() {
                let phase = if model.waiting(at) { ThreadPhase::Blocked } else { ThreadPhase::Servicing };
                assert_eq!(k.thread_phase(*thread), Ok(phase), "{shown}: スレッド {at}");
            }
            k.audit().unwrap();
        }
    }
    assert!((split > 0 && stopped > 0 && timed_out > 0 && signaled > 0), "{split} {stopped} {timed_out} {signaled}");
}
