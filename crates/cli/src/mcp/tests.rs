// SPDX-License-Identifier: GPL-3.0-or-later
//! Drives the real server loop over in-memory pipes with the fake backend.
use super::*;
use crate::fake::{Fake, TempDir};
use std::io::{pipe, BufReader, PipeReader, PipeWriter};
use std::thread::JoinHandle;

struct Client {
    input: Option<PipeWriter>,
    output: BufReader<PipeReader>,
    server: Option<JoinHandle<io::Result<()>>>,
    backend: Arc<Fake>,
    dir: TempDir,
}

fn start(adjust: impl FnOnce(&mut Config, &mut Fake)) -> Client {
    let dir = TempDir::new();
    let mut config = Config {
        download_dir: dir.path().join("root"),
        grace: Duration::from_millis(50),
        progress_every: Duration::ZERO,
        ..Config::default()
    };
    let mut fake = Fake::default();
    adjust(&mut config, &mut fake);
    let backend = Arc::new(fake);
    let (server_in, input) = pipe().unwrap();
    let (output, server_out) = pipe().unwrap();
    let shared = backend.clone();
    let server = std::thread::spawn(move || {
        serve(
            BufReader::new(server_in),
            Box::new(server_out),
            shared,
            config,
        )
    });
    Client {
        input: Some(input),
        output: BufReader::new(output),
        server: Some(server),
        backend,
        dir,
    }
}

fn plain() -> Client {
    let mut c = start(|_, _| {});
    c.handshake("2025-11-25");
    c
}

impl Client {
    fn raw(&mut self, line: &str) {
        let mut line = line.as_bytes().to_vec();
        line.push(b'\n');
        self.input.as_mut().unwrap().write_all(&line).unwrap();
    }
    fn send(&mut self, message: Value) {
        self.raw(&message.to_string());
    }
    /// The next message, or `None` once the server has closed its side.
    fn next(&mut self) -> Option<Value> {
        let mut line = String::new();
        self.output.read_line(&mut line).unwrap();
        (!line.is_empty()).then(|| {
            let v: Value = serde_json::from_str(&line).expect("stdout carries only JSON");
            for m in v.as_array().unwrap_or(&vec![v.clone()]) {
                assert_eq!(m["jsonrpc"], "2.0");
            }
            v
        })
    }
    fn read(&mut self) -> Value {
        self.next().expect("an answer")
    }
    fn ask(&mut self, id: i64, method: &str, params: Value) -> Value {
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        let answer = self.read();
        assert_eq!(answer["id"], id, "{answer}");
        answer
    }
    fn handshake(&mut self, version: &str) -> Value {
        let answer = self.ask(0, "initialize", json!({
            "protocolVersion": version, "capabilities": {}, "clientInfo": { "name": "test", "version": "1" },
        }));
        self.send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        answer
    }
    fn call(&mut self, name: &str, args: Value) -> Value {
        self.ask(1, "tools/call", json!({ "name": name, "arguments": args }))
    }
    /// The structured result of a successful call.
    fn good(&mut self, name: &str, args: Value) -> Value {
        let answer = self.call(name, args);
        let result = &answer["result"];
        assert_eq!(result["isError"], false, "{answer}");
        let text: Value =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(text, result["structuredContent"]);
        assert!(!answer.to_string().contains("SECRET"), "{answer}");
        text
    }
    /// The error code of a failed call.
    fn bad(&mut self, name: &str, args: Value) -> String {
        let answer = self.call(name, args);
        assert_eq!(answer["result"]["isError"], true, "{answer}");
        assert!(!answer.to_string().contains("SECRET"), "{answer}");
        let error = &answer["result"]["structuredContent"]["error"];
        assert!(error["message"].is_string() && error["retryable"].is_boolean());
        error["code"].as_str().unwrap().to_owned()
    }
    fn tool_names(&mut self) -> Vec<String> {
        let list = self.ask(2, "tools/list", json!({}));
        list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_owned())
            .collect()
    }
    fn release(&self) {
        self.backend.release.store(true, Ordering::SeqCst);
    }
    /// Closes stdin and returns everything the server still says.
    fn close(mut self) -> Vec<Value> {
        self.input = None;
        // The workers of a blocked fake keep the pipe open, so join first.
        self.server.take().unwrap().join().unwrap().unwrap();
        self.release();
        let mut rest = Vec::new();
        while let Some(m) = self.next() {
            rest.push(m);
        }
        rest
    }
}

