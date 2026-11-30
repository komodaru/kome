---------------------------- MODULE ChannelWait ----------------------------
(* 通信路の二つの通知 (読める・書ける) を待つ待機。

   容量 Cap のストリーム一つ。送信は 1 か 2 バイトを入るだけ入れ、受信は 1 か 2 バイトを取る。
   読める通知は中身があるとき、書ける通知は空きがあるときに 1 で、待機は消費しない
   (SignalMode::Keep と同じ)。スレッド二つが、二つの通知の列を「どれか一つ」か「すべて」で待つ。
   中身の一つの変化で二つの通知が同時に変わることがある (空から満杯へ、満杯から空へ)。

   端は送る端と受ける端が一つずつで、どちらもどの順でも閉じる。読める通知は「中身がある、または
   送る端が無い」、書ける通知は「空きがある、または受ける端が無い」とき 1 である。受ける端を
   閉じると中身は捨てる。両端が無くなると通信路は回収されるが、二つの通知はスレッドの側が
   保持しているので通信路より長く残り、待機の対象であり続ける。通信路の寿命と通知の寿命は別の
   ものとして持つ。

   モデルの変数と実装の対応 (scripts/ci/tla.sh が、状態と遷移の全体を実際の Kernel の動きと
   突き合わせる。docs/tla-conformance.md):
     queued    通信路の中身のバイト数 (channel_queued。回収した後は 0)
     senders   送る端の保持の数 (回収した後は 0)
     receivers 受ける端の保持の数 (回収した後は 0)
     readable  読める通知の数 (signal_count)
     writable  書ける通知の数 (signal_count)
     phase     スレッドが待機中か (Thread::run が Blocked なら "waiting")
     want      スレッドが最後に始めた待機 <<対象の列, 条件>> (履歴)
     result    最後に確定した結果 (WaitStart::Done か Effect::WaitDone)。待機中は "none" (履歴)
     seen      結果が確定した操作の後の <<読める, 書ける>> (履歴)

   確かめる性質:
     LevelsMatch   二つの通知は、操作が済むたびに中身と残った端に合っている。最後の端を閉じて
                   通信路を回収した後も、残った通知は終端の状態 (どちらも 1) を表す (台帳 IPC-1)。
     Truthful      確定した結果は、その操作の後の通知で成り立っている。どの時点でも成り立って
                   いない「すべて」は確定しない (台帳 WAIT-1)。
     NoLostWake    中身と端から決まる本当の通知で成立している待機は、待ち続けない (台帳 WAIT-2)。

   定数は、守るべき規則を一つずつ外した変種を作る。変種では反例が出なければならない
   (scripts/ci/tla.sh)。 *)
EXTENDS Naturals, Sequences

CONSTANTS
    t1, t2,
    Cap,          \* 通信路の容量 (バイト)
    SplitLevels,  \* TRUE: 読める通知を書いた所で待機を判定し、書ける通知はその後で書く (誤り)
    NoSettle,     \* TRUE: 通知が変わっても、待機を判定し直さない (誤り)
    KeepWritable, \* TRUE: 書ける通知を、中身が変わっても書き直さない (誤り)
    SkipLastSync  \* TRUE: 最後の端を閉じたときは、通知を書き直さずに通信路を回収する (誤り)

Threads == {t1, t2}
Orders == {<<"r">>, <<"w">>, <<"r", "w">>, <<"w", "r">>}
Modes == {"Any", "All"}
None == <<<<>>, "Any">>
Results == {"none", "s0", "s1", "all"}

VARIABLES
    queued,    \* 中身のバイト数
    senders,   \* 送る端の保持の数
    receivers, \* 受ける端の保持の数
    readable,  \* 読める通知の数
    writable,  \* 書ける通知の数
    phase,     \* スレッド: "idle" / "waiting"
    want,      \* スレッドが最後に始めた待機 <<対象の列, 条件>>
    result,    \* 最後に確定した結果
    seen       \* 結果が確定した操作の後の <<読める, 書ける>>

vars == <<queued, senders, receivers, readable, writable, phase, want, result, seen>>

Levels(q, s, r) == <<IF q > 0 \/ s = 0 THEN 1 ELSE 0, IF q < Cap \/ r = 0 THEN 1 ELSE 0>>
Level(lv, end) == IF end = "r" THEN lv[1] ELSE lv[2]
Now == <<readable, writable>>

\* 通知 lv のもとでの待機 w の結果。成立していなければ "blocked"。
Decide(lv, w) ==
    IF w[2] = "All"
    THEN IF \A i \in 1..Len(w[1]) : Level(lv, w[1][i]) = 1 THEN "all" ELSE "blocked"
    ELSE IF Level(lv, w[1][1]) = 1 THEN "s0"
         ELSE IF Len(w[1]) = 2 /\ Level(lv, w[1][2]) = 1 THEN "s1" ELSE "blocked"

