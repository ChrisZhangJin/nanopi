use super::*;

fn checkpoint(goal: &str) -> WorkCheckpoint {
    WorkCheckpoint {
        source: Some(CheckpointSource::ModelSummary),
        goal: goal.into(),
        constraints: vec!["Keep original history".into()],
        done: vec!["Wrote checkpoint".into()],
        in_progress: vec!["Verify storage".into()],
        blocked: vec!["Waiting for review".into()],
        decisions: vec![("Use JSON".into(), "Preserve structured fields".into())],
        next_steps: vec!["Read it back".into()],
        critical: vec!["See session entries".into()],
        original_message_refs: BTreeSet::from([2, 9]),
    }
}

#[test]
fn checkpoint_round_trips() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("checkpoint.json");
    let expected = checkpoint("Resume work");
    expected.write_atomic(&path).unwrap();
    let actual = WorkCheckpoint::read(&path).unwrap();
    assert_eq!(
        serde_json::to_value(actual).unwrap(),
        serde_json::to_value(expected).unwrap(),
    );
}

#[test]
fn checkpoint_replaces_old_value() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("checkpoint.json");
    checkpoint("Old").write_atomic(&path).unwrap();
    #[cfg(unix)]
    let old_file = std::fs::File::open(&path).unwrap();

    checkpoint("New").write_atomic(&path).unwrap();
    assert_eq!(WorkCheckpoint::read(&path).unwrap().goal, "New");
    #[cfg(unix)]
    {
        let old: WorkCheckpoint = serde_json::from_reader(old_file).unwrap();
        assert_eq!(old.goal, "Old");
    }
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn checkpoint_commit_failure_preserves_old_value() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("checkpoint.json");
    checkpoint("Old").write_atomic(&path).unwrap();
    let old_bytes = std::fs::read(&path).unwrap();

    let err = checkpoint("New")
        .write_with_commit(&path, |destination, bytes| {
            assert_eq!(destination, path);
            let pending: WorkCheckpoint = serde_json::from_slice(bytes).unwrap();
            assert_eq!(pending.goal, "New");
            Err(io::Error::other("injected commit failure"))
        })
        .unwrap_err();
    assert_eq!(err.to_string(), "injected commit failure");
    assert_eq!(std::fs::read(&path).unwrap(), old_bytes);
}
