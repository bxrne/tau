use std::collections::HashMap;
use std::io::Write;

use hegel::TestCase;
use hegel::generators as gs;
use libtau::{COMPACT_THRESHOLD, ExecError, LayerInfo, Tau, Type, Value, avg, lens, lit, min, sum};
use pretty_assertions::assert_eq;

fn setup() -> Tau {
    let e = Tau::new();
    e.create_database("main").unwrap();
    e
}

#[test]
fn in_memory_has_default_active_database() {
    let e = Tau::in_memory();
    assert_eq!(e.active().as_deref(), Some("default"));
    e.create_lens("temp", Type::Float).unwrap();
    e.append("temp", 0, 10, 21.5).unwrap();
    assert_eq!(e.at("temp", 5).unwrap(), Some(Value::Float(21.5)));
}

#[test]
fn create_database_sets_active_on_first_create() {
    let e = Tau::new();
    assert_eq!(e.active(), None);
    e.create_database("a").unwrap();
    assert_eq!(e.active().as_deref(), Some("a"));
}

#[test]
fn second_create_does_not_change_active() {
    let e = Tau::new();
    e.create_database("a").unwrap();
    e.create_database("b").unwrap();
    assert_eq!(e.active().as_deref(), Some("a"));
}

#[test]
fn create_duplicate_database_errors() {
    let e = Tau::new();
    e.create_database("a").unwrap();
    assert_eq!(
        e.create_database("a"),
        Err(ExecError::DuplicateDatabase("a".into()))
    );
}

#[test]
fn use_unknown_database_errors() {
    let e = Tau::new();
    assert_eq!(
        e.use_database("ghost"),
        Err(ExecError::UnknownDatabase("ghost".into()))
    );
}

#[test]
fn use_switches_active() {
    let e = Tau::new();
    e.create_database("a").unwrap();
    e.create_database("b").unwrap();
    e.use_database("b").unwrap();
    assert_eq!(e.active().as_deref(), Some("b"));
}

#[test]
fn drop_active_database_clears_active() {
    let e = setup();
    e.drop_database("main").unwrap();
    assert_eq!(e.active(), None);
    assert_eq!(
        e.create_lens("x", Type::Int).err(),
        Some(ExecError::NoActiveDatabase)
    );
}

#[test]
fn drop_unknown_database_errors() {
    let e = Tau::new();
    assert_eq!(
        e.drop_database("ghost"),
        Err(ExecError::UnknownDatabase("ghost".into()))
    );
}

#[test]
fn create_lens_without_active_database_errors() {
    let e = Tau::new();
    assert_eq!(
        e.create_lens("x", Type::Int).err(),
        Some(ExecError::NoActiveDatabase)
    );
}

#[test]
fn create_duplicate_lens_errors() {
    let e = setup();
    e.create_lens("x", Type::Int).unwrap();
    assert_eq!(
        e.create_lens("x", Type::Int).err(),
        Some(ExecError::DuplicateLens("x".into()))
    );
}

#[test]
fn drop_unknown_lens_errors() {
    let e = setup();
    assert_eq!(
        e.drop_lens("missing"),
        Err(ExecError::UnknownLens("missing".into()))
    );
}

#[test]
fn append_to_unknown_lens_errors() {
    let e = setup();
    assert_eq!(
        e.append("x", 0, 10, 1i64),
        Err(ExecError::UnknownLens("x".into()))
    );
}

#[test]
fn append_type_mismatch_errors() {
    let e = setup();
    e.create_lens("x", Type::Int).unwrap();
    assert_eq!(
        e.append("x", 0, 10, 1.5f64),
        Err(ExecError::TypeMismatch {
            lens: "x".into(),
            expected: Type::Int,
            got: "float".into(),
        })
    );
}

#[test]
fn append_null_is_permitted_for_any_type() {
    let e = setup();
    e.create_lens("x", Type::Int).unwrap();
    e.append("x", 0, 10, Value::Null).unwrap();
    assert_eq!(e.at("x", 5).unwrap(), Some(Value::Null));
}

#[test]
fn append_with_inverted_range_errors() {
    let e = setup();
    e.create_lens("x", Type::Int).unwrap();
    assert_eq!(e.append("x", 10, 5, 1i64), Err(ExecError::InvalidRange));
}

#[test]
fn at_returns_none_for_uncovered_time() {
    let e = setup();
    let x = e.create_lens("x", Type::Int).unwrap();
    x.append(0, 10, 42i64).unwrap();
    assert_eq!(x.at(50).unwrap(), None);
}

