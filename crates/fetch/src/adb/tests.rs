// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use std::fs;
use std::sync::MutexGuard;
use tempfile::TempDir;

/// An executable that is still open for writing cannot be run, and a process forked by another
/// test at the wrong moment holds it open. So the fakes are used one at a time.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

struct Fake {
    adb: Adb,
    dir: TempDir,
    _guard: MutexGuard<'static, ()>,
}

impl Fake {
    /// `script` is the body of a `case "$*" in ... esac`.
    fn new(script: &str) -> Self {
        let guard = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("adb");
        let log = dir.path().join("log");
        let text = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\ncase \"$*\" in\n{script}\nesac\n",
            log.display()
        );
        fs::write(&program, text).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        Self {
            adb: Adb {
                program,
                timeout: Duration::from_secs(10),
            },
            dir,
            _guard: guard,
        }
    }
    fn calls(&self) -> Vec<String> {
        let log = fs::read_to_string(self.dir.path().join("log")).unwrap_or_default();
        log.lines().map(Into::into).collect()
    }
    fn apk(&self, name: &str) -> PathBuf {
        let path = self.dir.path().join(name);
        fs::write(&path, "PK").unwrap();
        path
    }
}

fn props(serial: &str) -> String {
    format!(
        "printf '[ro.serialno]: [{serial}]\\n[ro.build.version.sdk]: [36]\\n\
         [ro.product.model]: [Phone X]\\n[ro.product.cpu.abilist]: [arm64-v8a,armeabi-v7a]\\n'"
    )
}

fn two_entries(first: &str, second: &str) -> String {
    format!(
        "'devices -l') printf 'List of devices attached\\n\
         emulator-5554 device model:X transport_id:3\\n\
         localhost:5555 device model:X transport_id:2\\n' ;;\n\
         '-s emulator-5554 shell getprop') {} ;;\n\
         '-s localhost:5555 shell getprop') {} ;;\n",
        props(first),
        props(second)
    )
}

const PACKAGES: &str =
    "*'shell pm list packages'*) echo 'package:org.example.app versionCode:42' ;;";

#[test]
fn device_list() {
    let text = "* daemon not running; starting now at tcp:5037\n\
        List of devices attached\n\
        emulator-5554          device product:avr_g model:motorola_edge_70_max device:avr\n\
        ABC123                 unauthorized usb:1-1 transport_id:4\n\
        XYZ                    no permissions (user not in plugdev group); see [http://x]\n\
        adb-AB12-x (2)._adb-tls-connect._tcp device model:Pixel_9 transport_id:7\n\
        -s                     device\n\
        \n";
    let entry = |serial: &str, state: &str, model: &str| Entry {
        serial: serial.into(),
        state: state.into(),
        model: model.into(),
    };
    let expected = [
        entry("emulator-5554", "device", "motorola edge 70 max"),
        entry("ABC123", "unauthorized", ""),
        entry("XYZ", "no permissions", ""),
        entry("adb-AB12-x (2)._adb-tls-connect._tcp", "device", "Pixel 9"),
    ];
    assert_eq!(parse_devices(text), expected);
}

#[test]
fn package_list() {
    let text = "package:b.two versionCode:7\r\npackage:a.one versionCode:5000000000 uid:1\n\
        package:android versionCode:36\npackage:c.lib versionCode:1,3\npackage:bad;rm versionCode:1\n\
        package:no.version\nWARNING: something\n";
    let apps: Vec<_> = parse_packages(text)
        .into_iter()
        .map(|a| (a.package, a.version_code))
        .collect();
    let expected = [("a.one", 5_000_000_000), ("b.two", 7), ("c.lib", 3)];
    assert_eq!(apps, expected.map(|(p, v)| (p.to_string(), v)));
}

#[test]
fn hardware_ids() {
    let id = |pairs: &[(&str, &str)]| {
        let props = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        hardware_id(&props).map(|(serial, _)| serial)
    };
    assert_eq!(id(&[("ro.serialno", "ZY1")]).as_deref(), Some("ZY1"));
    assert_eq!(
        id(&[("ro.serialno", ""), ("ro.boot.serialno", "ZY1")]).as_deref(),
        Some("ZY1")
    );
    for shared in ["", "unknown", "0123456789ABCDEF", "EMULATOR35X4X9X0"] {
        assert_eq!(id(&[("ro.serialno", shared)]), None, "{shared:?}");
    }
}

