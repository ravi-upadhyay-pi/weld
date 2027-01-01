//! Cross-platform deterministic word-list indexer and comparator for the catalog example.

use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::process;

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let Some((mode, rest)) = args.split_first() else {
        panic!("usage: catalog_tool <index|check> [args...]");
    };
    match mode.as_str() {
        "index" => write_index(rest),
        "check" => check_equal(rest),
        other => panic!("unknown catalog_tool mode: {other}"),
    }
}

fn write_index(args: &[String]) {
    let Some((out_path, srcs)) = args.split_first() else {
        panic!("usage: catalog_tool index <out> <srcs...>");
    };
    let mut lines = BTreeSet::new();
    for src in srcs {
        let text = fs::read_to_string(src).unwrap_or_else(|err| panic!("read {src}: {err}"));
        for line in normalize_newlines(&text).lines() {
            lines.insert(line.to_string());
        }
    }
    let mut output = lines.into_iter().collect::<Vec<_>>().join("\n");
    if !output.is_empty() {
        output.push('\n');
    }
    fs::write(out_path, output).unwrap_or_else(|err| panic!("write {out_path}: {err}"));
}

fn check_equal(args: &[String]) {
    let [actual_path, expected_path] = args else {
        panic!("usage: catalog_tool check <actual> <expected>");
    };
    let actual = normalize_newlines(
        &fs::read_to_string(actual_path).unwrap_or_else(|err| panic!("read {actual_path}: {err}")),
    );
    let expected = normalize_newlines(
        &fs::read_to_string(expected_path)
            .unwrap_or_else(|err| panic!("read {expected_path}: {err}")),
    );
    if actual != expected {
        eprintln!(
            "catalog mismatch between {actual_path} and {expected_path}\n--- actual ---\n{actual}--- expected ---\n{expected}"
        );
        process::exit(1);
    }
}

fn normalize_newlines(text: &str) -> String {
    text.replace("\r\n", "\n")
}
