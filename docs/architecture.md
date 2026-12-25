# 責務と依存方向

kome は、複数の OS Personality に共通する状態管理だけを持つライブラリカーネルである。
この文書は、kome が何を所有し、何を所有しないか、外とどうつながるかを定める。
ここに書いた規則のうち機械で確かめられるものは `kome-lint` と CI が確かめる (各節の「検査」)。

## 依存方向

```
ゲーム用製品 → sake (実行統括・Personality・サービス・ホスト実装) → kome
```

- kome は sake を参照しない。依存クレート・機能フラグ・ビルドスクリプトを持たない。
  検査: lint `no-deps`。
- kome の通常のビルドは `no_std + alloc`。時計・ファイル・ホストのスレッドを読まない。
  検査: lint `no-std`、CI の `wasm32v1-none` と `thumbv7em-none-eabi` のビルド。
- kome は特定の OS・ホスト・実行基盤の語彙 (関数名、構造体、状態コード) を持たない。
  検査: lint `host-vocabulary`。
- 試験基盤 (`kome-testkit`)、規則の検査 (`kome-lint`)、参照ホスト (`kome-host-std`) は `std` を使う。
  kome はどれにも依存しない。

## 不正な操作を記述できない API

原則: 誤った使い方は、実行時に拒むより先に、書けない形にする。型・所有・可視性で書けなくできるものはそれで防ぎ、
書けてしまう残りだけを実行時に拒み (`Error`)、その形を lint と compile_fail 試験で守る。Rust はデータ競合を
防ぐが、競合状態 (操作の順序や、途中の状態を誰が見るかで結果が変わる誤り) は、状態の段階と、その段階で
できる操作を型で分けないと防げない。

| 誤り | 書けなくする形 | 検査 |
|---|---|---|
| `Kernel` を借りただけの者 (Personality、サービス) が時刻を進める。区切りの途中の状態で外の出来事を入れる | 時刻を進める口は権利 `Timekeeper` にだけある。`Kernel::new` と `Snapshot::restore` が `Kernel` と一緒に一つだけ渡し、複製も外での作成もできない。別の `Kernel` の権利は `Foreign` | compile_fail (`timer.rs`)、試験 `only_the_keeper_of_a_kernel_moves_its_time`、lint `keeper-only` |
| 参照ホストの入口・Personality が、期限を一部だけ処理した途中の状態に触れる | 錠の中身 `Behind` は状態と権利を非公開の欄に持ち、書き換えられる参照は追いついた錠 `Caught` だけが渡す。`Caught` を作るのは `Host::catch_up` が残りの無いことを見た一か所だけ (参照ホストの節) | 試験 `an_entry_between_batches_acts_only_after_every_due_deadline`、lint `host-turns` |
| 実行権を二度返す、別の実行の文脈で終える、実行していないスレッドの文脈を取り出す | `RunPermit` と `StartedRun` は複製できず、値で消費する。文脈は `start_run` だけが取り出す | compile_fail (`exec.rs`、`sched.rs`)、lint `host-single-writer` |
| 錠を、入口を数えずに取る (区切りで錠を譲る相手から見えない) | 錠を取る口は `Arrived` の印を値で受け取り、結果は `Waited` に包んで `admit` だけが開ける | compile_fail (`kome-host-std` の `lib.rs`)、lint `host-turns` |
| 種類の違う識別・単位・幅を取り違える | 識別・時刻・周期・アドレスは newtype で、0 や範囲外を表せない | compile_fail (`id.rs`、`time.rs`、`addr.rs`) |

ロックの順序: 参照ホストの錠は一つ (`Mutex<Behind>`) だけで、錠の中から別の錠を取らない (割り込みの置き場は
原子変数)。順序を取り違える相手が無いので、lock_ordering のような順序の型は持たない。二つ目の錠を足すと
lint `host-single-writer` が止める。kome 自身は static と内側の可変性を持たず (`no-globals`)、`Kernel` は一つの値を
`&mut` で変えるので、別名と書き換えを分ける型 (GhostCell など) も要らない。

## kome が所有するもの

機構ごとに、所有するもの、満たす契約 (台帳 `docs/invariants.toml` の識別子)、置き場所を並べる。
右端の列は、同じ機構のうち kome が持たず、Personality・サービス・ホスト実装が持つものである。

| 機構 | kome が所有するもの | 契約 | 場所 | kome の外が所有するもの |
| --- | --- | --- | --- | --- |
| プロセス | 所属するスレッドと資源、アドレス空間、寿命、終了処理と回収 | PROC-1 | `process.rs` | 実行形式、モジュール、起動環境 |
| スレッド | 実行・待機・サービス中の状態、停止要求、終了要求、実行権 | RUN-1、RUN-2 | `thread.rs`、`sched.rs` | スレッド環境の ABI、例外や通知の規則 |
| メモリ | マッピング、実体への参照、範囲、権限、世代、backend への変更の通知とコードの無効化の境界、速い経路の表 (ソフト TLB) と線形領域の台帳 | MEM-1、MEM-2、MEM-3、MEM-4 | `mem.rs`、`addr.rs`、`backend.rs`、`fast.rs` | 確保 API の意味、内容のバイト列、backend の作り方、変換済みのコード |
| 資源 | 型つきの世代つき ID、参照と固定、破棄できる時点 | ID-1、OBJ-1 | `id.rs`、`object.rs` | ゲストに見せる番号と、その再利用の規則 |
| 待機 | 登録、条件の評価、結果の確定、期限との競合 | WAIT-1、WAIT-2 | `wait.rs` | 個々の同期オブジェクトの意味 |
| 時刻 | 仮想の単調時刻、期限の列、タイマ | TIME-1 | `time.rs`、`timer.rs` | 日時、時差、実時間との対応 |
| I/O | 要求の ID、進行状態、取消要求、終端の確定、公開 | IO-1 | `io.rs` | 要求の中身、出力の書式、完了の通知方式 |
| 通信路 | 容量の決まったメッセージの列とバイトの流れ、両端の保持、読める・書けるの通知、運ばれている資源の保持 | IPC-1 | `ipc.rs` | 名前、接続の手順、メッセージの書式、パイプやソケットやポートとしての意味 |
| 上限 | 表・キュー・要求数・実行量の上限、プロセスへの割り当て (`Quota`) | FX-1、QUOTA-1 | `limits.rs`、`effect.rs`、`process.rs` | 値を決める方針 |
| 失敗の区別 | 古い ID・拒否・不足・別インスタンス・内部の障害 | ERR-1 | `error.rs` | ゲストへ返す値への変換 |

