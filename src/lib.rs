#[cfg(feature = "extension-module")]
use pyo3::prelude::*;
mod cli;
#[cfg(internal)]
mod wake;
use serde::de::{DeserializeSeed, Deserializer, IgnoredAny, MapAccess, Visitor};
use serde::Deserialize;
use serde_json::{json, Value};
use std::borrow::Cow;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

pub const SCAN_CAP: u64 = 64 * 1024 * 1024;
pub const DEFAULT_MAX_BYTES: usize = 64 * 1024 * 1024;
pub const RECORD_CAP: usize = 256 * 1024;
pub(crate) const CHUNK: usize = 64 * 1024;

/// How Python-facing row decoding treats invalid UTF-8 (`errors=` in the Python API).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decode {
    /// Fail the whole read (default, Python `errors="strict"`).
    Strict,
    /// Replace each maximal invalid subpart with U+FFFD (Python `errors="replace"`).
    Replace,
    /// Drop invalid bytes (Python `errors="ignore"`).
    Ignore,
}

impl Decode {
    pub fn parse(name: &str) -> Option<Decode> {
        match name {
            "strict" => Some(Decode::Strict),
            "replace" => Some(Decode::Replace),
            "ignore" => Some(Decode::Ignore),
            _ => None,
        }
    }
}

/// Byte ranges of the non-empty rows between newlines, in file order.
///
/// Same selection as `bytes.split(|b| *b == b'\n').filter(|l| !l.is_empty())`,
/// computed with memchr instead of a per-byte loop: `(start, end)` pairs into
/// `bytes`. A trailing run without `\n` is returned as a row, exactly like split.
fn row_ranges(bytes: &[u8]) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut start = 0usize;
    for idx in memchr::memchr_iter(b'\n', bytes) {
        if idx > start {
            ranges.push((start, idx));
        }
        start = idx + 1;
    }
    if start < bytes.len() {
        ranges.push((start, bytes.len()));
    }
    ranges
}

/// Split a window on `\n`, drop empty lines and decode each row.
pub fn decode_rows(bytes: &[u8], mode: Decode) -> Result<Vec<String>, String> {
    row_ranges(bytes)
        .into_iter()
        .map(|(start, end)| decode_row(&bytes[start..end], mode))
        .collect()
}

/// Split a window on `\n`, drop empty lines and return each row's raw bytes.
///
/// The bytes are exactly what the file holds between newlines: no UTF-8 decode,
/// so invalid bytes pass through unchanged (the Python `raw=True` path).
pub fn row_bytes(bytes: &[u8]) -> Vec<&[u8]> {
    row_ranges(bytes).into_iter().map(|(start, end)| &bytes[start..end]).collect()
}

/// Decode one row. `Err` only in `Strict` mode, carrying the standard UTF-8 error text.
pub fn decode_row(line: &[u8], mode: Decode) -> Result<String, String> {
    match mode {
        Decode::Strict => std::str::from_utf8(line)
            .map(str::to_owned)
            .map_err(|e| e.to_string()),
        Decode::Replace => Ok(String::from_utf8_lossy(line).into_owned()),
        Decode::Ignore => {
            let mut out = String::with_capacity(line.len());
            for chunk in line.utf8_chunks() {
                out.push_str(chunk.valid());
            }
            Ok(out)
        }
    }
}

pub fn run_cli(args: Vec<String>) -> Result<(), String> {
    cli::run(args)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TailWindow {
    pub bytes: Vec<u8>,
    /// The byte offset of the first returned row; equal to `end_offset` when no rows.
    pub start_offset: u64,
    pub end_offset: u64,
    pub skipped_oversized: usize,
    pub ceiling_reached: bool,
    pub trailing_oversized: bool,
}

/// Read a bounded suffix using `DEFAULT_MAX_BYTES`, dropping a partial first byte-window row and any incomplete final row.
pub fn read_tail(
    path: &Path,
    lines: Option<usize>,
    byte_window: Option<u64>,
    keep_partial_first: bool,
) -> std::io::Result<TailWindow> {
    read_tail_bounded(path, lines, byte_window, keep_partial_first, DEFAULT_MAX_BYTES, None)
}

/// Plan the single positioned read that fetches a byte window (plus, when
/// needed, the one boundary probe byte before it).
#[derive(Debug, Clone, Copy)]
struct ByteWindowPlan {
    /// Requested window start (before any partial-first-row trim).
    start: u64,
    /// 1 when the read includes the byte before `start` for the boundary check.
    probe: u64,
    read_offset: u64,
    read_len: u64,
    window_capped: bool,
    bytes: u64,
    cap: u64,
}

fn plan_byte_window(size: u64, bytes: u64, cap: u64, keep_partial_first: bool) -> ByteWindowPlan {
    let effective_bytes = bytes.min(cap);
    let window_capped = bytes > cap && size > cap;
    let start = size.saturating_sub(effective_bytes);
    // The boundary probe is pointless when the partial first row is kept.
    let probe = u64::from(start > 0 && !keep_partial_first);
    let read_offset = start - probe;
    let read_len = (effective_bytes + probe).min(size - read_offset);
    ByteWindowPlan {
        start,
        probe,
        read_offset,
        read_len,
        window_capped,
        bytes,
        cap,
    }
}

/// Where the complete rows live inside a byte-window read whose first byte is
/// the plan's probe (when present).
enum ByteWindowRows {
    /// One record larger than the cap spans the window; the cursor resumes at
    /// the end of the window bytes actually read.
    Oversized { resume: u64 },
    Rows {
        front: usize,
        complete: usize,
        start: u64,
        skipped_oversized: usize,
    },
}

fn byte_window_rows(
    data: &[u8],
    plan: &ByteWindowPlan,
    keep_partial_first: bool,
) -> ByteWindowRows {
    let front0 = (plan.probe as usize).min(data.len());
    let window_read = data.len() as u64 - front0 as u64;
    let had_newline = memchr::memchr(b'\n', &data[front0..]).is_some();
    let starts_on_boundary = plan.start == 0 || data.first() == Some(&b'\n');
    let mut start = plan.start;
    if !had_newline && start > 0 && plan.bytes >= plan.cap {
        return ByteWindowRows::Oversized {
            resume: start + window_read,
        };
    }
    let mut front = front0;
    if start > 0 && !keep_partial_first && !starts_on_boundary {
        match memchr::memchr(b'\n', &data[front..]) {
            Some(nl) => {
                front += nl + 1;
                start += (nl + 1) as u64;
            }
            None => {
                start += window_read;
                front = data.len();
            }
        }
    }
    let complete = memchr::memrchr(b'\n', &data[front..]).map_or(0, |i| i + 1);
    // This flag survives only in the defensive case where the trim above ran
    // and yet reported a newline: kept so the answer stays decision-for-decision
    // identical to a raw read.
    let skipped_oversized = usize::from(
        plan.window_capped && had_newline && front >= data.len() && !keep_partial_first,
    );
    ByteWindowRows::Rows {
        front,
        complete,
        start,
        skipped_oversized,
    }
}

/// Read a suffix bounded by `max_bytes`, dropping a partial first row and any incomplete final row.
///
/// Records larger than `max_bytes` are skipped instead of growing an unbounded buffer.
/// `end` treats the file as if it ended at that byte offset (a snapshot bound): the final row
/// must end with `\n` at `end - 1`, otherwise it is dropped like today's trailing partial row.
/// `end` beyond the file size is an `InvalidInput` error; `end = 0` reads no rows.
pub fn read_tail_bounded(
    path: &Path,
    lines: Option<usize>,
    byte_window: Option<u64>,
    keep_partial_first: bool,
    max_bytes: usize,
    end: Option<u64>,
) -> std::io::Result<TailWindow> {
    if max_bytes == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "max_bytes must be greater than 0",
        ));
    }
    let cap = max_bytes as u64;
    let mut file = File::open(path)?;
    let file_size = file.metadata()?.len();
    let size = match end {
        Some(bound) if bound > file_size => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("end ({bound}) is beyond the file size ({file_size})"),
            ));
        }
        Some(bound) => bound,
        None => file_size,
    };
    if size == 0 {
        return Ok(TailWindow {
            bytes: Vec::new(),
            start_offset: 0,
            end_offset: 0,
            skipped_oversized: 0,
            ceiling_reached: false,
            trailing_oversized: false,
        });
    }

    if let Some(bytes) = byte_window {
        let plan = plan_byte_window(size, bytes, cap, keep_partial_first);
        file.seek(SeekFrom::Start(plan.read_offset))?;
        // One reservation so read_to_end issues a single large read instead of
        // growing the buffer 32 KiB at a time.
        let mut data = Vec::with_capacity(plan.read_len as usize);
        file.by_ref().take(plan.read_len).read_to_end(&mut data)?;
        return Ok(match byte_window_rows(&data, &plan, keep_partial_first) {
            ByteWindowRows::Oversized { resume } => TailWindow {
                bytes: Vec::new(),
                start_offset: resume,
                end_offset: resume,
                skipped_oversized: 1,
                ceiling_reached: true,
                trailing_oversized: true,
            },
            ByteWindowRows::Rows {
                front,
                complete,
                start,
                skipped_oversized,
            } => {
                let end_offset = start + complete as u64;
                // Draining the front keeps the partial first row out with one
                // small memmove instead of a second full-size window copy.
                if front > 0 {
                    data.drain(..front);
                }
                data.truncate(complete);
                TailWindow {
                    bytes: data,
                    start_offset: if complete > 0 { start } else { end_offset },
                    end_offset,
                    skipped_oversized,
                    ceiling_reached: plan.window_capped,
                    trailing_oversized: false,
                }
            }
        });
    }

    let n = lines.unwrap_or(10);
    let mut logical_end = size;
    let mut trailing_start = size;

    file.seek(SeekFrom::Start(size - 1))?;
    let mut last = [0u8; 1];
    file.read_exact(&mut last)?;
    let has_final_newline = last[0] == b'\n';

    if !has_final_newline {
        let min_scan = size.saturating_sub(cap.saturating_add(1));
        let mut scan = size;
        let mut found = None;
        let mut block = [0u8; CHUNK];
        while scan > min_scan && found.is_none() {
            let amount = (scan - min_scan).min(block.len() as u64) as usize;
            scan -= amount as u64;
            file.seek(SeekFrom::Start(scan))?;
            file.read_exact(&mut block[..amount])?;
            if let Some(i) = memchr::memrchr(b'\n', &block[..amount]) {
                found = Some(scan + i as u64);
            }
        }
        match found {
            Some(i) => {
                logical_end = i;
                trailing_start = i + 1;
            }
            None => {
                if min_scan > 0 || size > cap {
                    return Ok(TailWindow {
                        bytes: Vec::new(),
                        start_offset: size,
                        end_offset: size,
                        skipped_oversized: 1,
                        ceiling_reached: true,
                        trailing_oversized: true,
                    });
                }
                logical_end = 0;
                trailing_start = 0;
            }
        }
    }

    if n == 0 || logical_end == 0 {
        return Ok(TailWindow {
            bytes: Vec::new(),
            start_offset: trailing_start,
            end_offset: trailing_start,
            skipped_oversized: 0,
            ceiling_reached: false,
            trailing_oversized: false,
        });
    }

    let complete_end = if has_final_newline {
        size
    } else {
        logical_end + 1
    };
    let min_start = complete_end.saturating_sub(cap);
    let mut pos = logical_end;
    let mut count = 0usize;
    let mut block = [0u8; CHUNK];
    if has_final_newline && pos > 0 {
        pos -= 1;
    }
    let mut start = min_start;
    while pos > min_start && count < n {
        let amount = (pos - min_start).min(block.len() as u64) as usize;
        pos -= amount as u64;
        file.seek(SeekFrom::Start(pos))?;
        file.read_exact(&mut block[..amount])?;
        let newlines: Vec<usize> = memchr::memchr_iter(b'\n', &block[..amount]).collect();
        for &i in newlines.iter().rev() {
            count += 1;
            if count == n {
                start = pos + i as u64 + 1;
                break;
            }
        }
        if count == n {
            break;
        }
    }

    let mut starts_on_boundary = start == 0;
    if start > 0 && count < n {
        file.seek(SeekFrom::Start(start - 1))?;
        let mut previous = [0u8; 1];
        file.read_exact(&mut previous)?;
        starts_on_boundary = previous[0] == b'\n';
    } else if count == n {
        starts_on_boundary = true;
    }

    let read_len = complete_end - start;
    file.seek(SeekFrom::Start(start))?;
    let mut data = Vec::with_capacity(read_len as usize);
    file.by_ref().take(read_len).read_to_end(&mut data)?;

    let mut ceiling_reached = false;
    let mut skipped_oversized = 0usize;
    let mut front = 0usize;
    if count < n && min_start > 0 {
        if !(starts_on_boundary && count + 1 == n) {
            ceiling_reached = true;
        }
        if !starts_on_boundary {
            match memchr::memchr(b'\n', &data) {
                Some(nl) => {
                    front = nl + 1;
                    start += (nl + 1) as u64;
                }
                None => {
                    front = data.len();
                    start += data.len() as u64;
                }
            }
            if front >= data.len() {
                skipped_oversized = 1;
            }
        }
    }

    let complete = memchr::memrchr(b'\n', &data[front..]).map_or(0, |i| i + 1);

    let end_offset = trailing_start.max(start + complete as u64);
    Ok(TailWindow {
        bytes: data[front..front + complete].to_vec(),
        start_offset: if complete > 0 { start } else { end_offset },
        end_offset,
        skipped_oversized,
        ceiling_reached,
        trailing_oversized: false,
    })
}

