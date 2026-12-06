//! kome-trace の Kani の証明。

use crate::words::take_permit;

/// 再生が持つ実行権の列から、名指した位置の実行権を一度だけ取り出し、ほかの位置は変えない。名指しが無いか
/// 列の外なら、何も取り出さず何も変えない。
#[kani::proof]
fn a_held_permit_is_taken_once_from_its_place_only() {
    let mut held: [Option<u8>; 3] = kani::any();
    let before = held;
    let at: Option<usize> = kani::any();
    let taken = take_permit(&mut held, at);
    match at.filter(|at| *at < held.len()) {
        Some(at) => {
            assert!(taken == before[at] && held[at].is_none());
            for other in 0..held.len() {
                assert!(other == at || held[other] == before[other]);
            }
            assert!(take_permit(&mut held, Some(at)).is_none());
        }
        None => assert!(taken.is_none() && held == before),
    }
}
