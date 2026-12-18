//! `server/model-catalog/presets.ts`: the providers the model catalog recommends, with base URLs
//! pinned here so that a catalog refresh can never change where a newly pasted key is sent, and the
//! rules for whether Codex can use a provider.
//!
//! [`ProviderPreset::to_value`] is a preset as `JSON.stringify` writes it, keys in the order the
//! table writes them; Fireworks' `denyModels` (a `RegExp`) is written `{}` there, as on the wire.
//!
//! Who calls it (not wired here): the model catalog (`server/model-catalog/catalog.ts`:
//! `catalogEntries` walks [`PROVIDER_PRESETS`] and puts each preset in its entry, and
//! `presetNpm` falls back to [`OPENAI_COMPATIBLE_NPM`]). The Codex rules ([`codex_verdict`],
//! [`codex_models`], [`codex_key_allowed`], [`codex_model_allowed`], [`provider_preset`]) have no
//! caller in the original's server at v0.1.177 besides its tests.

use serde_json::{Map, Value, json};

use crate::js_text::{Pattern, pattern};

/// `AnthropicAuth`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnthropicAuth {
    Bearer,
    XApiKey,
}

impl AnthropicAuth {
    pub fn as_str(self) -> &'static str {
        match self {
            AnthropicAuth::Bearer => "bearer",
            AnthropicAuth::XApiKey => "x-api-key",
        }
    }
}

/// `AnthropicEndpoint`: Claude Code's `ANTHROPIC_BASE_URL` (it adds `/v1/messages`), a fixed auth
/// style (none: the check decides, preferring Bearer) and a documentation link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnthropicEndpoint {
    pub base_url: &'static str,
    pub auth: Option<AnthropicAuth>,
    pub doc: Option<&'static str>,
}

/// `CodexUnsupportedReason`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexUnsupportedReason {
    NoResponsesApi,
    NotSupported,
}

impl CodexUnsupportedReason {
    pub fn as_str(self) -> &'static str {
        match self {
            CodexUnsupportedReason::NoResponsesApi => "no-responses-api",
            CodexUnsupportedReason::NotSupported => "not-supported",
        }
    }
}

/// A `RegExp` of the table: its source and flags as JavaScript prints them, and the expression.
#[derive(Clone, Copy)]
pub struct ModelPattern {
    pub source: &'static str,
    pub flags: &'static str,
    pattern: fn() -> &'static Pattern,
}

impl ModelPattern {
    /// `re.test(model)`.
    pub fn test(&self, model: &str) -> bool {
        (self.pattern)().test(model)
    }
}

impl std::fmt::Debug for ModelPattern {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "/{}/{}", self.source, self.flags)
    }
}

impl PartialEq for ModelPattern {
    fn eq(&self, other: &Self) -> bool {
        self.source == other.source && self.flags == other.flags
    }
}

/// `CodexSupport`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CodexSupport {
    Documented {
        doc: &'static str,
        deny_models: Option<ModelPattern>,
        deny_key_prefixes: Option<&'static [&'static str]>,
    },
    Unsupported {
        reason: CodexUnsupportedReason,
    },
}

/// `ProviderPreset`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProviderPreset {
    pub id: &'static str,
    pub catalog_id: Option<&'static str>,
    pub label: &'static str,
    pub recommended: Option<u32>,
    /// OpenAI-compatible base URL. Wins over models.dev's `api`.
    pub api: &'static str,
    /// For when models.dev's `npm` is for a different endpoint (MiniMax: its Anthropic one).
    pub npm: Option<&'static str>,
    pub env: Option<&'static str>,
    pub doc: Option<&'static str>,
    pub anthropic: Option<AnthropicEndpoint>,
    /// None: Codex only as an experiment, and only if the check passes.
    pub codex: Option<CodexSupport>,
    /// Path added to `api` for a GET that proves the key (a 2xx means it works).
    pub key_check: Option<&'static str>,
    /// `publicModels: true`: `GET {api}/models` answers without a key, so it proves nothing.
    pub public_models: bool,
    /// `chat: "after-check"`.
    pub chat_after_check: bool,
    /// Last checked by hand (YYYY-MM-DD).
    pub checked_at: &'static str,
}