#[test]
fn serials() {
    for ok in [
        "emulator-5554",
        "localhost:5555",
        "ZY22",
        "[fe80::1%wlan0]:5555",
    ] {
        assert!(check_serial(ok).is_ok(), "{ok:?}");
    }
    for bad in ["", "-d", "a;reboot", "a\nb", "$(id)", "a/b", " a"] {
        assert!(
            matches!(check_serial(bad), Err(Error::InvalidInput(_))),
            "{bad:?}"
        );
    }
}

#[test]
fn failure_messages() {
    let explain = |text: &str| explain_failure(text).unwrap();
    for (code, expected) in [
        ("INSTALL_FAILED_VERSION_DOWNGRADE", "never downgrades"),
        ("INSTALL_FAILED_UPDATE_INCOMPATIBLE", "different key"),
        (
            "INSTALL_PARSE_FAILED_INCONSISTENT_CERTIFICATES",
            "different key",
        ),
        ("INSTALL_FAILED_MISSING_SPLIT", "split apks"),
        ("INSTALL_FAILED_NO_MATCHING_ABIS", "ABI"),
        ("INSTALL_FAILED_INSUFFICIENT_STORAGE", "free storage"),
        ("INSTALL_FAILED_OLDER_SDK", "newer Android"),
        ("INSTALL_FAILED_SOMETHING_NEW", "refused"),
    ] {
        let text = format!("adb: failed to install INSTALL_x.apk: Failure [{code}: why (1 < 2)]\n");
        let message = explain(&text);
        assert!(message.contains(expected), "{message}");
        assert!(
            message.ends_with(&format!("[{code}: why (1 < 2)]")),
            "{message}"
        );
    }
    assert!(explain("Failure [INSTALL_FAILED_ABORTED]").ends_with("[INSTALL_FAILED_ABORTED]"));
    assert_eq!(explain_failure("error: device 'x' not found"), None);
}

#[test]
fn devices_are_described() {
    let fake = Fake::new(&two_entries("ZY1", "ZY1"));
    let devices = fake.adb.devices().unwrap();
    assert_eq!(devices.len(), 2);
    assert_eq!((devices[0].model.as_str(), devices[0].sdk), ("Phone X", 36));
    assert_eq!(devices[1].abis, ["arm64-v8a", "armeabi-v7a"]);
}

#[test]
fn one_phone_listed_twice_is_one_device() {
    let fake = Fake::new(&(two_entries("ZY1", "ZY1") + PACKAGES));
    let apps = fake.adb.installed(None, false).unwrap();
    assert_eq!(
        (apps[0].package.as_str(), apps[0].version_code),
        ("org.example.app", 42)
    );
    let last = fake.calls().pop().unwrap();
    assert_eq!(
        last,
        "-s emulator-5554 shell pm list packages --show-versioncode -3"
    );
}

#[test]
fn ambiguous_devices_are_refused() {
    for (first, second) in [("ZY1", "ZY2"), ("EMULATOR35X", "EMULATOR35X"), ("", "")] {
        let fake = Fake::new(&(two_entries(first, second) + PACKAGES));
        let e = fake.adb.installed(None, false).unwrap_err().to_string();
        assert!(e.contains("emulator-5554, localhost:5555"), "{e}");
        assert!(!fake.calls().iter().any(|c| c.contains("pm list")));
    }
}

#[test]
fn explicit_serial_and_system_packages() {
    let fake = Fake::new(PACKAGES);
    fake.adb.installed(Some("localhost:5555"), true).unwrap();
    assert_eq!(
        fake.calls(),
        ["-s localhost:5555 shell pm list packages --show-versioncode"]
    );
    assert!(fake.adb.installed(Some("-e"), true).is_err());
    assert_eq!(fake.calls().len(), 1);
}

#[test]
fn no_device() {
    let fake = Fake::new("'devices -l') printf 'List of devices attached\\nAB unauthorized\\n' ;;");
    let e = fake.adb.installed(None, false).unwrap_err().to_string();
    assert!(e.contains("AB is unauthorized"), "{e}");
}

#[test]
fn adb_errors_are_passed_on() {
    let fake = Fake::new("*) echo \"error: device 'AB' not found\" >&2; exit 1 ;;");
    let e = fake.adb.installed(Some("AB"), false).unwrap_err();
    assert!(
        matches!(&e, Error::Adb(m) if m.contains("not found")),
        "{e}"
    );
}