fn blocked(_: &mut Config, f: &mut Fake) {
    f.release = AtomicBool::new(false);
}

fn modern(params: Value) -> Value {
    let mut params = params;
    params["_meta"][VERSION_KEY] = json!(MODERN);
    params["_meta"][CAPABILITIES_KEY] = json!({});
    params
}

#[test]
fn handshake_negotiates_the_version() {
    for (asked, given) in [
        ("2025-11-25", "2025-11-25"),
        ("2025-06-18", "2025-06-18"),
        ("2025-03-26", "2025-03-26"),
        ("2024-11-05", "2024-11-05"),
        ("1999-01-01", "2025-11-25"),
        // The stateless revision has no handshake, so a client that sends one is older.
        ("2026-07-28", "2025-11-25"),
    ] {
        let mut c = start(|_, _| {});
        let result = c.handshake(asked)["result"].clone();
        assert_eq!(result["protocolVersion"], given);
        assert_eq!(result["serverInfo"]["name"], "borealis");
        assert!(result["capabilities"]["tools"].is_object());
        assert!(result["instructions"]
            .as_str()
            .unwrap()
            .contains("untrusted data"));
        assert!(
            result.get("resultType").is_none(),
            "belongs to the stateless revision"
        );
        let structured = c.call("list_categories", json!({}))["result"]
            .get("structuredContent")
            .is_some();
        assert_eq!(structured, given >= "2025-06-18", "{given}");
        assert_eq!(c.close(), Vec::<Value>::new());
    }
    let mut c = start(|_, _| {});
    assert_eq!(
        c.ask(1, "initialize", json!({}))["error"]["code"],
        INVALID_PARAMS
    );
}

#[test]
fn stateless_revision() {
    let mut c = start(|_, _| {});
    let found = c.ask(1, "server/discover", modern(json!({})));
    let result = &found["result"];
    assert_eq!(result["supportedVersions"][0], MODERN);
    assert_eq!(result["resultType"], "complete");
    assert_eq!(result["_meta"][SERVER_KEY]["name"], "borealis");
    assert!(result["ttlMs"].is_u64() && result["cacheScope"].is_string());
    let list = c.ask(2, "tools/list", modern(json!({})));
    assert_eq!(list["result"]["resultType"], "complete");
    assert!(list["result"]["ttlMs"].is_u64());
    let call = c.ask(
        3,
        "tools/call",
        modern(json!({ "name": "list_categories" })),
    );
    assert_eq!(call["result"]["resultType"], "complete");
    assert_eq!(
        call["result"]["structuredContent"]["categories"][0]["id"],
        "TOOLS"
    );
    assert_eq!(
        c.ask(4, "ping", modern(json!({})))["error"]["code"],
        NO_METHOD,
        "removed in this revision"
    );

    let mut wrong = modern(json!({}));
    wrong["_meta"][VERSION_KEY] = json!("1900-01-01");
    let error = c.ask(5, "tools/list", wrong)["error"].clone();
    assert_eq!(error["code"], BAD_VERSION);
    assert_eq!(error["data"]["requested"], "1900-01-01");
    assert_eq!(error["data"]["supported"][0], MODERN);
    let mut no_capabilities = modern(json!({}));
    no_capabilities["_meta"]
        .as_object_mut()
        .unwrap()
        .remove(CAPABILITIES_KEY);
    assert_eq!(
        c.ask(6, "tools/list", no_capabilities)["error"]["code"],
        INVALID_PARAMS
    );
    for method in ["tools/list", "server/discover"] {
        assert_eq!(
            c.ask(7, method, json!({}))["error"]["code"],
            INVALID_PARAMS,
            "no version at all"
        );
    }
    // Both eras work side by side after a handshake.
    c.handshake("2025-06-18");
    assert!(c.ask(8, "tools/list", json!({}))["result"]
        .get("resultType")
        .is_none());
    assert!(c.ask(9, "tools/list", modern(json!({})))["result"]
        .get("resultType")
        .is_some());
}

