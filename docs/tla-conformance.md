# TLA+ のモデルと実装の突き合わせ

`tla/` のモデルは設計を調べる。モデルが正しくても、Rust の実装がモデルと違う動きをしていれば、
調べた性質は実装について何も言わない。ここでは、モデルの状態と遷移の全体が、実際の `Kernel` の
動きと過不足なく一致することを機械的に確かめる。

## 確かめ方

1. `scripts/ci/tla.sh` が、正しい設定のモデルを TLC で検査するときに、状態グラフ (到達できる全ての
   状態と、その間の全ての遷移) を書き出させる。
2. `crates/kome/src/conform.rs` の試験が、実際の `Kernel` を初期状態から幅優先で動かす。モデルの
   動きに当たる操作を全て試し、操作のたびに `Kernel` の状態をモデルの変数の値へ写す。
3. 次の二つを確かめる。
   - 実装が行った遷移は、全てモデルにある。モデルに無い状態や遷移に出会ったら、そこまでの操作の
     列を出して止まる。
   - モデルの遷移は、全て実装が行った。
4. 突き合わせ自身が違いを見分けることも毎回確かめる。モデルの遷移を一つ抜いたグラフと、一つ
   足したグラフは、どちらも一致しないと判定されなければならない。

`tla.sh` は、十のモデルそれぞれについて「一致した」行が出たことまで見る。試験が走らなかった
場合も失敗になる。

| モデル | 状態 | 遷移 |
| --- | --- | --- |
| `IoLifecycle` | 86 | 194 |
| `WaitRace` | 67581 | 228420 |
| `ProcessExit` | 1336 | 10257 |
| `RunPermits` | 9812 | 83766 |
| `MemBarrier` | 312 | 1922 |
| `ObjectLife` | 80 | 434 |
| `ChannelWait` | 2920 | 46899 |
| `Timers` | 38961 | 796540 |
| `Quota` | 2500 | 24200 |
| `Mappings` | 32599 | 777223 |

## モデルの変数と実装の値

「外の世界」と書いた変数は、カーネルの外 (ホストと Personality) の状態で、実装に対応する値が無い。
試験が同じ規則で自分で持つ。「履歴」と書いた変数は、性質を書くためにモデルが覚えている過去で、
試験がカーネルの返答と `Effect` から数える。

### WaitRace (待機と通知の競合)

スレッド三つ、数の上限が 2 の資源二つ (`SignalMode::Consume`)。

| モデル | 実装 |
| --- | --- |
| `count[o]` | `Object::count` (`Kernel::signal_count`) |
| `phase[t]` | `Thread::run` が `Blocked` なら `waiting`。`Servicing` で、待機を始める前なら `idle`、後なら `done` |
| `want[t]` | `Run::Blocked` が持つ `Wait::targets` と `Wait::mode` (待機中は一致を確かめる) |
| `queue` | 待機を登録した順。資源ごとに抜き出した列が `Object::waiters` と一致することを確かめる |
| `outcomes[t]` | 履歴。`WaitStart::Done` と `Effect::WaitDone` の数 |
| `took[t]` | 履歴。確定した `WaitOutcome` が指す対象 |
| `sent[o]` | 履歴。受理された `Kernel::signal` の数 |

| モデルの動き | 実装の操作 |
| --- | --- |
| `Wait(t, w)` | `Kernel::wait` |
| `Signal(o)` | `Kernel::signal(o, Add(1))` |
| `Timeout(t)` | `Kernel::advance` で、その待機の期限の時刻へ進める |

期限は待機を始めるときに決まるので、試験は「この後 k 番目に期限が来る待機」の期限を時刻 k にして
始める。どの待機の期限も、どの順でも来る。モデルの `MaxSignals` (通知の回数の上限) は探索を
有限にするためのもので、試験も同じ回数で止める。

### IoLifecycle (一つの I/O 要求の寿命)

プロセス一つ、通知先の資源を待つスレッド一つ、I/O 要求一つ。