impl ProviderPreset {
    /// The preset as `JSON.stringify` writes it.
    pub fn to_value(&self) -> Value {
        let mut out = Map::new();
        let mut put = |key: &str, value: Value| {
            out.insert(key.to_owned(), value);
        };
        put("id", json!(self.id));
        if let Some(catalog_id) = self.catalog_id {
            put("catalogId", json!(catalog_id));
        }
        put("label", json!(self.label));
        if let Some(recommended) = self.recommended {
            put("recommended", json!(recommended));
        }
        put("api", json!(self.api));
        for (key, text) in [("npm", self.npm), ("env", self.env), ("doc", self.doc)] {
            if let Some(text) = text {
                put(key, json!(text));
            }
        }
        if let Some(anthropic) = &self.anthropic {
            let mut endpoint = Map::new();
            endpoint.insert("baseUrl".into(), json!(anthropic.base_url));
            if let Some(auth) = anthropic.auth {
                endpoint.insert("auth".into(), json!(auth.as_str()));
            }
            if let Some(doc) = anthropic.doc {
                endpoint.insert("doc".into(), json!(doc));
            }
            put("anthropic", Value::Object(endpoint));
        }
        if let Some(codex) = &self.codex {
            put(
                "codex",
                match codex {
                    CodexSupport::Documented {
                        doc,
                        deny_models,
                        deny_key_prefixes,
                    } => {
                        let mut support = Map::new();
                        support.insert("kind".into(), json!("documented"));
                        support.insert("doc".into(), json!(doc));
                        if deny_models.is_some() {
                            // A RegExp has no own enumerable properties.
                            support.insert("denyModels".into(), json!({}));
                        }
                        if let Some(prefixes) = deny_key_prefixes {
                            support.insert("denyKeyPrefixes".into(), json!(prefixes));
                        }
                        Value::Object(support)
                    }
                    CodexSupport::Unsupported { reason } => {
                        json!({ "kind": "unsupported", "reason": reason.as_str() })
                    }
                },
            );
        }
        if let Some(key_check) = self.key_check {
            put("keyCheck", json!(key_check));
        }
        if self.public_models {
            put("publicModels", json!(true));
        }
        if self.chat_after_check {
            put("chat", json!("after-check"));
        }
        put("checkedAt", json!(self.checked_at));
        Value::Object(out)
    }
}

const CHECKED: &str = "2026-09-30";

/// `OPENAI_COMPATIBLE_NPM`.
pub const OPENAI_COMPATIBLE_NPM: &str = "@ai-sdk/openai-compatible";

pattern!(minimax, "minimax", true);

/// A preset with only what every preset has; the table fills in the rest.
const fn preset(
    id: &'static str,
    label: &'static str,
    recommended: Option<u32>,
    api: &'static str,
) -> ProviderPreset {
    ProviderPreset {
        id,
        catalog_id: Some(id),
        label,
        recommended,
        api,
        npm: None,
        env: None,
        doc: None,
        anthropic: None,
        codex: None,
        key_check: None,
        public_models: false,
        chat_after_check: false,
        checked_at: CHECKED,
    }
}

const fn endpoint(base_url: &'static str) -> Option<AnthropicEndpoint> {
    Some(AnthropicEndpoint {
        base_url,
        auth: None,
        doc: None,
    })
}

const fn unsupported(reason: CodexUnsupportedReason) -> Option<CodexSupport> {
    Some(CodexSupport::Unsupported { reason })
}

const fn documented(doc: &'static str) -> Option<CodexSupport> {
    Some(CodexSupport::Documented {
        doc,
        deny_models: None,
        deny_key_prefixes: None,
    })
}