/// Snapshot identity of a log file: the platform file ID (dev/ino, or its
/// Windows equivalent) plus size and mtime in nanoseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapshotIdentity {
    pub file_id: file_id::FileId,
    pub size: u64,
    pub mtime_ns: i64,
}

impl SnapshotIdentity {
    pub fn stat(path: &Path) -> std::io::Result<SnapshotIdentity> {
        let metadata = std::fs::metadata(path)?;
        Ok(SnapshotIdentity {
            file_id: file_id::get_file_id(path)?,
            size: metadata.len(),
            mtime_ns: system_time_ns(metadata.modified()?),
        })
    }
}

fn system_time_ns(time: std::time::SystemTime) -> i64 {
    match time.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => d.as_nanos().min(i64::MAX as u128) as i64,
        Err(e) => -(e.duration().as_nanos().min(i64::MAX as u128) as i64),
    }
}

/// Result of one bounded forward read from a saved byte offset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardRead {
    /// Complete rows read forward from the offset, oldest first; empty when
    /// `identity_ok` is false.
    pub bytes: Vec<u8>,
    /// Cursor to save for the next call: the byte after the last complete row.
    pub new_offset: u64,
    /// False when the file was replaced, shrank below the offset, or changed
    /// during the read; `bytes` is then empty and `new_offset` is the unchanged
    /// start offset (0 when the file no longer reaches the saved offset).
    pub identity_ok: bool,
    /// The platform file ID differed around the read (replacement or rotation).
    pub rotated: bool,
    /// The file shrank below the saved offset or while it was being read.
    pub truncated: bool,
    /// Size or mtime differed between the snapshots taken around the read.
    pub changed: bool,
    /// File size observed after the read.
    pub size: u64,
    /// File mtime in nanoseconds observed after the read.
    pub mtime_ns: i64,
    /// `max_bytes` cut the read before the end of the file.
    pub ceiling_reached: bool,
    /// A record that cannot complete inside the window was skipped; the cursor
    /// stays before it.
    pub skipped_oversized: usize,
}

/// Snapshot/trim bookkeeping for one forward read, factored out of
/// [`forward_read_result`] so the single-copy blob path can apply the same
/// answers to a caller-owned buffer without materializing a `Vec`.
#[derive(Debug, Clone, Copy)]
struct ForwardAnswer {
    /// Rows (complete, and only complete) occupy `data[row_start..row_start + complete_len]`.
    row_start: usize,
    complete_len: usize,
    new_offset: u64,
    identity_ok: bool,
    rotated: bool,
    truncated: bool,
    changed: bool,
    ceiling_reached: bool,
    skipped_oversized: usize,
}

fn forward_read_answer(
    before: &SnapshotIdentity,
    opened: &SnapshotIdentity,
    after: &SnapshotIdentity,
    start: u64,
    data: &[u8],
    starts_on_boundary: bool,
    max_bytes: usize,
) -> ForwardAnswer {
    let rotated = before.file_id != opened.file_id || opened.file_id != after.file_id;
    let truncated = after.size < start || after.size < before.size;
    let changed = before.size != after.size
        || before.mtime_ns != after.mtime_ns
        || opened.size != before.size
        || opened.mtime_ns != before.mtime_ns;
    let identity_ok = !rotated && !truncated && !changed;

    let capped = data.len() == max_bytes && start + (data.len() as u64) < before.size;
    let mut consumed = 0u64;
    let mut row_start = 0usize;
    if !starts_on_boundary {
        match memchr::memchr(b'\n', data) {
            Some(nl) => {
                consumed = nl as u64 + 1;
                row_start = consumed as usize;
            }
            None => row_start = data.len(),
        }
    }
    let complete_rows = &data[row_start..];
    let complete_len = memchr::memrchr(b'\n', complete_rows).map_or(0, |i| i + 1);
    let trailing = &complete_rows[complete_len..];
    consumed += complete_len as u64;

    let skipped_oversized = if identity_ok {
        usize::from(
            capped && !trailing.is_empty() && memchr::memchr(b'\n', trailing).is_none(),
        )
    } else {
        0
    };
    ForwardAnswer {
        row_start,
        complete_len,
        new_offset: if identity_ok { start + consumed } else { start },
        identity_ok,
        rotated,
        truncated,
        changed,
        ceiling_reached: capped,
        skipped_oversized,
    }
}

/// Combine the snapshots taken around a read with the bytes read into a
/// [`ForwardRead`]. Pure so rotation and truncation answers are testable.
fn forward_read_result(
    before: &SnapshotIdentity,
    opened: &SnapshotIdentity,
    after: &SnapshotIdentity,
    start: u64,
    data: &[u8],
    starts_on_boundary: bool,
    max_bytes: usize,
) -> ForwardRead {
    let answer = forward_read_answer(before, opened, after, start, data, starts_on_boundary, max_bytes);
    let bytes = if answer.identity_ok {
        data[answer.row_start..answer.row_start + answer.complete_len].to_vec()
    } else {
        Vec::new()
    };
    ForwardRead {
        bytes,
        new_offset: answer.new_offset,
        identity_ok: answer.identity_ok,
        rotated: answer.rotated,
        truncated: answer.truncated,
        changed: answer.changed,
        size: after.size,
        mtime_ns: after.mtime_ns,
        ceiling_reached: answer.ceiling_reached,
        skipped_oversized: answer.skipped_oversized,
    }
}

/// Read complete rows forward from a saved byte offset, verifying that the file
/// did not rotate, shrink, or change while it was read.
///
/// `start` is a cursor from a previous call's [`ForwardRead::new_offset`] (0
/// reads from the beginning). At most `max_bytes` are read. A partial first row
/// is dropped when `start` is not at a line boundary, and an unterminated
/// trailing row is held: `new_offset` stops before it and a later call returns
/// it once the writer finishes it. When the dev/ino/size/mtime snapshot taken
/// before and after the read disagrees, or the file shrank below `start`, the
/// answer reports `identity_ok = false` with no rows instead of guessing, and
/// the caller decides whether to rescan from 0. A record that can never
/// complete inside `max_bytes` parks the cursor with `skipped_oversized = 1`;
/// it is reported, never partially returned.
pub fn read_forward(path: &Path, start: u64, max_bytes: usize) -> std::io::Result<ForwardRead> {
    if max_bytes == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "max_bytes must be greater than 0",
        ));
    }
    let before = SnapshotIdentity::stat(path)?;
    if start > before.size {
        // The saved offset no longer exists: only a fresh scan from 0 is safe.
        return Ok(ForwardRead {
            bytes: Vec::new(),
            new_offset: 0,
            identity_ok: false,
            rotated: false,
            truncated: true,
            changed: false,
            size: before.size,
            mtime_ns: before.mtime_ns,
            ceiling_reached: false,
            skipped_oversized: 0,
        });
    }
    let mut file = File::open(path)?;
    let opened = SnapshotIdentity::stat(path)?;
    let probe = u64::from(start > 0);
    let read_offset = start - probe;
    let want = max_bytes.min((before.size - start) as usize);
    // The boundary probe byte (when start > 0) rides in the same read as the
    // window, so the hot path is one seek+read instead of a separate
    // one-byte seek+read ahead of the main read.
    file.seek(SeekFrom::Start(read_offset))?;
    let mut data = Vec::with_capacity(want + probe as usize);
    file.by_ref()
        .take(want as u64 + probe)
        .read_to_end(&mut data)?;
    if probe == 1 && data.is_empty() {
        // The file shrank away even the probe byte; the old separate probe
        // failed here too, with a short read.
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "file shrank below the read offset",
        ));
    }
    let front = probe as usize;
    let starts_on_boundary = start == 0 || data[0] == b'\n';
    let after = SnapshotIdentity::stat(path)?;
    Ok(forward_read_result(
        &before,
        &opened,
        &after,
        start,
        &data[front..],
        starts_on_boundary,
        max_bytes,
    ))
}

fn text_field<'a>(row: &'a Value, key: &str) -> Option<&'a str> {
    row.get(key).and_then(Value::as_str)
}

fn classify(row: &Value) -> &'static str {
    if text_field(row, "type") != Some("response_item") {
        return "skip";
    }
    let Some(payload) = row.get("payload") else {
        return "skip";
    };
    if text_field(payload, "type") != Some("message") {
        return "skip";
    }
    let role = text_field(payload, "role");
    if role != Some("user") && role != Some("assistant") {
        return "skip";
    }
    if role == Some("assistant")
        && !matches!(
            text_field(payload, "phase"),
            None | Some("") | Some("final_answer")
        )
    {
        return "skip";
    }
    let Some(content) = payload.get("content").and_then(Value::as_array) else {
        // The reference tail treats a user message it cannot represent as a
        // barrier: the scan stops instead of stepping over a gap.
        return if role == Some("user") { "barrier" } else { "skip" };
    };
    if role == Some("user")
        && (content.is_empty()
            || content.iter().any(|part| {
                part.get("text")
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty)
            }))
    {
        return "barrier";
    }
    if content.iter().any(|part| {
        part.get("text")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
    }) {
        "candidate"
    } else {
        "skip"
    }
}

fn trim_ws(mut input: &[u8]) -> &[u8] {
    while input.first().is_some_and(u8::is_ascii_whitespace) {
        input = &input[1..];
    }
    input
}

fn take_string(input: &[u8]) -> Option<(&[u8], &[u8])> {
    let input = trim_ws(input);
    if !input.starts_with(b"\"") {
        return None;
    }
    let body = &input[1..];
    for (index, byte) in body.iter().enumerate() {
        match byte {
            b'\\' => return None,
            b'"' => return Some((&body[..index], &body[index + 1..])),
            _ => {}
        }
    }
    None
}

fn take_string_property<'a>(input: &'a [u8], key: &[u8]) -> Option<(&'a [u8], &'a [u8])> {
    let input = trim_ws(input);
    if !input.starts_with(b"\"") || input.get(1..1 + key.len())? != key {
        return None;
    }
    let rest = input.get(key.len() + 2..)?;
    if !trim_ws(rest).starts_with(b":") {
        return None;
    }
    let colon = rest.iter().position(|byte| *byte == b':')?;
    take_string(&rest[colon + 1..])
}

fn consume_comma(input: &[u8]) -> Option<&[u8]> {
    let input = trim_ws(input);
    input.strip_prefix(b",")
}

fn prefix_proves_nonmessage(prefix: &[u8]) -> bool {
    let head = &prefix[..prefix.len().min(4096)];
    let Some(mut rest) = trim_ws(head).strip_prefix(b"{") else {
        return false;
    };
    rest = trim_ws(rest);
    if rest.starts_with(b"\"timestamp\"") {
        let Some((timestamp, after)) = take_string_property(rest, b"timestamp") else {
            return false;
        };
        if timestamp.len() > 128 {
            return false;
        }
        let Some(after) = consume_comma(after) else {
            return false;
        };
        rest = after;
    }
    rest = trim_ws(rest);
    if rest.starts_with(b"\"ordinal\"") {
        let Some(key_end) = rest.iter().position(|byte| *byte == b':') else {
            return false;
        };
        if !trim_ws(&rest[..key_end]).ends_with(b"\"ordinal\"") {
            return false;
        }
        let digits = trim_ws(&rest[key_end + 1..]);
        let count = digits
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        if count == 0 || count > 20 {
            return false;
        }
        let Some(after) = consume_comma(&digits[count..]) else {
            return false;
        };
        rest = after;
    }
    let Some((outer, after_type)) = take_string_property(rest, b"type") else {
        return false;
    };
    const OUTER: &[&[u8]] = &[
        b"session_meta",
        b"turn_context",
        b"event_msg",
        b"token_count",
        b"token_usage_record",
        b"reasoning",
        b"compacted",
    ];
    if OUTER.contains(&outer) {
        return true;
    }
    if outer != b"response_item" {
        return false;
    }
    let Some(payload) = consume_comma(after_type) else {
        return false;
    };
    let payload = trim_ws(payload);
    if !payload.starts_with(b"\"payload\"") {
        return false;
    }
    let Some(colon) = payload.iter().position(|byte| *byte == b':') else {
        return false;
    };
    let inner = trim_ws(&payload[colon + 1..]);
    let Some(inner) = inner.strip_prefix(b"{") else {
        return false;
    };
    let Some((kind, after_inner_type)) = take_string_property(inner, b"type") else {
        return false;
    };
    const INNER: &[&[u8]] = &[
        b"function_call",
        b"function_call_output",
        b"custom_tool_call",
        b"custom_tool_call_output",
        b"reasoning",
    ];
    if INNER.contains(&kind) {
        return true;
    }
    if kind != b"message" {
        return false;
    }
    let Some(role_properties) = consume_comma(after_inner_type) else {
        return false;
    };
    let Some((role, after_role)) = take_string_property(role_properties, b"role") else {
        return false;
    };
    if role != b"assistant" {
        return false;
    }
    let Some(phase_properties) = consume_comma(after_role) else {
        return false;
    };
    let Some((phase, _)) = take_string_property(phase_properties, b"phase") else {
        return false;
    };
    phase == b"commentary" || phase == b"analysis"
}

