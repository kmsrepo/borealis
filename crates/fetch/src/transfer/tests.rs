// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use borealis_core::{FileKind, Http};
use sha1::Digest;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use tempfile::TempDir;

struct Hit {
    path: String,
    range: Option<String>,
}

/// A small HTTP/1.1 server; `answer` gets the request, its number and the socket.
struct Server {
    base: String,
    hits: Arc<Mutex<Vec<Hit>>>,
}

impl Server {
    fn new(answer: impl Fn(&Hit, usize, &mut TcpStream) + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let hits = Arc::new(Mutex::new(Vec::new()));
        let (log, answer) = (hits.clone(), Arc::new(answer));
        thread::spawn(move || {
            for socket in listener.incoming() {
                let (log, answer, mut socket) = (log.clone(), answer.clone(), socket.unwrap());
                thread::spawn(move || {
                    let mut lines = BufReader::new(socket.try_clone().unwrap()).lines();
                    let first = lines.next().unwrap().unwrap();
                    let path = first.split(' ').nth(1).unwrap().to_string();
                    let mut hit = Hit { path, range: None };
                    while let Some(Ok(line)) =
                        lines.next().filter(|l| !l.as_ref().unwrap().is_empty())
                    {
                        if let Some(r) = line.to_ascii_lowercase().strip_prefix("range: ") {
                            hit.range = Some(r.into());
                        }
                        assert_ne!(line.to_ascii_lowercase(), "accept-encoding: gzip");
                    }
                    let number = log.lock().unwrap().len();
                    log.lock().unwrap().push(Hit {
                        path: hit.path.clone(),
                        range: hit.range.clone(),
                    });
                    answer(&hit, number, &mut socket);
                });
            }
        });
        Self { base, hits }
    }
    fn ranges(&self) -> Vec<Option<String>> {
        self.hits
            .lock()
            .unwrap()
            .iter()
            .map(|h| h.range.clone())
            .collect()
    }
}

fn reply(socket: &mut TcpStream, status: &str, headers: &str, body: &[u8]) {
    let length = body.len();
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {length}\r\nConnection: close\r\n{headers}\r\n"
    );
    let _ = socket
        .write_all(head.as_bytes())
        .and_then(|()| socket.write_all(body));
}

/// Serves `content`, honouring Range like a real file server.
fn serve(content: &[u8], hit: &Hit, socket: &mut TcpStream) {
    match hit
        .range
        .as_deref()
        .and_then(|r| r.strip_prefix("bytes=")?.strip_suffix('-')?.parse().ok())
    {
        Some(from) => {
            let from: usize = from;
            let size = content.len();
            let range = format!("Content-Range: bytes {from}-{}/{size}\r\n", size - 1);
            reply(socket, "206 Partial Content", &range, &content[from..]);
        }
        None => reply(socket, "200 OK", "", content),
    }
}

