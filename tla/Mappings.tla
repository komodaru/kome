------------------------------ MODULE Mappings ------------------------------
(* 一つのプロセスのマッピングの数と、その割り当て (台帳 QUOTA-1)。自前レビュー 282563c §R8:
   権限の変更 (protect) が、確定でまとめる項目を判定の数より先まで広げ、割り当ての判定に使った数と
   残る数がずれていた (§R2-1)。数を変える四つの操作 (map・unmap・protect・privatize) を頁の単位で書き、
   判定が「変更の後に残る数」でされること、まとめるのが範囲とその両隣だけであることを調べる。

   空間は Pages 頁。マッピングは <<先頭の頁, 最後の頁, 権限, 見せ方>> の列で、先頭の頁の順に並ぶ。
   権限は 0 (なし。予約だけ)、1 (読む)、2 (読み書き)、3 (読むだけの書き込み時の複製)。見せ方は 0 が
   予約だけ、1 と 2 が共有の実体を見せるもので、実体の頁 = アドレスの頁 + (見せ方 - 1)。3 は自分だけの
   実体 (書き込み時の複製を写した先) を見せるもので、その実体の頁 = アドレスの頁。隣り合う二つの項目は、
   同じ権限で、同じ実体の続きを見せているとき (見せ方が同じで 0 でない) に一つで表せる。map と
   privatize はまとめず、protect だけが範囲の中の部分と両隣をまとめる。privatize は、範囲の全てが
   権限 3 の項目で隙間なく覆われ、どれも見せ方 3 でないときに、範囲を一つの <<s, l, 2, 3>> に
   差し替え、端をまたぐ項目を unmap と同じく分ける。

   モデルの変数と実装の対応 (scripts/ci/tla.sh が、状態と遷移の全体を実際の Kernel の動きと
   突き合わせる。docs/tla-conformance.md):
     maps      プロセスのマッピングの列 (Space::maps)
     quota     マッピングの数の割り当て (Quota::mappings。MaxQuota は「割り当てなし」も表す)
     overrun   割り当てを超えて数を増やす操作を受け付けたことがあるか (実装では常に FALSE)
     stray     protect が、範囲とその両隣の外の項目を変えたことがあるか (実装では常に FALSE)
     done      最後に行った操作とその引数 (実装には無い。突き合わせは、行った操作から作る)。異なる操作が同じ
               状態へ進んでも、遷移として区別するためのもの (区別しないと、正しい操作を拒んでも、同じ行き先へ
               進む別の操作が遷移を埋め、突き合わせが見逃す)

   確かめる性質:
     NoGrowthPastQuota  割り当てを超えて数を増やす操作を受け付けない。
     AdmittedByResult   変更の後に残る数が、割り当てか今の数を超えない操作は拒まない (判定は残る数でする)。
     KeptBeyond         protect は、範囲とその両隣の外の項目を変えない。
                        (privatize の判定も「変更の後に残る数」でする: 変種 PrivatizeNoSplit が NoGrowthPastQuota を破る)
     Sorted             項目は重ならず、先頭の頁の順に並ぶ。

   定数は、守るべき規則を一つずつ外した変種を作る。変種では反例が出なければならない
   (scripts/ci/tla.sh)。 *)
EXTENDS Naturals, Sequences

CONSTANTS
    Pages,          \* 空間の頁の数
    MaxQuota,       \* 設定する割り当ての上限 (Pages 以上なら「割り当てなし」と区別が付かない)
    CountSplits,    \* TRUE: protect の判定を、まとまる分を引かずに今の数 + 分割で増える数でする (誤り)
    MergeBeyond,    \* TRUE: protect の後、列の全体で続いている項目をまとめる (誤り。§R2-1)
    UnmapNoSplit,   \* TRUE: unmap の判定を、分割で増える分を数えずにする (誤り)
    PrivatizeNoSplit \* TRUE: privatize の判定を、端の分割で残る分を数えずにする (誤り)