TypeOK ==
    /\ queued \in 0..Cap
    /\ senders \in 0..1 /\ receivers \in 0..1
    /\ receivers = 0 => queued = 0
    /\ readable \in 0..1 /\ writable \in 0..1
    /\ phase \in [Threads -> {"idle", "waiting"}]
    /\ want \in [Threads -> (Orders \X Modes) \cup {None}]
    /\ result \in [Threads -> Results]

Init ==
    /\ queued = 0 /\ senders = 1 /\ receivers = 1 /\ readable = 0 /\ writable = 1
    /\ phase = [t \in Threads |-> "idle"] /\ want = [t \in Threads |-> None]
    /\ result = [t \in Threads |-> "none"] /\ seen = [t \in Threads |-> <<>>]

Wait(t, w) ==
    /\ phase[t] = "idle"
    /\ want' = [want EXCEPT ![t] = w]
    /\ LET d == Decide(Now, w)
       IN IF d = "blocked"
          THEN /\ phase' = [phase EXCEPT ![t] = "waiting"]
               /\ result' = [result EXCEPT ![t] = "none"]
               /\ seen' = [seen EXCEPT ![t] = <<>>]
          ELSE /\ result' = [result EXCEPT ![t] = d]
               /\ seen' = [seen EXCEPT ![t] = Now]
               /\ UNCHANGED phase
    /\ UNCHANGED <<queued, senders, receivers, readable, writable>>

\* 待機中のスレッドを、通知 lv で判定する。成立したものは結果を確定し、seen には操作の後の通知 fin を残す。
Woken(ph, lv) == {t \in Threads : ph[t] = "waiting" /\ Decide(lv, want[t]) # "blocked"}

\* 中身が q に、端の保持が s と r になった。正しくは二つの通知を書いてから判定する。SplitLevels では、
\* 新しい「読める」と古い「書ける」で一度判定してから、両方新しい値で判定する。SkipLastSync では、
\* 両端が無くなったとき通知を書き直さず、待機も判定しない。
Change(q, s, r) ==
    LET skip == SkipLastSync /\ s = 0 /\ r = 0
        fin == IF skip THEN Now ELSE Levels(q, s, r)
        mid == <<fin[1], writable>>
        early == IF SplitLevels THEN Woken(phase, mid) ELSE {}
        late == IF NoSettle THEN {} ELSE Woken([t \in Threads |-> IF t \in early THEN "idle" ELSE phase[t]], fin)
        woke == early \cup late
        how(t) == IF t \in early THEN Decide(mid, want[t]) ELSE Decide(fin, want[t])
    IN /\ queued' = q /\ senders' = s /\ receivers' = r
       /\ readable' = fin[1] /\ writable' = IF KeepWritable THEN writable ELSE fin[2]
       /\ phase' = [t \in Threads |-> IF t \in woke THEN "idle" ELSE phase[t]]
       /\ result' = [t \in Threads |-> IF t \in woke THEN how(t) ELSE result[t]]
       /\ seen' = [t \in Threads |-> IF t \in woke THEN fin ELSE seen[t]]
       /\ UNCHANGED want

Min(a, b) == IF a < b THEN a ELSE b

Send(n) == senders = 1 /\ receivers = 1 /\ queued < Cap /\ Change(Min(Cap, queued + n), senders, receivers)

Receive(n) == receivers = 1 /\ queued > 0 /\ Change(queued - Min(n, queued), senders, receivers)

\* 送る端を閉じる。中身は残り、受け手は読み切ってから終わりを知る。
CloseSend == senders = 1 /\ Change(queued, 0, receivers)

\* 受ける端を閉じる。受け取る者のいない中身は捨てる。
CloseReceive == receivers = 1 /\ Change(0, senders, 0)

Next ==
    \/ \E t \in Threads, w \in Orders \X Modes : Wait(t, w)
    \/ \E n \in 1..2 : Send(n) \/ Receive(n)
    \/ CloseSend \/ CloseReceive

Spec == Init /\ [][Next]_vars

\* ---- 性質 ----
LevelsMatch == Now = Levels(queued, senders, receivers)

Truthful == \A t \in Threads : result[t] # "none" => Decide(seen[t], want[t]) = result[t]

NoLostWake == \A t \in Threads : phase[t] = "waiting" => Decide(Levels(queued, senders, receivers), want[t]) = "blocked"

\* ---- 到達の確認 (破られることを確かめる) ----
\* 二つの通知が同時に変わる操作で、「すべて」の待機が成立する所へ届く。
ReachAllWoken == ~\E t \in Threads : result[t] = "all" /\ want[t][2] = "All" /\ seen[t] = <<1, 1>> /\ queued = 1
\* 二つの通知が同時に変わる (空から満杯) 間も、両方を待つ待機が待ち続ける所へ届く。
ReachBothFlip == ~\E t \in Threads : phase[t] = "waiting" /\ want[t] = <<<<"r", "w">>, "All">> /\ queued = Cap
\* 両端を閉じて通信路を回収した後に、両方を待つ待機が成立している所へ届く。
ReachLastClose == ~\E t \in Threads :
    senders = 0 /\ receivers = 0 /\ want[t] = <<<<"r", "w">>, "All">> /\ result[t] = "all"
=============================================================================