#[test]
fn subscriptions_are_acknowledged_and_closed() {
    let mut c = start(|_, _| {});
    for id in ["a", "b"] {
        let params = modern(json!({ "notifications": { "toolsListChanged": true } }));
        c.send(json!({ "jsonrpc": "2.0", "id": id, "method": "subscriptions/listen", "params": params }));
        let ack = c.read();
        assert_eq!(ack["method"], "notifications/subscriptions/acknowledged");
        assert_eq!(ack["params"]["_meta"][SUBSCRIPTION_KEY], id);
        assert_eq!(ack["params"]["notifications"], json!({}));
    }
    c.send(json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": "a" } }));
    let rest = c.close();
    assert_eq!(rest.len(), 1);
    assert_eq!(
        (&rest[0]["id"], &rest[0]["result"]["resultType"]),
        (&json!("b"), &json!("complete"))
    );
}

#[test]
fn lists_tools_by_flag() {
    let safe = [
        "search_apps",
        "suggest_queries",
        "get_app_details",
        "get_similar_apps",
        "get_top_charts",
        "list_categories",
        "get_data_safety",
        "list_app_files",
        "download_app",
    ];
    let mut c = plain();
    assert_eq!(c.tool_names(), safe);
    for hidden in ["list_adb_devices", "check_updates", "install_app"] {
        let error = c.call(hidden, json!({}))["error"].clone();
        assert_eq!(error["code"], INVALID_PARAMS);
        assert!(error["message"].as_str().unwrap().contains("--allow-adb"));
    }
    assert_eq!(c.backend.count("adb_devices"), 0);
    let with = |adb, install| {
        let mut c = start(|cfg, _| (cfg.allow_adb, cfg.allow_install) = (adb, install));
        c.handshake("2025-11-25");
        c.tool_names()[safe.len()..].to_vec()
    };
    assert_eq!(with(true, false), ["list_adb_devices", "check_updates"]);
    assert_eq!(
        with(true, true),
        ["list_adb_devices", "check_updates", "install_app"]
    );
    assert!(with(false, true).is_empty(), "installs need both flags");
}

#[test]
fn tool_definitions_are_strict() {
    let mut c = start(|cfg, _| (cfg.allow_adb, cfg.allow_install) = (true, true));
    c.handshake("2025-11-25");
    let list = c.ask(1, "tools/list", json!({}))["result"]["tools"].clone();
    let hint = |name: &str, hint: &str| {
        list.as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == name)
            .unwrap()["annotations"][hint]
            .clone()
    };
    for t in list.as_array().unwrap() {
        let schema = &t["inputSchema"];
        assert_eq!(
            (&schema["type"], &schema["additionalProperties"]),
            (&json!("object"), &json!(false))
        );
        assert!(t["description"].as_str().unwrap().len() > 80);
        for (name, p) in schema["properties"].as_object().unwrap() {
            assert!(p["description"].is_string(), "{} {name}", t["name"]);
            let bounded = match p["type"].as_str().unwrap() {
                "string" => p.get("maxLength").or(p.get("enum")).is_some(),
                "array" => p.get("maxItems").is_some(),
                "integer" => p.get("maximum").is_some() && p.get("minimum").is_some(),
                "boolean" => true,
                other => panic!("schema.rs does not check {other}"),
            };
            assert!(bounded, "{} {name}", t["name"]);
        }
        for r in schema["required"].as_array().unwrap() {
            assert!(schema["properties"].get(r.as_str().unwrap()).is_some());
        }
    }
    assert_eq!(hint("search_apps", "readOnlyHint"), true);
    assert_eq!(hint("download_app", "readOnlyHint"), false);
    assert_eq!(hint("download_app", "destructiveHint"), false);
    assert_eq!(hint("install_app", "destructiveHint"), true);
    assert_eq!(hint("list_adb_devices", "openWorldHint"), false);
    assert_eq!(
        c.ask(2, "tools/list", json!({ "cursor": "x" }))["error"]["code"],
        INVALID_PARAMS
    );
}