/// Not a multiple of the buffer size, and different at every offset that matters.
fn content() -> Vec<u8> {
    (0..200_003u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8)
        .collect()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn file(server: &Server, name: &str, content: &[u8]) -> DeliveryFile {
    DeliveryFile {
        name: name.into(),
        kind: FileKind::Base,
        url: format!("{}/{name}?sig=SECRET", server.base),
        size: content.len() as u64,
        sha1: hex(&sha1::Sha1::digest(content)),
        sha256: hex(&sha2::Sha256::digest(content)),
    }
}

struct Setup {
    out: TempDir,
    tuning: Tuning,
    progress: Mutex<Vec<(u64, u64)>>,
}

impl Setup {
    fn new() -> Self {
        let tuning = Tuning {
            head: Duration::from_secs(5),
            idle: Duration::from_secs(5),
            backoff: Duration::from_millis(2),
            plain_http: true,
            ..Tuning::default()
        };
        Self {
            out: tempfile::tempdir().unwrap(),
            tuning,
            progress: Mutex::new(Vec::new()),
        }
    }
    fn path(&self, name: &str) -> std::path::PathBuf {
        self.out.path().join("org.example.app/7").join(name)
    }
    fn put(&self, name: &str, bytes: &[u8]) {
        fs::create_dir_all(self.path("")).unwrap();
        fs::write(self.path(name), bytes).unwrap();
    }
    fn get(&self, files: &[DeliveryFile]) -> Result<DownloadReport> {
        self.get_until(files, &|| false)
    }
    fn get_until(
        &self,
        files: &[DeliveryFile],
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<DownloadReport> {
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .proxy(None)
            .build()
            .new_agent();
        let delivery = Delivery {
            package: "org.example.app".into(),
            version_code: 7,
            files: files.to_vec(),
        };
        let opts = DownloadOptions {
            out_dir: self.out.path().into(),
            parallel: 4,
        };
        self.progress.lock().unwrap().clear();
        let result = run(
            &agent,
            &self.tuning,
            &delivery,
            &opts,
            &|done, total| {
                self.progress.lock().unwrap().push((done, total));
            },
            cancelled,
        );
        if let Err(e) = &result {
            assert!(
                !format!("{e} {e:?}").contains("SECRET"),
                "leaked a signed URL: {e:?}"
            );
        }
        // Whatever happens, nothing unverified may appear under its final name.
        for f in files {
            if let Ok(bytes) = fs::read(self.path(&f.name)) {
                assert_eq!(hex(&sha2::Sha256::digest(bytes)), f.sha256);
            }
        }
        result
    }
}

#[test]
fn downloads_several_files() {
    let (a, b) = (content(), b"a small split".to_vec());
    let bodies = [a.clone(), b.clone()];
    let server = Server::new(move |hit, _, socket| {
        serve(
            &bodies[usize::from(hit.path.starts_with("/b.apk"))],
            hit,
            socket,
        );
    });
    let setup = Setup::new();
    let files = [file(&server, "a.apk", &a), file(&server, "b.apk", &b)];
    let report = setup.get(&files).unwrap();
    assert_eq!(fs::read(setup.path("a.apk")).unwrap(), a);
    assert_eq!(fs::read(setup.path("b.apk")).unwrap(), b);
    assert_eq!(report.dir, setup.path(""));
    let names: Vec<_> = report
        .files
        .iter()
        .map(|f| f.path.file_name().unwrap())
        .collect();
    assert_eq!(names, ["a.apk", "b.apk"]);
    assert_eq!(report.files[0].sha256, files[0].sha256);
    assert_eq!(
        (report.files[0].verified_by.as_str(), report.files[0].reused),
        ("sha256", false)
    );
    assert!(!setup.path("a.apk.part").exists());

    let total = (a.len() + b.len()) as u64;
    let progress = setup.progress.lock().unwrap();
    assert!(progress.windows(2).all(|w| w[0].0 < w[1].0));
    assert!(progress.iter().all(|p| p.1 == total));
    assert_eq!(progress.last().unwrap().0, total);
}

#[test]
fn weaker_checks_are_reported() {
    let body = content();
    let answer = body.clone();
    let server = Server::new(move |hit, _, socket| serve(&answer, hit, socket));
    let full = file(&server, "a.apk", &body);
    let sha1_only = DeliveryFile {
        sha256: String::new(),
        ..full.clone()
    };
    let size_only = DeliveryFile {
        sha1: String::new(),
        ..sha1_only.clone()
    };
    for (f, by) in [(sha1_only, "sha1"), (size_only, "size_only")] {
        let setup = Setup::new();
        // `get` compares with the sha256 of the delivery, which is empty here.
        let agent = ureq::Agent::config_builder()
            .proxy(None)
            .build()
            .new_agent();
        let delivery = Delivery {
            package: "org.example.app".into(),
            version_code: 7,
            files: vec![f],
        };
        let opts = DownloadOptions {
            out_dir: setup.out.path().into(),
            parallel: 0,
        };
        let report = run(&agent, &setup.tuning, &delivery, &opts, &|_, _| {}, &|| {
            false
        })
        .unwrap();
        assert_eq!(report.files[0].verified_by, by);
        assert_eq!(report.files[0].sha256, full.sha256);
    }
}

#[test]
fn resumes_a_partial_file() {
    let body = content();
    let answer = body.clone();
    let server = Server::new(move |hit, _, socket| serve(&answer, hit, socket));
    let setup = Setup::new();
    setup.put("a.apk.part", &body[..70_000]);
    let f = file(&server, "a.apk", &body);
    setup.get(&[f]).unwrap();
    assert_eq!(server.ranges(), [Some("bytes=70000-".to_string())]);
    assert_eq!(fs::read(setup.path("a.apk")).unwrap(), body);
    assert_eq!(
        setup.progress.lock().unwrap().last().unwrap().0,
        body.len() as u64
    );
}

#[test]
fn restarts_when_the_range_is_not_honoured() {
    // 200 instead of 206, a 206 for other bytes, and a refusal.
    for case in 0..3 {
        let body = content();
        let answer = body.clone();
        let server = Server::new(move |hit, _, socket| match (&hit.range, case) {
            (Some(_), 1) => {
                let range = format!(
                    "Content-Range: bytes 0-{}/{}\r\n",
                    answer.len() - 1,
                    answer.len()
                );
                reply(socket, "206 Partial Content", &range, &answer);
            }
            (Some(_), 2) => reply(socket, "416 Range Not Satisfiable", "", b""),
            _ => reply(socket, "200 OK", "", &answer),
        });
        let setup = Setup::new();
        setup.put("a.apk.part", b"left over from something else");
        setup.get(&[file(&server, "a.apk", &body)]).unwrap();
        assert_eq!(fs::read(setup.path("a.apk")).unwrap(), body, "case {case}");
        assert_eq!(server.ranges().len(), if case == 0 { 1 } else { 2 });
        let progress = setup.progress.lock().unwrap();
        assert!(progress.windows(2).all(|w| w[0].0 < w[1].0));
        assert_eq!(progress.last().unwrap().0, body.len() as u64);
    }
}

#[test]
fn complete_partial_files() {
    let body = content();
    let answer = body.clone();
    let server = Server::new(move |hit, _, socket| serve(&answer, hit, socket));
    let setup = Setup::new();
    let f = file(&server, "a.apk", &body);
    setup.put("a.apk.part", &body);
    setup.get(std::slice::from_ref(&f)).unwrap();
    assert!(
        server.ranges().is_empty(),
        "a complete .part needs no request"
    );

    fs::remove_file(setup.path("a.apk")).unwrap();
    setup.put("a.apk.part", &vec![0; body.len()]);
    setup.get(std::slice::from_ref(&f)).unwrap();
    fs::remove_file(setup.path("a.apk")).unwrap();
    setup.put("a.apk.part", &vec![0; body.len() + 1]);
    setup.get(&[f]).unwrap();
    assert_eq!(
        server.ranges(),
        [None, None],
        "a wrong one is fetched from the start"
    );
}

#[test]
fn wrong_hash() {
    let body = content();
    let mut answer = body.clone();
    answer[100_000] ^= 1;
    let server = Server::new(move |hit, _, socket| serve(&answer, hit, socket));
    let setup = Setup::new();
    let e = setup.get(&[file(&server, "a.apk", &body)]).unwrap_err();
    assert!(matches!(e, Error::Integrity(_)), "{e}");
    assert!(!setup.path("a.apk").exists() && !setup.path("a.apk.part").exists());
    assert_eq!(server.ranges().len(), 1, "not worth a retry");
}

#[test]
fn oversize_body() {
    // Announced through Content-Length, and hidden by closing the connection instead.
    for announced in [true, false] {
        let body = content();
        let mut answer = body.clone();
        answer.extend([0; 100_000]);
        let server = Server::new(move |hit, _, socket| {
            if announced {
                serve(&answer, hit, socket);
            } else {
                let _ = socket.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n");
                let _ = socket.write_all(&answer);
            }
        });
        let setup = Setup::new();
        let e = setup.get(&[file(&server, "a.apk", &body)]).unwrap_err();
        assert!(matches!(e, Error::Integrity(_)), "{e}");
        assert!(!setup.path("a.apk.part").exists());
    }
}

#[test]
fn truncated_body_is_resumed() {
    let body = content();
    let answer = body.clone();
    let server = Server::new(move |hit, number, socket| {
        if number == 0 {
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                answer.len()
            );
            let _ = socket
                .write_all(head.as_bytes())
                .and_then(|()| socket.write_all(&answer[..9]));
        } else {
            serve(&answer, hit, socket);
        }
    });
    let setup = Setup::new();
    setup.get(&[file(&server, "a.apk", &body)]).unwrap();
    assert_eq!(server.ranges(), [None, Some("bytes=9-".to_string())]);
}

#[test]
fn truncated_body_keeps_the_partial_file() {
    let body = content();
    let answer = body.clone();
    let server = Server::new(move |hit, _, socket| {
        let from = if hit.range.is_some() { 9 } else { 0 };
        let status = if from > 0 {
            "206 Partial Content"
        } else {
            "200 OK"
        };
        let size = answer.len();
        let head = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nContent-Range: bytes {from}-{}/{size}\r\n\r\n",
            size - from,
            size - 1
        );
        let _ = socket
            .write_all(head.as_bytes())
            .and_then(|()| socket.write_all(&answer[from..9]));
    });
    let setup = Setup::new();
    let e = setup.get(&[file(&server, "a.apk", &body)]).unwrap_err();
    assert!(matches!(e, Error::Network(_)), "{e}");
    assert_eq!(server.ranges().len(), 4, "one try and three retries");
    assert_eq!(fs::read(setup.path("a.apk.part")).unwrap(), body[..9]);
}

