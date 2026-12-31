// SPDX-License-Identifier: GPL-3.0-or-later
//! The client against a scripted Play: which requests it sends, and when it starts over.
use super::*;
use crate::proto::v1::AndroidCheckinResponse;
use crate::proto::v2::item_response::{item::MetadataWrapper, GenericMetadata, Item};
use crate::proto::v2::{ItemRequest, ItemResponse, StringWrapper};
use prost::Message;
use std::sync::{Arc, Mutex};

type Answer = Box<dyn FnMut(&Request) -> Result<Vec<u8>> + Send>;

/// Checks devices in with ids 1, 2, ... and leaves other requests to `answer`.
struct FakePlay {
    log: Arc<Mutex<Vec<Request>>>,
    checkins: Mutex<u64>,
    answer: Mutex<Answer>,
}

impl Transport for FakePlay {
    fn send(&self, request: &Request) -> Result<Vec<u8>> {
        self.log.lock().unwrap().push(request.clone());
        if request.url.ends_with("/checkin") {
            let mut count = self.checkins.lock().unwrap();
            *count += 1;
            let answer = AndroidCheckinResponse {
                android_id: Some(*count),
                device_checkin_consistency_token: Some("consistency-token".into()),
            };
            return Ok(answer.encode_to_vec());
        }
        if request.url.ends_with("/uploadDeviceConfig") {
            return Ok(Vec::new());
        }
        (self.answer.lock().unwrap())(request)
    }
}

struct Harness {
    client: NativeClient,
    log: Arc<Mutex<Vec<Request>>>,
}

impl Harness {
    fn new(answer: impl FnMut(&Request) -> Result<Vec<u8>> + Send + 'static) -> Self {
        let log = Arc::default();
        let play = FakePlay {
            log: Arc::clone(&log),
            checkins: Mutex::default(),
            answer: Mutex::new(Box::new(answer)),
        };
        let client = NativeClient::with_transport(Box::new(play), options()).unwrap();
        Self { client, log }
    }

    fn endpoints(&self) -> Vec<String> {
        let last = |r: &Request| r.url.rsplit('/').next().unwrap().to_owned();
        self.log.lock().unwrap().iter().map(last).collect()
    }
}

fn options() -> Options {
    Options {
        device: DEFAULT_DEVICE.into(),
        locale: Locale::default(),
        extra_locales: Vec::new(),
        cache_dir: None,
    }
}

fn item(package: &str) -> Item {
    Item {
        metadata: Some(MetadataWrapper {
            package_name: Some(StringWrapper {
                data: package.into(),
            }),
            regional_metadata: None,
            generic_metadata: Some(GenericMetadata::default()),
        }),
    }
}

fn header<'a>(request: &'a Request, name: &str) -> Option<&'a str> {
    request
        .headers
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
}

fn strings<const N: usize>(packages: [&str; N]) -> Vec<String> {
    packages.map(str::to_owned).to_vec()
}

#[test]
fn the_client_can_be_shared_between_threads() {
    fn shared<T: Send + Sync>() {}
    shared::<NativeClient>();
}

#[test]
fn details_mints_once_and_asks_for_all_packages_together() {
    let play = Harness::new(|request| {
        let asked = ItemRequest::decode(&request.body.clone().unwrap()[..]).unwrap();
        assert_eq!(asked.items.len(), 2);
        Ok(ItemResponse {
            item: vec![item("a.b"), item("not.requested")],
        }
        .encode_to_vec())
    });
    for _ in 0..2 {
        let apps = play
            .client
            .details(&strings(["a.b", "c.d", "a.b"]))
            .unwrap();
        assert_eq!(
            apps.iter().map(|a| a.package.as_str()).collect::<Vec<_>>(),
            ["a.b"]
        );
    }
    assert_eq!(
        play.endpoints(),
        ["checkin", "uploadDeviceConfig", "getItems", "getItems"]
    );

    let log = play.log.lock().unwrap();
    for request in &log[..2] {
        assert!(request.url.starts_with("https://play.googleapis.com/"));
        assert_eq!(header(request, "host"), Some("android.clients.google.com"));
        assert!(header(request, "user-agent")
            .unwrap()
            .starts_with("Android-Finsky/"));
        assert_eq!(header(request, "authorization"), None);
    }
    assert_eq!(
        header(&log[0], "content-type"),
        Some("application/x-protobuffer")
    );
    assert_eq!(header(&log[1], "x-dfe-device-id"), Some("1"));
    assert_eq!(
        header(&log[1], "x-dfe-device-checkin-consistency-token"),
        Some("consistency-token")
    );
    let items = &log[2];
    assert_eq!(
        header(items, "content-type"),
        Some("application/x-protobuf")
    );
    assert!(header(items, "user-agent")
        .unwrap()
        .starts_with("Dalvik/2.1.0"));
    assert!(header(items, "x-dfe-item-field-mask").is_some());
    assert_eq!(
        (header(items, "host"), header(items, "authorization")),
        (None, None)
    );
}

