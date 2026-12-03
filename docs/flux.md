# 篩型 (Flux)

kome は、値の範囲で決まる性質を [Flux](https://github.com/flux-rs/flux) の篩型で書き、
コンパイル時に全ての入力について確かめる。試験や Kani の証明が「ある大きさまで」を見るのに対し、
篩型は関数の型として性質を持ち回るので、呼び出す側の検査にもそのまま使える。

## 確かめていること

Flux は kome、kome-host-std、kome-trace の全てのファイルの全ての関数を確かめる (各 `Cargo.toml` の
`[package.metadata.flux]` の `include = ["src/**/*.rs"]`)。仕様を書いていない関数も、`check-overflow = "strict"`
で、足し算や引き算があふれないこと、呼んだ関数の仕様の前提を満たすことを確かめる。2026-11-28 の時点で
kome は 1043 個、kome-host-std は 49 個、kome-trace は 65 個の関数を確かめている。

仕様を書いて性質を持ち回っているのは次の場所である。

| 場所 | 型が言っていること |
| --- | --- |
| `GuestRange` (`addr.rs`) | 先頭は末尾以下。`new` が範囲を返すのは、長さが 0 でなく末尾が `u64` に収まるときちょうどで、そのとき末尾は `start + len - 1`。`spanning` は `first <= last` のときちょうど。`byte_len` は `last - start + 1` で、返せないのは範囲が `u64` 全体のときだけ。`contains` と `overlaps` は両端を含む比較そのもの |
| `Seats` (`effect.rs`) | 予約の数は上限以下。`room_for` と `promise` が成功するのは `queued + promised + count <= limit` のときちょうどで、成功すれば予約は `count` 増え、失敗すれば変わらない。`forgo` は予約より多くは返せない。`within_limit` は `queued + promised <= limit` そのもの |
| `Arena` (`id.rs`) | 生きている資源の数は上限以下。`reserve` が成功すれば一つ、`reserve_many` が成功すれば `count` 個ぶんの空きがある。`insert` は成功したときだけ数を一つ増やし、`remove` は数を増やさず、取り除けたら一つ減らす |

あふれの検査は `strict` にしてある。確かめる定義の中の足し算と引き算は、あふれないことも証明される。

ID の世代と発行元の照合 (古い ID が何も引かないこと) は、世代の型 (`NonZeroU32`) に Flux の篩型が
無いので、ここでは書いていない。そちらは Kani の証明と決定的シミュレーションが見る
(`docs/proofs.tsv`)。

## 依存を増やさない

属性は `#[cfg_attr(flux, flux::spec(..))]` の形で書く。普通のコンパイルでは消えるので、kome は
`flux-rs` に依存しない。`checked_add` などの標準ライブラリの篩型は、Flux で確かめるときだけ
`extern crate flux_core` で読み、その場所は `scripts/ci/flux.sh` が Flux の sysroot から渡す。

仕様の数は `docs/flux.tsv` が持ち、kome-lint の `refinements-kept` が、仕様が減っていないこと、
三つの crate の `include` が全てのファイルであること、無視の指定が無いことを照合する。

## 確かめずに信じる定義

`flux::trusted` は一つだけある。

| 定義 | 信じていること | 理由 |
| --- | --- | --- |
| `effect::wide` | `u32` を `u64` に広げても値が変わらない | Flux は `u64::from` の結果を知らない。本体は `u64::from(value)` の一行 |

## Flux が黙って通っていないことの確認

`scripts/ci/flux.sh` は、全てを確かめた後に、crate ごとにもう一度走らせる。その crate の cfg
(kome は `flux_broken`、kome-host-std は `flux_host_broken`、kome-trace は `flux_trace_broken`) で、
わざと誤った定義 (`fn flux_broken_..`) を有効にし、それらがちょうど全て拒まれることを見る。kome では
仕様を書いたファイルごとに一つ、他の crate では一つ置く。cfg を crate ごとに分けるのは、依存先の
誤った定義で依存元の検査が始まらなくなるのを避けるためである。`include` の書き方を誤って Flux が
何も確かめなくなれば、ここで落ちる。

## Flux が扱えない書き方

固定した版の Flux は、次の書き方で内部の誤り (ICE) を出すか、正しいのに拒む。同じ意味の別の書き方に
してある。

| 書き方 | 代わり |
| --- | --- |
| `impl Iterator` を返すメソッドの `.filter(..).all(..)`、`.fold(..)` | 条件を一つの閉包にまとめる (`all(\|x\| !p(x) \|\| q(x))`)、`for` で数える |
| タプル `(A, B)` への trait の実装 | 名前のある型 (`Both<A, B>`) |
| `Box<dyn Fn() -> T>`、`Box<dyn Trait>` への変換 | 具体的な型 (`Clock`) |
| `self.f(self.g())` (受け手を借りたまま引数で同じ値を読む) | 先に `let x = self.g();` |
| `match self.v.get_mut(at) { Some(seat @ None) => .. }` | `let Some(seat) = .. else ..` で取り、`is_some` を先に確かめる |
| `slice.get(at..=at)` | `slice.get(at).map(core::slice::from_ref)` |
| 錠の中身を `&mut *guard` で借りたまま、同じ繰り返しの中で `&State` として渡す | 借りる前に `&guard` で渡す |
| 借りた欄を `if let Some(x) = entry.queued` で読みながら `self` のメソッドを呼ぶ | 先に `let queued = entry.queued;` |
| `opt.as_mut().map(\|x\| &mut x.f)` で `Option<&mut _>` を作り、そこへ書く (lint `flux-shapes`) | `let Some(x) = opt.as_mut() else ..` で一段ずつ引く |

## 入れ方

```
scripts/ci/flux-install.sh   # 固定したコミットをソースから ~/.flux へ入れる
scripts/ci/flux.sh
```

配布されている日付つきの版は 30 日で消えるので、CI は消えないコミットを指してソースから作り、
`~/.flux` をキャッシュする。