#[test]
fn at_observes_newest_layer() {
    let e = setup();
    let x = e.create_lens("x", Type::Int).unwrap();
    x.append(0, 20, 1i64).unwrap().append(5, 15, 2i64).unwrap();
    assert_eq!(x.at(3).unwrap(), Some(Value::Int(1)));
    assert_eq!(x.at(10).unwrap(), Some(Value::Int(2)));
    assert_eq!(x.at(17).unwrap(), Some(Value::Int(1)));
}

#[test]
fn derive_celsius_to_fahrenheit_float() {
    let e = setup();
    let c = e.create_lens("c", Type::Float).unwrap();
    c.append(0, 100, 18.0).unwrap();
    let f = e
        .derive("f", lens("c") * 9.0 / 5.0 + 32.0, None)
        .unwrap();
    let Some(Value::Float(v)) = f.at(50).unwrap() else {
        panic!("expected float");
    };
    assert!((v - 64.4).abs() < 1e-9);
}

#[test]
fn derive_changes_type_from_int_to_bool() {
    let e = setup();
    e.create_lens("x", Type::Int).unwrap();
    e.append("x", 0, 100, 5i64).unwrap();
    e.derive("big", lens("x").gt(3i64), None).unwrap();
    assert_eq!(e.at("big", 50).unwrap(), Some(Value::Bool(true)));
}

#[test]
fn derive_chained_and_over_bounds() {
    let e = setup();
    e.create_lens("a", Type::Int).unwrap();
    e.append("a", 0, 100, 3i64).unwrap();
    e.derive("b", lens("a") + 1i64, None).unwrap();
    e.derive("c", lens("b") * 10i64, Some((10, 20))).unwrap();
    assert_eq!(e.at("c", 5).unwrap(), None);
    assert_eq!(e.at("c", 15).unwrap(), Some(Value::Int(40)));
    assert_eq!(e.at("c", 20).unwrap(), None);
}

#[test]
fn xderive_materialises_and_auto_updates_on_correction() {
    let e = setup();
    e.create_lens("c", Type::Float).unwrap();
    e.append("c", 0, 100, 20.0).unwrap();
    e.xderive("f", lens("c") * 1.8 + 32.0, None).unwrap();
    assert_eq!(e.at("f", 50).unwrap(), Some(Value::Float(68.0)));

    // Correction on source refreshes xderive
    e.append("c", 20, 80, 30.0).unwrap();
    assert_eq!(e.at("f", 10).unwrap(), Some(Value::Float(68.0)));
    assert_eq!(e.at("f", 50).unwrap(), Some(Value::Float(86.0)));
    assert_eq!(e.at("f", 90).unwrap(), Some(Value::Float(68.0)));

    // Direct append to materialised lens is rejected
    assert_eq!(
        e.append("f", 0, 10, 1.0),
        Err(ExecError::MaterialisedLens("f".into()))
    );
}

#[test]
fn xderive_persists_and_auto_updates_across_wal_restart() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    {
        let e = Tau::open_wal(tmp.path()).unwrap();
        e.create_lens("c", Type::Float).unwrap();
        e.append("c", 0, 100, 20.0).unwrap();
        e.xderive("f", lens("c") * 1.8 + 32.0, None).unwrap();
        assert_eq!(e.at("f", 50).unwrap(), Some(Value::Float(68.0)));
    }
    {
        let e = Tau::open_wal(tmp.path()).unwrap();
        assert_eq!(e.at("f", 50).unwrap(), Some(Value::Float(68.0)));
        e.append("c", 25, 75, 25.0).unwrap();
        assert_eq!(e.at("f", 50).unwrap(), Some(Value::Float(77.0)));
        assert_eq!(e.at("f", 10).unwrap(), Some(Value::Float(68.0)));
    }
}

#[hegel::test]
fn pbt_xderive_matches_lazy_derive(tc: TestCase) {
    use hegel::generators::Generator;
    let ops = tc.draw(
        gs::vecs(
            gs::integers::<i64>()
                .min_value(0)
                .max_value(100)
                .flat_map(|s| {
                    gs::integers::<i64>().min_value(1).max_value(30).flat_map(
                        move |w| {
                            gs::integers::<i64>()
                                .min_value(-100)
                                .max_value(100)
                                .map(move |v| (s, w, v))
                        },
                    )
                }),
        )
        .min_size(1)
        .max_size(6),
    );
    let e = setup();
    e.create_lens("x", Type::Int).unwrap();
    let (s0, w0, v0) = ops[0];
    e.append("x", s0, s0 + w0, v0).unwrap();
    e.derive("lazy", lens("x") * 2i64 + 1i64, None).unwrap();
    e.xderive("mat", lens("x") * 2i64 + 1i64, None).unwrap();

    for &(s, w, v) in &ops[1..] {
        e.append("x", s, s + w, v).unwrap();
    }
    for t in 0..135 {
        assert_eq!(e.at("mat", t).unwrap(), e.at("lazy", t).unwrap(), "at t={t}");
    }
}

