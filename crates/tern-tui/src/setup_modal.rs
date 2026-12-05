//! Provider / API-key setup modal.
//!
//! A two-step wizard: pick a provider, then enter its credentials (BASE URL,
//! model and API key as appropriate). Committing returns a [`SetupResult`] that
//! the host applies to the live config, credentials file and provider.
//!
//! Ported from Go's `internal/tui/setup_modal.go`.

use std::path::Path;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::text::{Line, Span};
use tern_config::ProviderKind;
use tern_config::providers::builtin_providers;

use crate::panels::PanelView;
use crate::styles::Styles;
use crate::util::truncate;

/// One selectable provider preset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderOption {
    /// Preset name.
    pub name: String,
    /// Human-readable name.
    pub display_name: String,
    /// Default base URL.
    pub base_url: String,
    /// Default model.
    pub default_model: String,
    /// Environment variable holding the key.
    pub env_var: String,
    /// Short note shown in the list.
    pub note: String,
    /// Privacy notice shown while configuring.
    pub data_notice: String,
    /// Whether an API key is required.
    pub requires_key: bool,
    /// Whether a free tier exists.
    pub free_tier: bool,
    /// Whether the provider runs locally.
    pub local: bool,
    /// Whether this is the generic custom endpoint.
    pub custom: bool,
    /// Whether a key is already stored.
    pub has_saved_key: bool,
    /// Number of configured accounts for this provider.
    pub account_count: usize,
    /// Whether automatic failover is enabled for this provider.
    pub auto_failover: bool,
    /// Provider category.
    pub kind: ProviderKind,
}

impl Default for ProviderOption {
    fn default() -> Self {
        Self {
            name: String::new(),
            display_name: String::new(),
            base_url: String::new(),
            default_model: String::new(),
            env_var: String::new(),
            note: String::new(),
            data_notice: String::new(),
            requires_key: false,
            free_tier: false,
            local: false,
            custom: false,
            has_saved_key: false,
            account_count: 0,
            auto_failover: true,
            kind: ProviderKind::Api,
        }
    }
}

/// Builds the provider list. `config_dir` is used to detect stored keys.
pub fn provider_options(config_dir: Option<&Path>) -> Vec<ProviderOption> {
    let notes = |name: &str| -> (&'static str, &'static str) {
        match name {
            "deepseek" => ("fast, affordable, prompt caching", ""),
            "openrouter" => (
                "300+ models (Claude, GPT, Gemini, DeepSeek, :free tier)",
                "OpenRouter :free models may log prompts unless disabled in privacy settings.",
            ),
            "gemini" => (
                "1M context · free tier",
                "Gemini's free tier logs prompts for training.",
            ),
            "groq" => ("ultra-fast inference · free tier", ""),
            "openai" => ("GPT-4.1, o3, o4-mini", ""),
            "xai" => ("Grok models", ""),
            "mistral" => ("Mistral & Codestral", ""),
            "together" => ("open-weight hosted models", ""),
            "ollama" => ("local models · private · no key", ""),
            "lmstudio" => ("local models · private · no key", ""),
            _ => ("", ""),
        }
    };
    let account_store = config_dir
        .filter(|dir| !dir.as_os_str().is_empty())
        .and_then(|dir| tern_config::load_account_store(dir).ok());
    let mut options: Vec<ProviderOption> = builtin_providers()
        .iter()
        .map(|preset| {
            let (note, data_notice) = notes(preset.name);
            let has_saved_key = config_dir
                .filter(|dir| !dir.as_os_str().is_empty())
                .and_then(|dir| {
                    tern_config::load_api_key_for_provider(dir, preset.name)
                        .ok()
                        .filter(|key| !key.trim().is_empty())
                })
                .is_some();
            ProviderOption {
                name: preset.name.to_string(),
                display_name: preset.display_name.to_string(),
                base_url: preset.base_url.to_string(),
                default_model: preset.default_model.to_string(),
                env_var: preset.env_var.to_string(),
                note: note.to_string(),
                data_notice: data_notice.to_string(),
                requires_key: preset.requires_key,
                free_tier: preset.free_tier,
                local: preset.kind == ProviderKind::Local,
                custom: false,
                has_saved_key,
                account_count: account_store
                    .as_ref()
                    .map(|store| store.accounts_for(preset.name).len())
                    .unwrap_or(0),
                auto_failover: account_store
                    .as_ref()
                    .map(|store| store.is_auto_failover(preset.name))
                    .unwrap_or(true),
                kind: preset.kind,
            }
        })
        .collect();
    options.push(ProviderOption {
        name: "custom".to_string(),
        display_name: "Custom OpenAI-compatible".to_string(),
        base_url: "http://localhost:8000/v1".to_string(),
        default_model: "default".to_string(),
        env_var: String::new(),
        note: "vLLM, llama.cpp, LiteLLM, or any /v1 endpoint".to_string(),
        data_notice: String::new(),
        requires_key: false,
        free_tier: false,
        local: false,
        custom: true,
        has_saved_key: false,
        account_count: 0,
        auto_failover: true,
        kind: ProviderKind::Local,
    });
    options
}

