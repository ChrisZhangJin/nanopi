use super::*;

fn compiled() -> &'static [ModelInfo] {
    &[
        ModelInfo {
            id: "gpt-5.4",
            vendor: "openai",
            context_window: 1_050_000,
            metadata: Tags::EMPTY,
        },
        ModelInfo {
            id: "gpt-5",
            vendor: "openai",
            context_window: 400_000,
            metadata: Tags::EMPTY,
        },
    ]
}

fn owned(id: &str, vendor: &str, w: u32) -> OwnedModel {
    OwnedModel {
        id: id.into(),
        vendor: vendor.into(),
        context_window: w,
        metadata: Default::default(),
    }
}

/// `models.json` inside a scratch dir that is removed on drop.
fn tmp() -> crate::ScratchPath {
    crate::ScratchPath::file("nanopi-cat-", "models.json")
}

#[test]
fn tags_roundtrip_with_legacy_defaults_and_custom_overlay() {
    let file: CatalogueFile = serde_json::from_str(
        r#"{
            "builtin": [{"id":"claude-opus-4-7","vendor":"anthropic","context_window":200000}],
            "custom": [{"id":"claude-opus-4-7","vendor":"anthropic","context_window":220000,
                "tier":"mid","cost":2,"speed":4,"vision":false,"tools":true,"reasoning":true,
                "max_output":20000,"tags":["tests"]}]
        }"#,
    )
    .unwrap();
    assert!(file.builtin[0].metadata.tier.is_none());
    let models = merge(crate::models::builtin(), &file);
    let tagged = models.iter().find(|m| m.id == "claude-opus-4-7").unwrap();
    assert_eq!(tagged.metadata.tags, Some(&["tests"][..]));
    assert_eq!(tagged.metadata.vision, Some(false));
    assert_eq!(tagged.metadata.max_output, Some(20000));
    let encoded = serde_json::to_value(&to_owned(&[*tagged])[0]).unwrap();
    assert_eq!(encoded["tier"], "mid");
    assert_eq!(encoded["cost"], 2);
    assert_eq!(encoded["speed"], 4);
    assert!(encoded.get("metadata").is_none());
    let fallback = merge(
        crate::models::builtin(),
        &CatalogueFile {
            custom: vec![],
            ..file
        },
    );
    let restored = fallback.iter().find(|m| m.id == "claude-opus-4-7").unwrap();
    assert_eq!(restored.metadata.tier, Some(crate::models::Tier::Frontier));
}

#[test]
fn custom_overrides_builtin_and_adds_unknown() {
    let file = CatalogueFile {
        custom: vec![
            owned("gpt-5", "openai", 123),
            owned("brand-new", "openai", 999),
        ],
        ..Default::default()
    };
    let merged = merge(compiled(), &file);
    let find = |id: &str| merged.iter().find(|m| m.id == id).map(|m| m.context_window);
    assert_eq!(find("gpt-5"), Some(123), "custom must win by id");
    assert_eq!(find("brand-new"), Some(999), "custom must add unknown ids");
    assert_eq!(
        find("gpt-5.4"),
        Some(1_050_000),
        "untouched entry must survive"
    );
}

/// `lookup` is a linear `starts_with` scan, so the merged catalogue
/// MUST stay longest-id-first. Otherwise a user adding `gpt-5`
/// shadows the built-in `gpt-5.4` for every session.
#[test]
fn merge_restores_longest_id_first_ordering() {
    let file = CatalogueFile {
        custom: vec![
            owned("a", "openai", 1),
            owned("a-very-long-model-id", "openai", 2),
        ],
        ..Default::default()
    };
    let merged = merge(compiled(), &file);
    for pair in merged.windows(2) {
        assert!(
            pair[0].id.len() >= pair[1].id.len(),
            "ordering broken: {:?} before {:?}",
            pair[0].id,
            pair[1].id
        );
    }
}

