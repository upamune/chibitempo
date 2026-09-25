//! Build script: pre-compresses the embedded dashboard (`ui/index.html`) with
//! gzip and derives its entity tag from a hash of its content, so serving it
//! costs no compression or hashing at run time.
//!
//! Outputs (in `OUT_DIR`):
//! * `index.html.gz` — the gzip member (deterministic: no file name, mtime 0);
//! * `index.html.etag` / `index.html.gz.etag` — strong entity tags of the two
//!   representations (quoted): 32 hex digits of a 128-bit FNV-1a hash of the
//!   file, with a `-gzip` suffix for the compressed one (a content coding makes
//!   a different representation, which needs its own strong validator).

use std::io::{Read as _, Write as _};
use std::path::PathBuf;

const SOURCE: &str = "ui/index.html";

fn main() {
    println!("cargo::rerun-if-changed={SOURCE}");
    println!("cargo::rerun-if-changed=build.rs");
    let html = std::fs::read(SOURCE).unwrap_or_else(|e| panic!("read {SOURCE}: {e}"));
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR is set by cargo"));

    let mut enc = flate2::GzBuilder::new().write(Vec::new(), flate2::Compression::best());
    enc.write_all(&html).expect("gzip into memory");
    let gz = enc.finish().expect("gzip into memory");

    // The compressed copy must decode to the file byte for byte.
    let mut back = Vec::with_capacity(html.len());
    flate2::read::GzDecoder::new(&gz[..])
        .read_to_end(&mut back)
        .expect("decode the gzip member");
    assert!(back == html, "gzip round trip changed {SOURCE}");

    std::fs::write(out.join("index.html.gz"), &gz).expect("write index.html.gz");
    let hash = fnv1a_128(&html);
    std::fs::write(out.join("index.html.etag"), format!("\"{hash:032x}\""))
        .expect("write index.html.etag");
    std::fs::write(
        out.join("index.html.gz.etag"),
        format!("\"{hash:032x}-gzip\""),
    )
    .expect("write index.html.gz.etag");
}

/// 128-bit FNV-1a: a stable, dependency-free content fingerprint.
fn fnv1a_128(data: &[u8]) -> u128 {
    const OFFSET: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
    data.iter()
        .fold(OFFSET, |h, &b| (h ^ u128::from(b)).wrapping_mul(PRIME))
}