fn parse_line(line: &[u8]) -> Result<Value, ()> {
    // `json.loads` in the reference reads bytes and skips a UTF-8 BOM; serde_json
    // rejects one. Strip it for classification only: the emitted record keeps it.
    let line = line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(line);
    serde_json::from_slice(line).map_err(|_| ())
}

/// Read one record's leading bytes so an oversized record can be classified even
/// when it starts in the last bytes of a scan block.
fn read_prefix(file: &mut File, offset: u64) -> std::io::Result<Vec<u8>> {
    const PROBE: usize = 4096;
    let mut probe = vec![0u8; PROBE];
    file.seek(SeekFrom::Start(offset))?;
    let mut filled = 0;
    while filled < probe.len() {
        match file.read(&mut probe[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    probe.truncate(filled);
    Ok(probe)
}

/// Read the bounded recent Codex message window used by feno-handoff.
pub fn select_native(path: &Path) -> std::io::Result<(Value, Vec<Vec<u8>>)> {
    let mut file = File::open(path)?;
    let size = file.metadata()?.len();
    let mut position = size;
    let mut scanned = 0u64;
    let mut pending: Vec<u8> = Vec::new();
    let mut overlong = false;
    let mut newest_first: Vec<Vec<u8>> = Vec::new();
    let mut selected_bytes = 0usize;
    let mut skipped_overlong_nonmessage = 0usize;
    let mut source_gap_reason: Option<&str> = None;
    let mut candidate_cap_reached = false;

    while position > 0
        && scanned < SCAN_CAP
        && !candidate_cap_reached
        && source_gap_reason.is_none()
    {
        let amount = (position.min(CHUNK as u64).min(SCAN_CAP - scanned)) as usize;
        position -= amount as u64;
        file.seek(SeekFrom::Start(position))?;
        let mut block = vec![0; amount];
        file.read_exact(&mut block)?;
        scanned += amount as u64;
        let pieces: Vec<&[u8]> = block.split(|b| *b == b'\n').collect();
        // Each piece's byte offset inside the block; the last piece has no
        // trailing newline, so this only overruns for unused entries.
        let mut piece_offsets = Vec::with_capacity(pieces.len());
        let mut cursor = 0usize;
        for piece in &pieces {
            piece_offsets.push(cursor);
            cursor += piece.len() + 1;
        }
        for (index, segment) in pieces.iter().enumerate().skip(1).rev() {
            if overlong || segment.len() + pending.len() > RECORD_CAP {
                let probe = read_prefix(&mut file, position + piece_offsets[index] as u64)?;
                if prefix_proves_nonmessage(&probe) {
                    skipped_overlong_nonmessage += 1;
                } else {
                    source_gap_reason = Some("oversized_unclassified_record");
                }
                overlong = false;
                pending.clear();
                if source_gap_reason.is_some() {
                    break;
                }
                continue;
            }
            let mut line = segment.to_vec();
            line.extend_from_slice(&pending);
            pending.clear();
            overlong = false;
            if line.is_empty() {
                continue;
            }
            let row: Value = match parse_line(&line) {
                Ok(v) => v,
                Err(_) => {
                    source_gap_reason = Some("invalid_native_record");
                    break;
                }
            };
            let kind = classify(&row);
            if kind == "barrier" {
                source_gap_reason = Some("unrepresentable_user_message");
                break;
            }
            if kind != "candidate" {
                continue;
            }
            if selected_bytes + line.len() + 1 > RECORD_CAP {
                candidate_cap_reached = true;
                break;
            }
            selected_bytes += line.len() + 1;
            newest_first.push(line);
        }
        if candidate_cap_reached || source_gap_reason.is_some() {
            break;
        }
        let first = pieces[0];
        if overlong || first.len() + pending.len() > RECORD_CAP {
            overlong = true;
            pending.clear();
        } else {
            let mut next = first.to_vec();
            next.extend_from_slice(&pending);
            pending = next;
        }
    }
    if position == 0
        && !overlong
        && !pending.is_empty()
        && !candidate_cap_reached
        && source_gap_reason.is_none()
    {
        match parse_line(&pending) {
            Err(_) => source_gap_reason = Some("invalid_native_record"),
            Ok(row) => match classify(&row) {
                "barrier" => source_gap_reason = Some("unrepresentable_user_message"),
                "candidate" if selected_bytes + pending.len() + 1 > RECORD_CAP => {
                    candidate_cap_reached = true
                }
                "candidate" => {
                    selected_bytes += pending.len() + 1;
                    newest_first.push(pending.clone());
                }
                _ => (),
            },
        }
    }
    if position == 0 && overlong && source_gap_reason.is_none() {
        if prefix_proves_nonmessage(&read_prefix(&mut file, 0)?) {
            skipped_overlong_nonmessage += 1;
        } else {
            source_gap_reason = Some("oversized_unclassified_record");
        }
    }
    newest_first.reverse();
    let meta = json!({
        "max_scanned_bytes": SCAN_CAP,
        "scanned_bytes": scanned,
        "source_bytes_at_start": size,
        "selected_record_cap": RECORD_CAP,
        "selected_record_bytes": selected_bytes,
        "scan_cap_reached": position > 0 && scanned >= SCAN_CAP,
        "selected_cap_reached": candidate_cap_reached,
        "source_gap_stop": source_gap_reason.is_some(),
        "source_gap_reason": source_gap_reason,
        "unrepresentable_user_stop": source_gap_reason == Some("unrepresentable_user_message"),
        "skipped_overlong_nonmessage": skipped_overlong_nonmessage,
    });
    Ok((meta, newest_first))
}

#[cfg(feature = "extension-module")]
#[pyfunction(name = "select_native")]
fn select_native_py(path: &str) -> PyResult<(String, Vec<String>)> {
    let (meta, records) = select_native(Path::new(path))
        .map_err(|e| pyo3::exceptions::PyOSError::new_err(e.to_string()))?;
    let meta_json = serde_json::to_string(&meta)
        .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?;
    let text_records = records
        .into_iter()
        .map(String::from_utf8)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?;
    Ok((meta_json, text_records))
}

#[cfg(feature = "extension-module")]
fn parse_errors(errors: &str) -> PyResult<Decode> {
    Decode::parse(errors).ok_or_else(|| {
        pyo3::exceptions::PyValueError::new_err(format!(
            "errors must be 'strict', 'replace' or 'ignore', got {errors:?}"
        ))
    })
}

#[cfg(feature = "extension-module")]
fn parse_errors_for(errors: &str, raw: bool) -> PyResult<Option<Decode>> {
    if raw {
        // raw=True hands undecoded bytes back; errors is ignored entirely.
        return Ok(None);
    }
    parse_errors(errors).map(Some)
}

/// Build the Python rows list: `str` rows decoded with `mode`, or `bytes` rows
/// exactly as stored when `raw` is set. `mode` is `None` on the raw path.
#[cfg(feature = "extension-module")]
fn rows_to_py(py: Python<'_>, bytes: &[u8], mode: Option<Decode>, raw: bool) -> PyResult<Py<PyAny>> {
    use pyo3::types::{PyBytes, PyList, PyString};
    let list = PyList::empty(py);
    if raw {
        for row in row_bytes(bytes) {
            list.append(PyBytes::new(py, row))?;
        }
    } else {
        let mode = mode.expect("non-raw row build requires a decode mode");
        for row in decode_rows(bytes, mode).map_err(pyo3::exceptions::PyValueError::new_err)? {
            list.append(PyString::new(py, &row))?;
        }
    }
    Ok(list.into_any().unbind())
}

#[cfg(feature = "extension-module")]
fn map_tail_io_err(err: std::io::Error) -> PyErr {
    match err.kind() {
        std::io::ErrorKind::InvalidInput => {
            pyo3::exceptions::PyValueError::new_err(err.to_string())
        }
        _ => pyo3::exceptions::PyOSError::new_err(err.to_string()),
    }
}

/// Read up to `buf.len()` bytes at `offset` without disturbing the file
/// cursor, tolerating short reads from a file that shrinks mid-read. Returns
/// the number of bytes read.
#[cfg(all(feature = "extension-module", unix))]
fn read_up_to_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> std::io::Result<usize> {
    use std::os::unix::fs::FileExt;
    let mut filled = 0usize;
    while !buf.is_empty() {
        match file.read_at(buf, offset) {
            Ok(0) => break,
            Ok(n) => {
                filled += n;
                offset += n as u64;
                let (_, rest) = buf.split_at_mut(n);
                buf = rest;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

#[cfg(all(feature = "extension-module", windows))]
fn read_up_to_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> std::io::Result<usize> {
    use std::os::windows::fs::FileExt;
    let mut filled = 0usize;
    while !buf.is_empty() {
        match file.seek_read(buf, offset) {
            Ok(0) => break,
            Ok(n) => {
                filled += n;
                offset += n as u64;
                let (_, rest) = buf.split_at_mut(n);
                buf = rest;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

/// A bytes object allocated at an exact length whose buffer is handed to the
/// caller raw, so a file read can land directly in it. `PyBytes::new_with`
/// zero-fills the whole buffer first; a read that overwrites every byte makes
/// that memset wasted work on multi-MiB windows.
///
/// The caller initializes the first `filled` bytes of [`UninitBytes::buffer`]
/// and either returns the object via [`UninitBytes::finish`] or discards it
/// with [`UninitBytes::abort`]; bytes past `filled` are never read or exposed.
/// This is the same buffer pattern `PyBytes::new_with` uses internally, minus
/// the memset.
#[cfg(feature = "extension-module")]
struct UninitBytes {
    obj: *mut pyo3::ffi::PyObject,
}

#[cfg(feature = "extension-module")]
impl UninitBytes {
    fn new(py: Python<'_>, len: usize) -> PyResult<UninitBytes> {
        unsafe {
            let obj = pyo3::ffi::PyBytes_FromStringAndSize(
                std::ptr::null(),
                len as pyo3::ffi::Py_ssize_t,
            );
            if obj.is_null() {
                return Err(pyo3::PyErr::fetch(py));
            }
            Ok(UninitBytes { obj })
        }
    }

    fn buffer(&self, len: usize) -> &mut [u8] {
        unsafe {
            let raw = pyo3::ffi::PyBytes_AsString(self.obj);
            std::slice::from_raw_parts_mut(raw.cast(), len)
        }
    }

    fn finish(self, py: Python<'_>) -> Py<pyo3::types::PyBytes> {
        unsafe { Py::from_owned_ptr(py, self.obj) }
    }

    fn abort(self) {
        unsafe { pyo3::ffi::Py_DECREF(self.obj) }
    }
}

/// How much of a planned window read to inspect for the first newline before
/// choosing the exact single-copy body read. A first row longer than this
/// falls back to the buffered path.
#[cfg(feature = "extension-module")]
const BLOB_HEAD: usize = 64 * 1024;

/// Locate the front trim of a window from a head prefix of the planned read.
/// Returns None when the first newline is not in the head (or the probe byte
/// could not be read at all), asking the caller to use the buffered path.
#[cfg(feature = "extension-module")]
fn head_front(head: &[u8], probe: u64, start: u64, keep_partial_first: bool) -> Option<usize> {
    let front0 = (probe as usize).min(head.len());
    if start == 0 || keep_partial_first {
        return Some(front0);
    }
    if probe == 1 {
        if head.is_empty() {
            return None;
        }
        if head[0] == b'\n' {
            return Some(1);
        }
    }
    memchr::memchr(b'\n', &head[front0..]).map(|nl| front0 + nl + 1)
}

/// Single-copy `blob=True` byte-window tail: locate the first row boundary
/// from a small head read, then read the trimmed window straight into one
/// bytes object. Any unusual shape — a first row longer than [`BLOB_HEAD`], a
/// probe read that comes up empty, a body read that ends short — falls back
/// to the buffered [`read_tail_bounded`] path, so selection semantics and
/// metadata stay identical to the rows paths.
#[cfg(feature = "extension-module")]
fn tail_window_blob_py(
    py: Python<'_>,
    path: &str,
    byte_window: u64,
    max_bytes: usize,
    keep_partial_first: bool,
    end: Option<u64>,
) -> PyResult<(String, Py<PyAny>)> {
    use pyo3::types::PyBytes;
    let meta_json = |start_offset: u64,
                     end_offset: u64,
                     skipped_oversized: usize,
                     ceiling_reached: bool,
                     trailing_oversized: bool|
     -> PyResult<String> {
        let meta = json!({
            "start_offset": start_offset,
            "end_offset": end_offset,
            "max_bytes": max_bytes,
            "skipped_oversized": skipped_oversized,
            "ceiling_reached": ceiling_reached,
            "trailing_oversized": trailing_oversized,
        });
        serde_json::to_string(&meta)
            .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))
    };
    let buffered = |py: Python<'_>| -> PyResult<(String, Py<PyAny>)> {
        let window = read_tail_bounded(
            Path::new(path),
            None,
            Some(byte_window),
            keep_partial_first,
            max_bytes,
            end,
        )
        .map_err(map_tail_io_err)?;
        Ok((
            meta_json(
                window.start_offset,
                window.end_offset,
                window.skipped_oversized,
                window.ceiling_reached,
                window.trailing_oversized,
            )?,
            PyBytes::new(py, &window.bytes).into_any().unbind(),
        ))
    };
    let file = File::open(Path::new(path)).map_err(map_tail_io_err)?;
    let file_size = file.metadata().map_err(map_tail_io_err)?.len();
    let size = match end {
        Some(bound) if bound > file_size => {
            return Err(pyo3::exceptions::PyValueError::new_err(format!(
                "end ({bound}) is beyond the file size ({file_size})"
            )));
        }
        Some(bound) => bound,
        None => file_size,
    };
    if size == 0 {
        return Ok((
            meta_json(0, 0, 0, false, false)?,
            PyBytes::new(py, b"").into_any().unbind(),
        ));
    }
    let plan = plan_byte_window(size, byte_window, max_bytes as u64, keep_partial_first);
    let head_len = plan.read_len.min(BLOB_HEAD as u64 + plan.probe) as usize;
    let mut head = vec![0u8; head_len];
    let head_filled = read_up_to_at(&file, &mut head, plan.read_offset).map_err(map_tail_io_err)?;
    head.truncate(head_filled);
    let Some(front) = head_front(&head, plan.probe, plan.start, keep_partial_first) else {
        return buffered(py);
    };
    let body_len = plan.read_len - front as u64;
    let body_offset = plan.read_offset + front as u64;
    let uninit = UninitBytes::new(py, body_len as usize)?;
    let filled = match read_up_to_at(&file, uninit.buffer(body_len as usize), body_offset) {
        Ok(filled) => filled,
        Err(e) => {
            uninit.abort();
            return Err(map_tail_io_err(e));
        }
    };
    if filled < body_len as usize {
        uninit.abort();
        return buffered(py);
    }
    // The window start adjusted onto the first row boundary.
    let start_adj = plan.start + front as u64 - plan.probe;
    let complete = {
        let body = uninit.buffer(body_len as usize);
        if body.is_empty() {
            0
        } else if body[body.len() - 1] == b'\n' {
            body.len()
        } else {
            match memchr::memrchr(b'\n', body) {
                Some(i) => i + 1,
                // No newline in the whole window: the oversized answer — but
                // only when the front trim found no newline either, matching
                // byte_window_rows' `!had_newline`.
                None if front == plan.probe as usize && plan.start > 0 && plan.bytes >= plan.cap => {
                    let resume = plan.start + (plan.read_len - plan.probe);
                    uninit.abort();
                    return Ok((
                        meta_json(resume, resume, 1, true, true)?,
                        PyBytes::new(py, b"").into_any().unbind(),
                    ));
                }
                None => 0,
            }
        }
    };
    let end_offset = start_adj + complete as u64;
    // skipped_oversized stays 0 here: reaching this point means the window
    // contained a newline (byte_window_rows assigns 1 only together with the
    // oversized arm above).
    let meta = meta_json(
        if complete > 0 { start_adj } else { end_offset },
        end_offset,
        0,
        plan.window_capped,
        false,
    )?;
    if complete == body_len as usize {
        Ok((meta, uninit.finish(py).into_any()))
    } else {
        let data = {
            let body = uninit.buffer(body_len as usize);
            PyBytes::new(py, &body[..complete])
        };
        uninit.abort();
        Ok((meta, data.into_any().unbind()))
    }
}

/// Single-copy `blob=True` forward read: same head-then-body strategy as
/// [`tail_window_blob_py`]; unusual shapes fall back to the buffered
/// [`read_forward`], and identity/rotation/truncation answers come from the
/// same [`forward_read_answer`] bookkeeping.
#[cfg(feature = "extension-module")]
fn read_forward_blob_py(
    py: Python<'_>,
    path: &str,
    offset: u64,
    max_bytes: usize,
) -> PyResult<(String, Py<PyAny>)> {
    use pyo3::types::PyBytes;
    let meta_json = |answer: &ForwardAnswer,
                     size: u64,
                     mtime_ns: i64,
                     new_offset: u64|
     -> PyResult<String> {
        let meta = json!({
            "new_offset": new_offset,
            "identity_ok": answer.identity_ok,
            "rotated": answer.rotated,
            "truncated": answer.truncated,
            "changed": answer.changed,
            "size": size,
            "mtime_ns": mtime_ns,
            "max_bytes": max_bytes,
            "ceiling_reached": answer.ceiling_reached,
            "skipped_oversized": answer.skipped_oversized,
        });
        serde_json::to_string(&meta)
            .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))
    };
    let buffered = |py: Python<'_>| -> PyResult<(String, Py<PyAny>)> {
        let result = read_forward(Path::new(path), offset, max_bytes).map_err(map_tail_io_err)?;
        let new_offset = result.new_offset;
        Ok((
            meta_json(
                &ForwardAnswer {
                    row_start: 0,
                    complete_len: result.bytes.len(),
                    new_offset: result.new_offset,
                    identity_ok: result.identity_ok,
                    rotated: result.rotated,
                    truncated: result.truncated,
                    changed: result.changed,
                    ceiling_reached: result.ceiling_reached,
                    skipped_oversized: result.skipped_oversized,
                },
                result.size,
                result.mtime_ns,
                new_offset,
            )?,
            PyBytes::new(py, &result.bytes).into_any().unbind(),
        ))
    };
    if max_bytes == 0 {
        return Err(pyo3::exceptions::PyValueError::new_err(
            "max_bytes must be greater than 0",
        ));
    }
    let before = SnapshotIdentity::stat(Path::new(path)).map_err(map_tail_io_err)?;
    if offset > before.size {
        // The saved offset no longer exists: only a fresh scan from 0 is safe.
        let answer = ForwardAnswer {
            row_start: 0,
            complete_len: 0,
            new_offset: 0,
            identity_ok: false,
            rotated: false,
            truncated: true,
            changed: false,
            ceiling_reached: false,
            skipped_oversized: 0,
        };
        return Ok((
            meta_json(&answer, before.size, before.mtime_ns, 0)?,
            PyBytes::new(py, b"").into_any().unbind(),
        ));
    }
    let file = File::open(Path::new(path)).map_err(map_tail_io_err)?;
    let opened = SnapshotIdentity::stat(Path::new(path)).map_err(map_tail_io_err)?;
    let probe = u64::from(offset > 0);
    let want = max_bytes.min((before.size - offset) as usize);
    let head_len = (want + probe as usize).min(BLOB_HEAD + probe as usize);
    let mut head = vec![0u8; head_len];
    let head_filled = read_up_to_at(&file, &mut head, offset - probe).map_err(map_tail_io_err)?;
    head.truncate(head_filled);
    if probe == 1 && head.is_empty() {
        // The old separate probe failed here with a short read.
        return Err(pyo3::exceptions::PyOSError::new_err(
            "file shrank below the read offset",
        ));
    }
    let Some(front) = head_front(&head, probe, offset, false) else {
        return buffered(py);
    };
    let body_len = want + probe as usize - front;
    let body_offset = offset - probe + front as u64;
    let uninit = UninitBytes::new(py, body_len)?;
    let filled = match read_up_to_at(&file, uninit.buffer(body_len), body_offset) {
        Ok(filled) => filled,
        Err(e) => {
            uninit.abort();
            return Err(map_tail_io_err(e));
        }
    };
    if filled < body_len {
        uninit.abort();
        return buffered(py);
    }
    // The body starts on a row boundary by construction, so the answer's
    // partial-first-row trim is already done; its start is the
    // boundary-adjusted offset. On identity failure the cursor must stay at
    // the ORIGINAL offset, never the adjusted one.
    let start_adj = offset + front as u64 - probe;
    let after = SnapshotIdentity::stat(Path::new(path)).map_err(map_tail_io_err)?;
    let answer = forward_read_answer(
        &before,
        &opened,
        &after,
        start_adj,
        uninit.buffer(body_len),
        true,
        max_bytes,
    );
    let new_offset = if answer.identity_ok {
        answer.new_offset
    } else {
        offset
    };
    let meta = meta_json(&answer, after.size, after.mtime_ns, new_offset)?;
    if !answer.identity_ok {
        uninit.abort();
        return Ok((meta, PyBytes::new(py, b"").into_any().unbind()));
    }
    // row_start is 0 by construction; complete_len is the rows' length.
    let rows_len = answer.row_start + answer.complete_len;
    if rows_len == body_len {
        Ok((meta, uninit.finish(py).into_any()))
    } else {
        let data = {
            let body = uninit.buffer(body_len);
            PyBytes::new(py, &body[..rows_len])
        };
        uninit.abort();
        Ok((meta, data.into_any().unbind()))
    }
}

#[cfg(feature = "extension-module")]
#[pyfunction(signature = (path, lines=None, byte_window=None, max_bytes=None, keep_partial_first=false, errors="strict", end=None, raw=false))]
fn tail_raw(
    py: Python<'_>,
    path: &str,
    lines: Option<usize>,
    byte_window: Option<u64>,
    max_bytes: Option<usize>,
    keep_partial_first: bool,
    errors: &str,
    end: Option<u64>,
    raw: bool,
) -> PyResult<Py<PyAny>> {
    let mode = parse_errors_for(errors, raw)?;
    let limit = max_bytes.unwrap_or(DEFAULT_MAX_BYTES);
    let window = read_tail_bounded(
        Path::new(path),
        lines,
        byte_window,
        keep_partial_first,
        limit,
        end,
    )
    .map_err(map_tail_io_err)?;
    rows_to_py(py, &window.bytes, mode, raw)
}

#[cfg(feature = "extension-module")]
#[pyfunction(signature = (path, lines=None, byte_window=None, max_bytes=None, keep_partial_first=false, errors="strict", end=None, raw=false, blob=false))]
fn tail_window_raw(
    py: Python<'_>,
    path: &str,
    lines: Option<usize>,
    byte_window: Option<u64>,
    max_bytes: Option<usize>,
    keep_partial_first: bool,
    errors: &str,
    end: Option<u64>,
    raw: bool,
    blob: bool,
) -> PyResult<(String, Py<PyAny>)> {
    let mode = parse_errors_for(errors, raw || blob)?;
    let limit = max_bytes.unwrap_or(DEFAULT_MAX_BYTES);
    if blob {
        use pyo3::types::PyBytes;
        if let Some(bytes) = byte_window {
            return tail_window_blob_py(py, path, bytes, limit, keep_partial_first, end);
        }
        // lines-mode blob: the buffered window is already the joined rows.
        let window = read_tail_bounded(
            Path::new(path),
            lines,
            None,
            keep_partial_first,
            limit,
            end,
        )
        .map_err(map_tail_io_err)?;
        let meta = json!({
            "start_offset": window.start_offset,
            "end_offset": window.end_offset,
            "max_bytes": limit,
            "skipped_oversized": window.skipped_oversized,
            "ceiling_reached": window.ceiling_reached,
            "trailing_oversized": window.trailing_oversized,
        });
        let meta_json = serde_json::to_string(&meta)
            .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?;
        return Ok((meta_json, PyBytes::new(py, &window.bytes).into_any().unbind()));
    }
    let window = read_tail_bounded(
        Path::new(path),
        lines,
        byte_window,
        keep_partial_first,
        limit,
        end,
    )
    .map_err(map_tail_io_err)?;
    let meta = json!({
        "start_offset": window.start_offset,
        "end_offset": window.end_offset,
        "max_bytes": limit,
        "skipped_oversized": window.skipped_oversized,
        "ceiling_reached": window.ceiling_reached,
        "trailing_oversized": window.trailing_oversized,
    });
    let meta_json = serde_json::to_string(&meta)
        .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?;
    let rows = rows_to_py(py, &window.bytes, mode, raw)?;
    Ok((meta_json, rows))
}

#[cfg(feature = "extension-module")]
#[pyfunction(signature = (path, offset=0, max_bytes=None, errors="strict", raw=false, blob=false))]
fn read_forward_raw(
    py: Python<'_>,
    path: &str,
    offset: u64,
    max_bytes: Option<usize>,
    errors: &str,
    raw: bool,
    blob: bool,
) -> PyResult<(String, Py<PyAny>)> {
    let mode = parse_errors_for(errors, raw || blob)?;
    let limit = max_bytes.unwrap_or(DEFAULT_MAX_BYTES);
    if blob {
        return read_forward_blob_py(py, path, offset, limit);
    }
    let result = read_forward(Path::new(path), offset, limit).map_err(map_tail_io_err)?;
    let meta = json!({
        "new_offset": result.new_offset,
        "identity_ok": result.identity_ok,
        "rotated": result.rotated,
        "truncated": result.truncated,
        "changed": result.changed,
        "size": result.size,
        "mtime_ns": result.mtime_ns,
        "max_bytes": limit,
        "ceiling_reached": result.ceiling_reached,
        "skipped_oversized": result.skipped_oversized,
    });
    let meta_json = serde_json::to_string(&meta)
        .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?;
    let rows = rows_to_py(py, &result.bytes, mode, raw)?;
    Ok((meta_json, rows))
}

#[cfg(feature = "extension-module")]
#[pyfunction]
fn cli_entry(py: Python<'_>) -> PyResult<()> {
    let args = py
        .import("sys")?
        .getattr("argv")?
        .extract::<Vec<String>>()?
        .into_iter()
        .skip(1)
        .collect();
    run_cli(args).map_err(pyo3::exceptions::PyRuntimeError::new_err)
}

/// Count newline bytes in the first `limit` bytes of `path`, from offset 0.
/// Returns `(newlines, bytes_read)`; `bytes_read < limit` means the file ended
/// first. Reads are positioned, so a duplicated descriptor's offset is untouched.
#[cfg(feature = "extension-module")]
#[pyfunction]
fn count_newlines_raw(py: Python<'_>, path: &str, limit: u64) -> PyResult<(u64, u64)> {
    let path = path.to_owned();
    py.detach(move || {
        let file = File::open(&path)?;
        count_newlines_prefix(&file, limit)
    })
    .map_err(PyErr::from) // NotFound -> FileNotFoundError, like Python's open()
}

/// A JSON value borrowed from one log row. Numbers keep Python's int/float split.
#[derive(Debug, Clone, PartialEq)]
pub enum LearningValue<'a> {
    Null,
    Bool(bool),
    Int(i64),
    UInt(u64),
    Float(f64),
    Str(Cow<'a, str>),
    List(Vec<LearningValue<'a>>),
    Map(Vec<(Cow<'a, str>, LearningValue<'a>)>),
}

/// The nested objects the selector trims. Everything else is kept whole (`Leaf`).
#[derive(Debug, Clone, Copy, PartialEq)]
enum Shape {
    Leaf,
    Routing,
    Selection,
    Selected,
    Facts,
    Measurements,
    History,
}

const PROFILE_KEYS: &[(&str, Shape)] = &[
    ("modelRevision", Shape::Leaf),
    ("effort", Shape::Leaf),
    ("harness", Shape::Leaf),
    ("providerRoute", Shape::Leaf),
];
const FACT_KEYS: &[(&str, Shape)] = &[
    ("executionHistory", Shape::Leaf),
    ("assignedKind", Shape::Leaf),
    ("kind", Shape::Leaf),
    ("model", Shape::Leaf),
    ("modelRevision", Shape::Leaf),
    ("effort", Shape::Leaf),
    ("family", Shape::Leaf),
    ("harness", Shape::Leaf),
    ("providerRoute", Shape::Leaf),
    ("selectionOrigin", Shape::Leaf),
    ("kindConfidence", Shape::Leaf),
    ("routing", Shape::Routing),
];
const HISTORY_KEYS: &[(&str, Shape)] = &[
    ("originalAnchor", Shape::Leaf),
    ("complete", Shape::Leaf),
    ("mixedProfile", Shape::Leaf),
    ("quotaContinuation", Shape::Leaf),
    ("attempts", Shape::Leaf),
];

impl Shape {
    fn top(field: &str) -> Shape {
        match field {
            "routing" => Shape::Routing,
            "settledFacts" => Shape::Facts,
            "measurements" => Shape::Measurements,
            "executionHistory" => Shape::History,
            _ => Shape::Leaf,
        }
    }

    fn keys(self) -> &'static [(&'static str, Shape)] {
        match self {
            Shape::Leaf => &[],
            Shape::Routing => &[("selection", Shape::Selection)],
            Shape::Selection => &[("selected", Shape::Selected)],
            Shape::Selected => PROFILE_KEYS,
            Shape::Facts => FACT_KEYS,
            Shape::Measurements => &[("reportAnchor", Shape::Leaf)],
            Shape::History => HISTORY_KEYS,
        }
    }

    /// Build the trimmed object. An empty source object is falsy in Python and stays as it is.
    fn finish<'a>(self, mut slots: Vec<Option<LearningValue<'a>>>, empty: bool) -> Result<LearningValue<'a>, String> {
        use LearningValue::{List, Map, Null};
        if empty {
            return Ok(Map(Vec::new()));
        }
        let keys = self.keys();
        Ok(match self {
            Shape::Leaf => unreachable!("leaf values are not collected"),
            // A missing, null or empty selected profile leaves nothing to keep.
            Shape::Selection => slots[0].take().unwrap_or(Null),
            Shape::Routing => match slots[0].take() {
                Some(Map(selected)) if !selected.is_empty() => Map(vec![(
                    "selection".into(),
                    Map(vec![("selected".into(), Map(selected))]),
                )]),
                _ => Map(Vec::new()),
            },
            // These read with dict.get: an absent key becomes None.
            Shape::Selected | Shape::Measurements => Map(keys
                .iter()
                .zip(slots)
                .map(|((key, _), value)| ((*key).into(), value.unwrap_or(Null)))
                .collect()),
            Shape::Facts | Shape::History => {
                let mut out = Vec::with_capacity(slots.len());
                for ((key, _), value) in keys.iter().zip(slots) {
                    let value = match (*key, value) {
                        (_, None) => continue,
                        ("routing", Some(Map(routing))) if routing.is_empty() => continue,
                        ("routing" | "attempts", Some(Null)) => continue,
                        ("attempts", Some(List(attempts))) if attempts.is_empty() => continue,
                        ("attempts", Some(List(attempts))) => List(attempts.into_iter().filter_map(trim_attempt).collect()),
                        ("attempts", Some(_)) => return Err("attempts is not a list".into()),
                        (_, Some(value)) => value,
                    };
                    out.push(((*key).into(), value));
                }
                Map(out)
            }
        })
    }
}

fn trim_attempt(attempt: LearningValue<'_>) -> Option<LearningValue<'_>> {
    let LearningValue::Map(entries) = attempt else { return None };
    let (mut started, mut cause) = (LearningValue::Null, LearningValue::Null);
    for (key, value) in entries {
        match key.as_ref() {
            "startedAt" => started = value,
            "failureCause" => cause = value,
            _ => {}
        }
    }
    Some(LearningValue::Map(vec![("startedAt".into(), started), ("failureCause".into(), cause)]))
}

/// Reads one value out of text serde_json has already accepted as JSON.
struct Leaf<'a> {
    text: &'a str,
    at: usize,
}

impl<'a> Leaf<'a> {
    fn parse(text: &'a str) -> Result<LearningValue<'a>, String> {
        Leaf { text, at: 0 }.value(0)
    }

    fn peek(&mut self) -> u8 {
        let bytes = self.text.as_bytes();
        while matches!(bytes.get(self.at), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.at += 1;
        }
        bytes.get(self.at).copied().unwrap_or(0)
    }

    fn string(&mut self) -> Result<Cow<'a, str>, String> {
        let start = self.at;
        let bytes = self.text.as_bytes();
        let mut at = start + 1;
        let mut escaped = false;
        loop {
            match memchr::memchr2(b'"', b'\\', &bytes[at.min(bytes.len())..]) {
                Some(i) if bytes[at + i] == b'"' => {
                    at += i;
                    break;
                }
                Some(i) => {
                    escaped = true;
                    at += i + 2;
                }
                None => return Err("unterminated string".into()),
            }
        }
        self.at = at + 1;
        if escaped {
            // Fails on a lone surrogate, which Python keeps but UTF-8 cannot hold.
            serde_json::from_str(&self.text[start..=at]).map(Cow::Owned).map_err(|e| e.to_string())
        } else {
            Ok(Cow::Borrowed(&self.text[start + 1..at]))
        }
    }

    fn value(&mut self, depth: usize) -> Result<LearningValue<'a>, String> {
        if depth > 128 {
            return Err("value nested too deeply".into());
        }
        match self.peek() {
            b'"' => self.string().map(LearningValue::Str),
            b'{' => {
                self.at += 1;
                let mut entries = Vec::new();
                loop {
                    match self.peek() {
                        b'}' => break,
                        b',' => self.at += 1,
                        b'"' => {
                            let key = self.string()?;
                            if self.peek() != b':' {
                                return Err("expected a colon".into());
                            }
                            self.at += 1;
                            entries.push((key, self.value(depth + 1)?));
                        }
                        _ => return Err("expected an object key".into()),
                    }
                }
                self.at += 1;
                Ok(LearningValue::Map(entries))
            }
            b'[' => {
                self.at += 1;
                let mut items = Vec::new();
                loop {
                    match self.peek() {
                        b']' => break,
                        b',' => self.at += 1,
                        _ => items.push(self.value(depth + 1)?),
                    }
                }
                self.at += 1;
                Ok(LearningValue::List(items))
            }
            _ => {
                let rest = &self.text[self.at..];
                let len = rest
                    .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')))
                    .unwrap_or(rest.len());
                let token = &rest[..len];
                self.at += len;
                match token {
                    "null" => Ok(LearningValue::Null),
                    "true" => Ok(LearningValue::Bool(true)),
                    "false" => Ok(LearningValue::Bool(false)),
                    _ if token.contains(['.', 'e', 'E']) => {
                        token.parse().map(LearningValue::Float).map_err(|_| "invalid number".into())
                    }
                    _ => token
                        .parse()
                        .map(LearningValue::Int)
                        .or_else(|_| token.parse().map(LearningValue::UInt))
                        .map_err(|_| "integer outside 64 bits".into()),
                }
            }
        }
    }
}

/// An object key, borrowed unless it holds an escape.
struct KeySeed;

impl<'de> DeserializeSeed<'de> for KeySeed {
    type Value = Cow<'de, str>;
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_str(self)
    }
}

