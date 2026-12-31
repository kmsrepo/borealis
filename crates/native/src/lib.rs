// SPDX-License-Identifier: GPL-3.0-or-later
//! Anonymous Play protobuf lane: device check-in, app details, file delivery.
//!
//! Ported from gplayapi, Copyright Aurora OSS. No Google account is involved: requests are signed
//! with the identity Play assigns to a device profile at check-in.
mod checkin;
mod delivery;
mod device;
mod items;
mod proto;
mod session;
mod wire;

use borealis_core::*;
use device::Profile;
use session::{Session, SessionStore};
use std::path::PathBuf;

pub use device::{devices, DEFAULT_DEVICE};

const BASE_URL: &str = "https://play.googleapis.com";
const PROTOBUF: &str = "application/x-protobuf";

/// Packages per getItems request; full answers run to about 30 KB each.
const ITEMS_PER_REQUEST: usize = 100;

#[derive(Debug, Clone)]
pub struct Options {
    /// Built-in profile id (see [`devices`]) or a path to a `.properties` file.
    pub device: String,
    pub locale: Locale,
    /// Extra languages whose split APKs should be delivered.
    pub extra_locales: Vec<Locale>,
    /// Session cache directory, created 0700; `None` disables caching.
    pub cache_dir: Option<PathBuf>,
}

/// Shareable between threads: concurrent calls use one session and mint it once.
pub struct NativeClient {
    http: Box<dyn Transport>,
    device: Profile,
    locale: Locale,
    extra_locales: Vec<Locale>,
    sessions: SessionStore,
}

impl NativeClient {
    /// Validates the options and creates the cache directory; sends nothing.
    pub fn new(http: Http, opts: Options) -> Result<Self> {
        Self::with_transport(Box::new(http), opts)
    }

    fn with_transport(http: Box<dyn Transport>, opts: Options) -> Result<Self> {
        let device = Profile::load(&opts.device)?;
        // The fields are public, so a locale need not have come from `Locale::parse`.
        let checked = |l: &Locale| Locale::parse(&l.bcp47());
        let locale = checked(&opts.locale)?;
        let extra_locales = opts
            .extra_locales
            .iter()
            .map(checked)
            .collect::<Result<_>>()?;
        let sessions = SessionStore::new(opts.cache_dir.as_deref(), &device, &locale)?;
        Ok(Self {
            http,
            device,
            locale,
            extra_locales,
            sessions,
        })
    }

    /// Packages Play does not know are absent from the result.
    pub fn details(&self, packages: &[String]) -> Result<Vec<App>> {
        let mut wanted: Vec<&str> = Vec::new();
        for package in packages {
            let package = check_package(package)?;
            if !wanted.contains(&package) {
                wanted.push(package);
            }
        }
        let mut apps = Vec::new();
        for chunk in wanted.chunks(ITEMS_PER_REQUEST) {
            let bytes = self.signed("getItems", |headers| items::request(chunk, headers))?;
            let answer = items::parse(&bytes)?;
            apps.extend(
                answer
                    .into_iter()
                    .filter(|app| chunk.contains(&app.package.as_str())),
            );
        }
        Ok(apps)
    }

    /// `version_code: None` resolves the current version first. Free apps only.
    pub fn delivery(&self, package: &str, version_code: Option<u64>) -> Result<Delivery> {
        let package = check_package(package)?;
        let (version_code, offer_type) = match version_code {
            Some(code) => (code, items::DEFAULT_OFFER_TYPE),
            None => self.current_version(package)?,
        };
        let bytes = self.signed("delivery", |headers| {
            delivery::request(package, version_code, offer_type, headers)
        })?;
        delivery::parse(package, version_code, &bytes)
    }

    fn current_version(&self, package: &str) -> Result<(u64, u32)> {
        let app = self.details(&[package.to_owned()])?.into_iter().next();
        let app = app.ok_or_else(|| Error::NotFound(format!("{package} is not on Google Play")))?;
        if !app.free && !app.price.is_empty() {
            return Err(Error::NotPurchased(format!("{package} is a paid app")));
        }
        if app.version_code == 0 {
            return Err(Error::NotSupported(format!(
                "Play lists no version of {package}"
            )));
        }
        Ok((app.version_code, app.offer_type))
    }

    /// Sends a request built from the session's headers. When Play rejects the session it is
    /// replaced and the request repeated, once.
    fn signed(
        &self,
        endpoint: &str,
        request: impl Fn(wire::Headers) -> Request,
    ) -> Result<Vec<u8>> {
        let session = self.session()?;
        match self.send_as(&session, endpoint, &request) {
            Err(Error::Unauthorized(_)) => {
                self.sessions.invalidate(&session);
                self.send_as(&self.session()?, endpoint, &request)
            }
            answer => answer,
        }
    }

    fn send_as(
        &self,
        session: &Session,
        endpoint: &str,
        request: impl Fn(wire::Headers) -> Request,
    ) -> Result<Vec<u8>> {
        let headers =
            wire::anonymous_headers(&self.device, &self.locale, &self.extra_locales, session);
        self.http.call(endpoint, &request(headers))
    }

    fn session(&self) -> Result<Session> {
        let mint = || checkin::mint(self.http.as_ref(), &self.device, &self.locale);
        self.sessions.get(wire::now_ms, mint)
    }
}

/// The seam unit tests replace; [`Http`] is the only real implementation.
trait Transport: Send + Sync {
    fn send(&self, request: &Request) -> Result<Vec<u8>>;

    /// [`Transport::send`] with an error text that names the endpoint and drops the response
    /// body, which is not ours to vouch for.
    fn call(&self, endpoint: &str, request: &Request) -> Result<Vec<u8>> {
        self.send(request).map_err(|e| match e {
            Error::Unauthorized(_) => Error::Unauthorized(format!("{endpoint}: HTTP 401")),
            Error::NotPurchased(_) => Error::NotPurchased(format!("{endpoint}: HTTP 403")),
            Error::NotFound(_) => Error::NotFound(format!("{endpoint}: HTTP 404")),
            Error::RateLimited(_) => Error::RateLimited(format!("{endpoint}: HTTP 429")),
            Error::Server { code, .. } => Error::Server {
                code,
                message: format!("{endpoint} failed"),
            },
            Error::Network(m) => Error::Network(format!("{endpoint}: {m}")),
            other => other,
        })
    }
}

impl Transport for Http {
    fn send(&self, request: &Request) -> Result<Vec<u8>> {
        Http::send(self, request).map(|response| response.body)
    }
}

fn post(path: &str, content_type: &str, mut headers: wire::Headers, body: Vec<u8>) -> Request {
    headers.push(("content-type".into(), content_type.into()));
    Request {
        url: format!("{BASE_URL}/{path}"),
        query: Vec::new(),
        headers,
        body: Some(body),
    }
}

/// A captive portal can answer 200 with a web page, so any body may fail to decode.
fn decode<M: prost::Message + Default>(endpoint: &str, bytes: &[u8]) -> Result<M> {
    M::decode(bytes).map_err(|e| Error::Parse(format!("{endpoint}: {e}")))
}

#[cfg(test)]
mod tests;
