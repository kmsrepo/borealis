// SPDX-License-Identifier: GPL-3.0-or-later
//! MCP server: JSON-RPC 2.0, one message per line, over stdin and stdout.
//!
//! Two protocol eras share the process. Revision 2026-07-28 is stateless: every request names
//! its version in `_meta`, and `server/discover` replaces the handshake. Older revisions open
//! with `initialize`, which selects the version for all requests without that metadata.
//!
//! The reading thread answers everything except `tools/call`, which goes to worker threads.
mod schema;
#[cfg(test)]
mod tests;
mod tools;

use crate::backend::Backend;
use crate::view;
use borealis_core::Error;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::io::{self, BufRead, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use tools::{Ctx, Tool, INSTRUCTIONS, TOOLS};

const MODERN: &str = "2026-07-28";
/// Newest first; the first is offered when a client asks for something unknown.
const LEGACY: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
/// The only revision with JSON-RPC batches.
const BATCHES: &str = "2025-03-26";

const VERSION_KEY: &str = "io.modelcontextprotocol/protocolVersion";
const CAPABILITIES_KEY: &str = "io.modelcontextprotocol/clientCapabilities";
const SERVER_KEY: &str = "io.modelcontextprotocol/serverInfo";
const SUBSCRIPTION_KEY: &str = "io.modelcontextprotocol/subscriptionId";

const PARSE: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const NO_METHOD: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const BAD_VERSION: i64 = -32022;

const MAX_WORKERS: usize = 8;
const MAX_QUEUE: usize = 128;
const MAX_SUBSCRIPTIONS: usize = 16;
const TTL_MS: u64 = 3_600_000;

pub struct Config {
    pub download_dir: PathBuf,
    pub allow_adb: bool,
    pub allow_install: bool,
    /// Longest accepted input line in bytes.
    pub max_line: usize,
    /// How long calls in flight may still finish after the client closed stdin.
    pub grace: Duration,
    /// Shortest time between two progress notifications of one call.
    pub progress_every: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            download_dir: crate::cli::DEFAULT_DOWNLOAD_DIR.into(),
            allow_adb: false,
            allow_install: false,
            max_line: 1024 * 1024,
            grace: Duration::from_secs(3),
            progress_every: Duration::from_millis(250),
        }
    }
}

// ---- shared state ---------------------------------------------------------------------------

/// Poisoning only happens if a tool panicked; the data stays usable.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Sink {
    out: Box<dyn Write + Send>,
    /// Set when the client is gone or the server is shutting down; nothing is written after it.
    /// Shared with the server, so that it can be read while a write is blocked.
    closed: Arc<AtomicBool>,
}

impl Sink {
    fn send(&mut self, message: &Value) {
        if self.closed.load(Ordering::SeqCst) {
            return;
        }
        // One write per line, and JSON escapes newlines, so messages cannot run into each other.
        let line = format!("{message}\n");
        if self
            .out
            .write_all(line.as_bytes())
            .and_then(|()| self.out.flush())
            .is_err()
        {
            self.closed.store(true, Ordering::SeqCst);
        }
    }
}

struct Server {
    backend: Arc<dyn Backend>,
    config: Config,
    sink: Mutex<Sink>,
    closed: Arc<AtomicBool>,
    calls: Mutex<HashMap<String, Arc<Call>>>,
    /// Signalled when a call leaves `calls`.
    finished: Condvar,
    queue: Mutex<Queue>,
    work: Condvar,
}

#[derive(Default)]
struct Queue {
    jobs: VecDeque<Job>,
    workers: usize,
    idle: usize,
    closed: bool,
}

struct Job {
    call: Arc<Call>,
    tool: &'static Tool,
    args: Value,
    token: Option<Value>,
}

/// A request that has been read but not answered.
struct Call {
    id: Value,
    era: Era,
    batch: Option<Arc<Mutex<Batch>>>,
    /// Answered or cancelled. Changes only under the sink lock, so that nothing about this call
    /// is written afterwards.
    done: AtomicBool,
}

/// Collects the answers of a JSON-RPC batch.
struct Batch {
    pending: usize,
    answers: Vec<Value>,
}

