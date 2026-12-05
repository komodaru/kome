//! ライセンス: リポジトリ全体を PolyForm Noncommercial License 1.0.0 にする約束。
//!
//! - 根の LICENSE は、Required Notice の行と、polyformproject.org が公開した 1.0.0 の本文そのまま
//!   (一字でも変えると別の条件になる)。本文は長さと FNV-1a (64 ビット) で照合する。
//! - LICENSE の他に、ライセンスの文のファイル (LICENSE-MIT・COPYING など) を置かない。
//! - 全ての Cargo.toml の `license` は SPDX の `PolyForm-Noncommercial-1.0.0`。`license.workspace = true` は
//!   ワークスペースの members だけが使える (外のクレートは根の値を継がず、表記が抜ける)。`license-file` は書かない。
//! - README.md は LICENSE へ繋いでライセンスの名前を書く。

use crate::{Repo, Report, Rule};

/// ライセンスの文。
const LICENSE: &str = "LICENSE";
/// 説明。
const README: &str = "README.md";
/// 根のマニフェスト。
const ROOT_MANIFEST: &str = "Cargo.toml";
/// SPDX の識別子。
const SPDX: &str = "PolyForm-Noncommercial-1.0.0";
/// LICENSE の一行目 (Required Notice)。
const NOTICE: &str = "Required Notice: Copyright 2026 菰樽 (https://github.com/komodaru/kome)";
/// 本文の一行目。
const TITLE: &str = "# PolyForm Noncommercial License 1.0.0\n";
/// 本文のバイト数。
const BODY_LEN: usize = 4563;
/// 本文の FNV-1a (64 ビット)。
const BODY_FNV: u64 = 0xcf71_f592_48dd_cd09;
/// README.md に書く、LICENSE への繋ぎ。
const README_LINK: &str = "[PolyForm Noncommercial License 1.0.0](LICENSE)";
/// ライセンスの文のファイルの名前の始まり (大文字小文字を区別しない)。
const LICENSE_NAMES: [&str; 4] = ["license", "licence", "copying", "unlicense"];
/// ライセンスの文に使う拡張子 (拡張子の無いものも含める)。コード (license.rs など) は文ではない。
const TEXT_EXTENSIONS: [&str; 4] = ["txt", "md", "markdown", "rst"];

/// FNV-1a (64 ビット)。
fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325_u64, |hash, &byte| (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3))
}

/// `text` の中で `line` と同じ行がある所 (1 始まり)。無ければ 1。
fn line_of(text: &str, line: &str) -> usize {
    text.lines().position(|each| each.trim() == line).map_or(1, |at| at.saturating_add(1))
}

/// ファイル名 (パスの最後) がライセンスの文の名前か。
fn is_license_name(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    let textual = name.rsplit_once('.').is_none_or(|(_, extension)| TEXT_EXTENSIONS.contains(&extension));
    textual && LICENSE_NAMES.iter().any(|start| name.starts_with(start))
}

/// LICENSE が Required Notice と 1.0.0 の本文そのものか。
fn license_text(repo: &Repo, report: &mut Report) {
    if !repo.has(LICENSE) {
        report.add(LICENSE, 1, "LICENSE が無い: Required Notice の行と PolyForm Noncommercial License 1.0.0 の本文を置く");
        return;
    }
    let text = repo.text(LICENSE);
    let Some(body) = text.strip_prefix(NOTICE).and_then(|rest| rest.strip_prefix("\n\n")) else {
        report.add(LICENSE, 1, format!("一行目が `{NOTICE}` で、その次が空行でない"));
        return;
    };
    if !body.starts_with(TITLE) || body.len() != BODY_LEN || fnv(body.as_bytes()) != BODY_FNV {
        report.add(LICENSE, 3, "本文が polyformproject.org の PolyForm Noncommercial License 1.0.0 と違う (公式の本文を一字も変えずに置く)");
    }
}

