//! Compressed container support (`.gz` / `.zst`) around a CBOR sequence.
//!
//! The CBOR sequence itself is always the source of truth; a compressed file
//! is just the same bytes passed through a container codec:
//!
//! - opening: read the container, decode it, then treat the payload as the
//!   CBOR sequence (item-level preservation therefore works unchanged);
//! - saving: compile the CDN text into CBOR bytes as usual, then re-encode
//!   them with the container format detected from the file name suffix.
//!
//! Decoded payloads are capped at [`MAX_RAW_BYTES`] so a malicious archive
//! cannot exhaust memory ("zip bomb" guard).

use std::io::{Read, Write};
use std::path::Path;

use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression as GzipLevel;

use crate::{Error, MAX_RAW_BYTES};

/// Container formats the document layer understands, detected from the file
/// name suffix (`.gz` / `.gzip`, `.zst` / `.zstd`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Compression {
    /// Raw CBOR sequence bytes, no container.
    #[default]
    Plain,
    /// gzip container (RFC 1952).
    Gzip,
    /// Zstandard container (zstd frame format).
    Zstd,
}

impl Compression {
    /// Detect the container format from a file name suffix.
    pub fn detect(path: &Path) -> Self {
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            return Self::Plain;
        };
        let name = name.to_ascii_lowercase();
        if name.ends_with(".gz") || name.ends_with(".gzip") {
            Self::Gzip
        } else if name.ends_with(".zst") || name.ends_with(".zstd") {
            Self::Zstd
        } else {
            Self::Plain
        }
    }

    /// Canonical suffix used by file dialog filters and suggestions.
    pub fn suffix(self) -> &'static str {
        match self {
            Self::Plain => "",
            Self::Gzip => ".gz",
            Self::Zstd => ".zst",
        }
    }

    /// Short human-readable label shown in the header and status bar.
    pub fn label(self) -> &'static str {
        match self {
            Self::Plain => "无压缩",
            Self::Gzip => "Gzip",
            Self::Zstd => "Zstandard",
        }
    }

    /// Decode a container payload into CBOR sequence bytes.
    ///
    /// `path` is only used for error messages.
    pub(crate) fn decode(&self, bytes: Vec<u8>, path: Option<&Path>) -> Result<Vec<u8>, Error> {
        let limit = (MAX_RAW_BYTES + 1) as u64;
        let out = match self {
            Self::Plain => bytes,
            Self::Gzip => {
                let mut decoder = GzDecoder::new(&bytes[..]).take(limit);
                let mut out = Vec::new();
                if let Err(source) = decoder.read_to_end(&mut out) {
                    return Err(compression_error("Gzip 解压", path, &source));
                }
                out
            }
            Self::Zstd => {
                let mut decoder =
                    match zstd::stream::read::Decoder::new(&bytes[..]) {
                        Ok(decoder) => decoder.take(limit),
                        Err(source) => return Err(compression_error("Zstandard 解压", path, &source)),
                    };
                let mut out = Vec::new();
                if let Err(source) = decoder.read_to_end(&mut out) {
                    return Err(compression_error("Zstandard 解压", path, &source));
                }
                out
            }
        };
        if out.len() > MAX_RAW_BYTES {
            return Err(Error::TooLarge {
                what: "解压后的 CBOR 数据",
                size: out.len(),
                limit: MAX_RAW_BYTES,
            });
        }
        Ok(out)
    }

    /// Encode CBOR sequence bytes into the container format.
    pub(crate) fn encode(&self, bytes: &[u8], path: Option<&Path>) -> Result<Vec<u8>, Error> {
        match self {
            Self::Plain => Ok(bytes.to_vec()),
            Self::Gzip => {
                // Level 6 matches the common `gzip -6` default.
                let mut encoder =
                    GzEncoder::new(Vec::new(), GzipLevel::new(6));
                if let Err(source) = encoder.write_all(bytes) {
                    return Err(compression_error("Gzip 压缩", path, &source));
                }
                encoder
                    .finish()
                    .map_err(|source| compression_error("Gzip 压缩", path, &source))
            }
            Self::Zstd => {
                // Level 0 selects libzstd's default (3).
                zstd::encode_all(bytes, 0)
                    .map_err(|source| compression_error("Zstandard 压缩", path, &source))
            }
        }
    }
}

fn compression_error(action: &str, path: Option<&Path>, source: &dyn std::fmt::Display) -> Error {
    let message = match path {
        Some(path) => format!("{action}失败（{}）：{source}", path.display()),
        None => format!("{action}失败：{source}"),
    };
    Error::Compression { message }
}
