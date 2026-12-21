//! メモリ backend との境界: 内容の読み書き、アドレス空間の変更の通知、JIT のコードの無効化。
//!
//! kome が持つのは、範囲・対応・権限・世代である。内容のバイト列は backend が持つ。backend の
//! 作り方 (ゲストのアドレスをそのままホストの連続領域に置く、アクセスごとに引き直す、書かれた
//! ページだけを持つ) は kome の外で決める。ここで決めるのは、どの作り方でも守る約束である。
//!
//! - **内容** ([`Contents`]): 実体の ID と、実体の中の位置で読み書きする。ゲストのアドレスは渡さない。
//! - **基準の経路** ([`guest_read`]、[`guest_write`]): ゲストのアドレスでのアクセスを
//!   [`Kernel::translate`] で引き、マッピングの境界をまたぐ範囲を区間ごとに読み書きする。速い経路
//!   (アドレスを直接使う、引いた結果を覚えておく) は、これと同じ結果にならなければならない。
//! - **変更の通知** ([`SpaceObserver`]): アドレス空間を変える操作は [`map_observed`]、
//!   [`unmap_observed`]、[`protect_observed`] を通して呼ぶ。backend は、通知だけを見ていれば
//!   kome と同じアドレス空間を保てる (ホスト側のページ表、引いた結果の覚え書きを更新できる)。
//! - **コードの無効化** ([`CodeCache`]、[`CodeWatch`]): 変換済みのコードを持つ実行器は、マッピングが
//!   外れた範囲と権限が変わった範囲のコードを捨てる。実行できる権限で見せている実体への書き込みは、
//!   どの範囲から書いても [`guest_write_watched`] が知らせる。実行器が自分の速い経路で書く場合は、
//!   実行器が同じことをする。
//!
//! 通知は、変更を受理した直後に届く。古い世代で実行中の worker がいても、実体の内容は
//! [`crate::Effect::BackingReclaimed`] が出るまで手放してはならない (台帳 MEM-1)。

use crate::addr::{Access, BackingOffset, GuestAddr, GuestRange, Prot};
use crate::error::{Error, Invariant};
use crate::id::{BackingId, ProcessId};
use crate::io::HostError;
use crate::kernel::Kernel;
use crate::mem::{MapGen, MapSource, MemFault, MemFaultKind, Span};

/// 実体の内容を持つもの。
pub trait Contents {
    /// 実体 `backing` の `offset` から、`out` の長さぶんを読む。
    ///
    /// # 契約
    /// - 前: `offset` から `out` の長さぶんは実体の中にある @caller
    /// - 拒む: backend が読めなければ `HostError`。`out` は途中まで書いてあることがある
    /// - 後: `out` に実体のその部分の内容がある
    /// - 変える: out
    /// - 失敗: 変えうる out — 読み込みが途中で失敗したとき、読めたぶんは書いてある
    fn read(&self, backing: BackingId, offset: BackingOffset, out: &mut [u8]) -> Result<(), HostError>;

    /// 実体 `backing` の `offset` へ `data` を書く。
    ///
    /// # 契約
    /// - 前: `offset` から `data` の長さぶんは実体の中にある @caller
    /// - 拒む: backend が書けなければ `HostError`。途中まで書いてあることがある
    /// - 後: 実体のその部分の内容が `data` になる
    /// - 変える: self
    /// - 失敗: 変えうる self — 書き込みが途中で失敗したとき、書けたぶんは変わっている
    fn write(&mut self, backing: BackingId, offset: BackingOffset, data: &[u8]) -> Result<(), HostError>;
}

/// ゲストのアドレスでのアクセスが成功しなかった理由。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccessError {
    /// kome の呼び出しの失敗 (古い ID など)。
    Kernel(Error),
    /// ゲストのアクセスの失敗。範囲の中で最初に失敗したアドレスを持つ。何も読み書きしていない。
    Fault(MemFault),
    /// backend が内容を読み書きできなかった。書き込みは途中まで済んでいることがある。
    Host(HostError),
}

/// 書き込み時の複製の差し替え ([`privatize_observed`]) が成功しなかった理由。ゲストのアクセスではないので、
/// ゲストのアクセスの失敗 ([`AccessError::Fault`]) は起きない。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrivatizeError {
    /// kome の呼び出しの失敗 (差し替えを拒んだ、古い ID など)。何も書いていない。
    Kernel(Error),
    /// backend が内容を読み書きできなかった。新しい実体の内容は途中まで書いてあることがある。差し替えていない。
    Host(HostError),
}

