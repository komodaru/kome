//! `kome-trace-diff <左の記録> <右の記録> [--context <行の数>]`
//!
//! 二つの記録を揃えて比べ、最初に分かれた行と、違う所の前後を出す。同じなら 0、違えば 1、
//! 読めなければ 2 で終わる。

use std::process::ExitCode;

/// 前後に見せる行の既定の数。
const CONTEXT: usize = 3;

fn main() -> ExitCode {
    match run(std::env::args().skip(1).collect()) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(why) => {
            eprintln!("kome-trace-diff: {why}");
            ExitCode::from(2)
        }
    }
}

/// 比べて、同じなら `true`。
fn run(args: Vec<String>) -> Result<bool, String> {
    let usage = "使い方: kome-trace-diff <左の記録> <右の記録> [--context <行の数>]";
    let (paths, context) = match args.as_slice() {
        [left, right] => ([left, right], CONTEXT),
        [left, right, flag, count] if flag == "--context" => ([left, right], count.parse().map_err(|_| usage.to_owned())?),
        _ => return Err(usage.to_owned()),
    };
    let [left, right] = paths.map(|path| std::fs::read_to_string(path).map_err(|error| format!("{path}: {error}")));
    let (left, right) = (left?, right?);
    let comparison = kome_trace_diff::compare(&left, &right).map_err(|side| format!("{side:?} の記録に照合値の無い行がある"))?;
    let Some((at_left, at_right)) = comparison.first_difference() else {
        println!("同じ");
        return Ok(true);
    };
    println!("最初に分かれた行: 左 {at_left}、右 {at_right}");
    print!("{}", comparison.render(context));
    Ok(false)
}
