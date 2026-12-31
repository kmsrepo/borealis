// SPDX-License-Identifier: GPL-3.0-or-later
//! The command line, one function per subcommand.
use crate::backend::Backend;
use crate::cli::Command;
use crate::{ops, view};
use borealis_core::*;
use borealis_fetch::adb::AdbDevice;
use borealis_fetch::DownloadOptions;
use serde_json::{json, Value};
use std::io::{self, BufRead, Write};
use std::path::Path;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

pub const OK: u8 = 0;
pub const FAILURE: u8 = 1;
pub const USAGE: u8 = 2;

pub fn exit_code(e: &Error) -> u8 {
    match e {
        Error::InvalidInput(_) => USAGE,
        _ => FAILURE,
    }
}

/// Where a command reads and writes; tests pass buffers.
pub struct Console<'a> {
    pub out: &'a mut dyn Write,
    pub err: &'a mut (dyn Write + Send),
    pub input: &'a mut dyn BufRead,
    /// A person can answer a question.
    pub interactive: bool,
    /// stderr can redraw a progress line.
    pub live: bool,
}

struct Output {
    json: Value,
    text: String,
    /// Some of the requested work failed; the details are in the output.
    partial: bool,
}

fn output(json: Value, text: String) -> Result<Output> {
    Ok(Output {
        json,
        text,
        partial: false,
    })
}

pub fn run(command: &Command, as_json: bool, b: &dyn Backend, c: &mut Console) -> u8 {
    match execute(command, b, c) {
        Ok(o) => {
            let text = if as_json {
                format!("{}\n", o.json)
            } else {
                o.text
            };
            let code = if o.partial { FAILURE } else { OK };
            finish(c.out, &text, code)
        }
        Err(e) => fail(&e, as_json, c.out, c.err),
    }
}

/// Reports an error the way `--json` asks for and returns the exit code.
pub fn fail(e: &Error, as_json: bool, out: &mut dyn Write, err: &mut dyn Write) -> u8 {
    if as_json {
        return finish(out, &format!("{}\n", view::error_json(e)), exit_code(e));
    }
    let _ = writeln!(
        err,
        "borealis: {}",
        view::clean(&view::redact_urls(&e.to_string()))
    );
    exit_code(e)
}

/// A reader that went away, as in `borealis ... | head -1`, is not an error.
fn finish(out: &mut dyn Write, text: &str, code: u8) -> u8 {
    match out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
        Err(e) if e.kind() != io::ErrorKind::BrokenPipe => FAILURE,
        _ => code,
    }
}

fn warn(c: &mut Console, warnings: &[String]) {
    for w in warnings {
        let _ = writeln!(c.err, "warning: {}", view::clean(w));
    }
}

