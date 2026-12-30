//! WAL reader — the replay/transport foundation for the per-run write-ahead logs
//! (PLAN §4.2 "logs survive a server outage and replay by run id", §6 record contract;
//! P2/T5). T6's replay driver and the future transport consume this module; nothing
//! here depends on the server or on git (§19).
//!
//! ## On-disk layout (PIN-DECISION, shared with `session::WalStream`)
//!
//! One run's WAL is one or more JSONL parts under
//! `<state_dir>/bridges/<bridge>/wal/`:
//!
//! - `<run_id>.jsonl` — part 1, the BASE name. Always the first part; never renamed
//!   or deleted, so consumers that read the base file (the verify.sh M0 run-record
//!   check, tooling, a first replay pass) keep working unchanged.
//! - `<run_id>.jsonl.<n>` — parts 2, 3, … in creation order (n ≥ 2, plain decimal,
//!   no leading zeros). Created when the current part reaches `policy.max_log_bytes`;
//!   a session never deletes or renames parts.
//!
//! The §6 hard cap bounds ONE PART (cap + one record line of slack — rotation is
//! checked BETWEEN records, so the record that crosses the cap stays in the part it
//! crossed), NOT the run total; run-total GC is a server-side concern (a later
//! P-task). Rationale for the append-numbered scheme over a shifting rename
//! (`.jsonl` → `.1` → `.2`): rotation never rewrites or removes on-disk data
//! (crash-atomic by construction — there is no rename window), the base-name
//! contract holds, and the reader reassembles the order deterministically below.
//! A stray `.jsonl.1` (never writer-minted) is NOT a part shape: it is ignored by
//! [`runs`] and never read.
//!
//! ## Durability scope (§4.2 — what this reader does NOT promise)
//!
//! The writer's `std::fs::File` writes are unbuffered — every record hits the
//! syscall layer as it is ingested — so per-record durability against a BRIDGE
//! crash (SIGKILL) already holds: a killed bridge loses at most the record being
//! ingested, never a phantom or a torn complete record. fsync/power-loss durability
//! is explicitly NOT promised here (§4.2 scope): the page cache carries the loss
//! window. A crash mid-write can therefore leave a TORN TAIL — which is exactly
//! what this reader is built to survive.
//!
//! ## Torn tail vs corruption (the distinction this reader pins)
//!
//! - **Torn tail — tolerated, never an error:** the LAST physical line of the LAST
//!   part may be incomplete (crash mid-write). The reader recovers every complete
//!   (newline-terminated) line before it, flags [`WalReader::truncated_tail`],
//!   reports [`WalReader::truncated_tail_bytes`], and drops the tail.
//! - **Corruption — never tolerated:** anything else malformed is a hard error: a
//!   complete line with invalid UTF-8, a NUL byte, broken JSON, a `run_id` that does
//!   not match the file's run, or a seq rewind. A torn tail in a part that is NOT
//!   the last is corruption (rotated parts are closed complete by construction).
//!   The distinction is physical: an unterminated final segment in the last part is
//!   the only damage a crash can leave that the reader accepts.
//!
//! ## Integrity checks on scan
//!
//! `seq` is monotonic NON-DECREASING across the whole run (parts included): records
//! sharing a seq are §6.1 `\r` updates, told apart by `update_idx` — the reader does
//! NOT order `update_idx` (the record contract lets it repeat or advance on the same
//! seq); seq HOLES (e.g. from a refused write, T4 W4) are tolerated. Violations are
//! errors naming part/line/seq. `record.run_id` must equal the file's run id — a
//! mislabeled or cross-written WAL never replays as this run's.
//!
//! ## File access (T4 W5 consistency)
//!
//! Every part is opened read-only with O_NOFOLLOW — the same rustix mechanism every
//! bridge write site uses (via `crate::fsutil::open_read_nofollow`): a planted
//! symlink at a WAL part is refused (ELOOP), never followed to a victim. The
//! directory listing keeps symlinked part-shaped names FLAGGED: [`runs`] never
//! offers them, while [`WalReader::open`] keeps them in the part set so the NOFOLLOW
//! open refuses them LOUDLY (an attack marker must not masquerade as "no WAL here").
//! Caller-supplied run ids pass [`validate_run_id`] (traversal gate) before any path
//! is built; bridge names pass the §4.5 slug rules (`lem_proto::validate_bridge_name`).

