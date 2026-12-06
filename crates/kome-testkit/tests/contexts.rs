//! 文脈の置き場 (`Contexts`) と実行の組み合わせの property test。
//!
//! 写しから復元した `Kernel` は、元とスレッドの ID も実行の番号も同じになりうる。その二つの
//! `Kernel` と、元に結びついた置き場二つ・復元した方に結びついた置き場一つを用意し、文脈の
//! 置き・取り除き、実行の開始と終了を、どの `Kernel` とどの置き場の組でも任意の順に行う。
//! 結果は kome を使わない独立したモデルと比べる (e7323e7 レビュー §2.1・§2.2、e1a4c2c レビュー §2.4)。
//!
//! モデルの規則:
//! - 文脈を置くときは `Kernel` を渡す。置き場の実行インスタンスと違えば何も置かずに `Foreign`。
//! - 置き場は作った `Kernel` の実行インスタンスに結びつく。別の実行インスタンスの実行は、始める
//!   ときも終えるときも何も変えずに `Foreign` で拒み、実行権 (終えるときは実行) をそのまま返す。
//! - 取り出すたびに、取り出しは新しい名前を持つ。席には最後の取り出しの名前が残る。
//! - 終えるときは、席に残る名前がその実行の取り出しの名前のときだけ文脈を戻す。そうでなければ
//!   (取り除いた、置き直した、同じ実行インスタンスの別の置き場へ戻そうとした) `NoContext` で、
//!   文脈は捨て、実行権は返ってスレッドはサービス中になる。
//! - 一回ぶんの実行 (`run_once`) は、別の実行インスタンスの置き場なら借りる前に `Foreign` で拒み、
//!   `Kernel` を変えない。同じ実行インスタンスなら、貸せるスレッドの席が置いてある文脈なら一つ
//!   進めて戻し、席が無いか取り出し中なら失敗する。どの失敗でも、返った時点で貸している実行権の
//!   数は呼ぶ前と同じである (レビュー d39ef85 §1.2)。
#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};

use kome::{
    AddrWidth, Budget, Contexts, Error, Executor, InstanceId, Kernel, Limits, NotFinished, NotStarted, PageSize, Refusal, RunPermit, Start,
    StartedRun, Stop, Stopped, ThreadFate, ThreadId, ThreadPhase, WorkerId, finish_run, run_once, start_run,
};
use proptest::prelude::*;

/// 置き場ごとの、モデルの席。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Seat {
    Parked(u32),
    Taken(u64),
}

/// 始めた実行と、モデルの側の記録。
struct Running {
    kernel: usize,
    place: usize,
    thread: usize,
    name: u64,
    run: StartedRun<u32>,
}

struct World {
    kernels: [Kernel; 2],
    /// 置き場と、それが結びついた `Kernel` の番号。
    places: [(Contexts<u32>, usize); 3],
    threads: [ThreadId; 2],
    seats: [BTreeMap<usize, Seat>; 3],
    runs: Vec<Running>,
    names: u64,
    /// 到達した結果の種類 (生成器が空回りしていないことを確かめる)。
    reached: BTreeSet<&'static str>,
}

fn text(error: impl core::fmt::Debug) -> String {
    format!("{error:?}")
}

fn world() -> Result<World, String> {
    let (mut a, _) = Kernel::new(InstanceId::new(1), Limits::DEFAULT.with_workers(3)).map_err(text)?;
    let page = PageSize::new(0x1000).ok_or("頁の大きさ")?;
    let (p, _) = a.create_process(AddrWidth::Bits32, page).map_err(text)?;
    let (t0, _) = a.create_thread(p, Start::Ready).map_err(text)?;
    let (t1, _) = a.create_thread(p, Start::Ready).map_err(text)?;
    let (b, _) = a.snapshot().map_err(text)?.restore(InstanceId::new(2)).map_err(text)?;
    let places = [(Contexts::new(&a), 0), (Contexts::new(&a), 0), (Contexts::new(&b), 1)];
    Ok(World { kernels: [a, b], places, threads: [t0, t1], seats: [BTreeMap::new(), BTreeMap::new(), BTreeMap::new()], runs: Vec::new(), names: 0, reached: BTreeSet::new() })
}

/// 一回ぶんの実行 (`run_once`) だけが使う worker。始めたまま残る実行は持たない。
const ONCE: WorkerId = WorkerId::new(2);

