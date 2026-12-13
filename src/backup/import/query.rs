use super::*;

// ── plan queries ─────────────────────────────────────────────────────

impl ImportPlan {
    /// Whether the bundle has anything (selected) in this group.
    pub fn has(&self, g: Group) -> bool {
        match g {
            Group::Profiles => !self.profiles.is_empty() || !self.accounts.is_empty(),
            Group::Skills => !self.skills.is_empty() || !self.mcp.is_empty(),
            Group::Memory => !self.memory.is_empty(),
            Group::Sessions => !self.sessions.is_empty(),
        }
    }

    /// Present groups whose choice has not been made yet, in order.
    pub fn undecided(&self) -> Vec<Group> {
        Group::ALL
            .into_iter()
            .filter(|g| self.has(*g) && self.choices.get(*g).is_none())
            .collect()
    }

    pub fn choose(&mut self, g: Group, c: Choice) {
        self.choices.set(g, c);
    }

    /// Merge for every undecided group (`--yes`, `--dry-run`).
    pub fn default_choices(&mut self) {
        for g in self.undecided() {
            self.choices.set(g, Choice::Merge);
        }
    }

    /// `(kind, name, local)` for every item in a group.
    fn items(&self, g: Group) -> Vec<(&'static str, String, &Local)> {
        let b = &self.bundle;
        match g {
            Group::Profiles => self
                .profiles
                .iter()
                .map(|p| ("profile", p.target.clone(), &p.local))
                .chain(
                    self.accounts
                        .iter()
                        .map(|a| ("account", a.id.clone(), &a.local)),
                )
                .collect(),
            Group::Skills => self
                .skills
                .iter()
                .map(|s| ("skill", b.skills[s.index].name.clone(), &s.local))
                .chain(
                    self.mcp
                        .iter()
                        .map(|m| ("MCP server", b.mcp_servers[m.index].name.clone(), &m.local)),
                )
                .collect(),
            Group::Memory => self
                .memory
                .iter()
                .map(|m| ("memory entry", b.memory[m.index].id.clone(), &m.local))
                .collect(),
            Group::Sessions => self
                .sessions
                .iter()
                .map(|s| ("session", b.sessions[s.index].id.clone(), &s.local))
                .collect(),
        }
    }

    /// Bundle contents plus a one-line comparison per present group.
    pub fn overview(&self) -> Vec<String> {
        let mut lines = bundle_summary(&self.bundle);
        lines.push("Compared with this machine:".into());
        for g in Group::ALL.into_iter().filter(|g| self.has(*g)) {
            let items = self.items(g);
            let count = |f: fn(&Local) -> bool| items.iter().filter(|(_, _, l)| f(l)).count();
            let (new, here, same, locked) = (
                count(|l| *l == Local::Absent),
                count(|l| *l == Local::Present),
                count(|l| *l == Local::Identical),
                count(|l| matches!(l, Local::Locked(_))),
            );
            let mut parts = vec![format!("{new} new")];
            if here > 0 {
                parts.push(format!("{here} already here"));
            }
            if same > 0 {
                parts.push(format!("{same} identical"));
            }
            if locked > 0 {
                parts.push(format!("{locked} never replaced"));
            }
            lines.push(format!("  {}: {}", g.label(), parts.join(", ")));
        }
        lines
    }

    /// Detail shown before asking about one group: conflicts by name.
    pub fn group_details(&self, g: Group) -> Vec<String> {
        let items = self.items(g);
        let names = |f: &dyn Fn(&Local) -> bool| {
            capped(
                items
                    .iter()
                    .filter(|(_, _, l)| f(l))
                    .map(|(k, n, _)| format!("{k} `{}`", shown(n))),
            )
        };
        let mut lines = vec![format!("{}:", g.label())];
        let new = names(&|l| *l == Local::Absent);
        if !new.is_empty() {
            lines.push(format!("  new: {new}"));
        }
        let here = names(&|l| *l == Local::Present);
        if !here.is_empty() {
            lines.push(format!(
                "  already here (merge keeps yours, overwrite replaces them): {here}"
            ));
        }
        let same = names(&|l| *l == Local::Identical);
        if !same.is_empty() {
            lines.push(format!("  identical: {same}"));
        }
        for (k, n, l) in &items {
            if let Local::Locked(why) = l {
                lines.push(format!("  never replaced: {k} `{}` — {why}", shown(n)));
            }
        }
        lines
    }