プロセス間の通知・メッセージ・共有領域は次のように表す。

- **通知**: 待機可能な資源。
- **共有領域**: 実体 (backing) を複数のプロセスが保持して対応づける。
- **メッセージの列とバイトの流れ**: 通信路 (`create_channel`)。容量は作るときに決まり、送信は
  確保しない。空きが無い送信は `Sent::Full`、中身が無い受信は `Received::Empty` を返すだけで、
  スレッドを止めない。止めて待つときは、通信路が持つ「読める」「書ける」の資源を `wait` で待つ。
  この二つの数は kome が中身から決め、`signal` やタイマや I/O の通知先にはできない。
- **資源の受け渡し**: メッセージは、待機可能な資源か実体の保持を一つ運べる (`Parcel`)。送り手の
  保持は送信で通信路へ移り、受信で受け手へ移る。運ばれている間は破棄も解放もされない。受ける端の
  保持が無くなると、残っていた中身と一緒に手放す。
- **名指しと保持**: 資源を名指す操作 (`wait` の対象、`signal`、タイマと I/O の通知先・対象、
  実体の `map`、メッセージで運ぶ資源) は、名指したプロセス (待機ならスレッドのプロセス) がその資源を
  保持しているときだけ受け付け、保持していなければ `Refused(NotHeld)` で何も変えない。Personality が
  ID を取り違えても、別のプロセスの資源には触れられない (権限は Personality と kome の二重に守る)。
  終了の通知と通信路の「読める」「書ける」は誰も保持しない状態で作られるので、待つプロセスへは
  Personality が `retain_object` で保持を渡す。保持の数は `object_holds`・`backing_holds` で読める。
  モデル: tla/ObjectLife.tla の `OnlyHoldersName`。検査: lint `holders-name`。
- **端の寿命**: 送る端と受ける端は別々に保持する。送る端が無くなると、受け手は残りを読み切った後に
  `Received::Ended` を受け取る。受ける端が無くなると、送信は `Sent::NoReceiver` になる。プロセスの
  終了は、そのプロセスが持つ端を全て外す。

決定的シミュレーションは、通信路の結果・中身・通知を、kome の型を使わない独立したモデル
(`kome-testkit` の `pipes`) と操作ごとに比べる。検査: lint `channel-model`。

## 入力と出力

- 状態は `Kernel` の値一つ。変更は `&mut Kernel` をとる操作だけが行う。操作は全て `Input` の
  変種としても表せる (`Kernel::apply`)。検査: lint `operations-covered`。
- `Effect` の取り出し (`poll_effect`、`Input::PollEffect`) も入力である。取り出すと `Effect` の席が
  空き、後の操作が受理されるかどうかが変わるので、記録・再生は取り出した位置も入力の列に持つ。
- 記録と再生は `kome-trace` が行う。`Recording` は空の状態から始め、適用した `Input` と返答を
  一行ずつ文章に残す。`replay` はその文章を先頭から適用し直し、返答か、操作の後の状態のあらまし
  (取り出していない `Effect` の数、貸せるスレッドの数、貸している実行権の数、時刻、生きている資源の数)
  が記録と違った最初の行で止まる。読み飛ばしも並べ替えもしない。入力の中の ID と実行権は、それを
  返した返答の順の番号で書くので、記録から ID や実行権を作り出すことは無い。この実行インスタンスが
  返していない ID を含む入力は、記録には残るが再生はそこで止まる。行ごとの照合値で、行の欠落・
  入れ替え・書き換えを見つける。記録できるのは `Recording::apply` を通した操作だけなので、
  記録を取るホストは状態を変える入口をそれ一つにする (写しからの復元で始めた状態は記録できない)。
  検査: lint `trace-complete`。
- 二つの実行の記録を人が見比べるときは `kome-trace-diff` が、照合値を外した内容を Myers の差分 (similar)
  で揃え、最初に分かれた行と、増えた・抜けた入力と返答を見せる。記録の形式を読み書きする `kome-trace`
  は kome だけに依存し、差分の計算はこの表示の道具だけが持つ。
- 状態の更新に入る情報は、操作の引数、ホストからの `Completion`、`Kernel::advance` に渡す
  仮想時刻だけである。大域状態と内部可変性を持たない。検査: lint `no-globals`。
- 期限の列は (時刻, 登録順) のヒープで、待機とタイマは列の中の自分の位置を覚える。出し入れは列の長さの
  対数の手数で済む。検査: lint `due-heap`、audit の位置の突き合わせ。