use lem_proto::{validate_bridge_name, LogRecord};
use std::fmt;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// What went wrong while reading (or asking about) a WAL. The variants carry the
/// part/line/seq coordinates the record contract needs: an integrity violation names
/// the seq AND the line it was found on.
#[derive(Debug)]
pub enum WalError {
    /// Refused BEFORE any path was built: bad bridge name (§4.5) or run id
    /// (traversal gate). Nothing on disk was touched.
    Refused(String),
    /// No WAL parts exist for this run id (never written, wrong id, or GC'd).
    NoParts { run_id: String },
    /// IO failure at a part — including the O_NOFOLLOW symlink refusal (ELOOP).
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    /// A newline-TERMINATED line failed validation: NUL byte, invalid UTF-8, or
    /// broken LogRecord JSON (corruption beyond the torn tail is never tolerated).
    CorruptLine { part: u32, line: u64, reason: String },
    /// A complete line parsed but violated the run contract: `run_id` mismatch or
    /// seq rewind. Names the seq and the line.
    Integrity {
        part: u32,
        line: u64,
        seq: u64,
        reason: String,
    },
    /// Two COMPLETE lines carry the SAME dedup key `(run_id, seq, update_idx)`
    /// (§4.4/§6.1) but DIFFERENT `raw` payloads — raised by the replay driver
    /// (`crate::replay`), never by [`WalReader`] itself (the reader does not
    /// dedup). Provenance says one key = one line, so which write is canonical is
    /// undecidable from the data alone: a hard error. The raws are display-truncated
    /// (`crate::replay::RAW_PREVIEW_MAX`); the coordinates, not the bytes, identify
    /// the fault.
    DedupConflict {
        seq: u64,
        update_idx: u32,
        first_raw: String,
        second_raw: String,
    },
}

impl fmt::Display for WalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WalError::Refused(why) => write!(f, "WAL path refused: {why}"),
            WalError::NoParts { run_id } => write!(f, "no WAL parts for run {run_id:?}"),
            WalError::Io { path, source } => {
                write!(f, "WAL IO error at {}: {source}", path.display())
            }
            WalError::CorruptLine { part, line, reason } => {
                write!(f, "corrupt WAL line (part {part}, line {line}): {reason}")
            }
            WalError::Integrity { part, line, seq, reason } => write!(
                f,
                "WAL integrity violation (part {part}, line {line}, seq {seq}): {reason}"
            ),
            WalError::DedupConflict {
                seq,
                update_idx,
                first_raw,
                second_raw,
            } => write!(
                f,
                "WAL dedup conflict (seq {seq}, update_idx {update_idx}): same dedup key, \
                 different payload — first {first_raw:?}, second {second_raw:?}"
            ),
        }
    }
}

impl std::error::Error for WalError {}

/// Defense-in-depth gate for CALLER-SUPPLIED run ids (P2/T5).
///
/// Trust level: run ids are minted by the bridge itself (`prepare_session`:
/// `<bridge>-<10 hex>`) and enumerated by [`runs`] — they are internal values, not
/// user input, and ids that come from the listing always pass. This gate exists so a
/// caller passing an arbitrary string (a CLI argument, a future transport payload)
/// can never turn a run id into a path traversal: empty, the relative components
/// `.`/`..`, a path separator, or a NUL byte is refused. It is deliberately NOT a
/// re-validation of the minting format — `..` embedded inside a longer name cannot
/// traverse without a separator, and is therefore allowed.
pub fn validate_run_id(run_id: &str) -> Result<(), String> {
    if run_id.is_empty() {
        return Err("run id is empty".to_string());
    }
    if run_id == "." || run_id == ".." {
        return Err("run id is a relative path component".to_string());
    }
    if run_id.contains('/') {
        return Err("run id contains a path separator".to_string());
    }
    if run_id.contains('\0') {
        return Err("run id contains a NUL byte".to_string());
    }
    Ok(())
}

