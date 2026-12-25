//! Negotiated child-delegation metadata on extension-owned tools.
use super::*;
use pretty_assertions::assert_eq;
use serde_json::json;

fn definition() -> ToolDefinition {
    serde_json::from_value(json!({
        "name": "indexed_search",
        "description": "Search the project index",
        "parameters": {"type": "object"},
        "delegation": {"child": true}
    }))
    .unwrap()
}

fn protocol() -> ExtensionNegotiatedProtocol {
    ExtensionNegotiatedProtocol {
        version: EXTENSION_API_VERSION_0_4.into(),
        features: BTreeSet::from([EXTENSION_FEATURE_TOOL_DELEGATION_V1.into()]),
        max_concurrent_requests: 1,
        lifecycle_events: BTreeSet::new(),
    }
}

#[test]
fn tool_delegation_is_optional_closed_and_negotiated() {
    let tool = definition();
    validate_tool_definitions_for_protocol(std::slice::from_ref(&tool), &protocol()).unwrap();
    for version in ["0.1", "0.2", "0.3"] {
        assert!(validate_tool_definitions(std::slice::from_ref(&tool), version).is_err());
    }
    let mut absent = protocol();
    absent.features.clear();
    let error = validate_tool_definitions_for_protocol(std::slice::from_ref(&tool), &absent)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("tool_delegation_v1"),
        "unnegotiated delegation names the feature: {error}"
    );
    for (field, value) in [
        ("child", json!("yes")),
        ("read_only", json!(true)),
        ("delegable", json!(true)),
    ] {
        let mut wire = serde_json::to_value(&tool).unwrap();
        wire["delegation"][field] = value;
        assert!(
            serde_json::from_value::<ToolDefinition>(wire).is_err(),
            "unknown or mistyped delegation member `{field}` is rejected"
        );
    }
}

#[test]
fn tool_delegation_child_defaults_to_false_and_ordinary_tools_omit_it() {
    let omitted = serde_json::from_value::<ToolDefinition>(json!({
        "name": "ordinary",
        "description": "Ordinary tool",
        "parameters": {"type": "object"}
    }))
    .unwrap();
    assert_eq!(omitted.delegation, None);
    validate_tool_definitions_for_protocol(std::slice::from_ref(&omitted), &protocol()).unwrap();

    let empty = serde_json::from_value::<ToolDefinition>(json!({
        "name": "empty_delegation",
        "description": "Declared, nothing admitted",
        "parameters": {"type": "object"},
        "delegation": {}
    }))
    .unwrap();
    assert!(!empty.delegation.expect("declared delegation").child);

    let partial = serde_json::from_value::<ToolDefinition>(json!({
        "name": "sequential",
        "description": "Delegable",
        "parameters": {"type": "object"},
        "delegation": {"child": true}
    }))
    .unwrap();
    assert!(partial.delegation.expect("declared delegation").child);
}