/// 範囲を、連続してアクセスできる区間に分けて順に渡す。`visit` は (区間, 済んだバイト数, この区間のバイト数) を受け取る。
///
/// # 契約
/// - 拒む: `process` が無ければ `Kernel(..)`、範囲のどこかを `access` で触れなければ最初に失敗したアドレスの `Fault`、`visit` が失敗すれば `Host` @test(guest_access_crosses_mappings_and_fails_as_a_whole)
/// - 後: 範囲を、マッピングの境界で区切った連続した区間に分けて、先頭から順に一度ずつ `visit` へ渡した
fn walk(
    kernel: &Kernel,
    process: ProcessId,
    addr: GuestAddr,
    len: usize,
    access: Access,
    mut visit: impl FnMut(Span, usize, usize) -> Result<(), HostError>,
) -> Result<(), AccessError> {
    if len == 0 {
        // 長さ 0 のアクセスも、プロセスの ID は確かめる (古い ID での呼び出しを成功にしない)。
        kernel.map_generation(process).map_err(AccessError::Kernel)?;
    }
    let mut done = 0usize;
    while done < len {
        let rest = len.saturating_sub(done);
        let start = u64::try_from(done).ok().and_then(|done| addr.get().checked_add(done));
        let range = start.and_then(|start| GuestRange::new(GuestAddr::new(start), u64::try_from(rest).ok()?));
        // アドレスの端を越える範囲は、越える手前の位置で失敗する。
        let Some(range) = range else {
            let at = GuestAddr::new(start.unwrap_or(u64::MAX));
            return Err(AccessError::Fault(MemFault::new(at, MemFaultKind::Unmapped)));
        };
        let span = kernel.translate(process, range, access).map_err(AccessError::Kernel)?.map_err(AccessError::Fault)?;
        let take = usize::try_from(span.bytes()).unwrap_or(usize::MAX).min(rest);
        visit(span, done, take).map_err(AccessError::Host)?;
        done = done.saturating_add(take);
    }
    Ok(())
}

/// `process` のアドレス `addr` から、`out` の長さぶんを読む。基準の経路。
///
/// 範囲のどこかが読めなければ、何も読まずに、最初に失敗したアドレスを返す。
///
/// # 契約
/// - 拒む: `process` が無ければ `Kernel(..)`。範囲のどこかが読めなければ、何も読まずに最初に失敗したアドレスの `Fault`。backend が読めなければ `Host` @test(guest_access_crosses_mappings_and_fails_as_a_whole)
/// - 後: `out` に、ゲストのアドレス `addr` から見える内容がある。マッピングの境界をまたいでよい @test(guest_access_crosses_mappings_and_fails_as_a_whole)
/// - 変える: out
/// - 失敗: 変えうる out — `Host` のときは途中まで読んである。`Kernel` と `Fault` では何も変えない @test(guest_access_crosses_mappings_and_fails_as_a_whole)
pub fn guest_read<C: Contents + ?Sized>(
    kernel: &Kernel,
    contents: &C,
    process: ProcessId,
    addr: GuestAddr,
    out: &mut [u8],
) -> Result<(), AccessError> {
    walk(kernel, process, addr, out.len(), Access::Read, |_, _, _| Ok(()))?;
    walk(kernel, process, addr, out.len(), Access::Read, |span, done, take| {
        match out.get_mut(done..done.saturating_add(take)) {
            Some(part) => contents.read(span.backing(), span.offset(), part),
            None => Ok(()),
        }
    })
}

/// `process` のアドレス `addr` へ `data` を書く。基準の経路。
///
/// 範囲のどこかが書けなければ、何も書かずに、最初に失敗したアドレスを返す。
///
/// # 契約
/// - 拒む: `process` が無ければ `Kernel(..)`。範囲のどこかが書けなければ、何も書かずに最初に失敗したアドレスの `Fault`。backend が書けなければ `Host` @test(guest_access_crosses_mappings_and_fails_as_a_whole)
/// - 後: ゲストのアドレス `addr` から見える内容が `data` になる。マッピングの境界をまたいでよい @test(guest_access_crosses_mappings_and_fails_as_a_whole)
/// - 変える: contents
/// - 失敗: 変えうる contents — `Host` のときは途中まで書いてある。`Kernel` と `Fault` では何も変えない @test(guest_access_crosses_mappings_and_fails_as_a_whole)
pub fn guest_write<C: Contents + ?Sized>(
    kernel: &Kernel,
    contents: &mut C,
    process: ProcessId,
    addr: GuestAddr,
    data: &[u8],
) -> Result<(), AccessError> {
    walk(kernel, process, addr, data.len(), Access::Write, |_, _, _| Ok(()))?;
    walk(kernel, process, addr, data.len(), Access::Write, |span, done, take| {
        match data.get(done..done.saturating_add(take)) {
            Some(part) => contents.write(span.backing(), span.offset(), part),
            None => Ok(()),
        }
    })
}