/// Wizard step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SetupStep {
    /// Choose a provider.
    #[default]
    Select,
    /// Enter credentials.
    Configure,
}

/// The values collected by the wizard.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SetupResult {
    /// Selected provider preset.
    pub provider: String,
    /// Base URL to use.
    pub base_url: String,
    /// Model to use.
    pub model: String,
    /// API key (`local` for keyless providers).
    pub api_key: String,
}

/// Actions produced by the setup modal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetupAction {
    /// Nothing to do.
    None,
    /// Close the wizard.
    Close,
    /// Return to provider selection.
    Back,
    /// Log out of the named provider.
    Logout(String),
    /// Open the multi-account / failover manager for the selected provider.
    Accounts(String),
    /// Credentials are complete.
    Commit(SetupResult),
}

/// Form fields in configure order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupField {
    /// Base URL.
    BaseUrl,
    /// Model name.
    Model,
    /// API key.
    ApiKey,
}

/// The provider setup wizard.
#[derive(Debug, Clone)]
pub struct SetupModal {
    /// Whether the wizard was opened because tern is unconfigured.
    pub first_run: bool,
    /// Current step.
    pub step: SetupStep,
    /// Provider options.
    pub options: Vec<ProviderOption>,
    /// Selected provider index.
    pub index: usize,
    /// Focused form field.
    pub field: SetupField,
    /// API key buffer.
    pub api_key: String,
    /// Model buffer.
    pub model: String,
    /// Base URL buffer.
    pub base_url: String,
    /// Validation error.
    pub error: Option<String>,
    /// Transient info/logout notice rendered inside the modal.
    pub notice: Option<String>,
}

impl SetupModal {
    /// Builds the wizard.
    pub fn new(first_run: bool, options: Vec<ProviderOption>, current_provider: &str) -> Self {
        let index = options
            .iter()
            .position(|option| option.name.eq_ignore_ascii_case(current_provider))
            .unwrap_or(0);
        Self {
            first_run,
            step: SetupStep::Select,
            options,
            index,
            field: SetupField::BaseUrl,
            api_key: String::new(),
            model: String::new(),
            base_url: String::new(),
            error: None,
            notice: None,
        }
    }

    /// Sets a visible notice banner inside the modal.
    pub fn set_notice(&mut self, notice: impl Into<String>) {
        self.notice = Some(notice.into());
    }

    /// The selected provider.
    pub fn selected(&self) -> Option<&ProviderOption> {
        self.options.get(self.index)
    }

    /// The fields shown for a provider.
    pub fn fields(&self, option: &ProviderOption) -> Vec<SetupField> {
        if option.custom {
            vec![SetupField::BaseUrl, SetupField::Model, SetupField::ApiKey]
        } else if option.local {
            vec![SetupField::BaseUrl]
        } else {
            vec![SetupField::ApiKey]
        }
    }

    fn field_buffer(&mut self) -> Option<&mut String> {
        match self.field {
            SetupField::BaseUrl => Some(&mut self.base_url),
            SetupField::Model => Some(&mut self.model),
            SetupField::ApiKey => Some(&mut self.api_key),
        }
    }

    /// Enters the configure step for the selected provider.
    pub fn enter_configure(&mut self) {
        let Some(option) = self.selected().cloned() else {
            return;
        };
        self.step = SetupStep::Configure;
        self.field = self.fields(&option)[0];
        self.model = option.default_model.clone();
        self.base_url = option.base_url.clone();
        self.api_key.clear();
        self.error = None;
    }

    /// Handles one key.
    pub fn handle_key(&mut self, key: KeyEvent) -> SetupAction {
        match self.step {
            SetupStep::Select => self.handle_select(key),
            SetupStep::Configure => self.handle_configure(key),
        }
    }

