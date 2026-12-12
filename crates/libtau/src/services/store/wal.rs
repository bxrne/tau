//! Write-ahead log for durable append semantics.
//!
//! # Design
//!
//! The WAL sits between `Database` and `Store`:
//!
//! ```text
//! Database::append
//!     └─► Wal::append   (fsync to disk first)
//!     └─► Store::append (then update in-memory state)
//! ```
//!
//! On startup, `Wal::replay` feeds every persisted entry back into a
//! fresh `Store` so the in-memory view is reconstructed from durable
//! state before any new writes are accepted.
//!
//! # Serialisation
//!
//! Each WAL entry is one line: checksum header + serialized payload.
//!
//! ```text
//! <crc32> <layer_id> <written_at_ms> <lens_name> <start0>:<end0>:<value0> …
//! ```
//!
//! The CRC32 covers everything after the checksum field itself. One record is
//! emitted with a single `write_all`, so a partial (torn) write can never be
//! concatenated onto by a later record: any write, flush or sync failure
//! poisons the WAL and every later append fails until reopen.
//!
//! Rotations archive the live file as `<path>.<unix_nanos>.<counter>`. If a
//! crash leaves no live file, `Wal::open` restores the newest archive.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(test)]
use std::collections::HashSet;

use crate::crc32;
use crate::model::{Layer, LayerId, Tau, Timestamp};
use crate::services::store::Store;

/// Encode a single value `V` to/from a string token with no whitespace or
/// colons. Implementations ship for the primitive numeric types below.
pub trait Codec: Sized {
    fn encode(&self) -> String;
    fn decode(s: &str) -> Option<Self>;
    /// Write the encoded form directly into `buf` without an intermediate `String` allocation.
    fn encode_into(&self, buf: &mut String) {
        buf.push_str(&self.encode());
    }
}

macro_rules! impl_codec_display_parse {
    ($($t:ty),+) => {
        $(impl Codec for $t {
            fn encode(&self) -> String { self.to_string() }
            fn decode(s: &str) -> Option<Self> { s.parse().ok() }
            fn encode_into(&self, buf: &mut String) {
                use std::fmt::Write as _;
                _ = write!(buf, "{}", self);
            }
        })+
    };
}

impl_codec_display_parse!(
    i8, i16, i32, i64, i128, u8, u16, u32, u64, u128, f32, f64, bool
);

fn checksum_str(data: &str) -> u32 {
    crc32::crc32(data.as_bytes())
}

#[cfg(test)]
fn write_u32(w: &mut impl io::Write, n: u32) -> io::Result<()> {
    let mut digits = [0u8; 10];
    let mut count = 0usize;
    let mut val = n;
    loop {
        let digit = u8::try_from(val.checked_rem(10).unwrap_or(0)).unwrap_or(0);
        let Some(slot) = digits.get_mut(count) else {
            break;
        };
        *slot = b'0'.saturating_add(digit);
        count = count.saturating_add(1);
        val = val.checked_div(10).unwrap_or(0);
        if val == 0 {
            break;
        }
    }
    for byte in digits.get(..count).unwrap_or(&[]).iter().rev() {
        w.write_all(&[*byte])?;
    }
    Ok(())
}

/// Write one serialised data entry.
fn write_data_line<V: Codec>(w: &mut impl Write, entry: &WalEntry<V>) -> io::Result<()> {
    writeln!(w, "{}", entry.serialise())
}

/// One serialised append record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalEntry<V> {
    pub layer_id: LayerId,
    /// Wall-clock milliseconds since Unix epoch when this layer was written.
    pub written_at: i64,
    pub lens: String,
    /// One entry per tau: the per-axis `(lo, hi)` coordinates (axis 0 is valid
    /// time; single-element for classic 1-D taus) and the value.
    pub taus: Vec<(Vec<(Timestamp, Timestamp)>, V)>,
}

impl<V: Clone> WalEntry<V> {
    /// Snapshot a layer as a WAL entry (Arc-backed taus make the clone cheap).
    #[must_use]
    pub fn from_layer(lens: &str, layer: &Layer<V>) -> Self {
        Self {
            layer_id: layer.id,
            written_at: layer.written_at,
            lens: lens.to_string(),
            taus: layer
                .taus
                .iter()
                .map(|t| {
                    (
                        t.coords.iter().map(|b| (b.lo, b.hi)).collect(),
                        t.value.clone(),
                    )
                })
                .collect(),
        }
    }
}

/// Encode one tau token. 1-D keeps `lo:hi:value`; N-D writes `N<k>:lo:hi:…:value`.
fn encode_tau_token<V: Codec>(coords: &[(Timestamp, Timestamp)], v: &V) -> String {
    use std::fmt::Write as _;
    if let [(s, e)] = coords {
        return format!("{}:{}:{}", s, e, v.encode());
    }
    let mut tok = format!("N{}", coords.len());
    for (lo, hi) in coords {
        _ = write!(&mut tok, ":{lo}:{hi}");
    }
    tok.push(':');
    tok.push_str(&v.encode());
    tok
}

/// Decode one tau token (both forms of [`encode_tau_token`]). Extra fields
/// after the value are rejected: a corrupt token must never decode into
/// plausible wrong values.
fn decode_tau_token<V: Codec>(tok: &str) -> Option<(Vec<(Timestamp, Timestamp)>, V)> {
    let parts: Vec<&str> = tok.split(':').collect();
    if let Some(k_str) = parts.first().copied().and_then(|p| p.strip_prefix('N')) {
        let k: usize = k_str.parse().ok()?;
        if k < 2 {
            return None;
        }
        // Exactly the `N<k>` prefix, 2*k coordinates and the value: trailing
        // junk is a format error, not a field to discard.
        let needed = k.checked_mul(2)?.checked_add(2)?;
        if parts.len() != needed {
            return None;
        }
        let mut coords = Vec::with_capacity(k);
        let mut i = 1usize;
        for _ in 0..k {
            let lo: Timestamp = parts.get(i)?.parse().ok()?;
            let hi: Timestamp = parts.get(i.checked_add(1)?)?.parse().ok()?;
            coords.push((lo, hi));
            i = i.checked_add(2)?;
        }
        let v = V::decode(parts.get(i)?)?;
        return Some((coords, v));
    }
    if parts.len() != 3 {
        return None;
    }
    let s: Timestamp = parts.first()?.parse().ok()?;
    let e: Timestamp = parts.get(1)?.parse().ok()?;
    let v = V::decode(parts.get(2)?)?;
    Some((vec![(s, e)], v))
}