impl<'de> Visitor<'de> for KeySeed {
    type Value = Cow<'de, str>;
    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("an object key")
    }
    fn visit_borrowed_str<E>(self, key: &'de str) -> Result<Self::Value, E> {
        Ok(Cow::Borrowed(key))
    }
    fn visit_str<E>(self, key: &str) -> Result<Self::Value, E> {
        Ok(Cow::Owned(key.to_owned()))
    }
}

/// Read the wanted keys of one object and skip every other value unparsed.
/// A repeated key keeps its last value, as Python's decoder does.
fn read_slots<'de, A: MapAccess<'de>>(
    map: &mut A,
    len: usize,
    find: impl Fn(&str) -> Option<(usize, Shape)>,
) -> Result<(Vec<Option<LearningValue<'de>>>, bool), A::Error> {
    let mut slots = vec![None; len];
    let mut empty = true;
    while let Some(key) = map.next_key_seed(KeySeed)? {
        empty = false;
        match find(&key) {
            Some((slot, shape)) => slots[slot] = Some(map.next_value_seed(shape)?),
            None => {
                map.next_value::<IgnoredAny>()?;
            }
        }
    }
    Ok((slots, empty))
}

impl<'de> DeserializeSeed<'de> for Shape {
    type Value = LearningValue<'de>;
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        if self == Shape::Leaf {
            let raw = <&'de serde_json::value::RawValue>::deserialize(deserializer)?;
            return Leaf::parse(raw.get()).map_err(serde::de::Error::custom);
        }
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Shape {
    type Value = LearningValue<'de>;
    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("an object or null")
    }
    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(LearningValue::Null)
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let keys = self.keys();
        let (slots, empty) = read_slots(&mut map, keys.len(), |key| {
            keys.iter().position(|(name, _)| *name == key).map(|slot| (slot, keys[slot].1))
        })?;
        self.finish(slots, empty).map_err(serde::de::Error::custom)
    }
}