    fn handle_select(&mut self, key: KeyEvent) -> SetupAction {
        match key.code {
            KeyCode::Esc => SetupAction::Close,
            KeyCode::Up | KeyCode::Char('k') => {
                self.index = if self.index == 0 {
                    self.options.len().saturating_sub(1)
                } else {
                    self.index - 1
                };
                SetupAction::None
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if !self.options.is_empty() {
                    self.index = (self.index + 1) % self.options.len();
                }
                SetupAction::None
            }
            KeyCode::Enter => {
                self.enter_configure();
                SetupAction::None
            }
            KeyCode::Char('x') | KeyCode::Char('X')
                if !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                self.selected()
                    .map(|option| SetupAction::Logout(option.name.clone()))
                    .unwrap_or(SetupAction::None)
            }
            KeyCode::Char('a')
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.selected()
                    .map(|option| SetupAction::Accounts(option.name.clone()))
                    .unwrap_or_else(|| SetupAction::Accounts(String::new()))
            }
            KeyCode::Char(ch) if matches!(ch, '1'..='9') => {
                let position = ch as usize - '1' as usize;
                if position < self.options.len() {
                    self.index = position;
                    self.enter_configure();
                }
                SetupAction::None
            }
            _ => SetupAction::None,
        }
    }

    fn handle_configure(&mut self, key: KeyEvent) -> SetupAction {
        let Some(option) = self.selected().cloned() else {
            return SetupAction::Close;
        };
        let fields = self.fields(&option);
        let position = fields
            .iter()
            .position(|field| *field == self.field)
            .unwrap_or(0);
        match key.code {
            KeyCode::Esc => {
                self.step = SetupStep::Select;
                self.error = None;
                SetupAction::Back
            }
            KeyCode::Tab | KeyCode::Down => {
                if fields.len() > 1 {
                    self.field = fields[(position + 1) % fields.len()];
                }
                SetupAction::None
            }
            KeyCode::BackTab | KeyCode::Up => {
                if fields.len() > 1 {
                    self.field = fields[(position + fields.len() - 1) % fields.len()];
                }
                SetupAction::None
            }
            KeyCode::Backspace => {
                if let Some(buffer) = self.field_buffer() {
                    buffer.pop();
                }
                self.error = None;
                SetupAction::None
            }
            KeyCode::Char('x') | KeyCode::Char('X')
                if key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                SetupAction::Logout(option.name.clone())
            }
            KeyCode::Char('a') | KeyCode::Char('A')
                if key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                SetupAction::Accounts(option.name.clone())
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if let Some(buffer) = self.field_buffer() {
                    buffer.clear();
                }
                self.error = None;
                SetupAction::None
            }
            KeyCode::Char(ch)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                if self.field == SetupField::ApiKey && ch.is_whitespace() {
                    return SetupAction::None;
                }
                if !ch.is_control()
                    && let Some(buffer) = self.field_buffer()
                {
                    buffer.push(ch);
                }
                self.error = None;
                SetupAction::None
            }
            KeyCode::Enter => self.commit(&option),
            _ => SetupAction::None,
        }
    }

    /// Validates the form and produces a [`SetupResult`].
    pub fn commit(&mut self, option: &ProviderOption) -> SetupAction {
        let mut base_url = self.base_url.trim().to_string();
        if base_url.is_empty() {
            base_url = option.base_url.clone();
        }
        let mut model = self.model.trim().to_string();
        if model.is_empty() {
            model = option.default_model.clone();
        }
        if option.custom || option.local {
            let valid = base_url.starts_with("http://") || base_url.starts_with("https://");
            let host = base_url
                .split_once("://")
                .map(|(_, rest)| !rest.trim_matches('/').is_empty())
                .unwrap_or(false);
            if !valid || !host {
                self.error = Some("Enter a valid http:// or https:// Base URL.".to_string());
                self.field = SetupField::BaseUrl;
                return SetupAction::None;
            }
        }
        let api_key = if option.local {
            "local".to_string()
        } else {
            tern_config::sanitize_api_key(&self.api_key)
        };
        if !option.custom && !option.local && api_key.is_empty() && !option.has_saved_key {
            self.error = Some(format!(
                "Paste your {} API key above (or press Esc to pick another provider).",
                option.display_name
            ));
            self.field = SetupField::ApiKey;
            return SetupAction::None;
        }
        SetupAction::Commit(SetupResult {
            provider: option.name.clone(),
            base_url,
            model,
            api_key,
        })
    }

    /// Renders the panel body.
    pub fn view(&self, width: usize, styles: &Styles) -> PanelView {
        let width = width.max(24);
        let mut body = Vec::new();
        let label = self.selected().map(|option| option.display_name.clone());
        body.push(Line::from(Span::styled(
            truncate(&stepper(self.step, label.as_deref()), width),
            styles.dim(),
        )));
        body.push(Line::default());

        match self.step {
            SetupStep::Select => {
                let mut section: Option<ProviderKind> = None;
                for (index, option) in self.options.iter().enumerate() {
                    let option_section = if option.custom {
                        ProviderKind::Local
                    } else {
                        option.kind
                    };
                    if section != Some(option_section) {
                        if section.is_some() {
                            body.push(Line::default());
                        }
                        body.push(Line::from(Span::styled(
                            section_heading(option_section),
                            styles.heading(),
                        )));
                        section = Some(option_section);
                    }
                    let selected = index == self.index;
                    let marker = if selected { "▸ " } else { "  " };
                    let badges = select_badges(option);
                    let line = format!(
                        "{marker}{} {:<28}{}",
                        index + 1,
                        truncate(&option.display_name, 28),
                        truncate(
                            &format!("{}{badges}", option.note),
                            width.saturating_sub(34)
                        )
                    );
                    body.push(Line::from(Span::styled(
                        truncate(&line, width),
                        if selected {
                            styles.selected()
                        } else {
                            styles.dim()
                        },
                    )));
                }
            }
            SetupStep::Configure => {
                let option = self.selected().cloned().unwrap_or_default();
                let fields = self.fields(&option);
                for field in fields {
                    let (label, value, secret) = match field {
                        SetupField::BaseUrl => ("Base URL", self.base_url.clone(), false),
                        SetupField::Model => ("Model", self.model.clone(), false),
                        SetupField::ApiKey => ("API key", mask(&self.api_key), true),
                    };
                    let focused = field == self.field;
                    let marker = if focused { "▸ " } else { "  " };
                    let hint = if secret && self.api_key.is_empty() {
                        if option.has_saved_key {
                            " (saved key will be reused)".to_string()
                        } else if option.env_var.is_empty() {
                            String::new()
                        } else {
                            format!(" (paste or set {})", option.env_var)
                        }
                    } else {
                        String::new()
                    };
                    let line = format!("{marker}{label:<10} {value}{hint}");
                    body.push(Line::from(Span::styled(
                        truncate(&line, width),
                        if focused {
                            styles.selected()
                        } else {
                            styles.text()
                        },
                    )));
                }
                if !option.data_notice.is_empty() {
                    body.push(Line::default());
                    for line in crate::util::wrap_plain(&option.data_notice, width) {
                        body.push(Line::from(Span::styled(line, styles.warn())));
                    }
                }
                body.push(Line::default());
                let footer_note = format!(
                    "Default model: {} · key from {}",
                    option.default_model,
                    if option.env_var.is_empty() {
                        "the form above"
                    } else {
                        &option.env_var
                    }
                );
                body.push(Line::from(Span::styled(
                    truncate(&footer_note, width),
                    styles.dim(),
                )));
            }
        }

        if let Some(notice) = &self.notice {
            body.push(Line::default());
            for line in crate::util::wrap_plain(notice, width) {
                body.push(Line::from(Span::styled(line, styles.warn())));
            }
        }

        if let Some(error) = &self.error {
            body.push(Line::default());
            for line in crate::util::wrap_plain(error, width) {
                body.push(Line::from(Span::styled(line, styles.error())));
            }
        }

        PanelView {
            title: if self.first_run {
                "Welcome to tern — choose a provider".to_string()
            } else {
                "Provider setup".to_string()
            },
            footer: match self.step {
                SetupStep::Select => {
                    "↑/↓ select · enter next · x/ctrl+x logout · a accounts · esc close".to_string()
                }
                SetupStep::Configure => {
                    "enter connect · tab field · ctrl+x logout · ctrl+a accounts · esc back"
                        .to_string()
                }
            },
            body,
        }
    }
}

