// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer Abdullah and Concat contributors

//! The prompts PAO sends Gemini. Each one ships in `assets/prompts/` and is
//! copied to `<config>/batch-prompts/<name>.md` on first use, where the
//! user can edit it. Placeholders are `{{name}}`:
//!
//! - `analyze`: `text_language`;
//! - `script`: `voice_language`, `text_language`, `seconds`, `analysis`;
//! - `verify`: `text_language`;
//! - `caption`: `text_language`, `product`, `offers`, `script`.

use std::path::Path;

const DIR: &str = "batch-prompts";

/// The bundled copy of prompt `name`.
fn bundled(name: &str) -> Option<&'static str> {
    Some(match name {
        "analyze" => include_str!("../assets/prompts/analyze.md"),
        "script" => include_str!("../assets/prompts/script.md"),
        "verify" => include_str!("../assets/prompts/verify.md"),
        "caption" => include_str!("../assets/prompts/caption.md"),
        _ => return None,
    })
}

/// Reads `<config_dir>/batch-prompts/<name>.md`, first copying the bundled
/// default there when it is absent. When the file cannot be written or
/// read, the bundled default is used and the problem logged.
pub fn load(config_dir: &Path, name: &str) -> String {
    let Some(default) = bundled(name) else {
        log::error!("there is no bundled prompt named {name:?}");
        return String::new();
    };
    let dir = config_dir.join(DIR);
    let path = dir.join(format!("{name}.md"));
    if !path.exists() {
        let wrote = std::fs::create_dir_all(&dir).and_then(|()| std::fs::write(&path, default));
        if let Err(e) = wrote {
            log::warn!(
                "could not copy the {name} prompt to {}: {e}",
                path.display()
            );
            return default.to_string();
        }
    }
    match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) => {
            log::warn!(
                "could not read {}: {e}; using the bundled prompt",
                path.display()
            );
            default.to_string()
        }
    }
}

/// Replaces each `{{name}}` in `template` whose name is in `vars`. It works
/// in one pass, so placeholders inside a value are left alone; unknown
/// placeholders stay as they are.
pub fn fill(template: &str, vars: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find("{{") {
        out.push_str(&rest[..open]);
        let after = &rest[open + 2..];
        let value = after.find("}}").and_then(|close| {
            Some((
                close,
                vars.iter().find(|(k, _)| *k == after[..close].trim())?.1,
            ))
        });
        match value {
            Some((close, v)) => {
                out.push_str(v);
                rest = &after[close + 2..];
            }
            None => {
                out.push_str("{{");
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fill_replaces_all_vars() {
        let out = fill(
            "{{a}} and {{b}}, again {{a}}; {{unknown}}",
            &[("a", "1"), ("b", "{{a}}")],
        );
        assert_eq!(out, "1 and {{a}}, again 1; {{unknown}}");
    }

    #[test]
    fn load_copies_default_and_keeps_user_edits() {
        let tmp = tempfile::tempdir().unwrap();
        let first = load(tmp.path(), "caption");
        assert!(first.contains("{{text_language}}"));
        let file = tmp.path().join("batch-prompts").join("caption.md");
        std::fs::write(&file, "mine {{text_language}}").unwrap();
        assert_eq!(load(tmp.path(), "caption"), "mine {{text_language}}");
    }

    #[test]
    fn bundled_prompts_use_only_documented_vars() {
        let documented: &[(&str, &[&str])] = &[
            ("analyze", &["text_language"]),
            (
                "script",
                &["voice_language", "text_language", "seconds", "analysis"],
            ),
            ("verify", &["text_language"]),
            ("caption", &["text_language", "product", "offers", "script"]),
        ];
        for (name, vars) in documented {
            let text = bundled(name).unwrap();
            let pairs: Vec<(&str, &str)> = vars.iter().map(|v| (*v, "")).collect();
            let left = fill(text, &pairs);
            assert!(
                !left.contains("{{"),
                "{name} has an undocumented placeholder"
            );
            for v in *vars {
                assert!(
                    text.contains(&format!("{{{{{v}}}}}")),
                    "{name} never uses {v}"
                );
            }
        }
    }
}
