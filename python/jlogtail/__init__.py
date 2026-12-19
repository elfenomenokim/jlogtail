"""Bounded JSON Lines tailing backed by Rust."""
import json
import os
import warnings
from ._native import DEFAULT_MAX_BYTES
from ._native import count_newlines_raw as _count_newlines_raw
from ._native import learning_window as _learning_window_raw
from ._native import read_forward_raw as _read_forward_raw
from ._native import select_native as _select_native_raw
from ._native import tail_raw as _tail_raw
from ._native import tail_window_raw as _tail_window_raw


def tail(
    path,
    *,
    lines=10,
    byte_window=None,
    max_bytes=DEFAULT_MAX_BYTES,
    keep_partial_first=False,
    errors="strict",
    end=None,
    raw=False,
):
    """Return raw, complete JSONL rows from the last line or byte window.

    ``errors`` is ``"strict"`` (default, invalid UTF-8 raises ValueError), ``"replace"`` or ``"ignore"``.
    ``end`` treats the file as if it ended at that byte offset: the final row must end
    with a newline at ``end - 1`` (otherwise it is dropped like a trailing partial row),
    and ``end`` beyond the file size raises ``ValueError``.
    ``raw=True`` returns each row as ``bytes`` exactly as stored in the file, without
    its trailing newline and without UTF-8 decoding, so invalid bytes pass through
    unchanged; ``errors`` is then ignored.
    """
    meta_json, rows = _tail_window_raw(
        os.fspath(path), lines, byte_window, max_bytes, keep_partial_first, errors, end, raw
    )
    meta = json.loads(meta_json)
    if meta["skipped_oversized"]:
        warnings.warn(
            f"jlogtail: skipped {meta['skipped_oversized']} oversized record(s) exceeding max_bytes={meta['max_bytes']}",
            RuntimeWarning,
            stacklevel=2,
        )
    elif meta["ceiling_reached"]:
        warnings.warn(
            f"jlogtail: tail window capped at max_bytes={meta['max_bytes']}",
            RuntimeWarning,
            stacklevel=2,
        )
    return rows


def tail_window(
    path,
    *,
    lines=10,
    byte_window=None,
    max_bytes=DEFAULT_MAX_BYTES,
    keep_partial_first=False,
    errors="strict",
    end=None,
    raw=False,
    blob=False,
):
    """Return bounded tail metadata and raw, complete JSONL rows. ``errors`` as in ``tail``.

    ``meta`` carries ``start_offset`` (the byte offset of the first returned row,
    equal to ``end_offset`` when no rows) so a reverse scan can continue with
    ``end=meta["start_offset"]``. ``raw=True`` returns ``bytes`` rows as in ``tail``.
    ``blob=True`` returns ``(meta, data)`` where ``data`` is ONE ``bytes`` object
    holding exactly the selected complete rows, each with its trailing ``\n`` —
    ``b"".join(row + b"\n" for row in raw_rows)`` — built without per-row
    objects; nothing is decoded, so ``errors`` and ``raw`` are ignored on the
    blob path.
    """
    meta_json, payload = _tail_window_raw(
        os.fspath(path), lines, byte_window, max_bytes, keep_partial_first, errors, end, raw, blob
    )
    return json.loads(meta_json), payload


def read_forward(path, *, offset=0, max_bytes=DEFAULT_MAX_BYTES, errors="strict", raw=False, blob=False):
    """Read complete rows forward from a saved byte offset under snapshot identity.

    ``offset`` is a cursor from a previous call's ``meta["new_offset"]``; 0 reads
    from the beginning. Returns ``(meta, rows)``; ``meta["new_offset"]`` is the
    cursor to save. When ``meta["identity_ok"]`` is False the file was replaced,
    truncated below the offset, or changed during the read: ``rows`` is empty and
    ``new_offset`` is the unchanged start offset (0 when the file no longer
    reaches the saved offset), so the caller rescans instead of guessing. An
    unterminated trailing row is held: the cursor stops before it, and a later
    call returns it once the writer finishes it. ``errors`` is as in ``tail`` and
    is ignored with ``raw=True``. ``blob=True`` returns ``(meta, data)`` where
    ``data`` is ONE ``bytes`` object holding exactly the selected complete rows,
    each with its trailing ``\n``; nothing is decoded, so ``errors`` and ``raw``
    are ignored on the blob path.
    """
    meta_json, payload = _read_forward_raw(os.fspath(path), offset, max_bytes, errors, raw, blob)
    return json.loads(meta_json), payload


def select_native(path):
    """Return metadata and decoded recent Codex message objects."""
    metadata, rows = _select_native_raw(os.fspath(path))
    return json.loads(metadata), [json.loads(row) for row in rows]


def learning_window(path, end, max_bytes, lines, fields):
    """Read the window of ``tail_window(path, end=end, max_bytes=max_bytes, lines=lines)``, already decoded.

    For FH's worker selector. Returns ``(meta, rows)``, oldest first, with the
    same ``meta``. A ``record`` or ``lifecycle`` event with an ``eventId`` is a
    dict holding only ``fields``, with its routing, measurements, execution
    history and settled facts trimmed as the selector trims them. Any other row
    is its undecoded ``str``. Raises ``ValueError`` when a row is malformed or
    might not decode exactly as ``json.loads`` would: decode that window in Python.
    """
    return _learning_window_raw(os.fspath(path), end, max_bytes, lines, fields)


def count_newlines(source, limit):
    """Count newline bytes in the first `limit` bytes of a file, never reading past it.

    `source` is a path or an open binary file (POSIX: read through /dev/fd, so
    the same file is counted even if its path was replaced; the file object's
    position is not moved). Returns `(count, bytes_read)`; `bytes_read < limit`
    means the file ended first.
    """
    if isinstance(source, (str, bytes, os.PathLike)):
        return _count_newlines_raw(os.fsdecode(source), max(0, int(limit)))
    return _count_newlines_raw(f"/dev/fd/{source.fileno()}", max(0, int(limit)))


__all__ = ["DEFAULT_MAX_BYTES", "tail", "tail_window", "read_forward", "select_native", "count_newlines", "learning_window"]