fn section_heading(kind: ProviderKind) -> &'static str {
    match kind {
        ProviderKind::Api => "API PROVIDERS",
        ProviderKind::Local => "LOCAL LLMS & CUSTOM",
    }
}

fn select_badges(option: &ProviderOption) -> String {
    let mut badges = String::new();
    if option.free_tier {
        badges.push_str(" free");
    }
    if option.local {
        badges.push_str(" local");
    }
    if option.has_saved_key {
        badges.push_str(" key");
    }
    if option.account_count > 0 {
        badges.push_str(&format!(
            " [{}{}",
            option.account_count,
            if option.account_count == 1 {
                " acct"
            } else {
                " accts"
            }
        ));
        if option.account_count > 1 && option.auto_failover {
            badges.push_str(" · failover");
        }
        badges.push(']');
    }
    badges
}

fn stepper(step: SetupStep, provider: Option<&str>) -> String {
    match step {
        SetupStep::Select => "● ① Provider  →  ② Connect  →  ③ Model".to_string(),
        SetupStep::Configure => format!(
            "● ① Provider ({})  →  ● ② Connect  →  ③ Model",
            provider.unwrap_or("?")
        ),
    }
}

fn mask(secret: &str) -> String {
    if secret.is_empty() {
        return String::new();
    }
    let tail: String = secret
        .chars()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("••••{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn options() -> Vec<ProviderOption> {
        provider_options(None)
    }

    fn texts(view: &PanelView) -> Vec<String> {
        view.body
            .iter()
            .map(|line| line.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    #[test]
    fn provider_list_is_complete_and_marked() {
        let options = options();
        assert!(options.iter().any(|option| option.name == "deepseek"));
        assert!(options.iter().any(|option| option.local));
        let custom = options.iter().find(|option| option.custom).unwrap();
        assert_eq!(custom.name, "custom");
        assert!(options.iter().filter(|option| option.requires_key).count() >= 5);
    }

    #[test]
    fn wizard_selects_a_provider_and_commits_a_key() {
        let mut modal = SetupModal::new(true, options(), "deepseek");
        assert_eq!(modal.step, SetupStep::Select);
        assert_eq!(modal.handle_key(key(KeyCode::Char('2'))), SetupAction::None);
        assert_eq!(modal.step, SetupStep::Configure);
        for ch in "sk-test-123".chars() {
            modal.handle_key(key(KeyCode::Char(ch)));
        }
        assert_eq!(modal.api_key, "sk-test-123");
        let action = modal.handle_key(key(KeyCode::Enter));
        match action {
            SetupAction::Commit(result) => {
                assert_eq!(result.api_key, "sk-test-123");
                assert!(result.base_url.starts_with("https://"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn missing_key_is_rejected() {
        let mut modal = SetupModal::new(true, options(), "deepseek");
        modal.enter_configure();
        assert_eq!(modal.handle_key(key(KeyCode::Enter)), SetupAction::None);
        assert!(modal.error.as_deref().unwrap().contains("API key"));
    }

    #[test]
    fn custom_provider_validates_base_url_and_fields() {
        let mut modal = SetupModal::new(false, options(), "custom");
        assert_eq!(modal.step, SetupStep::Select);
        modal.index = options().len() - 1;
        modal.handle_key(key(KeyCode::Enter));
        assert_eq!(modal.step, SetupStep::Configure);
        let option = modal.selected().cloned().unwrap();
        assert_eq!(modal.fields(&option).len(), 3);
        // Bad URL.
        modal.base_url = "nope".into();
        assert_eq!(modal.handle_key(key(KeyCode::Enter)), SetupAction::None);
        assert!(modal.error.as_deref().unwrap().contains("Base URL"));
        // Good URL.
        modal.base_url = "http://localhost:8000/v1".into();
        match modal.handle_key(key(KeyCode::Enter)) {
            SetupAction::Commit(result) => {
                assert_eq!(result.provider, "custom");
                assert_eq!(result.base_url, "http://localhost:8000/v1");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn local_provider_uses_local_key_and_single_field() {
        let mut modal = SetupModal::new(false, options(), "ollama");
        modal.enter_configure();
        let option = modal.selected().cloned().unwrap();
        assert!(option.local);
        assert_eq!(modal.fields(&option), vec![SetupField::BaseUrl]);
        match modal.handle_key(key(KeyCode::Enter)) {
            SetupAction::Commit(result) => {
                assert_eq!(result.api_key, "local");
                assert_eq!(result.provider, "ollama");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn back_and_close_actions() {
        let mut modal = SetupModal::new(false, options(), "deepseek");
        assert_eq!(modal.handle_key(key(KeyCode::Esc)), SetupAction::Close);
        modal.enter_configure();
        assert_eq!(modal.handle_key(key(KeyCode::Esc)), SetupAction::Back);
        assert_eq!(modal.step, SetupStep::Select);
    }

    #[test]
    fn fields_cycle_with_tab_and_shift_tab() {
        let mut modal = SetupModal::new(false, options(), "custom");
        modal.index = options().len() - 1;
        modal.enter_configure();
        assert_eq!(modal.field, SetupField::BaseUrl);
        modal.handle_key(key(KeyCode::Tab));
        assert_eq!(modal.field, SetupField::Model);
        modal.handle_key(key(KeyCode::BackTab));
        assert_eq!(modal.field, SetupField::BaseUrl);
    }

    #[test]
    fn view_groups_api_and_local_providers() {
        let modal = SetupModal::new(false, options(), "deepseek");
        let text = texts(&modal.view(90, &Styles::dark())).join("\n");
        let api = text.find("API PROVIDERS").expect("api section");
        let local = text.find("LOCAL LLMS & CUSTOM").expect("local section");
        assert!(api < local);
        assert!(!text.contains("CLI SUBSCRIPTIONS"));
        assert!(text.contains("Anthropic Claude"));
        assert!(text.contains("Ollama"));
        assert!(text.contains("Custom OpenAI-compatible"));
    }

    #[test]
    fn claude_setup_requires_a_key_and_single_field() {
        let mut modal = SetupModal::new(false, options(), "claude");
        modal.handle_key(key(KeyCode::Enter));
        assert_eq!(modal.step, SetupStep::Configure);
        let option = modal.selected().cloned().unwrap();
        assert_eq!(option.kind, ProviderKind::Api);
        assert_eq!(modal.fields(&option), vec![SetupField::ApiKey]);
        let text = texts(&modal.view(90, &Styles::dark())).join("\n");
        assert!(text.contains("API key"));
        // Without a key the wizard refuses to commit.
        assert_eq!(modal.handle_key(key(KeyCode::Enter)), SetupAction::None);
        assert!(modal.error.as_deref().unwrap().contains("API key"));
    }

    #[test]
    fn logout_shortcuts_work_on_select_and_configure() {
        let mut modal = SetupModal::new(false, options(), "deepseek");
        assert_eq!(
            modal.handle_key(key(KeyCode::Char('x'))),
            SetupAction::Logout("deepseek".into())
        );
        modal.enter_configure();
        // Plain `x` still types into the focused field.
        modal.handle_key(key(KeyCode::Char('x')));
        assert_eq!(modal.api_key, "x");
        let ctrl_x = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL);
        assert_eq!(
            modal.handle_key(ctrl_x),
            SetupAction::Logout("deepseek".into())
        );
        let view = modal.view(90, &Styles::dark());
        assert!(view.footer.contains("ctrl+x logout"));
    }

    #[test]
    fn multi_account_badge_is_rendered() {
        let dir = tempfile::tempdir().unwrap();
        for label in ["Work", "Personal"] {
            tern_config::upsert_account(
                dir.path(),
                tern_config::ProviderAccount {
                    provider: "deepseek".into(),
                    label: label.into(),
                    api_key: "sk-test".into(),
                    ..tern_config::ProviderAccount::default()
                },
            )
            .unwrap();
        }
        let list = provider_options(Some(dir.path()));
        let deepseek = list
            .iter()
            .find(|option| option.name == "deepseek")
            .unwrap();
        assert_eq!(deepseek.account_count, 2);
        assert!(deepseek.auto_failover);
        let modal = SetupModal::new(false, list, "deepseek");
        let view = modal.view(110, &Styles::dark());
        let text = texts(&view).join("\n");
        assert!(text.contains("[2 accts · failover]"), "{text}");
        assert!(view.footer.contains("x logout"), "{}", view.footer);
    }

    #[test]
    fn view_renders_stepper_and_masks_secrets() {
        let mut modal = SetupModal::new(true, options(), "deepseek");
        let text = texts(&modal.view(70, &Styles::dark())).join("\n");
        assert!(text.contains("Provider"));
        assert!(text.contains("DeepSeek"));
        modal.enter_configure();
        modal.api_key = "sk-super-secret".into();
        let text = texts(&modal.view(70, &Styles::dark())).join("\n");
        assert!(text.contains("••••"));
        assert!(!text.contains("sk-super-secret"));
        assert!(text.contains("Connect"));
    }
}