/// Parse a WAL file name into `(run_id, part number)`. The writer mints exactly two
/// shapes: `<run>.jsonl` (part 1, the base) and `<run>.jsonl.<n>` with n ≥ 2 in
/// plain decimal (no leading zeros). Anything else is not a WAL part: ignored by
/// [`runs`], never read by [`WalReader::open`] (a stray `.jsonl.1` is foreign
/// residue, not a part this scheme ever created).
fn parse_part_name(name: &str) -> Option<(String, u32)> {
    if let Some(run) = name.strip_suffix(".jsonl") {
        if run.is_empty() {
            return None;
        }
        return Some((run.to_string(), 1));
    }
    const SUFFIX: &str = ".jsonl.";
    let pos = name.rfind(SUFFIX)?;
    let run = &name[..pos];
    let num = &name[pos + SUFFIX.len()..];
    if run.is_empty() || num.is_empty() {
        return None;
    }
    if !num.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if num.len() > 1 && num.starts_with('0') {
        return None; // leading zeros are not writer-minted
    }
    let no: u32 = num.parse().ok()?;
    if no < 2 {
        return None; // `.jsonl.0` / `.jsonl.1` are not part shapes
    }
    Some((run.to_string(), no))
}

/// One directory entry that parses as a WAL part name.
struct PartEntry {
    run: String,
    no: u32,
    path: PathBuf,
    /// True when the name resolves to a SYMLINK (DirEntry::file_type does NOT follow
    /// links — d_type from readdir). [`runs`] never offers these; [`WalReader::open`]
    /// keeps them in the part set so the NOFOLLOW open refuses them loudly (ELOOP).
    symlink: bool,
}

/// List every WAL part-shaped name under `wal_dir` (regular files AND symlinked
/// names, the latter flagged — see [`PartEntry`]). Other non-regular names (dirs,
/// fifos) are skipped. A missing directory is an empty listing, not an error; a
/// listing failure that is NOT "absent" surfaces as [`WalError::Io`].
fn list_part_files(wal_dir: &Path) -> Result<Vec<PartEntry>, WalError> {
    let rd = match std::fs::read_dir(wal_dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(WalError::Io {
                path: wal_dir.to_path_buf(),
                source: e,
            })
        }
    };
    let mut out = Vec::new();
    for entry in rd {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                return Err(WalError::Io {
                    path: wal_dir.to_path_buf(),
                    source: e,
                })
            }
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some((run, no)) = parse_part_name(&name) else {
            continue;
        };
        let Ok(ft) = entry.file_type() else { continue };
        let symlink = ft.is_symlink();
        if !symlink && !ft.is_file() {
            continue; // dir/fifo/etc. named like a part: not a WAL
        }
        out.push(PartEntry {
            run,
            no,
            path: entry.path(),
            symlink,
        });
    }
    Ok(out)
}

/// Size + last byte of one part, opened NOFOLLOW (the read itself re-opens).
/// `None` last byte = empty part (legal: created, nothing written yet).
fn part_tail_info(path: &Path) -> Result<(Option<u8>, u64), WalError> {
    let mut f = crate::fsutil::open_read_nofollow(path).map_err(|e| WalError::Io {
        path: path.to_path_buf(),
        source: e,
    })?;
    let size = f.seek(SeekFrom::End(0)).map_err(|e| WalError::Io {
        path: path.to_path_buf(),
        source: e,
    })?;
    if size == 0 {
        return Ok((None, 0));
    }
    f.seek(SeekFrom::End(-1)).map_err(|e| WalError::Io {
        path: path.to_path_buf(),
        source: e,
    })?;
    let mut b = [0u8; 1];
    f.read_exact(&mut b).map_err(|e| WalError::Io {
        path: path.to_path_buf(),
        source: e,
    })?;
    Ok((Some(b[0]), size))
}

