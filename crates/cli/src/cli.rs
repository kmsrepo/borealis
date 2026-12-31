// SPDX-License-Identifier: GPL-3.0-or-later
use borealis_core::{check_package, Locale};
use clap::builder::FalseyValueParser;
use clap::{Args, Parser, Subcommand, ValueEnum};
use std::path::PathBuf;

pub const DEFAULT_DOWNLOAD_DIR: &str = "borealis-downloads";

const EXIT_CODES: &str = "\
Exit codes:
  0  success
  1  the request failed (network, not found, adb, failed check, refused install, ...)
  2  wrong usage or invalid input

With --json, stdout holds exactly one JSON document, also on failure:
  {\"error\":{\"code\":\"not_found\",\"message\":\"...\",\"retryable\":false}}
Progress and diagnostics go to stderr.";

/// Search, inspect and download free Android apps from Google Play without an account.
#[derive(Debug, Parser)]
#[command(name = "borealis", version, after_help = EXIT_CODES)]
pub struct Cli {
    #[command(flatten)]
    pub global: Global,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Args)]
pub struct Global {
    /// Print compact JSON on stdout
    #[arg(long, global = true, env = "BOREALIS_JSON", value_parser = FalseyValueParser::new())]
    pub json: bool,
    /// Language and country of the listings
    #[arg(long, global = true, env = "BOREALIS_LOCALE", default_value = "en-US", value_parser = locale)]
    pub locale: Locale,
    /// Comma-separated extra locales whose language splits are delivered too
    #[arg(long, global = true, env = "BOREALIS_EXTRA_LOCALES", value_delimiter = ',', value_parser = locale)]
    pub extra_locales: Vec<Locale>,
    /// Device profile id (see `borealis profiles`) or path to a .properties file
    #[arg(long, global = true, env = "BOREALIS_DEVICE", default_value = borealis_native::DEFAULT_DEVICE)]
    pub device: String,
    /// Session cache [default: $XDG_CACHE_HOME/borealis or ~/.cache/borealis]
    #[arg(long, global = true, env = "BOREALIS_CACHE_DIR", value_name = "DIR")]
    pub cache_dir: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Search Play for apps
    Search {
        #[arg(required = true, num_args = 1..)]
        query: Vec<String>,
        /// Highest number of results
        #[arg(short = 'n', long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..=250))]
        limit: u32,
        /// Continue from the `next` value of an earlier result of the same query
        #[arg(long)]
        cursor: Option<String>,
    },
    /// Suggest search queries for a prefix
    Suggest {
        #[arg(required = true, num_args = 1..)]
        query: Vec<String>,
    },
    /// Show the details of one or more apps
    Info {
        #[arg(required = true, value_parser = package)]
        packages: Vec<String>,
        /// Do not shorten the description and change log
        #[arg(long)]
        full: bool,
    },
    /// List apps similar to one app
    Similar {
        #[arg(value_parser = package)]
        package: String,
    },
    /// Show a top chart
    Top {
        #[arg(long, value_enum, default_value_t = Chart::Free)]
        chart: Chart,
        /// Category id from `borealis categories`; case-sensitive
        #[arg(long, default_value = crate::ops::DEFAULT_CATEGORY)]
        category: String,
        /// Highest number of results
        #[arg(short = 'n', long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..=i64::from(borealis_web::MAX_TOP)))]
        limit: u32,
    },
    /// List the store categories
    Categories,
    /// Show the data-safety declaration of an app
    Privacy {
        #[arg(value_parser = package)]
        package: String,
    },
    /// List the files Play would deliver, without downloading them
    Files {
        #[arg(value_parser = package)]
        package: String,
        #[arg(long, value_name = "CODE")]
        version_code: Option<u64>,
        /// Also print the signed download URLs; they are temporary, treat them as secrets
        #[arg(long)]
        urls: bool,
    },
    /// Download and verify the APKs of one or more free apps
    Download {
        #[arg(required = true, value_parser = package)]
        packages: Vec<String>,
        /// Files land in DIR/<package>/<version code>/
        #[arg(short, long, value_name = "DIR", env = "BOREALIS_DOWNLOAD_DIR", default_value = DEFAULT_DOWNLOAD_DIR)]
        output: PathBuf,
        /// Version to fetch; only valid with a single package
        #[arg(long, value_name = "CODE")]
        version_code: Option<u64>,
        /// Files fetched at the same time
        #[arg(long, default_value_t = 4, value_parser = clap::value_parser!(u8).range(1..=16))]
        parallel: u8,
    },
    /// Compare the apps installed on an adb device with Play
    ///
    /// This sends the package names of the installed apps to Google Play.
    Updates {
        /// adb serial; needed when several devices are connected
        #[arg(long)]
        serial: Option<String>,
        /// Include system apps
        #[arg(long)]
        system: bool,
    },
    /// List the devices adb can see
    Devices,
    /// List the built-in device profiles
    Profiles,
    /// Download an app and install it on an adb device
    Install {
        #[arg(value_parser = package)]
        package: String,
        /// adb serial; needed when several devices are connected
        #[arg(long)]
        serial: Option<String>,
        #[arg(long, value_name = "CODE")]
        version_code: Option<u64>,
        /// Do not ask for confirmation
        #[arg(short, long)]
        yes: bool,
        /// Where the APKs are kept
        #[arg(short, long, value_name = "DIR", env = "BOREALIS_DOWNLOAD_DIR", default_value = DEFAULT_DOWNLOAD_DIR)]
        output: PathBuf,
    },
    /// Serve the same functions to AI agents over MCP (stdio)
    Mcp {
        /// Download root; tools cannot write anywhere else
        #[arg(long, value_name = "DIR", env = "BOREALIS_DOWNLOAD_DIR", default_value = DEFAULT_DOWNLOAD_DIR)]
        download_dir: PathBuf,
        /// Offer the tools that read from adb devices
        #[arg(long)]
        allow_adb: bool,
        /// Also offer install_app, which changes the connected device
        #[arg(long, requires = "allow_adb")]
        allow_install: bool,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Chart {
    #[value(name = "top-free", alias = "top_free")]
    Free,
    #[value(name = "top-grossing", alias = "top_grossing")]
    Grossing,
    #[value(name = "top-paid", alias = "top_paid")]
    Paid,
}

impl Chart {
    pub fn id(self) -> &'static str {
        match self {
            Chart::Free => "top_free",
            Chart::Grossing => "top_grossing",
            Chart::Paid => "top_paid",
        }
    }
}

fn package(s: &str) -> Result<String, String> {
    check_package(s)
        .map(str::to_owned)
        .map_err(|e| e.to_string())
}

fn locale(s: &str) -> Result<Locale, String> {
    Locale::parse(s).map_err(|e| e.to_string())
}
