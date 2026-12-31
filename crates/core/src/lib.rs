// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared contract of the borealis workspace. Other crates depend on this and never on each
//! other (only `cli` sees them all). Treat signatures here as frozen.
pub mod error;
pub mod html;
pub mod http;
pub mod model;
pub use error::{Error, Result};
pub use http::{Http, Request, Response};
pub use model::*;