struct RowVisitor<'f>(&'f [String]);

impl<'de> Visitor<'de> for RowVisitor<'_> {
    type Value = Vec<Option<LearningValue<'de>>>;
    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("an outcome row object")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let find = |key: &str| self.0.iter().position(|f| f == key).map(|slot| (slot, Shape::top(key)));
        Ok(read_slots(&mut map, self.0.len(), find)?.0)
    }
}

/// One row of a learning window.
#[derive(Debug, PartialEq)]
pub enum LearningRow<'a> {
    /// A `record` or `lifecycle` event cut down to the requested fields, in their order.
    Event(Vec<(&'a str, LearningValue<'a>)>),
    /// Any other valid row (defect, metadata, legacy): the caller decodes it whole.
    Whole(&'a str),
}

/// Limits a skipped value must stay within. Python decodes the whole row, so it
/// raises on a huge integer or deep nesting even in a field the selector drops.
/// The digit bound is the lowest limit Python can be set to (its default is
/// 4300); the depth bound is far below any supported recursion limit. Real rows
/// nest 9 deep. Digits and brackets inside strings may refuse a row too, which
/// only costs the caller its own decode.
const LEARNING_MAX_DIGITS: usize = 640;
const LEARNING_MAX_DEPTH: usize = 256;

fn within_python_limits(line: &str) -> bool {
    let bytes = line.as_bytes();
    // A longer digit run must cover one of these positions.
    let digits_ok = (0..bytes.len()).step_by(LEARNING_MAX_DIGITS).all(|at| {
        let before = bytes[..at].iter().rev().take_while(|b| b.is_ascii_digit()).count();
        let after = bytes[at..].iter().take_while(|b| b.is_ascii_digit()).count();
        after == 0 || before + after <= LEARNING_MAX_DIGITS
    });
    if !digits_ok {
        return false;
    }
    if memchr::memchr2_iter(b'[', b'{', bytes).nth(LEARNING_MAX_DEPTH).is_none() {
        return true; // Too few brackets to nest that deep.
    }
    let (mut depth, mut in_string, mut escaped) = (0usize, false, false);
    for &byte in bytes {
        match byte {
            _ if escaped => escaped = false,
            b'\\' if in_string => escaped = true,
            b'"' => in_string = !in_string,
            _ if in_string => {}
            b'[' | b'{' => {
                depth += 1;
                if depth > LEARNING_MAX_DEPTH {
                    return false;
                }
            }
            b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    true
}

/// Project one row as FH's `worker_routing._learning_event` does. `Err` means
/// this reader cannot reproduce the Python result exactly and the caller must
/// use its own decoder.
pub fn learning_row<'a>(line: &'a str, fields: &'a [String]) -> Result<LearningRow<'a>, String> {
    if !line.trim_start().starts_with('{') {
        return Ok(LearningRow::Whole(line));
    }
    if !within_python_limits(line) {
        return Err("a number or nesting may exceed Python's decoder limits".into());
    }
    let mut source = serde_json::Deserializer::from_str(line);
    let slots = source
        .deserialize_map(RowVisitor(fields))
        .and_then(|slots| source.end().map(|()| slots))
        .map_err(|e| e.to_string())?;
    let text = |name: &str| match fields.iter().position(|f| f == name).map(|i| &slots[i]) {
        Some(Some(LearningValue::Str(text))) => text.as_ref(),
        _ => "",
    };
    if text("eventId").is_empty() || !matches!(text("event"), "record" | "lifecycle") {
        return Ok(LearningRow::Whole(line));
    }
    Ok(LearningRow::Event(
        fields.iter().zip(slots).filter_map(|(field, value)| Some((field.as_str(), value?))).collect(),
    ))
}

/// Project every non-empty row of a window, oldest first.
pub fn learning_rows<'a>(text: &'a str, fields: &'a [String]) -> Result<Vec<LearningRow<'a>>, String> {
    text.split('\n').filter(|line| !line.is_empty()).map(|line| learning_row(line, fields)).collect()
}

#[cfg(feature = "extension-module")]
fn learning_value_to_py<'py>(py: Python<'py>, value: &LearningValue) -> PyResult<Bound<'py, PyAny>> {
    use pyo3::types::{PyBool, PyDict, PyList, PyString};
    Ok(match value {
        LearningValue::Null => py.None().into_bound(py),
        LearningValue::Bool(v) => PyBool::new(py, *v).to_owned().into_any(),
        LearningValue::Int(v) => v.into_pyobject(py)?.into_any(),
        LearningValue::UInt(v) => v.into_pyobject(py)?.into_any(),
        LearningValue::Float(v) => v.into_pyobject(py)?.into_any(),
        LearningValue::Str(v) => PyString::new(py, v).into_any(),
        LearningValue::List(items) => {
            let list = PyList::empty(py);
            for item in items {
                list.append(learning_value_to_py(py, item)?)?;
            }
            list.into_any()
        }
        LearningValue::Map(entries) => {
            let dict = PyDict::new(py);
            for (key, item) in entries {
                dict.set_item(PyString::intern(py, key), learning_value_to_py(py, item)?)?;
            }
            dict.into_any()
        }
    })
}

