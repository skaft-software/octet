//! Unit tests for `crate::model_metadata`.
//!
//! Covers the module's observable behaviour and bounds.
//!
//! Extracted from `mod.rs` so the implementation reads as pure
//! production code and the assertions that pin it can be
//! navigated separately. This is still a child module of
//! `crate::model_metadata`, so `use super::*` reaches exactly the
//! private items it reached while the tests were inline.

use super::*;

#[test]
fn audio_input_resolution_reports_its_source_and_route_limit() {
    use crate::Protocol;
    assert_eq!(
        resolve_audio_input(Protocol::OpenAiChat, Some(true), Some(false)),
        (true, AudioInputSource::Declaration)
    );
    assert_eq!(
        resolve_audio_input(Protocol::OpenAiChat, None, Some(true)),
        (true, AudioInputSource::Catalog)
    );
    assert_eq!(
        resolve_audio_input(Protocol::OpenAiChat, Some(false), Some(true)),
        (false, AudioInputSource::Declaration)
    );
    assert_eq!(
        resolve_audio_input(Protocol::OpenAiChat, None, None),
        (false, AudioInputSource::Absent)
    );
    assert_eq!(
        resolve_audio_input(Protocol::OpenAiResponses, Some(true), None),
        (true, AudioInputSource::Declaration)
    );
    assert_eq!(
        resolve_audio_input(Protocol::AnthropicMessages, Some(true), None),
        (false, AudioInputSource::UnsupportedProtocol)
    );
}

#[test]
fn generated_registry_resolves_canonical_and_unique_leaf_ids() {
    assert!(model_display_name("openai/gpt-4o-mini").is_some());
    assert_eq!(
        model_display_name("alibaba/qwen-max").as_deref(),
        Some("Qwen Max")
    );
    assert_eq!(model_display_name("qwen-max").as_deref(), Some("Qwen Max"));
}

#[test]
fn generated_pricing_is_provider_scoped_and_integer_based() {
    let direct = model_pricing("openai", "gpt-4.1").expect("snapshot price");
    assert_eq!(direct.input, TokenRate(2_000_000));
    assert_eq!(direct.output, TokenRate(8_000_000));

    // Golden values track the checked-in models.dev snapshot. Its OpenRouter
    // entry lists deepseek-v4-pro at 0.888188/1.5082 per million tokens with 0.2
    // cache reads (refreshed 2026-12-22); the generator scales those to integer
    // micro-units.
    let routed = model_pricing("openrouter", "deepseek/deepseek-v4-pro")
        .expect("provider-specific snapshot price");
    assert_eq!(routed.input, TokenRate(888_188));
    assert_eq!(routed.output, TokenRate(1_508_200));
    assert_eq!(routed.cache_read, TokenRate(200_000));
    assert_eq!(routed.reasoning, None);
    assert!(model_pricing("openai", "gpt-5.6").is_none());
    assert!(model_pricing("openai", "gpt-5.6-sol").is_some());
    assert!(model_pricing("unknown", "model").is_none());
}

#[test]
fn generated_capabilities_keep_exact_provider_scoped_source_assertions() {
    let flash = model_capability_metadata("deepseek", "deepseek-flash").unwrap();
    assert_eq!(flash["name"], "DeepSeek V4.1 Flash 1214");
    assert_eq!(flash["limit"]["context"], 1_048_576);
    assert_eq!(flash["limit"]["output"], 393_216);
    assert_eq!(
        flash["reasoning_options"][1]["values"],
        serde_json::json!(["low", "high", "max"])
    );
    assert_eq!(flash["interleaved"]["field"], "reasoning_content");
    assert_eq!(
        flash["modalities"]["input"],
        serde_json::json!(["text", "image"])
    );
    assert_eq!(
        model_display_name("deepseek/deepseek-flash").as_deref(),
        Some("DeepSeek V4.1 Flash 1214")
    );
    for provider in ["openai", "codex", "custom", "openrouter"] {
        assert!(model_capability_metadata(provider, "deepseek-flash").is_none());
    }
    assert!(model_capability_metadata("deepseek", "DEEPSEEK-FLASH").is_none());
    assert!(model_pricing("deepseek", "deepseek-flash").is_none());
}

#[test]
fn repeated_installs_release_old_overlays_and_return_owned_names() {
    // Parallel catalog readers may briefly retain an Arc after replacement.
    // Exercise actual global installs in a separate process so immediate
    // reclamation assertions cannot race those legitimate readers.
    const ISOLATED: &str = "OCTET_TEST_METADATA_RECLAMATION_ISOLATED";
    if std::env::var_os(ISOLATED).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "model_metadata::tests::repeated_installs_release_old_overlays_and_return_owned_names",
                "--nocapture",
            ])
            .env(ISOLATED, "1")
            .status()
            .unwrap();
        assert!(
            status.success(),
            "isolated metadata reclamation test failed"
        );
        return;
    }
    let previous = live_overlay();
    let mut last = None;
    let mut names = Vec::new();
    for index in 0..128 {
        let mut metadata = LiveModelMetadata::default();
        metadata
            .names
            .insert("test/reclamation-only".into(), format!("Name {index}"));
        install_live_metadata(metadata);
        if let Some(weak) = last.take() {
            assert!(std::sync::Weak::<LiveOverlay>::upgrade(&weak).is_none());
        }
        let overlay = live_overlay().unwrap();
        last = Some(Arc::downgrade(&overlay));
        names.push(model_display_name("test/reclamation-only").unwrap());
    }
    *LIVE.write().unwrap() = previous;
    assert!(last.unwrap().upgrade().is_none());
    for (index, name) in names.iter().enumerate() {
        assert_eq!(name, &format!("Name {index}"));
    }
}

#[test]
fn generated_registry_leaves_unknown_ids_untouched_for_the_caller() {
    assert_eq!(model_display_name("acme/unknown-model-v9"), None);
}
