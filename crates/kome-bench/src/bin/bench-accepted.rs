//! 一つ前のコミットと時間で比べない操作の名前を、一行に一つ書き出す (`kome_bench::accepted`)。
//!
//! 引数: 前のコミットの docs/bench-gate.tsv、今の docs/bench-gate.tsv、前のコミットの
//! docs/bench-counts.tsv、今の docs/bench-counts.tsv。`scripts/ci/bench-gate.sh` が使う。

use std::process::ExitCode;

fn read(path: &str) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|error| format!("{path}: {error}"))
}

fn run() -> Result<Vec<String>, String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [gate_before, gate_now, counts_before, counts_now] = args.as_slice() else {
        return Err("引数は 4 つ: 前の bench-gate.tsv、今の bench-gate.tsv、前の bench-counts.tsv、今の bench-counts.tsv".into());
    };
    kome_bench::accepted(&read(gate_before)?, &read(gate_now)?, &read(counts_before)?, &read(counts_now)?)
}

fn main() -> ExitCode {
    match run() {
        Ok(names) => {
            names.iter().for_each(|name| println!("{name}"));
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("bench-accepted: {error}");
            ExitCode::FAILURE
        }
    }
}
