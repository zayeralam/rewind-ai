use rewind_core::models::TraceEvent;
use std::error::Error;
use std::fs;
use std::path::Path;

pub fn write(path: &Path, run_id: &str, events: &[TraceEvent]) -> Result<(), Box<dyn Error>> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }
    let cassette = serde_json::json!({
        "run_id": run_id,
        "steps": events.iter().map(|event| serde_json::json!({
            "step_index": event.step_index.0,
            "kind": format!("{:?}", event.kind),
            "payload": serde_json::from_str::<serde_json::Value>(&event.payload_json)
                .unwrap_or_else(|_| serde_json::Value::String(event.payload_json.clone())),
            "latency_us": event.latency_us,
        })).collect::<Vec<_>>(),
    });
    let cassette_json = serde_json::to_string(&cassette)?;
    let cassette_literal = serde_json::to_string(&cassette_json)?;
    let source = format!(
        "import json\n\nCASSETTE = json.loads({cassette_literal})\nMAX_LATENCY_US = 30000000\n\n\
def test_cassette_is_valid_and_ordered():\n\
    steps = CASSETTE[\"steps\"]\n\
    assert CASSETTE[\"run_id\"] == {run_id_literal}\n\
    assert [step[\"step_index\"] for step in steps] == sorted(step[\"step_index\"] for step in steps)\n\
    assert all(isinstance(step[\"payload\"], (dict, list, str, int, float, bool, type(None))) for step in steps)\n\n\
def test_tool_call_order_and_required_keys():\n\
    calls = [step for step in CASSETTE[\"steps\"] if step[\"kind\"] == \"ToolCall\"]\n\
    assert [call[\"step_index\"] for call in calls] == sorted(call[\"step_index\"] for call in calls)\n\
    for call in calls:\n\
        payload = call[\"payload\"]\n\
        if payload.get(\"protocol\") == \"mcp\":\n\
            request = payload[\"request\"]\n\
            assert \"method\" in request\n\
            if request[\"method\"] == \"tools/call\":\n\
                assert \"name\" in request.get(\"params\", {{}})\n\
                assert isinstance(request.get(\"params\", {{}}).get(\"arguments\", {{}}), dict)\n\
        else:\n\
            assert \"tool\" in payload or \"name\" in payload\n\n\
def test_recorded_run_has_no_guardrail_violations():\n\
    assert not any(step[\"kind\"] == \"GuardrailBlock\" for step in CASSETTE[\"steps\"])\n\n\
def test_recorded_latency_is_bounded():\n\
    assert all(0 <= step[\"latency_us\"] <= MAX_LATENCY_US for step in CASSETTE[\"steps\"])\n",
        run_id_literal = serde_json::to_string(run_id)?,
    );
    fs::write(path, source)?;
    Ok(())
}
