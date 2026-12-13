use super::*;

/// Existing-account editor, shared by both terminals. It never resolves
/// credentials or sends a probe. Dropping it before Save has no side effects.
pub(crate) struct AccountEditor {
    home: std::path::PathBuf,
    id: String,
    original: crate::account::Account,
    draft: crate::account::AccountEdit,
    step: AccountEditStep,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum AccountEditStep {
    Endpoint,
    Protocol,
    Vendor,
    Source,
    Key,
    Env,
    Keychain,
    Confirm,
}

pub(crate) enum AccountEditReply {
    Ask,
    Cancel,
    Saved(bool),
}

impl AccountEditor {
    pub(crate) fn open(home: &Path, id: &str) -> Result<Self, String> {
        use crate::account::{AccountEdit, AccountStore, CredentialEdit};
        crate::account::validate_id(id)?;
        let store = AccountStore::load_in(home)?;
        let original = store.accounts().get(id).ok_or("unknown account")?.clone();
        let draft = AccountEdit {
            base_url: original.base_url.clone(),
            api_kind: original.api_kind.clone(),
            vendor: original.vendor.clone(),
            credential: CredentialEdit::Keep,
        };
        Ok(Self {
            home: home.into(),
            id: id.into(),
            original,
            draft,
            step: AccountEditStep::Endpoint,
        })
    }

    // TUI form navigation is independent of the sequential CLI wizard.
    pub(crate) fn form_select(&mut self, field: usize) {
        self.step = match field {
            0 => AccountEditStep::Endpoint,
            1 => AccountEditStep::Protocol,
            2 => AccountEditStep::Vendor,
            _ => AccountEditStep::Source,
        };
    }
    pub(crate) fn form_confirm(&mut self) -> Result<(), String> {
        self.draft.apply(&self.original)?;
        self.step = AccountEditStep::Confirm;
        Ok(())
    }
    pub(crate) fn form_rows(&self) -> Vec<String> {
        use crate::account::CredentialEdit;
        let changed = |b| if b { "changed" } else { "unchanged" };
        let protocol = match self.draft.api_kind.as_deref() {
            None => "auto",
            Some("openai") => "openai",
            Some("anthropic") => "anthropic",
            _ => "custom",
        };
        let vendor = self.draft.vendor.as_deref().map_or("auto", |v| {
            crate::vendor::named_vendor(v).map_or("custom", |a| a.id())
        });
        let source = match &self.draft.credential {
            CredentialEdit::Keep => crate::account_ui::credential_source(&self.original),
            CredentialEdit::NewFile(_) => "file",
            CredentialEdit::Env(_) => "env",
            CredentialEdit::Keychain(_) => "keychain",
        };
        vec![
            format!(
                "Endpoint: {}  ({})",
                crate::account_ui::visible_origin(&self.draft.base_url),
                changed(self.draft.base_url != self.original.base_url)
            ),
            format!(
                "Protocol: {}  ({})",
                protocol,
                changed(self.draft.api_kind != self.original.api_kind)
            ),
            format!(
                "Vendor: {}  ({})",
                vendor,
                changed(self.draft.vendor != self.original.vendor)
            ),
            format!(
                "Credentials: {}  ({})",
                source,
                changed(!matches!(self.draft.credential, CredentialEdit::Keep))
            ),
        ]
    }
    pub(crate) fn form_credential_pending(&self) -> bool {
        matches!(
            self.step,
            AccountEditStep::Key | AccountEditStep::Env | AccountEditStep::Keychain
        )
    }

    pub(crate) fn title(&self) -> String {
        format!("Edit account `{}` · no network probe", self.id)
    }

    pub(crate) fn masked(&self) -> bool {
        matches!(
            self.step,
            AccountEditStep::Endpoint
                | AccountEditStep::Key
                | AccountEditStep::Env
                | AccountEditStep::Keychain
        )
    }