#[test]
fn every_tool_answers() {
    let mut c = start(|cfg, _| (cfg.allow_adb, cfg.allow_install) = (true, true));
    c.handshake("2025-11-25");
    let v = c.good("search_apps", json!({ "query": "browser", "limit": 5 }));
    assert_eq!(
        (v["apps"].as_array().unwrap().len(), &v["next_cursor"]),
        (5, &json!("1:p1"))
    );
    assert!(v["apps"][0].get("description").is_none());
    let v = c.good(
        "search_apps",
        json!({ "query": "browser", "limit": 2.0, "cursor": "1:p1" }),
    );
    assert_eq!(v["apps"][0]["package"], "org.page1.app1");
    assert_eq!(
        c.good("suggest_queries", json!({ "query": "fire" }))["suggestions"][0],
        "fire one"
    );
    let v = c.good(
        "get_app_details",
        json!({ "packages": ["org.a.a", "org.missing.x", "org.webonly.x"] }),
    );
    assert_eq!(
        (&v["apps"][0]["version_code"], &v["not_found"]),
        (&json!(100), &json!(["org.missing.x"]))
    );
    assert_eq!(v["partial"], json!(["org.webonly.x"]));
    assert!(v["apps"][0].get("icon_url").is_none() && v["apps"][1].get("version_code").is_none());
    let v = c.good(
        "get_app_details",
        json!({ "packages": ["org.a.a"], "full": true }),
    );
    assert!(v["apps"][0].get("icon_url").is_some());
    assert!(v.get("not_found").is_none() && v.get("partial").is_none());
    let v = c.good(
        "get_similar_apps",
        json!({ "package": "org.a.a", "limit": 3 }),
    );
    assert_eq!(v["clusters"][1]["apps"].as_array().unwrap().len(), 1);
    assert_eq!(
        c.good("get_top_charts", json!({}))["apps"]
            .as_array()
            .unwrap()
            .len(),
        20
    );
    assert_eq!(c.backend.last("top"), "top_free APPLICATION 20");
    assert_eq!(
        c.good("list_categories", json!({}))["categories"][0]["title"],
        "Tools"
    );
    let v = c.good("get_data_safety", json!({ "package": "org.a.a" }));
    assert_eq!(
        (&v["collected"][0]["category"], &v["shared"]),
        (&json!("Location"), &json!([]))
    );
    let v = c.good(
        "list_app_files",
        json!({ "package": "org.a.a", "version_code": 9 }),
    );
    assert_eq!(
        (&v["version_code"], &v["total_size"], &v["files"][0]["kind"]),
        (&json!(9), &json!(3000), &json!("base"))
    );
    let v = c.good(
        "download_app",
        json!({ "package": "org.a.a", "subdirectory": "tools/x" }),
    );
    let dir = c
        .dir
        .path()
        .join("root/tools/x/org.a.a/100")
        .canonicalize()
        .unwrap();
    assert_eq!(
        v["files"][0]["path"],
        dir.join("base.apk").to_str().unwrap()
    );
    assert_eq!(
        c.good("list_adb_devices", json!({}))["devices"][0]["serial"],
        "FAKE1"
    );
    let v = c.good("check_updates", json!({ "serial": "FAKE1" }));
    assert_eq!(
        (&v["updates"][0]["package"], &v["not_on_play"]),
        (&json!("org.a.a"), &json!(1))
    );
    let v = c.good("install_app", json!({ "package": "org.a.a" }));
    assert_eq!(
        (&v["installed"], &v["serial"]),
        (&json!(true), &json!("FAKE1"))
    );
    assert_eq!(
        c.backend.last("install"),
        "FAKE1 base.apk config.arm64_v8a.apk"
    );
    assert_eq!(c.close(), Vec::<Value>::new());
}

#[test]
fn installs_only_on_a_device_that_fits() {
    let mut c = start(|cfg, fake| {
        (cfg.allow_adb, cfg.allow_install) = (true, true);
        fake.devices[0].sdk = 30;
    });
    c.handshake("2025-11-25");
    assert_eq!(
        c.bad("install_app", json!({ "package": "org.a.a" })),
        "not_supported"
    );
    assert_eq!(
        c.bad(
            "install_app",
            json!({ "package": "org.a.a", "serial": "OTHER" })
        ),
        "adb"
    );
    assert_eq!(c.backend.count("download") + c.backend.count("install"), 0);
}