- 一度の `Kernel::advance` が列から取り出す期限の数には目安 (`Limits::advance_batch`) がある。目安に
  達したら、同じ時刻の期限を処理し終えたところで返り、進んだ時刻と、残りがあるか (`Advanced`) を返す。
  呼び出し側は残りがある間、同じ時刻で呼び直す。通知は間引かない。周期タイマの過ぎた周期は、他の期限より
  前に来る分を一度の取り出しでまとめて処理する: 起きる待機がある周期は一つずつ確定し、起きる待機の無い
  周期の後は残りの数を一度に足す (成立は数が 0 でないかだけで決まるので、結果は一周期ずつと同じ)。時刻を
  大きく進めても、仕事は進めた長さに比例しない。まとめ処理一回の手数は O(D + T log T) (D は期限の列の長さ、T は
  進めるタイマの数。進めるタイマが先頭の一つだけなら O(log D)) で、過ぎた周期の数にはよらないがタイマの数にはよる。
  目安は処理量の上限ではない: 同じ時刻の期限は分けず、まとめ処理は一回で行うので、一度の `advance` は目安を
  超えうる。どこで区切っても、起床の順序・結果・通知の数は同じである。
  検査: lint `advance-bounded`、`due-heap`。
- 外への働きかけは `Effect` として出す。受理した操作が出しうる `Effect` の席は受理の前に
  予約し、足りなければ受理の前に `Exhausted` を返す (台帳 FX-1)。実行中のスレッドへの中断の要求
  (`Effect::Interrupt`) の席は、スレッドを作るときに予約し、スレッドが終わるまで持つ。実行権の貸し出しは
  席を取らないので、資源を作って席が尽きても `grant` は失敗しない。実行が終われば、取り出されていない
  中断の要求はキューから外れ、席はスレッドの予約に戻る (レビュー e1a4c2c §2.5)。検査: lint
  `interrupt-seats`、`Kernel::audit`、Kani `interrupts_stay_within_the_promised_seats`。
- 資源の数が変わったときの待機の確定 (`Kernel::settle`) は、待機列を先頭から一度だけ走査する。成立した待機は
  確定して他の資源の待機列から外し、成立しない待機は登録順のまま前へ寄せ、走査の後で跡をまとめて閉じて、
  成立した数だけ固定を外す。成立しない「すべて」の待機が先頭に残っても、手数は待機列の長さに比例し、確保しない
  (レビュー 40582d5 §4)。検査: 試験 `a_satisfied_wait_leaves_every_queue_while_blocked_ones_keep_their_order`、
  測定「待機者 2048 本の前半が成立しないまま後半を通知一回で起こす」(命令の数の判定)、lint `hot-paths`、
  TLA+ `WaitRace` (Settle は残す待機を登録順のまま返す)。
- 同じ初期状態と同じ入力列からは、同じ返答、同じ `Effect` の列、同じ状態になる。走査は ID の
  スロット順か登録順で行う。検査: `kome-testkit` の `the_same_inputs_give_the_same_state_and_effects`。

## 単一 writer と実行権

一つの `Kernel` を更新する実行主体は一つである。ゲスト命令の実行とメモリアクセスは worker が
行い、kome はそのための実行権 (`RunPermit`) を貸す。

- 実行権は複製できず、kome の外では作れない。返すと値が消費される。検査: `sched.rs` の
  compile_fail 試験 (lint `compile-fail-kept` が数を保つ)。
- 返却を受理する前に拒否した実行権 (別の実行インスタンスのもの、古いもの) は消費せず、失敗の値
  (`NotRelinquished::Rejected`) に入れて返す。届け先を間違えても実行権は失われない。受理した後の
  内部の障害 (`NotRelinquished::Failed`) とは型で区別する。検査: lint `permit-returned`。
- 実行器の入口 (`start_run`、`finish_run`、`run_permit`) は、実行を始める前と終える前に、実行権が
  その `Kernel` の貸しているものかを確かめる (`Kernel::lent`)。違えば、実行器を動かさず、文脈にも触れずに、
  始める前なら実行権を (`NotStarted::Rejected`)、終える前なら始めた実行 (`StartedRun`、実行権と文脈の組) を
  失敗の値 (`NotFinished::Rejected`) に入れて返す。別の `Kernel` の実行権でゲストが一度でも動くことは無く、
  貸した `Kernel` へ返せる。検査: lint `executor-contract`、決定的シミュレーション。
- 実行を始めると、実行権と、その実行のために取り出した文脈は一つの値 (`StartedRun`) になる。作れるのは
  `start_run` だけで、`finish_run` も拒否の値もこの組のまま受け渡す。別々の実行の実行権と文脈を組み合わせて
  終えることも、終える前の拒否から実行権だけを取り出して文脈を失うこともできない。検査: `exec.rs` の
  compile_fail 試験、試験 `two_started_runs_finish_with_their_own_contexts`、lint `executor-contract`。
- 文脈を取り出すのは `start_run` だけで、置き場 (`Contexts`) の取り出しと戻しは外から呼べない。
  `start_run` は実行権を受け取るので、一回の実行で取り出すのは一度だけである。取り出しの記録は、実行の
  番号と、置き場が取り出すたびに発行する番号 (取り除いても戻さない。尽きたら何も変えずに
  `Exhausted(Identifiers)`) の組で、実行の途中で文脈を取り除いて置き直しても、前に取り出した文脈が
  置き直した文脈を上書きすることは無い。検査: `exec.rs` の compile_fail 試験、試験
  `a_context_removed_during_its_run_never_overwrites_the_one_put_in_its_place`、lint `executor-contract`。
