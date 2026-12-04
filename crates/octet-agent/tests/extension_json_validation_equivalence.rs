//! `validate_portable_json` must accept and refuse exactly what `portable_json`
//! does, with the same error, because it replaces it wherever the encoded string
//! was discarded. This corpus covers the integer bounds, floats, depth bounds and
//! both container kinds.

use octet_agent::extension_api_v04::{
    portable_json, validate_portable_json, MAX_JSON_DEPTH, MAX_PORTABLE_JSON_INTEGER,
};
use serde_json::{json, Value};

fn nested_array(levels: usize, leaf: Value) -> Value {
    (0..levels).fold(leaf, |inner, _| json!([inner]))
}

fn nested_object(levels: usize, leaf: Value) -> Value {
    (0..levels).fold(leaf, |inner, _| json!({ "k": inner }))
}

#[test]
fn the_validator_agrees_with_the_encoder_on_every_case() {
    let max = MAX_PORTABLE_JSON_INTEGER;
    let mut corpus: Vec<Value> = vec![
        json!(null),
        json!(true),
        json!("text"),
        json!(0),
        json!(-0),
        json!(1),
        json!(max),
        json!(-max),
        json!(max + 1),
        json!(-max - 1),
        json!(u64::MAX),
        json!(i64::MIN),
        json!(0.5),
        json!(1.0),
        json!(-0.0),
        json!(1e300),
        json!([]),
        json!({}),
        json!([1, 2, 3]),
        json!({"a": 1, "b": [1.5]}),
        json!({"z": {"a": [1, {"b": 2.5}]}}),
        json!([[[[1]]]]),
        json!({"é": "ü", "": 1}),
    ];
    for leaf in [json!(1), json!(1.5), json!("s"), json!(null)] {
        for levels in [
            0,
            1,
            MAX_JSON_DEPTH - 1,
            MAX_JSON_DEPTH,
            MAX_JSON_DEPTH + 1,
            MAX_JSON_DEPTH + 8,
        ] {
            corpus.push(nested_array(levels, leaf.clone()));
            corpus.push(nested_object(levels, leaf.clone()));
            corpus.push(json!({"mixed": [nested_object(levels, leaf.clone()), 1]}));
        }
    }
    let mut refused = 0;
    for value in &corpus {
        let encoded = portable_json(value);
        let validated = validate_portable_json(value);
        match (&encoded, &validated) {
            (Ok(_), Ok(())) => {}
            (Err(a), Err(b)) => {
                refused += 1;
                assert_eq!(a.to_string(), b.to_string(), "error differs for {value}");
            }
            _ => panic!("validator and encoder disagree for {value}: {encoded:?} vs {validated:?}"),
        }
    }
    assert!(
        refused > 10,
        "the corpus must exercise refusals ({refused})"
    );
}