#[test]
fn bad_arguments_are_tool_errors() {
    let mut c = plain();
    for (tool, args) in [
        ("search_apps", json!({})),
        ("search_apps", json!({ "query": "" })),
        ("search_apps", json!({ "query": 5 })),
        ("search_apps", json!({ "query": "x", "limit": 0 })),
        ("search_apps", json!({ "query": "x", "limit": 51 })),
        ("search_apps", json!({ "query": "x", "limit": 1.5 })),
        ("search_apps", json!({ "query": "x", "limit": "5" })),
        ("search_apps", json!({ "query": "x", "cursor": "made up" })),
        ("search_apps", json!({ "query": "x".repeat(201) })),
        (
            "search_apps",
            json!({ "query": "x", "device": "/etc/passwd" }),
        ),
        ("get_app_details", json!({ "packages": [] })),
        ("get_app_details", json!({ "packages": "org.a.a" })),
        (
            "get_app_details",
            json!({ "packages": vec!["org.a.a"; 11] }),
        ),
        (
            "get_app_details",
            json!({ "packages": ["org.a.a"], "full": "yes" }),
        ),
        ("get_top_charts", json!({ "chart": "top_new" })),
        ("get_top_charts", json!({ "limit": 101 })),
        ("download_app", json!({ "package": "../../etc" })),
        (
            "download_app",
            json!({ "package": "org.a.a", "version_code": -1 }),
        ),
    ] {
        assert_eq!(c.bad(tool, args.clone()), "invalid_input", "{tool} {args}");
    }
    assert_eq!(
        c.bad("get_app_details", json!({ "packages": ["org.missing.x"] })),
        "not_found"
    );
    assert_eq!(
        c.bad("list_app_files", json!({ "package": "org.missing.x" })),
        "not_found"
    );
    assert_eq!(
        c.bad("list_app_files", json!({ "package": "org.leaky.x" })),
        "network"
    );
    assert_eq!(c.backend.count("download"), 0);
}

#[test]
fn downloads_stay_inside_the_root() {
    let mut c = plain();
    let (root, out) = (c.dir.path().join("root"), c.dir.path().join("out"));
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir(&out).unwrap();
    std::os::unix::fs::symlink(&out, root.join("link")).unwrap();
    for sub in [
        "..",
        "../out",
        "a/../../out",
        out.to_str().unwrap(),
        "link",
        "link/deeper",
        "a\u{0}b",
    ] {
        assert_eq!(
            c.bad(
                "download_app",
                json!({ "package": "org.a.a", "subdirectory": sub })
            ),
            "denied",
            "{sub}"
        );
    }
    std::os::unix::fs::symlink(&out, root.join("org.a.a")).unwrap();
    assert_eq!(
        c.bad("download_app", json!({ "package": "org.a.a" })),
        "denied"
    );
    assert_eq!(c.backend.count("download"), 0);
    assert_eq!(std::fs::read_dir(&out).unwrap().count(), 0);
}

