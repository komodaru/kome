------------------------------- MODULE Timers -------------------------------
(* 仮想時刻、期限の列、タイマ (台帳 TIME-1)。

   タイマ T1 は資源 a へ、T2 は資源 b へ通知する。スレッドが一つ、資源 a を待つ (期限つきか、期限なし)。
   期限の列は、登録した順に並べた <<誰, 時刻>> の列で表す。処理する順は (時刻, 登録順) である。

   Advance(to) は、to までの期限を一つずつ、その順に処理する (Run)。実装はこうは動かない: どの待機も
   起こさないタイマを、起きる待機のありうる最初の期限の手前まで、割り算でまとめて進める
   (Kernel::coast)。突き合わせ (crates/kome/src/conform.rs) は、実装の結果がここに書いた一つずつの
   処理の結果と、全ての状態と遷移で一致することを確かめる。実装は、仕事の目安 (advance_batch) が 1 の
   場合と既定の場合の両方で動かし、区切り方で結果が変わらないことも確かめる。

   モデルの変数と実装の対応 (docs/tla-conformance.md):
     now       仮想時刻 (Kernel::now)
     book      期限の列を登録順に並べたもの (Kernel::due を seq の順に読む)
     on        タイマが設定されているか (Timer::armed)
     per       タイマの周期 (0 は一度だけ)
     origin    タイマを設定した時刻 (実装には無い。突き合わせは、設定の操作から覚える)
     fires     設定してから通知した回数 (実装には無い。突き合わせは、次回の時刻から逆算する)
     past      タイマの今の期限が、現在以前の時刻への設定によるものか (実装には無い。設定の操作から覚える)
     count     資源の数 (Object::count。MaxCount で止まる)
     waiting   スレッドが待っているか (Thread::run が Blocked)
     limited   その待機に期限があるか (Wait::due)
     outcome   直前の待機の結果 (WaitStart::Done か Effect::WaitDone)
     fired     直前の Advance が処理した期限の数 (Advanced::fired の合計)
     overtook  同じ時刻の期限を、登録順を飛ばして処理したことがあるか (実装では常に FALSE)

   確かめる性質:
     OneToOne      期限の列は、設定されたタイマと、期限つきの待機に、一対一で対応する。
     NoneOverdue   現在以前の期限が残るのは、現在以前の時刻へ設定したばかりのタイマだけ。
     PhaseKept     周期タイマの期限は、設定した時刻から周期の整数倍だけ後にある (ずれない)。
     CountExact    周期タイマは、過ぎた周期の数だけ通知している (間引かない)。
     NoOvertake    同じ時刻の期限は、登録した順に処理する。
     NoLostWake    数が残っている資源を、スレッドが待ち続けない。

   定数は、守るべき規則を一つずつ外した変種を作る。変種では反例が出なければならない
   (scripts/ci/tla.sh)。 *)
EXTENDS Naturals, Sequences

CONSTANTS
    T1, T2, W,          \* タイマ二つと、待つスレッド (期限の列の「誰」)
    MaxTime,            \* 時刻の上限 (探索を有限にするためのもの)
    MaxCount,           \* 資源の数の上限
    DisarmKeepsEntry,   \* TRUE: タイマを止めても、期限の列に残す (誤り)
    WakeKeepsDeadline,  \* TRUE: 通知で起きた待機の期限を、期限の列に残す (誤り)
    StopBefore,         \* TRUE: 進める先の時刻ちょうどの期限を処理しない (誤り)
    RebookFromNow,      \* TRUE: 次回を、期限の時刻でなく現在の時刻から数える (誤り)
    SkipPeriods,        \* TRUE: 遅れた周期タイマを一度だけ通知して、進める先の後へ飛ばす (誤り)
    NewestFirst         \* TRUE: 同じ時刻の期限を、後から登録したものから処理する (誤り)

VARIABLES
    now,      \* 仮想時刻
    book,     \* 期限の列 (登録順)
    on,       \* タイマが設定されているか
    per,      \* タイマの周期 (0 は一度だけ)
    origin,   \* タイマを設定した時刻
    fires,    \* 設定してから通知した回数
    past,     \* 今の期限が、現在以前への設定によるものか
    count,    \* 資源の数
    waiting,  \* スレッドが待っているか
    limited,  \* その待機に期限があるか
    outcome,  \* 直前の待機の結果
    fired,    \* 直前の Advance が処理した期限の数
    overtook  \* 同じ時刻の期限を、登録順を飛ばして処理したことがあるか

