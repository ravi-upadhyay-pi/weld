//! Multi-mode fixture executable used by Weld CLI integration tests.

use std::collections::BTreeMap;
use std::env;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process;

use serde_json::Value;
use serde_json::json;

/// Dispatches test fixture subcommands: `upper`, `copy`, `copy-pairs`,
/// `discover-json`, `discover-static`, `run-cases`, `run-pass`, `run-malformed`,
/// `exit-with`, and `make-runner`.
fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let Some((mode, rest)) = args.split_first() else {
        panic!("usage: fixture_tool <mode> [args...]");
    };
    match mode.as_str() {
        "upper" => transform_upper(rest),
        "copy" => copy_file(rest),
        "copy-pairs" => copy_pairs(rest),
        "discover-json" => discover_json(),
        "discover-static" => discover_static(rest),
        "run-cases" => run_cases(),
        "run-pass" => run_pass(),
        "run-malformed" => run_malformed(),
        "exit-with" => exit_with(rest),
        "make-runner" => make_runner(rest),
        other => panic!("unknown fixture_tool mode: {other}"),
    }
}

fn transform_upper(args: &[String]) {
    let [src, dst] = args else {
        panic!("usage: fixture_tool upper <src> <dst>");
    };
    let text = fs::read_to_string(src).expect("read upper source");
    fs::write(dst, text.to_uppercase()).expect("write upper destination");
}

fn copy_file(args: &[String]) {
    let (prefix, src, dst) = match args {
        [src, dst] => ("", src, dst),
        [flag, prefix, src, dst] if flag == "--prefix" => (prefix.as_str(), src, dst),
        _ => panic!("usage: fixture_tool copy [--prefix <prefix>] <src> <dst>"),
    };
    let mut output = prefix.as_bytes().to_vec();
    output.extend_from_slice(&fs::read(src).expect("read copy source"));
    fs::write(dst, output).expect("write copy destination");
}

fn copy_pairs(args: &[String]) {
    assert!(
        !args.is_empty() && args.len().is_multiple_of(2),
        "usage: fixture_tool copy-pairs <src> <dst>..."
    );
    for pair in args.as_chunks::<2>().0 {
        let dst = Path::new(&pair[1]);
        if let Some(parent) = dst.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).expect("create copy-pairs destination dir");
        }
        let bytes = fs::read(&pair[0]).expect("read copy-pairs source");
        fs::write(dst, bytes).expect("write copy-pairs destination");
    }
}

fn discover_json() {
    let data = read_json_env("SRC");
    let map = data.as_object().expect("SRC must be a JSON object");
    let sorted: BTreeMap<&str, &Value> = map.iter().map(|(k, v)| (k.as_str(), v)).collect();
    let cases: Vec<Value> = sorted
        .into_iter()
        .map(|(id, spec)| json!({ "id": id, "fingerprint": spec["fp"], "inputs": [] }))
        .collect();
    write_json_env("WELD_MANIFEST", &json!({ "cases": cases }));
}

fn discover_static(args: &[String]) {
    assert!(
        !args.is_empty(),
        "usage: fixture_tool discover-static <id:fp>..."
    );
    let cases: Vec<Value> = args
        .iter()
        .map(|entry| {
            let (id, fingerprint) = entry
                .split_once(':')
                .expect("static case must use <id>:<fp> format");
            json!({ "id": id, "fingerprint": fingerprint, "inputs": [] })
        })
        .collect();
    write_json_env("WELD_MANIFEST", &json!({ "cases": cases }));
}

fn run_cases() {
    let request = read_json_env("WELD_REQUEST");
    let data = read_json_env("SRC");
    let requested = request["cases"]
        .as_array()
        .expect("WELD_REQUEST.cases must be an array");
    let mut any_failed = false;
    let mut results = Vec::with_capacity(requested.len());
    for item in requested {
        let id = item["id"].as_str().expect("case id must be a string");
        let passed = data[id]["pass"]
            .as_bool()
            .expect("case pass field must be a bool");
        if !passed {
            any_failed = true;
        }
        results.push(json!({
            "id": id,
            "outcome": if passed { "pass" } else { "fail" },
            "diagnostics": if passed { String::new() } else { format!("failed {id}") },
            "stdout": "",
            "stderr": "",
            "duration_ms": 1,
        }));
    }
    write_json_env("WELD_REPORT", &json!({ "results": results }));
    if any_failed {
        process::exit(1);
    }
}

fn run_pass() {
    let request = read_json_env("WELD_REQUEST");
    let requested = request["cases"]
        .as_array()
        .expect("WELD_REQUEST.cases must be an array");
    let results: Vec<Value> = requested
        .iter()
        .map(|item| json!({ "id": item["id"], "outcome": "pass" }))
        .collect();
    write_json_env("WELD_REPORT", &json!({ "results": results }));
}

fn run_malformed() {
    // Intentionally omits the second discovered case so callers verify atomic rejection.
    write_json_env(
        "WELD_REPORT",
        &json!({ "results": [{ "id": "tst1", "outcome": "pass" }] }),
    );
}

fn exit_with(args: &[String]) {
    let [code] = args else {
        panic!("usage: fixture_tool exit-with <code>");
    };
    let status: i32 = code.parse().expect("exit code must be an integer");
    process::exit(status);
}

fn make_runner(args: &[String]) {
    let [flag_file, dst] = args else {
        panic!("usage: fixture_tool make-runner <flag_file> <dst>");
    };
    let flag = fs::read_to_string(flag_file).expect("read flag file");
    if flag.contains("BROKEN") {
        process::exit(1);
    }
    let self_exe = env::current_exe().expect("resolve current executable");
    fs::copy(self_exe, dst).expect("copy fixture executable");
    #[cfg(unix)]
    fs::set_permissions(Path::new(dst), fs::Permissions::from_mode(0o755))
        .expect("mark generated runner executable");
}

fn read_json_env(var_name: &str) -> Value {
    let path = env::var(var_name).unwrap_or_else(|_| panic!("{var_name} must be set"));
    let text = fs::read_to_string(&path).unwrap_or_else(|err| panic!("read {path}: {err}"));
    serde_json::from_str(&text).unwrap_or_else(|err| panic!("parse {path}: {err}"))
}

fn write_json_env(var_name: &str, value: &Value) {
    let path = env::var(var_name).unwrap_or_else(|_| panic!("{var_name} must be set"));
    let encoded = serde_json::to_vec(value).expect("serialize JSON payload");
    fs::write(&path, encoded).unwrap_or_else(|err| panic!("write {path}: {err}"));
}