| モデル | 実装 |
| --- | --- |
| `state` | `Io::state` (`Kernel::io_phase`)。表から消えていれば `Gone` |
| `owner` | `Process::life` が `Alive` なら `alive` |
| `woken` | 待っているスレッドへの `Effect::WaitDone` が出たか |
| `effects` | `Effect::IoSubmit` と `Effect::IoCancel` のうち、ホストがまだ受け取っていないもの |
| `settled` | 履歴。終端が確定した回数 (`Kernel::complete` の成功と、`CancelReply::Withdrawn`) |
| `host`、`msgs`、`resent` | 外の世界 (ホスト) |
| `written` | 外の世界 (Personality が出力を書いたか) |

| モデルの動き | 実装の操作 |
| --- | --- |
| `Issue`、`Cancel`、`Publish`、`Release` | `issue_io`、`cancel_io`、`publish_io`、`release_io` |
| `Deliver` | `Kernel::complete` |
| `OwnerExit` | `Kernel::exit_process` |
| `WriteOutput`、`HostTake`、`HostSeeCancel`、`HostAnswer`、`HostResend` | 外の世界だけが変わる |

操作を受け付けるかどうかは、カーネルの返答で決める (拒否なら、その動きは無い)。試験が自分で
決めるのは外の世界の規則だけである: 出力を書くのは終端が確定した後、公開するのは出力を書いた後。

### ProcessExit (プロセスの終了処理)

プロセス一つ、スレッド三つ、worker 三つ、I/O 要求は一度に一つ。

| モデル | 実装 |
| --- | --- |
| `run[t]` | `Thread::run`。表から消えていれば `Gone` |
| `kill[t]` | `Thread::kill` が `Some` |
| `asked[t]` | `Run::Running` の `interrupted` |
| `life` | `Process::life`。表から消えていれば `Reclaimed` |
| `io` | `Io::state`。要求が無ければ `None`、プロセスの終了で回収されていれば `Gone` |
| `handles` | `Process::objects` と `Process::backings` に参照が残っているか |
| `exits` | 履歴。`Effect::ProcessExited` の数 |
| `lateGrant` | 履歴。`Process::life` が `Alive` でないときに `grant_thread` が成功したか |
| `drained` | 履歴。`Kernel::complete` が `IoSettled::Orphaned` を返したか |

| モデルの動き | 実装の操作 |
| --- | --- |
| `Grant(t)` | `Kernel::grant_thread` |
| `Return(t)`、`Leave(t)`、`KilledReturn(t)` | `Kernel::relinquish` (理由は `Yielded`、`BudgetExhausted`、`Interrupted`、`Trap`、`Exited`) |
| `Continue(t)`、`Block(t)`、`Wake(t)` | `continue_thread`、`wait`、待っている資源への `signal` |
| `Terminate(t)`、`ExitProcess` | `terminate_thread`、`exit_process` |
| `IoPrepare`、`IoDo(e)`、`IoRelease` | `prepare_io`、`issue_io`、`cancel_io`、`publish_io`、`release_io` |
| `HostComplete` | `Kernel::complete` |

モデルは「Personality が I/O を扱うのは、サービス中のスレッドがあるときだけ」としている。これは
カーネルの規則ではないので、試験も同じ条件で I/O の操作を試す。

### RunPermits (複数の worker への実行権の貸し出し)

プロセス一つ、スレッド三つ (先に作った一つは優先度が低く、後の二つは高い)、worker 三つ、同時に
貸せる実行権は二つ。

| モデル | 実装 |
| --- | --- |
| `run[t]` | `Thread::run` |
| `on[t]` | `Run::Running` の `worker`。実行中でなければ `None` |
| `sent[t]` | 履歴。いまの実行について出た `Effect::Interrupt` の数。`Run::Running` の `interrupted` と合うことを確かめる |
| `suspend[t]` | `Thread::suspend` |
| `queue` | `Kernel::ready` の席を、実行待ちになった順 (`Waiting::turn`) に並べたもの。各スレッドが持つ位置と、先頭の席も確かめる |
| `lost[t]` | 外の世界。実行器が実行権を失った (試験が実行権を捨てた) 実行。試験が worker と実行の番号を覚えておき、出た `Effect::Interrupt` がそれを指すことと、貸した数が返っていない実行権と失ったものの和に合うことを確かめる |
| `lentSuspended` | 履歴。停止要求があるスレッドの実行権を貸したか |
| `overtaken` | 履歴。`Kernel::grant` が、貸す前の列の中で先に貸すべきスレッドを飛ばしたか (実装の比較を使わずに数える) |

