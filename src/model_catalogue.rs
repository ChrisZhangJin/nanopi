//! User-editable model catalogue: `<nanopi_home>/models.json`.
//!
//! The compiled-in table (`models::BUILTIN_MODELS`) ships inside the
//! binary, so a model released after the build is invisible — its
//! context window reads `?/128.0k` and auto-compaction uses the configured
//! default window. On a box
//! with no connectivity, which is nanopi's whole premise, there was no
//! way to fix that short of a rebuild.
//!
//! This module materialises the defaults to disk as a readable,
//! editable file and merges any additions back over them.
//!
//! **Why two blocks.** `builtin` is regenerated whenever the binary's
//! version changes; `custom` is never touched. A single flat list would
//! shadow the compiled table forever — the next nanopi would ship newer
//! models and the on-disk copy would quietly win, which is the exact
//! staleness this file exists to remove.
//!
//! **Global only.** Deliberately not `<cwd>/.nanopi/models.json`:
//! creating any file under a project's `.nanopi/` flips that cwd from
//! `NoProjectResources` to `NeedsPrompt` in `crate::trust`, so a
//! project-scoped catalogue would silently change the trust posture of
//! every repo that adopted it. A context window is not worth that.
//!
//! An existing invalid or unreadable file aborts startup without modifying it.
//! A missing file uses the compiled catalogue and shared default window.

use std::path::{Path, PathBuf};

use anyhow::Context as _;
use serde::{Deserialize, Serialize};

use crate::models::ModelInfo;

/// One entry as it appears on disk. Mirrors [`ModelInfo`], but owned —
/// the file is read at runtime, so these cannot be `&'static str`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnedModel {
    pub id: String,
    pub vendor: String,
    pub context_window: u32,
}

/// The on-disk shape of `models.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CatalogueFile {
    /// Binary version that last wrote `builtin`. Drives regeneration.
    #[serde(default)]
    pub generated_by: String,
    /// Human-facing note about the file. nanopi's own text: it is
    /// rewritten on a refresh (its wording tracks the release), so a
    /// hand edit to it does not survive one — the `.bak` keeps it.
    #[serde(default, rename = "_comment", skip_serializing_if = "String::is_empty")]
    pub comment: String,
    /// Window for unknown models; omitted means the compiled 128k default.
    #[serde(default, deserialize_with = "configured_window", skip_serializing_if = "Option::is_none")]
    pub default_context_window: Option<u32>,
    /// User-owned. Never rewritten by nanopi. Wins over `builtin`.
    #[serde(default)]
    pub custom: Vec<OwnedModel>,
    /// Mirror of the compiled table, regenerated on version change.
    #[serde(default)]
    pub builtin: Vec<OwnedModel>,
    /// Any other top-level key the user added. Carried through a refresh
    /// so a note or field nanopi does not know is not silently dropped;
    /// never consulted otherwise.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

// Omission means default; an explicit null is a configuration error.
fn configured_window<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<u32>, D::Error> {
    u32::deserialize(deserializer).map(Some)
}

const COMMENT: &str = "`builtin` is regenerated when nanopi's version changes (the previous file is \
saved alongside as models.json.bak). Put your own entries in `custom` — those are never touched, \
and they win over `builtin` when the id matches. Edits inside `builtin` only apply while \
generated_by matches the running nanopi; after an upgrade `builtin` is ignored and replaced.";

/// A problem that did not stop startup. Mirrors `resources::SkillDiagnostic`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogueDiagnostic {
    pub message: String,
    pub path: PathBuf,
}

/// Outcome of [`load`]: the merged catalogue plus anything worth saying.
#[derive(Debug)]
pub struct LoadResult {
    /// `None` when nothing was loaded and the compiled table stands.
    pub merged: Option<Vec<ModelInfo>>,
    pub default_context_window: u32,
    pub diagnostics: Vec<CatalogueDiagnostic>,
}