/// LICENSE の他にライセンスの文のファイルが無いか。
fn other_license_files(repo: &Repo, report: &mut Report) {
    for (path, _) in repo.under("", "") {
        if path != LICENSE && is_license_name(path) {
            report.add(path, 1, "LICENSE の他のライセンスの文を置かない (PolyForm Noncommercial License 1.0.0 だけにする)");
        }
    }
}

/// `path` のマニフェスト。読めなければ報告して `None`。
fn manifest(repo: &Repo, path: &str, report: &mut Report) -> Option<toml::Table> {
    match repo.text(path).parse::<toml::Table>() {
        Ok(table) => Some(table),
        Err(error) => {
            report.add(path, 1, format!("TOML として読めない: {error}"));
            None
        }
    }
}

/// 全ての Cargo.toml の `license` が SPDX の識別子か、members が根から継ぐか。
fn manifests(repo: &Repo, report: &mut Report) {
    let Some(root) = manifest(repo, ROOT_MANIFEST, report) else { return };
    let workspace = root.get("workspace");
    match workspace.and_then(|workspace| workspace.get("package")).and_then(|package| package.get("license")) {
        Some(license) if license.as_str() == Some(SPDX) => {}
        Some(_) => report.add_at(repo, ROOT_MANIFEST, "license", format!("[workspace.package] の license が `{SPDX}` でない")),
        None => report.add(ROOT_MANIFEST, line_of(repo.text(ROOT_MANIFEST), "[workspace.package]"), format!("[workspace.package] に license = \"{SPDX}\" が無い")),
    }
    let members: Vec<&str> = workspace.and_then(|workspace| workspace.get("members")).and_then(toml::Value::as_array).map_or(&[][..], Vec::as_slice).iter().filter_map(toml::Value::as_str).collect();
    let paths: Vec<&str> = repo.under("", "Cargo.toml").map(|(path, _)| path).filter(|path| *path == ROOT_MANIFEST || path.ends_with("/Cargo.toml")).collect();
    for path in paths {
        let Some(table) = manifest(repo, path, report) else { continue };
        let Some(package) = table.get("package") else { continue };
        let header = line_of(repo.text(path), "[package]");
        if package.get("license-file").is_some() {
            report.add_at(repo, path, "license-file", "license-file を書かない (license に SPDX の識別子を書く)");
        }
        let dir = path.strip_suffix("/Cargo.toml").unwrap_or("");
        let Some(license) = package.get("license") else {
            report.add(path, header, format!("[package] に license = \"{SPDX}\" が無い"));
            continue;
        };
        if let Some(name) = license.as_str() {
            if name != SPDX {
                report.add_at(repo, path, "license", format!("license が `{SPDX}` でない"));
            }
        } else if license.get("workspace").and_then(toml::Value::as_bool) != Some(true) {
            report.add_at(repo, path, "license", format!("license は文字列の `{SPDX}` か license.workspace = true で書く"));
        } else if !members.contains(&dir) {
            report.add_at(repo, path, "license", format!("ワークスペースの members でないクレートは license を継げない: license = \"{SPDX}\" と書く"));
        }
    }
}

/// README.md が LICENSE へ繋ぐ。
fn readme(repo: &Repo, report: &mut Report) {
    if !repo.text(README).contains(README_LINK) {
        report.add(README, 1, format!("ライセンスの表記 `{README_LINK}` が無い"));
    }
}

/// リポジトリ全体が PolyForm Noncommercial License 1.0.0 である。
pub(crate) fn polyform_noncommercial(repo: &Repo, report: &mut Report) {
    license_text(repo, report);
    other_license_files(repo, report);
    manifests(repo, report);
    readme(repo, report);
}

/// 自己試験: LICENSE を MIT License にする。
fn mit_text(repo: &mut Repo) {
    repo.edit(LICENSE, |_| "MIT License\n\nCopyright (c) 2026 菰樽\n\nPermission is hereby granted, free of charge, to any person obtaining a copy\n".to_owned());
}

