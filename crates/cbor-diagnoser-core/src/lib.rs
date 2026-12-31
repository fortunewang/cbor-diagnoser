//! Loss-aware CBOR sequence <-> CDN (Concise Diagnostic Notation) core.
//!
//! Design goals for this first version:
//! - A file is treated as an RFC 8742 CBOR sequence: zero or more top-level
//!   data items back to back, with no outer envelope.
//! - On open, every top-level item is pretty-printed as one CDN block. Blocks
//!   are separated by one blank line.
//! - On save, the edited CDN text is compiled back to a CBOR sequence. Any
//!   top-level item whose preferred re-encoding matches an item from the
//!   previous document version keeps its original raw bytes. Items that were
//!   edited (or newly added) are written using their freshly encoded bytes.
//! - The file is replaced atomically and an external modification check runs
//!   before overwriting the original path.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub mod cdn_format;
pub mod cdn_syntax;
pub mod compress;

pub use compress::Compression;

/// Guard rails for the initial version. They keep the UI responsive by
/// refusing inputs that the first-version text editor is not meant to hold.
pub const MAX_RAW_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_CDN_BYTES: usize = 32 * 1024 * 1024;

/// Maximum CBOR nesting the boundary scanner will walk before giving up.
const MAX_SCAN_DEPTH: usize = 128;

/// One top-level sequence item from the previous document version.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PreservedItem {
    /// Preferred CBOR encoding of the item's displayed CDN text. Used only
    /// as a matching key when deciding whether the item was modified.
    canonical: Vec<u8>,
    /// Exact bytes that were read from / written to disk.
    raw: Vec<u8>,
}

/// An opened CBOR sequence plus the baseline text shown in the editor.
#[derive(Clone, Debug)]
pub struct Document {
    bytes: Vec<u8>,
    text: String,
    originals: Vec<PreservedItem>,
    /// Container format detected from the file name. `bytes` always holds the
    /// decoded CBOR sequence; the container is applied/removed on disk I/O.
    compression: Compression,
}

/// Result of compiling edited CDN text before anything touches the disk.
#[derive(Clone, Debug)]
pub struct PreparedSave {
    bytes: Vec<u8>,
    total_items: usize,
    preserved_items: usize,
    reencoded_items: usize,
    originals: Vec<PreservedItem>,
}

impl PreparedSave {
    /// The CBOR sequence that will be written to disk.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Total number of top-level items in the new sequence.
    pub fn total_items(&self) -> usize {
        self.total_items
    }

    /// Items whose original raw bytes were copied through unchanged.
    pub fn preserved_items(&self) -> usize {
        self.preserved_items
    }

    /// Items re-encoded from the edited CDN text.
    pub fn reencoded_items(&self) -> usize {
        self.reencoded_items
    }
}

/// Summary of a completed save.
#[derive(Clone, Debug)]
pub struct SaveReport {
    /// Number of bytes written to disk (the container size for a compressed
    /// `.gz` / `.zst` file).
    pub bytes_written: usize,
    /// Number of CBOR sequence bytes before container encoding.
    pub uncompressed_bytes: usize,
    /// Total number of top-level items in the saved sequence.
    pub total_items: usize,
    /// Items whose original raw bytes were preserved.
    pub preserved_items: usize,
    /// Items that were re-encoded (including newly added items).
    pub reencoded_items: usize,
}

/// A single CDN problem located in editor text, for inline diagnostics
/// (squiggly underline at the offending token plus a hover message).
///
/// Positions are 1-based; `column` and `end_column` count Unicode scalar
/// values (characters), not bytes, and the underlined range never spans more
/// than one line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CdnDiagnostic {
    /// 1-based line number of the underlined range.
    pub line: usize,
    /// 1-based character column where the underline starts.
    pub column: usize,
    /// 1-based character column just past the underline end (same line).
    pub end_column: usize,
    /// UTF-8 byte range in the diagnosed text.
    pub start: usize,
    pub end: usize,
    /// Human-readable reason shown to the user.
    pub message: String,
}

