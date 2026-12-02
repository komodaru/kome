//! kome の本体のソース (`crates/kome/src/*.rs`) を、呼び先の契約として読む一覧 (`KOME_LIBRARY`) にする。

use std::path::Path;

fn main() -> Result<(), String> {
    let manifest = std::env::var("CARGO_MANIFEST_DIR").map_err(|error| error.to_string())?;
    let out = std::env::var("OUT_DIR").map_err(|error| error.to_string())?;
    let src = Path::new(&manifest).join("../kome/src");
    println!("cargo::rerun-if-changed={}", src.display());
    let mut names: Vec<String> = std::fs::read_dir(&src)
        .map_err(|error| format!("{}: {error}", src.display()))?
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.ends_with(".rs"))
        .collect();
    names.sort();
    if names.is_empty() {
        return Err(format!("{} に kome のソースが無い", src.display()));
    }
    let mut text = String::from("&[\n");
    for name in names {
        let path = src.join(&name);
        let path = path.canonicalize().map_err(|error| format!("{}: {error}", path.display()))?;
        println!("cargo::rerun-if-changed={}", path.display());
        text.push_str(&format!("    (\"crates/kome/src/{name}\", include_str!({:?})),\n", path.display().to_string()));
    }
    text.push_str("]\n");
    std::fs::write(Path::new(&out).join("kome_library.rs"), text).map_err(|error| error.to_string())
}