/// `PROVIDER_PRESETS`, in the original's order.
pub static PROVIDER_PRESETS: [ProviderPreset; 16] = [
    ProviderPreset {
        anthropic: Some(AnthropicEndpoint {
            base_url: "https://openrouter.ai/api",
            auth: Some(AnthropicAuth::Bearer),
            doc: Some("https://openrouter.ai/docs/guides/guides/claude-code-integration"),
        }),
        codex: documented("https://openrouter.ai/docs/cookbook/coding-agents/codex-cli"),
        // /models is public; /key answers only with a valid key.
        key_check: Some("/key"),
        public_models: true,
        ..preset(
            "openrouter",
            "OpenRouter",
            Some(1),
            "https://openrouter.ai/api/v1",
        )
    },
    ProviderPreset {
        anthropic: Some(AnthropicEndpoint {
            base_url: "https://api.fireworks.ai/inference",
            auth: Some(AnthropicAuth::Bearer),
            doc: Some("https://docs.fireworks.ai/tools-sdks/anthropic-compatibility"),
        }),
        // Fireworks: MiniMax models and Fire Pass keys do not work with Codex.
        codex: Some(CodexSupport::Documented {
            doc: "https://docs.fireworks.ai/ecosystem/fireconnect/codex",
            deny_models: Some(ModelPattern {
                source: "minimax",
                flags: "i",
                pattern: minimax,
            }),
            deny_key_prefixes: Some(&["fpk_"]),
        }),
        ..preset(
            "fireworks-ai",
            "Fireworks AI",
            Some(2),
            "https://api.fireworks.ai/inference/v1",
        )
    },
    ProviderPreset {
        anthropic: Some(AnthropicEndpoint {
            base_url: "https://api.deepseek.com/anthropic",
            auth: None,
            doc: Some("https://api-docs.deepseek.com/guides/anthropic_api"),
        }),
        codex: unsupported(CodexUnsupportedReason::NoResponsesApi),
        ..preset("deepseek", "DeepSeek", Some(3), "https://api.deepseek.com")
    },
    ProviderPreset {
        codex: unsupported(CodexUnsupportedReason::NotSupported),
        public_models: true,
        ..preset(
            "cline-pass",
            "Cline (ClinePass)",
            Some(4),
            "https://api.cline.bot/api/v1",
        )
    },
    // Cline's pay-as-you-go credits: the ClinePass API with a larger model list. Not in models.dev.
    ProviderPreset {
        catalog_id: None,
        env: Some("CLINE_API_KEY"),
        doc: Some("https://docs.cline.bot/api/overview"),
        codex: unsupported(CodexUnsupportedReason::NotSupported),
        public_models: true,
        ..preset(
            "cline-credits",
            "Cline (credits)",
            Some(5),
            "https://api.cline.bot/api/v1",
        )
    },
    preset("groq", "Groq", Some(6), "https://api.groq.com/openai/v1"),
    preset(
        "togetherai",
        "Together AI",
        Some(7),
        "https://api.together.xyz/v1",
    ),
    preset("mistral", "Mistral", Some(8), "https://api.mistral.ai/v1"),
    preset("xai", "xAI", Some(9), "https://api.x.ai/v1"),
    ProviderPreset {
        anthropic: endpoint("https://api.moonshot.ai/anthropic"),
        ..preset(
            "moonshotai",
            "Moonshot (Kimi)",
            Some(10),
            "https://api.moonshot.ai/v1",
        )
    },
    ProviderPreset {
        anthropic: endpoint("https://api.z.ai/api/anthropic"),
        ..preset("zai", "Z.ai", Some(11), "https://api.z.ai/api/paas/v4")
    },
    // models.dev lists MiniMax's Anthropic endpoint (with @ai-sdk/anthropic); the chat engine and
    // OpenCode need the OpenAI one.
    ProviderPreset {
        npm: Some(OPENAI_COMPATIBLE_NPM),
        anthropic: endpoint("https://api.minimax.io/anthropic"),
        chat_after_check: true,
        ..preset("minimax", "MiniMax", Some(12), "https://api.minimax.io/v1")
    },
    preset(
        "cerebras",
        "Cerebras",
        Some(13),
        "https://api.cerebras.ai/v1",
    ),
    ProviderPreset {
        codex: documented("https://github.com/openai/codex"),
        ..preset("openai", "OpenAI", None, "https://api.openai.com/v1")
    },
    ProviderPreset {
        anthropic: endpoint("https://opencode.ai/zen"),
        ..preset(
            "opencode",
            "OpenCode Zen",
            None,
            "https://opencode.ai/zen/v1",
        )
    },
    ProviderPreset {
        key_check: Some("/models"),
        checked_at: "2026-10-05",
        ..preset(
            "wallaby",
            "Wallaby",
            None,
            "https://api.wallabytoken.com/v1",
        )
    },
];

/// `providerPreset(id)`.
pub fn provider_preset(id: &str) -> Option<&'static ProviderPreset> {
    PROVIDER_PRESETS.iter().find(|preset| preset.id == id)
}

/// `CodexNoReason`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexNoReason {
    /// The provider has no Responses API (DeepSeek).
    ProviderNoResponsesApi,
    /// The provider does not support Codex (Cline).
    ProviderUnsupported,
    /// This kind of key is documented not to work (Fireworks Fire Pass).
    KeyType,
    /// `/responses` answered a plain 404 or 405.
    RouteMissing,
    /// `/responses` refused a key that `/models` accepted.
    KeyRefused,
    NotChecked,
    /// Not documented; available once the experimental switch is on.
    ExperimentalOff,
}

