// SPDX-License-Identifier: GPL-3.0-or-later
//! Talks to Android devices through the `adb` command. Nothing here downgrades, uninstalls,
//! grants permissions or changes a setting on the device.
use borealis_core::{check_package, Error, InstalledApp, Result};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::io::{self, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Serialize)]
pub struct AdbDevice {
    pub serial: String,
    pub state: String,
    pub model: String,
    pub sdk: u32,
    pub abis: Vec<String>,
}

/// Every entry of `adb devices`. A phone that is connected in two ways is listed twice, because
/// either serial is valid; `installed` and `install` recognise it as one device.
pub fn devices() -> Result<Vec<AdbDevice>> {
    Adb::system().devices()
}

/// `serial: None` is an error unless exactly one physical device is ready.
///
/// Packages whose name Play could not serve (only `android` itself, in practice) are left out.
pub fn installed(serial: Option<&str>, include_system: bool) -> Result<Vec<InstalledApp>> {
    Adb::system().installed(serial, include_system)
}

/// Installs base + splits as one session. Never downgrades, never uninstalls.
pub fn install(serial: Option<&str>, apks: &[&Path]) -> Result<String> {
    Adb::system().install(serial, apks)
}

const MAX_OUTPUT: u64 = 8 * 1024 * 1024;
const STATES: [&str; 13] = [
    "device",
    "offline",
    "unauthorized",
    "authorizing",
    "connecting",
    "recovery",
    "rescue",
    "sideload",
    "bootloader",
    "host",
    "detached",
    "unknown",
    "no", // "no permissions (...)"
];

struct Adb {
    program: PathBuf,
    /// For everything but installs, whose limit grows with the size of the files.
    timeout: Duration,
}

struct Output {
    status: ExitStatus,
    stdout: String,
    stderr: String,
}

impl Adb {
    fn system() -> Self {
        Self {
            program: "adb".into(),
            timeout: Duration::from_secs(20),
        }
    }