fn execute(command: &Command, b: &dyn Backend, c: &mut Console) -> Result<Output> {
    match command {
        Command::Search {
            query,
            limit,
            cursor,
        } => {
            let page = ops::search(b, &query.join(" "), cursor.as_deref(), *limit as usize)?;
            if let Some(next) = &page.next {
                let _ = writeln!(c.err, "more results: --cursor '{}'", view::clean(next));
            }
            let mut json = apps_json(&page.apps);
            json["next"] = json!(page.next);
            output(json, view::app_list(&page.apps))
        }
        Command::Suggest { query } => {
            let list = b.suggest(&query.join(" "))?;
            let text = list.iter().map(|s| view::clean(s) + "\n").collect();
            output(json!({ "suggestions": list }), text)
        }
        Command::Info { packages, full } => {
            let d = ops::details(b, packages)?;
            warn(c, &d.warnings);
            for p in &d.not_found {
                let _ = writeln!(c.err, "not found: {p}");
            }
            let text: Vec<String> = d.apps.iter().map(|a| view::app_text(a, *full)).collect();
            let mut json = apps_json(&d.apps);
            json["not_found"] = json!(d.not_found);
            json["partial"] = json!(d.partial);
            json["warnings"] = json!(d.warnings);
            Ok(Output {
                json,
                text: text.join("\n"),
                partial: !d.not_found.is_empty(),
            })
        }
        Command::Similar { package } => {
            let clusters = ops::similar(b, package, usize::MAX)?;
            let text: Vec<String> = clusters
                .iter()
                .map(|p| {
                    format!(
                        "== {} ==\n{}",
                        view::clean(&p.title),
                        view::app_list(&p.apps)
                    )
                })
                .collect();
            let json = clusters
                .iter()
                .map(|p| {
                    let mut json = apps_json(&p.apps);
                    json["title"] = json!(p.title);
                    json
                })
                .collect::<Vec<_>>();
            output(json!({ "clusters": json }), text.join("\n"))
        }
        Command::Top {
            chart,
            category,
            limit,
        } => {
            let page = ops::top(b, chart.id(), category, *limit)?;
            output(apps_json(&page.apps), view::app_list(&page.apps))
        }
        Command::Categories => {
            let list = b.categories()?;
            let rows: Vec<_> = list
                .iter()
                .map(|c| vec![view::clean(&c.id), view::clean(&c.title)])
                .collect();
            output(json!({ "categories": list }), view::table(&rows))
        }
        Command::Privacy { package } => {
            let d = b.data_safety(package)?;
            output(view::safety(&d, true), view::safety_text(&d))
        }
        Command::Files {
            package,
            version_code,
            urls,
        } => {
            let d = b.delivery(package, *version_code)?;
            let mut rows = Vec::new();
            for f in &d.files {
                let mut row = vec![
                    view::clean(&f.name),
                    view::kind(f.kind).into(),
                    view::size(f.size),
                ];
                if *urls {
                    row.push(view::clean(&f.url));
                }
                rows.push(row);
            }
            let total = view::size(view::total_size(&d));
            let head = format!(
                "{} version {}: {} files, {total}\n",
                d.package,
                d.version_code,
                d.files.len()
            );
            output(view::files(&d, *urls), head + &view::table(&rows))
        }
        Command::Download {
            packages,
            output,
            version_code,
            parallel,
        } => download(
            b,
            c,
            packages,
            output,
            *version_code,
            usize::from(*parallel),
        ),
        Command::Updates { serial, system } => {
            let live = c.live;
            let err = Mutex::new(&mut *c.err);
            let u = ops::updates(b, serial.as_deref(), *system, &|done, total| {
                if live {
                    let mut err = err.lock().unwrap_or_else(PoisonError::into_inner);
                    let _ = write!(err, "\rchecked {done} of {total} apps");
                }
                true
            })?;
            if live {
                let _ = write!(c.err, "\r\x1b[K");
            }
            warn(c, &u.warnings);
            let rows: Vec<_> = u
                .updates
                .iter()
                .map(|u| {
                    let version = format!(
                        "{} -> {}",
                        u.installed_version_code, u.available_version_code
                    );
                    let size = if u.download_size > 0 {
                        view::size(u.download_size)
                    } else {
                        String::new()
                    };
                    vec![
                        view::clean(&u.package),
                        version,
                        view::clean(&u.available_version_name),
                        size,
                    ]
                })
                .collect();
            let text = format!(
                "{}{} installed, {} with updates, {} up to date, {} not on Play\n",
                view::table(&rows),
                u.installed,
                u.updates.len(),
                u.up_to_date,
                u.not_on_play,
            );
            Ok(Output {
                json: json!(u),
                text,
                partial: u.unchecked > 0,
            })
        }
        Command::Devices => {
            let list = b.adb_devices()?;
            let rows: Vec<_> = list.iter().map(device_row).collect();
            output(json!({ "devices": list }), view::table(&rows))
        }
        Command::Profiles => {
            let list = b.profiles();
            let rows: Vec<_> = list
                .iter()
                .map(|d| {
                    vec![
                        d.id.clone(),
                        d.name.clone(),
                        format!("sdk {}", d.sdk),
                        d.abis.join(","),
                    ]
                })
                .collect();
            output(json!({ "profiles": list }), view::table(&rows))
        }
        Command::Install {
            package,
            serial,
            version_code,
            yes,
            output,
        } => install(
            b,
            c,
            package,
            serial.as_deref(),
            *version_code,
            *yes,
            output,
        ),
        Command::Mcp { .. } => Err(Error::InvalidInput("mcp is a server, not a command".into())),
    }
}