vars == <<now, book, on, per, origin, fires, past, count, waiting, limited, outcome, fired, overtook>>

Timers == {T1, T2}
Target(t) == IF t = T1 THEN "a" ELSE "b"
Periods(t) == IF t = T1 THEN {0, 1} ELSE {1, 2}
Horizon == MaxTime + 2

TypeOK ==
    /\ now \in 0..MaxTime
    /\ book \in Seq((Timers \cup {W}) \X (0..Horizon)) /\ Len(book) <= 3
    /\ on \in [Timers -> BOOLEAN] /\ past \in [Timers -> BOOLEAN]
    /\ per \in [Timers -> 0..2] /\ origin \in [Timers -> 0..MaxTime] /\ fires \in [Timers -> 0..(MaxTime + 1)]
    /\ count \in [a : 0..MaxCount, b : 0..MaxCount]
    /\ waiting \in BOOLEAN /\ limited \in BOOLEAN
    /\ outcome \in {"None", "Signaled", "TimedOut"}
    /\ fired \in 0..(3 * (MaxTime + 2))
    /\ overtook \in BOOLEAN

Init ==
    /\ now = 0 /\ book = <<>>
    /\ on = [t \in Timers |-> FALSE] /\ past = [t \in Timers |-> FALSE]
    /\ per = [t \in Timers |-> 0] /\ origin = [t \in Timers |-> 0] /\ fires = [t \in Timers |-> 0]
    /\ count = [a |-> 0, b |-> 0]
    /\ waiting = FALSE /\ limited = FALSE /\ outcome = "None"
    /\ fired = 0 /\ overtook = FALSE