| モデルの動き | 実装の操作 |
| --- | --- |
| `Grant(w)`、`GrantThread(w, t)` | `Kernel::grant`、`Kernel::grant_thread` |
| `Return(t, next)` | `Kernel::relinquish` (理由は `Yielded`、`BudgetExhausted`、`Interrupted`、`Trap`) |
| `Continue(t)`、`Preempt(t)` | `continue_thread`、`preempt_thread` |
| `Suspend(t)`、`Unsuspend(t)` | `suspend_thread`、`unsuspend_thread` |
| `Lose(t)` | 実行権を捨てる (実行器が落とす、panic で巻き戻す) |
| `Abandon(t)` | `Kernel::abandon_run(worker, run)`。別の worker の名指しと二度めは拒まれることも確かめる |

モデルの `MaxSuspend` (停止要求の数の上限) は探索を有限にするためのもので、試験も同じ数で止める。
`Stop::Interrupted` で返せるのは中断を要求した実行だけであることは、返した後の状態が他の理由と
同じなのでグラフには現れない。試験が、受理と拒否のそれぞれで `sent` と合うことを確かめる。
出た `Effect::Interrupt` が、いまの実行 (worker と実行の番号) を指すことも確かめる。

実装の規則を一つずつ書き換えて、この突き合わせだけを走らせた (2026-11-28、11 件): 貸す順序の
比較の二つの向き、実行中のスレッドへの停止要求での中断、停止要求の解除と列、停止要求での列からの
取り出し、返却と再開での列への追加、worker が持つ実行権の検査、数の上限、名指しの貸し出しの
停止要求の検査、要求していない中断での返却。11 件とも落ちた。

### MemBarrier (権限を減らすメモリの変更と、実行中のスレッド)

プロセス二つ (P にスレッド二つ、Q に一つ)、worker 三つ、P が持つ実体一つと、その対応づけ一か所。

| モデル | 実装 |
| --- | --- |
| `run[t]` | `Thread::run` |
| `stale[t]` | `Run::Running` の `stale`。数が `Process::stale_runners` と合うことを確かめる |
| `asked[t]` | `Run::Running` の `interrupted` |
| `map` | `Kernel::mapping_at` が返す権限。対応づけが無ければ `Off` |
| `hold` | `Process::backings` に参照が残っているか |
| `limbo` | `Space::limbo` が空でないか |
| `backing` | 実体が表にあるか。回収の通知 (`Effect::BackingReclaimed`) の数と合うことを確かめる |
| `lentBehind` | 履歴。`Process::stale_runners` が 0 でないときに、P のスレッドへの `grant_thread` が成功したか |

| モデルの動き | 実装の操作 |
| --- | --- |
| `Grant(t)`、`Return(t, next)`、`Continue(t)` | `grant_thread`、`relinquish`、`continue_thread` |
| `Unmap`、`Map` | `Kernel::unmap`、`Kernel::map` (P が実体を保持している間だけ。保持していなければ `Refused(NotHeld)`) |
| `Narrow`、`Widen` | `Kernel::protect` (読み書きから読むだけへ、その逆) |
| `Release` | `Kernel::release_backing` |

実装の規則を一つずつ書き換えて、この突き合わせだけを走らせた (2026-11-28、10 件): 貸し出しの停止、
解除での猶予、返却での猶予の解放と貸し出しの再開、古い世代になった実行への中断、狭める変更での
数え直し、減らすかどうかの判定の向き、回収の条件の猶予、別のプロセスの実行を数えないこと。
10 件とも落ちた。

### ObjectLife (一つの資源の保持・固定・破棄)

プロセス二つ (資源を作る P と、サービス中のスレッドを一つ持つ Q)、資源一つ (`SignalMode::Consume`、
数の上限 1)、Q の I/O 要求は一度に一つ。