- 置き場は作るときに `Kernel` の実行インスタンスに結びつく (`Contexts::new(&kernel)`)。写しから
  復元した `Kernel` はスレッドの ID も次の実行の番号も元と同じになりうるが、別の実行インスタンスの
  置き場では実行を始めも終えもせず、何も変えずに `Foreign` で拒んで実行権 (終えるときは実行) を返す。
  同じ実行インスタンスの別の置き場へ戻そうとした実行は、取り出しの記録が無いので `NoContext` で拒み、
  実行権を返す。検査: 試験 `contexts_of_a_restored_kernel_refuse_the_runs_of_the_original`、
  独立したモデルと比べる property test (`crates/kome-testkit/tests/contexts.rs`)、lint `executor-contract`。
- 実行権は、実行インスタンス、スレッド、プロセス、worker、実行の番号、アドレス空間の世代、
  実行してよい量を持つ。kome も貸し出しを記録し、返却のときに照合する (台帳 RUN-1)。
- 実行の番号 (`RunGen`) は、一つの `Kernel` の中でスレッドをまたいで一意である (貸すたびに通し番号を
  進める)。`Effect::Interrupt` はこの番号で一回の実行を名指しするので、worker ごとに一つの置き場しか
  持たないホストでも、別のスレッドの実行や同じスレッドの次の実行と取り違えない。検査: lint `run-identity`、
  決定的シミュレーション (参照ホストの置き場 `InterruptSlot` を通して、操作のたびに確かめる)。
- 実行量の単位は、ゲスト命令数のように最適化で変わらないものを実行器が選ぶ。

### 実行器の契約

実行器 (インタプリタ、JIT、ネイティブ実行) と kome の境界は `exec.rs` の `Executor` である。
実行器は、実行権を借りている間だけ実行し、区切りごとに実行量と中断の要求を確かめ、実行権が持つ
アドレス空間の世代で検証したマッピングだけを使う。止まった理由は実行権と一緒に返す。

| 実行器が止まった理由 | 実行権の返し方 | kome が確かめること | スレッドの行き先 |
| --- | --- | --- | --- |
| 貸した実行量を使い切った | `Stop::BudgetExhausted` | 実行した量が貸した量以上 | 実行待ちの末尾 |
| ゲストが実行を譲った | `Stop::Yielded` | なし | 実行待ちの末尾 |
| 中断の要求に応じた | `Stop::Interrupted` | その実行に中断を要求済み | 実行待ち (停止要求があれば貸さない) |
| API 呼び出し、停止命令、メモリ以外の例外 | `Stop::Trap` | なし | サービス中。Personality が処理して `continue_thread`、`wait`、`terminate_thread` などを呼ぶ |
| メモリアクセスの失敗 | `Stop::Fault` | なし | サービス中。Personality が配送を決める |
| ゲストがスレッドの終了まで実行した | `Stop::Exited` | なし | その終了コードで終了 |

状況と合わない理由は、状態を変えずに拒否し、実行権を返す (`NotRelinquished::Rejected`)。実行中に
受けた終了要求は、どの理由よりも先に効く。受理するかどうかと行き先は、理由・要求の有無・実行量の
全ての値について Kani が示す (`a_stop_reason_is_accepted_only_when_it_fits`)。`finish_run` は拒否された
実行権を `Stop::Trap` で返し直し、元の失敗を返す。スレッドは普通サービス中になるが、終了要求が保留されて
いれば終了し、そのときは正しく終えた実行と同じくスレッドの文脈を取り除く (`hand_back`。全ての理由と要求の
組を `after_any_finished_or_refused_run_a_context_remains_exactly_while_its_thread_lives` が数え上げる)。

**文脈の保存と復元**: 止まったとき、続きの実行に要るものは全て文脈 (`Executor::Context`) にあり、
実行器の中にも worker の中にも残らない。文脈は `Contexts` が持ち、実行の間だけ取り出す。取り出した
文脈 (`Loaded`) は複製できないので、二つの worker が同じスレッドの文脈を同時に持つことは無い。
これにより、worker の数とスレッドの数は独立である。

| 実行の形 | worker | 使うもの |
| --- | --- | --- |
| スレッドごとにホストのスレッド | スレッドの数だけ | worker が自分で文脈を持ち、実行権と止まった理由を単一 writer へ送る |
| 少ない worker で多くのスレッド | `Limits::workers` | `run_once` (借りる、載せる、実行する、降ろす、返す) を worker ごとに繰り返す |
| worker が一つ | 1 | `run_once` を繰り返す |
| 順序をホストが決める (再現、探索) | 任意 | `ready_thread` で候補を数え、`grant_thread` で名指しして貸し、`run_permit` で実行する |

**貸す順序**: `grant` は、貸せるスレッドのうち優先度 (`Priority`) が最も高いものの中で、最も先に
実行待ちになったものへ貸す。kome が持つのはこの固定の順序だけである。優先度をいつ上げ下げするか、
実行中のスレッドをいつ譲らせるか (`preempt_thread`) は Personality が決める。kome は、優先度の
高いスレッドが実行待ちになっても、実行中のスレッドを自分では止めない。決定的シミュレーションは、
貸したスレッドが自分の記録 (優先度と、貸せる状態になった順) の中で最も先であることを、貸し出しの
たびに確かめる。検査: lint `executor-contract`。

貸せるスレッドは、この順序のヒープ (`runq.rs`) に置く。`grant` は先頭を貸すだけで、手数は
貸せるスレッドの数の対数で済む。各スレッドが列の中の自分の位置を持つので、名指しの貸し出し
(`grant_thread`)、停止要求、終了、優先度の変更も列を探さない。古い世代の実行が残るプロセスの
スレッドは列から外しておき、残りが無くなった時に元の順番のまま戻す (この時だけ、そのプロセスの
スレッドの数に比例する)。検査: lint `run-queue-kept`、台帳 RUN-2。