    fn run<S: AsRef<OsStr>>(&self, args: &[S], timeout: Duration) -> Result<Output> {
        // Looked up here, because not every system reports a failed exec back to the parent.
        let program = find_program(&self.program).ok_or_else(|| {
            Error::Adb(
                "the adb command was not found; install the Android platform-tools and make sure \
                 adb is on PATH"
                    .into(),
            )
        })?;
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| Error::Adb(format!("could not run adb: {e}")))?;
        let stdout = child.stdout.take().map(Pipe::drain);
        let stderr = child.stderr.take().map(Pipe::drain);
        let status = wait(&mut child, timeout)?;
        let text = |pipe: Option<Pipe>| pipe.map(Pipe::text).unwrap_or_default();
        Ok(Output {
            status,
            stdout: text(stdout),
            stderr: text(stderr),
        })
    }

    /// Runs a fixed `command` on the device. adb hands it to a shell there, so nothing that
    /// comes from outside may be put into it.
    fn shell(&self, serial: &str, command: &'static str) -> Result<String> {
        let out = self.run(&["-s", serial, "shell", command], self.timeout)?;
        if !out.status.success() {
            return Err(Error::Adb(format!("{serial}: {}", out.last_line())));
        }
        Ok(out.stdout)
    }

    fn list(&self) -> Result<Vec<Entry>> {
        let out = self.run(&["devices", "-l"], self.timeout)?;
        if !out.status.success() {
            return Err(Error::Adb(out.last_line()));
        }
        Ok(parse_devices(&out.stdout))
    }

    /// Properties of each entry that is ready, asked for at the same time.
    fn properties(&self, entries: &[Entry]) -> Vec<Option<HashMap<String, String>>> {
        thread::scope(|s| {
            let ask = |e: &Entry| {
                let serial = e.ready().then(|| e.serial.clone())?;
                Some(s.spawn(move || self.shell(&serial, "getprop").ok()))
            };
            let running: Vec<_> = entries.iter().map(ask).collect();
            running
                .into_iter()
                .map(|t| t?.join().ok()?.map(|text| parse_props(&text)))
                .collect()
        })
    }

    fn devices(&self) -> Result<Vec<AdbDevice>> {
        let entries = self.list()?;
        let props = self.properties(&entries);
        Ok(entries
            .into_iter()
            .zip(props)
            .map(|(e, p)| e.describe(&p.unwrap_or_default()))
            .collect())
    }

    /// The serial to use: the given one, or that of the only ready device.
    fn pick(&self, serial: Option<&str>) -> Result<String> {
        if let Some(serial) = serial {
            return check_serial(serial).map(Into::into);
        }
        let (ready, other): (Vec<_>, Vec<_>) = self.list()?.into_iter().partition(Entry::ready);
        match &ready[..] {
            [] if other.is_empty() => Err(Error::Adb("no device is connected".into())),
            [] => {
                let states: Vec<_> = other
                    .iter()
                    .map(|e| format!("{} is {}", e.serial, e.state))
                    .collect();
                Err(Error::Adb(format!(
                    "no device is ready: {}",
                    states.join(", ")
                )))
            }
            [only] => Ok(only.serial.clone()),
            [first, ..] => {
                let ids: Vec<_> = self
                    .properties(&ready)
                    .iter()
                    .map(|p| hardware_id(p.as_ref()?))
                    .collect();
                if ids[0].is_some() && ids.iter().all(|id| *id == ids[0]) {
                    return Ok(first.serial.clone());
                }
                let serials: Vec<_> = ready.iter().map(|e| e.serial.as_str()).collect();
                Err(Error::Adb(format!(
                    "several devices are ready, choose one by its serial: {}",
                    serials.join(", ")
                )))
            }
        }
    }

    fn installed(&self, serial: Option<&str>, include_system: bool) -> Result<Vec<InstalledApp>> {
        let serial = self.pick(serial)?;
        let command = if include_system {
            "pm list packages --show-versioncode"
        } else {
            "pm list packages --show-versioncode -3"
        };
        let text = self.shell(&serial, command)?;
        let apps = parse_packages(&text);
        match text.lines().map(str::trim).find(|l| !l.is_empty()) {
            Some(line) if apps.is_empty() => Err(Error::Adb(format!(
                "{serial}: could not read the package list: {}",
                clean(line)
            ))),
            _ => Ok(apps),
        }
    }

    fn install(&self, serial: Option<&str>, apks: &[&Path]) -> Result<String> {
        let mut paths = Vec::new();
        let mut bytes = 0;
        for apk in apks {
            let (path, size) = check_apk(apk)?;
            paths.push(path);
            bytes += size;
        }
        let verb = match paths.len() {
            0 => return Err(Error::InvalidInput("no apk files were given".into())),
            1 => "install",
            _ => "install-multiple",
        };
        let serial = self.pick(serial)?;
        let mut args: Vec<&OsStr> = ["-s", &serial, verb, "-r"].map(OsStr::new).to_vec();
        args.extend(paths.iter().map(|p| p.as_os_str()));
        // Five minutes, plus the time to push everything at a slow 1 MB/s.
        let out = self.run(&args, Duration::from_secs(300 + bytes / 1_000_000))?;
        let text = format!("{}\n{}", out.stdout, out.stderr);
        if out.status.success() && text.lines().any(|l| l.trim().starts_with("Success")) {
            return Ok(format!(
                "Success: installed {} apk file(s) on {serial}",
                paths.len()
            ));
        }
        Err(Error::Adb(
            explain_failure(&text).unwrap_or_else(|| out.last_line()),
        ))
    }
}

/// The executable that `name` refers to: a path as it is, a bare name through `PATH`.
fn find_program(name: &Path) -> Option<PathBuf> {
    let runnable = |p: &PathBuf| {
        p.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    if name.components().count() > 1 {
        return Some(name.to_path_buf()).filter(runnable);
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(name))
        .find(runnable)
}

/// Waits for the child, and kills it (and only it) when the time is up.
fn wait(child: &mut Child, timeout: Duration) -> Result<ExitStatus> {
    let end = Instant::now() + timeout;
    let mut nap = Duration::from_millis(2);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) if Instant::now() < end => {
                thread::sleep(nap);
                nap = (nap * 2).min(Duration::from_millis(50));
            }
            result => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(Error::Adb(match result {
                    Err(e) => format!("could not wait for adb: {e}"),
                    _ => format!("adb did not finish within {} s", timeout.as_secs_f32()),
                }));
            }
        }
    }
}

/// Collects a child's output on a thread, so that neither a full pipe nor a background process
/// that inherited it can block us.
struct Pipe {
    data: Arc<Mutex<Vec<u8>>>,
    closed: Receiver<()>,
}