#[derive(Clone, Copy, PartialEq)]
enum Era {
    Legacy(&'static str),
    Modern,
}

/// The JSON text of an id tells 1 and "1" apart.
fn key(id: &Value) -> String {
    id.to_string()
}

fn rpc_error(code: i64, message: impl Into<String>) -> Value {
    json!({ "code": code, "message": message.into() })
}

impl Server {
    /// Ends a call: `None` means it was cancelled or needs no answer.
    fn finish(&self, call: &Call, answer: Option<Result<Value, Value>>) {
        let mut sink = lock(&self.sink);
        if call.done.swap(true, Ordering::SeqCst) {
            return;
        }
        // Before the answer goes out, because the client may reuse the id as soon as it reads it.
        // Lock order: sink, then calls.
        lock(&self.calls).remove(&key(&call.id));
        let answer = answer.map(|a| match a {
            Ok(result) => {
                json!({ "jsonrpc": "2.0", "id": call.id, "result": decorate(result, call.era) })
            }
            Err(error) => json!({ "jsonrpc": "2.0", "id": call.id, "error": error }),
        });
        match &call.batch {
            None => {
                if let Some(answer) = answer {
                    sink.send(&answer);
                }
            }
            Some(batch) => {
                let mut batch = lock(batch);
                batch.answers.extend(answer);
                settle(&mut batch, &mut sink);
            }
        }
        self.finished.notify_all();
    }

    fn notify(&self, call: &Call, method: &str, params: Value) {
        let mut sink = lock(&self.sink);
        if !call.done.load(Ordering::SeqCst) {
            sink.send(&json!({ "jsonrpc": "2.0", "method": method, "params": params }));
        }
    }

    fn enqueue(self: &Arc<Self>, job: Job) {
        let mut q = lock(&self.queue);
        if q.jobs.len() >= MAX_QUEUE {
            drop(q);
            let busy =
                Error::RateLimited("too many calls are waiting; let some finish first".into());
            return self.finish(&job.call, Some(Ok(tool_error(&busy, job.call.era))));
        }
        q.jobs.push_back(job);
        if q.idle < q.jobs.len() && q.workers < MAX_WORKERS {
            let server = self.clone();
            match std::thread::Builder::new()
                .name("tool".into())
                .spawn(move || server.worker())
            {
                Ok(_) => q.workers += 1,
                Err(e) if q.workers == 0 => {
                    if let Some(job) = q.jobs.pop_back() {
                        drop(q);
                        self.finish(&job.call, Some(Ok(tool_error(&Error::Io(e), job.call.era))));
                    }
                    return;
                }
                Err(_) => {}
            }
        }
        self.work.notify_one();
    }

    fn worker(&self) {
        let mut q = lock(&self.queue);
        while !q.closed {
            if let Some(job) = q.jobs.pop_front() {
                drop(q);
                self.run(&job);
                q = lock(&self.queue);
            } else {
                q.idle += 1;
                q = self.work.wait(q).unwrap_or_else(PoisonError::into_inner);
                q.idle -= 1;
            }
        }
    }

    fn run(&self, job: &Job) {
        let cancelled = || job.call.done.load(Ordering::SeqCst);
        if cancelled() {
            return;
        }
        // Last value sent and when. The protocol wants every value to be larger than the last.
        let last: Mutex<Option<(u64, Instant)>> = Mutex::new(None);
        let progress = |done: u64, total: u64, message: &str| {
            let Some(token) = &job.token else { return };
            let mut last = lock(&last);
            if let Some((value, at)) = *last {
                let finished = total > 0 && done >= total;
                if done <= value || (!finished && at.elapsed() < self.config.progress_every) {
                    return;
                }
            }
            *last = Some((done, Instant::now()));
            let mut params =
                json!({ "progressToken": token, "progress": done, "message": message });
            if total > 0 {
                params["total"] = json!(total);
            }
            self.notify(&job.call, "notifications/progress", params);
        };
        let ctx = Ctx {
            backend: &*self.backend,
            config: &self.config,
            progress: &progress,
            cancelled: &cancelled,
        };
        // Contains a bug in one tool; the release profile unwinds for this reason.
        let result = catch_unwind(AssertUnwindSafe(|| job.tool.call(&job.args, &ctx)));
        let answer = match result {
            Ok(Ok(value)) => Ok(tool_result(value, false, job.call.era)),
            Ok(Err(e)) => Ok(tool_error(&e, job.call.era)),
            Err(_) => Err(rpc_error(-32603, "the tool crashed")),
        };
        self.finish(&job.call, Some(answer));
    }

