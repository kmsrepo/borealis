// SPDX-License-Identifier: GPL-3.0-or-later
//! Parallel, resumable transfers. One scoped worker per file verifies and writes; the socket is
//! read by a separate thread, so a worker can give up on a blocked connection at once.
use crate::files::{self, Partial, CHUNK};
use crate::{DownloadOptions, DownloadReport, DownloadedFile};
use borealis_core::{Delivery, DeliveryFile, Error, Result};
use std::io::{self, Read};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

const RETRIES: u32 = 3;
/// Buffers in flight between the socket and the disk, per file.
const BUFFERS: usize = 4;
/// How often a waiting worker looks at the stop flag.
const POLL: Duration = Duration::from_millis(50);

/// Limits that tests shorten. Not public: in particular nothing outside can allow plain http.
pub(crate) struct Tuning {
    /// From sending the request to having the response headers, redirects included.
    head: Duration,
    /// Longest silence in the middle of a body.
    idle: Duration,
    /// Before the first retry; doubles each time.
    backoff: Duration,
    free_space: fn(&Path) -> Option<u64>,
    #[cfg(test)]
    plain_http: bool,
}

impl Default for Tuning {
    fn default() -> Self {
        Self {
            head: Duration::from_secs(60),
            idle: Duration::from_secs(30),
            backoff: Duration::from_millis(500),
            free_space: files::free_space,
            #[cfg(test)]
            plain_http: false,
        }
    }
}

impl Tuning {
    #[cfg(not(test))]
    fn https_only(&self) -> bool {
        true
    }
    #[cfg(test)]
    fn https_only(&self) -> bool {
        !self.plain_http
    }
}

pub(crate) fn run(
    agent: &ureq::Agent,
    tuning: &Tuning,
    delivery: &Delivery,
    opts: &DownloadOptions,
    progress: &(dyn Fn(u64, u64) + Sync),
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<DownloadReport> {
    let total = files::check_delivery(delivery, tuning.https_only())?;
    let dir = opts
        .out_dir
        .join(&delivery.package)
        .join(delivery.version_code.to_string());
    std::fs::create_dir_all(&dir).map_err(|e| files::io_at(&dir, e))?;
    let _lock = files::lock_dir(&dir)?;

    let job = Job {
        agent,
        tuning,
        dir: &dir,
        stop: AtomicBool::new(false),
        cancelled,
        progress: Progress {
            total,
            done: Mutex::new(0),
            sink: progress,
        },
    };
    let parallel = opts.parallel.clamp(1, 8);
    let found = job.each(parallel, &delivery.files, |file| job.find(file))?;

    let missing = found
        .iter()
        .map(|f| f.as_ref().map_or_else(|missing| *missing, |_| 0))
        .sum();
    if let Some(free) = (tuning.free_space)(&dir).filter(|free| *free < missing) {
        return Err(Error::Io(io::Error::new(
            io::ErrorKind::StorageFull,
            format!(
                "{missing} bytes are needed in {}, {free} are free",
                dir.display()
            ),
        )));
    }

    let todo: Vec<_> = delivery.files.iter().zip(found).collect();
    let files = job.each(parallel, &todo, |(file, found)| match found {
        Ok(done) => Ok(done.clone()),
        Err(_) => job.fetch(file),
    })?;
    Ok(DownloadReport {
        package: delivery.package.clone(),
        version_code: delivery.version_code,
        dir,
        files,
    })
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Progress<'a> {
    total: u64,
    done: Mutex<u64>,
    sink: &'a (dyn Fn(u64, u64) + Sync),
}

/// Counts one file; a restart from zero is not counted twice, so the total never goes back.
struct Meter<'a> {
    progress: &'a Progress<'a>,
    mark: u64,
}

impl Meter<'_> {
    fn reach(&mut self, pos: u64) {
        if pos > self.mark {
            let mut done = lock(&self.progress.done);
            *done += pos - self.mark;
            self.mark = pos;
            (self.progress.sink)(*done, self.progress.total);
        }
    }
}

struct Job<'a> {
    agent: &'a ureq::Agent,
    tuning: &'a Tuning,
    dir: &'a Path,
    stop: AtomicBool,
    cancelled: &'a (dyn Fn() -> bool + Sync),
    progress: Progress<'a>,
}