impl Pipe {
    fn drain(source: impl Read + Send + 'static) -> Self {
        let data = Arc::new(Mutex::new(Vec::new()));
        let (done, closed) = mpsc::channel();
        let shared = data.clone();
        thread::spawn(move || {
            let mut source = source.take(MAX_OUTPUT);
            let mut buf = [0; 16 * 1024];
            loop {
                match source.read(&mut buf) {
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Ok(0) | Err(_) => break,
                    Ok(n) => shared
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .extend_from_slice(&buf[..n]),
                }
            }
            let _ = done.send(());
        });
        Self { data, closed }
    }
    /// Call once the child has exited.
    fn text(self) -> String {
        let _ = self.closed.recv_timeout(Duration::from_secs(2));
        let data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8_lossy(&data).into_owned()
    }
}

impl Output {
    /// adb puts the reason last, after any progress messages.
    fn last_line(&self) -> String {
        let last = |s: &str| s.lines().rev().map(clean).find(|l| !l.is_empty());
        last(&self.stderr)
            .or_else(|| last(&self.stdout))
            .unwrap_or_else(|| format!("adb failed without a message ({})", self.status))
    }
}

/// Device output for use in a message: one short line without control characters.
fn clean(s: &str) -> String {
    let s: String = s.chars().filter(|c| !c.is_control()).take(300).collect();
    s.trim().into()
}

/// Serials are only ever passed as one argument on the host, never to a shell.
fn check_serial(serial: &str) -> Result<&str> {
    let ok = !serial.is_empty()
        && serial.len() <= 128
        && serial.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '[')
        && serial
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._:-[]%() ".contains(c));
    if ok {
        Ok(serial)
    } else {
        Err(Error::InvalidInput(format!(
            "not a valid device serial: {serial:?}"
        )))
    }
}

fn check_apk(path: &Path) -> Result<(PathBuf, u64)> {
    let bad = |why: &str| Error::InvalidInput(format!("{}: {why}", path.display()));
    if !path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("apk"))
    {
        return Err(bad("not an .apk file"));
    }
    let meta = path.symlink_metadata().map_err(|e| bad(&e.to_string()))?;
    if !meta.is_file() {
        return Err(bad("not a regular file"));
    }
    // Absolute, so that no path can be mistaken for an option.
    Ok((std::path::absolute(path)?, meta.len()))
}

#[derive(Debug, PartialEq)]
struct Entry {
    serial: String,
    state: String,
    model: String,
}

impl Entry {
    fn ready(&self) -> bool {
        self.state == "device"
    }
    fn describe(self, props: &HashMap<String, String>) -> AdbDevice {
        let get = |key: &str| props.get(key).filter(|v| !v.is_empty());
        let abis = get("ro.product.cpu.abilist").or_else(|| get("ro.product.cpu.abi"));
        AdbDevice {
            model: get("ro.product.model").cloned().unwrap_or(self.model),
            sdk: get("ro.build.version.sdk")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0),
            abis: abis
                .map(|v| v.split(',').map(Into::into).collect())
                .unwrap_or_default(),
            serial: self.serial,
            state: self.state,
        }
    }
}

/// Parses `adb devices -l`. Serials found through mDNS may contain spaces, so the state is
/// located by its name rather than by its column.
fn parse_devices(text: &str) -> Vec<Entry> {
    let parse = |line: &str| {
        if line.starts_with(['*', ' ']) || line.starts_with("List of devices") {
            return None;
        }
        let words: Vec<&str> = line.split_whitespace().collect();
        let at = 1 + words.iter().skip(1).position(|w| STATES.contains(w))?;
        let serial = words[..at].join(" ");
        check_serial(&serial).ok()?;
        let state = if words[at] == "no" {
            "no permissions"
        } else {
            words[at]
        };
        let model = words[at..]
            .iter()
            .find_map(|w| w.strip_prefix("model:"))
            .unwrap_or("");
        Some(Entry {
            serial,
            state: state.into(),
            model: model.replace('_', " "),
        })
    };
    text.lines().filter_map(parse).collect()
}

/// Parses the `[key]: [value]` lines of `getprop`.
fn parse_props(text: &str) -> HashMap<String, String> {
    let parse = |line: &str| {
        let (key, value) = line.trim().strip_prefix('[')?.split_once("]: [")?;
        Some((key.to_string(), clean(value.strip_suffix(']')?)))
    };
    text.lines().filter_map(parse).collect()
}

