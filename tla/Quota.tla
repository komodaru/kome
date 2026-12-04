------------------------------- MODULE Quota -------------------------------
(* プロセスごとの割り当て (台帳 QUOTA-1)。

   プロセス P と Q が、それぞれタイマを作り、破棄する。どちらのプロセスにも、いつでも割り当て
   (作れるタイマの数) を設定し直せる。割り当ては今の数より小さくしてもよい。そのとき既にある
   タイマは取り上げず、数を増やす操作だけを拒む。数を減らす操作 (破棄) は、割り当てを超えていても拒まない。

   モデルの変数と実装の対応 (scripts/ci/tla.sh が、状態と遷移の全体を実際の Kernel の動きと
   突き合わせる。docs/tla-conformance.md):
     count     プロセスが作った生きているタイマの数 (Charged::timers)
     quota     プロセスのタイマの割り当て (Quota::timers)
     floor     割り当てを最後に設定したときの数 (実装には無い。突き合わせは、設定の操作から覚える)
     overrun   割り当てを超えて数を増やす操作を受け付けたことがあるか (実装では常に FALSE)
     taken     割り当てを下げたときに、既にあるタイマを取り上げたことがあるか (実装では常に FALSE)

   確かめる性質:
     NoGrowthPastQuota  割り当てを超えて数を増やす操作を受け付けない。
     KeptWhenLowered    割り当てを下げても、既にあるものは取り上げない。
     Bounded            数が割り当てを超えているのは、割り当てを下げた後で、その後に増やしていないときだけ
                        (数は、割り当てを下げたときの数を超えない)。
     ShrinkAllowed      減らす操作は、割り当てを超えていても拒まない。
     OthersUntouched    一つのプロセスの割り当ては、他のプロセスの操作を縛らない (片方の割り当てが 0 でも、
                        もう片方は割り当てまで作れる)。

   定数は、守るべき規則を一つずつ外した変種を作る。変種では反例が出なければならない
   (scripts/ci/tla.sh)。 *)
EXTENDS Naturals

CONSTANTS
    P, Q,           \* プロセス二つ
    MaxCount,       \* タイマの数の上限 (探索を有限にするためのもの)
    MaxQuota,       \* 設定する割り当ての上限
    CheckBefore,    \* TRUE: 増やす前の数を割り当てと比べる (誤り: 割り当てを一つ超える)
    RefuseShrink,   \* TRUE: 割り当てを超えている間は、破棄も拒む (誤り)
    TakeAway,       \* TRUE: 割り当てを下げたら、超えた分のタイマを取り上げる (誤り)
    SharedQuota     \* TRUE: 割り当てを二つのプロセスの合計に掛ける (誤り)

VARIABLES
    count,    \* プロセスが作ったタイマの数
    quota,    \* プロセスの割り当て
    floor,    \* 割り当てを最後に設定したときの数 (履歴)
    overrun,  \* 割り当てを超えて増やす操作を受け付けたか (履歴)
    taken     \* 割り当てを下げて、既にあるものを取り上げたか (履歴)

vars == <<count, quota, floor, overrun, taken>>

Processes == {P, Q}

TypeOK ==
    /\ count \in [Processes -> 0..MaxCount]
    /\ quota \in [Processes -> 0..MaxQuota]
    /\ floor \in [Processes -> 0..MaxCount]
    /\ overrun \in BOOLEAN /\ taken \in BOOLEAN

\* 作った直後のプロセスは割り当てなし。探索を有限にするため、MaxQuota を「割り当てなし」の代わりにする。
Init ==
    /\ count = [p \in Processes |-> 0]
    /\ quota = [p \in Processes |-> MaxQuota]
    /\ floor = [p \in Processes |-> 0]
    /\ overrun = FALSE /\ taken = FALSE

Used(p) == IF SharedQuota THEN count[P] + count[Q] ELSE count[p]

\* 増やす操作を割り当てで拒むか。増やした後の数が割り当てを超えるときだけ拒む。
Refuses(p) == IF CheckBefore THEN Used(p) > quota[p] ELSE Used(p) + 1 > quota[p]

Create(p) ==
    /\ count[p] < MaxCount
    /\ ~Refuses(p)
    /\ count' = [count EXCEPT ![p] = @ + 1]
    /\ overrun' = (overrun \/ count[p] + 1 > quota[p])
    /\ UNCHANGED <<quota, floor, taken>>

Drop(p) ==
    /\ count[p] > 0
    /\ ~(RefuseShrink /\ count[p] > quota[p])
    /\ count' = [count EXCEPT ![p] = @ - 1]
    /\ UNCHANGED <<quota, floor, overrun, taken>>

SetQuota(p, q) ==
    /\ quota' = [quota EXCEPT ![p] = q]
    /\ IF TakeAway /\ count[p] > q
       THEN count' = [count EXCEPT ![p] = q] /\ taken' = TRUE /\ floor' = [floor EXCEPT ![p] = q]
       ELSE UNCHANGED <<count, taken>> /\ floor' = [floor EXCEPT ![p] = count[p]]
    /\ UNCHANGED overrun

Next == \E p \in Processes : Create(p) \/ Drop(p) \/ \E q \in 0..MaxQuota : SetQuota(p, q)

Spec == Init /\ [][Next]_vars

\* ---- 性質 ----
NoGrowthPastQuota == ~overrun

KeptWhenLowered == ~taken

Bounded == \A p \in Processes : count[p] <= quota[p] \/ count[p] <= floor[p]

ShrinkAllowed == \A p \in Processes : count[p] > 0 => ENABLED Drop(p)

OthersUntouched ==
    \A p \in Processes : \A o \in Processes \ {p} :
        (count[p] < quota[p] /\ count[p] < MaxCount) => ENABLED Create(p)

\* 到達確認: 割り当てを今の数より下げ、超えたままのプロセスがある (違反として検出されるのが正しい)。
ReachLowered == ~(\E p \in Processes : count[p] > quota[p] /\ count[p] = MaxCount)
=============================================================================
