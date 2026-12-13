use super::*;

fn wm(id: &str, tier: Option<crate::models::Tier>) -> crate::worker_routing::WorkerModel {
    let (account, model) = id.split_once('/').unwrap();
    let mut tags = crate::models::Tags::EMPTY;
    tags.tier = tier;
    crate::worker_routing::WorkerModel {
        id: id.into(),
        account: account.into(),
        model: model.into(),
        tags,
        context: None,
        max_difficulty: crate::worker_routing::default_max_difficulty(model),
    }
}

#[test]
fn dated_snapshots_collapse_and_sort_groups_by_account() {
    use crate::models::Tier;
    let (models, hidden) = ordered_catalogue(vec![
        wm("office/zz-unknown", None),
        wm("office/claude-opus-5-5-20261130", Some(Tier::Frontier)),
        wm("office/claude-opus-5-5", None),
        wm("office/gpt-4.1-2025-04-14", Some(Tier::Mid)),
        wm("office/gpt-4.1", Some(Tier::Mid)),
        wm("office/claude-sonnet-4-5", Some(Tier::Mid)),
        wm("office/claude-haiku-4-5-20251001", Some(Tier::Small)),
        wm("home/qwen3-max", Some(Tier::Mid)),
    ]);
    let pos = |id: &str| models.iter().position(|m| m.id == id).unwrap();
    // Dated with alias hidden; dated without alias kept.
    assert!(hidden[pos("office/claude-opus-5-5-20261130")]);
    assert!(hidden[pos("office/gpt-4.1-2025-04-14")]);
    assert!(!hidden[pos("office/claude-haiku-4-5-20251001")]);
    assert_eq!(hidden.iter().filter(|h| **h).count(), 2);
    // Accounts keep their configured order; within one, best tier first.
    assert_eq!(pos("office/claude-opus-5-5"), 0);
    assert!(pos("office/zz-unknown") > pos("office/claude-haiku-4-5-20251001"));
    assert!(pos("home/qwen3-max") > pos("office/zz-unknown"));
}

#[test]
fn saves_only_target_profile_and_rewrites_its_routing() {
    let home = tempfile::tempdir().unwrap();
    let original = "# keep me\n[orchestrator]\nmodel='office/old'\n[workers]\npool=['office/*']\nauto_worktree=true\n";
    let active = home.path().join("config.toml");
    std::fs::write(&active, original).unwrap();
    let work = crate::profile::create_in(home.path(), "work", Some(&active)).unwrap();
    let a = ProfileAnswers {
        model: Some("office/new".into()),
        pool: Some(vec![]),
        preference: WorkPreference::HighQuality,
        disabled: Some(vec!["home/*".into(), "office/org/model".into()]),
    };
    save_profile_setup(home.path(), &work, &a).unwrap();
    let updated = std::fs::read_to_string(&work).unwrap();
    let cfg: crate::config::Config = toml::from_str(&updated).unwrap();
    assert_eq!(cfg.named_model().unwrap().to_string(), "office/new");
    assert_eq!(cfg.work_preference(), Some(WorkPreference::HighQuality));
    assert_eq!(cfg.workers.unwrap().auto_worktree, Some(true));
    assert!(updated.contains("# keep me"));
    assert!(updated.find("disabled_models").unwrap() < updated.find("[orchestrator]").unwrap());
    let main: crate::config::Config =
        toml::from_str(&std::fs::read_to_string(&active).unwrap()).unwrap();
    assert!(main.disabled_models.is_empty(), "rules are per profile");
    assert_eq!(std::fs::read_to_string(&active).unwrap(), original);
    assert_eq!(
        std::fs::read_to_string(work.with_extension("toml.bak")).unwrap(),
        original
    );
    // Clearing the rules removes the key entirely.
    save_profile_setup(
        home.path(),
        &work,
        &ProfileAnswers {
            model: None,
            pool: None,
            preference: WorkPreference::Auto,
            disabled: Some(vec![]),
        },
    )
    .unwrap();
    let text = std::fs::read_to_string(&work).unwrap();
    assert!(!text.contains("disabled_models"), "{text}");
    assert_eq!(
        toml::from_str::<crate::config::Config>(&text)
            .unwrap()
            .work_preference(),
        Some(WorkPreference::Auto)
    );
}
