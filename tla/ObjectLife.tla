---------------------------- MODULE ObjectLife ----------------------------
(* 一つの資源の寿命: プロセスの保持、kome 自身の固定 (待機、I/O 要求)、破棄。

   プロセス P が資源を作って保持する。別のプロセス Q も保持でき、Q のスレッドは資源を待ち、
   Q の I/O 要求は資源を通知先にする。資源を名指す操作 (待機、通知、I/O の通知先) は、名指した
   プロセスが資源を保持しているときだけ受け付ける (Refused(NotHeld))。待機と I/O 要求は、続いている間、資源を固定する。
   資源は、保持も固定も無くなったときに、ちょうど一度だけ破棄される。プロセスが終了すると、
   その保持、待機、I/O 要求は全て無くなる。

   モデルの変数と実装の対応 (scripts/ci/tla.sh が、状態と遷移の全体を実際の Kernel の動きと
   突き合わせる。docs/tla-conformance.md):
     holds     プロセスが持つ保持の数 (Process::objects)
     alive     プロセスが表にあるか
     waiting   Q のスレッドが資源を待っているか (Thread::run が Blocked)
     io        Q の I/O 要求があるか
     count     資源の数 (Object::count)
     handles   資源が数えている保持の数 (Object::handles)
     pins      資源が数えている固定の数 (Object::pins)
     object    資源が表にあるか (破棄したら Gone)
     reclaims  破棄を通知した回数 (Effect::ObjectReclaimed)
     trespass  保持していないプロセスが資源を名指す操作を受け付けたことがあるか (実装では常に FALSE)

   確かめる性質:
     CountsMatch      資源が数えている保持と固定は、実際の保持者と固定している者の数と一致する。
     NoReclaimInUse   保持か固定が残る間は、資源を破棄しない。
     NothingLeaks     保持も固定も無い資源は、破棄してある。
     ReclaimsOnce     破棄の通知は一度だけ。
     GoneStaysGone    破棄した資源には、保持も待機も I/O 要求も付かない。
     OnlyHoldersName  資源を名指す操作は、保持しているプロセスのものだけを受け付ける。

   定数は、守るべき規則を一つずつ外した変種を作る。変種では反例が出なければならない
   (scripts/ci/tla.sh)。 *)
EXTENDS Naturals

CONSTANTS
    P, Q,            \* 資源を作ったプロセスと、もう一つのプロセス
    MaxHolds,        \* プロセスごとの保持の数の上限 (探索を有限にするためのもの)
    ExitKeepsHolds,  \* TRUE: プロセスの終了で、資源が数えている保持を減らさない (誤り)
    WakeKeepsPin,    \* TRUE: 待機が成立しても、固定を外さない (誤り)
    ReclaimPinned,   \* TRUE: 保持が無くなれば、固定が残っていても破棄する (誤り)
    ForgetReclaim,   \* TRUE: 最後の固定を外したときに、破棄しない (誤り)
    UseAfterReclaim, \* TRUE: 破棄した資源を、もう一度保持できる (誤り)
    NotifyAgain,     \* TRUE: 破棄した資源について、もう一度破棄を通知する (誤り)
    NameUnheld       \* TRUE: 保持していないプロセスも資源を名指せる (誤り)

VARIABLES
    holds,    \* プロセスが持つ保持の数
    alive,    \* プロセスがあるか
    waiting,  \* Q のスレッドが資源を待っているか
    io,       \* Q の I/O 要求があるか
    count,    \* 資源の数
    handles,  \* 資源が数えている保持の数
    pins,     \* 資源が数えている固定の数
    object,   \* 資源
    reclaims, \* 破棄を通知した回数
    trespass  \* 保持していないプロセスの名指しを受け付けたか

vars == <<holds, alive, waiting, io, count, handles, pins, object, reclaims, trespass>>

Processes == {P, Q}

TypeOK ==
    /\ holds \in [Processes -> 0..MaxHolds]
    /\ alive \in [Processes -> BOOLEAN]
    /\ waiting \in BOOLEAN /\ io \in BOOLEAN
    /\ count \in 0..1
    /\ handles \in 0..(2 * MaxHolds) /\ pins \in 0..2
    /\ object \in {"Live", "Gone"}
    /\ reclaims \in 0..2
    /\ trespass \in BOOLEAN

Init ==
    /\ holds = [p \in Processes |-> IF p = P THEN 1 ELSE 0]
    /\ alive = [p \in Processes |-> TRUE]
    /\ waiting = FALSE /\ io = FALSE /\ count = 0
    /\ handles = 1 /\ pins = 0 /\ object = "Live" /\ reclaims = 0
    /\ trespass = FALSE

