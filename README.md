# borealis

borealis lets AI agents, scripts and people search, inspect and download free Android apps from
Google Play. No Google account is needed. It is one native binary with two faces:

- a command line, with readable output or JSON
- an MCP server on stdio (`borealis mcp`) for Claude and other agents

## Build and install

You need a current stable Rust toolchain, a C compiler and `protoc` (Debian and Ubuntu: package
`protobuf-compiler`).

```sh
cargo build --release -p borealis-cli
install -Dm755 target/release/borealis ~/.local/bin/borealis
```

The commands and tools that work with a phone also need `adb` on your `PATH`.

## Command line

```sh
borealis search firefox browser -n 5
borealis info org.mozilla.firefox --full
borealis privacy org.mozilla.firefox
borealis similar org.mozilla.firefox
borealis top --chart top-free --category TOOLS
borealis files org.mozilla.firefox               # what would be downloaded, and how large
borealis download org.mozilla.firefox -o apks    # apks/org.mozilla.firefox/<version code>/
borealis devices
borealis updates                                 # installed apps with a newer version on Play
borealis install org.mozilla.firefox             # asks first; --yes skips the question
borealis --json info org.mozilla.firefox | jq '.apps[0].version_name'
```

`borealis help` lists everything, `borealis help <command>` explains one command.

| Global option | Environment variable | Default |
| --- | --- | --- |
| `--json` | `BOREALIS_JSON` | off |
| `--locale` | `BOREALIS_LOCALE` | `en-US` |
| `--extra-locales` | `BOREALIS_EXTRA_LOCALES` | none |
| `--device` | `BOREALIS_DEVICE` | `px_9a` (Google Pixel 9a) |
| `--cache-dir` | `BOREALIS_CACHE_DIR` | `$XDG_CACHE_HOME/borealis` or `~/.cache/borealis` |
| `-o`, `--output`, `--download-dir` | `BOREALIS_DOWNLOAD_DIR` | `borealis-downloads` |

Play picks the APK splits for a device profile. `borealis profiles` lists the built-in ones, and
`--device` also takes the path of a `.properties` file. For `install`, choose a profile that fits
the phone. When the Android version or CPU type does not fit, the command line warns and the MCP
tool refuses. Splits are also chosen for the screen density of the profile, which borealis does not
compare: on a phone with another density, images can look blurred or be missing.

### Output for programs

With `--json`, stdout holds exactly one line of JSON, also when the command fails:

```json
{"error":{"code":"not_found","message":"not found: org.example.app","retryable":false}}
```

Progress, warnings and questions go to stderr. Fields that Play did not supply are left out: a
missing `free`, `min_sdk` or `version_code` means unknown.

| Exit code | Meaning |
| --- | --- |
| 0 | success |
| 1 | the request failed, or part of it did (for example one of several packages was not found) |
| 2 | wrong usage or invalid input |

Error codes: `invalid_input`, `unauthorized`, `not_found`, `not_purchased`, `not_supported`,
`rate_limited`, `server_error`, `network`, `parse`, `integrity`, `adb`, `denied`, `io`.

## MCP server

With Claude Code:

```sh
claude mcp add borealis -- /path/to/borealis mcp --download-dir /path/to/apks
```

With any other client that starts stdio servers:

```json
{
  "mcpServers": {
    "borealis": {
      "command": "/path/to/borealis",
      "args": ["mcp", "--download-dir", "/path/to/apks"]
    }
  }
}
```

Set `--download-dir` to an absolute path. The default, `./borealis-downloads`, depends on the
directory the client starts the server in.

| Tool | What it does | Available |
| --- | --- | --- |
| `search_apps` | search by keywords | always |
| `suggest_queries` | complete or repair a search query | always |
| `get_app_details` | version, size, permissions, description of up to 10 apps | always |
| `get_similar_apps` | alternatives to an app | always |
| `get_top_charts` | top free, grossing and paid apps, by category | always |
| `list_categories` | category ids for the charts | always |
| `get_data_safety` | the developer's data-safety declaration | always |
| `list_app_files` | files and sizes, without downloading | always |
| `download_app` | download and verify an app, into the download root only | always |
| `list_adb_devices` | connected devices | `--allow-adb` |
| `check_updates` | installed apps with a newer version on Play | `--allow-adb` |
| `install_app` | download and install an app on a device | `--allow-adb --allow-install` |

The server speaks MCP 2026-07-28 (stateless) and, after an `initialize` handshake, 2025-11-25,
2025-06-18, 2025-03-26 and 2024-11-05. It writes nothing but protocol messages to stdout.

### Safety

- Tools write only below `--download-dir`. A tool can name a subdirectory there; absolute paths,
  `..` and symlinks are refused.
- Without `--allow-adb` the server never runs `adb`. Installing also needs `--allow-install`,
  because it changes your device. Leave both off unless you want an agent to do that.
- `updates` and `check_updates` send the package names of your installed apps to Google Play.
- Downloads are checked against the hashes Play supplies. The result says which check was possible.
  A verified download is the file Play serves, not proof that the app is harmless.
- App titles, descriptions and change logs are written by third parties. The server tells the
  model to treat them as data and removes invisible characters, but cannot rule out that a text
  tries to mislead the model. Keep a person in the loop for installs.
- Signed download links are temporary credentials. Tools never return them. On the command line
  only `files --urls` prints them.

## Limits

- Free apps only. There is no Google account, so no purchases and no paid apps.
- The interfaces of Google Play used here are not official. They can change, break or be rate
  limited at any time. Wait before you retry after `rate_limited`.
- Results depend on the country in `--locale`, on your network address and on the device profile.
- Apps are delivered for the device profile, not for the connected phone (see `--device` above).
- OBB data files are downloaded but not copied to the device.
- You are responsible for complying with Google Play's terms of service and with the licences of
  the apps you download.

## Licence and attribution

GPL-3.0-or-later, see [LICENSE](LICENSE) and [NOTICE](NOTICE).

borealis is derived from [Aurora Store](https://gitlab.com/AuroraOSS/AuroraStore) 4.8.6 and
[gplayapi](https://gitlab.com/AuroraOSS/gplayapi) 4.0.1, Copyright Aurora OSS. It is a separate
project, not endorsed by Aurora OSS and not affiliated with Google.