/// [`guest_write`] と同じ。書いた内容を実行できる権限で見せているマッピングがあれば、そのコードを捨てさせる。
///
/// Personality や Host がゲストのメモリへ書く経路 (読み込んだファイルの内容、再配置) に使う。
///
/// - 見るのは書き込み先の範囲の権限ではなく、書いた実体である。同じ実体を別の範囲や別のプロセスへ
///   実行できる権限で見せていれば (別名)、そちらのコードも捨てさせる ([`Kernel::executable_views`])。
/// - backend が途中で失敗しても ([`AccessError::Host`])、内容は一部変わっているかもしれないので、
///   範囲の全体について捨てさせてから失敗を返す。何も書いていない失敗 ([`AccessError::Fault`]) では捨てない。
///
/// # 契約
/// - 拒む: `guest_write` と同じ。書いた実体を見せるマッピングを数えられなければ `Kernel(..)`
/// - 後: `guest_write` と同じに書き、書いた実体を実行できる権限で見せている全てのマッピングのコードを `code` に捨てさせる @test(a_write_through_another_view_drops_the_code_of_every_executable_view)
/// - 変える: contents, code
/// - 失敗: 変えうる contents, code — `Host` のときは途中まで書き、範囲の全体のコードを捨てさせてから返す。`Fault` では何も変えない @test(a_write_that_fails_partway_still_drops_the_code_it_may_have_changed)
pub fn guest_write_watched<C: Contents + ?Sized, K: CodeCache + ?Sized>(
    kernel: &Kernel,
    contents: &mut C,
    code: &mut K,
    process: ProcessId,
    addr: GuestAddr,
    data: &[u8],
) -> Result<(), AccessError> {
    // 一度目は範囲の全体が書けることを確かめる (書けなければ何も書かない)。二度目に、区間ごとにコードを
    // 捨てさせてから書く。backend が途中で失敗しても、残りの区間のコードは捨てさせる (書いた内容が
    // どこまで変わったかは分からない)。範囲を歩くのは二度だけである (自前レビュー 538391c P3)。
    walk(kernel, process, addr, data.len(), Access::Write, |_, _, _| Ok(()))?;
    let mut failed = None;
    let mut written = Ok(());
    walk(kernel, process, addr, data.len(), Access::Write, |span, done, take| {
        let len = u64::try_from(take).unwrap_or(u64::MAX);
        let seen = kernel.executable_views(span.backing(), span.offset(), len, |shown_in, range| code.invalidate(shown_in, range));
        if let Err(error) = seen {
            failed.get_or_insert(error);
        }
        if written.is_ok()
            && let Some(part) = data.get(done..done.saturating_add(take))
        {
            written = contents.write(span.backing(), span.offset(), part);
        }
        Ok(())
    })?;
    written.map_err(AccessError::Host)?;
    failed.map_or(Ok(()), |error| Err(AccessError::Kernel(error)))
}

/// アドレス空間の一つの変更。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapChange {
    /// 空いていた範囲へマッピングを置いた。予約だけのマッピングの権限は [`Prot::NONE`]。
    Mapped {
        /// 置いた範囲。
        range: GuestRange,
        /// 中身。
        source: MapSource,
        /// 権限。
        prot: Prot,
    },
    /// 範囲の中のマッピングを全て外した (範囲の中に、元から何も無い部分があってもよい)。
    Unmapped {
        /// 外した範囲。
        range: GuestRange,
    },
    /// 範囲の権限を変えた。
    Protected {
        /// 変えた範囲。
        range: GuestRange,
        /// 新しい権限。
        prot: Prot,
    },
    /// 書き込み時の複製の範囲を、自分だけの実体へ差し替えた ([`privatize_observed`])。範囲は一つのマッピングになった。
    Privatized {
        /// 差し替えた範囲。
        range: GuestRange,
        /// 新しい中身 (実体つき)。
        source: MapSource,
        /// 新しい権限 (書ける)。
        prot: Prot,
    },
}