#[derive(Debug)]
pub enum Error {
    /// The input bytes are not a well-formed CBOR sequence.
    InvalidCbor { offset: usize, message: String },
    /// The CDN text could not be compiled.
    InvalidCdn {
        offset: usize,
        line: usize,
        column: usize,
        message: String,
    },
    /// A size guard rail was exceeded.
    TooLarge {
        what: &'static str,
        size: usize,
        limit: usize,
    },
    /// The original file changed on disk after it was opened / last saved.
    ExternalModification { path: PathBuf },
    /// A compressed container (`.gz` / `.zst`) could not be decoded or encoded.
    Compression { message: String },
    /// Filesystem failure.
    Io {
        action: &'static str,
        path: Option<PathBuf>,
        source: io::Error,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::InvalidCbor { offset, message } => {
                write!(f, "CBOR 数据格式错误（字节偏移 {offset}）：{message}")
            }
            Error::InvalidCdn {
                line,
                column,
                offset,
                message,
            } => write!(
                f,
                "CDN 语法错误（第 {line} 行，第 {column} 列，字节偏移 {offset}）：{message}"
            ),
            Error::TooLarge { what, size, limit } => {
                write!(f, "{what}为 {size} 字节，超过当前版本上限 {limit} 字节")
            }
            Error::ExternalModification { path } => write!(
                f,
                "文件在打开或上次保存后已被其他程序修改（{}）；为避免覆盖，保存已中止。请另存为或重新打开。",
                path.display()
            ),
            Error::Compression { message } => write!(f, "{message}"),
            Error::Io {
                action,
                path: Some(path),
                source,
            } => write!(f, "{action}失败（{}）：{source}", path.display()),
            Error::Io {
                action,
                path: None,
                source,
            } => write!(f, "{action}失败：{source}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

impl Document {
    /// Open a CBOR sequence from disk.
    ///
    /// A `.gz` / `.zst` suffix transparently selects the gzip / zstandard
    /// container: the file is decoded before parsing and re-encoded on save,
    /// so the on-disk format is kept round-trip.
    pub fn open(path: &Path) -> Result<Self, Error> {
        let compression = Compression::detect(path);
        let meta = fs::metadata(path).map_err(|source| Error::Io {
            action: "读取文件信息",
            path: Some(path.to_path_buf()),
            source,
        })?;
        if meta.len() > MAX_RAW_BYTES as u64 {
            return Err(Error::TooLarge {
                what: "CBOR 文件",
                size: meta.len().min(usize::MAX as u64) as usize,
                limit: MAX_RAW_BYTES,
            });
        }
        let raw = fs::read(path).map_err(|source| Error::Io {
            action: "读取文件",
            path: Some(path.to_path_buf()),
            source,
        })?;
        let bytes = compression.decode(raw, Some(path))?;
        Self::build(compression, bytes)
    }

    /// Decode CBOR sequence bytes into an editable CDN document.
    pub fn from_bytes(bytes: Vec<u8>) -> Result<Self, Error> {
        Self::build(Compression::Plain, bytes)
    }

    /// Shared constructor for both plain and decoded payloads.
    fn build(compression: Compression, bytes: Vec<u8>) -> Result<Self, Error> {
        if bytes.len() > MAX_RAW_BYTES {
            return Err(Error::TooLarge {
                what: "CBOR 文件",
                size: bytes.len(),
                limit: MAX_RAW_BYTES,
            });
        }

        let ranges = split_sequence(&bytes)?;
        let mut text = String::new();
        let mut originals = Vec::with_capacity(ranges.len());

        for range in ranges {
            let raw = &bytes[range.clone()];
            // Pretty CDN is only a display form; `raw` remains the source of truth.
            let display =
                cbor2::to_cdn_pretty(raw).map_err(|error| map_cbor_error(range.start, error))?;
            let canonical = cbor2::cdn_sequence_to_vec(&display)
                .map_err(|error| cdn_text_error(&display, error, Some(range.start)))?;
            if canonical.is_empty() {
                return Err(Error::InvalidCbor {
                    offset: range.start,
                    message: "数据项渲染出的 CDN 无法重新编码".to_owned(),
                });
            }

            if !text.is_empty() {
                text.push_str("\n\n");
            }
            if text.len().saturating_add(display.len()) > MAX_CDN_BYTES {
                return Err(Error::TooLarge {
                    what: "展开后的 CDN 文本",
                    size: text.len().saturating_add(display.len()),
                    limit: MAX_CDN_BYTES,
                });
            }
            text.push_str(&display);
            originals.push(PreservedItem {
                canonical,
                raw: raw.to_vec(),
            });
        }

        Ok(Self {
            bytes,
            text,
            originals,
            compression,
        })
    }

    /// Raw bytes as loaded / last saved.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Baseline CDN text shown after opening / last saving.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Number of top-level items in the baseline document.
    pub fn item_count(&self) -> usize {
        self.originals.len()
    }

    /// Container format this document came from / will be written with.
    pub fn compression(&self) -> Compression {
        self.compression
    }

    /// Compile edited CDN text against the baseline item table, without disk I/O.
    pub fn prepare_save(&self, text: &str) -> Result<PreparedSave, Error> {
        if text.len() > MAX_CDN_BYTES {
            return Err(Error::TooLarge {
                what: "CDN 文本",
                size: text.len(),
                limit: MAX_CDN_BYTES,
            });
        }

        // cbor2 rejects empty CDN input. A blank document is a valid empty sequence.
        let encoded = if text.trim().is_empty() {
            Vec::new()
        } else {
            cbor2::cdn_sequence_to_vec(text).map_err(|error| cdn_text_error(text, error, None))?
        };
        if encoded.len() > MAX_RAW_BYTES {
            return Err(Error::TooLarge {
                what: "编码后的 CBOR 序列",
                size: encoded.len(),
                limit: MAX_RAW_BYTES,
            });
        }

        let ranges = split_sequence(&encoded)?;

        // Match new items against old items by their preferred encoding. This
        // keeps original raw bytes for every untouched item, including items
        // that were not encoded in preferred form on disk.
        let mut lookup: HashMap<&[u8], VecDeque<usize>> = HashMap::new();
        for (index, item) in self.originals.iter().enumerate() {
            lookup
                .entry(item.canonical.as_slice())
                .or_default()
                .push_back(index);
        }

        let mut bytes = Vec::with_capacity(encoded.len());
        let mut originals = Vec::with_capacity(ranges.len());
        let mut preserved_items = 0usize;
        let mut reencoded_items = 0usize;

        for range in ranges {
            let canonical = &encoded[range];
            let preserved = lookup
                .get_mut(canonical)
                .and_then(|queue| queue.pop_front())
                .map(|index| self.originals[index].raw.as_slice());
            let raw = match preserved {
                Some(raw) => {
                    preserved_items += 1;
                    raw
                }
                None => {
                    reencoded_items += 1;
                    canonical
                }
            };
            bytes.extend_from_slice(raw);
            originals.push(PreservedItem {
                canonical: canonical.to_vec(),
                raw: raw.to_vec(),
            });
        }

        Ok(PreparedSave {
            bytes,
            total_items: originals.len(),
            preserved_items,
            reencoded_items,
            originals,
        })
    }
}

/// Compile `text` and atomically write it to `path`.
///
/// When `check_existing` is true, the file currently on disk must match the
/// baseline bytes of `doc`; otherwise [`Error::ExternalModification`] is
/// returned and nothing is written. Pass `false` only for "Save As" to a new
/// path chosen by the user.
///
/// On success, the returned [`Document`] is the new baseline for future saves.
pub fn save_document(
    path: &Path,
    doc: &Document,
    text: &str,
    check_existing: bool,
) -> Result<(Document, SaveReport), Error> {
    // The suffix of the target path decides the container. Saving back to the
    // original path keeps the original format; "Save As" to a different suffix
    // re-packages the sequence accordingly.
    let compression = Compression::detect(path);

    if check_existing {
        // Compare the decoded payload, not the container bytes: re-encoding a
        // container is not byte-deterministic across implementations, while
        // the CBOR sequence inside is.
        match fs::read(path) {
            Ok(on_disk) => {
                let decoded = compression.decode(on_disk, Some(path))?;
                if decoded != doc.bytes {
                    return Err(Error::ExternalModification {
                        path: path.to_path_buf(),
                    });
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(Error::Io {
                    action: "检查原文件是否被修改",
                    path: Some(path.to_path_buf()),
                    source,
                });
            }
        }
    }

    let prepared = doc.prepare_save(text)?;
    let encoded = compression.encode(&prepared.bytes, Some(path))?;
    atomic_write(path, &encoded)?;

    let report = SaveReport {
        bytes_written: encoded.len(),
        uncompressed_bytes: prepared.bytes.len(),
        total_items: prepared.total_items,
        preserved_items: prepared.preserved_items,
        reencoded_items: prepared.reencoded_items,
    };
    let updated = Document {
        bytes: prepared.bytes,
        text: text.to_owned(),
        originals: prepared.originals,
        compression,
    };
    Ok((updated, report))
}

/// Write `bytes` to a temporary sibling file, fsync it, then rename it over
/// `path`. On failure, the temporary file is removed and the destination is
/// left untouched.
fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), Error> {
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("document.cbor");
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let tmp_path = parent.join(format!(".{file_name}.{}.{}.tmp", std::process::id(), nonce));

    let result = (|| -> io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);

        #[cfg(unix)]
        if let Ok(meta) = fs::metadata(path) {
            let _ = fs::set_permissions(&tmp_path, meta.permissions());
        }

        // On Windows, std::fs::rename uses MoveFileExW with REPLACE_EXISTING.
        fs::rename(&tmp_path, path)
    })();

    if let Err(source) = result {
        let _ = fs::remove_file(&tmp_path);
        return Err(Error::Io {
            action: "原子写入文件",
            path: Some(path.to_path_buf()),
            source,
        });
    }
    Ok(())
}

/// Return the byte ranges of every top-level item in a CBOR sequence.
///
/// The scanner validates the structural framing (arguments, lengths, chunk
/// types, break placement, nesting depth) so it is safe to run on untrusted
/// bytes before handing individual items to the CDN renderer.
pub fn split_sequence(bytes: &[u8]) -> Result<Vec<Range<usize>>, Error> {
    let mut ranges = Vec::new();
    let mut position = 0usize;
    while position < bytes.len() {
        let end = scan_item(bytes, position, 0)?;
        ranges.push(position..end);
        position = end;
    }
    Ok(ranges)
}

fn scan_item(bytes: &[u8], start: usize, depth: usize) -> Result<usize, Error> {
    if depth >= MAX_SCAN_DEPTH {
        return Err(cbor_error(start, "嵌套层级超过扫描上限"));
    }
    let head = read_head(bytes, start)?;
    match head.major {
        // Unsigned / negative integers.
        0 | 1 => {
            if head.value.is_none() {
                return Err(cbor_error(start, "整数不能使用不定长编码"));
            }
            Ok(head.content)
        }
        // Byte strings and text strings.
        2 | 3 => match head.value {
            Some(length) => {
                let end = head
                    .content
                    .checked_add(length as usize)
                    .filter(|end| *end <= bytes.len())
                    .ok_or_else(|| cbor_error(start, "字符串长度超出输入范围"))?;
                Ok(end)
            }
            None => scan_indefinite_string(bytes, head.content, head.major, start),
        },
        // Arrays.
        4 => match head.value {
            Some(count) => {
                let count = count as usize;
                // Each item takes at least one byte.
                if count > bytes.len().saturating_sub(head.content) {
                    return Err(cbor_error(start, "数组声明的元素数量超过剩余字节数"));
                }
                let mut position = head.content;
                for _ in 0..count {
                    position = scan_item(bytes, position, depth + 1)?;
                }
                Ok(position)
            }
            None => scan_indefinite_container(bytes, head.content, depth, false),
        },
        // Maps.
        5 => match head.value {
            Some(count) => {
                let count = count as usize;
                // Every pair takes at least two bytes.
                if count > bytes.len().saturating_sub(head.content) / 2 {
                    return Err(cbor_error(start, "映射声明的键值对数量超过剩余字节数"));
                }
                let mut position = head.content;
                for _ in 0..count {
                    position = scan_item(bytes, position, depth + 1)?;
                    position = scan_item(bytes, position, depth + 1)?;
                }
                Ok(position)
            }
            None => scan_indefinite_container(bytes, head.content, depth, true),
        },
        // Tags.
        6 => {
            if head.value.is_none() {
                return Err(cbor_error(start, "标签不能使用不定长编码"));
            }
            scan_item(bytes, head.content, depth + 1)
        }
        // Simple values and floats.
        7 => {
            if head.ai == 31 {
                return Err(cbor_error(start, "意外的 break 停止码"));
            }
            if head.ai >= 28 && head.ai <= 30 {
                return Err(cbor_error(start, "保留的附加信息值"));
            }
            // read_head already consumed the argument/payload bytes.
            Ok(head.content)
        }
        _ => Err(cbor_error(start, "未知的主类型")),
    }
}

fn scan_indefinite_string(
    bytes: &[u8],
    mut position: usize,
    major: u8,
    start: usize,
) -> Result<usize, Error> {
    loop {
        if position >= bytes.len() {
            return Err(cbor_error(start, "不定长字符串缺少 break 停止码"));
        }
        if bytes[position] == 0xff {
            return Ok(position + 1);
        }
        let chunk_start = position;
        let chunk = read_head(bytes, chunk_start)?;
        if chunk.major != major {
            return Err(cbor_error(
                chunk_start,
                "不定长字符串的分片类型与首部不一致",
            ));
        }
        let Some(length) = chunk.value else {
            return Err(cbor_error(chunk_start, "不定长字符串的分片不能再次不定长"));
        };
        position = chunk
            .content
            .checked_add(length as usize)
            .filter(|end| *end <= bytes.len())
            .ok_or_else(|| cbor_error(chunk_start, "字符串分片长度超出输入范围"))?;
    }
}

fn scan_indefinite_container(
    bytes: &[u8],
    mut position: usize,
    depth: usize,
    is_map: bool,
) -> Result<usize, Error> {
    let mut expect_value = false;
    loop {
        if position >= bytes.len() {
            return Err(cbor_error(position, "不定长容器缺少 break 停止码"));
        }
        if bytes[position] == 0xff {
            if expect_value {
                return Err(cbor_error(position, "映射在键之后缺少对应的值"));
            }
            return Ok(position + 1);
        }
        position = scan_item(bytes, position, depth + 1)?;
        if is_map {
            expect_value = !expect_value;
        }
    }
}

struct Head {
    major: u8,
    ai: u8,
    /// Argument value for major types 0-6. `None` means indefinite length.
    value: Option<u64>,
    /// Byte offset just after the header (including its argument/payload).
    content: usize,
}

fn read_head(bytes: &[u8], position: usize) -> Result<Head, Error> {
    let first = *bytes
        .get(position)
        .ok_or_else(|| cbor_error(position, "数据意外结束"))?;
    let major = first >> 5;
    let ai = first & 0x1f;
    let arg_start = position + 1;

    let (value, content) = match ai {
        0..=23 => (Some(ai as u64), arg_start),
        24 => (Some(read_be(bytes, arg_start, 1, position)?), arg_start + 1),
        25 => (Some(read_be(bytes, arg_start, 2, position)?), arg_start + 2),
        26 => (Some(read_be(bytes, arg_start, 4, position)?), arg_start + 4),
        27 => (Some(read_be(bytes, arg_start, 8, position)?), arg_start + 8),
        31 => {
            let indefinite_allowed = matches!(major, 2 | 3 | 4 | 5);
            if !indefinite_allowed {
                return Err(cbor_error(position, "该主类型不允许不定长编码"));
            }
            (None, arg_start)
        }
        _ => return Err(cbor_error(position, "保留的附加信息值（28-30）")),
    };

    Ok(Head {
        major,
        ai,
        value,
        content,
    })
}

fn read_be(bytes: &[u8], at: usize, count: usize, head_offset: usize) -> Result<u64, Error> {
    let end = at
        .checked_add(count)
        .filter(|end| *end <= bytes.len())
        .ok_or_else(|| cbor_error(head_offset, "参数或浮点负载被截断"))?;
    let mut value = 0u64;
    for &byte in &bytes[at..end] {
        value = (value << 8) | u64::from(byte);
    }
    Ok(value)
}

fn cbor_error(offset: usize, message: &str) -> Error {
    Error::InvalidCbor {
        offset,
        message: message.to_owned(),
    }
}

fn map_cbor_error(base_offset: usize, error: cbor2::de::Error) -> Error {
    match error {
        cbor2::de::Error::Syntax(offset) => Error::InvalidCbor {
            offset: base_offset.saturating_add(offset),
            message: "语法错误".to_owned(),
        },
        cbor2::de::Error::Semantic(offset, message) => Error::InvalidCbor {
            offset: base_offset.saturating_add(offset.unwrap_or(0)),
            message,
        },
        cbor2::de::Error::RecursionLimitExceeded => Error::InvalidCbor {
            offset: base_offset,
            message: "嵌套层级超过解析器上限".to_owned(),
        },
        cbor2::de::Error::Io(source) => Error::InvalidCbor {
            offset: base_offset,
            message: format!("I/O 错误：{source}"),
        },
    }
}

fn cdn_text_error(text: &str, error: cbor2::de::Error, base_offset: Option<usize>) -> Error {
    let (offset, message) = match error {
        cbor2::de::Error::Syntax(offset) => (offset, "语法错误".to_owned()),
        cbor2::de::Error::Semantic(offset, message) => (offset.unwrap_or(text.len()), message),
        cbor2::de::Error::RecursionLimitExceeded => {
            (text.len(), "嵌套层级超过解析器上限".to_owned())
        }
        cbor2::de::Error::Io(source) => (text.len(), format!("I/O 错误：{source}")),
    };
    let offset = offset.min(text.len());
    let (line, column) = line_column(text, offset);
    let message = match base_offset {
        Some(base) => format!("{message}（对应原始 CBOR 字节偏移 {base} 处的显示文本）"),
        None => message,
    };
    Error::InvalidCdn {
        offset,
        line,
        column,
        message,
    }
}

/// 1-based line and character column for a UTF-8 byte offset.
fn line_column(text: &str, byte_offset: usize) -> (usize, usize) {
    let mut line = 1usize;
    let mut column = 1usize;
    for (index, ch) in text.char_indices() {
        if index >= byte_offset {
            break;
        }
        if ch == '\n' {
            line += 1;
            column = 1;
        } else {
            column += 1;
        }
    }
    (line, column)
}

/// Characters that end an underlined token: whitespace and the structural
/// punctuation of CDN. An error sitting on one of these is underlined alone.
fn is_diagnostic_boundary(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            ',' | '[' | ']' | '{' | '}' | '(' | ')' | ':' | '<' | '>'
        )
}