#[test]
fn bad_input_sends_nothing() {
    let play = Harness::new(|_| panic!("a request was sent"));
    assert!(play.client.details(&[]).unwrap().is_empty());
    assert!(play.client.details(&strings(["a.b", "../x"])).is_err());
    assert!(play.client.delivery("a.b&vc=1", Some(1)).is_err());
    assert!(play.endpoints().is_empty());

    let evil = Locale {
        language: "en\r\nx: y".into(),
        country: "US".into(),
    };
    for bad in [
        Options {
            device: "nope".into(),
            ..options()
        },
        Options {
            locale: evil.clone(),
            ..options()
        },
        Options {
            extra_locales: vec![evil],
            ..options()
        },
    ] {
        assert!(matches!(
            NativeClient::new(Http::new(), bad),
            Err(Error::InvalidInput(_))
        ));
    }
}

#[test]
fn a_rejected_session_is_replaced_once() {
    let mut calls = 0;
    let play = Harness::new(move |_| {
        calls += 1;
        match calls {
            1 => Err(Error::Unauthorized("secret body".into())),
            _ => Ok(ItemResponse {
                item: vec![item("a.b")],
            }
            .encode_to_vec()),
        }
    });
    assert_eq!(play.client.details(&strings(["a.b"])).unwrap().len(), 1);
    let retried = [
        "checkin",
        "uploadDeviceConfig",
        "getItems",
        "checkin",
        "uploadDeviceConfig",
        "getItems",
    ];
    assert_eq!(play.endpoints(), retried);

    let play = Harness::new(|_| Err(Error::Unauthorized("secret body".into())));
    let error = play.client.details(&strings(["a.b"])).err().unwrap();
    assert!(matches!(error, Error::Unauthorized(_)));
    assert!(!error.to_string().contains("secret"), "{error}");
    assert_eq!(play.endpoints(), retried);
}

#[test]
fn other_failures_keep_the_session() {
    let play = Harness::new(|_| Err(Error::RateLimited("body".into())));
    for _ in 0..2 {
        let error = play.client.details(&strings(["a.b"])).err().unwrap();
        assert_eq!(
            error.to_string(),
            "rate limited by the server: getItems: HTTP 429"
        );
    }
    assert_eq!(
        play.endpoints(),
        ["checkin", "uploadDeviceConfig", "getItems", "getItems"]
    );
}

/// A rejection of the check-in itself is final; only a rejected session is worth a new one.
#[test]
fn a_refused_checkin_is_unauthorized_and_not_repeated() {
    struct Refuse(u16, Arc<Mutex<u32>>);
    impl Transport for Refuse {
        fn send(&self, _: &Request) -> Result<Vec<u8>> {
            *self.1.lock().unwrap() += 1;
            Err(Error::from_status(self.0, "secret body".into()))
        }
    }
    for (status, code) in [
        (400, "unauthorized"),
        (401, "unauthorized"),
        (403, "unauthorized"),
        (429, "rate_limited"),
        (503, "server_error"),
    ] {
        let sent = Arc::default();
        let transport = Refuse(status, Arc::clone(&sent));
        let client = NativeClient::with_transport(Box::new(transport), options()).unwrap();
        let error = client.details(&strings(["a.b"])).err().unwrap();
        assert_eq!(error.code(), code, "{status}");
        assert!(!error.to_string().contains("secret"), "{error}");
        assert_eq!(*sent.lock().unwrap(), 1, "{status}");
    }
}

const MAPS: &[u8] = include_bytes!("../tests/fixtures/getitems-maps.pb");
const MAPS_FILES: &[u8] = include_bytes!("../tests/fixtures/delivery-split.pb");
const MAPS_PACKAGE: &str = "com.google.android.apps.maps";

#[test]
fn delivery_resolves_the_current_version_first() {
    let play = Harness::new(|request| {
        Ok(if request.url.ends_with("/delivery") {
            MAPS_FILES
        } else {
            MAPS
        }
        .to_vec())
    });
    let delivery = play.client.delivery(MAPS_PACKAGE, None).unwrap();
    assert_eq!(
        (delivery.version_code, delivery.files.len()),
        (1_068_797_714, 4)
    );
    play.client.delivery(MAPS_PACKAGE, Some(5)).unwrap();
    assert_eq!(play.endpoints()[2..], ["getItems", "delivery", "delivery"]);

    let log = play.log.lock().unwrap();
    let query = |i: usize| {
        let pairs: Vec<_> = log[i]
            .query
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        pairs.join("&")
    };
    assert_eq!(query(3), format!("doc={MAPS_PACKAGE}&vc=1068797714&ot=1"));
    assert_eq!(query(4), format!("doc={MAPS_PACKAGE}&vc=5&ot=1"));
    assert!(log[3].body.is_none());
    assert_eq!(header(&log[3], "x-dfe-item-field-mask"), None);
    assert!(header(&log[3], "x-ps-rh").is_some());
}

#[test]
fn delivery_of_an_unknown_app_is_not_found() {
    let play = Harness::new(|_| Ok(Vec::new()));
    assert!(matches!(
        play.client.delivery("a.b", None),
        Err(Error::NotFound(_))
    ));
    assert_eq!(play.endpoints().len(), 3, "no delivery request");
}