impl MapChange {
    /// 変わった範囲。
    ///
    /// # 契約
    /// - 後: 変わった範囲 @test(every_accepted_space_change_is_told_once_and_drops_the_code_it_must)
    #[must_use]
    pub const fn range(&self) -> GuestRange {
        match self {
            MapChange::Mapped { range, .. } | MapChange::Unmapped { range } | MapChange::Protected { range, .. } | MapChange::Privatized { range, .. } => *range,
        }
    }

    /// この変更の前に変換したコードを、捨てなければならないか。
    ///
    /// 空いていた範囲へ置く変更では、その範囲に変換済みのコードは無い。外す変更と権限の変更では、
    /// 範囲の中のコードは実行できなくなったか、これから書き換えられるかもしれない。差し替えでは、範囲の
    /// コードは元の実体の頁から変換したもので、これからの書き込みは新しい実体へ行き、元の頁のコードを捨てさせない。
    ///
    /// # 契約
    /// - 後: 外す変更・権限の変更・差し替えでちょうど真 @test(every_accepted_space_change_is_told_once_and_drops_the_code_it_must)
    #[must_use]
    pub const fn invalidates_code(&self) -> bool {
        match self {
            MapChange::Mapped { .. } => false,
            MapChange::Unmapped { .. } | MapChange::Protected { .. } | MapChange::Privatized { .. } => true,
        }
    }
}

/// アドレス空間の変更を受け取るもの (メモリ backend、引いた結果の覚え書き、JIT のコード)。
pub trait SpaceObserver {
    /// `process` のアドレス空間が `change` のとおりに変わり、世代が `generation` になった。
    ///
    /// # 契約
    /// - 前: 変更は受理されたばかりで、`generation` はその後の世代 @caller
    /// - 後: 受け取り手は `change` を自分の写しに反映した
    /// - 変える: self
    fn changed(&mut self, process: ProcessId, generation: MapGen, change: MapChange);

    /// `process` のアドレス空間が無くなった。[`crate::Effect::ProcessExited`] を受けたホストが呼ぶ。
    ///
    /// # 契約
    /// - 前: `ProcessExited` を受けた @caller
    /// - 後: 受け取り手は `process` の写しを捨てた
    /// - 変える: self
    fn cleared(&mut self, process: ProcessId);
}

/// 借りている受け取り手も、受け取り手である。
impl<O: SpaceObserver + ?Sized> SpaceObserver for &mut O {
    fn changed(&mut self, process: ProcessId, generation: MapGen, change: MapChange) {
        (**self).changed(process, generation, change);
    }

    fn cleared(&mut self, process: ProcessId) {
        (**self).cleared(process);
    }
}

/// 二つの受け取り手。同じ通知を、先の受け取り手、後の受け取り手の順に知らせる。
#[derive(Debug)]
pub struct Both<A, B>(A, B);

impl<A, B> Both<A, B> {
    /// `first`、`second` の順に知らせる受け取り手。
    ///
    /// # 契約
    /// - 後: 通知を `first`、`second` の順に一度ずつ渡す受け取り手 @test(every_accepted_space_change_is_told_once_and_drops_the_code_it_must)
    pub const fn new(first: A, second: B) -> Both<A, B> {
        Both(first, second)
    }
}

impl<A: SpaceObserver, B: SpaceObserver> SpaceObserver for Both<A, B> {
    fn changed(&mut self, process: ProcessId, generation: MapGen, change: MapChange) {
        self.0.changed(process, generation, change);
        self.1.changed(process, generation, change);
    }

    fn cleared(&mut self, process: ProcessId) {
        self.0.cleared(process);
        self.1.cleared(process);
    }
}

/// [`Kernel::map`] を呼び、受理されたら `observer` へ知らせる。
///
/// # 契約
/// - 拒む: `Kernel::map` と同じ (何も変えず、何も知らせない) @test(map_refuses_bad_placements_without_changing_state)
/// - 後: `Kernel::map` の後と同じで、`observer` へ置いた変更を一度知らせる。予約だけなら権限は `NONE` で知らせる @test(every_accepted_space_change_is_told_once_and_drops_the_code_it_must)
/// - 変える: kernel.processes, kernel.backings, observer
/// - 失敗: 何も変えない @test(every_accepted_space_change_is_told_once_and_drops_the_code_it_must)
pub fn map_observed<O: SpaceObserver + ?Sized>(
    kernel: &mut Kernel,
    observer: &mut O,
    process: ProcessId,
    range: GuestRange,
    source: MapSource,
    prot: Prot,
) -> Result<MapGen, Error> {
    let generation = kernel.map(process, range, source, prot)?;
    let prot = match source {
        MapSource::Reserved => Prot::NONE,
        MapSource::Backing { .. } => prot,
    };
    observer.changed(process, generation, MapChange::Mapped { range, source, prot });
    Ok(generation)
}