#[test]
fn protocol_errors() {
    let mut c = start(|cfg, _| cfg.max_line = 500);
    c.raw("{nonsense");
    let answer = c.read();
    assert_eq!(
        (&answer["error"]["code"], &answer["id"]),
        (&json!(PARSE), &Value::Null)
    );
    c.handshake("2025-06-18");
    c.raw("\u{0}\u{1}");
    assert_eq!(c.read()["error"]["code"], PARSE);
    c.raw("");
    c.raw(&format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"{}\"}}",
        "x".repeat(10_000)
    ));
    assert_eq!(
        c.read()["error"]["code"],
        INVALID_REQUEST,
        "one answer for one long line"
    );
    c.raw(&"[".repeat(400));
    assert_eq!(c.read()["error"]["code"], PARSE, "deep nesting");
    for (message, code, id) in [
        (json!(5), INVALID_REQUEST, Value::Null),
        (
            json!({ "jsonrpc": "2.0", "id": 1 }),
            INVALID_REQUEST,
            json!(1),
        ),
        (
            json!({ "jsonrpc": "1.0", "id": 1, "method": "ping" }),
            INVALID_REQUEST,
            json!(1),
        ),
        (
            json!({ "jsonrpc": "2.0", "id": null, "method": "ping" }),
            INVALID_REQUEST,
            Value::Null,
        ),
        (
            json!({ "jsonrpc": "2.0", "id": 1.5, "method": "ping" }),
            INVALID_REQUEST,
            Value::Null,
        ),
        (
            json!({ "jsonrpc": "2.0", "id": "x", "method": "resources/list" }),
            NO_METHOD,
            json!("x"),
        ),
        (
            json!({ "jsonrpc": "2.0", "id": 1, "method": "ping", "params": [1] }),
            INVALID_PARAMS,
            json!(1),
        ),
        (
            json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call" }),
            INVALID_PARAMS,
            json!(1),
        ),
        (
            json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": "rm" } }),
            INVALID_PARAMS,
            json!(1),
        ),
        (
            json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": "search_apps", "arguments": [] } }),
            INVALID_PARAMS,
            json!(1),
        ),
        (json!([]), INVALID_REQUEST, Value::Null),
        (
            json!([{ "jsonrpc": "2.0", "id": 1, "method": "ping" }]),
            INVALID_REQUEST,
            Value::Null,
        ),
    ] {
        c.send(message.clone());
        let answer = c.read();
        assert_eq!(
            (&answer["error"]["code"], &answer["id"]),
            (&json!(code), &id),
            "{message}"
        );
    }
    // Neither answers nor notifications get a reply, whatever they say.
    c.send(json!({ "jsonrpc": "2.0", "id": 9, "result": {} }));
    c.send(json!({ "jsonrpc": "2.0", "method": "notifications/unknown" }));
    c.send(json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "download_app", "arguments": { "package": "org.a.a" } } }));
    c.send(json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": 77 } }));
    c.send(json!({ "jsonrpc": "2.0", "id": 3, "method": "ping" }));
    assert_eq!(c.read()["result"], json!({}));
    assert_eq!(c.backend.count("download"), 0);
}

#[test]
fn batches_only_where_they_exist() {
    let mut c = start(blocked);
    c.handshake("2025-03-26");
    c.send(json!([
        { "jsonrpc": "2.0", "id": 1, "method": "ping" },
        { "jsonrpc": "2.0", "method": "notifications/unknown" },
        { "jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": { "name": "search_apps", "arguments": { "query": "slow" } } },
        { "jsonrpc": "2.0", "id": 3, "method": "initialize", "params": { "protocolVersion": "2025-03-26" } },
        { "jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": { "name": "search_apps", "arguments": { "query": "slow" } } },
        7,
    ]));
    c.send(json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": 4 } }));
    assert_eq!(c.ask(5, "ping", json!({}))["result"], json!({}));
    c.release();
    let answers = c.read();
    let mut ids: Vec<String> = answers
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["id"].to_string())
        .collect();
    ids.sort();
    assert_eq!(ids, ["1", "2", "3", "null"]);
    c.send(json!([{ "jsonrpc": "2.0", "method": "notifications/unknown" }]));
    assert_eq!(
        c.close(),
        Vec::<Value>::new(),
        "only notifications, so no answer"
    );
}

#[test]
fn ping_answers_during_a_download_and_progress_grows() {
    let mut c = start(blocked);
    c.handshake("2025-11-25");
    c.send(json!({ "jsonrpc": "2.0", "id": "dl", "method": "tools/call", "params": {
        "name": "download_app", "arguments": { "package": "org.a.a" }, "_meta": { "progressToken": "t" },
    }}));
    let first = c.read();
    assert_eq!(first["method"], "notifications/progress");
    assert_eq!(
        (
            &first["params"]["progressToken"],
            &first["params"]["progress"]
        ),
        (&json!("t"), &json!(1))
    );
    assert_eq!(first["params"]["total"], 3000);
    assert_eq!(c.ask(7, "ping", json!({}))["result"], json!({}));
    c.send(json!({ "jsonrpc": "2.0", "id": "dl", "method": "ping" }));
    assert_eq!(
        c.read()["error"]["code"],
        INVALID_REQUEST,
        "the id is in use"
    );
    c.release();
    assert_eq!(
        c.read()["params"]["progress"],
        3000,
        "the repeated value was dropped"
    );
    assert_eq!(c.read()["id"], "dl");
}

