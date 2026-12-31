// SPDX-License-Identifier: GPL-3.0-or-later
//! Operations shared by the command line and the MCP tools.
use crate::backend::{Backend, Cancelled, Progress};
use crate::view;
use borealis_core::*;
use borealis_fetch::adb::AdbDevice;
use borealis_fetch::{DownloadOptions, DownloadReport};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

pub const DEFAULT_CATEGORY: &str = "APPLICATION";
/// What the device API takes in one request.
pub const UPDATE_BATCH: usize = 100;
const MAX_PAGES: usize = 8;

/// Collects `limit` results. The cursor we hand out is `<skip>:<page token>`, because a page
/// from Play may hold more apps than were asked for.
pub fn search(b: &dyn Backend, query: &str, cursor: Option<&str>, limit: usize) -> Result<AppPage> {
    let bad = || Error::InvalidInput("cursor does not come from an earlier search result".into());
    let (mut skip, mut token) = match cursor {
        None => (0, None),
        Some(c) => {
            let (skip, token) = c.split_once(':').ok_or_else(bad)?;
            let skip: usize = skip.parse().map_err(|_| bad())?;
            (skip, (!token.is_empty()).then(|| token.to_owned()))
        }
    };
    let mut out = AppPage::default();
    let mut seen = HashSet::new();
    for page_no in 0..MAX_PAGES {
        let page = match b.search(query, token.as_deref()) {
            Ok(page) => page,
            // Keep what we have and let the caller retry from here.
            Err(_) if page_no > 0 => {
                out.next = Some(format!("0:{}", token.unwrap_or_default()));
                break;
            }
            Err(e) => return Err(e),
        };
        if page_no == 0 {
            out.title = page.title;
        }
        let total = page.apps.len();
        for (i, app) in page.apps.into_iter().enumerate().skip(skip) {
            if out.apps.len() == limit {
                out.next = Some(format!("{i}:{}", token.unwrap_or_default()));
                return Ok(out);
            }
            if seen.insert(app.package.clone()) {
                out.apps.push(app);
            }
        }
        skip = 0;
        // An empty page or a repeated token would loop without progress.
        if page.next.is_none() || page.next == token || total == 0 {
            break;
        }
        token = page.next;
        if out.apps.len() == limit || page_no + 1 == MAX_PAGES {
            out.next = Some(format!("0:{}", token.unwrap_or_default()));
            break;
        }
    }
    Ok(out)
}

#[derive(Debug, Default)]
pub struct Details {
    pub apps: Vec<App>,
    pub not_found: Vec<String>,
    /// Packages known only from the web listing, which has no version code, size or permissions.
    pub partial: Vec<String>,
    pub warnings: Vec<String>,
}

/// Device API first. The web listing stands in when that API is down for the moment, and tells
/// apps that are not offered to this device profile from apps that do not exist.
pub fn details(b: &dyn Backend, packages: &[String]) -> Result<Details> {
    let mut wanted: Vec<String> = Vec::new();
    for p in packages {
        let p = check_package(p)?;
        if !wanted.iter().any(|w| w == p) {
            wanted.push(p.to_owned());
        }
    }
    let mut out = Details::default();
    let mut found: HashMap<String, App> = HashMap::new();
    let mut add = |apps: Vec<App>| found.extend(apps.into_iter().map(|a| (a.package.clone(), a)));
    let native_error = match b.native_details(&wanted) {
        Ok(apps) => {
            add(apps);
            None
        }
        Err(Error::NotFound(_)) => None,
        Err(e) if e.retryable() => Some(e),
        Err(e) => return Err(e),
    };
    let missing: Vec<String> = wanted
        .iter()
        .filter(|p| !found.contains_key(*p))
        .cloned()
        .collect();
    if !missing.is_empty() {
        match b.web_details(&missing) {
            Ok(apps) if apps.is_empty() => {}
            Ok(apps) => {
                out.partial = apps.iter().map(|a| a.package.clone()).collect();
                let why = match &native_error {
                    Some(e) => format!(
                        "the device API failed ({})",
                        view::redact_urls(&e.to_string())
                    ),
                    None => "not offered to the selected device profile".into(),
                };
                out.warnings.push(format!(
                    "partial result for {}: from the web listing, without version code, size and permissions; {why}",
                    out.partial.join(", ")
                ));
                found.extend(apps.into_iter().map(|a| (a.package.clone(), a)));
            }
            Err(e) => match native_error {
                // Neither source answered, so nothing may be called missing.
                Some(native) => return Err(native),
                // The device API did answer: it does not know these packages.
                None => out.warnings.push(format!(
                    "the web listing could not be asked about {} ({})",
                    missing.join(", "),
                    view::redact_urls(&e.to_string())
                )),
            },
        }
    }
    for p in wanted {
        match found.remove(&p) {
            Some(app) => out.apps.push(app),
            None => out.not_found.push(p),
        }
    }
    match native_error {
        Some(e) if out.apps.is_empty() => Err(e),
        None if out.apps.is_empty() && out.not_found.len() == 1 => Err(Error::NotFound(format!(
            "{} is not on Google Play",
            out.not_found[0]
        ))),
        _ => Ok(out),
    }
}