    /// The choice in effect for a group (merge when undecided).
    pub fn choice(&self, g: Group) -> Choice {
        self.choices.resolved(g)
    }

    /// Present groups, in order.
    pub fn groups(&self) -> Vec<Group> {
        Group::ALL.into_iter().filter(|g| self.has(*g)).collect()
    }

    /// Redacted per-item view of a group under its current choice: names,
    /// status and flags only — never config text or credentials.
    pub fn group_items(&self, g: Group) -> Vec<PlanItem> {
        let c = self.choices.resolved(g);
        self.items(g)
            .into_iter()
            .map(|(kind, name, local)| {
                let status = match local {
                    Local::Absent => ItemStatus::New,
                    Local::Present => ItemStatus::Conflict,
                    Local::Identical => ItemStatus::Identical,
                    Local::Locked(why) => ItemStatus::Protected(why.clone()),
                };
                let outcome = match act(local, c) {
                    None => Outcome::Skipped,
                    Some(Act::Add) => Outcome::Added,
                    Some(Act::Replace) => Outcome::Replaced,
                    Some(Act::Keep(_)) => Outcome::Kept,
                };
                let note = act(local, c)
                    .map(|a| self.item_note(kind, &name, &a))
                    .unwrap_or_default();
                let mut note = note.trim().to_string();
                if let Some(rest) = note.strip_prefix("— ") {
                    note = rest.to_owned();
                } else if note.starts_with('(') && note.ends_with(')') && !note.contains(") — ") {
                    note = note[1..note.len() - 1].to_owned();
                }
                let executable = match kind {
                    "skill" | "MCP server" => true,
                    "profile" => self
                        .profiles
                        .iter()
                        .any(|p| p.target == name && p.executable),
                    _ => false,
                };
                // Only an item being added can end up without a credential.
                let missing_credential =
                    outcome == Outcome::Added && self.lacks_credential(kind, &name);
                PlanItem {
                    kind,
                    name,
                    status,
                    outcome,
                    executable,
                    missing_credential,
                    note,
                }
            })
            .collect()
    }

    /// Item counts of a group by how they compare with this machine.
    pub fn counts(&self, g: Group) -> GroupCounts {
        let mut n = GroupCounts::default();
        for (_, _, l) in self.items(g) {
            match l {
                Local::Absent => n.new += 1,
                Local::Present => n.conflict += 1,
                Local::Identical => n.identical += 1,
                Local::Locked(_) => n.protected += 1,
            }
        }
        n
    }

    /// Totals of what [`apply_import`] would do under the current choices.
    pub fn totals(&self) -> PlanTotals {
        let mut t = PlanTotals::default();
        for g in self.groups() {
            if self.choices.resolved(g) == Choice::Skip {
                t.skipped_groups += 1;
                t.skipped_items += self.items(g).len();
                continue;
            }
            for (_, _, a) in self.acts(g) {
                match a {
                    Act::Add => t.adds += 1,
                    Act::Replace => t.replaces += 1,
                    Act::Keep(_) => t.kept += 1,
                }
            }
        }
        t
    }

    /// Whether executable configuration (skills, MCP servers, profile
    /// hooks/extensions/verify commands) would be installed live.
    pub fn installs_executable(&self) -> bool {
        self.executable()
    }

    /// Whether profiles are being imported (none is activated, no trust
    /// setting is imported).
    pub fn writes_profiles(&self) -> bool {
        self.has(Group::Profiles) && self.choices.resolved(Group::Profiles) != Choice::Skip
    }

    /// `(kind, name)` of items that will be added without a usable
    /// credential and need one afterwards.
    pub fn missing_credentials(&self) -> Vec<(&'static str, String)> {
        let c = self.choices.resolved(Group::Profiles);
        let mut out = Vec::new();
        for p in &self.profiles {
            if act(&p.local, c) == Some(Act::Add) && self.lacks_credential("profile", &p.target) {
                out.push(("profile", p.target.clone()));
            }
        }
        for a in &self.accounts {
            if act(&a.local, c) == Some(Act::Add) && self.lacks_credential("account", &a.id) {
                out.push(("account", a.id.clone()));
            }
        }
        out
    }

