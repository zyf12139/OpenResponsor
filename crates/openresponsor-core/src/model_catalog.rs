use crate::{Capabilities, Pricing, ProviderKind};

/// Version of the local model metadata catalog.
///
/// This is deliberately independent from provider pricing APIs. A catalog update is a
/// source change, so deployments can review it and reproduce the metadata they applied.
pub const MODEL_CATALOG_VERSION: &str = "builtin-1";

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct ModelPreset {
    pub id: String,
    pub family: String,
    pub provider_kinds: Vec<ProviderKind>,
    pub capabilities: Capabilities,
    pub context_window: Option<u32>,
    pub max_output_tokens: Option<u32>,
    pub pricing: Option<Pricing>,
    pub pricing_source: String,
}

#[derive(Debug, Clone)]
struct PresetDefinition {
    id: &'static str,
    family: &'static str,
    provider_kinds: &'static [ProviderKind],
    aliases: &'static [&'static str],
    capabilities: Capabilities,
    context_window: Option<u32>,
    max_output_tokens: Option<u32>,
    pricing: Option<CatalogPricing>,
    pricing_source: &'static str,
}

#[derive(Debug, Clone, Copy)]
struct CatalogPricing {
    currency: &'static str,
    input_per_million: f64,
    output_per_million: f64,
    cached_input_per_million: Option<f64>,
}

impl CatalogPricing {
    fn to_pricing(self) -> Pricing {
        Pricing {
            currency: self.currency.to_string(),
            input_per_million: self.input_per_million,
            output_per_million: self.output_per_million,
            cached_input_per_million: self.cached_input_per_million,
        }
    }
}

const CHAT_OPENAI: Capabilities = Capabilities {
    chat: true,
    streaming: true,
    tools: true,
    vision: true,
    structured_output: true,
    reasoning: false,
    embeddings: false,
    images: false,
    image_edit: false,
    image_variation: false,
    audio: false,
};

const CHAT_REASONING: Capabilities = Capabilities {
    reasoning: true,
    ..CHAT_OPENAI
};

const CHAT_GEMINI: Capabilities = Capabilities {
    chat: true,
    streaming: true,
    tools: true,
    vision: true,
    structured_output: true,
    reasoning: false,
    embeddings: false,
    images: false,
    image_edit: false,
    image_variation: false,
    audio: false,
};

const EMBEDDINGS: Capabilities = Capabilities {
    chat: false,
    streaming: false,
    tools: false,
    vision: false,
    structured_output: false,
    reasoning: false,
    embeddings: true,
    images: false,
    image_edit: false,
    image_variation: false,
    audio: false,
};

const IMAGES: Capabilities = Capabilities {
    chat: false,
    streaming: false,
    tools: false,
    vision: false,
    structured_output: false,
    reasoning: false,
    embeddings: false,
    images: true,
    image_edit: false,
    image_variation: false,
    audio: false,
};

const AUDIO: Capabilities = Capabilities {
    chat: false,
    streaming: false,
    tools: false,
    vision: false,
    structured_output: false,
    reasoning: false,
    embeddings: false,
    images: false,
    image_edit: false,
    image_variation: false,
    audio: true,
};

const OPENAI_KINDS: &[ProviderKind] = &[ProviderKind::OpenAi, ProviderKind::OpenAiCompatible];
const AZURE_KIND: &[ProviderKind] = &[ProviderKind::AzureOpenAi];
const ANTHROPIC_KIND: &[ProviderKind] = &[ProviderKind::Anthropic];
const GEMINI_KIND: &[ProviderKind] = &[ProviderKind::Gemini];

