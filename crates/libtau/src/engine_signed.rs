//! Signed-WAL entry points on [`Tau`]. Lives apart from `engine.rs` so the
//! signing surface stays in one place.

use std::io;
use std::path::Path;

use crate::engine::Tau;
use crate::services::store::COMPACT_THRESHOLD;
use crate::signing::HybridSigningKey;

impl Tau {
    /// Single-file WAL-backed database where every entry carries a hybrid
    /// Ed25519 + ML-DSA-65 signature chained to the WAL genesis key.
    /// Replay verifies signatures and the hash chain before serving reads.
    ///
    /// # Errors
    ///
    /// Returns the I/O error of opening or replaying the WAL, an
    /// invalid-data error when the file is unsigned, was signed by a
    /// different key, or fails verification.
    pub fn open_wal_signed(path: impl AsRef<Path>, key: HybridSigningKey) -> io::Result<Self> {
        Self::open_wal_signed_threshold(path, key, COMPACT_THRESHOLD)
    }

    /// Signed WAL-backed database with a custom compaction threshold.
    ///
    /// # Errors
    ///
    /// Returns the I/O error of opening or replaying the WAL, or an
    /// invalid-data error when verification fails.
    pub fn open_wal_signed_threshold(
        path: impl AsRef<Path>,
        key: HybridSigningKey,
        compact_threshold: usize,
    ) -> io::Result<Self> {
        let engine = Self::with_threshold(compact_threshold);
        engine.db.open_wal_signed_default(path, key)?;
        Ok(engine)
    }

    /// Read-only signed WAL-backed database. Public keys come from the WAL
    /// genesis line, so a copied WAL file verifies anywhere with no key
    /// file and no allowlist. Writes fail.
    ///
    /// # Errors
    ///
    /// Returns the I/O error of opening or replaying the WAL, or an
    /// invalid-data error when the file is unsigned or fails verification.
    pub fn open_wal_verifying(path: impl AsRef<Path>) -> io::Result<Self> {
        Self::open_wal_verifying_threshold(path, COMPACT_THRESHOLD)
    }

    /// Read-only signed WAL-backed database with a custom compaction threshold.
    ///
    /// # Errors
    ///
    /// Returns the I/O error of opening or replaying the WAL, or an
    /// invalid-data error when verification fails.
    pub fn open_wal_verifying_threshold(
        path: impl AsRef<Path>,
        compact_threshold: usize,
    ) -> io::Result<Self> {
        let engine = Self::with_threshold(compact_threshold);
        engine.db.open_wal_verifying_default(path)?;
        Ok(engine)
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
        clippy::float_cmp
    )]
    use super::*;
    use crate::expr::Type;
    use crate::value::Value;

    fn key(byte: u8) -> HybridSigningKey {
        HybridSigningKey::from_seed_bytes([byte; 64])
    }

    #[test]
    fn signed_engine_roundtrip_and_copied_file_verifies() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("core.wal");
        {
            let engine = Tau::open_wal_signed(&path, key(11)).unwrap();
            let temp = engine.create_lens("temp", Type::Float).unwrap();
            temp.append(0, 3600, 18.5).unwrap();
            temp.append(0, 3600, 20.0).unwrap();
        }
        // Simulate transport by plain file copy (rsync, NFS, object storage).
        let copy = dir.path().join("replica.wal");
        std::fs::copy(&path, &copy).unwrap();
        let replica = Tau::open_wal_verifying(&copy).unwrap();
        let temp = replica.lens("temp");
        assert_eq!(temp.at(1800).unwrap(), Some(Value::Float(20.0)));
        // Read-only: writes fail.
        assert!(temp.append(0, 10, 1.0).is_err());

        // Writer reopen with the same key appends; replica copy diverges
        // only by the new entry, which the writer copy then verifies.
        let writer = Tau::open_wal_signed(&path, key(11)).unwrap();
        writer.lens("temp").append(3600, 7200, 21.0).unwrap();
        drop(writer);
        drop(replica);
        let copy2 = dir.path().join("replica2.wal");
        std::fs::copy(&path, &copy2).unwrap();
        let replica2 = Tau::open_wal_verifying(&copy2).unwrap();
        assert_eq!(
            replica2.lens("temp").at(4000).unwrap(),
            Some(Value::Float(21.0))
        );
    }

    #[test]
    fn signed_engine_rejects_tampered_copy_and_wrong_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("core.wal");
        {
            let engine = Tau::open_wal_signed(&path, key(12)).unwrap();
            let temp = engine.create_lens("temp", Type::Int).unwrap();
            temp.append(0, 100, 7).unwrap();
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let tampered_text = text.replace("0:100:i7", "0:100:i8");
        assert_ne!(tampered_text, text, "tamper must change the entry payload");
        let tampered = dir.path().join("tampered.wal");
        std::fs::write(&tampered, tampered_text).unwrap();
        assert!(Tau::open_wal_verifying(&tampered).is_err());
        assert!(Tau::open_wal_signed(&path, key(13)).is_err());
        assert!(Tau::open_wal(&path).is_err());
    }

    #[test]
    fn signed_shared_wal_two_writers_same_key_converge() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shared.wal");
        let a = Tau::open_wal_signed(&path, key(14)).unwrap();
        let b = Tau::open_wal_signed(&path, key(14)).unwrap();
        let x = a.create_lens("x", Type::Int).unwrap();
        x.append(0, 10, 1).unwrap();
        b.lens("x").append(0, 10, 2).unwrap();
        assert_eq!(b.lens("x").at(5).unwrap(), Some(Value::Int(2)));
        assert_eq!(a.lens("x").at(5).unwrap(), Some(Value::Int(2)));
    }
}