| モデル | 実装 |
| --- | --- |
| `holds[p]` | `Process::objects` が持つ、この資源の参照の数。プロセスが表から消えていれば 0 |
| `alive[p]` | プロセスが表にあるか |
| `waiting` | Q のスレッドの `Thread::run` が `Blocked` |
| `io` | Q の I/O 要求が表にあるか |
| `count` | `Object::count`。資源を破棄した後は、最後に見た数 |
| `handles`、`pins` | `Object::handles`、`Object::pins`。資源を破棄した後は 0 |
| `object` | 資源が表にあるか |
| `reclaims` | 履歴。この資源の `Effect::ObjectReclaimed` の数 |
| `trespass` | 履歴。保持していないプロセスの名指し (待機、通知、I/O の通知先) を受け付けたか。実装は `Refused(NotHeld)` で拒むので常に `FALSE` で、受け付ければモデルに無い遷移として落ちる |

| モデルの動き | 実装の操作 |
| --- | --- |
| `Retain(p)`、`Release(p)` | `retain_object`、`release_object` |
| `Wait`、`Signal(p)` | Q のスレッドの `Kernel::wait` (期限なし)、p の `Kernel::signal(p, _, Add(1))` |
| `IoPrepare`、`IoRelease` | `prepare_io` (この資源を通知先にする)、`release_io` |
| `Exit(p)` | `exit_process` |

モデルの `MaxHolds` (プロセスごとの保持の数の上限) は探索を有限にするためのもので、試験も同じ数で
止める。

実装の規則を一つずつ書き換えて、この突き合わせだけを走らせた (2026-11-28、11 件): 固定を外した後と
保持を外した後の破棄、破棄の条件の二つの項、保持を増やしたときの数、待機と I/O 要求の固定と
その解除、プロセスの終了での保持の解放、プロセス側の記録の減算。11 件とも落ちた。

### ChannelWait (通信路の二つの通知を待つ待機)

スレッド二つ (どちらもサービス中から始まる)、容量 2 バイトの流れ (`ChannelSpec::stream(2)`) 一つ。
送信と受信と端を閉じるのは、プロセス自身が行う。プロセスは二つの通知を `retain_object` で保持して
おくので、通知は通信路より長く残る (モデルは通信路の寿命と通知の寿命を別に持つ)。

| モデル | 実装 |
| --- | --- |
| `queued` | `channel_queued`。回収した後は 0 |
| `senders`、`receivers` | 通信路の送る端と受ける端の保持の数。回収した後は 0 |
| `readable`、`writable` | 読める通知と書ける通知の `signal_count` |
| `phase[t]` | `Thread::run` が `Blocked` なら `"waiting"`、それ以外は `"idle"` |
| `want[t]` | 履歴。最後に受け付けた `Kernel::wait` の対象の列 (`"r"` は読める通知、`"w"` は書ける通知) と条件 |
| `result[t]` | 履歴。最後の `WaitStart::Done` か `Effect::WaitDone` の結果 (`Signaled { index: 0 }` は `"s0"`、`index: 1` は `"s1"`、`AllSignaled` は `"all"`)。待機を登録したら `"none"` |
| `seen[t]` | 履歴。結果が確定した操作の後の二つの通知の数 |

| モデルの動き | 実装の操作 |
| --- | --- |
| `Wait(t, w)` | `Kernel::wait` (期限なし、中断なし) |
| `Send(n)` | `send` で `n` バイト (空きが無ければ動きは無い) |
| `Receive(n)` | `receive` で `n` バイトの入れ物 (空なら動きは無い) |
| `CloseSend`、`CloseReceive` | `release_channel` で送る端、受ける端 (どの順でも。最後の端で回収する) |

`Cap` は試験も同じ 2 を使う。二つの通知を別々に書いて間で待機を判定していた実装 (3001361) では、
この突き合わせが「モデルに無い状態へ進んだ」で落ちることを確かめた (2026-11-28)。
最後の端を外したときに通知を合わせずに回収していた実装 (e7323e7) では、操作
`[Close(Receive), Close(Send)]` で同じく落ちることを確かめた (2026-11-30)。モデルの変種
`SkipLastSync` は `NoLostWake` の反例を出す。

### Timers (仮想時刻・期限の列・タイマ)

