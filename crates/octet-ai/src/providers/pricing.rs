#![allow(missing_docs)]

//! Provider pricing policies selected by declarations.

use crate::{Pricing, PricingTier, TokenRate};

use super::contract::{PricingProfile, ProviderDeclaration};

fn flat_pricing(input: u64, output: u64, cache_read: u64, cache_write: u64) -> Pricing {
    Pricing {
        input: TokenRate(input),
        output: TokenRate(output),
        cache_read: TokenRate(cache_read),
        cache_write_5m: TokenRate(cache_write),
        cache_write_1h: None,
        reasoning: None,
        windows: Default::default(),
        tiers: vec![],
    }
}

type FlatRates = (u64, u64, u64, u64);

fn pricing_with_long_context_tier(base: FlatRates, tier: Option<FlatRates>) -> Pricing {
    let mut pricing = flat_pricing(base.0, base.1, base.2, base.3);
    pricing.tiers = tier
        .map(|rates| crate::PricingTier {
            // Pi's source catalogs express this as "above 272000".
            min_input_tokens: 272_001,
            input: Some(TokenRate(rates.0)),
            output: Some(TokenRate(rates.1)),
            cache_read: Some(TokenRate(rates.2)),
            cache_write_5m: Some(TokenRate(rates.3)),
            cache_write_1h: None,
            reasoning: None,
        })
        .into_iter()
        .collect();
    pricing
}

fn openai_pricing(model_id: &str) -> Option<Pricing> {
    let (base, tier) = match model_id {
        "gpt-5" | "gpt-5-codex" | "gpt-5.1" | "gpt-5.1-codex" | "gpt-5.1-codex-max" => {
            ((1_250_000, 10_000_000, 125_000, 0), None)
        }
        "gpt-5-nano" => ((50_000, 400_000, 5_000, 0), None),
        "gpt-5.1-codex-mini" => ((250_000, 2_000_000, 25_000, 0), None),
        "gpt-5.2" | "gpt-5.2-codex" | "gpt-5.3-codex" => {
            ((1_750_000, 14_000_000, 175_000, 0), None)
        }
        "gpt-5.4" => (
            (2_500_000, 15_000_000, 250_000, 0),
            Some((5_000_000, 22_500_000, 500_000, 0)),
        ),
        "gpt-5.4-mini" => ((750_000, 4_500_000, 75_000, 0), None),
        "gpt-5.4-nano" => ((200_000, 1_250_000, 20_000, 0), None),
        "gpt-5.4-pro" | "gpt-5.5-pro" => (
            (30_000_000, 180_000_000, 0, 0),
            Some((60_000_000, 270_000_000, 0, 0)),
        ),
        "gpt-5.5" => (
            (5_000_000, 30_000_000, 500_000, 0),
            Some((10_000_000, 45_000_000, 1_000_000, 0)),
        ),
        // GPT-5.6 rates follow the checked-in models.dev snapshot; above 272K
        // input tokens the long-context tier applies.
        "gpt-5.6-luna" => (
            (200_000, 1_200_000, 20_000, 250_000),
            Some((400_000, 1_800_000, 40_000, 500_000)),
        ),
        // https://platform.openai.com/docs/models/gpt-5.6-sol: $5/$30, $0.50
        // cached, $6.25 write; 2x input and 1.5x output above 272K.
        "gpt-5.6-sol" => (
            (5_000_000, 30_000_000, 500_000, 6_250_000),
            Some((10_000_000, 45_000_000, 1_000_000, 12_500_000)),
        ),
        "gpt-5.6-terra" => (
            (2_000_000, 12_000_000, 200_000, 2_500_000),
            Some((4_000_000, 18_000_000, 400_000, 5_000_000)),
        ),
        "gpt-6-astra" => (
            (10_000_000, 50_000_000, 1_000_000, 12_500_000),
            Some((20_000_000, 75_000_000, 2_000_000, 25_000_000)),
        ),
        "gpt-6-sol" => (
            (2_000_000, 10_000_000, 200_000, 2_500_000),
            Some((4_000_000, 15_000_000, 400_000, 5_000_000)),
        ),
        "gpt-6.1-sol" => (
            (2_000_000, 10_000_000, 100_000, 2_500_000),
            Some((4_000_000, 15_000_000, 200_000, 5_000_000)),
        ),
        "gpt-6.1-terra" => (
            (1_000_000, 5_000_000, 50_000, 1_250_000),
            Some((2_000_000, 7_500_000, 100_000, 2_500_000)),
        ),
        // GPT-6.2 rates and the >272K tier follow the models.dev `openai`
        // record refreshed 2026-11-18 (released 2026-11-17).
        "gpt-6.2-sol" => (
            (2_000_000, 10_000_000, 100_000, 2_500_000),
            Some((4_000_000, 15_000_000, 200_000, 5_000_000)),
        ),
        "gpt-6.2-astra" => (
            (8_000_000, 40_000_000, 400_000, 10_000_000),
            Some((16_000_000, 60_000_000, 800_000, 20_000_000)),
        ),
        // GPT-6.3 Astra keeps 6.2 Astra's rates and tier in the models.dev
        // `openai` record refreshed 2026-12-14 (released 2026-12-11).
        "gpt-6.3-astra" => (
            (8_000_000, 40_000_000, 400_000, 10_000_000),
            Some((16_000_000, 60_000_000, 800_000, 20_000_000)),
        ),
        "gpt-6-luna" => (
            (100_000, 500_000, 10_000, 125_000),
            Some((200_000, 750_000, 20_000, 250_000)),
        ),
        _ => return None,
    };
    Some(pricing_with_long_context_tier(base, tier))
}