const PRESETS: &[PresetDefinition] = &[
    PresetDefinition {
        id: "openai-gpt-4.1",
        family: "OpenAI GPT-4.1",
        provider_kinds: OPENAI_KINDS,
        aliases: &["gpt-4.1"],
        capabilities: CHAT_OPENAI,
        context_window: Some(128_000),
        max_output_tokens: Some(16_384),
        pricing: Some(CatalogPricing {
            currency: "USD",
            input_per_million: 2.0,
            output_per_million: 8.0,
            cached_input_per_million: Some(0.5),
        }),
        pricing_source: "builtin",
    },
    PresetDefinition {
        id: "openai-gpt-4o",
        family: "OpenAI GPT-4o",
        provider_kinds: OPENAI_KINDS,
        aliases: &["gpt-4o"],
        capabilities: CHAT_OPENAI,
        context_window: Some(128_000),
        max_output_tokens: Some(16_384),
        pricing: Some(CatalogPricing {
            currency: "USD",
            input_per_million: 2.5,
            output_per_million: 10.0,
            cached_input_per_million: Some(1.25),
        }),
        pricing_source: "builtin",
    },
    PresetDefinition {
        id: "openai-gpt-4o-mini",
        family: "OpenAI GPT-4o mini",
        provider_kinds: OPENAI_KINDS,
        aliases: &["gpt-4o-mini"],
        capabilities: CHAT_OPENAI,
        context_window: Some(128_000),
        max_output_tokens: Some(16_384),
        pricing: None,
        pricing_source: "unknown",
    },
    PresetDefinition {
        id: "openai-o3",
        family: "OpenAI o3",
        provider_kinds: OPENAI_KINDS,
        aliases: &["o3"],
        capabilities: CHAT_REASONING,
        context_window: None,
        max_output_tokens: None,
        pricing: None,
        pricing_source: "unknown",
    },
    PresetDefinition {
        id: "openai-text-embedding-3-small",
        family: "OpenAI text embedding",
        provider_kinds: OPENAI_KINDS,
        aliases: &["text-embedding-3-small"],
        capabilities: EMBEDDINGS,
        context_window: None,
        max_output_tokens: None,
        pricing: None,
        pricing_source: "unknown",
    },
    PresetDefinition {
        id: "openai-dall-e-3",
        family: "OpenAI image generation",
        provider_kinds: OPENAI_KINDS,
        aliases: &["dall-e-3"],
        capabilities: IMAGES,
        context_window: None,
        max_output_tokens: None,
        pricing: None,
        pricing_source: "unknown",
    },
    PresetDefinition {
        id: "openai-whisper-1",
        family: "OpenAI audio transcription",
        provider_kinds: OPENAI_KINDS,
        aliases: &["whisper-1"],
        capabilities: AUDIO,
        context_window: None,
        max_output_tokens: None,
        pricing: None,
        pricing_source: "unknown",
    },
    PresetDefinition {
        id: "openai-tts-1",
        family: "OpenAI text to speech",
        provider_kinds: OPENAI_KINDS,
        aliases: &["tts-1"],
        capabilities: AUDIO,
        context_window: None,
        max_output_tokens: None,
        pricing: None,
        pricing_source: "unknown",
    },
    PresetDefinition {
        id: "anthropic-claude-sonnet",
        family: "Anthropic Claude Sonnet",
        provider_kinds: ANTHROPIC_KIND,
        aliases: &[
            "claude-sonnet-4",
            "claude-sonnet-4-5",
            "claude-3-7-sonnet",
            "claude-3-7-sonnet-latest",
            "claude-3-5-sonnet",
            "claude-3-5-sonnet-latest",
        ],
        capabilities: CHAT_OPENAI,
        context_window: Some(200_000),
        max_output_tokens: None,
        pricing: None,
        pricing_source: "unknown",
    },
    PresetDefinition {
        id: "anthropic-claude-opus",
        family: "Anthropic Claude Opus",
        provider_kinds: ANTHROPIC_KIND,
        aliases: &["claude-opus-4", "claude-3-opus"],
        capabilities: CHAT_REASONING,
        context_window: Some(200_000),
        max_output_tokens: None,
        pricing: None,
        pricing_source: "unknown",
    },
    PresetDefinition {
        id: "anthropic-claude-haiku",
        family: "Anthropic Claude Haiku",
        provider_kinds: ANTHROPIC_KIND,
        aliases: &[
            "claude-3-5-haiku",
            "claude-3-5-haiku-latest",
            "claude-3-haiku",
        ],
        capabilities: CHAT_OPENAI,
        context_window: Some(200_000),
        max_output_tokens: None,
        pricing: None,
        pricing_source: "unknown",
    },
    PresetDefinition {
        id: "gemini-2-flash",
        family: "Google Gemini 2 Flash",
        provider_kinds: GEMINI_KIND,
        aliases: &[
            "gemini-2.0-flash",
            "gemini-2.0-flash-001",
            "gemini-2.0-flash-lite",
        ],
        capabilities: CHAT_GEMINI,
        context_window: None,
        max_output_tokens: None,
        pricing: Some(CatalogPricing {
            currency: "USD",
            input_per_million: 0.1,
            output_per_million: 0.4,
            cached_input_per_million: None,
        }),
        pricing_source: "builtin",
    },
    PresetDefinition {
        id: "gemini-1.5-pro",
        family: "Google Gemini 1.5 Pro",
        provider_kinds: GEMINI_KIND,
        aliases: &["gemini-1.5-pro", "gemini-1.5-pro-001"],
        capabilities: CHAT_GEMINI,
        context_window: None,
        max_output_tokens: None,
        pricing: None,
        pricing_source: "unknown",
    },
    PresetDefinition {
        id: "gemini-1.5-flash",
        family: "Google Gemini 1.5 Flash",
        provider_kinds: GEMINI_KIND,
        aliases: &["gemini-1.5-flash", "gemini-1.5-flash-001"],
        capabilities: CHAT_GEMINI,
        context_window: None,
        max_output_tokens: None,
        pricing: None,
        pricing_source: "unknown",
    },
    PresetDefinition {
        id: "azure-openai-gpt-4o",
        family: "Azure OpenAI deployment (GPT-4o naming)",
        provider_kinds: AZURE_KIND,
        aliases: &["gpt-4o"],
        capabilities: CHAT_OPENAI,
        context_window: Some(128_000),
        max_output_tokens: Some(16_384),
        pricing: None,
        pricing_source: "unknown",
    },
    PresetDefinition {
        id: "azure-openai-gpt-4.1",
        family: "Azure OpenAI deployment (GPT-4.1 naming)",
        provider_kinds: AZURE_KIND,
        aliases: &["gpt-4.1"],
        capabilities: CHAT_OPENAI,
        context_window: Some(128_000),
        max_output_tokens: Some(16_384),
        pricing: None,
        pricing_source: "unknown",
    },
];