プロセス一つ、サービス中のスレッド一つ、資源二つ (a と b、`SignalMode::Consume`、数の上限 2)、
a へ通知するタイマ T1 (一度だけか周期 1) と b へ通知するタイマ T2 (周期 1 か 2)。スレッドは a を待つ。
モデルの時刻 1 は、周期の下限 (`Limits::min_period`) と同じ長さである。

モデルの `Advance` は、期限を (時刻, 登録順) の順に一つずつ処理する。実装は、どの待機も起こさない
タイマを割り算でまとめて進める (`Kernel::coast`)。だからこの突き合わせは、まとめて進めた結果が
一つずつ処理した結果と全ての状態と遷移で一致することを確かめる。実装は、仕事の目安
(`Limits::advance_batch`) が 1 の `Kernel` と既定の `Kernel` の両方で同じ操作を行い、両者の状態が
一致することも毎回確かめる (区切っても結果が変わらない)。

| モデル | 実装 |
| --- | --- |
| `now` | `Kernel::now` をモデルの刻みで割った値 |
| `book` | `Kernel::due` を登録順 (`seq`) に並べ、`<<誰, 時刻>>` にしたもの |
| `on` | `Timer::armed` があるか |
| `per` | `Armed::period` をモデルの刻みで割った値。一度だけなら 0 |
| `origin` | 履歴。最後に `arm_timer` へ渡した時刻。止まったら 0 |
| `fires` | 履歴。設定してから通知した回数。実装の次の期限から `(期限 - origin) / per` で逆算する (一度だけのタイマは 0) |
| `past` | 履歴。今の期限が、現在以前の時刻への設定によるものか。設定した後に登録順が変われば (通知して次回を登録すれば) 偽 |
| `count` | `Kernel::signal_count` |
| `waiting`、`limited` | スレッドの `Thread::run` が `Blocked` か、その `Wait::due` があるか |
| `outcome` | 履歴。直前の `WaitStart::Done` か `Effect::WaitDone` の結果 |
| `fired` | 履歴。直前の `Advance` で `Advanced::fired` を足した数 (`more` の間、同じ時刻で呼び直す) |
| `overtook` | 履歴。同じ時刻の期限を登録順を飛ばして処理したか。実装は常に `FALSE` で、飛ばせば期限の列か待機の結果がモデルと食い違って落ちる |

| モデルの動き | 実装の操作 |
| --- | --- |
| `Arm(t, at, p)` | `arm_timer(t, at, p)` (p = 0 は `None`) |
| `Disarm(t)` | `disarm_timer` (設定されていたときだけ受け付けたとみなす) |
| `Wait(d)` | `Kernel::wait` (a を `Any` で。d = 0 は `Deadline::Never`) |
| `Advance(to)` | `Kernel::advance(to)` を `more` が偽になるまで |

モデルの `MaxTime` と `MaxCount` は探索を有限にするためのもので、試験も同じ数で止める。

実装の規則を一つずつ書き換えて、この突き合わせだけを走らせた (2026-12-04、`Kernel::coast` の 16 件。自前レビュー e1d5472 §F1):
並べ替えの鍵の四つの要素、先頭だけを進める経路の境界、静かさの判定の二通り、並べ替えを外す、数の上限と
数の足し方の二通り、ヒープの子の選び方の 11 件が落ちた。残る 5 件のうち 3 件は仕事の量だけを変えるもの
(まとめた後に時刻を進めない、常に列の全体を見る、先頭の次を見ない) で、2 件 (境界の期限を含める、待機の
期限を静かとみなす) は同じ資源へ通知する複数のタイマか、別の資源の待機が無いと結果に出ない。5 件とも
`tests.rs` の差分試験 (`coasting_matches_one_deadline_at_a_time_in_any_small_world` ほか) が落とす。

### Quota (プロセスごとの割り当て)

プロセス二つ (P と Q)、それぞれが保持する資源一つ。タイマを作り、最後に作ったものを破棄し、タイマの割り当てを設定する。