    fn cancel(&self, params: &Value) {
        let Some(call) = lock(&self.calls).get(&key(&params["requestId"])).cloned() else {
            return;
        };
        let reason: String = view::clean(params["reason"].as_str().unwrap_or("no reason given"))
            .chars()
            .take(200)
            .collect();
        log(&format!(
            "request {} cancelled: {}",
            call.id,
            reason.replace('\n', " ")
        ));
        self.finish(&call, None);
    }
}

fn settle(batch: &mut Batch, sink: &mut Sink) {
    batch.pending -= 1;
    if batch.pending == 0 && !batch.answers.is_empty() {
        sink.send(&Value::Array(std::mem::take(&mut batch.answers)));
    }
}

/// Diagnostics go to stderr, and a closed stderr is no reason to stop.
fn log(message: &str) {
    let _ = writeln!(io::stderr(), "borealis: {message}");
}

fn server_info() -> Value {
    json!({ "name": "borealis", "title": "Borealis", "version": env!("CARGO_PKG_VERSION") })
}

/// Adds what the stateless revision requires in every result.
fn decorate(mut result: Value, era: Era) -> Value {
    if era == Era::Modern {
        result["resultType"] = json!("complete");
        if !result["_meta"].is_object() {
            result["_meta"] = json!({});
        }
        result["_meta"][SERVER_KEY] = server_info();
    }
    result
}

fn tool_result(value: Value, is_error: bool, era: Era) -> Value {
    let mut result = json!({
        "content": [{ "type": "text", "text": value.to_string() }],
        "isError": is_error,
    });
    // Structured content arrived with 2025-06-18.
    if !matches!(era, Era::Legacy("2025-03-26" | "2024-11-05")) {
        result["structuredContent"] = value;
    }
    result
}

fn tool_error(e: &Error, era: Era) -> Value {
    tool_result(view::error_json(e), true, era)
}

// ---- reading ----------------------------------------------------------------------------------

enum Line {
    End,
    TooLong,
    Text(Vec<u8>),
}

/// Reads one line but never keeps more than `max` bytes of it.
fn read_line(input: &mut impl BufRead, max: usize) -> io::Result<Line> {
    let (mut line, mut too_long, mut any) = (Vec::new(), false, false);
    loop {
        let chunk = match input.fill_buf() {
            Ok(chunk) => chunk,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if chunk.is_empty() && !any {
            return Ok(Line::End);
        }
        any = true;
        let newline = chunk.iter().position(|&b| b == b'\n');
        let part = &chunk[..newline.unwrap_or(chunk.len())];
        too_long |= line.len() + part.len() > max;
        if too_long {
            line = Vec::new();
        } else {
            line.extend_from_slice(part);
        }
        let ended = newline.is_some() || chunk.is_empty();
        let used = newline.map_or(chunk.len(), |n| n + 1);
        input.consume(used);
        if ended {
            return Ok(if too_long {
                Line::TooLong
            } else {
                Line::Text(line)
            });
        }
    }
}

/// Serves until the client closes `input`.
pub fn serve(
    mut input: impl BufRead,
    out: Box<dyn Write + Send>,
    backend: Arc<dyn Backend>,
    config: Config,
) -> io::Result<()> {
    let closed = Arc::new(AtomicBool::new(false));
    let server = Arc::new(Server {
        backend,
        config,
        sink: Mutex::new(Sink {
            out,
            closed: closed.clone(),
        }),
        closed,
        calls: Mutex::default(),
        finished: Condvar::new(),
        queue: Mutex::default(),
        work: Condvar::new(),
    });
    let mut session = Session {
        server: server.clone(),
        version: None,
        subscriptions: Vec::new(),
    };
    let result = loop {
        match read_line(&mut input, server.config.max_line) {
            Ok(Line::End) => break Ok(()),
            Ok(Line::TooLong) => {
                session.refuse(
                    INVALID_REQUEST,
                    format!("message longer than {} bytes", server.config.max_line),
                );
            }
            Ok(Line::Text(line)) if line.iter().all(u8::is_ascii_whitespace) => {}
            Ok(Line::Text(line)) => match serde_json::from_slice(&line) {
                Ok(message) => session.receive(message),
                Err(e) => session.refuse(PARSE, format!("not valid JSON: {e}")),
            },
            Err(e) => break Err(e),
        }
        if server.closed.load(Ordering::SeqCst) {
            break Ok(());
        }
    };
    // On its own thread, so that not even a client that stopped reading can hold up the exit.
    let limit = server.config.grace + Duration::from_secs(1);
    let (done, wait) = mpsc::channel();
    let closing = std::thread::Builder::new().spawn(move || {
        session.shut_down();
        let _ = done.send(());
    });
    if closing.is_ok() {
        let _ = wait.recv_timeout(limit);
    }
    result
}

/// Owned by the reading thread.
struct Session {
    server: Arc<Server>,
    /// Negotiated by `initialize`.
    version: Option<&'static str>,
    /// Open `subscriptions/listen` requests. The tool list never changes, so they stay silent.
    subscriptions: Vec<Arc<Call>>,
}

impl Session {
    /// Answers input whose id is unknown. 2025-11-25 leaves the id out, JSON-RPC and the older
    /// revisions send null.
    fn refuse(&self, code: i64, message: String) {
        let mut answer = json!({ "jsonrpc": "2.0", "id": null, "error": rpc_error(code, message) });
        if self.version == Some(LEGACY[0]) {
            if let Some(map) = answer.as_object_mut() {
                map.remove("id");
            }
        }
        lock(&self.server.sink).send(&answer);
    }

    fn receive(&mut self, message: Value) {
        let Value::Array(items) = message else {
            return self.dispatch(message, None);
        };
        if self.version != Some(BATCHES) {
            return self.refuse(
                INVALID_REQUEST,
                format!("batches exist only in protocol version {BATCHES}"),
            );
        }
        if items.is_empty() || items.len() > MAX_QUEUE {
            return self.refuse(
                INVALID_REQUEST,
                format!("a batch must have 1 to {MAX_QUEUE} messages"),
            );
        }
        let batch = Arc::new(Mutex::new(Batch {
            pending: items.len(),
            answers: Vec::new(),
        }));
        for item in items {
            self.dispatch(item, Some(&batch));
        }
    }

    fn dispatch(&mut self, message: Value, batch: Option<&Arc<Mutex<Batch>>>) {
        let Value::Object(mut m) = message else {
            return self.reject(Value::Null, batch, "a message must be a JSON object");
        };
        let id = m.remove("id");
        let valid_id = id
            .as_ref()
            .is_none_or(|i| i.is_string() || i.is_i64() || i.is_u64());
        let known_id = if valid_id {
            id.clone().unwrap_or_default()
        } else {
            Value::Null
        };
        let method = match m.remove("method") {
            Some(Value::String(method)) if m.get("jsonrpc") == Some(&json!("2.0")) => method,
            // We send no requests, so an answer cannot be meant for us.
            None if m.contains_key("result") || m.contains_key("error") => return self.skip(batch),
            _ => return self.reject(known_id, batch, "not a JSON-RPC 2.0 request"),
        };
        if !valid_id {
            return self.reject(Value::Null, batch, "id must be a string or an integer");
        }
        let params = m.remove("params").unwrap_or_default();
        let Some(id) = id else {
            if method == "notifications/cancelled" {
                self.server.cancel(&params);
            }
            return self.skip(batch);
        };
        if lock(&self.server.calls).contains_key(&key(&id)) {
            return self.reject(id, batch, "this id is still in use by another request");
        }
        self.request(id, &method, params, batch);
    }

    /// Accounts for a batch entry that needs no answer.
    fn skip(&self, batch: Option<&Arc<Mutex<Batch>>>) {
        if let Some(batch) = batch {
            let mut sink = lock(&self.server.sink);
            settle(&mut lock(batch), &mut sink);
        }
    }

    fn reject(&self, id: Value, batch: Option<&Arc<Mutex<Batch>>>, why: &str) {
        if id.is_null() && batch.is_none() {
            return self.refuse(INVALID_REQUEST, why.into());
        }
        // Not registered in `calls`: the id may belong to another request.
        let answer =
            json!({ "jsonrpc": "2.0", "id": id, "error": rpc_error(INVALID_REQUEST, why) });
        let mut sink = lock(&self.server.sink);
        match batch {
            None => sink.send(&answer),
            Some(batch) => {
                let mut batch = lock(batch);
                batch.answers.push(answer);
                settle(&mut batch, &mut sink);
            }
        }
    }

    fn request(
        &mut self,
        id: Value,
        method: &str,
        params: Value,
        batch: Option<&Arc<Mutex<Batch>>>,
    ) {
        let in_batch = batch.is_some();
        let era = self.era(method, &params, in_batch);
        let call = Arc::new(Call {
            id,
            era: *era.as_ref().unwrap_or(&Era::Legacy(LEGACY[0])),
            batch: batch.cloned(),
            done: AtomicBool::new(false),
        });
        lock(&self.server.calls).insert(key(&call.id), call.clone());
        let answer = match era {
            Err(error) => Err(error),
            Ok(era) => match (method, era) {
                ("initialize", _) => self.initialize(&params),
                ("ping", Era::Legacy(_)) => Ok(json!({})),
                ("server/discover", Era::Modern) => Ok(json!({
                    "supportedVersions": supported(),
                    "capabilities": { "tools": {} },
                    "instructions": INSTRUCTIONS,
                    "ttlMs": TTL_MS,
                    "cacheScope": "private",
                })),
                ("subscriptions/listen", Era::Modern) => match self.listen(&call) {
                    Ok(()) => return,
                    Err(e) => Err(e),
                },
                ("tools/list", era) => self.list(&params, era),
                ("tools/call", _) => match self.prepare(&params) {
                    Ok((tool, args, token)) => {
                        return self.server.enqueue(Job {
                            call,
                            tool,
                            args,
                            token,
                        });
                    }
                    Err(e) => Err(e),
                },
                _ => Err(rpc_error(NO_METHOD, format!("unknown method: {method}"))),
            },
        };
        self.server.finish(&call, Some(answer));
    }

    /// Decides which revision a request follows.
    fn era(&self, method: &str, params: &Value, in_batch: bool) -> Result<Era, Value> {
        if !params.is_null() && !params.is_object() {
            return Err(rpc_error(INVALID_PARAMS, "params must be an object"));
        }
        if method == "initialize" {
            if in_batch {
                return Err(rpc_error(
                    INVALID_REQUEST,
                    "initialize must not be part of a batch",
                ));
            }
            return Ok(Era::Legacy(self.version.unwrap_or(LEGACY[0])));
        }
        let meta = &params["_meta"];
        match (&meta[VERSION_KEY], self.version) {
            (Value::Null, Some(version)) if method != "server/discover" => Ok(Era::Legacy(version)),
            // Older revisions allow a ping before the handshake.
            (Value::Null, None) if method == "ping" => Ok(Era::Legacy(LEGACY[0])),
            (Value::Null, _) => Err(match method {
                "server/discover" | "subscriptions/listen" | "tools/list" | "tools/call" => rpc_error(
                    INVALID_PARAMS,
                    format!("send initialize first, or put {VERSION_KEY} ({MODERN}) in params._meta"),
                ),
                _ => rpc_error(NO_METHOD, format!("unknown method: {method}")),
            }),
            (Value::String(v), _) if v == MODERN => {
                if meta[CAPABILITIES_KEY].is_object() {
                    Ok(Era::Modern)
                } else {
                    Err(rpc_error(INVALID_PARAMS, format!("params._meta needs {CAPABILITIES_KEY}, an object")))
                }
            }
            (Value::String(v), _) => Err(json!({
                "code": BAD_VERSION,
                "message": format!("Unsupported protocol version; versions up to {} need the initialize handshake", LEGACY[0]),
                "data": { "supported": supported(), "requested": v },
            })),
            _ => Err(rpc_error(INVALID_PARAMS, format!("{VERSION_KEY} must be a string"))),
        }
    }

    fn initialize(&mut self, params: &Value) -> Result<Value, Value> {
        let Some(wanted) = params["protocolVersion"].as_str() else {
            return Err(rpc_error(
                INVALID_PARAMS,
                "initialize needs protocolVersion",
            ));
        };
        let version = LEGACY
            .into_iter()
            .find(|v| *v == wanted)
            .unwrap_or(LEGACY[0]);
        self.version = Some(version);
        Ok(json!({
            "protocolVersion": version,
            "capabilities": { "tools": {} },
            "serverInfo": server_info(),
            "instructions": INSTRUCTIONS,
        }))
    }

    fn list(&self, params: &Value, era: Era) -> Result<Value, Value> {
        // Everything fits on one page, so we never hand out a cursor.
        if !params["cursor"].is_null() {
            return Err(rpc_error(INVALID_PARAMS, "unknown cursor"));
        }
        let tools: Vec<Value> = TOOLS
            .iter()
            .filter(|t| t.enabled(&self.server.config))
            .map(Tool::describe)
            .collect();
        let mut result = json!({ "tools": tools });
        if era == Era::Modern {
            result["ttlMs"] = json!(TTL_MS);
            result["cacheScope"] = json!("private");
        }
        Ok(result)
    }

    fn prepare(&self, params: &Value) -> Result<(&'static Tool, Value, Option<Value>), Value> {
        let Some(name) = params["name"].as_str() else {
            return Err(rpc_error(INVALID_PARAMS, "tools/call needs a tool name"));
        };
        let Some(tool) = TOOLS.iter().find(|t| t.name == name) else {
            let name: String = name.chars().take(100).collect();
            return Err(rpc_error(INVALID_PARAMS, format!("Unknown tool: {name}")));
        };
        if !tool.enabled(&self.server.config) {
            return Err(rpc_error(
                INVALID_PARAMS,
                format!("Unknown tool: {name} (the user has to start the server with --allow-adb, and --allow-install for installs)"),
            ));
        }
        let args = match &params["arguments"] {
            Value::Null => json!({}),
            args @ Value::Object(_) => args.clone(),
            _ => return Err(rpc_error(INVALID_PARAMS, "arguments must be an object")),
        };
        let token = &params["_meta"]["progressToken"];
        let token = (token.is_string() || token.is_i64() || token.is_u64()).then(|| token.clone());
        Ok((tool, args, token))
    }

    /// We advertise no change notifications, so the honoured set is empty.
    fn listen(&mut self, call: &Arc<Call>) -> Result<(), Value> {
        self.subscriptions
            .retain(|s| !s.done.load(Ordering::SeqCst));
        if self.subscriptions.len() >= MAX_SUBSCRIPTIONS {
            return Err(rpc_error(INVALID_REQUEST, "too many open subscriptions"));
        }
        let params = json!({ "_meta": { SUBSCRIPTION_KEY: call.id }, "notifications": {} });
        self.server
            .notify(call, "notifications/subscriptions/acknowledged", params);
        self.subscriptions.push(call.clone());
        Ok(())
    }

    /// Ends subscriptions, gives calls in flight a moment, then closes the output.
    fn shut_down(self) {
        let server = &self.server;
        for call in &self.subscriptions {
            let result = json!({ "_meta": { SUBSCRIPTION_KEY: call.id } });
            server.finish(call, Some(Ok(result)));
        }
        if !server.closed.load(Ordering::SeqCst) {
            let calls = lock(&server.calls);
            let _ = server
                .finished
                .wait_timeout_while(calls, server.config.grace, |c| !c.is_empty());
        }
        // An answer that is being written holds this lock, so it goes out whole.
        lock(&server.sink).closed.store(true, Ordering::SeqCst);
        lock(&server.queue).closed = true;
        server.work.notify_all();
    }
}

fn supported() -> Vec<&'static str> {
    std::iter::once(MODERN).chain(LEGACY).collect()
}