/// Read the same window as `tail_window(path, end=end, max_bytes=max_bytes, lines=lines)`
/// and return `(meta, rows)`, oldest first. A `record`/`lifecycle` row is a dict holding
/// only `fields`; any other valid row is its undecoded `str`. Raises `ValueError` when a
/// row is malformed or cannot be reproduced exactly: decode that window in Python.
#[cfg(feature = "extension-module")]
#[pyfunction]
fn learning_window(
    py: Python<'_>,
    path: &str,
    end: u64,
    max_bytes: usize,
    lines: usize,
    fields: Vec<String>,
) -> PyResult<(Py<PyAny>, Py<PyAny>)> {
    use pyo3::types::{PyDict, PyList, PyString};
    let window = py
        .detach(|| read_tail_bounded(Path::new(path), Some(lines), None, false, max_bytes, Some(end)))
        .map_err(map_tail_io_err)?;
    let rows = py
        .detach(|| {
            let text = std::str::from_utf8(&window.bytes).map_err(|e| e.to_string())?;
            learning_rows(text, &fields)
        })
        .map_err(pyo3::exceptions::PyValueError::new_err)?;
    let meta = PyDict::new(py);
    meta.set_item("start_offset", window.start_offset)?;
    meta.set_item("end_offset", window.end_offset)?;
    meta.set_item("max_bytes", max_bytes)?;
    meta.set_item("skipped_oversized", window.skipped_oversized)?;
    meta.set_item("ceiling_reached", window.ceiling_reached)?;
    meta.set_item("trailing_oversized", window.trailing_oversized)?;
    let list = PyList::empty(py);
    for row in &rows {
        match row {
            LearningRow::Whole(line) => list.append(PyString::new(py, line))?,
            LearningRow::Event(entries) => {
                let dict = PyDict::new(py);
                for (key, value) in entries {
                    dict.set_item(PyString::intern(py, key), learning_value_to_py(py, value)?)?;
                }
                list.append(dict)?;
            }
        }
    }
    Ok((meta.into_any().unbind(), list.into_any().unbind()))
}

// Pure framing hint: Python still decodes the directory, checks duplicate keys,
// and validates its byte ranges against the pinned file. No strings or numbers
// from serde are returned to Python.
#[cfg(any(test, feature = "extension-module"))]
#[forbid(unsafe_code)]
#[cfg_attr(feature = "extension-module", pyfunction)]
fn routing_directory_complete(text: &str) -> Option<bool> {
    if !text.starts_with('{') {
        return None;
    }
    let mut objects = serde_json::Deserializer::from_str(text).into_iter::<IgnoredAny>();
    match objects.next()? {
        Ok(_) => Some(true),
        Err(err) if err.is_eof() => Some(false),
        Err(_) => None,
    }
}

#[cfg(feature = "extension-module")]
#[pymodule]
fn _native(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add("DEFAULT_MAX_BYTES", DEFAULT_MAX_BYTES)?;
    m.add_function(wrap_pyfunction!(select_native_py, m)?)?;
    m.add_function(wrap_pyfunction!(tail_raw, m)?)?;
    m.add_function(wrap_pyfunction!(tail_window_raw, m)?)?;
    m.add_function(wrap_pyfunction!(read_forward_raw, m)?)?;
    m.add_function(wrap_pyfunction!(cli_entry, m)?)?;
    m.add_function(wrap_pyfunction!(count_newlines_raw, m)?)?;
    m.add_function(wrap_pyfunction!(learning_window, m)?)?;
    m.add_function(wrap_pyfunction!(routing_directory_complete, m)?)?;
    Ok(())
}

/// Count `\n` bytes in the first `limit` bytes of `file`, from offset 0, with
/// positioned reads. Returns `(newlines, bytes_read)`; a short count means EOF.
pub fn count_newlines_prefix(file: &File, limit: u64) -> std::io::Result<(u64, u64)> {
    const CHUNK: u64 = 1 << 20;
    let mut buf = vec![0u8; usize::try_from(CHUNK.min(limit.max(1))).unwrap_or(1 << 20)];
    let (mut offset, mut count) = (0u64, 0u64);
    while offset < limit {
        let want = usize::try_from((limit - offset).min(buf.len() as u64)).unwrap_or(buf.len());
        let got = read_once_at(file, &mut buf[..want], offset)?;
        if got == 0 {
            break;
        }
        count += memchr::memchr_iter(b'\n', &buf[..got]).count() as u64;
        offset += got as u64;
    }
    Ok((count, offset))
}

#[cfg(unix)]
fn read_once_at(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    use std::os::unix::fs::FileExt;
    loop {
        match file.read_at(buf, offset) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            other => return other,
        }
    }
}