#[test]
fn client_errors_are_not_retried() {
    for (status, code) in [
        ("404 Not Found", "not_found"),
        ("403 Forbidden", "denied"),
        ("429 Slow", "rate_limited"),
    ] {
        let server = Server::new(move |hit, _, socket| {
            // Error pages like to quote the address.
            reply(socket, status, "", hit.path.as_bytes());
        });
        let setup = Setup::new();
        let e = setup.get(&[file(&server, "a.apk", b"x")]).unwrap_err();
        assert_eq!(e.code(), code);
        assert_eq!(server.ranges().len(), 1);
    }
}

#[test]
fn server_errors_are_retried() {
    let body = content();
    let answer = body.clone();
    let server = Server::new(move |hit, number, socket| match number {
        0 => reply(socket, "500 Oops", "", b""),
        _ => serve(&answer, hit, socket),
    });
    Setup::new().get(&[file(&server, "a.apk", &body)]).unwrap();
    assert_eq!(server.ranges().len(), 2);

    let server = Server::new(|_, _, socket| reply(socket, "503 Busy", "", b""));
    let e = Setup::new()
        .get(&[file(&server, "a.apk", &body)])
        .unwrap_err();
    assert!(matches!(e, Error::Server { code: 503, .. }), "{e}");
    assert_eq!(server.ranges().len(), 4);
}