/// Bytes after the LAST newline in the file = the torn-tail length. Backward chunk
/// scan (a torn tail is at most one record line, but the scan does not assume a
/// line bound). IO failure mid-scan degrades to "unknown" (0) — the flag itself was
/// already established by [`part_tail_info`].
fn torn_tail_bytes(path: &Path, size: u64) -> u64 {
    let mut f = match crate::fsutil::open_read_nofollow(path) {
        Ok(f) => f,
        Err(_) => return 0,
    };
    const CHUNK: u64 = 65_536;
    let mut buf = vec![0u8; CHUNK as usize];
    let mut pos = size;
    while pos > 0 {
        let start = pos.saturating_sub(CHUNK);
        let len = (pos - start) as usize;
        if f.seek(SeekFrom::Start(start)).is_err() || f.read_exact(&mut buf[..len]).is_err() {
            return 0;
        }
        if let Some(rel) = buf[..len].iter().rposition(|b| *b == b'\n') {
            return size - (start + rel as u64) - 1;
        }
        pos = start;
    }
    size // no newline anywhere: the WHOLE file is the torn tail
}

/// A discovered part file (open-time metadata).
#[derive(Debug)]
struct Part {
    path: PathBuf,
    /// 1 = base `<run>.jsonl`; n ≥ 2 = `<run>.jsonl.<n>` (numeric order).
    no: u32,
    size: u64,
}

/// Streaming reader over ONE run's WAL, rotation parts included, in order.
///
/// [`WalReader::open`] runs every open-time gate (name validation, part discovery,
/// NOFOLLOW, line-boundary check on all parts, torn-tail detection on the last);
/// iteration then yields the records as `Result<LogRecord, WalError>` — the first
/// corrupt/integrity error ENDS the stream (a WAL is not trustworthy past it).
/// [`WalReader::records`] drains the iterator into a Vec for callers that want the
/// whole run at once. `seq` monotonicity holds ACROSS parts (not just within one).
#[derive(Debug)]
pub struct WalReader {
    bridge: String,
    run_id: String,
    parts: Vec<Part>,
    next_part: usize,
    rd: Option<BufReader<std::fs::File>>,
    truncated_tail: bool,
    truncated_tail_bytes: u64,
    last_seq: u64,
    line_no: u64,
    finished: bool,
}

impl WalReader {
    /// Open ONE run's WAL for reading, including every rotation part in order.
    ///
    /// `state_dir` is the bridge's state root — the parent of `bridges/` (the same
    /// value `BridgePaths::state_root` holds). The bridge name passes the §4.5 slug
    /// rules and the run id the traversal gate; a run with no part files is
    /// [`WalError::NoParts`], never an empty success.
    pub fn open(state_dir: &Path, bridge: &str, run_id: &str) -> Result<WalReader, WalError> {
        if let Err(why) = validate_bridge_name(bridge) {
            return Err(WalError::Refused(format!(
                "bad bridge name {bridge:?}: {why}"
            )));
        }
        validate_run_id(run_id).map_err(WalError::Refused)?;
        let wal_dir = state_dir.join("bridges").join(bridge).join("wal");
        let all = list_part_files(&wal_dir)?;
        // Symlinked part-shaped names STAY in the set on purpose: the NOFOLLOW open
        // below refuses them loudly (ELOOP) instead of letting an attack marker
        // masquerade as "no WAL here". [`runs`] filters them out separately.
        let mut parts: Vec<Part> = all
            .into_iter()
            .filter(|e| e.run == run_id)
            .map(|e| Part {
                path: e.path,
                no: e.no,
                size: 0,
            })
            .collect();
        if parts.is_empty() {
            return Err(WalError::NoParts {
                run_id: run_id.to_string(),
            });
        }
        // Read order: base first, then numeric suffix order (NOT lexicographic —
        // `.jsonl.10` must sort after `.jsonl.9`, before `.jsonl.2` would not).
        parts.sort_by(|a, b| a.no.cmp(&b.no).then_with(|| a.path.cmp(&b.path)));

        // Open-time gates: NOFOLLOW + line-boundary check on EVERY part; torn-tail
        // detection on the LAST part only (a rotated part is closed complete by
        // construction — a torn tail anywhere else is corruption).
        let mut truncated_tail = false;
        let mut truncated_tail_bytes = 0u64;
        let last = parts.len() - 1;
        for (i, part) in parts.iter_mut().enumerate() {
            let (last_byte, size) = part_tail_info(&part.path)?;
            part.size = size;
            match last_byte {
                None => {} // empty part: no records, no tail — legal
                Some(b'\n') => {}
                Some(_) => {
                    if i != last {
                        return Err(WalError::CorruptLine {
                            part: part.no,
                            line: 0,
                            reason: format!(
                                "part {} does not end on a line boundary — torn tail outside the last part",
                                part.path.display()
                            ),
                        });
                    }
                    truncated_tail = true;
                    truncated_tail_bytes = torn_tail_bytes(&part.path, size);
                }
            }
        }
        Ok(WalReader {
            bridge: bridge.to_string(),
            run_id: run_id.to_string(),
            parts,
            next_part: 0,
            rd: None,
            truncated_tail,
            truncated_tail_bytes,
            last_seq: 0,
            line_no: 0,
            finished: false,
        })
    }

