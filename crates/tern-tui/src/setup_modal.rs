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
use tern_config::providers::builtin_providers;

use crate::panels::PanelView;
use crate::styles::Styles;
use crate::util::truncate;

/// One selectable provider preset.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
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
                local: !preset.requires_key,
                custom: false,
                has_saved_key,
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
        }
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
                for (index, option) in self.options.iter().enumerate() {
                    let selected = index == self.index;
                    let marker = if selected { "▸ " } else { "  " };
                    let badges = format!(
                        "{}{}{}",
                        if option.free_tier { " free" } else { "" },
                        if option.local { " local" } else { "" },
                        if option.has_saved_key { " key" } else { "" },
                    );
                    let line = format!(
                        "{marker}{} {:<26}{}",
                        index + 1,
                        truncate(&option.display_name, 26),
                        truncate(
                            &format!("{}{badges}", option.note),
                            width.saturating_sub(32)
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
                body.push(Line::from(Span::styled(
                    truncate(
                        &format!(
                            "Model: {} · key from {}",
                            option.default_model,
                            if option.env_var.is_empty() {
                                "the form above"
                            } else {
                                &option.env_var
                            }
                        ),
                        width,
                    ),
                    styles.dim(),
                )));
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
            footer: "↑/↓ select · enter next · tab field · esc back/close".to_string(),
            body,
        }
    }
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