実行中のスレッドへの終了要求は、そのスレッドが実行権を返したときに確定する。

### 参照ホスト (`kome-host-std`)

一つの書き手を、実スレッドの worker でどう守るかの見本である。状態 (`Kernel`、文脈の置き場、
Personality) を一つの錠の中に置き、worker は次の順で動く。

1. 錠を取り、頼まれた仕事を処理し、待っている者を起こし、`grant` で実行権を借り、`start_run` で文脈を取り出す。
2. 錠を放し、ゲストを実行する。並行に進むのはここだけである。
3. 錠を取り、`finish_run` で文脈を戻して実行権を返し、Personality に続きを任せ、1 へ戻る。

頼まれた仕事を処理する場所と、待っている者を起こす場所は、worker の一周に一つずつしか無い (1 の中)。
起こすのは、実行権を返した後、頼まれた仕事があった後、実行権を借りた後である。

頼まれた仕事を処理するとき、まず時計の時刻まで `advance` を呼ぶ。時刻が進まなくても (時計と kome の時刻が
同じでも) 呼ぶ。`Advanced::more` が真なら、そこで一度の処理 (`settle`) を終え、待っている者を起こし、錠を譲って
(`hand_over`。待っていた入口が錠を取るまで取り直さない) から、同じ時刻で続ける。`more` が偽なら、頼まれた仕事を
処理し、仕事を処理した周は `advance` からもう一度回る (仕事の処理が今の時刻へ期限を足しうるため)。

`Limits::advance_batch` は期限の処理を区切る目安であって、処理量や錠を持つ時間の上限ではない。一度の `settle` の
処理量は、同じ時刻に並ぶ期限 (kome は分けない)、周期タイマのまとめ処理 (一回で O(D + T log T))、頼まれた仕事が
足す期限と仕事によって目安を超えうる (試験 `one_settle_fires_every_deadline_of_one_instant_past_the_batch`、
`effects_that_set_deadlines_keep_one_settle_going_past_the_batch`)。Personality の処理の時間を含め、錠を持つ時間の
上限は保証しない。厳密な上限が要るなら、期限と仕事に共通の予算と、どこから続けるかの定義が要り、それでも
callback の時間は別の契約になる (レビュー 3c0c986 §1)。

錠の中の状態は、二つの時点で違う。途中の状態に触れられるのは期限を処理する本人だけで、それを型で守る。

- 処理を終えて戻る時点 (`Host::catch_up` が追いついた錠 `Caught` を返す時点。最後の `settle` の `more` が偽): 今の
  時刻までの期限は残っていない (`more` が偽なので)。今の時刻に設定したタイマも処理し終えている。入口の `act`・`done`、
  Personality の呼び口、worker が実行権を受け取る `grant` は、この時点の状態にだけ触れる。Shuttle の筋書き (今の時刻に
  タイマを設定する台本を含む) は、錠を取ったときに `more` が偽で期限が残っていないことを毎回確かめる。
- 続けるために錠を譲る途中 (`more` が真で `hand_over` した間): 錠の中は、今の時刻までの期限の一部だけを処理した
  状態である (`more` が真なので期限が残っている)。この間に錠を取った別の入口と worker も、状態に触れる前に
  `catch_up` で続きの期限を自分で処理し終えるので、途中の状態を読む者も書き換える者もいない (試験
  `an_entry_between_batches_acts_only_after_every_due_deadline`: 三つの期限の一つ目だけを処理した所で別の入口が
  錠を取り、その `act` は三つとも処理した状態を見る)。以前は、入った入口が途中の状態でシグナルなどを入れ、既に
  過ぎた期限より先に通知が入った (sake のレビュー ada52fb7 §1 P1 と同じ形の競合)。

型での守り方 (`crates/kome-host-std/src/caught.rs`): 錠の中身 `Behind` は状態と時刻を進める権利 (`kome::Timekeeper`)
を非公開の欄に持ち、状態への書き換えられる参照 (`&mut State`) は `Caught` だけが渡す。`Caught` の欄も非公開で、作るのは
`catch_up` が `more` の偽を見た一か所だけである (規則 host-turns)。`Timekeeper` は `Behind` の中にしか無いので、
`State` を借りた入口の `act` と Personality は時刻を進められない (kome の `Kernel::advance` は権利の持ち主だけが呼べる。
`docs/compile-fail.tsv`)。追いつく前の錠で行えるのは、段階を閉じる・失敗に確定する、眠る者と待つ者を数える、
起こす理由を読む、戻ってきた実行の実行権を返す (止まった理由は kome が確かめ、Personality は呼ばない) ことだけである。

貸せるスレッドが無ければ、錠を放すのと待ち始めるのを一つの操作で行い、最も近い期限 (`next_deadline`)
が来るか、起こされるまで眠る。眠っている worker と、状態の変化を待つ者 (`wait_until`) は錠の中で数え、
状態を変えた者は、起きる理由のある相手がいるときだけ起こす (全員が実行中なら何も呼ばない)。
worker を起こす理由は、閉じた、貸せるスレッドがあるかもしれない、待つべき期限が変わった、の三つである。実行中の worker への中断 (`Effect::Interrupt`) は、実行の番号を名指しした求めとして
錠の外から読める場所 (`InterruptSlot`) に置くので、実行器は錠を取らずに止まれる。実行の番号は `Kernel` の
中でスレッドをまたいで一意なので、前の実行への求めが、同じ worker が次に実行する別のスレッドを止めることは無い。