/// 文脈を一つ進めて、譲って止まる実行器。
struct Step;

impl Executor for Step {
    type Context = u32;

    fn run(&mut self, permit: &RunPermit, context: &mut u32) -> Stopped {
        *context = context.saturating_add(1);
        Stopped::new(Stop::Yielded, Budget::new(permit.budget().get().min(1)))
    }
}

fn worker(thread: usize) -> Result<WorkerId, String> {
    Ok(WorkerId::new(u32::try_from(thread).map_err(text)?))
}

impl World {
    fn fresh_name(&mut self) -> Result<u64, String> {
        self.names = self.names.checked_add(1).ok_or("名前が尽きた")?;
        Ok(self.names)
    }

    /// サービス中になったスレッドを、次の実行のために実行待ちへ戻す。
    fn resume(&mut self, kernel: usize, thread: usize) -> Result<(), String> {
        let k = &mut self.kernels[kernel];
        if k.thread_phase(self.threads[thread]).map_err(text)? != ThreadPhase::Servicing {
            return Err(format!("スレッド {thread} がサービス中になっていない"));
        }
        k.continue_thread(self.threads[thread]).map_err(text)
    }

    fn insert(&mut self, kernel: usize, place: usize, thread: usize, value: u32) -> Result<(), String> {
        let got = self.places[place].0.insert(&self.kernels[kernel], self.threads[thread], value);
        // 置き場は、結びついた実行インスタンスの `Kernel` を渡したときだけ受け入れる (レビュー e1a4c2c §2.4)。
        // この筋書きのスレッドは終わらないので、席を譲らせる前のスレッドは無い。
        let want = if self.places[place].1 != kernel {
            Err(Error::Foreign)
        } else if self.seats[place].contains_key(&thread) {
            Err(Error::Refused(Refusal::ContextBusy))
        } else {
            Ok(None)
        };
        if got != want {
            return Err(format!("insert({kernel}, {place}, {thread}): {got:?}、モデルは {want:?}"));
        }
        self.reached.insert(match got {
            Ok(_) => {
                self.seats[place].insert(thread, Seat::Parked(value));
                "insert:placed"
            }
            Err(Error::Foreign) => "insert:foreign",
            Err(_) => "insert:busy",
        });
        Ok(())
    }

    fn remove(&mut self, place: usize, thread: usize) -> Result<(), String> {
        let got = self.places[place].0.remove(self.threads[thread]);
        let want = match self.seats[place].remove(&thread) {
            None => Err(Error::Refused(Refusal::NoContext)),
            Some(Seat::Parked(value)) => Ok(Some(value)),
            Some(Seat::Taken(_)) => Ok(None),
        };
        if got != want {
            return Err(format!("remove({place}, {thread}): {got:?}、モデルは {want:?}"));
        }
        Ok(())
    }

    fn start(&mut self, kernel: usize, place: usize, thread: usize) -> Result<(), String> {
        let Ok(permit) = self.kernels[kernel].grant_thread(worker(thread)?, self.threads[thread]) else { return Ok(()) };
        let bound = self.places[place].1;
        let got = start_run(&mut self.kernels[kernel], permit, &mut self.places[place].0);
        match (got, bound == kernel, self.seats[place].get(&thread).copied()) {
            (Err(NotStarted::Rejected { permit, error: Error::Foreign }), false, _) => {
                let fate = self.kernels[kernel].relinquish(permit, Stop::Yielded, Budget::new(0)).map_err(|refused| text(refused.error()))?;
                if fate != ThreadFate::Ready {
                    return Err(format!("返した実行権の行き先が {fate:?}"));
                }
                self.reached.insert("start:foreign");
            }
            (Err(NotStarted::Failed(Error::Refused(Refusal::NoContext))), true, None) => {
                self.reached.insert("start:no-context");
                self.resume(kernel, thread)?;
            }
            (Err(NotStarted::Failed(Error::Refused(Refusal::ContextBusy))), true, Some(Seat::Taken(_))) => {
                self.reached.insert("start:busy");
                self.resume(kernel, thread)?;
            }
            (Ok(mut run), true, Some(Seat::Parked(value))) => {
                self.reached.insert(if kernel == 0 { "start:original" } else { "start:restored" });
                if *run.context() != value {
                    return Err(format!("取り出した文脈が {}、モデルは {value}", run.context()));
                }
                let name = self.fresh_name()?;
                self.seats[place].insert(thread, Seat::Taken(name));
                self.runs.push(Running { kernel, place, thread, name, run });
            }
            (other, same, seat) => {
                return Err(format!("start_run({kernel}, {place}, {thread}): {:?}、結びつき {same}、モデルの席 {seat:?}", other.map(|_| ()).map_err(|refused| refused.error())));
            }
        }
        Ok(())
    }

