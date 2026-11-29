// cargo の wasm32-wasip1 の試験を Node の WASI で動かす (CARGO_TARGET_WASM32_WASIP1_RUNNER)。
// 試験の実行ファイルと引数をそのまま渡し、終了の番号を返す。
import { readFile } from "node:fs/promises";
import { WASI } from "node:wasi";
import { argv, env, exit } from "node:process";

const [file, ...args] = argv.slice(2);
const wasi = new WASI({ version: "preview1", args: [file, ...args], env, preopens: { "/": "/" }, returnOnExit: true });
const module = await WebAssembly.compile(await readFile(file));
const instance = await WebAssembly.instantiate(module, wasi.getImportObject());
exit(wasi.start(instance));