fn apps_json(apps: &[App]) -> Value {
    json!({ "apps": apps.iter().map(view::app_full).collect::<Vec<_>>() })
}

fn device_row(d: &AdbDevice) -> Vec<String> {
    vec![
        view::clean(&d.serial),
        view::clean(&d.state),
        view::clean(&d.model),
        format!("sdk {}", d.sdk),
        d.abis.join(","),
    ]
}

fn download(
    b: &dyn Backend,
    c: &mut Console,
    packages: &[String],
    out_dir: &Path,
    version_code: Option<u64>,
    parallel: usize,
) -> Result<Output> {
    if packages.len() > 1 && version_code.is_some() {
        return Err(Error::InvalidInput(
            "--version-code needs exactly one package".into(),
        ));
    }
    let opts = DownloadOptions {
        out_dir: out_dir.to_owned(),
        parallel,
    };
    let (mut done, mut errors, mut text) = (Vec::new(), Vec::new(), String::new());
    for package in packages {
        let result = b.delivery(package, version_code).and_then(|d| {
            with_progress(c, package, |p| {
                ops::download(b, &d, &opts, &|_| Ok(()), p, &|| false)
            })
        });
        match result {
            Ok(r) => {
                text += &format!(
                    "{} version {}: {}\n",
                    r.package,
                    r.version_code,
                    r.dir.display()
                );
                let rows: Vec<_> = r
                    .files
                    .iter()
                    .map(|f| {
                        let name = f
                            .path
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .into_owned();
                        let state = if f.reused {
                            "already present"
                        } else {
                            "downloaded"
                        };
                        vec![
                            format!("  {name}"),
                            view::size(f.size),
                            format!("{state}, checked by {}", f.verified_by),
                        ]
                    })
                    .collect();
                text += &view::table(&rows);
                done.push(view::report(&r));
            }
            Err(e) if packages.len() == 1 => return Err(e),
            Err(e) => {
                let _ = writeln!(
                    c.err,
                    "borealis: {package}: {}",
                    view::redact_urls(&e.to_string())
                );
                let mut json = view::error_json(&e);
                json["package"] = json!(package);
                errors.push(json);
            }
        }
    }
    let partial = !errors.is_empty();
    Ok(Output {
        json: json!({ "downloads": done, "errors": errors }),
        text,
        partial,
    })
}

/// Shows a progress line on a terminal and nothing otherwise.
fn with_progress<T>(
    c: &mut Console,
    label: &str,
    work: impl FnOnce(&(dyn Fn(u64, u64) + Sync)) -> Result<T>,
) -> Result<T> {
    if !c.live {
        return work(&|_, _| {});
    }
    let state = Mutex::new((&mut *c.err, None::<Instant>));
    let result = work(&|done, total| {
        let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
        if state
            .1
            .is_none_or(|t| t.elapsed() >= Duration::from_millis(100))
        {
            state.1 = Some(Instant::now());
            let _ = write!(
                state.0,
                "\r\x1b[K{label}: {} of {}",
                view::size(done),
                view::size(total)
            );
            let _ = state.0.flush();
        }
    });
    let _ = write!(c.err, "\r\x1b[K");
    result
}