impl<V: Codec> WalEntry<V> {
    /// Serialise to the WAL line format with checksum prefix.
    /// Format: `<crc32> <layer_id> <written_at_ms> <lens_name> [<taus>]`
    #[must_use]
    pub fn serialise(&self) -> String {
        let taus_str = self
            .taus
            .iter()
            .map(|(coords, v)| encode_tau_token(coords, v))
            .collect::<Vec<_>>()
            .join(" ");
        let payload = if self.taus.is_empty() {
            format!("{} {} {}", self.layer_id, self.written_at, self.lens)
        } else {
            format!(
                "{} {} {} {}",
                self.layer_id, self.written_at, self.lens, taus_str
            )
        };
        let checksum = checksum_str(&payload);
        format!("{checksum} {payload}")
    }

    /// Deserialise from one line of the log file, verifying checksum.
    /// Format: `<crc32> <layer_id> <written_at_ms> <lens_name> [<taus>]`.
    pub fn deserialise(line: &str) -> Option<Self> {
        let line = line.trim();
        if line.is_empty() {
            return None;
        }

        let (checksum_str_tok, payload) = line.split_once(' ')?;

        let checksum: u32 = checksum_str_tok.parse().ok()?;
        let expected = checksum_str(payload);
        if checksum != expected {
            return None;
        }

        let mut tokens = payload.splitn(4, ' ');
        let layer_id: LayerId = tokens.next()?.parse().ok()?;
        let written_at: i64 = tokens.next()?.parse().ok()?;
        let lens = tokens.next()?.to_string();
        let rest_str = tokens.next().unwrap_or("");

        let taus = if rest_str.is_empty() {
            vec![]
        } else {
            rest_str
                .split(' ')
                .map(decode_tau_token)
                .collect::<Option<Vec<_>>>()?
        };

        Some(Self {
            layer_id,
            written_at,
            lens,
            taus,
        })
    }
}

/// Validate the checksum in `inner` (`"<crc32> <op>"`) and push `op` into `out` if valid.
fn validate_schema_checksum(inner: &str, out: &mut Vec<String>) {
    if let Some((ck_str, stmt)) = inner.split_once(' ')
        && let Ok(ck) = ck_str.parse::<u32>()
        && ck == checksum_str(stmt)
    {
        out.push(stmt.to_string());
    }
}

/// Outcome of refreshing a store from the WAL file on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WalRefresh {
    Unchanged,
    Appended(Vec<String>),
    Rebuilt(Vec<String>),
}

/// RAII exclusive flock on the WAL sidecar lock file.
pub(crate) struct FlockGuard {
    file: Arc<File>,
}

impl FlockGuard {
    fn new(file: Arc<File>) -> io::Result<Self> {
        file.lock()?;
        Ok(Self { file })
    }
}

impl Drop for FlockGuard {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

#[cfg(unix)]
fn file_identity_of(m: &std::fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (m.dev(), m.ino())
}

#[cfg(not(unix))]
const fn file_identity_of(_m: &std::fs::Metadata) -> (u64, u64) {
    (0, 0)
}

/// Append-only write-ahead log backed by a single flat file.
pub struct Wal {
    writer: BufWriter<File>,
    path: PathBuf,
    fsync_each: bool,
    /// Set when a write, flush or sync inside an append failed. A partially
    /// written (torn) record may sit in the file, so no later append may
    /// concatenate onto it: every append fails until the WAL is reopened.
    poisoned: bool,
    scratch: String,
    max_bytes: Option<u64>,
    injector: Option<std::sync::Arc<super::FaultInjector>>,
    lock_file: Arc<File>,
    accounted_len: u64,
    file_dev: u64,
    file_ino: u64,
}

/// Find the newest archive (`<path>.<suffix>`) for a live WAL path.
/// Suffixes are `<unix_nanos>.<rotate counter>` (older logs used `<unix_ms>`),
/// so numeric comparison picks the latest. Rotation scratch (`.tmp`) files
/// are never archives.
fn newest_archive(path: &Path) -> Option<PathBuf> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let prefix = format!("{}.", path.file_name()?.to_string_lossy());
    let mut newest: Option<(Vec<u64>, PathBuf)> = None;
    for entry in fs::read_dir(dir).ok()?.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Some(suffix) = name.strip_prefix(&prefix) else {
            continue;
        };
        if suffix == "tmp" {
            continue;
        }
        let Some(key): Option<Vec<u64>> = suffix.split('.').map(|p| p.parse().ok()).collect()
        else {
            continue;
        };
        if newest.as_ref().is_none_or(|(k, _)| key > *k) {
            newest = Some((key, entry.path()));
        }
    }
    newest.map(|(_, p)| p)
}

/// fsync the directory holding `path` so a rename of `path` is itself durable.
fn sync_parent_dir(path: &Path) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    File::open(parent)?.sync_data()
}

impl Wal {
    /// Attach a fault injector consulted before every write.
    pub fn set_fault_injector(&mut self, injector: std::sync::Arc<super::FaultInjector>) {
        self.injector = Some(injector);
    }

    fn check_write_fault(&self) -> io::Result<()> {
        self.injector
            .as_ref()
            .map_or(Ok(()), |inj| inj.check_wal_write())
    }

    fn lock_path(path: &Path) -> PathBuf {
        PathBuf::from(format!("{}.lock", path.display()))
    }

    fn file_identity(path: &Path) -> io::Result<(u64, u64, u64)> {
        let m = fs::metadata(path)?;
        let (dev, ino) = file_identity_of(&m);
        Ok((dev, ino, m.len()))
    }

    /// Take the exclusive flock. Held by the returned guard; dropping it unlocks.
    pub(crate) fn lock_exclusive(&self) -> io::Result<FlockGuard> {
        FlockGuard::new(self.lock_file.clone())
    }

    /// Cheap change check against the accounted fingerprint. Buffered own
    /// writes count as accounted, so a false positive only means the caller
    /// should run the full refresh path (which flushes first).
    pub(crate) fn changed(&self) -> bool {
        Self::file_identity(&self.path).is_ok_and(|(dev, ino, len)| {
            dev != self.file_dev || ino != self.file_ino || len != self.accounted_len
        })
    }