/// [`Kernel::unmap`] を呼び、何かを外したら `observer` へ知らせる。
///
/// # 契約
/// - 拒む: `Kernel::unmap` と同じ (何も変えず、何も知らせない)
/// - 後: `Kernel::unmap` の後と同じで、何かを外したときだけ `observer` へ一度知らせる @test(every_accepted_space_change_is_told_once_and_drops_the_code_it_must)
/// - 変える: kernel.processes, kernel.backings, kernel.backing_bytes, kernel.threads, kernel.ready, kernel.effects, observer
/// - 失敗: 何も変えない @test(every_accepted_space_change_is_told_once_and_drops_the_code_it_must)
pub fn unmap_observed<O: SpaceObserver + ?Sized>(
    kernel: &mut Kernel,
    observer: &mut O,
    process: ProcessId,
    range: GuestRange,
) -> Result<u64, Error> {
    let bytes = kernel.unmap(process, range)?;
    // 外す呼び出しが通ったのでプロセスは生きている。世代を引けないのは kome の障害である。
    let generation = kernel.map_generation(process).map_err(|_| Error::Broken(Invariant::ProcessTree))?;
    if bytes != 0 {
        observer.changed(process, generation, MapChange::Unmapped { range });
    }
    Ok(bytes)
}

/// [`Kernel::protect`] を呼び、何かが変わったら `observer` へ知らせる。
///
/// # 契約
/// - 拒む: `process` が無ければ `Stale`/`Foreign`。他は `Kernel::protect` と同じ (何も変えず、何も知らせない)
/// - 後: `Kernel::protect` の後と同じで、世代が変わったときだけ `observer` へ一度知らせる @test(every_accepted_space_change_is_told_once_and_drops_the_code_it_must)
/// - 変える: kernel.processes, kernel.backings, kernel.threads, kernel.ready, kernel.effects, observer
/// - 失敗: 何も変えない @test(every_accepted_space_change_is_told_once_and_drops_the_code_it_must)
pub fn protect_observed<O: SpaceObserver + ?Sized>(
    kernel: &mut Kernel,
    observer: &mut O,
    process: ProcessId,
    range: GuestRange,
    prot: Prot,
) -> Result<MapGen, Error> {
    let before = kernel.map_generation(process)?;
    let generation = kernel.protect(process, range, prot)?;
    if generation != before {
        observer.changed(process, generation, MapChange::Protected { range, prot });
    }
    Ok(generation)
}

/// 写すときに一度に運ぶバイト数。
const COPY_CHUNK: usize = 256;