VARIABLES
    maps,     \* マッピングの列
    quota,    \* マッピングの数の割り当て
    overrun,  \* 割り当てを超えて増やす操作を受け付けたか (履歴)
    stray,    \* protect が範囲とその両隣の外を変えたか (履歴)
    done      \* 最後に行った操作: <<種類, 引数 4 つ>>。種類は 0 初期、1 map、2 unmap、3 protect、4 割り当て、5 privatize

vars == <<maps, quota, overrun, stray, done>>

Page == 0..(Pages - 1)
Ranges == {r \in Page \X Page : r[1] <= r[2]}
Prots == {1, 2, 3}
Sources == {0, 1, 2}
Private == 3

Start(m) == m[1]
Last(m) == m[2]
Prot(m) == m[3]
Src(m) == m[4]

Max(a, b) == IF a >= b THEN a ELSE b

Continues(a, b) == Last(a) + 1 = Start(b) /\ Prot(a) = Prot(b) /\ Src(a) # 0 /\ Src(a) = Src(b)

\* 続いている隣どうしを一つにまとめた列。
RECURSIVE Merge(_)
Merge(seq) ==
    IF Len(seq) <= 1 THEN seq
    ELSE LET rest == Merge(Tail(seq)) IN
         IF Continues(Head(seq), Head(rest))
         THEN <<<<Start(Head(seq)), Last(Head(rest)), Prot(Head(seq)), Src(Head(seq))>>>> \o Tail(rest)
         ELSE <<Head(seq)>> \o rest

Wholly(test(_)) == SelectSeq(maps, test)
BeforeOf(s) == Wholly(LAMBDA m : Last(m) < s)
AfterOf(l) == Wholly(LAMBDA m : Start(m) > l)
Overlapping(s, l) == Wholly(LAMBDA m : Start(m) <= l /\ Last(m) >= s)

\* 範囲の外に残る、端をまたぐ項目の部分 (無ければ空の列)。
LeftPart(s, l) ==
    LET over == Overlapping(s, l) IN
    IF Len(over) > 0 /\ Start(Head(over)) < s THEN <<<<Start(Head(over)), s - 1, Prot(Head(over)), Src(Head(over))>>>> ELSE <<>>
RightPart(s, l) ==
    LET over == Overlapping(s, l) IN
    IF Len(over) > 0 /\ Last(over[Len(over)]) > l THEN <<<<l + 1, Last(over[Len(over)]), Prot(over[Len(over)]), Src(over[Len(over)])>>>> ELSE <<>>

\* 割り当てが増やす操作を拒むか (Ceiling::refuses)。
Refuses(before, after) == after > before /\ after > quota

Admit(after) ==
    /\ overrun' = (overrun \/ (after > Len(maps) /\ after > quota))

\* ---- map: 空いた範囲へ一つ置く。まとめない ----
Mapped(s, l, src, p) == BeforeOf(s) \o <<<<s, l, IF src = 0 THEN 0 ELSE p, src>>>> \o AfterOf(l)

Map(s, l, src, p) ==
    /\ Len(Overlapping(s, l)) = 0
    /\ ~Refuses(Len(maps), Len(maps) + 1)
    /\ maps' = Mapped(s, l, src, p)
    /\ Admit(Len(maps) + 1)
    /\ done' = <<1, s, l, src, p>>
    /\ UNCHANGED <<quota, stray>>

\* ---- unmap: 範囲の中を外し、端をまたぐものを分ける。何も無ければ何も変えない ----
Unmapped(s, l) == BeforeOf(s) \o LeftPart(s, l) \o RightPart(s, l) \o AfterOf(l)

UnmapCount(s, l) == IF UnmapNoSplit THEN Len(maps) ELSE Len(Unmapped(s, l))