    pub(crate) fn set_accounted(&mut self, offset: u64) -> io::Result<()> {
        let (dev, ino, _) = Self::file_identity(&self.path)?;
        self.file_dev = dev;
        self.file_ino = ino;
        self.accounted_len = offset;
        Ok(())
    }

    fn update_fingerprint_from_path(&mut self) -> io::Result<()> {
        let (dev, ino, len) = Self::file_identity(&self.path)?;
        self.file_dev = dev;
        self.file_ino = ino;
        self.accounted_len = len;
        Ok(())
    }

    /// Open (or create) the WAL at `path`.
    ///
    /// # Errors
    ///
    /// Returns the I/O error when the file cannot be opened or created.
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        let lock_file = Arc::new(
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(Self::lock_path(&path))?,
        );
        let (file, file_dev, file_ino, accounted_len) = {
            let _guard = FlockGuard::new(lock_file.clone())?;
            if !path.exists()
                && let Some(archive) = newest_archive(&path)
            {
                // Self-heal: a rotation interrupted between its two renames
                // leaves no live file. Restore the newest archive so replay sees
                // the last fully rotated state instead of an empty log.
                fs::copy(&archive, &path)?;
            }
            let file = OpenOptions::new().create(true).append(true).open(&path)?;
            let (dev, ino, len) = Self::file_identity(&path)?;
            (file, dev, ino, len)
        };
        Ok(Self {
            writer: BufWriter::with_capacity(256 * 1024, file),
            path,
            fsync_each: true,
            poisoned: false,
            scratch: String::with_capacity(256),
            max_bytes: None,
            injector: None,
            lock_file,
            accounted_len,
            file_dev,
            file_ino,
        })
    }

    /// Toggle per-record `fsync`.
    pub const fn set_fsync_each(&mut self, on: bool) {
        self.fsync_each = on;
    }

    /// Set a soft file-size cap in bytes.
    pub const fn set_max_bytes(&mut self, bytes: u64) {
        self.max_bytes = Some(bytes);
    }

    /// Returns `true` when a max-bytes limit is configured and reached.
    #[must_use]
    pub fn needs_rotation(&self) -> bool {
        let Some(max) = self.max_bytes else {
            return false;
        };
        fs::metadata(&self.path).is_ok_and(|m| m.len() >= max)
    }

    /// Explicitly flush and `sync_data` the underlying file.
    ///
    /// # Errors
    ///
    /// Returns the I/O error of the flush or the sync.
    pub fn sync(&mut self) -> io::Result<()> {
        self.writer.flush()?;
        self.writer.get_ref().sync_data()
    }

    fn maybe_sync(&mut self) -> io::Result<()> {
        if self.fsync_each { self.sync() } else { Ok(()) }
    }

    /// Fail fast when a previous append tore a record.
    fn ensure_healthy(&self) -> io::Result<()> {
        if self.poisoned {
            Err(io::Error::other("WAL is poisoned by a failed flush"))
        } else {
            Ok(())
        }
    }

    /// Any failure while emitting or syncing a record poisons the WAL: the
    /// file may hold a half-written line, and a later append would splice a
    /// fresh record onto it. Only a reopen (or a successful rotate) clears
    /// the flag.
    const fn poison_on_err(&mut self, r: io::Result<()>) -> io::Result<()> {
        if r.is_err() {
            self.poisoned = true;
        }
        r
    }

    /// Write one entry to disk, syncing if `fsync_each` is enabled.
    ///
    /// The complete record (checksum, payload, newline) is one `write_all`,
    /// so a torn write can never be extended by a later record.
    ///
    /// # Errors
    ///
    /// Returns the I/O error of the write or the sync, the error of an
    /// armed fault injector, and a poison error when an earlier append
    /// already failed.
    pub fn append<V: Codec>(&mut self, entry: &WalEntry<V>) -> io::Result<()> {
        let _guard = self.lock_exclusive()?;
        self.append_unlocked(entry)
    }

    pub(crate) fn append_unlocked<V: Codec>(&mut self, entry: &WalEntry<V>) -> io::Result<()> {
        self.ensure_healthy()?;
        self.check_write_fault()?;
        let mut line = entry.serialise();
        line.push('\n');
        let n = u64::try_from(line.len()).unwrap_or(u64::MAX);
        let write_r = self.writer.write_all(line.as_bytes());
        if write_r.is_ok() {
            self.accounted_len = self.accounted_len.saturating_add(n);
        }
        let r = write_r.and_then(|()| self.maybe_sync());
        self.poison_on_err(r)
    }

    /// Fast path: serialise a [`Layer`] directly into the WAL without
    /// constructing an intermediate `WalEntry`.
    ///
    /// # Errors
    ///
    /// Returns the I/O error of the write or the sync, and the error of an
    /// armed fault injector.
    pub fn append_layer<V: Codec + Clone>(
        &mut self,
        lens: &str,
        layer: &crate::model::Layer<V>,
    ) -> io::Result<()> {
        let _guard = self.lock_exclusive()?;
        self.append_layer_unlocked(lens, layer)
    }

    pub(crate) fn append_layer_unlocked<V: Codec + Clone>(
        &mut self,
        lens: &str,
        layer: &crate::model::Layer<V>,
    ) -> io::Result<()> {
        use std::fmt::Write as _;

        self.ensure_healthy()?;
        self.check_write_fault()?;

        self.scratch.clear();
        _ = write!(
            &mut self.scratch,
            "{} {} {}",
            layer.id, layer.written_at, lens
        );
        for tau in layer.taus.iter() {
            if let [b] = &*tau.coords {
                _ = write!(&mut self.scratch, " {}:{}:", b.lo, b.hi);
            } else {
                _ = write!(&mut self.scratch, " N{}", tau.coords.len());
                for b in tau.coords.iter() {
                    _ = write!(&mut self.scratch, ":{}:{}", b.lo, b.hi);
                }
                self.scratch.push(':');
            }
            tau.value.encode_into(&mut self.scratch);
        }
        let checksum = checksum_str(&self.scratch);
        let payload = std::mem::take(&mut self.scratch);
        // Fold the checksum prefix and trailing newline into the same buffer
        // so one write_all emits the whole record.
        let _ = writeln!(&mut self.scratch, "{checksum} {payload}");
        let n = u64::try_from(self.scratch.len()).unwrap_or(u64::MAX);
        let write_r = self.writer.write_all(self.scratch.as_bytes());
        if write_r.is_ok() {
            self.accounted_len = self.accounted_len.saturating_add(n);
        }
        let r = write_r.and_then(|()| self.maybe_sync());
        self.poison_on_err(r)
    }

    /// Replay every persisted entry into `store` in write order.
    ///
    /// # Errors
    ///
    /// Returns the I/O error of reading the log, and the error of the store
    /// when it rejects a replayed layer.
    pub fn replay<V>(&self, store: &mut dyn Store<V>) -> io::Result<()>
    where
        V: Codec + Clone + Send + Sync + 'static,
    {
        self.replay_range(store, 0)?;
        Ok(())
    }

    /// Replay complete lines at or after byte offset `from` into `store`.
    /// Returns the offset after the last complete line plus the decoded
    /// schema op texts found in the range, in file order. An unterminated
    /// final line is left unconsumed: a cooperating writer holding the
    /// exclusive flock never exposes one.
    pub(crate) fn replay_range<V>(
        &self,
        store: &mut dyn Store<V>,
        from: u64,
    ) -> io::Result<(u64, Vec<String>)>
    where
        V: Codec + Clone + Send + Sync + 'static,
    {
        let file = File::open(&self.path)?;
        let mut reader = BufReader::new(file);
        let mut schemas = Vec::new();
        let mut offset: u64 = 0;
        let mut consumed: u64 = from;
        let mut buf = String::new();
        loop {
            buf.clear();
            let n = reader.read_line(&mut buf)?;
            if n == 0 {
                break;
            }
            let line_start = offset;
            offset = offset.saturating_add(u64::try_from(n).unwrap_or(u64::MAX));
            if !buf.ends_with('\n') {
                break;
            }
            consumed = offset;
            if line_start < from {
                continue;
            }
            let line = buf.trim();
            if line.is_empty() {
                continue;
            }
            if let Some(rest) = line.strip_prefix("S:") {
                validate_schema_checksum(rest, &mut schemas);
                if let Some((_, op_text)) = rest.split_once(' ')
                    && let Some(crate::schema::SchemaOp::DropLens { name }) =
                        crate::schema::SchemaOp::decode(op_text)
                {
                    store.drop_lens(&name);
                }
                continue;
            }
            if let Some(entry) = WalEntry::<V>::deserialise(line) {
                let taus: Option<Vec<Tau<V>>> = entry
                    .taus
                    .into_iter()
                    .map(|(coords, v)| Tau::try_new_nd(&coords, v))
                    .collect();
                let Some(layer) =
                    taus.and_then(|t| Layer::try_new_nd_at(entry.layer_id, t, entry.written_at))
                else {
                    continue;
                };
                store.append(&entry.lens, layer).map_err(|e| {
                    io::Error::other(format!(
                        "WAL replay: failed to apply layer {} for lens {:?}: {e}",
                        entry.layer_id, entry.lens
                    ))
                })?;
            }
        }
        Ok((consumed, schemas))
    }

    /// Bring `store` in line with the WAL file at `self.path`. Caller must
    /// hold the exclusive flock. Append-only growth replays the tail.
    /// Any other change clears the store and replays the whole file.
    pub(crate) fn refresh_store<V>(&mut self, store: &mut dyn Store<V>) -> io::Result<WalRefresh>
    where
        V: Codec + Clone + Send + Sync + 'static,
    {
        self.writer.flush()?;
        let (dev, ino, len) = Self::file_identity(&self.path)?;
        if dev == self.file_dev && ino == self.file_ino && len == self.accounted_len {
            return Ok(WalRefresh::Unchanged);
        }
        if dev == self.file_dev && ino == self.file_ino && len > self.accounted_len {
            let (offset, schemas) = self.replay_range(store, self.accounted_len)?;
            self.accounted_len = offset;
            return Ok(WalRefresh::Appended(schemas));
        }
        for name in store.lens_names() {
            store.drop_lens(&name);
        }
        let (offset, schemas) = self.replay_range(store, 0)?;
        // The buffered writer may still point at a rotated-away inode.
        // Reopen by path so later appends land in the live file.
        let file = OpenOptions::new().append(true).open(&self.path)?;
        self.writer = BufWriter::with_capacity(256 * 1024, file);
        self.file_dev = dev;
        self.file_ino = ino;
        self.accounted_len = offset;
        Ok(WalRefresh::Rebuilt(schemas))
    }

    /// Append a schema operation string to the log (`S:<crc32> <op>`).
    ///
    /// # Errors
    ///
    /// Returns the I/O error of the write or the sync, and the error of an
    /// armed fault injector.
    pub fn append_schema(&mut self, op_text: &str) -> io::Result<()> {
        let _guard = self.lock_exclusive()?;
        self.append_schema_unlocked(op_text)
    }

    pub(crate) fn append_schema_unlocked(&mut self, op_text: &str) -> io::Result<()> {
        use std::fmt::Write as _;
        self.ensure_healthy()?;
        self.check_write_fault()?;
        let ck = checksum_str(op_text);
        self.scratch.clear();
        // One write_all for the complete record, like the data path.
        let _ = writeln!(&mut self.scratch, "S:{ck} {op_text}");
        let n = u64::try_from(self.scratch.len()).unwrap_or(u64::MAX);
        let write_r = self.writer.write_all(self.scratch.as_bytes());
        if write_r.is_ok() {
            self.accounted_len = self.accounted_len.saturating_add(n);
        }
        let r = write_r.and_then(|()| self.maybe_sync());
        self.poison_on_err(r)
    }

    /// Return the raw `S:` lines as they appear in the WAL file. Flushes the
    /// buffered writer first so lines still sitting in it are not missed.
    ///
    /// # Errors
    ///
    /// Returns the I/O error of the flush or of reading the log.
    pub fn raw_schema_lines(&mut self) -> io::Result<Vec<String>> {
        self.writer.flush()?;
        let file = File::open(&self.path)?;
        let reader = BufReader::new(file);
        let mut lines = Vec::new();
        for line in reader.lines() {
            let line = line?;
            let trimmed = line.trim();
            if trimmed.starts_with("S:") {
                lines.push(line);
            }
        }
        Ok(lines)
    }

    /// Return the decoded schema operation strings stored in the WAL.
    ///
    /// # Errors
    ///
    /// Returns the I/O error of reading the log.
    pub fn replay_schemas(&self) -> io::Result<Vec<String>> {
        let file = File::open(&self.path)?;
        let reader = BufReader::new(file);
        let mut stmts = Vec::new();

        for line in reader.lines() {
            let line = line?;
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("S:") {
                validate_schema_checksum(rest, &mut stmts);
            }
        }
        Ok(stmts)
    }

    /// Rotate the WAL: write the new log (`raw_schema_lines` plus `entries`)
    /// to a scratch file, fsync it, rename the live file to a unique archive
    /// name, rename the scratch file into place, then fsync the parent
    /// directory. A crash at any point leaves either the old or the new live
    /// file on disk, never a half-written one; the directory fsync makes the
    /// renames themselves durable.
    ///
    /// # Errors
    ///
    /// Returns the I/O error of the flush, the write, the sync, the rename or
    /// the directory sync.
    pub fn rotate<V: Codec>(
        &mut self,
        raw_schema_lines: &[String],
        entries: &[WalEntry<V>],
    ) -> io::Result<()> {
        let _guard = self.lock_exclusive()?;
        self.rotate_unlocked(raw_schema_lines, entries)
    }

    pub(crate) fn rotate_unlocked<V: Codec>(
        &mut self,
        raw_schema_lines: &[String],
        entries: &[WalEntry<V>],
    ) -> io::Result<()> {
        self.ensure_healthy()?;
        self.writer.flush()?;

        let tmp = PathBuf::from(format!("{}.tmp", self.path.display()));
        {
            let tmp_file = File::create(&tmp)?;
            let mut writer = BufWriter::new(tmp_file);
            for line in raw_schema_lines {
                writeln!(writer, "{line}")?;
            }
            for entry in entries {
                write_data_line(&mut writer, entry)?;
            }
            writer.flush()?;
            writer.get_ref().sync_data()?;
        }

        let archive = self.next_archive_path();
        fs::rename(&self.path, &archive)?;
        fs::rename(&tmp, &self.path)?;
        sync_parent_dir(&self.path)?;

        let file = OpenOptions::new().append(true).open(&self.path)?;
        self.writer = BufWriter::with_capacity(256 * 1024, file);
        // The fresh file handle is a reopen: any earlier poison is void.
        self.poisoned = false;
        self.update_fingerprint_from_path()?;
        Ok(())
    }

    /// Unique archive name: `<path>.<unix_nanos>.<counter>`. Nanosecond
    /// resolution plus a process-wide rotate counter mean two rotations in
    /// the same millisecond never overwrite each other's archive.
    fn next_archive_path(&self) -> PathBuf {
        static ROTATE_COUNTER: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let seq = ROTATE_COUNTER.fetch_add(1, Ordering::Relaxed);
        PathBuf::from(format!("{}.{}.{}", self.path.display(), nanos, seq))
    }

    /// Return the set of layer IDs present as data entries in the WAL.
    ///
    /// # Errors
    ///
    /// Returns the I/O error of reading the log.
    #[cfg(test)]
    pub fn data_layer_ids(&self) -> io::Result<HashSet<LayerId>> {
        let file = File::open(&self.path)?;
        let reader = BufReader::new(file);
        let mut ids = HashSet::new();
        for line in reader.lines() {
            let line = line?;
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with("S:") {
                continue;
            }
            let mut parts = trimmed.splitn(3, ' ');
            let _ = parts.next();
            if let Some(id_str) = parts.next()
                && let Ok(id) = id_str.parse::<LayerId>()
            {
                ids.insert(id);
            }
        }
        Ok(ids)
    }

    /// Test-only: mark the WAL poisoned without a real I/O failure.
    #[cfg(test)]
    const fn poison_for_test(&mut self) {
        self.poisoned = true;
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::arithmetic_side_effects,
        clippy::as_conversions,
        clippy::cast_lossless,
        clippy::cast_possible_truncation,
        clippy::cast_possible_wrap,
        clippy::cast_precision_loss,
        clippy::cast_sign_loss,
        clippy::float_cmp
    )]
    use super::*;
    use crate::services::store::memory::InMemory;
    use hegel::TestCase;
    use hegel::generators as gs;
    use hegel::generators::Generator;
    use pretty_assertions::assert_eq;
    use tempfile::NamedTempFile;

    fn lens_name_gen() -> impl Generator<String> {
        gs::from_regex("[a-z][a-z0-9_]{0,8}").fullmatch(true)
    }

    fn entry_gen_i64() -> impl Generator<WalEntry<i64>> {
        lens_name_gen().flat_map(|name| {
            gs::integers::<u64>()
                .min_value(1)
                .max_value(10_000)
                .flat_map(move |layer_id| {
                    let name = name.clone();
                    // Arity 1-4: 1-D keeps `lo:hi:v`, N-D uses the `N<k>` form.
                    gs::integers::<u8>()
                        .min_value(1)
                        .max_value(4)
                        .flat_map(move |arity| {
                            let name = name.clone();
                            gs::vecs(gs::integers::<i64>().min_value(1).max_value(50).flat_map(
                                |width| {
                                    gs::integers::<i64>().min_value(0).max_value(20).flat_map(
                                        move |gap| {
                                            gs::integers::<i64>().map(move |v| (width, gap, v))
                                        },
                                    )
                                },
                            ))
                            .max_size(8)
                            .map(move |specs| {
                                // Fixed per-entry values on axes 1..: taus
                                // differ on valid time, so try_new_nd_at
                                // accepts them.
                                let extra: Vec<(i64, i64)> = (1..arity)
                                    .map(|a| (i64::from(a), i64::from(a).saturating_add(1)))
                                    .collect();
                                let mut taus = Vec::with_capacity(specs.len());
                                let mut cursor: i64 = 0;
                                for (width, gap, v) in specs {
                                    let s = cursor.saturating_add(gap);
                                    let e = s.saturating_add(width);
                                    let mut coords = vec![(s, e)];
                                    coords.extend(extra.iter().copied());
                                    taus.push((coords, v));
                                    cursor = e;
                                }
                                WalEntry::<i64> {
                                    layer_id,
                                    written_at: 0,
                                    lens: name.clone(),
                                    taus,
                                }
                            })
                        })
                })
        })
    }

    /// Rebuild a replayable [`Layer`] from a generated entry, or `None` when
    /// the entry holds no taus.
    fn entry_layer(entry: &WalEntry<i64>) -> Option<Layer<i64>> {
        let taus: Option<Vec<Tau<i64>>> = entry
            .taus
            .iter()
            .map(|(c, v)| Tau::try_new_nd(c, *v))
            .collect();
        let taus = taus?;
        Layer::try_new_nd_at(entry.layer_id, taus, entry.written_at)
    }

    #[hegel::test]
    fn pbt_entry_serialise_deserialise_roundtrips_i64(tc: TestCase) {
        let entry = tc.draw(entry_gen_i64());
        let line = entry.serialise();
        let decoded = WalEntry::<i64>::deserialise(&line).expect("decode own serialisation");
        assert_eq!(decoded, entry);
    }

    #[hegel::test]
    fn pbt_entry_checksum_prefix_matches_payload_crc(tc: TestCase) {
        let entry = tc.draw(entry_gen_i64());
        let line = entry.serialise();
        let Some((ck, payload)) = line.split_once(' ') else {
            panic!("serialised entry must carry a checksum prefix: {line:?}");
        };
        let parsed: u32 = ck.parse().expect("checksum prefix must parse as u32");
        assert_eq!(
            parsed,
            checksum_str(payload),
            "prefix must be the payload CRC"
        );
    }

    #[hegel::test]
    fn pbt_entry_deserialise_never_panics_on_arbitrary_text(tc: TestCase) {
        let s = tc.draw(gs::text().max_size(256));
        drop(WalEntry::<i64>::deserialise(&s));
        drop(WalEntry::<bool>::deserialise(&s));
    }

    #[hegel::test]
    fn pbt_entry_deserialise_rejects_checksum_corruption(tc: TestCase) {
        let entry = tc.draw(entry_gen_i64());
        let line = entry.serialise();
        let delta = tc.draw(gs::integers::<u32>().min_value(1).max_value(8));
        let Some(&first_byte) = line.as_bytes().first() else {
            return;
        };
        let d = u8::try_from(delta).unwrap_or(0);
        let corrupted_first = first_byte
            .wrapping_sub(b'0')
            .wrapping_add(d)
            .wrapping_rem(10)
            .wrapping_add(b'0');
        if corrupted_first == first_byte {
            return;
        }
        let mut corrupted = String::from(char::from(corrupted_first));
        corrupted.push_str(line.get(1..).unwrap_or(""));
        assert!(WalEntry::<i64>::deserialise(&corrupted).is_none());
    }

    #[hegel::test]
    fn pbt_codec_i64_roundtrips_every_value(tc: TestCase) {
        let v = tc.draw(gs::integers::<i64>());
        assert_eq!(i64::decode(&v.encode()), Some(v));
    }

    #[hegel::test]
    fn pbt_codec_f64_roundtrips_finite_values(tc: TestCase) {
        let v = tc.draw(gs::floats::<f64>().filter(|f| f.is_finite()));
        let decoded = f64::decode(&v.encode()).unwrap();
        assert!((decoded - v).abs() <= f64::EPSILON * v.abs().max(1.0));
    }

    #[hegel::test]
    fn pbt_codec_bool_roundtrips(tc: TestCase) {
        let v = tc.draw(gs::booleans());
        assert_eq!(bool::decode(&v.encode()), Some(v));
    }

    fn check_encode_into<V: Codec>(v: &V) {
        let mut buf = String::new();
        v.encode_into(&mut buf);
        assert_eq!(buf, v.encode());
    }

    #[hegel::test]
    fn pbt_codec_i64_encode_into_matches_encode(tc: TestCase) {
        check_encode_into(&tc.draw(gs::integers::<i64>()));
    }

    #[hegel::test]
    fn pbt_codec_f64_encode_into_matches_encode(tc: TestCase) {
        check_encode_into(&tc.draw(gs::floats::<f64>().filter(|f| f.is_finite())));
    }

    #[hegel::test]
    fn pbt_codec_bool_encode_into_matches_encode(tc: TestCase) {
        check_encode_into(&tc.draw(gs::booleans()));
    }

    #[hegel::test]
    fn pbt_write_u32_matches_decimal_display(tc: TestCase) {
        let n = tc.draw(gs::integers::<u32>());
        let mut buf = Vec::new();
        super::write_u32(&mut buf, n).unwrap();
        assert_eq!(String::from_utf8(buf).unwrap(), n.to_string());
    }

    #[hegel::test]
    fn pbt_codec_i64_decode_returns_none_on_unparseable(tc: TestCase) {
        let s = tc
            .draw(gs::text().max_size(32))
            .replace(|c: char| c.is_ascii_digit() || c == '-', "x");
        if s.is_empty() {
            return;
        }
        assert_eq!(i64::decode(&s), None);
    }

    #[hegel::test]
    fn pbt_wal_replay_matches_inmemory(tc: TestCase) {
        let entries: Vec<WalEntry<i64>> = (0..tc
            .draw(gs::integers::<usize>().min_value(0).max_value(5)))
            .map(|_| tc.draw(entry_gen_i64()))
            .collect();
        let tmp = NamedTempFile::new().unwrap();
        {
            let mut wal = Wal::open(tmp.path()).unwrap();
            for e in &entries {
                wal.append(e).unwrap();
            }
        }
        let mut replayed: InMemory<i64> = InMemory::with_threshold(1024);
        Wal::open(tmp.path())
            .unwrap()
            .replay(&mut replayed)
            .unwrap();

        let mut reference: InMemory<i64> = InMemory::with_threshold(1024);
        for e in &entries {
            let Some(layer) = entry_layer(e) else {
                continue;
            };
            reference.append(&e.lens, layer).unwrap();
        }

        let probe = tc.draw(gs::integers::<i64>().min_value(-100).max_value(2000));
        for e in &entries {
            assert_eq!(replayed.at(&e.lens, probe), reference.at(&e.lens, probe));
        }
    }

    struct FailingStore;

    impl<V: Clone + Send + Sync + 'static> Store<V> for FailingStore {
        fn append(&mut self, _lens: &str, _layer: Layer<V>) -> io::Result<bool> {
            Err(io::Error::other("forced failure"))
        }

        fn layers(&self, _lens: &str) -> Option<std::sync::Arc<[Layer<V>]>> {
            None
        }
    }

    #[hegel::test]
    fn pbt_replay_returns_err_when_store_append_fails(tc: TestCase) {
        let tmp = NamedTempFile::new().unwrap();
        {
            let mut wal = Wal::open(tmp.path()).unwrap();
            let value = tc.draw(gs::integers::<i64>());
            let entry = WalEntry::<i64> {
                layer_id: 7,
                written_at: 0,
                lens: "myLens".to_string(),
                taus: vec![(vec![(0, 10)], value)],
            };
            wal.append(&entry).unwrap();
        }

        let wal = Wal::open(tmp.path()).unwrap();
        let mut store = FailingStore;
        let err = wal.replay::<i64>(&mut store).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains('7'), "error message: {msg}");
        assert!(msg.contains("myLens"), "error message: {msg}");
    }

    #[hegel::test]
    fn pbt_wal_open_creates_file_if_missing(tc: TestCase) {
        let name = tc.draw(lens_name_gen());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(format!("{name}.wal"));
        assert!(!path.exists());
        Wal::open(&path).unwrap();
        assert!(path.exists());
    }

    #[hegel::test]
    fn pbt_wal_replay_on_empty_file_is_a_noop(tc: TestCase) {
        let lens = tc.draw(lens_name_gen());
        let t = tc.draw(gs::integers::<i64>());
        let tmp = NamedTempFile::new().unwrap();
        let mut store: InMemory<i64> = InMemory::new();
        Wal::open(tmp.path()).unwrap().replay(&mut store).unwrap();
        assert_eq!(store.at(&lens, t), None);
    }

    #[hegel::test]
    fn pbt_wal_skips_corrupted_entries_during_replay(tc: TestCase) {
        let good_a = tc.draw(entry_gen_i64().filter(|e| !e.taus.is_empty()));
        let good_b = tc.draw(entry_gen_i64().filter(|e| !e.taus.is_empty()));
        let tmp = NamedTempFile::new().unwrap();
        {
            let mut f = OpenOptions::new().write(true).open(tmp.path()).unwrap();
            writeln!(f, "{}", good_a.serialise()).unwrap();
            writeln!(f, "999999 1 corrupt 0:10:42").unwrap();
            writeln!(f, "{}", good_b.serialise()).unwrap();
        }
        let mut store: InMemory<i64> = InMemory::with_threshold(1024);
        Wal::open(tmp.path()).unwrap().replay(&mut store).unwrap();

        let mut reference: InMemory<i64> = InMemory::with_threshold(1024);
        for e in [&good_a, &good_b] {
            if let Some(layer) = entry_layer(e) {
                reference.append(&e.lens, layer).unwrap();
            }
        }
        for e in [&good_a, &good_b] {
            if let Some((c, _)) = e.taus.first() {
                let s = c[0].0;
                assert_eq!(store.at(&e.lens, s), reference.at(&e.lens, s));
            }
        }
        assert_eq!(store.at("corrupt", 0), None);
    }

    #[hegel::test]
    fn pbt_wal_schema_roundtrips(tc: TestCase) {
        let stmts = tc.draw(
            gs::vecs(gs::from_regex(r"CREATE [a-z]+ (int|float|str|bool)").fullmatch(true))
                .max_size(5),
        );
        let tmp = NamedTempFile::new().unwrap();
        {
            let mut wal = Wal::open(tmp.path()).unwrap();
            for s in &stmts {
                wal.append_schema(s).unwrap();
            }
        }
        let wal = Wal::open(tmp.path()).unwrap();
        assert_eq!(wal.replay_schemas().unwrap(), stmts);
    }

    #[hegel::test]
    fn pbt_wal_rotate_creates_archive_with_pre_rotation_layers(tc: TestCase) {
        let initial: Vec<WalEntry<i64>> = (0..tc
            .draw(gs::integers::<usize>().min_value(1).max_value(4)))
            .map(|_| tc.draw(entry_gen_i64().filter(|e| !e.taus.is_empty())))
            .collect();
        let live_entries: Vec<WalEntry<i64>> = (0..tc
            .draw(gs::integers::<usize>().min_value(0).max_value(3)))
            .map(|_| tc.draw(entry_gen_i64().filter(|e| !e.taus.is_empty())))
            .collect();

        let dir = tempfile::tempdir().unwrap();
        let wal_path = dir.path().join("test.wal");
        let mut wal = Wal::open(&wal_path).unwrap();
        for e in &initial {
            wal.append(e).unwrap();
        }

        let schema_lines = wal.raw_schema_lines().unwrap();
        wal.rotate(&schema_lines, &live_entries).unwrap();

        let archives: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(std::result::Result::ok)
            .filter(|e| {
                let name = e.file_name();
                let s = name.to_string_lossy();
                s.starts_with("test.wal.") && s != "test.wal" && s != "test.wal.lock"
            })
            .collect();
        assert_eq!(archives.len(), 1, "exactly one archive must be created");

        let archive_path = archives[0].path();
        let mut archived_store: InMemory<i64> = InMemory::with_threshold(1024);
        Wal::open(&archive_path)
            .unwrap()
            .replay(&mut archived_store)
            .unwrap();

        let mut reference: InMemory<i64> = InMemory::with_threshold(1024);
        for e in &initial {
            if let Some(layer) = entry_layer(e) {
                reference.append(&e.lens, layer).unwrap();
            }
        }

        for e in &initial {
            if let Some((c, _)) = e.taus.first() {
                let s = c[0].0;
                assert_eq!(
                    archived_store.at(&e.lens, s),
                    reference.at(&e.lens, s),
                    "archive must replay to pre-rotation state"
                );
            }
        }
    }

    #[hegel::test]
    fn pbt_wal_rotate_retains_only_supplied_entries(tc: TestCase) {
        let schemas =
            tc.draw(gs::vecs(gs::from_regex(r"CREATE [a-z]+ int").fullmatch(true)).max_size(3));
        let initial: Vec<WalEntry<i64>> = (0..tc
            .draw(gs::integers::<usize>().min_value(1).max_value(5)))
            .map(|_| tc.draw(entry_gen_i64().filter(|e| !e.taus.is_empty())))
            .collect();
        let live_entries: Vec<WalEntry<i64>> = (0..tc
            .draw(gs::integers::<usize>().min_value(0).max_value(3)))
            .map(|_| tc.draw(entry_gen_i64().filter(|e| !e.taus.is_empty())))
            .collect();
        let tmp = NamedTempFile::new().unwrap();
        let mut wal = Wal::open(tmp.path()).unwrap();
        for s in &schemas {
            wal.append_schema(s).unwrap();
        }
        for e in &initial {
            wal.append(e).unwrap();
        }

        let schema_lines = wal.raw_schema_lines().unwrap();
        wal.rotate(&schema_lines, &live_entries).unwrap();

        let post_stmts = wal.replay_schemas().unwrap();
        assert_eq!(post_stmts, schemas);
        let ids = wal.data_layer_ids().unwrap();
        let expected: std::collections::HashSet<u64> =
            live_entries.iter().map(|e| e.layer_id).collect();
        assert_eq!(ids, expected);
    }

    #[hegel::test]
    fn pbt_nd_token_with_trailing_fields_is_rejected(tc: TestCase) {
        let arity = tc.draw(gs::integers::<usize>().min_value(2).max_value(4));
        let coords: Vec<(i64, i64)> = (0..arity)
            .map(|a| {
                let lo = i64::try_from(a).unwrap_or(0);
                (lo, lo.saturating_add(1))
            })
            .collect();
        let value = tc.draw(gs::integers::<i64>());
        let tok = encode_tau_token(&coords, &value);
        let junk = tc.draw(gs::integers::<i64>().min_value(0).max_value(99));
        let corrupt = format!("{tok}:{junk}");
        assert!(
            decode_tau_token::<i64>(&corrupt).is_none(),
            "trailing fields after an N-D value must be rejected: {corrupt:?}"
        );
        let corrupt_1d = format!("0:10:{value}:{junk}");
        assert!(
            decode_tau_token::<i64>(&corrupt_1d).is_none(),
            "trailing fields after a 1-D value must be rejected: {corrupt_1d:?}"
        );
    }

    #[hegel::test]
    fn pbt_wal_append_layer_nd_fast_path_replays(tc: TestCase) {
        let entry = tc.draw(entry_gen_i64().filter(|e| !e.taus.is_empty()));
        let Some(layer) = entry_layer(&entry) else {
            return;
        };
        let tmp = NamedTempFile::new().unwrap();
        {
            let mut wal = Wal::open(tmp.path()).unwrap();
            wal.append_layer(&entry.lens, &layer).unwrap();
        }
        let mut store: InMemory<i64> = InMemory::with_threshold(1024);
        Wal::open(tmp.path()).unwrap().replay(&mut store).unwrap();
        let Some((c, v)) = entry.taus.first() else {
            return;
        };
        assert_eq!(
            store.at(&entry.lens, c[0].0),
            Some(*v),
            "replay must reconstruct the N-D layer"
        );
    }

    #[hegel::test]
    fn pbt_wal_rotate_twice_in_same_millisecond_keeps_both_archives(tc: TestCase) {
        let a = tc.draw(entry_gen_i64().filter(|e| !e.taus.is_empty()));
        let b = tc.draw(entry_gen_i64().filter(|e| !e.taus.is_empty()));
        let dir = tempfile::tempdir().unwrap();
        let wal_path = dir.path().join("t.wal");
        let mut wal = Wal::open(&wal_path).unwrap();
        wal.append(&a).unwrap();
        let lines = wal.raw_schema_lines().unwrap();
        wal.rotate::<i64>(&lines, &[]).unwrap();
        wal.append(&b).unwrap();
        let lines = wal.raw_schema_lines().unwrap();
        wal.rotate::<i64>(&lines, &[]).unwrap();

        let archives: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(std::result::Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| {
                n.starts_with("t.wal.")
                    && n != "t.wal.tmp"
                    && std::path::Path::new(n)
                        .extension()
                        .is_none_or(|ext| !ext.eq_ignore_ascii_case("lock"))
            })
            .collect();
        assert_eq!(
            archives.len(),
            2,
            "two rotations in the same millisecond must keep both archives: {archives:?}"
        );
    }

    #[hegel::test]
    fn pbt_wal_open_recovers_live_file_from_newest_archive(tc: TestCase) {
        let older = tc.draw(entry_gen_i64().filter(|e| !e.taus.is_empty()));
        let newer = tc.draw(entry_gen_i64().filter(|e| !e.taus.is_empty()));
        let dir = tempfile::tempdir().unwrap();
        let wal_path = dir.path().join("t.wal");
        {
            let mut wal = Wal::open(&wal_path).unwrap();
            wal.append(&older).unwrap();
            let lines = wal.raw_schema_lines().unwrap();
            wal.rotate::<i64>(&lines, &[]).unwrap();
            wal.append(&newer).unwrap();
            let lines = wal.raw_schema_lines().unwrap();
            wal.rotate::<i64>(&lines, &[]).unwrap();
        }
        // Simulate a crash between a rotation's two renames: no live file.
        fs::remove_file(&wal_path).unwrap();
        assert!(!wal_path.exists());

        let mut store: InMemory<i64> = InMemory::with_threshold(1024);
        let wal = Wal::open(&wal_path).unwrap();
        assert!(
            wal_path.exists(),
            "open must self-heal from the newest archive"
        );
        wal.replay(&mut store).unwrap();

        let Some((c, v)) = newer.taus.first() else {
            return;
        };
        assert_eq!(
            store.at(&newer.lens, c[0].0),
            Some(*v),
            "replay must recover the newest archive's content"
        );
    }

    #[hegel::test]
    fn pbt_poisoned_wal_rejects_appends_until_reopen(tc: TestCase) {
        let entry = tc.draw(entry_gen_i64());
        let tmp = NamedTempFile::new().unwrap();
        let mut wal = Wal::open(tmp.path()).unwrap();
        wal.poison_for_test();
        let err = wal.append(&entry).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Other);
        assert!(
            err.to_string().contains("poisoned"),
            "error must name the poison: {err}"
        );
        let mut reopened = Wal::open(tmp.path()).unwrap();
        reopened.append(&entry).unwrap();
    }
}