    /// Whether the bundle carries secret values (see [`super::NO_SECRETS_NOTE`]).
    pub fn includes_secrets(&self) -> bool {
        self.bundle.includes_secrets
    }

    /// Free-form planning notes (already redacted).
    pub fn notes(&self) -> &[String] {
        &self.notes
    }

    fn lacks_credential(&self, kind: &str, name: &str) -> bool {
        match kind {
            "profile" => self
                .profiles
                .iter()
                .find(|p| p.target == name)
                .is_some_and(|p| self.bundle.profiles[p.index].managed_key && p.key.is_none()),
            "account" => self
                .accounts
                .iter()
                .find(|a| a.id == name)
                .is_some_and(|a| {
                    a.key.is_none()
                        && a.account.key.is_none()
                        && !matches!(a.account.source(), Ok(KeySource::Env | KeySource::Keychain))
                }),
            _ => false,
        }
    }

    pub(super) fn acts(&self, g: Group) -> Vec<(&'static str, String, Act)> {
        let c = self.choices.resolved(g);
        self.items(g)
            .into_iter()
            .filter_map(|(k, n, l)| act(l, c).map(|a| (k, n, a)))
            .collect()
    }

    /// Number of local items that will be replaced.
    pub fn replacements(&self) -> usize {
        Group::ALL
            .into_iter()
            .map(|g| {
                self.acts(g)
                    .iter()
                    .filter(|(_, _, a)| *a == Act::Replace)
                    .count()
            })
            .sum()
    }

    /// Fixed, redacted description of what [`apply_import`] will do.
    pub fn summary(&self) -> Vec<String> {
        let mut lines = vec!["Import plan:".to_string()];
        let (mut adds, mut replaces, mut kept) = (0, 0, 0);
        for g in Group::ALL.into_iter().filter(|g| self.has(*g)) {
            let c = self.choices.resolved(g);
            if c == Choice::Skip {
                lines.push(format!("  {} — skip: nothing imported", g.label()));
                continue;
            }
            lines.push(format!("  {} — {}:", g.label(), c.as_str()));
            let acts = self.acts(g);
            adds += acts.iter().filter(|(_, _, a)| *a == Act::Add).count();
            replaces += acts.iter().filter(|(_, _, a)| *a == Act::Replace).count();
            kept += acts
                .iter()
                .filter(|(_, _, a)| matches!(a, Act::Keep(_)))
                .count();
            let bulky = matches!(g, Group::Memory | Group::Sessions);
            if bulky {
                let names = |want: fn(&Act) -> bool| {
                    capped(
                        acts.iter()
                            .filter(|(_, _, a)| want(a))
                            .map(|(_, n, _)| format!("`{}`", shown(n))),
                    )
                };
                let n = |want: fn(&Act) -> bool| acts.iter().filter(|(_, _, a)| want(a)).count();
                let what = if g == Group::Memory {
                    "memory entries"
                } else {
                    "sessions"
                };
                if n(|a| *a == Act::Add) > 0 {
                    lines.push(format!("    + {} {what} added", n(|a| *a == Act::Add)));
                }
                if n(|a| *a == Act::Replace) > 0 {
                    lines.push(format!("    ~ replaced: {}", names(|a| *a == Act::Replace)));
                }
                for (_, name, a) in &acts {
                    if let Act::Keep(why) = a {
                        lines.push(format!("    = `{}`: {why}", shown(name)));
                    }
                }
                if g == Group::Memory && n(|a| matches!(a, Act::Add | Act::Replace)) > 0 {
                    lines.push("    (the memory index is rebuilt)".into());
                }
                continue;
            }
            for (kind, name, a) in &acts {
                let extra = self.item_note(kind, name, a);
                match a {
                    Act::Add => lines.push(format!("    + {kind} `{}`{extra}", shown(name))),
                    Act::Replace => {
                        lines.push(format!("    ~ {kind} `{}` replaced{extra}", shown(name)))
                    }
                    Act::Keep(why) => lines.push(format!("    = {kind} `{}`: {why}", shown(name))),
                }
            }
        }
        lines.push(format!("Totals: {adds} to add, {replaces} to replace, {kept} kept unchanged. Nothing local is deleted."));
        if replaces > 0 {
            lines.push(
                "Before replacing anything, an encrypted rollback snapshot of the replaced items (sealed with this backup's password) \
                 is saved in the current directory."
                    .into(),
            );
        }
        if self.executable() {
            lines.push(
                "WARNING: executable configuration (skills, MCP servers, profile hooks/extensions/verify commands) will be installed LIVE. \
                 Nothing runs during import; it takes effect on the next reload/restart. Only import backups you trust."
                    .into(),
            );
        }
        if self.has(Group::Profiles) && self.choices.resolved(Group::Profiles) != Choice::Skip {
            lines.push(
                "No profile is activated and no trust/sudo/memory-disclosure setting is imported."
                    .into(),
            );
        }
        lines.extend(self.notes.iter().cloned());
        lines
    }

