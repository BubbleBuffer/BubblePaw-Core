use bubblepaw_core::{JsonSchema, ModelRequest, ModelResponse, ToolCall};
use serde::Deserialize;
use serde_json::json;

#[test]
fn output_schema_validates_closed_objects_and_round_trips() {
    let schema = JsonSchema::new(
        "answer",
        json!({"type":"object","additionalProperties":false}),
    )
    .unwrap();
    let legacy = serde_json::to_value(ModelRequest::default()).unwrap();
    assert!(legacy.get("output_schema").is_none());
    let decoded: ModelRequest = serde_json::from_value(json!({
        "model":"legacy", "system_prompt":"", "messages":[], "tools":[],
        "max_output_tokens":null, "output_schema":schema
    }))
    .unwrap();
    assert_eq!(decoded.output_schema, Some(schema));

    for open in [
        json!({"type":"object"}),
        json!({"type":"object","additionalProperties":true}),
        json!({"type":"array","items":{"type":"object"}}),
        json!({"$ref":"#/$defs/child","$defs":{"child":{"type":"object"}}}),
        json!({"anyOf":[{"type":"object"}]}),
    ] {
        assert!(
            JsonSchema::new("answer", open)
                .unwrap_err()
                .to_string()
                .contains("additionalProperties: false")
        );
    }
    assert!(JsonSchema::new("has space", json!({})).is_err());
    assert!(JsonSchema::new("answer", json!(true)).is_err());
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Answer {
    title: String,
    count: u32,
}

#[test]
fn typed_reply_parser_obeys_serde_and_requires_a_complete_reply() {
    let reply = ModelResponse {
        text: r#"{"title":"ready","count":2}"#.into(),
        ..Default::default()
    };
    assert_eq!(
        reply.parse_json::<Answer>().unwrap(),
        Answer {
            title: "ready".into(),
            count: 2
        }
    );
    assert!(
        ModelResponse {
            text: r#"{"title":"ready","count":2,"extra":true}"#.into(),
            ..Default::default()
        }
        .parse_json::<Answer>()
        .is_err()
    );
    let with_call = ModelResponse {
        tool_calls: vec![ToolCall {
            id: "call".into(),
            name: "read".into(),
            arguments: json!({}),
        }],
        ..reply
    };
    assert!(
        with_call
            .parse_json::<Answer>()
            .unwrap_err()
            .to_string()
            .contains("tool-call response")
    );
}