impl CodexNoReason {
    pub fn as_str(self) -> &'static str {
        match self {
            CodexNoReason::ProviderNoResponsesApi => "provider-no-responses-api",
            CodexNoReason::ProviderUnsupported => "provider-unsupported",
            CodexNoReason::KeyType => "key-type",
            CodexNoReason::RouteMissing => "route-missing",
            CodexNoReason::KeyRefused => "key-refused",
            CodexNoReason::NotChecked => "not-checked",
            CodexNoReason::ExperimentalOff => "experimental-off",
        }
    }
}

/// `CodexVerdict`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexVerdict {
    Yes,
    Experimental,
    No(CodexNoReason),
}

impl CodexVerdict {
    /// `{ use }`, or `{ use: "no", reason }`.
    pub fn to_value(self) -> Value {
        match self {
            CodexVerdict::Yes => json!({ "use": "yes" }),
            CodexVerdict::Experimental => json!({ "use": "experimental" }),
            CodexVerdict::No(reason) => json!({ "use": "no", "reason": reason.as_str() }),
        }
    }
}

/// `codexKeyAllowed(preset, key)`.
pub fn codex_key_allowed(preset: Option<&ProviderPreset>, key: &str) -> bool {
    !matches!(
        preset.and_then(|preset| preset.codex),
        Some(CodexSupport::Documented { deny_key_prefixes: Some(prefixes), .. })
            if prefixes.iter().any(|prefix| key.starts_with(prefix))
    )
}

/// `codexModelAllowed(preset, model)`.
pub fn codex_model_allowed(preset: Option<&ProviderPreset>, model: &str) -> bool {
    !matches!(
        preset.and_then(|preset| preset.codex),
        Some(CodexSupport::Documented { deny_models: Some(deny), .. }) if deny.test(model)
    )
}

/// `codexModels(preset, models)`: the models Codex may use, in order.
pub fn codex_models<'m, S: AsRef<str>>(
    preset: Option<&ProviderPreset>,
    models: &'m [S],
) -> Vec<&'m str> {
    models
        .iter()
        .map(AsRef::as_ref)
        .filter(|model| codex_model_allowed(preset, model))
        .collect()
}

/// `codexVerdict(input)`: whether Codex can use a provider. `preset` is none for a custom provider;
/// `responses` is the `ResponsesCheck` (`works`, `missing`, `key-refused`, `unchecked`).
pub fn codex_verdict(
    preset: Option<&ProviderPreset>,
    responses: &str,
    experimental: bool,
    key: Option<&str>,
) -> CodexVerdict {
    let codex = preset.and_then(|preset| preset.codex);
    if let Some(CodexSupport::Unsupported { reason }) = codex {
        return CodexVerdict::No(match reason {
            CodexUnsupportedReason::NoResponsesApi => CodexNoReason::ProviderNoResponsesApi,
            CodexUnsupportedReason::NotSupported => CodexNoReason::ProviderUnsupported,
        });
    }
    if key.is_some_and(|key| !codex_key_allowed(preset, key)) {
        return CodexVerdict::No(CodexNoReason::KeyType);
    }
    match responses {
        "missing" => return CodexVerdict::No(CodexNoReason::RouteMissing),
        "key-refused" => return CodexVerdict::No(CodexNoReason::KeyRefused),
        "works" => {}
        _ => return CodexVerdict::No(CodexNoReason::NotChecked),
    }
    if matches!(codex, Some(CodexSupport::Documented { .. })) {
        CodexVerdict::Yes
    } else if experimental {
        CodexVerdict::Experimental
    } else {
        CodexVerdict::No(CodexNoReason::ExperimentalOff)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fireworks_refuses_fire_pass_keys_and_minimax_models() {
        let fireworks = provider_preset("fireworks-ai");
        assert!(!codex_key_allowed(fireworks, "fpk_123"));
        assert!(codex_key_allowed(fireworks, "fw_123"));
        assert_eq!(codex_models(fireworks, &["MiniMax-M3", "glm-5"]), ["glm-5"]);
        assert_eq!(
            codex_verdict(fireworks, "works", false, Some("fpk_1")),
            CodexVerdict::No(CodexNoReason::KeyType)
        );
        assert_eq!(
            codex_verdict(fireworks, "works", false, None),
            CodexVerdict::Yes
        );
        assert_eq!(
            codex_verdict(provider_preset("groq"), "works", true, None),
            CodexVerdict::Experimental
        );
        assert_eq!(
            PROVIDER_PRESETS[1].to_value()["codex"]["denyModels"],
            json!({})
        );
    }
}