    /// The run id this reader was opened for.
    pub fn run_id(&self) -> &str {
        &self.run_id
    }

    /// The bridge (state-root child) this reader was opened for.
    pub fn bridge(&self) -> &str {
        &self.bridge
    }

    /// Number of WAL parts discovered for this run at open (1 = no rotation).
    pub fn parts(&self) -> usize {
        self.parts.len()
    }

    /// True when the LAST part ended mid-line (a crash torn tail): every complete
    /// line before it was recovered; the tail itself is dropped, never an error.
    /// Established at OPEN (backward scan), so it is valid before and after
    /// iteration.
    pub fn truncated_tail(&self) -> bool {
        self.truncated_tail
    }

    /// Bytes in the torn tail (0 when [`WalReader::truncated_tail`] is false).
    pub fn truncated_tail_bytes(&self) -> u64 {
        self.truncated_tail_bytes
    }

    /// Drain the iterator into a Vec, failing on the FIRST corrupt/integrity error
    /// (the stream is not trustworthy past it).
    pub fn records(mut self) -> Result<Vec<LogRecord>, WalError> {
        let mut out = Vec::new();
        while let Some(item) = self.next() {
            out.push(item?);
        }
        Ok(out)
    }
}

impl Iterator for WalReader {
    type Item = Result<LogRecord, WalError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.finished {
            return None;
        }
        loop {
            if self.rd.is_none() {
                if self.next_part >= self.parts.len() {
                    self.finished = true;
                    return None;
                }
                let path = self.parts[self.next_part].path.clone();
                match crate::fsutil::open_read_nofollow(&path) {
                    Ok(f) => self.rd = Some(BufReader::new(f)),
                    Err(e) => {
                        self.finished = true;
                        return Some(Err(WalError::Io { path, source: e }));
                    }
                }
                self.line_no = 0;
            }
            let part_no = self.parts[self.next_part].no;
            let mut buf = Vec::new();
            let n = match self.rd.as_mut().expect("reader just opened").read_until(b'\n', &mut buf)
            {
                Ok(n) => n,
                Err(e) => {
                    self.finished = true;
                    let path = self.parts[self.next_part].path.clone();
                    return Some(Err(WalError::Io { path, source: e }));
                }
            };
            if n == 0 {
                // part exhausted — advance to the next
                self.rd = None;
                self.next_part += 1;
                continue;
            }
            self.line_no += 1;
            if buf.last() != Some(&b'\n') {
                // Torn tail (last part only — pre-checked at open): everything
                // before it was already recovered; stop here, never error. A LIVE file
                // may have grown an unterminated record since open — flag AND count it
                // so truncated_tail()/bytes stay consistent (T5 review).
                if !self.truncated_tail {
                    self.truncated_tail_bytes = buf.len() as u64;
                }
                self.truncated_tail = true;
                self.finished = true;
                return None;
            }
            buf.pop(); // drop the '\n'
            let line = self.line_no;
            if buf.contains(&0) {
                self.finished = true;
                return Some(Err(WalError::CorruptLine {
                    part: part_no,
                    line,
                    reason: "NUL byte in a complete line".to_string(),
                }));
            }
            let s = match std::str::from_utf8(&buf) {
                Ok(s) => s,
                Err(e) => {
                    self.finished = true;
                    return Some(Err(WalError::CorruptLine {
                        part: part_no,
                        line,
                        reason: format!("invalid UTF-8: {e}"),
                    }));
                }
            };
            let rec: LogRecord = match serde_json::from_str(s) {
                Ok(r) => r,
                Err(e) => {
                    self.finished = true;
                    return Some(Err(WalError::CorruptLine {
                        part: part_no,
                        line,
                        reason: format!("not a valid LogRecord JSON line: {e}"),
                    }));
                }
            };
            if rec.run_id != self.run_id {
                self.finished = true;
                return Some(Err(WalError::Integrity {
                    part: part_no,
                    line,
                    seq: rec.seq,
                    reason: format!(
                        "record run_id {:?} != WAL run_id {:?}",
                        rec.run_id, self.run_id
                    ),
                }));
            }
            if rec.seq < self.last_seq {
                self.finished = true;
                return Some(Err(WalError::Integrity {
                    part: part_no,
                    line,
                    seq: rec.seq,
                    reason: format!("seq rewind: {} < previous {}", rec.seq, self.last_seq),
                }));
            }
            self.last_seq = rec.seq;
            return Some(Ok(rec));
        }
    }
}