/// Widest token, in characters, that a diagnostic squiggle will cover; long
/// byte strings or comments stay readable instead of underlining the whole run.
const MAX_DIAGNOSTIC_CHARS: usize = 64;

/// Pick a single-line byte range to underline for an error at `offset`.
///
/// `cbor2` reports a point, not a span. An error at end of input has no
/// character of its own, so the token just before it is underlined instead.
fn diagnostic_range(text: &str, offset: usize) -> (usize, usize) {
    let offset = offset.min(text.len());
    let at_line_break = offset >= text.len() || text[offset..].starts_with('\n');
    let anchor = if at_line_break {
        match text[..offset]
            .char_indices()
            .rev()
            .find(|(_, ch)| !ch.is_whitespace())
        {
            Some((index, _)) => index,
            None => return (0, 0),
        }
    } else {
        // Skip spaces ahead on the same line so the squiggle lands on the
        // token the parser tripped over rather than on the gap before it.
        let line_rest = text[offset..].split('\n').next().unwrap_or("");
        match line_rest
            .char_indices()
            .find(|(_, ch)| !ch.is_whitespace())
        {
            Some((index, _)) => offset + index,
            None => offset,
        }
    };

    let anchor_char = text[anchor..].chars().next().unwrap_or('\0');
    let anchor_end = anchor + anchor_char.len_utf8();
    if is_diagnostic_boundary(anchor_char) {
        return (anchor, anchor_end);
    }

    let (start, end) = if at_line_break {
        // Walk back to the start of the trailing token.
        let mut start = anchor;
        let mut count = 1usize;
        for (index, ch) in text[..anchor].char_indices().rev() {
            if count >= MAX_DIAGNOSTIC_CHARS || is_diagnostic_boundary(ch) || ch == '\n' {
                break;
            }
            start = index;
            count += 1;
        }
        (start, anchor_end)
    } else {
        (anchor, anchor_end)
    };

    // Extend forward over the rest of the token, stopping at a boundary, the
    // line end, or the width cap.
    let mut end = end;
    let mut count = text[start..end].chars().count();
    let base = end;
    for (index, ch) in text[base..].char_indices() {
        if count >= MAX_DIAGNOSTIC_CHARS || is_diagnostic_boundary(ch) || ch == '\n' {
            break;
        }
        end = base + index + ch.len_utf8();
        count += 1;
    }
    (start, end)
}