/// Merge `custom` and file-`builtin` over the compiled table.
///
/// Precedence by id, case-insensitively: `custom` > file `builtin` >
/// compiled. The result is re-sorted LONGEST ID FIRST, which is load
/// bearing — `models::lookup` is a linear `starts_with` scan, so
/// first-match-wins equals longest-prefix-wins only while that holds.
/// Without the re-sort, a user adding `gpt-5` would shadow the built-in
/// `gpt-5.4` for every session.
///
/// Pure, so it is testable without touching the process-global
/// `OnceLock` that [`crate::models::install`] owns.
pub fn merge(compiled: &[ModelInfo], file: &CatalogueFile) -> Vec<ModelInfo> {
    merge_parts(compiled, &file.builtin, &file.custom)
}

fn merge_parts(
    compiled: &[ModelInfo],
    builtin: &[OwnedModel],
    custom: &[OwnedModel],
) -> Vec<ModelInfo> {
    // Walk lowest-precedence first and let later inserts overwrite.
    let mut by_id: std::collections::HashMap<String, ModelInfo> = std::collections::HashMap::new();
    for m in compiled {
        by_id.insert(m.id.to_ascii_lowercase(), *m);
    }
    for src in [builtin, custom] {
        for m in src {
            if m.id.trim().is_empty() || m.context_window == 0 {
                continue;
            }
            by_id.insert(
                m.id.to_ascii_lowercase(),
                ModelInfo {
                    // Leaked deliberately: the catalogue lives for the
                    // whole process, and `ModelInfo` is `&'static str`
                    // because two call sites depend on that lifetime.
                    id: Box::leak(m.id.clone().into_boxed_str()),
                    vendor: Box::leak(m.vendor.clone().into_boxed_str()),
                    context_window: m.context_window,
                },
            );
        }
    }
    let mut out: Vec<ModelInfo> = by_id.into_values().collect();
    out.sort_by(|a, b| b.id.len().cmp(&a.id.len()).then_with(|| a.id.cmp(b.id)));
    out
}

fn to_owned(models: &[ModelInfo]) -> Vec<OwnedModel> {
    models
        .iter()
        .map(|m| OwnedModel {
            id: m.id.to_string(),
            vendor: m.vendor.to_string(),
            context_window: m.context_window,
        })
        .collect()
}

fn fresh_file(
    compiled: &[ModelInfo],
    version: &str,
    custom: Vec<OwnedModel>,
    extra: serde_json::Map<String, serde_json::Value>,
) -> CatalogueFile {
    CatalogueFile {
        generated_by: version.to_string(),
        comment: COMMENT.to_string(),
        custom,
        builtin: to_owned(compiled),
        extra,
        default_context_window: Some(crate::models::DEFAULT_CONTEXT_WINDOW),
    }
}

/// Serialize to `path` atomically: temp file in the same directory,
/// then rename over the target. Same approach as `wasm::store`, and for
/// the same reason — a torn write must not brick the next startup.
fn write_atomic(path: &Path, file: &CatalogueFile) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let text = serde_json::to_string_pretty(file)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let tmp = path.with_extension("json.tmp");
    match std::fs::write(&tmp, text.as_bytes()).and_then(|_| std::fs::rename(&tmp, path)) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// Load `path`, writing or refreshing it as needed, and return the