#[test]
fn blank_or_zero_entries_are_ignored() {
    let file = CatalogueFile {
        custom: vec![owned("  ", "openai", 5), owned("zero", "openai", 0)],
        ..Default::default()
    };
    let merged = merge(compiled(), &file);
    assert!(!merged
        .iter()
        .any(|m| m.id.trim().is_empty() || m.context_window == 0));
    assert!(!merged.iter().any(|m| m.id == "zero"));
}

#[test]
fn absent_file_is_written_with_the_builtin_table() {
    let p = tmp();
    let res = load(&p, compiled(), "1.0.0", true);
    assert!(res.diagnostics.is_empty(), "{:?}", res.diagnostics);
    assert!(res.merged.is_none(), "nothing to merge on a fresh write");
    let f: CatalogueFile = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
    assert_eq!(f.generated_by, "1.0.0");
    assert_eq!(f.builtin.len(), 2);
    assert!(f.custom.is_empty());
    assert!(f.comment.contains("custom"));
}

#[test]
fn print_mode_never_creates_the_file() {
    let p = tmp();
    let res = load(&p, compiled(), "1.0.0", false);
    assert!(!p.exists(), "a scripted -p run must not create files");
    assert!(res.merged.is_none());
    assert!(res.diagnostics.is_empty());
}

#[test]
fn same_version_leaves_the_file_byte_identical() {
    let p = tmp();
    load(&p, compiled(), "1.0.0", true);
    let before = std::fs::read_to_string(&p).unwrap();
    let res = load(&p, compiled(), "1.0.0", true);
    assert_eq!(
        std::fs::read_to_string(&p).unwrap(),
        before,
        "must not rewrite"
    );
    assert!(res.merged.is_some());
    assert!(res.diagnostics.is_empty(), "{:?}", res.diagnostics);
}

/// The upgrade path: new built-ins land, the user's own entries
/// survive, and the old file is recoverable.
#[test]
fn version_bump_backs_up_and_preserves_custom() {
    let p = tmp();
    load(&p, compiled(), "1.0.0", true);
    let mut f: CatalogueFile = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
    f.custom.push(owned("my-model", "openai", 7));
    std::fs::write(&p, serde_json::to_string_pretty(&f).unwrap()).unwrap();

    let newer: &'static [ModelInfo] = &[
        ModelInfo {
            id: "gpt-5.4",
            vendor: "openai",
            context_window: 1_050_000,
            metadata: Tags::EMPTY,
        },
        ModelInfo {
            id: "gpt-5",
            vendor: "openai",
            context_window: 400_000,
            metadata: Tags::EMPTY,
        },
        ModelInfo {
            id: "gpt-6",
            vendor: "openai",
            context_window: 2_000_000,
            metadata: Tags::EMPTY,
        },
    ];
    let res = load(&p, newer, "2.0.0", true);

    let after: CatalogueFile = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
    assert_eq!(after.generated_by, "2.0.0");
    assert_eq!(after.builtin.len(), 3, "new built-ins must land");
    assert_eq!(
        after.custom,
        vec![owned("my-model", "openai", 7)],
        "custom preserved verbatim"
    );

    let bak: CatalogueFile =
        serde_json::from_str(&std::fs::read_to_string(p.with_extension("json.bak")).unwrap())
            .unwrap();
    assert_eq!(bak.generated_by, "1.0.0", "previous file recoverable");

    assert_eq!(res.diagnostics.len(), 1, "the refresh must be announced");
    let merged = res.merged.unwrap();
    assert!(merged.iter().any(|m| m.id == "gpt-6"));
    assert!(merged.iter().any(|m| m.id == "my-model"));
}

