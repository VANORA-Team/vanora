//! Native provider catalog mirrored from Pi's built-in provider registry.

use std::{collections::BTreeMap, fmt, str::FromStr, sync::Arc};

use anyhow::{Result, bail};

use crate::runtime::model_catalog::ModelRecord;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChatApi {
    OpenAiCompletions,
    OpenAiResponses,
    AzureOpenAiResponses,
    OpenAiCodexResponses,
    AnthropicMessages,
    BedrockConverseStream,
    GoogleGenerativeAi,
    GoogleInteractions,
    GoogleVertex,
    MistralConversations,
    PiMessages,
    PluginSeam,
}

impl ChatApi {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenAiCompletions => "openai-completions",
            Self::OpenAiResponses => "openai-responses",
            Self::AzureOpenAiResponses => "azure-openai-responses",
            Self::OpenAiCodexResponses => "openai-codex-responses",
            Self::AnthropicMessages => "anthropic-messages",
            Self::BedrockConverseStream => "bedrock-converse-stream",
            Self::GoogleGenerativeAi => "google-generative-ai",
            Self::GoogleInteractions => "google-interactions",
            Self::GoogleVertex => "google-vertex",
            Self::MistralConversations => "mistral-conversations",
            Self::PiMessages => "pi-messages",
            Self::PluginSeam => "plugin-seam",
        }
    }
}

impl fmt::Display for ChatApi {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ChatApi {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "openai-completions" => Ok(Self::OpenAiCompletions),
            "openai-responses" => Ok(Self::OpenAiResponses),
            "azure-openai-responses" => Ok(Self::AzureOpenAiResponses),
            "openai-codex-responses" => Ok(Self::OpenAiCodexResponses),
            "anthropic-messages" => Ok(Self::AnthropicMessages),
            "bedrock-converse-stream" => Ok(Self::BedrockConverseStream),
            "google-generative-ai" => Ok(Self::GoogleGenerativeAi),
            "google-interactions" => Ok(Self::GoogleInteractions),
            "google-vertex" => Ok(Self::GoogleVertex),
            "mistral-conversations" => Ok(Self::MistralConversations),
            "pi-messages" => Ok(Self::PiMessages),
            "plugin-seam" => Ok(Self::PluginSeam),
            _ => bail!("unknown Pi chat API {value:?}"),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ProviderSpec {
    pub id: &'static str,
    pub name: &'static str,
    /// Built-in default endpoint. A provider or model `baseUrl` in
    /// `models.json` overrides it. `None` means the endpoint is model- or
    /// credential-specific in Pi's catalog.
    pub base_url: Option<&'static str>,
    /// Supported chat APIs in declaration order. Providers with more than
    /// one API normally require a model-specific or explicit choice.
    pub chat_apis: &'static [ChatApi],
    /// Environment variables recognized by Pi's API-key discovery, plus direct
    /// bearer-token values the Rust adapter passes to requests. The Bedrock
    /// bearer token is listed here; other ambient sources such as AWS profiles,
    /// IAM credentials, and Google ADC, along with provider OAuth flows, are not.
    pub api_key_env: &'static [&'static str],
    pub classifier_apis: &'static [&'static str],
    pub image_apis: &'static [&'static str],
}

/// Per-process provider configuration synthesized from Pi's `models.json`.
///
/// The provider registry remains static for built-ins. This owned overlay lets
/// model configuration add arbitrary provider IDs and model-specific APIs
/// without changing the adapter registry.
#[derive(Clone, Debug)]
pub(crate) struct ConfiguredProviderRuntime {
    pub id: String,
    pub name: Option<String>,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub api: Option<ChatApi>,
    pub headers: BTreeMap<String, String>,
    pub auth_header: bool,
    pub models: Vec<ModelRecord>,
}

impl ConfiguredProviderRuntime {
    pub fn shared(self) -> Arc<Self> {
        Arc::new(self)
    }
}