    fn finish(&mut self, at: usize, kernel: usize, place: usize, value: u32) -> Result<(), String> {
        if self.runs.is_empty() {
            return Ok(());
        }
        let Running { kernel: own, place: from, thread, name, mut run } = self.runs.swap_remove(at % self.runs.len());
        *run.context() = value;
        let bound = self.places[place].1;
        let stopped = Stopped::new(Stop::Yielded, Budget::new(0));
        let got = finish_run(&mut self.kernels[kernel], run, stopped, &mut self.places[place].0);
        let seat = self.seats[place].get(&thread).copied();
        match got {
            Err(NotFinished::Rejected { run, error: Error::Foreign }) if kernel != own || bound != kernel => {
                if run.permit().thread() != self.threads[thread] {
                    return Err("拒んだ実行の実行権が別のスレッドのものになった".to_owned());
                }
                self.reached.insert(if kernel != own { "finish:other-kernel" } else { "finish:other-instance-place" });
                self.runs.push(Running { kernel: own, place: from, thread, name, run });
            }
            Ok(ran) if kernel == own && bound == kernel && seat == Some(Seat::Taken(name)) => {
                if ran.fate() != ThreadFate::Ready {
                    return Err(format!("終えた実行の行き先が {:?}", ran.fate()));
                }
                self.seats[place].insert(thread, Seat::Parked(value));
                self.reached.insert("finish:saved");
            }
            Err(NotFinished::Failed(Error::Refused(Refusal::NoContext))) if kernel == own && bound == kernel && seat != Some(Seat::Taken(name)) => {
                self.reached.insert(match seat {
                    None => "finish:removed",
                    Some(Seat::Parked(_)) => "finish:put-again",
                    Some(Seat::Taken(_)) => "finish:taken-by-another",
                });
                if place != from {
                    self.reached.insert("finish:same-instance-other-place");
                }
                self.resume(kernel, thread)?;
            }
            other => {
                return Err(format!(
                    "finish_run(実行 {own}/{from}, {kernel}, {place}): {:?}、結びつき {bound}、モデルの席 {seat:?}、取り出し {name}",
                    other.map(|_| ()).map_err(|refused| refused.error())
                ));
            }
        }
        Ok(())
    }

    fn once(&mut self, kernel: usize, place: usize) -> Result<(), String> {
        let bound = self.places[place].1;
        let running = self.kernels[kernel].running_count();
        let before = self.kernels[kernel].snapshot().map_err(text)?;
        let got = run_once(&mut self.kernels[kernel], ONCE, &mut Step, &mut self.places[place].0);
        if self.kernels[kernel].running_count() != running {
            return Err(format!("run_once({kernel}, {place}) の後に貸している実行権が {running} から {} になった: {got:?}", self.kernels[kernel].running_count()));
        }
        if bound != kernel {
            if got != Err(Error::Foreign) || self.kernels[kernel] != before {
                return Err(format!("別の実行インスタンスの置き場で run_once({kernel}, {place}): {got:?}"));
            }
            self.reached.insert("once:foreign");
            return Ok(());
        }
        // 失敗したときに選ばれたスレッドは、サービス中になった一つ。
        let servicing: Vec<usize> = (0..2).filter(|&t| self.kernels[kernel].thread_phase(self.threads[t]) == Ok(ThreadPhase::Servicing)).collect();
        match (got, servicing.as_slice()) {
            (Ok(None), []) => {
                self.reached.insert("once:idle");
            }
            (Ok(Some(ran)), []) => {
                let thread = (0..2).find(|&t| self.threads[t] == ran.thread()).ok_or("実行したスレッドが分からない")?;
                let Some(Seat::Parked(value)) = self.seats[place].get(&thread).copied() else {
                    return Err(format!("席に文脈が無いスレッド {thread} を run_once が実行した"));
                };
                let after = self.places[place].0.remove(self.threads[thread]).map_err(text)?;
                let next = value.saturating_add(1);
                if after != Some(next) || ran.fate() != ThreadFate::Ready {
                    return Err(format!("run_once の後の文脈が {after:?} ({:?})、モデルは {next}", ran.fate()));
                }
                self.places[place].0.insert(&self.kernels[kernel], self.threads[thread], next).map_err(text)?;
                self.seats[place].insert(thread, Seat::Parked(next));
                self.reached.insert("once:ran");
            }
            (Err(error), &[thread]) => {
                let want = match self.seats[place].get(&thread) {
                    None => Error::Refused(Refusal::NoContext),
                    Some(Seat::Taken(_)) => Error::Refused(Refusal::ContextBusy),
                    Some(Seat::Parked(_)) => return Err(format!("置いてある文脈のスレッド {thread} で run_once が {error:?}")),
                };
                if error != want {
                    return Err(format!("run_once が {error:?}、モデルは {want:?}"));
                }
                self.reached.insert(if want == Error::Refused(Refusal::NoContext) { "once:no-context" } else { "once:busy" });
                self.resume(kernel, thread)?;
            }
            (other, servicing) => return Err(format!("run_once({kernel}, {place}): {other:?}、サービス中 {servicing:?}")),
        }
        Ok(())
    }

