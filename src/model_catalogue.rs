//! User-editable model catalogue: `<nanopi_home>/models.json`.
//!
//! The compiled-in table (`models::BUILTIN_MODELS`) ships inside the
//! binary, so a model released after the build is invisible — its
//! context window reads `?/128.0k` and auto-compaction falls back to a
//! flat char threshold instead of the token-vs-window check. On a box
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
//! Nothing here aborts startup. Only `config.toml` and `settings.toml`
//! are fatal when malformed; a bad `models.json` degrades to the
//! compiled table and says so.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::models::{ModelInfo, ModelTags, Tags};

/// One entry as it appears on disk. Mirrors [`ModelInfo`], but owned —
/// the file is read at runtime, so these cannot be `&'static str`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OwnedModel {
    pub id: String,
    pub vendor: String,
    pub context_window: u32,
    #[serde(flatten)]
    pub metadata: ModelTags<Vec<String>>,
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

const COMMENT: &str =
    "`builtin` is regenerated when nanopi's version changes (the previous file is \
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
#[derive(Debug, Default)]
pub struct LoadResult {
    /// `None` when nothing was loaded and the compiled table stands.
    pub merged: Option<Vec<ModelInfo>>,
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
            let previous = by_id
                .get(&m.id.to_ascii_lowercase())
                .filter(|entry| entry.vendor == m.vendor)
                .map_or(Tags::EMPTY, |entry| entry.metadata);
            let fields = &m.metadata;
            let tags = fields.tags.as_ref().map(|tags| {
                let tags: Vec<&'static str> = tags
                    .iter()
                    .map(|tag| &*Box::leak(tag.clone().into_boxed_str()))
                    .collect();
                &*Box::leak(tags.into_boxed_slice())
            });
            by_id.insert(
                m.id.to_ascii_lowercase(),
                ModelInfo {
                    // Leaked deliberately: the catalogue lives for the
                    // whole process, and `ModelInfo` is `&'static str`
                    // because two call sites depend on that lifetime.
                    id: Box::leak(m.id.clone().into_boxed_str()),
                    vendor: Box::leak(m.vendor.clone().into_boxed_str()),
                    context_window: m.context_window,
                    metadata: Tags {
                        tier: fields.tier.or(previous.tier),
                        cost: fields
                            .cost
                            .filter(|v| (1..=5).contains(v))
                            .or(previous.cost),
                        speed: fields
                            .speed
                            .filter(|v| (1..=5).contains(v))
                            .or(previous.speed),
                        vision: fields.vision.or(previous.vision),
                        tools: fields.tools.or(previous.tools),
                        reasoning: fields.reasoning.or(previous.reasoning),
                        max_output: fields.max_output.filter(|v| *v > 0).or(previous.max_output),
                        price_in: fields
                            .price_in
                            .filter(|v| v.is_finite() && *v >= 0.0)
                            .or(previous.price_in),
                        price_out: fields
                            .price_out
                            .filter(|v| v.is_finite() && *v >= 0.0)
                            .or(previous.price_out),
                        price_cache_in: fields
                            .price_cache_in
                            .filter(|v| v.is_finite() && *v >= 0.0)
                            .or(previous.price_cache_in),
                        tags: tags.or(previous.tags),
                    },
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
            metadata: ModelTags {
                tier: m.metadata.tier,
                cost: m.metadata.cost,
                speed: m.metadata.speed,
                vision: m.metadata.vision,
                tools: m.metadata.tools,
                reasoning: m.metadata.reasoning,
                max_output: m.metadata.max_output,
                price_in: m.metadata.price_in,
                price_out: m.metadata.price_out,
                price_cache_in: m.metadata.price_cache_in,
                tags: m
                    .metadata
                    .tags
                    .map(|tags| tags.iter().map(|t| t.to_string()).collect()),
            },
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
/// - unparseable → **never overwrite**, diagnose, fall back
///
/// `allow_write` is false for print mode: a scripted run must not
/// create files as a side effect. It still reads an existing file.
pub fn load(
    path: &Path,
    compiled: &'static [ModelInfo],
    version: &str,
    allow_write: bool,
) -> LoadResult {
    let mut diags = Vec::new();

    let raw = match std::fs::read_to_string(path) {
        Ok(t) => Some(t),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            diags.push(CatalogueDiagnostic {
                message: format!("could not read ({e}); using the built-in catalogue"),
                path: path.to_path_buf(),
            });
            return LoadResult {
                merged: None,
                diagnostics: diags,
            };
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
        return LoadResult {
            merged: None,
            diagnostics: diags,
        };
    };

    let parsed: CatalogueFile = match serde_json::from_str(&text) {
        Ok(f) => f,
        Err(e) => {
            // Refusing to clobber a file we cannot read is what keeps a
            // typo from eating someone's additions.
            diags.push(CatalogueDiagnostic {
                message: format!(
                    "invalid JSON at line {} ({e}); leaving it untouched and using the \
                     built-in catalogue",
                    e.line()
                ),
                path: path.to_path_buf(),
            });
            return LoadResult {
                merged: None,
                diagnostics: diags,
            };
        }
    };

    if allow_write && parsed.generated_by != version {
        let bak = path.with_extension("json.bak");
        match std::fs::copy(path, &bak) {
            Ok(_) => {
                let refreshed = fresh_file(
                    compiled,
                    version,
                    parsed.custom.clone(),
                    parsed.extra.clone(),
                );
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
    LoadResult {
        merged: Some(merge_parts(compiled, builtin, &parsed.custom)),
        diagnostics: diags,
    }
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
pub fn init(allow_write: bool) {
    let Some(path) = crate::paths::global_models_path() else {
        return;
    };
    let res = load(
        &path,
        crate::models::builtin(),
        env!("CARGO_PKG_VERSION"),
        allow_write,
    );
    print_diagnostics(&res.diagnostics);
    if let Some(merged) = res.merged {
        crate::models::install(Box::leak(merged.into_boxed_slice()));
    }
}

#[cfg(test)]
mod tests;
