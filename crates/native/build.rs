// SPDX-License-Identifier: GPL-3.0-or-later
//! Generates the Play protobuf types; needs `protoc` on PATH (or `PROTOC`).
fn main() -> std::io::Result<()> {
    println!("cargo:rerun-if-changed=proto");
    prost_build::compile_protos(
        &[
            "proto/v1/Checkin.proto",
            "proto/v2/Item.proto",
            "proto/v2/PlayResponse.proto",
            "proto/v2/RequestHeader.proto",
            "proto/v2/FieldMask.proto",
        ],
        &["proto"],
    )
}
