//! Review-first import with per-group skip / merge / overwrite.
//!
//! [`plan_import`] validates a decrypted bundle (names, paths, sizes,
//! references) and compares every item with this machine, writing
//! nothing. Items are grouped the way they depend on each other:
//!
//! | group                  | items                                   | identity          |
//! |------------------------|-----------------------------------------|-------------------|
//! | [`Group::Profiles`]    | profiles and the accounts they use      | profile name / id |
//! | [`Group::Skills`]      | skills and MCP servers                  | name              |
//! | [`Group::Memory`]      | long-term memory entries                | stable id         |
//! | [`Group::Sessions`]    | conversation files                      | session id        |
//!
//! For each group the user picks a [`Choice`]: **skip** imports nothing;
//! **merge** (the default) adds what is missing and keeps every local item
//! that has the same name/id, listing it as a kept conflict; **overwrite**
//! replaces only same-name/same-id items. Unrelated local items are never
//! deleted. Some local items are never replaced whatever the choice
//! (the active session of any directory, archived/forgotten memory,
//! symlinks, legacy flat profile files) and the plan says why.
//!
//! Overwriting preserves what an import must never touch: a profile's
//! local `[trust]`/`[sudo]`/memory-disclosure settings, and the local
//! credential of a profile or account when the bundle carries none.
//!
//! [`apply_import`] saves an encrypted, compressed **rollback snapshot**
//! of every item it is about to replace (as a normal backup bundle in the
//! current directory, sealed with the same password) before writing
//! anything, then writes with an undo log: if any step fails, every file
//! it created is removed and every file or skill it replaced is restored
//! byte for byte (and the then-unneeded snapshot is deleted).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use zeroize::{Zeroize, Zeroizing};

use super::fsutil::{self, Kind};
use super::*;

mod apply;
mod choices;
mod model;
mod plan;
mod query;
mod rollback;
mod validate;

#[allow(unused_imports)]
use self::{apply::*, choices::*, model::*, plan::*, query::*, rollback::*, validate::*};

pub use self::apply::{apply_import, apply_import_report};
pub use self::choices::{Choice, Choices, Group};
pub use self::model::{
    GroupCounts, ImportPlan, ImportReport, ItemStatus, Outcome, PlanItem, PlanTotals,
};
pub use self::plan::plan_import;
pub use self::rollback::SnapshotTo;