fn matches_alias(definition: &PresetDefinition, upstream_model_id: &str) -> bool {
    let normalized = upstream_model_id.trim().to_ascii_lowercase();
    definition
        .aliases
        .iter()
        .any(|alias| normalized == alias.to_ascii_lowercase())
}

fn materialize(definition: &PresetDefinition) -> ModelPreset {
    ModelPreset {
        id: definition.id.to_string(),
        family: definition.family.to_string(),
        provider_kinds: definition.provider_kinds.to_vec(),
        capabilities: definition.capabilities.clone(),
        context_window: definition.context_window,
        max_output_tokens: definition.max_output_tokens,
        pricing: definition.pricing.map(CatalogPricing::to_pricing),
        pricing_source: definition.pricing_source.to_string(),
    }
}

pub fn built_in_model_catalog() -> Vec<ModelPreset> {
    PRESETS.iter().map(materialize).collect()
}

pub fn find_model_preset(
    provider_kind: ProviderKind,
    upstream_model_id: &str,
) -> Option<ModelPreset> {
    PRESETS
        .iter()
        .find(|definition| {
            definition.provider_kinds.contains(&provider_kind)
                && matches_alias(definition, upstream_model_id)
        })
        .map(materialize)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_provider_specific_presets() {
        assert_eq!(
            find_model_preset(ProviderKind::OpenAi, "gpt-4.1")
                .expect("OpenAI preset")
                .id,
            "openai-gpt-4.1"
        );
        assert_eq!(
            find_model_preset(ProviderKind::Anthropic, "claude-sonnet-4")
                .expect("Anthropic preset")
                .family,
            "Anthropic Claude Sonnet"
        );
        assert_eq!(
            find_model_preset(ProviderKind::Gemini, "gemini-2.0-flash")
                .expect("Gemini preset")
                .id,
            "gemini-2-flash"
        );
    }

    #[test]
    fn azure_deployments_require_an_exact_known_id_and_have_no_price() {
        let known = find_model_preset(ProviderKind::AzureOpenAi, "gpt-4o").expect("Azure preset");
        assert!(known.pricing.is_none());
        assert!(find_model_preset(ProviderKind::AzureOpenAi, "production-gpt-4o").is_none());
    }

    #[test]
    fn unknown_models_have_no_preset_or_price() {
        assert!(find_model_preset(ProviderKind::OpenAi, "future-model").is_none());
        assert!(built_in_model_catalog()
            .iter()
            .filter(|preset| preset.pricing.is_none())
            .all(|preset| preset.pricing_source == "unknown"));
    }
}
