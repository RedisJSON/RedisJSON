use super::*;

#[test]
fn bubbles_in_both_directions_without_duplicates() {
    let mut entries = Entries::default();
    for (ts, path) in [
        (30, "a"),
        (10, "b"),
        (20, "c"),
        (5, "a"),
        (40, "a"),
        (20, "b"),
    ] {
        assert!(set(&mut entries, ts, vec![path.into()], None));
        assert!(entries.is_sorted_by_key(|entry| entry.deadline_ms));
    }
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[0].deadline_ms, 20);
    assert_eq!(entries[1].deadline_ms, 20);
    assert_eq!(entries[2].deadline_ms, 40);
    assert_eq!(entries[2].path, ["a"]);
}

#[test]
fn sweeps_only_entries_past_their_deadline() {
    let mut entries = Entries::default();
    for (ts, path) in [(10, "a"), (20, "b"), (30, "c")] {
        assert!(set(&mut entries, ts, vec![path.into()], None));
    }
    let mut swept = Vec::new();
    let processed = sweep_due(&mut entries, 20, |path| {
        swept.push(path.to_vec());
        Ok(())
    });
    assert_eq!(processed.unwrap(), 1);
    assert_eq!(swept, [["a"]]);
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].deadline_ms, 20);
}

#[test]
fn load_checks_metadata_invariants() {
    let entry = |deadline_ms, path: &[&str]| Entry {
        deadline_ms,
        path: path.iter().map(|s| (*s).to_owned()).collect(),
    };
    assert!(valid_entries(&[entry(0, &["a"]), entry(0, &[""])]));
    for invalid in [
        vec![entry(0, &["a"]), entry(1, &["a"])],
        vec![entry(2, &["b"]), entry(1, &["a"])],
        vec![entry(0, &[])],
        vec![entry(MAX_TIMESTAMP + 1, &["x"])],
    ] {
        assert!(!valid_entries(&invalid));
    }
}