impl Job<'_> {
    /// Runs `f` over `items` on up to `parallel` threads; the first error stops the others.
    fn each<T: Sync, R: Send>(
        &self,
        parallel: usize,
        items: &[T],
        f: impl Fn(&T) -> Result<R> + Sync,
    ) -> Result<Vec<R>> {
        let next = AtomicUsize::new(0);
        let first_error = Mutex::new(None);
        let results: Vec<_> = items.iter().map(|_| Mutex::new(None)).collect();
        let work = || {
            while !self.stop.load(Ordering::SeqCst) {
                let i = next.fetch_add(1, Ordering::SeqCst);
                let Some(item) = items.get(i) else { break };
                match f(item) {
                    Ok(r) => *lock(&results[i]) = Some(r),
                    Err(e) => {
                        // Recorded before the flag is raised, so that the errors of workers
                        // that were merely told to stop always come later and are dropped.
                        lock(&first_error).get_or_insert(e);
                        self.stop.store(true, Ordering::SeqCst);
                    }
                }
            }
        };
        thread::scope(|s| {
            for _ in 0..parallel.min(items.len()) {
                s.spawn(work);
            }
        });
        if let Some(e) = first_error
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
        {
            return Err(e);
        }
        let results = results.into_iter().map(|r| r.into_inner().ok().flatten());
        Ok(results
            .map(|r| r.expect("every item ran, as nothing failed"))
            .collect())
    }

    fn keep_going(&self) -> Result<()> {
        if self.stop.load(Ordering::SeqCst) {
            return Err(Error::Network("stopped because another file failed".into()));
        }
        if (self.cancelled)() {
            return Err(Error::Denied("cancelled".into()));
        }
        Ok(())
    }

    fn pause(&self, how_long: Duration) -> Result<()> {
        let end = Instant::now() + how_long;
        loop {
            self.keep_going()?;
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(());
            }
            thread::sleep(left.min(POLL));
        }
    }

    /// The finished file if it is already there and still verifies, else how many bytes it lacks.
    fn find(&self, file: &DeliveryFile) -> Result<std::result::Result<DownloadedFile, u64>> {
        let path = self.dir.join(&file.name);
        if let Some(v) = files::verify_finished(&path, file, || self.keep_going())? {
            Meter {
                progress: &self.progress,
                mark: 0,
            }
            .reach(file.size);
            return Ok(Ok(self.report(file, v, true)));
        }
        let have = files::regular_len(&files::part_path(&path))?.unwrap_or(0);
        Ok(Err(if have > file.size {
            file.size
        } else {
            file.size - have
        }))
    }

    fn report(&self, file: &DeliveryFile, v: files::Verified, reused: bool) -> DownloadedFile {
        DownloadedFile {
            path: self.dir.join(&file.name),
            kind: file.kind,
            size: file.size,
            sha256: v.sha256,
            verified_by: v.by.into(),
            reused,
        }
    }

    fn fetch(&self, file: &DeliveryFile) -> Result<DownloadedFile> {
        let dest = self.dir.join(&file.name);
        let mut meter = Meter {
            progress: &self.progress,
            mark: 0,
        };
        let mut part = Partial::open(&dest, file, |pos| {
            meter.reach(pos);
            self.keep_going()
        })?;
        // A complete leftover that does not verify is useless as a starting point.
        if part.pos == file.size && part.verify(file).is_err() {
            part.reset(file)?;
        }
        let result = self
            .receive_with_retries(file, &mut part, &mut meter)
            .and_then(|()| part.commit(&dest, file));
        if matches!(result, Err(Error::Integrity(_))) {
            part.delete();
        }
        Ok(self.report(file, result?, false))
    }

    fn receive_with_retries(
        &self,
        file: &DeliveryFile,
        part: &mut Partial,
        meter: &mut Meter,
    ) -> Result<()> {
        let mut retries = 0;
        while part.pos < file.size {
            match self.receive(file, part, meter) {
                Err(e) if is_transient(&e) && retries < RETRIES => {
                    self.pause(self.tuning.backoff * 2u32.pow(retries))?;
                    retries += 1;
                }
                other => return other,
            }
        }
        Ok(())
    }

    /// One request, continuing at `part.pos`. `Ok` means that all declared bytes are there.
    fn receive(&self, file: &DeliveryFile, part: &mut Partial, meter: &mut Meter) -> Result<()> {
        let name = &file.name;
        let stream = Stream::start(self.agent, self.tuning, file, part.pos)?;
        let head = match self.next(&stream, self.tuning.head, name)? {
            Event::Head(head) => head,
            Event::Data(..) | Event::End => {
                return Err(Error::Parse(format!("{name}: no response")))
            }
        };
        match head.status {
            200 => {
                if part.pos > 0 {
                    part.reset(file)?;
                }
            }
            206 if part.pos > 0 && continues(&head.content_range, part.pos, file.size) => {}
            // The server cannot continue where we are. Without a partial file no Range is sent,
            // so this happens at most once.
            206 | 416 if part.pos > 0 => {
                part.reset(file)?;
                return self.receive(file, part, meter);
            }
            // Signed links are short-lived; upstream treats both as expired as well.
            403 | 410 => {
                return Err(Error::Denied(format!(
                    "{name}: the download link was refused or has expired (HTTP {}); \
                     request the delivery again",
                    head.status
                )))
            }
            status => return Err(Error::from_status(status, format!("{name}: HTTP {status}"))),
        }
        if head.encoded {
            return Err(Error::Parse(format!("{name}: unexpected content encoding")));
        }
        if let Some(length) = head.length.filter(|l| *l != file.size - part.pos) {
            return Err(Error::Integrity(format!(
                "{name}: the server offers {length} bytes, expected {}",
                file.size - part.pos
            )));
        }
        loop {
            match self.next(&stream, self.tuning.idle, name) {
                Ok(Event::Data(buf, n)) => {
                    if n as u64 > file.size - part.pos {
                        return Err(Error::Integrity(format!(
                            "{name}: the server sent more than the declared {} bytes",
                            file.size
                        )));
                    }
                    part.append(&buf[..n])?;
                    meter.reach(part.pos);
                    stream.recycle(buf);
                }
                Ok(Event::Head(_)) => return Err(Error::Parse(format!("{name}: two responses"))),
                // Complete; how the connection ended no longer matters.
                Ok(Event::End) | Err(_) if part.pos == file.size => return self.keep_going(),
                Ok(Event::End) => {
                    return Err(Error::Network(format!(
                        "{name}: the connection closed after {} of {} bytes",
                        part.pos, file.size
                    )))
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Waits for the next event, but not past `limit` or once another file has failed.
    fn next(&self, stream: &Stream, limit: Duration, name: &str) -> Result<Event> {
        let end = Instant::now() + limit;
        loop {
            self.keep_going()?;
            let left = end.saturating_duration_since(Instant::now());
            match stream.events.recv_timeout(left.min(POLL)) {
                Ok(Ok(event)) => return Ok(event),
                Ok(Err(Failure::Denied(why))) => {
                    return Err(Error::Denied(format!("{name}: {why}")))
                }
                Ok(Err(Failure::Network(why))) => {
                    return Err(Error::Network(format!("{name}: {why}")))
                }
                Err(RecvTimeoutError::Timeout) if left.is_zero() => {
                    let secs = limit.as_secs_f32();
                    return Err(Error::Network(format!("{name}: no data for {secs} s")));
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(Error::Network(format!(
                        "{name}: the transfer ended unexpectedly"
                    )))
                }
            }
        }
    }
}

fn is_transient(e: &Error) -> bool {
    match e {
        Error::Network(_) => true,
        Error::Server { code, .. } => (500..600).contains(code),
        _ => false,
    }
}

/// Whether `Content-Range` covers exactly the bytes from `from` to the end of `size`.
fn continues(content_range: &str, from: u64, size: u64) -> bool {
    let parse = || {
        let (range, total) = content_range
            .trim()
            .strip_prefix("bytes ")?
            .split_once('/')?;
        let (first, last) = range.split_once('-')?;
        let total_ok = total == "*" || total.parse::<u64>().ok()? == size;
        let range = (first.trim().parse::<u64>().ok()?, last.parse::<u64>().ok()?);
        Some(total_ok && range == (from, size - 1))
    };
    parse().unwrap_or(false)
}

struct Head {
    status: u16,
    length: Option<u64>,
    content_range: String,
    encoded: bool,
}

enum Event {
    Head(Head),
    Data(Vec<u8>, usize),
    End,
}

/// Carries fixed descriptions only: the text of a ureq error may quote the signed URL.
enum Failure {
    Network(String),
    Denied(String),
}

/// A response being read on its own thread, through a fixed set of recycled buffers. Dropping
/// it makes that thread finish at its next read, or at the latest when its timeout expires.
struct Stream {
    events: Receiver<std::result::Result<Event, Failure>>,
    empty: Sender<Vec<u8>>,
}

impl Stream {
    fn start(agent: &ureq::Agent, t: &Tuning, file: &DeliveryFile, from: u64) -> Result<Self> {
        let mut request = agent
            .get(&file.url)
            .config()
            .https_only(t.https_only())
            .timeout_resolve(Some(t.head))
            .timeout_recv_response(Some(t.head))
            .timeout_per_read(Some(t.idle))
            .build()
            // Sizes and ranges are only meaningful for the file as it is.
            .header("accept-encoding", "identity");
        if from > 0 {
            request = request.header("range", format!("bytes={from}-"));
        }
        let (events_in, events) = mpsc::sync_channel(BUFFERS);
        let (empty, empties) = mpsc::channel();
        for _ in 0..BUFFERS {
            let _ = empty.send(vec![0; CHUNK]);
        }
        thread::Builder::new()
            .name("borealis-fetch".into())
            .spawn(move || {
                if let Err(e) = pump(request, &events_in, &empties) {
                    let _ = events_in.send(Err(e));
                }
            })?;
        Ok(Self { events, empty })
    }
    fn recycle(&self, buf: Vec<u8>) {
        let _ = self.empty.send(buf);
    }
}

fn pump(
    request: ureq::RequestBuilder<ureq::typestate::WithoutBody>,
    events: &SyncSender<std::result::Result<Event, Failure>>,
    empties: &Receiver<Vec<u8>>,
) -> std::result::Result<(), Failure> {
    let response = request.call().map_err(|e| describe(&e))?;
    let status = response.status().as_u16();
    let header = |name| {
        response
            .headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
    };
    let encoding = header("content-encoding");
    let head = Head {
        status,
        length: header("content-length").parse().ok(),
        content_range: header("content-range").into(),
        encoded: !encoding.is_empty() && !encoding.eq_ignore_ascii_case("identity"),
    };
    if events.send(Ok(Event::Head(head))).is_err() || !matches!(status, 200 | 206) {
        return Ok(());
    }
    let mut body = response.into_body().into_reader();
    // Fails, and so ends the thread, once the worker has dropped its side.
    while let Ok(mut buf) = empties.recv() {
        let n = loop {
            match body.read(&mut buf) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                other => break other.map_err(|e| describe_io(&e))?,
            }
        };
        let event = if n == 0 {
            Event::End
        } else {
            Event::Data(buf, n)
        };
        if events.send(Ok(event)).is_err() || n == 0 {
            break;
        }
    }
    Ok(())
}

fn describe(e: &ureq::Error) -> Failure {
    Failure::Network(match e {
        ureq::Error::RequireHttpsOnly(_) => {
            return Failure::Denied("the server redirected to a link that is not https".into())
        }
        ureq::Error::Io(e) => return describe_io(e),
        ureq::Error::Timeout(t) => format!("timed out ({t})"),
        ureq::Error::HostNotFound => "the host name could not be resolved".into(),
        ureq::Error::ConnectionFailed => "the connection failed".into(),
        ureq::Error::TooManyRedirects => "too many redirects".into(),
        ureq::Error::Tls(_) | ureq::Error::Rustls(_) => "the TLS connection failed".into(),
        ureq::Error::Protocol(_) => "the server broke the HTTP protocol".into(),
        _ => "the request failed".into(),
    })
}

fn describe_io(e: &io::Error) -> Failure {
    match e
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<ureq::Error>())
    {
        Some(inner) => describe(inner),
        None => Failure::Network(e.kind().to_string()),
    }
}

#[cfg(test)]
mod tests;