Unmap(s, l) ==
    /\ Len(Overlapping(s, l)) > 0
    /\ ~Refuses(Len(maps), UnmapCount(s, l))
    /\ maps' = Unmapped(s, l)
    /\ Admit(Len(Unmapped(s, l)))
    /\ done' = <<2, s, l, 0, 0>>
    /\ UNCHANGED <<quota, stray>>

UnmapNothing(s, l) ==
    /\ Len(Overlapping(s, l)) = 0
    /\ done' = <<2, s, l, 0, 0>>
    /\ UNCHANGED <<maps, quota, overrun, stray>>

\* ---- protect: 範囲の全てが実体を見せる項目で覆われていること ----
Covered(s, l) ==
    LET over == Overlapping(s, l) IN
    /\ Len(over) > 0
    /\ Start(Head(over)) <= s /\ Last(over[Len(over)]) >= l
    /\ \A i \in 1..Len(over) : Src(over[i]) # 0
    /\ \A i \in 1..(Len(over) - 1) : Last(over[i]) + 1 = Start(over[i + 1])

Changes(s, l, p) == \E i \in 1..Len(Overlapping(s, l)) : Prot(Overlapping(s, l)[i]) # p

\* 範囲の中の部分に権限 p を付けたもの。
Pieces(s, l, p) ==
    LET over == Overlapping(s, l) IN
    [i \in 1..Len(over) |-> <<Max(Start(over[i]), s), IF Last(over[i]) < l THEN Last(over[i]) ELSE l, p, Src(over[i])>>]

\* 範囲とその両隣 (分けて残る部分、無ければ隣の項目) をまとめる。
Protected(s, l, p) ==
    LET before == BeforeOf(s)
        after == AfterOf(l)
        left == LeftPart(s, l)
        right == RightPart(s, l)
        \* 左の隣: 分けて残る部分。無ければ範囲の前の最後の項目。
        leftNear == IF Len(left) > 0 THEN left ELSE IF Len(before) > 0 THEN <<before[Len(before)]>> ELSE <<>>
        leftFar == IF Len(left) > 0 \/ Len(before) = 0 THEN before ELSE SubSeq(before, 1, Len(before) - 1)
        \* 右の隣: 分けて残る部分。無ければ範囲の後の最初の項目。
        rightNear == IF Len(right) > 0 THEN right ELSE IF Len(after) > 0 THEN <<Head(after)>> ELSE <<>>
        rightFar == IF Len(right) > 0 \/ Len(after) = 0 THEN after ELSE Tail(after)
        joined == leftFar \o Merge(leftNear \o Pieces(s, l, p) \o rightNear) \o rightFar
    IN IF MergeBeyond THEN Merge(joined) ELSE joined

ProtectCount(s, l, p) ==
    IF CountSplits THEN Len(maps) + Len(LeftPart(s, l)) + Len(RightPart(s, l)) ELSE Len(Protected(s, l, p))

\* 範囲の左の隣より前、右の隣より後の項目。
Outside(seq, s, l) == SelectSeq(seq, LAMBDA m : Last(m) + 1 < s \/ Start(m) > l + 1)

Protect(s, l, p) ==
    /\ Covered(s, l)
    /\ Changes(s, l, p)
    /\ ~Refuses(Len(maps), ProtectCount(s, l, p))
    /\ maps' = Protected(s, l, p)
    /\ Admit(Len(Protected(s, l, p)))
    /\ stray' = (stray \/ Outside(Protected(s, l, p), s, l) # Outside(maps, s, l))
    /\ done' = <<3, s, l, p, 0>>
    /\ UNCHANGED quota

ProtectSame(s, l, p) ==
    /\ Covered(s, l)
    /\ ~Changes(s, l, p)
    /\ done' = <<3, s, l, p, 0>>
    /\ UNCHANGED <<maps, quota, overrun, stray>>

\* ---- privatize: 書き込み時の複製の範囲を、自分だけの実体を書ける権限で見せる一つの項目に差し替える ----
CopyOnWrite(s, l) ==
    /\ Covered(s, l)
    /\ \A i \in 1..Len(Overlapping(s, l)) : Prot(Overlapping(s, l)[i]) = 3
    /\ \A i \in 1..Len(Overlapping(s, l)) : Src(Overlapping(s, l)[i]) # Private