#[test]
fn cancelled_calls_stay_silent() {
    let mut c = start(blocked);
    c.handshake("2025-11-25");
    c.send(json!({ "jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {
        "name": "download_app", "arguments": { "package": "org.a.a" }, "_meta": { "progressToken": 1 },
    }}));
    assert_eq!(c.read()["method"], "notifications/progress");
    c.send(json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": 5, "reason": "test" } }));
    assert_eq!(c.ask(6, "ping", json!({}))["result"], json!({}));
    c.release();
    let backend = c.backend.clone();
    assert_eq!(c.close(), Vec::<Value>::new());
    // The work itself stops, and is not mistaken for an expired link and started again.
    assert_eq!(
        (backend.count("stopped"), backend.count("download")),
        (1, 1)
    );
}

#[test]
fn many_calls_share_a_few_workers() {
    let mut c = start(blocked);
    c.handshake("2025-11-25");
    let total = MAX_WORKERS + MAX_QUEUE + 1;
    for id in 0..total {
        c.send(json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": { "name": "search_apps", "arguments": { "query": "slow" } } }));
        if id < MAX_WORKERS {
            // Let the workers take their jobs, so that the queue length is known below.
            while c.backend.count("search") <= id {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }
    let refused = c.read();
    assert_eq!(refused["id"], total - 1);
    assert_eq!(
        refused["result"]["structuredContent"]["error"]["code"],
        "rate_limited"
    );
    c.release();
    let mut ids: Vec<u64> = (1..total)
        .map(|_| c.read()["id"].as_u64().unwrap())
        .collect();
    ids.sort();
    assert_eq!(ids, (0..total as u64 - 1).collect::<Vec<_>>());
}

#[test]
fn end_of_input() {
    assert_eq!(start(|_, _| {}).close(), Vec::<Value>::new());
    // A call in flight may finish within the grace period...
    let mut c = start(|cfg, _| cfg.grace = Duration::from_secs(10));
    c.handshake("2025-11-25");
    c.send(json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": "list_categories" } }));
    assert_eq!(c.close().len(), 1);
    // ...but cannot hold up the exit for longer. An unfinished last line still counts.
    let mut c = start(blocked);
    c.handshake("2025-11-25");
    c.send(json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": "search_apps", "arguments": { "query": "slow" } } }));
    c.input
        .as_mut()
        .unwrap()
        .write_all(br#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#)
        .unwrap();
    let begun = Instant::now();
    let rest = c.close();
    assert_eq!((rest.len(), &rest[0]["id"]), (1, &json!(2)));
    assert!(begun.elapsed() < Duration::from_secs(5));
}

#[test]
fn a_client_that_stopped_reading_cannot_block_the_exit() {
    let mut c = start(|_, _| {});
    c.handshake("2025-11-25");
    // Worker threads fill the pipe and hang on it while the reading thread stays free.
    for id in 0..MAX_QUEUE as i64 {
        let params = json!({ "name": "search_apps", "arguments": { "query": "x", "limit": 12 } });
        c.send(json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": params }));
    }
    c.input = None;
    let begun = Instant::now();
    c.server.take().unwrap().join().unwrap().unwrap();
    assert!(begun.elapsed() < Duration::from_secs(4));
}

#[test]
fn stops_when_the_client_is_gone() {
    let Client {
        mut input,
        output,
        server,
        ..
    } = plain();
    drop(output);
    let input = input.as_mut().unwrap();
    for _ in 0..2 {
        // The second write may already find the server gone.
        let _ = input.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n");
    }
    server.unwrap().join().unwrap().unwrap();
}

#[test]
fn a_crash_is_contained_when_the_build_unwinds() {
    let mut c = plain();
    assert_eq!(
        c.call("search_apps", json!({ "query": "panic" }))["error"]["code"],
        -32603
    );
    c.good("list_categories", json!({}));
}
