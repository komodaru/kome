#!/usr/bin/env bash
# cargo-mutants の結果を分類ごとに数え、表にする (レビュー 3c0c986 §5)。
# 時間切れ (timeout) は、終了コード 3 で成功にしても、試験の失敗で検出した (caught) とは別に数える。時間切れが
# あれば警告の注記を出す。表は $GITHUB_STEP_SUMMARY があればそこへ足し、無ければ標準出力へ書く。
#
# 使い方: mutants-summary.sh <caught.txt などの入ったディレクトリ> <見出し>
set -euo pipefail
dir="$1"
label="$2"
count() {
    if [ -f "$dir/$1.txt" ]; then
        awk 'NF { n++ } END { print n + 0 }' "$dir/$1.txt"
    else
        echo 0
    fi
}
caught=$(count caught)
missed=$(count missed)
timeout=$(count timeout)
unviable=$(count unviable)
total=$((caught + missed + timeout + unviable))
table="### 変異試験 ($label)

| 分類 | 数 |
| --- | ---: |
| 対象になった変異 | $total |
| 試験の失敗で検出 (caught) | $caught |
| 時間切れ (timeout。検出とは数えない) | $timeout |
| ビルドできない (unviable) | $unviable |
| 生き残り (missed) | $missed |
"
if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
    printf '%s\n' "$table" >> "$GITHUB_STEP_SUMMARY"
else
    printf '%s\n' "$table"
fi
if [ "$timeout" -ne 0 ]; then
    echo "::warning title=変異試験の時間切れ ($label)::$timeout 件の変異が時間切れ。試験の失敗では検出していない (一覧は mutants.out/timeout.txt)"
fi
