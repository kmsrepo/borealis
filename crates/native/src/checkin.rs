// SPDX-License-Identifier: GPL-3.0-or-later
// Ported from gplayapi (session/CheckinService.kt, AnonymousSessionFactory.kt,
// device/CheckinRequestBuilder.kt, DeviceConfigBuilder.kt), Copyright Aurora OSS.
//! Mints an anonymous session: check the profile in, then upload its configuration.
use crate::device::Profile;
use crate::proto::v1::*;
use crate::session::Session;
use crate::wire::{dfe_headers, now_ms, play_user_agent};
use crate::{decode, post, Transport, PROTOBUF};
use borealis_core::{Error, Locale, Result};
use prost::Message;

/// Both requests carry this `Host`, as Play's client sends it, whatever host they go to.
const HOST: &str = "android.clients.google.com";

pub(crate) fn mint(http: &dyn Transport, device: &Profile, locale: &Locale) -> Result<Session> {
    let request = checkin_request(device, locale, now_ms() / 1000);
    let headers = vec![
        ("app".into(), "com.google.android.gms".into()),
        ("user-agent".into(), play_user_agent(device)),
        ("host".into(), HOST.into()),
    ];
    let checkin = post(
        "checkin",
        "application/x-protobuffer",
        headers,
        request.encode_to_vec(),
    );
    let bytes = http.call("checkin", &checkin).map_err(refused)?;
    let answer: AndroidCheckinResponse = decode("checkin", &bytes)?;
    let gsf_id = answer.android_id();
    if gsf_id == 0 {
        return Err(Error::Parse("checkin: Play assigned no device id".into()));
    }

    // Play picks split APKs by the configuration it stores here. The token it answers with is
    // for signed-in requests only.
    let token = answer.device_checkin_consistency_token();
    let mut headers = dfe_headers(device, locale, gsf_id, token);
    headers.push(("host".into(), HOST.into()));
    let config = UploadDeviceConfigRequest {
        device_configuration: Some(device_config(device)),
    };
    let upload = post(
        "fdfe/uploadDeviceConfig",
        PROTOBUF,
        headers,
        config.encode_to_vec(),
    );
    http.call("uploadDeviceConfig", &upload).map_err(refused)?;

    Ok(Session {
        gsf_id,
        minted_at_ms: now_ms(),
    })
}

/// Play has no fixed status for a device it rejects, so every lasting failure means just that.
fn refused(e: Error) -> Error {
    match e {
        Error::NotPurchased(m) | Error::NotFound(m) => Error::Unauthorized(m),
        Error::Server { code, message } if code < 500 => {
            Error::Unauthorized(format!("{message} (HTTP {code})"))
        }
        other => other,
    }
}

fn checkin_request(device: &Profile, locale: &Locale, now: u64) -> AndroidCheckinRequest {
    let text = |key: &str| Some(device.get(key).to_owned());
    AndroidCheckinRequest {
        id: Some(0),
        checkin: Some(AndroidCheckinProto {
            build: Some(AndroidBuildProto {
                id: text("Build.FINGERPRINT"),
                product: text("Build.HARDWARE"),
                carrier: text("Build.BRAND"),
                radio: text("Build.RADIO"),
                bootloader: text("Build.BOOTLOADER"),
                client: text("Client"),
                timestamp: i64::try_from(now).ok(),
                google_services: Some(device.int("GSF.version")),
                device: text("Build.DEVICE"),
                sdk_version: Some(device.int("Build.VERSION.SDK_INT")),
                model: text("Build.MODEL"),
                manufacturer: text("Build.MANUFACTURER"),
                build_product: text("Build.PRODUCT"),
                ota_installed: Some(device.flag("OtaInstalled")),
            }),
            last_checkin_msec: Some(0),
            cell_operator: text("CellOperator"),
            sim_operator: text("SimOperator"),
            roaming: text("Roaming"),
            user_number: Some(0),
        }),
        locale: Some(locale.underscored()),
        time_zone: text("TimeZone"),
        version: Some(3),
        device_configuration: Some(device_config(device)),
        fragment: Some(0),
    }
}

fn device_config(device: &Profile) -> DeviceConfigurationProto {
    let int = |key: &str| Some(device.int(key));
    let features = device.list("Features");
    DeviceConfigurationProto {
        touch_screen: int("TouchScreen"),
        keyboard: int("Keyboard"),
        navigation: int("Navigation"),
        screen_layout: int("ScreenLayout"),
        has_hard_keyboard: Some(device.flag("HasHardKeyboard")),
        has_five_way_navigation: Some(device.flag("HasFiveWayNavigation")),
        screen_density: int("Screen.Density"),
        gl_es_version: int("GL.Version"),
        system_shared_library: device.list("SharedLibraries"),
        native_platform: device.list("Platforms"),
        screen_width: int("Screen.Width"),
        screen_height: int("Screen.Height"),
        system_supported_locale: device.list("Locales"),
        gl_extension: device.list("GL.Extensions"),
        device_class: Some(0),
        low_ram_device: int("LowRamDevice"),
        total_memory_bytes: Some(
            device
                .get("TotalMemoryBytes")
                .parse()
                .unwrap_or(8_589_935_000),
        ),
        max_num_of_cpu_cores: Some(match device.int("MaxNumOfCPUCores") {
            0 => 8,
            cores => cores,
        }),
        device_feature: features
            .iter()
            .map(|name| DeviceFeature {
                name: Some(name.clone()),
                value: Some(0),
            })
            .collect(),
        system_available_feature: features,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::DEFAULT_DEVICE;

    #[test]
    fn the_checkin_describes_the_profile() {
        let device = Profile::load(DEFAULT_DEVICE).unwrap();
        let request = checkin_request(&device, &Locale::default(), 1_800_000_000);
        assert_eq!(
            (request.id, request.version, request.fragment),
            (Some(0), Some(3), Some(0))
        );
        assert_eq!((request.locale(), request.time_zone()), ("en_US", "UTC-10"));
        let build = request.checkin.unwrap().build.unwrap();
        assert_eq!(build.id(), device.get("Build.FINGERPRINT"));
        assert_eq!(
            (build.product(), build.carrier(), build.sdk_version()),
            ("tegu", "google", 35)
        );
        assert_eq!(
            (build.google_services(), build.timestamp()),
            (251_333_035, 1_800_000_000)
        );

        let config = request.device_configuration.unwrap();
        assert_eq!(
            (config.screen_density(), config.screen_width()),
            (420, 1080)
        );
        assert_eq!(
            (config.max_num_of_cpu_cores(), config.low_ram_device()),
            (8, 0)
        );
        assert_eq!(config.total_memory_bytes(), 8_589_935_000);
        assert_eq!(config.native_platform, ["arm64-v8a"]);
        assert_eq!(
            config.device_feature.len(),
            config.system_available_feature.len()
        );
        assert!(config
            .system_shared_library
            .contains(&"android.test.base".to_owned()));
    }
}