#[test]
fn finished_files_are_reused_only_if_they_verify() {
    let body = content();
    let answer = body.clone();
    let server = Server::new(move |hit, _, socket| serve(&answer, hit, socket));
    let setup = Setup::new();
    let f = file(&server, "a.apk", &body);
    assert!(!setup.get(std::slice::from_ref(&f)).unwrap().files[0].reused);
    let again = setup.get(std::slice::from_ref(&f)).unwrap();
    assert!(again.files[0].reused);
    assert_eq!(server.ranges().len(), 1);
    let total = body.len() as u64;
    assert_eq!(*setup.progress.lock().unwrap(), [(total, total)]);

    let mut damaged = body.clone();
    damaged[5] ^= 1;
    setup.put("a.apk", &damaged);
    assert!(!setup.get(&[f]).unwrap().files[0].reused);
    assert_eq!(server.ranges().len(), 2);
}

#[test]
fn stalled_connection_fails() {
    let server = Server::new(|_, _, socket| {
        let _ = socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nab");
        thread::sleep(Duration::from_secs(8));
    });
    let mut setup = Setup::new();
    setup.tuning.idle = Duration::from_millis(150);
    let start = Instant::now();
    let e = setup.get(&[file(&server, "a.apk", b"abcde")]).unwrap_err();
    assert!(matches!(e, Error::Network(_)), "{e}");
    assert!(
        start.elapsed() < Duration::from_secs(4),
        "{:?}",
        start.elapsed()
    );
}