/// A file stamped by an OLDER nanopi, whose `builtin` carries a stale
/// (wrong) window for `gpt-5` and one entry the current build dropped,
/// plus the user's own `custom`.
fn write_stale_file(p: &Path) {
    let f = CatalogueFile {
        generated_by: "0.1.0".into(),
        comment: String::new(),
        custom: vec![
            owned("my-model", "openai", 7),
            owned("gpt-5.4", "openai", 4242),
        ],
        builtin: vec![
            owned("gpt-5", "openai", 1_000_000),
            owned("dropped", "openai", 5),
        ],
        extra: Default::default(),
    };
    std::fs::write(p, serde_json::to_string_pretty(&f).unwrap()).unwrap();
}

fn window(merged: &[ModelInfo], id: &str) -> Option<u32> {
    merged.iter().find(|m| m.id == id).map(|m| m.context_window)
}

/// Print mode (`allow_write = false`) cannot refresh the file, so the
/// stale `builtin` is still on disk — and must NOT beat the compiled
/// table. `custom` still wins over compiled.
#[test]
fn version_mismatch_without_write_ignores_stale_builtin() {
    let p = tmp();
    write_stale_file(&p);
    let before = std::fs::read_to_string(&p).unwrap();

    let res = load(&p, compiled(), "2.0.0", false);

    assert_eq!(
        std::fs::read_to_string(&p).unwrap(),
        before,
        "print mode must not write"
    );
    assert!(!p.with_extension("json.bak").exists());
    let merged = res.merged.unwrap();
    assert_eq!(
        window(&merged, "gpt-5"),
        Some(400_000),
        "compiled must beat stale builtin"
    );
    assert_eq!(
        window(&merged, "dropped"),
        None,
        "stale builtin-only entry must not leak in"
    );
    assert_eq!(
        window(&merged, "my-model"),
        Some(7),
        "custom is still honoured"
    );
    assert_eq!(
        window(&merged, "gpt-5.4"),
        Some(4242),
        "custom still beats compiled"
    );
}

/// The refresh is attempted but the backup fails (the `.bak` path is a
/// directory): the file is left unchanged and the stale `builtin` is
/// still ignored for this run.
#[test]
fn version_mismatch_with_failed_backup_ignores_stale_builtin() {
    let p = tmp();
    write_stale_file(&p);
    std::fs::create_dir(p.with_extension("json.bak")).unwrap();
    let before = std::fs::read_to_string(&p).unwrap();

    let res = load(&p, compiled(), "2.0.0", true);

    assert_eq!(
        std::fs::read_to_string(&p).unwrap(),
        before,
        "left unchanged on a failed backup"
    );
    assert_eq!(res.diagnostics.len(), 1, "{:?}", res.diagnostics);
    assert!(
        res.diagnostics[0].message.contains("back up"),
        "{:?}",
        res.diagnostics
    );
    let merged = res.merged.unwrap();
    assert_eq!(window(&merged, "gpt-5"), Some(400_000));
    assert_eq!(window(&merged, "dropped"), None);
    assert_eq!(window(&merged, "my-model"), Some(7));
    assert_eq!(window(&merged, "gpt-5.4"), Some(4242));
}

/// Same, when the backup succeeds but the rewrite fails (the `.tmp`
/// path is a directory, so the atomic write cannot create it).
#[test]
fn version_mismatch_with_failed_write_ignores_stale_builtin() {
    let p = tmp();
    write_stale_file(&p);
    std::fs::create_dir(p.with_extension("json.tmp")).unwrap();

    let res = load(&p, compiled(), "2.0.0", true);

    assert!(
        res.diagnostics
            .iter()
            .any(|d| d.message.contains("could not refresh")),
        "{:?}",
        res.diagnostics
    );
    let merged = res.merged.unwrap();
    assert_eq!(window(&merged, "gpt-5"), Some(400_000));
    assert_eq!(window(&merged, "my-model"), Some(7));
}