| モデル | 実装 |
| --- | --- |
| `count[p]` | `Charged::timers` (試験は、作ったタイマの数とも比べる) |
| `quota[p]` | `Quota::timers` と 3 の小さい方。モデルの 3 は「割り当てなし」(`u32::MAX`) も表す (数が 3 を超えないので区別が付かない) |
| `floor[p]` | 履歴。最後に `set_quota` したときの `Charged::timers` |
| `overrun` | 履歴。割り当てを超えて増やす操作を受け付けたか。実装は常に `FALSE` で、受け付ければモデルに無い状態として落ちる |
| `taken` | 履歴。割り当てを下げて既にあるタイマを取り上げたか。実装は常に `FALSE` |

| モデルの動き | 実装の操作 |
| --- | --- |
| `Create(p)` | `create_timer(p, 資源)`。`Exhausted(Timers)` は「その動きは無い」 |
| `Drop(p)` | `drop_timer` (最後に作ったもの) |
| `SetQuota(p, q)` | `set_quota(p, quota(p).with_timers(q))` |

実装の割り当ての規則を書き換えて、この突き合わせだけを走らせた (2026-12-04、6 件。自前レビュー e1d5472 §F1):
上限ちょうどを拒む、後の数でなく前の数を比べる (二通り)、`create_timer` が増やした後の数を渡さない、
`set_quota` が値を書かない、別のプロセスの割り当てを見る。5 件が落ちた。残る 1 件 (「前の数が上限以上なら拒む」) は、
一つずつ増やす操作では元の規則と同じ答えを返す (同値な変異)。

### Mappings (マッピングの数と割り当て)

プロセス一つ、空間は 3 頁、4 頁の実体一つと、書き込み時の複製を写す先の 3 頁の実体一つ。頁の範囲へ置き (予約だけか、
実体をアドレスの頁 + 0 か + 1 の頁から見せる)、外し、権限を読む・読み書き・読むだけの書き込み時の複製へ変え、書き込み時の
複製の範囲を写す先の実体 (アドレスの頁と同じ頁) へ差し替え、マッピングの数の割り当てを設定する (自前レビュー 282563c §R8)。

| モデル | 実装 |
| --- | --- |
| `maps` | `Space::maps` の各項目を <<先頭の頁, 最後の頁, 権限 (0 なし、1 読む、2 読み書き、3 読むだけの書き込み時の複製), 見せ方>> にしたもの。見せ方は予約だけなら 0、共有の実体なら 実体の位置の頁 - 先頭の頁 + 1、写す先の実体なら 3 |
| `quota` | `Quota::mappings` と 3 の小さい方。モデルの 3 は「割り当てなし」も表す (数が 3 を超えないので区別が付かない) |
| `overrun` | 履歴。割り当てを超えて増やす操作を受け付けたか。実装は常に `FALSE` で、受け付ければモデルに無い状態として落ちる |
| `stray` | 履歴。protect が範囲とその両隣の外の項目を変えたか。実装は常に `FALSE` |
| `done` | 履歴。最後に行った操作と引数。試験は、行った操作の列の最後から作る |

| モデルの動き | 実装の操作 |
| --- | --- |
| `Map(s, l, src, p)` | `map(p, 頁 s..l, 予約か実体, 権限)`。`Refused(Overlap)` と `Exhausted(Mappings)` は「その動きは無い」 |
| `Unmap(s, l)`、`UnmapNothing(s, l)` | `unmap(p, 頁 s..l)` (何も無ければ何も変えない) |
| `Protect(s, l, p)`、`ProtectSame(s, l, p)` | `protect(p, 頁 s..l, 権限)`。`Refused(NotMapped/NotBacked)` と `Exhausted(Mappings)` は「その動きは無い」 |
| `SetQuota(q)` | `set_quota(p, quota(p).with_mappings(q))` |
| `Privatize(s, l)` | `prepare_privatize` で準備してから、範囲の先頭の頁が偶数なら `privatize_observed`、奇数なら `privatize` (写す先の実体、位置 = 頁 s)。`Refused(NotMapped/NotBacked/NotCopyOnWrite/SameBacking)` と `Exhausted(Mappings)` は「その動きは無い」。準備と差し替えの答えが食い違えば落ちる |