fn opencode_openai_pricing(model_id: &str) -> Option<Pricing> {
    let rates = match model_id {
        "gpt-5" | "gpt-5-codex" | "gpt-5.1" | "gpt-5.1-codex" => (1_070_000, 8_500_000, 107_000, 0),
        "gpt-5-nano" => (50_000, 400_000, 5_000, 0),
        "gpt-5.1-codex-max" => (1_250_000, 10_000_000, 125_000, 0),
        "gpt-5.1-codex-mini" => (250_000, 2_000_000, 25_000, 0),
        "gpt-5.2" | "gpt-5.2-codex" | "gpt-5.3-codex" => (1_750_000, 14_000_000, 175_000, 0),
        "gpt-5.4" => (2_500_000, 15_000_000, 250_000, 0),
        "gpt-5.4-mini" => (750_000, 4_500_000, 75_000, 0),
        "gpt-5.4-nano" => (200_000, 1_250_000, 20_000, 0),
        "gpt-5.4-pro" | "gpt-5.5-pro" => (30_000_000, 180_000_000, 30_000_000, 0),
        "gpt-5.5" => (5_000_000, 30_000_000, 500_000, 0),
        "gpt-5.6-luna" => (200_000, 1_200_000, 20_000, 250_000),
        "gpt-5.6-sol" => (4_000_000, 20_000_000, 400_000, 5_000_000),
        "gpt-5.6-terra" => (2_000_000, 12_000_000, 200_000, 2_500_000),
        _ => return None,
    };
    Some(flat_pricing(rates.0, rates.1, rates.2, rates.3))
}

fn google_pricing(model_id: &str) -> Option<Pricing> {
    let rates = match model_id {
        "gemini-2.5-flash" => (300_000, 2_500_000, 30_000, 0),
        "gemini-2.5-flash-lite" => (100_000, 400_000, 10_000, 0),
        "gemini-2.5-pro" => (1_250_000, 10_000_000, 125_000, 0),
        "gemini-3-flash" | "gemini-3-flash-preview" => (500_000, 3_000_000, 50_000, 0),
        "gemini-3.1-flash-lite" | "gemini-3.1-flash-lite-preview" | "gemini-flash-lite-latest" => {
            (250_000, 1_500_000, 25_000, 0)
        }
        "gemini-3.1-pro-preview" | "gemini-3.1-pro-preview-customtools" | "gemini-3.1-pro" => {
            (2_000_000, 12_000_000, 200_000, 0)
        }
        "gemini-3.5-flash" | "gemini-flash-latest" => (1_500_000, 9_000_000, 150_000, 0),
        "gemini-3.5-flash-lite" => (300_000, 2_500_000, 30_000, 0),
        "gemini-3.6-flash" | "gemini-3.7-flash" | "gemini-3.8-flash" => {
            (750_000, 3_750_000, 75_000, 0)
        }
        "gemini-4-argon" => (2_000_000, 10_000_000, 100_000, 0),
        _ => return None,
    };
    Some(flat_pricing(rates.0, rates.1, rates.2, rates.3))
}