#[test]
fn missing_adb() {
    let adb = Adb {
        program: "/nonexistent/adb".into(),
        timeout: Duration::from_secs(1),
    };
    let e = adb.devices().unwrap_err();
    assert!(
        matches!(&e, Error::Adb(m) if m.contains("platform-tools")),
        "{e}"
    );
    assert!(find_program(Path::new("sh")).is_some_and(|p| p.is_absolute()));
    assert_eq!(find_program(Path::new("no-such-program-here")), None);
}

#[test]
fn unreadable_package_list() {
    let fake = Fake::new("*) echo 'package:org.example.app' ;;");
    let e = fake.adb.installed(Some("AB"), false).unwrap_err();
    assert!(
        matches!(&e, Error::Adb(m) if m.contains("org.example.app")),
        "{e}"
    );
    let fake = {
        drop(fake);
        Fake::new("*) ;;")
    };
    assert!(fake.adb.installed(Some("AB"), false).unwrap().is_empty());
}

#[test]
fn hanging_adb_is_killed() {
    let mut fake = Fake::new("*) exec sleep 20 ;;");
    fake.adb.timeout = Duration::from_millis(300);
    let start = Instant::now();
    let e = fake.adb.devices().unwrap_err();
    assert!(
        matches!(&e, Error::Adb(m) if m.contains("did not finish")),
        "{e}"
    );
    assert!(start.elapsed() < Duration::from_secs(5));
}

#[test]
fn background_process_holding_the_pipe_does_not_block() {
    let fake = Fake::new("*) echo 'AB device'; sleep 6 & ;;");
    let start = Instant::now();
    assert_eq!(fake.adb.list().unwrap().len(), 1);
    assert!(start.elapsed() < Duration::from_secs(5));
}

#[test]
fn install_commands() {
    let fake = Fake::new("*) echo 'Performing Streamed Install'; echo Success ;;");
    let (base, split) = (fake.apk("base.apk"), fake.apk("config.en.apk"));
    let message = fake.adb.install(Some("AB"), &[&base]).unwrap();
    assert!(message.contains("AB"), "{message}");
    fake.adb.install(Some("AB"), &[&base, &split]).unwrap();
    let (base, split) = (base.display(), split.display());
    let expected = [
        format!("-s AB install -r {base}"),
        format!("-s AB install-multiple -r {base} {split}"),
    ];
    assert_eq!(fake.calls(), expected);
}

#[test]
fn install_failures() {
    let fake = Fake::new(
        "*) echo 'Performing Streamed Install'; \
         echo 'adb: failed to install a.apk: Failure [INSTALL_FAILED_VERSION_DOWNGRADE: x]' >&2; \
         exit 1 ;;",
    );
    let e = fake
        .adb
        .install(Some("AB"), &[&fake.apk("a.apk")])
        .unwrap_err();
    assert!(
        matches!(&e, Error::Adb(m) if m.contains("never downgrades")),
        "{e}"
    );
}

#[test]
fn install_rejects_bad_paths_before_running_adb() {
    let fake = Fake::new("*) echo Success ;;");
    let apk = fake.apk("a.apk");
    let link = fake.dir.path().join("link.apk");
    std::os::unix::fs::symlink(&apk, &link).unwrap();
    let folder = fake.dir.path().join("folder.apk");
    fs::create_dir(&folder).unwrap();
    let missing = fake.dir.path().join("missing.apk");
    for bad in [&link, &folder, &missing, &fake.apk("a.obb")] {
        let e = fake.adb.install(Some("AB"), &[&apk, bad]).unwrap_err();
        assert!(matches!(e, Error::InvalidInput(_)), "{e}");
    }
    assert!(fake.adb.install(Some("AB"), &[]).is_err());
    assert!(fake.calls().is_empty());
}

/// Read-only. `cargo test -p borealis-fetch -- --ignored`
#[test]
#[ignore = "needs a connected device"]
fn live_devices() {
    let devices = devices().unwrap();
    assert!(!devices.is_empty());
    for d in devices.iter().filter(|d| d.state == "device") {
        assert!(
            d.sdk > 0 && !d.abis.is_empty() && !d.model.is_empty(),
            "{d:?}"
        );
        println!("{} {} sdk {} {:?}", d.serial, d.model, d.sdk, d.abis);
    }
}

/// Read-only. Prints counts only, as the list of apps is private.
#[test]
#[ignore = "needs a connected device"]
fn live_installed() {
    let user = installed(None, false).unwrap().len();
    let all = installed(None, true).unwrap().len();
    assert!(0 < user && user < all);
    println!("{user} user packages, {all} in total");
}