#[cfg(windows)]
fn read_once_at(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    use std::os::windows::fs::FileExt;
    loop {
        match file.seek_read(buf, offset) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            other => return other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn routing_directory_framing_stops_at_the_object_end() {
        let directory = r#"{"결정":[0,2,[["s}","\\\""]],[],[]],"n":{}}"#;
        for (end, _) in directory.char_indices().skip(1) {
            assert_eq!(routing_directory_complete(&directory[..end]), Some(false));
        }
        assert_eq!(
            routing_directory_complete(&format!("{directory},\"batches\":{{")),
            Some(true)
        );
        assert_eq!(routing_directory_complete(r#"{"a":}"#), None);
        assert_eq!(routing_directory_complete("[1]"), None);
    }

    #[test]
    fn count_newlines_prefix_stops_at_limit_and_reports_eof() {
        let path = std::env::temp_dir().join(format!("jlogtail-count-{}.jsonl", std::process::id()));
        std::fs::write(&path, b"a\nbb\n\ncc").unwrap();
        let file = File::open(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(count_newlines_prefix(&file, 0).unwrap(), (0, 0));
        assert_eq!(count_newlines_prefix(&file, 2).unwrap(), (1, 2));
        assert_eq!(count_newlines_prefix(&file, 6).unwrap(), (3, 6));
        assert_eq!(count_newlines_prefix(&file, 100).unwrap(), (3, 8));
    }

    // The reference tail treats a user message without a representable content
    // array as a barrier; skipping it would let the scan cross a gap.
    #[test]
    fn user_message_without_content_is_a_barrier() {
        for payload in [
            json!({"type": "message", "role": "user"}),
            json!({"type": "message", "role": "user", "content": "plain"}),
            json!({"type": "message", "role": "user", "content": []}),
        ] {
            let row = json!({"type": "response_item", "payload": payload});
            assert_eq!(classify(&row), "barrier", "{row}");
        }
        let assistant = json!({"type": "response_item",
            "payload": {"type": "message", "role": "assistant"}});
        assert_eq!(classify(&assistant), "skip");
    }

    // `json.loads` reads bytes and skips a UTF-8 BOM; serde_json rejects it.
    #[test]
    fn bom_prefixed_record_parses() {
        assert!(parse_line(b"\xef\xbb\xbf{\"a\":1}").is_ok());
        assert!(parse_line(b"{\"a\":1}").is_ok());
        assert!(parse_line(b"{").is_err());
    }

    fn scratch_file(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "jlogtail-test-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("t.jsonl")
    }

    fn read_from(path: &Path, offset: u64) -> Vec<u8> {
        use std::io::{Read, Seek, SeekFrom};
        let mut file = File::open(path).unwrap();
        file.seek(SeekFrom::Start(offset)).unwrap();
        let mut out = Vec::new();
        file.read_to_end(&mut out).unwrap();
        out
    }

    // Follow must keep the record prefix that is already in the file; resuming
    // at EOF would emit only the part appended later.
    #[test]
    fn follow_window_keeps_an_unterminated_record() {
        let path = scratch_file("follow");
        std::fs::write(&path, b"{\"a\":").unwrap();
        let window = read_tail(&path, Some(10), None, false).unwrap();
        assert!(window.bytes.is_empty());
        assert_eq!(window.end_offset, 0);
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"1}\n").unwrap();
        assert_eq!(read_from(&path, window.end_offset), b"{\"a\":1}\n");
    }

    #[test]
    fn zero_line_window_resumes_at_the_unterminated_record() {
        let path = scratch_file("zero");
        std::fs::write(&path, b"{\"a\":1}\n{\"b\":").unwrap();
        let window = read_tail(&path, Some(0), None, false).unwrap();
        assert!(window.bytes.is_empty());
        assert_eq!(window.end_offset, 8);
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"2}\n").unwrap();
        assert_eq!(read_from(&path, window.end_offset), b"{\"b\":2}\n");
    }

    // A 65,534-byte user row puts the following oversized function output in the
    // last byte of its 64 KiB scan block, leaving only `{` of its header visible.
    fn aligned_oversized_fixture() -> Vec<u8> {
        fn row(text: &str) -> String {
            json!({"type": "response_item",
                "payload": {"type": "message", "role": "user",
                    "content": [{"text": text}]}})
            .to_string()
        }
        let base = row("OLD").len();
        let text = format!("OLD{}", "p".repeat(65534 - base));
        let mut out = row(&text).into_bytes();
        assert_eq!(out.len(), 65534);
        out.push(b'\n');
        let head = r#"{"type":"response_item","payload":{"type":"function_call_output","output":""#;
        let tail = r#""}}"#;
        out.extend_from_slice(head.as_bytes());
        out.extend(std::iter::repeat_n(b'x', 327680 - head.len() - tail.len()));
        out.extend_from_slice(tail.as_bytes());
        out.push(b'\n');
        assert_eq!(out.len(), 393216);
        out
    }

    #[test]
    fn oversized_record_at_a_block_edge_keeps_older_messages() {
        let path = scratch_file("edge");
        std::fs::write(&path, aligned_oversized_fixture()).unwrap();
        let (meta, records) = select_native(&path).unwrap();
        assert_eq!(meta["source_gap_stop"], false);
        assert_eq!(meta["skipped_overlong_nonmessage"], 1);
        assert_eq!(records.len(), 1, "{meta}");
    }

    #[test]
    fn oversized_record_at_the_file_start_is_classified_from_byte_zero() {
        let path = scratch_file("start");
        let fixture = aligned_oversized_fixture();
        std::fs::write(&path, &fixture[65535..]).unwrap();
        let (meta, records) = select_native(&path).unwrap();
        assert_eq!(meta["source_gap_stop"], false);
        assert_eq!(meta["skipped_overlong_nonmessage"], 1);
        assert!(records.is_empty(), "{meta}");
    }

    #[test]
    fn read_tail_bounded_rejects_zero_ceiling() {
        let path = scratch_file("zero-cap");
        std::fs::write(&path, b"{\"a\":1}\n").unwrap();
        let err = read_tail_bounded(&path, Some(1), None, false, 0, None).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn read_tail_bounded_caps_lines_window_at_max_bytes() {
        let path = scratch_file("lines-cap");
        let row = "{\"msg\":\"0123456789\"}\n";
        let content = row.repeat(20);
        std::fs::write(&path, content.as_bytes()).unwrap();
        let window = read_tail_bounded(&path, Some(20), None, false, 50, None).unwrap();
        assert!(window.ceiling_reached);
        assert_eq!(window.skipped_oversized, 0);
        assert!(!window.trailing_oversized);
        assert!(window.bytes.len() <= 50);
        assert_eq!(window.bytes, row.repeat(2).as_bytes());
        assert_eq!(window.end_offset, content.len() as u64);
    }

    #[test]
    fn read_tail_bounded_skips_oversized_complete_record() {
        let path = scratch_file("oversized-complete");
        let small = b"{\"ok\":1}\n";
        let mut content = small.to_vec();
        content.extend_from_slice(format!("{{\"big\":\"{}\"}}\n", "x".repeat(200)).as_bytes());
        std::fs::write(&path, &content).unwrap();
        let window = read_tail_bounded(&path, Some(10), None, false, 64, None).unwrap();
        assert!(window.bytes.is_empty());
        assert!(window.ceiling_reached);
        assert_eq!(window.skipped_oversized, 1);
        assert!(!window.trailing_oversized);
        assert_eq!(window.end_offset, content.len() as u64);
    }

    #[test]
    fn read_tail_bounded_skips_oversized_incomplete_trailing_record() {
        let path = scratch_file("oversized-trailing");
        let mut content = b"{\"ok\":1}\n".to_vec();
        content.extend_from_slice(format!("{{\"big\":\"{}", "x".repeat(200)).as_bytes());
        std::fs::write(&path, &content).unwrap();
        let window = read_tail_bounded(&path, Some(10), None, false, 64, None).unwrap();
        assert!(window.bytes.is_empty());
        assert!(window.ceiling_reached);
        assert_eq!(window.skipped_oversized, 1);
        assert!(window.trailing_oversized);
        assert_eq!(window.end_offset, content.len() as u64);
    }

    #[test]
    fn read_tail_bounded_caps_byte_window_and_drops_partial_first() {
        let path = scratch_file("bytes-cap");
        let r1 = b"{\"id\":1,\"pad\":\"aaaaaaaaaa\"}\n";
        let r2 = b"{\"id\":2}\n";
        let mut content = Vec::new();
        content.extend_from_slice(r1);
        content.extend_from_slice(r2);
        std::fs::write(&path, &content).unwrap();
        let window = read_tail_bounded(&path, None, Some(1000), false, 20, None).unwrap();
        assert!(window.ceiling_reached);
        assert_eq!(window.bytes, r2);
        assert_eq!(window.end_offset, content.len() as u64);
    }

    #[test]
    fn end_mid_row_drops_that_row_and_reports_offsets() {
        let path = scratch_file("end-mid-row");
        let content = b"{\"n\":1}\n{\"n\":2}\n{\"n\":3}\n";
        std::fs::write(&path, content).unwrap();
        let size = content.len() as u64;
        // One byte before the file end still lands inside the third row.
        let window = read_tail_bounded(&path, Some(10), None, false, DEFAULT_MAX_BYTES, Some(size - 1)).unwrap();
        assert_eq!(window.bytes, b"{\"n\":1}\n{\"n\":2}\n");
        assert_eq!(window.end_offset, size - 8);
        assert_eq!(window.start_offset, 0);
    }

    #[test]
    fn end_after_a_newline_includes_the_row_ending_there() {
        let path = scratch_file("end-boundary");
        let content = b"{\"n\":1}\n{\"n\":2}\n{\"n\":3}\n";
        std::fs::write(&path, content).unwrap();
        let size = content.len() as u64;
        let r1_end = 8;
        let window = read_tail_bounded(&path, Some(10), None, false, DEFAULT_MAX_BYTES, Some(r1_end)).unwrap();
        assert_eq!(window.bytes, b"{\"n\":1}\n");
        assert_eq!(window.start_offset, 0);
        assert_eq!(window.end_offset, r1_end);
        let window = read_tail_bounded(&path, Some(10), None, false, DEFAULT_MAX_BYTES, Some(size)).unwrap();
        assert_eq!(window.bytes, content);
        assert_eq!(window.start_offset, 0);
        assert_eq!(window.end_offset, size);
    }

    // `start_offset` lets a caller page backwards: cursor = size, then
    // cursor = start_offset until it stops moving or reaches 0.
    #[test]
    fn start_offset_supports_a_reverse_scan() {
        let path = scratch_file("end-reverse");
        let content = b"{\"n\":1}\n{\"n\":2}\n{\"n\":3}\n";
        std::fs::write(&path, content).unwrap();
        let size = content.len() as u64;
        // lines mode
        let window = read_tail_bounded(&path, Some(2), None, false, DEFAULT_MAX_BYTES, Some(size)).unwrap();
        assert_eq!(window.bytes, b"{\"n\":2}\n{\"n\":3}\n");
        assert_eq!(window.start_offset, 8);
        assert_eq!(window.end_offset, size);
        // byte_window mode
        let window = read_tail_bounded(&path, None, Some(16), false, DEFAULT_MAX_BYTES, Some(size)).unwrap();
        assert_eq!(window.bytes, b"{\"n\":2}\n{\"n\":3}\n");
        assert_eq!(window.start_offset, 8);
        assert_eq!(window.end_offset, size);
        // one row per window visits every row, newest first, and stops at 0
        let mut cursor = size;
        let mut newest_first: Vec<String> = Vec::new();
        while cursor > 0 {
            let window = read_tail_bounded(&path, Some(1), None, false, DEFAULT_MAX_BYTES, Some(cursor)).unwrap();
            newest_first.extend(decode_rows(&window.bytes, Decode::Strict).unwrap());
            let next = window.start_offset;
            assert!(next < cursor, "cursor must move: {cursor} -> {next}");
            cursor = next;
        }
        newest_first.reverse();
        assert_eq!(newest_first, vec!["{\"n\":1}", "{\"n\":2}", "{\"n\":3}"]);
    }

    // A single record that can never fit the ceiling parks the cursor at the
    // end, so a reverse scan observes start_offset == end_offset and stops.
    #[test]
    fn reverse_scan_terminates_when_the_single_row_exceeds_max_bytes() {
        let path = scratch_file("end-oversized");
        let row = format!("{{\"big\":\"{}\"}}\n", "x".repeat(200));
        std::fs::write(&path, row.as_bytes()).unwrap();
        let size = row.len() as u64;
        let window = read_tail_bounded(&path, Some(10), None, false, 64, Some(size)).unwrap();
        assert!(window.bytes.is_empty());
        assert_eq!(window.skipped_oversized, 1);
        assert!(window.ceiling_reached);
        assert_eq!(window.start_offset, window.end_offset);
    }

    #[test]
    fn end_beyond_size_is_rejected_and_end_zero_is_empty() {
        let path = scratch_file("end-bounds");
        std::fs::write(&path, b"{\"n\":1}\n").unwrap();
        let err = read_tail_bounded(&path, Some(1), None, false, DEFAULT_MAX_BYTES, Some(9)).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        let window = read_tail_bounded(&path, Some(1), None, false, DEFAULT_MAX_BYTES, Some(0)).unwrap();
        assert!(window.bytes.is_empty());
        assert_eq!(window.start_offset, 0);
        assert_eq!(window.end_offset, 0);
    }

    #[test]
    fn decode_row_modes_handle_invalid_utf8() {
        let bad = b"{\"a\":\"b\xff\xfead\"}";
        assert!(decode_row(bad, Decode::Strict).is_err());
        assert_eq!(decode_row(bad, Decode::Replace).unwrap(), "{\"a\":\"b\u{fffd}\u{fffd}ad\"}");
        assert_eq!(decode_row(bad, Decode::Ignore).unwrap(), "{\"a\":\"bad\"}");
        let good = "{\"a\":\"한글\"}".as_bytes();
        for mode in [Decode::Strict, Decode::Replace, Decode::Ignore] {
            assert_eq!(decode_row(good, mode).unwrap(), "{\"a\":\"한글\"}");
        }
        // a multibyte character cut in half is one invalid subpart, as in Python
        assert_eq!(decode_row(b"x\xea\xb0y", Decode::Replace).unwrap(), "x\u{fffd}y");
        assert_eq!(decode_row(b"x\xea\xb0y", Decode::Ignore).unwrap(), "xy");
        assert!(Decode::parse("bogus").is_none());
    }

    // raw=True rows are the exact file bytes: valid UTF-8 rows match the decoded
    // text, invalid bytes survive untouched, empty lines are dropped.
    #[test]
    fn row_bytes_matches_decoding_and_preserves_invalid_utf8() {
        let content = b"{\"id\":1}\n{\"id\":2,\"t\":\"m\xffid\"}\n{\"id\":3,\"t\":\"\xed\x95\x9c\xea\xb8\x80\"}\n\n";
        let rows = row_bytes(content);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0], b"{\"id\":1}");
        assert_eq!(rows[1], b"{\"id\":2,\"t\":\"m\xffid\"}");
        assert_eq!(rows[2], "{\"id\":3,\"t\":\"한글\"}".as_bytes());
        // valid rows equal the strict decode, byte for byte
        assert_eq!(rows[0], decode_row(rows[0], Decode::Strict).unwrap().as_bytes());
        assert_eq!(rows[2], decode_row(rows[2], Decode::Strict).unwrap().as_bytes());
        // the damaged row cannot decode strictly but its bytes pass through unchanged
        assert!(decode_row(rows[1], Decode::Strict).is_err());
        assert_eq!(
            decode_row(rows[1], Decode::Replace).unwrap(),
            "{\"id\":2,\"t\":\"m\u{fffd}id\"}"
        );
        assert_eq!(rows[1].to_vec(), b"{\"id\":2,\"t\":\"m\xffid\"}".to_vec());
    }

    fn identity_with(size: u64, mtime_ns: i64, inode: u64) -> SnapshotIdentity {
        SnapshotIdentity {
            file_id: file_id::FileId::new_inode(1, inode),
            size,
            mtime_ns,
        }
    }

    // Append: a cursor read returns only the new rows and advances to EOF.
    #[test]
    fn read_forward_reads_appends_and_advances_the_cursor() {
        let path = scratch_file("forward-append");
        std::fs::write(&path, b"{\"a\":1}\n{\"b\":2}\n").unwrap();
        let first = read_forward(&path, 0, DEFAULT_MAX_BYTES).unwrap();
        assert!(first.identity_ok, "{first:?}");
        assert_eq!(first.bytes, b"{\"a\":1}\n{\"b\":2}\n");
        assert_eq!(first.new_offset, 16);
        assert!(!first.ceiling_reached);
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"{\"c\":3}\n").unwrap();
        drop(file);
        let second = read_forward(&path, first.new_offset, DEFAULT_MAX_BYTES).unwrap();
        assert!(second.identity_ok, "{second:?}");
        assert_eq!(second.bytes, b"{\"c\":3}\n");
        assert_eq!(second.new_offset, 24);
        // A cursor at EOF is a cheap no-op poll.
        let idle = read_forward(&path, second.new_offset, DEFAULT_MAX_BYTES).unwrap();
        assert!(idle.identity_ok);
        assert!(idle.bytes.is_empty());
        assert_eq!(idle.new_offset, second.new_offset);
    }

    // Partial final row: the cursor holds before it, and the completed row
    // arrives on the next read from the same cursor.
    #[test]
    fn read_forward_holds_an_unterminated_trailing_row() {
        let path = scratch_file("forward-partial");
        std::fs::write(&path, b"{\"a\":1}\n{\"b\":").unwrap();
        let first = read_forward(&path, 0, DEFAULT_MAX_BYTES).unwrap();
        assert!(first.identity_ok, "{first:?}");
        assert_eq!(first.bytes, b"{\"a\":1}\n");
        assert_eq!(first.new_offset, 8);
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"2}\n").unwrap();
        drop(file);
        let second = read_forward(&path, first.new_offset, DEFAULT_MAX_BYTES).unwrap();
        assert!(second.identity_ok, "{second:?}");
        assert_eq!(second.bytes, b"{\"b\":2}\n");
        assert_eq!(second.new_offset, 16);
    }

    // A cursor that lands inside a record behaves like a byte window: the
    // partial first row is dropped and the cursor advances past its newline.
    #[test]
    fn read_forward_drops_a_partial_first_row_off_boundary() {
        let path = scratch_file("forward-boundary");
        std::fs::write(&path, b"{\"long\":1}\n{\"b\":2}\n").unwrap();
        let result = read_forward(&path, 5, DEFAULT_MAX_BYTES).unwrap();
        assert!(result.identity_ok, "{result:?}");
        assert_eq!(result.bytes, b"{\"b\":2}\n");
        assert_eq!(result.new_offset, result.size);
    }

    // A record that cannot complete inside the window parks the cursor and is
    // reported instead of being returned in pieces.
    #[test]
    fn read_forward_flags_a_record_spanning_the_window() {
        let path = scratch_file("forward-span");
        let row = format!("{{\"big\":\"{}\"}}\n", "x".repeat(200));
        std::fs::write(&path, row.as_bytes()).unwrap();
        let result = read_forward(&path, 0, 64).unwrap();
        assert!(result.identity_ok, "{result:?}");
        assert!(result.bytes.is_empty());
        assert!(result.ceiling_reached);
        assert_eq!(result.skipped_oversized, 1);
        assert_eq!(result.new_offset, 0);
    }

    // Truncation: a rotated file that is smaller than the saved offset gets a
    // truncation answer with a 0 cursor, never rows guessed from a new file.
    #[test]
    fn read_forward_answers_truncation_when_the_file_shrinks_below_the_cursor() {
        let path = scratch_file("forward-truncate");
        std::fs::write(&path, b"{\"a\":1}\n{\"b\":2}\n").unwrap();
        let first = read_forward(&path, 0, DEFAULT_MAX_BYTES).unwrap();
        assert!(first.identity_ok);
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, b"{\"x\":9}\n").unwrap();
        let second = read_forward(&path, first.new_offset, DEFAULT_MAX_BYTES).unwrap();
        assert!(!second.identity_ok, "{second:?}");
        assert!(second.truncated);
        assert!(!second.rotated);
        assert!(second.bytes.is_empty());
        assert_eq!(second.new_offset, 0);
    }

    // Rotation with a new inode: no rows, the cursor stays put for the caller
    // to rescan, and the answer names rotation.
    #[test]
    fn read_forward_rotation_new_inode_reports_no_rows() {
        let before = identity_with(100, 1000, 7);
        let opened = before;
        let mut after = before;
        after.file_id = file_id::FileId::new_inode(1, 8);
        let result = forward_read_result(&before, &opened, &after, 10, b"{\"a\":1}\n", true, DEFAULT_MAX_BYTES);
        assert!(!result.identity_ok, "{result:?}");
        assert!(result.rotated);
        assert!(!result.truncated);
        assert!(!result.changed);
        assert!(result.bytes.is_empty());
        assert_eq!(result.new_offset, 10);
    }

    // An mtime move without a file-ID change is a change, not a rotation.
    #[test]
    fn read_forward_moved_mtime_is_a_change_not_a_rotation() {
        let before = identity_with(100, 1000, 7);
        let opened = before;
        let after = identity_with(100, 2000, 7);
        let result = forward_read_result(&before, &opened, &after, 10, b"{\"a\":1}\n", true, DEFAULT_MAX_BYTES);
        assert!(!result.identity_ok, "{result:?}");
        assert!(!result.rotated);
        assert!(!result.truncated);
        assert!(result.changed);
        assert!(result.bytes.is_empty());
        assert_eq!(result.new_offset, 10);
    }

    // Growth between the before snapshot and the read is reported as a change.
    #[test]
    fn read_forward_growth_between_snapshots_is_a_change() {
        let before = identity_with(100, 1000, 7);
        let opened = before;
        let after = identity_with(120, 1000, 7);
        let result = forward_read_result(&before, &opened, &after, 10, b"{\"a\":1}\n", true, DEFAULT_MAX_BYTES);
        assert!(!result.identity_ok, "{result:?}");
        assert!(result.changed);
        assert!(!result.truncated);
    }

    // A shrink during the read is a truncation answer, not guessed rows.
    #[test]
    fn read_forward_shrink_during_read_is_truncation() {
        let before = identity_with(100, 1000, 7);
        let opened = before;
        let after = identity_with(40, 1000, 7);
        let result = forward_read_result(&before, &opened, &after, 10, b"{\"a\":1}\n", true, DEFAULT_MAX_BYTES);
        assert!(!result.identity_ok, "{result:?}");
        assert!(result.truncated);
        assert_eq!(result.new_offset, 10);
    }

    // Invalid UTF-8 follows the decode mode exactly like the tail reader.
    #[test]
    fn read_forward_decodes_with_the_errors_mode() {
        let path = scratch_file("forward-decode");
        std::fs::write(&path, b"{\"a\":\"x\xff\"}\n").unwrap();
        let result = read_forward(&path, 0, DEFAULT_MAX_BYTES).unwrap();
        assert!(result.identity_ok);
        assert!(decode_rows(&result.bytes, Decode::Strict).is_err());
        assert_eq!(
            decode_rows(&result.bytes, Decode::Replace).unwrap(),
            vec!["{\"a\":\"x\u{fffd}\"}".to_string()]
        );
        assert_eq!(
            decode_rows(&result.bytes, Decode::Ignore).unwrap(),
            vec!["{\"a\":\"x\"}".to_string()]
        );
    }

    // Zero ceiling is rejected like the tail reader.
    #[test]
    fn read_forward_rejects_zero_ceiling() {
        let path = scratch_file("forward-zero-cap");
        std::fs::write(&path, b"{\"a\":1}\n").unwrap();
        let err = read_forward(&path, 0, 0).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn invalid_utf8_in_middle_and_last_row_follows_the_mode() {
        let path = scratch_file("invalid-utf8");
        let mut content = Vec::new();
        content.extend_from_slice(b"{\"id\":1}\n{\"id\":2,\"t\":\"m\xffid\"}\n{\"id\":3,\"t\":\"la\xc3st\"}\n");
        std::fs::write(&path, &content).unwrap();
        let window = read_tail_bounded(&path, Some(10), None, false, DEFAULT_MAX_BYTES, None).unwrap();
        assert!(decode_rows(&window.bytes, Decode::Strict).is_err());
        let replaced = decode_rows(&window.bytes, Decode::Replace).unwrap();
        assert_eq!(replaced.len(), 3);
        assert_eq!(replaced[0], "{\"id\":1}");
        assert_eq!(replaced[1], "{\"id\":2,\"t\":\"m\u{fffd}id\"}");
        assert_eq!(replaced[2], "{\"id\":3,\"t\":\"la\u{fffd}st\"}");
        let ignored = decode_rows(&window.bytes, Decode::Ignore).unwrap();
        assert_eq!(ignored[1], "{\"id\":2,\"t\":\"mid\"}");
        assert_eq!(ignored[2], "{\"id\":3,\"t\":\"last\"}");
        // damage only in the last row still fails strict and survives replace
        let last_only = b"{\"id\":1}\n{\"id\":2,\"t\":\"x\xff\"}\n";
        assert!(decode_rows(last_only, Decode::Strict).is_err());
        assert_eq!(decode_rows(last_only, Decode::Replace).unwrap().len(), 2);
    }

    fn learning_fields() -> Vec<String> {
        ["event", "eventId", "state", "routing", "measurements", "executionHistory", "settledFacts"]
            .map(String::from)
            .to_vec()
    }

    #[test]
    fn learning_row_keeps_only_the_selector_fields() {
        let fields = learning_fields();
        let line = r#"{"eventId":"e","event":"record","noise":{"a":[1,2]},"routing":{"selection":{"request":"big","selected":{"effort":"high","model":"m"}}},"measurements":{"x":1},"executionHistory":{"complete":true,"attempts":[{"startedAt":1.5,"z":0},7]},"settledFacts":{"kind":"06","other":1,"routing":{}}}"#;
        let LearningRow::Event(row) = learning_row(line, &fields).unwrap() else { panic!("not projected") };
        use LearningValue::{Bool, Float, List, Map, Null, Str};
        let get = |name: &str| row.iter().find(|(key, _)| *key == name).map(|(_, value)| value.clone());
        assert_eq!(row.iter().map(|(key, _)| *key).collect::<Vec<_>>(),
            ["event", "eventId", "routing", "measurements", "executionHistory", "settledFacts"]);
        assert_eq!(get("routing"), Some(Map(vec![("selection".into(), Map(vec![("selected".into(), Map(vec![
            ("modelRevision".into(), Null), ("effort".into(), Str("high".into())),
            ("harness".into(), Null), ("providerRoute".into(), Null)]))]))])));
        assert_eq!(get("measurements"), Some(Map(vec![("reportAnchor".into(), Null)])));
        assert_eq!(get("executionHistory"), Some(Map(vec![("complete".into(), Bool(true)),
            ("attempts".into(), List(vec![Map(vec![("startedAt".into(), Float(1.5)), ("failureCause".into(), Null)])]))])));
        assert_eq!(get("settledFacts"), Some(Map(vec![("kind".into(), Str("06".into()))])));
    }

    #[test]
    fn learning_row_hands_back_rows_it_must_not_trim() {
        let fields = learning_fields();
        for line in [r#"{"event":"record"}"#, r#"{"event":"reopen","eventId":"d"}"#, r#"{"event":"record","eventId":7}"#, "[]"] {
            assert_eq!(learning_row(line, &fields), Ok(LearningRow::Whole(line)), "{line}");
        }
    }

    #[test]
    fn learning_row_refuses_what_it_cannot_reproduce() {
        let fields = learning_fields();
        for tail in [r#""state":"\ud800""#, r#""state":99999999999999999999"#, r#""state":NaN"#, r#""routing":"x""#,
            r#""executionHistory":{"attempts":{"a":1}}"#, r#""state":"#] {
            let line = format!(r#"{{"event":"record","eventId":"e",{tail}}}"#);
            assert!(learning_row(&line, &fields).is_err(), "{line}");
        }
        assert!(learning_row(r#"{"event":"record","eventId":"e"} x"#, &fields).is_err());
    }

    // Python raises on these even though the selector drops the field.
    #[test]
    fn learning_row_refuses_ignored_values_python_cannot_decode() {
        let fields = learning_fields();
        let row = |junk: &str| format!(r#"{{"event":"record","eventId":"e","junk":{junk}}}"#);
        let nested = |depth: usize| format!("{}{}", "[".repeat(depth), "]".repeat(depth));
        let request = |value: &str| format!(r#"{{"event":"record","eventId":"e","routing":{{"selection":{{"request":{value}}}}}}}"#);
        for line in [row(&"9".repeat(5000)), row(&format!("-{}", "9".repeat(4301))), row(&"9".repeat(641)), request(&"9".repeat(5000)),
            row(&nested(10_000)), request(&nested(10_000)), row(&nested(256))] {
            assert!(learning_row(&line, &fields).is_err(), "{}", &line[..60]);
        }
        // Shallow rows with many brackets, brackets in strings and 640 digits still pass.
        for line in [row(&"9".repeat(640)), row(&nested(255)), row(&format!("[{}[]]", "[],".repeat(2000))),
            row(&format!(r#""\"{}""#, "[".repeat(2000)))] {
            assert!(matches!(learning_row(&line, &fields), Ok(LearningRow::Event(_))), "{}", &line[..60]);
        }
    }
}