Privatized(s, l) == BeforeOf(s) \o LeftPart(s, l) \o <<<<s, l, 2, Private>>>> \o RightPart(s, l) \o AfterOf(l)

PrivatizeCount(s, l) == IF PrivatizeNoSplit THEN Len(maps) - Len(Overlapping(s, l)) + 1 ELSE Len(Privatized(s, l))

Privatize(s, l) ==
    /\ CopyOnWrite(s, l)
    /\ ~Refuses(Len(maps), PrivatizeCount(s, l))
    /\ maps' = Privatized(s, l)
    /\ Admit(Len(Privatized(s, l)))
    /\ done' = <<5, s, l, 0, 0>>
    /\ UNCHANGED <<quota, stray>>

SetQuota(q) ==
    /\ quota' = q
    /\ done' = <<4, q, 0, 0, 0>>
    /\ UNCHANGED <<maps, overrun, stray>>

Init ==
    /\ maps = <<>>
    /\ quota = MaxQuota
    /\ overrun = FALSE /\ stray = FALSE
    /\ done = <<0, 0, 0, 0, 0>>

Next ==
    \/ \E r \in Ranges, src \in Sources, p \in Prots : Map(r[1], r[2], src, p)
    \/ \E r \in Ranges : Unmap(r[1], r[2]) \/ UnmapNothing(r[1], r[2])
    \/ \E r \in Ranges, p \in Prots : Protect(r[1], r[2], p) \/ ProtectSame(r[1], r[2], p)
    \/ \E q \in 0..MaxQuota : SetQuota(q)
    \/ \E r \in Ranges : Privatize(r[1], r[2])

Spec == Init /\ [][Next]_vars

\* ---- 性質 ----
TypeOK ==
    /\ \A i \in 1..Len(maps) : Start(maps[i]) \in Page /\ Last(maps[i]) \in Page /\ Prot(maps[i]) \in 0..3 /\ Src(maps[i]) \in Sources \cup {Private}
    /\ quota \in 0..MaxQuota
    /\ overrun \in BOOLEAN /\ stray \in BOOLEAN

Sorted ==
    /\ \A i \in 1..Len(maps) : Start(maps[i]) <= Last(maps[i]) /\ (Src(maps[i]) = 0) = (Prot(maps[i]) = 0)
    /\ \A i \in 1..(Len(maps) - 1) : Last(maps[i]) < Start(maps[i + 1])

NoGrowthPastQuota == ~overrun

KeptBeyond == ~stray

AdmittedByResult ==
    /\ \A r \in Ranges, p \in Prots :
         (Covered(r[1], r[2]) /\ Changes(r[1], r[2], p) /\ Len(Protected(r[1], r[2], p)) <= Max(quota, Len(maps)))
            => ENABLED Protect(r[1], r[2], p)
    /\ \A r \in Ranges :
         (Len(Overlapping(r[1], r[2])) > 0 /\ Len(Unmapped(r[1], r[2])) <= Max(quota, Len(maps)))
            => ENABLED Unmap(r[1], r[2])
    /\ \A r \in Ranges :
         (CopyOnWrite(r[1], r[2]) /\ Len(Privatized(r[1], r[2])) <= Max(quota, Len(maps)))
            => ENABLED Privatize(r[1], r[2])

\* 到達確認: 割り当てちょうどの数のまま、分けてからまとめる protect が受け付けられる状態に届く
\* (違反として検出されるのが正しい)。
ReachMergedAtQuota == ~(Len(maps) = quota /\ quota = 1 /\ Len(maps) = 1 /\ Last(maps[1]) = Pages - 1 /\ Start(maps[1]) = 0 /\ Prot(maps[1]) = 2)
=============================================================================