    fn item_note(&self, kind: &str, name: &str, a: &Act) -> String {
        let mut extra: Vec<&str> = Vec::new();
        match kind {
            "profile" => {
                if let Some(p) = self.profiles.iter().find(|p| p.target == name) {
                    let src = &self.bundle.profiles[p.index].name;
                    if p.key.is_some() {
                        extra.push("with its key file");
                    }
                    if p.executable {
                        extra.push("with hooks/extensions/verify commands");
                    }
                    if *a == Act::Replace {
                        extra.extend(p.kept_local.iter().copied());
                    }
                    extra.push("not activated");
                    let from = if src != name {
                        format!(" (from `{}`)", shown(src))
                    } else {
                        String::new()
                    };
                    return format!("{from} — {}", extra.join("; "));
                }
            }
            "account" => {
                if let Some(acc) = self.accounts.iter().find(|x| x.id == name) {
                    let cred = match (a, &acc.replace) {
                        (Act::Replace, Some((_, _, true))) => "local credential kept",
                        _ if acc.key.is_some() || acc.account.key.is_some() => "key included",
                        _ => match acc.account.source() {
                            Ok(KeySource::Env) => "environment variable reference",
                            Ok(KeySource::Keychain) => "Keychain reference",
                            _ => "no key: run `nanopi account edit` afterwards",
                        },
                    };
                    return format!(" ({cred})");
                }
            }
            "skill" | "MCP server" if matches!(a, Act::Add | Act::Replace) => {
                return " (live after the next reload/restart)".into()
            }
            _ => {}
        }
        String::new()
    }

    fn executable(&self) -> bool {
        let live = |g: Group| {
            self.acts(g).iter().any(|(k, _, a)| {
                matches!(a, Act::Add | Act::Replace) && (*k == "skill" || *k == "MCP server")
            })
        };
        let exec_profile = self.choices.resolved(Group::Profiles) != Choice::Skip
            && self.profiles.iter().any(|p| {
                p.executable
                    && matches!(
                        act(&p.local, self.choices.resolved(Group::Profiles)),
                        Some(Act::Add | Act::Replace)
                    )
            });
        live(Group::Skills) || exec_profile
    }

    /// Every account referenced by a profile being written resolves after
    /// the import (it is here, or is being added/replaced).
    pub(super) fn check_references(&self, home: &Path) -> Result<(), String> {
        let c = self.choices.resolved(Group::Profiles);
        let store = AccountStore::load_in(home)?;
        let incoming: BTreeSet<&str> = self
            .accounts
            .iter()
            .filter(|a| matches!(act(&a.local, c), Some(Act::Add | Act::Replace)))
            .map(|a| a.id.as_str())
            .collect();
        for p in &self.profiles {
            if !matches!(act(&p.local, c), Some(Act::Add | Act::Replace)) {
                continue;
            }
            for id in &self.bundle.profiles[p.index].accounts {
                if !incoming.contains(id.as_str()) && !store.accounts().contains_key(id) {
                    return Err(format!("profile `{}` needs account `{id}`, which would not exist after this import", p.target));
                }
            }
        }
        Ok(())
    }
}

/// `a, b, c` capped at 12 names.
pub(super) fn capped(names: impl Iterator<Item = String>) -> String {
    let all: Vec<String> = names.collect();
    let mut s = all.iter().take(12).cloned().collect::<Vec<_>>().join(", ");
    if all.len() > 12 {
        s.push_str(&format!(", … ({} more)", all.len() - 12));
    }
    s
}
