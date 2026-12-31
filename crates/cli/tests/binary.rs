// SPDX-License-Identifier: GPL-3.0-or-later
//! Runs the real binary. Nothing here reaches the network or a phone: every command fails or
//! finishes before that, and PATH holds no adb.
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::process::{Command, Output, Stdio};

fn borealis(args: &[&str]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_borealis"));
    c.args(args)
        .env_clear()
        .env("PATH", "/nonexistent")
        .env("HOME", "/nonexistent")
        .stdin(Stdio::null());
    c
}

fn run(args: &[&str]) -> (i32, String, String) {
    let Output {
        status,
        stdout,
        stderr,
    } = borealis(args).output().unwrap();
    (
        status.code().unwrap(),
        String::from_utf8(stdout).unwrap(),
        String::from_utf8(stderr).unwrap(),
    )
}

#[test]
fn exit_codes() {
    for args in [
        &["--help"][..],
        &["--version"],
        &["mcp", "--help"],
        &["profiles"],
    ] {
        let (code, out, _) = run(args);
        assert!(code == 0 && !out.is_empty(), "{args:?}");
    }
    for args in [
        &[][..],
        &["nonsense"],
        &["info"],
        &["info", "../etc"],
        &["top", "--limit", "101"],
        &["search", "x", "--limit", "0"],
        &["profiles", "--locale", "korean"],
        &["download", "org.a.a", "org.b.b", "--version-code", "5"],
        &["mcp", "--allow-install"],
    ] {
        let (code, out, err) = run(args);
        assert!(
            code == 2 && out.is_empty() && !err.is_empty(),
            "{args:?}: {code} {out} {err}"
        );
    }
    let (code, out, err) = run(&["install", "org.a.a"]);
    assert!(
        code == 1 && out.is_empty() && err.contains("--yes"),
        "{err}"
    );
}

#[test]
fn json_errors() {
    for (args, code, name) in [
        (&["--json", "info", "../etc"][..], 2, "invalid_input"),
        (&["nonsense", "--json"], 2, "invalid_input"),
        (&["--json", "install", "org.a.a"], 1, "denied"),
        (&["--json", "devices"], 1, "adb"),
    ] {
        let (got, out, _) = run(args);
        let v: Value =
            serde_json::from_str(&out).unwrap_or_else(|e| panic!("{args:?}: {e}: {out}"));
        assert_eq!(
            (got, v["error"]["code"].as_str().unwrap()),
            (code, name),
            "{args:?}"
        );
        assert!(v["error"]["message"].is_string() && v["error"]["retryable"].is_boolean());
        assert_eq!(out.lines().count(), 1);
    }
    let out = borealis(&["profiles"])
        .env("BOREALIS_JSON", "1")
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(!v["profiles"].as_array().unwrap().is_empty());
}

#[test]
fn closed_pipe_is_quiet() {
    let mut child = borealis(&["profiles", "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    let mut err = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut err)
        .unwrap();
    assert_eq!((child.wait().unwrap().code(), err.as_str()), (Some(0), ""));
}

#[test]
fn mcp_over_stdio() {
    let mut child = borealis(&["mcp", "--allow-adb"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    for m in [
        json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "t", "version": "1" } } }),
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
        json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": { "name": "list_adb_devices" } }),
    ] {
        writeln!(input, "{m}").unwrap();
    }
    drop(input);
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(0));
    let answers: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(answers.len(), 3);
    assert_eq!(answers[0]["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(answers[1]["result"]["tools"].as_array().unwrap().len(), 11);
    assert_eq!(
        answers[2]["result"]["structuredContent"]["error"]["code"], "adb",
        "no adb on this PATH"
    );
}