Remove(seq, i) == SubSeq(seq, 1, i - 1) \o SubSeq(seq, i + 1, Len(seq))
Without(seq, who) == SelectSeq(seq, LAMBDA e : e[1] # who)

\* タイマを設定する。設定済みなら置き換える。現在以前の時刻でもよい (次の Advance で通知する)。
Arm(t, at, p) ==
    /\ book' = Append(Without(book, t), <<t, at>>)
    /\ on' = [on EXCEPT ![t] = TRUE] /\ per' = [per EXCEPT ![t] = p]
    /\ origin' = [origin EXCEPT ![t] = at] /\ fires' = [fires EXCEPT ![t] = 0]
    /\ past' = [past EXCEPT ![t] = at <= now]
    /\ fired' = 0
    /\ UNCHANGED <<now, count, waiting, limited, outcome, overtook>>

Disarm(t) ==
    /\ on[t]
    /\ book' = IF DisarmKeepsEntry THEN book ELSE Without(book, t)
    /\ on' = [on EXCEPT ![t] = FALSE] /\ per' = [per EXCEPT ![t] = 0]
    /\ origin' = [origin EXCEPT ![t] = 0] /\ fires' = [fires EXCEPT ![t] = 0]
    /\ past' = [past EXCEPT ![t] = FALSE]
    /\ fired' = 0
    /\ UNCHANGED <<now, count, waiting, limited, outcome, overtook>>

\* スレッドが資源 a を待つ。d = 0 は期限なし。数があれば待たずに一つ使い、期限が現在以前なら時間切れで返る。
Wait(d) ==
    /\ ~waiting
    /\ fired' = 0
    /\ IF count.a > 0
       THEN /\ count' = [count EXCEPT !.a = @ - 1] /\ outcome' = "Signaled"
            /\ UNCHANGED <<book, waiting, limited>>
       ELSE IF d # 0 /\ d <= now
       THEN outcome' = "TimedOut" /\ UNCHANGED <<book, count, waiting, limited>>
       ELSE /\ waiting' = TRUE /\ limited' = (d # 0) /\ outcome' = "None"
            /\ book' = IF d # 0 THEN Append(book, <<W, d>>) ELSE book
            /\ UNCHANGED count
    /\ UNCHANGED <<now, on, per, origin, fires, past, overtook>>

\* ---- Advance: 期限を一つずつ処理する ----
Due(b, to) == {i \in 1..Len(b) : IF StopBefore THEN b[i][2] < to ELSE b[i][2] <= to}

Ahead(b, i, j) == b[i][2] < b[j][2] \/ (b[i][2] = b[j][2] /\ IF NewestFirst THEN i > j ELSE i < j)

First(b, to) == CHOOSE i \in Due(b, to) : \A j \in Due(b, to) \ {i} : Ahead(b, i, j)

\* 期限 i を一つ処理した後の状態。s は Advance の途中の状態 (clock は途中の時刻、n は処理した数)。
Fire(s, i, to) ==
    LET who == s.book[i][1]
        at == s.book[i][2]
        base == [s EXCEPT !.book = Remove(@, i),
                          !.n = @ + 1,
                          !.over = @ \/ \E j \in 1..(i - 1) : s.book[j][2] = at,
                          !.clock = IF at > @ THEN at ELSE @]
    IN IF who = W
       THEN [base EXCEPT !.waiting = FALSE, !.limited = FALSE, !.outcome = "TimedOut"]
       ELSE LET o == Target(who)
                \* 通知: 待っているスレッドがいて数が 0 なら、そのスレッドが使って起きる。そうでなければ数を足す。
                told == IF o = "a" /\ s.waiting /\ s.count.a = 0
                        THEN [base EXCEPT !.waiting = FALSE, !.limited = FALSE, !.outcome = "Signaled",
                                          !.book = IF WakeKeepsDeadline THEN @ ELSE Without(@, W)]
                        ELSE [base EXCEPT !.count[o] = IF @ < MaxCount THEN @ + 1 ELSE @]
                next == IF SkipPeriods THEN at + per[who] * (((to - at) \div per[who]) + 1)
                        ELSE IF RebookFromNow THEN base.clock + per[who]
                        ELSE at + per[who]
            IN IF per[who] = 0
               THEN [told EXCEPT !.on[who] = FALSE, !.past[who] = FALSE]
               ELSE [told EXCEPT !.book = Append(@, <<who, next>>), !.fires[who] = @ + 1, !.past[who] = FALSE]

RECURSIVE Run(_, _)
Run(s, to) == IF Due(s.book, to) = {} THEN s ELSE Run(Fire(s, First(s.book, to), to), to)

Advance(to) ==
    LET s == Run([book |-> book, on |-> on, fires |-> fires, past |-> past, count |-> count,
                  waiting |-> waiting, limited |-> limited, outcome |-> outcome,
                  n |-> 0, over |-> overtook, clock |-> now], to)
    IN /\ now' = to
       /\ book' = s.book /\ on' = s.on /\ past' = s.past /\ count' = s.count
       /\ waiting' = s.waiting /\ limited' = s.limited /\ outcome' = s.outcome
       /\ fired' = s.n /\ overtook' = s.over
       \* 一度だけのタイマは、通知したら止まる。
       /\ per' = [t \in Timers |-> IF s.on[t] THEN per[t] ELSE 0]
       /\ origin' = [t \in Timers |-> IF s.on[t] THEN origin[t] ELSE 0]
       /\ fires' = [t \in Timers |-> IF s.on[t] THEN s.fires[t] ELSE 0]

Next ==
    \/ \E t \in Timers, at \in 0..MaxTime : \E p \in Periods(t) : Arm(t, at, p)
    \/ \E t \in Timers : Disarm(t)
    \/ \E d \in 0..MaxTime : Wait(d)
    \/ \E to \in now..MaxTime : Advance(to)

Spec == Init /\ [][Next]_vars

\* ---- 性質 ----
Booked(who) == Len(SelectSeq(book, LAMBDA e : e[1] = who))

OneToOne ==
    /\ \A t \in Timers : Booked(t) = IF on[t] THEN 1 ELSE 0
    /\ Booked(W) = IF waiting /\ limited THEN 1 ELSE 0

NoneOverdue == \A i \in 1..Len(book) : book[i][2] <= now => (book[i][1] \in Timers /\ past[book[i][1]])

PhaseKept ==
    \A i \in 1..Len(book) : LET t == book[i][1] IN
        (t \in Timers /\ on[t] /\ per[t] > 0) => (book[i][2] >= origin[t] /\ (book[i][2] - origin[t]) % per[t] = 0)

CountExact ==
    \A i \in 1..Len(book) : LET t == book[i][1] IN
        (t \in Timers /\ on[t]) => book[i][2] = origin[t] + fires[t] * per[t]

NoOvertake == ~overtook

NoLostWake == waiting => count.a = 0

\* 到達確認: 周期の違う二つのタイマがどちらも何周期か通知し、その間に待機が通知で起きて、また待っている
\* (違反として検出されるのが正しい)。
ReachCaughtUp == ~(on[T1] /\ on[T2] /\ fires[T1] >= 2 /\ fires[T2] >= 1 /\ waiting /\ limited /\ count.b = MaxCount)
=============================================================================
