// SPDX-License-Identifier: GPL-3.0-or-later
//! The seam between the commands and the crates that talk to Play and adb, so that everything
//! above it can be tested without a network or a phone.
use borealis_core::*;
use borealis_fetch::adb::{self, AdbDevice};
use borealis_fetch::{DownloadOptions, DownloadReport};
use borealis_native::{NativeClient, Options};
use borealis_web::WebClient;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

pub type Progress<'a> = &'a (dyn Fn(u64, u64) + Sync);
/// Polled during a download, which stops soon after this returns true.
pub type Cancelled<'a> = &'a (dyn Fn() -> bool + Sync);

pub trait Backend: Send + Sync {
    fn search(&self, query: &str, next: Option<&str>) -> Result<AppPage>;
    fn suggest(&self, query: &str) -> Result<Vec<String>>;
    /// Details over the device API: exact version codes, sizes and permissions.
    fn native_details(&self, packages: &[String]) -> Result<Vec<App>>;
    /// Details from the public web listing: a fallback with fewer fields.
    fn web_details(&self, packages: &[String]) -> Result<Vec<App>>;
    fn top(&self, chart: &str, category: &str, limit: u32) -> Result<AppPage>;
    fn categories(&self) -> Result<Vec<Category>>;
    fn similar(&self, package: &str) -> Result<Vec<AppPage>>;
    fn data_safety(&self, package: &str) -> Result<DataSafety>;
    fn delivery(&self, package: &str, version_code: Option<u64>) -> Result<Delivery>;
    fn download(
        &self,
        delivery: &Delivery,
        opts: &DownloadOptions,
        progress: Progress,
        cancelled: Cancelled,
    ) -> Result<DownloadReport>;
    fn profiles(&self) -> Vec<DeviceInfo>;
    /// The built-in profile in use; `None` when it was loaded from a file.
    fn profile(&self) -> Option<DeviceInfo>;
    fn adb_devices(&self) -> Result<Vec<AdbDevice>>;
    fn installed(&self, serial: Option<&str>, include_system: bool) -> Result<Vec<InstalledApp>>;
    fn install(&self, serial: Option<&str>, apks: &[&Path]) -> Result<String>;
}

pub struct RealBackend {
    http: Http,
    opts: Options,
    web: WebClient,
    /// Built on first use, because it may check in with Play.
    native: Mutex<Option<Arc<NativeClient>>>,
}

impl RealBackend {
    pub fn new(opts: Options) -> Self {
        let http = Http::new();
        let web = WebClient::new(http.clone(), opts.locale.clone());
        Self {
            http,
            opts,
            web,
            native: Mutex::new(None),
        }
    }

    fn native(&self) -> Result<Arc<NativeClient>> {
        let mut slot = self.native.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(client) = &*slot {
            return Ok(client.clone());
        }
        let client = Arc::new(NativeClient::new(self.http.clone(), self.opts.clone())?);
        *slot = Some(client.clone());
        Ok(client)
    }
}

impl Backend for RealBackend {
    fn search(&self, query: &str, next: Option<&str>) -> Result<AppPage> {
        self.web.search(query, next)
    }
    fn suggest(&self, query: &str) -> Result<Vec<String>> {
        self.web.suggest(query)
    }
    fn native_details(&self, packages: &[String]) -> Result<Vec<App>> {
        self.native()?.details(packages)
    }
    fn web_details(&self, packages: &[String]) -> Result<Vec<App>> {
        self.web.details(packages)
    }
    fn top(&self, chart: &str, category: &str, limit: u32) -> Result<AppPage> {
        self.web.top(chart, category, limit)
    }
    fn categories(&self) -> Result<Vec<Category>> {
        self.web.categories()
    }
    fn similar(&self, package: &str) -> Result<Vec<AppPage>> {
        self.web.similar(package)
    }
    fn data_safety(&self, package: &str) -> Result<DataSafety> {
        self.web.data_safety(package)
    }
    fn delivery(&self, package: &str, version_code: Option<u64>) -> Result<Delivery> {
        self.native()?.delivery(package, version_code)
    }
    fn download(
        &self,
        delivery: &Delivery,
        opts: &DownloadOptions,
        progress: Progress,
        cancelled: Cancelled,
    ) -> Result<DownloadReport> {
        borealis_fetch::download(&self.http, delivery, opts, progress, cancelled)
    }
    fn profiles(&self) -> Vec<DeviceInfo> {
        borealis_native::devices()
    }
    fn profile(&self) -> Option<DeviceInfo> {
        borealis_native::devices()
            .into_iter()
            .find(|d| d.id == self.opts.device)
    }
    fn adb_devices(&self) -> Result<Vec<AdbDevice>> {
        adb::devices()
    }
    fn installed(&self, serial: Option<&str>, include_system: bool) -> Result<Vec<InstalledApp>> {
        adb::installed(serial, include_system)
    }
    fn install(&self, serial: Option<&str>, apks: &[&Path]) -> Result<String> {
        adb::install(serial, apks)
    }
}
