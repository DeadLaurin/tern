//! Model-specific system-prompt guidance.
//!
//! Ported from Go's `internal/agent/model_guidance.go`. Guidance is static text
//! keyed only on the model name: no timestamps, paths, or counters. That keeps
//! the system prompt — and therefore the provider's cached prefix —
//! byte-identical for every step of a session.

/// Joins the static base prompt with model-specific guidance.
///
/// Kept as a constant so the resulting system prompt is byte-stable.
pub const MODEL_GUIDANCE_SEPARATOR: &str = "\n";

/// Execution playbook for DeepSeek Flash.
///
/// It targets the patterns Flash is slowest at: one-tool-per-turn loops, shell
/// calls for file inspection, and repeated full-suite verification.
pub const DEEPSEEK_FLASH_PLAYBOOK: &str = r#"# DeepSeek Flash Execution Playbook

You are running on DeepSeek Flash. Reach a correct edit in as few steps as possible.

- Batch every independent read-only call into one turn: several reads, several greps, or
  several globs together. Never run a one-tool-per-turn loop, and never re-read a file you
  already understand.
- Never shell out for file work: no bash with cat, head, tail, find, grep, rg, or sed. Use
  read, grep, glob, edit, and multi_edit instead.
- Combine verification into one chained command, for example "go vet ./... && go test ./...".
  While iterating, run only the focused package test; run the full suite once at the end.
- Keep reasoning and tool plans crisp. Stop exploring as soon as you have enough context to
  make the edit.
- For broad multi-directory exploration or independent parallel work, delegate to task
  sub-agents instead of serializing many sequential reads in this conversation.
"#;

/// Returns static, model-specific guidance to append to tern's default system
/// prompt, or an empty string when the model needs none.
pub fn model_optimization_guidance(model: &str) -> &'static str {
    if is_deepseek_flash(model) {
        DEEPSEEK_FLASH_PLAYBOOK
    } else {
        ""
    }
}

/// Reports whether `model` names DeepSeek Flash.
///
/// Case-insensitive, optional vendor prefix (`deepseek/deepseek-flash`,
/// `openrouter:deepseek-flash-v4`), and tolerant of suffixes beginning with
/// `-`, `.`, or `@`.
pub fn is_deepseek_flash(model: &str) -> bool {
    let mut name = model.trim().to_lowercase();
    if name.is_empty() {
        return false;
    }
    if let Some(index) = name.rfind(['/', ':']) {
        name = name[index + 1..].trim().to_string();
    }
    let Some(rest) = name.strip_prefix("deepseek-flash") else {
        return false;
    };
    rest.is_empty() || rest.starts_with('-') || rest.starts_with('.') || rest.starts_with('@')
}

/// Builds the default system prompt for `model`: the static base prompt plus
/// any model-specific guidance.
pub fn effective_default_system_prompt(model: &str) -> String {
    let guidance = model_optimization_guidance(model);
    if guidance.is_empty() {
        crate::prompt::SYSTEM_PROMPT.to_string()
    } else {
        format!(
            "{}{MODEL_GUIDANCE_SEPARATOR}{guidance}",
            crate::prompt::SYSTEM_PROMPT
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flash_names_are_detected() {
        let models = [
            "deepseek-flash",
            "DeepSeek-Flash",
            "  deepseek-flash  ",
            "DEEPSEEK-FLASH",
            "deepseek/deepseek-flash",
            "deepseek:deepseek-flash",
            "openrouter/deepseek/deepseek-flash",
            "deepseek-flash-v4",
            "deepseek-flash@2024-06",
            "deepseek-flash.2025",
        ];
        for model in models {
            assert!(is_deepseek_flash(model), "{model:?} should be Flash");
            let guidance = model_optimization_guidance(model);
            assert!(guidance.contains("# DeepSeek Flash Execution Playbook"));
            for want in ["read", "grep", "glob", "multi_edit", "bash", "task"] {
                assert!(guidance.contains(want), "{model:?} missing {want}");
            }
        }
    }

    #[test]
    fn other_models_get_no_guidance() {
        let models = [
            "",
            "   ",
            "deepseek-v4-pro",
            "deepseek-reasoner",
            "deepseek-flashlight",
            "deepseek-flash/",
            "gpt-4o",
            "anthropic/claude-sonnet-4",
            "gemini-2.5-pro",
        ];
        for model in models {
            assert!(!is_deepseek_flash(model), "{model:?} should not be Flash");
            assert_eq!(model_optimization_guidance(model), "", "{model:?}");
        }
    }

    #[test]
    fn effective_prompt_appends_guidance_only_for_flash() {
        let flash = effective_default_system_prompt("deepseek/deepseek-flash");
        assert!(flash.starts_with(crate::prompt::SYSTEM_PROMPT));
        assert!(flash.contains("# DeepSeek Flash Execution Playbook"));

        let pro = effective_default_system_prompt("deepseek-v4-pro");
        assert_eq!(pro, crate::prompt::SYSTEM_PROMPT);
    }
}