fn anthropic_pricing(model_id: &str) -> Option<Pricing> {
    // https://platform.claude.com/docs/en/models/<model>/overview
    let rates = if model_id.starts_with("claude-fable-5-2") {
        (8_000_000, 40_000_000, 200_000, 10_000_000)
    } else if model_id.starts_with("claude-fable-5-1") {
        (10_000_000, 50_000_000, 250_000, 12_500_000)
    } else if model_id.starts_with("claude-fable-5") {
        (10_000_000, 50_000_000, 1_000_000, 12_500_000)
    } else if model_id.starts_with("claude-haiku-4-5") {
        (1_000_000, 5_000_000, 100_000, 1_250_000)
    } else if model_id.starts_with("claude-opus-4-1") {
        (15_000_000, 75_000_000, 1_500_000, 18_750_000)
    } else if [
        "claude-opus-4-5",
        "claude-opus-4-6",
        "claude-opus-4-7",
        "claude-opus-4-8",
    ]
    .iter()
    .any(|prefix| model_id.starts_with(prefix))
    {
        (5_000_000, 25_000_000, 500_000, 6_250_000)
    } else if ["claude-sonnet-4", "claude-sonnet-4-5", "claude-sonnet-4-6"]
        .iter()
        .any(|prefix| model_id.starts_with(prefix))
    {
        (3_000_000, 15_000_000, 300_000, 3_750_000)
    } else if ["claude-sonnet-5-5", "claude-sonnet-5-6"]
        .iter()
        .any(|prefix| model_id.starts_with(prefix))
    {
        (2_000_000, 10_000_000, 100_000, 2_500_000)
    } else if model_id.starts_with("claude-sonnet-5") {
        (2_000_000, 10_000_000, 200_000, 2_500_000)
    } else {
        return None;
    };
    Some(flat_pricing(rates.0, rates.1, rates.2, rates.3))
}

fn mistral_pricing(model_id: &str) -> Option<Pricing> {
    let rates = match model_id {
        "codestral-latest" => (300_000, 900_000, 0, 0),
        "devstral-latest" => (400_000, 2_000_000, 0, 0),
        "magistral-medium-latest" => (2_000_000, 5_000_000, 0, 0),
        // Mistral's own model card publishes $0.68 input / $2.09 output with
        // $0.07 cached input per million tokens for `mistral-large-4` in public
        // preview; docs.mistral.ai/models/mistral-large-4-0, reviewed
        // 2026-10-07. Mistral publishes no cache-write tariff.
        "mistral-large-4" => (680_000, 2_090_000, 70_000, 0),
        "mistral-large-latest" => (500_000, 1_500_000, 0, 0),
        "mistral-small-latest" => (150_000, 600_000, 0, 0),
        "pixtral-large-latest" => (2_000_000, 6_000_000, 0, 0),
        _ => return None,
    };
    Some(flat_pricing(rates.0, rates.1, rates.2, rates.3))
}

fn cloudflare_workers_ai_pricing(model_id: &str) -> Option<Pricing> {
    let rates = match model_id {
        "@cf/meta/llama-4-scout-17b-16e-instruct" => (270_000, 850_000, 0, 0),
        "@cf/mistralai/mistral-small-3.1-24b-instruct" => (351_000, 555_000, 0, 0),
        "@cf/moonshotai/kimi-k2.7-code" => (950_000, 4_000_000, 190_000, 0),
        "@cf/openai/gpt-oss-120b" => (350_000, 750_000, 0, 0),
        "@cf/zai-org/glm-5.2" => (1_400_000, 4_400_000, 260_000, 0),
        _ => return None,
    };
    Some(flat_pricing(rates.0, rates.1, rates.2, rates.3))
}