#[test]
fn one_failure_stops_the_others() {
    let server = Server::new(|hit, _, socket| {
        if hit.path.starts_with("/bad.apk") {
            thread::sleep(Duration::from_millis(100));
            reply(socket, "404 Not Found", "", b"");
        } else {
            // Neither headers nor a body: the worker is blocked as early as it can be.
            thread::sleep(Duration::from_secs(8));
        }
    });
    let setup = Setup::new();
    let files = ["slow.apk", "bad.apk", "slow2.apk"].map(|n| file(&server, n, b"x"));
    let start = Instant::now();
    let e = setup.get(&files).unwrap_err();
    assert!(
        matches!(&e, Error::NotFound(m) if m.contains("bad.apk")),
        "{e}"
    );
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "{:?}",
        start.elapsed()
    );
}

#[test]
fn symlinks_are_not_followed() {
    let server = Server::new(|hit, _, socket| serve(b"abcde", hit, socket));
    for name in ["a.apk", "a.apk.part"] {
        let setup = Setup::new();
        let victim = setup.out.path().join("victim");
        fs::write(&victim, "abcde").unwrap();
        fs::create_dir_all(setup.path("")).unwrap();
        std::os::unix::fs::symlink(&victim, setup.path(name)).unwrap();
        let e = setup.get(&[file(&server, "a.apk", b"abcde")]).unwrap_err();
        assert!(matches!(e, Error::Denied(_)), "{e}");
        assert_eq!(fs::read(&victim).unwrap(), b"abcde");
    }
    assert!(server.ranges().is_empty());
}

#[test]
fn full_disk_is_noticed_first() {
    let body = content();
    let answer = body.clone();
    let server = Server::new(move |hit, _, socket| serve(&answer, hit, socket));
    let mut setup = Setup::new();
    setup.tuning.free_space = |_| Some(200_002);
    let f = file(&server, "a.apk", &body);
    let e = setup.get(std::slice::from_ref(&f)).unwrap_err();
    assert!(
        matches!(&e, Error::Io(e) if e.kind() == io::ErrorKind::StorageFull),
        "{e}"
    );
    assert!(server.ranges().is_empty());
    // One byte is already there, so the rest fits.
    setup.put("a.apk.part", &body[..1]);
    setup.get(&[f]).unwrap();
}

#[test]
fn content_encodings() {
    // Not asked for, but the http client undoes gzip, and the result is verified as usual.
    const GZIP: &[u8] = b"\x1f\x8b\x08\x00\x00\x00\x00\x00\x02\xff\x4b\x4c\x4a\x4e\x49\x05\x00\x65\xd8\x87\x85\x05\x00\x00\x00";
    let server = Server::new(|_, _, socket| {
        reply(socket, "200 OK", "Content-Encoding: gzip\r\n", GZIP);
    });
    let setup = Setup::new();
    setup.get(&[file(&server, "a.apk", b"abcde")]).unwrap();
    assert_eq!(fs::read(setup.path("a.apk")).unwrap(), b"abcde");

    let server = Server::new(|_, _, socket| {
        reply(socket, "200 OK", "Content-Encoding: br\r\n", b"abcde");
    });
    let e = Setup::new()
        .get(&[file(&server, "a.apk", b"abcde")])
        .unwrap_err();
    assert!(matches!(e, Error::Parse(_)), "{e}");
}

#[test]
fn public_api_refuses_plain_http() {
    let server = Server::new(|hit, _, socket| serve(b"abcde", hit, socket));
    let out = tempfile::tempdir().unwrap();
    let files = vec![file(&server, "a.apk", b"abcde")];
    let delivery = Delivery {
        package: "org.example.app".into(),
        version_code: 7,
        files,
    };
    let opts = DownloadOptions {
        out_dir: out.path().into(),
        parallel: 1,
    };
    let e = crate::download(&Http::new(), &delivery, &opts, &|_, _| {}, &|| false).unwrap_err();
    assert!(matches!(e, Error::Denied(_)), "{e}");
    assert!(server.ranges().is_empty());
}

