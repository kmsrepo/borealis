// SPDX-License-Identifier: GPL-3.0-or-later
//! Test double for [`Backend`]. It never touches the network or adb.
use crate::backend::{Backend, Cancelled, Progress};
use borealis_core::*;
use borealis_fetch::adb::AdbDevice;
use borealis_fetch::{DownloadOptions, DownloadReport, DownloadedFile};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::Duration;

pub struct Fake {
    pub native_down: bool,
    pub installed: Vec<InstalledApp>,
    pub devices: Vec<AdbDevice>,
    pub calls: Mutex<Vec<(&'static str, String)>>,
    /// Downloads and the query "slow" block until this is set.
    pub release: AtomicBool,
}

impl Default for Fake {
    fn default() -> Self {
        Self {
            native_down: false,
            installed: vec![
                InstalledApp {
                    package: "org.a.a".into(),
                    version_code: 7,
                },
                InstalledApp {
                    package: "org.missing.x".into(),
                    version_code: 1,
                },
            ],
            devices: vec![AdbDevice {
                serial: "FAKE1".into(),
                state: "device".into(),
                model: "Fake Phone".into(),
                sdk: 34,
                abis: vec!["arm64-v8a".into(), "armeabi-v7a".into()],
            }],
            calls: Mutex::default(),
            release: AtomicBool::new(true),
        }
    }
}

pub fn app(package: &str) -> App {
    App {
        package: package.into(),
        title: format!("Title of {package}"),
        developer: "Example".into(),
        summary: "A summary".into(),
        description: "A description".into(),
        version_name: "1.0".into(),
        version_code: 100,
        free: true,
        price: "Free".into(),
        rating: 4.5,
        installs: 1_000_000,
        icon_url: "https://img.example/icon".into(),
        ..App::default()
    }
}

pub fn delivery(package: &str, version_code: u64) -> Delivery {
    let file = |name: &str, kind| DeliveryFile {
        name: name.into(),
        kind,
        url: "https://play.example/d?token=SECRET".into(),
        size: 1000,
        sha1: String::new(),
        sha256: "ab".repeat(32),
    };
    Delivery {
        package: package.into(),
        version_code,
        files: vec![
            file("base.apk", FileKind::Base),
            file("config.arm64_v8a.apk", FileKind::Split),
            file("main.7.obb", FileKind::Obb),
        ],
    }
}

impl Fake {
    fn log(&self, name: &'static str, args: String) {
        self.calls.lock().unwrap().push((name, args));
    }
    pub fn count(&self, name: &str) -> usize {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.0 == name)
            .count()
    }
    pub fn last(&self, name: &str) -> String {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|c| c.0 == name)
            .expect(name)
            .1
            .clone()
    }
    fn wait(&self) {
        // Bounded, so that a failing test cannot hang.
        for _ in 0..2000 {
            if self.release.load(Ordering::SeqCst) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    fn known(packages: &[String], extra: &str) -> Vec<App> {
        packages
            .iter()
            .filter(|p| !p.contains("missing") && (!p.contains("webonly") || extra == "web"))
            .map(|p| app(p))
            .collect()
    }
}

impl Backend for Fake {
    fn search(&self, query: &str, next: Option<&str>) -> Result<AppPage> {
        self.log("search", query.into());
        if query == "slow" {
            self.wait();
        }
        if query == "panic" {
            panic!("requested by the test");
        }
        let page: usize = next.map_or(0, |n| n[1..].parse().unwrap());
        Ok(AppPage {
            title: String::new(),
            apps: (0..4)
                .map(|i| app(&format!("org.page{page}.app{i}")))
                .collect(),
            next: (page < 2).then(|| format!("p{}", page + 1)),
        })
    }
    fn suggest(&self, query: &str) -> Result<Vec<String>> {
        Ok(vec![format!("{query} one"), format!("{query} two")])
    }
    fn native_details(&self, packages: &[String]) -> Result<Vec<App>> {
        self.log("native_details", packages.join(" "));
        if self.native_down {
            return Err(Error::Network(
                "GET https://play.example/x?token=SECRET timed out".into(),
            ));
        }
        if packages.iter().any(|p| p.contains("refused")) {
            return Err(Error::Unauthorized("refused".into()));
        }
        Ok(Self::known(packages, "native"))
    }
    fn web_details(&self, packages: &[String]) -> Result<Vec<App>> {
        if packages.iter().any(|p| p.contains("webdown")) {
            return Err(Error::Network("web is down".into()));
        }
        let strip = |a: App| App {
            version_code: 0,
            download_size: 0,
            permissions: Vec::new(),
            offer_type: 0,
            ..a
        };
        Ok(Self::known(packages, "web")
            .into_iter()
            .map(strip)
            .collect())
    }
    fn top(&self, chart: &str, category: &str, limit: u32) -> Result<AppPage> {
        self.log("top", format!("{chart} {category} {limit}"));
        Ok(AppPage {
            apps: (0..limit + 2)
                .map(|i| app(&format!("org.top.a{i}")))
                .collect(),
            ..AppPage::default()
        })
    }
    fn categories(&self) -> Result<Vec<Category>> {
        Ok(vec![Category {
            id: "TOOLS".into(),
            title: "Tools".into(),
        }])
    }
    fn similar(&self, _: &str) -> Result<Vec<AppPage>> {
        let page = |title: &str, n: &str| AppPage {
            title: title.into(),
            apps: vec![app(&format!("org.{n}.a")), app(&format!("org.{n}.b"))],
            next: None,
        };
        Ok(vec![page("Similar", "s"), page("More by Example", "m")])
    }
    fn data_safety(&self, package: &str) -> Result<DataSafety> {
        let item = DataSafetyItem {
            category: "Location".into(),
            data: "Approximate location".into(),
            ..Default::default()
        };
        Ok(DataSafety {
            package: package.into(),
            collected: vec![item],
            ..DataSafety::default()
        })
    }
    fn delivery(&self, package: &str, version_code: Option<u64>) -> Result<Delivery> {
        self.log("delivery", format!("{package} {version_code:?}"));
        if package.contains("missing") {
            return Err(Error::NotFound(package.into()));
        }
        if package.contains("leaky") {
            return Err(Error::Network(
                "GET https://play.example/x?token=SECRET timed out".into(),
            ));
        }
        Ok(delivery(package, version_code.unwrap_or(100)))
    }
    fn download(
        &self,
        d: &Delivery,
        opts: &DownloadOptions,
        progress: Progress,
        cancelled: Cancelled,
    ) -> Result<DownloadReport> {
        self.log("download", opts.out_dir.display().to_string());
        let first = !self
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.1 == format!("{} Some(100)", d.package));
        match d.package.as_str() {
            "org.expired.x" if first => return Err(Error::Denied("HTTP 403".into())),
            "org.forbidden.x" => return Err(Error::Denied("HTTP 403".into())),
            "org.offline.x" => return Err(Error::Network("connection reset".into())),
            "org.busy.x" => return Err(Error::Io(std::io::ErrorKind::WouldBlock.into())),
            _ => {}
        }
        progress(1, 3000);
        progress(1, 3000);
        self.wait();
        if cancelled() {
            self.log("stopped", d.package.clone());
            return Err(Error::Denied("cancelled".into()));
        }
        progress(3000, 3000);
        let dir = opts
            .out_dir
            .join(&d.package)
            .join(d.version_code.to_string());
        std::fs::create_dir_all(&dir)?;
        let files = d
            .files
            .iter()
            .map(|f| {
                let path = dir.join(&f.name);
                std::fs::write(&path, "fake")?;
                Ok(DownloadedFile {
                    path,
                    kind: f.kind,
                    size: f.size,
                    sha256: f.sha256.clone(),
                    verified_by: "sha256".into(),
                    reused: false,
                })
            })
            .collect::<Result<_>>()?;
        Ok(DownloadReport {
            package: d.package.clone(),
            version_code: d.version_code,
            dir,
            files,
        })
    }
    fn profiles(&self) -> Vec<DeviceInfo> {
        let profile = |id: &str, abi: &str| DeviceInfo {
            id: id.into(),
            name: id.into(),
            sdk: 34,
            abis: vec![abi.into()],
        };
        vec![
            profile("fake-arm64", "arm64-v8a"),
            profile("fake-x86", "x86_64"),
        ]
    }
    fn profile(&self) -> Option<DeviceInfo> {
        self.profiles().into_iter().next()
    }
    fn adb_devices(&self) -> Result<Vec<AdbDevice>> {
        self.log("adb_devices", String::new());
        Ok(self.devices.clone())
    }
    fn installed(&self, serial: Option<&str>, include_system: bool) -> Result<Vec<InstalledApp>> {
        self.log("installed", format!("{serial:?} {include_system}"));
        let mut ready = self.devices.iter().filter(|d| d.state == "device");
        let model = ready.next().map(|d| &d.model);
        if serial.is_none() && ready.any(|d| Some(&d.model) != model) {
            return Err(Error::Adb(
                "several devices are ready, choose one by its serial".into(),
            ));
        }
        Ok(self.installed.clone())
    }
    fn install(&self, serial: Option<&str>, apks: &[&Path]) -> Result<String> {
        let names: Vec<_> = apks
            .iter()
            .map(|p| p.file_name().unwrap().to_str().unwrap())
            .collect();
        self.log(
            "install",
            format!("{} {}", serial.unwrap_or("-"), names.join(" ")),
        );
        Ok("Success".into())
    }
}

/// A private directory that removes itself.
pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("borealis-cli-test-{}-{n}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        Self(dir)
    }
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