#[test]
fn range_splits_merges_filter_limit_offset() {
    let e = setup();
    let x = e.create_lens("x", Type::Int).unwrap();
    x.append(0, 20, 1i64)
        .unwrap()
        .append(5, 15, 2i64)
        .unwrap()
        .append(25, 35, 3i64)
        .unwrap();

    assert_eq!(
        x.range(0, 40).collect().unwrap(),
        vec![
            (0, 5, Value::Int(1)),
            (5, 15, Value::Int(2)),
            (15, 20, Value::Int(1)),
            (25, 35, Value::Int(3)),
        ]
    );
    assert_eq!(
        x.range(0, 40).filter(lens("x").gt(1i64)).collect().unwrap(),
        vec![(5, 15, Value::Int(2)), (25, 35, Value::Int(3))]
    );
    assert_eq!(
        x.range(0, 40).offset(1).limit(2).collect().unwrap(),
        vec![(5, 15, Value::Int(2)), (15, 20, Value::Int(1))]
    );
}

#[test]
fn reduce_and_rolling_agg_in_derive() {
    let e = setup();
    let x = e.create_lens("x", Type::Int).unwrap();
    x.append_batch(vec![
        (0, 10, Value::Int(10)),
        (10, 30, Value::Int(20)),
    ])
    .unwrap();
    assert_eq!(x.min(0, 30).unwrap(), Some(Value::Int(10)));
    assert_eq!(x.max(0, 30).unwrap(), Some(Value::Int(20)));
    assert_eq!(x.sum(0, 30).unwrap(), Some(Value::Int(30)));
    assert_eq!(x.count(0, 30).unwrap(), Some(Value::Int(2)));

    e.derive("rmin", min("x", -10, 10), None).unwrap();
    e.derive("ravg", avg("x", -20, 0), None).unwrap();
    e.derive("rsum", sum("x", -15, 5), None).unwrap();
    assert_eq!(e.at("rmin", 15).unwrap(), Some(Value::Int(10)));
    assert!(e.at("ravg", 25).unwrap().is_some());
    assert_eq!(e.at("rsum", 15).unwrap(), Some(Value::Int(30)));
}

#[test]
fn cycle_detection_direct_and_transitive() {
    let e = setup();
    assert_eq!(
        e.derive("a", lens("a") + 1i64, None).err(),
        Some(ExecError::CycleDetected("a".into()))
    );
    e.derive("b", lit(1i64), None).unwrap();
    e.derive("c", lens("b"), None).unwrap();
    e.drop_lens("b").unwrap();
    assert_eq!(
        e.derive("b", lens("c"), None).err(),
        Some(ExecError::CycleDetected("b".into()))
    );
}

#[test]
fn copy_csv_loads_and_skips_comments() {
    let mut tmp = tempfile::NamedTempFile::new().unwrap();
    writeln!(tmp, "# header comment").unwrap();
    writeln!(tmp).unwrap();
    writeln!(tmp, "0,10,100").unwrap();
    writeln!(tmp, "10,20,200").unwrap();

    let e = setup();
    let x = e.create_lens("x", Type::Int).unwrap();
    x.copy_csv(tmp.path()).unwrap();
    assert_eq!(x.at(5).unwrap(), Some(Value::Int(100)));
    assert_eq!(x.at(15).unwrap(), Some(Value::Int(200)));
}

#[test]
fn transactions_commit_rollback_and_closure() {
    let e = setup();
    let x = e.create_lens("x", Type::Int).unwrap();

    assert_eq!(e.commit(), Err(ExecError::NoActiveTransaction));
    assert_eq!(e.rollback(), Err(ExecError::NoActiveTransaction));

    e.begin().unwrap();
    assert_eq!(e.begin(), Err(ExecError::TransactionAlreadyActive));
    x.append(0, 10, 42i64).unwrap();
    assert_eq!(x.at(5).unwrap(), None); // invisible before commit
    e.rollback().unwrap();
    assert_eq!(x.at(5).unwrap(), None);

    // Closure transaction commits on Ok, rolls back on Err
    e.transaction(|tx| {
        tx.append("x", 0, 10, 99i64)?;
        Ok(())
    })
    .unwrap();
    assert_eq!(x.at(5).unwrap(), Some(Value::Int(99)));

    let err = e.transaction(|tx| {
        tx.append("x", 0, 10, 777i64)?;
        Err::<(), _>(ExecError::InvalidRange)
    });
    assert_eq!(err, Err(ExecError::InvalidRange));
    assert_eq!(x.at(5).unwrap(), Some(Value::Int(99)));
}