/// merged catalogue.
///
/// - absent → write it, return the compiled table merged with nothing
/// - `generated_by` matches `version` → load as-is, no write; the file's
///   `builtin` overrides the compiled table, so a hand edit works
/// - `generated_by` differs → back up to `models.json.bak`, rewrite
///   `builtin`, preserve `custom` and unknown top-level keys verbatim.
///   The file's old `builtin` is ignored for this run even when the
///   refresh could not happen (print mode, failed backup/write): only
///   compiled + `custom` apply
/// - invalid or unreadable → **never overwrite**, return an error
///
/// `allow_write` is false for print mode: a scripted run must not
/// create files as a side effect. It still reads an existing file.
pub fn load(
    path: &Path,
    compiled: &'static [ModelInfo],
    version: &str,
    allow_write: bool,
) -> anyhow::Result<LoadResult> {
    let mut diags = Vec::new();

    let raw = match std::fs::read_to_string(path) {
        Ok(t) => Some(t),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(e)
                .with_context(|| format!("could not read models.json ({})", path.display()))
        }
    };

    let Some(text) = raw else {
        if allow_write {
            if let Err(e) = write_atomic(
                path,
                &fresh_file(compiled, version, Vec::new(), Default::default()),
            ) {
                diags.push(CatalogueDiagnostic {
                    message: format!("could not write ({e}); using the built-in catalogue"),
                    path: path.to_path_buf(),
                });
            }
        }
        return Ok(LoadResult {
            merged: None,
            default_context_window: crate::models::DEFAULT_CONTEXT_WINDOW,
            diagnostics: diags,
        });
    };

    // Validate before any backup, refresh, or installation. Never recover from
    // a broken user configuration by quietly changing the active model budget.
    let parsed: CatalogueFile = serde_json::from_str(&text)
        .with_context(|| format!("invalid models.json ({})", path.display()))?;
    let default_context_window = parsed
        .default_context_window
        .unwrap_or(crate::models::DEFAULT_CONTEXT_WINDOW);
    anyhow::ensure!(
        default_context_window > 0,
        "invalid models.json ({}): default_context_window must be greater than zero",
        path.display()
    );
    for (section, entries) in [("custom", &parsed.custom), ("builtin", &parsed.builtin)] {
        for (index, model) in entries.iter().enumerate() {
            for (field, value) in [("id", &model.id), ("vendor", &model.vendor)] {
                anyhow::ensure!(!value.trim().is_empty() && value.trim() == value,
                    "invalid models.json ({}): {section}[{index}].{field} must be nonempty with no surrounding whitespace", path.display());
            }
            anyhow::ensure!(model.context_window > 0,
                "invalid models.json ({}): {section}[{index}].context_window must be greater than zero", path.display());
        }
    }

    if allow_write && parsed.generated_by != version {
        let bak = path.with_extension("json.bak");
        match std::fs::copy(path, &bak) {
            Ok(_) => {
                let mut refreshed = fresh_file(
                    compiled,
                    version,
                    parsed.custom.clone(),
                    parsed.extra.clone(),
                );
                refreshed.default_context_window = Some(default_context_window);
                match write_atomic(path, &refreshed) {
                    Ok(()) => diags.push(CatalogueDiagnostic {
                        message: format!(
                            "refreshed built-in models for v{version} (previous file saved to \
                             {}); your {} custom {} kept",
                            bak.display(),
                            parsed.custom.len(),
                            if parsed.custom.len() == 1 {
                                "entry was"
                            } else {
                                "entries were"
                            }
                        ),
                        path: path.to_path_buf(),
                    }),
                    Err(e) => diags.push(CatalogueDiagnostic {
                        message: format!("could not refresh ({e}); keeping the existing file"),
                        path: path.to_path_buf(),
                    }),
                }
            }
            Err(e) => diags.push(CatalogueDiagnostic {
                message: format!("could not back up before refresh ({e}); left unchanged"),
                path: path.to_path_buf(),
            }),
        }
    }

    // A file written by a different version carries a `builtin` block
    // that is older (or newer) than the table compiled into THIS binary.
    // Whether or not the refresh above managed to run (print mode, a
    // failed backup, a failed write), that block must not beat the
    // compiled windows — a stale wrong value would win. Only a matching
    // version lets a hand-edited `builtin` through.
    let builtin: &[OwnedModel] = if parsed.generated_by == version {
        &parsed.builtin
    } else {
        &[]
    };
    Ok(LoadResult {
        merged: Some(merge_parts(compiled, builtin, &parsed.custom)),
        default_context_window,
        diagnostics: diags,
    })
}