const C: &[ChatApi] = &[ChatApi::OpenAiCompletions];
const R: &[ChatApi] = &[ChatApi::OpenAiResponses];
const A: &[ChatApi] = &[ChatApi::AnthropicMessages];
const B: &[ChatApi] = &[ChatApi::BedrockConverseStream];
const G: &[ChatApi] = &[ChatApi::GoogleGenerativeAi, ChatApi::GoogleInteractions];
const V: &[ChatApi] = &[ChatApi::GoogleVertex];
const M: &[ChatApi] = &[ChatApi::MistralConversations];
const P: &[ChatApi] = &[ChatApi::PiMessages];
const AZURE: &[ChatApi] = &[ChatApi::AzureOpenAiResponses, ChatApi::OpenAiCompletions];
const CF_GATEWAY: &[ChatApi] = &[
    ChatApi::AnthropicMessages,
    ChatApi::OpenAiCompletions,
    ChatApi::OpenAiResponses,
];
const FIREWORKS: &[ChatApi] = &[ChatApi::AnthropicMessages, ChatApi::OpenAiCompletions];
const COPILOT: &[ChatApi] = &[
    ChatApi::AnthropicMessages,
    ChatApi::OpenAiCompletions,
    ChatApi::OpenAiResponses,
];
const OPENCODE: &[ChatApi] = &[
    ChatApi::AnthropicMessages,
    ChatApi::GoogleGenerativeAi,
    ChatApi::OpenAiCompletions,
    ChatApi::OpenAiResponses,
];
const OPENROUTER: &[ChatApi] = &[ChatApi::AnthropicMessages, ChatApi::OpenAiCompletions];
const KEY_NONE: &[&str] = &[];
const TYPE_SAFE: &[&str] = &["typesafe-system-one"];
const PROVIDER_LIST: &[ProviderSpec] = &[
    ProviderSpec {
        id: "amazon-bedrock",
        name: "Amazon Bedrock",
        base_url: None,
        chat_apis: B,
        api_key_env: &["AWS_BEARER_TOKEN_BEDROCK"],
        classifier_apis: &[],
        image_apis: &[],
    },
    ProviderSpec {
        id: "ant-ling",
        name: "Ant Ling",
        base_url: Some("https://api.ant-ling.com/v1"),
        chat_apis: C,
        api_key_env: &["ANT_LING_API_KEY"],
        classifier_apis: &[],
        image_apis: &[],
    },
    ProviderSpec {
        id: "anthropic",
        name: "Anthropic",
        base_url: Some("https://api.anthropic.com"),
        chat_apis: A,
        api_key_env: &[
            "ANTHROPIC_AUTH_TOKEN",
            "ANTHROPIC_OAUTH_TOKEN",
            "ANTHROPIC_API_KEY",
        ],
        classifier_apis: &[],
        image_apis: &[],
    },
    ProviderSpec {
        id: "azure",
        name: "Azure",
        base_url: None,
        chat_apis: AZURE,
        api_key_env: &["AZURE_OPENAI_API_KEY"],
        classifier_apis: &[],
        image_apis: &[],
    },
    ProviderSpec {
        id: "baseten",
        name: "Baseten",
        base_url: Some("https://inference.baseten.co/v1"),
        chat_apis: C,
        api_key_env: &["BASETEN_API_KEY"],
        classifier_apis: TYPE_SAFE,
        image_apis: &[],
    },
    ProviderSpec {
        id: "cerebras",
        name: "Cerebras",
        base_url: Some("https://api.cerebras.ai/v1"),
        chat_apis: C,
        api_key_env: &["CEREBRAS_API_KEY"],
        classifier_apis: &[],
        image_apis: &[],
    },
    ProviderSpec {
        id: "cloudflare-ai-gateway",
        name: "Cloudflare AI Gateway",
        base_url: None,
        chat_apis: CF_GATEWAY,
        api_key_env: &["CLOUDFLARE_API_KEY"],
        classifier_apis: &[],
        image_apis: &[],
    },
    ProviderSpec {
        id: "cloudflare-workers-ai",
        name: "Cloudflare Workers AI",
        base_url: None,
        chat_apis: C,
        api_key_env: &["CLOUDFLARE_API_KEY"],
        classifier_apis: &["cloudflare-workers-ai-system-one"],
        image_apis: &[],
    },
    ProviderSpec {
        id: "deepseek",
        name: "DeepSeek",
        base_url: Some("https://api.deepseek.com"),
        chat_apis: C,
        api_key_env: &["DEEPSEEK_API_KEY"],
        classifier_apis: &[],
        image_apis: &[],
    },
    ProviderSpec {
        id: "fireworks",
        name: "Fireworks",
        base_url: Some("https://api.fireworks.ai/inference"),
        chat_apis: FIREWORKS,
        api_key_env: &["FIREWORKS_API_KEY"],
        classifier_apis: &[],
        image_apis: &[],
    },
    ProviderSpec {
        id: "github-copilot",
        name: "GitHub Copilot",
        base_url: Some("https://api.individual.githubcopilot.com"),
        chat_apis: COPILOT,
        api_key_env: &["COPILOT_GITHUB_TOKEN"],
        classifier_apis: &["typesafe-system-one", "openai-decisions"],
        image_apis: &[],
    },
    ProviderSpec {
        id: "google",
        name: "Google",
        base_url: Some("https://generativelanguage.googleapis.com/v1beta"),
        chat_apis: G,
        api_key_env: &["GEMINI_API_KEY"],
        classifier_apis: &[],
        image_apis: &[],
    },
    ProviderSpec {
        id: "google-vertex",
        name: "Google Vertex AI",
        base_url: None,
        chat_apis: V,
        api_key_env: &["GOOGLE_CLOUD_API_KEY"],
        classifier_apis: &[],
        image_apis: &[],
    },
    ProviderSpec {
        id: "groq",
        name: "Groq",
        base_url: Some("https://api.groq.com/openai/v1"),
        chat_apis: C,
        api_key_env: &["GROQ_API_KEY"],
        classifier_apis: &[],
        image_apis: &[],
    },
    ProviderSpec {
        id: "huggingface",
        name: "Hugging Face",
        base_url: Some("https://router.huggingface.co/v1"),
        chat_apis: C,
        api_key_env: &["HF_TOKEN"],
        classifier_apis: &[],
        image_apis: &[],
    },
    ProviderSpec {
        id: "kimi-coding",
        name: "Kimi For Coding",
        base_url: Some("https://api.kimi.com/coding/v1"),
        chat_apis: C,
        api_key_env: &["KIMI_API_KEY"],
        classifier_apis: &[],
        image_apis: &[],
    },
    ProviderSpec {
        id: super::llama_cpp::ID,
        name: "llama.cpp",
        base_url: Some("http://127.0.0.1:9931/v1"),
        chat_apis: C,
        api_key_env: &["LLAMA_API_KEY"],
        classifier_apis: &["llama-cpp-classify", "typesafe-system-one"],
        image_apis: &[],
    },
    ProviderSpec {
        id: "meta",
        name: "Meta",
        base_url: Some("https://api.meta.ai/v1"),
        chat_apis: R,
        api_key_env: &["META_API_KEY"],
        classifier_apis: &[],
        image_apis: &[],
    },
    ProviderSpec {
        id: "minimax",
        name: "MiniMax",
        base_url: Some("https://api.minimax.io/anthropic"),
        chat_apis: A,
        api_key_env: &["MINIMAX_API_KEY"],
        classifier_apis: &[],
        image_apis: &[],
    },
    ProviderSpec {
        id: "minimax-cn",
        name: "MiniMax CN",
        base_url: Some("https://api.minimaxi.com/anthropic"),
        chat_apis: A,
        api_key_env: &["MINIMAX_CN_API_KEY"],
        classifier_apis: &[],
        image_apis: &[],
    },
    ProviderSpec {
        id: "mistral",
        name: "Mistral",
        base_url: Some("https://api.mistral.ai"),
        chat_apis: M,
        api_key_env: &["MISTRAL_API_KEY"],
        classifier_apis: &[],
        image_apis: &[],
    },
    ProviderSpec {
        id: "moonshotai",
        name: "Moonshot AI",
        base_url: Some("https://api.moonshot.ai/v1"),
        chat_apis: C,
        api_key_env: &["MOONSHOT_API_KEY"],
        classifier_apis: &[],
        image_apis: &[],
    },
    ProviderSpec {
        id: "moonshotai-cn",
        name: "Moonshot AI CN",
        base_url: Some("https://api.moonshot.cn/v1"),
        chat_apis: C,
        api_key_env: &["MOONSHOT_API_KEY"],
        classifier_apis: &[],
        image_apis: &[],
    },
    ProviderSpec {
        id: "nvidia",
        name: "NVIDIA",
        base_url: Some("https://integrate.api.nvidia.com/v1"),
        chat_apis: C,
        api_key_env: &["NVIDIA_API_KEY"],
        classifier_apis: &[],
        image_apis: &[],
    },
    ProviderSpec {
        id: "openai",
        name: "OpenAI",
        base_url: Some("https://api.openai.com/v1"),
        chat_apis: R,
        api_key_env: &["OPENAI_API_KEY"],
        classifier_apis: &["openai-decisions"],
        image_apis: &[],
    },
    ProviderSpec {
        id: "openai-codex",
        name: "OpenAI Codex",
        base_url: Some("https://chatgpt.com/backend-api"),
        chat_apis: &[ChatApi::OpenAiCodexResponses],
        api_key_env: KEY_NONE,
        classifier_apis: &[],
        image_apis: &[],
    },
    ProviderSpec {
        id: "opencode",
        name: "OpenCode Zen",
        base_url: None,
        chat_apis: OPENCODE,
        api_key_env: &["OPENCODE_API_KEY"],
        classifier_apis: TYPE_SAFE,
        image_apis: &[],
    },
    ProviderSpec {
        id: "opencode-go",
        name: "OpenCode Go",
        base_url: None,
        chat_apis: OPENCODE,
        api_key_env: &["OPENCODE_API_KEY"],
        classifier_apis: TYPE_SAFE,
        image_apis: &[],
    },
    ProviderSpec {
        id: "openrouter",
        name: "OpenRouter",
        base_url: Some("https://openrouter.ai/api/v1"),
        chat_apis: OPENROUTER,
        api_key_env: &["OPENROUTER_API_KEY"],
        classifier_apis: TYPE_SAFE,
        image_apis: &["openrouter-chat-images", "openrouter-images"],
    },
    ProviderSpec {
        id: "qwen-token-plan",
        name: "Qwen Token Plan Team",
        base_url: Some("https://token-plan.maas.qwencloudapi.com/compatible-mode/v1"),
        chat_apis: C,
        api_key_env: &["QWEN_TOKEN_PLAN_TEAM_API_KEY", "QWEN_TOKEN_PLAN_API_KEY"],
        classifier_apis: &[],
        image_apis: &[],
    },
    ProviderSpec {
        id: "qwen-token-plan-cn",
        name: "Qwen Token Plan Team CN",
        base_url: Some("https://token-plan.maas.qianwenaiapi.com/compatible-mode/v1"),
        chat_apis: C,
        api_key_env: &[
            "QWEN_TOKEN_PLAN_TEAM_CN_API_KEY",
            "QWEN_TOKEN_PLAN_CN_API_KEY",
        ],
        classifier_apis: &[],
        image_apis: &[],
    },
    ProviderSpec {
        id: "qwen-token-plan-individual",
        name: "Qwen Token Plan Individual",
        base_url: Some("https://token-plan.maas.qwencloudapi.com/compatible-mode/v1"),
        chat_apis: C,
        api_key_env: &[
            "QWEN_TOKEN_PLAN_INDIVIDUAL_API_KEY",
            "QWEN_TOKEN_PLAN_API_KEY",
        ],
        classifier_apis: &[],
        image_apis: &[],
    },
    ProviderSpec {
        id: "qwen-token-plan-individual-cn",
        name: "Qwen Token Plan Individual CN",
        base_url: Some("https://token-plan.maas.qianwenaiapi.com/compatible-mode/v1"),
        chat_apis: C,
        api_key_env: &[
            "QWEN_TOKEN_PLAN_INDIVIDUAL_CN_API_KEY",
            "QWEN_TOKEN_PLAN_CN_API_KEY",
        ],
        classifier_apis: &[],
        image_apis: &[],
    },
    ProviderSpec {
        id: "radius",
        name: "Radius",
        base_url: None,
        chat_apis: P,
        api_key_env: &["RADIUS_API_KEY"],
        classifier_apis: &["pi-decision", "typesafe-system-one", "openai-decisions"],
        image_apis: &["pi-image", "openrouter-chat-images", "openrouter-images"],
    },
    ProviderSpec {
        id: "together",
        name: "Together",
        base_url: Some("https://api.together.ai/v1"),
        chat_apis: C,
        api_key_env: &["TOGETHER_API_KEY"],
        classifier_apis: &[],
        image_apis: &[],
    },
    ProviderSpec {
        id: "typesafe",
        name: "TypeSafe",
        base_url: None,
        chat_apis: &[],
        api_key_env: &["TYPESAFE_API_KEY"],
        classifier_apis: TYPE_SAFE,
        image_apis: &[],
    },
    ProviderSpec {
        id: super::vanora_api::ID,
        name: "Vanora API",
        base_url: Some(super::vanora_api::BASE_URL),
        chat_apis: &[
            ChatApi::OpenAiCompletions,
            ChatApi::OpenAiResponses,
            ChatApi::AnthropicMessages,
            ChatApi::GoogleGenerativeAi,
        ],
        api_key_env: &["VANORA_DEV_API_KEY"],
        classifier_apis: &[],
        image_apis: &[crate::runtime::images::OPENAI_IMAGES_API],
    },
    ProviderSpec {
        id: "vercel-ai-gateway",
        name: "Vercel AI Gateway",
        base_url: Some("https://ai-gateway.vercel.sh"),
        chat_apis: A,
        api_key_env: &["AI_GATEWAY_API_KEY"],
        classifier_apis: TYPE_SAFE,
        image_apis: &[],
    },
    ProviderSpec {
        id: "xai",
        name: "xAI",
        base_url: Some("https://api.x.ai/v1"),
        chat_apis: R,
        api_key_env: &["XAI_API_KEY"],
        classifier_apis: &[],
        image_apis: &[],
    },
    ProviderSpec {
        id: "xiaomi",
        name: "Xiaomi",
        base_url: Some("https://api.xiaomimimo.com/v1"),
        chat_apis: C,
        api_key_env: &["XIAOMI_API_KEY"],
        classifier_apis: &[],
        image_apis: &[],
    },
    ProviderSpec {
        id: "xiaomi-token-plan-ams",
        name: "Xiaomi Token Plan AMS",
        base_url: Some("https://token-plan-ams.xiaomimimo.com/v1"),
        chat_apis: C,
        api_key_env: &["XIAOMI_TOKEN_PLAN_AMS_API_KEY"],
        classifier_apis: &[],
        image_apis: &[],
    },
    ProviderSpec {
        id: "xiaomi-token-plan-cn",
        name: "Xiaomi Token Plan CN",
        base_url: Some("https://token-plan-cn.xiaomimimo.com/v1"),
        chat_apis: C,
        api_key_env: &["XIAOMI_TOKEN_PLAN_CN_API_KEY"],
        classifier_apis: &[],
        image_apis: &[],
    },
    ProviderSpec {
        id: "xiaomi-token-plan-sgp",
        name: "Xiaomi Token Plan SGP",
        base_url: Some("https://token-plan-sgp.xiaomimimo.com/v1"),
        chat_apis: C,
        api_key_env: &["XIAOMI_TOKEN_PLAN_SGP_API_KEY"],
        classifier_apis: &[],
        image_apis: &[],
    },
    ProviderSpec {
        id: "zai",
        name: "Z.AI",
        base_url: Some("https://api.z.ai/api/coding/paas/v4"),
        chat_apis: C,
        api_key_env: &["ZAI_API_KEY"],
        classifier_apis: &[],
        image_apis: &[],
    },
    ProviderSpec {
        id: "zai-coding-cn",
        name: "Z.AI Coding CN",
        base_url: Some("https://open.bigmodel.cn/api/coding/paas/v4"),
        chat_apis: C,
        api_key_env: &["ZAI_CODING_CN_API_KEY"],
        classifier_apis: &[],
        image_apis: &[],
    },
];

pub fn providers() -> &'static [ProviderSpec] {
    PROVIDER_LIST
}

pub fn get_provider(id: &str) -> Option<&'static ProviderSpec> {
    PROVIDER_LIST.iter().find(|provider| provider.id == id)
}