fn cloudflare_ai_gateway_pricing(model_id: &str) -> Option<Pricing> {
    let rates = match model_id {
        "claude-haiku-4-5" => (1_000_000, 5_000_000, 100_000, 1_250_000),
        "claude-sonnet-4-5" => (3_000_000, 15_000_000, 300_000, 3_750_000),
        "claude-opus-4-5" => (5_000_000, 25_000_000, 500_000, 6_250_000),
        "gpt-4o" => (2_500_000, 10_000_000, 1_250_000, 0),
        "gpt-4o-mini" => (150_000, 600_000, 80_000, 0),
        "gpt-5.4" => (2_500_000, 15_000_000, 250_000, 0),
        "o3" => (2_000_000, 8_000_000, 500_000, 0),
        "o4-mini" => (1_100_000, 4_400_000, 280_000, 0),
        "workers-ai/@cf/moonshotai/kimi-k2.6" => (950_000, 4_000_000, 160_000, 0),
        _ => return None,
    };
    Some(flat_pricing(rates.0, rates.1, rates.2, rates.3))
}

/// Return octet-owned pricing overrides for provider/model routes whose live
/// inventory APIs do not publish rates. Special cases such as long-context
/// tiers remain here; the declaration-aware [`pricing_for`] wrapper falls back to the
/// checked-in models.dev snapshot only for non-subscription routes.
fn legacy_model_pricing(profile: PricingProfile, model_id: &str) -> Option<Pricing> {
    let rates = match profile {
        PricingProfile::OpenAi => return openai_pricing(model_id),
        PricingProfile::Anthropic => return anthropic_pricing(model_id),
        PricingProfile::Google => return google_pricing(model_id),
        // A flat quote cannot model the current peak/off-peak schedule. Keep
        // hard-cost uncertainty until a reviewed authoritative tariff exists.
        PricingProfile::DeepSeek => return None,
        PricingProfile::MiniMax => match model_id {
            "MiniMax-M2.7" => (300_000, 1_200_000, 60_000, 375_000),
            "MiniMax-M2.7-highspeed" => (600_000, 2_400_000, 60_000, 375_000),
            "MiniMax-M3" => (300_000, 1_200_000, 60_000, 0),
            _ => return None,
        },
        PricingProfile::OpenCode => {
            if let Some(pricing) = opencode_openai_pricing(model_id) {
                return Some(pricing);
            }
            // OpenCode's own list (opencode.ai/docs/zen) comes before the
            // vendor tables, which can quote a different tariff.
            match model_id {
                "big-pickle"
                | "deepseek-v4-flash-free"
                | "hy3-free"
                | "mimo-v2.5-free"
                | "nemotron-3-ultra-free"
                | "north-mini-code-free" => (0, 0, 0, 0),
                "deepseek-v4-flash" => (140_000, 280_000, 28_000, 0),
                "deepseek-v4-pro" => (1_740_000, 3_480_000, 145_000, 0),
                "gemini-4-argon" => (4_000_000, 20_000_000, 200_000, 0),
                "glm-5" => (1_000_000, 3_200_000, 200_000, 0),
                "glm-5.1" | "glm-5.2" => (1_400_000, 4_400_000, 260_000, 0),
                "grok-4.5" => (2_000_000, 6_000_000, 300_000, 0),
                "grok-build-0.1" => (1_000_000, 2_000_000, 200_000, 0),
                "kimi-k2.5" => (600_000, 3_000_000, 100_000, 0),
                "kimi-k2.6" => (950_000, 4_000_000, 160_000, 0),
                "kimi-k2.7-code" => (950_000, 4_000_000, 190_000, 0),
                "minimax-m2.5" | "minimax-m2.7" | "minimax-m3" => (300_000, 1_200_000, 60_000, 0),
                "qwen3.5-plus" => (200_000, 1_200_000, 20_000, 250_000),
                "qwen3.6-plus" => (500_000, 3_000_000, 50_000, 625_000),
                _ => return anthropic_pricing(model_id).or_else(|| google_pricing(model_id)),
            }
        }
        PricingProfile::Mistral => return mistral_pricing(model_id),
        PricingProfile::CloudflareWorkersAi => return cloudflare_workers_ai_pricing(model_id),
        PricingProfile::CloudflareAiGateway => return cloudflare_ai_gateway_pricing(model_id),
        PricingProfile::Subscription => return subscription_pricing(model_id),
        _ => return None,
    };
    Some(flat_pricing(rates.0, rates.1, rates.2, rates.3))
}