仕事が全て終わったこと (`Personality::finished`) は、頼まれた仕事を処理した直後に見つかる。worker は
眠る前に閉じたかを確かめ直すので、最初から終わっているホストでも、起こす者のいない眠りには入らない。

外のコード (`with` に渡した関数、`wait_until` の条件、Personality、実行器) が panic で巻き戻しても、
既に眠っている者を残さない。外のコードを動かす入口 (`with`、`wait_until`、`work`) は錠を取る前に
巻き戻しの見張り (`WakeOnUnwind`) を置き、巻き戻すときは、錠が壊れていなければホストを閉じ、眠っている
worker と待っている者を全て起こす。錠の中の panic では錠が壊れ、起きた者はそれぞれ `Poisoned` で戻る。
錠の外 (実行器) の panic は `work` が捕まえる。実行権と文脈は巻き戻しで失われたものとして捨て、実行は
`Kernel::abandon_run(worker, 実行の番号)` で kome から取り戻し (スレッドはサービス中か、終了の要求があれば
終了。worker の席と中断の要求も外れる)、同じ錠の中で段階を `Failed(ExecutorPanicked)` に確定して返す。
取り戻さなければ、スレッドは実行中のまま、worker も空かないまま残る (レビュー e1a4c2c §2.1)。取り戻してよいのは、
実行器が二度と動かないと分かったとき (ここでは panic を捕まえた後) だけである。kome は実行器が止まったかを
確かめられず、古い世代の最後の実行を取り戻すと保留していた実体を手放すので、動いている実行器の実行を取り戻すと
使用中の実体を回収しうる (レビュー 38ccff8 §A1。`abandon_run` の契約の「前」)。`close` も、錠を取れなくても
全員を起こしてから `Poisoned` を返す。壊れた状態の処理を続けることはしない。Loom と Shuttle は錠の壊れを
扱わないので、これは実スレッドの試験が、待つ者が条件変数で眠ったことを錠で確かめてから、五つの panic の
場所ごとに確かめる (`a_panic_wakes_those_already_asleep_in_every_entry`、
`closing_a_poisoned_host_still_wakes_those_already_asleep`)。検査: lint `host-single-writer`。

ホストの段階 (`Phase`) は `Open`、`Closing`、`Failed` の三つで、`Open` から先へだけ進む。`Closing`
(`close`、`Personality::finished`) では新しい実行を始めないが、進行中の実行の返却と頼まれた
仕事は Personality に任せる (`close` の後に `with` で `preempt_thread` を呼べば、その割り込みも届く)。
`Failed` は kome か Personality が失敗したとき、または実行器が panic したときで、最初の失敗を持つ。Personality の契約は途中まで状態を変えて
から失敗することを認めているので、`Failed` の後は Personality を一度も呼ばない (レビュー d39ef85 §1.1)。

- 失敗は、失敗を見つけたのと同じ錠の中で確定する。`settle` は失敗を返す前に、worker の一周は錠の中で得た
  結果を `State::checked` に通してから、`Failed` にする。確定と、ほかの worker が次に Personality を呼ぶかの
  判断が同じ錠で順序づくので、間に別の worker が入る隙間が無い。
- Personality の呼び口は `Live` だけで、`Live` は `Failed` のホストでは作れない (`State::live` が `None`)。
- `Failed` の後もホストの内側の後始末は続ける。戻ってきた実行は文脈を戻して実行権を返し (`stopped` は
  呼ばない)、`Effect::Interrupt` は実行中の worker に届け、`Effect::ThreadExited` のスレッドの文脈を捨てる。
  時計は進めない。
- それ以外の頼まれた仕事 (I/O の開始と取り消し、実体や資源の回収、待機の結果、終了の知らせ) は、誰にも
  処理されないまま出た順に `State::unhandled` に残る。外の I/O を始めた者や実体の中身を持つ者 (ホストの
  持ち主) が `Host::take_unhandled` で取り出して、自分の資源を片付ける。`Host::take_unhandled` は同じ錠の中で
  先に頼まれた仕事を処理してから取り出す (`with` の中の取り出しは、`with` の後の処理より前なので、失敗の直後は
  空になっていた。レビュー 40582d5 §5)。取り出せるのはその時点で出ている仕事までで、後で戻る worker や I/O の
  仕事は次の呼び出しで取り出す。
- 時計 (`Clock`) は一つのホストが持ち、複製できない。手で進める時計を二つのホストで共有すると、片方の
  `advance_clock` がもう片方の眠る worker を起こさない (レビュー 40582d5 §3)。同じホストを複数の所から使う
  ときはホストを複製する。

失敗した Personality を呼び直さないことは、実スレッドの試験 (眠っていた worker の起床、`with` の後、
失敗する前から実行中だった worker の返却、`stopped` の失敗)、Loom (worker 二つ、全ての進み方)、Shuttle
(worker 3 個、種から決まる回で失敗、2 万通り) が確かめる。失敗を錠を放した後に確定する誤り
(`--cfg host_fail_late`) が Loom と Shuttle で見つかることも、それぞれのスクリプトが確かめる。
検査: lint `host-failed-final`。

この順序が通知を取りこぼさず、どのスレッドも決まった回数だけ実行して終了することは、Loom が
スレッドの進み方を試して確かめる (`scripts/ci/loom.sh`)。試す範囲は次のとおり。