/// Identifies the phone behind a connection; `None` when it does not have a serial of its own.
fn hardware_id(props: &HashMap<String, String>) -> Option<(String, String)> {
    // Emulators and some cheap devices share one serial between different units.
    let real = |v: &&String| {
        !["", "unknown", "0123456789ABCDEF"].contains(&v.as_str()) && !v.starts_with("EMULATOR")
    };
    let serial = ["ro.serialno", "ro.boot.serialno"]
        .iter()
        .find_map(|key| props.get(*key).filter(real))?;
    let build = props
        .get("ro.build.fingerprint")
        .cloned()
        .unwrap_or_default();
    Some((serial.clone(), build))
}

/// Parses `package:<name> versionCode:<n>` lines; sorted, one entry per package.
fn parse_packages(text: &str) -> Vec<InstalledApp> {
    let parse = |line: &str| {
        let mut words = line.trim().strip_prefix("package:")?.split_whitespace();
        let package = check_package(words.next()?).ok()?;
        let code = words.find_map(|w| w.strip_prefix("versionCode:"))?;
        // Several versions of a shared library are listed together, separated by commas.
        let code = code
            .split(',')
            .filter_map(|v| v.parse::<u64>().ok())
            .max()?;
        Some((package.to_string(), code))
    };
    let apps: BTreeMap<_, _> = text.lines().filter_map(parse).collect();
    apps.into_iter()
        .map(|(package, version_code)| InstalledApp {
            package,
            version_code,
        })
        .collect()
}

/// Turns the `Failure [INSTALL_...: detail]` of the package manager into advice.
fn explain_failure(text: &str) -> Option<String> {
    let failure = text.find("Failure [").map_or(text, |at| &text[at..]);
    let start = failure.find("INSTALL_")?;
    let rest = failure[start..].lines().next()?;
    let end = rest.find(|c: char| !(c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'));
    let (code, detail) = rest.split_at(end.unwrap_or(rest.len()));
    let detail = clean(
        detail
            .trim_start_matches(':')
            .trim_end()
            .trim_end_matches(']'),
    );

    let short = code
        .trim_start_matches("INSTALL_")
        .trim_start_matches("FAILED_");
    let advice = match short {
        "VERSION_DOWNGRADE" => {
            "a newer version is already installed, and borealis never downgrades an app"
        }
        "UPDATE_INCOMPATIBLE"
        | "SHARED_USER_INCOMPATIBLE"
        | "PARSE_FAILED_INCONSISTENT_CERTIFICATES" => {
            "the installed app is signed with a different key, so it cannot be updated from this \
             source; borealis never uninstalls an app, as that would delete its data"
        }
        "MISSING_SPLIT" => {
            "the app needs split apks that were not given; install the base together with all \
             splits of the same download"
        }
        "NO_MATCHING_ABIS" | "CPU_ABI_INCOMPATIBLE" => {
            "the apk has no native code for the processor of this device; download it for a \
             device profile with a matching ABI"
        }
        "INSUFFICIENT_STORAGE" => "the device does not have enough free storage",
        "OLDER_SDK" => "the app needs a newer Android version than the device has",
        "NEWER_SDK" => "the app does not support an Android version as new as the device's",
        "DEPRECATED_SDK_VERSION" => "the app targets an Android version too old for this device",
        "MISSING_SHARED_LIBRARY" => "the app needs a shared library that the device lacks",
        "USER_RESTRICTED" => {
            "the device does not allow installs over USB; the user has to permit them in its \
             developer options"
        }
        "ABORTED" => "the install was cancelled or declined on the device",
        "VERIFICATION_FAILURE" | "VERIFICATION_TIMEOUT" => {
            "the device's package verifier did not approve the app"
        }
        "CONFLICTING_PROVIDER" | "DUPLICATE_PERMISSION" => {
            "another installed app already defines something this app needs to define"
        }
        "INVALID_APK" | "PARSE_FAILED_NOT_APK" | "PARSE_FAILED_NO_CERTIFICATES" => {
            "the device did not accept the files as valid signed apks of one app"
        }
        _ => "the device refused the install",
    };
    let detail = if detail.is_empty() {
        String::new()
    } else {
        format!(": {detail}")
    };
    Some(format!("{advice} [{code}{detail}]"))
}

#[cfg(test)]
mod tests;