/// When the versions match the file is current, so a hand edit inside
/// `builtin` is honoured over the compiled table (and `custom` still
/// beats both).
#[test]
fn version_match_honours_hand_edited_builtin() {
    let p = tmp();
    let f = CatalogueFile {
        generated_by: "2.0.0".into(),
        custom: vec![owned("gpt-5.4", "openai", 4242)],
        builtin: vec![owned("gpt-5", "openai", 777)],
        ..Default::default()
    };
    std::fs::write(&p, serde_json::to_string_pretty(&f).unwrap()).unwrap();
    let before = std::fs::read_to_string(&p).unwrap();

    let res = load(&p, compiled(), "2.0.0", true);

    assert_eq!(
        std::fs::read_to_string(&p).unwrap(),
        before,
        "no rewrite on a match"
    );
    let merged = res.merged.unwrap();
    assert_eq!(
        window(&merged, "gpt-5"),
        Some(777),
        "hand-edited builtin wins over compiled"
    );
    assert_eq!(
        window(&merged, "gpt-5.4"),
        Some(4242),
        "custom wins over builtin"
    );
}

/// A refresh carries unknown top-level keys through, and replaces
/// `_comment` with the current text (the old one stays in the `.bak`).
#[test]
fn refresh_preserves_unknown_top_level_keys() {
    let p = tmp();
    std::fs::write(
        &p,
        r#"{ "generated_by": "0.1.0", "_comment": "mine", "my_note": {"a": [1, 2]},
                 "custom": [], "builtin": [] }"#,
    )
    .unwrap();

    load(&p, compiled(), "2.0.0", true);

    let after: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
    assert_eq!(
        after["my_note"],
        serde_json::json!({"a": [1, 2]}),
        "unknown key preserved"
    );
    assert_eq!(after["generated_by"], "2.0.0");
    assert_eq!(after["_comment"], COMMENT, "_comment is nanopi's own text");
    let bak = std::fs::read_to_string(p.with_extension("json.bak")).unwrap();
    assert!(
        bak.contains("\"mine\""),
        "the user's _comment survives in the .bak"
    );
}

/// Every `"generated_by": "<v>"` shown in the docs/examples must be
/// the version being shipped, or the example teaches a stale value.
/// The files are in-repo, so a missing one is a compile error
/// (`include_str!`) and a file with no example fails loudly.
#[test]
fn documented_generated_by_matches_the_current_version() {
    let version = include_str!("../../VERSION").trim();
    assert_eq!(
        version,
        env!("CARGO_PKG_VERSION"),
        "VERSION and Cargo.toml disagree"
    );
    let files: [(&str, &str); 3] = [
        ("README.md", include_str!("../../README.md")),
        ("README_zh.md", include_str!("../../README_zh.md")),
        (
            "config.toml.example",
            include_str!("../../config.toml.example"),
        ),
    ];
    let needle = "\"generated_by\": \"";
    for (name, text) in files {
        let mut found = 0;
        for (i, _) in text.match_indices(needle) {
            let rest = &text[i + needle.len()..];
            let v = &rest[..rest.find('"').expect("unterminated generated_by string")];
            assert_eq!(v, version, "{name}: example generated_by is stale");
            found += 1;
        }
        assert!(
            found > 0,
            "{name}: expected a `\"generated_by\": \"...\"` example"
        );
    }
}

/// A typo must never cost the user their additions.
#[test]
fn malformed_file_is_left_untouched_and_falls_back() {
    let p = tmp();
    std::fs::write(&p, "{ not json at all ").unwrap();
    let res = load(&p, compiled(), "1.0.0", true);
    assert_eq!(std::fs::read_to_string(&p).unwrap(), "{ not json at all ");
    assert!(
        !p.with_extension("json.bak").exists(),
        "no backup of a file we refused to touch"
    );
    assert!(res.merged.is_none(), "must fall back to the compiled table");
    assert_eq!(res.diagnostics.len(), 1);
    assert!(
        res.diagnostics[0].message.contains("invalid JSON"),
        "{:?}",
        res.diagnostics
    );
}