fn subscription_pricing(model_id: &str) -> Option<Pricing> {
    // Pi compatibility: packages/ai/catalog/providers/openai-codex.ts:15-17,52
    // prices Codex Sol through openAiStandardCost; the rates and >272K tier are
    // in packages/ai/catalog/families/openai.ts:7-22,35,40-42. Keep this explicit
    // so an unrelated public API quote cannot price an unknown OAuth route.
    if model_id == "gpt-6.1-sol" {
        return openai_pricing(model_id);
    }
    let (input, output, cache_read, cache_write, tier) = match model_id {
        "gpt-5.3-codex-spark" => (1_750_000, 14_000_000, 175_000, 0, None),
        "gpt-5.4" => (
            2_500_000,
            15_000_000,
            250_000,
            0,
            Some((5_000_000, 22_500_000, 500_000, 0)),
        ),
        "gpt-5.4-mini" => (750_000, 4_500_000, 75_000, 0, None),
        "gpt-5.4-pro" | "gpt-5.5-pro" => (
            30_000_000,
            180_000_000,
            0,
            0,
            Some((60_000_000, 270_000_000, 0, 0)),
        ),
        "gpt-5.5" => (
            5_000_000,
            30_000_000,
            500_000,
            0,
            Some((10_000_000, 45_000_000, 1_000_000, 0)),
        ),
        // GPT-5.6 rates follow the checked-in models.dev snapshot and Pi 1.0.2.
        "gpt-5.6-luna" => (
            200_000,
            1_200_000,
            20_000,
            250_000,
            Some((400_000, 1_800_000, 40_000, 500_000)),
        ),
        "gpt-5.6-sol" => (
            4_000_000,
            20_000_000,
            400_000,
            5_000_000,
            Some((8_000_000, 30_000_000, 800_000, 10_000_000)),
        ),
        "gpt-5.6-terra" => (
            2_000_000,
            12_000_000,
            200_000,
            2_500_000,
            Some((4_000_000, 18_000_000, 400_000, 5_000_000)),
        ),
        "gpt-6-astra" => (
            10_000_000,
            50_000_000,
            1_000_000,
            12_500_000,
            Some((20_000_000, 75_000_000, 2_000_000, 25_000_000)),
        ),
        _ => return None,
    };
    let tiers = tier
        .map(|(input, output, cache_read, cache_write)| PricingTier {
            // Pi's source catalog expresses this as "above 272000".
            min_input_tokens: 272_001,
            input: Some(TokenRate(input)),
            output: Some(TokenRate(output)),
            cache_read: Some(TokenRate(cache_read)),
            cache_write_5m: Some(TokenRate(cache_write)),
            cache_write_1h: None,
            reasoning: None,
        })
        .into_iter()
        .collect();
    Some(Pricing {
        input: TokenRate(input),
        output: TokenRate(output),
        cache_read: TokenRate(cache_read),
        cache_write_5m: TokenRate(cache_write),
        cache_write_1h: None,
        reasoning: None,
        windows: Default::default(),
        tiers,
    })
}

/// The public API vendor whose list price is a subscription model's
/// API-equivalent cost. Subscription routes map to their upstream vendor;
/// multi-vendor subscriptions such as Copilot map by model family.
fn api_equivalent_vendor(provider_id: &str, model_id: &str) -> Option<&'static str> {
    match provider_id {
        "codex" => return Some("openai"),
        "xai-subscription" => return Some("xai"),
        "kimi-coding-subscription" => return Some("moonshotai"),
        _ => {}
    }
    let model = model_id.to_ascii_lowercase();
    if model.starts_with("gpt-") || ["o1", "o3", "o4"].iter().any(|p| model.starts_with(p)) {
        Some("openai")
    } else if model.starts_with("claude-") {
        Some("anthropic")
    } else if model.starts_with("gemini-") {
        Some("google")
    } else if model.starts_with("grok-") {
        Some("xai")
    } else if model.starts_with("kimi-") {
        Some("moonshotai")
    } else {
        None
    }
}