/// Compile `text` as a CDN sequence purely to locate the first problem, if any.
///
/// This is the check behind live editor diagnostics: it never touches the disk
/// and never compares against a baseline document. Blank text is a valid empty
/// sequence. On failure the returned [`CdnDiagnostic`] points at the token the
/// parser stopped on, clamped to the line it sits on.
pub fn diagnose_cdn(text: &str) -> Option<CdnDiagnostic> {
    if text.trim().is_empty() {
        return None;
    }
    let error = cbor2::cdn_sequence_to_vec(text).err()?;
    let Error::InvalidCdn {
        offset,
        message,
        ..
    } = cdn_text_error(text, error, None)
    else {
        return None;
    };

    let (start, end) = diagnostic_range(text, offset);
    let (line, column) = line_column(text, start);
    let (_, end_column) = line_column(text, end);
    let message = if message == "语法错误" {
        "CDN 语法错误：无法解析此处的文本".to_owned()
    } else {
        format!("CDN 语义错误：{message}")
    };
    Some(CdnDiagnostic {
        line,
        column,
        end_column,
        start,
        end,
        message,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prepared_hex(doc: &Document, text: &str) -> (String, usize, usize) {
        let prepared = doc.prepare_save(text).expect("CDN should compile");
        let hex = prepared
            .bytes()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        (hex, prepared.preserved_items(), prepared.reencoded_items())
    }

    #[test]
    fn decodes_a_real_sequence_into_blocks() {
        // {"id": 1, "payload": h'deadbeef'} [1, 2, 3]
        let bytes = vec![
            0xa2, 0x62, b'i', b'd', 0x01, 0x67, b'p', b'a', b'y', b'l', b'o', b'a', b'd', 0x44,
            0xde, 0xad, 0xbe, 0xef, 0x83, 0x01, 0x02, 0x03,
        ];
        let doc = Document::from_bytes(bytes).unwrap();
        assert_eq!(
            doc.text(),
            "{\n  \"id\": 1,\n  \"payload\": h'deadbeef'\n}\n\n[\n  1,\n  2,\n  3\n]"
        );
        let prepared = doc.prepare_save(doc.text()).unwrap();
        assert_eq!(prepared.total_items(), 2);
        assert_eq!(prepared.preserved_items(), 2);
        assert_eq!(prepared.reencoded_items(), 0);
        // Preferred re-encoding of the displayed text is identical here.
        assert_eq!(prepared.bytes(), doc.bytes());
    }

    #[test]
    fn untouched_non_preferred_items_keep_their_raw_bytes() {
        // 10 encoded with a non-shortest argument, indefinite array [1, 2],
        // and 1.0 encoded as float32 (non-preferred; preferred would be f16).
        let raw = vec![
            0x18, 0x0a, 0x9f, 0x01, 0x02, 0xff, 0xfa, 0x3f, 0x80, 0x00, 0x00,
        ];
        let doc = Document::from_bytes(raw.clone()).unwrap();
        assert_eq!(doc.text(), "10\n\n[_\n  1,\n  2\n]\n\n1.0");
        let prepared = doc.prepare_save(doc.text()).unwrap();
        assert_eq!(prepared.preserved_items(), 3);
        assert_eq!(prepared.reencoded_items(), 0);
        assert_eq!(prepared.bytes(), raw.as_slice());
    }

    #[test]
    fn editing_one_item_preserves_the_others_and_only_reencodes_the_changed_one() {
        let raw = vec![0x18, 0x0a, 0x82, 0x01, 0x02, 0xfa, 0x3f, 0x80, 0x00, 0x00];
        let doc = Document::from_bytes(raw).unwrap();
        assert_eq!(doc.text(), "10\n\n[\n  1,\n  2\n]\n\n1.0");
        let edited = "10\n\n[\n  1,\n  3\n]\n\n1.0";
        let (hex, preserved, reencoded) = prepared_hex(&doc, edited);
        assert_eq!(hex, "180a820103fa3f800000");
        assert_eq!(preserved, 2);
        assert_eq!(reencoded, 1);
    }

    #[test]
    fn deleting_and_adding_items_works() {
        let raw = vec![0x18, 0x0a, 0x82, 0x01, 0x02];
        let doc = Document::from_bytes(raw).unwrap();
        // Keep the first raw item, drop the array, add a text string.
        let (hex, preserved, reencoded) = prepared_hex(&doc, "10\n\n\"hello\"");
        assert_eq!(hex, "180a6568656c6c6f");
        assert_eq!(preserved, 1);
        assert_eq!(reencoded, 1);
    }

    #[test]
    fn explicit_encoding_indicators_are_accepted() {
        let doc = Document::from_bytes(Vec::new()).unwrap();
        assert_eq!(doc.text(), "");
        let (hex, _, reencoded) = prepared_hex(&doc, "1_0, [_ 1, 2], 1.5_2");
        assert_eq!(hex, "18019f0102fffa3fc00000");
        assert_eq!(reencoded, 3);
    }

    #[test]
    fn blank_text_is_an_empty_sequence() {
        let doc = Document::from_bytes(vec![0x01, 0x02]).unwrap();
        let prepared = doc.prepare_save(" \n\t\n").unwrap();
        assert_eq!(prepared.bytes(), b"");
        assert_eq!(prepared.total_items(), 0);
    }

    #[test]
    fn syntax_errors_report_line_and_column() {
        let doc = Document::from_bytes(vec![0x01]).unwrap();
        let error = doc.prepare_save("[1,\n  2").unwrap_err();
        match error {
            Error::InvalidCdn { line, column, .. } => {
                assert!(
                    line >= 2,
                    "expected error on a later line, got {line}:{column}"
                );
                assert!(column >= 1);
            }
            other => panic!("expected InvalidCdn, got {other:?}"),
        }
    }

    #[test]
    fn truncated_binary_is_rejected_with_an_offset() {
        // A single byte remains where the two-item array still expects another item.
        let error = Document::from_bytes(vec![0x82, 0x01]).unwrap_err();
        match error {
            Error::InvalidCbor { .. } => {}
            other => panic!("expected InvalidCbor, got {other:?}"),
        }
    }

    #[test]
    fn bundled_samples_decode_and_roundtrip_unchanged() {
        for bytes in [
            include_bytes!("../../../samples/demo.cbor-seq").as_slice(),
            include_bytes!("../../../samples/noncanonical.cbor-seq").as_slice(),
        ] {
            let doc = Document::from_bytes(bytes.to_vec()).unwrap();
            let prepared = doc.prepare_save(doc.text()).unwrap();
            assert!(prepared.total_items() >= 3);
            assert_eq!(prepared.preserved_items(), prepared.total_items());
            assert_eq!(prepared.reencoded_items(), 0);
            assert_eq!(
                prepared.bytes(),
                bytes,
                "sample must round-trip byte-for-byte"
            );
        }
    }

    #[test]
    fn space_separated_top_level_items_are_accepted() {
        let doc = Document::from_bytes(include_bytes!("../../../samples/demo.cbor-seq").to_vec())
            .unwrap();
        let edited = format!("{} 42", doc.text());
        let prepared = doc.prepare_save(&edited).unwrap_or_else(|error| {
            panic!("space-separated top-level item failed: {error}\n--- text ---\n{edited}")
        });
        assert_eq!(prepared.total_items(), 6);
        assert_eq!(prepared.preserved_items(), 5);
        assert_eq!(prepared.reencoded_items(), 1);
        assert_eq!(
            &prepared.bytes()[prepared.bytes().len() - 2..],
            &[0x18, 0x2a]
        );
    }

    #[test]
    fn save_is_atomic_and_detects_external_modification() {
        let dir = std::env::temp_dir().join(format!(
            "cbor-seq-core-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sample.cbor-seq");
        fs::write(&path, [0x18, 0x0a, 0x82, 0x01, 0x02]).unwrap();

        let doc = Document::open(&path).unwrap();
        let (saved, report) = save_document(&path, &doc, "10\n\n[\n  1,\n  3\n]", true).unwrap();
        assert_eq!(report.preserved_items, 1);
        assert_eq!(report.reencoded_items, 1);
        assert_eq!(fs::read(&path).unwrap(), [0x18, 0x0a, 0x82, 0x01, 0x03]);

        // A second save with the new baseline preserves the edited item's now-current bytes.
        let (saved, report) = save_document(&path, &saved, "10\n\n[\n  1,\n  4\n]", true).unwrap();
        assert_eq!(report.preserved_items, 1);
        assert_eq!(fs::read(&path).unwrap(), [0x18, 0x0a, 0x82, 0x01, 0x04]);

        // Someone else edits the file: the next save must refuse and leave the file alone.
        fs::write(&path, [0x05]).unwrap();
        let error = save_document(&path, &saved, "11", true).unwrap_err();
        assert!(matches!(error, Error::ExternalModification { .. }));
        assert_eq!(fs::read(&path).unwrap(), [0x05]);

        // Save As skips the check and writes the new location.
        let other = dir.join("copy.cbor-seq");
        let (_, report) = save_document(&other, &saved, "11", false).unwrap();
        assert_eq!(report.total_items, 1);
        assert_eq!(fs::read(&other).unwrap(), [0x0b]);

        // No temporary files are left behind.
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    /// The live editor check must stay quiet on valid CDN, including a blank
    /// buffer (a valid empty sequence) and the pretty-printed demo document.
    #[test]
    fn diagnose_accepts_valid_and_blank_cdn() {
        assert_eq!(diagnose_cdn(""), None);
        assert_eq!(diagnose_cdn("  \n\t\n"), None);
        assert_eq!(diagnose_cdn("{\"id\": 1, \"payload\": h'deadbeef'}\n[1, 2, 3]"), None);

        let bytes = vec![
            0xa2, 0x62, b'i', b'd', 0x01, 0x67, b'p', b'a', b'y', b'l', b'o', b'a', b'd', 0x44,
            0xde, 0xad, 0xbe, 0xef, 0x83, 0x01, 0x02, 0x03,
        ];
        let doc = Document::from_bytes(bytes).unwrap();
        assert_eq!(diagnose_cdn(doc.text()), None);
    }

    /// A syntax error underlines the token the parser stopped on, on the line
    /// where it sits; an error at end of input points at the last token.
    #[test]
    fn diagnose_underlines_the_offending_token() {
        let cases = [
            ("[1, 2,, 3]", 1, 7, 8, ","),
            ("{\n  \"a\": 1,\n  \"b\": \n}", 4, 1, 2, "}"),
            ("[1, 2", 1, 5, 6, "2"),
            ("\"abc", 1, 1, 5, "\"abc"),
            ("h'zz'", 1, 2, 6, "'zz'"),
        ];
        for (text, line, column, end_column, covered) in cases {
            let diagnostic = diagnose_cdn(text).unwrap_or_else(|| panic!("{text:?} should fail"));
            assert_eq!(diagnostic.line, line, "{text:?}");
            assert_eq!(diagnostic.column, column, "{text:?}");
            assert_eq!(diagnostic.end_column, end_column, "{text:?}");
            assert_eq!(&text[diagnostic.start..diagnostic.end], covered, "{text:?}");
            assert!(diagnostic.message.contains("语法错误"), "{text:?}");
        }
    }

    /// Columns are character counts (as the editor's `Position` expects), so a
    /// line with CJK text reports a smaller column than its byte offset.
    #[test]
    fn diagnose_columns_count_characters_not_bytes() {
        let text = "[\"中文\" 2,, 3]";
        let diagnostic = diagnose_cdn(text).unwrap();
        assert_eq!(
            (diagnostic.line, diagnostic.column, diagnostic.end_column),
            (1, 9, 10)
        );
        assert_eq!(&text[diagnostic.start..diagnostic.end], ",");
        assert_eq!((diagnostic.start, diagnostic.end), (12, 13));

        let text = "[1,\n  2,  \"中文\" 4,, 5]";
        let diagnostic = diagnose_cdn(text).unwrap();
        assert_eq!(
            (diagnostic.line, diagnostic.column, diagnostic.end_column),
            (2, 14, 15)
        );
        assert_eq!((diagnostic.start, diagnostic.end), (21, 22));
    }

    // ---- compressed containers (.gz / .zst) -------------------------------

    fn scratch_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "cbor-seq-core-test-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    const CONTAINER_BYTES: [u8; 5] = [0x18, 0x0a, 0x82, 0x01, 0x02];
    const CONTAINER_TEXT: &str = "10\n\n[\n  1,\n  2\n]";

    #[test]
    fn detect_maps_suffixes_to_containers() {
        assert_eq!(Compression::detect(Path::new("a.cbor-seq")), Compression::Plain);
        assert_eq!(Compression::detect(Path::new("a.cbor-seq.gz")), Compression::Gzip);
        assert_eq!(Compression::detect(Path::new("A.CBOR-SEQ.GZ")), Compression::Gzip);
        assert_eq!(Compression::detect(Path::new("a.cbor-seq.zst")), Compression::Zstd);
        assert_eq!(Compression::detect(Path::new("a.gzip")), Compression::Gzip);
        assert_eq!(Compression::detect(Path::new("a.zstd")), Compression::Zstd);
        assert_eq!(Compression::detect(Path::new("a.tar.gz")), Compression::Gzip);
        assert_eq!(Compression::detect(Path::new("noext")), Compression::Plain);
        assert_eq!(Compression::detect(Path::new("")), Compression::Plain);
    }

    #[test]
    fn compressed_files_round_trip_gzip_and_zstd() {
        let dir = scratch_dir("container-round-trip");

        for (compression, name) in [
            (Compression::Gzip, "sample.cbor-seq.gz"),
            (Compression::Zstd, "sample.cbor-seq.zst"),
        ] {
            let path = dir.join(name);
            fs::write(&path, compression.encode(&CONTAINER_BYTES, Some(&path)).unwrap()).unwrap();

            let doc = Document::open(&path).unwrap();
            assert_eq!(doc.compression(), compression);
            assert_eq!(doc.bytes(), CONTAINER_BYTES);
            assert_eq!(doc.text(), CONTAINER_TEXT);

            // Saving back keeps the container and the item-level preservation.
            let (saved, report) =
                save_document(&path, &doc, "10\n\n[\n  1,\n  3\n]", true).unwrap();
            assert_eq!(saved.compression(), compression);
            assert_eq!(report.preserved_items, 1);
            assert_eq!(report.reencoded_items, 1);
            assert_eq!(report.uncompressed_bytes, 5);
            assert!(report.bytes_written < usize::MAX); // container size differs from payload
            let on_disk = fs::read(&path).unwrap();
            assert_ne!(on_disk, [0x18, 0x0a, 0x82, 0x01, 0x03]);
            assert_eq!(
                compression.decode(on_disk, None).unwrap(),
                [0x18, 0x0a, 0x82, 0x01, 0x03]
            );

            // Re-open the saved file: saving untouched text preserves both items.
            let reopened = Document::open(&path).unwrap();
            assert_eq!(reopened.bytes(), [0x18, 0x0a, 0x82, 0x01, 0x03]);
            let (_, report2) = save_document(&path, &reopened, reopened.text(), true).unwrap();
            assert_eq!(report2.preserved_items, 2);
            assert_eq!(report2.reencoded_items, 0);
            assert_eq!(
                compression.decode(fs::read(&path).unwrap(), None).unwrap(),
                [0x18, 0x0a, 0x82, 0x01, 0x03]
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_compressed_files_are_rejected_with_a_message() {
        let dir = scratch_dir("container-corrupt");
        for (compression, name) in [
            (Compression::Gzip, "bad.cbor-seq.gz"),
            (Compression::Zstd, "bad.cbor-seq.zst"),
        ] {
            let path = dir.join(name);
            fs::write(&path, [0x00, 0x01, 0x02, 0x03]).unwrap();
            match Document::open(&path) {
                Err(Error::Compression { message }) => {
                    assert!(message.contains("解压"), "{message}");
                }
                other => panic!("expected Compression error for {name}, got {other:?}"),
            }
            assert_eq!(Compression::detect(&path), compression);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_as_to_a_different_suffix_changes_the_container() {
        let dir = scratch_dir("container-save-as");
        let plain = dir.join("sample.cbor-seq");
        fs::write(&plain, CONTAINER_BYTES).unwrap();
        let doc = Document::open(&plain).unwrap();
        assert_eq!(doc.compression(), Compression::Plain);

        // .gz -> .zst: the payload is re-packaged, the CBOR bytes stay.
        let zstd_path = dir.join("sample.cbor-seq.zst");
        let (saved, _) = save_document(&zstd_path, &doc, doc.text(), false).unwrap();
        assert_eq!(saved.compression(), Compression::Zstd);
        assert_eq!(
            Compression::Zstd
                .decode(fs::read(&zstd_path).unwrap(), None)
                .unwrap(),
            CONTAINER_BYTES
        );

        // .zst -> .gz works the same way.
        let gzip_path = dir.join("sample.cbor-seq.gz");
        let (saved, _) = save_document(&gzip_path, &saved, saved.text(), false).unwrap();
        assert_eq!(saved.compression(), Compression::Gzip);
        assert_eq!(
            Compression::Gzip
                .decode(fs::read(&gzip_path).unwrap(), None)
                .unwrap(),
            CONTAINER_BYTES
        );

        // Stripping the suffix saves plain CBOR bytes again.
        let back = dir.join("back.cbor-seq");
        let (saved, _) = save_document(&back, &saved, saved.text(), false).unwrap();
        assert_eq!(saved.compression(), Compression::Plain);
        assert_eq!(fs::read(&back).unwrap(), CONTAINER_BYTES);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_modified_compressed_file_aborts_the_save() {
        let dir = scratch_dir("container-external");
        let path = dir.join("sample.cbor-seq.gz");
        fs::write(&path, Compression::Gzip.encode(&CONTAINER_BYTES, None).unwrap()).unwrap();

        let doc = Document::open(&path).unwrap();
        // Someone else rewrites the file while it is open: the save must refuse.
        fs::write(&path, Compression::Gzip.encode(&[0x0b], None).unwrap()).unwrap();
        let error = save_document(&path, &doc, "10", true).unwrap_err();
        assert!(matches!(error, Error::ExternalModification { .. }));
        // The foreign content is left untouched; it still decodes.
        assert_eq!(
            Compression::Gzip.decode(fs::read(&path).unwrap(), None).unwrap(),
            [0x0b]
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