/// List the run ids that have WAL parts under this state root, SORTED (deduplicated
/// across a run's parts).
///
/// Only regular files count — a planted symlink is never offered for replay
/// ([`WalReader::open`] refuses it too). An invalid bridge name or a missing state
/// tree yields an empty listing, never a traversal and never a panic.
pub fn runs(state_dir: &Path, bridge: &str) -> Vec<String> {
    if validate_bridge_name(bridge).is_err() {
        return Vec::new();
    }
    let wal_dir = state_dir.join("bridges").join(bridge).join("wal");
    let Ok(files) = list_part_files(&wal_dir) else {
        return Vec::new();
    };
    let mut set = std::collections::BTreeSet::new();
    for e in files {
        if !e.symlink {
            set.insert(e.run);
        }
    }
    set.into_iter().collect()
}

/// The most recent run for this bridge — a HEURISTIC, and deliberately documented as
/// one: run ids carry a content hash, not a timestamp, so they are NOT
/// chronologically sortable. Recency is read from the mtime of each run's newest
/// regular WAL part (ties break lexicographically). `None` when the bridge has no
/// runs or an invalid name was passed.
pub fn latest(state_dir: &Path, bridge: &str) -> Option<String> {
    if validate_bridge_name(bridge).is_err() {
        return None;
    }
    let wal_dir = state_dir.join("bridges").join(bridge).join("wal");
    let Ok(files) = list_part_files(&wal_dir) else {
        return None;
    };
    let mut best: Option<(String, std::time::SystemTime)> = None;
    for e in files {
        if e.symlink {
            continue; // never offer a symlinked name (same rule as `runs`)
        }
        let Ok(mt) = std::fs::metadata(&e.path).and_then(|m| m.modified()) else {
            continue;
        };
        match &best {
            None => best = Some((e.run, mt)),
            Some((b_run, b_mt)) => {
                if mt > *b_mt || (mt == *b_mt && e.run > *b_run) {
                    best = Some((e.run, mt));
                }
            }
        }
    }
    best.map(|(run, _)| run)
}