| 筋書き | 試す進み方 |
| --- | --- |
| worker 一つ、スレッド一本 (一度譲ってから終了)、終了を待つ者 | 全て |
| worker 二つ、スレッド一本 (一度譲ってから終了)、終了を待つ者 | 自分からは止まらない場所での切り替えが 7 回まで |
| worker 二つ、スレッド二本 (すぐ終了)、終了を待つ者 | 同じく 7 回まで |
| worker 一つ、止めてあるスレッド一本を外から再開する、終了を待つ者 | 全て |
| worker 二つ、仕事が最初から終わっているホスト、誰も閉じない | 全て |
| worker 一つ、スレッド二本を続けて実行する。一本目に中断を求め、二本目が自分への求めまで止まらない | 全て |
| worker 二つ、スレッド二本 (すぐ終了)、先に戻った方の `stopped` が失敗する。失敗した Personality を呼び直さない | 切り替えが 3 回まで |
| worker 二つ、スレッド二本 (すぐ終了)、一方の実行器は必ず panic する。実行を取り戻し、貸した実行権が全て返る | 切り替えが 3 回まで |

Loom が見るのは錠と通知の順序で、時刻は進めない (期限で起きる経路は実スレッドの試験が見る)。
通知を一つ抜いた変種 (`--cfg loom_broken`) が行き詰まりとして見つかることも、panic した実行を取り戻さない
変種 (`--cfg host_keep_lost_run`) が戻らない実行権として見つかることも、同じスクリプトが確かめる。
検査: lint `lost-runs`。

ホストの入口は、ホストの状態と関係の無い誤りを、閉じずに拒む。worker の席の数は `Kernel` の上限
(`Limits::workers`) から取り、別に渡す入口は無い (`Host::new(kernel, personality, clock)`)。上限以上の番号は
`NoWorker`。同じ番号の worker が既に `work` の中にいれば、二人目は `WorkerBusy` で戻る (席は `work` から戻る
ときに、panic で巻き戻しても空く)。文脈を置く `Contexts::insert` は `Kernel` を受け取り、置き場と別の実行
インスタンスなら `Foreign`、生きていないスレッドなら `Stale` で、何も置かない。終わったスレッドの文脈が
同じ席に残っていれば、次のスレッドに席を譲り、残っていた文脈を返す (レビュー e1a4c2c §2.2-2.4)。
検査: lint `host-entries`。
眠る者を数え忘れる、起こす理由を一つ落とす、といった誤りも、この筋書きで行き詰まりになる。
検査: lint `host-single-writer`。

### 並列実行の決定的シミュレーション

Loom が全ての進み方を試せるのは、小さな筋書きだけである。大きな筋書きは、Shuttle が種から決まる
進み方で数多く試す (`scripts/ci/shuttle.sh`、`crates/kome-host-std/tests/shuttle.rs`)。同期の部品は、
Loom と同じ場所 (`crates/kome-host-std/src/sync.rs`) で Shuttle のものに差し替える。

| | Loom | Shuttle |
| --- | --- | --- |
| 筋書き | worker 2 個まで、スレッド 2 本まで | worker 3 個、スレッド 5 本、時刻、外からの操作 |
| 進み方 | 全て (または切り替え 7 回まで) | 種から決まる 5 万通り |
| 落ちた回 | Loom が進み方を出す | 落ちた回の種から、その回だけをたどり直す (`KOME_SHUTTLE_SEED`) |

筋書きは、スレッドごとの台本 (譲る、実行量を使い切る、中断されるまで実行し続ける、眠る、門で待つ、
門を開ける) と、外からの操作 (止めて再開する、譲らせる、待機を中断する、終了させる、門を開ける) を、
進み方と同じ種から作る。時刻は仮想で、期限を待つ者がいる間だけ、別のスレッドが期限までのどこかへ進める。
誰もホストを閉じない。仕事が終わったことは Personality が答え、worker は自分で戻る。

どの進み方でも確かめること:

- 行き詰まらない (起こし忘れは、Shuttle が行き詰まりとして見つける)。
- 全てのスレッドが終了する。外から終了させなかったスレッドは、台本の長さちょうどの回数だけ実行して
  終了する (一歩も飛ばさず、繰り返さない)。
- 誰も求めていない実行が、中断で止まらない (Kernel が拒否し、worker が失敗で戻る)。
- 終わった後に、文脈が残らず、実行中と実行待ちが無く、`Kernel::audit` を通る。
- 同じ種の二度の実行で、錠の中で起きたことの記録が一字も違わない。種を変えれば記録も変わる。
- 5 万通りの全体で、確かめたい出来事 (待機が期限で終わる、合図で終わる、すぐ成立する、実行中の
  スレッドを外から終了させる、ほか) を全て通る。

知らせを抜いた変種 (`--cfg loom_broken`) が行き詰まりとして見つかること、その回の種からもう一度
同じ行き詰まりになることも、同じスクリプトが確かめる。

Shuttle の `wait_timeout` は時間では起きない。眠っている worker が期限で起きる経路と、ほかの worker が
作った期限で起こされる経路は、実スレッドの試験 (`tests/host.rs`) が見る。ホストを手で壊した 18 通り
(数え忘れ、起こす理由の欠け、中断の求めの取り違え、文脈の捨て忘れ、ほか) のそれぞれを、Shuttle、
実スレッドの試験、Loom のどれかが見つけることを確かめてある。

## 写しと復元

`Kernel` は複製できない。同じ実行インスタンスの状態が二つあると、一つの実行権や完了通知を
両方が受け取れてしまうからである。

- `Kernel::snapshot` は写しを作る。写しは比べることと復元することだけができる。
- `Snapshot::restore` は、写しを別の実行インスタンスの状態として復元する。写しと同じ識別、
  写しの祖先 (復元元をさかのぼった実行インスタンス) の識別、実行権を貸したままの写し、応答待ちの
  I/O がある写しは拒否する。復元前の実行権と完了通知は、復元した状態では `Foreign` になる。
  取り出されていない `Effect` は復元した状態に残り、復元先のホストが取り出す。