/// 書き込み時の複製の範囲の内容を `backing` の `offset` から先へ写し、[`Kernel::privatize`] で差し替えて、`observer` へ知らせる。
/// 書き込み時の複製の頁への書き込みが [`MemFaultKind::CopyOnWrite`] で失敗したとき、ホストは新しい実体を作って
/// (`Kernel::create_backing`) これを呼び、ゲストの書き込みをやり直させる。
///
/// 差し替えを準備 (確かめて席を取る) してから写すので、拒まれる差し替えでは何も書かない。内容を写せなければ差し替えない
/// (新しい実体の内容は途中まで書いてあることがある)。
///
/// # 契約
/// - 拒む: `Kernel::privatize` と同じ (割り当ての尽きも含め、何も変えず、何も書かず、何も知らせない) なら `PrivatizeError::Kernel`。backend が読み書きできなければ `PrivatizeError::Host` (差し替えない) @test(privatize_observed_copies_then_replaces_and_tells_once) @test(privatizing_refuses_what_is_not_copy_on_write_without_changing_state)
/// - 後: 新しい実体の `offset` から先に、範囲が差し替えの前に見せていた内容がある。範囲は新しい実体を書ける権限で見せ、`observer` へ一度知らせる @test(privatize_observed_copies_then_replaces_and_tells_once)
/// - 変える: contents, kernel.processes, kernel.backings, kernel.backing_bytes, kernel.threads, kernel.ready, kernel.effects, observer
/// - 失敗: 変えうる contents — `Host` のときは新しい実体の内容を途中まで書いてある。kernel と observer は変えない @test(privatize_observed_copies_then_replaces_and_tells_once)
pub fn privatize_observed<C: Contents + ?Sized, O: SpaceObserver + ?Sized>(
    kernel: &mut Kernel,
    contents: &mut C,
    observer: &mut O,
    process: ProcessId,
    range: GuestRange,
    backing: BackingId,
    offset: BackingOffset,
) -> Result<MapGen, PrivatizeError> {
    kernel.prepare_privatize(process, range, backing, offset).map_err(PrivatizeError::Kernel)?;
    let broken = PrivatizeError::Kernel(Error::Broken(Invariant::MemLayout));
    let mut from = range.start().get();
    let mut buffer = [0u8; COPY_CHUNK];
    loop {
        // 確かめが通ったので、範囲の全ては実体のあるマッピングが隙間なく見せている (`from` 以降で最初のマッピングは `from` を含む)。
        let info = kernel.next_mapping(process, GuestAddr::new(from)).map_err(PrivatizeError::Kernel)?.ok_or(broken)?;
        let MapSource::Backing { backing: old, offset: old_offset } = info.source() else { return Err(broken) };
        let until = info.range().last().get().min(range.last().get());
        let mut at = from;
        while at <= until {
            // 残りは `left + 1` バイト (u64 を超えうるので、足すのは usize へ移してから)。
            let left = until.checked_sub(at).ok_or(broken)?;
            let take = usize::try_from(left).ok().and_then(|left| left.checked_add(1)).map_or(COPY_CHUNK, |rest| rest.min(COPY_CHUNK));
            let chunk = buffer.get_mut(..take).ok_or(broken)?;
            let read_at = at.checked_sub(info.range().start().get()).and_then(|skip| old_offset.get().checked_add(skip)).ok_or(broken)?;
            let write_at = at.checked_sub(range.start().get()).and_then(|skip| offset.get().checked_add(skip)).ok_or(broken)?;
            contents.read(old, BackingOffset::new(read_at), chunk).map_err(PrivatizeError::Host)?;
            contents.write(backing, BackingOffset::new(write_at), chunk).map_err(PrivatizeError::Host)?;
            let Some(next) = at.checked_add(u64::try_from(take).map_err(|_| broken)?) else { break };
            at = next;
        }
        if until >= range.last().get() {
            break;
        }
        from = until.checked_add(1).ok_or(broken)?;
    }
    let generation = kernel.privatize(process, range, backing, offset).map_err(PrivatizeError::Kernel)?;
    let prot = kernel.next_mapping(process, range.start()).map_err(PrivatizeError::Kernel)?.ok_or(broken)?.prot();
    observer.changed(process, generation, MapChange::Privatized { range, source: MapSource::Backing { backing, offset }, prot });
    Ok(generation)
}

/// 変換済みのコードを持つもの (JIT のコードキャッシュ、解釈の覚え書き)。
pub trait CodeCache {
    /// `process` の `range` に重なるコードを捨てる。
    ///
    /// # 契約
    /// - 後: `process` の `range` に重なる変換済みのコードが無い
    /// - 変える: self
    fn invalidate(&mut self, process: ProcessId, range: GuestRange);

    /// `process` のコードを全て捨てる。
    ///
    /// # 契約
    /// - 後: `process` の変換済みのコードが無い
    /// - 変える: self
    fn forget(&mut self, process: ProcessId);
}

/// [`CodeCache`] を、アドレス空間の変更の受け取り手にする。
#[derive(Debug)]
pub struct CodeWatch<K> {
    cache: K,
}

impl<K: CodeCache> CodeWatch<K> {
    /// `cache` を包む。
    ///
    /// # 契約
    /// - 後: `cache` を包んだ受け取り手 @test(every_accepted_space_change_is_told_once_and_drops_the_code_it_must)
    #[must_use]
    pub const fn new(cache: K) -> CodeWatch<K> {
        CodeWatch { cache }
    }

    /// 包んでいるもの。
    ///
    /// # 契約
    /// - 後: 包んでいるものへの書き換えられる参照 @test(every_accepted_space_change_is_told_once_and_drops_the_code_it_must)
    /// - 変える: self.cache
    pub const fn cache(&mut self) -> &mut K {
        &mut self.cache
    }
}

impl<K: CodeCache> SpaceObserver for CodeWatch<K> {
    fn changed(&mut self, process: ProcessId, _generation: MapGen, change: MapChange) {
        if change.invalidates_code() {
            self.cache.invalidate(process, change.range());
        }
    }

    fn cleared(&mut self, process: ProcessId) {
        self.cache.forget(process);
    }
}