/// Print load diagnostics, mirroring `build::print_skill_diagnostics`.
pub fn print_diagnostics(diags: &[CatalogueDiagnostic]) {
    for d in diags {
        crate::note!("nanopi: models.json: {} ({})", d.message, d.path.display());
    }
}

/// Load the global catalogue and install it for the process.
///
/// The one call startup makes. A `None` path (no resolvable home) is
/// not an error — the compiled table stands.
pub fn init(allow_write: bool) -> anyhow::Result<()> {
    let Some(path) = crate::paths::global_models_path() else {
        return Ok(());
    };
    let res = load(
        &path,
        crate::models::builtin(),
        env!("CARGO_PKG_VERSION"),
        allow_write,
    )?;
    print_diagnostics(&res.diagnostics);
    if let Some(merged) = res.merged {
        crate::models::install(
            Box::leak(merged.into_boxed_slice()),
            res.default_context_window,
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compiled() -> &'static [ModelInfo] {
        &[
            ModelInfo { id: "gpt-5.4", vendor: "openai", context_window: 1_050_000 },
            ModelInfo { id: "gpt-5", vendor: "openai", context_window: 400_000 },
        ]
    }

    fn owned(id: &str, vendor: &str, w: u32) -> OwnedModel {
        OwnedModel { id: id.into(), vendor: vendor.into(), context_window: w }
    }

    /// `models.json` inside a scratch dir that is removed on drop.
    fn tmp() -> crate::ScratchPath {
        crate::ScratchPath::file("nanopi-cat-", "models.json")
    }

    #[test]
    fn custom_overrides_builtin_and_adds_unknown() {
        let file = CatalogueFile {
            custom: vec![owned("gpt-5", "openai", 123), owned("brand-new", "openai", 999)],
            ..Default::default()
        };
        let merged = merge(compiled(), &file);
        let find = |id: &str| merged.iter().find(|m| m.id == id).map(|m| m.context_window);
        assert_eq!(find("gpt-5"), Some(123), "custom must win by id");
        assert_eq!(find("brand-new"), Some(999), "custom must add unknown ids");
        assert_eq!(find("gpt-5.4"), Some(1_050_000), "untouched entry must survive");
    }

    /// `lookup` is a linear `starts_with` scan, so the merged catalogue
    /// MUST stay longest-id-first. Otherwise a user adding `gpt-5`
    /// shadows the built-in `gpt-5.4` for every session.
    #[test]
    fn merge_restores_longest_id_first_ordering() {
        let file = CatalogueFile {
            custom: vec![owned("a", "openai", 1), owned("a-very-long-model-id", "openai", 2)],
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
        assert!(!merged.iter().any(|m| m.id.trim().is_empty() || m.context_window == 0));
        assert!(!merged.iter().any(|m| m.id == "zero"));
    }

    #[test]
    fn absent_file_is_written_with_the_builtin_table() {
        let p = tmp();
        let res = load(&p, compiled(), "1.0.0", true).unwrap();
        assert!(res.diagnostics.is_empty(), "{:?}", res.diagnostics);
        assert!(res.merged.is_none(), "nothing to merge on a fresh write");
        let f: CatalogueFile = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(f.generated_by, "1.0.0");
        assert_eq!(f.builtin.len(), 2);
        assert!(f.custom.is_empty());
        assert_eq!(f.default_context_window, Some(crate::models::DEFAULT_CONTEXT_WINDOW));
        assert!(f.comment.contains("custom"));
    }

    #[test]
    fn print_mode_never_creates_the_file() {
        let p = tmp();
        let res = load(&p, compiled(), "1.0.0", false).unwrap();
        assert!(!p.exists(), "a scripted -p run must not create files");
        assert!(res.merged.is_none());
        assert!(res.diagnostics.is_empty());
    }

    #[test]
    fn same_version_leaves_the_file_byte_identical() {
        let p = tmp();
        load(&p, compiled(), "1.0.0", true).unwrap();
        let before = std::fs::read_to_string(&p).unwrap();
        let res = load(&p, compiled(), "1.0.0", true).unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), before, "must not rewrite");
        assert!(res.merged.is_some());
        assert!(res.diagnostics.is_empty(), "{:?}", res.diagnostics);
    }

    /// The upgrade path: new built-ins land, the user's own entries
    /// survive, and the old file is recoverable.
    #[test]
    fn version_bump_backs_up_and_preserves_custom() {
        let p = tmp();
        load(&p, compiled(), "1.0.0", true).unwrap();
        let mut f: CatalogueFile =
            serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        f.custom.push(owned("my-model", "openai", 7));
        std::fs::write(&p, serde_json::to_string_pretty(&f).unwrap()).unwrap();

        let newer: &'static [ModelInfo] = &[
            ModelInfo { id: "gpt-5.4", vendor: "openai", context_window: 1_050_000 },
            ModelInfo { id: "gpt-5", vendor: "openai", context_window: 400_000 },
            ModelInfo { id: "gpt-6", vendor: "openai", context_window: 2_000_000 },
        ];
        let res = load(&p, newer, "2.0.0", true).unwrap();

        let after: CatalogueFile =
            serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(after.generated_by, "2.0.0");
        assert_eq!(after.builtin.len(), 3, "new built-ins must land");
        assert_eq!(after.custom, vec![owned("my-model", "openai", 7)], "custom preserved verbatim");
        assert_eq!(after.default_context_window, Some(crate::models::DEFAULT_CONTEXT_WINDOW));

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
            custom: vec![owned("my-model", "openai", 7), owned("gpt-5.4", "openai", 4242)],
            builtin: vec![owned("gpt-5", "openai", 1_000_000), owned("dropped", "openai", 5)],
            extra: Default::default(),
            default_context_window: Some(65_536),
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

        let res = load(&p, compiled(), "2.0.0", false).unwrap();

        assert_eq!(std::fs::read_to_string(&p).unwrap(), before, "print mode must not write");
        assert!(!p.with_extension("json.bak").exists());
        let merged = res.merged.unwrap();
        assert_eq!(window(&merged, "gpt-5"), Some(400_000), "compiled must beat stale builtin");
        assert_eq!(window(&merged, "dropped"), None, "stale builtin-only entry must not leak in");
        assert_eq!(window(&merged, "my-model"), Some(7), "custom is still honoured");
        assert_eq!(window(&merged, "gpt-5.4"), Some(4242), "custom still beats compiled");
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

        let res = load(&p, compiled(), "2.0.0", true).unwrap();

        assert_eq!(std::fs::read_to_string(&p).unwrap(), before, "left unchanged on a failed backup");
        assert_eq!(res.diagnostics.len(), 1, "{:?}", res.diagnostics);
        assert!(res.diagnostics[0].message.contains("back up"), "{:?}", res.diagnostics);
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

        let res = load(&p, compiled(), "2.0.0", true).unwrap();

        assert!(
            res.diagnostics.iter().any(|d| d.message.contains("could not refresh")),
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

        let res = load(&p, compiled(), "2.0.0", true).unwrap();

        assert_eq!(std::fs::read_to_string(&p).unwrap(), before, "no rewrite on a match");
        let merged = res.merged.unwrap();
        assert_eq!(window(&merged, "gpt-5"), Some(777), "hand-edited builtin wins over compiled");
        assert_eq!(window(&merged, "gpt-5.4"), Some(4242), "custom wins over builtin");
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

        load(&p, compiled(), "2.0.0", true).unwrap();

        let after: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(after["my_note"], serde_json::json!({"a": [1, 2]}), "unknown key preserved");
        assert_eq!(after["generated_by"], "2.0.0");
        assert_eq!(after["_comment"], COMMENT, "_comment is nanopi's own text");
        let bak = std::fs::read_to_string(p.with_extension("json.bak")).unwrap();
        assert!(bak.contains("\"mine\""), "the user's _comment survives in the .bak");
    }

    /// Every `"generated_by": "<v>"` shown in the docs/examples must be
    /// the version being shipped, or the example teaches a stale value.
    /// The files are in-repo, so a missing one is a compile error
    /// (`include_str!`) and a file with no example fails loudly.
    #[test]
    fn documented_generated_by_matches_the_current_version() {
        let version = include_str!("../VERSION").trim();
        assert_eq!(version, env!("CARGO_PKG_VERSION"), "VERSION and Cargo.toml disagree");
        let files: [(&str, &str); 3] = [
            ("README.md", include_str!("../README.md")),
            ("README_zh.md", include_str!("../README_zh.md")),
            ("config.toml.example", include_str!("../config.toml.example")),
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
            assert!(found > 0, "{name}: expected a `\"generated_by\": \"...\"` example");
        }
    }

    /// A typo must never cost the user their additions.
    #[test]
    fn malformed_file_is_left_untouched_and_fails() {
        let p = tmp();
        std::fs::write(&p, "{ not json at all ").unwrap();
        let error = load(&p, compiled(), "1.0.0", true).unwrap_err();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "{ not json at all ");
        assert!(!p.with_extension("json.bak").exists(), "no backup of a file we refused to touch");
        let message = format!("{error:#}");
        assert!(message.contains("invalid models.json") && message.contains("line 1"), "{message}");
    }

    #[test]
    fn configured_default_window_is_loaded_and_zero_is_rejected() {
        let p = tmp();
        std::fs::write(
            &p,
            r#"{"generated_by":"0.17.5","default_context_window":65536,"custom":[{"id":"qwen-custom","vendor":"qwen","context_window":131072}],"builtin":[]}"#,
        ).unwrap();
        let loaded = load(&p, compiled(), "0.17.5", false).unwrap();
        assert_eq!(loaded.default_context_window, 65_536);
        assert_eq!(window(loaded.merged.as_ref().unwrap(), "qwen-custom"), Some(131_072));

        std::fs::write(
            &p,
            r#"{"generated_by":"0.17.5","default_context_window":0,"custom":[],"builtin":[]}"#,
        ).unwrap();
        let error = load(&p, compiled(), "0.17.5", false).unwrap_err();
        assert!(format!("{error:#}").contains("default_context_window must be greater than zero"));
    }

    #[test]
    fn invalid_fields_fail_before_refresh_without_changing_the_file() {
        for bad in [
            r#"{"default_context_window":null}"#,
            r#"{"default_context_window":"131072"}"#,
            r#"{"custom":[{"id":"bad","vendor":"qwen","context_window":0}]}"#,
            r#"{"custom":[{"id":"bad","vendor":"qwen"}]}"#,
            r#"{"custom":[{"id":" bad ","vendor":"qwen","context_window":131072}]}"#,
            r#"{"custom":[{"id":"bad","vendor":"","context_window":131072}]}"#,
        ] {
            for allow_write in [false, true] {
                let p = tmp();
                std::fs::write(&p, bad).unwrap();
                let error = load(&p, compiled(), "new-version", allow_write).unwrap_err();
                assert!(format!("{error:#}").contains(&p.display().to_string()));
                assert_eq!(std::fs::read_to_string(&p).unwrap(), bad);
                assert!(!p.with_extension("json.bak").exists());
            }
        }
    }

    #[test]
    fn unreadable_catalogue_is_fatal() {
        let p = tmp();
        std::fs::create_dir(&p).unwrap();
        let error = load(&p, compiled(), "1.0.0", false).unwrap_err();
        assert!(format!("{error:#}").contains("could not read models.json"));
    }

    #[test]
    fn version_refresh_preserves_configured_default_window() {
        let p = tmp();
        write_stale_file(&p);
        let loaded = load(&p, compiled(), "2.0.0", true).unwrap();
        assert_eq!(loaded.default_context_window, 65_536);
        let refreshed: CatalogueFile = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(refreshed.default_context_window, Some(65_536));
    }
}