- 実行権を貸している状態、応答待ちの I/O がある状態の写しは復元できず、比べることにだけ使える。
  応答待ちの I/O を持ったまま別の `Kernel` へ移るには、保存と読み込みを使う (下)。
- 型つき ID は発行元の実行インスタンスを持つ。表のスロットも、いまの資源の発行元を持つ。
  公開の操作は ID を引くときに発行元を照合し、別の `Kernel` が発行した ID を、状態を変えずに
  `Foreign` で拒否する (スロットと世代がたまたま一致しても、別の資源を操作しない)。
- 復元した状態は、写しの時点までに発行された ID をそのまま引き継ぐ (Personality の表を
  書き換えなくてよい)。復元の後に作る資源の ID は、復元先を発行元に持つ。写しの後に復元元が
  発行した ID は、復元先では資源を指さない (発行元は祖先なので `Stale`)。
- 見分けられるのは、実行インスタンスの識別が一意な場合である。同じ識別を二つの `Kernel` に
  与えないことは、実行統括 (kome の外) が守る。

検査: `tests.rs` の `a_snapshot_is_restored_only_as_another_instance_with_nothing_lent`、
`kernel.rs` の compile_fail 試験、決定的シミュレーションの復元への乗り換え、
lint `stale-at-lookup` (ID を引く一か所だけが古い ID と別インスタンスの ID を分ける)、
lint `foreign-ids-tested` (ID を受け取る全ての引数に、別インスタンスの ID を渡す試験がある)。

## 保存と読み込み

`Kernel::save` は状態をバイト列にし、`Kernel::load` は別の実行インスタンスの `Kernel` にする。形式と、
欄を増やす手順は `docs/save.md` にある。

- 保存できないのは、実行権を貸している間だけである。応答待ちの I/O は保存に入る。読み込んだ直後は
  それを実行しているホストがいないので、ホストは `Kernel::unanswered_ios` が挙げるものを、もう一度
  開始するか、失敗か取消として完了させる。
- 書くのは、他から数え直せない値だけである。参照の数、バイト数の合計、`Effect` の予約、ヒープの中の
  位置は、監査と同じ数え方で入れ直す (`Kernel::recount`)。その後で全体を監査し、不変条件を満たさない
  保存は `Inconsistent` で拒む。
- 実行インスタンスの扱いは写しからの復元と同じである。保存した側と祖先の識別は使えず、保存までに
  発行された ID は使え、前の実行権と完了通知は `Foreign` になる。

検査: 全ての TLA+ モデルの全ての状態を保存して読み込み、欄ごとに比べる (`conform.rs` の
`survives_a_save`)。決定的シミュレーションは、読み込んだ状態へ乗り換えて動かし続ける。形式の
互換は `tests.rs` の `saves_of_every_released_format_still_load`、壊れた保存は
`a_damaged_save_is_refused_or_loads_a_consistent_state` が見る。

## 規則と検査の対応

| 規則 | 検査 |
| --- | --- |
| kome が OS・ホストへ依存しない | lint `no-deps`、`no-std`、`host-vocabulary`、OS の無いターゲットのビルド |
| 混同してはいけない値を別の型にする | 型 (`GuestAddr`、`BackingOffset`、`Id<K>`)、compile_fail 試験 |
| 状態管理へ `unsafe` が広がらない | `unsafe_code = "forbid"` (lint `required-lints`) |
| 状態の追加を既存の処理が見落とさない | lint `no-catch-all` |
| 新しい遷移の検証が抜けない | lint `ledger`、`operations-covered`、`tla-listed`、`tla-conform` |
| 走らなかった試験が合格に混ざらない | `scripts/ci/test.sh` の照合、lint `no-skipped-tests` |
| 確保しないと約束した操作が確保しない | `checks/noalloc` (`docs/memory.md`) |
| 確保の失敗は `Exhausted(HostMemory)` を返して何も変えない | `checks/noalloc/tests/failing.rs` (`docs/memory.md`)、lint `alloc-failure-sweep` |
| 割り当てと上限が効く (保持の種類数に運んでいる資源を数える、状態全体の量が上限以下) | 決定的シミュレーションが操作のたびにモデルから数えて確かめる (`check_bounds`)、lint `sim-bounds` |
| 大きさに比例して遅くなる退行を見つける | 上限の近くまで使ったときの測定 (`docs/bench.md`)、lint `bench-at-scale` |
| 値の範囲で決まる性質を全ての値について確かめる | Flux の篩型 (`docs/flux.md`)、lint `refinements-kept` |
| 長さに上限の無い表についての性質を証明する | Verus (`docs/verus.md`)、lint `verus-kept` |
| 操作の列の長さに上限の無い性質を証明し、モデルを実装と比べる | Lean (`docs/lean.md`、`docs/lean.tsv`)、lint `lean-kept` |
| 実スレッドのホストが一つの書き手を守る | Loom (`scripts/ci/loom.sh`)、Shuttle (`scripts/ci/shuttle.sh`)、lint `host-single-writer` |
| どの行も、試験か検証のどれかが確かめている | `scripts/ci/cover.sh` (`docs/coverage.md`)、lint `lines-covered` |
| 同じコードを二度書かない | lint `dup` (関数、表、続いた文、文字列、スクリプトと CI の行。意図した写しは `docs/dup-known.tsv` に理由つきで載せる。候補は `cargo run -q -p kome-lint -- dup`) |
| その場で検査を黙らせない | lint `no-local-allow`、`escape-comments`、`ci-required` |