    pub(crate) fn prompt(&self) -> String {
        use AccountEditStep::*;
        match self.step {
            Endpoint => format!(
                "Endpoint [{}; input hidden; Enter keeps full URL]: ",
                crate::account_ui::visible_origin(&self.original.base_url)
            ),
            Protocol => format!(
                "Protocol [{}; Enter keeps; openai/anthropic/auto]: ",
                match crate::provider::ApiKind::from_config_opt(self.original.api_kind.as_deref()) {
                    Some(crate::provider::ApiKind::Openai) => "openai",
                    Some(crate::provider::ApiKind::Anthropic) => "anthropic",
                    None => "auto",
                }
            ),
            Vendor => format!(
                "Vendor [{}; Enter keeps; auto or adapter name]: ",
                self.original.vendor.as_deref().map_or("auto", |v| {
                    crate::vendor::named_vendor(v).map_or("custom", |adapter| adapter.id())
                })
            ),
            Source if self.origin_changed() => {
                "New origin: choose file (new key), env, or keychain: ".into()
            }
            Source => format!(
                "Credential [{}; Enter keeps; file/env/keychain]: ",
                crate::account_ui::credential_source(&self.original)
            ),
            Key => "New API key (hidden): ".into(),
            Env => "Environment variable name (hidden; not the key): ".into(),
            Keychain => "Keychain service name (hidden; not the key): ".into(),
            Confirm => format!(
                "Save endpoint {} without probing? [y/N]: ",
                crate::account_ui::visible_origin(&self.draft.base_url)
            ),
        }
    }

    fn origin_changed(&self) -> bool {
        let origin = |s: &str| url::Url::parse(s).ok().map(|u| u.origin());
        origin(&self.original.base_url) != origin(&self.draft.base_url)
    }

    pub(crate) fn answer(&mut self, input: &str) -> Result<AccountEditReply, String> {
        use crate::account::{AccountStore, CredentialEdit};
        use AccountEditStep::*;
        let value = clean_input(input);
        let text = value.as_str();
        self.step = match self.step {
            Endpoint => {
                if !text.is_empty() {
                    let url = url::Url::parse(text).map_err(|_| "enter a valid HTTP(S) URL")?;
                    if !matches!(url.scheme(), "http" | "https")
                        || url.host().is_none()
                        || !url.username().is_empty()
                        || url.password().is_some()
                        || url.query().is_some()
                        || url.fragment().is_some()
                        || text.chars().any(|c| c.is_control() || c.is_whitespace())
                    {
                        return Err(
                            "endpoint must be HTTP(S) without user information, query or fragment"
                                .into(),
                        );
                    }
                    self.draft.base_url = url.to_string();
                }
                Protocol
            }
            Protocol => {
                match text {
                    "" => {}
                    "auto" => self.draft.api_kind = None,
                    "openai" | "anthropic" => self.draft.api_kind = Some(value),
                    _ => return Err("choose openai, anthropic or auto".into()),
                }
                Vendor
            }
            Vendor => {
                match text {
                    "" => {}, "auto" => self.draft.vendor = None,
                    _ if crate::vendor::named_vendor(text).is_some() => self.draft.vendor = Some(value),
                    _ => return Err("choose auto, openai, anthropic, deepseek, zai, qwen, minimax, xiaomi or fallback".into()),
                }
                Source
            }
            Source => match text {
                "" | "keep" if !self.origin_changed() => {
                    self.draft.credential = CredentialEdit::Keep;
                    Confirm
                }
                "file" => Key,
                "env" => Env,
                "keychain" => Keychain,
                _ => {
                    return Err(if self.origin_changed() {
                        "a new origin requires a new key or a different credential locator"
                    } else {
                        "choose file, env, keychain or Enter to keep the current source"
                    }
                    .into())
                }
            },
            Key | Env | Keychain => {
                self.draft.credential = match self.step {
                    Key => CredentialEdit::NewFile(value),
                    Env => CredentialEdit::Env(value),
                    Keychain => CredentialEdit::Keychain(value),
                    _ => unreachable!(),
                };
                self.draft.apply(&self.original)?;
                Confirm
            }
            Confirm => {
                if matches!(text, "" | "n" | "no") {
                    return Ok(AccountEditReply::Cancel);
                }
                if !matches!(text, "y" | "yes") {
                    return Err("enter y to save or n to cancel".into());
                }
                let edit = crate::account::AccountEdit {
                    base_url: self.draft.base_url.clone(),
                    api_kind: self.draft.api_kind.clone(),
                    vendor: self.draft.vendor.clone(),
                    credential: std::mem::replace(&mut self.draft.credential, CredentialEdit::Keep),
                };
                return match AccountStore::update_in(&self.home, &self.id, &self.original, edit) {
                    Ok(changed) => Ok(AccountEditReply::Saved(changed)),
                    Err(e) => {
                        self.step = Source;
                        Err(e)
                    }
                };
            }
        };
        Ok(AccountEditReply::Ask)
    }
}

pub(crate) const ACCOUNT_EDIT_SAVED: &str = "Account saved; not tested. Restart any open nanopi sessions to reload account settings. Running workers are unchanged.";

pub fn run_account_editor(home: &Path, id: &str) -> Result<(), String> {
    use std::io::IsTerminal;
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err("account edit requires an interactive terminal".into());
    }
    let mut editor = AccountEditor::open(home, id)?;
    println!("{}; Ctrl-C cancels", editor.title());
    loop {
        let prompt = editor.prompt();
        let input = if editor.masked() {
            read_secret(&prompt)
        } else {
            read_line(&prompt)
        }
        .map_err(|e| e.to_string())?;
        match editor.answer(&input) {
            Ok(AccountEditReply::Ask) => {}
            Ok(AccountEditReply::Cancel) => {
                println!("Account edit cancelled; nothing saved.");
                return Ok(());
            }
            Ok(AccountEditReply::Saved(changed)) => {
                println!(
                    "{}",
                    if changed {
                        ACCOUNT_EDIT_SAVED
                    } else {
                        "Account unchanged."
                    }
                );
                return Ok(());
            }
            Err(e) => eprintln!("account: {e}"),
        }
    }
}

