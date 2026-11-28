//! 二つの記録を揃えて比べる。保存してある記録 (kome-trace の tests/golden/basic.trace) を書き換えて、
//! 照合値を付け直した記録と比べる。

#[cfg(test)]
mod diff {
use kome_trace::{Sealer, contents};
use kome_trace_diff::{Row, Unreadable, compare};
use proptest::prelude::*;

const GOLDEN: &str = include_str!("../../kome-trace/tests/golden/basic.trace");

/// 照合値を外した内容の列。
fn lines() -> Vec<String> {
    contents(GOLDEN).unwrap().into_iter().map(str::to_owned).collect()
}

/// 内容の列に照合値を付け直す。
fn seal(lines: &[String]) -> String {
    let mut sealer = Sealer::default();
    for line in lines {
        sealer.line(line);
    }
    sealer.take()
}

/// 揃えた行から、左と右の内容の列を作り直す。
fn sides(rows: &[Row<'_>]) -> (Vec<String>, Vec<String>) {
    let (mut left, mut right) = (Vec::new(), Vec::new());
    for row in rows {
        match row {
            Row::Same { text, .. } => {
                left.push((*text).to_owned());
                right.push((*text).to_owned());
            }
            Row::Removed { text, .. } => left.push((*text).to_owned()),
            Row::Added { text, .. } => right.push((*text).to_owned()),
        }
    }
    (left, right)
}

#[test]
fn the_same_recording_has_no_difference() {
    let comparison = compare(GOLDEN, GOLDEN).unwrap();
    assert!(comparison.same());
    assert_eq!(comparison.first_difference(), None);
    assert_eq!(comparison.render(3), "");
    assert_eq!(comparison.rows().len(), lines().len());
}

/// 返答が一つ違う: その行で分かれ、照合値が後の全ての行で違っても、違う行は一組だけ。
#[test]
fn a_changed_reply_is_one_removed_and_one_added_line() {
    let mut changed = lines();
    let at = changed.iter().position(|line| line.starts_with("< ") && line.contains("Ok(Done)")).unwrap();
    changed[at] = changed[at].replace("Ok(Done)", "Err(Refused(NotMapped))");
    let right = seal(&changed);
    assert_ne!(GOLDEN.lines().last(), right.lines().last(), "照合値は後の行で全て違う");
    let comparison = compare(GOLDEN, &right).unwrap();
    assert_eq!(comparison.first_difference(), Some((at + 1, at + 1)));
    let differing: Vec<&Row<'_>> = comparison.rows().iter().filter(|row| !matches!(row, Row::Same { .. })).collect();
    assert_eq!(differing.len(), 2, "{differing:?}");
    let shown = comparison.render(1);
    assert!(shown.contains(&format!("- {:>5} {:>5} | {}", at + 1, "", lines()[at])), "{shown}");
    assert!(shown.contains(&format!("+ {:>5} {:>5} | {}", "", at + 1, changed[at])), "{shown}");
    assert_eq!(shown.lines().count(), 4, "前後 1 行と、違う二行: {shown}");
}

/// 入力と返答が一組増えた: 後ろの同じ入力と返答は揃い、増えた二行だけが `+` に出る (行ごとに比べると、
/// そこから後の全ての行が違って見える)。
#[test]
fn an_inserted_step_keeps_the_rest_aligned() {
    let mut longer = lines();
    let at = longer.iter().position(|line| line.starts_with("> ")).unwrap() + 10;
    longer.insert(at, "< effects=0 ready=2 running=0 now=0 alive=1/2/6/1/0/0/1 Ok(Done)".to_owned());
    longer.insert(at, "> SetPriority t0 9".to_owned());
    let right = seal(&longer);
    let comparison = compare(GOLDEN, &right).unwrap();
    let added: Vec<usize> = comparison.rows().iter().filter_map(|row| if let Row::Added { right, .. } = row { Some(*right) } else { None }).collect();
    assert_eq!(added, [at + 1, at + 2]);
    assert!(comparison.rows().iter().all(|row| !matches!(row, Row::Removed { .. })));
    assert_eq!(comparison.first_difference(), Some((at + 1, at + 1)));
}

/// 片方が途中で終わった (適用の途中で落ちた記録): 残りは `-` に出る。
#[test]
fn a_shorter_recording_ends_with_removed_lines() {
    let all = lines();
    let right = seal(&all[..all.len() - 5]);
    let comparison = compare(GOLDEN, &right).unwrap();
    assert_eq!(comparison.first_difference(), Some((all.len() - 4, all.len() - 4)));
    assert_eq!(comparison.rows().iter().filter(|row| matches!(row, Row::Removed { .. })).count(), 5);
}

#[test]
fn a_line_without_its_seal_is_unreadable() {
    let broken = format!("{GOLDEN}> CreateProcess Bits64 4096\n");
    assert_eq!(compare(&broken, GOLDEN), Err(Unreadable::Left));
    assert_eq!(compare(GOLDEN, &broken), Err(Unreadable::Right));
}

/// 記録の書き換え: 位置 (内容の列の中の割合) と、行を消す・足す・置き換える。
#[derive(Clone, Debug)]
enum Edit {
    Remove(prop::sample::Index),
    Insert(prop::sample::Index, String),
    Replace(prop::sample::Index, String),
}

fn edits() -> impl Strategy<Value = Vec<Edit>> {
    let text = "[> <][a-zA-Z0-9 ()=/]{0,24}";
    let edit = prop_oneof![
        any::<prop::sample::Index>().prop_map(Edit::Remove),
        (any::<prop::sample::Index>(), text).prop_map(|(at, line)| Edit::Insert(at, line)),
        (any::<prop::sample::Index>(), text).prop_map(|(at, line)| Edit::Replace(at, line)),
    ];
    proptest::collection::vec(edit, 0..12)
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 300, ..ProptestConfig::default() })]

    /// どう書き換えても: 揃えた行から両方の記録の内容が元の順に戻り、最初に分かれた行は共通の
    /// 先頭の次で、同じ記録どうしは同じ。
    #[test]
    fn the_rows_rebuild_both_recordings(edits in edits()) {
        let left = lines();
        let mut right = left.clone();
        for edit in edits {
            match edit {
                Edit::Remove(at) if !right.is_empty() => { right.remove(at.index(right.len())); }
                Edit::Remove(_) => {}
                Edit::Insert(at, line) => { let at = at.index(right.len() + 1); right.insert(at, line); }
                Edit::Replace(at, line) if !right.is_empty() => { let at = at.index(right.len()); right[at] = line; }
                Edit::Replace(_, _) => {}
            }
        }
        let (left_text, right_text) = (seal(&left), seal(&right));
        let comparison = compare(&left_text, &right_text).unwrap();
        let (rebuilt_left, rebuilt_right) = sides(comparison.rows());
        prop_assert_eq!(&rebuilt_left, &left);
        prop_assert_eq!(&rebuilt_right, &right);
        let common = left.iter().zip(&right).take_while(|(a, b)| a == b).count();
        let expected = (left != right).then_some((common + 1, common + 1));
        prop_assert_eq!(comparison.first_difference(), expected);
        prop_assert_eq!(comparison.same(), left == right);
        prop_assert!(compare(&right_text, &right_text).unwrap().same());
    }
}
}