    fn check(&self) -> Result<(), String> {
        for kernel in &self.kernels {
            kernel.audit().map_err(text)?;
        }
        for ((contexts, _), seats) in self.places.iter().zip(&self.seats) {
            if contexts.len() != seats.len() {
                return Err(format!("置き場の数が {}、モデルは {}", contexts.len(), seats.len()));
            }
        }
        Ok(())
    }
}

/// 操作列を、モデルと比べながら行う。
fn drive(ops: &[(u8, u8, u8, u8)]) -> Result<BTreeSet<&'static str>, String> {
    let mut world = world()?;
    for (step, &(code, x, y, z)) in ops.iter().enumerate() {
        let (thread, place, kernel) = (usize::from(x % 2), usize::from(y % 3), usize::from(z % 2));
        let done = match code % 5 {
            0 => world.insert(kernel, place, thread, u32::from(code >> 3)),
            1 => world.remove(place, thread),
            2 => world.start(kernel, place, thread),
            3 => world.finish(usize::from(x), kernel, place, u32::from(z)),
            _ => world.once(kernel, place),
        };
        done.and_then(|()| world.check()).map_err(|message| format!("操作 {step} {:?}: {message}", (code % 5, x, y, z)))?;
    }
    Ok(world.reached)
}

/// 生成器が全ての種類の結果に届く。
#[test]
fn the_generator_reaches_every_contexts_outcome() {
    let mut reached = BTreeSet::new();
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    // 別の置き場に残った古い取り出しの席へ、次の実行を戻す (finish:taken-by-another) には、置き・始め・
    // 別の置き場で終え・置き直し・始め・終える、の六つの操作が要る。置くときに Kernel も選ぶので長めに回す。
    for _ in 0..600 {
        let ops: Vec<(u8, u8, u8, u8)> = (0..120)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                let [a, b, c, d, ..] = state.to_le_bytes();
                (a, b, c, d)
            })
            .collect();
        match drive(&ops) {
            Ok(seen) => reached.extend(seen),
            Err(failure) => panic!("{failure}"),
        }
    }
    let all = [
        "insert:placed",
        "insert:foreign",
        "insert:busy",
        "start:foreign",
        "start:no-context",
        "start:busy",
        "start:original",
        "start:restored",
        "finish:other-kernel",
        "finish:other-instance-place",
        "finish:saved",
        "finish:removed",
        "finish:put-again",
        "finish:taken-by-another",
        "finish:same-instance-other-place",
        "once:foreign",
        "once:idle",
        "once:ran",
        "once:no-context",
        "once:busy",
    ];
    assert_eq!(reached, BTreeSet::from(all));
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 2000, ..ProptestConfig::default() })]

    #[test]
    fn contexts_follow_the_independent_model(ops in proptest::collection::vec(any::<(u8, u8, u8, u8)>(), 0..60)) {
        if let Err(failure) = drive(&ops) {
            prop_assert!(false, "{}", failure);
        }
    }
}