/// Ids of the accounts already configured under `home`.
pub fn existing_account_ids(home: &Path) -> Result<Vec<String>, String> {
    Ok(crate::account::AccountStore::load_in(home)?
        .accounts()
        .keys()
        .cloned()
        .collect())
}

/// Start the account wizard: with `id`, validate it up front and skip the
/// id question; without, ask for it inside the wizard.
pub fn start_account_flow(home: &Path, id: Option<&str>) -> Result<(Flow, Reply), String> {
    match id {
        Some(id) => {
            check_new_account(home, id)?;
            Ok(Flow::start_account_with_id())
        }
        None => Ok(Flow::start_account(existing_account_ids(home)?)),
    }
}

pub async fn run_account_wizard(home: &Path, id: Option<&str>) -> Result<(), String> {
    let (mut flow, mut reply) = start_account_flow(home, id)?;
    loop {
        for line in &reply.lines {
            println!("{line}");
        }
        reply = match reply.next {
            Next::Ask(prompt) => {
                let answer = if flow.asking_secret() {
                    read_secret(&prompt)
                } else {
                    read_line(&prompt)
                }
                .map_err(|e| e.to_string())?;
                flow.answer(&answer)
            }
            next @ (Next::Probe | Next::SaveUnprobed) => {
                let a = flow.answers();
                if next == Next::Probe {
                    if let Ok(url) = probe_account_url(&a.base_url, &a.api_kind) {
                        println!("Probing GET {url} …");
                    }
                    let report = probe_account(&a.base_url, &a.api_kind, &a.api_key).await;
                    if !report.ok {
                        reply = flow.account_probe_failed(&report);
                        continue;
                    }
                    println!("{}", report.ok_line());
                }
                let id = id.or(flow.account_id()).ok_or("no account id")?.to_string();
                // Re-check: another process may have taken the id meanwhile.
                check_new_account(home, &id)?;
                finish_account(home, &id, &a)?;
                println!("{}", discover_new_account(home, &id).await);
                return Ok(());
            }
            Next::Abort => return Ok(()),
        };
    }
}