/// 自己試験: 本文の一語を変える。
fn edited_clause(repo: &mut Repo) {
    repo.edit(LICENSE, |text| text.replacen("Any noncommercial purpose is a permitted purpose.", "Any purpose is a permitted purpose.", 1));
}

/// 自己試験: 本文の末尾の改行を落とす。
fn trimmed_end(repo: &mut Repo) {
    repo.edit(LICENSE, |text| text.trim_end().to_owned());
}

/// 自己試験: Required Notice の行を落とす。
fn no_notice(repo: &mut Repo) {
    repo.edit(LICENSE, |text| text.lines().skip(2).map(|line| format!("{line}\n")).collect());
}

/// 自己試験: LICENSE を消す。
fn no_license(repo: &mut Repo) {
    repo.remove(LICENSE);
}

/// 自己試験: 別のライセンスの文を足す。
fn second_license(repo: &mut Repo) {
    repo.append("LICENSE-MIT", "MIT License");
}

/// 自己試験: 下の階層に COPYING を足す。
fn nested_copying(repo: &mut Repo) {
    repo.append("crates/kome/COPYING", "GNU GENERAL PUBLIC LICENSE");
}

/// 自己試験: 拡張子の付いたライセンスの文を足す。
fn license_markdown(repo: &mut Repo) {
    repo.append("docs/LICENSE.md", "# Apache License 2.0");
}

/// 自己試験: members のクレートが MIT を名乗る。
fn member_mit(repo: &mut Repo) {
    repo.edit("crates/kome-trace/Cargo.toml", |text| text.replace("license.workspace = true", "license = \"MIT\""));
}

/// 自己試験: ワークスペースの外のクレートが根から継ぐ。
fn outside_inherits(repo: &mut Repo) {
    repo.edit("checks/noalloc/Cargo.toml", |text| text.replace(&["license = \"PolyForm-Non", "commercial-1.0.0\""].concat(), "license.workspace = true"));
}

/// 自己試験: fuzz のクレートの license を落とす。
fn missing(repo: &mut Repo) {
    repo.edit("fuzz/Cargo.toml", |text| text.replace(&["license = \"PolyForm-Non", "commercial-1.0.0\"\n"].concat(), ""));
}

/// 自己試験: license-file を足す。
fn license_file(repo: &mut Repo) {
    repo.edit("crates/kome-lint/Cargo.toml", |text| text.replacen("[package]\n", "[package]\nlicense-file = \"LICENSE\"\n", 1));
}

/// 自己試験: 根の値を二つのライセンスの選択にする。
fn dual_root(repo: &mut Repo) {
    repo.edit(ROOT_MANIFEST, |text| text.replace(&["license = \"PolyForm-Non", "commercial-1.0.0\""].concat(), "license = \"MIT OR PolyForm-Noncommercial-1.0.0\""));
}

/// 自己試験: README の表記を落とす。
fn readme_dropped(repo: &mut Repo) {
    repo.edit(README, |text| text.replace(&["[PolyForm Noncommercial License 1.0.0]", "(LICENSE)"].concat(), "MIT"));
}

/// 規則。
pub(crate) const RULE: Rule = Rule {
    id: "polyform-noncommercial",
    about: "LICENSE は Required Notice と PolyForm Noncommercial License 1.0.0 の本文そのもの、他のライセンスの文を置かない、全ての Cargo.toml の license は PolyForm-Noncommercial-1.0.0 (継ぐのは members だけ、license-file は書かない)、README.md は LICENSE へ繋ぐ",
    check: polyform_noncommercial,
    keeps: &[],
    breaks: &[mit_text, edited_clause, trimmed_end, no_notice, no_license, second_license, nested_copying, license_markdown, member_mit, outside_inherits, missing, license_file, dual_root, readme_dropped],
};