\* プロセス p が資源を名指せるか。生きていて、保持していなければならない。
Names(p) ==
    /\ alive[p] /\ (holds[p] > 0 \/ NameUnheld)
    /\ trespass' = (trespass \/ holds[p] = 0)

Live == object = "Live"

\* 保持と固定を数え直した後の資源: どちらも無くなれば破棄する。
Settle(h, n) ==
    /\ handles' = h /\ pins' = n
    /\ IF (Live \/ NotifyAgain) /\ h = 0 /\ (n = 0 \/ ReclaimPinned) /\ ~ForgetReclaim
       THEN object' = "Gone" /\ reclaims' = reclaims + 1
       ELSE UNCHANGED <<object, reclaims>>

Retain(p) ==
    /\ alive[p] /\ holds[p] < MaxHolds
    /\ Live \/ UseAfterReclaim
    /\ holds' = [holds EXCEPT ![p] = @ + 1]
    /\ handles' = handles + 1
    /\ UNCHANGED <<alive, waiting, io, count, pins, object, reclaims, trespass>>

Release(p) ==
    /\ Live /\ alive[p] /\ holds[p] > 0
    /\ holds' = [holds EXCEPT ![p] = @ - 1]
    /\ Settle(handles - 1, pins)
    /\ UNCHANGED <<alive, waiting, io, count, trespass>>

\* Q のスレッドが資源を待つ。数があれば、待たずに一つ使う。
Wait ==
    /\ Live /\ Names(Q) /\ ~waiting
    /\ IF count > 0
       THEN count' = count - 1 /\ UNCHANGED <<waiting, pins>>
       ELSE waiting' = TRUE /\ pins' = pins + 1 /\ UNCHANGED count
    /\ UNCHANGED <<holds, alive, io, handles, object, reclaims>>

\* プロセス p が数を一つ増やす。待っているスレッドがあれば、それが使って起き、固定を外す。
Signal(p) ==
    /\ Live /\ Names(p) /\ count = 0
    /\ IF waiting
       THEN /\ waiting' = FALSE
            /\ Settle(handles, IF WakeKeepsPin THEN pins ELSE pins - 1)
            /\ UNCHANGED count
       ELSE count' = 1 /\ UNCHANGED <<waiting, handles, pins, object, reclaims>>
    /\ UNCHANGED <<holds, alive, io>>

\* Q が、資源を通知先にする I/O 要求を作る。
IoPrepare ==
    /\ Live /\ Names(Q) /\ ~io
    /\ io' = TRUE /\ pins' = pins + 1
    /\ UNCHANGED <<holds, alive, waiting, count, handles, object, reclaims>>

IoRelease ==
    /\ io
    /\ io' = FALSE
    /\ Settle(handles, pins - 1)
    /\ UNCHANGED <<holds, alive, waiting, count, trespass>>

\* プロセスの終了: 保持、待機、I/O 要求が全て無くなる。
Exit(p) ==
    /\ alive[p]
    /\ alive' = [alive EXCEPT ![p] = FALSE]
    /\ holds' = [holds EXCEPT ![p] = 0]
    /\ waiting' = (waiting /\ p # Q)
    /\ io' = (io /\ p # Q)
    /\ LET dropped == IF p = Q THEN (IF waiting THEN 1 ELSE 0) + (IF io THEN 1 ELSE 0) ELSE 0
       IN Settle(IF ExitKeepsHolds THEN handles ELSE handles - holds[p], pins - dropped)
    /\ UNCHANGED <<count, trespass>>

Next ==
    \/ \E p \in Processes : Retain(p) \/ Release(p) \/ Exit(p) \/ Signal(p)
    \/ Wait \/ IoPrepare \/ IoRelease

Spec == Init /\ [][Next]_vars

\* ---- 性質 ----
Pinners == (IF waiting THEN 1 ELSE 0) + (IF io THEN 1 ELSE 0)

CountsMatch == Live => (handles = holds[P] + holds[Q] /\ pins = Pinners)

NoReclaimInUse == (holds[P] + holds[Q] > 0 \/ Pinners > 0) => Live

NothingLeaks == (holds[P] + holds[Q] = 0 /\ Pinners = 0) => ~Live

ReclaimsOnce == reclaims <= 1 /\ ((reclaims = 1) <=> ~Live)

GoneStaysGone == ~Live => (holds[P] + holds[Q] = 0 /\ ~waiting /\ ~io)

OnlyHoldersName == ~trespass

\* 到達確認: 作ったプロセスが終了した後も、別のプロセスの待機だけで資源が生きている
\* (違反として検出されるのが正しい)。
ReachHeldByWaiter == ~(Live /\ ~alive[P] /\ holds[Q] = 0 /\ waiting /\ ~io)
=============================================================================