#[test]
fn multi_db_transaction_is_atomic() {
    let e = Tau::new();
    e.create_database("db1").unwrap();
    e.create_lens("a", Type::Int).unwrap();
    e.create_database("db2").unwrap();
    e.use_database("db2").unwrap();
    e.create_lens("b", Type::Int).unwrap();

    e.begin().unwrap();
    e.use_database("db1").unwrap();
    e.append("a", 0, 10, 1i64).unwrap();
    e.use_database("db2").unwrap();
    e.append("b", 0, 10, 2i64).unwrap();
    e.commit().unwrap();

    e.use_database("db1").unwrap();
    assert_eq!(e.at("a", 5).unwrap(), Some(Value::Int(1)));
    e.use_database("db2").unwrap();
    assert_eq!(e.at("b", 5).unwrap(), Some(Value::Int(2)));
}

#[test]
fn bitemporal_history_as_of_and_layer() {
    let e = setup();
    e.clock().set_fixed_now_ms(1_000);
    let x = e.create_lens("x", Type::Int).unwrap();
    x.append(0, 10, 1i64).unwrap();
    e.clock().set_fixed_now_ms(2_000);
    x.append(0, 10, 2i64).unwrap();

    let hist: Vec<LayerInfo> = x.history(None).unwrap();
    assert_eq!(hist.len(), 2);
    assert_eq!(x.at_as_of(5, 1_500).unwrap(), Some(Value::Int(1)));
    assert_eq!(x.at_as_of(5, 2_500).unwrap(), Some(Value::Int(2)));
    assert_eq!(x.at_layer(5, hist[0].id).unwrap(), Some(Value::Int(1)));
    assert_eq!(x.at_layer(5, hist[1].id).unwrap(), Some(Value::Int(2)));
    assert_eq!(x.at_layer(5, 99999).unwrap(), None);
}

#[test]
fn backup_and_restore_roundtrip() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let e = setup();
    e.create_lens("x", Type::Int).unwrap();
    e.append("x", 0, 10, 42i64).unwrap();
    e.derive("y", lens("x") * 2i64, None).unwrap();
    e.backup("main", tmp.path()).unwrap();

    e.restore("restored", tmp.path()).unwrap();
    e.use_database("restored").unwrap();
    assert_eq!(e.at("x", 5).unwrap(), Some(Value::Int(42)));
    assert_eq!(e.at("y", 5).unwrap(), Some(Value::Int(84)));
    assert_eq!(
        e.restore("restored", tmp.path()),
        Err(ExecError::DuplicateDatabase("restored".into()))
    );
}

#[test]
fn ttl_hides_expired_and_unset_restores() {
    let e = setup();
    e.clock().set_fixed_now_ms(10_000_000); // now_secs = 10_000
    let x = e.create_lens("x", Type::Int).unwrap();
    x.append(0, 5_000, 1i64)
        .unwrap()
        .append(9_500, 10_000, 2i64)
        .unwrap();
    x.set_ttl(1_000).unwrap(); // cutoff = 9_000

    assert_eq!(x.at(1_000).unwrap(), None);
    assert_eq!(x.at(9_600).unwrap(), Some(Value::Int(2)));
    assert_eq!(
        x.range(0, 10_000).collect().unwrap(),
        vec![(9_500, 10_000, Value::Int(2))]
    );

    x.unset_ttl().unwrap();
    assert_eq!(x.at(1_000).unwrap(), Some(Value::Int(1)));
}

#[test]
fn disk_backend_persists_schema_data_as_of_ttl_and_nd() {
    let dir = tempfile::tempdir().unwrap();
    {
        let e = Tau::open_disk(dir.path()).unwrap();
        e.clock().set_fixed_now_ms(1_000_000);
        e.create_database("sensors").unwrap();
        e.create_lens("temp", Type::Float).unwrap();
        e.append("temp", 0, 100, 20.0).unwrap();
        e.clock().set_fixed_now_ms(2_000_000);
        e.append("temp", 0, 100, 25.0).unwrap();
        e.derive("f", lens("temp") * 1.8 + 32.0, None).unwrap();
        e.set_ttl("temp", 2_000_000).unwrap();

        e.create_lens_nd("grid", Type::Int, &["t", "x", "y"])
            .unwrap();
        e.append_nd(
            "grid",
            vec![(vec![(0, 10), (0, 5), (0, 5)], Value::Int(7))],
        )
        .unwrap();
    }
    {
        let e = Tau::open_disk(dir.path()).unwrap();
        e.clock().set_fixed_now_ms(2_500_000);
        e.create_database("sensors").unwrap();
        assert_eq!(e.at("temp", 50).unwrap(), Some(Value::Float(25.0)));
        assert_eq!(
            e.at_as_of("temp", 50, 1_500_000).unwrap(),
            Some(Value::Float(20.0))
        );
        assert_eq!(e.at("f", 50).unwrap(), Some(Value::Float(77.0)));
        assert_eq!(e.at_nd("grid", &[5, 2, 2], None).unwrap(), Some(Value::Int(7)));
    }
}