`done` が無いと、遷移は (前の状態, 後の状態) の組でしか比べられない。protect の判定が残る数を誤って正しい変更を拒んでも、
同じ行き先へ進む別の範囲の protect が同じ組を埋め、突き合わせが見逃す (右の隣とまとまる分を数えない変異が、`done` を足す
前は通った)。

実装の規則を書き換えて、この突き合わせだけを走らせた (2026-12-05、9 件。自前レビュー 282563c §R8): protect の確定のまとめを
右の隣の先まで広げる (§R2-1 そのもの)、計画の数からまとまる分を引かない、左の隣の残りを数えない、右の隣を数えない、範囲の中の
まとまりを数えない、unmap の分割で増える分を数えない、map の判定を外す、隣り合うことの判定を緩める、変わらない protect を
変わるとみなす。9 件とも落ちた。

書き込み時の複製の差し替え (privatize) を足したとき (2026-12-21)、差し替えの計画の数から端の分割で残る分を外す変異を入れて、この突き合わせだけを走らせた。割り当て 0 のもとで一つの項目の左端を差し替える列 `[Map(0, 1, 1, 3), Set(0), Privatize(0, 0)]` で、モデルに無い遷移として落ちた。

## この突き合わせで見つけて直したモデルの食い違い

- `ProcessExit` の `Wake` は、待機が終わったスレッドを実行待ち (`Ready`) にしていた。実装は
  サービス中 (`Servicing`) に戻し、実行待ちにするのは Personality の `continue_thread` である。
  モデルを実装に合わせた。
- `ProcessExit` に、スレッドが自分から終了して実行権を返す動き (`Stop::Exited`) が無かった。
  `Leave(t)` を足した。最後のスレッドがこの動きで居なくなったときも、プロセスの終了の通知まで進む。

どちらを直した後も、モデルの性質は全て成り立ち、誤りの変種は名指しした性質の反例を出す。

## 実装を壊すと、突き合わせが落ちること

`cargo-mutants` で `wait.rs`、`io.rs`、`process.rs`、`object.rs` を一箇所ずつ書き換え、この
突き合わせの試験だけを走らせた結果を、下に記録する (他の試験は走らせていない)。

| | 件数 |
| --- | --- |
| 書き換えてもコンパイルできたもの | 117 |
| 突き合わせが落ちたもの | 70 |
| 落ちなかったもの | 47 |

2026-11-28 の測定。落ちなかった 47 件は、どれもモデルに無い操作か値の書き換えである: 値を読むだけの
関数 (`io_outcome`、`thread_count`、`ExitCode::get` など)、資源を作るときの引数の検査、プロセスごとの
割り当て、参照の追加と解放 (`retain_object`、`release_object`)、待機の中断 (`interrupt_wait`)、
対象の数の上限、過去の期限での待機、数の置き換え (`SignalOp::Set`)、検査 (`audit`) の中の比較、
起こらないはずの状態への備え。これらは他の試験が見る (週ごとの変異試験は、全ての試験で調べる)。
待機の成立と消費、登録順の評価、期限、I/O の遷移、終了処理の書き換えは、全て落ちた。

## 限界

- モデルの一つの状態につき、実装の状態は最初に辿り着いた一つだけを代表として調べる。同じモデルの
  状態に写る別の実装の状態 (時刻、ID の世代、実行した量など、モデルに無い値が違うもの) から先の
  動きは、ここでは見ていない。そちらは決定的シミュレーション (`kome-testkit`) と `Kernel::audit` が見る。
- 突き合わせるのは、モデルの定数で決まる大きさ (スレッド三つ、worker 三つ、資源二つ、I/O 要求一つ) までである。
- モデルに無い操作 (待機の中断、優先度の変更、アドレスを引くこと、タイマの破棄、同じ資源へ通知する複数のタイマ) は対象にならない。
  `Timers` は時刻 3 まで、周期 1 と 2 までである。`Quota` はタイマの割り当てだけを、`Mappings` はマッピングの数の割り当てだけを突き合わせる。
- 活性 (`Finishes`、`ExitFinishes`、`Reclaims`、`Progress`、`BarrierLifts`) はモデルの上で TLC が調べる。実装については、
  遷移が一致することから従う範囲でしか言えない (公平性の仮定は、ホストと worker の振る舞いである)。
