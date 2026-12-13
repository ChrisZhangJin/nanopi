use super::*;
use std::cell::Cell;

/// A temporary nanopi home with a usable default profile. Nothing here
/// touches the environment or the real scheduler.
fn home_with(config: Option<&str>) -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    if let Some(config) = config {
        fs::write(dir.path().join("config.toml"), config).unwrap();
    }
    let store = Store::at(dir.path());
    store.init().unwrap();
    (dir, store)
}

fn configured() -> (tempfile::TempDir, Store) {
    home_with(Some(
        "model = 'mock-model'\napi_key = 'dummy-key'\nbase_url = 'http://127.0.0.1:9'\n",
    ))
}

fn sched(paused: Option<&str>) -> Schedule {
    Schedule {
        backend: Backend::Systemd,
        time: "04:10".into(),
        profile: "default".into(),
        endpoint: "http://127.0.0.1:9".into(),
        model: "mock-model".into(),
        protocol: "OpenAi".into(),
        vendor: "generic".into(),
        paused: paused.map(Into::into),
    }
}

/// Fake install: records the call, writes what the real one leaves
/// behind (a schedule and the `configured` choice).
fn fake_install<'a>(
    calls: &'a Cell<u32>,
) -> impl FnOnce(&Store, &crate::profile::Endpoint) -> Result<Option<String>> + 'a {
    move |store, ep| {
        calls.set(calls.get() + 1);
        assert_eq!(ep.model, "mock-model");
        save(store, &sched(None))?;
        store.replace(&store.root.join("schedule-choice"), "configured\n")?;
        Ok(Some("installed".into()))
    }
}

fn no_detect() -> Result<Backend> {
    panic!("scheduler must not be probed")
}

#[test]
fn first_launch_installs_without_asking_and_announces_once() {
    let (_d, store) = configured();
    let calls = Cell::new(0);
    let line = offer_in(
        &store,
        "default",
        || Ok(Backend::Systemd),
        fake_install(&calls),
    )
    .unwrap()
    .unwrap();
    assert_eq!(calls.get(), 1);
    assert_eq!(
        line,
        "Nightly Dream scheduled daily at 03:00 via systemd user timer using mock-model; /dream schedule pause|remove to stop."
    );
    // The next launch leaves it alone and prints nothing.
    let again = Cell::new(0);
    assert!(offer_in(&store, "default", no_detect, fake_install(&again))
        .unwrap()
        .is_none());
    assert_eq!(again.get(), 0);
}

#[test]
fn never_choice_is_respected() {
    let (_d, store) = configured();
    store
        .replace(&store.root.join("schedule-choice"), "never\n")
        .unwrap();
    let calls = Cell::new(0);
    assert!(offer_in(&store, "default", no_detect, fake_install(&calls))
        .unwrap()
        .is_none());
    assert_eq!(calls.get(), 0);
    assert!(load(&store).unwrap().is_none());
}

#[test]
fn existing_paused_schedule_is_untouched() {
    let (_d, store) = configured();
    save(&store, &sched(Some("paused by user"))).unwrap();
    let path = store.root.join("schedule.json");
    let before = fs::read_to_string(&path).unwrap();
    let calls = Cell::new(0);
    assert!(offer_in(&store, "default", no_detect, fake_install(&calls))
        .unwrap()
        .is_none());
    assert_eq!(calls.get(), 0);
    assert_eq!(fs::read_to_string(&path).unwrap(), before);
    assert!(!exists(&store.root.join("schedule-choice")));
}

#[test]
fn removed_schedule_is_not_reinstalled() {
    let (_d, store) = configured();
    save(&store, &sched(None)).unwrap();
    let stopped = Cell::new(false);
    let msg = change_with(&store, true, |_, _, remove| {
        assert!(remove);
        stopped.set(true);
        Ok(())
    })
    .unwrap();
    assert!(stopped.get());
    assert!(msg.contains("/dream schedule enable"));
    assert!(load(&store).unwrap().is_none());
    assert_eq!(
        fs::read_to_string(store.root.join("schedule-choice")).unwrap(),
        "removed\n"
    );
    let calls = Cell::new(0);
    assert!(offer_in(&store, "default", no_detect, fake_install(&calls))
        .unwrap()
        .is_none());
    assert_eq!(calls.get(), 0);
}

#[test]
fn pause_does_not_record_a_choice() {
    let (_d, store) = configured();
    save(&store, &sched(None)).unwrap();
    change_with(&store, false, |_, _, remove| {
        assert!(!remove);
        Ok(())
    })
    .unwrap();
    assert!(load(&store).unwrap().unwrap().paused.is_some());
    assert!(!exists(&store.root.join("schedule-choice")));
}

#[test]
fn unavailable_backend_warns_once_and_installs_nothing() {
    let (_d, store) = configured();
    let calls = Cell::new(0);
    let unavailable = || Err(anyhow::anyhow!("no scheduler here"));
    let first = offer_in(&store, "default", unavailable, fake_install(&calls)).unwrap();
    assert!(first
        .unwrap()
        .contains("Dream scheduling unavailable: no scheduler here"));
    let second = offer_in(&store, "default", unavailable, fake_install(&calls)).unwrap();
    assert!(second.is_none());
    assert_eq!(calls.get(), 0);
    assert!(load(&store).unwrap().is_none());
    assert!(!exists(&store.root.join("schedule-choice")));
    // Once a scheduler appears, the default install goes ahead.
    assert!(offer_in(
        &store,
        "default",
        || Ok(Backend::Cron),
        fake_install(&calls)
    )
    .unwrap()
    .unwrap()
    .contains("via user crontab"));
    assert_eq!(calls.get(), 1);
    assert!(!exists(&store.root.join("schedule-unavailable")));
}

#[test]
fn missing_profile_is_skipped_silently_and_retried_later() {
    let (dir, store) = home_with(None);
    let calls = Cell::new(0);
    assert!(offer_in(
        &store,
        "default",
        || Ok(Backend::Systemd),
        fake_install(&calls)
    )
    .unwrap()
    .is_none());
    assert_eq!(calls.get(), 0);
    assert!(!exists(&store.root.join("schedule-choice")));
    fs::write(
        dir.path().join("config.toml"),
        "model = 'mock-model'\napi_key = 'dummy-key'\nbase_url = 'http://127.0.0.1:9'\n",
    )
    .unwrap();
    assert!(offer_in(
        &store,
        "default",
        || Ok(Backend::Systemd),
        fake_install(&calls)
    )
    .unwrap()
    .is_some());
    assert_eq!(calls.get(), 1);
}

#[test]
fn install_failure_is_one_warning_not_an_error() {
    let (_d, store) = configured();
    let line = offer_in(
        &store,
        "default",
        || Ok(Backend::Systemd),
        |_, _| Err(anyhow::anyhow!("timer refused")),
    )
    .unwrap()
    .unwrap();
    assert!(line.starts_with("Nightly Dream could not be scheduled: timer refused"));
}

#[test]
fn startup_path_never_reads_stdin() {
    let src = include_str!("../schedule.rs");
    let start = src.find("pub fn offer()").unwrap();
    let end = src.find("#[cfg(test)]").unwrap();
    let body = &src[start..end];
    assert!(!body.contains("stdin"), "offer() must not read stdin");
    assert!(!body.contains("read_line"), "offer() must not prompt");
}