/// Titled groups of similar apps with at most `limit` apps in total.
pub fn similar(b: &dyn Backend, package: &str, limit: usize) -> Result<Vec<AppPage>> {
    let mut left = limit;
    let mut clusters = b.similar(check_package(package)?)?;
    for c in &mut clusters {
        c.apps.truncate(left);
        left -= c.apps.len();
    }
    clusters.retain(|c| !c.apps.is_empty());
    Ok(clusters)
}

pub fn top(b: &dyn Backend, chart: &str, category: &str, limit: u32) -> Result<AppPage> {
    let mut page = b.top(chart, category, limit)?;
    page.apps.truncate(limit as usize);
    Ok(page)
}

#[derive(Debug, Clone, Serialize)]
pub struct Update {
    pub package: String,
    pub title: String,
    pub installed_version_code: u64,
    pub available_version_code: u64,
    pub available_version_name: String,
    pub download_size: u64,
    /// Absent when Play did not say.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub free: Option<bool>,
}

#[derive(Debug, Default, Serialize)]
pub struct Updates {
    pub installed: usize,
    pub up_to_date: usize,
    /// Side-loaded, delisted, or not offered to this device profile.
    pub not_on_play: usize,
    /// Could not be compared because a batch failed.
    pub unchecked: usize,
    pub updates: Vec<Update>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

pub fn updates(
    b: &dyn Backend,
    serial: Option<&str>,
    include_system: bool,
    progress: &dyn Fn(usize, usize) -> bool,
) -> Result<Updates> {
    let installed = b.installed(serial, include_system)?;
    let mut out = Updates {
        installed: installed.len(),
        ..Updates::default()
    };
    let mut last_error = None;
    let mut done = 0;
    for batch in installed.chunks(UPDATE_BATCH) {
        if !progress(done, installed.len()) {
            return Err(Error::Denied("cancelled".into()));
        }
        done += batch.len();
        let names: Vec<String> = batch.iter().map(|i| i.package.clone()).collect();
        let apps: HashMap<String, App> = match b.native_details(&names) {
            Ok(apps) => apps.into_iter().map(|a| (a.package.clone(), a)).collect(),
            Err(e @ Error::InvalidInput(_)) => return Err(e),
            Err(Error::NotFound(_)) => HashMap::new(),
            Err(e) => {
                out.unchecked += batch.len();
                out.warnings.push(format!(
                    "{} apps not checked: {}",
                    batch.len(),
                    view::redact_urls(&e.to_string())
                ));
                last_error = Some(e);
                continue;
            }
        };
        for i in batch {
            match apps.get(&i.package) {
                Some(app) if app.version_code > i.version_code => out.updates.push(Update {
                    package: i.package.clone(),
                    title: app.title.clone(),
                    installed_version_code: i.version_code,
                    available_version_code: app.version_code,
                    available_version_name: app.version_name.clone(),
                    download_size: app.download_size,
                    free: view::is_free(app),
                }),
                Some(app) if app.version_code > 0 => out.up_to_date += 1,
                _ => out.not_on_play += 1,
            }
        }
    }
    match last_error {
        Some(e) if out.unchecked == out.installed => Err(e),
        _ => Ok(out),
    }
}

/// Picks the device up front, so that a mistake surfaces before a large download.
pub fn pick_device(b: &dyn Backend, serial: Option<&str>) -> Result<AdbDevice> {
    let devices = b.adb_devices()?;
    if let Some(serial) = serial {
        return match devices.into_iter().find(|d| d.serial == serial) {
            Some(d) if d.state == "device" => Ok(d),
            Some(d) => Err(Error::Adb(format!("{} is {}", d.serial, d.state))),
            None => Err(Error::Adb(format!("no device with serial {serial:?}"))),
        };
    }
    let (mut ready, other): (Vec<_>, Vec<_>) =
        devices.into_iter().partition(|d| d.state == "device");
    if ready.len() > 1 {
        // One phone can be listed twice. Only the adb layer can tell, and it fails here if
        // these are different devices.
        b.installed(None, false)?;
    }
    if ready.is_empty() {
        let states: Vec<String> = other
            .iter()
            .map(|d| format!("{} is {}", d.serial, d.state))
            .collect();
        return Err(Error::Adb(match states.is_empty() {
            true => "no device is connected".into(),
            false => format!("no device is ready: {}", states.join(", ")),
        }));
    }
    Ok(ready.swap_remove(0))
}

/// Play delivers for the selected profile, not for the phone. Says why the result would not run.
pub fn mismatch(b: &dyn Backend, device: &AdbDevice) -> Option<String> {
    let profile = b.profile()?;
    let runs = |p: &DeviceInfo| {
        let abi =
            device.abis.is_empty() || p.abis.first().is_none_or(|abi| device.abis.contains(abi));
        abi && (device.sdk == 0 || p.sdk <= device.sdk)
    };
    if runs(&profile) {
        return None;
    }
    let better: Vec<String> = b
        .profiles()
        .into_iter()
        .filter(runs)
        .map(|p| p.id)
        .take(5)
        .collect();
    Some(format!(
        "device profile {} (sdk {}, {}) does not fit {} (sdk {}, {}); {}",
        profile.id,
        profile.sdk,
        profile.abis.join("/"),
        device.serial,
        device.sdk,
        device.abis.join("/"),
        if better.is_empty() {
            "no built-in profile fits".into()
        } else {
            format!("profiles that fit --device: {}", better.join(", "))
        },
    ))
}

/// Downloads a delivery. `check` runs before every attempt and can veto it.
///
/// Download links expire, so a refused one is replaced by a fresh delivery, once. The second
/// attempt resumes from the partial files of the first.
pub fn download(
    b: &dyn Backend,
    delivery: &Delivery,
    opts: &DownloadOptions,
    check: &dyn Fn(&Delivery) -> Result<()>,
    progress: Progress,
    cancelled: Cancelled,
) -> Result<DownloadReport> {
    let attempt = |d: &Delivery| {
        check(d)?;
        b.download(d, opts, progress, cancelled)
    };
    let result = match attempt(delivery) {
        Err(Error::Denied(_)) if !cancelled() => b
            .delivery(&delivery.package, Some(delivery.version_code))
            .and_then(|fresh| attempt(&fresh)),
        result => result,
    };
    result.map_err(|e| match e {
        Error::Network(why) => {
            Error::Network(format!("{why}; partial files are kept, so running the download again resumes it"))
        }
        // How the download directory reports that it is locked.
        Error::Io(e) if e.kind() == ErrorKind::WouldBlock => Error::Io(io::Error::new(
            ErrorKind::WouldBlock,
            format!(
                "{} version {} is already being downloaded to this directory; wait for that download to finish",
                delivery.package, delivery.version_code
            ),
        )),
        e => e,
    })
}

#[derive(Debug)]
pub struct Installed {
    pub report: DownloadReport,
    pub message: String,
    pub warnings: Vec<String>,
}

/// Installs a finished download. Only the base APK and its splits form an install session.
pub fn install(b: &dyn Backend, serial: &str, report: DownloadReport) -> Result<Installed> {
    let (apks, rest): (Vec<_>, Vec<_>) = report
        .files
        .iter()
        .partition(|f| matches!(f.kind, FileKind::Base | FileKind::Split));
    if !apks.iter().any(|f| f.kind == FileKind::Base) {
        return Err(Error::NotSupported(format!(
            "{} has no base APK",
            report.package
        )));
    }
    let mut warnings = Vec::new();
    if !rest.is_empty() {
        warnings.push(format!(
            "downloaded but not copied to the device: {}; the app may fetch this data itself",
            rest.iter()
                .map(|f| f.path.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    let paths: Vec<PathBuf> = apks.iter().map(|f| f.path.clone()).collect();
    let refs: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();
    let message = b.install(Some(serial), &refs)?;
    Ok(Installed {
        report,
        message,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::{Fake, TempDir};

    fn names(page: &AppPage) -> Vec<&str> {
        page.apps.iter().map(|a| a.package.as_str()).collect()
    }

    #[test]
    fn search_pages_without_gaps() {
        // The fake serves 3 pages of 4 apps.
        let b = Fake::default();
        let all = search(&b, "q", None, 100).unwrap();
        assert_eq!(all.apps.len(), 12);
        assert_eq!(all.next, None);
        for limit in 1..=13 {
            let (mut got, mut cursor) = (Vec::new(), None);
            loop {
                let page = search(&b, "q", cursor.as_deref(), limit).unwrap();
                assert!(page.apps.len() <= limit);
                got.extend(page.apps.iter().map(|a| a.package.clone()));
                cursor = page.next;
                if cursor.is_none() {
                    break;
                }
            }
            assert_eq!(got, names(&all), "limit {limit}");
        }
        for bad in ["", "x", "-1:", "a:b"] {
            assert_eq!(
                search(&b, "q", Some(bad), 1).unwrap_err().code(),
                "invalid_input"
            );
        }
    }

    #[test]
    fn details_fall_back_to_the_web() {
        let ask =
            |b: &Fake, p: &[&str]| details(b, &p.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        let b = Fake::default();
        let d = ask(
            &b,
            &[
                "org.b.b",
                "org.missing.x",
                "org.a.a",
                "org.b.b",
                "org.webonly.x",
            ],
        )
        .unwrap();
        assert_eq!(
            d.apps
                .iter()
                .map(|a| a.package.as_str())
                .collect::<Vec<_>>(),
            ["org.b.b", "org.a.a", "org.webonly.x"]
        );
        assert_eq!(d.not_found, ["org.missing.x"]);
        assert_eq!(
            (d.partial, d.warnings.len()),
            (vec!["org.webonly.x".to_owned()], 1)
        );
        assert_eq!(ask(&b, &["org.missing.x"]).unwrap_err().code(), "not_found");
        assert_eq!(
            ask(&b, &["org.missing.x", "org.missing.y"])
                .unwrap()
                .not_found
                .len(),
            2
        );
        assert_eq!(ask(&b, &["../x"]).unwrap_err().code(), "invalid_input");
        assert_eq!(
            ask(&b, &["org.refused.x"]).unwrap_err().code(),
            "unauthorized",
            "only outages fall back"
        );
        let d = ask(&b, &["org.a.a", "org.missing.webdown"]).unwrap();
        assert_eq!(
            (d.apps.len(), d.not_found.len(), d.warnings.len()),
            (1, 1, 1)
        );

        let down = Fake {
            native_down: true,
            ..Fake::default()
        };
        let d = ask(&down, &["org.a.a"]).unwrap();
        assert!(d.warnings[0].contains("device API failed") && !d.warnings[0].contains("SECRET"));
        assert_eq!((d.partial.len(), d.apps[0].version_code), (1, 0));
        assert_eq!(
            ask(&down, &["org.missing.x"]).unwrap_err().code(),
            "network",
            "unknown is not missing"
        );
    }

    #[test]
    fn updates_are_batched() {
        let app = |package: String, version_code| InstalledApp {
            package,
            version_code,
        };
        let mut installed: Vec<_> = (0..UPDATE_BATCH * 2 + 1)
            .map(|i| app(format!("org.x.a{i}"), if i == 0 { 1 } else { 100 }))
            .collect();
        installed.push(app("org.missing.x".into(), 1));
        let mut b = Fake {
            installed,
            ..Fake::default()
        };
        let u = updates(&b, None, false, &|_, _| true).unwrap();
        assert_eq!(
            (u.installed, u.up_to_date, u.not_on_play, u.unchecked),
            (202, 200, 1, 0)
        );
        assert_eq!(u.updates[0].package, "org.x.a0");
        assert_eq!(b.count("native_details"), 3);
        assert_eq!(
            updates(&b, None, false, &|_, _| false).unwrap_err().code(),
            "denied"
        );
        b.native_down = true;
        assert_eq!(
            updates(&b, None, false, &|_, _| true).unwrap_err().code(),
            "network"
        );
    }

    #[test]
    fn device_choice_and_profile() {
        let mut b = Fake::default();
        assert_eq!(pick_device(&b, None).unwrap().serial, "FAKE1");
        assert_eq!(pick_device(&b, Some("nope")).unwrap_err().code(), "adb");
        assert_eq!(mismatch(&b, &pick_device(&b, None).unwrap()), None);
        let old = AdbDevice {
            sdk: 30,
            ..b.devices[0].clone()
        };
        assert!(mismatch(&b, &old)
            .unwrap()
            .contains("no built-in profile fits"));
        assert_eq!(
            mismatch(
                &b,
                &AdbDevice {
                    sdk: 0,
                    abis: vec![],
                    ..old
                }
            ),
            None,
            "unknown is no mismatch"
        );
        // The same phone over two connections, then two different ones.
        let mut second = b.devices[0].clone();
        second.serial = "FAKE2".into();
        b.devices.push(second);
        assert_eq!(pick_device(&b, None).unwrap().serial, "FAKE1");
        b.devices[1].model = "Other".into();
        b.devices[1].abis = vec!["x86_64".into()];
        assert!(pick_device(&b, None)
            .unwrap_err()
            .to_string()
            .contains("several devices"));
        assert!(mismatch(&b, &b.devices[1])
            .unwrap()
            .contains("fit --device: fake-x86"));
        b.devices[1].state = "unauthorized".into();
        assert_eq!(
            pick_device(&b, None).unwrap().serial,
            "FAKE1",
            "only one is ready"
        );
        assert!(pick_device(&b, Some("FAKE2"))
            .unwrap_err()
            .to_string()
            .contains("unauthorized"));
        b.devices.remove(0);
        assert!(pick_device(&b, None)
            .unwrap_err()
            .to_string()
            .contains("FAKE2 is unauthorized"));
        b.devices.clear();
        assert_eq!(pick_device(&b, None).unwrap_err().code(), "adb");
    }

    #[test]
    fn refused_links_are_refreshed_once() {
        let t = TempDir::new();
        let get = |b: &Fake, package: &str| {
            let opts = DownloadOptions {
                out_dir: t.path().into(),
                parallel: 1,
            };
            download(
                b,
                &b.delivery(package, None)?,
                &opts,
                &|_| Ok(()),
                &|_, _| {},
                &|| false,
            )
        };
        let b = Fake::default();
        assert_eq!(get(&b, "org.expired.x").unwrap().version_code, 100);
        assert_eq!((b.count("delivery"), b.count("download")), (2, 2));
        assert_eq!(
            b.last("delivery"),
            "org.expired.x Some(100)",
            "the version is pinned"
        );
        assert_eq!(get(&b, "org.forbidden.x").unwrap_err().code(), "denied");
        assert_eq!(
            (b.count("delivery"), b.count("download")),
            (4, 4),
            "once, then the error stands"
        );
        let e = get(&b, "org.offline.x").unwrap_err();
        assert!(e.retryable() && e.to_string().contains("resumes"));
        let e = get(&b, "org.busy.x").unwrap_err();
        assert!(
            e.code() == "io" && e.to_string().contains("already being downloaded"),
            "{e}"
        );
        assert_eq!(b.count("download"), 6);
    }

    #[test]
    fn similar_limits_the_total() {
        let b = Fake::default();
        let total = |n| {
            similar(&b, "org.a.a", n)
                .unwrap()
                .iter()
                .map(|c| c.apps.len())
                .sum::<usize>()
        };
        assert_eq!((total(1), total(3), total(50)), (1, 3, 4));
    }
}