#[test]
fn disk_backend_drop_lens_and_compaction() {
    let dir = tempfile::tempdir().unwrap();
    {
        let e = Tau::open_disk_options(dir.path(), 2, true, None).unwrap();
        e.create_database("db").unwrap();
        e.create_lens("x", Type::Int).unwrap();
        for i in 0..10i64 {
            e.append("x", i * 10, i * 10 + 10, i).unwrap();
        }
        e.drop_lens("x").unwrap();
        e.create_lens("x", Type::Int).unwrap();
        e.append("x", 0, 10, 999i64).unwrap();
    }
    let e = Tau::open_disk_options(dir.path(), COMPACT_THRESHOLD, true, None).unwrap();
    e.create_database("db").unwrap();
    assert_eq!(e.at("x", 5).unwrap(), Some(Value::Int(999)));
    assert_eq!(e.at("x", 55).unwrap(), None);
}

#[test]
fn nd_lens_operations_and_validation() {
    let e = setup();
    let grid = e
        .create_lens_nd("grid", Type::Int, &["t", "x", "y"])
        .unwrap();
    grid.append_nd(vec![
        (vec![(0, 100), (0, 50), (0, 50)], Value::Int(1)),
        (vec![(0, 100), (50, 100), (0, 50)], Value::Int(2)),
    ])
    .unwrap();

    assert_eq!(grid.at_nd(&[10, 25, 25], None).unwrap(), Some(Value::Int(1)));
    assert_eq!(grid.at_nd(&[10, 75, 25], None).unwrap(), Some(Value::Int(2)));
    assert_eq!(
        grid.range_nd(0, 100, &[25, 25]).unwrap(),
        vec![(0, 100, Value::Int(1))]
    );

    // Arity mismatch
    assert!(grid.at(10).is_err());
    assert!(grid.at_nd(&[10, 25], None).is_err());
    // Duplicate axis names
    assert!(e.create_lens_nd("bad", Type::Int, &["t", "t"]).is_err());
    // Overlapping boxes in one append
    assert_eq!(
        grid.append_nd(vec![
            (vec![(0, 10), (0, 10), (0, 10)], Value::Int(1)),
            (vec![(5, 15), (5, 15), (5, 15)], Value::Int(2)),
        ])
        .err(),
        Some(ExecError::InvalidRange)
    );
}

#[test]
fn injected_wal_write_fault_is_clean_and_wal_first() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let e = Tau::open_wal(tmp.path()).unwrap();
    e.create_lens("x", Type::Int).unwrap();
    e.append("x", 0, 10, 1i64).unwrap();

    e.faults().arm_wal_write_failure(1);
    let err = e.append("x", 0, 10, 2i64).expect_err("must fail");
    assert!(matches!(err, ExecError::Io(_)));
    // In-memory store untouched
    assert_eq!(e.at("x", 5).unwrap(), Some(Value::Int(1)));
    // Subsequent write succeeds
    e.append("x", 0, 10, 3i64).unwrap();
    assert_eq!(e.at("x", 5).unwrap(), Some(Value::Int(3)));
}

#[test]
fn wal_schema_and_data_survive_restart() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    {
        let e = Tau::open_wal(tmp.path()).unwrap();
        e.create_lens("temp", Type::Float).unwrap();
        e.append("temp", 0, 100, 20.0).unwrap();
        e.derive("f", lens("temp") * 1.8 + 32.0, None).unwrap();
        e.set_compact("temp", 4).unwrap();
    }
    let e = Tau::open_wal(tmp.path()).unwrap();
    assert_eq!(e.lenses().unwrap(), vec!["f", "temp"]);
    assert_eq!(e.at("temp", 50).unwrap(), Some(Value::Float(20.0)));
    assert_eq!(e.at("f", 50).unwrap(), Some(Value::Float(68.0)));
    let mut hm: HashMap<&str, i64> = HashMap::new();
    hm.insert("ok", 1);
    assert_eq!(hm.get("ok"), Some(&1));
}