#[test]
fn transport_errors_do_not_quote_the_url() {
    let text = |f: Failure| match f {
        Failure::Network(m) | Failure::Denied(m) => m,
    };
    let url = || "http://x/?sig=SECRET".to_string();
    let redirect = describe(&ureq::Error::RequireHttpsOnly(url()));
    assert!(matches!(redirect, Failure::Denied(_)));
    assert!(!text(redirect).contains("SECRET"));
    assert!(!text(describe(&ureq::Error::BadUri(url()))).contains("SECRET"));
    let wrapped = io::Error::other(ureq::Error::BadUri(url()));
    assert!(!text(describe_io(&wrapped)).contains("SECRET"));
    assert!(!text(describe_io(&io::Error::other(url()))).contains("SECRET"));
}

#[test]
fn content_ranges() {
    assert!(continues("bytes 5-9/10", 5, 10));
    assert!(continues("bytes 5-9/*", 5, 10));
    for bad in [
        "",
        "bytes 4-9/10",
        "bytes 5-8/10",
        "bytes 5-9/11",
        "bytes */10",
        "5-9/10",
    ] {
        assert!(!continues(bad, 5, 10), "{bad}");
    }
}

/// The real client over TLS, against an immutable public file.
#[test]
#[ignore = "needs the internet"]
fn live_https() {
    let out = tempfile::tempdir().unwrap();
    let file = DeliveryFile {
        name: "itoa.crate".into(),
        kind: FileKind::Base,
        url: "https://static.crates.io/crates/itoa/itoa-1.0.19.crate".into(),
        size: 16014,
        sha1: String::new(),
        sha256: "3bd1574e617a9a6c1f8f8181bd7e841e1f20e4277607ef28945765188d6284d4".into(),
    };
    let delivery = Delivery {
        package: "org.example.app".into(),
        version_code: 7,
        files: vec![file],
    };
    let opts = DownloadOptions {
        out_dir: out.path().into(),
        parallel: 1,
    };
    let get = || crate::download(&Http::new(), &delivery, &opts, &|_, _| {}, &|| false).unwrap();
    let path = get().files[0].path.clone();

    // Again, from the middle.
    let part = files::part_path(&path);
    fs::write(&part, &fs::read(&path).unwrap()[..1000]).unwrap();
    fs::remove_file(&path).unwrap();
    assert!(!get().files[0].reused);
    assert!(get().files[0].reused);
}

#[test]
fn cancelling_stops_a_silent_transfer_and_keeps_the_part() {
    let body = content();
    let half = body.len() / 2;
    let served = body.clone();
    let (finish, wait) = std::sync::mpsc::channel::<()>();
    let wait = Mutex::new(wait);
    let server = Server::new(move |hit, n, socket| {
        if n > 0 {
            return serve(&served, hit, socket);
        }
        let head = format!(
            "HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n",
            served.len()
        );
        let _ = socket.write_all(head.as_bytes());
        let _ = socket.write_all(&served[..half]);
        // Says nothing more until the test is over, well past the cancellation.
        let _ = wait.lock().unwrap().recv_timeout(Duration::from_secs(5));
    });
    let setup = Setup::new();
    let files = [file(&server, "a.apk", &body)];
    let arrived = || {
        setup
            .progress
            .lock()
            .unwrap()
            .last()
            .is_some_and(|p| p.0 == half as u64)
    };
    let started = std::time::Instant::now();
    let e = setup.get_until(&files, &arrived).unwrap_err();
    assert!(
        matches!(&e, Error::Denied(why) if why == "cancelled"),
        "{e}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "waited for the idle limit"
    );
    assert_eq!(fs::read(setup.path("a.apk.part")).unwrap(), body[..half]);
    assert!(!setup.path("a.apk").exists());
    drop(finish);

    setup.get(&files).unwrap();
    assert_eq!(fs::read(setup.path("a.apk")).unwrap(), body);
}