fn install(
    b: &dyn Backend,
    c: &mut Console,
    package: &str,
    serial: Option<&str>,
    version_code: Option<u64>,
    yes: bool,
    out_dir: &Path,
) -> Result<Output> {
    if !yes && !c.interactive {
        return Err(Error::Denied(
            "install changes the device; pass --yes to confirm without a terminal".into(),
        ));
    }
    let device = ops::pick_device(b, serial)?;
    let mismatch = ops::mismatch(b, &device);
    warn(c, mismatch.as_slice());
    let delivery = b.delivery(package, version_code)?;
    if !yes {
        let _ = write!(
            c.err,
            "Install {package} version {} ({}) on {} ({})? [y/N] ",
            delivery.version_code,
            view::size(view::total_size(&delivery)),
            view::clean(&device.serial),
            view::clean(&device.model),
        );
        let _ = c.err.flush();
        let mut answer = String::new();
        c.input.read_line(&mut answer)?;
        if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            return Err(Error::Denied("install was not confirmed".into()));
        }
    }
    let opts = DownloadOptions {
        out_dir: out_dir.to_owned(),
        parallel: 4,
    };
    let report = with_progress(c, package, |p| {
        ops::download(b, &delivery, &opts, &|_| Ok(()), p, &|| false)
    })?;
    let mut done = ops::install(b, &device.serial, report)?;
    warn(c, &done.warnings);
    done.warnings.extend(mismatch);
    let text = format!(
        "Installed {package} version {} on {}\n",
        done.report.version_code,
        view::clean(&device.serial)
    );
    output(
        json!({
            "package": package,
            "version_code": done.report.version_code,
            "serial": device.serial,
            "message": done.message,
            "warnings": done.warnings,
        }),
        text,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::Cli;
    use crate::fake::{Fake, TempDir};
    use clap::Parser;

    struct Ran {
        code: u8,
        out: String,
        err: String,
    }

    fn run_with(b: &Fake, args: &[&str], answer: Option<&str>) -> Ran {
        let cli = Cli::try_parse_from([&["borealis"], args].concat()).unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run(
            &cli.command,
            cli.global.json,
            b,
            &mut Console {
                out: &mut out,
                err: &mut err,
                input: &mut answer.unwrap_or_default().as_bytes(),
                interactive: answer.is_some(),
                live: false,
            },
        );
        Ran {
            code,
            out: String::from_utf8(out).unwrap(),
            err: String::from_utf8(err).unwrap(),
        }
    }

    fn json(b: &Fake, args: &[&str]) -> (u8, Value) {
        let r = run_with(b, &[&["--json"], args].concat(), None);
        assert_eq!(
            r.out.matches('\n').count(),
            1,
            "one line of JSON: {}",
            r.out
        );
        (r.code, serde_json::from_str(&r.out).unwrap())
    }

    #[test]
    fn json_shapes() {
        let b = Fake::default();
        let (code, v) = json(&b, &["search", "-n", "5", "two", "words"]);
        assert_eq!((code, v["apps"].as_array().unwrap().len()), (0, 5));
        assert_eq!(v["next"], "1:p1");
        assert_eq!(b.last("search"), "two words");
        assert_eq!(
            json(&b, &["suggest", "fire"]).1["suggestions"][0],
            "fire one"
        );
        assert_eq!(
            json(&b, &["info", "org.a.a"]).1["apps"][0]["version_code"],
            100
        );
        assert_eq!(
            json(&b, &["similar", "org.a.a"]).1["clusters"][0]["title"],
            "Similar"
        );
        assert_eq!(
            json(&b, &["top", "-n", "3"]).1["apps"]
                .as_array()
                .unwrap()
                .len(),
            3
        );
        assert_eq!(b.last("top"), "top_free APPLICATION 3");
        assert_eq!(json(&b, &["categories"]).1["categories"][0]["id"], "TOOLS");
        assert_eq!(json(&b, &["privacy", "org.a.a"]).1["shared"], json!([]));
        assert_eq!(json(&b, &["devices"]).1["devices"][0]["serial"], "FAKE1");
        assert_eq!(json(&b, &["profiles"]).1["profiles"][0]["id"], "fake-arm64");
        assert_eq!(json(&b, &["updates"]).1["updates"][0]["package"], "org.a.a");
    }

    #[test]
    fn files_never_leak_urls_by_default() {
        let b = Fake::default();
        for args in [&["files", "org.a.a"][..], &["--json", "files", "org.a.a"]] {
            let r = run_with(&b, args, None);
            assert_eq!(r.code, 0);
            assert!(!r.out.contains("SECRET") && !r.err.contains("SECRET"));
        }
        assert!(run_with(&b, &["files", "org.a.a", "--urls"], None)
            .out
            .contains("SECRET"));
        assert_eq!(b.count("download"), 0);
    }

    #[test]
    fn errors_and_exit_codes() {
        let b = Fake::default();
        let (code, v) = json(&b, &["info", "org.missing.x"]);
        assert_eq!(
            (code, &v["error"]["code"], &v["error"]["retryable"]),
            (1, &json!("not_found"), &json!(false))
        );
        let r = run_with(&b, &["info", "org.missing.x"], None);
        assert_eq!((r.code, r.out.as_str()), (1, ""));
        assert!(r.err.starts_with("borealis: not found"));
        let (code, v) = json(&b, &["info", "org.a.a", "org.missing.x"]);
        assert_eq!((code, &v["not_found"]), (1, &json!(["org.missing.x"])));
        let (code, v) = json(&b, &["search", "q", "--cursor", "junk"]);
        assert_eq!((code, &v["error"]["code"]), (2, &json!("invalid_input")));
        let (_, v) = json(&b, &["files", "org.leaky.x"]);
        assert_eq!(v["error"]["retryable"], true);
        assert!(!v.to_string().contains("SECRET"), "{v}");
    }

    #[test]
    fn downloads_several_and_reports_failures() {
        let (b, t) = (Fake::default(), TempDir::new());
        let dir = t.path().to_str().unwrap();
        let (code, v) = json(
            &b,
            &["download", "-o", dir, "org.a.a", "org.missing.x", "org.b.b"],
        );
        assert_eq!(code, 1);
        assert_eq!(v["downloads"].as_array().unwrap().len(), 2);
        assert_eq!(v["errors"][0]["package"], "org.missing.x");
        assert_eq!(v["errors"][0]["error"]["code"], "not_found");
        assert_eq!(
            json(&b, &["download", "-o", dir, "org.missing.x"]).1["error"]["code"],
            "not_found"
        );
        assert_eq!(
            json(
                &b,
                &[
                    "download",
                    "-o",
                    dir,
                    "--version-code",
                    "1",
                    "org.a.a",
                    "org.b.b"
                ]
            )
            .0,
            2
        );
    }

    #[test]
    fn install_needs_consent() {
        let (b, t) = (Fake::default(), TempDir::new());
        let args = ["install", "org.a.a", "-o", t.path().to_str().unwrap()];
        let (code, v) = json(&b, &args);
        assert_eq!((code, &v["error"]["code"]), (1, &json!("denied")));
        assert_eq!(
            b.count("adb_devices") + b.count("delivery"),
            0,
            "refused before anything else"
        );
        assert_eq!(run_with(&b, &args, Some("\n")).code, 1);
        assert_eq!(b.count("download") + b.count("install"), 0);
        let r = run_with(&b, &args, Some("y\n"));
        assert_eq!(r.code, 0, "{}", r.err);
        assert!(r.err.contains("[y/N]") && r.out.contains("on FAKE1"));
        assert_eq!(
            b.last("install"),
            "FAKE1 base.apk config.arm64_v8a.apk",
            "the OBB file is not an APK"
        );
        assert!(
            r.err
                .contains("warning: downloaded but not copied to the device")
                && r.err.contains("main.7.obb")
        );
        assert_eq!(
            run_with(&b, &[&args[..], &["--yes"]].concat(), None).code,
            0
        );
        let mut old = Fake::default();
        old.devices[0].sdk = 21;
        let (code, v) = json(&old, &[&args[..], &["--yes"]].concat());
        assert_eq!(
            (code, v["warnings"].as_array().unwrap().len()),
            (0, 2),
            "a person may insist: {v}"
        );
    }

    #[test]
    fn survives_a_closed_pipe() {
        struct Closed;
        impl Write for Closed {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        assert_eq!(finish(&mut Closed, "x", OK), OK);
    }
}
