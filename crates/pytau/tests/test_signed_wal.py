"""Signed WAL behaviour. Skipped unless the wheel was built with the
``signing`` feature (``maturin develop --features signing``)."""

import shutil

import pytest

import tau

pytestmark = pytest.mark.skipif(
    not hasattr(tau.Tau, "open_wal_signed"),
    reason="signing feature not built",
)


def test_signed_roundtrip_copied_file_verifies(tmp_path):
    wal = str(tmp_path / "core.wal")
    engine = tau.Tau.open_wal_signed(wal)
    temp = engine.create_lens("temp", float)
    temp.append(0, 3600, 18.5)

    # Transport is a plain file copy. No key file travels with it.
    replica_path = str(tmp_path / "replica.wal")
    shutil.copy(wal, replica_path)
    replica = tau.Tau.open_wal_verifying(replica_path)
    assert replica["temp"].at(1800) == 18.5
    with pytest.raises(tau.TauError):
        replica["temp"].append(0, 10, 1.0)


def test_signed_key_file_and_fingerprint(tmp_path):
    key_path = str(tmp_path / "signer.key")
    fingerprint = tau.Tau.generate_signing_key(key_path)
    assert len(fingerprint) == 64
    assert tau.Tau.generate_signing_key(key_path) == fingerprint


def test_signed_tampered_copy_rejected(tmp_path):
    wal = tmp_path / "core.wal"
    engine = tau.Tau.open_wal_signed(str(wal))
    temp = engine.create_lens("temp", float)
    temp.append(0, 3600, 18.5)
    del engine, temp

    raw = wal.read_bytes()
    tampered = raw.replace(b"18.5", b"18.6")
    assert tampered != raw
    bad = tmp_path / "bad.wal"
    bad.write_bytes(tampered)
    with pytest.raises(OSError):
        tau.Tau.open_wal_verifying(str(bad))