/// API-equivalent pricing for a subscription model: what the same tokens cost
/// at the vendor's public API list price. Octet-owned vendor tables keep their
/// long-context tiers; the checked-in models.dev snapshot covers the rest.
/// Pi compatibility: packages/coding-agent/src/modes/interactive/components/
/// footer.ts:190-194 shows this cost with a "(sub)" marker.
fn api_equivalent_pricing(provider_id: &str, model_id: &str) -> Option<Pricing> {
    let vendor = api_equivalent_vendor(provider_id, model_id)?;
    let owned = match vendor {
        "openai" => openai_pricing(model_id),
        "anthropic" => anthropic_pricing(model_id),
        "google" => google_pricing(model_id),
        _ => None,
    };
    owned.or_else(|| crate::model_metadata::model_pricing(vendor, model_id))
}

/// Return trusted pricing for a provider/model route.
///
/// Provider-specific overrides preserve octet's special cases (for example
/// OpenAI long-context tiers). The checked-in models.dev snapshot fills in
/// newly released and discovered routes, so discovery can provide trusted
/// pricing without another hand-maintained model match arm. Subscription
/// inventory is never billed per token: the reviewed subscription allowlist
/// comes first, then the upstream vendor's public API price as an
/// API-equivalent estimate that frontends label as subscription cost.
pub fn pricing_for(provider: &ProviderDeclaration, model_id: &str) -> Option<Pricing> {
    let reviewed = legacy_model_pricing(provider.pricing, model_id);
    if provider.pricing == PricingProfile::Subscription {
        return reviewed.or_else(|| api_equivalent_pricing(provider.id, model_id));
    }
    reviewed.or_else(|| crate::model_metadata::model_pricing(provider.id, model_id))
}

/// Whether `endpoint` belongs to a generated subscription-priced provider, so
/// its displayed cost is an API-equivalent estimate rather than a bill.
pub fn subscription_endpoint(endpoint: &str) -> bool {
    super::contract::ALL_PROVIDER_DECLARATIONS
        .iter()
        .filter(|declaration| declaration.pricing == PricingProfile::Subscription)
        .any(|declaration| {
            declaration
                .routes
                .iter()
                .any(|route| route.endpoint_id == endpoint)
        })
}

#[cfg(test)]
mod snapshot_agreement_tests {
    /// Hand-written base rates must match the provider-scoped models.dev
    /// snapshot wherever both quote the same route, so a vendor price change
    /// in a refresh cannot leave a stale override in front of it.
    #[test]
    fn legacy_rates_match_the_snapshot_for_the_same_route() {
        let snapshot: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(include_str!("../../models/models-dev-pricing.json")).unwrap();
        type Table = fn(&str) -> Option<super::Pricing>;
        let tables: &[(&str, Table)] = &[
            ("openai", super::openai_pricing),
            ("anthropic", super::anthropic_pricing),
            ("google", super::google_pricing),
            ("mistral", super::mistral_pricing),
            ("opencode", |model| {
                super::legacy_model_pricing(super::PricingProfile::OpenCode, model)
            }),
            ("minimax", |model| {
                super::legacy_model_pricing(super::PricingProfile::MiniMax, model)
            }),
            (
                "cloudflare-workers-ai",
                super::cloudflare_workers_ai_pricing,
            ),
            (
                "cloudflare-ai-gateway",
                super::cloudflare_ai_gateway_pricing,
            ),
        ];
        let mut mismatches = Vec::new();
        for (provider, table) in tables {
            for (key, quoted) in &snapshot {
                let Some(model) = key.strip_prefix(&format!("{provider}/")) else {
                    continue;
                };
                let Some(ours) = table(model) else { continue };
                let rate = |field: &str| quoted[field].as_u64().unwrap_or(0);
                let ours = (
                    ours.input.0,
                    ours.output.0,
                    ours.cache_read.0,
                    ours.cache_write_5m.0,
                );
                let theirs = (
                    rate("input"),
                    rate("output"),
                    rate("cache_read"),
                    rate("cache_write_5m"),
                );
                if ours != theirs {
                    mismatches.push(format!("{key}: ours {ours:?}, snapshot {theirs:?}"));
                }
            }
        }
        assert!(mismatches.is_empty(), "{mismatches:#?}");
    }
}
